use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};

use refact_runtime_api::caller::AccountId;
use refact_runtime_api::resource_access::{Grant, ResourceKey};
use serde_json::json;

use super::grant_store::{GrantStore, GrantStoreError};

const BOB: &str = "acct-bob";
const CAROL: &str = "acct-carol";

fn account(id: &str) -> AccountId {
    AccountId::new(id).unwrap()
}

fn selected(keys: &[&str]) -> Grant {
    Grant::Selected {
        keys: keys
            .iter()
            .map(|key| key.parse::<ResourceKey>().unwrap())
            .collect(),
    }
}

fn no_keys() -> Grant {
    Grant::Selected {
        keys: BTreeSet::new(),
    }
}

fn store(root: &Path) -> GrantStore {
    GrantStore::new(root).unwrap()
}

fn access_file(root: &Path) -> PathBuf {
    root.join(".refact").join("access.json")
}

fn on_disk(root: &Path) -> serde_json::Value {
    serde_json::from_slice(&fs::read(access_file(root)).unwrap()).unwrap()
}

fn folder_entries(root: &Path) -> BTreeSet<String> {
    fs::read_dir(root.join(".refact"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect()
}

#[cfg(unix)]
fn identity(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(path).unwrap().ino()
}

#[test]
fn relative_project_root_is_rejected() {
    assert!(matches!(
        GrantStore::new(Path::new("relative/project")),
        Err(GrantStoreError::InvalidRoot)
    ));
}

#[test]
fn missing_store_reads_as_empty_without_creating_files() {
    let root = tempfile::tempdir().unwrap();
    let grants = store(root.path());

    assert_eq!(grants.grant(&account(BOB)), Ok(None));
    assert!(!root.path().join(".refact").exists());

    grants.replace(&account(BOB), None).unwrap();
    assert!(!access_file(root.path()).exists());
    assert_eq!(grants.grant(&account(BOB)), Ok(None));
}

#[test]
fn unavailable_project_is_not_an_empty_store_or_recreated_on_write() {
    let root = tempfile::tempdir().unwrap();
    let absent = root.path().join("removed");
    let grants = store(&absent);
    assert!(matches!(
        grants.grant(&account(BOB)),
        Err(GrantStoreError::Folder(_))
    ));
    assert!(matches!(
        grants.replace(&account(BOB), Some(no_keys())),
        Err(GrantStoreError::Folder(_))
    ));
    assert!(!absent.exists());
}

#[cfg(unix)]
#[test]
fn linked_project_storage_never_borrows_another_projects_grants() {
    use std::os::unix::fs::symlink;

    let outside = tempfile::tempdir().unwrap();
    let bob = account(BOB);
    let external = store(outside.path());
    external.replace(&bob, Some(Grant::Everything {})).unwrap();
    let original = fs::read(access_file(outside.path())).unwrap();
    for entry in ["folder", "linked-file", "hard-link", "dangling"] {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join(".refact");
        let file = access_file(root.path());
        if entry == "folder" {
            symlink(outside.path().join(".refact"), &folder).unwrap();
        } else {
            fs::create_dir(&folder).unwrap();
            match entry {
                "linked-file" => symlink(access_file(outside.path()), &file).unwrap(),
                "hard-link" => fs::hard_link(access_file(outside.path()), &file).unwrap(),
                "dangling" => symlink("absent", &file).unwrap(),
                _ => unreachable!(),
            }
        }
        let grants = store(root.path());
        assert!(
            matches!(
                grants.grant(&bob),
                Err(GrantStoreError::Unreadable(_) | GrantStoreError::Folder(_))
            ),
            "{entry}"
        );
        assert!(
            matches!(
                grants.replace(&bob, Some(no_keys())),
                Err(GrantStoreError::Unreadable(_) | GrantStoreError::Folder(_))
            ),
            "{entry}"
        );
        assert_eq!(fs::read(access_file(outside.path())).unwrap(), original);
        assert_eq!(
            file.is_symlink(),
            matches!(entry, "linked-file" | "dangling")
        );
    }
    assert_eq!(external.grant(&bob), Ok(Some(Grant::Everything {})));
}

#[cfg(unix)]
#[test]
fn linked_lock_is_not_created_outside_the_project() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("missing");
    let folder = root.path().join(".refact");
    fs::create_dir(&folder).unwrap();
    std::os::unix::fs::symlink(&target, folder.join("access.json.lock")).unwrap();
    assert!(matches!(
        store(root.path()).replace(&account(BOB), Some(no_keys())),
        Err(GrantStoreError::Locking(_))
    ));
    assert!(!target.exists());
    assert!(!access_file(root.path()).exists());
}

#[cfg(unix)]
#[test]
fn existing_lock_rejects_links_and_special_files_without_publishing() {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;

    for kind in ["symlink", "hardlink", "fifo"] {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join(".refact");
        fs::create_dir(&folder).unwrap();
        let lock = folder.join("access.json.lock");
        let target = folder.join("unrelated");
        fs::write(&target, b"untouched").unwrap();
        match kind {
            "symlink" => symlink("unrelated", &lock).unwrap(),
            "hardlink" => fs::hard_link(&target, &lock).unwrap(),
            "fifo" => {
                let name = std::ffi::CString::new(lock.as_os_str().as_bytes()).unwrap();
                assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
            }
            _ => unreachable!(),
        }
        let result = store(root.path()).replace(&account(BOB), Some(no_keys()));
        assert!(
            matches!(result, Err(GrantStoreError::Locking(_))),
            "{kind}: {result:?}"
        );
        assert_eq!(fs::read(&target).unwrap(), b"untouched");
        assert_eq!(
            folder_entries(root.path()),
            BTreeSet::from(["access.json.lock", "unrelated"].map(String::from))
        );
    }
}

#[test]
fn new_and_existing_lock_exclude_other_handles_until_the_guard_drops() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join(".refact").join("access.json.lock");
    for id in [BOB, CAROL] {
        let locked = store(root.path()).project().unwrap().lock().unwrap();
        let probe = fs::File::options()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        assert!(matches!(
            probe.try_lock_shared(),
            Err(fs::TryLockError::WouldBlock)
        ));
        assert_eq!(locked.replace(&account(id), Some(no_keys())), Ok(true));
        assert!(matches!(
            probe.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
        drop(locked);
        probe.try_lock().unwrap();
        drop(probe);
        if id == BOB {
            fs::write(&path, b"keep").unwrap();
        }
    }
    assert_eq!(fs::read(&path).unwrap(), b"keep");
}

#[test]
fn failed_publication_does_not_report_a_change_or_leave_staged_files() {
    let root = tempfile::tempdir().unwrap();
    let grants = store(root.path());
    let locked = grants.project().unwrap().lock().unwrap();
    let path = access_file(root.path());
    let result = locked.update::<GrantStoreError>(&account(BOB), |stored| {
        assert_eq!(stored, None);
        fs::create_dir(&path).unwrap();
        Ok(Some(no_keys()))
    });
    assert!(matches!(result, Err(GrantStoreError::Publishing(_))));
    assert!(path.is_dir());
    assert_eq!(
        folder_entries(root.path()),
        BTreeSet::from(["access.json", "access.json.lock"].map(String::from))
    );
    fs::remove_dir(&path).unwrap();
    assert_eq!(locked.replace(&account(BOB), Some(no_keys())), Ok(true));
    assert_eq!(grants.grant(&account(BOB)), Ok(Some(no_keys())));
}

#[test]
fn grants_round_trip_through_a_fresh_store() {
    let root = tempfile::tempdir().unwrap();
    let cases = [
        (Grant::Everything {}, json!({"mode": "everything"})),
        (no_keys(), json!({"mode": "selected", "keys": []})),
        (
            selected(&["task:t-1", "chat:c-2", "chat:c-1"]),
            json!({"mode": "selected", "keys": ["chat:c-1", "chat:c-2", "task:t-1"]}),
        ),
    ];
    store(root.path())
        .replace(&account(CAROL), Some(Grant::Everything {}))
        .unwrap();
    for (grant, stored) in cases {
        store(root.path())
            .replace(&account(BOB), Some(grant.clone()))
            .unwrap();
        assert_eq!(store(root.path()).grant(&account(BOB)), Ok(Some(grant)));
        assert_eq!(
            on_disk(root.path()),
            json!({
                "version": 1,
                "grants": {BOB: stored, CAROL: {"mode": "everything"}},
            })
        );
    }

    store(root.path())
        .replace(&account(BOB), Some(no_keys()))
        .unwrap();
    assert_eq!(store(root.path()).grant(&account(BOB)), Ok(Some(no_keys())));

    store(root.path()).replace(&account(BOB), None).unwrap();
    assert_eq!(store(root.path()).grant(&account(BOB)), Ok(None));
    assert_eq!(
        store(root.path()).grant(&account(CAROL)),
        Ok(Some(Grant::Everything {}))
    );
    assert_eq!(
        on_disk(root.path()),
        json!({"version": 1, "grants": {CAROL: {"mode": "everything"}}})
    );
}

#[test]
fn replacing_one_grant_leaves_other_accounts_and_chat_data_untouched() {
    let root = tempfile::tempdir().unwrap();
    let folder = root.path().join(".refact");
    fs::create_dir_all(folder.join("trajectories")).unwrap();
    let aliases = folder.join("chat-aliases.json");
    let trajectory = folder.join("trajectories").join("chat-1.json");
    fs::write(&aliases, b"{\"aliases\":{\"fern-27\":\"chat-1\"}}").unwrap();
    fs::write(&trajectory, b"{\"id\":\"chat-1\",\"messages\":[]}").unwrap();
    let grants = store(root.path());
    grants
        .replace(&account(CAROL), Some(selected(&["chat:chat-1"])))
        .unwrap();
    grants
        .replace(&account(BOB), Some(Grant::Everything {}))
        .unwrap();

    #[cfg(unix)]
    let lock_identity = identity(&folder.join("access.json.lock"));
    grants
        .replace(&account(BOB), Some(selected(&["task:t-9"])))
        .unwrap();

    assert_eq!(
        grants.grant(&account(BOB)),
        Ok(Some(selected(&["task:t-9"])))
    );
    assert_eq!(
        grants.grant(&account(CAROL)),
        Ok(Some(selected(&["chat:chat-1"])))
    );
    assert_eq!(
        fs::read(&aliases).unwrap(),
        b"{\"aliases\":{\"fern-27\":\"chat-1\"}}"
    );
    assert_eq!(
        fs::read(&trajectory).unwrap(),
        b"{\"id\":\"chat-1\",\"messages\":[]}"
    );
    assert_eq!(
        folder_entries(root.path()),
        BTreeSet::from(
            [
                "access.json",
                "access.json.lock",
                "chat-aliases.json",
                "trajectories"
            ]
            .map(String::from)
        )
    );

    #[cfg(unix)]
    {
        assert_eq!(identity(&folder.join("access.json.lock")), lock_identity);
        let published = identity(&access_file(root.path()));
        grants
            .replace(&account(BOB), Some(selected(&["task:t-9"])))
            .unwrap();
        assert_eq!(identity(&access_file(root.path())), published);
    }
}

#[test]
fn concurrent_disjoint_updates_from_separate_stores_all_survive() {
    const WRITERS: usize = 8;
    const ROUNDS: usize = 12;
    let root = tempfile::tempdir().unwrap();
    let start = Arc::new(Barrier::new(WRITERS));
    let writers: Vec<_> = (0..WRITERS)
        .map(|writer| {
            let root = root.path().to_path_buf();
            let start = Arc::clone(&start);
            std::thread::spawn(move || {
                let grants = store(&root);
                let id = account(&format!("acct-{writer}"));
                start.wait();
                for round in 0..ROUNDS {
                    let key = format!("chat:w{writer}-r{round}");
                    grants
                        .replace(&id, Some(selected(&[key.as_str()])))
                        .unwrap_or_else(|error| panic!("{key}: {error:?}"));
                }
            })
        })
        .collect();
    for writer in writers {
        writer.join().unwrap();
    }

    let grants = store(root.path());
    for writer in 0..WRITERS {
        let key = format!("chat:w{writer}-r{}", ROUNDS - 1);
        assert_eq!(
            grants.grant(&account(&format!("acct-{writer}"))),
            Ok(Some(selected(&[key.as_str()])))
        );
    }
    assert_eq!(
        on_disk(root.path())["grants"].as_object().unwrap().len(),
        WRITERS
    );
    assert_eq!(
        folder_entries(root.path()),
        BTreeSet::from(["access.json", "access.json.lock"].map(String::from))
    );
}

#[test]
fn corrupt_store_is_an_error_and_refuses_writes() {
    let corrupt: [&[u8]; 20] = [
        b"",
        b"{",
        b"null",
        b"[]",
        b"{}",
        br#"{"grants":{}}"#,
        br#"{"version":1}"#,
        br#"{"version":2,"grants":{}}"#,
        br#"{"version":"1","grants":{}}"#,
        br#"{"version":1,"version":1,"grants":{}}"#,
        br#"{"version":1,"grants":{},"grants":{}}"#,
        br#"{"version":1,"grants":{},"owner":"acct-bob"}"#,
        br#"{"version":1,"grants":{"":{"mode":"everything"}}}"#,
        br#"{"version":1,"grants":{"acct-bob":{"mode":"everything"},"acct-bob":{"mode":"selected","keys":[]}}}"#,
        br#"{"version":1,"grants":{"acct-bob":{"mode":"all"}}}"#,
        br#"{"version":1,"grants":{"acct-bob":{"mode":"selected","keys":["file:x"]}}}"#,
        br#"{"version":1,"grants":{"acct-bob":{"mode":"selected"}}}"#,
        br#"{"version":1,"grants":{"acct-bob":{"mode":"everything"},"acct-dan":{"mode":"selected","keys":["task:"]}}}"#,
        br#"[1,{}]"#,
        br#"[1,{"acct-bob":{"mode":"everything"}}]"#,
    ];
    let root = tempfile::tempdir().unwrap();
    let grants = store(root.path());
    fs::create_dir_all(root.path().join(".refact")).unwrap();
    let valid = br#"
        {"version":1,"grants":{"acct-bob":{"mode":"selected","keys":[]}}}"#;
    fs::write(access_file(root.path()), valid).unwrap();
    assert_eq!(grants.grant(&account(BOB)), Ok(Some(no_keys())));

    for bytes in corrupt {
        fs::write(access_file(root.path()), bytes).unwrap();
        let case = String::from_utf8_lossy(bytes);
        assert_eq!(
            grants.grant(&account(BOB)),
            Err(GrantStoreError::Corrupt),
            "{case}"
        );
        assert_eq!(
            grants.replace(&account(CAROL), Some(Grant::Everything {})),
            Err(GrantStoreError::Corrupt),
            "{case}"
        );
        assert_eq!(fs::read(access_file(root.path())).unwrap(), bytes, "{case}");
        assert_eq!(
            grants.replace(&account(BOB), None),
            Err(GrantStoreError::Corrupt),
            "{case}"
        );
        assert_eq!(fs::read(access_file(root.path())).unwrap(), bytes, "{case}");
        assert_eq!(
            folder_entries(root.path()),
            BTreeSet::from(["access.json", "access.json.lock"].map(String::from)),
            "{case}"
        );
    }
}

#[test]
fn each_project_root_keeps_its_own_grants() {
    let first = tempfile::tempdir().unwrap();
    let nested = first.path().join("nested-project");
    let second = tempfile::tempdir().unwrap();
    fs::create_dir_all(&nested).unwrap();
    let roots = [first.path(), nested.as_path(), second.path()];
    let given = [
        Grant::Everything {},
        no_keys(),
        selected(&["chat:c-1", "task:t-1"]),
    ];
    for (root, grant) in roots.iter().zip(&given) {
        store(root)
            .replace(&account(BOB), Some(grant.clone()))
            .unwrap();
    }
    for (root, grant) in roots.iter().zip(&given) {
        assert_eq!(store(root).grant(&account(BOB)), Ok(Some(grant.clone())));
    }

    store(&nested).replace(&account(BOB), None).unwrap();
    fs::write(access_file(second.path()), b"{").unwrap();

    assert_eq!(store(&nested).grant(&account(BOB)), Ok(None));
    assert_eq!(
        store(second.path()).grant(&account(BOB)),
        Err(GrantStoreError::Corrupt)
    );
    assert_eq!(
        store(first.path()).grant(&account(BOB)),
        Ok(Some(Grant::Everything {}))
    );
    assert_eq!(
        on_disk(first.path()),
        json!({"version": 1, "grants": {BOB: {"mode": "everything"}}})
    );
}
