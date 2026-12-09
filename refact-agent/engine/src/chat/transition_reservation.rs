//! A chat's reservation for a mode transition or a manual context rebuild (the trajectory
//! operations in refact-server's HTTP API), and the test helper that takes one.

use std::sync::Arc;

use axum::http::StatusCode;
use uuid::Uuid;

use crate::agentic::mode_transition_persistence::transition_fingerprint;
use crate::chat::context_rebuild::compression_attempt_active;
use crate::custom_error::ScratchError;

/// A chat's reservation for a mode transition or a manual context operation: while it lives the
/// session carries its `pending_mode_handoff` marker; dropping it aborts the operation and clears
/// the marker.
pub struct TransitionReservation {
    pub abort_token: tokio_util::sync::CancellationToken,
    pub session: Arc<tokio::sync::Mutex<crate::chat::types::ChatSession>>,
    pub marker: serde_json::Value,
    pub continuation: bool,
    pub first_reply: bool,
    pub fingerprint: serde_json::Value,
    pub abort: Arc<std::sync::atomic::AtomicBool>,
}

impl TransitionReservation {
    pub async fn acquire(
        session: Arc<tokio::sync::Mutex<crate::chat::types::ChatSession>>,
    ) -> Result<Self, ScratchError> {
        let mut source = session.lock().await;
        if !crate::chat::context_rebuild::explicit_context_ready(&source)
            || compression_attempt_active(&source)
            || source.pending_mode_handoff.is_some()
            || source.pending_context_rebuild.is_some()
        {
            return Err(ScratchError::new(
                StatusCode::CONFLICT,
                "Another context operation is pending or source is busy".into(),
            ));
        }
        if source.draft_message.is_some() || source.stream_started_at.is_some() {
            return Err(ScratchError::new(
                StatusCode::CONFLICT,
                "Source stream is not finished".into(),
            ));
        }
        let marker = serde_json::json!({"http_transition": Uuid::new_v4().to_string()});
        source.pending_mode_handoff = Some(marker.clone());
        let fingerprint = transition_fingerprint(&source);
        let abort = Arc::new(std::sync::atomic::AtomicBool::new(false));
        drop(source);
        Ok(Self {
            session,
            marker,
            continuation: false,
            first_reply: false,
            fingerprint,
            abort,
            abort_token: tokio_util::sync::CancellationToken::new(),
        })
    }
}

#[cfg(any(test, feature = "test-support"))]
pub async fn reserve_transition_for_test(
    session: Arc<tokio::sync::Mutex<crate::chat::types::ChatSession>>,
) -> impl Drop {
    TransitionReservation::acquire(session).await.unwrap()
}

impl Drop for TransitionReservation {
    fn drop(&mut self) {
        self.abort.store(true, std::sync::atomic::Ordering::SeqCst);
        self.abort_token.cancel();
        let session = self.session.clone();
        let marker = self.marker.clone();
        tokio::spawn(async move {
            let mut source = session.lock().await;
            if source.pending_mode_handoff.as_ref() == Some(&marker) {
                source.pending_mode_handoff = None;
                source.queue_notify.notify_waiters();
            }
        });
    }
}
