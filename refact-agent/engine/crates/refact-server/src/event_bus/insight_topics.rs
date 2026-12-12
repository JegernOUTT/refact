use std::sync::Arc;
use std::time::Duration;

use refact_runtime_api::event_bus::{ErrorCode, Scope, Topic, TopicKey};
use serde::{Deserialize, Serialize};

use super::keyed::{self, Producer, Projection};
use crate::global_context::GlobalContext;
use crate::http::routers::v1::{code_intel, knowledge_graph, performance, stats};

// moved to crate::event_bus_core::signals::insight
#[doc(hidden)]
#[allow(unused_imports)]
pub(crate) use crate::event_bus_core::signals::insight::{
    AUTOMATION_CHANGED, GRAPH_CHANGED, KNOWLEDGE_CHANGED, USAGE_CHANGED,
};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

enum CodeIntel {
    Overview,
    Graph(code_intel::GraphQuery),
    Communities,
    DeadCode(code_intel::DeadCodeQuery),
    Health(code_intel::CodeIntelListQuery),
    GitRisk(code_intel::CodeIntelListQuery),
    Duplication(code_intel::CodeIntelListQuery),
    KnowledgeGraph,
}

fn code_intel(variant: &str) -> Option<CodeIntel> {
    use keyed::decode_variant as decode;
    if variant.starts_with("overview-") {
        decode::<Empty>(variant, "overview").map(|_| CodeIntel::Overview)
    } else if variant.starts_with("graph-") {
        decode(variant, "graph").map(CodeIntel::Graph)
    } else if variant.starts_with("communities-") {
        decode::<Empty>(variant, "communities").map(|_| CodeIntel::Communities)
    } else if variant.starts_with("dead-code-") {
        decode(variant, "dead-code").map(CodeIntel::DeadCode)
    } else if variant.starts_with("health-") {
        decode(variant, "health").map(CodeIntel::Health)
    } else if variant.starts_with("git-risk-") {
        decode(variant, "git-risk").map(CodeIntel::GitRisk)
    } else if variant.starts_with("duplication-") {
        decode(variant, "duplication").map(CodeIntel::Duplication)
    } else {
        decode::<Empty>(variant, "knowledge-graph").map(|_| CodeIntel::KnowledgeGraph)
    }
}

enum Metrics {
    Telemetry,
    UsageSummary(stats::StatsQuery),
    UsageEvents(stats::StatsEventsQuery),
}

fn metrics(variant: &str) -> Option<Metrics> {
    use keyed::decode_variant as decode;
    if variant == "telemetry" {
        Some(Metrics::Telemetry)
    } else if variant.starts_with("usage-summary-") {
        decode(variant, "usage-summary").map(Metrics::UsageSummary)
    } else {
        decode::<stats::StatsEventsQuery>(variant, "usage-events")
            .filter(|params| params.offset.unwrap_or(0) <= stats::MAX_EVENTS_OFFSET)
            .map(Metrics::UsageEvents)
    }
}

pub(crate) fn validate(key: &TopicKey) -> Result<(), ErrorCode> {
    let Scope::Project {
        chat_id: None,
        resource_id,
        ..
    } = &key.scope
    else {
        return Err(ErrorCode::InvalidScope);
    };
    if resource_id.as_deref().is_some_and(|id| {
        key.topic != Topic::CodeintelStatus || crate::chat::types::ChatOwnerId::parse(id).is_none()
    }) {
        return Err(ErrorCode::InvalidScope);
    }
    let variant = keyed::variant(key);
    let valid = match key.topic {
        Topic::CodeintelStatus => variant.and_then(code_intel).is_some(),
        Topic::MetricsOverview => variant.and_then(metrics).is_some(),
        _ => false,
    };
    valid.then_some(()).ok_or(ErrorCode::InvalidScope)
}

fn owns_code_intel(key: &TopicKey) -> bool {
    key.topic == Topic::CodeintelStatus
        && keyed::variant(key).is_some_and(|variant| !variant.starts_with("knowledge-graph-"))
}

