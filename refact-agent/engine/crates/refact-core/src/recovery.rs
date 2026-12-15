use serde::{Deserialize, Serialize};
use std::sync::{
    atomic::{AtomicBool, AtomicU32, Ordering},
    Mutex, OnceLock,
};
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryMode {
    Off,
    Transient,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryPolicy {
    pub mode: RecoveryMode,
    pub max_retries: u32,
    pub delay_ms: u64,
    pub total_timeout_ms: u64,
}
impl Default for RecoveryPolicy {
    fn default() -> Self {
        Self {
            mode: RecoveryMode::Transient,
            max_retries: 2,
            delay_ms: 10_000,
            total_timeout_ms: 600_000,
        }
    }
}
impl RecoveryPolicy {
    pub fn validate(&self) -> Result<(), String> {
        if self.max_retries > 100
            || self.delay_ms > 3_600_000
            || !(1_000..=86_400_000).contains(&self.total_timeout_ms)
        {
            return Err("Recovery policy exceeds allowed bounds".into());
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryPolicyOverrides {
    pub mode: Option<RecoveryMode>,
    pub max_retries: Option<u32>,
    pub delay_ms: Option<u64>,
    pub total_timeout_ms: Option<u64>,
}
impl RecoveryPolicyOverrides {
    pub fn is_empty(&self) -> bool {
        self.mode.is_none()
            && self.max_retries.is_none()
            && self.delay_ms.is_none()
            && self.total_timeout_ms.is_none()
    }
    pub fn resolve(&self, mut inherited: RecoveryPolicy) -> Result<RecoveryPolicy, String> {
        if let Some(v) = self.mode {
            inherited.mode = v;
        }
        if let Some(v) = self.max_retries {
            inherited.max_retries = v;
        }
        if let Some(v) = self.delay_ms {
            inherited.delay_ms = v;
        }
        if let Some(v) = self.total_timeout_ms {
            inherited.total_timeout_ms = v;
        }
        inherited.validate()?;
        Ok(inherited)
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryPolicySource {
    Global,
    Project,
    Thread,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryState {
    Waiting,
    Attempting,
    NeedsAction,
    Exhausted,
    Cancelled,
    Succeeded,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryError {
    pub category: String,
    pub title: String,
    pub explanation: String,
    pub suggested_action: String,
    pub is_retryable: bool,
    pub raw_error: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveryAttempt {
    pub at_ms: u64,
    pub retry_number: u32,
    pub error: Option<RecoveryError>,
    pub outcome: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveryRecord {
    pub operation_id: String,
    pub run_id: String,
    pub revision: u64,
    pub state: RecoveryState,
    pub policy: RecoveryPolicy,
    pub policy_source: RecoveryPolicySource,
    pub manual: bool,
    pub retries_used: u32,
    pub latest_error: RecoveryError,
    pub next_retry_at_ms: Option<u64>,
    pub deadline_at_ms: Option<u64>,
    pub terminal_reason: Option<String>,
    pub attempts: Vec<RecoveryAttempt>,
}
impl RecoveryRecord {
    pub fn holds_goal(&self) -> bool {
        self.state != RecoveryState::Succeeded
    }
    pub fn interrupt_on_reload(&mut self) {
        if matches!(
            self.state,
            RecoveryState::Waiting | RecoveryState::Attempting
        ) {
            self.state = RecoveryState::NeedsAction;
            self.revision = self.revision.saturating_add(1);
            self.next_retry_at_ms = None;
            self.terminal_reason = Some("interrupted".into());
        }
        if self.policy.validate().is_err() {
            self.state = RecoveryState::NeedsAction;
            self.terminal_reason = Some("invalid_persisted_policy".into());
            self.next_retry_at_ms = None;
        }
        self.attempts.truncate(101);
    }
}

#[derive(Debug)]
pub struct RecoveryBudget {
    policy: RecoveryPolicy,
    sends: AtomicU32,
    cancelled: AtomicBool,
    deadline: OnceLock<Instant>,
    deadline_gate: Mutex<()>,
    revision: watch::Sender<()>,
}
impl RecoveryBudget {
    pub fn new(policy: RecoveryPolicy) -> Self {
        Self {
            policy,
            sends: AtomicU32::new(0),
            cancelled: AtomicBool::new(false),
            deadline: OnceLock::new(),
            deadline_gate: Mutex::new(()),
            revision: watch::Sender::new(()),
        }
    }
    pub fn new_manual(policy: RecoveryPolicy) -> Self {
        let budget = Self::new(policy);
        budget.sends.store(1, Ordering::SeqCst);
        budget.start_recovery();
        budget
    }
    pub fn start_recovery(&self) {
        if self.deadline.get().is_some() {
            return;
        }
        let _gate = self.deadline_gate.lock().unwrap_or_else(|e| e.into_inner());
        if self
            .deadline
            .set(Instant::now() + Duration::from_millis(self.policy.total_timeout_ms))
            .is_ok()
        {
            self.revision.send_replace(());
        }
    }
    pub fn deadline_remaining(&self) -> Duration {
        self.deadline
            .get()
            .map(|d| d.saturating_duration_since(Instant::now()))
            .unwrap_or(Duration::MAX)
    }
    pub fn check(&self) -> Result<(), String> {
        self.check_cancelled()?;
        Self::check_deadline(self.deadline_remaining())
    }
    fn check_cancelled(&self) -> Result<(), String> {
        if self.cancelled.load(Ordering::SeqCst) {
            return Err("Recovery cancelled".into());
        }
        Ok(())
    }
    fn check_deadline(remaining: Duration) -> Result<(), String> {
        if remaining.is_zero() {
            return Err("Recovery deadline exhausted".into());
        }
        Ok(())
    }
    pub fn reserve_send(&self) -> Result<u32, String> {
        self.check()?;
        self.charge_send()
    }
    #[cfg(test)]
    pub fn try_reserve_send(&self) -> Result<u32, String> {
        self.check_cancelled()?;
        let _gate = match self.deadline_gate.try_lock() {
            Ok(gate) => gate,
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return Err("Recovery deadline busy".into()),
        };
        self.check_cancelled()?;
        Self::check_deadline(self.deadline_remaining())?;
        self.charge_send()
    }
    fn charge_send(&self) -> Result<u32, String> {
        self.sends
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                (n <= self.policy.max_retries).then(|| n + 1)
            })
            .map_err(|_| "Recovery retries exhausted".into())
    }
    pub fn policy(&self) -> &RecoveryPolicy {
        &self.policy
    }
    pub fn sends_used(&self) -> u32 {
        self.sends.load(Ordering::SeqCst)
    }
    pub fn retries_used(&self) -> u32 {
        self.sends_used().saturating_sub(1)
    }
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.revision.send_replace(());
    }

    pub async fn stopped(&self) -> String {
        let mut changes = self.revision.subscribe();
        loop {
            changes.borrow_and_update();
            if let Err(error) = self.check() {
                return error;
            }
            let Some(deadline) = self.deadline.get().copied() else {
                let _ = changes.changed().await;
                continue;
            };
            tokio::select! {
                _ = changes.changed() => {},
                _ = tokio::time::sleep_until(deadline) => {},
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_persisted_with_retired_retry_not_before_still_loads() {
        let record = RecoveryRecord {
            operation_id: "operation".into(),
            run_id: "run".into(),
            revision: 3,
            state: RecoveryState::Waiting,
            policy: RecoveryPolicy::default(),
            policy_source: RecoveryPolicySource::Thread,
            manual: false,
            retries_used: 1,
            latest_error: RecoveryError {
                category: "RateLimited".into(),
                title: "Rate limited".into(),
                explanation: "429".into(),
                suggested_action: "retry".into(),
                is_retryable: true,
                raw_error: "429".into(),
            },
            next_retry_at_ms: Some(10),
            deadline_at_ms: Some(20),
            terminal_reason: None,
            attempts: Vec::new(),
        };
        let mut legacy = serde_json::to_value(&record).unwrap();
        legacy["retry_not_before_ms"] = serde_json::json!(30);
        let loaded: RecoveryRecord = serde_json::from_value(legacy).unwrap();
        assert_eq!(loaded.run_id, "run");
        assert_eq!(loaded.next_retry_at_ms, Some(10));
        assert!(serde_json::to_value(&loaded)
            .unwrap()
            .get("retry_not_before_ms")
            .is_none());
    }

    #[test]
    fn manual_batch_counts_only_new_provider_sends() {
        let policy = RecoveryPolicy {
            max_retries: 1,
            ..Default::default()
        };
        let budget = RecoveryBudget::new_manual(policy);
        assert_eq!(budget.reserve_send(), Ok(1));
        assert_eq!(budget.retries_used(), 1);
        assert_eq!(
            budget.reserve_send(),
            Err("Recovery retries exhausted".into())
        );
    }

    #[test]
    fn cancelled_budget_refuses_provider_send_without_consuming_slot() {
        let budget = RecoveryBudget::new(RecoveryPolicy::default());
        assert_eq!(budget.reserve_send(), Ok(0));
        budget.start_recovery();
        budget.cancel();
        assert_eq!(budget.reserve_send(), Err("Recovery cancelled".into()));
        assert_eq!(budget.sends_used(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn deadline_observations_do_not_wait_for_held_gate() {
        let policy = RecoveryPolicy::default();
        let timeout = Duration::from_millis(policy.total_timeout_ms);
        let unset = RecoveryBudget::new(policy.clone());
        let started = RecoveryBudget::new_manual(policy);

        let result = std::thread::scope(|scope| {
            let _unset_gate = unset.deadline_gate.lock().unwrap();
            let _started_gate = started.deadline_gate.lock().unwrap();
            let runtime = tokio::runtime::Handle::current();
            let (send, receive) = std::sync::mpsc::channel();
            let (unset, started) = (&unset, &started);
            scope.spawn(move || {
                let _runtime = runtime.enter();
                let _ = send.send((
                    unset.deadline_remaining(),
                    unset.check(),
                    started.deadline_remaining(),
                    started.check(),
                ));
            });
            receive.recv_timeout(Duration::from_secs(10))
        });
        assert_eq!(
            result.expect("deadline observation waited for the gate"),
            (Duration::MAX, Ok(()), timeout, Ok(()))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn start_recovery_keeps_the_first_deadline() {
        let budget = RecoveryBudget::new(RecoveryPolicy::default());
        let timeout = Duration::from_millis(budget.policy().total_timeout_ms);
        tokio::time::advance(timeout).await;
        assert_eq!(budget.deadline_remaining(), Duration::MAX);

        budget.start_recovery();
        assert_eq!(budget.deadline_remaining(), timeout);
        tokio::time::advance(timeout / 2).await;
        budget.start_recovery();
        assert_eq!(budget.deadline_remaining(), timeout - timeout / 2);

        tokio::time::advance(timeout - timeout / 2).await;
        budget.start_recovery();
        assert_eq!(budget.deadline_remaining(), Duration::ZERO);
        assert_eq!(budget.check(), Err("Recovery deadline exhausted".into()));
    }

    #[test]
    fn try_reserve_send_refuses_held_deadline_without_charge() {
        let budget = RecoveryBudget::new(RecoveryPolicy::default());
        let result = std::thread::scope(|scope| {
            let gate = budget.deadline_gate.lock().unwrap();
            let (send, receive) = std::sync::mpsc::channel();
            let budget = &budget;
            scope.spawn(move || {
                let _ = send.send(budget.try_reserve_send());
            });
            let result = receive.recv_timeout(Duration::from_secs(10));
            assert_eq!(budget.sends_used(), 0);
            drop(gate);
            result
        });
        assert_eq!(
            result.expect("reservation waited for the deadline gate"),
            Err("Recovery deadline busy".into())
        );
        assert_eq!(budget.retries_used(), 0);
        assert_eq!(budget.try_reserve_send(), Ok(0));
        assert_eq!(budget.sends_used(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn try_reserve_send_preserves_cancellation_deadline_and_exhaustion() {
        let budget = RecoveryBudget::new_manual(RecoveryPolicy::default());
        tokio::time::advance(Duration::from_millis(budget.policy().total_timeout_ms)).await;
        assert_eq!(
            budget.try_reserve_send(),
            Err("Recovery deadline exhausted".into())
        );
        budget.cancel();
        assert_eq!(budget.try_reserve_send(), Err("Recovery cancelled".into()));
        assert_eq!(budget.sends_used(), 1);
        assert_eq!(budget.retries_used(), 0);

        let exhausted = RecoveryBudget::new(RecoveryPolicy {
            max_retries: 0,
            ..Default::default()
        });
        assert_eq!(exhausted.reserve_send(), Ok(0));
        assert_eq!(
            exhausted.try_reserve_send(),
            Err("Recovery retries exhausted".into())
        );
        assert_eq!(exhausted.sends_used(), 1);
        assert_eq!(exhausted.retries_used(), 0);
    }

    #[test]
    fn try_reserve_send_charges_one_manual_retry() {
        let budget = RecoveryBudget::new_manual(RecoveryPolicy {
            max_retries: 1,
            ..Default::default()
        });
        assert_eq!(budget.try_reserve_send(), Ok(1));
        assert_eq!(budget.sends_used(), 2);
        assert_eq!(budget.retries_used(), 1);
        assert_eq!(
            budget.try_reserve_send(),
            Err("Recovery retries exhausted".into())
        );
        assert_eq!(budget.sends_used(), 2);
    }
}
