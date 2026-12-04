use super::*;
use axum::body::{Body, BoxBody};
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use hyper::body::HttpBody;
use refact_work_core::{CausalCause, CausalKind};
use serde_json::{json, Value};
use tower::ServiceExt;

const TOKEN: &str = "work-topics-test";

struct Fixture {
    app: AppState,
    router: axum::Router,
    dir: tempfile::TempDir,
    token: Option<&'static str>,
}

impl Fixture {
    async fn new(token: Option<&'static str>) -> Self {
        let dir = tempfile::tempdir_in(dunce::canonicalize(std::env::temp_dir()).unwrap()).unwrap();
        let mut gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        let config = &mut Arc::get_mut(&mut gcx).unwrap().cmdline;
        config.daemon_auth_token = token.map(str::to_owned);
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().into()];
        let app = AppState::from_gcx(gcx).await;
        let router = crate::http::routers::v1::make_v1_router(app.clone()).with_state(app.clone());
        Self {
            app,
            router,
            dir,
            token,
        }
    }

    async fn request(
        &self,
        method: &str,
        uri: &str,
        token: Option<&str>,
        observe: bool,
        body: Option<Value>,
    ) -> axum::response::Response {
        let mut request = Request::builder().method(method).uri(uri);
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        if observe {
            request = request.header("x-refact-observation", "1");
        }
        let body = match body {
            Some(body) => {
                request = request.header("content-type", "application/json");
                Body::from(body.to_string())
            }
            None => Body::empty(),
        };
        let mut request = request.body(body).unwrap();
        request.extensions_mut().insert(ConnectInfo(
            "127.0.0.1:7".parse::<std::net::SocketAddr>().unwrap(),
        ));
        self.router.clone().oneshot(request).await.unwrap()
    }

    async fn open(&self, observe: bool) -> Stream {
        let response = self
            .request("GET", "/event-bus", self.token, observe, None)
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let mut stream = Stream {
            body: response.into_body(),
            pending: String::new(),
            id: String::new(),
        };
        let hello = stream.next().await;
        assert_eq!(hello["type"], "hello");
        stream.id = hello["payload"]["connection_id"]
            .as_str()
            .unwrap()
            .to_owned();
        stream
    }

    fn key(&self, topic: Topic, chat: Option<&str>, variant: Option<&str>) -> TopicKey {
        keyed::scoped_key(&self.app.gcx, topic, chat, None, variant)
    }

    async fn install_models(&self) {
        let mut caps = crate::caps::CodeAssistantCaps::default();
        for id in ["trusted/model", "other/model"] {
            caps.chat_models.insert(
                id.into(),
                Arc::new(crate::caps::ChatModelRecord {
                    base: crate::caps::BaseModelRecord {
                        id: id.into(),
                        ..Default::default()
                    },
                    supports_tools: true,
                    supports_agent: true,
                    ..Default::default()
                }),
            );
        }
        crate::global_context::tests::install_stamped_caps(
            &self.app.gcx,
            Arc::new(caps),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .await;
    }

    async fn session(
        &self,
        id: &str,
        title: &str,
    ) -> Arc<tokio::sync::Mutex<crate::chat::types::ChatSession>> {
        let mut session = crate::chat::types::ChatSession::new(id.into());
        session.work_project_root = Some(self.dir.path().into());
        session.thread.title = title.into();
        session.thread.model = "other/model".into();
        let session = Arc::new(tokio::sync::Mutex::new(session));
        self.app
            .chat
            .sessions
            .write()
            .await
            .insert(id.into(), session.clone());
        session
    }

    async fn guard(&self, filename: &str) -> std::path::PathBuf {
        let path = self.dir.path().join(filename);
        std::fs::write(&path, "guarded source").unwrap();
        crate::privacy::save_privacy_policy(self.app.gcx.clone(), refact_privacy::PrivacyPolicy {
                zones: vec![refact_privacy::Zone {
                    name: "guarded".into(),
                    patterns: vec![path.to_string_lossy().into_owned()],
                    send_to: vec!["trusted".into()],
                }],
                ..Default::default()
            }).await.unwrap();
        path
    }

    async fn control(
        &self,
        stream: &Stream,
        keys: &[TopicKey],
        observe: bool,
        error: Option<&str>,
    ) {
        let response = self
            .request(
                "POST",
                "/event-bus/control",
                self.token,
                observe,
                Some(json!({"connection_id":stream.id,"request_id":1,"replace":keys})),
            )
            .await;
        let status = response.status();
        let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        if let Some(error) = error {
            assert_eq!(body, json!({"code":error}));
            assert_eq!(
                status,
                match error {
                    "unauthorized" | "revoked" => StatusCode::FORBIDDEN,
                    "not_found" => StatusCode::NOT_FOUND,
                    _ => StatusCode::BAD_REQUEST,
                }
            );
        } else {
            assert_eq!(status, StatusCode::OK, "{body}");
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.app.gcx.client_state.cancellation().cancel();
    }
}

struct Stream {
    body: BoxBody,
    pending: String,
    id: String,
}

impl Stream {
    async fn next(&mut self) -> Value {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(end) = self.pending.find("\n\n") {
                    let record: String = self.pending.drain(..end + 2).collect();
                    if let Some(data) = record.lines().find_map(|line| line.strip_prefix("data:")) {
                        break serde_json::from_str(data.trim()).unwrap();
                    }
                } else {
                    let bytes = self.body.data().await.expect("bus closed").unwrap();
                    self.pending.push_str(std::str::from_utf8(&bytes).unwrap());
                }
            }
        })
        .await
        .expect("bus frame expected")
    }

    async fn snapshot(&mut self, key: &TopicKey) -> Value {
        let key = serde_json::to_value(key).unwrap();
        loop {
            let frame = self.next().await;
            assert_ne!(frame["type"], "topic_error", "{frame}");
            if frame["topic"] == key["topic"]
                && frame["scope"] == key["scope"]
                && frame["type"] == "snapshot"
            {
                return frame["payload"].clone();
            }
        }
    }
}

fn trace(root: &str) -> String {
    keyed::encode_variant(
        "work-trace",
        &TraceSelector {
            root: root.into(),
            limit: None,
            cursor: None,
        },
    )
    .unwrap()
}

