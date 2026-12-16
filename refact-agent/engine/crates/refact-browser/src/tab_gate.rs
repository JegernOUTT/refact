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
        let dpr = match self {
            Self::Unknown => return None,
            Self::Pane(pane) => pane.device_scale_factor?,
            Self::ToolContext {
                dpr,
            }
            | Self::ToolTabDevice {
                dpr,
            } => dpr,
        };
        (dpr.is_finite() && dpr > 0.0).then_some(dpr)
    }
}

/// Why the spatial revision advanced; recorded for diagnostics and tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpatialChange {
    Reset,
    PageTransition,
    StreamReserved,
    StreamReleased,
    ScreencastStopped,
    FrameResized,
    SurfaceChanged,
    UntimestampedSurface,
    AmbiguousSurface,
    MappingExpired,
    MappingContradicted,
    Emulation,
    WriteStarted,
    WriteFinished,
    CaptureStarted,
    CaptureFinished,
    CaptureUnresolved,
    SameDocumentTransition,
}

const SPATIAL_CHANGE_LOG: usize = 64;

/// What a same-document commit still waits for: a frame of a capture requested after the commit
/// was observed and answered with pixels before another commit, taken by a viewer, or a `/frame`
/// snapshot requested after the commit and returned to its caller. Until then no frame mints a
/// token and no coordinate sent without one is trusted.
#[derive(Clone, Copy, Debug, Default)]
struct PostCommitFence {
    mint: bool,
    input: bool,
}

/// How far the visual viewport of a snapshot may fall short of the view it shows: the visual
/// viewport excludes scrollbars.
#[cfg(test)]
const SCROLLBAR_ALLOWANCE: f64 = 40.0;

#[derive(Default)]
struct GateState {
    holder: Option<GateUse>,
    view: TabView,
    mouse: crate::MouseState,
    spatial_revision: u64,
    spatial_since: Option<SystemTime>,
    published_revision: u64,
    input_mapping: Option<u64>,
    mapping_until: Option<Instant>,
    spatial_write: bool,
    capture: Option<PendingCapture>,
    emulation: EffectiveEmulation,
    changes: VecDeque<(u64, SpatialChange)>,
    commit_generation: u64,
    post_commit: PostCommitFence,
    qualified: Option<(u64, u64)>,
    answers: u64,
    emulation_dirty: bool,
    tool_dims: Option<(u32, u32)>,
    overridden: bool,
    default_view: bool,
    reverify: bool,
    check_navigated_pane: bool,
}

/// Polls Chrome's reply to a clipped capture; ready once Chrome answered it.
#[doc(hidden)]
pub type CaptureReply = Box<dyn FnMut() -> Poll<()> + Send>;

/// How long Chrome may take to answer a capture before its effect is treated as unknown.
pub(crate) const CAPTURE_CONFIRMATION: Duration = Duration::from_secs(10);

/// A clipped capture resizes the view until Chrome answers it, so no input is authorized while
/// it is outstanding, even after the capture released the tab to other writers. A capture Chrome
/// does not answer in time stays unresolved until a late answer or a new gate for the tab.
struct PendingCapture {
    since: Instant,
    revision: u64,
    generation: u64,
    reply: Option<CaptureReply>,
    unresolved: bool,
    qualifies: bool,
    mutating: bool,
}

/// Whether a sharp capture may still be resizing the view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureState {
    Clear,
    Pending,
    Unresolved,
}

pub type SpatialWaker = Arc<dyn Fn() + Send + Sync>;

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
    pub code: &'static str,
    pub detail: &'static str,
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
    spatial_waker: Mutex<Option<SpatialWaker>>,
    release_waker: Mutex<Option<SpatialWaker>>,
    mapping_waker: Mutex<Option<SpatialWaker>>,
    auxiliary: Arc<std::sync::atomic::AtomicBool>,
    title_probe: Arc<std::sync::atomic::AtomicBool>,
    before_tool: Mutex<Option<Arc<dyn Fn(&TabGateGuard) + Send + Sync>>>,
    publish_tool_zoom: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

pub struct TabGateGuard {
    gate: Arc<TabGate>,
}

pub struct PaneWrite<'a> {
    guard: &'a TabGateGuard,
    answers: u64,
}

/// What a snapshot taken under the tab's gate was requested against.
#[derive(Clone, Copy, Debug)]
pub struct SnapshotMark {
    revision: u64,
    generation: u64,
}

impl SnapshotMark {
    pub(crate) fn revision(self) -> u64 {
        self.revision
    }

    pub(crate) fn generation(self) -> u64 {
        self.generation
    }
}

static NEXT_SPATIAL_REVISION: AtomicU64 = AtomicU64::new(1);

impl GateState {
    fn invalidate_spatial(&mut self, reason: SpatialChange) {
        self.spatial_revision = NEXT_SPATIAL_REVISION.fetch_add(1, Ordering::Relaxed);
        self.spatial_since = Some(SystemTime::now());
        self.published_revision = 0;
        self.mapping_until = None;
        // Temporary loss of a frame or its proof need not change page coordinates.
        if !matches!(
            reason,
            SpatialChange::StreamReserved
                | SpatialChange::StreamReleased
                | SpatialChange::ScreencastStopped
                | SpatialChange::MappingExpired
                | SpatialChange::CaptureStarted
                | SpatialChange::CaptureFinished
        ) {
            self.input_mapping = None;
        }
        if self.changes.len() == SPATIAL_CHANGE_LOG {
            self.changes.pop_front();
        }
        self.changes.push_back((self.spatial_revision, reason));
        tracing::debug!(
            revision = self.spatial_revision,
            ?reason,
            "Project Browser spatial revision advanced"
        );
    }

    fn begin_spatial_write(&mut self, reason: SpatialChange) {
        debug_assert!(!self.spatial_write);
        self.spatial_write = true;
        self.invalidate_spatial(reason);
    }

    fn finish_spatial_write(&mut self) {
        self.spatial_write = false;
        self.invalidate_spatial(SpatialChange::WriteFinished);
    }

    fn writing(&self) -> bool {
        self.spatial_write || self.capture.is_some()
    }

    fn set_emulation(&mut self, emulation: EffectiveEmulation) {
        if !matches!(emulation, EffectiveEmulation::Pane(_)) {
            self.check_navigated_pane = false;
        }
        if self.emulation != emulation {
            self.emulation = emulation;
            self.invalidate_spatial(SpatialChange::Emulation);
        }
        self.view.applied_pane = match emulation {
            EffectiveEmulation::Pane(pane) => Some(pane),
            _ => None,
        };
    }

    /// The CSS size and device scale factor the effective emulation gives the view, if known.
    fn emulated_size(&self) -> Option<(f64, f64, Option<f64>)> {
        match self.emulation {
            EffectiveEmulation::Pane(pane) => Some((
                f64::from(pane.width),
                f64::from(pane.height),
                pane.device_scale_factor,
            )),
            EffectiveEmulation::Unknown => None,
            tool => self
                .tool_dims
                .map(|(width, height)| (f64::from(width), f64::from(height), tool.dpr())),
        }
    }

    fn capture_state(&self) -> CaptureState {
        match &self.capture {
            None => CaptureState::Clear,
            Some(capture) if capture.unresolved => CaptureState::Unresolved,
            Some(_) => CaptureState::Pending,
        }
    }

    /// Chrome may still apply a capture whose answer is overdue or lost; it stays unresolved.
    fn mark_capture_unresolved(&mut self) {
        let Some(capture) = self.capture.as_mut().filter(|capture| !capture.unresolved) else {
            return;
        };
        if !capture.mutating {
            self.capture = None;
            self.invalidate_spatial(SpatialChange::CaptureFinished);
            return;
        }
        capture.unresolved = true;
        self.invalidate_spatial(SpatialChange::CaptureUnresolved);
        tracing::warn!(
            revision = self.spatial_revision,
            "Project Browser cannot confirm a sharp capture; coordinate input stays refused"
        );
    }

    /// Chrome answered a capture after releasing the tab: it restored the emulation it saw when
    /// the capture began, which another writer may have replaced meanwhile, so the pane is
    /// applied and verified again. A capture that changed no emulation changed nothing.
    fn end_released_capture(&mut self) {
        let mutating = self.capture.take().is_some_and(|capture| capture.mutating);
        if !mutating {
            self.invalidate_spatial(SpatialChange::CaptureFinished);
            return;
        }
        self.emulation = EffectiveEmulation::Unknown;
        self.view.applied_pane = None;
        self.answers += 1;
        self.emulation_dirty = true;
        self.reverify = true;
        self.invalidate_spatial(SpatialChange::CaptureFinished);
    }

    /// Coordinates sent without a painted token are trusted only while no capture may be
    /// resizing the view, after a capture Chrome answered late once the view was verified again,
    /// and after a same-document commit once a capture requested after it answered.
    fn tokenless_capture_state(&self) -> CaptureState {
        match self.capture_state() {
            CaptureState::Clear if self.reverify || self.post_commit.input => CaptureState::Pending,
            state => state,
        }
    }

    /// Whether a snapshot of `raster` device pixels, taken while the layout metrics reported a
    /// `css` visual viewport, shows the view the emulation gives the tab. Once the emulation was
    /// cleared after a late answer, any snapshot taken since shows Chrome's own viewport.
    #[cfg(test)]
    fn snapshot_shows_view(&self, raster: (u32, u32), css: (f64, f64)) -> bool {
        let Some((width, height, dpr)) = self.emulated_size() else {
            return self.default_view;
        };
        let fits =
            |client: f64, view: f64| client <= view + 2.0 && client >= view - SCROLLBAR_ALLOWANCE;
        if !fits(css.0, width) || !fits(css.1, height) {
            return false;
        }
        let (image_width, image_height) = (f64::from(raster.0), f64::from(raster.1));
        match dpr {
            Some(dpr) => {
                (image_width - width * dpr).abs() <= 2.0
                    && (image_height - height * dpr).abs() <= 2.0
            }
            None => (image_width * height - image_height * width).abs() <= 2.0 * width.max(height),
        }
    }
}

impl TabGate {
    pub(crate) fn set_tool_zoom_hook(&self, hook: Arc<dyn Fn() + Send + Sync>) {
        *self
            .publish_tool_zoom
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(hook);
    }

    pub fn set_before_tool(&self, hook: Arc<dyn Fn(&TabGateGuard) + Send + Sync>) {
        *self
            .before_tool
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(hook);
    }

    fn state(&self) -> MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub fn set_spatial_waker(&self, waker: Option<SpatialWaker>) {
        *self
            .spatial_waker
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = waker;
    }

    pub fn set_release_waker(&self, waker: Option<SpatialWaker>) {
        *self.release_waker.lock().unwrap_or_else(|e| e.into_inner()) = waker;
    }

    pub(crate) fn set_mapping_waker(&self, waker: Option<SpatialWaker>) {
        *self.mapping_waker.lock().unwrap_or_else(|e| e.into_inner()) = waker;
    }

    pub fn request_frame_mapping(&self) {
        let waker = self
            .mapping_waker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(waker) = waker {
            waker();
        }
    }

    pub(crate) fn try_auxiliary(&self, title: bool) -> Option<AuxiliaryPermit> {
        AuxiliaryPermit::acquire(if title {
            &self.title_probe
        } else {
            &self.auxiliary
        })
    }

    pub(crate) fn wake_spatial(&self) {
        let waker = self
            .spatial_waker
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        if let Some(waker) = waker {
            waker();
        }
    }

