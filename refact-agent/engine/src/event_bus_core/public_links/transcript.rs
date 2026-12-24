use std::borrow::Cow;
use std::collections::HashMap;
use std::io::{self, Read};
use std::path::{Component, Path};

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, OpenOptions};
use refact_chat_api::ChatOwnerId;
use refact_core::chat_types::{ChatContent, ChatMessage};
use serde::{Deserialize, Serialize};
use serde_json::{value::RawValue, Value};

use super::{blocking, AppState, Result, Target, INVALID, MAX_BYTES, MISSING};
use crate::chat::trajectories::validate_trajectory_id;

const MAX_ROWS: usize = 256;
const MAX_FILE: u64 = 32 * 1024 * 1024;

#[derive(Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Source {
    created_at: String,
    folder: String,
    created_by: Option<ChatOwnerId>,
    selected_role: Option<String>,
    edit_root: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Message {
    pub(crate) role: String,
    pub(crate) text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    author: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    at_ms: Option<u64>,
}

pub(super) async fn read(
    app: &AppState,
    root: &Path,
    target: &Target,
    bound: Option<&Source>,
) -> Result<(Source, Vec<Message>)> {
    let (id, selected) = match target {
        Target::Chat {
            id, ..
        } => (id, None),
        Target::Message {
            chat_id,
            id,
            ..
        } if !id.trim().is_empty() && id.len() <= 1024 => (chat_id, Some(id.as_str())),
        _ => return Err(INVALID),
    };
    validate_trajectory_id(id).map_err(|_| INVALID)?;
    if id.eq_ignore_ascii_case("index") {
        return Err(INVALID);
    }
    let selected = bound
        .and_then(|source| source.edit_root.as_deref())
        .or(selected);
    let sessions = &app.chat.sessions;
    let (mut source, messages) = if let Some(owner) = sessions.committed_session(id) {
        let session = owner.lock().await;
        let thread = &session.thread;
        if !sessions.is_committed_owner(id, &owner)
            || session.chat_id != *id
            || thread.id != *id
            || session.closed
            || thread.buddy_meta.is_some()
            || thread.task_meta.is_some()
            || !ordinary(
                &thread.mode,
                thread.parent_id.as_deref(),
                thread.link_type.as_deref(),
            )
            || session.work_project_root.as_deref().map(dunce::simplified)
                != Some(dunce::simplified(root))
            || crate::coordination::scope::session_source_root(&session)
                .as_deref()
                .map(dunce::simplified)
                != Some(dunce::simplified(root))
        {
            return Err(MISSING);
        }
        let mut source = Source {
            created_at: session.created_at.clone(),
            folder: thread.root_chat_id.clone().unwrap_or_else(|| id.clone()),
            created_by: thread.created_by.clone(),
            selected_role: None,
            edit_root: None,
        };
        let rows = logical_rows(
            &session.messages,
            selected,
            bound.is_some(),
            &mut source,
            |row| Ok(RowKey::from(row)),
        )?;
        let messages = collect(rows, |row| Ok(project(row)))?;
        (source, messages)
    } else {
        let root = root.to_owned();
        let folder = bound.map(|s| s.folder.clone());
        let wanted = selected.map(str::to_owned);
        let chat = id.clone();
        let saved =
            blocking(move || stored(&root, &chat, folder.as_deref(), wanted.as_deref())).await?;
        if sessions.committed_session(id).is_some() {
            return Err(MISSING);
        }
        saved
    };
    source.selected_role = selected.map(|_| messages[0].role.clone());
    if source.created_at.is_empty()
        || source.created_at.len() > 128
        || validate_trajectory_id(&source.folder).is_err()
        || bound.is_some_and(|pin| pin != &source)
    {
        return Err(MISSING);
    }
    Ok((source, messages))
}

fn ordinary(mode: &str, parent: Option<&str>, link: Option<&str>) -> bool {
    !matches!(mode, "task_agent" | "task_planner" | "buddy")
        && ((link.is_none() && parent.is_none())
            || matches!(link, Some("branch" | "mode_transition" | "handoff")))
}

