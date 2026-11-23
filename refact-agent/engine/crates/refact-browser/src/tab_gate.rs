//! Per-tab dispatch gate. One holder at a time may change what a tab shows: a Browser-view
//! frame (pane size, screenshot and metrics as one unit), a pane resize, a Browser-view input
//! gesture, or a tool action that injects input, writes emulation or starts a navigation.
//! Lock order: a gate is always acquired before the runtime mutex, never while holding it.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::task::Poll;
use std::time::{Duration, Instant, SystemTime};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateUse {
    Frame,
    Resize,
    Input,
    Navigate,
    Tool,
}

/// What the Browser view last made the tab show; only the gate holder changes it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TabView {
    pub applied_pane: Option<crate::PaneMetrics>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum EffectiveEmulation {
    #[default]
    Unknown,
    Pane(crate::PaneMetrics),
    ToolContext {
        dpr: f64,
    },
    ToolTabDevice {
        dpr: f64,
    },
}

impl EffectiveEmulation {
    pub(crate) fn dpr(self) -> Option<f64> {
        match self {
            Self::Unknown => None,
            Self::Pane(pane) => pane.device_scale_factor,
            Self::ToolContext {
                dpr,
            }
            | Self::ToolTabDevice {
                dpr,
            } => (dpr.is_finite() && dpr > 0.0).then_some(dpr),
        }
    }
}

#[derive(Default)]
struct GateState {
    holder: Option<GateUse>,
    view: TabView,
    mouse: crate::MouseState,
    spatial_revision: u64,
    spatial_since: Option<SystemTime>,
    published_revision: u64,
    mapping_until: Option<Instant>,
    spatial_write: bool,
    emulation: EffectiveEmulation,
}

