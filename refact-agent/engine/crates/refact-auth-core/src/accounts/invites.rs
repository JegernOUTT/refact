use std::collections::{BTreeSet, HashSet};
use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{
    encode, is_lowercase_hex, is_zero, load, AccountId, AccountRole, AccountStore,
    AccountStoreError, AccountSummary, Inconsistency, InviteAccessSummary, Loaded, MultiUserMode,
    NewSession, SignInError, StoredAccount, StoredDocument, StoredRole, UserInvite, DIGEST_LENGTH,
    ID_LENGTH,
};
use crate::password::{hash_password, PasswordError};
use crate::store_file::StoreFileError;
use crate::username::{Username, UsernameError};

const CODE_BYTES: usize = 32;
const USE_CHOICES: [u32; 2] = [1, 10];
const MAX_USES: u32 = 10;
const DAY: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_PROJECT_LENGTH: usize = 128;
const NANOS_PER_SECOND: u32 = 1_000_000_000;
const LATEST_DEADLINE: Duration = Duration::new(253_402_300_799, NANOS_PER_SECOND - 1);

pub struct InviteCode(String);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InviteId(String);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectId(String);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InviteExpiry {
    OneDay,
    SevenDays,
    Never,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum InviteAccess {
    Everything {},
    AllProject {},
    Selected { keys: BTreeSet<String> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InviteRole {
    Admin,
    User(InviteAccess),
}

#[derive(Debug)]
pub struct IssuedInvite {
    id: InviteId,
    code: InviteCode,
}

#[derive(Clone, Debug)]
pub struct InviteSummary {
    id: InviteId,
    project: ProjectId,
    role: AccountRole,
    uses_left: u32,
    expires_at: Option<Duration>,
}

#[derive(Clone, Debug)]
pub enum Invite {
    Usable(InviteSummary),
    Unavailable,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingGrant {
    account: AccountId,
    project: ProjectId,
    access: InviteAccess,
}

#[derive(Debug)]
pub struct InviteRedemption {
    session: NewSession,
    grant: Option<PendingGrant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InviteError {
    Disabled,
    InvalidUses,
    InvalidAccess,
    Unavailable,
    Username(UsernameError),
    UsernameTaken,
    Password(PasswordError),
    Clock,
    Randomness,
    Store(AccountStoreError),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredInvite {
    id: String,
    code_sha256: String,
    project: String,
    role: StoredRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    access: Option<InviteAccess>,
    uses_left: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expires_at: Option<u64>,
    #[serde(default, skip_serializing_if = "is_zero")]
    expires_at_nanos: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredPendingGrant {
    pub(super) account_id: String,
    project: String,
    access: InviteAccess,
}

impl AccountStore {
    pub fn issue_invite(
        &self,
        project: &ProjectId,
        role: InviteRole,
        uses: u32,
        expiry: InviteExpiry,
        now: SystemTime,
    ) -> Result<IssuedInvite, InviteError> {
        self.issue_invite_checked(project, role, uses, expiry, now, Loaded::invite_target)
    }

    pub(super) fn issue_invite_checked<E>(
        &self,
        project: &ProjectId,
        role: InviteRole,
        uses: u32,
        expiry: InviteExpiry,
        now: SystemTime,
        authorize: impl Fn(&Loaded) -> Result<(), E>,
    ) -> Result<IssuedInvite, E>
    where
        E: From<InviteError> + From<AccountStoreError> + From<StoreFileError>,
    {
        if !USE_CHOICES.contains(&uses) {
            return Err(InviteError::InvalidUses.into());
        }
        let (role, access) = match role {
            InviteRole::Admin => (StoredRole::Admin, None),
            InviteRole::User(access) if is_access(&access) => (StoredRole::User, Some(access)),
            InviteRole::User(_) => return Err(InviteError::InvalidAccess.into()),
        };
        let deadline = expiry
            .lifetime()
            .map(|lifetime| deadline(now, lifetime))
            .transpose()?;
        authorize(&load(self.file.read()?)?)?;
        let id = InviteId::generate();
        let code = InviteCode::generate()?;
        let invite = StoredInvite {
            id: id.0.clone(),
            code_sha256: code_digest(code.as_str()),
            project: project.0.clone(),
            role,
            access,
            uses_left: uses,
            expires_at: deadline.map(|deadline| deadline.as_secs()),
            expires_at_nanos: deadline.map_or(0, |deadline| deadline.subsec_nanos()),
        };
        self.update::<E>(|stored| {
            let loaded = load(stored)?;
            authorize(&loaded)?;
            let mut document = loaded.document;
            document.invites.push(invite);
            Ok(encode(document)?)
        })?;
        Ok(IssuedInvite {
            id,
            code,
        })
    }

    pub fn inspect_invite(
        &self,
        code: &str,
        project: &ProjectId,
        now: SystemTime,
    ) -> Result<Invite, AccountStoreError> {
        Ok(
            match load(self.file.read()?)?.invite_holder(code, project, now) {
                Some(invite) => Invite::Usable(invite.summary()),
                None => Invite::Unavailable,
            },
        )
    }

    pub fn list_invites(
        &self,
        project: &ProjectId,
        now: SystemTime,
    ) -> Result<Vec<InviteSummary>, AccountStoreError> {
        Ok(load(self.file.read()?)?
            .active_invites(project, now)
            .map(StoredInvite::summary)
            .collect())
    }

    pub fn revoke_invite(&self, id: &str) -> Result<bool, AccountStoreError> {
        let removed = self.revoke(|document| document.remove_invite(id, None))?;
        Ok(removed > 0)
    }

    pub fn redeem_invite(
        &self,
        code: &str,
        project: &ProjectId,
        username: &str,
        password: &str,
        now: SystemTime,
    ) -> Result<InviteRedemption, InviteError> {
        let loaded = load(self.file.read()?)?;
        let held = loaded
            .invite_holder(code, project, now)
            .ok_or(InviteError::Unavailable)?;
        let username = Username::parse(username).map_err(InviteError::Username)?;
        if loaded.username_taken(&username) {
            return Err(InviteError::UsernameTaken);
        }
        let password_hash = hash_password(password).map_err(InviteError::Password)?;
        let account = AccountSummary {
            id: AccountId::generate(),
            username,
            role: held.role.role(),
        };
        let grant = held.access.clone().map(|access| PendingGrant {
            account: account.id.clone(),
            project: project.clone(),
            access,
        });
        let invite = held.id.clone();
        let role = held.role;
        let (session, stored_session) = NewSession::mint(account)?;
        self.update::<InviteError>(|stored| {
            let loaded = load(stored)?;
            loaded
                .invite_holder(code, project, now)
                .filter(|held| held.id == invite)
                .ok_or(InviteError::Unavailable)?;
            if loaded.username_taken(session.account().username()) {
                return Err(InviteError::UsernameTaken);
            }
            let mut document = loaded.document;
            document.consume_invite(&invite);
            document.accounts.push(StoredAccount {
                id: session.account().id().as_str().to_owned(),
                username: session.account().username().as_str().to_owned(),
                role,
                password_hash,
            });
            document.browser_sessions.push(stored_session);
            if let Some(grant) = &grant {
                document.pending_grants.push(StoredPendingGrant {
                    account_id: grant.account.as_str().to_owned(),
                    project: grant.project.0.clone(),
                    access: grant.access.clone(),
                });
            }
            Ok(encode(document)?)
        })?;
        Ok(InviteRedemption {
            session,
            grant,
        })
    }

    pub fn pending_grant(
        &self,
        account: &AccountId,
    ) -> Result<Option<PendingGrant>, AccountStoreError> {
        Ok(load(self.file.read()?)?
            .document
            .pending_grants
            .iter()
            .find(|grant| grant.account_id == account.as_str())
            .map(|grant| PendingGrant {
                account: account.clone(),
                project: ProjectId(grant.project.clone()),
                access: grant.access.clone(),
            }))
    }

    pub fn complete_pending_grant(&self, grant: &PendingGrant) -> Result<bool, AccountStoreError> {
        let removed = self.revoke(|document| {
            let before = document.pending_grants.len();
            document.pending_grants.retain(|stored| {
                stored.account_id != grant.account.as_str()
                    || stored.project != grant.project.0
                    || stored.access != grant.access
            });
            before - document.pending_grants.len()
        })?;
        Ok(removed > 0)
    }
}

impl Loaded {
    pub(super) fn active_invites<'a>(
        &'a self,
        project: &'a ProjectId,
        now: SystemTime,
    ) -> impl Iterator<Item = &'a StoredInvite> {
        self.document.invites.iter().filter(move |invite| {
            self.state.mode == MultiUserMode::On && invite.is_available(project, now)
        })
    }

    fn invite_target(&self) -> Result<(), InviteError> {
        match self.state.mode {
            MultiUserMode::On => Ok(()),
            MultiUserMode::Off => Err(InviteError::Disabled),
        }
    }

    fn invite_holder(
        &self,
        code: &str,
        project: &ProjectId,
        now: SystemTime,
    ) -> Option<&StoredInvite> {
        if self.state.mode != MultiUserMode::On || !is_lowercase_hex(code, CODE_BYTES * 2) {
            return None;
        }
        let digest = code_digest(code);
        self.document
            .invites
            .iter()
            .find(|invite| invite.code_sha256 == digest)
            .filter(|invite| invite.is_available(project, now))
    }

    pub(super) fn is_provisional(&self, account: &str) -> bool {
        self.document
            .pending_grants
            .iter()
            .any(|grant| grant.account_id == account)
    }

    fn username_taken(&self, username: &Username) -> bool {
        self.state
            .accounts
            .iter()
            .any(|account| account.username.key() == username.key())
    }
}

impl StoredDocument {
    pub(super) fn remove_invite(&mut self, id: &str, project: Option<&ProjectId>) -> usize {
        let before = self.invites.len();
        self.invites.retain(|invite| {
            invite.id != id || project.is_some_and(|project| project.0 != invite.project)
        });
        before - self.invites.len()
    }

    fn consume_invite(&mut self, id: &str) {
        for invite in &mut self.invites {
            if invite.id == id {
                invite.uses_left -= 1;
            }
        }
        self.invites.retain(|invite| invite.uses_left > 0);
    }
}

impl StoredInvite {
    fn is_available(&self, project: &ProjectId, now: SystemTime) -> bool {
        if self.project != project.0 || self.uses_left == 0 {
            return false;
        }
        !self.deadline().is_some_and(|deadline| {
            now.duration_since(UNIX_EPOCH)
                .is_ok_and(|elapsed| elapsed >= deadline)
        })
    }

    fn deadline(&self) -> Option<Duration> {
        self.expires_at
            .map(|seconds| Duration::new(seconds, self.expires_at_nanos))
    }

    fn has_valid_expiry(&self) -> bool {
        match self.expires_at {
            None => self.expires_at_nanos == 0,
            Some(seconds) => {
                self.expires_at_nanos < NANOS_PER_SECOND
                    && Duration::new(seconds, self.expires_at_nanos) <= LATEST_DEADLINE
            }
        }
    }

    fn has_valid_access(&self) -> bool {
        match (self.role, &self.access) {
            (StoredRole::Admin, None) => true,
            (StoredRole::User, Some(access)) => is_access(access),
            _ => false,
        }
    }

    pub(super) fn user_invite(&self) -> UserInvite {
        let access = match &self.access {
            None | Some(InviteAccess::Everything {}) => InviteAccessSummary::Everything,
            Some(InviteAccess::AllProject {}) => InviteAccessSummary::AllProject,
            Some(InviteAccess::Selected {
                keys,
            }) => {
                let chats = keys.iter().filter(|key| key.starts_with("chat:")).count();
                InviteAccessSummary::Selected {
                    chats,
                    tasks: keys.len() - chats,
                }
            }
        };
        UserInvite {
            invite: self.summary(),
            access,
        }
    }

    fn summary(&self) -> InviteSummary {
        InviteSummary {
            id: InviteId(self.id.clone()),
            project: ProjectId(self.project.clone()),
            role: self.role.role(),
            uses_left: self.uses_left,
            expires_at: self.deadline(),
        }
    }
}

pub(super) fn validate(
    document: &StoredDocument,
    accounts: &HashSet<&str>,
) -> Result<(), Inconsistency> {
    let mut ids = HashSet::new();
    let mut codes = HashSet::new();
    for invite in &document.invites {
        if !is_lowercase_hex(&invite.id, ID_LENGTH) {
            return Err(Inconsistency::InvalidInviteId);
        }
        if !is_lowercase_hex(&invite.code_sha256, DIGEST_LENGTH) {
            return Err(Inconsistency::InvalidInviteDigest);
        }
        if !is_project(&invite.project) {
            return Err(Inconsistency::InvalidInviteProject);
        }
        if !(1..=MAX_USES).contains(&invite.uses_left) {
            return Err(Inconsistency::InvalidInviteUses);
        }
        if !invite.has_valid_expiry() {
            return Err(Inconsistency::InvalidInviteExpiry);
        }
        if !invite.has_valid_access() {
            return Err(Inconsistency::InvalidInviteAccess);
        }
        if !ids.insert(invite.id.as_str()) {
            return Err(Inconsistency::DuplicateInviteId);
        }
        if !codes.insert(invite.code_sha256.as_str()) {
            return Err(Inconsistency::DuplicateInviteDigest);
        }
    }
    let mut grantees = HashSet::new();
    for grant in &document.pending_grants {
        if AccountId::parse(&grant.account_id).is_none() {
            return Err(Inconsistency::InvalidAccountId);
        }
        if !is_project(&grant.project) || !is_access(&grant.access) {
            return Err(Inconsistency::InvalidPendingGrant);
        }
        if !accounts.contains(grant.account_id.as_str()) {
            return Err(Inconsistency::UnknownPendingGrantAccount);
        }
        if !grantees.insert(grant.account_id.as_str()) {
            return Err(Inconsistency::DuplicatePendingGrant);
        }
    }
    Ok(())
}

fn is_project(project: &str) -> bool {
    !project.is_empty()
        && project.len() <= MAX_PROJECT_LENGTH
        && project != "."
        && project != ".."
        && project
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn is_access(access: &InviteAccess) -> bool {
    match access {
        InviteAccess::Everything {} | InviteAccess::AllProject {} => true,
        InviteAccess::Selected {
            keys,
        } => keys.iter().all(|key| is_access_key(key)),
    }
}

fn is_access_key(key: &str) -> bool {
    key.split_once(':').is_some_and(|(kind, id)| {
        matches!(kind, "chat" | "task")
            && !id.is_empty()
            && !id.chars().any(|c| c.is_whitespace() || c.is_control())
    })
}

fn deadline(now: SystemTime, lifetime: Duration) -> Result<Duration, InviteError> {
    now.checked_add(lifetime)
        .and_then(|expires| expires.duration_since(UNIX_EPOCH).ok())
        .filter(|expires| *expires <= LATEST_DEADLINE)
        .ok_or(InviteError::Clock)
}

fn code_digest(code: &str) -> String {
    hex::encode(Sha256::digest(code.as_bytes()))
}

impl InviteCode {
    fn generate() -> Result<InviteCode, InviteError> {
        let mut bytes = [0; CODE_BYTES];
        getrandom::fill(&mut bytes).map_err(|_| InviteError::Randomness)?;
        Ok(InviteCode(hex::encode(bytes)))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl ProjectId {
    pub fn parse(value: &str) -> Option<ProjectId> {
        is_project(value).then(|| ProjectId(value.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl InviteExpiry {
    fn lifetime(self) -> Option<Duration> {
        match self {
            InviteExpiry::OneDay => Some(DAY),
            InviteExpiry::SevenDays => Some(7 * DAY),
            InviteExpiry::Never => None,
        }
    }
}

impl InviteId {
    fn generate() -> InviteId {
        InviteId(Uuid::new_v4().simple().to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl IssuedInvite {
    pub fn id(&self) -> &InviteId {
        &self.id
    }

    pub fn code(&self) -> &InviteCode {
        &self.code
    }
}

impl InviteSummary {
    pub fn id(&self) -> &InviteId {
        &self.id
    }

    pub fn project(&self) -> &ProjectId {
        &self.project
    }

    pub fn role(&self) -> AccountRole {
        self.role
    }

    pub fn uses_left(&self) -> u32 {
        self.uses_left
    }

    pub fn expires_at(&self) -> Option<Duration> {
        self.expires_at
    }
}

impl PendingGrant {
    pub fn account(&self) -> &AccountId {
        &self.account
    }

    pub fn project(&self) -> &ProjectId {
        &self.project
    }

    pub fn access(&self) -> &InviteAccess {
        &self.access
    }
}

impl InviteRedemption {
    pub fn session(&self) -> &NewSession {
        &self.session
    }

    pub fn grant(&self) -> Option<&PendingGrant> {
        self.grant.as_ref()
    }
}

impl fmt::Debug for InviteCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("InviteCode(..)")
    }
}

impl From<AccountStoreError> for InviteError {
    fn from(error: AccountStoreError) -> InviteError {
        InviteError::Store(error)
    }
}

impl From<StoreFileError> for InviteError {
    fn from(error: StoreFileError) -> InviteError {
        InviteError::Store(error.into())
    }
}

impl From<SignInError> for InviteError {
    fn from(error: SignInError) -> InviteError {
        match error {
            SignInError::Denied => InviteError::Unavailable,
            SignInError::Randomness => InviteError::Randomness,
            SignInError::Store(error) => InviteError::Store(error),
        }
    }
}

impl fmt::Display for InviteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InviteError::Disabled => f.write_str("multi-user accounts are not enabled"),
            InviteError::InvalidUses => f.write_str("the invite use count is invalid"),
            InviteError::InvalidAccess => f.write_str("the invite starting access is invalid"),
            InviteError::Unavailable => f.write_str("the invite link is unavailable"),
            InviteError::Username(error) => fmt::Display::fmt(error, f),
            InviteError::UsernameTaken => f.write_str("the username is already taken"),
            InviteError::Password(error) => fmt::Display::fmt(error, f),
            InviteError::Clock => f.write_str("the invite expiry cannot be represented"),
            InviteError::Randomness => f.write_str("secure randomness is unavailable"),
            InviteError::Store(error) => fmt::Display::fmt(error, f),
        }
    }
}

impl std::error::Error for InviteError {}
