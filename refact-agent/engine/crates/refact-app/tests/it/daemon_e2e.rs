//! Real daemon/worker E2E suite.
//!
//! Run with:
//! `REFACT_SKIP_GUI_BUILD=1 cargo build --bin refact && REFACT_DAEMON_E2E=1 PYTHON3=python3 REFACT_SKIP_GUI_BUILD=1 cargo test --test it -- daemon_e2e:: --ignored --nocapture --test-threads=1`
//!
//! These tests are ignored by default and require `REFACT_DAEMON_E2E=1` when explicitly run.
//! The owned runner needs the compiled daemon and Python 3. Tests set `REFACT_DAEMON_DIR` and `HOME` per process so
//! daemon state, config, worker logs, and engine user dirs stay inside a temp directory.

use std::time::Duration;

use chrono::{Datelike, Timelike, Utc};
use crate::e2e_helpers::{
    e2e_enabled, make_project, read_json_file, watch_file, DaemonProcess, E2eDirs, TestBus,
};
use refact_runtime_api::event_bus::{Scope, Topic};
use serde_json::{json, Value};

#[cfg(target_os = "linux")]
#[path = "daemon_skill_code_mode.rs"]
mod skill_code_mode;

#[cfg(target_os = "linux")]
#[path = "daemon_skill_typed_workflows.rs"]
mod skill_typed_workflows;

#[cfg(target_os = "linux")]
#[path = "daemon_skill_portable_activation.rs"]
mod skill_portable_activation;

#[cfg(target_os = "linux")]
#[path = "daemon_acp.rs"]
mod acp;

/// CI accepts only a run of exactly the tests that it lists, so a new one has to be added there.
#[test]
fn ci_lists_every_test_of_this_suite() {
    let suite = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["daemon_e2e::", "--ignored", "--list"])
        .output()
        .unwrap();
    let suite = String::from_utf8(suite.stdout).unwrap();
    let tests: Vec<_> = suite
        .lines()
        .filter_map(|line| line.strip_prefix("daemon_e2e::")?.strip_suffix(": test"))
        .collect();
    assert!(!tests.is_empty(), "{suite}");
    let list = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../../tools/dev/ci_tests.py"
    );
    let listed = std::fs::read_to_string(list).unwrap();
    let is_missing = |test: &&str| !listed.contains(&format!("'{test}',"));
    let missing: Vec<_> = tests.into_iter().filter(is_missing).collect();
    assert_eq!(missing, [""; 0], "add them to DAEMON_E2E_TESTS in {list}");
}

