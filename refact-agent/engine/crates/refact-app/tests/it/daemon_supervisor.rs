use std::path::PathBuf;
use std::time::{Duration, Instant};

use refact_app::daemon::config::DaemonConfig;
use refact_app::daemon::events::EventBus;
use refact_app::daemon::projects::{ProjectEntry, ProjectSettings};
use refact_app::daemon::state::DaemonState;
use refact_app::daemon::supervisor::{Supervisor, WorkerInfo, WorkerState};
use serial_test::serial;
use serde_json::Value;
use tempfile::tempdir;

struct EnvGuard {
    keys: Vec<(&'static str, Option<String>)>,
}

impl EnvGuard {
    fn set(fake_crash: bool) -> Option<Self> {
        Self::set_with_port_busy(fake_crash, None)
    }

    fn set_with_port_busy(fake_crash: bool, port_busy_exit: Option<&str>) -> Option<Self> {
        let python = std::env::var("PYTHON3").unwrap_or_else(|_| "python3".to_string());
        if std::process::Command::new(&python)
            .arg("--version")
            .output()
            .is_err()
        {
            return None;
        }
        let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("tests")
            .join("fake_worker.py");
        let previous = vec![
            (
                "REFACT_DAEMON_WORKER_CMD",
                std::env::var("REFACT_DAEMON_WORKER_CMD").ok(),
            ),
            (
                "REFACT_DAEMON_SUPERVISOR_BACKOFF_MS",
                std::env::var("REFACT_DAEMON_SUPERVISOR_BACKOFF_MS").ok(),
            ),
            ("FAKE_WORKER_CRASH", std::env::var("FAKE_WORKER_CRASH").ok()),
            (
                "FAKE_WORKER_PORT_BUSY_EXIT",
                std::env::var("FAKE_WORKER_PORT_BUSY_EXIT").ok(),
            ),
            (
                "FAKE_WORKER_PUSH_STATUS",
                std::env::var("FAKE_WORKER_PUSH_STATUS").ok(),
            ),
            (
                "FAKE_WORKER_SKIP_LSP",
                std::env::var("FAKE_WORKER_SKIP_LSP").ok(),
            ),
            (
                "FAKE_WORKER_DELAY_READY",
                std::env::var("FAKE_WORKER_DELAY_READY").ok(),
            ),
            (
                "FAKE_WORKER_GRACEFUL_DELAY",
                std::env::var("FAKE_WORKER_GRACEFUL_DELAY").ok(),
            ),
        ];
        std::env::set_var(
            "REFACT_DAEMON_WORKER_CMD",
            shell_words::join([python.as_str(), script.to_string_lossy().as_ref()]),
        );
        std::env::set_var("REFACT_DAEMON_SUPERVISOR_BACKOFF_MS", "1");
        if fake_crash {
            std::env::set_var("FAKE_WORKER_CRASH", "1");
        } else {
            std::env::remove_var("FAKE_WORKER_CRASH");
        }
        match port_busy_exit {
            Some(code) => std::env::set_var("FAKE_WORKER_PORT_BUSY_EXIT", code),
            None => std::env::remove_var("FAKE_WORKER_PORT_BUSY_EXIT"),
        }
        std::env::remove_var("FAKE_WORKER_PUSH_STATUS");
        std::env::remove_var("FAKE_WORKER_SKIP_LSP");
        std::env::remove_var("FAKE_WORKER_DELAY_READY");
        std::env::remove_var("FAKE_WORKER_GRACEFUL_DELAY");
        Some(Self {
            keys: previous,
        })
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, value) in self.keys.drain(..) {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

fn project_entry(root: PathBuf, id: &str) -> ProjectEntry {
    ProjectEntry {
        id: id.to_string(),
        slug: id.to_string(),
        root,
        pinned: false,
        automation_suspended: false,
        last_active_ms: 0,
        settings: ProjectSettings::default(),
    }
}

struct SupervisorServer {
    state: std::sync::Arc<DaemonState>,
    events: EventBus,
    port: u16,
    listener: tokio::task::JoinHandle<Result<(), hyper::Error>>,
}

impl SupervisorServer {
    async fn start(dir: &tempfile::TempDir, config: DaemonConfig, token: Option<String>) -> Self {
        // The daemon serves here in-process: give it every runtime the binary installs.
        refact_app::install_runtimes();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let events = EventBus::new(dir.path().join("events.jsonl"));
        let state = DaemonState::new_with_daemon_dir(
            config,
            events.clone(),
            token,
            dir.path().join("daemon"),
            port,
        );
        let router = refact_app::daemon::server::make_router(state.clone(), port);
        // A valid worker hello proves the HTTP process; an independent readiness
        // notification through the real daemon router proves that its LSP port bound.
        let listener = tokio::spawn(
            axum::Server::from_tcp(listener.into_std().unwrap())
                .unwrap()
                .serve(router.into_make_service_with_connect_info::<std::net::SocketAddr>()),
        );
        Self {
            state,
            events,
            port,
            listener,
        }
    }
}

impl Drop for SupervisorServer {
    fn drop(&mut self) {
        self.listener.abort();
    }
}

async fn wait_for_ready_with_new_pid(
    supervisor: &Supervisor,
    project_id: &str,
    old_pid: u32,
) -> WorkerInfo {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(info) = supervisor.worker_info(project_id).await {
            if matches!(info.state, WorkerState::Ready) && info.pid != Some(old_pid) {
                return info;
            }
        }
        assert!(Instant::now() < deadline, "worker did not restart in time");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn wait_for_state_with_timeout(
    supervisor: &Supervisor,
    project_id: &str,
    state: WorkerState,
    timeout: Duration,
) -> WorkerInfo {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(info) = supervisor.worker_info(project_id).await {
            if info.state == state.clone() {
                return info;
            }
        }
        assert!(
            Instant::now() < deadline,
            "worker state {:?} was not reached in time",
            state
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn wait_for_pid_exit(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if !pid_is_running(pid) {
            return;
        }
        assert!(Instant::now() < deadline, "pid {pid} did not exit in time");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn kill_pid(pid: u32) {
    #[cfg(unix)]
    unsafe {
        libc::kill(pid as i32, libc::SIGKILL);
    }

    #[cfg(windows)]
    {
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/F"])
            .output();
    }
}

fn pid_is_running(pid: u32) -> bool {
    #[cfg(unix)]
    unsafe {
        libc::kill(pid as i32, 0) == 0
    }

    #[cfg(windows)]
    {
        let output = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output();
        output
            .ok()
            .and_then(|output| String::from_utf8(output.stdout).ok())
            .map(|stdout| stdout.contains(&pid.to_string()))
            .unwrap_or(false)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn ensure_worker_reaches_ready() {
    let Some(_env) = EnvGuard::set(false) else {
        return;
    };
    let dir = tempdir().unwrap();
    let root = dir.path().join("project");
    std::fs::create_dir_all(&root).unwrap();
    let entry = project_entry(root, "ready-project");
    let server = SupervisorServer::start(&dir, DaemonConfig::default(), None).await;
    let supervisor = &server.state.supervisor;

    let info = supervisor.ensure_worker(&entry).await.unwrap();
    assert_eq!(info.state, WorkerState::Ready);
    assert!(info.pid.is_some());
    assert!(info.http_port > 0);
    assert!(info.lsp_port > 0);

    supervisor.stop_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn readiness_requires_lsp_port_open() {
    let Some(_env) = EnvGuard::set(false) else {
        return;
    };
    std::env::set_var("FAKE_WORKER_SKIP_LSP", "1");
    let dir = tempdir().unwrap();
    let root = dir.path().join("project");
    std::fs::create_dir_all(&root).unwrap();
    let entry = project_entry(root, "no-lsp-project");
    let server = SupervisorServer::start(&dir, DaemonConfig::default(), None).await;
    let supervisor = &server.state.supervisor;
    let start = tokio::spawn({
        let supervisor = supervisor.clone();
        let entry = entry.clone();
        async move { supervisor.ensure_worker(&entry).await }
    });

    let starting = wait_for_state_with_timeout(
        supervisor,
        &entry.id,
        WorkerState::Starting,
        Duration::from_secs(5),
    )
    .await;
    assert!(starting.lsp_port > 0);
    tokio::time::sleep(Duration::from_millis(700)).await;
    let info = supervisor.worker_info(&entry.id).await.unwrap();
    assert_eq!(info.state, WorkerState::Starting);
    supervisor.request_shutdown("test shutdown".to_string());
    let info = tokio::time::timeout(Duration::from_secs(10), start)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(info.state, WorkerState::Failed { .. }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn concurrent_ensure_spawns_one_process() {
    let Some(_env) = EnvGuard::set(false) else {
        return;
    };
    let dir = tempdir().unwrap();
    let root = dir.path().join("project");
    std::fs::create_dir_all(&root).unwrap();
    let entry = project_entry(root, "concurrent-project");
    let server = SupervisorServer::start(&dir, DaemonConfig::default(), None).await;
    let supervisor = &server.state.supervisor;
    let events = &server.events;

    let (first, second) = tokio::join!(
        supervisor.ensure_worker(&entry),
        supervisor.ensure_worker(&entry)
    );
    let first = first.unwrap();
    let second = second.unwrap();
    assert!(matches!(
        first.state,
        WorkerState::Starting | WorkerState::Ready
    ));
    assert!(matches!(
        second.state,
        WorkerState::Starting | WorkerState::Ready
    ));
    assert!(first.pid.is_some());
    assert!(second.pid.is_some());
    assert_eq!(first.pid, second.pid);
    let ready = tokio::time::timeout(
        Duration::from_secs(8),
        supervisor.ensure_ready_worker(&entry),
    )
    .await
    .expect("concurrent worker did not become ready in time")
    .expect("concurrent worker failed readiness");
    assert_eq!(ready.state, WorkerState::Ready);
    assert_eq!(ready.pid, first.pid);
    let starting = events
        .snapshot()
        .await
        .into_iter()
        .filter(|event| event.kind == "worker_starting")
        .count();
    assert_eq!(starting, 1);

    supervisor.stop_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn killed_worker_auto_restarts() {
    let Some(_env) = EnvGuard::set(false) else {
        return;
    };
    let dir = tempdir().unwrap();
    let root = dir.path().join("project");
    std::fs::create_dir_all(&root).unwrap();
    let entry = project_entry(root, "restart-project");
    let server = SupervisorServer::start(&dir, DaemonConfig::default(), None).await;
    let supervisor = &server.state.supervisor;

    let info = supervisor.ensure_worker(&entry).await.unwrap();
    let pid = info.pid.unwrap();
    kill_pid(pid);
    let restarted = wait_for_ready_with_new_pid(supervisor, &entry.id, pid).await;
    assert_eq!(restarted.state, WorkerState::Ready);

    supervisor.stop_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn crash_loop_reaches_crashed() {
    let Some(_env) = EnvGuard::set(true) else {
        return;
    };
    let dir = tempdir().unwrap();
    let root = dir.path().join("project");
    std::fs::create_dir_all(&root).unwrap();
    let entry = project_entry(root, "crash-project");
    let server = SupervisorServer::start(&dir, DaemonConfig::default(), None).await;
    let supervisor = &server.state.supervisor;

    let _ = supervisor.ensure_worker(&entry).await.unwrap();
    let crashed = wait_for_state_with_timeout(
        supervisor,
        &entry.id,
        WorkerState::Crashed,
        Duration::from_secs(20),
    )
    .await;
    assert_eq!(crashed.state, WorkerState::Crashed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn crashed_worker_requires_explicit_restart_after_crash_cap() {
    let Some(_env) = EnvGuard::set(true) else {
        return;
    };
    let dir = tempdir().unwrap();
    let root = dir.path().join("project");
    std::fs::create_dir_all(&root).unwrap();
    let entry = project_entry(root, "recover-crash-project");
    let server = SupervisorServer::start(&dir, DaemonConfig::default(), None).await;
    let supervisor = &server.state.supervisor;
    let events = &server.events;

    let mut event_rx = events.subscribe();
    let _ = supervisor.ensure_worker(&entry).await.unwrap();
    let terminal = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let event = event_rx.recv().await?;
            if event.project_id.as_deref() == Some(entry.id.as_str())
                && event.kind == "worker_crashed"
                && event.payload["restarting"] == false
            {
                break Ok::<_, tokio::sync::broadcast::error::RecvError>(());
            }
        }
    })
    .await;
    if !matches!(terminal, Ok(Ok(()))) {
        supervisor.stop_all().await;
    }
    terminal
        .expect("terminal crash accounting event was not published")
        .expect("crash-loop events lost");
    let crashed = wait_for_state_with_timeout(
        supervisor,
        &entry.id,
        WorkerState::Crashed,
        Duration::from_secs(20),
    )
    .await;
    assert_eq!(crashed.state, WorkerState::Crashed);
    assert_eq!(crashed.pid, None);
    let crash_loop_events = events
        .snapshot()
        .await
        .into_iter()
        .filter(|event| event.project_id.as_deref() == Some(entry.id.as_str()))
        .collect::<Vec<_>>();
    let crashes = crash_loop_events
        .iter()
        .filter(|event| event.kind == "worker_crashed")
        .collect::<Vec<_>>();
    assert_eq!(
        crashes.len(),
        6,
        "unexpected exits must exhaust exactly six crashes"
    );
    for (index, event) in crashes.iter().enumerate() {
        assert_eq!(event.payload["exit_code"], 1);
        assert_eq!(event.payload["restarting"], index < 5);
        assert_eq!(event.payload["during_startup"], true);
    }
    assert!(!crash_loop_events
        .iter()
        .any(|event| event.kind == "worker_ready"));
    let mut pending_start = false;
    let mut port_retries = 0;
    let mut unexpected_exits = 0;
    let mut pending_crash = false;
    for event in &crash_loop_events {
        match event.kind.as_str() {
            "worker_starting" => {
                assert!(!pending_crash, "restart before matching crash event");
                assert!(
                    !pending_start,
                    "a second process started before the previous exit"
                );
                pending_start = true;
            }
            "worker_exited" => {
                assert!(pending_start, "exit without a corresponding process start");
                pending_start = false;
                if event.payload["reason"] == "foreign_responder"
                    || (event.payload["during_startup"] == true
                        && matches!(event.payload["exit_code"].as_i64(), Some(48 | 98 | 10048)))
                {
                    assert_eq!(event.payload["retrying_ports"], true);
                    port_retries += 1;
                } else {
                    assert_eq!(event.payload["exit_code"], 1);
                    assert_eq!(event.payload["during_startup"], true);
                    unexpected_exits += 1;
                    pending_crash = true;
                    assert_eq!(event.payload["will_restart"], unexpected_exits < 6);
                }
            }
            "worker_crashed" => {
                assert!(
                    pending_crash,
                    "crash without a corresponding unexpected exit"
                );
                assert!(!pending_start, "crash before process exit");
                pending_crash = false;
                assert_eq!(event.payload["restarting"], unexpected_exits < 6);
            }
            _ => {}
        }
    }
    assert!(
        !pending_start,
        "crash cap left an unaccounted running process"
    );
    assert!(
        !pending_crash,
        "unexpected exit without matching crash event"
    );
    assert_eq!(unexpected_exits, 6);
    let crashed_pids = crash_loop_events
        .iter()
        .filter(|event| event.kind == "worker_starting")
        .map(|event| event.payload["pid"].as_u64().unwrap() as u32)
        .collect::<Vec<_>>();
    assert_eq!(crashed_pids.len(), 6 + port_retries);

    std::env::remove_var("FAKE_WORKER_CRASH");
    for _ in 0..3 {
        assert_eq!(supervisor.ensure_worker(&entry).await.unwrap(), crashed);
    }
    assert_eq!(
        events
            .snapshot()
            .await
            .into_iter()
            .filter(|event| event.kind == "worker_starting")
            .count(),
        crashed_pids.len()
    );
    let recovered = supervisor.restart_worker(&entry).await.unwrap();

    assert_eq!(recovered.state, WorkerState::Ready);
    assert!(!crashed_pids.contains(&recovered.pid.unwrap()));
    supervisor.stop_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn open_project_returns_bad_gateway_when_crash_loop_exhausts() {
    let Some(_env) = EnvGuard::set(true) else {
        return;
    };
    use axum::body::Body;
    use hyper::{Request, StatusCode};
    use tower::ServiceExt;

    let dir = tempdir().unwrap();
    let root = dir.path().join("project");
    std::fs::create_dir_all(&root).unwrap();
    let server = SupervisorServer::start(&dir, DaemonConfig::default(), None).await;
    let state = &server.state;
    state.load_projects(dir.path().join("projects.json")).await;
    let router = refact_app::daemon::server::make_router(state.clone(), server.port);
    let body = serde_json::to_vec(&serde_json::json!({
        "root": root.to_string_lossy(),
    }))
    .unwrap();

    // The open answers once the supervisor's crash budget, with its real restart backoff, is
    // spent; wait for that however long a loaded machine takes. The watchdog, far above what a
    // loaded machine needs for those restarts, turns an open that never answers into a failure
    // and stops the workers it started.
    const WATCHDOG: Duration = Duration::from_secs(300);
    let open = router.oneshot(
        Request::builder()
            .method("POST")
            .uri("/daemon/v1/projects/open")
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap(),
    );
    let response = match tokio::time::timeout(WATCHDOG, open).await {
        Ok(response) => response.unwrap(),
        Err(_) => {
            let _ =
                tokio::time::timeout(Duration::from_secs(30), state.supervisor.stop_all()).await;
            panic!("watchdog: the crash-loop open did not answer within {WATCHDOG:?}");
        }
    };

    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let bytes = hyper::body::to_bytes(response.into_body()).await.unwrap();
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(
        value["error"]
            .as_str()
            .unwrap_or_default()
            .contains("worker exited"),
        "unexpected crash-loop response: {value}"
    );
    let entries = state.projects.read().await.list();
    assert_eq!(entries.len(), 1);
    let info = state.supervisor.worker_info(&entries[0].id).await.unwrap();
    assert_eq!(info.state, WorkerState::Crashed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn port_busy_exit_retries_ports_until_limit() {
    let Some(_env) = EnvGuard::set_with_port_busy(false, Some("98")) else {
        return;
    };
    let dir = tempdir().unwrap();
    let root = dir.path().join("project");
    std::fs::create_dir_all(&root).unwrap();
    let entry = project_entry(root, "port-busy-project");
    let server = SupervisorServer::start(&dir, DaemonConfig::default(), None).await;
    let supervisor = &server.state.supervisor;
    let events = &server.events;

    let info = supervisor.ensure_worker(&entry).await.unwrap();
    assert!(matches!(
        info.state,
        WorkerState::Failed { ref reason } if reason == "worker port allocation retry limit reached"
    ));
    let events = events.snapshot().await;
    let port_busy_events = events
        .iter()
        .filter(|event| event.kind == "worker_exited" && event.payload["exit_code"] == 98)
        .collect::<Vec<_>>();
    assert_eq!(port_busy_events.len(), 3);
    assert_eq!(port_busy_events[0].payload["retrying_ports"], true);
    assert_eq!(port_busy_events[1].payload["retrying_ports"], true);
    assert_eq!(port_busy_events[2].payload["retrying_ports"], false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn stop_worker_gracefully_exits() {
    let Some(_env) = EnvGuard::set(false) else {
        return;
    };
    let dir = tempdir().unwrap();
    let root = dir.path().join("project");
    std::fs::create_dir_all(&root).unwrap();
    let entry = project_entry(root, "stop-project");
    let server = SupervisorServer::start(&dir, DaemonConfig::default(), None).await;
    let supervisor = &server.state.supervisor;

    let info = supervisor.ensure_worker(&entry).await.unwrap();
    assert_eq!(info.state, WorkerState::Ready);
    let pid = info.pid.unwrap();
    let stopped = supervisor.stop_worker(&entry.id).await.unwrap().unwrap();
    assert_eq!(stopped.state, WorkerState::Stopped);
    assert_eq!(supervisor.worker_count().await, 0);
    wait_for_pid_exit(pid).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn forced_stop_reaps_starting_worker() {
    let Some(_env) = EnvGuard::set(false) else {
        return;
    };
    std::env::set_var("FAKE_WORKER_DELAY_READY", "30");
    let dir = tempdir().unwrap();
    let root = dir.path().join("project");
    std::fs::create_dir_all(&root).unwrap();
    let entry = project_entry(root, "forced-stop-project");
    let server = SupervisorServer::start(&dir, DaemonConfig::default(), None).await;
    let supervisor = &server.state.supervisor;
    let start = tokio::spawn({
        let supervisor = supervisor.clone();
        let entry = entry.clone();
        async move { supervisor.ensure_worker(&entry).await }
    });

    let starting = wait_for_state_with_timeout(
        supervisor,
        &entry.id,
        WorkerState::Starting,
        Duration::from_secs(5),
    )
    .await;
    let pid = starting.pid.unwrap();
    let stopped = supervisor.stop_worker(&entry.id).await.unwrap().unwrap();
    assert_eq!(stopped.state, WorkerState::Stopped);
    let start_info = tokio::time::timeout(Duration::from_secs(10), start)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(
        start_info.state,
        WorkerState::Stopping | WorkerState::Stopped
    ));
    assert_eq!(supervisor.worker_count().await, 0);
    wait_for_pid_exit(pid).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn concurrent_proxy_failures_queue_one_restart_for_generation() {
    let Some(_env) = EnvGuard::set(false) else {
        return;
    };
    let dir = tempdir().unwrap();
    let root = dir.path().join("project");
    std::fs::create_dir_all(&root).unwrap();
    let entry = project_entry(root, "proxy-restart-project");
    let server = SupervisorServer::start(&dir, DaemonConfig::default(), None).await;
    let supervisor = &server.state.supervisor;
    let events = &server.events;
    let info = supervisor.ensure_worker(&entry).await.unwrap();
    let pid = info.pid.unwrap();
    std::env::set_var("FAKE_WORKER_DELAY_READY", "1");

    // The authenticated worker feed proves that a healthy Ready worker is still live,
    // so a benign proxy error never kills it.
    // Make the worker genuinely unreachable before signalling the proxy failures so a
    // restart is actually warranted, then assert the 10 concurrent failures still queue
    // exactly one restart for the generation.
    kill_pid(pid);
    wait_for_pid_exit(pid).await;

    for _ in 0..10 {
        supervisor
            .notify_proxy_unreachable(entry.clone(), false, Some(pid))
            .await;
    }

    let restarted = wait_for_ready_with_new_pid(supervisor, &entry.id, pid).await;
    assert_eq!(restarted.state, WorkerState::Ready);
    let starts = events
        .snapshot()
        .await
        .into_iter()
        .filter(|event| event.kind == "worker_starting")
        .count();
    assert_eq!(starts, 2);
    supervisor.stop_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn active_proxy_stream_keeps_killed_idle_worker_wanted_for_restart() {
    let Some(_env) = EnvGuard::set(false) else {
        return;
    };
    let dir = tempdir().unwrap();
    let root = dir.path().join("project");
    std::fs::create_dir_all(&root).unwrap();
    let entry = project_entry(root, "active-stream-project");
    let config = DaemonConfig {
        idle_timeout_secs: 1,
        ..DaemonConfig::default()
    };
    let server = SupervisorServer::start(&dir, config, None).await;
    let state = &server.state;

    let info = state.supervisor.ensure_worker(&entry).await.unwrap();
    let pid = info.pid.unwrap();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    state.increment_live_proxy_stream(&entry.id).await;
    kill_pid(pid);

    let restarted = wait_for_ready_with_new_pid(&state.supervisor, &entry.id, pid).await;

    assert_eq!(restarted.state, WorkerState::Ready);
    state.decrement_live_proxy_stream(&entry.id);
    state.supervisor.stop_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn stop_all_stops_children_for_daemon_shutdown() {
    let Some(_env) = EnvGuard::set(false) else {
        return;
    };
    let dir = tempdir().unwrap();
    let root = dir.path().join("project");
    std::fs::create_dir_all(&root).unwrap();
    let entry = project_entry(root, "shutdown-project");
    let server = SupervisorServer::start(&dir, DaemonConfig::default(), None).await;
    let supervisor = &server.state.supervisor;

    let info = supervisor.ensure_worker(&entry).await.unwrap();
    assert_eq!(info.state, WorkerState::Ready);
    supervisor.stop_all().await;
    let stopped = supervisor.worker_info(&entry.id).await.unwrap();
    assert_eq!(stopped.state, WorkerState::Stopped);
    assert_eq!(supervisor.worker_count().await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial]
#[cfg_attr(
    windows,
    ignore = "Windows artifact runners can starve fake worker shutdown"
)]
async fn stop_all_stops_workers_in_parallel() {
    let Some(_env) = EnvGuard::set(false) else {
        return;
    };
    std::env::set_var("FAKE_WORKER_GRACEFUL_DELAY", "2");
    let dir = tempdir().unwrap();
    let server = SupervisorServer::start(&dir, DaemonConfig::default(), None).await;
    let supervisor = &server.state.supervisor;
    let entries = ["parallel-a", "parallel-b", "parallel-c"]
        .into_iter()
        .map(|id| {
            let root = dir.path().join(id);
            std::fs::create_dir_all(&root).unwrap();
            project_entry(root, id)
        })
        .collect::<Vec<_>>();

    for entry in &entries {
        let info = supervisor.ensure_worker(entry).await.unwrap();
        assert_eq!(info.state, WorkerState::Ready);
    }

    let start = Instant::now();
    supervisor.stop_all().await;

    assert!(start.elapsed() < Duration::from_secs(5));
    assert_eq!(supervisor.worker_count().await, 0);
    for entry in &entries {
        let stopped = supervisor.worker_info(&entry.id).await.unwrap();
        assert_eq!(stopped.state, WorkerState::Stopped);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn auth_enabled_daemon_accepts_fake_worker_status() {
    let Some(_env) = EnvGuard::set(false) else {
        return;
    };
    std::env::set_var("FAKE_WORKER_PUSH_STATUS", "1");
    let dir = tempdir().unwrap();
    let mut config = DaemonConfig::default();
    config.auth.enabled = true;
    let server = SupervisorServer::start(&dir, config, Some("secret-token".into())).await;
    let state = &server.state;
    let mut events = server.events.subscribe();
    let root = dir.path().join("project");
    std::fs::create_dir_all(&root).unwrap();
    let entry = {
        let mut registry = state.projects.write().await;
        registry.open(root).await.unwrap()
    };

    let info = state.supervisor.ensure_worker(&entry).await.unwrap();
    assert_eq!(info.state, WorkerState::Ready);
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let event = events.recv().await.expect("worker status event source");
            if event.kind == "worker_status"
                && event.project_id.as_deref() == Some(entry.id.as_str())
            {
                assert_eq!(event.payload["pid"].as_u64(), info.pid.map(u64::from));
                break;
            }
        }
    })
    .await
    .expect("one-shot worker status was not accepted in time");
    let accepted = state.latest_worker_status(&entry.id).await.unwrap();
    assert_eq!(accepted.project_id, entry.id);
    assert_eq!(accepted.pid, info.pid.unwrap());

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let url = format!("http://127.0.0.1:{}/daemon/v1/worker-status", server.port);

    let mut wrong_token = accepted.clone();
    wrong_token.instance_token = "wrong-token".to_string();
    let response = client
        .post(&url)
        .bearer_auth("secret-token")
        .json(&wrong_token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);

    let mut empty_token = accepted.clone();
    empty_token.instance_token.clear();
    let response = client
        .post(&url)
        .bearer_auth("secret-token")
        .json(&empty_token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);

    let response = client
        .post(&url)
        .bearer_auth("secret-token")
        .json(&accepted)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let report = state.latest_worker_status(&entry.id).await.unwrap();
    assert_eq!(report.project_id, entry.id);
    assert_eq!(report.pid, info.pid.unwrap_or_default());
    assert_eq!(report.instance_token, accepted.instance_token);

    state.supervisor.stop_all().await;
}

struct EngineLocksDirGuard {
    previous: Option<String>,
    _dir: tempfile::TempDir,
}

impl EngineLocksDirGuard {
    fn set() -> Self {
        let dir = tempdir().unwrap();
        let previous = std::env::var(refact_app::daemon::lock::ENGINE_LOCKS_DIR_ENV).ok();
        std::env::set_var(
            refact_app::daemon::lock::ENGINE_LOCKS_DIR_ENV,
            dir.path().join("engine-locks"),
        );
        Self {
            previous,
            _dir: dir,
        }
    }
}

impl Drop for EngineLocksDirGuard {
    fn drop(&mut self) {
        match self.previous.take() {
            Some(value) => std::env::set_var(refact_app::daemon::lock::ENGINE_LOCKS_DIR_ENV, value),
            None => std::env::remove_var(refact_app::daemon::lock::ENGINE_LOCKS_DIR_ENV),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn spawn_worker_skips_busy_workspace_without_restarting() {
    let Some(_env) = EnvGuard::set(false) else {
        return;
    };
    let _locks = EngineLocksDirGuard::set();
    let dir = tempdir().unwrap();
    let root = dir.path().join("project");
    std::fs::create_dir_all(&root).unwrap();
    // The supervisor keys the lease on the *normalized* root, and normalization strips the `\\?\`
    // prefix that `std::fs::canonicalize` returns on Windows. Taking the lease under the verbatim
    // spelling would hash to a different key, so the conflict would never be seen.
    let root = dunce::canonicalize(&root).unwrap();
    let holder = refact_app::daemon::lock::try_acquire_workspace_lease(
        &root,
        &refact_app::daemon::lock::WorkspaceLeaseInfo::for_current_process(
            4321,
            4322,
            "refact-lsp",
        ),
    )
    .unwrap();

    let entry = project_entry(root.clone(), "busy-project");
    let server = SupervisorServer::start(&dir, DaemonConfig::default(), None).await;
    let supervisor = &server.state.supervisor;
    let info = supervisor.ensure_worker(&entry).await.unwrap();
    let WorkerState::Failed {
        ref reason,
    } = info.state
    else {
        panic!("expected a failed worker, got {:?}", info.state);
    };
    assert!(reason.contains("workspace busy"), "reason was {reason}");
    assert!(info.pid.is_none());

    let busy = supervisor
        .workspace_busy(&entry.id)
        .expect("busy workspace must be recorded");
    assert_eq!(busy.project_id, entry.id);
    assert_eq!(busy.root, root);
    assert_eq!(busy.holder_pid, Some(std::process::id()));
    assert_eq!(busy.holder_http_port, Some(4321));
    assert!(busy.observed_at_ms > 0);
    assert_eq!(
        supervisor
            .busy_workspaces()
            .iter()
            .map(|row| row.project_id.clone())
            .collect::<Vec<_>>(),
        vec![entry.id.clone()]
    );

    tokio::time::sleep(Duration::from_millis(600)).await;
    let still = supervisor.worker_info(&entry.id).await.unwrap();
    assert!(
        matches!(still.state, WorkerState::Failed { .. }),
        "busy project must not enter a restart loop, got {:?}",
        still.state
    );
    assert!(still.pid.is_none());

    drop(holder);
    let recovered = supervisor.ensure_worker(&entry).await.unwrap();
    assert_eq!(recovered.state, WorkerState::Ready);
    assert!(supervisor.workspace_busy(&entry.id).is_none());
    assert!(supervisor.busy_workspaces().is_empty());

    supervisor.stop_all().await;
}
