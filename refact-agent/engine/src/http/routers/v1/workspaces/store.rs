use std::collections::BTreeSet;
use std::fs::{File, TryLockError};
use std::io::{self, Read, Write};
use std::path::{Component, Path};
use std::time::Duration;

use axum::http::StatusCode;
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, OpenOptions};
use serde::{Deserialize, Serialize};

use super::{valid_name, Workspace, DEFAULT_ID, MAX_REVISION};
use super::layout::{valid_id, Object};

const CATALOG: &str = "workspaces.json";
const LOCK: &str = "workspaces.json.lock";
const MAX_CATALOG_BYTES: usize = 32 * 1024 * 1024;
const VERSION: u32 = 2;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Record {
    pub workspace: Object<Workspace>,
    pub creator: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Catalog {
    version: u32,
    pub records: Vec<Object<Record>>,
    pub retired: BTreeSet<String>,
}

impl Default for Catalog {
    fn default() -> Self {
        Self {
            version: VERSION,
            records: Vec::new(),
            retired: BTreeSet::new(),
        }
    }
}

impl Catalog {
    fn validate(&self) -> bool {
        let mut ids = BTreeSet::new();
        let mut names = BTreeSet::new();
        let mut defaults = BTreeSet::new();
        matches!(self.version, 1 | VERSION)
            && self
                .retired
                .iter()
                .all(|id| id != DEFAULT_ID && valid_id(id))
            && self.records.iter().all(|Object(record)| {
                let row = &record.workspace.0;
                valid_id(&row.id)
                    && valid_name(&row.id, &row.name)
                    && (1..=MAX_REVISION).contains(&row.revision)
                    && !self.retired.contains(&row.id)
                    && record.creator.as_deref().is_none_or(valid_id)
                    && if self.version == VERSION && row.id == DEFAULT_ID {
                        defaults.insert(record.creator.as_deref())
                    } else {
                        ids.insert(row.id.as_str()) && names.insert(row.name.to_lowercase())
                    }
            })
    }
}

pub(super) struct LockedCatalog {
    folder: Dir,
    _lock: File,
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

fn open_project(root: &Path) -> io::Result<Dir> {
    let volume = root
        .ancestors()
        .last()
        .filter(|part| part.is_absolute())
        .ok_or_else(invalid)?;
    let mut folder = Dir::open_ambient_dir(volume, cap_std::ambient_authority())?;
    for part in root
        .strip_prefix(volume)
        .map_err(io::Error::other)?
        .components()
    {
        let Component::Normal(name) = part else {
            return Err(invalid());
        };
        folder = folder.open_dir_nofollow(name)?;
    }
    Ok(folder)
}

fn options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NONBLOCK);
    }
    options
}

fn open_regular(dir: &Dir, name: &str, lock: bool) -> io::Result<File> {
    let file = dir
        .open_with(name, options().read(true).write(lock).create(lock))?
        .into_std();
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(invalid());
    }
    #[cfg(unix)]
    if std::os::unix::fs::MetadataExt::nlink(&meta) != 1 {
        return Err(invalid());
    }
    Ok(file)
}

fn read(folder: &Dir) -> io::Result<Catalog> {
    let mut bytes = Vec::new();
    match open_regular(folder, CATALOG, false) {
        Ok(file) => file
            .take(MAX_CATALOG_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Catalog::default()),
        Err(error) => return Err(error),
    };
    if bytes.len() > MAX_CATALOG_BYTES {
        return Err(invalid());
    }
    let Object(mut catalog): Object<Catalog> =
        serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    if !catalog.validate() {
        return Err(invalid());
    }
    // A v1 Default belongs only to its recorded creator (None is the single-user host).
    catalog.version = VERSION;
    Ok(catalog)
}

pub(super) fn snapshot(root: &Path) -> io::Result<Catalog> {
    match open_project(root)?.open_dir_nofollow(".refact") {
        Ok(folder) => read(&folder),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Catalog::default()),
        Err(error) => Err(error),
    }
}

impl LockedCatalog {
    fn open(root: &Path) -> io::Result<Self> {
        let project = open_project(root)?;
        match project.create_dir(".refact") {
            Ok(()) => {
                #[cfg(unix)]
                project.open(".")?.sync_all()?;
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let folder = project.open_dir_nofollow(".refact")?;
        let lock = open_regular(&folder, LOCK, true)?;
        Ok(Self {
            folder,
            _lock: lock,
        })
    }

    pub(super) async fn acquire(root: std::path::PathBuf) -> Result<(Self, Catalog), StatusCode> {
        let store = tokio::task::spawn_blocking(move || Self::open(&root))
            .await
            .map_err(unavailable)?
            .map_err(unavailable)?;
        // Lock contenders must not occupy blocking threads needed by the holder.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            match store._lock.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) if tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(error) => return Err(unavailable(error)),
            }
        }
        tokio::task::spawn_blocking(move || {
            let catalog = read(&store.folder).map_err(unavailable)?;
            Ok((store, catalog))
        })
        .await
        .map_err(unavailable)?
    }

    pub(super) fn publish(&self, catalog: &Catalog) -> Result<(), StatusCode> {
        let bytes = serde_json::to_vec(catalog).map_err(unavailable)?;
        if bytes.len() > MAX_CATALOG_BYTES {
            return Err(StatusCode::INSUFFICIENT_STORAGE);
        }
        let name = format!(".workspaces-{}.tmp", uuid::Uuid::new_v4());
        let mut staged = self
            .folder
            .open_with(&name, options().write(true).create_new(true))
            .map_err(unavailable)?;
        let written = staged.write_all(&bytes).and_then(|()| staged.sync_all());
        drop(staged);
        if let Err(error) = written.and_then(|()| self.folder.rename(&name, &self.folder, CATALOG))
        {
            let _ = self.folder.remove_file(&name);
            return Err(unavailable(error));
        }
        #[cfg(unix)]
        self.folder
            .open(".")
            .and_then(|dir| dir.sync_all())
            .map_err(unavailable)?;
        Ok(())
    }
}

pub(super) fn unavailable<T>(_error: T) -> StatusCode {
    StatusCode::SERVICE_UNAVAILABLE
}