fn owns_knowledge(key: &TopicKey) -> bool {
    key.topic == Topic::CodeintelStatus
        && keyed::variant(key).is_some_and(|variant| variant.starts_with("knowledge-graph-"))
}

fn owns_telemetry(key: &TopicKey) -> bool {
    key.topic == Topic::MetricsOverview && keyed::variant(key) == Some("telemetry")
}

fn owns_usage(key: &TopicKey) -> bool {
    key.topic == Topic::MetricsOverview
        && keyed::variant(key).is_some_and(|variant| variant.starts_with("usage-"))
}

async fn compute(gcx: Arc<GlobalContext>, key: TopicKey) -> Projection {
    let variant = keyed::variant(&key);
    let member = keyed::resource_id(&key).is_some();
    if member && validate(&key).is_err() {
        return Projection::Revoked;
    }
    match key.topic {
        Topic::CodeintelStatus => {
            let result = match variant.and_then(code_intel) {
                Some(CodeIntel::Overview) => code_intel::project_overview(gcx, member).await,
                Some(CodeIntel::Graph(query)) => {
                    code_intel::project_graph(gcx, query, member).await
                }
                Some(CodeIntel::Communities) => code_intel::project_communities(gcx, member).await,
                Some(CodeIntel::DeadCode(query)) => {
                    code_intel::project_dead_code(gcx, query, member).await
                }
                Some(CodeIntel::Health(query)) => {
                    code_intel::project_health(gcx, query, member).await
                }
                Some(CodeIntel::GitRisk(query)) => {
                    code_intel::project_git_risk(gcx, query, member).await
                }
                Some(CodeIntel::Duplication(query)) => {
                    code_intel::project_duplication(gcx, query, member).await
                }
                Some(CodeIntel::KnowledgeGraph) if member => {
                    return match knowledge_graph::member_knowledge_graph(gcx).await {
                        Ok(graph) => Projection::of(&graph),
                        Err(error) if error.status_code == hyper::StatusCode::FORBIDDEN => {
                            Projection::Revoked
                        }
                        Err(_) => Projection::Unavailable,
                    };
                }
                Some(CodeIntel::KnowledgeGraph) => {
                    return Projection::of(
                        &knowledge_graph::knowledge_graph_json(gcx, false).await,
                    );
                }
                None => return Projection::Unavailable,
            };
            result.map_or(Projection::Unavailable, Projection::Snapshot)
        }
        Topic::MetricsOverview => match variant.and_then(metrics) {
            Some(Metrics::Telemetry) => {
                let app = crate::app_state::AppState::from_gcx(gcx).await;
                Projection::of(&performance::project_telemetry(&app))
            }
            Some(Metrics::UsageSummary(query)) => stats::llm_summary_body(gcx, query)
                .await
                .ok()
                .and_then(|body| serde_json::from_str(&body).ok())
                .map_or(Projection::Unavailable, Projection::Snapshot),
            Some(Metrics::UsageEvents(query)) => stats::project_llm_events(gcx, query)
                .await
                .map_or(Projection::Unavailable, Projection::Snapshot),
            None => Projection::Unavailable,
        },
        _ => Projection::Unavailable,
    }
}

fn start_graph_signals(gcx: &Arc<GlobalContext>) {
    let weak = Arc::downgrade(gcx);
    keyed::spawn(gcx, async move {
        let Some(gcx) = weak.upgrade() else { return };
        let graph = gcx.codegraph.lock().await.clone();
        if let Some(graph) = graph {
            keyed::forward_watch(&gcx, graph.generation_changes(), &GRAPH_CHANGED);
            GRAPH_CHANGED.bump();
        }
    });
}

fn start_producer(
    gcx: &Arc<GlobalContext>,
    owns: fn(&TopicKey) -> bool,
    eager: fn(&GlobalContext) -> Vec<TopicKey>,
    coalesce_ms: u64,
    changes: tokio::sync::watch::Receiver<u64>,
) {
    keyed::spawn_producer(
        gcx,
        Producer {
            owns,
            eager,
            coalesce: Duration::from_millis(coalesce_ms),
            changes,
            compute: Arc::new(|gcx, key| Box::pin(compute(gcx, key))),
        },
    );
}

