//! Durable feed history of a chat: the last chat-visible snapshot of each feed and the media of
//! its items, kept in the chat's Python workspace under `feeds/`, so the history has the
//! workspace's project scope and goes away with it when the chat is deleted.
//!
//! * [`Archive::persist`] stores one full feed snapshot. A snapshot whose `version` is not newer
//!   than the stored one is ignored, so racing deliveries never roll a record back. Bytes leave
//!   the record: each non-text part with content is written once to `feeds/media/<media_id>`,
//!   named after its feed and its bytes, and the record keeps the `media_id`. A part whose item
//!   revision and content fingerprint are unchanged reuses its file without being decoded again;
//!   files the record no longer references are removed after the record is replaced.
//!   `chat="latest"` keeps the newest item only; `chat="off"` keeps a record without items, so
//!   the feed stays hidden and an older visible snapshot cannot bring it back.
//! * [`Archive::view`] merges the registry's live list with the stored feeds and never writes.
//!   Live `chat="off"` feeds are hidden. Stored feeds that are no longer live are shown ended;
//!   one whose last record was not an end is `interrupted`, its open items `partial` and its
//!   unfinished parts closed: a cold restart claims no continuity. A live part whose bytes are
//!   stored carries `media_id` instead of `m_content`; a part not stored yet (an update racing
//!   its delivery, or a feed never stored) stays inline within a bounded budget.
//! * [`Archive::media`] reads stored bytes back, across restarts, after checking them against
//!   their id. Missing or changed bytes are `None`, which the chat shows as expired media.
//!
//! The workspace is only looked up ([`PythonWorkspace::existing_for_chat`]); `feeds/` and
//! `feeds/media/` are created one level at a time inside a workspace directory that already
//! exists. A delivery to a deleted chat finds nothing to write into and never recreates its
//! storage, and [`Archive::end_chat`] stops writes for a chat being deleted. Lookups and loaded
//! records are cached per chat, so ordinary refreshes do not scan the disk.
//!
//! Callers must not hold the chat's session lock: a workspace lookup may take it.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex as AMutex;

use crate::app_state::AppState;
use crate::python_tool::workspace::{atomic_write, PythonWorkspace};

const SCHEMA: u32 = 1;
const FEEDS_DIR: &str = "feeds";
const MEDIA_DIR: &str = "media";
/// `atomic_write` leaves a lock file with this extension next to what it wrote.
const LOCK_EXTENSION: &str = "trajectory.lock";
const LOCK_SUFFIX: &str = ".trajectory.lock";
const RECORD_KEY_LEN: usize = 32;
const MEDIA_PREFIX_LEN: usize = 16;
const MEDIA_ID_LEN: usize = 48;
const FINGERPRINT_WINDOW: usize = 4096;
const MAX_RECORD_FILES: usize = 512;
const MAX_RECORD_READ: u64 = 16 << 20;
/// Unreferenced media, staging and lock files older than this are swept; younger ones may
/// belong to a write still in flight.
const LEFTOVER_GRACE: Duration = Duration::from_secs(3600);
/// A found workspace is looked up again by writes after this long; reads keep it.
const FOUND_TTL: Duration = Duration::from_secs(60);
/// A missing workspace or a failed lookup is looked up again after this long by writes...
const MISSING_TTL: Duration = Duration::from_secs(2);
/// ...and after this long by reads.
const READ_MISSING_TTL: Duration = Duration::from_secs(30);
const MAX_CHATS: usize = 256;
const MAX_ENDED: usize = 1024;
/// Part states after which nothing more arrives for a part.
const FINISHED: [&str; 10] = [
    "ready",
    "complete",
    "completed",
    "done",
    "failed",
    "error",
    "partial",
    "cancelled",
    "unavailable",
    "expired",
];

const INTERRUPTED_BY_RESTART: &str =
    "interrupted: the engine restarted while this feed was running";
const INTERRUPTED: &str = "interrupted: the feed stopped without a final update";
const INTERRUPTED_PART: &str = "Interrupted before this part finished";
const MISSING_MEDIA: &str = "This media is no longer stored";
const OVER_BUDGET: &str = "Removed to keep this chat's feed history within its storage limit";
const TOO_LARGE: &str = "Too large to keep in this chat's feed history";
const NOT_BASE64: &str = "Not saved: its content is not valid base64";
const BAD_TYPE: &str = "Not saved: unsupported media type";
const SAVING: &str = "Still being saved; it appears on the next refresh";

#[derive(Clone, Copy, Debug)]
struct Limits {
    /// Feed records per chat; beyond it the oldest go, ended feeds first.
    records: usize,
    /// Items per record; the newest are kept.
    items: usize,
    /// Serialized record size; beyond it the oldest items are dropped, never the newest.
    record_bytes: usize,
    /// Bytes of one media file.
    media_file: usize,
    /// Media bytes per chat; beyond it the oldest media expire, ended feeds first.
    media_budget: u64,
    /// Base64 characters one view returns inline for parts not stored yet.
    inline_chars: usize,
    /// Base64 characters one view decodes to recognize stored parts whose item changed.
    hash_chars: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            records: 64,
            items: 256,
            record_bytes: 4 << 20,
            media_file: super::registry::MAX_PART_BYTES,
            media_budget: 256 << 20,
            inline_chars: 8 << 20,
            hash_chars: super::registry::MAX_PART_BYTES.div_ceil(3) * 4 + 128,
        }
    }
}

/// The feed history of every chat of one runtime; see the module documentation.
#[derive(Default)]
pub struct Archive {
    inner: parking_lot::Mutex<Inner>,
    /// Names this runtime in its records, to tell a restart from a feed that stopped here.
    instance: OnceLock<String>,
    limits: Limits,
}

#[derive(Default)]
struct Inner {
    chats: HashMap<String, Slot>,
    ended: HashSet<String>,
    ended_order: VecDeque<String>,
}

struct Slot {
    chat: Arc<AMutex<Chat>>,
    used: Instant,
    /// The last persist's problem, shown with the chat's feeds until a persist succeeds.
    warning: Option<String>,
}

#[derive(Default)]
struct Chat {
    lookup: Option<Lookup>,
    store: Option<Store>,
}

struct Lookup {
    workspace: Result<Option<PathBuf>, String>,
    at: Instant,
}

/// One chat's `feeds/` directory as loaded, plus what this runtime wrote there since.
struct Store {
    root: PathBuf,
    /// `feeds/` and `feeds/media/` exist.
    ready: bool,
    swept: bool,
    records: HashMap<String, Record>,
    /// Media files on disk: id → size.
    files: HashMap<String, u64>,
    /// Keys of record files that were found but not loaded; their media are never swept.
    unloaded: HashSet<String>,
    /// Files a sweep removes once they are old enough: unreferenced media, staging files and
    /// lock files of nothing.
    leftovers: Vec<(PathBuf, Option<SystemTime>)>,
}

impl Store {
    fn referenced(&self) -> HashSet<String> {
        self.records
            .values()
            .flat_map(|record| record.media())
            .map(str::to_owned)
            .collect()
    }

    fn mime_of(&self, media: &str) -> Option<String> {
        self.records
            .values()
            .flat_map(|record| record.parts.iter())
            .find(|part| part.media.as_deref() == Some(media))
            .map(|part| part.mime.clone())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Record {
    schema: u32,
    feed_id: String,
    instance: String,
    #[serde(default)]
    version: Option<u64>,
    created_ms: u64,
    saved_ms: u64,
    /// The feed as the chat shows it, with `media_id` in place of media bytes.
    feed: Value,
    #[serde(default)]
    parts: Vec<PartRef>,
}

impl Record {
    fn media(&self) -> impl Iterator<Item = &str> + '_ {
        self.parts.iter().filter_map(|part| part.media.as_deref())
    }

    fn media_bytes(&self) -> u64 {
        let mut seen = HashSet::new();
        self.parts
            .iter()
            .filter_map(|part| part.media.as_deref().map(|media| (media, part.bytes)))
            .filter(|(media, _)| seen.insert(*media))
            .map(|(_, bytes)| bytes)
            .sum()
    }

    fn ended(&self) -> bool {
        self.feed.get("state").and_then(Value::as_str) == Some("ended")
    }

    fn hidden(&self) -> bool {
        self.feed.get("chat").and_then(Value::as_str) == Some("off")
    }
}

/// What was stored for one part: its media file, or `None` when its bytes were not kept (the
/// part then says why).
#[derive(Clone, Debug, Serialize, Deserialize)]
struct PartRef {
    seq: u64,
    part: String,
    revision: u64,
    fp: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    media: Option<String>,
    mime: String,
    #[serde(default)]
    bytes: u64,
}

/// A record's parts by item and part id, with the stored part each one belongs to.
struct PartIndex<'r> {
    parts: HashMap<u64, HashMap<&'r str, (&'r PartRef, &'r Map<String, Value>)>>,
}

impl<'r> PartIndex<'r> {
    fn new(record: &'r Record) -> Self {
        let mut stored: HashMap<u64, HashMap<&'r str, &'r Map<String, Value>>> = HashMap::new();
        let items = record.feed.get("items").and_then(Value::as_array);
        for item in items.into_iter().flatten().filter_map(Value::as_object) {
            let Some(seq) = item.get("seq").and_then(Value::as_u64) else {
                continue;
            };
            let parts = item.get("parts").and_then(Value::as_array);
            for part in parts.into_iter().flatten().filter_map(Value::as_object) {
                if let Some(id) = part.get("id").and_then(Value::as_str) {
                    stored.entry(seq).or_default().insert(id, part);
                }
            }
        }
        let mut parts: HashMap<u64, HashMap<&'r str, (&'r PartRef, &'r Map<String, Value>)>> =
            HashMap::new();
        for reference in &record.parts {
            let part = stored
                .get(&reference.seq)
                .and_then(|item| item.get(reference.part.as_str()));
            if let Some(part) = part {
                parts
                    .entry(reference.seq)
                    .or_default()
                    .insert(reference.part.as_str(), (reference, *part));
            }
        }
        Self {
            parts,
        }
    }

    fn get(&self, seq: u64, id: &str) -> Option<(&'r PartRef, &'r Map<String, Value>)> {
        self.parts.get(&seq)?.get(id).copied()
    }
}

enum Stop {
    /// The chat ended or its workspace vanished: there is nothing to write into.
    Gone,
    Failed(String),
}

enum Saved {
    /// Nothing to store: no workspace, an older snapshot, or a feed that was never shown.
    Skipped,
    /// The record is stored; `cleanup` says what could not be removed afterwards.
    Stored { cleanup: Option<String> },
}

impl From<String> for Stop {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

enum Locate<'a> {
    App(&'a AppState),
    #[cfg(test)]
    Fixed(Option<PathBuf>),
}

impl Locate<'_> {
    /// The chat's existing workspace directory; never creates one.
    async fn workspace(&self, chat_id: &str) -> Result<Option<PathBuf>, String> {
        match self {
            Self::App(app) => {
                let Some(workspace) = PythonWorkspace::existing_for_chat(app, chat_id).await?
                else {
                    return Ok(None);
                };
                let dir = workspace.dir().to_path_buf();
                let exists = crate::chat::trajectories::real_dir_tree_exists(&dir).await?;
                Ok(exists.then_some(dir))
            }
            #[cfg(test)]
            Self::Fixed(dir) => Ok(dir.clone().filter(|dir| dir.is_dir())),
        }
    }
}

