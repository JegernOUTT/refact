//! Short, stable, project-unique chat aliases such as `fern-27`. An alias only names a chat:
//! it is resolved to the chat ID before any check runs and never grants authority. Each alias
//! is assigned once, recorded in the project, and survives title changes.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use refact_core::chat_types::{AgentEndpoint, AgentRoute};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};

const WORDS: &[&str] = &[
    "alder", "ash", "aster", "bay", "birch", "brook", "cedar", "clover", "cove", "dew", "dune",
    "elm", "ember", "fern", "finch", "fir", "flint", "frost", "glade", "grove", "heath", "heron",
    "iris", "ivy", "jade", "juniper", "kelp", "lark", "laurel", "lichen", "lotus", "maple",
    "marsh", "mint", "moor", "moss", "nettle", "oak", "opal", "otter", "pebble", "pine", "plume",
    "quartz", "quill", "rain", "reed", "river", "robin", "rook", "rush", "sage", "shale", "sorrel",
    "spruce", "stone", "swift", "thyme", "tide", "vale", "vine", "willow", "wren", "yarrow",
];

#[derive(Default, Serialize, Deserialize)]
struct Registry {
    #[serde(default)]
    aliases: BTreeMap<String, String>,
}

fn registry_path(root: &Path) -> PathBuf {
    root.join(".refact").join("chat-aliases.json")
}

/// Whether a chat reference is spelled like an alias rather than a chat ID.
pub fn looks_like_alias(value: &str) -> bool {
    let Some((word, number)) = value.split_once('-') else {
        return false;
    };
    !word.is_empty()
        && word.bytes().all(|byte| byte.is_ascii_lowercase())
        && (2..=8).contains(&number.len())
        && number.bytes().all(|byte| byte.is_ascii_digit())
}

/// Candidate aliases for a chat, shortest first; later ones only resolve collisions.
fn candidates(chat_id: &str) -> impl Iterator<Item = String> {
    let digest = Sha256::digest(chat_id.as_bytes());
    let word = WORDS[usize::from(digest[0]) % WORDS.len()];
    let mut number = [0u8; 8];
    number.copy_from_slice(&digest[8..16]);
    let number = u64::from_be_bytes(number);
    (2u32..=8).map(move |digits| {
        let value = number % 10u64.pow(digits);
        format!("{word}-{value:0width$}", width = digits as usize)
    })
}

/// One of the project's small files about its chats; a missing one is empty.
pub(super) trait ChatRegistry: Default + Serialize + DeserializeOwned {
    /// What errors call it.
    const NAME: &'static str;
}

impl ChatRegistry for Registry {
    const NAME: &'static str = "chat alias registry";
}

pub(super) async fn read<T: ChatRegistry>(path: &Path) -> Result<T, String> {
    match tokio::fs::read(path).await {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|error| format!("{} is unreadable: {error}", T::NAME)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(error) => Err(format!("{} is unavailable: {error}", T::NAME)),
    }
}

pub(super) async fn write<T: ChatRegistry>(path: &Path, registry: &T) -> Result<(), String> {
    let name = T::NAME;
    let parent = path
        .parent()
        .ok_or_else(|| format!("{name} has no folder"))?;
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|error| format!("{name} folder is unavailable: {error}"))?;
    let bytes = serde_json::to_vec_pretty(registry).map_err(|error| error.to_string())?;
    let staged = path.with_extension(format!("json.{}.tmp", uuid::Uuid::new_v4()));
    tokio::fs::write(&staged, bytes)
        .await
        .map_err(|error| format!("{name} could not be written: {error}"))?;
    tokio::fs::rename(&staged, path).await.map_err(|error| {
        let _ = std::fs::remove_file(&staged);
        format!("{name} could not be written: {error}")
    })
}

fn registry_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(Default::default)
}

