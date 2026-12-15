//! Tool-job result and cancel over core's tool-job delivery (`chat::tool_job_delivery`). Core's
//! v1 router serves them, next to the chat routes.
use axum::{
    extract::{Path, State},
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
    chat_id: &str,
    job_id: &str,
) -> Result<(), StatusCode> {
    if crate::daemon_auth::authorize(app, headers).is_err() {
        return Err(StatusCode::FORBIDDEN);
    }
    crate::event_bus_core::task_access::authorize_explicit_job(app, chat_id, job_id)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)
}

async fn result(
    State(app): State<AppState>,
    Path((chat_id, job_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    authorize(&app, &headers, &chat_id, &job_id).await?;
    let observed = crate::chat::tool_job_delivery::checked_snapshot(&app, &chat_id, &job_id)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    let pending = observed.pending;
    let snapshot = observed.snapshot;
    if !pending && snapshot.result.is_none() {
        return Err(StatusCode::NOT_FOUND);
    }
    authorize(&app, &headers, &chat_id, &job_id).await?;
    let status = if pending {
        StatusCode::ACCEPTED
    } else {
        StatusCode::OK
    };
    let mut response = (status, Json(snapshot)).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    if !pending {
        response.headers_mut().insert(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_static("attachment; filename=tool-job-result.json"),
        );
    }
    Ok(response)
}

async fn cancel(
    State(app): State<AppState>,
    Path((chat_id, job_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    authorize(&app, &headers, &chat_id, &job_id).await?;
    app.runtime
        .tool_jobs
        .cancel(&chat_id, &job_id)
        .map(|status| Json(serde_json::json!({"job_id":job_id,"status":status})))
        .ok_or(StatusCode::NOT_FOUND)
}
