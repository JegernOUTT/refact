use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, OpenOptions};
use refact_runtime_api::caller::AccountId;
use refact_runtime_api::resource_access::Grant;
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

const VERSION: u64 = 1;
const FOLDER: &str = ".refact";
const FILE_NAME: &str = "access.json";
const LOCK_NAME: &str = "access.json.lock";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GrantStoreError {
    InvalidRoot,
    Unreadable(io::ErrorKind),
    Corrupt,
    Folder(io::ErrorKind),
    Locking(io::ErrorKind),
    Encoding,
    Writing(io::ErrorKind),
    Publishing(io::ErrorKind),
    Unsynced(io::ErrorKind),
}

pub struct GrantStore {
    root: PathBuf,
}

pub(super) struct ProjectGrants(Dir);

pub(super) struct LockedGrants {
    folder: Dir,
    _lock: File,
}

#[cfg(unix)]
impl Drop for LockedGrants {
    fn drop(&mut self) {
        if let Err(error) = self._lock.unlock() {
            tracing::warn!(%error, "failed to release the project grant lock");
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    version: u64,
    grants: Grants,
}

#[derive(Default, Serialize)]
#[serde(transparent)]
struct Grants(BTreeMap<String, Grant>);

struct GrantsVisitor;

impl GrantStore {
    pub fn new(project_root: &Path) -> Result<GrantStore, GrantStoreError> {
        if !project_root.is_absolute() {
            return Err(GrantStoreError::InvalidRoot);
        }
        Ok(Self {
            root: project_root.to_owned(),
        })
    }

    pub fn grant(&self, account: &AccountId) -> Result<Option<Grant>, GrantStoreError> {
        Ok(self.snapshot()?.remove(account.as_str()))
    }

    pub fn replace(
        &self,
        account: &AccountId,
        grant: Option<Grant>,
    ) -> Result<(), GrantStoreError> {
        self.project()?.lock()?.replace(account, grant).map(|_| ())
    }

    pub(super) fn project(&self) -> Result<ProjectGrants, GrantStoreError> {
        let authority = cap_std::ambient_authority();
        let root = match (self.root.parent(), self.root.file_name()) {
            (Some(parent), Some(name)) => Dir::open_ambient_dir(parent, authority)
                .and_then(|parent| parent.open_dir_nofollow(name)),
            _ => Dir::open_ambient_dir(&self.root, authority),
        };
        root.map(ProjectGrants).map_err(folder_error)
    }

    pub(super) fn snapshot(&self) -> Result<BTreeMap<String, Grant>, GrantStoreError> {
        let project = self.project()?;
        match project.0.open_dir_nofollow(FOLDER) {
            Ok(folder) => Ok(read_document(&folder)?.grants.0),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(error) => Err(folder_error(error)),
        }
    }
}

fn folder_error(error: io::Error) -> GrantStoreError {
    GrantStoreError::Folder(error.kind())
}

impl ProjectGrants {
    pub(super) fn lock(&self) -> Result<LockedGrants, GrantStoreError> {
        match self.0.create_dir(FOLDER) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(folder_error(error)),
        }
        let folder = self.0.open_dir_nofollow(FOLDER).map_err(folder_error)?;
        let locking = |error: io::Error| GrantStoreError::Locking(error.kind());
        let lock = open_regular(&folder, LOCK_NAME, true).map_err(locking)?;
        lock.lock().map_err(locking)?;
        Ok(LockedGrants {
            folder,
            _lock: lock,
        })
    }
}

impl LockedGrants {
    pub(super) fn replace(
        &self,
        account: &AccountId,
        grant: Option<Grant>,
    ) -> Result<bool, GrantStoreError> {
        self.update(account, |_| Ok(grant))
    }

    pub(super) fn update<E: From<GrantStoreError>>(
        &self,
        account: &AccountId,
        change: impl FnOnce(Option<&Grant>) -> Result<Option<Grant>, E>,
    ) -> Result<bool, E> {
        let mut document = read_document(&self.folder)?;
        let key = account.as_str();
        let current = document.grants.0.get(key);
        let grant = change(current)?;
        if current == grant.as_ref() {
            return Ok(false);
        }
        match grant {
            Some(grant) => document.grants.0.insert(key.to_owned(), grant),
            None => document.grants.0.remove(key),
        };
        publish(&self.folder, &document)?;
        Ok(true)
    }
}

fn file_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NONBLOCK);
    }
    options
}

