use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use axum::http::StatusCode;
use refact_runtime_api::caller::{AccountRole, Caller};
use refact_runtime_api::resource_access::{Grant, ResourceId, ResourceKey};

use crate::app_state::AppState;
use crate::chat::SessionAccessBinding;
use crate::chat::trajectories::{self, ChatAccessMetadata};
use crate::tasks::storage::{self, PinnedTaskRead};

use super::{grant_for, AccessSnapshot, ResourceChoice, DENIED, UNAVAILABLE};

#[derive(Clone, Copy, Default)]
pub(super) enum LiveAccess {
    #[default]
    Session,
    Published,
}

#[derive(Default)]
pub(super) struct Inventory {
    pub(super) choices: BTreeMap<ResourceKey, ResourceChoice>,
    chats: BTreeMap<String, ResourceKey>,
    live_access: LiveAccess,
}

struct Chat {
    id: String,
    title: String,
    owner: Option<String>,
    task: Option<String>,
    root: Option<String>,
    parent: Option<String>,
}

impl Chat {
    fn stored(root: &Path, data: ChatAccessMetadata) -> Option<Self> {
        let source = dunce::simplified(&data.source_path);
        let base = root.join(".refact");
        if !source.starts_with(base.join("trajectories"))
            && !data.task_id.as_ref().is_some_and(|task| {
                source.starts_with(base.join("tasks").join(task).join("trajectories"))
            })
        {
            return None;
        }
        Some(Self {
            id: data.id,
            title: data.title,
            owner: data.created_by.map(|id| id.as_str().to_owned()),
            task: data.task_id,
            root: data.root_chat_id,
            parent: data.parent_id,
        })
    }

    fn live(root: &Path, id: &str, binding: SessionAccessBinding) -> Option<Self> {
        if binding.id != id {
            return None;
        }
        match binding.source_root.as_deref() {
            Some(source) if dunce::simplified(source) != root => return None,
            None if binding.task.is_none()
                && binding.parent.is_none()
                && binding.root.as_deref().is_none_or(|r| r == id) =>
            {
                return None
            }
            _ => {}
        }
        Some(Self {
            id: binding.id,
            title: binding.title,
            owner: binding.owner,
            task: binding.task,
            root: binding.root,
            parent: binding.parent,
        })
    }
}

impl Inventory {
    pub(super) fn for_list() -> Self {
        Self {
            live_access: LiveAccess::Published,
            ..Default::default()
        }
    }

    fn insert(&mut self, chat: Chat) -> Option<ResourceKey> {
        trajectories::validate_trajectory_id(&chat.id).ok()?;
        let key = if let Some(task) = chat.task {
            storage::validate_task_id(&task).ok()?;
            ResourceKey::Task(ResourceId::new(task)?)
        } else if let Some(ancestor) = chat.root.filter(|root| root != &chat.id).or(chat.parent) {
            trajectories::validate_trajectory_id(&ancestor).ok()?;
            ResourceKey::Chat(ResourceId::new(ancestor)?)
        } else {
            let key = ResourceKey::Chat(ResourceId::new(chat.id.clone())?);
            self.choices.insert(
                key.clone(),
                ResourceChoice {
                    key: key.clone(),
                    title: chat.title,
                    owner_account_id: chat.owner,
                },
            );
            key
        };
        self.chats.insert(chat.id, key.clone());
        Some(key)
    }

    async fn task(&mut self, app: &AppState, root: &Path, id: &str) -> Result<(), String> {
        let dir = storage::find_task_dir(app.gcx.clone(), id).await?;
        if dir != root.join(".refact/tasks").join(id) {
            return Err("Task outside project".into());
        }
        let meta = PinnedTaskRead::capture(dir).await?.load_meta(id).await?;
        let key = ResourceKey::Task(ResourceId::new(meta.id).ok_or("Invalid task id")?);
        self.choices.insert(
            key.clone(),
            ResourceChoice {
                key,
                title: meta.name,
                owner_account_id: meta.created_by.map(|owner| owner.as_str().to_owned()),
            },
        );
        Ok(())
    }

