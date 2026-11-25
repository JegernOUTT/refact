use super::*;
use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::AtomicBool;
use std::sync::Weak;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

const ADOPTION_BUDGET: Duration = Duration::from_secs(5);
const RETRY_DELAY: Duration = Duration::from_secs(10);
const MAX_FAILURES: u8 = 3;
const IDLE_CHECK: Duration = Duration::from_secs(1);
const ADOPTION_SETTLE: Duration = Duration::from_millis(250);
const REGISTRATION_BUDGET: Duration = Duration::from_secs(10);

type Failures = HashMap<String, (u8, Instant)>;

pub(super) fn unadopted_tabs(rt: &BrowserRuntime) -> BTreeSet<String> {
    if rt.recovery_fence.is_some() {
        return BTreeSet::new();
    }
    rt.known_tab_ids()
        .into_iter()
        .filter(|id| !rt.adopted_tab_target_ids.contains(id))
        .collect()
}

fn eligible_targets(
    mut targets: BTreeSet<String>,
    failures: &mut Failures,
    now: Instant,
) -> BTreeSet<String> {
    failures.retain(|target, _| targets.contains(target));
    targets.retain(|target| {
        failures
            .get(target)
            .is_none_or(|(count, retry_at)| *count < MAX_FAILURES && now >= *retry_at)
    });
    targets
}

fn may_adopt(
    shutdown: bool,
    current: bool,
    same_generation: bool,
    same_epoch: bool,
    same_owner: bool,
) -> bool {
    !shutdown && current && same_generation && same_epoch && same_owner
}

pub(super) fn schedule(
    _scope: &ProjectBrowserScope,
    _runtime: &RuntimeArc,
    capture: &StatusCapture,
    targets: BTreeSet<String>,
    shutdown: Arc<AtomicBool>,
) {
    if !targets.is_empty() && !shutdown.load(Ordering::Acquire) {
        if let (Some(hub), Some(wake)) = (
            capture.ownership.shell_events(),
            capture.ownership.shell_adoption_wake(),
        ) {
            hub.request_adoption(targets);
            wake.notify_one();
        }
    }
}

pub(crate) fn start(
    runtime: Weak<AMutex<BrowserRuntime>>,
    generation: Weak<refact_browser::RuntimeOwnership>,
    owner: String,
    shutdown: Arc<AtomicBool>,
    wake: Arc<Notify>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut epoch = u64::MAX;
        let mut failures = Failures::new();
        let mut registration = HashMap::new();
        let mut retry = None;
        loop {
            tokio::select! {
                _ = wake.notified() => {},
                _ = tokio::time::sleep(retry.unwrap_or(IDLE_CHECK).min(IDLE_CHECK)) => {},
            }
            if shutdown.load(Ordering::Acquire) {
                break;
            }
            let Some(ownership) = generation
                .upgrade()
                .filter(|owner| owner.is_current_generation())
            else {
                break;
            };
            let Some(hub) = ownership.shell_events() else {
                break;
            };
            if epoch != ownership.connection_epoch() {
                epoch = ownership.connection_epoch();
                failures.clear();
                registration.clear();
            }
            retry = None;
            if ownership.attached_chat_id().as_deref() != Some(owner.as_str()) {
                continue;
            }

            let closing = refact_browser::shell::tab_state::pending_user_close_ids(&ownership);
            let mut candidates = hub.adoption_candidates();
            candidates.retain(|id| !closing.contains(id));
            registration.retain(|id, _| candidates.contains(id));
            let targets = eligible_targets(candidates, &mut failures, Instant::now());
            if targets.is_empty() {
                retry = retry_delay(&failures, Instant::now());
                continue;
            }
            let Some(runtime) = runtime.upgrade() else {
                break;
            };
            let Ok(mut rt) = runtime.try_lock_owned() else {
                retry = Some(ADOPTION_SETTLE);
                continue;
            };
            if !may_adopt(
                shutdown.load(Ordering::Acquire),
                rt.ownership.is_current_generation(),
                Arc::ptr_eq(&ownership, &rt.ownership),
                rt.ownership.connection_epoch() == epoch,
                rt.attached_chat_id().as_deref() == Some(owner.as_str()),
            ) {
                continue;
            }
            if rt.recovery_fence.is_some() {
                continue;
            }
            let pending = hub.adoption_candidates();
            let closing = refact_browser::shell::tab_state::pending_user_close_ids(&ownership);
            let candidates: BTreeSet<_> = targets
                .intersection(&pending)
                .filter(|id| !closing.contains(id))
                .cloned()
                .collect();
            let registered = unadopted_tabs(&rt);
            let eligible: BTreeSet<_> = candidates.intersection(&registered).cloned().collect();
            let registration_pending = poll_registration(
                &candidates,
                &eligible,
                &mut registration,
                &mut failures,
                Instant::now(),
            );
            if !eligible.is_empty() {
                let shut = shutdown.clone();
                let requested = eligible.clone();
                let attempt = tokio::task::spawn_blocking(move || {
                    refact_browser::adopt_selected_tabs(
                        &mut rt,
                        &eligible,
                        Instant::now() + ADOPTION_BUDGET,
                        &shut,
                    )
                });
                let retry_at = Instant::now() + RETRY_DELAY;
                match attempt.await {
                    Ok(attempted) => {
                        for (target, success) in attempted {
                            if success {
                                failures.remove(&target);
                            } else {
                                record_failure(&mut failures, target, retry_at);
                            }
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error, "Project browser background adoption task failed");
                        for target in requested {
                            record_failure(&mut failures, target, retry_at);
                        }
                    }
                }
            } else {
                drop(rt);
            }
            retry = retry_delay(&failures, Instant::now());
            if registration_pending {
                retry = Some(retry.map_or(ADOPTION_SETTLE, |delay| delay.min(ADOPTION_SETTLE)));
            }
        }
    })
}

