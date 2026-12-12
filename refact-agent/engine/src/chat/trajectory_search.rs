use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::SystemTime;

use refact_chat_api::chat_local_types::{TrajectorySourceIdentity, SEGMENT_SUMMARY_KIND};
use rusqlite::{params, Connection, TransactionBehavior};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::global_context::GlobalContext;

const MESSAGES_PER_WINDOW: usize = 4;
const WINDOW_STEP: usize = 3;
const STOP_WORDS: &[&str] = &[
    "the", "and", "for", "with", "that", "this", "from", "into", "about", "what", "where", "when",
    "why", "how", "can", "could", "should", "would", "please", "find", "search", "look", "need",
    "want", "have", "does", "doesn", "work", "was", "were", "are", "is", "it", "to", "of", "in",
    "on", "an", "or", "be", "by", "as", "at", "do",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchLimits {
    pub max_trajectories: usize,
    pub max_chars_per_trajectory: usize,
    pub max_file_bytes: u64,
    pub max_reads_per_query: usize,
}

impl Default for SearchLimits {
    fn default() -> Self {
        Self {
            max_trajectories: usize::MAX,
            max_chars_per_trajectory: usize::MAX,
            max_file_bytes: u64::MAX,
            max_reads_per_query: usize::MAX,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TrajectoryHit {
    pub trajectory_id: String,
    pub title: String,
    pub message_start: usize,
    pub message_end: usize,
    pub score: f64,
    pub snippet: String,
}

#[derive(Debug, Clone)]
struct IndexedMessage {
    index: usize,
    role: String,
    text: String,
}

fn tokens(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .map(|token| token.to_lowercase())
        .filter(|token| token.chars().count() >= 2 && !STOP_WORDS.contains(&token.as_str()))
}

pub fn query_terms(query: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    tokens(query)
        .filter(|token| seen.insert(token.clone()))
        .collect()
}

fn message_text(msg: &Value) -> String {
    if let Some(content) = msg.get("content").and_then(Value::as_str) {
        return content.to_string();
    }
    if let Some(parts) = msg.get("content").and_then(Value::as_array) {
        return parts
            .iter()
            .filter_map(|item| {
                if !matches!(
                    item.get("type")
                        .or_else(|| item.get("m_type"))
                        .and_then(Value::as_str),
                    None | Some("text" | "input_text" | "output_text")
                ) || item.get("_ui_only").and_then(Value::as_bool) == Some(true)
                {
                    return None;
                }
                item.get("text")
                    .and_then(Value::as_str)
                    .or_else(|| item.get("m_content").and_then(Value::as_str))
            })
            .collect::<Vec<_>>()
            .join("\n");
    }
    if let Some(tool_calls) = msg.get("tool_calls").and_then(Value::as_array) {
        return tool_calls
            .iter()
            .filter_map(|tc| {
                tc.get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
            })
            .map(|name| format!("[tool: {}]", name))
            .collect::<Vec<_>>()
            .join(" ");
    }
    String::new()
}

fn is_segment_summary(msg: &Value) -> bool {
    let kind = |v: Option<&Value>| {
        v.and_then(|c| c.get("kind"))
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    kind(msg.get("extra").and_then(|e| e.get("compression")))
        .or_else(|| kind(msg.get("compression")))
        .as_deref()
        == Some(SEGMENT_SUMMARY_KIND)
}

fn skip_message(msg: &Value, role: &str) -> bool {
    !matches!(role, "user" | "assistant" | "tool")
        || [Some(msg), msg.get("extra")]
            .into_iter()
            .flatten()
            .any(|value| {
                value.as_object().is_some_and(|extra| {
                    refact_core::chat_types::is_never_model_visible_parts(role, extra)
                })
            })
        || (role == "assistant" && is_segment_summary(msg))
}

fn truncate_chars(text: &str, max_chars: usize) -> &str {
    if text.len() <= max_chars {
        return text;
    }
    match text.char_indices().nth(max_chars) {
        Some((idx, _)) => &text[..idx],
        None => text,
    }
}

struct IndexedDoc {
    id: String,
    root: String,
    title: String,
    messages: Vec<IndexedMessage>,
}

fn parse_doc(path: &Path, bytes: &[u8], limits: &SearchLimits) -> Option<IndexedDoc> {
    let stem = path.file_stem()?.to_str()?;
    super::trajectories::validate_trajectory_id(stem).ok()?;
    let json: Value = serde_json::from_slice(bytes).ok()?;
    if json.get("id").and_then(Value::as_str) != Some(stem) {
        return None;
    }
    if !matches!(
        TrajectorySourceIdentity::from_json(&json),
        Ok(TrajectorySourceIdentity::Normal)
    ) {
        return None;
    }
    if super::trajectories::is_internal_trace_link_type(
        json.get("link_type").and_then(Value::as_str),
    ) {
        return None;
    }
    let raw_messages = json.get("messages").and_then(Value::as_array)?;
    let title = json
        .get("title")
        .and_then(Value::as_str)
        .filter(|title| !title.trim().is_empty())
        .unwrap_or("Untitled")
        .to_string();
    let mut messages = Vec::new();
    let mut indexed_chars = 0usize;
    for (index, msg) in raw_messages.iter().enumerate() {
        let remaining = limits
            .max_chars_per_trajectory
            .saturating_sub(indexed_chars);
        if remaining == 0 {
            break;
        }
        let role = msg
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        if skip_message(msg, &role) {
            continue;
        }
        let text = message_text(msg);
        let text = truncate_chars(&text, remaining);
        if text.trim().is_empty() {
            continue;
        }
        indexed_chars += text.chars().count();
        messages.push(IndexedMessage {
            index,
            role,
            text: text.to_string(),
        });
    }
    let root = json
        .get("root_chat_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .or_else(|| json.get("parent_id").and_then(Value::as_str))
        .unwrap_or(stem)
        .to_string();
    Some(IndexedDoc {
        id: stem.to_string(),
        root,
        title,
        messages,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RefreshStats {
    pub read: usize,
    pub pending: usize,
    pub over_cap: usize,
}

fn is_candidate_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    !name.starts_with('.') && name != "index.json" && name.ends_with(".json")
}

type SearchResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn real_dir(path: &Path) -> std::io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => Ok(meta.is_dir()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

fn list_candidates(dir: &Path) -> SearchResult<Vec<(String, SystemTime, u64)>> {
    let mut found = Vec::new();
    if !real_dir(dir)? {
        return Ok(found);
    }
    let mut folders = vec![dir.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder)? {
            let path = entry?.path();
            let meta = match std::fs::symlink_metadata(&path) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                result => result?,
            };
            if folder == dir && meta.is_dir() {
                folders.push(path);
            } else if meta.is_file() && is_candidate_file(&path) {
                if let Some(name) = path.strip_prefix(dir)?.to_str() {
                    let name = name.replace(std::path::MAIN_SEPARATOR, "/");
                    if super::trajectory_index::index_entry_file_name_is_valid(&name) {
                        found.push((name, meta.modified()?, meta.len()));
                    }
                }
            }
        }
    }
    Ok(found)
}

fn read_doc(path: &Path, limits: &SearchLimits) -> SearchResult<Option<IndexedDoc>> {
    let Some(parent) = path.parent() else {
        return Ok(None);
    };
    if !real_dir(parent)? {
        return Ok(None);
    }
    let meta = match std::fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    if !meta.is_file() || meta.len() > limits.max_file_bytes {
        return Ok(None);
    }
    match std::fs::read(path) {
        Ok(bytes) => Ok(parse_doc(path, &bytes, limits)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

#[derive(Clone, Copy)]
enum SearchMode<'a> {
    Manual,
    Recall {
        exclude_root: &'a str,
        eligible: &'a dyn Fn(&Path) -> bool,
    },
}

struct TrajectorySearchIndex {
    db: Connection,
    writer: std::fs::File,
    dir: PathBuf,
    limits: SearchLimits,
}

impl TrajectorySearchIndex {
    fn open(cache: &Path, dir: &Path, limits: SearchLimits) -> SearchResult<Self> {
        let cache = cache.join("trajectory-search");
        std::fs::create_dir_all(&cache)?;
        let key = Sha256::digest(dir.as_os_str().as_encoded_bytes());
        let writer = std::fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(cache.join(format!("{key:x}.lock")))?;
        let db = Connection::open(cache.join(format!("{key:x}.sqlite")))?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS files(path TEXT PRIMARY KEY, stamp TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS windows(
                id INTEGER PRIMARY KEY AUTOINCREMENT, path TEXT NOT NULL, first_msg INTEGER NOT NULL);
             CREATE INDEX IF NOT EXISTS windows_path ON windows(path);
             CREATE VIRTUAL TABLE IF NOT EXISTS history USING fts5(
                title, body, content='', contentless_delete=1,
                tokenize=\"unicode61 remove_diacritics 0 tokenchars '_'\");",
        )?;
        Ok(Self {
            db,
            writer,
            dir: dir.to_path_buf(),
            limits,
        })
    }

    fn refresh(&mut self) -> SearchResult<RefreshStats> {
        self.refresh_with(None, None)
    }

    fn refresh_with(
        &mut self,
        shutdown: Option<&AtomicBool>,
        names: Option<&HashSet<String>>,
    ) -> SearchResult<RefreshStats> {
        self.writer.lock()?;
        let result = self.update_files(shutdown, names);
        self.writer.unlock()?;
        result
    }

    fn update_files(
        &mut self,
        shutdown: Option<&AtomicBool>,
        names: Option<&HashSet<String>>,
    ) -> SearchResult<RefreshStats> {
        let mut files = if let Some(names) = names {
            let mut files = Vec::new();
            for name in names {
                if !super::trajectory_index::index_entry_file_name_is_valid(name) {
                    continue;
                }
                let path = self.dir.join(name);
                if !real_dir(path.parent().unwrap())? {
                    continue;
                }
                match std::fs::symlink_metadata(&path) {
                    Ok(meta) if meta.is_file() => {
                        files.push((name.clone(), meta.modified()?, meta.len()))
                    }
                    Ok(_) => (),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                    Err(e) => return Err(e.into()),
                }
            }
            files
        } else {
            list_candidates(&self.dir)?
        };
        let mut stats = RefreshStats {
            over_cap: files.len().saturating_sub(self.limits.max_trajectories),
            ..Default::default()
        };
        if stats.over_cap > 0 {
            files.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            files.truncate(self.limits.max_trajectories);
        }
        let mut old = if let Some(names) = names {
            let mut old = HashMap::new();
            let mut lookup = self.db.prepare("SELECT stamp FROM files WHERE path=?1")?;
            for name in names {
                if let Some(row) = lookup.query([name])?.next()? {
                    old.insert(name.clone(), row.get::<_, String>(0)?);
                }
            }
            old
        } else {
            self.db
                .prepare("SELECT path, stamp FROM files")?
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .collect::<rusqlite::Result<HashMap<_, _>>>()?
        };
        let mut changed = Vec::new();
        for (name, modified, size) in files {
            let stamp = format!(
                "{modified:?}:{size}:{}:{}",
                self.limits.max_file_bytes, self.limits.max_chars_per_trajectory
            );
            if old.get(&name) == Some(&stamp) {
                old.remove(&name);
            } else {
                changed.push((name, stamp, size));
            }
        }
        let mut tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for name in old.keys() {
            tx.execute(
                "DELETE FROM history WHERE rowid IN (SELECT id FROM windows WHERE path=?1)",
                [name],
            )?;
            tx.execute("DELETE FROM windows WHERE path=?1", [name])?;
            tx.execute("DELETE FROM files WHERE path=?1", [name])?;
        }
        stats.pending = changed.len();
        let mut batch_bytes = 0;
        for (name, stamp, size) in changed.into_iter().take(self.limits.max_reads_per_query) {
            if shutdown.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                return Err("history indexing interrupted by shutdown".into());
            }
            if batch_bytes >= 8 * 1024 * 1024 || stats.read > 0 && stats.read % 64 == 0 {
                tx.commit()?;
                tx = self
                    .db
                    .transaction_with_behavior(TransactionBehavior::Immediate)?;
                batch_bytes = 0;
            }
            batch_bytes += size;
            stats.read += 1;
            stats.pending -= 1;
            tx.execute("INSERT INTO files VALUES (?1, ?2)", params![name, stamp])?;
            let Some(doc) = read_doc(&self.dir.join(&name), &self.limits)? else {
                continue;
            };
            for first in (0..doc.messages.len()).step_by(WINDOW_STEP) {
                let last = (first + MESSAGES_PER_WINDOW).min(doc.messages.len());
                let body = doc.messages[first..last]
                    .iter()
                    .map(|m| m.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                tx.prepare_cached("INSERT INTO windows(path, first_msg) VALUES (?1, ?2)")?
                    .execute(params![name, first])?;
                tx.prepare_cached("INSERT INTO history(rowid, title, body) VALUES (?1, ?2, ?3)")?
                    .execute(params![tx.last_insert_rowid(), doc.title, body])?;
                if last == doc.messages.len() {
                    break;
                }
            }
        }
        tx.commit()?;
        Ok(stats)
    }

    fn search(
        &self,
        terms: &[String],
        top_n: usize,
        mode: SearchMode<'_>,
    ) -> SearchResult<Vec<(PathBuf, TrajectoryHit)>> {
        if terms.is_empty() || top_n == 0 {
            return Ok(Vec::new());
        }
        let exclude_root = match mode {
            SearchMode::Manual => "",
            SearchMode::Recall {
                exclude_root, ..
            } => exclude_root,
        };
        let query = terms
            .iter()
            .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(" OR ");
        let mut stmt = self.db.prepare(
            "SELECT windows.path, windows.first_msg, history.rank
             FROM history JOIN windows ON windows.id=history.rowid
             WHERE history MATCH ?1 AND rank MATCH 'bm25(1.5,1.0)'
             ORDER BY history.rank, windows.path, windows.first_msg",
        )?;
        let mut rows = stmt.query([query])?;
        let mut hits = Vec::new();
        let mut seen = HashSet::new();
        while let Some(row) = rows.next()? {
            let name: String = row.get(0)?;
            if !seen.insert(name.clone())
                || !super::trajectory_index::index_entry_file_name_is_valid(&name)
            {
                continue;
            }
            let path = self.dir.join(name);
            if let SearchMode::Recall {
                eligible, ..
            } = mode
            {
                if !eligible(&path) {
                    continue;
                }
            }
            if !exclude_root.is_empty()
                && (path.file_stem() == Some(exclude_root.as_ref())
                    || path.parent() == Some(self.dir.join(exclude_root).as_path()))
            {
                continue;
            }
            let Some(doc) = read_doc(&path, &self.limits)? else {
                continue;
            };
            if !exclude_root.is_empty() && doc.root == exclude_root {
                continue;
            }
            let first: usize = row.get(1)?;
            let Some(messages) = doc
                .messages
                .get(first..(first + MESSAGES_PER_WINDOW).min(doc.messages.len()))
            else {
                continue;
            };
            let (Some(start), Some(end)) = (messages.first(), messages.last()) else {
                continue;
            };
            if !messages
                .iter()
                .any(|message| tokens(&message.text).any(|word| terms.contains(&word)))
                && !tokens(&doc.title).any(|word| terms.contains(&word))
            {
                continue;
            }
            hits.push((
                path,
                TrajectoryHit {
                    trajectory_id: doc.id,
                    title: doc.title,
                    message_start: start.index,
                    message_end: end.index,
                    score: -row.get::<_, f64>(2)?,
                    snippet: snippet(messages, terms),
                },
            ));
            if hits.len() >= top_n {
                break;
            }
        }
        Ok(hits)
    }
}

fn snippet(messages: &[IndexedMessage], terms: &[String]) -> String {
    let matching: Vec<&IndexedMessage> = messages
        .iter()
        .filter(|message| tokens(&message.text).any(|token| terms.contains(&token)))
        .collect();
    let shown = if matching.is_empty() {
        messages.iter().take(1).collect()
    } else {
        matching
    };
    shown
        .into_iter()
        .map(|message| format!("[msg {}] {}: {}", message.index, message.role, message.text))
        .collect::<Vec<_>>()
        .join("\n")
}

async fn project_history(
    gcx: Arc<GlobalContext>,
    project: PathBuf,
    terms: Vec<String>,
    exclude_root: String,
    limit: usize,
    eligible: impl Fn(&Path) -> bool + Send + 'static,
    changes: Option<HashSet<String>>,
) -> Result<Vec<(PathBuf, TrajectoryHit)>, String> {
    let roots = crate::files_correction::get_project_dirs(gcx.clone()).await;
    if !roots.contains(&project) {
        return Err("history search requires a registered project root".into());
    }
    tokio::task::spawn_blocking(move || -> SearchResult<_> {
        let folder = project.join(".refact");
        if !real_dir(&folder)? || folder == gcx.config_dir {
            return Ok(Vec::new());
        }
        let dir = folder.join("trajectories");
        if !real_dir(&dir)? {
            return Ok(Vec::new());
        }
        let mut index = TrajectorySearchIndex::open(&gcx.cache_dir, &dir, SearchLimits::default())?;
        if limit == 0 {
            index.refresh_with(Some(&gcx.shutdown_flag), changes.as_ref())?;
        }
        index.search(
            &terms,
            limit,
            SearchMode::Recall {
                exclude_root: &exclude_root,
                eligible: &eligible,
            },
        )
    })
    .await
    .map_err(|error| format!("project history task failed: {error}"))?
    .map_err(|error| format!("project history search failed: {error}"))
}

pub async fn index_project(gcx: Arc<GlobalContext>, project: PathBuf) -> Result<(), String> {
    update_project(gcx, project, None).await
}

pub(crate) async fn update_project(
    gcx: Arc<GlobalContext>,
    project: PathBuf,
    changes: Option<HashSet<String>>,
) -> Result<(), String> {
    project_history(
        gcx,
        project,
        Vec::new(),
        String::new(),
        0,
        |_| true,
        changes,
    )
    .await
    .map(|_| ())
}

pub async fn recall_project(
    gcx: Arc<GlobalContext>,
    project: PathBuf,
    query: String,
    exclude_root: String,
    limit: usize,
    eligible: impl Fn(&Path) -> bool + Send + 'static,
) -> Result<Vec<(PathBuf, TrajectoryHit)>, String> {
    let terms = query_terms(&query);
    if limit == 0 || terms.is_empty() {
        return Ok(Vec::new());
    }
    project_history(gcx, project, terms, exclude_root, limit, eligible, None).await
}

pub async fn search_saved_trajectories(
    cache: PathBuf,
    dirs: Vec<PathBuf>,
    terms: Vec<String>,
    top_n: usize,
    limits: SearchLimits,
) -> Result<(Vec<TrajectoryHit>, RefreshStats), String> {
    tokio::task::spawn_blocking(move || -> SearchResult<_> {
        let mut hits = Vec::new();
        let mut stats = RefreshStats::default();
        for dir in dirs {
            let mut index = TrajectorySearchIndex::open(&cache, &dir, limits)?;
            let refreshed = index.refresh()?;
            stats.read += refreshed.read;
            stats.pending += refreshed.pending;
            stats.over_cap += refreshed.over_cap;
            hits.extend(
                index
                    .search(&terms, top_n, SearchMode::Manual)?
                    .into_iter()
                    .map(|(_, hit)| hit),
            );
        }
        hits.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.trajectory_id.cmp(&b.trajectory_id))
        });
        let mut seen = HashSet::new();
        hits.retain(|hit| seen.insert(hit.trajectory_id.clone()));
        hits.truncate(top_n);
        Ok((hits, stats))
    })
    .await
    .map_err(|error| format!("trajectory search task failed: {error}"))?
    .map_err(|error| format!("trajectory search failed: {error}"))
}

#[cfg(test)]
#[path = "trajectory_search_tests.rs"]
mod tests;
