//! Raw CDP commands bypass the typed emulation bookkeeping, so reconnect cannot know what they
//! did to a tab's emulation. Chrome-tool device tabs are therefore reattached only while no
//! raw command other than an explicit read-only query has ever been dispatched by any runtime
//! in this engine process.
//!
//! Conservative by design: after one such command, chrome-tool device tabs are not reattached
//! on reconnect until the engine restarts. The poison is process-wide and sticky because a raw
//! command can reach any browser this process talks to, under any endpoint spelling, and its
//! effect cannot be bounded in time. Before per-tab device replay existed, every reconnect with
//! a device tab was refused, so this is more permissive only while raw CDP was never used.
//!
//! [`shared`] and [`exclusive`] order raw commands against device replay: a raw command holds
//! a shared guard from poisoning until its outcome is settled (sent and answered, refused
//! before sending, or timed out), and reconnect holds the exclusive guard from its device
//! eligibility check through the replay and verification it reports, so no raw command is in
//! flight or starts inside that window. Admission is bounded by the command's deadline; a
//! settled outcome can land marginally after it (see `CdpSession::send_before`), so the
//! shared guard can outlast the deadline by that margin.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Protocol getters and capability queries: they read state and cannot change any tab's
/// emulation. Every other raw method, including target-message forwarding, poisons.
const READ_ONLY_METHODS: &[&str] = &[
    "Browser.getVersion",
    "Emulation.canEmulate",
    "Emulation.getOverriddenSensorInformation",
    "Page.getFrameTree",
    "Page.getLayoutMetrics",
    "Page.getNavigationHistory",
    "Target.getBrowserContexts",
    "Target.getTargetInfo",
    "Target.getTargets",
];

pub fn is_read_only(method: &str) -> bool {
    READ_ONLY_METHODS.contains(&method)
}

static POISONED: AtomicBool = AtomicBool::new(false);

/// Call under a [`shared`] guard before dispatching a raw command; it may fail after delivery.
pub fn note(method: &str) {
    if !is_read_only(method) {
        POISONED.store(true, Ordering::SeqCst);
    }
}

/// A non-read-only raw command was dispatched by some runtime of this process.
pub fn poisoned() -> bool {
    POISONED.load(Ordering::SeqCst)
}

/// A raw command never runs longer than this, even inside a longer batch deadline: the
/// transport's own per-command limit.
pub const RAW_COMMAND_BUDGET: Duration = Duration::from_secs(30);

/// The one deadline of a raw command, from gate admission through connection and send:
/// the inherited request deadline, capped at [`RAW_COMMAND_BUDGET`] from now.
pub fn command_deadline(inherited: Option<Instant>) -> Instant {
    let own = Instant::now() + RAW_COMMAND_BUDGET;
    inherited.map_or(own, |inherited| inherited.min(own))
}

struct GateState {
    shared: usize,
    exclusive: bool,
    exclusive_waiting: usize,
    /// Raw commands blocked at the gate; only tests observe it.
    #[cfg(any(test, feature = "test-support"))]
    shared_waiting: usize,
}

static GATE: Mutex<GateState> = Mutex::new(GateState {
    shared: 0,
    exclusive: false,
    exclusive_waiting: 0,
    #[cfg(any(test, feature = "test-support"))]
    shared_waiting: 0,
});
static GATE_CHANGED: Condvar = Condvar::new();

fn gate() -> MutexGuard<'static, GateState> {
    GATE.lock().unwrap_or_else(|error| error.into_inner())
}

/// Waits on the gate condition until `deadline`. `Err` once the deadline has passed, even
/// when the gate is free by the time this waiter runs again.
fn wait_until(
    mut state: MutexGuard<'static, GateState>,
    deadline: Instant,
    blocked: impl Fn(&GateState) -> bool,
) -> Result<MutexGuard<'static, GateState>, MutexGuard<'static, GateState>> {
    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err(state);
        }
        if !blocked(&state) {
            return Ok(state);
        }
        state = GATE_CHANGED
            .wait_timeout(state, deadline - now)
            .unwrap_or_else(|error| error.into_inner())
            .0;
    }
}

pub struct SharedGuard(());

impl Drop for SharedGuard {
    fn drop(&mut self) {
        gate().shared -= 1;
        GATE_CHANGED.notify_all();
    }
}

