//! `DELETE /chats/{id}/queue/{request_id}?scope=prompt`: stops exactly this prompt, wherever it is.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Response, StatusCode};
use refact_chat_api::PromptOutcome;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::Mutex as AMutex;

use super::{cancel_queued_locked, json_command_response};
use crate::app_state::AppState;
use crate::chat::prompt_run::PromptPlace;
use crate::chat::queue::command_handlers::{withdraw_browser_message, OpenDecisions};
use crate::chat::types::ChatSession;
use crate::feeds::delivery::{finish_stop_task, stop_task, StoppedTask};

#[derive(Default, Deserialize)]
pub struct CancelQuery {
    scope: Option<CancelScope>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum CancelScope {
    Prompt,
}

impl CancelQuery {
    pub(super) fn stops_the_prompt(&self) -> bool {
        matches!(self.scope, Some(CancelScope::Prompt))
    }
}

enum Found {
    /// It had not started.
    Dequeued,
    /// Its `submission_finished` follows.
    Stopping,
    Finished(PromptOutcome),
    Nowhere,
}

pub(super) struct PromptStop {
    found: Found,
    /// What the stop of the chat's current turn leaves to do.
    stopped: Option<(StoppedTask, OpenDecisions)>,
}

impl PromptStop {
    pub(super) fn apply(app: &AppState, session: &mut ChatSession, request_id: &str) -> Self {
        let mut stops_the_chat = false;
        let chat_id = session.chat_id.clone();
        let found = if session.has_queued_settings_pin(request_id)
            && cancel_queued_locked(session, &chat_id, request_id)
        {
            Found::Dequeued
        } else {
            match session.prompt_place(request_id) {
                PromptPlace::Current => {
                    stops_the_chat = true;
                    Found::Stopping
                }
                PromptPlace::Steering => {
                    session.stop_claimed_prompt();
                    Found::Stopping
                }
                PromptPlace::Parked => {
                    withdraw_browser_message(session);
                    session.idle_unless_waiting_for_work();
                    session.queue_notify.notify_one();
                    Found::Dequeued
                }
                PromptPlace::Overtaken => {
                    stops_the_chat = session.stop_overtaken_prompt(request_id);
                    Self::outcome(session, request_id)
                }
                PromptPlace::Elsewhere => Self::outcome(session, request_id),
            }
        };
        let stopped = stops_the_chat.then(|| {
            // As Stop does: a feed wake that waits for the lock is refused after this.
            let feeds = stop_task(app, session);
            session.apply_turn_abort();
            (feeds, OpenDecisions::withdraw(app, session))
        });
        Self {
            found,
            stopped,
        }
    }

    fn outcome(session: &ChatSession, request_id: &str) -> Found {
        let settings = session.settings.lock().unwrap();
        settings
            .sends
            .submission(request_id)
            .and_then(|row| row.outcome.clone())
            .map_or(Found::Nowhere, Found::Finished)
    }

    /// Call it without the chat's lock.
    pub(super) async fn finish(
        self,
        app: &AppState,
        session: Arc<AMutex<ChatSession>>,
    ) -> Response<Body> {
        if let Some((feeds, decisions)) = self.stopped {
            finish_stop_task(app, feeds).await;
            decisions.finish(app);
        }
        if session.lock().await.trajectory_dirty {
            crate::chat::trajectories::maybe_save_trajectory_background(app.clone(), session);
        }
        let (status, body) = match self.found {
            Found::Dequeued => (StatusCode::OK, json!({"status": "dequeued"})),
            Found::Stopping => (StatusCode::OK, json!({"status": "stopping"})),
            Found::Finished(outcome) => (
                StatusCode::OK,
                json!({"status": "finished", "outcome": outcome}),
            ),
            Found::Nowhere => (StatusCode::NOT_FOUND, json!({"status": "not_found"})),
        };
        json_command_response(status, body)
    }
}
