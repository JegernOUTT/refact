//! Buddy's implementation of the `BuddyEventSink` port (moved from `app_state`).

use std::sync::Arc;

use async_trait::async_trait;
use refact_buddy_core::diagnostics::DiagnosticContext;
use refact_buddy_core::operator_events::{OperatorSignal, OperatorSignalProjection};
use refact_buddy_core::snapshot::BuddySnapshot;
use refact_buddy_core::types::{BuddyMutation, BuddyRuntimeEvent, BuddySuggestion};
use refact_runtime_api::BuddyEventSink;
use tokio::sync::Mutex as AMutex;

use crate::app_state::AppState;
use crate::call_validation::ChatMessage;
use crate::global_context::SharedGlobalContext;

use super::actor::BuddyService;
use super::events::BuddyEvent;
use super::slot::BuddySlotExt;

/// Buddy's event sink for one `AppState` (moved from `app_state`): events of chats Buddy does
/// not own are dropped, the rest reach the running service.
pub struct AppBuddyEventSink {
    gcx: SharedGlobalContext,
    buddy: Arc<AMutex<Option<BuddyService>>>,
    operator_signal_projection: Arc<AMutex<OperatorSignalProjection>>,
}

impl AppBuddyEventSink {
    pub fn new(gcx: SharedGlobalContext) -> Self {
        Self {
            buddy: gcx.buddy.service().clone(),
            operator_signal_projection: gcx.operator_signal_projection.clone(),
            gcx,
        }
    }

    async fn buddy_for_chat(
        &self,
        chat_id: Option<&str>,
    ) -> Option<tokio::sync::MutexGuard<'_, Option<BuddyService>>> {
        let root = self.buddy.lock().await.as_ref()?.project_root.clone();
        if !super::slot::sink_attribution(&self.gcx.buddy)
            .admits(&self.gcx, &root, chat_id)
            .await
        {
            return None;
        }
        let lock = self.buddy.lock().await;
        lock.as_ref()
            .is_some_and(|svc| svc.project_root == root)
            .then_some(lock)
    }
}

#[async_trait]
impl BuddyEventSink for AppBuddyEventSink {
    async fn enqueue_event(&self, event: BuddyRuntimeEvent) {
        let Some(mut lock) = self.buddy_for_chat(event.chat_id.as_deref()).await else {
            return;
        };
        if let Some(svc) = lock.as_mut() {
            svc.enqueue_runtime_event(event);
        }
    }

    async fn enqueue_operator_signal(&self, signal: OperatorSignal) -> Result<(), String> {
        let attributed = self
            .buddy_for_chat(signal.runtime_event.chat_id.as_deref())
            .await
            .is_some();
        if !attributed && self.buddy.lock().await.is_some() {
            return Ok(());
        }
        let accepted = {
            let mut projection = self.operator_signal_projection.lock().await;
            projection.accept(signal.clone())?
        };
        if !accepted {
            return Ok(());
        }

        let mut lock = self.buddy.lock().await;
        let Some(svc) = lock.as_mut() else {
            return Err("buddy service is unavailable for operator signal correlation".to_string());
        };
        svc.enqueue_runtime_event(signal.runtime_event.clone());
        let _ = svc.events_tx.send(BuddyEvent::OperatorSignal {
            signal,
        });
        Ok(())
    }

    async fn enqueue_event_unattributed(&self, event: BuddyRuntimeEvent) {
        let mut lock = self.buddy.lock().await;
        if let Some(svc) = lock.as_mut() {
            svc.enqueue_runtime_event(event);
        }
    }

    async fn complete_event(&self, dedupe_key: &str, status: &str) {
        let buddy_arc = self.buddy.clone();
        let mut lock = buddy_arc.lock().await;
        if let Some(svc) = lock.as_mut() {
            svc.complete_runtime_event(dedupe_key, status);
        }
    }

    async fn snapshot(&self) -> Option<BuddySnapshot> {
        let buddy_arc = self.buddy.clone();
        let lock = buddy_arc.lock().await;
        lock.as_ref().map(|svc| svc.snapshot())
    }

