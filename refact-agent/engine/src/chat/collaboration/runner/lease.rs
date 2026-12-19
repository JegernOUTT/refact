//! Durable per-run OS file leases.
//!
//! A run holds an exclusive lock on `<cache>/collaboration/run-leases/<run>.lock`
//! from before its first effect until its outcome is recorded. Recovery takes
//! the same lock and holds it through its terminal write, so a run that another
//! live engine (or this one) still owns is never declared dead, and two
//! recoverers never race. Only an owner removes its file, after its outcome is
//! committed; a waiter that opened the old file then only finds a terminal run.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};

use crate::app_state::AppState;

pub(super) struct Lease {
    file: Option<File>,
    path: PathBuf,
}

impl std::fmt::Debug for Lease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lease").field("path", &self.path).finish()
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            // Remove while still locked so no new owner's file is ever deleted.
            let _ = std::fs::remove_file(&self.path);
            let _ = file.unlock();
        }
    }
}

pub(super) fn lease_dir(app: &AppState) -> PathBuf {
    app.paths.cache_dir.join("collaboration").join("run-leases")
}

fn file_name(run_id: &str) -> String {
    let safe = !run_id.is_empty()
        && run_id.len() <= 96
        && run_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if safe {
        format!("{run_id}.lock")
    } else {
        format!(
            "{}.lock",
            run_id
                .bytes()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        )
    }
}

/// Take the lease of `run_id`: `Ok(None)` while another holder (any process,
/// including this one) has it.
pub(super) fn try_acquire_in(dir: &Path, run_id: &str) -> Result<Option<Lease>, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("run lease directory: {e}"))?;
    let path = dir.join(file_name(run_id));
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| format!("run lease {}: {e}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(Lease {
            file: Some(file),
            path,
        })),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(format!("run lease {}: {e}", path.display())),
    }
}

pub(super) fn try_acquire(app: &AppState, run_id: &str) -> Result<Option<Lease>, String> {
    try_acquire_in(&lease_dir(app), run_id)
}
