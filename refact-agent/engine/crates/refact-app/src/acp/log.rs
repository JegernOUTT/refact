//! The log of `refact acp`: warnings on stderr, details in a file that all its processes share.

use std::fmt;
use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use tracing::level_filters::LevelFilter;
use tracing_subscriber::filter::{filter_fn, FilterExt};
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::time::FormatTime;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::Layer;

use crate::daemon::{
    log_env_filter, open_log_file, rotate_log_file_sequence, LOG_FILE_MAX_BYTES,
    ROTATED_LOG_FILES_TO_KEEP,
};

struct TimeAndPid;

impl FormatTime for TimeAndPid {
    fn format_time(&self, w: &mut Writer<'_>) -> fmt::Result {
        let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
        write!(w, "{now} {}", std::process::id())
    }
}

pub fn start(path: &Path) -> Option<tracing_appender::non_blocking::WorkerGuard> {
    let warnings = tracing_subscriber::fmt::layer()
        .with_writer(io::stderr)
        .with_ansi(false)
        .without_time()
        .with_filter(LevelFilter::WARN);
    let (file, guard) = match SharedLog::open(path, LOG_FILE_MAX_BYTES) {
        Ok(log) => {
            let (writer, guard) = tracing_appender::non_blocking(log);
            // Below this level the protocol library may print whole messages.
            let no_messages = filter_fn(|event| {
                !event.target().starts_with("agent_client_protocol")
                    || *event.level() <= tracing::Level::INFO
            });
            let layer = tracing_subscriber::fmt::layer()
                .with_writer(writer)
                .with_ansi(false)
                .with_timer(TimeAndPid)
                .with_filter(log_env_filter().and(no_messages));
            (Some(layer), Some(guard))
        }
        Err(error) => {
            eprintln!("refact acp: no log file at {}: {error}", path.display());
            (None, None)
        }
    };
    let _ = tracing_subscriber::registry()
        .with(warnings)
        .with(file)
        .try_init();
    guard
}

/// Appends to a file that other processes append to and rotate too.
struct SharedLog {
    path: PathBuf,
    file: File,
    max_bytes: u64,
}

impl SharedLog {
    fn open(path: &Path, max_bytes: u64) -> io::Result<Self> {
        Ok(Self {
            path: path.to_path_buf(),
            file: open_log_file(path)?,
            max_bytes,
        })
    }

    /// Moves on to a file with room. The lock and the second look keep two processes from rotating
    /// the same file away twice, which would drop a whole backup.
    fn make_room(&mut self, incoming: u64) -> io::Result<()> {
        let mut lock_name = self.path.file_name().unwrap_or_default().to_os_string();
        lock_name.push(".lock");
        let mut lock = crate::daemon::lock::open_lock(&self.path.with_file_name(lock_name))?;
        let _held = crate::daemon::lock::lock_blocking(&mut lock)?;
        let is_full = std::fs::metadata(&self.path)
            .is_ok_and(|current| current.len() > 0 && current.len() + incoming > self.max_bytes);
        if is_full {
            rotate_log_file_sequence(&self.path, ROTATED_LOG_FILES_TO_KEEP)?;
        }
        self.file = open_log_file(&self.path)?;
        Ok(())
    }
}

impl Write for SharedLog {
    fn write(&mut self, line: &[u8]) -> io::Result<usize> {
        let incoming = line.len() as u64;
        let written = self.file.metadata()?.len();
        if written > 0 && written + incoming > self.max_bytes {
            // A line in a file that is too large is better than no line.
            let _ = self.make_room(incoming);
        }
        self.file.write_all(line)?;
        Ok(line.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn processes_that_share_the_file_rotate_it_without_losing_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("logs").join("acp.log");
        let line = |writer: usize, n: usize| format!("{writer} {n:04}\n");
        const LINES: usize = 60;
        // Room for all lines in the file and its backups, but in no three of them.
        let max_bytes = (2 * LINES * line(0, 0).len() / 3) as u64;
        let mut logs = [(); 2].map(|()| SharedLog::open(&path, max_bytes).unwrap());
        std::thread::scope(|scope| {
            for (writer, log) in logs.iter_mut().enumerate() {
                scope.spawn(move || {
                    for n in 0..LINES {
                        assert_eq!(log.write(line(writer, n).as_bytes()).unwrap(), 7);
                    }
                });
            }
        });

        let mut lines = Vec::new();
        let mut files = 0;
        for index in 0..=ROTATED_LOG_FILES_TO_KEEP {
            let file = match index {
                0 => path.clone(),
                index => crate::daemon::numbered_log_path(&path, index),
            };
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            files += 1;
            assert!(
                text.len() as u64 <= max_bytes + 14,
                "{index}: {}",
                text.len()
            );
            lines.extend(text.lines().map(str::to_owned));
        }
        assert!(files > 1, "nothing was rotated");
        lines.sort();
        let expected: Vec<String> = (0..2)
            .flat_map(|writer| (0..LINES).map(move |n| line(writer, n).trim_end().to_owned()))
            .collect();
        assert_eq!(lines, expected);
    }
}