fn taxonomy() -> String {
    keyed::encode_variant(
        "org-taxonomy",
        &TaxonomySelector {
            kind: org::TaxonomyKind::Topics,
            limit: None,
            cursor: None,
        },
    )
    .unwrap()
}

fn topic_keys(f: &Fixture) -> [TopicKey; 5] {
    [
        f.key(Topic::WorkOverview, None, None),
        f.key(Topic::WorkCausal, None, Some(&trace("test:event"))),
        f.key(Topic::Attention, None, None),
        f.key(Topic::MetricsOverview, None, None),
        f.key(Topic::WorkspaceOrganization, None, Some(&taxonomy())),
    ]
}

#[tokio::test]
async fn bus_authorization_fails_closed_before_disclosure() {
    let f = Fixture::new(Some(TOKEN)).await;
    for token in [None, Some("wrong")] {
        let response = f.request("GET", "/event-bus", token, false, None).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
    let stream = f.open(false).await;
    for mut key in topic_keys(&f) {
        let Scope::Project {
            project_id, ..
        } = &mut key.scope
        else {
            unreachable!()
        };
        *project_id = "wrong-project".into();
        f.control(&stream, &[key], false, Some("unauthorized"))
            .await;
    }
    for (topic, variant) in [
        (Topic::WorkOverview, Some("bad")),
        (Topic::WorkCausal, None),
        (Topic::Attention, Some("bad")),
        (Topic::MetricsOverview, Some("bad")),
        (Topic::WorkspaceOrganization, Some("bad")),
    ] {
        f.control(
            &stream,
            &[f.key(topic, None, variant)],
            false,
            Some("invalid_scope"),
        )
        .await;
    }
    for (topic, variant) in [
        (Topic::WorkOverview, None),
        (Topic::WorkCausal, Some(trace("test:event"))),
        (Topic::MetricsOverview, None),
    ] {
        f.control(
            &stream,
            &[f.key(topic, Some("missing"), variant.as_deref())],
            false,
            Some("not_found"),
        )
        .await;
    }
    let observed = Fixture::new(None).await;
    let stream = observed.open(true).await;
    for key in topic_keys(&observed) {
        observed
            .control(&stream, &[key], true, Some("unauthorized"))
            .await;
    }
}

#[tokio::test]
async fn retired_passive_work_routes_return_404() {
    let f = Fixture::new(Some(TOKEN)).await;
    for (method, path) in [
        ("GET", "/work"),
        ("GET", "/work/guessed"),
        ("GET", "/work/wait-graph"),
        ("GET", "/work/causal"),
        ("GET", "/work/subscribe"),
        ("GET", "/work/causal/subscribe"),
        ("GET", "/attention"),
        ("GET", "/metrics"),
        ("GET", "/organization/taxonomy"),
        ("POST", "/organization/items"),
    ] {
        assert_eq!(
            f.request(method, path, f.token, false, None).await.status(),
            StatusCode::NOT_FOUND,
            "{method} /v1{path}"
        );
    }
}

#[serial_test::serial(runtime_settings)]
#[tokio::test]
async fn work_changes_on_session_publication_and_model_switch_without_polling() {
    let f = Fixture::new(Some(TOKEN)).await;
    f.install_models().await;
    let guarded = f.guard("denied-peer-secret.rs").await;
    let reader = f.session("work-reader", "reader title").await;
    let visible = f.session("work-open", "open title").await;
    let _denied = f.session("work-guarded", "denied peer title").await;
    crate::file_activity::record_read(
        Some("work-guarded"),
        &guarded,
        "guarded source",
        1,
        1,
        1,
        None,
    );
    let invalid_board = f.dir.path().join(".refact/tasks/hidden-board/board.yaml");
    std::fs::create_dir_all(invalid_board.parent().unwrap()).unwrap();
    std::fs::write(&invalid_board, "cards: [").unwrap();
    start(&f.app.gcx);
    let op_key = f.key(Topic::WorkOverview, None, None);
    let model_key = f.key(Topic::WorkOverview, Some("work-reader"), None);
    let mut operator = f.open(false).await;
    f.control(&operator, std::slice::from_ref(&op_key), false, None)
        .await;
    let mut model = f.open(false).await;
    f.control(&model, std::slice::from_ref(&model_key), false, None)
        .await;
    let operator = operator.snapshot(&op_key).await;
    let health = &operator["board_index_health"];
    assert_eq!(health["reason"], "parse");
    assert_eq!(health["coverage"], "partial");
    assert_eq!(health["unavailable"], true);
    assert_eq!(health["retry"], "backoff_or_source_change");
    assert!(health["retry_after_ms"].as_u64().unwrap() <= 1000);
    assert_eq!(health.as_object().unwrap().len(), 5);
    assert!(!health.to_string().contains("hidden-board"));
    let assert_redacted = |body: &Value| {
        assert_eq!(body["total"], 2, "{body}");
        assert!(body.get("board_index_health").is_none());
        assert!(body.get("degraded").is_none());
        for secret in [
            "denied peer title",
            "work-guarded",
            guarded.to_str().unwrap(),
            "hidden-board",
        ] {
            assert!(!body.to_string().contains(secret), "{secret}: {body}");
        }
    };
    let first = model.snapshot(&model_key).await;
    assert_redacted(&first);
    visible.lock().await.thread.title = "open retitle".into();
    f.app.chat.sessions.1.publish("work-open");
    loop {
        let changed = model.snapshot(&model_key).await;
        assert_redacted(&changed);
        if changed.to_string().contains("open retitle") {
            assert_ne!(changed["seq"], first["seq"]);
            break;
        }
    }
    reader.lock().await.thread.model = "trusted/model".into();
    f.app.chat.sessions.1.publish("work-reader");
    loop {
        let changed = model.snapshot(&model_key).await;
        if changed["total"] == 3 {
            assert_ne!(changed["snapshot_id"], first["snapshot_id"]);
            assert!(changed.to_string().contains("denied peer title"));
            break;
        }
        assert_redacted(&changed);
    }
}

#[serial_test::serial(runtime_settings)]
#[tokio::test]
async fn causal_updates_on_recording_and_redacts_guarded_path() {
    use crate::coordination::causal::{self, CausalEvent};
    let f = Fixture::new(Some(TOKEN)).await;
    f.install_models().await;
    let path = f.guard("causal-secret.rs").await.to_string_lossy().into_owned();
    f.session("causal-reader", "reader").await;
    let id = uuid::Uuid::new_v4();
    let root = format!("decision:{id}");
    let secret = format!("evidence:{id}");
    start(&f.app.gcx);
    let variant = trace(&root);
    let operator = f.key(Topic::WorkCausal, None, Some(&variant));
    let reader = f.key(Topic::WorkCausal, Some("causal-reader"), Some(&variant));
    let mut op = f.open(false).await;
    f.control(&op, std::slice::from_ref(&operator), false, None)
        .await;
    let mut model = f.open(false).await;
    f.control(&model, std::slice::from_ref(&reader), false, None)
        .await;
    assert_eq!(op.snapshot(&operator).await["total"], 0);
    assert_eq!(model.snapshot(&reader).await["total"], 0);
    causal::record(
        &f.app,
        CausalEvent::new(&secret, CausalKind::Evidence, "scope").with_paths(vec![path.clone()]),
    )
    .await;
    causal::record(
        &f.app,
        CausalEvent::new(&root, CausalKind::Decision, "scope")
            .caused_by(vec![CausalCause::Event(secret.clone())]),
    )
    .await;
    loop {
        let op = op.snapshot(&operator).await;
        if op["total"] == 2 {
            assert_eq!(op["root"], root);
            assert_eq!(op["events"][0]["event_id"], root);
            assert_eq!(op["events"][1]["event_id"], secret);
            assert_eq!(op["replay"]["reproduces_model_output"], false);
            assert!(op.to_string().contains(&path));
            break;
        }
    }
    loop {
        let model = model.snapshot(&reader).await;
        assert!(!model.to_string().contains(&path));
        if model["total"] == 1 {
            assert_eq!(model["complete"], false);
            assert_eq!(model["replay"]["finding_count"], 0);
            assert!(
                model.to_string().contains(&secret),
                "causal gap preserves its identity"
            );
            break;
        }
    }
}

#[serial_test::serial(coordination_metrics, runtime_settings)]
#[tokio::test]
async fn attention_metrics_and_organization_push_mutations() {
    use crate::attention::{AttentionRequest, AttentionScope};
    use crate::coordination::metrics::{Decision, Explanation};
    use refact_chat_api::question::QuestionKind;
    let f = Fixture::new(Some(TOKEN)).await;
    start(&f.app.gcx);
    let attention = f.key(Topic::Attention, None, None);
    let metrics = f.key(Topic::MetricsOverview, None, None);
    let taxonomy = f.key(Topic::WorkspaceOrganization, None, Some(&taxonomy()));
    let mut a = f.open(false).await;
    f.control(&a, std::slice::from_ref(&attention), false, None)
        .await;
    let mut m = f.open(false).await;
    f.control(&m, std::slice::from_ref(&metrics), false, None)
        .await;
    let mut o = f.open(false).await;
    f.control(&o, std::slice::from_ref(&taxonomy), false, None)
        .await;
    assert_eq!(a.snapshot(&attention).await["outstanding"], 0);
    assert!(m.snapshot(&metrics).await["entries"].is_array());
    assert_eq!(o.snapshot(&taxonomy).await["revision"], 0);
    f.app
        .attention()
        .join(
            AttentionRequest::new(
                AttentionScope::new("test-project", "public"),
                QuestionKind::UserInput,
                "agent",
                "operator",
                "Choose now?",
            ),
            "agent",
            chrono::Utc::now(),
        )
        .unwrap();
    let secret = "sk-live-ZZQ2ab3Ccd4Eef5Ggh6Iij7Kkl8M";
    crate::coordination::metrics::explain(Explanation::new(
        Decision::Denial,
        "denied",
        "test.policy",
        vec![("reason".into(), secret.into())],
    ));
    let response = f.request("POST", "/organization/apply", f.token, false, Some(json!({
        "expected_revision":0,"request_id":"bus-test","operations":[{"op":"create_topic","name":"Shipping"}]
    }))).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        a.snapshot(&attention).await["waiting"][0]["text"],
        "Choose now?"
    );
    loop {
        let data = m.snapshot(&metrics).await;
        assert!(!data.to_string().contains(secret));
        if data.to_string().contains("test.policy") {
            break;
        }
    }
    let data = o.snapshot(&taxonomy).await;
    assert_eq!(data["revision"], 1);
    assert_eq!(data["items"][0]["name"], "Shipping");
}

