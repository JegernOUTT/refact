use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use tracing_subscriber::filter::EnvFilter;
use tracing_subscriber::prelude::__tracing_subscriber_SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::Layer;

pub mod auth;
pub mod buddy_reconciliation;
pub mod buddy_wake;
pub mod chat_client;
pub mod cli;
pub mod client;
pub mod config;
pub mod console;
pub mod cron_clock;
pub mod doctor;
pub(crate) mod event_bus;
pub mod events;
pub mod fs_browse;
pub mod hooks;
pub mod idle;
pub mod lock;
pub mod mdns;
pub mod paths;
pub mod ports;
pub mod projects;
pub mod proxy;
pub mod resources;
pub mod run_cmd;
pub mod runtime_coordinator;
pub mod server;
pub mod state;
pub mod supervisor;
#[cfg(test)]
mod test_support;
pub(crate) mod update_preview;
mod engine_update;
pub mod web;

#[cfg(not(test))]
const DAEMON_SHUTDOWN_DRAIN: Duration = Duration::from_secs(10);
#[cfg(test)]
const DAEMON_SHUTDOWN_DRAIN: Duration = Duration::from_millis(500);
#[cfg(not(test))]
const DAEMON_PROXY_DRAIN: Duration = Duration::from_secs(2);
#[cfg(test)]
const DAEMON_PROXY_DRAIN: Duration = Duration::from_millis(100);
#[cfg(not(test))]
const DAEMON_TAKEOVER_LOCK_WAIT: Duration = Duration::from_secs(25);
#[cfg(test)]
const DAEMON_TAKEOVER_LOCK_WAIT: Duration = Duration::from_secs(2);
const DEFAULT_LOG_FILTER_LEVEL: &str = "info";
const NOISY_LOG_TARGETS: &[&str] = &[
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
const LOG_FILE_MAX_BYTES: u64 = 64 * 1024 * 1024;
const LOG_DIR_MAX_BYTES: u64 = 300 * 1024 * 1024;
const LOG_RETENTION_SECS: u64 = 14 * 24 * 60 * 60;
const ROTATED_LOG_FILES_TO_KEEP: usize = 3;

#[derive(Debug, Clone)]
pub(crate) struct RuntimePaths {
    lock_path: PathBuf,
    daemon_json_path: PathBuf,
    events_jsonl_path: PathBuf,
    daemon_log_path: PathBuf,
    projects_json_path: PathBuf,
    daemon_dir_path: PathBuf,
}

impl RuntimePaths {
    fn default() -> Self {
        Self {
            lock_path: paths::lock_path(),
            daemon_json_path: paths::daemon_json_path(),
            events_jsonl_path: paths::events_jsonl_path(),
            daemon_log_path: paths::daemon_log_path(),
            projects_json_path: paths::projects_json_path(),
            daemon_dir_path: paths::daemon_dir(),
        }
    }

    #[cfg(test)]
    pub(crate) fn in_dir(path: &Path) -> Self {
        Self {
            lock_path: path.join("daemon.lock"),
            daemon_json_path: path.join("daemon.json"),
            events_jsonl_path: path.join("events.jsonl"),
            daemon_log_path: path.join("logs").join("daemon.log"),
            projects_json_path: path.join("projects.json"),
            daemon_dir_path: path.to_path_buf(),
        }
    }
}

pub async fn run_daemon(foreground: bool, port: Option<u16>) {
    let mut config = match config::load().await {
        Ok(config) => config,
        Err(error) => {
            eprintln!("failed to load daemon config: {error}");
            std::process::exit(1);
        }
    };
    let env_port = std::env::var(config::DAEMON_PORT_ENV).ok();
    match config::resolve_port_override(port, env_port.as_deref()) {
        Ok(Some(value)) => config.port = value,
        Ok(None) => {}
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(1);
        }
    }
    if let Some(value) = port {
        // Export the CLI override so daemon self-relaunches (settings change,
        // self-update, restart) inherit the same port.
        std::env::set_var(config::DAEMON_PORT_ENV, value.to_string());
    }
    let code = run_daemon_entry_with_paths(config, RuntimePaths::default(), foreground, true).await;
    if code != 0 {
        std::process::exit(code);
    }
}

