use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::app_state::AppState;
use crate::custom_error::ScratchError;

#[derive(Deserialize)]
pub(super) struct Selection {
    media_id: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct Control {
    op: String,
    #[serde(default)]
    args: Value,
}

fn conflict(reason: String) -> ScratchError {
    ScratchError::new(StatusCode::CONFLICT, reason)
}

type Session = std::sync::Arc<tokio::sync::Mutex<crate::chat::types::ChatSession>>;

fn authorize(app: &AppState, headers: &HeaderMap) -> Result<(), ScratchError> {
    crate::daemon_auth::authorize(app, headers).map_err(|_| {
        ScratchError::new(
            StatusCode::UNAUTHORIZED,
            "Invalid daemon authorization".into(),
        )
    })
}

pub(super) async fn status(
    State(app): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, ScratchError> {
    authorize(&app, &headers)?;
    let desktop = app.runtime.desktop.status("").await;
    Ok((
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(json!({"desktop": desktop, "feeds": []})),
    )
        .into_response())
}

async fn current(app: &AppState, headers: &HeaderMap, chat: &str) -> Result<Session, ScratchError> {
    authorize(app, headers)?;
    crate::chat::trajectories::validate_trajectory_id(chat)?;
    let session = app
        .chat
        .sessions
        .committed_session(chat)
        .ok_or_else(|| ScratchError::new(StatusCode::NOT_FOUND, "Chat is not open".into()))?;
    check_session(app, chat, &session).await?;
    Ok(session)
}

async fn check_session(app: &AppState, chat: &str, session: &Session) -> Result<(), ScratchError> {
    let locked = session.lock().await;
    if locked.closed
        || !app.chat.sessions.is_committed_owner(chat, session)
        || app.gcx.shutdown.is_cancelled()
    {
        return Err(conflict("Chat closed or replaced".into()));
    }
    Ok(())
}

async fn view(app: &AppState, chat: &str) -> Result<Json<Value>, ScratchError> {
    let feeds = app
        .runtime
        .feed_archive
        .view(app, chat)
        .await
        .map_err(conflict)?;
    let mut view = json!({"desktop": app.runtime.desktop.status(chat).await});
    view["feeds"] = feeds;
    if let Some(progress) = app.runtime.automation.snapshot(chat) {
        view["progress"] = progress;
    }
    Ok(Json(view))
}

fn media_response(mime: String, bytes: Vec<u8>) -> Response {
    use axum::http::header;
    let mut response = ([(header::CONTENT_TYPE, mime)], bytes).into_response();
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        axum::http::HeaderValue::from_static("sandbox; default-src 'none'"),
    );
    response
}

pub(super) async fn snapshot(
    State(app): State<AppState>,
    Path(chat): Path<String>,
    headers: HeaderMap,
    Query(selection): Query<Selection>,
) -> Result<Response, ScratchError> {
    use axum::http::header;
    let session = current(&app, &headers, &chat).await?;
    let mut response = if let Some(id) = selection.media_id {
        if !refact_lsp::feeds::archive::Archive::valid_media_id(&id) {
            return Err(ScratchError::new(
                StatusCode::BAD_REQUEST,
                "Invalid media id".into(),
            ));
        }
        let (mime, bytes) = app
            .runtime
            .feed_archive
            .media(&app, &chat, &id)
            .await
            .map_err(conflict)?
            .ok_or_else(|| {
                ScratchError::new(StatusCode::NOT_FOUND, "Feed media unavailable".into())
            })?;
        media_response(mime, bytes)
    } else {
        view(&app, &chat).await?.into_response()
    };
    check_session(&app, &chat, &session).await?;
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        axum::http::HeaderValue::from_static("nosniff"),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    Ok(response)
}

pub(super) async fn control(
    State(app): State<AppState>,
    Path(chat): Path<String>,
    headers: HeaderMap,
    Json(command): Json<Control>,
) -> Result<Json<Value>, ScratchError> {
    let session = current(&app, &headers, &chat).await?;
    let op = command.op.as_str();
    match op {
        "desktop_start" => {
            let _guard = {
                let mut live = session.lock().await;
                if live.closed || !app.chat.sessions.is_committed_owner(&chat, &session) {
                    return Err(conflict("Chat closed or replaced".into()));
                }
                crate::chat::NativeMutationGuard::enter_locked(&session, &mut live)
                    .map_err(conflict)?
            };
            app.runtime.desktop.start(&chat).await.map_err(conflict)?;
        }
        "desktop_stop" => {
            app.runtime.desktop.stop(&chat).await;
            session.lock().await.state_changed.notify_waiters();
        }
        "steer" => app
            .runtime
            .automation
            .steer(&chat, &command.args)
            .map_err(conflict)?,
        "pause" | "resume" | "stop" | "update" | "flush" => {
            app.runtime
                .feeds
                .execute(&app, &chat, "", op, command.args)
                .await
                .map_err(conflict)?;
        }
        _ => {
            return Err(ScratchError::new(
                StatusCode::BAD_REQUEST,
                format!("Unknown automation control: {op}"),
            ))
        }
    }
    check_session(&app, &chat, &session).await?;
    refact_lsp::automation::notify(&app, &chat).await;
    let response = view(&app, &chat).await?;
    check_session(&app, &chat, &session).await?;
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::ConnectInfo;
    use axum::http::{header, Request};
    use hyper::Body;
    use std::sync::Arc;
    use tokio::sync::Mutex;
    use tower::ServiceExt;
    use crate::chat::types::ChatSession;

    #[tokio::test]
    async fn draft_availability_needs_no_chat_and_never_enables_the_desktop() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let router = crate::http::routers::make_refact_http_server(app.clone());
        let request = |origin: &str| {
            router.clone().oneshot(
                Request::get("/v1/automation/status")
                    .extension(ConnectInfo(
                        "127.0.0.1:4555".parse::<std::net::SocketAddr>().unwrap(),
                    ))
                    .header(header::HOST, "localhost:8001")
                    .header(header::ORIGIN, origin)
                    .body(Body::empty())
                    .unwrap(),
            )
        };
        let response = request("http://localhost:8001").await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
        let status: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            status,
            json!({"desktop":app.runtime.desktop.status("unstarted").await, "feeds":[]})
        );
        assert_eq!(status["desktop"]["enabled"], false);
        assert!(app.chat.sessions.read().await.is_empty());
        assert_eq!(
            request("https://unrelated.example").await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
    }