#[tokio::test]
async fn organization_inventory_uses_one_key_and_omits_foreign_items() {
    let f = Fixture::new(Some(TOKEN)).await;
    for index in 0..201 {
        let id = format!("inventory-{index}");
        f.session(&id, &id).await;
    }
    let foreign = f.session("foreign", "foreign").await;
    foreign.lock().await.work_project_root = Some(f.dir.path().join("foreign"));
    let child = f.session("linked-child", "child").await;
    child.lock().await.thread.parent_id = Some("inventory-0".into());
    start(&f.app.gcx);
    let key = f.key(Topic::WorkspaceOrganization, None, Some("org-assignments"));
    let mut stream = f.open(false).await;
    f.control(&stream, std::slice::from_ref(&key), false, None)
        .await;
    let page = stream.snapshot(&key).await;
    assert_eq!(page["assignments"].as_array().unwrap().len(), 201);
    assert_eq!(page["truncated"], false);
    assert_eq!(page["revision"], 0);
    assert!(!page.to_string().contains("foreign"));
    assert!(!page.to_string().contains("linked-child"));
    assert!(page.get("source_records").is_none());
}

#[test]
fn board_reconcile_due_retry_is_served_with_continuous_fresh_work() {
    let now = tokio::time::Instant::now();
    let a = (PathBuf::from("tasks"), "fresh".to_owned());
    let b = (PathBuf::from("tasks"), "retry".to_owned());
    let mut ready = ReadyBoards::from_iter([a.clone()]);
    let pending = HashMap::from([(b.clone(), RetryBoard {
        due: now, delay: Duration::from_secs(1), warned: now,
    })]);
    let mut prefer_retry = false;
    assert!((0..2).any(|_| {
        ready.insert(a.clone());
        next_board_refresh(&mut ready, &pending, now, &mut prefer_retry) == Some(b.clone())
    }), "due retry was starved by fresh events");
}