fn file(dir: &Dir, name: &str) -> io::Result<Vec<u8>> {
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = dir.open_with(name, &options)?.into_std();
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > MAX_FILE {
        return Err(io::ErrorKind::InvalidData.into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    let mut bytes = Vec::new();
    file.take(MAX_FILE + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(bytes)
}

#[derive(Deserialize)]
struct Saved<'a> {
    id: String,
    created_at: String,
    #[serde(default)]
    mode: String,
    created_by: Option<ChatOwnerId>,
    root_chat_id: Option<String>,
    parent_id: Option<String>,
    link_type: Option<String>,
    task_meta: Option<serde::de::IgnoredAny>,
    buddy_meta: Option<serde::de::IgnoredAny>,
    initial_planner_creation: Option<serde::de::IgnoredAny>,
    #[serde(borrow)]
    messages: Vec<&'a RawValue>,
}

fn trajectories(root: &Path) -> io::Result<Dir> {
    let invalid = || io::Error::from(io::ErrorKind::InvalidInput);
    let volume = root.ancestors().last().ok_or_else(invalid)?;
    let mut dir = Dir::open_ambient_dir(volume, cap_std::ambient_authority())?;
    for part in root
        .strip_prefix(volume)
        .map_err(|_| invalid())?
        .components()
    {
        let Component::Normal(name) = part else {
            return Err(invalid());
        };
        dir = dir.open_dir_nofollow(name)?;
    }
    dir.open_dir_nofollow(".refact")?
        .open_dir_nofollow("trajectories")
}

// A cold branch can live under its parent's folder. Consult only the project index
// on issue, never resolve a new location for a bound live link.
fn branch_folder(dir: &Dir, id: &str) -> Result<String> {
    #[derive(Deserialize)]
    struct Index {
        entries: Vec<Entry>,
    }
    #[derive(Deserialize)]
    struct Entry {
        id: String,
        file_name: String,
    }
    let data = file(dir, "index.json").map_err(|_| MISSING)?;
    let index: Index = serde_json::from_slice(&data).map_err(|_| MISSING)?;
    let mut matching = index.entries.iter().filter(|entry| entry.id == id);
    let path = &matching.next().ok_or(MISSING)?.file_name;
    let (folder, name) = path.split_once('/').ok_or(MISSING)?;
    if name != format!("{id}.json") || matching.next().is_some() {
        return Err(MISSING);
    }
    validate_trajectory_id(folder).map_err(|_| MISSING)?;
    Ok(folder.to_owned())
}

fn stored(
    root: &Path,
    id: &str,
    bound_folder: Option<&str>,
    selected: Option<&str>,
) -> Result<(Source, Vec<Message>)> {
    let dir = trajectories(root).map_err(|_| MISSING)?;
    let name = format!("{id}.json");
    let folder = bound_folder.unwrap_or(id);
    validate_trajectory_id(folder).map_err(|_| MISSING)?;
    let nested = |folder: &str| {
        dir.open_dir_nofollow(folder)
            .and_then(|child| file(&child, &name))
    };
    let (data, directory) = match (nested(folder), file(&dir, &name)) {
        (Ok(data), Err(e)) if e.kind() == io::ErrorKind::NotFound => {
            (data, Some(folder.to_owned()))
        }
        (Err(e), Ok(data)) if e.kind() == io::ErrorKind::NotFound => (data, None),
        (Err(a), Err(b))
            if bound_folder.is_none()
                && a.kind() == io::ErrorKind::NotFound
                && b.kind() == io::ErrorKind::NotFound =>
        {
            let folder = branch_folder(&dir, id)?;
            (nested(&folder).map_err(|_| MISSING)?, Some(folder))
        }
        _ => return Err(MISSING),
    };
    let chat: Saved = serde_json::from_slice(&data).map_err(|_| MISSING)?;
    let expected = chat.root_chat_id.as_deref().unwrap_or(id);
    if chat.id != id
        || chat.task_meta.is_some()
        || chat.buddy_meta.is_some()
        || chat.initial_planner_creation.is_some()
        || !ordinary(
            &chat.mode,
            chat.parent_id.as_deref(),
            chat.link_type.as_deref(),
        )
        || directory
            .as_deref()
            .is_some_and(|folder| folder != expected)
    {
        return Err(MISSING);
    }
    let mut source = Source {
        created_at: chat.created_at,
        folder: expected.to_owned(),
        created_by: chat.created_by,
        selected_role: None,
        edit_root: None,
    };
    let rows = logical_rows(
        &chat.messages,
        selected,
        bound_folder.is_some(),
        &mut source,
        |raw| serde_json::from_str(raw.get()).map_err(|_| MISSING),
    )?;
    Ok((source, collect(rows, |raw| saved_message(raw))?))
}

#[derive(Deserialize, PartialEq, Eq)]
struct Text<'a>(#[serde(borrow)] Cow<'a, str>);

impl Text<'_> {
    fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Deserialize)]
