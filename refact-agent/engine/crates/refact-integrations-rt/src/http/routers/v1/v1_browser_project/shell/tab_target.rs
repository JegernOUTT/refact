use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use headless_chrome::browser::transport::ConnectionClosed;
use headless_chrome::{Browser, Tab};
use refact_browser::tab_gate::{
    gate_use_label, CaptureState, GateUse, InputHealth, InputReason, TabGate, TabGateGuard,
};
use refact_browser::visibility::VisibilityLease;
use refact_browser::{RuntimeOwnership, WorldManager};

use super::super::{
    blocking_within, capture_refusal, check_fence, classify_renderer_error,
    coordinate_capture_state, failure_status, input_stale_response, live_runtime, scope,
    send_input_plan, stale_frame, stalled_input_response, tab_by_id, FenceError, InputPlan,
    RendererFailureKind, RuntimeArc, TabFence, TabInput, INPUT_FAILURE, INPUT_UNSENT_FAILURE,
    RENDERER_DEADLINE, UI_LOCK_WAIT,
};
use crate::app_state::AppState;
use crate::custom_error::ScratchError;
use crate::integrations::browser_runtime::project_browser::ProjectBrowserScope;
use crate::integrations::browser_runtime::BrowserRuntime;

pub(super) struct TabTarget {
    pub(super) runtime_id: String,
    pub(super) tab_id: String,
    pub(super) runtime: RuntimeArc,
    pub(super) tab: Arc<Tab>,
    pub(super) gate: Arc<TabGate>,
    pub(super) fence: TabFence,
    pub(super) ownership: Arc<RuntimeOwnership>,
    pub(super) world: WorldManager,
    pub(super) browser: Browser,
    scope: ProjectBrowserScope,
}

pub(super) struct InputGate {
    pub(super) guard: TabGateGuard,
    _lease: Option<VisibilityLease>,
}

pub(super) struct Coordinates<'a> {
    pub(super) revision: Option<&'a str>,
}

pub(super) fn runtime_busy(detail: impl Into<String>) -> Response {
    super::error(StatusCode::SERVICE_UNAVAILABLE, "runtime_busy", detail)
}

pub(super) fn fence_document(guard: &TabGateGuard, revision: Option<&str>) -> Result<(), Response> {
    if let Some(refusal) = capture_refusal(coordinate_capture_state(guard, revision.is_some())) {
        return Err(refusal.into_response());
    }
    if revision.is_some_and(|expected| !guard.accepts_spatial(expected)) {
        return Err(stale_frame().into_response());
    }
    Ok(())
}

pub(super) fn invalid(detail: impl Into<String>) -> Response {
    super::error(StatusCode::UNPROCESSABLE_ENTITY, "invalid_request", detail)
}

pub(super) fn shutting_down() -> Response {
    super::error(
        StatusCode::SERVICE_UNAVAILABLE,
        "engine_shutting_down",
        "the engine is shutting down; the request was not applied",
    )
}

fn stale_runtime() -> Response {
    super::error(
        StatusCode::CONFLICT,
        "stale_runtime",
        "stale runtime_id: the project browser was replaced; refresh its status",
    )
}

fn tab_gone() -> Response {
    super::error(
        StatusCode::GONE,
        "tab_gone",
        "stale tab_id: no such tab; refresh before sending requests",
    )
}

pub(super) fn browser_error(error: &str, effect: &str) -> Response {
    let detail = match classify_renderer_error(error) {
        RendererFailureKind::TimedOut => {
            format!("the browser did not answer in time; {effect}")
        }
        RendererFailureKind::PageChanging => format!("the page is changing; {effect}"),
        RendererFailureKind::Failed => format!(
            "{effect}: {}",
            refact_core::string_utils::redact_sensitive(error)
        ),
    };
    super::error(StatusCode::BAD_GATEWAY, "browser_error", detail)
}

fn tab_busy(holder: GateUse, skipped: &str) -> Response {
    (
        StatusCode::CONFLICT,
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({
            "detail": format!("this tab is busy with {}; {skipped}", gate_use_label(holder)),
            "code": "tab_busy",
            "holder": if holder == GateUse::Tool { "agent" } else { "user" },
        })),
    )
        .into_response()
}

fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn scratch(error: ScratchError) -> Response {
    match error.status_code {
        StatusCode::NOT_FOUND => super::error(StatusCode::NOT_FOUND, "not_found", error.message),
        StatusCode::UNPROCESSABLE_ENTITY => invalid(error.message),
        StatusCode::GONE => tab_gone(),
        _ => super::error(StatusCode::BAD_GATEWAY, "browser_error", error.message),
    }
}

fn fence_failure(error: ScratchError, fence: &TabFence) -> Response {
    if !fence.ownership.is_current_generation() || !fence.current() {
        return stale_runtime();
    }
    scratch(error)
}

pub(super) async fn resolve(
    app: &AppState,
    runtime_id: &str,
    tab_id: &str,
) -> Result<TabTarget, Response> {
    if app.runtime.shutdown_flag.load(Ordering::Relaxed) {
        return Err(shutting_down());
    }
    for (name, value) in [("runtime_id", runtime_id), ("tab_id", tab_id)] {
        if !valid_id(value) {
            return Err(invalid(format!(
                "{name} must be 1 to 64 ASCII letters, digits, underscores or hyphens"
            )));
        }
    }
    let scope = scope(app).await.map_err(super::scope_unavailable)?;
    let (current_id, runtime) = tokio::time::timeout(UI_LOCK_WAIT, live_runtime(app, &scope))
        .await
        .map_err(|_| runtime_busy("the project browser registry is busy; it is safe to retry"))?
        .map_err(scratch)?;
    let mut guard = tokio::time::timeout(UI_LOCK_WAIT, runtime.lock())
        .await
        .map_err(|_| {
            runtime_busy("the project browser is busy with another operation; it is safe to retry")
        })?;
    if !guard.ownership.is_current_generation() {
        return Err(stale_runtime());
    }
    let tab = tab_by_id(&guard, tab_id);
    check_fence(runtime_id, &current_id, tab.is_some()).map_err(|error| match error {
        FenceError::RuntimeChanged => stale_runtime(),
        FenceError::TabChanged => tab_gone(),
    })?;
    let tab = tab.ok_or_else(tab_gone)?;
    let gate = guard.tab_gate(tab_id);
    let fence = TabFence::new(&guard, tab.clone());
    let target = TabTarget {
        runtime_id: current_id,
        tab_id: tab_id.to_owned(),
        ownership: guard.ownership.clone(),
        world: guard.world_manager.clone(),
        browser: guard.browser.clone(),
        runtime: runtime.clone(),
        tab,
        gate,
        fence,
        scope,
    };
    drop(guard);
    Ok(target)
}

pub(super) async fn take_input_gate(
    app: &AppState,
    target: &TabTarget,
    skipped: &str,
) -> Result<InputGate, Response> {
    let shutdown = &app.runtime.shutdown_flag;
    let lease = target.fence.admit(app, &target.scope, skipped).await;
    if shutdown.load(Ordering::Relaxed) {
        return Err(shutting_down());
    }
    let lease = lease.map_err(|error| fence_failure(error, &target.fence))?;
    let guard = blocking_within(RENDERER_DEADLINE, || {
        target
            .gate
            .acquire(GateUse::Input, Instant::now() + RENDERER_DEADLINE)
    });
    if shutdown.load(Ordering::Relaxed) {
        return Err(shutting_down());
    }
    let guard = guard.map_err(|holder| tab_busy(holder, skipped))?;
    lock_current(target, &format!("; {skipped}")).await?.touch();
    Ok(InputGate {
        guard,
        _lease: lease,
    })
}

pub(super) async fn lock_current<'a>(
    target: &'a TabTarget,
    effect: &str,
) -> Result<tokio::sync::MutexGuard<'a, BrowserRuntime>, Response> {
    let fence = &target.fence;
    let locked = tokio::time::timeout(UI_LOCK_WAIT, target.runtime.lock()).await;
    if !fence.ownership.is_current_generation() || !fence.current() {
        return Err(stale_runtime());
    }
    let runtime = locked.map_err(|_| {
        runtime_busy(format!(
            "the browser could not verify the tab before the deadline{effect}"
        ))
    })?;
    fence
        .validate(&runtime, effect)
        .map_err(|error| fence_failure(error, fence))?;
    Ok(runtime)
}

