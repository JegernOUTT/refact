use super::*;
use serde_json::{Value, json};
use std::sync::atomic::AtomicU64;
use tokio::sync::mpsc;

const BOUND: Duration = Duration::from_secs(10);

fn key(root: &Path, chat_id: &str) -> SourceKey {
    SourceKey {
        root: root.canonicalize().unwrap(),
        kind: SourceKind::Normal,
        chat_id: chat_id.into(),
    }
}

fn encode(version: u64) -> Encoder {
    Box::new(move |out| {
        serde_json::to_writer_pretty(out, &json!({ "version": version })).map(|()| None)
    })
}

fn disk_version(path: &Path) -> u64 {
    let image: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    image["version"].as_u64().unwrap()
}

async fn until(rx: &mut watch::Receiver<Status>, predicate: impl Fn(&Status) -> bool) -> Status {
    tokio::time::timeout(BOUND, rx.wait_for(predicate))
        .await
        .unwrap()
        .unwrap()
        .clone()
}

struct Gate {
    entered: mpsc::UnboundedReceiver<(u64, std::sync::mpsc::Sender<()>)>,
    version: Arc<AtomicU64>,
}

impl Gate {
    fn bind(registry: &Registry, key: SourceKey, relative: &Path, version: u64) -> (Source, Self) {
        let (tx, entered) = mpsc::unbounded_channel();
        let live = Arc::new(AtomicU64::new(version));
        let read = live.clone();
        let source = registry
            .bind(
                key,
                Uuid::new_v4(),
                relative.into(),
                None,
                version,
                false,
                move || {
                    let version = read.load(Ordering::SeqCst);
                    let tx = tx.clone();
                    Box::pin(async move {
                        Some(SnapshotView {
                            version,
                            encode: Box::new(move |out| {
                                let (release, wait) = std::sync::mpsc::channel();
                                tx.send((version, release)).unwrap();
                                wait.recv_timeout(BOUND).unwrap();
                                encode(version)(out)
                            }),
                            delivery_ids: Default::default(),
                        })
                    })
                },
            )
            .unwrap();
        (
            source,
            Self {
                entered,
                version: live,
            },
        )
    }

    async fn entered(&mut self, expected_version: u64) -> std::sync::mpsc::Sender<()> {
        let (version, release) = tokio::time::timeout(BOUND, self.entered.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(version, expected_version);
        release
    }

    fn dirty(&self, source: &Source, version: u64) {
        self.version.store(version, Ordering::SeqCst);
        source.mark_dirty(version);
    }
}

#[tokio::test]
async fn pending_stays_visible_and_only_latest_successor_is_captured() {
    let dir = tempfile::tempdir().unwrap();
    let key = key(dir.path(), "coalesced");
    let relative = Path::new("sessions/chat.json");
    let path = key.root.join(relative);
    let registry = Registry::new(1);
    let (source, mut gate) = Gate::bind(&registry, key, relative, 1);
    let mut status = source.subscribe();
    let pending_since = status.borrow().pending_since.unwrap();
    let release = gate.entered(1).await;
    for version in 2..=100 {
        gate.dirty(&source, version);
    }
    assert_eq!(
        until(&mut status, |status| status.live_version == 100)
            .await
            .pending_since,
        Some(pending_since)
    );
    assert!(!path.exists());
    release.send(()).unwrap();
    let release = gate.entered(100).await;
    assert_eq!(disk_version(&path), 1);
    assert_eq!(
        until(&mut status, |status| status.saved_version == Some(1))
            .await
            .state,
        State::Pending
    );
    release.send(()).unwrap();
    assert_eq!(
        until(&mut status, |status| status.state == State::Saved)
            .await
            .saved_version,
        Some(100)
    );
    assert_eq!(disk_version(&path), 100);
    assert!(registry.close(Instant::now() + BOUND).await.is_empty());
    assert!(gate.entered.try_recv().is_err());
}

#[tokio::test]
async fn delayed_replaced_owner_cannot_publish() {
    let dir = tempfile::tempdir().unwrap();
    let key = key(dir.path(), "replace");
    let relative = Path::new("chat.json");
    let path = key.root.join(relative);
    let registry = Registry::new(2);
    let (old, mut old_gate) = Gate::bind(&registry, key.clone(), relative, 18);
    let old_release = old_gate.entered(18).await;
    let (new, mut new_gate) = Gate::bind(&registry, key.clone(), relative, 1);
    assert_ne!(old.id(), new.id());
    registry.unbind(&old);
    old_release.send(()).unwrap();
    let new_release = new_gate.entered(1).await;
    assert!(!path.exists());
    assert_eq!(old.status().saved_version, None);
    new_release.send(()).unwrap();
    assert!(registry.close(Instant::now() + BOUND).await.is_empty());
    assert_eq!(disk_version(&path), 1);
}

#[tokio::test]
async fn shutdown_reports_exact_unflushed_source_without_blocking_other_writers() {
    let dir = tempfile::tempdir().unwrap();
    let stuck = key(dir.path(), "stuck");
    let other = key(dir.path(), "other");
    let registry = Registry::new(2);
    let (source, mut held) = Gate::bind(&registry, stuck.clone(), Path::new("stuck.json"), 2);
    let release = held.entered(2).await;
    held.dirty(&source, 3);
    let (other_source, mut ready) = Gate::bind(&registry, other, Path::new("other.json"), 4);
    ready.entered(4).await.send(()).unwrap();
    until(&mut other_source.subscribe(), |status| {
        status.state == State::Saved
    })
    .await;
    let pending = registry.close(Instant::now()).await;
    assert_eq!(pending, vec![(stuck, source.status())]);
    assert_eq!(pending[0].1.live_version, 3);
    assert_eq!(pending[0].1.saved_version, None);
    release.send(()).unwrap();
    held.entered(3).await.send(()).unwrap();
    assert!(registry.close(Instant::now() + BOUND).await.is_empty());
}

#[cfg(unix)]
#[test]
fn verification_rejects_an_in_place_edit_after_publish() {
    use std::os::unix::fs::MetadataExt;
    let root = tempfile::tempdir().unwrap();
    let relative = Path::new("chat.json");
    let path = root.path().join(relative);
    let mut pin = None;
    publish_snapshot(
        root.path(),
        relative,
        &mut pin,
        encode(1),
        |_| true,
        sync_directory,
    )
    .unwrap();
    let pin = pin.unwrap();
    let stamp = verified_commit_stamp(&path, pin)
        .unwrap()
        .expect("writer bytes matched");
    let original = path.metadata().unwrap();
    let file = OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&path)
        .unwrap();
    serde_json::to_writer_pretty(&file, &json!({"version": 2})).unwrap();
    file.set_modified(original.modified().unwrap()).unwrap();
    assert_eq!(path.metadata().unwrap().ino(), original.ino());
    assert_eq!(path.metadata().unwrap().len(), original.len());
    assert_eq!(
        path.metadata().unwrap().modified().unwrap(),
        original.modified().unwrap()
    );
    assert!(verified_commit_stamp(&path, pin).unwrap().is_none());
    assert!(
        !stamp.matches(&path.metadata().unwrap()),
        "a same-size in-place edit must not be suppressed"
    );
}