struct RowKey<'a> {
    #[serde(borrow)]
    message_id: Option<Text<'a>>,
    #[serde(borrow)]
    role: Option<Text<'a>>,
    #[serde(borrow)]
    tool_call_id: Option<Text<'a>>,
    #[serde(borrow)]
    history_edit_root_id: Option<Text<'a>>,
}

impl<'a> From<&'a ChatMessage> for RowKey<'a> {
    fn from(row: &'a ChatMessage) -> Self {
        Self {
            message_id: Some(Text(Cow::Borrowed(&row.message_id))),
            role: Some(Text(Cow::Borrowed(&row.role))),
            tool_call_id: Some(Text(Cow::Borrowed(&row.tool_call_id))),
            history_edit_root_id: row
                .extra
                .get("history_edit_root_id")
                .and_then(Value::as_str)
                .map(|root| Text(Cow::Borrowed(root))),
        }
    }
}

impl RowKey<'_> {
    fn id(&self) -> &str {
        self.message_id.as_ref().map_or("", Text::as_str)
    }

    fn root(&self) -> &str {
        self.history_edit_root_id
            .as_ref()
            .map_or_else(|| self.id(), Text::as_str)
    }

    fn same_lineage(&self, other: &Self) -> bool {
        self.role == other.role
            && self.tool_call_id.as_ref().map_or("", Text::as_str)
                == other.tool_call_id.as_ref().map_or("", Text::as_str)
            && self.root() == other.root()
    }
}

fn logical_rows<'a, T>(
    rows: &'a [T],
    selected: Option<&str>,
    follow: bool,
    source: &mut Source,
    identify: impl Fn(&'a T) -> Result<RowKey<'a>>,
) -> Result<Vec<Option<&'a T>>> {
    let mut seen = HashMap::<Cow<'a, str>, usize>::new();
    let mut slots = Vec::<Option<&T>>::new();
    let mut found = None;
    for row in rows {
        let key = identify(row)?;
        let id = key.id();
        let root = key.root();
        if !follow && selected.is_some_and(|wanted| wanted != id) {
            continue;
        }
        let slot = seen.get(id).copied().unwrap_or(slots.len());
        if selected.is_some_and(|wanted| wanted == if follow { root } else { id }) {
            if id.is_empty()
                || root.trim().is_empty()
                || root.len() > 1024
                || found.is_some_and(|found| found != slot)
            {
                return Err(MISSING);
            }
            if found.is_none() {
                found = Some(slot);
                source.edit_root = Some(root.to_owned());
            }
        }
        if let Some(latest) = slots.get_mut(slot) {
            // Keep the first slot; once ambiguous, it can never be revived.
            if let Some(previous) = *latest {
                *latest = identify(previous)?.same_lineage(&key).then_some(row);
            }
        } else {
            slots.push(Some(row));
            if let Some(id) = key.message_id.filter(|id| !id.as_str().is_empty()) {
                seen.insert(id.0, slot);
            }
        }
    }
    if selected.is_some() {
        let row = slots[found.ok_or(MISSING)?].ok_or(MISSING)?;
        Ok(vec![Some(row)])
    } else {
        Ok(slots)
    }
}

fn collect<T>(
    rows: Vec<Option<&T>>,
    projection: impl Fn(&T) -> Result<Option<Message>>,
) -> Result<Vec<Message>> {
    let mut messages = Vec::new();
    let mut remaining = MAX_BYTES;
    for row in rows.into_iter().rev().flatten() {
        let Some(message) = projection(row)? else {
            continue;
        };
        let Some(left) = remaining.checked_sub(message.text.len()) else {
            break;
        };
        remaining = left;
        messages.push(message);
        if messages.len() == MAX_ROWS {
            break;
        }
    }
    if messages.is_empty() {
        return Err(MISSING);
    }
    messages.reverse();
    Ok(messages)
}

type SavedFields<'a> = HashMap<String, &'a RawValue>;

fn has_hidden(contains: impl Fn(&str) -> bool) -> bool {
    [
        "_ui_only",
        "hidden",
        "_hidden",
        "compression",
        "compression_report",
        "event",
        "delivery",
        "tool_job_result",
        "app_context",
    ]
    .into_iter()
    .any(contains)
}