const INPUT_ACK_TIMEOUT: Duration = Duration::from_secs(3);
const INPUT_CAPACITY: usize = 64;
const INPUT_LOW_WATER: usize = 16;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InputState {
    #[default]
    Ready,
    Stalled,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InputReason {
    AckTimeout,
    Backlog,
    ConnectionLost,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct InputHealth {
    pub state: InputState,
    pub reason: Option<InputReason>,
    pub pending_events: u32,
    pub oldest_pending_ms: Option<u64>,
    pub revision: u64,
    pub connection_epoch: u64,
    pub last_error: Option<InputError>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct InputError {
    code: &'static str,
    detail: &'static str,
}

const INPUT_UNCONFIRMED: InputError = InputError {
    code: "input_unconfirmed",
    detail: "Chrome did not confirm earlier browser input; it may have been partly applied.",
};

pub enum InputAcknowledgment {
    Confirmed,
    Rejected,
    ConnectionLost,
}

pub type InputReply = Box<dyn FnMut() -> Poll<InputAcknowledgment> + Send>;

struct PendingInput {
    seq: u64,
    kind: &'static str,
    sent_at: Instant,
    reply: InputReply,
}

#[derive(Default)]
struct ProjectInputLedger {
    pending: VecDeque<PendingInput>,
    closed: bool,
    connection_lost: bool,
    backlog: bool,
    reason: Option<InputReason>,
    last_error: Option<InputError>,
    next_seq: u64,
    error_seq: u64,
    revision: u64,
}

impl ProjectInputLedger {
    fn set_reason(&mut self, reason: Option<InputReason>) {
        if self.reason != reason {
            self.revision += 1;
            self.reason = reason;
        }
    }

    fn mark_unconfirmed(&mut self) {
        self.error_seq = self.next_seq;
        if self.last_error != Some(INPUT_UNCONFIRMED) {
            self.revision += 1;
            self.last_error = Some(INPUT_UNCONFIRMED);
        }
    }

    fn drain(&mut self, now: Instant, connected: bool) {
        let mut rejected = false;
        let mut confirmed_after_error = false;
        if !self.closed && !self.connection_lost {
            self.pending.retain_mut(|pending| match (pending.reply)() {
                Poll::Pending => true,
                Poll::Ready(InputAcknowledgment::Confirmed) => {
                    confirmed_after_error |= pending.seq >= self.error_seq;
                    false
                }
                Poll::Ready(InputAcknowledgment::Rejected) => {
                    tracing::warn!(
                        event = pending.kind,
                        "Project Browser input was not confirmed"
                    );
                    rejected = true;
                    false
                }
                Poll::Ready(InputAcknowledgment::ConnectionLost) => {
                    self.connection_lost = true;
                    rejected = true;
                    false
                }
            });
        }
        self.connection_lost |= !connected;
        if self.closed || self.connection_lost {
            rejected |= !self.pending.is_empty();
            self.pending.clear();
        }
        if rejected {
            self.mark_unconfirmed();
        } else if confirmed_after_error
            && !self.connection_lost
            && !self.closed
            && self.last_error.take().is_some()
        {
            self.revision += 1;
        }
        let expired = self
            .oldest_age(now)
            .is_some_and(|age| age >= INPUT_ACK_TIMEOUT);
        if self.pending.len() <= INPUT_LOW_WATER && !expired {
            self.backlog = false;
        }
        self.set_reason(if self.closed || self.connection_lost {
            Some(InputReason::ConnectionLost)
        } else if expired {
            Some(InputReason::AckTimeout)
        } else if self.backlog {
            Some(InputReason::Backlog)
        } else {
            None
        });
    }

    fn oldest_age(&self, now: Instant) -> Option<Duration> {
        self.pending
            .front()
            .map(|event| now.saturating_duration_since(event.sent_at))
    }

    fn health(&self, now: Instant, connection_epoch: u64) -> InputHealth {
        InputHealth {
            state: match self.reason {
                None => InputState::Ready,
                Some(InputReason::ConnectionLost) => InputState::Unavailable,
                Some(_) => InputState::Stalled,
            },
            reason: self.reason,
            pending_events: self.pending.len() as u32,
            oldest_pending_ms: self.oldest_age(now).map(|age| age.as_millis() as u64),
            revision: self.revision,
            connection_epoch,
            last_error: self.last_error,
        }
    }
}

#[derive(Default)]
pub struct TabGate {
    state: Mutex<GateState>,
    input: Mutex<ProjectInputLedger>,
    released: Condvar,
    retired: std::sync::atomic::AtomicBool,
    waiters: std::sync::atomic::AtomicUsize,
    auxiliary: Arc<std::sync::atomic::AtomicBool>,
    title_probe: Arc<std::sync::atomic::AtomicBool>,
    title_probe_after: Mutex<Option<Instant>>,
}

pub struct TabGateGuard {
    gate: Arc<TabGate>,
}

pub struct PaneWrite<'a>(&'a TabGateGuard);

static NEXT_SPATIAL_REVISION: AtomicU64 = AtomicU64::new(1);

impl GateState {
    fn invalidate_spatial(&mut self) {
        self.spatial_revision = NEXT_SPATIAL_REVISION.fetch_add(1, Ordering::Relaxed);
        self.spatial_since = Some(SystemTime::now());
        self.published_revision = 0;
        self.mapping_until = None;
    }

    fn begin_spatial_write(&mut self) {
        debug_assert!(!self.spatial_write);
        self.spatial_write = true;
        self.invalidate_spatial();
    }

    fn finish_spatial_write(&mut self) {
        self.spatial_write = false;
        self.invalidate_spatial();
    }
}

impl TabGate {
    fn state(&self) -> MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Waits until `deadline` for the gate; a frame never queues behind another frame. The
    /// error names the use that held the gate.
    pub fn acquire(
        self: &Arc<Self>,
        user: GateUse,
        deadline: Instant,
    ) -> Result<TabGateGuard, GateUse> {
        let mut state = self.state();
        loop {
            match state.holder {
                None => {
                    state.holder = Some(user);
                    if matches!(user, GateUse::Tool | GateUse::Navigate) {
                        state.begin_spatial_write();
                    }
                    return Ok(TabGateGuard {
                        gate: self.clone(),
                    });
                }
                Some(GateUse::Frame) if user == GateUse::Frame => return Err(GateUse::Frame),
                Some(holder) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(holder);
                    }
                    self.waiters
                        .fetch_add(1, std::sync::atomic::Ordering::Release);
                    state = self
                        .released
                        .wait_timeout(state, deadline - now)
                        .unwrap_or_else(|error| error.into_inner())
                        .0;
                    self.waiters
                        .fetch_sub(1, std::sync::atomic::Ordering::Release);
                }
            }
        }
    }

    pub fn spatial_revision(&self) -> Option<u64> {
        let state = self.state();
        (!state.spatial_write && state.spatial_revision != 0).then_some(state.spatial_revision)
    }

    pub(crate) fn display_revision(&self) -> u64 {
        self.state().spatial_revision
    }

    pub(crate) fn effective_emulation(&self, revision: u64) -> EffectiveEmulation {
        let state = self.state();
        if state.spatial_write || state.spatial_revision != revision {
            EffectiveEmulation::Unknown
        } else {
            state.emulation
        }
    }

    pub(crate) fn invalidate_mapping(&self, revision: u64) -> Option<u64> {
        let mut state = self.state();
        if state.spatial_revision != revision {
            return None;
        }
        state.invalidate_spatial();
        Some(state.spatial_revision)
    }

    pub(crate) fn refresh_mapping(&self, revision: u64, until: Instant) -> bool {
        let mut state = self.state();
        let now = Instant::now();
        if state.spatial_write
            || state.spatial_revision != revision
            || until <= now
            || state.mapping_until.is_some_and(|previous| previous <= now)
        {
            return false;
        }
        state.mapping_until = Some(until);
        true
    }

    pub(crate) fn mapping_is_recent(&self, revision: u64, now: Instant) -> bool {
        let state = self.state();
        !state.spatial_write
            && state.spatial_revision == revision
            && state.mapping_until.is_some_and(|until| now < until)
    }

    pub(crate) fn try_schedule_title(
        &self,
        now: Instant,
        cooldown: Duration,
    ) -> Option<AuxiliaryPermit> {
        let mut after = self.title_probe_after.lock().unwrap();
        if after.is_some_and(|after| now < after) {
            return None;
        }
        let permit = AuxiliaryPermit::acquire(&self.title_probe)?;
        *after = Some(now + cooldown);
        Some(permit)
    }

    pub fn set_effective_emulation(&self, emulation: EffectiveEmulation) {
        let mut state = self.state();
        if state.emulation != emulation {
            state.emulation = emulation;
            state.invalidate_spatial();
        }
        if !matches!(emulation, EffectiveEmulation::Pane(_)) {
            state.view.applied_pane = None;
        }
    }

    pub(crate) fn try_auxiliary(&self) -> Option<AuxiliaryPermit> {
        AuxiliaryPermit::acquire(&self.auxiliary)
    }

    pub fn spatial_since(&self, revision: u64) -> Option<SystemTime> {
        let state = self.state();
        (!state.spatial_write && state.spatial_revision == revision)
            .then_some(state.spatial_since)
            .flatten()
    }

    pub fn publish_spatial(&self, revision: u64) -> bool {
        self.publish_spatial_inner(revision, false)
    }

    pub(crate) fn publish_recent_spatial(&self, revision: u64) -> bool {
        self.publish_spatial_inner(revision, true)
    }

    fn publish_spatial_inner(&self, revision: u64, require_recent: bool) -> bool {
        let mut state = self.state();
        if state.spatial_write
            || state.spatial_revision != revision
            || (require_recent
                && !state
                    .mapping_until
                    .is_some_and(|until| Instant::now() < until))
        {
            return false;
        }
        state.published_revision = revision;
        true
    }

    pub(crate) fn revoke_ambiguous_surface(&self, captured_at: Option<SystemTime>) {
        let mut state = self.state();
        if state.published_revision != 0 || state.mapping_until.is_some() {
            if !captured_at
                .zip(state.spatial_since)
                .is_some_and(|(at, since)| at < since)
            {
                state.invalidate_spatial();
            }
        }
    }

    pub(crate) fn admit_surface(
        &self,
        captured_at: Option<SystemTime>,
        baseline_revision: Option<u64>,
        changed: bool,
    ) -> Option<u64> {
        let mut state = self.state();
        let since = state.spatial_since?;
        let has_current_baseline = baseline_revision == Some(state.spatial_revision);
        match captured_at {
            Some(captured) if captured < since => None,
            Some(captured) => {
                if has_current_baseline && changed {
                    state.invalidate_spatial();
                    state.spatial_since = Some(captured);
                }
                Some(state.spatial_revision)
            }
            None if has_current_baseline && !changed => Some(state.spatial_revision),
            None => {
                if has_current_baseline {
                    state.invalidate_spatial();
                }
                None
            }
        }
    }

    pub fn invalidate_spatial(&self) {
        self.state().invalidate_spatial();
    }

    pub(crate) fn invalidate_spatial_at(&self, cutoff: SystemTime) {
        let mut state = self.state();
        let since = state.spatial_since;
        state.invalidate_spatial();
        state.spatial_since = Some(since.map_or(cutoff, |since| since.max(cutoff)));
    }

    pub(crate) fn retire(&self) {
        self.retired.store(true, Ordering::Release);
        let mut ledger = self.input_ledger();
        if !ledger.pending.is_empty() {
            ledger.mark_unconfirmed();
        }
        ledger.pending.clear();
        ledger.closed = true;
        ledger.set_reason(Some(InputReason::ConnectionLost));
    }

    fn input_ledger(&self) -> MutexGuard<'_, ProjectInputLedger> {
        self.input.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub fn input_health(&self, now: Instant, epoch: u64, connected: bool) -> InputHealth {
        let mut ledger = self.input_ledger();
        ledger.drain(now, connected);
        ledger.health(now, epoch)
    }

    #[doc(hidden)]
    pub fn waiting_dispatches(&self) -> usize {
        self.waiters.load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn holder(&self) -> Option<GateUse> {
        self.state().holder
    }
}

impl TabGateGuard {
    /// The exclusive input permit keeps other gestures from using the reserved budget.
    pub fn admit_input(
        &self,
        count: usize,
        now: Instant,
        epoch: u64,
        connected: bool,
    ) -> Result<(), InputHealth> {
        let mut ledger = self.gate.input_ledger();
        ledger.drain(now, connected);
        if ledger.reason.is_none() && ledger.pending.len() + count > INPUT_CAPACITY {
            ledger.backlog = true;
            ledger.set_reason(Some(InputReason::Backlog));
        }
        if ledger.reason.is_some() {
            return Err(ledger.health(now, epoch));
        }
        Ok(())
    }

    pub fn track_input(&self, kind: &'static str, sent_at: Instant, reply: InputReply) {
        let mut ledger = self.gate.input_ledger();
        if ledger.closed {
            return;
        }
        if ledger.connection_lost {
            ledger.mark_unconfirmed();
            return;
        }
        debug_assert!(ledger.pending.len() < INPUT_CAPACITY);
        let seq = ledger.next_seq;
        ledger.next_seq += 1;
        ledger.pending.push_back(PendingInput {
            seq,
            kind,
            sent_at,
            reply,
        });
    }

    pub fn mark_input_unconfirmed(&self) {
        let mut ledger = self.gate.input_ledger();
        if !ledger.closed {
            ledger.mark_unconfirmed();
        }
    }

    pub fn begin_pane_write(&self) -> PaneWrite<'_> {
        let mut state = self.gate.state();
        state.begin_spatial_write();
        state.emulation = EffectiveEmulation::Unknown;
        PaneWrite(self)
    }

    pub fn accepts_spatial(&self, revision: &str) -> bool {
        self.accepts_spatial_at(revision, Instant::now())
    }

    fn accepts_spatial_at(&self, revision: &str, now: Instant) -> bool {
        let state = self.gate.state();
        !state.spatial_write
            && state.published_revision != 0
            && state.published_revision == state.spatial_revision
            && state.mapping_until.is_none_or(|until| now < until)
            && state.published_revision.to_string() == revision
    }

    pub fn view(&self) -> TabView {
        self.gate.state().view.clone()
    }

    pub fn update_view(&self, update: impl FnOnce(&mut TabView)) {
        update(&mut self.gate.state().view);
    }
}