    #[tokio::test]
    async fn feed_media_keeps_its_bytes_and_cannot_execute_as_an_engine_document() {
        for mime in [
            "image/png",
            "video/webm",
            "image/svg+xml",
            "application/xhtml+xml",
        ] {
            let response = media_response(mime.into(), vec![1, 2, 3]);
            assert_eq!(response.headers()[header::CONTENT_TYPE], mime);
            assert_eq!(
                response.headers()[header::CONTENT_SECURITY_POLICY],
                "sandbox; default-src 'none'"
            );
            assert_eq!(
                &hyper::body::to_bytes(response.into_body()).await.unwrap()[..],
                &[1, 2, 3]
            );
        }
    }

    #[tokio::test]
    async fn snapshot_is_bound_to_the_open_chat_and_distinguishes_missing_from_invalid_media() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let id = uuid::Uuid::new_v4().to_string();
        let chat = Arc::new(Mutex::new(ChatSession::new(id.clone())));
        app.chat
            .sessions
            .write()
            .await
            .insert(id.clone(), chat.clone());
        let router = crate::http::routers::make_refact_http_server(app.clone());
        let get = |query: &str, origin: &str| {
            router.clone().oneshot(
                Request::get(format!("/v1/chats/{id}/automation{query}"))
                    .extension(ConnectInfo(
                        "127.0.0.1:4555".parse::<std::net::SocketAddr>().unwrap(),
                    ))
                    .header(header::HOST, "localhost:8001")
                    .header(header::ORIGIN, origin)
                    .body(Body::empty())
                    .unwrap(),
            )
        };
        let local = "http://localhost:8001";
        let response = get("", local).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(
            response.headers()[header::X_CONTENT_TYPE_OPTIONS],
            "nosniff"
        );
        assert_eq!(
            get("?media_id=not-media", local).await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            get(&format!("?media_id={}", "1".repeat(48)), local)
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            get("", "https://unrelated.example").await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
        let replacement = Arc::new(Mutex::new(ChatSession::new(id.clone())));
        app.chat
            .sessions
            .write()
            .await
            .insert(id.clone(), replacement);
        assert!(check_session(&app, &id, &chat).await.is_err());
        app.chat.sessions.write().await.remove(&id);
        assert_eq!(
            get("", local).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn controls_steer_only_the_running_workflow_and_do_not_submit_messages() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let id = uuid::Uuid::new_v4().to_string();
        let chat = Arc::new(Mutex::new(ChatSession::new(id.clone())));
        app.chat
            .sessions
            .write()
            .await
            .insert(id.clone(), chat.clone());
        let router = crate::http::routers::make_refact_http_server(app.clone());
        let route = format!("/v1/chats/{id}/automation");
        let request = |op: &str, args: Value| {
            Request::post(&route)
                .extension(ConnectInfo(
                    "127.0.0.1:4555".parse::<std::net::SocketAddr>().unwrap(),
                ))
                .header(header::HOST, "localhost:8001")
                .header(header::ORIGIN, "http://localhost:8001")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({"op":op,"args":args}).to_string()))
                .unwrap()
        };
        let advance = || {
            app.runtime
                .automation
                .progress(
                    &id,
                    "run",
                    &json!({
                        "label":"Jobs", "done":1, "total":2, "controls":{"branch":"all"}
                    }),
                )
                .unwrap()
        };
        assert_eq!(advance()["branch"], "all");
        let response = router
            .clone()
            .oneshot(request("steer", json!({"controls":{"branch":"main"}})))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let snapshot: Value =
            serde_json::from_slice(&hyper::body::to_bytes(response.into_body()).await.unwrap())
                .unwrap();
        assert_eq!(snapshot["progress"]["controls"]["branch"], "main");
        assert_eq!(snapshot["feeds"], json!([]));
        assert_eq!(advance()["branch"], "main");
        assert_eq!(
            router
                .clone()
                .oneshot(request("subscribe", json!({})))
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        app.runtime.automation.end_run(&id, "run");
        assert_eq!(
            router
                .oneshot(request("steer", json!({"controls":{"branch":"other"}})))
                .await
                .unwrap()
                .status(),
            StatusCode::CONFLICT
        );
        assert!(chat.lock().await.messages.is_empty());
    }
}
