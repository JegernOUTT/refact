use std::collections::HashMap;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, UNIX_EPOCH};

use base64::Engine;
use headless_chrome::browser::transport::CommandDeadlineGuard;
use headless_chrome::protocol::cdp::types::Event;
use headless_chrome::protocol::cdp::Browser::DownloadProgressEventStateOption as Progress;
use headless_chrome::protocol::cdp::{Network, IO};
use headless_chrome::Tab;
use refact_privacy::builtin::user_files_changed;
use serde::{Deserialize, Serialize};

use super::activity::batch_chat;
use super::chooser::Choosers;
use super::events::{now_ms, Actor, Download, DownloadState, ShellEvent, ShellEvents};
use super::journal::ActivityJournal;
use super::uploads::{lock, private_dir, sanitize_name, Uploads};
use crate::files::DownloadCanceller;
use crate::{DownloadMonitor, RuntimeOwnership};

/// Whatever a stopped runtime left in its download directory goes this long after it stopped.
const RETAIN_AFTER_STOP_MS: u64 = 60 * 60 * 1000;
const JANITOR_TICK: Duration = Duration::from_secs(1);
const PROFILE_SWEEP_EVERY: Duration = Duration::from_secs(60);
const RETENTION_TICK: Duration = Duration::from_secs(60);
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);
const CHOOSER_ORPHAN_MS: u64 = 10_000;
const MAX_FRAMES: usize = 4096;
const MAX_OPENERS: usize = 4;
const FETCH_READ_BYTES: u32 = 1024 * 1024;
const FETCH_READ_DEADLINE: Duration = Duration::from_secs(10);
const STOPPED_MARKER: &str = ".stopped";
/// Finished downloads a runtime keeps; older ones go with their engine copies.
const MAX_FINISHED: usize = 200;
const URL_CHARS: usize = 8192;
const NAME_CHARS: usize = 255;
const MIME_CHARS: usize = 255;
const ERROR_CHARS: usize = 1024;

fn cap(text: &mut String, chars: usize) {
    if let Some((end, _)) = text.char_indices().nth(chars) {
        text.truncate(end);
    }
}

/// Page-provided strings are bounded before a download is stored, listed or persisted.
fn bounded(mut download: Download) -> Download {
    cap(&mut download.url, URL_CHARS);
    cap(&mut download.origin, URL_CHARS);
    cap(&mut download.filename, NAME_CHARS);
    if let Some(mime) = &mut download.mime {
        cap(mime, MIME_CHARS);
    }
    if let Some(error) = &mut download.error {
        cap(error, ERROR_CHARS);
    }
    download
}

/// The file state of a project runtime; `None` for runtimes without the browser shell.
pub fn files(ownership: &RuntimeOwnership) -> Option<&RuntimeFiles> {
    ownership.shell_events()?;
    Some(ownership.shell_files())
}

pub(crate) fn random_id() -> String {
    let first = uuid::Uuid::new_v4().simple().to_string();
    let second = uuid::Uuid::new_v4().simple().to_string();
    format!("{first}{}", &second[..8])
}

pub fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

/// Where the engine keeps the copies of downloads the user made, per runtime.
pub fn downloads_root(profile_dir: &Path) -> PathBuf {
    profile_dir.join("refact-shell").join("downloads")
}

/// Where Chrome writes a project runtime's downloads until they finish; agents never read it.
pub fn incoming_root(profile_dir: &Path, runtime_id: &str) -> PathBuf {
    profile_dir
        .join("refact-shell")
        .join("incoming")
        .join(runtime_id)
}

/// Where a project runtime stages uploads, outside the project and the agent's upload roots.
pub fn staging_root(profile_dir: &Path, runtime_id: &str) -> PathBuf {
    profile_dir
        .join("artifacts")
        .join(runtime_id)
        .join("uploads")
}

/// The engine copy of a user's download is deleted this long after the download finished,
/// unless the GUI read all of it earlier.
pub const COPY_RETENTION_MS: u64 = 60 * 60 * 1000;

fn copy_due(download: &Download) -> u64 {
    download
        .finished_ms
        .unwrap_or(download.started_ms)
        .saturating_add(COPY_RETENTION_MS)
}