#[test]
fn board_reconcile_fresh_boards_keep_their_turn_when_a_board_requeues() {
    let now = tokio::time::Instant::now();
    let mut ready = ReadyBoards::from_iter([
        (PathBuf::from("tasks"), "a".to_owned()),
        (PathBuf::from("tasks"), "b".to_owned()),
    ]);
    let mut prefer_retry = false;
    let pending = HashMap::new();
    let hot = next_board_refresh(&mut ready, &pending, now, &mut prefer_retry).unwrap();
    let waiting = ready.iter().next().unwrap().clone();
    for _ in 0..5 {
        ready.insert(hot.clone());
    }
    assert_eq!(next_board_refresh(&mut ready, &pending, now, &mut prefer_retry), Some(waiting),
        "a requeued hot board overtook an already-ready board");
}

#[serial_test::serial(runtime_settings)]
#[tokio::test]
async fn board_reconcile_background_seeds_local_and_rereads_global() {
    use crate::tasks::{storage, types::TaskBoard};

    let f = Fixture::new(Some(TOKEN)).await;
    let root = dunce::canonicalize(f.dir.path()).unwrap();
    let global = global_tasks_root(&f.app.gcx).join("global-board");
    let local = root.join(".refact/tasks/local-board");
    for dir in [&global, &local] {
        tokio::fs::create_dir_all(dir).await.unwrap();
        tokio::fs::write(dir.join("board.yaml"), serde_yaml::to_string(&TaskBoard::default()).unwrap())
            .await.unwrap();
    }
    let (_sender, events) = tokio::sync::broadcast::channel(1);
    watch_board_changes(&f.app.gcx, events, true, Duration::from_millis(250));
    for id in ["local-board", "global-board"] {
        f.app.gcx.task_card_states.wait_execution_board(&f.app.gcx.config_dir, &root, id, |board| {
            board.is_some()
        }).await;
    }
    let mut board = TaskBoard::default();
    board.rev = 3;
    tokio::fs::write(global.join("board.yaml"), serde_yaml::to_string(&board).unwrap())
        .await.unwrap();
    f.app.gcx.task_card_states.wait_execution_board(&f.app.gcx.config_dir, &root, "global-board", |board| {
        board.is_some_and(|board| board.rev == 3)
    }).await;
    assert!(storage::load_board(f.app.gcx.clone(), "local-board").await.is_ok());
}

#[serial_test::serial(runtime_settings)]
#[tokio::test]
async fn board_reconcile_drops_retries_for_removed_roots_and_shuts_down() {
    use crate::tasks::{board_lock, storage};

    for remove_root in [true, false] {
        let (workspace, app, id, _, _, _) =
            crate::chat::task_agent_monitor::tests::setup_monitor_case(
                "doing", crate::chat::types::SessionState::Idle, Duration::ZERO, vec![],
            ).await;
        let root = dunce::canonicalize(workspace.path()).unwrap();
        let dir = storage::find_task_dir(app.gcx.clone(), &id).await.unwrap();
        let held = board_lock::acquire_board(&dir).await.unwrap();
        let (sender, events) = tokio::sync::broadcast::channel(1);
        let attempted = Arc::new(tokio::sync::Notify::new());
        let discarded = Arc::new(tokio::sync::Notify::new());
        BOARD_RETRY_DISCARDED.scope(discarded.clone(), BOARD_REFRESH_ATTEMPTED.scope(
            attempted.clone(), async { listen_for_board_changes(&app.gcx, events) },
        )).await;
        sender.send(dir.join("board.yaml").into()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), attempted.notified()).await.unwrap();
        if remove_root {
            app.gcx.documents_state.workspace_folders.lock().unwrap().clear();
            sender.send(root.join("unrelated").into()).unwrap();
            tokio::time::timeout(Duration::from_secs(5), discarded.notified()).await.unwrap();
        }
        app.gcx.shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(5), async {
            while sender.receiver_count() != 0 {
                tokio::task::yield_now().await;
            }
        }).await.unwrap();
        drop(held);
    }
}

#[serial_test::serial(runtime_settings)]
#[tokio::test]
async fn board_reconcile_lag_revokes_deleted_task() {
    use crate::tasks::storage;

    let (workspace, app, id, _, _, _) =
        crate::chat::task_agent_monitor::tests::setup_monitor_case(
            "doing", crate::chat::types::SessionState::Idle, Duration::ZERO, vec![],
        ).await;
    let root = dunce::canonicalize(workspace.path()).unwrap();
    let dir = storage::find_task_dir(app.gcx.clone(), &id).await.unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    let (sender, events) = tokio::sync::broadcast::channel(1);
    sender.send(dir.join("board.yaml").into()).unwrap();
    sender.send(root.join("unrelated").into()).unwrap();
    listen_for_board_changes(&app.gcx, events);
    app.gcx.task_card_states.wait_execution_board(&app.gcx.config_dir, &root, &id, |board| {
        board.is_none()
    }).await;
}

#[serial_test::serial(runtime_settings)]
#[tokio::test]
async fn board_reconcile_parent_only_event_revokes_removed_task() {
    use crate::tasks::storage;

    let (workspace, app, id, _, _, _) =
        crate::chat::task_agent_monitor::tests::setup_monitor_case(
            "doing", crate::chat::types::SessionState::Idle, Duration::ZERO, vec![],
        ).await;
    let root = dunce::canonicalize(workspace.path()).unwrap();
    let dir = storage::find_task_dir(app.gcx.clone(), &id).await.unwrap();
    listen_for_board_changes(&app.gcx, board_events().subscribe());
    std::fs::remove_dir_all(&dir).unwrap();
    paths_changed(&notify::Event::new(notify::EventKind::Remove(
        notify::event::RemoveKind::Folder,
    )).add_path(dir));
    app.gcx.task_card_states.wait_execution_board(&app.gcx.config_dir, &root, &id, |board| {
        board.is_none()
    }).await;
}

