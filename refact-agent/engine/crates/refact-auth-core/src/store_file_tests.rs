use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Barrier};
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize, Serializer};
use tempfile::TempDir;

use crate::store_file::{StoreFile, StoreFileError};

const FILE: &str = "multiuser.json";
const LOCK: &str = "multiuser.json.lock";
const SECRET: &str = "$argon2id$v=19$m=19456,t=2,p=1$c2VjcmV0$secret-verifier";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Doc {
    #[serde(serialize_with = "refuse_poison")]
    entries: Vec<String>,
}

fn refuse_poison<S: Serializer>(entries: &[String], serializer: S) -> Result<S::Ok, S::Error> {
    if entries.iter().any(|entry| entry == "poison") {
        return Err(serde::ser::Error::custom("poisoned entry"));
    }
    entries.serialize(serializer)
}

#[derive(Debug, PartialEq, Eq)]
enum TestError {
    Rejected,
    Store(StoreFileError),
}

impl From<StoreFileError> for TestError {
    fn from(error: StoreFileError) -> TestError {
        TestError::Store(error)
    }
}

fn doc(entries: &[&str]) -> Doc {
    Doc {
        entries: entries.iter().map(|entry| entry.to_string()).collect(),
    }
}

fn appended(current: Option<Doc>, entry: &str) -> Doc {
    let mut entries = match current {
        Some(current) => current.entries,
        None => Vec::new(),
    };
    entries.push(entry.to_string());
    Doc {
        entries,
    }
}

fn store_in(dir: &Path) -> StoreFile<Doc> {
    StoreFile::new(dir.join(FILE)).expect("fixture store path is absolute")
}

