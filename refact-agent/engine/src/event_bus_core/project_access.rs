use std::collections::BTreeSet;
use std::fmt;
use std::time::SystemTime;

use refact_auth_core::{
    AccountId, AccountRole, AccountStore, AdministrationActor, AdministrationError, InviteAccess,
    InviteError, InviteRedemption, PendingGrant, ProjectId, UsersService,
};
use refact_runtime_api::caller::AccountId as RuntimeAccountId;
use refact_runtime_api::resource_access::{Grant, ResourceKey};

use super::grant_store::{GrantStore, GrantStoreError, ProjectGrants};

pub struct ProjectAccess<'a> {
    accounts: &'a AccountStore,
    project: &'a ProjectId,
    grants: &'a GrantStore,
}

pub struct ProjectResources<'a> {
    pub project: &'a ProjectId,
    pub keys: &'a BTreeSet<ResourceKey>,
}

pub struct NamedAccess<'a> {
    users: UsersService<'a>,
    resources: ProjectResources<'a>,
    grants: &'a GrantStore,
}

#[derive(Debug, PartialEq, Eq)]
pub struct NamedGrant {
    pub account: AccountId,
    pub grant: Grant,
}

#[derive(Debug, PartialEq, Eq)]
pub struct GrantChange {
    pub project: ProjectId,
    pub account: AccountId,
    pub changed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProjectAccessError {
    Invite(InviteError),
    Administration(AdministrationError),
    Grants(GrantStoreError),
    PendingGrantMismatch,
    InactiveSession,
    UnknownResource,
    RequiresReplacement,
}

impl<'a> ProjectAccess<'a> {
    /// Both project and grants must come from the same trusted mount.
    pub fn new(accounts: &'a AccountStore, project: &'a ProjectId, grants: &'a GrantStore) -> Self {
        Self {
            accounts,
            project,
            grants,
        }
    }

    pub fn accept_invite(
        &self,
        code: &str,
        username: &str,
        password: &str,
        now: SystemTime,
    ) -> Result<InviteRedemption, ProjectAccessError> {
        let project = self.grants.project()?;
        let redemption =
            self.accounts
                .redeem_invite(code, self.project, username, password, now)?;
        self.finish_redemption(&project, redemption)
    }

    fn finish_redemption(
        &self,
        project: &ProjectGrants,
        redemption: InviteRedemption,
    ) -> Result<InviteRedemption, ProjectAccessError> {
        let session = redemption.session();
        let account = session.account();
        match (account.role(), redemption.grant()) {
            (AccountRole::Admin, None) => {}
            (AccountRole::User, Some(pending))
                if pending.account() == account.id() && pending.project() == self.project =>
            {
                self.publish_pending(project, pending)?;
            }
            _ => return Err(ProjectAccessError::PendingGrantMismatch),
        }
        let active = self
            .accounts
            .session_account(session.token().as_str())
            .map_err(InviteError::from)?;
        if !active.is_some_and(|current| {
            current.id() == account.id()
                && current.role() == account.role()
                && current.username().as_str() == account.username().as_str()
        }) {
            return Err(ProjectAccessError::InactiveSession);
        }
        Ok(redemption)
    }

    fn publish_pending(
        &self,
        project: &ProjectGrants,
        pending: &PendingGrant,
    ) -> Result<(), ProjectAccessError> {
        let id = runtime_id(pending.account())?;
        let grant = starting_grant(pending.access())?;
        // Keep the project lock through acknowledgement. Until then auth-core blocks sign-in.
        let locked = project.lock()?;
        let current = self
            .accounts
            .pending_grant(pending.account())
            .map_err(InviteError::from)?;
        if current.as_ref() != Some(pending) {
            return Err(ProjectAccessError::PendingGrantMismatch);
        }
        locked.replace(&id, Some(grant.clone()))?;
        if self.grants.grant(&id)? != Some(grant)
            || !self
                .accounts
                .complete_pending_grant(pending)
                .map_err(InviteError::from)?
        {
            return Err(ProjectAccessError::PendingGrantMismatch);
        }
        Ok(())
    }

    pub fn named<'b>(
        &self,
        actor: AdministrationActor<'b>,
        resources: ProjectResources<'b>,
    ) -> Result<NamedAccess<'b>, ProjectAccessError>
    where
        'a: 'b,
    {
        if resources.project != self.project {
            return Err(AdministrationError::ProjectMismatch.into());
        }
        Ok(NamedAccess {
            users: UsersService::new(self.accounts, actor, self.project),
            resources,
            grants: self.grants,
        })
    }
}

