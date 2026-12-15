use std::num::NonZeroU32;

use refact_chat_api::{ChatEvent, TurnProgress, TurnProgressStage};

use super::types::ChatSession;

#[derive(Default)]
pub(super) struct InstantProgress {
    last_turn_id: u32,
    current: Option<TurnProgress>,
}

impl InstantProgress {
    fn begin(&mut self) -> Option<TurnProgress> {
        let turn_id = NonZeroU32::new(self.last_turn_id.checked_add(1)?)?;
        self.last_turn_id = turn_id.get();
        let progress = TurnProgress::new(turn_id, TurnProgressStage::Queued);
        self.current = Some(progress);
        Some(progress)
    }

    fn advance(&mut self, turn_id: u32, stage: TurnProgressStage) -> Option<TurnProgress> {
        let progress = self.current.as_mut()?;
        if progress.turn_id.get() != turn_id
            || progress.stage.is_terminal()
            || progress.stage == stage
            || stage == TurnProgressStage::Queued
            || (progress.stage == TurnProgressStage::FirstOutput && !stage.is_terminal())
        {
            return None;
        }
        progress.stage = stage;
        Some(*progress)
    }
}

impl ChatSession {
    pub(crate) fn begin_turn_progress(&mut self) -> Option<u32> {
        if self.closed {
            return None;
        }
        let turn_progress = self.live_diagnostics.turn_progress.begin()?;
        self.emit(ChatEvent::TurnProgressUpdated {
            turn_progress,
        });
        Some(turn_progress.turn_id.get())
    }

    pub(crate) fn advance_turn_progress(&mut self, turn_id: u32, stage: TurnProgressStage) -> bool {
        if self.closed {
            return false;
        }
        let Some(turn_progress) = self.live_diagnostics.turn_progress.advance(turn_id, stage)
        else {
            return false;
        };
        self.emit(ChatEvent::TurnProgressUpdated {
            turn_progress,
        });
        true
    }

    pub(crate) fn turn_progress(&self) -> Option<TurnProgress> {
        self.live_diagnostics.turn_progress.current
    }

    pub(crate) fn advance_current_turn_progress(&mut self, stage: TurnProgressStage) {
        if let Some(progress) = self.turn_progress() {
            self.advance_turn_progress(progress.turn_id.get(), stage);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_duplicate_and_post_terminal_stages_do_not_change_turn_progress() {
        use TurnProgressStage::*;

        let mut progress = InstantProgress::default();
        let first = progress.begin().unwrap();
        assert_eq!(first.stage, Queued);
        assert_eq!(progress.advance(first.turn_id.get(), Queued), None);
        assert_eq!(
            progress
                .advance(first.turn_id.get(), Preparing)
                .unwrap()
                .stage,
            Preparing
        );
        assert_eq!(progress.advance(first.turn_id.get(), Queued), None);
        assert_eq!(progress.advance(first.turn_id.get(), Preparing), None);

        let second = progress.begin().unwrap();
        assert!(second.turn_id > first.turn_id);
        assert_eq!(progress.advance(first.turn_id.get(), FirstOutput), None);
        assert_eq!(progress.current, Some(second));
        let terminal = progress.advance(second.turn_id.get(), Cancelled).unwrap();
        assert_eq!(progress.advance(second.turn_id.get(), Provider), None);
        assert_eq!(progress.advance(second.turn_id.get(), Completed), None);
        assert_eq!(progress.current, Some(terminal));
    }

    #[test]
    fn snapshot_includes_unobserved_progress_and_live_updates_use_the_chat_sequence() {
        use refact_chat_api::EventEnvelope;
        use TurnProgressStage::*;

        let mut session = ChatSession::new("progress-test".into());
        let turn_id = session.begin_turn_progress().unwrap();
        assert!(session.advance_turn_progress(turn_id, Preparing));
        assert!(matches!(
            session.snapshot(),
            ChatEvent::Snapshot { turn_progress: Some(p), .. }
                if p.turn_id.get() == turn_id && p.stage == Preparing
        ));

        let baseline = session.event_seq;
        let mut rx = session.subscribe();
        for (index, stage) in [Privacy, Provider, FirstOutput, Completed]
            .into_iter()
            .enumerate()
        {
            assert!(session.advance_turn_progress(turn_id, stage));
            let raw = rx.try_recv().unwrap();
            let envelope: EventEnvelope = serde_json::from_str(raw.as_str()).unwrap();
            assert_eq!(envelope.seq, baseline + 1 + index as u64);
            assert!(matches!(
                envelope.event,
                ChatEvent::TurnProgressUpdated { turn_progress: p }
                    if p.turn_id.get() == turn_id && p.stage == stage
            ));
        }
        assert!(!session.advance_turn_progress(turn_id, Failed));
        assert!(rx.try_recv().is_err());
    }
}
