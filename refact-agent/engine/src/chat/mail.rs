//! Durable requests and assignments between chats of one project. A request or assignment
//! outlives the chats and engine runs that exchange it: its record is the project's, and a
//! replacement controller reads the outstanding ones after a restart. Notes need no record.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Closed records kept per project; open ones are never dropped.
const MAX_CLOSED: usize = 500;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MailKind {
    Request,
    Assignment,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MailStatus {
    Open,
    Accepted,
    Replied,
    Declined,
    Withdrawn,
    Done,
}

impl MailStatus {
    pub(crate) fn is_open(self) -> bool {
        matches!(self, MailStatus::Open | MailStatus::Accepted)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct MailRecord {
    pub id: String,
    pub kind: MailKind,
    pub from_chat: String,
    pub to_chat: String,
    pub text: String,
    pub status: MailStatus,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
    /// The goal work (`goal:<id>`) the sender wrote for. Whichever chat directs that work now may
    /// withdraw it and receives the answer. Mail between chats alone stays private to them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_work: Option<String>,
    /// The goal work this was addressed to; whichever chat directs that work now may answer it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_work: Option<String>,
}

/// Which side of a request or assignment a goal work is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkSide {
    Sender,
    Recipient,
}

#[derive(Default, Serialize, Deserialize)]
struct Registry {
    #[serde(default)]
    records: Vec<MailRecord>,
}

fn registry_path(root: &Path) -> PathBuf {
    root.join(".refact").join("chat-mail.json")
}

fn registry_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(Default::default)
}

async fn lock_file(path: &Path) -> Result<std::fs::File, String> {
    let parent = path.parent().ok_or("chat mail registry has no folder")?;
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|error| format!("chat mail registry folder is unavailable: {error}"))?;
    let lock = path.with_extension("lock");
    for delay_ms in [5, 10, 20, 40, 80, 160, 320, 640] {
        let attempt = lock.clone();
        match tokio::task::spawn_blocking(move || super::persistence::source_lock(&attempt))
            .await
            .map_err(|_| "chat mail registry lock is unavailable")?
        {
            Ok(guard) => return Ok(guard),
            Err(refact_runtime_api::event_bus::payload::ChatPersistenceFailure::SourceBusy) => {
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
            }
            Err(reason) => {
                return Err(format!(
                    "chat mail registry lock is unavailable: {reason:?}"
                ))
            }
        }
    }
    Err("chat mail registry is busy; retry".into())
}

async fn read(path: &Path) -> Result<Registry, String> {
    match tokio::fs::read(path).await {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|error| format!("chat mail registry is unreadable: {error}")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Registry::default()),
        Err(error) => Err(format!("chat mail registry is unavailable: {error}")),
    }
}

async fn write(path: &Path, registry: &mut Registry) -> Result<(), String> {
    let closed = registry
        .records
        .iter()
        .filter(|record| !record.status.is_open())
        .count();
    if closed > MAX_CLOSED {
        let mut drop = closed - MAX_CLOSED;
        registry.records.retain(|record| {
            if drop > 0 && !record.status.is_open() {
                drop -= 1;
                false
            } else {
                true
            }
        });
    }
    let bytes = serde_json::to_vec_pretty(registry).map_err(|error| error.to_string())?;
    let staged = path.with_extension(format!("json.{}.tmp", uuid::Uuid::new_v4()));
    tokio::fs::write(&staged, bytes)
        .await
        .map_err(|error| format!("chat mail registry could not be written: {error}"))?;
    tokio::fs::rename(&staged, path).await.map_err(|error| {
        let _ = std::fs::remove_file(&staged);
        format!("chat mail registry could not be written: {error}")
    })
}

/// Applies `change` to the project's registry under its locks and returns what it produced.
async fn change<T>(
    root: &Path,
    change: impl FnOnce(&mut Registry) -> Result<T, String>,
) -> Result<T, String> {
    let _serialized = registry_lock().lock().await;
    let path = registry_path(root);
    let _locked = lock_file(&path).await?;
    let mut registry = read(&path).await?;
    let result = change(&mut registry)?;
    write(&path, &mut registry).await?;
    Ok(result)
}