pub struct ExclusiveGuard(());

impl Drop for ExclusiveGuard {
    fn drop(&mut self) {
        gate().exclusive = false;
        GATE_CHANGED.notify_all();
    }
}

/// Held by a raw command from [`note`] until it completes. A waiting reconnect goes first.
pub fn shared(deadline: Instant) -> Result<SharedGuard, String> {
    let state = gate();
    #[cfg(any(test, feature = "test-support"))]
    let state = {
        let mut state = state;
        state.shared_waiting += 1;
        GATE_CHANGED.notify_all();
        state
    };
    let blocked = |state: &GateState| state.exclusive || state.exclusive_waiting > 0;
    let admitted = wait_until(state, deadline, blocked);
    #[cfg(any(test, feature = "test-support"))]
    let admitted = admitted
        .map(|mut state| {
            state.shared_waiting -= 1;
            state
        })
        .map_err(|mut state| {
            state.shared_waiting -= 1;
            state
        });
    match admitted {
        Ok(mut state) => {
            state.shared += 1;
            Ok(SharedGuard(()))
        }
        Err(state) => {
            let reason = if blocked(&state) {
                "a browser reconnect held the raw CDP gate until its deadline"
            } else {
                "its deadline passed before it was admitted"
            };
            drop(state);
            GATE_CHANGED.notify_all();
            Err(format!("Raw CDP command not sent: {reason}"))
        }
    }
}

/// Held by reconnect from its device eligibility check through replay and verification.
pub fn exclusive(deadline: Instant) -> Result<ExclusiveGuard, String> {
    let mut state = gate();
    state.exclusive_waiting += 1;
    #[cfg(any(test, feature = "test-support"))]
    GATE_CHANGED.notify_all();
    let blocked = |state: &GateState| state.exclusive || state.shared > 0;
    match wait_until(state, deadline, blocked) {
        Ok(mut state) => {
            state.exclusive_waiting -= 1;
            state.exclusive = true;
            Ok(ExclusiveGuard(()))
        }
        Err(mut state) => {
            state.exclusive_waiting -= 1;
            let reason = if blocked(&state) {
                "raw CDP commands stayed in flight until the reconnect deadline"
            } else {
                "the reconnect deadline passed before the raw CDP gate was taken"
            };
            drop(state);
            GATE_CHANGED.notify_all();
            Err(reason.to_string())
        }
    }
}