#[serial_test::serial(runtime_settings)]
#[tokio::test]
async fn board_reconcile_listener_progresses_while_inventory_bootstrap_is_held() {
    use crate::tasks::storage;

    let mut outcomes = Vec::new();
    for route in ["publisher", "board.yaml", "index.json"] {
        let (workspace, app, id, _, _, _) =
            crate::chat::task_agent_monitor::tests::setup_monitor_case(
                "doing", crate::chat::types::SessionState::Idle, Duration::ZERO, vec![],
            ).await;
        let root = dunce::canonicalize(workspace.path()).unwrap();
        let dir = storage::find_task_dir(app.gcx.clone(), &id).await.unwrap();
        let path = dir.join("board.yaml");
        let (rows, unavailable) = app.gcx.work_boards.rows(&root).await;
        assert!(!unavailable && !rows.is_empty());
        let (sender, events) = tokio::sync::broadcast::channel(1);
        let attempted = Arc::new(tokio::sync::Notify::new());
        BOARD_REFRESH_ATTEMPTED.scope(attempted.clone(), async {
            listen_for_board_changes(&app.gcx, events);
        }).await;
        sender.send(root.join("unrelated").into()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), attempted.notified()).await.unwrap();
        let held = app.gcx.work_boards.hold_bootstrap_gate(&root).await;
        let expected_rev = if route == "publisher" {
            let entered = Arc::new(tokio::sync::Notify::new());
            let resume = Arc::new(tokio::sync::Notify::new());
            let gcx = app.gcx.clone();
            let write_id = id.clone();
            let write = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(
                storage::BOARD_AFTER_WRITE.scope(
                    (entered.clone(), resume.clone()),
                    async move { storage::update_board_atomic(gcx, &write_id, |_| Ok(())).await },
                ),
            ));
            tokio::time::timeout(Duration::from_secs(5), entered.notified()).await.unwrap();
            let mut board = storage::load_board_unlocked(app.gcx.clone(), &id).await.unwrap();
            board.rev += 1;
            tokio::fs::write(&path, serde_yaml::to_string(&board).unwrap()).await.unwrap();
            resume.notify_one();
            tokio::time::timeout(Duration::from_secs(5), write).await.unwrap().unwrap().unwrap();
            board.rev
        } else {
            let mut board = storage::load_board_unlocked(app.gcx.clone(), &id).await.unwrap();
            board.rev += 1;
            tokio::fs::write(&path, serde_yaml::to_string(&board).unwrap()).await.unwrap();
            let event_path = if route == "index.json" {
                dir.parent().unwrap().join("index.json")
            } else {
                path
            };
            sender.send(event_path.into()).unwrap();
            board.rev
        };
        let progressed = tokio::time::timeout(Duration::from_secs(4), async {
            app.gcx.task_card_states.wait_execution_board(&app.gcx.config_dir, &root, &id, |board| {
                board.is_some_and(|board| board.rev == expected_rev)
            }).await;
        }).await.is_ok();
        app.gcx.shutdown.cancel();
        drop(held);
        outcomes.push((route, progressed));
    }
    assert_eq!(outcomes, [("publisher", true), ("board.yaml", true), ("index.json", true)],
        "execution refresh waited for inventory");
}

#[serial_test::serial(runtime_settings)]
#[tokio::test]
async fn k9_model_topic_only_reports_generic_pending_health() {
    use crate::coordination::board_index::AFTER_BOOTSTRAP_LOAD_GATE;

    let f = Fixture::new(Some(TOKEN)).await;
    f.install_models().await;
    f.session("k9-model-reader", "reader").await;
    let root = f.dir.path().to_path_buf();
    let task = root.join(".refact/tasks/k9-hidden-task");
    std::fs::create_dir_all(&task).unwrap();
    let denied = f.guard("k10-private-file.rs").await;
    let board = serde_json::json!({"rev": 1, "cards": [{
        "id": "k10-private-card", "title": "k10 private board title", "column": "todo",
        "created_at": "2026-01-01T00:00:00Z", "target_files": [denied]
    }]});
    std::fs::write(task.join("board.yaml"), serde_yaml::to_string(&board).unwrap()).unwrap();
    let (rows, degraded) = f.app.work_boards.rows(&root).await;
    assert!(!degraded && rows.len() == 1);
    f.app.work_boards.mark_for_reload(&root, Some(&task));
    let key = f.key(Topic::WorkOverview, Some("k9-model-reader"), None);
    let entered = Arc::new(tokio::sync::Notify::new());
    let resume = Arc::new(tokio::sync::Notify::new());
    let project = AFTER_BOOTSTRAP_LOAD_GATE.scope(
        (entered.clone(), resume.clone()),
        compute(f.app.gcx.clone(), key),
    );
    let invalidate = async {
        entered.notified().await;
        f.app.work_boards.mark_for_reload(&root, Some(&task));
        resume.notify_one();
    };
    let (projection, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(project, invalidate)
    })
    .await
    .unwrap();
    let Projection::Snapshot(body) = projection else {
        panic!("expected a partial topic snapshot");
    };
    assert_eq!(body["degraded"], json!(["inventory incomplete"]));
    assert!(body.get("board_index_health").is_none());
    assert_eq!(body["total"], 1);
    let serialized = body.to_string();
    for hidden in [
        "k9-hidden-task", "k10-private-card", "k10 private board title", "k10-private-file",
    ] {
        assert!(!serialized.contains(hidden));
    }
}

