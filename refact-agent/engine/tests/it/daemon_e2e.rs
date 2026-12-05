//! Real daemon/worker E2E suite.
//!
//! Run with:
//! `REFACT_SKIP_GUI_BUILD=1 cargo build --bin refact && REFACT_DAEMON_E2E=1 PYTHON3=python3 REFACT_SKIP_GUI_BUILD=1 cargo test --test it -- daemon_e2e:: --ignored --nocapture --test-threads=1`
//!
//! These five tests are ignored by default and require `REFACT_DAEMON_E2E=1` when explicitly run.
//! The owned runner needs the compiled daemon and Python 3. Tests set `REFACT_DAEMON_DIR` and `HOME` per process so
//! daemon state, config, worker logs, and engine user dirs stay inside a temp directory.

use std::time::Duration;

use chrono::{Datelike, Timelike, Utc};
use crate::e2e_helpers::{
    e2e_enabled, make_project, read_json_file, watch_file, DaemonProcess, E2eDirs, TestBus,
};
use refact_runtime_api::event_bus::{Scope, Topic};
use serde_json::{json, Value};

fn future_minute_cron(offset_secs: i64) -> (String, u64) {
    let tz = refact_lsp::scheduler::scheduler_timezone();
    let target = Utc::now().with_timezone(&tz) + chrono::Duration::seconds(offset_secs);
    let target = target
        .with_second(0)
        .and_then(|dt| dt.with_nanosecond(0))
        .unwrap()
        + chrono::Duration::minutes(1);
    let cron = format!(
        "{} {} {} {} *",
        target.minute(),
        target.hour(),
        target.day(),
        target.month()
    );
    (cron, target.timestamp_millis() as u64)
}

fn past_minute_cron() -> (String, u64, u64) {
    let tz = refact_lsp::scheduler::scheduler_timezone();
    let target = (Utc::now().with_timezone(&tz) - chrono::Duration::minutes(1))
        .with_second(0)
        .and_then(|dt| dt.with_nanosecond(0))
        .unwrap();
    let created = target - chrono::Duration::minutes(1);
    let cron = format!(
        "{} {} {} {} *",
        target.minute(),
        target.hour(),
        target.day(),
        target.month()
    );
    (
        cron,
        created.timestamp_millis() as u64,
        target.timestamp_millis() as u64,
    )
}

fn fake_worker_cmd() -> Option<String> {
    let python = std::env::var("PYTHON3").unwrap_or_else(|_| "python3".to_string());
    if std::process::Command::new(&python)
        .arg("--version")
        .output()
        .is_err()
    {
        return None;
    }
    let script = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fake_worker.py");
    Some(shell_words::join([
        python.as_str(),
        script.to_string_lossy().as_ref(),
    ]))
}

fn durable_task(cron: &str, created_at_ms: u64, chat_id: &str) -> Value {
    json!({
        "id": "cron_e2e_once",
        "cron": cron,
        "prompt": "durable cron e2e prompt",
        "description": "durable cron e2e",
        "recurring": false,
        "durable": true,
        "created_at_ms": created_at_ms,
        "chat_id": chat_id,
        "mode": "agent",
        "last_fired_at_ms": null,
        "fire_count": 0,
        "auto_expire_after_ms": 0
    })
}

fn write_minimal_trajectory(project_root: &std::path::Path, chat_id: &str) {
    let dir = project_root.join(".refact").join("trajectories");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(format!("{chat_id}.json")),
        serde_json::to_vec_pretty(&json!({
            "id": chat_id,
            "title": "Cron E2E",
            "model": "",
            "mode": "agent",
            "tool_use": "agent",
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
            "messages": [
                {"role": "user", "content": "seed cron session"}
            ]
        }))
        .unwrap(),
    )
    .unwrap();
}

