use std::fmt;

use sha2::{Digest, Sha256};

use super::{
    encode, load, AccountId, AccountState, AccountStore, AccountStoreError, AccountSummary,
    Inconsistency, Loaded, MultiUserMode, NewAdmin, StoredAccount, StoredDocument, StoredSession,
    UnambiguousJson,
};
use crate::password::verify_password;
use crate::store_file::{StoreFile, StoreFileError};
use crate::username::Username;

const TOKEN_BYTES: usize = 32;

pub struct SessionToken(String);

#[derive(Debug)]
pub struct NewSession {
    token: SessionToken,
    account: AccountSummary,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignInError {
    Denied,
    Randomness,
    Store(AccountStoreError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignOut {
    Revoked,
    AlreadyInvalid,
}

pub(crate) struct VerifiedSignIn(Credential);

struct Credential {
    summary: AccountSummary,
    record: StoredAccount,
}

enum Revocation {
    Unchanged,
    Store(AccountStoreError),
}

impl AccountStore {
    pub fn sign_in(&self, username: &str, password: &str) -> Result<NewSession, SignInError> {
        let verified = self.verify_sign_in(username, password)?;
        self.open_session(verified)
    }

    pub fn bootstrap_first_admin_session(
        &self,
        username: &str,
        password: &str,
    ) -> Result<NewSession, SignInError> {
        self.create_first_admin_session(NewAdmin::prepare(username, password)?)
    }

    pub fn state_with_session(
        &self,
        token: Option<&str>,
    ) -> Result<(AccountState, Option<AccountSummary>), AccountStoreError> {
        self.state_with_session_from(token, StoreFile::read)
    }

    pub fn session_account(
        &self,
        token: &str,
    ) -> Result<Option<AccountSummary>, AccountStoreError> {
        Ok(self.state_with_session(Some(token))?.1)
    }

    pub fn sign_out(&self, token: &str) -> Result<SignOut, AccountStoreError> {
        let digest = token_digest(token);
        let removed = self.revoke(|document| {
            document.remove_sessions(|session| session.token_sha256 == digest)
        })?;
        Ok(match removed {
            0 => SignOut::AlreadyInvalid,
            _ => SignOut::Revoked,
        })
    }

    pub fn revoke_account_sessions(&self, account: &AccountId) -> Result<usize, AccountStoreError> {
        self.revoke(|document| document.remove_account_sessions(account))
    }

    pub(crate) fn verify_sign_in(
        &self,
        username: &str,
        password: &str,
    ) -> Result<VerifiedSignIn, SignInError> {
        let credential = load(self.file.read()?)?
            .credential(username)
            .ok_or(SignInError::Denied)?;
        match verify_password(password, &credential.record.password_hash) {
            Ok(true) => Ok(VerifiedSignIn(credential)),
            Ok(false) => Err(SignInError::Denied),
            Err(_) => Err(SignInError::Store(AccountStoreError::Inconsistent(
                Inconsistency::InvalidPasswordVerifier,
            ))),
        }
    }

    pub(crate) fn open_session(&self, verified: VerifiedSignIn) -> Result<NewSession, SignInError> {
        let VerifiedSignIn(credential) = verified;
        let (token, session) = SessionToken::mint(&credential.summary.id)?;
        self.update(|stored| {
            let loaded = load(stored)?;
            let unchanged = loaded
                .credential(&credential.record.username)
                .is_some_and(|current| current.record == credential.record);
            if !unchanged {
                return Err(SignInError::Denied);
            }
            let mut document = loaded.document;
            document.browser_sessions.push(session);
            Ok(encode(document)?)
        })?;
        Ok(NewSession {
            token,
            account: credential.summary,
        })
    }

    pub(crate) fn create_first_admin_session(
        &self,
        admin: NewAdmin,
    ) -> Result<NewSession, SignInError> {
        let (token, session) = SessionToken::mint(&admin.summary.id)?;
        self.publish_first_admin(&admin, vec![session])?;
        Ok(NewSession {
            token,
            account: admin.summary,
        })
    }

    pub(super) fn state_with_session_from(
        &self,
        token: Option<&str>,
        read: impl FnOnce(
            &StoreFile<UnambiguousJson>,
        ) -> Result<Option<UnambiguousJson>, StoreFileError>,
    ) -> Result<(AccountState, Option<AccountSummary>), AccountStoreError> {
        let loaded = load(read(&self.file)?)?;
        let account = token.and_then(|token| loaded.session_account(&token_digest(token)));
        Ok((loaded.state, account))
    }

    pub(super) fn revoke(
        &self,
        mut remove: impl FnMut(&mut StoredDocument) -> usize,
    ) -> Result<usize, AccountStoreError> {
        if remove(&mut load(self.file.read()?)?.document) == 0 {
            return Ok(0);
        }
        let mut removed = 0;
        let committed = self.update(|stored| {
            let mut document = load(stored)?.document;
            removed = remove(&mut document);
            if removed == 0 {
                return Err(Revocation::Unchanged);
            }
            Ok(encode(document)?)
        });
        match committed {
            Ok(_) | Err(Revocation::Unchanged) => Ok(removed),
            Err(Revocation::Store(error)) => Err(error),
        }
    }
}

impl StoredDocument {
    pub(super) fn remove_account_sessions(&mut self, account: &AccountId) -> usize {
        self.remove_sessions(|session| session.account_id == account.as_str())
    }

    fn remove_sessions(&mut self, revoked: impl Fn(&StoredSession) -> bool) -> usize {
        let before = self.browser_sessions.len();
        self.browser_sessions.retain(|session| !revoked(session));
        before - self.browser_sessions.len()
    }
}

impl Loaded {
    fn credential(&self, username: &str) -> Option<Credential> {
        if self.state.mode != MultiUserMode::On {
            return None;
        }
        let username = Username::parse(username).ok()?;
        let summary = self
            .state
            .accounts
            .iter()
            .find(|account| account.username.key() == username.key())?;
        if self.is_provisional(summary.id.as_str()) {
            return None;
        }
        let record = self
            .document
            .accounts
            .iter()
            .find(|record| record.id == summary.id.as_str())?;
        Some(Credential {
            summary: summary.clone(),
            record: record.clone(),
        })
    }

    fn session_account(&self, digest: &str) -> Option<AccountSummary> {
        if self.state.mode != MultiUserMode::On {
            return None;
        }
        let session = self
            .document
            .browser_sessions
            .iter()
            .find(|session| session.token_sha256 == digest)?;
        if self.is_provisional(&session.account_id) {
            return None;
        }
        self.state
            .accounts
            .iter()
            .find(|account| account.id.as_str() == session.account_id)
            .cloned()
    }
}

impl SessionToken {
    fn mint(account: &AccountId) -> Result<(SessionToken, StoredSession), SignInError> {
        let token = SessionToken::generate()?;
        let session = StoredSession {
            account_id: account.as_str().to_owned(),
            token_sha256: token_digest(token.as_str()),
        };
        Ok((token, session))
    }

    fn generate() -> Result<SessionToken, SignInError> {
        let mut bytes = [0; TOKEN_BYTES];
        getrandom::fill(&mut bytes).map_err(|_| SignInError::Randomness)?;
        Ok(SessionToken(hex::encode(bytes)))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl NewSession {
    pub(super) fn mint(
        account: AccountSummary,
    ) -> Result<(NewSession, StoredSession), SignInError> {
        let (token, session) = SessionToken::mint(&account.id)?;
        Ok((
            NewSession {
                token,
                account,
            },
            session,
        ))
    }

    pub fn token(&self) -> &SessionToken {
        &self.token
    }

    pub fn account(&self) -> &AccountSummary {
        &self.account
    }
}

fn token_digest(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

impl fmt::Debug for SessionToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SessionToken(..)")
    }
}

impl From<AccountStoreError> for SignInError {
    fn from(error: AccountStoreError) -> SignInError {
        SignInError::Store(error)
    }
}

impl From<StoreFileError> for SignInError {
    fn from(error: StoreFileError) -> SignInError {
        SignInError::Store(error.into())
    }
}

impl From<AccountStoreError> for Revocation {
    fn from(error: AccountStoreError) -> Revocation {
        Revocation::Store(error)
    }
}

impl From<StoreFileError> for Revocation {
    fn from(error: StoreFileError) -> Revocation {
        Revocation::Store(error.into())
    }
}

impl fmt::Display for SignInError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SignInError::Denied => f.write_str("sign-in credentials were rejected"),
            SignInError::Randomness => f.write_str("secure randomness is unavailable"),
            SignInError::Store(error) => fmt::Display::fmt(error, f),
        }
    }
}

impl std::error::Error for SignInError {}