pub(crate) async fn run_daemon_entry_with_paths(
    config: config::DaemonConfig,
    paths: RuntimePaths,
    foreground: bool,
    install_signal_handlers: bool,
) -> i32 {
    let _log_guard = setup_logging(&paths.daemon_log_path);
    let mut lock_file = match lock::open_lock(&paths.lock_path) {
        Ok(lock_file) => lock_file,
        Err(error) => {
            eprintln!(
                "failed to open daemon lock {}: {error}",
                paths.lock_path.display()
            );
            return 1;
        }
    };
    let relaunch_wait = std::env::var("REFACT_DAEMON_RELAUNCH")
        .map(|value| value == "1")
        .unwrap_or(false);
    let lock_deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let mut takeover: Option<(std::time::Instant, state::DaemonInfo)> = None;
    let _lock_guard = loop {
        match lock::try_lock(&mut lock_file) {
            Ok(guard) => break guard,
            Err(error) if lock::is_already_locked(&error) => {
                let now = std::time::Instant::now();
                if relaunch_wait && now < lock_deadline {
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                    continue;
                }
                if let Some((deadline, retired)) = &takeover {
                    if client::superseded_by_current_daemon(
                        &paths.daemon_json_path,
                        retired,
                        crate::version::VERSION,
                    )
                    .await
                    {
                        print_already_running(&paths.daemon_json_path).await;
                        return 0;
                    }
                    if now < *deadline {
                        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                        continue;
                    }
                    eprintln!(
                        "the older daemon did not release {} in time",
                        paths.lock_path.display()
                    );
                    return 1;
                }
                match client::retire_older_daemon(&paths.daemon_json_path, crate::version::VERSION)
                    .await
                {
                    Ok(Some(retired)) => {
                        println!(
                            "replacing older daemon {} (pid {}, port {})",
                            retired.version, retired.pid, retired.port
                        );
                        takeover =
                            Some((std::time::Instant::now() + DAEMON_TAKEOVER_LOCK_WAIT, retired));
                        continue;
                    }
                    Ok(None) => {}
                    Err(error) => eprintln!("could not replace the running daemon: {error}"),
                }
                print_already_running(&paths.daemon_json_path).await;
                return 0;
            }
            Err(error) => {
                eprintln!(
                    "failed to lock daemon {}: {error}",
                    paths.lock_path.display()
                );
                return 1;
            }
        }
    };

    let listener = match server::bind_listener(&config) {
        Ok(listener) => listener,
        Err(error) => {
            tracing::error!("{error}");
            eprintln!("{error}");
            return 1;
        }
    };
    let actual_addr = match listener.local_addr() {
        Ok(addr) => addr,
        Err(error) => {
            eprintln!("failed to read daemon listener address: {error}");
            return 1;
        }
    };

    let auth_token = if config.auth.enabled {
        Some(auth::resolve_token(config.auth.token.as_deref()))
    } else {
        None
    };

    let events = events::EventBus::new(paths.events_jsonl_path.clone());
    let state = state::DaemonState::new_with_daemon_dir(
        config.clone(),
        events,
        auth_token,
        paths.daemon_dir_path.clone(),
        actual_addr.port(),
    );
    state.supervisor.set_daemon_bind(actual_addr.ip().to_string());
    state.load_projects(paths.projects_json_path.clone()).await;
    let mut shutdown_rx = state.shutdown_receiver();
    let server = match server::prepare(listener, state.clone(), actual_addr.port()) {
        Ok(server) => server,
        Err(error) => {
            eprintln!("{error}");
            return 1;
        }
    };
    let mut server_task = tokio::spawn(server);
    let mdns_advertisement = mdns::MdnsAdvertisement::start(&config, actual_addr.ip(), actual_addr.port());
    let mut info = state.daemon_info(actual_addr.port(), actual_addr.ip().to_string());
    if mdns_advertisement.is_none() { info.urls.mdns.clear(); }
    if let Err(error) = state::write_daemon_info_atomic(&paths.daemon_json_path, &info).await {
        eprintln!("{error}");
        state.request_shutdown("daemon discovery write failed".to_string());
        let _ = server_task.await;
        return 1;
    }
    tracing::info!("daemon listening on {}", actual_addr);
    if foreground {
        eprintln!("refact daemon listening on {}", actual_addr);
    }
    let signal_task = if install_signal_handlers {
        Some(tokio::spawn(forward_signals(state.clone())))
    } else {
        None
    };
    let _ = state
        .events
        .emit(
            "daemon_started",
            None,
            serde_json::json!({"port": actual_addr.port()}),
        )
        .await;

    let cron_clock_task = cron_clock::spawn(state.clone());
    let idle_task = idle::spawn(state.clone());
    let mut workers_stopped = false;
    let mut exit_code = 0;
    let mut stopped_payload = serde_json::json!({});
    let mut failed_payload = None;

    tokio::select! {
        shutdown = shutdown_rx.recv() => {
            let reason = shutdown.unwrap_or_else(|_| "shutdown".to_string());
            let drain_timeout_ms = DAEMON_SHUTDOWN_DRAIN.as_millis() as u64;
            let _ = state
                .events
                .emit(
                    "daemon_draining",
                    None,
                    serde_json::json!({"reason": reason.clone(), "drain_timeout_ms": drain_timeout_ms}),
                )
                .await;
            drain_proxy_streams(&state, DAEMON_PROXY_DRAIN).await;
            state.supervisor.stop_all().await;
            workers_stopped = true;
            match tokio::time::timeout(DAEMON_SHUTDOWN_DRAIN, &mut server_task).await {
                Ok(joined) => match joined {
                    Ok(Ok(())) => {
                        stopped_payload = serde_json::json!({"reason": reason.clone()});
                    }
                    Ok(Err(error)) => {
                        tracing::error!("{error}");
                        exit_code = 1;
                        failed_payload = Some(serde_json::json!({"reason": reason.clone(), "error": error}));
                    }
                    Err(error) => {
                        tracing::error!("daemon server task failed: {error}");
                        exit_code = 1;
                        failed_payload = Some(serde_json::json!({"reason": reason.clone(), "error": error.to_string()}));
                    }
                },
                Err(_) => {
                    server_task.abort();
                    let _ = server_task.await;
                    let _ = state
                        .events
                        .emit(
                            "daemon_shutdown_forced",
                            None,
                            serde_json::json!({
                                "reason": reason.clone(),
                                "drain_timeout_ms": drain_timeout_ms,
                            }),
                        )
                        .await;
                    stopped_payload = serde_json::json!({
                        "reason": reason.clone(),
                        "forced": true,
                        "drain_timeout_ms": drain_timeout_ms,
                    });
                }
            }
        }
        joined = &mut server_task => {
            match joined {
                Ok(Ok(())) if state.is_shutting_down() => {
                    stopped_payload = serde_json::json!({"reason": "shutdown"});
                }
                Ok(Ok(())) => {
                    exit_code = 1;
                    failed_payload = Some(serde_json::json!({
                        "error": "daemon server exited unexpectedly",
                    }));
                    state.request_shutdown("server_exit".to_string());
                }
                Ok(Err(error)) => {
                    tracing::error!("{error}");
                    exit_code = 1;
                    failed_payload = Some(serde_json::json!({"error": error}));
                    state.request_shutdown("server_error".to_string());
                }
                Err(error) => {
                    tracing::error!("daemon server task failed: {error}");
                    exit_code = 1;
                    failed_payload = Some(serde_json::json!({"error": error.to_string()}));
                    state.request_shutdown("server_task_failed".to_string());
                }
            }
        }
    }

    if let Some(mdns) = mdns_advertisement {
        mdns.stop();
    }

    if let Some(signal_task) = signal_task {
        signal_task.abort();
    }
    cron_clock_task.abort();
    idle_task.abort();
    if let Some(update_task) = state.update_task.lock().await.take() {
        update_task.abort();
        let _ = update_task.await;
    }
    if !workers_stopped {
        state.supervisor.stop_all().await;
    }
    if let Some(payload) = failed_payload {
        let _ = state.events.emit("daemon_failed", None, payload).await;
    } else {
        let _ = state
            .events
            .emit("daemon_stopped", None, stopped_payload)
            .await;
    }
    if let Err(error) = state::remove_daemon_info(&paths.daemon_json_path).await {
        tracing::warn!("{error}");
    }
    exit_code
}

