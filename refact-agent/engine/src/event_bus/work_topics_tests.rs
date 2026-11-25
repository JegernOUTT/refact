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
        config.http_host = Some("127.0.0.1".into());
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

    fn guard(&self, filename: &str) -> std::path::PathBuf {
        let path = self.dir.path().join(filename);
        std::fs::write(&path, "guarded source").unwrap();
        self.app.gcx.privacy_policy_load.write().unwrap().policy =
            Arc::new(refact_privacy::PrivacyPolicy {
                zones: vec![refact_privacy::Zone {
                    name: "guarded".into(),
                    patterns: vec![path.to_string_lossy().into_owned()],
                    send_to: vec!["trusted".into()],
                    on_shell_read: refact_privacy::ShellBehavior::Withhold,
                }],
                ..Default::default()
            });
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

#[tokio::test]
async fn work_changes_on_session_publication_and_model_switch_without_polling() {
    let f = Fixture::new(Some(TOKEN)).await;
    f.install_models().await;
    let guarded = f.guard("denied-peer-secret.rs");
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

#[tokio::test]
async fn causal_updates_on_recording_and_redacts_guarded_path() {
    use crate::coordination::causal::{self, CausalEvent};
    let f = Fixture::new(Some(TOKEN)).await;
    f.install_models().await;
    let path = f.guard("causal-secret.rs").to_string_lossy().into_owned();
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