fn starting_grant(access: &InviteAccess) -> Result<Grant, InviteError> {
    match access {
        InviteAccess::Everything {} => Ok(Grant::Everything {}),
        InviteAccess::AllProject {} => Ok(Grant::AllProject {}),
        InviteAccess::Selected {
            keys,
        } => Ok(Grant::Selected {
            keys: keys
                .iter()
                .map(|key| key.parse())
                .collect::<Result<_, _>>()
                .map_err(|_| InviteError::InvalidAccess)?,
        }),
    }
}

fn runtime_id(account: &AccountId) -> Result<RuntimeAccountId, AdministrationError> {
    RuntimeAccountId::new(account.as_str()).ok_or(AdministrationError::UnknownAccount)
}

impl NamedAccess<'_> {
    pub fn snapshot(&self) -> Result<Vec<NamedGrant>, ProjectAccessError> {
        let accounts = self.users.list_accounts()?;
        let mut grants = self.grants.snapshot()?;
        Ok(accounts
            .into_iter()
            .filter(|user| user.capabilities.manage_access)
            .map(|user| {
                let account = user.account.id().clone();
                let grant = grants
                    .remove(account.as_str())
                    .unwrap_or_else(|| Grant::Selected {
                        keys: BTreeSet::new(),
                    });
                NamedGrant {
                    account,
                    grant,
                }
            })
            .collect())
    }

    pub fn replace(
        &self,
        target: &AccountId,
        grant: Grant,
    ) -> Result<GrantChange, ProjectAccessError> {
        self.update(target, |_| {
            if let Grant::Selected {
                keys,
            } = &grant
            {
                if !keys.is_subset(self.resources.keys) {
                    return Err(ProjectAccessError::UnknownResource);
                }
            }
            Ok(Some(grant))
        })
    }

    pub fn set_item(
        &self,
        target: &AccountId,
        key: &ResourceKey,
        shared: bool,
    ) -> Result<GrantChange, ProjectAccessError> {
        self.update(target, |current| {
            if !self.resources.keys.contains(key) {
                return Err(ProjectAccessError::UnknownResource);
            }
            let mut keys = match current {
                Some(Grant::Everything {} | Grant::AllProject {}) => {
                    return Err(ProjectAccessError::RequiresReplacement);
                }
                Some(Grant::Selected {
                    keys,
                }) => keys.clone(),
                None if !shared => return Ok(None),
                None => BTreeSet::new(),
            };
            if shared {
                keys.insert(key.clone());
            } else {
                keys.remove(key);
            }
            Ok(Some(Grant::Selected {
                keys,
            }))
        })
    }

    fn require_target(&self, target: &AccountId) -> Result<(), AdministrationError> {
        let user = self
            .users
            .list_accounts()?
            .into_iter()
            .find(|user| user.account.id() == target)
            .ok_or(AdministrationError::UnknownAccount)?;
        if !user.capabilities.manage_access {
            return Err(AdministrationError::Denied);
        }
        Ok(())
    }

    fn update(
        &self,
        target: &AccountId,
        change: impl FnOnce(Option<&Grant>) -> Result<Option<Grant>, ProjectAccessError>,
    ) -> Result<GrantChange, ProjectAccessError> {
        self.require_target(target)?;
        let id = runtime_id(target)?;
        let locked = self.grants.project()?.lock()?;
        let changed = locked.update(&id, |current| {
            self.require_target(target)?;
            change(current)
        })?;
        Ok(GrantChange {
            project: self.resources.project.clone(),
            account: target.clone(),
            changed,
        })
    }
}

impl From<GrantStoreError> for ProjectAccessError {
    fn from(error: GrantStoreError) -> Self {
        Self::Grants(error)
    }
}

impl From<InviteError> for ProjectAccessError {
    fn from(error: InviteError) -> Self {
        Self::Invite(error)
    }
}

impl From<AdministrationError> for ProjectAccessError {
    fn from(error: AdministrationError) -> Self {
        Self::Administration(error)
    }
}

impl fmt::Display for ProjectAccessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invite(error) => fmt::Display::fmt(error, f),
            Self::Administration(error) => fmt::Display::fmt(error, f),
            Self::Grants(error) => fmt::Display::fmt(error, f),
            Self::PendingGrantMismatch => {
                f.write_str("the pending grant does not match the redemption")
            }
            Self::InactiveSession => f.write_str("the redeemed session is no longer active"),
            Self::UnknownResource => f.write_str("the resource is not in this project"),
            Self::RequiresReplacement => {
                f.write_str("replace Everything before editing individual items")
            }
        }
    }
}

impl std::error::Error for ProjectAccessError {}

#[cfg(test)]
#[path = "project_access_tests.rs"]
mod tests;
