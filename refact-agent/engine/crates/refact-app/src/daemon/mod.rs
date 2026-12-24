use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tracing_subscriber::prelude::__tracing_subscriber_SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::Layer;

pub mod auth;
pub use refact_lsp::host::logging::*;
pub use refact_lsp::host::{lock, paths, resources};
pub mod buddy_reconciliation;
pub mod buddy_wake;
pub(crate) mod bus_client;
pub mod chat_client;
pub mod cli;
pub mod client;
pub mod config;
pub mod console;
pub mod cron_clock;
pub mod doctor;
mod engine_update;
pub(crate) mod event_bus;
pub mod events;
pub mod fs_browse;
pub mod hooks;
pub mod idle;
pub mod mdns;
mod multiuser;
mod network;
pub mod ports;
pub mod projects;
pub mod proxy;
pub mod run_cmd;
pub mod runtime_coordinator;
pub mod server;
pub mod state;
pub mod supervisor;
#[cfg(test)]
mod test_support;
#[cfg(test)]
pub(crate) use test_support::refused_loopback_port;
pub(crate) mod update_preview;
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

#[derive(Debug, Clone)]
pub(crate) struct RuntimePaths {
    lock_path: PathBuf,
    daemon_json_path: PathBuf,
    events_jsonl_path: PathBuf,
    daemon_log_path: PathBuf,
    projects_json_path: PathBuf,
    daemon_dir_path: PathBuf,
    accounts_path: PathBuf,
}

