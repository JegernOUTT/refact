use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{rejection::BytesRejection, State};
use axum::http::{header, StatusCode};
use axum::response::Response;
use axum::Extension;
use futures::StreamExt;
use hyper::Body;
use refact_browser::shell::events::{Envelope, Read, Resume, ShellEvent, ShellEvents};
use serde::Deserialize;

use crate::app_state::AppState;
use crate::http::multiuser::RequestIdentity;
use crate::integrations::browser_runtime::{
    project_browser::{find_project_runtime, ProjectBrowserScope},
    runtime_owner_record,
};

const MAX_SUBSCRIBERS: usize = 16;
const KEEPALIVE: Duration = Duration::from_secs(10);
const NO_RUNTIME_POLL: Duration = Duration::from_millis(250);
const REGISTRY_WAIT: Duration = Duration::from_millis(150);

static PROJECT_SUBSCRIBERS: LazyLock<Mutex<HashMap<String, usize>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

struct Permit(String);
impl Permit {
    fn acquire(project: &str) -> Option<Self> {
        let mut counts = PROJECT_SUBSCRIBERS.lock().unwrap();
        let count = counts.entry(project.to_owned()).or_default();
        if *count >= MAX_SUBSCRIBERS {
            return None;
        }
        *count += 1;
        Some(Self(project.to_owned()))
    }
}
impl Drop for Permit {
    fn drop(&mut self) {
        let mut counts = PROJECT_SUBSCRIBERS.lock().unwrap();
        let count = counts.get_mut(&self.0).unwrap();
        *count -= 1;
        if *count == 0 {
            counts.remove(&self.0);
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Subscribe {
    resume: Option<Resume>,
}

pub(super) async fn subscribe(
    State(app): State<AppState>,
    Extension(identity): Extension<RequestIdentity>,
    bytes: Result<Bytes, BytesRejection>,
) -> Response {
    let bytes = match bytes {
        Ok(bytes) => bytes,
        Err(e) => return super::error(e.status(), "invalid_request", e.body_text()),
    };
    match super::parse::<Subscribe>(bytes) {
        Ok(body) => open(app, body.resume, identity).await,
        Err(response) => response,
    }
}

async fn open(app: AppState, resume: Option<Resume>, identity: RequestIdentity) -> Response {
    if app.runtime.shutdown_flag.load(Ordering::Acquire) {
        return super::error(
            StatusCode::SERVICE_UNAVAILABLE,
            "engine_shutting_down",
            "The engine is shutting down",
        );
    }
    if resume.as_ref().is_some_and(|r| !valid_id(&r.runtime_id)) {
        return super::error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_request",
            "Invalid resume runtime_id",
        );
    }
    let scope = match super::super::scope(&app).await {
        Ok(scope) => scope,
        Err(error) => return super::scope_unavailable(error),
    };
    let Some(permit) = Permit::acquire(scope.project_id()) else {
        return super::error(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_subscribers",
            "This project already has 16 browser event subscriptions",
        );
    };
    let owner = match current(&app, &scope).await {
        Ok(owner) => owner,
        Err(_) => {
            return super::error(
                StatusCode::SERVICE_UNAVAILABLE,
                "runtime_busy",
                "Browser registry is busy; retry the event subscription",
            )
        }
    };
    let listening = owner.as_ref().map(|(_, hub)| hub.listen());
    let stream = async_stream::stream! {
        let (_permit, _listening) = (permit, listening);
        let mut heartbeats = tokio::time::interval_at(tokio::time::Instant::now() + KEEPALIVE, KEEPALIVE);
        heartbeats.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        if let Some((_, hub)) = owner {
            let (mut cursor, snapshot) = hub.begin(resume.as_ref());
            if let Some(snapshot) = snapshot { yield wire(snapshot); }
            loop {
                if app.runtime.shutdown_flag.load(Ordering::Acquire) {
                    yield wire(hub.runtime_changed(cursor, None));
                    break;
                }
                let notified = hub.changed().notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                match hub.next(&mut cursor) {
                    Read::Event(event) => yield wire(event),
                    Read::Resync(event) => { yield wire(event); break; }
                    Read::RuntimeChanged => {
                        let id = current(&app, &scope).await.ok().flatten().map(|(id, _)| id);
                        yield wire(hub.runtime_changed(cursor, id));
                        break;
                    }
                    Read::Waiting => tokio::select! {
                        _ = notified => {},
                        _ = heartbeats.tick() => yield Ok(Bytes::from_static(b": keepalive\n\n")),
                    },
                }
            }
        } else {
            yield wire(Envelope::new(None, 0, 0, Arc::new(ShellEvent::Snapshot { tabs: Vec::new(), downloads: Vec::new() })));
            let new_runtime_id = loop {
                if app.runtime.shutdown_flag.load(Ordering::Acquire) { break None; }
                tokio::select! {
                    _ = tokio::time::sleep(NO_RUNTIME_POLL) => {
                        if let Ok(Some((id, _))) = current(&app, &scope).await { break Some(id); }
                    }
                    _ = heartbeats.tick() => yield Ok(Bytes::from_static(b": keepalive\n\n")),
                }
            };
            yield wire(Envelope::new(None, 0, 1, Arc::new(ShellEvent::RuntimeChanged { new_runtime_id })));
        }
    };
    let identity = Arc::new(identity);
    let stream = stream.take_while(move |_| {
        let identity = identity.clone();
        async move { identity.revalidate().await }
    });
    axum::http::Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-store")
        .header("x-accel-buffering", "no")
        .body(axum::body::boxed(Body::wrap_stream(stream)))
        .unwrap()
}

fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'_' | b'-'))
}