    fn snapshot_nowait(&self) -> Option<BuddySnapshot> {
        self.buddy
            .try_lock()
            .ok()?
            .as_ref()
            .map(|svc| svc.snapshot())
    }

    async fn apply_chat_completion(&self, event: BuddyRuntimeEvent, xp: u64, mood: String) {
        let Some(mut lock) = self.buddy_for_chat(event.chat_id.as_deref()).await else {
            return;
        };
        let Some(svc) = lock.as_mut() else { return };
        svc.enqueue_runtime_event(event);
        if xp > 0 {
            svc.grant_xp(xp);
        }
        svc.state.semantic.mood = mood;
        svc.dirty = true;
        let _ = svc.events_tx.send(BuddyEvent::StateUpdated {
            state: svc.state.clone(),
        });
    }

    async fn apply_mutation(&self, mutation: BuddyMutation) {
        super::actor::apply_mutation(&self.buddy, mutation).await;
    }

    async fn add_diagnostic(&self, diagnostic: DiagnosticContext) {
        let mut lock = self.buddy.lock().await;
        if let Some(svc) = lock.as_mut() {
            svc.add_diagnostic(diagnostic);
        }
    }

    async fn report_error(
        &self,
        error_type: &str,
        error_msg: &str,
        source: Option<&str>,
        chat_id: Option<&str>,
    ) {
        let Some(mut lock) = self.buddy_for_chat(chat_id).await else {
            return;
        };
        if let Some(svc) = lock.as_mut() {
            svc.report_error(error_type, error_msg, source, chat_id);
        }
    }

    async fn report_error_with_model(
        &self,
        error_type: &str,
        error_msg: &str,
        source: Option<&str>,
        chat_id: Option<&str>,
        model_id: Option<&str>,
    ) {
        let Some(mut lock) = self.buddy_for_chat(chat_id).await else {
            return;
        };
        if let Some(svc) = lock.as_mut() {
            svc.report_error_with_model(error_type, error_msg, source, chat_id, model_id);
        }
    }

    async fn mark_chat_error(&self, event: BuddyRuntimeEvent) {
        let Some(mut lock) = self.buddy_for_chat(event.chat_id.as_deref()).await else {
            return;
        };
        if let Some(svc) = lock.as_mut() {
            svc.enqueue_runtime_event(event);
            svc.state.semantic.mood = "worried".to_string();
            svc.dirty = true;
            let _ = svc.events_tx.send(BuddyEvent::StateUpdated {
                state: svc.state.clone(),
            });
        }
    }

    async fn maybe_add_suggestion(&self, suggestion: BuddySuggestion) {
        let buddy_arc = self.buddy.clone();
        let mut lock = buddy_arc.lock().await;
        if let Some(svc) = lock.as_mut() {
            svc.maybe_add_suggestion(suggestion);
        }
    }

    async fn render_runtime_event_fast(
        &self,
        workflow_id: &str,
        workflow_summary: &str,
        status: &str,
    ) -> Option<(String, Option<String>)> {
        let app = AppState::from_gcx(self.gcx.clone()).await;
        let snapshot = self.snapshot().await?;
        let pulse_one_liner = format!(
            "{} pending ops, {} recent stuck task alerts",
            snapshot.pulse.memory.pending_ops,
            snapshot.pulse.tasks.recent_stuck_alert_count_1h()
        );
        let voice_ctx = super::voice_service::VoiceCtx {
            persona: &snapshot.state.personality,
            identity_name: snapshot.state.identity.name.as_str(),
            pulse_one_liner,
            workflow_id: Some(workflow_id),
            workflow_summary: Some(workflow_summary),
        };
        Some(
            super::voice_service::voice_service()
                .await
                .render_runtime_event_fast(app, voice_ctx, status)
                .await,
        )
    }

    async fn build_pulse_message(&self) -> Option<ChatMessage> {
        super::pulse_inject::build_buddy_pulse_message(AppState::from_gcx(self.gcx.clone()).await)
            .await
    }
}
