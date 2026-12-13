use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use axum::http::StatusCode;
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, OpenOptions};
use hyper::body::Bytes;
use refact_core::chat_types::{is_attachment_path, AttachmentFile};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::app_state::AppState;
use crate::custom_error::ScratchError;
use crate::python_tool::workspace::PythonWorkspace;

pub const CHUNK_BYTES: usize = 4 * 1024 * 1024;
const FILE_LIMIT: u64 = 512 * 1024 * 1024;
const CHAT_LIMIT: u64 = 32 * 1024 * 1024 * 1024;
const CHAT_FILES: usize = 4096;
const STAGE_DIR: &str = "attachment-staging";
const STAGE_TTL: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Upload {
    pub upload_id: Uuid,
    pub offset: u64,
    pub total: u64,
    pub name: String,
    pub mime: String,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum UploadResult {
    More { offset: u64 },
    Complete(AttachmentFile),
}

fn err(status: StatusCode, detail: &str) -> ScratchError {
    ScratchError::new(status, detail.to_owned())
}
fn unavailable(_: impl std::fmt::Display) -> ScratchError {
    err(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Attachment storage unavailable",
    )
}
fn conflict() -> ScratchError {
    err(
        StatusCode::CONFLICT,
        "Upload offset or metadata does not match",
    )
}
fn invalid_file() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "Invalid attachment file")
}

fn extension(value: &str) -> String {
    if (1..=12).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_alphanumeric()) {
        value.to_ascii_lowercase()
    } else {
        "bin".into()
    }
}

impl Upload {
    fn validate(&self, n: usize) -> Result<(), ScratchError> {
        if self.total > FILE_LIMIT || n > CHUNK_BYTES {
            return Err(err(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Attachment or chunk exceeds size limit",
            ));
        }
        if self
            .offset
            .checked_add(n as u64)
            .is_none_or(|end| end > self.total)
            || (n == 0 && self.total != 0)
            || self.name.is_empty()
            || self.name.len() > 1024
            || matches!(self.name.as_str(), "." | "..")
            || self.name.contains(['/', '\\'])
            || self.name.chars().any(char::is_control)
            || self.mime.len() > 255
            || self.mime.chars().any(char::is_control)
        {
            return Err(err(
                StatusCode::BAD_REQUEST,
                "Invalid attachment metadata or chunk range",
            ));
        }
        Ok(())
    }

    fn stage_name(&self) -> String {
        let mut hash = Sha256::new();
        hash.update(self.name.as_bytes());
        hash.update([0]);
        hash.update(self.mime.as_bytes());
        format!(
            "{}-{}-{:x}.part",
            self.upload_id.simple(),
            self.total,
            hash.finalize()
        )
    }
}

async fn workspace(app: &AppState, chat_id: &str) -> Result<PathBuf, ScratchError> {
    crate::chat::trajectories::validate_trajectory_id(chat_id)?;
    PythonWorkspace::existing_for_chat(app, chat_id)
        .await
        .map_err(unavailable)?
        .map(|ws| ws.dir().to_path_buf())
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "Chat not found"))
}

fn child(parent: &Dir, name: &OsStr, create: bool) -> io::Result<Dir> {
    match parent.open_dir_nofollow(name) {
        Err(e) if e.kind() == io::ErrorKind::NotFound && create => {
            match parent.create_dir(name) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
                other => other?,
            }
            parent.open_dir_nofollow(name)
        }
        other => other,
    }
}

fn open_dir(path: &Path, create: bool) -> io::Result<Dir> {
    if !path.is_absolute() {
        return Err(invalid_file());
    }
    let volume = path.ancestors().last().ok_or_else(invalid_file)?;
    let mut dir = Dir::open_ambient_dir(volume, cap_std::ambient_authority())?;
    for component in path
        .strip_prefix(volume)
        .map_err(io::Error::other)?
        .components()
    {
        let Component::Normal(name) = component else {
            return Err(invalid_file());
        };
        dir = child(&dir, name, create)?;
    }
    Ok(dir)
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

fn regular(dir: &Dir, name: &str, opts: &OpenOptions) -> io::Result<File> {
    let file = dir.open_with(name, opts)?.into_std();
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(invalid_file());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 {
            return Err(invalid_file());
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        };
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if meta.file_attributes() & 0x400 != 0 || info.nNumberOfLinks != 1 {
            return Err(invalid_file());
        }
    }
    Ok(file)
}