fn open_regular(folder: &Dir, name: &str, create_lock: bool) -> io::Result<File> {
    let mut options = file_options();
    // A racing nonexclusive openat(O_CREAT) can return ENOENT on macOS.
    options
        .read(true)
        .write(create_lock)
        .create_new(create_lock);
    let file = match folder.open_with(name, &options) {
        Err(error) if create_lock && error.kind() == io::ErrorKind::AlreadyExists => {
            folder.open_with(name, options.create_new(false))?
        }
        result => result?,
    }
    .into_std();
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() > 1 {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    Ok(file)
}

fn read_document(folder: &Dir) -> Result<Document, GrantStoreError> {
    let mut file = match open_regular(folder, FILE_NAME, false) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(Document {
                version: VERSION,
                grants: Grants::default(),
            });
        }
        Err(error) => return Err(GrantStoreError::Unreadable(error.kind())),
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|error| GrantStoreError::Unreadable(error.kind()))?;
    if !bytes.trim_ascii_start().starts_with(b"{") {
        return Err(GrantStoreError::Corrupt);
    }
    let document: Document =
        serde_json::from_slice(&bytes).map_err(|_| GrantStoreError::Corrupt)?;
    if document.version != VERSION {
        return Err(GrantStoreError::Corrupt);
    }
    Ok(document)
}

fn publish(folder: &Dir, document: &Document) -> Result<(), GrantStoreError> {
    let bytes = serde_json::to_vec_pretty(document).map_err(|_| GrantStoreError::Encoding)?;
    let writing = |error: io::Error| GrantStoreError::Writing(error.kind());
    let name = format!(".access.{}.tmp", uuid::Uuid::new_v4());
    let mut options = file_options();
    options.write(true).create_new(true);
    let mut staged = folder.open_with(&name, &options).map_err(writing)?;
    let written = staged.write_all(&bytes).and_then(|()| staged.sync_all());
    drop(staged);
    let published = written.map_err(writing).and_then(|()| {
        folder
            .rename(&name, folder, FILE_NAME)
            .map_err(|error| GrantStoreError::Publishing(error.kind()))
    });
    if let Err(error) = published {
        let _ = folder.remove_file(&name);
        return Err(error);
    }
    #[cfg(unix)]
    folder
        .open(".")
        .and_then(|dir| dir.sync_all())
        .map_err(|error| GrantStoreError::Unsynced(error.kind()))?;
    Ok(())
}

impl<'de> Deserialize<'de> for Grants {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Grants, D::Error> {
        deserializer.deserialize_map(GrantsVisitor)
    }
}

impl<'de> Visitor<'de> for GrantsVisitor {
    type Value = Grants;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("grants keyed by distinct account ids")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> Result<Grants, A::Error> {
        let mut grants = BTreeMap::new();
        while let Some((account, grant)) = entries.next_entry::<String, Grant>()? {
            let account = AccountId::new(account)
                .ok_or_else(|| de::Error::custom("account id must be non-empty"))?;
            if grants.insert(account.as_str().to_owned(), grant).is_some() {
                return Err(de::Error::custom("account has more than one grant"));
            }
        }
        Ok(Grants(grants))
    }
}

impl fmt::Display for GrantStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GrantStoreError::InvalidRoot => {
                f.write_str("access store project root must be an absolute path")
            }
            GrantStoreError::Unreadable(kind) => {
                write!(f, "access store file is unreadable: {kind}")
            }
            GrantStoreError::Corrupt => f.write_str("access store file is corrupt"),
            GrantStoreError::Folder(kind) => {
                write!(f, "access store folder is unavailable: {kind}")
            }
            GrantStoreError::Locking(kind) => write!(f, "access store lock is unavailable: {kind}"),
            GrantStoreError::Encoding => f.write_str("access store document could not be encoded"),
            GrantStoreError::Writing(kind) => {
                write!(f, "access store update could not be written: {kind}")
            }
            GrantStoreError::Publishing(kind) => {
                write!(f, "access store update could not be published: {kind}")
            }
            GrantStoreError::Unsynced(kind) => {
                write!(
                    f,
                    "access store update was published but not synced: {kind}"
                )
            }
        }
    }
}

impl std::error::Error for GrantStoreError {}

#[cfg(all(test, unix))]
#[test]
fn grant_lock_releases_while_an_inherited_descriptor_is_still_open() {
    let root = tempfile::tempdir().unwrap();
    let project = GrantStore::new(root.path()).unwrap().project().unwrap();
    let held = project.lock().unwrap();
    let inherited = held._lock.try_clone().unwrap();
    let next = open_regular(&held.folder, LOCK_NAME, true).unwrap();
    let probe = open_regular(&held.folder, LOCK_NAME, true).unwrap();
    assert!(matches!(
        next.try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    drop(held);
    next.try_lock().unwrap();
    drop(inherited);
    assert!(matches!(
        probe.try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
}
