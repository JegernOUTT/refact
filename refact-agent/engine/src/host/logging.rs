use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use tracing_subscriber::filter::EnvFilter;

pub const DEFAULT_LOG_FILTER_LEVEL: &str = "info";
pub const NOISY_LOG_TARGETS: &[&str] = &[
    "hyper",
    "hyper_util",
    "h2",
    "tower",
    "tower_http",
    "rustls",
    "mio",
    "tokio_util",
    "reqwest",
];
pub const LOG_FILE_MAX_BYTES: u64 = 64 * 1024 * 1024;
pub const LOG_DIR_MAX_BYTES: u64 = 300 * 1024 * 1024;
pub const LOG_RETENTION_SECS: u64 = 14 * 24 * 60 * 60;
pub const ROTATED_LOG_FILES_TO_KEEP: usize = 3;

pub fn default_log_filter_directives() -> String {
    log_filter_directives(DEFAULT_LOG_FILTER_LEVEL)
}

pub fn log_filter_directives(default_level: &str) -> String {
    std::iter::once(default_level.to_string())
        .chain(
            NOISY_LOG_TARGETS
                .iter()
                .map(|target| format!("{target}=warn")),
        )
        .collect::<Vec<_>>()
        .join(",")
}

pub fn rust_log_is_set() -> bool {
    std::env::var_os("RUST_LOG").is_some_and(|value| !value.is_empty())
}

pub fn log_env_filter() -> EnvFilter {
    log_env_filter_with_default_level(DEFAULT_LOG_FILTER_LEVEL)
}

pub fn log_env_filter_with_default_level(default_level: &str) -> EnvFilter {
    let directives = std::env::var("RUST_LOG")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| log_filter_directives(default_level));
    EnvFilter::new(directives)
}

pub fn non_blocking_bounded_log_writer(
    path: &Path,
) -> (
    tracing_appender::non_blocking::NonBlocking,
    tracing_appender::non_blocking::WorkerGuard,
) {
    non_blocking_bounded_log_writer_with_prune(path, false)
}

pub fn non_blocking_bounded_log_writer_with_prune(
    path: &Path,
    prune_logs: bool,
) -> (
    tracing_appender::non_blocking::NonBlocking,
    tracing_appender::non_blocking::WorkerGuard,
) {
    match BoundedLogWriter::new(path, prune_logs) {
        Ok(writer) => tracing_appender::non_blocking(writer),
        Err(error) => {
            eprintln!("failed to open log file {}: {error}", path.display());
            tracing_appender::non_blocking(io::stderr())
        }
    }
}

pub struct BoundedLogWriter {
    pub path: PathBuf,
    pub file: Option<File>,
    pub bytes_written: u64,
}

impl BoundedLogWriter {
    fn new(path: &Path, prune_logs: bool) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
            rotate_log_file_if_oversized(path, LOG_FILE_MAX_BYTES)?;
            if prune_logs {
                prune_log_dir(parent, path)?;
            }
        }
        let file = open_log_file(path)?;
        let bytes_written = file.metadata().map(|metadata| metadata.len()).unwrap_or(0);
        Ok(Self {
            path: path.to_path_buf(),
            file: Some(file),
            bytes_written,
        })
    }

    fn rotate(&mut self) -> io::Result<()> {
        if let Some(mut file) = self.file.take() {
            file.flush()?;
        }
        rotate_log_file_sequence(&self.path, ROTATED_LOG_FILES_TO_KEEP)?;
        self.file = Some(open_log_file(&self.path)?);
        self.bytes_written = 0;
        Ok(())
    }
}

impl Write for BoundedLogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.bytes_written > 0
            && self.bytes_written.saturating_add(buf.len() as u64) > LOG_FILE_MAX_BYTES
        {
            self.rotate()?;
        }
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "log file is closed"))?;
        let written = file.write(buf)?;
        self.bytes_written = self.bytes_written.saturating_add(written as u64);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(file) = self.file.as_mut() {
            file.flush()
        } else {
            Ok(())
        }
    }
}

pub fn open_log_file(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    OpenOptions::new().create(true).append(true).open(path)
}

pub fn rotate_log_file_if_oversized(path: &Path, max_bytes: u64) -> io::Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if metadata.file_type().is_file() && metadata.len() > max_bytes {
        rotate_log_file_sequence(path, ROTATED_LOG_FILES_TO_KEEP)?;
    }
    Ok(())
}

