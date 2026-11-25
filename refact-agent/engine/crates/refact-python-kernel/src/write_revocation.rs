use std::{
    fs::File,
    io::{self, Write},
    path::Path,
    sync::atomic::{AtomicBool, AtomicU8, Ordering},
};
#[cfg(unix)]
use std::os::unix::fs::FileExt;
#[cfg(windows)]
use std::os::windows::fs::FileExt;

pub struct WriteRevocation {
    marker: tempfile::NamedTempFile,
    revoked: AtomicBool,
    delivery: AtomicU8,
    failed: tokio::sync::Notify,
    worker_kill: Option<tokio::sync::mpsc::UnboundedSender<()>>,
}

const DELIVERY_FAILED: u8 = 1;
const FEED_ACTIVE: u8 = 2;

impl WriteRevocation {
    pub fn new(run_dir: &Path) -> io::Result<Self> {
        let mut marker = tempfile::Builder::new()
            .prefix(".write-privacy-")
            .tempfile_in(run_dir)?;
        marker.write_all(&[0])?;
        Ok(Self {
            marker,
            revoked: AtomicBool::new(false),
            delivery: AtomicU8::new(0),
            failed: tokio::sync::Notify::new(),
            worker_kill: None,
        })
    }

    #[doc(hidden)]
    pub fn new_read_only_for_test(run_dir: &Path) -> io::Result<Self> {
        let mut capability = Self::new(run_dir)?;
        let reader = File::open(capability.path())?;
        *capability.marker.as_file_mut() = reader;
        Ok(capability)
    }

    pub fn path(&self) -> &Path {
        self.marker.path()
    }

    pub fn revoke(&self) -> io::Result<()> {
        self.revoked.store(true, Ordering::Release);
        let result = write_revoked(self.marker.as_file());
        if result.is_err() {
            self.delivery.fetch_or(DELIVERY_FAILED, Ordering::AcqRel);
            self.failed.notify_one();
        }
        result
    }

    pub fn delivery_failed(&self) -> bool {
        self.delivery.load(Ordering::Acquire) & DELIVERY_FAILED != 0
    }

    pub async fn wait_for_delivery_failure(&self) {
        if !self.delivery_failed() {
            self.failed.notified().await;
        }
    }

    pub fn is_revoked(&self) -> bool {
        self.revoked.load(Ordering::Acquire)
    }

    pub fn with_worker_kill(
        mut self,
        kill: Option<tokio::sync::mpsc::UnboundedSender<()>>,
    ) -> Self {
        self.worker_kill = kill;
        self
    }

    pub fn begin_feed(&self) -> bool {
        self.delivery
            .compare_exchange(0, FEED_ACTIVE, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    pub fn finish_feed(&self) {
        self.delivery.fetch_and(!FEED_ACTIVE, Ordering::AcqRel);
    }

    pub fn request_worker_termination(&self) {
        if self.delivery.load(Ordering::Acquire) & FEED_ACTIVE != 0 {
            if let Some(kill) = &self.worker_kill {
                let _ = kill.send(());
            }
        }
    }
}

impl Drop for WriteRevocation {
    fn drop(&mut self) {
        let _ = self.revoke();
    }
}

#[cfg(unix)]
fn write_revoked(file: &File) -> io::Result<()> {
    file.write_all_at(&[1], 0)
}

#[cfg(windows)]
fn write_revoked(file: &File) -> io::Result<()> {
    loop {
        match file.seek_write(&[1], 0) {
            Ok(1) => return Ok(()),
            Ok(_) => return Err(io::ErrorKind::WriteZero.into()),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
}

pub(crate) struct WorkerWriteRevocation(File);

impl WorkerWriteRevocation {
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        if file.metadata()?.len() != 1 {
            return Err(io::Error::other("invalid Python write revocation marker"));
        }
        Ok(Self(file))
    }

    pub(crate) fn allows_writes(&self) -> bool {
        let mut byte = [0];
        #[cfg(unix)]
        let result = self.0.read_at(&mut byte, 0);
        #[cfg(windows)]
        let result = self.0.seek_read(&mut byte, 0);
        matches!(result, Ok(1)) && byte == [0]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncated_marker_fails_closed_before_and_after_engine_revokes() {
        let dir = tempfile::tempdir().unwrap();
        let engine = WriteRevocation::new(dir.path()).unwrap();
        let worker = WorkerWriteRevocation::open(engine.path()).unwrap();
        assert!(worker.allows_writes());
        File::options()
            .write(true)
            .truncate(true)
            .open(engine.path())
            .unwrap();
        assert!(!worker.allows_writes());
        assert!(WorkerWriteRevocation::open(engine.path()).is_err());
        engine.revoke().unwrap();
        assert!(!worker.allows_writes());
        assert!(!WorkerWriteRevocation::open(engine.path())
            .unwrap()
            .allows_writes());
    }

    #[test]
    fn dropping_engine_capability_revokes_an_open_worker_view() {
        let dir = tempfile::tempdir().unwrap();
        let engine = WriteRevocation::new(dir.path()).unwrap();
        let path = engine.path().to_owned();
        let worker = WorkerWriteRevocation::open(&path).unwrap();
        assert!(worker.allows_writes());
        drop(engine);
        assert!(!worker.allows_writes());
        assert!(!path.exists());
    }
}
