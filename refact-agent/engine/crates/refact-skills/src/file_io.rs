//! Bounded regular-file reads below a canonical directory.

use std::io;
use std::path::{Component, Path};

#[cfg(unix)]
fn open_file(base: &Path, path: &Path) -> io::Result<std::fs::File> {
    use rustix::fs::{open, openat, Mode, OFlags};

    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let file_flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    // Walk the canonical base as well: a concurrently replaced parent must not redirect the read.
    let mut dir = open("/", dir_flags, Mode::empty())?;
    for component in base.components() {
        match component {
            Component::RootDir => (),
            Component::Normal(name) => dir = openat(&dir, name, dir_flags, Mode::empty())?,
            _ => return Err(io::ErrorKind::InvalidInput.into()),
        }
    }
    let mut parts = path.components().peekable();
    while let Some(Component::Normal(name)) = parts.next() {
        if parts.peek().is_none() {
            return Ok(openat(&dir, name, file_flags, Mode::empty())?.into());
        }
        dir = openat(&dir, name, dir_flags, Mode::empty())?;
    }
    Err(io::ErrorKind::InvalidInput.into())
}

#[cfg(not(unix))]
fn open_file(base: &Path, path: &Path) -> io::Result<std::fs::File> {
    let mut full = base.to_path_buf();
    for component in path.components() {
        let Component::Normal(name) = component else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        full.push(name);
        if std::fs::symlink_metadata(&full)?.file_type().is_symlink() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    if dunce::canonicalize(&full)? != full || !std::fs::metadata(&full)?.is_file() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    std::fs::File::open(full)
}

#[derive(Debug)]
pub(crate) enum ReadError {
    Io(io::Error),
    NotRegular,
    TooLarge,
    NotUtf8,
}

pub(crate) async fn read_utf8(base: &Path, path: &Path, limit: u64) -> Result<String, ReadError> {
    String::from_utf8(read_bytes(base, path, limit).await?).map_err(|_| ReadError::NotUtf8)
}

pub(crate) async fn read_bytes(base: &Path, path: &Path, limit: u64) -> Result<Vec<u8>, ReadError> {
    Ok(read_regular(base, path, limit).await?.0)
}

/// Read bytes and executable status from the same regular-file handle.
pub(crate) async fn read_regular(
    base: &Path,
    path: &Path,
    limit: u64,
) -> Result<(Vec<u8>, bool), ReadError> {
    use std::io::Read;

    let base = base.to_path_buf();
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let file = open_file(&base, &path).map_err(ReadError::Io)?;
        let meta = file.metadata().map_err(ReadError::Io)?;
        if !meta.is_file() {
            return Err(ReadError::NotRegular);
        }
        if meta.len() > limit {
            return Err(ReadError::TooLarge);
        }
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        file.take(limit + 1)
            .read_to_end(&mut bytes)
            .map_err(ReadError::Io)?;
        if bytes.len() as u64 > limit {
            return Err(ReadError::TooLarge);
        }
        #[cfg(unix)]
        let executable = {
            use std::os::unix::fs::PermissionsExt;
            meta.permissions().mode() & 0o111 != 0
        };
        #[cfg(not(unix))]
        let executable = false;
        Ok((bytes, executable))
    })
    .await
    .map_err(|err| ReadError::Io(io::Error::other(err)))?
}
