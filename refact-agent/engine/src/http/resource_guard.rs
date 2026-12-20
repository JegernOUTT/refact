use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use refact_runtime_api::caller::{AccountRole, Caller, MultiUserMode};
use refact_runtime_api::resource_access::{
    resource_access, Access, CreatedBy, Grant, Resource, ResourceId, ResourceKey,
};
use serde::Serialize;

use crate::app_state::AppState;
use crate::event_bus_core::grant_store::GrantStore;
use crate::http::multiuser::RequestIdentity;

mod inventory;
mod request;
pub mod workspace;
pub(crate) mod workspace_catalog;

#[cfg(test)]
mod tests;

use inventory::Inventory;

const DENIED: StatusCode = StatusCode::FORBIDDEN;
const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceChoice {
    pub key: ResourceKey,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_account_id: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AccessSnapshot {
    chats: BTreeMap<String, ResourceKey>,
    tasks: BTreeSet<String>,
    project: bool,
    grant: Option<Grant>,
}

impl AccessSnapshot {
    pub fn grant(&self) -> Option<&Grant> {
        self.grant.as_ref()
    }

    pub fn allows_chat(&self, id: &str) -> bool {
        self.chats.contains_key(id)
    }

    pub fn allows_task(&self, id: &str) -> bool {
        self.tasks.contains(id)
    }

    pub fn has_project_access(&self) -> bool {
        self.project
    }

    /// Every chat this snapshot lets its caller open.
    pub fn chat_ids(&self) -> impl Iterator<Item = &str> + '_ {
        self.chats.keys().map(String::as_str)
    }
}

impl ResourceChoice {
    pub fn allowed(&self, caller: &Caller, grant: Option<&Grant>) -> bool {
        let created_by = self
            .owner_account_id
            .as_deref()
            .and_then(refact_runtime_api::caller::AccountId::new)
            .map_or(CreatedBy::Unknown, CreatedBy::Account);
        let resource = Resource {
            key: self.key.clone(),
            created_by,
        };
        resource_access(caller, &resource, grant) == Access::Allow
    }
}

pub async fn choices(
    app: &AppState,
    identity: &RequestIdentity,
) -> Result<Vec<ResourceChoice>, StatusCode> {
    if identity.mode != MultiUserMode::On
        || identity.actor().is_none()
        || identity.project.is_none()
    {
        return Err(DENIED);
    }
    let root = identity.root.as_deref().ok_or(UNAVAILABLE)?;
    Ok(Inventory::load(app, root)
        .await?
        .choices
        .into_values()
        .collect())
}

async fn grant_for(caller: &Caller, root: &Path) -> Result<Option<Grant>, StatusCode> {
    let Caller::Account(account) = caller else {
        return Ok(None);
    };
    if account.role != AccountRole::User {
        return Ok(None);
    }
    let store = GrantStore::new(root).map_err(|_| UNAVAILABLE)?;
    let id = account.id.clone();
    tokio::task::spawn_blocking(move || store.grant(&id))
        .await
        .map_err(|_| UNAVAILABLE)?
        .map_err(|_| UNAVAILABLE)
}