async fn current(
    app: &AppState,
    scope: &ProjectBrowserScope,
) -> Result<Option<(String, Arc<ShellEvents>)>, tokio::time::error::Elapsed> {
    let runtime = tokio::time::timeout(REGISTRY_WAIT, find_project_runtime(app, scope)).await?;
    Ok(runtime.and_then(|(id, _)| {
        let owner = runtime_owner_record(&id).filter(|record| record.is_current_generation())?;
        Some((id, owner.shell_events()?.clone()))
    }))
}

fn wire(event: Envelope) -> Result<Bytes, std::io::Error> {
    event.sse().map(Bytes::from).map_err(std::io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request};
    use hyper::body::{to_bytes, HttpBody};
    use serde_json::{json, Value};
    use tower::ServiceExt;

    async fn fixture() -> (AppState, tempfile::TempDir, axum::Router) {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let project = tempfile::tempdir().unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![project.path().into()];
        let app = AppState::from_gcx(gcx).await;
        let router = crate::http::routers::make_refact_http_server(app.clone());
        (app, project, router)
    }

    async fn send(router: &axum::Router, path: &str, body: Value) -> Response {
        router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(path)
                    .header(header::HOST, "127.0.0.1:8463")
                    .header(header::CONTENT_TYPE, "application/json")
                    .extension(ConnectInfo(
                        "127.0.0.1:62841".parse::<std::net::SocketAddr>().unwrap(),
                    ))
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    async fn event(body: &mut axum::body::BoxBody) -> Value {
        let bytes = tokio::time::timeout(Duration::from_secs(5), body.data())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let text = std::str::from_utf8(&bytes).unwrap();
        let (id, data) = text.trim_end_matches("\n\n").split_once("\n").unwrap();
        let json: Value = serde_json::from_str(data.strip_prefix("data: ").unwrap()).unwrap();
        assert_eq!(
            id.strip_prefix("id: ").unwrap().parse::<u64>().unwrap(),
            json["seq"].as_u64().unwrap()
        );
        json
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn project_limit_counts_unpolled_bodies_and_releases_on_drop() {
        let (_app, _project, router) = fixture().await;
        let path = "/v1/browser/project/events/subscribe";
        let mut subscribers = Vec::new();
        for _ in 0..MAX_SUBSCRIBERS {
            let response = send(&router, path, json!({})).await;
            assert_eq!(response.status(), StatusCode::OK);
            subscribers.push(response.into_body());
        }
        let excess = send(&router, path, json!({})).await;
        assert_eq!(excess.status(), StatusCode::TOO_MANY_REQUESTS);
        let json =
            serde_json::from_slice::<Value>(&to_bytes(excess.into_body()).await.unwrap()).unwrap();
        assert_eq!(json["code"], "too_many_subscribers");
        drop(subscribers.pop());
        let open = send(&router, path, serde_json::json!({})).await;
        assert_eq!(open.status(), StatusCode::OK);
        assert_eq!(open.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(open.headers()["x-accel-buffering"], "no");
        assert_eq!(
            event(&mut open.into_body()).await,
            serde_json::json!({"v":1,"runtime_id":null,"epoch":0,"seq":0,"type":"snapshot","tabs":[],"downloads":[]})
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn real_chrome_snapshot_replay_and_runtime_stop() {
        use crate::integrations::browser_runtime::project_browser::{
            ensure_project_runtime, stop_project_runtime,
        };
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let (app, directory, router) = fixture().await;
        let scope = ProjectBrowserScope::from_source_root(directory.path()).unwrap();
        let path = "/v1/browser/project/events/subscribe";
        let mut stopped = send(&router, path, json!({})).await.into_body();
        assert_eq!(event(&mut stopped).await["runtime_id"], Value::Null);
        let ensured = ensure_project_runtime(
            &app,
            &scope,
            Default::default(),
            std::time::Instant::now() + Duration::from_secs(30),
        )
        .await
        .unwrap();
        let runtime_id = ensured.runtime_id.clone();
        drop(ensured);
        assert_eq!(
            event(&mut stopped).await,
            json!({"v":1,"runtime_id":null,"epoch":0,"seq":1,"type":"runtime_changed","new_runtime_id":runtime_id})
        );
        assert!(stopped.data().await.is_none());
        let mut first = send(&router, path, json!({})).await.into_body();
        let snapshot = event(&mut first).await;
        assert_eq!(snapshot["type"], "snapshot");
        assert_eq!(snapshot["runtime_id"], runtime_id);

        let opened = send(
            &router,
            "/v1/browser/project/tab",
            json!({"op":"new","url":"about:blank"}),
        )
        .await;
        assert_eq!(opened.status(), StatusCode::OK);
        let opened: Value =
            serde_json::from_slice(&to_bytes(opened.into_body()).await.unwrap()).unwrap();
        let tab_id = opened["new_tab_id"].as_str().unwrap();
        let created = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let next = event(&mut first).await;
                if next["type"] == "tab_created" && next["tab"]["tab_id"] == tab_id {
                    break next;
                }
            }
        })
        .await
        .unwrap();
        drop(first);
        let resume =
            json!({"runtime_id":runtime_id,"epoch":snapshot["epoch"],"seq":snapshot["seq"]});
        let mut replay = send(&router, path, json!({"resume":resume}))
            .await
            .into_body();
        let replayed = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let next = event(&mut replay).await;
                assert_ne!(next["type"], "snapshot");
                if next["seq"] == created["seq"] {
                    break next;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(replayed, created);
        assert!(stop_project_runtime(&app, &scope).await);
        let final_event = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let next = event(&mut replay).await;
                if next["type"] == "runtime_changed" {
                    break next;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(final_event["runtime_id"], runtime_id);
        assert_eq!(final_event["new_runtime_id"], Value::Null);
        assert!(replay.data().await.is_none());
    }
}