impl RuntimePaths {
    fn resolve() -> std::io::Result<Self> {
        Ok(Self {
            lock_path: paths::lock_path(),
            daemon_json_path: paths::daemon_json_path(),
            events_jsonl_path: paths::events_jsonl_path(),
            daemon_log_path: paths::daemon_log_path(),
            projects_json_path: paths::projects_json_path(),
            daemon_dir_path: paths::daemon_dir(),
            accounts_path: paths::multiuser_config_path()?,
        })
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
            accounts_path: path.join("multiuser.json"),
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
    if std::env::var_os(client::LOCAL_START).is_some() {
        std::env::remove_var(client::LOCAL_START);
        config.bind = "127.0.0.1".into();
        config.paired_lan = false;
        config.mdns.enabled = Some(false);
    }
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
    let paths = RuntimePaths::resolve().unwrap_or_else(|error| {
        eprintln!("failed to resolve daemon account path: {error}");
        std::process::exit(1);
    });
    let replace_older = std::env::var_os(client::NO_TAKEOVER).is_none();
    std::env::remove_var(client::NO_TAKEOVER);
    let code = run_daemon_entry_with_paths(config, paths, foreground, true, replace_older).await;
    if code != 0 {
        std::process::exit(code);
    }
}

/// Runs a daemon in a test process the way the `refact daemon` binary runs one: after
/// [`crate::install_runtimes`], so what the daemon accepts does not depend on what other tests in
/// the process installed first.
#[cfg(test)]
pub(crate) async fn run_test_daemon(config: config::DaemonConfig, paths: RuntimePaths) -> i32 {
    crate::install_runtimes();
    run_daemon_entry_with_paths(config, paths, false, false, true).await
}

pub(crate) async fn run_daemon_entry_with_paths(
    config: config::DaemonConfig,
    paths: RuntimePaths,
    foreground: bool,
    install_signal_handlers: bool,
    replace_older: bool,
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
                if !replace_older {
                    print_already_running(&paths.daemon_json_path).await;
                    return 0;
                }
                let now = std::time::Instant::now();
                if relaunch_wait && now < lock_deadline {
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                    continue;
                }
                if let Some((deadline, retired)) = &takeover {
                    if client::superseded_by_current_daemon(
                        &paths.daemon_json_path,
                        retired,
                        refact_lsp::version::VERSION,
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
                match client::retire_older_daemon(
                    &paths.daemon_json_path,
                    refact_lsp::version::VERSION,
                )
                .await
                {
                    Ok(Some(retired)) => {
                        println!(
                            "replacing older daemon {} (pid {}, port {})",
                            retired.version, retired.pid, retired.port
                        );
                        takeover = Some((
                            std::time::Instant::now() + DAEMON_TAKEOVER_LOCK_WAIT,
                            retired,
                        ));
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

    let (accounts, multi_user) = match multiuser::open_accounts(paths.accounts_path.clone()) {
        Ok(accounts) => accounts,
        Err(error) => {
            eprintln!("failed to load daemon accounts: {error}");
            return 1;
        }
    };
    let (listener, public_ip) = match server::bind_listener_for_mode(&config, multi_user) {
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

    let Some(config_dir) = paths.accounts_path.parent() else {
        eprintln!("daemon accounts path has no parent directory");
        return 1;
    };
    let callback = match refact_server::http::https::Listener::internal(0, config_dir).await {
        Ok(tls) => tls,
        Err(error) => {
            eprintln!("{error}");
            return 1;
        }
    };

    // Keep local discovery and worker credentials stable if accounts are enabled at runtime.
    let auth_token = Some(if config.auth.enabled {
        auth::resolve_token(config.auth.token.as_deref())
    } else {
        auth::generate_token()
    });

    let events = events::EventBus::new(paths.events_jsonl_path.clone());
    let state = state::DaemonState::new_with_accounts(
        config.clone(),
        events,
        auth_token,
        paths.daemon_dir_path.clone(),
        actual_addr.port(),
        accounts,
        public_ip,
    );
    state
        .supervisor
        .set_daemon_bind(actual_addr.ip().to_string());
    let port = actual_addr.port();
    if let Err(error) = state
        .supervisor
        .enable_worker_https(callback.local_addr(), callback.ca_der())
    {
        eprintln!("{error}");
        return 1;
    }
    let host = network::Host {
        state: state.clone(),
        local: actual_addr,
        config_path: config_dir.join("daemon.yaml"),
        discovery: paths.daemon_json_path.clone(),
        multi_user,
    };
    let settings = refact_server::http::https::NetworkSettings::new(
        config.https,
        public_ip,
        config.mdns.enabled,
    );
    let router = server::make_router(state.clone(), port);
    let live = match refact_server::http::https::NetworkServer::bind(
        host, settings, port, config_dir, None, "daemon", router,
    )
    .await
    {
        Ok(live) => live,
        Err(error) => {
            eprintln!("{error}");
            return 1;
        }
    };
    assert!(state.network.set(live.network()).is_ok());
    state.load_projects(paths.projects_json_path.clone()).await;
    let mut shutdown_rx = state.shutdown_receiver();
    let http = match server::prepare(listener, state.clone(), port) {
        Ok(server) => server,
        Err(error) => {
            eprintln!("{error}");
            return 1;
        }
    };
    let callbacks = server::callback_router(state.clone(), port);
    let network_state = state.clone();
    let info = state.daemon_info(port, actual_addr.ip().to_string());
    if let Err(error) = state::write_daemon_info_atomic(&paths.daemon_json_path, &info).await {
        eprintln!("{error}");
        state.request_shutdown("daemon discovery write failed".to_string());
        return 1;
    }
    let mut server_task = tokio::spawn(async move {
        tokio::try_join!(
            live.serve(http, server::wait_for_shutdown(network_state.clone())),
            callback.serve_internal(callbacks, server::wait_for_shutdown(network_state))
        )?;
        Ok::<(), String>(())
    });
    tracing::info!("daemon listening on {}", actual_addr);
    if foreground {
        eprintln!("refact daemon listening on {}", actual_addr);
        if let Some(url) = info.https_url() {
            eprintln!("UI: {url}/");
            eprintln!("Local CA: http://{actual_addr}/refact-ca.crt");
        }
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
            tracing::info!("daemon shutdown ({reason}): proxy drain started (up to {DAEMON_PROXY_DRAIN:?})");
            let stage = std::time::Instant::now();
            drain_proxy_streams(&state, DAEMON_PROXY_DRAIN).await;
            tracing::info!("daemon shutdown: proxy drain finished in {:?}", stage.elapsed());
            tracing::info!("daemon shutdown: stopping workers");
            let stage = std::time::Instant::now();
            state.supervisor.stop_all().await;
            tracing::info!("daemon shutdown: workers stopped in {:?}", stage.elapsed());
            workers_stopped = true;
            tracing::info!(
                "daemon shutdown: server drain started (up to {DAEMON_SHUTDOWN_DRAIN:?}; {} request(s) in flight)",
                state.requests_in_flight.count()
            );
            let stage = std::time::Instant::now();
            // The drain waits for the requests in flight, not for every connection: hyper's
            // graceful shutdown also waits for a connection that has not sent a request yet.
            let drained = tokio::time::timeout(DAEMON_SHUTDOWN_DRAIN, async {
                tokio::select! {
                    biased;
                    joined = &mut server_task => Some(joined),
                    _ = state.requests_in_flight.idle() => None,
                }
            })
            .await;
            match drained {
                Ok(None) => {
                    tracing::info!(
                        "daemon shutdown: server drained in {:?}; no request in flight, so the connections still open are not waited for",
                        stage.elapsed()
                    );
                    server_task.abort();
                    let _ = server_task.await;
                    stopped_payload = serde_json::json!({"reason": reason.clone()});
                }
                Ok(Some(joined)) => match joined {
                    Ok(Ok(())) => {
                        tracing::info!("daemon shutdown: server drained in {:?}", stage.elapsed());
                        stopped_payload = serde_json::json!({"reason": reason.clone()});
                    }
                    Ok(Err(error)) => {
                        tracing::info!("daemon shutdown: server drain failed after {:?}", stage.elapsed());
                        tracing::error!("{error}");
                        exit_code = 1;
                        failed_payload = Some(serde_json::json!({"reason": reason.clone(), "error": error}));
                    }
                    Err(error) => {
                        tracing::info!("daemon shutdown: server task failed after {:?}", stage.elapsed());
                        tracing::error!("daemon server task failed: {error}");
                        exit_code = 1;
                        failed_payload = Some(serde_json::json!({"reason": reason.clone(), "error": error.to_string()}));
                    }
                },
                Err(_) => {
                    tracing::info!("daemon shutdown: server drain timed out after {:?}; aborting the server", stage.elapsed());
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

    tracing::info!("daemon shutdown: stopping background tasks");
    let stage = std::time::Instant::now();

    if let Some(signal_task) = signal_task {
        signal_task.abort();
    }
    cron_clock_task.abort();
    idle_task.abort();
    if let Some(update_task) = state.update_task.lock().await.take() {
        update_task.abort();
        let _ = update_task.await;
    }
    tracing::info!(
        "daemon shutdown: background tasks stopped in {:?}",
        stage.elapsed()
    );
    if !workers_stopped {
        tracing::info!("daemon shutdown: stopping workers");
        let stage = std::time::Instant::now();
        state.supervisor.stop_all().await;
        tracing::info!("daemon shutdown: workers stopped in {:?}", stage.elapsed());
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
    tracing::info!(
        "daemon shutdown: done (exit code {exit_code}); the process exits once its runtime drops"
    );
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

pub(crate) async fn wait_for_signal() {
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

    use std::fs;
    use std::sync::Mutex;
    use std::time::SystemTime;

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
        use super::test_support::native_file_name;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(native_file_name("worker-", ".log"));
        let first = dir.path().join(native_file_name("worker-", ".log.1"));
        let second = dir.path().join(native_file_name("worker-", ".log.2"));
        fs::write(&path, b"large").unwrap();
        fs::write(&first, b"previous").unwrap();

        rotate_log_file_if_oversized(&path, 3).unwrap();

        assert!(!path.exists());
        assert_eq!(fs::read(&first).unwrap(), b"large");
        assert_eq!(fs::read(&second).unwrap(), b"previous");
        // The rotated files carry the exact native names. Compare the stored names rather than
        // only open them: APFS (macOS) finds a file under any Unicode normalization of its name.
        let mut names = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        names.sort();
        assert_eq!(
            names,
            [first.file_name().unwrap(), second.file_name().unwrap()].map(|name| name.to_owned())
        );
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
    async fn https_live_changes_preserve_daemon_control_and_reject_stale_updates() {
        use serde_json::{json, Value};
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::in_dir(dir.path());
        let path = dir.path().join("daemon.yaml");
        let mut config = loopback_config();
        config.idle_timeout_secs = 129;
        config::save_to_path(&config, &path).await.unwrap();
        let task = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(run_test_daemon(
            config,
            paths.clone(),
        )));
        let before = wait_for_info(&paths.daemon_json_path).await;
        let origin = chat_client::daemon_base_url(&before);
        let api = format!("{origin}/_refact/network");
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let status = client
            .get(&api)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(status["kind"], "daemon");
        assert_eq!(status["enabled"], true);
        assert_eq!(status["url"], before.https_url().unwrap());
        assert_eq!(status["remote"], false);
        assert_eq!(status["mdns"], false);
        let configure = |enabled| {
            client
                .post(&api)
                .header("x-refact-network", "1")
                .json(&json!({"action":"configure","enabled":enabled,"remote":false,"mdns":false}))
        };
        assert_eq!(configure(false).send().await.unwrap().status(), 200);
        let read_info = || state::read_daemon_info(&paths.daemon_json_path);
        let off = read_info().await.unwrap().unwrap();
        assert!(off.urls.https.is_none() && off.https_bind.is_none() && off.urls.mdns.is_empty());
        assert_eq!(off.port, before.port);
        assert_eq!(off.auth_token, before.auth_token);
        assert!(tokio::net::TcpStream::connect(before.https_bind.unwrap())
            .await
            .is_err());
        let saved = config::load_from_path(&path).await.unwrap();
        assert!(!saved.https.enabled && !saved.paired_lan);
        assert_eq!(saved.bind, "127.0.0.1");
        assert_eq!(saved.idle_timeout_secs, 129);
        let invalid_host = client
            .post(format!("{origin}/daemon/v1/host"))
            .json(&json!({"host":"::1"}))
            .send()
            .await
            .unwrap();
        assert_eq!(invalid_host.status(), 400);
        let stale = client
            .post(format!("{origin}/daemon/v1/settings"))
            .json(&json!({"lan_enabled":true,"mdns_enabled":true,"auth_enabled":false}))
            .send()
            .await
            .unwrap();
        assert_eq!(stale.status(), 409);
        assert_eq!(config::load_from_path(&path).await.unwrap(), saved);
        let on = configure(true)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        let info = read_info().await.unwrap().unwrap();
        assert_eq!(on["url"], info.https_url().unwrap());
        assert_eq!(info.pid, before.pid);
        assert_eq!(info.started_at_ms, before.started_at_ms);
        assert_eq!(on["fingerprint"], status["fingerprint"]);
        assert!(config::load_from_path(&path).await.unwrap().https.enabled);
        assert_eq!(
            client
                .post(format!("{origin}/daemon/v1/shutdown"))
                .json(&json!({"reason":"fixture"}))
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(10), task)
                .await
                .unwrap()
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn https_cannot_replace_an_occupied_fixed_port_when_reenabled() {
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::in_dir(dir.path());
        let busy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut config = loopback_config();
        config.https.enabled = false;
        config.https.port = busy.local_addr().unwrap().port();
        let task = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(run_test_daemon(
            config,
            paths.clone(),
        )));
        let info = wait_for_info(&paths.daemon_json_path).await;
        let origin = chat_client::daemon_base_url(&info);
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let enable = || {
            client
                .post(format!("{origin}/_refact/network"))
                .header("x-refact-network", "1")
                .json(&json!({"action":"configure","enabled":true,"remote":false,"mdns":false}))
        };
        assert_eq!(enable().send().await.unwrap().status(), 400);
        assert!(!dir.path().join("daemon.yaml").exists());
        assert!(wait_for_info(&paths.daemon_json_path)
            .await
            .https_bind
            .is_none());
        let addr = busy.local_addr().unwrap();
        drop(busy);
        assert_eq!(enable().send().await.unwrap().status(), 200);
        assert_eq!(
            wait_for_info(&paths.daemon_json_path).await.https_bind,
            Some(addr)
        );
        assert_eq!(
            client
                .post(format!("{origin}/daemon/v1/shutdown"))
                .json(&json!({"reason":"fixture"}))
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(10), task)
                .await
                .unwrap()
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn https_daemon_serves_browser_and_secure_cookies_alongside_http_control() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::in_dir(dir.path());
        let mut config = loopback_config();
        config.https.enabled = true;
        config.https.port = 0;
        config.auth.enabled = true;
        config.auth.username = Some("operator".into());
        config.auth.password = Some("fixture-pass".into());
        config.auth.token = Some("fixture-token".into());
        let task = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(run_test_daemon(
            config,
            paths.clone(),
        )));
        let info = wait_for_info(&paths.daemon_json_path).await;
        let local = chat_client::daemon_base_url(&info);
        let tls = info.https_bind.unwrap();
        assert_eq!(local, format!("http://127.0.0.1:{}", info.port));
        assert_eq!(info.https_url().unwrap(), format!("https://{tls}"));
        assert!(info.urls.mdns.is_empty());
        assert!(!dir.path().join("tls/owner-password").exists());
        let bootstrap = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let cert = bootstrap
            .get(format!("{local}/refact-ca.crt"))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert_eq!(cert, fs::read(dir.path().join("tls/ca.der")).unwrap());
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .tls_certs_only([reqwest::Certificate::from_der(&cert).unwrap()])
            .resolve(&info.hostname_local, tls)
            .build()
            .unwrap();
        let url = format!("https://{}:{}", info.hostname_local, tls.port());
        let challenge = client.get(&url).send().await.unwrap();
        assert_eq!(challenge.status(), 401);
        assert!(challenge.headers().contains_key("www-authenticate"));
        let redirect = client
            .get(format!("{url}/?daemon_token=fixture-token"))
            .send()
            .await
            .unwrap();
        assert_eq!(redirect.status(), 303);
        assert_eq!(redirect.headers()["location"], "/");
        assert!(redirect.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .ends_with("; Secure"));
        let index = client
            .get(&url)
            .basic_auth("operator", Some("fixture-pass"))
            .send()
            .await
            .unwrap();
        assert_eq!(index.status(), 200);
        assert!(index
            .text()
            .await
            .unwrap()
            .contains(&format!("https://{tls}")));
        let call = || {
            client
                .post(format!("{url}/p/missing/v1/voice/call/reply"))
                .header("origin", &url)
        };
        assert_eq!(call().send().await.unwrap().status(), 401);
        assert_eq!(
            call()
                .basic_auth("operator", Some("fixture-pass"))
                .send()
                .await
                .unwrap()
                .status(),
            404
        );
        let shutdown = client
            .post(format!("{local}/daemon/v1/shutdown"))
            .json(&serde_json::json!({"reason":"test"}))
            .send()
            .await
            .unwrap();
        assert_eq!(shutdown.status(), 200);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(10), task)
                .await
                .unwrap()
                .unwrap(),
            0
        );
        assert!(!paths.daemon_json_path.exists());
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
        let task = tokio::spawn(async move { run_test_daemon(config, task_paths).await });
        let info = wait_for_info(&paths.daemon_json_path).await;
        let client = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{}/daemon/v1/event-bus", info.port);
        let hello = chat_client::bus_hello(&client, &url, info.auth_token.as_deref())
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
        assert!(!paths.daemon_json_path.exists());
    }

    /// A shutdown drains the server once no request is in flight: neither an event-bus stream its
    /// client holds open nor a connection that has not sent a request yet (as a racing HTTP
    /// client pool or a browser's preconnect leaves behind) may hold the drain until its timeout,
    /// and the stream ends in order, with its closing frame.
    #[tokio::test]
    async fn shutdown_drains_with_an_open_bus_stream_and_a_silent_connection() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::in_dir(dir.path());
        let task_paths = paths.clone();
        let task =
            tokio::spawn(async move { run_test_daemon(loopback_config(), task_paths).await });
        let info = wait_for_info(&paths.daemon_json_path).await;
        let client = reqwest::Client::new();
        let mut bus = client
            .get(format!(
                "http://127.0.0.1:{}/daemon/v1/event-bus",
                info.port
            ))
            .header(reqwest::header::ACCEPT, "text/event-stream");
        if let Some(token) = info.auth_token.as_deref() {
            bus = bus.bearer_auth(token);
        }
        let mut bus = bus.send().await.unwrap();
        assert!(bus.status().is_success());
        let hello = bus.chunk().await.unwrap().expect("event-bus hello");
        assert!(
            String::from_utf8_lossy(&hello).contains("hello"),
            "{hello:?}"
        );
        // Connected before the shutdown request's connection, so the server accepts it first.
        let silent = tokio::net::TcpStream::connect(("127.0.0.1", info.port))
            .await
            .unwrap();
        let response = client
            .post(format!("http://127.0.0.1:{}/daemon/v1/shutdown", info.port))
            .json(&serde_json::json!({"reason": "test"}))
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success());
        assert_eq!(task.await.unwrap(), 0);
        let events = std::fs::read_to_string(&paths.events_jsonl_path).unwrap();
        assert!(!events.contains("daemon_shutdown_forced"), "{events}");
        let stopped = events
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .find(|event| event["kind"] == "daemon_stopped")
            .expect("daemon_stopped event");
        assert_eq!(stopped["payload"], serde_json::json!({"reason": "test"}));
        let mut tail = Vec::new();
        while let Some(chunk) = bus.chunk().await.unwrap() {
            tail.extend_from_slice(&chunk);
        }
        let tail = String::from_utf8(tail).unwrap();
        assert!(
            tail.contains(r#""type":"closing""#) && tail.contains(r#""code":"shutdown""#),
            "{tail}"
        );
        drop(silent);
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
        let task =
            tokio::spawn(async move { run_test_daemon(loopback_config(), task_paths).await });
        let info = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(Some(info)) = state::read_daemon_info(&paths.daemon_json_path).await {
                    if info.version == refact_lsp::version::VERSION {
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
                serde_json::json!({"reason": "upgrade", "only_if_older_than": refact_lsp::version::VERSION})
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
        for running_version in ["999.0.0", refact_lsp::version::VERSION] {
            let dir = tempfile::tempdir().unwrap();
            let paths = RuntimePaths::in_dir(dir.path());
            let running = OlderDaemon::new(&paths, 4242, "unused");
            let (port, server) = running.serve_pre_bus_api().await;
            write_pre_bus_daemon_json(&paths.daemon_json_path, 4242, port, running_version);

            let code = tokio::time::timeout(
                Duration::from_secs(10),
                run_test_daemon(loopback_config(), paths.clone()),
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
            run_test_daemon(loopback_config(), paths.clone()),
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
    async fn a_daemon_told_not_to_take_over_leaves_an_older_one_alone() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::in_dir(dir.path());
        let older = OlderDaemon::new(&paths, 4242, "0.0.1");
        let (port, server) = older.serve_pre_bus_api().await;
        write_pre_bus_daemon_json(&paths.daemon_json_path, 4242, port, "0.0.1");
        let published = fs::read(&paths.daemon_json_path).unwrap();

        let code = tokio::time::timeout(
            Duration::from_secs(10),
            run_daemon_entry_with_paths(loopback_config(), paths.clone(), false, false, false),
        )
        .await
        .unwrap();

        assert_eq!(code, 0);
        assert_eq!(older.requests(), 0);
        assert!(older.shutdowns.lock().unwrap().is_empty());
        assert_eq!(fs::read(&paths.daemon_json_path).unwrap(), published);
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
            run_test_daemon(loopback_config(), paths.clone()),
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
            "version": refact_lsp::version::VERSION,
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
            run_test_daemon(loopback_config(), paths.clone()),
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
                run_test_daemon(loopback_config(), paths.clone()),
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
        let task =
            tokio::spawn(async move { run_test_daemon(loopback_config(), task_paths).await });
        let info = wait_for_info(&paths.daemon_json_path).await;
        let client = reqwest::Client::new();
        let shutdown = |only_if_older_than: &str| {
            client
                .post(format!("http://127.0.0.1:{}/daemon/v1/shutdown", info.port))
                .json(&serde_json::json!({"reason": "upgrade", "only_if_older_than": only_if_older_than}))
                .send()
        };
        for requester in ["0.0.1", refact_lsp::version::VERSION] {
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
        let task =
            tokio::spawn(async move { run_test_daemon(loopback_config(), task_paths).await });
        let info = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(Some(info)) = state::read_daemon_info(&paths.daemon_json_path).await {
                    if info.version == refact_lsp::version::VERSION {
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