pub(super) async fn confirm_current(target: &TabTarget, effect: &str) -> Result<(), Response> {
    lock_current(target, effect).await.map(drop)
}

pub(super) async fn send_plan(
    app: &AppState,
    target: &TabTarget,
    gate: &InputGate,
    plan: InputPlan,
    coordinates: Option<Coordinates<'_>>,
) -> Result<InputHealth, Response> {
    let guard = &gate.guard;
    let spatial = coordinates.is_some();
    let revision = coordinates.and_then(|coordinates| coordinates.revision);
    let tokened = revision.is_some();
    if spatial {
        fence_document(guard, revision)?;
    }
    if app.runtime.shutdown_flag.load(Ordering::Relaxed) {
        return Err(shutting_down());
    }
    if let Err(input) = guard.admit_input(
        plan.capacity(),
        Instant::now(),
        target.fence.epoch,
        target.tab.is_transport_open(),
    ) {
        let detail = match input.reason {
            Some(InputReason::AckTimeout) => {
                "The page is not responding to browser input. This input was not sent."
            }
            Some(InputReason::Backlog) => {
                "The page has too much unconfirmed input. This input was not sent."
            }
            _ => {
                return Err(browser_error(
                    &ConnectionClosed {}.to_string(),
                    "the input was not sent",
                ))
            }
        };
        return Err(
            stalled_input_response(&target.runtime_id, &target.tab_id, input, detail)
                .into_response(),
        );
    }
    let result = send_input_plan(guard, &mut TabInput(&target.tab), plan, || {
        revision.is_none_or(|expected| guard.accepts_spatial(expected))
            && !(spatial && coordinate_capture_state(guard, tokened) != CaptureState::Clear)
    });
    let input = target.gate.input_health(
        Instant::now(),
        target.fence.epoch,
        target.tab.is_transport_open(),
    );
    match result {
        Ok(()) => Ok(input),
        Err(failure) => {
            if let Some(stale) = input_stale_response(&failure) {
                return Err(stale.into_response());
            }
            let effect_possible = failure.effect_possible;
            let error = failure_status(
                &target.runtime,
                &target.fence,
                failure.error,
                if effect_possible {
                    &INPUT_FAILURE
                } else {
                    &INPUT_UNSENT_FAILURE
                },
                if effect_possible {
                    "; the input may have been applied"
                } else {
                    "; the input was not sent"
                },
            )
            .await;
            Err(fence_failure(error, &target.fence))
        }
    }
}

#[cfg(test)]
pub(super) mod support {
    use std::sync::Arc;
    use std::time::Duration;

    use axum::extract::ConnectInfo;
    use axum::http::{header, Method, Request, StatusCode};
    use axum::response::Html;
    use axum::routing::get;
    use axum::Router;
    use headless_chrome::{Browser, Tab};
    use hyper::body::to_bytes;
    use hyper::Body;
    use refact_browser::tab_gate::{GateUse, TabGate};
    use refact_browser::{RuntimeOwnership, WorldManager};
    use serde_json::{json, Value};
    use tower::ServiceExt;

    use super::super::super::tests::{
        eval_string, gate_of, open_served_tab, post, request, LiveProject,
    };
    use crate::app_state::AppState;

    pub(in crate::http::routers::v1::v1_browser_project::shell) const STOPPER: &str = "<!doctype html><title>stopper</title><p id=hit style='margin:0;padding:20px'>stopped</p><script>addEventListener('contextmenu', (e) => e.stopImmediatePropagation(), true)</script>";

