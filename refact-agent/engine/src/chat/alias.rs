//! Short, stable, project-unique chat aliases such as `fern-27`. An alias only names a chat:
//! it is resolved to the chat ID before any check runs and never grants authority. Each alias
//! is assigned once, recorded in the project, and survives title changes.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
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
pub(crate) fn looks_like_alias(value: &str) -> bool {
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

async fn read(path: &Path) -> Result<Registry, String> {
    match tokio::fs::read(path).await {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|error| format!("chat alias registry is unreadable: {error}")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Registry::default()),
        Err(error) => Err(format!("chat alias registry is unavailable: {error}")),
    }
}

async fn write(path: &Path, registry: &Registry) -> Result<(), String> {
    let parent = path.parent().ok_or("chat alias registry has no folder")?;
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|error| format!("chat alias registry folder is unavailable: {error}"))?;
    let bytes = serde_json::to_vec_pretty(registry).map_err(|error| error.to_string())?;
    let staged = path.with_extension(format!("json.{}.tmp", uuid::Uuid::new_v4()));
    tokio::fs::write(&staged, bytes)
        .await
        .map_err(|error| format!("chat alias registry could not be written: {error}"))?;
    tokio::fs::rename(&staged, path).await.map_err(|error| {
        let _ = std::fs::remove_file(&staged);
        format!("chat alias registry could not be written: {error}")
    })
}

fn registry_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(Default::default)
}

/// Engines sharing a project serialize alias assignment on a lock file next to the registry.
async fn lock_registry(path: &Path) -> Result<std::fs::File, String> {
    let parent = path.parent().ok_or("chat alias registry has no folder")?;
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|error| format!("chat alias registry folder is unavailable: {error}"))?;
    let lock = path.with_extension("lock");
    for delay_ms in [5, 10, 20, 40, 80, 160, 320, 640] {
        let attempt = lock.clone();
        match tokio::task::spawn_blocking(move || super::persistence::source_lock(&attempt))
            .await
            .map_err(|_| "chat alias registry lock is unavailable")?
        {
            Ok(guard) => return Ok(guard),
            Err(refact_runtime_api::event_bus::payload::ChatPersistenceFailure::SourceBusy) => {
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
            }
            Err(reason) => {
                return Err(format!(
                    "chat alias registry lock is unavailable: {reason:?}"
                ))
            }
        }
    }
    Err("chat alias registry is busy; retry".into())
}

/// Aliases for chats of the project at `root`, assigning and recording any missing ones.
pub(crate) async fn aliases_for(
    root: &Path,
    chat_ids: &[String],
) -> Result<HashMap<String, String>, String> {
    let _serialized = registry_lock().lock().await;
    let path = registry_path(root);
    let _locked = lock_registry(&path).await?;
    let mut registry = read(&path).await?;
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

/// The alias of one chat of the project at `root`, assigned on first use.
pub(crate) async fn alias_for(root: &Path, chat_id: &str) -> Result<String, String> {
    aliases_for(root, &[chat_id.to_owned()])
        .await?
        .remove(chat_id)
        .ok_or_else(|| "chat alias unavailable".to_owned())
}

/// The chat ID an alias names in the project at `root`, if it was ever assigned.
pub(crate) async fn resolve(root: &Path, alias: &str) -> Option<String> {
    read(&registry_path(root))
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