/// Points Chrome's downloads of a project runtime at its private incoming directory.
pub fn use_incoming(ownership: &RuntimeOwnership, monitor: &DownloadMonitor) {
    if !ownership.profile_dir().as_os_str().is_empty() {
        monitor.use_incoming(incoming_root(
            ownership.profile_dir(),
            ownership.runtime_id(),
        ));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadError {
    NotFound,
    Incomplete,
    Completed,
}

pub enum CancelPlan {
    Done,
    Chrome(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Content {
    pub path: PathBuf,
    pub filename: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Meta {
    download: Download,
    content: PathBuf,
}

struct Record {
    download: Download,
    guid: Option<String>,
    source: Option<PathBuf>,
    content: Option<PathBuf>,
    meta: Option<PathBuf>,
    retained_from: Option<String>,
    cancel: Option<Arc<AtomicBool>>,
    published_at: Instant,
    seq: u64,
    expired: bool,
}

impl Record {
    fn new(download: Download) -> Self {
        Self {
            download,
            guid: None,
            source: None,
            content: None,
            meta: None,
            retained_from: None,
            cancel: None,
            published_at: Instant::now(),
            seq: 0,
            expired: false,
        }
    }
}

/// Takes a user's copy and its metadata out of the record; the caller deletes them.
fn release_copy(record: &mut Record) -> Vec<PathBuf> {
    record.download.available = false;
    record.expired = true;
    record
        .content
        .take()
        .into_iter()
        .chain(record.meta.take())
        .collect()
}

#[derive(Default)]
struct Downloads {
    records: HashMap<String, Record>,
    by_guid: HashMap<String, String>,
    moves: Vec<String>,
    next_seq: u64,
}

impl Downloads {
    /// Takes out the oldest finished downloads beyond `MAX_FINISHED`.
    fn evict_finished(&mut self) -> Vec<Record> {
        let mut finished: Vec<(u64, String)> = self
            .records
            .iter()
            .filter(|(_, record)| record.download.state != DownloadState::InProgress)
            .map(|(id, record)| (record.seq, id.clone()))
            .collect();
        if finished.len() <= MAX_FINISHED {
            return Vec::new();
        }
        finished.sort();
        finished.truncate(finished.len() - MAX_FINISHED);
        finished
            .into_iter()
            .filter_map(|(_, id)| {
                let record = self.records.remove(&id)?;
                if let Some(guid) = &record.guid {
                    self.by_guid.remove(guid);
                }
                self.moves.retain(|moving| moving != &id);
                Some(record)
            })
            .collect()
    }
}

struct Identity {
    runtime_id: String,
    profile_dir: PathBuf,
}

/// Pending choosers, upload sessions and downloads of one project runtime, readable without
/// the runtime lock. A janitor thread keeps retention and ends with the runtime.
#[derive(Default)]
pub struct RuntimeFiles {
    identity: OnceLock<Identity>,
    pub(super) choosers: Choosers,
    uploads: Uploads,
    downloads: Mutex<Downloads>,
    frames: Mutex<HashMap<String, String>>,
    tabs: Mutex<HashMap<String, Weak<Tab>>>,
    stopping: Arc<AtomicBool>,
    finalized: AtomicBool,
    janitor: Mutex<Option<JoinHandle<()>>>,
    workers: Mutex<Vec<JoinHandle<()>>>,
    canceller: OnceLock<DownloadCanceller>,
    removed: Mutex<Vec<String>>,
}

impl RuntimeFiles {
    pub fn uploads(&self) -> &Uploads {
        &self.uploads
    }

    pub fn choosers(&self) -> &Choosers {
        &self.choosers
    }

    pub fn staging_root(&self) -> Option<PathBuf> {
        let identity = self.identity.get()?;
        Some(staging_root(&identity.profile_dir, &identity.runtime_id))
    }

    fn own_incoming(&self) -> Option<PathBuf> {
        let identity = self.identity.get()?;
        Some(incoming_root(&identity.profile_dir, &identity.runtime_id))
    }

    /// Deletes the copies of user downloads that finished `COPY_RETENTION_MS` ago.
    fn expire_copies(&self, events: Option<&ShellEvents>, now_ms: u64) {
        let (paths, expired) = {
            let mut store = lock(&self.downloads);
            let mut paths = Vec::new();
            let mut expired = Vec::new();
            for record in store.records.values_mut() {
                if record.download.actor == Actor::User
                    && record.download.available
                    && now_ms >= copy_due(&record.download)
                {
                    paths.extend(release_copy(record));
                    expired.push(record.download.clone());
                }
            }
            (paths, expired)
        };
        self.delete_copies(paths);
        if let Some(events) = events {
            for download in expired {
                events.publish(ShellEvent::DownloadUpdated {
                    download,
                });
            }
        }
    }

    fn delete_copies(&self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        for path in paths.iter().filter(|path| self.owns_copy(path)) {
            let _ = std::fs::remove_file(path);
        }
        user_files_changed();
    }

    fn own_dir(&self) -> Option<PathBuf> {
        let identity = self.identity.get()?;
        Some(downloads_root(&identity.profile_dir).join(&identity.runtime_id))
    }

    pub fn tab(&self, tab_id: &str) -> Option<Arc<Tab>> {
        lock(&self.tabs).get(tab_id).and_then(Weak::upgrade)
    }

    pub(super) fn register_tab(&self, tab: &Arc<Tab>) {
        lock(&self.tabs).insert(tab.get_target_id().to_owned(), Arc::downgrade(tab));
    }

    pub(super) fn note_frame(&self, frame_id: &str, tab_id: &str) {
        let mut frames = lock(&self.frames);
        if frames.len() < MAX_FRAMES || frames.contains_key(frame_id) {
            frames.insert(frame_id.to_owned(), tab_id.to_owned());
        }
    }

    pub(super) fn forget_frame(&self, frame_id: &str) {
        lock(&self.frames).remove(frame_id);
    }

    fn tab_for_frame(&self, frame_id: &str, events: &ShellEvents) -> Option<String> {
        lock(&self.frames)
            .get(frame_id)
            .cloned()
            .or_else(|| events.tab(frame_id).map(|_| frame_id.to_owned()))
    }

    /// Starts the janitor and re-publishes the downloads earlier runtimes of this profile
    /// retained. Idempotent.
    pub(super) fn start(&self, ownership: &Arc<RuntimeOwnership>) {
        let Some(events) = ownership.shell_events() else {
            return;
        };
        if !ownership.is_current_generation()
            || ownership.profile_dir().as_os_str().is_empty()
            || self
                .identity
                .set(Identity {
                    runtime_id: ownership.runtime_id().to_owned(),
                    profile_dir: ownership.profile_dir().to_path_buf(),
                })
                .is_err()
        {
            return;
        }
        let profile = ownership.profile_dir();
        sweep_profile(profile, ownership.runtime_id(), now_ms());
        for (runtime_id, meta) in retained(profile, Some(ownership.runtime_id()), now_ms()) {
            let mut record = Record::new(meta.download);
            record.meta = Some(
                downloads_root(profile)
                    .join(&runtime_id)
                    .join(format!("{}.json", record.download.download_id)),
            );
            record.content = Some(meta.content);
            record.retained_from = Some(runtime_id);
            self.insert(record);
        }
        lock(&self.removed).clear();
        for download in self.list() {
            events.publish(ShellEvent::DownloadUpdated {
                download,
            });
        }
        let owner = Arc::downgrade(ownership);
        match std::thread::Builder::new()
            .name("browser-shell-files".into())
            .spawn(move || run_janitor(owner))
        {
            Ok(handle) => *lock(&self.janitor) = Some(handle),
            Err(error) => tracing::warn!("Could not start the browser file janitor: {error}"),
        }
    }

    pub fn list(&self) -> Vec<Download> {
        let mut downloads: Vec<Download> = lock(&self.downloads)
            .records
            .values()
            .map(|record| record.download.clone())
            .collect();
        sort(&mut downloads);
        downloads
    }

    pub fn content(&self, download_id: &str) -> Result<Content, DownloadError> {
        let store = lock(&self.downloads);
        let record = store
            .records
            .get(download_id)
            .ok_or(DownloadError::NotFound)?;
        if record.download.state != DownloadState::Completed {
            return Err(DownloadError::Incomplete);
        }
        if !record.download.available && record.download.error.is_none() && !record.expired {
            return Err(DownloadError::Incomplete);
        }
        let path = record
            .content
            .clone()
            .filter(|_| record.download.available)
            .ok_or(DownloadError::NotFound)?;
        Ok(Content {
            path,
            filename: record.download.filename.clone(),
        })
    }

    /// Cancels a Chrome download without the runtime lock.
    pub fn cancel_in_browser(&self, guid: &str) -> Result<(), String> {
        self.canceller
            .get()
            .ok_or_else(|| "the browser has not reported this download".to_string())?
            .cancel(guid)
    }

    /// What `downloads/cancel` must do; an engine fetch is stopped here directly.
    pub fn plan_cancel(&self, download_id: &str) -> Result<CancelPlan, DownloadError> {
        let store = lock(&self.downloads);
        let record = store
            .records
            .get(download_id)
            .ok_or(DownloadError::NotFound)?;
        match record.download.state {
            DownloadState::Completed => Err(DownloadError::Completed),
            DownloadState::Canceled | DownloadState::Interrupted => Ok(CancelPlan::Done),
            DownloadState::InProgress => match (&record.cancel, &record.guid) {
                (Some(flag), _) => {
                    flag.store(true, Ordering::Release);
                    Ok(CancelPlan::Done)
                }
                (None, Some(guid)) => Ok(CancelPlan::Chrome(guid.clone())),
                (None, None) => Ok(CancelPlan::Done),
            },
        }
    }

    pub fn mark_canceled(&self, events: Option<&ShellEvents>, download_id: &str) {
        let download = {
            let mut store = lock(&self.downloads);
            let Some(record) = store.records.get_mut(download_id) else {
                return;
            };
            if record.download.state != DownloadState::InProgress {
                return;
            }
            record.download.state = DownloadState::Canceled;
            record.download.finished_ms = Some(now_ms());
            record.download.clone()
        };
        self.settle();
        if let Some(events) = events {
            events.publish(ShellEvent::DownloadUpdated {
                download,
            });
        }
        self.publish_removed(events);
    }

    /// Forgets a download that is not running; the engine's copy of a user download goes too.
    pub fn remove(
        &self,
        events: Option<&ShellEvents>,
        download_id: &str,
    ) -> Result<(), DownloadError> {
        let record = {
            let mut store = lock(&self.downloads);
            let record = store
                .records
                .get(download_id)
                .ok_or(DownloadError::NotFound)?;
            if record.download.state == DownloadState::InProgress {
                return Err(DownloadError::Incomplete);
            }
            let record = store.records.remove(download_id).expect("present above");
            if let Some(guid) = &record.guid {
                store.by_guid.remove(guid);
            }
            store.moves.retain(|id| id != download_id);
            record
        };
        self.discard(vec![record]);
        self.publish_removed(events);
        Ok(())
    }

    fn owns_copy(&self, path: &Path) -> bool {
        self.identity.get().is_some_and(|identity| {
            path.parent().and_then(Path::parent)
                == Some(downloads_root(&identity.profile_dir).as_path())
        })
    }

    fn insert(&self, mut record: Record) {
        record.download = bounded(record.download);
        let evicted = {
            let mut store = lock(&self.downloads);
            record.seq = store.next_seq;
            store.next_seq += 1;
            if let Some(guid) = &record.guid {
                store
                    .by_guid
                    .insert(guid.clone(), record.download.download_id.clone());
            }
            store
                .records
                .insert(record.download.download_id.clone(), record);
            store.evict_finished()
        };
        self.discard(evicted);
    }

    /// Deletes what forgotten downloads leave behind (never the agent's own files) and queues
    /// their removal for subscribers.
    fn discard(&self, records: Vec<Record>) {
        if records.is_empty() {
            return;
        }
        let mut ids = Vec::with_capacity(records.len());
        for record in records {
            if let Some(meta) = &record.meta {
                let _ = std::fs::remove_file(meta);
            }
            if record.download.actor == Actor::User {
                for path in [&record.content, &record.source].into_iter().flatten() {
                    if self.owns_copy(path) {
                        let _ = std::fs::remove_file(path);
                    }
                }
            }
            ids.push(record.download.download_id);
        }
        user_files_changed();
        lock(&self.removed).extend(ids);
    }

    fn settle(&self) {
        let evicted = lock(&self.downloads).evict_finished();
        self.discard(evicted);
    }

    fn publish_removed(&self, events: Option<&ShellEvents>) {
        let removed = std::mem::take(&mut *lock(&self.removed));
        if let Some(events) = events {
            for download_id in removed {
                events.publish(ShellEvent::DownloadRemoved {
                    download_id,
                });
            }
        }
    }

    fn began(
        &self,
        guid: &str,
        tab_id: Option<String>,
        url: &str,
        suggested_filename: &str,
        actor: Actor,
        source: PathBuf,
    ) -> Download {
        let download = bounded(Download {
            download_id: random_id(),
            tab_id,
            url: url.to_owned(),
            origin: origin_of(url),
            filename: sanitize_name(suggested_filename).unwrap_or_else(|| url_name(url)),
            mime: None,
            total_bytes: None,
            received_bytes: 0,
            state: DownloadState::InProgress,
            actor,
            started_ms: now_ms(),
            finished_ms: None,
            error: None,
            available: false,
        });
        let mut record = Record::new(download.clone());
        record.guid = Some(guid.to_owned());
        record.source = Some(source);
        self.insert(record);
        download
    }

    fn progressed(
        &self,
        guid: &str,
        received: f64,
        total: f64,
        state: &Progress,
        now: Instant,
    ) -> Option<Download> {
        let download = self.progress_record(guid, received, total, state, now);
        self.settle();
        download
    }

    fn progress_record(
        &self,
        guid: &str,
        received: f64,
        total: f64,
        state: &Progress,
        now: Instant,
    ) -> Option<Download> {
        let own_dir = self.own_dir();
        let mut guard = lock(&self.downloads);
        let store = &mut *guard;
        let id = store.by_guid.get(guid)?.clone();
        let record = store.records.get_mut(&id)?;
        if record.download.state != DownloadState::InProgress {
            return None;
        }
        record.download.received_bytes = received.max(0.0) as u64;
        if total > 0.0 {
            record.download.total_bytes = Some(total as u64);
        }
        match state {
            Progress::InProgress if now < record.published_at + PROGRESS_INTERVAL => return None,
            Progress::InProgress => {}
            Progress::Canceled => {
                record.download.state = DownloadState::Canceled;
                record.download.finished_ms = Some(now_ms());
            }
            Progress::Completed => {
                record.download.state = DownloadState::Completed;
                record.download.finished_ms = Some(now_ms());
                let source = record.source.clone().filter(|path| path.is_file());
                if let Some(size) = source.as_ref().and_then(|path| path.metadata().ok()) {
                    record.download.received_bytes = size.len();
                    record.download.total_bytes = Some(size.len());
                }
                match (record.download.actor, source, own_dir) {
                    (_, None, _) => {
                        record.download.error = Some("The downloaded file is missing".into())
                    }
                    (Actor::Agent, Some(source), dir) => {
                        record.content = Some(source);
                        record.download.available = true;
                        record.meta = dir.and_then(|dir| persist(&dir, record));
                    }
                    (Actor::User, Some(source), Some(dir)) => {
                        let target = dir.join(&record.download.download_id);
                        user_files_changed();
                        let moved =
                            private_dir(&dir).is_ok() && std::fs::rename(&source, &target).is_ok();
                        user_files_changed();
                        if moved {
                            record.content = Some(target);
                            record.download.available = true;
                            record.meta = persist(&dir, record);
                        } else {
                            store.moves.push(id.clone());
                        }
                    }
                    (Actor::User, Some(source), None) => {
                        record.content = Some(source);
                        record.download.available = true;
                    }
                }
            }
        }
        let record = store.records.get_mut(&id)?;
        record.published_at = now;
        Some(record.download.clone())
    }

    fn finish_moves(&self, events: Option<&ShellEvents>) {
        let pending = std::mem::take(&mut lock(&self.downloads).moves);
        let Some(dir) = self.own_dir() else {
            return;
        };
        for id in pending {
            let source = lock(&self.downloads)
                .records
                .get(&id)
                .and_then(|record| record.source.clone());
            let Some(source) = source else {
                continue;
            };
            let target = dir.join(&id);
            user_files_changed();
            let moved = private_dir(&dir)
                .and_then(|_| std::fs::copy(&source, &target))
                .map(|_| {
                    let _ = std::fs::remove_file(&source);
                });
            user_files_changed();
            let download = {
                let mut store = lock(&self.downloads);
                let Some(record) = store.records.get_mut(&id) else {
                    let _ = std::fs::remove_file(&target);
                    user_files_changed();
                    continue;
                };
                match moved {
                    Ok(()) => {
                        record.content = Some(target);
                        record.download.available = true;
                        record.meta = persist(&dir, record);
                    }
                    Err(_) => {
                        let _ = std::fs::remove_file(&target);
                        user_files_changed();
                        record.download.error = Some("The download could not be stored".into());
                    }
                }
                record.download.clone()
            };
            if let Some(events) = events {
                events.publish(ShellEvent::DownloadUpdated {
                    download,
                });
            }
        }
    }

    /// Save link/image: loads the URL with the page's cookies into an engine copy. The response
    /// headers are awaited here; the body streams on a worker thread.
    pub fn fetch(
        &self,
        ownership: &Arc<RuntimeOwnership>,
        tab: Arc<Tab>,
        url: &str,
    ) -> Result<Download, String> {
        let dir = self
            .own_dir()
            .ok_or_else(|| "The project browser is not ready for downloads".to_owned())?;
        let tab_id = tab.get_target_id().to_owned();
        let resource = tab
            .call_method(Network::LoadNetworkResource {
                frame_id: Some(tab_id.clone()),
                url: url.to_owned(),
                options: Network::LoadNetworkResourceOptions {
                    disable_cache: false,
                    include_credentials: true,
                },
            })
            .map_err(|error| refact_core::string_utils::redact_sensitive(&error.to_string()))?
            .resource;
        let headers = header_map(resource.headers.as_ref());
        let mut download = Download {
            download_id: random_id(),
            tab_id: Some(tab_id),
            url: url.to_owned(),
            origin: origin_of(url),
            filename: headers
                .get("content-disposition")
                .and_then(|value| disposition_filename(value))
                .and_then(|name| sanitize_name(&name))
                .unwrap_or_else(|| url_name(url)),
            mime: headers
                .get("content-type")
                .and_then(|value| value.split(';').next())
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty()),
            total_bytes: headers
                .get("content-length")
                .and_then(|value| value.trim().parse().ok()),
            received_bytes: 0,
            state: DownloadState::InProgress,
            actor: Actor::User,
            started_ms: now_ms(),
            finished_ms: None,
            error: None,
            available: false,
        };
        let status = resource.http_status_code.map(|status| status as u32);
        let path = dir.join(&download.download_id);
        let opened = if !resource.success {
            Err(resource
                .net_error_name
                .clone()
                .unwrap_or_else(|| "The resource could not be loaded".into()))
        } else if let Some(status) = status.filter(|status| !(200..300).contains(status)) {
            Err(format!("HTTP {status}"))
        } else if resource.stream.is_none() {
            Err("The response has no body".to_owned())
        } else {
            user_files_changed();
            let created = private_dir(&dir)
                .and_then(|_| create_private_file(&path))
                .map_err(|error| format!("The download could not be stored: {error}"));
            user_files_changed();
            created
        };
        let events = ownership.shell_events().cloned();
        let file = match opened {
            Ok(file) => file,
            Err(error) => {
                if let Some(stream) = resource.stream {
                    let _ = tab.call_method(IO::Close {
                        handle: stream,
                    });
                }
                download.state = DownloadState::Interrupted;
                download.error = Some(error);
                download.finished_ms = Some(now_ms());
                let download = bounded(download);
                self.insert(Record::new(download.clone()));
                if let Some(events) = &events {
                    events.publish(ShellEvent::DownloadUpdated {
                        download: download.clone(),
                    });
                }
                self.publish_removed(events.as_deref());
                return Ok(download);
            }
        };
        let download = bounded(download);
        let handle = resource.stream.expect("checked above");
        let cancel = Arc::new(AtomicBool::new(false));
        let mut record = Record::new(download.clone());
        record.content = Some(path.clone());
        record.cancel = Some(cancel.clone());
        self.insert(record);
        if let Some(events) = &events {
            events.publish(ShellEvent::DownloadUpdated {
                download: download.clone(),
            });
        }
        let job = FetchJob {
            owner: Arc::downgrade(ownership),
            tab,
            handle,
            file,
            path,
            download_id: download.download_id.clone(),
            cancel,
            stopping: self.stopping.clone(),
        };
        match std::thread::Builder::new()
            .name("browser-shell-fetch".into())
            .spawn(move || job.run())
        {
            Ok(worker) => lock(&self.workers).push(worker),
            Err(error) => {
                self.finish_fetch(
                    events.as_deref(),
                    &download.download_id,
                    Err(format!("Could not start the download: {error}")),
                );
            }
        }
        Ok(download)
    }

    fn fetch_progress(&self, download_id: &str, received: u64, now: Instant) -> Option<Download> {
        let mut store = lock(&self.downloads);
        let record = store.records.get_mut(download_id)?;
        record.download.received_bytes = received;
        if now < record.published_at + PROGRESS_INTERVAL {
            return None;
        }
        record.published_at = now;
        Some(record.download.clone())
    }

    fn finish_fetch(
        &self,
        events: Option<&ShellEvents>,
        download_id: &str,
        outcome: Result<u64, String>,
    ) -> bool {
        let own_dir = self.own_dir();
        let download = {
            let mut store = lock(&self.downloads);
            let Some(record) = store.records.get_mut(download_id) else {
                return false;
            };
            let canceled = record
                .cancel
                .take()
                .is_some_and(|flag| flag.load(Ordering::Acquire));
            record.download.finished_ms = Some(now_ms());
            match outcome {
                Ok(received) if !canceled => {
                    record.download.received_bytes = received;
                    record.download.total_bytes = Some(received);
                    record.download.state = DownloadState::Completed;
                    record.download.available = true;
                    record.meta = own_dir.and_then(|dir| persist(&dir, record));
                }
                result => {
                    if let Some(path) = record.content.take() {
                        let _ = std::fs::remove_file(path);
                        user_files_changed();
                    }
                    if canceled {
                        record.download.state = DownloadState::Canceled;
                    } else {
                        record.download.state = DownloadState::Interrupted;
                        record.download.error = result.err();
                    }
                }
            }
            record.download = bounded(record.download.clone());
            record.download.clone()
        };
        self.settle();
        if let Some(events) = events {
            events.publish(ShellEvent::DownloadUpdated {
                download,
            });
        }
        self.publish_removed(events);
        true
    }

    fn service(&self, ownership: &RuntimeOwnership) {
        let events = ownership.shell_events().map(Arc::as_ref);
        self.finish_moves(events);
        self.expire_copies(events, now_ms());
        self.publish_removed(events);
        lock(&self.tabs).retain(|_, tab| tab.strong_count() > 0);
        if let Some(events) = events {
            let epoch = ownership.connection_epoch();
            let stale = self.choosers.prune(|pending| {
                pending.epoch != epoch
                    || (events.tab(&pending.tab_id).is_none()
                        && now_ms() > pending.chooser.opened_ms + CHOOSER_ORPHAN_MS)
            });
            for pending in stale {
                self.uploads
                    .chooser_gone(&pending.chooser.chooser_id, now_ms());
            }
            self.uploads
                .tabs_closed(|tab_id| events.tab(tab_id).is_none(), now_ms());
            lock(&self.frames).retain(|_, tab_id| events.tab(tab_id).is_some());
        }
        self.uploads.sweep(now_ms());
        reap(&mut lock(&self.workers));
    }

    fn sweep(&self, events: Option<&ShellEvents>) {
        let Some(identity) = self.identity.get() else {
            return;
        };
        let removed = sweep_profile(&identity.profile_dir, &identity.runtime_id, now_ms());
        if removed.is_empty() {
            return;
        }
        let gone: Vec<String> = {
            let mut store = lock(&self.downloads);
            let ids: Vec<String> = store
                .records
                .iter()
                .filter(|(_, record)| {
                    record
                        .retained_from
                        .as_ref()
                        .is_some_and(|runtime| removed.contains(runtime))
                })
                .map(|(id, _)| id.clone())
                .collect();
            for id in &ids {
                store.records.remove(id);
            }
            ids
        };
        if let Some(events) = events {
            for download_id in gone {
                events.publish(ShellEvent::DownloadRemoved {
                    download_id,
                });
            }
        }
    }

    /// Saves still streaming stop at their next read (at most `FETCH_READ_DEADLINE`) and are
    /// not waited for.
    fn finalize(&self) {
        if self.finalized.swap(true, Ordering::AcqRel) {
            return;
        }
        self.stopping.store(true, Ordering::Release);
        self.uploads.clear();
        for root in [self.staging_root(), self.own_incoming()]
            .into_iter()
            .flatten()
        {
            if std::fs::symlink_metadata(&root).is_ok_and(|meta| meta.is_dir()) {
                let _ = std::fs::remove_dir_all(&root);
                user_files_changed();
            }
        }
        if let Some(dir) = self.own_dir().filter(|dir| dir.is_dir()) {
            write_marker(&dir, now_ms());
            retire(dir);
        }
        reap(&mut lock(&self.workers));
    }

    /// Runtime teardown: deletes staged uploads and unfinished downloads; the engine's copies
    /// of finished downloads still go when they expire.
    pub fn stop(&self) {
        if self.identity.get().is_none() {
            return;
        }
        self.finalize();
        let janitor = lock(&self.janitor).take();
        if let Some(janitor) = janitor {
            if janitor.thread().id() != std::thread::current().id() {
                janitor.thread().unpark();
                let _ = janitor.join();
            }
        }
    }

    pub(super) fn wake(&self) {
        if let Some(janitor) = lock(&self.janitor).as_ref() {
            janitor.thread().unpark();
        }
    }
}

impl Drop for RuntimeFiles {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        let janitor = self
            .janitor
            .get_mut()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(janitor) = janitor {
            if janitor.thread().id() != std::thread::current().id() {
                janitor.thread().unpark();
                let _ = janitor.join();
            }
        }
        reap(
            self.workers
                .get_mut()
                .unwrap_or_else(|error| error.into_inner()),
        );
    }
}

fn reap(workers: &mut Vec<JoinHandle<()>>) {
    let (done, running): (Vec<_>, Vec<_>) = workers.drain(..).partition(JoinHandle::is_finished);
    *workers = running;
    for worker in done {
        let _ = worker.join();
    }
}

fn run_janitor(owner: Weak<RuntimeOwnership>) {
    let mut swept = Instant::now();
    loop {
        let Some(ownership) = owner.upgrade() else {
            return;
        };
        let files = ownership.shell_files();
        if files.finalized.load(Ordering::Acquire) {
            return;
        }
        if !ownership.is_current_generation() {
            files.finalize();
            return;
        }
        let now = Instant::now();
        files.service(&ownership);
        if now >= swept + PROFILE_SWEEP_EVERY {
            swept = now;
            files.sweep(ownership.shell_events().map(Arc::as_ref));
        }
        drop(ownership);
        std::thread::park_timeout(JANITOR_TICK);
    }
}

struct FetchJob {
    owner: Weak<RuntimeOwnership>,
    tab: Arc<Tab>,
    handle: String,
    file: std::fs::File,
    path: PathBuf,
    download_id: String,
    cancel: Arc<AtomicBool>,
    stopping: Arc<AtomicBool>,
}

impl FetchJob {
    fn run(self) {
        let FetchJob {
            owner,
            tab,
            handle,
            mut file,
            path,
            download_id,
            cancel,
            stopping,
        } = self;
        let mut received = 0u64;
        let outcome = loop {
            if cancel.load(Ordering::Acquire) || stopping.load(Ordering::Acquire) {
                break Err("canceled".to_owned());
            }
            let chunk = {
                let _deadline = CommandDeadlineGuard::new(Instant::now() + FETCH_READ_DEADLINE);
                tab.call_method(IO::Read {
                    handle: handle.clone(),
                    offset: None,
                    size: Some(FETCH_READ_BYTES),
                })
            };
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(error) => break Err(format!("The download was interrupted: {error}")),
            };
            let bytes = if chunk.base_64_encoded == Some(true) {
                match base64::engine::general_purpose::STANDARD.decode(chunk.data.as_bytes()) {
                    Ok(bytes) => bytes,
                    Err(error) => break Err(format!("The download was interrupted: {error}")),
                }
            } else {
                chunk.data.into_bytes()
            };
            if let Err(error) = file.write_all(&bytes) {
                break Err(format!("The download could not be stored: {error}"));
            }
            received += bytes.len() as u64;
            if chunk.eof {
                break file
                    .flush()
                    .map(|_| received)
                    .map_err(|error| format!("The download could not be stored: {error}"));
            }
            if let Some(owner) = owner.upgrade() {
                let update = files(&owner)
                    .and_then(|files| files.fetch_progress(&download_id, received, Instant::now()));
                if let (Some(download), Some(events)) = (update, owner.shell_events()) {
                    events.publish(ShellEvent::DownloadUpdated {
                        download,
                    });
                }
            }
        };
        {
            let _deadline = CommandDeadlineGuard::new(Instant::now() + FETCH_READ_DEADLINE);
            let _ = tab.call_method(IO::Close {
                handle,
            });
        }
        drop(file);
        let finished = owner.upgrade().is_some_and(|owner| {
            files(&owner).is_some_and(|files| {
                files.finish_fetch(owner.shell_events().map(Arc::as_ref), &download_id, outcome)
            })
        });
        if !finished {
            let _ = std::fs::remove_file(&path);
            user_files_changed();
        }
    }
}

/// Pump hook: attributes each download when it begins and publishes its progress.
pub fn browser_event(
    ownership: &RuntimeOwnership,
    epoch: u64,
    monitor: &DownloadMonitor,
    event: &Event,
) {
    let (Some(files), Some(events)) = (files(ownership), ownership.shell_events()) else {
        return;
    };
    files.canceller.get_or_init(|| monitor.canceller());
    let download = match event {
        Event::BrowserDownloadWillBegin(event) => {
            let params = &event.params;
            let tab_id = files.tab_for_frame(&params.frame_id, events);
            let journal = ownership.shell_journal();
            let batch_tab = tab_id
                .as_deref()
                .and_then(|tab_id| agent_tab(journal, events, tab_id));
            let chats = batch_tab
                .as_deref()
                .map(|tab| {
                    journal
                        .active_batches(tab)
                        .iter()
                        .filter_map(|batch| batch_chat(batch))
                        .collect()
                })
                .unwrap_or_default();
            monitor.attribute(
                &params.guid,
                batch_tab.is_some(),
                batch_tab.as_deref(),
                chats,
            );
            let (actor, source) = match batch_tab {
                Some(_) => (Actor::Agent, monitor.agent_path(&params.guid)),
                None => (Actor::User, monitor.download_path(&params.guid)),
            };
            Some(files.began(
                &params.guid,
                tab_id,
                &params.url,
                &params.suggested_filename,
                actor,
                source,
            ))
        }
        Event::BrowserDownloadProgress(event) => {
            let params = &event.params;
            let download = files.progressed(
                &params.guid,
                params.received_bytes,
                params.total_bytes,
                &params.state,
                Instant::now(),
            );
            if download.as_ref().is_some_and(|download| {
                download.state == DownloadState::Completed && !download.available
            }) {
                files.wake();
            }
            download
        }
        _ => None,
    };
    if let Some(download) = download {
        events.publish_in_epoch(
            epoch,
            ShellEvent::DownloadUpdated {
                download,
            },
        );
    }
    files.publish_removed(Some(events));
}

/// The tab whose agent batch owns a download: the download's own tab or a tab that opened it
/// (a link that downloads through a new tab).
fn agent_tab(journal: &ActivityJournal, events: &ShellEvents, tab_id: &str) -> Option<String> {
    let mut tab = tab_id.to_owned();
    for _ in 0..MAX_OPENERS {
        if journal.agent_active(&tab) {
            return Some(tab);
        }
        tab = events.tab(&tab)?.opener_tab_id?;
    }
    None
}

fn sort(downloads: &mut [Download]) {
    downloads.sort_by(|a, b| (a.started_ms, &a.download_id).cmp(&(b.started_ms, &b.download_id)));
}

fn persist(dir: &Path, record: &Record) -> Option<PathBuf> {
    let meta = Meta {
        download: record.download.clone(),
        content: record.content.clone()?,
    };
    let path = dir.join(format!("{}.json", record.download.download_id));
    let bytes = serde_json::to_vec(&meta).ok()?;
    private_dir(dir).ok()?;
    user_files_changed();
    let written = create_private_file(&path).and_then(|mut file| file.write_all(&bytes));
    user_files_changed();
    written.ok().map(|_| path)
}

/// The metadata files of a runtime directory that name their own download.
fn metas(dir: &Path) -> Vec<(PathBuf, Meta)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let stem = path
                .file_name()?
                .to_str()?
                .strip_suffix(".json")?
                .to_owned();
            let meta = serde_json::from_slice::<Meta>(&std::fs::read(&path).ok()?).ok()?;
            (meta.download.download_id == stem && valid_id(&stem)).then_some((path, meta))
        })
        .collect()
}

