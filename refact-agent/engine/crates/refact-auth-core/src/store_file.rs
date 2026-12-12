use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::marker::PhantomData;
use std::path::PathBuf;

use serde::de::DeserializeOwned;
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StoreFileError {
    InvalidPath,
    Unreadable(io::ErrorKind),
    Corrupt,
    Locking(io::ErrorKind),
    Encoding,
    Writing(io::ErrorKind),
    Publishing(io::ErrorKind),
    Unsynced(io::ErrorKind),
}

pub(crate) struct StoreFile<T> {
    path: PathBuf,
    directory: PathBuf,
    lock_path: PathBuf,
    document: PhantomData<fn() -> T>,
    #[cfg(test)]
    pub(crate) before_lock: Option<std::sync::mpsc::Sender<io::Result<()>>>,
}

impl<T: Serialize + DeserializeOwned> StoreFile<T> {
    pub(crate) fn new(path: PathBuf) -> Result<StoreFile<T>, StoreFileError> {
        let (Some(directory), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(StoreFileError::InvalidPath);
        };
        if !path.is_absolute() {
            return Err(StoreFileError::InvalidPath);
        }
        let mut lock_name = name.to_os_string();
        lock_name.push(".lock");
        Ok(StoreFile {
            path: directory.join(name),
            lock_path: directory.join(lock_name),
            directory: directory.to_path_buf(),
            document: PhantomData,
            #[cfg(test)]
            before_lock: None,
        })
    }

    pub(crate) fn ensure_directory(&self) -> Result<(), StoreFileError> {
        fs::create_dir_all(&self.directory).map_err(|error| StoreFileError::Writing(error.kind()))
    }

    pub(crate) fn read(&self) -> Result<Option<T>, StoreFileError> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(StoreFileError::Unreadable(error.kind())),
        };
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| StoreFileError::Corrupt)
    }

    pub(crate) fn update<E: From<StoreFileError>>(
        &self,
        apply: impl FnOnce(Option<T>) -> Result<T, E>,
    ) -> Result<T, E> {
        let mut lock = fd_lock::RwLock::new(self.open_lock()?);
        #[cfg(test)]
        if let Some(probe) = &self.before_lock {
            probe
                .send(lock.try_write().map(drop))
                .expect("lock observer");
        }
        let _guard = lock
            .write()
            .map_err(|error| StoreFileError::Locking(error.kind()))?;
        let document = apply(self.read()?)?;
        self.publish(&document)?;
        Ok(document)
    }

    fn open_lock(&self) -> Result<File, StoreFileError> {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options
            .open(&self.lock_path)
            .map_err(|error| StoreFileError::Locking(error.kind()))
    }

    fn publish(&self, document: &T) -> Result<(), StoreFileError> {
        let bytes = serde_json::to_vec_pretty(document).map_err(|_| StoreFileError::Encoding)?;
        let writing = |error: io::Error| StoreFileError::Writing(error.kind());
        let mut temp = tempfile::NamedTempFile::new_in(&self.directory).map_err(writing)?;
        temp.write_all(&bytes).map_err(writing)?;
        temp.as_file().sync_all().map_err(writing)?;
        temp.persist(&self.path)
            .map_err(|error| StoreFileError::Publishing(error.error.kind()))?;
        #[cfg(unix)]
        File::open(&self.directory)
            .and_then(|directory| directory.sync_all())
            .map_err(|error| StoreFileError::Unsynced(error.kind()))?;
        Ok(())
    }
}

impl fmt::Display for StoreFileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreFileError::InvalidPath => {
                f.write_str("account store path must be an absolute file path")
            }
            StoreFileError::Unreadable(kind) => {
                write!(f, "account store file is unreadable: {kind}")
            }
            StoreFileError::Corrupt => f.write_str("account store file is corrupt"),
            StoreFileError::Locking(kind) => write!(f, "account store lock is unavailable: {kind}"),
            StoreFileError::Encoding => f.write_str("account store document could not be encoded"),
            StoreFileError::Writing(kind) => {
                write!(f, "account store update could not be written: {kind}")
            }
            StoreFileError::Publishing(kind) => {
                write!(f, "account store update could not be published: {kind}")
            }
            StoreFileError::Unsynced(kind) => {
                write!(
                    f,
                    "account store update was published but not synced: {kind}"
                )
            }
        }
    }
}

impl std::error::Error for StoreFileError {}