    pub(super) async fn load(app: &AppState, root: &Path) -> Result<Self, StatusCode> {
        let root = dunce::simplified(root);
        let mut result = Self::default();
        let task_dir = root.join(".refact/tasks");
        match tokio::fs::read_dir(&task_dir).await {
            Ok(mut dirs) => {
                while let Some(entry) = dirs.next_entry().await.map_err(|_| UNAVAILABLE)? {
                    let Some(id) = entry.file_name().to_str().map(str::to_owned) else {
                        continue;
                    };
                    if storage::validate_task_id(&id).is_ok()
                        && entry.file_type().await.map_err(|_| UNAVAILABLE)?.is_dir()
                    {
                        if let Err(error) = result.task(app, root, &id).await {
                            tracing::warn!(%error, "Ignoring unreadable task in access inventory");
                        }
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(UNAVAILABLE),
        }
        let disk = trajectories::list_chat_access_metadata(app.gcx.clone())
            .await
            .map_err(|_| UNAVAILABLE)?;
        let live = app.chat.sessions.access_bindings().await;
        let mut candidates = BTreeMap::new();
        for data in disk {
            if live.contains_key(&data.id) {
                continue;
            }
            candidates
                .entry(data.id.clone())
                .and_modify(|row: &mut Option<ChatAccessMetadata>| {
                    if row
                        .as_ref()
                        .is_some_and(|old| old.source_path != data.source_path)
                    {
                        *row = None;
                    }
                })
                .or_insert(Some(data));
        }
        for data in candidates.into_values().flatten() {
            if let Some(chat) = Chat::stored(root, data) {
                result.insert(chat);
            }
        }
        for (id, binding) in live {
            if let Some(chat) = binding.and_then(|binding| Chat::live(root, &id, binding)) {
                result.insert(chat);
            }
        }
        Ok(result)
    }

    // REST resolves only the requested resources, from the same live owner or restore
    // candidate as the handler. No session or trajectory is created by a lookup.
    pub(super) async fn resolve(
        &mut self,
        app: &AppState,
        root: &Path,
        mut key: ResourceKey,
    ) -> Result<(), StatusCode> {
        let root = dunce::simplified(root);
        let mut seen = BTreeSet::new();
        loop {
            if self.choices.contains_key(&key) {
                return Ok(());
            }
            let id = key.id().as_str();
            if matches!(key, ResourceKey::Task(_)) {
                return self.task(app, root, id).await.map_err(|_| DENIED);
            }
            if !seen.insert(id.to_owned()) {
                return Err(DENIED);
            }
            if let Some(parent) = self.chats.get(id) {
                key = parent.clone();
                continue;
            }
            trajectories::validate_trajectory_id(id).map_err(|_| DENIED)?;
            let chat = if let Some(owner) = app.chat.sessions.committed_session(id) {
                let binding = match self.live_access {
                    LiveAccess::Session => {
                        let session = owner.lock().await;
                        if !app.chat.sessions.is_committed_owner(id, &owner) {
                            return Err(DENIED);
                        }
                        SessionAccessBinding::of(&session)
                    }
                    LiveAccess::Published => app.chat.sessions.access_binding(id, &owner),
                };
                binding.and_then(|binding| Chat::live(root, id, binding))
            } else {
                let data = trajectories::load_chat_access_metadata(app.gcx.clone(), id)
                    .await
                    .map_err(|_| DENIED)?
                    .ok_or(DENIED)?;
                if data.id != id {
                    return Err(DENIED);
                }
                Chat::stored(root, data)
            };
            key = self.insert(chat.ok_or(DENIED)?).ok_or(DENIED)?;
        }
    }

    pub(super) fn key_for(&self, id: &str) -> Option<&ResourceKey> {
        let mut key = self.chats.get(id)?;
        for _ in 0..=self.chats.len() {
            if self.choices.contains_key(key) {
                return Some(key);
            }
            let ResourceKey::Chat(ancestor) = key else {
                return None;
            };
            key = self.chats.get(ancestor.as_str())?;
        }
        None
    }

    pub(super) fn snapshot(&self, caller: &Caller, grant: Option<&Grant>) -> AccessSnapshot {
        let allowed: BTreeSet<_> = self
            .choices
            .values()
            .filter(|choice| choice.allowed(caller, grant))
            .map(|choice| &choice.key)
            .collect();
        let project = match caller {
            Caller::Owner => true,
            Caller::Account(account) => {
                account.role == AccountRole::Admin || grant.is_some() || !allowed.is_empty()
            }
            Caller::Unauthenticated => false,
        };
        let tasks = allowed
            .iter()
            .filter_map(|key| match key {
                ResourceKey::Task(id) => Some(id.as_str().to_owned()),
                _ => None,
            })
            .collect();
        let chats = self
            .chats
            .keys()
            .filter_map(|id| {
                let key = self.key_for(id)?;
                allowed.contains(key).then(|| (id.clone(), key.clone()))
            })
            .collect();
        AccessSnapshot {
            chats,
            tasks,
            project,
            grant: grant.cloned(),
        }
    }

    pub(super) async fn require(&self, caller: &Caller, root: &Path) -> Result<(), StatusCode> {
        let grant = grant_for(caller, root).await?;
        if self.choices.is_empty()
            || self
                .choices
                .values()
                .any(|choice| !choice.allowed(caller, grant.as_ref()))
        {
            return Err(DENIED);
        }
        Ok(())
    }
}