    /// Invalidates the spatial revision on every observed top-level page change; a
    /// same-document commit also fences tokens until a capture requested after it answers.
    pub fn navigation_observer(self: &Arc<Self>) -> Arc<dyn Fn(SystemTime, bool) + Send + Sync> {
        let gate = Arc::downgrade(self);
        Arc::new(move |received, same_document| {
            if let Some(gate) = gate.upgrade() {
                if same_document {
                    gate.invalidate_spatial_for_same_document(received);
                } else {
                    gate.invalidate_spatial_at(received);
                }
            }
        })
    }

    /// Waits until `deadline` for the gate; a frame never queues behind another frame. The
    /// error names the use that held the gate.
    pub fn acquire(
        self: &Arc<Self>,
        user: GateUse,
        deadline: Instant,
    ) -> Result<TabGateGuard, GateUse> {
        let mut state = self.state();
        let mut waited_on = None;
        loop {
            match state.holder {
                None => {
                    if let Some(holder) = waited_on.filter(|_| Instant::now() >= deadline) {
                        return Err(holder);
                    }
                    state.holder = Some(user);
                    let spatial = matches!(user, GateUse::Tool | GateUse::Navigate);
                    if spatial {
                        state.begin_spatial_write(SpatialChange::WriteStarted);
                    }
                    let guard = TabGateGuard {
                        gate: self.clone(),
                    };
                    drop(state);
                    if spatial {
                        self.wake_spatial();
                    }
                    if user == GateUse::Tool {
                        let hook = self
                            .before_tool
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .clone();
                        if let Some(hook) = hook {
                            hook(&guard);
                        }
                    }
                    return Ok(guard);
                }
                Some(GateUse::Frame) if user == GateUse::Frame => return Err(GateUse::Frame),
                Some(holder) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(holder);
                    }
                    waited_on = Some(holder);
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
        (!state.writing() && state.spatial_revision != 0).then_some(state.spatial_revision)
    }

    pub(crate) fn display_revision(&self) -> u64 {
        self.state().spatial_revision
    }

    /// What the view emulates at `revision`; unknown while a late capture answer may have
    /// restored older metrics in Chrome.
    pub(crate) fn effective_emulation(&self, revision: u64) -> EffectiveEmulation {
        let state = self.state();
        if state.writing() || state.spatial_revision != revision || state.emulation_dirty {
            EffectiveEmulation::Unknown
        } else {
            state.emulation
        }
    }

    /// The CSS size of a tool viewport written again after a late capture answer, at `revision`.
    pub(crate) fn tool_dims(&self, revision: u64) -> Option<(u32, u32)> {
        let state = self.state();
        (!state.writing() && state.spatial_revision == revision && !state.emulation_dirty)
            .then_some(state.tool_dims)
            .flatten()
    }

    /// A same-document commit waits for a capture requested after it: frames stay display-only.
    pub(crate) fn awaits_post_commit_capture(&self) -> bool {
        self.state().post_commit.mint
    }

    /// Chrome can drop the pane even after the first matching navigation frame.
    /// Wake pane sync once per document on a mismatch; never remap those pixels.
    pub(crate) fn verify_geometry(&self, revision: u64, size: (f64, f64)) {
        let mut state = self.state();
        if (!state.reverify && !state.check_navigated_pane)
            || state.writing()
            || state.spatial_revision != revision
            || state.emulation_dirty
        {
            return;
        }
        let shown = match state.emulated_size() {
            Some((width, height, _)) => {
                (width - size.0).abs() <= 2.0 && (height - size.1).abs() <= 2.0
            }
            None => state.default_view,
        };
        if shown {
            state.reverify = false;
        } else if state.check_navigated_pane
            && matches!(state.emulation, EffectiveEmulation::Pane(_))
        {
            state.reverify = true;
            state.set_emulation(EffectiveEmulation::Unknown);
            drop(state);
            self.wake_spatial();
        }
    }

    pub(crate) fn commit_generation(&self) -> u64 {
        self.state().commit_generation
    }

    /// Publishes a frame of a capture requested after the latest same-document commit through
    /// the publication lane: only then does the commit's fence open. A frame asked to authorize
    /// input is not published without a recent mapping.
    #[cfg(test)]
    pub(crate) fn publish_post_commit(
        &self,
        revision: u64,
        generation: u64,
        spatial: bool,
    ) -> bool {
        self.publish_lane(
            revision,
            Some(generation),
            spatial,
            true,
            Instant::now,
            |mapping| Ok::<_, ()>(mapping.is_some() == spatial),
        )
        .unwrap()
    }

    /// A `/frame` snapshot requested at `mark` reached its caller: `raster` device pixels while
    /// the layout metrics reported a `css` visual viewport. Chrome redrew the page before
    /// copying it, so it follows every commit observed before the request and opens the
    /// coordinate fence of the latest one. When nothing changed the view meanwhile and the
    /// emulation was written again after a late capture answer, a snapshot that shows that
    /// emulation verifies the view for coordinates sent without a token.
    #[cfg(test)]
    pub fn snapshot_published(&self, mark: SnapshotMark, raster: (u32, u32), css: (f64, f64)) {
        let mut state = self.state();
        if state.commit_generation == mark.generation {
            state.post_commit.input = false;
        }
        if !state.reverify
            || state.writing()
            || state.spatial_revision != mark.revision
            || state.emulation_dirty
        {
            return;
        }
        if state.snapshot_shows_view(raster, css) {
            state.reverify = false;
        }
    }

    /// Advances the revision of a raster whose mapping expired or was contradicted; frames
    /// captured since the revision began stay admissible under the next one.
    pub(crate) fn invalidate_mapping(&self, revision: u64, reason: SpatialChange) -> Option<u64> {
        let mut state = self.state();
        if state.writing() || state.spatial_revision != revision {
            return None;
        }
        let since = state.spatial_since;
        state.invalidate_spatial(reason);
        state.spatial_since = since;
        Some(state.spatial_revision)
    }

    pub(crate) fn invalidate_mapping_if_present(&self) {
        let mut state = self.state();
        if state.mapping_until.is_some() {
            state.invalidate_spatial(SpatialChange::ScreencastStopped);
            drop(state);
            self.wake_spatial();
        }
    }

    #[doc(hidden)]
    pub fn refresh_mapping(&self, revision: u64, now: Instant, until: Instant) -> bool {
        let mut state = self.state();
        if state.writing()
            || state.spatial_revision != revision
            || until <= now
            || state.mapping_until.is_some_and(|previous| previous <= now)
        {
            return false;
        }
        state.mapping_until = Some(until);
        true
    }

    #[cfg(test)]
    pub(crate) fn mapping_is_recent(&self, revision: u64, now: Instant) -> bool {
        let state = self.state();
        !state.writing()
            && state.spatial_revision == revision
            && state.mapping_until.is_some_and(|until| now < until)
    }

    /// Settles an outstanding capture; only the frame stream worker calls this. Chrome's answer
    /// ends the capture's write, and a capture unanswered for `CAPTURE_CONFIRMATION` becomes
    /// unresolved. Nothing else ends an unresolved capture except replacing the tab's gate.
    #[doc(hidden)]
    pub fn settle_capture(&self, now: Instant) -> CaptureState {
        let mut state = self.state();
        let Some(capture) = state.capture.as_mut() else {
            return CaptureState::Clear;
        };
        if capture
            .reply
            .as_mut()
            .is_some_and(|reply| reply().is_ready())
        {
            state.end_released_capture();
            drop(state);
            self.wake_spatial();
            return CaptureState::Clear;
        }
        let overdue = now.saturating_duration_since(capture.since) >= CAPTURE_CONFIRMATION
            && !capture.unresolved;
        if overdue {
            state.mark_capture_unresolved();
        }
        let settled = state.capture_state();
        drop(state);
        if overdue {
            self.wake_spatial();
        }
        settled
    }

    /// When a released capture's answer may still be pending: the time it becomes unresolved.
    pub(crate) fn capture_deadline(&self) -> Option<Instant> {
        self.state()
            .capture
            .as_ref()
            .filter(|capture| !capture.unresolved)
            .map(|capture| capture.since + CAPTURE_CONFIRMATION)
    }

    /// Counts late capture answers while the emulation they restored is not written again.
    pub(crate) fn lost_emulation_answers(&self) -> Option<u64> {
        let state = self.state();
        (state.emulation_dirty && !state.writing()).then_some(state.answers)
    }

    /// The capture state, without settling it.
    pub fn capture_state(&self) -> CaptureState {
        self.state().capture_state()
    }

    /// Records an emulation a tool wrote. It cannot undo what a late capture answer restored:
    /// the tool may have written before Chrome answered.
    pub fn set_effective_emulation(&self, emulation: EffectiveEmulation) {
        let mut state = self.state();
        state.set_emulation(emulation);
        state.tool_dims = None;
        state.overridden = true;
        state.default_view = false;
        drop(state);
        self.wake_spatial();
        if matches!(
            emulation,
            EffectiveEmulation::ToolContext { .. } | EffectiveEmulation::ToolTabDevice { .. }
        ) {
            let hook = self
                .publish_tool_zoom
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            if let Some(hook) = hook {
                hook();
            }
        }
    }

    pub fn spatial_since(&self, revision: u64) -> Option<SystemTime> {
        let state = self.state();
        (!state.writing() && state.spatial_revision == revision)
            .then_some(state.spatial_since)
            .flatten()
    }

    /// Publishes a frame of `revision` through the publication lane: the gate fences the
    /// raster's spatial authorization at publish time. Only a live publish that the subscriber
    /// hub admitted authorizes input; a checkpoint republish can only keep an authorization the
    /// live publish already made. A frame of a capture that qualifies the latest same-document
    /// commit opens that commit's fence once a live publish admitted it.
    #[doc(hidden)]
    pub fn with_publication<E>(
        &self,
        revision: u64,
        spatial: bool,
        live: bool,
        now: impl Fn() -> Instant,
        publish: impl FnOnce(bool) -> Result<bool, E>,
    ) -> Result<bool, E> {
        self.publish_lane(revision, None, spatial, live, now, |mapping| {
            publish(mapping.is_some())
        })
    }

    pub(crate) fn publish_lane<E>(
        &self,
        revision: u64,
        qualifies: Option<u64>,
        spatial: bool,
        live: bool,
        now: impl Fn() -> Instant,
        publish: impl FnOnce(Option<u64>) -> Result<bool, E>,
    ) -> Result<bool, E> {
        let mut state = self.state();
        if self.retired.load(Ordering::Acquire)
            || state.writing()
            || state.spatial_revision != revision
        {
            return Ok(false);
        }
        let opens = match qualifies {
            Some(generation) => {
                if state.commit_generation != generation
                    || state.qualified != Some((revision, generation))
                {
                    return Ok(false);
                }
                true
            }
            None => false,
        };
        let authorizing = spatial
            && (opens || !state.post_commit.mint)
            && state.mapping_until.is_some_and(|until| now() < until)
            && (live || state.published_revision == revision);
        let mapping = authorizing.then_some(state.input_mapping.unwrap_or(revision));
        if !publish(mapping)? {
            return Ok(false);
        }
        if live {
            if opens {
                state.post_commit = PostCommitFence::default();
            }
            let authorized = authorizing && state.mapping_until.is_some_and(|until| now() < until);
            state.input_mapping = mapping;
            state.published_revision = if authorized { revision } else { 0 };
            if authorized {
                state.reverify = false;
            }
        }
        Ok(true)
    }

    #[cfg(test)]
    pub(crate) fn publish_recent_spatial(&self, revision: u64) -> bool {
        self.with_publication(revision, true, true, Instant::now, |authorized| {
            Ok::<_, ()>(authorized)
        })
        .unwrap()
    }

    /// Marks `revision` published with a mapping for 30 s unless one is already set.
    #[doc(hidden)]
    pub fn publish_spatial(&self, revision: u64) -> bool {
        let mut state = self.state();
        if state.writing() || state.spatial_revision != revision || state.post_commit.mint {
            return false;
        }
        state.published_revision = revision;
        state
            .mapping_until
            .get_or_insert_with(|| Instant::now() + Duration::from_secs(30));
        state.reverify = false;
        true
    }

    pub(crate) fn revoke_ambiguous_surface(&self, captured_at: Option<SystemTime>) -> bool {
        let mut state = self.state();
        if (state.published_revision != 0 || state.mapping_until.is_some())
            && !captured_at
                .zip(state.spatial_since)
                .is_some_and(|(at, since)| at < since)
        {
            state.invalidate_spatial(SpatialChange::AmbiguousSurface);
            return true;
        }
        false
    }

    pub(crate) fn admit_surface(
        &self,
        captured_at: Option<SystemTime>,
        baseline_revision: Option<u64>,
        changed: bool,
        raster: &Mutex<u64>,
        repeat: Option<u64>,
    ) -> (Option<(u64, u64)>, bool) {
        let mut state = self.state();
        if self.retired.load(Ordering::Acquire) || state.spatial_write {
            return (None, false);
        }
        if state.capture.is_some() {
            tracing::debug!(
                revision = state.spatial_revision,
                "Project Browser refused a frame shown while a capture resizes the view"
            );
            return (None, false);
        }
        let Some(since) = state.spatial_since else {
            return (None, false);
        };
        let has_current_baseline = baseline_revision == Some(state.spatial_revision);
        let (admitted, invalidated) = match captured_at {
            Some(captured) if captured < since => {
                tracing::debug!(
                    revision = state.spatial_revision,
                    early = ?since.duration_since(captured).unwrap_or_default(),
                    "Project Browser refused a frame captured before its revision began"
                );
                (None, false)
            }
            Some(captured) => {
                let invalidated = has_current_baseline && changed;
                if invalidated {
                    state.invalidate_spatial(SpatialChange::SurfaceChanged);
                    state.spatial_since = Some(captured);
                }
                (Some(state.spatial_revision), invalidated)
            }
            None if has_current_baseline && !changed => (Some(state.spatial_revision), false),
            None => {
                if has_current_baseline {
                    state.invalidate_spatial(SpatialChange::UntimestampedSurface);
                }
                (None, has_current_baseline)
            }
        };
        // A repeat of the newest raster keeps its stamp; any other admitted frame supersedes it.
        let admitted = admitted.map(|revision| {
            let mut raster = raster.lock().unwrap_or_else(|e| e.into_inner());
            if repeat != Some(*raster) {
                *raster += 1;
            }
            (revision, *raster)
        });
        (admitted, invalidated)
    }

    pub fn invalidate_spatial(&self) {
        self.invalidate_spatial_for(SpatialChange::Reset);
    }

    pub(crate) fn invalidate_spatial_for(&self, reason: SpatialChange) {
        self.state().invalidate_spatial(reason);
        self.wake_spatial();
    }

    pub fn invalidate_spatial_at(&self, cutoff: SystemTime) {
        let mut state = self.state();
        if self.retired.load(Ordering::Acquire) {
            return;
        }
        let since = state.spatial_since;
        state.invalidate_spatial(SpatialChange::PageTransition);
        state.check_navigated_pane = true;
        state.spatial_since = Some(since.map_or(cutoff, |since| since.max(cutoff)));
        drop(state);
        self.wake_spatial();
    }

    /// A same-document commit observed at `observed`. Chrome stamps a screencast frame with the
    /// expected display time of the compositor frame it copied, which does not bound when that
    /// frame's content was produced, so no screencast frame can show that it follows the commit.
    /// No frame mints a token and no coordinate sent without one is trusted until a capture
    /// requested after the commit was observed answers with pixels before another commit: Chrome
    /// redraws the page before it copies the surface for a capture.
    pub(crate) fn invalidate_spatial_for_same_document(&self, observed: SystemTime) {
        let mut state = self.state();
        state.commit_generation += 1;
        state.qualified = None;
        state.post_commit = PostCommitFence {
            mint: true,
            input: true,
        };
        let since = state.spatial_since;
        state.invalidate_spatial(SpatialChange::SameDocumentTransition);
        state.spatial_since = Some(since.map_or(observed, |since| since.max(observed)));
        drop(state);
        self.wake_spatial();
    }

    #[doc(hidden)]
    pub fn spatial_changes(&self) -> Vec<(u64, SpatialChange)> {
        self.state().changes.iter().copied().collect()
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

    pub fn input_status(
        &self,
        now: Instant,
        epoch: u64,
        connected: bool,
    ) -> (InputHealth, Option<Instant>) {
        let mut ledger = self.input_ledger();
        ledger.drain(now, connected);
        let mut health = ledger.health(now, epoch);
        let deadline = ledger
            .pending
            .front()
            .map(|oldest| oldest.sent_at + INPUT_ACK_TIMEOUT);
        health.oldest_pending_ms = deadline.map(|_| {
            if ledger.reason == Some(InputReason::AckTimeout) {
                INPUT_ACK_TIMEOUT.as_millis() as u64
            } else {
                0
            }
        });
        let next = deadline
            .filter(|deadline| *deadline > now && !ledger.closed && !ledger.connection_lost);
        (health, next)
    }

    #[doc(hidden)]
    pub fn waiting_dispatches(&self) -> usize {
        self.waiters.load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn holder(&self) -> Option<GateUse> {
        self.state().holder
    }

    pub fn applied_pane(&self) -> Option<crate::PaneMetrics> {
        self.state().view.applied_pane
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
        let previous = (ledger.revision, ledger.pending.len());
        ledger.drain(now, connected);
        if ledger.reason.is_none() && ledger.pending.len() + count > INPUT_CAPACITY {
            ledger.backlog = true;
            ledger.set_reason(Some(InputReason::Backlog));
        }
        let outcome = if ledger.reason.is_some() {
            Err(ledger.health(now, epoch))
        } else {
            Ok(())
        };
        let changed = previous != (ledger.revision, ledger.pending.len());
        drop(ledger);
        if changed {
            crate::changes::notify(crate::changes::BrowserChange::Input);
        }
        outcome
    }

    pub fn track_input(&self, kind: &'static str, sent_at: Instant, reply: InputReply) {
        let mut ledger = self.gate.input_ledger();
        if ledger.closed {
            return;
        }
        if ledger.connection_lost {
            ledger.mark_unconfirmed();
            drop(ledger);
            crate::changes::notify(crate::changes::BrowserChange::Input);
            return;
        }
        debug_assert!(ledger.pending.len() < INPUT_CAPACITY);
        Self::append_input(&mut ledger, kind, sent_at, reply);
        drop(ledger);
        crate::changes::notify(crate::changes::BrowserChange::Input);
    }

    pub fn track_input_cleanup(&self, kind: &'static str, sent_at: Instant, reply: InputReply) {
        let mut ledger = self.gate.input_ledger();
        if ledger.closed {
            return;
        }
        if ledger.connection_lost || ledger.pending.len() >= INPUT_CAPACITY {
            ledger.mark_unconfirmed();
        } else {
            Self::append_input(&mut ledger, kind, sent_at, reply);
        }
        drop(ledger);
        crate::changes::notify(crate::changes::BrowserChange::Input);
    }

    fn append_input(
        ledger: &mut ProjectInputLedger,
        kind: &'static str,
        sent_at: Instant,
        reply: InputReply,
    ) {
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
            drop(ledger);
            crate::changes::notify(crate::changes::BrowserChange::Input);
        }
    }

    pub fn begin_pane_write(&self) -> PaneWrite<'_> {
        let mut state = self.gate.state();
        state.begin_spatial_write(SpatialChange::WriteStarted);
        state.emulation = EffectiveEmulation::Unknown;
        state.view.applied_pane = None;
        state.overridden = true;
        state.default_view = false;
        let answers = state.answers;
        drop(state);
        self.gate.wake_spatial();
        PaneWrite {
            guard: self,
            answers,
        }
    }

    /// Starts a clipped capture of the raster painted at `expected`: the painted token is
    /// retired before the view can change. Nothing starts unless `expected` is still the
    /// current revision and no other write or capture is active.
    #[doc(hidden)]
    pub fn begin_capture(&self, expected: u64) -> bool {
        let mut state = self.gate.state();
        if state.spatial_revision != expected || state.spatial_write || state.capture.is_some() {
            return false;
        }
        state.begin_spatial_write(SpatialChange::CaptureStarted);
        state.capture = Some(PendingCapture {
            since: Instant::now(),
            revision: state.spatial_revision,
            generation: state.commit_generation,
            reply: None,
            unresolved: false,
            qualifies: false,
            mutating: true,
        });
        drop(state);
        self.gate.wake_spatial();
        true
    }

    /// Starts a capture that may qualify the latest same-document commit: it starts only if
    /// nothing changed since `mark`, so the page sampled after the mark is the page it captures.
    /// Without a clip and without any device metrics override Chrome copies the view as it is,
    /// so a late answer to such a capture changes nothing.
    pub(crate) fn begin_qualifying_capture(&self, mark: SnapshotMark, clipped: bool) -> bool {
        let mut state = self.gate.state();
        if state.spatial_revision != mark.revision
            || state.commit_generation != mark.generation
            || state.spatial_write
            || state.capture.is_some()
        {
            return false;
        }
        let mutating = clipped || state.overridden;
        state.begin_spatial_write(SpatialChange::CaptureStarted);
        state.capture = Some(PendingCapture {
            since: Instant::now(),
            revision: state.spatial_revision,
            generation: state.commit_generation,
            reply: None,
            unresolved: false,
            qualifies: true,
            mutating,
        });
        drop(state);
        self.gate.wake_spatial();
        true
    }

    /// Chrome answered the capture with pixels while it still held the tab: its write ends now,
    /// so frames captured before this point are refused under the next revision. That revision
    /// is returned only when nothing else changed the view while the capture ran; otherwise the
    /// captured pixels may show another document or surface and must not be published. The
    /// answer of a qualifying capture lets its frame open the commit's fence once published.
    pub(crate) fn finish_capture(&self) -> Option<u64> {
        self.end_capture(true)
    }

    /// Chrome refused the capture, or it was never sent: its write ends without pixels.
    pub(crate) fn finish_refused_capture(&self) {
        self.end_capture(false);
    }

    fn end_capture(&self, pixels: bool) -> Option<u64> {
        let mut state = self.gate.state();
        let generation = state.commit_generation;
        let capture = state.capture.take();
        let undisturbed = capture.filter(|capture| capture.revision == state.spatial_revision);
        state.spatial_write = false;
        state.invalidate_spatial(SpatialChange::CaptureFinished);
        let revision = undisturbed.as_ref().map(|_| state.spatial_revision);
        if pixels
            && undisturbed
                .as_ref()
                .is_some_and(|capture| capture.qualifies && capture.generation == generation)
        {
            state.qualified = revision.map(|revision| (revision, generation));
        }
        drop(state);
        self.gate.wake_spatial();
        revision
    }

    /// Chrome's answer to the capture can no longer arrive: it stays unresolved.
    pub(crate) fn lose_capture(&self) {
        self.gate.state().mark_capture_unresolved();
        self.gate.wake_spatial();
    }

    /// Releases the tab with the capture still unanswered; it ends once `reply` is ready.
    #[doc(hidden)]
    pub fn leave_capture_pending(&self, reply: CaptureReply) {
        if let Some(capture) = self.gate.state().capture.as_mut() {
            capture.reply = Some(reply);
        }
    }

    /// The capture state, without settling it.
    pub fn capture_state(&self) -> CaptureState {
        self.gate.capture_state()
    }

    /// The capture state that coordinates without a painted token are judged by.
    pub fn tokenless_capture_state(&self) -> CaptureState {
        self.gate.state().tokenless_capture_state()
    }

    /// A capture Chrome answered after releasing the tab restored the emulation it began with:
    /// what was written before that answer is lost until a write that began after it.
    pub fn emulation_lost(&self) -> bool {
        let state = self.gate.state();
        state.emulation_dirty && !state.writing()
    }

    /// Taken right before a snapshot capture is requested under this guard.
    pub fn snapshot_mark(&self) -> SnapshotMark {
        let state = self.gate.state();
        SnapshotMark {
            revision: state.spatial_revision,
            generation: state.commit_generation,
        }
    }

    pub fn accepts_mapping(&self, mapping: &str) -> bool {
        let state = self.gate.state();
        !self.gate.retired.load(Ordering::Acquire)
            && !state.writing()
            && state.tokenless_capture_state() == CaptureState::Clear
            && state
                .input_mapping
                .is_some_and(|id| id.to_string() == mapping)
    }

    pub fn accepts_spatial(&self, revision: &str) -> bool {
        self.accepts_spatial_with_clock(revision, Instant::now)
    }

    #[cfg(test)]
    fn accepts_spatial_at(&self, revision: &str, now: Instant) -> bool {
        self.accepts_spatial_with_clock(revision, || now)
    }

    fn accepts_spatial_with_clock(&self, revision: &str, now: impl FnOnce() -> Instant) -> bool {
        let state = self.gate.state();
        !self.gate.retired.load(Ordering::Acquire)
            && !state.writing()
            && state.published_revision != 0
            && state.published_revision == state.spatial_revision
            && state.mapping_until.is_some_and(|until| now() < until)
            && state.published_revision.to_string() == revision
    }

    pub fn view(&self) -> TabView {
        self.gate.state().view.clone()
    }

    /// A frame can disprove the acknowledged size while the resize waits for the runtime.
    pub fn confirm_applied_pane(&self, pane: crate::PaneMetrics) {
        let mut state = self.gate.state();
        if !state.emulation_dirty && state.emulation == EffectiveEmulation::Pane(pane) {
            state.view.applied_pane = Some(pane);
        }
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
        self.settle(EffectiveEmulation::Pane(size), None);
    }

    #[cfg(test)]
    pub fn acknowledge_emulation(&self, emulation: EffectiveEmulation) {
        self.settle(emulation, None);
    }

    /// A tool viewport of this CSS size, written again after a late capture answer dropped it.
    pub fn acknowledge_tool(&self, emulation: EffectiveEmulation, size: (u32, u32)) {
        self.settle(emulation, Some(size));
    }

    /// No device metrics override is in effect any more: the tab shows Chrome's own viewport.
    pub fn acknowledge_default(&self) {
        self.settle(EffectiveEmulation::Unknown, None);
        let mut state = self.guard.gate.state();
        state.overridden = false;
        state.default_view = true;
    }

    /// Only a write that began after Chrome answered every capture it released can undo what
    /// such an answer restored.
    fn settle(&self, emulation: EffectiveEmulation, tool_dims: Option<(u32, u32)>) {
        let mut state = self.guard.gate.state();
        state.set_emulation(emulation);
        state.tool_dims = tool_dims;
        if state.answers == self.answers {
            state.emulation_dirty = false;
        }
    }
}

impl Drop for PaneWrite<'_> {
    fn drop(&mut self) {
        self.guard.gate.state().finish_spatial_write();
        self.guard.gate.wake_spatial();
    }
}