pub(crate) struct AuxiliaryPermit(Arc<std::sync::atomic::AtomicBool>);

impl AuxiliaryPermit {
    fn acquire(flag: &Arc<std::sync::atomic::AtomicBool>) -> Option<Self> {
        flag.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        Some(Self(flag.clone()))
    }
}

impl Drop for AuxiliaryPermit {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl PaneWrite<'_> {
    pub fn acknowledge(&self, size: crate::PaneMetrics) {
        self.0
            .gate
            .set_effective_emulation(EffectiveEmulation::Pane(size));
    }
}

impl Drop for PaneWrite<'_> {
    fn drop(&mut self) {
        self.0.gate.state().finish_spatial_write();
    }
}

impl Drop for TabGateGuard {
    fn drop(&mut self) {
        let mut state = self.gate.state();
        if state.spatial_write {
            state.finish_spatial_write();
        }
        state.holder = None;
        self.gate.released.notify_all();
    }
}

struct StepGate {
    target_id: String,
    gate: Arc<TabGate>,
    deadline: Instant,
    held: Option<TabGateGuard>,
    holds: usize,
}

thread_local! {
    static STEP_GATES: RefCell<Vec<StepGate>> = const { RefCell::new(Vec::new()) };
}

/// Makes the gates of the given tabs available to input and navigation dispatches on this
/// thread until the scope is dropped. Each gate is taken lazily by the first dispatch.
pub struct StepGateScope {
    target_ids: Vec<String>,
}