/// Completed downloads that stopped runtimes of this profile still keep (a user's copy until
/// `COPY_RETENTION_MS` after it finished, the rest until the runtime directory goes), oldest
/// first; the runtime that holds the profile skips its own directory.
fn retained(profile_dir: &Path, own_runtime: Option<&str>, now_ms: u64) -> Vec<(String, Meta)> {
    let mut found = Vec::new();
    let root = downloads_root(profile_dir);
    let Ok(runtimes) = std::fs::read_dir(&root) else {
        return found;
    };
    for runtime in runtimes.flatten() {
        let Some(runtime_id) = runtime.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if Some(runtime_id.as_str()) == own_runtime
            || !runtime.file_type().is_ok_and(|kind| kind.is_dir())
        {
            continue;
        }
        let dir = runtime.path();
        if marker_ms(&dir)
            .is_some_and(|stopped| now_ms >= stopped.saturating_add(RETAIN_AFTER_STOP_MS))
        {
            continue;
        }
        for (_, mut meta) in metas(&dir) {
            if meta.download.state != DownloadState::Completed
                || !retained_content_ok(profile_dir, &dir, &meta)
                || (meta.download.actor == Actor::User && now_ms >= copy_due(&meta.download))
            {
                continue;
            }
            meta.download.tab_id = None;
            meta.download.available = true;
            meta.download = bounded(meta.download);
            found.push((runtime_id.clone(), meta));
        }
    }
    found.sort_by(|(_, a), (_, b)| {
        (a.download.started_ms, &a.download.download_id)
            .cmp(&(b.download.started_ms, &b.download.download_id))
    });
    found
}

