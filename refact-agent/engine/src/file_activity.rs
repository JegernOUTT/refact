use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{RwLock as AsyncRwLock, OwnedRwLockReadGuard, OwnedRwLockWriteGuard};

tokio::task_local! {
    pub static TOOL_ACTOR: String;
}

pub fn current_actor() -> Option<String> {
    TOOL_ACTOR
        .try_with(Clone::clone)
        .ok()
        .filter(|actor| !actor.is_empty())
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WriteIntent {
    Create,
    Overwrite { authorized: bool },
    Contextual,
    Delete,
    Rename,
    Tree,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WriteKind {
    Created,
    Modified,
    Deleted,
    Renamed,
}

pub use refact_core::chat_types::ReadObservation;

#[derive(Clone, Debug, Serialize)]
pub struct WriteObservation {
    pub actor: Option<String>,
    pub key: String,
    pub path: String,
    pub alias: Option<String>,
    pub kind: WriteKind,
    pub tool: String,
    pub attributed: bool,
    pub bytes_after: Option<u64>,
    pub digest_after: Option<String>,
    pub at_ms: u64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Observations {
    pub reads: Vec<ReadObservation>,
    pub writes: Vec<WriteObservation>,
    pub reads_dropped: u64,
    pub writes_dropped: u64,
}

/// Where an actor's last-seen revision of a file came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewOrigin {
    /// A read whose content was actually delivered to the actor.
    Read,
    /// The bytes the actor's own committed write left behind.
    Write,
    /// The actor wrote the file through an editor and has not seen the result:
    /// the editor changed the text, or never confirmed the write.
    Unconfirmed,
}

/// The newest revision of one file that one actor is known to have seen.
///
/// This is the basis of the shared-workspace freshness rule: a tracked actor
/// that has seen a file may not overwrite, edit, delete or move it once the
/// bytes on disk differ from `digest`, until it reads the file again.
/// `digest` is `None` when the actor's own write deleted the file or its
/// result is unconfirmed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ActorView {
    pub actor: String,
    pub key: String,
    pub path: String,
    pub digest: Option<String>,
    pub origin: ViewOrigin,
    pub tool: String,
    pub at_ms: u64,
}

#[derive(Default)]
struct Registry {
    alias_to_key: HashMap<String, String>,
    key_to_alias: HashMap<String, String>,
    key_to_path: HashMap<String, String>,
    reads: Vec<ReadObservation>,
    writes: Vec<WriteObservation>,
    reads_dropped: u64,
    writes_dropped: u64,
    /// Last-seen revision per `(actor, file key)`, with an insertion sequence
    /// used to evict the oldest entries first.
    views: HashMap<(String, String), (u64, ActorView)>,
    view_sequence: u64,
    views_dropped: u64,
    /// Actors that lost at least one view to eviction, with the count. Such an
    /// actor cannot prove what it saw, so its unviewed writes fail closed.
    forgotten_actors: HashMap<String, u64>,
    /// Set once too many actors lost views to track them one by one.
    forgot_all_views: bool,
}

fn registry() -> &'static RwLock<Registry> {
    static SLOT: OnceLock<RwLock<Registry>> = OnceLock::new();
    SLOT.get_or_init(|| RwLock::new(Registry::default()))
}

static OBSERVATIONS_REVISION: AtomicU64 = AtomicU64::new(0);

pub fn observations_revision() -> u64 {
    OBSERVATIONS_REVISION.load(Ordering::Acquire)
}

fn read_registry<R>(f: impl FnOnce(&Registry) -> R) -> R {
    let guard = registry()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    f(&guard)
}

fn write_registry<R>(f: impl FnOnce(&mut Registry) -> R) -> R {
    let mut guard = registry()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    f(&mut guard)
}

pub fn settings() -> refact_work_core::CoordinationSettings {
    refact_work_core::coordination_settings()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn digest_of(content: &str) -> String {
    digest_bytes(content.as_bytes())
}

pub fn digest_bytes(content: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(content);
    let out = hasher.finalize();
    hex::encode(&out[..16])
}

pub fn short_digest(digest: &str) -> String {
    digest.chars().take(12).collect()
}

fn canonical_string(path: &Path) -> String {
    let resolved = crate::coordination::scope::canonical_candidate(path)
        .unwrap_or_else(|_| path.to_path_buf());
    resolved.to_string_lossy().to_string()
}

fn file_alias(path: &Path) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(md) = std::fs::metadata(path) {
            return Some(format!("id:{}:{}", md.dev(), md.ino()));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    None
}

/// Collapses every spelling and hard link of one physical file onto a single
/// stable key: the first canonical path observed for that file identity.
pub fn resolve_key(path: &Path) -> (String, Option<String>) {
    let canonical = canonical_string(path);
    let alias = file_alias(path);
    let Some(alias) = alias else {
        return (canonical, None);
    };
    write_registry(|reg| {
        if let Some(existing) = reg.alias_to_key.get(&alias).cloned() {
            if file_alias(Path::new(&existing)).as_ref() != Some(&alias) {
                reg.alias_to_key.remove(&alias);
            }
        }
        let cap = settings()
            .max_read_stamps
            .saturating_add(settings().max_write_records);
        if reg.alias_to_key.len() >= cap {
            let retained: std::collections::HashSet<_> = reg
                .reads
                .iter()
                .map(|read| read.key.clone())
                .chain(reg.writes.iter().map(|write| write.key.clone()))
                .chain(reg.views.values().map(|(_, view)| view.key.clone()))
                .collect();
            reg.alias_to_key.retain(|_, key| retained.contains(key));
            reg.key_to_alias.retain(|key, _| retained.contains(key));
            reg.key_to_path.retain(|key, _| retained.contains(key));
        }
        let key = match reg.alias_to_key.get(&alias) {
            Some(existing) => existing.clone(),
            None => {
                reg.alias_to_key.insert(alias.clone(), canonical.clone());
                canonical.clone()
            }
        };
        reg.key_to_alias.insert(key.clone(), alias.clone());
        reg.key_to_path.insert(key.clone(), canonical.clone());
        (key, Some(alias))
    })
}

fn current_state(path: &Path) -> Result<Option<(String, u64)>, String> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some((digest_bytes(&bytes), bytes.len() as u64))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("Failed to inspect {:?}: {}", path, e)),
    }
}
static FILE_FSYNCS: AtomicU64 = AtomicU64::new(0);
static DIR_FSYNCS: AtomicU64 = AtomicU64::new(0);
static DURABLE_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

const MAX_SYMLINK_HOPS: usize = 32;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct DurabilityCounters {
    pub file_fsyncs: u64,
    pub dir_fsyncs: u64,
}

/// Observable seam: every durable file and directory fsync is counted here, so
/// a test can assert the syscall actually happened instead of trusting a claim.
pub fn durability_counters() -> DurabilityCounters {
    DurabilityCounters {
        file_fsyncs: FILE_FSYNCS.load(Ordering::Relaxed),
        dir_fsyncs: DIR_FSYNCS.load(Ordering::Relaxed),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplaceMode {
    /// The file must not exist, so a racing creator still loses the create.
    CreateNew,
    /// Replace existing content, creating the file when it is absent.
    Replace,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplacementKind {
    Created,
    Renamed,
    InPlaceHardLinked,
}

/// Test-only record of which exact paths were fsynced, so a test can assert
/// the syscall happened for its own file and directory instead of watching a
/// global counter that every other parallel test also moves.
#[cfg(test)]
pub(crate) mod durable_observed {
    use std::path::Path;
    use std::sync::{Mutex, OnceLock};

    fn slot() -> &'static Mutex<(Vec<String>, Vec<String>)> {
        static SLOT: OnceLock<Mutex<(Vec<String>, Vec<String>)>> = OnceLock::new();
        SLOT.get_or_init(|| Mutex::new((Vec::new(), Vec::new())))
    }

    pub fn record_file(path: &Path) {
        slot()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .0
            .push(path.to_string_lossy().to_string());
    }

    pub fn record_dir(path: &Path) {
        slot()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .1
            .push(path.to_string_lossy().to_string());
    }

    pub fn file_fsyncs_under(prefix: &Path) -> usize {
        let prefix = prefix.to_string_lossy().to_string();
        let guard = slot()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .0
            .iter()
            .filter(|path| path.starts_with(&prefix))
            .count()
    }

    pub fn dir_fsyncs_for(dir: &Path) -> usize {
        let dir = dir.to_string_lossy().to_string();
        let guard = slot()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.1.iter().filter(|path| *path == &dir).count()
    }
}

/// Test-only crash simulation. It stops a replacement at exactly the two
/// points that matter — after the temp file is durable but before the rename,
/// and after the rename but before the directory fsync — optionally only for
/// paths matching a needle, so a multi-file apply can be failed at one file.
#[cfg(test)]
pub(crate) mod durable_fault {
    use std::path::Path;
    use std::sync::{Mutex, OnceLock};

    pub const AFTER_TEMP_WRITE: u8 = 1;
    pub const AFTER_RENAME: u8 = 2;

    type Fault = Option<(u8, String)>;

    fn slot() -> &'static Mutex<Fault> {
        static SLOT: OnceLock<Mutex<Fault>> = OnceLock::new();
        SLOT.get_or_init(|| Mutex::new(None))
    }

    fn set(fault: Fault) {
        *slot()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = fault;
    }

    pub struct Armed;

    impl Drop for Armed {
        fn drop(&mut self) {
            set(None);
        }
    }

    /// Arming is always scoped to a path needle so an armed fault can never
    /// reach a file belonging to another test running in parallel. Tests that
    /// arm must also share one `#[serial]` key, because only one fault is held
    /// at a time.
    pub fn arm_for(point: u8, needle: impl Into<String>) -> Armed {
        set(Some((point, needle.into())));
        Armed
    }

    pub fn triggered(point: u8, path: &Path) -> bool {
        match &*slot()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
        {
            Some((armed, needle)) => {
                *armed == point && path.to_string_lossy().contains(needle.as_str())
            }
            None => false,
        }
    }
}

fn temp_path_for(target: &Path) -> PathBuf {
    let name = target
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string());
    let unique = DURABLE_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    target.with_file_name(format!(
        ".{}.{}.{}.durable-tmp",
        name,
        std::process::id(),
        unique
    ))
}

fn hard_link_count(metadata: &std::fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        metadata.nlink()
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        1
    }
}