fn append(store: &StoreFile<Doc>, entry: &str) -> Doc {
    store
        .update(|current| Ok::<_, TestError>(appended(current, entry)))
        .unwrap_or_else(|error| panic!("appending {entry:?} failed: {error:?}"))
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn independent_lock(dir: &Path) -> fd_lock::RwLock<File> {
    let file = File::options()
        .read(true)
        .write(true)
        .open(dir.join(LOCK))
        .expect("the adjacent lock file exists");
    fd_lock::RwLock::new(file)
}

#[test]
fn absent_store_reads_as_none_and_creates_nothing() {
    let dir = TempDir::new().unwrap();
    let store = store_in(dir.path());
    assert_eq!(store.read(), Ok(None));
    assert_eq!(store.read(), Ok(None));
    assert!(names(dir.path()).is_empty());

    let missing = dir.path().join("missing");
    let nested: StoreFile<Doc> = StoreFile::new(missing.join(FILE)).unwrap();
    assert_eq!(nested.read(), Ok(None));
    let refused = nested.update(|_| -> Result<Doc, TestError> { panic!("no lock was taken") });
    assert_eq!(
        refused,
        Err(TestError::Store(StoreFileError::Locking(
            io::ErrorKind::NotFound
        )))
    );
    assert!(!missing.exists());
}

#[test]
fn first_update_starts_from_the_absent_document() {
    let dir = TempDir::new().unwrap();
    let store = store_in(dir.path());
    let rejected = store.update(|current| {
        assert_eq!(current, None);
        Err::<Doc, _>(TestError::Rejected)
    });
    assert_eq!(rejected, Err(TestError::Rejected));
    assert_eq!(names(dir.path()), [LOCK]);
    assert_eq!(store.read(), Ok(None));

    let committed = store.update(|current| {
        assert_eq!(current, None);
        Ok::<_, TestError>(doc(&["first"]))
    });
    assert_eq!(committed, Ok(doc(&["first"])));
    assert_eq!(store.read(), Ok(Some(doc(&["first"]))));
    assert_eq!(names(dir.path()), [FILE, LOCK]);
}

#[test]
fn rejected_update_leaves_the_committed_file_untouched() {
    let dir = TempDir::new().unwrap();
    let store = store_in(dir.path());
    append(&store, "kept");
    let before = fs::read(dir.path().join(FILE)).unwrap();

    let rejected = store.update(|current| {
        let mut draft = current.expect("the committed document is passed in");
        draft.entries.push("dropped".to_string());
        Err::<Doc, _>(TestError::Rejected)
    });

    assert_eq!(rejected, Err(TestError::Rejected));
    assert_eq!(fs::read(dir.path().join(FILE)).unwrap(), before);
    assert_eq!(store.read(), Ok(Some(doc(&["kept"]))));
    assert_eq!(names(dir.path()), [FILE, LOCK]);
}

#[test]
fn failure_before_publication_leaves_the_committed_file_untouched() {
    let dir = TempDir::new().unwrap();
    let store = store_in(dir.path());
    append(&store, "kept");
    let before = fs::read(dir.path().join(FILE)).unwrap();

    let failed = store.update(|current| Ok::<_, TestError>(appended(current, "poison")));

    assert_eq!(failed, Err(TestError::Store(StoreFileError::Encoding)));
    assert_eq!(fs::read(dir.path().join(FILE)).unwrap(), before);
    assert_eq!(store.read(), Ok(Some(doc(&["kept"]))));
    assert_eq!(names(dir.path()), [FILE, LOCK]);
}

#[cfg(unix)]
#[test]
fn failed_temporary_file_creation_preserves_committed_bytes_and_releases_lock() {
    let dir = TempDir::new().unwrap();
    let live = dir.path().join("live");
    let moved = dir.path().join("moved");
    fs::create_dir(&live).unwrap();
    let store = store_in(&live);
    append(&store, "kept");
    let before = fs::read(live.join(FILE)).unwrap();
    let result = store.update(|current| {
        assert_eq!(current, Some(doc(&["kept"])));
        fs::rename(&live, &moved).unwrap();
        Ok::<_, TestError>(appended(current, "not published"))
    });
    fs::rename(&moved, &live).unwrap();
    assert_eq!(
        result,
        Err(TestError::Store(StoreFileError::Writing(
            io::ErrorKind::NotFound
        )))
    );
    assert_eq!(fs::read(live.join(FILE)).unwrap(), before);
    assert!(independent_lock(&live).try_write().is_ok());
    assert_eq!(append(&store, "next"), doc(&["kept", "next"]));
    assert_eq!(names(&live), [FILE, LOCK]);
}

#[test]
fn corrupt_files_are_errors_and_stay_unchanged() {
    let corrupt = [
        String::new(),
        format!("{{\"entries\":[\"{SECRET}\""),
        SECRET.to_string(),
        format!("{{\"entries\":\"{SECRET}\"}}"),
        format!("{{\"entries\":[],\"{SECRET}\":1}}"),
        "null".to_string(),
    ];
    for content in corrupt {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join(FILE), &content).unwrap();
        let store = store_in(dir.path());

        let read = store.read();
        assert_eq!(read, Err(StoreFileError::Corrupt), "{content:?}");
        let refused =
            store.update(|_| -> Result<Doc, TestError> { panic!("closure ran on {content:?}") });
        assert_eq!(
            refused,
            Err(TestError::Store(StoreFileError::Corrupt)),
            "{content:?}"
        );

        assert_eq!(fs::read_to_string(dir.path().join(FILE)).unwrap(), content);
        assert_eq!(names(dir.path()), [FILE, LOCK]);
        for error in [read.unwrap_err().to_string(), format!("{refused:?}")] {
            assert!(!error.contains("secret"), "{error}");
        }
    }
}

#[test]
fn unreadable_files_are_errors_distinct_from_absence() {
    let dir = TempDir::new().unwrap();
    fs::create_dir(dir.path().join(FILE)).unwrap();
    let store = store_in(dir.path());

    assert!(matches!(store.read(), Err(StoreFileError::Unreadable(_))));
    let refused = store.update(|_| -> Result<Doc, TestError> { panic!("closure ran") });
    assert!(
        matches!(
            refused,
            Err(TestError::Store(StoreFileError::Unreadable(_)))
        ),
        "{refused:?}"
    );
    assert!(dir.path().join(FILE).is_dir());
}