#[serial_test::serial(runtime_settings)]
#[tokio::test]
async fn k9_index_rewrites_do_not_erase_committed_inventory() {
    use crate::tasks::storage;

    let (workspace, app, id, _, _, _) =
        crate::chat::task_agent_monitor::tests::setup_monitor_case(
            "doing", crate::chat::types::SessionState::Idle, Duration::ZERO, vec![],
        )
        .await;
    let root = dunce::canonicalize(workspace.path()).unwrap();
    let dir = storage::find_task_dir(app.gcx.clone(), &id).await.unwrap();
    let (rows, degraded) = app.work_boards.rows(&root).await;
    assert!(!degraded && !rows.is_empty());
    let (sender, events) = tokio::sync::broadcast::channel(4);
    let attempted = Arc::new(tokio::sync::Notify::new());
    BOARD_REFRESH_ATTEMPTED
        .scope(attempted.clone(), async { listen_for_board_changes(&app.gcx, events) })
        .await;
    sender.send(root.join("unrelated").into()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), attempted.notified()).await.unwrap();
    let index_path = dir.parent().unwrap().join("index.json");
    for _ in 0..3 {
        sender.send(index_path.clone().into()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), attempted.notified())
            .await
            .unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        let reader = crate::coordination::board_index::AFTER_BOOTSTRAP_LOAD_GATE.scope(
            (entered.clone(), resume.clone()),
            app.work_boards.rows(&root),
        );
        let rewrite = async {
            entered.notified().await;
            sender.send(index_path.clone().into()).unwrap();
            attempted.notified().await;
            resume.notify_one();
        };
        let ((rows, degraded), ()) =
            tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(reader, rewrite) })
                .await
                .unwrap();
        assert!(!rows.is_empty(), "index rewrite wiped all previously committed rows");
        assert!(degraded);
        assert!(rows.iter().all(|row| row.metadata.freshness == types::Freshness::Stale));
    }
    let (rows, degraded) = app.work_boards.rows(&root).await;
    assert!(!rows.is_empty() && !degraded);
    std::fs::remove_file(dir.join("board.yaml")).unwrap();
    sender.send(index_path.into()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), attempted.notified())
        .await
        .unwrap();
    let (rows, degraded) = app.work_boards.rows(&root).await;
    assert!(rows.is_empty() && !degraded);
    app.gcx.shutdown.cancel();
}

#[serial_test::serial(runtime_settings)]
#[tokio::test]
async fn k10_root_removal_discards_committed_rows_during_inventory_scan() {
    assert_root_event_fence(notify::EventKind::Remove(notify::event::RemoveKind::Folder), 0, true)
        .await;
}

#[serial_test::serial(runtime_settings)]
#[tokio::test]
async fn k11_rename_events_fence_only_the_ambiguous_or_departing_task_root() {
    use notify::event::{ModifyKind, RenameMode};

    for (mode, position, full) in [
        (RenameMode::Any, 0, true),
        (RenameMode::From, 0, true),
        (RenameMode::Both, 0, true),
        (RenameMode::To, 0, false),
        (RenameMode::Both, 1, false),
        (RenameMode::Any, 2, false),
        (RenameMode::Both, 2, false),
    ] {
        assert_root_event_fence(notify::EventKind::Modify(ModifyKind::Name(mode)), position, full)
            .await;
    }
}

#[serial_test::serial(runtime_settings)]
#[tokio::test]
async fn k12_repeated_root_modifications_keep_committed_inventory_visible() {
    use notify::event::ModifyKind;

    for kind in [ModifyKind::Any, ModifyKind::Other] {
        assert_root_event_fence(notify::EventKind::Modify(kind), 0, false).await;
    }
}

async fn assert_root_event_fence(kind: notify::EventKind, position: usize, full: bool) {
    use crate::coordination::board_index::AFTER_BOOTSTRAP_LOAD_GATE;
    use crate::tasks::storage;

    let (workspace, app, id, _, _, _) =
        crate::chat::task_agent_monitor::tests::setup_monitor_case(
            "doing", crate::chat::types::SessionState::Idle, Duration::ZERO, vec![],
        )
        .await;
    let root = dunce::canonicalize(workspace.path()).unwrap();
    let dir = storage::find_task_dir(app.gcx.clone(), &id).await.unwrap();
    let tasks = dir.parent().unwrap();
    assert!(!app.work_boards.rows(&root).await.0.is_empty());
    let attempted = Arc::new(tokio::sync::Notify::new());
    BOARD_REFRESH_ATTEMPTED
        .scope(attempted.clone(), async {
            listen_for_board_changes(&app.gcx, board_events().subscribe());
        })
        .await;
    paths_changed(
        &notify::Event::new(notify::EventKind::Modify(notify::event::ModifyKind::Any))
            .add_path(dir.join("board.yaml")),
    );
    tokio::time::timeout(Duration::from_secs(5), attempted.notified()).await.unwrap();
    use notify::event::ModifyKind;
    let attempts = match kind {
        notify::EventKind::Modify(ModifyKind::Any | ModifyKind::Other) => 3,
        _ => 1,
    };
    for _ in 0..attempts {
        app.work_boards.mark_membership_for_reload(&root);
        let entered = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        let read = AFTER_BOOTSTRAP_LOAD_GATE.scope(
            (entered.clone(), resume.clone()), app.work_boards.rows(&root),
        );
        let remove = async {
            entered.notified().await;
            let event = match (kind, position) {
                (notify::EventKind::Modify(notify::event::ModifyKind::Name(
                    notify::event::RenameMode::Both,
                )), 0) => notify::Event::new(kind)
                    .add_path(tasks.into())
                    .add_path(root.join("renamed-tasks")),
                (_, 1) => notify::Event::new(kind)
                    .add_path(root.join("renamed-tasks"))
                    .add_path(tasks.into()),
                (notify::EventKind::Modify(notify::event::ModifyKind::Name(
                    notify::event::RenameMode::Both,
                )), 2) => notify::Event::new(kind)
                    .add_path(tasks.join("index.tmp"))
                    .add_path(tasks.join("index.json")),
                (_, 2) => notify::Event::new(kind).add_path(tasks.join("index.json")),
                _ => notify::Event::new(kind).add_path(tasks.into()),
            };
            if matches!(kind, notify::EventKind::Remove(_)) {
                std::fs::remove_dir_all(tasks).unwrap();
            }
            paths_changed(&event);
            attempted.notified().await;
            resume.notify_one();
        };
        let ((rows, degraded), ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(read, remove)
        }).await.unwrap();
        assert!(degraded, "{kind:?}, position {position}");
        assert_eq!(rows.is_empty(), full, "{kind:?}, position {position}");
        if !full {
            assert!(rows.iter().all(|row| row.metadata.freshness == types::Freshness::Stale));
        }
    }
    if !full {
        let (rows, degraded) = app.work_boards.rows(&root).await;
        assert!(!degraded && !rows.is_empty());
    }
    app.gcx.shutdown.cancel();
}