/// Engines sharing a project serialize alias assignment on a lock file next to the registry.
pub(super) async fn lock_registry<T: ChatRegistry>(
    path: &Path,
) -> Result<super::persistence::SourceLock, String> {
    let name = T::NAME;
    let parent = path
        .parent()
        .ok_or_else(|| format!("{name} has no folder"))?;
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|error| format!("{name} folder is unavailable: {error}"))?;
    let lock = path.with_extension("lock");
    for delay_ms in [5, 10, 20, 40, 80, 160, 320, 640] {
        let attempt = lock.clone();
        match tokio::task::spawn_blocking(move || super::persistence::source_lock(&attempt))
            .await
            .map_err(|_| format!("{name} lock is unavailable"))?
        {
            Ok(guard) => return Ok(guard),
            Err(refact_runtime_api::event_bus::payload::ChatPersistenceFailure::SourceBusy) => {
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
            }
            Err(reason) => return Err(format!("{name} lock is unavailable: {reason:?}")),
        }
    }
    Err(format!("{name} is busy; retry"))
}

/// Aliases for chats of the project at `root`, assigning and recording any missing ones.
pub async fn aliases_for(
    root: &Path,
    chat_ids: &[String],
) -> Result<HashMap<String, String>, String> {
    let _serialized = registry_lock().lock().await;
    let path = registry_path(root);
    let _locked = lock_registry::<Registry>(&path).await?;
    let mut registry: Registry = read(&path).await?;
    let mut by_chat: HashMap<String, String> = registry
        .aliases
        .iter()
        .map(|(alias, chat)| (chat.clone(), alias.clone()))
        .collect();
    let mut changed = false;
    for chat_id in chat_ids {
        if chat_id.is_empty() || by_chat.contains_key(chat_id) {
            continue;
        }
        let alias = candidates(chat_id)
            .find(|candidate| !registry.aliases.contains_key(candidate))
            .ok_or("no free chat alias")?;
        registry.aliases.insert(alias.clone(), chat_id.clone());
        by_chat.insert(chat_id.clone(), alias);
        changed = true;
    }
    if changed {
        write(&path, &registry).await?;
    }
    Ok(chat_ids
        .iter()
        .filter_map(|chat_id| {
            by_chat
                .get(chat_id)
                .map(|alias| (chat_id.clone(), alias.clone()))
        })
        .collect())
}

pub async fn route(
    root: &Path,
    kind: &str,
    from: (&str, Option<&str>),
    to: (&str, Option<&str>),
) -> Result<AgentRoute, String> {
    let aliases = aliases_for(root, &[from.0.to_owned(), to.0.to_owned()]).await?;
    let endpoint = |(chat_id, agent_id): (&str, Option<&str>)| -> Result<AgentEndpoint, String> {
        let alias = aliases.get(chat_id).ok_or("chat alias unavailable")?;
        if !looks_like_alias(alias) {
            return Err("invalid chat alias".into());
        }
        Ok(AgentEndpoint {
            chat_id: chat_id.into(),
            alias: alias.clone(),
            agent_id: agent_id.map(str::to_owned),
        })
    };
    Ok(AgentRoute {
        kind: kind.into(),
        from: endpoint(from)?,
        to: endpoint(to)?,
        question_id: None,
        status: None,
    })
}

pub async fn task_route(
    gcx: std::sync::Arc<crate::global_context::GlobalContext>,
    task_id: &str,
    kind: &str,
    from: (&str, Option<&str>),
    to: (&str, Option<&str>),
) -> Result<AgentRoute, String> {
    let dir = crate::tasks::storage::find_task_dir(gcx.clone(), task_id).await?;
    let root = match crate::coordination::board_index::project_root(&dir) {
        Some(root) => root.to_owned(),
        None => crate::coordination::roots::resolve_source_workspace_root(gcx, None).await?,
    };
    route(&root, kind, from, to).await
}

// The registry only sets child_chat_id once the runner starts. A queued child
// already has an immutable chat id in its accepted launch.
async fn background_chat_id(
    app: &crate::app_state::AppState,
    agent_id: &str,
    root: &Path,
) -> Result<String, String> {
    let record = app.agents.get_any(agent_id).await?;
    if let Some(id) = record.child_chat_id {
        return Ok(id);
    }
    #[derive(Deserialize)]
    struct Launch {
        config: Child,
    }
    #[derive(Deserialize)]
    struct Child {
        chat_id: String,
    }
    let limits = crate::runtime_settings::coordination_for_project(root).await?;
    let launch = app
        .agents
        .accepted_launch(
            &record.parent_chat_id,
            agent_id,
            limits.launch_context_bytes,
        )
        .await?;
    Ok(launch.decode::<Launch>()?.config.chat_id)
}

