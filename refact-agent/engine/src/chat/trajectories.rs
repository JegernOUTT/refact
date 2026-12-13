use axum::extract::Path as AxumPath;
use axum::extract::State;
use axum::http::{Response, StatusCode};
use hyper::Body;
use notify::{Config, RecommendedWatcher, RecursiveMode, Watcher};
use refact_chat_api::FrozenRequestPrefix;
use serde::de::{Deserializer as _, IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::fs;
use tokio::sync::{broadcast, Mutex as AMutex, Notify};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::app_state::AppState;
use crate::call_validation::{ChatContent, ChatMessage};
use crate::custom_error::ScratchError;
use crate::files_correction::get_project_dirs;
use crate::global_context::GlobalContext;
use crate::subchat::run_subchat_once;
use crate::worktrees::service::WorktreeService;
use crate::worktrees::types::WorktreeMeta;
use crate::yaml_configs::customization_registry::get_subagent_config;

use super::perf_diagnostics::{self, PerfComponent, PerfOutcome};
use refact_chat_api::{GoalLedgerEntry, GoalSnapshot, GoalStatus, PendingQuestionSet};

pub async fn atomic_write_file(tmp_path: &Path, dest_path: &Path) -> Result<(), String> {
    atomic_write_file_with_sync(tmp_path, dest_path, false).await
}

async fn atomic_write_file_with_sync(
    tmp_path: &Path,
    dest_path: &Path,
    sync_snapshot: bool,
) -> Result<(), String> {
    super::trajectory_archive::with_trajectory_mutation_lock(replace_canonical_trajectory(
        tmp_path,
        dest_path,
        sync_snapshot,
    ))
    .await
    .map(|_| ())
}

const OBSOLETE_INSTANT_PROMPT_RECEIPTS_KEY: &str = "instant_prompt_receipts";

async fn sync_trajectory_file(path: &Path) -> Result<(), String> {
    // Windows FlushFileBuffers needs write access even though sync doesn't change the bytes.
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .await
        .map_err(|error| error.to_string())?
        .sync_all()
        .await
        .map_err(|error| error.to_string())
}

async fn replace_canonical_trajectory(
    tmp: &Path,
    dest: &Path,
    sync_snapshot: bool,
) -> Result<(), String> {
    let _backing = lock_trajectory_backing(dest).await?;
    if sync_snapshot {
        sync_trajectory_file(tmp).await?;
    }
    atomic_write_file_coordinated(tmp, dest).await?;
    if sync_snapshot {
        crate::file_activity::sync_dir(dest.parent().ok_or("Missing trajectory parent")?).await?;
    }
    Ok(())
}

pub async fn lock_trajectory_backing(
    path: &Path,
) -> Result<super::persistence::SourceLock, String> {
    let path = path.with_extension("trajectory.lock");
    tokio::task::spawn_blocking(move || super::persistence::source_lock(&path))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|reason| format!("Trajectory backing is unavailable: {reason:?}"))
}

/// Revalidate the staged source bytes under the same lock used by all
/// cooperating writers. Keep the returned guard until publication completes.
pub(super) async fn lock_restore_backing_for_publication(
    path: &Path,
    staged: super::persistence::FilePin,
    expected: Option<&TrajectoryDiskPin>,
) -> Result<Option<super::persistence::SourceLock>, String> {
    let guard = wait_trajectory_backing(path).await?;
    if let Some(expected) = expected {
        if expected.path() != Some(path) || expected.refreshed().await != *expected {
            return Ok(None);
        }
    }
    let path = path.to_path_buf();
    let current = tokio::task::spawn_blocking(move || super::persistence::file_pin(&path))
        .await.map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;
    Ok((staged.is_some() && current == staged).then_some(guard))
}

/// Like `lock_trajectory_backing`, but rides out a save that briefly holds the backing.
pub(crate) async fn wait_trajectory_backing(
    path: &Path,
) -> Result<super::persistence::SourceLock, String> {
    use refact_runtime_api::event_bus::payload::ChatPersistenceFailure;
    let lock = path.with_extension("trajectory.lock");
    for delay_ms in [10, 20, 40, 80, 160, 320, 640] {
        let attempt = lock.clone();
        match tokio::task::spawn_blocking(move || super::persistence::source_lock(&attempt))
            .await
            .map_err(|error| error.to_string())?
        {
            Ok(guard) => return Ok(guard),
            Err(ChatPersistenceFailure::SourceBusy) => {
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await
            }
            Err(reason) => return Err(format!("Trajectory backing is unavailable: {reason:?}")),
        }
    }
    lock_trajectory_backing(path).await
}

async fn atomic_write_file_coordinated(tmp_path: &Path, dest_path: &Path) -> Result<(), String> {
    let tmp_path = tmp_path.to_owned();
    let dest_path = dest_path.to_owned();
    tokio::task::spawn_blocking(move || {
        #[cfg(windows)]
        match std::fs::symlink_metadata(&dest_path) {
            Ok(metadata)
                if !metadata.is_file()
                    || crate::python_tool::run_output::is_reparse_point(&metadata) =>
            {
                return Err(format!(
                    "Destination is not a regular file: {}",
                    dest_path.display()
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("Failed to inspect destination file: {error}")),
        }
        super::persistence::replace_file(&tmp_path, &dest_path).map_err(|error| error.to_string())
    })
    .await
    .map_err(|error| error.to_string())?
}

fn unique_trajectory_tmp_path(file_path: &Path) -> PathBuf {
    let random = Uuid::new_v4().simple().to_string();
    file_path.with_extension(format!("json.tmp.{}", &random[..8]))
}

async fn atomic_write_json_with_tmp_path(
    path: &Path,
    tmp_path: &Path,
    json_result: Result<String, String>,
    write_error_prefix: Option<&str>,
    self_write_source: Option<TrajectorySourceIdentity>,
) -> Result<(), String> {
    atomic_write_json_with_tmp_path_sync(
        path,
        tmp_path,
        json_result,
        write_error_prefix,
        self_write_source,
        false,
    )
    .await
}

async fn atomic_write_json_with_tmp_path_sync(
    path: &Path,
    tmp_path: &Path,
    json_result: Result<String, String>,
    write_error_prefix: Option<&str>,
    self_write_source: Option<TrajectorySourceIdentity>,
    sync_snapshot: bool,
) -> Result<(), String> {
    let write_result = async {
        let json = json_result?;
        fs::write(tmp_path, &json).await.map_err(|error| {
            write_error_prefix
                .map(|prefix| format!("{}: {}", prefix, error))
                .unwrap_or_else(|| error.to_string())
        })?;
        Ok(TrajectoryPrettyWrite {
            byte_len: json.len() as u64,
            content_hash: md5::compute(&json).0,
            source_sha256: trajectory_index::source_sha256(json.as_bytes()),
        })
    }
    .await;
    atomic_finish_trajectory_write(
        path,
        tmp_path,
        write_result,
        self_write_source,
        sync_snapshot,
    )
    .await
}

struct TrajectoryPrettyWrite {
    byte_len: u64,
    content_hash: [u8; 16],
    source_sha256: [u8; 32],
}

struct TrajectoryPrettyWriter {
    inner: std::io::BufWriter<std::fs::File>,
    context: md5::Context,
    sha256: sha2::Sha256,
    byte_len: u64,
}

impl std::io::Write for TrajectoryPrettyWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.context.consume(&buf[..written]);
        sha2::Digest::update(&mut self.sha256, &buf[..written]);
        self.byte_len += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

impl TrajectoryPrettyWriter {
    fn finish(mut self) -> Result<TrajectoryPrettyWrite, String> {
        use std::io::Write;
        self.inner
            .flush()
            .map_err(|error| format!("Failed to write trajectory: {}", error))?;
        Ok(TrajectoryPrettyWrite {
            byte_len: self.byte_len,
            content_hash: self.context.compute().0,
            source_sha256: sha2::Digest::finalize(self.sha256).into(),
        })
    }
}

/// Byte-identical to `serde_json::to_string_pretty` (same `PrettyFormatter`), without
/// materialising the whole document as a `String` first. The pretty on-disk layout is a hard
/// product constraint; `pretty_output_bytes_are_unchanged` pins it.
fn write_pretty_json_to_tmp_file(
    tmp_path: &Path,
    value: &serde_json::Value,
) -> Result<TrajectoryPrettyWrite, String> {
    let file = std::fs::File::create(tmp_path)
        .map_err(|error| format!("Failed to write trajectory: {}", error))?;
    let mut writer = TrajectoryPrettyWriter {
        inner: std::io::BufWriter::new(file),
        context: md5::Context::new(),
        sha256: <sha2::Sha256 as sha2::Digest>::new(),
        byte_len: 0,
    };
    serde_json::to_writer_pretty(&mut writer, value)
        .map_err(|error| format!("Failed to serialize trajectory: {}", error))?;
    writer.finish()
}

async fn atomic_finish_trajectory_write(
    path: &Path,
    tmp_path: &Path,
    write_result: Result<TrajectoryPrettyWrite, String>,
    self_write_source: Option<TrajectorySourceIdentity>,
    sync_snapshot: bool,
) -> Result<(), String> {
    let result = async {
        let write = write_result?;
        let self_write = match self_write_source {
            Some(source) if trajectory_watcher_self_write_rollout_enabled() => {
                register_trajectory_self_write(path, source, write.byte_len, write.content_hash)
                    .await
            }
            _ => None,
        };
        if let Err(error) = atomic_write_file_with_sync(tmp_path, path, sync_snapshot).await {
            discard_trajectory_self_write(self_write);
            return Err(error);
        }
        complete_trajectory_self_write(self_write).await;
        Ok(())
    }
    .await;
    if result.is_err() {
        let _ = fs::remove_file(tmp_path).await;
    }
    result
}

use super::config::timeouts;
use super::session::has_displayable_assistant_content;
use super::trajectory_index;
use super::types::{
    ChatOwnerId, ChatSession, ExternalReloadPending, GoalSnapshotBudgetExt, SessionState, TaskMeta,
    ThreadParams, TrajectorySourceIdentity, TrajectorySourceIdentitySessionExt,
};
use super::SessionsMap;

const TITLE_GENERATION_SUBAGENT_ID: &str = "title_generation";
pub const TRAJECTORY_WATCHER_SELF_WRITE_ENV: &str = "REFACT_TRAJECTORY_WATCHER_SELF_WRITE";
const TRAJECTORY_FLUSH_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(test)]
const TITLE_GENERATION_LLM_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);
#[cfg(not(test))]
const TITLE_GENERATION_LLM_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Chats whose title generation waits for the provider's answer instead of the short test
/// deadline: a test that serves the title request needs it to arrive whatever the machine load.
#[cfg(test)]
pub(crate) static TITLE_GENERATION_WAITS_FOR_PROVIDER: StdMutex<Vec<String>> =
    StdMutex::new(Vec::new());

/// How long such a chat waits for the provider: a diagnostic bound, far above what a loaded
/// machine needs, so a connected but stalled provider still fails the test.
#[cfg(test)]
pub(crate) const TITLE_GENERATION_PROVIDER_BOUND: std::time::Duration =
    std::time::Duration::from_secs(120);

fn title_generation_timeout(chat_id: &str) -> std::time::Duration {
    #[cfg(test)]
    if TITLE_GENERATION_WAITS_FOR_PROVIDER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .any(|id| id == chat_id)
    {
        return TITLE_GENERATION_PROVIDER_BOUND;
    }
    let _ = chat_id;
    TITLE_GENERATION_LLM_TIMEOUT
}
const TRAJECTORY_META_TITLE_MAX_CHARS: usize = 120;

pub const TRAJECTORY_LABEL_MAX_CHARS: usize = TRAJECTORY_META_TITLE_MAX_CHARS;

pub use refact_chat_history::trajectory_event::TrajectoryEvent;

pub fn trajectory_watcher_self_write_rollout_enabled() -> bool {
    trajectory_watcher_self_write_rollout_enabled_for(
        std::env::var(TRAJECTORY_WATCHER_SELF_WRITE_ENV)
            .ok()
            .as_deref()
            .or_else(|| {
                crate::runtime_settings::current()
                    .trajectory_watcher_self_write_enabled
                    .then_some("1")
            }),
    )
}

pub(crate) fn trajectory_watcher_self_write_rollout_enabled_for(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        let value = value.trim();
        value == "1"
            || value.eq_ignore_ascii_case("true")
            || value.eq_ignore_ascii_case("yes")
            || value.eq_ignore_ascii_case("on")
    })
}

const TRAJECTORY_SELF_WRITE_TTL: Duration = Duration::from_secs(10);
const TRAJECTORY_SELF_WRITE_MAX_RECORDS: usize = 512;

#[derive(Clone, Debug, PartialEq, Eq)]
struct TrajectoryWriteFingerprint {
    file_len: u64,
    file_modified_unix_ms: i64,
    content_hash: [u8; 16],
}

#[derive(Clone)]
struct TrajectorySelfWriteHandle {
    key: (PathBuf, TrajectorySourceIdentity),
    nonce: Uuid,
    byte_len: u64,
    content_hash: [u8; 16],
}

struct TrajectorySelfWriteRecord {
    nonce: Uuid,
    created_at: Instant,
    fingerprint: Option<TrajectoryWriteFingerprint>,
}

type TrajectorySelfWriteRegistry = std::collections::HashMap<
    (PathBuf, TrajectorySourceIdentity),
    std::collections::VecDeque<TrajectorySelfWriteRecord>,
>;

fn trajectory_self_writes() -> &'static StdMutex<TrajectorySelfWriteRegistry> {
    static WRITES: OnceLock<StdMutex<TrajectorySelfWriteRegistry>> = OnceLock::new();
    WRITES.get_or_init(|| StdMutex::new(std::collections::HashMap::new()))
}

fn watcher_trajectory_source(source: &TrajectorySourceIdentity) -> TrajectorySourceIdentity {
    match source {
        TrajectorySourceIdentity::Task {
            task_id,
            role,
            agent_id,
            ..
        } => TrajectorySourceIdentity::task(
            task_id.clone(),
            role.clone(),
            agent_id.clone(),
            None,
            None,
        ),
        source => source.clone(),
    }
}

fn prune_trajectory_self_writes(registry: &mut TrajectorySelfWriteRegistry, now: Instant) {
    registry.retain(|_, records| {
        records.retain(|record| now.duration_since(record.created_at) < TRAJECTORY_SELF_WRITE_TTL);
        !records.is_empty()
    });
    while registry
        .values()
        .map(|records| records.len())
        .sum::<usize>()
        > TRAJECTORY_SELF_WRITE_MAX_RECORDS
    {
        let oldest = registry
            .iter()
            .filter_map(|(key, records)| {
                records
                    .front()
                    .map(|record| (key.clone(), record.created_at))
            })
            .min_by_key(|(_, created_at)| *created_at);
        let Some((key, _)) = oldest else {
            break;
        };
        if let Some(records) = registry.get_mut(&key) {
            records.pop_front();
            if records.is_empty() {
                registry.remove(&key);
            }
        }
    }
}

async fn canonical_trajectory_write_path(path: &Path) -> Option<PathBuf> {
    let parent = path.parent()?;
    let file_name = path.file_name()?;
    let parent = fs::canonicalize(parent).await.ok()?;
    Some(dunce::simplified(&parent).join(file_name))
}

/// Per-path self-write content-read counters, used only by tests. Keyed by path for the same
/// reason as the metadata-read counters below: the reads happen on detached writer and watcher
/// tasks, where a task-local scope would never observe them.
#[cfg(test)]
fn test_trajectory_self_write_read_counters(
) -> &'static StdMutex<std::collections::HashMap<PathBuf, Weak<AtomicUsize>>> {
    static COUNTERS: OnceLock<StdMutex<std::collections::HashMap<PathBuf, Weak<AtomicUsize>>>> =
        OnceLock::new();
    COUNTERS.get_or_init(|| StdMutex::new(std::collections::HashMap::new()))
}

#[cfg(test)]
fn count_test_trajectory_self_write_reads(path: &Path) -> Arc<AtomicUsize> {
    let reads = Arc::new(AtomicUsize::new(0));
    let mut counters = test_trajectory_self_write_read_counters()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    counters.retain(|_, counter| counter.strong_count() > 0);
    counters.insert(trajectory_metadata_cache_key(path), Arc::downgrade(&reads));
    reads
}

/// Where whole-file hashes for watcher self-write matching and index refreshes ran, for tests:
/// (what was hashed, path, thread).
#[cfg(test)]
type HashThreads = std::sync::Mutex<Vec<(&'static str, PathBuf, std::thread::ThreadId)>>;

#[cfg(test)]
fn test_hash_threads() -> &'static HashThreads {
    static THREADS: std::sync::OnceLock<HashThreads> = std::sync::OnceLock::new();
    THREADS.get_or_init(Default::default)
}

#[cfg(test)]
fn note_hash_thread_for_test(what: &'static str, path: &Path) {
    test_hash_threads()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push((what, path.to_path_buf(), std::thread::current().id()));
}

#[cfg(test)]
fn hash_threads_for_test(what: &str, path: &Path) -> Vec<std::thread::ThreadId> {
    test_hash_threads()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .filter(|(hashed, hashed_path, _)| *hashed == what && hashed_path == path)
        .map(|(_, _, thread)| *thread)
        .collect()
}

/// The only place the self-write machinery reads trajectory bytes back off disk, and it sits on
/// the watcher side: the write path fingerprints from the hash streamed while writing. Blocking:
/// it runs on the blocking pool.
fn read_trajectory_file_for_fingerprint(path: &Path) -> Option<Vec<u8>> {
    #[cfg(test)]
    if let Some(reads) = test_trajectory_self_write_read_counters()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&trajectory_metadata_cache_key(path))
        .and_then(Weak::upgrade)
    {
        reads.fetch_add(1, Ordering::Relaxed);
    }
    std::fs::read(path).ok()
}

/// The fingerprint of the file at `path`, to match against self-write `candidates`: read and
/// hashed once for all of them, on the blocking pool. `None` when no candidate has the file's
/// length and modification time (the file is then not read), or when it changed while read.
fn observe_trajectory_file_for_fingerprints(
    path: &Path,
    candidates: &[TrajectoryWriteFingerprint],
) -> Option<TrajectoryWriteFingerprint> {
    let regular = |path: &Path| {
        std::fs::symlink_metadata(path)
            .ok()
            .filter(|metadata| metadata.is_file() && !metadata.file_type().is_symlink())
    };
    let modified_ms = |metadata: &std::fs::Metadata| {
        metadata
            .modified()
            .ok()
            .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
            .and_then(|duration| i64::try_from(duration.as_millis()).ok())
    };
    let before = regular(path)?;
    let before_modified = modified_ms(&before)?;
    if !candidates.iter().any(|candidate| {
        candidate.file_len == before.len() && candidate.file_modified_unix_ms == before_modified
    }) {
        return None;
    }
    let content = read_trajectory_file_for_fingerprint(path)?;
    #[cfg(test)]
    note_hash_thread_for_test("fingerprint", path);
    let content_hash = md5::compute(&content).0;
    let after = regular(path)?;
    (after.len() == before.len()
        && modified_ms(&after) == Some(before_modified)
        && content.len() as u64 == after.len())
    .then_some(TrajectoryWriteFingerprint {
        file_len: before.len(),
        file_modified_unix_ms: before_modified,
        content_hash,
    })
}

async fn register_trajectory_self_write(
    path: &Path,
    source: TrajectorySourceIdentity,
    byte_len: u64,
    content_hash: [u8; 16],
) -> Option<TrajectorySelfWriteHandle> {
    let key = (
        canonical_trajectory_write_path(path).await?,
        watcher_trajectory_source(&source),
    );
    let nonce = Uuid::new_v4();
    let mut registry = trajectory_self_writes()
        .lock()
        .expect("trajectory self-write registry poisoned");
    prune_trajectory_self_writes(&mut registry, Instant::now());
    registry
        .entry(key.clone())
        .or_default()
        .push_back(TrajectorySelfWriteRecord {
            nonce,
            created_at: Instant::now(),
            fingerprint: None,
        });
    prune_trajectory_self_writes(&mut registry, Instant::now());
    Some(TrajectorySelfWriteHandle {
        key,
        nonce,
        byte_len,
        content_hash,
    })
}

fn discard_trajectory_self_write(handle: Option<TrajectorySelfWriteHandle>) {
    let Some(handle) = handle else {
        return;
    };
    let mut registry = trajectory_self_writes()
        .lock()
        .expect("trajectory self-write registry poisoned");
    if let Some(records) = registry.get_mut(&handle.key) {
        records.retain(|record| record.nonce != handle.nonce);
        if records.is_empty() {
            registry.remove(&handle.key);
        }
    }
}

/// Stamps the renamed file with a single `stat`. The content hash was computed once while the
/// bytes streamed to the temp file, so nothing has to be read back here; a size that disagrees
/// with what we wrote means somebody replaced the file already, and that record is dropped rather
/// than left able to suppress their change.
async fn complete_trajectory_self_write(handle: Option<TrajectorySelfWriteHandle>) {
    let Some(handle) = handle else {
        return;
    };
    let fingerprint = trajectory_file_stamp(&handle.key.0)
        .await
        .filter(|stamp| stamp.len == handle.byte_len)
        .map(|stamp| TrajectoryWriteFingerprint {
            file_len: stamp.len,
            file_modified_unix_ms: (stamp.modified_unix_nanos / 1_000_000)
                .try_into()
                .unwrap_or(i64::MAX),
            content_hash: handle.content_hash,
        });
    let mut registry = trajectory_self_writes()
        .lock()
        .expect("trajectory self-write registry poisoned");
    prune_trajectory_self_writes(&mut registry, Instant::now());
    let Some(records) = registry.get_mut(&handle.key) else {
        return;
    };
    match fingerprint {
        Some(fingerprint) => {
            if let Some(record) = records
                .iter_mut()
                .find(|record| record.nonce == handle.nonce)
            {
                record.fingerprint = Some(fingerprint);
            }
        }
        None => records.retain(|record| record.nonce != handle.nonce),
    }
    if records.is_empty() {
        registry.remove(&handle.key);
    }
}

async fn consume_trajectory_self_write(path: &Path, source: &TrajectorySourceIdentity) -> bool {
    let Some(path) = canonical_trajectory_write_path(path).await else {
        return false;
    };
    let key = (path, watcher_trajectory_source(source));
    let fingerprints = {
        let mut registry = trajectory_self_writes()
            .lock()
            .expect("trajectory self-write registry poisoned");
        prune_trajectory_self_writes(&mut registry, Instant::now());
        registry
            .get(&key)
            .map(|records| {
                records
                    .iter()
                    .filter_map(|record| record.fingerprint.clone())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };
    if fingerprints.is_empty() {
        return false;
    }
    let observed = {
        let (path, candidates) = (key.0.clone(), fingerprints.clone());
        tokio::task::spawn_blocking(move || {
            observe_trajectory_file_for_fingerprints(&path, &candidates)
        })
        .await
        .ok()
        .flatten()
    };
    let matched = observed.and_then(|observed| {
        fingerprints
            .iter()
            .position(|fingerprint| *fingerprint == observed)
    });
    let Some(matched) = matched else {
        return false;
    };
    let mut registry = trajectory_self_writes()
        .lock()
        .expect("trajectory self-write registry poisoned");
    prune_trajectory_self_writes(&mut registry, Instant::now());
    let Some(records) = registry.get_mut(&key) else {
        return false;
    };
    if let Some(position) = records
        .iter()
        .position(|record| record.fingerprint.as_ref() == fingerprints.get(matched))
    {
        records.remove(position);
        if records.is_empty() {
            registry.remove(&key);
        }
        true
    } else {
        false
    }
}

fn clear_trajectory_self_writes(watched_roots: &[PathBuf]) {
    let mut registry = trajectory_self_writes()
        .lock()
        .expect("trajectory self-write registry poisoned");
    prune_trajectory_self_writes(&mut registry, Instant::now());
    registry.retain(|(path, _), _| !watched_roots.iter().any(|root| path.starts_with(root)));
}

struct TrajectorySelfWriteScope {
    watched_roots: Vec<PathBuf>,
}

impl Drop for TrajectorySelfWriteScope {
    fn drop(&mut self) {
        clear_trajectory_self_writes(&self.watched_roots);
    }
}

#[cfg(test)]
fn clear_all_trajectory_self_writes() {
    trajectory_self_writes()
        .lock()
        .expect("trajectory self-write registry poisoned")
        .clear();
}

async fn get_session_runtime_for_trajectory_source(
    sessions: &SessionsMap,
    chat_id: &str,
    source: &TrajectorySourceIdentity,
) -> (String, Option<String>, Option<WorktreeMeta>) {
    let session_arc = sessions.read().await.get(chat_id).cloned();
    match session_arc {
        Some(arc) => {
            let session = arc.lock().await;
            if !source.emits_generic_event() || !source.matches_session(&session) {
                return (SessionState::Idle.to_string(), None, None);
            }
            (
                session.runtime.state.to_string(),
                session.runtime.error.clone(),
                session.thread.worktree.clone(),
            )
        }
        None => (SessionState::Idle.to_string(), None, None),
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TrajectoryMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persistence_pending: Option<bool>,
    pub id: String,
    pub title: String,
    pub created_at: String,
    pub updated_at: String,
    pub model: String,
    pub mode: String,
    pub message_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub authors: Vec<refact_chat_api::ChatAuthor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub card_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root_chat_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorktreeMeta>,
    #[serde(default)]
    pub total_lines_added: i64,
    #[serde(default)]
    pub total_lines_removed: i64,
    #[serde(default)]
    pub tasks_total: i32,
    #[serde(default)]
    pub tasks_done: i32,
    #[serde(default)]
    pub tasks_failed: i32,
    #[serde(default)]
    pub total_prompt_tokens: u64,
    #[serde(default)]
    pub total_completion_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
    #[serde(default)]
    pub total_cache_read_tokens: u64,
    #[serde(default)]
    pub total_cache_creation_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_cost_usd: Option<f64>,
    /// The chat's project-unique alias, such as `fern-27`; it never changes once assigned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    #[serde(skip)]
    pub(crate) source: TrajectorySourceIdentity,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TrajectoryData {
    pub id: String,
    pub title: String,
    pub created_at: String,
    pub updated_at: String,
    pub model: String,
    pub mode: String,
    pub tool_use: String,
    pub messages: Vec<serde_json::Value>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

#[cfg(test)]
#[derive(Debug, Deserialize)]
pub(crate) struct TrajectoryListData {
    pub(crate) mode: Option<String>,
    #[serde(flatten)]
    pub(crate) extra: serde_json::Map<String, serde_json::Value>,
}

pub(crate) struct TrajectoryListCandidate {
    pub(crate) id: String,
    pub(crate) updated_at: String,
    pub(crate) path: PathBuf,
    pub(crate) indexed_meta: Option<TrajectoryMeta>,
    pub(crate) indexed_file_len: Option<u64>,
    pub(crate) indexed_file_modified_unix_ms: Option<i64>,
}

fn trajectory_list_main_link_type(link_type: Option<&str>) -> bool {
    matches!(link_type, Some("handoff" | "mode_transition" | "branch"))
}

pub fn trajectory_event_is_displayable_chat(event: &TrajectoryEvent) -> bool {
    if matches!(
        event.mode.as_deref(),
        Some("task_agent" | "task_planner" | "buddy")
    ) {
        return false;
    }
    if is_internal_trace_link_type(event.link_type.as_deref()) {
        return false;
    }
    if (event.link_type.is_some() || event.parent_id.is_some())
        && !trajectory_list_main_link_type(event.link_type.as_deref())
    {
        return false;
    }

    true
}

#[cfg(test)]
pub(crate) fn trajectory_list_data_is_displayable_chat(data: &TrajectoryListData) -> bool {
    trajectory_metadata_is_displayable_chat(data.mode.as_deref(), &data.extra)
}

pub(crate) fn trajectory_metadata_is_displayable_chat(
    mode: Option<&str>,
    extra: &serde_json::Map<String, serde_json::Value>,
) -> bool {
    if extra.get("buddy_meta").is_some_and(|v| !v.is_null()) {
        return false;
    }
    if matches!(mode, Some("task_agent" | "task_planner")) {
        return false;
    }

    let parent_id = extra.get("parent_id").and_then(|v| v.as_str());
    let link_type = extra.get("link_type").and_then(|v| v.as_str());
    if is_internal_trace_link_type(link_type) {
        return false;
    }
    if (link_type.is_some() || parent_id.is_some()) && !trajectory_list_main_link_type(link_type) {
        return false;
    }

    true
}

#[derive(Clone)]
pub struct LoadedTrajectory {
    pub(super) persistence: Option<refact_chat_history::trajectory_snapshot::SnapshotPersistence>,
    pub(super) source_pin: super::persistence::FilePin,
    pub recovery: Option<refact_core::recovery::RecoveryRecord>,
    pub source_path: PathBuf,
    pub(crate) initial_planner_creation: bool,
    pub transition_inactive: bool,
    pub messages: Vec<ChatMessage>,
    pub thread: ThreadParams,
    pub goal: Option<GoalSnapshot>,
    pub goal_ledger: Vec<GoalLedgerEntry>,
    pub goal_verification_blocked_until_ms: Option<u64>,
    pub pending_questions: Vec<PendingQuestionSet>,
    pub native_decision_receipts: Vec<serde_json::Value>,
    pub pending_browser_decision: Option<super::browser_decisions::PendingBrowserDecisionSnapshot>,
    pub created_at: String,
    pub updated_at: String,
    pub wake_up_at: Option<chrono::DateTime<chrono::Utc>>,
    pub waiting_for_card_ids: Vec<String>,
    pub pending_deliveries: Vec<refact_core::chat_types::PendingDelivery>,
    pub dropped_deliveries: Vec<refact_core::chat_types::DeliveryStatusRecord>,
    pub auto_approve_editing_tools_present: bool,
    pub auto_approve_dangerous_commands_present: bool,
    pub transition_identity_repaired: bool,
    pub admission_scope: Option<refact_chat_api::AdmissionScope>,
    pub empty_prompt_governance: Option<refact_chat_api::EmptyPromptGovernance>,
}

#[derive(Clone)]
pub(crate) struct TrajectoryRepairPatch {
    pub chat_id: String,
    pub source_path: PathBuf,
    pub created_at: String,
    pub frozen_request_prefix: Option<FrozenRequestPrefix>,
    pub auto_approve_editing_tools: bool,
    pub auto_approve_dangerous_commands: bool,
}

impl LoadedTrajectory {
    pub fn bind_resumed_session(&self, session: &mut ChatSession) {
        session.persistence_binding = Some((self.source_path.clone(), self.source_pin));
        if let Some(metadata) = &self.persistence {
            session.trajectory_version = metadata.version;
            session.trajectory_committed_version = metadata.version;
        }
        session.merge_dropped_deliveries(self.dropped_deliveries.clone());
        for delivery in &self.pending_deliveries {
            if !session.knows_delivery_id(&delivery.id) {
                session.record_dropped_delivery(
                    delivery.id.clone(),
                    refact_core::chat_types::DeliveryStatus::Unknown,
                );
            }
        }
    }

    pub fn from_live(session: &ChatSession) -> Self {
        Self {
            persistence: None,
            source_pin: None,
            recovery: session.runtime.recovery.clone(),
            source_path: session
                .persistence_binding
                .as_ref()
                .map(|binding| binding.0.clone())
                .unwrap_or_default(),
            initial_planner_creation: false,
            transition_inactive: false,
            messages: session.messages.clone(),
            thread: session.thread.clone(),
            goal: session.goal.clone(),
            goal_ledger: session.goal_ledger.clone(),
            goal_verification_blocked_until_ms: session.goal_verification_blocked_until_ms,
            pending_questions: session.pending_questions.clone(),
            native_decision_receipts: session.native_decision_receipts.clone(),
            pending_browser_decision: None,
            created_at: session.created_at.clone(),
            updated_at: session.trajectory_version.to_string(),
            wake_up_at: session.wake_up_at,
            waiting_for_card_ids: session.waiting_for_card_ids.clone(),
            pending_deliveries: session.pending_deliveries_for_snapshot(),
            dropped_deliveries: session.dropped_deliveries_for_snapshot(),
            auto_approve_editing_tools_present: true,
            auto_approve_dangerous_commands_present: true,
            transition_identity_repaired: false,
            admission_scope: session
                .admission_scope
                .as_ref()
                .map(crate::yaml_configs::mode_scope::ModeScope::to_admission),
            empty_prompt_governance: session.empty_prompt_governance.clone(),
        }
    }

    pub(crate) fn repair_patch(&self) -> TrajectoryRepairPatch {
        TrajectoryRepairPatch {
            chat_id: self.thread.id.clone(),
            source_path: self.source_path.clone(),
            created_at: self.created_at.clone(),
            frozen_request_prefix: self.thread.frozen_request_prefix.clone(),
            auto_approve_editing_tools: self.thread.auto_approve_editing_tools,
            auto_approve_dangerous_commands: self.thread.auto_approve_dangerous_commands,
        }
    }
}

pub use refact_chat_history::trajectory_snapshot::TrajectorySnapshot;

pub(super) fn interrupted_draft_view(draft: &ChatMessage) -> Option<ChatMessage> {
    let refact_core::chat_types::ChatContent::SimpleText(text) = &draft.content else {
        return None;
    };
    if text.is_empty() {
        return None;
    }
    let mut end = text.len().min(64 * 1024);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut interrupted = ChatMessage::new("assistant".into(), text[..end].to_owned());
    interrupted.message_id = draft.message_id.clone();
    interrupted.finish_reason = Some("interrupted".into());
    interrupted
        .extra
        .insert("_ui_only".into(), serde_json::Value::Bool(true));
    Some(interrupted)
}

pub(super) fn retain_in_snapshot(message: &ChatMessage) -> bool {
    message.role != "assistant" || has_displayable_assistant_content(message)
}

pub fn trajectory_snapshot_from_session(session: &ChatSession) -> TrajectorySnapshot {
    trajectory_snapshot_with(session, &session.thread, &session.messages)
}

/// The snapshot `session` would save with `thread` and `messages` in place of its own.
pub(crate) fn trajectory_snapshot_with(
    session: &ChatSession,
    thread: &ThreadParams,
    messages: &[ChatMessage],
) -> TrajectorySnapshot {
    let span = perf_diagnostics::span(
        PerfComponent::TrajectorySnapshot,
        Some(&session.chat_id),
        None,
    );
    let messages = messages
        .iter()
        .filter(|message| retain_in_snapshot(message))
        .cloned()
        .collect();

    let mut snapshot = TrajectorySnapshot::from_thread_parts(
        session.chat_id.clone(),
        thread,
        messages,
        session.created_at.clone(),
        session.trajectory_version,
    );
    snapshot.recovery = session.runtime.recovery.clone();
    snapshot.wake_up_at = session.wake_up_at;
    snapshot.waiting_for_card_ids = session.waiting_for_card_ids.clone();
    snapshot.goal = session.goal.clone();
    snapshot.goal_ledger = session.goal_ledger.clone();
    snapshot.goal_verification_blocked_until_ms = session.goal_verification_blocked_until_ms;
    snapshot.pending_questions = session.pending_questions.clone();
    snapshot.native_decision_receipts = session.native_decision_receipts.clone();
    snapshot.pending_browser_decision = session.pending_browser_message.as_ref().map(|pending| {
        super::browser_decisions::snapshot_pending_browser_decision(
            pending,
            session
                .thread
                .browser_meta
                .as_ref()
                .and_then(|meta| meta.browser_runtime_id.clone()),
        )
    });
    snapshot.pending_deliveries = session.pending_deliveries_for_snapshot();
    snapshot.dropped_deliveries = session.dropped_deliveries_for_snapshot();
    snapshot.admission_scope = session
        .admission_scope
        .as_ref()
        .map(crate::yaml_configs::mode_scope::ModeScope::to_admission);
    snapshot.empty_prompt_governance = session.empty_prompt_governance.clone();
    span.finish(
        PerfOutcome::Success,
        None,
        Some(snapshot.messages.len() as u64),
        Some(session.trajectory_version),
        Some(session.command_queue.len() as u64),
    );
    snapshot
}

fn clamp_goal_snapshot_for_load(mut goal: GoalSnapshot) -> GoalSnapshot {
    goal.budget = goal.budget.migrate_legacy_default_hard_limits();
    if let Some(max_turns) = goal
        .budget
        .max_turns
        .filter(|limit| goal.budget.supervised && *limit > 0)
    {
        goal.progress.turns_used = goal.progress.turns_used.min(max_turns);
    }
    if let Some(max_tokens) = goal
        .budget
        .max_tokens
        .filter(|limit| goal.budget.supervised && *limit > 0)
    {
        goal.progress.tokens_used = goal.progress.tokens_used.min(max_tokens);
    }
    if let Some(no_progress_turns) = goal
        .budget
        .no_progress_turns
        .filter(|limit| goal.budget.supervised && *limit > 0)
    {
        goal.progress.no_progress_turns = goal.progress.no_progress_turns.min(no_progress_turns);
    }
    if goal.status == GoalStatus::Verifying {
        goal.status = if goal.active {
            GoalStatus::Active
        } else {
            GoalStatus::Paused
        };
    }
    if matches!(
        goal.status,
        GoalStatus::BudgetExhausted | GoalStatus::NoProgress
    ) && goal
        .goal_budget_exhaustion_status_at(epoch_ms_now())
        .is_none()
        && (!goal.budget.supervised || !goal_budget_has_hard_limits_for_load(&goal.budget))
    {
        goal.status = if goal.active {
            GoalStatus::Active
        } else {
            GoalStatus::Paused
        };
    }
    goal
}

fn goal_budget_has_hard_limits_for_load(budget: &refact_chat_api::GoalBudget) -> bool {
    budget.max_turns.is_some_and(|limit| limit > 0)
        || budget.max_minutes.is_some_and(|limit| limit > 0)
        || budget.max_tokens.is_some_and(|limit| limit > 0)
        || budget.max_cost_cents.is_some_and(|limit| limit > 0)
        || budget.no_progress_turns.is_some_and(|limit| limit > 0)
}

fn epoch_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// Mode defaults from the chat's own scope, resolved without waiting; a chat whose scope cannot
/// be known now keeps its thread unchanged.
pub async fn apply_mode_defaults_to_thread(
    gcx: Arc<GlobalContext>,
    thread: &mut ThreadParams,
    auto_approve_editing_present: bool,
    auto_approve_dangerous_present: bool,
) {
    let Some(scope) = crate::yaml_configs::mode_scope::chat_mode_scope(&gcx, thread) else {
        return;
    };
    apply_mode_defaults_in_scope(
        gcx,
        &scope,
        thread,
        auto_approve_editing_present,
        auto_approve_dangerous_present,
    )
    .await;
}

/// Mode defaults resolved in `scope`, for a caller that knows the chat's scope.
pub(crate) async fn apply_mode_defaults_in_scope(
    gcx: Arc<GlobalContext>,
    scope: &crate::yaml_configs::mode_scope::ModeScope,
    thread: &mut ThreadParams,
    auto_approve_editing_present: bool,
    auto_approve_dangerous_present: bool,
) {
    if auto_approve_editing_present && auto_approve_dangerous_present {
        return;
    }
    if let Some(mode_config) =
        crate::yaml_configs::mode_scope::committed_mode_config(&gcx, scope, &thread.mode, None)
            .await
    {
        let defaults = &mode_config.thread_defaults;
        if !auto_approve_editing_present {
            if let Some(v) = defaults.auto_approve_editing_tools {
                thread.auto_approve_editing_tools = v;
            }
        }
        if !auto_approve_dangerous_present {
            if let Some(v) = defaults.auto_approve_dangerous_commands {
                thread.auto_approve_dangerous_commands = v;
            }
        }
    }
}

pub async fn get_trajectories_dir(gcx: Arc<GlobalContext>) -> Result<PathBuf, String> {
    let project_dirs = get_project_dirs(gcx).await;
    let workspace_root = project_dirs.first().ok_or("No workspace folder found")?;
    Ok(workspace_root.join(".refact").join("trajectories"))
}

pub async fn get_global_trajectories_dir(gcx: Arc<GlobalContext>) -> PathBuf {
    let app = AppState::from_gcx(gcx).await;
    let config_dir = app.paths.config_dir.clone();
    config_dir.join("trajectories")
}

async fn normal_chat_trajectories_dir(
    gcx: Arc<GlobalContext>,
    link_type: Option<&str>,
) -> Result<PathBuf, String> {
    match get_trajectories_dir(gcx.clone()).await {
        Err(_) if !is_internal_trace_link_type(link_type) => {
            Ok(get_global_trajectories_dir(gcx).await)
        }
        workspace => workspace,
    }
}

pub const INTERNAL_TRACE_LINK_PREFIX: &str = "internal:";
pub const UNATTRIBUTED_TRACES_DIR: &str = "internal";
const PRUNE_THROTTLE_MAX_ENTRIES: usize = 256;

#[derive(Default)]
struct PruneThrottle {
    entries: std::collections::HashMap<PathBuf, PruneThrottleEntry>,
    next_access: u64,
}

struct PruneThrottleEntry {
    last_pruned_unix_secs: u64,
    last_access: u64,
}

impl PruneThrottle {
    fn claim(&mut self, dir: &Path, now: u64, interval_secs: u64) -> bool {
        self.next_access = self.next_access.saturating_add(1);
        if let Some(entry) = self.entries.get_mut(dir) {
            if now.saturating_sub(entry.last_pruned_unix_secs) < interval_secs {
                entry.last_access = self.next_access;
                return false;
            }
            entry.last_pruned_unix_secs = now;
            entry.last_access = self.next_access;
            return true;
        }
        if self.entries.len() >= PRUNE_THROTTLE_MAX_ENTRIES {
            if let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_access)
                .map(|(path, _)| path.clone())
            {
                self.entries.remove(&oldest);
            }
        }
        self.entries.insert(
            dir.to_path_buf(),
            PruneThrottleEntry {
                last_pruned_unix_secs: now,
                last_access: self.next_access,
            },
        );
        true
    }

    fn release(&mut self, dir: &Path, claimed_at_unix_secs: u64) {
        if self
            .entries
            .get(dir)
            .is_some_and(|entry| entry.last_pruned_unix_secs == claimed_at_unix_secs)
        {
            self.entries.remove(dir);
        }
    }
}

fn claim_prune_throttle(
    throttle: &StdMutex<PruneThrottle>,
    dir: &Path,
    now: u64,
    interval_secs: u64,
    label: &str,
) -> Result<bool, String> {
    let mut throttle = throttle
        .lock()
        .map_err(|_| format!("{label} prune throttle lock poisoned"))?;
    Ok(throttle.claim(dir, now, interval_secs))
}

fn release_prune_throttle(
    throttle: &StdMutex<PruneThrottle>,
    dir: &Path,
    claimed_at_unix_secs: u64,
) {
    if let Ok(mut throttle) = throttle.lock() {
        throttle.release(dir, claimed_at_unix_secs);
    }
}

fn internal_trace_prune_throttle() -> &'static StdMutex<PruneThrottle> {
    static LAST_PRUNE_BY_DIR: OnceLock<StdMutex<PruneThrottle>> = OnceLock::new();
    LAST_PRUNE_BY_DIR.get_or_init(|| StdMutex::new(PruneThrottle::default()))
}

const STALE_ENTRY_CLEANUP_INTERVAL_SECS: u64 = 60;

fn stale_entry_cleanup_throttle() -> &'static StdMutex<PruneThrottle> {
    static LAST_CLEANUP_BY_CHAT: OnceLock<StdMutex<PruneThrottle>> = OnceLock::new();
    LAST_CLEANUP_BY_CHAT.get_or_init(|| StdMutex::new(PruneThrottle::default()))
}

fn stale_entry_cleanup_allowed(chat_id: &str) -> bool {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    claim_prune_throttle(
        stale_entry_cleanup_throttle(),
        Path::new(chat_id),
        now,
        STALE_ENTRY_CLEANUP_INTERVAL_SECS,
        "stale trajectory index entry cleanup",
    )
    .unwrap_or(true)
}

struct TopLevelInternalTraceVisitor;

impl<'de> Visitor<'de> for TopLevelInternalTraceVisitor {
    type Value = bool;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a trajectory JSON object")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut link_type = None;
        let mut link_type_seen = false;
        while let Some(key) = map.next_key::<String>()? {
            if key == "link_type" {
                if link_type_seen {
                    return Err(serde::de::Error::custom("duplicate top-level link_type"));
                }
                link_type_seen = true;
                link_type = map.next_value::<Option<String>>()?;
                if !is_internal_trace_link_type(link_type.as_deref()) {
                    // Early-out: the answer is already pinned to `false` and nothing later in the
                    // document can change it. A well-formed remainder still yields `false`, and a
                    // malformed remainder yields a parse error that the caller also maps to
                    // `false`. So we can stop reading bytes here without changing the result.
                    //
                    // We deliberately do NOT early-out on an *internal* link_type: there the
                    // remainder still matters, because a truncated or otherwise malformed file
                    // must stay classified as "not an internal trace" so that pruning never
                    // deletes a torn write. See
                    // `internal_trace_pruning_ignores_message_content_and_invalid_json`.
                    return Ok(false);
                }
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(is_internal_trace_link_type(link_type.as_deref()))
    }
}

fn top_level_link_type_is_internal_from_reader<R: std::io::Read>(reader: R) -> bool {
    // `serde_json`'s `IoRead` pulls the document through `Read::bytes()`, i.e. one `read()`
    // syscall per byte consumed. Buffering is what makes scanning a multi-megabyte trajectory
    // affordable; without it a single 144 MB folder costs ~144 million syscalls per scan.
    let mut deserializer = serde_json::Deserializer::from_reader(std::io::BufReader::new(reader));
    (&mut deserializer)
        .deserialize_map(TopLevelInternalTraceVisitor)
        .and_then(|is_internal| deserializer.end().map(|_| is_internal))
        .unwrap_or(false)
}

fn parsed_top_level_link_type_is_internal(path: PathBuf) -> bool {
    match std::fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {}
        _ => return false,
    }
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(_) => return false,
    };
    top_level_link_type_is_internal_from_reader(file)
}

pub fn is_internal_trace_link_type(link_type: Option<&str>) -> bool {
    link_type.is_some_and(|value| value.starts_with(INTERNAL_TRACE_LINK_PREFIX))
}

pub fn internal_trace_link_type(feature: &str) -> String {
    format!("{INTERNAL_TRACE_LINK_PREFIX}{feature}")
}

#[cfg(test)]
pub(crate) async fn prune_internal_traces_in_folder(
    dir: &Path,
    keep: usize,
) -> Result<usize, String> {
    prune_internal_traces_with_registry(dir, keep, None).await
}

async fn prune_internal_traces_with_registry(
    dir: &Path,
    keep: usize,
    registry: Option<&crate::python_tool::registry::KernelRegistry>,
) -> Result<usize, String> {
    let mut entries = match fs::read_dir(dir).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => {
            return Err(format!(
                "failed to read trace folder {}: {error}",
                dir.display()
            ))
        }
    };
    let mut traces = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
            continue;
        }
        let metadata = match fs::symlink_metadata(&path).await {
            Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => metadata,
            _ => continue,
        };
        let path_for_read = path.clone();
        let is_internal = tokio::task::spawn_blocking(move || {
            parsed_top_level_link_type_is_internal(path_for_read)
        })
        .await
        .unwrap_or(false);
        if !is_internal {
            continue;
        }
        let modified = metadata
            .modified()
            .ok()
            .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_millis());
        let Some(modified) = modified else {
            continue;
        };
        traces.push((modified, path));
    }
    if traces.len() <= keep {
        return Ok(0);
    }
    traces.sort_by(|left, right| right.0.cmp(&left.0));
    let mut removed = 0;
    for (scanned_modified, path) in traces.into_iter().skip(keep) {
        let current_modified = match fs::symlink_metadata(&path).await {
            Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => metadata
                .modified()
                .ok()
                .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
                .map(|duration| duration.as_millis()),
            _ => None,
        };
        if current_modified != Some(scanned_modified) {
            continue;
        }
        let path_for_read = path.clone();
        if !tokio::task::spawn_blocking(move || {
            parsed_top_level_link_type_is_internal(path_for_read)
        })
        .await
        .unwrap_or(false)
        {
            continue;
        }
        if fs::remove_file(&path).await.is_ok() {
            if let Some(registry) = registry {
                if let Some(id) = path.file_stem().and_then(|s| s.to_str()) {
                    registry.drop_chat(id).await;
                }
            }
            let _ = crate::python_tool::workspace::delete_for_trajectory(&path).await;
            removed += 1;
        }
    }
    Ok(removed)
}

async fn prune_internal_traces_throttled(
    dir: &Path,
    registry: &crate::python_tool::registry::KernelRegistry,
) -> Result<usize, String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    if !claim_prune_throttle(
        internal_trace_prune_throttle(),
        dir,
        now,
        crate::runtime_settings::current().internal_trace_prune_interval_secs,
        "internal trace",
    )? {
        return Ok(0);
    }
    let result = prune_internal_traces_with_registry(
        dir,
        crate::runtime_settings::current().internal_traces_keep_per_folder,
        Some(registry),
    )
    .await;
    if result.is_err() {
        release_prune_throttle(internal_trace_prune_throttle(), dir, now);
    }
    result
}

pub(crate) async fn index_dir_for_trajectory_file(
    gcx: Arc<GlobalContext>,
    file_path: &Path,
) -> Option<PathBuf> {
    let parent = file_path.parent()?;
    let normal_dirs = get_all_trajectories_dirs(gcx.clone()).await;
    let normal_keys: Vec<_> = normal_dirs
        .iter()
        .map(|dir| crate::files_correction::canonicalize_normalized_path(dir.clone()))
        .collect();
    let parent_key = crate::files_correction::canonicalize_normalized_path(parent.to_path_buf());
    if normal_keys.contains(&parent_key) {
        return Some(parent.to_path_buf());
    }
    let task_roots = get_all_task_roots(gcx).await;
    if is_task_trajectory_index_dir(parent, &task_roots).await {
        return Some(parent.to_path_buf());
    }
    if let Some(grandparent) = parent.parent() {
        let grandparent_key =
            crate::files_correction::canonicalize_normalized_path(grandparent.to_path_buf());
        if normal_keys.contains(&grandparent_key)
            || is_task_trajectory_index_dir(grandparent, &task_roots).await
        {
            return Some(grandparent.to_path_buf());
        }
    }
    Some(parent.to_path_buf())
}

async fn is_task_trajectory_index_dir(dir: &Path, task_roots: &[PathBuf]) -> bool {
    for root in task_roots {
        let Ok(relative) = dir.strip_prefix(root) else {
            continue;
        };
        let components: Vec<_> = relative.components().collect();
        let [Component::Normal(task), Component::Normal(trajectories), Component::Normal(role), descendants @ ..] =
            components.as_slice()
        else {
            continue;
        };
        if *trajectories != "trajectories"
            || !["planner", "linked", "agents", "subchats"]
                .iter()
                .any(|name| *role == *name)
            || descendants
                .iter()
                .any(|part| !matches!(part, Component::Normal(_)))
            || !is_real_dir(&root.join(task)).await
            || !is_real_dir(&root.join(task).join(trajectories)).await
        {
            continue;
        }
        let mut ancestor = root.join(task).join(trajectories).join(role);
        if !is_real_dir(&ancestor).await {
            continue;
        }
        let mut valid = true;
        for component in descendants {
            ancestor.push(component.as_os_str());
            if !is_real_dir(&ancestor).await {
                valid = false;
                break;
            }
        }
        if valid {
            return true;
        }
    }
    false
}

const TRAJECTORY_ID_MISMATCH_PREFIX: &str = "Existing trajectory file id mismatch";

pub(crate) fn trajectory_id_mismatch_error(path: &Path) -> String {
    format!("{TRAJECTORY_ID_MISMATCH_PREFIX} for {}", path.display())
}

pub(crate) fn is_trajectory_id_mismatch_error(error: &str) -> bool {
    error.starts_with(TRAJECTORY_ID_MISMATCH_PREFIX)
}

pub fn chat_folder_name<'a>(chat_id: &'a str, root_chat_id: Option<&'a str>) -> &'a str {
    match root_chat_id {
        Some(root) if !root.is_empty() && validate_trajectory_id(root).is_ok() => root,
        _ => chat_id,
    }
}

pub(crate) async fn list_chat_folder_dirs(gcx: &Arc<GlobalContext>) -> Vec<PathBuf> {
    let roots = get_all_trajectories_dirs(gcx.clone()).await;
    tokio::task::spawn_blocking(move || {
        let mut dirs = Vec::new();
        for root in roots {
            let Ok(entries) = std::fs::read_dir(root) else {
                continue;
            };
            for entry in entries.filter_map(Result::ok) {
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    dirs.push(entry.path());
                }
            }
        }
        dirs
    })
    .await
    .unwrap_or_default()
}

pub async fn get_all_trajectories_dirs(gcx: Arc<GlobalContext>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for dir in get_project_dirs(gcx.clone())
        .await
        .into_iter()
        .map(|p| p.join(".refact").join("trajectories"))
    {
        if is_real_dir(&dir).await {
            dirs.push(dir);
        }
    }

    let global_dir = get_global_trajectories_dir(gcx).await;
    if is_real_dir(&global_dir).await {
        dirs.push(global_dir);
    }

    dirs
}

fn task_root_candidates(
    gcx: Arc<GlobalContext>,
) -> impl std::future::Future<Output = Vec<PathBuf>> {
    async move {
        let mut dirs: Vec<PathBuf> = get_project_dirs(gcx.clone())
            .await
            .into_iter()
            .map(|p| p.join(".refact").join("tasks"))
            .collect();

        dirs.push(crate::tasks::storage::get_global_tasks_dir(gcx).await);
        dirs
    }
}

async fn get_all_task_roots(gcx: Arc<GlobalContext>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for dir in task_root_candidates(gcx).await {
        if is_real_dir(&dir).await {
            dirs.push(dir);
        }
    }
    dirs
}

async fn get_or_create_all_task_roots(gcx: Arc<GlobalContext>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for dir in task_root_candidates(gcx).await {
        if ensure_real_dir_tree(&dir).await.is_ok() {
            dirs.push(dir);
        }
    }
    dirs
}

async fn get_all_task_roots_from_weak(gcx_weak: &Weak<GlobalContext>) -> Vec<PathBuf> {
    match gcx_weak.upgrade() {
        Some(gcx) => get_or_create_all_task_roots(gcx).await,
        None => vec![],
    }
}

pub(crate) async fn list_task_trajectory_dirs(gcx: &Arc<GlobalContext>) -> Vec<PathBuf> {
    let roots = get_all_task_roots(gcx.clone()).await;
    tokio::task::spawn_blocking(move || task_trajectory_dirs_sync(&roots))
        .await
        .unwrap_or_default()
}

fn task_trajectory_dirs_sync(roots: &[PathBuf]) -> Vec<PathBuf> {
    task_trajectory_containers_sync(roots)
        .iter()
        .flat_map(|container| task_trajectory_dirs_in_container_sync(container))
        .collect()
}

fn task_trajectory_containers_sync(roots: &[PathBuf]) -> Vec<PathBuf> {
    roots
        .iter()
        .filter_map(|root| std::fs::read_dir(root).ok())
        .flatten()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path().join("trajectories"))
        .collect()
}

fn task_trajectory_dirs_in_container_sync(trajectories: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if !is_real_dir_sync(trajectories) {
        return dirs;
    }
    for role in ["planner", "linked", "agents", "subchats"] {
        let mut pending = vec![trajectories.join(role)];
        while let Some(dir) = pending.pop() {
            if crate::python_tool::workspace::is_python_workspace_path(&dir)
                || !is_real_dir_sync(&dir)
            {
                continue;
            }
            if let Ok(children) = std::fs::read_dir(&dir) {
                pending.extend(children.filter_map(Result::ok).filter_map(|child| {
                    child
                        .file_type()
                        .is_ok_and(|kind| kind.is_dir())
                        .then(|| child.path())
                }));
            }
            dirs.push(dir);
        }
    }
    dirs
}

async fn existing_trajectory_paths_in_dirs(dirs: Vec<PathBuf>, chat_id: &str) -> Vec<PathBuf> {
    let file_name = format!("{chat_id}.json");
    let hits = tokio::task::spawn_blocking(move || existing_trajectory_dirs_sync(dirs, &file_name))
        .await
        .unwrap_or_default();
    validate_trajectory_dirs(hits, chat_id).await
}

fn existing_trajectory_dirs_sync(dirs: Vec<PathBuf>, file_name: &str) -> Vec<PathBuf> {
    dirs.into_iter()
        .filter(|dir| {
            std::fs::symlink_metadata(dir.join(file_name))
                .is_ok_and(|metadata| metadata.is_file() && !metadata.file_type().is_symlink())
        })
        .collect()
}

async fn validate_trajectory_dirs(dirs: Vec<PathBuf>, chat_id: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for dir in dirs {
        if let Some(path) = safe_trajectory_file_in_dir(&dir, chat_id).await {
            paths.push(path);
        }
    }
    paths
}

async fn task_trajectory_candidate_paths(gcx: Arc<GlobalContext>, chat_id: &str) -> Vec<PathBuf> {
    let roots = get_all_task_roots(gcx).await;
    let file_name = format!("{chat_id}.json");
    let containers = tokio::task::spawn_blocking(move || task_trajectory_containers_sync(&roots))
        .await
        .unwrap_or_default();
    let hits = probe_task_trajectory_containers(containers, file_name).await;
    validate_trajectory_dirs(hits, chat_id).await
}

async fn probe_task_trajectory_containers(
    containers: Vec<PathBuf>,
    file_name: String,
) -> Vec<PathBuf> {
    const MAX_BATCHES: usize = 4;
    const MIN_PARALLEL_CONTAINERS: usize = 16;
    static PARALLEL_SCAN: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

    if containers.is_empty() {
        return Vec::new();
    }
    let permit = (containers.len() >= MIN_PARALLEL_CONTAINERS)
        .then(|| PARALLEL_SCAN.try_acquire().ok().map(Arc::new))
        .flatten();
    let containers = Arc::new(containers);
    let file_name = Arc::new(file_name);
    let width = if permit.is_some() { MAX_BATCHES } else { 1 };
    let batch_len = containers.len().div_ceil(width);
    let workers = (0..containers.len()).step_by(batch_len).map(|start| {
        let containers = Arc::clone(&containers);
        let file_name = Arc::clone(&file_name);
        let permit = permit.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let end = (start + batch_len).min(containers.len());
            containers[start..end]
                .iter()
                .flat_map(|container| {
                    existing_trajectory_dirs_sync(
                        task_trajectory_dirs_in_container_sync(container),
                        file_name.as_str(),
                    )
                })
                .collect::<Vec<_>>()
        })
    });
    let mut hits = Vec::new();
    for result in futures::future::join_all(workers).await {
        match result {
            Ok(batch) => hits.extend(batch),
            Err(error) => {
                warn!(%error, "Task trajectory lookup worker did not finish");
                return Vec::new();
            }
        }
    }
    hits
}

pub(crate) async fn list_trajectory_dirs(gcx: &Arc<GlobalContext>) -> Vec<PathBuf> {
    let mut dirs = get_all_trajectories_dirs(gcx.clone()).await;
    dirs.extend(list_task_trajectory_dirs(gcx).await);
    dirs
}

async fn get_all_trajectories_dirs_from_weak(gcx_weak: &Weak<GlobalContext>) -> Vec<PathBuf> {
    match gcx_weak.upgrade() {
        Some(gcx) => get_all_trajectories_dirs(gcx).await,
        None => vec![],
    }
}

pub async fn get_buddy_conversations_dir(gcx: Arc<GlobalContext>) -> Result<PathBuf, String> {
    let project_dirs = get_project_dirs(gcx).await;
    let workspace_root = project_dirs.first().ok_or("No workspace folder found")?;
    Ok(workspace_root
        .join(".refact")
        .join("buddy")
        .join("chats")
        .join("conversations"))
}

async fn get_or_create_buddy_conversations_dir(gcx: Arc<GlobalContext>) -> Result<PathBuf, String> {
    let dir = get_buddy_conversations_dir(gcx).await?;
    ensure_real_dir_tree(&dir).await?;
    Ok(dir)
}

fn buddy_conversation_prune_throttle() -> &'static StdMutex<PruneThrottle> {
    static LAST_PRUNE_BY_DIR: OnceLock<StdMutex<PruneThrottle>> = OnceLock::new();
    LAST_PRUNE_BY_DIR.get_or_init(|| StdMutex::new(PruneThrottle::default()))
}

async fn prune_buddy_conversations_throttled(gcx: Arc<GlobalContext>) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    let dir = match get_buddy_conversations_dir(gcx.clone()).await {
        Ok(dir) => dir,
        Err(_) => return,
    };
    let settings = crate::runtime_settings::current();
    if !claim_prune_throttle(
        buddy_conversation_prune_throttle(),
        &dir,
        now,
        settings.buddy_conversations_prune_interval_secs,
        "buddy conversation",
    )
    .unwrap_or(false)
    {
        return;
    }
    let app = AppState::from_gcx(gcx.clone()).await;
    match prune_buddy_conversations_in_dir_with_coordinator(
        &dir,
        settings.buddy_conversations_keep,
        settings.buddy_conversations_prune_min_age_secs,
        Some(&app.chat.trajectory_index_coordinator),
    )
    .await
    {
        Ok(0) => {}
        Ok(removed) => info!("pruned {} old buddy conversations from {:?}", removed, dir),
        Err(e) => {
            warn!("buddy conversations prune failed: {}", e);
            release_prune_throttle(buddy_conversation_prune_throttle(), &dir, now);
        }
    }
}

#[cfg(test)]
pub(crate) async fn prune_buddy_conversations_in_dir(
    dir: &Path,
    keep: usize,
) -> Result<usize, String> {
    prune_buddy_conversations_in_dir_with_coordinator(
        dir,
        keep,
        crate::runtime_settings::current().buddy_conversations_prune_min_age_secs,
        None,
    )
    .await
}

async fn prune_buddy_conversations_in_dir_with_coordinator(
    dir: &Path,
    keep: usize,
    min_age_secs: u64,
    coordinator: Option<&trajectory_index::TrajectoryIndexCoordinator>,
) -> Result<usize, String> {
    let mut entries = match fs::read_dir(dir).await {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => {
            return Err(format!(
                "Failed to read buddy conversations dir {:?}: {e}",
                dir
            ))
        }
    };
    let mut files: Vec<(i64, PathBuf, String)> = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        if !path.extension().map(|e| e == "json").unwrap_or(false) {
            continue;
        }
        if path
            .file_name()
            .is_some_and(|name| name == trajectory_index::TRAJECTORY_INDEX_FILE)
        {
            continue;
        }
        let Some(stem) = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .map(str::to_string)
        else {
            continue;
        };
        let metadata = match fs::symlink_metadata(&path).await {
            Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => metadata,
            Err(_) => continue,
            _ => continue,
        };
        let modified_ms = metadata
            .modified()
            .ok()
            .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
            .map(|elapsed| elapsed.as_millis() as i64)
            .unwrap_or(0);
        files.push((modified_ms, path, stem));
    }
    if files.len() <= keep {
        return Ok(0);
    }
    files.sort_by(|a, b| b.0.cmp(&a.0));
    let min_age_cutoff_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
        .saturating_sub((min_age_secs as i64).saturating_mul(1000));
    let mut removed_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (scanned_modified_ms, path, stem) in files.drain(keep..) {
        if scanned_modified_ms >= min_age_cutoff_ms {
            continue;
        }
        let current_modified_ms = match fs::symlink_metadata(&path).await {
            Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => metadata
                .modified()
                .ok()
                .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
                .map(|elapsed| elapsed.as_millis() as i64)
                .unwrap_or(i64::MAX),
            Err(_) => continue,
            _ => continue,
        };
        if current_modified_ms != scanned_modified_ms {
            continue;
        }
        match fs::remove_file(&path).await {
            Ok(()) => {
                removed_ids.insert(stem);
            }
            Err(e) => warn!("failed to remove old buddy conversation {:?}: {}", path, e),
        }
    }
    let removed = removed_ids.len();
    if removed > 0 {
        if let Some(coordinator) = coordinator {
            trajectory_index::remove_trajectory_index_entries_with_rollout(
                coordinator,
                dir,
                &removed_ids,
            )
            .await?;
        } else {
            trajectory_index::remove_trajectory_index_entries(dir, &removed_ids).await?;
        }
    }
    Ok(removed)
}

fn normalize_system_prompt(system_prompt: Option<String>) -> Option<String> {
    system_prompt.filter(|text| !text.trim().is_empty())
}

fn frozen_prefix_has_system_prompt(prefix: &FrozenRequestPrefix) -> bool {
    prefix
        .system_prompt
        .as_ref()
        .is_some_and(|text| !text.trim().is_empty())
}

fn frozen_prefix_has_tools(prefix: &FrozenRequestPrefix) -> bool {
    prefix.tools_canonical.is_some()
}

fn is_mode_transition_or_handoff(link_type: Option<&str>) -> bool {
    matches!(link_type, Some("mode_transition" | "handoff"))
}

pub fn frozen_prefix_is_complete(prefix: &FrozenRequestPrefix) -> bool {
    frozen_prefix_has_system_prompt(prefix) && frozen_prefix_has_tools(prefix)
}

pub fn first_system_prompt(messages: &[ChatMessage]) -> Option<String> {
    messages.iter().find_map(|message| {
        if message.role == "system" {
            match &message.content {
                ChatContent::SimpleText(text) if !text.trim().is_empty() => Some(text.clone()),
                _ => None,
            }
        } else {
            None
        }
    })
}

fn parsed_rfc3339_utc(value: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|value| value.with_timezone(&chrono::Utc))
}

fn raw_frozen_prefix_has_tools(value: Option<&serde_json::Value>) -> bool {
    value
        .and_then(|value| value.get("tools_canonical"))
        .is_some_and(|value| !value.is_null())
}

fn legacy_incomplete_prefix_from_messages(messages: &[ChatMessage]) -> Option<FrozenRequestPrefix> {
    first_system_prompt(messages)
        .map(|system_prompt| new_legacy_incomplete_frozen_request_prefix(Some(system_prompt)))
}

fn repair_transition_frozen_prefix(
    link_type: Option<&str>,
    messages: &[ChatMessage],
    frozen_request_prefix: Option<FrozenRequestPrefix>,
    raw_frozen_prefix_had_tools: bool,
    trajectory_created_at: Option<&str>,
    provider_state_present: bool,
) -> (Option<FrozenRequestPrefix>, bool) {
    let is_transition = is_mode_transition_or_handoff(link_type);
    let Some(prefix) = frozen_request_prefix else {
        let repaired = is_transition && (provider_state_present || raw_frozen_prefix_had_tools);
        return (legacy_incomplete_prefix_from_messages(messages), repaired);
    };
    if !is_transition {
        return (Some(prefix), false);
    }

    let first_system = first_system_prompt(messages);
    let system_mismatch = match (
        prefix
            .system_prompt
            .as_ref()
            .filter(|text| !text.trim().is_empty()),
        first_system.as_ref(),
    ) {
        (Some(frozen_system), Some(first_system)) => frozen_system != first_system,
        _ => false,
    };
    let missing_system_with_tools =
        !frozen_prefix_has_system_prompt(&prefix) && frozen_prefix_has_tools(&prefix);
    let prefix_created_at_invalid = parsed_rfc3339_utc(&prefix.created_at).is_none();
    let invalid_created_at_with_state =
        prefix_created_at_invalid && (provider_state_present || frozen_prefix_has_tools(&prefix));
    let trajectory_created_at_invalid = trajectory_created_at
        .map(|created_at| parsed_rfc3339_utc(created_at).is_none())
        .unwrap_or(true);
    let invalid_trajectory_created_at_with_state = trajectory_created_at_invalid
        && (provider_state_present || frozen_prefix_has_tools(&prefix));
    // Transition prefixes older than trajectory creation are copied by definition: new transition
    // snapshots start without a prefix, and target-chat lazy prefixes are created after trajectory creation.
    let prefix_created_before_trajectory = trajectory_created_at
        .and_then(parsed_rfc3339_utc)
        .zip(parsed_rfc3339_utc(&prefix.created_at))
        .is_some_and(|(trajectory_created_at, prefix_created_at)| {
            prefix_created_at < trajectory_created_at
        });

    if !(system_mismatch
        || prefix_created_before_trajectory
        || invalid_created_at_with_state
        || invalid_trajectory_created_at_with_state
        || missing_system_with_tools)
    {
        return (Some(prefix), false);
    }

    (
        first_system
            .map(|system_prompt| new_legacy_incomplete_frozen_request_prefix(Some(system_prompt))),
        true,
    )
}

pub fn new_frozen_request_prefix(
    system_prompt: Option<String>,
    tools_canonical: serde_json::Value,
) -> FrozenRequestPrefix {
    FrozenRequestPrefix {
        schema_version: 1,
        code_mode: false,
        created_at: chrono::Utc::now().to_rfc3339(),
        system_prompt: normalize_system_prompt(system_prompt),
        tools_canonical: Some(tools_canonical),
    }
}

pub fn new_legacy_incomplete_frozen_request_prefix(
    system_prompt: Option<String>,
) -> FrozenRequestPrefix {
    FrozenRequestPrefix {
        schema_version: 1,
        code_mode: false,
        created_at: chrono::Utc::now().to_rfc3339(),
        system_prompt: normalize_system_prompt(system_prompt),
        tools_canonical: None,
    }
}

pub fn ensure_frozen_prefix(
    session: &mut ChatSession,
    system_prompt: Option<String>,
    tools_canonical: Option<serde_json::Value>,
) -> Option<FrozenRequestPrefix> {
    ensure_frozen_prefix_for_exposure(session, system_prompt, tools_canonical, false)
}

pub fn ensure_frozen_prefix_for_exposure(
    session: &mut ChatSession,
    system_prompt: Option<String>,
    tools_canonical: Option<serde_json::Value>,
    code_mode: bool,
) -> Option<FrozenRequestPrefix> {
    let system_prompt = normalize_system_prompt(system_prompt);
    if system_prompt.is_none() && tools_canonical.is_none() {
        return None;
    }

    match session.thread.frozen_request_prefix.as_mut() {
        Some(prefix) => {
            if frozen_prefix_is_complete(prefix) {
                return None;
            }

            let mut changed = false;
            if !frozen_prefix_has_system_prompt(prefix) {
                if let Some(system_prompt) = system_prompt {
                    prefix.system_prompt = Some(system_prompt);
                    changed = true;
                }
            }
            if !frozen_prefix_has_tools(prefix) {
                if let Some(tools_canonical) = tools_canonical {
                    prefix.tools_canonical = Some(tools_canonical);
                    prefix.code_mode = code_mode;
                    changed = true;
                }
            }
            if changed {
                let prefix = prefix.clone();
                session.increment_version();
                Some(prefix)
            } else {
                None
            }
        }
        None => {
            let mut prefix = match tools_canonical {
                Some(tools_canonical) => new_frozen_request_prefix(system_prompt, tools_canonical),
                None => new_legacy_incomplete_frozen_request_prefix(system_prompt),
            };
            prefix.code_mode = code_mode;
            session.thread.frozen_request_prefix = Some(prefix.clone());
            session.increment_version();
            Some(prefix)
        }
    }
}

pub fn parse_stored_messages(
    value: serde_json::Value,
) -> Result<Vec<ChatMessage>, serde_json::Error> {
    // Reconstruction payloads deliberately remain opaque extras for archive browsing.
    serde_json::from_value(value)
}

fn fix_tool_call_indexes(messages: &mut [ChatMessage]) {
    for msg in messages.iter_mut() {
        if let Some(ref mut tool_calls) = msg.tool_calls {
            for (i, tc) in tool_calls.iter_mut().enumerate() {
                if tc.index.is_none() {
                    tc.index = Some(i);
                }
            }
        }
    }
}

fn extend_unique_paths(
    target: &mut Vec<PathBuf>,
    seen: &mut std::collections::HashSet<PathBuf>,
    paths: Vec<PathBuf>,
) {
    for path in paths {
        if seen.insert(path.clone()) {
            target.push(path);
        }
    }
}

async fn indexed_candidate_paths_in_dirs(
    gcx: &Arc<GlobalContext>,
    dirs: &[PathBuf],
    chat_id: &str,
    caller: trajectory_index::TrajectoryIndexListingCaller,
) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let app = AppState::from_gcx(gcx.clone()).await;
    for dir in dirs {
        if READ_ONLY_WORKSPACE_LOOKUP.try_with(|_| ()).is_ok() {
            let index = match fs::symlink_metadata(dir.join("index.json")).await {
                Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {
                    fs::read(dir.join("index.json"))
                        .await
                        .ok()
                        .and_then(|bytes| {
                            serde_json::from_slice::<trajectory_index::TrajectoryIndex>(&bytes).ok()
                        })
                }
                _ => None,
            };
            if let Some(index) = index {
                for entry in index.entries.iter() {
                    if entry.id == chat_id
                        && trajectory_index::trajectory_index_entry_is_fresh(dir, entry).await
                    {
                        paths.push(trajectory_index::trajectory_file_path_for_entry(dir, entry));
                    }
                }
            }
            continue;
        }
        let entries = match trajectory_index::list_trajectory_entries_with_rollout_shared_for(
            &app.chat.trajectory_index_coordinator,
            dir,
            None,
            caller,
        )
        .await
        {
            Ok(entries) => entries,
            Err(e) => {
                warn!("Failed to read trajectory index {:?}: {}", dir, e);
                continue;
            }
        };
        for entry in entries.iter() {
            if entry.id == chat_id
                && trajectory_index::trajectory_index_entry_is_fresh(dir, entry).await
            {
                paths.push(trajectory_index::trajectory_file_path_for_entry(dir, entry));
            }
        }
    }
    paths
}

// O(1) in the number of trajectory directories: the coordinator resolves the chat id through its
// cross-directory id map instead of listing every directory. A miss returns nothing and the caller
// falls back to the full scan below, so this can only ever save work. Hits arrive in
// coordinator-load order rather than `list_trajectory_dirs` order, so an id duplicated across
// directories can resolve to a different (still valid) file than the full scan would pick first.
async fn indexed_candidate_paths_by_id(
    gcx: &Arc<GlobalContext>,
    chat_id: &str,
    caller: trajectory_index::TrajectoryIndexListingCaller,
) -> Vec<PathBuf> {
    if READ_ONLY_WORKSPACE_LOOKUP.try_with(|_| ()).is_ok() {
        return Vec::new();
    }
    let app = AppState::from_gcx(gcx.clone()).await;
    let mut paths = Vec::new();
    for (dir, entry) in app
        .chat
        .trajectory_index_coordinator
        .find_entries_by_id(chat_id, caller)
        .await
    {
        if trajectory_index::trajectory_index_entry_is_fresh(&dir, &entry).await {
            paths.push(trajectory_index::trajectory_file_path_for_entry(
                &dir, &entry,
            ));
        }
    }
    paths
}

async fn unsynced_trajectory_dirs(gcx: &Arc<GlobalContext>, dirs: &[PathBuf]) -> Vec<PathBuf> {
    if READ_ONLY_WORKSPACE_LOOKUP.try_with(|_| ()).is_ok() {
        return dirs.to_vec();
    }
    let app = AppState::from_gcx(gcx.clone()).await;
    app.chat
        .trajectory_index_coordinator
        .unsynced_directories(dirs)
}

async fn direct_normal_trajectory_candidate_paths(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let normal_dirs = get_all_trajectories_dirs(gcx.clone()).await;
    for dir in &normal_dirs {
        if let Some(path) = safe_trajectory_file_in_dir(dir, chat_id).await {
            if seen.insert(path.clone()) {
                paths.push(path);
            }
        }
        let own_folder = dir.join(chat_id);
        if is_real_dir(&own_folder).await {
            if let Some(path) = safe_trajectory_file_in_dir(&own_folder, chat_id).await {
                if seen.insert(path.clone()) {
                    paths.push(path);
                }
            }
        }
    }
    paths
}

async fn normal_trajectory_candidate_paths(gcx: Arc<GlobalContext>, chat_id: &str) -> Vec<PathBuf> {
    let mut paths = direct_normal_trajectory_candidate_paths(gcx.clone(), chat_id).await;
    let mut seen = paths.iter().cloned().collect();
    let indexed = indexed_candidate_paths_in_dirs(
        &gcx,
        &get_all_trajectories_dirs(gcx.clone()).await,
        chat_id,
        trajectory_index::TrajectoryIndexListingCaller::ChatPathLookup,
    )
    .await;
    extend_unique_paths(&mut paths, &mut seen, indexed);
    paths
}

async fn trajectory_candidate_paths(gcx: Arc<GlobalContext>, chat_id: &str) -> Vec<PathBuf> {
    let mut candidates = normal_trajectory_candidate_paths(gcx.clone(), chat_id).await;
    candidates.extend(task_trajectory_candidate_paths(gcx, chat_id).await);
    candidates
}

/// How many saved files hold this chat (normal, task and chat-folder copies); two or more make
/// the chat ambiguous to delete.
/// The size of the largest file that could hold `chat_id`, from file metadata only, so that an
/// oversized chat can be refused before any copy of it is read and parsed.
pub async fn largest_trajectory_candidate(gcx: Arc<GlobalContext>, chat_id: &str) -> u64 {
    let mut paths = trajectory_candidate_paths(gcx.clone(), chat_id).await;
    paths.extend(nested_chat_folder_candidate_paths(gcx, chat_id).await);
    let mut largest = 0;
    for path in paths {
        if let Ok(metadata) = fs::metadata(&path).await {
            largest = largest.max(metadata.len());
        }
    }
    largest
}

pub async fn trajectory_copy_count(gcx: Arc<GlobalContext>, chat_id: &str) -> usize {
    let mut paths = trajectory_candidate_paths(gcx.clone(), chat_id).await;
    paths.extend(nested_chat_folder_candidate_paths(gcx, chat_id).await);
    let mut files: Vec<PathBuf> = Vec::new();
    for path in paths {
        if !is_real_file(&path).await {
            continue;
        }
        let path = fs::canonicalize(&path).await.unwrap_or(path);
        if !files.contains(&path) {
            files.push(path);
        }
    }
    files.len()
}

async fn nested_chat_folder_candidate_paths(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
) -> Vec<PathBuf> {
    existing_trajectory_paths_in_dirs(list_chat_folder_dirs(&gcx).await, chat_id).await
}

pub(super) struct ValidTrajectoryCandidate {
    path: PathBuf,
    content: String,
    json: serde_json::Value,
    pin: super::persistence::FilePin,
    stamp: Option<super::persistence::CommitStamp>,
}

async fn read_valid_trajectory_candidate(
    path: PathBuf,
    chat_id: &str,
) -> Option<ValidTrajectoryCandidate> {
    use tokio::io::AsyncReadExt;
    let verified_at = super::persistence::StampTime::now();
    let metadata = |path: &Path| {
        let path = path.to_path_buf();
        async move {
            if cfg!(unix) {
                fs::symlink_metadata(path).await.ok()
            } else {
                None
            }
        }
    };
    let before = metadata(&path).await;
    // The bytes are read through a handle whose metadata matches the path's before and after the
    // read, so the stamp below describes the bytes read and not a file put in their place.
    let read = async {
        let mut file = fs::File::open(&path).await?;
        let opened = if cfg!(unix) { file.metadata().await.ok() } else { None };
        let mut content = String::new();
        file.read_to_string(&mut content).await?;
        let read = if cfg!(unix) { file.metadata().await.ok() } else { None };
        Ok::<_, std::io::Error>((content, opened, read))
    };
    let (content, opened, read) = match read.await {
        Ok(read) => read,
        Err(e) => {
            warn!(
                "Skipping trajectory candidate {} for chat {}: failed to read: {}",
                path.display(),
                chat_id,
                e
            );
            return None;
        }
    };
    let after = metadata(&path).await;
    let same = |state: &Option<std::fs::Metadata>| {
        before
            .as_ref()
            .zip(state.as_ref())
            .is_some_and(|(before, state)| super::persistence::CommitStamp::same_state(before, state))
    };
    let consistent = same(&opened) && same(&read) && same(&after);
    let before = before.filter(|_| consistent);
    let parsed = tokio::task::spawn_blocking(move || {
        let pin = super::persistence::pin_for_bytes(content.as_bytes());
        serde_json::from_str(&content).map(|json| (content, json, pin))
    })
    .await;
    let (content, json, pin): (String, serde_json::Value, super::persistence::FilePin) = match parsed {
        Ok(Ok(parsed)) => parsed,
        Ok(Err(e)) => {
            warn!(
                "Skipping trajectory candidate {} for chat {}: failed to parse: {}",
                path.display(),
                chat_id,
                e
            );
            return None;
        }
        Err(e) => {
            warn!(
                "Skipping trajectory candidate {} for chat {}: parse task failed: {}",
                path.display(),
                chat_id,
                e
            );
            return None;
        }
    };
    if !trajectory_candidate_has_minimum_schema(&json, chat_id, &path) {
        return None;
    }
    let stamp = before.zip(pin).and_then(|(before, pin)| {
        super::persistence::CommitStamp::observed(&before, pin, verified_at)
    });
    Some(ValidTrajectoryCandidate {
        path,
        content,
        json,
        pin,
        stamp,
    })
}

async fn first_valid_trajectory_candidate(
    paths: Vec<PathBuf>,
    chat_id: &str,
) -> Option<ValidTrajectoryCandidate> {
    for path in paths {
        if let Some(candidate) = read_valid_trajectory_candidate(path, chat_id).await {
            return Some(candidate);
        }
    }
    None
}

async fn find_normal_trajectory_file(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
) -> Option<ValidTrajectoryCandidate> {
    find_normal_snapshot_file(gcx, chat_id, None, true).await
}

async fn find_normal_snapshot_file(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
    root_chat_id: Option<&str>,
    index_fallback: bool,
) -> Option<ValidTrajectoryCandidate> {
    validate_trajectory_id(chat_id).ok()?;
    let task_roots = get_all_task_roots(gcx.clone()).await;
    let mut direct = direct_normal_trajectory_candidate_paths(gcx.clone(), chat_id).await;
    if let Some(root) = root_chat_id.filter(|root| validate_trajectory_id(root).is_ok()) {
        for dir in get_all_trajectories_dirs(gcx.clone()).await {
            let folder = dir.join(root);
            if is_real_dir(&folder).await {
                if let Some(path) = safe_trajectory_file_in_dir(&folder, chat_id).await {
                    if !direct.contains(&path) {
                        direct.push(path);
                    }
                }
            }
        }
    }
    let seen: std::collections::HashSet<_> = direct.iter().cloned().collect();
    for path in direct {
        let Some(candidate) = read_valid_trajectory_candidate(path, chat_id).await else {
            continue;
        };
        let Ok(source) = TrajectorySourceIdentity::from_json(&candidate.json) else {
            continue;
        };
        let source = effective_trajectory_source_for_path(source, &candidate.path, &task_roots);
        if trajectory_source_matches_hint(&source, &TrajectorySourceIdentity::Normal) {
            return Some(candidate);
        }
    }
    if !index_fallback {
        return None;
    }
    let indexed = indexed_candidate_paths_in_dirs(
        &gcx,
        &get_all_trajectories_dirs(gcx.clone()).await,
        chat_id,
        trajectory_index::TrajectoryIndexListingCaller::ChatPathLookup,
    )
    .await;
    for path in indexed.into_iter().filter(|path| !seen.contains(path)) {
        let Some(candidate) = read_valid_trajectory_candidate(path, chat_id).await else {
            continue;
        };
        let Ok(source) = TrajectorySourceIdentity::from_json(&candidate.json) else {
            continue;
        };
        let source = effective_trajectory_source_for_path(source, &candidate.path, &task_roots);
        if trajectory_source_matches_hint(&source, &TrajectorySourceIdentity::Normal) {
            return Some(candidate);
        }
    }
    None
}

async fn first_normal_trajectory_candidate(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
) -> Option<ValidTrajectoryCandidate> {
    let direct = direct_normal_trajectory_candidate_paths(gcx.clone(), chat_id).await;
    let seen: std::collections::HashSet<_> = direct.iter().cloned().collect();
    if let Some(found) = first_valid_trajectory_candidate(direct, chat_id).await {
        return Some(found);
    }
    let indexed = indexed_candidate_paths_in_dirs(
        &gcx,
        &get_all_trajectories_dirs(gcx.clone()).await,
        chat_id,
        trajectory_index::TrajectoryIndexListingCaller::ChatPathLookup,
    )
    .await;
    first_valid_trajectory_candidate(
        indexed
            .into_iter()
            .filter(|path| !seen.contains(path))
            .collect(),
        chat_id,
    )
    .await
}

/// Whether a saved chat with exactly this ID exists.
pub async fn trajectory_file_exists(gcx: Arc<GlobalContext>, chat_id: &str) -> bool {
    find_trajectory_file(gcx, chat_id).await.is_some()
}

async fn find_trajectory_file(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
) -> Option<ValidTrajectoryCandidate> {
    validate_trajectory_id(chat_id).ok()?;
    let normal = direct_normal_trajectory_candidate_paths(gcx.clone(), chat_id).await;
    let mut seen: std::collections::HashSet<PathBuf> = normal.iter().cloned().collect();
    if let Some(found) = first_valid_trajectory_candidate(normal, chat_id).await {
        return Some(found);
    }
    let mut indexed_normal = Vec::new();
    extend_unique_paths(
        &mut indexed_normal,
        &mut seen,
        indexed_candidate_paths_in_dirs(
            &gcx,
            &get_all_trajectories_dirs(gcx.clone()).await,
            chat_id,
            trajectory_index::TrajectoryIndexListingCaller::ChatPathLookup,
        )
        .await,
    );
    if let Some(found) = first_valid_trajectory_candidate(indexed_normal, chat_id).await {
        return Some(found);
    }
    let mut direct = Vec::new();
    extend_unique_paths(
        &mut direct,
        &mut seen,
        indexed_candidate_paths_by_id(
            &gcx,
            chat_id,
            trajectory_index::TrajectoryIndexListingCaller::ChatPathLookup,
        )
        .await,
    );
    if let Some(found) = first_valid_trajectory_candidate(direct, chat_id).await {
        return Some(found);
    }
    let mut candidates = Vec::new();
    let task_dirs = list_task_trajectory_dirs(&gcx).await;
    let task_scoped = existing_trajectory_paths_in_dirs(task_dirs.clone(), chat_id).await;
    let mut all_dirs = get_all_trajectories_dirs(gcx.clone()).await;
    all_dirs.extend(task_dirs.into_iter().filter(|dir| {
        task_scoped.iter().any(|path| {
            path.parent() == Some(dir.as_path())
                || path.parent().and_then(Path::parent) == Some(dir.as_path())
        })
    }));
    let unsynced = unsynced_trajectory_dirs(&gcx, &all_dirs).await;
    let indexed = indexed_candidate_paths_in_dirs(
        &gcx,
        &unsynced,
        chat_id,
        trajectory_index::TrajectoryIndexListingCaller::ChatPathLookup,
    )
    .await;
    extend_unique_paths(&mut candidates, &mut seen, indexed);
    extend_unique_paths(&mut candidates, &mut seen, task_scoped);
    if let Some(found) = first_valid_trajectory_candidate(candidates, chat_id).await {
        return Some(found);
    }
    let nested = nested_chat_folder_candidate_paths(gcx, chat_id).await;
    first_valid_trajectory_candidate(nested, chat_id).await
}

async fn find_normal_trajectory_path(gcx: Arc<GlobalContext>, chat_id: &str) -> Option<PathBuf> {
    find_normal_trajectory_file(gcx, chat_id)
        .await
        .map(|candidate| candidate.path)
}

pub async fn find_trajectory_path(gcx: Arc<GlobalContext>, chat_id: &str) -> Option<PathBuf> {
    find_trajectory_file(gcx, chat_id)
        .await
        .map(|candidate| candidate.path)
}

pub(crate) async fn find_trajectory_parent_id(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
) -> Option<Option<String>> {
    let candidate = find_trajectory_file(gcx, chat_id).await?;
    let trajectory = candidate.json.as_object()?;
    Some(
        trajectory
            .get("parent_id")
            .and_then(|value| value.as_str())
            .map(|value| value.to_string()),
    )
}

pub async fn find_trajectory_or_buddy_path(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
) -> Option<PathBuf> {
    find_trajectory_or_buddy_file(gcx, chat_id)
        .await
        .map(|candidate| candidate.path)
}
async fn find_validated_trajectory_path_in_dirs(
    chat_id: &str,
    dirs: Vec<PathBuf>,
) -> Option<PathBuf> {
    for dir in dirs {
        let Some(path) = safe_trajectory_file_in_dir(&dir, chat_id).await else {
            continue;
        };
        if read_valid_trajectory_candidate(path.clone(), chat_id)
            .await
            .is_some()
        {
            return Some(path);
        }
    }
    None
}

async fn find_validated_trajectory_path_for_source(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
    source: &TrajectorySourceIdentity,
) -> Option<PathBuf> {
    match source {
        TrajectorySourceIdentity::Normal => find_normal_trajectory_path(gcx, chat_id).await,
        TrajectorySourceIdentity::Buddy => {
            let dirs = get_buddy_conversations_dir(gcx)
                .await
                .ok()
                .into_iter()
                .collect();
            find_validated_trajectory_path_in_dirs(chat_id, dirs).await
        }
        TrajectorySourceIdentity::Task {
            ..
        } => {
            let dirs = list_task_trajectory_dirs(&gcx).await;
            find_validated_trajectory_path_in_dirs(chat_id, dirs).await
        }
    }
}

tokio::task_local! {
    pub static SUBCHAT_TRACE_THREAD: Option<ThreadParams>;
}

pub(crate) fn subchat_trace_thread(chat_id: &str) -> Option<ThreadParams> {
    SUBCHAT_TRACE_THREAD
        .try_with(|thread| {
            thread
                .as_ref()
                .filter(|thread| thread.id == chat_id)
                .cloned()
        })
        .ok()
        .flatten()
}

pub(crate) async fn python_workspace_trajectory_path(
    app: &AppState,
    chat_id: &str,
) -> Result<PathBuf, String> {
    validate_trajectory_id(chat_id).map_err(|e| e.message)?;
    if let Some(thread) = subchat_trace_thread(chat_id) {
        if thread.task_meta.is_none() && thread.buddy_meta.is_none() {
            use crate::yaml_configs::mode_scope::{provider_scope_binding, ModeScope};
            let scope = match thread.worktree.as_ref() {
                Some(worktree) => ModeScope::for_detached_chat(&app.gcx, Some(worktree)),
                None => provider_scope_binding(&app.gcx, &thread)
                    .map_err(|()| "Detached Python workspace project binding is unavailable")?
                    .ok_or("Detached Python workspace project binding is unavailable")?
                    .resolve(&app.gcx),
            };
            let project = scope
                .root()
                .ok_or("Detached Python workspace requires a bound project")?;
            let roots = get_project_dirs(app.gcx.clone()).await;
            if !roots.iter().any(|root| project.starts_with(root)) {
                return Err("Reopen the detached Python workspace’s bound project".into());
            }
            let base = project.join(".refact").join("trajectories");
            return new_nested_trajectory_file_in(base, chat_id, thread.root_chat_id.as_deref()).await;
        }
        return snapshot_target_path(
            app.gcx.clone(),
            chat_id,
            thread.task_meta.as_ref(),
            thread.buddy_meta.is_some(),
            thread.root_chat_id.as_deref(),
            thread.link_type.as_deref(),
        )
        .await;
    }
    if let Some(path) =
        find_trajectory_path_for_active_chat(app.gcx.clone(), &app.chat.sessions, chat_id).await
    {
        return Ok(path);
    }
    new_python_workspace_trajectory_path(app, chat_id, true).await
}

pub(crate) async fn existing_python_workspace_trajectory_path(
    app: &AppState,
    chat_id: &str,
) -> Result<Option<PathBuf>, String> {
    let path = READ_ONLY_WORKSPACE_LOOKUP
        .scope(
            (),
            existing_python_workspace_trajectory_path_inner(app, chat_id),
        )
        .await?;
    if let Some(parent) = path.as_ref().and_then(|path| path.parent()) {
        real_dir_tree_exists(parent).await?;
    }
    Ok(path)
}

tokio::task_local! {
    static READ_ONLY_WORKSPACE_LOOKUP: ();
}

async fn existing_python_workspace_trajectory_path_inner(
    app: &AppState,
    chat_id: &str,
) -> Result<Option<PathBuf>, String> {
    validate_trajectory_id(chat_id).map_err(|e| e.message)?;
    if let Some(path) =
        find_trajectory_path_for_active_chat(app.gcx.clone(), &app.chat.sessions, chat_id).await
    {
        return Ok(Some(path));
    }
    if !app.chat.sessions.read().await.contains_key(chat_id) {
        return Ok(None);
    }
    new_python_workspace_trajectory_path(app, chat_id, false)
        .await
        .map(Some)
}

async fn new_python_workspace_trajectory_path(
    app: &AppState,
    chat_id: &str,
    create: bool,
) -> Result<PathBuf, String> {
    let session = app.chat.sessions.read().await.get(chat_id).cloned();
    let thread = match session {
        Some(session) => Some(session.lock().await.thread.clone()),
        None => None,
    };
    if let Some(meta) = thread.as_ref().and_then(|thread| thread.task_meta.as_ref()) {
        if create {
            return safe_new_task_trajectory_file(app.gcx.clone(), meta, chat_id).await;
        }
        validate_task_trajectory_role(&meta.role)?;
        validate_task_agent_id(meta.agent_id.as_deref())?;
        let task_dir = crate::tasks::storage::find_task_dir(app.gcx.clone(), &meta.task_id).await?;
        return Ok(crate::tasks::storage::get_task_trajectory_dir(
            &task_dir,
            &meta.role,
            meta.agent_id.as_deref(),
        )
        .join(format!("{chat_id}.json")));
    }
    if thread
        .as_ref()
        .is_some_and(|thread| thread.buddy_meta.is_some())
    {
        if create {
            return safe_new_buddy_trajectory_file(app.gcx.clone(), chat_id).await;
        }
        return Ok(get_buddy_conversations_dir(app.gcx.clone())
            .await?
            .join(format!("{chat_id}.json")));
    }
    let root = thread
        .as_ref()
        .and_then(|thread| thread.root_chat_id.as_deref());
    let link_type = thread
        .as_ref()
        .and_then(|thread| thread.link_type.as_deref());
    if create {
        return safe_new_nested_trajectory_file(app.gcx.clone(), chat_id, root, link_type).await;
    }
    Ok(normal_chat_trajectories_dir(app.gcx.clone(), link_type)
        .await?
        .join(chat_folder_name(chat_id, root))
        .join(format!("{chat_id}.json")))
}

pub async fn find_trajectory_path_for_active_chat(
    gcx: Arc<GlobalContext>,
    sessions: &super::SessionsMap,
    chat_id: &str,
) -> Option<PathBuf> {
    validate_trajectory_id(chat_id).ok()?;
    let source = {
        let session_arc = sessions.read().await.get(chat_id).cloned();
        match session_arc {
            Some(arc) => {
                let session = arc.lock().await;
                TrajectorySourceIdentity::from_session(&session)
            }
            None => {
                return find_trajectory_or_buddy_path(gcx, chat_id).await;
            }
        }
    };
    find_validated_trajectory_path_for_source(gcx, chat_id, &source).await
}

async fn find_trajectory_or_buddy_file(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
) -> Option<ValidTrajectoryCandidate> {
    find_trajectory_candidate_with_worker_refusal(gcx, chat_id, false).await.ok().flatten()
}

async fn find_trajectory_candidate_with_worker_refusal(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
    refuse_invalid_worker: bool,
) -> Result<Option<ValidTrajectoryCandidate>, InvalidWorkerBacking> {
    if validate_trajectory_id(chat_id).is_err() {
        return Ok(None);
    }
    if let Some(found) = first_normal_trajectory_candidate(gcx.clone(), chat_id).await {
        return Ok(Some(found));
    }
    let mut candidates = task_trajectory_candidate_paths(gcx.clone(), chat_id).await;
    let task_count = candidates.len();
    if let Ok(buddy_dir) = get_buddy_conversations_dir(gcx.clone()).await {
        if let Some(buddy_path) = safe_trajectory_file_in_dir(&buddy_dir, chat_id).await {
            candidates.push(buddy_path);
        }
    }
    let mut invalid_worker = false;
    for (index, path) in candidates.into_iter().enumerate() {
        if let Some(found) = read_valid_trajectory_candidate(path.clone(), chat_id).await {
            return Ok(Some(found));
        }
        if refuse_invalid_worker && !invalid_worker && index < task_count {
            invalid_worker = is_worker_backing(gcx.clone(), &path).await;
        }
    }
    let nested = nested_chat_folder_candidate_paths(gcx.clone(), chat_id).await;
    let found = first_valid_trajectory_candidate(nested, chat_id).await;
    if found.is_none() && refuse_invalid_worker
        && (invalid_worker || has_unsafe_worker_leaf(gcx, chat_id).await)
    {
        return Err(InvalidWorkerBacking);
    }
    Ok(found)
}

async fn read_existing_trajectory_object(
    path: &Path,
    chat_id: &str,
) -> Result<Option<serde_json::Map<String, serde_json::Value>>, String> {
    #[cfg(test)]
    if let Some(reads) = test_trajectory_metadata_read_counters()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&trajectory_metadata_cache_key(path))
        .and_then(Weak::upgrade)
    {
        reads.fetch_add(1, Ordering::Relaxed);
    }
    #[cfg(test)]
    record_trajectory_metadata_disk_read(chat_id);
    match fs::symlink_metadata(path).await {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(format!(
                    "Existing trajectory file is not a real file for {}",
                    path.display()
                ));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("Failed to check trajectory existence: {}", e)),
    }
    let content = fs::read_to_string(path)
        .await
        .map_err(|e| format!("Failed to read existing trajectory: {}", e))?;
    let json: serde_json::Value = tokio::task::spawn_blocking(move || {
        serde_json::from_str(&content)
            .map_err(|e| format!("Failed to parse existing trajectory: {}", e))
    })
    .await
    .map_err(|e| format!("Existing trajectory parse task failed: {}", e))??;
    if !trajectory_root_id_matches(&json, chat_id, path) {
        return Err(trajectory_id_mismatch_error(path));
    }
    stored_chat_owner(json.get("created_by"))
        .map_err(|error| format!("Invalid trajectory creator for {chat_id}: {error}"))?;
    match json {
        serde_json::Value::Object(object) => Ok(Some(object)),
        _ => Err(format!(
            "Existing trajectory JSON root must be an object for {}",
            path.display()
        )),
    }
}

/// Per-thread trajectory metadata read counter. `cargo test` gives every test
/// its own thread and a `#[tokio::test]` runtime is driven on that thread, so a
/// test that asserts on read counts observes only the reads it caused instead of
/// a process-wide total that unrelated concurrent tests inflate.
/// Per-path metadata disk-read counters, used only by tests.
///
/// This intentionally is *not* a single process-wide counter. The read it counts happens inside
/// the detached trajectory writer, i.e. on a `tokio::spawn`ed task on some other worker thread,
/// so a thread-local/task-local scope (the `TrajectoryIndexListingCounterScope::local()` pattern
/// in `trajectory_index.rs`) would never observe it. Keying by trajectory path lets a test count
/// exactly the file it cares about and ignore reads of any other trajectory.
#[cfg(test)]
fn test_trajectory_metadata_read_counters(
) -> &'static StdMutex<std::collections::HashMap<PathBuf, Weak<AtomicUsize>>> {
    static COUNTERS: OnceLock<StdMutex<std::collections::HashMap<PathBuf, Weak<AtomicUsize>>>> =
        OnceLock::new();
    COUNTERS.get_or_init(|| StdMutex::new(std::collections::HashMap::new()))
}

#[cfg(test)]
fn count_test_trajectory_metadata_reads(path: &Path) -> Arc<AtomicUsize> {
    // Count the real read path, including detached writers, but not unrelated tests
    // that can make progress while this save awaits archive mutation coordination.
    let reads = Arc::new(AtomicUsize::new(0));
    let mut counters = test_trajectory_metadata_read_counters()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    counters.retain(|_, counter| counter.strong_count() > 0);
    counters.insert(trajectory_metadata_cache_key(path), Arc::downgrade(&reads));
    reads
}

/// Per-chat metadata disk-read counters, used only by tests.
///
/// Same detached-writer reasoning as the per-path counters above, but keyed by `chat_id`: every
/// test already uses a unique chat id, so concurrently running tests can no longer inflate one
/// another's deltas even when they never learn the on-disk path.
#[cfg(test)]
fn trajectory_metadata_disk_reads_by_chat(
) -> &'static StdMutex<std::collections::HashMap<String, usize>> {
    static READS: OnceLock<StdMutex<std::collections::HashMap<String, usize>>> = OnceLock::new();
    READS.get_or_init(|| StdMutex::new(std::collections::HashMap::new()))
}

#[cfg(test)]
fn record_trajectory_metadata_disk_read(chat_id: &str) {
    *trajectory_metadata_disk_reads_by_chat()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .entry(chat_id.to_string())
        .or_insert(0) += 1;
}

#[cfg(test)]
fn trajectory_metadata_disk_reads_for_chat(chat_id: &str) -> usize {
    trajectory_metadata_disk_reads_by_chat()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(chat_id)
        .copied()
        .unwrap_or(0)
}

/// Per-chat physical full-file rewrite counters, used only by tests.
///
/// Keyed by `chat_id` for the same reason as the metadata read counters above: the write happens
/// on a detached writer task, so a task-local scope would never observe it.
#[cfg(test)]
fn trajectory_physical_writes_by_chat(
) -> &'static StdMutex<std::collections::HashMap<String, usize>> {
    static WRITES: OnceLock<StdMutex<std::collections::HashMap<String, usize>>> = OnceLock::new();
    WRITES.get_or_init(|| StdMutex::new(std::collections::HashMap::new()))
}

#[cfg(test)]
fn record_trajectory_physical_write(chat_id: &str) {
    *trajectory_physical_writes_by_chat()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .entry(chat_id.to_string())
        .or_insert(0) += 1;
}

#[cfg(test)]
fn trajectory_physical_writes_for_chat(chat_id: &str) -> usize {
    trajectory_physical_writes_by_chat()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(chat_id)
        .copied()
        .unwrap_or(0)
}

fn is_known_trajectory_top_level_key(key: &str) -> bool {
    matches!(
        key,
        "id" | "title"
            | "model"
            | "model_contract_version"
            | "allow_mcp_tools"
            | "allow_skills_tools"
            | "generation_baseline"
            | "mode"
            | "tool_use"
            | "messages"
            | "created_at"
            | "updated_at"
            | "boost_reasoning"
            | "checkpoints_enabled"
            | "context_tokens_cap"
            | "auto_compression_cap"
            | "auto_compression_cap_pending"
            | "include_project_info"
            | "isTitleGenerated"
            | "auto_approve_editing_tools"
            | "auto_approve_dangerous_commands"
            | "autonomous_no_confirm"
            | "reasoning_effort"
            | "thinking_budget"
            | "temperature"
            | "frequency_penalty"
            | "max_tokens"
            | "previous_response_id"
            | "sent_provider_history"
            | "codex_developer_instructions"
            | "parallel_tool_calls"
            | "active_skill"
            | "active_skills"
            | "auto_enrichment_enabled"
            | "code_mode_enabled"
            | "buddy_meta"
            | "auto_compact_enabled"
            | "frozen_request_prefix"
            | "claude_code_identity"
            | "reactive_compact_attempts"
            | "wake_up_at"
            | "waiting_for_card_ids"
            | "pending_questions"
            | "native_decision_receipts"
            | "pending_browser_decision"
            | "pending_deliveries"
            | "dropped_deliveries"
            | "worktree"
            | "parent_id"
            | "link_type"
            | "root_chat_id"
            | "created_by"
            | "task_meta"
            | "goal"
            | "goal_ledger"
            | "goal_verification_blocked_until_ms"
            | "browser_meta"
            | "app_workspace"
            | "admission_scope"
            | "empty_prompt_governance"
            | "persistence"
            | INITIAL_PLANNER_CREATION_KEY
    )
}

fn preserve_chat_owner(
    object: &mut serde_json::Map<String, Value>,
    id: &str,
    existing: Option<&serde_json::Map<String, Value>>,
    new_owner: Option<&ChatOwnerId>,
) {
    object.shift_remove("created_by");
    if object
        .get("task_meta")
        .is_some_and(|value| !value.is_null())
        || object
            .get("parent_id")
            .is_some_and(|value| !value.is_null())
        || object
            .get("root_chat_id")
            .is_some_and(|value| !value.is_null() && value != id)
    {
        return;
    }
    let owner = match existing {
        Some(previous) => previous.get("created_by").and_then(Value::as_str),
        None => new_owner.map(ChatOwnerId::as_str),
    };
    if let Some(owner) = owner {
        object.insert("created_by".into(), json!(owner));
    }
}

fn preserve_existing_trajectory_metadata(
    trajectory: &mut serde_json::Value,
    existing: Option<&serde_json::Map<String, serde_json::Value>>,
) {
    let Some(existing) = existing else {
        return;
    };
    let Some(trajectory_object) = trajectory.as_object_mut() else {
        return;
    };
    if let Some(id) = existing.get("id").and_then(Value::as_str) {
        preserve_chat_owner(trajectory_object, id, Some(existing), None);
    }
    for (key, value) in existing {
        let preserve_browser_meta = key == "browser_meta" && !trajectory_object.contains_key(key);
        let preserve_unknown = !is_known_trajectory_top_level_key(key)
            && key != OBSOLETE_INSTANT_PROMPT_RECEIPTS_KEY
            && !trajectory_object.contains_key(key);
        if preserve_browser_meta || preserve_unknown {
            trajectory_object.insert(key.clone(), value.clone());
        }
    }
}

pub fn transitioned_task_meta(
    source: Option<crate::chat::types::TaskMeta>,
    target_mode: &str,
) -> Option<crate::chat::types::TaskMeta> {
    source.map(|mut meta| {
        if meta.role == "planner" && target_mode != "task_planner" {
            meta.role = "linked".to_string();
        }
        meta
    })
}

fn validate_task_trajectory_role(role: &str) -> Result<(), String> {
    match role {
        "planner" | "linked" | "agents" | "subchats" => Ok(()),
        _ => Err(format!("Invalid task trajectory role: {role}")),
    }
}

fn validate_task_agent_id(agent_id: Option<&str>) -> Result<(), String> {
    if let Some(agent_id) = agent_id {
        validate_trajectory_id(agent_id).map_err(|e| e.message)?;
    }
    Ok(())
}

async fn safe_task_dir(gcx: Arc<GlobalContext>, task_id: &str) -> Result<PathBuf, String> {
    crate::tasks::storage::validate_task_id(task_id)?;
    if crate::tasks::storage::bound_task_active() {
        let (task_dir, _guard) = crate::tasks::storage::locked_task_dir(gcx, task_id).await?;
        if !is_real_dir(&task_dir).await {
            return Err("Accepted task directory is not a real directory".into());
        }
        return Ok(task_dir);
    }
    for tasks_dir in get_all_task_roots(gcx).await {
        let candidate = tasks_dir.join(task_id);
        if is_real_dir(&candidate).await {
            return Ok(candidate);
        }
    }
    Err(format!("Task not found: {task_id}"))
}

async fn safe_task_trajectory_dir(
    gcx: Arc<GlobalContext>,
    task_meta: &super::types::TaskMeta,
) -> Result<PathBuf, String> {
    validate_task_trajectory_role(&task_meta.role)?;
    validate_task_agent_id(task_meta.agent_id.as_deref())?;
    let task_dir = safe_task_dir(gcx, &task_meta.task_id).await?;
    let traj_dir = crate::tasks::storage::get_task_trajectory_dir(
        &task_dir,
        &task_meta.role,
        task_meta.agent_id.as_deref(),
    );
    ensure_real_dir_tree(&traj_dir).await?;
    Ok(traj_dir)
}

async fn safe_new_task_trajectory_file(
    gcx: Arc<GlobalContext>,
    task_meta: &super::types::TaskMeta,
    chat_id: &str,
) -> Result<PathBuf, String> {
    let traj_dir = safe_task_trajectory_dir(gcx, task_meta).await?;
    safe_new_trajectory_file_in_dir(&traj_dir, chat_id).await
}

async fn safe_new_buddy_trajectory_file(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
) -> Result<PathBuf, String> {
    let buddy_dir = get_or_create_buddy_conversations_dir(gcx).await?;
    safe_new_trajectory_file_in_dir(&buddy_dir, chat_id).await
}

async fn ensure_legacy_flat_slot_is_safe(dir: &Path, chat_id: &str) -> Result<(), String> {
    let legacy_path = safe_new_trajectory_file_in_dir(dir, chat_id).await?;
    if is_real_file(&legacy_path).await {
        read_existing_trajectory_object(&legacy_path, chat_id).await?;
    }
    Ok(())
}

async fn safe_new_nested_trajectory_file(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
    root_chat_id: Option<&str>,
    link_type: Option<&str>,
) -> Result<PathBuf, String> {
    validate_trajectory_id(chat_id).map_err(|e| e.message)?;
    let base = normal_chat_trajectories_dir(gcx, link_type).await?;
    new_nested_trajectory_file_in(base, chat_id, root_chat_id).await
}

async fn new_nested_trajectory_file_in(
    base: PathBuf,
    chat_id: &str,
    root_chat_id: Option<&str>,
) -> Result<PathBuf, String> {
    ensure_legacy_flat_slot_is_safe(&base, chat_id).await?;
    let folder = chat_folder_name(chat_id, root_chat_id);
    let dir = base.join(folder);
    ensure_real_dir_tree(&dir).await?;
    safe_new_trajectory_file_in_dir(&dir, chat_id).await
}

async fn trajectory_source_path_is_allowed(gcx: Arc<GlobalContext>, path: &Path) -> bool {
    if !is_real_file(path).await {
        return false;
    }

    for root in get_all_trajectories_dirs(gcx.clone()).await {
        if canonical_child_path_under_root(&root, path).await.is_ok() {
            return true;
        }
    }
    for root in list_task_trajectory_dirs(&gcx).await {
        if canonical_child_path_under_root(&root, path).await.is_ok() {
            return true;
        }
    }
    if let Ok(root) = get_buddy_conversations_dir(gcx).await {
        if is_real_dir(&root).await && canonical_child_path_under_root(&root, path).await.is_ok() {
            return true;
        }
    }
    false
}

async fn resolve_trajectory_data_save_path(
    gcx: Arc<GlobalContext>,
    id: &str,
    data: &TrajectoryData,
) -> Result<PathBuf, String> {
    validate_trajectory_id(id).map_err(|e| e.message)?;
    if data.id != id {
        return Err("ID mismatch".to_string());
    }

    let task_meta_value = data.extra.get("task_meta").filter(|value| !value.is_null());
    let buddy_meta_present = data
        .extra
        .get("buddy_meta")
        .is_some_and(|value| !value.is_null());

    if task_meta_value.is_some() && buddy_meta_present {
        return Err("Trajectory cannot contain both task_meta and buddy_meta".to_string());
    }

    if let Some(value) = task_meta_value {
        let task_meta = serde_json::from_value::<super::types::TaskMeta>(value.clone())
            .map_err(|e| format!("Invalid task_meta: {}", e))?;
        return safe_new_task_trajectory_file(gcx.clone(), &task_meta, id).await;
    }

    if buddy_meta_present {
        return safe_new_buddy_trajectory_file(gcx.clone(), id).await;
    }

    if let Some(candidate) = find_normal_trajectory_file(gcx.clone(), id).await {
        return Ok(candidate.path);
    }
    let root_chat_id = data
        .extra
        .get("root_chat_id")
        .and_then(|value| value.as_str())
        .map(|value| value.to_string());
    let link_type = data.extra.get("link_type").and_then(Value::as_str);
    safe_new_nested_trajectory_file(gcx.clone(), id, root_chat_id.as_deref(), link_type).await
}

async fn title_generation_backing_file_matches(
    file_path: &Path,
    chat_id: &str,
    source: &TrajectorySourceIdentity,
) -> bool {
    let content = match fs::read_to_string(file_path).await {
        Ok(content) => content,
        Err(e) => {
            warn!(
                "Skipping title update for {}: failed to read backing trajectory: {}",
                file_path.display(),
                e
            );
            return false;
        }
    };
    let parsed = tokio::task::spawn_blocking(move || serde_json::from_str(&content)).await;
    let json: serde_json::Value = match parsed {
        Ok(Ok(json)) => json,
        Ok(Err(e)) => {
            warn!(
                "Skipping title update for {}: failed to parse backing trajectory: {}",
                file_path.display(),
                e
            );
            return false;
        }
        Err(e) => {
            warn!(
                "Skipping title update for {}: parse task failed: {}",
                file_path.display(),
                e
            );
            return false;
        }
    };
    if !trajectory_root_id_matches(&json, chat_id, file_path) {
        return false;
    }
    let actual_source = match TrajectorySourceIdentity::from_json(&json) {
        Ok(source) => source,
        Err(e) => {
            warn!(
                "Skipping title update for {}: backing trajectory source is invalid: {}",
                file_path.display(),
                e
            );
            return false;
        }
    };
    if &actual_source != source {
        warn!(
            "Skipping title update for {}: backing trajectory source mismatch, expected {:?}, found {:?}",
            file_path.display(),
            source,
            actual_source
        );
        return false;
    }
    true
}

fn repaired_created_at(raw_created_at: Option<&str>, transition_identity_repaired: bool) -> String {
    if transition_identity_repaired {
        if let Some(created_at) = raw_created_at {
            if parsed_rfc3339_utc(created_at).is_some() {
                return created_at.to_string();
            }
        }
        return chrono::Utc::now().to_rfc3339();
    }

    raw_created_at
        .map(ToString::to_string)
        .unwrap_or_else(|| chrono::Utc::now().to_rfc3339())
}

fn parse_worktree_meta(value: &serde_json::Value) -> Option<WorktreeMeta> {
    if value.is_null() {
        return None;
    }
    serde_json::from_value(value.clone()).ok()
}

fn trajectory_worktree_from_extra(
    extra: &serde_json::Map<String, serde_json::Value>,
) -> Option<WorktreeMeta> {
    extra.get("worktree").and_then(parse_worktree_meta)
}

fn sanitize_worktree_extra(
    extra: &mut serde_json::Map<String, serde_json::Value>,
) -> Option<WorktreeMeta> {
    let Some(value) = extra.get("worktree") else {
        return None;
    };
    if value.is_null() {
        extra.remove("worktree");
        return None;
    }
    match serde_json::from_value::<WorktreeMeta>(value.clone()) {
        Ok(worktree) => Some(worktree),
        Err(e) => {
            warn!("Ignoring invalid trajectory worktree metadata: {}", e);
            extra.remove("worktree");
            None
        }
    }
}

async fn worktree_service_from_gcx(
    app: AppState,
    requested_source_root: Option<&Path>,
) -> Result<WorktreeService, String> {
    let cache_dir = app.paths.cache_dir.clone();
    let project_dirs = get_project_dirs(app.gcx.clone()).await;
    if project_dirs.is_empty() {
        return Err("No project root available".to_string());
    }
    let source_root = match requested_source_root {
        Some(requested) => {
            let requested = tokio::fs::canonicalize(requested).await.map_err(|e| {
                format!(
                    "Failed to resolve worktree source root '{}': {}",
                    requested.display(),
                    e
                )
            })?;
            let requested = dunce::simplified(&requested).to_path_buf();
            let mut matches = false;
            for dir in &project_dirs {
                if tokio::fs::canonicalize(dir)
                    .await
                    .map(|canonical| dunce::simplified(&canonical).to_path_buf() == requested)
                    .unwrap_or(false)
                {
                    matches = true;
                    break;
                }
            }
            if !matches {
                return Err("Worktree source root is not a current workspace directory".to_string());
            }
            requested
        }
        None => project_dirs[0].clone(),
    };
    WorktreeService::new_async(cache_dir, source_root).await
}

async fn validate_loaded_worktree_strict(
    app: AppState,
    chat_id: &str,
    worktree: WorktreeMeta,
) -> Option<WorktreeMeta> {
    let service =
        match worktree_service_from_gcx(app.clone(), Some(&worktree.source_workspace_root)).await {
            Ok(service) => service,
            Err(e) => {
                warn!(
                    "Ignoring trajectory worktree metadata for chat {}: {}",
                    chat_id, e
                );
                return None;
            }
        };
    match service.validate_worktree_meta_strict(&worktree).await {
        Ok(validated) => Some(validated),
        Err(e) => {
            debug!(
                "Ignoring untrusted trajectory worktree metadata for chat {}: {}",
                chat_id, e
            );
            None
        }
    }
}

async fn validate_loaded_legacy_task_agent_worktree(
    app: AppState,
    chat_id: &str,
    worktree: WorktreeMeta,
) -> Option<WorktreeMeta> {
    let service =
        match worktree_service_from_gcx(app.clone(), Some(&worktree.source_workspace_root)).await {
            Ok(service) => service,
            Err(e) => {
                warn!(
                    "Ignoring legacy task-agent worktree metadata for chat {}: {}",
                    chat_id, e
                );
                return None;
            }
        };
    match service
        .validate_legacy_task_agent_worktree_meta(&worktree)
        .await
    {
        Ok(validated) => Some(validated),
        Err(e) => {
            warn!(
                "Ignoring untrusted legacy task-agent worktree metadata for chat {}: {}",
                chat_id, e
            );
            None
        }
    }
}

async fn synthesize_legacy_task_agent_worktree(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
    task_meta: Option<&super::types::TaskMeta>,
) -> Option<WorktreeMeta> {
    let task_meta = task_meta?;
    if task_meta.role != "agents" {
        return None;
    }

    let source_workspace_root = get_project_dirs(gcx.clone()).await.into_iter().next();
    let task_record = crate::tasks::storage::load_task_meta(gcx.clone(), &task_meta.task_id)
        .await
        .ok();
    let board = crate::tasks::storage::load_board(gcx, &task_meta.task_id)
        .await
        .ok()?;

    let card = if let Some(card_id) = task_meta.card_id.as_deref() {
        board.cards.iter().find(|card| card.id == card_id)?
    } else {
        board
            .cards
            .iter()
            .find(|card| card.agent_chat_id.as_deref() == Some(chat_id))?
    };
    if card.agent_chat_id.as_deref() != Some(chat_id) {
        return None;
    }
    if let Some(agent_id) = task_meta.agent_id.as_deref() {
        if card.assignee.as_deref() != Some(agent_id) {
            return None;
        }
    }

    let root = PathBuf::from(card.agent_worktree.as_ref()?);
    let source_workspace_root = source_workspace_root.unwrap_or_else(|| root.clone());
    let id = card
        .agent_worktree_name
        .clone()
        .or_else(|| {
            root.file_name()
                .and_then(|name| name.to_str())
                .map(|name| name.to_string())
        })
        .unwrap_or_else(|| format!("{}-{}", task_meta.task_id, card.id));

    Some(WorktreeMeta {
        id,
        kind: "task_agent".to_string(),
        root,
        source_workspace_root: source_workspace_root.clone(),
        repo_root: source_workspace_root,
        branch: card.agent_branch.clone(),
        base_branch: if card.base_branch.is_some() || card.base_commit.is_some() {
            card.base_branch.clone()
        } else {
            task_record
                .as_ref()
                .and_then(|meta| meta.base_branch.clone())
        },
        base_commit: if card.base_branch.is_some() || card.base_commit.is_some() {
            card.base_commit.clone()
        } else {
            task_record
                .as_ref()
                .and_then(|meta| meta.base_commit.clone())
        },
        task_id: Some(task_meta.task_id.clone()),
        card_id: Some(card.id.clone()),
        agent_id: task_meta.agent_id.clone().or_else(|| card.assignee.clone()),
        enforce: true,
    })
}

fn trajectory_root_id_matches(t: &serde_json::Value, chat_id: &str, path: &Path) -> bool {
    match t.get("id").and_then(|value| value.as_str()) {
        Some(id) if id == chat_id => true,
        Some(id) => {
            warn!(
                "Rejecting trajectory {}: JSON id mismatch, expected {}, found {}",
                path.display(),
                chat_id,
                id
            );
            false
        }
        None => {
            warn!(
                "Rejecting trajectory {}: missing or non-string JSON id for requested chat {}",
                path.display(),
                chat_id
            );
            false
        }
    }
}

fn trajectory_candidate_has_minimum_schema(
    t: &serde_json::Value,
    chat_id: &str,
    path: &Path,
) -> bool {
    let Some(root) = t.as_object() else {
        warn!(
            "Rejecting trajectory {}: JSON root must be an object for requested chat {}",
            path.display(),
            chat_id
        );
        return false;
    };
    if !trajectory_root_id_matches(t, chat_id, path) {
        return false;
    }
    if root
        .get("messages")
        .is_some_and(|messages| messages.is_array())
    {
        return true;
    }
    warn!(
        "Rejecting trajectory {}: missing or non-array JSON messages for requested chat {}",
        path.display(),
        chat_id
    );
    false
}

pub(crate) fn trajectory_path_stem_matches_id(path: &Path, id: &str) -> bool {
    let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
        return false;
    };
    if stem == id {
        return true;
    }
    warn!(
        "Ignoring trajectory {} in list: filename id mismatch, expected {}, found {}",
        path.display(),
        stem,
        id
    );
    false
}

pub fn trajectory_project_root(path: &Path) -> Option<PathBuf> {
    let mut parent = path.parent();
    while let Some(dir) = parent {
        if dir.file_name().and_then(|name| name.to_str()) == Some("trajectories") {
            let refact_dir = dir.parent()?;
            if refact_dir.file_name().and_then(|name| name.to_str()) == Some(".refact") {
                return refact_dir.parent().map(Path::to_path_buf);
            }
            return None;
        }
        parent = dir.parent();
    }
    None
}

pub(crate) fn could_be_legacy_planner_copy(mode: &str, link_type: Option<&str>) -> bool {
    matches!(link_type, Some("mode_transition" | "handoff"))
        && !mode.trim().is_empty()
        && crate::yaml_configs::customization_registry::map_legacy_mode_to_id(mode)
            != "task_planner"
}

pub(crate) fn is_legacy_planner_copy(
    board: &crate::tasks::types::TaskBoard,
    chat_id: &str,
) -> bool {
    board
        .owner_chat_id
        .as_deref()
        .is_some_and(|owner| !owner.is_empty() && owner != chat_id)
        && !board
            .reviewer_chat_ids
            .iter()
            .any(|reviewer| reviewer == chat_id)
}

pub(crate) async fn normalize_legacy_planner_copy(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
    mode: &str,
    link_type: Option<&str>,
    task_meta: &mut Option<TaskMeta>,
) {
    let Some(meta) = task_meta.as_mut().filter(|meta| meta.role == "planner") else {
        return;
    };
    if !could_be_legacy_planner_copy(mode, link_type) {
        return;
    }
    let Ok(board) = crate::tasks::storage::load_board_unlocked(gcx, &meta.task_id).await else {
        return;
    };
    if is_legacy_planner_copy(&board, chat_id) {
        meta.role = "linked".into();
    }
}

pub(super) async fn load_trajectory_candidate(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
    candidate: ValidTrajectoryCandidate,
) -> Option<LoadedTrajectory> {
    load_trajectory_candidate_with_delivery_view(gcx, chat_id, candidate, false).await
}

async fn load_trajectory_candidate_with_delivery_view(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
    candidate: ValidTrajectoryCandidate,
    durable_deliveries: bool,
) -> Option<LoadedTrajectory> {
    let (path, value, pin) = pin_trajectory_candidate(candidate).await?;
    load_pinned_trajectory(gcx, chat_id, path, value, pin, durable_deliveries).await
}

/// The candidate's path, document and the pin of the bytes it was read from (hashed once, when
/// they were read).
async fn pin_trajectory_candidate(
    candidate: ValidTrajectoryCandidate,
) -> Option<(PathBuf, Value, super::persistence::FilePin)> {
    Some((candidate.path, candidate.json, candidate.pin))
}

async fn load_pinned_trajectory(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
    traj_path: PathBuf,
    mut t: Value,
    source_pin: super::persistence::FilePin,
    durable_deliveries: bool,
) -> Option<LoadedTrajectory> {
    let created_by = stored_chat_owner(t.get("created_by"))
        .map_err(|error| warn!(%chat_id, %error, "Invalid trajectory creator"))
        .ok()?;
    let app = AppState::from_gcx(gcx.clone()).await;
    let persistence = t
        .as_object_mut()
        .and_then(|t| t.remove("persistence"))
        .and_then(|value| serde_json::from_value(value).ok());

    let roots = crate::files_correction::get_unscoped_project_dirs(gcx.clone()).await;
    let restore_chat_id = chat_id.to_string();
    let is_task_planner = t["mode"].as_str() == Some("task_planner")
        && t["task_meta"]["role"].as_str() == Some("planner");

    let messages_value = t
        .as_object_mut()
        .and_then(|object| object.remove("messages"))
        .unwrap_or_default();
    let persisted_goal_value = t.as_object_mut().and_then(|object| object.remove("goal"));
    let goal_ledger_value = t
        .as_object_mut()
        .and_then(|object| object.remove("goal_ledger"));
    let pending_deliveries = t
        .as_object_mut()
        .and_then(|object| object.remove("pending_deliveries"))
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default();
    let dropped_deliveries: Vec<refact_core::chat_types::DeliveryStatusRecord> = t
        .as_object_mut()
        .and_then(|object| object.remove("dropped_deliveries"))
        .and_then(|value| {
            serde_json::from_value::<Vec<refact_core::chat_types::DeliveryStatusRecord>>(value).ok()
        })
        .unwrap_or_default();
    let (messages, goal_ledger, goal): (
        Vec<ChatMessage>,
        Vec<GoalLedgerEntry>,
        Option<GoalSnapshot>,
    ) = tokio::task::spawn_blocking(move || {
        // Nested reconstruction payloads stay opaque in `extra` during load.
        // Invalid boundaries remain browsable and are rejected only by the send
        // projection. Never replace a failed transcript parse with empty history.
        let mut messages: Vec<ChatMessage> = match parse_stored_messages(messages_value) {
            Ok(messages) => messages,
            Err(error) => {
                tracing::warn!(%error, "Invalid stored trajectory messages; refusing empty-history fallback");
                return None;
            }
        };
        if let Some(first) = messages.first_mut().filter(|message| {
            is_task_planner && message.role == "assistant" && message.tool_calls.is_none()
                && message.content.content_text_only() == PLANNER_GREETING
        }) {
            *first = planner_greeting(first.message_id.clone());
        }
        fix_tool_call_indexes(&mut messages);

        for (message_index, msg) in messages.iter_mut().enumerate() {
            if msg.message_id.is_empty() {
                let role = msg.role.clone();
                let content = msg.content.content_text_only();
                let source = msg
                    .extra
                    .get("event")
                    .and_then(|event| event.get("source"))
                    .and_then(|source| source.as_str())
                    .unwrap_or_default();
                msg.message_id = format!(
                    "legacy:{}:{:x}",
                    role,
                    md5::compute(
                        format!("{message_index}\n{role}\n{source}\n{content}").as_bytes()
                    )
                );
            }

            if let Some(tool_calls) = &msg.tool_calls {
                let filtered: Vec<_> = tool_calls
                    .iter()
                    .filter(|tc| !tc.function.name.is_empty())
                    .cloned()
                    .collect();

                if filtered.len() != tool_calls.len() {
                    tracing::warn!(
                        "Filtered out {} tool call(s) with empty names from message {}",
                        tool_calls.len() - filtered.len(),
                        msg.message_id
                    );
                }

                msg.tool_calls = if filtered.is_empty() {
                    None
                } else {
                    Some(filtered)
                };
            }
        }
        let mut persisted_goal_value = persisted_goal_value;
        let mut goal_ledger_value = goal_ledger_value;
        let legacy_budget = persisted_goal_value.as_ref().and_then(|goal| goal.get("budget"))
            .or_else(|| messages.iter().rev().find_map(|message| message.extra.get("goal").and_then(|goal| goal.get("budget"))));
        if let Some(budget) = legacy_budget.filter(|budget| budget.get("supervised").is_none()) {
            let parsed = serde_json::from_value::<refact_chat_api::GoalBudget>(budget.clone()).ok();
            if let Some(parsed) = parsed.filter(goal_budget_has_hard_limits_for_load) {
                for root in roots {
                    let Ok(identity) = refact_buddy_core::operator_types::project_identity(&root) else { continue; };
                    let native = match crate::wiring::buddy::retained_supervision_budget(&root, &identity, &restore_chat_id) {
                        Ok(native) => native,
                        Err(error) => { tracing::warn!(%error, "cannot classify retained native goal budget; native runtime grants remain unchanged"); continue; }
                    };
                    if native.as_ref().is_some_and(|native| native.same_limits(&parsed)) {
                        for message in &mut messages {
                            if let Some(budget) = message.extra.get_mut("goal").and_then(|goal| goal.get_mut("budget")).and_then(Value::as_object_mut) {
                                budget.insert("supervised".into(), Value::Bool(true));
                            }
                        }
                        if let Some(budget) = persisted_goal_value.as_mut().and_then(|goal| goal.get_mut("budget")).and_then(Value::as_object_mut) {
                            budget.insert("supervised".into(), Value::Bool(true));
                        }
                        for entry in goal_ledger_value.as_mut().and_then(Value::as_array_mut).into_iter().flatten() {
                            if let Some(budget) = entry.get_mut("budget").and_then(Value::as_object_mut) {
                                budget.insert("supervised".into(), Value::Bool(true));
                            }
                        }
                        break;
                    }
                }
            }
        }
        let persisted_goal: Option<GoalSnapshot> = persisted_goal_value
            .and_then(|value| serde_json::from_value(value).ok())
            .map(clamp_goal_snapshot_for_load);
        let goal_ledger: Vec<GoalLedgerEntry> = goal_ledger_value
            .and_then(|value| value.as_array().cloned())
            .map(|entries| {
                entries
                    .into_iter()
                    .filter_map(|entry| match serde_json::from_value(entry) {
                        Ok(parsed) => Some(parsed),
                        Err(error) => {
                            tracing::warn!("skipping unrecognized goal_ledger entry: {error}");
                            None
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        let ledger_prior = refact_chat_api::reduce_goal_ledger(&goal_ledger).map(|state| {
            let mut seed = persisted_goal.clone().unwrap_or_else(|| GoalSnapshot {
                version: state.version,
                budget: state.budget.clone(),
                ..Default::default()
            });
            state.apply_to_snapshot(&mut seed);
            seed
        });
        let goal_prior = match (persisted_goal, ledger_prior) {
            (Some(mut snapshot), Some(ledger)) if snapshot.version == ledger.version => {
                snapshot.work_progress = ledger.work_progress;
                Some(snapshot)
            }
            (snapshot, ledger) => snapshot.or(ledger),
        };
        let goal = super::session::goal_snapshot_from_messages(&messages, goal_prior.as_ref())
            .or(goal_prior)
            .map(clamp_goal_snapshot_for_load);
        Some((messages, goal_ledger, goal))
    })
    .await
    .map_err(|e| {
        warn!(
            "Failed to deserialize trajectory messages for chat {}: {}",
            chat_id, e
        );
    })
    .ok()??;

    let mut task_meta: Option<super::types::TaskMeta> = t
        .get("task_meta")
        .and_then(|v| serde_json::from_value(v.clone()).ok());
    normalize_legacy_planner_copy(
        gcx.clone(),
        chat_id,
        t.get("mode")
            .and_then(|value| value.as_str())
            .unwrap_or_default(),
        t.get("link_type").and_then(|value| value.as_str()),
        &mut task_meta,
    )
    .await;

    let worktree = if let Some(candidate) = t.get("worktree").and_then(parse_worktree_meta) {
        validate_loaded_worktree_strict(app.clone(), chat_id, candidate).await
    } else if let Some(candidate) =
        synthesize_legacy_task_agent_worktree(gcx.clone(), chat_id, task_meta.as_ref()).await
    {
        validate_loaded_legacy_task_agent_worktree(app.clone(), chat_id, candidate).await
    } else {
        None
    };

    let wake_up_at = t
        .get("wake_up_at")
        .and_then(|v| serde_json::from_value(v.clone()).ok());

    let waiting_for_card_ids: Vec<String> = t
        .get("waiting_for_card_ids")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let goal_verification_blocked_until_ms = t
        .get("goal_verification_blocked_until_ms")
        .and_then(|v| v.as_u64());
    let native_decision_receipts = t
        .get("native_decision_receipts")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let pending_questions = t
        .get("pending_questions")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let pending_browser_decision = t
        .get("pending_browser_decision")
        .and_then(|v| serde_json::from_value(v.clone()).ok());

    let parent_id = t
        .get("parent_id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let link_type = t
        .get("link_type")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let root_chat_id = t
        .get("root_chat_id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let previous_response_id = t
        .get("previous_response_id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let frozen_request_prefix_value = t.get("frozen_request_prefix").filter(|v| !v.is_null());
    let loaded_frozen_request_prefix =
        frozen_request_prefix_value.and_then(|v| serde_json::from_value(v.clone()).ok());
    let claude_code_identity_value = t.get("claude_code_identity").filter(|v| !v.is_null());
    let provider_state_present =
        previous_response_id.is_some() || claude_code_identity_value.is_some();
    let (frozen_request_prefix, transition_prefix_repaired) = repair_transition_frozen_prefix(
        link_type.as_deref(),
        &messages,
        loaded_frozen_request_prefix,
        raw_frozen_prefix_has_tools(frozen_request_prefix_value),
        t.get("created_at").and_then(|v| v.as_str()),
        provider_state_present,
    );
    let claude_code_identity = if transition_prefix_repaired {
        None
    } else {
        claude_code_identity_value.and_then(|v| serde_json::from_value(v.clone()).ok())
    };
    let previous_response_id = if transition_prefix_repaired {
        None
    } else {
        previous_response_id
    };

    let thread = ThreadParams {
        admission_scope: None,
        created_by,
        id: chat_id.to_string(),
        title: t
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("New Chat")
            .to_string(),
        model: t
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        model_contract_version: t.get("model_contract_version").and_then(|v| v.as_u64()).unwrap_or_default(),
        allow_mcp_tools: t.get("allow_mcp_tools").and_then(|v| v.as_bool()).unwrap_or(true),
        allow_skills_tools: t.get("allow_skills_tools").and_then(|v| v.as_bool()).unwrap_or(true),
        generation_baseline: t
            .get("generation_baseline")
            .and_then(|value| serde_json::from_value(value.clone()).ok()),
        mode: crate::yaml_configs::customization_registry::map_legacy_mode_to_id(
            // Very old snapshots may only have tool_use. Keep the legacy restriction.
            t.get("mode").and_then(|v| v.as_str()).filter(|id| !id.trim().is_empty())
                .or_else(|| t.get("tool_use").and_then(|v| v.as_str()).filter(|id| !id.trim().is_empty()))
                .unwrap_or("agent"),
        ).to_owned(),
        tool_use: t
            .get("tool_use")
            .and_then(|v| v.as_str())
            .unwrap_or("agent")
            .to_string(),
        boost_reasoning: t.get("boost_reasoning").and_then(|v| v.as_bool()),
        context_tokens_cap: t
            .get("context_tokens_cap")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize),
        auto_compression_cap_pending: t
            .get("auto_compression_cap_pending")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        recovery_policy: t
            .get("recovery_policy")
            .and_then(|v| serde_json::from_value(v.clone()).ok()),
        auto_compression_cap: t
            .get("auto_compression_cap")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize),
        include_project_info: t
            .get("include_project_info")
            .and_then(|v| v.as_bool())
            .unwrap_or(true),
        is_title_generated: t
            .get("isTitleGenerated")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        auto_approve_editing_tools: t
            .get("auto_approve_editing_tools")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        auto_approve_dangerous_commands: t
            .get("auto_approve_dangerous_commands")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        autonomous_no_confirm: t
            .get("autonomous_no_confirm")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        task_meta,
        worktree,
        parent_id,
        link_type,
        root_chat_id,
        reasoning_effort: t
            .get("reasoning_effort")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        thinking_budget: t
            .get("thinking_budget")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize),
        temperature: t
            .get("temperature")
            .and_then(|v| v.as_f64())
            .map(|n| n as f32),
        frequency_penalty: t
            .get("frequency_penalty")
            .and_then(|v| v.as_f64())
            .map(|n| n as f32),
        max_tokens: t
            .get("max_tokens")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize),
        parallel_tool_calls: t.get("parallel_tool_calls").and_then(|v| v.as_bool()),

        previous_response_id,
        sent_provider_history: if transition_prefix_repaired {
            None
        } else {
            t.get("sent_provider_history")
                .and_then(|value| serde_json::from_value(value.clone()).ok())
        },

        codex_developer_instructions: transition_prefix_repaired
            || t.get("codex_developer_instructions")
                .and_then(|v| v.as_bool())
                == Some(true),
        browser_meta: t
            .get("browser_meta")
            .and_then(|v| serde_json::from_value(v.clone()).ok()),

        active_skill: t
            .get("active_skill")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        active_skills: t.get("active_skills").and_then(|v| serde_json::from_value(v.clone()).ok()),
        skills_status: None,

        auto_enrichment_enabled: t.get("auto_enrichment_enabled").and_then(|v| v.as_bool()),
        code_mode_enabled: t.get("code_mode_enabled").and_then(|v| v.as_bool()),

        buddy_meta: t
            .get("buddy_meta")
            .and_then(|v| serde_json::from_value(v.clone()).ok()),

        auto_compact_enabled: t.get("auto_compact_enabled").and_then(|v| v.as_bool()),
        frozen_request_prefix,
        claude_code_identity,
        app_workspace: super::app_workspace::stored_app_workspace_from_value(
            t.get("app_workspace"),
        ),
        // Runtime-only: saves strip this key and loads ignore injected values
        // (pinned by `reactive_compact_attempts_is_runtime_only_not_persisted`),
        // so a stale in-flight retry counter can never survive a reload.
        reactive_compact_attempts: None,
    };

    let auto_approve_editing_tools_present = t
        .get("auto_approve_editing_tools")
        .and_then(|v| v.as_bool())
        .is_some();
    let auto_approve_dangerous_commands_present = t
        .get("auto_approve_dangerous_commands")
        .and_then(|v| v.as_bool())
        .is_some();

    let created_at = repaired_created_at(
        t.get("created_at").and_then(|v| v.as_str()),
        transition_prefix_repaired,
    );

    let updated_at = t
        .get("updated_at")
        .and_then(|v| v.as_str())
        .unwrap_or(&created_at)
        .to_string();

    let pending_deliveries =
        if let Some(agent_id) = app.agents.find_agent_id_by_child_chat_id(chat_id).await {
            if !durable_deliveries && app.agents.has_runtime(&agent_id).await {
                Vec::new()
            } else {
                pending_deliveries
            }
        } else {
            pending_deliveries
        };

    let mut recovery: Option<refact_core::recovery::RecoveryRecord> = t
        .get("recovery")
        .and_then(|v| serde_json::from_value(v.clone()).ok());
    if let Some(record) = &mut recovery {
        record.interrupt_on_reload();
        record.latest_error.raw_error =
            super::diagnostics::safe_provider_error_diagnostic(&record.latest_error.raw_error);
        for attempt in &mut record.attempts {
            if let Some(error) = &mut attempt.error {
                error.raw_error =
                    super::diagnostics::safe_provider_error_diagnostic(&error.raw_error);
            }
        }
    }
    if recovery
        .as_ref()
        .is_some_and(|record| super::recovery::superseded_by_later_turn(record, &messages))
    {
        recovery = None;
    }
    Some(LoadedTrajectory {
        persistence,
        source_pin,
        recovery,
        pending_deliveries,
        dropped_deliveries,
        goal_ledger,
        goal_verification_blocked_until_ms,
        pending_questions,
        native_decision_receipts,
        pending_browser_decision,
        source_path: traj_path,
        transition_inactive: t[INITIAL_PLANNER_CREATION_KEY].as_str() == Some(INACTIVE_TRANSITION),
        initial_planner_creation: matches!(
            t[INITIAL_PLANNER_CREATION_KEY].as_str(),
            Some(NON_OWNING_PLANNER_CREATION | PLANNER_BOOTSTRAP_CREATION | INACTIVE_TRANSITION)
        ),
        messages,
        thread,
        goal,
        created_at,
        updated_at,
        wake_up_at,
        waiting_for_card_ids,
        auto_approve_editing_tools_present,
        auto_approve_dangerous_commands_present,
        transition_identity_repaired: transition_prefix_repaired,
        admission_scope: t
            .get("admission_scope")
            .and_then(|value| serde_json::from_value(value.clone()).ok()),
        empty_prompt_governance: t
            .get("empty_prompt_governance")
            .and_then(|value| serde_json::from_value(value.clone()).ok()),
    })
}

pub(crate) async fn snapshot_target_path(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
    task_meta: Option<&TaskMeta>,
    buddy: bool,
    root_chat_id: Option<&str>,
    link_type: Option<&str>,
) -> Result<PathBuf, String> {
    if let Some(task_meta) = task_meta {
        return safe_new_task_trajectory_file(gcx, task_meta, chat_id).await;
    }
    if buddy {
        return safe_new_buddy_trajectory_file(gcx, chat_id).await;
    }
    if let Some(existing) = find_normal_snapshot_file(
        gcx.clone(),
        chat_id,
        root_chat_id,
        !is_internal_trace_link_type(link_type),
    )
    .await
    {
        return Ok(existing.path);
    }
    safe_new_nested_trajectory_file(gcx, chat_id, root_chat_id, link_type).await
}

pub(super) struct InvalidWorkerBacking;

pub(super) async fn find_session_restore_candidate(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
) -> Result<Option<ValidTrajectoryCandidate>, InvalidWorkerBacking> {
    READ_ONLY_WORKSPACE_LOOKUP
        .scope((), find_trajectory_candidate_with_worker_refusal(gcx, chat_id, true))
        .await
}

async fn has_unsafe_worker_leaf(gcx: Arc<GlobalContext>, chat_id: &str) -> bool {
    let roots = get_all_task_roots(gcx).await;
    let name = format!("{chat_id}.json");
    tokio::task::spawn_blocking(move || {
        task_trajectory_containers_sync(&roots).into_iter().any(|container| {
            let agents = container.join("agents");
            task_trajectory_dirs_in_container_sync(&container).into_iter()
                .filter(|dir| dir.starts_with(&agents))
                .any(|dir| match std::fs::symlink_metadata(dir.join(&name)) {
                    Ok(meta) => !meta.is_file() || meta.file_type().is_symlink(),
                    Err(error) => error.kind() != std::io::ErrorKind::NotFound,
                })
        })
    }).await.unwrap_or(true)
}

async fn is_worker_backing(gcx: Arc<GlobalContext>, path: &Path) -> bool {
    let roots = get_all_task_roots(gcx).await;
    task_trajectory_context_from_path(path, &roots).is_some_and(|(_, role, _)| role == "agents")
}

impl ValidTrajectoryCandidate {
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) async fn is_worker_backing(&self, gcx: Arc<GlobalContext>) -> bool {
        is_worker_backing(gcx, &self.path).await
    }

    pub(super) fn task_meta(&self) -> Option<TaskMeta> {
        self.json.get("task_meta").and_then(|value| serde_json::from_value(value.clone()).ok())
    }

    pub(super) fn parent_id(&self) -> Option<&str> {
        self.json.get("parent_id").and_then(serde_json::Value::as_str)
    }

    pub(super) fn link_type(&self) -> Option<&str> {
        self.json.get("link_type").and_then(serde_json::Value::as_str)
    }
}

pub(super) fn stored_chat_owner(value: Option<&Value>) -> Result<Option<ChatOwnerId>, String> {
    value
        .filter(|value| !value.is_null())
        .map(ChatOwnerId::deserialize)
        .transpose()
        .map_err(|error| error.to_string())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatAccessMetadata {
    pub id: String,
    pub title: String,
    pub created_by: Option<ChatOwnerId>,
    pub root_chat_id: Option<String>,
    pub parent_id: Option<String>,
    pub task_id: Option<String>,
    pub source_path: PathBuf,
}

impl ChatAccessMetadata {
    fn validated(mut self, task_roots: &[PathBuf]) -> Result<Self, String> {
        for id in [
            Some(&self.id),
            self.root_chat_id.as_ref(),
            self.parent_id.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            validate_trajectory_id(id).map_err(|error| error.message)?;
        }
        if !trajectory_path_stem_matches_id(&self.source_path, &self.id) {
            return Err("Trajectory path does not match the chat ID".into());
        }
        if let Some((task_id, _, _)) =
            task_trajectory_context_from_path(&self.source_path, task_roots)
        {
            if self.task_id.as_ref().is_some_and(|id| id != &task_id) {
                return Err("Trajectory task does not match its directory".into());
            }
            self.task_id = Some(task_id);
        }
        if let Some(task_id) = &self.task_id {
            crate::tasks::storage::validate_task_id(task_id)?;
        }
        Ok(self)
    }
}

async fn chat_access_dirs(gcx: &Arc<GlobalContext>) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let indexed = list_trajectory_dirs(gcx).await;
    let mut all = indexed.clone();
    all.extend(list_chat_folder_dirs(gcx).await);
    if let Ok(buddy) = get_buddy_conversations_dir(gcx.clone()).await {
        if is_real_dir(&buddy).await {
            all.push(buddy);
        }
    }
    all.sort_unstable();
    all.dedup();
    (indexed, all)
}

pub async fn load_chat_access_metadata(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
) -> Result<Option<ChatAccessMetadata>, String> {
    validate_trajectory_id(chat_id).map_err(|error| error.message)?;
    let (_, dirs) = chat_access_dirs(&gcx).await;
    let mut paths = READ_ONLY_WORKSPACE_LOOKUP
        .scope((), existing_trajectory_paths_in_dirs(dirs, chat_id))
        .await;
    let Some(source_path) = paths.pop() else {
        return Ok(None);
    };
    if !paths.is_empty() {
        return Err("Ambiguous chat: multiple saved trajectories".into());
    }
    #[derive(Deserialize)]
    struct Metadata<'a> {
        id: String,
        #[serde(default)]
        title: String,
        created_by: Option<ChatOwnerId>,
        root_chat_id: Option<String>,
        parent_id: Option<String>,
        task_meta: Option<TaskMeta>,
        #[serde(borrow)]
        messages: &'a serde_json::value::RawValue,
    }
    let meta = tokio::task::spawn_blocking(move || {
        let text = std::fs::read_to_string(&source_path).map_err(|error| error.to_string())?;
        let data: Metadata<'_> = serde_json::from_str(&text).map_err(|error| error.to_string())?;
        if !data.messages.get().starts_with('[') {
            return Err("Invalid trajectory messages".to_string());
        }
        Ok(ChatAccessMetadata {
            id: data.id,
            title: trajectory_meta_title(&data.title),
            created_by: data.created_by,
            root_chat_id: data.root_chat_id,
            parent_id: data.parent_id,
            task_id: data.task_meta.map(|meta| meta.task_id),
            source_path,
        })
    })
    .await
    .map_err(|error| error.to_string())??;
    if meta.id != chat_id {
        return Err("Trajectory ID mismatch".into());
    }
    meta.validated(&get_all_task_roots(gcx).await).map(Some)
}

// The history index intentionally coalesces duplicate IDs. Access must not choose a winner.
fn unambiguous_chat_files(
    dirs: Vec<PathBuf>,
) -> std::io::Result<std::collections::HashMap<String, Option<PathBuf>>> {
    let mut files = std::collections::HashMap::new();
    for dir in dirs {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json")
                || !entry.file_type()?.is_file()
            {
                continue;
            }
            if let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) {
                files
                    .entry(id.to_owned())
                    .and_modify(|row| *row = None)
                    .or_insert(Some(path));
            }
        }
    }
    Ok(files)
}

pub async fn list_chat_access_metadata(
    gcx: Arc<GlobalContext>,
) -> Result<Vec<ChatAccessMetadata>, String> {
    let app = AppState::from_gcx(gcx.clone()).await;
    let task_roots = get_all_task_roots(gcx.clone()).await;
    let (indexed, dirs) = chat_access_dirs(&gcx).await;
    let files = tokio::task::spawn_blocking(move || unambiguous_chat_files(dirs))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;
    let mut rows = Vec::new();
    for dir in indexed {
        let Some(entries) = list_trajectory_entries_for_listing(
            &app,
            &dir,
            false,
            trajectory_index::TrajectoryIndexListingCaller::AllTrajectoriesMetadata,
        )
        .await?
        else {
            continue;
        };
        for entry in entries.iter() {
            use trajectory_index::TrajectoryIndexSource;
            let source_path = trajectory_index::trajectory_file_path_for_entry(&dir, entry);
            if files.get(&entry.id).and_then(Option::as_ref) != Some(&source_path) {
                continue;
            }
            let task_id = match &entry.source {
                TrajectoryIndexSource::Task {
                    task_id, ..
                } => Some(task_id.clone()),
                TrajectoryIndexSource::Buddy => continue,
                TrajectoryIndexSource::Normal => None,
            };
            let row = ChatAccessMetadata {
                id: entry.id.clone(),
                title: entry.title.clone(),
                created_by: entry.created_by.clone(),
                root_chat_id: entry.root_chat_id.clone(),
                parent_id: entry.parent_id.clone(),
                task_id,
                source_path,
            };
            match row.validated(&task_roots) {
                Ok(row) => rows.push(row),
                Err(error) => warn!(%error, "Ignoring invalid chat access metadata"),
            }
        }
    }
    Ok(rows)
}

/// Offline picker membership uses current source files, not cached/indexed owner rows.
/// Only ordinary top-level chats can independently establish membership.
pub(crate) async fn stored_project_chat_owner(root: &Path, account: &str) -> Result<bool, String> {
    let base = root.join(".refact/trajectories");
    if !real_dir_tree_exists(&base).await? {
        return Ok(false);
    }
    let task_root = root.join(".refact/tasks");
    let has_tasks = real_dir_tree_exists(&task_root).await?;
    let buddy = root.join(".refact/buddy/chats/conversations");
    let has_buddy = real_dir_tree_exists(&buddy).await?;
    let root = root.to_owned();
    let account = account.to_owned();
    tokio::task::spawn_blocking(move || -> std::io::Result<bool> {
        let mut dirs = vec![base.clone()];
        for entry in std::fs::read_dir(&base)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                dirs.push(entry.path());
            }
        }
        // The live access inventory rejects ambiguous IDs across source namespaces.
        if has_tasks {
            dirs.extend(task_trajectory_dirs_sync(&[task_root]));
        }
        if has_buddy {
            dirs.push(buddy);
        }
        for (id, source) in unambiguous_chat_files(dirs)? {
            let Some(source) = source.filter(|path| path.starts_with(&base)) else {
                continue;
            };
            if validate_trajectory_id(&id).is_err()
                || !source
                    .strip_prefix(&base)
                    .ok()
                    .and_then(Path::to_str)
                    .is_some_and(|name| {
                        #[cfg(windows)]
                        let normalized = name.replace('\\', "/");
                        #[cfg(windows)]
                        let name = normalized.as_str();
                        trajectory_index::index_entry_file_name_is_valid(name)
                    })
                || crate::python_tool::workspace::is_python_workspace_path(&source)
            {
                continue;
            }
            let relative = source.strip_prefix(&root).expect("source under project");
            if saved_root_chat_owned_by(&root, relative, &id, &account).unwrap_or(false) {
                return Ok(true);
            }
        }
        Ok(false)
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| error.to_string())
}

fn saved_root_chat_owned_by(
    root: &Path,
    relative: &Path,
    id: &str,
    account: &str,
) -> std::io::Result<bool> {
    use serde_json::value::RawValue;

    #[derive(Deserialize)]
    struct Saved<'a> {
        id: &'a str,
        created_at: &'a str,
        created_by: Option<ChatOwnerId>,
        parent_id: Option<&'a RawValue>,
        root_chat_id: Option<&'a str>,
        task_meta: Option<&'a RawValue>,
        buddy_meta: Option<&'a RawValue>,
        link_type: Option<&'a str>,
        #[serde(borrow)]
        messages: &'a RawValue,
    }

    let file = open_saved_trajectory_source(root, relative)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if file.metadata()?.nlink() != 1 {
            return Ok(false);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        };
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        if info.nNumberOfLinks != 1 {
            return Ok(false);
        }
    }
    let text = read_saved_trajectory_source(file)?;
    let data: Saved<'_> = serde_json::from_str(&text)?;
    Ok(data.id == id
        && !data.created_at.is_empty()
        && data
            .created_by
            .is_some_and(|owner| owner.as_str() == account)
        && data.parent_id.is_none()
        && data.root_chat_id.is_none_or(|root| root == id)
        && data.task_meta.is_none()
        && data.buddy_meta.is_none()
        && !is_internal_trace_link_type(data.link_type)
        && data.messages.get().starts_with('['))
}

pub async fn load_trajectory_for_chat(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
) -> Option<LoadedTrajectory> {
    let candidate = find_trajectory_or_buddy_file(gcx.clone(), chat_id).await?;
    load_trajectory_candidate(gcx, chat_id, candidate).await
}

const MAX_SAVED_GOAL_SOURCE_BYTES: u64 = 32 * 1024 * 1024;

fn open_saved_trajectory_source(root: &Path, relative: &Path) -> std::io::Result<std::fs::File> {
    use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
    use std::io;

    let invalid = || io::Error::other("Invalid saved goal source");
    if !root.is_absolute() || !relative.starts_with(".refact/trajectories") {
        return Err(invalid());
    }
    let volume = root.ancestors().last().ok_or_else(invalid)?;
    let mut dir = cap_std::fs::Dir::open_ambient_dir(volume, cap_std::ambient_authority())?;
    let name = relative.file_name().ok_or_else(invalid)?;
    for part in root
        .strip_prefix(volume)
        .map_err(io::Error::other)?
        .components()
        .chain(relative.parent().ok_or_else(invalid)?.components())
    {
        let Component::Normal(name) = part else {
            return Err(invalid());
        };
        dir = dir.open_dir_nofollow(name)?;
    }
    let mut options = cap_std::fs::OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = dir.open_with(name, &options)?;
    let metadata = file.metadata()?;
    #[cfg(windows)]
    {
        use cap_std::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return Err(invalid());
        }
    }
    if !metadata.is_file() {
        return Err(invalid());
    }
    Ok(file.into_std())
}

fn read_saved_trajectory_source(file: std::fs::File) -> std::io::Result<String> {
    use std::io::{self, Read};

    let too_large = || io::Error::other("Saved goal source exceeds the read limit");
    if file.metadata()?.len() > MAX_SAVED_GOAL_SOURCE_BYTES {
        return Err(too_large());
    }
    let mut content = String::new();
    file.take(MAX_SAVED_GOAL_SOURCE_BYTES + 1)
        .read_to_string(&mut content)?;
    if content.len() as u64 > MAX_SAVED_GOAL_SOURCE_BYTES {
        return Err(too_large());
    }
    Ok(content)
}

pub(super) async fn load_goal_source_at(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
    root: PathBuf,
    relative: PathBuf,
) -> Result<LoadedTrajectory, String> {
    validate_trajectory_id(chat_id).map_err(|error| error.message)?;
    if relative.file_name() != Some(std::ffi::OsStr::new(&format!("{chat_id}.json"))) {
        return Err("Saved goal source filename does not match the chat".into());
    }
    let id = chat_id.to_owned();
    let candidate = tokio::task::spawn_blocking(move || {
        let path = root.join(&relative);
        let content = open_saved_trajectory_source(&root, &relative)
            .and_then(read_saved_trajectory_source)
            .map_err(|error| error.to_string())?;
        let json: Value =
            serde_json::from_str(&content).map_err(|_| "Saved goal source is not valid JSON")?;
        if json["id"].as_str() != Some(id.as_str())
            || !json["messages"].is_array()
            || TrajectorySourceIdentity::from_json(&json) != Ok(TrajectorySourceIdentity::Normal)
            || json[INITIAL_PLANNER_CREATION_KEY].as_str() == Some(INACTIVE_TRANSITION)
        {
            return Err("Saved goal source does not match the ordinary chat".into());
        }
        let pin = super::persistence::pin_for_bytes(content.as_bytes());
        Ok::<_, String>(ValidTrajectoryCandidate {
            path,
            content,
            json,
            pin,
            stamp: None,
        })
    })
    .await
    .map_err(|_| "Saved goal source read did not finish")??;
    load_trajectory_candidate(gcx, chat_id, candidate)
        .await
        .ok_or_else(|| "The saved goal source is unavailable".into())
}

pub async fn load_trajectory_for_recovery(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
) -> Option<LoadedTrajectory> {
    let candidate = find_trajectory_or_buddy_file(gcx.clone(), chat_id).await?;
    load_trajectory_candidate_with_delivery_view(gcx, chat_id, candidate, true).await
}

pub(crate) async fn rebind_persisted_task_agent(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    chat_id: &str,
) -> Result<bool, String> {
    let path = find_trajectory_path(gcx.clone(), chat_id)
        .await
        .ok_or("Agent trajectory unavailable")?;
    let (_, guard) = crate::tasks::storage::locked_task_dir(gcx.clone(), task_id).await?;
    let board = crate::tasks::storage::load_board_locked(gcx.clone(), task_id, &guard).await?;
    let Some(owner) = board.owner_chat_id.as_deref() else {
        return Ok(false);
    };
    super::trajectory_archive::with_trajectory_mutation_lock(async {
        if gcx.chat_sessions.read().await.contains_key(chat_id) {
            return Ok(false);
        }
        // The board is already held: try the shared backing lock, never wait.
        let _backing = lock_trajectory_backing(&path).await?;
        crate::tasks::storage::require_regular_task_file(&path).await?;
        let body = fs::read_to_string(&path)
            .await
            .map_err(|error| error.to_string())?;
        let mut value: serde_json::Value =
            serde_json::from_str(&body).map_err(|error| error.to_string())?;
        let meta = value.get("task_meta").ok_or("Agent task binding missing")?;
        let bound = meta
            .get("planner_chat_id")
            .and_then(|value| value.as_str())
            .ok_or("Agent planner missing")?
            .to_string();
        let card_id = meta
            .get("card_id")
            .and_then(|value| value.as_str())
            .ok_or("Agent card missing")?;
        if value["id"] != chat_id
            || meta["task_id"] != task_id
            || meta["role"] != "agents"
            || bound == owner
            || !board.planner_binding_is_current(&bound)
        {
            return Ok(false);
        }
        let Some(card) = board
            .get_card(card_id)
            .filter(|card| card.column == "doing")
        else {
            return Ok(false);
        };
        if card.agent_chat_id.as_deref() != Some(chat_id)
            && !card
                .team_members
                .iter()
                .any(|member| member.agent_chat_id.as_deref() == Some(chat_id))
            && !card.ab_variants.as_ref().is_some_and(|variants| {
                [&variants.a, &variants.b]
                    .iter()
                    .any(|variant| variant.chat_id == chat_id && variant.finish.is_none())
            })
        {
            return Ok(false);
        }
        value["task_meta"]["planner_chat_id"] = json!(owner);
        value["parent_id"] = json!(owner);
        value["root_chat_id"] = json!(owner);
        let body = serde_json::to_vec_pretty(&value).map_err(|error| error.to_string())?;
        crate::file_activity::write_temp_then_rename(&path, &body, None).await?;
        crate::file_activity::sync_dir(path.parent().ok_or("Agent trajectory parent missing")?)
            .await?;
        gcx.agents.rebind_parent(chat_id, &bound, owner).await?;
        Ok(true)
    })
    .await
}

pub fn validate_trajectory_label(label: &str) -> Result<String, String> {
    let label = label.split_whitespace().collect::<Vec<_>>().join(" ");
    if label.is_empty() {
        return Err("argument `label` must be non-empty".to_string());
    }
    if label.chars().count() > TRAJECTORY_LABEL_MAX_CHARS {
        return Err(format!(
            "argument `label` must be at most {TRAJECTORY_LABEL_MAX_CHARS} characters"
        ));
    }
    Ok(label)
}

pub async fn set_trajectory_label(app: AppState, chat_id: &str, label: &str) -> Result<(), String> {
    validate_trajectory_id(chat_id).map_err(|error| error.message)?;
    let label = validate_trajectory_label(label)?;
    let session_arc = app
        .chat
        .sessions
        .read()
        .await
        .get(chat_id)
        .cloned()
        .ok_or_else(|| format!("Live trajectory '{chat_id}' not found"))?;
    {
        let mut session = session_arc.lock().await;
        session.set_title_from_trajectory_label(label);
    }
    maybe_save_trajectory_background(app, session_arc);
    Ok(())
}

pub async fn load_generic_trajectory_for_chat(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
) -> Option<LoadedTrajectory> {
    let candidate = find_trajectory_file(gcx.clone(), chat_id).await?;
    load_trajectory_candidate(gcx, chat_id, candidate).await
}

fn task_meta_is_planner_for_task(task_meta: Option<&TaskMeta>, task_id: &str) -> bool {
    task_meta.is_some_and(|meta| meta.role == "planner" && meta.task_id == task_id)
}

pub async fn chat_id_is_planner_for_task(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
    task_id: &str,
) -> bool {
    let session_arc = {
        let sessions = gcx.chat_sessions.read().await;
        sessions.get(chat_id).cloned()
    };
    if let Some(session_arc) = session_arc {
        let (mut task_meta, mode, link_type) = {
            let session = session_arc.lock().await;
            (
                session.thread.task_meta.clone(),
                session.thread.mode.clone(),
                session.thread.link_type.clone(),
            )
        };
        normalize_legacy_planner_copy(
            gcx.clone(),
            chat_id,
            &mode,
            link_type.as_deref(),
            &mut task_meta,
        )
        .await;
        return task_meta_is_planner_for_task(task_meta.as_ref(), task_id);
    }

    load_trajectory_for_chat(gcx, chat_id)
        .await
        .is_some_and(|loaded| {
            task_meta_is_planner_for_task(loaded.thread.task_meta.as_ref(), task_id)
        })
}

pub(crate) async fn verified_planner_linked_root_chat_id(
    gcx: Arc<GlobalContext>,
    current_chat_id: &str,
    current_root_chat_id: Option<&str>,
    task_meta: &TaskMeta,
) -> Option<String> {
    if task_meta.role == "planner" {
        return None;
    }
    let root_chat_id =
        current_root_chat_id.filter(|id| !id.is_empty() && *id != current_chat_id)?;
    if task_meta.planner_chat_id.as_deref() == Some(root_chat_id) {
        return Some(root_chat_id.to_string());
    }
    if chat_id_is_planner_for_task(gcx, root_chat_id, &task_meta.task_id).await {
        return Some(root_chat_id.to_string());
    }
    None
}

pub(crate) async fn resolve_task_planner_controller_chat_id(
    gcx: Arc<GlobalContext>,
    current_chat_id: &str,
    current_root_chat_id: Option<&str>,
    task_meta: Option<&TaskMeta>,
) -> String {
    let Some(task_meta) = task_meta else {
        return current_chat_id.to_string();
    };
    if let Some(root_chat_id) =
        verified_planner_linked_root_chat_id(gcx, current_chat_id, current_root_chat_id, task_meta)
            .await
    {
        return root_chat_id;
    }
    if task_meta.role == "planner" {
        return task_meta
            .planner_chat_id
            .clone()
            .filter(|id| {
                !id.is_empty()
                    && current_root_chat_id.filter(|root_id| *root_id != current_chat_id)
                        != Some(id.as_str())
            })
            .unwrap_or_else(|| current_chat_id.to_string());
    }
    task_meta
        .planner_chat_id
        .clone()
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| current_chat_id.to_string())
}

fn trajectory_source_matches_hint(
    actual: &TrajectorySourceIdentity,
    hint: &TrajectorySourceIdentity,
) -> bool {
    match (actual, hint) {
        (
            TrajectorySourceIdentity::Task {
                task_id,
                role,
                agent_id,
                card_id,
                planner_chat_id,
            },
            TrajectorySourceIdentity::Task {
                task_id: hint_task_id,
                role: hint_role,
                agent_id: hint_agent_id,
                card_id: hint_card_id,
                planner_chat_id: hint_planner_chat_id,
            },
        ) => {
            task_id == hint_task_id
                && role == hint_role
                && hint_agent_id
                    .as_ref()
                    .is_none_or(|hint_agent_id| Some(hint_agent_id) == agent_id.as_ref())
                && hint_card_id
                    .as_ref()
                    .is_none_or(|hint_card_id| Some(hint_card_id) == card_id.as_ref())
                && hint_planner_chat_id
                    .as_ref()
                    .is_none_or(|hint_planner_chat_id| {
                        Some(hint_planner_chat_id) == planner_chat_id.as_ref()
                    })
        }
        (left, right) => left == right,
    }
}

fn effective_trajectory_source_for_path(
    source: TrajectorySourceIdentity,
    path: &Path,
    task_roots: &[PathBuf],
) -> TrajectorySourceIdentity {
    let path_source = trajectory_source_identity_from_path(path, task_roots);
    if matches!(&source, TrajectorySourceIdentity::Normal)
        && !matches!(&path_source, TrajectorySourceIdentity::Normal)
    {
        path_source
    } else {
        source
    }
}

async fn load_generic_trajectory_for_chat_matching_source(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
    source: &TrajectorySourceIdentity,
) -> Option<LoadedTrajectory> {
    let candidate = find_trajectory_candidate_matching_source(gcx.clone(), chat_id, source).await?;
    load_trajectory_candidate(gcx, chat_id, candidate).await
}

async fn find_trajectory_candidate_matching_source(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
    source: &TrajectorySourceIdentity,
) -> Option<ValidTrajectoryCandidate> {
    validate_trajectory_id(chat_id).ok()?;
    let task_roots = get_all_task_roots(gcx.clone()).await;
    let direct = direct_normal_trajectory_candidate_paths(gcx.clone(), chat_id).await;
    if let Some(candidate) =
        first_matching_trajectory_candidate(direct.iter().cloned(), chat_id, source, &task_roots)
            .await
    {
        return Some(candidate);
    }
    let mut seen: std::collections::HashSet<_> = direct.into_iter().collect();
    let mut remaining = Vec::new();
    extend_unique_paths(
        &mut remaining,
        &mut seen,
        indexed_candidate_paths_in_dirs(
            &gcx,
            &get_all_trajectories_dirs(gcx.clone()).await,
            chat_id,
            trajectory_index::TrajectoryIndexListingCaller::ChatPathLookup,
        )
        .await,
    );
    remaining.extend(task_trajectory_candidate_paths(gcx, chat_id).await);
    first_matching_trajectory_candidate(remaining, chat_id, source, &task_roots).await
}

async fn first_matching_trajectory_candidate(
    paths: impl IntoIterator<Item = PathBuf>,
    chat_id: &str,
    source: &TrajectorySourceIdentity,
    task_roots: &[PathBuf],
) -> Option<ValidTrajectoryCandidate> {
    for path in paths {
        let Some(candidate) = read_valid_trajectory_candidate(path, chat_id).await else {
            continue;
        };
        let candidate_source = match TrajectorySourceIdentity::from_json(&candidate.json) {
            Ok(candidate_source) => {
                effective_trajectory_source_for_path(candidate_source, &candidate.path, task_roots)
            }
            Err(e) => {
                warn!(
                    "Skipping trajectory candidate {} for chat {}: invalid source: {}",
                    candidate.path.display(),
                    chat_id,
                    e
                );
                continue;
            }
        };
        if !trajectory_source_matches_hint(&candidate_source, source) {
            continue;
        }
        return Some(candidate);
    }
    None
}

const INACTIVE_TRANSITION: &str = "transition_inactive";
pub(crate) const INITIAL_PLANNER_CREATION_KEY: &str = "initial_planner_creation";
pub const NON_OWNING_PLANNER_CREATION: &str = "additional";
pub(crate) const PLANNER_BOOTSTRAP_CREATION: &str = "bootstrap";

#[cfg(any(test, feature = "test-support"))]
pub async fn save_initial_task_chat_trajectory(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    chat_id: &str,
    mode: &str,
) -> Result<(), String> {
    save_initial_task_chat(
        gcx,
        chat_id,
        mode,
        TaskMeta {
            task_id: task_id.to_string(),
            role: "planner".to_string(),
            planner_chat_id: Some(chat_id.to_string()),
            ..Default::default()
        },
        None,
    )
    .await
}

const PLANNER_GREETING: &str = "## 🎯 Task Planner

I'm your **Task Planner**. I handle the complete task lifecycle - from investigation to execution.

**Planning Phase:**
- Analyze the codebase using search and exploration tools
- Create task cards with clear acceptance criteria
- Set priorities and dependencies between cards

**Execution Phase:**
- Spawn agents to work on ready cards (each in isolated git worktree)
- Monitor agent progress and receive completion notifications
- Merge successful work back to main branch
- Handle failures and coordinate retries

**How to use me:**
1. Describe what you want to accomplish
2. I'll investigate and create a structured plan (task cards)
3. When ready, I'll spawn agents to implement each card
4. I'll notify you as work completes and handle merging
5. We iterate until the task is done

**Ready when you are!** Tell me what you'd like to build or fix.";

fn planner_greeting(message_id: String) -> ChatMessage {
    let mut message = super::internal_roles::event(
        super::internal_roles::EventSubkind::SystemNotice,
        "task.planner_welcome",
        json!({}),
        PLANNER_GREETING,
    );
    message.message_id = message_id;
    message
}

pub async fn save_initial_task_chat(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
    mode: &str,
    task_meta: TaskMeta,
    creation: Option<&str>,
) -> Result<(), String> {
    let active_skills = if mode == "task_planner" && task_meta.role == "planner" && creation.is_some() {
        // Only board-authorized creation pre-seeds a planner. Custom prompt overrides
        // stay on the compatibility path; model-specific overrides are checked at render.
        let config = crate::yaml_configs::customization_registry::get_mode_config(
            gcx.clone(), "task_planner", None,
        ).await;
        match config.and_then(|config| crate::ext::skill_activation::StartupWorkflow::for_prompt(mode, &config.prompt)) {
            Some(workflow) => Some(vec![workflow.pin()?]),
            None => None,
        }
    } else {
        None
    };
    let snapshot = TrajectorySnapshot {
        model_contract_version: refact_chat_api::CURRENT_MODEL_CONTRACT_VERSION,
        allow_mcp_tools: true,
        allow_skills_tools: true,
        generation_baseline: None,
        persistence: None,
        recovery: None,
        recovery_policy: None,
        goal: None,
        goal_ledger: Vec::new(),
        pending_deliveries: Vec::new(),
        dropped_deliveries: Vec::new(),
        goal_verification_blocked_until_ms: None,
        pending_browser_decision: None,
        chat_id: chat_id.to_string(),
        title: String::new(),
        model: String::new(),
        mode: mode.to_string(),
        tool_use: "agent".to_string(),
        messages: if mode == "task_planner" {
            vec![planner_greeting(Uuid::new_v4().to_string())]
        } else {
            Vec::new()
        },
        created_at: chrono::Utc::now().to_rfc3339(),
        boost_reasoning: Some(false),
        context_tokens_cap: None,
        auto_compression_cap: None,
        auto_compression_cap_pending: true,
        include_project_info: true,
        is_title_generated: false,
        auto_approve_editing_tools: true,
        auto_approve_dangerous_commands: true,
        autonomous_no_confirm: false,
        auto_enrichment_enabled: Some(false),
        code_mode_enabled: Some(true),
        task_meta: Some(task_meta),
        worktree: None,
        version: 1,
        parent_id: None,
        link_type: None,
        root_chat_id: None,
        created_by: None,
        reasoning_effort: None,
        thinking_budget: None,
        temperature: None,
        frequency_penalty: None,
        max_tokens: None,
        parallel_tool_calls: None,
        previous_response_id: None,
        sent_provider_history: None,
        codex_developer_instructions: true,
        active_skill: None,
        active_skills,
        buddy_meta: None,
        auto_compact_enabled: None,
        frozen_request_prefix: None,
        claude_code_identity: None,
        reactive_compact_attempts: None,
        wake_up_at: None,
        waiting_for_card_ids: Vec::new(),
        pending_questions: Vec::new(),
        native_decision_receipts: Vec::new(),
        app_workspace: None,
        admission_scope: None,
        empty_prompt_governance: None,
    };

    match persist_trajectory_snapshot(gcx, snapshot, false, None, creation, None).await? {
        Some(publication) => publication.publish().await,
        None => Ok(()),
    }
}

pub async fn save_trajectory_as(
    gcx: Arc<GlobalContext>,
    thread: &ThreadParams,
    messages: &[ChatMessage],
) {
    if let Err(error) = save_trajectory_as_checked(gcx, thread, messages).await {
        warn!(%error, "Trajectory export failed");
    }
}

pub async fn save_trajectory_as_checked(
    gcx: Arc<GlobalContext>,
    thread: &ThreadParams,
    messages: &[ChatMessage],
) -> Result<(), String> {
    let existing_session = gcx.chat_sessions.read().await.get(&thread.id).cloned();
    let (pending_questions, pending_browser_decision, native_decision_receipts) =
        if let Some(session) = existing_session {
            let session = session.lock().await;
            let browser = session.pending_browser_message.as_ref().map(|pending| {
                super::browser_decisions::snapshot_pending_browser_decision(pending, None)
            });
            (
                session.pending_questions.clone(),
                browser,
                session.native_decision_receipts.clone(),
            )
        } else {
            load_trajectory_for_chat(gcx.clone(), &thread.id)
                .await
                .map(|trajectory| {
                    (
                        trajectory.pending_questions,
                        trajectory.pending_browser_decision,
                        trajectory.native_decision_receipts,
                    )
                })
                .unwrap_or_default()
        };
    let snapshot = TrajectorySnapshot {
        persistence: None,
        recovery: None,
        recovery_policy: None,
        goal: None,
        goal_ledger: Vec::new(),
        pending_deliveries: Vec::new(),
        dropped_deliveries: Vec::new(),
        goal_verification_blocked_until_ms: None,
        pending_browser_decision,
        chat_id: thread.id.clone(),
        title: thread.title.clone(),
        model: thread.model.clone(),
        model_contract_version: thread.model_contract_version,
        allow_mcp_tools: thread.allow_mcp_tools,
        allow_skills_tools: thread.allow_skills_tools,
        generation_baseline: thread.generation_baseline.clone(),
        mode: thread.mode.clone(),
        tool_use: thread.tool_use.clone(),
        messages: messages.to_vec(),
        created_at: chrono::Utc::now().to_rfc3339(),
        boost_reasoning: thread.boost_reasoning,
        context_tokens_cap: thread.context_tokens_cap,

        auto_compression_cap: thread.auto_compression_cap,
        auto_compression_cap_pending: thread.auto_compression_cap_pending,
        include_project_info: thread.include_project_info,
        is_title_generated: thread.is_title_generated,
        auto_approve_editing_tools: thread.auto_approve_editing_tools,
        auto_approve_dangerous_commands: thread.auto_approve_dangerous_commands,
        autonomous_no_confirm: thread.autonomous_no_confirm,
        version: 1,
        task_meta: thread.task_meta.clone(),
        worktree: thread.worktree.clone(),
        parent_id: thread.parent_id.clone(),
        link_type: thread.link_type.clone(),
        root_chat_id: thread.root_chat_id.clone(),
        created_by: thread.created_by.clone(),
        reasoning_effort: thread.reasoning_effort.clone(),
        thinking_budget: thread.thinking_budget,
        temperature: thread.temperature,
        frequency_penalty: thread.frequency_penalty,
        max_tokens: thread.max_tokens,
        parallel_tool_calls: thread.parallel_tool_calls,
        previous_response_id: thread.previous_response_id.clone(),
        sent_provider_history: thread.sent_provider_history.clone(),
        codex_developer_instructions: thread.codex_developer_instructions,
        active_skill: thread.primary_skill().map(str::to_owned),
        active_skills: thread.active_skills.clone(),
        auto_enrichment_enabled: thread.auto_enrichment_enabled,
        code_mode_enabled: thread.code_mode_enabled,
        buddy_meta: thread.buddy_meta.clone(),
        auto_compact_enabled: thread.auto_compact_enabled,
        frozen_request_prefix: thread.frozen_request_prefix.clone(),
        claude_code_identity: thread.claude_code_identity.clone(),
        reactive_compact_attempts: thread.reactive_compact_attempts,
        wake_up_at: None,
        waiting_for_card_ids: Vec::new(),
        pending_questions,
        native_decision_receipts,
        app_workspace: thread.app_workspace.clone(),
        admission_scope: None,
        empty_prompt_governance: None,
    };
    save_trajectory_snapshot(gcx, snapshot).await
}

/// Use the source's verified project, not whichever workspace is listed first.
/// A backed global chat stays global; an unbound fresh chat retains the default.
pub(crate) async fn continuation_destination_dir(
    gcx: Arc<GlobalContext>,
    source_root: Option<&Path>,
    source_chat_id: &str,
) -> Result<Option<PathBuf>, String> {
    if let Some(root) = source_root {
        let root = dunce::canonicalize(root).map_err(|error| error.to_string())?;
        for project in get_project_dirs(gcx.clone()).await {
            if dunce::canonicalize(&project).is_ok_and(|project| project == root) {
                return Ok(Some(root.join(".refact").join("trajectories")));
            }
        }
        return Err("The source chat's project is not open in this engine".into());
    }
    if let Some(source) = find_normal_snapshot_file(gcx.clone(), source_chat_id, None, true).await {
        let global = get_global_trajectories_dir(gcx).await;
        if canonical_child_path_under_root(&global, &source.path).await.is_ok() {
            return Ok(Some(global));
        }
    }
    Ok(None)
}

#[cfg(any(test, feature = "test-support"))]
pub async fn save_continuation_snapshot(
    gcx: Arc<GlobalContext>,
    snapshot: TrajectorySnapshot,
    destination_dir: &Path,
) -> Result<(), String> {
    save_new_continuation_snapshot(gcx, snapshot, Some(destination_dir)).await
}

pub async fn save_new_continuation_snapshot(
    gcx: Arc<GlobalContext>,
    snapshot: TrajectorySnapshot,
    destination_dir: Option<&Path>,
) -> Result<(), String> {
    let empty_pin = TrajectoryDiskPin { path: None, stamp: None };
    persist_trajectory_snapshot(gcx, snapshot, false, Some(&empty_pin), None, destination_dir)
        .await?
        .ok_or("Continuation destination has no snapshot")?
        .publish()
        .await
}

pub(crate) async fn stage_transition(
    gcx: Arc<GlobalContext>,
    snapshot: TrajectorySnapshot,
    destination_dir: Option<&Path>,
) -> Result<TrajectoryDiskPin, String> {
    let empty_pin = TrajectoryDiskPin {
        path: None,
        stamp: None,
    };
    let publication = persist_trajectory_snapshot(
        gcx,
        snapshot,
        false,
        Some(&empty_pin),
        Some(INACTIVE_TRANSITION),
        destination_dir,
    )
    .await?
    .ok_or("Transition destination has no snapshot")?;
    let path = publication.file_path.clone();
    let pin = trajectory_disk_pin_at(Some(path.clone())).await;
    let bytes = fs::read(&path).await.map_err(|error| error.to_string())?;
    if pin.stamp.is_none()
        || super::persistence::pin_for_bytes(&bytes) != Some(publication.source_sha256)
        || pin.refreshed().await != pin
    {
        return Err("Staged transition backing changed".into());
    }
    publication.publish().await?;
    Ok(pin)
}

pub(crate) async fn activate_transition(
    gcx: Arc<GlobalContext>,
    snapshot: TrajectorySnapshot,
    pin: &TrajectoryDiskPin,
    destination_dir: Option<&Path>,
) -> Result<(), String> {
    persist_trajectory_snapshot(gcx, snapshot, false, Some(pin), None, destination_dir)
        .await?
        .ok_or("Transition destination has no snapshot")?
        .publish()
        .await
}

pub(crate) async fn publish_transition_source(
    app: &AppState,
    owner: &Arc<AMutex<ChatSession>>,
    version: u64,
) -> Result<(), String> {
    bind_live_writer(app, owner).await?;
    let mut status = owner
        .lock()
        .await
        .persistence_source
        .as_ref()
        .ok_or("Transition source writer unavailable")?
        .subscribe();
    use refact_runtime_api::event_bus::payload::{ChatPersistenceFailure, ChatPersistenceState};
    let outcome = tokio::time::timeout(
        TRAJECTORY_FLUSH_TIMEOUT,
        status.wait_for(|status| {
            status.saved_version.is_some_and(|saved| saved >= version)
                || matches!(
                    status.state,
                    ChatPersistenceState::Failed {
                        reason: ChatPersistenceFailure::SourceConflict
                    }
                )
        }),
    )
    .await
    .map_err(|_| "Transition source publication timed out")?
    .map_err(|_| "Transition source writer closed")?;
    if outcome.saved_version.is_some_and(|saved| saved >= version) {
        Ok(())
    } else {
        Err("Transition source backing changed".into())
    }
}

/// Which of `ids` (stable delivery ids) the chat's committed history holds.
/// Waits until the chat's live writer has committed the snapshot the chat holds
/// now (its current `trajectory_version`) or a later one, then answers from what
/// that commit wrote: a newer snapshot that lacks a delivery (an edit took it
/// out before the writer captured it) does not prove it. A backing conflict, a
/// closed writer or a timeout is an error: nothing is known to be durable, and
/// nothing may be acknowledged anywhere else.
pub async fn committed_deliveries(
    app: &AppState,
    owner: &Arc<AMutex<ChatSession>>,
    ids: &[String],
) -> Result<std::collections::HashSet<String>, String> {
    #[cfg(any(test, feature = "test-support"))]
    if let Ok(refusal) = FAIL_SAVED_SNAPSHOT_WAIT.try_with(Clone::clone) {
        return Err(refusal);
    }
    bind_live_writer(app, owner).await?;
    let (source, version) = {
        let live = owner.lock().await;
        (
            live.persistence_source
                .clone()
                .ok_or("Trajectory writer unavailable")?,
            live.trajectory_version,
        )
    };
    let mut status = source.subscribe();
    use refact_runtime_api::event_bus::payload::{ChatPersistenceFailure, ChatPersistenceState};
    let outcome = tokio::time::timeout(
        TRAJECTORY_FLUSH_TIMEOUT,
        status.wait_for(|status| {
            status.saved_version.is_some_and(|saved| saved >= version)
                || matches!(
                    status.state,
                    ChatPersistenceState::Failed {
                        reason: ChatPersistenceFailure::SourceConflict
                    }
                )
        }),
    )
    .await
    .map_err(|_| "Trajectory snapshot save timed out")?
    .map_err(|_| "Trajectory writer closed")?;
    if !outcome.saved_version.is_some_and(|saved| saved >= version) {
        return Err("Trajectory backing changed before the snapshot was saved".into());
    }
    let (committed, held) = source
        .committed_deliveries()
        .ok_or("Trajectory writer has not committed a snapshot it can vouch for")?;
    if committed < version {
        return Err("Trajectory writer's last commit predates the snapshot".into());
    }
    Ok(ids
        .iter()
        .filter(|id| held.contains(id.as_str()))
        .cloned()
        .collect())
}

/// Stable delivery ids of the messages a snapshot of `history` writes.
fn snapshot_delivery_ids(
    history: &super::persistence::history::History,
) -> Arc<std::collections::HashSet<String>> {
    Arc::new(
        history
            .iter()
            .filter(|message| retain_in_snapshot(message))
            .filter_map(|message| refact_core::chat_types::delivery_id_of_message(message))
            .map(str::to_string)
            .collect(),
    )
}

#[cfg(any(test, feature = "test-support"))]
tokio::task_local! {
    /// Makes `committed_deliveries` fail with this error, as a save failure or
    /// a crash between a runner's append and its commit would.
    pub static FAIL_SAVED_SNAPSHOT_WAIT: String;
}

pub async fn save_trajectory_snapshot(
    gcx: Arc<GlobalContext>,
    snapshot: TrajectorySnapshot,
) -> Result<(), String> {
    let message_count = snapshot.messages.len() as u64;
    let trajectory_version = snapshot.version;
    let span = perf_diagnostics::span(
        PerfComponent::TrajectoryCommit,
        Some(&snapshot.chat_id),
        None,
    );
    let result = save_trajectory_snapshot_inner(gcx, snapshot).await;
    span.finish(
        if result.is_ok() {
            PerfOutcome::Success
        } else {
            PerfOutcome::Failure
        },
        None,
        Some(message_count),
        Some(trajectory_version),
        None,
    );
    result
}

#[derive(Clone, PartialEq, Eq)]
struct TrajectoryFileStamp {
    len: u64,
    modified_unix_nanos: u128,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(not(unix))]
    content_hash: [u8; 16],
}

#[derive(Clone)]
struct TrajectoryMetadataCacheEntry {
    chat_id: String,
    metadata: Arc<serde_json::Map<String, serde_json::Value>>,
    stamp: TrajectoryFileStamp,
    last_access: u64,
}

const MAX_CACHED_TRAJECTORY_METADATA: usize = 256;

static TRAJECTORY_METADATA_CACHE_ACCESS_COUNTER: OnceLock<std::sync::atomic::AtomicU64> =
    OnceLock::new();

fn next_trajectory_metadata_cache_access_stamp() -> u64 {
    TRAJECTORY_METADATA_CACHE_ACCESS_COUNTER
        .get_or_init(|| std::sync::atomic::AtomicU64::new(1))
        .fetch_add(1, Ordering::Relaxed)
}

fn trajectory_metadata_cache(
) -> &'static StdMutex<std::collections::HashMap<PathBuf, TrajectoryMetadataCacheEntry>> {
    static CACHE: OnceLock<
        StdMutex<std::collections::HashMap<PathBuf, TrajectoryMetadataCacheEntry>>,
    > = OnceLock::new();
    CACHE.get_or_init(|| StdMutex::new(std::collections::HashMap::new()))
}

fn trajectory_metadata_cache_key(path: &Path) -> PathBuf {
    crate::files_correction::canonicalize_normalized_path(path.to_path_buf())
}

fn preservable_trajectory_metadata(
    source: &serde_json::Map<String, serde_json::Value>,
) -> serde_json::Map<String, serde_json::Value> {
    source
        .iter()
        .filter(|(key, _)| {
            // Every key a re-save reads from existing metadata: `id` (write-cache identity check),
            // creation data, `app_workspace`, `browser_meta` and unknown keys. Never `messages`.
            matches!(
                key.as_str(),
                "id" | "browser_meta" | "created_at" | "created_by" | "app_workspace"
            ) || !is_known_trajectory_top_level_key(key)
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

fn store_trajectory_metadata_cache_entry(path: &Path, entry: TrajectoryMetadataCacheEntry) {
    let path = trajectory_metadata_cache_key(path);
    let mut cache = trajectory_metadata_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !cache.contains_key(&path) {
        while cache.len() >= MAX_CACHED_TRAJECTORY_METADATA {
            let Some(victim) = cache
                .iter()
                .min_by_key(|(_, entry)| entry.last_access)
                .map(|(path, _)| path.clone())
            else {
                break;
            };
            cache.remove(&victim);
        }
    }
    let mut entry = entry;
    entry.last_access = next_trajectory_metadata_cache_access_stamp();
    cache.insert(path, entry);
}

async fn trajectory_file_stamp(path: &Path) -> Option<TrajectoryFileStamp> {
    let metadata = fs::symlink_metadata(path).await.ok()?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return None;
    }
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    Some(TrajectoryFileStamp {
        len: metadata.len(),
        modified_unix_nanos: metadata
            .modified()
            .ok()?
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_nanos(),
        #[cfg(unix)]
        device: metadata.dev(),
        #[cfg(unix)]
        inode: metadata.ino(),
        #[cfg(not(unix))]
        content_hash: md5::compute(fs::read(path).await.ok()?).0,
    })
}

/// A backing file pin for explicit operations on a saved trajectory.
#[derive(Clone, PartialEq, Eq)]
pub struct TrajectoryDiskPin {
    path: Option<PathBuf>,
    stamp: Option<TrajectoryFileStamp>,
}

impl TrajectoryDiskPin {
    /// Plain text for plan states: the path and the file's size, time and identity.
    pub fn fingerprint(&self) -> String {
        let mut text = self
            .path
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();
        if let Some(stamp) = &self.stamp {
            text.push_str(&format!("|{}|{}", stamp.len, stamp.modified_unix_nanos));
            #[cfg(unix)]
            text.push_str(&format!("|{}|{}", stamp.device, stamp.inode));
            #[cfg(not(unix))]
            text.push_str(&format!("|{:?}", stamp.content_hash));
        }
        text
    }
}

impl TrajectoryDiskPin {
    /// The same file as it is on disk now.
    pub(crate) async fn refreshed(&self) -> TrajectoryDiskPin {
        trajectory_disk_pin_at(self.path.clone()).await
    }

    pub(crate) fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }
}

pub async fn trajectory_disk_pin_at(path: Option<PathBuf>) -> TrajectoryDiskPin {
    let stamp = match &path {
        Some(path) => trajectory_file_stamp(path).await,
        None => None,
    };
    TrajectoryDiskPin {
        path,
        stamp,
    }
}

async fn cached_existing_trajectory_object(
    path: &Path,
    chat_id: &str,
) -> Result<Option<Arc<serde_json::Map<String, serde_json::Value>>>, String> {
    let cache_key = trajectory_metadata_cache_key(path);
    let stamp = trajectory_file_stamp(path).await;
    if let Some(stamp) = stamp.as_ref() {
        let cached = {
            let mut cache = trajectory_metadata_cache()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(entry) = cache.get_mut(&cache_key) {
                entry.last_access = next_trajectory_metadata_cache_access_stamp();
                (entry.chat_id == chat_id && &entry.stamp == stamp).then(|| entry.metadata.clone())
            } else {
                None
            }
        };
        if cached.is_some() {
            return Ok(cached);
        }
    }

    let metadata = read_existing_trajectory_object(path, chat_id)
        .await?
        .map(|metadata| Arc::new(preservable_trajectory_metadata(&metadata)));
    match (metadata.as_ref(), stamp) {
        (Some(metadata), Some(stamp)) => {
            store_trajectory_metadata_cache_entry(
                path,
                TrajectoryMetadataCacheEntry {
                    chat_id: chat_id.to_string(),
                    metadata: metadata.clone(),
                    stamp,
                    last_access: 0,
                },
            );
        }
        _ => {
            trajectory_metadata_cache()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&cache_key);
        }
    }
    Ok(metadata)
}

fn cache_written_trajectory_metadata(
    path: &Path,
    chat_id: &str,
    trajectory: &serde_json::Value,
    stamp: Option<TrajectoryFileStamp>,
) {
    let (Some(trajectory), Some(stamp)) = (trajectory.as_object(), stamp) else {
        return;
    };
    store_trajectory_metadata_cache_entry(
        path,
        TrajectoryMetadataCacheEntry {
            chat_id: chat_id.to_string(),
            metadata: Arc::new(preservable_trajectory_metadata(trajectory)),
            stamp,
            last_access: 0,
        },
    );
}

#[cfg(any(test, feature = "test-support"))]
static TEST_MESSAGE_SERIALIZATION_FAILURE_ID: std::sync::OnceLock<
    std::sync::Mutex<Option<String>>,
> = std::sync::OnceLock::new();

#[cfg(any(test, feature = "test-support"))]
fn test_message_serialization_should_fail(message: &ChatMessage) -> bool {
    TEST_MESSAGE_SERIALIZATION_FAILURE_ID
        .get_or_init(|| std::sync::Mutex::new(None))
        .lock()
        .ok()
        .and_then(|message_id| message_id.clone())
        .as_deref()
        == Some(message.message_id.as_str())
}

fn encode_live_snapshot_message(message: &ChatMessage) -> serde_json::Result<serde_json::Value> {
    #[cfg(any(test, feature = "test-support"))]
    if test_message_serialization_should_fail(message) {
        return Err(serde::ser::Error::custom(
            "test trajectory serialization failure",
        ));
    }
    serde_json::to_value(message)
}

#[cfg(any(test, feature = "test-support"))]
pub fn set_test_message_serialization_failure(message_id: Option<String>) {
    *TEST_MESSAGE_SERIALIZATION_FAILURE_ID
        .get_or_init(|| std::sync::Mutex::new(None))
        .lock()
        .expect("test serialization failure lock poisoned") = message_id;
}

fn trajectory_value_from_snapshot(
    snapshot: &TrajectorySnapshot,
    messages_json: Vec<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let mut trajectory = json!({
        "id": snapshot.chat_id,
        "title": snapshot.title,
        "model": snapshot.model,
        "model_contract_version": snapshot.model_contract_version,
        "allow_mcp_tools": snapshot.allow_mcp_tools,
        "allow_skills_tools": snapshot.allow_skills_tools,
        "mode": snapshot.mode,
        "tool_use": snapshot.tool_use,
        "messages": messages_json,
        "created_at": snapshot.created_at,
        "context_tokens_cap": snapshot.context_tokens_cap,
        "auto_compression_cap": snapshot.auto_compression_cap,
        "auto_compression_cap_pending": snapshot.auto_compression_cap_pending,
        "include_project_info": snapshot.include_project_info,
        "isTitleGenerated": snapshot.is_title_generated,
        "auto_approve_editing_tools": snapshot.auto_approve_editing_tools,
        "auto_approve_dangerous_commands": snapshot.auto_approve_dangerous_commands,
        "autonomous_no_confirm": snapshot.autonomous_no_confirm,
    });

    if let Some(baseline) = &snapshot.generation_baseline {
        trajectory["generation_baseline"] = json!(baseline);
    }
    if let Some(boost_reasoning) = snapshot.boost_reasoning {
        trajectory["boost_reasoning"] = json!(boost_reasoning);
    }
    if let Some(ref effort) = snapshot.reasoning_effort {
        trajectory["reasoning_effort"] = serde_json::Value::String(effort.clone());
    }
    if let Some(budget) = snapshot.thinking_budget {
        trajectory["thinking_budget"] = json!(budget);
    }
    if let Some(temp) = snapshot.temperature {
        trajectory["temperature"] = json!(temp);
    }
    if let Some(freq) = snapshot.frequency_penalty {
        trajectory["frequency_penalty"] = json!(freq);
    }
    if let Some(max_t) = snapshot.max_tokens {
        trajectory["max_tokens"] = json!(max_t);
    }
    if let Some(ref prev) = snapshot.previous_response_id {
        trajectory["previous_response_id"] = serde_json::Value::String(prev.clone());
    }
    if let Some(ref history) = snapshot.sent_provider_history {
        trajectory["sent_provider_history"] = json!(history);
    }
    if snapshot.codex_developer_instructions {
        trajectory["codex_developer_instructions"] = json!(true);
    }
    if let Some(parallel) = snapshot.parallel_tool_calls {
        trajectory["parallel_tool_calls"] = json!(parallel);
    }
    if let Some(ref active) = snapshot.active_skills {
        trajectory["active_skills"] = json!(active);
    }
    if let Some(ref skill) = snapshot.active_skill {
        trajectory["active_skill"] = serde_json::Value::String(skill.clone());
    }
    if let Some(auto_enrich) = snapshot.auto_enrichment_enabled {
        trajectory["auto_enrichment_enabled"] = json!(auto_enrich);
    }
    if let Some(enabled) = snapshot.code_mode_enabled {
        trajectory["code_mode_enabled"] = json!(enabled);
    }
    if let Some(ref buddy_meta) = snapshot.buddy_meta {
        trajectory["buddy_meta"] = serde_json::to_value(buddy_meta).unwrap_or_default();
    }
    if let Some(auto_compact) = snapshot.auto_compact_enabled {
        trajectory["auto_compact_enabled"] = json!(auto_compact);
    }
    if let Some(ref frozen_request_prefix) = snapshot.frozen_request_prefix {
        trajectory["frozen_request_prefix"] =
            serde_json::to_value(frozen_request_prefix).unwrap_or_default();
    }
    if let Some(ref claude_code_identity) = snapshot.claude_code_identity {
        trajectory["claude_code_identity"] =
            serde_json::to_value(claude_code_identity).unwrap_or_default();
    }
    if let Some(ref recovery) = snapshot.recovery {
        trajectory["recovery"] = json!(recovery);
    }
    if let Some(ref recovery_policy) = snapshot.recovery_policy {
        trajectory["recovery_policy"] = json!(recovery_policy);
    }
    if let Some(wake_up_at) = snapshot.wake_up_at {
        trajectory["wake_up_at"] = json!(wake_up_at);
    }
    if !snapshot.waiting_for_card_ids.is_empty() {
        trajectory["waiting_for_card_ids"] = json!(snapshot.waiting_for_card_ids);
    }
    if !snapshot.native_decision_receipts.is_empty() {
        trajectory["native_decision_receipts"] = json!(snapshot.native_decision_receipts);
    }
    if !snapshot.pending_questions.is_empty() {
        trajectory["pending_questions"] = serde_json::to_value(&snapshot.pending_questions)
            .map_err(|error| format!("failed to serialize pending questions: {error}"))?;
    }
    if let Some(ref pending_browser_decision) = snapshot.pending_browser_decision {
        trajectory["pending_browser_decision"] = serde_json::to_value(pending_browser_decision)
            .map_err(|error| format!("failed to serialize pending browser decision: {error}"))?;
    }
    if !snapshot.pending_deliveries.is_empty() {
        trajectory["pending_deliveries"] = json!(snapshot.pending_deliveries);
    }
    if !snapshot.dropped_deliveries.is_empty() {
        trajectory["dropped_deliveries"] = json!(snapshot.dropped_deliveries);
    }
    if let Some(ref goal) = snapshot.goal {
        trajectory["goal"] = serde_json::to_value(goal).unwrap_or_default();
    }
    if !snapshot.goal_ledger.is_empty() {
        trajectory["goal_ledger"] = serde_json::to_value(&snapshot.goal_ledger).unwrap_or_default();
    }
    if let Some(blocked_until_ms) = snapshot.goal_verification_blocked_until_ms {
        trajectory["goal_verification_blocked_until_ms"] = json!(blocked_until_ms);
    }
    if let Some(ref worktree) = snapshot.worktree {
        trajectory["worktree"] = serde_json::to_value(worktree).unwrap_or_default();
    }
    if let Some(ref persistence) = snapshot.persistence {
        trajectory["persistence"] = serde_json::to_value(persistence).map_err(|e| e.to_string())?;
    }
    if let Some(ref app_workspace) = snapshot.app_workspace {
        trajectory["app_workspace"] = serde_json::to_value(app_workspace)
            .map_err(|error| format!("failed to serialize app workspace: {error}"))?;
    }

    if let Some(ref parent_id) = snapshot.parent_id {
        trajectory["parent_id"] = serde_json::Value::String(parent_id.clone());
    }
    if let Some(ref link_type) = snapshot.link_type {
        trajectory["link_type"] = serde_json::Value::String(link_type.clone());
    }
    if is_internal_trace_link_type(snapshot.link_type.as_deref()) {
        trajectory["memo_extracted"] = json!(true);
        trajectory["memo_extraction_skip_reason"] = json!("skipped: internal trace");
    }

    let effective_root = snapshot
        .root_chat_id
        .clone()
        .unwrap_or_else(|| snapshot.chat_id.clone());
    trajectory["root_chat_id"] = serde_json::Value::String(effective_root);

    if let Some(ref task_meta) = snapshot.task_meta {
        trajectory["task_meta"] = serde_json::to_value(task_meta).unwrap_or_default();
    }
    if let Some(owner) = snapshot.created_by.as_ref() {
        preserve_chat_owner(
            trajectory.as_object_mut().ok_or("Invalid trajectory")?,
            &snapshot.chat_id,
            None,
            Some(owner),
        );
    }

    Ok(trajectory)
}

async fn serialize_trajectory_snapshot_messages(
    messages: Vec<ChatMessage>,
    retain_background_messages: bool,
    collect_metrics: bool,
    chat_id: &str,
    message_count: usize,
    version: u64,
) -> Result<
    (
        Vec<serde_json::Value>,
        Option<Vec<serde_json::Value>>,
        Option<TrajectoryMetrics>,
        perf_diagnostics::PerfSpan,
    ),
    String,
> {
    let mut serialize_span =
        perf_diagnostics::span(PerfComponent::TrajectorySerialize, Some(chat_id), None);
    let message_serialization = tokio::task::spawn_blocking(move || {
        let messages_json: Result<Vec<serde_json::Value>, String> = messages
            .iter()
            .enumerate()
            .map(|(index, message)| {
                #[cfg(any(test, feature = "test-support"))]
                if test_message_serialization_should_fail(message) {
                    return Err(format!(
                        "Failed to serialize trajectory message at index {index} (id {}, role {}): test failure",
                        message.message_id, message.role
                    ));
                }
                serde_json::to_value(message).map_err(|error| {
                    format!(
                        "Failed to serialize trajectory message at index {index} (id {}, role {}): {error}",
                        message.message_id, message.role
                    )
                })
            })
            .collect();
        drop(messages);
        messages_json
    })
    .await;
    let messages_json = match message_serialization {
        Ok(Ok(result)) => {
            serialize_span.pause();
            result
        }
        Ok(Err(error)) => {
            serialize_span.finish(
                PerfOutcome::Failure,
                None,
                Some(message_count as u64),
                Some(version),
                None,
            );
            return Err(error);
        }
        Err(error) => {
            serialize_span.finish(
                PerfOutcome::Failure,
                None,
                Some(message_count as u64),
                Some(version),
                None,
            );
            return Err(format!(
                "Trajectory message serialization task failed: {}",
                error
            ));
        }
    };
    let metric_scan_span = perf_diagnostics::is_enabled()
        .then(|| perf_diagnostics::span(PerfComponent::TrajectoryMetricScan, Some(chat_id), None));
    let metric_scan = tokio::task::spawn_blocking(move || {
        let background_messages_json = retain_background_messages.then(|| messages_json.clone());
        let metrics = collect_metrics.then(|| scan_saved_trajectory_metrics(&messages_json));
        (messages_json, background_messages_json, metrics)
    })
    .await;
    if let Some(span) = metric_scan_span {
        span.finish(
            if metric_scan.is_ok() {
                PerfOutcome::Success
            } else {
                PerfOutcome::Failure
            },
            None,
            Some(message_count as u64),
            Some(version),
            None,
        );
    }
    let (messages_json, background_messages_json, metrics) = match metric_scan {
        Ok(result) => result,
        Err(error) => {
            serialize_span.finish(
                PerfOutcome::Failure,
                None,
                Some(message_count as u64),
                Some(version),
                None,
            );
            return Err(format!("Trajectory metric scan task failed: {}", error));
        }
    };
    Ok((
        messages_json,
        background_messages_json,
        metrics,
        serialize_span,
    ))
}

#[cfg(test)]
pub(crate) fn test_snapshot_prepared_hooks(
) -> &'static StdMutex<std::collections::HashMap<PathBuf, (Arc<Notify>, Arc<Notify>)>> {
    static HOOKS: OnceLock<
        StdMutex<std::collections::HashMap<PathBuf, (Arc<Notify>, Arc<Notify>)>>,
    > = OnceLock::new();
    HOOKS.get_or_init(|| StdMutex::new(std::collections::HashMap::new()))
}

/// Barriers of a checked delete right after it deleted the chat's Python workspace, by chat id:
/// `(deleted, release)`.
#[cfg(any(test, feature = "test-support"))]
pub fn test_workspace_deleted_hooks(
) -> &'static StdMutex<std::collections::HashMap<String, (Arc<Notify>, Arc<Notify>)>> {
    static HOOKS: OnceLock<
        StdMutex<std::collections::HashMap<String, (Arc<Notify>, Arc<Notify>)>>,
    > = OnceLock::new();
    HOOKS.get_or_init(|| StdMutex::new(std::collections::HashMap::new()))
}

/// Barriers right after a save renamed a chat's file into place, by chat id:
/// `(renamed, release)`.
#[cfg(test)]
pub(crate) fn test_rename_hooks(
) -> &'static StdMutex<std::collections::HashMap<String, (Arc<Notify>, Arc<Notify>)>> {
    static HOOKS: OnceLock<
        StdMutex<std::collections::HashMap<String, (Arc<Notify>, Arc<Notify>)>>,
    > = OnceLock::new();
    HOOKS.get_or_init(|| StdMutex::new(std::collections::HashMap::new()))
}

#[cfg(test)]
async fn wait_for_test_rename(chat_id: &str) {
    let hook = test_rename_hooks().lock().unwrap().remove(chat_id);
    if let Some((renamed, release)) = hook {
        renamed.notify_one();
        release.notified().await;
    }
}

#[cfg(test)]
async fn wait_for_test_snapshot_prepared(path: &Path) {
    let hook = test_snapshot_prepared_hooks().lock().unwrap().remove(path);
    if let Some((prepared, release)) = hook {
        prepared.notify_one();
        release.notified().await;
    }
}

async fn persist_trajectory_snapshot_file(
    gcx: Arc<GlobalContext>,
    snapshot: &TrajectorySnapshot,
    existing_no_meta_path: Option<PathBuf>,
    source: TrajectorySourceIdentity,
    trajectory: serde_json::Value,
    message_count: usize,
    serialize_span: perf_diagnostics::PerfSpan,
    expected: Option<&TrajectoryDiskPin>,
    destination_dir: Option<&Path>,
) -> Result<SavedSnapshotFile, String> {
    let mut first_span = Some(serialize_span);
    for _ in 0..4 {
        let span = first_span.take().unwrap_or_else(|| {
            perf_diagnostics::span(
                PerfComponent::TrajectorySerialize,
                Some(&snapshot.chat_id),
                None,
            )
        });
        match persist_trajectory_snapshot_file_coordinated(
            gcx.clone(),
            snapshot,
            existing_no_meta_path.clone(),
            source.clone(),
            trajectory.clone(),
            message_count,
            span,
            expected,
            destination_dir,
        )
        .await?
        {
            SnapshotPersistAttempt::Saved(saved) => return Ok(saved),
            SnapshotPersistAttempt::Conflict if expected.is_some() => return Err(
                "the chat's file changed on disk since the change was planned; nothing was saved"
                    .into(),
            ),
            SnapshotPersistAttempt::Conflict => continue,
        }
    }
    Err("Trajectory changed during all four snapshot commit attempts".into())
}

type SavedSnapshotFile = (PathBuf, String, Value, [u8; 32]);

enum SnapshotPersistAttempt {
    Saved(SavedSnapshotFile),
    Conflict,
}

async fn persist_trajectory_snapshot_file_coordinated(
    gcx: Arc<GlobalContext>,
    snapshot: &TrajectorySnapshot,
    existing_no_meta_path: Option<PathBuf>,
    source: TrajectorySourceIdentity,
    mut trajectory: serde_json::Value,
    message_count: usize,
    mut serialize_span: perf_diagnostics::PerfSpan,
    expected: Option<&TrajectoryDiskPin>,
    destination_dir: Option<&Path>,
) -> Result<SnapshotPersistAttempt, String> {
    let bound_task = crate::tasks::storage::bound_task_matches(
        snapshot
            .task_meta
            .as_ref()
            .map(|meta| meta.task_id.as_str()),
    )?;
    let file_path_result = if let Some(ref task_meta) = snapshot.task_meta {
        safe_new_task_trajectory_file(gcx.clone(), task_meta, &snapshot.chat_id).await
    } else if snapshot.buddy_meta.is_some() {
        safe_new_buddy_trajectory_file(gcx.clone(), &snapshot.chat_id).await
    } else if let Some(path) = existing_no_meta_path.as_ref() {
        Ok(path.clone())
    } else if let Some(base) = destination_dir {
        new_nested_trajectory_file_in(base.to_owned(), &snapshot.chat_id, snapshot.root_chat_id.as_deref()).await
    } else {
        safe_new_nested_trajectory_file(
            gcx.clone(),
            &snapshot.chat_id,
            snapshot.root_chat_id.as_deref(),
            snapshot.link_type.as_deref(),
        )
        .await
    };
    let file_path = match file_path_result {
        Ok(path) => path,
        Err(error) => {
            serialize_span.finish(
                PerfOutcome::Failure,
                None,
                Some(message_count as u64),
                Some(snapshot.version),
                None,
            );
            return Err(error);
        }
    };
    let observed_stamp = trajectory_file_stamp(&file_path).await;
    if expected.is_some_and(|pin| {
        pin.stamp != observed_stamp || pin.path.as_ref().is_some_and(|path| *path != file_path)
    }) {
        serialize_span.finish(
            PerfOutcome::Failure,
            None,
            Some(message_count as u64),
            Some(snapshot.version),
            None,
        );
        return Ok(SnapshotPersistAttempt::Conflict);
    }
    let existing_trajectory =
        match cached_existing_trajectory_object(&file_path, &snapshot.chat_id).await {
            Ok(existing_trajectory) => existing_trajectory,
            Err(error) => {
                serialize_span.finish(
                    PerfOutcome::Failure,
                    None,
                    Some(message_count as u64),
                    Some(snapshot.version),
                    None,
                );
                return Err(error);
            }
        };

    let updated_at = chrono::Utc::now().to_rfc3339();
    trajectory["updated_at"] = serde_json::Value::String(updated_at.clone());
    if let Some(existing_created_at) = existing_trajectory
        .as_ref()
        .and_then(|existing| existing.get("created_at"))
        .and_then(|created_at| created_at.as_str())
        .filter(|created_at| parsed_rfc3339_utc(created_at).is_some())
    {
        trajectory["created_at"] = serde_json::Value::String(existing_created_at.to_string());
    }
    super::app_workspace::keep_newest_app_workspace_in_trajectory(
        &mut trajectory,
        existing_trajectory
            .as_ref()
            .and_then(|existing| existing.get(super::app_workspace::APP_WORKSPACE_KEY)),
    );
    preserve_existing_trajectory_metadata(&mut trajectory, existing_trajectory.as_deref());

    let tmp_path = unique_trajectory_tmp_path(&file_path);
    serialize_span.resume();
    let serialize_tmp_path = tmp_path.clone();
    let serialized = tokio::task::spawn_blocking(move || {
        let write_result = write_pretty_json_to_tmp_file(&serialize_tmp_path, &trajectory);
        (trajectory, write_result)
    })
    .await;
    let (trajectory, write_result) = match serialized {
        Ok((trajectory, write_result)) => {
            serialize_span.finish(
                if write_result.is_ok() {
                    PerfOutcome::Success
                } else {
                    PerfOutcome::Failure
                },
                write_result.as_ref().ok().map(|write| write.byte_len),
                Some(message_count as u64),
                Some(snapshot.version),
                None,
            );
            (trajectory, write_result)
        }
        Err(error) => {
            serialize_span.finish(
                PerfOutcome::Failure,
                None,
                Some(message_count as u64),
                Some(snapshot.version),
                None,
            );
            let _ = fs::remove_file(&tmp_path).await;
            return Err(format!("Trajectory serialization task failed: {}", error));
        }
    };
    let atomic_write_span = perf_diagnostics::span(
        PerfComponent::TrajectoryAtomicWrite,
        Some(&snapshot.chat_id),
        Some(&file_path),
    );
    let write = match write_result {
        Ok(write) => write,
        Err(error) => {
            let _ = fs::remove_file(&tmp_path).await;
            return Err(error);
        }
    };
    let source_sha256 = write.source_sha256;
    #[cfg(test)]
    wait_for_test_snapshot_prepared(&file_path).await;
    let atomic_write_result = async {
        let task_guard = if bound_task {
            let task_meta = snapshot
                .task_meta
                .as_ref()
                .ok_or("Accepted task snapshot missing identity")?;
            Some(
                crate::tasks::storage::locked_task_dir(gcx.clone(), &task_meta.task_id)
                    .await?
                    .1,
            )
        } else {
            None
        };
        super::trajectory_archive::with_trajectory_mutation_lock(async {
            if let Some(guard) = task_guard.as_ref() {
                crate::tasks::storage::validate_task_trajectory_publication(
                    gcx.clone(),
                    guard,
                    snapshot.task_meta.as_ref().unwrap(),
                    &snapshot.chat_id,
                    &file_path,
                )
                .await?;
            }
            let _backing = lock_trajectory_backing(&file_path).await?;
            if trajectory_file_stamp(&file_path).await != observed_stamp {
                return Ok(None);
            }
            let self_write = if trajectory_watcher_self_write_rollout_enabled() {
                register_trajectory_self_write(
                    &file_path,
                    source.clone(),
                    write.byte_len,
                    write.content_hash,
                )
                .await
            } else {
                None
            };
            let installed = async {
                if expected.is_some() {
                    sync_trajectory_file(&tmp_path).await?;
                }
                atomic_write_file_coordinated(&tmp_path, &file_path).await?;
                if expected.is_some() {
                    crate::file_activity::sync_dir(
                        file_path.parent().ok_or("Missing trajectory parent")?,
                    )
                    .await?;
                }
                Ok::<(), String>(())
            }
            .await;
            if let Err(error) = installed {
                discard_trajectory_self_write(self_write);
                return Err(error);
            }
            let stamp = trajectory_file_stamp(&file_path).await;
            complete_trajectory_self_write(self_write).await;
            Ok(Some(stamp))
        })
        .await
    }
    .await;
    if !matches!(&atomic_write_result, Ok(Some(_))) {
        let _ = fs::remove_file(&tmp_path).await;
    }
    atomic_write_span.finish(
        if atomic_write_result.is_ok() {
            PerfOutcome::Success
        } else {
            PerfOutcome::Failure
        },
        None,
        Some(message_count as u64),
        Some(snapshot.version),
        None,
    );
    let Some(backing_stamp) = atomic_write_result? else {
        return Ok(SnapshotPersistAttempt::Conflict);
    };
    #[cfg(test)]
    record_trajectory_physical_write(&snapshot.chat_id);
    #[cfg(test)]
    wait_for_test_rename(&snapshot.chat_id).await;

    cache_written_trajectory_metadata(&file_path, &snapshot.chat_id, &trajectory, backing_stamp);

    info!(
        "Saved trajectory for chat {} ({} messages) to {:?}",
        snapshot.chat_id, message_count, file_path
    );
    Ok(SnapshotPersistAttempt::Saved((
        file_path,
        updated_at,
        trajectory,
        source_sha256,
    )))
}

async fn prepare_saved_entry(
    dir: &Path,
    file_path: &Path,
    snapshot: &TrajectorySnapshot,
    trajectory: Value,
    source_hint: Option<TrajectorySourceIdentity>,
    source_sha256: [u8; 32],
    message_count: usize,
    projection_metrics: TrajectoryMetrics,
) -> Result<trajectory_index::TrajectoryIndexEntry, String> {
    let projection_span = perf_diagnostics::span(
        PerfComponent::TrajectoryIndexProjection,
        Some(&snapshot.chat_id),
        Some(file_path),
    );
    let dir_owned = dir.to_path_buf();
    let path_owned = file_path.to_path_buf();
    let entry = tokio::task::spawn_blocking(move || {
        trajectory_index::entry_from_saved_trajectory(
            &dir_owned,
            &path_owned,
            trajectory,
            source_hint,
            source_sha256,
            message_count,
            &projection_metrics,
        )
    })
    .await
    .map_err(|e| format!("Trajectory index projection task failed: {e}"))
    .and_then(|entry| entry);
    projection_span.finish(
        if entry.is_ok() {
            PerfOutcome::Success
        } else {
            PerfOutcome::Failure
        },
        None,
        Some(message_count as u64),
        Some(snapshot.version),
        None,
    );
    entry
}

async fn prepare_normal_snapshot_event(
    app: &AppState,
    snapshot: &TrajectorySnapshot,
    message_count: usize,
    metrics: Option<TrajectoryMetrics>,
    updated_at: String,
) -> TrajectoryEvent {
    let effective_root = snapshot
        .root_chat_id
        .clone()
        .unwrap_or_else(|| snapshot.chat_id.clone());
    let sessions = app.chat.sessions.clone();
    let source = TrajectorySourceIdentity::Normal;
    let live_session = sessions.read().await.get(&snapshot.chat_id).cloned();
    let runtime = live_session.as_ref().and_then(|session| {
        let session = session.try_lock().ok()?;
        Some(if source.matches_session(&session) {
            (
                session.runtime.state.to_string(),
                session.runtime.error.clone(),
                session.thread.worktree.clone(),
            )
        } else {
            (SessionState::Idle.to_string(), None, None)
        })
    });
    let (session_state, session_error, session_worktree) = match runtime {
        Some((state, error, worktree)) => (Some(state), error, worktree),
        None if live_session.is_none() => (Some(SessionState::Idle.to_string()), None, None),
        None => (None, None, None),
    };
    let metrics = metrics.unwrap_or_default();
    let (total_lines_added, total_lines_removed) = metrics.line_changes;
    let (tasks_total, tasks_done, tasks_failed) =
        goal_task_progress(snapshot.goal.as_ref()).unwrap_or(metrics.task_progress);
    let token_totals = metrics.token_totals;
    TrajectoryEvent {
        event_type: "updated".to_string(),
        persistence_pending: None,
        id: snapshot.chat_id.clone(),
        updated_at: Some(updated_at),
        title: Some(trajectory_meta_title(&snapshot.title)),
        is_title_generated: Some(snapshot.is_title_generated),
        session_state,
        error: session_error,
        message_count: Some(message_count),
        authors: Some(metrics.authors),
        parent_id: snapshot.parent_id.clone(),
        link_type: snapshot.link_type.clone(),
        root_chat_id: Some(effective_root),
        task_id: None,
        task_role: None,
        agent_id: None,
        card_id: None,
        model: Some(snapshot.model.clone()),
        mode: Some(snapshot.mode.clone()),
        worktree: snapshot.worktree.clone().or(session_worktree),
        total_lines_added: Some(total_lines_added),
        total_lines_removed: Some(total_lines_removed),
        tasks_total: Some(tasks_total),
        tasks_done: Some(tasks_done),
        tasks_failed: Some(tasks_failed),
        total_prompt_tokens: Some(token_totals.prompt_tokens),
        total_completion_tokens: Some(token_totals.completion_tokens),
        total_tokens: Some(token_totals.total_tokens),
        total_cache_read_tokens: Some(token_totals.cache_read_tokens),
        total_cache_creation_tokens: Some(token_totals.cache_creation_tokens),
        total_cost_usd: token_totals.cost_usd,
    }
}

async fn publish_trajectory_snapshot_updates(
    gcx: Arc<GlobalContext>,
    app: &AppState,
    snapshot: &TrajectorySnapshot,
    file_path: &Path,
    trajectory: serde_json::Value,
    source_sha256: [u8; 32],
    message_count: usize,
    metrics: Option<TrajectoryMetrics>,
    background_messages_json: Option<Vec<serde_json::Value>>,
    updated_at: String,
    should_generate_title: bool,
    allow_background_generation: bool,
) -> Result<(), String> {
    if trajectory_save_projects_index_entry(snapshot) {
        if let Some(dir) = index_dir_for_trajectory_file(gcx.clone(), file_path).await {
            let source_hint = if let Some(task_meta) = snapshot.task_meta.as_ref() {
                Some(TrajectorySourceIdentity::from_task_meta(task_meta))
            } else if snapshot.buddy_meta.is_some() {
                Some(TrajectorySourceIdentity::Buddy)
            } else {
                Some(TrajectorySourceIdentity::Normal)
            };
            let projection_metrics = metrics
                .as_ref()
                .ok_or("Missing saved trajectory metrics")?
                .clone();
            let entry = prepare_saved_entry(
                &dir,
                file_path,
                snapshot,
                trajectory,
                source_hint,
                source_sha256,
                message_count,
                projection_metrics,
            )
            .await;
            trajectory_index::upsert_trajectory_index_entry_with_rollout(
                &app.chat.trajectory_index_coordinator,
                &dir,
                entry?,
            )
            .await?;
        }
    } else if let Some(parent) = file_path.parent() {
        match prune_internal_traces_throttled(parent, &app.python_tool.registry).await {
            Ok(0) => {}
            Ok(removed) => info!("pruned {removed} old internal traces from {:?}", parent),
            Err(error) => warn!("internal trace pruning failed: {error}"),
        }
    }

    if snapshot.buddy_meta.is_some() {
        prune_buddy_conversations_throttled(gcx.clone()).await;
    }

    if trajectory_save_publishes_normal_event(snapshot) {
        let event =
            prepare_normal_snapshot_event(app, snapshot, message_count, metrics, updated_at).await;
        let _ = app.chat.trajectory_events_tx.send(event);

        if should_generate_title {
            let _ = spawn_title_generation_task(
                gcx.clone(),
                snapshot.chat_id.clone(),
                background_messages_json.unwrap_or_default(),
                file_path.to_path_buf(),
                TrajectorySourceIdentity::Normal,
            );
        }
    } else if snapshot.task_meta.is_none() && snapshot.buddy_meta.is_some() {
        if should_generate_title {
            let _ = spawn_title_generation_task(
                gcx.clone(),
                snapshot.chat_id.clone(),
                background_messages_json.unwrap_or_default(),
                file_path.to_path_buf(),
                TrajectorySourceIdentity::Buddy,
            );
        }
    } else if let Some(ref task_meta) = snapshot.task_meta {
        let mut background_messages_json = background_messages_json.unwrap_or_default();

        if should_generate_title {
            let _ = spawn_title_generation_task(
                gcx.clone(),
                snapshot.chat_id.clone(),
                background_messages_json.clone(),
                file_path.to_path_buf(),
                TrajectorySourceIdentity::from_task_meta(task_meta),
            );
        }

        if allow_background_generation && task_meta.role == "planner" {
            let user_message_count = count_user_messages(&background_messages_json);
            if user_message_count >= 1 {
                spawn_task_name_generation_task(
                    gcx,
                    task_meta.task_id.clone(),
                    std::mem::take(&mut background_messages_json),
                );
            }
        }
    }

    Ok(())
}

async fn save_trajectory_snapshot_inner(
    gcx: Arc<GlobalContext>,
    snapshot: TrajectorySnapshot,
) -> Result<(), String> {
    save_trajectory_snapshot_inner_options(gcx, snapshot, true).await
}

#[cfg(any(test, feature = "test-support"))]
pub async fn save_tool_refresh_snapshot(
    gcx: Arc<GlobalContext>,
    snapshot: TrajectorySnapshot,
) -> Result<(), String> {
    save_trajectory_snapshot_inner_options(gcx, snapshot, false)
        .await
        .map(|_| ())
}

/// What a saved snapshot still has to publish: its index entry and its chat events.
pub(crate) struct SnapshotPublication {
    gcx: Arc<GlobalContext>,
    app: AppState,
    snapshot: TrajectorySnapshot,
    file_path: PathBuf,
    trajectory: serde_json::Value,
    source_sha256: [u8; 32],
    message_count: usize,
    metrics: Option<TrajectoryMetrics>,
    background_messages_json: Option<Vec<serde_json::Value>>,
    updated_at: String,
    should_generate_title: bool,
    allow_background_generation: bool,
}

impl SnapshotPublication {
    pub(crate) async fn publish(self) -> Result<(), String> {
        publish_trajectory_snapshot_updates(
            self.gcx,
            &self.app,
            &self.snapshot,
            &self.file_path,
            self.trajectory,
            self.source_sha256,
            self.message_count,
            self.metrics,
            self.background_messages_json,
            self.updated_at,
            self.should_generate_title,
            self.allow_background_generation,
        )
        .await
    }
}

fn trajectory_save_projects_index_entry(snapshot: &TrajectorySnapshot) -> bool {
    !is_internal_trace_link_type(snapshot.link_type.as_deref())
}

fn trajectory_save_publishes_normal_event(snapshot: &TrajectorySnapshot) -> bool {
    snapshot.task_meta.is_none() && snapshot.buddy_meta.is_none()
}

fn trajectory_save_needs_metrics(snapshot: &TrajectorySnapshot) -> bool {
    trajectory_save_projects_index_entry(snapshot)
        || trajectory_save_publishes_normal_event(snapshot)
}

async fn save_trajectory_snapshot_inner_options(
    gcx: Arc<GlobalContext>,
    snapshot: TrajectorySnapshot,
    allow_background_generation: bool,
) -> Result<(), String> {
    match persist_trajectory_snapshot(
        gcx,
        snapshot,
        allow_background_generation,
        None,
        None,
        None,
    )
    .await?
    {
        Some(publication) => publication.publish().await,
        None => Ok(()),
    }
}

/// Writes the snapshot's file; `None` when there is nothing to save. The index entry and the
/// chat events are left to the returned publication.
async fn persist_trajectory_snapshot(
    gcx: Arc<GlobalContext>,
    mut snapshot: TrajectorySnapshot,
    allow_background_generation: bool,
    expected: Option<&TrajectoryDiskPin>,
    initial_planner_creation: Option<&str>,
    destination_dir: Option<&Path>,
) -> Result<Option<SnapshotPublication>, String> {
    validate_trajectory_id(&snapshot.chat_id).map_err(|e| e.message)?;
    let chat_id = snapshot.chat_id.clone();
    let app = AppState::from_gcx(gcx.clone()).await;
    let existing_no_meta_path = if snapshot.task_meta.is_none() && snapshot.buddy_meta.is_none() {
        find_normal_snapshot_file(
            gcx.clone(),
            &snapshot.chat_id,
            snapshot.root_chat_id.as_deref(),
            !is_internal_trace_link_type(snapshot.link_type.as_deref()),
        )
        .await
        .map(|candidate| candidate.path)
    } else {
        None
    };
    if snapshot.messages.is_empty()
        && snapshot.pending_deliveries.is_empty()
        && snapshot.pending_browser_decision.is_none()
        && snapshot.task_meta.is_none()
        && snapshot.buddy_meta.is_none()
        && snapshot.created_by.is_none()
        && snapshot.frozen_request_prefix.is_none()
        && snapshot.app_workspace.is_none()
        && snapshot.goal.is_none()
        && snapshot.auto_compression_cap.is_none()
        && !snapshot.auto_compression_cap_pending
        && snapshot.title.is_empty()
        && existing_no_meta_path.is_none()
    {
        return Ok(None);
    }

    let message_count = snapshot.messages.len();
    let collect_metrics = trajectory_save_needs_metrics(&snapshot);
    let should_generate_title = allow_background_generation
        && is_placeholder_title(&snapshot.title)
        && !snapshot.is_title_generated
        && message_count > 0;
    let should_generate_task_name = snapshot
        .task_meta
        .as_ref()
        .is_some_and(|task_meta| task_meta.role == "planner");
    let retain_background_messages = should_generate_title || should_generate_task_name;
    let messages = std::mem::take(&mut snapshot.messages);
    let (messages_json, background_messages_json, metrics, serialize_span) =
        serialize_trajectory_snapshot_messages(
            messages,
            retain_background_messages,
            collect_metrics,
            &chat_id,
            message_count,
            snapshot.version,
        )
        .await?;
    let mut trajectory = trajectory_value_from_snapshot(&snapshot, messages_json)?;
    if let Some(scope) = &snapshot.admission_scope {
        trajectory["admission_scope"] = json!(scope);
    }
    if let Some(creation) = initial_planner_creation {
        trajectory[INITIAL_PLANNER_CREATION_KEY] = json!(creation);
    }
    let source = if let Some(task_meta) = snapshot.task_meta.as_ref() {
        TrajectorySourceIdentity::from_task_meta(task_meta)
    } else if snapshot.buddy_meta.is_some() {
        TrajectorySourceIdentity::Buddy
    } else {
        TrajectorySourceIdentity::Normal
    };
    let (file_path, updated_at, trajectory, source_sha256) =
        persist_trajectory_snapshot_file(
            gcx.clone(),
            &snapshot,
            existing_no_meta_path,
            source,
            trajectory,
            message_count,
            serialize_span,
            expected,
            destination_dir,
        )
        .await?;
    Ok(Some(SnapshotPublication {
        gcx,
        app,
        snapshot,
        file_path,
        trajectory,
        source_sha256,
        message_count,
        metrics,
        background_messages_json,
        updated_at,
        should_generate_title,
        allow_background_generation,
    }))
}

pub(super) struct PreparedLiveWriter {
    key: super::persistence::SourceKey,
    relative: PathBuf,
    path: PathBuf,
    pin: super::persistence::FilePin,
    existing_metadata: Option<Arc<serde_json::Map<String, serde_json::Value>>>,
}

impl PreparedLiveWriter {
    pub(super) fn revoke_previous(self, app: &AppState) {
        app.chat.sessions.3.revoke_current(&self.key);
    }

    pub(super) fn bind(
        self,
        app: &AppState,
        session: &mut ChatSession,
        owner: std::sync::Weak<AMutex<ChatSession>>,
    ) -> Result<(), String> {
        register_live_writer(
            app, session, owner, self.key, self.relative, self.path, self.pin, self.existing_metadata,
        )
    }
}

pub(super) async fn prepare_live_writer(
    app: &AppState,
    thread: &refact_chat_api::ThreadParams,
    open_binding: Option<(PathBuf, super::persistence::FilePin)>,
) -> Result<Option<PreparedLiveWriter>, String> {
    use super::persistence::{SourceKey, SourceKind};
    if is_internal_trace_link_type(thread.link_type.as_deref()) {
        return Ok(None);
    }
    let (path, pin) = match open_binding {
        Some(open) => open,
        None => (
            snapshot_target_path(
                app.gcx.clone(),
                &thread.id,
                thread.task_meta.as_ref(),
                thread.buddy_meta.is_some(),
                thread.root_chat_id.as_deref(),
                thread.link_type.as_deref(),
            )
            .await?,
            None,
        ),
    };
    let existing_metadata = if pin.is_some() {
        cached_existing_trajectory_object(&path, &thread.id).await?
    } else {
        None
    };
    let parent = path.parent().ok_or("Missing trajectory parent")?;
    let root = fs::canonicalize(parent)
        .await
        .map_err(|err| err.to_string())?;
    let relative = PathBuf::from(path.file_name().ok_or("Missing trajectory filename")?);
    let kind = if let Some(meta) = &thread.task_meta {
        SourceKind::Task(meta.task_id.clone())
    } else if thread.buddy_meta.is_some() {
        SourceKind::Buddy(root.to_string_lossy().into_owned())
    } else {
        SourceKind::Normal
    };
    let key = SourceKey {
        root,
        kind,
        chat_id: thread.id.clone(),
    };
    Ok(Some(PreparedLiveWriter { key, relative, path, pin, existing_metadata }))
}

/// Copy visible prose, never the source's active prompt, tools, attachments,
/// incomplete tool exchanges, worktree, task metadata, or goal state.
pub(super) fn detached_worker_history(messages: &[ChatMessage]) -> Vec<ChatMessage> {
    let mut history: Vec<_> = messages.iter().filter_map(|message| {
        if !matches!(message.role.as_str(), "user" | "assistant")
            || matches!(&message.content, crate::call_validation::ChatContent::ContextFiles(_))
        {
            return None;
        }
        let text = message.content.content_text_only();
        (!text.trim().is_empty()).then(|| ChatMessage::new(message.role.clone(), text))
    }).collect();
    history.push(ChatMessage::new("cd_instruction".into(),
        "Task custody transferred. This is an ordinary conversation with copied text for reference only. Do not resume the old task, operate on its checkout or board, replay its tools, or claim its work. For task work, ask the active planner to assign a new worker. You can discuss the history or yield.".into(),
    ));
    history
}

/// Drop only this attempt's trajectory writer. History remains available in
/// memory and on disk; no task/worktree state is modified here.
pub(super) fn retire_worker_writer(session: &mut ChatSession) {
    if let Some(source) = session.persistence_source.take() {
        source.revoke();
    }
    session.worker_restore_authority = super::types::WorkerRestoreAuthority::RetiredHistorical;
    session.persistence_binding = None;
    session.trajectory_dirty = false;
}

pub(super) async fn bind_live_writer(
    app: &AppState,
    session_arc: &Arc<AMutex<ChatSession>>,
) -> Result<(), String> {
    let (thread, open_binding) = {
        let session = session_arc.lock().await;
        if session.persistence_source.is_some()
            || session.worker_restore_authority == super::types::WorkerRestoreAuthority::RetiredHistorical
        {
            return Ok(());
        }
        (session.thread.clone(), session.persistence_binding.clone())
    };
    let Some(writer) = prepare_live_writer(app, &thread, open_binding.clone()).await? else {
        return Ok(());
    };
    let mut session = session_arc.lock().await;
    if session.closed
        || session.persistence_binding != open_binding
        || session.persistence_source.is_some()
        || session.worker_restore_authority == super::types::WorkerRestoreAuthority::RetiredHistorical
    {
        return Ok(());
    }
    writer.bind(app, &mut session, Arc::downgrade(session_arc))
}

pub(super) fn bind_fresh_writer(
    app: &AppState,
    session: &mut ChatSession,
    owner: std::sync::Weak<AMutex<ChatSession>>,
    storage_root: &Path,
    has_workspace: bool,
) -> Result<(), String> {
    use super::persistence::{SourceKey, SourceKind};
    let chat_id = session.chat_id.clone();
    let mut relative = if has_workspace {
        PathBuf::from(".refact")
    } else {
        PathBuf::new()
    };
    relative.extend(["trajectories", &chat_id, &format!("{chat_id}.json")]);
    let path = storage_root.join(&relative);
    let key = SourceKey {
        root: storage_root.to_path_buf(),
        kind: SourceKind::Normal,
        chat_id,
    };
    register_live_writer(app, session, owner, key, relative, path, None, None)
}

struct LiveSnapshotMessages<'a> {
    history: &'a super::persistence::history::History,
    projection: &'a std::cell::RefCell<(usize, SnapshotMetrics)>,
}

impl Serialize for LiveSnapshotMessages<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::{Error as _, SerializeSeq};
        let mut seq = serializer.serialize_seq(None)?;
        for message in self
            .history
            .iter()
            .filter(|message| retain_in_snapshot(message))
        {
            let value = encode_live_snapshot_message(message).map_err(S::Error::custom)?;
            let mut projection = self.projection.borrow_mut();
            projection.0 += 1;
            projection.1.observe(&value);
            seq.serialize_element(&value)?;
        }
        seq.end()
    }
}

struct LiveSnapshotDocument<'a> {
    metadata: &'a serde_json::Map<String, Value>,
    messages: LiveSnapshotMessages<'a>,
}

impl Serialize for LiveSnapshotDocument<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(self.metadata.len()))?;
        for (key, value) in self.metadata {
            if key == "messages" {
                map.serialize_entry(key, &self.messages)?;
            } else {
                map.serialize_entry(key, value)?;
            }
        }
        map.end()
    }
}

fn register_live_writer(
    app: &AppState,
    session: &mut ChatSession,
    weak: std::sync::Weak<AMutex<ChatSession>>,
    key: super::persistence::SourceKey,
    relative: PathBuf,
    path: PathBuf,
    pin: super::persistence::FilePin,
    existing_metadata: Option<Arc<serde_json::Map<String, serde_json::Value>>>,
) -> Result<(), String> {
    use super::persistence::SnapshotView;
    if session.persistence_history.len() != session.messages.len() {
        session.refresh_persistence_history();
    }
    let incarnation = uuid::Uuid::new_v4();
    let generation = incarnation.simple().to_string();
    let capture_owner = weak.clone();
    let source = app
        .chat
        .sessions
        .3
        .bind(
            key,
            incarnation,
            relative,
            pin,
            session.trajectory_version,
            !session.trajectory_dirty,
            move || {
                let weak = capture_owner.clone();
                let generation = generation.clone();
                let existing_metadata = existing_metadata.clone();
                Box::pin(async move {
                    let owner = weak.upgrade()?;
                    let (snapshot, history) = {
                        let session = owner.lock().await;
                        let mut snapshot = trajectory_snapshot_with(&session, &session.thread, &[]);
                        snapshot.persistence = Some(
                            refact_chat_history::trajectory_snapshot::SnapshotPersistence {
                                generation,
                                version: session.trajectory_version,
                                interrupted_draft: session
                                    .draft_message
                                    .as_ref()
                                    .and_then(interrupted_draft_view),
                            },
                        );
                        (snapshot, session.persistence_history.clone())
                    };
                    let version = snapshot.version;
                    let delivery_ids = snapshot_delivery_ids(&history);
                    Some(SnapshotView {
                        version,
                        delivery_ids,
                        encode: Box::new(move |out| {
                            let mut value = trajectory_value_from_snapshot(&snapshot, Vec::new())
                                .map_err(|err| serde_json::Error::io(std::io::Error::other(err)))?;
                            preserve_existing_trajectory_metadata(
                                &mut value,
                                existing_metadata.as_deref(),
                            );
                            value["updated_at"] =
                                serde_json::Value::String(chrono::Utc::now().to_rfc3339());
                            let projection = std::cell::RefCell::new((0, SnapshotMetrics::default()));
                            let metadata = value.as_object().expect("trajectory snapshot is an object");
                            serde_json::to_writer_pretty(out, &LiveSnapshotDocument {
                                metadata,
                                messages: LiveSnapshotMessages { history: &history, projection: &projection },
                            })?;
                            let (message_count, metrics) = projection.into_inner();
                            Ok(Some(super::persistence::Projection {
                                metadata: value,
                                message_count,
                                metrics: metrics.finish(),
                            }))
                        }),
                    })
                })
            },
        )
        .ok_or("Trajectory writer is closing")?;
    if pin.is_some() && !session.trajectory_dirty {
        // Bound clean over a committed file: that file holds this history.
        source.seed_committed_deliveries(
            session.trajectory_version,
            snapshot_delivery_ids(&session.persistence_history),
        );
    }
    use crate::event_bus_core::{chat_key, hub::Partition};
    use refact_runtime_api::event_bus::Topic;

    let mut status = source.subscribe();
    let key = chat_key(&app.gcx, Topic::ChatPersistence, &session.chat_id);
    source.with_current_status(|status| {
        if app.gcx.event_bus.reset(Partition::Project, key.clone(), status).is_err() {
            app.gcx.event_bus.checkpoint_unavailable(Partition::Project, key.clone());
        }
    });
    let gcx = Arc::downgrade(&app.gcx);
    session.persistence_binding = Some((path.clone(), pin));
    session.persistence_source = Some(source);
    tokio::spawn(async move {
        while status.changed().await.is_ok() {
            let state = status.borrow_and_update().clone();
            let Some(owner) = weak.upgrade() else { return };
            let mut live = owner.lock().await;
            let Some(source) = live.persistence_source.as_ref()
                .filter(|source| source.id() == state.incarnation).cloned() else { return };
            let was_dirty = live.trajectory_dirty;
            if let Some(saved) = state.saved_version {
                live.complete_trajectory_commit(saved);
                live.trajectory_commit_notify.notify_waiters();
            }
            let became_clean = was_dirty
                && !live.trajectory_dirty
                && !live.closed
                && live.thread.buddy_meta.is_none();
            let Some(context) = gcx.upgrade() else { return };
            if let Some(committed) = context.chat_sessions.owner_guard(&live.chat_id) {
                committed.with_owner(&owner, || live.publish_persistence_status(&context, &key, true));
            }
            drop(live);
            drop(owner);
            if became_clean {
                let result = match state.saved_version.and_then(|version| source.take_projection(version)) {
                    Some(committed) => index_live_commit(context.clone(), &path, &source, committed).await,
                    None => Ok(()),
                };
                if let Err(error) = result {
                    warn!(%error, "Saved trajectory index can be rebuilt from the snapshot");
                }
                let Some(owner) = weak.upgrade() else { return };
                let live = owner.lock().await;
                if live
                    .persistence_source
                    .as_ref()
                    .is_some_and(|source| source.id() == state.incarnation)
                    && !live.closed
                {
                    live.emit_trajectory_title_change(live.thread.title.clone());
                }
            }
        }
    });
    Ok(())
}

/// Takes the backing lock of `chat_id`'s trajectory as an external writer would. A cooperating
/// writer (a save, a publication, the live writer's own checks) may hold it for a moment, so wait
/// for it like `wait_trajectory_backing` does, however long a loaded machine takes; the generous
/// watchdog only turns a lock that is never released into a failure.
#[cfg(any(test, feature = "test-support"))]
pub async fn hold_live_writer_for_test(
    app: &AppState,
    chat_id: &str,
) -> (impl Send + Sync, PathBuf) {
    use refact_runtime_api::event_bus::payload::ChatPersistenceFailure;
    let path = snapshot_target_path(app.gcx.clone(), chat_id, None, false, None, None)
        .await
        .unwrap();
    let lock_path = path.with_extension("trajectory.lock");
    let lock = tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            match super::persistence::source_lock(&lock_path) {
                Ok(lock) => return lock,
                Err(ChatPersistenceFailure::SourceBusy) => {
                    tokio::time::sleep(Duration::from_millis(5)).await
                }
                Err(reason) => panic!("trajectory backing unavailable: {reason:?}"),
            }
        }
    })
    .await
    .expect("watchdog: the trajectory backing stayed busy for 120 s");
    (lock, path)
}

#[cfg(any(test, feature = "test-support"))]
pub async fn bind_saved_live_writer_for_test(
    app: &AppState,
    session: &Arc<AMutex<ChatSession>>,
) {
    if session.lock().await.persistence_source.is_some() {
        return;
    }
    let chat_id = session.lock().await.chat_id.clone();
    let path = find_trajectory_path(app.gcx.clone(), &chat_id)
        .await
        .unwrap();
    let pin = super::persistence::pin_for_bytes(&fs::read(&path).await.unwrap());
    session.lock().await.persistence_binding = Some((path, pin));
    bind_live_writer(app, session).await.unwrap();
}

#[cfg(any(test, feature = "test-support"))]
pub async fn wait_live_writer_conflict_for_test(session: &Arc<AMutex<ChatSession>>) {
    use refact_runtime_api::event_bus::payload::{ChatPersistenceFailure, ChatPersistenceState};
    let mut status = session
        .lock()
        .await
        .persistence_source
        .as_ref()
        .unwrap()
        .subscribe();
    tokio::time::timeout(
        Duration::from_secs(10),
        status.wait_for(|state| {
            state.state
                == ChatPersistenceState::Failed {
                    reason: ChatPersistenceFailure::SourceConflict,
                }
        }),
    )
    .await
    .unwrap()
    .unwrap();
}

#[cfg(any(test, feature = "test-support"))]
pub async fn wait_live_writer_for_test(app: &AppState, session: &Arc<AMutex<ChatSession>>) {
    bind_live_writer(app, session).await.unwrap();
    let (mut status, target) = {
        let session = session.lock().await;
        (
            session.persistence_source.as_ref().unwrap().subscribe(),
            session.trajectory_version,
        )
    };
    tokio::time::timeout(
        Duration::from_secs(10),
        status.wait_for(|status| {
            status
                .saved_version
                .is_some_and(|version| version >= target)
        }),
    )
    .await
    .unwrap()
    .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let (saved, notify) = {
                let live = session.lock().await;
                (
                    live.trajectory_committed_version,
                    live.trajectory_commit_notify.clone(),
                )
            };
            let ready = notify.notified();
            tokio::pin!(ready);
            ready.as_mut().enable();
            if saved >= target || session.lock().await.trajectory_committed_version >= target {
                return;
            }
            ready.await;
        }
    })
    .await
    .unwrap();
}

pub async fn flush_all_trajectories(app: AppState) -> Result<(), Vec<String>> {
    app.gcx.shutdown.cancelled().await;
    let pending = app
        .chat
        .sessions
        .3
        .close(tokio::time::Instant::now() + TRAJECTORY_FLUSH_TIMEOUT)
        .await;
    if pending.is_empty() {
        return Ok(());
    }
    Err(pending
        .into_iter()
        .map(|(key, status)| {
            format!(
                "{} ({:?}): requested {}, saved {:?}, status {:?}",
                key.chat_id, key.kind, status.live_version, status.saved_version, status.state,
            )
        })
        .collect())
}

pub fn maybe_save_trajectory_background(app: AppState, session_arc: Arc<AMutex<ChatSession>>) {
    if app.runtime.shutdown_flag.load(Ordering::Relaxed) {
        return;
    }
    if let Ok(session) = session_arc.try_lock() {
        if session.persistence_source.is_some() {
            return;
        }
    }
    tokio::spawn(async move {
        if let Err(error) = bind_live_writer(&app, &session_arc).await {
            warn!(%error, "Trajectory writer binding failed");
        }
    });
}

pub(super) async fn observe_landed_reply_snapshot(
    app: &AppState,
    session: &Arc<AMutex<ChatSession>>,
    delivery_id: &str,
) -> bool {
    if bind_live_writer(app, session).await.is_err() {
        return false;
    }
    let (target, mut status) = {
        let live = session.lock().await;
        if !live.messages.iter().any(|message| {
            refact_core::chat_types::delivery_id_of_message(message) == Some(delivery_id)
        }) {
            return false;
        }
        let Some(source) = live.persistence_source.as_ref() else {
            return false;
        };
        (live.trajectory_version, source.subscribe())
    };
    use refact_runtime_api::event_bus::payload::{ChatPersistenceFailure, ChatPersistenceState};
    let result = tokio::time::timeout(
        TRAJECTORY_FLUSH_TIMEOUT,
        status.wait_for(|state| {
            state.saved_version.is_some_and(|saved| saved >= target)
                || state.state
                    == ChatPersistenceState::Failed {
                        reason: ChatPersistenceFailure::SourceConflict,
                    }
        }),
    )
    .await;
    matches!(result, Ok(Ok(state)) if state.saved_version.is_some_and(|saved| saved >= target))
}

pub fn live_trajectory_is_saved(session: &ChatSession) -> bool {
    session.persistence_source.as_ref().is_some_and(|source| {
        source
            .status()
            .saved_version
            .is_some_and(|version| version >= session.trajectory_version)
    })
}

#[cfg(any(test, feature = "test-support"))]
pub async fn wait_live_writer_failure_for_test(
    app: &AppState,
    session: &Arc<AMutex<ChatSession>>,
) -> refact_runtime_api::event_bus::payload::ChatPersistenceFailure {
    use refact_runtime_api::event_bus::payload::ChatPersistenceState;
    bind_live_writer(app, session).await.unwrap();
    let (mut status, target) = {
        let session = session.lock().await;
        (
            session.persistence_source.as_ref().unwrap().subscribe(),
            session.trajectory_version,
        )
    };
    let state = tokio::time::timeout(
        Duration::from_secs(10),
        status.wait_for(|status| {
            status.live_version >= target
                && matches!(status.state, ChatPersistenceState::Failed { .. })
        }),
    )
    .await
    .unwrap()
    .unwrap()
    .state;
    let ChatPersistenceState::Failed {
        reason,
    } = state
    else {
        unreachable!()
    };
    reason
}

pub(crate) async fn persist_loaded_trajectory_repair_raw(
    gcx: Arc<GlobalContext>,
    repair: &TrajectoryRepairPatch,
) -> Result<String, String> {
    let chat_id = &repair.chat_id;
    validate_trajectory_id(chat_id).map_err(|e| e.message)?;
    let file_path = &repair.source_path;
    if !trajectory_source_path_is_allowed(gcx.clone(), file_path).await {
        return Err(format!(
            "Trajectory source path is not in an approved trajectory root: {}",
            file_path.display()
        ));
    }
    let content = tokio::fs::read_to_string(&file_path)
        .await
        .map_err(|e| format!("Failed to read trajectory: {}", e))?;
    let mut trajectory = serde_json::from_str::<serde_json::Value>(&content)
        .map_err(|e| format!("Failed to parse trajectory: {}", e))?;
    let trajectory_object = trajectory
        .as_object_mut()
        .ok_or_else(|| "Trajectory JSON root must be an object".to_string())?;
    let current_chat_id = trajectory_object.get("id").and_then(|value| value.as_str());
    if current_chat_id != Some(chat_id.as_str()) {
        return Err(format!(
            "Trajectory source id mismatch for repair: expected {}, found {}",
            chat_id,
            current_chat_id.unwrap_or("<missing>")
        ));
    }

    trajectory_object.remove("previous_response_id");
    trajectory_object.remove("sent_provider_history");
    trajectory_object.insert("codex_developer_instructions".into(), json!(true));
    trajectory_object.remove("claude_code_identity");
    match &repair.frozen_request_prefix {
        Some(frozen_request_prefix) => {
            trajectory_object.insert(
                "frozen_request_prefix".to_string(),
                serde_json::to_value(frozen_request_prefix).map_err(|e| e.to_string())?,
            );
        }
        None => {
            trajectory_object.remove("frozen_request_prefix");
        }
    }
    trajectory_object.insert(
        "created_at".to_string(),
        serde_json::Value::String(repair.created_at.clone()),
    );
    trajectory_object.insert(
        "auto_approve_editing_tools".to_string(),
        json!(repair.auto_approve_editing_tools),
    );
    trajectory_object.insert(
        "auto_approve_dangerous_commands".to_string(),
        json!(repair.auto_approve_dangerous_commands),
    );
    let updated_at = chrono::Utc::now().to_rfc3339();
    trajectory_object.insert(
        "updated_at".to_string(),
        serde_json::Value::String(updated_at.clone()),
    );

    let tmp_path = unique_trajectory_tmp_path(file_path);
    let (trajectory, json_result) = tokio::task::spawn_blocking(move || {
        let json_result = serde_json::to_string_pretty(&trajectory)
            .map_err(|e| format!("Failed to serialize trajectory: {}", e));
        (trajectory, json_result)
    })
    .await
    .map_err(|e| format!("Trajectory repair serialization task failed: {}", e))?;
    atomic_write_json_with_tmp_path(
        file_path,
        &tmp_path,
        json_result,
        Some("Failed to write trajectory"),
        Some(trajectory_index::source_from_hint_or_value(
            &trajectory,
            None,
        )),
    )
    .await?;
    if let Some(dir) = index_dir_for_trajectory_file(gcx.clone(), file_path).await {
        let source_hint = Some(trajectory_index::source_from_hint_or_value(
            &trajectory,
            None,
        ));
        trajectory_index::upsert_trajectory_index_entry_from_owned_value_with_rollout(
            &AppState::from_gcx(gcx)
                .await
                .chat
                .trajectory_index_coordinator,
            &dir,
            file_path,
            trajectory,
            source_hint,
        )
        .await?;
    }
    Ok(updated_at)
}

async fn persist_loaded_trajectory_repair(gcx: Arc<GlobalContext>, mut loaded: LoadedTrajectory) {
    let chat_id = loaded.thread.id.clone();
    apply_mode_defaults_to_thread(
        gcx.clone(),
        &mut loaded.thread,
        loaded.auto_approve_editing_tools_present,
        loaded.auto_approve_dangerous_commands_present,
    )
    .await;
    if let Err(e) = persist_loaded_trajectory_repair_raw(gcx.clone(), &loaded.repair_patch()).await
    {
        warn!(
            "Failed to persist repaired trajectory for {}: {}",
            chat_id, e
        );
    }
}

fn loaded_trajectory_source(
    loaded: &LoadedTrajectory,
    task_roots: &[PathBuf],
) -> TrajectorySourceIdentity {
    let loaded_source = TrajectorySourceIdentity::from_session_parts(&loaded.thread);
    let path_source = trajectory_source_identity_from_path(&loaded.source_path, task_roots);
    if matches!(&loaded_source, TrajectorySourceIdentity::Normal)
        && !matches!(&path_source, TrajectorySourceIdentity::Normal)
    {
        path_source
    } else {
        loaded_source
    }
}

fn external_delete_matches_session(
    deleted_source: Option<&TrajectorySourceIdentity>,
    session: &ChatSession,
) -> bool {
    if is_active_buddy_session(session) {
        return false;
    }
    match deleted_source {
        Some(source) => source.matches_session_for_delete(session),
        None => TrajectorySourceIdentity::Normal.matches_session(session),
    }
}

fn can_apply_external_reload(session: &ChatSession) -> bool {
    // A chat a runner or a native command owns keeps its history, model, mode
    // and goal: an external change to its backing file waits as
    // `external_reload_pending` (reported, never silently applied under it).
    session.runtime.state == SessionState::Idle
        && !session.has_runner_lease()
        && session
            .native_commands_in_flight
            .load(std::sync::atomic::Ordering::Acquire)
            == 0
        && session.app_workspace_mutation_lock.try_lock().is_ok()
        && !session.trajectory_dirty
        && session.pending_deliveries.is_empty()
        && session.runner_pending_deliveries.is_empty()
        && !session.runtime.paused
        && session.runtime.pause_reasons.is_empty()
        && session.confirmation_paused_at.is_none()
        && !session.planner_pause_pending_tools
        && !session.has_pending_tool_result_window()
        && !session.planner_paused()
        && session.command_queue.is_empty()
        && !session.goal.as_ref().is_some_and(|goal| {
            matches!(
                goal.status,
                GoalStatus::Paused
                    | GoalStatus::Stopped
                    | GoalStatus::BudgetExhausted
                    | GoalStatus::NoProgress
            )
        })
}

fn external_reload_preserves_goal_custody(
    session: &ChatSession,
    replacement: Option<&LoadedTrajectory>,
) -> bool {
    let Some(custody) = session.project_goal_custody.as_ref() else {
        return true;
    };
    replacement.is_some_and(|loaded| {
        super::draft_settings::ordinary_thread(&loaded.thread)
            && session
                .persistence_binding
                .as_ref()
                .is_some_and(|(path, _)| *path == loaded.source_path)
            && super::goal_retention::local_goal_links_custody(
                &custody.key,
                &loaded.messages,
                loaded.goal.as_ref(),
            )
    })
}

async fn external_reload_transition(
    session_arc: &Arc<AMutex<ChatSession>>,
    expected_pending: Option<&ExternalReloadPending>,
    pending: Option<ExternalReloadPending>,
    loaded_backing: Option<(&TrajectorySourceIdentity, super::persistence::FilePin)>,
) -> Option<(
    super::worktree_lifecycle::AttachmentTransitionGuard,
    ThreadParams,
    u64,
)> {
    let transition = super::worktree_lifecycle::try_transition_lock(session_arc);
    let mut session = session_arc.lock().await;
    if expected_pending
        .is_some_and(|expected| session.external_reload_pending.as_ref() != Some(expected))
    {
        return None;
    }
    if loaded_backing.is_some_and(|(source, pin)| {
        let clear_pending = if transition.is_ok() {
            expected_pending
        } else {
            None
        };
        ignore_own_trajectory_update(&mut session, source, pin, clear_pending)
    }) {
        return None;
    }
    match transition {
        Ok(transition) => Some((
            transition,
            session.thread.clone(),
            session.trajectory_version,
        )),
        Err(error) => {
            if let Some(pending) =
                pending.filter(|pending| pending_reload_source_matches_session(pending, &session))
            {
                session.external_reload_pending = Some(pending);
            }
            tracing::debug!(chat_id = %session.chat_id, %error, "External reload deferred");
            None
        }
    }
}

fn ignore_own_trajectory_update(
    session: &mut ChatSession,
    loaded_source: &TrajectorySourceIdentity,
    pin: super::persistence::FilePin,
    expected_pending: Option<&ExternalReloadPending>,
) -> bool {
    if !loaded_source.matches_session(session)
        || !session
            .persistence_source
            .as_ref()
            .is_some_and(|writer| writer.matches_backing(pin))
    {
        return false;
    }
    if matches!(expected_pending, Some(ExternalReloadPending::Update { source }) if source == loaded_source)
        && session.external_reload_pending.as_ref() == expected_pending
    {
        session.external_reload_pending = None;
    }
    true
}

fn external_reload_preserves_attachment(
    gcx: &GlobalContext,
    session_arc: &Arc<AMutex<ChatSession>>,
    session: &ChatSession,
    thread: &ThreadParams,
) -> bool {
    let established = !session.messages.is_empty()
        || session.thread.worktree.is_some()
        || session.thread.task_meta.is_some()
        || session.thread.buddy_meta.is_some()
        || session.thread.parent_id.is_some()
        || session.thread.root_chat_id.is_some();
    let current = gcx.chat_sessions.try_read().is_ok_and(|sessions| {
        sessions
            .get(&session.chat_id)
            .is_some_and(|current| Arc::ptr_eq(current, session_arc))
    });
    if !current
        || session.closed
        || thread.id != session.thread.id
        || thread.created_by != session.thread.created_by
        || (established
            && (session.thread.worktree != thread.worktree
                || session.thread.task_meta != thread.task_meta
                || session.thread.root_chat_id != thread.root_chat_id
                || session.thread.parent_id != thread.parent_id
                || session.thread.link_type != thread.link_type))
    {
        warn!(chat_id = %session.chat_id, "External reload cannot change an established checkout or ownership; retain WIP and use authorized attachment or lifecycle recovery");
        return false;
    }
    true
}

fn pending_reload_source_matches_session(
    pending: &ExternalReloadPending,
    session: &ChatSession,
) -> bool {
    match pending {
        ExternalReloadPending::Update {
            source,
        }
        | ExternalReloadPending::Delete {
            source,
        } => source.matches_session_for_delete(session),
    }
}

fn is_active_buddy_session(session: &ChatSession) -> bool {
    session.thread.buddy_meta.is_some()
}

fn apply_external_delete_to_session(
    _transition: &super::worktree_lifecycle::AttachmentTransitionGuard,
    session: &mut ChatSession,
    chat_id: &str,
) {
    if let Some(source) = session.persistence_source.take() {
        source.revoke();
    }
    session.persistence_binding = None;
    session.release_turn_only_state();
    session.messages.clear();
    session.refresh_persistence_history();
    session.thread = ThreadParams {
        id: chat_id.to_string(),
        ..Default::default()
    };
    session.temporary_skills.clear();
    session.active_skill_instances.clear();
    session.skill_model_index.clear();
    session.tool_guide_mode = crate::ext::skills_context::SkillsAutoTrigger::Off;
    session.skill_load_diagnostics = Default::default();
    session.mcp_skill_index_servers.clear();
    session.reset_settings_incarnation();
    session.runtime.code_mode = None;
    session.created_at = chrono::Utc::now().to_rfc3339();
    session.wake_up_at = None;
    session.waiting_for_card_ids.clear();
    session.set_goal_ledger(Vec::new());
    session.goal_verification_blocked_until_ms = None;
    session.pending_questions.clear();
    session.pending_browser_message = None;
    session.set_goal_projection(None);
    session.reset_compaction_runtime_state();
    session.external_reload_pending = None;
    session.emit_snapshot();
}

fn apply_loaded_external_update_to_session(
    _transition: &super::worktree_lifecycle::AttachmentTransitionGuard,
    session: &mut ChatSession,
    loaded: LoadedTrajectory,
    transition_identity_repaired: bool,
) -> Option<u64> {
    if let Some(source) = session.persistence_source.take() {
        source.revoke();
    }
    session.release_turn_only_state();
    session.invalidate_instant_enrichment();
    session.reset_settings_incarnation();
    session.persistence_binding = Some((loaded.source_path.clone(), loaded.source_pin));
    session.messages = loaded.messages;
    if let Some(metadata) = loaded.persistence {
        if let Some(draft) = metadata
            .interrupted_draft
            .as_ref()
            .and_then(interrupted_draft_view)
        {
            session.messages.push(draft);
        }
    }
    session.refresh_persistence_history();
    session.restore_pending_deliveries(Vec::new());
    for delivery in loaded.pending_deliveries {
        if !session.knows_delivery_id(&delivery.id) {
            session.record_dropped_delivery(
                delivery.id,
                refact_core::chat_types::DeliveryStatus::Unknown,
            );
        }
    }
    session.merge_dropped_deliveries(loaded.dropped_deliveries);
    session.runtime.recovery = loaded.recovery;
    session.recovery_budget = None;
    session.thread = loaded.thread;
    session.thread.active_skill = session.thread.active_skills.as_ref().and_then(|skills| skills.first()).map(|skill| skill.id.clone());
    session.temporary_skills.clear();
    session.active_skill_instances.clear();
    session.skill_model_index.clear();
    session.tool_guide_mode = crate::ext::skills_context::SkillsAutoTrigger::Off;
    session.skill_load_diagnostics = Default::default();
    session.mcp_skill_index_servers.clear();
    session.runtime.code_mode = None;
    session.reset_compaction_runtime_state();
    session.set_goal_ledger(loaded.goal_ledger);
    session.goal_verification_blocked_until_ms = loaded.goal_verification_blocked_until_ms;
    session.pending_questions = loaded.pending_questions;
    session.native_decision_receipts =
        crate::chat::decision_receipts::restored(loaded.native_decision_receipts);
    session.pending_browser_message = None;
    if let Some(pending) = loaded.pending_browser_decision {
        super::browser_decisions::expire_restored_browser_decision(session, pending);
    }
    session.set_goal_projection(loaded.goal);
    session.created_at = loaded.created_at;
    session.wake_up_at = loaded.wake_up_at;
    session.waiting_for_card_ids = loaded.waiting_for_card_ids;
    session.external_reload_pending = None;
    if transition_identity_repaired {
        session.increment_version();
    }
    session.emit_snapshot();
    transition_identity_repaired.then_some(session.trajectory_version)
}
fn session_is_passive_child_view(session: &ChatSession) -> bool {
    session.thread.buddy_meta.is_some()
        || (session.thread.parent_id.is_some()
            && session.thread.link_type.as_deref().map_or(true, |lt| {
                !matches!(lt, "handoff" | "mode_transition" | "branch")
            }))
}

pub(super) fn session_is_stale_refresh_candidate(
    session: &ChatSession,
    allow_replacing_messages: bool,
) -> bool {
    if session.closed {
        return false;
    }
    if !can_apply_external_reload(session) {
        return false;
    }
    if !session.command_queue.is_empty() || session.draft_message.is_some() {
        return false;
    }
    if session
        .queue_processor_running
        .load(std::sync::atomic::Ordering::SeqCst)
    {
        return false;
    }
    if !allow_replacing_messages
        && !session_is_passive_child_view(session)
        && !session.messages.is_empty()
    {
        return false;
    }
    true
}

pub async fn refresh_session_from_trajectory_if_stale(
    app: AppState,
    chat_id: &str,
    allow_replacing_messages: bool,
) -> bool {
    let session_arc = {
        let sessions_read = app.chat.sessions.read().await;
        sessions_read.get(chat_id).cloned()
    };
    let Some(session_arc) = session_arc else {
        return false;
    };
    let pending_source = {
        let session = session_arc.lock().await;
        TrajectorySourceIdentity::from_session(&session)
    };
    let Some((transition, before, version)) = external_reload_transition(
        &session_arc,
        None,
        Some(ExternalReloadPending::update(pending_source)),
        None,
    )
    .await
    else {
        return false;
    };
    {
        let session = session_arc.lock().await;
        if !session_is_stale_refresh_candidate(&session, allow_replacing_messages) {
            return false;
        }
    }
    let Some(mut loaded) = load_trajectory_for_chat(app.gcx.clone(), chat_id).await else {
        return false;
    };
    if loaded.messages.is_empty() {
        return false;
    }
    apply_mode_defaults_to_thread(
        app.gcx.clone(),
        &mut loaded.thread,
        loaded.auto_approve_editing_tools_present,
        loaded.auto_approve_dangerous_commands_present,
    )
    .await;
    let transition_identity_repaired = loaded.transition_identity_repaired;
    let mut session = session_arc.lock().await;
    if !session_is_stale_refresh_candidate(&session, allow_replacing_messages) {
        return false;
    }
    if super::worktree_lifecycle::check_unchanged_attachment(&session, &before).is_err()
        || session.trajectory_version != version
        || !external_reload_preserves_attachment(&app.gcx, &session_arc, &session, &loaded.thread)
        || !external_reload_preserves_goal_custody(&session, Some(&loaded))
    {
        session.external_reload_pending = Some(ExternalReloadPending::update(
            TrajectorySourceIdentity::from_session(&session),
        ));
        return false;
    }
    let session_has_identity = !session.messages.is_empty()
        || session.thread.task_meta.is_some()
        || session.thread.buddy_meta.is_some();
    if session_has_identity {
        let loaded_source = TrajectorySourceIdentity::from_session_parts(&loaded.thread);
        if !loaded_source.matches_session(&session) {
            return false;
        }
    }
    info!(
        "Refreshing stale session {} from trajectory ({} messages)",
        chat_id,
        loaded.messages.len()
    );
    apply_loaded_external_update_to_session(
        &transition,
        &mut session,
        loaded,
        transition_identity_repaired,
    );
    session.task_goal_messages = None;
    drop(session);
    super::generation::refresh_code_mode_status(&app, &session_arc).await;
    if let Err(error) =
        crate::tasks::goal::hydrate_session_task_goal(app.gcx.clone(), &session_arc).await
    {
        tracing::warn!(%error, "Canonical task goal refresh unavailable");
        return false;
    }
    true
}

async fn apply_loaded_external_update_with_repair(
    gcx: Arc<GlobalContext>,
    session_arc: Arc<AMutex<ChatSession>>,
    chat_id: &str,
    mut loaded: LoadedTrajectory,
    expected_pending: Option<ExternalReloadPending>,
    pending_if_not_reloadable: Option<ExternalReloadPending>,
    log_message: &str,
) -> bool {
    let app = AppState::from_gcx(gcx.clone()).await;
    let loaded_source = TrajectorySourceIdentity::from_session_parts(&loaded.thread);
    if expected_pending.is_none() {
        let mut session = session_arc.lock().await;
        if ignore_own_trajectory_update(&mut session, &loaded_source, loaded.source_pin, None) {
            return false;
        }
    }
    // The index refresh can outlive several own publishes. A hash that is no longer
    // owned is not an external edit unless that same image is still on disk.
    let path = loaded.source_path.clone();
    let current_pin =
        tokio::task::spawn_blocking(move || super::persistence::file_pin(&path)).await;
    if !matches!(current_pin, Ok(Ok(pin)) if pin == loaded.source_pin) {
        return false;
    }
    let Some((transition, before, version)) = external_reload_transition(
        &session_arc,
        expected_pending.as_ref(),
        pending_if_not_reloadable
            .clone()
            .or_else(|| expected_pending.clone()),
        Some((&loaded_source, loaded.source_pin)),
    )
    .await
    else {
        return false;
    };
    let transition_identity_repaired = loaded.transition_identity_repaired;
    apply_mode_defaults_to_thread(
        gcx.clone(),
        &mut loaded.thread,
        loaded.auto_approve_editing_tools_present,
        loaded.auto_approve_dangerous_commands_present,
    )
    .await;
    let repair_patch = loaded.repair_patch();
    let mut skipped_active_buddy = false;
    let mut skipped_source_mismatch = false;
    let repaired_version = {
        let mut session = session_arc.lock().await;
        if let Some(expected) = expected_pending.as_ref() {
            if session.external_reload_pending.as_ref() != Some(expected) {
                return false;
            }
        }
        if !loaded_source.matches_session(&session) {
            skipped_source_mismatch = true;
            None
        } else if is_active_buddy_session(&session) {
            skipped_active_buddy = true;
            None
        } else if ignore_own_trajectory_update(
            &mut session,
            &loaded_source,
            loaded.source_pin,
            expected_pending.as_ref(),
        ) {
            return false;
        } else if !can_apply_external_reload(&session)
            || super::worktree_lifecycle::check_unchanged_attachment(&session, &before).is_err()
            || session.trajectory_version != version
            || !external_reload_preserves_attachment(&gcx, &session_arc, &session, &loaded.thread)
            || !external_reload_preserves_goal_custody(&session, Some(&loaded))
        {
            if let Some(pending) =
                pending_if_not_reloadable.or_else(|| session.external_reload_pending.clone())
            {
                session.external_reload_pending = Some(pending);
            }
            return false;
        } else {
            if let Some(source) = session.persistence_source.take() {
                app.chat.sessions.3.unbind(&source);
            }
            info!("{}", log_message);
            apply_loaded_external_update_to_session(
                &transition,
                &mut session,
                loaded,
                transition_identity_repaired,
            )
        }
    };
    if skipped_active_buddy || skipped_source_mismatch {
        if transition_identity_repaired {
            if let Err(e) = persist_loaded_trajectory_repair_raw(gcx.clone(), &repair_patch).await {
                warn!(
                    "Failed to persist repaired trajectory for {}: {}",
                    chat_id, e
                );
            }
        }
        return false;
    }
    super::generation::refresh_code_mode_status(&app, &session_arc).await;
    if let Err(error) = bind_live_writer(&app, &session_arc).await {
        warn!(%chat_id, %error, "Could not rebind adopted trajectory");
    }
    let _ = repaired_version;
    true
}

enum ExternalDeleteRevalidationOutcome {
    Updated {
        loaded: LoadedTrajectory,
        applied_to_session: bool,
    },
    Deleted {
        applied_to_session: bool,
    },
    NoopStalePending,
    Deferred,
}

async fn apply_loaded_external_delete_with_revalidation(
    gcx: Arc<GlobalContext>,
    session_arc: Arc<AMutex<ChatSession>>,
    chat_id: &str,
    expected_pending: Option<ExternalReloadPending>,
    deleted_source: Option<TrajectorySourceIdentity>,
    mut loaded: LoadedTrajectory,
    transition: &super::worktree_lifecycle::AttachmentTransitionGuard,
    before: &ThreadParams,
    version: u64,
) -> ExternalDeleteRevalidationOutcome {
    let task_roots = get_all_task_roots(gcx.clone()).await;
    let loaded_source = loaded_trajectory_source(&loaded, &task_roots);
    let transition_identity_repaired = loaded.transition_identity_repaired;
    apply_mode_defaults_to_thread(
        gcx.clone(),
        &mut loaded.thread,
        loaded.auto_approve_editing_tools_present,
        loaded.auto_approve_dangerous_commands_present,
    )
    .await;
    let repair_patch = loaded.repair_patch();
    let outcome_loaded = loaded.clone();
    let same_source_loaded = match deleted_source.as_ref() {
        Some(source) if loaded_source != *source => {
            let mut loaded =
                load_generic_trajectory_for_chat_matching_source(gcx.clone(), chat_id, source)
                    .await;
            if let Some(loaded) = loaded.as_mut() {
                apply_mode_defaults_to_thread(
                    gcx.clone(),
                    &mut loaded.thread,
                    loaded.auto_approve_editing_tools_present,
                    loaded.auto_approve_dangerous_commands_present,
                )
                .await;
            }
            loaded
        }
        _ => None,
    };
    let same_source_repair_patch = same_source_loaded
        .as_ref()
        .map(LoadedTrajectory::repair_patch);
    let same_source_transition_identity_repaired = same_source_loaded
        .as_ref()
        .is_some_and(|loaded| loaded.transition_identity_repaired);
    let (repaired_version, applied_to_session) = {
        let mut session = session_arc.lock().await;
        if let Some(expected) = expected_pending {
            if session.external_reload_pending != Some(expected) {
                return ExternalDeleteRevalidationOutcome::NoopStalePending;
            }
        }
        let deleted_matches_session =
            external_delete_matches_session(deleted_source.as_ref(), &session);
        let fallback_matches_session = loaded_source.matches_session(&session);
        if !(deleted_matches_session || fallback_matches_session) {
            drop(session);
            if transition_identity_repaired {
                if let Err(e) =
                    persist_loaded_trajectory_repair_raw(gcx.clone(), &repair_patch).await
                {
                    warn!(
                        "Failed to persist repaired trajectory for {}: {}",
                        chat_id, e
                    );
                }
            }
            return ExternalDeleteRevalidationOutcome::Updated {
                loaded: outcome_loaded,
                applied_to_session: false,
            };
        }
        let replacement = if deleted_matches_session && !fallback_matches_session {
            same_source_loaded.as_ref()
        } else {
            Some(&loaded)
        };
        let replacement_thread = replacement
            .map(|loaded| loaded.thread.clone())
            .unwrap_or_else(|| ThreadParams {
                id: chat_id.into(),
                ..Default::default()
            });
        if super::worktree_lifecycle::check_unchanged_attachment(&session, before).is_err()
            || session.trajectory_version != version
            || !external_reload_preserves_attachment(
                &gcx,
                &session_arc,
                &session,
                &replacement_thread,
            )
            || !external_reload_preserves_goal_custody(&session, replacement)
        {
            session.external_reload_pending = Some(ExternalReloadPending::delete(
                TrajectorySourceIdentity::from_session(&session),
            ));
            return ExternalDeleteRevalidationOutcome::Updated {
                loaded: outcome_loaded,
                applied_to_session: false,
            };
        }
        if deleted_matches_session && !fallback_matches_session {
            if let Some(same_source_loaded) = same_source_loaded {
                if !can_apply_external_reload(&session) {
                    let pending_source = TrajectorySourceIdentity::from_session(&session);
                    session.external_reload_pending =
                        Some(ExternalReloadPending::delete(pending_source));
                    return ExternalDeleteRevalidationOutcome::Updated {
                        loaded: outcome_loaded,
                        applied_to_session: false,
                    };
                }
                info!(
                    "Reloading same-source trajectory for {} after delete revalidation",
                    chat_id
                );
                let repaired_version = apply_loaded_external_update_to_session(
                    transition,
                    &mut session,
                    same_source_loaded,
                    same_source_transition_identity_repaired,
                );
                (repaired_version, true)
            } else {
                if !can_apply_external_reload(&session) {
                    let pending_source = TrajectorySourceIdentity::from_session(&session);
                    session.external_reload_pending =
                        Some(ExternalReloadPending::delete(pending_source));
                    return ExternalDeleteRevalidationOutcome::Updated {
                        loaded: outcome_loaded,
                        applied_to_session: false,
                    };
                }
                info!(
                    "Clearing trajectory for {} after same-source delete with fallback mismatch",
                    chat_id
                );
                apply_external_delete_to_session(transition, &mut session, chat_id);
                (None, true)
            }
        } else if !can_apply_external_reload(&session) {
            let pending_source = TrajectorySourceIdentity::from_session(&session);
            session.external_reload_pending = Some(ExternalReloadPending::delete(pending_source));
            return ExternalDeleteRevalidationOutcome::Updated {
                loaded: outcome_loaded,
                applied_to_session: false,
            };
        } else {
            info!(
                "Reloading trajectory for {} after delete revalidation",
                chat_id
            );
            let repaired_version = apply_loaded_external_update_to_session(
                transition,
                &mut session,
                loaded,
                transition_identity_repaired,
            );
            (repaired_version, true)
        }
    };
    if applied_to_session {
        let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
        super::generation::refresh_code_mode_status(&app, &session_arc).await;
    }
    if let Some(repaired_version) = repaired_version {
        let applied_repair_patch = same_source_repair_patch.as_ref().unwrap_or(&repair_patch);
        if let Err(e) =
            persist_loaded_trajectory_repair_raw(gcx.clone(), applied_repair_patch).await
        {
            warn!(
                "Failed to persist repaired trajectory for {}: {}",
                chat_id, e
            );
        } else {
            let mut session = session_arc.lock().await;
            session.complete_trajectory_commit(repaired_version);
        }
    }
    if same_source_transition_identity_repaired {
        if let Some(repair_patch) = same_source_repair_patch.as_ref() {
            if let Err(e) = persist_loaded_trajectory_repair_raw(gcx.clone(), repair_patch).await {
                warn!(
                    "Failed to persist repaired trajectory for {}: {}",
                    chat_id, e
                );
            }
        }
    }
    if transition_identity_repaired {
        if let Err(e) = persist_loaded_trajectory_repair_raw(gcx.clone(), &repair_patch).await {
            warn!(
                "Failed to persist repaired trajectory for {}: {}",
                chat_id, e
            );
        }
    }
    return ExternalDeleteRevalidationOutcome::Updated {
        loaded: outcome_loaded,
        applied_to_session,
    };
}

async fn apply_external_delete_with_revalidation(
    gcx: Arc<GlobalContext>,
    session_arc: Arc<AMutex<ChatSession>>,
    chat_id: &str,
    expected_pending: Option<ExternalReloadPending>,
    deleted_source: Option<TrajectorySourceIdentity>,
) -> ExternalDeleteRevalidationOutcome {
    if let Some(expected) = expected_pending.as_ref() {
        if session_arc.lock().await.external_reload_pending.as_ref() != Some(expected) {
            return ExternalDeleteRevalidationOutcome::NoopStalePending;
        }
    }
    let pending_source = deleted_source
        .clone()
        .unwrap_or(TrajectorySourceIdentity::Normal);
    let Some((transition, before, version)) = external_reload_transition(
        &session_arc,
        expected_pending.as_ref(),
        Some(ExternalReloadPending::delete(pending_source)),
        None,
    )
    .await
    else {
        return ExternalDeleteRevalidationOutcome::Deferred;
    };
    let loaded = load_generic_trajectory_for_chat(gcx.clone(), chat_id).await;
    if let Some(loaded) = loaded {
        return apply_loaded_external_delete_with_revalidation(
            gcx,
            session_arc,
            chat_id,
            expected_pending,
            deleted_source,
            loaded,
            &transition,
            &before,
            version,
        )
        .await;
    }

    let mut session = session_arc.lock().await;
    if let Some(expected) = expected_pending {
        if session.external_reload_pending != Some(expected) {
            return ExternalDeleteRevalidationOutcome::NoopStalePending;
        }
    }
    if !external_delete_matches_session(deleted_source.as_ref(), &session) {
        return ExternalDeleteRevalidationOutcome::Deleted {
            applied_to_session: false,
        };
    }
    if !can_apply_external_reload(&session)
        || super::worktree_lifecycle::check_unchanged_attachment(&session, &before).is_err()
        || session.trajectory_version != version
        || !external_reload_preserves_goal_custody(&session, None)
        || !external_reload_preserves_attachment(
            &gcx,
            &session_arc,
            &session,
            &ThreadParams {
                id: chat_id.into(),
                ..Default::default()
            },
        )
    {
        let pending_source = TrajectorySourceIdentity::from_session(&session);
        session.external_reload_pending = Some(ExternalReloadPending::delete(pending_source));
        return ExternalDeleteRevalidationOutcome::Deleted {
            applied_to_session: false,
        };
    }
    info!("Trajectory file removed externally for {}", chat_id);
    apply_external_delete_to_session(&transition, &mut session, chat_id);
    ExternalDeleteRevalidationOutcome::Deleted {
        applied_to_session: true,
    }
}

pub async fn check_external_reload_pending(
    gcx: Arc<GlobalContext>,
    session_arc: Arc<AMutex<ChatSession>>,
) {
    drain_external_reload_pending(gcx, session_arc).await;
}

pub(super) struct PreparedOwnReload {
    expected: ExternalReloadPending,
    source: TrajectorySourceIdentity,
    pin: super::persistence::FilePin,
}

impl PreparedOwnReload {
    pub(super) fn reconcile(self, session: &mut ChatSession) {
        if !session.closed && can_apply_external_reload(session) {
            ignore_own_trajectory_update(session, &self.source, self.pin, Some(&self.expected));
        }
    }
}

#[cfg(test)]
tokio::task_local! {
    pub(super) static OWN_RELOAD_LOAD_GATE: (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
}

pub(super) async fn prepare_own_pending_update(
    gcx: Arc<GlobalContext>,
    session_arc: &Arc<AMutex<ChatSession>>,
) -> Option<PreparedOwnReload> {
    let (chat_id, source) = {
        let session = session_arc.lock().await;
        if session.closed || session.persistence_source.is_none() || is_active_buddy_session(&session)
            || !can_apply_external_reload(&session)
        {
            return None;
        }
        let Some(ExternalReloadPending::Update { source }) = &session.external_reload_pending else {
            return None;
        };
        if !source.matches_session(&session) {
            return None;
        }
        (session.chat_id.clone(), source.clone())
    };
    #[cfg(test)]
    if let Ok((entered, resume)) = OWN_RELOAD_LOAD_GATE.try_with(Clone::clone) {
        entered.notify_one();
        resume.notified().await;
    }
    let loaded = load_generic_trajectory_for_chat_matching_source(gcx, &chat_id, &source).await?;
    Some(PreparedOwnReload {
        expected: ExternalReloadPending::update(source),
        source: TrajectorySourceIdentity::from_session_parts(&loaded.thread),
        pin: loaded.source_pin,
    })
}

async fn drain_external_reload_pending(
    gcx: Arc<GlobalContext>,
    session_arc: Arc<AMutex<ChatSession>>,
) {
    let (chat_id, pending) = {
        let mut session = session_arc.lock().await;
        if is_active_buddy_session(&session) {
            return;
        }
        let pending = if can_apply_external_reload(&session) {
            session.external_reload_pending.clone()
        } else {
            None
        };
        if let Some(pending) = pending.as_ref() {
            if !pending_reload_source_matches_session(pending, &session) {
                warn!(
                    "Clearing pending external reload for {} because pending source no longer matches active session",
                    session.chat_id
                );
                session.external_reload_pending = None;
                return;
            }
        }
        (session.chat_id.clone(), pending)
    };
    match pending {
        Some(ExternalReloadPending::Delete {
            source,
        }) => {
            let expected_pending = ExternalReloadPending::delete(source.clone());
            apply_external_delete_with_revalidation(
                gcx.clone(),
                session_arc.clone(),
                &chat_id,
                Some(expected_pending),
                Some(source),
            )
            .await;
        }
        Some(ExternalReloadPending::Update {
            source,
        }) => {
            let expected_pending = ExternalReloadPending::update(source.clone());
            if let Some(loaded) =
                load_generic_trajectory_for_chat_matching_source(gcx.clone(), &chat_id, &source)
                    .await
            {
                apply_loaded_external_update_with_repair(
                    gcx.clone(),
                    session_arc.clone(),
                    &chat_id,
                    loaded,
                    Some(expected_pending),
                    None,
                    &format!("Applying pending external reload for {}", chat_id),
                )
                .await;
            } else {
                let mut session = session_arc.lock().await;
                if can_apply_external_reload(&session)
                    && session.external_reload_pending == Some(expected_pending)
                {
                    warn!(
                        "Clearing pending external reload for {} because matching trajectory source is missing",
                        chat_id
                    );
                    session.external_reload_pending = None;
                }
            }
        }
        None => {}
    }
}

async fn index_live_commit(
    gcx: Arc<GlobalContext>,
    path: &Path,
    source: &super::persistence::Source,
    commit: super::persistence::CommittedProjection,
) -> Result<(), String> {
    if !cfg!(unix) {
        return refresh_trajectory_index_entry_for_path(gcx, path, None).await;
    }
    let verify_path = path.to_path_buf();
    let pin = commit.pin;
    let stamp = tokio::task::spawn_blocking(move || {
        super::persistence::verified_commit_stamp(&verify_path, pin)
    })
    .await
    .map_err(|error| format!("Trajectory commit verification task failed: {error}"))?
    .map_err(|error| format!("Trajectory commit verification failed: {error}"))?;
    let Some(stamp) = stamp else { return Ok(()) };
    let app = AppState::from_gcx(gcx.clone()).await;
    let dir = index_dir_for_trajectory_file(gcx, path)
        .await
        .ok_or_else(|| format!("Trajectory path has no parent: {}", path.display()))?;
    let path_owned = path.to_path_buf();
    let dir_owned = dir.clone();
    let entry = tokio::task::spawn_blocking(move || {
        trajectory_index::entry_from_saved_trajectory(
            &dir_owned,
            &path_owned,
            commit.projection.metadata,
            None,
            commit.pin,
            commit.projection.message_count,
            &commit.projection.metrics,
        )
    })
    .await
    .map_err(|error| format!("Trajectory index projection task failed: {error}"))??;
    // Verify on the blocking pool (a racy stamp reads the file), then re-check only the verified
    // metadata under the index directory lock.
    let Some(verified) = verify_stamp(stamp, path).await else {
        return Ok(());
    };
    if trajectory_index::upsert_current_trajectory_index_entry(
        &app.chat.trajectory_index_coordinator,
        &dir,
        entry,
        || source.owns_commit(pin) && verified.still_current(path),
    )
    .await?
    {
        source.mark_indexed(pin, stamp);
    }
    Ok(())
}

/// Checks on the blocking pool that `path` still holds `stamp`'s bytes; `None` when it does not
/// (or the check could not run), which callers treat as a changed file.
async fn verify_stamp(
    stamp: super::persistence::CommitStamp,
    path: &Path,
) -> Option<super::persistence::VerifiedFile> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || stamp.verify(&path))
        .await
        .ok()
        .flatten()
}

async fn refresh_trajectory_index_entry_for_path(
    gcx: Arc<GlobalContext>,
    path: &Path,
    source_hint: Option<TrajectorySourceIdentity>,
) -> Result<(), String> {
    let app = AppState::from_gcx(gcx.clone()).await;
    let dir = index_dir_for_trajectory_file(gcx, path)
        .await
        .ok_or_else(|| format!("Trajectory path has no parent: {}", path.display()))?;
    let dir = dir.as_path();
    let content = fs::read_to_string(path)
        .await
        .map_err(|e| format!("Failed to read trajectory for index refresh: {}", e))?;
    let parse_path = path.to_path_buf();
    // Hash and parse on the blocking pool, not on this async worker.
    let (value, source_hash) = tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        note_hash_thread_for_test("index refresh", &parse_path);
        let source_hash = trajectory_index::source_sha256(content.as_bytes());
        serde_json::from_str::<serde_json::Value>(&content)
            .map(|value| (value, source_hash))
            .map_err(|e| {
                format!(
                    "Failed to parse trajectory '{}' for index refresh: {}",
                    parse_path.display(),
                    e
                )
            })
    })
    .await
    .map_err(|e| format!("Trajectory index refresh parse task failed: {}", e))??;
    trajectory_index::upsert_trajectory_index_entry_from_committed_value(
        &app.chat.trajectory_index_coordinator,
        dir,
        path,
        value,
        source_hint,
        Some(source_hash),
    )
    .await
}

/// Drops index entries for one chat id whose backing file no longer matches. The work is scoped
/// to that id, so it costs one id-map lookup plus a listing of each directory that actually
/// indexes it — normally zero or one.
///
/// It used to resolve the chat first and sweep every trajectory directory when that missed, which
/// is the common case here: this runs precisely when a file just disappeared. A directory the id
/// map does not mention cannot be holding an entry the coordinator would return, and listing it
/// would reconcile the entry away regardless, so sweeping bought nothing per watcher event.
async fn remove_stale_trajectory_index_entries(gcx: Arc<GlobalContext>, chat_id: &str) {
    let app = AppState::from_gcx(gcx.clone()).await;
    let dirs = app
        .chat
        .trajectory_index_coordinator
        .entry_dirs_for_id(chat_id);
    for dir in dirs {
        let entries = match trajectory_index::list_trajectory_entries_with_rollout_shared_for(
            &app.chat.trajectory_index_coordinator,
            &dir,
            None,
            trajectory_index::TrajectoryIndexListingCaller::StaleEntryCleanup,
        )
        .await
        {
            Ok(entries) => entries,
            Err(e) => {
                warn!("Failed to read trajectory index {:?}: {}", dir, e);
                continue;
            }
        };
        let mut should_remove = false;
        for entry in entries.iter() {
            if entry.id == chat_id
                && !trajectory_index::trajectory_index_entry_is_fresh(&dir, entry).await
            {
                should_remove = true;
                break;
            }
        }
        if should_remove {
            if let Err(e) = trajectory_index::remove_trajectory_index_entry_with_rollout(
                &app.chat.trajectory_index_coordinator,
                &dir,
                chat_id,
            )
            .await
            {
                warn!(
                    "Failed to remove stale trajectory {} from index {:?}: {}",
                    chat_id, dir, e
                );
            }
        }
    }
}

#[cfg(test)]
async fn process_trajectory_change(gcx: Arc<GlobalContext>, chat_id: &str, is_remove: bool) {
    process_trajectory_change_for_source(gcx, chat_id, is_remove, None).await;
}

/// What the trajectory watcher does for an external update of `chat_id`'s file.
#[cfg(any(test, feature = "test-support"))]
pub async fn process_external_trajectory_update_for_test(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
) {
    process_trajectory_change_for_source(gcx, chat_id, false, None).await;
}

async fn process_trajectory_change_for_source(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
    is_remove: bool,
    changed_source: Option<TrajectorySourceIdentity>,
) {
    let app = AppState::from_gcx(gcx.clone()).await;
    let sessions = app.chat.sessions.clone();

    if is_remove {
        remove_stale_trajectory_index_entries(gcx.clone(), chat_id).await;
        let session_arc = {
            let sessions_read = sessions.read().await;
            sessions_read.get(chat_id).cloned()
        };
        let outcome = if let Some(session_arc) = session_arc {
            apply_external_delete_with_revalidation(
                gcx.clone(),
                session_arc,
                chat_id,
                None,
                changed_source.clone(),
            )
            .await
        } else if let Some(loaded) = load_generic_trajectory_for_chat(gcx.clone(), chat_id).await {
            if loaded.transition_identity_repaired {
                persist_loaded_trajectory_repair(gcx.clone(), loaded.clone()).await;
            }
            ExternalDeleteRevalidationOutcome::Updated {
                loaded,
                applied_to_session: false,
            }
        } else {
            ExternalDeleteRevalidationOutcome::Deleted {
                applied_to_session: false,
            }
        };
        let event = match outcome {
            ExternalDeleteRevalidationOutcome::Updated {
                loaded,
                applied_to_session,
            } => {
                debug!(
                    "External delete revalidation for {} updated list; applied_to_session={}",
                    chat_id, applied_to_session
                );
                let task_roots = get_all_task_roots(gcx.clone()).await;
                let meta = loaded_trajectory_to_meta(&loaded, &task_roots);
                let (session_state, session_error, _) =
                    get_session_runtime_for_trajectory_source(&sessions, chat_id, &meta.source)
                        .await;
                let is_title_generated = loaded.thread.is_title_generated;
                updated_trajectory_event_from_meta(
                    meta,
                    Some(is_title_generated),
                    session_state,
                    session_error,
                )
            }
            ExternalDeleteRevalidationOutcome::Deleted {
                applied_to_session,
            } => {
                debug!(
                    "External delete revalidation for {} deleted list item; applied_to_session={}",
                    chat_id, applied_to_session
                );
                deleted_trajectory_event(chat_id.to_string())
            }
            ExternalDeleteRevalidationOutcome::NoopStalePending
            | ExternalDeleteRevalidationOutcome::Deferred => return,
        };
        let _ = app.chat.trajectory_events_tx.send(event);
        return;
    }

    let candidate = match changed_source.as_ref() {
        Some(source) => {
            find_trajectory_candidate_matching_source(gcx.clone(), chat_id, source).await
        }
        None => find_trajectory_file(gcx.clone(), chat_id).await,
    };
    let mut loaded = None;
    if let Some(candidate) = candidate {
        let stamp = candidate.stamp;
        if let Some((path, document, pin)) = pin_trajectory_candidate(candidate).await {
            let (document, projection) = if let (Some(stamp), Some(pin)) = (stamp, pin) {
                let app_dir = index_dir_for_trajectory_file(gcx.clone(), &path).await;
                let path_for_projection = path.clone();
                let source_hint = changed_source.clone();
                let result = tokio::task::spawn_blocking(move || {
                    let projection = app_dir.map(|dir| {
                        let messages = document["messages"]
                            .as_array()
                            .expect("validated trajectory");
                        let metrics = scan_saved_trajectory_metrics(messages);
                        let count = messages.len();
                        let metadata = Value::Object(
                            document
                                .as_object()
                                .expect("validated trajectory")
                                .iter()
                                .filter(|(key, _)| key.as_str() != "messages")
                                .map(|(key, value)| (key.clone(), value.clone()))
                                .collect(),
                        );
                        let entry = trajectory_index::entry_from_saved_trajectory(
                            &dir,
                            &path_for_projection,
                            metadata,
                            source_hint,
                            pin,
                            count,
                            &metrics,
                        );
                        (dir, entry, stamp)
                    });
                    (document, projection)
                })
                .await;
                match result {
                    Ok(result) => result,
                    Err(error) => {
                        warn!(%error, "Trajectory watcher projection task failed");
                        return;
                    }
                }
            } else {
                (document, None)
            };
            loaded =
                load_pinned_trajectory(gcx.clone(), chat_id, path.clone(), document, pin, false)
                    .await;
            if loaded.is_some() {
                let result = match projection {
                    Some((dir, Ok(entry), stamp)) => match verify_stamp(stamp, &path).await {
                        // Changed since it was read: its own watcher event publishes it.
                        None => Ok(()),
                        Some(verified) => trajectory_index::upsert_current_trajectory_index_entry(
                            &app.chat.trajectory_index_coordinator,
                            &dir,
                            entry,
                            || verified.still_current(&path),
                        )
                        .await
                        .map(|_| ()),
                    },
                    Some((_, Err(error), _)) => Err(error),
                    None if !cfg!(unix) => {
                        refresh_trajectory_index_entry_for_path(
                            gcx.clone(),
                            &path,
                            changed_source.clone(),
                        )
                        .await
                    }
                    None => Ok(()),
                };
                if let Err(error) = result {
                    warn!(%error, "Failed to refresh trajectory index for {chat_id}");
                }
            }
        }
    }
    if loaded.is_none() && stale_entry_cleanup_allowed(chat_id) {
        remove_stale_trajectory_index_entries(gcx.clone(), chat_id).await;
    }

    let session_arc = {
        let sessions_read = sessions.read().await;
        sessions_read.get(chat_id).cloned()
    };

    if let Some(session_arc) = session_arc {
        let use_live_metadata = {
            let session = session_arc.lock().await;
            loaded.as_ref().is_some_and(|trajectory| {
                TrajectorySourceIdentity::from_session_parts(&trajectory.thread)
                    .matches_session(&session)
                    && session.persistence_source.as_ref().is_some_and(|writer| {
                        writer.matches_backing(trajectory.source_pin)
                            || !can_apply_external_reload(&session)
                    })
            })
        };
        if let Some(t) = loaded.as_ref().filter(|_| !use_live_metadata) {
            let task_roots = get_all_task_roots(gcx.clone()).await;
            let meta = loaded_trajectory_to_meta(t, &task_roots);
            let (session_state, session_error, _) =
                get_session_runtime_for_trajectory_source(&sessions, chat_id, &meta.source).await;
            let is_title_generated = t.thread.is_title_generated;
            let event = updated_trajectory_event_from_meta(
                meta,
                Some(is_title_generated),
                session_state,
                session_error,
            );
            let _ = app.chat.trajectory_events_tx.send(event);
        }

        let source_collision = {
            let session = session_arc.lock().await;
            loaded.as_ref().is_some_and(|loaded| {
                !TrajectorySourceIdentity::from_session_parts(&loaded.thread)
                    .matches_session(&session)
            })
        };
        if source_collision {
            if let Some(loaded) = loaded.take() {
                if loaded.transition_identity_repaired {
                    persist_loaded_trajectory_repair(gcx.clone(), loaded).await;
                }
            }
            return;
        }

        if let Some(loaded) = loaded.take() {
            let pending = ExternalReloadPending::update(
                TrajectorySourceIdentity::from_session_parts(&loaded.thread),
            );
            apply_loaded_external_update_with_repair(
                gcx.clone(),
                session_arc.clone(),
                chat_id,
                loaded,
                None,
                Some(pending),
                &format!("Reloading trajectory for {} from external change", chat_id),
            )
            .await;
        }
        return;
    }

    let Some(loaded) = loaded.take() else {
        return;
    };

    let task_roots = get_all_task_roots(gcx.clone()).await;
    let meta = loaded_trajectory_to_meta(&loaded, &task_roots);
    let (session_state, session_error, _) =
        get_session_runtime_for_trajectory_source(&sessions, chat_id, &meta.source).await;
    let is_title_generated = loaded.thread.is_title_generated;
    let event = updated_trajectory_event_from_meta(
        meta,
        Some(is_title_generated),
        session_state,
        session_error,
    );
    let _ = app.chat.trajectory_events_tx.send(event);

    if loaded.transition_identity_repaired {
        persist_loaded_trajectory_repair(gcx, loaded).await;
    }
}

fn task_trajectory_context_from_path(
    path: &Path,
    task_roots: &[PathBuf],
) -> Option<(String, String, Option<String>)> {
    let path = crate::files_correction::canonicalize_normalized_path(path.to_path_buf());
    for root in task_roots {
        let root = crate::files_correction::canonicalize_normalized_path(root.clone());
        if !is_real_dir_sync(&root) {
            continue;
        }
        let Ok(relative) = path.strip_prefix(&root) else {
            continue;
        };
        let parts: Vec<String> = relative
            .components()
            .filter_map(|component| component.as_os_str().to_str().map(|s| s.to_string()))
            .collect();
        if parts.len() < 4 || parts.get(1).map(|s| s.as_str()) != Some("trajectories") {
            continue;
        }
        let role = parts[2].as_str();
        if role != "planner" && role != "linked" && role != "agents" && role != "subchats" {
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let agent_id = if role == "agents" && parts.len() >= 5 {
            Some(parts[3].clone())
        } else {
            None
        };
        return Some((parts[0].clone(), role.to_string(), agent_id));
    }
    None
}

fn is_under_task_root(path: &Path, task_roots: &[PathBuf]) -> bool {
    let path = crate::files_correction::canonicalize_normalized_path(path.to_path_buf());
    task_roots.iter().any(|root| {
        let root = crate::files_correction::canonicalize_normalized_path(root.clone());
        is_real_dir_sync(&root) && path.starts_with(&root)
    })
}

fn should_dispatch_trajectory_path(path: &Path, task_roots: &[PathBuf]) -> bool {
    if crate::python_tool::workspace::is_python_workspace_path(path) {
        return false;
    }
    if path.extension().and_then(|e| e.to_str()) != Some("json") {
        return false;
    }
    if path.file_name().is_some_and(|name| name == "index.json") {
        return false;
    }
    if !is_under_task_root(path, task_roots) {
        return true;
    }
    task_trajectory_context_from_path(path, task_roots).is_some()
}

fn is_trajectory_temporary_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            (name.starts_with(".trajectory-") && name.ends_with(".tmp"))
                || name
                    .rsplit_once(".tmp.")
                    .is_some_and(|(prefix, random)| prefix.ends_with(".json") && !random.is_empty())
        })
}

fn trajectory_source_identity_from_path(
    path: &Path,
    task_roots: &[PathBuf],
) -> TrajectorySourceIdentity {
    task_trajectory_context_from_path(path, task_roots)
        .map(|(task_id, role, agent_id)| {
            TrajectorySourceIdentity::task(task_id, role, agent_id, None, None)
        })
        .unwrap_or(TrajectorySourceIdentity::Normal)
}

async fn collect_task_trajectory_sources_under_path(
    path: &Path,
    task_roots: &[PathBuf],
) -> Vec<(String, TrajectorySourceIdentity, PathBuf)> {
    if !is_under_task_root(path, task_roots) {
        return Vec::new();
    }
    let mut sources = Vec::new();
    let mut pending = vec![path.to_path_buf()];
    while let Some(path) = pending.pop() {
        if should_dispatch_trajectory_path(&path, task_roots) {
            if let Some(chat_id) = path.file_stem().and_then(|s| s.to_str()) {
                sources.push((
                    chat_id.to_string(),
                    trajectory_source_identity_from_path(&path, task_roots),
                    path,
                ));
            }
            continue;
        }

        if !is_real_dir(&path).await {
            continue;
        }

        let mut entries = match fs::read_dir(&path).await {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            pending.push(entry.path());
        }
    }
    sources
}

async fn collect_trajectory_sources_under_path(
    path: &Path,
    task_roots: &[PathBuf],
) -> Vec<(String, TrajectorySourceIdentity, PathBuf)> {
    if is_under_task_root(path, task_roots) {
        return collect_task_trajectory_sources_under_path(path, task_roots).await;
    }

    let mut sources = Vec::new();
    let mut pending = vec![path.to_path_buf()];
    while let Some(path) = pending.pop() {
        if should_dispatch_trajectory_path(&path, task_roots) {
            if let Some(chat_id) = path.file_stem().and_then(|stem| stem.to_str()) {
                sources.push((chat_id.to_string(), TrajectorySourceIdentity::Normal, path));
            }
            continue;
        }
        if !is_real_dir(&path).await {
            continue;
        }
        let mut entries = match fs::read_dir(&path).await {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            pending.push(entry.path());
        }
    }
    sources
}

fn schedule_trajectory_watcher_overflow_recovery(
    pending_scans: &mut std::collections::HashMap<PathBuf, tokio::time::Instant>,
    dropped_events: &AtomicUsize,
    watched_roots: &[PathBuf],
) {
    let dropped = dropped_events.swap(0, Ordering::Relaxed);
    if dropped == 0 {
        return;
    }
    warn!(
        "Trajectory watcher dropped {} events; scheduling a recovery scan",
        dropped
    );
    let now = tokio::time::Instant::now();
    for root in watched_roots {
        pending_scans.insert(root.clone(), now);
    }
}

type TrajectoryPendingKey = (String, TrajectorySourceIdentity);

struct TrajectoryPendingChange {
    last_event_at: tokio::time::Instant,
    is_remove: bool,
    path: PathBuf,
}

type TrajectoryPendingMap =
    std::collections::HashMap<TrajectoryPendingKey, TrajectoryPendingChange>;

fn insert_pending_trajectory_change(
    pending: &mut TrajectoryPendingMap,
    chat_id: String,
    is_remove: bool,
    source: TrajectorySourceIdentity,
    path: PathBuf,
    now: tokio::time::Instant,
) {
    pending.insert(
        (chat_id, source),
        TrajectoryPendingChange {
            last_event_at: now,
            is_remove,
            path,
        },
    );
}

enum TrajectoryWatcherMessage {
    Trajectory {
        chat_id: String,
        is_remove: bool,
        source: TrajectorySourceIdentity,
        path: PathBuf,
    },
    ScanPath(PathBuf),
}

enum TrajectoryWatcherWake {
    Notification(TrajectoryWatcherMessage),
    Overflow,
    Debounced,
    Closed,
}

fn trajectory_watcher_deadline(
    pending: &TrajectoryPendingMap,
    scans: &std::collections::HashMap<PathBuf, tokio::time::Instant>,
    debounce: Duration,
) -> Option<tokio::time::Instant> {
    pending
        .values()
        .map(|change| change.last_event_at)
        .chain(scans.values().copied())
        .min()
        .map(|at| at + debounce)
}

async fn wait_for_trajectory_watcher(
    rx: &mut tokio::sync::mpsc::Receiver<TrajectoryWatcherMessage>,
    overflow: &Notify,
    shutdown: &tokio_util::sync::CancellationToken,
    deadline: Option<tokio::time::Instant>,
) -> TrajectoryWatcherWake {
    let flush = async {
        match deadline {
            Some(at) => tokio::time::sleep_until(at).await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        biased;
        _ = shutdown.cancelled() => TrajectoryWatcherWake::Closed,
        _ = overflow.notified() => TrajectoryWatcherWake::Overflow,
        msg = rx.recv() => msg.map_or(TrajectoryWatcherWake::Closed, TrajectoryWatcherWake::Notification),
        _ = flush => TrajectoryWatcherWake::Debounced,
    }
}

fn take_ready_trajectory_watcher_changes(
    pending: &mut TrajectoryPendingMap,
    ready_at: tokio::time::Instant,
    debounce: Duration,
) -> Vec<(TrajectoryPendingKey, TrajectoryPendingChange)> {
    pending
        .extract_if(|_, change| ready_at >= change.last_event_at + debounce)
        .collect()
}

fn trajectory_watcher_message_for_path(
    path: PathBuf,
    is_remove: bool,
    task_roots: &[PathBuf],
) -> Option<TrajectoryWatcherMessage> {
    if is_trajectory_temporary_file(&path) {
        return None;
    }
    if should_dispatch_trajectory_path(&path, task_roots) {
        let chat_id = path.file_stem()?.to_str()?.to_string();
        return Some(TrajectoryWatcherMessage::Trajectory {
            chat_id,
            is_remove,
            source: trajectory_source_identity_from_path(&path, task_roots),
            path,
        });
    }
    (!is_remove && is_under_task_root(&path, task_roots))
        .then_some(TrajectoryWatcherMessage::ScanPath(path))
}

async fn process_trajectory_watcher_change(
    gcx: Arc<GlobalContext>,
    chat_id: String,
    is_remove: bool,
    source: TrajectorySourceIdentity,
    path: PathBuf,
) {
    if trajectory_watcher_self_write_rollout_enabled() {
        let app = AppState::from_gcx(gcx.clone()).await;
        let session = app.chat.sessions.read().await.get(&chat_id).cloned();
        let stamp = if let Some(session) = session {
            let live = session.lock().await;
            live.persistence_source
                .as_ref()
                .and_then(|writer| writer.indexed_stamp(&path))
        } else {
            None
        };
        if let Some(stamp) = stamp {
            // A racy stamp reads the file to compare its bytes.
            let stamped = path.clone();
            if tokio::task::spawn_blocking(move || stamp.unchanged(&stamped))
                .await
                .unwrap_or(false)
            {
                return;
            }
        }
        if consume_trajectory_self_write(&path, &source).await
            || (!matches!(source, TrajectorySourceIdentity::Normal)
                && consume_trajectory_self_write(&path, &TrajectorySourceIdentity::Normal).await)
        {
            return;
        }
    }
    // Some watchers report removal of the old file during an atomic replacement.
    let is_remove = is_remove && !is_real_file(&path).await;
    process_trajectory_change_for_source(gcx, &chat_id, is_remove, Some(source)).await;
}

static TRAJECTORY_WATCHER_TASK: OnceLock<StdMutex<Option<tokio::task::JoinHandle<()>>>> =
    OnceLock::new();

pub fn start_trajectory_watcher(gcx: Arc<GlobalContext>) {
    let watcher_task = TRAJECTORY_WATCHER_TASK.get_or_init(|| StdMutex::new(None));
    {
        let guard = watcher_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.as_ref().is_some_and(|handle| !handle.is_finished()) {
            return;
        }
    }
    let handle = spawn_trajectory_watcher(
        gcx,
        None,
        #[cfg(test)]
        None,
    );
    let mut guard = watcher_task
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = Some(handle);
}

#[cfg(test)]
pub(super) struct TrajectoryWatcherRegistrationGate {
    entered: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

pub(super) fn spawn_trajectory_watcher(
    gcx: Arc<GlobalContext>,
    mut ready: Option<tokio::sync::oneshot::Sender<Result<Vec<PathBuf>, String>>>,
    #[cfg(test)] registration_gate: Option<TrajectoryWatcherRegistrationGate>,
) -> tokio::task::JoinHandle<()> {
    let gcx_weak = Arc::downgrade(&gcx);
    let shutdown = gcx.shutdown.clone();
    let (tx, mut rx) = tokio::sync::mpsc::channel::<TrajectoryWatcherMessage>(2048);
    let dropped_events = Arc::new(AtomicUsize::new(0));
    let overflow = Arc::new(Notify::new());

    tokio::spawn(async move {
        let trajectories_dirs = get_all_trajectories_dirs_from_weak(&gcx_weak).await;
        let task_roots = get_all_task_roots_from_weak(&gcx_weak).await;
        if trajectories_dirs.is_empty() && task_roots.is_empty() {
            warn!("No trajectories directories found, trajectory watcher not started");
            if let Some(ready) = ready.take() {
                let _ = ready.send(Err("No trajectories directories found".to_string()));
            }
            return;
        }

        for dir in &trajectories_dirs {
            if !is_real_dir(dir).await {
                warn!("Skipping non-real trajectories dir {:?} for watcher", dir);
            }
        }
        for dir in &task_roots {
            if !is_real_dir(dir).await {
                warn!("Skipping non-real tasks dir {:?} for watcher", dir);
            }
        }
        let watched_roots = futures::future::join_all(
            trajectories_dirs
                .iter()
                .chain(task_roots.iter())
                .map(fs::canonicalize),
        )
        .await
        .into_iter()
        .filter_map(Result::ok)
        .map(|root| dunce::simplified(&root).to_path_buf())
        .collect::<Vec<_>>();
        let recovery_roots = watched_roots.clone();
        let _self_write_cleanup = TrajectorySelfWriteScope {
            watched_roots,
        };

        let overflow_for_callback = overflow.clone();
        let dropped_events_for_callback = dropped_events.clone();
        let task_roots_for_callback = task_roots.clone();
        let event_callback = move |res: Result<notify::Event, notify::Error>| {
            if let Ok(event) = res {
                let dominated = matches!(
                    event.kind,
                    notify::EventKind::Create(_)
                        | notify::EventKind::Modify(_)
                        | notify::EventKind::Remove(_)
                );
                if !dominated {
                    return;
                }
                let is_remove = matches!(event.kind, notify::EventKind::Remove(_));
                for path in event.paths {
                    if let Some(message) = trajectory_watcher_message_for_path(
                        path,
                        is_remove,
                        &task_roots_for_callback,
                    ) {
                        if let Err(tokio::sync::mpsc::error::TrySendError::Full(_)) =
                            tx.try_send(message)
                        {
                            let dropped =
                                dropped_events_for_callback.fetch_add(1, Ordering::Relaxed) + 1;
                            if dropped == 1 {
                                overflow_for_callback.notify_one();
                            }
                            if dropped % 100 == 0 {
                                warn!("Trajectory watcher dropped {} events because the channel is full", dropped);
                            }
                        }
                    }
                }
            }
        };

        // Buddy conversations deliberately stay outside this watcher because active Buddy sessions
        // do not apply external trajectory reloads.
        let watcher = match RecommendedWatcher::new(event_callback, Config::default()) {
            Ok(w) => w,
            Err(e) => {
                warn!("Failed to create trajectory watcher: {}", e);
                if let Some(ready) = ready.take() {
                    let _ = ready.send(Err(format!("Failed to create trajectory watcher: {e}")));
                }
                return;
            }
        };

        let _watcher = Arc::new(std::sync::Mutex::new(watcher));
        #[cfg(test)]
        if let Some(gate) = registration_gate {
            let _ = gate.entered.send(());
            let _ = gate.release.await;
        }
        let mut registered_roots = Vec::new();
        let mut registration_errors = Vec::new();
        {
            let mut w = _watcher.lock().unwrap();
            for dir in &trajectories_dirs {
                if let Err(e) = w.watch(dir, RecursiveMode::Recursive) {
                    warn!("Failed to watch trajectories dir {:?}: {}", dir, e);
                    registration_errors
                        .push(format!("Failed to watch trajectories dir {dir:?}: {e}"));
                } else {
                    registered_roots.push(dir.clone());
                }
            }
            for dir in &task_roots {
                if let Err(e) = w.watch(dir, RecursiveMode::Recursive) {
                    warn!("Failed to watch tasks dir {:?}: {}", dir, e);
                    registration_errors.push(format!("Failed to watch tasks dir {dir:?}: {e}"));
                } else {
                    registered_roots.push(dir.clone());
                }
            }
        }
        if let Some(ready) = ready.take() {
            let result = if registration_errors.is_empty() {
                Ok(registered_roots)
            } else {
                Err(registration_errors.join("; "))
            };
            let _ = ready.send(result);
        }
        info!(
            "Trajectory watcher started for {} trajectory directories and {} task roots",
            trajectories_dirs.len(),
            task_roots.len()
        );

        let mut pending = TrajectoryPendingMap::new();
        let mut pending_scans = std::collections::HashMap::new();
        let debounce = timeouts().watcher_debounce;

        loop {
            let deadline = trajectory_watcher_deadline(&pending, &pending_scans, debounce);
            match wait_for_trajectory_watcher(&mut rx, &overflow, &shutdown, deadline).await {
                TrajectoryWatcherWake::Closed => break,
                TrajectoryWatcherWake::Notification(TrajectoryWatcherMessage::Trajectory {
                    chat_id,
                    is_remove,
                    source,
                    path,
                }) => insert_pending_trajectory_change(
                    &mut pending,
                    chat_id,
                    is_remove,
                    source,
                    path,
                    tokio::time::Instant::now(),
                ),
                TrajectoryWatcherWake::Notification(TrajectoryWatcherMessage::ScanPath(path)) => {
                    pending_scans.insert(path, tokio::time::Instant::now());
                }
                TrajectoryWatcherWake::Overflow => schedule_trajectory_watcher_overflow_recovery(
                    &mut pending_scans,
                    &dropped_events,
                    &recovery_roots,
                ),
                TrajectoryWatcherWake::Debounced => {}
            }

            let now = tokio::time::Instant::now();
            let ready_scans: Vec<PathBuf> = pending_scans
                .iter()
                .filter(|(_, t)| now.duration_since(**t) >= debounce)
                .map(|(path, _)| path.clone())
                .collect();

            for path in ready_scans {
                pending_scans.remove(&path);
                for (chat_id, source, trajectory_path) in
                    collect_trajectory_sources_under_path(&path, &task_roots).await
                {
                    insert_pending_trajectory_change(
                        &mut pending,
                        chat_id,
                        false,
                        source,
                        trajectory_path,
                        tokio::time::Instant::now(),
                    );
                }
            }

            for ((chat_id, source), change) in take_ready_trajectory_watcher_changes(
                &mut pending,
                tokio::time::Instant::now(),
                debounce,
            ) {
                if let Some(gcx) = gcx_weak.upgrade() {
                    process_trajectory_watcher_change(
                        gcx,
                        chat_id,
                        change.is_remove,
                        source,
                        change.path,
                    )
                    .await;
                } else {
                    return;
                }
            }
        }
    })
}

pub fn validate_trajectory_id(id: &str) -> Result<(), ScratchError> {
    if id.is_empty() || id.len() > 128 {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            "Invalid trajectory id".to_string(),
        ));
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            "Invalid trajectory id".to_string(),
        ));
    }
    Ok(())
}

async fn atomic_write_json(
    path: &PathBuf,
    data: &impl Serialize,
    source: TrajectorySourceIdentity,
) -> Result<(), String> {
    let tmp_path = unique_trajectory_tmp_path(path);
    let json_result = serde_json::to_string(data).map_err(|e| e.to_string());
    atomic_write_json_with_tmp_path(path, &tmp_path, json_result, None, Some(source)).await
}

async fn write_title_if_unchanged(
    path: &PathBuf,
    original: &[u8],
    data: &TrajectoryData,
    source: TrajectorySourceIdentity,
) -> Result<bool, String> {
    super::trajectory_archive::with_trajectory_mutation_lock(async {
        let current = fs::read(path).await.map_err(|e| e.to_string())?;
        if current != original {
            return Ok(false);
        }
        atomic_write_json(path, data, source).await?;
        Ok(true)
    })
    .await
}

fn is_placeholder_title(title: &str) -> bool {
    let normalized = title.trim().to_lowercase();
    normalized.is_empty() || normalized == "new chat" || normalized == "untitled"
}

fn is_placeholder_task_name(name: &str) -> bool {
    let normalized = name.trim().to_lowercase();
    normalized.is_empty() || normalized == "new task" || normalized == "untitled"
}

fn count_user_messages(messages: &[serde_json::Value]) -> usize {
    messages
        .iter()
        .filter(|msg| {
            msg.get("role")
                .and_then(|r| r.as_str())
                .map(|r| r == "user")
                .unwrap_or(false)
        })
        .count()
}

fn json_message_is_ui_only(msg: &serde_json::Value) -> bool {
    msg.get("_ui_only").and_then(|v| v.as_bool()) == Some(true)
        || msg
            .get("extra")
            .and_then(|extra| extra.get("_ui_only"))
            .and_then(|v| v.as_bool())
            == Some(true)
}

fn extract_first_user_message(messages: &[serde_json::Value]) -> Option<String> {
    for msg in messages {
        if json_message_is_ui_only(msg) {
            continue;
        }
        if msg.get("role").and_then(|r| r.as_str()) != Some("user") {
            continue;
        }
        if let Some(content) = msg
            .get("content")
            .and_then(extract_text_with_image_placeholders_from_json)
        {
            let trimmed = content.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.chars().take(200).collect());
            }
        }
    }
    None
}

pub fn extract_text_with_image_placeholders_from_json(
    content_value: &serde_json::Value,
) -> Option<String> {
    if let Some(content) = content_value.as_str() {
        return Some(content.to_string());
    }
    if let Some(content_arr) = content_value.as_array() {
        let parts: Vec<String> = content_arr
            .iter()
            .filter_map(|item| {
                if item.get("type").and_then(|t| t.as_str()) == Some("image_url") {
                    return Some("[image]".to_string());
                }
                if let Some(m_type) = item.get("m_type").and_then(|t| t.as_str()) {
                    if m_type.starts_with("image/") {
                        return Some("[image]".to_string());
                    }
                    if m_type == "attachment" {
                        return Some("[attachment]".to_string());
                    }
                }
                item.get("text")
                    .and_then(|t| t.as_str())
                    .or_else(|| item.get("m_content").and_then(|t| t.as_str()))
                    .map(|s| s.to_string())
            })
            .collect();
        if !parts.is_empty() {
            return Some(parts.join("\n\n"));
        }
    }
    None
}

fn build_title_generation_context(messages: &[serde_json::Value]) -> String {
    let mut context = String::new();
    let max_messages = 6;
    let max_chars_per_message = 500;
    let mut included_count = 0;

    for msg in messages.iter() {
        if included_count >= max_messages {
            break;
        }
        let role = msg
            .get("role")
            .and_then(|r| r.as_str())
            .unwrap_or("unknown");
        if json_message_is_ui_only(msg) {
            continue;
        }
        if role == refact_chat_api::internal_roles::ERROR_ROLE {
            continue;
        }
        if role == refact_chat_history::trajectory_ops::COMPRESSION_REPORT_ROLE
            || matches!(
                role,
                "system" | "tool" | "context_file" | "cd_instruction" | "plan" | "goal" | "event"
            )
        {
            continue;
        }
        let content_text = match msg
            .get("content")
            .and_then(extract_text_with_image_placeholders_from_json)
        {
            Some(text) => text,
            None => continue,
        };
        let truncated: String = content_text.chars().take(max_chars_per_message).collect();
        if !truncated.trim().is_empty() {
            context.push_str(&format!("{}: {}\n\n", role, truncated));
            included_count += 1;
        }
    }
    context
}

fn truncate_text_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    if max_chars <= 3 {
        return text.chars().take(max_chars).collect();
    }
    text.chars().take(max_chars - 3).collect::<String>() + "..."
}

fn clean_generated_title(raw_title: &str) -> String {
    let cleaned = raw_title
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim_matches('`')
        .trim_matches('*')
        .replace('\n', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    truncate_text_chars(&cleaned, 60)
}

pub(crate) fn trajectory_meta_title(title: &str) -> String {
    let cleaned = title.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_text_chars(&cleaned, TRAJECTORY_META_TITLE_MAX_CHARS)
}

pub(crate) fn task_context_from_task_meta(
    task_meta: Option<&super::types::TaskMeta>,
) -> (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
) {
    task_meta
        .map(|meta| {
            (
                Some(meta.task_id.clone()),
                Some(meta.role.clone()),
                meta.agent_id.clone(),
                meta.card_id.clone(),
            )
        })
        .unwrap_or((None, None, None, None))
}

type TitleRegistry = crate::yaml_configs::customization_types::ProjectRegistry;

enum TitleLookup {
    Legacy,
    Committed(Option<TitleRegistry>),
}

impl TitleLookup {
    async fn config(&self, gcx: &Arc<GlobalContext>) -> Option<crate::yaml_configs::customization_types::SubagentConfig> {
        match self {
            Self::Committed(registry) => registry.as_ref().and_then(|registry| {
                crate::yaml_configs::customization_registry::resolve_subagent_for_model(
                    registry, TITLE_GENERATION_SUBAGENT_ID, None,
                )
            }),
            Self::Legacy => get_subagent_config(gcx.clone(), TITLE_GENERATION_SUBAGENT_ID, None).await,
        }
    }
}

async fn generate_title_llm(
    gcx: Arc<GlobalContext>,
    messages: &[serde_json::Value],
    parent_chat_id: Option<&str>,
    lookup: TitleLookup,
) -> Option<String> {
    use crate::yaml_configs::customization_registry::COMMITTED_ANCILLARY;

    let context = build_title_generation_context(messages);
    if context.trim().is_empty() {
        return None;
    }

    let Some(subagent_config) = lookup.config(&gcx).await else {
        warn!("subagent config '{}' not found", TITLE_GENERATION_SUBAGENT_ID);
        return None;
    };

    let title_prompt = match subagent_config.messages.user_template.as_ref() {
        Some(prompt) => prompt,
        None => {
            warn!(
                "messages.user_template not defined for subagent '{}'",
                TITLE_GENERATION_SUBAGENT_ID
            );
            return None;
        }
    };

    let prompt = format!("Chat conversation:\n{}\n\n{}", context, title_prompt);
    let chat_messages = vec![ChatMessage::new("user".to_string(), prompt)];

    let trace_parent = crate::subchat::TraceParent::from_parts(parent_chat_id, None);
    let result = if let TitleLookup::Committed(Some(registry)) = lookup {
        let config = COMMITTED_ANCILLARY.scope(
            (gcx.clone(), registry), crate::subchat::resolve_subchat_config_with_parent(
                gcx.clone(), TITLE_GENERATION_SUBAGENT_ID, false, None, None, None, None, None,
                Some(vec![]), 1, false, None, "agent".into(), None, None, None, None, None, 0,
            ),
        ).await;
        match config {
            Ok(mut config) => {
                config.trace_parent = trace_parent;
                crate::subchat::run_subchat(gcx, chat_messages, config).await
            }
            Err(error) => Err(error),
        }
    } else {
        run_subchat_once(gcx, TITLE_GENERATION_SUBAGENT_ID, chat_messages, trace_parent).await
    };
    match result {
        Ok(result) => {
            if let Some(last_msg) = result.messages.last() {
                let raw_title = last_msg.content.content_text_only();
                let cleaned = clean_generated_title(&raw_title);
                if !cleaned.is_empty() && cleaned.to_lowercase() != "new chat" {
                    info!("Generated title: {}", cleaned);
                    return Some(cleaned);
                }
            }
            None
        }
        Err(e) => {
            warn!("Title generation failed: {}", e);
            None
        }
    }
}

fn spawn_title_generation_task(
    gcx: Arc<GlobalContext>,
    id: String,
    messages: Vec<serde_json::Value>,
    file_path: PathBuf,
    source: TrajectorySourceIdentity,
) {
    tokio::spawn(run_title_generation_task(
        gcx, id, messages, file_path, source,
    ));
}

type TitleIncarnation = refact_chat_api::versioned_settings::SettingsIncarnation;

async fn apply_live_generated_title(
    app: &AppState,
    session: Weak<AMutex<ChatSession>>,
    id: &str,
    source: &TrajectorySourceIdentity,
    incarnation: TitleIncarnation,
    expected_title: &str,
    title: &str,
) {
    let Some(owner) = session.upgrade() else {
        return;
    };
    loop {
        let mut live = owner.lock().await;
        let Ok(sessions) = app.chat.sessions.try_read() else {
            drop(live);
            drop(app.chat.sessions.read().await);
            continue;
        };
        if app.gcx.shutdown.is_cancelled()
            || live.closed
            || !sessions
                .get(id)
                .is_some_and(|current| Arc::ptr_eq(current, &owner))
            || !source.matches_session(&live)
            || live.settings_revision().incarnation() != incarnation
            || live.thread.is_title_generated
            || live.thread.title != expected_title
            || !is_placeholder_title(&live.thread.title)
        {
            return;
        }
        let muted = if matches!(source, TrajectorySourceIdentity::Buddy) {
            live.trajectory_events_tx.take()
        } else {
            None
        };
        live.set_title(title.to_owned(), true);
        if let Some(tx) = muted {
            live.trajectory_events_tx = Some(tx);
        }
        break;
    }
    maybe_save_trajectory_background(app.clone(), owner);
}

#[cfg(test)]
tokio::task_local! {
    pub(super) static LIVE_TITLE_GATE: StdMutex<Option<(
        tokio::sync::oneshot::Sender<()>, tokio::sync::oneshot::Receiver<()>,
    )>>;
}

pub(super) fn start_live_title(
    app: &AppState,
    owner: &Arc<AMutex<ChatSession>>,
    live: &mut ChatSession,
) {
    if app.gcx.shutdown.is_cancelled()
        || live.closed
        || live.thread.is_title_generated
        || !is_placeholder_title(&live.thread.title)
        || is_internal_trace_link_type(live.thread.link_type.as_deref())
    {
        return;
    }
    let mut users = live
        .messages
        .iter()
        .filter(|message| message.role == "user");
    let Some(first) = users.next() else {
        return;
    };
    if users.next().is_some() || first.extra.contains_key("_ui_only") {
        return;
    }
    let limit = 500;
    let text: String = match &first.content {
        ChatContent::SimpleText(text) => text.chars().take(limit).collect(),
        ChatContent::Multimodal(parts) => parts
            .iter()
            .flat_map(|part| {
                if part.m_type == "text" {
                    part.m_content.as_str()
                } else {
                    "[image]"
                }
                .chars()
            })
            .take(limit)
            .collect(),
        ChatContent::ContextFiles(_) => return,
    };
    if text.trim().is_empty() {
        return;
    }
    let id = live.chat_id.clone();
    let incarnation = live.settings_revision().incarnation();
    let source = TrajectorySourceIdentity::from_session(live);
    let expected_title = live.thread.title.clone();
    let owner = Arc::downgrade(owner);
    let app = app.clone();
    let lookup = live.committed_dispatch_modes().map_or(TitleLookup::Legacy, |modes| {
        TitleLookup::Committed(crate::yaml_configs::customization_registry::committed_registry(&app.gcx, &modes))
    });
    #[cfg(test)]
    let gate = LIVE_TITLE_GATE.try_with(|gate| gate.lock().unwrap().take()).ok().flatten();
    live.track_post_turn_task(tokio::spawn(async move {
        #[cfg(test)]
        if let Some((started, release)) = gate {
            started.send(()).unwrap();
            let _ = release.await;
        }
        let messages = [json!({"role":"user", "content": text})];
        if let Some(title) = choose_generated_title(&app.gcx, &id, &messages, lookup).await {
            apply_live_generated_title(
                &app,
                owner,
                &id,
                &source,
                incarnation,
                &expected_title,
                &title,
            )
            .await;
        }
    }));
}

async fn choose_generated_title(
    gcx: &Arc<GlobalContext>,
    id: &str,
    messages: &[Value],
    lookup: TitleLookup,
) -> Option<String> {
    let result = tokio::select! {
        biased;
        _ = gcx.shutdown.cancelled() => return None,
        result = tokio::time::timeout(
            title_generation_timeout(id),
            generate_title_llm(gcx.clone(), messages, Some(id), lookup),
        ) => result,
    };
    match result {
        Ok(Some(title)) => Some(title),
        _ => extract_first_user_message(messages).map(|text| truncate_text_chars(&text, 60)),
    }
}

async fn has_open_title_source(
    app: &AppState,
    id: &str,
    source: &TrajectorySourceIdentity,
) -> bool {
    let owner = app.chat.sessions.read().await.get(id).cloned();
    let Some(owner) = owner else {
        return false;
    };
    let live = owner.lock().await;
    !live.closed && source.matches_session(&live)
}

async fn run_title_generation_task(
    gcx: Arc<GlobalContext>,
    id: String,
    messages: Vec<serde_json::Value>,
    file_path: PathBuf,
    source: TrajectorySourceIdentity,
) {
    let app = AppState::from_gcx(gcx.clone()).await;
    if has_open_title_source(&app, &id, &source).await
        || !title_generation_backing_file_matches(&file_path, &id, &source).await
    {
        return;
    }
    let content = match fs::read_to_string(&file_path).await {
        Ok(c) => c,
        Err(e) => {
            warn!("Failed to read trajectory for title update: {}", e);
            return;
        }
    };
    let mut data: TrajectoryData = match serde_json::from_str(&content) {
        Ok(d) => d,
        Err(e) => {
            warn!("Failed to parse trajectory for title update: {}", e);
            return;
        }
    };
    if data.id != id {
        warn!(
            "Skipping title update for {}: JSON id mismatch, found {}",
            file_path.display(),
            data.id
        );
        return;
    }
    let actual_source = match TrajectorySourceIdentity::from_extra(&data.extra) {
        Ok(actual_source) => actual_source,
        Err(e) => {
            warn!(
                "Skipping title update for {}: trajectory source is invalid before write: {}",
                file_path.display(),
                e
            );
            return;
        }
    };
    if actual_source != source {
        warn!(
            "Skipping title update for {}: trajectory source changed before write",
            file_path.display()
        );
        return;
    }
    let already_generated = data
        .extra
        .get("isTitleGenerated")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if already_generated || !is_placeholder_title(&data.title) {
        return;
    }
    let Some(title) = choose_generated_title(&gcx, &id, &messages, TitleLookup::Legacy).await else {
        return;
    };
    if has_open_title_source(&app, &id, &source).await {
        return;
    }
    let updated_at = chrono::Utc::now().to_rfc3339();
    data.title = title.clone();
    data.updated_at = updated_at.clone();
    data.extra
        .insert("isTitleGenerated".to_string(), serde_json::json!(true));
    match write_title_if_unchanged(&file_path, content.as_bytes(), &data, source.clone()).await {
        Ok(true) => {}
        Ok(false) => return,
        Err(e) => {
            warn!("Failed to write trajectory with generated title: {}", e);
            return;
        }
    }
    if let Some(dir) = index_dir_for_trajectory_file(gcx.clone(), &file_path).await {
        let value = match serde_json::to_value(&data) {
            Ok(value) => value,
            Err(e) => {
                warn!(
                    "Failed to serialize trajectory title update for index: {}",
                    e
                );
                return;
            }
        };
        if let Err(e) =
            trajectory_index::upsert_trajectory_index_entry_from_owned_value_with_rollout(
                &app.chat.trajectory_index_coordinator,
                &dir,
                &file_path,
                value,
                Some(source.clone()),
            )
            .await
        {
            warn!(
                "Failed to update trajectory index for generated title: {}",
                e
            );
        }
    }
    info!("Updated trajectory {} with generated title: {}", id, title);
    if !source.emits_generic_event() {
        return;
    }
    let content = match fs::read_to_string(&file_path).await {
        Ok(content) => content,
        Err(e) => {
            warn!("Failed to read updated trajectory for title SSE: {}", e);
            return;
        }
    };
    let updated_data: TrajectoryData = match serde_json::from_str(&content) {
        Ok(data) => data,
        Err(e) => {
            warn!("Failed to parse updated trajectory for title SSE: {}", e);
            return;
        }
    };
    let task_roots = get_all_task_roots(gcx.clone()).await;
    let mut meta = trajectory_data_to_meta_validated(app.clone(), &updated_data).await;
    apply_task_trajectory_context(&file_path, &task_roots, &mut meta);
    if meta.root_chat_id.is_none() {
        meta.root_chat_id = Some(id.clone());
    }
    let (session_state, session_error, session_worktree) =
        get_session_runtime_for_trajectory_source(&app.chat.sessions, &id, &meta.source).await;
    let event = updated_trajectory_event_from_meta_with_worktree(
        meta,
        Some(true),
        session_state,
        session_error,
        session_worktree,
    );
    let tx = &app.chat.trajectory_events_tx;
    {
        let _ = tx.send(event);
    }
}

fn spawn_task_name_generation_task(
    gcx: Arc<GlobalContext>,
    task_id: String,
    messages: Vec<serde_json::Value>,
) {
    tokio::spawn(async move {
        let task_meta = match crate::tasks::storage::load_task_meta(gcx.clone(), &task_id).await {
            Ok(meta) => meta,
            Err(e) => {
                warn!("Failed to load task meta for name generation: {}", e);
                return;
            }
        };

        if task_meta.is_name_generated {
            return;
        }

        if !is_placeholder_task_name(&task_meta.name) {
            return;
        }

        let generated_name = generate_title_llm(gcx.clone(), &messages, None, TitleLookup::Legacy).await;
        let name = match generated_name {
            Some(n) => n,
            None => match extract_first_user_message(&messages) {
                Some(first_msg) => {
                    let truncated: String = first_msg.chars().take(60).collect();
                    if truncated.len() < first_msg.len() {
                        format!("{}...", truncated.trim_end())
                    } else {
                        truncated
                    }
                }
                None => return,
            },
        };

        match crate::tasks::storage::update_task_name(gcx.clone(), &task_id, &name).await {
            Ok(_) => {
                info!("Updated task {} with generated name: {}", task_id, name);
            }
            Err(e) => {
                warn!("Failed to update task name: {}", e);
            }
        }
    });
}

pub(crate) fn calculate_line_changes_from_messages(messages: &[serde_json::Value]) -> (i64, i64) {
    let mut total_added: i64 = 0;
    let mut total_removed: i64 = 0;

    for msg in messages {
        let role = msg.get("role").and_then(|r| r.as_str()).unwrap_or("");
        if role != "diff" {
            continue;
        }

        let content = match msg.get("content") {
            Some(serde_json::Value::String(s)) => s.as_str(),
            _ => continue,
        };

        if let Ok(chunks) = serde_json::from_str::<Vec<serde_json::Value>>(content) {
            for chunk in chunks {
                if let Some(lines_add) = chunk.get("lines_add").and_then(|v| v.as_str()) {
                    if !lines_add.is_empty() {
                        total_added += lines_add.lines().count() as i64;
                    }
                }
                if let Some(lines_remove) = chunk.get("lines_remove").and_then(|v| v.as_str()) {
                    if !lines_remove.is_empty() {
                        total_removed += lines_remove.lines().count() as i64;
                    }
                }
            }
        }
    }

    (total_added, total_removed)
}

pub(crate) fn calculate_task_progress_from_messages(
    messages: &[serde_json::Value],
) -> (i32, i32, i32) {
    // Build a set of successful tool call IDs (tool messages without tool_failed=true)
    let mut successful_tool_ids: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    for msg in messages {
        let role = msg.get("role").and_then(|r| r.as_str()).unwrap_or("");
        if role != "tool" {
            continue;
        }
        let tool_failed = msg
            .get("tool_failed")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !tool_failed {
            if let Some(tool_call_id) = msg.get("tool_call_id").and_then(|v| v.as_str()) {
                successful_tool_ids.insert(tool_call_id.to_string());
            }
        }
    }

    // Find the last successful tasks_set tool call (iterate in reverse)
    for msg in messages.iter().rev() {
        let role = msg.get("role").and_then(|r| r.as_str()).unwrap_or("");
        if role != "assistant" {
            continue;
        }

        let tool_calls = match msg.get("tool_calls").and_then(|v| v.as_array()) {
            Some(tc) => tc,
            None => continue,
        };

        // Iterate tool_calls in reverse to find the last tasks_set
        for tc in tool_calls.iter().rev() {
            let function = match tc.get("function") {
                Some(f) => f,
                None => continue,
            };

            let name = function.get("name").and_then(|n| n.as_str()).unwrap_or("");
            if name != "tasks_set" {
                continue;
            }

            let tc_id = tc.get("id").and_then(|v| v.as_str()).unwrap_or("");
            if tc_id.is_empty() || !successful_tool_ids.contains(tc_id) {
                continue;
            }

            // Parse the arguments
            let args_str = function
                .get("arguments")
                .and_then(|a| a.as_str())
                .unwrap_or("");
            if let Ok(args) = serde_json::from_str::<serde_json::Value>(args_str) {
                if let Some(tasks) = args.get("tasks").and_then(|t| t.as_array()) {
                    let mut total = 0i32;
                    let mut done = 0i32;
                    let mut failed = 0i32;

                    for task in tasks {
                        total += 1;
                        let status = task.get("status").and_then(|s| s.as_str()).unwrap_or("");
                        match status.to_lowercase().as_str() {
                            "completed" | "done" | "complete" => done += 1,
                            "failed" | "error" => failed += 1,
                            _ => {}
                        }
                    }

                    return (total, done, failed);
                }
            }
        }
    }

    (0, 0, 0)
}

#[derive(Default, Clone)]
pub(crate) struct TokenTotals {
    pub(crate) prompt_tokens: u64,
    pub(crate) completion_tokens: u64,
    pub(crate) total_tokens: u64,
    pub(crate) cache_read_tokens: u64,
    pub(crate) cache_creation_tokens: u64,
    pub(crate) cost_usd: Option<f64>,
}

pub(crate) fn calculate_token_totals_from_messages(messages: &[serde_json::Value]) -> TokenTotals {
    let mut prompt_tokens: u64 = 0;
    let mut completion_tokens: u64 = 0;
    let mut total_tokens: u64 = 0;
    let mut cache_read_tokens: u64 = 0;
    let mut cache_creation_tokens: u64 = 0;
    let mut cost_usd: Option<f64> = None;

    for msg in messages {
        let usage = match msg.get("usage") {
            Some(u) if !u.is_null() => u,
            _ => continue,
        };
        if let Some(v) = usage.get("prompt_tokens").and_then(|v| v.as_u64()) {
            prompt_tokens += v;
        }
        if let Some(v) = usage.get("completion_tokens").and_then(|v| v.as_u64()) {
            completion_tokens += v;
        }
        if let Some(v) = usage.get("total_tokens").and_then(|v| v.as_u64()) {
            total_tokens += v;
        }
        for key in &["cache_read_input_tokens", "cache_read_tokens"] {
            if let Some(v) = usage.get(key).and_then(|v| v.as_u64()) {
                cache_read_tokens += v;
                break;
            }
        }
        for key in &["cache_creation_input_tokens", "cache_creation_tokens"] {
            if let Some(v) = usage.get(key).and_then(|v| v.as_u64()) {
                cache_creation_tokens += v;
                break;
            }
        }
        if let Some(total) = usage
            .get("metering_usd")
            .and_then(|m| m.get("total_usd"))
            .and_then(|v| v.as_f64())
        {
            *cost_usd.get_or_insert(0.0) += total;
        }
    }

    TokenTotals {
        prompt_tokens,
        completion_tokens,
        total_tokens,
        cache_read_tokens,
        cache_creation_tokens,
        cost_usd,
    }
}

#[derive(Default, Clone)]
pub(crate) struct TrajectoryMetrics {
    pub(crate) authors: Vec<refact_chat_api::ChatAuthor>,
    pub(crate) line_changes: (i64, i64),
    pub(crate) task_progress: (i32, i32, i32),
    pub(crate) token_totals: TokenTotals,
    pub(crate) measured_tokens: Option<u64>,
}

#[derive(Default)]
struct SnapshotMetrics {
    totals: TrajectoryMetrics,
    successful_tool_ids: std::collections::HashSet<String>,
    tasks_set_calls: Vec<(String, String)>,
}

impl SnapshotMetrics {
    fn observe(&mut self, msg: &Value) {
        let metrics = &mut self.totals;
        super::author::observe_saved(&mut metrics.authors, msg);
        let one = std::slice::from_ref(msg);
        let lines = calculate_line_changes_from_messages(one);
        metrics.line_changes.0 += lines.0;
        metrics.line_changes.1 += lines.1;
        let tokens = calculate_token_totals_from_messages(one);
        let totals = &mut metrics.token_totals;
        totals.prompt_tokens += tokens.prompt_tokens;
        totals.completion_tokens += tokens.completion_tokens;
        totals.total_tokens += tokens.total_tokens;
        totals.cache_read_tokens += tokens.cache_read_tokens;
        totals.cache_creation_tokens += tokens.cache_creation_tokens;
        if let Some(cost) = tokens.cost_usd {
            *totals.cost_usd.get_or_insert(0.0) += cost;
        }
        if let Some(tokens) = msg
            .get("usage")
            .and_then(|u| u.get("total_tokens"))
            .and_then(|v| v.as_u64())
        {
            metrics.measured_tokens =
                Some(metrics.measured_tokens.unwrap_or(0).saturating_add(tokens));
        }
        match msg.get("role").and_then(|v| v.as_str()) {
            Some("tool")
                if !msg
                    .get("tool_failed")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false) =>
            {
                if let Some(id) = msg.get("tool_call_id").and_then(|v| v.as_str()) {
                    self.successful_tool_ids.insert(id.into());
                }
            }
            Some("assistant") => {
                for call in msg
                    .get("tool_calls")
                    .and_then(|v| v.as_array())
                    .into_iter()
                    .flatten()
                {
                    let function = &call["function"];
                    if function["name"].as_str() == Some("tasks_set") {
                        let id = call["id"].as_str().unwrap_or("");
                        if !id.is_empty() {
                            self.tasks_set_calls.push((id.into(), function["arguments"].as_str().unwrap_or("").into()));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn finish(mut self) -> TrajectoryMetrics {
        self.totals.task_progress = self
            .tasks_set_calls
            .into_iter()
            .rev()
            .filter(|(id, _)| self.successful_tool_ids.contains(id))
            .find_map(|(_, args)| task_progress_from_tasks_set_arguments(&args))
            .unwrap_or_default();
        self.totals
    }
}

fn scan_saved_trajectory_metrics(messages: &[Value]) -> TrajectoryMetrics {
    let mut metrics = SnapshotMetrics::default();
    for message in messages {
        metrics.observe(message);
    }
    metrics.finish()
}

fn goal_task_progress(goal: Option<&GoalSnapshot>) -> Option<(i32, i32, i32)> {
    let tasks = goal?.tasks.as_ref()?;
    Some((
        tasks.len() as i32,
        tasks
            .iter()
            .filter(|task| task.status == refact_chat_api::GoalTaskStatus::Completed)
            .count() as i32,
        tasks
            .iter()
            .filter(|task| task.status == refact_chat_api::GoalTaskStatus::Failed)
            .count() as i32,
    ))
}

fn goal_task_progress_from_data(goal: Option<&serde_json::Value>) -> Option<(i32, i32, i32)> {
    let goal = serde_json::from_value::<GoalSnapshot>(goal?.clone()).ok()?;
    goal_task_progress(Some(&goal))
}

fn task_progress_from_tasks_set_arguments(arguments: &str) -> Option<(i32, i32, i32)> {
    let args = serde_json::from_str::<serde_json::Value>(arguments).ok()?;
    let tasks = args.get("tasks")?.as_array()?;
    let mut total = 0i32;
    let mut done = 0i32;
    let mut failed = 0i32;
    for task in tasks {
        total += 1;
        match task
            .get("status")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_lowercase()
            .as_str()
        {
            "completed" | "done" | "complete" => done += 1,
            "failed" | "error" => failed += 1,
            _ => {}
        }
    }
    Some((total, done, failed))
}

fn accumulate_line_changes(content: &str, total_added: &mut i64, total_removed: &mut i64) {
    let Ok(chunks) = serde_json::from_str::<Vec<serde_json::Value>>(content) else {
        return;
    };
    for chunk in chunks {
        if let Some(lines_add) = chunk.get("lines_add").and_then(|v| v.as_str()) {
            if !lines_add.is_empty() {
                *total_added += lines_add.lines().count() as i64;
            }
        }
        if let Some(lines_remove) = chunk.get("lines_remove").and_then(|v| v.as_str()) {
            if !lines_remove.is_empty() {
                *total_removed += lines_remove.lines().count() as i64;
            }
        }
    }
}

/// Every per-save trajectory metric in one forward pass. Task progress keeps its "last successful
/// `tasks_set` carrying a task list" semantics: candidates are collected in message order and
/// resolved in reverse, the exact order the previous reverse scan visited them in.
fn scan_trajectory_metrics<'a, I>(messages: I) -> TrajectoryMetrics
where
    I: IntoIterator<Item = &'a ChatMessage>,
{
    let mut total_added: i64 = 0;
    let mut total_removed: i64 = 0;
    let mut token_totals = TokenTotals::default();
    let mut measured_tokens: Option<u64> = None;
    let mut authors = Vec::new();
    let mut successful_tool_ids: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut tasks_set_calls: Vec<(&str, &str)> = Vec::new();

    for msg in messages {
        super::author::observe(&mut authors, super::author::signed_by(msg));
        if let Some(usage) = msg.usage.as_ref() {
            measured_tokens = Some(
                measured_tokens
                    .unwrap_or(0)
                    .saturating_add(usage.total_tokens as u64),
            );
            token_totals.prompt_tokens += usage.prompt_tokens as u64;
            token_totals.completion_tokens += usage.completion_tokens as u64;
            token_totals.total_tokens += usage.total_tokens as u64;
            if let Some(cache_read_tokens) = usage.cache_read_tokens {
                token_totals.cache_read_tokens += cache_read_tokens as u64;
            }
            if let Some(cache_creation_tokens) = usage.cache_creation_tokens {
                token_totals.cache_creation_tokens += cache_creation_tokens as u64;
            }
            if let Some(metering) = usage.metering_usd.as_ref() {
                *token_totals.cost_usd.get_or_insert(0.0) += metering.total_usd;
            }
        }

        match msg.role.as_str() {
            "diff" => {
                if let ChatContent::SimpleText(content) = &msg.content {
                    accumulate_line_changes(content, &mut total_added, &mut total_removed);
                }
            }
            "tool" => {
                if !msg.tool_failed.unwrap_or(false) && !msg.tool_call_id.is_empty() {
                    successful_tool_ids.insert(msg.tool_call_id.as_str());
                }
            }
            "assistant" => {
                for tool_call in msg.tool_calls.iter().flatten() {
                    if tool_call.function.name == "tasks_set" && !tool_call.id.is_empty() {
                        tasks_set_calls
                            .push((tool_call.id.as_str(), tool_call.function.arguments.as_str()));
                    }
                }
            }
            _ => {}
        }
    }

    let task_progress = tasks_set_calls
        .iter()
        .rev()
        .filter(|(id, _)| successful_tool_ids.contains(id))
        .find_map(|(_, arguments)| task_progress_from_tasks_set_arguments(arguments))
        .unwrap_or_default();

    TrajectoryMetrics {
        line_changes: (total_added, total_removed),
        authors,
        task_progress,
        token_totals,
        measured_tokens,
    }
}

fn trajectory_data_to_meta(data: &TrajectoryData) -> TrajectoryMeta {
    let task_meta_json = data.extra.get("task_meta");
    let task_id = task_meta_json
        .and_then(|v| v.get("task_id"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let task_role = task_meta_json
        .and_then(|v| v.get("role"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let agent_id = task_meta_json
        .and_then(|v| v.get("agent_id"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let card_id = task_meta_json
        .and_then(|v| v.get("card_id"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    let parent_id = data
        .extra
        .get("parent_id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let link_type = data
        .extra
        .get("link_type")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let root_chat_id = data
        .extra
        .get("root_chat_id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    let worktree = None;

    let (total_lines_added, total_lines_removed) =
        calculate_line_changes_from_messages(&data.messages);
    let (tasks_total, tasks_done, tasks_failed) =
        goal_task_progress_from_data(data.extra.get("goal"))
            .unwrap_or_else(|| calculate_task_progress_from_messages(&data.messages));
    let token_totals = calculate_token_totals_from_messages(&data.messages);

    TrajectoryMeta {
        persistence_pending: None,
        id: data.id.clone(),
        title: trajectory_meta_title(&data.title),
        created_at: data.created_at.clone(),
        updated_at: data.updated_at.clone(),
        model: data.model.clone(),
        mode: data.mode.clone(),
        message_count: data.messages.len(),
        authors: super::author::saved_authors(&data.messages),
        parent_id,
        link_type,
        task_id,
        task_role,
        agent_id,
        card_id,
        session_state: None,
        root_chat_id,
        worktree,
        total_lines_added,
        total_lines_removed,
        tasks_total,
        tasks_done,
        tasks_failed,
        total_prompt_tokens: token_totals.prompt_tokens,
        total_completion_tokens: token_totals.completion_tokens,
        total_tokens: token_totals.total_tokens,
        total_cache_read_tokens: token_totals.cache_read_tokens,
        total_cache_creation_tokens: token_totals.cache_creation_tokens,
        total_cost_usd: token_totals.cost_usd,
        alias: None,
        source: TrajectorySourceIdentity::from_extra(&data.extra).unwrap_or_default(),
    }
}

#[derive(Debug, Deserialize)]
pub struct TrajectoriesListQuery {
    pub limit: Option<usize>,
    pub cursor: Option<String>,
    pub displayable_only: Option<bool>,
}

#[derive(Debug, Deserialize, Default)]
pub struct TrajectoriesAllQuery {
    #[serde(default)]
    pub displayable_only: bool,
}

#[derive(Debug, Serialize)]
pub struct PaginatedTrajectories {
    pub items: Vec<TrajectoryMeta>,
    pub next_cursor: Option<String>,
    pub has_more: bool,
    pub total_count: usize,
}

fn encode_cursor(updated_at: &str, id: &str) -> String {
    use base64::Engine;
    let cursor_data = format!("{}|{}", updated_at, id);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(cursor_data.as_bytes())
}

fn decode_cursor(cursor: &str) -> Option<(String, String)> {
    use base64::Engine;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(cursor)
        .ok()?;
    let cursor_str = String::from_utf8(decoded).ok()?;
    let parts: Vec<&str> = cursor_str.splitn(2, '|').collect();
    if parts.len() == 2 {
        Some((parts[0].to_string(), parts[1].to_string()))
    } else {
        None
    }
}

async fn trajectory_data_to_meta_validated(app: AppState, data: &TrajectoryData) -> TrajectoryMeta {
    let mut meta = trajectory_data_to_meta(data);
    if let Some(worktree) = trajectory_worktree_from_extra(&data.extra) {
        meta.worktree = validate_loaded_worktree_strict(app, &data.id, worktree).await;
    }
    meta
}

fn loaded_trajectory_to_meta(loaded: &LoadedTrajectory, task_roots: &[PathBuf]) -> TrajectoryMeta {
    let effective_root = loaded
        .thread
        .root_chat_id
        .clone()
        .unwrap_or_else(|| loaded.thread.id.clone());
    let source = loaded_trajectory_source(loaded, task_roots);
    let (task_id, task_role, agent_id, card_id) =
        task_context_from_task_meta(loaded.thread.task_meta.as_ref());
    let metrics = scan_trajectory_metrics(&loaded.messages);
    let (total_lines_added, total_lines_removed) = metrics.line_changes;
    let (tasks_total, tasks_done, tasks_failed) =
        goal_task_progress(loaded.goal.as_ref()).unwrap_or(metrics.task_progress);
    let token_totals = metrics.token_totals;

    let mut meta = TrajectoryMeta {
        persistence_pending: None,
        id: loaded.thread.id.clone(),
        title: trajectory_meta_title(&loaded.thread.title),
        created_at: loaded.created_at.clone(),
        updated_at: loaded.updated_at.clone(),
        model: loaded.thread.model.clone(),
        mode: loaded.thread.mode.clone(),
        message_count: loaded.messages.len(),
        authors: metrics.authors,
        parent_id: loaded.thread.parent_id.clone(),
        link_type: loaded.thread.link_type.clone(),
        task_id,
        task_role,
        agent_id,
        card_id,
        session_state: None,
        root_chat_id: Some(effective_root),
        worktree: loaded.thread.worktree.clone(),
        total_lines_added,
        total_lines_removed,
        tasks_total,
        tasks_done,
        tasks_failed,
        total_prompt_tokens: token_totals.prompt_tokens,
        total_completion_tokens: token_totals.completion_tokens,
        total_tokens: token_totals.total_tokens,
        total_cache_read_tokens: token_totals.cache_read_tokens,
        total_cache_creation_tokens: token_totals.cache_creation_tokens,
        total_cost_usd: token_totals.cost_usd,
        alias: None,
        source,
    };
    apply_task_trajectory_context(&loaded.source_path, task_roots, &mut meta);
    meta
}

fn deleted_trajectory_event(id: String) -> TrajectoryEvent {
    TrajectoryEvent {
        event_type: "deleted".to_string(),
        persistence_pending: None,
        id,
        updated_at: None,
        title: None,
        is_title_generated: None,
        session_state: None,
        error: None,
        message_count: None,
        authors: None,
        parent_id: None,
        link_type: None,
        root_chat_id: None,
        task_id: None,
        task_role: None,
        agent_id: None,
        card_id: None,
        model: None,
        mode: None,
        worktree: None,
        total_lines_added: None,
        total_lines_removed: None,
        tasks_total: None,
        tasks_done: None,
        tasks_failed: None,
        total_prompt_tokens: None,
        total_completion_tokens: None,
        total_tokens: None,
        total_cache_read_tokens: None,
        total_cache_creation_tokens: None,
        total_cost_usd: None,
    }
}

fn updated_trajectory_event_from_meta(
    meta: TrajectoryMeta,
    is_title_generated: Option<bool>,
    session_state: String,
    session_error: Option<String>,
) -> TrajectoryEvent {
    updated_trajectory_event_from_meta_with_worktree(
        meta,
        is_title_generated,
        session_state,
        session_error,
        None,
    )
}

fn updated_trajectory_event_from_meta_with_worktree(
    meta: TrajectoryMeta,
    is_title_generated: Option<bool>,
    session_state: String,
    session_error: Option<String>,
    session_worktree: Option<WorktreeMeta>,
) -> TrajectoryEvent {
    TrajectoryEvent {
        event_type: "updated".to_string(),
        persistence_pending: meta.persistence_pending,
        id: meta.id,
        updated_at: Some(meta.updated_at),
        title: Some(meta.title),
        is_title_generated,
        session_state: Some(session_state),
        error: session_error,
        message_count: Some(meta.message_count),
        authors: Some(meta.authors),
        parent_id: meta.parent_id,
        link_type: meta.link_type,
        root_chat_id: meta.root_chat_id,
        task_id: meta.task_id,
        task_role: meta.task_role,
        agent_id: meta.agent_id,
        card_id: meta.card_id,
        model: Some(meta.model),
        mode: Some(meta.mode),
        worktree: meta.worktree.or(session_worktree),
        total_lines_added: Some(meta.total_lines_added),
        total_lines_removed: Some(meta.total_lines_removed),
        tasks_total: Some(meta.tasks_total),
        tasks_done: Some(meta.tasks_done),
        tasks_failed: Some(meta.tasks_failed),
        total_prompt_tokens: Some(meta.total_prompt_tokens),
        total_completion_tokens: Some(meta.total_completion_tokens),
        total_tokens: Some(meta.total_tokens),
        total_cache_read_tokens: Some(meta.total_cache_read_tokens),
        total_cache_creation_tokens: Some(meta.total_cache_creation_tokens),
        total_cost_usd: meta.total_cost_usd,
    }
}

fn apply_task_trajectory_context(path: &Path, task_roots: &[PathBuf], meta: &mut TrajectoryMeta) {
    if let Some((task_id, role, agent_id)) = task_trajectory_context_from_path(path, task_roots) {
        meta.source = effective_trajectory_source_for_path(meta.source.clone(), path, task_roots);
        if meta.task_id.is_none() {
            meta.task_id = Some(task_id);
        }
        if meta.task_role.is_none() {
            meta.task_role = Some(role);
        }
        if meta.agent_id.is_none() {
            meta.agent_id = agent_id;
        }
    }
}

fn trajectory_list_candidate_matches_hydrated_data(
    candidate: &TrajectoryListCandidate,
    data: &TrajectoryData,
) -> bool {
    if data.id == candidate.id && trajectory_path_stem_matches_id(&candidate.path, &data.id) {
        return true;
    }
    warn!(
        "Ignoring trajectory {} during hydration: expected id {}, found {}",
        candidate.path.display(),
        candidate.id,
        data.id
    );
    false
}

async fn hydrate_trajectory_list_candidate(
    app: AppState,
    candidate: &TrajectoryListCandidate,
    task_roots: &[PathBuf],
) -> Option<TrajectoryMeta> {
    if let (Some(indexed_len), Some(indexed_modified_ms)) = (
        candidate.indexed_file_len,
        candidate.indexed_file_modified_unix_ms,
    ) {
        let fresh = fs::symlink_metadata(&candidate.path)
            .await
            .ok()
            .and_then(|metadata| {
                if metadata.file_type().is_symlink() || !metadata.is_file() {
                    return None;
                }
                let modified = metadata.modified().ok()?;
                let ms = modified.duration_since(UNIX_EPOCH).ok()?.as_millis();
                let modified_ms = i64::try_from(ms).ok()?;
                Some(metadata.len() == indexed_len && modified_ms == indexed_modified_ms)
            })
            .unwrap_or(false);
        if !fresh {
            return None;
        }
    }
    if let Some(mut meta) = candidate.indexed_meta.clone() {
        if let Some(worktree) = meta.worktree.clone() {
            meta.worktree = validate_loaded_worktree_strict(app.clone(), &meta.id, worktree).await;
        }
        apply_task_trajectory_context(&candidate.path, task_roots, &mut meta);
        return Some(meta);
    }
    let content = fs::read_to_string(&candidate.path).await.ok()?;
    let data = serde_json::from_str::<TrajectoryData>(&content).ok()?;
    if !trajectory_list_candidate_matches_hydrated_data(candidate, &data) {
        return None;
    }
    let mut meta = trajectory_data_to_meta_validated(app, &data).await;
    apply_task_trajectory_context(&candidate.path, task_roots, &mut meta);
    Some(meta)
}

async fn hydrate_trajectory_list_page(
    app: AppState,
    candidates: Vec<TrajectoryListCandidate>,
    limit: usize,
    task_roots: &[PathBuf],
) -> (Vec<TrajectoryMeta>, bool) {
    let mut items = Vec::with_capacity(limit);
    let mut has_more = false;
    for candidate in candidates {
        let Some(meta) =
            hydrate_trajectory_list_candidate(app.clone(), &candidate, task_roots).await
        else {
            continue;
        };
        if items.len() == limit {
            has_more = true;
            break;
        }
        items.push(meta);
    }
    (items, has_more)
}

// Directories the coordinator already indexed and that hold no renderable chat are skipped
// without a listing call, so a displayable-only refresh stops sweeping every task trajectory
// directory. An unknown directory is never skipped, so the first refresh still sees everything.
async fn list_trajectory_entries_for_listing(
    app: &AppState,
    dir: &Path,
    displayable_only: bool,
    caller: trajectory_index::TrajectoryIndexListingCaller,
) -> Result<Option<Arc<Vec<trajectory_index::TrajectoryIndexEntry>>>, String> {
    let coordinator = &app.chat.trajectory_index_coordinator;
    if displayable_only && coordinator.directory_has_displayable_entries(dir) == Some(false) {
        return Ok(None);
    }
    if !is_real_dir(dir).await {
        return Ok(None);
    }
    trajectory_index::list_trajectory_entries_with_rollout_shared_for(
        coordinator,
        dir,
        None,
        caller,
    )
    .await
    .map(Some)
}

async fn collect_trajectory_list_candidates(
    gcx: &Arc<GlobalContext>,
    displayable_only: bool,
    caller: trajectory_index::TrajectoryIndexListingCaller,
    allows_id: &impl Fn(&str) -> bool,
) -> Vec<TrajectoryListCandidate> {
    let mut candidates = Vec::new();
    let mut seen_ids = std::collections::HashSet::new();
    let app = AppState::from_gcx(gcx.clone()).await;

    for trajectories_dir in list_trajectory_dirs(gcx).await {
        let entries = match list_trajectory_entries_for_listing(
            &app,
            &trajectories_dir,
            displayable_only,
            caller,
        )
        .await
        {
            Ok(Some(entries)) => entries,
            Ok(None) => continue,
            Err(e) => {
                warn!(
                    "Failed to list trajectory index {:?}: {}",
                    trajectories_dir, e
                );
                continue;
            }
        };
        for entry in entries.iter() {
            if matches!(entry.source, trajectory_index::TrajectoryIndexSource::Buddy) {
                continue;
            }
            if displayable_only && !entry.displayable_chat {
                continue;
            }
            if !allows_id(&entry.id) || !seen_ids.insert(entry.id.clone()) {
                continue;
            }
            candidates.push(trajectory_index::list_candidate_from_entry(
                &trajectories_dir,
                entry,
            ));
        }
    }

    candidates
}

async fn is_real_dir(path: &Path) -> bool {
    matches!(fs::symlink_metadata(path).await, Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink())
}

fn is_real_dir_sync(path: &Path) -> bool {
    matches!(std::fs::symlink_metadata(path), Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink())
}

async fn is_real_file(path: &Path) -> bool {
    matches!(fs::symlink_metadata(path).await, Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink())
}

#[cfg(target_os = "macos")]
async fn allowed_real_dir_symlink_target(path: &Path) -> Option<PathBuf> {
    let expected_target = match path.to_str()? {
        "/tmp" => Path::new("/private/tmp"),
        "/var" => Path::new("/private/var"),
        _ => return None,
    };
    let resolved = fs::canonicalize(path).await.ok()?;
    (resolved == expected_target).then_some(resolved)
}

#[cfg(not(target_os = "macos"))]
async fn allowed_real_dir_symlink_target(_path: &Path) -> Option<PathBuf> {
    None
}

pub(crate) async fn real_dir_tree_exists(path: &Path) -> Result<bool, String> {
    let mut current = PathBuf::new();
    for component in path.components() {
        if matches!(component, Component::ParentDir) {
            return Err("Parent directory component refused".into());
        }
        current.push(component.as_os_str());
        if current.as_os_str().is_empty() {
            continue;
        }
        match fs::symlink_metadata(&current).await {
            Ok(meta) if meta.file_type().is_symlink() => {
                if let Some(resolved) = allowed_real_dir_symlink_target(&current).await {
                    current = resolved;
                } else {
                    return Err(format!(
                        "Refusing to use non-real directory component: {}",
                        current.display()
                    ));
                }
            }
            Ok(meta) if !meta.is_dir() => {
                return Err(format!("Not a directory: {}", current.display()))
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(is_real_dir(path).await)
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn artifacts_readonly_directory_check_preserves_ancestry_policy_without_creation() {
    let temp = crate::test_paths::tempdir();
    let missing = temp.path().join("missing/child");
    assert!(!real_dir_tree_exists(&missing).await.unwrap());
    assert!(!temp.path().join("missing").exists());
    let real = temp.path().join("real");
    fs::create_dir(&real).await.unwrap();
    std::os::unix::fs::symlink(&real, temp.path().join("alias")).unwrap();
    let alias = temp.path().join("alias/child");
    assert!(real_dir_tree_exists(&alias).await.is_err());
    assert!(ensure_real_dir_tree(&alias).await.is_err());
    assert!(!real.join("child").exists());
}

pub(crate) async fn ensure_real_dir_tree(path: &Path) -> Result<(), String> {
    let mut current = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_)
            | Component::RootDir
            | Component::CurDir
            | Component::Normal(_) => {
                current.push(component.as_os_str());
            }
            Component::ParentDir => {
                return Err(format!(
                    "Refusing to create directory with parent component: {}",
                    path.display()
                ));
            }
        }
        if current.as_os_str().is_empty() {
            continue;
        }
        match fs::symlink_metadata(&current).await {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    if let Some(resolved) = allowed_real_dir_symlink_target(&current).await {
                        current = resolved;
                        continue;
                    }
                    return Err(format!(
                        "Refusing to use non-real directory component: {}",
                        current.display()
                    ));
                }
                if !metadata.is_dir() {
                    return Err(format!(
                        "Refusing to use non-real directory component: {}",
                        current.display()
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                match fs::create_dir(&current).await {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => {
                        return Err(format!(
                            "Failed to create directory {}: {}",
                            current.display(),
                            e
                        ))
                    }
                }
                let metadata = fs::symlink_metadata(&current).await.map_err(|e| {
                    format!(
                        "Failed to inspect created directory {}: {}",
                        current.display(),
                        e
                    )
                })?;
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    return Err(format!(
                        "Created directory is not a real directory: {}",
                        current.display()
                    ));
                }
            }
            Err(e) => {
                return Err(format!(
                    "Failed to inspect directory component {}: {}",
                    current.display(),
                    e
                ));
            }
        }
    }
    if is_real_dir(path).await {
        Ok(())
    } else {
        Err(format!(
            "Directory is not a real directory: {}",
            path.display()
        ))
    }
}

async fn canonical_child_path_under_root(root: &Path, child: &Path) -> Result<PathBuf, String> {
    let root_canonical = fs::canonicalize(root)
        .await
        .map_err(|e| format!("Failed to resolve root {}: {}", root.display(), e))?;
    if !is_real_dir(root).await {
        return Err(format!("Root is not a real directory: {}", root.display()));
    }
    let observed = fs::symlink_metadata(child).await;
    observed_child_path_under_root(&root_canonical, root, child, observed).await
}

/// Judge `child` from one observation of it. A second look could disagree with the first:
/// a writer that publishes the file in between turns "absent" into "present", and judging
/// each half from a different look reported a freshly saved trajectory as not a real file.
async fn observed_child_path_under_root(
    root_canonical: &Path,
    root: &Path,
    child: &Path,
    observed: std::io::Result<std::fs::Metadata>,
) -> Result<PathBuf, String> {
    match observed {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(format!("Refusing symlink child file: {}", child.display()));
        }
        Ok(metadata) if metadata.is_file() => {
            let child_canonical = fs::canonicalize(child)
                .await
                .map_err(|e| format!("Failed to resolve child {}: {}", child.display(), e))?;
            if child_canonical.starts_with(root_canonical) {
                return Ok(child.to_path_buf());
            }
            return Err(format!(
                "Child {} is outside root {}",
                child.display(),
                root.display()
            ));
        }
        Ok(_) => return Err(format!("Child is not a real file: {}", child.display())),
        Err(_) => {}
    }

    let parent = child
        .parent()
        .ok_or_else(|| format!("Child has no parent: {}", child.display()))?;
    let parent_canonical = fs::canonicalize(parent)
        .await
        .map_err(|e| format!("Failed to resolve child parent {}: {}", parent.display(), e))?;
    if parent_canonical.starts_with(root_canonical) {
        Ok(child.to_path_buf())
    } else {
        Err(format!(
            "Child parent {} is outside root {}",
            parent.display(),
            root.display()
        ))
    }
}

async fn safe_trajectory_file_in_dir(dir: &Path, chat_id: &str) -> Option<PathBuf> {
    validate_trajectory_id(chat_id).ok()?;
    if READ_ONLY_WORKSPACE_LOOKUP.try_with(|_| ()).is_ok() {
        if !real_dir_tree_exists(dir).await.ok()? {
            return None;
        }
    } else {
        ensure_real_dir_tree(dir).await.ok()?;
    }
    let child = dir.join(format!("{}.json", chat_id));
    if !is_real_file(&child).await {
        return None;
    }
    canonical_child_path_under_root(dir, &child).await.ok()
}

async fn safe_new_trajectory_file_in_dir(dir: &Path, chat_id: &str) -> Result<PathBuf, String> {
    validate_trajectory_id(chat_id).map_err(|e| e.message)?;
    ensure_real_dir_tree(dir).await?;
    canonical_child_path_under_root(dir, &dir.join(format!("{}.json", chat_id))).await
}

fn cursor_precedes_item(item: (&str, &str), cursor: (&str, &str)) -> bool {
    item < cursor
}

pub async fn list_trajectories_page(
    app: AppState,
    limit: usize,
    cursor: Option<String>,
    displayable_only: bool,
) -> Result<PaginatedTrajectories, String> {
    list_trajectories_page_for(
        app,
        limit.min(200),
        cursor,
        displayable_only,
        trajectory_index::TrajectoryIndexListingCaller::ChatApi,
    )
    .await
}

async fn overlay_live_trajectories(
    app: &AppState,
    rows: &mut Vec<TrajectoryMeta>,
    include_new: bool,
    displayable_only: bool,
    allows_id: &impl Fn(&str) -> bool,
) -> usize {
    let sessions = app
        .chat
        .sessions
        .read()
        .await
        .iter()
        .filter(|(id, _)| allows_id(id))
        .map(|(_, session)| session.clone())
        .collect::<Vec<_>>();
    let mut added = 0;
    for session in sessions {
        let session = session.lock().await;
        if session.closed
            || !allows_id(&session.chat_id)
            || session.thread.buddy_meta.is_some()
            || is_internal_trace_link_type(session.thread.link_type.as_deref())
        {
            continue;
        }
        if displayable_only
            && (session.thread.task_meta.is_some()
                || matches!(
                    session.thread.mode.as_str(),
                    "task_agent" | "task_planner" | "buddy"
                )
                || ((session.thread.parent_id.is_some() || session.thread.link_type.is_some())
                    && !trajectory_list_main_link_type(session.thread.link_type.as_deref())))
        {
            continue;
        }
        let source = TrajectorySourceIdentity::from_session(&session);
        if let Some(row) = rows
            .iter_mut()
            .find(|row| row.id == session.chat_id && row.source == source)
        {
            row.title = trajectory_meta_title(&session.thread.title);
            row.message_count = session.messages.len();
            row.authors.clone_from(&session.authors);
            row.model.clone_from(&session.thread.model);
            row.mode.clone_from(&session.thread.mode);
            row.persistence_pending = Some(session.trajectory_dirty);
            continue;
        }
        if !include_new
            || session.messages.is_empty()
            || rows.iter().any(|row| row.id == session.chat_id)
        {
            continue;
        }
        let (task_id, task_role, agent_id, card_id) =
            task_context_from_task_meta(session.thread.task_meta.as_ref());
        rows.push(TrajectoryMeta {
            persistence_pending: Some(session.trajectory_dirty),
            id: session.chat_id.clone(),
            title: trajectory_meta_title(&session.thread.title),
            created_at: session.created_at.clone(),
            updated_at: session.created_at.clone(),
            model: session.thread.model.clone(),
            mode: session.thread.mode.clone(),
            message_count: session.messages.len(),
            authors: session.authors.clone(),
            parent_id: session.thread.parent_id.clone(),
            link_type: session.thread.link_type.clone(),
            task_id,
            task_role,
            agent_id,
            card_id,
            session_state: Some(session.runtime.state.to_string()),
            root_chat_id: session.thread.root_chat_id.clone(),
            worktree: session.thread.worktree.clone(),
            total_lines_added: 0,
            total_lines_removed: 0,
            tasks_total: 0,
            tasks_done: 0,
            tasks_failed: 0,
            total_prompt_tokens: 0,
            total_completion_tokens: 0,
            total_tokens: 0,
            total_cache_read_tokens: 0,
            total_cache_creation_tokens: 0,
            total_cost_usd: None,
            alias: None,
            source,
        });
        added += 1;
    }
    rows.sort_by(|left, right| {
        right
            .updated_at
            .cmp(&left.updated_at)
            .then_with(|| right.id.cmp(&left.id))
    });
    added
}

pub async fn list_trajectories_page_for(
    app: AppState,
    limit: usize,
    cursor: Option<String>,
    displayable_only: bool,
    caller: trajectory_index::TrajectoryIndexListingCaller,
) -> Result<PaginatedTrajectories, String> {
    list_trajectories_page_for_with_filter(app, limit, cursor, displayable_only, caller, |_| true)
        .await
}

pub async fn list_trajectories_page_for_with_filter(
    app: AppState,
    limit: usize,
    cursor: Option<String>,
    displayable_only: bool,
    caller: trajectory_index::TrajectoryIndexListingCaller,
    allows_id: impl Fn(&str) -> bool,
) -> Result<PaginatedTrajectories, String> {
    let gcx = app.gcx.clone();
    let limit = limit.max(1);
    let cursor_filter = match cursor.as_deref() {
        Some(cursor) => {
            Some(decode_cursor(cursor).ok_or_else(|| "Invalid cursor format".to_string())?)
        }
        None => None,
    };

    let task_roots = get_all_task_roots(gcx.clone()).await;
    let mut candidates =
        collect_trajectory_list_candidates(&gcx, displayable_only, caller, &allows_id).await;
    let total_count = candidates.len();
    if let Some((updated_at, id)) = &cursor_filter {
        candidates.retain(|candidate| {
            cursor_precedes_item((&candidate.updated_at, &candidate.id), (updated_at, id))
        });
    }
    candidates.sort_by(|a, b| match b.updated_at.cmp(&a.updated_at) {
        std::cmp::Ordering::Equal => b.id.cmp(&a.id),
        other => other,
    });
    let roots: std::collections::HashMap<String, PathBuf> = candidates
        .iter()
        .filter_map(|candidate| {
            trajectory_project_root(&candidate.path)
                .map(|root| (candidate.id.clone(), root))
        })
        .collect();

    let (mut items, has_more) =
        hydrate_trajectory_list_page(app.clone(), candidates, limit, &task_roots).await;
    enrich_with_session_state(app.clone(), &mut items).await;

    let next_cursor = if has_more {
        items
            .last()
            .map(|last| encode_cursor(&last.updated_at, &last.id))
    } else {
        None
    };

    let live_added = overlay_live_trajectories(
        &app,
        &mut items,
        cursor_filter.is_none(),
        displayable_only,
        &allows_id,
    )
    .await;
    let total_count = total_count.saturating_add(live_added);
    attach_aliases(&app, &mut items, &roots).await;

    Ok(PaginatedTrajectories {
        items,
        next_cursor,
        has_more,
        total_count,
    })
}

/// Each listed chat's alias from the registry of the project it belongs to, assigned once on
/// first listing. A registry that cannot be read leaves the aliases out; the list stays whole.
async fn attach_aliases(
    app: &AppState,
    items: &mut [TrajectoryMeta],
    roots: &std::collections::HashMap<String, PathBuf>,
) {
    let mut by_root: std::collections::BTreeMap<PathBuf, Vec<String>> = Default::default();
    for item in items.iter() {
        let root = match roots.get(&item.id) {
            Some(root) => Some(root.clone()),
            None => {
                let live = app.chat.sessions.read().await.get(&item.id).cloned();
                match live {
                    Some(live) => crate::coordination::scope::session_source_root(&*live.lock().await),
                    None => None,
                }
            }
        };
        if let Some(root) = root {
            by_root.entry(root).or_default().push(item.id.clone());
        }
    }
    for (root, ids) in by_root {
        match crate::chat::alias::aliases_for(&root, &ids).await {
            Ok(aliases) => {
                for item in items.iter_mut() {
                    if let Some(alias) = aliases.get(&item.id) {
                        item.alias = Some(alias.clone());
                    }
                }
            }
            Err(error) => warn!(%error, root = %root.display(), "chat aliases are unavailable for this list"),
        }
    }
}

pub async fn handle_v1_trajectories_list(
    State(app): State<AppState>,
    axum::extract::Query(params): axum::extract::Query<TrajectoriesListQuery>,
) -> Result<Response<Body>, ScratchError> {
    let response = list_trajectories_page(
        app,
        params.limit.unwrap_or(50),
        params.cursor,
        params.displayable_only.unwrap_or(false),
    )
    .await
    .map_err(|e| ScratchError::new(StatusCode::BAD_REQUEST, e))?;

    let json = serde_json::to_string(&response).map_err(|e| {
        ScratchError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Serialization error: {}", e),
        )
    })?;
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/json")
        .body(Body::from(json))
        .unwrap())
}

pub async fn list_all_trajectories_meta(
    app: AppState,
    displayable_only: bool,
) -> Result<Vec<TrajectoryMeta>, String> {
    let gcx = app.gcx.clone();
    let mut result: Vec<TrajectoryMeta> = Vec::new();
    let mut seen_ids = std::collections::HashSet::new();
    let task_roots = get_all_task_roots(gcx.clone()).await;

    for trajectories_dir in list_trajectory_dirs(&gcx).await {
        let entries = match list_trajectory_entries_for_listing(
            &app,
            &trajectories_dir,
            displayable_only,
            trajectory_index::TrajectoryIndexListingCaller::AllTrajectoriesMetadata,
        )
        .await
        {
            Ok(Some(entries)) => entries,
            Ok(None) => continue,
            Err(e) => {
                warn!(
                    "Failed to list trajectory index {:?}: {}",
                    trajectories_dir, e
                );
                continue;
            }
        };
        for entry in entries.iter() {
            if matches!(entry.source, trajectory_index::TrajectoryIndexSource::Buddy) {
                continue;
            }
            if displayable_only && !entry.displayable_chat {
                continue;
            }
            if seen_ids.insert(entry.id.clone()) {
                let mut meta = trajectory_index::meta_from_entry(entry);
                if let Some(worktree) = meta.worktree.clone() {
                    meta.worktree =
                        validate_loaded_worktree_strict(app.clone(), &meta.id, worktree).await;
                }
                apply_task_trajectory_context(
                    &trajectory_index::trajectory_file_path_for_entry(&trajectories_dir, entry),
                    &task_roots,
                    &mut meta,
                );
                result.push(meta);
            }
        }
    }

    enrich_with_session_state(app, &mut result).await;
    result.sort_by(|a, b| match b.updated_at.cmp(&a.updated_at) {
        std::cmp::Ordering::Equal => b.id.cmp(&a.id),
        other => other,
    });

    Ok(result)
}

pub async fn handle_v1_trajectories_all(
    State(app): State<AppState>,
    axum::extract::Query(params): axum::extract::Query<TrajectoriesAllQuery>,
) -> Result<Response<Body>, ScratchError> {
    let result = list_all_trajectories_meta(app, params.displayable_only)
        .await
        .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/json")
        .body(Body::from(serde_json::to_string(&result).unwrap()))
        .unwrap())
}

async fn enrich_with_session_state(app: AppState, trajectories: &mut Vec<TrajectoryMeta>) {
    let session_arcs: Vec<(usize, Arc<AMutex<ChatSession>>)> = {
        let sessions = app.chat.sessions.read().await;
        trajectories
            .iter()
            .enumerate()
            .filter_map(|(idx, traj)| sessions.get(&traj.id).map(|arc| (idx, arc.clone())))
            .collect()
    };

    for (idx, session_arc) in session_arcs {
        let session = session_arc.lock().await;
        if !trajectories[idx].source.matches_session(&session) {
            continue;
        }
        trajectories[idx].session_state = Some(session.runtime.state.to_string());
        trajectories[idx].authors.clone_from(&session.authors);
        if trajectories[idx].worktree.is_none() {
            trajectories[idx].worktree = session.thread.worktree.clone();
        }
    }
}

#[derive(Debug, Deserialize, Default)]
pub struct TrajectoryGetQuery {
    #[serde(default)]
    pub metadata_only: bool,
}

fn trajectory_navigation_metadata(
    json: &serde_json::Value,
) -> Result<serde_json::Value, ScratchError> {
    let object = json.as_object().ok_or_else(|| {
        ScratchError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Trajectory is not a JSON object".to_string(),
        )
    })?;
    let mut out = serde_json::Map::new();
    for key in [
        "id",
        "title",
        "model",
        "mode",
        "parent_id",
        "link_type",
        "root_chat_id",
    ] {
        if let Some(value) = object.get(key).and_then(|value| value.as_str()) {
            out.insert(key.to_string(), json!(value));
        }
    }
    if let Some(value) = object.get("task_meta").filter(|value| !value.is_null()) {
        let task_meta = serde_json::from_value::<TaskMeta>(value.clone()).map_err(|_| {
            ScratchError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Trajectory task_meta is malformed".to_string(),
            )
        })?;
        out.insert("task_meta".to_string(), json!(task_meta));
    }
    Ok(serde_json::Value::Object(out))
}

pub async fn handle_v1_trajectories_get(
    State(app): State<AppState>,
    AxumPath(id): AxumPath<String>,
    axum::extract::Query(params): axum::extract::Query<TrajectoryGetQuery>,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    validate_trajectory_id(&id)?;
    let candidate = find_trajectory_or_buddy_file(gcx, &id)
        .await
        .ok_or_else(|| {
            ScratchError::new(StatusCode::NOT_FOUND, "Trajectory not found".to_string())
        })?;
    let content = if params.metadata_only {
        trajectory_navigation_metadata(&candidate.json)?.to_string()
    } else {
        candidate.content
    };
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/json")
        .body(Body::from(content))
        .unwrap())
}
pub async fn handle_v1_trajectory_path(
    State(app): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    let sessions = app.chat.sessions.clone();
    validate_trajectory_id(&id)?;
    let path = find_trajectory_path_for_active_chat(gcx, &sessions, &id)
        .await
        .ok_or_else(|| {
            ScratchError::new(StatusCode::NOT_FOUND, "Trajectory not found".to_string())
        })?;
    let body = serde_json::json!({ "path": path.to_string_lossy() });
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap())
}

pub async fn handle_v1_trajectories_save(
    State(app): State<AppState>,
    AxumPath(id): AxumPath<String>,
    body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    validate_trajectory_id(&id)?;
    let data: TrajectoryData = serde_json::from_slice(&body_bytes)
        .map_err(|e| ScratchError::new(StatusCode::BAD_REQUEST, format!("Invalid JSON: {}", e)))?;
    let now = chrono::Utc::now().to_rfc3339();
    let mut data = data;
    data.extra.remove(OBSOLETE_INSTANT_PROMPT_RECEIPTS_KEY);
    data.updated_at = now.clone();
    if data.created_at.is_empty() {
        data.created_at = now.clone();
    }
    if data.id != id {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            "ID mismatch".to_string(),
        ));
    }
    let emits_generic_event = data
        .extra
        .get("buddy_meta")
        .map_or(true, |value| value.is_null());
    let file_path = resolve_trajectory_data_save_path(gcx.clone(), &id, &data)
        .await
        .map_err(|e| {
            let status = if is_trajectory_id_mismatch_error(&e) {
                StatusCode::CONFLICT
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            ScratchError::new(status, e)
        })?;
    let is_title_generated = data
        .extra
        .get("isTitleGenerated")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let should_generate_title =
        is_placeholder_title(&data.title) && !is_title_generated && !data.messages.is_empty();
    let worktree = if let Some(candidate) = sanitize_worktree_extra(&mut data.extra) {
        match validate_loaded_worktree_strict(app.clone(), &id, candidate).await {
            Some(validated) => {
                data.extra.insert(
                    "worktree".to_string(),
                    serde_json::to_value(&validated).unwrap_or_default(),
                );
                Some(validated)
            }
            None => {
                data.extra.remove("worktree");
                None
            }
        }
    } else {
        None
    };
    let source = TrajectorySourceIdentity::from_extra(&data.extra).map_err(|e| {
        ScratchError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Invalid trajectory source for watcher suppression: {}", e),
        )
    })?;
    let new_owner = match app.chat.sessions.committed_session(&id) {
        Some(live) => {
            let session = live.lock().await;
            if source.matches_session(&session) {
                session.thread.created_by.clone()
            } else {
                super::session_runtime::new_chat_owner()
            }
        }
        None => super::session_runtime::new_chat_owner(),
    };
    let board_guard =
        crate::tasks::custody::lock_task_planner_trajectory(gcx.clone(), &file_path).await?;
    if let Some((task_id, guard)) = &board_guard {
        let board = crate::tasks::storage::load_board_locked(gcx.clone(), task_id, guard)
            .await
            .map_err(|e| ScratchError::new(StatusCode::CONFLICT, e))?;
        if board.owner_chat_id.as_deref() == Some(id.as_str()) {
            let value = serde_json::to_value(&data)
                .map_err(|e| ScratchError::new(StatusCode::BAD_REQUEST, e.to_string()))?;
            if !crate::tasks::custody::is_saved_planner_identity(&value, task_id, &id, false)
                || parse_stored_messages(value["messages"].clone()).is_err()
            {
                return Err(ScratchError::new(
                    StatusCode::CONFLICT,
                    "A generic save cannot invalidate the current board owner's planner trajectory"
                        .into(),
                ));
            }
        }
    }
    let is_new = super::trajectory_archive::with_trajectory_mutation_lock(async {
        let previous = read_existing_trajectory_object(&file_path, &id)
            .await
            .map_err(|e| ScratchError::new(StatusCode::CONFLICT, e))?;
        preserve_chat_owner(&mut data.extra, &id, previous.as_ref(), new_owner.as_ref());
        super::author::sanitize_save(&mut data, previous.as_ref());
        atomic_write_json(&file_path, &data, source)
            .await
            .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e))?;
        Ok::<_, ScratchError>(previous.is_none())
    })
    .await?;
    drop(board_guard);
    if !is_internal_trace_link_type(data.extra.get("link_type").and_then(|value| value.as_str())) {
        let source_hint = Some(
            TrajectorySourceIdentity::from_extra(&data.extra).map_err(|e| {
                ScratchError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Invalid trajectory source for index update: {}", e),
                )
            })?,
        );
        if let Some(dir) = index_dir_for_trajectory_file(gcx.clone(), &file_path).await {
            trajectory_index::upsert_trajectory_index_entry_from_owned_value_with_rollout(
                &app.chat.trajectory_index_coordinator,
                &dir,
                &file_path,
                serde_json::to_value(&data).map_err(|e| {
                    ScratchError::new(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("Failed to serialize trajectory for index update: {}", e),
                    )
                })?,
                source_hint,
            )
            .await
            .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e))?;
        }
    }
    let parent_id = data
        .extra
        .get("parent_id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let link_type = data
        .extra
        .get("link_type")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let effective_root = data
        .extra
        .get("root_chat_id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| id.clone());
    let sessions = app.chat.sessions.clone();
    let source = TrajectorySourceIdentity::from_extra(&data.extra).map_err(|e| {
        ScratchError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Invalid trajectory source for session enrichment: {}", e),
        )
    })?;
    let (session_state, session_error, session_worktree) =
        get_session_runtime_for_trajectory_source(&sessions, &id, &source).await;
    let (total_lines_added, total_lines_removed) =
        calculate_line_changes_from_messages(&data.messages);
    let (tasks_total, tasks_done, tasks_failed) =
        goal_task_progress_from_data(data.extra.get("goal"))
            .unwrap_or_else(|| calculate_task_progress_from_messages(&data.messages));
    let token_totals = calculate_token_totals_from_messages(&data.messages);
    let (task_id, task_role, agent_id, card_id) = data
        .extra
        .get("task_meta")
        .and_then(|value| serde_json::from_value::<super::types::TaskMeta>(value.clone()).ok())
        .map(|meta| task_context_from_task_meta(Some(&meta)))
        .unwrap_or((None, None, None, None));
    if emits_generic_event {
        let event = TrajectoryEvent {
            persistence_pending: None,
            event_type: if is_new {
                "created".to_string()
            } else {
                "updated".to_string()
            },
            id: id.clone(),
            updated_at: Some(data.updated_at.clone()),
            title: Some(trajectory_meta_title(&data.title)),
            is_title_generated: Some(is_title_generated),
            session_state: Some(session_state),
            error: session_error,
            message_count: Some(data.messages.len()),
            authors: Some(super::author::saved_authors(&data.messages)),
            parent_id,
            link_type,
            root_chat_id: Some(effective_root),
            task_id,
            task_role,
            agent_id,
            card_id,
            model: Some(data.model.clone()),
            mode: Some(data.mode.clone()),
            worktree: worktree.or(session_worktree),
            total_lines_added: Some(total_lines_added),
            total_lines_removed: Some(total_lines_removed),
            tasks_total: Some(tasks_total),
            tasks_done: Some(tasks_done),
            tasks_failed: Some(tasks_failed),
            total_prompt_tokens: Some(token_totals.prompt_tokens),
            total_completion_tokens: Some(token_totals.completion_tokens),
            total_tokens: Some(token_totals.total_tokens),
            total_cache_read_tokens: Some(token_totals.cache_read_tokens),
            total_cache_creation_tokens: Some(token_totals.cache_creation_tokens),
            total_cost_usd: token_totals.cost_usd,
        };
        let _ = app.chat.trajectory_events_tx.send(event);
    }
    if should_generate_title {
        let source = TrajectorySourceIdentity::from_extra(&data.extra).map_err(|e| {
            ScratchError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Invalid trajectory source for title generation: {}", e),
            )
        })?;
        spawn_title_generation_task(
            gcx.clone(),
            id.clone(),
            data.messages.clone(),
            file_path.clone(),
            source,
        );
    }
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/json")
        .body(Body::from(r#"{"status":"ok"}"#))
        .unwrap())
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TrajectoryRemovalMode {
    #[default]
    Legacy,
    KeepWork,
}

#[derive(Deserialize)]
pub struct TrajectoryRemovalQuery {
    #[serde(default)]
    mode: TrajectoryRemovalMode,
}

pub async fn handle_v1_trajectories_remove(
    State(app): State<AppState>,
    AxumPath(id): AxumPath<String>,
    axum::extract::Query(query): axum::extract::Query<TrajectoryRemovalQuery>,
) -> Result<Response<Body>, ScratchError> {
    match query.mode {
        TrajectoryRemovalMode::Legacy => {
            handle_v1_trajectories_delete(State(app), AxumPath(id)).await
        }
        TrajectoryRemovalMode::KeepWork => {
            validate_trajectory_id(&id)?;
            let sessions = &app.chat.sessions;
            let reservation = super::session_runtime::reserve_for_delete(sessions, &id)
                .ok_or_else(|| {
                    ScratchError::new(
                        StatusCode::CONFLICT,
                        "Trajectory deletion is in progress".into(),
                    )
                })?;
            let transition = super::session_runtime::prepare_keep_work_removal(&app, &id)
                .await
                .map_err(|error| ScratchError::new(StatusCode::CONFLICT, error))?;
            let guard = Arc::new((reservation, transition));
            let result = delete_trajectory_checked(&app, &id, None, Some(guard), None)
                .await
                .map_err(|(error, _)| error)?;
            Ok(Response::builder()
                .status(StatusCode::OK)
                .header("Content-Type", "application/json")
                .body(Body::from(json!({"status":"ok", "retained_work_id":result.retained_goal.as_ref().map(ToString::to_string), "retained_goal":result.retained_goal, "remaining_copy":result.remaining_copy}).to_string()))
                .unwrap())
        }
    }
}

pub async fn handle_v1_trajectories_delete(
    State(app): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Result<Response<Body>, ScratchError> {
    delete_trajectory(&app, &id).await?;
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/json")
        .body(Body::from(r#"{"status":"ok"}"#))
        .unwrap())
}

/// Deletes a saved trajectory, its Python workspace and its index entry; true when another
/// copy of the trajectory (for example in a task directory) remains and was announced instead.
pub async fn delete_trajectory(app: &AppState, id: &str) -> Result<bool, ScratchError> {
    let _reservation = super::session_runtime::reserve_for_delete(&app.chat.sessions, id)
        .ok_or_else(|| {
            ScratchError::new(
                StatusCode::CONFLICT,
                "Trajectory deletion is in progress".into(),
            )
        })?;
    delete_trajectory_checked(app, id, None, None, None)
        .await
        .map(|result| result.remaining_copy)
        .map_err(|(error, _)| error)
}

/// `delete_trajectory` bound to the file a delete checked: nothing is deleted unless the file is
/// still exactly the one `pin` saw, and the file is checked again before it is unlinked. An error
/// says with its flag whether the Python workspace was already deleted, at least in part.
pub async fn delete_trajectory_at(
    app: &AppState,
    id: &str,
    pin: &TrajectoryDiskPin,
    idle: fn(&ChatSession) -> bool,
) -> Result<bool, (ScratchError, bool)> {
    delete_trajectory_checked(app, id, Some(pin), None, Some(idle))
        .await
        .map(|result| result.remaining_copy)
}

struct TrajectoryRemoval {
    remaining_copy: bool,
    retained_goal: Option<refact_work_core::WorkKey>,
}

type KeepWorkGuard = Arc<(
    super::session_runtime::DeleteReservation,
    crate::tool_jobs::ScopeChangeGuard,
)>;

async fn delete_trajectory_checked(
    app: &AppState,
    id: &str,
    pin: Option<&TrajectoryDiskPin>,
    keep_work_guard: Option<KeepWorkGuard>,
    checked_idle: Option<fn(&ChatSession) -> bool>,
) -> Result<TrajectoryRemoval, (ScratchError, bool)> {
    let keep_work = keep_work_guard.is_some();
    let id = id.to_string();
    let gcx = app.gcx.clone();
    validate_trajectory_id(&id).map_err(|e| (e, false))?;
    let live = app.chat.sessions.read().await.get(&id).cloned();
    let bound_path = if let Some(live) = &live {
        live.lock()
            .await
            .persistence_binding
            .as_ref()
            .map(|binding| binding.0.clone())
    } else {
        None
    };
    let candidate = if let Some(path) = pin
        .and_then(TrajectoryDiskPin::path)
        .map(Path::to_path_buf)
        .or_else(|| bound_path.clone())
    {
        if !trajectory_source_path_is_allowed(gcx.clone(), &path).await {
            return Err((
                ScratchError::new(
                    StatusCode::CONFLICT,
                    "Trajectory backing is unavailable".into(),
                ),
                false,
            ));
        }
        read_valid_trajectory_candidate(path, &id).await
    } else {
        find_trajectory_file(gcx.clone(), &id).await
    }
    .ok_or_else(|| {
        (
            ScratchError::new(StatusCode::NOT_FOUND, "Trajectory not found".to_string()),
            false,
        )
    })?;
    let file_path = candidate.path.clone();
    let custody_conflict = || {
        (ScratchError::new(StatusCode::CONFLICT,
        "This chat controls durable goal work. Keep the chat until custody can be released or transferred.".into()), false)
    };
    let custody_guard = if let Some(root) =
        crate::coordination::scope::restored_source_root(app, &file_path).await
    {
        let guard = super::goal_retention::wait_custody_lifecycle(&file_path)
            .await
            .map_err(|error| (ScratchError::new(StatusCode::CONFLICT, error), false))?;
        let custody = super::goal_retention::controller_custody(&root, &id)
            .await
            .map_err(|error| {
                warn!(chat_id = %id, %error, "Could not check goal custody before removal");
                (
                    ScratchError::new(
                        StatusCode::CONFLICT,
                        "Goal custody is unavailable; the chat was not removed".into(),
                    ),
                    false,
                )
            })?;
        if custody.is_some() {
            return Err(custody_conflict());
        }
        Some(Arc::new(guard))
    } else {
        None
    };
    let observed = trajectory_disk_pin_at(Some(file_path.clone())).await;
    let expected = pin.unwrap_or(&observed);
    let live_matches = if let Some(live) = &live {
        let session = live.lock().await;
        bound_path.as_ref().map_or_else(
            || {
                TrajectorySourceIdentity::from_json(&candidate.json)
                    .is_ok_and(|source| source.matches_session_for_delete(&session))
            },
            |path| path == &file_path,
        )
    } else {
        false
    };
    if let Some(live) = live.as_ref().filter(|_| live_matches) {
        let session = live.lock().await;
        if session.project_goal_custody.is_some() {
            return Err(custody_conflict());
        }
        if session.has_runner_lease()
            || session.native_commands_in_flight.load(Ordering::Acquire) != 0
        {
            return Err((
                ScratchError::new(
                    StatusCode::CONFLICT,
                    "Trajectory has an active owner operation".into(),
                ),
                false,
            ));
        }
    }
    let unchanged = |path: &Path, pin: &TrajectoryDiskPin| {
        let path = path.to_path_buf();
        let pin = pin.clone();
        async move {
            pin.path.as_deref() == Some(path.as_path())
                && trajectory_file_stamp(&path).await == pin.stamp
        }
    };
    let retention = if keep_work {
        let has_pending_work = [
            "pending_questions",
            "pending_browser_decision",
            "pending_deliveries",
            "wake_up_at",
            "waiting_for_card_ids",
        ]
        .iter()
        .any(|key| {
            candidate.json.get(key).is_some_and(|value| {
                !value.is_null() && !value.as_array().is_some_and(Vec::is_empty)
            })
        });
        if has_pending_work {
            return Err((
                ScratchError::new(
                    StatusCode::CONFLICT,
                    "Resolve pending chat questions, deliveries, or waits before removing the chat"
                        .into(),
                ),
                false,
            ));
        }
        let malformed_goal = candidate
            .json
            .get("goal")
            .filter(|value| !value.is_null())
            .is_some_and(|value| serde_json::from_value::<GoalSnapshot>(value.clone()).is_err());
        let malformed_ledger = candidate
            .json
            .get("goal_ledger")
            .filter(|value| !value.is_null())
            .is_some_and(|value| {
                serde_json::from_value::<Vec<GoalLedgerEntry>>(value.clone()).is_err()
            });
        if malformed_goal || malformed_ledger {
            return Err((
                ScratchError::new(
                    StatusCode::CONFLICT,
                    "The saved goal or ledger is unreadable; nothing was removed".into(),
                ),
                false,
            ));
        }
        let saved = load_trajectory_candidate_with_delivery_view(gcx.clone(), &id, candidate, true)
            .await
            .ok_or_else(|| {
                (
                    ScratchError::new(
                        StatusCode::CONFLICT,
                        "The saved chat is not readable; nothing was removed".into(),
                    ),
                    false,
                )
            })?;
        let source_pin = saved.source_pin;
        let checkpoint = super::goal_retention::prepare(app, saved)
            .await
            .map_err(|reason| (ScratchError::new(StatusCode::CONFLICT, reason), false))?;
        Some((source_pin, checkpoint))
    } else {
        None
    };
    let board_guard =
        crate::tasks::custody::lock_planner_trajectory_deletion(gcx.clone(), &file_path, &id)
            .await
            .map_err(|error| (error, false))?;
    super::trajectory_archive::with_trajectory_mutation_lock(async {
        if expected.stamp.is_none() || !unchanged(&file_path, expected).await {
            return Err(ScratchError::new(
                StatusCode::CONFLICT,
                "its file changed on disk since it was checked; nothing was deleted".into(),
            ));
        }
        Ok(())
    })
    .await
    .map_err(|error| (error, false))?;
    let live = if keep_work {
        drop(live);
        super::session_runtime::close_for_keep_work_removal(app, &id)
            .await
            .map_err(|error| (ScratchError::new(StatusCode::CONFLICT, error), false))?;
        None
    } else if let Some(idle) = checked_idle {
        let sessions = &app.chat.sessions;
        if let Some(live) = live {
            if !live_matches
                || !super::session_runtime::close_idle_session_now(
                    app.clone(),
                    sessions,
                    &id,
                    live,
                    idle,
                )
                .await
            {
                return Err((ScratchError::new(StatusCode::CONFLICT,
                    "it could not be closed in the engine (busy, or open in a viewer or a task); close it first".into()), false));
            }
        }
        if sessions.read().await.contains_key(&id) {
            return Err((
                ScratchError::new(StatusCode::CONFLICT, "it was opened again".into()),
                false,
            ));
        }
        None
    } else {
        live
    };
    if live.is_none() || live_matches {
        app.python_tool.registry.drop_chat(&id).await;
    }
    if !keep_work {
        crate::python_tool::workspace::delete_for_trajectory_guarded(&file_path, custody_guard.clone())
        .await
        .map_err(|e| {
            let message = match pin {
                Some(_) => format!("its Python workspace could not be deleted completely ({e}), so it may be partly deleted; the chat's file was kept"),
                None => e,
            };
            (ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, message), pin.is_some())
        })?;
    }
    if let Some(pin) = pin {
        #[cfg(any(test, feature = "test-support"))]
        {
            let hook = test_workspace_deleted_hooks().lock().unwrap().remove(&id);
            if let Some((deleted, release)) = hook {
                deleted.notify_one();
                release.notified().await;
            }
        }
        if !unchanged(&file_path, pin).await {
            return Err((
                ScratchError::new(
                    StatusCode::CONFLICT,
                    "its Python workspace was deleted, but its file changed on disk meanwhile, so the file was kept".into(),
                ),
                true,
            ));
        }
    }
    let (backing, retained_goal) = super::trajectory_archive::with_trajectory_mutation_lock(async {
        let backing = Arc::new(lock_trajectory_backing(&file_path).await.map_err(|error| (
            ScratchError::new(StatusCode::CONFLICT, error), !keep_work
        ))?);
        if !unchanged(&file_path, expected).await {
            return Err((ScratchError::new(StatusCode::CONFLICT,
                "Its file changed before deletion; the trajectory was kept".into()), !keep_work));
        }
        let mut retained_goal = None;
        if let Some((source_pin, checkpoint)) = retention {
            let path = file_path.clone();
            let current = tokio::task::spawn_blocking(move || super::persistence::file_pin(&path))
                .await.ok().and_then(Result::ok);
            if current != Some(source_pin) {
                return Err((ScratchError::new(StatusCode::CONFLICT, "The saved chat changed before retention; nothing was removed".into()), false));
            }
            if let Some((root, key, goal)) = checkpoint {
                super::goal_retention::retain(&root, &key, &id, goal, keep_work_guard.clone())
                    .await
                    .map_err(|reason| (ScratchError::new(StatusCode::CONFLICT, reason), false))?;
                retained_goal = Some(key);
            }
        }
        if let Some(guard) = &board_guard {
            crate::tasks::custody::revoke_recovery_target(guard.dir(), &id)
                .await
                .map_err(|e| (ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e), true))?;
        }
        let unlink_path = file_path.clone();
        let unlink_guards = (custody_guard.clone(), backing.clone());
        tokio::task::spawn_blocking(move || {
            let _guards = unlink_guards;
            std::fs::remove_file(unlink_path)
        }).await.map_err(std::io::Error::other).and_then(|result| result).map_err(|e| {
            (
                ScratchError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    if keep_work { format!("The trajectory file was kept: {e}") }
                    else { format!("its Python workspace was deleted, but the trajectory file was not: {e}") },
                ),
                !keep_work,
            )
        })?;
        Ok((backing, retained_goal))
    }).await?;
    drop(board_guard);
    if let Err(error) = super::history_revisions::delete_all(&file_path).await {
        warn!(chat_id = %id, %error, "deleted chat left history revisions behind");
    }
    if let Some(live) = live.as_ref().filter(|_| live_matches) {
        {
            let mut session = live.lock().await;
            if let Some(source) = session.persistence_source.take() {
                app.chat.sessions.3.unbind(&source);
            }
            session.abort_stream();
            session.close_event_channel();
        }
        let mut sessions = app.chat.sessions.write().await;
        if sessions
            .get(&id)
            .is_some_and(|current| Arc::ptr_eq(current, live))
        {
            sessions.remove(&id);
        }
    }
    drop(backing);
    if let Some(dir) = index_dir_for_trajectory_file(gcx.clone(), &file_path).await {
        if let Err(e) = trajectory_index::remove_trajectory_index_entry_with_rollout(
            &app.chat.trajectory_index_coordinator,
            &dir,
            &id,
        )
        .await
        {
            warn!(
                "Failed to remove trajectory {} from index {:?}: {}",
                id, dir, e
            );
        }
    }

    let sessions = app.chat.sessions.clone();
    let fallback = match find_trajectory_file(gcx.clone(), &id).await {
        Some(candidate) => load_trajectory_candidate(gcx.clone(), &id, candidate).await,
        None => None,
    };
    let remaining_copy = fallback.is_some();
    let event = if let Some(mut fallback) = fallback {
        if fallback.transition_identity_repaired {
            apply_mode_defaults_to_thread(
                gcx.clone(),
                &mut fallback.thread,
                fallback.auto_approve_editing_tools_present,
                fallback.auto_approve_dangerous_commands_present,
            )
            .await;
            match persist_loaded_trajectory_repair_raw(gcx.clone(), &fallback.repair_patch()).await
            {
                Ok(updated_at) => fallback.updated_at = updated_at,
                Err(e) => warn!(
                    "Failed to persist repaired trajectory for {}: {}",
                    fallback.thread.id, e
                ),
            }
        }
        let task_roots = get_all_task_roots(gcx).await;
        let meta = loaded_trajectory_to_meta(&fallback, &task_roots);
        let (session_state, session_error, session_worktree) =
            get_session_runtime_for_trajectory_source(&sessions, &id, &meta.source).await;
        updated_trajectory_event_from_meta_with_worktree(
            meta,
            Some(fallback.thread.is_title_generated),
            session_state,
            session_error,
            session_worktree,
        )
    } else {
        deleted_trajectory_event(id.clone())
    };
    let _ = app.chat.trajectory_events_tx.send(event);
    Ok(TrajectoryRemoval {
        remaining_copy,
        retained_goal,
    })
}

pub async fn handle_v1_trajectories_subscribe(
    State(app): State<AppState>,
) -> Result<Response<Body>, ScratchError> {
    let rx = app.chat.trajectory_events_tx.subscribe();
    let stream = async_stream::stream! {
        let mut rx = rx;
        loop {
            match rx.recv().await {
                Ok(event) => {
                    match serde_json::to_string(&event) {
                        Ok(json) => yield Ok::<_, std::convert::Infallible>(format!("data: {}\n\n", json)),
                        Err(e) => {
                            tracing::error!("Failed to serialize trajectory SSE event: {}", e);
                            break;
                        }
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    };
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "text/event-stream")
        .header("Cache-Control", "no-cache")
        .header("Connection", "keep-alive")
        .body(Body::wrap_stream(stream))
        .unwrap())
}

#[cfg(test)]
mod tests {
    #[test]
    fn malformed_nested_report_remains_browsable_without_emptying_archive() {
        let raw = serde_json::json!([
            {"role":"user", "content":"ARCHIVED_LOAD_SENTINEL"},
            {"role":"compression_report", "content":"invalid boundary", "compression_report":{
                "kind":"reconstructed_history", "schema_version":1,
                "payload":{"messages":"not an array"}
            }}
        ]);
        let messages = super::parse_stored_messages(raw).unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(
            messages[0].content.content_text_only(),
            "ARCHIVED_LOAD_SENTINEL"
        );
        assert!(refact_core::active_context::active_context(&messages).is_err());
        assert!(super::parse_stored_messages(serde_json::json!([{"role":42}])).is_err());
    }

    use super::*;
    use crate::chat::diagnostics::{is_ui_only_message, make_ui_only_error_message};
    use crate::chat::perf_diagnostics::{self, MemoryPerfSink, PerfClock, PerfRecorder};
    use crate::chat::types::{
        ActiveCommandContext, ChatEvent, CompressionPhase, CompressionReason, EventEnvelope,
    };
    use refact_chat_api::{
        BuddyThreadMeta, ClaudeCodeIdentity, FrozenRequestPrefix, GoalBudget, GoalProgress,
        GoalStatus,
    };
    use serial_test::serial;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    fn normalized_test_path(path: &Path) -> PathBuf {
        crate::files_correction::canonicalize_normalized_path(path.to_path_buf())
    }

    struct TestPerfClock {
        now: AtomicU64,
    }

    impl TestPerfClock {
        fn new() -> Self {
            Self {
                now: AtomicU64::new(0),
            }
        }
    }

    impl PerfClock for TestPerfClock {
        fn now_us(&self) -> u64 {
            self.now.fetch_add(1, Ordering::SeqCst)
        }
    }

    fn install_perf_recorder() -> (
        perf_diagnostics::TestRecorderGuard,
        Arc<MemoryPerfSink>,
        Arc<PerfRecorder>,
    ) {
        let sink = Arc::new(MemoryPerfSink::new());
        let recorder = Arc::new(PerfRecorder::with_salt(
            Arc::new(TestPerfClock::new()),
            sink.clone(),
            [5; 32],
        ));
        (
            perf_diagnostics::install_test_recorder(recorder.clone()),
            sink,
            recorder,
        )
    }

    fn serial_test_guard() -> std::sync::MutexGuard<'static, ()> {
        perf_diagnostics::PERF_RECORDER_TEST_LOCK.lock().unwrap()
    }

    #[test]
    fn trajectory_commit_stale_completion_cannot_clear_newer_dirty_state() {
        let mut session = ChatSession::new("trajectory-commit-stale".to_string());

        session.increment_version();
        assert!(session.complete_trajectory_commit(1));
        assert_eq!(session.trajectory_committed_version, 1);
        assert!(!session.trajectory_dirty);

        session.increment_version();
        assert!(session.complete_trajectory_commit(2));
        assert_eq!(session.trajectory_committed_version, 2);
        assert!(!session.trajectory_dirty);

        session.increment_version();
        assert!(!session.complete_trajectory_commit(1));
        assert_eq!(session.trajectory_committed_version, 2);
        assert!(session.trajectory_dirty);
    }

    #[serial(trajectory_perf)]
    #[tokio::test]
    async fn different_session_writers_commit_independently() {
        let workspace = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(workspace.path()).await;
        let left = Arc::new(AMutex::new(ChatSession::new("writer-left".to_string())));
        let right = Arc::new(AMutex::new(ChatSession::new("writer-right".to_string())));
        left.lock()
            .await
            .add_message(ChatMessage::new("user".to_string(), "left".to_string()));
        right
            .lock()
            .await
            .add_message(ChatMessage::new("user".to_string(), "right".to_string()));

        tokio::join!(
            wait_live_writer_for_test(&app, &left),
            wait_live_writer_for_test(&app, &right)
        );
        assert_eq!(
            load_trajectory_for_chat(gcx.clone(), "writer-left")
                .await
                .unwrap()
                .messages[0]
                .content
                .content_text_only(),
            "left"
        );
        assert_eq!(
            load_trajectory_for_chat(gcx, "writer-right")
                .await
                .unwrap()
                .messages[0]
                .content
                .content_text_only(),
            "right"
        );
    }

    #[tokio::test]
    async fn internal_trace_saves_keep_terminal_memo_markers_and_messages() {
        let workspace = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(workspace.path()).await;
        let chat_id = "internal-memo-terminal";
        let mut snapshot = test_snapshot(
            chat_id,
            "Trace",
            vec![ChatMessage::new("user".into(), "original input".into())],
        );
        snapshot.link_type = Some(internal_trace_link_type("memo_extraction"));
        save_trajectory_snapshot(gcx.clone(), snapshot.clone())
            .await
            .unwrap();
        let path = find_normal_trajectory_path(gcx.clone(), chat_id)
            .await
            .unwrap();
        let mut first: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).await.unwrap()).unwrap();
        assert_eq!(first["memo_extracted"], true);
        assert_eq!(
            first["memo_extraction_skip_reason"],
            "skipped: internal trace"
        );
        first["memo_extracted"] = json!(false);
        first["local_annotation"] = json!("keep this metadata");
        fs::write(&path, serde_json::to_vec(&first).unwrap())
            .await
            .unwrap();

        snapshot.messages.push(ChatMessage::new(
            "assistant".into(),
            "completed helper response".into(),
        ));
        snapshot.version += 1;
        save_trajectory_snapshot(gcx, snapshot).await.unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).await.unwrap()).unwrap();
        assert_eq!(saved["memo_extracted"], true);
        assert_eq!(
            saved["memo_extraction_skip_reason"],
            "skipped: internal trace"
        );
        assert_eq!(saved["local_annotation"], "keep this metadata");
        assert_eq!(saved["messages"].as_array().unwrap().len(), 2);
        assert_eq!(saved["messages"][0]["content"], "original input");
        assert_eq!(saved["messages"][1]["content"], "completed helper response");
    }

    #[tokio::test]
    async fn snapshot_commit_retries_after_concurrent_memo_marker() {
        let workspace = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(workspace.path()).await;
        let chat_id = "snapshot-memo-race";
        let mut snapshot = test_snapshot(
            chat_id,
            "Conversation",
            vec![ChatMessage::new("user".into(), "before".into())],
        );
        save_trajectory_snapshot_inner(gcx.clone(), snapshot.clone())
            .await
            .unwrap();
        let path = find_normal_trajectory_path(gcx.clone(), chat_id)
            .await
            .unwrap();
        let prepared = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        test_snapshot_prepared_hooks()
            .lock()
            .unwrap()
            .insert(path.clone(), (prepared.clone(), release.clone()));
        snapshot
            .messages
            .push(ChatMessage::new("assistant".into(), "after".into()));
        let saving = tokio::spawn(save_trajectory_snapshot_inner(gcx, snapshot));
        tokio::time::timeout(Duration::from_secs(10), prepared.notified())
            .await
            .unwrap();
        crate::chat::trajectory_archive::with_trajectory_mutation_lock(async {
            let mut fresh: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).await.unwrap()).unwrap();
            fresh["memo_extracted"] = json!(true);
            fresh["memo_extraction_skip_reason"] = json!("concurrent completion");
            let tmp = unique_trajectory_tmp_path(&path);
            fs::write(&tmp, serde_json::to_vec_pretty(&fresh).unwrap())
                .await
                .unwrap();
            atomic_write_file(&tmp, &path).await.unwrap();
        })
        .await;
        release.notify_one();
        saving.await.unwrap().unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).await.unwrap()).unwrap();
        assert_eq!(saved["memo_extracted"], true);
        assert_eq!(
            saved["memo_extraction_skip_reason"],
            "concurrent completion"
        );
        assert_eq!(saved["messages"].as_array().unwrap().len(), 2);
        assert_eq!(trajectory_physical_writes_for_chat(chat_id), 2);
        let mut entries = fs::read_dir(path.parent().unwrap()).await.unwrap();
        while let Some(entry) = entries.next_entry().await.unwrap() {
            assert!(!entry.file_name().to_string_lossy().contains(".tmp."));
        }
    }

    #[tokio::test]
    async fn snapshot_serializes_while_global_mutation_lock_is_held() {
        let workspace = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(workspace.path()).await;
        let snapshot = test_snapshot("snapshot-global-throughput", "Conversation", Vec::new());
        save_trajectory_snapshot_inner(gcx.clone(), snapshot.clone())
            .await
            .unwrap();
        let path = find_normal_trajectory_path(gcx.clone(), &snapshot.chat_id)
            .await
            .unwrap();
        let prepared = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        test_snapshot_prepared_hooks()
            .lock()
            .unwrap()
            .insert(path.clone(), (prepared.clone(), release.clone()));
        let locked = Arc::new(Notify::new());
        let unlock = Arc::new(Notify::new());
        let holder = tokio::spawn({
            let locked = locked.clone();
            let unlock = unlock.clone();
            async move {
                crate::chat::trajectory_archive::with_trajectory_mutation_lock(async {
                    locked.notify_one();
                    unlock.notified().await;
                })
                .await
            }
        });
        locked.notified().await;
        let saving = tokio::spawn(save_trajectory_snapshot_inner(gcx, snapshot));
        let result = tokio::time::timeout(Duration::from_secs(10), prepared.notified()).await;
        unlock.notify_one();
        release.notify_one();
        holder.await.unwrap();
        result.unwrap();
        saving.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn snapshot_commit_conflicts_are_bounded_and_clean_temps() {
        let workspace = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(workspace.path()).await;
        let snapshot = test_snapshot("snapshot-conflict-limit", "Conversation", Vec::new());
        save_trajectory_snapshot_inner(gcx.clone(), snapshot.clone())
            .await
            .unwrap();
        let path = find_normal_trajectory_path(gcx.clone(), &snapshot.chat_id)
            .await
            .unwrap();
        let prepared = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        test_snapshot_prepared_hooks()
            .lock()
            .unwrap()
            .insert(path.clone(), (prepared.clone(), release.clone()));
        let saving = tokio::spawn(save_trajectory_snapshot_inner(gcx, snapshot));
        for attempt in 0..4 {
            tokio::time::timeout(Duration::from_secs(10), prepared.notified())
                .await
                .unwrap();
            crate::chat::trajectory_archive::with_trajectory_mutation_lock(async {
                let mut fresh: serde_json::Value =
                    serde_json::from_slice(&fs::read(&path).await.unwrap()).unwrap();
                fresh["concurrent_generation"] = json!(attempt);
                let tmp = unique_trajectory_tmp_path(&path);
                fs::write(&tmp, serde_json::to_vec_pretty(&fresh).unwrap())
                    .await
                    .unwrap();
                atomic_write_file(&tmp, &path).await.unwrap();
            })
            .await;
            if attempt < 3 {
                test_snapshot_prepared_hooks()
                    .lock()
                    .unwrap()
                    .insert(path.clone(), (prepared.clone(), release.clone()));
            }
            release.notify_one();
        }
        let error = saving.await.unwrap().unwrap_err();
        assert!(error.contains("all four snapshot commit attempts"));
        assert_eq!(
            trajectory_physical_writes_for_chat("snapshot-conflict-limit"),
            1
        );
        let mut entries = fs::read_dir(path.parent().unwrap()).await.unwrap();
        while let Some(entry) = entries.next_entry().await.unwrap() {
            assert!(!entry.file_name().to_string_lossy().contains(".tmp."));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn same_length_atomic_replacement_invalidates_metadata_cache() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("same-length.json");
        let before = br#"{"id":"same-length","memo_extracted":false}"#;
        let after = br#"{"id":"same-length","memo_extracted": true}"#;
        assert_eq!(before.len(), after.len());
        fs::write(&path, before).await.unwrap();
        cached_existing_trajectory_object(&path, "same-length")
            .await
            .unwrap();
        let old = trajectory_file_stamp(&path).await.unwrap();
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let tmp = unique_trajectory_tmp_path(&path);
        fs::write(&tmp, after).await.unwrap();
        std::fs::File::options()
            .write(true)
            .open(&tmp)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(modified))
            .unwrap();
        atomic_write_file(&tmp, &path).await.unwrap();
        let new = trajectory_file_stamp(&path).await.unwrap();
        assert_eq!(old.len, new.len);
        assert_eq!(old.modified_unix_nanos, new.modified_unix_nanos);
        assert_ne!(old.inode, new.inode);
        let metadata = cached_existing_trajectory_object(&path, "same-length")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(metadata["memo_extracted"], true);
    }

    #[tokio::test]
    async fn ordinary_trajectory_save_preserves_memo_completion_metadata() {
        let workspace = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(workspace.path()).await;
        let chat_id = "ordinary-memo-terminal";
        let mut snapshot = test_snapshot(
            chat_id,
            "Conversation",
            vec![ChatMessage::new("user".into(), "original input".into())],
        );
        save_trajectory_snapshot(gcx.clone(), snapshot.clone())
            .await
            .unwrap();
        let path = find_normal_trajectory_path(gcx.clone(), chat_id)
            .await
            .unwrap();
        let mut trajectory: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).await.unwrap()).unwrap();
        assert!(trajectory.get("memo_extracted").is_none());
        trajectory["memo_extracted"] = json!(true);
        trajectory["memo_extraction_skip_reason"] = json!("skipped: no reusable memory candidates");
        fs::write(&path, serde_json::to_vec(&trajectory).unwrap())
            .await
            .unwrap();
        snapshot.title = "Updated conversation title".into();
        snapshot.version += 1;
        save_trajectory_snapshot(gcx, snapshot).await.unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).await.unwrap()).unwrap();
        assert_eq!(saved["memo_extracted"], true);
        assert_eq!(
            saved["memo_extraction_skip_reason"],
            "skipped: no reusable memory candidates"
        );
        assert_eq!(saved["title"], "Updated conversation title");
        assert_eq!(saved["messages"][0]["content"], "original input");
    }

    #[tokio::test]
    async fn a_resave_preserves_metadata_written_to_the_file_externally() {
        let workspace = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(workspace.path()).await;
        let chat_id = "resave-external-metadata";
        let first = test_snapshot(
            chat_id,
            "First",
            vec![ChatMessage::new("user".to_string(), "first".to_string())],
        );
        save_trajectory_snapshot_inner(gcx.clone(), first).await.unwrap();
        let path = workspace
            .path()
            .join(".refact")
            .join("trajectories")
            .join(chat_id)
            .join(format!("{chat_id}.json"));
        let mut external: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(&path).await.unwrap()).unwrap();
        external["external_metadata"] = json!({"preserved": true});
        tokio::fs::write(&path, serde_json::to_string_pretty(&external).unwrap())
            .await
            .unwrap();

        let second = test_snapshot(
            chat_id,
            "Second",
            vec![ChatMessage::new("user".to_string(), "second".to_string())],
        );
        save_trajectory_snapshot_inner(gcx, second).await.unwrap();

        let saved: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(path).await.unwrap()).unwrap();
        assert_eq!(saved["external_metadata"], json!({"preserved": true}));
    }

    #[tokio::test]
    async fn a_save_writes_the_copy_a_reopen_selects() {
        let workspace = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(workspace.path()).await;
        let chat_id = "save-follows-reopen-copy";
        let trajectories = workspace.path().join(".refact").join("trajectories");
        let first = test_snapshot(
            chat_id,
            "First",
            vec![ChatMessage::new("user".to_string(), "first".to_string())],
        );
        save_trajectory_snapshot_inner(gcx.clone(), first).await.unwrap();
        let nested = trajectories.join(chat_id).join(format!("{chat_id}.json"));
        let nested_before = tokio::fs::read_to_string(&nested).await.unwrap();
        // A second valid copy in the flat location, which a reopen selects before the nested one.
        let competing = trajectories.join(format!("{chat_id}.json"));
        let mut copy: serde_json::Value = serde_json::from_str(&nested_before).unwrap();
        copy["title"] = json!("Competing");
        tokio::fs::write(&competing, serde_json::to_string_pretty(&copy).unwrap())
            .await
            .unwrap();
        let reopened = find_normal_trajectory_file(gcx.clone(), chat_id).await.unwrap();
        assert_eq!(reopened.json["title"], json!("Competing"));

        let second = test_snapshot(
            chat_id,
            "Second",
            vec![ChatMessage::new("user".to_string(), "second".to_string())],
        );
        save_trajectory_snapshot_inner(gcx.clone(), second).await.unwrap();

        assert_eq!(tokio::fs::read_to_string(&nested).await.unwrap(), nested_before);
        let reopened = find_normal_trajectory_file(gcx, chat_id).await.unwrap();
        assert_same_path(&reopened.path, &competing);
        assert_eq!(reopened.json["title"], json!("Second"));
    }

    #[serial(trajectory_perf)]
    #[tokio::test]
    async fn repeated_save_reuses_pretty_round_trip_metadata_without_a_second_disk_read() {
        let _lock = serial_test_guard();
        let workspace = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(workspace.path()).await;
        let chat_id = "metadata-cache-round-trip";
        let path = workspace
            .path()
            .join(".refact")
            .join("trajectories")
            .join(chat_id)
            .join(format!("{chat_id}.json"));
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(
            &path,
            serde_json::to_string_pretty(&json!({
                "id": chat_id,
                "title": "Before",
                "messages": [],
                "browser_meta": {
                    "browser_runtime_id": "browser-round-trip",
                    "tab_urls": ["https://example.com/round-trip"]
                },
                "custom_future_field": {"nested": {"value": 61}},
                "custom_scalar": "preserve-me"
            }))
            .unwrap(),
        )
        .await
        .unwrap();

        let metadata_reads = count_test_trajectory_metadata_reads(&path);
        let reads_before = metadata_reads.load(Ordering::Relaxed);
        let chat_reads_before = trajectory_metadata_disk_reads_for_chat(chat_id);
        for title in ["First", "Second"] {
            save_trajectory_snapshot(
                gcx.clone(),
                test_snapshot(
                    chat_id,
                    title,
                    vec![ChatMessage::new("user".to_string(), title.to_string())],
                ),
            )
            .await
            .unwrap();
        }
        let reads_after = metadata_reads.load(Ordering::Relaxed);
        assert_eq!(
            reads_after - reads_before,
            1,
            "the second save must reuse the cached metadata instead of re-reading from disk"
        );
        let chat_reads_after = trajectory_metadata_disk_reads_for_chat(chat_id);
        assert_eq!(
            chat_reads_after - chat_reads_before,
            1,
            "the second save must reuse the cached metadata instead of re-reading from disk"
        );

        let text = tokio::fs::read_to_string(&path).await.unwrap();
        let saved: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(text, serde_json::to_string_pretty(&saved).unwrap());
        assert!(text.contains("\n  \"browser_meta\": {"));
        assert_eq!(saved["title"], "Second");
        assert_eq!(
            saved["browser_meta"]["browser_runtime_id"],
            "browser-round-trip"
        );
        assert_eq!(saved["custom_future_field"]["nested"]["value"], 61);
        assert_eq!(saved["custom_scalar"], "preserve-me");

        let loaded = load_trajectory_for_chat(gcx, chat_id).await.unwrap();
        assert_eq!(loaded.messages.len(), 1);
        assert_eq!(loaded.messages[0].content.content_text_only(), "Second");
    }

    fn legacy_expected_trajectory_bytes(
        snapshot: &TrajectorySnapshot,
        written_updated_at: &str,
        previous_full_object: Option<&serde_json::Map<String, serde_json::Value>>,
    ) -> String {
        let messages_json = snapshot
            .messages
            .iter()
            .map(|message| serde_json::to_value(message).unwrap())
            .collect();
        let mut expected = trajectory_value_from_snapshot(snapshot, messages_json).unwrap();
        expected["updated_at"] = json!(written_updated_at);
        if let Some(created_at) = previous_full_object
            .and_then(|existing| existing.get("created_at"))
            .and_then(|value| value.as_str())
            .filter(|value| parsed_rfc3339_utc(value).is_some())
        {
            expected["created_at"] = json!(created_at);
        }
        super::super::app_workspace::keep_newest_app_workspace_in_trajectory(
            &mut expected,
            previous_full_object
                .and_then(|existing| existing.get(super::super::app_workspace::APP_WORKSPACE_KEY)),
        );
        preserve_existing_trajectory_metadata(&mut expected, previous_full_object);
        serde_json::to_string_pretty(&expected).unwrap()
    }

    #[tokio::test]
    async fn multi_save_bytes_match_full_metadata_pipeline() {
        let workspace = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(workspace.path()).await;
        let chat_id = "multi-save-byte-identity";
        let path = workspace
            .path()
            .join(".refact")
            .join("trajectories")
            .join(chat_id)
            .join(format!("{chat_id}.json"));
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(
            &path,
            serde_json::to_string_pretty(&json!({
                "id": chat_id,
                "title": "Seed",
                "created_at": "2022-02-02T02:02:02+00:00",
                "messages": [{"role": "user", "content": "seed message"}],
                "custom_future_field": {"nested": {"value": 7}},
                "browser_meta": {"browser_runtime_id": "seed-browser"},
                "zz_unknown_scalar": "keep"
            }))
            .unwrap(),
        )
        .await
        .unwrap();

        let mut messages = Vec::new();
        for step in 0..5usize {
            if step == 3 {
                let mut external: serde_json::Value =
                    serde_json::from_slice(&tokio::fs::read(&path).await.unwrap()).unwrap();
                external["external_after_two_saves"] = json!([step]);
                tokio::fs::write(&path, serde_json::to_string_pretty(&external).unwrap())
                    .await
                    .unwrap();
            }
            let previous: serde_json::Map<String, serde_json::Value> =
                serde_json::from_slice(&tokio::fs::read(&path).await.unwrap()).unwrap();
            messages.push(ChatMessage::new(
                if step % 2 == 0 { "user" } else { "assistant" }.to_string(),
                format!("message {step} \"quoted\" ✓"),
            ));
            let mut snapshot = test_snapshot(chat_id, &format!("Title {step}"), messages.clone());
            snapshot.version = step as u64 + 1;
            if step == 4 {
                snapshot.parent_id = Some("parent-chat".to_string());
            }
            save_trajectory_snapshot_inner(gcx.clone(), snapshot.clone())
                .await
                .unwrap();

            let written = tokio::fs::read_to_string(&path).await.unwrap();
            let written_value: serde_json::Value = serde_json::from_str(&written).unwrap();
            let expected = legacy_expected_trajectory_bytes(
                &snapshot,
                written_value["updated_at"].as_str().unwrap(),
                Some(&previous),
            );
            assert_eq!(written, expected, "save {step} bytes differ");
            assert_eq!(written_value["created_at"], "2022-02-02T02:02:02+00:00");
            assert_eq!(written_value["custom_future_field"]["nested"]["value"], 7);
            assert_eq!(
                written_value["browser_meta"]["browser_runtime_id"],
                "seed-browser"
            );
            if step >= 3 {
                assert_eq!(written_value["external_after_two_saves"], json!([3]));
            }
        }
    }

    #[tokio::test]
    async fn saved_metadata_cache_holds_preservable_metadata_without_messages() {
        let workspace = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(workspace.path()).await;
        let chat_id = "metadata-cache-no-messages";
        save_trajectory_snapshot_inner(
            gcx.clone(),
            test_snapshot(
                chat_id,
                "First",
                vec![ChatMessage::new(
                    "user".to_string(),
                    "large payload".to_string(),
                )],
            ),
        )
        .await
        .unwrap();
        let path = workspace
            .path()
            .join(".refact")
            .join("trajectories")
            .join(chat_id)
            .join(format!("{chat_id}.json"));
        let written: serde_json::Value =
            serde_json::from_slice(&tokio::fs::read(&path).await.unwrap()).unwrap();
        assert!(written["messages"]
            .as_array()
            .is_some_and(|m| !m.is_empty()));

        let metadata = trajectory_metadata_cache()
            .lock()
            .unwrap()
            .get(&trajectory_metadata_cache_key(&path))
            .map(|entry| entry.metadata.clone())
            .expect("global metadata cache entry");
        assert!(!metadata.contains_key("messages"));
        assert!(!metadata.contains_key("title"));
        assert_eq!(metadata.get("id"), Some(&json!(chat_id)));
        assert_eq!(metadata.get("created_at"), written.get("created_at"));
    }

    #[tokio::test]
    async fn a_save_refuses_a_file_replaced_by_another_chat() {
        let workspace = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(workspace.path()).await;
        let chat_id = "save-replaced-by-another-chat";
        save_trajectory_snapshot_inner(
            gcx.clone(),
            test_snapshot(
                chat_id,
                "First",
                vec![ChatMessage::new("user".to_string(), "first".to_string())],
            ),
        )
        .await
        .unwrap();
        let path = workspace
            .path()
            .join(".refact")
            .join("trajectories")
            .join(chat_id)
            .join(format!("{chat_id}.json"));
        let foreign = json!({
            "id": "other-chat",
            "title": "Foreign",
            "messages": [],
        });
        tokio::fs::write(&path, serde_json::to_string_pretty(&foreign).unwrap())
            .await
            .unwrap();

        let error = save_trajectory_snapshot_inner(
            gcx,
            test_snapshot(
                chat_id,
                "Second",
                vec![ChatMessage::new("user".to_string(), "second".to_string())],
            ),
        )
        .await
        .unwrap_err();
        assert!(is_trajectory_id_mismatch_error(&error));
        let saved: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(path).await.unwrap()).unwrap();
        assert_eq!(saved["id"], "other-chat");
    }

    #[test]
    fn snapshot_payload_serialization_matches_expected_json() {
        let mut snapshot = test_snapshot(
            "snapshot-payload",
            "Payload",
            vec![ChatMessage::new("user".to_string(), "hello".to_string())],
        );
        snapshot.reasoning_effort = Some("high".to_string());
        snapshot.thinking_budget = Some(2048);
        snapshot.temperature = Some(0.25);
        snapshot.frequency_penalty = Some(0.5);
        snapshot.max_tokens = Some(4096);
        snapshot.previous_response_id = Some("response-1".to_string());
        snapshot.parallel_tool_calls = Some(true);
        snapshot.active_skill = Some("skill-1".to_string());
        snapshot.auto_enrichment_enabled = Some(false);
        snapshot.auto_compact_enabled = Some(true);
        snapshot.parent_id = Some("parent-1".to_string());
        snapshot.link_type = Some("branch".to_string());
        snapshot.root_chat_id = Some("root-1".to_string());

        let actual = trajectory_value_from_snapshot(
            &snapshot,
            snapshot
                .messages
                .iter()
                .map(serde_json::to_value)
                .collect::<Result<_, _>>()
                .unwrap(),
        )
        .unwrap();
        let expected = json!({
            "id": "snapshot-payload",
            "title": "Payload",
            "model": "model",
            "model_contract_version": 1,
            "allow_mcp_tools": true,
            "allow_skills_tools": true,
            "mode": "agent",
            "tool_use": "agent",
            "messages": [serde_json::to_value(&snapshot.messages[0]).unwrap()],
            "created_at": "2024-01-01T00:00:00Z",
            "context_tokens_cap": null,
            "auto_compression_cap": null,
            "auto_compression_cap_pending": false,
            "include_project_info": true,
            "isTitleGenerated": true,
            "auto_approve_editing_tools": false,
            "auto_approve_dangerous_commands": false,
            "autonomous_no_confirm": false,
            "boost_reasoning": false,
            "reasoning_effort": "high",
            "thinking_budget": 2048,
            "temperature": 0.25,
            "frequency_penalty": 0.5,
            "max_tokens": 4096,
            "previous_response_id": "response-1",
            "codex_developer_instructions": true,
            "parallel_tool_calls": true,
            "active_skill": "skill-1",
            "auto_enrichment_enabled": false,
            "auto_compact_enabled": true,
            "parent_id": "parent-1",
            "link_type": "branch",
            "root_chat_id": "root-1"
        });

        assert_eq!(
            serde_json::to_string(&actual).unwrap(),
            serde_json::to_string(&expected).unwrap()
        );
    }

    #[test]
    fn pretty_output_bytes_are_unchanged() {
        let fixture = json!({
            "id": "pretty-bytes-fixture",
            "title": "Ünïcøde ✓ \"quoted\" \\ backslash\n\ttabbed",
            "messages": [
                {
                    "role": "user",
                    "content": "hello",
                    "nested": {"deep": [1, 2.5, true, null, -0.125]}
                },
                {"role": "assistant", "content": [], "empty_object": {}}
            ],
            "counts": {"a": 0, "b": -17, "c": 1234567890},
            "control_chars": "\u{1}\u{7f}"
        });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pretty-bytes-fixture.json.tmp");

        let write = write_pretty_json_to_tmp_file(&path, &fixture).unwrap();
        let written = std::fs::read(&path).unwrap();
        let expected = serde_json::to_string_pretty(&fixture).unwrap();

        assert_eq!(written, expected.as_bytes());
        assert_eq!(write.byte_len, expected.len() as u64);
        assert_eq!(write.content_hash, md5::compute(expected.as_bytes()).0);
    }

    #[serial(trajectory_perf)]
    #[tokio::test]
    async fn existing_snapshot_persists_without_waiting_for_the_shared_index() {
        let _lock = serial_test_guard();
        let workspace = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(workspace.path()).await;
        let chat_id = "existing-save-with-blocked-index";
        let dir = get_trajectories_dir(gcx.clone()).await.unwrap();
        let path = dir.join(format!("{chat_id}.json"));
        write_trajectory_file(&path, chat_id, "Original", "2024-01-01T00:00:01Z").await;
        let index_path = dir.join(trajectory_index::TRAJECTORY_INDEX_FILE);
        tokio::fs::write(&index_path, "{not an index")
            .await
            .unwrap();
        let mut lock = crate::host::lock::open_lock(&dir.join(".index.json.lock")).unwrap();
        let held = crate::host::lock::try_lock(&mut lock).unwrap();
        let before = listing_calls_for(
            &app,
            trajectory_index::TrajectoryIndexListingCaller::ChatPathLookup,
        );
        let snapshot = test_snapshot(
            chat_id,
            "Rebuilt context",
            vec![ChatMessage::new("user".into(), "retained history".into())],
        );
        tokio::time::timeout(
            Duration::from_secs(5),
            save_trajectory_snapshot_inner(gcx, snapshot),
        )
        .await
        .expect("a direct save must not wait for unrelated index work")
        .unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(&path).await.unwrap()).unwrap();
        assert_eq!(saved["title"], "Rebuilt context");
        assert_eq!(saved["messages"][0]["content"], "retained history");
        assert_eq!(
            listing_calls_for(
                &app,
                trajectory_index::TrajectoryIndexListingCaller::ChatPathLookup
            ),
            before
        );
        assert_eq!(
            tokio::fs::read_to_string(index_path).await.unwrap(),
            "{not an index"
        );
        drop(held);
    }

    #[serial(trajectory_perf)]
    #[tokio::test]
    async fn internal_snapshot_persists_without_waiting_for_the_shared_index() {
        let _lock = serial_test_guard();
        let workspace = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(workspace.path()).await;
        let dir = get_trajectories_dir(gcx.clone()).await.unwrap();
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let index_path = dir.join(trajectory_index::TRAJECTORY_INDEX_FILE);
        tokio::fs::write(&index_path, "{not an index")
            .await
            .unwrap();
        let mut lock = crate::host::lock::open_lock(&dir.join(".index.json.lock")).unwrap();
        let held = crate::host::lock::try_lock(&mut lock).unwrap();
        let before = listing_calls_for(
            &app,
            trajectory_index::TrajectoryIndexListingCaller::ChatPathLookup,
        );
        let chat_id = "internal-save-with-blocked-index";
        let mut snapshot = test_snapshot(
            chat_id,
            "Internal",
            vec![ChatMessage::new("user".into(), "first".into())],
        );
        snapshot.root_chat_id = Some("owning-chat".into());
        snapshot.link_type = Some("internal:test".into());
        let expected = dir.join("owning-chat").join(format!("{chat_id}.json"));
        for title in ["First save", "Second save"] {
            snapshot.title = title.into();
            tokio::time::timeout(
                Duration::from_secs(5),
                save_trajectory_snapshot_inner(gcx.clone(), snapshot.clone()),
            )
            .await
            .expect("an internal snapshot must not consult the blocked shared index")
            .unwrap();
            let saved: serde_json::Value =
                serde_json::from_str(&tokio::fs::read_to_string(&expected).await.unwrap()).unwrap();
            assert_eq!(saved["title"], title);
            assert_eq!(saved["id"], chat_id);
        }
        assert_eq!(
            listing_calls_for(
                &app,
                trajectory_index::TrajectoryIndexListingCaller::ChatPathLookup
            ),
            before
        );
        assert_eq!(
            tokio::fs::read_to_string(index_path).await.unwrap(),
            "{not an index"
        );
        drop(held);
    }

    fn assert_same_path(left: &Path, right: &Path) {
        assert_eq!(normalized_test_path(left), normalized_test_path(right));
    }

    fn assert_same_optional_path(left: Option<PathBuf>, right: &Path) {
        assert_same_path(&left.expect("path should exist"), right);
    }

    fn assert_same_path_str(left: &str, right: &Path) {
        assert_same_path(Path::new(left), right);
    }

    async fn write_conversation_file(dir: &Path, id: &str, age_secs: u64) -> PathBuf {
        let path = dir.join(format!("{id}.json"));
        tokio::fs::write(
            &path,
            serde_json::json!({
                "id": id,
                "chat_id": id,
                "title": id,
                "created_at": "2026-01-01T00:00:00Z",
                "messages": [{"role": "user", "content": "hi"}]
            })
            .to_string(),
        )
        .await
        .unwrap();
        let modified = SystemTime::now() - std::time::Duration::from_secs(age_secs);
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_modified(modified).unwrap();
        path
    }

    #[tokio::test]
    async fn prune_buddy_conversations_keeps_newest_and_updates_index() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("conversations");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let old_a = write_conversation_file(&dir, "old-a", 4 * 86_400).await;
        let old_b = write_conversation_file(&dir, "old-b", 3 * 86_400).await;
        let new_a = write_conversation_file(&dir, "new-a", 2000).await;
        let new_b = write_conversation_file(&dir, "new-b", 1000).await;
        let index_path = dir.join("index.json");
        let index_entries = ["old-a", "old-b", "new-a", "new-b"]
            .iter()
            .map(|id| {
                serde_json::json!({
                    "id": id,
                    "file_name": format!("{id}.json"),
                    "created_at": "2026-01-01T00:00:00Z",
                    "updated_at": "2026-01-01T00:00:00Z",
                    "title": id,
                    "model": "test-model",
                    "mode": "AGENT",
                    "message_count": 1
                })
            })
            .collect::<Vec<_>>();
        tokio::fs::write(
            &index_path,
            serde_json::json!({
                "schema_version": 1,
                "updated_at": "2026-01-01T00:00:00Z",
                "entries": index_entries
            })
            .to_string(),
        )
        .await
        .unwrap();

        let removed = prune_buddy_conversations_in_dir(&dir, 2).await.unwrap();

        assert_eq!(removed, 2);
        assert!(!old_a.exists());
        assert!(!old_b.exists());
        assert!(new_a.exists());
        assert!(new_b.exists());
        assert!(index_path.exists());
        let index = trajectory_index::read_trajectory_index(&dir)
            .await
            .unwrap()
            .unwrap();
        let ids: Vec<&str> = index
            .entries
            .iter()
            .map(|entry| entry.id.as_str())
            .collect();
        assert_eq!(ids.len(), 2);
        assert!(ids.contains(&"new-a"));
        assert!(ids.contains(&"new-b"));
    }

    #[tokio::test]
    async fn prune_buddy_conversations_spares_recently_modified_overflow() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("conversations");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let newest = write_conversation_file(&dir, "newest", 100).await;
        let recent_overflow = write_conversation_file(&dir, "recent-overflow", 2 * 3600).await;
        let old_overflow = write_conversation_file(&dir, "old-overflow", 3 * 86_400).await;

        let removed = prune_buddy_conversations_in_dir(&dir, 1).await.unwrap();

        assert_eq!(removed, 1);
        assert!(newest.exists());
        assert!(recent_overflow.exists());
        assert!(!old_overflow.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn prune_buddy_conversations_skips_symlinked_entries() {
        let temp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let dir = temp.path().join("conversations");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let real = write_conversation_file(&dir, "real", 3 * 86_400).await;
        let outside_file = write_conversation_file(outside.path(), "outside", 3 * 86_400).await;
        std::os::unix::fs::symlink(&outside_file, dir.join("linked.json")).unwrap();

        let removed = prune_buddy_conversations_in_dir(&dir, 0).await.unwrap();

        assert_eq!(removed, 1);
        assert!(!real.exists());
        assert!(outside_file.exists());
        assert!(dir.join("linked.json").exists());
    }

    fn run_git(cwd: &Path, args: &[&str]) {
        let output = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn init_repo(root: &Path) {
        run_git(root, &["init"]);
        run_git(root, &["checkout", "-b", "main"]);
        run_git(root, &["config", "core.autocrlf", "false"]);
        run_git(root, &["config", "user.email", "test@example.com"]);
        run_git(root, &["config", "user.name", "Test User"]);
        std::fs::write(root.join("file.txt"), "hello\n").unwrap();
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-m", "initial"]);
    }

    async fn make_app_with_workspace(root: &Path) -> (Arc<GlobalContext>, AppState) {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        *app.workspace
            .documents_state
            .workspace_folders
            .lock()
            .unwrap() = vec![normalized_test_path(root)];
        (gcx, app)
    }

    fn sample_trajectory(id: &str, title: &str, updated_at: &str) -> serde_json::Value {
        json!({
            "id": id,
            "title": title,
            "model": "model",
            "mode": "agent",
            "tool_use": "agent",
            "messages": [],
            "created_at": "2024-01-01T00:00:00Z",
            "updated_at": updated_at,
            "include_project_info": true,
            "checkpoints_enabled": true
        })
    }

    async fn write_trajectory_file(path: &Path, id: &str, title: &str, updated_at: &str) {
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(
            path,
            serde_json::to_string(&sample_trajectory(id, title, updated_at)).unwrap(),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn remove_keep_work_retains_the_goal_and_leaves_child_and_workspace_intact() {
        let temp = tempfile::tempdir().unwrap();
        let root = normalized_test_path(temp.path());
        let (gcx, app) = make_app_with_workspace(&root).await;
        let id = "keep-work-parent";
        let path = root
            .join(".refact/trajectories")
            .join(id)
            .join(format!("{id}.json"));
        let child_id = "keep-work-child";
        let child = path.parent().unwrap().join(format!("{child_id}.json"));
        let mut child_value = sample_trajectory(child_id, "Child", "2024-01-01T00:00:01Z");
        child_value["parent_id"] = json!(id);
        child_value["root_chat_id"] = json!(id);
        child_value["link_type"] = json!("subagent");
        let artifact_dir = path
            .parent()
            .unwrap()
            .join("python")
            .join(id)
            .join("artifacts");
        fs::create_dir_all(&artifact_dir).await.unwrap();
        fs::write(&child, serde_json::to_vec(&child_value).unwrap())
            .await
            .unwrap();
        fs::write(artifact_dir.join("deliverable.txt"), "retained")
            .await
            .unwrap();

        let mut session = ChatSession::new(id.into());
        session.install_goal("agent", "Keep this goal", true, Default::default());
        let progress = serde_json::from_value(json!({
            "position": { "stage": { "label": "Waiting for a review" } }
        }))
        .unwrap();
        assert!(session.publish_work_progress(progress, None, 1));
        session.add_message(ChatMessage::new(
            "user".into(),
            "private transcript marker".into(),
        ));
        let source_doc = root.join("incoming-task.md");
        let mut launch_context =
            ChatMessage::new("user".into(), "private task document text".into());
        launch_context.extra.insert(
            "launch_context_source".into(),
            json!({"type":"task_doc", "path":source_doc}),
        );
        session.add_message(launch_context);
        let mut value = sample_trajectory(id, "Parent", "2024-01-01T00:00:02Z");
        value["messages"] = json!(session.messages);
        value["goal"] = json!(session.goal);
        value["goal_ledger"] = json!(session.goal_ledger);
        fs::write(&path, serde_json::to_vec(&value).unwrap())
            .await
            .unwrap();

        let response = handle_v1_trajectories_remove(
            State(app),
            AxumPath(id.into()),
            axum::extract::Query(TrajectoryRemovalQuery {
                mode: TrajectoryRemovalMode::KeepWork,
            }),
        )
        .await
        .unwrap();
        let result: Value =
            serde_json::from_slice(&hyper::body::to_bytes(response.into_body()).await.unwrap())
                .unwrap();
        let key: refact_work_core::WorkKey =
            serde_json::from_value(result["retained_goal"].clone()).unwrap();
        assert!(!path.exists());
        assert_eq!(
            fs::read(&child).await.unwrap(),
            serde_json::to_vec(&child_value).unwrap()
        );
        assert_eq!(
            fs::read_to_string(artifact_dir.join("deliverable.txt"))
                .await
                .unwrap(),
            "retained"
        );
        assert!(load_trajectory_for_chat(gcx, id).await.is_none());
        let (store, access) = super::super::goal_retention::open_store(&root)
            .await
            .unwrap();
        let record = store.get_goal_work(&access, &key).await.unwrap().unwrap();
        assert!(record.controller_chat_id.is_none());
        let state: super::super::goal_retention::RetainedGoal =
            serde_json::from_value(record.state.clone()).unwrap();
        assert_eq!(state.goal.content, "Keep this goal");
        assert_eq!(
            state
                .goal
                .work_progress
                .unwrap()
                .position
                .stage
                .unwrap()
                .label,
            "Waiting for a review"
        );
        assert!(!state.ledger.is_empty());
        assert!(!record
            .state
            .to_string()
            .contains("private transcript marker"));
        assert!(!record
            .state
            .to_string()
            .contains("private task document text"));
        let paths: Vec<PathBuf> =
            serde_json::from_value(record.state["source_paths"].clone()).unwrap();
        assert!(paths.contains(&path));
        assert!(paths.contains(&source_doc));
    }

    #[tokio::test]
    async fn disk_only_keep_work_waits_for_an_in_flight_open() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let (_, app) = make_app_with_workspace(&root).await;
        let id = "disk-only-removal";
        let path = root
            .join(".refact/trajectories")
            .join(id)
            .join(format!("{id}.json"));
        write_trajectory_file(&path, id, "Saved", "2024-01-01T00:00:02Z").await;
        let key = app.runtime.tool_jobs.chat_scope_key(id);
        let opening = app
            .runtime
            .tool_jobs
            .scopes
            .begin_scope_change(&[key])
            .await
            .unwrap();
        let removal = handle_v1_trajectories_remove(
            State(app.clone()),
            AxumPath(id.into()),
            axum::extract::Query(TrajectoryRemovalQuery {
                mode: TrajectoryRemovalMode::KeepWork,
            }),
        );
        tokio::pin!(removal);
        assert!(futures::poll!(removal.as_mut()).is_pending());
        assert!(super::super::session_runtime::reserved_for_delete(
            &app.chat.sessions,
            id
        ));
        assert!(path.exists());
        drop(opening);
        assert!(removal.await.is_ok());
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn reopen_refuses_a_retained_goal_left_in_its_predecessor_trajectory() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let (gcx, app) = make_app_with_workspace(&root).await;
        let id = "interrupted-retention";
        let path = root
            .join(".refact/trajectories")
            .join(id)
            .join(format!("{id}.json"));
        fs::create_dir_all(path.parent().unwrap()).await.unwrap();
        let mut predecessor = ChatSession::new(id.into());
        predecessor.install_goal(
            "agent",
            "Do not restart this goal from old history",
            true,
            Default::default(),
        );
        let mut value = sample_trajectory(id, "Predecessor", "2024-01-01T00:00:02Z");
        value["messages"] = json!(predecessor.messages);
        value["goal"] = json!(predecessor.goal);
        value["goal_ledger"] = json!(predecessor.goal_ledger);
        let original = serde_json::to_vec(&value).unwrap();
        fs::write(&path, &original).await.unwrap();
        let sessions = app.chat.sessions.clone();
        let saved = load_trajectory_for_chat(gcx, id).await.unwrap();
        let (root, key, state) = super::super::goal_retention::prepare(&app, saved)
            .await
            .unwrap()
            .unwrap();
        let expected_state = serde_json::to_value(state).unwrap();
        let mut legacy_state = expected_state.clone();
        assert!(legacy_state
            .as_object_mut()
            .unwrap()
            .remove("source_paths")
            .is_some());
        let (store, access) = super::super::goal_retention::open_store(&root)
            .await
            .unwrap();
        let retained = store
            .retain_unassigned_goal_work(&access, &key, id, legacy_state)
            .await
            .unwrap();
        store.close().await.unwrap();

        let overrides = crate::runtime_settings::project_coordination_path(&root);
        fs::write(&overrides, "invalid: [").await.unwrap();
        assert!(crate::runtime_settings::coordination_for_project(&root)
            .await
            .is_err());
        let result = super::super::session::get_or_create_session_with_trajectory(
            app.clone(),
            &sessions,
            id,
        )
        .await;
        assert!(matches!(
            result,
            Err(super::super::session_runtime::SessionOpenError::GoalRetained)
        ));
        assert!(!sessions.read().await.contains_key(id));
        assert_eq!(fs::read(&path).await.unwrap(), original);

        fs::remove_file(&overrides).await.unwrap();
        handle_v1_trajectories_remove(
            State(app),
            AxumPath(id.into()),
            axum::extract::Query(TrajectoryRemovalQuery {
                mode: TrajectoryRemovalMode::KeepWork,
            }),
        )
        .await
        .unwrap();
        assert!(!path.exists());
        let (store, access) = super::super::goal_retention::open_store(&root)
            .await
            .unwrap();
        let upgraded = store.get_goal_work(&access, &key).await.unwrap().unwrap();
        assert_eq!(upgraded.state, expected_state);
        assert_eq!(upgraded.controller_chat_id, None);
        assert_eq!(upgraded.revision.custody, retained.revision.custody);
        assert_eq!(upgraded.revision.state, retained.revision.state + 1);
    }

    #[tokio::test]
    async fn remove_keep_work_keeps_the_chat_when_its_goal_cannot_be_read() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let (_, app) = make_app_with_workspace(&root).await;
        let id = "unreadable-goal";
        let path = root
            .join(".refact/trajectories")
            .join(id)
            .join(format!("{id}.json"));
        fs::create_dir_all(path.parent().unwrap()).await.unwrap();
        let mut value = sample_trajectory(id, "Unreadable", "2024-01-01T00:00:01Z");
        value["goal_ledger"] = json!([{ "seq": 1, "at_ms": 0, "op": "unknown_goal_operation" }]);
        let bytes = serde_json::to_vec(&value).unwrap();
        fs::write(&path, &bytes).await.unwrap();
        let response = handle_v1_trajectories_remove(
            State(app),
            AxumPath(id.into()),
            axum::extract::Query(TrajectoryRemovalQuery {
                mode: TrajectoryRemovalMode::KeepWork,
            }),
        )
        .await;
        assert_eq!(response.unwrap_err().status_code, StatusCode::CONFLICT);
        assert_eq!(fs::read(&path).await.unwrap(), bytes);
    }

    async fn write_trajectory_file_with_user_message(
        path: &Path,
        id: &str,
        title: &str,
        message: &str,
    ) {
        let mut trajectory = sample_trajectory(id, title, "2024-01-01T00:00:01Z");
        trajectory["messages"] = json!([{ "role": "user", "content": message }]);
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(path, serde_json::to_string(&trajectory).unwrap())
            .await
            .unwrap();
    }

    async fn write_trajectory_file_with_metadata(
        path: &Path,
        id: &str,
        title: &str,
        updated_at: &str,
        message: &str,
    ) {
        let mut trajectory = sample_trajectory(id, title, updated_at);
        trajectory["model"] = json!("fallback-model");
        trajectory["mode"] = json!("task_planner");
        trajectory["isTitleGenerated"] = json!(true);
        trajectory["parent_id"] = json!("parent-fallback");
        trajectory["link_type"] = json!("handoff");
        trajectory["root_chat_id"] = json!("root-fallback");
        trajectory["messages"] = json!([{ "role": "user", "content": message }]);
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(path, serde_json::to_string(&trajectory).unwrap())
            .await
            .unwrap();
    }

    async fn write_buddy_conversation_file(path: &Path, id: &str, title: &str) {
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(
            path,
            serde_json::to_string(&json!({
                "id": id,
                "chat_id": id,
                "title": title,
                "model": "model",
                "mode": "buddy",
                "tool_use": "agent",
                "created_at": "2024-01-01T00:00:00Z",
                "updated_at": "2024-01-01T00:00:00Z",
                "include_project_info": true,
                "checkpoints_enabled": false,
                "messages": [{"role":"user","content":"hello buddy"}],
                "buddy_meta": {"is_buddy_chat": true, "buddy_chat_kind": "investigation"}
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    }

    fn task_meta(
        task_id: &str,
        role: &str,
        agent_id: Option<&str>,
        card_id: Option<&str>,
        planner_chat_id: Option<&str>,
    ) -> crate::chat::types::TaskMeta {
        crate::chat::types::TaskMeta {
            task_id: task_id.to_string(),
            role: role.to_string(),
            agent_id: agent_id.map(ToString::to_string),
            card_id: card_id.map(ToString::to_string),
            planner_chat_id: planner_chat_id.map(ToString::to_string),
        }
    }

    async fn write_task_trajectory_file_with_user_message(
        path: &Path,
        id: &str,
        title: &str,
        message: &str,
        task_meta: &crate::chat::types::TaskMeta,
    ) {
        let mut trajectory = sample_trajectory(id, title, "2024-01-01T00:00:01Z");
        trajectory["messages"] = json!([{ "role": "user", "content": message }]);
        trajectory["task_meta"] = serde_json::to_value(task_meta).unwrap();
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(path, serde_json::to_string(&trajectory).unwrap())
            .await
            .unwrap();
    }

    fn buddy_thread_meta() -> BuddyThreadMeta {
        BuddyThreadMeta {
            is_buddy_chat: true,
            buddy_chat_kind: "investigation".to_string(),
            workflow_id: None,
            source_chat_id: None,
            source_project: None,
            source_created_at: None,
        }
    }

    struct TestTrajectoryWatcher(Option<tokio::task::JoinHandle<()>>);

    impl TestTrajectoryWatcher {
        async fn stop(mut self) {
            let handle = self.0.take().unwrap();
            handle.abort();
            assert!(handle.await.unwrap_err().is_cancelled());
        }
    }

    impl Drop for TestTrajectoryWatcher {
        fn drop(&mut self) {
            if let Some(handle) = &self.0 {
                handle.abort();
            }
        }
    }

    async fn wait_for_watcher_start(
        ready: tokio::sync::oneshot::Receiver<Result<Vec<PathBuf>, String>>,
        expected_task_root: &Path,
    ) {
        let registered_roots = tokio::time::timeout(Duration::from_secs(60), ready)
            .await
            .expect("trajectory watcher registration timed out")
            .expect("trajectory watcher exited before registration")
            .expect("trajectory watcher root registration failed");
        let expected_task_root = normalized_test_path(expected_task_root);
        assert!(
            registered_roots
                .iter()
                .any(|root| normalized_test_path(root) == expected_task_root),
            "trajectory watcher did not register expected tasks root {expected_task_root:?}: {registered_roots:?}"
        );
    }

    fn nested_trajectory_path(
        workspace: &std::path::Path,
        folder: &str,
        chat_id: &str,
    ) -> std::path::PathBuf {
        workspace
            .join(".refact")
            .join("trajectories")
            .join(folder)
            .join(format!("{chat_id}.json"))
    }

    const CHAT_CREATOR: &str = "0123456789abcdef0123456789abcdef";

    #[tokio::test]
    async fn created_by_survives_export_rewrite_reload_and_index_projection() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let owner = ChatOwnerId::parse(CHAT_CREATOR).unwrap();
        let id = "owned-root";
        let mut thread = ThreadParams {
            id: id.into(),
            title: "Owned chat".into(),
            created_by: Some(owner.clone()),
            ..Default::default()
        };
        let history = vec![ChatMessage::new("user".into(), "first".into())];
        save_trajectory_as_checked(gcx.clone(), &thread, &history)
            .await
            .unwrap();
        let path = nested_trajectory_path(dir.path(), id, id);
        let saved: Value = serde_json::from_slice(&fs::read(&path).await.unwrap()).unwrap();
        assert_eq!(saved["created_by"], CHAT_CREATOR);
        thread.created_by = None;
        thread.title = "Renamed".into();
        save_trajectory_as_checked(gcx.clone(), &thread, &history)
            .await
            .unwrap();
        let loaded = load_trajectory_for_chat(gcx.clone(), id).await.unwrap();
        assert_eq!(loaded.thread.title, "Renamed");
        assert_eq!(loaded.thread.created_by.as_ref(), Some(&owner));
        assert_eq!(loaded.messages[0].content.content_text_only(), "first");
        let row = load_chat_access_metadata(gcx.clone(), id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.created_by, Some(owner));
        assert_eq!(row.root_chat_id.as_deref(), Some(id));
        assert!(row.task_id.is_none());
        let rows = list_chat_access_metadata(gcx).await.unwrap();
        assert_eq!(rows.iter().find(|item| item.id == id), Some(&row));
    }

    #[tokio::test]
    async fn created_by_is_root_only_and_task_paths_supply_the_access_key() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let mut child = test_snapshot("branch-chat", "Branch", Vec::new());
        child.root_chat_id = Some("root-chat".into());
        child.parent_id = Some("parent-chat".into());
        child.link_type = Some("branch".into());
        child.created_by = Some(ChatOwnerId::parse(CHAT_CREATOR).unwrap());
        save_trajectory_snapshot(gcx.clone(), child).await.unwrap();
        let branch = load_chat_access_metadata(gcx.clone(), "branch-chat")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(branch.parent_id.as_deref(), Some("parent-chat"));
        assert_eq!(branch.root_chat_id.as_deref(), Some("root-chat"));
        assert!(branch.created_by.is_none());

        let path = dir
            .path()
            .join(".refact/tasks/task-a/trajectories/planner/planner-a.json");
        write_trajectory_file(&path, "planner-a", "Planner", "2024-01-01T00:00:00Z").await;
        let planner = load_chat_access_metadata(gcx.clone(), "planner-a")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(planner.task_id.as_deref(), Some("task-a"));
        let rows = list_chat_access_metadata(gcx.clone()).await.unwrap();
        assert!(rows.contains(&planner));
        assert!(rows.contains(&branch));

        let mut conflicting = sample_trajectory("planner-a", "Planner", "2024-01-01T00:00:01Z");
        conflicting["task_meta"] = json!({"task_id": "other-task", "role": "planner"});
        fs::write(path, serde_json::to_vec(&conflicting).unwrap())
            .await
            .unwrap();
        assert!(load_chat_access_metadata(gcx, "planner-a").await.is_err());
    }

    #[tokio::test]
    async fn created_by_raw_save_cannot_claim_legacy_or_replace_a_creator() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let root = dir.path().join(".refact/trajectories");
        fs::create_dir_all(&root).await.unwrap();
        for (id, owner) in [
            ("legacy", None),
            ("owned", Some(CHAT_CREATOR)),
            ("new", None),
        ] {
            let mut value = sample_trajectory(id, "Before", "2024-01-01T00:00:00Z");
            if let Some(owner) = owner {
                value["created_by"] = json!(owner);
            }
            if id != "new" {
                fs::write(
                    root.join(format!("{id}.json")),
                    serde_json::to_vec(&value).unwrap(),
                )
                .await
                .unwrap();
            }
            value["created_by"] = json!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
            value["title"] = json!("After");
            let response = handle_v1_trajectories_save(
                State(app.clone()),
                AxumPath(id.into()),
                hyper::body::Bytes::from(serde_json::to_vec(&value).unwrap()),
            )
            .await
            .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let row = load_chat_access_metadata(gcx.clone(), id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(row.title, "After");
            assert_eq!(row.created_by.as_ref().map(ChatOwnerId::as_str), owner);
            let saved: Value =
                serde_json::from_slice(&fs::read(row.source_path).await.unwrap()).unwrap();
            assert_eq!(saved.get("created_by"), owner.map(Value::from).as_ref());
        }
    }

    #[tokio::test]
    async fn access_metadata_rejects_ambiguous_files_without_changing_legacy_restore() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let id = "duplicate";
        let flat = dir.path().join(".refact/trajectories/duplicate.json");
        let mut data = sample_trajectory(id, "Original", "2024-01-01T00:00:00Z");
        data["messages"] = json!([{"role":"user", "content":"original"}]);
        data["created_by"] = json!(CHAT_CREATOR);
        fs::create_dir_all(flat.parent().unwrap()).await.unwrap();
        fs::write(&flat, serde_json::to_vec(&data).unwrap())
            .await
            .unwrap();
        let original = load_chat_access_metadata(gcx.clone(), id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(original.created_by.as_ref().unwrap().as_str(), CHAT_CREATOR);
        let duplicate = nested_trajectory_path(dir.path(), "different-folder", id);
        fs::create_dir_all(duplicate.parent().unwrap())
            .await
            .unwrap();
        data["created_by"] = json!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        fs::write(&duplicate, serde_json::to_vec(&data).unwrap())
            .await
            .unwrap();
        assert!(load_chat_access_metadata(gcx.clone(), id).await.is_err());
        assert!(list_chat_access_metadata(gcx.clone())
            .await
            .unwrap()
            .is_empty());
        let loaded = load_trajectory_for_chat(gcx, id).await.unwrap();
        assert_eq!(loaded.source_path, original.source_path);
        assert_eq!(loaded.thread.created_by, original.created_by);
        assert!(app.chat.sessions.read().await.is_empty());
    }

    #[tokio::test]
    async fn created_by_invalid_files_cannot_be_restored_or_silently_reassigned() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let id = "bad-owner";
        let path = nested_trajectory_path(dir.path(), id, id);
        fs::create_dir_all(path.parent().unwrap()).await.unwrap();
        let mut value = sample_trajectory(id, "Original", "2024-01-01T00:00:00Z");
        value["created_by"] = json!("not-an-account");
        let bytes = serde_json::to_vec(&value).unwrap();
        fs::write(&path, &bytes).await.unwrap();
        assert!(load_chat_access_metadata(gcx.clone(), id).await.is_err());
        assert!(load_trajectory_for_chat(gcx.clone(), id).await.is_none());
        let replacement = test_snapshot(id, "Replacement", Vec::new());
        assert!(save_trajectory_snapshot(gcx, replacement).await.is_err());
        assert_eq!(fs::read(path).await.unwrap(), bytes);
    }

    #[tokio::test]
    async fn new_root_chat_saves_into_its_own_folder() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let chat_id = "layout-root-chat";

        save_trajectory_snapshot(
            gcx.clone(),
            test_snapshot(
                chat_id,
                "Root",
                vec![ChatMessage::new("user".to_string(), "hi".to_string())],
            ),
        )
        .await
        .unwrap();

        let nested = nested_trajectory_path(dir.path(), chat_id, chat_id);
        assert!(tokio::fs::try_exists(&nested).await.unwrap());
        let flat = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        assert!(!tokio::fs::try_exists(&flat).await.unwrap());
        assert!(load_trajectory_for_chat(gcx, chat_id).await.is_some());
    }

    #[serial(trajectory_perf)]
    #[tokio::test]
    async fn performance_diagnostics_cover_snapshot_save_boundaries_without_raw_id_or_path() {
        let _lock = serial_test_guard();
        let (_guard, sink, recorder) = install_perf_recorder();
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "performance-save-chat";
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        {
            let mut session = session_arc.lock().await;
            session.messages.push(ChatMessage::new(
                "user".to_string(),
                "diagnostic content remains private".to_string(),
            ));
            session.increment_version();
        }

        let snapshot = {
            let session = session_arc.lock().await;
            trajectory_snapshot_from_session(&session)
        };
        save_trajectory_snapshot(gcx, snapshot).await.unwrap();
        drop(app);

        let events = sink.events();
        let components: std::collections::HashSet<_> =
            events.iter().map(|event| event.component).collect();
        assert!(components.contains("trajectory.snapshot"));
        assert!(components.contains("trajectory.serialize"));
        assert!(components.contains("trajectory.atomic_write"));
        assert!(components.contains("trajectory.index_projection"));
        assert!(components.contains("trajectory.commit"));
        assert_eq!(
            events
                .iter()
                .filter(|event| event.component == "trajectory.serialize")
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .find(|event| event.component == "trajectory.serialize")
                .expect("serialize metric")
                .elapsed_us,
            2
        );
        assert!(events.iter().all(|event| event.outcome == "success"));
        assert!(events.iter().all(|event| {
            !format!("{event:?}").contains(chat_id)
                && !format!("{event:?}").contains(dir.path().to_str().unwrap())
        }));
        let expected_chat_hash = recorder.hash_identity_for_test(chat_id);
        assert!(events
            .iter()
            .any(|event| { event.chat_id_hash.as_deref() == Some(expected_chat_hash.as_str()) }));
    }

    #[serial(trajectory_perf)]
    #[tokio::test]
    async fn trajectory_metadata_path_failure_records_one_serialize_failure() {
        let _lock = serial_test_guard();
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let chat_id = "serialize-path-failure";
        let path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        write_trajectory_file(&path, "different-id", "Existing", "2024-01-01T00:00:00Z").await;
        let before = tokio::fs::read_to_string(&path).await.unwrap();
        let (_guard, sink, _) = install_perf_recorder();

        let result = save_trajectory_snapshot(
            gcx,
            test_snapshot(
                chat_id,
                "New",
                vec![ChatMessage::new("user".to_string(), "hi".to_string())],
            ),
        )
        .await;

        assert!(result.is_err());
        assert_eq!(tokio::fs::read_to_string(&path).await.unwrap(), before);
        let serialize_events: Vec<_> = sink
            .events()
            .into_iter()
            .filter(|event| event.component == "trajectory.serialize")
            .collect();
        assert_eq!(serialize_events.len(), 1);
        assert_eq!(serialize_events[0].outcome, "failure");
    }

    #[serial(trajectory_perf)]
    #[tokio::test]
    async fn trajectory_message_serialization_failure_preserves_existing_file() {
        let _lock = serial_test_guard();
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let chat_id = "serialize-message-failure";
        let path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        write_trajectory_file(&path, chat_id, "Durable", "2024-01-01T00:00:00Z").await;
        let before = tokio::fs::read_to_string(&path).await.unwrap();
        let (_guard, sink, _) = install_perf_recorder();
        let message = ChatMessage {
            message_id: "unserializable-message".to_string(),
            role: "assistant".to_string(),
            content: ChatContent::SimpleText("private message content".to_string()),
            ..Default::default()
        };
        set_test_message_serialization_failure(Some(message.message_id.clone()));

        let error = save_trajectory_snapshot(gcx, test_snapshot(chat_id, "New", vec![message]))
            .await
            .unwrap_err();
        set_test_message_serialization_failure(None);

        assert!(error.contains("index 0"));
        assert!(error.contains("unserializable-message"));
        assert!(error.contains("assistant"));
        assert!(!error.contains("private message content"));
        assert_eq!(tokio::fs::read_to_string(&path).await.unwrap(), before);
        let serialize_events: Vec<_> = sink
            .events()
            .into_iter()
            .filter(|event| event.component == "trajectory.serialize")
            .collect();
        assert_eq!(serialize_events.len(), 1);
        assert_eq!(serialize_events[0].outcome, "failure");
    }

    #[tokio::test]
    async fn trajectory_commit_round_trips_every_message() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let chat_id = "serialize-all-messages";
        let messages = vec![
            ChatMessage {
                message_id: "message-user".to_string(),
                role: "user".to_string(),
                content: ChatContent::SimpleText("question".to_string()),
                ..Default::default()
            },
            ChatMessage {
                message_id: "message-assistant".to_string(),
                role: "assistant".to_string(),
                content: ChatContent::SimpleText("answer".to_string()),
                reasoning_content: Some("reasoning".to_string()),
                tool_calls: Some(vec![crate::call_validation::ChatToolCall {
                    id: "call-1".to_string(),
                    index: Some(0),
                    function: crate::call_validation::ChatToolFunction {
                        name: "sleep".to_string(),
                        arguments: "{}".to_string(),
                    },
                    tool_type: "function".to_string(),
                    extra_content: None,
                    started_at_ms: Some(1_700_000_000_000),
                    completed_at_ms: Some(1_700_000_008_000),
                }]),
                ..Default::default()
            },
            ChatMessage {
                message_id: "message-tool".to_string(),
                role: "tool".to_string(),
                content: ChatContent::SimpleText("result".to_string()),
                tool_call_id: "call-1".to_string(),
                ..Default::default()
            },
        ];
        let expected = serde_json::to_value(&messages).unwrap();

        save_trajectory_snapshot(gcx.clone(), test_snapshot(chat_id, "All", messages))
            .await
            .unwrap();

        let path = nested_trajectory_path(dir.path(), chat_id, chat_id);
        let saved: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(path).await.unwrap()).unwrap();
        assert_eq!(saved["messages"], expected);
        let loaded = load_trajectory_for_chat(gcx, chat_id).await.unwrap();
        let tool_call = loaded.messages[1]
            .tool_calls
            .as_ref()
            .unwrap()
            .first()
            .unwrap();
        assert_eq!(tool_call.started_at_ms, Some(1_700_000_000_000));
        assert_eq!(tool_call.completed_at_ms, Some(1_700_000_008_000));
    }

    #[tokio::test]
    async fn subchat_saves_into_root_chat_folder() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let root_id = "layout-parent-chat";
        let child_id = "subchat-layout-child";

        let mut snapshot = test_snapshot(
            child_id,
            "Child",
            vec![ChatMessage::new("user".to_string(), "hi".to_string())],
        );
        snapshot.root_chat_id = Some(root_id.to_string());
        snapshot.parent_id = Some(root_id.to_string());
        snapshot.link_type = Some("subagent".to_string());
        save_trajectory_snapshot(gcx.clone(), snapshot)
            .await
            .unwrap();

        let nested = nested_trajectory_path(dir.path(), root_id, child_id);
        assert!(
            tokio::fs::try_exists(&nested).await.unwrap(),
            "child must live in the root chat folder"
        );
        assert!(load_trajectory_for_chat(gcx, child_id).await.is_some());
    }

    #[tokio::test]
    async fn trajectory_boost_reasoning_roundtrips_through_snapshot_export() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let models = crate::caps::DefaultModels::default();
        let mut defaults = refact_core::provider_types::ProviderDefaults::default();

        for (chat_id, save_as) in [("reasoning-snapshot", false), ("reasoning-save-as", true)] {
            let mut session = ChatSession::new(chat_id.to_string());
            session.thread.title = "Reasoning settings".to_string();
            session.thread.model = "test/model".to_string();
            session.add_message(ChatMessage::new("user".into(), "Hello".into()));
            let path = nested_trajectory_path(dir.path(), chat_id, chat_id);

            for boost_reasoning in [Some(true), Some(false), None] {
                session.thread.boost_reasoning = boost_reasoning;
                session.increment_version();
                if save_as {
                    save_trajectory_as_checked(gcx.clone(), &session.thread, &session.messages)
                        .await
                        .unwrap();
                } else {
                    save_trajectory_snapshot(
                        gcx.clone(),
                        trajectory_snapshot_from_session(&session),
                    )
                    .await
                    .unwrap();
                }

                let saved: serde_json::Value =
                    serde_json::from_slice(&tokio::fs::read(&path).await.unwrap()).unwrap();
                let expected = boost_reasoning.map(serde_json::Value::Bool);
                assert_eq!(saved.get("boost_reasoning"), expected.as_ref(), "{chat_id}");
                let loaded = load_trajectory_for_chat(gcx.clone(), chat_id)
                    .await
                    .unwrap();
                assert_eq!(loaded.thread.boost_reasoning, boost_reasoning, "{chat_id}");
                for model_default in [false, true] {
                    defaults.chat.boost_reasoning = Some(model_default);
                    let sampling = crate::chat::prepare::sampling_parameters_for_thread(
                        &defaults,
                        &models,
                        &loaded.thread,
                        &loaded.thread.model,
                    );
                    assert_eq!(
                        sampling.boost_reasoning,
                        boost_reasoning.unwrap_or(model_default),
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn legacy_policy_resume_keeps_restricted_and_custom_ids() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        for (chat_id, mode, tool_use, expected) in [
            ("legacy-read-only", None, "NO_TOOLS", "explore"),
            ("legacy-ask", Some("ASK"), "agent", "ask"),
            ("legacy-custom", Some("custom-read-only"), "agent", "custom-read-only"),
            ("legacy-invalid", Some("unknown policy"), "agent", "unknown policy"),
        ] {
            let mut legacy = sample_trajectory(chat_id, "Legacy chat", "2024-01-01T00:00:00Z");
            legacy.as_object_mut().unwrap().remove("mode");
            if let Some(mode) = mode {
                legacy["mode"] = json!(mode);
            }
            legacy["tool_use"] = json!(tool_use);
            let path = nested_trajectory_path(dir.path(), chat_id, chat_id);
            tokio::fs::create_dir_all(path.parent().unwrap()).await.unwrap();
            let bytes = serde_json::to_vec(&legacy).unwrap();
            tokio::fs::write(&path, &bytes).await.unwrap();
            let loaded = load_trajectory_for_chat(gcx.clone(), chat_id).await.unwrap();
            assert_eq!(loaded.thread.mode, expected, "{chat_id}");
            assert_eq!(tokio::fs::read(&path).await.unwrap(), bytes);
        }
    }

    #[tokio::test]
    async fn trajectory_boost_reasoning_restores_legacy_explicit_and_missing_fields() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        for (chat_id, boost_reasoning) in [
            ("legacy-reasoning-on", Some(true)),
            ("legacy-reasoning-off", Some(false)),
            ("legacy-reasoning-inherit", None),
        ] {
            let mut legacy = sample_trajectory(chat_id, "Legacy chat", "2024-01-01T00:00:00Z");
            if let Some(boost_reasoning) = boost_reasoning {
                legacy["boost_reasoning"] = json!(boost_reasoning);
            }
            let path = nested_trajectory_path(dir.path(), chat_id, chat_id);
            tokio::fs::create_dir_all(path.parent().unwrap())
                .await
                .unwrap();
            tokio::fs::write(&path, serde_json::to_vec(&legacy).unwrap())
                .await
                .unwrap();

            let loaded = load_trajectory_for_chat(gcx.clone(), chat_id)
                .await
                .unwrap();
            assert_eq!(loaded.thread.boost_reasoning, boost_reasoning, "{chat_id}");
        }
    }

    #[tokio::test]
    async fn resaving_a_trajectory_keeps_the_original_created_at() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let chat_id = "created-at-stable-on-resave";

        let mut first = test_snapshot(
            chat_id,
            "First",
            vec![ChatMessage::new("user".to_string(), "hi".to_string())],
        );
        first.created_at = "2024-01-01T00:00:00Z".to_string();
        save_trajectory_snapshot(gcx.clone(), first).await.unwrap();
        let path = nested_trajectory_path(dir.path(), chat_id, chat_id);
        let first_raw: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(&path).await.unwrap()).unwrap();
        let first_created_at = first_raw["created_at"].as_str().unwrap().to_string();
        let first_updated_at = first_raw["updated_at"].as_str().unwrap().to_string();

        let mut second = test_snapshot(
            chat_id,
            "Second",
            vec![
                ChatMessage::new("user".to_string(), "hi".to_string()),
                ChatMessage::new("assistant".to_string(), "there".to_string()),
            ],
        );
        second.created_at = "2025-06-01T00:00:00Z".to_string();
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        save_trajectory_snapshot(gcx, second).await.unwrap();
        let second_raw: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(&path).await.unwrap()).unwrap();

        assert_eq!(first_created_at, "2024-01-01T00:00:00Z");
        assert_eq!(second_raw["created_at"].as_str().unwrap(), first_created_at);
        assert_ne!(second_raw["updated_at"].as_str().unwrap(), first_updated_at);
    }

    #[tokio::test]
    async fn resaving_child_without_root_id_updates_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let root_id = "layout-resave-root";
        let child_id = "subchat-layout-resave-child";

        let mut first = test_snapshot(
            child_id,
            "Child",
            vec![ChatMessage::new("user".to_string(), "hi".to_string())],
        );
        first.root_chat_id = Some(root_id.to_string());
        first.parent_id = Some(root_id.to_string());
        first.link_type = Some("subagent".to_string());
        save_trajectory_snapshot(gcx.clone(), first).await.unwrap();

        let mut second = test_snapshot(
            child_id,
            "Child",
            vec![
                ChatMessage::new("user".to_string(), "hi".to_string()),
                ChatMessage::new("assistant".to_string(), "there".to_string()),
            ],
        );
        second.root_chat_id = None;
        second.parent_id = None;
        save_trajectory_snapshot(gcx.clone(), second).await.unwrap();

        let nested = nested_trajectory_path(dir.path(), root_id, child_id);
        let duplicate = nested_trajectory_path(dir.path(), child_id, child_id);
        assert!(tokio::fs::try_exists(&nested).await.unwrap());
        assert!(
            !tokio::fs::try_exists(&duplicate).await.unwrap(),
            "a re-save without root_chat_id must update in place, not fork a duplicate file"
        );

        let loaded = load_trajectory_for_chat(gcx, child_id)
            .await
            .expect("child must still resolve");
        assert_eq!(loaded.messages.len(), 2);
        assert_same_path(&loaded.source_path, &nested);
    }

    #[tokio::test]
    async fn legacy_flat_trajectory_keeps_being_written_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let chat_id = "layout-legacy-chat";
        let flat = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        write_trajectory_file(&flat, chat_id, "Legacy", "2024-01-01T00:00:00Z").await;

        save_trajectory_snapshot(
            gcx.clone(),
            test_snapshot(
                chat_id,
                "Legacy Updated",
                vec![ChatMessage::new("user".to_string(), "hi".to_string())],
            ),
        )
        .await
        .unwrap();

        let saved: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(&flat).await.unwrap()).unwrap();
        assert_eq!(saved["title"], "Legacy Updated");
        let nested = nested_trajectory_path(dir.path(), chat_id, chat_id);
        assert!(
            !tokio::fs::try_exists(&nested).await.unwrap(),
            "legacy chats must not be duplicated into a folder"
        );
    }

    #[tokio::test]
    async fn nested_trajectory_is_indexed_and_resolvable_through_the_index() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let chat_id = "layout-indexed-chat";

        save_trajectory_snapshot(
            gcx.clone(),
            test_snapshot(
                chat_id,
                "Indexed",
                vec![ChatMessage::new("user".to_string(), "hi".to_string())],
            ),
        )
        .await
        .unwrap();

        AppState::from_gcx(gcx.clone())
            .await
            .chat
            .trajectory_index_coordinator
            .flush_all()
            .await
            .unwrap();

        let root = dir.path().join(".refact").join("trajectories");
        assert!(
            !tokio::fs::try_exists(root.join(chat_id).join("index.json"))
                .await
                .unwrap(),
            "index.json must not be created inside a chat folder"
        );

        let index = trajectory_index::read_trajectory_index(&root)
            .await
            .unwrap()
            .expect("root index should exist");
        let entry = index
            .entries
            .iter()
            .find(|entry| entry.id == chat_id)
            .expect("nested chat must be indexed");
        assert_eq!(entry.file_name, format!("{chat_id}/{chat_id}.json"));
        assert!(
            trajectory_index::trajectory_index_entry_is_fresh(&root, entry).await,
            "a nested index entry must not be treated as stale"
        );
        assert_eq!(
            trajectory_index::trajectory_file_path_for_entry(&root, entry),
            nested_trajectory_path(dir.path(), chat_id, chat_id)
        );
    }

    #[tokio::test]
    async fn id_mismatched_legacy_flat_slot_refuses_the_save() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let chat_id = "layout-squatted-chat";

        let root = dir.path().join(".refact").join("trajectories");
        tokio::fs::create_dir_all(&root).await.unwrap();
        tokio::fs::write(
            root.join(format!("{chat_id}.json")),
            serde_json::to_string(&serde_json::json!({
                "id": "some-other-chat",
                "title": "Squatter",
                "created_at": "2026-01-01T00:00:00Z",
                "messages": [],
            }))
            .unwrap(),
        )
        .await
        .unwrap();

        let result = save_trajectory_snapshot(
            gcx.clone(),
            test_snapshot(
                chat_id,
                "New",
                vec![ChatMessage::new("user".to_string(), "hi".to_string())],
            ),
        )
        .await;

        assert!(
            result.is_err(),
            "an id-mismatched legacy flat slot must refuse the save, not write elsewhere"
        );
        assert!(
            !tokio::fs::try_exists(nested_trajectory_path(dir.path(), chat_id, chat_id))
                .await
                .unwrap(),
            "refusal must not leave a nested copy behind"
        );
    }

    #[tokio::test]
    async fn internal_traces_are_not_written_into_the_index() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let root_id = "layout-trace-owner";
        let trace_id = "subchat-layout-trace";

        save_trajectory_snapshot(
            gcx.clone(),
            test_snapshot(
                root_id,
                "Owner",
                vec![ChatMessage::new("user".to_string(), "hi".to_string())],
            ),
        )
        .await
        .unwrap();

        let mut trace = test_snapshot(
            trace_id,
            "Trace",
            vec![ChatMessage::new("user".to_string(), "hi".to_string())],
        );
        trace.root_chat_id = Some(root_id.to_string());
        trace.link_type = Some(internal_trace_link_type("title_generation"));
        save_trajectory_snapshot(gcx.clone(), trace).await.unwrap();

        AppState::from_gcx(gcx.clone())
            .await
            .chat
            .trajectory_index_coordinator
            .flush_all()
            .await
            .unwrap();

        assert!(
            tokio::fs::try_exists(nested_trajectory_path(dir.path(), root_id, trace_id))
                .await
                .unwrap(),
            "the trace must still be written into the owning conversation folder"
        );

        let root = dir.path().join(".refact").join("trajectories");
        let index = trajectory_index::read_trajectory_index(&root)
            .await
            .unwrap()
            .expect("root index should exist");
        assert!(
            index.entries.iter().any(|entry| entry.id == root_id),
            "the owning chat stays indexed"
        );
        assert!(
            !index.entries.iter().any(|entry| entry.id == trace_id),
            "internal traces must not grow the index"
        );
    }

    fn write_temp_json(dir: &tempfile::TempDir, name: &str, contents: &str) -> PathBuf {
        let path = dir.path().join(name);
        std::fs::write(&path, contents).unwrap();
        path
    }

    #[test]
    fn top_level_link_type_classification_preserves_semantics() {
        let temp = tempfile::tempdir().unwrap();

        // Happy path: a top-level internal link_type is classified as an internal trace.
        assert!(parsed_top_level_link_type_is_internal(write_temp_json(
            &temp,
            "internal.json",
            r#"{"id":"a","link_type":"internal:title_generation","messages":[]}"#,
        )));

        // A link_type that is not the internal one.
        assert!(!parsed_top_level_link_type_is_internal(write_temp_json(
            &temp,
            "subagent.json",
            r#"{"id":"a","link_type":"subagent","messages":[]}"#,
        )));

        // No link_type field at all.
        assert!(!parsed_top_level_link_type_is_internal(write_temp_json(
            &temp,
            "missing.json",
            r#"{"id":"a","messages":[]}"#,
        )));

        // A null link_type is treated as absent, not internal.
        assert!(!parsed_top_level_link_type_is_internal(write_temp_json(
            &temp,
            "null.json",
            r#"{"id":"a","link_type":null}"#,
        )));

        // Not valid JSON.
        assert!(!parsed_top_level_link_type_is_internal(write_temp_json(
            &temp,
            "corrupt.json",
            "{not json at all",
        )));

        // A truncated document whose link_type *is* internal must still be rejected, so that a
        // torn write is never mistaken for a complete internal trace and pruned.
        assert!(!parsed_top_level_link_type_is_internal(write_temp_json(
            &temp,
            "truncated.json",
            r#"{"link_type":"internal:broken""#,
        )));

        // Valid JSON whose top level is not a map.
        assert!(!parsed_top_level_link_type_is_internal(write_temp_json(
            &temp,
            "array.json",
            r#"["link_type","internal:title_generation"]"#,
        )));
        assert!(!parsed_top_level_link_type_is_internal(write_temp_json(
            &temp,
            "scalar.json",
            r#""internal:title_generation""#,
        )));

        // A nested link_type must not be read as a top-level one.
        assert!(!parsed_top_level_link_type_is_internal(write_temp_json(
            &temp,
            "nested.json",
            r#"{"messages":[{"role":"user","content":"\"link_type\": \"internal:spoof\""}]}"#,
        )));

        // A missing file, and a directory, are both "not an internal trace".
        assert!(!parsed_top_level_link_type_is_internal(
            temp.path().join("does-not-exist.json")
        ));
        assert!(!parsed_top_level_link_type_is_internal(
            temp.path().to_path_buf()
        ));
    }

    #[tokio::test]
    async fn internal_trace_pruning_keeps_newest_and_preserves_displayable_files() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let displayable = dir.join("displayable.json");
        tokio::fs::write(
            &displayable,
            serde_json::json!({"id":"displayable","link_type":"subagent"}).to_string(),
        )
        .await
        .unwrap();
        for index in 0..4 {
            let path = dir.join(format!("internal-{index}.json"));
            let payload = if index == 0 {
                format!(
                    "{{\"id\":\"internal-0\",\"messages\":[{{\"role\":\"user\",\"content\":\"{}\"}}],\"link_type\":\"internal:title_generation\"}}",
                    "x".repeat((64 * 1024) + 1024)
                )
            } else {
                serde_json::json!({
                    "id": format!("internal-{index}"),
                    "messages": [{"role":"user","content":"trace"}],
                    "link_type": "internal:title_generation"
                })
                .to_string()
            };
            tokio::fs::write(&path, payload).await.unwrap();
            let modified = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(index + 1);
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(modified)
                .unwrap();
        }

        let removed = prune_internal_traces_in_folder(dir, 2).await.unwrap();

        assert_eq!(removed, 2);
        assert!(displayable.exists());
        assert!(!dir.join("internal-0.json").exists());
        assert!(!dir.join("internal-1.json").exists());
        assert!(dir.join("internal-2.json").exists());
        assert!(dir.join("internal-3.json").exists());
    }

    #[tokio::test]
    async fn internal_trace_pruning_ignores_message_content_and_invalid_json() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let user_trajectory = dir.join("user.json");
        let corrupt = dir.join("corrupt.json");
        let truncated = dir.join("truncated.json");
        let old_trace = dir.join("old-trace.json");
        let new_trace = dir.join("new-trace.json");

        tokio::fs::write(
            &user_trajectory,
            serde_json::json!({
                "id": "user",
                "messages": [{"role": "user", "content": "\"link_type\": \"internal:spoof\""}]
            })
            .to_string(),
        )
        .await
        .unwrap();
        tokio::fs::write(&corrupt, "{\"link_type\":\"internal:broken\"")
            .await
            .unwrap();
        tokio::fs::write(&truncated, "{\"messages\":[")
            .await
            .unwrap();
        for (path, id, modified_secs) in
            [(&old_trace, "old-trace", 1), (&new_trace, "new-trace", 2)]
        {
            tokio::fs::write(
                path,
                serde_json::json!({
                    "id": id,
                    "link_type": "internal:title_generation",
                    "messages": []
                })
                .to_string(),
            )
            .await
            .unwrap();
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(modified_secs))
                .unwrap();
        }

        let removed = prune_internal_traces_in_folder(dir, 1).await.unwrap();

        assert_eq!(removed, 1);
        assert!(user_trajectory.exists());
        assert!(corrupt.exists());
        assert!(truncated.exists());
        assert!(!old_trace.exists());
        assert!(new_trace.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn internal_trace_pruning_skips_symlinked_entries() {
        let temp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let outside_trace = outside.path().join("outside.json");
        let real_trace = dir.join("real.json");
        tokio::fs::write(
            &outside_trace,
            serde_json::json!({"id": "outside", "link_type": "internal:test"}).to_string(),
        )
        .await
        .unwrap();
        tokio::fs::write(
            &real_trace,
            serde_json::json!({"id": "real", "link_type": "internal:test"}).to_string(),
        )
        .await
        .unwrap();
        std::os::unix::fs::symlink(&outside_trace, dir.join("linked.json")).unwrap();

        let removed = prune_internal_traces_in_folder(dir, 0).await.unwrap();

        assert_eq!(removed, 1);
        assert!(!real_trace.exists());
        assert!(outside_trace.exists());
        assert!(dir.join("linked.json").exists());
    }

    #[test]
    fn index_entry_file_names_accept_one_folder_level_only() {
        assert!(trajectory_index::index_entry_file_name_is_valid("a.json"));
        assert!(trajectory_index::index_entry_file_name_is_valid(
            "root/a.json"
        ));
        assert!(!trajectory_index::index_entry_file_name_is_valid(
            "a/b/c.json"
        ));
        assert!(!trajectory_index::index_entry_file_name_is_valid(
            "../a.json"
        ));
        assert!(!trajectory_index::index_entry_file_name_is_valid(
            "root/index.json"
        ));
        assert!(!trajectory_index::index_entry_file_name_is_valid("a.txt"));
        assert!(!trajectory_index::index_entry_file_name_is_valid(
            "C:/evil.json"
        ));
        assert!(!trajectory_index::index_entry_file_name_is_valid(
            "/etc/evil.json"
        ));
    }

    #[test]
    fn internal_trace_events_are_not_displayable_chats() {
        let event_with_link_type = |link_type: Option<String>| -> TrajectoryEvent {
            let mut value = serde_json::json!({
                "type": "trajectory_updated",
                "id": "trace-chat",
            });
            if let Some(link_type) = link_type {
                value["link_type"] = serde_json::Value::String(link_type);
            }
            serde_json::from_value(value).unwrap()
        };

        assert!(!trajectory_event_is_displayable_chat(
            &event_with_link_type(Some(internal_trace_link_type("title_generation")))
        ));
        assert!(trajectory_event_is_displayable_chat(&event_with_link_type(
            None
        )));
    }

    #[tokio::test]
    async fn task_agent_index_stays_in_its_own_agent_folder() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let agent_dir = dir
            .path()
            .join(".refact")
            .join("tasks")
            .join("task-index-scope")
            .join("trajectories")
            .join("agents")
            .join("agent-7");
        tokio::fs::create_dir_all(&agent_dir).await.unwrap();

        let resolved = index_dir_for_trajectory_file(gcx, &agent_dir.join("agent-chat.json"))
            .await
            .expect("index dir must resolve");

        assert_eq!(
            resolved, agent_dir,
            "a task agent index must not be relocated to the shared agents/ folder"
        );
    }

    #[tokio::test]
    async fn remove_stale_entries_targets_only_the_owning_index_directory() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;

        let root_dir = dir.path().join(".refact").join("trajectories");
        let task_dir = dir
            .path()
            .join(".refact")
            .join("tasks")
            .join("task-1")
            .join("trajectories");
        tokio::fs::create_dir_all(&root_dir).await.unwrap();
        tokio::fs::create_dir_all(&task_dir).await.unwrap();

        let stale_id = "scoped-stale-entry-chat";
        let stale_path = root_dir.join(format!("{stale_id}.json"));
        let stale_value = serde_json::json!({
            "id": stale_id,
            "title": "Stale",
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:01Z",
            "model": "test-model",
            "mode": "agent",
            "tool_use": "agent",
            "messages": []
        });
        tokio::fs::write(&stale_path, stale_value.to_string())
            .await
            .unwrap();
        trajectory_index::upsert_trajectory_index_entry_from_owned_value_with_rollout(
            &app.chat.trajectory_index_coordinator,
            &root_dir,
            &stale_path,
            stale_value,
            None,
        )
        .await
        .unwrap();
        tokio::fs::remove_file(&stale_path).await.unwrap();

        let fresh_id = "other-dir-chat";
        let fresh_path = task_dir.join(format!("{fresh_id}.json"));
        let fresh_value = serde_json::json!({
            "id": fresh_id,
            "title": "Fresh",
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:01Z",
            "model": "test-model",
            "mode": "agent",
            "tool_use": "agent",
            "messages": []
        });
        tokio::fs::write(&fresh_path, fresh_value.to_string())
            .await
            .unwrap();
        trajectory_index::upsert_trajectory_index_entry_from_owned_value_with_rollout(
            &app.chat.trajectory_index_coordinator,
            &task_dir,
            &fresh_path,
            fresh_value,
            None,
        )
        .await
        .unwrap();

        remove_stale_trajectory_index_entries(gcx.clone(), stale_id).await;

        let root_entries = trajectory_index::list_trajectory_entries_with_rollout_for(
            &app.chat.trajectory_index_coordinator,
            &root_dir,
            None,
            trajectory_index::TrajectoryIndexListingCaller::StaleEntryCleanup,
        )
        .await
        .unwrap();
        let task_entries = trajectory_index::list_trajectory_entries_with_rollout_for(
            &app.chat.trajectory_index_coordinator,
            &task_dir,
            None,
            trajectory_index::TrajectoryIndexListingCaller::StaleEntryCleanup,
        )
        .await
        .unwrap();

        assert!(root_entries.iter().all(|entry| entry.id != stale_id));
        assert_eq!(task_entries.len(), 1);
        assert_eq!(task_entries[0].id, fresh_id);
    }

    fn listing_calls_for(
        app: &AppState,
        caller: trajectory_index::TrajectoryIndexListingCaller,
    ) -> u64 {
        app.chat
            .trajectory_index_coordinator
            .listing_counters_for_test()
            .calls_by_caller
            .iter()
            .find(|(name, _)| *name == caller.as_str())
            .map(|(_, calls)| *calls)
            .unwrap_or(0)
    }

    async fn seed_agent_task_dirs(workspace: &Path, count: usize) -> Vec<PathBuf> {
        let mut dirs = Vec::with_capacity(count);
        for number in 0..count {
            let dir = workspace
                .join(".refact")
                .join("tasks")
                .join(format!("task-{number}"))
                .join("trajectories")
                .join("agents");
            let id = format!("agent-chat-{number}");
            write_trajectory_file(
                &dir.join(format!("{id}.json")),
                &id,
                "Agent",
                "2024-01-01T00:00:01Z",
            )
            .await;
            dirs.push(dir);
        }
        dirs
    }

    #[tokio::test]
    async fn direct_chat_path_lookup_does_not_list_or_rebuild_index() {
        for own_folder in [false, true] {
            let workspace = tempfile::tempdir().unwrap();
            let (gcx, app) = make_app_with_workspace(workspace.path()).await;
            let chat_id = "direct-with-broken-index";
            let root = workspace.path().join(".refact/trajectories");
            let expected = if own_folder {
                root.join(chat_id).join(format!("{chat_id}.json"))
            } else {
                root.join(format!("{chat_id}.json"))
            };
            write_trajectory_file(&expected, chat_id, "Direct", "2024-01-01T00:00:01Z").await;
            let index_path = root.join(trajectory_index::TRAJECTORY_INDEX_FILE);
            let broken_index = "{broken index";
            tokio::fs::write(&index_path, broken_index).await.unwrap();
            let before = listing_calls_for(
                &app,
                trajectory_index::TrajectoryIndexListingCaller::ChatPathLookup,
            );

            let found = find_trajectory_file(gcx.clone(), chat_id).await.unwrap();

            assert_same_path(&found.path, &expected);
            assert_eq!(found.json["title"], "Direct");
            let normal = find_normal_trajectory_file(gcx.clone(), chat_id)
                .await
                .unwrap();
            assert_same_path(&normal.path, &expected);
            assert_eq!(
                listing_calls_for(
                    &app,
                    trajectory_index::TrajectoryIndexListingCaller::ChatPathLookup,
                ),
                before
            );
            assert_eq!(
                tokio::fs::read_to_string(&index_path).await.unwrap(),
                broken_index
            );
            let normal_dirs = get_all_trajectories_dirs(gcx).await;
            assert_eq!(
                app.chat
                    .trajectory_index_coordinator
                    .unsynced_directories(&normal_dirs),
                normal_dirs
            );
        }
    }

    #[tokio::test]
    async fn chat_path_lookup_preserves_flat_own_folder_and_indexed_priority() {
        let workspace = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(workspace.path()).await;
        let chat_id = "direct-priority";
        let root = workspace.path().join(".refact/trajectories");
        let flat = root.join(format!("{chat_id}.json"));
        let own = root.join(chat_id).join(format!("{chat_id}.json"));
        let indexed = root.join("other-root").join(format!("{chat_id}.json"));
        let task = workspace
            .path()
            .join(".refact/tasks/priority-task/trajectories/agents")
            .join(format!("{chat_id}.json"));
        for path in [&flat, &own, &indexed, &task] {
            write_trajectory_file(path, chat_id, "Valid", "2024-01-01T00:00:01Z").await;
        }

        assert_same_optional_path(find_trajectory_path(gcx.clone(), chat_id).await, &flat);
        tokio::fs::write(&flat, "{corrupt").await.unwrap();
        assert_same_optional_path(find_trajectory_path(gcx.clone(), chat_id).await, &own);
        tokio::fs::write(&own, "{corrupt").await.unwrap();
        assert_same_optional_path(find_trajectory_path(gcx.clone(), chat_id).await, &indexed);
        tokio::fs::write(&indexed, "{corrupt").await.unwrap();
        assert_same_optional_path(find_trajectory_path(gcx, chat_id).await, &task);
    }

    #[tokio::test]
    async fn chat_path_lookup_still_finds_chat_in_unsynced_dir() {
        let workspace = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(workspace.path()).await;
        write_trajectory_file(
            &workspace
                .path()
                .join(".refact")
                .join("trajectories")
                .join("root-chat.json"),
            "root-chat",
            "Root",
            "2024-01-01T00:00:01Z",
        )
        .await;
        let chat_id = "unsynced-agent-chat";
        let task_dir = workspace
            .path()
            .join(".refact")
            .join("tasks")
            .join("task-1")
            .join("trajectories")
            .join("agents");
        let expected = task_dir.join(format!("{chat_id}.json"));
        write_trajectory_file(&expected, chat_id, "Agent", "2024-01-01T00:00:01Z").await;

        let dirs = list_trajectory_dirs(&gcx).await;
        assert!(!app
            .chat
            .trajectory_index_coordinator
            .unsynced_directories(&dirs)
            .is_empty());
        let normal_dirs = get_all_trajectories_dirs(gcx.clone()).await.len() as u64;
        let before = listing_calls_for(
            &app,
            trajectory_index::TrajectoryIndexListingCaller::ChatPathLookup,
        );

        let found = find_trajectory_path(gcx.clone(), chat_id)
            .await
            .expect("an unsynced directory must still be searched");
        let swept = listing_calls_for(
            &app,
            trajectory_index::TrajectoryIndexListingCaller::ChatPathLookup,
        ) - before;

        assert_eq!(
            tokio::fs::canonicalize(&found).await.unwrap(),
            tokio::fs::canonicalize(&expected).await.unwrap()
        );
        assert!(
            swept > normal_dirs,
            "the directory the map cannot answer for must still be listed"
        );
    }

    #[tokio::test]
    async fn missing_chat_lookup_does_not_reconcile_unrelated_task_indexes() {
        let workspace = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(workspace.path()).await;
        let dirs = seed_agent_task_dirs(workspace.path(), 1).await;
        assert_eq!(dirs.len(), 1);
        for dir in &dirs {
            assert!(dir.is_dir());
            assert!(!dir.join("index.json").exists());
        }
        assert!(find_trajectory_path(gcx, "missing-agent-chat")
            .await
            .is_none());
        for dir in dirs {
            assert!(
                !dir.join("index.json").exists(),
                "a missing chat lookup must not rebuild an unrelated task index"
            );
        }
    }

    #[cfg(feature = "perf-tests")]
    #[tokio::test]
    async fn perf_trajectory_lookup_many_unrelated_dirs() {
        let workspace = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(workspace.path()).await;
        let dirs = seed_agent_task_dirs(workspace.path(), 2000).await;
        let chat_id = "perf-normal-chat";
        let path = workspace
            .path()
            .join(".refact/trajectories")
            .join(chat_id)
            .join(format!("{chat_id}.json"));
        write_trajectory_file(&path, chat_id, "Normal", "2024-01-01T00:00:01Z").await;
        for number in 0..1000 {
            std::fs::create_dir_all(
                workspace
                    .path()
                    .join(".refact/trajectories")
                    .join(format!("unrelated-{number}")),
            )
            .unwrap();
        }
        let started = Instant::now();
        assert_eq!(
            index_dir_for_trajectory_file(gcx.clone(), &path).await,
            path.parent().and_then(Path::parent).map(Path::to_path_buf)
        );
        eprintln!(
            "trajectory_perf index_root_us={}",
            started.elapsed().as_micros()
        );
        let started = Instant::now();
        assert!(find_trajectory_or_buddy_file(gcx.clone(), chat_id)
            .await
            .is_some());
        eprintln!(
            "trajectory_perf restore_hit_us={}",
            started.elapsed().as_micros()
        );
        let started = Instant::now();
        assert!(
            find_trajectory_or_buddy_file(gcx.clone(), "perf-missing-chat")
                .await
                .is_none()
        );
        eprintln!(
            "trajectory_perf restore_miss_us={}",
            started.elapsed().as_micros()
        );
        let started = Instant::now();
        assert!(find_trajectory_file(gcx, "perf-missing-chat")
            .await
            .is_none());
        eprintln!(
            "trajectory_perf path_miss_us={} task_dirs={}",
            started.elapsed().as_micros(),
            dirs.len()
        );
    }

    // Clears the process-wide metadata cache, so it must not run beside the tests that read it.

    #[test]
    fn internal_traces_are_not_displayable_chats() {
        let internal: TrajectoryListData = serde_json::from_value(serde_json::json!({
            "id": "internal-1",
            "updated_at": "2024-01-01T00:00:00Z",
            "mode": "agent",
            "link_type": "internal:title_generation"
        }))
        .unwrap();
        assert!(!trajectory_list_data_is_displayable_chat(&internal));

        let plain: TrajectoryListData = serde_json::from_value(serde_json::json!({
            "id": "plain-1",
            "updated_at": "2024-01-01T00:00:00Z",
            "mode": "agent"
        }))
        .unwrap();
        assert!(trajectory_list_data_is_displayable_chat(&plain));
    }

    fn test_snapshot(chat_id: &str, title: &str, messages: Vec<ChatMessage>) -> TrajectorySnapshot {
        TrajectorySnapshot {
            model_contract_version: refact_chat_api::CURRENT_MODEL_CONTRACT_VERSION,
            allow_mcp_tools: true,
            allow_skills_tools: true,
            generation_baseline: None,
            persistence: None,
            recovery: None,
            recovery_policy: None,
            pending_questions: Vec::new(),
            native_decision_receipts: Vec::new(),
            goal: None,
            goal_ledger: Vec::new(),
            pending_deliveries: Vec::new(),
            dropped_deliveries: Vec::new(),
            goal_verification_blocked_until_ms: None,
            pending_browser_decision: None,
            chat_id: chat_id.to_string(),
            title: title.to_string(),
            model: "model".to_string(),
            mode: "agent".to_string(),
            tool_use: "agent".to_string(),
            messages,
            created_at: "2024-01-01T00:00:00Z".to_string(),
            boost_reasoning: Some(false),
            context_tokens_cap: None,
            auto_compression_cap: None,
            auto_compression_cap_pending: false,
            include_project_info: true,
            is_title_generated: true,
            auto_approve_editing_tools: false,
            auto_approve_dangerous_commands: false,
            autonomous_no_confirm: false,
            version: 1,
            task_meta: None,
            worktree: None,
            parent_id: None,
            link_type: None,
            root_chat_id: None,
            created_by: None,
            reasoning_effort: None,
            thinking_budget: None,
            temperature: None,
            frequency_penalty: None,
            max_tokens: None,
            parallel_tool_calls: None,
            previous_response_id: None,
            sent_provider_history: None,
            codex_developer_instructions: true,
            active_skill: None,
            active_skills: None,
            auto_enrichment_enabled: None,
            code_mode_enabled: None,
            buddy_meta: None,
            auto_compact_enabled: None,
            frozen_request_prefix: None,
            claude_code_identity: None,
            reactive_compact_attempts: None,
            wake_up_at: None,
            waiting_for_card_ids: Vec::new(),
            app_workspace: None,
            admission_scope: None,
            empty_prompt_governance: None,
        }
    }

    async fn wait_for_trajectory_event(
        rx: &mut broadcast::Receiver<TrajectoryEvent>,
        id: &str,
    ) -> TrajectoryEvent {
        // Generous timeout: file-watcher notify events can be delayed under
        // heavy parallel test load (notify backend + tokio scheduler contention),
        // especially on macOS CI where FSEvents delivery can lag under cargo test load.
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            loop {
                match rx.recv().await {
                    Ok(event) if event.id == id => return event,
                    Ok(_) => continue,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(err) => panic!("trajectory event channel closed: {}", err),
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for trajectory event {id}"))
    }

    async fn drain_trajectory_events(rx: &mut broadcast::Receiver<TrajectoryEvent>) {
        loop {
            match tokio::time::timeout(std::time::Duration::from_millis(50), rx.recv()).await {
                Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(broadcast::error::RecvError::Closed)) | Err(_) => break,
            }
        }
    }

    async fn assert_no_trajectory_event_for(
        rx: &mut broadcast::Receiver<TrajectoryEvent>,
        duration: std::time::Duration,
    ) {
        match tokio::time::timeout(duration, rx.recv()).await {
            Err(_) | Ok(Err(broadcast::error::RecvError::Closed)) => {}
            Ok(Ok(event)) => panic!("unexpected trajectory event: {:?}", event),
            Ok(Err(broadcast::error::RecvError::Lagged(skipped))) => {
                panic!("unexpected trajectory event lag, skipped {skipped}")
            }
        }
    }

    async fn assert_no_chat_event_for(
        rx: &mut broadcast::Receiver<Arc<String>>,
        duration: std::time::Duration,
    ) {
        match tokio::time::timeout(duration, rx.recv()).await {
            Err(_) | Ok(Err(broadcast::error::RecvError::Closed)) => {}
            Ok(Ok(event)) => panic!("unexpected chat event: {event}"),
            Ok(Err(broadcast::error::RecvError::Lagged(skipped))) => {
                panic!("unexpected chat event lag, skipped {skipped}")
            }
        }
    }

    async fn wait_for_file_title(path: &Path, expected_title: &str) {
        let mut last_title = None;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Ok(content) = tokio::fs::read_to_string(path).await {
                    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&content) {
                        last_title = json
                            .get("title")
                            .and_then(|value| value.as_str())
                            .map(ToString::to_string);
                        let generated = json
                            .get("isTitleGenerated")
                            .and_then(|value| value.as_bool())
                            .unwrap_or(false);
                        if last_title.as_deref() == Some(expected_title) && generated {
                            return;
                        }
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "timed out waiting for title {expected_title:?}, last title was {:?}",
                last_title
            )
        });
    }

    async fn wait_for_session_title(session_arc: &Arc<AMutex<ChatSession>>, expected_title: &str) {
        let mut last_title = None;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                {
                    let session = session_arc.lock().await;
                    last_title = Some(session.thread.title.clone());
                    if session.thread.title == expected_title && session.thread.is_title_generated {
                        return;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "timed out waiting for session title {expected_title:?}, last title was {:?}",
                last_title
            )
        });
    }

    fn trajectory_worktree_sample_with_id(id: &str) -> WorktreeMeta {
        WorktreeMeta {
            id: id.to_string(),
            kind: "task_agent".to_string(),
            root: std::path::PathBuf::from("/tmp/refact-wt"),
            source_workspace_root: std::path::PathBuf::from("/tmp/refact-src"),
            repo_root: std::path::PathBuf::from("/tmp/refact-src"),
            branch: Some("refact/task/card".to_string()),
            base_branch: Some("main".to_string()),
            base_commit: Some("abc123".to_string()),
            task_id: Some("task-1".to_string()),
            card_id: Some("card-1".to_string()),
            agent_id: Some("agent-1".to_string()),
            enforce: true,
        }
    }

    #[serial(trajectory_perf)]
    #[tokio::test]
    async fn watcher_picks_up_external_edit_to_task_planner_trajectory() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let mut rx = app.chat.trajectory_events_tx.subscribe();

        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let watcher = TestTrajectoryWatcher(Some(spawn_trajectory_watcher(
            gcx.clone(),
            Some(ready_tx),
            None,
        )));
        wait_for_watcher_start(ready_rx, &dir.path().join(".refact").join("tasks")).await;
        drain_trajectory_events(&mut rx).await;

        let chat_id = "planner-watch-chat";
        let path = dir
            .path()
            .join(".refact")
            .join("tasks")
            .join("task-watch")
            .join("trajectories")
            .join("planner")
            .join(format!("{}.json", chat_id));
        write_trajectory_file(&path, chat_id, "Planner Watch", "2024-01-01T00:00:01Z").await;
        if cfg!(target_os = "macos") {
            process_trajectory_change_for_source(
                gcx.clone(),
                chat_id,
                false,
                Some(trajectory_source_identity_from_path(
                    &path,
                    &get_all_task_roots(gcx.clone()).await,
                )),
            )
            .await;
        }

        let event = wait_for_trajectory_event(&mut rx, chat_id).await;
        assert_eq!(event.event_type, "updated");
        assert_eq!(event.title.as_deref(), Some("Planner Watch"));
        watcher.stop().await;
    }

    #[test]
    fn trajectory_dispatch_ignores_generated_index_files() {
        let dir = tempfile::tempdir().unwrap();
        let task_root = dir.path().join(".refact").join("tasks");
        std::fs::create_dir_all(&task_root).unwrap();
        let task_index = task_root
            .join("task-index")
            .join("trajectories")
            .join("agents")
            .join("agent-1")
            .join("index.json");
        let task_chat = task_index.with_file_name("chat-1.json");
        let normal_index = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join("index.json");

        assert!(!should_dispatch_trajectory_path(
            &task_index,
            &[task_root.clone()]
        ));
        assert!(!should_dispatch_trajectory_path(
            &normal_index,
            &[task_root.clone()]
        ));
        assert!(should_dispatch_trajectory_path(&task_chat, &[task_root]));
    }

    #[serial(trajectory_perf)]
    #[tokio::test]
    async fn watcher_picks_up_new_task_dir_created_after_startup() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let mut rx = app.chat.trajectory_events_tx.subscribe();

        let (ready_tx, mut ready_rx) = tokio::sync::oneshot::channel();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let watcher = TestTrajectoryWatcher(Some(spawn_trajectory_watcher(
            gcx.clone(),
            Some(ready_tx),
            Some(TrajectoryWatcherRegistrationGate {
                entered: entered_tx,
                release: release_rx,
            }),
        )));
        tokio::time::timeout(Duration::from_secs(60), entered_rx)
            .await
            .expect("trajectory watcher did not enter registration gate")
            .expect("trajectory watcher exited before registration gate");
        assert!(
            futures::poll!(&mut ready_rx).is_pending(),
            "registration readiness must remain pending until watch registration completes"
        );
        release_tx.send(()).unwrap();
        let task_root = dir.path().join(".refact").join("tasks");
        wait_for_watcher_start(ready_rx, &task_root).await;
        assert!(!task_root.join("task-created-later").exists());
        drain_trajectory_events(&mut rx).await;

        let chat_id = "new-task-agent-chat";
        let path = dir
            .path()
            .join(".refact")
            .join("tasks")
            .join("task-created-later")
            .join("trajectories")
            .join("agents")
            .join("agent-1")
            .join(format!("{}.json", chat_id));
        write_trajectory_file(&path, chat_id, "New Task Agent", "2024-01-01T00:00:02Z").await;
        if cfg!(target_os = "macos") {
            process_trajectory_change_for_source(
                gcx.clone(),
                chat_id,
                false,
                Some(trajectory_source_identity_from_path(
                    &path,
                    &get_all_task_roots(gcx.clone()).await,
                )),
            )
            .await;
        }

        let event = wait_for_trajectory_event(&mut rx, chat_id).await;
        assert_eq!(event.event_type, "updated");
        assert_eq!(event.title.as_deref(), Some("New Task Agent"));
        watcher.stop().await;
    }

    #[tokio::test]
    async fn paginated_list_includes_task_planner_and_agent_trajectories() {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let root = dir.path().join(".refact");

        write_trajectory_file(
            &root.join("trajectories").join("project-chat.json"),
            "project-chat",
            "Project Chat",
            "2024-01-01T00:00:03Z",
        )
        .await;
        write_trajectory_file(
            &root
                .join("tasks")
                .join("task-list")
                .join("trajectories")
                .join("planner")
                .join("planner-chat.json"),
            "planner-chat",
            "Planner Chat",
            "2024-01-01T00:00:02Z",
        )
        .await;
        write_trajectory_file(
            &root
                .join("tasks")
                .join("task-list")
                .join("trajectories")
                .join("agents")
                .join("agent-1")
                .join("agent-chat.json"),
            "agent-chat",
            "Agent Chat",
            "2024-01-01T00:00:01Z",
        )
        .await;

        let response = handle_v1_trajectories_list(
            State(app),
            axum::extract::Query(TrajectoriesListQuery {
                limit: Some(10),
                cursor: None,
                displayable_only: None,
            }),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let items = payload["items"].as_array().unwrap();
        let ids: std::collections::HashSet<_> = items
            .iter()
            .filter_map(|item| item["id"].as_str())
            .collect();

        assert_eq!(payload["total_count"].as_u64(), Some(3));
        assert!(ids.contains("project-chat"));
        assert!(ids.contains("planner-chat"));
        assert!(ids.contains("agent-chat"));

        let planner = items
            .iter()
            .find(|item| item["id"].as_str() == Some("planner-chat"))
            .unwrap();
        assert_eq!(planner["task_id"].as_str(), Some("task-list"));
        assert_eq!(planner["task_role"].as_str(), Some("planner"));

        let agent = items
            .iter()
            .find(|item| item["id"].as_str() == Some("agent-chat"))
            .unwrap();
        assert_eq!(agent["task_id"].as_str(), Some("task-list"));
        assert_eq!(agent["task_role"].as_str(), Some("agents"));
        assert_eq!(agent["agent_id"].as_str(), Some("agent-1"));
    }

    #[tokio::test]
    async fn listed_chats_carry_stable_distinct_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let trajectories = dir.path().join(".refact").join("trajectories");
        for (id, at) in [("alias-a", "2024-01-01T00:00:01Z"), ("alias-b", "2024-01-01T00:00:02Z")] {
            write_trajectory_file(&trajectories.join(format!("{id}.json")), id, id, at).await;
        }
        let first = list_trajectories_page(app.clone(), 10, None, true).await.unwrap();
        let aliases: std::collections::HashMap<String, String> = first
            .items
            .iter()
            .map(|item| (item.id.clone(), item.alias.clone().expect("every listed chat has an alias")))
            .collect();
        assert_eq!(aliases.len(), 2);
        assert_ne!(aliases["alias-a"], aliases["alias-b"]);
        assert!(aliases.values().all(|alias| crate::chat::alias::looks_like_alias(alias)));
        let again = list_trajectories_page(app, 10, None, true).await.unwrap();
        for item in &again.items {
            assert_eq!(item.alias.as_ref(), aliases.get(&item.id), "an alias never changes");
        }
        assert_eq!(
            crate::chat::alias::resolve(dir.path(), &aliases["alias-a"]).await.as_deref(),
            Some("alias-a"),
            "the listed alias is the one tools resolve"
        );
    }

    #[tokio::test]
    async fn access_filter_precedes_pagination_totals_and_live_overlay() {
        let dir = tempfile::tempdir().unwrap();
        let (_, app) = make_app_with_workspace(dir.path()).await;
        for (id, seconds) in [("denied", 3), ("allowed-a", 2), ("allowed-b", 1)] {
            write_trajectory_file(
                &nested_trajectory_path(dir.path(), id, id),
                id,
                id,
                &format!("2024-01-01T00:00:0{seconds}Z"),
            )
            .await;
        }
        let live_id = "denied-live";
        let mut live = ChatSession::new(live_id.into());
        live.add_message(ChatMessage::new("user".into(), "unpublished".into()));
        app.chat
            .sessions
            .write()
            .await
            .insert(live_id.into(), Arc::new(AMutex::new(live)));
        let caller = trajectory_index::TrajectoryIndexListingCaller::Sidebar;
        let unfiltered = list_trajectories_page_for(app.clone(), 10, None, false, caller)
            .await
            .unwrap();
        assert_eq!(unfiltered.total_count, 4);
        assert!(unfiltered.items.iter().any(|row| row.id == live_id));

        let allowed = |id: &str| id.starts_with("allowed-");
        let first =
            list_trajectories_page_for_with_filter(app.clone(), 1, None, false, caller, allowed)
                .await
                .unwrap();
        assert_eq!(first.total_count, 2);
        assert_eq!(first.items.len(), 1);
        assert_eq!(first.items[0].id, "allowed-a");
        assert!(first.has_more);
        let cursor = first.next_cursor.unwrap();
        assert_eq!(decode_cursor(&cursor).unwrap().1, "allowed-a");
        let second =
            list_trajectories_page_for_with_filter(app, 1, Some(cursor), false, caller, allowed)
                .await
                .unwrap();
        assert_eq!(second.total_count, 2);
        assert_eq!(second.items.len(), 1);
        assert_eq!(second.items[0].id, "allowed-b");
        assert!(!second.has_more);
        assert!(second.next_cursor.is_none());
    }

    #[tokio::test]
    async fn paginated_list_displayable_only_filters_task_and_subagent_trajectories() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let root = dir.path().join(".refact");

        write_trajectory_file(
            &root.join("trajectories").join("project-chat.json"),
            "project-chat",
            "Project Chat",
            "2024-01-01T00:00:05Z",
        )
        .await;

        let subagent_path = root.join("trajectories").join("subagent-chat.json");
        let mut subagent =
            sample_trajectory("subagent-chat", "Subagent Chat", "2024-01-01T00:00:04Z");
        subagent["parent_id"] = json!("project-chat");
        subagent["link_type"] = json!("subagent");
        tokio::fs::create_dir_all(subagent_path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&subagent_path, serde_json::to_string(&subagent).unwrap())
            .await
            .unwrap();

        let planner_path = root
            .join("tasks")
            .join("task-list")
            .join("trajectories")
            .join("planner")
            .join("planner-chat.json");
        let mut planner =
            sample_trajectory("planner-chat", "Planner Chat", "2024-01-01T00:00:035Z");
        planner["mode"] = json!("task_planner");
        planner["task_meta"] = json!({ "task_id": "task-list", "role": "planner" });
        tokio::fs::create_dir_all(planner_path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&planner_path, serde_json::to_string(&planner).unwrap())
            .await
            .unwrap();

        let review_path = root
            .join("tasks")
            .join("task-list")
            .join("trajectories")
            .join("planner")
            .join("review-chat.json");
        let mut review = sample_trajectory("review-chat", "Review Chat", "2024-01-01T00:00:045Z");
        review["mode"] = json!("review");
        review["parent_id"] = json!("planner-chat");
        review["link_type"] = json!("mode_transition");
        review["task_meta"] = json!({ "task_id": "task-list", "role": "planner" });
        tokio::fs::write(&review_path, serde_json::to_string(&review).unwrap())
            .await
            .unwrap();

        let task_path = root
            .join("trajectories")
            .join("legacy-task-agent-chat.json");
        let mut legacy_task = sample_trajectory(
            "legacy-task-agent-chat",
            "Legacy Task Agent Chat",
            "2024-01-01T00:00:02Z",
        );
        legacy_task["mode"] = json!("task_agent");
        tokio::fs::write(&task_path, serde_json::to_string(&legacy_task).unwrap())
            .await
            .unwrap();

        let buddy_path = root.join("trajectories").join("buddy-chat.json");
        let mut buddy = sample_trajectory("buddy-chat", "Buddy Chat", "2024-01-01T00:00:015Z");
        buddy["buddy_meta"] = json!({ "is_buddy_chat": true });
        tokio::fs::write(&buddy_path, serde_json::to_string(&buddy).unwrap())
            .await
            .unwrap();

        let missing_link_path = root.join("trajectories").join("missing-link-child.json");
        let mut missing_link_child = sample_trajectory(
            "missing-link-child",
            "Missing Link Child",
            "2024-01-01T00:00:01Z",
        );
        missing_link_child["parent_id"] = json!("project-chat");
        tokio::fs::write(
            &missing_link_path,
            serde_json::to_string(&missing_link_child).unwrap(),
        )
        .await
        .unwrap();

        let task_dir = root.join("tasks").join("task-list");
        let task_record = serde_json::from_value(json!({
            "id":"task-list", "name":"legacy planner copies", "status":"active",
            "created_at":"2024-01-01T00:00:00Z", "updated_at":"2024-01-01T00:00:00Z"
        }))
        .unwrap();
        crate::tasks::storage::save_task_meta(gcx.clone(), "task-list", &task_record)
            .await
            .unwrap();
        let board =
            serde_json::from_value(json!({"owner_chat_id":"planner-chat", "cards":[]})).unwrap();
        crate::tasks::storage::save_board(gcx.clone(), "task-list", &board)
            .await
            .unwrap();
        review["mode"] = json!("solo");
        tokio::fs::write(&review_path, serde_json::to_string(&review).unwrap())
            .await
            .unwrap();
        let linked = load_trajectory_for_chat(gcx.clone(), "review-chat")
            .await
            .unwrap();
        assert_eq!(linked.thread.task_meta.as_ref().unwrap().role, "linked");
        assert!(!chat_id_is_planner_for_task(gcx.clone(), "review-chat", "task-list").await);
        let mut reviewer_board = board.clone();
        reviewer_board.reviewer_chat_ids.push("review-chat".into());
        crate::tasks::storage::save_board(gcx.clone(), "task-list", &reviewer_board)
            .await
            .unwrap();
        let reviewer = load_trajectory_for_chat(gcx.clone(), "review-chat")
            .await
            .unwrap();
        assert_eq!(reviewer.thread.task_meta.as_ref().unwrap().role, "planner");
        crate::tasks::storage::save_board(gcx.clone(), "task-list", &board)
            .await
            .unwrap();
        review["link_type"] = json!("handoff");
        tokio::fs::write(&review_path, serde_json::to_string(&review).unwrap())
            .await
            .unwrap();
        let handoff = load_trajectory_for_chat(gcx.clone(), "review-chat")
            .await
            .unwrap();
        assert_eq!(handoff.thread.task_meta.as_ref().unwrap().role, "linked");
        crate::tasks::storage::save_board(gcx.clone(), "task-list", &reviewer_board)
            .await
            .unwrap();
        let handoff_reviewer = load_trajectory_for_chat(gcx.clone(), "review-chat")
            .await
            .unwrap();
        assert_eq!(
            handoff_reviewer.thread.task_meta.as_ref().unwrap().role,
            "planner"
        );
        crate::tasks::storage::save_board(gcx.clone(), "task-list", &board)
            .await
            .unwrap();
        review.as_object_mut().unwrap().remove("link_type");
        tokio::fs::write(&review_path, serde_json::to_string(&review).unwrap())
            .await
            .unwrap();
        let custom = load_trajectory_for_chat(gcx.clone(), "review-chat")
            .await
            .unwrap();
        assert_eq!(custom.thread.task_meta.as_ref().unwrap().role, "planner");
        review["link_type"] = json!("mode_transition");
        tokio::fs::write(&review_path, serde_json::to_string(&review).unwrap())
            .await
            .unwrap();
        let owner = load_trajectory_for_chat(gcx.clone(), "planner-chat")
            .await
            .unwrap();
        assert_eq!(owner.thread.task_meta.as_ref().unwrap().role, "planner");
        planner["mode"] = json!("solo");
        tokio::fs::write(&planner_path, serde_json::to_string(&planner).unwrap())
            .await
            .unwrap();
        let solo_owner = load_trajectory_for_chat(gcx.clone(), "planner-chat")
            .await
            .unwrap();
        assert_eq!(
            solo_owner.thread.task_meta.as_ref().unwrap().role,
            "planner"
        );
        assert!(chat_id_is_planner_for_task(gcx.clone(), "planner-chat", "task-list").await);
        planner["mode"] = json!("task_planner");
        tokio::fs::write(&planner_path, serde_json::to_string(&planner).unwrap())
            .await
            .unwrap();
        let linked_path = task_dir
            .join("trajectories")
            .join("linked")
            .join("review-chat.json");
        tokio::fs::create_dir_all(linked_path.parent().unwrap())
            .await
            .unwrap();
        let mut linked_copy = review.clone();
        linked_copy["task_meta"]["role"] = json!("linked");
        tokio::fs::write(&linked_path, serde_json::to_string(&linked_copy).unwrap())
            .await
            .unwrap();
        let all = list_trajectories_page(app.clone(), 20, None, false)
            .await
            .unwrap();
        assert_eq!(
            all.items
                .iter()
                .filter(|item| item.id == "review-chat")
                .count(),
            1
        );
        tokio::fs::write(task_dir.join("board.yaml"), "not: [valid")
            .await
            .unwrap();
        tokio::fs::remove_file(&linked_path).await.unwrap();
        let unreadable = load_trajectory_for_chat(gcx.clone(), "review-chat")
            .await
            .unwrap();
        assert_eq!(
            unreadable.thread.task_meta.as_ref().unwrap().role,
            "planner"
        );
        let page = list_trajectories_page(app, 10, None, true).await.unwrap();
        let ids: std::collections::HashSet<_> =
            page.items.iter().map(|item| item.id.as_str()).collect();

        assert_eq!(
            ids,
            std::collections::HashSet::from(["project-chat", "review-chat"])
        );
        assert_eq!(page.total_count, 2);
        assert!(!page.has_more);
    }

    #[test]
    fn displayable_chat_predicates_follow_mode_not_task_scope() {
        let review = TrajectoryListData {
            mode: Some("review".to_string()),
            extra: serde_json::from_value(json!({
                "parent_id": "planner-chat",
                "link_type": "mode_transition",
                "task_meta": { "task_id": "task-list", "role": "planner" }
            }))
            .unwrap(),
        };
        assert!(trajectory_list_data_is_displayable_chat(&review));

        let planner = TrajectoryListData {
            mode: Some("task_planner".to_string()),
            extra: serde_json::from_value(json!({
                "task_meta": { "task_id": "task-list", "role": "planner" }
            }))
            .unwrap(),
        };
        assert!(!trajectory_list_data_is_displayable_chat(&planner));

        let buddy = TrajectoryListData {
            mode: Some("review".to_string()),
            extra: serde_json::from_value(json!({ "buddy_meta": { "is_buddy_chat": true } }))
                .unwrap(),
        };
        assert!(!trajectory_list_data_is_displayable_chat(&buddy));

        let subagent = TrajectoryListData {
            mode: Some("agent".to_string()),
            extra: serde_json::from_value(json!({
                "parent_id": "project-chat",
                "link_type": "subagent"
            }))
            .unwrap(),
        };
        assert!(!trajectory_list_data_is_displayable_chat(&subagent));

        let review_event: TrajectoryEvent = serde_json::from_value(json!({
            "type": "updated",
            "id": "review-chat",
            "mode": "review",
            "task_id": "task-list",
            "parent_id": "planner-chat",
            "link_type": "mode_transition"
        }))
        .unwrap();
        assert!(trajectory_event_is_displayable_chat(&review_event));

        let planner_event: TrajectoryEvent = serde_json::from_value(json!({
            "type": "updated",
            "id": "planner-chat",
            "mode": "task_planner",
            "task_id": "task-list"
        }))
        .unwrap();
        assert!(!trajectory_event_is_displayable_chat(&planner_event));
    }

    #[tokio::test]
    async fn paginated_list_backfills_when_hydration_skips_changed_candidate() {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let root = dir.path().join(".refact").join("trajectories");
        write_trajectory_file(
            &root.join("top-chat.json"),
            "top-chat",
            "Top Chat",
            "2024-01-01T00:00:03Z",
        )
        .await;
        write_trajectory_file(
            &root.join("skip-chat.json"),
            "skip-chat",
            "Skip Chat",
            "2024-01-01T00:00:02Z",
        )
        .await;
        write_trajectory_file(
            &root.join("backfill-chat.json"),
            "backfill-chat",
            "Backfill Chat",
            "2024-01-01T00:00:01Z",
        )
        .await;
        tokio::fs::write(
            root.join("skip-chat.json"),
            serde_json::to_string(&sample_trajectory(
                "other-chat",
                "Changed",
                "2024-01-01T00:00:02Z",
            ))
            .unwrap(),
        )
        .await
        .unwrap();

        let candidates = vec![
            TrajectoryListCandidate {
                id: "top-chat".to_string(),
                updated_at: "2024-01-01T00:00:03Z".to_string(),
                path: root.join("top-chat.json"),
                indexed_meta: None,
                indexed_file_len: None,
                indexed_file_modified_unix_ms: None,
            },
            TrajectoryListCandidate {
                id: "skip-chat".to_string(),
                updated_at: "2024-01-01T00:00:02Z".to_string(),
                path: root.join("skip-chat.json"),
                indexed_meta: None,
                indexed_file_len: None,
                indexed_file_modified_unix_ms: None,
            },
            TrajectoryListCandidate {
                id: "backfill-chat".to_string(),
                updated_at: "2024-01-01T00:00:01Z".to_string(),
                path: root.join("backfill-chat.json"),
                indexed_meta: None,
                indexed_file_len: None,
                indexed_file_modified_unix_ms: None,
            },
        ];
        let task_roots = Vec::new();

        let (items, has_more) = hydrate_trajectory_list_page(app, candidates, 2, &task_roots).await;
        let ids: Vec<_> = items.iter().map(|item| item.id.as_str()).collect();

        assert_eq!(ids, vec!["top-chat", "backfill-chat"]);
        assert!(!has_more);
    }

    #[tokio::test]
    async fn trajectory_path_helpers_and_save_reject_malformed_chat_id() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        tokio::fs::create_dir_all(dir.path().join(".refact").join("trajectories"))
            .await
            .unwrap();
        tokio::fs::create_dir_all(
            dir.path()
                .join(".refact")
                .join("buddy")
                .join("chats")
                .join("conversations"),
        )
        .await
        .unwrap();
        tokio::fs::write(dir.path().join(".refact").join("bad.json"), "{}")
            .await
            .unwrap();
        tokio::fs::write(
            dir.path()
                .join(".refact")
                .join("buddy")
                .join("chats")
                .join("bad.json"),
            "{}",
        )
        .await
        .unwrap();

        assert!(find_trajectory_path(gcx.clone(), "../bad").await.is_none());
        assert!(find_trajectory_or_buddy_path(gcx.clone(), "../bad")
            .await
            .is_none());

        let err = save_trajectory_snapshot(
            gcx,
            test_snapshot(
                "../save-bad",
                "Bad",
                vec![ChatMessage::new("user".to_string(), "hello".to_string())],
            ),
        )
        .await
        .unwrap_err();
        assert_eq!(err, "Invalid trajectory id");
        assert!(
            !tokio::fs::try_exists(dir.path().join(".refact").join("save-bad.json"))
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn trajectory_get_metadata_only_projects_whitelist_and_keeps_raw_default() {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "get-metadata-only";
        let path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        let mut trajectory = sample_trajectory(chat_id, "Linked Child", "2024-01-01T00:00:01Z");
        trajectory["mode"] = json!("agent");
        trajectory["parent_id"] = json!("parent-chat");
        trajectory["link_type"] = json!("subagent");
        trajectory["root_chat_id"] = json!("root-chat");
        trajectory["task_meta"] = json!({
            "task_id": "task-1",
            "role": "agents",
            "card_id": "T-1",
            "secret_extra": "drop-me",
        });
        trajectory["messages"] = json!([{ "role": "user", "content": "private history" }]);
        trajectory["goal"] = json!({ "content": "private goal" });
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        let raw = serde_json::to_string_pretty(&trajectory).unwrap();
        tokio::fs::write(&path, &raw).await.unwrap();
        let get = |metadata_only: bool| {
            handle_v1_trajectories_get(
                State(app.clone()),
                AxumPath(chat_id.to_string()),
                axum::extract::Query(TrajectoryGetQuery {
                    metadata_only,
                }),
            )
        };

        let full = hyper::body::to_bytes(get(false).await.unwrap().into_body())
            .await
            .unwrap();
        assert_eq!(full.as_ref(), raw.as_bytes());
        let metadata = hyper::body::to_bytes(get(true).await.unwrap().into_body())
            .await
            .unwrap();
        let metadata: serde_json::Value = serde_json::from_slice(&metadata).unwrap();
        assert_eq!(
            metadata,
            json!({
                "id": chat_id,
                "title": "Linked Child",
                "model": "model",
                "mode": "agent",
                "parent_id": "parent-chat",
                "link_type": "subagent",
                "root_chat_id": "root-chat",
                "task_meta": { "task_id": "task-1", "role": "agents", "card_id": "T-1" },
            })
        );

        trajectory["task_meta"] = json!({ "role": "agents" });
        tokio::fs::write(&path, serde_json::to_string(&trajectory).unwrap())
            .await
            .unwrap();
        let err = get(true).await.unwrap_err();
        assert_eq!(err.status_code, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(get(false).await.is_ok());
    }

    #[tokio::test]
    async fn generic_trajectory_delete_does_not_delete_buddy_conversation_file() {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "buddy-delete-isolated";
        let buddy_path = dir
            .path()
            .join(".refact")
            .join("buddy")
            .join("chats")
            .join("conversations")
            .join(format!("{}.json", chat_id));
        write_buddy_conversation_file(&buddy_path, chat_id, "Keep Buddy").await;

        let err = handle_v1_trajectories_delete(State(app), AxumPath(chat_id.to_string()))
            .await
            .unwrap_err();

        assert_eq!(err.status_code, StatusCode::NOT_FOUND);
        assert!(tokio::fs::try_exists(&buddy_path).await.unwrap());
    }

    #[tokio::test]
    async fn generic_trajectory_delete_does_not_emit_buddy_fallback_update() {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let mut rx = app.chat.trajectory_events_tx.subscribe();
        let chat_id = "buddy-delete-no-fallback-update";
        let normal_path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        let buddy_path = dir
            .path()
            .join(".refact")
            .join("buddy")
            .join("chats")
            .join("conversations")
            .join(format!("{chat_id}.json"));
        write_trajectory_file(
            &normal_path,
            chat_id,
            "Delete Normal",
            "2024-01-01T00:00:01Z",
        )
        .await;
        write_buddy_conversation_file(&buddy_path, chat_id, "Keep Buddy").await;

        handle_v1_trajectories_delete(State(app), AxumPath(chat_id.to_string()))
            .await
            .unwrap();

        let event = wait_for_trajectory_event(&mut rx, chat_id).await;
        assert_eq!(event.event_type, "deleted");
        assert_eq!(event.title, None);
        assert!(!tokio::fs::try_exists(&normal_path).await.unwrap());
        assert!(tokio::fs::try_exists(&buddy_path).await.unwrap());
    }

    #[tokio::test]
    async fn explicit_buddy_inclusive_lookup_loads_buddy_conversation_file() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let chat_id = "buddy-read-inclusive";
        let buddy_path = dir
            .path()
            .join(".refact")
            .join("buddy")
            .join("chats")
            .join("conversations")
            .join(format!("{}.json", chat_id));
        write_buddy_conversation_file(&buddy_path, chat_id, "Readable Buddy").await;

        assert!(find_trajectory_path(gcx.clone(), chat_id).await.is_none());
        assert_same_optional_path(
            find_trajectory_or_buddy_path(gcx.clone(), chat_id).await,
            &buddy_path,
        );
        let loaded = load_trajectory_for_chat(gcx, chat_id).await.unwrap();

        assert_eq!(loaded.thread.title, "Readable Buddy");
        assert_eq!(
            loaded.thread.buddy_meta.unwrap().buddy_chat_kind,
            "investigation"
        );
        assert_eq!(loaded.messages.len(), 1);
    }

    #[tokio::test]
    async fn empty_chat_workspace_only_snapshot_is_durable() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let binding_id = "6f1c1d2e-0000-4000-8000-0000000000b1";
        let populated = refact_chat_api::StoredAppWorkspace::from_value(json!({
            "schema_version": 1,
            "revision": 1,
            "bindings": [{
                "binding_id": binding_id,
                "app_id": "6f1c1d2e-0000-4000-8000-000000000001",
                "params": {"query": "workspace-only"},
                "state": {"page": 2}
            }],
            "layout": {"kind": "leaf", "tabs": [
                {"kind": "chat", "ref": "self"},
                {"kind": "app", "binding_id": binding_id}
            ], "active": 1}
        }));
        populated.supported().unwrap().validate().unwrap();
        let mut cleared = refact_chat_api::AppWorkspace::empty();
        cleared.revision = 2;
        for (chat_id, workspace) in [
            ("empty-no-workspace", None),
            ("empty-with-workspace", Some(populated)),
            (
                "empty-cleared-workspace",
                Some(refact_chat_api::StoredAppWorkspace::Supported(cleared)),
            ),
            (
                "empty-unsupported-workspace",
                Some(refact_chat_api::StoredAppWorkspace::from_value(
                    json!({"schema_version": 99, "revision": 3, "future_layout": ["opaque"]}),
                )),
            ),
        ] {
            let mut snapshot = test_snapshot(chat_id, "", Vec::new());
            snapshot.app_workspace = workspace.clone();
            save_trajectory_snapshot(gcx.clone(), snapshot)
                .await
                .unwrap();
            let path = dir
                .path()
                .join(".refact/trajectories")
                .join(chat_id)
                .join(format!("{chat_id}.json"));
            let Some(workspace) = workspace else {
                assert!(!path.exists(), "a fresh default chat must still be skipped");
                continue;
            };
            assert!(
                path.is_file(),
                "workspace-only snapshot must reach disk: {chat_id}"
            );
            let persisted: serde_json::Value =
                serde_json::from_slice(&tokio::fs::read(&path).await.unwrap()).unwrap();
            assert_eq!(
                persisted["app_workspace"],
                serde_json::to_value(&workspace).unwrap()
            );
            assert_eq!(persisted["messages"], json!([]));
            let loaded = load_trajectory_for_chat(gcx.clone(), chat_id)
                .await
                .unwrap();
            assert_eq!(loaded.thread.app_workspace, Some(workspace));
            assert!(loaded.messages.is_empty());
        }
    }

    #[tokio::test]
    async fn pending_new_chat_cap_survives_empty_first_save_and_model_late_load() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let chat_id = "pending-new-chat-cap";
        let mut snapshot = test_snapshot(chat_id, "", Vec::new());
        snapshot.auto_compression_cap_pending = true;
        snapshot.context_tokens_cap = Some(100_000);
        save_trajectory_snapshot(gcx.clone(), snapshot)
            .await
            .unwrap();
        let mut loaded = load_trajectory_for_chat(gcx.clone(), chat_id)
            .await
            .unwrap();
        assert!(loaded.messages.is_empty());
        assert!(loaded.thread.auto_compression_cap_pending);
        assert!(!loaded.thread.resolve_pending_compression_cap(None));
        assert_eq!(loaded.thread.auto_compression_cap, None);
        assert!(loaded.thread.resolve_pending_compression_cap(Some(80_000)));
        assert_eq!(loaded.thread.auto_compression_cap, Some(48_000));
        save_trajectory_as(gcx.clone(), &loaded.thread, &loaded.messages).await;
        let restored = load_trajectory_for_chat(gcx, chat_id).await.unwrap();
        assert_eq!(restored.thread.auto_compression_cap, Some(48_000));
        assert!(!restored.thread.auto_compression_cap_pending);
    }

    #[serial(trajectory_perf)]
    #[serial(trajectory_perf)]
    #[tokio::test]
    async fn explicit_trajectory_export_is_written_before_return() {
        let _lock = serial_test_guard();
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let thread = ThreadParams {
            id: "save-trajectory-as-durable".to_string(),
            title: "Durable direct save".to_string(),
            ..Default::default()
        };

        save_trajectory_as(
            gcx.clone(),
            &thread,
            &[ChatMessage::new(
                "user".to_string(),
                "persisted".to_string(),
            )],
        )
        .await;

        let loaded = load_trajectory_for_chat(gcx, &thread.id).await;
        assert!(loaded.is_some());
        assert_eq!(
            loaded.unwrap().messages[0].content.content_text_only(),
            "persisted"
        );
    }

    #[tokio::test]
    async fn empty_chat_can_clear_previously_saved_auto_compression_cap() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let chat_id = "empty-chat-clear-auto-compression-cap";
        let mut thread = ThreadParams {
            id: chat_id.to_string(),
            title: "Empty capped chat".to_string(),
            auto_compression_cap: Some(64_000),
            ..Default::default()
        };

        save_trajectory_as(gcx.clone(), &thread, &[]).await;
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                if load_trajectory_for_chat(gcx.clone(), chat_id)
                    .await
                    .is_some()
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("checkpoint should persist the empty capped chat");
        assert_eq!(
            load_trajectory_for_chat(gcx.clone(), chat_id)
                .await
                .unwrap()
                .thread
                .auto_compression_cap,
            Some(64_000)
        );

        thread.auto_compression_cap = None;
        save_trajectory_as(gcx.clone(), &thread, &[]).await;
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                if load_trajectory_for_chat(gcx.clone(), chat_id)
                    .await
                    .is_some_and(|loaded| loaded.thread.auto_compression_cap.is_none())
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("checkpoint should clear the persisted cap");
        assert_eq!(
            load_trajectory_for_chat(gcx, chat_id)
                .await
                .unwrap()
                .thread
                .auto_compression_cap,
            None
        );
    }

    #[tokio::test]
    async fn generic_loader_ignores_buddy_only_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let chat_id = "buddy-generic-loader-isolated";
        let buddy_path = dir
            .path()
            .join(".refact")
            .join("buddy")
            .join("chats")
            .join("conversations")
            .join(format!("{chat_id}.json"));
        write_buddy_conversation_file(&buddy_path, chat_id, "Only Buddy").await;

        assert!(load_generic_trajectory_for_chat(gcx.clone(), chat_id)
            .await
            .is_none());
        let loaded = load_trajectory_for_chat(gcx, chat_id).await.unwrap();

        assert_eq!(loaded.thread.title, "Only Buddy");
        assert!(loaded.thread.buddy_meta.is_some());
    }

    #[tokio::test]
    async fn generic_watcher_remove_with_buddy_fallback_emits_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let mut rx = app.chat.trajectory_events_tx.subscribe();
        let chat_id = "buddy-watcher-remove-fallback";
        let buddy_path = dir
            .path()
            .join(".refact")
            .join("buddy")
            .join("chats")
            .join("conversations")
            .join(format!("{chat_id}.json"));
        write_buddy_conversation_file(&buddy_path, chat_id, "Fallback Buddy").await;

        process_trajectory_change(gcx, chat_id, true).await;

        let event = wait_for_trajectory_event(&mut rx, chat_id).await;
        assert_eq!(event.event_type, "deleted");
        assert_eq!(event.title, None);
        assert_eq!(event.mode, None);
        assert!(tokio::fs::try_exists(&buddy_path).await.unwrap());
    }

    #[tokio::test]
    async fn generic_watcher_remove_with_loadable_fallback_emits_updated() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let mut rx = app.chat.trajectory_events_tx.subscribe();
        let chat_id = "watcher-remove-generic-fallback-updated";
        let fallback_path = dir
            .path()
            .join(".refact")
            .join("tasks")
            .join("task-watch-fallback")
            .join("trajectories")
            .join("planner")
            .join(format!("{chat_id}.json"));
        write_trajectory_file_with_metadata(
            &fallback_path,
            chat_id,
            "Watcher Fallback",
            "2024-01-01T00:00:01Z",
            "fallback after remove",
        )
        .await;

        process_trajectory_change(gcx, chat_id, true).await;

        let event = wait_for_trajectory_event(&mut rx, chat_id).await;
        assert_eq!(event.event_type, "updated");
        assert_eq!(event.title.as_deref(), Some("Watcher Fallback"));
        assert_eq!(event.task_id.as_deref(), Some("task-watch-fallback"));
        assert_eq!(event.task_role.as_deref(), Some("planner"));
        assert!(tokio::fs::try_exists(&fallback_path).await.unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinked_normal_trajectory_root_is_ignored_for_load() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let chat_id = "symlink-load-ignored";
        let refact_dir = dir.path().join(".refact");
        tokio::fs::create_dir_all(&refact_dir).await.unwrap();
        std::os::unix::fs::symlink(outside.path(), refact_dir.join("trajectories")).unwrap();
        let outside_path = outside.path().join(format!("{chat_id}.json"));
        write_trajectory_file(
            &outside_path,
            chat_id,
            "Outside Symlink Load",
            "2024-01-01T00:00:00Z",
        )
        .await;

        assert!(find_trajectory_path(gcx.clone(), chat_id).await.is_none());
        assert!(load_trajectory_for_chat(gcx, chat_id).await.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinked_normal_trajectory_root_is_not_used_for_save() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let chat_id = "symlink-save-blocked";
        let refact_dir = dir.path().join(".refact");
        tokio::fs::create_dir_all(&refact_dir).await.unwrap();
        std::os::unix::fs::symlink(outside.path(), refact_dir.join("trajectories")).unwrap();
        let outside_path = outside.path().join(format!("{chat_id}.json"));
        write_trajectory_file(
            &outside_path,
            chat_id,
            "Keep Outside Save",
            "2024-01-01T00:00:00Z",
        )
        .await;
        let before = tokio::fs::read_to_string(&outside_path).await.unwrap();

        let err = save_trajectory_snapshot(
            gcx,
            test_snapshot(
                chat_id,
                "Should Not Escape",
                vec![ChatMessage::new("user".to_string(), "hello".to_string())],
            ),
        )
        .await
        .unwrap_err();

        assert!(err.contains("Refusing to use non-real directory component"));
        assert_eq!(
            tokio::fs::read_to_string(outside_path).await.unwrap(),
            before
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinked_normal_trajectory_root_is_not_used_for_delete() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "symlink-delete-blocked";
        let refact_dir = dir.path().join(".refact");
        tokio::fs::create_dir_all(&refact_dir).await.unwrap();
        std::os::unix::fs::symlink(outside.path(), refact_dir.join("trajectories")).unwrap();
        let outside_path = outside.path().join(format!("{chat_id}.json"));
        write_trajectory_file(
            &outside_path,
            chat_id,
            "Keep Outside Delete",
            "2024-01-01T00:00:00Z",
        )
        .await;

        let err = handle_v1_trajectories_delete(State(app), AxumPath(chat_id.to_string()))
            .await
            .unwrap_err();

        assert_eq!(err.status_code, StatusCode::NOT_FOUND);
        assert!(tokio::fs::try_exists(outside_path).await.unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinked_normal_trajectory_file_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "symlink-file-blocked";
        let trajectories_dir = dir.path().join(".refact").join("trajectories");
        tokio::fs::create_dir_all(&trajectories_dir).await.unwrap();
        let outside_path = outside.path().join(format!("{chat_id}.json"));
        write_trajectory_file(
            &outside_path,
            chat_id,
            "Keep Outside File",
            "2024-01-01T00:00:00Z",
        )
        .await;
        let before = tokio::fs::read_to_string(&outside_path).await.unwrap();
        std::os::unix::fs::symlink(
            &outside_path,
            trajectories_dir.join(format!("{chat_id}.json")),
        )
        .unwrap();

        assert!(find_trajectory_path(gcx.clone(), chat_id).await.is_none());
        let delete_err = handle_v1_trajectories_delete(State(app), AxumPath(chat_id.to_string()))
            .await
            .unwrap_err();
        assert_eq!(delete_err.status_code, StatusCode::NOT_FOUND);

        let save_err = save_trajectory_snapshot(
            gcx,
            test_snapshot(
                chat_id,
                "Should Not Follow File",
                vec![ChatMessage::new("user".to_string(), "hello".to_string())],
            ),
        )
        .await
        .unwrap_err();

        assert!(save_err.contains("Refusing symlink child file"));
        assert_eq!(
            tokio::fs::read_to_string(outside_path).await.unwrap(),
            before
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn macos_system_temp_symlink_roots_are_allowed_for_save() {
        let dir = tempfile::tempdir_in(std::env::temp_dir()).unwrap();
        let canonical_root = dir.path().canonicalize().unwrap();
        let workspace_root = canonical_root
            .strip_prefix("/private")
            .map(|relative| Path::new("/").join(relative))
            .unwrap_or_else(|_| dir.path().to_path_buf());
        assert!(workspace_root.starts_with("/var") || workspace_root.starts_with("/tmp"));
        assert_ne!(workspace_root, canonical_root);
        assert_eq!(workspace_root.canonicalize().unwrap(), canonical_root);
        ensure_real_dir_tree(&workspace_root).await.unwrap();
        let (gcx, _) = make_app_with_workspace(&workspace_root).await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![workspace_root.clone()];
        let chat_id = "macos-var-save-ok";

        save_trajectory_snapshot(
            gcx,
            test_snapshot(
                chat_id,
                "macOS /var Save",
                vec![ChatMessage::new("user".to_string(), "hello".to_string())],
            ),
        )
        .await
        .unwrap();

        let nested = nested_trajectory_path(&workspace_root, chat_id, chat_id);
        assert!(tokio::fs::try_exists(&nested).await.unwrap());
        let flat = workspace_root
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        assert!(!tokio::fs::try_exists(&flat).await.unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinked_task_trajectory_root_is_ignored_for_load_and_delete() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "symlink-task-root-blocked";
        let tasks_dir = dir.path().join(".refact").join("tasks");
        tokio::fs::create_dir_all(tasks_dir.parent().unwrap())
            .await
            .unwrap();
        std::os::unix::fs::symlink(outside.path(), &tasks_dir).unwrap();
        let outside_path = outside
            .path()
            .join("task-symlink-root")
            .join("trajectories")
            .join("planner")
            .join(format!("{chat_id}.json"));
        write_trajectory_file(
            &outside_path,
            chat_id,
            "Outside Task Root",
            "2024-01-01T00:00:00Z",
        )
        .await;

        assert!(find_trajectory_path(gcx.clone(), chat_id).await.is_none());
        assert!(load_trajectory_for_chat(gcx, chat_id).await.is_none());
        let err = handle_v1_trajectories_delete(State(app), AxumPath(chat_id.to_string()))
            .await
            .unwrap_err();
        assert_eq!(err.status_code, StatusCode::NOT_FOUND);
        assert!(tokio::fs::try_exists(outside_path).await.unwrap());
    }

    #[tokio::test]
    async fn large_task_lookup_finds_new_nested_file_and_preserves_role_precedence() {
        let workspace = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(workspace.path()).await;
        let root = normalized_test_path(workspace.path()).join(".refact/tasks");
        for i in 0..24 {
            tokio::fs::create_dir_all(root.join(format!("task-{i}/trajectories/agents")))
                .await
                .unwrap();
        }
        let chat_id = "large-task-lookup";
        let container = root.join("task-17/trajectories");
        let nested = container.join("agents/agent-1/subchats/large-task-lookup.json");
        assert!(task_trajectory_candidate_paths(gcx.clone(), chat_id)
            .await
            .is_empty());
        write_trajectory_file(&nested, chat_id, "Nested", "2024-01-01T00:00:00Z").await;
        let planner = container.join("planner/large-task-lookup.json");
        write_trajectory_file(&planner, chat_id, "Planner", "2024-01-01T00:00:00Z").await;

        let paths = task_trajectory_candidate_paths(gcx.clone(), chat_id).await;
        assert_eq!(paths, vec![planner.clone(), nested]);
        assert_eq!(
            load_trajectory_for_chat(gcx, chat_id)
                .await
                .unwrap()
                .source_path,
            planner
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinked_task_trajectory_container_does_not_escape_discovery() {
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let workspace_root = normalized_test_path(workspace.path());
        let (gcx, app) = make_app_with_workspace(&workspace_root).await;
        let task_dir = workspace_root.join(".refact/tasks/container-task");
        tokio::fs::create_dir_all(&task_dir).await.unwrap();
        std::os::unix::fs::symlink(outside.path(), task_dir.join("trajectories")).unwrap();
        let chat_id = "symlink-container-chat";
        let outside_path = outside
            .path()
            .join("agents")
            .join(format!("{chat_id}.json"));
        write_trajectory_file(
            &outside_path,
            chat_id,
            "Outside Container",
            "2024-01-01T00:00:00Z",
        )
        .await;
        let valid_dirs = seed_agent_task_dirs(&workspace_root, 1).await;
        let discovered = list_task_trajectory_dirs(&gcx).await;
        assert!(discovered.contains(&valid_dirs[0]));
        assert!(!discovered
            .iter()
            .any(|path| path.starts_with(task_dir.join("trajectories"))));
        assert!(
            !is_task_trajectory_index_dir(
                &task_dir.join("trajectories/agents"),
                &get_all_task_roots(gcx.clone()).await,
            )
            .await
        );
        assert!(find_trajectory_path(gcx.clone(), chat_id).await.is_none());
        assert!(load_trajectory_for_chat(gcx, chat_id).await.is_none());
        let error = handle_v1_trajectories_delete(State(app), AxumPath(chat_id.into()))
            .await
            .unwrap_err();
        assert_eq!(error.status_code, StatusCode::NOT_FOUND);
        assert!(tokio::fs::try_exists(outside_path).await.unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinked_task_trajectory_agent_dir_is_ignored_for_load_and_delete() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "symlink-task-agent-blocked";
        let agents_dir = dir
            .path()
            .join(".refact")
            .join("tasks")
            .join("task-symlink-agent")
            .join("trajectories")
            .join("agents");
        tokio::fs::create_dir_all(&agents_dir).await.unwrap();
        std::os::unix::fs::symlink(outside.path(), agents_dir.join("agent-1")).unwrap();
        let outside_path = outside.path().join(format!("{chat_id}.json"));
        write_trajectory_file(
            &outside_path,
            chat_id,
            "Outside Task Agent",
            "2024-01-01T00:00:00Z",
        )
        .await;

        assert!(find_trajectory_path(gcx.clone(), chat_id).await.is_none());
        assert!(load_trajectory_for_chat(gcx, chat_id).await.is_none());
        let err = handle_v1_trajectories_delete(State(app), AxumPath(chat_id.to_string()))
            .await
            .unwrap_err();
        assert_eq!(err.status_code, StatusCode::NOT_FOUND);
        assert!(tokio::fs::try_exists(outside_path).await.unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinked_buddy_conversations_dir_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let chat_id = "symlink-buddy-blocked";
        let buddy_parent = dir.path().join(".refact").join("buddy").join("chats");
        tokio::fs::create_dir_all(&buddy_parent).await.unwrap();
        std::os::unix::fs::symlink(outside.path(), buddy_parent.join("conversations")).unwrap();
        let outside_path = outside.path().join(format!("{chat_id}.json"));
        write_buddy_conversation_file(&outside_path, chat_id, "Outside Buddy").await;

        assert!(find_trajectory_or_buddy_path(gcx.clone(), chat_id)
            .await
            .is_none());
        assert!(load_trajectory_for_chat(gcx, chat_id).await.is_none());
    }

    #[tokio::test]
    async fn saved_goal_source_requires_matching_identity_and_bounded_regular_file() {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        let (gcx, _) = make_app_with_workspace(&root).await;
        let id = "saved-goal-source";
        let relative = PathBuf::from(".refact/trajectories/owner/saved-goal-source.json");
        let path = root.join(&relative);
        write_trajectory_file(&path, id, "Goal source", "2024-01-01T00:00:00Z").await;
        let load = || load_goal_source_at(gcx.clone(), id, root.clone(), relative.clone());
        assert_eq!(load().await.unwrap().thread.id, id);

        let mut invalid = sample_trajectory("other-chat", "Wrong chat", "2024-01-01T00:00:00Z");
        fs::write(&path, invalid.to_string()).await.unwrap();
        assert!(load().await.is_err());
        invalid["id"] = json!(id);
        invalid["task_meta"] = json!({"task_id": "task", "role": "planner"});
        fs::write(&path, invalid.to_string()).await.unwrap();
        assert!(load().await.is_err());

        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(MAX_SAVED_GOAL_SOURCE_BYTES + 1).unwrap();
        drop(file);
        assert_eq!(
            load().await.err().unwrap(),
            "Saved goal source exceeds the read limit"
        );
        fs::remove_file(&path).await.unwrap();
        fs::create_dir(&path).await.unwrap();
        assert!(load().await.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn saved_goal_source_refuses_symlinked_file_and_parent() {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        let (gcx, _) = make_app_with_workspace(&root).await;
        let id = "saved-goal-source";
        let relative = PathBuf::from(".refact/trajectories/owner/saved-goal-source.json");
        let path = root.join(&relative);
        let outside = tempfile::tempdir().unwrap();
        let foreign = outside.path().join("saved-goal-source.json");
        write_trajectory_file(&foreign, id, "Not in the project", "2024-01-01T00:00:00Z").await;
        let parent = path.parent().unwrap();
        fs::create_dir_all(parent).await.unwrap();
        std::os::unix::fs::symlink(&foreign, &path).unwrap();
        let load = || load_goal_source_at(gcx.clone(), id, root.clone(), relative.clone());
        assert!(load().await.is_err());
        fs::remove_file(&path).await.unwrap();
        fs::remove_dir(parent).await.unwrap();
        std::os::unix::fs::symlink(outside.path(), parent).unwrap();
        assert!(load().await.is_err());
    }

    #[tokio::test]
    async fn trajectory_id_mismatch_normal_candidate_does_not_shadow_task_candidate() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let chat_id = "safe-task-shadow";
        let normal_path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        let task_path = dir
            .path()
            .join(".refact")
            .join("tasks")
            .join("task-shadow")
            .join("trajectories")
            .join("planner")
            .join(format!("{chat_id}.json"));
        write_trajectory_file(
            &normal_path,
            "other-chat",
            "Mismatched Normal",
            "2024-01-01T00:00:00Z",
        )
        .await;
        write_trajectory_file(&task_path, chat_id, "Valid Task", "2024-01-01T00:00:01Z").await;

        let candidate = find_trajectory_file(gcx.clone(), chat_id).await.unwrap();
        assert_same_path(&candidate.path, &task_path);
        assert_eq!(candidate.json["id"], chat_id);
        assert_same_optional_path(find_trajectory_path(gcx.clone(), chat_id).await, &task_path);
        let loaded = load_trajectory_for_chat(gcx, chat_id).await.unwrap();
        assert_eq!(loaded.thread.title, "Valid Task");
    }

    #[tokio::test]
    async fn trajectory_id_mismatch_delete_skips_invalid_higher_candidate() {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "delete-shadow";
        let normal_path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        let task_path = dir
            .path()
            .join(".refact")
            .join("tasks")
            .join("task-delete-shadow")
            .join("trajectories")
            .join("planner")
            .join(format!("{chat_id}.json"));
        write_trajectory_file(
            &normal_path,
            "other-chat",
            "Keep Mismatched",
            "2024-01-01T00:00:00Z",
        )
        .await;
        write_trajectory_file(&task_path, chat_id, "Delete Valid", "2024-01-01T00:00:01Z").await;

        handle_v1_trajectories_delete(State(app), AxumPath(chat_id.to_string()))
            .await
            .unwrap();

        assert!(tokio::fs::try_exists(&normal_path).await.unwrap());
        assert!(!tokio::fs::try_exists(&task_path).await.unwrap());
    }

    #[tokio::test]
    async fn generic_list_does_not_use_active_buddy_state_error_or_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "list-active-buddy-clean";
        let normal_path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        write_trajectory_file(
            &normal_path,
            chat_id,
            "Generic List Item",
            "2024-01-01T00:00:01Z",
        )
        .await;
        let listed_without_session = list_all_trajectories_meta(app.clone(), false)
            .await
            .unwrap();
        let item_without_session = listed_without_session
            .iter()
            .find(|item| item.id == chat_id)
            .cloned()
            .unwrap();
        assert_eq!(item_without_session.session_state, None);
        assert!(item_without_session.worktree.is_none());

        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        {
            let mut session = session_arc.lock().await;
            session.thread.mode = "buddy".to_string();
            session.thread.buddy_meta = Some(buddy_thread_meta());
            session.thread.worktree = Some(trajectory_worktree_sample_with_id("buddy-wt"));
            session.runtime.state = SessionState::Generating;
            session.runtime.error = Some("buddy list error".to_string());
        }
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc);

        let listed = list_all_trajectories_meta(app, false).await.unwrap();
        let item = listed
            .iter()
            .find(|item| item.id == chat_id)
            .cloned()
            .unwrap();

        assert_eq!(item.session_state, None);
        assert!(item.worktree.is_none());
        assert_eq!(
            serde_json::to_value(&item).unwrap(),
            serde_json::to_value(&item_without_session).unwrap()
        );
    }

    #[tokio::test]
    async fn generic_list_keeps_normal_active_session_state_and_worktree_enrichment() {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "list-normal-active-enriched";
        let normal_path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        write_trajectory_file(
            &normal_path,
            chat_id,
            "Normal List Item",
            "2024-01-01T00:00:01Z",
        )
        .await;
        let worktree = trajectory_worktree_sample_with_id("normal-wt");
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        {
            let mut session = session_arc.lock().await;
            session.thread.worktree = Some(worktree.clone());
            session.runtime.state = SessionState::Generating;
        }
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc);

        let listed = list_all_trajectories_meta(app, false).await.unwrap();
        let item = listed.iter().find(|item| item.id == chat_id).unwrap();

        assert_eq!(item.session_state.as_deref(), Some("generating"));
        assert_eq!(
            item.worktree.as_ref().map(|meta| meta.id.as_str()),
            Some("normal-wt")
        );
    }

    #[tokio::test]
    async fn http_delete_higher_priority_trajectory_emits_updated_from_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let mut rx = app.chat.trajectory_events_tx.subscribe();
        let chat_id = "http-delete-fallback-updated";
        let normal_path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        let task_path = dir
            .path()
            .join(".refact")
            .join("tasks")
            .join("task-fallback")
            .join("trajectories")
            .join("planner")
            .join(format!("{chat_id}.json"));
        write_trajectory_file(
            &normal_path,
            chat_id,
            "Deleted Higher Priority",
            "2024-01-01T00:00:02Z",
        )
        .await;
        write_trajectory_file_with_metadata(
            &task_path,
            chat_id,
            "Fallback Lower Priority",
            "2024-01-01T00:00:01Z",
            "fallback message",
        )
        .await;
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        {
            let mut session = session_arc.lock().await;
            session.thread.title = "Active Normal Collision".to_string();
            session.runtime.state = SessionState::Generating;
            session.runtime.error = Some("busy fallback state".to_string());
        }
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc);

        handle_v1_trajectories_delete(State(app), AxumPath(chat_id.to_string()))
            .await
            .unwrap();

        let event = wait_for_trajectory_event(&mut rx, chat_id).await;
        assert_eq!(event.event_type, "updated");
        assert_eq!(event.updated_at.as_deref(), Some("2024-01-01T00:00:01Z"));
        assert_eq!(event.title.as_deref(), Some("Fallback Lower Priority"));
        assert_eq!(event.is_title_generated, Some(true));
        assert_eq!(event.message_count, Some(1));
        assert_eq!(event.parent_id.as_deref(), Some("parent-fallback"));
        assert_eq!(event.link_type.as_deref(), Some("handoff"));
        assert_eq!(event.root_chat_id.as_deref(), Some("root-fallback"));
        assert_eq!(event.task_id.as_deref(), Some("task-fallback"));
        assert_eq!(event.task_role.as_deref(), Some("planner"));
        assert_eq!(event.card_id, None);
        assert_eq!(event.model.as_deref(), Some("fallback-model"));
        assert_eq!(event.mode.as_deref(), Some("task_planner"));
        assert_eq!(event.session_state.as_deref(), Some("idle"));
        assert_eq!(event.error, None);
        assert_ne!(event.title.as_deref(), Some("Active Normal Collision"));
        assert!(!tokio::fs::try_exists(&normal_path).await.unwrap());
        assert!(tokio::fs::try_exists(&task_path).await.unwrap());
    }

    #[tokio::test]
    async fn http_delete_higher_priority_trajectory_repairs_fallback_before_updated_event() {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let mut rx = app.chat.trajectory_events_tx.subscribe();
        let chat_id = "http-delete-repaired-fallback-updated-at";
        let normal_path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        let task_path = dir
            .path()
            .join(".refact")
            .join("tasks")
            .join("task-repaired-fallback")
            .join("trajectories")
            .join("planner")
            .join(format!("{chat_id}.json"));
        write_trajectory_file(
            &normal_path,
            chat_id,
            "Deleted Higher Priority Repair",
            "2024-01-01T00:00:02Z",
        )
        .await;
        tokio::fs::create_dir_all(task_path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(
            &task_path,
            serde_json::to_string(&json!({
                "id": chat_id,
                "title": "Repaired Lower Priority Fallback",
                "model": "fallback-model",
                "mode": "task_planner",
                "tool_use": "agent",
                "parent_id": "source-chat",
                "link_type": "mode_transition",
                "previous_response_id": "resp_stale",
                "messages": [
                    {"role":"system","content":"target fallback system"},
                    {"role":"user","content":"fallback message"}
                ],
                "frozen_request_prefix": {
                    "schema_version": 1,
                    "created_at": "2026-05-29T00:00:00Z",
                    "system_prompt": "stale source system",
                    "tools_canonical": [{"type":"function","function":{"name":"source_tool"}}]
                },
                "claude_code_identity": {
                    "device_id":"source-device",
                    "session_id":"source-session"
                },
                "created_at": "not-a-date",
                "updated_at": "2024-01-01T00:00:01Z",
                "include_project_info": true,
                "checkpoints_enabled": true,
                "custom_future_field": {"keep": true, "nested": {"value": 73}}
            }))
            .unwrap(),
        )
        .await
        .unwrap();

        handle_v1_trajectories_delete(State(app), AxumPath(chat_id.to_string()))
            .await
            .unwrap();

        let event = wait_for_trajectory_event(&mut rx, chat_id).await;
        assert_eq!(event.event_type, "updated");
        assert_eq!(
            event.title.as_deref(),
            Some("Repaired Lower Priority Fallback")
        );
        assert_eq!(event.task_id.as_deref(), Some("task-repaired-fallback"));
        assert_eq!(event.task_role.as_deref(), Some("planner"));
        assert_ne!(event.updated_at.as_deref(), Some("2024-01-01T00:00:01Z"));
        assert!(!tokio::fs::try_exists(&normal_path).await.unwrap());
        assert!(tokio::fs::try_exists(&task_path).await.unwrap());

        let repaired: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(&task_path).await.unwrap()).unwrap();
        assert_eq!(event.updated_at.as_deref(), repaired["updated_at"].as_str());
        assert!(parsed_rfc3339_utc(repaired["created_at"].as_str().unwrap()).is_some());
        assert_eq!(
            repaired["frozen_request_prefix"]["system_prompt"],
            "target fallback system"
        );
        assert!(repaired["frozen_request_prefix"]["tools_canonical"].is_null());
        assert!(repaired.get("previous_response_id").is_none());
        assert!(repaired.get("claude_code_identity").is_none());
        assert_eq!(repaired["custom_future_field"]["nested"]["value"], 73);
    }

    #[tokio::test]
    async fn http_delete_normal_with_task_fallback_does_not_reload_task_into_normal_session() {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let mut rx = app.chat.trajectory_events_tx.subscribe();
        let chat_id = "http-delete-normal-task-fallback-no-normal-mutation";
        let normal_path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        let task_meta = task_meta(
            "task-normal-delete-fallback",
            "agents",
            Some("agent-normal-delete-fallback"),
            Some("card-normal-delete-fallback"),
            None,
        );
        let task_path = dir
            .path()
            .join(".refact")
            .join("tasks")
            .join("task-normal-delete-fallback")
            .join("trajectories")
            .join("agents")
            .join("agent-normal-delete-fallback")
            .join(format!("{chat_id}.json"));
        write_trajectory_file(
            &normal_path,
            chat_id,
            "Deleted Normal",
            "2024-01-01T00:00:02Z",
        )
        .await;
        write_task_trajectory_file_with_user_message(
            &task_path,
            chat_id,
            "Task Fallback After Normal Delete",
            "task fallback should stay out of normal session",
            &task_meta,
        )
        .await;
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        let mut chat_rx = {
            let mut session = session_arc.lock().await;
            session.thread.title = "Active Normal Before Delete".to_string();
            session.messages.push(ChatMessage::new(
                "user".to_string(),
                "keep active normal after normal delete".to_string(),
            ));
            session.runtime.state = SessionState::Idle;
            session.trajectory_dirty = false;
            session.subscribe()
        };
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc.clone());

        handle_v1_trajectories_delete(State(app), AxumPath(chat_id.to_string()))
            .await
            .unwrap();

        let event = wait_for_trajectory_event(&mut rx, chat_id).await;
        assert_eq!(event.event_type, "updated");
        assert_eq!(
            event.title.as_deref(),
            Some("Task Fallback After Normal Delete")
        );
        assert_eq!(
            event.task_id.as_deref(),
            Some("task-normal-delete-fallback")
        );
        assert_eq!(event.task_role.as_deref(), Some("agents"));
        assert_eq!(
            event.agent_id.as_deref(),
            Some("agent-normal-delete-fallback")
        );
        assert_eq!(event.session_state.as_deref(), Some("idle"));
        assert!(!tokio::fs::try_exists(&normal_path).await.unwrap());
        assert!(tokio::fs::try_exists(&task_path).await.unwrap());

        let session = session_arc.lock().await;
        assert_eq!(session.external_reload_pending, None);
        assert_eq!(session.thread.title, "Active Normal Before Delete");
        assert!(session.thread.task_meta.is_none());
        assert_eq!(session.messages.len(), 1);
        assert_eq!(
            session.messages[0].content.content_text_only(),
            "keep active normal after normal delete"
        );
        drop(session);
        assert_no_chat_event_for(&mut chat_rx, std::time::Duration::from_millis(100)).await;
    }

    #[tokio::test]
    async fn http_delete_only_remaining_trajectory_emits_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let mut rx = app.chat.trajectory_events_tx.subscribe();
        let chat_id = "http-delete-only-deleted";
        let normal_path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        write_trajectory_file(
            &normal_path,
            chat_id,
            "Only Remaining",
            "2024-01-01T00:00:01Z",
        )
        .await;

        handle_v1_trajectories_delete(State(app), AxumPath(chat_id.to_string()))
            .await
            .unwrap();

        let event = wait_for_trajectory_event(&mut rx, chat_id).await;
        assert_eq!(event.event_type, "deleted");
        assert_eq!(event.updated_at, None);
        assert_eq!(event.title, None);
        assert_eq!(event.session_state, None);
        assert!(!tokio::fs::try_exists(&normal_path).await.unwrap());
    }

    #[tokio::test]
    async fn ordinary_save_preserves_existing_browser_meta_and_unknown_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let chat_id = "metadata-preserve-browser-custom";
        let path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(
            &path,
            serde_json::to_string(&json!({
                "id": chat_id,
                "title": "Existing Metadata",
                "model": "model",
                "mode": "agent",
                "tool_use": "agent",
                "messages": [{
                    "message_id": "legacy-user",
                    "role": "user",
                    "content": "old",
                    "checkpoints": [{"workspace_folder":"/old/project", "commit_hash":"123abc"}]
                }],
                "created_at": "2024-01-01T00:00:00Z",
                "updated_at": "2024-01-01T00:00:00Z",
                "include_project_info": true,
                "checkpoints_enabled": true,
                "browser_meta": {
                    "browser_runtime_id": "browser-preserve",
                    "tab_urls": ["https://example.com/preserve"],
                    "active_tab_id": "tab-preserve",
                    "attach_screenshot_on_send": true
                },
                "custom_future_field": {
                    "keep": true,
                    "nested": {"value": 57}
                }
            }))
            .unwrap(),
        )
        .await
        .unwrap();

        let loaded = load_trajectory_for_chat(gcx.clone(), chat_id)
            .await
            .unwrap();
        assert_eq!(loaded.messages.len(), 1);
        assert_eq!(loaded.messages[0].content.content_text_only(), "old");
        save_trajectory_snapshot(
            gcx,
            test_snapshot(chat_id, "Updated Metadata", loaded.messages),
        )
        .await
        .unwrap();

        let saved: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(path).await.unwrap()).unwrap();
        assert_eq!(saved["title"], "Updated Metadata");
        assert!(saved.get("checkpoints_enabled").is_none());
        assert_eq!(saved["messages"][0]["message_id"], "legacy-user");
        assert_eq!(saved["messages"][0]["content"], "old");
        assert!(saved["messages"][0].get("checkpoints").is_none());
        assert_eq!(
            saved["browser_meta"]["browser_runtime_id"],
            "browser-preserve"
        );
        assert_eq!(saved["custom_future_field"]["nested"]["value"], 57);
    }

    #[tokio::test]
    async fn ordinary_save_removes_stale_provider_identity_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let chat_id = "metadata-clear-stale-provider";
        let path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(
            &path,
            serde_json::to_string(&json!({
                "id": chat_id,
                "title": "Provider Existing",
                "model": "model",
                "mode": "agent",
                "tool_use": "agent",
                "messages": [{"role":"user","content":"old"}],
                "created_at": "2024-01-01T00:00:00Z",
                "updated_at": "2024-01-01T00:00:00Z",
                "include_project_info": true,
                "checkpoints_enabled": true,
                "previous_response_id": "resp_stale",
                "frozen_request_prefix": {
                    "schema_version": 1,
                    "created_at": "2026-05-29T00:00:00Z",
                    "system_prompt": "stale system",
                    "tools_canonical": [{"type":"function"}]
                },
                "claude_code_identity": {
                    "device_id": "device-stale",
                    "session_id": "session-stale"
                },
                "custom_future_field": {"keep": true}
            }))
            .unwrap(),
        )
        .await
        .unwrap();

        save_trajectory_snapshot(
            gcx,
            test_snapshot(
                chat_id,
                "Provider Cleared",
                vec![ChatMessage::new("user".to_string(), "new".to_string())],
            ),
        )
        .await
        .unwrap();

        let saved: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(path).await.unwrap()).unwrap();
        assert_eq!(saved["title"], "Provider Cleared");
        assert!(saved.get("previous_response_id").is_none());
        assert!(saved.get("frozen_request_prefix").is_none());
        assert!(saved.get("claude_code_identity").is_none());
        assert_eq!(saved["custom_future_field"]["keep"], true);
    }

    #[tokio::test]
    async fn trajectory_id_mismatch_http_save_does_not_overwrite_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "http-save-mismatch-guard";
        let path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        write_trajectory_file(
            &path,
            "other-chat",
            "Keep Mismatched",
            "2024-01-01T00:00:00Z",
        )
        .await;
        let before = tokio::fs::read_to_string(&path).await.unwrap();
        let payload = sample_trajectory(chat_id, "Should Not Save", "2024-01-01T00:00:01Z");

        let err = handle_v1_trajectories_save(
            State(app),
            AxumPath(chat_id.to_string()),
            hyper::body::Bytes::from(serde_json::to_vec(&payload).unwrap()),
        )
        .await
        .unwrap_err();

        assert_eq!(err.status_code, StatusCode::CONFLICT);
        assert_eq!(tokio::fs::read_to_string(path).await.unwrap(), before);
    }

    #[tokio::test]
    async fn generic_save_cannot_invalidate_the_board_owner_trajectory() {
        use crate::tasks::storage;

        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let task_id = storage::create_task(gcx.clone(), "Planner custody")
            .await
            .unwrap()
            .id;
        let (owner, meta) = storage::create_task_chat(gcx.clone(), &task_id, "task_planner")
            .await
            .ok()
            .unwrap();
        let path = storage::find_task_dir(gcx, &task_id)
            .await
            .unwrap()
            .join("trajectories/planner")
            .join(format!("{owner}.json"));
        let before = fs::read(&path).await.unwrap();
        let mut valid = sample_trajectory(&owner, "Planner Update", "2024-01-01T00:00:01Z");
        valid["mode"] = json!("task_planner");
        valid["task_meta"] = json!(meta);
        let save = |payload: &serde_json::Value| {
            handle_v1_trajectories_save(
                State(app.clone()),
                AxumPath(owner.clone()),
                hyper::body::Bytes::from(serde_json::to_vec(payload).unwrap()),
            )
        };

        for (key, invalid_value) in [
            ("mode", json!("task_agent")),
            ("messages", json!([{"role": 42}])),
        ] {
            let mut invalid = valid.clone();
            invalid[key] = invalid_value;
            let error = save(&invalid).await.unwrap_err();
            assert_eq!(error.status_code, StatusCode::CONFLICT);
            assert_eq!(fs::read(&path).await.unwrap(), before);
        }

        save(&valid).await.unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(path).await.unwrap()).unwrap();
        assert_eq!(saved["title"], "Planner Update");
    }

    #[tokio::test]
    async fn http_buddy_save_does_not_emit_generic_trajectory_sse() {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let mut rx = app.chat.trajectory_events_tx.subscribe();
        let chat_id = "http-buddy-save-no-generic-sse";
        let mut payload = sample_trajectory(chat_id, "Buddy Saved", "2024-01-01T00:00:01Z");
        payload["mode"] = json!("buddy");
        payload["buddy_meta"] = json!({
            "is_buddy_chat": true,
            "buddy_chat_kind": "investigation",
            "workflow_id": null
        });

        handle_v1_trajectories_save(
            State(app),
            AxumPath(chat_id.to_string()),
            hyper::body::Bytes::from(serde_json::to_vec(&payload).unwrap()),
        )
        .await
        .unwrap();

        assert_no_trajectory_event_for(&mut rx, std::time::Duration::from_millis(100)).await;
    }

    #[tokio::test]
    async fn trajectory_save_namespace_generic_save_does_not_overwrite_existing_buddy_file() {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "namespace-generic-buddy-collision";
        let buddy_path = dir
            .path()
            .join(".refact")
            .join("buddy")
            .join("chats")
            .join("conversations")
            .join(format!("{chat_id}.json"));
        write_buddy_conversation_file(&buddy_path, chat_id, "Keep Buddy").await;
        let before = tokio::fs::read_to_string(&buddy_path).await.unwrap();
        let mut payload = sample_trajectory(chat_id, "Generic Saved", "2024-01-01T00:00:01Z");
        payload["messages"] = json!([{ "role": "user", "content": "generic" }]);

        handle_v1_trajectories_save(
            State(app),
            AxumPath(chat_id.to_string()),
            hyper::body::Bytes::from(serde_json::to_vec(&payload).unwrap()),
        )
        .await
        .unwrap();

        assert_eq!(
            tokio::fs::read_to_string(&buddy_path).await.unwrap(),
            before
        );
        let normal_path = nested_trajectory_path(dir.path(), chat_id, chat_id);
        let saved: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(&normal_path).await.unwrap()).unwrap();
        assert_eq!(saved["title"], "Generic Saved");
        assert!(saved.get("buddy_meta").is_none());
    }

    #[tokio::test]
    async fn trajectory_save_namespace_generic_save_does_not_overwrite_existing_task_file() {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "namespace-generic-task-collision";
        let task_path = dir
            .path()
            .join(".refact")
            .join("tasks")
            .join("task-generic-collision")
            .join("trajectories")
            .join("agents")
            .join("agent-1")
            .join(format!("{chat_id}.json"));
        write_trajectory_file(&task_path, chat_id, "Keep Task", "2024-01-01T00:00:00Z").await;
        let before = tokio::fs::read_to_string(&task_path).await.unwrap();
        let payload = sample_trajectory(chat_id, "Generic Saved", "2024-01-01T00:00:01Z");

        handle_v1_trajectories_save(
            State(app),
            AxumPath(chat_id.to_string()),
            hyper::body::Bytes::from(serde_json::to_vec(&payload).unwrap()),
        )
        .await
        .unwrap();

        assert_eq!(tokio::fs::read_to_string(&task_path).await.unwrap(), before);
        let normal_path = nested_trajectory_path(dir.path(), chat_id, chat_id);
        let saved: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(&normal_path).await.unwrap()).unwrap();
        assert_eq!(saved["title"], "Generic Saved");
        assert!(saved.get("task_meta").is_none());
    }

    #[tokio::test]
    async fn trajectory_save_namespace_task_save_does_not_overwrite_existing_normal_file() {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "namespace-task-normal-collision";
        let task_id = "task-normal-collision";
        let normal_path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        write_trajectory_file(&normal_path, chat_id, "Keep Normal", "2024-01-01T00:00:00Z").await;
        let before = tokio::fs::read_to_string(&normal_path).await.unwrap();
        let task_dir = dir.path().join(".refact").join("tasks").join(task_id);
        tokio::fs::create_dir_all(&task_dir).await.unwrap();
        let mut payload = sample_trajectory(chat_id, "Task Saved", "2024-01-01T00:00:01Z");
        payload["task_meta"] = json!({
            "task_id": task_id,
            "role": "agents",
            "agent_id": "agent-1",
            "card_id": "card-1"
        });

        handle_v1_trajectories_save(
            State(app),
            AxumPath(chat_id.to_string()),
            hyper::body::Bytes::from(serde_json::to_vec(&payload).unwrap()),
        )
        .await
        .unwrap();

        assert_eq!(
            tokio::fs::read_to_string(&normal_path).await.unwrap(),
            before
        );
        let task_path = task_dir
            .join("trajectories")
            .join("agents")
            .join("agent-1")
            .join(format!("{chat_id}.json"));
        let saved: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(&task_path).await.unwrap()).unwrap();
        assert_eq!(saved["title"], "Task Saved");
        assert_eq!(saved["task_meta"]["task_id"], task_id);
    }

    #[tokio::test]
    async fn trajectory_save_namespace_buddy_save_does_not_overwrite_existing_normal_or_task_file()
    {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "namespace-buddy-normal-task-collision";
        let normal_path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        let task_path = dir
            .path()
            .join(".refact")
            .join("tasks")
            .join("task-buddy-collision")
            .join("trajectories")
            .join("planner")
            .join(format!("{chat_id}.json"));
        write_trajectory_file(&normal_path, chat_id, "Keep Normal", "2024-01-01T00:00:00Z").await;
        write_trajectory_file(&task_path, chat_id, "Keep Task", "2024-01-01T00:00:00Z").await;
        let normal_before = tokio::fs::read_to_string(&normal_path).await.unwrap();
        let task_before = tokio::fs::read_to_string(&task_path).await.unwrap();
        let mut payload = sample_trajectory(chat_id, "Buddy Saved", "2024-01-01T00:00:01Z");
        payload["mode"] = json!("buddy");
        payload["buddy_meta"] = json!({
            "is_buddy_chat": true,
            "buddy_chat_kind": "investigation",
            "workflow_id": null
        });

        handle_v1_trajectories_save(
            State(app),
            AxumPath(chat_id.to_string()),
            hyper::body::Bytes::from(serde_json::to_vec(&payload).unwrap()),
        )
        .await
        .unwrap();

        assert_eq!(
            tokio::fs::read_to_string(&normal_path).await.unwrap(),
            normal_before
        );
        assert_eq!(
            tokio::fs::read_to_string(&task_path).await.unwrap(),
            task_before
        );
        let buddy_path = dir
            .path()
            .join(".refact")
            .join("buddy")
            .join("chats")
            .join("conversations")
            .join(format!("{chat_id}.json"));
        let saved: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(&buddy_path).await.unwrap()).unwrap();
        assert_eq!(saved["title"], "Buddy Saved");
        assert_eq!(saved["buddy_meta"]["is_buddy_chat"], true);
    }

    #[tokio::test]
    async fn trajectory_save_namespace_task_and_buddy_meta_rejects_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "namespace-task-buddy-meta-conflict";
        let task_id = "task-meta-conflict";
        tokio::fs::create_dir_all(dir.path().join(".refact").join("tasks").join(task_id))
            .await
            .unwrap();
        let mut payload = sample_trajectory(chat_id, "Meta Conflict", "2024-01-01T00:00:01Z");
        payload["task_meta"] = json!({
            "task_id": task_id,
            "role": "planner",
            "planner_chat_id": chat_id
        });
        payload["buddy_meta"] = json!({
            "is_buddy_chat": true,
            "buddy_chat_kind": "investigation",
            "workflow_id": null
        });

        let err = handle_v1_trajectories_save(
            State(app),
            AxumPath(chat_id.to_string()),
            hyper::body::Bytes::from(serde_json::to_vec(&payload).unwrap()),
        )
        .await
        .unwrap_err();

        assert_eq!(err.status_code, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(err.message.contains("both task_meta and buddy_meta"));
        assert!(!tokio::fs::try_exists(
            dir.path()
                .join(".refact")
                .join("trajectories")
                .join(format!("{chat_id}.json"))
        )
        .await
        .unwrap());
        assert!(!tokio::fs::try_exists(
            dir.path()
                .join(".refact")
                .join("buddy")
                .join("chats")
                .join("conversations")
                .join(format!("{chat_id}.json"))
        )
        .await
        .unwrap());
        assert!(!tokio::fs::try_exists(
            dir.path()
                .join(".refact")
                .join("tasks")
                .join(task_id)
                .join("trajectories")
                .join("planner")
                .join(format!("{chat_id}.json"))
        )
        .await
        .unwrap());
    }

    #[tokio::test]
    async fn trajectory_save_namespace_malformed_non_null_task_meta_rejects_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "namespace-malformed-task-meta";
        let mut payload = sample_trajectory(chat_id, "Malformed Task", "2024-01-01T00:00:01Z");
        payload["task_meta"] = json!({"task_id": "task-malformed"});

        let err = handle_v1_trajectories_save(
            State(app),
            AxumPath(chat_id.to_string()),
            hyper::body::Bytes::from(serde_json::to_vec(&payload).unwrap()),
        )
        .await
        .unwrap_err();

        assert_eq!(err.status_code, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(err.message.contains("Invalid task_meta"));
        assert!(!tokio::fs::try_exists(
            dir.path()
                .join(".refact")
                .join("trajectories")
                .join(format!("{chat_id}.json"))
        )
        .await
        .unwrap());
        assert!(!tokio::fs::try_exists(
            dir.path()
                .join(".refact")
                .join("tasks")
                .join("task-malformed")
        )
        .await
        .unwrap());
    }

    #[tokio::test]
    async fn trajectory_id_mismatch_title_generation_does_not_update_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let chat_id = "title-mismatch-guard";
        let trajectories_dir = dir.path().join(".refact").join("trajectories");
        let path = trajectories_dir.join(format!("{chat_id}.json"));
        write_trajectory_file(&path, "other-chat", "New Chat", "2024-01-01T00:00:00Z").await;
        let before = tokio::fs::read_to_string(&path).await.unwrap();

        spawn_title_generation_task(
            gcx,
            chat_id.to_string(),
            vec![json!({"role":"user","content":"Generate guarded title"})],
            path.clone(),
            TrajectorySourceIdentity::Normal,
        );
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        assert_eq!(tokio::fs::read_to_string(path).await.unwrap(), before);
    }

    #[tokio::test]
    async fn title_generation_mismatched_backing_file_does_not_update_active_session() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "title-active-mismatch-guard";
        let trajectories_dir = dir.path().join(".refact").join("trajectories");
        let path = trajectories_dir.join(format!("{chat_id}.json"));
        write_trajectory_file(&path, "other-chat", "New Chat", "2024-01-01T00:00:00Z").await;
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        {
            let mut session = session_arc.lock().await;
            session.thread.title = "New Chat".to_string();
            session.thread.is_title_generated = false;
        }
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc.clone());

        spawn_title_generation_task(
            gcx,
            chat_id.to_string(),
            vec![json!({"role":"user","content":"Generate guarded active title"})],
            path.clone(),
            TrajectorySourceIdentity::Normal,
        );
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        let session = session_arc.lock().await;
        assert_eq!(session.thread.title, "New Chat");
        assert!(!session.thread.is_title_generated);
    }

    #[tokio::test]
    async fn generic_title_generation_with_active_buddy_updates_file_and_sse_only() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let mut rx = app.chat.trajectory_events_tx.subscribe();
        let chat_id = "title-generic-active-buddy";
        let trajectories_dir = dir.path().join(".refact").join("trajectories");
        let path = trajectories_dir.join(format!("{chat_id}.json"));
        let expected_title = "Generic collision request";
        write_trajectory_file_with_user_message(&path, chat_id, "New Chat", expected_title).await;
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        {
            let mut session = session_arc.lock().await;
            session.thread.title = "Buddy Session Title".to_string();
            session.thread.mode = "buddy".to_string();
            session.thread.buddy_meta = Some(buddy_thread_meta());
            session.thread.is_title_generated = false;
            session.trajectory_events_tx = Some(app.chat.trajectory_events_tx.clone());
        }
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc.clone());

        spawn_title_generation_task(
            gcx,
            chat_id.to_string(),
            vec![json!({"role":"user","content":expected_title})],
            path.clone(),
            TrajectorySourceIdentity::Normal,
        );

        wait_for_file_title(&path, expected_title).await;
        let event = wait_for_trajectory_event(&mut rx, chat_id).await;
        assert_eq!(event.event_type, "updated");
        assert_eq!(event.title.as_deref(), Some(expected_title));
        assert_eq!(event.is_title_generated, Some(true));
        assert_eq!(event.session_state.as_deref(), Some("idle"));
        let session = session_arc.lock().await;
        assert_eq!(session.thread.title, "Buddy Session Title");
        assert!(!session.thread.is_title_generated);
        drop(session);

        let original = tokio::fs::read(&path).await.unwrap();
        let mut stale: TrajectoryData = serde_json::from_slice(&original).unwrap();
        stale.title = "Stale generated title".to_string();
        stale
            .extra
            .insert("isTitleGenerated".to_string(), json!(true));
        let mut replacement: serde_json::Value = serde_json::from_slice(&original).unwrap();
        replacement["created_at"] = json!("replacement-identity");
        replacement["messages"] = json!([]);
        let replacement = serde_json::to_vec(&replacement).unwrap();
        let tmp = unique_trajectory_tmp_path(&path);
        tokio::fs::write(&tmp, &replacement).await.unwrap();
        atomic_write_file(&tmp, &path).await.unwrap();
        let written =
            write_title_if_unchanged(&path, &original, &stale, TrajectorySourceIdentity::Normal)
                .await
                .unwrap();
        assert_eq!(tokio::fs::read(&path).await.unwrap(), replacement);
        assert!(!written);
    }

    #[tokio::test]
    async fn buddy_title_generation_with_active_generic_updates_file_without_generic_sse() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let mut rx = app.chat.trajectory_events_tx.subscribe();
        let chat_id = "title-buddy-active-generic";
        let buddy_dir = dir
            .path()
            .join(".refact")
            .join("buddy")
            .join("chats")
            .join("conversations");
        let path = buddy_dir.join(format!("{chat_id}.json"));
        let expected_title = "Buddy collision request";
        write_buddy_conversation_file(&path, chat_id, "New Chat").await;
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        {
            let mut session = session_arc.lock().await;
            session.thread.title = "Generic Session Title".to_string();
            session.thread.is_title_generated = false;
            session.trajectory_events_tx = Some(app.chat.trajectory_events_tx.clone());
        }
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc.clone());

        spawn_title_generation_task(
            gcx,
            chat_id.to_string(),
            vec![json!({"role":"user","content":expected_title})],
            path.clone(),
            TrajectorySourceIdentity::Buddy,
        );

        wait_for_file_title(&path, expected_title).await;
        let session = session_arc.lock().await;
        assert_eq!(session.thread.title, "Generic Session Title");
        assert!(!session.thread.is_title_generated);
        drop(session);
        assert_no_trajectory_event_for(&mut rx, std::time::Duration::from_millis(200)).await;
    }

    #[tokio::test]
    async fn task_title_generation_with_active_normal_updates_task_file_only() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let mut rx = app.chat.trajectory_events_tx.subscribe();
        let chat_id = "title-task-active-normal";
        let task_meta = task_meta(
            "task-title-normal",
            "agents",
            Some("agent-1"),
            Some("card-1"),
            None,
        );
        let path = dir
            .path()
            .join(".refact")
            .join("tasks")
            .join("task-title-normal")
            .join("trajectories")
            .join("agents")
            .join("agent-1")
            .join(format!("{chat_id}.json"));
        let expected_title = "Task collision request";
        write_task_trajectory_file_with_user_message(
            &path,
            chat_id,
            "New Chat",
            expected_title,
            &task_meta,
        )
        .await;
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        {
            let mut session = session_arc.lock().await;
            session.thread.title = "Normal Session Title".to_string();
            session.thread.is_title_generated = false;
            session.trajectory_events_tx = Some(app.chat.trajectory_events_tx.clone());
        }
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc.clone());

        spawn_title_generation_task(
            gcx,
            chat_id.to_string(),
            vec![json!({"role":"user","content":expected_title})],
            path.clone(),
            TrajectorySourceIdentity::from_task_meta(&task_meta),
        );

        wait_for_file_title(&path, expected_title).await;
        let event = wait_for_trajectory_event(&mut rx, chat_id).await;
        assert_eq!(event.event_type, "updated");
        assert_eq!(event.title.as_deref(), Some(expected_title));
        assert_eq!(event.task_id.as_deref(), Some("task-title-normal"));
        assert_eq!(event.task_role.as_deref(), Some("agents"));
        assert_eq!(event.agent_id.as_deref(), Some("agent-1"));
        assert_eq!(event.card_id.as_deref(), Some("card-1"));
        let session = session_arc.lock().await;
        assert_eq!(session.thread.title, "Normal Session Title");
        assert!(!session.thread.is_title_generated);
    }

    #[tokio::test]
    async fn g_live_title_is_cancelled_on_session_close() {
        let dir = tempfile::tempdir().unwrap();
        let (_, app) = make_app_with_workspace(dir.path()).await;
        let session = Arc::new(AMutex::new(ChatSession::new("g-close-title".into())));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (mut release_tx, release_rx) = tokio::sync::oneshot::channel();
        {
            let mut live = session.lock().await;
            live.add_message(ChatMessage::new("user".into(), "G title question".into()));
            LIVE_TITLE_GATE.sync_scope(StdMutex::new(Some((started_tx, release_rx))), || {
                start_live_title(&app, &session, &mut live);
            });
            assert_eq!(live.post_turn_task_handles.len(), 1);
        }
        started_rx.await.unwrap();
        {
            let mut live = session.lock().await;
            assert!(!live.post_turn_task_handles[0].is_finished());
            live.close_event_channel();
            assert!(live.post_turn_task_handles.is_empty());
        }
        release_tx.closed().await;
        assert!(release_tx.send(()).is_err(), "session close must drop the held title future");
    }

    #[tokio::test]
    async fn g_title_lookup_uses_only_its_committed_scope_snapshot() {
        use crate::client_state::refresh;
        use crate::yaml_configs::customization_registry::committed_registry;

        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let mut snapshots = Vec::new();
        for (name, template) in [("first", "Title template A"), ("second", "Title template B")] {
            let root = dir.path().join(name);
            std::fs::create_dir(&root).unwrap();
            let root = dunce::canonicalize(root).unwrap();
            *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
            gcx.client_state_refresh.modes_changed();
            refresh::publish_current_modes_for_test(&gcx).await;
            let modes = gcx.client_state_refresh.committed_chat_modes(Some(&root)).unwrap();
            let config = serde_yaml::from_str(&format!(
                "schema_version: 1\nid: title_generation\nmessages:\n  user_template: {template}\n",
            )).unwrap();
            let mut ancillary = TitleRegistry::default();
            ancillary.subagents.insert(TITLE_GENERATION_SUBAGENT_ID.into(), config);
            gcx.project_registry_cache.write().unwrap().insert(root, ancillary);
            snapshots.push(TitleLookup::Committed(committed_registry(&gcx, &modes)));
        }
        for (lookup, expected) in snapshots.iter().zip(["Title template A", "Title template B"]) {
            let config = lookup.config(&gcx).await.unwrap();
            assert_eq!(config.messages.user_template.as_deref(), Some(expected));
        }
        assert_eq!(gcx.client_state_refresh.legacy_modes_load_count(), 0);
    }

    #[tokio::test]
    async fn live_title_updates_while_writer_and_claimed_send_are_held() {
        let dir = tempfile::tempdir().unwrap();
        let (_, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "title-generic-active-generic";
        let (writer, path) = hold_live_writer_for_test(&app, chat_id).await;
        let mut rx = app.chat.trajectory_events_tx.subscribe();
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.into())));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.into(), session_arc.clone());
        {
            let mut live = session_arc.lock().await;
            live.thread.title = "New Chat".into();
            live.commands_taken = 1;
            live.add_message(ChatMessage::new(
                "user".into(),
                "Generic active request".into(),
            ));
            live.trajectory_events_tx = Some(app.chat.trajectory_events_tx.clone());
            start_live_title(&app, &session_arc, &mut live);
        }
        let event = wait_for_trajectory_event(&mut rx, chat_id).await;
        let title = event.title.unwrap();
        assert_eq!(title, "Generic active request");
        {
            let live = session_arc.lock().await;
            assert_eq!(live.thread.title, title);
            assert_eq!(live.commands_taken, 1);
            assert!(live.thread.is_title_generated);
        }
        assert!(!path.exists());
        drop(writer);
        wait_live_writer_for_test(&app, &session_arc).await;
        let saved = load_trajectory_for_chat(app.gcx.clone(), chat_id)
            .await
            .unwrap();
        assert_eq!(saved.thread.title, title);
    }

    #[tokio::test]
    async fn live_title_cas_rejects_changed_placeholder_and_replaced_incarnation() {
        let dir = tempfile::tempdir().unwrap();
        let (_, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "title-cas";
        let owner = Arc::new(AMutex::new(ChatSession::new(chat_id.into())));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.into(), owner.clone());
        let incarnation = {
            let mut live = owner.lock().await;
            live.set_title("Untitled".into(), false);
            live.settings_revision().incarnation()
        };
        let source = TrajectorySourceIdentity::Normal;
        apply_live_generated_title(
            &app,
            Arc::downgrade(&owner),
            chat_id,
            &source,
            incarnation,
            "New Chat",
            "Generated",
        )
        .await;
        let version = {
            let mut live = owner.lock().await;
            assert_eq!(live.thread.title, "Untitled");
            live.reset_settings_incarnation();
            live.trajectory_version
        };
        apply_live_generated_title(
            &app,
            Arc::downgrade(&owner),
            chat_id,
            &source,
            incarnation,
            "Untitled",
            "Generated",
        )
        .await;
        let live = owner.lock().await;
        assert_eq!(live.thread.title, "Untitled");
        assert!(!live.thread.is_title_generated);
        assert_eq!(live.trajectory_version, version);
    }

    #[tokio::test]
    async fn active_buddy_title_generation_uses_set_title_side_effects_without_generic_sse() {
        let dir = tempfile::tempdir().unwrap();
        let (_, app) = make_app_with_workspace(dir.path()).await;
        let mut trajectory_rx = app.chat.trajectory_events_tx.subscribe();
        let chat_id = "title-buddy-set-title-event";
        let buddy_dir = dir
            .path()
            .join(".refact")
            .join("buddy")
            .join("chats")
            .join("conversations");
        let path = buddy_dir.join(format!("{chat_id}.json"));
        let expected_title = "Buddy event request";
        write_buddy_conversation_file(&path, chat_id, "New Chat").await;
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        {
            let mut session = session_arc.lock().await;
            session.thread.title = "New Chat".to_string();
            session.thread.mode = "buddy".to_string();
            session.thread.buddy_meta = Some(buddy_thread_meta());
            session.thread.is_title_generated = false;
            session.messages.push(ChatMessage::new(
                "user".to_string(),
                expected_title.to_string(),
            ));
            session.trajectory_events_tx = Some(app.chat.trajectory_events_tx.clone());
        }
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc.clone());

        {
            let mut live = session_arc.lock().await;
            start_live_title(&app, &session_arc, &mut live);
        }
        wait_for_session_title(&session_arc, expected_title).await;
        {
            let session = session_arc.lock().await;
            assert!(session.trajectory_version > 0);
        }
        assert_no_trajectory_event_for(&mut trajectory_rx, std::time::Duration::from_millis(200))
            .await;
    }

    #[tokio::test]
    async fn title_generation_backing_file_matcher_rejects_source_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let chat_id = "title-source-match";
        let generic_path = dir.path().join("generic.json");
        let buddy_path = dir.path().join("buddy.json");
        let task_path = dir.path().join("task.json");
        let invalid_path = dir.path().join("invalid.json");
        let task_meta = task_meta(
            "task-title-source",
            "agents",
            Some("agent-title-source"),
            Some("card-title-source"),
            None,
        );
        let task_source = TrajectorySourceIdentity::from_task_meta(&task_meta);
        write_trajectory_file(
            &generic_path,
            chat_id,
            "Generic Title",
            "2024-01-01T00:00:00Z",
        )
        .await;
        write_buddy_conversation_file(&buddy_path, chat_id, "Buddy Title").await;
        write_task_trajectory_file_with_user_message(
            &task_path,
            chat_id,
            "Task Title",
            "task title source",
            &task_meta,
        )
        .await;
        let mut invalid = sample_trajectory(chat_id, "Invalid", "2024-01-01T00:00:00Z");
        invalid["task_meta"] = serde_json::to_value(&task_meta).unwrap();
        invalid["buddy_meta"] = json!({"is_buddy_chat": true, "buddy_chat_kind": "investigation"});
        tokio::fs::write(&invalid_path, serde_json::to_string(&invalid).unwrap())
            .await
            .unwrap();

        assert!(
            title_generation_backing_file_matches(
                &generic_path,
                chat_id,
                &TrajectorySourceIdentity::Normal,
            )
            .await
        );
        assert!(
            title_generation_backing_file_matches(
                &buddy_path,
                chat_id,
                &TrajectorySourceIdentity::Buddy,
            )
            .await
        );
        assert!(title_generation_backing_file_matches(&task_path, chat_id, &task_source).await);
        assert!(
            !title_generation_backing_file_matches(
                &generic_path,
                chat_id,
                &TrajectorySourceIdentity::Buddy,
            )
            .await
        );
        assert!(
            !title_generation_backing_file_matches(
                &buddy_path,
                chat_id,
                &TrajectorySourceIdentity::Normal,
            )
            .await
        );
        assert!(
            !title_generation_backing_file_matches(
                &task_path,
                chat_id,
                &TrajectorySourceIdentity::Normal,
            )
            .await
        );
        assert!(!title_generation_backing_file_matches(&invalid_path, chat_id, &task_source).await);
    }

    #[tokio::test]
    async fn pristine_session_is_born_clean_and_heals_from_late_trajectory() {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "subchat-late-trajectory";

        let session_arc = crate::chat::get_or_create_session_with_trajectory(
            app.clone(),
            &app.chat.sessions,
            chat_id,
        )
        .await
        .unwrap();
        let mut chat_rx = {
            let session = session_arc.lock().await;
            assert!(session.messages.is_empty());
            assert!(!session.trajectory_dirty);
            session.subscribe()
        };

        let path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        write_trajectory_file_with_user_message(&path, chat_id, "Child Chat", "child work").await;

        let reopened = crate::chat::get_or_create_session_with_trajectory(
            app.clone(),
            &app.chat.sessions,
            chat_id,
        )
        .await
        .unwrap();
        assert!(Arc::ptr_eq(&session_arc, &reopened));
        assert!(reopened.lock().await.messages.is_empty());
        process_trajectory_change(app.gcx.clone(), chat_id, false).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let json = chat_rx.recv().await.unwrap();
                let envelope: EventEnvelope = serde_json::from_str(&json).unwrap();
                if matches!(envelope.event, ChatEvent::Snapshot { messages, .. } if messages.len() == 1) {
                    break;
                }
            }
        }).await.unwrap();
        let session = reopened.lock().await;
        assert_eq!(session.messages.len(), 1);
        assert_eq!(session.thread.title, "Child Chat");
        assert!(!session.trajectory_dirty);
    }

    #[tokio::test]
    async fn pristine_session_save_does_not_overwrite_late_trajectory() {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "subchat-cleanup-no-clobber";

        let session_arc = crate::chat::get_or_create_session_with_trajectory(
            app.clone(),
            &app.chat.sessions,
            chat_id,
        )
        .await
        .unwrap();

        let path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        write_trajectory_file_with_user_message(&path, chat_id, "Child Chat", "child work").await;

        bind_live_writer(&app, &session_arc).await.unwrap();
        let live = session_arc.lock().await;
        assert!(!live.trajectory_dirty);
        let status = live.persistence_source.as_ref().unwrap().status();
        assert_eq!(status.pending_since, None);
        assert!(!dir
            .path()
            .join(".refact/trajectories")
            .join(chat_id)
            .join(format!("{chat_id}.json"))
            .exists());
        drop(live);

        let raw: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(&path).await.unwrap()).unwrap();
        assert_eq!(raw["messages"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn stale_refresh_skips_busy_dirty_or_drafting_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "subchat-refresh-guards";

        let path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        write_trajectory_file_with_user_message(&path, chat_id, "Child Chat", "child work").await;

        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc.clone());

        {
            let mut session = session_arc.lock().await;
            session.trajectory_dirty = true;
        }
        assert!(!refresh_session_from_trajectory_if_stale(app.clone(), chat_id, false).await);

        {
            let mut session = session_arc.lock().await;
            session.trajectory_dirty = false;
            session.runtime.state = SessionState::Generating;
        }
        assert!(!refresh_session_from_trajectory_if_stale(app.clone(), chat_id, false).await);

        {
            let mut session = session_arc.lock().await;
            session.runtime.state = SessionState::Idle;
            session.draft_message = Some(ChatMessage::new("user".to_string(), "draft".to_string()));
        }
        assert!(!refresh_session_from_trajectory_if_stale(app.clone(), chat_id, false).await);

        {
            let mut session = session_arc.lock().await;
            session.draft_message = None;
        }
        assert!(refresh_session_from_trajectory_if_stale(app.clone(), chat_id, false).await);
        let session = session_arc.lock().await;
        assert_eq!(session.messages.len(), 1);
    }

    #[tokio::test]
    async fn watcher_replaces_stale_child_seed_messages_without_reopening() {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "subchat-reopen-refresh";

        let path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        let mut trajectory = sample_trajectory(chat_id, "Child Chat", "2024-01-01T00:00:01Z");
        trajectory["parent_id"] = json!("parent-chat");
        trajectory["link_type"] = json!("subagent");
        trajectory["messages"] = json!([{ "role": "user", "content": "seed prompt" }]);
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&path, serde_json::to_string(&trajectory).unwrap())
            .await
            .unwrap();

        let session_arc = crate::chat::get_or_create_session_with_trajectory(
            app.clone(),
            &app.chat.sessions,
            chat_id,
        )
        .await
        .unwrap();
        {
            let session = session_arc.lock().await;
            assert_eq!(session.messages.len(), 1);
            assert_eq!(session.thread.parent_id.as_deref(), Some("parent-chat"));
        }

        trajectory["messages"] = json!([
            { "role": "user", "content": "seed prompt" },
            { "role": "assistant", "content": "final answer" }
        ]);
        tokio::fs::write(&path, serde_json::to_string(&trajectory).unwrap())
            .await
            .unwrap();

        let reopened = crate::chat::get_or_create_session_with_trajectory(
            app.clone(),
            &app.chat.sessions,
            chat_id,
        )
        .await
        .unwrap();
        assert!(Arc::ptr_eq(&session_arc, &reopened));
        assert_eq!(reopened.lock().await.messages.len(), 1);
        process_trajectory_change(app.gcx.clone(), chat_id, false).await;
        let session = reopened.lock().await;
        assert_eq!(session.messages.len(), 2);
        assert_eq!(
            session.messages[1].content.content_text_only(),
            "final answer"
        );
    }

    #[tokio::test]
    async fn trajectory_id_missing_is_not_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join("missing-id.json");
        let mut payload = sample_trajectory("missing-id", "Missing Id", "2024-01-01T00:00:00Z");
        payload.as_object_mut().unwrap().remove("id");
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&path, serde_json::to_string(&payload).unwrap())
            .await
            .unwrap();

        assert!(load_trajectory_for_chat(gcx, "missing-id").await.is_none());
    }

    #[tokio::test]
    async fn model_contract_migration_leaves_inactive_legacy_trajectory_unmodified() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let chat_id = "legacy-model-contract-inactive";
        let path = dir.path().join(".refact/trajectories").join(format!("{chat_id}.json"));
        write_trajectory_file_with_user_message(&path, chat_id, "Legacy", "Original message").await;
        let before = fs::read(&path).await.unwrap();
        assert!(serde_json::from_slice::<Value>(&before).unwrap().get("model_contract_version").is_none());

        let loaded = load_trajectory_for_chat(gcx, chat_id).await.unwrap();
        assert_eq!(loaded.thread.model_contract_version, 0);
        assert!(loaded.thread.allow_mcp_tools && loaded.thread.allow_skills_tools);
        assert_eq!(loaded.messages.len(), 1);
        assert_eq!(fs::read(&path).await.unwrap(), before);
    }

    #[test]
    fn test_validate_trajectory_id_rejects_forward_slash() {
        assert!(validate_trajectory_id("a/b").is_err());
        assert!(validate_trajectory_id("/absolute").is_err());
    }

    #[test]
    fn test_validate_trajectory_id_rejects_backslash() {
        assert!(validate_trajectory_id("a\\b").is_err());
        assert!(validate_trajectory_id("\\windows\\path").is_err());
    }

    #[test]
    fn test_validate_trajectory_id_rejects_null_byte() {
        assert!(validate_trajectory_id("test\0id").is_err());
    }

    #[test]
    fn test_validate_trajectory_id_accepts_valid() {
        assert!(validate_trajectory_id("abc-123").is_ok());
        assert!(validate_trajectory_id("chat_456").is_ok());
        assert!(validate_trajectory_id("550e8400-e29b-41d4-a716-446655440000").is_ok());
        assert!(validate_trajectory_id("planner-task-1").is_ok());
        assert!(validate_trajectory_id("A1b2C3").is_ok());
    }

    #[test]
    fn test_validate_trajectory_id_rejects_empty() {
        assert!(validate_trajectory_id("").is_err());
    }

    #[test]
    fn test_validate_trajectory_id_rejects_too_long() {
        let long_id = "a".repeat(129);
        assert!(validate_trajectory_id(&long_id).is_err());
        let max_id = "a".repeat(128);
        assert!(validate_trajectory_id(&max_id).is_ok());
    }

    #[test]
    fn test_validate_trajectory_id_rejects_invalid_chars() {
        assert!(validate_trajectory_id("has space").is_err());
        assert!(validate_trajectory_id("has.dot").is_err());
        assert!(validate_trajectory_id("has@symbol").is_err());
        assert!(validate_trajectory_id("has#hash").is_err());
    }

    #[test]
    fn test_trajectory_meta_uses_bounded_title() {
        let data = TrajectoryData {
            id: "big-title-chat".to_string(),
            title: "B".repeat(1024 * 1024),
            created_at: "2024-01-01T00:00:00Z".to_string(),
            updated_at: "2024-01-01T00:00:00Z".to_string(),
            model: "model".to_string(),
            mode: "agent".to_string(),
            tool_use: "agent".to_string(),
            messages: Vec::new(),
            extra: serde_json::Map::new(),
        };
        let meta = trajectory_data_to_meta(&data);
        assert_eq!(meta.title.chars().count(), TRAJECTORY_META_TITLE_MAX_CHARS);
    }

    #[test]
    fn test_cursor_precedes_item_matches_descending_order() {
        assert!(cursor_precedes_item(
            ("2024-01-01T00:00:00Z", "a"),
            ("2024-01-02T00:00:00Z", "b"),
        ));
        assert!(cursor_precedes_item(
            ("2024-01-01T00:00:00Z", "a"),
            ("2024-01-01T00:00:00Z", "b"),
        ));
        assert!(!cursor_precedes_item(
            ("2024-01-03T00:00:00Z", "a"),
            ("2024-01-02T00:00:00Z", "b"),
        ));
    }

    #[test]
    fn build_title_generation_context_skips_hidden_plan_and_event_roles() {
        let messages = vec![
            json!({"role": "user", "content": "Visible user request"}),
            json!({
                "role": "plan",
                "content": "Hidden base plan must not title the chat",
                "extra": {"plan": {"mode": "agent", "version": 1}}
            }),
            json!({
                "role": "event",
                "content": "Hidden plan delta must not title the chat",
                "extra": {
                    "event": {
                        "subkind": "plan_delta",
                        "source": "tool.update_plan",
                        "payload": {"seq": 1}
                    }
                }
            }),
            json!({"role": "assistant", "content": "Visible assistant response"}),
        ];

        let context = build_title_generation_context(&messages);

        assert!(context.contains("Visible user request"));
        assert!(context.contains("Visible assistant response"));
        assert!(!context.contains("Hidden base plan"));
        assert!(!context.contains("Hidden plan delta"));
    }

    #[test]
    fn build_title_generation_context_skips_ui_only_reactive_compaction_report() {
        let messages = vec![
            json!({
                "role": "summarization",
                "content": "Legacy diagnostic report",
                "summarization_tier": "legacy_reactive",
                "_ui_only": true
            }),
            json!({"role": "user", "content": "Fix sanitizers"}),
        ];
        let context = build_title_generation_context(&messages);
        assert!(context.contains("Fix sanitizers"));
        assert!(!context.contains("Legacy diagnostic report"));
    }

    #[test]
    fn build_title_generation_context_skips_extra_ui_only_reactive_report() {
        let messages = vec![
            json!({
                "role": "summarization",
                "content": "Legacy diagnostic report",
                "summarization_tier": "legacy_reactive",
                "extra": {"_ui_only": true}
            }),
            json!({"role": "user", "content": "Fix sanitizers"}),
        ];
        let context = build_title_generation_context(&messages);
        assert!(context.contains("Fix sanitizers"));
        assert!(!context.contains("Legacy diagnostic report"));
    }

    #[test]
    fn test_fix_tool_call_indexes_sets_missing() {
        use crate::call_validation::{ChatToolCall, ChatToolFunction};
        let mut messages = vec![ChatMessage {
            role: "assistant".to_string(),
            tool_calls: Some(vec![
                ChatToolCall {
                    id: "call_1".to_string(),
                    index: None,
                    function: ChatToolFunction {
                        name: "test".to_string(),
                        arguments: "{}".to_string(),
                    },
                    tool_type: "function".to_string(),
                    extra_content: None,
                    started_at_ms: None,
                    completed_at_ms: None,
                },
                ChatToolCall {
                    id: "call_2".to_string(),
                    index: None,
                    function: ChatToolFunction {
                        name: "test2".to_string(),
                        arguments: "{}".to_string(),
                    },
                    tool_type: "function".to_string(),
                    extra_content: None,
                    started_at_ms: None,
                    completed_at_ms: None,
                },
            ]),
            ..Default::default()
        }];
        fix_tool_call_indexes(&mut messages);
        let tool_calls = messages[0].tool_calls.as_ref().unwrap();
        assert_eq!(tool_calls[0].index, Some(0));
        assert_eq!(tool_calls[1].index, Some(1));
    }

    #[test]
    fn test_fix_tool_call_indexes_preserves_existing() {
        use crate::call_validation::{ChatToolCall, ChatToolFunction};
        let mut messages = vec![ChatMessage {
            role: "assistant".to_string(),
            tool_calls: Some(vec![ChatToolCall {
                id: "call_1".to_string(),
                index: Some(5),
                function: ChatToolFunction {
                    name: "test".to_string(),
                    arguments: "{}".to_string(),
                },
                tool_type: "function".to_string(),
                extra_content: None,
                started_at_ms: None,
                completed_at_ms: None,
            }]),
            ..Default::default()
        }];
        fix_tool_call_indexes(&mut messages);
        let tool_calls = messages[0].tool_calls.as_ref().unwrap();
        assert_eq!(tool_calls[0].index, Some(5));
    }

    fn metric_scan_tool_call(
        id: &str,
        name: &str,
        arguments: serde_json::Value,
    ) -> crate::call_validation::ChatToolCall {
        crate::call_validation::ChatToolCall {
            id: id.to_string(),
            index: None,
            function: crate::call_validation::ChatToolFunction {
                arguments: arguments.to_string(),
                name: name.to_string(),
            },
            tool_type: "function".to_string(),
            extra_content: None,
            started_at_ms: None,
            completed_at_ms: None,
        }
    }

    fn metric_scan_usage(
        prompt: usize,
        completion: usize,
        total: usize,
        cache_read: Option<usize>,
        cache_creation: Option<usize>,
        total_usd: Option<f64>,
    ) -> crate::call_validation::ChatUsage {
        crate::call_validation::ChatUsage {
            prompt_tokens: prompt,
            completion_tokens: completion,
            total_tokens: total,
            cache_read_tokens: cache_read,
            cache_creation_tokens: cache_creation,
            metering_usd: total_usd.map(|total_usd| crate::call_validation::MeteringUsd {
                prompt_usd: 0.0,
                generated_usd: 0.0,
                cache_read_usd: None,
                cache_creation_usd: None,
                total_usd,
            }),
        }
    }

    fn metric_scan_fixture_messages() -> Vec<ChatMessage> {
        vec![
            ChatMessage {
                role: "user".to_string(),
                content: ChatContent::Multimodal(vec![
                    crate::call_validation::MultimodalElement {
                        m_type: "text".to_string(),
                        m_content: "please refactor".to_string(),
                    },
                    crate::call_validation::MultimodalElement {
                        m_type: "image/png".to_string(),
                        m_content: "base64".to_string(),
                    },
                ]),
                ..Default::default()
            },
            ChatMessage {
                role: "assistant".to_string(),
                thinking_blocks: Some(vec![json!({"type": "thinking", "thinking": "plan it"})]),
                tool_calls: Some(vec![
                    metric_scan_tool_call(
                        "call-a",
                        "tasks_set",
                        json!({"tasks": [
                            {"status": "completed"},
                            {"status": "FAILED"},
                            {"status": "in_progress"},
                        ]}),
                    ),
                    metric_scan_tool_call("call-r", "cat", json!({"paths": "a.rs"})),
                ]),
                usage: Some(metric_scan_usage(
                    100,
                    50,
                    150,
                    Some(10),
                    Some(5),
                    Some(0.03),
                )),
                ..Default::default()
            },
            ChatMessage {
                role: "tool".to_string(),
                tool_call_id: "call-a".to_string(),
                usage: Some(metric_scan_usage(1, 2, 3, None, None, None)),
                ..Default::default()
            },
            ChatMessage {
                role: "tool".to_string(),
                tool_call_id: "call-r".to_string(),
                tool_failed: Some(true),
                ..Default::default()
            },
            ChatMessage {
                role: "diff".to_string(),
                content: ChatContent::SimpleText(
                    json!([
                        {"file_name": "a.rs", "lines_add": "a\nb\nc", "lines_remove": "y\nz"},
                        {"file_name": "b.rs", "lines_add": "x\n", "lines_remove": ""},
                    ])
                    .to_string(),
                ),
                ..Default::default()
            },
            ChatMessage {
                role: "assistant".to_string(),
                tool_calls: Some(vec![metric_scan_tool_call(
                    "call-b",
                    "tasks_set",
                    json!({"tasks": [{"status": "done"}, {"status": "done"}]}),
                )]),
                ..Default::default()
            },
            ChatMessage {
                role: "tool".to_string(),
                tool_call_id: "call-b".to_string(),
                tool_failed: Some(true),
                ..Default::default()
            },
            ChatMessage {
                role: "assistant".to_string(),
                tool_calls: Some(vec![metric_scan_tool_call(
                    "call-c",
                    "tasks_set",
                    json!({"not_tasks": []}),
                )]),
                ..Default::default()
            },
            ChatMessage {
                role: "tool".to_string(),
                tool_call_id: "call-c".to_string(),
                ..Default::default()
            },
            ChatMessage {
                role: "diff".to_string(),
                content: ChatContent::SimpleText("not json".to_string()),
                ..Default::default()
            },
            ChatMessage {
                role: "assistant".to_string(),
                content: ChatContent::SimpleText("done".to_string()),
                usage: Some(metric_scan_usage(200, 100, 300, None, None, None)),
                ..Default::default()
            },
        ]
    }

    #[test]
    fn author_metrics_match_durable_index_and_clear_the_last_avatar() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shared.json");
        let mut data = json!({
            "id":"shared", "title":"Shared", "created_at":"2026-01-01T00:00:00Z",
            "updated_at":"2026-01-02T00:00:00Z", "model":"model", "mode":"chat", "tool_use":"agent",
            "messages":[
                {"role":"user", "content":"legacy"},
                {"role":"user", "content":"one", "author":{"name":"Alice", "id":"a", "at_ms":1}},
                {"role":"assistant", "content":"two", "author":{"name":"Skip", "id":"s", "at_ms":2}},
                {"role":"user", "content":"three", "author":{"name":"Ben", "id":"b", "at_ms":3}},
                {"role":"user", "content":"four", "author":{"name":"Alice", "id":"a", "at_ms":4}}
            ]
        });
        std::fs::write(&path, data.to_string()).unwrap();
        let saved = scan_saved_trajectory_metrics(data["messages"].as_array().unwrap());
        let messages = parse_stored_messages(data["messages"].clone()).unwrap();
        let expected = json!([{"id":"a","name":"Alice"}, {"id":"b","name":"Ben"}]);
        assert_eq!(json!(saved.authors), expected);
        assert_eq!(json!(scan_trajectory_metrics(&messages).authors), expected);
        let entry =
            trajectory_index::entry_from_trajectory_value(dir.path(), &path, &data, None, None)
                .unwrap();
        let meta = trajectory_index::meta_from_entry(&entry);
        assert_eq!(json!(meta)["authors"], expected);
        let event = updated_trajectory_event_from_meta(meta, None, "idle".into(), None);
        assert_eq!(json!(event)["authors"], expected);
        data["messages"] = json!([]);
        let empty = trajectory_data_to_meta(&serde_json::from_value(data).unwrap());
        assert!(json!(empty).get("authors").is_none());
        let clear = updated_trajectory_event_from_meta(empty, None, "idle".into(), None);
        assert_eq!(json!(clear)["authors"], json!([]));
        assert!(json!(deleted_trajectory_event("shared".into()))
            .get("authors")
            .is_none());
    }

    fn reference_metrics_from_values(messages: &[serde_json::Value]) -> TrajectoryMetrics {
        TrajectoryMetrics {
            line_changes: calculate_line_changes_from_messages(messages),
            authors: crate::chat::author::saved_authors(messages),
            task_progress: calculate_task_progress_from_messages(messages),
            token_totals: calculate_token_totals_from_messages(messages),
            measured_tokens: messages
                .iter()
                .filter_map(|message| message.get("usage"))
                .filter_map(|usage| usage.get("total_tokens").and_then(|value| value.as_u64()))
                .reduce(u64::saturating_add),
        }
    }

    fn assert_metrics_eq(actual: &TrajectoryMetrics, expected: &TrajectoryMetrics, label: &str) {
        assert_eq!(actual.line_changes, expected.line_changes, "{label}");
        assert_eq!(actual.task_progress, expected.task_progress, "{label}");
        assert_eq!(actual.measured_tokens, expected.measured_tokens, "{label}");
        assert_eq!(actual.authors, expected.authors, "{label}");
        let (a, e) = (&actual.token_totals, &expected.token_totals);
        assert_eq!(a.prompt_tokens, e.prompt_tokens, "{label}");
        assert_eq!(a.completion_tokens, e.completion_tokens, "{label}");
        assert_eq!(a.total_tokens, e.total_tokens, "{label}");
        assert_eq!(a.cache_read_tokens, e.cache_read_tokens, "{label}");
        assert_eq!(a.cache_creation_tokens, e.cache_creation_tokens, "{label}");
        assert_eq!(a.cost_usd, e.cost_usd, "{label}");
    }

    fn projection_rich_messages() -> Vec<ChatMessage> {
        let mut rich = metric_scan_fixture_messages();
        rich.push(ChatMessage {
            role: "context_file".to_string(),
            content: ChatContent::ContextFiles(vec![crate::call_validation::ContextFile {
                file_name: "src/lib.rs".to_string(),
                file_content: "fn main() {\n    println!(\"hi\");\n}\n".to_string(),
                line1: 1,
                line2: 3,
                file_rev: Some("rev-1".to_string()),
                symbols: vec![],
                gradient_type: 0,
                usefulness: 50.0,
                skip_pp: false,
            }]),
            ..Default::default()
        });
        rich
    }

    fn projection_recovery_record() -> refact_core::recovery::RecoveryRecord {
        serde_json::from_value(json!({
            "operation_id": "op", "run_id": "run", "revision": 1,
            "state": "waiting", "policy": refact_core::recovery::RecoveryPolicy::default(),
            "policy_source": "global", "manual": false, "retries_used": 0,
            "latest_error": {"category": "Network", "title": "Unavailable",
                "explanation": "Unavailable", "suggested_action": "Retry",
                "is_retryable": true, "raw_error": "diagnostic"},
            "next_retry_at_ms": 5, "attempts": []
        }))
        .unwrap()
    }

    fn find_saved_trajectory_file(root: &Path, id: &str) -> PathBuf {
        let name = format!("{id}.json");
        let found: Vec<PathBuf> = walkdir::WalkDir::new(root)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_file() && entry.file_name() == name.as_str())
            .map(|entry| entry.into_path())
            .collect();
        assert_eq!(
            found.len(),
            1,
            "expected exactly one file for {id}: {found:?}"
        );
        found.into_iter().next().unwrap()
    }

    #[test]
    fn live_snapshot_stream_matches_pretty_bytes_and_metrics() {
        let mut messages = projection_rich_messages();
        messages.push(ChatMessage::new("assistant".into(), String::new()));
        let snapshot = test_snapshot("live-stream-parity", "Parity", Vec::new());
        let history = super::super::persistence::history::History::from_slice(&messages);
        let projection = std::cell::RefCell::new((0, SnapshotMetrics::default()));
        let mut metadata = trajectory_value_from_snapshot(&snapshot, Vec::new()).unwrap();
        metadata["updated_at"] = json!("2024-01-02T00:00:00Z");
        metadata["custom_future_field"] = json!({"nested": ["quoted \"", "line\nbreak", "Ω"]});
        let encoded = serde_json::to_vec_pretty(&LiveSnapshotDocument {
            metadata: metadata.as_object().unwrap(),
            messages: LiveSnapshotMessages {
                history: &history,
                projection: &projection,
            },
        })
        .unwrap();
        let values: Vec<Value> = messages
            .iter()
            .filter(|message| retain_in_snapshot(message))
            .map(|message| serde_json::to_value(message).unwrap())
            .collect();
        assert!(
            values.len() < messages.len(),
            "fixture must cover filtered messages"
        );
        let (count, metrics) = projection.into_inner();
        assert_eq!(count, values.len());
        let metrics = metrics.finish();
        assert_eq!(
            metrics.line_changes,
            calculate_line_changes_from_messages(&values)
        );
        assert_eq!(
            metrics.task_progress,
            calculate_task_progress_from_messages(&values)
        );
        assert_eq!(
            metrics.token_totals.total_tokens,
            calculate_token_totals_from_messages(&values).total_tokens
        );
        metadata["messages"] = Value::Array(values);
        assert_eq!(encoded, serde_json::to_vec_pretty(&metadata).unwrap());
    }

    #[serial(trajectory_perf)]
    #[tokio::test]
    async fn saved_index_projection_matches_committed_value() {
        let _lock = serial_test_guard();
        let (_guard, sink, _recorder) = install_perf_recorder();
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let task_id = "projection-parity-task";
        tokio::fs::create_dir_all(dir.path().join(".refact").join("tasks").join(task_id))
            .await
            .unwrap();
        let mut rich = projection_rich_messages();
        let mut goal_session = ChatSession::new("projection-goal".into());
        goal_session.install_goal(
            "agent",
            "Finish implementation",
            true,
            GoalBudget::default(),
        );
        goal_session.goal.as_mut().unwrap().progress.turns_used = 2;
        rich.extend(goal_session.messages.clone());
        let resaved_id = "projection-parity-2";
        let cases: Vec<(String, Vec<ChatMessage>)> = vec![
            ("projection-parity-0".into(), Vec::new()),
            (
                "projection-parity-1".into(),
                vec![
                    ChatMessage::new("user".into(), "hello".into()),
                    ChatMessage::new("assistant".into(), "world".into()),
                ],
            ),
            (resaved_id.into(), rich.clone()),
            ("projection-parity-3".into(), rich.clone()),
            ("projection-parity-4".into(), rich.clone()),
            (resaved_id.into(), rich[..5].to_vec()),
        ];
        let mut saves = 0usize;
        for (i, (id, messages)) in cases.into_iter().enumerate() {
            let mut snapshot = test_snapshot(&id, "Parity", messages);
            if i >= 2 {
                snapshot.goal = goal_session.goal.clone();
                snapshot.goal_ledger = goal_session.goal_ledger.clone();
                snapshot.parent_id = Some("parent-chat".into());
                snapshot.root_chat_id = Some("root-chat".into());
                snapshot.link_type = Some("subchat".into());
                snapshot.waiting_for_card_ids = vec!["card-1".into()];
                snapshot.worktree = Some(trajectory_worktree_sample_with_id("parity-worktree"));
                snapshot.recovery = Some(projection_recovery_record());
            }
            if i == 3 {
                snapshot.buddy_meta = Some(buddy_thread_meta());
            }
            if i == 4 {
                snapshot.parent_id = None;
                snapshot.link_type = None;
                snapshot.task_meta = Some(task_meta(
                    task_id,
                    "agents",
                    Some("parity-agent"),
                    Some("T-1"),
                    None,
                ));
            }
            if i == 5 {
                let path = find_saved_trajectory_file(dir.path(), &id);
                let mut existing: serde_json::Value =
                    serde_json::from_slice(&tokio::fs::read(&path).await.unwrap()).unwrap();
                existing["created_at"] = json!("2023-05-06T07:08:09+00:00");
                existing["custom_future_field"] = json!({"nested": [1, 2, 3]});
                tokio::fs::write(&path, serde_json::to_string_pretty(&existing).unwrap())
                    .await
                    .unwrap();
                snapshot.created_at = "2024-09-09T00:00:00Z".to_string();
            }
            save_trajectory_snapshot(gcx.clone(), snapshot)
                .await
                .unwrap();
            saves += 1;
            let path = find_saved_trajectory_file(dir.path(), &id);
            let index_dir = index_dir_for_trajectory_file(gcx.clone(), &path)
                .await
                .unwrap();
            if i != 3 && i != 4 {
                assert_eq!(
                    normalized_test_path(&index_dir),
                    normalized_test_path(&dir.path().join(".refact/trajectories")),
                    "normal nested saves must use the root index, case {i}"
                );
            }
            let bytes = tokio::fs::read(&path).await.unwrap();
            let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            let hash: [u8; 32] = trajectory_index::source_sha256(&bytes);
            let expected = trajectory_index::entry_from_owned_trajectory_value(
                &index_dir,
                &path,
                value.clone(),
                Some(TrajectorySourceIdentity::Normal),
                Some(hash),
            )
            .unwrap();
            let saved_messages = value["messages"].as_array().unwrap().clone();
            let saved_metrics = scan_saved_trajectory_metrics(&saved_messages);
            let direct = trajectory_index::entry_from_saved_trajectory(
                &index_dir,
                &path,
                value.clone(),
                Some(TrajectorySourceIdentity::Normal),
                hash,
                saved_messages.len(),
                &saved_metrics,
            )
            .unwrap();
            assert_eq!(
                serde_json::to_value(&direct).unwrap(),
                serde_json::to_value(&expected).unwrap(),
                "direct projection, case {i}"
            );
            let entries = if trajectory_index::trajectory_index_coordinator_rollout_enabled() {
                app.chat
                    .trajectory_index_coordinator
                    .snapshot(&index_dir, None)
                    .await
                    .unwrap()
            } else {
                trajectory_index::read_trajectory_index(&index_dir)
                    .await
                    .unwrap()
                    .expect("saved legacy index")
            };
            let actual = entries
                .entries
                .iter()
                .find(|entry| entry.id == id)
                .expect("saved index entry");
            assert_eq!(
                serde_json::to_value(actual).unwrap(),
                serde_json::to_value(&expected).unwrap(),
                "saved index entry, case {i}"
            );
            if i >= 2 {
                assert_eq!(
                    actual.recovery_state,
                    Some(refact_core::recovery::RecoveryState::NeedsAction)
                );
            }
            if (2..=4).contains(&i) {
                assert_eq!(actual.total_lines_added, 4);
                assert_eq!(actual.tasks_done, 1);
                assert!(value["messages"].to_string().contains("plan it"));
                assert!(value["messages"].to_string().contains("println!"));
            }
            if i == 4 {
                assert!(matches!(
                    actual.source,
                    trajectory_index::TrajectoryIndexSource::Task { .. }
                ));
            }
            if i == 5 {
                assert_eq!(actual.created_at, "2023-05-06T07:08:09+00:00");
                assert_eq!(value["custom_future_field"], json!({"nested": [1, 2, 3]}));
                assert_eq!(actual.message_count, 5);
                assert_eq!(actual.total_lines_added, 4);
            }
        }
        let projections = sink
            .events()
            .into_iter()
            .filter(|event| event.component == "trajectory.index_projection")
            .collect::<Vec<_>>();
        assert_eq!(projections.len(), saves);
        assert!(projections.iter().all(|event| event.outcome == "success"));
    }

    #[tokio::test]
    async fn internal_trace_normal_chat_event_carries_real_metrics() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let mut rx = app.chat.trajectory_events_tx.subscribe();
        let chat_id = "internal-trace-event-metrics";
        let mut snapshot = test_snapshot(chat_id, "Trace", metric_scan_fixture_messages());
        snapshot.link_type = Some(internal_trace_link_type("metrics-probe"));
        assert!(is_internal_trace_link_type(snapshot.link_type.as_deref()));
        assert!(snapshot.task_meta.is_none() && snapshot.buddy_meta.is_none());
        save_trajectory_snapshot(gcx, snapshot).await.unwrap();

        let event = wait_for_trajectory_event(&mut rx, chat_id).await;
        assert_eq!(event.event_type, "updated");
        assert_eq!(event.total_lines_added, Some(4));
        assert_eq!(event.total_lines_removed, Some(2));
        assert_eq!(event.tasks_total, Some(3));
        assert_eq!(event.tasks_done, Some(1));
        assert_eq!(event.tasks_failed, Some(1));
        assert_eq!(event.total_prompt_tokens, Some(301));
        assert_eq!(event.total_tokens, Some(453));
        assert_eq!(event.total_cost_usd, Some(0.03));
    }

    #[test]
    fn saved_trajectory_metric_scan_matches_value_reference() {
        let fixture = metric_scan_fixture_messages();
        let rich = projection_rich_messages();
        let mut cases: Vec<(String, Vec<ChatMessage>)> = vec![
            ("empty".into(), Vec::new()),
            ("fixture".into(), fixture.clone()),
            ("rich".into(), rich),
        ];
        for tail in [2usize, 4, 5, 8] {
            cases.push((format!("truncated-{tail}"), fixture[..tail].to_vec()));
        }
        cases.push(("rewritten".into(), fixture[5..].to_vec()));
        for (label, messages) in cases {
            let values: Vec<serde_json::Value> = messages
                .iter()
                .map(|message| serde_json::to_value(message).unwrap())
                .collect();
            let saved = scan_saved_trajectory_metrics(&values);
            assert_metrics_eq(&saved, &reference_metrics_from_values(&values), &label);
            assert_metrics_eq(&saved, &scan_trajectory_metrics(&messages), &label);
        }
        let values: Vec<serde_json::Value> = fixture
            .iter()
            .map(|message| serde_json::to_value(message).unwrap())
            .collect();
        let saved = scan_saved_trajectory_metrics(&values);
        assert_eq!(saved.line_changes, (4, 2));
        assert_eq!(saved.task_progress, (3, 1, 1));
        assert_eq!(saved.measured_tokens, Some(453));
    }

    #[test]
    fn metric_scan_results_identical_to_previous_implementation() {
        let messages = metric_scan_fixture_messages();
        let metrics = scan_trajectory_metrics(&messages);
        assert_eq!(metrics.line_changes, (4, 2));
        assert_eq!(metrics.task_progress, (3, 1, 1));
        assert_eq!(metrics.token_totals.prompt_tokens, 301);
        assert_eq!(metrics.token_totals.completion_tokens, 152);
        assert_eq!(metrics.token_totals.total_tokens, 453);
        assert_eq!(metrics.token_totals.cache_read_tokens, 10);
        assert_eq!(metrics.token_totals.cache_creation_tokens, 5);
        assert_eq!(metrics.token_totals.cost_usd, Some(0.03));
    }

    #[test]
    fn metric_scan_correct_after_history_truncation() {
        let messages = metric_scan_fixture_messages();
        for (tail, expected_lines, expected_progress) in [
            (2usize, (0i64, 0i64), (0i32, 0i32, 0i32)),
            (4, (0, 0), (3, 1, 1)),
            (5, (4, 2), (3, 1, 1)),
            (8, (4, 2), (3, 1, 1)),
        ] {
            let truncated = messages[..tail].to_vec();
            let metrics = scan_trajectory_metrics(&truncated);
            assert_eq!(metrics.line_changes, expected_lines, "truncated to {tail}");
            assert_eq!(
                metrics.task_progress, expected_progress,
                "truncated to {tail}"
            );
        }

        let rewritten = messages[5..].to_vec();
        let metrics = scan_trajectory_metrics(&rewritten);
        assert_eq!(metrics.line_changes, (0, 0));
        assert_eq!(metrics.task_progress, (0, 0, 0));
        assert_eq!(metrics.token_totals.prompt_tokens, 200);
        assert_eq!(metrics.token_totals.completion_tokens, 100);
        assert_eq!(metrics.token_totals.total_tokens, 300);
        assert_eq!(metrics.token_totals.cache_read_tokens, 0);
        assert_eq!(metrics.token_totals.cache_creation_tokens, 0);
        assert_eq!(metrics.token_totals.cost_usd, None);
    }

    fn mark_active_compression(session: &mut ChatSession, phase: CompressionPhase) {
        session.is_compressing = true;
        session.runtime.is_compressing = true;
        session.compression_phase = Some(phase);
        session.runtime.compression_phase = Some(phase);
        session.compression_reason = Some(CompressionReason::PressureLow);
        session.runtime.compression_reason = Some(CompressionReason::PressureLow);
        session.compression_attempt_generation = 9;
        session.active_compression_attempt = Some(9);
    }

    async fn assert_external_remove_clears_active_compression(phase: CompressionPhase) {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = format!("external-remove-{:?}", phase).to_lowercase();
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.clone())));
        let mut chat_rx = {
            let mut session = session_arc.lock().await;
            session.messages.push(ChatMessage::new(
                "user".to_string(),
                "before delete".to_string(),
            ));
            mark_active_compression(&mut session, phase);
            session.trajectory_dirty = false;
            session.subscribe()
        };
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.clone(), session_arc.clone());

        process_trajectory_change(gcx, &chat_id, true).await;

        let session = session_arc.lock().await;
        assert!(session.messages.is_empty());
        assert!(!session.is_compressing);
        assert!(!session.runtime.is_compressing);
        assert_eq!(session.compression_phase, None);
        assert_eq!(session.runtime.compression_phase, None);
        assert_eq!(session.compression_reason, None);
        assert_eq!(session.runtime.compression_reason, None);
        assert_eq!(session.active_compression_attempt, None);
        drop(session);

        let json = chat_rx.recv().await.unwrap();
        let envelope: EventEnvelope = serde_json::from_str(&json).unwrap();
        match envelope.event {
            ChatEvent::Snapshot {
                runtime,
                messages,
                ..
            } => {
                assert!(messages.is_empty());
                assert!(!runtime.is_compressing);
                assert_eq!(runtime.compression_phase, None);
                assert_eq!(runtime.compression_reason, None);
            }
            other => panic!("expected Snapshot, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn external_remove_clears_checking_compression_state_and_snapshot() {
        assert_external_remove_clears_active_compression(CompressionPhase::Checking).await;
    }

    #[tokio::test]
    async fn immediate_external_delete_with_loadable_trajectory_reloads_instead_of_clearing() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let mut rx = app.chat.trajectory_events_tx.subscribe();
        let chat_id = "immediate-delete-loadable-reloads";
        let path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        write_trajectory_file_with_user_message(
            &path,
            chat_id,
            "Reloaded After Stale Delete",
            "recreated message",
        )
        .await;
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        let mut chat_rx = {
            let mut session = session_arc.lock().await;
            session.messages.push(ChatMessage::new(
                "user".to_string(),
                "old in-memory message".to_string(),
            ));
            session.thread.title = "Old In Memory".to_string();
            session.external_reload_pending = Some(ExternalReloadPending::delete(
                TrajectorySourceIdentity::Normal,
            ));
            session.runtime.state = SessionState::Idle;
            session.trajectory_dirty = false;
            session.subscribe()
        };
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc.clone());

        let before = serde_json::to_value(&session_arc.lock().await.thread).unwrap();
        assert_eq!(before["id"], chat_id);
        let bytes = std::fs::read(&path).unwrap();
        let transition =
            super::super::worktree_lifecycle::try_transition_lock(&session_arc).unwrap();
        process_trajectory_change(gcx.clone(), chat_id, true).await;
        assert_eq!(
            serde_json::to_value(&session_arc.lock().await.thread).unwrap(),
            before
        );
        assert_eq!(
            session_arc.lock().await.messages[0]
                .content
                .content_text_only(),
            "old in-memory message"
        );
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(
            session_arc.lock().await.external_reload_pending,
            Some(ExternalReloadPending::delete(
                TrajectorySourceIdentity::Normal
            ))
        );
        assert!(chat_rx.try_recv().is_err());
        drop(transition);
        process_trajectory_change(gcx.clone(), chat_id, true).await;

        let event = wait_for_trajectory_event(&mut rx, chat_id).await;
        assert_eq!(event.event_type, "updated");
        assert_eq!(event.title.as_deref(), Some("Reloaded After Stale Delete"));

        let session = session_arc.lock().await;
        assert_eq!(session.external_reload_pending, None);
        assert_eq!(session.thread.title, "Reloaded After Stale Delete");
        assert_eq!(session.messages.len(), 1);
        assert_eq!(
            session.messages[0].content.content_text_only(),
            "recreated message"
        );
        drop(session);

        let json = chat_rx.recv().await.unwrap();
        let envelope: EventEnvelope = serde_json::from_str(&json).unwrap();
        match envelope.event {
            ChatEvent::Snapshot {
                thread,
                messages,
                ..
            } => {
                assert_eq!(thread.title, "Reloaded After Stale Delete");
                assert_eq!(messages.len(), 1);
            }
            other => panic!("expected Snapshot, got {other:?}"),
        }

        let mut foreign = load_trajectory_for_chat(gcx.clone(), chat_id)
            .await
            .unwrap();
        foreign.thread.worktree = Some(trajectory_worktree_sample_with_id("foreign-checkout"));
        let before = serde_json::to_value(&session_arc.lock().await.thread).unwrap();
        assert!(!foreign.thread.worktree.as_ref().unwrap().id.is_empty());
        assert!(
            !apply_loaded_external_update_with_repair(
                gcx.clone(),
                session_arc.clone(),
                chat_id,
                foreign,
                None,
                Some(ExternalReloadPending::update(
                    TrajectorySourceIdentity::Normal
                )),
                "foreign reload",
            )
            .await
        );
        assert_eq!(
            serde_json::to_value(&session_arc.lock().await.thread).unwrap(),
            before
        );
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        let mut current = load_trajectory_for_chat(gcx.clone(), chat_id)
            .await
            .unwrap();
        current.thread.title = "Current attachment reload".into();
        let transition =
            super::super::worktree_lifecycle::try_transition_lock(&session_arc).unwrap();
        assert!(
            !apply_loaded_external_update_with_repair(
                gcx.clone(),
                session_arc.clone(),
                chat_id,
                current,
                None,
                Some(ExternalReloadPending::update(
                    TrajectorySourceIdentity::Normal
                )),
                "current blocked reload",
            )
            .await
        );
        assert_eq!(
            serde_json::to_value(&session_arc.lock().await.thread).unwrap(),
            before
        );
        drop(transition);
        check_external_reload_pending(gcx, session_arc.clone()).await;
        assert_eq!(session_arc.lock().await.external_reload_pending, None);
    }

    #[tokio::test]
    async fn stale_pending_delete_helper_does_not_overwrite_newer_update_pending() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let chat_id = "stale-delete-keeps-update-pending";
        let path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        write_trajectory_file_with_user_message(
            &path,
            chat_id,
            "Newer Update",
            "newer update message",
        )
        .await;
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        {
            let mut session = session_arc.lock().await;
            session.external_reload_pending = Some(ExternalReloadPending::update(
                TrajectorySourceIdentity::Normal,
            ));
            session.runtime.state = SessionState::Generating;
            session.trajectory_dirty = false;
        }

        let outcome = apply_external_delete_with_revalidation(
            gcx,
            session_arc.clone(),
            chat_id,
            Some(ExternalReloadPending::delete(
                TrajectorySourceIdentity::Normal,
            )),
            None,
        )
        .await;

        let session = session_arc.lock().await;
        assert!(matches!(
            outcome,
            ExternalDeleteRevalidationOutcome::NoopStalePending
        ));
        assert_eq!(
            session.external_reload_pending,
            Some(ExternalReloadPending::update(
                TrajectorySourceIdentity::Normal
            ))
        );
    }

    #[tokio::test]
    async fn pending_external_delete_applies_when_session_becomes_reloadable() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let mut rx = app.chat.trajectory_events_tx.subscribe();
        let chat_id = "pending-external-delete";
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        let mut chat_rx = {
            let mut session = session_arc.lock().await;
            session.messages.push(ChatMessage::new(
                "user".to_string(),
                "before deferred delete".to_string(),
            ));
            session.thread.title = "Delete Pending".to_string();
            session.thread.reactive_compact_attempts = Some(2);
            session.created_at = "2024-01-01T00:00:00Z".to_string();
            session.wake_up_at = Some(chrono::Utc::now() + chrono::Duration::minutes(10));
            session.waiting_for_card_ids = vec!["card-stale".to_string()];
            session.runtime.state = SessionState::Generating;
            session.trajectory_dirty = true;
            mark_active_compression(&mut session, CompressionPhase::Running);
            session.subscribe()
        };
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc.clone());

        process_trajectory_change(gcx.clone(), chat_id, true).await;
        {
            let session = session_arc.lock().await;
            assert_eq!(
                session.external_reload_pending,
                Some(ExternalReloadPending::delete(
                    TrajectorySourceIdentity::Normal
                ))
            );
            assert_eq!(session.messages.len(), 1);
            assert!(session.active_compression_attempt.is_some());
        }

        let event = wait_for_trajectory_event(&mut rx, chat_id).await;
        assert_eq!(event.event_type, "deleted");

        {
            let mut session = session_arc.lock().await;
            session.runtime.state = SessionState::Idle;
            session.trajectory_dirty = false;
        }
        check_external_reload_pending(gcx, session_arc.clone()).await;

        let session = session_arc.lock().await;
        assert_eq!(session.external_reload_pending, None);
        assert!(session.messages.is_empty());
        assert_eq!(session.thread.id, chat_id);
        assert_eq!(session.thread.title, ThreadParams::default().title);
        assert_eq!(session.thread.reactive_compact_attempts, None);
        assert_ne!(session.created_at, "2024-01-01T00:00:00Z");
        assert!(session.wake_up_at.is_none());
        assert!(session.waiting_for_card_ids.is_empty());
        assert!(!session.is_compressing);
        assert!(!session.runtime.is_compressing);
        assert_eq!(session.compression_phase, None);
        assert_eq!(session.runtime.compression_phase, None);
        assert_eq!(session.compression_reason, None);
        assert_eq!(session.runtime.compression_reason, None);
        assert_eq!(session.active_compression_attempt, None);
        drop(session);

        let json = chat_rx.recv().await.unwrap();
        let envelope: EventEnvelope = serde_json::from_str(&json).unwrap();
        match envelope.event {
            ChatEvent::Snapshot {
                thread,
                runtime,
                messages,
                ..
            } => {
                assert_eq!(thread.id, chat_id);
                assert_eq!(thread.reactive_compact_attempts, None);
                assert!(messages.is_empty());
                assert!(!runtime.is_compressing);
                assert_eq!(runtime.compression_phase, None);
            }
            other => panic!("expected Snapshot, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn pending_external_delete_revalidates_recreated_trajectory_before_clearing() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let mut rx = app.chat.trajectory_events_tx.subscribe();
        let chat_id = "pending-delete-recreated-reloads";
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        let mut chat_rx = {
            let mut session = session_arc.lock().await;
            session.messages.push(ChatMessage::new(
                "user".to_string(),
                "before stale delete".to_string(),
            ));
            session.thread.title = "Busy Before Delete".to_string();
            session.runtime.state = SessionState::Generating;
            session.trajectory_dirty = true;
            session.subscribe()
        };
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc.clone());

        process_trajectory_change(gcx.clone(), chat_id, true).await;
        {
            let session = session_arc.lock().await;
            assert_eq!(
                session.external_reload_pending,
                Some(ExternalReloadPending::delete(
                    TrajectorySourceIdentity::Normal
                ))
            );
            assert_eq!(session.thread.title, "Busy Before Delete");
        }

        let event = wait_for_trajectory_event(&mut rx, chat_id).await;
        assert_eq!(event.event_type, "deleted");

        let path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        write_trajectory_file_with_user_message(
            &path,
            chat_id,
            "Recreated Before Apply",
            "recreated before pending delete",
        )
        .await;
        {
            let mut session = session_arc.lock().await;
            session.runtime.state = SessionState::Idle;
            session.trajectory_dirty = false;
        }
        check_external_reload_pending(gcx, session_arc.clone()).await;

        let session = session_arc.lock().await;
        assert_eq!(session.external_reload_pending, None);
        assert_eq!(session.thread.title, "Recreated Before Apply");
        assert_eq!(session.messages.len(), 1);
        assert_eq!(
            session.messages[0].content.content_text_only(),
            "recreated before pending delete"
        );
        drop(session);

        let json = chat_rx.recv().await.unwrap();
        let envelope: EventEnvelope = serde_json::from_str(&json).unwrap();
        match envelope.event {
            ChatEvent::Snapshot {
                thread,
                messages,
                ..
            } => {
                assert_eq!(thread.title, "Recreated Before Apply");
                assert_eq!(messages.len(), 1);
            }
            other => panic!("expected Snapshot, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn generic_watcher_remove_does_not_clear_active_buddy_session() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "active-buddy-remove-guard";
        let buddy_path = dir
            .path()
            .join(".refact")
            .join("buddy")
            .join("chats")
            .join("conversations")
            .join(format!("{chat_id}.json"));
        let normal_path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        write_trajectory_file(
            &normal_path,
            chat_id,
            "Removed Normal",
            "2024-01-01T00:00:01Z",
        )
        .await;
        write_buddy_conversation_file(&buddy_path, chat_id, "Active Buddy File").await;
        tokio::fs::remove_file(&normal_path).await.unwrap();
        let mut rx = app.chat.trajectory_events_tx.subscribe();
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        let mut chat_rx = {
            let mut session = session_arc.lock().await;
            session.thread.title = "Active Buddy Session".to_string();
            session.thread.mode = "buddy".to_string();
            session.thread.buddy_meta = Some(buddy_thread_meta());
            session.external_reload_pending = Some(ExternalReloadPending::update(
                TrajectorySourceIdentity::Buddy,
            ));
            session.messages.push(ChatMessage::new(
                "user".to_string(),
                "keep buddy message".to_string(),
            ));
            session.runtime.state = SessionState::Idle;
            session.trajectory_dirty = false;
            session.subscribe()
        };
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc.clone());

        process_trajectory_change(gcx.clone(), chat_id, true).await;
        let event = wait_for_trajectory_event(&mut rx, chat_id).await;
        assert_eq!(event.event_type, "deleted");
        assert_eq!(event.title, None);
        assert!(tokio::fs::try_exists(&buddy_path).await.unwrap());
        assert!(!tokio::fs::try_exists(&normal_path).await.unwrap());

        let session = session_arc.lock().await;
        assert_eq!(
            session.external_reload_pending,
            Some(ExternalReloadPending::update(
                TrajectorySourceIdentity::Buddy
            ))
        );
        assert_eq!(session.thread.title, "Active Buddy Session");
        assert!(session.thread.buddy_meta.is_some());
        assert_eq!(session.messages.len(), 1);
        assert_eq!(
            session.messages[0].content.content_text_only(),
            "keep buddy message"
        );
        drop(session);

        assert_no_chat_event_for(&mut chat_rx, std::time::Duration::from_millis(100)).await;
    }

    #[tokio::test]
    async fn generic_watcher_remove_with_active_buddy_persists_repaired_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let mut rx = app.chat.trajectory_events_tx.subscribe();
        let chat_id = "active-buddy-remove-repaired-fallback";
        let fallback_path = dir
            .path()
            .join(".refact")
            .join("tasks")
            .join("task-active-buddy-repair-fallback")
            .join("trajectories")
            .join("planner")
            .join(format!("{chat_id}.json"));
        tokio::fs::create_dir_all(fallback_path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(
            &fallback_path,
            serde_json::to_string(&json!({
                "id": chat_id,
                "title": "Active Buddy Repaired Fallback",
                "model": "model",
                "mode": "task_planner",
                "tool_use": "agent",
                "parent_id": "source-chat",
                "link_type": "mode_transition",
                "previous_response_id": "resp_source",
                "messages": [
                    {"role":"system","content":"target task planner system"},
                    {"role":"user","content":"fallback survives active buddy repair"}
                ],
                "frozen_request_prefix": {
                    "schema_version": 1,
                    "created_at": "2026-05-29T00:00:00Z",
                    "system_prompt": "source system",
                    "tools_canonical": [{"type":"function","function":{"name":"source_tool"}}]
                },
                "claude_code_identity": {
                    "device_id":"source-device",
                    "session_id":"source-session"
                },
                "created_at": "2024-01-01T00:00:00Z",
                "updated_at": "2024-01-01T00:00:01Z",
                "include_project_info": true,
                "checkpoints_enabled": true,
                "custom_future_field": {"keep": true}
            }))
            .unwrap(),
        )
        .await
        .unwrap();
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        let mut chat_rx = {
            let mut session = session_arc.lock().await;
            session.thread.title = "Active Buddy Session".to_string();
            session.thread.mode = "buddy".to_string();
            session.thread.buddy_meta = Some(buddy_thread_meta());
            session.external_reload_pending = Some(ExternalReloadPending::delete(
                TrajectorySourceIdentity::Buddy,
            ));
            session.messages.push(ChatMessage::new(
                "user".to_string(),
                "keep active buddy during repaired fallback".to_string(),
            ));
            session.runtime.state = SessionState::Generating;
            session.trajectory_dirty = false;
            session.subscribe()
        };
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc.clone());

        process_trajectory_change(gcx.clone(), chat_id, true).await;

        let event = wait_for_trajectory_event(&mut rx, chat_id).await;
        assert_eq!(event.event_type, "updated");
        assert_eq!(
            event.title.as_deref(),
            Some("Active Buddy Repaired Fallback")
        );
        assert_eq!(
            event.task_id.as_deref(),
            Some("task-active-buddy-repair-fallback")
        );
        assert_eq!(event.session_state.as_deref(), Some("idle"));

        let session = session_arc.lock().await;
        assert_eq!(
            session.external_reload_pending,
            Some(ExternalReloadPending::delete(
                TrajectorySourceIdentity::Buddy
            ))
        );
        assert_eq!(session.thread.title, "Active Buddy Session");
        assert_eq!(session.thread.mode, "buddy");
        assert!(session.thread.buddy_meta.is_some());
        assert_eq!(session.messages.len(), 1);
        assert_eq!(
            session.messages[0].content.content_text_only(),
            "keep active buddy during repaired fallback"
        );
        drop(session);

        let raw: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(&fallback_path).await.unwrap())
                .unwrap();
        assert_eq!(
            raw["frozen_request_prefix"]["system_prompt"],
            "target task planner system"
        );
        assert!(raw["frozen_request_prefix"]["tools_canonical"].is_null());
        assert!(raw.get("claude_code_identity").is_none());
        assert!(raw.get("previous_response_id").is_none());
        assert_eq!(raw["custom_future_field"]["keep"], true);
        assert_no_chat_event_for(&mut chat_rx, std::time::Duration::from_millis(100)).await;
    }

    #[tokio::test]
    async fn generic_watcher_update_with_active_buddy_persists_repaired_generic() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let mut rx = app.chat.trajectory_events_tx.subscribe();
        let chat_id = "active-buddy-update-repaired-generic";
        let path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(
            &path,
            serde_json::to_string(&json!({
                "id": chat_id,
                "title": "Repaired Generic Update",
                "model": "model",
                "mode": "task_planner",
                "tool_use": "agent",
                "parent_id": "source-chat",
                "link_type": "mode_transition",
                "previous_response_id": "resp_source",
                "messages": [
                    {"role":"system","content":"target task planner system"},
                    {"role":"user","content":"generic update active buddy repair"}
                ],
                "frozen_request_prefix": {
                    "schema_version": 1,
                    "created_at": "2026-05-29T00:00:00Z",
                    "system_prompt": "source system",
                    "tools_canonical": [{"type":"function","function":{"name":"source_tool"}}]
                },
                "claude_code_identity": {
                    "device_id":"source-device",
                    "session_id":"source-session"
                },
                "created_at": "2024-01-01T00:00:00Z",
                "updated_at": "2024-01-01T00:00:01Z",
                "include_project_info": true,
                "checkpoints_enabled": true,
                "custom_future_field": {"keep": true}
            }))
            .unwrap(),
        )
        .await
        .unwrap();
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        let mut chat_rx = {
            let mut session = session_arc.lock().await;
            session.thread.title = "Active Buddy Session".to_string();
            session.thread.mode = "buddy".to_string();
            session.thread.buddy_meta = Some(buddy_thread_meta());
            session.external_reload_pending = Some(ExternalReloadPending::update(
                TrajectorySourceIdentity::Buddy,
            ));
            session.messages.push(ChatMessage::new(
                "user".to_string(),
                "keep active buddy during repaired update".to_string(),
            ));
            session.runtime.state = SessionState::Generating;
            session.trajectory_dirty = true;
            session.subscribe()
        };
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc.clone());

        process_trajectory_change(gcx.clone(), chat_id, false).await;
        check_external_reload_pending(gcx.clone(), session_arc.clone()).await;

        let event = wait_for_trajectory_event(&mut rx, chat_id).await;
        assert_eq!(event.event_type, "updated");
        assert_eq!(event.title.as_deref(), Some("Repaired Generic Update"));
        assert_eq!(event.session_state.as_deref(), Some("idle"));

        let session = session_arc.lock().await;
        assert_eq!(
            session.external_reload_pending,
            Some(ExternalReloadPending::update(
                TrajectorySourceIdentity::Buddy
            ))
        );
        assert_eq!(session.thread.title, "Active Buddy Session");
        assert_eq!(session.thread.mode, "buddy");
        assert!(session.thread.buddy_meta.is_some());
        assert_eq!(session.messages.len(), 1);
        assert_eq!(
            session.messages[0].content.content_text_only(),
            "keep active buddy during repaired update"
        );
        drop(session);

        let raw: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(&path).await.unwrap()).unwrap();
        assert_eq!(
            raw["frozen_request_prefix"]["system_prompt"],
            "target task planner system"
        );
        assert!(raw["frozen_request_prefix"]["tools_canonical"].is_null());
        assert!(raw.get("claude_code_identity").is_none());
        assert!(raw.get("previous_response_id").is_none());
        assert_eq!(raw["custom_future_field"]["keep"], true);
        assert_no_chat_event_for(&mut chat_rx, std::time::Duration::from_millis(100)).await;
    }

    #[tokio::test]
    async fn normal_save_under_session_lock_does_not_reenter_or_leak_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let mut rx = app.chat.trajectory_events_tx.subscribe();
        let id = "locked-snapshot-publication";
        let session = Arc::new(AMutex::new(ChatSession::new(id.into())));
        app.chat
            .sessions
            .write()
            .await
            .insert(id.into(), session.clone());
        let mut locked = session.lock().await;
        locked.runtime.state = SessionState::Generating;
        locked.runtime.error = Some("not snapshot runtime".into());
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            save_trajectory_snapshot(
                gcx,
                test_snapshot(
                    id,
                    "Snapshot",
                    vec![ChatMessage::new("user".into(), "keep".into())],
                ),
            ),
        )
        .await
        .expect("saving must not reacquire the held session lock")
        .unwrap();
        let event = wait_for_trajectory_event(&mut rx, id).await;
        assert_eq!(event.session_state, None);
        assert_eq!(event.error, None);
        drop(locked);
    }

    #[tokio::test]
    async fn normal_save_sse_keeps_matching_active_normal_state_error_and_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let mut rx = app.chat.trajectory_events_tx.subscribe();
        let chat_id = "normal-save-active-normal-enriched";
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        {
            let mut session = session_arc.lock().await;
            session.thread.worktree = Some(trajectory_worktree_sample_with_id(
                "normal-save-enriched-wt",
            ));
            session.runtime.state = SessionState::Generating;
            session.runtime.error = Some("normal save enriched error".to_string());
        }
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc);

        save_trajectory_snapshot(
            gcx,
            test_snapshot(
                chat_id,
                "Normal Save Enriched",
                vec![ChatMessage::new(
                    "user".to_string(),
                    "normal save".to_string(),
                )],
            ),
        )
        .await
        .unwrap();

        let event = wait_for_trajectory_event(&mut rx, chat_id).await;
        assert_eq!(event.event_type, "updated");
        assert_eq!(event.session_state.as_deref(), Some("generating"));
        assert_eq!(event.error.as_deref(), Some("normal save enriched error"));
        assert_eq!(
            event.worktree.as_ref().map(|worktree| worktree.id.as_str()),
            Some("normal-save-enriched-wt")
        );
    }

    #[tokio::test]
    async fn task_http_save_sse_keeps_matching_active_task_state_error_and_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let mut rx = app.chat.trajectory_events_tx.subscribe();
        let chat_id = "task-http-save-active-task-enriched";
        let task_id = "task-http-save-active-task";
        tokio::fs::create_dir_all(dir.path().join(".refact").join("tasks").join(task_id))
            .await
            .unwrap();
        let task_meta = task_meta(
            task_id,
            "agents",
            Some("agent-http-save-enriched"),
            Some("card-http-save-enriched"),
            None,
        );
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        {
            let mut session = session_arc.lock().await;
            session.thread.task_meta = Some(task_meta);
            session.thread.worktree =
                Some(trajectory_worktree_sample_with_id("task-save-enriched-wt"));
            session.runtime.state = SessionState::Generating;
            session.runtime.error = Some("task save enriched error".to_string());
        }
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc);
        let mut payload =
            sample_trajectory(chat_id, "Task Http Save Enriched", "2024-01-01T00:00:01Z");
        payload["task_meta"] = json!({
            "task_id": task_id,
            "role": "agents",
            "agent_id": "agent-http-save-enriched",
            "card_id": "card-http-save-enriched"
        });

        handle_v1_trajectories_save(
            State(app),
            AxumPath(chat_id.to_string()),
            hyper::body::Bytes::from(serde_json::to_vec(&payload).unwrap()),
        )
        .await
        .unwrap();

        let event = wait_for_trajectory_event(&mut rx, chat_id).await;
        assert_eq!(event.event_type, "created");
        assert_eq!(event.task_id.as_deref(), Some(task_id));
        assert_eq!(event.session_state.as_deref(), Some("generating"));
        assert_eq!(event.error.as_deref(), Some("task save enriched error"));
        assert_eq!(
            event.worktree.as_ref().map(|worktree| worktree.id.as_str()),
            Some("task-save-enriched-wt")
        );
    }

    #[tokio::test]
    async fn task_path_hint_update_with_normal_same_id_loads_task_without_session_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let mut rx = app.chat.trajectory_events_tx.subscribe();
        let chat_id = "task-path-hint-update-normal-collision";
        let normal_path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        write_trajectory_file_with_user_message(
            &normal_path,
            chat_id,
            "Normal Same Id",
            "normal must not be loaded",
        )
        .await;
        let task_meta = task_meta(
            "task-path-hint-update",
            "agents",
            Some("agent-path-hint"),
            Some("card-path-hint"),
            None,
        );
        let task_path = dir
            .path()
            .join(".refact")
            .join("tasks")
            .join("task-path-hint-update")
            .join("trajectories")
            .join("agents")
            .join("agent-path-hint")
            .join(format!("{chat_id}.json"));
        write_task_trajectory_file_with_user_message(
            &task_path,
            chat_id,
            "Task Path Hint Updated",
            "task path hint replacement",
            &task_meta,
        )
        .await;
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        let mut chat_rx = {
            let mut session = session_arc.lock().await;
            session.thread.title = "Active Normal Path Hint".to_string();
            session.messages.push(ChatMessage::new(
                "user".to_string(),
                "keep active normal path hint".to_string(),
            ));
            session.runtime.state = SessionState::Generating;
            session.trajectory_dirty = true;
            session.subscribe()
        };
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc.clone());

        process_trajectory_change_for_source(
            gcx.clone(),
            chat_id,
            false,
            Some(trajectory_source_identity_from_path(
                &task_path,
                &get_all_task_roots(gcx).await,
            )),
        )
        .await;

        let event = wait_for_trajectory_event(&mut rx, chat_id).await;
        assert_eq!(event.event_type, "updated");
        assert_eq!(event.title.as_deref(), Some("Task Path Hint Updated"));
        assert_eq!(event.task_id.as_deref(), Some("task-path-hint-update"));
        assert_eq!(event.task_role.as_deref(), Some("agents"));
        assert_eq!(event.agent_id.as_deref(), Some("agent-path-hint"));
        assert_eq!(event.card_id.as_deref(), Some("card-path-hint"));
        assert_eq!(event.session_state.as_deref(), Some("idle"));

        let session = session_arc.lock().await;
        assert_eq!(session.external_reload_pending, None);
        assert_eq!(session.thread.title, "Active Normal Path Hint");
        assert!(session.thread.task_meta.is_none());
        assert_eq!(session.messages.len(), 1);
        assert_eq!(
            session.messages[0].content.content_text_only(),
            "keep active normal path hint"
        );
        drop(session);
        assert_no_chat_event_for(&mut chat_rx, std::time::Duration::from_millis(100)).await;
    }

    #[tokio::test]
    async fn planner_chat_id_verified_root_requires_planner_for_same_task() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _app) = make_app_with_workspace(dir.path()).await;
        let child_meta = task_meta(
            "task-root-check",
            "subchats",
            None,
            None,
            Some("stale-planner"),
        );
        let planner_path = dir
            .path()
            .join(".refact")
            .join("tasks")
            .join("task-root-check")
            .join("trajectories")
            .join("planner")
            .join("planner-root-check.json");
        write_task_trajectory_file_with_user_message(
            &planner_path,
            "planner-root-check",
            "Planner Root Check",
            "planner root",
            &task_meta(
                "task-root-check",
                "planner",
                None,
                None,
                Some("planner-root-check"),
            ),
        )
        .await;

        assert_eq!(
            verified_planner_linked_root_chat_id(
                gcx.clone(),
                "child-root-check",
                Some("normal-root"),
                &child_meta,
            )
            .await,
            None
        );
        assert_eq!(
            verified_planner_linked_root_chat_id(
                gcx,
                "child-root-check",
                Some("planner-root-check"),
                &child_meta,
            )
            .await
            .as_deref(),
            Some("planner-root-check")
        );
    }

    #[test]
    fn watcher_overflow_schedules_recovery_scans_and_resets_drop_counter() {
        let normal_root = PathBuf::from("normal-trajectories");
        let task_root = PathBuf::from("task-trajectories");
        let dropped_events = AtomicUsize::new(3);
        let mut pending_scans = std::collections::HashMap::new();

        schedule_trajectory_watcher_overflow_recovery(
            &mut pending_scans,
            &dropped_events,
            &[normal_root.clone(), task_root.clone()],
        );

        assert_eq!(dropped_events.load(Ordering::Relaxed), 0);
        assert_eq!(pending_scans.len(), 2);
        assert!(pending_scans.contains_key(&normal_root));
        assert!(pending_scans.contains_key(&task_root));
    }

    #[tokio::test(start_paused = true)]
    async fn watcher_wait_has_no_idle_ticks_and_flushes_one_batch_after_the_last_notification() {
        struct Wakes(AtomicUsize);
        impl futures::task::ArcWake for Wakes {
            fn wake_by_ref(wakes: &Arc<Self>) {
                wakes.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let (tx, mut rx) = tokio::sync::mpsc::channel(2);
        let overflow = Notify::new();
        let shutdown = tokio_util::sync::CancellationToken::new();
        let wakes = Arc::new(Wakes(AtomicUsize::new(0)));
        let waker = futures::task::waker_ref(&wakes);
        let mut idle = Box::pin(wait_for_trajectory_watcher(
            &mut rx, &overflow, &shutdown, None,
        ));
        assert!(std::future::Future::poll(
            idle.as_mut(),
            &mut std::task::Context::from_waker(&waker)
        )
        .is_pending());
        tokio::time::advance(Duration::from_secs(120)).await;
        assert_eq!(wakes.0.load(Ordering::Relaxed), 0);
        drop(idle);

        let debounce = timeouts().watcher_debounce;
        let mut pending = TrajectoryPendingMap::new();
        let scans = std::collections::HashMap::new();
        let chat_id = "watch-burst";
        let event = |name: &str, is_remove| TrajectoryWatcherMessage::Trajectory {
            chat_id: chat_id.into(),
            is_remove,
            source: TrajectorySourceIdentity::Normal,
            path: PathBuf::from(name),
        };
        for (name, is_remove) in [("initial.json", true), ("replacement.json", false)] {
            tx.try_send(event(name, is_remove)).ok().unwrap();
            let deadline = trajectory_watcher_deadline(&pending, &scans, debounce);
            let TrajectoryWatcherWake::Notification(TrajectoryWatcherMessage::Trajectory {
                chat_id,
                is_remove,
                source,
                path,
            }) = wait_for_trajectory_watcher(&mut rx, &overflow, &shutdown, deadline).await
            else {
                panic!("watcher did not wake for a notification");
            };
            insert_pending_trajectory_change(
                &mut pending,
                chat_id,
                is_remove,
                source,
                path,
                tokio::time::Instant::now(),
            );
            tokio::time::advance(debounce / 2).await;
            assert!(take_ready_trajectory_watcher_changes(
                &mut pending,
                tokio::time::Instant::now(),
                debounce,
            )
            .is_empty());
        }

        let deadline = trajectory_watcher_deadline(&pending, &scans, debounce);
        assert_eq!(deadline, Some(tokio::time::Instant::now() + debounce / 2));
        let mut flush = Box::pin(wait_for_trajectory_watcher(
            &mut rx, &overflow, &shutdown, deadline,
        ));
        assert!(futures::poll!(flush.as_mut()).is_pending());
        tokio::time::advance(debounce / 2).await;
        assert!(matches!(flush.await, TrajectoryWatcherWake::Debounced));
        let ready = take_ready_trajectory_watcher_changes(
            &mut pending,
            tokio::time::Instant::now(),
            debounce,
        );
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].0 .0, chat_id);
        assert!(!ready[0].1.is_remove);
        assert_eq!(ready[0].1.path, PathBuf::from("replacement.json"));
        assert!(trajectory_watcher_deadline(&pending, &scans, debounce).is_none());

        let mut idle = Box::pin(wait_for_trajectory_watcher(
            &mut rx, &overflow, &shutdown, None,
        ));
        assert!(futures::poll!(idle.as_mut()).is_pending());
        let before_shutdown = tokio::time::Instant::now();
        shutdown.cancel();
        assert!(matches!(idle.await, TrajectoryWatcherWake::Closed));
        assert_eq!(tokio::time::Instant::now(), before_shutdown);
    }

    #[test]
    fn watcher_pending_debounce_keys_by_chat_and_source() {
        let chat_id = "debounce-source-collision".to_string();
        let task_source = TrajectorySourceIdentity::task(
            "task-debounce".to_string(),
            "agents".to_string(),
            Some("agent-debounce".to_string()),
            None,
            None,
        );
        let mut pending = TrajectoryPendingMap::new();
        let now = tokio::time::Instant::now();

        insert_pending_trajectory_change(
            &mut pending,
            chat_id.clone(),
            false,
            TrajectorySourceIdentity::Normal,
            PathBuf::from("normal.json"),
            now,
        );
        insert_pending_trajectory_change(
            &mut pending,
            chat_id.clone(),
            true,
            task_source.clone(),
            PathBuf::from("task.json"),
            now,
        );

        assert_eq!(pending.len(), 2);
        let normal = pending
            .get(&(chat_id.clone(), TrajectorySourceIdentity::Normal))
            .unwrap();
        assert_eq!(normal.last_event_at, now);
        assert!(!normal.is_remove);
        assert_eq!(normal.path, PathBuf::from("normal.json"));
        let task = pending.get(&(chat_id, task_source)).unwrap();
        assert_eq!(task.last_event_at, now);
        assert!(task.is_remove);
        assert_eq!(task.path, PathBuf::from("task.json"));
    }

    #[tokio::test]
    async fn pending_task_update_applies_task_despite_normal_priority() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let chat_id = "pending-task-update-normal-priority";
        let normal_path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        write_trajectory_file_with_user_message(
            &normal_path,
            chat_id,
            "Normal Higher Priority",
            "normal must not apply",
        )
        .await;
        let task_meta = task_meta(
            "task-pending-update-apply",
            "agents",
            Some("agent-pending-apply"),
            Some("card-pending-apply"),
            None,
        );
        let task_path = dir
            .path()
            .join(".refact")
            .join("tasks")
            .join("task-pending-update-apply")
            .join("trajectories")
            .join("agents")
            .join("agent-pending-apply")
            .join(format!("{chat_id}.json"));
        write_task_trajectory_file_with_user_message(
            &task_path,
            chat_id,
            "Task Pending Applied",
            "task pending applied",
            &task_meta,
        )
        .await;
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        {
            let mut session = session_arc.lock().await;
            session.thread.task_meta = Some(task_meta.clone());
            session.thread.title = "Busy Task Before Pending Apply".to_string();
            session.messages.push(ChatMessage::new(
                "user".to_string(),
                "old busy task".to_string(),
            ));
            session.external_reload_pending = Some(ExternalReloadPending::update(
                TrajectorySourceIdentity::from_task_meta(&task_meta),
            ));
            session.runtime.state = SessionState::Idle;
            session.trajectory_dirty = false;
        }

        AppState::from_gcx(gcx.clone())
            .await
            .chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc.clone());
        check_external_reload_pending(gcx, session_arc.clone()).await;

        let session = session_arc.lock().await;
        assert_eq!(session.external_reload_pending, None);
        assert_eq!(session.thread.title, "Task Pending Applied");
        assert_eq!(session.thread.task_meta, Some(task_meta));
        assert_eq!(session.messages.len(), 1);
        assert_eq!(
            session.messages[0].content.content_text_only(),
            "task pending applied"
        );
    }

    #[tokio::test]
    async fn pending_task_update_missing_source_clears_while_normal_same_id_exists() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let chat_id = "pending-task-update-missing-normal-exists";
        let normal_path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        write_trajectory_file_with_user_message(
            &normal_path,
            chat_id,
            "Normal Same Id Exists",
            "normal must not replace missing task",
        )
        .await;
        let task_meta = task_meta(
            "task-missing-pending-update",
            "agents",
            Some("agent-missing-pending"),
            Some("card-missing-pending"),
            None,
        );
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        {
            let mut session = session_arc.lock().await;
            session.thread.task_meta = Some(task_meta.clone());
            session.thread.title = "Active Task Missing Pending Source".to_string();
            session.messages.push(ChatMessage::new(
                "user".to_string(),
                "keep active task when matching source missing".to_string(),
            ));
            session.external_reload_pending = Some(ExternalReloadPending::update(
                TrajectorySourceIdentity::from_task_meta(&task_meta),
            ));
            session.runtime.state = SessionState::Idle;
            session.trajectory_dirty = false;
        }

        check_external_reload_pending(gcx, session_arc.clone()).await;

        let session = session_arc.lock().await;
        assert_eq!(session.external_reload_pending, None);
        assert_eq!(session.thread.title, "Active Task Missing Pending Source");
        assert_eq!(session.thread.task_meta, Some(task_meta));
        assert_eq!(session.messages.len(), 1);
        assert_eq!(
            session.messages[0].content.content_text_only(),
            "keep active task when matching source missing"
        );
    }

    #[tokio::test]
    async fn pending_update_source_mismatch_clears_without_loading_other_source() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let chat_id = "pending-update-source-mismatch-clears";
        let normal_path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        write_trajectory_file_with_user_message(
            &normal_path,
            chat_id,
            "Mismatched Normal Pending",
            "normal mismatch must not apply",
        )
        .await;
        let task_meta = task_meta(
            "task-pending-mismatch",
            "agents",
            Some("agent-pending-mismatch"),
            Some("card-pending-mismatch"),
            None,
        );
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        {
            let mut session = session_arc.lock().await;
            session.thread.task_meta = Some(task_meta.clone());
            session.thread.title = "Active Task Mismatched Pending".to_string();
            session.messages.push(ChatMessage::new(
                "user".to_string(),
                "keep task on mismatched pending".to_string(),
            ));
            session.external_reload_pending = Some(ExternalReloadPending::update(
                TrajectorySourceIdentity::Normal,
            ));
            session.runtime.state = SessionState::Idle;
            session.trajectory_dirty = false;
        }

        check_external_reload_pending(gcx, session_arc.clone()).await;

        let session = session_arc.lock().await;
        assert_eq!(session.external_reload_pending, None);
        assert_eq!(session.thread.title, "Active Task Mismatched Pending");
        assert_eq!(session.thread.task_meta, Some(task_meta));
        assert_eq!(session.messages.len(), 1);
        assert_eq!(
            session.messages[0].content.content_text_only(),
            "keep task on mismatched pending"
        );
    }

    #[tokio::test]
    async fn pending_delete_source_mismatch_clears_without_loading_other_source() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let chat_id = "pending-delete-source-mismatch-clears";
        let normal_path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        write_trajectory_file_with_user_message(
            &normal_path,
            chat_id,
            "Normal Same Id For Delete Mismatch",
            "normal delete mismatch must not apply",
        )
        .await;
        let task_meta = task_meta(
            "task-delete-mismatch",
            "agents",
            Some("agent-delete-mismatch"),
            Some("card-delete-mismatch"),
            None,
        );
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        {
            let mut session = session_arc.lock().await;
            session.thread.title = "Active Normal Delete Mismatch".to_string();
            session.messages.push(ChatMessage::new(
                "user".to_string(),
                "keep normal on mismatched delete".to_string(),
            ));
            session.external_reload_pending = Some(ExternalReloadPending::delete(
                TrajectorySourceIdentity::from_task_meta(&task_meta),
            ));
            session.runtime.state = SessionState::Idle;
            session.trajectory_dirty = false;
        }

        check_external_reload_pending(gcx, session_arc.clone()).await;

        let session = session_arc.lock().await;
        assert_eq!(session.external_reload_pending, None);
        assert_eq!(session.thread.title, "Active Normal Delete Mismatch");
        assert!(session.thread.task_meta.is_none());
        assert_eq!(session.messages.len(), 1);
        assert_eq!(
            session.messages[0].content.content_text_only(),
            "keep normal on mismatched delete"
        );
    }

    #[tokio::test]
    async fn task_delete_with_active_normal_same_id_does_not_clear_session() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let mut rx = app.chat.trajectory_events_tx.subscribe();
        let chat_id = "task-delete-active-normal-collision";
        let task_meta = task_meta(
            "task-delete-normal-collision",
            "agents",
            Some("agent-3"),
            Some("card-3"),
            None,
        );
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        let mut chat_rx = {
            let mut session = session_arc.lock().await;
            session.thread.title = "Active Normal Delete".to_string();
            session.messages.push(ChatMessage::new(
                "user".to_string(),
                "keep normal during task delete".to_string(),
            ));
            session.runtime.state = SessionState::Idle;
            session.trajectory_dirty = false;
            session.subscribe()
        };
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc.clone());

        process_trajectory_change_for_source(
            gcx,
            chat_id,
            true,
            Some(TrajectorySourceIdentity::from_task_meta(&task_meta)),
        )
        .await;

        let event = wait_for_trajectory_event(&mut rx, chat_id).await;
        assert_eq!(event.event_type, "deleted");
        let session = session_arc.lock().await;
        assert_eq!(session.external_reload_pending, None);
        assert_eq!(session.thread.title, "Active Normal Delete");
        assert_eq!(session.messages.len(), 1);
        assert_eq!(
            session.messages[0].content.content_text_only(),
            "keep normal during task delete"
        );
        drop(session);
        assert_no_chat_event_for(&mut chat_rx, std::time::Duration::from_millis(100)).await;
    }

    #[tokio::test]
    async fn task_delete_with_normal_fallback_emits_updated_without_loading_normal_into_task() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let mut rx = app.chat.trajectory_events_tx.subscribe();
        let chat_id = "task-delete-normal-fallback-no-task-mutation";
        let normal_path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        write_trajectory_file_with_user_message(
            &normal_path,
            chat_id,
            "Normal Fallback After Task Delete",
            "normal fallback should stay out of task session",
        )
        .await;
        let task_meta = task_meta(
            "task-delete-normal-fallback",
            "agents",
            Some("agent-delete-normal-fallback"),
            Some("card-delete-normal-fallback"),
            None,
        );
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        let mut chat_rx = {
            let mut session = session_arc.lock().await;
            session.thread.title = "Active Task Before Delete".to_string();
            session.thread.task_meta = Some(task_meta.clone());
            session.messages.push(ChatMessage::new(
                "user".to_string(),
                "keep active task after task delete".to_string(),
            ));
            session.runtime.state = SessionState::Idle;
            session.trajectory_dirty = false;
            session.subscribe()
        };
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc.clone());

        process_trajectory_change_for_source(
            gcx,
            chat_id,
            true,
            Some(TrajectorySourceIdentity::from_task_meta(&task_meta)),
        )
        .await;

        let event = wait_for_trajectory_event(&mut rx, chat_id).await;
        assert_eq!(event.event_type, "updated");
        assert_eq!(
            event.title.as_deref(),
            Some("Normal Fallback After Task Delete")
        );
        assert_eq!(event.task_id, None);
        assert_eq!(event.task_role, None);
        assert_eq!(event.session_state.as_deref(), Some("idle"));
        assert!(tokio::fs::try_exists(&normal_path).await.unwrap());

        let session = session_arc.lock().await;
        assert_eq!(
            session.external_reload_pending,
            Some(ExternalReloadPending::delete(
                TrajectorySourceIdentity::from_task_meta(&task_meta)
            ))
        );
        assert_eq!(session.messages.len(), 1);
        assert_eq!(
            session.messages[0].content.content_text_only(),
            "keep active task after task delete"
        );
        assert_eq!(session.thread.id, chat_id);
        assert_eq!(session.thread.task_meta, Some(task_meta.clone()));
        assert_eq!(session.thread.title, "Active Task Before Delete");
        drop(session);

        assert!(chat_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn busy_active_task_pending_delete_resolves_without_loading_normal_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let mut rx = app.chat.trajectory_events_tx.subscribe();
        let chat_id = "busy-task-delete-normal-fallback-pending";
        let normal_path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        write_trajectory_file_with_user_message(
            &normal_path,
            chat_id,
            "Normal Fallback While Task Busy",
            "normal fallback while task busy",
        )
        .await;
        let task_meta = task_meta(
            "task-busy-delete-normal-fallback",
            "agents",
            Some("agent-busy-delete-normal-fallback"),
            Some("card-busy-delete-normal-fallback"),
            None,
        );
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        let mut chat_rx = {
            let mut session = session_arc.lock().await;
            session.thread.title = "Busy Task Before Delete".to_string();
            session.thread.task_meta = Some(task_meta.clone());
            session.messages.push(ChatMessage::new(
                "user".to_string(),
                "keep busy task after delete".to_string(),
            ));
            session.runtime.state = SessionState::Generating;
            session.trajectory_dirty = true;
            session.subscribe()
        };
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc.clone());

        process_trajectory_change_for_source(
            gcx.clone(),
            chat_id,
            true,
            Some(TrajectorySourceIdentity::from_task_meta(&task_meta)),
        )
        .await;

        let event = wait_for_trajectory_event(&mut rx, chat_id).await;
        assert_eq!(event.event_type, "updated");
        assert_eq!(
            event.title.as_deref(),
            Some("Normal Fallback While Task Busy")
        );
        {
            let session = session_arc.lock().await;
            assert_eq!(
                session.external_reload_pending,
                Some(ExternalReloadPending::delete(
                    TrajectorySourceIdentity::from_task_meta(&task_meta)
                ))
            );
            assert_eq!(session.thread.title, "Busy Task Before Delete");
            assert_eq!(session.thread.task_meta, Some(task_meta.clone()));
            assert_eq!(session.messages.len(), 1);
        }

        {
            let mut session = session_arc.lock().await;
            session.runtime.state = SessionState::Idle;
            session.trajectory_dirty = false;
        }
        check_external_reload_pending(gcx, session_arc.clone()).await;

        let session = session_arc.lock().await;
        assert_eq!(
            session.external_reload_pending,
            Some(ExternalReloadPending::delete(
                TrajectorySourceIdentity::from_task_meta(&task_meta)
            ))
        );
        assert_eq!(session.messages.len(), 1);
        assert_eq!(
            session.messages[0].content.content_text_only(),
            "keep busy task after delete"
        );
        assert_eq!(session.thread.id, chat_id);
        assert_eq!(session.thread.task_meta, Some(task_meta.clone()));
        assert_eq!(session.thread.title, "Busy Task Before Delete");
        drop(session);

        assert!(chat_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn normal_delete_with_active_task_same_id_does_not_clear_session() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let mut rx = app.chat.trajectory_events_tx.subscribe();
        let chat_id = "normal-delete-active-task-collision";
        let active_task_meta = task_meta(
            "task-active-normal-delete-collision",
            "agents",
            Some("agent-4"),
            Some("card-4"),
            None,
        );
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        let mut chat_rx = {
            let mut session = session_arc.lock().await;
            session.thread.title = "Active Task Delete".to_string();
            session.thread.task_meta = Some(active_task_meta.clone());
            session.messages.push(ChatMessage::new(
                "user".to_string(),
                "keep task during normal delete".to_string(),
            ));
            session.runtime.state = SessionState::Idle;
            session.trajectory_dirty = false;
            session.subscribe()
        };
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc.clone());

        process_trajectory_change_for_source(
            gcx,
            chat_id,
            true,
            Some(TrajectorySourceIdentity::Normal),
        )
        .await;

        let event = wait_for_trajectory_event(&mut rx, chat_id).await;
        assert_eq!(event.event_type, "deleted");
        let session = session_arc.lock().await;
        assert_eq!(session.external_reload_pending, None);
        assert_eq!(session.thread.title, "Active Task Delete");
        assert_eq!(session.thread.task_meta, Some(active_task_meta));
        assert_eq!(session.messages.len(), 1);
        assert_eq!(
            session.messages[0].content.content_text_only(),
            "keep task during normal delete"
        );
        drop(session);
        assert_no_chat_event_for(&mut chat_rx, std::time::Duration::from_millis(100)).await;
    }

    #[tokio::test]
    async fn same_task_identity_update_and_delete_still_mutate_or_pend_active_task() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "same-task-update-delete";
        let task_meta = task_meta(
            "task-same-source",
            "agents",
            Some("agent-5"),
            Some("card-5"),
            None,
        );
        let task_path = dir
            .path()
            .join(".refact")
            .join("tasks")
            .join("task-same-source")
            .join("trajectories")
            .join("agents")
            .join("agent-5")
            .join(format!("{chat_id}.json"));
        write_task_trajectory_file_with_user_message(
            &task_path,
            chat_id,
            "Same Task Updated",
            "same task replacement",
            &task_meta,
        )
        .await;
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        {
            let mut session = session_arc.lock().await;
            session.thread.task_meta = Some(task_meta.clone());
            session.thread.title = "Old Same Task".to_string();
            session.runtime.state = SessionState::Idle;
            session.trajectory_dirty = false;
        }
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc.clone());

        process_trajectory_change_for_source(
            gcx.clone(),
            chat_id,
            false,
            Some(TrajectorySourceIdentity::from_task_meta(&task_meta)),
        )
        .await;
        {
            let session = session_arc.lock().await;
            assert_eq!(session.external_reload_pending, None);
            assert_eq!(session.thread.title, "Same Task Updated");
            assert_eq!(session.thread.task_meta, Some(task_meta.clone()));
            assert_eq!(
                session.messages[0].content.content_text_only(),
                "same task replacement"
            );
        }
        tokio::fs::remove_file(&task_path).await.unwrap();
        {
            let mut session = session_arc.lock().await;
            session.runtime.state = SessionState::Generating;
            session.trajectory_dirty = true;
        }
        process_trajectory_change_for_source(
            gcx,
            chat_id,
            true,
            Some(TrajectorySourceIdentity::from_task_meta(&task_meta)),
        )
        .await;
        let session = session_arc.lock().await;
        assert_eq!(
            session.external_reload_pending,
            Some(ExternalReloadPending::delete(
                TrajectorySourceIdentity::from_task_meta(&task_meta)
            ))
        );
        assert_eq!(session.thread.title, "Same Task Updated");
    }

    #[tokio::test]
    async fn same_normal_identity_update_and_delete_still_mutate_or_pend_active_normal() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "same-normal-update-delete";
        let normal_path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        write_trajectory_file_with_user_message(
            &normal_path,
            chat_id,
            "Same Normal Updated",
            "same normal replacement",
        )
        .await;
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        {
            let mut session = session_arc.lock().await;
            session.thread.title = "Old Same Normal".to_string();
            session.runtime.state = SessionState::Idle;
            session.trajectory_dirty = false;
        }
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc.clone());

        process_trajectory_change_for_source(
            gcx.clone(),
            chat_id,
            false,
            Some(TrajectorySourceIdentity::Normal),
        )
        .await;
        {
            let session = session_arc.lock().await;
            assert_eq!(session.external_reload_pending, None);
            assert_eq!(session.thread.title, "Same Normal Updated");
            assert!(session.thread.task_meta.is_none());
            assert_eq!(
                session.messages[0].content.content_text_only(),
                "same normal replacement"
            );
        }
        tokio::fs::remove_file(&normal_path).await.unwrap();
        {
            let mut session = session_arc.lock().await;
            session.runtime.state = SessionState::Generating;
            session.trajectory_dirty = true;
        }
        process_trajectory_change_for_source(
            gcx,
            chat_id,
            true,
            Some(TrajectorySourceIdentity::Normal),
        )
        .await;
        let session = session_arc.lock().await;
        assert_eq!(
            session.external_reload_pending,
            Some(ExternalReloadPending::delete(
                TrajectorySourceIdentity::Normal
            ))
        );
        assert_eq!(session.thread.title, "Same Normal Updated");
    }

    #[tokio::test]
    async fn generic_watcher_update_valid_file_emits_metadata_rich_updated() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let mut rx = app.chat.trajectory_events_tx.subscribe();
        let chat_id = "valid-update-rich-event";
        let path = dir
            .path()
            .join(".refact")
            .join("tasks")
            .join("task-update-rich")
            .join("trajectories")
            .join("planner")
            .join(format!("{chat_id}.json"));
        write_trajectory_file_with_metadata(
            &path,
            chat_id,
            "Watcher Update Rich",
            "2024-01-01T00:00:01Z",
            "valid update message",
        )
        .await;

        process_trajectory_change(gcx, chat_id, false).await;

        let event = wait_for_trajectory_event(&mut rx, chat_id).await;
        assert_eq!(event.event_type, "updated");
        assert_eq!(event.updated_at.as_deref(), Some("2024-01-01T00:00:01Z"));
        assert_eq!(event.title.as_deref(), Some("Watcher Update Rich"));
        assert_eq!(event.is_title_generated, Some(true));
        assert_eq!(event.message_count, Some(1));
        assert_eq!(event.parent_id.as_deref(), Some("parent-fallback"));
        assert_eq!(event.link_type.as_deref(), Some("handoff"));
        assert_eq!(event.root_chat_id.as_deref(), Some("root-fallback"));
        assert_eq!(event.task_id.as_deref(), Some("task-update-rich"));
        assert_eq!(event.task_role.as_deref(), Some("planner"));
        assert_eq!(event.model.as_deref(), Some("fallback-model"));
        assert_eq!(event.mode.as_deref(), Some("task_planner"));
        assert_eq!(event.session_state.as_deref(), Some("idle"));
    }

    #[tokio::test]
    async fn external_delete_then_save_does_not_persist_stale_delete_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "external-delete-save-fresh-metadata";
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        let stale_created_at = "2024-01-01T00:00:00Z";
        {
            let mut session = session_arc.lock().await;
            session.messages.push(ChatMessage::new(
                "user".to_string(),
                "before external delete".to_string(),
            ));
            session.created_at = stale_created_at.to_string();
            session.wake_up_at = Some(chrono::Utc::now() + chrono::Duration::minutes(10));
            session.waiting_for_card_ids = vec!["card-stale".to_string()];
            session.thread.reactive_compact_attempts = Some(2);
            session.runtime.state = SessionState::Idle;
            session.trajectory_dirty = false;
        }
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc.clone());

        process_trajectory_change(gcx.clone(), chat_id, true).await;
        {
            let mut session = session_arc.lock().await;
            session.add_message(ChatMessage::new(
                "user".to_string(),
                "after external delete".to_string(),
            ));
        }
        wait_live_writer_for_test(&app, &session_arc).await;

        let path = nested_trajectory_path(dir.path(), chat_id, chat_id);
        let saved: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(&path).await.unwrap()).unwrap();

        assert_ne!(saved["created_at"].as_str(), Some(stale_created_at));
        assert!(saved.get("wake_up_at").is_none());
        assert!(saved.get("waiting_for_card_ids").is_none());
        assert!(saved.get("reactive_compact_attempts").is_none());
        assert_eq!(saved["messages"].as_array().unwrap().len(), 1);
        assert_eq!(saved["messages"][0]["content"], "after external delete");
    }

    #[test]
    fn test_trajectory_snapshot_from_session_captures_fields() {
        use std::collections::VecDeque;
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        use tokio::sync::{broadcast, Mutex as AMutex, Notify};

        let (tx, _rx) = broadcast::channel(16);
        let session = ChatSession {
            test_queue_capacity: None,
            settings: Default::default(),
            execution_abort: Arc::new(AtomicBool::new(false)),
            execution_cancellation: tokio_util::sync::CancellationToken::new(),
            review_readiness_pending: None,
            review_readiness_resume_nonce: None,
            verifier_readiness_pending: None,
            verifier_readiness_resume_nonce: None,
            delivery_save_id: uuid::Uuid::new_v4(),
            instant_enrichment_epoch: 0,
            knowledge_followups: Default::default(),
            instant_enrichment_results: Default::default(),
            runner_lease: None,
            runner_custody: Default::default(),
            runner_message_digest: None,
            native_commands_in_flight: Default::default(),
            commands_taken: 0,
            goal_wake_awaiting_preparation: false,
            unsent_preamble_notice_id: None,
            turn_origin: None,
            goal_wake_turn: false,
            recovery_budget: None,
            recovery_notify: Arc::new(tokio::sync::Notify::new()),
            recovery_policy_source: refact_core::recovery::RecoveryPolicySource::Global,
            task_goal_messages: None,
            project_goal_custody: None,
            project_goal_run: None,
            project_goal_execution: None,
            task_goal_partial_write: None,
            planner_pause: None,
            planner_pause_revision: 0,
            planner_pause_pending_tools: false,
            board_restored_pending_tools: false,
            pending_questions: Vec::new(),
            native_decision_receipts: Vec::new(),
            chat_id: "test-123".to_string(),
            work_provenance: Default::default(),
            interruptible_waits: 0,
            quiet_waits: 0,
            wait_delivery_boundary: false,
            wait_tool_window_active: false,
            wait_interrupt_flag: Arc::new(AtomicBool::new(false)),
            wait_interrupt_token: tokio_util::sync::CancellationToken::new(),
            thread: ThreadParams {
                recovery_policy: None,
                model_contract_version: refact_chat_api::CURRENT_MODEL_CONTRACT_VERSION,
                allow_mcp_tools: true,
                allow_skills_tools: true,
                generation_baseline: None,
                admission_scope: None,
                created_by: None,
                id: "test-123".to_string(),
                title: "Test Thread".to_string(),
                model: "gpt-4".to_string(),
                mode: "AGENT".to_string(),
                tool_use: "agent".to_string(),
                boost_reasoning: Some(true),
                reasoning_effort: None,
                thinking_budget: None,
                temperature: None,
                frequency_penalty: None,
                max_tokens: None,
                parallel_tool_calls: None,
                context_tokens_cap: Some(8000),
                auto_compression_cap: Some(7000),
                auto_compression_cap_pending: false,
                include_project_info: false,
                is_title_generated: true,
                auto_approve_editing_tools: false,
                auto_approve_dangerous_commands: false,
                autonomous_no_confirm: false,
                task_meta: None,
                worktree: None,
                parent_id: Some("parent-chat-id".to_string()),
                link_type: Some("subagent".to_string()),
                root_chat_id: Some("root-chat-id".to_string()),
                previous_response_id: None,
                sent_provider_history: None,
                codex_developer_instructions: true,
                browser_meta: None,
                active_skill: None,
                active_skills: None,
                skills_status: None,
                auto_enrichment_enabled: None,
                code_mode_enabled: None,
                buddy_meta: None,
                auto_compact_enabled: None,
                frozen_request_prefix: None,
                claude_code_identity: None,
                reactive_compact_attempts: None,
                app_workspace: None,
            },
            messages: vec![ChatMessage::new("user".to_string(), "Hello".to_string())],
            runtime: super::super::types::RuntimeState::default(),
            goal: None,
            goal_active: false,
            goal_status: None,
            goal_turns_used: 0,
            goal_tokens_used: 0,
            goal_no_progress_turns: 0,
            is_compressing: false,
            compression_phase: None,
            compression_reason: None,
            compression_attempt_generation: 0,
            active_compression_attempt: None,
            compression_attempt_started_at_ms: None,
            compression_abort_flag: None,
            compression_abort_token: None,
            draft_message: None,
            draft_usage: None,
            command_queue: VecDeque::new(),
            pending_deliveries: VecDeque::new(),
            runner_pending_deliveries: Vec::new(),
            delivered_delivery_ids: Default::default(),
            dropped_deliveries: VecDeque::new(),
            turn_depth: 0,
            delivery_wake_sources: Default::default(),
            landed_goal_wake: None,
            event_seq: 0,
            event_tx: tx,
            ui_event_tx: tokio::sync::broadcast::channel(16).0,
            ui_history_revision: uuid::Uuid::new_v4().to_string(),
            recent_request_ids: VecDeque::new(),
            recent_request_ids_set: std::collections::HashSet::new(),
            persistence_history: Default::default(),
            authors: Vec::new(),
            persistence_source: None,
            worker_restore_authority: crate::chat::types::WorkerRestoreAuthority::Current,
            persistence_binding: None,
            abort_flag: Arc::new(AtomicBool::new(false)),
            delivery_capacity: Arc::new(Notify::new()),
            state_changed: Arc::new(Notify::new()),
            idle_cleanup_scheduled: false,
            observations: Default::default(),
            user_interrupt_flag: Arc::new(AtomicBool::new(false)),
            queue_processor_running: Arc::new(AtomicBool::new(false)),
            queue_notify: Arc::new(Notify::new()),
            queue_processor_counters: Arc::new(
                crate::chat::types::QueueProcessorCounters::default(),
            ),
            last_activity: Instant::now(),
            task_monitor_changed: None,
            work_project_root: None,
            restored_planner_path: None,
            memories_deferred: false,
            fresh_client_chat: false,
            admission_scope: None,
            empty_prompt_governance: None,
            scope_binding: Default::default(),
            work_capsule_state: Default::default(),
            work_catalog_publisher: Default::default(),
            work_catalog_signature: Default::default(),
            last_stream_delta_at: None,
            live_diagnostics: Default::default(),
            command_enqueued_at: std::collections::HashMap::new(),
            stream_started_at: None,
            confirmation_paused_at: None,
            approval_wrapper_calls: Default::default(),
            automation_approval_receipts: Default::default(),
            app_workspace_mutation_lock: Default::default(),
            last_tool_started_at: None,
            last_tool_progress_at: None,
            trajectory_dirty: false,
            trajectory_version: 5,
            verifier_trajectory_revision: 0,
            task_goal_verifier_revision: None,
            trajectory_committed_version: 0,
            trajectory_save_in_flight: false,
            trajectory_save_queued: false,
            trajectory_save_mutex: Arc::new(AMutex::new(())),
            trajectory_commit_notify: Arc::new(Notify::new()),
            trajectory_save_error: None,
            created_at: "2024-01-01T00:00:00Z".to_string(),
            closed: false,
            closed_flag: Arc::new(AtomicBool::new(false)),
            external_reload_pending: None,
            last_prompt_messages: Vec::new(),
            tool_exposure_has_parent: Arc::new(tokio::sync::OnceCell::new()),
            tool_catalog: None,
            turn_tool_pool: None,
            paused_tool_binding: None,
            tool_pause_epoch: 0,
            pending_context_rebuild: None,
            pending_mode_handoff: None,
            last_rebuild_attempt_version: None,
            proactive_rebuild_at: None,
            pending_max_new_tokens_boost: None,
            cache_guard_snapshot: None,
            cache_guard_request_generation: 0,
            cache_guard_snapshot_generation: 0,
            cache_guard_reset_generation: 0,
            cache_guard_force_next: false,
            provider_usage_stale: false,
            provider_context_tokens: None,
            task_agent_error: None,
            trajectory_events_tx: None,
            pending_browser_message: None,
            post_tool_side_effects: VecDeque::new(),
            active_command: ActiveCommandContext::default(),
            skills_available_count: 0,
            skill_model_index: String::new(),
            tool_guide_mode: crate::ext::skills_context::SkillsAutoTrigger::Off,
            skill_load_diagnostics: Default::default(),
            mcp_skill_index_servers: Vec::new(),
            skills_included: Vec::new(),
            temporary_skills: Default::default(),
            active_skill_instances: Vec::new(),
            pending_skill_invocation: None,
            skill_invocation: None,
            background_skill_fork: None,
            scheduled_skill_job: None,
            post_turn_task_handles: Vec::new(),
            openai_codex_websocket: Default::default(),
            suppress_auto_enrichment_for_next_turn: false,
            enrichment_identities: std::collections::HashSet::new(),
            wake_up_at: None,
            waiting_for_card_ids: Vec::new(),
            background_agents: std::collections::HashMap::new(),
            goal_stopped_by_abort: false,
            run_serial: 0,
            goal_ledger: Vec::new(),
            sub_goal_graph_cache: Default::default(),
            goal_turn_evidence: false,
            goal_verification_generation: 0,
            goal_verification_blocked_until_ms: None,
        };

        let snapshot = trajectory_snapshot_from_session(&session);
        assert_eq!(snapshot.chat_id, "test-123");
        assert_eq!(snapshot.title, "Test Thread");
        assert_eq!(snapshot.model, "gpt-4");
        assert_eq!(snapshot.mode, "AGENT");
        assert_eq!(snapshot.boost_reasoning, Some(true));
        assert_eq!(snapshot.context_tokens_cap, Some(8000));
        assert_eq!(snapshot.auto_compression_cap, Some(7000));
        assert!(!snapshot.include_project_info);
        assert!(snapshot.is_title_generated);
        assert_eq!(snapshot.version, 5);
        assert_eq!(snapshot.messages.len(), 1);
    }

    #[test]
    fn test_trajectory_roundtrip_active_skill() {
        use super::super::types::ActiveCommandContext;
        use super::super::types::*;
        use std::collections::VecDeque;
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        use std::time::Instant;
        use tokio::sync::{broadcast, Mutex as AMutex, Notify};

        let (tx, _rx) = broadcast::channel(16);
        let mut session = ChatSession {
            test_queue_capacity: None,
            settings: Default::default(),
            execution_abort: Arc::new(AtomicBool::new(false)),
            execution_cancellation: tokio_util::sync::CancellationToken::new(),
            review_readiness_pending: None,
            review_readiness_resume_nonce: None,
            verifier_readiness_pending: None,
            verifier_readiness_resume_nonce: None,
            delivery_save_id: uuid::Uuid::new_v4(),
            instant_enrichment_epoch: 0,
            knowledge_followups: Default::default(),
            instant_enrichment_results: Default::default(),
            runner_lease: None,
            runner_custody: Default::default(),
            runner_message_digest: None,
            native_commands_in_flight: Default::default(),
            commands_taken: 0,
            goal_wake_awaiting_preparation: false,
            unsent_preamble_notice_id: None,
            turn_origin: None,
            goal_wake_turn: false,
            recovery_budget: None,
            recovery_notify: Arc::new(tokio::sync::Notify::new()),
            recovery_policy_source: refact_core::recovery::RecoveryPolicySource::Global,
            task_goal_messages: None,
            project_goal_custody: None,
            project_goal_run: None,
            project_goal_execution: None,
            task_goal_partial_write: None,
            planner_pause: None,
            planner_pause_revision: 0,
            planner_pause_pending_tools: false,
            board_restored_pending_tools: false,
            pending_questions: Vec::new(),
            native_decision_receipts: Vec::new(),
            chat_id: "skill-test".to_string(),
            work_provenance: Default::default(),
            interruptible_waits: 0,
            quiet_waits: 0,
            wait_delivery_boundary: false,
            wait_tool_window_active: false,
            wait_interrupt_flag: Arc::new(AtomicBool::new(false)),
            wait_interrupt_token: tokio_util::sync::CancellationToken::new(),
            thread: ThreadParams {
                recovery_policy: None,
                id: "skill-test".to_string(),
                active_skill: Some("my-skill".to_string()),
                active_skills: None,
                ..Default::default()
            },
            messages: vec![ChatMessage::new("user".to_string(), "Hello".to_string())],
            runtime: RuntimeState::default(),
            goal: None,
            goal_active: false,
            goal_status: None,
            goal_turns_used: 0,
            goal_tokens_used: 0,
            goal_no_progress_turns: 0,
            is_compressing: false,
            compression_phase: None,
            compression_reason: None,
            compression_attempt_generation: 0,
            active_compression_attempt: None,
            compression_attempt_started_at_ms: None,
            compression_abort_flag: None,
            compression_abort_token: None,
            draft_message: None,
            draft_usage: None,
            command_queue: VecDeque::new(),
            pending_deliveries: VecDeque::new(),
            runner_pending_deliveries: Vec::new(),
            delivered_delivery_ids: Default::default(),
            dropped_deliveries: VecDeque::new(),
            turn_depth: 0,
            delivery_wake_sources: Default::default(),
            landed_goal_wake: None,
            event_seq: 0,
            event_tx: tx,
            ui_event_tx: tokio::sync::broadcast::channel(16).0,
            ui_history_revision: uuid::Uuid::new_v4().to_string(),
            recent_request_ids: VecDeque::new(),
            recent_request_ids_set: std::collections::HashSet::new(),
            persistence_history: Default::default(),
            authors: Vec::new(),
            persistence_source: None,
            worker_restore_authority: crate::chat::types::WorkerRestoreAuthority::Current,
            persistence_binding: None,
            abort_flag: Arc::new(AtomicBool::new(false)),
            delivery_capacity: Arc::new(Notify::new()),
            state_changed: Arc::new(Notify::new()),
            idle_cleanup_scheduled: false,
            observations: Default::default(),
            user_interrupt_flag: Arc::new(AtomicBool::new(false)),
            queue_processor_running: Arc::new(AtomicBool::new(false)),
            queue_notify: Arc::new(Notify::new()),
            queue_processor_counters: Arc::new(
                crate::chat::types::QueueProcessorCounters::default(),
            ),
            last_activity: Instant::now(),
            task_monitor_changed: None,
            work_project_root: None,
            restored_planner_path: None,
            memories_deferred: false,
            fresh_client_chat: false,
            admission_scope: None,
            empty_prompt_governance: None,
            scope_binding: Default::default(),
            work_capsule_state: Default::default(),
            work_catalog_publisher: Default::default(),
            work_catalog_signature: Default::default(),
            last_stream_delta_at: None,
            live_diagnostics: Default::default(),
            command_enqueued_at: std::collections::HashMap::new(),
            stream_started_at: None,
            confirmation_paused_at: None,
            approval_wrapper_calls: Default::default(),
            automation_approval_receipts: Default::default(),
            app_workspace_mutation_lock: Default::default(),
            last_tool_started_at: None,
            last_tool_progress_at: None,
            trajectory_dirty: false,
            trajectory_version: 1,
            verifier_trajectory_revision: 0,
            task_goal_verifier_revision: None,
            trajectory_committed_version: 0,
            trajectory_save_in_flight: false,
            trajectory_save_queued: false,
            trajectory_save_mutex: Arc::new(AMutex::new(())),
            trajectory_commit_notify: Arc::new(Notify::new()),
            trajectory_save_error: None,
            created_at: "2024-01-01T00:00:00Z".to_string(),
            closed: false,
            closed_flag: Arc::new(AtomicBool::new(false)),
            external_reload_pending: None,
            last_prompt_messages: Vec::new(),
            tool_exposure_has_parent: Arc::new(tokio::sync::OnceCell::new()),
            tool_catalog: None,
            turn_tool_pool: None,
            paused_tool_binding: None,
            tool_pause_epoch: 0,
            pending_context_rebuild: None,
            pending_mode_handoff: None,
            last_rebuild_attempt_version: None,
            proactive_rebuild_at: None,
            pending_max_new_tokens_boost: None,
            cache_guard_snapshot: None,
            cache_guard_request_generation: 0,
            cache_guard_snapshot_generation: 0,
            cache_guard_reset_generation: 0,
            cache_guard_force_next: false,
            provider_usage_stale: false,
            provider_context_tokens: None,
            task_agent_error: None,
            trajectory_events_tx: None,
            pending_browser_message: None,
            post_tool_side_effects: VecDeque::new(),
            active_command: ActiveCommandContext::default(),
            skills_available_count: 0,
            skill_model_index: String::new(),
            tool_guide_mode: crate::ext::skills_context::SkillsAutoTrigger::Off,
            skill_load_diagnostics: Default::default(),
            mcp_skill_index_servers: Vec::new(),
            skills_included: Vec::new(),
            temporary_skills: Default::default(),
            active_skill_instances: Vec::new(),
            pending_skill_invocation: None,
            skill_invocation: None,
            background_skill_fork: None,
            scheduled_skill_job: None,
            post_turn_task_handles: Vec::new(),
            openai_codex_websocket: Default::default(),
            suppress_auto_enrichment_for_next_turn: false,
            enrichment_identities: std::collections::HashSet::new(),
            wake_up_at: None,
            waiting_for_card_ids: Vec::new(),
            background_agents: std::collections::HashMap::new(),
            goal_stopped_by_abort: false,
            run_serial: 0,
            goal_ledger: Vec::new(),
            sub_goal_graph_cache: Default::default(),
            goal_turn_evidence: false,
            goal_verification_generation: 0,
            goal_verification_blocked_until_ms: None,
        };

        let snapshot = trajectory_snapshot_from_session(&session);
        assert_eq!(snapshot.active_skill, Some("my-skill".to_string()));

        session.thread.active_skill = None;
        let snapshot_none = trajectory_snapshot_from_session(&session);
        assert!(snapshot_none.active_skill.is_none());
    }

    #[tokio::test]
    async fn reopen_preserves_pinned_plan() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let mut plan_extra = serde_json::Map::new();
        plan_extra.insert(
            "plan".to_string(),
            json!({
                "mode": "agent",
                "version": 1,
                "created_at_ms": 123,
                "supersedes": null,
            }),
        );
        let plan = ChatMessage {
            role: "plan".to_string(),
            content: ChatContent::SimpleText("base plan".to_string()),
            preserve: Some(true),
            extra: plan_extra,
            ..Default::default()
        };
        let delta = crate::chat::internal_roles::plan_delta(
            "tool.set_plan",
            json!({"seq": 1}),
            "append update",
        );
        let mut session = ChatSession::new("plan-reopen".to_string());
        session.created_at = "2024-01-01T00:00:00Z".to_string();
        session.add_message(plan);
        session.add_message(delta);

        let snapshot = trajectory_snapshot_from_session(&session);
        save_trajectory_snapshot(gcx.clone(), snapshot)
            .await
            .unwrap();

        let loaded = load_trajectory_for_chat(gcx, "plan-reopen").await.unwrap();
        let plans: Vec<_> = loaded
            .messages
            .iter()
            .filter(|message| message.role == "plan")
            .collect();
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].content.content_text_only(), "base plan");
        assert_eq!(plans[0].preserve, Some(true));
        assert_eq!(plans[0].extra["plan"]["version"], json!(1));
        let deltas: Vec<_> = loaded
            .messages
            .iter()
            .filter(|message| {
                message.role == "event" && message.extra["event"]["subkind"] == json!("plan_delta")
            })
            .collect();
        assert_eq!(deltas.len(), 1);
        assert_eq!(deltas[0].content.content_text_only(), "append update");
    }

    #[tokio::test]
    async fn legacy_fallback_ids_are_distinct_for_repeated_hidden_events() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let trajectories_dir = dir.path().join(".refact").join("trajectories");
        tokio::fs::create_dir_all(&trajectories_dir).await.unwrap();
        tokio::fs::write(
            trajectories_dir.join("legacy-hidden-events.json"),
            serde_json::to_string(&json!({
                "id": "legacy-hidden-events",
                "title": "Legacy Hidden Events",
                "model": "model",
                "mode": "agent",
                "tool_use": "agent",
                "messages": [
                    {
                        "role": "event",
                        "content": "append update",
                        "extra": {
                            "event": {
                                "subkind": "plan_delta",
                                "source": "tool.update_plan",
                                "payload": {"seq": 1}
                            }
                        }
                    },
                    {
                        "role": "event",
                        "content": "append update",
                        "extra": {
                            "event": {
                                "subkind": "plan_delta",
                                "source": "tool.update_plan",
                                "payload": {"seq": 2}
                            }
                        }
                    },
                    {
                        "message_id": "kept-existing-id",
                        "role": "user",
                        "content": "visible"
                    }
                ],
                "created_at": "2024-01-01T00:00:00Z",
                "updated_at": "2024-01-01T00:00:00Z",
                "include_project_info": true,
                "checkpoints_enabled": true
            }))
            .unwrap(),
        )
        .await
        .unwrap();

        let loaded = load_trajectory_for_chat(gcx, "legacy-hidden-events")
            .await
            .unwrap();

        assert_eq!(loaded.messages.len(), 3);
        assert!(loaded.messages[0].message_id.starts_with("legacy:event:"));
        assert!(loaded.messages[1].message_id.starts_with("legacy:event:"));
        assert_ne!(loaded.messages[0].message_id, loaded.messages[1].message_id);
        assert_eq!(loaded.messages[2].message_id, "kept-existing-id");
    }

    #[tokio::test]
    async fn wake_up_at_round_trips_through_trajectory_save_and_load() {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        {
            *app.workspace
                .documents_state
                .workspace_folders
                .lock()
                .unwrap() = vec![dir.path().to_path_buf()];
        }

        let wake_up_at = chrono::Utc::now() + chrono::Duration::minutes(5);
        let mut session = ChatSession::new("wake-roundtrip".to_string());
        session.thread.title = "Wake Roundtrip".to_string();
        session.created_at = "2024-01-01T00:00:00Z".to_string();
        session.wake_up_at = Some(wake_up_at);
        session.add_message(ChatMessage::new("user".to_string(), "wait".to_string()));

        let snapshot = trajectory_snapshot_from_session(&session);
        save_trajectory_snapshot(gcx.clone(), snapshot)
            .await
            .unwrap();

        drop(session);

        let loaded = load_trajectory_for_chat(gcx, "wake-roundtrip")
            .await
            .unwrap();
        assert_eq!(loaded.wake_up_at, Some(wake_up_at));
    }

    #[test]
    fn clamp_goal_snapshot_for_load_migrates_implicit_legacy_budget() {
        let goal = GoalSnapshot {
            owner: None,
            revision: 0,
            plan: None,
            tasks: None,
            content: "ship legacy".to_string(),
            version: 1,
            active: true,
            status: GoalStatus::BudgetExhausted,
            budget: GoalBudget::legacy_default_hard_limits(),
            progress: GoalProgress {
                turns_used: 10,
                ..Default::default()
            },
            attempts: Vec::new(),
            events: Vec::new(),
            criteria: Vec::new(),
            snoozed_until_ms: None,
            wait: None,
            stop_reason: None,
            transferred_from: None,
            transferred_to: None,
            work_progress: None,
            sub_goals: Default::default(),
        };

        let loaded = clamp_goal_snapshot_for_load(goal);

        assert_eq!(loaded.budget, GoalBudget::default());
        assert_eq!(loaded.status, GoalStatus::Active);
    }

    #[test]
    fn clamp_goal_snapshot_for_load_heals_stale_verifying() {
        let goal = GoalSnapshot {
            owner: None,
            revision: 0,
            plan: None,
            tasks: None,
            content: "ship it".to_string(),
            version: 1,
            active: true,
            status: GoalStatus::Verifying,
            budget: GoalBudget::default(),
            progress: GoalProgress::default(),
            attempts: Vec::new(),
            events: Vec::new(),
            criteria: Vec::new(),
            snoozed_until_ms: None,
            wait: None,
            stop_reason: None,
            transferred_from: None,
            transferred_to: None,
            work_progress: None,
            sub_goals: Default::default(),
        };
        assert_eq!(
            clamp_goal_snapshot_for_load(goal).status,
            GoalStatus::Active
        );

        let inactive = GoalSnapshot {
            owner: None,
            revision: 0,
            plan: None,
            tasks: None,
            content: "ship it".to_string(),
            version: 1,
            active: false,
            status: GoalStatus::Verifying,
            budget: GoalBudget::default(),
            progress: GoalProgress::default(),
            attempts: Vec::new(),
            events: Vec::new(),
            criteria: Vec::new(),
            snoozed_until_ms: None,
            wait: None,
            stop_reason: None,
            transferred_from: None,
            transferred_to: None,
            work_progress: None,
            sub_goals: Default::default(),
        };
        assert_eq!(
            clamp_goal_snapshot_for_load(inactive).status,
            GoalStatus::Paused
        );
    }

    #[test]
    fn clamp_goal_snapshot_for_load_keeps_stopped_goals_stopped() {
        let goal = GoalSnapshot {
            owner: None,
            revision: 0,
            plan: None,
            tasks: None,
            content: "ship it".to_string(),
            version: 1,
            active: true,
            status: GoalStatus::Stopped,
            budget: GoalBudget::default(),
            progress: GoalProgress::default(),
            attempts: Vec::new(),
            events: Vec::new(),
            criteria: Vec::new(),
            snoozed_until_ms: None,
            wait: None,
            stop_reason: None,
            transferred_from: None,
            transferred_to: None,
            work_progress: None,
            sub_goals: Default::default(),
        };
        assert_eq!(
            clamp_goal_snapshot_for_load(goal).status,
            GoalStatus::Stopped
        );
    }

    #[test]
    fn clamp_goal_snapshot_for_load_ignores_ordinary_explicit_legacy_limits() {
        let budget = GoalBudget {
            explicit: true,
            ..GoalBudget::legacy_default_hard_limits()
        };
        let goal = GoalSnapshot {
            owner: None,
            revision: 0,
            plan: None,
            tasks: None,
            content: "ship explicit".to_string(),
            version: 1,
            active: true,
            status: GoalStatus::BudgetExhausted,
            budget,
            progress: GoalProgress {
                turns_used: 12,
                ..Default::default()
            },
            attempts: Vec::new(),
            events: Vec::new(),
            criteria: Vec::new(),
            snoozed_until_ms: None,
            wait: None,
            stop_reason: None,
            transferred_from: None,
            transferred_to: None,
            work_progress: None,
            sub_goals: Default::default(),
        };

        let loaded = clamp_goal_snapshot_for_load(goal);

        assert_eq!(loaded.budget.max_turns, Some(10));
        assert_eq!(loaded.budget.max_minutes, Some(15));
        assert_eq!(loaded.budget.max_tokens, Some(200_000));
        assert_eq!(loaded.budget.no_progress_turns, Some(2));
        assert!(loaded.budget.explicit);
        assert_eq!(loaded.progress.turns_used, 12);
        assert_eq!(loaded.status, GoalStatus::Active);
    }

    #[tokio::test]
    async fn goal_round_trips_through_trajectory_save_and_load() {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        {
            *app.workspace
                .documents_state
                .workspace_folders
                .lock()
                .unwrap() = vec![dir.path().to_path_buf()];
        }

        let mut session = ChatSession::new("goal-roundtrip".to_string());
        session.thread.title = "Goal Roundtrip".to_string();
        session.created_at = "2024-01-01T00:00:00Z".to_string();
        session.install_goal("agent", "finish the card", true, GoalBudget::default());
        session.add_message(crate::chat::internal_roles::goal_delta(
            "tool.update_goal",
            json!({"seq": 1, "at_ms": 999}),
            "add tests",
        ));
        session.goal.as_mut().unwrap().progress = GoalProgress {
            turns_used: 3,
            tokens_used: 456,
            started_at_ms: 111,
            no_progress_turns: 1,
            last_nudge_at_ms: 222,
            cost_used_cents: 0,
        };
        session.refresh_goal_runtime_mirror();

        let started_at_ms = session.goal.as_ref().unwrap().progress.started_at_ms;
        let snapshot = trajectory_snapshot_from_session(&session);
        save_trajectory_snapshot(gcx.clone(), snapshot)
            .await
            .unwrap();

        let loaded = load_trajectory_for_chat(gcx, "goal-roundtrip")
            .await
            .unwrap();
        let loaded_goal = loaded.goal.clone().expect("loaded goal");

        assert_eq!(
            loaded_goal.content,
            "finish the card\n\n---\n\n## Goal updates\n\nadd tests"
        );
        assert_eq!(loaded_goal.status, GoalStatus::Active);
        assert_eq!(loaded_goal.progress.turns_used, 3);
        assert_eq!(loaded_goal.progress.tokens_used, 456);
        assert_eq!(loaded_goal.progress.no_progress_turns, 1);
        assert_eq!(loaded_goal.progress.started_at_ms, started_at_ms);
        assert_eq!(loaded_goal.transferred_from, None);
        assert_eq!(loaded_goal.transferred_to, None);
        assert!(loaded.messages.iter().any(|message| message.role == "goal"));
        assert!(loaded.messages.iter().any(|message| {
            message.role == "event" && message.extra["event"]["subkind"] == json!("goal_delta")
        }));

        let rehydrated = ChatSession::new_with_trajectory(
            "goal-roundtrip".to_string(),
            loaded.messages,
            loaded.thread,
            loaded.created_at,
            loaded.wake_up_at,
            loaded.waiting_for_card_ids,
            loaded.goal,
        );
        assert_eq!(rehydrated.goal_turns_used, 3);
        assert_eq!(rehydrated.goal_tokens_used, 456);
        assert_eq!(rehydrated.goal_no_progress_turns, 1);
        assert_eq!(rehydrated.event_seq, 0);
    }

    /// Persisted goal status and authorization-to-autocontinue are separate:
    /// the base goal message still says `active: true`, but a paused goal must
    /// come back paused and must not re-arm pursuit on load.
    #[tokio::test]
    async fn loading_a_paused_goal_does_not_rearm_autonomous_pursuit() {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        {
            *app.workspace
                .documents_state
                .workspace_folders
                .lock()
                .unwrap() = vec![dir.path().to_path_buf()];
        }

        let mut session = ChatSession::new("goal-paused-restore".to_string());
        session.thread.title = "Paused goal".to_string();
        session.created_at = "2024-01-01T00:00:00Z".to_string();
        session.install_goal("agent", "ship the card", true, GoalBudget::default());
        session.goal_set_status_reason(GoalStatus::Paused, "goal_control");
        assert!(!session.goal_can_pursue());

        save_trajectory_snapshot(gcx.clone(), trajectory_snapshot_from_session(&session))
            .await
            .unwrap();
        let loaded = load_trajectory_for_chat(gcx, "goal-paused-restore")
            .await
            .unwrap();

        assert_eq!(loaded.goal.as_ref().unwrap().status, GoalStatus::Paused);
        assert!(loaded.messages.iter().any(|message| {
            message.role == "goal" && message.extra["goal"]["active"] == json!(true)
        }));

        let rehydrated = ChatSession::new_with_trajectory(
            "goal-paused-restore".to_string(),
            loaded.messages,
            loaded.thread,
            loaded.created_at,
            loaded.wake_up_at,
            loaded.waiting_for_card_ids,
            loaded.goal,
        );

        assert_eq!(rehydrated.goal_status, Some(GoalStatus::Paused));
        assert_eq!(rehydrated.runtime.goal_status, Some(GoalStatus::Paused));
        assert!(!rehydrated.goal_can_pursue());
        assert!(rehydrated.command_queue.is_empty());
    }

    #[tokio::test]
    async fn goal_ledger_round_trips_and_replay_wins_over_missing_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        {
            *app.workspace
                .documents_state
                .workspace_folders
                .lock()
                .unwrap() = vec![dir.path().to_path_buf()];
        }

        let mut session = ChatSession::new("goal-ledger-roundtrip".to_string());
        session.thread.title = "Ledger Roundtrip".to_string();
        session.created_at = "2024-01-01T00:00:00Z".to_string();
        session.install_goal("agent", "ship the card", true, GoalBudget::default());
        session.goal_record_progress_with_cost(50, false, 2);
        session.goal_set_status_reason(GoalStatus::Stopped, "goal_control");
        session.goal_verification_blocked_until_ms = Some(4_242);

        let mut snapshot = trajectory_snapshot_from_session(&session);
        assert!(!snapshot.goal_ledger.is_empty());
        snapshot.goal = None;
        save_trajectory_snapshot(gcx.clone(), snapshot)
            .await
            .unwrap();

        let loaded = load_trajectory_for_chat(gcx, "goal-ledger-roundtrip")
            .await
            .unwrap();
        assert!(!loaded.goal_ledger.is_empty());
        let loaded_goal = loaded.goal.expect("goal restored from ledger replay");
        assert_eq!(loaded_goal.status, GoalStatus::Stopped);
        assert_eq!(loaded_goal.stop_reason.as_deref(), Some("goal_control"));
        assert_eq!(loaded_goal.progress.turns_used, 1);
        assert_eq!(loaded_goal.progress.tokens_used, 50);
        assert_eq!(loaded_goal.progress.cost_used_cents, 2);
        assert_eq!(loaded_goal.progress.no_progress_turns, 1);
        assert_eq!(loaded.goal_verification_blocked_until_ms, Some(4_242));
    }

    #[tokio::test]
    async fn trajectory_snapshot_roundtrip_preserves_waiting_for_card_ids() {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        {
            *app.workspace
                .documents_state
                .workspace_folders
                .lock()
                .unwrap() = vec![dir.path().to_path_buf()];
        }

        let card_ids = vec!["T-1".to_string(), "T-10".to_string(), "T-2".to_string()];
        let mut session = ChatSession::new("wait-card-roundtrip".to_string());
        session.thread.title = "Wait Card Roundtrip".to_string();
        session.created_at = "2024-01-01T00:00:00Z".to_string();
        session.waiting_for_card_ids = card_ids.clone();
        session.add_message(ChatMessage::new("user".to_string(), "waiting".to_string()));

        let snapshot = trajectory_snapshot_from_session(&session);
        assert_eq!(snapshot.waiting_for_card_ids, card_ids);
        save_trajectory_snapshot(gcx.clone(), snapshot)
            .await
            .unwrap();

        let loaded = load_trajectory_for_chat(gcx, "wait-card-roundtrip")
            .await
            .unwrap();
        assert_eq!(loaded.waiting_for_card_ids, card_ids);
    }

    #[tokio::test]
    async fn pending_questions_roundtrip_through_actual_trajectory_writer() {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        let app = AppState::from_gcx(gcx.clone()).await;
        *app.workspace
            .documents_state
            .workspace_folders
            .lock()
            .unwrap() = vec![dir.path().to_path_buf()];
        let mut session = ChatSession::new("pending-questions-roundtrip".into());
        session.thread.title = "Pending questions".into();
        session
            .register_pending_questions(refact_chat_api::PendingQuestionSet {
                tool_call_id: "ask-native".into(),
                questions: vec![refact_chat_api::PendingQuestion {
                    id: "choice".into(),
                    question_type: "yes_no".into(),
                    text: "Continue?".into(),
                    options: None,
                }],
                asked_at_ms: 123,
                status: refact_chat_api::PendingQuestionStatus::Pending,
                answers: Vec::new(),
                resolution_id: None,
                response_protocol_version: refact_chat_api::QUESTION_RESPONSE_PROTOCOL_VERSION,
                response: None,
            })
            .unwrap();
        save_trajectory_snapshot(gcx.clone(), trajectory_snapshot_from_session(&session))
            .await
            .unwrap();
        let loaded = load_trajectory_for_chat(gcx.clone(), &session.chat_id)
            .await
            .unwrap();
        assert_eq!(loaded.pending_questions, session.pending_questions);
        session
            .answer_pending_questions(
                "ask-native",
                vec![refact_chat_api::QuestionAnswer {
                    id: "choice".into(),
                    answer: json!(true),
                }],
                "resolution-1".into(),
            )
            .unwrap();
        save_trajectory_snapshot(gcx.clone(), trajectory_snapshot_from_session(&session))
            .await
            .unwrap();
        let answered = load_trajectory_for_chat(gcx, &session.chat_id)
            .await
            .unwrap();
        assert_eq!(answered.pending_questions, session.pending_questions);
        assert_eq!(
            answered.pending_questions[0].resolution_id.as_deref(),
            Some("resolution-1")
        );
    }

    #[tokio::test]
    async fn browser_decision_descriptor_roundtrips_to_disk_and_expires_on_restore() {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        let app = AppState::from_gcx(gcx.clone()).await;
        *app.workspace
            .documents_state
            .workspace_folders
            .lock()
            .unwrap() = vec![dir.path().to_path_buf()];
        let mut session = ChatSession::new("browser-decision-roundtrip".into());
        session.pending_browser_message = Some(crate::chat::types::PendingBrowserMessage {
            pending_message_id: "pending-browser".into(),
            content: json!({"secret": "must-not-persist"}),
            attachments: vec![],
            client_message_id: Some("optimistic-browser".into()),
            context_files: vec![],
            suppress_auto_enrichment: false,
            skill_activation: None,
        });

        save_trajectory_snapshot(gcx.clone(), trajectory_snapshot_from_session(&session))
            .await
            .unwrap();
        let loaded = load_trajectory_for_chat(gcx, &session.chat_id)
            .await
            .unwrap();
        let descriptor = loaded
            .pending_browser_decision
            .clone()
            .expect("descriptor saved");
        assert_eq!(descriptor.pending_message_id, "pending-browser");
        assert!(descriptor.requires_revalidation);
        assert_eq!(
            crate::chat::browser_decisions::restore_browser_decision(descriptor),
            crate::chat::browser_decisions::RestoredBrowserDecision::Expired {
                pending_message_id: "pending-browser".into(),
                client_message_id: Some("optimistic-browser".into()),
            }
        );
        let content = tokio::fs::read_to_string(loaded.source_path).await.unwrap();
        assert!(!content.contains("must-not-persist"));
    }

    #[tokio::test]
    async fn trajectory_save_removes_malformed_worktree_extra_from_json() {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        {
            *app.workspace
                .documents_state
                .workspace_folders
                .lock()
                .unwrap() = vec![dir.path().to_path_buf()];
        }
        let chat_id = "malformed-worktree-save";
        let payload = json!({
            "id": chat_id,
            "title": "Malformed Worktree",
            "model": "m",
            "mode": "agent",
            "tool_use": "agent",
            "messages": [],
            "created_at": "2024-01-01T00:00:00Z",
            "updated_at": "2024-01-01T00:00:00Z",
            "include_project_info": true,
            "checkpoints_enabled": true,
            "worktree": {"root":"/tmp/untrusted"}
        });

        handle_v1_trajectories_save(
            State(app),
            AxumPath(chat_id.to_string()),
            hyper::body::Bytes::from(serde_json::to_vec(&payload).unwrap()),
        )
        .await
        .unwrap();

        let path = nested_trajectory_path(dir.path(), chat_id, chat_id);
        let saved: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(path).await.unwrap()).unwrap();
        assert!(saved.get("worktree").is_none());
    }

    #[tokio::test]
    async fn trajectory_save_preserves_valid_worktree_extra_in_json() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("repo");
        let cache = dir.path().join("cache");
        std::fs::create_dir_all(&source).unwrap();
        init_repo(&source);
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            cache.clone(),
            crate::test_tmp::scratch_dir("cfg"),
        )
        .await;
        {
            *gcx.documents_state.workspace_folders.lock().unwrap() = vec![source.clone()];
        }
        let app = AppState::from_gcx(gcx.clone()).await;
        let service = WorktreeService::new(cache, source.clone()).unwrap();
        let created = service
            .create_worktree(crate::worktrees::types::CreateWorktreeRequest {
                branch: Some("refact/chat/save-preserve".to_string()),
                kind: Some("chat".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        let worktree = created.worktree.meta.clone();
        let chat_id = "valid-worktree-save";
        let payload = json!({
            "id": chat_id,
            "title": "Valid Worktree",
            "model": "m",
            "mode": "agent",
            "tool_use": "agent",
            "messages": [],
            "created_at": "2024-01-01T00:00:00Z",
            "updated_at": "2024-01-01T00:00:00Z",
            "include_project_info": true,
            "checkpoints_enabled": true,
            "worktree": serde_json::to_value(&worktree).unwrap()
        });

        handle_v1_trajectories_save(
            State(app),
            AxumPath(chat_id.to_string()),
            hyper::body::Bytes::from(serde_json::to_vec(&payload).unwrap()),
        )
        .await
        .unwrap();

        let path = nested_trajectory_path(&source, chat_id, chat_id);
        let saved: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(path).await.unwrap()).unwrap();
        assert_eq!(saved["worktree"]["id"], worktree.id);
        assert_eq!(saved["worktree"]["branch"], "refact/chat/save-preserve");
    }

    #[tokio::test]
    async fn trajectory_worktree_save_load_roundtrips_top_level_field() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("repo");
        let cache = dir.path().join("cache");
        std::fs::create_dir_all(&source).unwrap();
        init_repo(&source);
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            cache.clone(),
            crate::test_tmp::scratch_dir("cfg"),
        )
        .await;
        {
            *gcx.documents_state.workspace_folders.lock().unwrap() = vec![source.clone()];
        }
        let app = AppState::from_gcx(gcx.clone()).await;
        let service = WorktreeService::new(cache, source.clone()).unwrap();
        let created = service
            .create_worktree(crate::worktrees::types::CreateWorktreeRequest {
                branch: Some("refact/chat/roundtrip".to_string()),
                kind: Some("chat".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();

        let worktree = created.worktree.meta.clone();
        let chat_id = "wt-roundtrip".to_string();
        let snapshot = TrajectorySnapshot {
            model_contract_version: refact_chat_api::CURRENT_MODEL_CONTRACT_VERSION,
            allow_mcp_tools: true,
            allow_skills_tools: true,
            generation_baseline: None,
            persistence: None,
            recovery: None,
            recovery_policy: None,
            pending_questions: Vec::new(),
            native_decision_receipts: Vec::new(),
            goal: None,
            goal_ledger: Vec::new(),
            pending_deliveries: Vec::new(),
            dropped_deliveries: Vec::new(),
            goal_verification_blocked_until_ms: None,
            pending_browser_decision: None,
            chat_id: chat_id.clone(),
            title: "Worktree Chat".to_string(),
            model: "model".to_string(),
            mode: "agent".to_string(),
            tool_use: "agent".to_string(),
            messages: vec![ChatMessage::new("user".to_string(), "Hello".to_string())],
            created_at: "2024-01-01T00:00:00Z".to_string(),
            boost_reasoning: Some(false),
            context_tokens_cap: None,
            auto_compression_cap: None,
            auto_compression_cap_pending: true,
            include_project_info: true,
            is_title_generated: true,
            auto_approve_editing_tools: false,
            auto_approve_dangerous_commands: false,
            autonomous_no_confirm: false,
            version: 1,
            task_meta: None,
            worktree: Some(worktree.clone()),
            parent_id: None,
            link_type: None,
            root_chat_id: None,
            created_by: None,
            reasoning_effort: None,
            thinking_budget: None,
            temperature: None,
            frequency_penalty: None,
            max_tokens: None,
            parallel_tool_calls: None,
            previous_response_id: None,
            sent_provider_history: None,
            codex_developer_instructions: true,
            active_skill: None,
            active_skills: None,
            auto_enrichment_enabled: None,
            code_mode_enabled: None,
            buddy_meta: None,
            auto_compact_enabled: None,
            frozen_request_prefix: None,
            claude_code_identity: None,
            reactive_compact_attempts: None,
            wake_up_at: None,
            waiting_for_card_ids: Vec::new(),
            app_workspace: None,
            admission_scope: None,
            empty_prompt_governance: None,
        };

        save_trajectory_snapshot(gcx.clone(), snapshot)
            .await
            .unwrap();
        let path = nested_trajectory_path(&source, &chat_id, &chat_id);
        let raw = tokio::fs::read_to_string(path).await.unwrap();
        let raw_json: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(raw_json["worktree"]["id"], worktree.id);
        assert_eq!(raw_json["worktree"]["branch"], "refact/chat/roundtrip");

        let loaded = load_trajectory_for_chat(gcx.clone(), &chat_id)
            .await
            .unwrap();
        assert_eq!(loaded.thread.worktree, Some(worktree.clone()));
        let listed = list_all_trajectories_meta(app, false).await.unwrap();
        let listed_worktree = listed
            .iter()
            .find(|item| item.id == chat_id)
            .and_then(|item| item.worktree.clone())
            .unwrap();
        assert_eq!(listed_worktree.id, worktree.id);
    }

    #[tokio::test]
    async fn frozen_request_prefix_and_claude_code_identity_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let tools_canonical = json!([
            {
                "type": "function",
                "function": {
                    "name": "cat",
                    "description": "Read a file",
                    "parameters": {"type": "object"}
                }
            }
        ]);
        let frozen_request_prefix = FrozenRequestPrefix {
            schema_version: 1,
            code_mode: false,
            created_at: "2026-05-29T00:00:00Z".to_string(),
            system_prompt: Some("verbatim system".to_string()),
            tools_canonical: Some(tools_canonical.clone()),
        };
        let claude_code_identity = ClaudeCodeIdentity {
            device_id: "device-123".to_string(),
            session_id: "session-456".to_string(),
        };
        let mut snapshot = test_snapshot(
            "frozen-prefix-roundtrip",
            "Frozen Prefix",
            vec![ChatMessage::new("user".to_string(), "hello".to_string())],
        );
        snapshot.frozen_request_prefix = Some(frozen_request_prefix.clone());
        snapshot.claude_code_identity = Some(claude_code_identity.clone());

        save_trajectory_snapshot(gcx.clone(), snapshot)
            .await
            .unwrap();

        let path = nested_trajectory_path(
            dir.path(),
            "frozen-prefix-roundtrip",
            "frozen-prefix-roundtrip",
        );
        let raw: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(path).await.unwrap()).unwrap();
        assert_eq!(
            raw["frozen_request_prefix"]["tools_canonical"],
            tools_canonical
        );
        assert_eq!(raw["claude_code_identity"]["device_id"], "device-123");

        let loaded = load_trajectory_for_chat(gcx, "frozen-prefix-roundtrip")
            .await
            .unwrap();
        assert_eq!(
            loaded.thread.frozen_request_prefix,
            Some(frozen_request_prefix)
        );
        assert_eq!(
            loaded.thread.claude_code_identity,
            Some(claude_code_identity)
        );
    }

    #[tokio::test]
    async fn mode_transition_load_discards_stale_copied_frozen_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let traj_dir = dir.path().join(".refact").join("trajectories");
        tokio::fs::create_dir_all(&traj_dir).await.unwrap();
        tokio::fs::write(
            traj_dir.join("transition-stale-frozen.json"),
            serde_json::to_string(&json!({
                "id":"transition-stale-frozen",
                "title":"Transition",
                "created_at":"2024-01-01T00:00:00Z",
                "updated_at":"2024-01-01T00:00:00Z",
                "model":"model",
                "mode":"task_planner",
                "tool_use":"agent",
                "parent_id":"source-chat",
                "link_type":"mode_transition",
                "previous_response_id":"resp_source",
                "messages":[
                    {"role":"system","content":"target task planner system"},
                    {"role":"user","content":"hello"}
                ],
                "frozen_request_prefix": {
                    "schema_version": 1,
                    "created_at": "2026-05-29T00:00:00Z",
                    "system_prompt": "old planning system",
                    "tools_canonical": [{"type":"function","function":{"name":"old_tool"}}]
                },
                "claude_code_identity": {
                    "device_id":"source-device",
                    "session_id":"source-session"
                },
                "include_project_info":true,
                "checkpoints_enabled":true
            }))
            .unwrap(),
        )
        .await
        .unwrap();

        let loaded = load_trajectory_for_chat(gcx, "transition-stale-frozen")
            .await
            .unwrap();
        let prefix = loaded.thread.frozen_request_prefix.unwrap();
        assert_eq!(
            prefix.system_prompt.as_deref(),
            Some("target task planner system")
        );
        assert!(prefix.tools_canonical.is_none());
        assert!(loaded.thread.claude_code_identity.is_none());
        assert!(loaded.thread.previous_response_id.is_none());
    }

    #[tokio::test]
    async fn mode_transition_no_frozen_prefix_with_copied_provider_state_is_repaired() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let traj_dir = dir.path().join(".refact").join("trajectories");
        tokio::fs::create_dir_all(&traj_dir).await.unwrap();
        tokio::fs::write(
            traj_dir.join("transition-no-prefix-provider.json"),
            serde_json::to_string(&json!({
                "id":"transition-no-prefix-provider",
                "title":"Transition",
                "created_at":"2024-01-02T00:00:00Z",
                "updated_at":"2024-01-02T00:00:00Z",
                "model":"model",
                "mode":"task_planner",
                "tool_use":"agent",
                "parent_id":"source-chat",
                "link_type":"mode_transition",
                "previous_response_id":"resp_source",
                "messages":[
                    {"role":"system","content":"target task planner system"},
                    {"role":"user","content":"hello"}
                ],
                "claude_code_identity": {
                    "device_id":"source-device",
                    "session_id":"source-session"
                },
                "include_project_info":true,
                "checkpoints_enabled":true
            }))
            .unwrap(),
        )
        .await
        .unwrap();

        let loaded = load_trajectory_for_chat(gcx, "transition-no-prefix-provider")
            .await
            .unwrap();
        let prefix = loaded.thread.frozen_request_prefix.unwrap();
        assert_eq!(
            prefix.system_prompt.as_deref(),
            Some("target task planner system")
        );
        assert!(prefix.tools_canonical.is_none());
        assert!(loaded.thread.claude_code_identity.is_none());
        assert!(loaded.thread.previous_response_id.is_none());
    }

    #[tokio::test]
    async fn mode_transition_matching_system_with_stale_tools_is_repaired_by_timestamp() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let traj_dir = dir.path().join(".refact").join("trajectories");
        tokio::fs::create_dir_all(&traj_dir).await.unwrap();
        tokio::fs::write(
            traj_dir.join("transition-stale-tools-timestamp.json"),
            serde_json::to_string(&json!({
                "id":"transition-stale-tools-timestamp",
                "title":"Transition",
                "created_at":"2024-01-02T00:00:00Z",
                "updated_at":"2024-01-02T00:00:00Z",
                "model":"model",
                "mode":"task_planner",
                "tool_use":"agent",
                "parent_id":"source-chat",
                "link_type":"mode_transition",
                "messages":[
                    {"role":"system","content":"target task planner system"},
                    {"role":"user","content":"hello"}
                ],
                "frozen_request_prefix": {
                    "schema_version": 1,
                    "created_at": "2024-01-01T00:00:00Z",
                    "system_prompt": "target task planner system",
                    "tools_canonical": [{"type":"function","function":{"name":"old_source_tool"}}]
                },
                "include_project_info":true,
                "checkpoints_enabled":true
            }))
            .unwrap(),
        )
        .await
        .unwrap();

        let loaded = load_trajectory_for_chat(gcx, "transition-stale-tools-timestamp")
            .await
            .unwrap();
        let prefix = loaded.thread.frozen_request_prefix.unwrap();
        assert_eq!(
            prefix.system_prompt.as_deref(),
            Some("target task planner system")
        );
        assert!(prefix.tools_canonical.is_none());
        assert!(loaded.thread.claude_code_identity.is_none());
        assert!(loaded.thread.previous_response_id.is_none());
    }

    #[tokio::test]
    async fn mode_transition_invalid_prefix_timestamp_with_provider_state_is_repaired() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let traj_dir = dir.path().join(".refact").join("trajectories");
        tokio::fs::create_dir_all(&traj_dir).await.unwrap();
        tokio::fs::write(
            traj_dir.join("transition-invalid-prefix-time-provider.json"),
            serde_json::to_string(&json!({
                "id":"transition-invalid-prefix-time-provider",
                "title":"Transition",
                "created_at":"2024-01-02T00:00:00Z",
                "updated_at":"2024-01-02T00:00:00Z",
                "model":"model",
                "mode":"task_planner",
                "tool_use":"agent",
                "parent_id":"source-chat",
                "link_type":"mode_transition",
                "previous_response_id":"resp_source",
                "messages":[
                    {"role":"system","content":"target task planner system"},
                    {"role":"user","content":"hello"}
                ],
                "frozen_request_prefix": {
                    "schema_version": 1,
                    "created_at": "not-a-date",
                    "system_prompt": "target task planner system",
                    "tools_canonical": [{"type":"function","function":{"name":"old_source_tool"}}]
                },
                "claude_code_identity": {
                    "device_id":"source-device",
                    "session_id":"source-session"
                },
                "include_project_info":true,
                "checkpoints_enabled":true
            }))
            .unwrap(),
        )
        .await
        .unwrap();

        let loaded = load_trajectory_for_chat(gcx, "transition-invalid-prefix-time-provider")
            .await
            .unwrap();
        let prefix = loaded.thread.frozen_request_prefix.unwrap();
        assert_eq!(
            prefix.system_prompt.as_deref(),
            Some("target task planner system")
        );
        assert!(prefix.tools_canonical.is_none());
        assert!(loaded.thread.claude_code_identity.is_none());
        assert!(loaded.thread.previous_response_id.is_none());
        assert!(loaded.transition_identity_repaired);
    }

    #[tokio::test]
    async fn mode_transition_invalid_trajectory_created_at_with_tools_and_provider_state_is_repaired(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let traj_dir = dir.path().join(".refact").join("trajectories");
        tokio::fs::create_dir_all(&traj_dir).await.unwrap();
        tokio::fs::write(
            traj_dir.join("transition-invalid-trajectory-time-provider.json"),
            serde_json::to_string(&json!({
                "id":"transition-invalid-trajectory-time-provider",
                "title":"Transition",
                "created_at":"not-a-date",
                "updated_at":"2024-01-02T00:00:00Z",
                "model":"model",
                "mode":"task_planner",
                "tool_use":"agent",
                "parent_id":"source-chat",
                "link_type":"mode_transition",
                "previous_response_id":"resp_source",
                "messages":[
                    {"role":"system","content":"target task planner system"},
                    {"role":"user","content":"hello"}
                ],
                "frozen_request_prefix": {
                    "schema_version": 1,
                    "created_at": "2024-01-03T00:00:00Z",
                    "system_prompt": "target task planner system",
                    "tools_canonical": [{"type":"function","function":{"name":"old_source_tool"}}]
                },
                "claude_code_identity": {
                    "device_id":"source-device",
                    "session_id":"source-session"
                },
                "include_project_info":true,
                "checkpoints_enabled":true
            }))
            .unwrap(),
        )
        .await
        .unwrap();

        let loaded = load_trajectory_for_chat(gcx, "transition-invalid-trajectory-time-provider")
            .await
            .unwrap();
        let prefix = loaded.thread.frozen_request_prefix.unwrap();
        assert_eq!(
            prefix.system_prompt.as_deref(),
            Some("target task planner system")
        );
        assert!(prefix.tools_canonical.is_none());
        assert!(loaded.thread.claude_code_identity.is_none());
        assert!(loaded.thread.previous_response_id.is_none());
        assert!(loaded.transition_identity_repaired);
    }

    #[tokio::test]
    async fn mode_transition_missing_trajectory_created_at_with_tools_and_provider_state_is_repaired(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let traj_dir = dir.path().join(".refact").join("trajectories");
        tokio::fs::create_dir_all(&traj_dir).await.unwrap();
        tokio::fs::write(
            traj_dir.join("transition-missing-trajectory-time-provider.json"),
            serde_json::to_string(&json!({
                "id":"transition-missing-trajectory-time-provider",
                "title":"Transition",
                "updated_at":"2024-01-02T00:00:00Z",
                "model":"model",
                "mode":"task_planner",
                "tool_use":"agent",
                "parent_id":"source-chat",
                "link_type":"mode_transition",
                "previous_response_id":"resp_source",
                "messages":[
                    {"role":"system","content":"target task planner system"},
                    {"role":"user","content":"hello"}
                ],
                "frozen_request_prefix": {
                    "schema_version": 1,
                    "created_at": "2024-01-03T00:00:00Z",
                    "system_prompt": "target task planner system",
                    "tools_canonical": [{"type":"function","function":{"name":"old_source_tool"}}]
                },
                "claude_code_identity": {
                    "device_id":"source-device",
                    "session_id":"source-session"
                },
                "include_project_info":true,
                "checkpoints_enabled":true
            }))
            .unwrap(),
        )
        .await
        .unwrap();

        let loaded = load_trajectory_for_chat(gcx, "transition-missing-trajectory-time-provider")
            .await
            .unwrap();
        let prefix = loaded.thread.frozen_request_prefix.unwrap();
        assert_eq!(
            prefix.system_prompt.as_deref(),
            Some("target task planner system")
        );
        assert!(prefix.tools_canonical.is_none());
        assert!(loaded.thread.claude_code_identity.is_none());
        assert!(loaded.thread.previous_response_id.is_none());
        assert!(loaded.transition_identity_repaired);
    }

    #[tokio::test]
    async fn mode_transition_missing_frozen_system_with_tools_is_repaired() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let traj_dir = dir.path().join(".refact").join("trajectories");
        tokio::fs::create_dir_all(&traj_dir).await.unwrap();
        tokio::fs::write(
            traj_dir.join("transition-missing-system-tools.json"),
            serde_json::to_string(&json!({
                "id":"transition-missing-system-tools",
                "title":"Transition",
                "created_at":"2024-01-01T00:00:00Z",
                "updated_at":"2024-01-01T00:00:00Z",
                "model":"model",
                "mode":"task_planner",
                "tool_use":"agent",
                "parent_id":"source-chat",
                "link_type":"mode_transition",
                "messages":[
                    {"role":"system","content":"target task planner system"},
                    {"role":"user","content":"hello"}
                ],
                "frozen_request_prefix": {
                    "schema_version": 1,
                    "created_at": "2024-01-02T00:00:00Z",
                    "system_prompt": null,
                    "tools_canonical": [{"type":"function","function":{"name":"old_source_tool"}}]
                },
                "include_project_info":true,
                "checkpoints_enabled":true
            }))
            .unwrap(),
        )
        .await
        .unwrap();

        let loaded = load_trajectory_for_chat(gcx, "transition-missing-system-tools")
            .await
            .unwrap();
        let prefix = loaded.thread.frozen_request_prefix.unwrap();
        assert_eq!(
            prefix.system_prompt.as_deref(),
            Some("target task planner system")
        );
        assert!(prefix.tools_canonical.is_none());
        assert!(loaded.transition_identity_repaired);
    }

    #[tokio::test]
    async fn handoff_load_discards_stale_copied_frozen_prefix_and_provider_state() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let traj_dir = dir.path().join(".refact").join("trajectories");
        tokio::fs::create_dir_all(&traj_dir).await.unwrap();
        tokio::fs::write(
            traj_dir.join("handoff-stale-frozen-provider.json"),
            serde_json::to_string(&json!({
                "id":"handoff-stale-frozen-provider",
                "title":"Handoff",
                "created_at":"2024-01-02T00:00:00Z",
                "updated_at":"2024-01-02T00:00:00Z",
                "model":"model",
                "mode":"agent",
                "tool_use":"agent",
                "parent_id":"source-chat",
                "link_type":"handoff",
                "previous_response_id":"resp_source",
                "messages":[
                    {"role":"system","content":"target handoff system"},
                    {"role":"user","content":"hello"}
                ],
                "frozen_request_prefix": {
                    "schema_version": 1,
                    "created_at": "2024-01-01T00:00:00Z",
                    "system_prompt": "source system",
                    "tools_canonical": [{"type":"function","function":{"name":"old_source_tool"}}]
                },
                "claude_code_identity": {
                    "device_id":"source-device",
                    "session_id":"source-session"
                },
                "include_project_info":true,
                "checkpoints_enabled":true
            }))
            .unwrap(),
        )
        .await
        .unwrap();

        let loaded = load_trajectory_for_chat(gcx, "handoff-stale-frozen-provider")
            .await
            .unwrap();
        let prefix = loaded.thread.frozen_request_prefix.unwrap();
        assert_eq!(
            prefix.system_prompt.as_deref(),
            Some("target handoff system")
        );
        assert!(prefix.tools_canonical.is_none());
        assert!(loaded.thread.claude_code_identity.is_none());
        assert!(loaded.thread.previous_response_id.is_none());
        assert!(loaded.transition_identity_repaired);
    }

    #[tokio::test]
    async fn mode_transition_preserves_legitimate_prefix_created_after_trajectory() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let traj_dir = dir.path().join(".refact").join("trajectories");
        tokio::fs::create_dir_all(&traj_dir).await.unwrap();
        tokio::fs::write(
            traj_dir.join("transition-legitimate-prefix.json"),
            serde_json::to_string(&json!({
                "id":"transition-legitimate-prefix",
                "title":"Transition",
                "created_at":"2024-01-01T00:00:00Z",
                "updated_at":"2024-01-01T00:00:00Z",
                "model":"model",
                "mode":"task_planner",
                "tool_use":"agent",
                "parent_id":"source-chat",
                "link_type":"mode_transition",
                "messages":[
                    {"role":"system","content":"target task planner system"},
                    {"role":"user","content":"hello"}
                ],
                "frozen_request_prefix": {
                    "schema_version": 1,
                    "created_at": "2024-01-02T00:00:00Z",
                    "system_prompt": "target task planner system",
                    "tools_canonical": [{"type":"function","function":{"name":"target_tool"}}]
                },
                "include_project_info":true,
                "checkpoints_enabled":true
            }))
            .unwrap(),
        )
        .await
        .unwrap();

        let loaded = load_trajectory_for_chat(gcx, "transition-legitimate-prefix")
            .await
            .unwrap();
        let prefix = loaded.thread.frozen_request_prefix.unwrap();
        assert_eq!(
            prefix.tools_canonical,
            Some(json!([{"type":"function","function":{"name":"target_tool"}}]))
        );
        assert!(!loaded.transition_identity_repaired);
    }

    #[tokio::test]
    async fn ordinary_branch_load_preserves_copied_frozen_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let traj_dir = dir.path().join(".refact").join("trajectories");
        tokio::fs::create_dir_all(&traj_dir).await.unwrap();
        tokio::fs::write(
            traj_dir.join("branch-preserve-frozen.json"),
            serde_json::to_string(&json!({
                "id":"branch-preserve-frozen",
                "title":"Branch",
                "created_at":"2024-01-01T00:00:00Z",
                "updated_at":"2024-01-01T00:00:00Z",
                "model":"model",
                "mode":"agent",
                "tool_use":"agent",
                "parent_id":"source-chat",
                "link_type":"branch",
                "previous_response_id":"resp_source",
                "messages":[
                    {"role":"system","content":"branch system"},
                    {"role":"user","content":"hello"}
                ],
                "frozen_request_prefix": {
                    "schema_version": 1,
                    "created_at": "2026-05-29T00:00:00Z",
                    "system_prompt": "source system",
                    "tools_canonical": [{"type":"function","function":{"name":"source_tool"}}]
                },
                "claude_code_identity": {
                    "device_id":"source-device",
                    "session_id":"source-session"
                },
                "include_project_info":true,
                "checkpoints_enabled":true
            }))
            .unwrap(),
        )
        .await
        .unwrap();

        let loaded = load_trajectory_for_chat(gcx, "branch-preserve-frozen")
            .await
            .unwrap();
        let prefix = loaded.thread.frozen_request_prefix.unwrap();
        assert_eq!(prefix.system_prompt.as_deref(), Some("source system"));
        assert_eq!(
            prefix.tools_canonical,
            Some(json!([{"type":"function","function":{"name":"source_tool"}}]))
        );
        assert!(loaded.thread.claude_code_identity.is_some());
        assert_eq!(
            loaded.thread.previous_response_id.as_deref(),
            Some("resp_source")
        );
    }

    #[tokio::test]
    async fn mode_transition_open_persists_repaired_frozen_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "transition-open-repair";
        let trajectories_dir = dir.path().join(".refact").join("trajectories");
        tokio::fs::create_dir_all(&trajectories_dir).await.unwrap();
        let path = trajectories_dir.join(format!("{chat_id}.json"));
        tokio::fs::write(
            &path,
            serde_json::to_string(&json!({
                "id": chat_id,
                "title": "Transition Open",
                "model": "model",
                "mode": "task_planner",
                "tool_use": "agent",
                "parent_id": "source-chat",
                "link_type": "mode_transition",
                "previous_response_id": "resp_source",
                "messages": [
                    {"role":"system","content":"target task planner system"},
                    {"role":"user","content":"hello"}
                ],
                "frozen_request_prefix": {
                    "schema_version": 1,
                    "created_at": "2026-05-29T00:00:00Z",
                    "system_prompt": "old planning system",
                    "tools_canonical": [{"type":"function","function":{"name":"old_tool"}}]
                },
                "claude_code_identity": {
                    "device_id":"source-device",
                    "session_id":"source-session"
                },
                "created_at": "2024-01-01T00:00:00Z",
                "updated_at": "2024-01-01T00:00:00Z",
                "include_project_info": true,
                "checkpoints_enabled": true,
                "browser_meta": {
                    "browser_runtime_id": "browser-open",
                    "tab_urls": ["https://example.com/open"],
                    "active_tab_id": "tab-open",
                    "attach_screenshot_on_send": true
                },
                "custom_future_field": {
                    "keep": true,
                    "nested": {"value": 43}
                }
            }))
            .unwrap(),
        )
        .await
        .unwrap();

        let session_arc = crate::chat::get_or_create_session_with_trajectory(
            app.clone(),
            &app.chat.sessions,
            chat_id,
        )
        .await
        .unwrap();
        {
            let session = session_arc.lock().await;
            let prefix = session.thread.frozen_request_prefix.as_ref().unwrap();
            assert_eq!(
                prefix.system_prompt.as_deref(),
                Some("target task planner system")
            );
            assert!(prefix.tools_canonical.is_none());
            assert!(session.thread.claude_code_identity.is_none());
        }

        wait_live_writer_for_test(&app, &session_arc).await;
        let raw: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(path).await.unwrap()).unwrap();
        assert_eq!(
            raw["frozen_request_prefix"]["system_prompt"],
            "target task planner system"
        );
        assert!(raw["frozen_request_prefix"]["tools_canonical"].is_null());
        assert!(raw.get("claude_code_identity").is_none());
        assert!(raw.get("previous_response_id").is_none());
        assert_eq!(raw["browser_meta"]["browser_runtime_id"], "browser-open");
        assert_eq!(raw["custom_future_field"]["nested"]["value"], 43);
    }

    #[tokio::test]
    async fn mode_transition_no_system_provider_cleanup_persists_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "transition-no-system-provider-open";
        let trajectories_dir = dir.path().join(".refact").join("trajectories");
        tokio::fs::create_dir_all(&trajectories_dir).await.unwrap();
        let path = trajectories_dir.join(format!("{chat_id}.json"));
        tokio::fs::write(
            &path,
            serde_json::to_string(&json!({
                "id": chat_id,
                "title": "Transition Open",
                "model": "model",
                "mode": "task_planner",
                "tool_use": "agent",
                "parent_id": "source-chat",
                "link_type": "mode_transition",
                "previous_response_id": "resp_source",
                "messages": [
                    {"role":"user","content":"hello without system"}
                ],
                "claude_code_identity": {
                    "device_id":"source-device",
                    "session_id":"source-session"
                },
                "created_at": "2024-01-01T00:00:00Z",
                "updated_at": "2024-01-01T00:00:00Z",
                "include_project_info": true,
                "checkpoints_enabled": true,
                "browser_meta": {
                    "browser_runtime_id": "browser-immediate",
                    "tab_urls": ["https://example.com/immediate"],
                    "active_tab_id": "tab-immediate",
                    "attach_screenshot_on_send": false
                },
                "custom_future_field": {
                    "keep": true,
                    "nested": {"value": 44}
                }
            }))
            .unwrap(),
        )
        .await
        .unwrap();

        let session_arc = crate::chat::get_or_create_session_with_trajectory(
            app.clone(),
            &app.chat.sessions,
            chat_id,
        )
        .await
        .unwrap();
        {
            let session = session_arc.lock().await;
            assert!(session.thread.frozen_request_prefix.is_none());
            assert!(session.thread.claude_code_identity.is_none());
            assert!(session.thread.previous_response_id.is_none());
        }

        wait_live_writer_for_test(&app, &session_arc).await;
        let raw: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(path).await.unwrap()).unwrap();
        assert!(raw.get("frozen_request_prefix").is_none());
        assert!(raw.get("claude_code_identity").is_none());
        assert!(raw.get("previous_response_id").is_none());
        assert_eq!(
            raw["browser_meta"]["browser_runtime_id"],
            "browser-immediate"
        );
        assert_eq!(raw["custom_future_field"]["nested"]["value"], 44);
    }

    #[tokio::test]
    async fn mode_transition_empty_provider_cleanup_persists_to_original_global_path_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "transition-empty-provider-global-open";
        let global_trajectories_dir = get_global_trajectories_dir(gcx.clone()).await;
        tokio::fs::create_dir_all(&global_trajectories_dir)
            .await
            .unwrap();
        let path = global_trajectories_dir.join(format!("{chat_id}.json"));
        tokio::fs::write(
            &path,
            serde_json::to_string(&json!({
                "id": chat_id,
                "title": "Transition Global Open",
                "model": "model",
                "mode": "task_planner",
                "tool_use": "agent",
                "parent_id": "source-chat",
                "link_type": "mode_transition",
                "previous_response_id": "resp_source",
                "messages": [],
                "claude_code_identity": {
                    "device_id":"source-device",
                    "session_id":"source-session"
                },
                "created_at": "2024-01-01T00:00:00Z",
                "updated_at": "2024-01-01T00:00:00Z",
                "include_project_info": true,
                "checkpoints_enabled": true,
                "browser_meta": {
                    "browser_runtime_id": "browser-global",
                    "tab_urls": ["https://example.com/global"],
                    "active_tab_id": "tab-global",
                    "attach_screenshot_on_send": true
                },
                "custom_future_field": {
                    "keep": true,
                    "nested": {"value": 46}
                }
            }))
            .unwrap(),
        )
        .await
        .unwrap();
        let project_path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));

        let session_arc = crate::chat::get_or_create_session_with_trajectory(
            app.clone(),
            &app.chat.sessions,
            chat_id,
        )
        .await
        .unwrap();
        {
            let session = session_arc.lock().await;
            assert!(session.messages.is_empty());
            assert!(session.thread.frozen_request_prefix.is_none());
            assert!(session.thread.claude_code_identity.is_none());
            assert!(session.thread.previous_response_id.is_none());
        }

        wait_live_writer_for_test(&app, &session_arc).await;
        let raw: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(&path).await.unwrap()).unwrap();
        assert_eq!(raw["messages"].as_array().unwrap().len(), 0);
        assert!(raw.get("frozen_request_prefix").is_none());
        assert!(raw.get("claude_code_identity").is_none());
        assert!(raw.get("previous_response_id").is_none());
        assert_eq!(raw["browser_meta"]["browser_runtime_id"], "browser-global");
        assert_eq!(raw["custom_future_field"]["nested"]["value"], 46);
        assert!(!tokio::fs::try_exists(project_path).await.unwrap());
    }

    #[tokio::test]
    async fn no_meta_snapshot_does_not_overwrite_buddy_conversation_collision() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let chat_id = "buddy-normal-collision";
        let buddy_path = dir
            .path()
            .join(".refact")
            .join("buddy")
            .join("chats")
            .join("conversations")
            .join(format!("{chat_id}.json"));
        write_buddy_conversation_file(&buddy_path, chat_id, "Keep Buddy Collision").await;

        save_trajectory_snapshot(
            gcx.clone(),
            test_snapshot(
                chat_id,
                "Normal Chat",
                vec![ChatMessage::new(
                    "user".to_string(),
                    "hello normal".to_string(),
                )],
            ),
        )
        .await
        .unwrap();

        let normal_path = nested_trajectory_path(dir.path(), chat_id, chat_id);
        assert!(tokio::fs::try_exists(&normal_path).await.unwrap());
        let buddy_raw: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(&buddy_path).await.unwrap()).unwrap();
        assert_eq!(buddy_raw["title"], "Keep Buddy Collision");
        assert!(buddy_raw.get("buddy_meta").is_some());
        assert_same_optional_path(
            find_trajectory_path(gcx.clone(), chat_id).await,
            &normal_path,
        );
        assert_ne!(
            find_trajectory_or_buddy_path(gcx, chat_id)
                .await
                .map(|path| normalized_test_path(&path)),
            Some(normalized_test_path(&buddy_path))
        );
    }

    #[tokio::test]
    async fn bound_task_snapshot_persists_to_original_project_after_workspace_reorder() {
        let (gcx, _temp, source) = crate::tasks::test_fixtures::setup_repo_task().await;
        let (foreign_gcx, _foreign_temp, foreign_source) =
            crate::tasks::test_fixtures::setup_repo_task().await;
        let chat_id = format!("bound-queued-trajectory-{}", Uuid::new_v4());
        let relative = Path::new(".refact/tasks/task-1/trajectories/agents/accepted-agent")
            .join(format!("{chat_id}.json"));
        let foreign_path = foreign_source.join(&relative);
        let meta = task_meta(
            "task-1",
            "agents",
            Some("accepted-agent"),
            Some("T-1"),
            Some("planner"),
        );
        write_task_trajectory_file_with_user_message(
            &foreign_path,
            &chat_id,
            "Foreign sentinel",
            "foreign message remains",
            &meta,
        )
        .await;
        let foreign_before = tokio::fs::read(&foreign_path).await.unwrap();
        assert!(!foreign_before.is_empty());
        drop(foreign_gcx);
        let binding =
            crate::tasks::storage::TaskDirectoryBinding::capture(gcx.clone(), &source, "task-1")
                .await
                .unwrap();
        let app = AppState::from_gcx(gcx.clone()).await;
        crate::tasks::admission::reserve(&app, &chat_id, "original", "planner", 0)
            .await
            .unwrap();
        let attempt = crate::tasks::admission::current_attempt(&chat_id).unwrap();
        binding
            .scope(crate::tasks::storage::update_board_atomic(
                gcx.clone(),
                "task-1",
                |board| {
                    let card = board.get_card_mut("T-1").unwrap();
                    card.column = "doing".into();
                    card.assignee = Some("accepted-agent".into());
                    card.agent_chat_id = Some(chat_id.clone());
                    Ok(())
                },
            ))
            .await
            .unwrap();
        let agent_binding = binding.with_attempt(&attempt, "T-1", "accepted-agent", None);
        *gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![foreign_source, source.clone()];
        let mut snapshot = test_snapshot(
            &chat_id,
            "Accepted queued agent",
            vec![ChatMessage::new(
                "user".into(),
                "accepted original message".into(),
            )],
        );
        snapshot.task_meta = Some(meta);
        agent_binding
            .scope(save_trajectory_snapshot(gcx.clone(), snapshot.clone()))
            .await
            .unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&tokio::fs::read(source.join(&relative)).await.unwrap())
                .unwrap();
        assert_eq!(saved["title"], "Accepted queued agent");
        assert_eq!(saved["task_meta"]["agent_id"], "accepted-agent");
        assert_eq!(saved["messages"][0]["content"], "accepted original message");
        assert_eq!(
            tokio::fs::read(&foreign_path).await.unwrap(),
            foreign_before
        );
        let accepted_before = tokio::fs::read(source.join(&relative)).await.unwrap();
        binding
            .scope(crate::tasks::storage::update_board_atomic(
                gcx.clone(),
                "task-1",
                |board| {
                    let card = board.get_card_mut("T-1").unwrap();
                    card.assignee = Some("replacement-agent".into());
                    card.agent_chat_id = Some("replacement-chat".into());
                    Ok(())
                },
            ))
            .await
            .unwrap();
        snapshot.title = "Late replaced agent must not publish".into();
        let failure = agent_binding
            .scope(save_trajectory_snapshot(gcx.clone(), snapshot))
            .await
            .unwrap_err();
        assert_eq!(failure, "Accepted task publication claim was replaced");
        assert_eq!(
            tokio::fs::read(source.join(&relative)).await.unwrap(),
            accepted_before
        );
        assert_eq!(
            tokio::fs::read(&foreign_path).await.unwrap(),
            foreign_before
        );
        let mut session = ChatSession::new(chat_id.clone());
        session.thread.task_meta = Some(task_meta(
            "task-1",
            "agents",
            Some("accepted-agent"),
            Some("T-1"),
            Some("planner"),
        ));
        session.add_message(ChatMessage::new(
            "user".into(),
            "must not reach foreign project".into(),
        ));
        let backing = source.join(&relative);
        let pin = super::super::persistence::pin_for_bytes(&accepted_before);
        session.persistence_binding = Some((backing, pin));
        session.trajectory_dirty = false;
        let owner = Arc::new(AMutex::new(session));
        gcx.chat_sessions
            .write()
            .await
            .insert(chat_id.clone(), owner.clone());
        bind_live_writer(&app, &owner).await.unwrap();
        let original_task = source.join(".refact/tasks/task-1");
        tokio::fs::rename(&original_task, source.join("retained-task"))
            .await
            .unwrap();
        owner.lock().await.increment_version();
        agent_binding
            .scope(app.chat.facade.maybe_save_session(&chat_id))
            .await
            .unwrap();
        let failure = wait_live_writer_failure_for_test(&app, &owner).await;
        assert_eq!(
            failure,
            refact_runtime_api::event_bus::payload::ChatPersistenceFailure::StorageUnavailable
        );
        assert!(!original_task.exists());
        assert_eq!(
            tokio::fs::read(
                source
                    .join("retained-task")
                    .join(relative.strip_prefix(".refact/tasks/task-1").unwrap())
            )
            .await
            .unwrap(),
            accepted_before
        );
        assert_eq!(
            tokio::fs::read(&foreign_path).await.unwrap(),
            foreign_before
        );
        attempt.end();
        gcx.shutdown_flag.store(true, Ordering::Relaxed);
    }

    #[tokio::test]
    async fn no_meta_snapshot_does_not_overwrite_task_trajectory_collision() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let chat_id = "task-normal-collision";
        let task_path = dir
            .path()
            .join(".refact")
            .join("tasks")
            .join("task-collision")
            .join("trajectories")
            .join("agents")
            .join("agent-1")
            .join(format!("{chat_id}.json"));
        write_trajectory_file(
            &task_path,
            chat_id,
            "Keep Task Collision",
            "2024-01-01T00:00:00Z",
        )
        .await;
        let task_before = tokio::fs::read_to_string(&task_path).await.unwrap();

        save_trajectory_snapshot(
            gcx.clone(),
            test_snapshot(
                chat_id,
                "Normal Chat",
                vec![ChatMessage::new(
                    "user".to_string(),
                    "hello normal".to_string(),
                )],
            ),
        )
        .await
        .unwrap();

        let normal_path = nested_trajectory_path(dir.path(), chat_id, chat_id);
        assert!(tokio::fs::try_exists(&normal_path).await.unwrap());
        assert_eq!(
            tokio::fs::read_to_string(&task_path).await.unwrap(),
            task_before
        );
        let normal_raw: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(&normal_path).await.unwrap()).unwrap();
        assert_eq!(normal_raw["title"], "Normal Chat");
        let task_raw: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(&task_path).await.unwrap()).unwrap();
        assert_eq!(task_raw["title"], "Keep Task Collision");
        assert_same_optional_path(
            find_trajectory_path(gcx.clone(), chat_id).await,
            &normal_path,
        );
        assert_ne!(
            find_trajectory_path(gcx, chat_id)
                .await
                .map(|path| normalized_test_path(&path)),
            Some(normalized_test_path(&task_path))
        );
    }

    #[tokio::test]
    async fn mode_transition_external_reload_persists_provider_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "transition-external-reload-provider";
        let trajectories_dir = dir.path().join(".refact").join("trajectories");
        tokio::fs::create_dir_all(&trajectories_dir).await.unwrap();
        let path = trajectories_dir.join(format!("{chat_id}.json"));
        tokio::fs::write(
            &path,
            serde_json::to_string(&json!({
                "id": chat_id,
                "title": "Transition External Reload",
                "model": "model",
                "mode": "task_planner",
                "tool_use": "agent",
                "parent_id": "source-chat",
                "link_type": "mode_transition",
                "previous_response_id": "resp_source",
                "messages": [],
                "claude_code_identity": {
                    "device_id":"source-device",
                    "session_id":"source-session"
                },
                "created_at": "2024-01-01T00:00:00Z",
                "updated_at": "2024-01-01T00:00:00Z",
                "include_project_info": true,
                "checkpoints_enabled": true,
                "browser_meta": {
                    "browser_runtime_id": "browser-immediate",
                    "tab_urls": ["https://example.com/immediate"],
                    "active_tab_id": "tab-immediate",
                    "attach_screenshot_on_send": false
                },
                "custom_future_field": {
                    "keep": true,
                    "nested": {"value": 44}
                }
            }))
            .unwrap(),
        )
        .await
        .unwrap();
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc.clone());

        process_trajectory_change(gcx, chat_id, false).await;

        {
            let session = session_arc.lock().await;
            assert!(session.messages.is_empty());
            assert!(session.thread.frozen_request_prefix.is_none());
            assert!(session.thread.claude_code_identity.is_none());
            assert!(session.thread.previous_response_id.is_none());
        }
        wait_live_writer_for_test(&app, &session_arc).await;
        assert!(!session_arc.lock().await.trajectory_dirty);
        let raw: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(path).await.unwrap()).unwrap();
        assert_eq!(raw["messages"].as_array().unwrap().len(), 0);
        assert!(raw.get("frozen_request_prefix").is_none());
        assert!(raw.get("claude_code_identity").is_none());
        assert!(raw.get("previous_response_id").is_none());
        assert_eq!(
            raw["browser_meta"]["browser_runtime_id"],
            "browser-immediate"
        );
        assert_eq!(raw["custom_future_field"]["nested"]["value"], 44);
    }

    #[tokio::test]
    async fn mode_transition_pending_external_reload_persists_provider_cleanup_when_idle() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "transition-pending-external-reload-provider";
        let trajectories_dir = dir.path().join(".refact").join("trajectories");
        tokio::fs::create_dir_all(&trajectories_dir).await.unwrap();
        let path = trajectories_dir.join(format!("{chat_id}.json"));
        tokio::fs::write(
            &path,
            serde_json::to_string(&json!({
                "id": chat_id,
                "title": "Pending Transition External Reload",
                "model": "model",
                "mode": "task_planner",
                "tool_use": "agent",
                "parent_id": "source-chat",
                "link_type": "mode_transition",
                "previous_response_id": "resp_source",
                "messages": [
                    {"role":"system","content":"target task planner system"},
                    {"role":"user","content":"hello"}
                ],
                "frozen_request_prefix": {
                    "schema_version": 1,
                    "created_at": "2026-05-29T00:00:00Z",
                    "system_prompt": "source system",
                    "tools_canonical": [{"type":"function","function":{"name":"source_tool"}}]
                },
                "claude_code_identity": {
                    "device_id":"source-device",
                    "session_id":"source-session"
                },
                "created_at": "2024-01-01T00:00:00Z",
                "updated_at": "2024-01-01T00:00:00Z",
                "include_project_info": true,
                "checkpoints_enabled": true,
                "browser_meta": {
                    "browser_runtime_id": "browser-pending",
                    "tab_urls": ["https://example.com/pending"],
                    "active_tab_id": "tab-pending",
                    "attach_screenshot_on_send": true
                },
                "custom_future_field": {
                    "keep": true,
                    "nested": {"value": 45}
                }
            }))
            .unwrap(),
        )
        .await
        .unwrap();
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        {
            let mut session = session_arc.lock().await;
            session.runtime.state = SessionState::Generating;
            session.trajectory_dirty = true;
        }
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc.clone());

        process_trajectory_change(gcx.clone(), chat_id, false).await;
        {
            let session = session_arc.lock().await;
            assert_eq!(
                session.external_reload_pending,
                Some(ExternalReloadPending::update(
                    TrajectorySourceIdentity::Normal
                ))
            );
            assert!(session.thread.claude_code_identity.is_none());
            assert!(session.thread.frozen_request_prefix.is_none());
        }

        {
            let mut session = session_arc.lock().await;
            session.runtime.state = SessionState::Idle;
            session.trajectory_dirty = false;
        }
        check_external_reload_pending(gcx, session_arc.clone()).await;

        {
            let session = session_arc.lock().await;
            assert_eq!(session.external_reload_pending, None);
            let prefix = session.thread.frozen_request_prefix.as_ref().unwrap();
            assert_eq!(
                prefix.system_prompt.as_deref(),
                Some("target task planner system")
            );
            assert!(prefix.tools_canonical.is_none());
            assert!(session.thread.claude_code_identity.is_none());
            assert!(session.thread.previous_response_id.is_none());
        }
        wait_live_writer_for_test(&app, &session_arc).await;
        assert!(!session_arc.lock().await.trajectory_dirty);
        let raw: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(path).await.unwrap()).unwrap();
        assert_eq!(
            raw["frozen_request_prefix"]["system_prompt"],
            "target task planner system"
        );
        assert!(raw["frozen_request_prefix"]["tools_canonical"].is_null());
        assert!(raw.get("claude_code_identity").is_none());
        assert!(raw.get("previous_response_id").is_none());
        assert_eq!(raw["browser_meta"]["browser_runtime_id"], "browser-pending");
        assert_eq!(raw["custom_future_field"]["nested"]["value"], 45);
    }

    #[tokio::test]
    async fn mode_transition_no_active_session_external_change_persists_provider_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let chat_id = "transition-no-active-session-repair";
        let trajectories_dir = dir.path().join(".refact").join("trajectories");
        tokio::fs::create_dir_all(&trajectories_dir).await.unwrap();
        let path = trajectories_dir.join(format!("{chat_id}.json"));
        tokio::fs::write(
            &path,
            serde_json::to_string(&json!({
                "id": chat_id,
                "title": "No Active Session Repair",
                "model": "model",
                "mode": "task_planner",
                "tool_use": "agent",
                "parent_id": "source-chat",
                "link_type": "mode_transition",
                "previous_response_id": "resp_source",
                "messages": [
                    {"role":"system","content":"target task planner system"},
                    {"role":"user","content":"hello"}
                ],
                "frozen_request_prefix": {
                    "schema_version": 1,
                    "created_at": "2026-05-29T00:00:00Z",
                    "system_prompt": "source system",
                    "tools_canonical": [{"type":"function","function":{"name":"source_tool"}}]
                },
                "claude_code_identity": {
                    "device_id":"source-device",
                    "session_id":"source-session"
                },
                "created_at": "2024-01-01T00:00:00Z",
                "updated_at": "2024-01-01T00:00:00Z",
                "include_project_info": true,
                "checkpoints_enabled": true,
                "browser_meta": {
                    "browser_runtime_id": "browser-1",
                    "tab_urls": ["https://example.com"],
                    "active_tab_id": "tab-1",
                    "attach_screenshot_on_send": true
                },
                "custom_future_field": {
                    "keep": true,
                    "nested": {"value": 42}
                }
            }))
            .unwrap(),
        )
        .await
        .unwrap();

        process_trajectory_change(gcx, chat_id, false).await;

        let raw: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(path).await.unwrap()).unwrap();
        assert_eq!(
            raw["frozen_request_prefix"]["system_prompt"],
            "target task planner system"
        );
        assert!(raw["frozen_request_prefix"]["tools_canonical"].is_null());
        assert!(raw.get("claude_code_identity").is_none());
        assert!(raw.get("previous_response_id").is_none());
        assert_eq!(raw["browser_meta"]["browser_runtime_id"], "browser-1");
        assert_eq!(
            raw["browser_meta"]["tab_urls"],
            json!(["https://example.com"])
        );
        assert_eq!(raw["custom_future_field"]["nested"]["value"], 42);
    }

    #[tokio::test]
    async fn repair_source_id_mismatch_errors_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let chat_id = "repair-source-original";
        let path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(
            &path,
            serde_json::to_string(&json!({
                "id": chat_id,
                "title": "Repair Source Original",
                "model": "model",
                "mode": "task_planner",
                "tool_use": "agent",
                "parent_id": "source-chat",
                "link_type": "mode_transition",
                "previous_response_id": "resp_source",
                "messages": [
                    {"role":"system","content":"target task planner system"},
                    {"role":"user","content":"hello"}
                ],
                "frozen_request_prefix": {
                    "schema_version": 1,
                    "created_at": "2026-05-29T00:00:00Z",
                    "system_prompt": "source system",
                    "tools_canonical": [{"type":"function","function":{"name":"source_tool"}}]
                },
                "claude_code_identity": {
                    "device_id":"source-device",
                    "session_id":"source-session"
                },
                "created_at": "2024-01-01T00:00:00Z",
                "updated_at": "2024-01-01T00:00:00Z",
                "include_project_info": true,
                "checkpoints_enabled": true,
                "custom_future_field": {"keep": true}
            }))
            .unwrap(),
        )
        .await
        .unwrap();

        let mut loaded = load_trajectory_for_chat(gcx.clone(), chat_id)
            .await
            .unwrap();
        assert!(loaded.transition_identity_repaired);
        apply_mode_defaults_to_thread(
            gcx.clone(),
            &mut loaded.thread,
            loaded.auto_approve_editing_tools_present,
            loaded.auto_approve_dangerous_commands_present,
        )
        .await;
        let repair_patch = loaded.repair_patch();
        let replacement = serde_json::to_string(&json!({
            "id": "repair-source-replacement",
            "title": "Replacement Must Stay",
            "model": "model",
            "mode": "agent",
            "tool_use": "agent",
            "messages": [],
            "created_at": "2024-01-01T00:00:00Z",
            "updated_at": "2024-01-01T00:00:00Z",
            "include_project_info": true,
            "checkpoints_enabled": true,
            "previous_response_id": "replacement-response"
        }))
        .unwrap();
        tokio::fs::write(&path, &replacement).await.unwrap();

        let err = persist_loaded_trajectory_repair_raw(gcx.clone(), &repair_patch)
            .await
            .unwrap_err();

        assert!(err.contains("Trajectory source id mismatch for repair"));
        assert_eq!(tokio::fs::read_to_string(path).await.unwrap(), replacement);
    }

    #[tokio::test]
    async fn repair_source_outside_approved_roots_errors_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let chat_id = "repair-source-outside-root";
        let outside_path = outside.path().join(format!("{chat_id}.json"));
        write_trajectory_file(
            &outside_path,
            chat_id,
            "Outside Repair Source",
            "2024-01-01T00:00:00Z",
        )
        .await;
        let before = tokio::fs::read_to_string(&outside_path).await.unwrap();
        let repair_patch = TrajectoryRepairPatch {
            chat_id: chat_id.to_string(),
            source_path: outside_path.clone(),
            created_at: "2024-01-01T00:00:00Z".to_string(),
            frozen_request_prefix: None,
            auto_approve_editing_tools: true,
            auto_approve_dangerous_commands: true,
        };

        let err = persist_loaded_trajectory_repair_raw(gcx, &repair_patch)
            .await
            .unwrap_err();

        assert!(err.contains("not in an approved trajectory root"));
        assert_eq!(
            tokio::fs::read_to_string(outside_path).await.unwrap(),
            before
        );
    }

    #[tokio::test]
    async fn mode_transition_repair_persists_to_loaded_task_path_with_normal_collision() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let chat_id = "transition-task-normal-collision-repair";
        let task_path = dir
            .path()
            .join(".refact")
            .join("tasks")
            .join("task-loaded-repair")
            .join("trajectories")
            .join("agents")
            .join("agent-1")
            .join(format!("{chat_id}.json"));
        tokio::fs::create_dir_all(task_path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(
            &task_path,
            serde_json::to_string(&json!({
                "id": chat_id,
                "title": "Task Collision Repair",
                "model": "model",
                "mode": "task_planner",
                "tool_use": "agent",
                "parent_id": "source-chat",
                "link_type": "mode_transition",
                "previous_response_id": "task-response",
                "messages": [
                    {"role":"system","content":"target task planner system"},
                    {"role":"user","content":"hello"}
                ],
                "frozen_request_prefix": {
                    "schema_version": 1,
                    "created_at": "2026-05-29T00:00:00Z",
                    "system_prompt": "source system",
                    "tools_canonical": [{"type":"function","function":{"name":"source_tool"}}]
                },
                "claude_code_identity": {
                    "device_id":"source-device",
                    "session_id":"source-session"
                },
                "created_at": "2024-01-01T00:00:00Z",
                "updated_at": "2024-01-01T00:00:00Z",
                "include_project_info": true,
                "checkpoints_enabled": true,
                "task_meta": {
                    "task_id": "task-loaded-repair",
                    "role": "agents",
                    "agent_id": "agent-1",
                    "card_id": "T-1"
                },
                "custom_future_field": {"task": true}
            }))
            .unwrap(),
        )
        .await
        .unwrap();

        let mut loaded = load_trajectory_for_chat(gcx.clone(), chat_id)
            .await
            .unwrap();
        assert_same_path(&loaded.source_path, &task_path);
        assert!(loaded.transition_identity_repaired);
        apply_mode_defaults_to_thread(
            gcx.clone(),
            &mut loaded.thread,
            loaded.auto_approve_editing_tools_present,
            loaded.auto_approve_dangerous_commands_present,
        )
        .await;
        let repair_patch = loaded.repair_patch();

        let normal_path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        tokio::fs::create_dir_all(normal_path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(
            &normal_path,
            serde_json::to_string(&json!({
                "id": chat_id,
                "title": "Normal Collision Must Stay",
                "model": "model",
                "mode": "agent",
                "tool_use": "agent",
                "messages": [],
                "created_at": "2024-01-01T00:00:00Z",
                "updated_at": "2024-01-01T00:00:00Z",
                "include_project_info": true,
                "checkpoints_enabled": true,
                "previous_response_id": "normal-response",
                "custom_future_field": {"normal": true}
            }))
            .unwrap(),
        )
        .await
        .unwrap();
        let normal_before = tokio::fs::read_to_string(&normal_path).await.unwrap();

        persist_loaded_trajectory_repair_raw(gcx.clone(), &repair_patch)
            .await
            .unwrap();

        assert_eq!(
            tokio::fs::read_to_string(&normal_path).await.unwrap(),
            normal_before
        );
        let task_raw: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(&task_path).await.unwrap()).unwrap();
        assert_eq!(
            task_raw["frozen_request_prefix"]["system_prompt"],
            "target task planner system"
        );
        assert!(task_raw["frozen_request_prefix"]["tools_canonical"].is_null());
        assert!(task_raw.get("claude_code_identity").is_none());
        assert!(task_raw.get("previous_response_id").is_none());
        assert_eq!(task_raw["custom_future_field"]["task"], true);
    }

    #[tokio::test]
    async fn handoff_invalid_or_missing_created_at_repairs_and_normalizes_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let trajectories_dir = dir.path().join(".refact").join("trajectories");
        tokio::fs::create_dir_all(&trajectories_dir).await.unwrap();

        for (chat_id, created_at) in [
            ("handoff-invalid-created-at-open", Some(json!("not-a-date"))),
            ("handoff-missing-created-at-open", None),
        ] {
            let path = trajectories_dir.join(format!("{chat_id}.json"));
            let mut payload = json!({
                "id": chat_id,
                "title": "Handoff Open",
                "model": "model",
                "mode": "agent",
                "tool_use": "agent",
                "parent_id": "source-chat",
                "link_type": "handoff",
                "previous_response_id": "resp_source",
                "messages": [
                    {"role":"system","content":"target handoff system"},
                    {"role":"user","content":"hello"}
                ],
                "frozen_request_prefix": {
                    "schema_version": 1,
                    "created_at": "2024-01-03T00:00:00Z",
                    "system_prompt": "target handoff system",
                    "tools_canonical": [{"type":"function","function":{"name":"source_tool"}}]
                },
                "claude_code_identity": {
                    "device_id":"source-device",
                    "session_id":"source-session"
                },
                "updated_at": "2024-01-01T00:00:00Z",
                "include_project_info": true,
                "checkpoints_enabled": true
            });
            if let Some(created_at) = created_at {
                payload["created_at"] = created_at;
            }
            tokio::fs::write(&path, serde_json::to_string(&payload).unwrap())
                .await
                .unwrap();

            let session_arc = crate::chat::get_or_create_session_with_trajectory(
                app.clone(),
                &app.chat.sessions,
                chat_id,
            )
            .await
            .unwrap();
            {
                let session = session_arc.lock().await;
                let prefix = session.thread.frozen_request_prefix.as_ref().unwrap();
                assert_eq!(
                    prefix.system_prompt.as_deref(),
                    Some("target handoff system")
                );
                assert!(prefix.tools_canonical.is_none());
                assert!(session.thread.claude_code_identity.is_none());
                assert!(session.thread.previous_response_id.is_none());
                assert!(parsed_rfc3339_utc(&session.created_at).is_some());
            }

            wait_live_writer_for_test(&app, &session_arc).await;
            let raw: serde_json::Value =
                serde_json::from_str(&tokio::fs::read_to_string(&path).await.unwrap()).unwrap();
            let saved_created_at = raw["created_at"].as_str().unwrap();
            assert!(parsed_rfc3339_utc(saved_created_at).is_some());
            assert_ne!(saved_created_at, "not-a-date");
            assert_eq!(
                raw["frozen_request_prefix"]["system_prompt"],
                "target handoff system"
            );
            assert!(raw["frozen_request_prefix"]["tools_canonical"].is_null());
            assert!(raw.get("claude_code_identity").is_none());
            assert!(raw.get("previous_response_id").is_none());
        }
    }

    #[test]
    fn frozen_lazy_ensure_noops_on_empty_inputs_and_preserves_existing_prefix() {
        let mut session = ChatSession::new("lazy-frozen".to_string());
        assert!(ensure_frozen_prefix(&mut session, None, None).is_none());
        assert!(session.thread.frozen_request_prefix.is_none());
        assert_eq!(session.trajectory_version, 0);

        let no_tools = ensure_frozen_prefix(
            &mut session,
            Some("system no tools".to_string()),
            Some(json!([])),
        )
        .expect("known no-tools prefix should be installed");
        assert_eq!(no_tools.tools_canonical, Some(json!([])));
        assert!(frozen_prefix_is_complete(&no_tools));
        let version_after_no_tools = session.trajectory_version;

        let with_tools = ensure_frozen_prefix(
            &mut session,
            Some("system with tools".to_string()),
            Some(json!([{"type":"function","function":{"name":"cat"}}])),
        );
        assert!(with_tools.is_none());
        assert_eq!(session.trajectory_version, version_after_no_tools);
        assert_eq!(
            session
                .thread
                .frozen_request_prefix
                .as_ref()
                .and_then(|prefix| prefix.tools_canonical.clone()),
            Some(json!([]))
        );

        let mut session = ChatSession::new("lazy-frozen".to_string());

        let first = ensure_frozen_prefix(
            &mut session,
            Some("system one".to_string()),
            Some(json!([{"type":"function","function":{"name":"cat"}}])),
        )
        .expect("missing prefix should be installed");

        assert_eq!(first.schema_version, 1);
        assert_eq!(first.system_prompt.as_deref(), Some("system one"));
        assert!(session.thread.frozen_request_prefix.is_some());
        let version_after_first = session.trajectory_version;

        let second = ensure_frozen_prefix(
            &mut session,
            Some("system two".to_string()),
            Some(json!([{"type":"function","function":{"name":"shell"}}])),
        );
        assert!(second.is_none());
        assert_eq!(session.trajectory_version, version_after_first);
        let prefix = session.thread.frozen_request_prefix.as_ref().unwrap();
        assert_eq!(prefix.system_prompt.as_deref(), Some("system one"));
        assert_eq!(
            prefix.tools_canonical,
            Some(json!([{"type":"function","function":{"name":"cat"}}]))
        );
    }

    #[test]
    fn frozen_lazy_ensure_fills_partial_prefix_once() {
        let mut session = ChatSession::new("partial-frozen".to_string());
        let partial = ensure_frozen_prefix(&mut session, Some("system only".to_string()), None)
            .expect("partial prefix should be installed");
        assert_eq!(partial.system_prompt.as_deref(), Some("system only"));
        assert!(partial.tools_canonical.is_none());
        let version_after_partial = session.trajectory_version;

        let filled = ensure_frozen_prefix(
            &mut session,
            Some("replacement system".to_string()),
            Some(json!([{"type":"function","function":{"name":"cat"}}])),
        )
        .expect("partial prefix should be filled");
        assert_eq!(filled.system_prompt.as_deref(), Some("system only"));
        assert_eq!(
            filled.tools_canonical,
            Some(json!([{"type":"function","function":{"name":"cat"}}]))
        );
        assert_eq!(session.trajectory_version, version_after_partial + 1);

        let version_after_fill = session.trajectory_version;
        assert!(ensure_frozen_prefix(
            &mut session,
            Some("new system".to_string()),
            Some(json!([{"type":"function","function":{"name":"shell"}}])),
        )
        .is_none());
        assert_eq!(session.trajectory_version, version_after_fill);
        let prefix = session.thread.frozen_request_prefix.as_ref().unwrap();
        assert_eq!(prefix.system_prompt.as_deref(), Some("system only"));
        assert_eq!(
            prefix.tools_canonical,
            Some(json!([{"type":"function","function":{"name":"cat"}}]))
        );
    }

    #[tokio::test]
    async fn model_contract_migration_does_not_write_legacy_frozen_prefix_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "legacy-freeze-normal";
        let trajectories_dir = dir.path().join(".refact").join("trajectories");
        let path = trajectories_dir.join(format!("{chat_id}.json"));
        tokio::fs::create_dir_all(&trajectories_dir).await.unwrap();
        tokio::fs::write(
            &path,
            serde_json::to_string(&json!({
                "id": chat_id,
                "title": "Legacy",
                "model": "test/model",
                "mode": "agent",
                "tool_use": "agent",
                "messages": [
                    {"role":"system","content":"legacy system"},
                    {"role":"user","content":"hello"}
                ],
                "created_at": "2024-01-01T00:00:00Z",
                "updated_at": "2024-01-01T00:00:00Z",
                "include_project_info": true,
                "checkpoints_enabled": true
            }))
            .unwrap(),
        )
        .await
        .unwrap();
        let original = fs::read(&path).await.unwrap();
        let session_arc = crate::chat::get_or_create_session_with_trajectory(
            app.clone(),
            &app.chat.sessions,
            chat_id,
        )
        .await
        .unwrap();
        {
            let session = session_arc.lock().await;
            let prefix = session.thread.frozen_request_prefix.as_ref().unwrap();
            assert_eq!(prefix.system_prompt.as_deref(), Some("legacy system"));
            assert!(prefix.tools_canonical.is_none());
        }

        wait_live_writer_for_test(&app, &session_arc).await;
        assert_eq!(fs::read(&path).await.unwrap(), original);
    }

    #[tokio::test]
    async fn model_contract_migration_does_not_write_or_clone_task_chat_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let task_id = "task-legacy-freeze";
        let agent_id = "agent-1";
        let chat_id = "legacy-task-freeze";
        let planner_id = "legacy-freeze-planner";
        let task_path = dir
            .path()
            .join(".refact")
            .join("tasks")
            .join(task_id)
            .join("trajectories")
            .join("agents")
            .join(agent_id)
            .join(format!("{chat_id}.json"));
        tokio::fs::create_dir_all(task_path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(
            &task_path,
            serde_json::to_string(&json!({
                "id": chat_id,
                "title": "Legacy Task",
                "model": "model",
                "mode": "task_agent",
                "tool_use": "agent",
                "messages": [
                    {"role":"system","content":"task system"},
                    {"role":"user","content":"hello task"}
                ],
                "created_at": "2024-01-01T00:00:00Z",
                "updated_at": "2024-01-01T00:00:00Z",
                "include_project_info": true,
                "checkpoints_enabled": true,
                "task_meta": {
                    "task_id": task_id,
                    "role": "agents",
                    "agent_id": agent_id,
                    "card_id": "T-1",
                    "planner_chat_id": planner_id
                }
            }))
            .unwrap(),
        )
        .await
        .unwrap();
        tokio::fs::create_dir_all(dir.path().join(".refact").join("tasks").join(task_id))
            .await
            .unwrap();
        let meta = serde_json::from_value(json!({
            "id": task_id, "name": "Legacy freeze", "status": "active",
            "created_at": "2024-01-01T00:00:00Z", "updated_at": "2024-01-01T00:00:00Z"
        }))
        .unwrap();
        crate::tasks::storage::save_task_meta(gcx.clone(), task_id, &meta)
            .await
            .unwrap();
        let board = serde_json::from_value(json!({
            "owner_chat_id": planner_id,
            "cards": [{"id": "T-1", "title": "Legacy freeze", "column": "doing",
                "assignee": agent_id, "agent_chat_id": chat_id,
                "created_at": "2024-01-01T00:00:00Z"}]
        }))
        .unwrap();
        crate::tasks::storage::save_board(gcx, task_id, &board)
            .await
            .unwrap();
        crate::tasks::admission::reserve(
            &app,
            chat_id,
            &crate::coordination::roots::project_identity(dir.path()),
            planner_id,
            0,
        )
        .await
        .unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            crate::tasks::admission::wait_for_permit(chat_id),
        )
        .await
        .unwrap()
        .unwrap();
        let original = fs::read(&task_path).await.unwrap();
        let session_arc = crate::chat::get_or_create_session_with_trajectory(
            app.clone(),
            &app.chat.sessions,
            chat_id,
        )
        .await
        .unwrap();
        assert!(
            crate::chat::session_runtime::board_execution(&app, &session_arc)
                .await
                .unwrap()
                .is_some()
        );
        {
            let session = session_arc.lock().await;
            let prefix = session.thread.frozen_request_prefix.as_ref().unwrap();
            assert_eq!(prefix.system_prompt.as_deref(), Some("task system"));
            assert!(prefix.tools_canonical.is_none());
        }

        let generic_path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        wait_live_writer_for_test(&app, &session_arc).await;
        assert!(!tokio::fs::try_exists(generic_path).await.unwrap());
        assert_eq!(fs::read(&task_path).await.unwrap(), original);
        crate::tasks::admission::end(chat_id).await;
    }

    #[tokio::test]
    async fn trajectory_persistence_preserves_ui_only_messages() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let mut session = ChatSession::new("ui-only-roundtrip".to_string());
        session.created_at = "2024-01-01T00:00:00Z".to_string();
        session.add_message(ChatMessage::new("user".to_string(), "hello".to_string()));
        session.add_message(make_ui_only_error_message("context_length_exceeded"));

        let snapshot = trajectory_snapshot_from_session(&session);
        save_trajectory_snapshot(gcx.clone(), snapshot)
            .await
            .unwrap();

        let loaded = load_trajectory_for_chat(gcx, "ui-only-roundtrip")
            .await
            .unwrap();
        assert_eq!(loaded.messages.len(), 2);
        assert_eq!(loaded.messages[0].role, "user");
        assert_eq!(loaded.messages[1].role, "error");
        assert!(is_ui_only_message(&loaded.messages[1]));
    }

    #[tokio::test]
    async fn loading_inflight_recovery_does_not_synthesize_error_messages() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        for state in ["waiting", "attempting"] {
            let chat_id = format!("recovery-load-{state}");
            let mut session = ChatSession::new(chat_id.clone());
            session.created_at = "2024-01-01T00:00:00Z".to_string();
            session.add_message(ChatMessage::new("user".into(), "hello".into()));
            session.runtime.recovery = Some(
                serde_json::from_value(json!({
                    "operation_id": "operation", "run_id": "run", "revision": 1,
                    "state": state, "policy": refact_core::recovery::RecoveryPolicy::default(),
                    "policy_source": "thread", "manual": false, "retries_used": 0,
                    "latest_error": {"category": "Timeout", "title": "Timed out",
                        "explanation": "Provider timed out", "suggested_action": "Retry",
                        "is_retryable": true, "raw_error": "previous timeout"},
                    "next_retry_at_ms": 123, "deadline_at_ms": 456,
                    "terminal_reason": null, "attempts": []
                }))
                .unwrap(),
            );
            let expected = serde_json::to_value(&session.messages).unwrap();
            save_trajectory_snapshot(gcx.clone(), trajectory_snapshot_from_session(&session))
                .await
                .unwrap();
            let loaded = load_trajectory_for_chat(gcx.clone(), &chat_id)
                .await
                .unwrap();
            assert_eq!(serde_json::to_value(&loaded.messages).unwrap(), expected);
            let recovery = loaded.recovery.unwrap();
            assert_eq!(
                recovery.state,
                refact_core::recovery::RecoveryState::NeedsAction
            );
            assert_eq!(recovery.revision, 2);
            assert_eq!(recovery.terminal_reason.as_deref(), Some("interrupted"));
            assert!(recovery.next_retry_at_ms.is_none());
        }
    }

    #[tokio::test]
    async fn loading_releases_a_failed_recovery_the_conversation_moved_past() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        for continued in [false, true] {
            let chat_id = format!("recovery-superseded-{continued}");
            let mut session = ChatSession::new(chat_id.clone());
            session.created_at = "2024-01-01T00:00:00Z".to_string();
            session.add_message(ChatMessage::new("user".into(), "hello".into()));
            session.update_recovery(Some(
                serde_json::from_value(json!({
                    "operation_id": "operation", "run_id": "run", "revision": 1,
                    "state": "needs_action", "policy": refact_core::recovery::RecoveryPolicy::default(),
                    "policy_source": "global", "manual": false, "retries_used": 0,
                    "latest_error": {"category": "Unknown", "title": "Unknown error",
                        "explanation": "No known pattern", "suggested_action": "none",
                        "is_retryable": false, "raw_error": "tool call left unanswered"},
                    "next_retry_at_ms": null, "deadline_at_ms": 456,
                    "terminal_reason": null, "attempts": []
                }))
                .unwrap(),
            ));
            if continued {
                session.add_message(ChatMessage::new("assistant".into(), "kept working".into()));
            }
            save_trajectory_snapshot(gcx.clone(), trajectory_snapshot_from_session(&session))
                .await
                .unwrap();
            let loaded = load_trajectory_for_chat(gcx.clone(), &chat_id)
                .await
                .unwrap();
            let error = loaded.messages.iter().find(|m| m.role == "error").unwrap();
            assert_eq!(error.extra["recovery_operation_id"], "operation");
            assert_eq!(error.extra["recovery_record"]["state"], "needs_action");
            assert_eq!(
                loaded.recovery.is_none(),
                continued,
                "continued: {continued}"
            );
        }
    }

    #[tokio::test]
    async fn cache_guard_snapshot_is_runtime_only_and_not_persisted() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let raw_request_marker = "raw-cache-guard-request-body-marker";
        let mut session = ChatSession::new("cache-guard-runtime-only".to_string());
        session.created_at = "2024-01-01T00:00:00Z".to_string();
        session.cache_guard_snapshot = Some(json!({
            "messages": [{"role": "user", "content": raw_request_marker}],
            "provider_specific_fields": {"semantic": "value"}
        }));
        session.add_message(ChatMessage::new("user".to_string(), "visible".to_string()));

        let snapshot = trajectory_snapshot_from_session(&session);
        let snapshot_messages_json = serde_json::to_string(&snapshot.messages).unwrap();
        assert!(!snapshot_messages_json.contains(raw_request_marker));

        save_trajectory_snapshot(gcx.clone(), snapshot)
            .await
            .unwrap();

        let path = nested_trajectory_path(
            dir.path(),
            "cache-guard-runtime-only",
            "cache-guard-runtime-only",
        );
        let saved_json = tokio::fs::read_to_string(path).await.unwrap();
        assert!(!saved_json.contains("cache_guard_snapshot"));
        assert!(!saved_json.contains(raw_request_marker));
    }

    #[tokio::test]
    async fn reactive_compact_attempts_is_runtime_only_not_persisted() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let mut snapshot = test_snapshot(
            "reactive-attempts-roundtrip",
            "Reactive Attempts",
            vec![ChatMessage::new("user".to_string(), "visible".to_string())],
        );
        snapshot.reactive_compact_attempts = Some(2);
        save_trajectory_snapshot(gcx.clone(), snapshot)
            .await
            .unwrap();

        let traj_path = nested_trajectory_path(
            dir.path(),
            "reactive-attempts-roundtrip",
            "reactive-attempts-roundtrip",
        );
        let saved = tokio::fs::read_to_string(&traj_path).await.unwrap();
        assert!(!saved.contains("reactive_compact_attempts"));

        let mut raw: serde_json::Value = serde_json::from_str(&saved).unwrap();
        raw["reactive_compact_attempts"] = json!(99);
        tokio::fs::write(&traj_path, serde_json::to_string(&raw).unwrap())
            .await
            .unwrap();

        let loaded = load_trajectory_for_chat(gcx, "reactive-attempts-roundtrip")
            .await
            .unwrap();
        assert_eq!(loaded.thread.reactive_compact_attempts, None);
    }

    #[tokio::test]
    async fn pending_deliveries_save_load_preserves_identity_and_clears_delivered() {
        use refact_core::chat_types::{PendingDelivery, PushMode};
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let mut session = ChatSession::new("pending-roundtrip".into());
        session.created_at = "2024-01-01T00:00:00Z".into();
        let mut delivery = PendingDelivery::with_id(
            "stable-id",
            vec![ChatMessage::new("user".into(), "queued".into())],
            PushMode::WhenIdle,
            "test",
            true,
        );
        delivery.enqueued_at_ms = 42;
        session.pending_deliveries.push_back(delivery.clone());
        assert!(!session_is_stale_refresh_candidate(&session, true));
        save_trajectory_snapshot(gcx.clone(), trajectory_snapshot_from_session(&session))
            .await
            .unwrap();
        let loaded = load_trajectory_for_chat(gcx.clone(), "pending-roundtrip")
            .await
            .unwrap();
        assert_eq!(loaded.pending_deliveries, vec![delivery.clone()]);
        let mut restored = ChatSession::new("pending-roundtrip".into());
        restored.restore_pending_deliveries(loaded.pending_deliveries);
        let restored_delivery = restored.pending_deliveries_for_snapshot();
        assert_eq!(restored_delivery.len(), 1);
        assert_eq!(restored_delivery[0].id, delivery.id);
        assert_eq!(restored_delivery[0].enqueued_at_ms, delivery.enqueued_at_ms);
        assert!(restored_delivery[0].expires_at_ms.is_some());
        restored.pending_deliveries.clear();
        restored.messages = delivery.stamp_messages();
        restored.restore_pending_deliveries(vec![delivery]);
        assert!(restored.pending_deliveries.is_empty());
        save_trajectory_snapshot(gcx.clone(), trajectory_snapshot_from_session(&restored))
            .await
            .unwrap();
        assert!(load_trajectory_for_chat(gcx, "pending-roundtrip")
            .await
            .unwrap()
            .pending_deliveries
            .is_empty());
    }

    #[tokio::test]
    async fn legacy_pending_delivery_without_expiry_survives_restore_unexpired() {
        use refact_core::chat_types::{DeliveryStatus, PushMode};
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _) = make_app_with_workspace(dir.path()).await;
        let chat_id = "legacy-pending-no-expiry";
        let path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(chat_id)
            .join(format!("{chat_id}.json"));
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(
            &path,
            serde_json::to_string_pretty(&json!({
                "id": chat_id,
                "title": "Legacy",
                "messages": [],
                "pending_deliveries": [{
                    "id": "legacy-pending",
                    "messages": [
                        serde_json::to_value(ChatMessage::new(
                            "user".to_string(),
                            "queued".to_string(),
                        ))
                        .unwrap()
                    ],
                    "push": "when_idle",
                    "source": "planner",
                    "wake": true,
                    "supersede_key": "agent_steer:T-1"
                }]
            }))
            .unwrap(),
        )
        .await
        .unwrap();

        let loaded = load_trajectory_for_chat(gcx, chat_id).await.unwrap();
        assert_eq!(loaded.pending_deliveries.len(), 1);
        assert_eq!(loaded.pending_deliveries[0].enqueued_at_ms, 0);
        assert!(loaded.pending_deliveries[0].expires_at_ms.is_none());

        let mut restored = ChatSession::new(chat_id.to_string());
        restored.restore_pending_deliveries(loaded.pending_deliveries);

        assert_eq!(
            restored.delivery_status("legacy-pending"),
            DeliveryStatus::Pending,
            "a record written before ttl existed must not be read as expired at epoch zero"
        );
        let pending = restored.pending_deliveries_for_snapshot();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].push, PushMode::WhenIdle);
        assert_eq!(pending[0].supersede_key.as_deref(), Some("agent_steer:T-1"));
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        assert!(pending[0].expires_at_ms.is_some());
        assert!(!pending[0].is_expired_at(now));
    }

    #[test]
    fn trajectory_save_uses_unique_tmp() {
        let file_path = PathBuf::from("chat.json");
        let first = unique_trajectory_tmp_path(&file_path);
        let second = unique_trajectory_tmp_path(&file_path);

        assert_ne!(first, second);
        assert_eq!(
            first
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap()
                .len(),
            22
        );
        assert!(first
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap()
            .starts_with("chat.json.tmp."));
        assert!(second
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap()
            .starts_with("chat.json.tmp."));
    }

    fn assert_atomic_write_entries(dir: &Path, destination: &Path, staging: Option<&Path>) {
        let actual: std::collections::BTreeSet<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        let mut expected = std::collections::BTreeSet::from([
            destination.to_owned(),
            destination.with_extension("trajectory.lock"),
        ]);
        expected.extend(staging.map(Path::to_owned));
        assert_eq!(actual, expected);
    }

    #[tokio::test]
    async fn atomic_write_file_preserves_nonempty_destination_directory() {
        let dir = tempfile::tempdir().unwrap();
        let dest_path = dir.path().join("summary.json");
        let child_path = dest_path.join("retained.txt");
        fs::create_dir(&dest_path).await.unwrap();
        fs::write(&child_path, "retained directory contents")
            .await
            .unwrap();
        let tmp_path = unique_trajectory_tmp_path(&dest_path);
        fs::write(&tmp_path, "replacement").await.unwrap();

        let error = atomic_write_file(&tmp_path, &dest_path).await.unwrap_err();

        #[cfg(windows)]
        assert_eq!(
            error,
            format!("Destination is not a regular file: {}", dest_path.display())
        );
        #[cfg(not(windows))]
        assert!(error.contains("directory"), "{error}");
        assert!(dest_path.is_dir());
        assert_eq!(
            fs::read_to_string(&child_path).await.unwrap(),
            "retained directory contents"
        );
        assert_eq!(fs::read_to_string(&tmp_path).await.unwrap(), "replacement");
        assert_atomic_write_entries(dir.path(), &dest_path, Some(&tmp_path));

        atomic_write_json_with_tmp_path(
            &dest_path,
            &tmp_path,
            Ok("replacement json".to_string()),
            None,
            None,
        )
        .await
        .unwrap_err();

        assert!(dest_path.is_dir());
        assert_eq!(
            fs::read_to_string(&child_path).await.unwrap(),
            "retained directory contents"
        );
        assert!(!tmp_path.exists());
        assert_atomic_write_entries(dir.path(), &dest_path, None);
    }

    #[tokio::test]
    async fn atomic_write_file_replaces_regular_destination() {
        let dir = tempfile::tempdir().unwrap();
        let dest_path = dir.path().join("summary.json");
        let tmp_path = unique_trajectory_tmp_path(&dest_path);
        fs::write(&dest_path, "previous").await.unwrap();
        fs::write(&tmp_path, "replacement").await.unwrap();

        atomic_write_file(&tmp_path, &dest_path).await.unwrap();

        assert_eq!(fs::read_to_string(&dest_path).await.unwrap(), "replacement");
        assert!(!tmp_path.exists());
        assert_atomic_write_entries(dir.path(), &dest_path, None);
    }

    #[tokio::test]
    async fn atomic_write_file_creates_missing_destination() {
        let dir = tempfile::tempdir().unwrap();
        let dest_path = dir.path().join("summary.json");
        let tmp_path = unique_trajectory_tmp_path(&dest_path);
        fs::write(&tmp_path, "new file").await.unwrap();

        atomic_write_file(&tmp_path, &dest_path).await.unwrap();

        assert_eq!(fs::read_to_string(&dest_path).await.unwrap(), "new file");
        assert!(!tmp_path.exists());
        assert_atomic_write_entries(dir.path(), &dest_path, None);
    }

    #[tokio::test]
    async fn atomic_write_file_preserves_destination_when_source_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let dest_path = dir.path().join("summary.json");
        let tmp_path = unique_trajectory_tmp_path(&dest_path);
        fs::write(&dest_path, "previous").await.unwrap();

        let error = atomic_write_file(&tmp_path, &dest_path).await.unwrap_err();

        assert!(
            error.to_ascii_lowercase().contains("not find")
                || error.to_ascii_lowercase().contains("no such file"),
            "{error}"
        );
        assert_eq!(fs::read_to_string(&dest_path).await.unwrap(), "previous");
        assert!(!tmp_path.exists());
        assert_atomic_write_entries(dir.path(), &dest_path, None);
    }

    #[tokio::test]
    async fn a_trajectory_published_after_it_was_observed_absent_is_not_refused() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("trajectories").join("chat");
        std::fs::create_dir_all(&root).unwrap();
        let root_canonical = std::fs::canonicalize(&root).unwrap();
        let child = root.join("chat.json");
        let observed = std::fs::symlink_metadata(&child);
        assert_eq!(
            observed.as_ref().unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
        // A cooperating writer publishes the trajectory before the observation is judged.
        std::fs::write(&child, "{}").unwrap();
        assert_eq!(
            observed_child_path_under_root(&root_canonical, &root, &child, observed)
                .await
                .unwrap(),
            child
        );

        std::fs::remove_file(&child).unwrap();
        std::fs::create_dir(&child).unwrap();
        let error = canonical_child_path_under_root(&root, &child)
            .await
            .unwrap_err();
        assert!(error.contains("Child is not a real file"), "{error}");
    }

    #[tokio::test]
    async fn trajectory_save_cleans_up_on_error() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("chat.json");
        let tmp_path = unique_trajectory_tmp_path(&file_path);
        tokio::fs::write(&tmp_path, "stale").await.unwrap();

        let err = atomic_write_json_with_tmp_path(
            &file_path,
            &tmp_path,
            Err("Failed to serialize trajectory: injected".to_string()),
            Some("Failed to write trajectory"),
            None,
        )
        .await
        .unwrap_err();

        assert_eq!(err, "Failed to serialize trajectory: injected");
        assert!(!tmp_path.exists());
        let leftovers = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .map(|name| name.contains(".tmp"))
                    .unwrap_or(false)
            })
            .count();
        assert_eq!(leftovers, 0);
    }

    async fn engine_write_trajectory_json(path: &Path, value: &serde_json::Value) {
        let tmp_path = unique_trajectory_tmp_path(path);
        let write_result = write_pretty_json_to_tmp_file(&tmp_path, value);
        atomic_finish_trajectory_write(
            path,
            &tmp_path,
            write_result,
            Some(TrajectorySourceIdentity::Normal),
            false,
        )
        .await
        .unwrap();
    }

    async fn insert_idle_session_for_trajectory(
        app: &AppState,
        chat_id: &str,
        title: &str,
    ) -> Arc<AMutex<ChatSession>> {
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        {
            let mut session = session_arc.lock().await;
            session.thread.title = title.to_string();
            session
                .messages
                .push(ChatMessage::new("user".to_string(), "before".to_string()));
            session.trajectory_dirty = false;
        }
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc.clone());
        session_arc
    }

    #[serial(trajectory_perf, runtime_settings)]
    #[tokio::test]
    async fn self_write_fingerprint_computed_without_reading_file_back() {
        crate::runtime_settings::reset_for_test();
        clear_all_trajectory_self_writes();
        let dir = tempfile::tempdir().unwrap();
        let path = canonical_trajectory_write_path(&dir.path().join("no-read-back.json"))
            .await
            .unwrap();
        let on_disk = "{\"id\":\"on-disk-bytes\"}";
        let in_memory = "{\"id\":\"in-memory-buf\"}";
        assert_eq!(on_disk.len(), in_memory.len());
        let reads = count_test_trajectory_self_write_reads(&path);

        let handle = register_trajectory_self_write(
            &path,
            TrajectorySourceIdentity::Normal,
            in_memory.len() as u64,
            md5::compute(in_memory).0,
        )
        .await
        .unwrap();
        fs::write(&path, on_disk).await.unwrap();
        complete_trajectory_self_write(Some(handle)).await;

        assert_eq!(reads.load(Ordering::Relaxed), 0);
        let fingerprint = {
            let registry = trajectory_self_writes()
                .lock()
                .expect("trajectory self-write registry poisoned");
            registry
                .get(&(path.clone(), TrajectorySourceIdentity::Normal))
                .and_then(|records| records.front())
                .and_then(|record| record.fingerprint.clone())
                .unwrap()
        };
        assert_eq!(fingerprint.content_hash, md5::compute(in_memory).0);
        assert_ne!(fingerprint.content_hash, md5::compute(on_disk).0);

        assert!(!consume_trajectory_self_write(&path, &TrajectorySourceIdentity::Normal).await);
        assert_eq!(reads.load(Ordering::Relaxed), 1);
        clear_all_trajectory_self_writes();
    }

    /// Several self-write candidates for one file share one read and one digest, computed on the
    /// blocking pool rather than on the watcher's async thread.
    #[serial(trajectory_perf, runtime_settings)]
    #[tokio::test]
    async fn self_write_candidates_share_one_digest_off_the_async_thread() {
        crate::runtime_settings::reset_for_test();
        clear_all_trajectory_self_writes();
        let dir = tempfile::tempdir().unwrap();
        let path = canonical_trajectory_write_path(&dir.path().join("shared-digest.json"))
            .await
            .unwrap();
        let on_disk = "{\"id\":\"on-disk-bytes\"}";
        let other = "{\"id\":\"other-write-1\"}";
        assert_eq!(on_disk.len(), other.len());
        let reads = count_test_trajectory_self_write_reads(&path);
        fs::write(&path, on_disk).await.unwrap();
        // Both complete against the same file metadata, so both are candidates for its event.
        for content in [other, on_disk] {
            let handle = register_trajectory_self_write(
                &path,
                TrajectorySourceIdentity::Normal,
                content.len() as u64,
                md5::compute(content).0,
            )
            .await
            .unwrap();
            complete_trajectory_self_write(Some(handle)).await;
        }
        assert!(consume_trajectory_self_write(&path, &TrajectorySourceIdentity::Normal).await);
        let reads = reads.load(Ordering::Relaxed);
        let threads = hash_threads_for_test("fingerprint", &path);
        let async_thread = std::thread::current().id();
        assert!(
            reads == 1 && threads.len() == 1 && threads[0] != async_thread,
            "want one read and one digest off the async thread {async_thread:?}; got {reads} \
             reads and digests on {threads:?}"
        );
        clear_all_trajectory_self_writes();
    }

    /// The index refresh (the non-Unix commit path and the watcher's fallback) hashes the
    /// trajectory on the blocking pool.
    #[tokio::test]
    async fn index_refresh_hashes_the_trajectory_off_the_async_thread() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "refresh-hash-thread";
        let path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        write_trajectory_file_with_user_message(&path, chat_id, "Refresh", "hello").await;
        refresh_trajectory_index_entry_for_path(gcx, &path, None)
            .await
            .unwrap();
        let threads = hash_threads_for_test("index refresh", &path);
        let async_thread = std::thread::current().id();
        assert!(
            threads.len() == 1 && threads[0] != async_thread,
            "want one hash off the async thread {async_thread:?}; got hashes on {threads:?}"
        );
    }

    #[serial(trajectory_perf, runtime_settings)]
    #[tokio::test]
    async fn self_write_is_suppressed() {
        crate::runtime_settings::reset_for_test();
        clear_all_trajectory_self_writes();
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "self-write-suppressed";
        let path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        write_trajectory_file_with_user_message(&path, chat_id, "Before Self Write", "before")
            .await;
        let session_arc =
            insert_idle_session_for_trajectory(&app, chat_id, "Before Self Write").await;
        let mut trajectory_events = app.chat.trajectory_events_tx.subscribe();

        let mut value: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(&path).await.unwrap()).unwrap();
        value["title"] = json!("Written By The Engine");
        engine_write_trajectory_json(&path, &value).await;

        process_trajectory_watcher_change(
            gcx,
            chat_id.to_string(),
            false,
            TrajectorySourceIdentity::Normal,
            path,
        )
        .await;

        let session = session_arc.lock().await;
        assert_eq!(session.thread.title, "Before Self Write");
        assert_eq!(session.external_reload_pending, None);
        drop(session);
        assert!(trajectory_events.try_recv().is_err());
        clear_all_trajectory_self_writes();
    }

    #[serial(trajectory_perf, runtime_settings)]
    #[tokio::test]
    async fn external_edit_is_not_suppressed() {
        crate::runtime_settings::reset_for_test();
        clear_all_trajectory_self_writes();
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "external-edit-detected";
        let path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        write_trajectory_file_with_user_message(&path, chat_id, "Before Self Write", "before")
            .await;
        let session_arc =
            insert_idle_session_for_trajectory(&app, chat_id, "Before Self Write").await;
        let mut trajectory_events = app.chat.trajectory_events_tx.subscribe();

        let mut value: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(&path).await.unwrap()).unwrap();
        value["title"] = json!("Written By The Engine");
        engine_write_trajectory_json(&path, &value).await;
        value["title"] = json!("Edited Outside The Engine");
        tokio::fs::write(&path, serde_json::to_string(&value).unwrap())
            .await
            .unwrap();

        process_trajectory_watcher_change(
            gcx,
            chat_id.to_string(),
            false,
            TrajectorySourceIdentity::Normal,
            path,
        )
        .await;

        let session = session_arc.lock().await;
        assert_eq!(session.thread.title, "Edited Outside The Engine");
        drop(session);
        assert_eq!(trajectory_events.try_recv().unwrap().id, chat_id);
        clear_all_trajectory_self_writes();
    }

    #[serial(trajectory_perf)]
    #[tokio::test]
    async fn trajectory_watcher_self_write_consumes_exact_fingerprint_once() {
        clear_all_trajectory_self_writes();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("self-write.json");
        let content = "{\"id\":\"self-write\"}";
        let handle = register_trajectory_self_write(
            &path,
            TrajectorySourceIdentity::Normal,
            content.len() as u64,
            md5::compute(content).0,
        )
        .await
        .unwrap();
        fs::write(&path, content).await.unwrap();
        complete_trajectory_self_write(Some(handle)).await;

        assert!(consume_trajectory_self_write(&path, &TrajectorySourceIdentity::Normal).await);
        assert!(!consume_trajectory_self_write(&path, &TrajectorySourceIdentity::Normal).await);
        clear_all_trajectory_self_writes();
    }

    #[serial(trajectory_perf)]
    #[tokio::test]
    async fn trajectory_watcher_self_write_respects_source_and_expires_records() {
        clear_all_trajectory_self_writes();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("same-id.json");
        let normal = TrajectorySourceIdentity::Normal;
        let task = TrajectorySourceIdentity::task(
            "task-source".to_string(),
            "agents".to_string(),
            Some("agent-source".to_string()),
            None,
            None,
        );
        let content = "{\"id\":\"same-id\"}";
        let handle = register_trajectory_self_write(
            &path,
            normal.clone(),
            content.len() as u64,
            md5::compute(content).0,
        )
        .await
        .unwrap();
        fs::write(&path, content).await.unwrap();
        complete_trajectory_self_write(Some(handle)).await;

        assert!(!consume_trajectory_self_write(&path, &task).await);
        {
            let mut registry = trajectory_self_writes()
                .lock()
                .expect("trajectory self-write registry poisoned");
            for records in registry.values_mut() {
                for record in records {
                    record.created_at = Instant::now() - TRAJECTORY_SELF_WRITE_TTL;
                }
            }
        }
        assert!(!consume_trajectory_self_write(&path, &normal).await);
        clear_all_trajectory_self_writes();
    }

    #[serial(trajectory_perf)]
    #[tokio::test]
    async fn trajectory_watcher_self_write_consumes_remove_after_atomic_replacement() {
        clear_all_trajectory_self_writes();
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "self-write-remove";
        let path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        write_trajectory_file_with_user_message(&path, chat_id, "Before Self Write", "before")
            .await;
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        {
            let mut session = session_arc.lock().await;
            session.thread.title = "Before Self Write".to_string();
            session
                .messages
                .push(ChatMessage::new("user".to_string(), "before".to_string()));
            session.trajectory_dirty = false;
        }
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc.clone());

        let content = tokio::fs::read_to_string(&path).await.unwrap();
        let tmp_path = unique_trajectory_tmp_path(&path);
        atomic_write_json_with_tmp_path(
            &path,
            &tmp_path,
            Ok(content),
            Some("Failed to write trajectory"),
            Some(TrajectorySourceIdentity::Normal),
        )
        .await
        .unwrap();
        process_trajectory_watcher_change(
            gcx,
            chat_id.to_string(),
            true,
            TrajectorySourceIdentity::Normal,
            path,
        )
        .await;

        let session = session_arc.lock().await;
        assert_eq!(session.thread.title, "Before Self Write");
        assert_eq!(session.messages.len(), 1);
        assert_eq!(session.external_reload_pending, None);
        drop(session);
        clear_all_trajectory_self_writes();
    }

    #[serial(trajectory_perf, runtime_settings)]
    #[tokio::test]
    async fn trajectory_watcher_self_write_disable_restores_external_reload_path() {
        crate::runtime_settings::reset_for_test();
        clear_all_trajectory_self_writes();
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "self-write-disabled";
        let path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        write_trajectory_file_with_user_message(&path, chat_id, "Before Self Write", "before")
            .await;
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        {
            let mut session = session_arc.lock().await;
            session.thread.title = "Before Self Write".to_string();
            session
                .messages
                .push(ChatMessage::new("user".to_string(), "before".to_string()));
            session.trajectory_dirty = false;
        }
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc.clone());
        let mut trajectory_events = app.chat.trajectory_events_tx.subscribe();

        let mut disabled = crate::runtime_settings::TrajectoryRuntimeSettings::default();
        disabled.trajectory_watcher_self_write_enabled = false;
        crate::runtime_settings::install_live(&disabled);
        assert!(!trajectory_watcher_self_write_rollout_enabled());

        let content = tokio::fs::read_to_string(&path).await.unwrap();
        let tmp_path = unique_trajectory_tmp_path(&path);
        atomic_write_json_with_tmp_path(
            &path,
            &tmp_path,
            Ok(content),
            Some("Failed to write trajectory"),
            Some(TrajectorySourceIdentity::Normal),
        )
        .await
        .unwrap();
        process_trajectory_watcher_change(
            gcx,
            chat_id.to_string(),
            true,
            TrajectorySourceIdentity::Normal,
            path,
        )
        .await;

        assert_eq!(trajectory_events.try_recv().unwrap().id, chat_id);
        crate::runtime_settings::reset_for_test();
        clear_all_trajectory_self_writes();
    }

    #[serial(trajectory_perf)]
    #[tokio::test]
    async fn trajectory_watcher_self_write_cleanup_keeps_other_watcher_scope() {
        clear_all_trajectory_self_writes();
        let dir = tempfile::tempdir().unwrap();
        let first_root = dir.path().join("first");
        let second_root = dir.path().join("second");
        tokio::fs::create_dir_all(&first_root).await.unwrap();
        tokio::fs::create_dir_all(&second_root).await.unwrap();
        let first_path = first_root.join("first.json");
        let second_path = second_root.join("second.json");
        let first_handle = register_trajectory_self_write(
            &first_path,
            TrajectorySourceIdentity::Normal,
            "{\"id\":\"first\"}".len() as u64,
            md5::compute("{\"id\":\"first\"}").0,
        )
        .await
        .unwrap();
        let second_handle = register_trajectory_self_write(
            &second_path,
            TrajectorySourceIdentity::Normal,
            "{\"id\":\"second\"}".len() as u64,
            md5::compute("{\"id\":\"second\"}").0,
        )
        .await
        .unwrap();
        tokio::fs::write(&first_path, "{\"id\":\"first\"}")
            .await
            .unwrap();
        tokio::fs::write(&second_path, "{\"id\":\"second\"}")
            .await
            .unwrap();
        complete_trajectory_self_write(Some(first_handle)).await;
        complete_trajectory_self_write(Some(second_handle)).await;

        clear_trajectory_self_writes(&[dunce::simplified(
            &tokio::fs::canonicalize(&first_root).await.unwrap(),
        )
        .to_path_buf()]);

        assert!(
            !consume_trajectory_self_write(&first_path, &TrajectorySourceIdentity::Normal).await
        );
        assert!(
            consume_trajectory_self_write(&second_path, &TrajectorySourceIdentity::Normal).await
        );
        clear_all_trajectory_self_writes();
    }

    #[test]
    fn trajectory_watcher_ignores_atomic_temporary_files() {
        let dir = tempfile::tempdir().unwrap();
        let task_root = dir.path().join(".refact").join("tasks");
        std::fs::create_dir_all(&task_root).unwrap();
        let temporary = task_root
            .join("task-1")
            .join("trajectories")
            .join("agents")
            .join("agent-1")
            .join("chat.json.tmp.abc123");

        assert!(is_trajectory_temporary_file(&temporary));
        assert!(trajectory_watcher_message_for_path(temporary, false, &[task_root]).is_none());
    }

    #[tokio::test]
    async fn trajectory_worktree_unregistered_top_level_metadata_is_stripped() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("repo");
        let cache = dir.path().join("cache");
        std::fs::create_dir_all(&source).unwrap();
        init_repo(&source);
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            cache.clone(),
            crate::test_tmp::scratch_dir("cfg"),
        )
        .await;
        {
            *gcx.documents_state.workspace_folders.lock().unwrap() = vec![source.clone()];
        }
        let app = AppState::from_gcx(gcx.clone()).await;
        let traj_dir = source.join(".refact").join("trajectories");
        tokio::fs::create_dir_all(&traj_dir).await.unwrap();
        let untrusted = json!({
            "id": "untrusted-wt-chat",
            "title": "Untrusted",
            "model": "m",
            "mode": "agent",
            "tool_use": "agent",
            "messages": [],
            "created_at": "2024-01-01T00:00:00Z",
            "updated_at": "2024-01-01T00:00:00Z",
            "include_project_info": true,
            "checkpoints_enabled": true,
            "worktree": {
                "id": "wt-evil",
                "kind": "chat",
                "root": dir.path().join("evil").to_string_lossy().to_string(),
                "source_workspace_root": source.to_string_lossy().to_string(),
                "repo_root": source.to_string_lossy().to_string(),
                "enforce": true
            }
        });
        tokio::fs::write(
            traj_dir.join("untrusted-wt-chat.json"),
            serde_json::to_string(&untrusted).unwrap(),
        )
        .await
        .unwrap();

        let loaded = load_trajectory_for_chat(gcx.clone(), "untrusted-wt-chat")
            .await
            .unwrap();
        assert!(loaded.thread.worktree.is_none());
        let listed = list_all_trajectories_meta(app, false).await.unwrap();
        let listed_worktree = listed
            .iter()
            .find(|item| item.id == "untrusted-wt-chat")
            .and_then(|item| item.worktree.clone());
        assert!(listed_worktree.is_none());
    }

    #[tokio::test]
    async fn trajectory_worktree_legacy_task_agent_hydrates_from_board_mirror() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("repo");
        let cache = dir.path().join("cache");
        std::fs::create_dir_all(&source).unwrap();
        init_repo(&source);
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            cache.clone(),
            crate::test_tmp::scratch_dir("cfg"),
        )
        .await;
        {
            *gcx.documents_state.workspace_folders.lock().unwrap() = vec![source.clone()];
        }
        let _app = AppState::from_gcx(gcx.clone()).await;

        let task_id = "task-legacy";
        let agent_id = "agent-1";
        let card_id = "card-1";
        let chat_id = "legacy-agent-chat";
        let task_dir = source.join(".refact").join("tasks").join(task_id);
        tokio::fs::create_dir_all(task_dir.join("trajectories").join("agents").join(agent_id))
            .await
            .unwrap();
        let meta = crate::tasks::types::TaskMeta {
            schema_version: 1,
            id: task_id.to_string(),
            name: "Task".to_string(),
            status: crate::tasks::types::TaskStatus::Active,
            created_at: "2024-01-01T00:00:00Z".to_string(),
            updated_at: "2024-01-01T00:00:00Z".to_string(),
            cards_total: 1,
            cards_done: 0,
            cards_failed: 0,
            agents_active: 1,
            base_branch: Some("main".to_string()),
            base_commit: Some("base123".to_string()),
            default_agent_model: None,
            is_name_generated: true,
            last_agents_summary_at: None,
            planner_session_state: None,
            created_by: None,
        };
        tokio::fs::write(
            task_dir.join("meta.yaml"),
            serde_yaml::to_string(&meta).unwrap(),
        )
        .await
        .unwrap();
        let project_hash = crate::worktrees::service::project_hash_for_path(
            &dunce::simplified(&source.canonicalize().unwrap()).to_path_buf(),
        );
        let worktree_cache_dir = cache.join("worktrees").join(&project_hash);
        std::fs::create_dir_all(&worktree_cache_dir).unwrap();
        let agent_worktree = worktree_cache_dir.join("agent-worktree");
        let agent_worktree_arg = agent_worktree.to_string_lossy().to_string();
        run_git(
            &source,
            &[
                "worktree",
                "add",
                "-b",
                "refact/task/card",
                &agent_worktree_arg,
                "main",
            ],
        );
        let board = crate::tasks::types::TaskBoard {
            schema_version: 1,
            rev: 1,
            columns: Vec::new(),
            cards: vec![crate::tasks::types::BoardCard {
                id: card_id.to_string(),
                title: "Card".to_string(),
                column: "doing".to_string(),
                priority: "P1".to_string(),
                depends_on: Vec::new(),
                instructions: String::new(),
                assignee: Some(agent_id.to_string()),
                agent_chat_id: Some(chat_id.to_string()),
                status_updates: Vec::new(),
                comments: vec![],
                final_report: None,
                final_report_structured: None,
                verifier_report: None,
                created_at: "2024-01-01T00:00:00Z".to_string(),
                started_at: None,
                last_heartbeat_at: None,
                paused_at: None,
                paused_by: None,
                completed_at: None,
                agent_branch: Some("refact/task/card".to_string()),
                agent_worktree: Some(agent_worktree.to_string_lossy().to_string()),
                agent_worktree_name: Some("wt-legacy".to_string()),
                base_branch: None,
                base_commit: None,
                ab_variants: None,
                team_members: vec![],
                target_files: Vec::new(),
                scope_guard_mode: Default::default(),
                attention: None,
                deliverable: None,
                verification: Vec::new(),
            }],
            ..Default::default()
        };
        tokio::fs::write(
            task_dir.join("board.yaml"),
            serde_yaml::to_string(&board).unwrap(),
        )
        .await
        .unwrap();
        let trajectory = json!({
            "id": chat_id,
            "title": "Legacy Agent",
            "model": "m",
            "mode": "task_agent",
            "tool_use": "agent",
            "messages": [],
            "created_at": "2024-01-01T00:00:00Z",
            "updated_at": "2024-01-01T00:00:00Z",
            "include_project_info": true,
            "checkpoints_enabled": true,
            "task_meta": {
                "task_id": task_id,
                "role": "agents",
                "agent_id": agent_id,
                "card_id": card_id
            }
        });
        tokio::fs::write(
            task_dir
                .join("trajectories")
                .join("agents")
                .join(agent_id)
                .join(format!("{}.json", chat_id)),
            serde_json::to_string(&trajectory).unwrap(),
        )
        .await
        .unwrap();

        let loaded = load_trajectory_for_chat(gcx, chat_id).await.unwrap();
        let worktree = loaded.thread.worktree.unwrap();
        assert_eq!(worktree.id, "wt-legacy");
        assert_eq!(worktree.kind, "task_agent");
        assert_eq!(worktree.root, agent_worktree);
        assert_eq!(worktree.branch.as_deref(), Some("refact/task/card"));
        assert_eq!(worktree.base_branch.as_deref(), Some("main"));
        assert_eq!(worktree.base_commit.as_deref(), Some("base123"));
        assert!(worktree.enforce);
    }

    #[serial(trajectory_perf)]
    #[tokio::test]
    async fn trajectory_path_handler_returns_400_for_invalid_id() {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let err = handle_v1_trajectory_path(State(app), AxumPath("../bad".to_string()))
            .await
            .unwrap_err();
        assert_eq!(err.status_code, StatusCode::BAD_REQUEST);
    }

    #[serial(trajectory_perf)]
    #[tokio::test]
    async fn trajectory_path_handler_returns_nested_normal_trajectory_path_for_active_session() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let root_chat_id = "path-normal-nested-root";
        let chat_id = "path-normal-nested-active";
        let path = nested_trajectory_path(dir.path(), root_chat_id, chat_id);
        write_trajectory_file(&path, chat_id, "Normal", "2024-01-01T00:00:00Z").await;

        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        session_arc.lock().await.thread.root_chat_id = Some(root_chat_id.to_string());
        gcx.chat_sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc);

        let response = handle_v1_trajectory_path(State(app), AxumPath(chat_id.to_string()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_same_path_str(payload["path"].as_str().unwrap(), &path);
    }

    #[serial(trajectory_perf)]
    #[tokio::test]
    async fn trajectory_path_handler_does_not_leak_other_source_for_active_buddy_session() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "path-collision-buddy";

        let normal_path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        write_trajectory_file(&normal_path, chat_id, "Normal", "2024-01-01T00:00:00Z").await;

        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        {
            let mut session = session_arc.lock().await;
            session.thread.mode = "buddy".to_string();
            session.thread.buddy_meta = Some(BuddyThreadMeta {
                is_buddy_chat: true,
                buddy_chat_kind: "investigation".to_string(),
                workflow_id: None,
                source_chat_id: None,
                source_project: None,
                source_created_at: None,
            });
        }
        gcx.chat_sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc);

        let err = handle_v1_trajectory_path(State(app), AxumPath(chat_id.to_string()))
            .await
            .unwrap_err();
        assert_eq!(err.status_code, StatusCode::NOT_FOUND);
        assert!(tokio::fs::try_exists(&normal_path).await.unwrap());
    }

    #[serial(trajectory_perf)]
    #[tokio::test]
    async fn trajectory_path_handler_returns_buddy_path_when_active_buddy_session_has_buddy_file() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "path-buddy-resolved";

        let normal_path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        write_trajectory_file(&normal_path, chat_id, "Normal", "2024-01-01T00:00:00Z").await;

        let buddy_path = dir
            .path()
            .join(".refact")
            .join("buddy")
            .join("chats")
            .join("conversations")
            .join(format!("{chat_id}.json"));
        write_buddy_conversation_file(&buddy_path, chat_id, "Buddy").await;

        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        {
            let mut session = session_arc.lock().await;
            session.thread.mode = "buddy".to_string();
            session.thread.buddy_meta = Some(BuddyThreadMeta {
                is_buddy_chat: true,
                buddy_chat_kind: "investigation".to_string(),
                workflow_id: None,
                source_chat_id: None,
                source_project: None,
                source_created_at: None,
            });
        }
        gcx.chat_sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc);

        let response = handle_v1_trajectory_path(State(app), AxumPath(chat_id.to_string()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let returned = payload["path"].as_str().unwrap();
        assert_same_path_str(returned, &buddy_path);
        assert_ne!(
            normalized_test_path(Path::new(returned)),
            normalized_test_path(&normal_path)
        );
    }
}
