//! Deleting a chat only while nobody has used it: an editor opens one before the user has written
//! anything, and leaves it behind when nothing follows.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Response, StatusCode};
use serde_json::{json, Value};

use super::session_runtime::{chat_lifecycle_guard, reserve_for_delete};
use super::trajectories;
use super::types::{ChatSession, SessionState};
use crate::app_state::AppState;
use crate::call_validation::ChatMessage;
use crate::coordination::scope::session_source_root;
use crate::custom_error::ScratchError;

pub(super) fn answer(status: StatusCode, body: Value) -> Response<Body> {
    Response::builder()
        .status(status)
        .header("Content-Type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn not_empty() -> Response<Body> {
    let error = "The chat is in use, so it was not deleted.";
    answer(
        StatusCode::CONFLICT,
        json!({"code": "chat_not_empty", "error": error}),
    )
}

fn is_unused(session: &ChatSession) -> bool {
    !session.messages.iter().any(is_use)
        && session.goal.is_none()
        && session.project_goal_custody.is_none()
        && session.runtime.state == SessionState::Idle
        && session.draft_message.is_none()
        && session.command_queue.is_empty()
        && session.commands_taken == 0
        && session.turn_depth == 0
        && session.pending_deliveries.is_empty()
        && session.pending_browser_message.is_none()
        && session.post_tool_side_effects.is_empty()
        && !session.has_runner_lease()
        && !session.has_open_prompts()
}

/// Attaching a worktree and choosing another mode leave a note in a chat that nobody has written to.
pub(super) fn is_setup_note(role: Option<&str>, id: Option<&str>, event: Option<&Value>) -> bool {
    match role {
        Some("cd_instruction") => id.is_some_and(|id| id.starts_with("worktree_")),
        Some("event") => event.is_some_and(|event| event["subkind"] == "mode_switch"),
        _ => false,
    }
}

/// Whether the message means that somebody uses the chat.
pub(super) fn is_use(message: &ChatMessage) -> bool {
    !is_setup_note(
        Some(&message.role),
        Some(&message.tool_call_id),
        message.extra.get("event"),
    )
}

pub(super) fn is_use_saved(message: &Value) -> bool {
    let text = |key: &str| message.get(key).and_then(Value::as_str);
    !is_setup_note(text("role"), text("tool_call_id"), message.get("event"))
}

fn is_unused_file(json: &Value) -> bool {
    let messages = json.get("messages").and_then(Value::as_array);
    let empty = |key: &str| match json.get(key) {
        None | Some(Value::Null) => true,
        Some(Value::Array(rows)) => rows.is_empty(),
        Some(_) => false,
    };
    !messages.into_iter().flatten().any(is_use_saved)
        && empty("goal")
        && empty("pending_deliveries")
}

/// The check and the closing are one step under the lock that also accepts a Send: either the Send
/// comes first and the chat stays, or it finds the chat closed.
pub(super) async fn delete(app: &AppState, id: &str) -> Result<Response<Body>, ScratchError> {
    let sessions = &app.chat.sessions;
    let conflict = |error: String| ScratchError::new(StatusCode::CONFLICT, error);
    let reservation = reserve_for_delete(sessions, id)
        .ok_or_else(|| conflict("Trajectory deletion is in progress".into()))?;
    let live = sessions.read().await.get(id).cloned();
    // Entering the lifecycle guard cancels the chat's jobs, so a used chat never gets there.
    if let Some(live) = &live {
        if !is_unused(&*live.lock().await) {
            return Ok(not_empty());
        }
    }
    let saved = trajectories::saved_trajectory(app, id).await;
    if let Some((_, json)) = &saved {
        if !is_unused_file(json) {
            return Ok(not_empty());
        }
    }
    if live.is_none() && saved.is_none() {
        return Err(ScratchError::new(
            StatusCode::NOT_FOUND,
            "Trajectory not found".into(),
        ));
    }
    let lifecycle = chat_lifecycle_guard(app, id).await.map_err(conflict)?;
    let mut project = None;
    if let Some(live) = live {
        {
            let mut session = live.lock().await;
            if session.closed {
                return Err(conflict("The chat is being closed; try again".into()));
            }
            if !is_unused(&session) {
                return Ok(not_empty());
            }
            project = session_source_root(&session);
            if let Some(source) = session.persistence_source.take() {
                sessions.3.unbind(&source);
            }
            session.close_event_channel();
        }
        let mut open = sessions.write().await;
        if open
            .get(id)
            .is_some_and(|current| Arc::ptr_eq(current, &live))
        {
            open.remove(id);
        }
    }
    let guard = Arc::new((reservation, lifecycle));
    match saved {
        Some((pin, _)) => trajectories::delete_saved_unused(app, id, &pin, guard).await?,
        None => {
            crate::automation::end_chat(app, id);
            app.python_tool.registry.drop_chat(id).await;
            trajectories::clean_up_deleted_chat(&app.gcx, project.as_deref(), id).await;
            trajectories::announce_deleted(app, id);
        }
    }
    Ok(answer(StatusCode::OK, json!({"status": "ok"})))
}

#[cfg(test)]
#[path = "unused_tests.rs"]
mod tests;
