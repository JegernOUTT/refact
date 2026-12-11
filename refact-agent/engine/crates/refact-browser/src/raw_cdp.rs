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
//! a shared guard from poisoning through its completion, and reconnect holds the exclusive
//! guard from its device eligibility check through the replay and verification it reports, so
//! no raw command is in flight or starts inside that window. Both waits are bounded.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Instant;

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

#[derive(Default)]
struct GateState {
    shared: usize,
    exclusive: bool,
    exclusive_waiting: usize,
}

static GATE: Mutex<GateState> = Mutex::new(GateState {
    shared: 0,
    exclusive: false,
    exclusive_waiting: 0,
});
static GATE_CHANGED: Condvar = Condvar::new();

fn gate() -> MutexGuard<'static, GateState> {
    GATE.lock().unwrap_or_else(|error| error.into_inner())
}

/// Waits on the gate condition until `deadline`; `Err` on timeout.
fn wait_until(
    mut state: MutexGuard<'static, GateState>,
    deadline: Instant,
    blocked: impl Fn(&GateState) -> bool,
) -> Result<MutexGuard<'static, GateState>, MutexGuard<'static, GateState>> {
    while blocked(&state) {
        let now = Instant::now();
        if now >= deadline {
            return Err(state);
        }
        state = GATE_CHANGED
            .wait_timeout(state, deadline - now)
            .unwrap_or_else(|error| error.into_inner())
            .0;
    }
    Ok(state)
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
    let mut state = wait_until(gate(), deadline, |state| {
        state.exclusive || state.exclusive_waiting > 0
    })
    .map_err(|_| {
        "Raw CDP command not sent: a browser reconnect held the raw CDP gate past the deadline"
            .to_string()
    })?;
    state.shared += 1;
    Ok(SharedGuard(()))
}

/// Held by reconnect from its device eligibility check through replay and verification.
pub fn exclusive(deadline: Instant) -> Result<ExclusiveGuard, String> {
    let mut state = gate();
    state.exclusive_waiting += 1;
    match wait_until(state, deadline, |state| state.exclusive || state.shared > 0) {
        Ok(mut state) => {
            state.exclusive_waiting -= 1;
            state.exclusive = true;
            Ok(ExclusiveGuard(()))
        }
        Err(mut state) => {
            state.exclusive_waiting -= 1;
            drop(state);
            GATE_CHANGED.notify_all();
            Err("raw CDP commands stayed in flight past the reconnect deadline".to_string())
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

    /// A one-shot stop point: the code under test reaches it and waits for [`Hold::release`].
    #[derive(Default)]
    pub struct Hold {
        state: Mutex<(bool, bool)>,
        changed: Condvar,
    }

    impl Hold {
        fn pass(&self) {
            let mut state = self.state.lock().unwrap();
            state.0 = true;
            self.changed.notify_all();
            while !state.1 {
                state = self.changed.wait(state).unwrap();
            }
        }

        /// Whether the stop point was reached within `timeout`.
        pub fn reached(&self, timeout: Duration) -> bool {
            let deadline = Instant::now() + timeout;
            let mut state = self.state.lock().unwrap();
            while !state.0 {
                let now = Instant::now();
                if now >= deadline {
                    return false;
                }
                state = self.changed.wait_timeout(state, deadline - now).unwrap().0;
            }
            true
        }

        pub fn release(&self) {
            self.state.lock().unwrap().1 = true;
            self.changed.notify_all();
        }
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
}
