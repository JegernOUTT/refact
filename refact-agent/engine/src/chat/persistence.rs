use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions, TryLockError};
use std::future::Future;
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use refact_runtime_api::event_bus::payload::{
    ChatPersistenceFailure as Failure, ChatPersistencePayload as Status,
    ChatPersistenceState as State,
};
use sha2::{Digest, Sha256};
use tokio::sync::{Notify, Semaphore, oneshot, watch};
use tokio::time::Instant;
use uuid::Uuid;

pub(super) mod history;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) enum SourceKind {
    Normal,
    Task(String),
    Buddy(String),
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) struct SourceKey {
    pub root: PathBuf,
    pub kind: SourceKind,
    pub chat_id: String,
}

pub(super) type FilePin = Option<[u8; 32]>;
type Encoder = Box<dyn FnOnce(&mut dyn Write) -> serde_json::Result<Option<Projection>> + Send>;

pub(super) struct Projection {
    pub metadata: serde_json::Value,
    pub message_count: usize,
    pub metrics: super::trajectories::TrajectoryMetrics,
}

pub(super) struct CommittedProjection {
    pub pin: [u8; 32],
    pub projection: Projection,
}

/// How coarse file change times can be. Linux stamps local files from a clock that advances
/// once per scheduler tick; FAT keeps two seconds and some network file systems whole seconds.
#[cfg(unix)]
const CHANGE_TIME_GRANULARITY: Duration = Duration::from_secs(2);

#[cfg(unix)]
type FileIdentity = (u64, u64, u64, i64, i64, i64, i64);

/// A reading of the clock file change times come from (the coarse realtime clock on Linux), taken
/// before the metadata it is compared with; `None` when the clock could not be read.
#[derive(Clone, Copy, Debug)]
pub(super) struct StampTime(#[cfg(unix)] Option<(i64, i64)>);

impl StampTime {
    pub(super) fn now() -> Self {
        #[cfg(unix)]
        {
            #[cfg(any(target_os = "linux", target_os = "android"))]
            let clock = libc::CLOCK_REALTIME_COARSE;
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            let clock = libc::CLOCK_REALTIME;
            // SAFETY: an all-zero `timespec` is valid, and `clock_gettime` only writes the one it
            // gets.
            let mut now: libc::timespec = unsafe { std::mem::zeroed() };
            let read = unsafe { libc::clock_gettime(clock, &mut now) } == 0;
            Self(read.then(|| (now.tv_sec as i64, now.tv_nsec as i64)))
        }
        #[cfg(not(unix))]
        {
            Self()
        }
    }
}

/// The metadata of a file known to hold exactly the bytes `pin`.
///
/// Metadata cannot tell a file from a same-size rewrite made within the same change-time bucket:
/// an in-place edit that also restores the mtime keeps every field. The rule below is inspired by
/// Git's racily clean check and is best effort; it is not equivalent to Git's index safeguards. A
/// stamp whose file's mtime or ctime is not older than the moment its bytes were verified by more
/// than [`CHANGE_TIME_GRANULARITY`] (on the clock local file systems stamp with), lies after that
/// moment, or cannot be compared (a clock that could not be read, an unrepresentable time) is
/// racy, and then only the bytes vouch for the file. Every case the rule cannot decide counts as
/// racy.
///
/// Accepted residual risk, deliberately not closed further:
/// * a same-length rewrite that keeps every metadata field inside one change-time tick, while the
///   bytes are being read or between a verification and the metadata re-check that relies on it
///   ([`VerifiedFile::still_current`]);
/// * a file system clock behind this machine's by more than [`CHANGE_TIME_GRANULARITY`] (a network
///   file system's server lagging this host), which makes a fresh change look settled;
/// * a backward step of the wall clock after a stamp has settled, which can give a later
///   same-length rewrite the stamped metadata, so its bytes are not read.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) struct CommitStamp {
    #[cfg(unix)]
    identity: FileIdentity,
    pin: [u8; 32],
    racy: bool,
}

/// The file state a stamp was verified against, to re-check by metadata alone: cheap enough to
/// run under a lock, where the file must not be read.
#[derive(Clone, Copy)]
pub(super) struct VerifiedFile {
    #[cfg(unix)]
    identity: FileIdentity,
}