fn source(artifacts: &Dir, name: &str, expected: Option<u64>) -> io::Result<(File, u64)> {
    if !is_attachment_path(name) {
        return Err(invalid_file());
    }
    let file = regular(artifacts, name, options().read(true))?;
    let len = file.metadata()?.len();
    if len > FILE_LIMIT || expected.is_some_and(|n| n != len) {
        return Err(invalid_file());
    }
    Ok((file, len))
}

fn copy_hashed(file: File, len: u64, mut out: impl Write) -> io::Result<String> {
    let mut reader = file.take(len + 1);
    let mut hash = Sha256::new();
    let mut total = 0;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > len {
            return Err(invalid_file());
        }
        hash.update(&buf[..n]);
        out.write_all(&buf[..n])?;
    }
    if total != len {
        return Err(invalid_file());
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn copy_verified(
    artifacts: &Dir,
    name: &str,
    len: Option<u64>,
    out: impl Write,
) -> io::Result<u64> {
    let (file, size) = source(artifacts, name, len)?;
    let hash = copy_hashed(file, size, out)?;
    if !name
        .strip_prefix("attachment-")
        .is_some_and(|s| s.starts_with(&hash))
    {
        return Err(invalid_file());
    }
    Ok(size)
}

struct Store {
    artifacts: Dir,
    staging: Dir,
    _lock: File,
}

impl Store {
    fn lock(root: &Path) -> io::Result<Self> {
        let workspace = open_dir(root, true)?;
        let staging = child(&workspace, STAGE_DIR.as_ref(), true)?;
        let lock = regular(
            &staging,
            "lock",
            options().create(true).read(true).write(true),
        )?;
        lock.lock()?;
        let artifacts = child(&workspace, "artifacts".as_ref(), true)?;
        Ok(Self {
            staging,
            artifacts,
            _lock: lock,
        })
    }

    // Reserve the declared total at offset zero, including concurrent incomplete files.
    fn reserve(&self, id: Uuid, total: u64) -> Result<(), ScratchError> {
        let mut size = total;
        let mut count = 1;
        let mut partial = 0;
        for (i, entry) in self.staging.entries().map_err(unavailable)?.enumerate() {
            if i > 256 {
                return Err(err(
                    StatusCode::INSUFFICIENT_STORAGE,
                    "Too many staged attachments",
                ));
            }
            let entry = entry.map_err(unavailable)?;
            let name = entry.file_name();
            let Some((uuid, rest)) = name
                .to_str()
                .and_then(|s| s.strip_suffix(".part"))
                .and_then(|s| s.split_once('-'))
            else {
                continue;
            };
            let Some((declared, hash)) = rest.split_once('-') else {
                continue;
            };
            let (Ok(uuid), Ok(declared)) = (Uuid::parse_str(uuid), declared.parse::<u64>()) else {
                continue;
            };
            if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            let meta = self.staging.symlink_metadata(&name).map_err(unavailable)?;
            if meta.is_file()
                && meta
                    .modified()
                    .ok()
                    .and_then(|m| m.into_std().elapsed().ok())
                    .is_some_and(|age| age >= STAGE_TTL)
            {
                self.staging.remove_file(&name).map_err(unavailable)?;
                continue;
            }
            if uuid == id {
                return Err(conflict());
            }
            size = size.saturating_add(declared);
            count += 1;
            partial += 1;
        }
        for (i, entry) in self.artifacts.entries().map_err(unavailable)?.enumerate() {
            if i >= 65536 {
                return Err(err(
                    StatusCode::INSUFFICIENT_STORAGE,
                    "Too many artifact directory entries",
                ));
            }
            let name = entry.map_err(unavailable)?.file_name();
            if name.to_str().is_some_and(is_attachment_path) {
                count += 1;
                size = size.saturating_add(
                    self.artifacts
                        .symlink_metadata(name)
                        .map_err(unavailable)?
                        .len(),
                );
            }
        }
        if size > CHAT_LIMIT || count > CHAT_FILES || partial >= 64 {
            return Err(err(
                StatusCode::INSUFFICIENT_STORAGE,
                "Chat attachment storage limit reached",
            ));
        }
        Ok(())
    }

    fn append(
        &self,
        upload: &Upload,
        bytes: &[u8],
        ext: &str,
    ) -> Result<UploadResult, ScratchError> {
        let stage = upload.stage_name();
        let first = upload.offset == 0;
        if first {
            self.reserve(upload.upload_id, upload.total)?;
        }
        let mut opts = options();
        opts.read(true).write(true).create_new(first);
        let mut file = regular(&self.staging, &stage, &opts).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::AlreadyExists => conflict(),
            _ => unavailable(e),
        })?;
        let offset = file.seek(io::SeekFrom::End(0)).map_err(unavailable)?;
        if offset != upload.offset {
            return Err(conflict());
        }
        let result = (|| {
            file.write_all(bytes).map_err(unavailable)?;
            let end = offset + bytes.len() as u64;
            if end < upload.total {
                return Ok(UploadResult::More {
                    offset: end,
                });
            }
            file.sync_all().map_err(unavailable)?;
            file.rewind().map_err(unavailable)?;
            let digest = copy_hashed(file, end, io::sink()).map_err(unavailable)?;
            let path = format!("attachment-{digest}.{}", extension(ext));
            match self.staging.hard_link(&stage, &self.artifacts, &path) {
                Ok(()) => (),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    copy_verified(&self.artifacts, &path, Some(end), io::sink())
                        .map_err(unavailable)?;
                }
                Err(e) => return Err(unavailable(e)),
            }
            Ok(UploadResult::Complete(AttachmentFile {
                path,
                bytes: end,
                name: upload.name.clone(),
                mime: upload.mime.clone(),
            }))
        })();
        if !matches!(result, Ok(UploadResult::More { .. })) {
            self.staging.remove_file(&stage).map_err(unavailable)?;
        }
        result
    }
}