/// Resolves the inode that should receive the bytes. `open()` follows
/// symlinks, so replacing the link's target (rather than the link itself)
/// reproduces the behaviour an in-place write already had. This picks a write
/// destination only; file identity for locking still comes solely from
/// `resolve_key`.
async fn resolve_symlink_target(path: &Path) -> Result<PathBuf, String> {
    let mut current = path.to_path_buf();
    for _ in 0..MAX_SYMLINK_HOPS {
        let metadata = match tokio::fs::symlink_metadata(&current).await {
            Ok(metadata) => metadata,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(current),
            Err(e) => return Err(format!("Failed to inspect {:?}: {}", current, e)),
        };
        if !metadata.file_type().is_symlink() {
            return Ok(current);
        }
        let link = tokio::fs::read_link(&current)
            .await
            .map_err(|e| format!("Failed to read link {:?}: {}", current, e))?;
        current = if link.is_absolute() {
            link
        } else {
            current
                .parent()
                .map(|parent| parent.join(&link))
                .unwrap_or(link)
        };
    }
    Err(format!(
        "{:?} exceeds {} symlink hops",
        path, MAX_SYMLINK_HOPS
    ))
}

async fn sync_file(file: &tokio::fs::File, path: &Path) -> Result<(), String> {
    file.sync_all()
        .await
        .map_err(|e| format!("Failed to fsync {:?}: {}", path, e))?;
    FILE_FSYNCS.fetch_add(1, Ordering::Relaxed);
    #[cfg(test)]
    durable_observed::record_file(path);
    Ok(())
}

/// Forces the directory entry itself to disk. Without this the rename that
/// published the new file can be lost even though the file contents survived.
pub async fn sync_dir(dir: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        let owned = dir.to_path_buf();
        tokio::task::spawn_blocking(move || std::fs::File::open(&owned)?.sync_all())
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("Failed to fsync directory {:?}: {}", dir, e))?;
        DIR_FSYNCS.fetch_add(1, Ordering::Relaxed);
        #[cfg(test)]
        durable_observed::record_dir(dir);
        Ok(())
    }
    // Windows has no directory-fsync equivalent: a directory handle cannot be
    // flushed, so only the file contents above are forced to disk.
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

async fn create_exclusively(target: &Path, contents: &[u8]) -> Result<(), String> {
    use tokio::io::AsyncWriteExt;
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)
        .await
        .map_err(|e| format!("Failed to create {:?}: {}", target, e))?;
    let written = async {
        file.write_all(contents)
            .await
            .map_err(|e| format!("Failed to write {:?}: {}", target, e))?;
        file.flush()
            .await
            .map_err(|e| format!("Failed to flush {:?}: {}", target, e))?;
        sync_file(&file, target).await
    }
    .await;
    drop(file);
    if let Err(error) = written {
        let _ = tokio::fs::remove_file(target).await;
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
pub(crate) struct DurableRenameBarrier {
    pub target: PathBuf,
    pub staged: Arc<tokio::sync::Notify>,
    pub release: Arc<tokio::sync::Notify>,
    pub fail: bool,
}

#[cfg(test)]
tokio::task_local! {
    pub(crate) static BEFORE_DURABLE_RENAME: DurableRenameBarrier;
}

pub(crate) async fn write_temp_then_rename(
    target: &Path,
    contents: &[u8],
    permissions: Option<std::fs::Permissions>,
) -> Result<(), String> {
    use tokio::io::AsyncWriteExt;
    let tmp = temp_path_for(target);
    let result = async {
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .await
            .map_err(|e| format!("Failed to create {:?}: {}", tmp, e))?;
        let written = async {
            file.write_all(contents)
                .await
                .map_err(|e| format!("Failed to write {:?}: {}", tmp, e))?;
            file.flush()
                .await
                .map_err(|e| format!("Failed to flush {:?}: {}", tmp, e))?;
            sync_file(&file, &tmp).await
        }
        .await;
        drop(file);
        written?;
        if let Some(permissions) = permissions {
            tokio::fs::set_permissions(&tmp, permissions)
                .await
                .map_err(|e| format!("Failed to set permissions on {:?}: {}", tmp, e))?;
        }
        #[cfg(test)]
        if let Ok(Some((staged, release, fail))) = BEFORE_DURABLE_RENAME.try_with(|barrier| {
            (barrier.target == target).then(|| {
                (
                    barrier.staged.clone(),
                    barrier.release.clone(),
                    barrier.fail,
                )
            })
        }) {
            staged.notify_one();
            release.notified().await;
            if fail {
                return Err("injected failure before durable rename".to_string());
            }
        }
        #[cfg(test)]
        if durable_fault::triggered(durable_fault::AFTER_TEMP_WRITE, target) {
            return Err("injected failure after temp write".to_string());
        }
        // A plain rename replaces the destination on both unix and Windows.
        // The target is never removed first, so it is never briefly absent.
        tokio::fs::rename(&tmp, target)
            .await
            .map_err(|e| format!("Failed to rename {:?} to {:?}: {}", tmp, target, e))
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    result
}

async fn write_in_place(target: &Path, contents: &[u8]) -> Result<(), String> {
    use tokio::io::AsyncWriteExt;
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(target)
        .await
        .map_err(|e| format!("Failed to open {:?}: {}", target, e))?;
    let written = async {
        file.write_all(contents)
            .await
            .map_err(|e| format!("Failed to write {:?}: {}", target, e))?;
        file.flush()
            .await
            .map_err(|e| format!("Failed to flush {:?}: {}", target, e))?;
        sync_file(&file, target).await
    }
    .await;
    drop(file);
    written
}

/// Crash-durable whole-file write. What is actually guaranteed, by outcome:
///
/// * `Created` — the file did not exist. It is created exclusively, written,
///   fsynced, and the parent directory is fsynced. A crash part-way can leave
///   a short new file, but no previous content can be lost.
/// * `Renamed` — a temp file in the same directory is written, fsynced, given
///   the target's permissions and renamed over it, then the parent directory
///   is fsynced. A crash leaves either the whole old file or the whole new
///   file, never a truncated one.
/// * `InPlaceHardLinked` — the target has more than one hard link. Renaming
///   would break that link and split one file into two, so the content is
///   written in place and fsynced. This is durable but NOT atomic: a crash can
///   leave partial content. It is the only outcome that can.
///
/// A symlinked target is resolved first: the link is left alone and the file
/// it points at is replaced. Permissions are preserved; ownership is preserved
/// only in the in-place case, because the renamed replacement is a new inode
/// owned by this process.
///
/// On Windows the rename still replaces the destination without removing it
/// first, but there is no directory fsync, so only file contents are forced.
pub async fn write_file_durably(
    path: &Path,
    contents: &[u8],
    mode: ReplaceMode,
) -> Result<ReplacementKind, String> {
    let target = resolve_symlink_target(path).await?;
    let parent = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .ok_or_else(|| format!("{:?} has no parent directory", target))?;

    let existing = match tokio::fs::metadata(&target).await {
        Ok(metadata) => Some(metadata),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("Failed to inspect {:?}: {}", target, e)),
    };

    if matches!(mode, ReplaceMode::CreateNew) || existing.is_none() {
        create_exclusively(&target, contents).await?;
        sync_dir(&parent).await?;
        return Ok(ReplacementKind::Created);
    }

    let metadata = existing.ok_or_else(|| format!("{:?} disappeared", target))?;
    if !metadata.is_file() {
        return Err(format!("{:?} is not a regular file", target));
    }
    if hard_link_count(&metadata) > 1 {
        write_in_place(&target, contents).await?;
        return Ok(ReplacementKind::InPlaceHardLinked);
    }
    write_temp_then_rename(&target, contents, Some(metadata.permissions())).await?;
    #[cfg(test)]
    if durable_fault::triggered(durable_fault::AFTER_RENAME, &target) {
        return Err("injected failure after rename".to_string());
    }
    sync_dir(&parent).await?;
    Ok(ReplacementKind::Renamed)
}

fn lock_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("REFACT_FILE_ACTIVITY_LOCK_DIR") {
        if !custom.trim().is_empty() {
            return PathBuf::from(custom);
        }
    }
    std::env::temp_dir().join("refact-file-activity-locks")
}

fn lock_path_for(key: &str) -> PathBuf {
    let mut hasher = Sha256::new();
    hasher.update(key.as_bytes());
    let digest = hex::encode(&hasher.finalize()[..16]);
    lock_dir().join(format!("{}.lock", digest))
}

fn process_locks() -> &'static std::sync::Mutex<HashMap<String, std::sync::Weak<AsyncRwLock<()>>>> {
    static SLOT: OnceLock<std::sync::Mutex<HashMap<String, std::sync::Weak<AsyncRwLock<()>>>>> =
        OnceLock::new();
    SLOT.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn process_lock_for(key: &str) -> Arc<AsyncRwLock<()>> {
    let mut locks = process_locks()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    locks.retain(|_, lock| lock.strong_count() > 0);
    if let Some(lock) = locks.get(key).and_then(std::sync::Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(AsyncRwLock::new(()));
    locks.insert(key.into(), Arc::downgrade(&lock));
    lock
}

fn open_lock_file(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)?;
    Ok(file)
}

async fn acquire_os_lock(
    path: PathBuf,
    deadline: Instant,
    poll: Duration,
    shared: bool,
) -> Result<File, String> {
    let mut file = tokio::task::spawn_blocking(move || open_lock_file(&path))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;
    loop {
        let (next, result) = tokio::task::spawn_blocking(move || {
            let result = if shared {
                file.try_lock_shared()
            } else {
                file.try_lock()
            };
            (file, result)
        })
        .await
        .map_err(|error| error.to_string())?;
        file = next;
        match result {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(error) => return Err(error.to_string()),
        }
        if Instant::now() >= deadline {
            return Err("Timed out waiting for cooperative file lock".into());
        }
        tokio::time::sleep(poll.min(deadline.saturating_duration_since(Instant::now()))).await;
    }
}

struct HeldLock {
    _process_read: Option<OwnedRwLockReadGuard<()>>,
    _process_write: Option<OwnedRwLockWriteGuard<()>>,
    _file: File,
}

async fn hold(
    key: &str,
    shared: bool,
    deadline: Instant,
    poll: Duration,
) -> Result<HeldLock, String> {
    let process_lock = process_lock_for(key);
    let (read, write) = tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), async {
        if shared {
            (Some(process_lock.read_owned().await), None)
        } else {
            (None, Some(process_lock.write_owned().await))
        }
    })
    .await
    .map_err(|_| format!("Timed out waiting for the in-process file lock on {}", key))?;
    let file = acquire_os_lock(lock_path_for(key), deadline, poll, shared).await?;
    Ok(HeldLock {
        _process_read: read,
        _process_write: write,
        _file: file,
    })
}

/// The cooperative locks of one file transaction.
pub struct PathLocks(Arc<Vec<HeldLock>>);

/// What a linked editor shows for a file. It takes the place of the bytes on
/// disk in the freshness rule, because it is what the chat reads and edits.
pub struct EditorView<'a> {
    pub link: &'a crate::editor_link::EditorLink,
    pub text: &'a str,
    pub unsaved: bool,
}