pub async fn background_route(
    app: &crate::app_state::AppState,
    kind: &str,
    from: (Option<&str>, Option<&str>),
    to: (Option<&str>, Option<&str>),
) -> Option<AgentRoute> {
    let result = async {
        let mut root = from
            .1
            .or(to.1)
            .and_then(|id| app.agent_executions.saved_scope(id));
        if root.is_none() {
            for chat in [from.0, to.0].into_iter().flatten() {
                if let Some(session) = app.chat.sessions.committed_session(chat) {
                    root = session.lock().await.work_project_root.clone();
                    if root.is_some() {
                        break;
                    }
                }
            }
        }
        let root = match root {
            Some(root) => root,
            None => {
                let dirs = crate::files_correction::get_project_dirs(app.gcx.clone()).await;
                let [root] = dirs.as_slice() else {
                    return Err("agent project unavailable".to_owned());
                };
                root.clone()
            }
        };
        let endpoint = |(chat, agent): (Option<&str>, Option<&str>)| {
            let chat = chat.map(str::to_owned);
            let agent = agent.map(str::to_owned);
            let root = &root;
            async move {
                let chat = match chat {
                    Some(chat) => chat,
                    None => {
                        background_chat_id(app, agent.as_deref().ok_or("agent id missing")?, root)
                            .await?
                    }
                };
                let agent = match agent {
                    Some(agent) => Some(agent),
                    None => app.agents.find_agent_id_by_child_chat_id(&chat).await,
                };
                Ok::<_, String>((chat, agent))
            }
        };
        let from = endpoint(from).await?;
        let to = endpoint(to).await?;
        route(
            &root,
            kind,
            (&from.0, from.1.as_deref()),
            (&to.0, to.1.as_deref()),
        )
        .await
    }
    .await;
    match result {
        Ok(route) => Some(route),
        Err(error) => {
            // Legacy records can predate both accepted launches and scoped chat ids.
            tracing::warn!(%kind, %error, "agent route unavailable; preserving the original delivery");
            None
        }
    }
}

/// The alias of one chat of the project at `root`, assigned on first use.
pub async fn alias_for(root: &Path, chat_id: &str) -> Result<String, String> {
    aliases_for(root, &[chat_id.to_owned()])
        .await?
        .remove(chat_id)
        .ok_or_else(|| "chat alias unavailable".to_owned())
}

/// The chat ID an alias names in the project at `root`, if it was ever assigned.
pub async fn resolve(root: &Path, alias: &str) -> Option<String> {
    read::<Registry>(&registry_path(root))
        .await
        .ok()?
        .aliases
        .get(alias)
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn aliases_are_stable_unique_and_resolve_only_to_their_chat() {
        let root = tempfile::tempdir().unwrap();
        let ids = (0..300)
            .map(|index| format!("chat-{index}"))
            .collect::<Vec<_>>();
        let first = aliases_for(root.path(), &ids).await.unwrap();
        assert_eq!(first.len(), ids.len());
        let unique = first.values().collect::<std::collections::HashSet<_>>();
        assert_eq!(
            unique.len(),
            ids.len(),
            "aliases must be unique within the project"
        );
        for (chat, alias) in &first {
            assert!(looks_like_alias(alias), "{alias}");
            assert_eq!(
                resolve(root.path(), alias).await.as_deref(),
                Some(chat.as_str())
            );
        }
        let again = aliases_for(root.path(), &ids).await.unwrap();
        assert_eq!(again, first, "an alias never changes once assigned");
        assert_eq!(
            alias_for(root.path(), "chat-7").await.unwrap(),
            first["chat-7"]
        );
        assert_eq!(resolve(root.path(), "fern-00000000").await, None);
        assert!(!looks_like_alias("2f6c1f0e-8d55-4a6e-9f1b-5f4f53a0c111"));
        assert!(!looks_like_alias("Fern-27"));
        assert!(looks_like_alias("fern-27"));
    }
}
