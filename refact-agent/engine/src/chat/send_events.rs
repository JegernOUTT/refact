use std::collections::{HashMap, VecDeque};

use refact_chat_api::versioned_settings::SettingsRevision;
use refact_chat_api::{
    ChatEvent, PromptOutcome, PromptOutcomeKind, SendEvent, SubmissionProjection, SubmissionState,
};
use refact_chat_history::trajectory_snapshot::{
    SendReceiptDisposition, SnapshotPrompt, SnapshotSendReceipt,
};

use super::generation::keep_review_ticket;
use super::types::ChatSession;
use crate::call_validation::ChatMessage;

const SUBMISSION_CAPACITY: usize = 64;
const SEND_DIGEST_CAPACITY: usize = 256;

/// Small authoritative projection of Send/settings outcomes for one live incarnation.
#[derive(Default)]
pub(crate) struct SendLedger {
    seq: u64,
    submissions: VecDeque<SubmissionProjection>,
    receipts: HashMap<String, SnapshotSendReceipt>,
    /// Prompts that an earlier engine left open and whose message is not in the chat. They have no
    /// receipt, so their ids can be used again.
    lost: HashMap<String, SnapshotPrompt>,
    digest_order: VecDeque<String>,
}

impl SendLedger {
    fn record(&mut self, event: &SendEvent) {
        match event {
            SendEvent::SubmissionWaiting {
                request_id,
                waiting,
            } => {
                if let Some(row) = self.open_mut(request_id) {
                    row.waiting = *waiting;
                }
                return;
            }
            SendEvent::SubmissionFinished {
                request_id,
                outcome,
            } => {
                if let Some(row) = self.open_mut(request_id) {
                    row.waiting = None;
                    row.outcome = Some(outcome.clone());
                }
                return;
            }
            _ => {}
        }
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
            // A prompt whose client still waits for its outcome is never forgotten.
            if self.submissions.len() >= SUBMISSION_CAPACITY {
                if let Some(ended) = self.submissions.iter().position(|s| s.outcome.is_some()) {
                    self.submissions.remove(ended);
                }
            }
            self.submissions.push_back(SubmissionProjection {
                request_id: request_id.clone(),
                state,
                message_id: message_id.cloned(),
                reason: reason.cloned(),
                waiting: None,
                outcome: None,
                joined_to: None,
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

    pub(crate) fn submission(&self, request_id: &str) -> Option<&SubmissionProjection> {
        self.submissions.iter().find(|s| s.request_id == request_id)
    }

    /// The prompt's row, while it has no outcome.
    pub(crate) fn open(&self, request_id: &str) -> Option<&SubmissionProjection> {
        self.submission(request_id)
            .filter(|row| row.outcome.is_none())
    }

    fn open_mut(&mut self, request_id: &str) -> Option<&mut SubmissionProjection> {
        self.submissions
            .iter_mut()
            .find(|row| row.request_id == request_id && row.outcome.is_none())
    }

    pub(crate) fn is_open(&self, request_id: &str) -> bool {
        self.open(request_id).is_some()
    }

    pub(crate) fn open_ids(&self) -> Vec<String> {
        self.submissions
            .iter()
            .filter(|row| row.outcome.is_none())
            .map(|row| row.request_id.clone())
            .collect()
    }

    /// The later prompt took over the turn of the earlier one.
    pub(crate) fn join(&mut self, earlier: &str, later: &str) {
        if let Some(row) = self.open_mut(earlier) {
            row.joined_to = Some(later.to_owned());
        }
    }

    /// The prompt's message is in the chat, though no turn is about it yet.
    pub(crate) fn note_appended(&mut self, request_id: &str, message_id: &str) {
        if let Some(receipt) = self.receipts.get_mut(request_id) {
            receipt.message_id = Some(message_id.to_owned());
        }
    }

    /// Whether a model may have seen the prompt.
    pub(crate) fn was_appended(&self, request_id: &str) -> bool {
        let receipt = self.receipts.get(request_id);
        receipt.is_none_or(|receipt| receipt.message_id.is_some())
    }

    pub(crate) fn saved_prompts(&self) -> Vec<SnapshotPrompt> {
        self.submissions
            .iter()
            .filter_map(|row| {
                let Some(receipt) = self.receipts.get(&row.request_id) else {
                    return self.lost.get(&row.request_id).cloned();
                };
                Some(SnapshotPrompt {
                    request_id: row.request_id.clone(),
                    input_digest: receipt.input_digest.clone(),
                    accepted_revision: receipt.accepted_revision,
                    client_message_id: receipt.client_message_id.clone(),
                    message_id: receipt.message_id.clone(),
                    outcome: row.outcome.clone(),
                })
            })
            .collect()
    }

    /// Takes over the prompts of the engine that had this chat before. What became of one that it
    /// left open, nobody can tell. Such a prompt's id is admitted again only if its message is not
    /// in the chat: then nothing is left of it, and whoever sends it once more decides that.
    pub(crate) fn restore_prompts(&mut self, saved: Vec<SnapshotPrompt>, chat: &[ChatMessage]) {
        for prompt in saved {
            if self.receipts.contains_key(&prompt.request_id)
                || self.submission(&prompt.request_id).is_some()
            {
                continue;
            }
            let outcome = prompt
                .outcome
                .clone()
                .unwrap_or_else(super::prompt_run::left_open);
            let left_open = outcome.code.as_deref() == Some(super::prompt_run::WORKER_STOPPED);
            let in_chat = |id: &String| chat.iter().any(|message| message.message_id == *id);
            let lost = left_open && !prompt.message_id.as_ref().is_some_and(in_chat);
            let disposition = match outcome.kind {
                PromptOutcomeKind::Unknown => SendReceiptDisposition::OutcomeUnknown,
                _ => SendReceiptDisposition::Completed,
            };
            self.submissions.push_back(SubmissionProjection {
                request_id: prompt.request_id.clone(),
                state: SubmissionState::Saved,
                message_id: prompt.message_id.clone(),
                reason: None,
                waiting: None,
                outcome: Some(outcome),
                joined_to: None,
            });
            if lost {
                self.lost.insert(prompt.request_id.clone(), prompt);
                continue;
            }
            self.digest_order.push_back(prompt.request_id.clone());
            self.receipts.insert(
                prompt.request_id.clone(),
                SnapshotSendReceipt {
                    request_id: prompt.request_id,
                    input_digest: prompt.input_digest,
                    accepted_revision: prompt.accepted_revision,
                    client_message_id: prompt.client_message_id,
                    message_id: prompt.message_id,
                    turn_id: None,
                    disposition,
                },
            );
        }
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
        // A prompt that is admitted again gets a new outcome.
        self.lost.remove(request_id);
        self.submissions
            .retain(|row| row.request_id != request_id || row.outcome.is_none());
        self.digest_order.push_back(request_id.to_owned());
        self.receipts.insert(
            request_id.into(),
            SnapshotSendReceipt {
                request_id: request_id.into(),
                input_digest: hex::encode(digest),
                accepted_revision: revision,
                client_message_id,
                message_id: None,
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
    /// Assigns the event order under the chat lock; delivery never awaits a consumer. A Send that
    /// is refused or withdrawn gets its outcome right after.
    pub(crate) fn publish_send_event(&mut self, event: SendEvent) {
        let ended = match &event {
            SendEvent::SubmissionRejected {
                request_id,
                reason,
                ..
            } => Some((
                request_id.clone(),
                PromptOutcome::with_code(
                    PromptOutcomeKind::NotStarted,
                    super::prompt_run::NOT_SENT,
                )
                .explained(reason.clone()),
            )),
            SendEvent::SubmissionCancelled {
                request_id, ..
            } => Some((
                request_id.clone(),
                super::prompt_run::cancelled(super::prompt_run::STOPPED),
            )),
            _ => None,
        };
        self.record_and_emit(event);
        if let Some((request_id, outcome)) = ended {
            self.finish_refused_prompt(&request_id, outcome);
        }
    }

    fn record_and_emit(&mut self, event: SendEvent) {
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
        if dirty {
            match event {
                SendEvent::SubmissionRejected {
                    ..
                }
                | SendEvent::SubmissionCancelled {
                    ..
                } => keep_review_ticket(self, Self::increment_version),
                // Saved with the chat, but not part of the work a goal verifier judges.
                SendEvent::SubmissionFinished {
                    ..
                } if !self.closed => keep_review_ticket(self, Self::mark_trajectory_dirty),
                _ => {}
            }
        }
        self.emit(ChatEvent::SendEvent {
            topic: event.topic(),
            incarnation,
            send_seq,
            event,
        });
    }

    pub(crate) fn restore_prompts(&mut self, saved: Vec<SnapshotPrompt>) {
        let sends = &mut self.settings.get_mut().unwrap().sends;
        sends.restore_prompts(saved, &self.messages);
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
#[path = "prompt_outcome_tests.rs"]
mod prompt_outcome_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn finished(id: &str) -> SendEvent {
        SendEvent::SubmissionFinished {
            request_id: id.into(),
            outcome: PromptOutcome::new(PromptOutcomeKind::Completed),
        }
    }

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
        ledger.record(&accepted("open"));
        for i in 0..SUBMISSION_CAPACITY + 5 {
            ledger.record(&accepted(&format!("r{i}")));
            let id = format!("r{i}");
            ledger.remember_digest(&id, [i as u8; 32], revision, None);
            ledger.finish(&id, SendReceiptDisposition::Completed);
            ledger.record(&finished(&id));
        }
        assert_eq!(ledger.submissions().len(), SUBMISSION_CAPACITY);
        assert!(ledger.submission("r0").is_none());
        assert_eq!(ledger.open_ids(), ["open"]);
        for i in 0..2 * SUBMISSION_CAPACITY {
            ledger.record(&accepted(&format!("waiting{i}")));
        }
        assert_eq!(
            ledger.open_ids().len(),
            2 * SUBMISSION_CAPACITY + 1,
            "a prompt without an outcome is never forgotten"
        );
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

    /// Its message is in the chat before the prompt hooks run and before a turn is about it.
    #[test]
    fn the_id_of_a_prompt_left_open_is_free_until_its_message_is_in_the_chat() {
        let mut session = ChatSession::new("saved-prompt".into());
        let revision = session.settings_revision();
        let sends = &mut session.settings.get_mut().unwrap().sends;
        sends.remember_digest("r1", [1; 32], revision, None);
        session.publish_send_event(accepted("r1"));
        let reopened = |session: &mut ChatSession| {
            let mut saved = session.settings.get_mut().unwrap().sends.saved_prompts();
            // The second engine finds what the first one wrote without touching the prompt.
            let [first, second] = [(); 2].map(|()| {
                let mut ledger = SendLedger::default();
                // A chat may be bound to its file more than once.
                for _ in 0..2 {
                    ledger.restore_prompts(saved.clone(), &session.messages);
                }
                saved = ledger.saved_prompts();
                assert_eq!(ledger.submissions().len(), 1);
                let kind = ledger.submissions()[0].outcome.as_ref().unwrap().kind;
                (kind, ledger.receipt("r1").is_some())
            });
            assert_eq!(first, second);
            first
        };
        assert_eq!(reopened(&mut session), (PromptOutcomeKind::Unknown, false));
        session.claim_prompt("r1");
        assert_eq!(reopened(&mut session), (PromptOutcomeKind::Unknown, false));
        session.settings.get_mut().unwrap().sends.park("r1");
        assert_eq!(reopened(&mut session), (PromptOutcomeKind::Unknown, false));
        let mut closed = ChatSession::new("saved-prompt".into());
        let sends = &mut closed.settings.get_mut().unwrap().sends;
        sends.remember_digest("r1", [1; 32], revision, None);
        closed.publish_send_event(accepted("r1"));
        closed.finish_prompts_on_close();
        assert_eq!(
            reopened(&mut closed),
            (PromptOutcomeKind::NotStarted, false)
        );
        session.append_admitted_input(crate::call_validation::ChatMessage::new(
            "user".into(),
            "hello".into(),
        ));
        assert_eq!(reopened(&mut session), (PromptOutcomeKind::Unknown, true));
        session.publish_send_event(finished("r1"));
        assert_eq!(reopened(&mut session), (PromptOutcomeKind::Completed, true));
    }

    #[test]
    fn a_refused_or_withdrawn_send_gets_one_outcome_and_keeps_it() {
        for (event, kind) in [
            (
                SendEvent::SubmissionRejected {
                    request_id: "r1".into(),
                    reason: "chat is sealed".into(),
                    phase: "before_append".into(),
                    retryable: true,
                },
                PromptOutcomeKind::NotStarted,
            ),
            (
                SendEvent::SubmissionCancelled {
                    request_id: "r1".into(),
                    reason: "send_interrupted".into(),
                },
                PromptOutcomeKind::Cancelled,
            ),
        ] {
            let mut session = ChatSession::new("refused-send".into());
            session.publish_send_event(accepted("r1"));
            let mut rx = session.subscribe();
            session.publish_send_event(event);
            session.finish_prompt("r1", PromptOutcome::new(PromptOutcomeKind::Completed));
            let kinds: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
                .map(|raw| serde_json::from_str::<serde_json::Value>(&raw).unwrap())
                .filter(|value| value["event"]["kind"] == "submission_finished")
                .map(|value| value["event"]["outcome"]["kind"].clone())
                .collect();
            assert_eq!(kinds, [serde_json::to_value(kind).unwrap()]);
            let row = &session.submission_projections()[0];
            assert_eq!(row.outcome.as_ref().unwrap().kind, kind);
            assert!(!session.settle_prompts());
        }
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