#[test]
fn publication_is_atomic_and_uncertain_sync_does_not_lose_ownership() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let relative = Path::new("sessions/chat.json");
    let path = root.join(relative);
    let mut pin = None;
    publish_snapshot(
        &root,
        relative,
        &mut pin,
        encode(1),
        |_| true,
        sync_directory,
    )
    .unwrap();
    let failed = publish_snapshot(
        &root,
        relative,
        &mut pin,
        Box::new(|out| {
            out.write_all(b"{ unfinished")
                .map_err(serde_json::Error::io)?;
            Err(serde_json::Error::io(io::Error::other(
                "injected write failure",
            )))
        }),
        |_| true,
        sync_directory,
    );
    assert!(matches!(failed, Err(Failure::StorageUnavailable)));
    assert_eq!(disk_version(&path), 1);
    let uncertain = publish_snapshot(
        &root,
        relative,
        &mut pin,
        encode(2),
        |_| true,
        |_| Err(io::Error::other("injected directory sync failure")),
    );
    assert!(matches!(uncertain, Err(Failure::DurabilityUncertain)));
    assert_eq!(disk_version(&path), 2);
    publish_snapshot(
        &root,
        relative,
        &mut pin,
        encode(3),
        |_| true,
        sync_directory,
    )
    .unwrap();
    assert_eq!(disk_version(&path), 3);
    assert_eq!(pin, pin_for_bytes(&std::fs::read(&path).unwrap()));
    assert_eq!(
        std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
        2
    );
}

#[tokio::test]
async fn lock_contention_retries_and_a_stale_pin_never_replaces_the_winner() {
    let dir = tempfile::tempdir().unwrap();
    let key = key(dir.path(), "contended");
    let relative = Path::new("chat.json");
    let lock = source_lock(&key.root.join(relative.with_extension("trajectory.lock"))).unwrap();
    let registry = Registry::new(1);
    let (source, mut gate) = Gate::bind(&registry, key.clone(), relative, 1);
    gate.entered(1).await.send(()).unwrap();
    let busy = State::Failed {
        reason: Failure::SourceBusy,
    };
    until(&mut source.subscribe(), |status| status.state == busy).await;
    assert_eq!(source.subscribe().borrow().state, busy);
    drop(lock);
    gate.entered(1).await.send(()).unwrap();
    until(&mut source.subscribe(), |status| {
        status.state == State::Saved
    })
    .await;

    let stale_registry = Registry::new(1);
    let (stale, mut stale_gate) = Gate::bind(&stale_registry, key.clone(), relative, 2);
    stale_gate.entered(2).await.send(()).unwrap();
    let conflict = State::Failed {
        reason: Failure::SourceConflict,
    };
    until(&mut stale.subscribe(), |status| status.state == conflict).await;
    assert_eq!(disk_version(&key.root.join(relative)), 1);
    assert_eq!(stale.status().live_version, 2);
    assert_eq!(stale.status().saved_version, None);
}
