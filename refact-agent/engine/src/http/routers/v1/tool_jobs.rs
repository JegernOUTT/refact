use std::net::SocketAddr;

use axum::{
    extract::{ConnectInfo, Path, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use crate::app_state::AppState;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/chats/:chat_id/tool-jobs/:job_id/result", get(result))
        .route("/chats/:chat_id/tool-jobs/:job_id/cancel", post(cancel))
}

async fn authorize(
    app: &AppState,
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
    chat_id: &str,
    job_id: &str,
) -> Result<(), StatusCode> {
    if !super::work::protected_origin_allowed(headers)
        || super::work::authorize(app, headers, peer).is_err()
    {
        return Err(StatusCode::FORBIDDEN);
    }
    crate::event_bus::task_state::authorize_explicit_job(app, chat_id, job_id)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)
}

async fn result(
    State(app): State<AppState>,
    Path((chat_id, job_id)): Path<(String, String)>,
    peer: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    authorize(&app, &headers, peer.map(|peer| peer.0), &chat_id, &job_id).await?;
    let snapshot = crate::chat::tool_job_delivery::checked_snapshot(&app, &chat_id, &job_id)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    if !snapshot.status.is_terminal() || snapshot.result.is_none() {
        return Err(StatusCode::NOT_FOUND);
    }
    authorize(&app, &headers, peer.map(|peer| peer.0), &chat_id, &job_id).await?;
    let mut response = Json(snapshot).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("attachment; filename=tool-job-result.json"),
    );
    Ok(response)
}

async fn cancel(
    State(app): State<AppState>,
    Path((chat_id, job_id)): Path<(String, String)>,
    peer: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    authorize(&app, &headers, peer.map(|peer| peer.0), &chat_id, &job_id).await?;
    app.runtime
        .tool_jobs
        .cancel(&chat_id, &job_id)
        .map(|status| Json(serde_json::json!({"job_id":job_id,"status":status})))
        .ok_or(StatusCode::NOT_FOUND)
}
