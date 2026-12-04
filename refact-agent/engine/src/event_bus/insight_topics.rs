use std::sync::Arc;
use std::time::Duration;

use refact_runtime_api::event_bus::{ErrorCode, Scope, Topic, TopicKey};
use serde::{Deserialize, Serialize};

use super::keyed::{self, ChangeSignal, Producer, Projection};
use crate::global_context::GlobalContext;
use crate::http::routers::v1::{code_intel, knowledge_graph, performance, scheduler, stats};

pub(crate) static GRAPH_CHANGED: ChangeSignal = ChangeSignal::new();
pub(crate) static KNOWLEDGE_CHANGED: ChangeSignal = ChangeSignal::new();
pub(crate) static AUTOMATION_CHANGED: ChangeSignal = ChangeSignal::new();
pub(crate) static USAGE_CHANGED: ChangeSignal = ChangeSignal::new();
static CRON_CHANGED: ChangeSignal = ChangeSignal::new();

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct DefinitionSelector {
    id: String,
}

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

fn definition(variant: &str) -> Option<DefinitionSelector> {
    keyed::decode_variant::<DefinitionSelector>(variant, "definition")
        .filter(|selector| super::hub::wire_id(&selector.id, 128))
}

pub(crate) fn validate(key: &TopicKey) -> Result<(), ErrorCode> {
    if !matches!(
        key.scope,
        Scope::Project {
            chat_id: None,
            resource_id: None,
            ..
        }
    ) {
        return Err(ErrorCode::InvalidScope);
    }
    let variant = keyed::variant(key);
    let valid = match key.topic {
        Topic::CodeintelStatus => variant.and_then(code_intel).is_some(),
        Topic::MetricsOverview => variant.and_then(metrics).is_some(),
        Topic::SchedulerAutomation => variant.is_none_or(|variant| definition(variant).is_some()),
        Topic::SchedulerCron => variant.is_none(),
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
    match key.topic {
        Topic::CodeintelStatus => {
            let result = match variant.and_then(code_intel) {
                Some(CodeIntel::Overview) => code_intel::project_overview(gcx).await,
                Some(CodeIntel::Graph(query)) => code_intel::project_graph(gcx, query).await,
                Some(CodeIntel::Communities) => code_intel::project_communities(gcx).await,
                Some(CodeIntel::DeadCode(query)) => code_intel::project_dead_code(gcx, query).await,
                Some(CodeIntel::Health(query)) => code_intel::project_health(gcx, query).await,
                Some(CodeIntel::GitRisk(query)) => code_intel::project_git_risk(gcx, query).await,
                Some(CodeIntel::Duplication(query)) => {
                    code_intel::project_duplication(gcx, query).await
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
        Topic::SchedulerCron => scheduler::project_cron(gcx)
            .await
            .map_or(Projection::Unavailable, |tasks| Projection::of(&tasks)),
        Topic::SchedulerAutomation => {
            let Ok(runtime) = crate::scheduler::automation_api::active_project(gcx).await else {
                return Projection::Unavailable;
            };
            let selector = variant.and_then(definition);
            crate::scheduler::automation_api::list(
                &runtime,
                selector.as_ref().map(|s| s.id.as_str()),
            )
            .await
            .map_or(Projection::Unavailable, Projection::Snapshot)
        }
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

/// What the cron watcher wakes on and what it bumps: the process-wide ones, or a test's own,
/// so no other test can wake its watcher or refresh its topics.
#[derive(Clone)]
struct CronSignals {
    session: Arc<tokio::sync::Notify>,
    globals: Arc<tokio::sync::Notify>,
    cron: &'static ChangeSignal,
    automation: &'static ChangeSignal,
    /// Fires the retry in place of its timer.
    #[cfg(test)]
    retry_now: Option<Arc<tokio::sync::Notify>>,
    /// A cron change ready on every pass: an endless stream of them.
    #[cfg(test)]
    session_every_pass: bool,
}

impl CronSignals {
    fn process() -> Self {
        Self {
            session: crate::scheduler::session_cron_store().change_notify(),
            globals: crate::scheduler::runner_change_notify(),
            cron: &CRON_CHANGED,
            automation: &AUTOMATION_CHANGED,
            #[cfg(test)]
            retry_now: None,
            #[cfg(test)]
            session_every_pass: false,
        }
    }

    async fn retry_due(&self, retry: Duration) {
        #[cfg(test)]
        if let Some(retry_now) = &self.retry_now {
            return retry_now.notified().await;
        }
        tokio::time::sleep(retry).await
    }

    /// Durable cron writes also move the automations.json catalog revision. Every cron signal
    /// refreshes both topics: `select!` drops a notification that is ready next to another arm.
    fn changed(&self) {
        self.cron.bump();
        self.automation.bump();
    }
}

/// Retry bounds for a durable store that could not be opened.
const DURABLE_RETRY_MIN: Duration = Duration::from_secs(1);
const DURABLE_RETRY_MAX: Duration = Duration::from_secs(60);

async fn open_durable(
    gcx: Arc<GlobalContext>,
) -> Result<Option<Arc<dyn crate::scheduler::CronStore>>, String> {
    #[cfg(all(test, unix))]
    if tests::scripted_open_fails(&gcx) {
        return Err("injected durable store open failure".into());
    }
    crate::scheduler::active_durable_cron_store(gcx).await
}

fn start_cron_signals(gcx: &Arc<GlobalContext>, signals: CronSignals) {
    let workspace = gcx.workspace_changed_tx.as_ref().map(|tx| tx.subscribe());
    let closed = gcx.client_state.cancellation();
    let shutdown = gcx.shutdown.clone();
    let shutdown_flag = gcx.shutdown_flag.clone();
    let gcx_weak = Arc::downgrade(gcx);
    keyed::spawn(gcx, async move {
        let mut workspace = workspace;
        // One pass per active project.
        'project: loop {
            // `None` until the project's durable store opens: a failed open is retried on every
            // wake and on a backoff, and a later open catches up on the writes it missed.
            let mut durable: Option<Option<Arc<tokio::sync::Notify>>> = None;
            let mut retry = DURABLE_RETRY_MIN;
            let mut changed = true;
            loop {
                if shutdown_flag.load(std::sync::atomic::Ordering::Relaxed) {
                    return;
                }
                // Arm before opening and refreshing: a change while nothing waited, even during a
                // failed open, wakes the select below or is covered by this pass's bump.
                let session_changed = signals.session.notified();
                let globals_changed = signals.globals.notified();
                if durable.is_none() {
                    let Some(gcx) = gcx_weak.upgrade() else {
                        return;
                    };
                    match open_durable(gcx).await {
                        Ok(store) => {
                            durable = Some(store.map(|store| store.change_notify()));
                            changed = true;
                        }
                        // Without private runtime permissions the store can never open.
                        Err(error) if cfg!(not(unix)) => {
                            static UNSUPPORTED: std::sync::Once = std::sync::Once::new();
                            UNSUPPORTED.call_once(|| {
                                tracing::info!("insight cron signals: no durable scheduler store: {error}")
                            });
                            durable = Some(None);
                        }
                        Err(error) => tracing::warn!(
                            "insight cron signals: durable scheduler store unavailable, retrying within {retry:?}: {error}"
                        ),
                    }
                }
                let durable_changed = durable.as_ref().and_then(|notify| notify.as_ref());
                let durable_changed = durable_changed.map(|notify| notify.notified());
                if changed {
                    signals.changed();
                }
                let unbound = durable.is_none();
                #[cfg(test)]
                if signals.session_every_pass {
                    tokio::task::yield_now().await;
                    signals.session.notify_waiters();
                }
                // Biased. A project switch comes first: it restarts this loop with a catch-up that
                // covers any change ready with it, while a stream of changes must not defer it. A
                // change ready together with the retry must not be swallowed by it, since a retry
                // that fails to open announces nothing.
                changed = tokio::select! {
                    biased;
                    _ = closed.cancelled() => return,
                    _ = shutdown.cancelled() => return,
                    event = async { match &mut workspace {
                        Some(receiver) => receiver.recv().await,
                        None => std::future::pending().await,
                    } } => match event {
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                        _ => continue 'project,
                    },
                    _ = session_changed => true,
                    _ = globals_changed => true,
                    _ = async { match durable_changed {
                        Some(changed) => changed.await,
                        None => std::future::pending().await,
                    } } => true,
                    _ = signals.retry_due(retry), if unbound => {
                        retry = (retry * 2).min(DURABLE_RETRY_MAX);
                        false
                    }
                };
            }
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
    start_with(gcx, CronSignals::process());
}

fn start_with(gcx: &Arc<GlobalContext>, signals: CronSignals) {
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
    start_producer(
        gcx,
        |key| key.topic == Topic::SchedulerAutomation,
        |gcx| vec![super::project_key(gcx, Topic::SchedulerAutomation)],
        120,
        signals.automation.subscribe(),
    );
    start_producer(
        gcx,
        |key| key.topic == Topic::SchedulerCron,
        |gcx| vec![super::project_key(gcx, Topic::SchedulerCron)],
        50,
        signals.cron.subscribe(),
    );
    start_cron_signals(gcx, signals);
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

    /// A watcher only this test can wake, bumping signals only its topics follow.
    #[cfg(unix)]
    fn local_signals() -> CronSignals {
        CronSignals {
            session: Arc::default(),
            globals: Arc::default(),
            cron: Box::leak(Box::new(ChangeSignal::new())),
            automation: Box::leak(Box::new(ChangeSignal::new())),
            retry_now: None,
            session_every_pass: false,
        }
    }

    /// How a context's durable store opens from the cron watcher behave in a test.
    #[cfg(unix)]
    struct OpenScript {
        owner: usize,
        failing: bool,
        attempts: usize,
        /// Notified while that attempt is in progress.
        wake_during: Option<(usize, Arc<tokio::sync::Notify>)>,
    }

    #[cfg(unix)]
    static OPEN_SCRIPTS: std::sync::Mutex<Vec<OpenScript>> = std::sync::Mutex::new(Vec::new());

    /// Counts the attempt, wakes its scripted notify, and says whether it must fail.
    #[cfg(unix)]
    pub(super) fn scripted_open_fails(gcx: &Arc<GlobalContext>) -> bool {
        let mut scripts = OPEN_SCRIPTS.lock().unwrap();
        let owner = Arc::as_ptr(gcx) as usize;
        let Some(script) = scripts.iter_mut().find(|script| script.owner == owner) else {
            return false;
        };
        script.attempts += 1;
        if let Some((attempt, notify)) = &script.wake_during {
            if *attempt == script.attempts {
                notify.notify_waiters();
            }
        }
        script.failing
    }

    /// Fails this context's durable store opens until told otherwise; dropped, it stops scripting.
    #[cfg(unix)]
    struct FailingOpens(usize);

    #[cfg(unix)]
    impl FailingOpens {
        fn new(gcx: &Arc<GlobalContext>) -> Self {
            let owner = Arc::as_ptr(gcx) as usize;
            OPEN_SCRIPTS.lock().unwrap().push(OpenScript {
                owner,
                failing: true,
                attempts: 0,
                wake_during: None,
            });
            Self(owner)
        }

        fn update(&self, change: impl FnOnce(&mut OpenScript)) {
            let mut scripts = OPEN_SCRIPTS.lock().unwrap();
            change(
                scripts
                    .iter_mut()
                    .find(|script| script.owner == self.0)
                    .unwrap(),
            );
        }

        fn attempts(&self) -> usize {
            let mut attempts = 0;
            self.update(|script| attempts = script.attempts);
            attempts
        }
    }

    #[cfg(unix)]
    impl Drop for FailingOpens {
        fn drop(&mut self) {
            OPEN_SCRIPTS
                .lock()
                .unwrap()
                .retain(|script| script.owner != self.0);
        }
    }

    async fn fixture(observation: bool) -> (Arc<GlobalContext>, Router, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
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
            (Topic::SchedulerAutomation, None, "definition-e30"),
            (Topic::SchedulerCron, None, "cron-e30"),
            (Topic::MetricsOverview, Some("telemetry"), "telemetry-e30"),
            (
                Topic::MetricsOverview,
                Some("usage-summary-e30"),
                "usage-summary-e30=",
            ),
            (
                Topic::SchedulerAutomation,
                Some("definition-eyJpZCI6InByaXZhdGUtYXV0b21hdGlvbiJ9"),
                "definition-e30",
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
            "/scheduler/automation",
            "/scheduler/automation/private-automation",
            "/stats/llm/events",
        ] {
            let response = request(&router, "GET", path, None, false, "http://localhost").await;
            let expected =
                if path.starts_with("/scheduler/automation") || path == "/performance/telemetry" {
                    StatusCode::METHOD_NOT_ALLOWED
                } else {
                    StatusCode::NOT_FOUND
                };
            assert_eq!(response.status(), expected, "{path}");
        }
        for path in [
            "/code-intel/overview",
            "/code-intel/health",
            "/scheduler/cron",
            "/stats/llm/summary",
        ] {
            let response = request(&router, "GET", path, None, false, "http://localhost").await;
            assert_eq!(response.status(), StatusCode::OK, "{path}");
        }
    }

    #[tokio::test]
    async fn insight_topics_publish_cron_mutation_and_telemetry_reset() {
        let (gcx, router, _dir) = fixture(false).await;
        gcx.performance_telemetry.set_enabled(false);
        start(&gcx);
        let (mut stream, conn) = open(&router, false).await;
        let cron = key(&gcx, Topic::SchedulerCron, None);
        let telemetry = key(&gcx, Topic::MetricsOverview, Some("telemetry"));
        let (status, body) = control(
            &router,
            &conn,
            1,
            &[cron.clone(), telemetry.clone()],
            false,
            "http://localhost",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let mut got_cron = false;
        let mut got_telemetry = false;
        for _ in 0..12 {
            let data = frame(&mut stream).await;
            if data["type"] == "snapshot" && data["topic"] == "scheduler.cron" {
                assert!(data["payload"].is_array());
                got_cron = true;
            }
            if data["type"] == "snapshot" && data["topic"] == "metrics.overview" {
                assert_eq!(data["payload"]["enabled"], false);
                got_telemetry = true;
            }
            if got_cron && got_telemetry {
                break;
            }
        }
        assert!(got_cron && got_telemetry);
        let result = request(&router, "POST", "/scheduler/cron", Some(json!({"every":"30m","prompt":"insight bus cron fixture","description":"insight cron","isolated":true,"durable":false})), false, "http://localhost").await;
        let status = result.status();
        let added: Value =
            serde_json::from_slice(&to_bytes(result.into_body()).await.unwrap()).unwrap();
        assert!(status.is_success(), "{status}: {added}");
        let id = added["id"].as_str().unwrap();
        let updated = next_data(&mut stream, &cron).await;
        assert!(updated
            .as_array()
            .unwrap()
            .iter()
            .any(|job| job["id"] == id));
        let store = crate::scheduler::session_cron_store();
        let fired_at = chrono::Utc::now().timestamp_millis() as u64;
        store.update_fired(id, fired_at, 1).await.unwrap();
        let fired = next_data(&mut stream, &cron).await;
        let fired = fired
            .as_array()
            .unwrap()
            .iter()
            .find(|job| job["id"] == id)
            .unwrap();
        assert_eq!(fired["fire_count"], 1);
        let deleted = request(
            &router,
            "DELETE",
            &format!("/scheduler/cron/{id}"),
            None,
            false,
            "http://localhost",
        )
        .await;
        assert!(deleted.status().is_success());
        let updated = next_data(&mut stream, &cron).await;
        assert!(!updated
            .as_array()
            .unwrap()
            .iter()
            .any(|job| job["id"] == id));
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
        let component = PerfComponent::ToolRuntime;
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

    #[cfg(unix)]
    #[tokio::test]
    async fn insight_topics_private_automation_list_and_detail_follow_save_and_delete() {
        let (gcx, router, dir) = fixture(false).await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().into()];
        start(&gcx);
        let catalog = key(&gcx, Topic::SchedulerAutomation, None);
        let selector = keyed::encode_variant(
            "definition",
            &DefinitionSelector {
                id: "private-automation".into(),
            },
        )
        .unwrap();
        let detail = key(&gcx, Topic::SchedulerAutomation, Some(&selector));
        let mut list_stream = subscribe(&router, &catalog).await;
        let initial = next_data(&mut list_stream, &catalog).await;
        assert_eq!(initial["definitions"], json!([]));
        let runtime = crate::scheduler::automation_api::active_project(gcx.clone())
            .await
            .unwrap();
        let definition = serde_json::from_value(
            json!({"schema_version":1,"id":"private-automation","revision":1,
            "owner":{"kind":"project"},"description":"private automation","enabled":false,
            "trigger":{"kind":"continuous"},"action":{"kind":"collect","driver":{"type":"manual"}},
            "deliveries":[],"lifecycle":{"kind":"on_demand"},
            "policy":{"idempotent":false,"max_pending_events":10,"max_event_bytes":1024}}),
        )
        .unwrap();
        let saved = runtime
            .save(
                initial["catalog_revision"].as_u64().unwrap(),
                vec![definition],
            )
            .await
            .unwrap();
        let list = next_data(&mut list_stream, &catalog).await;
        assert_eq!(
            list["definitions"][0]["definition"]["id"],
            "private-automation"
        );
        assert_eq!(list["definitions"][0]["status"]["delivery"], Value::Null);
        let mut detail_stream = subscribe(&router, &detail).await;
        let detail_data = next_data(&mut detail_stream, &detail).await;
        assert_eq!(detail_data["definitions"], list["definitions"]);
        let result = request(&router, "DELETE", "/scheduler/automation/private-automation", Some(json!({
            "expected_catalog_revision": saved.revision, "expected_revision": saved.definitions[0].revision,
        })), false, "http://localhost").await;
        assert_eq!(result.status(), StatusCode::OK);
        assert_eq!(
            next_data(&mut list_stream, &catalog).await["definitions"],
            json!([])
        );
        gcx.client_state.cancellation().cancel();
        runtime.shutdown().await;
        runtime.sources.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn insight_automation_catalog_refreshes_after_a_durable_cron_create() {
        let (gcx, router, dir) = fixture(false).await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().into()];
        // Only this watcher's bump can refresh the topic: no other test can mask a lost one.
        start_with(&gcx, local_signals());
        let catalog = key(&gcx, Topic::SchedulerAutomation, None);
        let mut list_stream = subscribe(&router, &catalog).await;
        let initial = next_data(&mut list_stream, &catalog).await;
        let created = request(
            &router,
            "POST",
            "/scheduler/cron",
            Some(json!({"every":"30m","prompt":"durable cron fixture",
                "description":"durable cron","isolated":true,"durable":true})),
            false,
            "http://localhost",
        )
        .await;
        let status = created.status();
        let body = to_bytes(created.into_body()).await.unwrap();
        assert!(
            status.is_success(),
            "{status}: {}",
            String::from_utf8_lossy(&body)
        );
        let before = initial["catalog_revision"].as_u64().unwrap();
        let refreshed = loop {
            let snapshot = next_data(&mut list_stream, &catalog).await;
            if snapshot["catalog_revision"].as_u64().unwrap() > before {
                break snapshot;
            }
        };
        let runtime = crate::scheduler::automation_api::active_project(gcx.clone())
            .await
            .unwrap();
        let definition: refact_scheduler_core::automation::Definition =
            serde_json::from_value(json!({"schema_version":1,"id":"after-cron","revision":1,
            "owner":{"kind":"project"},"description":"after cron","enabled":false,
            "trigger":{"kind":"continuous"},"action":{"kind":"collect","driver":{"type":"manual"}},
            "deliveries":[],"lifecycle":{"kind":"on_demand"},
            "policy":{"idempotent":false,"max_pending_events":10,"max_event_bytes":1024}}))
            .unwrap();
        assert_eq!(
            runtime
                .save(before, vec![definition.clone()])
                .await
                .unwrap_err(),
            "catalog revision conflict"
        );
        runtime
            .save(
                refreshed["catalog_revision"].as_u64().unwrap(),
                vec![definition],
            )
            .await
            .unwrap();
        gcx.client_state.cancellation().cancel();
        runtime.shutdown().await;
        runtime.sources.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn insight_automation_catalog_recovers_after_a_failed_durable_store_open() {
        use crate::scheduler::CronStore;

        let (gcx, router, dir) = fixture(false).await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().into()];
        let signals = local_signals();
        let mut bumps = signals.automation.subscribe();
        let opens = FailingOpens::new(&gcx);
        start_with(&gcx, signals);
        // The watcher's first pass: its open fails, then it announces what it has.
        tokio::time::timeout(Duration::from_secs(10), bumps.changed())
            .await
            .expect("the watcher's first pass must announce")
            .unwrap();
        assert!(opens.attempts() >= 1);
        let catalog = key(&gcx, Topic::SchedulerAutomation, None);
        let mut list_stream = subscribe(&router, &catalog).await;
        let initial = next_data(&mut list_stream, &catalog).await;
        let before = initial["catalog_revision"].as_u64().unwrap();
        bumps.borrow_and_update();
        // Only the durable store sees this write, and opens keep failing until it is done:
        // the reopen can only come after it and must catch up on it.
        let job = crate::scheduler::Job::new_cron_agent_chat(
            "*/5 * * * *".into(),
            "store-only fixture".into(),
            "store only".into(),
            true,
            true,
            1,
        );
        crate::scheduler::JsonFileCronStore::new(dir.path())
            .unwrap()
            .add(job)
            .await
            .unwrap();
        opens.update(|script| script.failing = false);
        // Past the longest retry delay, so only a missing catch-up can time out.
        tokio::time::timeout(Duration::from_secs(70), bumps.changed())
            .await
            .expect("the watcher must reopen the store and announce the write it missed")
            .unwrap();
        loop {
            let snapshot = next_data(&mut list_stream, &catalog).await;
            if snapshot["catalog_revision"].as_u64().unwrap() > before {
                break;
            }
        }
        let runtime = crate::scheduler::automation_api::active_project(gcx.clone())
            .await
            .unwrap();
        gcx.client_state.cancellation().cancel();
        runtime.shutdown().await;
        runtime.sources.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn insight_watcher_announces_a_wake_that_arrives_during_a_failed_open() {
        let (gcx, _router, dir) = fixture(false).await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().into()];
        let signals = local_signals();
        let session = signals.session.clone();
        let mut bumps = signals.automation.subscribe();
        let opens = FailingOpens::new(&gcx);
        // The second open runs on a retry-timer wake, which alone announces nothing; the cron
        // change that arrives while it fails must still be announced.
        opens.update(|script| script.wake_during = Some((2, session)));
        start_with(&gcx, signals);
        tokio::time::timeout(Duration::from_secs(10), bumps.changed())
            .await
            .expect("the watcher's first pass must announce")
            .unwrap();
        bumps.borrow_and_update();
        tokio::time::timeout(Duration::from_secs(10), bumps.changed())
            .await
            .expect("a change during a failed open must be announced")
            .unwrap();
        assert!(opens.attempts() >= 2);
        gcx.client_state.cancellation().cancel();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn insight_watcher_prefers_a_cron_change_over_a_co_ready_retry() {
        let (gcx, _router, dir) = fixture(false).await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().into()];
        let mut signals = local_signals();
        let (session, retry) = (
            signals.session.clone(),
            Arc::new(tokio::sync::Notify::new()),
        );
        signals.retry_now = Some(retry.clone());
        let mut bumps = signals.automation.subscribe();
        let opens = FailingOpens::new(&gcx);
        start_with(&gcx, signals);
        tokio::time::timeout(Duration::from_secs(10), bumps.changed())
            .await
            .expect("the watcher's first pass must announce")
            .unwrap();
        bumps.borrow_and_update();
        // The watcher now waits for a change or its retry. Both become ready before it looks
        // again, and every open still fails: only the change can lead to an announcement.
        retry.notify_waiters();
        session.notify_waiters();
        tokio::time::timeout(Duration::from_secs(10), bumps.changed())
            .await
            .expect("a change ready together with the retry must be announced")
            .unwrap();
        assert!(opens.attempts() >= 2);
        gcx.client_state.cancellation().cancel();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn insight_watcher_switches_project_despite_a_stream_of_cron_changes() {
        let (gcx, _router, dir) = fixture(false).await;
        let (first, second) = (dir.path().join("first"), dir.path().join("second"));
        for project in [&first, &second] {
            std::fs::create_dir_all(project).unwrap();
        }
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![first];
        let mut signals = local_signals();
        signals.session_every_pass = true;
        let mut bumps = signals.automation.subscribe();
        // Counts opens; none fail, so only a project switch opens again.
        let opens = FailingOpens::new(&gcx);
        opens.update(|script| script.failing = false);
        start_with(&gcx, signals);
        tokio::time::timeout(Duration::from_secs(10), bumps.changed())
            .await
            .expect("the watcher's first pass must announce")
            .unwrap();
        assert_eq!(opens.attempts(), 1);
        // From now on the switch is ready together with a cron change on every pass.
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![second];
        gcx.workspace_changed_tx.as_ref().unwrap().send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while opens.attempts() < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("an endless stream of cron changes must not defer the project switch");
        gcx.client_state.cancellation().cancel();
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
        *gcx.privacy_settings.write().unwrap() = Arc::new(crate::privacy::PrivacySettings {
            privacy_rules: crate::privacy::FilePrivacySettings {
                only_send_to_servers_I_control: Vec::new(),
                blocked: vec!["**/bus-note.md".into()],
            },
            loaded_ts: u64::MAX / 2,
        });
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
