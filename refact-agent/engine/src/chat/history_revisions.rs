//! Recoverable history revisions. Before a destructive edit rewrites a chat's history, the history
//! it replaces is kept next to the chat's saved file. A revision restores into a new chat, so a
//! restore never rewrites history itself. Revising history never undoes a file edit, merge or
//! other external effect.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::call_validation::ChatMessage;

/// Revisions kept per chat; the oldest are dropped first.
const MAX_REVISIONS: usize = 20;
const EXTENSION: &str = "revision";

#[derive(Serialize, Deserialize)]
pub(crate) struct HistoryRevision {
    pub id: String,
    pub chat_id: String,
    pub created_at_ms: u64,
    pub operation: String,
    pub title: String,
    pub messages: Vec<ChatMessage>,
}

#[derive(Serialize)]
pub(crate) struct RevisionSummary {
    pub id: String,
    pub created_at_ms: u64,
    pub operation: String,
    pub messages: usize,
}

fn folder(trajectory: &Path) -> PathBuf {
    trajectory.with_extension("revisions")
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 80
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// Keeps `messages` as a revision of `chat_id` before `operation` replaces them. A chat that
/// was never saved has nowhere to keep a revision, so it records none.
pub(crate) async fn record(
    trajectory: Option<&Path>,
    chat_id: &str,
    operation: &str,
    title: &str,
    messages: &[ChatMessage],
) -> Result<Option<String>, String> {
    let Some(trajectory) = trajectory else {
        return Ok(None);
    };
    if messages.is_empty() {
        return Ok(None);
    }
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let created_at_ms = crate::agents::approval::now_ms();
    let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let id = format!(
        "{created_at_ms:013}-{sequence:08}-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..6]
    );
    let revision = HistoryRevision {
        id: id.clone(),
        chat_id: chat_id.to_owned(),
        created_at_ms,
        operation: operation.to_owned(),
        title: title.to_owned(),
        messages: messages.to_vec(),
    };
    let dir = folder(trajectory);
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|error| format!("history revision folder is unavailable: {error}"))?;
    let bytes = serde_json::to_vec(&revision).map_err(|error| error.to_string())?;
    let path = dir.join(format!("{id}.{EXTENSION}"));
    let staged = dir.join(format!("{id}.{EXTENSION}.tmp"));
    tokio::fs::write(&staged, bytes)
        .await
        .map_err(|error| format!("history revision could not be written: {error}"))?;
    tokio::fs::rename(&staged, &path)
        .await
        .map_err(|error| format!("history revision could not be written: {error}"))?;
    prune(&dir).await;
    Ok(Some(id))
}

async fn revision_files(dir: &Path) -> Vec<(String, PathBuf)> {
    let mut files = Vec::new();
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return files;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some(EXTENSION) {
            continue;
        }
        if let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) {
            files.push((id.to_owned(), path));
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files
}

async fn prune(dir: &Path) {
    let files = revision_files(dir).await;
    for (_, path) in files.iter().take(files.len().saturating_sub(MAX_REVISIONS)) {
        let _ = tokio::fs::remove_file(path).await;
    }
}

/// Deletes every revision kept for the chat saved at `trajectory`. Revisions are the chat's own
/// history, not project work, so they go with the chat whether or not its work is kept.
pub(crate) async fn delete_all(trajectory: &Path) -> Result<(), String> {
    match tokio::fs::remove_dir_all(folder(trajectory)).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("history revisions could not be deleted: {error}")),
    }
}

/// The revisions kept for a chat, newest first.
pub(crate) async fn list(trajectory: &Path) -> Vec<RevisionSummary> {
    let mut rows = Vec::new();
    for (_, path) in revision_files(&folder(trajectory)).await.into_iter().rev() {
        let Ok(bytes) = tokio::fs::read(&path).await else {
            continue;
        };
        let Ok(revision) = serde_json::from_slice::<HistoryRevision>(&bytes) else {
            continue;
        };
        rows.push(RevisionSummary {
            id: revision.id,
            created_at_ms: revision.created_at_ms,
            operation: revision.operation,
            messages: revision.messages.len(),
        });
    }
    rows
}

/// One kept revision of the chat whose saved file is `trajectory`.
pub(crate) async fn load(trajectory: &Path, id: &str) -> Result<HistoryRevision, String> {
    if !valid_id(id) {
        return Err("invalid revision id".into());
    }
    let path = folder(trajectory).join(format!("{id}.{EXTENSION}"));
    let bytes = tokio::fs::read(&path)
        .await
        .map_err(|_| format!("revision {id} was not found"))?;
    serde_json::from_slice(&bytes).map_err(|error| format!("revision {id} is unreadable: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn revisions_keep_replaced_history_newest_first_and_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let trajectory = dir.path().join("chat.json");
        assert_eq!(record(None, "chat", "edit", "t", &[]).await.unwrap(), None);
        let mut ids = Vec::new();
        for index in 0..(MAX_REVISIONS + 3) {
            let messages = vec![ChatMessage::new("user".into(), format!("version {index}"))];
            let id = record(Some(&trajectory), "chat", "chats.patch", "Title", &messages)
                .await
                .unwrap()
                .unwrap();
            ids.push(id);
        }
        let rows = list(&trajectory).await;
        assert_eq!(rows.len(), MAX_REVISIONS);
        assert!(rows.windows(2).all(|pair| pair[0].id >= pair[1].id));
        let newest = load(&trajectory, &rows[0].id).await.unwrap();
        assert_eq!(
            newest.messages[0].content.content_text_only(),
            format!("version {}", MAX_REVISIONS + 2)
        );
        assert!(load(&trajectory, "../escape").await.is_err());
        assert_eq!(ids.last(), Some(&rows[0].id));
    }
}
