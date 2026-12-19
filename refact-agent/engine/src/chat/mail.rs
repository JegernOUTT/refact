//! Durable requests and assignments between chats of one project. A request or assignment
//! outlives the chats and engine runs that exchange it: its record is the project's, and a
//! replacement controller reads the outstanding ones after a restart. Notes need no record.
//!
//! Mail is communication only: a record never carries authority over the recipient. Every record
//! names its sender from the execution context that created it (never from arguments), may name
//! the collaboration destination its answer returns to, and is bounded: per-sender idempotency
//! keys, a sender rate limit, an open-mail cap per pair and a reply-chain depth limit stop
//! duplicate sends and automatic reply loops.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Closed records kept per project; open ones are never dropped.
const MAX_CLOSED: usize = 500;
/// Records one sender may create within [`RATE_WINDOW_MS`].
pub const MAX_PER_WINDOW: usize = 30;
/// The sliding window of the sender rate limit.
pub const RATE_WINDOW_MS: u64 = 60_000;
/// Open records one sender may hold towards one recipient at once.
pub const MAX_OPEN_PER_PAIR: usize = 20;
/// How deep a chain of mail sent in reply to mail may grow before it is refused.
pub const MAX_HOPS: u32 = 8;
/// Notes without a record one sender may send within [`RATE_WINDOW_MS`].
pub const MAX_NOTES_PER_WINDOW: usize = 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MailKind {
    Request,
    Assignment,
}

impl MailKind {
    fn id_prefix(self) -> &'static str {
        match self {
            MailKind::Request => "req",
            MailKind::Assignment => "asg",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MailStatus {
    Open,
    Accepted,
    Replied,
    Declined,
    Withdrawn,
    Done,
}

impl MailStatus {
    pub fn is_open(self) -> bool {
        matches!(self, MailStatus::Open | MailStatus::Accepted)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            MailStatus::Open => "open",
            MailStatus::Accepted => "accepted",
            MailStatus::Replied => "replied",
            MailStatus::Declined => "declined",
            MailStatus::Withdrawn => "withdrawn",
            MailStatus::Done => "done",
        }
    }
}

/// A run participant (thread agent) of a collaboration run: a transient endpoint. Its run
/// receives mail in its own inbox; the record keeps the request until it is answered.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParticipantRef {
    /// The chat whose thread the run belongs to.
    pub chat_id: String,
    pub run_id: String,
}

/// Where the answer to a record returns, when it is not the sender's own chat.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MailDestination {
    /// A thread Ask addressed to an existing agent: the answer completes that run and is published
    /// in that thread, to every member of `chat_id`; nothing goes to the sender's chat.
    Run {
        chat_id: String,
        run_id: String,
        thread_id: String,
        question_id: String,
    },
    /// A collaboration assignment: the answer is the assignee's response to it.
    Assignment {
        chat_id: String,
        assignment_id: String,
    },
}

