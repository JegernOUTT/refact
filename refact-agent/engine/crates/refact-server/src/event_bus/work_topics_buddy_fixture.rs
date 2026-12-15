//! Work-topic tests of the `workspace_organization` topic, which Buddy's organization service
//! answers: this crate's `relocated_tests::work_topics_buddy` runs these bodies with Buddy installed
//! (the work topics live here and Buddy in refact-buddy, so neither crate below can). The event-bus
//! fixture is shared with `work_topics_tests.rs`.

use super::*;
use axum::body::{Body, BoxBody};
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use hyper::body::HttpBody;
use serde_json::{json, Value};
use tower::ServiceExt;

pub(super) const TOKEN: &str = "work-topics-test";

pub(super) struct Fixture {
    pub(super) app: AppState,
    pub(super) router: axum::Router,
    pub(super) dir: tempfile::TempDir,
    pub(super) token: Option<&'static str>,
}

impl Fixture {
    pub(super) async fn new(token: Option<&'static str>) -> Self {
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

    pub(super) async fn request(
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

    pub(super) async fn open(&self, observe: bool) -> Stream {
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

    pub(super) fn key(&self, topic: Topic, chat: Option<&str>, variant: Option<&str>) -> TopicKey {
        keyed::scoped_key(&self.app.gcx, topic, chat, None, variant)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) async fn install_models(&self) {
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

    pub(super) async fn session(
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

    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) async fn guard(&self, filename: &str) -> std::path::PathBuf {
        let path = self.dir.path().join(filename);
        std::fs::write(&path, "guarded source").unwrap();
        crate::privacy::save_privacy_policy(
            self.app.gcx.clone(),
            refact_privacy::PrivacyPolicy {
                zones: vec![refact_privacy::Zone {
                    name: "guarded".into(),
                    patterns: vec![path.to_string_lossy().into_owned()],
                    send_to: vec!["trusted".into()],
                }],
                ..Default::default()
            },
        )
        .await
        .unwrap();
        path
    }

    pub(super) async fn control(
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

pub(super) struct Stream {
    pub(super) body: BoxBody,
    pub(super) pending: String,
    pub(super) id: String,
}

impl Stream {
    pub(super) async fn next(&mut self) -> Value {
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

    pub(super) async fn snapshot(&mut self, key: &TopicKey) -> Value {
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

pub(super) fn taxonomy() -> String {
    keyed::encode_variant(
        "org-taxonomy",
        &TaxonomySelector {
            kind: TaxonomyKind::Topics,
            limit: None,
            cursor: None,
        },
    )
    .unwrap()
}

pub async fn attention_metrics_and_organization_push_mutations() {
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

pub async fn organization_inventory_uses_one_key_and_omits_foreign_items() {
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