pub struct WriteGuard {
    actor: Option<String>,
    key: String,
    alias: Option<String>,
    path: PathBuf,
    tool: String,
    intent: WriteIntent,
    digest_before: Option<String>,
    committed: bool,
    overlap: Option<String>,
    /// The actor's view before [`WriteGuard::leave_unconfirmed`].
    earlier_view: Option<Option<ActorView>>,
    _locks: Arc<Vec<HeldLock>>,
}

impl WriteGuard {
    pub fn key(&self) -> &str {
        &self.key
    }

    /// The overlap warning produced by the last recorded write, if other
    /// actors had seen this file. Also delivered to [`collect_write_notices`].
    pub fn overlap_notice(&self) -> Option<&str> {
        self.overlap.as_deref()
    }

    pub fn commit(self, kind: WriteKind, after: Option<&str>) {
        self.commit_bytes(kind, after.map(str::as_bytes));
    }

    pub fn commit_bytes(mut self, kind: WriteKind, after: Option<&[u8]>) {
        self.record_bytes(kind, after);
    }

    pub fn record_bytes(&mut self, kind: WriteKind, after: Option<&[u8]>) {
        self.record(kind, after, true);
    }

    /// Records a write whose result the actor has not seen, so it has to read
    /// the file before it may change it again.
    pub fn record_unseen(&mut self, kind: WriteKind, after: &[u8]) {
        self.record(kind, Some(after), false);
    }

    /// Call before handing the write to someone whose answer may never come.
    /// Until the write is recorded or withdrawn the actor counts as not
    /// knowing the file, also when this guard is dropped in between.
    pub fn leave_unconfirmed(&mut self) {
        let Some(actor) = self.actor.clone() else {
            return;
        };
        let slot = (actor, self.key.clone());
        let view = self.unconfirmed_view(slot.0.clone(), now_ms());
        let view_cap = view_capacity(&settings());
        self.earlier_view = Some(write_registry(|reg| {
            let earlier = reg.views.get(&slot).map(|(_, view)| view.clone());
            remember_view(reg, view_cap, view);
            earlier
        }));
    }

    /// The write certainly did not happen: the actor knows what it knew before.
    pub fn withdraw(&mut self) {
        let (Some(actor), Some(earlier)) = (self.actor.clone(), self.earlier_view.take()) else {
            return;
        };
        let slot = (actor, self.key.clone());
        let view_cap = view_capacity(&settings());
        write_registry(|reg| match earlier {
            Some(view) => remember_view(reg, view_cap, view),
            None => {
                reg.views.remove(&slot);
            }
        });
    }

    fn unconfirmed_view(&self, actor: String, at_ms: u64) -> ActorView {
        ActorView {
            actor,
            key: self.key.clone(),
            path: self.path.to_string_lossy().to_string(),
            digest: None,
            origin: ViewOrigin::Unconfirmed,
            tool: self.tool.clone(),
            at_ms,
        }
    }

    fn record(&mut self, kind: WriteKind, after: Option<&[u8]>, seen: bool) {
        self.committed = true;
        self.earlier_view = None;
        let at_ms = now_ms();
        let digest_after = after.map(digest_bytes);
        let bytes_after = after.map(|c| c.len() as u64);
        let observation = WriteObservation {
            actor: self.actor.clone(),
            key: self.key.clone(),
            path: self.path.to_string_lossy().to_string(),
            alias: self.alias.clone(),
            kind,
            tool: self.tool.clone(),
            attributed: self.actor.is_some(),
            bytes_after,
            digest_after: digest_after.clone(),
            at_ms,
        };
        let cfg = settings();
        let max_writes = cfg.max_write_records.max(1);
        crate::coordination::file_provenance::observe(
            crate::coordination::file_provenance::ObservedActivity {
                file_key: self.key.clone(),
                file_alias: self.alias.clone(),
                path: observation.path.clone(),
                actor: self.actor.clone(),
                tool: self.tool.clone(),
                access: refact_work_core::AccessKind::Write,
                digest_before: self.digest_before.clone(),
                digest_after: digest_after.clone(),
                at_ms: at_ms as i64,
            },
        );
        let actor = self.actor.clone().filter(|actor| !actor.is_empty());
        let unseen = actor
            .clone()
            .filter(|_| !seen)
            .map(|actor| self.unconfirmed_view(actor, at_ms));
        let tree = matches!(self.intent, WriteIntent::Tree);
        // A write that leaves the bytes exactly as they were cannot make
        // anybody's copy stale, so it is not reported as an overlap.
        let changed = tree || kind == WriteKind::Deleted || digest_after != self.digest_before;
        let path = self.path.clone();
        let key = self.key.clone();
        let tool = self.tool.clone();
        let window_ms = cfg.recent_window_secs.saturating_mul(1000);
        let view_cap = view_capacity(&cfg);
        let overlap = write_registry(move |reg| {
            let overlap = if changed {
                overlap_notice(
                    reg,
                    &OverlapQuery {
                        key: &key,
                        path: &path,
                        tree,
                        actor: actor.as_deref(),
                        digest_after: digest_after.as_deref(),
                        now: at_ms,
                        window_ms,
                    },
                )
            } else {
                None
            };
            if let Some(view) = unseen {
                remember_view(reg, view_cap, view);
            } else if let Some(actor) = actor.filter(|_| !tree) {
                // What this actor's own write left is what it has now seen, so
                // its next edit of the same file needs no reread. Bytes the
                // write did not report are not knowledge: drop the basis
                // rather than invent one.
                match (kind, digest_after) {
                    (WriteKind::Deleted, _) => remember_view(
                        reg,
                        view_cap,
                        ActorView {
                            actor,
                            key: key.clone(),
                            path: path.to_string_lossy().to_string(),
                            digest: None,
                            origin: ViewOrigin::Write,
                            tool,
                            at_ms,
                        },
                    ),
                    (_, Some(digest)) => remember_view(
                        reg,
                        view_cap,
                        ActorView {
                            actor,
                            key: key.clone(),
                            path: path.to_string_lossy().to_string(),
                            digest: Some(digest),
                            origin: ViewOrigin::Write,
                            tool,
                            at_ms,
                        },
                    ),
                    (_, None) => {
                        reg.views.remove(&(actor, key.clone()));
                    }
                }
            }
            reg.writes.push(observation);
            while reg.writes.len() > max_writes {
                reg.writes.remove(0);
                reg.writes_dropped = reg.writes_dropped.saturating_add(1);
            }
            OBSERVATIONS_REVISION.fetch_add(1, Ordering::Release);
            crate::event_bus_core::signals::work::WORK_CHANGED.bump();
            overlap
        });
        if let Some(notice) = &overlap {
            push_write_notice(notice);
        }
        self.overlap = overlap;
    }
}

pub async fn begin_write(
    actor: Option<&str>,
    path: &Path,
    intent: WriteIntent,
    tool: &str,
) -> Result<WriteGuard, String> {
    begin_writes(actor, &[(path.to_path_buf(), intent)], tool)
        .await?
        .pop()
        .ok_or_else(|| "missing file write guard".into())
}

/// Acquires the cooperative locks for every path and, while they are held,
/// refuses the whole transaction when a tracked actor's view of any file it
/// would mutate is provably out of date (see [`ActorView`]).
pub async fn begin_writes(
    actor: Option<&str>,
    paths: &[(PathBuf, WriteIntent)],
    tool: &str,
) -> Result<Vec<WriteGuard>, String> {
    let locks = lock_paths(paths).await?;
    begin_locked_writes(actor, paths, tool, locks, &HashMap::new()).await
}

/// The first half of [`begin_writes`], for a caller that has to look at the
/// files under the locks before its write is validated.
pub async fn lock_paths(paths: &[(PathBuf, WriteIntent)]) -> Result<PathLocks, String> {
    let cfg = settings();
    if paths.is_empty() || paths.len() > cfg.max_write_records {
        return Err("file transaction path count exceeds configured limit".into());
    }
    for (path, _) in paths {
        crate::coordination::scope::canonical_candidate(path).map_err(|error| error.to_string())?;
    }
    // Read-after-flush: every write this process committed is durable before
    // a refusal looks up who wrote the file last.
    crate::coordination::file_provenance::flush().await;
    let deadline = Instant::now() + Duration::from_secs(cfg.lock_timeout_secs.max(1));
    let poll = Duration::from_millis(cfg.lock_poll_interval_ms.clamp(1, 5_000));

    let lock_keys = || {
        let mut keys = std::collections::BTreeMap::new();
        for (path, intent) in paths {
            let canonical = PathBuf::from(canonical_string(path));
            keys.insert(format!("path:{}", canonical.display()), false);
            for parent in canonical.ancestors().skip(1) {
                keys.entry(format!("directory:{}", parent.display()))
                    .or_insert(true);
            }
            if matches!(intent, WriteIntent::Tree) {
                keys.insert(format!("directory:{}", canonical.display()), false);
            }
            if let Some(alias) = file_alias(path) {
                keys.insert(alias, false);
            }
        }
        keys
    };
    let locks = loop {
        let keys = lock_keys();
        let mut locks = Vec::with_capacity(keys.len());
        for (key, shared) in &keys {
            locks.push(hold(key, *shared, deadline, poll).await?);
        }
        if keys == lock_keys() {
            break locks;
        }
        drop(locks);
        if Instant::now() >= deadline {
            return Err("file identity changed while acquiring cooperative locks".into());
        }
    };
    Ok(PathLocks(Arc::new(locks)))
}

/// The second half of [`begin_writes`]. A path in `shown` is written through
/// the editor that shows it; every other path is written on disk.
pub async fn begin_locked_writes(
    actor: Option<&str>,
    paths: &[(PathBuf, WriteIntent)],
    tool: &str,
    PathLocks(locks): PathLocks,
    shown: &HashMap<PathBuf, EditorView<'_>>,
) -> Result<Vec<WriteGuard>, String> {
    let cfg = settings();
    let mut guards = Vec::with_capacity(paths.len());
    let mut refusal = None;
    for (path, intent) in paths {
        let view = shown.get(path);
        if actor.is_some_and(|actor| !actor.is_empty()) {
            let tree = matches!(intent, WriteIntent::Tree);
            if let Err(error) = crate::editor_link::refuse_known_unsaved(path, tree, view).await {
                refusal = Some(Refusal::Message(error));
                break;
            }
        }
        match validate_write(actor, path, *intent, tool, locks.clone(), &cfg, view) {
            Ok(guard) => guards.push(guard),
            Err(error) => {
                refusal = Some(error);
                break;
            }
        }
    }
    let Some(refusal) = refusal else {
        return Ok(guards);
    };
    // Nothing was written. Release every lock before naming the other writer:
    // that lookup may touch the store and must never hold up other writers.
    drop(guards);
    drop(locks);
    Err(match refusal {
        Refusal::Message(message) => message,
        Refusal::Stale(stale) => {
            let attribution = stale_attribution(&stale).await;
            stale.message(&attribution)
        }
    })
}