fn setup_logging(path: &Path) -> tracing_appender::non_blocking::WorkerGuard {
    let (writer, guard) = non_blocking_bounded_log_writer_with_prune(path, true);
    let layer = tracing_subscriber::fmt::layer()
        .with_writer(writer)
        .with_ansi(false)
        .with_filter(log_env_filter());
    let _ = tracing_subscriber::registry().with(layer).try_init();
    guard
}

pub(crate) fn default_log_filter_directives() -> String {
    log_filter_directives(DEFAULT_LOG_FILTER_LEVEL)
}

fn log_filter_directives(default_level: &str) -> String {
    std::iter::once(default_level.to_string())
        .chain(
            NOISY_LOG_TARGETS
                .iter()
                .map(|target| format!("{target}=warn")),
        )
        .collect::<Vec<_>>()
        .join(",")
}

pub(crate) fn rust_log_is_set() -> bool {
    std::env::var_os("RUST_LOG").is_some_and(|value| !value.is_empty())
}

pub(crate) fn log_env_filter() -> EnvFilter {
    log_env_filter_with_default_level(DEFAULT_LOG_FILTER_LEVEL)
}

pub(crate) fn log_env_filter_with_default_level(default_level: &str) -> EnvFilter {
    let directives = std::env::var("RUST_LOG")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| log_filter_directives(default_level));
    EnvFilter::new(directives)
}

pub(crate) fn non_blocking_bounded_log_writer(
    path: &Path,
) -> (
    tracing_appender::non_blocking::NonBlocking,
    tracing_appender::non_blocking::WorkerGuard,
) {
    non_blocking_bounded_log_writer_with_prune(path, false)
}