pub fn enter_step_gates(gates: Vec<(String, Arc<TabGate>)>, deadline: Instant) -> StepGateScope {
    let target_ids = gates.iter().map(|(id, _)| id.clone()).collect();
    STEP_GATES.with(|step| {
        step.borrow_mut()
            .extend(gates.into_iter().map(|(target_id, gate)| StepGate {
                target_id,
                gate,
                deadline,
                held: None,
                holds: 0,
            }));
    });
    StepGateScope {
        target_ids,
    }
}

impl Drop for StepGateScope {
    fn drop(&mut self) {
        let released = STEP_GATES.with(|step| {
            let mut step = step.borrow_mut();
            let (released, kept): (Vec<StepGate>, Vec<StepGate>) = std::mem::take(&mut *step)
                .into_iter()
                .partition(|gate| self.target_ids.contains(&gate.target_id));
            *step = kept;
            released
        });
        drop(released);
    }
}

/// Holds the tab's step gate while alive; a no-op when no step scope covers the tab.
pub struct TabDispatchHold {
    target_id: Option<String>,
}

impl TabDispatchHold {
    pub fn mouse_state(&self) -> Option<crate::MouseState> {
        self.with_gate(|gate| gate.state().mouse.clone())
    }

    pub fn set_mouse_state(&self, mouse: crate::MouseState) {
        self.with_gate(|gate| gate.state().mouse = mouse);
    }

