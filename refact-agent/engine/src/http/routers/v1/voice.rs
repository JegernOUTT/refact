use std::net::SocketAddr;

use axum::extract::{ConnectInfo, Path, State};
use axum::http::HeaderMap;
use axum::response::Response;
use base64::Engine;
use hyper::{Body, StatusCode};

use crate::app_state::AppState;
use crate::custom_error::ScratchError;
use crate::event_bus::device::scope_id;
#[cfg(feature = "voice")]
use crate::voice::models::WhisperModel;
use crate::voice::types::*;

pub async fn handle_v1_voice_transcribe(
    State(app): State<AppState>,
    body: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    let req: TranscribeRequest = serde_json::from_slice(&body)
        .map_err(|e| ScratchError::new(StatusCode::BAD_REQUEST, format!("Invalid JSON: {}", e)))?;

    let voice_service = gcx.voice_service.clone();

    let result = voice_service
        .transcribe(req)
        .await
        .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e))?;

    if result.duration_ms >= 1000 && result.text.len() >= 5 {
        let duration_secs = result.duration_ms / 1000;
        crate::buddy::actor::buddy_apply(
            crate::app_state::AppState::from_gcx(gcx.clone()).await,
            crate::buddy::actor::BuddyMutation {
                xp: 2,
                activity: Some(crate::buddy::types::BuddyActivity {
                    icon: "🎤".to_string(),
                    title: "Voice input transcribed".to_string(),
                    description: format!(
                        "{}s of audio → {} chars",
                        duration_secs,
                        result.text.len()
                    ),
                    timestamp: chrono::Utc::now().to_rfc3339(),
                    activity_type: "voice_transcribed".to_string(),
                    chat_id: None,
                    failure_category: None,
                    failure_summary: None,
                }),
                ..Default::default()
            },
        )
        .await;
    }

    let response = TranscribeResponse {
        text: result.text,
        language: result.language,
        duration_ms: result.duration_ms,
    };

    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/json")
        .body(Body::from(serde_json::to_string(&response).unwrap()))
        .unwrap())
}

pub async fn handle_v1_voice_download(
    State(app): State<AppState>,
    body: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    let req: DownloadModelRequest = serde_json::from_slice(&body).unwrap_or(DownloadModelRequest {
        model: "base.en".to_string(),
    });

    #[cfg(not(feature = "voice"))]
    {
        let _ = gcx;
        Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            format!(
                "Voice feature not enabled. Cannot download model: {}",
                req.model
            ),
        ))
    }

    #[cfg(feature = "voice")]
    {
        WhisperModel::from_name(&req.model)
            .map_err(|e| ScratchError::new(StatusCode::BAD_REQUEST, e))?;

        let voice_service = gcx.voice_service.clone();
        drop(gcx);

        let voice_service_clone = voice_service.clone();
        let model_name = req.model.clone();
        tokio::spawn(async move {
            let _ = voice_service_clone.download_model(&model_name).await;
        });

        let response = DownloadModelResponse {
            success: true,
            message: format!("Download started for model: {}", req.model),
        };

        Ok(Response::builder()
            .status(StatusCode::ACCEPTED)
            .header("Content-Type", "application/json")
            .body(Body::from(serde_json::to_string(&response).unwrap()))
            .unwrap())
    }
}

fn authorize_stream_command(
    app: &AppState,
    headers: &HeaderMap,
    peer: Option<ConnectInfo<SocketAddr>>,
) -> Result<(), ScratchError> {
    if !super::work::protected_origin_allowed(headers) {
        return Err(ScratchError::new(
            StatusCode::FORBIDDEN,
            "Voice command origin is not allowed".to_string(),
        ));
    }
    super::work::authorize(app, headers, peer.map(|peer| peer.0))
        .map_err(|error| ScratchError::new(StatusCode::UNAUTHORIZED, error.message))
}

pub async fn handle_v1_voice_stream_start(
    State(app): State<AppState>,
    Path(session_id): Path<String>,
    peer: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    body: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    authorize_stream_command(&app, &headers, peer)?;
    if !scope_id(&session_id) {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            "Invalid session id".to_string(),
        ));
    }
    if !app.chat.voice_service.has_session(&session_id).await
        && crate::event_bus::voice_topics::retained(&app, &session_id)
    {
        return Err(ScratchError::new(
            StatusCode::CONFLICT,
            "Voice session id is still retained by the event bus".to_string(),
        ));
    }
    let req: StreamingStartRequest = if body.is_empty() {
        StreamingStartRequest::default()
    } else {
        serde_json::from_slice(&body).map_err(|e| {
            ScratchError::new(StatusCode::BAD_REQUEST, format!("Invalid JSON: {}", e))
        })?
    };

    app.chat
        .voice_service
        .start_session(&session_id, req.language)
        .await;

    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/json")
        .body(Body::from(r#"{"status":"ok"}"#))
        .unwrap())
}