    const PAGES: [(&str, &str); 7] = [
        (
            "/shell-find.html",
            include_str!("../../../../../../../../tests/browser_fixtures/shell-find.html"),
        ),
        (
            "/shell-find-frame.html",
            include_str!("../../../../../../../../tests/browser_fixtures/shell-find-frame.html"),
        ),
        (
            "/shell-contextmenu.html",
            include_str!("../../../../../../../../tests/browser_fixtures/shell-contextmenu.html"),
        ),
        (
            "/shell-contextmenu-frame.html",
            include_str!(
                "../../../../../../../../tests/browser_fixtures/shell-contextmenu-frame.html"
            ),
        ),
        (
            "/shell-clipboard.html",
            include_str!("../../../../../../../../tests/browser_fixtures/shell-clipboard.html"),
        ),
        (
            "/shell-clipboard-frame.html",
            include_str!(
                "../../../../../../../../tests/browser_fixtures/shell-clipboard-frame.html"
            ),
        ),
        ("/stopper.html", STOPPER),
    ];

    async fn serve_site() -> (String, tokio::task::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let mut router = Router::new();
        for (path, body) in PAGES {
            router = router.route(path, get(move || async move { Html(body) }));
        }
        let server = tokio::spawn(async move {
            axum::Server::from_tcp(listener)
                .unwrap()
                .serve(router.into_make_service())
                .await
                .unwrap();
        });
        (base, server)
    }

    pub(in crate::http::routers::v1::v1_browser_project::shell) struct Peer {
        pub(in crate::http::routers::v1::v1_browser_project::shell) tab: Arc<Tab>,
        pub(in crate::http::routers::v1::v1_browser_project::shell) tab_id: String,
    }

    pub(in crate::http::routers::v1::v1_browser_project::shell) struct Site {
        pub(in crate::http::routers::v1::v1_browser_project::shell) live: LiveProject,
        pub(in crate::http::routers::v1::v1_browser_project::shell) tab: Arc<Tab>,
        pub(in crate::http::routers::v1::v1_browser_project::shell) tab_id: String,
        pub(in crate::http::routers::v1::v1_browser_project::shell) base: String,
        server: tokio::task::JoinHandle<()>,
    }

    impl Site {
        pub(in crate::http::routers::v1::v1_browser_project::shell) async fn open(
            path: &str,
        ) -> Self {
            assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
            let live = LiveProject::start().await;
            let (base, server) = serve_site().await;
            let tab = open_served_tab(&live.ensured.runtime, format!("{base}{path}")).await;
            let tab_id = tab.get_target_id().to_string();
            Self {
                live,
                tab,
                tab_id,
                base,
                server,
            }
        }

        pub(in crate::http::routers::v1::v1_browser_project::shell) fn fences(&self) -> Value {
            json!({"runtime_id": self.live.ensured.runtime_id, "tab_id": self.tab_id})
        }

        pub(in crate::http::routers::v1::v1_browser_project::shell) async fn call(
            &self,
            route: &str,
            body: Value,
        ) -> (StatusCode, Value) {
            let mut request = self.fences();
            request
                .as_object_mut()
                .unwrap()
                .extend(body.as_object().unwrap().clone());
            post(&self.live.router, route, request).await
        }

        pub(in crate::http::routers::v1::v1_browser_project::shell) fn eval(
            &self,
            expression: &str,
        ) -> String {
            tokio::task::block_in_place(|| eval_string(&self.tab, expression))
        }

        pub(in crate::http::routers::v1::v1_browser_project::shell) fn center(
            &self,
            selector: &str,
        ) -> (f64, f64) {
            let point = self.eval(&format!(
                "JSON.stringify((() => {{ const r = document.querySelector({selector:?}).getBoundingClientRect(); return [r.x + r.width / 2, r.y + r.height / 2]; }})())"
            ));
            serde_json::from_str(&point).unwrap()
        }

        pub(in crate::http::routers::v1::v1_browser_project::shell) fn spawn_post(
            &self,
            route: &'static str,
            body: Value,
        ) -> tokio::task::JoinHandle<(StatusCode, Value)> {
            let router = self.live.router.clone();
            tokio::spawn(async move {
                let response = router
                    .oneshot(request(route, Body::from(body.to_string())))
                    .await
                    .unwrap();
                let status = response.status();
                let bytes = to_bytes(response.into_body()).await.unwrap();
                (status, serde_json::from_slice(&bytes).unwrap_or_default())
            })
        }

