//! Test fixtures keep what they write under test temporary directories, never in the user's
//! home directory.

/// A test context spills exec output logs into its own cache directory.
#[tokio::test]
async fn exec_output_spills_into_the_test_context_cache() {
    use crate::exec::transcript::{DEFAULT_MAX_BYTES, DEFAULT_SPILL_THRESHOLD_BYTES};
    use crate::exec::{ExecMode, ExecOutputStream, ExecOwnerMeta, ExecProcessMeta};

    let gcx = crate::global_context::tests::make_test_gcx().await;
    let meta = ExecProcessMeta::new(ExecMode::Background, "noisy fixture".into()).with_owner(
        ExecOwnerMeta {
            chat_id: Some("home-isolation".into()),
            ..Default::default()
        },
    );
    let snapshot = gcx.exec_registry.register(meta, DEFAULT_MAX_BYTES).await;
    let id = snapshot.meta.process_id.clone();
    let output = "x".repeat(DEFAULT_SPILL_THRESHOLD_BYTES + 1);
    gcx.exec_registry
        .append_output(&id, ExecOutputStream::Stdout, output)
        .await
        .unwrap();
    let log = gcx
        .exec_registry
        .disk_log_path(&id)
        .await
        .expect("the output spilled to disk");
    assert!(log.starts_with(gcx.cache_dir.join("exec")), "{}", log.display());
    assert!(log.is_file(), "{}", log.display());
}

/// A test process keeps private automation runtime state under its temporary root. Off Unix the
/// private runtime fails closed instead (`scheduler::tests::non_unix_durable_project_store_fails_closed_without_private_runtime`).
#[cfg(unix)]
#[tokio::test]
async fn automation_runtime_stays_under_the_test_process_root() {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let project = crate::test_paths::tempdir();
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![project.path().to_path_buf()];
    crate::scheduler::automation_runtime::execution_owner(&gcx)
        .await
        .unwrap();
    let journal = refact_scheduler_core::automation::journal_path(project.path()).unwrap();
    assert!(journal.is_file(), "{}", journal.display());
    // The runtime base is canonical; the process root is spelled as the temporary directory is,
    // which can be a symlink (macOS `/var` -> `/private/var`).
    let journal = dunce::canonicalize(&journal).unwrap();
    let root = dunce::canonicalize(crate::test_tmp::process_root()).unwrap();
    assert!(
        journal.starts_with(&root),
        "{} is outside {}",
        journal.display(),
        root.display()
    );
}

#[cfg(unix)]
fn entries_under(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() && !path.is_symlink() {
                pending.push(path.clone());
            }
            found.push(path);
        }
    }
    found.sort();
    found
}

/// What a drain keeps of a child's output: the first [`CAPTURE_LIMIT`] bytes, and how many more
/// arrived. The drain keeps reading past the limit, so the child never blocks on a full pipe.
#[cfg(unix)]
#[derive(Default)]
struct Captured {
    kept: Vec<u8>,
    dropped: u64,
}

#[cfg(unix)]
const CAPTURE_LIMIT: usize = 64 * 1024;

/// Drains `pipe` on its own thread into a capped buffer the guard can read at any point; the
/// receiver gets a message once the pipe closes.
#[cfg(unix)]
fn drain_capped(
    mut pipe: impl std::io::Read + Send + 'static,
) -> (
    std::sync::Arc<std::sync::Mutex<Captured>>,
    std::sync::mpsc::Receiver<()>,
) {
    let captured = std::sync::Arc::new(std::sync::Mutex::new(Captured::default()));
    let (done, drained) = std::sync::mpsc::channel();
    let sink = captured.clone();
    std::thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        while let Ok(read @ 1..) = pipe.read(&mut chunk) {
            let mut captured = sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let room = CAPTURE_LIMIT.saturating_sub(captured.kept.len()).min(read);
            captured.kept.extend_from_slice(&chunk[..room]);
            captured.dropped += (read - room) as u64;
        }
        let _ = done.send(());
    });
    (captured, drained)
}

/// The output kept so far, without waiting: a drain that holds the buffer at this instant (it
/// does only to append one chunk) is reported, not waited for.
#[cfg(unix)]
fn snapshot(captured: &std::sync::Mutex<Captured>) -> String {
    let captured = match captured.try_lock() {
        Ok(captured) => captured,
        Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            return "[output unavailable: its drain was busy]".to_string();
        }
    };
    let mut text = String::from_utf8_lossy(&captured.kept).into_owned();
    if captured.dropped > 0 {
        text.push_str(&format!("\n[... {} more bytes not kept]", captured.dropped));
    }
    text
}