fn future_minute_cron(offset_secs: i64) -> (String, u64) {
    let tz = refact_features::scheduler::scheduler_timezone();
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
    let tz = refact_features::scheduler::scheduler_timezone();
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
        .join("../..")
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
    let registry: Value = daemon
        .get(&format!("{ext}/registry"))
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let rows: Vec<_> = registry["skills"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["source"] == "builtin_refact")
        .collect();
    let expected = refact_skills::builtin::index();
    assert_eq!(rows.len(), expected.len());
    for embedded in expected {
        let row = rows
            .iter()
            .find(|row| row["name"] == embedded.id)
            .unwrap_or_else(|| panic!("missing embedded pack {}", embedded.id));
        assert_eq!(row["description"], embedded.description);
        assert_eq!(row["scope"], "builtin");
        assert_eq!(row["read_only"], true);
        assert_eq!(row["file_path"], "");
        assert!(row.get("body").is_none());
        let detail: Value = daemon
            .get(&format!("{ext}/skills/{}", embedded.id))
            .await
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(detail["source"], "builtin_refact");
        assert_eq!(
            detail["body"].as_str().unwrap().trim(),
            refact_skills::builtin::load_body(embedded.id)
                .unwrap()
                .trim()
        );
    }
    assert!(!project.path().join(".refact/skills").exists());
    let python = "builtin:capability:refact-python-code-mode";
    let row = registry["skills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == python)
        .expect("embedded Code Mode capability");
    assert_eq!(row["source"], "builtin_refact");
    assert_eq!(row["scope"], "builtin");
    assert_eq!(row["read_only"], true);
    assert_eq!(row["file_path"], "");
    assert!(row.get("body").is_none());
    let detail: Value = daemon
        .get(&format!("{ext}/skills/{python}"))
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(detail["source"], "builtin_refact");
    assert!(detail["body"].as_str().unwrap().contains("tools()"));
    let create = daemon
        .post_json(
            &format!("{ext}/skills"),
            json!({
                "name": python, "description": "Cannot replace a shipped guide", "body": "override"
            }),
        )
        .await;
    assert_eq!(create.status(), reqwest::StatusCode::BAD_REQUEST);
    assert!(!project.path().join(".refact/skills").join(python).exists());
    assert!(!project
        .path()
        .join(".refact/skills/refact-python-code-mode")
        .exists());
    daemon.shutdown().await;
}

/// The Skills UI's real HTTP path through the daemon and its owned project worker.
/// The configured registry is a local fake marketplace, not a public catalog or
/// a network transport substitute. One pack verifies install visibility and
/// update; the other is enabled, called with approval in Code Mode, and saved.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires owned daemon E2E runner and atomic directory exchange"]
async fn daemon_skill_marketplace_review_install_save_and_update() {
    use axum::{
        body::Bytes,
        http::{Method, Uri},
        response::IntoResponse,
        Router,
    };
    use refact_runtime_api::event_bus::DataType;
    use std::{collections::BTreeMap, fs, net::TcpListener, path::Path};
    use tokio::sync::{mpsc, oneshot};

    const WAIT: Duration = Duration::from_secs(20);
    const USER_MESSAGE: &str = "Run the owned Marketplace echo fixture.";
    const FINAL_REPLY: &str = "Owned Marketplace echo finished.";
    const TOOL_CALL: &str = "marketplace-echo-call";
    const LABEL: &str = "owned-marketplace-echo-value";
    const SNAPSHOT_MARKER: &str = "WORKER-SKILL-worker-snapshot-V1";

    #[derive(Debug)]
    struct ProviderRequest {
        method: Method,
        uri: Uri,
        body: Bytes,
        reply: oneshot::Sender<Value>,
    }

    async fn next_request(
        rx: &mut mpsc::UnboundedReceiver<ProviderRequest>,
        phase: &str,
    ) -> (Value, oneshot::Sender<Value>) {
        let request = tokio::time::timeout(WAIT, rx.recv())
            .await
            .unwrap_or_else(|_| panic!("no provider request {phase}"))
            .expect("owned provider must remain available");
        assert_eq!(request.method, Method::POST, "{request:?}");
        assert_eq!(request.uri.path(), "/v1/chat/completions", "{request:?}");
        let body = serde_json::from_slice(&request.body)
            .unwrap_or_else(|err| panic!("invalid provider request {phase}: {err}: {request:?}"));
        (body, request.reply)
    }

    async fn provider_silent(rx: &mut mpsc::UnboundedReceiver<ProviderRequest>, phase: &str) {
        if let Ok(request) = tokio::time::timeout(Duration::from_millis(100), rx.recv()).await {
            panic!("expected provider silence {phase}: {request:?}");
        }
    }

    async fn thread_delta(
        bus: &mut TestBus,
        kind: &str,
        predicate: impl Fn(&Value) -> bool,
    ) -> Value {
        tokio::time::timeout(WAIT, async {
            loop {
                let record = bus.next_data().await.expect("chat thread data");
                assert_ne!(record.data_type, DataType::Gap, "{record:?}");
                if record.data_type == DataType::Delta
                    && record.payload["type"] == kind
                    && predicate(&record.payload)
                {
                    return record.payload;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("missing chat thread delta: {kind}"))
    }

    fn write(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
        fn walk(base: &Path, dir: &Path, files: &mut BTreeMap<String, Vec<u8>>) {
            for entry in fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                if entry.file_type().unwrap().is_dir() {
                    walk(base, &path, files);
                } else {
                    assert!(entry.file_type().unwrap().is_file());
                    files.insert(
                        path.strip_prefix(base).unwrap().to_str().unwrap().into(),
                        fs::read(&path).unwrap(),
                    );
                }
            }
        }
        let mut files = BTreeMap::new();
        walk(root, root, &mut files);
        files
    }

    async fn value(response: reqwest::Response) -> Value {
        let status = response.status();
        let path = response.url().path().to_owned();
        let raw = response.text().await.unwrap();
        let body: Value = serde_json::from_str(&raw)
            .unwrap_or_else(|error| panic!("HTTP {status} at {path}: {error}: {raw}"));
        assert!(status.is_success(), "HTTP {status} at {path}: {body}");
        body
    }

    fn approval(staged: &Value) -> Value {
        assert!(staged["stage_id"].is_string());
        assert!(staged["review"]["digest"].is_string());
        json!({"stage_id": staged["stage_id"], "digest": staged["review"]["digest"]})
    }

    fn manifest(name: &str, version: &str) -> String {
        format!("---\nname: {name}\ndescription: Fixture for {name}\n---\nWORKER-SKILL-{name}-{version}\n")
    }

    assert!(e2e_enabled());
    let dirs = E2eDirs::new();
    dirs.write_daemon_config(1800);
    let project = make_project("worker-skill-marketplace");
    let root = project.path();
    let registry = root.join("registry");
    let installed = root.join(".refact/skills");
    let names = ["worker-install", "worker-snapshot"];
    let entries = names.map(|name| {
        let pack = registry.join(name);
        write(&pack.join("SKILL.md"), &manifest(name, "V1"));
        write(
            &pack.join("references/obsolete.md"),
            "reviewed companion V1",
        );
        if name == names[1] {
            let schema = json!({"type":"object", "additionalProperties":false,
                "required":["label"], "properties":{"label":{"type":"string"}}});
            write(
                &pack.join("tools.json"),
                &json!({"schema_version":1,"tools":[{
                    "id":"fixture/echo@v1", "description":"Echo a fixture label",
                    "entrypoint":"echo.py", "input_schema":schema, "output_schema":schema,
                    "limits":{"timeout_ms":3000,"max_input_bytes":256,"max_output_bytes":256}
                }]})
                .to_string(),
            );
            write(&pack.join("echo.py"), "ARGS\n");
        }
        // This would make an observable file if run. It is never invoked.
        let sentinel = root.join(format!("{name}-ran"));
        write(
            &pack.join("scripts/no_run.py"),
            &format!("from pathlib import Path\nPath({sentinel:?}).touch()\n"),
        );
        json!({"id": name, "name": name, "description": "Worker fixture",
               "path": name})
    });
    write(
        &registry.join("marketplace.json"),
        &json!({"name": "Fixture Registry", "skills": entries}).to_string(),
    );
    let bundled: Value = serde_json::from_str(include_str!(
        "../../../../src/yaml_configs/extensions_marketplace_sources.json"
    ))
    .unwrap();
    let mut sources = bundled["sources"].as_array().unwrap().clone();
    // Listing may warm enabled remote sources before filtering by source ID.
    for source in &mut sources {
        source["enabled"] = json!(false);
    }
    sources.push(json!({"id":"fixture-registry", "label":"Fixture Registry",
        "enabled":true, "builtin":false, "removable":true,
        "source_kind":"user_github", "repo_url":registry,
        "supported_kinds":["skill"], "parser_mode":"manifest"}));
    let config = dirs.home_dir.join(".config");
    write(
        &config.join("refact/extensions_marketplace_sources.json"),
        &json!({"sources": sources}).to_string(),
    );
    let env = [
        ("REFACT_DISABLE_SCHEDULER", "1"),
        ("REFACT_DAEMON_NO_UPGRADE", "1"),
        ("XDG_CONFIG_HOME", config.to_str().unwrap()),
        ("NO_PROXY", "127.0.0.1,localhost"),
        ("no_proxy", "127.0.0.1,localhost"),
    ];
    // One loopback receiver spans the whole test, including both daemon lifetimes.
    // Only the explicit Send consumes and answers the two expected wire requests.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let (provider_tx, mut provider_rx) = mpsc::unbounded_channel();
    // Observe even an unexpected HTTP method, path, or non-JSON body.
    let provider = Router::new().fallback(move |method: Method, uri: Uri, body: Bytes| {
        let provider_tx = provider_tx.clone();
        async move {
            let (reply, receive) = oneshot::channel();
            provider_tx
                .send(ProviderRequest {
                    method,
                    uri,
                    body,
                    reply,
                })
                .unwrap();
            let chunk = receive.await.unwrap();
            (
                [("content-type", "text/event-stream")],
                format!("data: {chunk}\n\ndata: [DONE]\n\n"),
            )
                .into_response()
        }
    });
    let server = tokio::spawn(
        axum::Server::from_tcp(listener)
            .unwrap()
            .serve(provider.into_make_service()),
    );
    write(
        &config.join("refact/providers.d/localstub.yaml"),
        &format!(
            concat!(
            "base_provider: custom\ndisplay_name: Local stub\nenabled: true\napi_key: local-only\n",
            "chat_endpoint: http://{}/v1/chat/completions\nwire_format: openai_chat_completions\n",
            "enabled_models: [fixture]\ncustom_models:\n  fixture:\n    n_ctx: 32768\n",
            "    supports_tools: true\n    max_output_tokens: 2048\n"
        ),
            address
        ),
    );
    let daemon = DaemonProcess::start_with_extra_env(&dirs, &env).await;
    let opened = open_project(&daemon, root).await;
    let project_id = opened["project_id"].as_str().unwrap();
    assert_project_worker_ready(&daemon, project_id).await;
    let api = format!("/p/{project_id}/v1");
    let market = format!("{api}/skills/marketplace");
    let create =
        |id: &str| json!({"client_request_id": id, "seed": {"model": "localstub/fixture"}});
    // A fixed title prevents a background title-generation request.
    let chat = value(
        daemon
            .post_json(
                &format!("{api}/chats"),
                json!({
                    "client_request_id": "skills-main", "title": "Owned Marketplace fixture",
                    "seed": {"model": "localstub/fixture", "code_mode_enabled": true}
                }),
            )
            .await,
    )
    .await;
    let other = value(
        daemon
            .post_json(&format!("{api}/chats"), create("skills-other"))
            .await,
    )
    .await;
    let chat_id = chat["chat_id"].as_str().unwrap();
    let temp = format!("{api}/skills/temporary/{chat_id}");
    let other_temp = format!(
        "{api}/skills/temporary/{}",
        other["chat_id"].as_str().unwrap()
    );

    let q = format!("{market}?source=fixture-registry&q=worker-install");
    let initial = value(daemon.get(&q).await).await;
    assert_eq!(initial["items"].as_array().unwrap().len(), 1);
    assert_eq!(initial["items"][0]["installed_scopes"], json!([]));
    let inspect = |name: &str| json!({"source": format!("marketplace:fixture-registry/{name}")});
    let inspected = value(
        daemon
            .post_json(&format!("{market}/inspect"), inspect(names[0]))
            .await,
    )
    .await;
    assert_eq!(inspected["verification"], "pack_validated_not_trusted");
    assert_eq!(inspected["results"][0]["installed"], false);
    let stage = value(
        daemon
            .post_json(
                &format!("{market}/stage"),
                json!({
                    "source": inspect(names[0])["source"], "scope": "local",
                    "candidate_id": inspected["results"][0]["candidate_id"]
                }),
            )
            .await,
    )
    .await;
    assert!(stage["review"].to_string().contains("scripts/no_run.py"));
    assert!(!installed.exists());
    assert_eq!(value(daemon.get(&temp).await).await, json!([]));
    let mut bad = approval(&stage);
    bad["digest"] = json!("0".repeat(64));
    assert_eq!(
        daemon
            .post_json(&format!("{market}/install"), bad)
            .await
            .status(),
        409
    );
    assert_eq!(value(daemon.get(&q).await).await["items"], initial["items"]);
    assert!(!installed.exists());
    let installed_approval = approval(&stage);
    value(
        daemon
            .post_json(&format!("{market}/install"), installed_approval.clone())
            .await,
    )
    .await;
    assert_eq!(
        value(daemon.get(&q).await).await["items"][0]["installed_scopes"],
        json!(["local"])
    );
    assert_eq!(value(daemon.get(&temp).await).await, json!([]));
    assert_eq!(
        daemon
            .post_json(&format!("{market}/install"), installed_approval)
            .await
            .status(),
        409
    );

    let staged = value(
        daemon
            .post_json(&format!("{temp}/stage"), inspect(names[1]))
            .await,
    )
    .await;
    let snapshot_origin = tree(&registry.join(names[1]));
    assert_eq!(value(daemon.get(&temp).await).await, json!([]));
    assert!(!installed.join(names[1]).exists());
    let enabled = value(
        daemon
            .post_json(&format!("{temp}/enable"), approval(&staged))
            .await,
    )
    .await;
    assert_eq!(enabled["saved"], false);
    assert_eq!(enabled["has_tools"], true);
    assert_eq!(enabled["tools_authorized"], false);
    assert_eq!(value(daemon.get(&other_temp).await).await, json!([]));
    assert!(!installed.join(names[1]).exists());
    let snapshot = json!({"stage_id": enabled["snapshot_id"], "digest": enabled["digest"]});
    assert_eq!(
        daemon
            .post_json(&format!("{other_temp}/stage-save"), snapshot.clone())
            .await
            .status(),
        409
    );
    assert_eq!(
        daemon
            .post_json(&format!("{other_temp}/tools"), snapshot.clone())
            .await
            .status(),
        409
    );
    let granted = value(
        daemon
            .post_json(&format!("{temp}/tools"), snapshot.clone())
            .await,
    )
    .await;
    assert_eq!(granted["tools_authorized"], true);
    assert_eq!(granted["revision"], enabled["revision"]);
    assert!(!installed.join(names[1]).exists());

    let mut bus = daemon.project_bus(project_id).await;
    bus.replace(&[(
        Topic::ChatThread,
        Scope::Project {
            project_id: project_id.into(),
            chat_id: Some(chat_id.into()),
            resource_id: None,
            variant: None,
        },
    )])
    .await
    .unwrap();
    snapshot_where(&mut bus, Topic::ChatThread, WAIT, |v| {
        v["type"] == "snapshot"
    })
    .await;
    provider_silent(
        &mut provider_rx,
        "through Marketplace review, install, enable and grant",
    )
    .await;

    let commands = format!("{api}/chats/{chat_id}/commands");
    value(
        daemon
            .post_json(
                &commands,
                json!({
                    "type":"user_message", "client_request_id":"marketplace-echo-send",
                    "content": USER_MESSAGE, "suppress_auto_enrichment": true
                }),
            )
            .await,
    )
    .await;
    let (first, reply) = next_request(&mut provider_rx, "after the explicit Code Mode Send").await;
    assert!(
        first["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| { m["role"] == "user" && m["content"] == USER_MESSAGE }),
        "{first}"
    );
    assert!(
        first["messages"].to_string().contains(SNAPSHOT_MARKER),
        "{first}"
    );
    let snapshot_id: uuid::Uuid = enabled["snapshot_id"].as_str().unwrap().parse().unwrap();
    let tool = format!(
        "temporary-{}:{}/fixture/echo@v1",
        snapshot_id.simple(),
        names[1]
    );
    let tools = first["tools"].as_array().unwrap();
    assert!(tools.iter().any(|t| t["function"]["name"] == "python"));
    assert!(!tools.iter().any(|t| {
        t["function"]["name"] == tool.as_str() || t["function"]["name"] == "skill_tool_call"
    }));
    let code = format!(
        "echo = await skill_tool_call(tool_name='{tool}', args={{'label':'{LABEL}'}})\necho['data']"
    );
    reply
        .send(json!({"choices":[{"index":0,"delta":{"tool_calls":[{
        "index":0,"id":TOOL_CALL,"type":"function",
        "function":{"name":"python","arguments":json!({"code":code}).to_string()}
    }]},"finish_reason":"tool_calls"}]}))
        .unwrap();

    let ask = thread_delta(&mut bus, "python_approval_requested", |_| true).await;
    let ask = &ask["request"];
    assert_eq!(ask["tool_name"], tool.as_str(), "{ask}");
    assert_eq!(ask["tool_call_id"], TOOL_CALL, "{ask}");
    assert_eq!(ask["needs_person"], true, "{ask}");
    assert!(ask["request_id"].is_string(), "{ask}");
    let args = json!({"label":LABEL});
    assert_eq!(
        serde_json::from_str::<Value>(ask["args_preview"].as_str().unwrap()).unwrap(),
        args
    );
    provider_silent(
        &mut provider_rx,
        "while the person-only echo decision is pending",
    )
    .await;
    assert_eq!(value(daemon.post_json(&commands, json!({
        "type":"python_approval_decision", "client_request_id":"marketplace-echo-approval",
        "request_id":ask["request_id"], "decision":"allow_once"
    })).await).await["status"], "ok");

    let (second, reply) = next_request(&mut provider_rx, "with the approved echo result").await;
    let result = second["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool" && m["tool_call_id"] == TOOL_CALL)
        .unwrap_or_else(|| panic!("missing echo result: {second}"));
    let text = result["content"].as_str().unwrap();
    assert!(!text.starts_with("Error:"), "{text}");
    let (_, rendered) = text
        .split_once("Result:\n")
        .unwrap_or_else(|| panic!("{text}"));
    let rendered = rendered.split("\n\n").next().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(rendered).unwrap(),
        args,
        "{text}"
    );
    reply
        .send(
            json!({"choices":[{"index":0,"delta":{"content":FINAL_REPLY},
        "finish_reason":"stop"}]}),
        )
        .unwrap();
    thread_delta(&mut bus, "message_added", |v| {
        v["message"]["role"] == "assistant" && v["message"]["content"] == FINAL_REPLY
    })
    .await;
    thread_delta(&mut bus, "runtime_updated", |v| v["state"] == "idle").await;
    drop(bus);
    assert!(!installed.join(names[1]).exists());

    // Mutate upstream before review of Save. The saved bytes must be the activated revision.
    write(
        &registry.join(names[1]).join("SKILL.md"),
        &manifest(names[1], "V2"),
    );
    let save = value(
        daemon
            .post_json(&format!("{temp}/stage-save"), snapshot)
            .await,
    )
    .await;
    assert!(!installed.join(names[1]).exists());
    let saved = value(
        daemon
            .post_json(&format!("{temp}/save"), approval(&save))
            .await,
    )
    .await;
    assert_eq!(saved["saved"], true);
    assert_eq!(saved["revision"], enabled["revision"]);
    let receipt = ".refact-skill-install.json";
    let mut saved_files = tree(&installed.join(names[1]));
    let saved_receipt = saved_files.remove(receipt).unwrap();
    assert_eq!(saved_files, snapshot_origin);
    assert_eq!(value(daemon.get(&other_temp).await).await, json!([]));
    daemon.shutdown().await;

    let daemon = DaemonProcess::start_with_extra_env(&dirs, &env).await;
    let opened = open_project(&daemon, root).await;
    assert_eq!(opened["project_id"], project_id);
    assert_project_worker_ready(&daemon, project_id).await;
    let chat = value(
        daemon
            .post_json(&format!("{api}/chats"), create("skills-restarted"))
            .await,
    )
    .await;
    let fresh_temp = format!(
        "{api}/skills/temporary/{}",
        chat["chat_id"].as_str().unwrap()
    );
    assert_eq!(value(daemon.get(&fresh_temp).await).await, json!([]));
    assert_eq!(
        fs::read(installed.join(names[1]).join(receipt)).unwrap(),
        saved_receipt
    );
    let update = format!("{api}/skills/update");
    for name in names {
        let target = installed.join(name);
        let upstream = registry.join(name);
        write(&target.join("local-edit.md"), "remove on approval");
        write(&target.join("SKILL.md"), &manifest(name, "LOCAL-DRIFT"));
        let baseline = tree(&target);
        let request = json!({"skill_id": name, "scope": "local"});
        write(&upstream.join("SKILL.md"), "not a skill");
        let invalid = value(
            daemon
                .post_json(&format!("{update}/stage"), request.clone())
                .await,
        )
        .await;
        assert_eq!(invalid["status"], "upstream_unavailable");
        assert_eq!(tree(&target), baseline);
        write(&upstream.join("SKILL.md"), &manifest(name, "V3"));
        fs::remove_file(upstream.join("references/obsolete.md")).unwrap();
        fs::remove_dir(upstream.join("references")).unwrap();
        let stale = value(
            daemon
                .post_json(&format!("{update}/stage"), request.clone())
                .await,
        )
        .await;
        write(&target.join("local-edit.md"), "edit raced with review");
        let raced = tree(&target);
        let mut decision = approval(&stale);
        decision["confirmed"] = json!(true);
        assert_eq!(
            daemon
                .post_json(&format!("{update}/decide"), decision)
                .await
                .status(),
            409
        );
        assert_eq!(tree(&target), raced);
        write(&target.join("local-edit.md"), "remove on approval");
        for confirmed in [false, true] {
            let plan = value(
                daemon
                    .post_json(&format!("{update}/stage"), request.clone())
                    .await,
            )
            .await;
            assert_eq!(plan["status"], "update_available");
            assert!(plan["review"]
                .to_string()
                .contains("references/obsolete.md"));
            assert!(plan["review"].to_string().contains("local-edit.md"));
            assert_eq!(tree(&target), baseline);
            let mut decision = approval(&plan);
            decision["confirmed"] = json!(confirmed);
            let outcome = value(
                daemon
                    .post_json(&format!("{update}/decide"), decision)
                    .await,
            )
            .await;
            if !confirmed {
                assert_eq!(outcome["status"], "cancelled");
                assert_eq!(tree(&target), baseline);
            } else {
                assert_eq!(outcome["status"], "updated");
                let mut updated = tree(&target);
                assert_ne!(updated.remove(receipt).unwrap(), baseline[receipt]);
                assert_eq!(updated, tree(&upstream));
            }
        }
        assert!(!root.join(format!("{name}-ran")).exists());
    }
    assert_eq!(value(daemon.get(&fresh_temp).await).await, json!([]));
    assert_eq!(
        daemon
            .post_json(&format!("{fresh_temp}/deactivate"), json!({}))
            .await
            .status(),
        404
    );
    daemon.shutdown().await;
    provider_silent(
        &mut provider_rx,
        "through Marketplace Save, restart and tracked update",
    )
    .await;
    server.abort();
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