impl MailDestination {
    pub fn chat_id(&self) -> &str {
        match self {
            MailDestination::Run {
                chat_id, ..
            }
            | MailDestination::Assignment {
                chat_id, ..
            } => chat_id,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MailRecord {
    pub id: String,
    pub kind: MailKind,
    /// The sending endpoint: a chat id, or the actor id of a run participant.
    pub from_chat: String,
    /// The receiving endpoint: a chat id, or the actor id of a run participant.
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
    /// What the sender called it: `request`, `assignment`, `review`, `handoff`, `challenge` or
    /// `blocker`; `None` for records written before labels existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The background agent that sent it, when the sender is a worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_agent: Option<String>,
    /// The background agent it was addressed to, when the recipient is a worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_alias: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_alias: Option<String>,
    /// The person or agent on whose behalf it was sent (a member asking an existing agent from a
    /// thread), stamped by the engine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_actor: Option<crate::chat::collaboration::Actor>,
    /// The run participant that sent it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_participant: Option<ParticipantRef>,
    /// The run participant it was addressed to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_participant: Option<ParticipantRef>,
    /// Where the answer returns instead of the sender's chat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination: Option<MailDestination>,
    /// The conversation it belongs to: its own id, or the conversation of the mail it answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation: Option<String>,
    /// The record this one was sent in reply to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_reply_to: Option<String>,
    /// How many records precede it in its reply chain.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub hops: u32,
    /// The sender's idempotency key: one sender and key always map to this record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Who answered it, as stamped by the engine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_by: Option<String>,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

impl MailRecord {
    /// The label shown to people and models: the sender's label, else the kind.
    pub fn label(&self) -> &str {
        match &self.label {
            Some(label) => label,
            None => match self.kind {
                MailKind::Request => "request",
                MailKind::Assignment => "assignment",
            },
        }
    }

    /// The sending identity used for idempotency and rate limits: a worker by its agent id.
    pub fn sender_key(&self) -> &str {
        self.from_agent.as_deref().unwrap_or(&self.from_chat)
    }
}

/// Which side of a request or assignment a goal work is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkSide {
    Sender,
    Recipient,
}

/// Everything a new record says; the engine fills `from_*` from the execution context.
#[derive(Clone, Debug)]
pub struct NewMail {
    pub kind: MailKind,
    pub label: Option<String>,
    pub from_chat: String,
    pub to_chat: String,
    pub text: String,
    pub work: Option<(String, WorkSide)>,
    pub from_agent: Option<String>,
    pub to_agent: Option<String>,
    pub from_alias: Option<String>,
    pub to_alias: Option<String>,
    pub from_actor: Option<crate::chat::collaboration::Actor>,
    pub from_participant: Option<ParticipantRef>,
    pub to_participant: Option<ParticipantRef>,
    pub destination: Option<MailDestination>,
    pub in_reply_to: Option<String>,
    pub key: Option<String>,
}

impl NewMail {
    pub fn new(kind: MailKind, from_chat: &str, to_chat: &str, text: &str) -> Self {
        Self {
            kind,
            label: None,
            from_chat: from_chat.to_owned(),
            to_chat: to_chat.to_owned(),
            text: text.to_owned(),
            work: None,
            from_agent: None,
            to_agent: None,
            from_alias: None,
            to_alias: None,
            from_actor: None,
            from_participant: None,
            to_participant: None,
            destination: None,
            in_reply_to: None,
            key: None,
        }
    }

    fn sender_key(&self) -> &str {
        self.from_agent.as_deref().unwrap_or(&self.from_chat)
    }
}

/// What [`submit`] did: a new record, or the record an earlier send with the same key made.
#[derive(Clone, Debug)]
pub struct Submitted {
    pub record: MailRecord,
    pub created: bool,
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

async fn lock_file(path: &Path) -> Result<super::persistence::SourceLock, String> {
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
/// Nothing is written when `change` fails.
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

fn now_ms() -> u64 {
    crate::agents::approval::now_ms()
}

/// Checks a new record against the registry: the same sender and key return the earlier
/// record; otherwise the rate limit, the open-mail cap per pair and the reply-chain depth apply.
fn admit_new(
    registry: &Registry,
    new: &NewMail,
    now: u64,
) -> Result<Result<(u32, Option<String>), MailRecord>, String> {
    let sender = new.sender_key();
    if let Some(key) = &new.key {
        if let Some(existing) = registry
            .records
            .iter()
            .find(|record| record.key.as_deref() == Some(key) && record.sender_key() == sender)
        {
            if existing.to_chat != new.to_chat || existing.kind != new.kind {
                return Err(format!(
                    "key {key} was already used by this sender for other mail ({}); use a new key",
                    existing.id
                ));
            }
            return Ok(Err(existing.clone()));
        }
    }
    let recent = registry
        .records
        .iter()
        .filter(|record| {
            record.sender_key() == sender
                && now.saturating_sub(record.created_at_ms) < RATE_WINDOW_MS
        })
        .count();
    if recent >= MAX_PER_WINDOW {
        return Err(format!(
            "this sender created {recent} mail records in the last minute; wait before sending more (limit {MAX_PER_WINDOW} per minute)"
        ));
    }
    let open_to_recipient = registry
        .records
        .iter()
        .filter(|record| {
            record.sender_key() == sender
                && record.to_chat == new.to_chat
                && record.status.is_open()
        })
        .count();
    if open_to_recipient >= MAX_OPEN_PER_PAIR {
        return Err(format!(
            "this sender already has {open_to_recipient} open requests to that recipient; wait for answers or withdraw some (limit {MAX_OPEN_PER_PAIR})"
        ));
    }
    let (hops, conversation) = match &new.in_reply_to {
        Some(parent) => {
            let parent = registry
                .records
                .iter()
                .find(|record| &record.id == parent)
                .ok_or_else(|| format!("{parent} is not mail of this project"))?;
            let hops = parent.hops.saturating_add(1);
            if hops > MAX_HOPS {
                return Err(format!(
                    "this reply chain already has {} messages; the limit of {MAX_HOPS} stops automatic reply loops, so a person has to continue it",
                    parent.hops.saturating_add(1)
                ));
            }
            (
                hops,
                Some(
                    parent
                        .conversation
                        .clone()
                        .unwrap_or_else(|| parent.id.clone()),
                ),
            )
        }
        None => (0, None),
    };
    Ok(Ok((hops, conversation)))
}

/// Records new mail, or returns the record an earlier send with the same sender and key made.
pub async fn submit(root: &Path, new: NewMail) -> Result<Submitted, String> {
    if new.from_chat.is_empty() || new.to_chat.is_empty() {
        return Err("mail needs a sender and a recipient".into());
    }
    if new.from_chat == new.to_chat && new.from_agent == new.to_agent {
        return Err("mail goes to another chat or agent".into());
    }
    change(root, move |registry| {
        let now = now_ms();
        let (hops, conversation) = match admit_new(registry, &new, now)? {
            Ok(admitted) => admitted,
            Err(existing) => {
                return Ok(Submitted {
                    record: existing,
                    created: false,
                })
            }
        };
        let id = format!(
            "{}-{}",
            new.kind.id_prefix(),
            &uuid::Uuid::new_v4().simple().to_string()[..12]
        );
        let (from_work, to_work) = match &new.work {
            Some((work, WorkSide::Sender)) => (Some(work.clone()), None),
            Some((work, WorkSide::Recipient)) => (None, Some(work.clone())),
            None => (None, None),
        };
        let record = MailRecord {
            conversation: Some(conversation.unwrap_or_else(|| id.clone())),
            id,
            kind: new.kind,
            from_chat: new.from_chat,
            to_chat: new.to_chat,
            text: new.text,
            status: MailStatus::Open,
            created_at_ms: now,
            updated_at_ms: now,
            reply: None,
            from_work,
            to_work,
            label: new.label,
            from_agent: new.from_agent,
            to_agent: new.to_agent,
            from_alias: new.from_alias,
            to_alias: new.to_alias,
            from_actor: new.from_actor,
            from_participant: new.from_participant,
            to_participant: new.to_participant,
            destination: new.destination,
            in_reply_to: new.in_reply_to,
            hops,
            key: new.key,
            answered_by: None,
        };
        registry.records.push(record.clone());
        Ok(Submitted {
            record,
            created: true,
        })
    })
    .await
}

pub async fn create(
    root: &Path,
    kind: MailKind,
    from_chat: &str,
    to_chat: &str,
    text: &str,
    work: Option<(&str, WorkSide)>,
) -> Result<MailRecord, String> {
    let mut new = NewMail::new(kind, from_chat, to_chat, text);
    new.work = work.map(|(work, side)| (work.to_owned(), side));
    Ok(submit(root, new).await?.record)
}

/// Moves a record to `status` when `allowed` accepts its current state and the caller.
pub async fn transition(
    root: &Path,
    id: &str,
    status: MailStatus,
    reply: Option<String>,
    allowed: impl FnOnce(&MailRecord) -> Result<(), String>,
) -> Result<MailRecord, String> {
    answer(root, id, status, reply, None, allowed).await
}

/// Like [`transition`], and stamps who answered it.
pub async fn answer(
    root: &Path,
    id: &str,
    status: MailStatus,
    reply: Option<String>,
    answered_by: Option<String>,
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
        record.updated_at_ms = now_ms();
        if reply.is_some() {
            record.reply = reply;
        }
        if answered_by.is_some() {
            record.answered_by = answered_by;
        }
        Ok(record.clone())
    })
    .await
}

/// Whether moving an open record of `kind` from `from` to `to` is a valid answer.
pub fn answer_allowed(kind: MailKind, from: MailStatus, to: MailStatus) -> bool {
    match (kind, from, to) {
        (MailKind::Request, MailStatus::Open, MailStatus::Replied | MailStatus::Declined) => true,
        (
            MailKind::Assignment,
            MailStatus::Open,
            MailStatus::Accepted | MailStatus::Declined | MailStatus::Done | MailStatus::Replied,
        ) => true,
        (
            MailKind::Assignment,
            MailStatus::Accepted,
            MailStatus::Done | MailStatus::Declined | MailStatus::Replied,
        ) => true,
        _ => false,
    }
}

pub async fn get(root: &Path, id: &str) -> Result<Option<MailRecord>, String> {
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
pub async fn for_work(root: &Path, work: &str) -> Result<Vec<MailRecord>, String> {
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
pub async fn involving(root: &Path, chat: &str) -> Result<Vec<MailRecord>, String> {
    let mut records = read(&registry_path(root))
        .await?
        .records
        .into_iter()
        .filter(|record| record.from_chat == chat || record.to_chat == chat)
        .collect::<Vec<_>>();
    records.sort_by(|a, b| b.created_at_ms.cmp(&a.created_at_ms));
    Ok(records)
}

/// Open records whose answer returns to the collaboration run `run_id` of `chat_id`.
pub async fn for_run(root: &Path, chat_id: &str, run_id: &str) -> Result<Vec<MailRecord>, String> {
    Ok(read(&registry_path(root))
        .await?
        .records
        .into_iter()
        .filter(|record| {
            matches!(
                &record.destination,
                Some(MailDestination::Run { chat_id: chat, run_id: run, .. })
                    if chat == chat_id && run == run_id
            )
        })
        .collect())
}

/// Closes the open mail of a finished run: records to its participants are declined and records
/// its participants sent are withdrawn, so no sender waits on a recipient that no longer exists.
/// Returns the records it closed.
pub async fn close_participants(
    root: &Path,
    chat_id: &str,
    run_id: &str,
    reason: &str,
) -> Result<Vec<MailRecord>, String> {
    let reason = reason.to_owned();
    change(root, move |registry| {
        let now = now_ms();
        let mut closed = Vec::new();
        let of_run = |participant: &Option<ParticipantRef>| {
            participant
                .as_ref()
                .is_some_and(|p| p.chat_id == chat_id && p.run_id == run_id)
        };
        for record in registry.records.iter_mut() {
            if !record.status.is_open() {
                continue;
            }
            if of_run(&record.to_participant) {
                record.status = MailStatus::Declined;
                record.reply = Some(reason.clone());
                record.updated_at_ms = now;
                closed.push(record.clone());
            } else if of_run(&record.from_participant) {
                record.status = MailStatus::Withdrawn;
                record.updated_at_ms = now;
                closed.push(record.clone());
            }
        }
        Ok(closed)
    })
    .await
}

fn note_window() -> &'static std::sync::Mutex<std::collections::HashMap<String, Vec<u64>>> {
    static WINDOW: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, Vec<u64>>>,
    > = std::sync::OnceLock::new();
    WINDOW.get_or_init(Default::default)
}

/// Admits one note without a record from `sender` under the note rate limit.
pub fn admit_note(sender: &str) -> Result<(), String> {
    admit_note_at(sender, now_ms())
}

fn admit_note_at(sender: &str, now: u64) -> Result<(), String> {
    let mut window = note_window()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    window.retain(|_, sent| {
        sent.retain(|at| now.saturating_sub(*at) < RATE_WINDOW_MS);
        !sent.is_empty()
    });
    let sent = window.entry(sender.to_owned()).or_default();
    if sent.len() >= MAX_NOTES_PER_WINDOW {
        return Err(format!(
            "this sender sent {} notes in the last minute; wait before sending more (limit {MAX_NOTES_PER_WINDOW} per minute)",
            sent.len()
        ));
    }
    sent.push(now);
    Ok(())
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

    #[tokio::test]
    async fn a_repeated_key_returns_the_first_record_and_never_a_second() {
        let root = tempfile::tempdir().unwrap();
        let mut new = NewMail::new(MailKind::Request, "a", "b", "check eval.py");
        new.key = Some("k1".into());
        let first = submit(root.path(), new.clone()).await.unwrap();
        assert!(first.created);
        let again = submit(root.path(), new.clone()).await.unwrap();
        assert!(!again.created);
        assert_eq!(again.record.id, first.record.id);
        assert_eq!(all(root.path()).await.unwrap().len(), 1);
        // The same key from another sender is another record.
        let mut other = new.clone();
        other.from_chat = "c".into();
        assert!(submit(root.path(), other).await.unwrap().created);
        // Reusing a key for different mail is refused instead of silently returning old mail.
        let mut reused = new;
        reused.to_chat = "d".into();
        assert!(submit(root.path(), reused)
            .await
            .unwrap_err()
            .contains("already used"));
    }

    #[tokio::test]
    async fn reply_chains_are_bounded_and_keep_their_conversation() {
        let root = tempfile::tempdir().unwrap();
        let first = submit(root.path(), NewMail::new(MailKind::Request, "a", "b", "0"))
            .await
            .unwrap()
            .record;
        let mut parent = first.clone();
        for hop in 1..=MAX_HOPS {
            let (from, to) = if hop % 2 == 0 { ("a", "b") } else { ("b", "a") };
            let mut next = NewMail::new(MailKind::Request, from, to, &hop.to_string());
            next.in_reply_to = Some(parent.id.clone());
            parent = submit(root.path(), next).await.unwrap().record;
            assert_eq!(parent.hops, hop);
            assert_eq!(parent.conversation.as_deref(), Some(first.id.as_str()));
        }
        let mut loop_mail = NewMail::new(MailKind::Request, "a", "b", "again");
        loop_mail.in_reply_to = Some(parent.id.clone());
        let refused = submit(root.path(), loop_mail).await.unwrap_err();
        assert!(refused.contains("reply loops"), "{refused}");
    }

    #[tokio::test]
    async fn senders_are_rate_limited_and_open_mail_per_pair_is_capped() {
        let root = tempfile::tempdir().unwrap();
        for index in 0..MAX_OPEN_PER_PAIR {
            submit(
                root.path(),
                NewMail::new(MailKind::Request, "a", "b", &index.to_string()),
            )
            .await
            .unwrap();
        }
        let capped = submit(
            root.path(),
            NewMail::new(MailKind::Request, "a", "b", "more"),
        )
        .await
        .unwrap_err();
        assert!(capped.contains("open requests"), "{capped}");
        for index in MAX_OPEN_PER_PAIR..MAX_PER_WINDOW {
            submit(
                root.path(),
                NewMail::new(MailKind::Request, "a", &format!("r{index}"), "x"),
            )
            .await
            .unwrap();
        }
        let limited = submit(root.path(), NewMail::new(MailKind::Request, "a", "z", "x"))
            .await
            .unwrap_err();
        assert!(limited.contains("per minute"), "{limited}");
        // A worker is limited by its own agent id, not by the chat it shares a parent with.
        let mut worker = NewMail::new(MailKind::Request, "a", "z", "x");
        worker.from_agent = Some("agent-1".into());
        assert!(submit(root.path(), worker).await.unwrap().created);
    }

    #[test]
    fn notes_without_a_record_are_rate_limited_per_sender() {
        let sender = format!("note-sender-{}", uuid::Uuid::new_v4());
        for _ in 0..MAX_NOTES_PER_WINDOW {
            admit_note_at(&sender, 1_000).unwrap();
        }
        assert!(admit_note_at(&sender, 1_000).is_err());
        assert!(admit_note_at(&format!("{sender}-other"), 1_000).is_ok());
        admit_note_at(&sender, 1_000 + RATE_WINDOW_MS).unwrap();
    }

    #[tokio::test]
    async fn mail_of_a_finished_run_is_closed_for_both_sides() {
        let root = tempfile::tempdir().unwrap();
        let participant = ParticipantRef {
            chat_id: "chat".into(),
            run_id: "run-1".into(),
        };
        let mut request = NewMail::new(
            MailKind::Request,
            "peer",
            "collab:run-1:p0",
            "which checkpoint?",
        );
        request.to_participant = Some(participant.clone());
        let request = submit(root.path(), request).await.unwrap().record;
        let mut sent = NewMail::new(MailKind::Request, "collab:run-1:p0", "peer", "need logs");
        sent.from_participant = Some(participant.clone());
        let sent = submit(root.path(), sent).await.unwrap().record;
        let mut other_run = NewMail::new(MailKind::Request, "peer", "collab:run-2:p0", "unrelated");
        other_run.to_participant = Some(ParticipantRef {
            chat_id: "chat".into(),
            run_id: "run-2".into(),
        });
        let other_run = submit(root.path(), other_run).await.unwrap().record;

        let closed = close_participants(root.path(), "chat", "run-1", "the run finished")
            .await
            .unwrap();
        assert_eq!(closed.len(), 2);
        let request = get(root.path(), &request.id).await.unwrap().unwrap();
        assert_eq!(request.status, MailStatus::Declined);
        assert_eq!(request.reply.as_deref(), Some("the run finished"));
        let sent = get(root.path(), &sent.id).await.unwrap().unwrap();
        assert_eq!(sent.status, MailStatus::Withdrawn);
        let other_run = get(root.path(), &other_run.id).await.unwrap().unwrap();
        assert_eq!(
            other_run.status,
            MailStatus::Open,
            "another run's mail stays open"
        );
        assert!(close_participants(root.path(), "chat", "run-1", "again")
            .await
            .unwrap()
            .is_empty());
    }

    #[test]
    fn answers_follow_the_kind() {
        assert!(answer_allowed(
            MailKind::Request,
            MailStatus::Open,
            MailStatus::Replied
        ));
        assert!(!answer_allowed(
            MailKind::Request,
            MailStatus::Open,
            MailStatus::Done
        ));
        assert!(answer_allowed(
            MailKind::Assignment,
            MailStatus::Accepted,
            MailStatus::Done
        ));
        assert!(!answer_allowed(
            MailKind::Assignment,
            MailStatus::Done,
            MailStatus::Declined
        ));
        assert!(!answer_allowed(
            MailKind::Request,
            MailStatus::Replied,
            MailStatus::Declined
        ));
    }

    #[test]
    fn old_records_without_new_fields_still_read() {
        let old = r#"{"records":[{"id":"req-1","kind":"request","from_chat":"a","to_chat":"b","text":"t","status":"open","created_at_ms":1,"updated_at_ms":1}]}"#;
        let registry: Registry = serde_json::from_str(old).unwrap();
        let record = &registry.records[0];
        assert_eq!(record.label(), "request");
        assert_eq!(record.hops, 0);
        assert!(record.destination.is_none());
        let written = serde_json::to_value(record).unwrap();
        assert!(written.get("hops").is_none());
        assert!(written.get("destination").is_none());
    }
}
