use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

#[derive(Clone, Copy)]
#[repr(usize)]
pub(super) enum Stage {
    HttpAccept,
    Queued,
    Claim,
    HookSnapshot,
    HookVerdict,
    UserAppend,
    EnrichmentStart,
    EnrichmentEnd,
    PrivacyStart,
    PrivacyEnd,
    ProviderSend,
    FirstWireByte,
    FirstVisibleToken,
    TurnEnd,
}

const STAGE_COUNT: usize = Stage::TurnEnd as usize + 1;
const MISSING: u64 = u64::MAX;

pub(super) struct RequestTiming {
    id: u64,
    accepted: Instant,
    stamps: [AtomicU64; STAGE_COUNT],
}

impl RequestTiming {
    pub(super) fn enabled(accepted: Instant) -> Option<Arc<Self>> {
        super::perf_diagnostics::is_enabled().then(|| Arc::new(Self::new(accepted)))
    }

    fn new(accepted: Instant) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            accepted,
            stamps: std::array::from_fn(|index| {
                AtomicU64::new(if index == Stage::HttpAccept as usize {
                    0
                } else {
                    MISSING
                })
            }),
        }
    }

    pub(super) fn mark(&self, stage: Stage) {
        self.mark_at(stage, Instant::now());
    }

    fn mark_at(&self, stage: Stage, at: Instant) {
        let elapsed = at
            .saturating_duration_since(self.accepted)
            .as_micros()
            .min((MISSING - 1) as u128) as u64;
        let _ = self.stamps[stage as usize].compare_exchange(
            MISSING,
            elapsed,
            Ordering::Release,
            Ordering::Relaxed,
        );
    }

    pub(super) fn finish(&self) {
        let elapsed = self
            .accepted
            .elapsed()
            .as_micros()
            .min((MISSING - 1) as u128) as u64;
        if self.stamps[Stage::TurnEnd as usize]
            .compare_exchange(MISSING, elapsed, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        let [
            http_accept_us,
            queued_us,
            claim_us,
            hook_snapshot_us,
            hook_verdict_us,
            user_append_us,
            enrichment_start_us,
            enrichment_end_us,
            privacy_start_us,
            privacy_end_us,
            provider_send_us,
            first_wire_byte_us,
            first_visible_token_us,
            turn_end_us,
        ] = self
            .stamps
            .each_ref()
            .map(|stamp| stamp.load(Ordering::Acquire));
        tracing::info!(target: "perf_diagnostics", schema_version = 1_u64, request_sequence = self.id,
            http_accept_us, queued_us, claim_us, hook_snapshot_us, hook_verdict_us, user_append_us,
            enrichment_start_us, enrichment_end_us, privacy_start_us, privacy_end_us, provider_send_us,
            first_wire_byte_us, first_visible_token_us, turn_end_us, "chat_request_timing");
    }
}

impl Drop for RequestTiming {
    fn drop(&mut self) {
        self.finish();
    }
}

tokio::task_local! {
    pub(super) static ACTIVE: Option<Arc<RequestTiming>>;
}

pub(super) fn capture() -> Option<Arc<RequestTiming>> {
    ACTIVE.try_with(Clone::clone).ok().flatten()
}

pub(super) fn mark(stage: Stage) {
    let _ = ACTIVE.try_with(|timing| {
        if let Some(timing) = timing {
            timing.mark(stage);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn request_stages_preserve_first_monotonic_timestamp_and_missing_fields() {
        let start = Instant::now();
        let timing = RequestTiming::new(start);
        let stages = [
            Stage::Queued,
            Stage::Claim,
            Stage::HookSnapshot,
            Stage::HookVerdict,
            Stage::UserAppend,
            Stage::EnrichmentStart,
            Stage::EnrichmentEnd,
            Stage::PrivacyStart,
            Stage::PrivacyEnd,
            Stage::ProviderSend,
            Stage::FirstWireByte,
            Stage::FirstVisibleToken,
            Stage::TurnEnd,
        ];
        assert_eq!(
            timing.stamps[Stage::Queued as usize].load(Ordering::Acquire),
            MISSING
        );
        for (index, stage) in stages.into_iter().enumerate() {
            timing.mark_at(stage, start + Duration::from_micros(index as u64 + 1));
            timing.mark_at(stage, start + Duration::from_secs(1));
        }
        assert_eq!(
            timing
                .stamps
                .each_ref()
                .map(|stamp| stamp.load(Ordering::Acquire)),
            std::array::from_fn::<_, STAGE_COUNT, _>(|index| index as u64)
        );
        assert_eq!(
            RequestTiming::new(start).stamps[Stage::Queued as usize].load(Ordering::Acquire),
            MISSING
        );
    }
}
