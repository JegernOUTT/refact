use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use axum::http::StatusCode;
use refact_runtime_api::caller::{Account, AccountId, AccountRole, Caller, MultiUserMode};
use refact_runtime_api::resource_access::{Grant, ResourceId, ResourceKey};

use crate::app_state::AppState;
use crate::event_bus_core::grant_store::GrantStore;
use crate::files_in_workspace::{check_file_privacy_with_context, prepare_file_read_context};
use crate::http::multiuser::RequestIdentity;

use super::{workspace, Inventory, DENIED, UNAVAILABLE};

#[derive(Default)]
pub(crate) struct References {
    pub chats: BTreeSet<String>,
    pub tasks: BTreeSet<String>,
    pub files: BTreeSet<PathBuf>,
    pub browser: bool,
    pub apps: bool,
    pub buddy: bool,
}

struct Viewer {
    caller: Caller,
    grant: Option<Grant>,
}

pub(crate) struct Scope {
    viewer: Viewer,
    collaborators: Vec<Viewer>,
    inventory: Inventory,
    forbidden_files: HashSet<PathBuf>,
}

pub(crate) struct RecordScope<'a> {
    pub creator: Option<&'a str>,
    pub references: &'a References,
}

fn member(caller: &Caller) -> bool {
    matches!(caller, Caller::Account(account) if account.role == AccountRole::User)
}

impl Viewer {
    fn allows_project(&self, inventory: &Inventory) -> bool {
        !member(&self.caller)
            || self.grant.is_some()
            || inventory
                .choices
                .values()
                .any(|r| r.allowed(&self.caller, None))
    }

    fn allows(&self, inventory: &Inventory, record: &RecordScope<'_>) -> bool {
        let refs = record.references;
        let account = match &self.caller {
            Caller::Owner => return true,
            Caller::Account(account) if !refs.browser => account,
            _ => return false,
        };
        if account.role == AccountRole::Admin {
            return true;
        }
        if refs.apps || refs.buddy {
            return false;
        }
        if refs.chats.is_empty() && refs.tasks.is_empty() {
            return record.creator == Some(account.id.as_str())
                || matches!(self.grant, Some(Grant::Everything {}));
        }
        let allowed = |key: &ResourceKey| {
            inventory
                .choices
                .get(key)
                .is_some_and(|choice| choice.allowed(&self.caller, self.grant.as_ref()))
        };
        refs.chats
            .iter()
            .all(|id| inventory.key_for(id).is_some_and(allowed))
            && refs.tasks.iter().all(|id| {
                ResourceId::new(id.as_str()).is_some_and(|id| allowed(&ResourceKey::Task(id)))
            })
    }
}

impl Scope {
    pub(crate) async fn load<'a>(
        app: &AppState,
        identity: &RequestIdentity,
        root: &Path,
        records: impl IntoIterator<Item = &'a References>,
        updating: bool,
    ) -> Result<Self, StatusCode> {
        let paths: HashSet<_> = records
            .into_iter()
            .flat_map(|r| r.files.iter().cloned())
            .collect();
        let forbidden_files = if paths.is_empty() {
            HashSet::new()
        } else {
            let privacy = prepare_file_read_context(app.gcx.clone()).await;
            let root = root.to_owned();
            tokio::task::spawn_blocking(move || {
                paths
                    .into_iter()
                    .filter(|path| {
                        !dunce::simplified(path)
                            .strip_prefix(dunce::simplified(&root))
                            .is_ok_and(workspace::safe_relative)
                            || workspace::check_sync(&root, path, true).is_err()
                            || check_file_privacy_with_context(&privacy, path).is_err()
                    })
                    .collect()
            })
            .await
            .map_err(|_| UNAVAILABLE)?
        };
        let (viewer, mut collaborators) = Self::viewers(identity, root, updating).await?;
        let inventory = if member(&viewer.caller) || collaborators.iter().any(|v| member(&v.caller))
        {
            Inventory::load(app, root).await?
        } else {
            Inventory::default()
        };
        if !viewer.allows_project(&inventory) {
            return Err(DENIED);
        }
        collaborators.retain(|other| other.allows_project(&inventory));
        Ok(Self {
            viewer,
            collaborators,
            inventory,
            forbidden_files,
        })
    }

    async fn viewers(
        identity: &RequestIdentity,
        root: &Path,
        updating: bool,
    ) -> Result<(Viewer, Vec<Viewer>), StatusCode> {
        let caller = identity.caller.clone();
        let mut viewer = Viewer {
            caller,
            grant: None,
        };
        if identity.mode == MultiUserMode::Off || (!updating && !member(&viewer.caller)) {
            return Ok((viewer, Vec::new()));
        }
        let accounts = identity.accounts.clone();
        let actor_id = identity.account().map(|account| account.id().clone());
        let store = GrantStore::new(root).map_err(|_| UNAVAILABLE)?;
        tokio::task::spawn_blocking(move || {
            if let Caller::Account(account) = &viewer.caller {
                if account.role == AccountRole::User {
                    viewer.grant = store.grant(&account.id).map_err(|_| UNAVAILABLE)?;
                }
            }
            let mut other = Vec::new();
            if updating {
                let state = accounts.state().map_err(|_| UNAVAILABLE)?;
                if state.mode() != refact_auth_core::MultiUserMode::On {
                    return Err(DENIED);
                }
                for account in state.accounts() {
                    if actor_id.as_ref() == Some(account.id()) {
                        continue;
                    }
                    let id = AccountId::new(account.id().as_str()).ok_or(UNAVAILABLE)?;
                    let (role, grant) = match account.role() {
                        refact_auth_core::AccountRole::Admin => (AccountRole::Admin, None),
                        refact_auth_core::AccountRole::User => (
                            AccountRole::User,
                            store.grant(&id).map_err(|_| UNAVAILABLE)?,
                        ),
                    };
                    other.push(Viewer {
                        caller: Caller::Account(Account {
                            id,
                            role,
                        }),
                        grant,
                    });
                }
            }
            Ok((viewer, other))
        })
        .await
        .map_err(|_| UNAVAILABLE)?
    }

    pub(crate) fn allows(&self, record: &RecordScope<'_>) -> bool {
        self.viewer.allows(&self.inventory, record)
    }

    pub(crate) fn has_unavailable_files(&self, references: &References) -> bool {
        references
            .files
            .iter()
            .any(|path| self.file_unavailable(path))
    }

    pub(crate) fn file_unavailable(&self, path: &Path) -> bool {
        self.forbidden_files.contains(path)
    }

    pub(crate) fn preserves(&self, before: &RecordScope<'_>, after: &RecordScope<'_>) -> bool {
        self.collaborators.iter().all(|viewer| {
            !viewer.allows(&self.inventory, before) || viewer.allows(&self.inventory, after)
        })
    }
}
