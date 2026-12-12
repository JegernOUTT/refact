use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use super::{
    encode, is_lowercase_hex, load, AccountId, AccountStore, AccountStoreError, AccountSummary,
    Loaded, MultiUserMode, StoredDocument, StoredReset,
};
use crate::password::{hash_password, PasswordError};
use crate::store_file::StoreFileError;
use crate::username::Username;

const CODE_BYTES: usize = 32;
const LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);
const NANOS_PER_SECOND: u32 = 1_000_000_000;
const LATEST_DEADLINE: Duration = Duration::new(253_402_300_799, NANOS_PER_SECOND - 1);

pub struct ResetCode(String);

#[derive(Clone, Debug)]
pub enum ResetLink {
    Usable(Username),
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResetLinkError {
    Disabled,
    UnknownAccount,
    Unavailable,
    Password(PasswordError),
    Clock,
    Randomness,
    Store(AccountStoreError),
}

impl AccountStore {
    pub fn issue_reset_link(
        &self,
        account: &AccountId,
        now: SystemTime,
    ) -> Result<ResetCode, ResetLinkError> {
        let expires_at = expiry(now)?;
        load(self.file.read()?)?.reset_target(account)?;
        let code = ResetCode::generate()?;
        self.publish_reset(account, code.digest(), expires_at)?;
        Ok(code)
    }

    pub fn inspect_reset_link(
        &self,
        code: &str,
        now: SystemTime,
    ) -> Result<ResetLink, AccountStoreError> {
        Ok(match load(self.file.read()?)?.reset_holder(code, now) {
            Some(account) => ResetLink::Usable(account.username.clone()),
            None => ResetLink::Unavailable,
        })
    }

    pub fn reset_password(
        &self,
        code: &str,
        password: &str,
        now: SystemTime,
    ) -> Result<AccountId, ResetLinkError> {
        let account = load(self.file.read()?)?
            .reset_holder(code, now)
            .map(|holder| holder.id.clone())
            .ok_or(ResetLinkError::Unavailable)?;
        let password_hash = hash_password(password).map_err(ResetLinkError::Password)?;
        self.redeem(code, &account, password_hash, now)?;
        Ok(account)
    }

    pub(super) fn redeem(
        &self,
        code: &str,
        account: &AccountId,
        password_hash: String,
        now: SystemTime,
    ) -> Result<(), ResetLinkError> {
        self.update::<ResetLinkError>(|stored| {
            let loaded = load(stored)?;
            if loaded.reset_holder(code, now).map(|holder| &holder.id) != Some(account) {
                return Err(ResetLinkError::Unavailable);
            }
            let mut document = loaded.document;
            let record = document
                .accounts
                .iter_mut()
                .find(|record| record.id == account.as_str())
                .ok_or(ResetLinkError::Unavailable)?;
            record.password_hash = password_hash;
            document
                .password_resets
                .retain(|reset| reset.account_id != account.as_str());
            document.remove_account_sessions(account);
            Ok(encode(document)?)
        })?;
        Ok(())
    }

    pub(super) fn publish_reset(
        &self,
        account: &AccountId,
        code_sha256: String,
        expires_at: Duration,
    ) -> Result<(), ResetLinkError> {
        self.update::<ResetLinkError>(|stored| {
            let loaded = load(stored)?;
            loaded.reset_target(account)?;
            let mut document = loaded.document;
            document.replace_reset(account, code_sha256, expires_at);
            Ok(encode(document)?)
        })?;
        Ok(())
    }
}

impl Loaded {
    fn reset_target(&self, account: &AccountId) -> Result<(), ResetLinkError> {
        if self.state.mode != MultiUserMode::On {
            return Err(ResetLinkError::Disabled);
        }
        if !self.state.accounts.iter().any(|known| known.id == *account) {
            return Err(ResetLinkError::UnknownAccount);
        }
        Ok(())
    }

    fn reset_holder(&self, code: &str, now: SystemTime) -> Option<&AccountSummary> {
        if self.state.mode != MultiUserMode::On || !is_lowercase_hex(code, CODE_BYTES * 2) {
            return None;
        }
        let digest = code_digest(code);
        let reset = self
            .document
            .password_resets
            .iter()
            .find(|reset| reset.code_sha256 == digest)?;
        let deadline = reset.deadline()?;
        if now
            .duration_since(UNIX_EPOCH)
            .is_ok_and(|elapsed| elapsed >= deadline)
        {
            return None;
        }
        self.state
            .accounts
            .iter()
            .find(|account| account.id.as_str() == reset.account_id)
    }
}

impl StoredDocument {
    pub(super) fn replace_reset(
        &mut self,
        account: &AccountId,
        code_sha256: String,
        expires_at: Duration,
    ) {
        self.password_resets
            .retain(|reset| reset.account_id != account.as_str());
        self.password_resets.push(StoredReset {
            account_id: account.as_str().to_owned(),
            code_sha256,
            expires_at: expires_at.as_secs(),
            expires_at_nanos: expires_at.subsec_nanos(),
        });
    }
}

impl StoredReset {
    pub(super) fn deadline(&self) -> Option<Duration> {
        if self.expires_at_nanos >= NANOS_PER_SECOND {
            return None;
        }
        Some(Duration::new(self.expires_at, self.expires_at_nanos))
            .filter(|deadline| *deadline <= LATEST_DEADLINE)
    }
}

impl ResetCode {
    pub(super) fn digest(&self) -> String {
        code_digest(self.as_str())
    }

    pub(super) fn generate() -> Result<ResetCode, ResetLinkError> {
        let mut bytes = [0; CODE_BYTES];
        getrandom::fill(&mut bytes).map_err(|_| ResetLinkError::Randomness)?;
        Ok(ResetCode(hex::encode(bytes)))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

pub(super) fn expiry(now: SystemTime) -> Result<Duration, ResetLinkError> {
    now.checked_add(LIFETIME)
        .and_then(|expires| expires.duration_since(UNIX_EPOCH).ok())
        .filter(|expires| *expires <= LATEST_DEADLINE)
        .ok_or(ResetLinkError::Clock)
}

fn code_digest(code: &str) -> String {
    hex::encode(Sha256::digest(code.as_bytes()))
}

impl fmt::Debug for ResetCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ResetCode(..)")
    }
}

impl From<AccountStoreError> for ResetLinkError {
    fn from(error: AccountStoreError) -> ResetLinkError {
        ResetLinkError::Store(error)
    }
}

impl From<StoreFileError> for ResetLinkError {
    fn from(error: StoreFileError) -> ResetLinkError {
        ResetLinkError::Store(error.into())
    }
}

impl fmt::Display for ResetLinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ResetLinkError::Disabled => f.write_str("multi-user accounts are not enabled"),
            ResetLinkError::UnknownAccount => f.write_str("the account does not exist"),
            ResetLinkError::Unavailable => f.write_str("the password reset link is unavailable"),
            ResetLinkError::Password(error) => fmt::Display::fmt(error, f),
            ResetLinkError::Clock => f.write_str("the reset link expiry cannot be represented"),
            ResetLinkError::Randomness => f.write_str("secure randomness is unavailable"),
            ResetLinkError::Store(error) => fmt::Display::fmt(error, f),
        }
    }
}

impl std::error::Error for ResetLinkError {}