#[serial_test::serial(runtime_settings)]
#[tokio::test]
async fn k11_first_verified_write_cannot_undo_accepted_absence() {
    use crate::tasks::storage;

    let (workspace, app, _, _, _, _) =
        crate::chat::task_agent_monitor::tests::setup_monitor_case(
            "doing", crate::chat::types::SessionState::Idle, Duration::ZERO, vec![],
        )
        .await;
    let root = dunce::canonicalize(workspace.path()).unwrap();
    assert_eq!(app.work_boards.rows(&root).await.0.len(), 1);
    let dir = root.join(".refact/tasks/k11-first");
    std::fs::create_dir(&dir).unwrap();
    let board: crate::tasks::types::TaskBoard = serde_json::from_value(json!({
        "rev": 1, "cards": [{"id": "card-first", "title": "First committed", "column": "todo",
            "created_at": "2026-01-01T00:00:00Z"}]
    })).unwrap();
    let verified = Arc::new(tokio::sync::Notify::new());
    let resume = Arc::new(tokio::sync::Notify::new());
    let gcx = app.gcx.clone();
    let first = board.clone();
    let write = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(
        storage::BOARD_AFTER_WRITE_VERIFIED.scope(
            (verified.clone(), resume.clone()),
            async move { storage::create_board(gcx, "k11-first", &first).await },
        ),
    ));
    tokio::time::timeout(Duration::from_secs(5), verified.notified()).await.unwrap();
    std::fs::remove_file(dir.join("board.yaml")).unwrap();
    app.work_boards.mark_membership_for_reload(&root);
    let (rows, degraded) = app.work_boards.rows(&root).await;
    assert!(!degraded && rows.len() == 1);
    resume.notify_one();
    tokio::time::timeout(Duration::from_secs(5), write).await.unwrap().unwrap().unwrap();
    let (rows, _) = app.work_boards.rows(&root).await;
    assert_eq!(rows.len(), 1, "first verified write resurrected a missing board");
    app.gcx.shutdown.cancel();
}

#[serial_test::serial(runtime_settings)]
#[tokio::test]
async fn k10_verified_publication_cannot_undo_membership_deletion() {
    use crate::coordination::board_index::AFTER_BOOTSTRAP_LOAD_GATE;
    use crate::tasks::storage;

    for (publish_before_commit, recreate) in [(true, false), (false, false), (true, true)] {
        let (workspace, app, id, _, _, _) =
            crate::chat::task_agent_monitor::tests::setup_monitor_case(
                "doing", crate::chat::types::SessionState::Idle, Duration::ZERO, vec![],
            )
            .await;
        let root = dunce::canonicalize(workspace.path()).unwrap();
        let dir = storage::find_task_dir(app.gcx.clone(), &id).await.unwrap();
        assert!(!app.work_boards.rows(&root).await.0.is_empty());
        let verified = Arc::new(tokio::sync::Notify::new());
        let resume_write = Arc::new(tokio::sync::Notify::new());
        let gcx = app.gcx.clone();
        let write_id = id.clone();
        let write = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(
            storage::BOARD_AFTER_WRITE_VERIFIED.scope(
                (verified.clone(), resume_write.clone()),
                async move {
                    storage::update_board_atomic(gcx, &write_id, |board| {
                        board.cards[0].title = "Verified before deletion".into();
                        Ok(())
                    }).await
                },
            ),
        ));
        tokio::time::timeout(Duration::from_secs(5), verified.notified()).await.unwrap();
        let path = dir.join("board.yaml");
        let mut replacement = storage::load_board_unlocked(app.gcx.clone(), &id).await.unwrap();
        replacement.cards[0].title = "Recreated board".into();
        std::fs::remove_dir_all(&dir).unwrap();
        app.work_boards.mark_membership_for_reload(&root);
        if publish_before_commit {
            let entered = Arc::new(tokio::sync::Notify::new());
            let resume = Arc::new(tokio::sync::Notify::new());
            let read = AFTER_BOOTSTRAP_LOAD_GATE.scope(
                (entered.clone(), resume.clone()), app.work_boards.rows(&root),
            );
            let publish = async {
                entered.notified().await;
                if recreate {
                    std::fs::create_dir(&dir).unwrap();
                    std::fs::write(&path, serde_yaml::to_string(&replacement).unwrap()).unwrap();
                }
                resume_write.notify_one();
                write.await.unwrap().unwrap();
                resume.notify_one();
            };
            let ((rows, _), ()) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(read, publish)
            }).await.unwrap();
            assert!(rows.is_empty(), "late verified write survived accepted deletion");
        } else {
            assert!(app.work_boards.rows(&root).await.0.is_empty());
            resume_write.notify_one();
            tokio::time::timeout(Duration::from_secs(5), write)
                .await.unwrap().unwrap().unwrap();
        }
        let (rows, degraded) = app.work_boards.rows(&root).await;
        if recreate {
            assert!(!degraded);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].title.as_deref(), Some("Recreated board"));
        } else {
            assert!(rows.is_empty());
        }
        app.gcx.shutdown.cancel();
    }
}

#[serial_test::serial(runtime_settings)]
#[tokio::test]
async fn board_reconcile_inventory_keeps_replacement_after_a_verified_write() {
    use crate::tasks::{board_lock, storage};

    let (workspace, app, id, _, _, _) =
        crate::chat::task_agent_monitor::tests::setup_monitor_case(
            "doing", crate::chat::types::SessionState::Idle, Duration::ZERO, vec![],
        ).await;
    let root = dunce::canonicalize(workspace.path()).unwrap();
    let dir = storage::find_task_dir(app.gcx.clone(), &id).await.unwrap();
    let path = dir.join("board.yaml");
    let (rows, unavailable) = app.gcx.work_boards.rows(&root).await;
    assert!(!unavailable && !rows.is_empty());

    let (sender, events) = tokio::sync::broadcast::channel(1);
    let attempted = Arc::new(tokio::sync::Notify::new());
    let contended = Arc::new(tokio::sync::Notify::new());
    BOARD_REFRESH_ATTEMPTED.scope(attempted.clone(), board_lock::BOARD_LOCK_CONTENDED.scope(
        contended.clone(), async { listen_for_board_changes(&app.gcx, events); },
    )).await;
    sender.send(root.join("unrelated").into()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), attempted.notified()).await.unwrap();
    let held = app.gcx.work_boards.hold_bootstrap_gate(&root).await;
    let verified = Arc::new(tokio::sync::Notify::new());
    let resume = Arc::new(tokio::sync::Notify::new());
    let write = {
        let gcx = app.gcx.clone();
        let id = id.clone();
        tokio_util::task::AbortOnDropHandle::new(tokio::spawn(storage::BOARD_AFTER_WRITE_VERIFIED.scope(
            (verified.clone(), resume.clone()), async move {
                storage::update_board_atomic(gcx, &id, |board| {
                    board.cards[0].title = "Verified local write".into();
                    Ok(())
                }).await
            },
        )))
    };
    tokio::time::timeout(Duration::from_secs(5), verified.notified()).await.unwrap();
    let mut replacement = storage::load_board_unlocked(app.gcx.clone(), &id).await.unwrap();
    assert_eq!(replacement.cards[0].title, "Verified local write");
    replacement.rev += 1;
    replacement.cards[0].title = "External replacement".into();
    tokio::fs::write(&path, serde_yaml::to_string(&replacement).unwrap()).await.unwrap();
    sender.send(path.into()).unwrap();
    // The listener marks the inventory before entering the refresh that contends on our writer.
    tokio::time::timeout(Duration::from_secs(5), contended.notified()).await.unwrap();
    resume.notify_one();
    tokio::time::timeout(Duration::from_secs(5), write).await.unwrap().unwrap().unwrap();
    app.gcx.task_card_states.wait_execution_board(&app.gcx.config_dir, &root, &id, |board| {
        board.is_some_and(|board| board.rev == replacement.rev)
    }).await;
    drop(held);
    let (rows, unavailable) = app.gcx.work_boards.rows(&root).await;
    app.gcx.shutdown.cancel();
    assert!(!unavailable);
    assert_eq!(rows.iter().filter_map(|row| row.title.as_deref()).collect::<Vec<_>>(),
        ["External replacement"]);
}

