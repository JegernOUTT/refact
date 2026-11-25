use super::*;
use std::cell::RefCell;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::thread;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(10);
const TARGET: &str = "allowed.txt";

thread_local! {
    static PATH_HOLD: RefCell<Option<PathHold>> = const { RefCell::new(None) };
}

struct PathHold {
    path: PathBuf,
    entered: Sender<()>,
    release: Receiver<()>,
}

pub(super) fn hold_path_observation(path: &Path) {
    let hold = PATH_HOLD.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.as_ref().is_some_and(|hold| hold.path == path) {
            slot.take()
        } else {
            None
        }
    });
    if let Some(hold) = hold {
        hold.entered.send(()).unwrap();
        hold.release.recv().unwrap();
    }
}

fn race_path_observation<T: Send + 'static>(
    path: &Path,
    observe: impl FnOnce() -> Result<T, String> + Send + 'static,
    change: impl FnOnce() + Send + 'static,
) -> Result<T, String> {
    let (entered, entered_rx) = channel();
    let (release, release_rx) = channel();
    let path = path.to_path_buf();
    let observer = thread::spawn(move || {
        PATH_HOLD.with(|slot| {
            *slot.borrow_mut() = Some(PathHold {
                path,
                entered,
                release: release_rx,
            });
        });
        observe()
    });
    entered_rx
        .recv_timeout(TIMEOUT)
        .expect("scope operation did not reach path observation");

    let (done, done_rx) = channel();
    let writer = thread::spawn(move || {
        let (unrelated, _) = tests::spawn_fixture();
        let child = uuid::Uuid::new_v4().to_string();
        unrelated.bind_child(&child).unwrap();
        assert!(chat_is_supervised(&child).unwrap());
        invalidate(&unrelated.authority.mandate_id).unwrap();
        change();
        let _ = done.send(());
    });
    let progressed = done_rx.recv_timeout(TIMEOUT);
    release.send(()).unwrap();
    let result = observer.join().unwrap();
    writer.join().unwrap();
    progressed.expect("LIVE activity could not finish while path observation was held");
    result
}

struct EngineeringFixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    spawn: NativeSpawnGuard,
    child: String,
}

impl EngineeringFixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let (mut spawn, _) = tests::spawn_fixture();
        spawn.engineering = true;
        spawn.target_files = vec![TARGET.into()];
        let child = uuid::Uuid::new_v4().to_string();
        spawn.bind_child(&child).unwrap();
        Self {
            _temp: temp,
            root,
            spawn,
            child,
        }
    }

    fn bind(&self) -> NativeEditScope {
        self.spawn
            .bind_edit_scope(&self.child, Some(&self.root))
            .unwrap();
        native_edit_scope_for_chat(&self.child).unwrap()
    }
}

impl Drop for EngineeringFixture {
    fn drop(&mut self) {
        invalidate(&self.spawn.authority.mandate_id).unwrap();
    }
}

#[test]
fn bind_edit_scope_rejects_replaced_live_grant_even_with_identical_metadata() {
    let fx = EngineeringFixture::new();
    let (spawn, child, root) = (fx.spawn.clone(), fx.child.clone(), fx.root.clone());
    let mandate_id = spawn.authority.mandate_id.clone();
    let result = race_path_observation(
        &fx.root,
        move || spawn.bind_edit_scope(&child, Some(&root)),
        move || tests::replace_live_grant_for_test(&mandate_id),
    );
    assert_eq!(
        result.unwrap_err(),
        "native edit scope changed before binding"
    );
    assert!(native_edit_scope_for_chat(&fx.child).is_none());
}

#[test]
fn bind_edit_scope_does_not_overwrite_new_binding() {
    let fx = EngineeringFixture::new();
    fx.bind();
    let next_root = fx.root.join("next");
    std::fs::create_dir(&next_root).unwrap();
    let (spawn, child, root) = (fx.spawn.clone(), fx.child.clone(), fx.root.clone());
    let (winner, winner_child, winner_root) =
        (fx.spawn.clone(), fx.child.clone(), next_root.clone());
    let result = race_path_observation(
        &fx.root,
        move || spawn.bind_edit_scope(&child, Some(&root)),
        move || {
            winner
                .bind_edit_scope(&winner_child, Some(&winner_root))
                .unwrap();
        },
    );
    assert_eq!(
        result.unwrap_err(),
        "native edit scope changed before binding"
    );
    native_edit_scope_for_chat(&fx.child)
        .unwrap()
        .check_edit(&fx.child, &next_root.join(TARGET))
        .unwrap();
}