fn retained_content_ok(profile_dir: &Path, dir: &Path, meta: &Meta) -> bool {
    let regular = std::fs::symlink_metadata(&meta.content).is_ok_and(|meta| meta.is_file());
    let plain = meta.content.components().all(|component| {
        matches!(
            component,
            Component::Normal(_) | Component::RootDir | Component::Prefix(_)
        )
    });
    regular
        && plain
        && match meta.download.actor {
            Actor::User => meta.content == dir.join(&meta.download.download_id),
            Actor::Agent => meta.content.starts_with(profile_dir.join("downloads")),
        }
}

/// A retained download when no runtime holds the profile: `downloads/list`, `content` and
/// `remove` still work on what the stopped runtimes kept.
pub fn retained_list(profile_dir: &Path) -> Vec<Download> {
    let mut downloads: Vec<Download> = retained(profile_dir, None, now_ms())
        .into_iter()
        .map(|(_, meta)| meta.download)
        .collect();
    sort(&mut downloads);
    downloads
}

pub fn retained_content(profile_dir: &Path, download_id: &str) -> Option<Content> {
    retained(profile_dir, None, now_ms())
        .into_iter()
        .find(|(_, meta)| meta.download.download_id == download_id)
        .map(|(_, meta)| Content {
            filename: meta.download.filename,
            path: meta.content,
        })
}