        pub(in crate::http::routers::v1::v1_browser_project::shell) fn fences_for(
            &self,
            tab_id: &str,
        ) -> Value {
            json!({"runtime_id": self.live.ensured.runtime_id, "tab_id": tab_id})
        }

        pub(in crate::http::routers::v1::v1_browser_project::shell) async fn open_peer(
            &self,
            url: &str,
        ) -> Peer {
            let tab = open_served_tab(&self.live.ensured.runtime, url.to_owned()).await;
            let tab_id = tab.get_target_id().to_string();
            Peer {
                tab,
                tab_id,
            }
        }

        pub(in crate::http::routers::v1::v1_browser_project::shell) fn eval_on(
            &self,
            peer: &Peer,
            expression: &str,
        ) -> String {
            tokio::task::block_in_place(|| eval_string(&peer.tab, expression))
        }

        pub(in crate::http::routers::v1::v1_browser_project::shell) async fn parts(
            &self,
        ) -> (Browser, WorldManager, Arc<RuntimeOwnership>) {
            let runtime = self.live.ensured.runtime.lock().await;
            (
                runtime.browser.clone(),
                runtime.world_manager.clone(),
                runtime.ownership.clone(),
            )
        }

        pub(in crate::http::routers::v1::v1_browser_project::shell) async fn gate_of_tab(
            &self,
            tab_id: &str,
        ) -> Arc<TabGate> {
            gate_of(&self.live.ensured.runtime, tab_id).await
        }

        pub(in crate::http::routers::v1::v1_browser_project::shell) async fn gate(
            &self,
        ) -> Arc<TabGate> {
            self.gate_of_tab(&self.tab_id).await
        }

        pub(in crate::http::routers::v1::v1_browser_project::shell) async fn revision_of(
            &self,
            tab_id: &str,
        ) -> String {
            let gate = self.gate_of_tab(tab_id).await;
            for _ in 0..20 {
                gate.invalidate_spatial();
                let revision = gate.spatial_revision().expect("a minted revision");
                assert!(
                    gate.publish_spatial(revision),
                    "the minted revision can be published"
                );
                tokio::time::sleep(Duration::from_millis(60)).await;
                if gate.spatial_revision() == Some(revision) {
                    return revision.to_string();
                }
            }
            panic!("the page kept moving the view");
        }

        pub(in crate::http::routers::v1::v1_browser_project::shell) async fn revision(
            &self,
        ) -> String {
            self.revision_of(&self.tab_id).await
        }