fn write_durable_task(project_root: &std::path::Path, task: &Value) -> std::path::PathBuf {
    let path = project_root.join(".refact").join("scheduled_tasks.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, serde_json::to_vec_pretty(&json!([task])).unwrap()).unwrap();
    path
}

async fn open_project(daemon: &DaemonProcess, root: &std::path::Path) -> Value {
    let response = daemon
        .post_json(
            "/daemon/v1/projects/open",
            json!({
                "root": root.to_string_lossy(),
                "client_kind": "e2e",
                "settings": {
                    "ast": false,
                    "vecdb": false,
                    "ast_max_files": 0,
                    "vecdb_max_files": 0
                }
            }),
        )
        .await;
    assert!(
        response.status().is_success(),
        "open returned {}",
        response.status()
    );
    let project = response.json::<Value>().await.unwrap();
    assert!(project["project_id"]
        .as_str()
        .is_some_and(|id| !id.is_empty()));
    project
}

async fn snapshot_where(
    bus: &mut TestBus,
    topic: Topic,
    timeout: Duration,
    predicate: impl Fn(&Value) -> bool,
) -> Value {
    tokio::time::timeout(timeout, async {
        loop {
            let (actual, value) = bus.next_snapshot().await.expect("event-bus snapshot");
            if actual == topic && predicate(&value) {
                return value;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {topic:?} snapshot"))
}

fn active_workers(workers: &Value) -> usize {
    workers
        .as_array()
        .expect("daemon.workers rows")
        .iter()
        .filter(|row| row["state"] != "stopped")
        .count()
}

async fn assert_project_worker_ready(daemon: &DaemonProcess, project_id: &str) {
    let mut bus = daemon.project_bus(project_id).await;
    let scope = Scope::project(project_id);
    bus.replace(&[
        (Topic::WorkerHealth, scope.clone()),
        (Topic::EngineIdentity, scope),
    ])
    .await
    .unwrap();
    let (mut health, mut identity) = (None, None);
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let (topic, payload) = bus.next_snapshot().await.expect("project bus snapshot");
            match topic {
                Topic::WorkerHealth => health = (payload["state"] == "ready").then_some(payload),
                Topic::EngineIdentity => identity = Some(payload),
                _ => {}
            }
            if let (Some(health), Some(identity)) = (&health, &identity) {
                assert_eq!(identity["kind"], "worker");
                assert_eq!(identity["project_id"], project_id);
                assert!(identity["instance_id"]
                    .as_str()
                    .is_some_and(|id| !id.is_empty()));
                assert_eq!(health["instance_id"], identity["instance_id"]);
                break;
            }
        }
    })
    .await
    .expect("same worker identity and ready health visible through daemon");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires owned daemon E2E runner"]
async fn packaged_cli_daemon_serves_embedded_skills_without_installing() {
    assert!(e2e_enabled());
    let dirs = E2eDirs::new();
    dirs.write_daemon_config(1800);
    let project = make_project("embedded-skills");
    let daemon = DaemonProcess::start(&dirs).await;
    let opened = open_project(&daemon, project.path()).await;
    let project_id = opened["project_id"].as_str().unwrap();
    let ext = format!("/p/{project_id}/v1/ext");
    let registry: Value = daemon.get(&format!("{ext}/registry")).await
        .error_for_status().unwrap().json().await.unwrap();
    let python = "builtin:capability:refact-python-code-mode";
    let row = registry["skills"].as_array().unwrap().iter()
        .find(|row| row["name"] == python).expect("embedded Code Mode capability");
    assert_eq!(row["source"], "builtin_refact");
    assert_eq!(row["scope"], "builtin");
    assert_eq!(row["read_only"], true);
    assert_eq!(row["file_path"], "");
    assert!(row.get("body").is_none());
    let detail: Value = daemon.get(&format!("{ext}/skills/{python}")).await
        .error_for_status().unwrap().json().await.unwrap();
    assert_eq!(detail["source"], "builtin_refact");
    assert!(detail["body"].as_str().unwrap().contains("tools()"));
    let create = daemon.post_json(&format!("{ext}/skills"), json!({
        "name": python, "description": "Cannot replace a shipped guide", "body": "override"
    })).await;
    assert_eq!(create.status(), reqwest::StatusCode::BAD_REQUEST);
    assert!(!project.path().join(".refact/skills").join(python).exists());
    assert!(!project.path().join(".refact/skills/refact-python-code-mode").exists());
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires owned daemon E2E runner"]
async fn real_worker_smoke_lifecycle_through_daemon() {
    assert!(
        e2e_enabled(),
        "set REFACT_DAEMON_E2E=1 and build the refact binary before running owned daemon E2E tests"
    );
    let dirs = E2eDirs::new();
    dirs.write_daemon_config(1800);
    let project = make_project("daemon-smoke");
    let mut daemon = DaemonProcess::start(&dirs).await;

    let opened = open_project(&daemon, project.path()).await;
    let project_id = opened["project_id"].as_str().unwrap().to_string();
    assert_eq!(opened["worker"]["state"], "ready");

    assert_project_worker_ready(&daemon, &project_id).await;
    daemon
        .bus
        .replace(&[(Topic::DaemonWorkers, Scope::Daemon)])
        .await
        .unwrap();
    let workers = snapshot_where(
        &mut daemon.bus,
        Topic::DaemonWorkers,
        Duration::from_secs(30),
        |_| true,
    )
    .await;
    assert_eq!(active_workers(&workers), 1);

    let stopped = daemon
        .post_json(&format!("/daemon/v1/projects/{project_id}/stop"), json!({}))
        .await;
    assert!(
        stopped.status().is_success(),
        "stop returned {}",
        stopped.status()
    );
    let workers = snapshot_where(
        &mut daemon.bus,
        Topic::DaemonWorkers,
        Duration::from_secs(30),
        |rows| active_workers(rows) == 0,
    )
    .await;
    assert_eq!(active_workers(&workers), 0);

    daemon.shutdown().await;
}

// Only control-plane reads are allowed until the restarted daemon proves cron wake.
async fn wait_for_cold_cron_worker(
    daemon: &mut DaemonProcess,
    project_id: &str,
    old_pid: u64,
    task_id: &str,
    timeout: Duration,
    expect_cron_pending: bool,
) {
    daemon
        .bus
        .replace(&[
            (Topic::DaemonEvents, Scope::Daemon),
            (Topic::DaemonWorkers, Scope::Daemon),
            (Topic::DaemonProjects, Scope::Daemon),
        ])
        .await
        .unwrap();
    tokio::time::timeout(timeout, async {
        let (mut woke, mut ready, mut project) = (false, false, None);
        loop {
            let (topic, value) = daemon
                .bus
                .next_snapshot()
                .await
                .expect("cold cron bus snapshot");
            let rows = value.as_array().expect("daemon topic rows");
            match topic {
                // A restarted daemon has a fresh in-memory event bus; disk history is not replayed.
                Topic::DaemonEvents => {
                    woke |= rows.iter().any(|event| {
                        event["kind"] == "cron_wake"
                            && event["project_id"] == project_id
                            && event["payload"]["task_id"] == task_id
                    })
                }
                Topic::DaemonWorkers => {
                    ready = rows.iter().any(|row| {
                        row["project_id"] == project_id
                            && row["state"] == "ready"
                            && row["pid"].as_u64().is_some_and(|pid| pid != old_pid)
                            && (!expect_cron_pending || row["cron_next_fire_ms"].as_u64().is_some())
                    }) && (!expect_cron_pending || active_workers(&value) == 1);
                }
                Topic::DaemonProjects => {
                    project = rows.iter().find(|row| row["id"] == project_id).cloned()
                }
                other => panic!("unexpected cold cron topic {other:?}"),
            }
            if let Some(project) = project.as_ref().filter(|_| woke && ready) {
                assert_eq!(project["automation_suspended"], false);
                break;
            }
        }
    })
    .await
    .expect("exact cron wake, matching restarted worker, and project state");
}

async fn ready_worker_cron_rows(daemon: &DaemonProcess, project_id: &str) -> Vec<Value> {
    // This public projection opens the durable store, not a strict read-only observer.
    // Call only while readiness is already independently proven; never use it to wake.
    let response = daemon
        .get(&format!("/p/{project_id}/v1/scheduler/cron"))
        .await;
    assert!(response.status().is_success());
    response.json().await.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires owned daemon E2E runner"]
async fn durable_cron_fires_without_clients_attached() {
    assert!(
        e2e_enabled(),
        "set REFACT_DAEMON_E2E=1 and build the refact binary before running owned daemon E2E tests"
    );
    let dirs = E2eDirs::new();
    dirs.write_daemon_config(1800);
    let project = make_project("daemon-cron");
    let chat_id = "cron-e2e-chat";
    write_minimal_trajectory(project.path(), chat_id);
    let (cron, target_ms) = future_minute_cron(75);
    let created_at_ms = (Utc::now() - chrono::Duration::minutes(1)).timestamp_millis() as u64;
    let tasks_path =
        write_durable_task(project.path(), &durable_task(&cron, created_at_ms, chat_id));
    let fixture_bytes = std::fs::read(&tasks_path).unwrap();
    let daemon = DaemonProcess::start(&dirs).await;
    let opened = open_project(&daemon, project.path()).await;
    assert_eq!(opened["worker"]["state"], "ready");
    let project_id = opened["project_id"].as_str().unwrap().to_string();
    let old_pid = opened["worker"]["pid"].as_u64().unwrap();
    let baseline = ready_worker_cron_rows(&daemon, &project_id).await;
    let baseline = baseline
        .iter()
        .find(|row| row["id"] == "cron_e2e_once")
        .expect("known migrated fixture must exist before firing");
    assert_eq!(baseline["fire_count"], 0);
    assert!(baseline["last_fired_at_ms"].is_null());
    let backup = tasks_path.with_file_name("scheduled_tasks.migrated.json");
    assert!(
        !tasks_path.exists(),
        "real worker retires legacy JSON authority"
    );
    assert_eq!(std::fs::read(&backup).unwrap(), fixture_bytes);

    // Daemon shutdown kills its workers but does NOT persist an explicit project-stop fence.
    daemon.shutdown().await;
    assert!(
        (Utc::now().timestamp_millis() as u64) < target_ms,
        "setup missed scheduled occurrence"
    );
    let trajectory = project
        .path()
        .join(".refact/trajectories")
        .join(format!("{chat_id}.json"));
    let (_watch, mut changes) = watch_file(&trajectory);
    let mut daemon = DaemonProcess::start(&dirs).await;
    wait_for_cold_cron_worker(
        &mut daemon,
        &project_id,
        old_pid,
        "automation",
        Duration::from_secs(120),
        false,
    )
    .await;

    // One-shot rows are removed on fire. Empty schedules alone are NEVER evidence of firing:
    // require the exact delivered cron event from the persisted fixture trajectory as well.
    tokio::time::timeout(Duration::from_secs(150), async {
        loop {
            if let Some(saved) = read_json_file(&trajectory).await {
                if saved["messages"].as_array().is_some_and(|messages| {
                    messages.iter().any(|message| {
                        let event = &message["event"];
                        event["subkind"] == "cron_fire"
                            && event["payload"]["task_id"] == "cron_e2e_once"
                            && event["payload"]["recurring"] == false
                    })
                }) {
                    let remaining_ms =
                        target_ms.saturating_sub(Utc::now().timestamp_millis() as u64);
                    tokio::time::sleep(Duration::from_millis(remaining_ms)).await;
                    break;
                }
            }
            changes.changed().await.expect("trajectory watcher closed");
        }
    })
    .await
    .expect("exact cron delivery in the persisted trajectory");
    let rows = ready_worker_cron_rows(&daemon, &project_id).await;
    assert!(
        rows.iter()
            .find(|row| row["id"] == "cron_e2e_once")
            .map(|row| row["fire_count"].as_u64().unwrap_or_default() >= 1)
            .unwrap_or(true),
        "known job must have fired or been removed after exact delivery"
    );
    assert_eq!(std::fs::read(&backup).unwrap(), fixture_bytes);
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires owned daemon E2E runner"]
async fn past_due_durable_cron_wakes_dead_worker_without_clients() {
    assert!(
        e2e_enabled(),
        "set REFACT_DAEMON_E2E=1 and build the refact binary before running owned daemon E2E tests"
    );
    let worker_cmd = fake_worker_cmd().expect(
        "install Python 3 and set PYTHON3 to its executable for the owned fake-worker fixture",
    );
    let dirs = E2eDirs::new();
    dirs.write_daemon_config(1800);
    let project = make_project("daemon-cron-past-due");
    let chat_id = "cron-e2e-past-due-chat";
    write_minimal_trajectory(project.path(), chat_id);
    let (cron, created_at_ms, target_ms) = past_minute_cron();
    assert!(target_ms < Utc::now().timestamp_millis() as u64);
    let tasks_path =
        write_durable_task(project.path(), &durable_task(&cron, created_at_ms, chat_id));
    let fixture_bytes = std::fs::read(&tasks_path).unwrap();
    let mtime_before = std::fs::metadata(&tasks_path).unwrap().modified().unwrap();
    let env = [
        ("REFACT_DAEMON_WORKER_CMD", worker_cmd.as_str()),
        ("REFACT_DAEMON_SUPERVISOR_BACKOFF_MS", "1"),
    ];
    let daemon = DaemonProcess::start_with_extra_env(&dirs, &env).await;
    let opened = open_project(&daemon, project.path()).await;
    assert_eq!(opened["worker"]["state"], "ready");
    let project_id = opened["project_id"].as_str().unwrap().to_string();
    let old_pid = opened["worker"]["pid"].as_u64().unwrap();
    daemon.shutdown().await;
    let mut daemon = DaemonProcess::start_with_extra_env(&dirs, &env).await;
    wait_for_cold_cron_worker(
        &mut daemon,
        &project_id,
        old_pid,
        "cron_e2e_once",
        Duration::from_secs(75),
        true,
    )
    .await;
    assert_eq!(
        std::fs::read(&tasks_path).unwrap(),
        fixture_bytes,
        "fake-worker e2e proves wake only; real worker owns migration and firing"
    );
    assert_eq!(
        std::fs::metadata(&tasks_path).unwrap().modified().unwrap(),
        mtime_before
    );
    let rows: Vec<Value> = serde_json::from_slice(&fixture_bytes).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], "cron_e2e_once");
    assert_eq!(rows[0]["fire_count"], 0);
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires owned daemon E2E runner"]
async fn worker_lsp_tcp_accepts_two_clients_concurrently() {
    assert!(
        e2e_enabled(),
        "set REFACT_DAEMON_E2E=1 and build the refact binary before running owned daemon E2E tests"
    );
    let dirs = E2eDirs::new();
    dirs.write_daemon_config(1800);
    let project = make_project("daemon-lsp");
    let daemon = DaemonProcess::start(&dirs).await;
    let opened = open_project(&daemon, project.path()).await;
    let lsp_port = opened["worker"]["lsp_port"].as_u64().unwrap();

    let (first, second) = tokio::join!(
        crate::e2e_helpers::lsp_initialize(lsp_port, 1),
        crate::e2e_helpers::lsp_initialize(lsp_port, 2)
    );
    assert_eq!(first["id"], 1);
    assert!(first.get("result").is_some(), "first response: {first}");
    assert_eq!(second["id"], 2);
    assert!(second.get("result").is_some(), "second response: {second}");

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires owned daemon E2E runner"]
async fn idle_stop_then_proxy_rewakes_worker() {
    assert!(
        e2e_enabled(),
        "set REFACT_DAEMON_E2E=1 and build the refact binary before running owned daemon E2E tests"
    );
    let dirs = E2eDirs::new();
    dirs.write_daemon_config(5);
    let project = make_project("daemon-idle");
    let mut daemon = DaemonProcess::start(&dirs).await;
    let opened = open_project(&daemon, project.path()).await;
    let project_id = opened["project_id"].as_str().unwrap().to_string();
    let first_pid = opened["worker"]["pid"]
        .as_u64()
        .expect("initial worker PID");
    daemon
        .bus
        .replace(&[(Topic::DaemonWorkers, Scope::Daemon)])
        .await
        .unwrap();
    snapshot_where(
        &mut daemon.bus,
        Topic::DaemonWorkers,
        Duration::from_secs(90),
        |rows| active_workers(rows) == 0,
    )
    .await;

    // Observing the bus cannot wake the worker. A retained project command must traverse the proxy.
    let root =
        reqwest::Url::from_directory_path(dunce::canonicalize(project.path()).unwrap()).unwrap();
    let response = daemon
        .post_json(
            &format!("/p/{project_id}/v1/lsp-initialize"),
            json!({"project_roots": [root.as_str()]}),
        )
        .await;
    assert!(
        response.status().is_success(),
        "proxied LSP initialize returned {}",
        response.status()
    );
    assert_eq!(response.json::<Value>().await.unwrap()["success"], 1);

    let workers = snapshot_where(
        &mut daemon.bus,
        Topic::DaemonWorkers,
        Duration::from_secs(30),
        |rows| {
            active_workers(rows) == 1
                && rows
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|row| row["project_id"] == project_id && row["state"] == "ready")
        },
    )
    .await;
    let ready = workers
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["project_id"] == project_id)
        .unwrap();
    assert_ne!(
        ready["pid"].as_u64().expect("replacement worker PID"),
        first_pid
    );
    assert_project_worker_ready(&daemon, &project_id).await;

    daemon.shutdown().await;
}