/// Why a write may not proceed. A stale refusal is rendered only after the
/// locks are released, because naming the other writer may query the store.
enum Refusal {
    Message(String),
    Stale(StaleWrite),
}

impl From<String> for Refusal {
    fn from(message: String) -> Refusal {
        Refusal::Message(message)
    }
}

/// A tracked actor tried to mutate `target` although `changed` — the file
/// itself, or a file under a directory being removed or moved — no longer
/// holds the bytes the actor last saw.
#[derive(Clone, Debug)]
struct StaleWrite {
    tool: String,
    target: PathBuf,
    changed: PathBuf,
    view: ActorView,
    current_digest: String,
}

impl StaleWrite {
    fn message(&self, attribution: &str) -> String {
        let seen = match (&self.view.digest, self.view.origin) {
            (None, _) => "deleted it".to_string(),
            (Some(digest), ViewOrigin::Read) => {
                format!("read it (seen {})", short_digest(digest))
            }
            (Some(digest), ViewOrigin::Write | ViewOrigin::Unconfirmed) => {
                format!("wrote it (left {})", short_digest(digest))
            }
        };
        let subject = if self.changed == self.target {
            format!("{:?}", self.target)
        } else {
            format!("{:?} inside {:?}", self.changed, self.target)
        };
        format!(
            "⚠️ {subject} changed since this chat last {seen}; it now holds {}.{attribution} \
             The {} write was refused so the newer content is not overwritten. \
             💡 cat() {:?} again and redo the change against its current content.",
            short_digest(&self.current_digest),
            self.tool,
            self.changed,
        )
    }
}

/// Names the writer that made the actor's view stale, only as far as the
/// evidence goes. A local record is named outright when its bytes are the
/// bytes on disk now; one whose bytes differ is reported together with the
/// fact that an unrecorded writer came after it. Without a local record the
/// durable provenance store is asked, which is the only source that can see
/// another engine process; with no record anywhere nothing is invented.
async fn stale_attribution(stale: &StaleWrite) -> String {
    use crate::coordination::file_provenance::{render, WriterAttribution};
    let actor = stale.view.actor.as_str();
    let since = stale.view.at_ms;
    let local = read_registry(|reg| {
        reg.writes
            .iter()
            .rev()
            .find(|write| {
                write.key == stale.view.key
                    && write.at_ms >= since
                    && write.actor.as_deref() != Some(actor)
            })
            .cloned()
    });
    if let Some(write) = local {
        let named = render(&WriterAttribution::Named {
            actor: write.actor.clone(),
            tool: write.tool.clone(),
            instance_id: "this engine".to_string(),
            at_ms: write.at_ms as i64,
        });
        if write.digest_after.as_deref() == Some(stale.current_digest.as_str()) {
            return named;
        }
        return format!(
            "{named} The bytes on disk also differ from that write, so something this \
             project does not record (a shell command, an editor, a formatter or another \
             process) changed it afterwards."
        );
    }
    render(
        &crate::coordination::file_provenance::last_writer(
            &stale.view.key,
            Some(actor),
            since as i64,
        )
        .await,
    )
}

fn validate_write(
    actor: Option<&str>,
    path: &Path,
    intent: WriteIntent,
    tool: &str,
    locks: Arc<Vec<HeldLock>>,
    cfg: &refact_work_core::CoordinationSettings,
    shown: Option<&EditorView<'_>>,
) -> Result<WriteGuard, Refusal> {
    let (key, alias) = resolve_key(path);
    let before = match (intent, shown) {
        (WriteIntent::Tree, _) => None,
        (_, Some(view)) => Some((digest_of(view.text), view.text.len() as u64)),
        (_, None) => current_state(path)?,
    };
    let actor = actor.filter(|actor| !actor.is_empty());
    let guard = WriteGuard {
        actor: actor.map(|a| a.to_string()),
        key: key.clone(),
        alias,
        path: path.to_path_buf(),
        tool: tool.to_string(),
        intent,
        digest_before: before.as_ref().map(|(digest, _)| digest.clone()),
        committed: false,
        overlap: None,
        earlier_view: None,
        _locks: locks,
    };

    // The freshness rule protects collaborators' work, so it holds whatever
    // the coordination switch says: only the bookkeeping checks below it are
    // part of the optional coordination feature.
    if let Some(actor) = actor {
        let unsaved = shown.is_some_and(|view| view.unsaved);
        check_fresh(actor, path, &key, intent, before.as_ref(), unsaved, tool)?;
    }

    if !cfg.enabled {
        return Ok(guard);
    }

    if matches!(intent, WriteIntent::Tree) {
        if path.exists() && !path.is_dir() {
            return Err("directory transaction requires a directory"
                .to_string()
                .into());
        }
        return Ok(guard);
    }

    match intent {
        WriteIntent::Create if before.is_some() => {
            return Err(format!(
                "⚠️ {:?} already exists. 💡 cat() it first, then edit it instead of creating it.",
                path
            )
            .into());
        }
        WriteIntent::Delete | WriteIntent::Rename if before.is_none() => {
            return Err(format!("⚠️ {:?} does not exist.", path).into());
        }
        _ => {}
    }
    Ok(guard)
}

/// The shared-workspace freshness rule, evaluated under the cooperative lock.
///
/// A tracked actor that has seen a file — through a delivered read or its
/// own write — may not replace, edit, delete or move it, nor remove or move a
/// directory containing it, once the bytes on disk differ from what it last
/// saw. Creating an absent file, touching a file the actor never saw, writing
/// over bytes identical to its view, and an explicitly authorized
/// regeneration (`Overwrite { authorized: true }`) are never refused.
///
/// Text that exists only in a linked editor (`unsaved`) is stricter: the actor
/// must have read exactly that text, whatever the intent.
///
/// The bounded view table can forget a view. An actor that lost any view
/// cannot prove what it saw, so it must read an existing file before
/// mutating it; a directory it removes or moves is allowed with a warning,
/// because there is no file it could reread to recover.
///
/// Coverage: only writes that pass through [`begin_writes`] are gated. Shell
/// commands, external editors, git, MCP servers, the Python sandbox's own
/// file IO and other processes are not; what they change is only noticed as
/// a digest mismatch at the next managed write, including the acting
/// agent's own unmediated changes. Views live in this process: after a
/// restart an actor has no basis until it reads again.
fn check_fresh(
    actor: &str,
    path: &Path,
    key: &str,
    intent: WriteIntent,
    current: Option<&(String, u64)>,
    unsaved: bool,
    tool: &str,
) -> Result<(), Refusal> {
    match intent {
        WriteIntent::Create
        | WriteIntent::Overwrite {
            authorized: true,
        } if !unsaved => Ok(()),
        WriteIntent::Tree => check_fresh_tree(actor, path, tool),
        WriteIntent::Create
        | WriteIntent::Overwrite {
            ..
        }
        | WriteIntent::Contextual
        | WriteIntent::Delete
        | WriteIntent::Rename => {
            // Nothing on disk means nothing a collaborator wrote can be lost.
            let Some((current, _)) = current else {
                return Ok(());
            };
            let (view, forgotten) = read_registry(|reg| {
                (
                    reg.views
                        .get(&(actor.to_string(), key.to_string()))
                        .map(|(_, view)| view.clone()),
                    reg.forgot_all_views || reg.forgotten_actors.contains_key(actor),
                )
            });
            match view {
                Some(view) if view.origin == ViewOrigin::Unconfirmed => {
                    Err(Refusal::Message(unconfirmed_message(path, tool)))
                }
                Some(view) if view.digest.as_deref() == Some(current.as_str()) => Ok(()),
                Some(view) => Err(Refusal::Stale(StaleWrite {
                    tool: tool.to_string(),
                    target: path.to_path_buf(),
                    changed: path.to_path_buf(),
                    view,
                    current_digest: current.clone(),
                })),
                None if forgotten => Err(Refusal::Message(format!(
                    "⚠️ {:?} cannot be verified as current for this chat: the bounded file-activity \
                     registry evicted some of what this chat read earlier, so the {tool} write was \
                     refused rather than risk overwriting newer content. 💡 cat() {:?} and redo the \
                     change against its current content.",
                    path, path
                ))),
                None if unsaved => Err(Refusal::Message(format!(
                    "⚠️ {path:?} has unsaved changes in the editor that this chat has not read, so \
                     the {tool} write was refused. 💡 cat() {path:?} and redo the change against \
                     its current content.",
                ))),
                None => Ok(()),
            }
        }
    }
}

fn unconfirmed_message(path: &Path, tool: &str) -> String {
    format!(
        "⚠️ This chat has not seen what its last write left in {path:?}: the editor changed the \
         text or did not confirm the write. The {tool} write was refused. 💡 cat() {path:?} and \
         redo the change against its current content."
    )
}

fn check_fresh_tree(actor: &str, directory: &Path, tool: &str) -> Result<(), Refusal> {
    let canonical = PathBuf::from(canonical_string(directory));
    let (views, forgotten) = read_registry(|reg| {
        (
            reg.views
                .values()
                .filter(|(_, view)| view.actor == actor)
                .filter_map(|(_, view)| {
                    descendant_path(view, directory, &canonical).map(|path| (path, view.clone()))
                })
                .collect::<Vec<_>>(),
            reg.forgot_all_views || reg.forgotten_actors.contains_key(actor),
        )
    });
    for (path, view) in views {
        let Some((current, _)) = current_state(&path)? else {
            continue;
        };
        if view.origin == ViewOrigin::Unconfirmed {
            return Err(Refusal::Message(unconfirmed_message(&path, tool)));
        }
        if view.digest.as_deref() != Some(current.as_str()) {
            return Err(Refusal::Stale(StaleWrite {
                tool: tool.to_string(),
                target: directory.to_path_buf(),
                changed: path,
                view,
                current_digest: current,
            }));
        }
    }
    if forgotten {
        push_write_notice(&format!(
            "⚠️ Freshness of files under {:?} could not be fully verified: the bounded \
             file-activity registry evicted some of what this chat read earlier.",
            directory
        ));
    }
    Ok(())
}

/// The on-disk path of a view that lies under `directory`, by either the
/// spelling the actor used or the canonical identity.
fn descendant_path(view: &ActorView, directory: &Path, canonical: &Path) -> Option<PathBuf> {
    [Path::new(&view.key), Path::new(&view.path)]
        .into_iter()
        .find(|path| {
            *path != directory
                && *path != canonical
                && (path.starts_with(directory) || path.starts_with(canonical))
        })
        .map(Path::to_path_buf)
}