        pub(in crate::http::routers::v1::v1_browser_project::shell) async fn wait_until_retired(
            &self,
            revision: &str,
        ) {
            let gate = self.gate().await;
            let revision: u64 = revision.parse().unwrap();
            tokio::time::timeout(Duration::from_secs(10), async {
                while !gate
                    .spatial_revision()
                    .is_some_and(|current| current != revision)
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the page transition retires the published revision");
        }

        pub(in crate::http::routers::v1::v1_browser_project::shell) async fn navigate(
            &self,
            url: &str,
            retired: &str,
        ) {
            tokio::task::block_in_place(|| {
                self.tab
                    .navigate_to(url)
                    .unwrap()
                    .wait_until_navigated()
                    .unwrap()
            });
            self.wait_until_retired(retired).await;
            tokio::time::sleep(Duration::from_millis(150)).await;
        }

        pub(in crate::http::routers::v1::v1_browser_project::shell) async fn wait_for_input_gate(
            &self,
        ) {
            let gate = self.gate().await;
            tokio::time::timeout(Duration::from_secs(10), async {
                while gate.holder() != Some(GateUse::Input) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the request takes the Input gate");
        }

        pub(in crate::http::routers::v1::v1_browser_project::shell) async fn stop(self) {
            self.server.abort();
            self.live.stop().await;
        }
    }

    pub(in crate::http::routers::v1::v1_browser_project::shell) async fn router(
    ) -> (AppState, tempfile::TempDir, axum::Router) {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let project = tempfile::tempdir().unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![project.path().into()];
        let app = AppState::from_gcx(gcx).await;
        let router = crate::http::routers::make_refact_http_server(app.clone());
        (app, project, router)
    }

    pub(in crate::http::routers::v1::v1_browser_project::shell) async fn send(
        router: &axum::Router,
        route: &str,
        body: Vec<u8>,
    ) -> (StatusCode, Value) {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!("/v1/browser/project/{route}"))
                    .header(header::HOST, "127.0.0.1:8463")
                    .header(header::CONTENT_TYPE, "application/json")
                    .extension(ConnectInfo(
                        "127.0.0.1:62841".parse::<std::net::SocketAddr>().unwrap(),
                    ))
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body()).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::task::Poll;
    use std::time::Duration;

    use super::support::Site;
    use super::*;
    use hyper::body::to_bytes;
    use serde_json::{json, Value};

    async fn read(response: Response) -> (StatusCode, Value, Option<String>) {
        let status = response.status();
        let cache = response
            .headers()
            .get(header::CACHE_CONTROL)
            .map(|value| value.to_str().unwrap().to_owned());
        let bytes = to_bytes(response.into_body()).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap(), cache)
    }

    #[test]
    fn ids_are_one_to_sixty_four_url_safe_characters() {
        assert!(valid_id("abc_DEF-123"));
        assert!(valid_id(&"a".repeat(64)));
        let long = "a".repeat(65);
        for bad in ["", "a b", "a/b", "é", "a.b", long.as_str()] {
            assert!(!valid_id(bad), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn a_busy_gate_names_who_holds_it() {
        for (holder, who) in [
            (GateUse::Tool, "agent"),
            (GateUse::Input, "user"),
            (GateUse::Frame, "user"),
            (GateUse::Resize, "user"),
            (GateUse::Navigate, "user"),
        ] {
            let (status, body, cache) = read(tab_busy(holder, "the input was not sent")).await;
            assert_eq!(status, StatusCode::CONFLICT);
            assert_eq!(
                (body["code"].as_str(), body["holder"].as_str()),
                (Some("tab_busy"), Some(who))
            );
            assert!(body["detail"]
                .as_str()
                .unwrap()
                .contains(gate_use_label(holder)));
            assert_eq!(cache.as_deref(), Some("no-store"));
        }
    }

    #[tokio::test]
    async fn renderer_failures_are_bad_gateways_that_say_what_happened() {
        for (error, expected) in [
            ("CDP command deadline exceeded", "did not answer in time"),
            ("Target closed", "the page is changing"),
            (
                "Some unexpected failure",
                "the input was not sent: Some unexpected failure",
            ),
        ] {
            let (status, body, _) = read(browser_error(error, "the input was not sent")).await;
            assert_eq!(status, StatusCode::BAD_GATEWAY);
            assert_eq!(body["code"], "browser_error");
            assert!(
                body["detail"].as_str().unwrap().contains(expected),
                "{body}"
            );
        }
    }

    #[tokio::test]
    async fn runtime_errors_map_to_the_contract_codes() {
        for (status, expected, code) in [
            (StatusCode::NOT_FOUND, StatusCode::NOT_FOUND, "not_found"),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_request",
            ),
            (StatusCode::GONE, StatusCode::GONE, "tab_gone"),
            (
                StatusCode::CONFLICT,
                StatusCode::BAD_GATEWAY,
                "browser_error",
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                StatusCode::BAD_GATEWAY,
                "browser_error",
            ),
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                StatusCode::BAD_GATEWAY,
                "browser_error",
            ),
        ] {
            let (got, body, _) = read(scratch(ScratchError::new(status, "detail".into()))).await;
            assert_eq!(
                (got, body["code"].as_str()),
                (expected, Some(code)),
                "{status}"
            );
        }
    }

    #[tokio::test]
    async fn shutdown_is_reported_with_its_own_code() {
        let (status, body, _) = read(shutting_down()).await;
        assert_eq!(
            (status, body["code"].as_str()),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Some("engine_shutting_down")
            )
        );
    }

    fn input_gate(gate: &Arc<TabGate>) -> InputGate {
        InputGate {
            guard: gate.acquire(GateUse::Input, Instant::now()).unwrap(),
            _lease: None,
        }
    }

    #[tokio::test]
    async fn the_document_fence_accepts_only_the_published_revision() {
        let gate = Arc::new(TabGate::default());
        gate.invalidate_spatial();
        let first = gate.spatial_revision().unwrap();
        let held = input_gate(&gate);
        let first_text = first.to_string();
        let refused = fence_document(&held.guard, Some(first_text.as_str())).unwrap_err();
        let (status, body, _) = read(refused).await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::CONFLICT, Some("stale_frame")),
            "a revision nobody painted yet is not a document the user saw"
        );
        assert_eq!(
            body["detail"],
            "stale browser frame; the input was not sent"
        );
        assert!(gate.publish_spatial(first));
        assert!(fence_document(&held.guard, Some(first_text.as_str())).is_ok());
        for wrong in [
            String::new(),
            "0".into(),
            "abc".into(),
            "-1".into(),
            format!(" {first}"),
            format!("{first}x"),
            (first + 1).to_string(),
        ] {
            let refused = fence_document(&held.guard, Some(wrong.as_str())).unwrap_err();
            let (status, body, _) = read(refused).await;
            assert_eq!(
                (status, body["code"].as_str()),
                (StatusCode::CONFLICT, Some("stale_frame")),
                "{wrong:?}"
            );
        }
        gate.invalidate_spatial();
        let refused = fence_document(&held.guard, Some(first_text.as_str())).unwrap_err();
        let (status, body, _) = read(refused).await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::CONFLICT, Some("stale_frame")),
            "a view that moved on retires the revision it had published"
        );
        assert!(fence_document(&held.guard, None).is_ok());
    }

    #[tokio::test]
    async fn a_capture_in_flight_is_reported_before_the_revision_is_judged() {
        let gate = Arc::new(TabGate::default());
        gate.invalidate_spatial();
        let painted = gate.spatial_revision().unwrap();
        assert!(gate.publish_spatial(painted));
        {
            let frame = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
            assert!(frame.begin_capture(painted));
            frame.leave_capture_pending(Box::new(|| Poll::Pending));
        }
        let held = input_gate(&gate);
        let revisions = [None, Some(painted.to_string()), Some("999999".to_owned())];
        for revision in &revisions {
            let refused = fence_document(&held.guard, revision.as_deref()).unwrap_err();
            let (status, body, _) = read(refused).await;
            assert_eq!(
                (status, body["code"].as_str()),
                (StatusCode::CONFLICT, Some("capture_pending")),
                "{revision:?}"
            );
        }
        assert_eq!(
            gate.settle_capture(Instant::now() + Duration::from_secs(11)),
            CaptureState::Unresolved
        );
        for revision in &revisions {
            let refused = fence_document(&held.guard, revision.as_deref()).unwrap_err();
            let (status, body, _) = read(refused).await;
            assert_eq!(
                (status, body["code"].as_str()),
                (StatusCode::CONFLICT, Some("capture_unresolved")),
                "{revision:?}"
            );
            assert!(body["detail"]
                .as_str()
                .unwrap()
                .contains("close and reopen the tab"));
        }
    }

    fn find_body() -> Value {
        json!({"query": "kiwi", "match_case": false, "whole_word": false, "action": "find", "find_seq": 1})
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn a_busy_runtime_mutex_gives_every_shell_route_a_bounded_retryable_runtime_busy_with_real_chrome(
    ) {
        let site = Site::open("/shell-find.html").await;
        let revision = site.revision().await;
        let routes = [
            ("find", find_body()),
            (
                "context_menu",
                json!({"x": 10.0, "y": 10.0, "modifiers": []}),
            ),
            (
                "clipboard/copy",
                json!({"action": "copy", "spatial_revision": revision}),
            ),
            (
                "clipboard/paste",
                json!({"text": "x", "spatial_revision": revision}),
            ),
        ];
        let runtime = site.live.ensured.runtime.clone();
        let held = runtime.lock().await;
        for (route, body) in routes {
            let started = Instant::now();
            let (status, reply) =
                tokio::time::timeout(Duration::from_secs(6), site.call(route, body))
                    .await
                    .unwrap_or_else(|_| panic!("{route} must answer within its bound"));
            assert_eq!(
                (status, reply["code"].as_str()),
                (StatusCode::SERVICE_UNAVAILABLE, Some("runtime_busy")),
                "{route}: {reply}"
            );
            assert!(
                started.elapsed() < Duration::from_secs(4),
                "{route} took {:?}",
                started.elapsed()
            );
        }
        drop(held);
        let (status, reply) = site.call("find", find_body()).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        site.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn a_busy_registry_gives_a_bounded_retryable_runtime_busy_with_real_chrome() {
        let site = Site::open("/shell-find.html").await;
        let registry = site.live.app.integrations.browser_runtimes.lock().await;
        let started = Instant::now();
        let (status, reply) =
            tokio::time::timeout(Duration::from_secs(6), site.call("find", find_body()))
                .await
                .expect("the registry lookup must be bounded");
        drop(registry);
        assert_eq!(
            (status, reply["code"].as_str()),
            (StatusCode::SERVICE_UNAVAILABLE, Some("runtime_busy")),
            "{reply}"
        );
        assert!(started.elapsed() < Duration::from_secs(4));
        let (status, reply) = site.call("find", find_body()).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        site.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn a_busy_runtime_mutex_after_the_dispatch_is_runtime_busy_and_says_the_input_was_sent_with_real_chrome(
    ) {
        let site = Site::open("/shell-clipboard.html").await;
        site.eval("document.getElementById('target').focus(); 0");
        let revision = site.revision().await;
        site.eval("setTimeout(() => { const end = Date.now() + 1500; while (Date.now() < end) {} }, 0); 0");
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut body = site.fences();
        body["text"] = json!("SENT-ANYWAY");
        body["spatial_revision"] = json!(revision);
        let request = site.spawn_post("clipboard/paste", body);
        site.wait_for_input_gate().await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let runtime = site.live.ensured.runtime.clone();
        let held = runtime.lock().await;
        let (status, reply) = request.await.unwrap();
        drop(held);
        assert_eq!(
            (status, reply["code"].as_str()),
            (StatusCode::SERVICE_UNAVAILABLE, Some("runtime_busy")),
            "{reply}"
        );
        assert!(
            reply["detail"]
                .as_str()
                .unwrap()
                .contains("the paste was sent"),
            "{reply}"
        );
        assert_eq!(
            site.eval("document.getElementById('target').value"),
            "SENT-ANYWAY",
            "the paste was applied even though the confirmation was busy"
        );
        site.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn a_busy_runtime_mutex_while_the_gate_is_awaited_is_runtime_busy_and_nothing_is_sent_with_real_chrome(
    ) {
        let site = Site::open("/shell-clipboard.html").await;
        site.eval("document.getElementById('target').focus(); 0");
        let revision = site.revision().await;
        let gate = site.gate().await;
        let held_gate = gate
            .acquire(GateUse::Frame, Instant::now() + Duration::from_secs(1))
            .unwrap();
        let mut body = site.fences();
        body["text"] = json!("NEVER");
        body["spatial_revision"] = json!(revision);
        let request = site.spawn_post("clipboard/paste", body);
        tokio::time::sleep(Duration::from_millis(400)).await;
        let runtime = site.live.ensured.runtime.clone();
        let held_runtime = runtime.lock().await;
        drop(held_gate);
        let (status, reply) = tokio::time::timeout(Duration::from_secs(8), request)
            .await
            .expect("the verification under the gate is bounded")
            .unwrap();
        drop(held_runtime);
        assert_eq!(
            (status, reply["code"].as_str()),
            (StatusCode::SERVICE_UNAVAILABLE, Some("runtime_busy")),
            "{reply}"
        );
        assert!(
            reply["detail"]
                .as_str()
                .unwrap()
                .contains("the paste was not sent"),
            "{reply}"
        );
        assert_eq!(
            site.eval("document.getElementById('target').value"),
            "",
            "nothing was pasted"
        );
        assert_eq!(site.eval("String(window.pasteEvents.length)"), "0");
        site.stop().await;
    }
}