/// Project picker only: read durable membership under a registered root without an AppState.
/// This is not an item authorization result and never supersedes a live worker.
pub async fn stored_member(caller: &Caller, root: &Path) -> Result<bool, StatusCode> {
    use crate::chat::trajectories::{real_dir_tree_exists, stored_project_chat_owner};
    use crate::tasks::storage::{validate_task_id, PinnedTaskRead};

    let Caller::Account(account) = caller else {
        return Err(DENIED);
    };
    if account.role != AccountRole::User {
        return Err(DENIED);
    }
    let root = dunce::simplified(root);
    if grant_for(caller, root).await?.is_some() {
        return Ok(true);
    }
    let tasks = root.join(".refact/tasks");
    if real_dir_tree_exists(&tasks)
        .await
        .map_err(|_| UNAVAILABLE)?
    {
        let mut entries = tokio::fs::read_dir(&tasks).await.map_err(|_| UNAVAILABLE)?;
        while let Some(entry) = entries.next_entry().await.map_err(|_| UNAVAILABLE)? {
            let Ok(id) = entry.file_name().into_string() else {
                continue;
            };
            if validate_task_id(&id).is_err()
                || !entry.file_type().await.map_err(|_| UNAVAILABLE)?.is_dir()
            {
                continue;
            }
            if let Ok(pin) = PinnedTaskRead::capture(entry.path()).await {
                if pin.load_meta(&id).await.is_ok_and(|meta| {
                    meta.created_by
                        .is_some_and(|owner| owner.as_str() == account.id.as_str())
                }) {
                    return Ok(true);
                }
            }
        }
    }
    stored_project_chat_owner(root, account.id.as_str())
        .await
        .map_err(|_| UNAVAILABLE)
}

pub async fn member(app: &AppState, caller: &Caller, root: &Path) -> Result<(), StatusCode> {
    if grant_for(caller, root).await?.is_some()
        || Inventory::load(app, root)
            .await?
            .snapshot(caller, None)
            .has_project_access()
    {
        Ok(())
    } else {
        Err(DENIED)
    }
}

pub async fn access_for(
    app: &AppState,
    caller: &Caller,
    root: &Path,
) -> Result<AccessSnapshot, StatusCode> {
    let inventory = Inventory::load(app, root).await?;
    let grant = grant_for(caller, root).await?;
    Ok(inventory.snapshot(caller, grant.as_ref()))
}

/// The resource governing access to one chat of the project under `root`, resolved the way a
/// REST lookup is: from the committed live owner or the stored metadata, creating no session or
/// trajectory. `DENIED` when the chat does not belong to this project.
pub async fn project_chat(
    app: &AppState,
    root: &Path,
    chat_id: &str,
) -> Result<ResourceChoice, StatusCode> {
    resolve_chat(Inventory::default(), app, root, chat_id).await
}

/// Read-only list projection: a live owner masks disk even if its access
/// binding is not yet published. Never wait for the chat's session lock.
pub(crate) async fn listed_chat(
    app: &AppState,
    root: &Path,
    chat_id: &str,
) -> Result<ResourceChoice, StatusCode> {
    resolve_chat(Inventory::for_list(), app, root, chat_id).await
}

async fn resolve_chat(
    mut inventory: Inventory,
    app: &AppState,
    root: &Path,
    chat_id: &str,
) -> Result<ResourceChoice, StatusCode> {
    let key = ResourceKey::Chat(ResourceId::new(chat_id).ok_or(DENIED)?);
    inventory.resolve(app, root, key).await?;
    let key = inventory.key_for(chat_id).ok_or(DENIED)?;
    inventory.choices.get(key).cloned().ok_or(DENIED)
}

/// Whether each of `callers` may open `choice` now, each judged with its current grant.
pub async fn readers(
    choice: &ResourceChoice,
    root: &Path,
    callers: &[Caller],
) -> Result<Vec<bool>, StatusCode> {
    let mut allowed = Vec::with_capacity(callers.len());
    for caller in callers {
        let grant = grant_for(caller, root).await?;
        allowed.push(choice.allowed(caller, grant.as_ref()));
    }
    Ok(allowed)
}

pub async fn authorize_request(
    app: &AppState,
    identity: &RequestIdentity,
    template: &str,
    request: &mut Request<Body>,
) -> Result<(), StatusCode> {
    let Caller::Account(account) = &identity.caller else {
        return Err(DENIED);
    };
    if identity.mode != MultiUserMode::On
        || account.role != AccountRole::User
        || identity.account().map(|summary| summary.id().as_str()) != Some(account.id.as_str())
        || identity.project.is_none()
    {
        return Err(DENIED);
    }
    let root = identity.root.as_deref().ok_or(DENIED)?;
    request::authorize(app, &identity.caller, root, template, request).await
}