pub(crate) fn start(gcx: &Arc<GlobalContext>) {
    start_producer(
        gcx,
        owns_code_intel,
        |_| vec![],
        1500,
        GRAPH_CHANGED.subscribe(),
    );
    start_producer(
        gcx,
        owns_knowledge,
        |_| vec![],
        350,
        KNOWLEDGE_CHANGED.subscribe(),
    );
    start_producer(gcx, owns_usage, |_| vec![], 500, USAGE_CHANGED.subscribe());
    start_producer(
        gcx,
        owns_telemetry,
        |_| vec![],
        1000,
        gcx.performance_telemetry.changes(),
    );
    start_graph_signals(gcx);
    keyed::forward_watch(
        gcx,
        super::workspace_topics::GIT_CHANGED.subscribe(),
        &GRAPH_CHANGED,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{Body, BoxBody},
        extract::ConnectInfo,
        http::{Request, StatusCode},
        Router,
    };
    use hyper::body::{HttpBody, to_bytes};
    use serde_json::{Value, json};
    use tower::ServiceExt;

    const OPERATOR: &str = "insight-tests";

    async fn fixture(observation: bool) -> (Arc<GlobalContext>, Router, tempfile::TempDir) {
        let dir = crate::test_paths::tempdir();
        let mut gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        let cmdline = &mut Arc::get_mut(&mut gcx).unwrap().cmdline;
        cmdline.project_id.clear();
        if !observation {
            cmdline.daemon_auth_token = Some(OPERATOR.into());
        }
        let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
        let router = crate::http::routers::v1::make_v1_router(app.clone()).with_state(app);
        (gcx, router, dir)
    }

    async fn request(
        router: &Router,
        method: &str,
        path: &str,
        body: Option<Value>,
        observation: bool,
        origin: &str,
    ) -> axum::response::Response {
        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "localhost")
            .header("origin", origin)
            .extension(ConnectInfo(
                "127.0.0.1:7".parse::<std::net::SocketAddr>().unwrap(),
            ));
        builder = if observation {
            builder.header("x-refact-observation", "1")
        } else {
            builder.header("authorization", format!("Bearer {OPERATOR}"))
        };
        let request = match body {
            Some(body) => builder
                .header("content-type", "application/json")
                .body(Body::from(body.to_string())),
            None => builder.body(Body::empty()),
        }
        .unwrap();
        router.clone().oneshot(request).await.unwrap()
    }

    async fn frame(stream: &mut BoxBody) -> Value {
        let bytes = tokio::time::timeout(Duration::from_secs(8), stream.data())
            .await
            .expect("event-bus frame timed out")
            .unwrap()
            .unwrap();
        serde_json::from_slice(bytes.strip_prefix(b"data:").expect("SSE data frame")).unwrap()
    }

    async fn open(router: &Router, observation: bool) -> (BoxBody, Value) {
        let response = request(
            router,
            "GET",
            "/event-bus",
            None,
            observation,
            "http://localhost",
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body();
        let hello = frame(&mut body).await;
        (body, hello["payload"]["connection_id"].clone())
    }

    async fn control(
        router: &Router,
        conn: &Value,
        request_id: u64,
        keys: &[TopicKey],
        observation: bool,
        origin: &str,
    ) -> (StatusCode, Value) {
        let response = request(
            router,
            "POST",
            "/event-bus/control",
            Some(json!({"connection_id":conn,"request_id":request_id,"replace": keys})),
            observation,
            origin,
        )
        .await;
        let status = response.status();
        let value = serde_json::from_slice(&to_bytes(response.into_body()).await.unwrap()).unwrap();
        (status, value)
    }

    async fn next_data(stream: &mut BoxBody, key: &TopicKey) -> Value {
        for _ in 0..16 {
            let data = frame(stream).await;
            if data["topic"] == key.topic.name()
                && data["type"] == "snapshot"
                && data["scope"] == serde_json::to_value(&key.scope).unwrap()
            {
                return data["payload"].clone();
            }
        }
        panic!("snapshot not seen: {key:?}");
    }

    fn key(gcx: &GlobalContext, topic: Topic, variant: Option<&str>) -> TopicKey {
        keyed::scoped_key(gcx, topic, None, None, variant)
    }

    const MEMBER: &str = "0123456789abcdef0123456789abcdef";

    async fn projected(gcx: &Arc<GlobalContext>, variant: &str, account: Option<&str>) -> Value {
        let key = keyed::scoped_key(gcx, Topic::CodeintelStatus, None, account, Some(variant));
        crate::event_bus::validate_project_key(&key, crate::event_bus::project_id(gcx)).unwrap();
        let Projection::Snapshot(data) = compute(gcx.clone(), key).await else {
            panic!("no snapshot for {variant}");
        };
        data
    }

    #[tokio::test]
    async fn member_projection_knowledge_rebuilds_only_visible_metadata_and_indices() {
        let (gcx, _router, dir) = fixture(false).await;
        let workspace = dir.path().join("workspace");
        let knowledge = workspace.join(crate::file_filter::KNOWLEDGE_FOLDER_NAME);
        std::fs::create_dir_all(&knowledge).unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![workspace];
        std::fs::write(knowledge.join("visible.md"), "---\nid: visible\ntitle: Decision\ntags: [common]\nlinks: [hidden]\nsource_chat_id: private-chat\n---\nprivate-body").unwrap();
        std::fs::write(knowledge.join("hidden.md"), "---\nid: hidden\nkind: trajectory\ntitle: Internal\ntags: [secret, common]\nlinks: [visible]\n---\n`SecretEntity`").unwrap();
        std::fs::write(knowledge.join("old.md"), "---\ntitle: Old note\nstatus: deprecated\nsuperseded_by: visible\nsource_trajectory_id: hidden\n---\nold").unwrap();
        let variant = "knowledge-graph-e30";
        let raw = projected(&gcx, variant, None).await;
        assert_eq!(raw["stats"]["trajectory_count"], 1);
        assert_eq!(raw["stats"]["entity_count"], 1);
        assert_eq!(raw["superseded"][0]["has_source"], true);
        let scoped = projected(&gcx, variant, Some(MEMBER)).await;
        assert_eq!(
            scoped["stats"],
            json!({"doc_count":1,"active_docs":1,"deprecated_docs":0,"trajectory_count":0,"tag_count":1,"file_count":0,"entity_count":0,"edge_count":1})
        );
        assert_eq!(scoped["nodes"][0]["label"], "Decision");
        assert_eq!(scoped["superseded"][0]["label"], "Old note");
        assert_eq!(
            scoped["edges"],
            json!([{"source":"visible","target":"tag:common","edge_type":"tagged_with"}])
        );
        for private in [
            "file_path",
            "has_source",
            ".refact",
            "hidden",
            "SecretEntity",
            "secret",
            "private-chat",
            "private-body",
        ] {
            assert!(!scoped.to_string().contains(private), "{private}");
        }
        assert_eq!(projected(&gcx, variant, None).await["stats"], raw["stats"]);
    }

    #[tokio::test]
    async fn member_projection_code_intel_excludes_external_and_internal_files() {
        let (gcx, _router, dir) = fixture(false).await;
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(workspace.join(".refact")).unwrap();
        let workspace = dunce::canonicalize(workspace).unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![workspace.clone()];
        let graph = Arc::new(refact_codegraph::CodeGraphService::open_in_memory().unwrap());
        *gcx.codegraph.lock().await = Some(graph.clone());
        for (path, name) in [
            (workspace.join("lib.rs"), "visible"),
            (workspace.join(".refact/hidden.rs"), "hidden"),
            (dir.path().join("outside.rs"), "outside"),
        ] {
            let source = format!("pub fn {name}() -> u32 {{ 42 }}");
            std::fs::write(&path, &source).unwrap();
            graph
                .index_file(path.to_str().unwrap(), &source, "rust")
                .await
                .unwrap();
        }
        {
            let repo = git2::Repository::init(&workspace).unwrap();
            let mut index = repo.index().unwrap();
            index.add_path(std::path::Path::new("lib.rs")).unwrap();
            index
                .add_path(std::path::Path::new(".refact/hidden.rs"))
                .unwrap();
            index.write().unwrap();
            let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
            let sig = git2::Signature::now("Test", "test@example.com").unwrap();
            repo.commit(
                Some("HEAD"),
                &sig,
                &sig,
                "update .refact/hidden.rs",
                &tree,
                &[],
            )
            .unwrap();
        }
        let risk = projected(&gcx, "git-risk-e30", None).await;
        assert_eq!(risk["hotspots"].as_array().unwrap().len(), 2);
        let raw = projected(&gcx, "overview-e30", None).await;
        assert_eq!(raw["counts"]["files"], 3);
        for kind in [
            "overview",
            "graph",
            "communities",
            "dead-code",
            "health",
            "git-risk",
            "duplication",
        ] {
            let data = projected(&gcx, &format!("{kind}-e30"), Some(MEMBER)).await;
            assert!(!data.to_string().contains("hidden.rs"), "{kind}: {data}");
            assert!(!data.to_string().contains("outside.rs"), "{kind}: {data}");
            match kind {
                "overview" => assert_eq!(data["counts"]["files"], 1),
                "graph" => assert!(data["nodes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|node| node["name"] == "visible")),
                "git-risk" => {
                    assert_eq!(data["hotspots"].as_array().unwrap().len(), 1);
                    assert_eq!(data["hotspots"][0]["path"], "lib.rs");
                }
                "health" | "duplication" => {
                    assert_eq!(data["aggregate"]["file_count"], 1, "{kind}: {data}")
                }
                _ => {}
            }
        }
        for (topic, account, variant) in [
            (Topic::CodeintelStatus, "invalid", "overview-e30"),
            (Topic::CodeintelStatus, MEMBER, "overview-e30="),
            (Topic::MetricsOverview, MEMBER, "telemetry"),
        ] {
            let key = keyed::scoped_key(&gcx, topic, None, Some(account), Some(variant));
            assert_eq!(validate(&key), Err(ErrorCode::InvalidScope));
            assert!(matches!(
                compute(gcx.clone(), key).await,
                Projection::Revoked
            ));
        }
    }

    #[tokio::test]
    async fn member_projection_dead_code_ranks_the_allowed_graph_before_limiting() {
        let (gcx, _router, dir) = fixture(false).await;
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(workspace.join(".refact")).unwrap();
        let workspace = dunce::canonicalize(workspace).unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![workspace.clone()];
        let graph = Arc::new(refact_codegraph::CodeGraphService::open_in_memory().unwrap());
        *gcx.codegraph.lock().await = Some(graph.clone());
        for (file, source) in [
            (
                ".refact/hidden.rs",
                "fn hidden_unused() {}\nfn hidden_caller() { hidden_only_target(); }\n",
            ),
            (
                "visible.rs",
                "fn hidden_only_target() {}\nfn visible_unused() {}\nfn visible_used() {}\n",
            ),
            ("caller.rs", "fn main() { visible_used(); }\n"),
        ] {
            let path = workspace.join(file);
            std::fs::write(&path, source).unwrap();
            graph
                .index_file(path.to_str().unwrap(), source, "rust")
                .await
                .unwrap();
        }
        graph.connect_usages().await.unwrap();

        let limited = keyed::encode_variant("dead-code", &json!({"limit": 1})).unwrap();
        let filtered_query = json!({"path": "visible.rs", "limit": 1});
        let filtered = keyed::encode_variant("dead-code", &filtered_query).unwrap();
        let owner = projected(&gcx, &limited, None).await;
        assert_eq!(owner["entries"][0]["name"], "hidden_unused");
        let owner = projected(&gcx, &filtered, None).await;
        assert_eq!(owner["entries"][0]["name"], "visible_unused");

        for variant in [&limited, &filtered] {
            let member = projected(&gcx, variant, Some(MEMBER)).await;
            assert_eq!(member["entries"].as_array().unwrap().len(), 1);
            assert_eq!(member["entries"][0]["name"], "hidden_only_target");
            assert_eq!(member["entries"][0]["incoming_edges"], 0);
            assert_eq!(member["analysis_total_found"], 2);
            assert_eq!(member["analysis_truncated"], false);
            assert_eq!(member["partial"], false);
            assert_eq!(member["warning"], Value::Null);
        }

        graph.enqueue_files(&[workspace.join("queued.rs").to_string_lossy().into_owned()]);
        let partial = projected(&gcx, &limited, Some(MEMBER)).await;
        assert_eq!(partial["analysis_total_found"], 2);
        assert_eq!(partial["partial"], true);
        assert!(partial["warning"]
            .as_str()
            .unwrap()
            .contains("1 files queued"));
    }

    #[tokio::test]
    async fn insight_topics_authorize_every_key_and_reject_noncanonical_selectors() {
        let (gcx, router, _dir) = fixture(false).await;
        let (_stream, conn) = open(&router, false).await;
        let (observation_gcx, observation_router, _dir) = fixture(true).await;
        let (_observation_stream, observation_conn) = open(&observation_router, true).await;
        for (i, (topic, variant, bad_variant)) in [
            (
                Topic::CodeintelStatus,
                Some("overview-e30"),
                "overview-e30=",
            ),
            (Topic::MetricsOverview, Some("telemetry"), "telemetry-e30"),
            (
                Topic::MetricsOverview,
                Some("usage-summary-e30"),
                "usage-summary-e30=",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let id = 10 * i as u64 + 1;
            let good = key(&gcx, topic, variant);
            let mut wrong_project = good.clone();
            if let Scope::Project {
                project_id, ..
            } = &mut wrong_project.scope
            {
                *project_id = "wrong-project".into();
            }
            for (index, tested, origin, expected, code) in [
                (
                    0,
                    wrong_project,
                    "http://localhost",
                    StatusCode::FORBIDDEN,
                    "unauthorized",
                ),
                (
                    1,
                    key(&gcx, topic, Some(bad_variant)),
                    "http://localhost",
                    StatusCode::BAD_REQUEST,
                    "invalid_scope",
                ),
            ] {
                let (status, body) =
                    control(&router, &conn, id + index, &[tested], false, origin).await;
                assert_eq!(status, expected, "{topic:?}: {body}");
                assert_eq!(body["code"], code);
            }
            let (status, body) = control(
                &observation_router,
                &observation_conn,
                id,
                &[key(&observation_gcx, topic, variant)],
                true,
                "http://localhost",
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{topic:?}: {body}");
            assert_eq!(body["code"], "unauthorized");
        }
    }
    #[tokio::test]
    async fn insight_topics_retire_passive_routes_but_hold_dashboard_handoff_routes() {
        let (_gcx, router, _dir) = fixture(false).await;
        for path in [
            "/code-intel/graph",
            "/code-intel/communities",
            "/code-intel/dead-code",
            "/code-intel/git-risk",
            "/code-intel/duplication",
            "/knowledge-graph",
            "/performance/telemetry",
            "/stats/llm/events",
        ] {
            let response = request(&router, "GET", path, None, false, "http://localhost").await;
            let expected = if path == "/performance/telemetry" {
                StatusCode::METHOD_NOT_ALLOWED
            } else {
                StatusCode::NOT_FOUND
            };
            assert_eq!(response.status(), expected, "{path}");
        }
        for path in [
            "/code-intel/overview",
            "/code-intel/health",
            "/stats/llm/summary",
        ] {
            let response = request(&router, "GET", path, None, false, "http://localhost").await;
            assert_eq!(response.status(), StatusCode::OK, "{path}");
        }
    }

    /// Split from the cron-and-telemetry test whose cron half moved to refact-features with the
    /// scheduler: the telemetry topic follows enabling, a recorded event and a reset.
    #[tokio::test]
    async fn insight_topics_publish_telemetry_reset() {
        let (gcx, router, _dir) = fixture(false).await;
        gcx.performance_telemetry.set_enabled(false);
        start(&gcx);
        let (mut stream, conn) = open(&router, false).await;
        let telemetry = key(&gcx, Topic::MetricsOverview, Some("telemetry"));
        let (status, body) = control(
            &router,
            &conn,
            1,
            std::slice::from_ref(&telemetry),
            false,
            "http://localhost",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let mut got_telemetry = false;
        for _ in 0..12 {
            let data = frame(&mut stream).await;
            if data["type"] == "snapshot" && data["topic"] == "metrics.overview" {
                assert_eq!(data["payload"]["enabled"], false);
                got_telemetry = true;
                break;
            }
        }
        assert!(got_telemetry);
        assert_eq!(
            request(
                &router,
                "POST",
                "/performance/telemetry",
                Some(json!({"enabled":true})),
                false,
                "http://localhost"
            )
            .await
            .status(),
            StatusCode::OK
        );
        let enabled = next_data(&mut stream, &telemetry).await;
        assert_eq!(enabled["enabled"], true);
        use crate::chat::perf_diagnostics::{PerfComponent, PerfEvent, PerfOutcome};
        // The telemetry is process-wide: a component no production path records, so tools that
        // other tests in this binary run meanwhile cannot add samples between record and reset.
        let component = PerfComponent::ToolSemaphoreWait;
        let event = PerfEvent {
            schema_version: 1,
            component: component.as_str(),
            component_index: component.index() as u8,
            outcome: PerfOutcome::Success.as_str(),
            elapsed_us: 42,
            size_bytes: None,
            item_count: None,
            trajectory_version: None,
            queue_depth: None,
            batch_size: None,
            execution_class: None,
            estimated_tokens: None,
            chat_id_hash: None,
            path_hash: None,
        };
        assert!(gcx.performance_telemetry.record(&event));
        let recorded = next_data(&mut stream, &telemetry).await;
        let sample_count = |payload: &Value| {
            payload["components"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["component"] == component.as_str())
                .unwrap()["sample_count"]
                .clone()
        };
        assert_eq!(sample_count(&recorded), 1);
        assert_eq!(
            request(
                &router,
                "POST",
                "/performance/telemetry/reset",
                None,
                false,
                "http://localhost"
            )
            .await
            .status(),
            StatusCode::OK
        );
        let reset = next_data(&mut stream, &telemetry).await;
        assert_eq!(reset["enabled"], true);
        assert_ne!(
            enabled["collection_started_at_ms"],
            reset["collection_started_at_ms"]
        );
        assert_eq!(sample_count(&reset), 0);
        gcx.client_state.cancellation().cancel();
    }

    async fn subscribe(router: &Router, key: &TopicKey) -> BoxBody {
        let (stream, conn) = open(router, false).await;
        let (status, payload) = control(
            router,
            &conn,
            1,
            std::slice::from_ref(key),
            false,
            "http://localhost",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{payload}");
        stream
    }

    #[tokio::test]
    async fn insight_topics_graph_and_knowledge_follow_underlying_generations() {
        let (gcx, router, dir) = fixture(false).await;
        let workspace = dir.path().join("workspace");
        let knowledge = workspace.join(crate::file_filter::KNOWLEDGE_FOLDER_NAME);
        tokio::fs::create_dir_all(&knowledge).await.unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![workspace.clone()];
        let graph = Arc::new(refact_codegraph::CodeGraphService::open_in_memory().unwrap());
        *gcx.codegraph.lock().await = Some(graph.clone());
        start(&gcx);
        let overview = key(&gcx, Topic::CodeintelStatus, Some("overview-e30"));
        let memories = key(&gcx, Topic::CodeintelStatus, Some("knowledge-graph-e30"));
        let mut overview_stream = subscribe(&router, &overview).await;
        let mut memories_stream = subscribe(&router, &memories).await;
        let before = next_data(&mut overview_stream, &overview).await;
        let empty = next_data(&mut memories_stream, &memories).await;
        assert_eq!(before["counts"]["files"], 0);
        assert_eq!(empty["stats"]["doc_count"], 0);
        graph
            .index_file(
                workspace.join("lib.rs").to_str().unwrap(),
                "pub fn test_fixture() {}",
                "rust",
            )
            .await
            .unwrap();
        assert_eq!(
            next_data(&mut overview_stream, &overview).await["counts"]["files"],
            1
        );
        let path = knowledge.join("bus-note.md");
        tokio::fs::write(
            &path,
            "---\nid: bus-note\ntitle: Insight note\nstatus: active\n---\nprivate-editable-marker",
        )
        .await
        .unwrap();
        gcx.knowledge_generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        KNOWLEDGE_CHANGED.bump();
        let data = next_data(&mut memories_stream, &memories).await;
        assert_eq!(data["stats"]["doc_count"], 1);
        assert!(!data.to_string().contains("private-editable-marker"));
        let payload = json!({"file_path": path});
        let response = request(
            &router,
            "POST",
            "/knowledge/read-memory",
            Some(payload.clone()),
            false,
            "http://localhost",
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body()).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains("private-editable-marker"));
        for (body, observation, origin, expected) in [
            (
                payload.clone(),
                true,
                "http://localhost",
                StatusCode::FORBIDDEN,
            ),
            (
                json!({"file_path":knowledge.join("missing.md")}),
                false,
                "http://localhost",
                StatusCode::NOT_FOUND,
            ),
        ] {
            let response = request(
                &router,
                "POST",
                "/knowledge/read-memory",
                Some(body),
                observation,
                origin,
            )
            .await;
            assert_eq!(response.status(), expected);
        }
        crate::privacy::save_privacy_policy(
            gcx.clone(),
            refact_privacy::PrivacyPolicy {
                blocked: vec!["**/bus-note.md".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let response = request(
            &router,
            "POST",
            "/knowledge/read-memory",
            Some(json!({"file_path": path})),
            false,
            "http://localhost",
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        gcx.client_state.cancellation().cancel();
    }

    #[tokio::test]
    async fn insight_topics_usage_updates_after_stats_writer_commits() {
        let (gcx, router, _dir) = fixture(false).await;
        start(&gcx);
        let summary = key(&gcx, Topic::MetricsOverview, Some("usage-summary-e30"));
        let events = key(&gcx, Topic::MetricsOverview, Some("usage-events-e30"));
        let mut summary_stream = subscribe(&router, &summary).await;
        let mut events_stream = subscribe(&router, &events).await;
        assert_eq!(
            next_data(&mut summary_stream, &summary).await["totals"]["total_calls"],
            0
        );
        assert_eq!(
            next_data(&mut events_stream, &events).await["events"],
            json!([])
        );
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        tx.send(serde_json::from_value(json!({
            "id":"unique-fixture-call","ts_start":"2026-01-01T00:00:00Z","ts_end":"2026-01-01T00:00:01Z",
            "chat_id":"fixture-chat","mode":"agent","duration_ms":1000,"model_id":"test/fixture","model":"fixture","provider":"test",
            "messages_count":1,"tools_count":0,"max_tokens":200,"success":true,"attempt_n":1,
            "prompt_tokens":7,"completion_tokens":3,"total_tokens":10
        })).unwrap()).await.unwrap();
        drop(tx);
        crate::stats::writer::stats_writer_task(gcx.clone(), rx).await;
        assert_eq!(
            next_data(&mut summary_stream, &summary).await["totals"]["total_calls"],
            1
        );
        assert_eq!(
            next_data(&mut events_stream, &events).await["events"][0]["id"],
            "unique-fixture-call"
        );
        gcx.client_state.cancellation().cancel();
    }
}