struct Budget {
    inline: usize,
    hash: usize,
}

struct Prepared {
    record: Record,
    blobs: Vec<(String, Vec<u8>)>,
}

impl Archive {
    pub fn valid_media_id(id: &str) -> bool {
        is_hex(id, MEDIA_ID_LEN)
    }

    /// Coalesce queued changes to the newest registry version under the archive lock.
    pub(super) async fn persist(
        &self,
        app: &AppState,
        chat_id: &str,
        id: &str,
    ) -> Result<(), String> {
        self.store_snapshot(&Locate::App(app), chat_id, id, None)
            .await
    }

    /// Live display snapshots merged with stored history. Never writes.
    pub async fn view(&self, app: &AppState, chat_id: &str) -> Result<Value, String> {
        let live = app.runtime.feeds.list_json(chat_id, 0, false);
        self.view_at(&Locate::App(app), chat_id, live).await
    }

    /// The media type and bytes of a stored `media_id`; `None` when it is unknown, missing or
    /// no longer matches its id. A malformed id is an error.
    pub async fn media(
        &self,
        app: &AppState,
        chat_id: &str,
        media_id: &str,
    ) -> Result<Option<(String, Vec<u8>)>, String> {
        self.media_at(&Locate::App(app), chat_id, media_id).await
    }

    /// Forgets a chat whose storage is being deleted (or whose engine is stopping) and refuses
    /// any further write for it in this runtime.
    pub fn end_chat(&self, chat_id: &str) {
        let mut inner = self.inner.lock();
        inner.chats.remove(chat_id);
        if inner.ended.insert(chat_id.to_owned()) {
            inner.ended_order.push_back(chat_id.to_owned());
            while inner.ended_order.len() > MAX_ENDED {
                if let Some(oldest) = inner.ended_order.pop_front() {
                    inner.ended.remove(&oldest);
                }
            }
        }
    }

    /// The chat's current feed history problem, if a persist failed.
    pub fn warning(&self, chat_id: &str) -> Option<String> {
        self.inner
            .lock()
            .chats
            .get(chat_id)
            .and_then(|slot| slot.warning.clone())
    }

    #[cfg(test)]
    fn with_limits(limits: Limits) -> Self {
        Self {
            limits,
            ..Self::default()
        }
    }

    fn instance(&self) -> &str {
        self.instance
            .get_or_init(|| uuid::Uuid::new_v4().simple().to_string())
    }

    fn guard(&self, chat_id: &str) -> Result<(), Stop> {
        if self.inner.lock().ended.contains(chat_id) {
            return Err(Stop::Gone);
        }
        Ok(())
    }

    fn set_warning(&self, chat_id: &str, warning: Option<String>) {
        if let Some(slot) = self.inner.lock().chats.get_mut(chat_id) {
            slot.warning = warning;
        }
    }

    /// The chat's state, or `None` once the chat ended.
    fn slot(&self, chat_id: &str) -> Option<Arc<AMutex<Chat>>> {
        let mut inner = self.inner.lock();
        if inner.ended.contains(chat_id) {
            return None;
        }
        let now = Instant::now();
        if let Some(slot) = inner.chats.get_mut(chat_id) {
            slot.used = now;
            return Some(slot.chat.clone());
        }
        if inner.chats.len() >= MAX_CHATS {
            // Only slots nobody holds go; they load again from disk when needed.
            let mut idle: Vec<(Instant, String)> = inner
                .chats
                .iter()
                .filter(|(_, slot)| Arc::strong_count(&slot.chat) == 1)
                .map(|(id, slot)| (slot.used, id.clone()))
                .collect();
            idle.sort();
            for (_, id) in idle.into_iter().take(MAX_CHATS / 4) {
                inner.chats.remove(&id);
            }
        }
        let chat = Arc::new(AMutex::new(Chat::default()));
        inner.chats.insert(
            chat_id.to_owned(),
            Slot {
                chat: chat.clone(),
                used: now,
                warning: None,
            },
        );
        Some(chat)
    }

    /// The chat's workspace directory, looked up again only when the cached answer is stale.
    async fn workspace(
        &self,
        locate: &Locate<'_>,
        chat_id: &str,
        slot: &AMutex<Chat>,
        write: bool,
    ) -> Result<Option<PathBuf>, String> {
        {
            let chat = slot.lock().await;
            if let Some(lookup) = &chat.lookup {
                let age = lookup.at.elapsed();
                let fresh = match (&lookup.workspace, write) {
                    (Ok(Some(_)), false) => true,
                    (Ok(Some(_)), true) => age < FOUND_TTL,
                    (_, false) => age < READ_MISSING_TTL,
                    (_, true) => age < MISSING_TTL,
                };
                if fresh {
                    return lookup.workspace.clone();
                }
            }
        }
        // Without the chat's lock: the lookup may wait for the chat session.
        let workspace = locate.workspace(chat_id).await;
        slot.lock().await.lookup = Some(Lookup {
            workspace: workspace.clone(),
            at: Instant::now(),
        });
        workspace
    }

    #[cfg(test)]
    async fn persist_at(
        &self,
        locate: &Locate<'_>,
        chat_id: &str,
        feed: &Value,
    ) -> Result<(), String> {
        let feed_id = feed
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or("A feed snapshot needs an id")?;
        self.store_snapshot(locate, chat_id, feed_id, Some(feed))
            .await
    }

    async fn store_snapshot(
        &self,
        locate: &Locate<'_>,
        chat_id: &str,
        feed_id: &str,
        feed: Option<&Value>,
    ) -> Result<(), String> {
        let Some(slot) = self.slot(chat_id) else {
            return Ok(());
        };
        match self.persist_in(locate, chat_id, &slot, feed_id, feed).await {
            Ok(Saved::Skipped) => Ok(()),
            Ok(Saved::Stored {
                cleanup,
            }) => {
                self.set_warning(chat_id, cleanup);
                Ok(())
            }
            Err(Stop::Gone) => {
                // The workspace vanished or the chat ended: nothing cached describes it now.
                let mut chat = slot.lock().await;
                chat.lookup = None;
                chat.store = None;
                Ok(())
            }
            Err(Stop::Failed(error)) => {
                tracing::warn!(chat_id, feed_id, %error, "feed history was not saved");
                let warning = format!("Feed history could not be saved: {error}");
                self.set_warning(chat_id, Some(warning));
                Err(error)
            }
        }
    }

    async fn persist_in(
        &self,
        locate: &Locate<'_>,
        chat_id: &str,
        slot: &AMutex<Chat>,
        feed_id: &str,
        snapshot: Option<&Value>,
    ) -> Result<Saved, Stop> {
        let Some(workspace) = self.workspace(locate, chat_id, slot, true).await? else {
            return Ok(Saved::Skipped);
        };
        let root = workspace.join(FEEDS_DIR);
        let key = record_key(feed_id);
        let mut chat = slot.lock().await;
        let store = loaded(&mut chat, &root).await?;
        if let (None, Locate::App(app), Some(saved)) = (
            snapshot,
            locate,
            store.records.get(&key).and_then(|r| r.version),
        ) {
            if app.runtime.feeds.version(chat_id, feed_id) == Some(saved) {
                return Ok(Saved::Skipped);
            }
        }
        if store.records.contains_key(&key) && !exists(&record_path(&root, &key)).await? {
            // Removed behind this runtime's back: the cache no longer describes the disk.
            *store = load_store(root.clone()).await?;
        }
        let current;
        let feed = match (snapshot, locate) {
            (Some(feed), _) => feed,
            (None, Locate::App(app)) => {
                let saved = cached_revisions(store.records.get(&key), &store.files);
                let Some(value) = app.runtime.feeds.display_snapshot(chat_id, feed_id, &saved)
                else {
                    return Ok(Saved::Skipped);
                };
                current = value;
                &current
            }
            #[cfg(test)]
            (None, Locate::Fixed(_)) => return Err(Stop::Failed("Missing feed fixture".into())),
        };
        let version = feed.get("version").and_then(Value::as_u64);
        let hidden = feed.get("chat").and_then(Value::as_str) == Some("off");
        match store.records.get(&key) {
            Some(stored) => {
                if let (Some(stored), Some(version)) = (stored.version, version) {
                    if stored >= version {
                        return Ok(Saved::Skipped);
                    }
                }
            }
            // Never shown, so there is nothing to hide.
            None if hidden => return Ok(Saved::Skipped),
            None => {}
        }
        self.prepare_dirs(chat_id, store).await?;
        let old = store.records.get(&key);
        let old_media: Vec<String> = old
            .map(|record| record.media().map(str::to_owned).collect())
            .unwrap_or_default();
        let Prepared {
            mut record,
            blobs,
        } = self.prepare(&key, feed_id, version, feed, old, &store.files)?;

        let media_dir = root.join(MEDIA_DIR);
        let mut written = Vec::new();
        for (media, bytes) in &blobs {
            written.push(media.clone());
            if store.files.contains_key(media) {
                continue;
            }
            self.guard(chat_id)?;
            let path = media_dir.join(media);
            write_file(&path, bytes).await?;
            // Media files are written once; their lock file serves nothing afterwards.
            let _ = tokio::fs::remove_file(lock_path(&path)).await;
            store.files.insert(media.clone(), bytes.len() as u64);
        }
        drop(blobs);

        let mut expired = Vec::new();
        let others: u64 = store
            .records
            .iter()
            .filter(|(other, _)| **other != key)
            .map(|(_, other)| other.media_bytes())
            .sum();
        if others + record.media_bytes() > self.limits.media_budget {
            let mut working = store.records.clone();
            working.insert(key.clone(), record);
            let (changed, gone) = expire_media(&mut working, &key, self.limits.media_budget);
            for other in changed {
                if let Some(updated) = working.remove(&other) {
                    self.guard(chat_id)?;
                    write_file(&record_path(&root, &other), &encode(&updated)?).await?;
                    store.records.insert(other, updated);
                }
            }
            record = working.remove(&key).ok_or_else(|| {
                "The feed record vanished while its media were trimmed".to_owned()
            })?;
            expired = gone;
        }

        self.guard(chat_id)?;
        write_file(&record_path(&root, &key), &encode(&record)?).await?;
        store.records.insert(key.clone(), record);

        let mut problems = Vec::new();
        let referenced = store.referenced();
        let mut doomed: Vec<String> = old_media
            .into_iter()
            .chain(expired)
            .chain(written)
            .filter(|media| !referenced.contains(media) && store.files.contains_key(media))
            .collect();
        doomed.sort();
        doomed.dedup();
        for media in doomed {
            self.guard(chat_id)?;
            match remove_media(&root, &media).await {
                Ok(()) => {
                    store.files.remove(&media);
                }
                Err(error) => problems.push(error),
            }
        }

        let excess = store.records.len().saturating_sub(self.limits.records);
        if excess > 0 {
            let mut victims: Vec<(bool, u64, String)> = store
                .records
                .iter()
                .filter(|(other, _)| **other != key)
                .map(|(other, record)| (!record.ended(), record.saved_ms, other.clone()))
                .collect();
            victims.sort();
            for (_, _, victim) in victims.into_iter().take(excess) {
                self.guard(chat_id)?;
                if let Err(error) = remove_record(&root, &victim).await {
                    problems.push(error);
                    continue;
                }
                let Some(removed) = store.records.remove(&victim) else {
                    continue;
                };
                let media: HashSet<String> = removed.media().map(str::to_owned).collect();
                for media in media {
                    match remove_media(&root, &media).await {
                        Ok(()) => {
                            store.files.remove(&media);
                        }
                        Err(error) => problems.push(error),
                    }
                }
            }
        }
        if problems.is_empty() {
            return Ok(Saved::Stored {
                cleanup: None,
            });
        }
        let problems = problems.join("; ");
        tracing::warn!(chat_id, %problems, "feed history cleanup failed");
        Ok(Saved::Stored {
            cleanup: Some(format!("Feed history cleanup failed: {problems}")),
        })
    }