/// A message in a saved chat that the user or the agent wrote. `None` for everything else, such as
/// tools, reasoning, files, notices and what other agents sent.
pub(crate) fn saved_message(raw: &RawValue) -> Result<Option<Message>> {
    let row: SavedFields<'_> = serde_json::from_str(raw.get()).map_err(|_| MISSING)?;
    let field = |key: &str| row.get(key).map(|raw| raw.get());
    let role = field("role").and_then(|raw| serde_json::from_str::<Text<'_>>(raw).ok());
    let Some(role) = role.as_ref().map(Text::as_str) else {
        return Ok(None);
    };
    if !matches!(role, "user" | "assistant")
        || field("tool_call_id")
            .and_then(|raw| serde_json::from_str::<Text<'_>>(raw).ok())
            .is_some_and(|id| !id.as_str().is_empty())
        || has_hidden(|key| row.contains_key(key))
        || field("extra")
            .filter(|raw| raw.starts_with('{'))
            .map(serde_json::from_str::<SavedFields<'_>>)
            .transpose()
            .map_err(|_| MISSING)?
            .is_some_and(|extra| has_hidden(|key| extra.contains_key(key)))
        || field("summarized_range")
            .is_some_and(|raw| serde_json::from_str::<(usize, usize)>(raw).is_ok())
        || row.contains_key("summarized_source_message_ids")
    {
        return Ok(None);
    }
    let Some(content) = field("content") else {
        return Ok(None);
    };
    let text = match content.as_bytes().first() {
        Some(b'"') => serde_json::from_str(content).map_err(|_| MISSING)?,
        Some(b'[') => saved_parts(content)?,
        _ => return Ok(None),
    };
    let author = if role == "user" {
        field("author").and_then(|raw| serde_json::from_str::<SavedAuthor<'_>>(raw).ok())
    } else {
        None
    };
    let signed = author.as_ref().and_then(|author| {
        (!author.id.as_str().is_empty()).then_some((author.name.as_str(), author.at_ms))
    });
    Ok(visible_message(role, text, signed))
}

#[derive(Deserialize)]
struct SavedAuthor<'a> {
    #[serde(borrow)]
    id: Text<'a>,
    #[serde(borrow)]
    name: Text<'a>,
    at_ms: u64,
}

fn saved_parts(content: &str) -> Result<String> {
    let parts: Vec<&RawValue> = serde_json::from_str(content).map_err(|_| MISSING)?;
    let mut text = String::new();
    let mut first = true;
    for raw in parts {
        if !raw.get().starts_with('{') {
            continue;
        }
        let fields: SavedFields<'_> = serde_json::from_str(raw.get()).map_err(|_| MISSING)?;
        if fields.len() != 2 {
            continue;
        }
        let part = [("m_type", "m_content"), ("type", "text")]
            .into_iter()
            .find_map(|(kind, content)| {
                let kind: Text<'_> = serde_json::from_str(fields.get(kind)?.get()).ok()?;
                if kind.as_str() != "text" {
                    return None;
                }
                serde_json::from_str::<Text<'_>>(fields.get(content)?.get()).ok()
            });
        if let Some(part) = part {
            if !first {
                text.push_str("\n\n");
            }
            first = false;
            text.push_str(part.as_str());
        }
    }
    Ok(text)
}

fn project(message: &ChatMessage) -> Option<Message> {
    if !matches!(message.role.as_str(), "user" | "assistant")
        || !message.tool_call_id.is_empty()
        || has_hidden(|key| message.extra.contains_key(key))
        || message
            .extra
            .get("extra")
            .and_then(Value::as_object)
            .is_some_and(|fields| has_hidden(|key| fields.contains_key(key)))
        || refact_core::active_context::is_legacy_summary(message)
        || matches!(message.content, ChatContent::ContextFiles(_))
    {
        return None;
    }
    let signed = crate::chat::author::signed_by(message)
        .and_then(|(_, name)| Some((name, message.extra["author"]["at_ms"].as_u64()?)));
    visible_message(&message.role, message.content.content_text_only(), signed)
}

fn visible_message(role: &str, text: String, signed: Option<(&str, u64)>) -> Option<Message> {
    if text.trim().is_empty() {
        return None;
    }
    let author = signed.and_then(|(name, at_ms)| {
        refact_auth_core::Username::parse(name)
            .ok()
            .map(|name| (name.as_str().to_owned(), at_ms))
    });
    let (author, at_ms) = author.unzip();
    Some(Message {
        role: role.to_owned(),
        text,
        author,
        at_ms,
    })
}
