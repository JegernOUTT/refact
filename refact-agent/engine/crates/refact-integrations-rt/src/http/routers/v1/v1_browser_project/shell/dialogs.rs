use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{rejection::BytesRejection, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use refact_browser::shell::auth::AuthAnswer;
use refact_browser::shell::events::DialogClosedBy;
use refact_browser::shell::PromptError;
use refact_browser::RuntimeOwnership;
use serde::Deserialize;

use super::tab_target::{browser_error, invalid};
use super::uploads::{body, ids};
use crate::app_state::AppState;
use crate::integrations::browser_runtime::runtime_owner_record;

const MAX_PROMPT_TEXT: usize = 8192;
const MAX_CREDENTIAL: usize = 4096;
const DIALOG_EFFECT: &str = "the dialog may not have been answered; it is safe to retry";
const AUTH_EFFECT: &str = "the sign-in request may not have been answered; it is safe to retry";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DialogRespond {
    runtime_id: String,
    tab_id: String,
    dialog_id: String,
    accept: bool,
    #[serde(default)]
    prompt_text: Option<String>,
    #[serde(default)]
    suppress_further: bool,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum AuthAction {
    Provide,
    Cancel,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AuthRespond {
    runtime_id: String,
    tab_id: String,
    auth_id: String,
    action: AuthAction,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    password: Option<String>,
}

async fn current_runtime(
    app: &AppState,
    runtime_id: &str,
) -> Result<Arc<RuntimeOwnership>, Response> {
    let scope = super::super::scope(app)
        .await
        .map_err(super::scope_unavailable)?;
    let owner = scope.owner_id();
    runtime_owner_record(runtime_id)
        .filter(|ownership| {
            ownership.is_current_generation()
                && ownership.shell_events().is_some()
                && ownership.attached_chat_id().as_deref() == Some(owner.as_str())
        })
        .ok_or_else(|| {
            super::error(
                StatusCode::CONFLICT,
                "stale_runtime",
                "runtime_id is not the project's current browser runtime; refresh its status",
            )
        })
}

fn tab_gone() -> Response {
    super::error(StatusCode::GONE, "tab_gone", "stale tab_id: no such tab")
}

async fn answered(
    effect: &str,
    answer: impl FnOnce() -> Result<(), PromptError> + Send + 'static,
) -> Response {
    match tokio::task::spawn_blocking(answer).await {
        Ok(Ok(())) => Json(serde_json::json!({"ok": true})).into_response(),
        Ok(Err(PromptError::Stale)) => super::error(
            StatusCode::CONFLICT,
            "stale_prompt",
            "this prompt is no longer pending",
        ),
        Ok(Err(PromptError::Failed(error))) => browser_error(&error, effect),
        Err(error) => browser_error(&error.to_string(), effect),
    }
}

pub(super) async fn dialog_respond(
    State(app): State<AppState>,
    bytes: Result<Bytes, BytesRejection>,
) -> Response {
    let request: DialogRespond = match body(bytes) {
        Ok(request) => request,
        Err(response) => return response,
    };
    if let Err(response) = ids(&[
        ("runtime_id", request.runtime_id.as_str()),
        ("tab_id", request.tab_id.as_str()),
        ("dialog_id", request.dialog_id.as_str()),
    ]) {
        return response;
    }
    if request
        .prompt_text
        .as_ref()
        .is_some_and(|text| text.chars().count() > MAX_PROMPT_TEXT)
    {
        return invalid("prompt_text is limited to 8192 characters");
    }
    let ownership = match current_runtime(&app, &request.runtime_id).await {
        Ok(ownership) => ownership,
        Err(response) => return response,
    };
    if !refact_browser::shell::dialogs::has_tab(&ownership, &request.tab_id) {
        return tab_gone();
    }
    answered(DIALOG_EFFECT, move || {
        refact_browser::shell::dialogs::respond(
            &ownership,
            &request.tab_id,
            &request.dialog_id,
            request.accept,
            request.prompt_text,
            request.suppress_further,
            DialogClosedBy::User,
        )
    })
    .await
}

pub(super) async fn auth_respond(
    State(app): State<AppState>,
    bytes: Result<Bytes, BytesRejection>,
) -> Response {
    let request: AuthRespond = match body(bytes) {
        Ok(request) => request,
        Err(response) => return response,
    };
    if let Err(response) = ids(&[
        ("runtime_id", request.runtime_id.as_str()),
        ("tab_id", request.tab_id.as_str()),
        ("auth_id", request.auth_id.as_str()),
    ]) {
        return response;
    }
    let answer = match (request.action, request.username, request.password) {
        (AuthAction::Cancel, None, None) => AuthAnswer::Cancel,
        (AuthAction::Cancel, ..) => {
            return invalid("username and password are only accepted with action provide")
        }
        (AuthAction::Provide, None, _) => return invalid("action provide needs a username"),
        (AuthAction::Provide, Some(username), password) => {
            let password = password.unwrap_or_default();
            if username.chars().count() > MAX_CREDENTIAL
                || password.chars().count() > MAX_CREDENTIAL
            {
                return invalid("username and password are limited to 4096 characters");
            }
            AuthAnswer::Provide {
                username,
                password,
            }
        }
    };
    let ownership = match current_runtime(&app, &request.runtime_id).await {
        Ok(ownership) => ownership,
        Err(response) => return response,
    };
    if !refact_browser::shell::auth::has_tab(&ownership, &request.tab_id) {
        return tab_gone();
    }
    let (tab_id, auth_id) = (request.tab_id, request.auth_id);
    answered(AUTH_EFFECT, move || {
        refact_browser::shell::auth::respond(&ownership, &tab_id, &auth_id, answer)
    })
    .await
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use axum::http::{header, HeaderMap, HeaderValue, Method, Request};
    use axum::response::Html;
    use axum::routing::get;
    use base64::Engine;
    use headless_chrome::Tab;
    use hyper::body::to_bytes;
    use hyper::Body;
    use refact_browser::shell::events::{
        AuthChallenge, AuthResolvedBy, Dialog, DialogKind, Listener, Read, ShellEvent, ShellEvents,
    };
    use refact_browser::visibility::{LeaseKind, VisibilityLease};
    use serde_json::{json, Value};
    use tower::ServiceExt;

    use super::*;
    use crate::http::routers::v1::v1_browser_project::tests::{
        eval_string, open_served_tab, post, tool_batch, LiveProject,
    };

    async fn fixture() -> (tempfile::TempDir, axum::Router) {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let project = tempfile::tempdir().unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![project.path().into()];
        let app = AppState::from_gcx(gcx).await;
        (project, crate::http::routers::make_refact_http_server(app))
    }

    async fn send(
        router: &axum::Router,
        path: &str,
        body: String,
        headers: &[(&str, &str)],
    ) -> (StatusCode, HeaderMap, Value) {
        let mut request = Request::builder()
            .method(Method::POST)
            .uri(format!("/v1/browser/project/{path}"))
            .header(header::CONTENT_TYPE, "application/json");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = router
            .clone()
            .oneshot(request.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        let (status, headers) = (response.status(), response.headers().clone());
        let bytes = to_bytes(response.into_body()).await.unwrap();
        (
            status,
            headers,
            serde_json::from_slice(&bytes).unwrap_or_default(),
        )
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn prompt_answers_are_validated_before_any_runtime_is_touched() {
        let (_project, router) = fixture().await;
        let long = "x".repeat(MAX_PROMPT_TEXT + 1);
        let dialog = json!({"runtime_id":"r1","tab_id":"t1","dialog_id":"d1","accept":true});
        let auth = json!({"runtime_id":"r1","tab_id":"t1","auth_id":"a1","action":"cancel"});
        let mut extra = dialog.clone();
        extra["extra"] = json!(1);
        let mut bad_id = dialog.clone();
        bad_id["dialog_id"] = json!("d/1");
        let mut too_long = dialog.clone();
        too_long["prompt_text"] = json!(long);
        let mut no_user = auth.clone();
        no_user["action"] = json!("provide");
        let mut cancel_with_secret = auth.clone();
        cancel_with_secret["password"] = json!("s3cret");
        let mut unknown_action = auth.clone();
        unknown_action["action"] = json!("default");
        for (path, body, detail) in [
            ("dialog/respond", json!({}), "missing field"),
            ("dialog/respond", extra, "unknown field"),
            ("dialog/respond", bad_id, "invalid dialog_id"),
            ("dialog/respond", too_long, "prompt_text is limited"),
            ("auth/respond", no_user, "needs a username"),
            (
                "auth/respond",
                cancel_with_secret,
                "only accepted with action provide",
            ),
            ("auth/respond", unknown_action, "unknown variant"),
        ] {
            let (status, headers, body) = send(&router, path, body.to_string(), &[]).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}: {body}");
            assert_eq!(body["code"], "invalid_request", "{path}: {body}");
            assert!(
                body["detail"].as_str().unwrap().contains(detail),
                "{path}: {body}"
            );
            assert!(!body.to_string().contains("s3cret"), "{body}");
            assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        }
        for (path, body) in [("dialog/respond", dialog), ("auth/respond", auth)] {
            let (status, _, body) = send(&router, path, body.to_string(), &[]).await;
            assert_eq!(status, StatusCode::CONFLICT, "{path}: {body}");
            assert_eq!(body["code"], "stale_runtime", "{path}: {body}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn prompt_answers_refuse_cross_site_callers() {
        let (_project, router) = fixture().await;
        for path in ["dialog/respond", "auth/respond"] {
            let (status, _, body) = send(
                &router,
                path,
                "{}".into(),
                &[
                    ("origin", "https://evil.example"),
                    ("sec-fetch-site", "cross-site"),
                ],
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
            assert_eq!(body["code"], "untrusted_caller", "{path}");
        }
    }

    const USER: &str = "pixel";
    const PASSWORD: &str = "open-sesame";

    fn basic(headers: &HeaderMap, realm: &'static str) -> Response {
        basic_for(headers, realm, USER, PASSWORD)
    }

    fn basic_for(headers: &HeaderMap, realm: &'static str, user: &str, password: &str) -> Response {
        let expected = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"))
        );
        if headers.get(header::AUTHORIZATION) == Some(&HeaderValue::from_str(&expected).unwrap()) {
            return Html("<!doctype html><title>signed in</title><p id=ok>BASIC_OK</p>")
                .into_response();
        }
        (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, format!("Basic realm=\"{realm}\""))],
            Html("<!doctype html><title>denied</title><p>BASIC_REQUIRED</p>"),
        )
            .into_response()
    }

    async fn serve_fixtures() -> (String, tokio::task::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let routes = axum::Router::new()
            .route(
                "/dialog",
                get(|| async {
                    Html(include_str!(concat!(
                        env!("CARGO_MANIFEST_DIR"),
                        "/../../tests/browser_fixtures/dialog.html"
                    )))
                }),
            )
            .route(
                "/unload",
                get(|| async {
                    Html(include_str!(concat!(
                        env!("CARGO_MANIFEST_DIR"),
                        "/../../tests/browser_fixtures/shell-beforeunload.html"
                    )))
                }),
            )
            .route(
                "/auth",
                get(|| async {
                    Html(include_str!(concat!(
                        env!("CARGO_MANIFEST_DIR"),
                        "/../../tests/browser_fixtures/shell-auth.html"
                    )))
                }),
            )
            .route(
                "/next",
                get(|| async { Html("<!doctype html><title>next</title><p id=next>next</p>") }),
            )
            .route(
                "/secret",
                get(|headers: HeaderMap| async move { basic(&headers, "Pixel realm") }),
            )
            .route(
                "/private",
                get(|headers: HeaderMap| async move {
                    basic_for(&headers, "Private realm", "private-user", "private-pass")
                }),
            )
            .route(
                "/frame-secret",
                get(|headers: HeaderMap| async move { basic(&headers, "Frame realm") }),
            )
            .route(
                "/xhr-secret",
                get(|headers: HeaderMap| async move { basic(&headers, "Xhr realm") }),
            );
        let server = tokio::spawn(async move {
            axum::Server::from_tcp(listener)
                .unwrap()
                .serve(routes.into_make_service())
                .await
                .unwrap();
        });
        (base, server)
    }

    struct Watch {
        _lease: VisibilityLease,
        _listener: Listener,
    }

    struct Live {
        live: LiveProject,
        ownership: Arc<RuntimeOwnership>,
        hub: Arc<ShellEvents>,
        base: String,
        server: tokio::task::JoinHandle<()>,
    }

    impl Live {
        async fn start() -> Self {
            let live = LiveProject::start().await;
            let ownership = runtime_owner_record(&live.ensured.runtime_id).unwrap();
            let hub = ownership.shell_events().unwrap().clone();
            let (base, server) = serve_fixtures().await;
            Self {
                live,
                ownership,
                hub,
                base,
                server,
            }
        }

        async fn tab(&self, path: &str) -> Arc<Tab> {
            open_served_tab(&self.live.ensured.runtime, format!("{}{path}", self.base)).await
        }

        fn watch(&self, tab: &Arc<Tab>) -> Watch {
            let listener = self.hub.listen();
            Watch {
                _lease: self.lease(tab),
                _listener: listener,
            }
        }

        fn lease(&self, tab: &Arc<Tab>) -> VisibilityLease {
            let lease = tokio::task::block_in_place(|| {
                self.ownership.acquire_visibility(
                    self.ownership.connection_epoch(),
                    tab,
                    LeaseKind::Viewer,
                    Instant::now() + Duration::from_secs(5),
                )
            })
            .unwrap()
            .expect("project runtimes manage visibility");
            assert!(self.ownership.viewer_attached(tab.get_target_id()));
            lease
        }

        async fn respond(&self, path: &str, body: Value) -> (StatusCode, Value) {
            post(&self.live.router, path, body).await
        }

        async fn stop(self) {
            self.server.abort();
            self.live.stop().await;
        }
    }

    async fn until<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(value) = probe() {
                return value;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    async fn held_dialog(live: &Live, tab_id: &str) -> Dialog {
        until("a held dialog", || {
            refact_browser::shell::dialogs::pending(&live.ownership, tab_id)
        })
        .await
    }

    async fn held_auth(live: &Live, tab: &Tab, after: Option<&str>) -> AuthChallenge {
        let tab_id = tab.get_target_id().to_string();
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(challenge) = refact_browser::shell::auth::pending(&live.ownership, &tab_id)
                .filter(|challenge| Some(challenge.auth_id.as_str()) != after)
            {
                return challenge;
            }
            assert!(
                Instant::now() < deadline,
                "no sign-in prompt was held: viewer {}, auth requests {}, page {} {:?}",
                live.ownership.viewer_attached(&tab_id),
                refact_browser::shell::auth::wants_document_pattern(&live.ownership, &tab_id),
                tab.get_url(),
                tab.get_target_title()
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    fn drain(
        hub: &ShellEvents,
        cursor: &mut refact_browser::shell::events::Cursor,
    ) -> Vec<ShellEvent> {
        let mut events = Vec::new();
        while let Read::Event(envelope) = hub.next(cursor) {
            events.push((*envelope.event).clone());
        }
        events
    }

    fn prompt_events(events: &[ShellEvent], tab_id: &str) -> Vec<ShellEvent> {
        events
            .iter()
            .filter(|event| match event {
                ShellEvent::DialogOpened {
                    tab_id: id, ..
                }
                | ShellEvent::DialogClosed {
                    tab_id: id, ..
                }
                | ShellEvent::AuthRequired {
                    tab_id: id, ..
                }
                | ShellEvent::AuthResolved {
                    tab_id: id, ..
                } => id == tab_id,
                _ => false,
            })
            .cloned()
            .collect()
    }

    async fn closed_by(
        live: &Live,
        cursor: &mut refact_browser::shell::events::Cursor,
        seen: &mut Vec<ShellEvent>,
        dialog: &Dialog,
    ) -> refact_browser::shell::events::DialogClosedBy {
        until("dialog_closed", || {
            seen.extend(drain(&live.hub, cursor));
            seen.iter().find_map(|event| match event {
                ShellEvent::DialogClosed {
                    dialog_id,
                    by,
                    ..
                } if *dialog_id == dialog.dialog_id => Some(*by),
                _ => None,
            })
        })
        .await
    }

    fn trigger(tab: &Tab, script: &str) {
        tokio::task::block_in_place(|| {
            tab.evaluate(
                &format!("setTimeout(() => {{ {script} }}, 0); 'scheduled'"),
                false,
            )
            .unwrap()
        });
    }

    fn navigate_in_background(tab: &Arc<Tab>, url: String) -> std::thread::JoinHandle<()> {
        let tab = tab.clone();
        std::thread::spawn(move || {
            let _ = tab.call_method(headless_chrome::protocol::cdp::Page::Navigate {
                url,
                referrer: None,
                transition_Type: None,
                frame_id: None,
                referrer_policy: None,
            });
        })
    }

    fn page_text(tab: &Tab, expression: &str) -> String {
        tokio::task::block_in_place(|| eval_string(tab, expression))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn watched_dialogs_are_held_and_answered_through_dialog_respond_with_real_chrome() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = Live::start().await;
        let tab = live.tab("/dialog").await;
        let tab_id = tab.get_target_id().to_string();
        let runtime_id = live.live.ensured.runtime_id.clone();
        let (mut cursor, _) = live.hub.begin(None);
        let mut seen = Vec::new();
        let viewer = live.watch(&tab);

        trigger(&tab, "document.querySelector('#confirm').click()");
        let confirm = held_dialog(&live, &tab_id).await;
        assert_eq!(confirm.kind, DialogKind::Confirm);
        assert_eq!(confirm.message, "Continue with fixture?");
        assert_eq!(confirm.frame_origin, live.base);
        assert!(!confirm.during_agent);
        let answer = json!({"runtime_id": runtime_id, "tab_id": tab_id, "dialog_id": confirm.dialog_id, "accept": true});
        assert_eq!(
            live.respond("dialog/respond", answer.clone()).await,
            (StatusCode::OK, json!({"ok": true}))
        );
        assert_eq!(
            closed_by(&live, &mut cursor, &mut seen, &confirm).await,
            DialogClosedBy::User
        );
        assert_eq!(
            page_text(&tab, "document.querySelector('#result').textContent"),
            "confirmed"
        );
        let (status, body) = live.respond("dialog/respond", answer).await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::CONFLICT, Some("stale_prompt"))
        );
        let (status, body) = live
            .respond(
                "dialog/respond",
                json!({"runtime_id": runtime_id, "tab_id": "missing-tab", "dialog_id": confirm.dialog_id, "accept": true}),
            )
            .await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::GONE, Some("tab_gone"))
        );

        trigger(&tab, "document.querySelector('#prompt').click()");
        let prompt = held_dialog(&live, &tab_id).await;
        assert_eq!(
            (prompt.kind, prompt.default_prompt.as_str()),
            (DialogKind::Prompt, "visitor")
        );
        let (status, _) = live
            .respond(
                "dialog/respond",
                json!({"runtime_id": runtime_id, "tab_id": tab_id, "dialog_id": prompt.dialog_id, "accept": true, "prompt_text": "Pixel"}),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            closed_by(&live, &mut cursor, &mut seen, &prompt).await,
            DialogClosedBy::User
        );
        assert_eq!(
            page_text(&tab, "document.querySelector('#result').textContent"),
            "Pixel"
        );

        trigger(&tab, "alert('Heads up'); document.title = 'after alert'");
        let alert = held_dialog(&live, &tab_id).await;
        assert_eq!(
            (alert.kind, alert.message.as_str()),
            (DialogKind::Alert, "Heads up")
        );
        let (status, _) = live
            .respond(
                "dialog/respond",
                json!({"runtime_id": runtime_id, "tab_id": tab_id, "dialog_id": alert.dialog_id, "accept": true}),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            closed_by(&live, &mut cursor, &mut seen, &alert).await,
            DialogClosedBy::User
        );
        assert_eq!(page_text(&tab, "document.title"), "after alert");

        drop(viewer);
        assert!(!live.ownership.viewer_attached(&tab_id));
        page_text(&tab, "document.querySelector('#result').textContent = ''");
        trigger(&tab, "document.querySelector('#confirm').click()");
        until("the unwatched confirm to be dismissed", || {
            (page_text(&tab, "document.querySelector('#result').textContent") == "dismissed")
                .then_some(())
        })
        .await;
        assert!(refact_browser::shell::dialogs::pending(&live.ownership, &tab_id).is_none());
        seen.extend(drain(&live.hub, &mut cursor));
        assert_eq!(
            prompt_events(&seen, &tab_id)
                .iter()
                .filter(|event| matches!(event, ShellEvent::DialogOpened { .. }))
                .count(),
            3,
            "an unwatched dialog is never shown: {seen:?}"
        );
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn a_held_dialog_is_resolved_by_an_agent_handle_dialog_batch_with_real_chrome() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = Live::start().await;
        let tab = live.tab("/dialog").await;
        let tab_id = tab.get_target_id().to_string();
        let (mut cursor, _) = live.hub.begin(None);
        let mut seen = Vec::new();
        let _viewer = live.watch(&tab);
        trigger(&tab, "document.querySelector('#confirm').click()");
        let dialog = held_dialog(&live, &tab_id).await;
        let report = tool_batch(
            &live.live.ensured.runtime,
            &tab_id,
            json!([{"action": "handle_dialog", "accept": true}]),
        )
        .await
        .await
        .unwrap();
        assert!(report.ok, "{:?}", report.steps);
        assert!(
            report.steps[0]
                .summary
                .contains("Accepted the open confirm dialog"),
            "{:?}",
            report.steps
        );
        assert_eq!(
            closed_by(&live, &mut cursor, &mut seen, &dialog).await,
            DialogClosedBy::Agent
        );
        assert_eq!(
            page_text(&tab, "document.querySelector('#result').textContent"),
            "confirmed"
        );
        assert!(refact_browser::shell::dialogs::pending(&live.ownership, &tab_id).is_none());
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn navigation_closes_a_held_dialog_with_real_chrome() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = Live::start().await;
        let tab = live.tab("/dialog").await;
        let tab_id = tab.get_target_id().to_string();
        let (mut cursor, _) = live.hub.begin(None);
        let mut seen = Vec::new();
        let _viewer = live.watch(&tab);
        trigger(&tab, "document.querySelector('#confirm').click()");
        let dialog = held_dialog(&live, &tab_id).await;
        let navigation = navigate_in_background(&tab, format!("{}/next", live.base));
        assert_eq!(
            closed_by(&live, &mut cursor, &mut seen, &dialog).await,
            DialogClosedBy::Navigation
        );
        tokio::task::block_in_place(|| navigation.join().unwrap());
        until("the next page", || {
            page_text(&tab, "document.title").eq("next").then_some(())
        })
        .await;
        assert!(refact_browser::shell::dialogs::pending(&live.ownership, &tab_id).is_none());
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn a_held_dialog_auto_resolves_30s_after_its_last_viewer_leaves_with_real_chrome() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = Live::start().await;
        let tab = live.tab("/dialog").await;
        let tab_id = tab.get_target_id().to_string();
        let (mut cursor, _) = live.hub.begin(None);
        let mut seen = Vec::new();
        let viewer = live.watch(&tab);
        trigger(&tab, "document.querySelector('#confirm').click()");
        let dialog = held_dialog(&live, &tab_id).await;
        drop(viewer);
        let detached = Instant::now();
        tokio::time::sleep(Duration::from_secs(25)).await;
        assert!(
            refact_browser::shell::dialogs::pending(&live.ownership, &tab_id).is_some(),
            "the dialog waits for a returning viewer"
        );
        let by = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                seen.extend(drain(&live.hub, &mut cursor));
                if let Some(by) = seen.iter().find_map(|event| match event {
                    ShellEvent::DialogClosed {
                        dialog_id,
                        by,
                        ..
                    } if *dialog_id == dialog.dialog_id => Some(*by),
                    _ => None,
                }) {
                    return by;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("the abandoned dialog is resolved");
        assert_eq!(by, DialogClosedBy::Timeout);
        assert!(detached.elapsed() >= Duration::from_secs(30));
        assert_eq!(
            page_text(&tab, "document.querySelector('#result').textContent"),
            "dismissed"
        );
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn beforeunload_is_held_for_a_user_navigation_and_auto_accepted_for_the_agent_with_real_chrome(
    ) {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = Live::start().await;
        let runtime_id = live.live.ensured.runtime_id.clone();
        let tab = live.tab("/unload").await;
        let tab_id = tab.get_target_id().to_string();
        let (mut cursor, _) = live.hub.begin(None);
        let mut seen = Vec::new();
        let _viewer = live.watch(&tab);
        tokio::task::block_in_place(|| tab.find_element("#draft").unwrap().click().map(|_| ()))
            .unwrap();

        let stay = navigate_in_background(&tab, format!("{}/next", live.base));
        let dialog = held_dialog(&live, &tab_id).await;
        assert_eq!(dialog.kind, DialogKind::Beforeunload);
        let (status, _) = live
            .respond(
                "dialog/respond",
                json!({"runtime_id": runtime_id, "tab_id": tab_id, "dialog_id": dialog.dialog_id, "accept": false}),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            closed_by(&live, &mut cursor, &mut seen, &dialog).await,
            DialogClosedBy::User
        );
        tokio::task::block_in_place(|| stay.join().unwrap());
        assert_eq!(
            page_text(&tab, "document.title"),
            "Unsaved draft",
            "Stay keeps the page"
        );

        let leave = navigate_in_background(&tab, format!("{}/next", live.base));
        let dialog = held_dialog(&live, &tab_id).await;
        let (status, _) = live
            .respond(
                "dialog/respond",
                json!({"runtime_id": runtime_id, "tab_id": tab_id, "dialog_id": dialog.dialog_id, "accept": true}),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            closed_by(&live, &mut cursor, &mut seen, &dialog).await,
            DialogClosedBy::User
        );
        tokio::task::block_in_place(|| leave.join().unwrap());
        until("Leave to navigate", || {
            page_text(&tab, "document.title").eq("next").then_some(())
        })
        .await;

        let agent_tab = live.tab("/unload").await;
        let agent_tab_id = agent_tab.get_target_id().to_string();
        let _agent_viewer = live.watch(&agent_tab);
        tokio::task::block_in_place(|| {
            agent_tab
                .find_element("#draft")
                .unwrap()
                .click()
                .map(|_| ())
        })
        .unwrap();
        let request = crate::integrations::browser_models::parse_browser_action_request(json!({
            "target": {"type": "id", "id": agent_tab_id},
            "page_context": "none",
            "steps": [{"action": "navigate", "url": format!("{}/next", live.base)}],
        }))
        .unwrap();
        let report = crate::integrations::browser_controller::execute_request_with_project_chat(
            live.live.ensured.runtime.clone(),
            request,
            &refact_core::image_policy::ImagePolicy::default(),
            live.live.app.gcx.clone(),
            Some("chat-agent"),
        )
        .await
        .unwrap();
        assert!(report.ok, "{:?}", report.steps);
        assert_eq!(page_text(&agent_tab, "document.title"), "next");
        assert!(
            report.dialogs.iter().any(|dialog| dialog.automatic
                && dialog.action == crate::integrations::browser_models::DialogAction::Accepted
                && dialog.dialog_type
                    == crate::integrations::browser_models::DialogType::Beforeunload),
            "the agent's navigation is auto-accepted and reported: {:?}",
            report.dialogs
        );
        seen.extend(drain(&live.hub, &mut cursor));
        assert!(
            prompt_events(&seen, &agent_tab_id).is_empty(),
            "the agent's beforeunload is never shown: {seen:?}"
        );
        live.stop().await;
    }

    async fn resolved_by(
        live: &Live,
        cursor: &mut refact_browser::shell::events::Cursor,
        seen: &mut Vec<ShellEvent>,
        challenge: &AuthChallenge,
    ) -> AuthResolvedBy {
        until("auth_resolved", || {
            seen.extend(drain(&live.hub, cursor));
            seen.iter().find_map(|event| match event {
                ShellEvent::AuthResolved {
                    auth_id,
                    by,
                    ..
                } if *auth_id == challenge.auth_id => Some(*by),
                _ => None,
            })
        })
        .await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn a_top_level_basic_auth_prompt_takes_the_users_answer_with_real_chrome() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = Live::start().await;
        let runtime_id = live.live.ensured.runtime_id.clone();
        let tab = live.tab("/next").await;
        let tab_id = tab.get_target_id().to_string();
        let (mut cursor, _) = live.hub.begin(None);
        let mut seen = Vec::new();
        let viewer = live.watch(&tab);

        let navigation = navigate_in_background(&tab, format!("{}/secret", live.base));
        let first = held_auth(&live, &tab, None).await;
        assert_eq!(
            (
                first.origin.as_str(),
                first.realm.as_str(),
                first.scheme.as_str()
            ),
            (live.base.as_str(), "Pixel realm", "basic")
        );
        assert!(!first.is_proxy && !first.retry && first.insecure);
        let answer = |challenge: &AuthChallenge, password: &str| json!({"runtime_id": runtime_id, "tab_id": tab_id, "auth_id": challenge.auth_id, "action": "provide", "username": USER, "password": password});
        assert_eq!(
            live.respond("auth/respond", answer(&first, "wrong")).await,
            (StatusCode::OK, json!({"ok": true}))
        );
        let retry = held_auth(&live, &tab, Some(first.auth_id.as_str())).await;
        assert!(
            retry.retry,
            "a repeated challenge after an answer is a retry"
        );
        assert_eq!(
            live.respond("auth/respond", answer(&retry, PASSWORD))
                .await
                .0,
            StatusCode::OK
        );
        tokio::task::block_in_place(|| navigation.join().unwrap());
        until("the signed-in page", || {
            page_text(&tab, "document.title")
                .eq("signed in")
                .then_some(())
        })
        .await;
        assert_eq!(
            resolved_by(&live, &mut cursor, &mut seen, &first).await,
            AuthResolvedBy::User
        );
        assert_eq!(
            resolved_by(&live, &mut cursor, &mut seen, &retry).await,
            AuthResolvedBy::User
        );
        let (status, body) = live.respond("auth/respond", answer(&first, PASSWORD)).await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::CONFLICT, Some("stale_prompt"))
        );
        let (status, body) = live
            .respond(
                "auth/respond",
                json!({"runtime_id": runtime_id, "tab_id": "missing-tab", "auth_id": first.auth_id, "action": "cancel"}),
            )
            .await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::GONE, Some("tab_gone"))
        );

        let cancelled = navigate_in_background(&tab, format!("{}/private", live.base));
        let private = held_auth(&live, &tab, None).await;
        assert_eq!(private.realm, "Private realm");
        let (status, _) = live
            .respond(
                "auth/respond",
                json!({"runtime_id": runtime_id, "tab_id": tab_id, "auth_id": private.auth_id, "action": "cancel"}),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        tokio::task::block_in_place(|| cancelled.join().unwrap());
        until("the 401 page", || {
            page_text(&tab, "document.title").eq("denied").then_some(())
        })
        .await;
        assert_eq!(
            resolved_by(&live, &mut cursor, &mut seen, &private).await,
            AuthResolvedBy::Cancel
        );

        drop(viewer);
        let unwatched = navigate_in_background(&tab, format!("{}/private?unwatched=1", live.base));
        tokio::task::block_in_place(|| unwatched.join().unwrap());
        until("the unwatched 401 page", || {
            (page_text(&tab, "location.search") == "?unwatched=1"
                && page_text(&tab, "document.title") == "denied")
                .then_some(())
        })
        .await;
        seen.extend(drain(&live.hub, &mut cursor));
        let required = prompt_events(&seen, &tab_id)
            .into_iter()
            .filter(|event| matches!(event, ShellEvent::AuthRequired { .. }))
            .count();
        assert_eq!(
            required, 3,
            "only watched top-level challenges prompt: {seen:?}"
        );
        let wire = serde_json::to_string(&seen).unwrap();
        assert!(
            !wire.contains(PASSWORD) && !wire.contains("wrong"),
            "credentials never reach events"
        );
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn frame_and_xhr_challenges_are_cancelled_without_a_prompt_with_real_chrome() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = Live::start().await;
        let tab = live.tab("/next").await;
        let tab_id = tab.get_target_id().to_string();
        let (mut cursor, _) = live.hub.begin(None);
        let _viewer = live.watch(&tab);
        let navigation = navigate_in_background(&tab, format!("{}/auth", live.base));
        tokio::task::block_in_place(|| navigation.join().unwrap());
        until("the iframe's 401 page", || {
            (page_text(
                &tab,
                "document.querySelector('#frame').contentDocument?.body?.textContent ?? ''",
            ) == "BASIC_REQUIRED")
                .then_some(())
        })
        .await;
        {
            let mut runtime = live.live.ensured.runtime.lock().await;
            tokio::task::block_in_place(|| {
                runtime.add_route(
                    crate::integrations::browser_models::UrlPattern::Text("**/never-routed".into()),
                    crate::integrations::browser_models::RouteHandler::Abort {
                        reason: "Failed".into(),
                    },
                    None,
                )
            })
            .unwrap();
        }
        let status = tokio::task::block_in_place(|| {
            tab.evaluate("startXhr()", true).unwrap().value.unwrap()
        });
        assert_eq!(
            status,
            json!(401),
            "an intercepted XHR challenge is cancelled, not left pending"
        );
        let seen = drain(&live.hub, &mut cursor);
        assert!(
            !prompt_events(&seen, &tab_id)
                .iter()
                .any(|event| matches!(event, ShellEvent::AuthRequired { .. })),
            "frames and XHRs never prompt: {seen:?}"
        );
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn agent_http_credentials_still_sign_in_on_a_chat_runtime_with_real_chrome() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let profile = tempfile::tempdir().unwrap();
        let (base, server) = serve_fixtures().await;
        let title = tokio::task::block_in_place(|| {
            let mut runtime = refact_browser::BrowserRuntime::launch(
                profile.path().to_path_buf(),
                refact_browser::BrowserLaunchOptions::headless(true),
            )
            .unwrap();
            refact_browser::setup_recording_for_runtime(&mut runtime).unwrap();
            assert!(
                runtime.ownership.shell_events().is_none(),
                "a chat runtime has no shell"
            );
            runtime
                .set_http_credentials(USER.into(), PASSWORD.into())
                .unwrap();
            let tab = runtime.get_active_tab().unwrap();
            tab.navigate_to(&format!("{base}/secret"))
                .unwrap()
                .wait_until_navigated()
                .unwrap();
            eval_string(&tab, "document.title")
        });
        assert_eq!(title, "signed in");
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn agent_http_credentials_still_answer_challenges_first_with_real_chrome() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = Live::start().await;
        let tab = live.tab("/next").await;
        let tab_id = tab.get_target_id().to_string();
        let (mut cursor, _) = live.hub.begin(None);
        let _viewer = live.watch(&tab);
        {
            let mut runtime = live.live.ensured.runtime.lock().await;
            tokio::task::block_in_place(|| {
                runtime.set_http_credentials(USER.into(), PASSWORD.into())
            })
            .unwrap();
        }
        let navigation = navigate_in_background(&tab, format!("{}/secret", live.base));
        tokio::task::block_in_place(|| navigation.join().unwrap());
        until("the signed-in page", || {
            page_text(&tab, "document.title")
                .eq("signed in")
                .then_some(())
        })
        .await;
        let seen = drain(&live.hub, &mut cursor);
        assert!(
            prompt_events(&seen, &tab_id).is_empty(),
            "agent credentials answer before any prompt: {seen:?}"
        );
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn closing_an_unwatched_tab_holds_its_beforeunload_until_answered_with_real_chrome() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = Live::start().await;
        let runtime_id = live.live.ensured.runtime_id.clone();
        let tab = live.tab("/unload").await;
        let tab_id = tab.get_target_id().to_string();
        let (mut cursor, _) = live.hub.begin(None);
        tokio::task::block_in_place(|| tab.find_element("#draft").unwrap().click().map(|_| ()))
            .unwrap();
        assert!(!live.ownership.viewer_attached(&tab_id));
        let (status, body) = live
            .respond(
                "tab",
                json!({"op": "close", "tab_id": tab_id, "run_unload_handlers": true}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let dialog = held_dialog(&live, &tab_id).await;
        assert_eq!(dialog.kind, DialogKind::Beforeunload);
        assert!(
            drain(&live.hub, &mut cursor).contains(&ShellEvent::DialogOpened {
                tab_id: tab_id.clone(),
                dialog: dialog.clone(),
            }),
            "the held close is published to the shell"
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(
            live.live
                .ensured
                .runtime
                .lock()
                .await
                .find_tab(&tab_id)
                .is_some(),
            "the tab waits for the user"
        );
        assert_eq!(
            refact_browser::shell::dialogs::pending(&live.ownership, &tab_id),
            Some(dialog.clone())
        );
        let (status, body) = live
            .respond(
                "dialog/respond",
                json!({"runtime_id": runtime_id, "tab_id": tab_id, "dialog_id": dialog.dialog_id, "accept": true}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let deadline = Instant::now() + Duration::from_secs(10);
        while live
            .live
            .ensured
            .runtime
            .lock()
            .await
            .find_tab(&tab_id)
            .is_some()
        {
            assert!(Instant::now() < deadline, "Leave closes the tab");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        live.stop().await;
    }

    #[tokio::test]
    async fn prompt_failures_say_whether_a_retry_is_safe() {
        async fn reply(result: Result<(), PromptError>) -> (StatusCode, Value) {
            let response = answered(DIALOG_EFFECT, move || result).await;
            let status = response.status();
            let bytes = to_bytes(response.into_body()).await.unwrap();
            (status, serde_json::from_slice(&bytes).unwrap())
        }
        assert_eq!(reply(Ok(())).await, (StatusCode::OK, json!({"ok": true})));
        let (status, body) = reply(Err(PromptError::Stale)).await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::CONFLICT, Some("stale_prompt"))
        );
        let (status, body) = reply(Err(PromptError::Failed(
            "Could not answer the dialog: transport error password=hunter2".into(),
        )))
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(body["code"], "browser_error");
        let detail = body["detail"].as_str().unwrap();
        assert!(detail.contains("it is safe to retry"), "{detail}");
        assert!(!detail.contains("hunter2"), "{detail}");
        let (_, body) = reply(Err(PromptError::Failed(
            "Could not answer the dialog: CDP command deadline exceeded: Page.handleJavaScriptDialog (effect_unknown=true)".into(),
        )))
        .await;
        let detail = body["detail"].as_str().unwrap();
        assert!(
            detail.starts_with("the browser did not answer in time")
                && detail.contains("it is safe to retry"),
            "{detail}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn a_viewer_lease_without_an_event_subscriber_does_not_hold_dialogs_with_real_chrome() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = Live::start().await;
        let tab = live.tab("/dialog").await;
        let tab_id = tab.get_target_id().to_string();
        let (mut cursor, _) = live.hub.begin(None);
        let _frames = live.lease(&tab);
        assert_eq!(live.hub.subscriber_count(), 0);
        trigger(&tab, "document.querySelector('#confirm').click()");
        until("the unanswerable confirm to be dismissed", || {
            (page_text(&tab, "document.querySelector('#result').textContent") == "dismissed")
                .then_some(())
        })
        .await;
        assert!(refact_browser::shell::dialogs::pending(&live.ownership, &tab_id).is_none());
        assert!(
            prompt_events(&drain(&live.hub, &mut cursor), &tab_id).is_empty(),
            "nobody could see or answer it"
        );
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn stopping_a_navigation_ends_its_sign_in_prompt_with_real_chrome() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = Live::start().await;
        let runtime_id = live.live.ensured.runtime_id.clone();
        let tab = live.tab("/next").await;
        let tab_id = tab.get_target_id().to_string();
        let (mut cursor, _) = live.hub.begin(None);
        let mut seen = Vec::new();
        let _viewer = live.watch(&tab);
        let navigation = navigate_in_background(&tab, format!("{}/secret", live.base));
        let challenge = held_auth(&live, &tab, None).await;
        tokio::task::block_in_place(|| {
            tab.call_method(headless_chrome::protocol::cdp::Page::StopLoading(None))
                .unwrap()
        });
        assert_eq!(
            resolved_by(&live, &mut cursor, &mut seen, &challenge).await,
            AuthResolvedBy::Navigation
        );
        assert!(refact_browser::shell::auth::pending(&live.ownership, &tab_id).is_none());
        let (status, body) = live
            .respond(
                "auth/respond",
                json!({"runtime_id": runtime_id, "tab_id": tab_id, "auth_id": challenge.auth_id, "action": "cancel"}),
            )
            .await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::CONFLICT, Some("stale_prompt"))
        );
        tokio::task::block_in_place(|| navigation.join().unwrap());
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn an_agent_batch_cancels_a_sign_in_challenge_instead_of_prompting_with_real_chrome() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = Live::start().await;
        let tab = live.tab("/next").await;
        let tab_id = tab.get_target_id().to_string();
        let (mut cursor, _) = live.hub.begin(None);
        let _viewer = live.watch(&tab);
        let request = crate::integrations::browser_models::parse_browser_action_request(json!({
            "target": {"type": "id", "id": tab_id},
            "page_context": "none",
            "steps": [{"action": "navigate", "url": format!("{}/secret", live.base)}],
        }))
        .unwrap();
        let report = crate::integrations::browser_controller::execute_request_with_project_chat(
            live.live.ensured.runtime.clone(),
            request,
            &refact_core::image_policy::ImagePolicy::default(),
            live.live.app.gcx.clone(),
            Some("chat-agent"),
        )
        .await
        .unwrap();
        assert!(report.ok, "{:?}", report.steps);
        until("the 401 page", || {
            page_text(&tab, "document.title").eq("denied").then_some(())
        })
        .await;
        assert!(
            !prompt_events(&drain(&live.hub, &mut cursor), &tab_id)
                .iter()
                .any(|event| matches!(event, ShellEvent::AuthRequired { .. })),
            "the agent's navigation never prompts the user"
        );
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn suppress_further_silences_the_rest_of_the_document_with_real_chrome() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = Live::start().await;
        let runtime_id = live.live.ensured.runtime_id.clone();
        let tab = live.tab("/dialog").await;
        let tab_id = tab.get_target_id().to_string();
        let (mut cursor, _) = live.hub.begin(None);
        let mut seen = Vec::new();
        let _viewer = live.watch(&tab);
        trigger(&tab, "document.querySelector('#confirm').click()");
        let first = held_dialog(&live, &tab_id).await;
        let (status, _) = live
            .respond(
                "dialog/respond",
                json!({"runtime_id": runtime_id, "tab_id": tab_id, "dialog_id": first.dialog_id, "accept": true, "suppress_further": true}),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            closed_by(&live, &mut cursor, &mut seen, &first).await,
            DialogClosedBy::User
        );
        assert_eq!(
            page_text(&tab, "document.querySelector('#result').textContent"),
            "confirmed"
        );
        trigger(&tab, "document.querySelector('#confirm').click()");
        until("the suppressed confirm to be dismissed", || {
            (page_text(&tab, "document.querySelector('#result').textContent") == "dismissed")
                .then_some(())
        })
        .await;
        seen.extend(drain(&live.hub, &mut cursor));
        assert_eq!(
            prompt_events(&seen, &tab_id)
                .iter()
                .filter(|event| matches!(event, ShellEvent::DialogOpened { .. }))
                .count(),
            1,
            "the suppressed document shows no more dialogs"
        );
        tokio::task::block_in_place(|| {
            tab.navigate_to(&format!("{}/dialog", live.base))
                .unwrap()
                .wait_until_navigated()
                .unwrap();
        });
        trigger(&tab, "document.querySelector('#confirm').click()");
        let fresh = held_dialog(&live, &tab_id).await;
        assert_ne!(
            fresh.dialog_id, first.dialog_id,
            "a new document asks again"
        );
        let (status, _) = live
            .respond(
                "dialog/respond",
                json!({"runtime_id": runtime_id, "tab_id": tab_id, "dialog_id": fresh.dialog_id, "accept": false}),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn a_srcdoc_frame_dialog_shows_its_parents_origin_with_real_chrome() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = Live::start().await;
        let runtime_id = live.live.ensured.runtime_id.clone();
        let tab = live.tab("/next").await;
        let tab_id = tab.get_target_id().to_string();
        let _viewer = live.watch(&tab);
        trigger(
            &tab,
            "const frame = document.createElement('iframe'); frame.srcdoc = '<script>alert(\"from srcdoc\")</script>'; document.body.append(frame)",
        );
        let dialog = held_dialog(&live, &tab_id).await;
        assert_eq!(dialog.message, "from srcdoc");
        assert_eq!(dialog.frame_origin, live.base);
        let (status, _) = live
            .respond(
                "dialog/respond",
                json!({"runtime_id": runtime_id, "tab_id": tab_id, "dialog_id": dialog.dialog_id, "accept": true}),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        live.stop().await;
    }
}