impl VerifiedFile {
    /// Whether `path` still has the metadata the stamp was verified with.
    pub(super) fn still_current(&self, path: &Path) -> bool {
        #[cfg(unix)]
        {
            std::fs::symlink_metadata(path)
                .ok()
                .as_ref()
                .and_then(CommitStamp::identity_of)
                == Some(self.identity)
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            false
        }
    }
}

/// What reading a file through an open handle found: the handle's metadata before and after the
/// read, and the pin of the bytes read.
#[cfg(unix)]
struct HandleRead {
    opened: FileIdentity,
    pin: [u8; 32],
    read: FileIdentity,
}

impl CommitStamp {
    #[cfg(unix)]
    fn identity_of(metadata: &std::fs::Metadata) -> Option<FileIdentity> {
        use std::os::unix::fs::MetadataExt;
        metadata.is_file().then(|| {
            (
                metadata.dev(),
                metadata.ino(),
                metadata.len(),
                metadata.mtime(),
                metadata.mtime_nsec(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            )
        })
    }

    /// Stamps the metadata of a file whose bytes were `pin`, verified at `verified_at`; the
    /// metadata must be read no earlier than `verified_at`.
    #[cfg(unix)]
    fn from_identity(identity: FileIdentity, pin: [u8; 32], verified_at: StampTime) -> Self {
        // A time before the epoch or with out-of-range nanoseconds cannot be compared.
        let nanos = |seconds: i64, nanos: i64| {
            (seconds >= 0 && (0..1_000_000_000).contains(&nanos))
                .then(|| i128::from(seconds) * 1_000_000_000 + i128::from(nanos))
        };
        let window = CHANGE_TIME_GRANULARITY.as_nanos() as i128;
        let settled = |seconds: i64, nanos_part: i64| {
            verified_at
                .0
                .and_then(|(at_seconds, at_nanos)| nanos(at_seconds, at_nanos))
                .zip(nanos(seconds, nanos_part))
                .is_some_and(|(at, changed)| at - changed > window)
        };
        Self {
            identity,
            pin,
            racy: !(settled(identity.3, identity.4) && settled(identity.5, identity.6)),
        }
    }

    /// The stamp of a file whose `metadata` was read after `verified_at`, when it held `pin`.
    pub(super) fn observed(
        metadata: &std::fs::Metadata,
        pin: [u8; 32],
        verified_at: StampTime,
    ) -> Option<Self> {
        #[cfg(unix)]
        {
            Some(Self::from_identity(
                Self::identity_of(metadata)?,
                pin,
                verified_at,
            ))
        }
        #[cfg(not(unix))]
        {
            let _ = (metadata, pin, verified_at);
            None
        }
    }

    /// Whether two metadata readings describe the same file state, as far as metadata can tell.
    pub(super) fn same_state(before: &std::fs::Metadata, after: &std::fs::Metadata) -> bool {
        #[cfg(unix)]
        {
            Self::identity_of(before).is_some()
                && Self::identity_of(before) == Self::identity_of(after)
        }
        #[cfg(not(unix))]
        {
            let _ = (before, after);
            false
        }
    }

    /// Whether `path` still holds the stamped bytes (blocking: a racy stamp reads the file).
    pub(super) fn unchanged(&self, path: &Path) -> bool {
        self.verify(path).is_some()
    }

    /// Checks that `path` still holds the stamped bytes, and returns the state it checked for a
    /// cheap metadata re-check later. Blocking: run it on the blocking pool, never under a lock.
    pub(super) fn verify(&self, path: &Path) -> Option<VerifiedFile> {
        #[cfg(unix)]
        {
            self.verify_with(
                || {
                    std::fs::symlink_metadata(path)
                        .ok()
                        .as_ref()
                        .and_then(Self::identity_of)
                },
                || {
                    #[cfg(test)]
                    racy_read_hook(RacyReadStage::BeforeOpen);
                    let mut file = open_for_pin(path).ok()?;
                    let opened = Self::identity_of(&file.metadata().ok()?)?;
                    // Read only the stamped file, and only to one byte past its length.
                    if opened != self.identity {
                        return None;
                    }
                    #[cfg(test)]
                    racy_read_hook(RacyReadStage::BeforeRead);
                    let pin = pin_of_exact_len(&mut file, opened.2).ok()??;
                    let read = Self::identity_of(&file.metadata().ok()?)?;
                    Some(HandleRead {
                        opened,
                        pin,
                        read,
                    })
                },
            )
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            None
        }
    }

    /// Metadata vouches for a settled stamp. A racy one is read through a handle whose own
    /// metadata, before and after the read, and the path's afterwards, all match the stamp: a
    /// file put in its place between the checks cannot pass.
    #[cfg(unix)]
    fn verify_with(
        &self,
        path_identity: impl Fn() -> Option<FileIdentity>,
        read: impl FnOnce() -> Option<HandleRead>,
    ) -> Option<VerifiedFile> {
        if path_identity()? != self.identity {
            return None;
        }
        if self.racy {
            let read = read()?;
            if read.opened != self.identity
                || read.pin != self.pin
                || read.read != self.identity
                || path_identity()? != self.identity
            {
                return None;
            }
        }
        Some(VerifiedFile {
            identity: self.identity,
        })
    }
}

type CaptureFuture = Pin<Box<dyn Future<Output = Option<SnapshotView>> + Send>>;
type Capture = Box<dyn Fn() -> CaptureFuture + Send + Sync>;

pub(super) struct SnapshotView {
    pub version: u64,
    pub encode: Encoder,
    /// Stable delivery ids of the messages this snapshot writes.
    pub delivery_ids: Arc<HashSet<String>>,
}

#[derive(Clone)]
pub(super) struct Source(Arc<Incarnation>);

struct Incarnation {
    id: String,
    key: SourceKey,
    relative_path: PathBuf,
    capture: Capture,
    backing: Mutex<Backing>,
    state: Mutex<DirtyState>,
    revoked: AtomicBool,
    ready: Arc<Notify>,
    status: watch::Sender<Status>,
}

struct Backing {
    pin: FilePin,
    publishing: FilePin,
    committed: Option<(u64, CommittedProjection)>,
    indexed: Option<CommitStamp>,
}

struct DirtyState {
    live: u64,
    saved: Option<u64>,
    pending_since: Option<u64>,
    failure: Option<Failure>,
    /// The version and delivery ids of the last snapshot known to be on disk.
    committed: Option<(u64, Arc<HashSet<String>>)>,
}

impl DirtyState {
    fn status(&self, incarnation: &str) -> Status {
        Status {
            incarnation: incarnation.into(),
            live_version: self.live,
            saved_version: self.saved,
            pending_since: self.pending_since,
            state: match self.failure {
                Some(reason) => State::Failed {
                    reason,
                },
                None if self.saved == Some(self.live) => State::Saved,
                None => State::Pending,
            },
        }
    }
}

fn time_ms() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}