fn view_capacity(cfg: &refact_work_core::CoordinationSettings) -> usize {
    cfg.max_read_stamps
        .saturating_add(cfg.max_write_records)
        .max(1)
}

/// Records what one actor has now seen of one file. Over capacity the least
/// recently refreshed views are evicted in one batch, and every actor that
/// lost a view is remembered as such so its unverifiable writes fail closed.
fn remember_view(reg: &mut Registry, capacity: usize, view: ActorView) {
    reg.view_sequence = reg.view_sequence.wrapping_add(1);
    let sequence = reg.view_sequence;
    reg.views
        .insert((view.actor.clone(), view.key.clone()), (sequence, view));
    if reg.views.len() <= capacity {
        return;
    }
    let keep = capacity.saturating_sub(capacity / 16).max(1);
    let mut order: Vec<_> = reg
        .views
        .iter()
        .map(|(slot, (sequence, _))| (*sequence, slot.clone()))
        .collect();
    order.sort_unstable_by_key(|(sequence, _)| *sequence);
    let excess = reg.views.len().saturating_sub(keep);
    for (_, slot) in order.into_iter().take(excess) {
        if let Some((_, evicted)) = reg.views.remove(&slot) {
            reg.views_dropped = reg.views_dropped.saturating_add(1);
            *reg.forgotten_actors.entry(evicted.actor).or_insert(0) += 1;
        }
    }
    if reg.forgotten_actors.len() > capacity {
        // Past this bound individual actors can no longer be told apart, so
        // every tracked actor is treated as having forgotten something.
        reg.forgotten_actors.clear();
        reg.forgot_all_views = true;
    }
}

/// One committed write, as the overlap warning sees it.
struct OverlapQuery<'a> {
    key: &'a str,
    path: &'a Path,
    tree: bool,
    actor: Option<&'a str>,
    digest_after: Option<&'a str>,
    now: u64,
    window_ms: u64,
}

/// The bounded, content-free overlap warning for a write: which other actors
/// had seen this file (or, for a directory, a file under it) within the
/// recent window and now hold an out-of-date copy. Only actor ids, what they
/// did and how long ago are named.
fn overlap_notice(reg: &Registry, query: &OverlapQuery<'_>) -> Option<String> {
    const SHOWN: usize = 3;
    let OverlapQuery {
        key,
        path,
        tree,
        actor,
        digest_after,
        now,
        window_ms,
    } = *query;
    let canonical = PathBuf::from(key);
    let mut peers: HashMap<&str, &ActorView> = HashMap::new();
    for (_, view) in reg.views.values() {
        if Some(view.actor.as_str()) == actor || now.saturating_sub(view.at_ms) > window_ms {
            continue;
        }
        let touches = if tree {
            descendant_path(view, path, &canonical).is_some()
        } else {
            view.key == key && view.digest.as_deref() != digest_after
        };
        if !touches {
            continue;
        }
        let slot = peers.entry(view.actor.as_str()).or_insert(view);
        if view.at_ms > slot.at_ms {
            *slot = view;
        }
    }
    if peers.is_empty() {
        return None;
    }
    let mut peers: Vec<_> = peers.into_values().collect();
    peers.sort_by(|a, b| b.at_ms.cmp(&a.at_ms).then_with(|| a.actor.cmp(&b.actor)));
    let mut described: Vec<String> = peers
        .iter()
        .take(SHOWN)
        .map(|view| {
            format!(
                "{} ({} {} ago)",
                view.actor,
                match view.origin {
                    ViewOrigin::Read => "read it",
                    ViewOrigin::Write | ViewOrigin::Unconfirmed => "wrote it",
                },
                age(now.saturating_sub(view.at_ms))
            )
        })
        .collect();
    if peers.len() > SHOWN {
        described.push(format!("{} more", peers.len() - SHOWN));
    }
    let subject = if tree {
        format!("files under {:?}", path)
    } else {
        format!("{:?}", path)
    };
    Some(format!(
        "⚠️ Overlap: {subject} also seen by other agents: {}. Your change makes their copy \
         out of date; they must reread before they can overwrite it. Coordinate with them if \
         your changes may conflict.",
        described.join(", ")
    ))
}

fn age(ms: u64) -> String {
    let secs = ms / 1000;
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m", secs / 60),
        _ => format!("{}h", secs / 3600),
    }
}

tokio::task_local! {
    static WRITE_NOTICES: Arc<std::sync::Mutex<Vec<String>>>;
}

