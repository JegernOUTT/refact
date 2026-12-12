use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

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
    folder: PathBuf,
    path: PathBuf,
    lock_path: PathBuf,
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
        let folder = project_root.join(FOLDER);
        Ok(GrantStore {
            path: folder.join(FILE_NAME),
            lock_path: folder.join(LOCK_NAME),
            folder,
        })
    }

    pub fn grant(&self, account: &AccountId) -> Result<Option<Grant>, GrantStoreError> {
        Ok(self.read()?.grants.0.remove(account.as_str()))
    }

    pub fn replace(
        &self,
        account: &AccountId,
        grant: Option<Grant>,
    ) -> Result<(), GrantStoreError> {
        fs::create_dir_all(&self.folder).map_err(|error| GrantStoreError::Folder(error.kind()))?;
        let lock = self.open_lock()?;
        lock.lock()
            .map_err(|error| GrantStoreError::Locking(error.kind()))?;
        let mut document = self.read()?;
        let key = account.as_str();
        if document.grants.0.get(key) == grant.as_ref() {
            return Ok(());
        }
        match grant {
            Some(grant) => document.grants.0.insert(key.to_owned(), grant),
            None => document.grants.0.remove(key),
        };
        self.publish(&document)
    }

    fn read(&self) -> Result<Document, GrantStoreError> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Document {
                    version: VERSION,
                    grants: Grants::default(),
                })
            }
            Err(error) => return Err(GrantStoreError::Unreadable(error.kind())),
        };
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

    fn open_lock(&self) -> Result<File, GrantStoreError> {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options
            .open(&self.lock_path)
            .map_err(|error| GrantStoreError::Locking(error.kind()))
    }

    fn publish(&self, document: &Document) -> Result<(), GrantStoreError> {
        let bytes = serde_json::to_vec_pretty(document).map_err(|_| GrantStoreError::Encoding)?;
        let writing = |error: io::Error| GrantStoreError::Writing(error.kind());
        let mut staged = tempfile::NamedTempFile::new_in(&self.folder).map_err(writing)?;
        staged.write_all(&bytes).map_err(writing)?;
        staged.as_file().sync_all().map_err(writing)?;
        staged
            .persist(&self.path)
            .map_err(|error| GrantStoreError::Publishing(error.error.kind()))?;
        #[cfg(unix)]
        File::open(&self.folder)
            .and_then(|folder| folder.sync_all())
            .map_err(|error| GrantStoreError::Unsynced(error.kind()))?;
        Ok(())
    }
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