    fn with_gate<T>(&self, read: impl FnOnce(&TabGate) -> T) -> Option<T> {
        let id = self.target_id.as_ref()?;
        STEP_GATES.with(|step| {
            let step = step.borrow();
            let entry = step.iter().find(|entry| &entry.target_id == id)?;
            entry.held.as_ref().map(|guard| read(&guard.gate))
        })
    }
}

pub fn hold_tab_for_dispatch(target_id: &str) -> Result<TabDispatchHold, String> {
    let pending = STEP_GATES.with(|step| {
        let mut step = step.borrow_mut();
        let entry = step.iter_mut().find(|gate| gate.target_id == target_id)?;
        if entry.held.is_some() {
            entry.holds += 1;
            return Some(None);
        }
        Some(Some((entry.gate.clone(), entry.deadline)))
    });
    let Some(pending) = pending else {
        return Ok(TabDispatchHold {
            target_id: None,
        });
    };
    if let Some((gate, deadline)) = pending {
        let guard = gate.acquire(GateUse::Tool, deadline).map_err(|holder| {
            format!(
                "the tab stayed busy ({}) until the browser request deadline; nothing was dispatched",
                gate_use_label(holder)
            )
        })?;
        if gate.retired.load(std::sync::atomic::Ordering::Acquire) {
            return Err("The selected tab closed; nothing was dispatched".into());
        }
        STEP_GATES.with(|step| {
            if let Some(entry) = step
                .borrow_mut()
                .iter_mut()
                .find(|gate| gate.target_id == target_id)
            {
                entry.held = Some(guard);
                entry.holds += 1;
            }
        });
    }
    Ok(TabDispatchHold {
        target_id: Some(target_id.to_string()),
    })
}

impl Drop for TabDispatchHold {
    fn drop(&mut self) {
        let Some(target_id) = self.target_id.take() else {
            return;
        };
        let released = STEP_GATES.with(|step| {
            let mut step = step.borrow_mut();
            let entry = step.iter_mut().find(|gate| gate.target_id == target_id)?;
            entry.holds = entry.holds.saturating_sub(1);
            if entry.holds == 0 {
                entry.held.take()
            } else {
                None
            }
        });
        drop(released);
    }
}

/// Runs one dispatch under the tab's step gate, if a step scope covers the tab.
pub fn with_tab_dispatch<T>(
    target_id: &str,
    dispatch: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let _hold = hold_tab_for_dispatch(target_id)?;
    dispatch()
}