fn poll_registration(
    candidates: &BTreeSet<String>,
    registered: &BTreeSet<String>,
    registration: &mut HashMap<String, Instant>,
    failures: &mut Failures,
    now: Instant,
) -> bool {
    for target in registered {
        registration.remove(target);
    }
    let mut pending = false;
    for target in candidates.difference(registered) {
        let deadline = registration
            .entry(target.clone())
            .or_insert(now + REGISTRATION_BUDGET);
        if now < *deadline {
            pending = true;
        } else {
            record_failure(failures, target.clone(), now + RETRY_DELAY);
        }
    }
    pending
}

fn record_failure(failures: &mut Failures, target: String, retry_at: Instant) {
    let (count, deadline) = failures.entry(target).or_insert((0, retry_at));
    *count = count.saturating_add(1);
    *deadline = retry_at;
}

fn retry_delay(failures: &Failures, now: Instant) -> Option<Duration> {
    failures
        .values()
        .filter(|(count, _)| *count < MAX_FAILURES)
        .map(|(_, at)| at.saturating_duration_since(now))
        .min()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_delay_uses_its_own_ten_second_budget_before_setup_strikes() {
        let now = Instant::now();
        let tab = BTreeSet::from(["popup".to_owned()]);
        let none = BTreeSet::new();
        let mut registration = HashMap::new();
        let mut failures = Failures::new();
        for step in 0..40 {
            assert!(poll_registration(
                &tab,
                &none,
                &mut registration,
                &mut failures,
                now + ADOPTION_SETTLE * step
            ));
            assert!(failures.is_empty());
        }
        assert!(
            poll_registration(
                &tab,
                &tab,
                &mut registration,
                &mut failures,
                now + Duration::from_secs(10)
            ) == false
        );
        assert!(registration.is_empty());
        assert_eq!(
            eligible_targets(tab.clone(), &mut failures, now + Duration::from_secs(10)),
            tab
        );
        assert!(poll_registration(
            &tab,
            &none,
            &mut registration,
            &mut failures,
            now
        ));
        assert!(!poll_registration(
            &tab,
            &none,
            &mut registration,
            &mut failures,
            now + Duration::from_secs(10)
        ));
        assert_eq!(failures.get("popup").map(|(count, _)| *count), Some(1));
    }

    #[test]
    fn adoption_requires_a_live_engine_and_matching_runtime_identity() {
        assert!(may_adopt(false, true, true, true, true));
        assert!(!may_adopt(true, true, true, true, true));
        assert!(!may_adopt(false, false, true, true, true));
        assert!(!may_adopt(false, true, false, true, true));
        assert!(!may_adopt(false, true, true, false, true));
        assert!(!may_adopt(false, true, true, true, false));
    }

    #[test]
    fn retries_wait_ten_seconds_and_exhausted_targets_do_not_block_new_popups() {
        let now = Instant::now();
        let mut failures = HashMap::from([
            ("cooling".to_string(), (1, now + RETRY_DELAY)),
            ("exhausted".to_string(), (MAX_FAILURES, now)),
            ("closed".to_string(), (MAX_FAILURES, now)),
        ]);
        let targets: BTreeSet<String> = ["cooling", "exhausted", "new"]
            .into_iter()
            .map(str::to_string)
            .collect();
        assert_eq!(
            eligible_targets(
                targets.clone(),
                &mut failures,
                now + RETRY_DELAY - Duration::from_millis(1)
            ),
            BTreeSet::from(["new".into()])
        );
        assert_eq!(
            eligible_targets(targets, &mut failures, now + RETRY_DELAY),
            BTreeSet::from(["cooling".into(), "new".into()])
        );
        assert!(!failures.contains_key("closed"));
    }
}
