mod administration;
mod invites;
mod reset_links;
mod session;
mod users;

#[cfg(test)]
mod administration_tests;
#[cfg(test)]
mod invites_tests;
#[cfg(test)]
mod reset_links_tests;
#[cfg(test)]
mod session_tests;
#[cfg(test)]
mod users_tests;

use std::collections::HashSet;
use std::fmt;
use std::io;
use std::path::PathBuf;

use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::password::{hash_password, parse_verifier, PasswordError};
use crate::store_file::{StoreFile, StoreFileError};
use crate::username::{Username, UsernameError};
use invites::{StoredInvite, StoredPendingGrant};

pub use administration::{AdministrationActor, AdministrationError};
pub use invites::{
    Invite, InviteAccess, InviteCode, InviteError, InviteExpiry, InviteId, InviteRedemption,
    InviteRole, InviteSummary, IssuedInvite, PendingGrant, ProjectId,
};
pub use reset_links::{ResetCode, ResetLink, ResetLinkError};
pub use session::{NewSession, SessionToken, SignInError, SignOut};
pub use users::{
    AccountCapabilities, InviteAccessSummary, IssuedResetLink, UserAccount, UserInvite,
    UsersService,
};

const VERSION: u64 = 1;
const ID_LENGTH: usize = 32;
const DIGEST_LENGTH: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MultiUserMode {
    Off,
    On,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountRole {
    Admin,
    User,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountId(String);

#[derive(Clone, Debug)]
pub struct AccountSummary {
    id: AccountId,
    username: Username,
    role: AccountRole,
}

#[derive(Clone, Debug)]
pub struct AccountState {
    mode: MultiUserMode,
    owner: Option<AccountId>,
    accounts: Vec<AccountSummary>,
}

pub struct AccountStore {
    file: StoreFile<UnambiguousJson>,
    #[cfg(test)]
    publications: std::sync::Mutex<Vec<Value>>,
}

pub(crate) struct NewAdmin {
    summary: AccountSummary,
    password_hash: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountStoreError {
    Username(UsernameError),
    Password(PasswordError),
    AlreadyInitialized,
    UnsupportedVersion,
    Malformed,
    Inconsistent(Inconsistency),
    Storage(StorageError),
    Unsynced(io::ErrorKind),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Inconsistency {
    InvalidAccountId,
    InvalidUsername,
    InvalidPasswordVerifier,
    DuplicateAccountId,
    DuplicateUsername,
    MissingOwner,
    UnknownOwner,
    OwnerNotAdmin,
    InvalidSessionDigest,
    DuplicateSessionDigest,
    UnknownSessionAccount,
    InvalidResetDigest,
    InvalidResetExpiry,
    DuplicateResetDigest,
    DuplicateResetAccount,
    UnknownResetAccount,
    InvalidInviteId,
    InvalidInviteDigest,
    InvalidInviteProject,
    InvalidInviteUses,
    InvalidInviteExpiry,
    InvalidInviteAccess,
    DuplicateInviteId,
    DuplicateInviteDigest,
    InvalidPendingGrant,
    UnknownPendingGrantAccount,
    DuplicatePendingGrant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StorageError(pub(crate) StoreFileError);

#[derive(Clone, Serialize)]
#[serde(transparent)]
struct UnambiguousJson(Value);

struct UnambiguousJsonVisitor;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredDocument {
    version: u64,
    mode: StoredMode,
    owner_account_id: Option<String>,
    accounts: Vec<StoredAccount>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    browser_sessions: Vec<StoredSession>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    password_resets: Vec<StoredReset>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    invites: Vec<StoredInvite>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending_grants: Vec<StoredPendingGrant>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredAccount {
    id: String,
    username: String,
    role: StoredRole,
    password_hash: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredSession {
    account_id: String,
    token_sha256: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredReset {
    account_id: String,
    code_sha256: String,
    expires_at: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    expires_at_nanos: u32,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum StoredMode {
    Off,
    On,
}

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum StoredRole {
    Admin,
    User,
}

struct Loaded {
    state: AccountState,
    document: StoredDocument,
}

impl AccountId {
    fn generate() -> AccountId {
        AccountId(Uuid::new_v4().simple().to_string())
    }

    fn parse(value: &str) -> Option<AccountId> {
        is_lowercase_hex(value, ID_LENGTH).then(|| AccountId(value.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AccountSummary {
    pub fn id(&self) -> &AccountId {
        &self.id
    }

    pub fn username(&self) -> &Username {
        &self.username
    }

    pub fn role(&self) -> AccountRole {
        self.role
    }
}

impl AccountState {
    pub fn mode(&self) -> MultiUserMode {
        self.mode
    }

    pub fn owner(&self) -> Option<&AccountId> {
        self.owner.as_ref()
    }

    pub fn account_id(&self, id: &str) -> Option<&AccountId> {
        self.accounts
            .iter()
            .map(AccountSummary::id)
            .find(|known| known.as_str() == id)
    }

    pub fn accounts(&self) -> &[AccountSummary] {
        &self.accounts
    }
}

impl AccountStore {
    pub fn new(path: PathBuf) -> Result<AccountStore, AccountStoreError> {
        Ok(AccountStore {
            file: StoreFile::new(path)?,
            #[cfg(test)]
            publications: std::sync::Mutex::default(),
        })
    }

    pub fn ensure_directory(&self) -> Result<(), AccountStoreError> {
        self.file.ensure_directory().map_err(Into::into)
    }

    pub fn state(&self) -> Result<AccountState, AccountStoreError> {
        decode(self.file.read()?)
    }

    pub fn bootstrap_first_admin(
        &self,
        username: &str,
        password: &str,
    ) -> Result<AccountSummary, AccountStoreError> {
        self.create_first_admin(NewAdmin::prepare(username, password)?)
    }

    pub(crate) fn create_first_admin(
        &self,
        admin: NewAdmin,
    ) -> Result<AccountSummary, AccountStoreError> {
        self.publish_first_admin(&admin, Vec::new())?;
        Ok(admin.summary)
    }

    fn publish_first_admin(
        &self,
        admin: &NewAdmin,
        browser_sessions: Vec<StoredSession>,
    ) -> Result<(), AccountStoreError> {
        self.update(|current| {
            if decode(current)?.owner.is_some() {
                return Err(AccountStoreError::AlreadyInitialized);
            }
            encode(first_admin_document(admin, browser_sessions))
        })?;
        Ok(())
    }

    fn update<E: From<StoreFileError>>(
        &self,
        apply: impl FnOnce(Option<UnambiguousJson>) -> Result<UnambiguousJson, E>,
    ) -> Result<UnambiguousJson, E> {
        #[cfg(test)]
        let apply = |current| -> Result<UnambiguousJson, E> {
            let document = apply(current)?;
            self.publications
                .lock()
                .expect("the publication record is intact")
                .push(document.0.clone());
            Ok(document)
        };
        self.file.update(apply)
    }
}

impl NewAdmin {
    pub(crate) fn prepare(username: &str, password: &str) -> Result<NewAdmin, AccountStoreError> {
        let username = Username::parse(username).map_err(AccountStoreError::Username)?;
        let password_hash = hash_password(password).map_err(AccountStoreError::Password)?;
        Ok(NewAdmin {
            summary: AccountSummary {
                id: AccountId::generate(),
                username,
                role: AccountRole::Admin,
            },
            password_hash,
        })
    }
}

impl StoredMode {
    fn mode(self) -> MultiUserMode {
        match self {
            StoredMode::Off => MultiUserMode::Off,
            StoredMode::On => MultiUserMode::On,
        }
    }
}

impl StoredRole {
    fn role(self) -> AccountRole {
        match self {
            StoredRole::Admin => AccountRole::Admin,
            StoredRole::User => AccountRole::User,
        }
    }
}

fn first_admin_document(admin: &NewAdmin, browser_sessions: Vec<StoredSession>) -> StoredDocument {
    StoredDocument {
        version: VERSION,
        mode: StoredMode::On,
        owner_account_id: Some(admin.summary.id.0.clone()),
        accounts: vec![StoredAccount {
            id: admin.summary.id.0.clone(),
            username: admin.summary.username.as_str().to_owned(),
            role: StoredRole::Admin,
            password_hash: admin.password_hash.clone(),
        }],
        browser_sessions,
        password_resets: Vec::new(),
        invites: Vec::new(),
        pending_grants: Vec::new(),
    }
}

fn encode(document: StoredDocument) -> Result<UnambiguousJson, AccountStoreError> {
    let document = serde_json::to_value(document)
        .map(UnambiguousJson)
        .map_err(|_| AccountStoreError::from(StoreFileError::Encoding))?;
    load(Some(document.clone()))?;
    Ok(document)
}

fn decode(document: Option<UnambiguousJson>) -> Result<AccountState, AccountStoreError> {
    load(document).map(|loaded| loaded.state)
}

fn load(document: Option<UnambiguousJson>) -> Result<Loaded, AccountStoreError> {
    let document = match document {
        Some(UnambiguousJson(document)) => parse(document)?,
        None => StoredDocument {
            version: VERSION,
            mode: StoredMode::Off,
            owner_account_id: None,
            accounts: Vec::new(),
            browser_sessions: Vec::new(),
            password_resets: Vec::new(),
            invites: Vec::new(),
            pending_grants: Vec::new(),
        },
    };
    let state = validate(&document).map_err(AccountStoreError::Inconsistent)?;
    Ok(Loaded {
        state,
        document,
    })
}

fn parse(document: Value) -> Result<StoredDocument, AccountStoreError> {
    match document.get("version").and_then(Value::as_u64) {
        Some(VERSION) => {}
        Some(_) => return Err(AccountStoreError::UnsupportedVersion),
        None => return Err(AccountStoreError::Malformed),
    }
    serde_json::from_value(document).map_err(|_| AccountStoreError::Malformed)
}

fn validate(document: &StoredDocument) -> Result<AccountState, Inconsistency> {
    let mut ids = HashSet::new();
    let mut keys = HashSet::new();
    let mut accounts = Vec::with_capacity(document.accounts.len());
    for account in &document.accounts {
        let id = AccountId::parse(&account.id).ok_or(Inconsistency::InvalidAccountId)?;
        let username =
            Username::parse(&account.username).map_err(|_| Inconsistency::InvalidUsername)?;
        parse_verifier(&account.password_hash)
            .map_err(|_| Inconsistency::InvalidPasswordVerifier)?;
        if !ids.insert(account.id.as_str()) {
            return Err(Inconsistency::DuplicateAccountId);
        }
        if !keys.insert(username.key().to_owned()) {
            return Err(Inconsistency::DuplicateUsername);
        }
        accounts.push(AccountSummary {
            id,
            username,
            role: account.role.role(),
        });
    }
    let mode = document.mode.mode();
    let owner = match &document.owner_account_id {
        Some(owner) => {
            let owner = AccountId::parse(owner).ok_or(Inconsistency::InvalidAccountId)?;
            let account = accounts
                .iter()
                .find(|account| account.id == owner)
                .ok_or(Inconsistency::UnknownOwner)?;
            if account.role != AccountRole::Admin {
                return Err(Inconsistency::OwnerNotAdmin);
            }
            Some(owner)
        }
        None if mode == MultiUserMode::On || !accounts.is_empty() => {
            return Err(Inconsistency::MissingOwner);
        }
        None => None,
    };
    let mut digests = HashSet::new();
    for session in &document.browser_sessions {
        if AccountId::parse(&session.account_id).is_none() {
            return Err(Inconsistency::InvalidAccountId);
        }
        if !is_lowercase_hex(&session.token_sha256, DIGEST_LENGTH) {
            return Err(Inconsistency::InvalidSessionDigest);
        }
        if !ids.contains(session.account_id.as_str()) {
            return Err(Inconsistency::UnknownSessionAccount);
        }
        if !digests.insert(session.token_sha256.as_str()) {
            return Err(Inconsistency::DuplicateSessionDigest);
        }
    }
    let mut codes = HashSet::new();
    let mut reset_accounts = HashSet::new();
    for reset in &document.password_resets {
        if AccountId::parse(&reset.account_id).is_none() {
            return Err(Inconsistency::InvalidAccountId);
        }
        if !is_lowercase_hex(&reset.code_sha256, DIGEST_LENGTH) {
            return Err(Inconsistency::InvalidResetDigest);
        }
        if reset.deadline().is_none() {
            return Err(Inconsistency::InvalidResetExpiry);
        }
        if !ids.contains(reset.account_id.as_str()) {
            return Err(Inconsistency::UnknownResetAccount);
        }
        if !codes.insert(reset.code_sha256.as_str()) {
            return Err(Inconsistency::DuplicateResetDigest);
        }
        if !reset_accounts.insert(reset.account_id.as_str()) {
            return Err(Inconsistency::DuplicateResetAccount);
        }
    }
    invites::validate(document, &ids)?;
    Ok(AccountState {
        mode,
        owner,
        accounts,
    })
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

fn is_lowercase_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

impl<'de> Deserialize<'de> for UnambiguousJson {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<UnambiguousJson, D::Error> {
        deserializer
            .deserialize_any(UnambiguousJsonVisitor)
            .map(UnambiguousJson)
    }
}

impl<'de> Visitor<'de> for UnambiguousJsonVisitor {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("JSON without repeated object keys")
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Value, E> {
        Ok(Value::Bool(value))
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Value, E> {
        Ok(Value::from(value))
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Value, E> {
        Ok(Value::from(value))
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Value, E> {
        Ok(Value::from(value))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Value, E> {
        Ok(Value::from(value))
    }

    fn visit_unit<E: de::Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Value, A::Error> {
        let mut values = Vec::new();
        while let Some(UnambiguousJson(value)) = items.next_element()? {
            values.push(value);
        }
        Ok(Value::Array(values))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> Result<Value, A::Error> {
        let mut object = Map::new();
        while let Some((key, UnambiguousJson(value))) = entries.next_entry()? {
            if object.insert(key, value).is_some() {
                return Err(de::Error::custom("repeated object key"));
            }
        }
        Ok(Value::Object(object))
    }
}

impl From<StoreFileError> for AccountStoreError {
    fn from(error: StoreFileError) -> AccountStoreError {
        match error {
            StoreFileError::Corrupt => AccountStoreError::Malformed,
            StoreFileError::Unsynced(kind) => AccountStoreError::Unsynced(kind),
            error => AccountStoreError::Storage(StorageError(error)),
        }
    }
}

impl fmt::Display for AccountStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AccountStoreError::Username(error) => fmt::Display::fmt(error, f),
            AccountStoreError::Password(error) => fmt::Display::fmt(error, f),
            AccountStoreError::AlreadyInitialized => {
                f.write_str("multi-user accounts are already initialized")
            }
            AccountStoreError::UnsupportedVersion => {
                f.write_str("account store version is not supported")
            }
            AccountStoreError::Malformed => f.write_str("account store file is malformed"),
            AccountStoreError::Inconsistent(problem) => {
                write!(f, "account store is inconsistent: {problem}")
            }
            AccountStoreError::Storage(error) => fmt::Display::fmt(error, f),
            AccountStoreError::Unsynced(kind) => {
                fmt::Display::fmt(&StoreFileError::Unsynced(*kind), f)
            }
        }
    }
}

impl std::error::Error for AccountStoreError {}

impl fmt::Display for Inconsistency {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Inconsistency::InvalidAccountId => "an account id is invalid",
            Inconsistency::InvalidUsername => "an account username is invalid",
            Inconsistency::InvalidPasswordVerifier => "an account password verifier is invalid",
            Inconsistency::DuplicateAccountId => "account ids are not unique",
            Inconsistency::DuplicateUsername => "account usernames are not unique",
            Inconsistency::MissingOwner => "the owner account is missing",
            Inconsistency::UnknownOwner => "the owner account does not exist",
            Inconsistency::OwnerNotAdmin => "the owner account is not an admin",
            Inconsistency::InvalidSessionDigest => "a session token digest is invalid",
            Inconsistency::DuplicateSessionDigest => "session token digests are not unique",
            Inconsistency::UnknownSessionAccount => "a session account does not exist",
            Inconsistency::InvalidResetDigest => "a password reset code digest is invalid",
            Inconsistency::InvalidResetExpiry => "a password reset expiry is invalid",
            Inconsistency::DuplicateResetDigest => "password reset code digests are not unique",
            Inconsistency::DuplicateResetAccount => "an account has more than one password reset",
            Inconsistency::UnknownResetAccount => "a password reset account does not exist",
            Inconsistency::InvalidInviteId => "an invite id is invalid",
            Inconsistency::InvalidInviteDigest => "an invite code digest is invalid",
            Inconsistency::InvalidInviteProject => "an invite project is invalid",
            Inconsistency::InvalidInviteUses => "an invite use count is invalid",
            Inconsistency::InvalidInviteExpiry => "an invite expiry is invalid",
            Inconsistency::InvalidInviteAccess => "an invite role or starting access is invalid",
            Inconsistency::DuplicateInviteId => "invite ids are not unique",
            Inconsistency::DuplicateInviteDigest => "invite code digests are not unique",
            Inconsistency::InvalidPendingGrant => "a pending access grant is invalid",
            Inconsistency::UnknownPendingGrantAccount => {
                "a pending access grant account does not exist"
            }
            Inconsistency::DuplicatePendingGrant => {
                "an account has more than one pending access grant"
            }
        })
    }
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for StorageError {}