pub fn gate_use_label(user: GateUse) -> &'static str {
    match user {
        GateUse::Frame => "a Browser-view frame",
        GateUse::Resize => "a Browser-view resize",
        GateUse::Input => "a Browser-view input",
        GateUse::Navigate => "a Browser-view navigation",
        GateUse::Tool => "another browser action",
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn retired_input_ledger_drops_waiters_and_rejects_stale_insertions() {
        let gate = Arc::new(TabGate::default());
        let now = Instant::now();
        let input = gate.acquire(GateUse::Input, now).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let (stale_tx, stale_rx) = std::sync::mpsc::channel();
        input.admit_input(2, now, 4, true).unwrap();
        input.track_input(
            "test",
            now,
            Box::new(move || {
                assert!(rx.try_recv().is_err());
                Poll::Pending
            }),
        );
        assert_eq!(gate.input_health(now, 4, true).pending_events, 1);
        gate.retire();
        input.track_input(
            "stale",
            now,
            Box::new(move || {
                assert!(stale_rx.try_recv().is_err());
                Poll::Pending
            }),
        );
        assert!(tx.send(()).is_err());
        assert!(stale_tx.send(()).is_err());
        let health = input.admit_input(1, now, 4, true).unwrap_err();
        assert_eq!(health.state, InputState::Unavailable);
        assert_eq!(health.reason, Some(InputReason::ConnectionLost));
        assert_eq!(health.pending_events, 0);
        assert_eq!(health.last_error, Some(INPUT_UNCONFIRMED));
        let new_gate = TabGate::default();
        let fresh = new_gate.input_health(now, 5, true);
        assert_eq!(fresh.state, InputState::Ready);
        assert_eq!(fresh.connection_epoch, 5);
        assert_eq!(fresh.last_error, None);
    }

    #[test]
    fn lost_transport_drops_outstanding_replies_and_cannot_recover_in_the_same_gate() {
        let gate = Arc::new(TabGate::default());
        let now = Instant::now();
        let input = gate.acquire(GateUse::Input, now).unwrap();
        input.admit_input(1, now, 4, true).unwrap();
        input.track_input(
            "test",
            now,
            Box::new(|| Poll::Ready(InputAcknowledgment::ConnectionLost)),
        );
        let lost = gate.input_health(now, 4, true);
        assert_eq!(lost.state, InputState::Unavailable);
        assert_eq!(lost.reason, Some(InputReason::ConnectionLost));
        assert_eq!(lost.pending_events, 0);
        assert_eq!(lost.last_error, Some(INPUT_UNCONFIRMED));
        assert_eq!(input.admit_input(1, now, 4, true), Err(lost));
    }

    #[test]
    fn confirmed_reply_does_not_clear_warning_when_the_connection_is_lost() {
        let gate = Arc::new(TabGate::default());
        let now = Instant::now();
        let input = gate.acquire(GateUse::Input, now).unwrap();
        input.mark_input_unconfirmed();
        input.admit_input(1, now, 4, true).unwrap();
        input.track_input(
            "test",
            now,
            Box::new(|| Poll::Ready(InputAcknowledgment::Confirmed)),
        );

        let lost = gate.input_health(now, 4, false);
        assert_eq!(lost.state, InputState::Unavailable);
        assert_eq!(lost.reason, Some(InputReason::ConnectionLost));
        assert_eq!(lost.pending_events, 0);
        assert_eq!(lost.last_error, Some(INPUT_UNCONFIRMED));
    }

    #[test]
    fn only_published_spatial_revisions_authorize_input() {
        let gate = Arc::new(TabGate::default());
        gate.invalidate_spatial();
        let first = gate.spatial_revision().unwrap();
        let input = gate.acquire(GateUse::Input, Instant::now()).unwrap();
        assert!(!input.accepts_spatial(&first.to_string()));
        assert!(gate.publish_spatial(first));
        assert!(input.accepts_spatial(&first.to_string()));
        drop(input);
        let resize = gate.acquire(GateUse::Resize, Instant::now()).unwrap();
        let write = resize.begin_pane_write();
        assert_eq!(gate.spatial_revision(), None);
        assert!(!gate.publish_spatial(first));
        drop(write);
        let second = gate.spatial_revision().unwrap();
        assert_ne!(first, second);
        assert!(!resize.accepts_spatial(&first.to_string()));
        assert!(!resize.accepts_spatial(&second.to_string()));
    }

    #[test]
    fn published_spatial_token_hard_expires_independent_of_stream_polling() {
        let gate = Arc::new(TabGate::default());
        gate.invalidate_spatial();
        let rev = gate.display_revision();
        let now = Instant::now();
        let deadline = now + Duration::from_secs(3);
        assert!(!gate.publish_recent_spatial(rev));
        assert!(gate.refresh_mapping(rev, deadline));
        assert!(gate.publish_recent_spatial(rev));
        let guard = gate.acquire(GateUse::Input, now).unwrap();
        assert!(guard.accepts_spatial_at(&rev.to_string(), now));
        assert!(!guard.accepts_spatial_at(&rev.to_string(), deadline));
        assert!(!guard.accepts_spatial_at(&rev.to_string(), deadline + Duration::from_secs(1)));
    }

    use super::*;
    use std::time::Duration;

    fn soon(ms: u64) -> Instant {
        Instant::now() + Duration::from_millis(ms)
    }

    #[test]
    fn one_holder_at_a_time_and_frames_never_queue_behind_frames() {
        let gate = Arc::new(TabGate::default());
        let frame = gate.acquire(GateUse::Frame, soon(10)).unwrap();
        let started = Instant::now();
        assert_eq!(
            gate.acquire(GateUse::Frame, soon(500)).err(),
            Some(GateUse::Frame)
        );
        assert!(started.elapsed() < Duration::from_millis(100));
        assert_eq!(
            gate.acquire(GateUse::Input, soon(30)).err(),
            Some(GateUse::Frame)
        );
        frame.update_view(|view| {
            view.applied_pane = Some(crate::PaneMetrics {
                width: 800,
                height: 600,
                device_scale_factor: Some(1.5),
            })
        });
        drop(frame);
        let input = gate.acquire(GateUse::Input, soon(10)).unwrap();
        assert_eq!(
            input.view().applied_pane,
            Some(crate::PaneMetrics {
                width: 800,
                height: 600,
                device_scale_factor: Some(1.5)
            })
        );
        assert_eq!(
            gate.acquire(GateUse::Frame, soon(30)).err(),
            Some(GateUse::Input)
        );
        let waiter = std::thread::spawn({
            let gate = gate.clone();
            move || gate.acquire(GateUse::Tool, soon(2_000)).map(|_| ())
        });
        std::thread::sleep(Duration::from_millis(50));
        drop(input);
        assert_eq!(waiter.join().unwrap(), Ok(()));
        assert_eq!(gate.holder(), None);
    }

    #[test]
    fn step_dispatches_share_one_hold_until_the_last_dispatch_ends() {
        let gate = Arc::new(TabGate::default());
        assert!(hold_tab_for_dispatch("other").unwrap().target_id.is_none());
        let scope = enter_step_gates(vec![("tab".into(), gate.clone())], soon(1_000));
        let outer = hold_tab_for_dispatch("tab").unwrap();
        assert_eq!(gate.holder(), Some(GateUse::Tool));
        with_tab_dispatch("tab", || Ok(())).unwrap();
        assert_eq!(gate.holder(), Some(GateUse::Tool));
        drop(outer);
        assert_eq!(gate.holder(), None);

        let frame = gate.acquire(GateUse::Frame, soon(10)).unwrap();
        let releasing = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            drop(frame);
        });
        let mut dispatched_after_frame = false;
        with_tab_dispatch("tab", || {
            dispatched_after_frame = gate.holder() == Some(GateUse::Tool);
            Ok(())
        })
        .unwrap();
        releasing.join().unwrap();
        assert!(dispatched_after_frame);

        let _held = hold_tab_for_dispatch("tab").unwrap();
        drop(scope);
        assert_eq!(gate.holder(), None, "leaving the step releases its gates");
    }

    #[test]
    fn a_step_gives_up_at_its_deadline_without_dispatching() {
        let gate = Arc::new(TabGate::default());
        let frame = gate.acquire(GateUse::Frame, soon(10)).unwrap();
        let _scope = enter_step_gates(vec![("tab".into(), gate.clone())], soon(50));
        let mut dispatched = false;
        let error = with_tab_dispatch("tab", || {
            dispatched = true;
            Ok(())
        })
        .unwrap_err();
        assert!(error.contains("nothing was dispatched"), "{error}");
        assert!(!dispatched);
        drop(frame);
    }
}