#[test]
fn bind_edit_scope_does_not_restore_revoked_grant() {
    let fx = EngineeringFixture::new();
    let (spawn, child, root) = (fx.spawn.clone(), fx.child.clone(), fx.root.clone());
    let mandate_id = spawn.authority.mandate_id.clone();
    let result = race_path_observation(
        &fx.root,
        move || spawn.bind_edit_scope(&child, Some(&root)),
        move || invalidate(&mandate_id).unwrap(),
    );
    assert_eq!(result.unwrap_err(), "mandate invalidated");
    assert!(native_edit_scope_for_chat(&fx.child).is_none());
}

#[test]
fn check_edit_rejects_revocation_during_root_requested_or_declared_path_observation() {
    const OTHER_TARGET: &str = "other.txt";
    for hold in [None, Some(TARGET), Some(OTHER_TARGET)] {
        let mut fx = EngineeringFixture::new();
        fx.spawn.target_files.insert(0, OTHER_TARGET.into());
        let scope = fx.bind();
        let child = fx.child.clone();
        let requested = fx.root.join(TARGET);
        let held_path = hold.map_or_else(|| fx.root.clone(), |target| fx.root.join(target));
        let id = fx.spawn.authority.mandate_id.clone();
        let result = race_path_observation(
            &held_path,
            move || scope.check_edit(&child, &requested),
            move || invalidate(&id).unwrap(),
        );
        assert_eq!(result.unwrap_err(), STALE_CHAT_GRANT);
        assert!(native_edit_scope_for_chat(&fx.child).is_none());
    }
}

#[test]
fn snapshot_creation_rejects_same_owner_same_root_rebind_during_path_observation() {
    let fx = EngineeringFixture::new();
    let stale = fx.bind();
    let stale_snapshot = stale.validated_snapshot_scope(&fx.child).unwrap();
    let (spawn, child, root) = (fx.spawn.clone(), fx.child.clone(), fx.root.clone());
    let (old, old_child) = (stale.clone(), fx.child.clone());
    let result = race_path_observation(
        &fx.root,
        move || old.validated_snapshot_scope(&old_child),
        move || spawn.bind_edit_scope(&child, Some(&root)).unwrap(),
    );
    assert_eq!(result.unwrap_err(), STALE_CHAT_GRANT);
    let fresh = native_edit_scope_for_chat(&fx.child).unwrap();
    assert_eq!(fresh.target_files(), stale.target_files());
    let fresh_snapshot = fresh.validated_snapshot_scope(&fx.child).unwrap();
    assert_eq!(fresh_snapshot.authority(), stale_snapshot.authority());
    assert_eq!(
        fresh_snapshot.worktree_root(),
        stale_snapshot.worktree_root()
    );
    assert_eq!(stale_snapshot.revalidate().unwrap_err(), STALE_CHAT_GRANT);
    let target = fx.root.join(TARGET);
    assert_eq!(
        stale.check_edit(&fx.child, &target).unwrap_err(),
        STALE_CHAT_GRANT
    );
    fresh.check_edit(&fx.child, &target).unwrap();
    fresh_snapshot.revalidate().unwrap();
}

#[test]
fn snapshot_revalidation_rejects_value_identical_replacement_with_copied_scope() {
    let fx = EngineeringFixture::new();
    let scope = fx.bind();
    let snapshot = scope.validated_snapshot_scope(&fx.child).unwrap();
    let observing = snapshot.clone();
    let id = fx.spawn.authority.mandate_id.clone();
    let result = race_path_observation(
        &fx.root,
        move || observing.revalidate(),
        move || tests::replace_live_grant_for_test(&id),
    );
    assert_eq!(result.unwrap_err(), STALE_CHAT_GRANT);
    with_command_guard(Some(snapshot.authority()), &fx.child, || Ok(())).unwrap();
    assert!(native_edit_scope_for_chat(&fx.child).is_none());
    assert_eq!(
        scope
            .check_edit(&fx.child, &fx.root.join(TARGET))
            .unwrap_err(),
        STALE_CHAT_GRANT
    );
    assert_eq!(
        scope.validated_snapshot_scope(&fx.child).unwrap_err(),
        STALE_CHAT_GRANT
    );
    assert_eq!(snapshot.revalidate().unwrap_err(), STALE_CHAT_GRANT);
}

#[test]
fn live_native_path_observations_survive_unrelated_authority_writes() {
    let fx = EngineeringFixture::new();
    let scope = fx.bind();
    let target = fx.root.join(TARGET);
    let (editing, child, requested) = (scope.clone(), fx.child.clone(), target.clone());
    race_path_observation(
        &target,
        move || editing.check_edit(&child, &requested),
        || {},
    )
    .unwrap();
    let child = fx.child.clone();
    let snapshot = race_path_observation(
        &fx.root,
        move || scope.validated_snapshot_scope(&child),
        || {},
    )
    .unwrap();
    assert_eq!(snapshot.chat_id(), fx.child.as_str());
    assert_eq!(snapshot.worktree_root(), fx.root.as_path());
    race_path_observation(&fx.root, move || snapshot.revalidate(), || {}).unwrap();
    assert!(!target.exists());
}
