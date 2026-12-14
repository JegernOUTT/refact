use std::time::{Duration, SystemTime};

use super::{
    load, reset_links, AccountId, AccountRole, AccountStore, AccountSummary, AdministrationActor,
    AdministrationError, InviteError, InviteExpiry, InviteRole, InviteSummary, IssuedInvite,
    Loaded, MultiUserMode, ProjectId, ResetCode,
};

pub struct UsersService<'a> {
    store: &'a AccountStore,
    actor: AdministrationActor<'a>,
    project: Option<&'a ProjectId>,
}

#[derive(Debug)]
pub struct UserAccount {
    pub account: AccountSummary,
    pub owner: bool,
    pub is_self: bool,
    pub provisional: bool,
    pub capabilities: AccountCapabilities,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccountCapabilities {
    pub change_role: bool,
    pub reset_password: bool,
    pub remove: bool,
    pub manage_access: bool,
}

#[derive(Debug)]
pub struct UserInvite {
    pub invite: InviteSummary,
    pub access: InviteAccessSummary,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InviteAccessSummary {
    Everything,
    AllProject,
    Selected { chats: usize, tasks: usize },
}

#[derive(Debug)]
pub struct IssuedResetLink {
    pub code: ResetCode,
    pub expires_at: Duration,
}

impl<'a> UsersService<'a> {
    pub fn new(
        store: &'a AccountStore,
        actor: AdministrationActor<'a>,
        project: &'a ProjectId,
    ) -> Self {
        Self {
            store,
            actor,
            project: Some(project),
        }
    }

    pub fn accounts_only(store: &'a AccountStore, actor: AdministrationActor<'a>) -> Self {
        Self {
            store,
            actor,
            project: None,
        }
    }

    fn project(&self) -> Result<&ProjectId, AdministrationError> {
        self.project.ok_or(AdministrationError::ProjectMismatch)
    }

    fn read(&self) -> Result<Loaded, AdministrationError> {
        let loaded = load(self.store.file.read()?)?;
        loaded.require_administrator(self.actor)?;
        Ok(loaded)
    }

    pub fn list_accounts(&self) -> Result<Vec<UserAccount>, AdministrationError> {
        let loaded = self.read()?;
        Ok(loaded
            .state
            .accounts()
            .iter()
            .map(|account| {
                let id = account.id();
                let provisional = loaded.is_provisional(id.as_str());
                let remove = loaded.target_protection(self.actor, id).is_none();
                let active = remove && !provisional;
                UserAccount {
                    account: account.clone(),
                    owner: loaded.state.owner() == Some(id),
                    is_self: self.actor == AdministrationActor::VerifiedAccount(id),
                    provisional,
                    capabilities: AccountCapabilities {
                        change_role: active,
                        reset_password: active,
                        remove,
                        manage_access: self.project.is_some()
                            && active
                            && account.role() == AccountRole::User,
                    },
                }
            })
            .collect())
    }

    pub fn change_role(
        &self,
        target: &AccountId,
        role: AccountRole,
    ) -> Result<(), AdministrationError> {
        self.store.change_role(self.actor, target, role)
    }

    pub fn remove_account(&self, target: &AccountId) -> Result<(), AdministrationError> {
        self.store.remove_account(self.actor, target)
    }

    pub fn issue_reset_link(
        &self,
        target: &AccountId,
        now: SystemTime,
    ) -> Result<IssuedResetLink, AdministrationError> {
        let expires_at = reset_links::expiry(now).map_err(AdministrationError::Reset)?;
        let code = ResetCode::generate().map_err(AdministrationError::Reset)?;
        let digest = code.digest();
        self.store
            .manage_active_account(self.actor, target, |loaded, _| {
                loaded.document.replace_reset(target, digest, expires_at);
                Ok(())
            })?;
        Ok(IssuedResetLink {
            code,
            expires_at,
        })
    }

    pub fn sign_out_everywhere(&self, target: &AccountId) -> Result<(), AdministrationError> {
        self.store
            .manage_active_account(self.actor, target, |loaded, _| {
                loaded.document.remove_account_sessions(target);
                Ok(())
            })
    }

    pub fn list_invites(&self, now: SystemTime) -> Result<Vec<UserInvite>, AdministrationError> {
        Ok(self
            .read()?
            .active_invites(self.project()?, now)
            .map(|invite| invite.user_invite())
            .collect())
    }

    pub fn create_invite(
        &self,
        request_project: &ProjectId,
        role: InviteRole,
        uses: u32,
        expiry: InviteExpiry,
        now: SystemTime,
    ) -> Result<IssuedInvite, AdministrationError> {
        if request_project != self.project()? {
            return Err(AdministrationError::ProjectMismatch);
        }
        self.store
            .issue_invite_checked(request_project, role, uses, expiry, now, |loaded| {
                loaded.require_administrator(self.actor)
            })
    }

    pub fn revoke_invite(&self, id: &str) -> Result<(), AdministrationError> {
        let project = self.project()?;
        self.store.administer(self.actor, |loaded| {
            if loaded.document.remove_invite(id, Some(project)) == 0 {
                return Err(AdministrationError::Invite(InviteError::Unavailable));
            }
            Ok(())
        })
    }

    pub fn set_mode(&self, mode: MultiUserMode) -> Result<(), AdministrationError> {
        self.store.set_mode(self.actor, mode)
    }
}