pub async fn upload_chunk(
    app: &AppState,
    chat_id: &str,
    upload: Upload,
    bytes: Bytes,
) -> Result<UploadResult, ScratchError> {
    upload.validate(bytes.len())?;
    let root = workspace(app, chat_id).await?;
    tokio::task::spawn_blocking(move || {
        let ext = Path::new(&upload.name)
            .extension()
            .and_then(OsStr::to_str)
            .unwrap_or("");
        Store::lock(&root)
            .map_err(unavailable)?
            .append(&upload, &bytes, ext)
    })
    .await
    .map_err(unavailable)?
}

pub async fn save_bytes(
    app: &AppState,
    chat_id: &str,
    extension: &str,
    bytes: &[u8],
) -> Result<String, String> {
    if bytes.len() as u64 > FILE_LIMIT {
        return Err("Attachment exceeds size limit".into());
    }
    let root = workspace(app, chat_id).await.map_err(|e| e.message)?;
    let ext = self::extension(extension);
    let bytes = bytes.to_owned();
    tokio::task::spawn_blocking(move || {
        let upload = Upload {
            upload_id: Uuid::new_v4(),
            offset: 0,
            total: bytes.len() as u64,
            name: format!("attachment.{ext}"),
            mime: String::new(),
        };
        let store = Store::lock(&root).map_err(unavailable)?;
        let path = format!("attachment-{:x}.{ext}", Sha256::digest(&bytes));
        match copy_verified(&store.artifacts, &path, Some(upload.total), io::sink()) {
            Ok(_) => return Ok(path),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(unavailable(error)),
        }
        match store.append(&upload, &bytes, &ext)? {
            UploadResult::Complete(file) => Ok(file.path),
            UploadResult::More {
                ..
            } => Err(unavailable("incomplete write")),
        }
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.message)
}

pub async fn verify_file(
    app: &AppState,
    chat_id: &str,
    file: &AttachmentFile,
) -> Result<(), String> {
    let root = workspace(app, chat_id).await.map_err(|e| e.message)?;
    let (name, len) = (file.path.clone(), file.bytes);
    tokio::task::spawn_blocking(move || {
        copy_verified(
            &open_dir(&root.join("artifacts"), false)?,
            &name,
            Some(len),
            io::sink(),
        )
        .map(|_| ())
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

pub async fn read_bytes(
    app: &AppState,
    chat_id: &str,
    path: &str,
    expected_bytes: u64,
) -> Result<Vec<u8>, String> {
    let root = workspace(app, chat_id).await.map_err(|e| e.message)?;
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || -> io::Result<_> {
        let mut bytes = Vec::new();
        copy_verified(
            &open_dir(&root.join("artifacts"), false)?,
            &path,
            Some(expected_bytes),
            &mut bytes,
        )?;
        Ok(bytes)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

// Hash the exact snapshot served. Python can edit an artifact even after it has been opened.
pub async fn download(
    app: &AppState,
    chat_id: &str,
    path: String,
) -> Result<(File, u64, tokio::sync::SemaphorePermit<'static>), ScratchError> {
    if !is_attachment_path(&path) {
        return Err(err(StatusCode::BAD_REQUEST, "Invalid attachment path"));
    }
    let root = workspace(app, chat_id).await?;
    static DOWNLOADS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);
    let slot = DOWNLOADS.try_acquire().map_err(|_| {
        err(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many attachment downloads",
        )
    })?;
    tokio::task::spawn_blocking(move || -> io::Result<_> {
        let dir = open_dir(&root.join("artifacts"), false)?;
        let mut snapshot = tempfile::tempfile()?;
        let len = copy_verified(&dir, &path, None, &mut snapshot)?;
        snapshot.rewind()?;
        Ok((snapshot, len, slot))
    })
    .await
    .map_err(unavailable)?
    .map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => err(StatusCode::NOT_FOUND, "Attachment not found"),
        io::ErrorKind::InvalidData => err(
            StatusCode::CONFLICT,
            "Attachment no longer matches its reference",
        ),
        _ => unavailable(e),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn upload(total: u64) -> Upload {
        Upload {
            upload_id: Uuid::new_v4(),
            offset: 0,
            total,
            name: "original.TxT".into(),
            mime: "text/plain".into(),
        }
    }

    #[test]
    fn ranges_are_checked_before_writing_anything() {
        let mut u = upload(FILE_LIMIT);
        assert!(u.validate(CHUNK_BYTES).is_ok());
        assert!(u.validate(CHUNK_BYTES + 1).is_err());
        assert!(u.validate(0).is_err());
        u.total += 1;
        assert!(u.validate(1).is_err());
        u.total = 0;
        assert!(u.validate(0).is_ok());
        assert!(u.validate(1).is_err());
        u.offset = u64::MAX;
        assert!(u.validate(1).is_err());
        for ext in ["", "ü", "../txt", "tar.gz", "1234567890123"] {
            assert_eq!(extension(ext), "bin");
        }
        assert_eq!(extension("JpG"), "jpg");
    }

    #[test]
    fn sequential_chunks_pin_metadata_publish_once_and_check_existing_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::lock(&dunce::canonicalize(temp.path()).unwrap()).unwrap();
        let mut u = upload(3);
        assert!(matches!(
            store.append(&u, b"a", "TxT").unwrap(),
            UploadResult::More {
                offset: 1
            }
        ));
        assert!(store.artifacts.entries().unwrap().next().is_none());
        assert_eq!(
            store.append(&u, b"a", "txt").unwrap_err().status_code,
            StatusCode::CONFLICT
        );
        u.offset = 2;
        assert_eq!(
            store.append(&u, b"c", "txt").unwrap_err().status_code,
            StatusCode::CONFLICT
        );
        u.offset = 1;
        u.total = 2;
        assert_eq!(
            store.append(&u, b"b", "txt").unwrap_err().status_code,
            StatusCode::CONFLICT
        );
        u.total = 3;
        u.name = "changed".into();
        assert_eq!(
            store.append(&u, b"bc", "txt").unwrap_err().status_code,
            StatusCode::CONFLICT
        );
        u.name = "original.TxT".into();
        let UploadResult::Complete(file) = store.append(&u, b"bc", "TxT").unwrap() else {
            panic!()
        };
        assert_eq!(
            file.path,
            "attachment-ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad.txt"
        );
        assert!(source(&store.artifacts, &file.path, Some(4)).is_err());
        assert!(source(&store.artifacts, "../private", None).is_err());
        assert_eq!(store.staging.entries().unwrap().count(), 1);
        let mut copied = vec![];
        assert_eq!(
            copy_verified(&store.artifacts, &file.path, Some(3), &mut copied).unwrap(),
            3
        );
        assert_eq!(copied, b"abc");
        assert!(store.append(&upload(3), b"abc", "TXT").is_ok());
        store.artifacts.write(&file.path, b"bad").unwrap();
        assert!(store.append(&upload(3), b"abc", "TXT").is_err());
        assert!(copy_verified(&store.artifacts, &file.path, Some(3), io::sink()).is_err());
        assert_eq!(store.artifacts.read(&file.path).unwrap(), b"bad");
        let UploadResult::Complete(empty) = store.append(&upload(0), b"", "").unwrap() else {
            panic!()
        };
        assert_eq!(empty.bytes, 0);
        assert!(empty.path.ends_with(".bin"));
    }

    #[test]
    fn stale_parts_reclaimed_and_active_reservations_bounded() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let store = Store::lock(&root).unwrap();
        let stale = upload(12);
        store.append(&stale, b"x", "txt").unwrap();
        let stage_path = root.join(STAGE_DIR).join(stale.stage_name());
        filetime::set_file_mtime(&stage_path, filetime::FileTime::from_unix_time(2, 0)).unwrap();
        for _ in 0..64 {
            store.append(&upload(FILE_LIMIT), b"x", "txt").unwrap();
        }
        assert!(!stage_path.exists());
        assert_eq!(
            store
                .append(&upload(1), b"x", "txt")
                .unwrap_err()
                .status_code,
            StatusCode::INSUFFICIENT_STORAGE
        );
        assert_eq!(store.staging.entries().unwrap().count(), 65);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_and_hard_links_never_read_or_modified() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let outside = root.join("outside");
        std::fs::create_dir(&outside).unwrap();
        symlink(&outside, root.join("alias")).unwrap();
        assert!(Store::lock(&root.join("alias/chat")).is_err());
        assert!(!outside.join("chat").exists());
        let store = Store::lock(&root.join("own")).unwrap();
        let target = outside.join("private");
        std::fs::write(&target, b"abc").unwrap();
        let path =
            "attachment-ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad.txt";
        let linked = root.join("own/artifacts").join(path);
        symlink(&target, &linked).unwrap();
        assert!(store.append(&upload(3), b"abc", "txt").is_err());
        assert!(copy_verified(&store.artifacts, path, None, io::sink()).is_err());
        std::fs::remove_file(&linked).unwrap();
        std::fs::hard_link(&target, &linked).unwrap();
        assert!(copy_verified(&store.artifacts, path, None, io::sink()).is_err());
        let mut u = upload(4);
        u.offset = 3;
        let staged = root.join("own").join(STAGE_DIR).join(u.stage_name());
        symlink(&target, staged).unwrap();
        assert!(store.append(&u, b"x", "txt").is_err());
        assert_eq!(std::fs::read(target).unwrap(), b"abc");
    }
}
