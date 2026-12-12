use std::fmt;

use super::{
    encode, load, AccountId, AccountRole, AccountStore, AccountStoreError, InviteError, Loaded,
    MultiUserMode, ResetLinkError, StoredMode, StoredRole,
};
use crate::store_file::StoreFileError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdministrationActor<'a> {
    VerifiedHostOwner,
    VerifiedAccount(&'a AccountId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdministrationError {
    Uninitialized,
    Disabled,
    Denied,
    OwnerProtected,
    SelfTarget,
    UnknownAccount,
    Provisional,
    ProjectMismatch,
    Invite(InviteError),
    Reset(ResetLinkError),
    Store(AccountStoreError),
}

impl AccountStore {
    pub fn change_role(
        &self,
        actor: AdministrationActor<'_>,
        target: &AccountId,
        role: AccountRole,
    ) -> Result<(), AdministrationError> {
        self.manage_active_account(actor, target, |loaded, index| {
            loaded.document.accounts[index].role = match role {
                AccountRole::Admin => StoredRole::Admin,
                AccountRole::User => StoredRole::User,
            };
            Ok(())
        })
    }

    pub fn remove_account(
        &self,
        actor: AdministrationActor<'_>,
        target: &AccountId,
    ) -> Result<(), AdministrationError> {
        self.manage_account(actor, target, |loaded, index| {
            let document = &mut loaded.document;
            document.accounts.remove(index);
            document.remove_account_sessions(target);
            document
                .password_resets
                .retain(|reset| reset.account_id != target.as_str());
            document
                .pending_grants
                .retain(|grant| grant.account_id != target.as_str());
            Ok(())
        })
    }

    pub fn set_mode(
        &self,
        actor: AdministrationActor<'_>,
        mode: MultiUserMode,
    ) -> Result<(), AdministrationError> {
        self.update::<AdministrationError>(|stored| {
            let mut loaded = load(stored)?;
            if loaded.state.owner().is_none() {
                return Err(AdministrationError::Uninitialized);
            }
            loaded.document.mode = match mode {
                MultiUserMode::Off => {
                    loaded.require_administrator(actor)?;
                    StoredMode::Off
                }
                MultiUserMode::On if actor == AdministrationActor::VerifiedHostOwner => {
                    StoredMode::On
                }
                MultiUserMode::On => return Err(AdministrationError::Denied),
            };
            Ok(encode(loaded.document)?)
        })?;
        Ok(())
    }

    pub(super) fn manage_active_account(
        &self,
        actor: AdministrationActor<'_>,
        target: &AccountId,
        change: impl FnOnce(&mut Loaded, usize) -> Result<(), AdministrationError>,
    ) -> Result<(), AdministrationError> {
        self.manage_account(actor, target, |loaded, index| {
            if loaded.is_provisional(target.as_str()) {
                return Err(AdministrationError::Provisional);
            }
            change(loaded, index)
        })
    }

    pub(super) fn manage_account(
        &self,
        actor: AdministrationActor<'_>,
        target: &AccountId,
        change: impl FnOnce(&mut Loaded, usize) -> Result<(), AdministrationError>,
    ) -> Result<(), AdministrationError> {
        self.administer(actor, |loaded| {
            if let Some(reason) = loaded.target_protection(actor, target) {
                return Err(reason);
            }
            let index = loaded
                .document
                .accounts
                .iter()
                .position(|account| account.id == target.as_str())
                .ok_or(AdministrationError::UnknownAccount)?;
            change(loaded, index)
        })
    }

    pub(super) fn administer(
        &self,
        actor: AdministrationActor<'_>,
        change: impl FnOnce(&mut Loaded) -> Result<(), AdministrationError>,
    ) -> Result<(), AdministrationError> {
        self.update::<AdministrationError>(|stored| {
            let mut loaded = load(stored)?;
            loaded.require_administrator(actor)?;
            change(&mut loaded)?;
            Ok(encode(loaded.document)?)
        })?;
        Ok(())
    }
}

impl Loaded {
    pub(super) fn target_protection(
        &self,
        actor: AdministrationActor<'_>,
        target: &AccountId,
    ) -> Option<AdministrationError> {
        if self.state.owner() == Some(target) {
            Some(AdministrationError::OwnerProtected)
        } else if actor == AdministrationActor::VerifiedAccount(target) {
            Some(AdministrationError::SelfTarget)
        } else {
            None
        }
    }

    pub(super) fn require_administrator(
        &self,
        actor: AdministrationActor<'_>,
    ) -> Result<(), AdministrationError> {
        if self.state.mode() != MultiUserMode::On {
            return Err(AdministrationError::Disabled);
        }
        if let AdministrationActor::VerifiedAccount(id) = actor {
            let admin = self
                .state
                .accounts()
                .iter()
                .any(|account| account.id() == id && account.role() == AccountRole::Admin);
            if !admin || self.is_provisional(id.as_str()) {
                return Err(AdministrationError::Denied);
            }
        }
        Ok(())
    }
}

impl From<InviteError> for AdministrationError {
    fn from(error: InviteError) -> Self {
        Self::Invite(error)
    }
}

impl From<AccountStoreError> for AdministrationError {
    fn from(error: AccountStoreError) -> Self {
        Self::Store(error)
    }
}

impl From<StoreFileError> for AdministrationError {
    fn from(error: StoreFileError) -> Self {
        Self::Store(error.into())
    }
}

impl fmt::Display for AdministrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Uninitialized => f.write_str("the owner account has not been created"),
            Self::Disabled => f.write_str("multi-user accounts are not enabled"),
            Self::Denied => f.write_str("this operation is not permitted"),
            Self::OwnerProtected => f.write_str("the owner account is protected"),
            Self::SelfTarget => f.write_str("you cannot administer your own account"),
            Self::UnknownAccount => f.write_str("the account does not exist"),
            Self::Provisional => f.write_str("the account is awaiting its access grant"),
            Self::ProjectMismatch => f.write_str("the project does not match the current mount"),
            Self::Invite(error) => fmt::Display::fmt(error, f),
            Self::Reset(error) => fmt::Display::fmt(error, f),
            Self::Store(error) => fmt::Display::fmt(error, f),
        }
    }
}

impl std::error::Error for AdministrationError {}