impl Source {
    pub(super) fn mark_dirty(&self, version: u64) {
        let mut state = self.0.state.lock().unwrap();
        if version <= state.live {
            return;
        }
        state.live = version;
        state.pending_since.get_or_insert_with(time_ms);
        drop(state);
        self.0.ready.notify_one();
    }

    pub(super) fn id(&self) -> &str {
        &self.0.id
    }

    pub(super) fn status(&self) -> Status {
        self.0.state.lock().unwrap().status(self.id())
    }

    pub(super) fn with_current_status<T>(&self, publish: impl FnOnce(&Status) -> T) -> Option<T> {
        let state = self.0.state.lock().unwrap();
        (!self.is_revoked()).then(|| publish(&state.status(self.id())))
    }

    pub(super) fn subscribe(&self) -> watch::Receiver<Status> {
        self.0.status.subscribe()
    }

    /// The version and stable delivery ids of the last snapshot this writer
    /// committed to disk (or bound over, clean): what a commit proves is held.
    pub(super) fn committed_deliveries(&self) -> Option<(u64, Arc<HashSet<String>>)> {
        self.0.state.lock().unwrap().committed.clone()
    }

    /// Records what the file this writer was bound over, clean, holds.
    pub(super) fn seed_committed_deliveries(&self, version: u64, ids: Arc<HashSet<String>>) {
        let mut state = self.0.state.lock().unwrap();
        if state.saved == Some(version) && state.committed.is_none() {
            state.committed = Some((version, ids));
        }
    }

