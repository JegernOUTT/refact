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
async fn blocking_writers_waits_for_an_active_snapshot_and_holds_the_next_one() {
    let dir = tempfile::tempdir().unwrap();
    let key = key(dir.path(), "drain");
    let relative = Path::new("chat.json");
    let path = key.root.join(relative);
    let registry = Registry::new(2);
    let (source, mut gate) = Gate::bind(&registry, key, relative, 1);
    let release = gate.entered(1).await;
    let writers = registry.block_writers();
    tokio::pin!(writers);
    let pending = futures::poll!(&mut writers).is_pending();
    release.send(()).unwrap();
    assert!(pending, "an encoder still owns its temporary file");
    let held = writers.await;
    assert_eq!(disk_version(&path), 1);
    assert_eq!(held.num_permits(), 2);
    gate.dirty(&source, 2);
    until(&mut source.subscribe(), |s| s.live_version == 2).await;
    assert_eq!(disk_version(&path), 1);
    assert!(matches!(
        gate.entered.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    drop(held);
    gate.entered(2).await.send(()).unwrap();
    assert!(registry.close(Instant::now() + BOUND).await.is_empty());
    assert_eq!(disk_version(&path), 2);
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
    // File change times tick with a coarse clock (once per scheduler tick on Linux). Without the
    // directory sync the edit below lands in the commit's tick almost every round, as it does on
    // fast storage with the sync, and keeps every metadata field the stamp holds.
    let no_sync = |_: &Path| -> io::Result<()> { Ok(()) };
    for round in 0..20 {
        let sync: &dyn Fn(&Path) -> io::Result<()> = if round == 0 {
            &sync_directory
        } else {
            &no_sync
        };
        // publish_snapshot requires a canonical archive root.
        let root = crate::test_paths::tempdir();
        let relative = Path::new("chat.json");
        let path = root.path().join(relative);
        let mut pin = None;
        publish_snapshot(root.path(), relative, &mut pin, encode(1), |_| true, sync).unwrap();
        let pin = pin.unwrap();
        let stamp = verified_commit_stamp(&path, pin)
            .unwrap()
            .expect("writer bytes matched");
        assert!(
            stamp.unchanged(&path),
            "round {round}: the commit is unchanged"
        );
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
            !stamp.unchanged(&path),
            "round {round}: a same-size in-place edit must not be suppressed"
        );
    }
}

/// A file system that keeps whole seconds (fixed timestamps here) gives a rewrite within that
/// second the very same metadata: only the bytes, read through a handle that is still the stamped
/// file, can vouch for a stamp taken in that window.
#[cfg(unix)]
#[test]
fn racy_stamp_compares_bytes_where_metadata_cannot_tell() {
    let second = 1_700_000_000;
    let identity = (1, 2, 64, second, 0, second, 0);
    let replaced = (1, 3, 64, second, 0, second, 0);
    let touched = (1, 2, 64, second, 0, second + 1, 0);
    let at = |seconds: i64, nanos: i64| StampTime(Some((seconds, nanos)));
    let committed = [1; 32];
    let rewritten = [2; 32];
    let unread = || -> Option<HandleRead> { panic!("a settled stamp must not read the file") };
    let read = |opened, pin, read| {
        move || {
            Some(HandleRead {
                opened,
                pin,
                read,
            })
        }
    };
    // Within the granularity of the change time or at its edge, before the change (a clock stepped
    // back, a remote clock ahead), or without a clock reading: racy, so equal metadata is not enough.
    for verified_at in [
        at(second, 500_000_000),
        at(second + 2, 0),
        at(second - 5, 0),
        StampTime(None),
    ] {
        let stamp = CommitStamp::from_identity(identity, committed, verified_at);
        assert!(stamp.racy);
        assert!(stamp
            .verify_with(|| Some(identity), read(identity, committed, identity))
            .is_some());
        assert!(stamp
            .verify_with(|| Some(identity), read(identity, rewritten, identity))
            .is_none());
        assert!(stamp.verify_with(|| Some(identity), || None).is_none());
        // A file put in its place between the path check and the open.
        assert!(stamp
            .verify_with(|| Some(identity), read(replaced, committed, replaced))
            .is_none());
        // Changed while it was read.
        assert!(stamp
            .verify_with(|| Some(identity), read(identity, committed, touched))
            .is_none());
        // Replaced at the path after the read.
        let checks = std::cell::Cell::new(0);
        let moved_after_read = || {
            checks.set(checks.get() + 1);
            Some(if checks.get() == 1 {
                identity
            } else {
                replaced
            })
        };
        assert!(stamp
            .verify_with(moved_after_read, read(identity, committed, identity))
            .is_none());
        assert!(stamp.verify_with(|| Some(touched), unread).is_none());
    }
    // Change times that cannot be compared are racy too.
    for odd in [
        (1, 2, 64, -1, 0, -1, 0),
        (1, 2, 64, second, 1_000_000_000, second, 0),
    ] {
        assert!(CommitStamp::from_identity(odd, committed, at(second + 10, 0)).racy);
    }
    // Verified more than the granularity after both change times: later writes get later ones,
    // so metadata vouches without reading the file.
    let settled = CommitStamp::from_identity(identity, committed, at(second + 2, 1));
    assert!(!settled.racy);
    assert!(settled.verify_with(|| Some(identity), unread).is_some());
    assert!(settled.verify_with(|| Some(touched), unread).is_none());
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

#[test]
fn source_lock_is_released_on_drop_while_a_duplicate_descriptor_is_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chat.trajectory.lock");
    let held = source_lock(&path).unwrap();
    // What a child that another thread forks holds until its exec closes the descriptor.
    let inherited = held.0.try_clone().unwrap();
    assert!(matches!(source_lock(&path), Err(Failure::SourceBusy)));
    drop(held);
    let reacquired = source_lock(&path).unwrap();
    drop(inherited);
    assert!(matches!(source_lock(&path), Err(Failure::SourceBusy)));
    drop(reacquired);
    source_lock(&path).unwrap();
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

/// A file written just now, a racy stamp of it, and its pin.
#[cfg(unix)]
fn racy_file(dir: &Path, len: usize) -> (PathBuf, CommitStamp, [u8; 32]) {
    let path = dir.join("chat.json");
    let bytes = vec![b'a'; len];
    std::fs::write(&path, &bytes).unwrap();
    let pin = pin_for_bytes(&bytes).unwrap();
    let metadata = std::fs::symlink_metadata(&path).unwrap();
    let stamp = CommitStamp::observed(&metadata, pin, StampTime::now()).unwrap();
    assert!(stamp.racy, "a file written just now has a racy stamp");
    (path, stamp, pin)
}

/// Whether the racy check `check` accepts `path`, with `hook` run at each stage of its read.
#[cfg(unix)]
fn racy_check(
    check: &str,
    path: &Path,
    stamp: &CommitStamp,
    pin: [u8; 32],
    hook: impl FnMut(RacyReadStage) + 'static,
) -> bool {
    RACY_READ_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    let accepted = match check {
        "verify" => stamp.verify(path).is_some(),
        _ => verified_commit_stamp(path, pin).unwrap().is_some(),
    };
    RACY_READ_HOOK.with(|slot| *slot.borrow_mut() = None);
    accepted
}

/// A FIFO, or a symlink to one, put where the stamped file was makes a racy check fail at once:
/// it neither waits for a writer nor follows the link.
#[cfg(unix)]
#[test]
fn racy_reads_do_not_block_on_a_fifo_or_follow_a_symlink_put_in_place() {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    for swap in ["fifo", "symlink to a fifo"] {
        for check in ["verify", "commit stamp"] {
            let dir = tempfile::tempdir().unwrap();
            let (path, stamp, pin) = racy_file(dir.path(), 64);
            let fifo = dir.path().join("fifo");
            let name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
            let (done, finished) = std::sync::mpsc::channel();
            let (target, source) = (path.clone(), fifo.clone());
            std::thread::spawn(move || {
                let put_in_place = move |stage| {
                    if stage != RacyReadStage::BeforeOpen {
                        return;
                    }
                    if swap == "fifo" {
                        std::fs::rename(&source, &target).unwrap();
                    } else {
                        std::fs::remove_file(&target).unwrap();
                        std::os::unix::fs::symlink(&source, &target).unwrap();
                    }
                };
                let accepted = racy_check(check, &path, &stamp, pin, put_in_place);
                let _ = done.send(accepted);
            });
            match finished.recv_timeout(Duration::from_secs(10)) {
                Ok(accepted) => assert!(!accepted, "{check}: a {swap} put in place passed"),
                Err(_) => {
                    // Let the blocked open finish (a writer opens and closes the FIFO), then fail.
                    let fifo_now = if swap == "fifo" {
                        dir.path().join("chat.json")
                    } else {
                        fifo
                    };
                    let _ = OpenOptions::new()
                        .write(true)
                        .custom_flags(libc::O_NONBLOCK)
                        .open(fifo_now);
                    panic!("{check}: the racy read blocked on a {swap} put in place of the file");
                }
            }
        }
    }
}

/// A racy read hashes at most one byte past the stamped length, however much the file grows
/// while it is read.
#[cfg(unix)]
#[test]
fn racy_reads_stop_one_byte_past_the_stamped_length() {
    const LEN: usize = 64 * 1024;
    for check in ["verify", "commit stamp"] {
        let dir = tempfile::tempdir().unwrap();
        let (path, stamp, pin) = racy_file(dir.path(), LEN);
        let grow = path.clone();
        PINNED_BYTES.with(|pinned| pinned.set(0));
        let accepted = racy_check(check, &path, &stamp, pin, move |stage| {
            if stage == RacyReadStage::BeforeRead {
                let mut file = OpenOptions::new().append(true).open(&grow).unwrap();
                file.write_all(&vec![b'b'; 8 << 20]).unwrap();
            }
        });
        assert!(
            !accepted,
            "{check}: a file that grew while it was read passed"
        );
        let hashed = PINNED_BYTES.with(|pinned| pinned.get());
        assert!(
            hashed <= LEN as u64 + 1,
            "{check}: hashed {hashed} bytes for a {LEN}-byte stamp"
        );
    }
}

/// A racy read compares the opened file with the stamped one before it hashes anything: a
/// replacement put in place before the open costs no read.
#[cfg(unix)]
#[test]
fn racy_reads_check_the_opened_file_before_hashing_it() {
    for check in ["verify", "commit stamp"] {
        let dir = tempfile::tempdir().unwrap();
        let (path, stamp, pin) = racy_file(dir.path(), 64 * 1024);
        let replacement = dir.path().join("replacement.json");
        std::fs::write(&replacement, vec![b'c'; 1 << 20]).unwrap();
        let target = path.clone();
        PINNED_BYTES.with(|pinned| pinned.set(0));
        let accepted = racy_check(check, &path, &stamp, pin, move |stage| {
            if stage == RacyReadStage::BeforeOpen {
                std::fs::rename(&replacement, &target).unwrap();
            }
        });
        assert!(!accepted, "{check}: a replacement put in place passed");
        assert_eq!(
            PINNED_BYTES.with(|pinned| pinned.get()),
            0,
            "{check}: hashed a replacement its metadata already ruled out"
        );
    }
}
