use std::fmt;

use sha2::{Digest, Sha256};

use super::{
    encode, load, AccountStore, AccountStoreError, AccountSummary, Inconsistency, Loaded,
    MultiUserMode, StoredAccount, StoredSession,
};
use crate::password::verify_password;
use crate::store_file::StoreFileError;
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

pub(crate) struct VerifiedSignIn(Credential);

struct Credential {
    summary: AccountSummary,
    record: StoredAccount,
}

impl AccountStore {
    pub fn sign_in(&self, username: &str, password: &str) -> Result<NewSession, SignInError> {
        let verified = self.verify_sign_in(username, password)?;
        self.open_session(verified)
    }

    pub fn session_account(
        &self,
        token: &str,
    ) -> Result<Option<AccountSummary>, AccountStoreError> {
        Ok(load(self.file.read()?)?.session_account(&token_digest(token)))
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
        let token = SessionToken::generate()?;
        let session = StoredSession {
            account_id: credential.record.id.clone(),
            token_sha256: token_digest(token.as_str()),
        };
        self.file.update(|stored| {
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
        self.state
            .accounts
            .iter()
            .find(|account| account.id.as_str() == session.account_id)
            .cloned()
    }
}

impl SessionToken {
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
