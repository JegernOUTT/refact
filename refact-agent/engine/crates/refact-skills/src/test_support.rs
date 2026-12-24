//! Folders that do not answer, for tests of what waits for them.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tokio::sync::watch;

/// The silent paths, each with the number of reads that wait there now.
static SILENT: Mutex<Vec<(PathBuf, watch::Sender<usize>)>> = Mutex::new(Vec::new());

/// Until it is dropped, reads of lent skills at or below the path do not end.
pub struct Silence(PathBuf, watch::Sender<usize>);

impl Silence {
    pub fn of(path: impl Into<PathBuf>) -> Self {
        let silence = Self(path.into(), watch::Sender::new(0));
        let entry = (silence.0.clone(), silence.1.clone());
        SILENT.lock().unwrap().push(entry);
        silence
    }

    /// Returns when a read waits in the silence.
    pub async fn holds_a_read(&self) {
        let mut reads = self.1.subscribe();
        reads.wait_for(|reads| *reads > 0).await.unwrap();
    }
}

impl Drop for Silence {
    fn drop(&mut self) {
        SILENT.lock().unwrap().retain(|(path, _)| *path != self.0);
    }
}

struct Waiting(watch::Sender<usize>);

impl Drop for Waiting {
    fn drop(&mut self) {
        self.0.send_modify(|reads| *reads -= 1);
    }
}

pub(crate) async fn answer(path: &Path) {
    let reads = {
        let silent = SILENT.lock().unwrap();
        let mut silent = silent.iter();
        silent
            .find(|(silent, _)| path.starts_with(silent))
            .map(|(_, reads)| reads.clone())
    };
    if let Some(reads) = reads {
        reads.send_modify(|reads| *reads += 1);
        let _waiting = Waiting(reads);
        std::future::pending().await
    }
}