pub fn rotate_log_file_sequence(path: &Path, backups: usize) -> io::Result<()> {
    if backups == 0 {
        return remove_log_file(path);
    }
    remove_log_file(&numbered_log_path(path, backups))?;
    for index in (1..backups).rev() {
        rename_log_file_if_exists(
            &numbered_log_path(path, index),
            &numbered_log_path(path, index + 1),
        )?;
    }
    rename_log_file_if_exists(path, &numbered_log_path(path, 1))?;
    Ok(())
}

pub fn numbered_log_path(path: &Path, index: usize) -> PathBuf {
    let mut file_name = path.file_name().unwrap_or_default().to_os_string();
    file_name.push(format!(".{index}"));
    path.with_file_name(file_name)
}

pub fn rename_log_file_if_exists(from: &Path, to: &Path) -> io::Result<()> {
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

pub fn prune_log_dir(logs_dir: &Path, active_path: &Path) -> io::Result<()> {
    prune_log_dir_with_limits(
        logs_dir,
        active_path,
        Duration::from_secs(LOG_RETENTION_SECS),
        LOG_DIR_MAX_BYTES,
        ROTATED_LOG_FILES_TO_KEEP,
    )
}

pub fn prune_log_dir_with_limits(
    logs_dir: &Path,
    active_path: &Path,
    max_age: Duration,
    max_total_bytes: u64,
    rotated_daemon_files_to_keep: usize,
) -> io::Result<()> {
    let mut candidates = collect_log_candidates(logs_dir, active_path)?;
    let now = SystemTime::now();
    let mut delete_paths = std::collections::HashSet::new();

    for candidate in &candidates {
        let too_old = now
            .duration_since(candidate.modified)
            .map(|age| age > max_age)
            .unwrap_or(false);
        if too_old || is_unittest_worker_log_name(&candidate.file_name) {
            delete_paths.insert(candidate.path.clone());
        }
    }

    let mut daemon_rotations = candidates
        .iter()
        .filter(|candidate| is_daemon_rotation_log_name(&candidate.file_name))
        .collect::<Vec<_>>();
    daemon_rotations.sort_by(|a, b| b.modified.cmp(&a.modified));
    for candidate in daemon_rotations
        .into_iter()
        .skip(rotated_daemon_files_to_keep)
    {
        delete_paths.insert(candidate.path.clone());
    }

    for path in delete_paths.iter() {
        remove_log_file(path)?;
    }
    candidates.retain(|candidate| !delete_paths.contains(&candidate.path));

    let active_len = fs::metadata(active_path)
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    let mut total_bytes = active_len.saturating_add(candidates.iter().map(|c| c.len).sum::<u64>());
    candidates.sort_by(|a, b| a.modified.cmp(&b.modified));
    for candidate in candidates {
        if total_bytes <= max_total_bytes {
            break;
        }
        remove_log_file(&candidate.path)?;
        total_bytes = total_bytes.saturating_sub(candidate.len);
    }
    Ok(())
}

#[derive(Clone)]
pub struct LogCandidate {
    pub path: PathBuf,
    pub file_name: String,
    pub len: u64,
    pub modified: SystemTime,
}

pub fn collect_log_candidates(
    logs_dir: &Path,
    active_path: &Path,
) -> io::Result<Vec<LogCandidate>> {
    let mut candidates = Vec::new();
    let active_file_name = active_path
        .file_name()
        .map(|name| name.to_string_lossy().to_string());
    let entries = match fs::read_dir(logs_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(candidates),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if path == active_path {
            continue;
        }
        if !entry.file_type()?.is_file() {
            continue;
        }
        let file_name = entry.file_name().to_string_lossy().to_string();
        if file_name == "daemon.log" || active_file_name.as_deref() == Some(file_name.as_str()) {
            continue;
        }
        if !is_daemon_or_worker_log_name(&file_name) {
            continue;
        }
        let metadata = entry.metadata()?;
        candidates.push(LogCandidate {
            path,
            file_name,
            len: metadata.len(),
            modified: metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
        });
    }
    Ok(candidates)
}

pub fn is_daemon_or_worker_log_name(name: &str) -> bool {
    name == "daemon.log"
        || is_daemon_rotation_log_name(name)
        || (name.starts_with("worker-") && (name.ends_with(".log") || name.contains(".log.")))
        || crate::host::paths::is_project_worker_log_name(name)
}

pub fn is_daemon_rotation_log_name(name: &str) -> bool {
    name.starts_with("daemon.log.")
}

pub fn is_unittest_worker_log_name(name: &str) -> bool {
    name.starts_with("worker-unittest-") && (name.ends_with(".log") || name.contains(".log."))
}

pub fn remove_log_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}
