use std::collections::{HashMap, VecDeque};

use refact_chat_api::versioned_settings::SettingsRevision;
use refact_chat_api::{ChatEvent, SendEvent, SubmissionProjection, SubmissionState};
use refact_chat_history::trajectory_snapshot::{SendReceiptDisposition, SnapshotSendReceipt};

use super::types::ChatSession;

const SUBMISSION_CAPACITY: usize = 64;
const SEND_DIGEST_CAPACITY: usize = 256;

/// Small authoritative projection of Send/settings outcomes for one live incarnation.
#[derive(Default)]
pub(crate) struct SendLedger {
    seq: u64,
    submissions: VecDeque<SubmissionProjection>,
    receipts: HashMap<String, SnapshotSendReceipt>,
    digest_order: VecDeque<String>,
}

impl SendLedger {
    fn record(&mut self, event: &SendEvent) {
        let (request_id, state, message_id, reason) = match event {
            SendEvent::SubmissionAccepted {
                request_id, ..
            } => (request_id, SubmissionState::Queued, None, None),
            SendEvent::SubmissionPreparing {
                request_id, ..
            } => (request_id, SubmissionState::Preparing, None, None),
            SendEvent::SubmissionSaved {
                request_id,
                message_id,
                ..
            } => (request_id, SubmissionState::Saved, Some(message_id), None),
            SendEvent::SubmissionDispatched {
                request_id,
                message_id,
            } => (
                request_id,
                SubmissionState::Dispatched,
                Some(message_id),
                None,
            ),
            SendEvent::SubmissionRejected {
                request_id,
                reason,
                ..
            } => (request_id, SubmissionState::Rejected, None, Some(reason)),
            SendEvent::SubmissionCancelled {
                request_id,
                reason,
            } => (request_id, SubmissionState::Cancelled, None, Some(reason)),
            _ => return,
        };
        if let Some(existing) = self
            .submissions
            .iter_mut()
            .find(|s| &s.request_id == request_id)
        {
            if existing.state.is_terminal()
                || (state == SubmissionState::Preparing
                    && matches!(
                        existing.state,
                        SubmissionState::Saved | SubmissionState::Dispatched
                    ))
            {
                return;
            }
            existing.state = state;
            if message_id.is_some() {
                existing.message_id = message_id.cloned();
            }
            existing.reason = reason.cloned();
        } else {
            if self.submissions.len() >= SUBMISSION_CAPACITY {
                let evict = self
                    .submissions
                    .iter()
                    .position(|s| s.state.is_terminal() || s.state == SubmissionState::Dispatched)
                    .unwrap_or(0);
                self.submissions.remove(evict);
            }
            self.submissions.push_back(SubmissionProjection {
                request_id: request_id.clone(),
                state,
                message_id: message_id.cloned(),
                reason: reason.cloned(),
            });
        }
        if let Some(receipt) = self.receipts.get_mut(request_id) {
            if Self::terminal(&receipt.disposition) {
                return;
            }
            receipt.disposition = match state {
                SubmissionState::Queued => SendReceiptDisposition::Accepted,
                SubmissionState::Preparing | SubmissionState::Saved => {
                    SendReceiptDisposition::Preparing
                }
                SubmissionState::Dispatched => SendReceiptDisposition::Dispatched,
                SubmissionState::Rejected | SubmissionState::Cancelled => {
                    SendReceiptDisposition::Rejected
                }
            };
            if state.is_terminal() {
                self.trim_terminal();
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn submission(&self, request_id: &str) -> Option<&SubmissionProjection> {
        self.submissions.iter().find(|s| s.request_id == request_id)
    }

    pub(crate) fn submissions(&self) -> Vec<SubmissionProjection> {
        self.submissions.iter().cloned().collect()
    }

    pub(crate) fn digest(&self, request_id: &str) -> Option<([u8; 32], SettingsRevision)> {
        let receipt = self.receipts.get(request_id)?;
        let mut digest = [0; 32];
        hex::decode_to_slice(&receipt.input_digest, &mut digest).ok()?;
        Some((digest, receipt.accepted_revision))
    }

    pub(crate) fn receipt(&self, request_id: &str) -> Option<&SnapshotSendReceipt> {
        self.receipts.get(request_id)
    }

    fn terminal(disposition: &SendReceiptDisposition) -> bool {
        matches!(
            disposition,
            SendReceiptDisposition::Completed | SendReceiptDisposition::Rejected
        )
    }

    pub(crate) fn finish(&mut self, request_id: &str, disposition: SendReceiptDisposition) -> bool {
        let Some(receipt) = self.receipts.get_mut(request_id) else {
            return false;
        };
        if Self::terminal(&receipt.disposition) {
            return false;
        }
        receipt.disposition = disposition;
        self.trim_terminal();
        true
    }

    pub(crate) fn note_turn(&mut self, request_id: &str, turn: Option<u32>) {
        if let Some(receipt) = self.receipts.get_mut(request_id) {
            receipt.turn_id = turn.map(|turn| turn.to_string());
        }
    }

    pub(crate) fn park(&mut self, request_id: &str) {
        if let Some(row) = self.receipts.get_mut(request_id) {
            if !Self::terminal(&row.disposition) {
                row.disposition = SendReceiptDisposition::Parked;
            }
        }
    }

    pub(crate) fn remember_digest(
        &mut self,
        request_id: &str,
        digest: [u8; 32],
        revision: SettingsRevision,
        client_message_id: Option<String>,
    ) {
        if self.receipts.contains_key(request_id) {
            return;
        }
        self.digest_order.push_back(request_id.to_owned());
        self.receipts.insert(
            request_id.into(),
            SnapshotSendReceipt {
                request_id: request_id.into(),
                input_digest: hex::encode(digest),
                accepted_revision: revision,
                client_message_id,
                turn_id: None,
                disposition: SendReceiptDisposition::Accepted,
            },
        );
    }

    fn trim_terminal(&mut self) {
        let retained = self
            .receipts
            .values()
            .filter(|row| Self::terminal(&row.disposition))
            .count();
        if retained <= SEND_DIGEST_CAPACITY {
            return;
        }
        let mut evict = retained - SEND_DIGEST_CAPACITY;
        self.digest_order.retain(|id| {
            if evict > 0
                && self
                    .receipts
                    .get(id)
                    .is_some_and(|row| Self::terminal(&row.disposition))
            {
                self.receipts.remove(id);
                evict -= 1;
                false
            } else {
                true
            }
        });
    }
}

impl ChatSession {
    /// Assigns the event order under the chat lock; delivery never awaits a consumer.
    pub(crate) fn publish_send_event(&mut self, event: SendEvent) {
        let (incarnation, send_seq, dirty) = {
            let state = self.settings.get_mut().unwrap();
            let dirty = event
                .request_id()
                .is_some_and(|id| state.sends.receipt(id).is_some());
            state.sends.record(&event);
            state.sends.seq = state.sends.seq.saturating_add(1);
            (
                state.cas.current().incarnation().to_string(),
                state.sends.seq,
                dirty,
            )
        };
        if dirty
            && !matches!(
                event,
                SendEvent::SubmissionAccepted { .. } | SendEvent::SubmissionPreparing { .. }
            )
        {
            self.increment_version();
        }
        self.emit(ChatEvent::SendEvent {
            topic: event.topic(),
            incarnation,
            send_seq,
            event,
        });
    }

    pub(crate) fn submission_projections(&self) -> Vec<SubmissionProjection> {
        self.settings.lock().unwrap().sends.submissions()
    }
}

/// Traces a change to the chat's available skills. The `chat.skills` projection itself is
/// published by the event-bus adapters. Callers invoke it only after the session lock is released.
pub(crate) fn publish_skills_changed(
    chat_id: &str,
    available_count: usize,
    included: Vec<String>,
    active_skill: Option<String>,
) {
    tracing::trace!(
        %chat_id,
        available_count,
        included = included.len(),
        active = active_skill.is_some(),
        "chat skills changed"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn accepted(id: &str) -> SendEvent {
        SendEvent::SubmissionAccepted {
            request_id: id.into(),
            client_message_id: None,
            settings_revision: refact_chat_api::versioned_settings::SettingsRevision::initial(
                refact_chat_api::versioned_settings::SettingsIncarnation::fresh(),
            ),
            priority: false,
        }
    }

    #[test]
    fn projection_keeps_terminal_and_saved_states_monotonic() {
        let mut ledger = SendLedger::default();
        ledger.record(&accepted("a"));
        ledger.record(&SendEvent::SubmissionSaved {
            request_id: "a".into(),
            message_id: "m".into(),
            journal_id: None,
            store_sequence: None,
        });
        ledger.record(&SendEvent::SubmissionPreparing {
            request_id: "a".into(),
            stage: refact_chat_api::PreparationStage::Hooks,
        });
        assert_eq!(
            ledger.submission("a").unwrap().state,
            SubmissionState::Saved
        );
        assert_eq!(
            ledger.submission("a").unwrap().message_id.as_deref(),
            Some("m")
        );
        ledger.record(&SendEvent::SubmissionRejected {
            request_id: "a".into(),
            reason: "x".into(),
            phase: "dispatch".into(),
            retryable: false,
        });
        ledger.record(&accepted("a"));
        assert_eq!(
            ledger.submission("a").unwrap().state,
            SubmissionState::Rejected
        );
    }

    #[test]
    fn projection_and_digests_are_bounded() {
        let mut ledger = SendLedger::default();
        let revision = SettingsRevision::initial(
            refact_chat_api::versioned_settings::SettingsIncarnation::fresh(),
        );
        for i in 0..SUBMISSION_CAPACITY + 5 {
            ledger.record(&accepted(&format!("r{i}")));
            let id = format!("r{i}");
            ledger.remember_digest(&id, [i as u8; 32], revision, None);
            ledger.finish(&id, SendReceiptDisposition::Completed);
        }
        assert_eq!(ledger.submissions().len(), SUBMISSION_CAPACITY);
        assert!(ledger.submission("r0").is_none());
        for i in SUBMISSION_CAPACITY + 5..SEND_DIGEST_CAPACITY + 10 {
            let id = format!("r{i}");
            ledger.remember_digest(&id, [0; 32], revision, None);
            ledger.finish(&id, SendReceiptDisposition::Completed);
        }
        assert!(ledger.digest("r0").is_none());
        assert!(ledger
            .digest(&format!("r{}", SEND_DIGEST_CAPACITY + 9))
            .is_some());
        assert_eq!(ledger.receipts.len(), SEND_DIGEST_CAPACITY);
    }

    #[test]
    fn digest_eviction_retains_active_receipts() {
        let mut ledger = SendLedger::default();
        let revision = SettingsRevision::initial(
            refact_chat_api::versioned_settings::SettingsIncarnation::fresh(),
        );
        let first_terminal = "r0";
        let active = "active";
        for i in 0..SEND_DIGEST_CAPACITY - 1 {
            let request = format!("r{i}");
            ledger.remember_digest(&request, [0; 32], revision, None);
            ledger.finish(&request, SendReceiptDisposition::Completed);
        }
        ledger.remember_digest(active, [1; 32], revision, Some("optimistic".into()));
        assert!(ledger.receipt(first_terminal).is_some());
        for i in SEND_DIGEST_CAPACITY - 1..=SEND_DIGEST_CAPACITY {
            let request = format!("r{i}");
            ledger.remember_digest(&request, [0; 32], revision, None);
            ledger.finish(&request, SendReceiptDisposition::Completed);
        }
        assert!(ledger.receipt(first_terminal).is_none());
        assert!(ledger.receipt(active).is_some());
    }

    #[test]
    fn publish_assigns_monotonic_sequence_and_snapshot_projection() {
        let mut session = ChatSession::new("send-events".into());
        let mut rx = session.subscribe();
        session.publish_send_event(accepted("r1"));
        session.publish_send_event(SendEvent::SubmissionDispatched {
            request_id: "r1".into(),
            message_id: "m1".into(),
        });
        let mut seqs = Vec::new();
        while let Ok(raw) = rx.try_recv() {
            let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
            if value["type"] == "send_event" {
                assert_eq!(value["topic"], "chat.submission");
                assert_eq!(value["chat_id"], "send-events");
                seqs.push(value["send_seq"].as_u64().unwrap());
            }
        }
        assert_eq!(seqs, vec![1, 2]);
        let projections = session.submission_projections();
        assert_eq!(projections.len(), 1);
        assert_eq!(projections[0].state, SubmissionState::Dispatched);
        let ChatEvent::Snapshot {
            submissions, ..
        } = session.snapshot()
        else {
            panic!("expected snapshot")
        };
        assert_eq!(submissions, projections);
    }
}