/// Runs `future` and returns, next to its output, every overlap, freshness or
/// editor warning the managed writes inside it produced, in order and
/// without duplicates. Writes outside such a scope still enforce the
/// freshness rule; only the warnings go uncollected.
pub async fn collect_write_notices<F: std::future::Future>(future: F) -> (F::Output, Vec<String>) {
    let sink = Arc::new(std::sync::Mutex::new(Vec::new()));
    let output = WRITE_NOTICES.scope(sink.clone(), future).await;
    let notices =
        std::mem::take(&mut *sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
    (output, notices)
}

pub(crate) fn push_write_notice(notice: &str) {
    let _ = WRITE_NOTICES.try_with(|sink| {
        let mut notices = sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if !notices.iter().any(|existing| existing == notice) {
            notices.push(notice.to_string());
        }
    });
}

/// What `actor` is currently known to have seen of `path`, if anything.
pub fn actor_view(actor: &str, path: &Path) -> Option<ActorView> {
    let (key, _) = resolve_key(path);
    read_registry(|reg| {
        reg.views
            .get(&(actor.to_string(), key))
            .map(|(_, view)| view.clone())
    })
}

/// Every actor's current view of `path`, newest first. No file content.
pub fn file_views(path: &Path) -> Vec<ActorView> {
    let (key, _) = resolve_key(path);
    let mut views = read_registry(|reg| {
        reg.views
            .values()
            .filter(|(_, view)| view.key == key)
            .map(|(_, view)| view.clone())
            .collect::<Vec<_>>()
    });
    views.sort_by(|a, b| b.at_ms.cmp(&a.at_ms).then_with(|| a.actor.cmp(&b.actor)));
    views
}

/// Views evicted from the bounded table since this process started.
pub fn dropped_views() -> u64 {
    read_registry(|reg| reg.views_dropped)
}

pub(crate) fn visible_read(
    actor: &str,
    file: &refact_core::chat_types::ContextFile,
    text: &str,
) -> ReadObservation {
    let expected: Vec<_> = text.lines().collect();
    let total = expected.len();
    let shown: Vec<_> = file
        .file_content
        .lines()
        .filter_map(|line| {
            let (number, content) = line.split_once(" | ")?;
            Some((number.trim().parse::<usize>().ok()?, content))
        })
        .collect();
    let whole = file.line1 <= 1
        && file.line2 >= total
        && shown.len() == total
        && shown
            .iter()
            .enumerate()
            .all(|(index, (line, content))| *line == index + 1 && *content == expected[index]);
    make_read(
        Some(actor),
        Path::new(&file.file_name),
        text,
        file.line1,
        file.line2,
        total,
        (!whole).then(|| "only the rendered range survived output processing".into()),
    )
}

/// Why a read is not whole that comes from [`difference_read`].
const DIFFERENCE_ONLY: &str = "only the lines that the text in the editor lacks";

fn is_difference(read: &ReadObservation) -> bool {
    read.partial_reason.as_deref() == Some(DIFFERENCE_ONLY)
}

/// What the running tool's actor has read once a message has told it that the
/// file is empty. To be published with that message.
pub(crate) fn empty_read(path: &Path) -> Option<ReadObservation> {
    current_actor().map(|actor| make_read(Some(&actor), path, "", 0, 0, 0, None))
}

/// The same for a message with all lines of `disk` that the text in the
/// actor's editor lacks. `told` is what it says from the name of the file to
/// the last of them. The read counts only if the model gets that word for word:
/// nothing less shows that no line was cut, filtered or masked. The actor goes
/// on working with the editor's text, so this does not become its view of the
/// file; see [`knows_difference`].
pub(crate) fn difference_read(path: &Path, disk: &str, told: &str) -> Option<ReadObservation> {
    let (actor, total) = (current_actor()?, disk.lines().count());
    let reason = Some(DIFFERENCE_ONLY.into());
    let read = make_read(Some(&actor), path, disk, 0, 0, total, reason);
    Some(ReadObservation {
        required_text: Some(told.to_owned()),
        ..read
    })
}

/// Whether a [`difference_read`] of this version has reached the running
/// tool's actor.
pub(crate) fn knows_difference(path: &Path, disk: &str) -> bool {
    let Some(actor) = current_actor() else {
        return false;
    };
    let ((key, _), digest) = (resolve_key(path), digest_of(disk));
    read_registry(|reg| {
        reg.reads.iter().rev().any(|read| {
            is_difference(read) && read.digest == digest && read.key == key && read.actor == actor
        })
    })
}

/// Records what a chat actually saw. `content` must be the full authoritative
/// text that was loaded, even when only part of it was rendered.
pub fn record_read(
    actor: Option<&str>,
    path: &Path,
    content: &str,
    line1: usize,
    line2: usize,
    total_lines: usize,
    partial_reason: Option<String>,
) -> ReadObservation {
    let observation = make_read(
        actor,
        path,
        content,
        line1,
        line2,
        total_lines,
        partial_reason,
    );
    publish_read(&observation);
    observation
}

fn make_read(
    actor: Option<&str>,
    path: &Path,
    content: &str,
    line1: usize,
    line2: usize,
    total_lines: usize,
    partial_reason: Option<String>,
) -> ReadObservation {
    let (key, alias) = resolve_key(path);
    let digest = digest_of(content);
    let at_ms = now_ms();
    let whole = partial_reason.is_none() && line1 <= 1 && line2 >= total_lines;
    ReadObservation {
        actor: actor.unwrap_or_default().to_string(),
        key,
        path: path.to_string_lossy().to_string(),
        alias,
        line1,
        line2,
        total_lines,
        whole,
        partial_reason,
        bytes: content.len() as u64,
        digest,
        at_ms,
        required_text: None,
    }
}

pub fn publish_visible_reads(messages: &mut [refact_core::chat_types::ChatMessage]) {
    for message in messages {
        let mut reads = std::mem::take(&mut message.pending_reads);
        // A file, or a note about one. See `withdraw_reads` for a text that is replaced.
        let shows_files = message.role == "tool"
            || matches!(
                message.content,
                refact_core::chat_types::ChatContent::ContextFiles(_)
            );
        if reads.iter().any(|read| read.required_text.is_some()) {
            // The text may have been cut, or it is the output of a script that did not print this.
            let text = message.content.content_text_only();
            reads.retain_mut(|read| {
                let required = read.required_text.take();
                required.is_none_or(|required| text.contains(&required))
            });
        }
        if reads.is_empty() || !shows_files {
            continue;
        }
        for read in &reads {
            publish_read(read);
        }
        message
            .extra
            .insert("read_stamps".into(), serde_json::json!(reads));
    }
}

/// For a message whose text is replaced before the model gets it. A difference
/// that it told of counts as unread again, even if it was published already.
pub(crate) fn withdraw_reads(message: &mut refact_core::chat_types::ChatMessage) {
    message.pending_reads.clear();
    let Some(serde_json::Value::Array(stamps)) = message.extra.remove("read_stamps") else {
        return;
    };
    write_registry(|reg| {
        let is_withdrawn = |read: &ReadObservation| {
            is_difference(read) && stamps.contains(&serde_json::json!(read))
        };
        reg.reads.retain(|read| !is_withdrawn(read));
        OBSERVATIONS_REVISION.fetch_add(1, Ordering::Release);
    });
}

/// Publishes what a script has read. Returns the reads that belong to the
/// script's own message, because they count only once the model has them.
pub fn publish_script_reads(reads: Vec<ReadObservation>) -> Vec<ReadObservation> {
    let (for_model, reads): (Vec<_>, Vec<_>) = reads.into_iter().partition(is_difference);
    reads.iter().for_each(publish_read);
    for_model
}

fn publish_read(observation: &ReadObservation) {
    let cfg = settings();
    let max_reads = cfg.max_read_stamps.max(1);
    let view_cap = view_capacity(&cfg);
    let stored = observation.clone();
    // Only a read actually delivered to an actor becomes its view: callers
    // publish exactly the reads whose content reached the model or script.
    let is_view = !observation.actor.is_empty() && !is_difference(observation);
    let view = is_view.then(|| ActorView {
        actor: observation.actor.clone(),
        key: observation.key.clone(),
        path: observation.path.clone(),
        digest: Some(observation.digest.clone()),
        origin: ViewOrigin::Read,
        tool: "read".to_string(),
        at_ms: observation.at_ms,
    });

    crate::coordination::file_provenance::observe(
        crate::coordination::file_provenance::ObservedActivity {
            file_key: observation.key.clone(),
            file_alias: observation.alias.clone(),
            path: observation.path.clone(),
            actor: (!observation.actor.is_empty()).then(|| observation.actor.clone()),
            tool: "read".to_string(),
            access: refact_work_core::AccessKind::Read,
            digest_before: None,
            digest_after: Some(observation.digest.clone()),
            at_ms: observation.at_ms as i64,
        },
    );
    write_registry(move |reg| {
        if let Some(view) = view {
            remember_view(reg, view_cap, view);
        }
        reg.reads.push(stored);
        while reg.reads.len() > max_reads {
            reg.reads.remove(0);
            reg.reads_dropped = reg.reads_dropped.saturating_add(1);
        }
        OBSERVATIONS_REVISION.fetch_add(1, Ordering::Release);
        crate::event_bus_core::signals::work::WORK_CHANGED.bump();
    });
}

/// Query surface for the work catalogue. `project` filters by path prefix.
pub fn observations(project: Option<&str>) -> Observations {
    read_registry(|reg| {
        let keep = |path: &str| match project {
            Some(prefix) if !prefix.is_empty() => Path::new(path).starts_with(Path::new(prefix)),
            _ => true,
        };
        Observations {
            reads: reg
                .reads
                .iter()
                .filter(|r| keep(&r.path) || keep(&r.key))
                .cloned()
                .collect(),
            writes: reg
                .writes
                .iter()
                .filter(|w| keep(&w.path) || keep(&w.key))
                .cloned()
                .collect(),
            reads_dropped: reg.reads_dropped,
            writes_dropped: reg.writes_dropped,
        }
    })
}

pub fn reset_for_tests() {
    write_registry(|reg| {
        *reg = Registry::default();
        OBSERVATIONS_REVISION.fetch_add(1, Ordering::Release);
        crate::event_bus_core::signals::work::WORK_CHANGED.bump();
    });
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn read_and_write_observations_publish_revisions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("observed.txt");
        std::fs::write(&path, "fixture").unwrap();
        let before = observations_revision();
        record_read(Some("revision-reader"), &path, "fixture", 1, 1, 1, None);
        assert!(observations_revision() > before);
        let guard = begin_write(None, &path, WriteIntent::Contextual, "revision-writer")
            .await
            .unwrap();
        let before_write = observations_revision();
        guard.commit(WriteKind::Modified, Some("fixture"));
        assert!(observations_revision() > before_write);
    }

    #[tokio::test]
    async fn directory_mutation_excludes_descendant_writes_but_siblings_can_proceed() {
        let dir = tempfile::tempdir().unwrap();
        let subtree = dir.path().join("tree");
        std::fs::create_dir(&subtree).unwrap();
        let file = subtree.join("file");
        let sibling = dir.path().join("sibling");
        std::fs::write(&file, "before").unwrap();
        std::fs::write(&sibling, "sibling").unwrap();
        let held = begin_write(None, &file, WriteIntent::Contextual, "writer")
            .await
            .unwrap();
        let mut deletion = Box::pin(begin_write(None, &subtree, WriteIntent::Tree, "delete"));
        assert!(futures::poll!(deletion.as_mut()).is_pending());
        let other = begin_write(None, &sibling, WriteIntent::Contextual, "sibling")
            .await
            .unwrap();
        drop(other);
        drop(held);
        let directory = deletion.await.unwrap();
        let mut writer = Box::pin(begin_write(None, &file, WriteIntent::Contextual, "writer"));
        assert!(futures::poll!(writer.as_mut()).is_pending());
        drop(directory);
        writer.await.unwrap();
    }

    #[tokio::test]
    async fn directory_mutation_refuses_a_changed_descendant_until_it_is_reread() {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("tree");
        let other = dir.path().join("other");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let path = tree.join("file");
        std::fs::write(&path, "before").unwrap();
        let actor = unique("tree-writer");
        record_read(Some(&actor), &path, "before", 1, 1, 1, None);
        std::fs::write(&path, "changed").unwrap();
        let error = begin_write(Some(&actor), &tree, WriteIntent::Tree, "rm")
            .await
            .err()
            .expect("removing a directory must not discard a changed file the actor saw");
        assert!(
            error.contains("changed since this chat last read it"),
            "{error}"
        );
        assert!(error.contains("inside"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "changed");
        // A directory holding nothing the actor saw is not affected.
        drop(
            begin_write(Some(&actor), &other, WriteIntent::Tree, "rm")
                .await
                .unwrap(),
        );
        record_read(Some(&actor), &path, "changed", 1, 1, 1, None);
        drop(
            begin_write(Some(&actor), &tree, WriteIntent::Tree, "rm")
                .await
                .unwrap(),
        );
    }
    use super::*;

    fn count_temp_files(dir: &Path) -> usize {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".durable-tmp"))
            .count()
    }

    #[tokio::test]
    async fn replacement_is_atomic_and_fsyncs_the_file_and_its_directory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.txt");
        std::fs::write(&path, "old\r\ncontent\r\n").unwrap();
        let before = durability_counters();

        let kind = write_file_durably(&path, b"new\r\ncontent\r\n", ReplaceMode::Replace)
            .await
            .unwrap();

        assert_eq!(kind, ReplacementKind::Renamed);
        assert_eq!(std::fs::read(&path).unwrap(), b"new\r\ncontent\r\n");
        assert!(
            durable_observed::file_fsyncs_under(dir.path()) >= 1,
            "the replacement contents were never fsynced"
        );
        #[cfg(unix)]
        assert_eq!(
            durable_observed::dir_fsyncs_for(dir.path()),
            1,
            "parent directory was not fsynced, so the rename may not survive power loss"
        );
        assert!(durability_counters().file_fsyncs > before.file_fsyncs);
        assert_eq!(count_temp_files(dir.path()), 0);
    }

    #[tokio::test]
    async fn replacement_preserves_permissions_and_arbitrary_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.bin");
        std::fs::write(&path, [0x00, 0xff, 0xfe, b'\r', b'\n']).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        }

        write_file_durably(&path, &[0xff, 0x00, b'\n'], ReplaceMode::Replace)
            .await
            .unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), [0xff, 0x00, b'\n']);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o640, "permissions were not preserved");
        }
    }

    #[tokio::test]
    #[serial_test::serial(durable_fault)]
    async fn failure_before_the_rename_leaves_the_original_byte_identical_and_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.txt");
        std::fs::write(&path, "original").unwrap();
        let armed = durable_fault::arm_for(
            durable_fault::AFTER_TEMP_WRITE,
            path.to_string_lossy().to_string(),
        );

        let error = write_file_durably(&path, b"replacement", ReplaceMode::Replace)
            .await
            .unwrap_err();
        drop(armed);

        assert!(
            error.contains("injected failure after temp write"),
            "{error}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "original");
        assert_eq!(
            count_temp_files(dir.path()),
            0,
            "temp file was not cleaned up"
        );
    }

    #[tokio::test]
    #[serial_test::serial(durable_fault)]
    async fn failure_after_the_rename_leaves_the_new_content_intact() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.txt");
        std::fs::write(&path, "original").unwrap();
        let armed = durable_fault::arm_for(
            durable_fault::AFTER_RENAME,
            path.to_string_lossy().to_string(),
        );

        let error = write_file_durably(&path, b"replacement", ReplaceMode::Replace)
            .await
            .unwrap_err();
        drop(armed);

        assert!(error.contains("injected failure after rename"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "replacement");
        assert_eq!(count_temp_files(dir.path()), 0);
    }

    #[tokio::test]
    async fn create_new_refuses_an_existing_file_and_never_overwrites_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.txt");
        std::fs::write(&path, "existing").unwrap();

        assert!(
            write_file_durably(&path, b"clobber", ReplaceMode::CreateNew)
                .await
                .is_err()
        );

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "existing");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_symlinked_target_keeps_the_link_and_replaces_the_file_it_points_at() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.txt");
        let link = dir.path().join("link.txt");
        std::fs::write(&target, "old").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let kind = write_file_durably(&link, b"new", ReplaceMode::Replace)
            .await
            .unwrap();

        assert_eq!(kind, ReplacementKind::Renamed);
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the symlink was replaced by a regular file"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_hardlinked_target_is_written_in_place_so_both_names_stay_one_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.txt");
        let alias = dir.path().join("alias.txt");
        std::fs::write(&path, "old").unwrap();
        std::fs::hard_link(&path, &alias).unwrap();

        let kind = write_file_durably(&path, b"new", ReplaceMode::Replace)
            .await
            .unwrap();

        assert_eq!(kind, ReplacementKind::InPlaceHardLinked);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(
            std::fs::read_to_string(&alias).unwrap(),
            "new",
            "the hard link was broken instead of being written through"
        );
        assert!(
            durable_observed::file_fsyncs_under(dir.path()) >= 1,
            "the in-place write was not fsynced"
        );
        assert_eq!(count_temp_files(dir.path()), 0);
    }

    #[test]
    fn byte_digests_distinguish_invalid_utf8_sequences() {
        assert_ne!(digest_bytes(&[0xff]), digest_bytes(&[0xfe]));
        assert_eq!(digest_bytes(b"same"), digest_of("same"));
    }

    #[tokio::test]
    async fn opposite_path_order_cannot_deadlock_and_partial_guard_drop_keeps_lock_set() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        std::fs::write(&a, "a").unwrap();
        std::fs::write(&b, "b").unwrap();
        let mut guards = begin_writes(
            None,
            &[
                (a.clone(), WriteIntent::Contextual),
                (b.clone(), WriteIntent::Contextual),
            ],
            "first",
        )
        .await
        .unwrap();
        let reverse = [
            (b.clone(), WriteIntent::Contextual),
            (a.clone(), WriteIntent::Contextual),
        ];
        let mut next = Box::pin(begin_writes(None, &reverse, "second"));
        assert!(futures::poll!(next.as_mut()).is_pending());
        guards.pop().unwrap().commit(WriteKind::Modified, Some("b"));
        assert!(futures::poll!(next.as_mut()).is_pending());
        drop(guards);
        assert_eq!(next.await.unwrap().len(), 2);
    }

    #[test]
    fn subprocess_file_writer() {
        let Ok(root) = std::env::var("REFACT_TEST_FILE_RACE_ROOT") else {
            return;
        };
        let id = std::env::var("REFACT_TEST_FILE_RACE_ID").unwrap();
        let root = PathBuf::from(root);
        let path = root.join("shared");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(install_race_provenance(&id));
        record_read(Some(&id), &path, "before", 1, 1, 1, None);
        std::fs::write(root.join(format!("ready-{id}")), "ready").unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while !root.join("go").exists() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        let result = runtime.block_on(async {
            let mut guard =
                begin_write(Some(&id), &path, WriteIntent::Contextual, "subprocess-test").await?;
            tokio::fs::write(&path, &id)
                .await
                .map_err(|error| error.to_string())?;
            guard.record_bytes(WriteKind::Modified, Some(id.as_bytes()));
            crate::coordination::file_provenance::flush().await;
            drop(guard);
            Ok::<_, String>(())
        });
        std::fs::write(
            root.join(format!("result-{id}")),
            match result {
                Ok(()) => "won".to_string(),
                Err(error) => format!("stale:{error}"),
            },
        )
        .unwrap();
    }

    /// A subprocess that never reaches the barrier has to say why. Without its
    /// exit status and its own output a crashed writer is indistinguishable
    /// from a slow one, and the only symptom left is the barrier timeout.
    fn subprocess_report(root: &Path, child: &mut std::process::Child, id: &str) -> String {
        let status = match child.try_wait() {
            Ok(Some(status)) => format!("exited with {status}"),
            Ok(None) => "is still running".to_string(),
            Err(error) => format!("has no reportable status: {error}"),
        };
        let log = std::fs::read_to_string(root.join(format!("log-{id}")))
            .unwrap_or_else(|error| format!("<log unreadable: {error}>"));
        format!("subprocess {id} {status}; its output was:\n{log}")
    }

    async fn install_race_provenance(id: &str) {
        let Ok(store_path) = std::env::var("REFACT_TEST_FILE_RACE_STORE") else {
            return;
        };
        let store = std::sync::Arc::new(
            refact_work_core::CoordinationStore::open(
                Path::new(&store_path),
                &refact_work_core::CoordinationSettings::default(),
            )
            .await
            .unwrap(),
        );
        crate::coordination::file_provenance::install_sink(
            store,
            refact_work_core::ProjectKey::new("race"),
            format!("engine-{id}"),
            None,
        );
    }

    #[serial_test::serial(file_provenance)]
    #[test]
    fn cooperating_processes_serialize_and_refuse_a_stale_visible_read() {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("coordination.sqlite");
        std::fs::write(dir.path().join("shared"), "before").unwrap();
        let spawn = |id: &str| {
            let log = File::create(dir.path().join(format!("log-{id}"))).unwrap();
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "file_activity::tests::subprocess_file_writer",
                    "--nocapture",
                ])
                .env("REFACT_TEST_FILE_RACE_ROOT", dir.path())
                .env("REFACT_TEST_FILE_RACE_ID", id)
                .env("REFACT_TEST_FILE_RACE_STORE", &store_path)
                .stdout(std::process::Stdio::from(log.try_clone().unwrap()))
                .stderr(std::process::Stdio::from(log))
                .spawn()
                .unwrap()
        };
        let mut a = spawn("a");
        let mut b = spawn("b");
        let deadline = Instant::now() + Duration::from_secs(20);
        while !dir.path().join("ready-a").exists() || !dir.path().join("ready-b").exists() {
            if Instant::now() >= deadline {
                let report = format!(
                    "{}\n{}",
                    subprocess_report(dir.path(), &mut a, "a"),
                    subprocess_report(dir.path(), &mut b, "b")
                );
                let _ = a.kill();
                let _ = b.kill();
                let _ = a.wait();
                let _ = b.wait();
                panic!("cooperating subprocesses did not reach barrier\n{report}");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        std::fs::write(dir.path().join("go"), "go").unwrap();
        assert!(
            a.wait().unwrap().success(),
            "{}",
            subprocess_report(dir.path(), &mut a, "a")
        );
        assert!(
            b.wait().unwrap().success(),
            "{}",
            subprocess_report(dir.path(), &mut b, "b")
        );
        let a = std::fs::read_to_string(dir.path().join("result-a")).unwrap();
        let b = std::fs::read_to_string(dir.path().join("result-b")).unwrap();
        // Both processes saw "before". The first to take the cooperative lock
        // wins; the second sees bytes it never read and must not overwrite them.
        let (winner, refusal) = match (a.as_str(), b.as_str()) {
            ("won", refusal) => ("a", refusal.to_string()),
            (refusal, "won") => ("b", refusal.to_string()),
            _ => panic!("expected exactly one winner: {a} / {b}"),
        };
        assert!(refusal.starts_with("stale:"), "{refusal}");
        assert!(
            refusal.contains("changed since this chat last read it"),
            "{refusal}"
        );
        assert!(
            refusal.contains(&format!("written by {winner} using subprocess-test")),
            "a cross-process stale write must name the cooperating writer: {refusal}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("shared")).unwrap(),
            winner
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let key = resolve_key(&dir.path().join("shared")).0;
        let writes = runtime.block_on(async {
            let store = Arc::new(
                refact_work_core::CoordinationStore::open(
                    &store_path,
                    &refact_work_core::CoordinationSettings::default(),
                )
                .await
                .unwrap(),
            );
            let access = store.authorize(refact_work_core::ProjectKey::new("race"));
            store.list_activity_observations(&access).await.unwrap()
        });
        let writes: Vec<_> = writes
            .into_iter()
            .filter(|record| {
                record.file_key == key && record.access == refact_work_core::AccessKind::Write
            })
            .collect();
        assert_eq!(
            writes.len(),
            1,
            "the refused write must not be recorded: {writes:?}"
        );
        assert_eq!(writes[0].work.id, winner);
        assert_eq!(writes[0].tool_call.as_deref(), Some("subprocess-test"));
        assert_eq!(
            writes[0].content_hash.as_deref(),
            Some(digest_of(winner).as_str())
        );
    }

    fn unique(prefix: &str) -> String {
        format!("{prefix}-{}", uuid::Uuid::new_v4())
    }

    /// One managed write by `actor`, recorded the way an edit tool records it.
    async fn managed_write(actor: &str, path: &Path, content: &str) -> Result<(), String> {
        let mut guard =
            begin_write(Some(actor), path, WriteIntent::Contextual, "test_edit").await?;
        std::fs::write(path, content).map_err(|error| error.to_string())?;
        guard.record_bytes(WriteKind::Modified, Some(content.as_bytes()));
        Ok(())
    }

    const STALE_INTENTS: [WriteIntent; 4] = [
        WriteIntent::Contextual,
        WriteIntent::Overwrite {
            authorized: false,
        },
        WriteIntent::Delete,
        WriteIntent::Rename,
    ];

    #[tokio::test]
    async fn another_actors_write_makes_every_destructive_intent_stale_until_reread() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shared.txt");
        std::fs::write(&path, "v1").unwrap();
        let reader = unique("reader");
        let writer = unique("writer");
        record_read(Some(&reader), &path, "v1", 1, 1, 1, None);
        record_read(Some(&writer), &path, "v1", 1, 1, 1, None);
        managed_write(&writer, &path, "v2").await.unwrap();

        for intent in STALE_INTENTS {
            let error = begin_write(Some(&reader), &path, intent, "edit")
                .await
                .err()
                .unwrap_or_else(|| panic!("{intent:?} accepted a stale view"));
            assert!(
                error.contains("changed since this chat last read it"),
                "{error}"
            );
            assert!(
                error.contains(&format!("written by {writer} using test_edit")),
                "{error}"
            );
            assert!(error.contains(&short_digest(&digest_of("v1"))), "{error}");
            assert!(error.contains(&short_digest(&digest_of("v2"))), "{error}");
            assert!(error.contains("cat()"), "{error}");
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "v2");

        // Creating an absent file, an explicitly authorized regeneration, a
        // non-agent writer and an agent that never saw the file have nothing
        // stale to protect.
        drop(
            begin_write(
                Some(&reader),
                &dir.path().join("absent.txt"),
                WriteIntent::Create,
                "create",
            )
            .await
            .unwrap(),
        );
        drop(
            begin_write(
                Some(&reader),
                &path,
                WriteIntent::Overwrite {
                    authorized: true,
                },
                "baseline",
            )
            .await
            .unwrap(),
        );
        drop(
            begin_write(None, &path, WriteIntent::Contextual, "files.write")
                .await
                .unwrap(),
        );
        drop(
            begin_write(
                Some(&unique("stranger")),
                &path,
                WriteIntent::Contextual,
                "edit",
            )
            .await
            .unwrap(),
        );

        record_read(Some(&reader), &path, "v2", 1, 1, 1, None);
        for intent in STALE_INTENTS {
            drop(
                begin_write(Some(&reader), &path, intent, "edit")
                    .await
                    .unwrap_or_else(|error| panic!("{intent:?} after a reread: {error}")),
            );
        }
    }

    #[tokio::test]
    async fn own_writes_and_identical_bytes_keep_an_actor_fresh() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("own.txt");
        std::fs::write(&path, "v1").unwrap();
        let actor = unique("self");
        record_read(Some(&actor), &path, "v1", 1, 1, 1, None);
        managed_write(&actor, &path, "v2").await.unwrap();
        managed_write(&actor, &path, "v3").await.unwrap();
        let view = actor_view(&actor, &path).unwrap();
        assert_eq!(view.digest, Some(digest_of("v3")));
        assert_eq!(view.origin, ViewOrigin::Write);

        // Another writer that leaves the same bytes loses nothing the actor saw.
        let peer = unique("peer");
        record_read(Some(&peer), &path, "v3", 1, 1, 1, None);
        managed_write(&peer, &path, "v3").await.unwrap();
        std::fs::write(&path, "v3").unwrap();
        managed_write(&actor, &path, "v4").await.unwrap();
        // Changed and restored is still exactly what the actor saw.
        std::fs::write(&path, "detour").unwrap();
        std::fs::write(&path, "v4").unwrap();
        managed_write(&actor, &path, "v5").await.unwrap();

        // The actor's own delete is remembered: a file someone recreates
        // afterwards is content it has never seen.
        let mut guard = begin_write(Some(&actor), &path, WriteIntent::Delete, "rm")
            .await
            .unwrap();
        std::fs::remove_file(&path).unwrap();
        guard.record_bytes(WriteKind::Deleted, None);
        drop(guard);
        assert_eq!(actor_view(&actor, &path).unwrap().digest, None);
        std::fs::write(&path, "recreated").unwrap();
        let error = begin_write(
            Some(&actor),
            &path,
            WriteIntent::Overwrite {
                authorized: false,
            },
            "create_textdoc",
        )
        .await
        .err()
        .expect("a recreated file is unseen content");
        assert!(
            error.contains("changed since this chat last deleted it"),
            "{error}"
        );
        std::fs::remove_file(&path).unwrap();
        drop(
            begin_write(Some(&actor), &path, WriteIntent::Create, "create")
                .await
                .unwrap(),
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinks_and_hard_links_share_one_view() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.txt");
        let hard = dir.path().join("hard.txt");
        let link = dir.path().join("link.txt");
        std::fs::write(&target, "v1").unwrap();
        std::fs::hard_link(&target, &hard).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let reader = unique("alias-reader");
        let writer = unique("alias-writer");
        record_read(Some(&reader), &link, "v1", 1, 1, 1, None);
        record_read(Some(&writer), &hard, "v1", 1, 1, 1, None);
        managed_write(&writer, &hard, "v2").await.unwrap();
        for spelling in [&target, &hard, &link] {
            let error = begin_write(Some(&reader), spelling, WriteIntent::Contextual, "edit")
                .await
                .err()
                .unwrap_or_else(|| panic!("{spelling:?} bypassed the stale view"));
            assert!(
                error.contains(&format!("written by {writer} using test_edit")),
                "{error}"
            );
        }
        record_read(Some(&reader), &hard, "v2", 1, 1, 1, None);
        managed_write(&reader, &link, "v3").await.unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "v3");
    }

    #[tokio::test]
    async fn the_coordination_switch_does_not_disable_the_freshness_rule() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("switch.txt");
        std::fs::write(&path, "v1").unwrap();
        let actor = unique("switch");
        record_read(Some(&actor), &path, "v1", 1, 1, 1, None);
        std::fs::write(&path, "v2").unwrap();
        let mut cfg = settings();
        cfg.enabled = false;
        let locks = Arc::new(Vec::new());
        let refused = validate_write(
            Some(&actor),
            &path,
            WriteIntent::Contextual,
            "edit",
            locks.clone(),
            &cfg,
            None,
        );
        assert!(matches!(refused, Err(Refusal::Stale(_))));
        // Only the optional bookkeeping checks follow the switch.
        assert!(validate_write(
            Some(&actor),
            &path,
            WriteIntent::Create,
            "create",
            locks,
            &cfg,
            None,
        )
        .is_ok());
    }

    #[test]
    fn eviction_is_oldest_first_and_remembers_who_lost_a_view() {
        let view = |index: usize| ActorView {
            actor: format!("actor-{index}"),
            key: format!("key-{index}"),
            path: format!("/tmp/key-{index}"),
            digest: Some(digest_of("x")),
            origin: ViewOrigin::Read,
            tool: "read".into(),
            at_ms: index as u64,
        };
        let mut reg = Registry::default();
        for index in 0..4 {
            remember_view(&mut reg, 2, view(index));
        }
        assert_eq!(reg.views.len(), 2);
        assert_eq!(reg.views_dropped, 2);
        assert!(reg
            .views
            .contains_key(&("actor-3".to_string(), "key-3".to_string())));
        assert!(reg.forgotten_actors.contains_key("actor-0"));
        assert!(reg.forgotten_actors.contains_key("actor-1"));
        assert!(!reg.forgot_all_views);
        remember_view(&mut reg, 2, view(4));
        assert!(
            reg.forgot_all_views,
            "losing track of who forgot must fail closed for everybody"
        );
    }

    #[tokio::test]
    async fn an_actor_that_lost_views_must_read_before_mutating_an_unseen_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("evicted.txt");
        std::fs::write(&path, "current").unwrap();
        let actor = unique("forgetful");
        write_registry(|reg| {
            reg.forgotten_actors.insert(actor.clone(), 1);
        });
        let error = begin_write(Some(&actor), &path, WriteIntent::Contextual, "edit")
            .await
            .err()
            .expect("an evicted view must not silently allow the write");
        assert!(error.contains("cannot be verified as current"), "{error}");
        drop(
            begin_write(
                Some(&actor),
                &dir.path().join("new.txt"),
                WriteIntent::Create,
                "create",
            )
            .await
            .unwrap(),
        );
        let (result, notices) = collect_write_notices(begin_write(
            Some(&actor),
            dir.path(),
            WriteIntent::Tree,
            "rm",
        ))
        .await;
        drop(result.unwrap());
        assert!(
            notices
                .iter()
                .any(|notice| notice.contains("could not be fully verified")),
            "{notices:?}"
        );
        record_read(Some(&actor), &path, "current", 1, 1, 1, None);
        managed_write(&actor, &path, "next").await.unwrap();
    }

    #[tokio::test]
    async fn overlap_notice_names_other_viewers_without_content_and_skips_no_op_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("overlap.txt");
        std::fs::write(&path, "secret contents").unwrap();
        let reader = unique("overlap-reader");
        let writer = unique("overlap-writer");
        record_read(Some(&reader), &path, "secret contents", 1, 1, 1, None);
        record_read(Some(&writer), &path, "secret contents", 1, 1, 1, None);

        let (result, notices) =
            collect_write_notices(managed_write(&writer, &path, "secret contents")).await;
        result.unwrap();
        assert!(
            notices.is_empty(),
            "identical bytes stale nobody: {notices:?}"
        );

        let (result, notices) =
            collect_write_notices(managed_write(&writer, &path, "rewritten")).await;
        result.unwrap();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(notices[0].contains(&reader), "{}", notices[0]);
        assert!(notices[0].contains("read it"), "{}", notices[0]);
        assert!(!notices[0].contains(&writer), "{}", notices[0]);
        assert!(!notices[0].contains("secret contents"), "{}", notices[0]);

        // Callers that do not collect notices still get them from the guard.
        let mut guard = begin_write(Some(&writer), &path, WriteIntent::Contextual, "edit")
            .await
            .unwrap();
        std::fs::write(&path, "third").unwrap();
        guard.record_bytes(WriteKind::Modified, Some(b"third"));
        assert!(guard
            .overlap_notice()
            .is_some_and(|notice| notice.contains(&reader)));
        let viewers: Vec<_> = file_views(&path)
            .into_iter()
            .map(|view| view.actor)
            .collect();
        assert_eq!(viewers.len(), 2, "{viewers:?}");
        assert!(viewers.contains(&reader) && viewers.contains(&writer));
    }

    #[tokio::test]
    async fn attribution_never_invents_a_writer_and_reports_later_unrecorded_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("formatted.txt");
        std::fs::write(&path, "before").unwrap();
        let actor = unique("attributed");
        record_read(Some(&actor), &path, "before", 1, 1, 1, None);
        std::fs::write(&path, "reformatted").unwrap();
        let error = begin_write(Some(&actor), &path, WriteIntent::Contextual, "edit")
            .await
            .err()
            .unwrap();
        assert!(
            error.contains(crate::coordination::file_provenance::EXTERNAL_OR_UNKNOWN.trim()),
            "an editor, a shell or a formatter must never be given a fabricated name: {error}"
        );

        let peer = unique("peer");
        record_read(Some(&peer), &path, "reformatted", 1, 1, 1, None);
        managed_write(&peer, &path, "peer").await.unwrap();
        std::fs::write(&path, "formatter").unwrap();
        let error = begin_write(Some(&actor), &path, WriteIntent::Contextual, "edit")
            .await
            .err()
            .unwrap();
        assert!(error.contains(&format!("written by {peer}")), "{error}");
        assert!(error.contains("does not record"), "{error}");
    }

    #[serial_test::serial(file_provenance)]
    #[tokio::test]
    async fn a_stale_refusal_names_the_writer_another_engine_recorded() {
        crate::coordination::file_provenance::reset_for_tests();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shared-with-a-peer");
        std::fs::write(&path, "before").unwrap();
        let key = resolve_key(&path).0;
        let store = Arc::new(
            refact_work_core::CoordinationStore::open_in_memory(
                &refact_work_core::CoordinationSettings::default(),
            )
            .await
            .unwrap(),
        );
        crate::coordination::file_provenance::install_sink(
            store,
            refact_work_core::ProjectKey::new("alpha"),
            "engine-peer",
            None,
        );
        let actor = unique("named-case");
        record_read(Some(&actor), &path, "before", 1, 1, 1, None);
        crate::coordination::file_provenance::observe(
            crate::coordination::file_provenance::ObservedActivity {
                file_key: key,
                file_alias: None,
                path: path.to_string_lossy().into_owned(),
                actor: Some("peer-chat".to_string()),
                tool: "patch".to_string(),
                access: refact_work_core::AccessKind::Write,
                digest_before: Some(digest_of("before")),
                digest_after: Some(digest_of("peer wrote this")),
                at_ms: now_ms() as i64,
            },
        );
        std::fs::write(&path, "peer wrote this").unwrap();

        let error = begin_write(Some(&actor), &path, WriteIntent::Contextual, "patch")
            .await
            .err()
            .expect("a file changed underneath a visible read must be refused");
        crate::coordination::file_provenance::reset_for_tests();

        assert!(
            error.contains("changed since this chat last read it"),
            "{error}"
        );
        assert!(
            error.contains("written by peer-chat using patch"),
            "a recorded cooperating writer has to be named: {error}"
        );
    }
}
