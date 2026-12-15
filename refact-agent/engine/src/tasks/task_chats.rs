//! Creating a task's planner and linked chats (`POST /v1/tasks/:task_id/planner-chats` and
//! `/linked-chats`): thin HTTP faces of `tasks::storage::create_task_chat`, served by core's v1
//! router next to the chat routes.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::app_state::AppState;
use crate::tasks::storage;

#[derive(Deserialize, Default)]
pub struct CreatePlannerChatRequest {
    #[serde(default)]
    pub mode: Option<String>,
}

pub async fn handle_create_planner_chat(
    State(app): State<AppState>,
    Path(task_id): Path<String>,
    body_bytes: hyper::body::Bytes,
) -> Result<Json<Value>, (StatusCode, String)> {
    let req: CreatePlannerChatRequest = if body_bytes.is_empty() {
        CreatePlannerChatRequest::default()
    } else {
        serde_json::from_slice(&body_bytes)
            .map_err(|e| (StatusCode::BAD_REQUEST, format!("Invalid JSON: {}", e)))?
    };
    let mode = req
        .mode
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| "task_planner".to_string());
    let canonical_mode = crate::call_validation::canonical_mode_id(&mode)
        .map_err(|error| (StatusCode::BAD_REQUEST, error))?;
    if canonical_mode == "task_agent" {
        return Err((
            StatusCode::BAD_REQUEST,
            "task_agent chats cannot be created here".to_string(),
        ));
    }
    create_task_chat(&app, &task_id, &canonical_mode).await
}

pub async fn handle_create_linked_chat(
    State(app): State<AppState>,
    Path(task_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, String)> {
    create_task_chat(&app, &task_id, "agent").await
}

async fn create_task_chat(
    app: &AppState,
    task_id: &str,
    mode: &str,
) -> Result<Json<Value>, (StatusCode, String)> {
    let gcx = app.gcx.clone();
    storage::load_task_meta(gcx.clone(), task_id)
        .await
        .map_err(|e| (StatusCode::NOT_FOUND, e))?;
    let (chat_id, meta) = storage::create_task_chat(gcx, task_id, mode)
        .await
        .map_err(|error| match error {
            storage::TaskChatCreateError::Board(error) => (StatusCode::CONFLICT, error),
            storage::TaskChatCreateError::Trajectory(error) => {
                (StatusCode::INTERNAL_SERVER_ERROR, error)
            }
        })?;
    Ok(Json(json!({
        "chat_id": chat_id,
        "mode": mode,
        "task_role": meta.role,
        "planner_chat_id": meta.planner_chat_id,
    })))
}