#[test]
fn every_read_and_update_reloads_external_changes() {
    let dir = TempDir::new().unwrap();
    let first = store_in(dir.path());
    let second = store_in(dir.path());
    append(&first, "from-first");
    assert_eq!(second.read(), Ok(Some(doc(&["from-first"]))));

    fs::write(dir.path().join(FILE), r#"{"entries":["external"]}"#).unwrap();
    assert_eq!(first.read(), Ok(Some(doc(&["external"]))));

    let updated = second.update(|current| {
        assert_eq!(current, Some(doc(&["external"])));
        Ok::<_, TestError>(appended(current, "from-second"))
    });
    assert_eq!(updated, Ok(doc(&["external", "from-second"])));
    assert_eq!(first.read(), Ok(Some(doc(&["external", "from-second"]))));
}

#[cfg(unix)]
#[test]
fn updates_replace_the_file_instead_of_rewriting_it_in_place() {
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;

    let dir = TempDir::new().unwrap();
    let store = store_in(dir.path());
    append(&store, "old");
    let path = dir.path().join(FILE);
    let before = fs::read(&path).unwrap();
    let mut reader = File::open(&path).unwrap();
    let old = reader.metadata().unwrap();

    append(&store, "new");

    let mut seen = Vec::new();
    reader.read_to_end(&mut seen).unwrap();
    assert_eq!(seen, before);
    let new = fs::metadata(&path).unwrap();
    assert_ne!((new.dev(), new.ino()), (old.dev(), old.ino()));
    assert_eq!(store.read(), Ok(Some(doc(&["old", "new"]))));
    assert_eq!(names(dir.path()), [FILE, LOCK]);
}

#[cfg(unix)]
#[test]
fn store_and_lock_files_are_private_to_the_owner() {
    use std::os::unix::fs::PermissionsExt;

    let mode = |path: PathBuf| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let dir = TempDir::new().unwrap();
    let store = store_in(dir.path());
    append(&store, "created");
    assert_eq!(mode(dir.path().join(FILE)), 0o600);
    assert_eq!(mode(dir.path().join(LOCK)), 0o600);

    fs::set_permissions(dir.path().join(FILE), fs::Permissions::from_mode(0o644)).unwrap();
    append(&store, "replaced");
    assert_eq!(mode(dir.path().join(FILE)), 0o600);
    assert_eq!(store.read(), Ok(Some(doc(&["created", "replaced"]))));
}

#[test]
fn independent_writers_serialize_on_the_adjacent_os_lock() {
    let dir = TempDir::new().unwrap();
    let (entered, inside) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let first = {
        let store = store_in(dir.path());
        thread::spawn(move || {
            store.update(|current| {
                entered.send(()).unwrap();
                released.recv_timeout(Duration::from_secs(10)).unwrap();
                Ok::<_, TestError>(appended(current, "first"))
            })
        })
    };
    inside.recv_timeout(Duration::from_secs(10)).unwrap();

    let mut probe = independent_lock(dir.path());
    let attempt = probe.try_write().map(drop).map_err(|error| error.kind());
    assert_eq!(attempt, Err(io::ErrorKind::WouldBlock));
    assert!(!dir.path().join(FILE).exists());

    let (probe_lock, observed) = mpsc::channel();
    let second = {
        let mut store = store_in(dir.path());
        store.before_lock = Some(probe_lock);
        thread::spawn(move || {
            store.update(|current| Ok::<_, TestError>(appended(current, "second")))
        })
    };
    let contention = observed.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(contention.unwrap_err().kind(), io::ErrorKind::WouldBlock);
    release.send(()).unwrap();

    assert_eq!(first.join().unwrap(), Ok(doc(&["first"])));
    assert_eq!(second.join().unwrap(), Ok(doc(&["first", "second"])));
    assert_eq!(
        store_in(dir.path()).read(),
        Ok(Some(doc(&["first", "second"])))
    );
    assert!(probe.try_write().is_ok());
}

#[test]
fn writers_wait_for_an_external_lock_holder_and_reload_its_commit() {
    let dir = TempDir::new().unwrap();
    let mut store = store_in(dir.path());
    append(&store, "seed");
    let mut holder = independent_lock(dir.path());
    let guard = holder.write().unwrap();
    let (probe, observed) = mpsc::channel();
    store.before_lock = Some(probe);
    let writer = thread::spawn(move || {
        store.update(|current| Ok::<_, TestError>(appended(current, "writer")))
    });
    let contention = observed.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(contention.unwrap_err().kind(), io::ErrorKind::WouldBlock);
    fs::write(dir.path().join(FILE), r#"{"entries":["seed","external"]}"#).unwrap();
    drop(guard);

    assert_eq!(
        writer.join().unwrap(),
        Ok(doc(&["seed", "external", "writer"]))
    );
    assert_eq!(
        store_in(dir.path()).read(),
        Ok(Some(doc(&["seed", "external", "writer"])))
    );
}

#[test]
fn concurrent_independent_writers_lose_no_updates() {
    const WRITERS: usize = 3;
    const UPDATES: usize = 3;
    let dir = TempDir::new().unwrap();
    let barrier = Arc::new(Barrier::new(WRITERS));
    let writers: Vec<_> = (0..WRITERS)
        .map(|writer| {
            let store = store_in(dir.path());
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                barrier.wait();
                for update in 0..UPDATES {
                    append(&store, &format!("{writer}-{update}"));
                }
            })
        })
        .collect();
    for writer in writers {
        writer.join().unwrap();
    }

    let entries = store_in(dir.path()).read().unwrap().unwrap().entries;
    assert_eq!(entries.len(), WRITERS * UPDATES);
    for writer in 0..WRITERS {
        let prefix = format!("{writer}-");
        let own: Vec<&String> = entries
            .iter()
            .filter(|entry| entry.starts_with(&prefix))
            .collect();
        let expected: Vec<String> = (0..UPDATES)
            .map(|update| format!("{writer}-{update}"))
            .collect();
        assert_eq!(own, expected.iter().collect::<Vec<_>>());
    }
    assert_eq!(names(dir.path()), [FILE, LOCK]);
}