pub fn remove_retained(profile_dir: &Path, download_id: &str) -> bool {
    let Some((runtime_id, meta)) = retained(profile_dir, None, now_ms())
        .into_iter()
        .find(|(_, meta)| meta.download.download_id == download_id)
    else {
        return false;
    };
    let dir = downloads_root(profile_dir).join(runtime_id);
    let _ = std::fs::remove_file(dir.join(format!("{download_id}.json")));
    if meta.download.actor == Actor::User {
        let _ = std::fs::remove_file(&meta.content);
    }
    user_files_changed();
    true
}

fn write_marker(dir: &Path, at_ms: u64) {
    let _ = std::fs::write(dir.join(STOPPED_MARKER), at_ms.to_string());
}

fn marker_ms(dir: &Path) -> Option<u64> {
    let path = dir.join(STOPPED_MARKER);
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .or_else(|| {
            let modified = path.metadata().ok()?.modified().ok()?;
            Some(modified.duration_since(UNIX_EPOCH).ok()?.as_millis() as u64)
        })
}

/// Deletes what a stopped runtime's download directory no longer keeps: each user copy with its
/// metadata `COPY_RETENTION_MS` after the download finished, and the whole directory
/// `RETAIN_AFTER_STOP_MS` after the runtime stopped (a runtime that left no stop time counts as
/// stopped now). Returns when the next deletion is due; `None` once the directory is gone.
fn expire_runtime_dir(dir: &Path, now_ms: u64) -> Option<u64> {
    if !std::fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir()) {
        return None;
    }
    let stopped = marker_ms(dir).unwrap_or_else(|| {
        write_marker(dir, now_ms);
        now_ms
    });
    let gone_at = stopped.saturating_add(RETAIN_AFTER_STOP_MS);
    if now_ms >= gone_at {
        let _ = std::fs::remove_dir_all(dir);
        user_files_changed();
        return dir
            .exists()
            .then(|| now_ms.saturating_add(RETENTION_TICK.as_millis() as u64));
    }
    let mut next = gone_at;
    let mut deleted = false;
    for (path, meta) in metas(dir) {
        if meta.download.actor != Actor::User {
            continue;
        }
        let due = copy_due(&meta.download);
        if now_ms < due {
            next = next.min(due);
            continue;
        }
        if meta.content == dir.join(&meta.download.download_id) {
            let _ = std::fs::remove_file(&meta.content);
        }
        let _ = std::fs::remove_file(&path);
        deleted = true;
    }
    if deleted {
        user_files_changed();
    }
    Some(next)
}

static RETIRING: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());

/// A stopped runtime's copies still go on time while no runtime of the profile runs.
fn retire(dir: PathBuf) {
    let mut retiring = lock(&RETIRING);
    reap(&mut retiring);
    match std::thread::Builder::new()
        .name("browser-shell-retention".into())
        .spawn(move || run_retention(&dir))
    {
        Ok(worker) => retiring.push(worker),
        Err(error) => tracing::warn!("Could not start the download retention: {error}"),
    }
}

fn run_retention(dir: &Path) {
    let give_up = now_ms().saturating_add(2 * RETAIN_AFTER_STOP_MS);
    while let Some(next) = expire_runtime_dir(dir, now_ms()) {
        let now = now_ms();
        if now >= give_up {
            return;
        }
        std::thread::sleep(
            Duration::from_millis(next.saturating_sub(now)).clamp(JANITOR_TICK, RETENTION_TICK),
        );
    }
}

/// The directories under `root` that belong to other runtimes.
fn other_runtimes(root: &Path, own_runtime: &str) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| {
            entry.file_name() != own_runtime && entry.file_type().is_ok_and(|kind| kind.is_dir())
        })
        .map(|entry| entry.path())
        .collect()
}

/// Run by the runtime that holds the profile: every other runtime of the profile has stopped,
/// so its staged uploads and unfinished downloads go now and its download copies when they
/// expire. Returns the runtimes whose download directory went.
pub(super) fn sweep_profile(profile_dir: &Path, own_runtime: &str, now_ms: u64) -> Vec<String> {
    let mut removed = Vec::new();
    if profile_dir.as_os_str().is_empty() {
        return removed;
    }
    for dir in other_runtimes(&downloads_root(profile_dir), own_runtime) {
        if expire_runtime_dir(&dir, now_ms).is_none() {
            removed.extend(
                dir.file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_owned),
            );
        }
    }
    let incoming = other_runtimes(
        &profile_dir.join("refact-shell").join("incoming"),
        own_runtime,
    );
    let staging = other_runtimes(&profile_dir.join("artifacts"), own_runtime)
        .into_iter()
        .map(|dir| dir.join("uploads"));
    let mut deleted = false;
    for dir in incoming.into_iter().chain(staging) {
        if std::fs::symlink_metadata(&dir).is_ok_and(|meta| meta.is_dir()) {
            deleted |= std::fs::remove_dir_all(&dir).is_ok();
        }
    }
    if deleted {
        user_files_changed();
    }
    removed
}

fn create_private_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

fn origin_of(url: &str) -> String {
    url::Url::parse(url)
        .map(|url| url.origin().ascii_serialization())
        .unwrap_or_else(|_| "null".to_owned())
}

fn url_name(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|url| {
            url.path_segments()
                .and_then(|mut segments| segments.next_back().map(str::to_owned))
        })
        .and_then(|segment| percent_decode(&segment))
        .and_then(|name| sanitize_name(&name))
        .unwrap_or_else(|| "download".to_owned())
}