/// Test-only controls. Production never clears the poison.
#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use std::sync::{Arc, Condvar, Mutex, MutexGuard};
    use std::time::{Duration, Instant};

    static SERIAL: Mutex<()> = Mutex::new(());

    /// Serializes tests that set or depend on the process-wide poison and clears it on entry
    /// and on exit.
    pub struct PoisonScope {
        _serial: MutexGuard<'static, ()>,
    }

    impl Drop for PoisonScope {
        fn drop(&mut self) {
            super::POISONED.store(false, std::sync::atomic::Ordering::SeqCst);
            RAW_SEND
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take();
            RECONNECT
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take();
        }
    }

    pub fn poison_scope() -> PoisonScope {
        let serial = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
        super::POISONED.store(false, std::sync::atomic::Ordering::SeqCst);
        PoisonScope {
            _serial: serial,
        }
    }

    /// A stop point the code under test reaches once and leaves on [`Hold::release`], or by
    /// itself after [`HOLD_LIMIT`] so a failing test can never hang its scoped threads.
    #[derive(Default)]
    pub struct Hold {
        state: Mutex<(bool, bool)>,
        changed: Condvar,
    }

    pub const HOLD_LIMIT: Duration = Duration::from_secs(30);

    impl Hold {
        fn pass(&self) {
            let deadline = Instant::now() + HOLD_LIMIT;
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            state.0 = true;
            self.changed.notify_all();
            while !state.1 {
                let now = Instant::now();
                if now >= deadline {
                    return;
                }
                state = self
                    .changed
                    .wait_timeout(state, deadline - now)
                    .unwrap_or_else(|error| error.into_inner())
                    .0;
            }
        }

        /// Whether the stop point was reached within `timeout`.
        pub fn reached(&self, timeout: Duration) -> bool {
            let deadline = Instant::now() + timeout;
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            while !state.0 {
                let now = Instant::now();
                if now >= deadline {
                    return false;
                }
                state = self
                    .changed
                    .wait_timeout(state, deadline - now)
                    .unwrap_or_else(|error| error.into_inner())
                    .0;
            }
            true
        }

        pub fn release(&self) {
            self.state
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .1 = true;
            self.changed.notify_all();
        }
    }

    /// Releases its hold when dropped, also while a failing assertion unwinds.
    pub struct ReleaseOnDrop(pub Arc<Hold>);

    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            self.0.release();
        }
    }

    /// Waits until at least `shared` raw commands and `exclusive` reconnects are blocked at
    /// the gate, proving contention rather than inferring it from elapsed time.
    pub fn until_waiting(shared: usize, exclusive: usize, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = super::gate();
        while state.shared_waiting < shared || state.exclusive_waiting < exclusive {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            state = super::GATE_CHANGED
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(|error| error.into_inner())
                .0;
        }
        true
    }

    static RAW_SEND: Mutex<Option<Arc<Hold>>> = Mutex::new(None);
    static RECONNECT: Mutex<Option<Arc<Hold>>> = Mutex::new(None);

    /// The next raw command stops after it took the shared guard and poisoned, before sending.
    pub fn hold_next_raw_send() -> Arc<Hold> {
        let hold = Arc::new(Hold::default());
        *RAW_SEND.lock().unwrap() = Some(hold.clone());
        hold
    }

    /// The next reconnect with device tabs stops right after it took the exclusive guard.
    pub fn hold_next_reconnect() -> Arc<Hold> {
        let hold = Arc::new(Hold::default());
        *RECONNECT.lock().unwrap() = Some(hold.clone());
        hold
    }

    pub(crate) fn at_raw_send() {
        let hold = RAW_SEND.lock().unwrap().take();
        if let Some(hold) = hold {
            hold.pass();
        }
    }

    pub(crate) fn at_reconnect() {
        let hold = RECONNECT.lock().unwrap().take();
        if let Some(hold) = hold {
            hold.pass();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn only_listed_read_only_queries_leave_the_process_unpoisoned() {
        let _scope = test_support::poison_scope();
        for method in READ_ONLY_METHODS {
            note(method);
        }
        assert!(!poisoned());
        note("Network.setUserAgentOverride");
        assert!(poisoned());
        note("Emulation.canEmulate");
        assert!(poisoned(), "the poison is sticky");
    }

    #[test]
    fn target_forwarding_and_browser_level_commands_poison() {
        for method in [
            "Target.sendMessageToTarget",
            "Target.attachToTarget",
            "Storage.clearDataForOrigin",
        ] {
            let _scope = test_support::poison_scope();
            note(method);
            assert!(poisoned(), "{method}");
        }
    }

    #[test]
    fn the_exclusive_guard_waits_for_shared_guards_and_blocks_new_ones() {
        let _scope = test_support::poison_scope();
        let soon = || Instant::now() + Duration::from_millis(50);
        let later = || Instant::now() + Duration::from_secs(5);
        let raw = shared(later()).unwrap();
        assert!(exclusive(soon()).is_err(), "a raw command is in flight");
        assert!(
            shared(later()).is_ok(),
            "raw commands do not exclude each other"
        );
        drop(raw);
        let replay = exclusive(later()).unwrap();
        assert!(
            shared(soon()).is_err(),
            "no raw command starts during replay"
        );
        drop(replay);
        assert!(shared(later()).is_ok());
    }

    #[test]
    fn an_expired_deadline_is_refused_even_when_the_gate_is_free() {
        let _scope = test_support::poison_scope();
        assert!(shared(Instant::now()).is_err());
        assert!(exclusive(Instant::now()).is_err());
        assert!(shared(Instant::now() + Duration::from_secs(5)).is_ok());
    }

    #[test]
    fn a_raw_command_deadline_never_exceeds_its_budget() {
        let far = Instant::now() + Duration::from_secs(300);
        let capped = command_deadline(Some(far));
        assert!(capped <= Instant::now() + RAW_COMMAND_BUDGET);
        assert!(command_deadline(None) <= Instant::now() + RAW_COMMAND_BUDGET);
        let near = Instant::now() + Duration::from_secs(1);
        assert_eq!(command_deadline(Some(near)), near);
    }
}