pub(crate) async fn create(
    root: &Path,
    kind: MailKind,
    from_chat: &str,
    to_chat: &str,
    text: &str,
    work: Option<(&str, WorkSide)>,
) -> Result<MailRecord, String> {
    let now = crate::agents::approval::now_ms();
    let record = MailRecord {
        id: format!(
            "{}-{}",
            match kind {
                MailKind::Request => "req",
                MailKind::Assignment => "asg",
            },
            &uuid::Uuid::new_v4().simple().to_string()[..12]
        ),
        kind,
        from_chat: from_chat.to_owned(),
        to_chat: to_chat.to_owned(),
        text: text.to_owned(),
        status: MailStatus::Open,
        created_at_ms: now,
        updated_at_ms: now,
        reply: None,
        from_work: work
            .filter(|(_, side)| *side == WorkSide::Sender)
            .map(|(work, _)| work.to_owned()),
        to_work: work
            .filter(|(_, side)| *side == WorkSide::Recipient)
            .map(|(work, _)| work.to_owned()),
    };
    let stored = record.clone();
    change(root, move |registry| {
        registry.records.push(stored);
        Ok(())
    })
    .await?;
    Ok(record)
}

/// Moves a record to `status` when `allowed` accepts its current state and the caller.
pub(crate) async fn transition(
    root: &Path,
    id: &str,
    status: MailStatus,
    reply: Option<String>,
    allowed: impl FnOnce(&MailRecord) -> Result<(), String>,
) -> Result<MailRecord, String> {
    change(root, move |registry| {
        let record = registry
            .records
            .iter_mut()
            .find(|record| record.id == id)
            .ok_or_else(|| format!("{id} is not a request or assignment of this project"))?;
        allowed(record)?;
        record.status = status;
        record.updated_at_ms = crate::agents::approval::now_ms();
        if reply.is_some() {
            record.reply = reply;
        }
        Ok(record.clone())
    })
    .await
}

pub(crate) async fn get(root: &Path, id: &str) -> Result<Option<MailRecord>, String> {
    Ok(read(&registry_path(root))
        .await?
        .records
        .into_iter()
        .find(|record| record.id == id))
}

/// Every record of the project, newest first.
pub(crate) async fn all(root: &Path) -> Result<Vec<MailRecord>, String> {
    let mut records = read(&registry_path(root)).await?.records;
    records.sort_by(|a, b| b.created_at_ms.cmp(&a.created_at_ms));
    Ok(records)
}

/// Records addressed to or sent for the goal work `work`, newest first.
pub(crate) async fn for_work(root: &Path, work: &str) -> Result<Vec<MailRecord>, String> {
    let mut records = read(&registry_path(root))
        .await?
        .records
        .into_iter()
        .filter(|record| {
            record.from_work.as_deref() == Some(work) || record.to_work.as_deref() == Some(work)
        })
        .collect::<Vec<_>>();
    records.sort_by(|a, b| b.created_at_ms.cmp(&a.created_at_ms));
    Ok(records)
}

/// Records sent by or to `chat`, newest first.
pub(crate) async fn involving(root: &Path, chat: &str) -> Result<Vec<MailRecord>, String> {
    let mut records = read(&registry_path(root))
        .await?
        .records
        .into_iter()
        .filter(|record| record.from_chat == chat || record.to_chat == chat)
        .collect::<Vec<_>>();
    records.sort_by(|a, b| b.created_at_ms.cmp(&a.created_at_ms));
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn requests_survive_reopen_and_only_their_recipient_replies() {
        let root = tempfile::tempdir().unwrap();
        let request = create(
            root.path(),
            MailKind::Request,
            "a",
            "b",
            "please check",
            None,
        )
        .await
        .unwrap();
        assert_eq!(request.status, MailStatus::Open);
        let wrong = transition(
            root.path(),
            &request.id,
            MailStatus::Replied,
            Some("x".into()),
            |record| {
                (record.to_chat == "c")
                    .then_some(())
                    .ok_or_else(|| "not yours".to_string())
            },
        )
        .await;
        assert!(wrong.is_err());
        let replied = transition(
            root.path(),
            &request.id,
            MailStatus::Replied,
            Some("done".into()),
            |record| {
                (record.to_chat == "b" && record.status == MailStatus::Open)
                    .then_some(())
                    .ok_or_else(|| "not yours".to_string())
            },
        )
        .await
        .unwrap();
        assert_eq!(replied.reply.as_deref(), Some("done"));
        let reread = get(root.path(), &request.id).await.unwrap().unwrap();
        assert_eq!(reread.status, MailStatus::Replied);
        assert_eq!(involving(root.path(), "a").await.unwrap().len(), 1);
        assert!(involving(root.path(), "z").await.unwrap().is_empty());
    }
}