    /// Creates `feeds/` and `feeds/media/` inside the existing workspace, once per load, and
    /// sweeps what interrupted writes left behind.
    async fn prepare_dirs(&self, chat_id: &str, store: &mut Store) -> Result<(), Stop> {
        if !store.ready {
            self.guard(chat_id)?;
            create_child_dir(&store.root).await?;
            create_child_dir(&store.root.join(MEDIA_DIR)).await?;
            store.ready = true;
        }
        if !store.swept {
            store.swept = true;
            for (path, modified) in std::mem::take(&mut store.leftovers) {
                if !older_than(modified, LEFTOVER_GRACE) {
                    continue;
                }
                self.guard(chat_id)?;
                if let Err(error) = remove_if_present(&path).await {
                    tracing::warn!(%error, "a feed history leftover was not removed");
                    continue;
                }
                if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
                    store.files.remove(name);
                }
            }
        }
        Ok(())
    }

    /// The record for `feed`: media bytes replaced by ids, unchanged parts reusing `old`'s files,
    /// and the bytes still to write.
    fn prepare(
        &self,
        key: &str,
        feed_id: &str,
        version: Option<u64>,
        feed: &Value,
        old: Option<&Record>,
        files: &HashMap<String, u64>,
    ) -> Result<Prepared, String> {
        let object = feed
            .as_object()
            .ok_or("A feed snapshot must be an object")?;
        let keep = match object.get("chat").and_then(Value::as_str) {
            Some("off") => 0,
            Some("latest") => 1,
            _ => self.limits.items,
        };
        let index = old.map(PartIndex::new);
        let mut refs = Vec::new();
        let mut blobs = Vec::new();
        let source: Vec<&Map<String, Value>> = object
            .get("items")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_object)
            .filter(|item| item.get("seq").and_then(Value::as_u64).is_some())
            .collect();
        let mut items = Vec::new();
        for item in &source[source.len().saturating_sub(keep)..] {
            let seq = item.get("seq").and_then(Value::as_u64).unwrap_or_default();
            let revision = item
                .get("revision")
                .and_then(Value::as_u64)
                .unwrap_or_default();
            let mut stored = without(item, "parts");
            if let Some(parts) = item.get("parts").and_then(Value::as_array) {
                let mut kept = Vec::new();
                for part in parts.iter().filter_map(Value::as_object) {
                    let prepared = self.prepare_part(
                        key,
                        part,
                        (seq, revision),
                        index.as_ref(),
                        files,
                        &mut refs,
                        &mut blobs,
                    );
                    kept.extend(prepared.map(Value::Object));
                }
                stored.insert("parts".into(), Value::Array(kept));
            }
            items.push(Value::Object(stored));
        }
        self.bound_items(&mut items, &mut refs, &mut blobs);
        let mut stored = without(object, "items");
        if object.contains_key("items") {
            stored.insert("items".into(), Value::Array(items));
        }
        let now = now_ms();
        Ok(Prepared {
            record: Record {
                schema: SCHEMA,
                feed_id: feed_id.to_owned(),
                instance: self.instance().to_owned(),
                version,
                created_ms: old.map_or(now, |record| record.created_ms),
                saved_ms: now,
                feed: Value::Object(stored),
                parts: refs,
            },
            blobs,
        })
    }

    /// One part as stored; `None` drops a part without an id, which the chat cannot show.
    #[allow(clippy::too_many_arguments)]
    fn prepare_part(
        &self,
        key: &str,
        part: &Map<String, Value>,
        (seq, revision): (u64, u64),
        index: Option<&PartIndex<'_>>,
        files: &HashMap<String, u64>,
        refs: &mut Vec<PartRef>,
        blobs: &mut Vec<(String, Vec<u8>)>,
    ) -> Option<Map<String, Value>> {
        let id = part
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())?;
        let previous = index.and_then(|index| index.get(seq, id));
        let Some((mime, content)) = binary(part) else {
            // Bytes the registry let go of (retention) stay available from the archive.
            let empty = part
                .get("m_content")
                .and_then(Value::as_str)
                .map_or(true, str::is_empty);
            let state = part.get("state").and_then(Value::as_str).unwrap_or("ready");
            if let Some((reference, stored)) = previous {
                let kept = reference
                    .media
                    .as_ref()
                    .is_some_and(|media| files.contains_key(media));
                let same_type = part
                    .get("m_type")
                    .and_then(Value::as_str)
                    .map_or(true, |mime| mime == reference.mime);
                if empty
                    && (reference.revision == revision || matches!(state, "expired" | "ready"))
                    && kept
                    && same_type
                {
                    refs.push(reference.clone());
                    return Some(stored.clone());
                }
            }
            return Some(part.clone());
        };
        let fp = fingerprint(mime, content);
        let mut stored = without(part, "m_content");
        if !stored.contains_key("m_type") {
            // An untyped data URL: keep its type, which the chat needs to show the media.
            stored.insert("m_type".into(), json!(mime));
        }
        let unchanged = previous.filter(|(reference, _)| {
            reference.revision == revision && reference.fp == fp && reference.mime == mime
        });
        if let Some((reference, kept)) = unchanged {
            match &reference.media {
                Some(media) if files.contains_key(media) => {
                    stored.insert("media_id".into(), json!(media));
                    refs.push(reference.clone());
                    return Some(stored);
                }
                // Not kept before (too large, invalid, over budget): the same bytes are not now.
                None => {
                    for field in ["state", "reason"] {
                        if let Some(value) = kept.get(field) {
                            stored.insert(field.into(), value.clone());
                        }
                    }
                    refs.push(reference.clone());
                    return Some(stored);
                }
                // Its file is gone: store the bytes again.
                Some(_) => {}
            }
        }
        let reference = |media: Option<String>, bytes: u64| PartRef {
            seq,
            part: id.to_owned(),
            revision,
            fp: fp.clone(),
            media,
            mime: mime.to_owned(),
            bytes,
        };
        match self.decode_media(mime, content) {
            Ok(bytes) => {
                let media = media_id(key, mime, &bytes);
                stored.insert("media_id".into(), json!(media));
                refs.push(reference(Some(media.clone()), bytes.len() as u64));
                if !blobs.iter().any(|(known, _)| *known == media) {
                    blobs.push((media, bytes));
                }
            }
            Err(reason) => {
                stored.insert("state".into(), json!("unavailable"));
                stored.insert("reason".into(), json!(reason));
                refs.push(reference(None, 0));
            }
        }
        Some(stored)
    }

    /// Drops the oldest items while the record is over its size limit; the newest one stays.
    fn bound_items(
        &self,
        items: &mut Vec<Value>,
        refs: &mut Vec<PartRef>,
        blobs: &mut Vec<(String, Vec<u8>)>,
    ) {
        let sizes: Vec<usize> = items
            .iter()
            .map(|item| serde_json::to_vec(item).map_or(0, |data| data.len()))
            .collect();
        let mut total: usize = sizes.iter().sum();
        let mut dropped = 0;
        while total > self.limits.record_bytes && dropped + 1 < items.len() {
            total -= sizes[dropped];
            dropped += 1;
        }
        if dropped == 0 {
            return;
        }
        items.drain(..dropped);
        let kept: HashSet<u64> = items
            .iter()
            .filter_map(|item| item.get("seq").and_then(Value::as_u64))
            .collect();
        refs.retain(|part| kept.contains(&part.seq));
        let used: HashSet<&str> = refs
            .iter()
            .filter_map(|part| part.media.as_deref())
            .collect();
        blobs.retain(|(media, _)| used.contains(media.as_str()));
    }

    fn decode_media(&self, mime: &str, content: &str) -> Result<Vec<u8>, &'static str> {
        if !valid_mime(mime) {
            return Err(BAD_TYPE);
        }
        let body = data_url_body(content).unwrap_or(content).trim();
        if body.len() / 4 * 3 > self.limits.media_file + 2 {
            return Err(TOO_LARGE);
        }
        let bytes = decode_base64(body).ok_or(NOT_BASE64)?;
        if bytes.len() > self.limits.media_file {
            return Err(TOO_LARGE);
        }
        Ok(bytes)
    }

    async fn view_at(
        &self,
        locate: &Locate<'_>,
        chat_id: &str,
        live: Value,
    ) -> Result<Value, String> {
        let Value::Array(live) = live else {
            return Err("Live feeds must be a list".into());
        };
        let live_ids: HashSet<String> = live
            .iter()
            .filter_map(|feed| feed.get("id").and_then(Value::as_str))
            .map(str::to_owned)
            .collect();
        let shown: Vec<Value> = live
            .into_iter()
            .filter(|feed| feed.get("chat").and_then(Value::as_str) != Some("off"))
            .collect();
        let mut budget = Budget {
            inline: self.limits.inline_chars,
            hash: self.limits.hash_chars,
        };
        let Some(slot) = self.slot(chat_id) else {
            let feeds = shown
                .into_iter()
                .map(|feed| present_live(feed, None, &mut budget))
                .collect();
            return Ok(Value::Array(feeds));
        };
        let workspace = self.workspace(locate, chat_id, &slot, false).await;
        let mut chat = slot.lock().await;
        let mut problem = None;
        let store: Option<&Store> = match workspace {
            Ok(Some(workspace)) => match loaded(&mut chat, &workspace.join(FEEDS_DIR)).await {
                Ok(store) => Some(&*store),
                Err(error) => {
                    problem = Some(error);
                    None
                }
            },
            Ok(None) => {
                chat.store = None;
                None
            }
            Err(error) => {
                problem = Some(error);
                None
            }
        };
        // Oldest first by when each feed was first stored, so a feed keeps its place when it
        // stops being live; live feeds not stored yet follow in the registry's order.
        let mut ordered: Vec<((u64, String, usize), Value)> = Vec::new();
        if let Some(store) = store {
            let stored = store
                .records
                .values()
                .filter(|record| !record.hidden() && !live_ids.contains(&record.feed_id));
            for record in stored {
                let order = (record.created_ms, record.feed_id.clone(), ordered.len());
                ordered.push((order, self.present_stored(record, &store.files)));
            }
        }
        for feed in shown {
            let record = store.and_then(|store| {
                let id = feed.get("id").and_then(Value::as_str)?;
                store
                    .records
                    .get(&record_key(id))
                    .map(|record| (record, &store.files))
            });
            let feed = match locate {
                Locate::App(app) => {
                    let saved = record
                        .map(|(r, files)| cached_revisions(Some(r), files))
                        .unwrap_or_default();
                    let Some(id) = feed["id"].as_str() else {
                        continue;
                    };
                    let Some(current) = app.runtime.feeds.display_snapshot(chat_id, id, &saved)
                    else {
                        continue;
                    };
                    if current["chat"] == "off" {
                        continue;
                    }
                    current
                }
                #[cfg(test)]
                Locate::Fixed(_) => feed,
            };
            let order = match record {
                Some((record, _)) => (record.created_ms, record.feed_id.clone(), ordered.len()),
                None => (u64::MAX, String::new(), ordered.len()),
            };
            ordered.push((order, present_live(feed, record, &mut budget)));
        }
        ordered.sort_by(|a, b| a.0.cmp(&b.0));
        let mut feeds: Vec<Value> = ordered.into_iter().map(|(_, feed)| feed).collect();
        let warning = match problem {
            Some(error) => {
                tracing::warn!(chat_id, %error, "feed history is unavailable");
                Some(format!("Feed history is unavailable: {error}"))
            }
            None => self.warning(chat_id),
        };
        if let Some(warning) = warning {
            for feed in feeds.iter_mut().filter_map(Value::as_object_mut) {
                feed.insert("archive_warning".into(), json!(warning));
            }
        }
        Ok(Value::Array(feeds))
    }

    /// A stored feed that is no longer live, as the chat shows it.
    fn present_stored(&self, record: &Record, files: &HashMap<String, u64>) -> Value {
        let mut feed = record.feed.clone();
        if let Some(object) = feed.as_object_mut() {
            if !record.ended() {
                let why = if record.instance == self.instance() {
                    INTERRUPTED
                } else {
                    INTERRUPTED_BY_RESTART
                };
                let ending = object
                    .get("end_reason")
                    .and_then(Value::as_str)
                    .filter(|reason| !reason.is_empty());
                let reason = match ending {
                    Some(ending) => format!("{why} (it was ending: {ending})"),
                    None => why.to_owned(),
                };
                object.insert("state".into(), json!("ended"));
                object.insert("end_reason".into(), json!(reason));
                object.insert("interrupted".into(), json!(true));
            }
            object.insert("archived".into(), json!(true));
        }
        if let Some(items) = feed.get_mut("items").and_then(Value::as_array_mut) {
            for item in items.iter_mut().filter_map(Value::as_object_mut) {
                if item.get("state").and_then(Value::as_str) == Some("open") {
                    item.insert("state".into(), json!("partial"));
                    item.insert("interrupted".into(), json!(true));
                }
                let Some(parts) = item.get_mut("parts").and_then(Value::as_array_mut) else {
                    continue;
                };
                for part in parts.iter_mut().filter_map(Value::as_object_mut) {
                    close_part(part, files);
                }
            }
        }
        feed
    }

    async fn media_at(
        &self,
        locate: &Locate<'_>,
        chat_id: &str,
        media_id: &str,
    ) -> Result<Option<(String, Vec<u8>)>, String> {
        if !Self::valid_media_id(media_id) {
            return Err("Invalid media id".into());
        }
        let Some(slot) = self.slot(chat_id) else {
            return Ok(None);
        };
        let Some(workspace) = self.workspace(locate, chat_id, &slot, false).await? else {
            return Ok(None);
        };
        let (path, mime) = {
            let mut chat = slot.lock().await;
            let store = loaded(&mut chat, &workspace.join(FEEDS_DIR)).await?;
            if !store.files.contains_key(media_id) {
                return Ok(None);
            }
            let Some(mime) = store.mime_of(media_id) else {
                return Ok(None);
            };
            (store.root.join(MEDIA_DIR).join(media_id), mime)
        };
        let limit = self.limits.media_file as u64;
        let (id, kind) = (media_id.to_owned(), mime.clone());
        let read = tokio::task::spawn_blocking(move || read_media(&path, &kind, &id, limit))
            .await
            .map_err(|error| format!("Reading feed media failed: {error}"))??;
        match read {
            Some(bytes) => Ok(Some((mime, bytes))),
            None => {
                // Missing or changed bytes: shown expired, and stored again by a live feed.
                if let Some(store) = slot.lock().await.store.as_mut() {
                    store.files.remove(media_id);
                }
                Ok(None)
            }
        }
    }
}