#[test]
fn store_paths_must_be_absolute_and_name_a_file() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().ancestors().last().unwrap().to_path_buf();
    for path in [
        PathBuf::from(FILE),
        PathBuf::new(),
        dir.path().join(".."),
        root,
    ] {
        assert!(
            matches!(
                StoreFile::<Doc>::new(path.clone()),
                Err(StoreFileError::InvalidPath)
            ),
            "{path:?}"
        );
    }
    assert!(StoreFile::<Doc>::new(dir.path().join(FILE)).is_ok());
}

#[test]
fn errors_describe_the_failure_without_store_contents() {
    let kind = io::ErrorKind::PermissionDenied;
    assert_eq!(
        StoreFileError::InvalidPath.to_string(),
        "account store path must be an absolute file path"
    );
    assert_eq!(
        StoreFileError::Unreadable(kind).to_string(),
        format!("account store file is unreadable: {kind}")
    );
    assert_eq!(
        StoreFileError::Corrupt.to_string(),
        "account store file is corrupt"
    );
    assert_eq!(
        StoreFileError::Locking(kind).to_string(),
        format!("account store lock is unavailable: {kind}")
    );
    assert_eq!(
        StoreFileError::Encoding.to_string(),
        "account store document could not be encoded"
    );
    assert_eq!(
        StoreFileError::Writing(kind).to_string(),
        format!("account store update could not be written: {kind}")
    );
    assert_eq!(
        StoreFileError::Publishing(kind).to_string(),
        format!("account store update could not be published: {kind}")
    );
    assert_eq!(
        StoreFileError::Unsynced(kind).to_string(),
        format!("account store update was published but not synced: {kind}")
    );
}