pub async fn handle_v1_voice_stream_chunk(
    State(app): State<AppState>,
    Path(session_id): Path<String>,
    peer: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    body: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    authorize_stream_command(&app, &headers, peer)?;
    let session_arc = app
        .chat
        .voice_service
        .session(&session_id)
        .await
        .ok_or_else(|| {
            ScratchError::new(StatusCode::NOT_FOUND, "Voice session not found".to_string())
        })?;
    let req: StreamingChunkRequest = serde_json::from_slice(&body)
        .map_err(|e| ScratchError::new(StatusCode::BAD_REQUEST, format!("Invalid JSON: {}", e)))?;
    let mut session = session_arc.lock().await;

    if !req.audio_data.is_empty() {
        let audio_bytes = decode_base64_audio(&req.audio_data)?;
        let samples = decode_pcm_s16le(&audio_bytes);
        session.audio_buffer.extend(&samples);
    }

    if req.is_final {
        session.final_requested = true;
    }

    session.notify_update();

    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/json")
        .body(Body::from(r#"{"status":"ok"}"#))
        .unwrap())
}

fn decode_base64_audio(data: &str) -> Result<Vec<u8>, ScratchError> {
    let b64_data = if data.starts_with("data:") {
        data.splitn(2, ',').nth(1).unwrap_or(data)
    } else {
        data
    };
    base64::engine::general_purpose::STANDARD
        .decode(b64_data)
        .map_err(|e| ScratchError::new(StatusCode::BAD_REQUEST, format!("Invalid base64: {}", e)))
}

fn decode_pcm_s16le(bytes: &[u8]) -> Vec<f32> {
    bytes
        .chunks_exact(2)
        .map(|chunk| {
            let sample = i16::from_le_bytes([chunk[0], chunk[1]]);
            sample as f32 / 32768.0
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{header, Request};
    use axum::Router;
    use serde_json::{json, Value};
    use tower::ServiceExt;

    use super::*;

    const WORKER_TOKEN: &str = "voice-test-worker-token";

    async fn route() -> (Router, AppState, tempfile::TempDir) {
        route_with_token(Some(WORKER_TOKEN)).await
    }

    async fn route_with_token(token: Option<&str>) -> (Router, AppState, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        let cmdline = &mut std::sync::Arc::get_mut(&mut gcx).unwrap().cmdline;
        cmdline.daemon_auth_token = token.map(str::to_owned);
        cmdline.http_host = Some("127.0.0.1".into());
        cmdline.inside_container = false;
        let app = AppState::from_gcx(gcx).await;
        (
            crate::http::routers::v1::make_v1_router(app.clone()).with_state(app.clone()),
            app,
            dir,
        )
    }

    async fn call(router: &Router, method: &str, uri: &str, body: &str) -> (StatusCode, Value) {
        call_as(router, method, uri, body, Some(WORKER_TOKEN), None, None).await
    }

    async fn call_as(
        router: &Router,
        method: &str,
        uri: &str,
        body: &str,
        token: Option<&str>,
        origin: Option<&str>,
        peer: Option<SocketAddr>,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::HOST, "127.0.0.1:8313");
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        if let Some(origin) = origin {
            request = request.header(header::ORIGIN, origin);
        }
        let mut request = request.body(Body::from(body.to_owned())).unwrap();
        if let Some(peer) = peer {
            request.extensions_mut().insert(ConnectInfo(peer));
        }
        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = hyper::body::to_bytes(response.into_body()).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn denied_voice_stream_commands_do_not_create_or_mutate_sessions() {
        let (router, app, _dir) = route().await;
        let service = &app.chat.voice_service;
        let loopback = "127.0.0.1:43123".parse().unwrap();
        assert_eq!(
            call_as(
                &router,
                "POST",
                "/voice/stream/live/start",
                r#"{"language":"en"}"#,
                Some(WORKER_TOKEN),
                Some("http://127.0.0.1:8313"),
                Some(loopback),
            )
            .await
            .0,
            StatusCode::OK
        );
        let live = service.session("live").await.unwrap();
        let projection = live.lock().await.subscribe_projection();

        for (token, origin, expected) in [
            (None, None, StatusCode::UNAUTHORIZED),
            (Some("wrong-token"), None, StatusCode::UNAUTHORIZED),
            (
                Some(WORKER_TOKEN),
                Some("https://foreign.example"),
                StatusCode::FORBIDDEN,
            ),
        ] {
            for (path, body) in [
                ("/voice/stream/new/start", r#"{"language":"de"}"#),
                ("/voice/stream/live/start", r#"{"language":"de"}"#),
                (
                    "/voice/stream/new/chunk",
                    r#"{"audio_data":"AAA=","is_final":true}"#,
                ),
                (
                    "/voice/stream/live/chunk",
                    r#"{"audio_data":"AAA=","is_final":true}"#,
                ),
            ] {
                let (status, _) =
                    call_as(&router, "POST", path, body, token, origin, Some(loopback)).await;
                assert_eq!(status, expected, "{path}");
            }
            assert!(!service.has_session("new").await);
            let session = service.session("live").await.unwrap();
            assert!(std::sync::Arc::ptr_eq(&live, &session));
            let session = session.lock().await;
            assert_eq!(session.language.as_deref(), Some("en"));
            assert!(session.audio_buffer.is_empty());
            assert!(!session.final_requested);
            assert!(!projection.has_changed().unwrap());
        }
    }

    #[tokio::test]
    async fn tokenless_voice_stream_commands_require_trusted_loopback_transport() {
        let (router, app, _dir) = route_with_token(None).await;
        for (peer, expected) in [
            (None, StatusCode::UNAUTHORIZED),
            (
                Some("192.0.2.5:43123".parse().unwrap()),
                StatusCode::UNAUTHORIZED,
            ),
            (Some("127.0.0.1:43123".parse().unwrap()), StatusCode::OK),
        ] {
            for (action, body) in [
                ("start", "{}"),
                ("chunk", r#"{"audio_data":"AAA=","is_final":false}"#),
            ] {
                let path = format!("/voice/stream/local/{action}");
                let (status, _) = call_as(&router, "POST", &path, body, None, None, peer).await;
                assert_eq!(status, expected, "{path}");
            }
            assert_eq!(
                app.chat.voice_service.has_session("local").await,
                expected == StatusCode::OK
            );
        }
    }

    #[tokio::test]
    async fn start_creates_the_session_and_is_idempotent() {
        let (router, app, _dir) = route().await;
        let service = &app.chat.voice_service;
        assert!(!service.has_session("s-1").await);

        let (status, body) = call(
            &router,
            "POST",
            "/voice/stream/s-1/start",
            r#"{"language":"en"}"#,
        )
        .await;
        assert_eq!((status, body), (StatusCode::OK, json!({"status": "ok"})));
        let created = service.session("s-1").await.unwrap();
        assert_eq!(created.lock().await.language.as_deref(), Some("en"));

        let (status, _) = call(
            &router,
            "POST",
            "/voice/stream/s-1/start",
            r#"{"language":"de"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let again = service.session("s-1").await.unwrap();
        assert!(std::sync::Arc::ptr_eq(&created, &again));
        assert_eq!(again.lock().await.language.as_deref(), Some("en"));

        let (status, _) = call(&router, "POST", "/voice/stream/s-2/start", "").await;
        assert_eq!(status, StatusCode::OK);
        assert!(service
            .session("s-2")
            .await
            .unwrap()
            .lock()
            .await
            .language
            .is_none());
    }

    #[tokio::test]
    async fn start_rejects_malformed_input_and_ids_the_bus_cannot_address() {
        let (router, app, _dir) = route().await;
        let (status, _) = call(&router, "POST", "/voice/stream/s-1/start", "not json").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = call(&router, "POST", "/voice/stream/not%20valid/start", "{}").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(!app.chat.voice_service.has_session("s-1").await);
        assert!(!app.chat.voice_service.has_session("not valid").await);
    }

    #[tokio::test]
    async fn chunk_requires_a_started_session_and_never_creates_one() {
        let (router, app, _dir) = route().await;
        let body = r#"{"audio_data":"","is_final":false}"#;
        let (status, _) = call(&router, "POST", "/voice/stream/unknown/chunk", body).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = call(
            &router,
            "POST",
            "/voice/stream/unknown/chunk",
            r#"{"audio_data":"","is_final":true,"language":"en"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(!app.chat.voice_service.has_session("unknown").await);
    }

    #[tokio::test]
    async fn chunk_appends_pcm_to_a_started_session_and_the_final_chunk_requests_the_last_pass() {
        let (router, app, _dir) = route().await;
        call(&router, "POST", "/voice/stream/s-1/start", "{}").await;
        let session = app.chat.voice_service.session("s-1").await.unwrap();

        let pcm = base64::engine::general_purpose::STANDARD.encode([0u8, 0, 0xff, 0x7f, 0, 0x80]);
        let (status, body) = call(
            &router,
            "POST",
            "/voice/stream/s-1/chunk",
            &json!({"audio_data": pcm, "is_final": false}).to_string(),
        )
        .await;
        assert_eq!((status, body), (StatusCode::OK, json!({"status": "ok"})));
        {
            let session = session.lock().await;
            assert_eq!(session.audio_buffer.len(), 3);
            assert!(!session.final_requested);
        }

        let (status, _) = call(
            &router,
            "POST",
            "/voice/stream/s-1/chunk",
            r#"{"audio_data":"","is_final":true}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(session.lock().await.final_requested);

        let (status, _) = call(&router, "POST", "/voice/stream/s-1/chunk", "{").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn the_status_and_subscribe_routes_are_retired_and_never_create_a_session() {
        let (router, app, _dir) = route().await;
        let (status, _) = call(&router, "GET", "/voice/status", "").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        for method in ["GET", "POST"] {
            let (status, _) = call(&router, method, "/voice/stream/s-1/subscribe", "").await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method}");
            let (status, _) = call(
                &router,
                method,
                "/voice/stream/s-1/subscribe?language=en",
                "",
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method}");
        }
        assert!(!app.chat.voice_service.has_session("s-1").await);
    }
}