fn cached_revisions(record: Option<&Record>, files: &HashMap<String, u64>) -> HashMap<u64, u64> {
    let Some(record) = record else {
        return HashMap::new();
    };
    let mut saved = HashMap::new();
    for item in record.feed["items"].as_array().into_iter().flatten() {
        let (Some(seq), Some(revision), Some(parts)) = (
            item["seq"].as_u64(),
            item["revision"].as_u64(),
            item["parts"].as_array(),
        ) else {
            continue;
        };
        if !parts.is_empty()
            && parts.iter().all(|p| {
                p["media_id"]
                    .as_str()
                    .is_some_and(|id| files.contains_key(id))
            })
        {
            saved.insert(seq, revision);
        }
    }
    saved
}

/// A live feed as the chat shows it: parts whose bytes are stored by `media_id`, the others
/// inline while `budget` lasts, newest items first.
fn present_live(
    mut feed: Value,
    stored: Option<(&Record, &HashMap<String, u64>)>,
    budget: &mut Budget,
) -> Value {
    let index = stored.map(|(record, _)| PartIndex::new(record));
    let key = stored.map(|(record, _)| record_key(&record.feed_id));
    let files = stored.map(|(_, files)| files);
    if let Some(items) = feed.get_mut("items").and_then(Value::as_array_mut) {
        for item in items.iter_mut().rev() {
            let seq = item.get("seq").and_then(Value::as_u64);
            let revision = item
                .get("revision")
                .and_then(Value::as_u64)
                .unwrap_or_default();
            let Some(parts) = item.get_mut("parts").and_then(Value::as_array_mut) else {
                continue;
            };
            for part in parts.iter_mut().filter_map(Value::as_object_mut) {
                let id = part.get("id").and_then(Value::as_str).unwrap_or_default();
                let previous = seq
                    .zip(index.as_ref())
                    .and_then(|(seq, index)| index.get(seq, id));
                present_live_part(part, revision, previous, key.as_deref(), files, budget);
            }
        }
    }
    feed
}

fn present_live_part(
    part: &mut Map<String, Value>,
    revision: u64,
    previous: Option<(&PartRef, &Map<String, Value>)>,
    key: Option<&str>,
    files: Option<&HashMap<String, u64>>,
    budget: &mut Budget,
) {
    let stored_media = |reference: &PartRef| {
        reference
            .media
            .clone()
            .filter(|media| files.is_some_and(|files| files.contains_key(media)))
    };
    if binary(part).is_none() {
        // Bytes the registry let go of (retention) stay available from the archive.
        let empty = part
            .get("m_content")
            .and_then(Value::as_str)
            .map_or(true, str::is_empty);
        let state = part.get("state").and_then(Value::as_str).unwrap_or("ready");
        if let Some((reference, stored)) = previous.filter(|(r, _)| {
            empty && (r.revision == revision || matches!(state, "expired" | "ready"))
        }) {
            let same_type = part
                .get("m_type")
                .and_then(Value::as_str)
                .map_or(true, |mime| mime == reference.mime);
            if same_type && stored_media(reference).is_some() {
                *part = stored.clone();
            }
        }
        return;
    }
    let Some((mime, content)) = binary(part) else {
        return;
    };
    // An untyped data URL gets the type it carries, which the chat needs to show the media.
    let untyped = (!part.contains_key("m_type")).then(|| mime.to_owned());
    let mut media = None;
    if let Some((reference, _)) = previous {
        if let Some(stored) = stored_media(reference) {
            if reference.revision == revision
                && reference.fp == fingerprint(mime, content)
                && reference.mime == mime
            {
                media = Some(stored);
            } else if reference.mime == mime && content.len() <= budget.hash {
                // The item changed (a repeat, say): its bytes may still be the stored ones.
                budget.hash -= content.len();
                let body = data_url_body(content).unwrap_or(content).trim();
                let same = key
                    .zip(decode_base64(body))
                    .is_some_and(|(key, bytes)| media_id(key, mime, &bytes) == stored);
                if same {
                    media = Some(stored);
                }
            }
        }
    }
    if let Some(media) = media {
        part.remove("m_content");
        part.insert("media_id".into(), json!(media));
        if let Some(mime) = untyped {
            part.insert("m_type".into(), json!(mime));
        }
        return;
    }
    let body = data_url_body(content);
    let length = body.map_or(content.len(), str::len);
    if length <= budget.inline {
        budget.inline -= length;
        if let Some(body) = body.map(str::to_owned) {
            part.insert("m_content".into(), Value::String(body));
        }
        if let Some(mime) = untyped {
            part.insert("m_type".into(), json!(mime));
        }
        return;
    }
    let decided = previous
        .filter(|(reference, _)| reference.media.is_none() && reference.revision == revision);
    part.remove("m_content");
    match decided {
        Some((_, stored)) => {
            for field in ["state", "reason"] {
                if let Some(value) = stored.get(field) {
                    part.insert(field.into(), value.clone());
                }
            }
        }
        None => {
            part.insert("reason".into(), json!(SAVING));
        }
    }
}

/// A stored part of a feed that is no longer live: missing media expire, unfinished work is
/// interrupted.
fn close_part(part: &mut Map<String, Value>, files: &HashMap<String, u64>) {
    let missing = part
        .get("media_id")
        .and_then(Value::as_str)
        .map(|media| !files.contains_key(media));
    match missing {
        Some(true) => {
            part.remove("media_id");
            part.insert("state".into(), json!("expired"));
            part.insert("reason".into(), json!(MISSING_MEDIA));
        }
        Some(false) => {}
        None => {
            let unfinished = part
                .get("state")
                .and_then(Value::as_str)
                .is_some_and(|state| !FINISHED.contains(&state));
            if unfinished {
                part.insert("state".into(), json!("unavailable"));
                part.insert("interrupted".into(), json!(true));
                part.insert("reason".into(), json!(INTERRUPTED_PART));
            }
        }
    }
}