impl Drop for TabGateGuard {
    fn drop(&mut self) {
        let mut state = self.gate.state();
        let spatial = state.spatial_write;
        if spatial {
            state.finish_spatial_write();
        }
        state.holder = None;
        self.gate.released.notify_all();
        drop(state);
        let waker = self
            .gate
            .release_waker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(waker) = waker {
            waker();
        }
        if spatial {
            self.gate.wake_spatial();
        }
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
    hold_tab_for_dispatch_until(target_id, None)
}

/// Like `hold_tab_for_dispatch`, but stops waiting for a busy tab at `deadline` when that comes
/// before the request's own deadline.
pub fn hold_tab_for_dispatch_before(
    target_id: &str,
    deadline: Instant,
) -> Result<TabDispatchHold, String> {
    hold_tab_for_dispatch_until(target_id, Some(deadline))
}

fn hold_tab_for_dispatch_until(
    target_id: &str,
    step_deadline: Option<Instant>,
) -> Result<TabDispatchHold, String> {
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
    if let Some((gate, request_deadline)) = pending {
        if step_deadline.is_some_and(|step| Instant::now() >= step) {
            return Err(
                "the step deadline passed before the tab was taken; nothing was dispatched".into(),
            );
        }
        let step_first = step_deadline.filter(|step| *step < request_deadline);
        let guard = gate
            .acquire(GateUse::Tool, step_first.unwrap_or(request_deadline))
            .map_err(|holder| {
                format!(
                    "the tab stayed busy ({}) until the {} deadline; nothing was dispatched",
                    gate_use_label(holder),
                    if step_first.is_some() {
                        "step"
                    } else {
                        "browser request"
                    }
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
    fn retained_input_survives_a_frame_gap_but_not_a_resize_or_navigation() {
        let gate = Arc::new(TabGate::default());
        let now = Instant::now();
        let publish = || {
            let revision = gate.spatial_revision().unwrap();
            assert!(gate.refresh_mapping(revision, now, now + Duration::from_secs(3)));
            let mut published = None;
            assert!(gate
                .publish_lane(
                    revision,
                    None,
                    true,
                    true,
                    || now,
                    |mapping| {
                        published = mapping;
                        Ok::<_, ()>(true)
                    }
                )
                .unwrap());
            published.unwrap().to_string()
        };
        let resize = |width| {
            let guard = gate.acquire(GateUse::Resize, now).unwrap();
            guard.begin_pane_write().acknowledge(crate::PaneMetrics {
                width,
                height: 400,
                device_scale_factor: Some(1.0),
                zoom: 1.0,
            });
        };
        let accepts = |id: &str| {
            gate.acquire(GateUse::Input, now)
                .unwrap()
                .accepts_mapping(id)
        };
        resize(800);
        let before = publish();
        gate.invalidate_spatial_for(SpatialChange::MappingExpired);
        gate.invalidate_spatial_for(SpatialChange::StreamReleased);
        gate.invalidate_spatial_for(SpatialChange::StreamReserved);
        assert!(accepts(&before));
        assert_eq!(publish(), before);
        resize(600);
        assert!(
            !accepts(&before),
            "the resize has not reached the viewer yet"
        );
        let after = publish();
        assert!(accepts(&after));
        assert!(!accepts(&before));
        gate.invalidate_spatial_at(SystemTime::now());
        assert!(!accepts(&after));
        let next = publish();
        assert!(accepts(&next));
        let revision = gate.spatial_revision().unwrap();
        assert!(gate
            .with_publication(
                revision,
                false,
                true,
                || now,
                |allowed| {
                    assert!(!allowed);
                    Ok::<_, ()>(true)
                }
            )
            .unwrap());
        assert!(
            !accepts(&next),
            "display-only publication retires the mapping"
        );
    }

    #[test]
    fn published_spatial_token_hard_expires_independent_of_stream_polling() {
        let gate = Arc::new(TabGate::default());
        gate.invalidate_spatial();
        let rev = gate.display_revision();
        let now = Instant::now();
        let deadline = now + Duration::from_secs(3);
        assert!(!gate.publish_recent_spatial(rev));
        assert!(gate.refresh_mapping(rev, Instant::now(), deadline));
        assert!(gate.publish_recent_spatial(rev));
        let guard = gate.acquire(GateUse::Input, now).unwrap();
        assert!(guard.accepts_spatial_at(&rev.to_string(), now));
        assert!(!guard.accepts_spatial_at(&rev.to_string(), deadline));
        assert!(!guard.accepts_spatial_at(&rev.to_string(), deadline + Duration::from_secs(1)));
    }

    #[test]
    fn spatial_changes_record_why_each_revision_advanced() {
        let gate = Arc::new(TabGate::default());
        let resize = gate.acquire(GateUse::Resize, Instant::now()).unwrap();
        let write = resize.begin_pane_write();
        write.acknowledge(crate::PaneMetrics {
            width: 649,
            height: 499,
            device_scale_factor: Some(1.8),
            zoom: 1.0,
        });
        drop(write);
        drop(resize);
        gate.invalidate_spatial_at(SystemTime::now());
        let changes = gate.spatial_changes();
        assert_eq!(
            changes
                .iter()
                .map(|(_, reason)| *reason)
                .collect::<Vec<_>>(),
            [
                SpatialChange::WriteStarted,
                SpatialChange::Emulation,
                SpatialChange::WriteFinished,
                SpatialChange::PageTransition,
            ]
        );
        assert!(changes.windows(2).all(|pair| pair[0].0 < pair[1].0));
        assert_eq!(changes.last().unwrap().0, gate.display_revision());
        for _ in 0..SPATIAL_CHANGE_LOG {
            gate.invalidate_spatial();
        }
        let changes = gate.spatial_changes();
        assert_eq!(changes.len(), SPATIAL_CHANGE_LOG);
        assert!(changes
            .iter()
            .all(|(_, reason)| *reason == SpatialChange::Reset));
        assert_eq!(changes.last().unwrap().0, gate.display_revision());
    }

    #[test]
    fn a_capture_retires_the_token_and_authorizes_nothing_until_chrome_answers() {
        let gate = Arc::new(TabGate::default());
        let pane = crate::PaneMetrics {
            width: 649,
            height: 499,
            device_scale_factor: Some(1.8),
            zoom: 1.0,
        };
        gate.set_effective_emulation(EffectiveEmulation::Pane(pane));
        let painted = gate.display_revision();
        let mapped = || Instant::now() + Duration::from_secs(3);
        assert!(gate.refresh_mapping(painted, Instant::now(), mapped()));
        assert!(gate.publish_recent_spatial(painted));
        let accepts = |token: u64| {
            let input = gate.acquire(GateUse::Input, Instant::now()).unwrap();
            input.accepts_spatial(&token.to_string())
        };
        assert!(accepts(painted));

        let frame = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        assert!(frame.begin_capture(painted));
        let capturing = gate.display_revision();
        assert_ne!(capturing, painted);
        assert_eq!(gate.spatial_revision(), None);
        assert!(!gate.refresh_mapping(capturing, Instant::now(), mapped()));
        assert!(!gate.publish_spatial(capturing));
        let answered = frame.finish_capture().unwrap();
        drop(frame);
        assert!(answered > capturing);
        assert_eq!(gate.spatial_revision(), Some(answered));
        assert_eq!(
            gate.effective_emulation(answered),
            EffectiveEmulation::Pane(pane),
            "an answer while the tab was held keeps the pane"
        );
        assert!(
            !accepts(painted),
            "the painted token never survives a capture"
        );
        assert!(!accepts(answered));
        assert!(gate.refresh_mapping(answered, Instant::now(), mapped()));
        assert!(gate.publish_recent_spatial(answered));
        assert!(accepts(answered));

        let frame = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        assert!(frame.begin_capture(answered));
        let (answer, replied) = std::sync::mpsc::channel::<()>();
        frame.leave_capture_pending(Box::new(move || match replied.try_recv() {
            Ok(()) => Poll::Ready(()),
            Err(_) => Poll::Pending,
        }));
        drop(frame);
        let tool = gate.acquire(GateUse::Tool, Instant::now()).unwrap();
        drop(tool);
        let released = gate.display_revision();
        for _ in 0..3 {
            let input = gate.acquire(GateUse::Input, Instant::now()).unwrap();
            assert_eq!(input.capture_state(), CaptureState::Pending);
        }
        assert_eq!(gate.settle_capture(Instant::now()), CaptureState::Pending);
        assert_eq!(gate.spatial_revision(), None);
        assert_eq!(
            gate.effective_emulation(released),
            EffectiveEmulation::Unknown
        );
        assert!(!gate.refresh_mapping(released, Instant::now(), mapped()));
        assert!(!gate.publish_spatial(released));
        assert!(!gate.mapping_is_recent(released, Instant::now()));
        assert!(gate.spatial_since(released).is_none());
        assert!(!accepts(answered));
        answer.send(()).unwrap();
        assert_eq!(
            gate.capture_state(),
            CaptureState::Pending,
            "queries never settle"
        );
        assert_eq!(gate.settle_capture(Instant::now()), CaptureState::Clear);
        let confirmed = gate.spatial_revision().unwrap();
        assert!(confirmed > released);
        assert_eq!(
            gate.spatial_changes().last(),
            Some(&(confirmed, SpatialChange::CaptureFinished))
        );
        assert_eq!(
            gate.effective_emulation(confirmed),
            EffectiveEmulation::Unknown,
            "a late answer may have restored another emulation: the pane is applied again"
        );
    }

    #[test]
    fn a_capture_starts_only_from_the_raster_it_was_planned_for() {
        let gate = Arc::new(TabGate::default());
        gate.invalidate_spatial();
        let planned = gate.display_revision();
        let frame = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        gate.invalidate_spatial_at(SystemTime::now());
        let changes = gate.spatial_changes();
        assert!(
            !frame.begin_capture(planned),
            "a root commit after planning"
        );
        assert_eq!(
            gate.spatial_changes(),
            changes,
            "nothing started, no token changed"
        );
        assert_eq!(gate.capture_state(), CaptureState::Clear);
        let current = gate.display_revision();
        assert!(frame.begin_capture(current));
        assert!(
            !frame.begin_capture(gate.display_revision()),
            "one capture at a time"
        );
        drop(frame);
        let resize = gate.acquire(GateUse::Resize, Instant::now()).unwrap();
        let write = resize.begin_pane_write();
        assert!(
            !resize.begin_capture(gate.display_revision()),
            "never during a write"
        );
        drop(write);
    }

    #[test]
    fn an_unresolved_capture_stays_unresolved_until_a_late_answer_or_a_new_gate() {
        let gate = Arc::new(TabGate::default());
        let pane = crate::PaneMetrics {
            width: 649,
            height: 499,
            device_scale_factor: Some(1.8),
            zoom: 1.0,
        };
        let resize = gate.acquire(GateUse::Resize, Instant::now()).unwrap();
        resize.begin_pane_write().acknowledge(pane);
        resize.update_view(|view| view.applied_pane = Some(pane));
        drop(resize);
        let start = Instant::now();
        let frame = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        assert!(frame.begin_capture(gate.display_revision()));
        let late = Arc::new(std::sync::atomic::AtomicBool::new(false));
        frame.leave_capture_pending(Box::new({
            let late = late.clone();
            move || {
                if late.load(Ordering::Acquire) {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }
        }));
        drop(frame);
        let almost = start + CAPTURE_CONFIRMATION - Duration::from_millis(50);
        assert_eq!(gate.settle_capture(almost), CaptureState::Pending);
        let expired = Instant::now() + CAPTURE_CONFIRMATION;
        assert_eq!(gate.settle_capture(expired), CaptureState::Unresolved);
        let unresolved = gate.display_revision();
        assert_eq!(
            gate.spatial_changes().last(),
            Some(&(unresolved, SpatialChange::CaptureUnresolved))
        );
        for later in 1..=5 {
            let at = expired + Duration::from_secs(later * 60);
            assert_eq!(gate.settle_capture(at), CaptureState::Unresolved);
            let input = gate.acquire(GateUse::Input, Instant::now()).unwrap();
            assert_eq!(input.capture_state(), CaptureState::Unresolved);
            drop(input);
            assert_eq!(gate.spatial_revision(), None);
            assert!(!gate.refresh_mapping(
                unresolved,
                Instant::now(),
                Instant::now() + Duration::from_secs(3)
            ));
            assert!(!gate.publish_spatial(unresolved));
        }
        assert_eq!(
            gate.display_revision(),
            unresolved,
            "marked unresolved once"
        );
        let resize = gate.acquire(GateUse::Resize, Instant::now()).unwrap();
        resize.begin_pane_write().acknowledge(pane);
        drop(resize);
        assert_eq!(
            gate.spatial_revision(),
            None,
            "a pane write cannot resolve it"
        );
        assert_eq!(gate.capture_state(), CaptureState::Unresolved);

        late.store(true, Ordering::Release);
        assert_eq!(gate.settle_capture(Instant::now()), CaptureState::Clear);
        let recovered = gate.spatial_revision().unwrap();
        assert_eq!(
            gate.effective_emulation(recovered),
            EffectiveEmulation::Unknown
        );
        let resize = gate.acquire(GateUse::Resize, Instant::now()).unwrap();
        assert_eq!(
            resize.view().applied_pane,
            None,
            "the pane is applied again"
        );
        resize.begin_pane_write().acknowledge(pane);
        drop(resize);
        let verified = gate.spatial_revision().unwrap();
        assert_eq!(
            gate.effective_emulation(verified),
            EffectiveEmulation::Pane(pane)
        );
        assert!(gate.refresh_mapping(
            verified,
            Instant::now(),
            Instant::now() + Duration::from_secs(3)
        ));
        assert!(gate.publish_recent_spatial(verified));

        let frame = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        assert!(frame.begin_capture(verified));
        frame.lose_capture();
        drop(frame);
        assert_eq!(gate.capture_state(), CaptureState::Unresolved);
        assert_eq!(
            gate.settle_capture(Instant::now() + Duration::from_secs(3600)),
            CaptureState::Unresolved,
            "a lost answer can only be resolved by a new gate"
        );
        let replacement = TabGate::default();
        assert_eq!(replacement.capture_state(), CaptureState::Clear);
    }

    #[test]
    fn a_snapshot_verifies_the_view_for_tokenless_coordinates_without_a_stream_or_a_scale_factor() {
        let gate = Arc::new(TabGate::default());
        let pane = crate::PaneMetrics {
            width: 640,
            height: 480,
            device_scale_factor: None,
            zoom: 1.0,
        };
        let resize = gate.acquire(GateUse::Resize, Instant::now()).unwrap();
        resize.begin_pane_write().acknowledge(pane);
        drop(resize);
        let answered = released_capture(&gate);
        answered.store(true, Ordering::Release);
        assert_eq!(gate.settle_capture(Instant::now()), CaptureState::Clear);
        assert_eq!(tokenless(&gate), CaptureState::Pending);
        let frame = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        let mark = frame.snapshot_mark();
        gate.snapshot_published(mark, (640, 480), (640.0, 480.0));
        drop(frame);
        assert_eq!(
            tokenless(&gate),
            CaptureState::Pending,
            "Chrome may still show the metrics its late answer restored"
        );
        let frame = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        frame.begin_pane_write().acknowledge(pane);
        let mark = frame.snapshot_mark();
        gate.snapshot_published(mark, (500, 480), (500.0, 480.0));
        assert_eq!(
            frame.tokenless_capture_state(),
            CaptureState::Pending,
            "another size"
        );
        let mark = frame.snapshot_mark();
        frame.begin_pane_write().acknowledge(crate::PaneMetrics {
            width: 500,
            ..pane
        });
        gate.snapshot_published(mark, (640, 480), (640.0, 480.0));
        assert_eq!(
            frame.tokenless_capture_state(),
            CaptureState::Pending,
            "the view changed while the snapshot ran"
        );
        frame.begin_pane_write().acknowledge(pane);
        let mark = frame.snapshot_mark();
        gate.snapshot_published(mark, (1280, 960), (640.0, 480.0));
        assert_eq!(frame.tokenless_capture_state(), CaptureState::Clear);
        drop(frame);

        gate.invalidate_spatial_for_same_document(SystemTime::now());
        assert_eq!(tokenless(&gate), CaptureState::Pending);
        let frame = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        let mark = frame.snapshot_mark();
        gate.invalidate_spatial_for_same_document(SystemTime::now());
        gate.snapshot_published(mark, (640, 480), (640.0, 480.0));
        assert_eq!(
            frame.tokenless_capture_state(),
            CaptureState::Pending,
            "requested before the second commit"
        );
        let mark = frame.snapshot_mark();
        gate.snapshot_published(mark, (640, 480), (640.0, 480.0));
        assert_eq!(frame.tokenless_capture_state(), CaptureState::Clear);
        drop(frame);
        assert!(
            gate.awaits_post_commit_capture(),
            "a snapshot never lets screencast frames mint a token"
        );
    }

    #[test]
    fn a_stream_frame_of_the_written_pane_verifies_the_view_without_a_scale_factor() {
        let gate = Arc::new(TabGate::default());
        let pane = crate::PaneMetrics {
            width: 640,
            height: 480,
            device_scale_factor: None,
            zoom: 1.0,
        };
        let resize = gate.acquire(GateUse::Resize, Instant::now()).unwrap();
        resize.begin_pane_write().acknowledge(pane);
        drop(resize);
        let answered = released_capture(&gate);
        answered.store(true, Ordering::Release);
        assert_eq!(gate.settle_capture(Instant::now()), CaptureState::Clear);
        let unwritten = gate.display_revision();
        gate.verify_geometry(unwritten, (640.0, 480.0));
        assert_eq!(tokenless(&gate), CaptureState::Pending);
        let resize = gate.acquire(GateUse::Resize, Instant::now()).unwrap();
        resize.begin_pane_write().acknowledge(pane);
        drop(resize);
        let written = gate.spatial_revision().unwrap();
        gate.verify_geometry(written, (600.0, 480.0));
        assert_eq!(tokenless(&gate), CaptureState::Pending);
        gate.verify_geometry(unwritten, (640.0, 480.0));
        assert_eq!(tokenless(&gate), CaptureState::Pending, "an older revision");
        gate.verify_geometry(written, (641.0, 479.0));
        assert_eq!(tokenless(&gate), CaptureState::Clear);
    }

    #[test]
    fn a_tool_viewport_written_again_pins_its_size() {
        let (gate, _) = published_pane();
        let answered = released_capture(&gate);
        answered.store(true, Ordering::Release);
        assert_eq!(gate.settle_capture(Instant::now()), CaptureState::Clear);
        let tool = EffectiveEmulation::ToolContext {
            dpr: 1.0,
        };
        let resize = gate.acquire(GateUse::Resize, Instant::now()).unwrap();
        resize.begin_pane_write().acknowledge_tool(tool, (500, 400));
        drop(resize);
        let restored = gate.spatial_revision().unwrap();
        assert_eq!(gate.tool_dims(restored), Some((500, 400)));
        gate.set_effective_emulation(EffectiveEmulation::ToolContext {
            dpr: 2.0,
        });
        let rewritten = gate.display_revision();
        assert_eq!(
            gate.tool_dims(rewritten),
            None,
            "a later tool write sets a size the gate does not know"
        );
    }

    fn released_capture(gate: &Arc<TabGate>) -> Arc<std::sync::atomic::AtomicBool> {
        let answered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let frame = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        assert!(frame.begin_capture(gate.display_revision()));
        frame.leave_capture_pending(Box::new({
            let answered = answered.clone();
            move || {
                if answered.load(Ordering::Acquire) {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }
        }));
        drop(frame);
        answered
    }

    #[test]
    fn tokenless_coordinates_wait_for_a_verified_frame_after_a_late_capture_answer() {
        let gate = Arc::new(TabGate::default());
        let pane = crate::PaneMetrics {
            width: 649,
            height: 499,
            device_scale_factor: Some(1.8),
            zoom: 1.0,
        };
        let resize = gate.acquire(GateUse::Resize, Instant::now()).unwrap();
        resize.begin_pane_write().acknowledge(pane);
        drop(resize);
        let states = |gate: &Arc<TabGate>| {
            let input = gate.acquire(GateUse::Input, Instant::now()).unwrap();
            (input.capture_state(), input.tokenless_capture_state())
        };
        assert_eq!(states(&gate), (CaptureState::Clear, CaptureState::Clear));

        let answered = released_capture(&gate);
        assert_eq!(
            states(&gate),
            (CaptureState::Pending, CaptureState::Pending)
        );
        assert_eq!(
            gate.settle_capture(Instant::now() + CAPTURE_CONFIRMATION),
            CaptureState::Unresolved
        );
        assert_eq!(
            states(&gate),
            (CaptureState::Unresolved, CaptureState::Unresolved)
        );
        answered.store(true, Ordering::Release);
        assert_eq!(gate.settle_capture(Instant::now()), CaptureState::Clear);
        assert_eq!(
            states(&gate),
            (CaptureState::Clear, CaptureState::Pending),
            "the late answer may have restored another view: only tokens are judged"
        );

        let resize = gate.acquire(GateUse::Resize, Instant::now()).unwrap();
        resize.begin_pane_write().acknowledge(pane);
        drop(resize);
        let applied = gate.spatial_revision().unwrap();
        assert_eq!(
            states(&gate).1,
            CaptureState::Pending,
            "an applied pane is not yet a verified frame"
        );
        assert!(
            !gate.publish_recent_spatial(applied),
            "no fresh layout sample"
        );
        assert_eq!(states(&gate).1, CaptureState::Pending);
        assert!(gate.refresh_mapping(
            applied,
            Instant::now(),
            Instant::now() + Duration::from_secs(3)
        ));
        assert!(gate.publish_recent_spatial(applied));
        assert_eq!(states(&gate), (CaptureState::Clear, CaptureState::Clear));

        let answered = released_capture(&gate);
        answered.store(true, Ordering::Release);
        assert_eq!(gate.settle_capture(Instant::now()), CaptureState::Clear);
        assert_eq!(
            states(&gate).1,
            CaptureState::Pending,
            "every late answer needs a verified frame again"
        );
        assert_eq!(
            TabGate::default().capture_state(),
            CaptureState::Clear,
            "a reopened tab starts verified"
        );
    }

    #[test]
    fn a_tool_emulation_lost_to_a_late_capture_answer_is_reported_until_written_again() {
        let gate = Arc::new(TabGate::default());
        let pane = crate::PaneMetrics {
            width: 649,
            height: 499,
            device_scale_factor: Some(1.8),
            zoom: 1.0,
        };
        let resize = gate.acquire(GateUse::Resize, Instant::now()).unwrap();
        resize.begin_pane_write().acknowledge(pane);
        assert!(!resize.emulation_lost());
        drop(resize);
        let answered = released_capture(&gate);
        gate.set_effective_emulation(EffectiveEmulation::ToolContext {
            dpr: 1.0,
        });
        let lost = |gate: &Arc<TabGate>| {
            gate.acquire(GateUse::Resize, Instant::now())
                .unwrap()
                .emulation_lost()
        };
        assert!(
            !lost(&gate),
            "nothing is lost while the capture is outstanding"
        );
        answered.store(true, Ordering::Release);
        assert_eq!(gate.settle_capture(Instant::now()), CaptureState::Clear);
        assert_eq!(
            gate.effective_emulation(gate.display_revision()),
            EffectiveEmulation::Unknown
        );
        assert!(
            lost(&gate),
            "Chrome restored the emulation the capture began with"
        );
        let resize = gate.acquire(GateUse::Resize, Instant::now()).unwrap();
        let write = resize.begin_pane_write();
        assert!(
            !resize.emulation_lost(),
            "never during the write that restores it"
        );
        write.acknowledge_emulation(EffectiveEmulation::ToolContext {
            dpr: 1.0,
        });
        drop(write);
        assert!(!resize.emulation_lost());
        drop(resize);
        let restored = gate.spatial_revision().unwrap();
        assert_eq!(
            gate.effective_emulation(restored),
            EffectiveEmulation::ToolContext {
                dpr: 1.0
            }
        );
    }

    fn published_pane() -> (Arc<TabGate>, u64) {
        let gate = Arc::new(TabGate::default());
        let resize = gate.acquire(GateUse::Resize, Instant::now()).unwrap();
        resize.begin_pane_write().acknowledge(crate::PaneMetrics {
            width: 649,
            height: 499,
            device_scale_factor: Some(1.8),
            zoom: 1.0,
        });
        drop(resize);
        let painted = gate.spatial_revision().unwrap();
        assert!(gate.refresh_mapping(
            painted,
            Instant::now(),
            Instant::now() + Duration::from_secs(3)
        ));
        assert!(gate.publish_recent_spatial(painted));
        (gate, painted)
    }

    fn tokenless(gate: &Arc<TabGate>) -> CaptureState {
        gate.acquire(GateUse::Input, Instant::now())
            .unwrap()
            .tokenless_capture_state()
    }

    #[test]
    fn a_new_document_that_lost_the_pane_invalidates_the_resize_cache_once() {
        let (gate, painted) = published_pane();
        let pane = gate.applied_pane().unwrap();
        gate.invalidate_spatial_at(SystemTime::now());
        let current = gate.display_revision();
        gate.verify_geometry(painted, (800.0, 457.0));
        assert_eq!(gate.applied_pane(), Some(pane), "ignore a stale frame");
        gate.verify_geometry(current, (800.0, 457.0));
        assert_eq!(
            gate.applied_pane(),
            None,
            "the cached resize is no longer true"
        );
        assert_eq!(tokenless(&gate), CaptureState::Pending);

        let resize = gate.acquire(GateUse::Resize, Instant::now()).unwrap();
        assert_eq!(resize.view().applied_pane, None);
        resize.begin_pane_write().acknowledge(pane);
        drop(resize);
        let restored = gate.display_revision();
        gate.verify_geometry(restored, (800.0, 457.0));
        assert_eq!(
            gate.applied_pane(),
            Some(pane),
            "do not loop on a bad surface"
        );
        assert_eq!(tokenless(&gate), CaptureState::Pending);
        gate.verify_geometry(restored, (649.0, 499.0));
        assert_eq!(tokenless(&gate), CaptureState::Clear);
        let now = Instant::now();
        assert!(gate.refresh_mapping(restored, now, now + Duration::from_secs(3)));
        assert!(gate.publish_recent_spatial(restored));
        let input = gate.acquire(GateUse::Input, now).unwrap();
        assert!(input.accepts_mapping(&restored.to_string()));
        assert!(input.accepts_spatial(&restored.to_string()));
        assert!(!input.accepts_mapping(&painted.to_string()));
        assert!(!input.accepts_spatial(&painted.to_string()));
    }

    #[test]
    fn navigation_during_a_resize_still_checks_the_resulting_pane() {
        let (gate, _) = published_pane();
        let pane = gate.applied_pane().unwrap();
        let resize = gate.acquire(GateUse::Resize, Instant::now()).unwrap();
        let write = resize.begin_pane_write();
        gate.invalidate_spatial_at(SystemTime::now());
        write.acknowledge(pane);
        drop(write);
        resize.update_view(|view| view.applied_pane = None);
        gate.verify_geometry(gate.display_revision(), (800.0, 457.0));
        resize.confirm_applied_pane(pane);
        assert_eq!(resize.view().applied_pane, None);
        drop(resize);
        assert_eq!(gate.applied_pane(), None);
    }

    #[test]
    fn a_late_surface_change_after_a_matching_navigation_frame_wakes_pane_sync() {
        let (gate, _) = published_pane();
        gate.invalidate_spatial_at(SystemTime::now());
        gate.verify_geometry(gate.display_revision(), (649.0, 499.0));
        gate.invalidate_spatial_for(SpatialChange::FrameResized);
        let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        gate.set_spatial_waker(Some(Arc::new({
            let wakes = wakes.clone();
            move || {
                wakes.fetch_add(1, Ordering::Relaxed);
            }
        })));
        let changed = gate.display_revision();
        gate.verify_geometry(changed, (800.0, 457.0));
        assert_eq!(gate.applied_pane(), None);
        assert_eq!(wakes.load(Ordering::Relaxed), 1);
        assert!(!gate.publish_recent_spatial(changed));
    }

    #[test]
    fn navigation_keeps_a_matching_pane_and_never_replaces_a_tool_viewport() {
        let (gate, _) = published_pane();
        let pane = gate.applied_pane().unwrap();
        gate.invalidate_spatial_at(SystemTime::now());
        gate.verify_geometry(gate.display_revision(), (650.0, 498.0));
        assert_eq!(gate.applied_pane(), Some(pane));
        assert_eq!(tokenless(&gate), CaptureState::Clear);

        let tool = EffectiveEmulation::ToolTabDevice {
            dpr: 2.0,
        };
        gate.set_effective_emulation(tool);
        gate.invalidate_spatial_at(SystemTime::now());
        let current = gate.display_revision();
        gate.verify_geometry(current, (800.0, 457.0));
        assert_eq!(gate.effective_emulation(current), tool);
        assert_eq!(tokenless(&gate), CaptureState::Clear);
    }

    #[test]
    fn a_frame_stamped_after_a_same_document_commit_mints_nothing_before_a_post_commit_capture() {
        let (gate, painted) = published_pane();
        let mapped = || Instant::now() + Duration::from_secs(3);
        let observed = SystemTime::now();
        gate.invalidate_spatial_for_same_document(observed);
        let fenced = gate.display_revision();
        let delayed = observed + Duration::from_millis(400);
        assert_eq!(
            gate.admit_surface(Some(delayed), None, false, &Mutex::new(0), None)
                .0
                .map(|(revision, _)| revision),
            Some(fenced),
            "a frame stamped long after the commit is still shown"
        );
        assert!(gate.refresh_mapping(fenced, Instant::now(), mapped()));
        assert!(
            !gate.publish_recent_spatial(fenced),
            "its stamp does not prove that its pixels follow the commit"
        );
        assert_eq!(tokenless(&gate), CaptureState::Pending);
        let frame = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        let mark = frame.snapshot_mark();
        assert_eq!(mark.revision, fenced);
        assert!(
            frame.begin_qualifying_capture(mark, true),
            "requested after the commit was observed"
        );
        let qualified = frame.finish_capture().expect("an undisturbed capture");
        drop(frame);
        assert_eq!(
            tokenless(&gate),
            CaptureState::Pending,
            "until a viewer takes its frame"
        );
        assert!(gate.refresh_mapping(qualified, Instant::now(), mapped()));
        assert!(gate.publish_post_commit(qualified, mark.generation, true));
        assert_eq!(tokenless(&gate), CaptureState::Clear);
        let input = gate.acquire(GateUse::Input, Instant::now()).unwrap();
        assert!(input.accepts_spatial(&qualified.to_string()));
        assert!(!input.accepts_spatial(&fenced.to_string()));
        assert!(!input.accepts_spatial(&painted.to_string()));
    }

    #[test]
    fn two_same_document_commits_around_a_capture_keep_the_token_fenced() {
        let (gate, _) = published_pane();
        let mapped = || Instant::now() + Duration::from_secs(3);
        let frame = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        assert!(frame.begin_qualifying_capture(frame.snapshot_mark(), true));
        gate.invalidate_spatial_for_same_document(SystemTime::now());
        assert_eq!(
            frame.finish_capture(),
            None,
            "requested before the commit was observed"
        );
        drop(frame);

        let frame = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        assert!(frame.begin_qualifying_capture(frame.snapshot_mark(), true));
        gate.invalidate_spatial_for_same_document(SystemTime::now());
        assert_eq!(
            frame.finish_capture(),
            None,
            "a second commit while the capture runs"
        );
        drop(frame);
        let after = gate.spatial_revision().unwrap();
        assert!(gate.refresh_mapping(after, Instant::now(), mapped()));
        assert!(
            !gate.publish_recent_spatial(after),
            "the second commit still awaits a capture of its own"
        );
        assert_eq!(tokenless(&gate), CaptureState::Pending);

        let frame = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        let mark = frame.snapshot_mark();
        assert_eq!(mark.revision, after);
        assert!(frame.begin_qualifying_capture(mark, true));
        let qualified = frame
            .finish_capture()
            .expect("requested after both commits");
        drop(frame);
        assert!(gate.refresh_mapping(qualified, Instant::now(), mapped()));
        assert!(gate.publish_post_commit(qualified, mark.generation, true));
        assert_eq!(tokenless(&gate), CaptureState::Clear);
    }

    #[test]
    fn a_qualifying_capture_answer_alone_lifts_no_fence_until_its_frame_is_published() {
        let (gate, _) = published_pane();
        gate.invalidate_spatial_for_same_document(SystemTime::now());
        let frame = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        let mark = frame.snapshot_mark();
        assert!(frame.begin_qualifying_capture(mark, true));
        let answered = frame.finish_capture().expect("an undisturbed capture");
        drop(frame);
        assert!(
            gate.awaits_post_commit_capture(),
            "Chrome's answer is not a frame a viewer received"
        );
        assert_eq!(tokenless(&gate), CaptureState::Pending);
        assert!(gate.refresh_mapping(
            answered,
            Instant::now(),
            Instant::now() + Duration::from_secs(3)
        ));
        assert!(
            !gate.publish_recent_spatial(answered),
            "no screencast frame mints a token before the post-commit frame is published"
        );
        assert!(gate.publish_post_commit(answered, mark.generation, true));
        assert_eq!(tokenless(&gate), CaptureState::Clear);
        assert!(!gate.awaits_post_commit_capture());
    }

    #[test]
    fn only_the_published_frame_of_an_undisturbed_post_commit_capture_opens_the_fence() {
        let mapped = || Instant::now() + Duration::from_secs(3);
        let qualify = |gate: &Arc<TabGate>| {
            let frame = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
            let mark = frame.snapshot_mark();
            assert!(frame.begin_qualifying_capture(mark, true));
            let answered = frame.finish_capture().unwrap();
            assert!(gate.refresh_mapping(answered, Instant::now(), mapped()));
            (answered, mark.generation)
        };

        let (gate, _) = published_pane();
        gate.invalidate_spatial_for_same_document(SystemTime::now());
        let (answered, generation) = qualify(&gate);
        gate.invalidate_spatial_for_same_document(SystemTime::now());
        assert!(
            !gate.publish_post_commit(answered, generation, true),
            "a later commit supersedes the capture"
        );
        let (answered, generation) = qualify(&gate);
        assert!(!gate.publish_post_commit(answered, generation + 1, true));
        gate.invalidate_spatial_for(SpatialChange::FrameResized);
        assert!(
            !gate.publish_post_commit(answered, generation, true),
            "the view changed after the answer"
        );
        assert!(gate.awaits_post_commit_capture());

        let frame = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        let mark = frame.snapshot_mark();
        assert!(frame.begin_qualifying_capture(mark, true));
        frame.finish_refused_capture();
        drop(frame);
        let refused = gate.spatial_revision().unwrap();
        assert!(gate.refresh_mapping(refused, Instant::now(), mapped()));
        assert!(
            !gate.publish_post_commit(refused, mark.generation, true),
            "an answer without pixels qualifies nothing"
        );

        let frame = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        let mark = frame.snapshot_mark();
        assert!(frame.begin_capture(mark.revision));
        let sharp = frame.finish_capture().unwrap();
        drop(frame);
        assert!(gate.refresh_mapping(sharp, Instant::now(), mapped()));
        assert!(
            !gate.publish_post_commit(sharp, mark.generation, true),
            "only a capture planned as a qualification qualifies"
        );

        let (answered, generation) = qualify(&gate);
        let expired = gate.state().mapping_until;
        gate.state().mapping_until = Some(Instant::now());
        assert!(
            !gate.publish_post_commit(answered, generation, true),
            "an interactive frame needs a live mapping"
        );
        assert_eq!(tokenless(&gate), CaptureState::Pending);
        assert!(
            gate.publish_post_commit(answered, generation, false),
            "a display-only frame opens the fence"
        );
        gate.state().mapping_until = expired;
        assert_eq!(tokenless(&gate), CaptureState::Clear);
        assert!(!gate.awaits_post_commit_capture());
        assert!(
            gate.publish_post_commit(answered, generation, true),
            "another viewer takes the same frame"
        );
        assert!(gate
            .acquire(GateUse::Input, Instant::now())
            .unwrap()
            .accepts_spatial(&answered.to_string()));
    }

    #[test]
    fn a_qualifying_capture_planned_before_a_commit_never_starts() {
        let (gate, _) = published_pane();
        let frame = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        let mark = frame.snapshot_mark();
        gate.invalidate_spatial_for_same_document(SystemTime::now());
        assert!(
            !frame.begin_qualifying_capture(mark, false),
            "the page sampled after the mark may belong to the earlier commit"
        );
        assert_eq!(frame.capture_state(), CaptureState::Clear);
        let mark = frame.snapshot_mark();
        assert!(frame.begin_qualifying_capture(mark, false));
        assert!(frame.finish_capture().is_some());
    }

    #[test]
    fn a_late_answer_to_a_capture_that_changed_no_emulation_needs_no_new_verification() {
        let gate = Arc::new(TabGate::default());
        gate.invalidate_spatial();
        let answered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let frame = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        let mark = frame.snapshot_mark();
        assert!(frame.begin_qualifying_capture(mark, false));
        frame.leave_capture_pending(Box::new({
            let answered = answered.clone();
            move || {
                if answered.load(Ordering::Acquire) {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }
        }));
        drop(frame);
        assert_eq!(tokenless(&gate), CaptureState::Pending);
        answered.store(true, Ordering::Release);
        assert_eq!(gate.settle_capture(Instant::now()), CaptureState::Clear);
        assert_eq!(tokenless(&gate), CaptureState::Clear);
        assert!(!gate
            .acquire(GateUse::Resize, Instant::now())
            .unwrap()
            .emulation_lost());

        let frame = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        let mark = frame.snapshot_mark();
        assert!(frame.begin_qualifying_capture(mark, false));
        frame.lose_capture();
        drop(frame);
        assert_eq!(
            gate.capture_state(),
            CaptureState::Clear,
            "a lost answer of such a capture cannot have changed the view"
        );

        let resize = gate.acquire(GateUse::Resize, Instant::now()).unwrap();
        resize.begin_pane_write().acknowledge(crate::PaneMetrics {
            width: 640,
            height: 480,
            device_scale_factor: None,
            zoom: 1.0,
        });
        drop(resize);
        let answered = released_unclipped(&gate);
        answered.store(true, Ordering::Release);
        assert_eq!(gate.settle_capture(Instant::now()), CaptureState::Clear);
        assert_eq!(
            tokenless(&gate),
            CaptureState::Pending,
            "with a device metrics override even an unclipped capture restores older metrics"
        );
        assert!(gate
            .acquire(GateUse::Resize, Instant::now())
            .unwrap()
            .emulation_lost());
    }

    fn released_unclipped(gate: &Arc<TabGate>) -> Arc<std::sync::atomic::AtomicBool> {
        let answered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let frame = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        let mark = frame.snapshot_mark();
        assert!(frame.begin_qualifying_capture(mark, false));
        frame.leave_capture_pending(Box::new({
            let answered = answered.clone();
            move || {
                if answered.load(Ordering::Acquire) {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }
        }));
        drop(frame);
        answered
    }

    #[test]
    fn clearing_the_override_after_a_late_answer_lets_the_default_view_verify() {
        let gate = Arc::new(TabGate::default());
        gate.set_effective_emulation(EffectiveEmulation::Unknown);
        let answered = released_unclipped(&gate);
        answered.store(true, Ordering::Release);
        assert_eq!(gate.settle_capture(Instant::now()), CaptureState::Clear);
        let unwritten = gate.display_revision();
        gate.verify_geometry(unwritten, (800.0, 600.0));
        assert_eq!(tokenless(&gate), CaptureState::Pending);
        let resize = gate.acquire(GateUse::Resize, Instant::now()).unwrap();
        assert!(resize.emulation_lost());
        resize.begin_pane_write().acknowledge_default();
        assert!(!resize.emulation_lost());
        drop(resize);
        let restored = gate.spatial_revision().unwrap();
        gate.verify_geometry(unwritten, (800.0, 600.0));
        assert_eq!(tokenless(&gate), CaptureState::Pending, "an older revision");
        gate.verify_geometry(restored, (800.0, 600.0));
        assert_eq!(tokenless(&gate), CaptureState::Clear);

        let answered = released_unclipped(&gate);
        answered.store(true, Ordering::Release);
        assert_eq!(gate.settle_capture(Instant::now()), CaptureState::Clear);
        assert_eq!(
            tokenless(&gate),
            CaptureState::Clear,
            "no override is in effect any more"
        );
    }

    #[test]
    fn a_snapshot_of_the_same_aspect_does_not_verify_a_pane_without_a_scale_factor_by_its_raster_alone(
    ) {
        let gate = Arc::new(TabGate::default());
        let pane = crate::PaneMetrics {
            width: 640,
            height: 480,
            device_scale_factor: None,
            zoom: 1.0,
        };
        let resize = gate.acquire(GateUse::Resize, Instant::now()).unwrap();
        resize.begin_pane_write().acknowledge(pane);
        drop(resize);
        let answered = released_capture(&gate);
        answered.store(true, Ordering::Release);
        assert_eq!(gate.settle_capture(Instant::now()), CaptureState::Clear);
        let frame = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        frame.begin_pane_write().acknowledge(pane);
        let mark = frame.snapshot_mark();
        gate.snapshot_published(mark, (1280, 960), (1280.0, 960.0));
        assert_eq!(
            frame.tokenless_capture_state(),
            CaptureState::Pending,
            "1280x960 pixels show a 640x480 view at device scale 2 or a 1280x960 view at 1"
        );
        gate.snapshot_published(mark, (1280, 960), (625.0, 465.0));
        assert_eq!(frame.tokenless_capture_state(), CaptureState::Clear);
    }

    #[test]
    fn a_tool_emulation_published_after_a_late_answer_still_needs_a_write_that_follows_it() {
        let (gate, _) = published_pane();
        let answered = released_capture(&gate);
        let tool = gate.acquire(GateUse::Tool, Instant::now()).unwrap();
        gate.set_effective_emulation(EffectiveEmulation::Unknown);
        answered.store(true, Ordering::Release);
        assert_eq!(gate.settle_capture(Instant::now()), CaptureState::Clear);
        gate.set_effective_emulation(EffectiveEmulation::ToolContext {
            dpr: 1.0,
        });
        drop(tool);
        let published = gate.spatial_revision().unwrap();
        assert_eq!(
            gate.effective_emulation(published),
            EffectiveEmulation::Unknown,
            "Chrome restored the pane's metrics after the tool wrote its own"
        );
        let resize = gate.acquire(GateUse::Resize, Instant::now()).unwrap();
        assert!(resize.emulation_lost());
        drop(resize);

        let answered = released_capture(&gate);
        let resize = gate.acquire(GateUse::Resize, Instant::now()).unwrap();
        let write = resize.begin_pane_write();
        answered.store(true, Ordering::Release);
        assert_eq!(gate.settle_capture(Instant::now()), CaptureState::Clear);
        write.acknowledge_emulation(EffectiveEmulation::ToolContext {
            dpr: 1.0,
        });
        drop(write);
        assert!(
            resize.emulation_lost(),
            "an answer observed during the write may have undone it"
        );
        let write = resize.begin_pane_write();
        write.acknowledge_emulation(EffectiveEmulation::ToolContext {
            dpr: 1.0,
        });
        drop(write);
        assert!(
            !resize.emulation_lost(),
            "a write that follows every answer"
        );
        drop(resize);
        let restored = gate.spatial_revision().unwrap();
        assert_eq!(
            gate.effective_emulation(restored),
            EffectiveEmulation::ToolContext {
                dpr: 1.0
            }
        );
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
                zoom: 1.0,
            })
        });
        drop(frame);
        let input = gate.acquire(GateUse::Input, soon(10)).unwrap();
        assert_eq!(
            input.view().applied_pane,
            Some(crate::PaneMetrics {
                width: 800,
                height: 600,
                device_scale_factor: Some(1.5),
                zoom: 1.0,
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
    fn a_bounded_hold_gives_up_at_the_earlier_step_deadline() {
        let gate = Arc::new(TabGate::default());
        let frame = gate.acquire(GateUse::Frame, soon(10)).unwrap();
        let _scope = enter_step_gates(vec![("tab".into(), gate.clone())], soon(5_000));
        let started = Instant::now();
        let error = hold_tab_for_dispatch_before("tab", soon(100))
            .err()
            .expect("a busy tab fails the bounded hold");
        assert!(
            started.elapsed() < Duration::from_millis(2_000),
            "the hold waited past the step deadline: {:?}",
            started.elapsed()
        );
        assert!(
            error.contains("until the step deadline; nothing was dispatched"),
            "{error}"
        );
        assert_eq!(gate.holder(), Some(GateUse::Frame));
        drop(frame);
        let _held = hold_tab_for_dispatch_before("tab", soon(5_000)).unwrap();
        assert_eq!(gate.holder(), Some(GateUse::Tool));
    }

    #[test]
    fn a_bounded_hold_never_starts_a_write_after_its_deadline() {
        let gate = Arc::new(TabGate::default());
        let _scope = enter_step_gates(vec![("tab".into(), gate.clone())], soon(5_000));
        let changes = gate.spatial_changes();
        let error = hold_tab_for_dispatch_before("tab", Instant::now())
            .err()
            .expect("an expired step deadline refuses the hold");
        assert!(error.contains("nothing was dispatched"), "{error}");
        assert_eq!(gate.spatial_changes(), changes);
        assert_eq!(gate.holder(), None);
        let _held = hold_tab_for_dispatch("tab").unwrap();
        assert_eq!(gate.holder(), Some(GateUse::Tool));
    }

    #[test]
    fn a_waiter_that_wakes_after_its_deadline_never_takes_the_gate() {
        let gate = Arc::new(TabGate::default());
        let input = gate.acquire(GateUse::Input, soon(10)).unwrap();
        let changes = gate.spatial_changes();
        let deadline = soon(100);
        let waiter = std::thread::spawn({
            let gate = gate.clone();
            move || gate.acquire(GateUse::Tool, deadline).err()
        });
        let ready = Instant::now() + Duration::from_secs(5);
        while gate.waiting_dispatches() == 0 {
            assert!(
                !waiter.is_finished() && Instant::now() < ready,
                "the waiter must be waiting on the held gate before it is freed"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        {
            let mut state = gate.state();
            while Instant::now() < deadline + Duration::from_millis(50) {
                std::thread::sleep(Duration::from_millis(10));
            }
            state.holder = None;
        }
        std::mem::forget(input);
        assert_eq!(
            waiter.join().unwrap(),
            Some(GateUse::Input),
            "a gate freed only after the deadline must not be granted"
        );
        assert_eq!(gate.spatial_changes(), changes);
        assert_eq!(gate.holder(), None);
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

    #[test]
    fn a_blocked_pane_observer_wakes_when_input_releases_the_gate() {
        let gate = Arc::new(TabGate::default());
        let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        gate.set_release_waker(Some(Arc::new({
            let wakes = wakes.clone();
            move || {
                wakes.fetch_add(1, Ordering::Relaxed);
            }
        })));
        let input = gate.acquire(GateUse::Input, Instant::now()).unwrap();
        assert_eq!(
            gate.acquire(GateUse::Resize, Instant::now()).err(),
            Some(GateUse::Input)
        );
        assert_eq!(wakes.load(Ordering::Relaxed), 0);
        drop(input);
        assert_eq!(wakes.load(Ordering::Relaxed), 1);
        assert!(gate.acquire(GateUse::Resize, Instant::now()).is_ok());
    }

    #[test]
    fn only_an_admitted_live_publish_authorizes_and_expired_checkpoints_cannot_renew() {
        let gate = Arc::new(TabGate::default());
        gate.invalidate_spatial();
        let revision = gate.spatial_revision().unwrap();
        let now = Instant::now();
        let until = now + Duration::from_secs(1);
        let input = gate.acquire(GateUse::Input, now).unwrap();
        let token = revision.to_string();
        assert!(gate.refresh_mapping(revision, now, until));
        assert_eq!(
            gate.with_publication(
                revision,
                true,
                true,
                || now,
                |authorized| {
                    assert!(authorized);
                    Err("hub rejected")
                }
            ),
            Err("hub rejected")
        );
        assert!(!input.accepts_spatial_at(&token, now));
        assert!(gate
            .with_publication(
                revision,
                true,
                false,
                || now,
                |authorized| {
                    assert!(!authorized);
                    Ok::<_, ()>(true)
                }
            )
            .unwrap());
        assert!(!input.accepts_spatial_at(&token, now));
        assert!(gate
            .with_publication(
                revision,
                true,
                true,
                || now,
                |authorized| {
                    assert!(authorized);
                    Ok::<_, ()>(true)
                }
            )
            .unwrap());
        assert!(input.accepts_spatial_at(&token, now));
        assert!(!input.accepts_spatial_at("", now));
        assert!(!input.accepts_spatial_at(&token, until));
        assert!(!gate.refresh_mapping(revision, until, until + Duration::from_secs(1)));
        assert!(gate
            .with_publication(
                revision,
                true,
                false,
                || until,
                |authorized| {
                    assert!(!authorized);
                    Ok::<_, ()>(true)
                }
            )
            .unwrap());
        assert!(!input.accepts_spatial_at(&token, until));
        gate.retire();
        assert!(!gate
            .with_publication(
                revision,
                false,
                true,
                || now,
                |_| -> Result<bool, ()> {
                    panic!("retired tab must not republish a retained raster")
                }
            )
            .unwrap());
    }

    #[test]
    fn spatial_input_samples_expiry_under_the_gate() {
        let gate = Arc::new(TabGate::default());
        gate.invalidate_spatial();
        let revision = gate.spatial_revision().unwrap();
        let now = Instant::now();
        let until = now + Duration::from_secs(1);
        assert!(gate.refresh_mapping(revision, now, until));
        assert!(gate
            .with_publication(
                revision,
                true,
                true,
                || now,
                |spatial| {
                    assert!(spatial);
                    Ok::<_, ()>(true)
                }
            )
            .unwrap());
        let input = gate.acquire(GateUse::Input, now).unwrap();
        let token = revision.to_string();
        assert!(input.accepts_spatial_at(&token, now));
        assert!(!input.accepts_spatial_with_clock(&token, || {
            assert!(matches!(
                gate.state.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ));
            until
        }));
    }

    #[test]
    fn input_status_arms_one_deadline_until_ack_without_other_browser_events() {
        use std::sync::atomic::AtomicBool;

        let now = Instant::now();
        let gate = Arc::new(TabGate::default());
        let guard = gate.acquire(GateUse::Input, now).unwrap();
        let is_acked = Arc::new(AtomicBool::new(false));
        let ack = is_acked.clone();
        assert_eq!(gate.input_status(now, 1, true).1, None);
        guard.admit_input(1, now, 1, true).unwrap();
        guard.track_input(
            "click",
            now,
            Box::new(move || {
                if ack.load(Ordering::Acquire) {
                    Poll::Ready(InputAcknowledgment::Confirmed)
                } else {
                    Poll::Pending
                }
            }),
        );
        drop(guard);
        let (sent, deadline) = gate.input_status(now, 1, true);
        assert_eq!(sent.pending_events, 1);
        assert_eq!(deadline, Some(now + INPUT_ACK_TIMEOUT));
        assert_eq!(
            gate.input_status(now + Duration::from_secs(1), 1, true),
            (sent, deadline)
        );
        let (stalled, deadline) = gate.input_status(now + INPUT_ACK_TIMEOUT, 1, true);
        assert_eq!(stalled.reason, Some(InputReason::AckTimeout));
        assert!(stalled.revision > sent.revision);
        assert_eq!(deadline, None);
        assert_eq!(
            gate.input_status(now + Duration::from_secs(9), 1, true),
            (stalled, None)
        );
        is_acked.store(true, Ordering::Release);
        let (ready, deadline) = gate.input_status(now + Duration::from_secs(10), 1, true);
        assert_eq!(ready.state, InputState::Ready);
        assert_eq!(ready.pending_events, 0);
        assert!(ready.revision > stalled.revision);
        assert_eq!(deadline, None);
    }
}