#[serial_test::serial(runtime_settings)]
#[tokio::test]
async fn board_reconcile_retries_a_timed_out_watcher_event() {
    use crate::tasks::{board_lock, storage};

    let (workspace, app, id, _, _, _) =
        crate::chat::task_agent_monitor::tests::setup_monitor_case(
            "doing", crate::chat::types::SessionState::Idle, Duration::ZERO, vec![],
        ).await;
    let root = dunce::canonicalize(workspace.path()).unwrap();
    let dir = storage::find_task_dir(app.gcx.clone(), &id).await.unwrap();
    let mut board = storage::load_board(app.gcx.clone(), &id).await.unwrap();
    let held = board_lock::acquire_board(&dir).await.unwrap();
    let settings = board_lock::set_board_lock_settings_override(&dir, board_lock::BoardLockSettings {
        wait_timeout_ms: 100, poll_interval_ms: 5,
    });
    board.rev += 1;
    let path = dir.join("board.yaml");
    std::fs::write(&path, serde_yaml::to_string(&board).unwrap()).unwrap();
    let (sender, events) = tokio::sync::broadcast::channel(1);
    let attempted = Arc::new(tokio::sync::Notify::new());
    BOARD_REFRESH_ATTEMPTED.scope(attempted.clone(), async {
        listen_for_board_changes(&app.gcx, events);
    }).await;
    sender.send(path.into()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), attempted.notified()).await.unwrap();
    assert_eq!(app.gcx.task_card_states.execution_board(&app.gcx.config_dir, Some(&root), &id)
        .unwrap().rev, board.rev - 1);
    drop(settings);
    drop(held);
    app.gcx.task_card_states.wait_execution_board(&app.gcx.config_dir, &root, &id, |current| {
        current.is_some_and(|current| current.rev == board.rev)
    }).await;
}

#[serial_test::serial(runtime_settings)]
#[tokio::test]
async fn task_board_freshness_rereads_committed_boards_after_watcher_lag() {
    use crate::tasks::storage;

    let (workspace, app, task_id, _, _, _) =
        crate::chat::task_agent_monitor::tests::setup_monitor_case(
            "doing",
            crate::chat::types::SessionState::Idle,
            Duration::ZERO,
            vec![],
        )
        .await;
    let root = dunce::canonicalize(workspace.path()).unwrap();
    let task_dir = storage::find_task_dir(app.gcx.clone(), &task_id).await.unwrap();
    assert!(task_dir.starts_with(root.join(".refact/tasks")));
    let board_path = task_dir.join("board.yaml");
    let mut board = storage::load_board(app.gcx.clone(), &task_id).await.unwrap();
    board.get_card_mut("T-1").unwrap().column = "done".into();
    board.rev += 1;
    std::fs::write(&board_path, serde_yaml::to_string(&board).unwrap()).unwrap();

    let unprojected = task_dir.with_file_name("unprojected").join("board.yaml");
    std::fs::create_dir_all(unprojected.parent().unwrap()).unwrap();
    std::fs::write(&unprojected, serde_yaml::to_string(&board).unwrap()).unwrap();

    let (sender, events) = tokio::sync::broadcast::channel(1);
    sender.send(board_path.into()).unwrap();
    sender.send(unprojected.into()).unwrap();
    sender.send(root.join("unrelated").into()).unwrap();
    listen_for_board_changes(&app.gcx, events);
    for id in [task_id.as_str(), "unprojected"] {
        app.gcx
            .task_card_states
            .wait_execution_board(&app.gcx.config_dir, &root, id, |current| {
                current.is_some_and(|current| current.rev == board.rev)
            })
            .await;
    }
}

#[serial_test::serial(runtime_settings)]
#[tokio::test]
async fn external_board_repair_publishes_without_polling() {
    let f = Fixture::new(Some(TOKEN)).await;
    let board = f
        .dir
        .path()
        .join(".refact/tasks/external-repair/board.yaml");
    std::fs::create_dir_all(board.parent().unwrap()).unwrap();
    std::fs::write(&board, "cards: [").unwrap();
    start(&f.app.gcx);
    let key = f.key(Topic::WorkOverview, None, None);
    let mut stream = f.open(false).await;
    f.control(&stream, std::slice::from_ref(&key), false, None)
        .await;
    let first = stream.snapshot(&key).await;
    assert_eq!(first["board_index_health"]["reason"], "parse");
    std::fs::remove_file(&board).unwrap();
    super::super::state_topics::paths_changed(
        &notify::Event::new(notify::EventKind::Remove(notify::event::RemoveKind::File))
            .add_path(board),
    );
    loop {
        let changed = stream.snapshot(&key).await;
        if changed["board_index_health"]["unavailable"] == false {
            break;
        }
    }
}