/// Expires the oldest stored media until `records` fit in `budget`: ended feeds before running
/// ones, older records before newer, older items before newer. The newest item of `current`,
/// the record being saved, keeps its media. Returns the other records changed and the media
/// expired.
fn expire_media(
    records: &mut HashMap<String, Record>,
    current: &str,
    budget: u64,
) -> (Vec<String>, Vec<String>) {
    let mut total = 0u64;
    let mut candidates = Vec::new();
    for (key, record) in records.iter() {
        let newest = record.parts.iter().map(|part| part.seq).max();
        let mut media: HashMap<&str, (u64, u64)> = HashMap::new();
        for part in &record.parts {
            if let Some(id) = part.media.as_deref() {
                let entry = media.entry(id).or_insert((part.seq, part.bytes));
                entry.0 = entry.0.max(part.seq);
            }
        }
        let is_current = key == current;
        for (id, (seq, bytes)) in media {
            total += bytes;
            if is_current && Some(seq) == newest {
                continue;
            }
            let order = (is_current, !record.ended(), record.saved_ms, seq);
            candidates.push((order, key.clone(), id.to_owned(), bytes));
        }
    }
    candidates.sort();
    let mut changed = Vec::new();
    let mut expired = Vec::new();
    for (_, key, id, bytes) in candidates {
        if total <= budget {
            break;
        }
        if let Some(record) = records.get_mut(&key) {
            expire_in(record, &id);
        }
        total = total.saturating_sub(bytes);
        if key != current && !changed.contains(&key) {
            changed.push(key);
        }
        expired.push(id);
    }
    (changed, expired)
}

fn expire_in(record: &mut Record, media: &str) {
    for part in record
        .parts
        .iter_mut()
        .filter(|part| part.media.as_deref() == Some(media))
    {
        part.media = None;
        part.bytes = 0;
    }
    let Some(items) = record.feed.get_mut("items").and_then(Value::as_array_mut) else {
        return;
    };
    for item in items.iter_mut() {
        let Some(parts) = item.get_mut("parts").and_then(Value::as_array_mut) else {
            continue;
        };
        for part in parts.iter_mut().filter_map(Value::as_object_mut) {
            if part.get("media_id").and_then(Value::as_str) == Some(media) {
                part.remove("media_id");
                part.insert("state".into(), json!("expired"));
                part.insert("reason".into(), json!(OVER_BUDGET));
            }
        }
    }
}

/// The chat's store for `root`, loaded on first use or when the workspace moved.
async fn loaded<'c>(chat: &'c mut Chat, root: &Path) -> Result<&'c mut Store, String> {
    if chat.store.as_ref().map_or(true, |store| store.root != root) {
        chat.store = None;
        chat.store = Some(load_store(root.to_path_buf()).await?);
    }
    chat.store
        .as_mut()
        .ok_or_else(|| "Feed history is not loaded".to_owned())
}

async fn load_store(root: PathBuf) -> Result<Store, String> {
    tokio::task::spawn_blocking(move || load(root))
        .await
        .map_err(|error| format!("Loading feed history failed: {error}"))?
}

/// Reads the records of `root` (`<workspace>/feeds`) and lists its media and leftovers.
fn load(root: PathBuf) -> Result<Store, String> {
    let mut store = Store {
        root,
        ready: false,
        swept: false,
        records: HashMap::new(),
        files: HashMap::new(),
        unloaded: HashSet::new(),
        leftovers: Vec::new(),
    };
    if !real_dir(&store.root)? {
        return Ok(store);
    }
    let mut found = Vec::new();
    let mut locks = Vec::new();
    for (path, name, meta) in list_files(&store.root)? {
        if let Some(key) = name
            .strip_suffix(".json")
            .filter(|key| is_hex(key, RECORD_KEY_LEN))
        {
            found.push((meta.modified().ok(), key.to_owned(), path, meta.len()));
        } else if let Some(target) = name.strip_suffix(LOCK_SUFFIX) {
            locks.push((path, format!("{target}.json"), meta.modified().ok()));
        } else if name.contains(".tmp.") {
            store.leftovers.push((path, meta.modified().ok()));
        }
    }
    let names: HashSet<String> = found
        .iter()
        .map(|(_, key, _, _)| format!("{key}.json"))
        .collect();
    for (path, target, modified) in locks {
        if !names.contains(&target) {
            store.leftovers.push((path, modified));
        }
    }
    // Newest first: when a directory holds too many records, the newest are the ones loaded.
    found.sort_by(|a, b| b.0.cmp(&a.0));
    for (index, (_, key, path, size)) in found.into_iter().enumerate() {
        if index >= MAX_RECORD_FILES || size > MAX_RECORD_READ {
            store.unloaded.insert(key);
            continue;
        }
        match read_record(&path) {
            Ok(record) if record_key(&record.feed_id) == key => {
                store.records.insert(key, record);
            }
            Ok(_) => {
                tracing::warn!(path = %path.display(), "a feed record does not match its name");
                store.unloaded.insert(key);
            }
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "a feed record could not be read");
                store.unloaded.insert(key);
            }
        }
    }
    let media_dir = store.root.join(MEDIA_DIR);
    if !real_dir(&media_dir)? {
        return Ok(store);
    }
    let referenced = store.referenced();
    let mut media_locks = Vec::new();
    for (path, name, meta) in list_files(&media_dir)? {
        if is_hex(&name, MEDIA_ID_LEN) {
            let owner_unloaded = store
                .unloaded
                .iter()
                .any(|key| key[..MEDIA_PREFIX_LEN] == name[..MEDIA_PREFIX_LEN]);
            if !referenced.contains(&name) && !owner_unloaded {
                store.leftovers.push((path, meta.modified().ok()));
            }
            store.files.insert(name, meta.len());
        } else if let Some(target) = name.strip_suffix(LOCK_SUFFIX) {
            media_locks.push((path, target.to_owned(), meta.modified().ok()));
        } else if name.contains(".tmp.") {
            store.leftovers.push((path, meta.modified().ok()));
        }
    }
    for (path, target, modified) in media_locks {
        if !store.files.contains_key(&target) {
            store.leftovers.push((path, modified));
        }
    }
    store.ready = true;
    Ok(store)
}

/// The regular files of `dir` with UTF-8 names; links and directories are skipped.
fn list_files(dir: &Path) -> Result<Vec<(PathBuf, String, std::fs::Metadata)>, String> {
    let listing_failed = |error: std::io::Error| format!("Cannot list {}: {error}", dir.display());
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(listing_failed)? {
        let entry = entry.map_err(listing_failed)?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_file() {
            files.push((entry.path(), name, meta));
        }
    }
    Ok(files)
}

/// Whether `path` is a real directory; something else there is an error.
fn real_dir(path: &Path) -> Result<bool, String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => Ok(true),
        Ok(_) => Err(format!("{} is not a directory", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("Cannot inspect {}: {error}", path.display())),
    }
}

fn read_record(path: &Path) -> Result<Record, String> {
    let mut data = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(MAX_RECORD_READ + 1).read_to_end(&mut data))
        .map_err(|error| error.to_string())?;
    if data.len() as u64 > MAX_RECORD_READ {
        return Err("it is too large".into());
    }
    let record: Record = serde_json::from_slice(&data).map_err(|error| error.to_string())?;
    if record.schema != SCHEMA {
        return Err(format!("unsupported schema {}", record.schema));
    }
    Ok(record)
}

/// The bytes of `path` when it is a regular file of at most `limit` bytes whose content still
/// matches `media_id`; `None` otherwise.
fn read_media(
    path: &Path,
    mime: &str,
    media_id: &str,
    limit: u64,
) -> Result<Option<Vec<u8>>, String> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("Cannot inspect {}: {error}", path.display())),
    };
    if !meta.is_file() || meta.len() > limit {
        return Ok(None);
    }
    let mut data = Vec::new();
    match std::fs::File::open(path) {
        Ok(file) => {
            file.take(limit + 1)
                .read_to_end(&mut data)
                .map_err(|error| format!("Cannot read {}: {error}", path.display()))?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("Cannot read {}: {error}", path.display())),
    }
    let intact = data.len() as u64 <= limit
        && media_id.get(MEDIA_PREFIX_LEN..) == Some(content_hash(mime, &data).as_str());
    Ok(intact.then_some(data))
}

/// `atomic_write` into a directory that exists; a directory that vanished means the chat's
/// storage is gone, never something to recreate.
async fn write_file(path: &Path, data: &[u8]) -> Result<(), Stop> {
    let Err(error) = atomic_write(path, data).await else {
        return Ok(());
    };
    let parent = path.parent().unwrap_or(path);
    match tokio::fs::symlink_metadata(parent).await {
        Err(missing) if missing.kind() == std::io::ErrorKind::NotFound => Err(Stop::Gone),
        _ => Err(Stop::Failed(format!(
            "Cannot write {}: {error}",
            path.display()
        ))),
    }
}

/// Creates one directory level; a missing parent means the chat's storage is gone.
async fn create_child_dir(path: &Path) -> Result<(), Stop> {
    match tokio::fs::create_dir(path).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(Stop::Gone),
        Err(error) => {
            return Err(Stop::Failed(format!(
                "Cannot create {}: {error}",
                path.display()
            )));
        }
    }
    match tokio::fs::symlink_metadata(path).await {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => Ok(()),
        Ok(_) => Err(Stop::Failed(format!(
            "{} is not a directory",
            path.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(Stop::Gone),
        Err(error) => Err(Stop::Failed(format!(
            "Cannot inspect {}: {error}",
            path.display()
        ))),
    }
}

async fn exists(path: &Path) -> Result<bool, String> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("Cannot inspect {}: {error}", path.display())),
    }
}

async fn remove_if_present(path: &Path) -> Result<(), String> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("Cannot remove {}: {error}", path.display())),
    }
}

async fn remove_media(root: &Path, media: &str) -> Result<(), String> {
    let path = root.join(MEDIA_DIR).join(media);
    remove_if_present(&path).await?;
    remove_if_present(&lock_path(&path)).await
}

async fn remove_record(root: &Path, key: &str) -> Result<(), String> {
    let path = record_path(root, key);
    remove_if_present(&path).await?;
    remove_if_present(&lock_path(&path)).await
}

fn record_path(root: &Path, key: &str) -> PathBuf {
    root.join(format!("{key}.json"))
}

fn lock_path(path: &Path) -> PathBuf {
    path.with_extension(LOCK_EXTENSION)
}

fn encode(record: &Record) -> Result<Vec<u8>, String> {
    serde_json::to_vec(record).map_err(|error| format!("Cannot encode a feed record: {error}"))
}

fn digest_hex(parts: &[&[u8]]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part);
    }
    hex::encode(hasher.finalize())
}

/// The file name of a feed's record; feed ids never become paths themselves.
fn record_key(feed_id: &str) -> String {
    digest_hex(&[b"refact-feed\0", feed_id.as_bytes()])[..RECORD_KEY_LEN].to_owned()
}

fn content_hash(mime: &str, bytes: &[u8]) -> String {
    digest_hex(&[mime.as_bytes(), b"\0", bytes])[..MEDIA_ID_LEN - MEDIA_PREFIX_LEN].to_owned()
}