    fn publish_status(&self) -> Status {
        let status = self.status();
        self.0.status.send_if_modified(|current| {
            if *current == status {
                return false;
            }
            *current = status.clone();
            true
        });
        status
    }

    pub(super) fn has_saved_backing(&self) -> bool {
        self.0.backing.lock().unwrap().pin.is_some()
    }

    pub(super) fn matches_backing(&self, pin: FilePin) -> bool {
        let backing = self.0.backing.lock().unwrap();
        pin.is_some() && (backing.publishing == pin || backing.pin == pin)
    }

    pub(super) fn take_projection(&self, version: u64) -> Option<CommittedProjection> {
        let mut backing = self.0.backing.lock().unwrap();
        if backing.committed.as_ref()?.0 != version {
            return None;
        }
        backing.committed.take().map(|(_, commit)| commit)
    }

    pub(super) fn owns_commit(&self, pin: [u8; 32]) -> bool {
        !self.is_revoked() && self.0.backing.lock().unwrap().pin == Some(pin)
    }

    pub(super) fn mark_indexed(&self, pin: [u8; 32], stamp: CommitStamp) {
        let mut backing = self.0.backing.lock().unwrap();
        if backing.pin == Some(pin) {
            backing.indexed = Some(stamp);
        }
    }

    pub(super) fn indexed_stamp(&self, path: &Path) -> Option<CommitStamp> {
        if self.is_revoked() || self.0.key.root.join(&self.0.relative_path) != path {
            return None;
        }
        self.0.backing.lock().unwrap().indexed
    }

    pub(super) fn revoke(&self) {
        let _state = self.0.state.lock().unwrap();
        self.0.revoked.store(true, Ordering::Release);
        self.0.ready.notify_one();
    }

    fn is_revoked(&self) -> bool {
        self.0.revoked.load(Ordering::Acquire)
    }
}

struct Slot {
    current: Mutex<Option<Source>>,
    ready: Arc<Notify>,
}

#[derive(Clone)]
pub(super) struct Registry(Arc<RegistryInner>);

struct RegistryInner {
    slots: Mutex<HashMap<SourceKey, Arc<Slot>>>,
    capacity: Arc<Semaphore>,
    #[cfg(any(test, feature = "test-support"))]
    concurrency: u32,
    closing: AtomicBool,
    progress: Notify,
}

impl Default for Registry {
    fn default() -> Self {
        Self::new(4)
    }
}

impl Registry {
    pub(super) fn new(concurrency: usize) -> Self {
        assert!(concurrency > 0);
        Self(Arc::new(RegistryInner {
            slots: Mutex::new(HashMap::new()),
            capacity: Arc::new(Semaphore::new(concurrency)),
            #[cfg(any(test, feature = "test-support"))]
            concurrency: concurrency.try_into().unwrap(),
            closing: AtomicBool::new(false),
            progress: Notify::new(),
        }))
    }

    #[cfg(test)]
    pub(super) fn has_chat_binding(&self, chat_id: &str) -> bool {
        self.0
            .slots
            .lock()
            .unwrap()
            .iter()
            .any(|(key, slot)| key.chat_id == chat_id && slot.current.lock().unwrap().is_some())
    }