fn non_blocking_bounded_log_writer_with_prune(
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

struct BoundedLogWriter {
    path: PathBuf,
    file: Option<File>,
    bytes_written: u64,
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

fn open_log_file(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    OpenOptions::new().create(true).append(true).open(path)
}

fn rotate_log_file_if_oversized(path: &Path, max_bytes: u64) -> io::Result<()> {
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

fn rotate_log_file_sequence(path: &Path, backups: usize) -> io::Result<()> {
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

fn numbered_log_path(path: &Path, index: usize) -> PathBuf {
    let mut file_name = path.file_name().unwrap_or_default().to_os_string();
    file_name.push(format!(".{index}"));
    path.with_file_name(file_name)
}

fn rename_log_file_if_exists(from: &Path, to: &Path) -> io::Result<()> {
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn prune_log_dir(logs_dir: &Path, active_path: &Path) -> io::Result<()> {
    prune_log_dir_with_limits(
        logs_dir,
        active_path,
        Duration::from_secs(LOG_RETENTION_SECS),
        LOG_DIR_MAX_BYTES,
        ROTATED_LOG_FILES_TO_KEEP,
    )
}

fn prune_log_dir_with_limits(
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
struct LogCandidate {
    path: PathBuf,
    file_name: String,
    len: u64,
    modified: SystemTime,
}

fn collect_log_candidates(logs_dir: &Path, active_path: &Path) -> io::Result<Vec<LogCandidate>> {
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

fn is_daemon_or_worker_log_name(name: &str) -> bool {
    name == "daemon.log"
        || is_daemon_rotation_log_name(name)
        || (name.starts_with("worker-") && (name.ends_with(".log") || name.contains(".log.")))
        || paths::is_project_worker_log_name(name)
}

fn is_daemon_rotation_log_name(name: &str) -> bool {
    name.starts_with("daemon.log.")
}

fn is_unittest_worker_log_name(name: &str) -> bool {
    name.starts_with("worker-unittest-") && (name.ends_with(".log") || name.contains(".log."))
}

fn remove_log_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

async fn print_already_running(path: &Path) {
    match state::read_daemon_info(path).await {
        Ok(Some(info)) => println!(
            "daemon already running (pid {}, port {})",
            info.pid, info.port
        ),
        _ => println!("daemon already running"),
    }
}

async fn drain_proxy_streams(state: &state::DaemonState, timeout: Duration) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if state
            .proxy_activity
            .read()
            .values()
            .all(|activity| activity.live_proxy_streams == 0)
        {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn forward_signals(state: Arc<state::DaemonState>) {
    wait_for_signal().await;
    state.request_shutdown("signal".to_string());
    wait_for_signal().await;
    let _ = state
        .events
        .emit(
            "daemon_shutdown_escalated",
            None,
            serde_json::json!({"reason": "second_signal"}),
        )
        .await;
    std::process::exit(130);
}

async fn wait_for_signal() {
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = wait_for_sigterm() => {}
    }
}

#[cfg(unix)]
async fn wait_for_sigterm() {
    if let Ok(mut sigterm) =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        let _ = sigterm.recv().await;
    }
}

#[cfg(not(unix))]
async fn wait_for_sigterm() {
    std::future::pending::<()>().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::{Arc, Mutex};
    use tracing_subscriber::fmt::MakeWriter;

    #[derive(Clone)]
    struct SharedWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'a> MakeWriter<'a> for SharedWriter {
        type Writer = SharedWriter;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    struct RustLogGuard(Option<String>);

    impl RustLogGuard {
        fn set(value: &str) -> Self {
            let previous = std::env::var("RUST_LOG").ok();
            std::env::set_var("RUST_LOG", value);
            Self(previous)
        }
    }

    impl Drop for RustLogGuard {
        fn drop(&mut self) {
            match self.0.take() {
                Some(value) => std::env::set_var("RUST_LOG", value),
                None => std::env::remove_var("RUST_LOG"),
            }
        }
    }

    fn write_log(path: &Path, size: usize, age_secs: u64) {
        fs::write(path, vec![b'x'; size]).unwrap();
        let mtime =
            filetime::FileTime::from_system_time(SystemTime::now() - Duration::from_secs(age_secs));
        filetime::set_file_mtime(path, mtime).unwrap();
    }

    async fn wait_for_info(path: &Path) -> state::DaemonInfo {
        for _ in 0..100 {
            if let Some(info) = state::read_daemon_info(path).await.unwrap() {
                return info;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("daemon info not written");
    }

    #[test]
    fn oversized_log_file_rotates_before_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.log");
        fs::write(&path, b"large").unwrap();
        fs::write(numbered_log_path(&path, 1), b"previous").unwrap();

        rotate_log_file_if_oversized(&path, 3).unwrap();

        assert!(!path.exists());
        assert_eq!(fs::read(numbered_log_path(&path, 1)).unwrap(), b"large");
        assert_eq!(fs::read(numbered_log_path(&path, 2)).unwrap(), b"previous");
    }

    #[cfg(unix)]
    #[test]
    fn oversized_log_rotation_preserves_native_basename() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(OsStr::from_bytes(b"worker-\xff.log"));
        let first = dir.path().join(OsStr::from_bytes(b"worker-\xff.log.1"));
        let second = dir.path().join(OsStr::from_bytes(b"worker-\xff.log.2"));
        fs::write(&path, b"large").unwrap();
        fs::write(&first, b"previous").unwrap();

        rotate_log_file_if_oversized(&path, 3).unwrap();

        assert!(!path.exists());
        assert_eq!(fs::read(first).unwrap(), b"large");
        assert_eq!(fs::read(second).unwrap(), b"previous");
    }

    #[test]
    fn log_prune_deletes_old_unittest_and_budget_excess_without_active() {
        let dir = tempfile::tempdir().unwrap();
        let active = dir.path().join("daemon.log");
        write_log(&active, 100, 1);
        write_log(&dir.path().join("daemon.log.1"), 1, 3);
        write_log(&dir.path().join("daemon.log.2"), 1, 4);
        write_log(&dir.path().join("daemon.log.3"), 1, 5);
        write_log(&dir.path().join("worker-unittest-card.log"), 10, 1);
        write_log(&dir.path().join("worker-stale.log"), 10, 120);
        write_log(&dir.path().join("worker-budget-old.log"), 40, 20);
        let owned = paths::project_worker_log_path(dir.path(), "id", dir.path());
        let owned = dir.path().join(owned.file_name().unwrap());
        let owned_rotation = numbered_log_path(&owned, 1);
        write_log(&owned, 40, 10);
        write_log(&owned_rotation, 10, 120);
        write_log(&dir.path().join("unrelated.txt"), 10, 120);

        prune_log_dir_with_limits(dir.path(), &active, Duration::from_secs(60), 155, 2).unwrap();

        assert!(active.exists());
        assert!(dir.path().join("daemon.log.1").exists());
        assert!(dir.path().join("daemon.log.2").exists());
        assert!(!dir.path().join("daemon.log.3").exists());
        assert!(!dir.path().join("worker-unittest-card.log").exists());
        assert!(!dir.path().join("worker-stale.log").exists());
        assert!(!dir.path().join("worker-budget-old.log").exists());
        assert!(owned.exists());
        assert!(!owned_rotation.exists());
        assert!(dir.path().join("unrelated.txt").exists());
    }

    #[tokio::test]
    async fn daemon_lifecycle_status_shutdown_removes_daemon_json() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::in_dir(dir.path());
        let config = config::DaemonConfig {
            bind: "127.0.0.1".to_string(),
            port: 0,
            ..config::DaemonConfig::default()
        };
        let task_paths = paths.clone();
        let task = tokio::spawn(async move {
            run_daemon_entry_with_paths(config, task_paths, false, false).await
        });
        let info = wait_for_info(&paths.daemon_json_path).await;
        let client = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{}/daemon/v1/event-bus", info.port);
        let hello = chat_client::bus_hello(&client, &url, info.auth_token.as_deref()).await.unwrap();
        assert!(matches!(hello.identity, refact_runtime_api::event_bus::Identity::Daemon { project_id: None, .. }));
        let response = client
            .post(format!("http://127.0.0.1:{}/daemon/v1/shutdown", info.port))
            .json(&serde_json::json!({"reason": "test"}))
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success());
        assert_eq!(task.await.unwrap(), 0);
        assert!(!paths.daemon_json_path.exists());
    }

    #[tokio::test(start_paused = true)]
    async fn drain_proxy_streams_returns_after_timeout_with_live_stream() {
        let dir = tempfile::tempdir().unwrap();
        let state = state::DaemonState::new(
            config::DaemonConfig::default(),
            events::EventBus::new(dir.path().join("events.jsonl")),
            None,
        );
        state.increment_live_proxy_stream("project").await;
        let start = tokio::time::Instant::now();

        drain_proxy_streams(&state, Duration::from_secs(1)).await;

        assert!(tokio::time::Instant::now().duration_since(start) >= Duration::from_secs(1));
        assert_eq!(state.proxy_activity("project").await.live_proxy_streams, 1);
    }

    struct HeldLock {
        release: Option<std::sync::mpsc::Sender<()>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl HeldLock {
        fn hold(path: &Path) -> Self {
            let (locked_tx, locked_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let path = path.to_path_buf();
            let thread = std::thread::spawn(move || {
                let mut file = lock::open_lock(&path).unwrap();
                let guard = lock::try_lock(&mut file).unwrap();
                locked_tx.send(()).unwrap();
                let _ = release_rx.recv();
                drop(guard);
            });
            locked_rx.recv().unwrap();
            Self {
                release: Some(release_tx),
                thread: Some(thread),
            }
        }
    }

    impl Drop for HeldLock {
        fn drop(&mut self) {
            drop(self.release.take());
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    #[derive(Clone)]
    struct OlderDaemon {
        status_pid: u32,
        status_version: &'static str,
        daemon_json: PathBuf,
        lock: Arc<Mutex<Option<HeldLock>>>,
        shutdowns: Arc<Mutex<Vec<(Option<String>, serde_json::Value)>>>,
        requests: Arc<std::sync::atomic::AtomicUsize>,
        bus_status: axum::http::StatusCode,
        successor: Arc<Mutex<Option<serde_json::Value>>>,
        release_delay: Duration,
    }

    impl OlderDaemon {
        fn new(paths: &RuntimePaths, status_pid: u32, status_version: &'static str) -> Self {
            Self {
                status_pid,
                status_version,
                daemon_json: paths.daemon_json_path.clone(),
                lock: Arc::new(Mutex::new(Some(HeldLock::hold(&paths.lock_path)))),
                shutdowns: Arc::new(Mutex::new(Vec::new())),
                requests: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                bus_status: axum::http::StatusCode::NOT_FOUND,
                successor: Arc::new(Mutex::new(None)),
                release_delay: Duration::ZERO,
            }
        }

        fn requests(&self) -> usize {
            self.requests.load(std::sync::atomic::Ordering::SeqCst)
        }

        async fn serve_pre_bus_api(&self) -> (u16, tokio::task::JoinHandle<()>) {
            use axum::extract::State;
            use axum::routing::{get, post};
            let app = axum::Router::new()
                .route(
                    "/daemon/v1/status",
                    get(|State(daemon): State<OlderDaemon>| async move {
                        daemon
                            .requests
                            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        axum::Json(serde_json::json!({
                            "pid": daemon.status_pid,
                            "version": daemon.status_version,
                        }))
                    }),
                )
                .route(
                    "/daemon/v1/shutdown",
                    post(
                        |State(daemon): State<OlderDaemon>,
                         headers: axum::http::HeaderMap,
                         axum::Json(body): axum::Json<serde_json::Value>| async move {
                            daemon
                                .requests
                                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            let auth = headers
                                .get(axum::http::header::AUTHORIZATION)
                                .and_then(|value| value.to_str().ok())
                                .map(str::to_owned);
                            daemon.shutdowns.lock().unwrap().push((auth, body));
                            let successor = daemon.successor.lock().unwrap().take();
                            if let Some(successor) = successor {
                                std::fs::write(
                                    &daemon.daemon_json,
                                    serde_json::to_vec(&successor).unwrap(),
                                )
                                .unwrap();
                            } else if daemon.release_delay.is_zero() {
                                let _ = std::fs::remove_file(&daemon.daemon_json);
                                let held = daemon.lock.lock().unwrap().take();
                                tokio::task::spawn_blocking(move || drop(held))
                                    .await
                                    .unwrap();
                            } else {
                                let held = daemon.lock.lock().unwrap().take();
                                let daemon_json = daemon.daemon_json.clone();
                                let delay = daemon.release_delay;
                                tokio::spawn(async move {
                                    tokio::time::sleep(delay).await;
                                    let _ = std::fs::remove_file(&daemon_json);
                                    tokio::task::spawn_blocking(move || drop(held))
                                        .await
                                        .unwrap();
                                });
                            }
                            axum::Json(serde_json::json!({"ok": true}))
                        },
                    ),
                )
                .route(
                    "/daemon/v1/event-bus",
                    get(|State(daemon): State<OlderDaemon>| async move {
                        daemon
                            .requests
                            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        daemon.bus_status
                    }),
                )
                .fallback(|State(daemon): State<OlderDaemon>| async move {
                    daemon
                        .requests
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    axum::http::StatusCode::NOT_FOUND
                })
                .with_state(self.clone());
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = axum::Server::from_tcp(listener)
                .unwrap()
                .serve(app.into_make_service());
            (
                port,
                tokio::spawn(async move {
                    server.await.unwrap();
                }),
            )
        }
    }

    fn write_pre_bus_daemon_json(path: &Path, pid: u32, port: u16, version: &str) {
        let info = serde_json::json!({
            "pid": pid,
            "port": port,
            "bind": "127.0.0.1",
            "version": version,
            "executable_sha256": null,
            "auth_token": "older-daemon-token",
            "started_at_ms": 1,
            "hostname_local": "older.local",
            "urls": {
                "loopback": format!("http://127.0.0.1:{port}/"),
                "mdns": format!("http://older.local:{port}/"),
            },
        });
        fs::write(path, serde_json::to_vec(&info).unwrap()).unwrap();
    }

    fn loopback_config() -> config::DaemonConfig {
        config::DaemonConfig {
            bind: "127.0.0.1".to_string(),
            port: 0,
            ..config::DaemonConfig::default()
        }
    }

    #[tokio::test]
    async fn a_newer_daemon_retires_an_older_pre_bus_daemon_and_takes_its_place() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::in_dir(dir.path());
        let older = OlderDaemon::new(&paths, 4242, "0.0.1");
        let (older_port, older_task) = older.serve_pre_bus_api().await;
        write_pre_bus_daemon_json(&paths.daemon_json_path, 4242, older_port, "0.0.1");

        let task_paths = paths.clone();
        let task = tokio::spawn(async move {
            run_daemon_entry_with_paths(loopback_config(), task_paths, false, false).await
        });
        let info = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(Some(info)) = state::read_daemon_info(&paths.daemon_json_path).await {
                    if info.version == crate::version::VERSION {
                        return info;
                    }
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the newer daemon did not take over");

        let shutdowns = older.shutdowns.lock().unwrap().clone();
        assert_eq!(
            shutdowns,
            vec![(
                Some("Bearer older-daemon-token".to_string()),
                serde_json::json!({"reason": "upgrade", "only_if_older_than": crate::version::VERSION})
            )]
        );
        assert_eq!(info.pid, std::process::id());
        assert_ne!(info.port, older_port);
        let client = reqwest::Client::new();
        let hello = chat_client::bus_hello(
            &client,
            &format!("http://127.0.0.1:{}/daemon/v1/event-bus", info.port),
            info.auth_token.as_deref(),
        )
        .await
        .unwrap();
        assert!(matches!(
            hello.identity,
            refact_runtime_api::event_bus::Identity::Daemon {
                project_id: None,
                ..
            }
        ));
        let response = client
            .post(format!("http://127.0.0.1:{}/daemon/v1/shutdown", info.port))
            .json(&serde_json::json!({"reason": "test"}))
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success());
        assert_eq!(task.await.unwrap(), 0);
        older_task.abort();
    }

    #[tokio::test]
    async fn a_daemon_never_replaces_an_equal_or_newer_running_daemon() {
        for running_version in ["999.0.0", crate::version::VERSION] {
            let dir = tempfile::tempdir().unwrap();
            let paths = RuntimePaths::in_dir(dir.path());
            let running = OlderDaemon::new(&paths, 4242, "unused");
            let (port, server) = running.serve_pre_bus_api().await;
            write_pre_bus_daemon_json(&paths.daemon_json_path, 4242, port, running_version);

            let code = tokio::time::timeout(
                Duration::from_secs(10),
                run_daemon_entry_with_paths(loopback_config(), paths.clone(), false, false),
            )
            .await
            .unwrap();

            assert_eq!(code, 0, "{running_version}");
            assert_eq!(running.requests(), 0, "{running_version}");
            assert!(running.shutdowns.lock().unwrap().is_empty());
            assert!(paths.daemon_json_path.exists());
            server.abort();
        }
    }

    #[tokio::test]
    async fn a_daemon_does_not_shut_down_a_process_that_is_not_the_recorded_older_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::in_dir(dir.path());
        let other = OlderDaemon::new(&paths, 9999, "0.0.1");
        let (port, server) = other.serve_pre_bus_api().await;
        write_pre_bus_daemon_json(&paths.daemon_json_path, 4242, port, "0.0.1");

        let code = tokio::time::timeout(
            Duration::from_secs(10),
            run_daemon_entry_with_paths(loopback_config(), paths.clone(), false, false),
        )
        .await
        .unwrap();

        assert_eq!(code, 0);
        assert!(other.requests() > 0);
        assert!(other.shutdowns.lock().unwrap().is_empty());
        assert!(paths.daemon_json_path.exists());
        server.abort();
    }

    #[tokio::test]
    async fn a_takeover_gives_up_when_the_older_daemon_keeps_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::in_dir(dir.path());
        let older = OlderDaemon::new(&paths, 4242, "0.0.1");
        let stuck = older.lock.lock().unwrap().take();
        let (port, server) = older.serve_pre_bus_api().await;
        write_pre_bus_daemon_json(&paths.daemon_json_path, 4242, port, "0.0.1");

        let code = tokio::time::timeout(
            DAEMON_TAKEOVER_LOCK_WAIT + Duration::from_secs(10),
            run_daemon_entry_with_paths(loopback_config(), paths.clone(), false, false),
        )
        .await
        .unwrap();

        assert_eq!(code, 1);
        assert_eq!(older.shutdowns.lock().unwrap().len(), 1);
        drop(stuck);
        server.abort();
    }

    #[tokio::test]
    async fn a_takeover_loser_reports_the_daemon_that_won() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::in_dir(dir.path());
        let older = OlderDaemon::new(&paths, 4242, "0.0.1");
        let (port, server) = older.serve_pre_bus_api().await;
        write_pre_bus_daemon_json(&paths.daemon_json_path, 4242, port, "0.0.1");
        *older.successor.lock().unwrap() = Some(serde_json::json!({
            "pid": 5151,
            "port": port,
            "bind": "127.0.0.1",
            "version": crate::version::VERSION,
            "executable_sha256": null,
            "auth_token": "winner-token",
            "launch_nonce": "winner",
            "started_at_ms": 2,
            "hostname_local": "winner.local",
            "urls": {"loopback": "", "mdns": ""},
        }));

        let started = std::time::Instant::now();
        let code = tokio::time::timeout(
            Duration::from_secs(10),
            run_daemon_entry_with_paths(loopback_config(), paths.clone(), false, false),
        )
        .await
        .unwrap();

        assert_eq!(code, 0);
        assert!(started.elapsed() < DAEMON_TAKEOVER_LOCK_WAIT);
        assert_eq!(older.shutdowns.lock().unwrap().len(), 1);
        let winner = state::read_daemon_info(&paths.daemon_json_path)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(winner.pid, 5151);
        drop(older.lock.lock().unwrap().take());
        server.abort();
    }

    #[tokio::test]
    async fn only_a_daemon_without_an_event_bus_is_treated_as_pre_bus() {
        for bus_status in [
            axum::http::StatusCode::UNAUTHORIZED,
            axum::http::StatusCode::OK,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let paths = RuntimePaths::in_dir(dir.path());
            let mut older = OlderDaemon::new(&paths, 4242, "0.0.1");
            older.bus_status = bus_status;
            let (port, server) = older.serve_pre_bus_api().await;
            write_pre_bus_daemon_json(&paths.daemon_json_path, 4242, port, "0.0.1");

            let code = tokio::time::timeout(
                Duration::from_secs(10),
                run_daemon_entry_with_paths(loopback_config(), paths.clone(), false, false),
            )
            .await
            .unwrap();

            assert_eq!(code, 0, "{bus_status}");
            assert!(older.shutdowns.lock().unwrap().is_empty(), "{bus_status}");
            server.abort();
        }
    }

    #[tokio::test]
    async fn a_current_daemon_refuses_a_guarded_shutdown_unless_it_is_older() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::in_dir(dir.path());
        let task_paths = paths.clone();
        let task = tokio::spawn(async move {
            run_daemon_entry_with_paths(loopback_config(), task_paths, false, false).await
        });
        let info = wait_for_info(&paths.daemon_json_path).await;
        let client = reqwest::Client::new();
        let shutdown = |only_if_older_than: &str| {
            client
                .post(format!("http://127.0.0.1:{}/daemon/v1/shutdown", info.port))
                .json(&serde_json::json!({"reason": "upgrade", "only_if_older_than": only_if_older_than}))
                .send()
        };
        for requester in ["0.0.1", crate::version::VERSION] {
            let refused = shutdown(requester).await.unwrap();
            assert_eq!(
                refused.status(),
                reqwest::StatusCode::CONFLICT,
                "{requester}"
            );
        }
        let hello = chat_client::bus_hello(
            &client,
            &format!("http://127.0.0.1:{}/daemon/v1/event-bus", info.port),
            info.auth_token.as_deref(),
        )
        .await;
        assert!(hello.is_ok());
        assert!(!task.is_finished());

        let accepted = shutdown("999.0.0").await.unwrap();
        assert!(accepted.status().is_success());
        assert_eq!(task.await.unwrap(), 0);
    }

    #[tokio::test]
    async fn a_takeover_waits_while_the_older_daemon_drains() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::in_dir(dir.path());
        let mut older = OlderDaemon::new(&paths, 4242, "0.0.1");
        older.release_delay = Duration::from_millis(600);
        let (port, server) = older.serve_pre_bus_api().await;
        write_pre_bus_daemon_json(&paths.daemon_json_path, 4242, port, "0.0.1");

        let task_paths = paths.clone();
        let task = tokio::spawn(async move {
            run_daemon_entry_with_paths(loopback_config(), task_paths, false, false).await
        });
        let info = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(Some(info)) = state::read_daemon_info(&paths.daemon_json_path).await {
                    if info.version == crate::version::VERSION {
                        return info;
                    }
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the newer daemon did not wait for the older one to drain");
        assert_eq!(older.shutdowns.lock().unwrap().len(), 1);
        assert_eq!(info.pid, std::process::id());
        let response = reqwest::Client::new()
            .post(format!("http://127.0.0.1:{}/daemon/v1/shutdown", info.port))
            .json(&serde_json::json!({"reason": "test"}))
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success());
        assert_eq!(task.await.unwrap(), 0);
        server.abort();
    }
}