/// Names media after their feed (so a feed owns its files) and their type and bytes (so the
/// same bytes are one file and changed bytes are another).
fn media_id(key: &str, mime: &str, bytes: &[u8]) -> String {
    format!("{}{}", &key[..MEDIA_PREFIX_LEN], content_hash(mime, bytes))
}

/// Tells inline content apart cheaply, without decoding it: its type, length and both ends.
fn fingerprint(mime: &str, content: &str) -> String {
    let bytes = content.as_bytes();
    let head = &bytes[..bytes.len().min(FINGERPRINT_WINDOW)];
    let tail = &bytes[bytes.len().saturating_sub(FINGERPRINT_WINDOW)..];
    let length = (bytes.len() as u64).to_le_bytes();
    digest_hex(&[mime.as_bytes(), b"\0", &length, head, tail])[..16].to_owned()
}

fn is_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_text(mime: &str) -> bool {
    mime == "text" || mime.starts_with("text/")
}

/// The media type and inline content of a part whose bytes belong in a media file: any typed
/// non-text part with content, and an untyped part holding a base64 data URL.
fn binary(part: &Map<String, Value>) -> Option<(&str, &str)> {
    let content = part
        .get("m_content")
        .and_then(Value::as_str)
        .filter(|content| !content.is_empty())?;
    match part.get("m_type").and_then(Value::as_str) {
        Some(mime) if is_text(mime) => None,
        Some(mime) => Some((mime, content)),
        None => data_url_mime(content).map(|mime| (mime, content)),
    }
}

fn data_url_body(content: &str) -> Option<&str> {
    let (meta, body) = content.strip_prefix("data:")?.split_once(',')?;
    meta.ends_with(";base64").then_some(body)
}

fn data_url_mime(content: &str) -> Option<&str> {
    let (meta, _) = content.strip_prefix("data:")?.split_once(',')?;
    meta.strip_suffix(";base64").filter(|mime| !mime.is_empty())
}

fn decode_base64(body: &str) -> Option<Vec<u8>> {
    use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
    STANDARD
        .decode(body)
        .or_else(|_| STANDARD_NO_PAD.decode(body))
        .ok()
}

/// A media type that can be served back as a `Content-Type`.
fn valid_mime(mime: &str) -> bool {
    mime.len() <= 255
        && mime
            .split_once('/')
            .is_some_and(|(kind, sub)| !kind.is_empty() && !sub.is_empty())
        && mime.bytes().all(|b| (0x20..0x7f).contains(&b))
}