    #[cfg(test)]
    pub(super) fn is_current_unrevoked(&self, source: &Source) -> bool {
        let slots = self.0.slots.lock().unwrap();
        slots.get(&source.0.key).is_some_and(|slot| {
            slot.current
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(&source.0, &current.0) && !source.is_revoked())
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(super) async fn block_writers(&self) -> tokio::sync::OwnedSemaphorePermit {
        tokio::time::timeout(
            Duration::from_secs(10),
            self.0
                .capacity
                .clone()
                .acquire_many_owned(self.0.concurrency),
        )
        .await
        .expect("trajectory writers did not drain")
        .unwrap()
    }

    pub(super) fn bind(
        &self,
        key: SourceKey,
        incarnation: Uuid,
        relative_path: PathBuf,
        pin: FilePin,
        version: u64,
        saved: bool,
        capture: impl Fn() -> CaptureFuture + Send + Sync + 'static,
    ) -> Option<Source> {
        let mut slots = self.0.slots.lock().unwrap();
        if self.0.closing.load(Ordering::Acquire) {
            return None;
        }
        let slot = slots
            .entry(key.clone())
            .or_insert_with(|| {
                let slot = Arc::new(Slot {
                    current: Mutex::new(None),
                    ready: Arc::new(Notify::new()),
                });
                tokio::spawn(run_source(
                    Arc::downgrade(&self.0),
                    key.clone(),
                    slot.clone(),
                ));
                slot
            })
            .clone();
        let id = incarnation.simple().to_string();
        let state = DirtyState {
            live: version,
            saved: saved.then_some(version),
            pending_since: (!saved).then(time_ms),
            failure: None,
            committed: None,
        };
        let (status, _) = watch::channel(state.status(&id));
        let source = Source(Arc::new(Incarnation {
            id,
            key: key.clone(),
            relative_path,
            capture: Box::new(capture),
            backing: Mutex::new(Backing {
                pin,
                publishing: None,
                committed: None,
                indexed: None,
            }),
            state: Mutex::new(state),
            revoked: AtomicBool::new(false),
            ready: slot.ready.clone(),
            status,
        }));
        let mut current = slot.current.lock().unwrap();
        if let Some(previous) = current.as_ref() {
            previous.revoke();
        }
        *current = Some(source.clone());
        slot.ready.notify_one();
        Some(source)
    }

    pub(super) fn revoke_current(&self, key: &SourceKey) {
        let slots = self.0.slots.lock().unwrap();
        if let Some(slot) = slots.get(key) {
            if let Some(source) = slot.current.lock().unwrap().take() {
                source.revoke();
            }
        }
    }

    pub(super) fn unbind(&self, source: &Source) {
        let key = &source.0.key;
        let slots = self.0.slots.lock().unwrap();
        let Some(slot) = slots.get(key) else { return };
        let mut current = slot.current.lock().unwrap();
        if current
            .as_ref()
            .is_some_and(|live| Arc::ptr_eq(&live.0, &source.0))
        {
            source.revoke();
            *current = None;
        }
    }

    pub(super) async fn close(&self, deadline: Instant) -> Vec<(SourceKey, Status)> {
        {
            let slots = self.0.slots.lock().unwrap();
            self.0.closing.store(true, Ordering::Release);
            for slot in slots.values() {
                slot.ready.notify_one();
            }
        }
        loop {
            let progress = self.0.progress.notified();
            tokio::pin!(progress);
            progress.as_mut().enable();
            let pending = self.pending();
            if pending.is_empty() || Instant::now() >= deadline {
                return pending;
            }
            if tokio::time::timeout_at(deadline, progress).await.is_err() {
                return self.pending();
            }
        }
    }

    fn pending(&self) -> Vec<(SourceKey, Status)> {
        let slots = self.0.slots.lock().unwrap();
        slots
            .iter()
            .filter_map(|(key, slot)| {
                let status = slot.current.lock().unwrap().as_ref()?.status();
                (status.state != State::Saved).then(|| (key.clone(), status))
            })
            .collect()
    }
}

impl Drop for RegistryInner {
    fn drop(&mut self) {
        for slot in self.slots.get_mut().unwrap().values() {
            slot.ready.notify_one();
        }
    }
}

async fn run_source(registry: std::sync::Weak<RegistryInner>, key: SourceKey, slot: Arc<Slot>) {
    let mut retry_at = None;
    let mut failures: u32 = 0;
    let mut last_id = String::new();
    let mut closing_attempted = false;
    loop {
        let mut wake = Box::pin(slot.ready.notified());
        wake.as_mut().enable();
        let Some(owner) = registry.upgrade() else {
            return;
        };
        let current = slot.current.lock().unwrap().clone();
        let closing = owner.closing.load(Ordering::Acquire);
        let Some(source) = current else {
            let mut slots = owner.slots.lock().unwrap();
            if slot.current.lock().unwrap().is_none() {
                slots.remove(&key);
                owner.progress.notify_waiters();
                return;
            }
            continue;
        };
        if source.is_revoked() {
            drop(owner);
            wake.await;
            continue;
        }
        if last_id != source.id() {
            last_id = source.id().into();
            retry_at = None;
            failures = 0;
            closing_attempted = false;
        }
        let status = source.publish_status();
        if status.state == State::Saved
            || matches!(
                status.state,
                State::Failed {
                    reason: Failure::SourceConflict
                }
            )
            || (closing && closing_attempted && retry_at.is_some())
        {
            drop(owner);
            wake.await;
            continue;
        }
        if let Some(when) = retry_at.filter(|_| !closing) {
            if Instant::now() < when {
                drop(owner);
                tokio::select! { _ = wake => {}, _ = tokio::time::sleep_until(when) => {} }
                continue;
            }
        }
        let capacity = owner.capacity.clone();
        drop(owner);
        let permit = tokio::select! {
            _ = &mut wake => continue,
            permit = capacity.acquire_owned() => permit.expect("writer pool remains open"),
        };
        if source.is_revoked() {
            continue;
        }
        let captured = tokio::select! {
            _ = &mut wake => continue,
            view = (source.0.capture)() => view,
        };
        drop(wake);
        closing_attempted |= closing;
        let mut written_ids = None;
        let (version, result) = match captured {
            Some(view) if view.version >= status.live_version => {
                let version = view.version;
                written_ids = Some(view.delivery_ids.clone());
                let (tx, mut rx) = oneshot::channel();
                let root = key.root.clone();
                let source = source.clone();
                let started = std::thread::Builder::new()
                    .name("chat-storage".into())
                    .spawn(move || {
                        let _permit = permit;
                        let mut pin = source.0.backing.lock().unwrap().pin;
                        let result = publish_snapshot(
                            &root,
                            &source.0.relative_path,
                            &mut pin,
                            view.encode,
                            |next_pin| {
                                source.0.backing.lock().unwrap().publishing = next_pin;
                                !source.is_revoked()
                            },
                            sync_directory,
                        );
                        let mut backing = source.0.backing.lock().unwrap();
                        if backing.pin != pin {
                            backing.indexed = None;
                        }
                        backing.pin = pin;
                        backing.publishing = None;
                        let result = result.map(|committed| {
                            backing.committed = committed.map(|value| (version, value));
                        });
                        let _ = tx.send(result);
                    });
                let result = if started.is_ok() {
                    loop {
                        tokio::select! {
                            result = &mut rx => break result.unwrap_or(Err(Failure::StorageUnavailable)),
                            _ = slot.ready.notified() => {
                                let current = slot.current.lock().unwrap().clone();
                                if let Some(current) = current {
                                    current.publish_status();
                                }
                            }
                        }
                    }
                } else {
                    Err(Failure::StorageUnavailable)
                };
                (version, result)
            }
            _ => (status.live_version, Err(Failure::OwnerUnavailable)),
        };
        if source.is_revoked() {
            continue;
        }
        {
            let mut state = source.0.state.lock().unwrap();
            match result {
                Ok(()) => {
                    state.saved = Some(version);
                    if let Some(ids) = written_ids.take() {
                        state.committed = Some((version, ids));
                    }
                    state.live = state.live.max(version);
                    state.failure = None;
                    if state.saved == Some(state.live) {
                        state.pending_since = None;
                    }
                    retry_at = None;
                    failures = 0;
                }
                Err(reason) => {
                    state.failure = Some(reason);
                    failures = failures.saturating_add(1);
                    let cap_ms: u64 = (100 << (failures - 1).min(6)).min(5_000);
                    let jitter = u64::from(Uuid::new_v4().as_bytes()[0]) % (cap_ms / 4 + 1);
                    retry_at = Some(Instant::now() + Duration::from_millis(cap_ms - jitter));
                }
            }
        }
        source.publish_status();
        if let Some(owner) = registry.upgrade() {
            owner.progress.notify_waiters();
        }
    }
}

pub(super) fn pin_for_bytes(bytes: &[u8]) -> FilePin {
    Some(Sha256::digest(bytes).into())
}

/// A stamp of `path` holding exactly the bytes `pin`, or `None`. It never waits: a file that
/// changed too recently for its metadata to vouch for it gets a racy stamp (see [`CommitStamp`]).
/// The bytes are read through a handle whose metadata matches the path's before and after the
/// read, so a file put in its place cannot be stamped; the open does not wait on a FIFO or follow
/// a symlink, and the read stops one byte past the length the metadata gave.
pub(super) fn verified_commit_stamp(path: &Path, pin: [u8; 32]) -> io::Result<Option<CommitStamp>> {
    let verified_at = StampTime::now();
    let Ok(before) = std::fs::symlink_metadata(path) else {
        return Ok(None);
    };
    let Some(stamp) = CommitStamp::observed(&before, pin, verified_at) else {
        return Ok(None);
    };
    #[cfg(test)]
    racy_read_hook(RacyReadStage::BeforeOpen);
    let mut file = match open_for_pin(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound || refused_link(&error) => {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    if !CommitStamp::same_state(&before, &file.metadata()?) {
        return Ok(None);
    }
    #[cfg(test)]
    racy_read_hook(RacyReadStage::BeforeRead);
    if pin_of_exact_len(&mut file, before.len())? != Some(pin) {
        return Ok(None);
    }
    let unchanged = CommitStamp::same_state(&before, &file.metadata()?)
        && std::fs::symlink_metadata(path)
            .is_ok_and(|after| CommitStamp::same_state(&before, &after));
    Ok(unchanged.then_some(stamp))
}

/// Opens `path` to read the bytes a stamp vouches for. On Unix the open neither waits for a
/// writer of a FIFO put in the file's place nor follows a symlink; callers compare the handle's
/// metadata with the expected file before they read from it.
fn open_for_pin(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(path)
    }
    #[cfg(not(unix))]
    {
        File::open(path)
    }
}

/// Whether `open_for_pin` refused a symlink in the file's place (a changed file, not an error).
fn refused_link(error: &io::Error) -> bool {
    #[cfg(unix)]
    {
        matches!(error.raw_os_error(), Some(code) if code == libc::ELOOP || code == libc::EMLINK)
    }
    #[cfg(not(unix))]
    {
        let _ = error;
        false
    }
}

/// The pin of `reader`'s bytes if it holds exactly `len` of them. It reads at most one byte past
/// `len`, so a file that grows while it is read costs a bounded read; more or fewer bytes give
/// `None`.
fn pin_of_exact_len(reader: &mut impl Read, len: u64) -> io::Result<Option<[u8; 32]>> {
    let mut limited = reader.take(len.saturating_add(1));
    let mut digest = Sha256::new();
    let mut total = 0u64;
    let mut bytes = [0; 32 * 1024];
    loop {
        let read = limited.read(&mut bytes)?;
        if read == 0 {
            return Ok((total == len).then(|| digest.finalize().into()));
        }
        #[cfg(test)]
        PINNED_BYTES.with(|pinned| pinned.set(pinned.get() + read as u64));
        total += read as u64;
        digest.update(&bytes[..read]);
    }
}

fn pin_of_reader(reader: &mut impl Read) -> io::Result<[u8; 32]> {
    let mut digest = Sha256::new();
    let mut bytes = [0; 32 * 1024];
    loop {
        let read = reader.read(&mut bytes)?;
        if read == 0 {
            return Ok(digest.finalize().into());
        }
        #[cfg(test)]
        PINNED_BYTES.with(|pinned| pinned.set(pinned.get() + read as u64));
        digest.update(&bytes[..read]);
    }
}

/// Where a racy read is, for tests that change the file at that point.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RacyReadStage {
    /// The path's metadata matched; the file is about to be opened.
    BeforeOpen,
    /// The opened handle's metadata was read; its bytes are about to be.
    BeforeRead,
}

#[cfg(test)]
thread_local! {
    pub(super) static RACY_READ_HOOK: std::cell::RefCell<Option<Box<dyn FnMut(RacyReadStage)>>> =
        const { std::cell::RefCell::new(None) };
    /// Bytes this thread's pin readers hashed.
    pub(super) static PINNED_BYTES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn racy_read_hook(stage: RacyReadStage) {
    RACY_READ_HOOK.with(|hook| {
        if let Some(hook) = hook.borrow_mut().as_mut() {
            hook(stage);
        }
    });
}

pub(super) fn file_pin(path: &Path) -> io::Result<FilePin> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    pin_of_reader(&mut file).map(Some)
}

struct PinWriter<W> {
    inner: W,
    digest: Sha256,
}

impl<W: Write> Write for PinWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(bytes)?;
        self.digest.update(&bytes[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// An exclusive lock on a persistence lock file, released explicitly when dropped.
///
/// The lock belongs to the open file description, which a child that another thread forks
/// shares until its exec closes the close-on-exec descriptor. Closing only this descriptor could
/// keep the lock after the guard is gone, and the next writer would see `SourceBusy`.
#[derive(Debug)]
pub struct SourceLock(File);

impl Drop for SourceLock {
    fn drop(&mut self) {
        if let Err(error) = self.0.unlock() {
            tracing::warn!("failed to release a chat persistence lock: {error}");
        }
    }
}

pub(super) fn source_lock(path: &Path) -> Result<SourceLock, Failure> {
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let lock = options
        .open(path)
        .map_err(|_| Failure::StorageUnavailable)?;
    lock.try_lock().map_err(|error| match error {
        TryLockError::WouldBlock => Failure::SourceBusy,
        TryLockError::Error(_) => Failure::StorageUnavailable,
    })?;
    Ok(SourceLock(lock))
}

fn publish_snapshot(
    root: &Path,
    relative: &Path,
    pin: &mut FilePin,
    encode: Encoder,
    current: impl Fn(FilePin) -> bool,
    sync: impl Fn(&Path) -> io::Result<()>,
) -> Result<Option<CommittedProjection>, Failure> {
    let checked = |relative| {
        super::trajectory_archive::checked_path(root, relative)
            .map_err(|_| Failure::StorageUnavailable)
    };
    let path = checked(relative)?;
    let parent = path.parent().ok_or(Failure::StorageUnavailable)?;
    std::fs::create_dir_all(parent).map_err(|_| Failure::StorageUnavailable)?;
    checked(relative)?;
    let mut temporary = tempfile::Builder::new()
        .prefix(".trajectory-")
        .suffix(".tmp")
        .tempfile_in(parent)
        .map_err(|_| Failure::StorageUnavailable)?;
    let (new_pin, projection) = {
        let mut writer = PinWriter {
            inner: temporary.as_file_mut(),
            digest: Sha256::new(),
        };
        let mut buffered = BufWriter::new(&mut writer);
        let projection = encode(&mut buffered).map_err(|error| {
            if error.is_io() {
                Failure::StorageUnavailable
            } else {
                Failure::Encode
            }
        })?;
        buffered.flush().map_err(|_| Failure::StorageUnavailable)?;
        drop(buffered);
        (writer.digest.finalize().into(), projection)
    };
    temporary
        .as_file()
        .sync_all()
        .map_err(|_| Failure::StorageUnavailable)?;
    let lock_path = relative.with_extension("trajectory.lock");
    let _lock = source_lock(&checked(&lock_path)?)?;
    checked(relative)?;
    if file_pin(&path).map_err(|_| Failure::StorageUnavailable)? != *pin {
        return Err(Failure::SourceConflict);
    }
    if !current(Some(new_pin)) {
        return Err(Failure::OwnerUnavailable);
    }
    replace_file(temporary.path(), &path).map_err(|_| Failure::StorageUnavailable)?;
    *pin = Some(new_pin);
    for dir in parent.ancestors().take_while(|dir| dir.starts_with(root)) {
        sync(dir).map_err(|_| Failure::DurabilityUncertain)?;
    }
    Ok(projection.map(|projection| CommittedProjection {
        pin: new_pin,
        projection,
    }))
}

#[cfg(not(windows))]
pub(super) fn replace_file(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::rename(from, to)
}

#[cfg(unix)]
fn sync_directory(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

#[cfg(windows)]
pub(super) fn replace_file(temporary: &Path, path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32;
        fn SetFileAttributesW(path: *const u16, attributes: u32) -> i32;
    }

    let wide = |path: &Path| {
        path.as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>()
    };
    let from = wide(temporary);
    let to = wide(path);
    if unsafe { SetFileAttributesW(from.as_ptr(), FILE_ATTRIBUTE_NORMAL) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe {
        MoveFileExW(
            from.as_ptr(),
            to.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(unix))]
fn sync_directory(_: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests;
