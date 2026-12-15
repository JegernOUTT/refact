//! The scheduler's topics, `scheduler.automation` and `scheduler.cron`. They moved out of core's
//! insight topics with the scheduler; core dispatches their keys here through
//! `refact_lsp::wiring::features`.

use std::sync::Arc;
use std::time::Duration;

use refact_runtime_api::event_bus::{ErrorCode, Scope, Topic, TopicKey};
use serde::{Deserialize, Serialize};

use crate::event_bus_core::keyed::{self, ChangeSignal, Producer, Projection};
use crate::event_bus_core::signals::insight::AUTOMATION_CHANGED;
use crate::global_context::GlobalContext;
use crate::http::routers::v1::scheduler;

static CRON_CHANGED: ChangeSignal = ChangeSignal::new();

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct DefinitionSelector {
    id: String,
}

fn definition(variant: &str) -> Option<DefinitionSelector> {
    keyed::decode_variant::<DefinitionSelector>(variant, "definition")
        .filter(|selector| crate::event_bus_core::hub::wire_id(&selector.id, 128))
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
        Topic::SchedulerAutomation => variant.is_none_or(|variant| definition(variant).is_some()),
        Topic::SchedulerCron => variant.is_none(),
        _ => false,
    };
    valid.then_some(()).ok_or(ErrorCode::InvalidScope)
}

async fn compute(gcx: Arc<GlobalContext>, key: TopicKey) -> Projection {
    let variant = keyed::variant(&key);
    match key.topic {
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
        |key| key.topic == Topic::SchedulerAutomation,
        |gcx| {
            vec![crate::event_bus_core::project_key(
                gcx,
                Topic::SchedulerAutomation,
            )]
        },
        120,
        signals.automation.subscribe(),
    );
    start_producer(
        gcx,
        |key| key.topic == Topic::SchedulerCron,
        |gcx| {
            vec![crate::event_bus_core::project_key(
                gcx,
                Topic::SchedulerCron,
            )]
        },
        50,
        signals.cron.subscribe(),
    );
    start_cron_signals(gcx, signals);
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
        let router = refact_lsp::http::routers::v1::make_v1_router(app.clone()).with_state(app);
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
    async fn scheduler_topics_authorize_every_key_and_reject_noncanonical_selectors() {
        let (gcx, router, _dir) = fixture(false).await;
        let (_stream, conn) = open(&router, false).await;
        let (observation_gcx, observation_router, _dir) = fixture(true).await;
        let (_observation_stream, observation_conn) = open(&observation_router, true).await;
        for (i, (topic, variant, bad_variant)) in [
            (Topic::SchedulerAutomation, None, "definition-e30"),
            (Topic::SchedulerCron, None, "cron-e30"),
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
    async fn scheduler_topics_retire_passive_routes_but_hold_dashboard_handoff_routes() {
        let (_gcx, router, _dir) = fixture(false).await;
        for path in [
            "/scheduler/automation",
            "/scheduler/automation/private-automation",
        ] {
            let response = request(&router, "GET", path, None, false, "http://localhost").await;
            assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED, "{path}");
        }
        for path in ["/scheduler/cron"] {
            let response = request(&router, "GET", path, None, false, "http://localhost").await;
            assert_eq!(response.status(), StatusCode::OK, "{path}");
        }
    }

    /// Split from core's cron-and-telemetry insight test: the cron topic follows a session
    /// schedule's creation, firing and deletion. The telemetry half stays in core's insight topics.
    #[tokio::test]
    async fn scheduler_topics_publish_cron_mutation() {
        let (gcx, router, _dir) = fixture(false).await;
        start(&gcx);
        let (mut stream, conn) = open(&router, false).await;
        let cron = key(&gcx, Topic::SchedulerCron, None);
        let (status, body) = control(
            &router,
            &conn,
            1,
            std::slice::from_ref(&cron),
            false,
            "http://localhost",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let mut got_cron = false;
        for _ in 0..12 {
            let data = frame(&mut stream).await;
            if data["type"] == "snapshot" && data["topic"] == "scheduler.cron" {
                assert!(data["payload"].is_array());
                got_cron = true;
                break;
            }
        }
        assert!(got_cron);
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
        // Canonical like every project root in production: the durable store opens a root one
        // component at a time without following symlinks, so a temp dir under a symlink
        // (macOS's `/var` -> `/private/var`) fails with ENOTDIR.
        let root = dunce::canonicalize(dir.path()).unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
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
        crate::scheduler::JsonFileCronStore::new(&root)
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
}