/// Runs `command` (a child test process for `fixture`) to completion. Diagnostic deadlines far
/// above what a loaded machine needs turn a hung child, a failed kill or a pipe a descendant keeps
/// open into a failure that reports what the child printed, never a hung guard. The output kept
/// is capped, and read without waiting on its drains.
#[cfg(unix)]
fn run_with_deadline(
    mut command: std::process::Command,
    fixture: &str,
) -> (std::process::ExitStatus, String, String) {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    const WATCHDOG: Duration = Duration::from_secs(300);
    const AFTER_EXIT: Duration = Duration::from_secs(30);
    let mut child = command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let (stdout, stdout_drained) = drain_capped(child.stdout.take().unwrap());
    let (stderr, stderr_drained) = drain_capped(child.stderr.take().unwrap());
    let poll = |child: &mut std::process::Child, until: Instant| loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(Some(status)),
            Ok(None) if Instant::now() >= until => break Ok(None),
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(error) => break Err(error),
        }
    };
    let mut problem = None;
    let status = match poll(&mut child, Instant::now() + WATCHDOG) {
        Ok(Some(status)) => Some(status),
        Ok(None) => {
            problem = Some(match child.kill() {
                Ok(()) => format!("did not finish within {WATCHDOG:?} and was killed"),
                Err(error) => format!("did not finish within {WATCHDOG:?}; killing it failed: {error}"),
            });
            // Reap it without waiting on a kill that did not take.
            if let Ok(None) | Err(_) = poll(&mut child, Instant::now() + AFTER_EXIT) {
                problem = problem.map(|problem| format!("{problem}; it was not reaped"));
            }
            None
        }
        Err(error) => {
            problem = Some(format!("could not be waited for: {error}"));
            None
        }
    };
    // A descendant can keep a pipe open after the child is gone: wait for the drains only so long.
    let drained_by = Instant::now() + AFTER_EXIT;
    let drained = |done: &mpsc::Receiver<()>| {
        done.recv_timeout(drained_by.saturating_duration_since(Instant::now()))
            .is_ok()
    };
    if !(drained(&stdout_drained) & drained(&stderr_drained)) && problem.is_none() {
        problem = Some(format!(
            "exited, but its output stayed open {AFTER_EXIT:?} longer (a descendant holds it)"
        ));
    }
    let (stdout, stderr) = (snapshot(&stdout), snapshot(&stderr));
    match (status, problem) {
        (Some(status), None) => (status, stdout, stderr),
        (_, problem) => panic!(
            "watchdog: {fixture} {}: {stdout}{stderr}",
            problem.unwrap_or_default()
        ),
    }
}

/// The guard keeps draining a noisy child but keeps only [`CAPTURE_LIMIT`] bytes, and says so.
#[cfg(unix)]
#[test]
fn guard_drains_everything_but_keeps_capped_output() {
    use std::io::Read;
    let (captured, drained) = drain_capped(std::io::repeat(b'x').take(CAPTURE_LIMIT as u64 * 4));
    drained
        .recv_timeout(std::time::Duration::from_secs(120))
        .expect("watchdog: the drain did not reach the end of its pipe within 120s");
    let text = snapshot(&captured);
    assert_eq!(
        text.len() - text.trim_start_matches('x').len(),
        CAPTURE_LIMIT
    );
    assert!(
        text.ends_with(&format!("[... {} more bytes not kept]", CAPTURE_LIMIT * 3)),
        "{}",
        &text[CAPTURE_LIMIT..]
    );
}

/// The diagnostic snapshot does not wait for a drain that holds its buffer.
#[cfg(unix)]
#[test]
fn guard_snapshot_does_not_wait_for_a_busy_drain() {
    let captured = std::sync::Mutex::new(Captured::default());
    let _busy = captured.lock().unwrap();
    assert_eq!(
        snapshot(&captured),
        "[output unavailable: its drain was busy]"
    );
}

/// Runs each fixture in a fresh child test process whose HOME is an empty directory: nothing may
/// appear there. One process per fixture, so no fixture runs with test state (such as an activated
/// test mode) that another fixture set up first.
#[cfg(unix)]
#[test]
fn fixtures_leave_an_empty_home_untouched() {
    const FIXTURES: [&str; 3] = [
        "home_isolation_tests::exec_output_spills_into_the_test_context_cache",
        "home_isolation_tests::automation_runtime_stays_under_the_test_process_root",
        // Opens a durable store directly, without a test context.
        "scheduler::tests::durable_store_open_signals_automation_change_only_for_a_legacy_import",
    ];
    let real_home = home::home_dir().expect("the test runner has a home directory");
    for fixture in FIXTURES {
        let home = tempfile::tempdir().unwrap();
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", fixture, "--test-threads=1"])
            .env("HOME", home.path());
        for var in ["XDG_CACHE_HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME"] {
            command.env_remove(var);
        }
        // Toolchain proxies keep using the installed toolchain instead of installing one into HOME.
        for (var, default) in [("RUSTUP_HOME", ".rustup"), ("CARGO_HOME", ".cargo")] {
            let value = std::env::var_os(var).unwrap_or_else(|| real_home.join(default).into());
            command.env(var, value);
        }
        let (status, stdout, stderr) = run_with_deadline(command, fixture);
        assert!(status.success(), "{fixture}: {stdout}{stderr}");
        assert!(stdout.contains("1 passed"), "{fixture} did not run: {stdout}");
        let written = entries_under(home.path());
        assert!(written.is_empty(), "{fixture} wrote into HOME: {written:?}");
    }
}