fn without(map: &Map<String, Value>, skip: &str) -> Map<String, Value> {
    map.iter()
        .filter(|(key, _)| key.as_str() != skip)
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

fn older_than(modified: Option<SystemTime>, age: Duration) -> bool {
    modified
        .and_then(|time| SystemTime::now().duration_since(time).ok())
        .is_some_and(|elapsed| elapsed > age)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD;

    const CHAT: &str = "chat-1";

    fn b64(bytes: &[u8]) -> String {
        STANDARD.encode(bytes)
    }

    fn image(id: &str, bytes: &[u8]) -> Value {
        json!({"id": id, "state": "ready", "m_type": "image/png", "m_content": b64(bytes)})
    }

    fn item(seq: u64, revision: u64, state: &str, parts: Vec<Value>) -> Value {
        json!({
            "seq": seq, "revision": revision, "kind": "response", "summary": format!("event {seq}"),
            "source_index": 0, "data": {"n": seq}, "state": state, "parts": parts, "repeats": 1,
        })
    }

    fn feed(id: &str, version: u64, chat: &str, state: &str, items: Vec<Value>) -> Value {
        let last = items.last().and_then(|item| item["seq"].as_u64());
        json!({
            "id": id, "name": id, "state": state, "revision": 1, "version": version, "chat": chat,
            "model": "off", "matched": items.len(), "emitted": items.len(), "dropped": 0,
            "last_seq": last, "items": items,
        })
    }

    fn ids(view: &Value) -> Vec<&str> {
        view.as_array()
            .unwrap()
            .iter()
            .map(|feed| feed["id"].as_str().unwrap())
            .collect()
    }

    struct Fixture {
        _temp: tempfile::TempDir,
        workspace: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = crate::test_paths::tempdir();
            let workspace = temp.path().join("python").join(CHAT);
            std::fs::create_dir_all(&workspace).unwrap();
            Self {
                _temp: temp,
                workspace,
            }
        }

        fn locate(&self) -> Locate<'static> {
            Locate::Fixed(Some(self.workspace.clone()))
        }

        fn feeds(&self) -> PathBuf {
            self.workspace.join(FEEDS_DIR)
        }

        fn media_files(&self) -> Vec<String> {
            let Ok(entries) = std::fs::read_dir(self.feeds().join(MEDIA_DIR)) else {
                return Vec::new();
            };
            let mut names: Vec<String> = entries
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .filter(|name| is_hex(name, MEDIA_ID_LEN))
                .collect();
            names.sort();
            names
        }

        fn record(&self, feed_id: &str) -> Value {
            let path = record_path(&self.feeds(), &record_key(feed_id));
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
        }
    }

    #[tokio::test]
    async fn media_bytes_leave_the_record_and_read_back_raw() {
        let fx = Fixture::new();
        let archive = Archive::default();
        let png = b"\x89PNG\r\n\x1a\n-still".to_vec();
        let note = json!({
            "id": "note", "state": "ready", "m_type": "text/plain",
            "m_content": "POST /api/pay -> 503",
        });
        let clip = json!({"id": "clip", "state": "ready", "m_type": "video/webm",
            "m_content": format!("data:video/webm;base64,{}", b64(b"webm-bytes"))});
        let untyped = json!({"id": "raw", "state": "ready",
            "m_content": format!("data:image/jpeg;base64,{}", b64(b"jpeg-bytes"))});
        let parts = vec![image("still", &png), note, clip, untyped];
        let snapshot = feed(
            "feed-a",
            3,
            "thread",
            "running",
            vec![item(1, 2, "complete", parts)],
        );
        archive
            .persist_at(&fx.locate(), CHAT, &snapshot)
            .await
            .unwrap();

        let stored =
            std::fs::read_to_string(record_path(&fx.feeds(), &record_key("feed-a"))).unwrap();
        assert!(
            !stored.contains(&b64(&png)),
            "media bytes stay out of the record"
        );
        assert!(!stored.contains("data:"), "no data URLs in the record");
        assert!(
            stored.contains("POST /api/pay -> 503"),
            "text stays in the record"
        );
        assert_eq!(fx.media_files().len(), 3);

        let view = archive
            .view_at(&fx.locate(), CHAT, json!([snapshot]))
            .await
            .unwrap();
        assert_eq!(view[0]["state"], "running");
        assert!(view[0].get("interrupted").is_none());
        let parts = &view[0]["items"][0]["parts"];
        assert_eq!(parts[1]["m_content"], "POST /api/pay -> 503");
        assert!(parts[1].get("media_id").is_none());
        let expected = [
            (0usize, "image/png", png.clone()),
            (2, "video/webm", b"webm-bytes".to_vec()),
            (3, "image/jpeg", b"jpeg-bytes".to_vec()),
        ];
        for (index, mime, bytes) in expected {
            assert!(
                parts[index].get("m_content").is_none(),
                "part {index} is referenced"
            );
            assert_eq!(parts[index]["m_type"], mime, "part {index} keeps its type");
            let id = parts[index]["media_id"].as_str().unwrap();
            let read = archive.media_at(&fx.locate(), CHAT, id).await.unwrap();
            assert_eq!(read, Some((mime.to_owned(), bytes)));
        }
    }

    #[tokio::test]
    async fn unchanged_parts_keep_their_file_and_replaced_bytes_are_collected() {
        let fx = Fixture::new();
        let archive = Archive::default();
        let first = b"frame-one".to_vec();
        let one = |version, extra: Vec<Value>| {
            let mut items = vec![item(1, 1, "complete", vec![image("still", &first)])];
            items.extend(extra);
            feed("feed-a", version, "thread", "running", items)
        };
        archive
            .persist_at(&fx.locate(), CHAT, &one(1, vec![]))
            .await
            .unwrap();
        let [file]: [String; 1] = fx.media_files().try_into().unwrap();
        let path = fx.feeds().join(MEDIA_DIR).join(&file);
        // Different bytes under the stored name: writing the part again would replace them.
        std::fs::write(&path, b"tampered").unwrap();
        archive
            .persist_at(
                &fx.locate(),
                CHAT,
                &one(2, vec![item(2, 1, "open", vec![])]),
            )
            .await
            .unwrap();
        assert_eq!(fx.record("feed-a")["version"], 2);
        let kept = std::fs::read(&path).unwrap();
        assert_eq!(kept, b"tampered", "an unchanged part is not rewritten");
        // Bytes that no longer match their id are not served, and the next snapshot restores them.
        assert_eq!(
            archive.media_at(&fx.locate(), CHAT, &file).await.unwrap(),
            None
        );
        archive
            .persist_at(&fx.locate(), CHAT, &one(3, vec![]))
            .await
            .unwrap();
        let read = archive.media_at(&fx.locate(), CHAT, &file).await.unwrap();
        assert_eq!(read, Some(("image/png".to_owned(), first.clone())));
        // A new capture of the same part replaces the file.
        let replaced = vec![item(1, 2, "complete", vec![image("still", b"frame-two")])];
        let second = feed("feed-a", 4, "thread", "running", replaced);
        archive
            .persist_at(&fx.locate(), CHAT, &second)
            .await
            .unwrap();
        let files = fx.media_files();
        assert_eq!(files.len(), 1);
        assert_ne!(files[0], file);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn older_snapshots_never_replace_newer_ones() {
        let fx = Fixture::new();
        let archive = Archive::default();
        let newer = feed(
            "feed-a",
            7,
            "thread",
            "paused",
            vec![item(1, 1, "complete", vec![])],
        );
        let older = feed("feed-a", 6, "thread", "running", vec![]);
        let location = fx.locate();
        let (a, b) = tokio::join!(
            archive.persist_at(&location, CHAT, &older),
            archive.persist_at(&location, CHAT, &newer),
        );
        a.unwrap();
        b.unwrap();
        archive
            .persist_at(&fx.locate(), CHAT, &older)
            .await
            .unwrap();
        let record = fx.record("feed-a");
        assert_eq!(record["version"], 7);
        assert_eq!(record["feed"]["state"], "paused");
    }

    #[tokio::test]
    async fn after_a_restart_unfinished_feeds_are_interrupted_and_keep_their_media() {
        let fx = Fixture::new();
        let png = b"still-before-restart".to_vec();
        let before = Archive::default();
        let collecting = json!({"id": "replay", "state": "collecting", "m_type": "video/webm"});
        let running = feed(
            "feed-a",
            4,
            "thread",
            "running",
            vec![
                item(1, 1, "complete", vec![image("still", &png)]),
                item(2, 3, "open", vec![image("still", b"second"), collecting]),
            ],
        );
        before
            .persist_at(&fx.locate(), CHAT, &running)
            .await
            .unwrap();
        let mut stopped = feed(
            "feed-b",
            9,
            "each",
            "ended",
            vec![item(1, 1, "complete", vec![])],
        );
        stopped["end_reason"] = json!("stopped");
        before
            .persist_at(&fx.locate(), CHAT, &stopped)
            .await
            .unwrap();

        let after = Archive::default();
        let view = after.view_at(&fx.locate(), CHAT, json!([])).await.unwrap();
        assert_eq!(ids(&view), vec!["feed-a", "feed-b"]);
        let a = &view[0];
        assert_eq!(a["state"], "ended");
        assert_eq!(a["interrupted"], true);
        assert_eq!(a["end_reason"], INTERRUPTED_BY_RESTART);
        assert_eq!(a["items"][0]["state"], "complete");
        assert_eq!(a["items"][1]["state"], "partial");
        let replay = &a["items"][1]["parts"][1];
        assert_eq!(replay["state"], "unavailable");
        assert_eq!(replay["interrupted"], true);
        assert_eq!(replay["reason"], INTERRUPTED_PART);
        let still = a["items"][0]["parts"][0]["media_id"].as_str().unwrap();
        let read = after.media_at(&fx.locate(), CHAT, still).await.unwrap();
        assert_eq!(read, Some(("image/png".to_owned(), png)));
        let b = &view[1];
        assert_eq!(b["state"], "ended");
        assert_eq!(b["end_reason"], "stopped");
        assert!(b.get("interrupted").is_none());
        // The runtime that stored it, once its registry forgot the feed: no restart is claimed.
        let same = before.view_at(&fx.locate(), CHAT, json!([])).await.unwrap();
        assert_eq!(same[0]["end_reason"], INTERRUPTED);
        // While live, the registry's view of a feed wins over its record.
        let live = after
            .view_at(&fx.locate(), CHAT, json!([running]))
            .await
            .unwrap();
        assert_eq!(
            ids(&live),
            vec!["feed-a", "feed-b"],
            "a feed keeps its place"
        );
        assert_eq!(live[0]["state"], "running");
        assert!(live[0].get("interrupted").is_none());
        assert_eq!(live[0]["items"][1]["parts"][1]["state"], "collecting");
    }

    #[tokio::test]
    async fn chat_off_hides_live_and_stored_feeds() {
        let fx = Fixture::new();
        let archive = Archive::default();
        let items = || vec![item(1, 1, "complete", vec![image("still", b"x1")])];
        let visible = feed("feed-a", 1, "thread", "running", items());
        archive
            .persist_at(&fx.locate(), CHAT, &visible)
            .await
            .unwrap();
        assert_eq!(fx.media_files().len(), 1);
        let off = feed("feed-a", 2, "off", "running", items());
        archive.persist_at(&fx.locate(), CHAT, &off).await.unwrap();
        assert!(fx.media_files().is_empty());
        assert_eq!(fx.record("feed-a")["feed"]["items"], json!([]));
        // A late, older visible snapshot does not bring it back.
        archive
            .persist_at(&fx.locate(), CHAT, &visible)
            .await
            .unwrap();
        assert_eq!(fx.record("feed-a")["version"], 2);

        let other = feed("feed-c", 1, "latest", "running", vec![]);
        let view = archive
            .view_at(&fx.locate(), CHAT, json!([off, other]))
            .await
            .unwrap();
        assert_eq!(ids(&view), vec!["feed-c"]);
        let restarted = Archive::default()
            .view_at(&fx.locate(), CHAT, json!([]))
            .await
            .unwrap();
        assert_eq!(restarted, json!([]));
        // A feed that was never visible leaves nothing behind.
        let never = feed("feed-d", 1, "off", "running", items());
        archive
            .persist_at(&fx.locate(), CHAT, &never)
            .await
            .unwrap();
        assert!(!record_path(&fx.feeds(), &record_key("feed-d")).exists());
    }

    #[tokio::test]
    async fn views_write_nothing_and_inline_parts_not_stored_yet() {
        let fx = Fixture::new();
        let archive = Archive::with_limits(Limits {
            inline_chars: 12,
            ..Limits::default()
        });
        let data_url = format!("data:image/png;base64,{}", b64(b"new"));
        let newest =
            json!({"id": "still", "state": "ready", "m_type": "image/png", "m_content": data_url});
        let racing = feed(
            "feed-a",
            1,
            "thread",
            "running",
            vec![
                item(1, 1, "complete", vec![image("still", b"old-frame-bytes")]),
                item(2, 1, "complete", vec![newest]),
            ],
        );
        let view = archive
            .view_at(&fx.locate(), CHAT, json!([racing]))
            .await
            .unwrap();
        assert!(!fx.feeds().exists(), "a view creates no storage");
        let newest = &view[0]["items"][1]["parts"][0];
        assert_eq!(
            newest["m_content"],
            b64(b"new"),
            "inline, without the data URL prefix"
        );
        let oldest = &view[0]["items"][0]["parts"][0];
        assert!(oldest.get("m_content").is_none(), "over the inline budget");
        assert!(oldest.get("media_id").is_none());
        assert_eq!(oldest["reason"], SAVING);
    }

    #[tokio::test]
    async fn late_deliveries_never_recreate_a_deleted_workspace() {
        let fx = Fixture::new();
        let archive = Archive::default();
        let snapshot = |version| {
            let items = vec![item(1, 1, "complete", vec![image("still", b"bytes")])];
            feed("feed-a", version, "thread", "running", items)
        };
        archive
            .persist_at(&fx.locate(), CHAT, &snapshot(1))
            .await
            .unwrap();
        std::fs::remove_dir_all(&fx.workspace).unwrap();
        // This runtime still remembers the workspace; it must not create it again.
        archive
            .persist_at(&fx.locate(), CHAT, &snapshot(2))
            .await
            .unwrap();
        assert!(!fx.workspace.exists());
        // A runtime that never saw it finds no workspace and writes nothing.
        Archive::default()
            .persist_at(&fx.locate(), CHAT, &snapshot(3))
            .await
            .unwrap();
        assert!(!fx.workspace.exists());
        assert_eq!(
            archive
                .view_at(&fx.locate(), CHAT, json!([]))
                .await
                .unwrap(),
            json!([])
        );
    }

    #[tokio::test]
    async fn an_ended_chat_takes_no_more_writes() {
        let fx = Fixture::new();
        let archive = Archive::default();
        let still = vec![item(1, 1, "complete", vec![image("still", b"bytes")])];
        archive
            .persist_at(
                &fx.locate(),
                CHAT,
                &feed("feed-a", 1, "thread", "running", still),
            )
            .await
            .unwrap();
        archive.end_chat(CHAT);
        archive
            .persist_at(
                &fx.locate(),
                CHAT,
                &feed("feed-a", 2, "thread", "ended", vec![]),
            )
            .await
            .unwrap();
        assert_eq!(fx.record("feed-a")["version"], 1);
        assert_eq!(fx.media_files().len(), 1);
        let live = feed("feed-b", 1, "thread", "running", vec![]);
        let view = archive
            .view_at(&fx.locate(), CHAT, json!([live]))
            .await
            .unwrap();
        assert_eq!(ids(&view), vec!["feed-b"]);
        let [media]: [String; 1] = fx.media_files().try_into().unwrap();
        assert_eq!(
            archive.media_at(&fx.locate(), CHAT, &media).await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn latest_keeps_only_the_newest_sample() {
        let fx = Fixture::new();
        let archive = Archive::default();
        let frames = |last: u64| {
            let items = (1..=last)
                .map(|seq| {
                    let bytes = format!("frame-{seq}").into_bytes();
                    item(seq, 1, "complete", vec![image("frame", &bytes)])
                })
                .collect();
            feed("feed-l", last, "latest", "running", items)
        };
        archive
            .persist_at(&fx.locate(), CHAT, &frames(3))
            .await
            .unwrap();
        assert_eq!(fx.media_files().len(), 1);
        let items = fx.record("feed-l")["feed"]["items"].clone();
        assert_eq!(items.as_array().unwrap().len(), 1);
        assert_eq!(items[0]["seq"], 3);
        archive
            .persist_at(&fx.locate(), CHAT, &frames(4))
            .await
            .unwrap();
        assert_eq!(fx.media_files().len(), 1);
        let view = Archive::default()
            .view_at(&fx.locate(), CHAT, json!([]))
            .await
            .unwrap();
        let media = view[0]["items"][0]["parts"][0]["media_id"]
            .as_str()
            .unwrap();
        let read = archive.media_at(&fx.locate(), CHAT, media).await.unwrap();
        assert_eq!(read, Some(("image/png".to_owned(), b"frame-4".to_vec())));
    }

    #[tokio::test]
    async fn the_media_budget_expires_the_oldest_media_of_ended_feeds_first() {
        let fx = Fixture::new();
        let archive = Archive::with_limits(Limits {
            media_budget: 25,
            ..Limits::default()
        });
        let frame = |tag: &str| format!("{tag:-<10}").into_bytes();
        let run = |version: u64| {
            let items = (1..=version)
                .map(|seq| {
                    item(
                        seq,
                        1,
                        "complete",
                        vec![image("p", &frame(&format!("run{seq}")))],
                    )
                })
                .collect();
            feed("feed-run", version, "thread", "running", items)
        };
        let old_frame = vec![item(1, 1, "complete", vec![image("p", &frame("old"))])];
        let ended = feed("feed-old", 1, "thread", "ended", old_frame);
        archive
            .persist_at(&fx.locate(), CHAT, &ended)
            .await
            .unwrap();
        archive
            .persist_at(&fx.locate(), CHAT, &run(1))
            .await
            .unwrap();
        assert_eq!(fx.media_files().len(), 2);
        // 30 bytes over a 25-byte budget: the ended feed's frame goes first.
        archive
            .persist_at(&fx.locate(), CHAT, &run(2))
            .await
            .unwrap();
        let old = fx.record("feed-old");
        let part = &old["feed"]["items"][0]["parts"][0];
        assert_eq!(part["state"], "expired");
        assert_eq!(part["reason"], OVER_BUDGET);
        assert!(part.get("media_id").is_none());
        assert_eq!(fx.media_files().len(), 2);
        // Then the running feed's oldest frame; its newest one always stays.
        archive
            .persist_at(&fx.locate(), CHAT, &run(3))
            .await
            .unwrap();
        let record = fx.record("feed-run");
        let parts = |index: usize| record["feed"]["items"][index]["parts"][0].clone();
        assert_eq!(parts(0)["state"], "expired");
        assert!(parts(1)["media_id"].is_string());
        assert!(parts(2)["media_id"].is_string());
        assert_eq!(fx.media_files().len(), 2);
        // An expired part is not stored again by later snapshots of the same item.
        let mut next = run(3);
        next["version"] = json!(4);
        archive.persist_at(&fx.locate(), CHAT, &next).await.unwrap();
        assert_eq!(fx.record("feed-run")["version"], 4);
        assert_eq!(fx.media_files().len(), 2);
        assert_eq!(
            fx.record("feed-run")["feed"]["items"][0]["parts"][0]["state"],
            "expired"
        );
    }

    #[tokio::test]
    async fn parts_the_registry_let_go_of_keep_their_archived_media() {
        let fx = Fixture::new();
        let archive = Archive::default();
        let png = b"kept-by-the-archive".to_vec();
        let items = vec![item(1, 1, "complete", vec![image("still", &png)])];
        let first = feed("feed-a", 1, "thread", "running", items);
        archive
            .persist_at(&fx.locate(), CHAT, &first)
            .await
            .unwrap();
        let expired = json!({
            "id": "still", "state": "expired", "m_type": "image/png",
            "reason": "media retention limit",
        });
        let later_items = vec![item(1, 2, "complete", vec![expired])];
        let later = feed("feed-a", 2, "thread", "running", later_items);
        archive
            .persist_at(&fx.locate(), CHAT, &later)
            .await
            .unwrap();
        let stored = fx.record("feed-a")["feed"]["items"][0]["parts"][0].clone();
        assert_eq!(stored["state"], "ready");
        let media = stored["media_id"].as_str().unwrap().to_owned();
        assert_eq!(fx.media_files(), vec![media.clone()]);
        let view = archive
            .view_at(&fx.locate(), CHAT, json!([later]))
            .await
            .unwrap();
        let part = &view[0]["items"][0]["parts"][0];
        assert_eq!(part["media_id"], media.as_str());
        assert_eq!(part["state"], "ready");
        let read = archive.media_at(&fx.locate(), CHAT, &media).await.unwrap();
        assert_eq!(read, Some(("image/png".to_owned(), png)));
    }

    #[tokio::test]
    async fn a_repeat_that_changed_the_item_still_references_the_stored_bytes() {
        let fx = Fixture::new();
        let archive = Archive::default();
        let png = b"same-bytes".to_vec();
        let items = vec![item(1, 1, "complete", vec![image("still", &png)])];
        let stored = feed("feed-a", 1, "thread", "running", items);
        archive
            .persist_at(&fx.locate(), CHAT, &stored)
            .await
            .unwrap();
        let mut repeated = item(1, 2, "complete", vec![image("still", &png)]);
        repeated["repeats"] = json!(2);
        let live = feed("feed-a", 2, "thread", "running", vec![repeated]);
        let view = archive
            .view_at(&fx.locate(), CHAT, json!([live]))
            .await
            .unwrap();
        let part = &view[0]["items"][0]["parts"][0];
        assert!(part.get("m_content").is_none());
        assert_eq!(part["media_id"], fx.media_files()[0].as_str());
    }

    #[tokio::test]
    async fn media_ids_are_checked_before_any_path_is_built() {
        let fx = Fixture::new();
        let archive = Archive::default();
        let upper = "A".repeat(MEDIA_ID_LEN);
        let short = "0".repeat(MEDIA_ID_LEN - 1);
        let traversal = format!("../{}", "0".repeat(MEDIA_ID_LEN - 3));
        for bad in ["", upper.as_str(), short.as_str(), traversal.as_str()] {
            assert!(
                archive.media_at(&fx.locate(), CHAT, bad).await.is_err(),
                "{bad:?}"
            );
        }
        let unknown = "0".repeat(MEDIA_ID_LEN);
        assert_eq!(
            archive
                .media_at(&fx.locate(), CHAT, &unknown)
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn storage_failures_are_reported_without_hiding_live_feeds() {
        let fx = Fixture::new();
        std::fs::write(fx.feeds(), b"not a directory").unwrap();
        let archive = Archive::default();
        let items = vec![item(1, 1, "complete", vec![image("still", b"abc")])];
        let live = feed("feed-a", 1, "thread", "running", items);
        assert!(archive.persist_at(&fx.locate(), CHAT, &live).await.is_err());
        assert!(archive
            .warning(CHAT)
            .unwrap()
            .contains("could not be saved"));
        let view = archive
            .view_at(&fx.locate(), CHAT, json!([live]))
            .await
            .unwrap();
        assert_eq!(view[0]["items"][0]["parts"][0]["m_content"], b64(b"abc"));
        let warning = view[0]["archive_warning"].as_str().unwrap();
        assert!(
            warning.starts_with("Feed history is unavailable"),
            "{warning}"
        );
    }

    #[tokio::test]
    async fn the_oldest_ended_records_go_first_when_a_chat_has_too_many() {
        let fx = Fixture::new();
        let archive = Archive::with_limits(Limits {
            records: 2,
            ..Limits::default()
        });
        let one = |id: &str, state: &str| {
            let items = vec![item(1, 1, "complete", vec![image("still", id.as_bytes())])];
            feed(id, 1, "thread", state, items)
        };
        archive
            .persist_at(&fx.locate(), CHAT, &one("feed-2", "running"))
            .await
            .unwrap();
        archive
            .persist_at(&fx.locate(), CHAT, &one("feed-1", "ended"))
            .await
            .unwrap();
        archive
            .persist_at(&fx.locate(), CHAT, &one("feed-3", "running"))
            .await
            .unwrap();
        assert!(!record_path(&fx.feeds(), &record_key("feed-1")).exists());
        for kept in ["feed-2", "feed-3"] {
            assert!(
                record_path(&fx.feeds(), &record_key(kept)).exists(),
                "{kept}"
            );
        }
        assert_eq!(fx.media_files().len(), 2);
        let view = Archive::default()
            .view_at(&fx.locate(), CHAT, json!([]))
            .await
            .unwrap();
        assert_eq!(ids(&view), vec!["feed-2", "feed-3"]);
    }

    #[tokio::test]
    async fn leftovers_of_interrupted_writes_are_swept_once_old() {
        let fx = Fixture::new();
        let snapshot = |version| {
            let items = vec![item(1, 1, "complete", vec![image("still", b"kept")])];
            feed("feed-a", version, "thread", "running", items)
        };
        Archive::default()
            .persist_at(&fx.locate(), CHAT, &snapshot(1))
            .await
            .unwrap();
        let media = fx.feeds().join(MEDIA_DIR);
        let prefix = record_key("feed-gone")[..MEDIA_PREFIX_LEN].to_owned();
        let orphan = media.join(format!("{prefix}{}", "0".repeat(32)));
        let young = media.join(format!("{prefix}{}", "1".repeat(32)));
        let staging = fx
            .feeds()
            .join(format!("{}.tmp.1", record_key("feed-gone")));
        for path in [&orphan, &young, &staging] {
            std::fs::write(path, b"x").unwrap();
        }
        let old = filetime::FileTime::from_unix_time(1_000_000_000, 0);
        filetime::set_file_mtime(&orphan, old).unwrap();
        filetime::set_file_mtime(&staging, old).unwrap();
        Archive::default()
            .persist_at(&fx.locate(), CHAT, &snapshot(2))
            .await
            .unwrap();
        assert!(!orphan.exists());
        assert!(!staging.exists());
        assert!(
            young.exists(),
            "a recent file may belong to a write in flight"
        );
        assert_eq!(fx.media_files().len(), 2);
    }

    #[tokio::test]
    async fn live_media_survives_metadata_only_updates_and_is_hidden_on_request() {
        let (_dir, app, _ccx) = crate::tools::tool_python::tests::fixture().await;
        let chat = "python-test";
        let workspace = PythonWorkspace::for_chat(&app, chat).await.unwrap();
        workspace.ensure_dirs().await.unwrap();
        let feeds = &app.runtime.feeds;
        let call = |op: &'static str, args| feeds.execute(&app, chat, "", op, args);
        let channel = call("channel", json!({"name":"progress"})).await.unwrap();
        let handle = call(
            "subscribe",
            json!({"sources":[channel["descriptor"]],"model":"off"}),
        )
        .await
        .unwrap();
        let id = handle["id"].as_str().unwrap();
        let archive = &app.runtime.feed_archive;
        let bytes = b"new-frame";
        let mut still = image("frame", bytes);
        still["state"] = json!("partial");
        call(
            "emit",
            json!({"channel":"progress","parts":[still],"summary":"initial"}),
        )
        .await
        .unwrap();
        archive.persist(&app, chat, id).await.unwrap();
        let initial = archive.view(&app, chat).await.unwrap();
        let media = initial[0]["items"][0]["parts"][0]["media_id"]
            .as_str()
            .unwrap();
        assert_eq!(
            archive.media(&app, chat, media).await.unwrap(),
            Some(("image/png".into(), bytes.to_vec()))
        );
        call("emit", json!({"channel":"progress","summary":"second"}))
            .await
            .unwrap();
        archive.persist(&app, chat, id).await.unwrap();
        let updated = archive.view(&app, chat).await.unwrap();
        assert_eq!(updated[0]["items"][1]["summary"], "second");
        let first = &updated[0]["items"][0]["parts"][0];
        assert_eq!(first["media_id"], media);
        assert_eq!(first["state"], "partial");
        assert!(first.get("m_content").is_none());
        call("update", json!({"id":id,"chat":"off"})).await.unwrap();
        archive.persist(&app, chat, id).await.unwrap();
        assert_eq!(archive.view(&app, chat).await.unwrap(), json!([]));
        assert_eq!(archive.media(&app, chat, media).await.unwrap(), None);
        feeds.end_chat(chat);
        assert_eq!(
            Archive::default().view(&app, chat).await.unwrap(),
            json!([])
        );
    }

    #[tokio::test]
    async fn a_real_chat_keeps_history_in_its_workspace_and_never_recreates_it() {
        let (_dir, app, _ccx) = crate::tools::tool_python::tests::fixture().await;
        let chat = "python-test";
        let workspace = PythonWorkspace::for_chat(&app, chat).await.unwrap();
        workspace.ensure_dirs().await.unwrap();
        let archive = Archive::default();
        let png = b"real-chat-still".to_vec();
        let snapshot = |version| {
            let items = vec![item(1, 1, "complete", vec![image("still", &png)])];
            feed("feed-r", version, "thread", "running", items)
        };
        archive
            .persist_at(&Locate::App(&app), chat, &snapshot(1))
            .await
            .unwrap();
        let root = workspace.dir().join(FEEDS_DIR);
        assert!(record_path(&root, &record_key("feed-r")).is_file());

        let restarted = Archive::default();
        let view = restarted.view(&app, chat).await.unwrap();
        assert_eq!(view[0]["interrupted"], true);
        let media = view[0]["items"][0]["parts"][0]["media_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let read = restarted.media(&app, chat, &media).await.unwrap();
        assert_eq!(read, Some(("image/png".to_owned(), png.clone())));

        std::fs::remove_dir_all(workspace.dir()).unwrap();
        archive
            .persist_at(&Locate::App(&app), chat, &snapshot(2))
            .await
            .unwrap();
        Archive::default()
            .persist_at(&Locate::App(&app), chat, &snapshot(3))
            .await
            .unwrap();
        assert!(!workspace.dir().exists());

        let unknown = Archive::default()
            .view(&app, "never-seen-chat")
            .await
            .unwrap();
        assert_eq!(unknown, json!([]));
    }
}