fn percent_decode(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = raw.get(index + 1..index + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn header_map(headers: Option<&Network::Headers>) -> HashMap<String, String> {
    headers
        .and_then(|headers| headers.0.as_ref())
        .and_then(serde_json::Value::as_object)
        .map(|object| {
            object
                .iter()
                .filter_map(|(name, value)| {
                    Some((name.to_ascii_lowercase(), value.as_str()?.to_owned()))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The parameters of a `Content-Disposition` value; a quoted value may hold `;` and
/// backslash escapes.
fn disposition_params(value: &str) -> Vec<(String, String)> {
    let mut params = Vec::new();
    let Some((_, mut rest)) = value.split_once(';') else {
        return params;
    };
    loop {
        rest = rest.trim_start_matches([' ', '\t', ';']);
        if rest.is_empty() {
            return params;
        }
        let key_end = rest.find(['=', ';']).unwrap_or(rest.len());
        let key = rest[..key_end].trim().to_ascii_lowercase();
        rest = &rest[key_end..];
        let Some(after) = rest.strip_prefix('=') else {
            continue;
        };
        let after = after.trim_start();
        let (value, remaining) = match after.strip_prefix('"') {
            Some(quoted) => {
                let mut text = String::new();
                let mut end = quoted.len();
                let mut chars = quoted.char_indices();
                while let Some((index, ch)) = chars.next() {
                    match ch {
                        '\\' => text.extend(chars.next().map(|(_, escaped)| escaped)),
                        '"' => {
                            end = index + 1;
                            break;
                        }
                        _ => text.push(ch),
                    }
                }
                (text, &quoted[end..])
            }
            None => {
                let end = after.find(';').unwrap_or(after.len());
                (after[..end].trim().to_owned(), &after[end..])
            }
        };
        params.push((key, value));
        rest = remaining;
    }
}

fn disposition_filename(value: &str) -> Option<String> {
    let params = disposition_params(value);
    let extended = params.iter().find_map(|(key, raw)| {
        let mut pieces = raw.splitn(3, '\'');
        let (charset, _, encoded) = (pieces.next()?, pieces.next()?, pieces.next()?);
        (key == "filename*" && charset.eq_ignore_ascii_case("utf-8"))
            .then(|| percent_decode(encoded))
            .flatten()
    });
    extended.or_else(|| {
        params
            .into_iter()
            .find(|(key, _)| key == "filename")
            .map(|(_, name)| name)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY_MS: u64 = 24 * 60 * 60 * 1000;

    fn runtime_files(profile: &Path, runtime_id: &str) -> RuntimeFiles {
        let files = RuntimeFiles::default();
        assert!(files
            .identity
            .set(Identity {
                runtime_id: runtime_id.into(),
                profile_dir: profile.into(),
            })
            .is_ok());
        files
    }

    fn agent_file(profile: &Path, name: &str, body: &[u8]) -> PathBuf {
        let dir = profile.join("downloads").join("old-runtime");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        path
    }

    fn completed(files: &RuntimeFiles, guid: &str) -> Download {
        files
            .progressed(guid, 3.0, 3.0, &Progress::Completed, Instant::now())
            .unwrap()
    }

    #[test]
    fn a_completed_user_download_moves_into_the_private_store_with_its_metadata() {
        let profile = tempfile::tempdir().unwrap();
        let files = runtime_files(profile.path(), "rt");
        let source = agent_file(profile.path(), "guid-user", b"abc");
        let began = files.began(
            "guid-user",
            Some("tab".into()),
            "https://example.test/files/report%20final.pdf?x=1",
            "",
            Actor::User,
            source.clone(),
        );
        assert_eq!(began.filename, "report final.pdf");
        assert_eq!(began.origin, "https://example.test");
        assert!(valid_id(&began.download_id) && began.download_id.len() >= 32);
        assert_eq!(
            files.content(&began.download_id),
            Err(DownloadError::Incomplete)
        );
        let done = completed(&files, "guid-user");
        let stored = downloads_root(profile.path())
            .join("rt")
            .join(&began.download_id);
        assert_eq!(
            (
                done.state,
                done.available,
                done.received_bytes,
                done.total_bytes
            ),
            (DownloadState::Completed, true, 3, Some(3))
        );
        assert!(!source.exists());
        assert_eq!(std::fs::read(&stored).unwrap(), b"abc");
        assert_eq!(
            files.content(&began.download_id),
            Ok(Content {
                path: stored.clone(),
                filename: "report final.pdf".into(),
            })
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(stored.parent().unwrap()), 0o700);
            assert_eq!(mode(&downloads_root(profile.path())), 0o700);
        }
        let meta: serde_json::Value = serde_json::from_slice(
            &std::fs::read(stored.with_file_name(format!("{}.json", began.download_id))).unwrap(),
        )
        .unwrap();
        assert_eq!(meta["download"]["actor"], "user");
        assert_eq!(meta["content"], stored.to_str().unwrap());
        assert_eq!(
            files.plan_cancel(&began.download_id).err(),
            Some(DownloadError::Completed)
        );
        files.remove(None, &began.download_id).unwrap();
        assert!(!stored.exists());
        assert!(!stored
            .with_file_name(format!("{}.json", began.download_id))
            .exists());
        assert!(files.list().is_empty());
        assert_eq!(
            files.remove(None, &began.download_id),
            Err(DownloadError::NotFound)
        );
    }

    #[test]
    fn an_agent_download_keeps_the_agents_file_and_is_never_deleted_by_remove() {
        let profile = tempfile::tempdir().unwrap();
        let files = runtime_files(profile.path(), "rt");
        let source = agent_file(profile.path(), "guid-agent", b"xyz");
        let began = files.began(
            "guid-agent",
            Some("tab".into()),
            "https://example.test/a",
            "a.txt",
            Actor::Agent,
            source.clone(),
        );
        assert!(
            matches!(files.plan_cancel(&began.download_id), Ok(CancelPlan::Chrome(guid)) if guid == "guid-agent")
        );
        assert_eq!(
            files.remove(None, &began.download_id),
            Err(DownloadError::Incomplete)
        );
        let done = completed(&files, "guid-agent");
        assert!(done.available);
        assert_eq!(files.content(&began.download_id).unwrap().path, source);
        files.remove(None, &began.download_id).unwrap();
        assert_eq!(std::fs::read(&source).unwrap(), b"xyz");
    }

    #[test]
    fn progress_is_rate_limited_but_state_changes_always_publish() {
        let profile = tempfile::tempdir().unwrap();
        let files = runtime_files(profile.path(), "rt");
        let began = files.began(
            "g",
            None,
            "https://example.test/f",
            "f",
            Actor::User,
            profile.path().join("missing"),
        );
        let start = Instant::now();
        assert!(files
            .progressed("g", 1.0, 10.0, &Progress::InProgress, start)
            .is_none());
        let later = start + PROGRESS_INTERVAL;
        let update = files
            .progressed("g", 2.0, 10.0, &Progress::InProgress, later)
            .unwrap();
        assert_eq!((update.received_bytes, update.total_bytes), (2, Some(10)));
        assert!(files
            .progressed("g", 3.0, 10.0, &Progress::InProgress, later)
            .is_none());
        let canceled = files
            .progressed("g", 3.0, 10.0, &Progress::Canceled, later)
            .unwrap();
        assert_eq!(canceled.state, DownloadState::Canceled);
        assert!(files
            .progressed("g", 10.0, 10.0, &Progress::Completed, later)
            .is_none());
        assert!(matches!(
            files.plan_cancel(&began.download_id),
            Ok(CancelPlan::Done)
        ));
        assert!(files
            .progressed("unknown", 1.0, 1.0, &Progress::Completed, later)
            .is_none());
    }

    #[test]
    fn a_missing_file_completes_without_content() {
        let profile = tempfile::tempdir().unwrap();
        let files = runtime_files(profile.path(), "rt");
        let began = files.began(
            "g",
            None,
            "https://example.test/f",
            "f",
            Actor::User,
            profile.path().join("missing"),
        );
        let done = completed(&files, "g");
        assert!(!done.available && done.error.is_some());
        assert_eq!(
            files.content(&began.download_id),
            Err(DownloadError::NotFound)
        );
    }

    fn retain(profile: &Path, runtime: &str, download: &Download, content: &Path) {
        let dir = downloads_root(profile).join(runtime);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("{}.json", download.download_id)),
            serde_json::to_vec(&serde_json::json!({"download": download, "content": content}))
                .unwrap(),
        )
        .unwrap();
    }

    fn download(id: &str, actor: Actor, state: DownloadState, started_ms: u64) -> Download {
        Download {
            download_id: id.into(),
            tab_id: Some("old-tab".into()),
            url: "https://example.test/x".into(),
            origin: "https://example.test".into(),
            filename: format!("{id}.txt"),
            mime: None,
            total_bytes: Some(1),
            received_bytes: 1,
            state,
            actor,
            started_ms,
            finished_ms: Some(now_ms()),
            error: None,
            available: true,
        }
    }

    #[test]
    fn retained_downloads_are_validated_before_they_are_listed_or_served() {
        let profile = tempfile::tempdir().unwrap();
        let profile = profile.path();
        let old = downloads_root(profile).join("old");
        std::fs::create_dir_all(&old).unwrap();
        let user = download("user1", Actor::User, DownloadState::Completed, 2);
        std::fs::write(old.join("user1"), b"u").unwrap();
        retain(profile, "old", &user, &old.join("user1"));
        let agent = download("agent1", Actor::Agent, DownloadState::Completed, 1);
        let agent_path = agent_file(profile, "guid", b"a");
        retain(profile, "old", &agent, &agent_path);
        let elsewhere = tempfile::tempdir().unwrap();
        std::fs::write(elsewhere.path().join("secret"), b"s").unwrap();
        retain(
            profile,
            "old",
            &download("escape1", Actor::User, DownloadState::Completed, 3),
            &elsewhere.path().join("secret"),
        );
        retain(
            profile,
            "old",
            &download("escape2", Actor::Agent, DownloadState::Completed, 3),
            &elsewhere.path().join("secret"),
        );
        retain(
            profile,
            "old",
            &download("partial", Actor::User, DownloadState::InProgress, 3),
            &old.join("user1"),
        );
        retain(
            profile,
            "old",
            &download("gone", Actor::User, DownloadState::Completed, 3),
            &old.join("gone"),
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(elsewhere.path().join("secret"), old.join("link")).unwrap();
            retain(
                profile,
                "old",
                &download("link", Actor::User, DownloadState::Completed, 3),
                &old.join("link"),
            );
        }
        std::fs::write(
            old.join("renamed.json"),
            std::fs::read(old.join("user1.json")).unwrap(),
        )
        .unwrap();
        let listed = retained_list(profile);
        assert_eq!(
            listed
                .iter()
                .map(|d| d.download_id.as_str())
                .collect::<Vec<_>>(),
            ["agent1", "user1"]
        );
        assert!(listed.iter().all(|d| d.tab_id.is_none() && d.available));
        assert_eq!(
            retained_content(profile, "user1"),
            Some(Content {
                path: old.join("user1"),
                filename: "user1.txt".into(),
            })
        );
        assert_eq!(retained_content(profile, "escape1"), None);
        assert!(remove_retained(profile, "user1"));
        assert!(!old.join("user1").exists() && !old.join("user1.json").exists());
        assert!(remove_retained(profile, "agent1"));
        assert!(agent_path.exists());
        assert!(!remove_retained(profile, "agent1"));
        write_marker(&old, now_ms() - 8 * DAY_MS);
        std::fs::write(old.join("user2"), b"u").unwrap();
        retain(
            profile,
            "old",
            &download("user2", Actor::User, DownloadState::Completed, 4),
            &old.join("user2"),
        );
        assert!(retained_list(profile).is_empty());
    }

    #[test]
    fn a_new_runtime_republishes_retained_downloads_and_skips_its_own_directory() {
        let profile = tempfile::tempdir().unwrap();
        let profile = profile.path();
        let old = downloads_root(profile).join("old");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("user1"), b"u").unwrap();
        retain(
            profile,
            "old",
            &download("user1", Actor::User, DownloadState::Completed, 2),
            &old.join("user1"),
        );
        let own = downloads_root(profile).join("new");
        std::fs::create_dir_all(&own).unwrap();
        std::fs::write(own.join("mine"), b"m").unwrap();
        retain(
            profile,
            "new",
            &download("mine", Actor::User, DownloadState::Completed, 1),
            &own.join("mine"),
        );
        let found: Vec<_> = retained(profile, Some("new"), now_ms())
            .into_iter()
            .map(|(runtime, meta)| (runtime, meta.download.download_id))
            .collect();
        assert_eq!(found, [("old".to_owned(), "user1".to_owned())]);
    }

    #[test]
    fn the_profile_sweep_frees_stopped_runtimes_on_their_schedule() {
        let profile = tempfile::tempdir().unwrap();
        let profile = profile.path();
        let now = now_ms();
        let hour = 60 * 60 * 1000;
        let root = downloads_root(profile);
        for runtime in ["expired", "recent", "crashed", "own"] {
            std::fs::create_dir_all(root.join(runtime)).unwrap();
            std::fs::write(root.join(runtime).join("copy"), b"c").unwrap();
        }
        write_marker(&root.join("expired"), now - hour);
        write_marker(&root.join("recent"), now - hour + 1000);
        for runtime in ["other", "own"] {
            std::fs::create_dir_all(staging_root(profile, runtime).join("u")).unwrap();
            std::fs::write(
                profile.join("artifacts").join(runtime).join("shot.png"),
                b"p",
            )
            .unwrap();
            std::fs::create_dir_all(incoming_root(profile, runtime)).unwrap();
            std::fs::write(incoming_root(profile, runtime).join("partial"), b"p").unwrap();
        }
        let removed = sweep_profile(profile, "own", now);
        assert_eq!(removed, ["expired"]);
        assert!(!root.join("expired").exists());
        assert!(root.join("recent").join("copy").exists());
        assert_eq!(marker_ms(&root.join("crashed")), Some(now));
        assert!(root.join("own").join("copy").exists() && marker_ms(&root.join("own")).is_none());
        assert!(!staging_root(profile, "other").exists());
        assert!(profile
            .join("artifacts")
            .join("other")
            .join("shot.png")
            .exists());
        assert!(staging_root(profile, "own").join("u").exists());
        assert!(
            !incoming_root(profile, "other").join("partial").exists(),
            "a stopped runtime's unfinished downloads go at once"
        );
        assert!(incoming_root(profile, "own").join("partial").exists());
        let mut later = sweep_profile(profile, "own", now + hour);
        later.sort();
        assert_eq!(later, ["crashed", "recent"]);
        assert!(root.join("own").join("copy").exists());
    }

    #[test]
    fn a_download_belongs_to_the_agent_on_its_tab_or_an_opener_tab() {
        use crate::shell::events::{CreationInitiator, Disposition, TabState};
        let events = ShellEvents::new("runtime", 0);
        let journal = ActivityJournal::default();
        for (tab_id, opener) in [
            ("agent-tab", None),
            ("popup", Some("agent-tab")),
            ("user-tab", None),
        ] {
            let mut tab = TabState::new(tab_id);
            tab.opener_tab_id = opener.map(str::to_owned);
            events.publish(ShellEvent::TabCreated {
                tab,
                opener_tab_id: opener.map(str::to_owned),
                disposition: Disposition::Foreground,
                initiator: CreationInitiator::Page,
            });
        }
        let owner = |tab: &str| agent_tab(&journal, &events, tab);
        assert_eq!(owner("popup"), None);
        journal.start_agent("agent-tab", "batch");
        assert_eq!(owner("agent-tab").as_deref(), Some("agent-tab"));
        assert_eq!(owner("popup").as_deref(), Some("agent-tab"));
        assert_eq!(owner("user-tab"), None);
        assert_eq!(owner("unknown"), None);
        journal.end_agent("agent-tab", "batch");
        assert_eq!(owner("popup"), None);
    }

    #[test]
    fn response_headers_name_the_file() {
        assert_eq!(
            disposition_filename(
                "attachment; filename=\"plain.txt\"; filename*=UTF-8''na%C3%AFve%20file.pdf"
            )
            .as_deref(),
            Some("naïve file.pdf")
        );
        assert_eq!(
            disposition_filename("attachment; filename=\"plain.txt\"").as_deref(),
            Some("plain.txt")
        );
        assert_eq!(disposition_filename("inline"), None);
        assert_eq!(url_name("https://example.test/dir/"), "download");
        assert_eq!(url_name("https://example.test/a/b%2Fc.zip"), "c.zip");
        assert_eq!(origin_of("data:text/plain,x"), "null");
        let headers = Network::Headers(Some(
            serde_json::json!({"Content-Type": "text/csv; charset=utf-8", "X-N": 1}),
        ));
        let map = header_map(Some(&headers));
        assert_eq!(
            map.get("content-type").map(String::as_str),
            Some("text/csv; charset=utf-8")
        );
        assert!(!map.contains_key("x-n"));
    }

    #[test]
    fn untrusted_download_strings_are_capped_when_the_record_is_made() {
        let profile = tempfile::tempdir().unwrap();
        let files = runtime_files(profile.path(), "rt");
        let url = format!("https://example.test/{}", "a".repeat(9000));
        let began = files.began(
            "g",
            None,
            &url,
            "f",
            Actor::User,
            profile.path().join("missing"),
        );
        assert_eq!(began.url.chars().count(), 8192);
        assert_eq!(files.list()[0].url.chars().count(), 8192);
        let mut fetched = download("fetched", Actor::User, DownloadState::InProgress, 1);
        fetched.available = false;
        let mut record = Record::new(fetched);
        record.cancel = Some(Arc::new(AtomicBool::new(false)));
        files.insert(record);
        files.finish_fetch(None, "fetched", Err("e".repeat(5000)));
        let failed = files
            .list()
            .into_iter()
            .find(|download| download.download_id == "fetched")
            .unwrap();
        assert_eq!(failed.state, DownloadState::Interrupted);
        assert_eq!(failed.error.map(|error| error.chars().count()), Some(1024));
    }

    #[test]
    fn only_the_newest_two_hundred_finished_downloads_are_kept() {
        let profile = tempfile::tempdir().unwrap();
        let files = runtime_files(profile.path(), "rt");
        let mut ids = Vec::new();
        for index in 0..205 {
            let guid = format!("g{index}");
            let source = agent_file(profile.path(), &guid, b"abc");
            let actor = if index == 1 {
                Actor::Agent
            } else {
                Actor::User
            };
            ids.push(
                files
                    .began(&guid, None, "https://example.test/f", "f", actor, source)
                    .download_id,
            );
            completed(&files, &guid);
        }
        let running = files
            .began(
                "running",
                None,
                "https://example.test/r",
                "r",
                Actor::User,
                profile.path().join("missing"),
            )
            .download_id;
        let kept: std::collections::HashSet<String> = files
            .list()
            .into_iter()
            .map(|download| download.download_id)
            .collect();
        assert_eq!(kept.len(), 201);
        assert!(kept.contains(&running));
        let own = downloads_root(profile.path()).join("rt");
        for (index, id) in ids.iter().enumerate() {
            assert_eq!(kept.contains(id), index >= 5, "download {index}");
            assert_eq!(
                own.join(format!("{id}.json")).exists(),
                index >= 5 && index != 1,
                "metadata of download {index}"
            );
            if index != 1 {
                assert_eq!(
                    own.join(id).exists(),
                    index >= 5,
                    "copy of download {index}"
                );
            }
        }
        assert!(
            profile
                .path()
                .join("downloads")
                .join("old-runtime")
                .join("g1")
                .exists(),
            "the agent's own file is never deleted"
        );
    }

    #[test]
    fn a_finished_download_whose_copy_is_still_moving_is_incomplete() {
        let profile = tempfile::tempdir().unwrap();
        let files = runtime_files(profile.path(), "rt");
        let mut moving = download("moving", Actor::User, DownloadState::Completed, 1);
        moving.available = false;
        let mut record = Record::new(moving);
        record.source = Some(profile.path().join("source"));
        files.insert(record);
        lock(&files.downloads).moves.push("moving".into());
        assert_eq!(files.content("moving"), Err(DownloadError::Incomplete));
    }

    #[test]
    fn a_quoted_file_name_may_contain_a_semicolon() {
        assert_eq!(
            disposition_filename("attachment; filename=\"a;b.txt\"; size=3").as_deref(),
            Some("a;b.txt")
        );
        assert_eq!(
            disposition_filename("attachment; filename=\"say \\\"hi\\\".txt\"").as_deref(),
            Some("say \"hi\".txt")
        );
    }

    #[test]
    fn evicted_downloads_are_announced_as_removed() {
        let profile = tempfile::tempdir().unwrap();
        let files = runtime_files(profile.path(), "rt");
        let events = ShellEvents::new("rt", 0);
        let (mut cursor, _) = events.begin(None);
        let mut first = None;
        for index in 0..=MAX_FINISHED {
            let guid = format!("g{index}");
            let source = agent_file(profile.path(), &guid, b"abc");
            let id = files
                .began(
                    &guid,
                    None,
                    "https://example.test/f",
                    "f",
                    Actor::User,
                    source,
                )
                .download_id;
            first.get_or_insert(id);
            completed(&files, &guid);
        }
        files.publish_removed(Some(&events));
        let crate::shell::events::Read::Event(envelope) = events.next(&mut cursor) else {
            panic!("the eviction must be announced");
        };
        assert_eq!(
            *envelope.event,
            ShellEvent::DownloadRemoved {
                download_id: first.unwrap(),
            }
        );
        files.publish_removed(Some(&events));
        assert!(matches!(
            events.next(&mut cursor),
            crate::shell::events::Read::Waiting
        ));
    }

    fn listed(files: &RuntimeFiles, download_id: &str) -> Download {
        files
            .list()
            .into_iter()
            .find(|download| download.download_id == download_id)
            .unwrap()
    }

    fn next_update(events: &ShellEvents, cursor: &mut crate::shell::events::Cursor) -> Download {
        match events.next(cursor) {
            crate::shell::events::Read::Event(envelope) => match &*envelope.event {
                ShellEvent::DownloadUpdated {
                    download,
                } => download.clone(),
                other => panic!("expected a download update, got {other:?}"),
            },
            _ => panic!("expected a download update"),
        }
    }

    #[test]
    fn a_user_copy_goes_an_hour_after_it_finished_and_stays_listed_unavailable() {
        let profile = tempfile::tempdir().unwrap();
        let files = runtime_files(profile.path(), "rt");
        let events = ShellEvents::new("rt", 0);
        let (mut cursor, _) = events.begin(None);
        let incoming = incoming_root(profile.path(), "rt");
        std::fs::create_dir_all(&incoming).unwrap();
        std::fs::write(incoming.join("guid-user"), b"abc").unwrap();
        let agent_source = agent_file(profile.path(), "guid-agent", b"xyz");
        let user = files
            .began(
                "guid-user",
                None,
                "https://example.test/u",
                "u.txt",
                Actor::User,
                incoming.join("guid-user"),
            )
            .download_id;
        let agent = files
            .began(
                "guid-agent",
                None,
                "https://example.test/a",
                "a.txt",
                Actor::Agent,
                agent_source.clone(),
            )
            .download_id;
        let finished = completed(&files, "guid-user").finished_ms.unwrap();
        completed(&files, "guid-agent");
        let copy = downloads_root(profile.path()).join("rt").join(&user);
        let meta = copy.with_file_name(format!("{user}.json"));
        assert!(copy.is_file() && meta.is_file() && !incoming.join("guid-user").exists());
        assert!(!profile.path().join("downloads").join("rt").exists());
        files.expire_copies(Some(&events), finished + COPY_RETENTION_MS - 1);
        assert!(copy.is_file() && meta.is_file(), "kept for one hour");
        assert!(matches!(
            events.next(&mut cursor),
            crate::shell::events::Read::Waiting
        ));
        files.expire_copies(Some(&events), finished + COPY_RETENTION_MS);
        assert!(
            !copy.exists() && !meta.exists(),
            "the copy and its metadata go after one hour"
        );
        assert_eq!(files.content(&user), Err(DownloadError::NotFound));
        let expired = listed(&files, &user);
        assert!(!expired.available && expired.error.is_none());
        assert_eq!(next_update(&events, &mut cursor), expired);
        assert!(listed(&files, &agent).available);
        assert_eq!(files.content(&agent).unwrap().path, agent_source);
        assert_eq!(std::fs::read(&agent_source).unwrap(), b"xyz");
        files.expire_copies(Some(&events), finished + 2 * COPY_RETENTION_MS);
        assert!(matches!(
            events.next(&mut cursor),
            crate::shell::events::Read::Waiting
        ));
    }

    #[test]
    fn a_stopped_runtimes_copies_go_an_hour_after_they_finished_and_the_rest_with_its_directory() {
        let profile = tempfile::tempdir().unwrap();
        let profile = profile.path();
        let minute = 60 * 1000;
        let stopped = now_ms();
        let old = downloads_root(profile).join("old");
        std::fs::create_dir_all(&old).unwrap();
        write_marker(&old, stopped);
        for (id, started, finished) in [("early", 1, 50), ("late", 2, 10)] {
            let mut item = download(id, Actor::User, DownloadState::Completed, started);
            item.finished_ms = Some(stopped - finished * minute);
            std::fs::write(old.join(id), b"u").unwrap();
            retain(profile, "old", &item, &old.join(id));
        }
        let agent_path = agent_file(profile, "agent-guid", b"a");
        retain(
            profile,
            "old",
            &download("agent", Actor::Agent, DownloadState::Completed, 3),
            &agent_path,
        );
        let ids = |now: u64| {
            retained(profile, None, now)
                .into_iter()
                .map(|(_, meta)| meta.download.download_id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(stopped), ["early", "late", "agent"]);
        assert_eq!(
            expire_runtime_dir(&old, stopped + 10 * minute - 1),
            Some(stopped + 10 * minute)
        );
        assert!(old.join("early").exists());
        assert_eq!(
            expire_runtime_dir(&old, stopped + 10 * minute),
            Some(stopped + 50 * minute)
        );
        assert!(!old.join("early").exists() && !old.join("early.json").exists());
        assert_eq!(ids(stopped + 10 * minute), ["late", "agent"]);
        assert_eq!(
            ids(stopped + 50 * minute),
            ["agent"],
            "an expired copy is never listed, even before it is deleted"
        );
        assert_eq!(
            expire_runtime_dir(&old, stopped + 50 * minute),
            Some(stopped + 60 * minute)
        );
        assert!(!old.join("late").exists() && old.join("agent.json").exists());
        assert_eq!(expire_runtime_dir(&old, stopped + 60 * minute), None);
        assert!(!old.exists());
        assert!(agent_path.exists(), "the agent's file is never deleted");
    }

    #[test]
    fn stopping_a_runtime_deletes_its_unfinished_downloads_and_keeps_copies_until_they_expire() {
        let profile = tempfile::tempdir().unwrap();
        let files = runtime_files(profile.path(), "rt");
        let incoming = incoming_root(profile.path(), "rt");
        std::fs::create_dir_all(&incoming).unwrap();
        std::fs::write(incoming.join("partial"), b"p").unwrap();
        let staging = staging_root(profile.path(), "rt");
        std::fs::create_dir_all(staging.join("u")).unwrap();
        let source = agent_file(profile.path(), "guid", b"abc");
        let id = files
            .began(
                "guid",
                None,
                "https://example.test/f",
                "f",
                Actor::User,
                source,
            )
            .download_id;
        completed(&files, "guid");
        let copy = downloads_root(profile.path()).join("rt").join(&id);
        files.stop();
        assert!(!incoming.join("partial").exists());
        assert!(!staging.exists());
        assert!(
            copy.is_file(),
            "a finished copy outlives the runtime until it expires"
        );
        assert!(marker_ms(copy.parent().unwrap()).is_some());
    }

    #[test]
    fn the_privacy_probe_learns_at_once_when_a_user_copy_lands_and_goes() {
        use refact_privacy::builtin::user_files_present;
        let cache = tempfile::tempdir().unwrap();
        let profile = cache
            .path()
            .join("project_browser_profiles")
            .join("project");
        let files = runtime_files(&profile, "rt");
        let source = agent_file(&profile, "guid", b"abc");
        files.began(
            "guid",
            None,
            "https://example.test/f",
            "f",
            Actor::User,
            source,
        );
        assert!(!user_files_present(cache.path()));
        let finished = completed(&files, "guid").finished_ms.unwrap();
        assert!(
            user_files_present(cache.path()),
            "the probe learns about a new copy at once"
        );
        files.expire_copies(None, finished + COPY_RETENTION_MS);
        assert!(
            !user_files_present(cache.path()),
            "the probe learns about a deleted copy at once"
        );
    }
}
