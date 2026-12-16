use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::task::Poll;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use headless_chrome::browser::transport::{
    CommandDeadlineGuard, CommandTimeout, ConnectionClosed, PendingTargetCall, TargetCallPoll,
};
use headless_chrome::protocol::cdp::{Page, Runtime, types::Event};
use headless_chrome::Tab;
use refact_core::image_policy::{resize_to_policy, ImageFormat, ImagePolicy};
use serde::Serialize;

use crate::screencast::{self, ScreencastBusy, ScreencastLease, ScreencastListener, ScreencastUse};
use crate::tab_gate::{
    AuxiliaryPermit, CaptureState, EffectiveEmulation, GateUse, SpatialChange, SpatialWaker,
    TabGate, TabGateGuard,
};
use crate::visibility::VisibilityLease;
use crate::world::{ProjectPage, bounded_url};
use crate::{RuntimeOwnership, WorldManager};

pub const MAX_JPEG_BYTES: usize = 4 * 1024 * 1024;
const MAX_BASE64_BYTES: usize = MAX_JPEG_BYTES.div_ceil(3) * 4;
const CDP_BUDGET: Duration = Duration::from_secs(1);
const ZOOM_BUDGET: Duration = Duration::from_millis(500);
const ZOOM_VALIDITY: Duration = Duration::from_secs(3);
const ZOOM_REFRESH: Duration = Duration::from_secs(1);
const TITLE_BUDGET: Duration = Duration::from_millis(150);
const MAX_QUEUED_FRAMES: usize = 4;
const SHARP_SETTLE: Duration = Duration::from_millis(250);
const SHARP_COOLDOWN: Duration = Duration::from_secs(1);
const SHARP_DEADLINE: Duration = Duration::from_millis(150);
const FIRST_FRAME_BUDGET: Duration = Duration::from_secs(6);
const RESUME_FRAME_BUDGET: Duration = Duration::from_secs(1);
const CAPTURE_HOLD: Duration = Duration::from_millis(300);
const QUALIFY_RETRY: Duration = Duration::from_millis(500);
const CAPTURE_POLL: Duration = Duration::from_millis(10);
const SHARP_MIN_GAIN: f64 = 8.0;
const SHARP_MIN_GAIN_RATIO: f64 = 0.05;
const EXTENT_TOLERANCE: f64 = 1.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamFailure {
    Replaced,
    Closed,
    Unavailable,
    ScopeChanged,
    Stopped,
    CaptureUnresolved,
}

fn unavailable(reason: &'static str) -> StreamFailure {
    tracing::warn!(reason, "Project Browser frame stream unavailable");
    StreamFailure::Unavailable
}
#[derive(Default)]
struct Mailbox {
    generation: u64,
    frames: VecDeque<RawFrame>,
    dropped: Vec<u32>,
    pane: bool,
    signaled: bool,
    mapping_requested: bool,
    observations: Vec<Observation>,
    title: Option<TitleSample>,
    stopped: bool,
}

pub struct StreamControl {
    mailbox: Mutex<Mailbox>,
    wake: Condvar,
    max_side: AtomicU32,
}

enum Wake {
    Frame(RawFrame),
    Signal,
    Deadline,
    Stopped,
}

impl StreamControl {
    pub fn new(max_side: u32) -> Arc<Self> {
        Arc::new(Self {
            mailbox: Mutex::default(),
            wake: Condvar::new(),
            max_side: AtomicU32::new(max_side),
        })
    }

    fn mailbox(&self) -> std::sync::MutexGuard<'_, Mailbox> {
        self.mailbox
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn signal(&self, update: impl FnOnce(&mut Mailbox)) {
        update(&mut self.mailbox());
        self.wake.notify_all();
    }

    pub fn stop(&self) {
        self.signal(|mailbox| mailbox.stopped = true);
    }

    pub fn is_stopped(&self) -> bool {
        self.mailbox().stopped
    }

    pub fn nudge(&self) {
        self.signal(|mailbox| mailbox.signaled = true);
    }

    pub fn pane_changed(&self) {
        self.signal(|mailbox| mailbox.pane = true);
    }

    pub fn max_side(&self) -> u32 {
        self.max_side.load(Ordering::Acquire)
    }

    pub fn set_max_side(&self, max_side: u32) {
        if self.max_side.swap(max_side, Ordering::AcqRel) != max_side {
            self.nudge();
        }
    }

    fn request_mapping(&self) {
        self.signal(|mailbox| {
            mailbox.mapping_requested = true;
            mailbox.signaled = true;
        });
    }

    fn take_observations(&self) -> (bool, Vec<Observation>, Option<TitleSample>) {
        let mut mailbox = self.mailbox();
        (
            std::mem::take(&mut mailbox.mapping_requested),
            std::mem::take(&mut mailbox.observations),
            mailbox.title.take(),
        )
    }

    fn take_pane(&self) -> bool {
        std::mem::take(&mut self.mailbox().pane)
    }

    fn begin_generation(&self) -> u64 {
        let mut mailbox = self.mailbox();
        mailbox.generation += 1;
        mailbox.frames.clear();
        mailbox.observations.clear();
        mailbox.title = None;
        mailbox.dropped.clear();
        mailbox.generation
    }

    fn generation_is_live(&self, generation: u64) -> bool {
        let mailbox = self.mailbox();
        !mailbox.stopped && mailbox.generation == generation
    }

    /// Keeps the newest frames when the worker falls behind; a dropped frame is still
    /// acknowledged so Chrome keeps producing.
    fn push_frame(&self, generation: u64, frame: RawFrame) {
        let mut mailbox = self.mailbox();
        if mailbox.stopped || mailbox.generation != generation {
            return;
        }
        if mailbox.frames.len() >= MAX_QUEUED_FRAMES {
            if let Some(oldest) = mailbox.frames.pop_front() {
                mailbox.dropped.push(oldest.session_id);
            }
        }
        mailbox.frames.push_back(frame);
        drop(mailbox);
        self.wake.notify_all();
    }

    fn take_dropped(&self) -> Vec<u32> {
        std::mem::take(&mut self.mailbox().dropped)
    }

    fn wait(&self, deadline: Option<Instant>) -> Wake {
        let mut mailbox = self.mailbox();
        loop {
            if mailbox.stopped {
                return Wake::Stopped;
            }
            if let Some(frame) = mailbox.frames.pop_front() {
                return Wake::Frame(frame);
            }
            if mailbox.pane || std::mem::take(&mut mailbox.signaled) {
                return Wake::Signal;
            }
            mailbox = match deadline {
                None => self
                    .wake
                    .wait(mailbox)
                    .unwrap_or_else(|error| error.into_inner()),
                Some(deadline) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Wake::Deadline;
                    }
                    self.wake
                        .wait_timeout(mailbox, deadline - now)
                        .unwrap_or_else(|error| error.into_inner())
                        .0
                }
            };
        }
    }
}

pub struct ProjectFrameStream {
    tab: Arc<Tab>,
    epoch: u64,
    owner: Arc<RuntimeOwnership>,
    world: WorldManager,
    lease: ScreencastLease,
    _visibility: Option<VisibilityLease>,
    gate: Arc<TabGate>,
    raster_sequence: Arc<Mutex<u64>>,
    qualifying: Arc<Mutex<Option<(FrameStamp, u64)>>>,
}

#[derive(Clone)]
pub struct StreamIdentity {
    tab: Arc<Tab>,
    epoch: u64,
    owner: Arc<RuntimeOwnership>,
    retired: Arc<AtomicBool>,
    gate: Arc<TabGate>,
    raster_sequence: Arc<Mutex<u64>>,
    qualifying: Arc<Mutex<Option<(FrameStamp, u64)>>>,
}

impl StreamIdentity {
    pub fn check(&self) -> Result<(), StreamFailure> {
        if !self.owner.is_connection_epoch(self.epoch) {
            return Err(StreamFailure::Replaced);
        }
        if self.retired.load(Ordering::Acquire)
            || !self.owner.has_stream_tab(&self.tab)
            || !self.owner.has_tab(self.tab.get_target_id())
        {
            if !self.owner.is_connection_epoch(self.epoch) {
                return Err(StreamFailure::Replaced);
            }
            return Err(StreamFailure::Closed);
        }
        if !self.owner.is_connection_epoch(self.epoch) {
            return Err(StreamFailure::Replaced);
        }
        if !self.owner.is_connected() || !self.tab.is_transport_open() {
            return Err(unavailable("browser disconnected"));
        }
        Ok(())
    }

    fn raster(&self) -> u64 {
        *self
            .raster_sequence
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    pub fn is_current_revision(&self, revision: u64) -> bool {
        self.gate.spatial_revision() == Some(revision)
    }

    pub fn with_publication(
        &self,
        stamp: FrameStamp,
        spatial: bool,
        live: bool,
        publish: impl FnOnce(Option<u64>) -> Result<(), StreamFailure>,
    ) -> Result<bool, StreamFailure> {
        self.check()?;
        let qualifies = self
            .qualifying
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .filter(|(qualifying, _)| *qualifying == stamp)
            .map(|(_, generation)| generation);
        with_qualified_publication(
            &self.gate,
            &self.raster_sequence,
            stamp,
            qualifies,
            spatial,
            live,
            |mapping| {
                self.check()?;
                publish(mapping)?;
                if live {
                    self.tab.seal_command_dispatch_recording();
                }
                Ok(())
            },
        )
    }
}

#[cfg(test)]
fn with_raster_publication<E>(
    gate: &TabGate,
    raster: &Mutex<u64>,
    stamp: FrameStamp,
    spatial: bool,
    live: bool,
    publish: impl FnOnce(bool) -> Result<(), E>,
) -> Result<bool, E> {
    with_qualified_publication(gate, raster, stamp, None, spatial, live, |mapping| {
        publish(mapping.is_some())
    })
}

/// A frame of a capture that qualifies a same-document commit (`qualifies`) opens the commit's
/// fence once a live publish admitted it.
fn with_qualified_publication<E>(
    gate: &TabGate,
    raster: &Mutex<u64>,
    stamp: FrameStamp,
    qualifies: Option<u64>,
    spatial: bool,
    live: bool,
    publish: impl FnOnce(Option<u64>) -> Result<(), E>,
) -> Result<bool, E> {
    gate.publish_lane(
        stamp.revision,
        qualifies,
        spatial,
        live,
        Instant::now,
        |mapping| {
            let raster = raster.lock().unwrap_or_else(|e| e.into_inner());
            if *raster != stamp.raster {
                return Ok(false);
            }
            publish(mapping)?;
            Ok(true)
        },
    )
}

#[derive(Serialize, Clone, Copy)]
pub struct Viewport {
    pub width: f64,
    pub height: f64,
    pub device_scale_factor: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameStamp {
    pub revision: u64,
    pub raster: u64,
}

#[derive(Clone)]
pub struct Frame {
    pub stamp: FrameStamp,
    pub spatial_input: bool,
    pub width: u32,
    pub height: u32,
    pub url: String,
    pub title: String,
    pub viewport: Viewport,
    pub jpeg: Arc<[u8]>,
}

impl Drop for ProjectFrameStream {
    fn drop(&mut self) {
        self.gate.set_mapping_waker(None);
        self.gate.set_spatial_waker(None);
        self.gate
            .invalidate_spatial_for(SpatialChange::StreamReleased);
    }
}

impl ProjectFrameStream {
    pub fn reserve(
        tab: Arc<Tab>,
        owner: Arc<RuntimeOwnership>,
        world: WorldManager,
        gate: Arc<TabGate>,
    ) -> Result<Self, ScreencastBusy> {
        let lease = ScreencastLease::acquire(tab.get_target_id(), ScreencastUse::ProjectView)?;
        gate.invalidate_spatial_for(SpatialChange::StreamReserved);
        Ok(Self {
            tab,
            epoch: owner.connection_epoch(),
            owner,
            world,
            lease,
            _visibility: None,
            gate,
            raster_sequence: Arc::default(),
            qualifying: Arc::default(),
        })
    }

    pub fn keep_visibility(&mut self, lease: Option<VisibilityLease>) {
        self._visibility = lease;
    }

    pub fn identity(&self) -> StreamIdentity {
        StreamIdentity {
            tab: self.tab.clone(),
            epoch: self.epoch,
            owner: self.owner.clone(),
            retired: self.lease.retired.clone(),
            gate: self.gate.clone(),
            raster_sequence: self.raster_sequence.clone(),
            qualifying: self.qualifying.clone(),
        }
    }

    pub fn run(
        self,
        quality: u32,
        control: &Arc<StreamControl>,
        check: impl Fn() -> Result<(), StreamFailure>,
        mut sync_pane: impl FnMut(),
        spatial_changed: Arc<dyn Fn() + Send + Sync>,
        mut publish: impl FnMut(Frame) -> Result<bool, StreamFailure>,
    ) -> Result<(), StreamFailure> {
        check()?;
        self.gate.set_spatial_waker(Some(Arc::new({
            let control = control.clone();
            let spatial_changed = spatial_changed.clone();
            move || {
                spatial_changed();
                control.nudge();
            }
        })));
        self.gate.set_mapping_waker(Some(Arc::new({
            let control = control.clone();
            move || control.request_mapping()
        })));
        let identity = self.identity();
        let surface = Arc::new(Mutex::new(SurfaceBaseline::default()));
        let start_cast = |max_side| {
            start(
                &self.tab,
                self.world.clone(),
                self.gate.clone(),
                self.raster_sequence.clone(),
                surface.clone(),
                control,
                quality,
                max_side,
            )
        };
        let mut max_side = control.max_side();
        let mut watch = FrameWatch::new(Instant::now());
        let mut started = start_cast(max_side)?;
        let mut observations = Observations::default();
        let mut lost_emulation = None;
        loop {
            check()?;
            let lost = self.gate.lost_emulation_answers();
            if lost.is_some() && lost != lost_emulation {
                // A late capture answer restored older metrics: the pane is written again.
                control.pane_changed();
            }
            lost_emulation = lost;
            if control.take_pane() {
                sync_pane();
            }
            let size_changed = control.max_side() != max_side;
            let restart = size_changed
                || matches!(
                    supervise(&self.gate, &mut watch, Instant::now())?,
                    Some(FrameWatchAction::Prime)
                );
            if restart {
                tracing::debug!(
                    revision = self.gate.display_revision(),
                    rejection = watch.last_rejection.reason(),
                    "Project Browser restarts its screencast"
                );
                control.begin_generation();
                drop(started);
                check()?;
                max_side = control.max_side();
                self.gate.invalidate_mapping_if_present();
                observations = Observations::default();
                started = start_cast(max_side)?;
            }
            for session_id in control.take_dropped() {
                if within(CDP_BUDGET, || self.tab.ack_screencast(session_id)).is_err() {
                    check()?;
                    return Err(unavailable("screencast frame acknowledgement failed"));
                }
            }
            let now = Instant::now();
            let (requested, results, title) = control.take_observations();
            let mut painted = Vec::new();
            let observed = std::iter::once((requested, None, title)).chain(
                results
                    .into_iter()
                    .map(|result| (false, Some(result), None)),
            );
            for (requested, result, title) in observed {
                if let Some(frame) = observations.update(
                    &self.gate,
                    &self.raster_sequence,
                    &surface,
                    now,
                    requested,
                    result,
                    title,
                ) {
                    painted.push((frame, observations.take_qualified()));
                }
            }
            if painted.is_empty() && observations.latest.is_none() {
                spatial_changed();
            }
            for (frame, qualifies) in painted {
                if let Some(generation) = qualifies {
                    *self.qualifying.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some((frame.stamp, generation));
                }
                if publish(frame.clone())? {
                    watch.delivered(frame.stamp.revision);
                }
            }
            observations.schedule(&identity, &self.world, control, now, quality, max_side);
            let deadline = earliest(
                watch.next_deadline(),
                earliest(observations.deadline(), self.gate.capture_deadline()),
            );
            let raw = match control.wait(deadline) {
                Wake::Frame(raw) => raw,
                Wake::Signal | Wake::Deadline => continue,
                Wake::Stopped => return Err(StreamFailure::Stopped),
            };
            if within(CDP_BUDGET, || self.tab.ack_screencast(raw.session_id)).is_err() {
                check()?;
                return Err(unavailable("screencast frame acknowledgement failed"));
            }
            if raw.revision.is_none() && self.gate.capture_state() != CaptureState::Clear {
                continue;
            }
            watch.candidate(Instant::now());
            let Some(revision) = raw
                .revision
                .filter(|rev| identity.is_current_revision(*rev))
            else {
                continue;
            };
            if let Some(carried) = observations.repeated(&raw) {
                // Chrome rendered the revision; the shown raster stays the newest pixels.
                watch.accepted();
                watch.delivered(revision);
                if let Some(frame) = carried {
                    publish(frame)?;
                }
                continue;
            }
            let mut raw = raw;
            let frame = match raw.paint(
                &identity,
                max_side,
                observations.layout.latest,
                observations.title.as_ref(),
            ) {
                Ok(frame) => frame,
                Err(reason) => {
                    watch.last_rejection = reason;
                    let revoked = {
                        let _surface = surface.lock().unwrap_or_else(|e| e.into_inner());
                        identity.raster() == raw.raster_sequence
                            && self
                                .gate
                                .revoke_ambiguous_surface(raw.geometry.capture_time())
                    };
                    if revoked {
                        self.gate.wake_spatial();
                    }
                    continue;
                }
            };
            raw.data = String::new();
            check()?;
            self.gate.verify_geometry(
                revision,
                (
                    raw.geometry.width,
                    raw.geometry.height - raw.geometry.offset_top,
                ),
            );
            watch.accepted();
            if publish(frame.clone())? {
                watch.delivered(revision);
                observations.delivered(raw, frame, Instant::now());
            }
        }
    }
}

/// While a capture is outstanding the watchdog waits for Chrome's answer instead of frames. Every
/// stream of a tab whose capture is unresolved ends with that reason, after polling once more
/// for Chrome's late answer.
fn supervise(
    gate: &TabGate,
    watch: &mut FrameWatch,
    now: Instant,
) -> Result<Option<FrameWatchAction>, StreamFailure> {
    match gate.settle_capture(now) {
        CaptureState::Pending => {
            watch.pause(now);
            Ok(None)
        }
        CaptureState::Unresolved => Err(StreamFailure::CaptureUnresolved),
        CaptureState::Clear => watch.poll(gate.spatial_revision(), now).map(Some),
    }
}
impl StreamIdentity {
    fn layout_sample(&self, revision: u64) -> Option<ZoomSample> {
        let until = Instant::now() + ZOOM_VALIDITY;
        let metrics = within(ZOOM_BUDGET, || {
            self.tab.call_method(Page::GetLayoutMetrics(None))
        })
        .ok()?;
        ZoomSample::of(revision, metrics, until)
    }

    /// A clipped capture resizes the view until Chrome replies, so it is a spatial write: it
    /// retires the painted token first, and the sharp pixels are published only under the
    /// revision that follows Chrome's reply, once a layout sample taken after that reply shows
    /// the coordinate transform that authorized the captured raster.
    fn sharp_frame(
        &self,
        candidate: SharpCandidate,
        quality: u32,
        max_side: u32,
        wake: SpatialWaker,
    ) -> Option<SharpCapture> {
        let current = |revision| {
            self.check().is_ok()
                && self.raster() == candidate.stamp.raster
                && self.gate.spatial_revision() == Some(revision)
        };
        if !current(candidate.stamp.revision)
            || candidate.page_scale != 1.0
            || candidate.authorizing.zoom != 1.0
        {
            return None;
        }
        let guard = self.gate.acquire(GateUse::Frame, Instant::now()).ok()?;
        let hold = Instant::now() + CAPTURE_HOLD;
        let pane = guard.view().applied_pane?;
        let dpr = pane.device_scale_factor?;
        let viewport = candidate.viewport;
        if !current(candidate.stamp.revision)
            || dpr <= 1.0
            || (dpr - viewport.device_scale_factor).abs() > 0.0001
            || (f64::from(pane.width) - viewport.width).abs() > 0.01
            || (f64::from(pane.height) - viewport.height).abs() > 0.01
        {
            return None;
        }
        let scale = sharp_scale(pane.width, pane.height, dpr, max_side);
        if !sharpens(candidate.width, viewport.width * dpr * scale)
            && !sharpens(candidate.height, viewport.height * dpr * scale)
        {
            return None;
        }
        let left = || hold.saturating_duration_since(Instant::now());
        let visual = within(left().min(SHARP_DEADLINE), || {
            let visual = self
                .tab
                .call_method(Page::GetLayoutMetrics(None))
                .ok()?
                .css_visual_viewport;
            (visual.scale == 1.0 && visual.zoom == Some(1.0)).then_some(visual)
        })?;
        if !current(candidate.stamp.revision)
            || left().is_zero()
            || !guard.begin_capture(candidate.stamp.revision)
        {
            return None;
        }
        let sent = within(left(), || {
            self.tab.send_method_with_waker(
                Page::CaptureScreenshot {
                    format: Some(Page::CaptureScreenshotFormatOption::Jpeg),
                    quality: Some(quality),
                    clip: Some(Page::Viewport {
                        x: visual.page_x,
                        y: visual.page_y,
                        width: viewport.width,
                        height: viewport.height,
                        scale,
                    }),
                    from_surface: Some(true),
                    capture_beyond_viewport: Some(false),
                    optimize_for_speed: Some(true),
                },
                wake,
            )
        });
        let pending = match sent {
            Ok(pending) => pending,
            Err(error) => {
                if error
                    .downcast_ref::<CommandTimeout>()
                    .is_some_and(|timeout| timeout.effect_unknown)
                {
                    guard.lose_capture();
                } else {
                    guard.finish_refused_capture();
                }
                return None;
            }
        };
        let (revision, data) = await_capture(&guard, reply_of(pending), hold)?;
        drop(guard);
        if !current(revision) || data.len() > MAX_BASE64_BYTES {
            return None;
        }
        let jpeg = base64::prelude::BASE64_STANDARD.decode(data).ok()?;
        let (width, height) = jpeg_dimensions(&jpeg)?;
        if !current(revision)
            || jpeg.len() > MAX_JPEG_BYTES
            || width.max(height) > max_side
            || width.max(height) <= candidate.width.max(candidate.height)
            || (f64::from(width) - viewport.width * dpr * scale).abs() > 1.0
            || (f64::from(height) - viewport.height * dpr * scale).abs() > 1.0
        {
            return None;
        }
        let verified = self.layout_sample(revision).filter(|sample| {
            sample.same_transform(candidate.authorizing)
                && self.gate.effective_emulation(revision) == EffectiveEmulation::Pane(pane)
        });
        Some(SharpCapture {
            from: candidate.stamp.revision,
            verified,
            authorizing: candidate.authorizing,
            frame: Frame {
                stamp: FrameStamp {
                    revision,
                    raster: candidate.stamp.raster,
                },
                spatial_input: verified.is_some(),
                width,
                height,
                url: candidate.url,
                title: candidate.title,
                viewport,
                jpeg: jpeg.into(),
            },
        })
    }

    /// A capture requested after the latest same-document commit was observed. Chrome redraws
    /// the page before it copies the surface, so its pixels follow that commit, which no
    /// screencast frame's stamp can show. Its frame is bound to the commit and to the page
    /// sampled after the mark, and opens the commit's fence once a viewer takes it. On a pane
    /// with a known device scale factor and no zoom the capture is clipped and its frame can
    /// authorize input; otherwise Chrome copies the whole view and the frame is display-only.
    fn qualify(
        &self,
        world: &WorldManager,
        quality: u32,
        max_side: u32,
        view: Option<Geometry>,
        wake: SpatialWaker,
    ) -> Option<QualifiedCapture> {
        let guard = self.gate.acquire(GateUse::Frame, Instant::now()).ok()?;
        let hold = Instant::now() + CAPTURE_HOLD;
        let left = || hold.saturating_duration_since(Instant::now());
        let mark = guard.snapshot_mark();
        if self.gate.spatial_revision() != Some(mark.revision())
            || self.check().is_err()
            || !self.gate.awaits_post_commit_capture()
        {
            return None;
        }
        let page = world.project_page(self.tab.get_target_id());
        if !page.has_root() {
            return None;
        }
        let metrics = within(left().min(SHARP_DEADLINE), || {
            self.tab.call_method(Page::GetLayoutMetrics(None))
        })
        .ok()?;
        let visual = metrics.css_visual_viewport.clone();
        let authorizing = ZoomSample::of(mark.revision(), metrics, Instant::now() + ZOOM_VALIDITY)?;
        let emulation = self.gate.effective_emulation(mark.revision());
        let clip = match emulation {
            EffectiveEmulation::Pane(pane) if visual.scale == 1.0 && visual.zoom == Some(1.0) => {
                pane.device_scale_factor.map(|dpr| ClipPlan {
                    pane,
                    dpr,
                    scale: sharp_scale(pane.width, pane.height, dpr, max_side),
                    x: visual.page_x,
                    y: visual.page_y,
                })
            }
            _ => None,
        };
        let view = match emulation {
            EffectiveEmulation::Pane(pane) => (f64::from(pane.width), f64::from(pane.height)),
            _ => match self.gate.tool_dims(mark.revision()) {
                Some((width, height)) => (f64::from(width), f64::from(height)),
                None => {
                    let viewport = view?.css_viewport(1.0, 1.0)?;
                    (viewport.width, viewport.height)
                }
            },
        };
        let plan = QualifyingPlan {
            generation: mark.generation(),
            url: page.url.to_string(),
            view,
            clip,
        };
        if left().is_zero() || !guard.begin_qualifying_capture(mark, clip.is_some()) {
            return None;
        }
        let sent = within(left(), || {
            self.tab.send_method_with_waker(
                Page::CaptureScreenshot {
                    format: Some(Page::CaptureScreenshotFormatOption::Jpeg),
                    quality: Some(quality),
                    clip: clip.map(|clip| Page::Viewport {
                        x: clip.x,
                        y: clip.y,
                        width: f64::from(clip.pane.width),
                        height: f64::from(clip.pane.height),
                        scale: clip.scale,
                    }),
                    from_surface: Some(true),
                    capture_beyond_viewport: Some(false),
                    optimize_for_speed: Some(true),
                },
                wake,
            )
        });
        let pending = match sent {
            Ok(pending) => pending,
            Err(error) => {
                if error
                    .downcast_ref::<CommandTimeout>()
                    .is_some_and(|timeout| timeout.effect_unknown)
                {
                    guard.lose_capture();
                } else {
                    guard.finish_refused_capture();
                }
                return None;
            }
        };
        let (answered, data) = await_capture(&guard, reply_of(pending), hold)?;
        drop(guard);
        let (mut frame, generation) = plan.frame(answered, &data, quality, max_side)?;
        let after = self.layout_sample(answered)?;
        if self.gate.spatial_revision() != Some(answered) || !after.same_transform(authorizing) {
            return None;
        }
        let verified = clip
            .filter(|clip| {
                self.gate.effective_emulation(answered) == EffectiveEmulation::Pane(clip.pane)
            })
            .map(|_| after);
        frame.spatial_input = verified.is_some();
        Some(QualifiedCapture {
            frame,
            generation,
            page,
            verified,
            authorizing,
        })
    }
}

enum Reply<T> {
    Pending,
    Answered(Option<T>),
    Lost,
}

fn reply_of(
    pending: PendingTargetCall<Page::CaptureScreenshot>,
) -> impl FnMut() -> Reply<String> + Send + 'static {
    let mut call = Some(pending);
    move || match call.take().map(PendingTargetCall::poll) {
        Some(TargetCallPoll::Pending(next)) => {
            call = Some(next);
            Reply::Pending
        }
        Some(TargetCallPoll::Settled(Ok(shot))) => Reply::Answered(Some(shot.data)),
        Some(TargetCallPoll::Settled(Err(error))) if error.is::<ConnectionClosed>() => Reply::Lost,
        Some(TargetCallPoll::Settled(Err(_))) => Reply::Answered(None),
        None => Reply::Lost,
    }
}

/// Waits for Chrome's reply to a capture while holding the tab until `hold`. An answer ends the
/// capture's write and yields its pixels with the revision that follows it, unless something
/// else changed the view while the capture ran. An unanswered capture is left pending on the
/// gate, which authorizes no input until Chrome answers it or the capture is abandoned.
fn await_capture<T: 'static>(
    guard: &TabGateGuard,
    mut reply: impl FnMut() -> Reply<T> + Send + 'static,
    hold: Instant,
) -> Option<(u64, T)> {
    loop {
        match reply() {
            Reply::Answered(shot) => {
                let revision = if shot.is_some() {
                    guard.finish_capture()
                } else {
                    guard.finish_refused_capture();
                    None
                };
                return revision.zip(shot);
            }
            Reply::Lost => {
                guard.lose_capture();
                return None;
            }
            Reply::Pending if Instant::now() < hold => {
                thread::sleep(CAPTURE_POLL.min(hold.saturating_duration_since(Instant::now())))
            }
            Reply::Pending => {
                guard.leave_capture_pending(Box::new(move || match reply() {
                    Reply::Answered(_) => Poll::Ready(()),
                    Reply::Pending | Reply::Lost => Poll::Pending,
                }));
                return None;
            }
        }
    }
}

enum FrameWatchAction {
    Wait,
    Prime,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rejection {
    Stale,
    Undecodable(&'static str),
    InvalidViewport,
}

impl Rejection {
    fn reason(self) -> &'static str {
        match self {
            Self::Stale => "stale screencast frame",
            Self::Undecodable(reason) => reason,
            Self::InvalidViewport => "invalid screencast viewport",
        }
    }
}

/// Watches the renderer, not the subscribers: a frame Chrome produced for the current revision
/// is liveness evidence. While no revision can be shown (a write or a capture) none of the
/// deadlines run.
struct FrameWatch {
    initial_deadline: Instant,
    initial_primed: bool,
    produced_revision: Option<u64>,
    resume: Option<(Instant, bool)>,
    rejected_since: Option<Instant>,
    last_rejection: Rejection,
}

impl FrameWatch {
    fn new(now: Instant) -> Self {
        Self {
            initial_deadline: now + FIRST_FRAME_BUDGET,
            initial_primed: false,
            produced_revision: None,
            resume: None,
            rejected_since: None,
            last_rejection: Rejection::Stale,
        }
    }

    fn poll(
        &mut self,
        revision: Option<u64>,
        now: Instant,
    ) -> Result<FrameWatchAction, StreamFailure> {
        let Some(revision) = revision else {
            self.pause(now);
            return Ok(FrameWatchAction::Wait);
        };
        let Some(produced) = self.produced_revision else {
            if now >= self.initial_deadline {
                return Err(unavailable(if self.rejected_since.is_some() {
                    self.last_rejection.reason()
                } else {
                    "no initial screencast frame"
                }));
            }
            if self.initial_prime_at().is_some_and(|prime| now >= prime) {
                self.initial_primed = true;
                return Ok(FrameWatchAction::Prime);
            }
            return Ok(FrameWatchAction::Wait);
        };
        if self
            .rejected_since
            .is_some_and(|since| now - since >= FIRST_FRAME_BUDGET)
        {
            return Err(unavailable(self.last_rejection.reason()));
        }
        if produced != revision || self.resume.is_some() {
            let (deadline, primed) = self
                .resume
                .get_or_insert((now + RESUME_FRAME_BUDGET, false));
            if now >= *deadline {
                if *primed {
                    return Err(unavailable("no screencast frame after resuming"));
                }
                *primed = true;
                *deadline += FIRST_FRAME_BUDGET;
                return Ok(FrameWatchAction::Prime);
            }
        }
        Ok(FrameWatchAction::Wait)
    }

    /// Before the first frame, only stale frames restart the cast, once.
    fn initial_prime_at(&self) -> Option<Instant> {
        (!self.initial_primed && self.last_rejection == Rejection::Stale)
            .then_some(self.rejected_since?)
            .map(|since| since + RESUME_FRAME_BUDGET)
    }

    fn next_deadline(&self) -> Option<Instant> {
        let rejected = self.rejected_since.map(|since| since + FIRST_FRAME_BUDGET);
        let pending = match self.produced_revision {
            None => earliest(Some(self.initial_deadline), self.initial_prime_at()),
            Some(_) => self.resume.map(|(deadline, _)| deadline),
        };
        earliest(rejected, pending)
    }

    fn candidate(&mut self, now: Instant) {
        self.rejected_since.get_or_insert(now);
        self.last_rejection = Rejection::Stale;
    }

    fn accepted(&mut self) {
        self.rejected_since = None;
    }

    /// Frames are refused while a capture resizes the view; none of the deadlines run meanwhile.
    fn pause(&mut self, now: Instant) {
        self.initial_deadline = self.initial_deadline.max(now + FIRST_FRAME_BUDGET);
        self.resume = None;
        self.rejected_since = None;
    }

    fn delivered(&mut self, revision: u64) {
        self.produced_revision = Some(revision);
        self.resume = None;
        self.rejected_since = None;
    }
}

fn earliest(left: Option<Instant>, right: Option<Instant>) -> Option<Instant> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.min(right)),
        (left, right) => left.or(right),
    }
}

fn sharp_scale(width: u32, height: u32, dpr: f64, max_side: u32) -> f64 {
    (f64::from(max_side) / (f64::from(width.max(height)) * dpr)).min(1.0)
}

fn sharpens(normal: u32, sharp: f64) -> bool {
    let normal = f64::from(normal);
    sharp.round() - normal > SHARP_MIN_GAIN.max(normal * SHARP_MIN_GAIN_RATIO)
}

struct SharpCandidate {
    arrived: Instant,
    stamp: FrameStamp,
    width: u32,
    height: u32,
    viewport: Viewport,
    url: String,
    title: String,
    page_scale: f64,
    authorizing: ZoomSample,
}

struct SharpCapture {
    from: u64,
    frame: Frame,
    verified: Option<ZoomSample>,
    authorizing: ZoomSample,
}

#[derive(Default)]
struct SettledCapture {
    candidate: Option<SharpCandidate>,
    attempted: Option<Instant>,
}

impl SettledCapture {
    fn due_at(&self) -> Option<Instant> {
        let settle = self.candidate.as_ref()?.arrived + SHARP_SETTLE;
        Some(match self.attempted {
            Some(at) => settle.max(at + SHARP_COOLDOWN),
            None => settle,
        })
    }

    fn is_due(&self, now: Instant) -> bool {
        self.due_at().is_some_and(|due| now >= due)
    }

    fn take_due(&mut self, now: Instant) -> Option<SharpCandidate> {
        if !self.is_due(now) {
            return None;
        }
        self.attempted = Some(now);
        self.candidate.take()
    }
}

#[derive(Default)]
struct Observations {
    latest: Option<(RawFrame, Frame)>,
    layout: LayoutEvidence,
    contradicted_raster: bool,
    zoom_requested: bool,
    zoom_after: Option<Instant>,
    title: Option<TitleSample>,
    title_requested: bool,
    title_after: Option<Instant>,
    sharp: SettledCapture,
    sharp_pending: bool,
    qualify: QualifySchedule,
    qualified: Option<u64>,
}

enum Observation {
    Zoom(FrameStamp, ZoomSample),
    /// A sharp capture ended; `None` when it produced nothing to show.
    Sharp(Option<SharpCapture>),
    Qualified(QualifiedCapture),
}

/// While a same-document commit awaits its capture, one is requested at once and again after
/// every `QUALIFY_RETRY` until a capture answers.
#[derive(Default)]
struct QualifySchedule {
    next: Option<Instant>,
}

impl QualifySchedule {
    fn due(&mut self, now: Instant, awaits_capture: bool) -> bool {
        if !awaits_capture {
            self.next = None;
            return false;
        }
        if self.next.is_some_and(|at| now < at) {
            return false;
        }
        self.next = Some(now + QUALIFY_RETRY);
        true
    }
}

impl Observations {
    fn delivered(&mut self, raw: RawFrame, frame: Frame, now: Instant) {
        if frame.spatial_input {
            if let Some(sample) = self.layout.latest {
                self.layout.authorize(sample);
            }
        }
        self.contradicted_raster = false;
        self.latest = Some((raw, frame));
        self.zoom_requested = true;
        self.title_requested = true;
        self.settle_sharp(now);
    }

    fn settle_sharp(&mut self, now: Instant) {
        let Some((raw, frame)) = &self.latest else {
            return;
        };
        self.sharp.candidate = self
            .layout
            .pinned(frame.stamp.revision)
            .filter(|_| frame.spatial_input)
            .map(|authorizing| SharpCandidate {
                arrived: now,
                stamp: frame.stamp,
                width: frame.width,
                height: frame.height,
                viewport: frame.viewport,
                url: frame.url.clone(),
                title: frame.title.clone(),
                page_scale: raw.geometry.page_scale,
                authorizing,
            });
    }

    /// A shown raster that authorizes input keeps its mapping alive with fresh layout samples,
    /// so an idle static page keeps its token for as long as the transform holds.
    fn keeps_mapping(&self) -> bool {
        self.layout.latest.is_some()
            && self
                .latest
                .as_ref()
                .is_some_and(|(_, frame)| frame.spatial_input)
    }

    /// The next time the pump has observation work. Work already due waits for the busy
    /// observation lane, which wakes the pump once it is free.
    fn deadline(&self) -> Option<Instant> {
        let now = Instant::now();
        let ahead = |at: Option<Instant>| at.filter(|at| *at > now);
        earliest(
            self.layout.latest.map(|sample| sample.until),
            earliest(
                earliest(
                    ahead(
                        self.zoom_after
                            .filter(|_| self.zoom_requested || self.keeps_mapping()),
                    ),
                    ahead(self.title_after.filter(|_| self.title_requested)),
                ),
                earliest(ahead(self.sharp.due_at()), self.qualify.next),
            ),
        )
    }

    /// A screencast frame that repeats the shown raster: Chrome produced no new pixels, so the
    /// raster keeps its stamp and is carried into the frame's revision display-only. `None` when
    /// it is no repeat; the carried frame when it is to be published now. While a sharp capture
    /// is outstanding its answer publishes instead.
    fn repeated(&mut self, raw: &RawFrame) -> Option<Option<Frame>> {
        let revision = raw.revision?;
        let (shown, frame) = self
            .latest
            .as_mut()
            .filter(|(shown, _)| shown.raster_sequence == raw.raster_sequence)?;
        if frame.stamp.revision == revision {
            return Some(None);
        }
        let viewport = raw.geometry.css_viewport(1.0, 1.0)?;
        let old = frame.stamp.revision;
        shown.revision = Some(revision);
        shown.geometry = raw.geometry;
        frame.stamp.revision = revision;
        frame.spatial_input = false;
        frame.viewport = viewport;
        if let Some(title) = self.title.as_mut().filter(|title| title.revision == old) {
            title.revision = revision;
        }
        self.layout.latest = None;
        self.sharp.candidate = None;
        self.contradicted_raster = false;
        self.zoom_requested = true;
        self.title_requested = true;
        Some((!self.sharp_pending).then(|| frame.clone()))
    }

    /// The same-document commit whose fence the frame `update` returned last opens once it is
    /// published.
    fn take_qualified(&mut self) -> Option<u64> {
        self.qualified.take()
    }

    #[allow(clippy::too_many_arguments)]
    fn update(
        &mut self,
        gate: &TabGate,
        raster: &Mutex<u64>,
        surface: &Mutex<SurfaceBaseline>,
        now: Instant,
        requested: bool,
        observation: Option<Observation>,
        title: Option<TitleSample>,
    ) -> Option<Frame> {
        let mut surface = surface.lock().unwrap_or_else(|e| e.into_inner());
        let raster_is =
            |stamp: FrameStamp| *raster.lock().unwrap_or_else(|e| e.into_inner()) == stamp.raster;
        let revision_is = |revision| gate.spatial_revision() == Some(revision);
        if let Some(title) = title.filter(|t| revision_is(t.revision)) {
            self.title = Some(title);
        }
        // A capture's answer begins the revision its frame belongs to.
        let observation = match observation {
            Some(Observation::Sharp(capture)) => {
                self.sharp_pending = false;
                return match capture {
                    Some(capture) => {
                        self.sharp_answered(gate, &mut surface, raster_is, now, capture)
                    }
                    // A repeat that arrived while the capture ran is shown display-only.
                    None => self
                        .latest
                        .as_ref()
                        .filter(|(_, frame)| {
                            !frame.spatial_input
                                && revision_is(frame.stamp.revision)
                                && raster_is(frame.stamp)
                        })
                        .map(|(_, frame)| frame.clone()),
                };
            }
            Some(Observation::Qualified(capture)) => {
                return self.qualified(gate, raster, now, capture);
            }
            observation => observation,
        };
        if let Some((_, stale)) = self
            .latest
            .as_ref()
            .filter(|(_, f)| !revision_is(f.stamp.revision))
        {
            if raster_is(stale.stamp) {
                // The shown pixels are still the newest: a repeat or a capture's answer
                // carries them into the next revision.
                self.zoom_requested |= requested;
                return None;
            }
            self.latest = None;
            self.layout.latest = None;
            self.sharp.candidate = None;
            self.zoom_requested = false;
            self.title_requested = false;
        }
        let (raw, frame) = self.latest.as_mut()?;
        let revision = frame.stamp.revision;
        let sample = match &observation {
            Some(Observation::Zoom(stamp, sample))
                if !self.contradicted_raster
                    && *stamp == frame.stamp
                    && raster_is(*stamp)
                    && now < sample.until =>
            {
                Some(*sample)
            }
            _ => None,
        };
        let expired = self.layout.latest.is_some_and(|sample| sample.until <= now);
        let contradicted = sample.is_some_and(|sample| {
            self.layout
                .contradicted_by(sample, frame.spatial_input.then_some(raw.geometry))
        });
        if expired || contradicted {
            if expired && !contradicted && !raster_is(frame.stamp) {
                // A queued newer raster can still paint. The expired proof cannot authorize it.
                return None;
            }
            let pinned = self.layout.pinned(revision);
            self.layout.latest = None;
            self.sharp.candidate = None;
            self.zoom_requested = requested && !contradicted;
            let reason = if contradicted {
                SpatialChange::MappingContradicted
            } else {
                SpatialChange::MappingExpired
            };
            let next = gate.invalidate_mapping(revision, reason)?;
            if let Some((base, _, _)) = surface.0.as_mut().filter(|(base, _, _)| *base == revision)
            {
                *base = next;
            }
            // The raster keeps the transform that authorized it.
            self.layout.authorizing = pinned.map(|pinned| ZoomSample {
                revision: next,
                ..pinned
            });
            if !raster_is(frame.stamp) {
                self.latest = None;
                return None;
            }
            self.contradicted_raster = contradicted;
            if let Some(title) = self.title.as_mut().filter(|t| t.revision == revision) {
                title.revision = next;
            }
            raw.revision = Some(next);
            frame.stamp.revision = next;
            frame.spatial_input = false;
            frame.viewport = raw.geometry.css_viewport(1.0, 1.0)?;
            return Some(frame.clone());
        }

        self.zoom_requested |= requested && !self.contradicted_raster;
        let raster_current = raster_is(frame.stamp);
        let mut changed = false;
        if let Some(title) = self
            .title
            .as_ref()
            .filter(|title| title.revision == revision)
        {
            if title.title != frame.title {
                frame.title.clone_from(&title.title);
                changed = true;
            }
        }
        if let Some(sample) = sample {
            if let Some((viewport, _)) =
                raw.mapping_at(gate, sample.page_confirmed, Some(sample), now)
            {
                if gate.refresh_mapping(revision, now, sample.until) {
                    self.layout.latest = Some(sample);
                    if !frame.spatial_input {
                        frame.spatial_input = true;
                        frame.viewport = viewport;
                        self.layout.authorize(sample);
                        let promoted = frame.clone();
                        self.settle_sharp(now);
                        return Some(promoted);
                    }
                }
            }
        }
        (changed && raster_current).then(|| frame.clone())
    }

    /// The sharp pixels are published under the revision that follows Chrome's answer, and
    /// authorize input only once a layout sample taken after the answer showed the transform
    /// that authorized the captured raster.
    fn sharp_answered(
        &mut self,
        gate: &TabGate,
        surface: &mut SurfaceBaseline,
        raster_is: impl Fn(FrameStamp) -> bool,
        now: Instant,
        capture: SharpCapture,
    ) -> Option<Frame> {
        let SharpCapture {
            from,
            frame: mut sharp,
            verified,
            authorizing,
        } = capture;
        let answered = sharp.stamp.revision;
        // A repeat of the captured raster may already carry it into the answered revision.
        let (raw, frame) = self.latest.as_mut().filter(|(_, frame)| {
            frame.stamp.raster == sharp.stamp.raster
                && (frame.stamp.revision == from || frame.stamp.revision == answered)
        })?;
        if !raster_is(sharp.stamp) || gate.spatial_revision() != Some(answered) {
            return None;
        }
        let verified = verified.filter(|sample| {
            surface.rebase(gate, answered, raw.geometry)
                && gate.refresh_mapping(answered, now, sample.until)
        });
        if let Some(title) = self.title.as_mut().filter(|title| title.revision == from) {
            title.revision = answered;
        }
        sharp.title.clone_from(&frame.title);
        raw.revision = Some(answered);
        self.sharp.candidate = None;
        match verified {
            Some(sample) => self.layout.carry(authorizing, sample),
            None => {
                sharp.spatial_input = false;
                sharp.viewport = raw.geometry.css_viewport(1.0, 1.0)?;
                self.layout.latest = None;
                self.contradicted_raster = true;
            }
        }
        *frame = sharp;
        Some(frame.clone())
    }

    /// A capture requested after the latest same-document commit: a new raster bound to the
    /// commit, whose publication opens the commit's fence.
    fn qualified(
        &mut self,
        gate: &TabGate,
        raster: &Mutex<u64>,
        now: Instant,
        capture: QualifiedCapture,
    ) -> Option<Frame> {
        let QualifiedCapture {
            mut frame,
            generation,
            page,
            verified,
            authorizing,
        } = capture;
        let revision = frame.stamp.revision;
        if gate.spatial_revision() != Some(revision) || gate.commit_generation() != generation {
            return None;
        }
        let verified = verified.filter(|sample| gate.refresh_mapping(revision, now, sample.until));
        match verified {
            Some(sample) => self.layout.carry(authorizing, sample),
            None => {
                self.layout.latest = None;
                frame.viewport.device_scale_factor = 1.0;
            }
        }
        frame.spatial_input = verified.is_some();
        frame.title = title_for(revision, self.title.as_ref());
        frame.stamp.raster = {
            let mut raster = raster.lock().unwrap_or_else(|e| e.into_inner());
            *raster += 1;
            *raster
        };
        let shown = RawFrame {
            raster_sequence: frame.stamp.raster,
            page,
            revision: Some(revision),
            session_id: 0,
            data: String::new(),
            geometry: Geometry {
                width: frame.viewport.width,
                height: frame.viewport.height,
                offset_top: 0.0,
                page_scale: 1.0,
                timestamp: None,
            },
        };
        self.sharp.candidate = None;
        self.contradicted_raster = false;
        self.latest = Some((shown, frame.clone()));
        self.zoom_requested = true;
        self.title_requested = true;
        self.qualified = Some(generation);
        Some(frame)
    }

    fn schedule(
        &mut self,
        identity: &StreamIdentity,
        world: &WorldManager,
        control: &Arc<StreamControl>,
        now: Instant,
        quality: u32,
        max_side: u32,
    ) {
        let wake: SpatialWaker = Arc::new({
            let control = control.clone();
            move || control.nudge()
        });
        if self
            .qualify
            .due(now, identity.gate.awaits_post_commit_capture())
        {
            let view = self.latest.as_ref().map(|(raw, _)| raw.geometry);
            let world = world.clone();
            let wake = wake.clone();
            observe_off_pump(identity, control, false, move |identity, mailbox| {
                if let Some(capture) = identity.qualify(&world, quality, max_side, view, wake) {
                    mailbox.signal(|m| m.observations.push(Observation::Qualified(capture)));
                }
            });
        }
        let Some((raw, frame)) = &self.latest else {
            return;
        };
        let stamp = frame.stamp;
        if !identity.is_current_revision(stamp.revision) || identity.raster() != stamp.raster {
            self.zoom_requested = false;
            self.sharp.candidate = None;
            return;
        }
        if (self.zoom_requested || self.keeps_mapping())
            && self.zoom_after.is_none_or(|at| now >= at)
        {
            if !raw.page.has_root()
                || identity
                    .gate
                    .effective_emulation(stamp.revision)
                    .dpr()
                    .is_none()
            {
                self.zoom_requested = false;
            } else if observe_off_pump(identity, control, false, move |identity, mailbox| {
                if !identity.is_current_revision(stamp.revision) {
                    return;
                }
                if let Some(sample) = identity.layout_sample(stamp.revision) {
                    mailbox.signal(|m| m.observations.push(Observation::Zoom(stamp, sample)));
                }
            }) {
                self.zoom_requested = false;
                self.zoom_after = Some(now + ZOOM_REFRESH);
            }
        }
        if self.title_requested && self.title_after.is_none_or(|at| now >= at) {
            match world.cached_project_title_context(identity.tab.get_target_id(), &raw.page) {
                None => self.title_requested = false,
                Some(context) => {
                    if observe_off_pump(identity, control, true, move |identity, mailbox| {
                        if identity.is_current_revision(stamp.revision) {
                            if let Some(title) = read_title(identity, stamp.revision, context) {
                                mailbox.signal(|m| m.title = Some(title));
                            }
                        }
                    }) {
                        self.title_requested = false;
                        self.title_after = Some(now + Duration::from_secs(1));
                    }
                }
            }
        }
        if self.sharp.is_due(now) {
            if let Some(permit) = identity.gate.try_auxiliary(false) {
                let candidate = self.sharp.take_due(now).expect("a due candidate");
                self.sharp_pending =
                    spawn_observer(identity, control, permit, move |identity, mailbox| {
                        let capture = identity.sharp_frame(candidate, quality, max_side, wake);
                        mailbox.signal(|m| m.observations.push(Observation::Sharp(capture)));
                    });
            }
        }
    }
}

/// Runs `observe` off the pump when the lane is free; false when another observation holds it.
/// The pump is woken once the lane is free again, so a deferred observation is retried.
fn observe_off_pump(
    identity: &StreamIdentity,
    control: &Arc<StreamControl>,
    title: bool,
    observe: impl FnOnce(&StreamIdentity, &ObservationMailbox) + Send + 'static,
) -> bool {
    let Some(permit) = identity.gate.try_auxiliary(title) else {
        return false;
    };
    spawn_observer(identity, control, permit, observe)
}

fn spawn_observer(
    identity: &StreamIdentity,
    control: &Arc<StreamControl>,
    permit: AuxiliaryPermit,
    observe: impl FnOnce(&StreamIdentity, &ObservationMailbox) + Send + 'static,
) -> bool {
    let identity = identity.clone();
    let mailbox = ObservationMailbox {
        generation: control.mailbox().generation,
        control: control.clone(),
    };
    std::thread::Builder::new()
        .name("project-frame-observe".into())
        .spawn(move || {
            if mailbox.control.generation_is_live(mailbox.generation) && identity.check().is_ok() {
                observe(&identity, &mailbox);
            }
            drop(permit);
            mailbox.signal(|_| {});
        })
        .map_err(|error| tracing::debug!("project frame observer did not start: {error}"))
        .is_ok()
}

struct ObservationMailbox {
    control: Arc<StreamControl>,
    generation: u64,
}

impl ObservationMailbox {
    fn signal(&self, update: impl FnOnce(&mut Mailbox)) {
        self.control.signal(|mailbox| {
            if !mailbox.stopped && mailbox.generation == self.generation {
                update(mailbox);
                mailbox.signaled = true;
            }
        });
    }
}

struct RawFrame {
    raster_sequence: u64,
    page: ProjectPage,
    revision: Option<u64>,
    session_id: u32,
    data: String,
    geometry: Geometry,
}

#[derive(Clone, Copy, Debug)]
struct Geometry {
    width: f64,
    height: f64,
    offset_top: f64,
    page_scale: f64,
    timestamp: Option<f64>,
}

#[derive(Default)]
struct SurfaceBaseline(Option<(u64, Geometry, SystemTime)>, Option<ShownPixels>);

/// The pixels of the newest admitted raster: a frame with the same pixels, surface and document
/// repeats it and keeps its raster stamp.
struct ShownPixels {
    raster: u64,
    data: String,
    geometry: Geometry,
    page: ProjectPage,
}

impl SurfaceBaseline {
    #[cfg(test)]
    fn observe(
        &mut self,
        gate: &TabGate,
        raster: &Mutex<u64>,
        geometry: Geometry,
    ) -> (Option<FrameStamp>, bool) {
        self.observe_pixels(gate, raster, geometry, None)
    }

    fn observe_pixels(
        &mut self,
        gate: &TabGate,
        raster: &Mutex<u64>,
        geometry: Geometry,
        pixels: Option<(&ProjectPage, &str)>,
    ) -> (Option<FrameStamp>, bool) {
        let pixels = pixels.filter(|(_, data)| !data.is_empty());
        let repeat = pixels.and_then(|(page, data)| {
            self.1
                .as_ref()
                .filter(|shown| {
                    shown.data == data
                        && shown.geometry.same_surface(&geometry)
                        && &shown.page == page
                })
                .map(|shown| shown.raster)
        });
        let captured_at = geometry.capture_time();
        if !geometry.valid() || (geometry.timestamp.is_some() && captured_at.is_none()) {
            tracing::debug!(
                ?geometry,
                "Project Browser screencast geometry is ambiguous"
            );
            let invalidated = !captured_at
                .zip(self.0)
                .is_some_and(|(at, (_, _, last))| at < last)
                && gate.revoke_ambiguous_surface(captured_at);
            return (None, invalidated);
        }
        let (baseline_revision, changed) = match self.0 {
            Some((revision, last, captured)) => {
                if captured_at.is_some_and(|time| time < captured) {
                    return (None, false);
                }
                let changed = !last.same_surface(&geometry);
                if changed {
                    tracing::debug!(
                        from = ?last,
                        to = ?geometry,
                        "Project Browser screencast surface changed"
                    );
                }
                (Some(revision), changed)
            }
            None => (None, false),
        };
        let (admitted, invalidated) =
            gate.admit_surface(captured_at, baseline_revision, changed, raster, repeat);
        if let (Some((revision, _)), Some(captured)) = (admitted, captured_at) {
            self.0 = Some((revision, geometry, captured));
        }
        if let (Some((_, stamped)), Some((page, data))) = (admitted, pixels) {
            if repeat != Some(stamped) {
                self.1 = Some(ShownPixels {
                    raster: stamped,
                    data: data.to_string(),
                    geometry,
                    page: page.clone(),
                });
            }
        }
        (
            admitted.map(|(revision, raster)| FrameStamp {
                revision,
                raster,
            }),
            invalidated,
        )
    }

    /// Carries a verified surface into `revision`, so a later change at that revision still
    /// advances it; false when a frame already showed another surface there.
    fn rebase(&mut self, gate: &TabGate, revision: u64, geometry: Geometry) -> bool {
        match self.0 {
            Some((current, last, _)) if current == revision => last.same_surface(&geometry),
            _ => gate.spatial_since(revision).is_some_and(|since| {
                self.0 = Some((revision, geometry, since));
                true
            }),
        }
    }
}

impl Geometry {
    fn capture_time(self) -> Option<SystemTime> {
        self.timestamp
            .and_then(|seconds| UNIX_EPOCH.checked_add(Duration::try_from_secs_f64(seconds).ok()?))
    }

    fn valid(&self) -> bool {
        positive(self.width)
            && positive(self.height)
            && positive(self.page_scale)
            && (0.0..self.height).contains(&self.offset_top)
            && self.timestamp.is_none_or(positive)
    }

    fn matches_image(&self, width: u32, height: u32) -> bool {
        let height_dip = self.height - self.offset_top;
        if !self.valid() {
            return false;
        }
        let scale = (f64::from(width) / self.width).min(f64::from(height) / height_dip);
        // Account for capture dimensions rounded in Chrome, and for integral DIP metadata.
        (self.width * scale - f64::from(width)).abs() <= 3.0
            && (height_dip * scale - f64::from(height)).abs() <= 3.0
    }

    fn css_viewport(&self, zoom: f64, dpr: f64) -> Option<Viewport> {
        let scale = zoom * self.page_scale;
        let width = self.width / scale;
        let height = (self.height - self.offset_top) / scale;
        (width.is_finite() && width > 0.0 && height.is_finite() && height > 0.0).then_some(
            Viewport {
                width,
                height,
                device_scale_factor: dpr,
            },
        )
    }

    fn same_surface(&self, other: &Self) -> bool {
        self.width == other.width
            && self.height == other.height
            && self.offset_top == other.offset_top
            && self.page_scale == other.page_scale
    }
}

/// CSS layout and visual viewport sizes, in CSS pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Extents {
    layout: (f64, f64),
    visual: (f64, f64),
}

impl Extents {
    fn matches(self, other: Self) -> bool {
        let close = |a: (f64, f64), b: (f64, f64)| {
            (a.0 - b.0).abs() <= EXTENT_TOLERANCE && (a.1 - b.1).abs() <= EXTENT_TOLERANCE
        };
        close(self.layout, other.layout) && close(self.visual, other.visual)
    }
}

#[derive(Clone, Copy, Debug)]
struct ZoomSample {
    revision: u64,
    zoom: f64,
    page_scale: f64,
    page_confirmed: bool,
    extents: Extents,
    until: Instant,
}

impl ZoomSample {
    fn of(
        revision: u64,
        metrics: Page::GetLayoutMetricsReturnObject,
        until: Instant,
    ) -> Option<Self> {
        let visual = metrics.css_visual_viewport;
        let layout = metrics.css_layout_viewport;
        let zoom = visual.zoom?;
        (positive(zoom) && positive(visual.scale)).then_some(Self {
            revision,
            zoom,
            page_scale: visual.scale,
            page_confirmed: true,
            extents: Extents {
                layout: (
                    f64::from(layout.client_width),
                    f64::from(layout.client_height),
                ),
                visual: (visual.client_width, visual.client_height),
            },
            until,
        })
    }

    fn matches(self, geometry: Geometry) -> bool {
        (self.page_scale - geometry.page_scale).abs() <= 0.01
    }

    fn drifted_from(self, authorizing: Option<Self>) -> bool {
        authorizing.is_none_or(|authorizing| {
            authorizing.zoom != self.zoom || !authorizing.extents.matches(self.extents)
        })
    }

    fn contradicts(self, authorized_geometry: Geometry, authorizing: Option<Self>) -> bool {
        self.drifted_from(authorizing) || !self.matches(authorized_geometry)
    }

    fn same_transform(self, authorized: Self) -> bool {
        self.zoom == authorized.zoom
            && self.page_scale == authorized.page_scale
            && self.extents.matches(authorized.extents)
    }
}

/// Layout evidence of the mapping: fresh samples keep it alive, while the sample that first
/// authorized the current revision bounds how far later samples may drift from it.
#[derive(Default)]
struct LayoutEvidence {
    latest: Option<ZoomSample>,
    authorizing: Option<ZoomSample>,
}

impl LayoutEvidence {
    fn pinned(&self, revision: u64) -> Option<ZoomSample> {
        self.authorizing
            .filter(|authorizing| authorizing.revision == revision)
    }

    /// Pins `sample` as the authorizing sample of its revision unless one is pinned already.
    fn authorize(&mut self, sample: ZoomSample) -> ZoomSample {
        *self
            .authorizing
            .insert(self.pinned(sample.revision).unwrap_or(sample))
    }

    /// A capture verified the transform its candidate was authorized with: the next revision
    /// keeps that pin and the verifying sample.
    fn carry(&mut self, authorizing: ZoomSample, verified: ZoomSample) {
        self.authorizing = Some(ZoomSample {
            revision: verified.revision,
            ..authorizing
        });
        self.latest = Some(verified);
    }

    /// Whether `sample` contradicts the transform that authorized the raster shown at its
    /// revision: an authorized raster (`authorized`) without its authorizing sample fails closed.
    fn contradicted_by(&self, sample: ZoomSample, authorized: Option<Geometry>) -> bool {
        let pinned = self.pinned(sample.revision);
        match authorized {
            Some(geometry) => sample.contradicts(geometry, pinned),
            None => pinned.is_some() && sample.drifted_from(pinned),
        }
    }

    /// A fresh sample extends the mapping unless it drifted from the authorizing sample.
    #[cfg(test)]
    fn refresh(
        &mut self,
        gate: &TabGate,
        sample: ZoomSample,
        authorized: Option<Geometry>,
    ) -> Result<(), SpatialChange> {
        if self.contradicted_by(sample, authorized) {
            return Err(SpatialChange::MappingContradicted);
        }
        if gate.refresh_mapping(sample.revision, Instant::now(), sample.until) {
            self.latest = Some(sample);
        }
        Ok(())
    }
}

struct QualifiedCapture {
    frame: Frame,
    generation: u64,
    page: ProjectPage,
    verified: Option<ZoomSample>,
    authorizing: ZoomSample,
}

#[derive(Clone, Copy)]
struct ClipPlan {
    pane: crate::PaneMetrics,
    dpr: f64,
    scale: f64,
    x: f64,
    y: f64,
}

/// What a qualifying capture must show, fixed before it is requested.
struct QualifyingPlan {
    generation: u64,
    url: String,
    view: (f64, f64),
    clip: Option<ClipPlan>,
}

impl QualifyingPlan {
    /// The frame of Chrome's answer, once its JPEG decodes to the planned image: a clipped capture
    /// at its planned size, or the whole view at the view's aspect ratio, scaled down to
    /// `max_side` when larger.
    fn frame(
        &self,
        answered: u64,
        data: &str,
        quality: u32,
        max_side: u32,
    ) -> Option<(Frame, u64)> {
        if data.len() > MAX_BASE64_BYTES {
            return None;
        }
        let mut jpeg = base64::prelude::BASE64_STANDARD.decode(data).ok()?;
        let (mut width, mut height) = jpeg_dimensions(&jpeg)?;
        let dpr = match self.clip {
            Some(clip) => {
                let expected = |side: u32| f64::from(side) * clip.dpr * clip.scale;
                if (f64::from(width) - expected(clip.pane.width)).abs() > 1.0
                    || (f64::from(height) - expected(clip.pane.height)).abs() > 1.0
                {
                    return None;
                }
                clip.dpr
            }
            None => {
                let (view_width, view_height) = self.view;
                if !positive(view_width)
                    || !positive(view_height)
                    || (f64::from(height) - view_height * f64::from(width) / view_width).abs() > 2.0
                {
                    return None;
                }
                if width.max(height) > max_side {
                    let policy = ImagePolicy {
                        max_side,
                        preferred_side: max_side,
                        format: ImageFormat::Jpeg,
                        quality: Some(u8::try_from(quality).ok()?),
                        ..ImagePolicy::default()
                    };
                    jpeg = resize_to_policy(&jpeg, "image/jpeg", &policy).ok()?.0;
                    (width, height) = jpeg_dimensions(&jpeg)?;
                }
                1.0
            }
        };
        if jpeg.len() > MAX_JPEG_BYTES || width.max(height) > max_side {
            return None;
        }
        let frame = Frame {
            stamp: FrameStamp {
                revision: answered,
                raster: 0,
            },
            spatial_input: false,
            width,
            height,
            url: self.url.clone(),
            title: String::new(),
            viewport: Viewport {
                width: self.view.0,
                height: self.view.1,
                device_scale_factor: dpr,
            },
            jpeg: jpeg.into(),
        };
        Some((frame, self.generation))
    }
}

impl RawFrame {
    fn decode(&self, max_side: u32) -> Result<(Arc<[u8]>, u32, u32), &'static str> {
        let jpeg = base64::prelude::BASE64_STANDARD
            .decode(&self.data)
            .ok()
            .filter(|data| data.len() <= MAX_JPEG_BYTES)
            .ok_or("invalid or oversized screencast JPEG")?;
        let (width, height) = jpeg_dimensions(&jpeg).ok_or("invalid screencast JPEG dimensions")?;
        if width.max(height) > max_side {
            return Err("oversized screencast JPEG dimensions");
        }
        if !self.geometry.matches_image(width, height) {
            return Err("screencast image geometry mismatch");
        }
        Ok((jpeg.into(), width, height))
    }

    fn paint(
        &self,
        identity: &StreamIdentity,
        max_side: u32,
        zoom: Option<ZoomSample>,
        title: Option<&TitleSample>,
    ) -> Result<Frame, Rejection> {
        let revision = self.revision.ok_or(Rejection::Stale)?;
        let (jpeg, width, height) = self.decode(max_side).map_err(Rejection::Undecodable)?;
        let mapping = self.mapping_at(&identity.gate, self.page.has_root(), zoom, Instant::now());
        let viewport = mapping
            .map(|(viewport, _)| viewport)
            .or_else(|| self.geometry.css_viewport(1.0, 1.0))
            .ok_or(Rejection::InvalidViewport)?;
        let url = if self.page.has_root() {
            if identity.gate.awaits_post_commit_capture() && !self.page.previous_url.is_empty() {
                self.page.previous_url.to_string()
            } else {
                self.page.url.to_string()
            }
        } else {
            bounded_url(&identity.tab.cached_target_info().url, None).to_string()
        };
        Ok(Frame {
            stamp: FrameStamp {
                revision,
                raster: self.raster_sequence,
            },
            spatial_input: mapping.is_some(),
            width,
            height,
            url,
            title: title_for(revision, title),
            viewport,
            jpeg,
        })
    }

    #[cfg(test)]
    fn mapping(
        &self,
        gate: &TabGate,
        sample: Option<ZoomSample>,
    ) -> Option<(Viewport, ZoomSample)> {
        self.mapping_at(gate, self.page.has_root(), sample, Instant::now())
    }

    /// The coordinate mapping of this raster under a fresh layout sample of its revision; none
    /// while a same-document commit awaits its capture.
    fn mapping_at(
        &self,
        gate: &TabGate,
        has_root: bool,
        sample: Option<ZoomSample>,
        now: Instant,
    ) -> Option<(Viewport, ZoomSample)> {
        let revision = self.revision?;
        let sample = sample.filter(|sample| {
            sample.revision == revision && now < sample.until && sample.matches(self.geometry)
        })?;
        if !has_root || gate.awaits_post_commit_capture() {
            return None;
        }
        let emulation = gate.effective_emulation(revision);
        let dpr = emulation.dpr()? * sample.zoom;
        if !positive(dpr) {
            return None;
        }
        let mut viewport = self.geometry.css_viewport(sample.zoom, dpr)?;
        let shows = |(width, height): (u32, u32)| {
            (self.geometry.width - f64::from(width)).abs() <= 2.0
                && (self.geometry.height - self.geometry.offset_top - f64::from(height)).abs()
                    <= 2.0
        };
        if let EffectiveEmulation::Pane(pane) = emulation {
            if !shows((pane.width, pane.height)) {
                return None;
            }
            if self.geometry.page_scale == 1.0 && sample.zoom == 1.0 {
                viewport.width = f64::from(pane.width);
                viewport.height = f64::from(pane.height);
            }
        } else if gate.tool_dims(revision).is_some_and(|size| !shows(size)) {
            return None;
        }
        Some((viewport, sample))
    }
}

fn positive(value: f64) -> bool {
    value.is_finite() && value > 0.0
}

fn within<T>(duration: Duration, call: impl FnOnce() -> T) -> T {
    let _deadline = CommandDeadlineGuard::new(Instant::now() + duration);
    call()
}

const INACTIVE_PAGE: &str = "Not attached to an active page";
const INACTIVE_PAGE_RETRY: Duration = Duration::from_millis(10);

/// Chrome refuses Page commands for the few milliseconds after it answers a navigation while
/// the tab's frame host is swapped; only that refusal is retried, within the same budget.
fn while_page_activates(
    budget: Duration,
    mut call: impl FnMut() -> Result<(), String>,
) -> Result<(), String> {
    let deadline = Instant::now() + budget;
    loop {
        let result = {
            let _deadline = CommandDeadlineGuard::new(deadline);
            call()
        };
        match result {
            Err(error)
                if error.contains(INACTIVE_PAGE)
                    && Instant::now() + INACTIVE_PAGE_RETRY < deadline =>
            {
                thread::sleep(INACTIVE_PAGE_RETRY);
            }
            result => return result,
        }
    }
}

fn unix_seconds(now: SystemTime) -> f64 {
    now.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

struct TitleSample {
    revision: u64,
    title: String,
}

fn read_title(identity: &StreamIdentity, revision: u64, context: String) -> Option<TitleSample> {
    let response = within(TITLE_BUDGET, || {
        identity.tab.call_method(Runtime::Evaluate {
            expression: "document.title".into(),
            return_by_value: Some(true),
            generate_preview: Some(false),
            silent: Some(true),
            await_promise: Some(false),
            include_command_line_api: Some(false),
            user_gesture: Some(false),
            object_group: None,
            context_id: None,
            throw_on_side_effect: Some(true),
            timeout: Some(TITLE_BUDGET.as_secs_f64() * 1000.0),
            disable_breaks: Some(true),
            repl_mode: None,
            allow_unsafe_eval_blocked_by_csp: None,
            unique_context_id: Some(context),
            serialization_options: None,
        })
    })
    .ok()?;
    if response.exception_details.is_some() {
        return None;
    }
    Some(TitleSample {
        revision,
        title: bounded_title(response.result.value?.as_str()?),
    })
}

fn title_for(revision: u64, sample: Option<&TitleSample>) -> String {
    sample
        .filter(|sample| sample.revision == revision)
        .map(|sample| sample.title.clone())
        .unwrap_or_default()
}

fn bounded_title(title: &str) -> String {
    let mut units = title.encode_utf16();
    let mut bounded = String::from_utf16_lossy(&units.by_ref().take(512).collect::<Vec<_>>());
    if units.next().is_some() {
        bounded.push('…');
    }
    bounded
}

struct Started<'a> {
    tab: &'a Tab,
    listener: ScreencastListener,
}

impl Drop for Started<'_> {
    fn drop(&mut self) {
        let _ = self.tab.remove_event_listener(&self.listener);
        let _ = while_page_activates(CDP_BUDGET, || screencast::stop_screencast(self.tab));
    }
}

fn start<'a>(
    tab: &'a Tab,
    world: WorldManager,
    gate: Arc<TabGate>,
    raster_sequence: Arc<Mutex<u64>>,
    surface: Arc<Mutex<SurfaceBaseline>>,
    control: &Arc<StreamControl>,
    quality: u32,
    max_side: u32,
) -> Result<Started<'a>, StreamFailure> {
    let generation = control.begin_generation();
    let target_id = tab.get_target_id().clone();
    let listener = tab
        .add_event_listener(Arc::new({
            let control = control.clone();
            move |event: &Event| {
                if !control.generation_is_live(generation) {
                    return;
                }
                match event {
                    Event::PageFrameResized(_) => {
                        gate.invalidate_spatial_for(SpatialChange::FrameResized);
                        control.pane_changed();
                        crate::changes::notify(crate::changes::BrowserChange::Tabs);
                    }
                    Event::PageScreencastFrame(event) => {
                        let params = &event.params;
                        let meta = &params.metadata;
                        let geometry = Geometry {
                            width: meta.device_width,
                            height: meta.device_height,
                            offset_top: meta.offset_top,
                            page_scale: meta.page_scale_factor,
                            timestamp: meta.timestamp,
                        };
                        let page = world.project_page(&target_id);
                        let (stamp, invalidated) = {
                            let mut surface = surface.lock().unwrap_or_else(|e| e.into_inner());
                            if control.generation_is_live(generation)
                                && !page.cutoff.zip(geometry.timestamp).is_some_and(
                                    |(cutoff, captured)| captured < unix_seconds(cutoff),
                                )
                            {
                                let pixels = (params.data.len() <= MAX_BASE64_BYTES)
                                    .then_some((&page, params.data.as_str()));
                                surface.observe_pixels(&gate, &raster_sequence, geometry, pixels)
                            } else {
                                (None, false)
                            }
                        };
                        if invalidated {
                            gate.wake_spatial();
                        }
                        let data = (stamp.is_some() && params.data.len() <= MAX_BASE64_BYTES)
                            .then(|| params.data.clone())
                            .unwrap_or_default();
                        control.push_frame(
                            generation,
                            RawFrame {
                                raster_sequence: stamp.map_or(0, |stamp| stamp.raster),
                                data,
                                page,
                                revision: stamp.map(|stamp| stamp.revision),
                                session_id: params.session_id,
                                geometry,
                            },
                        );
                    }
                    _ => {}
                }
            }
        }))
        .map_err(|_| unavailable("screencast listener failed"))?;
    let started = Started {
        tab,
        listener,
    };
    while_page_activates(CDP_BUDGET, || {
        screencast::start_screencast(tab, quality, Some(max_side), Some(max_side))
    })
    .map_err(|_| unavailable("screencast start failed"))?;
    Ok(started)
}

pub fn jpeg_dimensions(mut data: &[u8]) -> Option<(u32, u32)> {
    data = data.strip_prefix(&[0xff, 0xd8])?;
    while let Some(rest) = data.strip_prefix(&[0xff]) {
        data = rest;
        while let Some(rest) = data.strip_prefix(&[0xff]) {
            data = rest;
        }
        let (&marker, rest) = data.split_first()?;
        if matches!(marker, 0x00 | 0xd8 | 0xd9 | 0xda) {
            return None;
        }
        let len = u16::from_be_bytes(rest.get(..2)?.try_into().ok()?) as usize;
        if len < 2 {
            return None;
        }
        let segment = rest.get(..len)?;
        if matches!(marker, 0xc0..=0xcf) && !matches!(marker, 0xc4 | 0xc8 | 0xcc) {
            let height = u32::from(u16::from_be_bytes(segment.get(3..5)?.try_into().ok()?));
            let width = u32::from(u16::from_be_bytes(segment.get(5..7)?.try_into().ok()?));
            return (width != 0 && height != 0).then_some((width, height));
        }
        data = &rest[len..];
    }
    None
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_chromes_inactive_page_refusal_is_retried_and_only_within_the_budget() {
        const REFUSED: &str =
            "Failed to start browser screencast: Method call error -32000: Not attached to an active page";
        const BROKEN: &str =
            "Failed to start browser screencast: Method call error -32000: Internal error";
        let mut calls = 0;
        let swapped = while_page_activates(CDP_BUDGET, || {
            calls += 1;
            if calls < 3 {
                Err(REFUSED.to_string())
            } else {
                Ok(())
            }
        });
        assert_eq!((swapped, calls), (Ok(()), 3), "a page swap is waited out");
        let mut calls = 0;
        let broken = while_page_activates(CDP_BUDGET, || {
            calls += 1;
            Err(BROKEN.to_string())
        });
        assert_eq!(
            (broken, calls),
            (Err(BROKEN.to_string()), 1),
            "any other refusal ends the attempt at once"
        );
        let budget = Duration::from_millis(60);
        let started = Instant::now();
        let mut calls = 0;
        let never = while_page_activates(budget, || {
            calls += 1;
            Err(REFUSED.to_string())
        });
        let waited = started.elapsed();
        assert_eq!(never, Err(REFUSED.to_string()));
        assert!(calls > 1, "the refusal was retried: {calls}");
        assert!(
            waited + INACTIVE_PAGE_RETRY >= budget && waited < budget + Duration::from_secs(1),
            "a page that never activates is refused once the budget ends: {waited:?}"
        );
    }

    #[test]
    fn a_same_document_commit_maps_no_screencast_frame_and_asks_for_a_capture_until_one_answers() {
        let (gate, painted, _) = painted_pane();
        let shown = |revision| RawFrame {
            session_id: 0,
            raster_sequence: 1,
            page: ProjectPage::rooted("https://example.test/"),
            revision: Some(revision),
            data: String::new(),
            geometry: PANE_SURFACE,
        };
        let mapped = |revision| {
            shown(revision)
                .mapping(&gate, Some(sample(revision, 1.0, PANE_EXTENTS)))
                .is_some()
        };
        assert!(mapped(painted));
        let now = Instant::now();
        let soon = now + Duration::from_millis(1);
        let mut schedule = QualifySchedule::default();
        assert!(!schedule.due(soon, false));

        gate.invalidate_spatial_for_same_document(SystemTime::now());
        let fenced = gate.display_revision();
        assert!(gate.awaits_post_commit_capture());
        assert!(!mapped(fenced), "screencast frames stay display-only");
        assert!(schedule.due(soon, true));
        assert!(
            !schedule.due(soon + Duration::from_millis(10), true),
            "one capture per retry interval"
        );
        let retry = soon + QUALIFY_RETRY;
        assert!(schedule.due(retry, true));

        let frame = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        assert!(frame.begin_qualifying_capture(frame.snapshot_mark(), true));
        let refused = scripted::<&str>(vec![Reply::Answered(None)]);
        assert_eq!(
            await_capture(&frame, refused, Instant::now() + CAPTURE_HOLD),
            None
        );
        drop(frame);
        assert!(
            gate.awaits_post_commit_capture(),
            "an answer without pixels proves nothing"
        );
        let frame = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        let mark = frame.snapshot_mark();
        assert!(frame.begin_qualifying_capture(mark, true));
        let replies = scripted(vec![Reply::Pending, Reply::Answered(Some("pixels"))]);
        let (qualified, _) = await_capture(&frame, replies, Instant::now() + CAPTURE_HOLD).unwrap();
        drop(frame);
        assert!(
            gate.awaits_post_commit_capture(),
            "the answer waits for its frame to reach a viewer"
        );
        assert!(!mapped(qualified));
        assert!(gate.refresh_mapping(qualified, Instant::now(), Instant::now() + ZOOM_VALIDITY));
        assert!(gate.publish_post_commit(qualified, mark.generation(), true));
        assert!(!gate.awaits_post_commit_capture());
        assert!(mapped(qualified));
        assert!(!mapped(fenced));
        assert!(!schedule.due(retry + QUALIFY_RETRY, false));
    }

    fn jpeg_header(width: u16, height: u16) -> String {
        let [h1, h0] = height.to_be_bytes();
        let [w1, w0] = width.to_be_bytes();
        base64::prelude::BASE64_STANDARD
            .encode([0xff, 0xd8, 0xff, 0xc2, 0, 8, 8, h1, h0, w1, w0, 3])
    }

    #[test]
    fn a_qualifying_frame_needs_the_planned_image_and_carries_its_commit_and_address() {
        let clip = ClipPlan {
            pane: PANE,
            dpr: 1.8,
            scale: 1.0,
            x: 0.0,
            y: 0.0,
        };
        let clipped = QualifyingPlan {
            generation: 7,
            url: "https://example.test/?b".into(),
            view: (649.0, 499.0),
            clip: Some(clip),
        };
        let planned = jpeg_header(1168, 898);
        let (frame, qualifies) = clipped
            .frame(42, &planned, 78, 2560)
            .expect("the planned capture");
        assert_eq!(
            (frame.stamp.revision, Some(qualifies), frame.url.as_str()),
            (42, Some(7), "https://example.test/?b")
        );
        assert_eq!((frame.width, frame.height), (1168, 898));
        assert_eq!(
            (
                frame.viewport.width,
                frame.viewport.height,
                frame.viewport.device_scale_factor
            ),
            (649.0, 499.0, 1.8)
        );
        assert!(
            !frame.spatial_input,
            "only a verified layout makes it interactive"
        );
        assert!(clipped.frame(42, "not base64!", 78, 2560).is_none());
        assert!(clipped
            .frame(
                42,
                &base64::prelude::BASE64_STANDARD.encode(b"no jpeg"),
                78,
                2560
            )
            .is_none());
        assert!(
            clipped
                .frame(42, &jpeg_header(1100, 898), 78, 2560)
                .is_none(),
            "another size than planned"
        );

        let whole = QualifyingPlan {
            clip: None,
            view: (640.0, 480.0),
            ..clipped
        };
        let (frame, _) = whole.frame(42, &jpeg_header(1280, 960), 78, 2560).unwrap();
        assert_eq!((frame.width, frame.height), (1280, 960));
        assert_eq!(
            (
                frame.viewport.width,
                frame.viewport.height,
                frame.viewport.device_scale_factor
            ),
            (640.0, 480.0, 1.0)
        );
        assert!(
            whole.frame(42, &jpeg_header(1280, 900), 78, 2560).is_none(),
            "another aspect ratio than the view"
        );

        let mut large = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut large, 70)
            .encode_image(&image::RgbImage::from_pixel(
                1600,
                1200,
                image::Rgb([20, 60, 200]),
            ))
            .unwrap();
        let large = base64::prelude::BASE64_STANDARD.encode(large);
        let scaled = whole
            .frame(42, &large, 78, 800)
            .expect("a whole view larger than the stream is scaled down, not dropped")
            .0;
        assert_eq!((scaled.width, scaled.height), (800, 600));
        assert_eq!(jpeg_dimensions(&scaled.jpeg), Some((800, 600)));
    }

    #[test]
    fn a_stale_only_initial_frame_restarts_the_cast_once_within_the_first_deadline() {
        let now = Instant::now();
        let mut watch = FrameWatch::new(now);
        watch.candidate(now);
        let just_before = now + RESUME_FRAME_BUDGET - Duration::from_millis(1);
        assert!(matches!(
            watch.poll(Some(1), just_before),
            Ok(FrameWatchAction::Wait)
        ));
        assert!(matches!(
            watch.poll(Some(1), now + RESUME_FRAME_BUDGET),
            Ok(FrameWatchAction::Prime)
        ));
        watch.candidate(now + RESUME_FRAME_BUDGET * 2);
        assert!(matches!(
            watch.poll(Some(2), now + RESUME_FRAME_BUDGET * 3),
            Ok(FrameWatchAction::Wait)
        ));
        assert!(matches!(
            watch.poll(Some(2), now + FIRST_FRAME_BUDGET),
            Err(StreamFailure::Unavailable)
        ));
    }

    #[test]
    fn frames_published_to_a_paused_viewer_are_not_rejections() {
        let now = Instant::now();
        let mut watch = FrameWatch::new(now);
        watch.delivered(1);
        for ms in (100..7_000).step_by(100) {
            watch.candidate(now + Duration::from_millis(ms));
            watch.accepted();
        }
        let later = now + Duration::from_secs(7);
        assert!(matches!(
            watch.poll(Some(1), later),
            Ok(FrameWatchAction::Wait)
        ));
        watch.candidate(later);
        assert!(matches!(
            watch.poll(
                Some(1),
                later + FIRST_FRAME_BUDGET - Duration::from_millis(1)
            ),
            Ok(FrameWatchAction::Wait)
        ));
        assert!(matches!(
            watch.poll(Some(1), later + FIRST_FRAME_BUDGET),
            Err(StreamFailure::Unavailable)
        ));
    }

    #[test]
    fn a_duplicate_undecodable_raster_keeps_its_rejection_and_never_restarts_the_cast() {
        let now = Instant::now();
        let mut watch = FrameWatch::new(now);
        let jpeg = [0xff, 0xd8, 0xff, 0xc2, 0, 8, 8, 0x01, 0xe0, 0x02, 0x80, 3];
        let raw = |data: String| RawFrame {
            session_id: 0,
            raster_sequence: 0,
            page: ProjectPage::default(),
            revision: Some(1),
            data,
            geometry: Geometry {
                page_scale: 0.5,
                ..geometry(Some(100.0))
            },
        };
        let shown = raw(base64::prelude::BASE64_STANDARD.encode(jpeg));
        assert!(shown.decode(640).is_ok());
        let malformed = raw(base64::prelude::BASE64_STANDARD.encode(&jpeg[..10]));
        for copy in 0..2 {
            let duplicate = raw(malformed.data.clone());
            watch.candidate(now + Duration::from_millis(100 * copy));
            let reason = duplicate.decode(640).unwrap_err();
            watch.last_rejection = Rejection::Undecodable(reason);
            assert_eq!(reason, "invalid screencast JPEG dimensions");
        }
        assert!(matches!(
            watch.poll(Some(1), now + RESUME_FRAME_BUDGET * 2),
            Ok(FrameWatchAction::Wait)
        ));
        assert!(matches!(
            watch.poll(Some(1), now + FIRST_FRAME_BUDGET),
            Err(StreamFailure::Unavailable)
        ));
        assert_eq!(
            watch.last_rejection.reason(),
            "invalid screencast JPEG dimensions"
        );
    }

    #[test]
    fn initial_restart_follows_only_stale_revisions() {
        let now = Instant::now();
        for rejection in [
            Rejection::Undecodable("screencast image geometry mismatch"),
            Rejection::InvalidViewport,
        ] {
            let mut watch = FrameWatch::new(now);
            watch.candidate(now);
            watch.last_rejection = rejection;
            for ms in [1_000, 3_000, 5_999] {
                assert!(matches!(
                    watch.poll(Some(1), now + Duration::from_millis(ms)),
                    Ok(FrameWatchAction::Wait)
                ));
            }
            assert!(matches!(
                watch.poll(Some(1), now + FIRST_FRAME_BUDGET),
                Err(StreamFailure::Unavailable)
            ));
        }
        let mut stale = FrameWatch::new(now);
        stale.candidate(now);
        stale.last_rejection = Rejection::InvalidViewport;
        assert!(matches!(
            stale.poll(Some(1), now + RESUME_FRAME_BUDGET),
            Ok(FrameWatchAction::Wait)
        ));
        stale.candidate(now + RESUME_FRAME_BUDGET);
        assert!(matches!(
            stale.poll(Some(1), now + RESUME_FRAME_BUDGET),
            Ok(FrameWatchAction::Prime)
        ));
    }

    const PANE: crate::PaneMetrics = crate::PaneMetrics {
        width: 649,
        height: 499,
        device_scale_factor: Some(1.8),
        zoom: 1.0,
    };

    const PANE_EXTENTS: Extents = Extents {
        layout: (649.0, 499.0),
        visual: (649.0, 499.0),
    };

    fn sample(revision: u64, zoom: f64, extents: Extents) -> ZoomSample {
        ZoomSample {
            revision,
            zoom,
            page_scale: 1.0,
            page_confirmed: true,
            extents,
            until: Instant::now() + ZOOM_VALIDITY,
        }
    }

    fn stamped(at: SystemTime, geometry: Geometry) -> Geometry {
        Geometry {
            timestamp: Some(unix_seconds(at)),
            ..geometry
        }
    }

    const PANE_SURFACE: Geometry = Geometry {
        width: 649.0,
        height: 499.0,
        offset_top: 0.0,
        page_scale: 1.0,
        timestamp: None,
    };

    const CAPTURE_SURFACE: Geometry = Geometry {
        width: 1169.0,
        height: 899.0,
        ..PANE_SURFACE
    };

    fn scripted<T: Send + 'static>(
        replies: Vec<Reply<T>>,
    ) -> impl FnMut() -> Reply<T> + Send + 'static {
        let mut replies = replies.into_iter();
        move || replies.next().unwrap_or(Reply::Pending)
    }

    fn painted_pane() -> (Arc<TabGate>, u64, ZoomSample) {
        let gate = Arc::new(TabGate::default());
        gate.set_effective_emulation(EffectiveEmulation::Pane(PANE));
        let painted = gate.display_revision();
        let authorized = sample(painted, 1.0, PANE_EXTENTS);
        assert!(gate.refresh_mapping(painted, Instant::now(), authorized.until));
        assert!(gate.publish_recent_spatial(painted));
        (gate, painted, authorized)
    }

    fn accepts(gate: &Arc<TabGate>, token: u64) -> bool {
        let input = gate.acquire(GateUse::Input, Instant::now()).unwrap();
        input.accepts_spatial(&token.to_string())
    }

    #[test]
    fn an_answered_capture_publishes_under_the_next_revision_once_a_fresh_sample_matches() {
        let (gate, painted, authorized) = painted_pane();
        let guard = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        assert!(guard.begin_capture(gate.display_revision()));
        assert!(!accepts_while_held(&gate), "input waits for the capture");
        let replies = scripted(vec![
            Reply::Pending,
            Reply::Pending,
            Reply::Answered(Some("sharp")),
        ]);
        let (answered, shot) =
            await_capture(&guard, replies, Instant::now() + CAPTURE_HOLD).unwrap();
        drop(guard);
        assert_eq!(shot, "sharp");
        assert!(answered > painted);
        assert!(
            !accepts(&gate, painted),
            "the painted token was retired by the capture"
        );
        assert!(
            !gate.publish_recent_spatial(answered),
            "needs a sample taken after the answer"
        );
        let fresh = sample(answered, 1.0, PANE_EXTENTS);
        assert!(fresh.same_transform(authorized));
        assert_eq!(
            gate.effective_emulation(answered),
            EffectiveEmulation::Pane(PANE)
        );
        let mut surface = SurfaceBaseline::default();
        assert!(surface.rebase(&gate, answered, PANE_SURFACE));
        assert!(gate.refresh_mapping(answered, Instant::now(), fresh.until));
        assert!(gate.publish_recent_spatial(answered));
        assert!(accepts(&gate, answered));
        assert!(!accepts(&gate, painted));
        let reasons = gate.spatial_changes();
        assert_eq!(
            reasons[reasons.len() - 2..]
                .iter()
                .map(|(_, reason)| *reason)
                .collect::<Vec<_>>(),
            [
                SpatialChange::CaptureStarted,
                SpatialChange::CaptureFinished
            ]
        );
    }

    fn accepts_while_held(gate: &Arc<TabGate>) -> bool {
        gate.acquire(GateUse::Input, Instant::now() + Duration::from_millis(5))
            .is_ok()
    }

    #[test]
    fn a_transform_change_across_the_capture_leaves_the_capture_display_only() {
        let (gate, painted, authorized) = painted_pane();
        let guard = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        assert!(guard.begin_capture(gate.display_revision()));
        let replies = scripted(vec![Reply::Answered(Some("sharp"))]);
        let (answered, _) = await_capture(&guard, replies, Instant::now() + CAPTURE_HOLD).unwrap();
        drop(guard);
        let zoomed = sample(
            answered,
            1.25,
            Extents {
                layout: (519.0, 399.0),
                visual: (519.0, 399.0),
            },
        );
        let rescaled = ZoomSample {
            page_scale: 1.5,
            ..sample(answered, 1.0, PANE_EXTENTS)
        };
        let scrolled = sample(
            answered,
            1.0,
            Extents {
                layout: (634.0, 499.0),
                ..PANE_EXTENTS
            },
        );
        for fresh in [zoomed, rescaled, scrolled] {
            assert!(!fresh.same_transform(authorized));
        }
        assert!(sample(answered, 1.0, PANE_EXTENTS).same_transform(authorized));
        assert!(!gate.publish_recent_spatial(answered));
        assert!(!accepts(&gate, painted));
        assert!(!accepts(&gate, answered));
    }

    #[test]
    fn an_unanswered_capture_releases_the_tab_but_authorizes_nothing_until_chrome_answers() {
        let (gate, painted, _) = painted_pane();
        let (answer, replied) = mpsc::channel::<&'static str>();
        let reply = move || match replied.try_recv() {
            Ok(shot) => Reply::Answered(Some(shot)),
            Err(mpsc::TryRecvError::Empty) => Reply::Pending,
            Err(mpsc::TryRecvError::Disconnected) => Reply::Lost,
        };
        let guard = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        let start = Instant::now();
        assert!(guard.begin_capture(gate.display_revision()));
        let held = std::thread::spawn({
            let gate = gate.clone();
            move || {
                std::thread::sleep(Duration::from_millis(30));
                gate.acquire(GateUse::Tool, Instant::now() + Duration::from_millis(10))
                    .err()
            }
        });
        let hold = start + Duration::from_millis(100);
        assert_eq!(await_capture(&guard, reply, hold), None);
        assert!(start.elapsed() >= Duration::from_millis(100));
        assert_eq!(held.join().unwrap(), Some(GateUse::Frame));
        drop(guard);
        let tool = gate.acquire(GateUse::Tool, Instant::now()).unwrap();
        drop(tool);
        let released = gate.display_revision();
        assert_eq!(gate.settle_capture(Instant::now()), CaptureState::Pending);
        assert_eq!(gate.spatial_revision(), None);
        assert!(!gate.refresh_mapping(released, Instant::now(), Instant::now() + ZOOM_VALIDITY));
        assert!(!gate.publish_spatial(released));
        assert!(!accepts(&gate, painted));
        let mut surface = SurfaceBaseline::default();
        let during = stamped(SystemTime::now(), CAPTURE_SURFACE);
        assert_eq!(
            surface
                .observe(&gate, &Mutex::new(0), during)
                .0
                .map(|stamp| stamp.revision),
            None,
            "frames of the resized view"
        );
        answer.send("late pixels").unwrap();
        assert_eq!(gate.settle_capture(Instant::now()), CaptureState::Clear);
        let confirmed = gate.spatial_revision().unwrap();
        assert!(confirmed > released);
        assert_eq!(
            gate.spatial_changes().last(),
            Some(&(confirmed, SpatialChange::CaptureFinished))
        );
        assert_eq!(
            surface
                .observe(&gate, &Mutex::new(0), during)
                .0
                .map(|stamp| stamp.revision),
            None,
            "captured before the answer"
        );
        let after = gate.spatial_since(confirmed).unwrap() + Duration::from_millis(5);
        assert_eq!(
            surface
                .observe(&gate, &Mutex::new(0), stamped(after, PANE_SURFACE))
                .0
                .map(|stamp| stamp.revision),
            Some(confirmed)
        );
        assert!(gate.refresh_mapping(confirmed, Instant::now(), Instant::now() + ZOOM_VALIDITY));
        assert!(gate.publish_recent_spatial(confirmed));
        assert!(accepts(&gate, confirmed));
    }

    #[test]
    fn lost_and_refused_capture_replies() {
        let (gate, _, _) = painted_pane();
        let guard = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        assert!(guard.begin_capture(gate.display_revision()));
        let refused = scripted::<&str>(vec![Reply::Answered(None)]);
        assert_eq!(
            await_capture(&guard, refused, Instant::now() + CAPTURE_HOLD),
            None
        );
        drop(guard);
        assert_eq!(
            gate.settle_capture(Instant::now()),
            CaptureState::Clear,
            "Chrome answered, even with an error"
        );
        let answered = gate.spatial_revision().unwrap();
        assert_eq!(
            gate.effective_emulation(answered),
            EffectiveEmulation::Pane(PANE)
        );

        let guard = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        assert!(guard.begin_capture(gate.display_revision()));
        let lost = scripted::<&str>(vec![Reply::Lost]);
        assert_eq!(
            await_capture(&guard, lost, Instant::now() + CAPTURE_HOLD),
            None
        );
        drop(guard);
        for _ in 0..3 {
            assert_eq!(
                gate.settle_capture(Instant::now() + CAPTURE_CONFIRMATION * 10),
                CaptureState::Unresolved,
                "a lost reply leaves the capture unresolved for good"
            );
        }
        assert_eq!(gate.spatial_revision(), None);
        assert!(gate
            .spatial_changes()
            .iter()
            .any(|(_, reason)| *reason == SpatialChange::CaptureUnresolved));
        assert!(!gate.publish_recent_spatial(gate.display_revision()));
    }

    #[test]
    fn a_capture_disturbed_before_its_answer_never_publishes_or_authorizes() {
        let disturbances: [(&str, fn(&TabGate)); 4] = [
            ("root commit", |gate| {
                gate.invalidate_spatial_at(SystemTime::now())
            }),
            ("frame resize", |gate| {
                gate.invalidate_spatial_for(SpatialChange::FrameResized)
            }),
            ("emulation change", |gate| {
                gate.set_effective_emulation(EffectiveEmulation::Pane(crate::PaneMetrics {
                    width: 653,
                    ..PANE
                }))
            }),
            ("surface change", |gate| {
                gate.invalidate_spatial_for(SpatialChange::SurfaceChanged)
            }),
        ];
        for (name, disturb) in disturbances {
            let (gate, painted, _) = painted_pane();
            let guard = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
            assert!(guard.begin_capture(gate.display_revision()));
            disturb(&gate);
            let replies = scripted(vec![Reply::Pending, Reply::Answered(Some("sharp"))]);
            assert_eq!(
                await_capture(&guard, replies, Instant::now() + CAPTURE_HOLD),
                None,
                "pixels captured across a {name} are discarded"
            );
            drop(guard);
            let after = gate.spatial_revision().expect("the capture's write ended");
            assert_eq!(
                gate.spatial_changes().last(),
                Some(&(after, SpatialChange::CaptureFinished)),
                "{name}"
            );
            assert!(!accepts(&gate, painted), "{name}");
            assert!(!accepts(&gate, after), "{name}");
            assert!(!gate.publish_recent_spatial(after), "{name}");
        }
        let (gate, _, _) = painted_pane();
        let guard = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        assert!(guard.begin_capture(gate.display_revision()));
        let replies = scripted(vec![Reply::Answered(Some("sharp"))]);
        assert!(
            await_capture(&guard, replies, Instant::now() + CAPTURE_HOLD).is_some(),
            "an undisturbed capture keeps its pixels"
        );
    }

    #[test]
    fn layout_refreshes_never_drift_past_the_authorizing_sample() {
        let (gate, revision, authorizing) = painted_pane();
        let raster = PANE_SURFACE;
        let width = |layout: f64, until: Instant| ZoomSample {
            extents: Extents {
                layout: (layout, 499.0),
                visual: (layout, 499.0),
            },
            until,
            ..authorizing
        };
        let mut layout = LayoutEvidence::default();
        assert_eq!(layout.authorize(authorizing).extents, PANE_EXTENTS);
        assert_eq!(
            layout.authorize(width(648.0, authorizing.until)).extents,
            PANE_EXTENTS
        );
        let later = Instant::now() + ZOOM_VALIDITY + Duration::from_secs(1);
        assert_eq!(
            layout.refresh(&gate, width(648.0, later), Some(raster)),
            Ok(())
        );
        assert!(
            gate.mapping_is_recent(revision, authorizing.until + Duration::from_millis(500)),
            "a fresh sample keeps the mapping alive"
        );
        assert_eq!(
            layout.refresh(&gate, width(647.0, later), Some(raster)),
            Err(SpatialChange::MappingContradicted),
            "647 is 2px from the 649 that authorized the revision"
        );
        assert_eq!(
            layout.refresh(&gate, width(646.0, later), None),
            Err(SpatialChange::MappingContradicted),
            "a drifted sample cannot authorize a later raster of the same revision"
        );
        assert_eq!(
            layout.refresh(&gate, width(650.0, later), Some(raster)),
            Ok(())
        );

        let next = revision + 1_000;
        layout.carry(
            authorizing,
            ZoomSample {
                revision: next,
                ..width(648.0, later)
            },
        );
        assert_eq!(
            layout.pinned(next).map(|pinned| pinned.extents),
            Some(PANE_EXTENTS)
        );
        let drifted = ZoomSample {
            revision: next,
            ..width(647.0, later)
        };
        assert!(drifted.contradicts(raster, layout.pinned(next)));
        let mut unpinned = LayoutEvidence::default();
        assert_eq!(
            unpinned.refresh(&gate, width(647.0, later), Some(raster)),
            Err(SpatialChange::MappingContradicted),
            "an authorized raster without its authorizing sample fails closed"
        );
        assert_eq!(unpinned.refresh(&gate, width(647.0, later), None), Ok(()));
    }

    #[test]
    fn a_pending_capture_pauses_the_frame_watchdog_until_chrome_answers_or_it_is_abandoned() {
        let (gate, painted, _) = painted_pane();
        let start = Instant::now();
        let mut watch = FrameWatch::new(start);
        watch.delivered(painted);
        let guard = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        assert!(guard.begin_capture(gate.display_revision()));
        guard.leave_capture_pending(Box::new(|| Poll::Pending));
        drop(guard);
        let mut resubscribed = FrameWatch::new(start);
        for ms in [500, 1_500, 5_000, 6_500, 9_000, 9_900] {
            let at = start + Duration::from_millis(ms);
            assert!(
                matches!(supervise(&gate, &mut watch, at), Ok(None)),
                "no restart or failure {ms} ms into the capture"
            );
            assert!(
                matches!(supervise(&gate, &mut resubscribed, at), Ok(None)),
                "a new stream waits for the capture instead of its first frame ({ms} ms)"
            );
        }
        let expired = Instant::now() + CAPTURE_CONFIRMATION;
        for (stream, at) in [
            (&mut resubscribed, expired),
            (&mut watch, expired),
            (
                &mut FrameWatch::new(expired),
                expired + Duration::from_secs(60),
            ),
        ] {
            assert_eq!(
                supervise(&gate, stream, at).err(),
                Some(StreamFailure::CaptureUnresolved),
                "every stream of the tab reports the unresolved capture"
            );
        }

        let (gate, painted, _) = painted_pane();
        let mut watch = FrameWatch::new(start);
        watch.delivered(painted);
        let answered = Arc::new(AtomicBool::new(false));
        let guard = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        assert!(guard.begin_capture(gate.display_revision()));
        guard.leave_capture_pending(Box::new({
            let answered = answered.clone();
            move || {
                if answered.load(Ordering::Acquire) {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }
        }));
        drop(guard);
        let paused = start + Duration::from_secs(4);
        assert!(matches!(supervise(&gate, &mut watch, paused), Ok(None)));
        answered.store(true, Ordering::Release);
        assert!(matches!(
            supervise(&gate, &mut watch, paused),
            Ok(Some(FrameWatchAction::Wait))
        ));
        assert!(matches!(
            supervise(&gate, &mut watch, paused + RESUME_FRAME_BUDGET),
            Ok(Some(FrameWatchAction::Prime))
        ));
    }

    #[test]
    fn an_unresolved_capture_refuses_frames_until_chrome_answers_then_reverifies() {
        let (gate, painted, _) = painted_pane();
        let mut surface = SurfaceBaseline::default();
        let since = gate.spatial_since(painted).unwrap();
        assert_eq!(
            surface
                .observe(
                    &gate,
                    &Mutex::new(0),
                    stamped(since + Duration::from_millis(1), PANE_SURFACE)
                )
                .0
                .map(|stamp| stamp.revision),
            Some(painted)
        );
        let answered = Arc::new(AtomicBool::new(false));
        let guard = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        assert!(guard.begin_capture(gate.display_revision()));
        guard.leave_capture_pending(Box::new({
            let answered = answered.clone();
            move || {
                if answered.load(Ordering::Acquire) {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }
        }));
        drop(guard);
        assert_eq!(
            gate.settle_capture(Instant::now() + CAPTURE_CONFIRMATION),
            CaptureState::Unresolved
        );
        for _ in 0..3 {
            let now = stamped(
                SystemTime::now() + Duration::from_millis(5),
                CAPTURE_SURFACE,
            );
            assert_eq!(
                surface
                    .observe(&gate, &Mutex::new(0), now)
                    .0
                    .map(|stamp| stamp.revision),
                None,
                "no frame while unresolved"
            );
            assert_eq!(gate.spatial_revision(), None);
        }
        answered.store(true, Ordering::Release);
        assert_eq!(gate.settle_capture(Instant::now()), CaptureState::Clear);
        let answered_at = gate.display_revision();
        assert_eq!(
            gate.effective_emulation(answered_at),
            EffectiveEmulation::Unknown
        );
        let before = stamped(
            gate.spatial_since(answered_at).unwrap() - Duration::from_millis(5),
            CAPTURE_SURFACE,
        );
        assert_eq!(
            surface
                .observe(&gate, &Mutex::new(0), before)
                .0
                .map(|stamp| stamp.revision),
            None,
            "captured before the answer"
        );
        let resize = gate.acquire(GateUse::Resize, Instant::now()).unwrap();
        resize.begin_pane_write().acknowledge(PANE);
        drop(resize);
        let applied = gate.spatial_revision().unwrap();
        let restored_at = gate.spatial_since(applied).unwrap() + Duration::from_millis(5);
        assert_eq!(
            surface
                .observe(&gate, &Mutex::new(0), stamped(restored_at, PANE_SURFACE))
                .0
                .map(|stamp| stamp.revision),
            Some(applied)
        );
        assert!(gate.refresh_mapping(applied, Instant::now(), Instant::now() + ZOOM_VALIDITY));
        assert!(gate.publish_recent_spatial(applied));
        assert!(accepts(&gate, applied));
        let later = stamped(restored_at + Duration::from_millis(5), CAPTURE_SURFACE);
        let changed = surface
            .observe(&gate, &Mutex::new(0), later)
            .0
            .map(|stamp| stamp.revision)
            .expect("a timely frame is admitted");
        assert_ne!(
            changed, applied,
            "a clip-sized surface after recovery is an ordinary surface change"
        );
        assert_eq!(
            gate.spatial_changes().last(),
            Some(&(changed, SpatialChange::SurfaceChanged))
        );
        assert!(!accepts(&gate, applied));
    }

    #[test]
    fn a_static_raster_keeps_its_token_after_a_capture_with_out_of_order_frames() {
        let (gate, painted, authorized) = painted_pane();
        let since = gate.spatial_since(painted).unwrap();
        let raster = Mutex::new(0);
        let mut surface = SurfaceBaseline::default();
        let painted_surface = stamped(since + Duration::from_millis(1), PANE_SURFACE);
        assert_eq!(
            surface
                .observe(&gate, &raster, painted_surface)
                .0
                .map(|stamp| stamp.revision),
            Some(painted)
        );
        let shown = *raster.lock().unwrap();
        std::thread::sleep(Duration::from_millis(5));
        let guard = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        assert!(guard.begin_capture(gate.display_revision()));
        let out_of_order = stamped(since - Duration::from_millis(10), PANE_SURFACE);
        assert_eq!(
            surface
                .observe(&gate, &raster, out_of_order)
                .0
                .map(|stamp| stamp.revision),
            None
        );
        std::thread::sleep(Duration::from_millis(2));
        let temporary = stamped(SystemTime::now(), CAPTURE_SURFACE);
        assert_eq!(
            surface
                .observe(&gate, &raster, temporary)
                .0
                .map(|stamp| stamp.revision),
            None,
            "Chrome's view while the capture resizes it"
        );
        let replies = scripted(vec![Reply::Pending, Reply::Answered(Some("sharp"))]);
        let (answered, _) = await_capture(&guard, replies, Instant::now() + CAPTURE_HOLD).unwrap();
        drop(guard);
        let cutoff = gate.spatial_since(answered).unwrap();
        assert_eq!(
            surface
                .observe(&gate, &raster, temporary)
                .0
                .map(|stamp| stamp.revision),
            None,
            "captured before the answer"
        );
        assert!(sample(answered, 1.0, PANE_EXTENTS).same_transform(authorized));
        assert!(surface.rebase(&gate, answered, painted_surface));
        assert!(gate.refresh_mapping(answered, Instant::now(), Instant::now() + ZOOM_VALIDITY));
        assert!(gate.publish_recent_spatial(answered));
        let late = stamped(cutoff - Duration::from_millis(1), PANE_SURFACE);
        assert_eq!(
            surface
                .observe(&gate, &raster, late)
                .0
                .map(|stamp| stamp.revision),
            None
        );
        assert_eq!(
            *raster.lock().unwrap(),
            shown,
            "refused frames never supersede the shown raster"
        );
        let restored = stamped(cutoff + Duration::from_millis(20), PANE_SURFACE);
        assert_eq!(
            surface
                .observe(&gate, &raster, restored)
                .0
                .map(|stamp| stamp.revision),
            Some(answered)
        );
        assert!(accepts(&gate, answered), "a static tab keeps its token");
        let grown = stamped(cutoff + Duration::from_millis(40), CAPTURE_SURFACE);
        let changed = surface
            .observe(&gate, &raster, grown)
            .0
            .map(|stamp| stamp.revision)
            .unwrap();
        assert_ne!(changed, answered, "a later surface change is still fenced");
        assert!(!accepts(&gate, answered));
    }

    #[test]
    fn layout_extents_must_match_the_authorizing_sample() {
        let raster = PANE_SURFACE;
        let authorized = sample(1, 1.0, PANE_EXTENTS);
        let within = sample(
            1,
            1.0,
            Extents {
                layout: (649.0, 498.4),
                visual: (649.6, 499.0),
            },
        );
        assert!(!within.contradicts(raster, Some(authorized)));
        assert!(within.same_transform(authorized));
        for changed in [
            Extents {
                layout: (634.0, 499.0),
                ..PANE_EXTENTS
            },
            Extents {
                visual: (649.0, 397.0),
                ..PANE_EXTENTS
            },
            CAPTURE_EXTENTS,
        ] {
            let refreshed = sample(1, 1.0, changed);
            assert!(refreshed.contradicts(raster, Some(authorized)));
            assert!(!refreshed.same_transform(authorized));
        }
        assert!(authorized.contradicts(raster, None));
    }

    const CAPTURE_EXTENTS: Extents = Extents {
        layout: (1169.0, 899.0),
        visual: (1169.0, 899.0),
    };

    #[test]
    fn a_capture_needs_a_real_sharpness_gain() {
        let near = sharp_scale(649, 499, 1.8, 650);
        assert!(!sharpens(649, 649.0 * 1.8 * near) && !sharpens(499, 499.0 * 1.8 * near));
        let full = sharp_scale(649, 499, 1.8, 2560);
        assert!(sharpens(649, 649.0 * 1.8 * full) && sharpens(499, 499.0 * 1.8 * full));
        assert!(!sharpens(1000, 1049.0) && sharpens(1000, 1051.0));
        assert!(!sharpens(100, 108.0) && sharpens(100, 109.0));
    }

    use super::*;
    use crate::tab_gate::CAPTURE_CONFIRMATION;
    use std::sync::mpsc;

    fn geometry(timestamp: Option<f64>) -> Geometry {
        Geometry {
            width: 640.0,
            height: 500.0,
            offset_top: 20.0,
            page_scale: 1.0,
            timestamp,
        }
    }

    #[test]
    fn late_observation_cannot_wake_a_restarted_or_stopped_cast() {
        let control = StreamControl::new(640);
        let generation = control.begin_generation();
        let old = ObservationMailbox {
            control: control.clone(),
            generation,
        };
        let title = || TitleSample {
            title: "sample".into(),
            revision: 1,
        };
        old.signal(|m| m.title = Some(title()));
        assert!(matches!(control.wait(None), Wake::Signal));
        assert!(control.take_observations().2.is_some());

        let current = ObservationMailbox {
            control: control.clone(),
            generation: control.begin_generation(),
        };
        old.signal(|m| m.title = Some(title()));
        assert!(control.take_observations().2.is_none());
        assert!(matches!(control.wait(Some(Instant::now())), Wake::Deadline));
        current.signal(|m| m.title = Some(title()));
        assert!(matches!(control.wait(None), Wake::Signal));
        assert!(control.take_observations().2.is_some());
        control.stop();
        current.signal(|m| m.title = Some(title()));
        assert!(control.take_observations().2.is_none());
        assert!(matches!(control.wait(None), Wake::Stopped));
    }

    #[test]
    fn stream_watchdog_acks_during_a_long_write_then_waits_for_the_new_revision() {
        let now = Instant::now();
        let mut watch = FrameWatch::new(now);
        watch.delivered(1);
        watch.candidate(now);
        assert!(matches!(watch.poll(None, now), Ok(FrameWatchAction::Wait)));
        let after_tool = now + Duration::from_secs(60);
        assert!(matches!(
            watch.poll(None, after_tool),
            Ok(FrameWatchAction::Wait)
        ));
        assert!(matches!(
            watch.poll(Some(2), after_tool),
            Ok(FrameWatchAction::Wait)
        ));
        assert!(matches!(
            watch.poll(Some(2), after_tool + RESUME_FRAME_BUDGET),
            Ok(FrameWatchAction::Prime)
        ));
        assert!(matches!(
            watch.poll(
                Some(2),
                after_tool + RESUME_FRAME_BUDGET + FIRST_FRAME_BUDGET
            ),
            Err(StreamFailure::Unavailable)
        ));
    }

    #[test]
    fn changed_surface_without_capture_time_revokes_input_until_timestamped_recovery() {
        let gate = Arc::new(TabGate::default());
        gate.invalidate_spatial();
        let old = gate.spatial_revision().unwrap();
        let since = gate.spatial_since(old).unwrap();
        let mut baseline = SurfaceBaseline::default();
        let raster = Mutex::new(0);
        let geometry = |width, timestamp| Geometry {
            width,
            height: 480.0,
            offset_top: 0.0,
            page_scale: 1.0,
            timestamp,
        };
        let confirmed = unix_seconds(since + Duration::from_secs(1));
        let input = gate.acquire(GateUse::Input, Instant::now()).unwrap();

        let mut observe = |geometry| {
            baseline
                .observe(&gate, &raster, geometry)
                .0
                .map(|stamp| stamp.revision)
        };
        assert_eq!(observe(geometry(640.0, None)), None);
        assert_eq!(observe(geometry(640.0, Some(confirmed))), Some(old));
        assert!(gate.publish_spatial(old));
        assert!(input.accepts_spatial(&old.to_string()));
        assert_eq!(observe(geometry(640.0, None)), Some(old));

        assert_eq!(observe(geometry(800.0, None)), None);
        assert!(!input.accepts_spatial(&old.to_string()));
        assert!(!gate.publish_spatial(old));
        let next = gate.spatial_revision().unwrap();
        assert_ne!(next, old);
        assert_eq!(observe(geometry(800.0, None)), None);
        assert_eq!(observe(geometry(640.0, None)), None);
        assert_eq!(gate.spatial_revision(), Some(next));
        let after_ambiguity = gate.spatial_since(next).unwrap();
        let stale = unix_seconds(after_ambiguity - Duration::from_secs(1));
        assert_eq!(observe(geometry(800.0, Some(stale))), None);
        assert!(!input.accepts_spatial(&next.to_string()));

        let recovered =
            (confirmed + 1.0).max(unix_seconds(after_ambiguity + Duration::from_secs(1)));
        assert_eq!(observe(geometry(800.0, Some(recovered))), Some(next));
        assert!(!input.accepts_spatial(&next.to_string()));
        assert!(gate.publish_spatial(next));
        assert!(input.accepts_spatial(&next.to_string()));
        assert!(!input.accepts_spatial(&old.to_string()));
    }

    #[test]
    fn same_geometry_admission_fences_old_raster_for_live_and_checkpoint_publication() {
        let gate = TabGate::default();
        gate.invalidate_spatial();
        let revision = gate.spatial_revision().unwrap();
        let since = gate.spatial_since(revision).unwrap();
        let mut baseline = SurfaceBaseline::default();
        let raster = Mutex::new(0);
        let geometry = Geometry {
            width: 640.0,
            height: 480.0,
            offset_top: 0.0,
            page_scale: 1.0,
            timestamp: Some(unix_seconds(since + Duration::from_secs(1))),
        };
        let (first, invalidated) = baseline.observe(&gate, &raster, geometry);
        let first = first.unwrap();
        assert!(!invalidated);
        assert!(
            with_raster_publication(&gate, &raster, first, false, true, |spatial| {
                assert!(!spatial);
                Ok::<_, ()>(())
            })
            .unwrap()
        );

        let (rejected, invalidated) = baseline.observe(
            &gate,
            &raster,
            Geometry {
                timestamp: Some(unix_seconds(since - Duration::from_secs(1))),
                ..geometry
            },
        );
        assert!(rejected.is_none());
        assert!(!invalidated);
        assert_eq!(*raster.lock().unwrap(), first.raster);

        let (second, invalidated) = baseline.observe(
            &gate,
            &raster,
            Geometry {
                timestamp: None,
                ..geometry
            },
        );
        let second = second.unwrap();
        assert!(!invalidated);
        assert_eq!(first.revision, second.revision);
        assert_eq!(second.raster, first.raster + 1);
        for live in [true, false] {
            assert!(!with_raster_publication(
                &gate,
                &raster,
                first,
                false,
                live,
                |_| -> Result<(), ()> { panic!("displaced raster reached publication") }
            )
            .unwrap());
            assert!(
                with_raster_publication(&gate, &raster, second, false, live, |spatial| {
                    assert!(!spatial);
                    Ok::<_, ()>(())
                })
                .unwrap()
            );
        }
    }

    #[test]
    fn static_raster_expires_then_recovers_only_after_a_viewer_mapping_request() {
        let gate = Arc::new(TabGate::default());
        gate.set_effective_emulation(EffectiveEmulation::ToolTabDevice {
            dpr: 2.0,
        });
        let revision = gate.spatial_revision().unwrap();
        let stamp = FrameStamp {
            revision,
            raster: 1,
        };
        let raster = Mutex::new(stamp.raster);
        let surface = Mutex::new(SurfaceBaseline::default());
        let now = Instant::now();
        let until = now + ZOOM_VALIDITY;
        let raw = RawFrame {
            raster_sequence: 1,
            page: ProjectPage::default(),
            revision: Some(revision),
            session_id: 1,
            data: String::new(),
            geometry: Geometry {
                width: 640.0,
                height: 480.0,
                offset_top: 0.0,
                page_scale: 1.0,
                timestamp: None,
            },
        };
        let frame = Frame {
            stamp,
            spatial_input: false,
            width: 640,
            height: 480,
            url: String::new(),
            title: String::new(),
            viewport: raw.geometry.css_viewport(1.0, 1.0).unwrap(),
            jpeg: Arc::from([1, 2, 3]),
        };
        let sample = |stamp: FrameStamp, zoom, until| {
            Observation::Zoom(
                stamp,
                ZoomSample {
                    revision: stamp.revision,
                    zoom,
                    page_scale: 1.0,
                    page_confirmed: true,
                    extents: Extents::default(),
                    until,
                },
            )
        };
        let mut observations = Observations::default();
        observations.delivered(raw, frame, now);
        assert!(!observations.latest.as_ref().unwrap().1.spatial_input);
        let promoted = observations
            .update(
                &gate,
                &raster,
                &surface,
                now,
                false,
                Some(sample(stamp, 1.0, until)),
                None,
            )
            .unwrap();
        assert!(promoted.spatial_input);
        assert_eq!(promoted.viewport.device_scale_factor, 2.0);
        let demoted = observations
            .update(&gate, &raster, &surface, until, false, None, None)
            .unwrap();
        assert_eq!(demoted.stamp.raster, promoted.stamp.raster);
        assert_ne!(demoted.stamp.revision, promoted.stamp.revision);
        assert!(Arc::ptr_eq(&demoted.jpeg, &promoted.jpeg));
        assert!(!demoted.spatial_input);
        assert_eq!(observations.deadline(), None);
        let later = until + Duration::from_secs(30);
        assert!(observations
            .update(&gate, &raster, &surface, later, false, None, None)
            .is_none());
        assert!(!observations.zoom_requested);

        let control = StreamControl::new(640);
        gate.set_mapping_waker(Some(Arc::new({
            let control = control.clone();
            move || control.request_mapping()
        })));
        gate.request_frame_mapping();
        assert!(matches!(control.wait(None), Wake::Signal));
        let (requested, _, _) = control.take_observations();
        assert!(requested);
        assert!(observations
            .update(&gate, &raster, &surface, later, requested, None, None)
            .is_none());
        assert!(observations.zoom_requested);
        let stale = sample(stamp, 1.0, later + ZOOM_VALIDITY);
        assert!(observations
            .update(&gate, &raster, &surface, later, false, Some(stale), None)
            .is_none());
        let exact = sample(demoted.stamp, 1.0, later + ZOOM_VALIDITY);
        let renewed = observations
            .update(&gate, &raster, &surface, later, false, Some(exact), None)
            .unwrap();
        assert!(renewed.spatial_input);
        assert_eq!(renewed.stamp, demoted.stamp);
        assert!(Arc::ptr_eq(&renewed.jpeg, &demoted.jpeg));

        let contradicted = sample(renewed.stamp, 1.25, later + ZOOM_VALIDITY);
        let demoted = observations
            .update(
                &gate,
                &raster,
                &surface,
                later,
                false,
                Some(contradicted),
                None,
            )
            .unwrap();
        assert!(!demoted.spatial_input);
        assert_ne!(demoted.stamp.revision, renewed.stamp.revision);
        let stale_pixels = sample(demoted.stamp, 1.25, later + ZOOM_VALIDITY);
        assert!(observations
            .update(
                &gate,
                &raster,
                &surface,
                later,
                true,
                Some(stale_pixels),
                None
            )
            .is_none());
        assert!(!observations.zoom_requested);
    }

    #[test]
    fn sharp_scale_keeps_fractional_device_pixels_bounded() {
        assert_eq!(sharp_scale(641, 479, 1.25, 2560), 1.0);
        assert_eq!(sharp_scale(1301, 851, 2.0, 2560) * 2602.0, 2560.0);
        assert_eq!(sharp_scale(479, 641, 2.0, 640) * 1282.0, 640.0);
    }

    #[test]
    fn jpeg_dimensions_are_read_without_touching_pixel_data() {
        let encoded = [
            0xff, 0xd8, 0xff, 0xe0, 0, 5, 11, 12, 13, 0xff, 0xc2, 0, 8, 8, 0x01, 0x35, 0x04, 0xd2,
            3,
        ];
        assert_eq!(jpeg_dimensions(&encoded), Some((1234, 309)));
        assert_eq!(jpeg_dimensions(&encoded[..18]), None);
        assert_eq!(jpeg_dimensions(&[0xff, 0xd8, 0xff, 0xda, 0, 2]), None);
        assert_eq!(jpeg_dimensions(&[0xff, 0xd8, 0xff, 0xe0, 0, 1]), None);
    }

    #[test]
    fn event_surface_maps_jpeg_pixels_to_css_without_using_jpeg_scale_as_dpr() {
        let geometry = Geometry {
            width: 400.0,
            height: 800.0,
            offset_top: 0.0,
            page_scale: 0.5,
            timestamp: Some(15.0),
        };
        assert!(geometry.matches_image(200, 400));
        assert!(!geometry.matches_image(400, 200));
        let viewport = geometry.css_viewport(1.0, 3.0).unwrap();
        assert_eq!(
            (
                viewport.width,
                viewport.height,
                viewport.device_scale_factor
            ),
            (800.0, 1600.0, 3.0)
        );
    }

    #[test]
    fn a_full_frame_queue_keeps_the_newest_frames_and_acknowledges_the_dropped_ones() {
        let control = StreamControl::new(640);
        let generation = control.begin_generation();
        let raw = |session_id| RawFrame {
            raster_sequence: 0,
            page: ProjectPage::default(),
            revision: None,
            session_id,
            data: String::new(),
            geometry: geometry(None),
        };
        for session_id in 0..32 {
            control.push_frame(generation, raw(session_id));
        }
        assert_eq!(control.take_dropped(), (0..28).collect::<Vec<_>>());
        let queued = || {
            std::iter::from_fn(|| match control.wait(Some(Instant::now())) {
                Wake::Frame(frame) => Some(frame.session_id),
                _ => None,
            })
            .collect::<Vec<_>>()
        };
        assert_eq!(queued(), [28, 29, 30, 31], "the newest frames survive");
        control.push_frame(generation, raw(32));
        assert_eq!(
            queued(),
            [32],
            "the stream keeps producing after an overflow"
        );
        assert!(control.take_dropped().is_empty());
    }

    fn pane_frame(stamp: FrameStamp, spatial_input: bool) -> Frame {
        Frame {
            stamp,
            spatial_input,
            width: 1168,
            height: 898,
            url: String::new(),
            title: String::new(),
            viewport: Viewport {
                width: 649.0,
                height: 499.0,
                device_scale_factor: 1.8,
            },
            jpeg: Arc::from([0xff, 0xd8, 0xff, 0xd9]),
        }
    }

    #[test]
    fn a_qualified_capture_opens_the_commit_fence_only_through_its_live_publication() {
        let (gate, _, authorizing) = painted_pane();
        gate.invalidate_spatial_for_same_document(SystemTime::now());
        let frame = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        let mark = frame.snapshot_mark();
        assert!(frame.begin_qualifying_capture(mark, true));
        let replies = scripted(vec![Reply::Answered(Some("pixels"))]);
        let (answered, _) = await_capture(&frame, replies, Instant::now() + CAPTURE_HOLD).unwrap();
        drop(frame);
        let raster = Mutex::new(0);
        let surface = Mutex::new(SurfaceBaseline::default());
        let mut observations = Observations::default();
        let capture = QualifiedCapture {
            frame: pane_frame(
                FrameStamp {
                    revision: answered,
                    raster: 0,
                },
                false,
            ),
            generation: mark.generation(),
            page: ProjectPage::default(),
            verified: Some(sample(answered, 1.0, PANE_EXTENTS)),
            authorizing,
        };
        let shown = observations
            .update(
                &gate,
                &raster,
                &surface,
                Instant::now(),
                false,
                Some(Observation::Qualified(capture)),
                None,
            )
            .expect("the qualified frame is shown");
        assert!(shown.spatial_input);
        assert_eq!(shown.stamp.revision, answered);
        assert_eq!(shown.stamp.raster, *raster.lock().unwrap());
        assert_eq!(observations.take_qualified(), Some(mark.generation()));
        assert!(gate.awaits_post_commit_capture());

        assert!(
            with_raster_publication(&gate, &raster, shown.stamp, true, true, |spatial| {
                assert!(!spatial, "an ordinary publication cannot lift the fence");
                Ok::<_, ()>(())
            })
            .unwrap()
        );
        assert!(gate.awaits_post_commit_capture());
        assert!(!accepts(&gate, answered));
        assert!(with_qualified_publication(
            &gate,
            &raster,
            shown.stamp,
            Some(mark.generation()),
            true,
            true,
            |mapping| {
                assert_eq!(mapping, Some(answered));
                Ok::<_, ()>(())
            }
        )
        .unwrap());
        assert!(!gate.awaits_post_commit_capture());
        assert!(accepts(&gate, answered));
    }

    #[test]
    fn a_sharp_answer_replaces_the_shown_raster_under_the_answered_revision() {
        for verified in [true, false] {
            let (gate, painted, authorizing) = painted_pane();
            let raster = Mutex::new(1);
            let stamp = FrameStamp {
                revision: painted,
                raster: 1,
            };
            let surface = Mutex::new(SurfaceBaseline::default());
            let mut observations = Observations::default();
            observations.layout.latest = Some(authorizing);
            observations.delivered(
                RawFrame {
                    raster_sequence: 1,
                    page: ProjectPage::rooted("https://example.test/"),
                    revision: Some(painted),
                    session_id: 0,
                    data: String::new(),
                    geometry: PANE_SURFACE,
                },
                pane_frame(stamp, true),
                Instant::now(),
            );
            assert_eq!(
                observations.layout.pinned(painted).map(|pin| pin.extents),
                Some(PANE_EXTENTS)
            );
            let guard = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
            assert!(guard.begin_capture(painted));
            let replies = scripted(vec![Reply::Answered(Some("sharp"))]);
            let (answered, _) =
                await_capture(&guard, replies, Instant::now() + CAPTURE_HOLD).unwrap();
            drop(guard);
            let sharp = SharpCapture {
                from: painted,
                frame: pane_frame(
                    FrameStamp {
                        revision: answered,
                        raster: 1,
                    },
                    verified,
                ),
                verified: verified.then(|| sample(answered, 1.0, PANE_EXTENTS)),
                authorizing,
            };
            let shown = observations
                .update(
                    &gate,
                    &raster,
                    &surface,
                    Instant::now(),
                    false,
                    Some(Observation::Sharp(Some(sharp))),
                    None,
                )
                .expect("the sharp raster replaces the shown one");
            assert_eq!(shown.stamp.revision, answered);
            assert_eq!(shown.spatial_input, verified);
            assert_eq!(
                observations.latest.as_ref().map(|(_, frame)| frame.stamp),
                Some(shown.stamp)
            );
            assert!(with_raster_publication(
                &gate,
                &raster,
                shown.stamp,
                shown.spatial_input,
                true,
                |spatial| {
                    assert_eq!(spatial, verified);
                    Ok::<_, ()>(())
                }
            )
            .unwrap());
            assert_eq!(accepts(&gate, answered), verified);
            assert!(!accepts(&gate, painted));
            let renewed = observations.update(
                &gate,
                &raster,
                &surface,
                Instant::now(),
                false,
                Some(Observation::Zoom(
                    shown.stamp,
                    sample(answered, 1.0, PANE_EXTENTS),
                )),
                None,
            );
            assert!(
                renewed.is_none(),
                "an unverified sharp raster is never promoted by a later sample"
            );
        }
    }

    #[test]
    fn a_title_sample_of_the_shown_revision_republishes_the_frame_with_its_title() {
        let (gate, painted, _) = painted_pane();
        let raster = Mutex::new(1);
        let surface = Mutex::new(SurfaceBaseline::default());
        let stamp = FrameStamp {
            revision: painted,
            raster: 1,
        };
        let mut observations = Observations::default();
        observations.delivered(
            RawFrame {
                raster_sequence: 1,
                page: ProjectPage::rooted("https://example.test/"),
                revision: Some(painted),
                session_id: 0,
                data: String::new(),
                geometry: PANE_SURFACE,
            },
            pane_frame(stamp, false),
            Instant::now(),
        );
        assert!(
            observations.title_requested,
            "a shown frame asks for its title"
        );
        let title = |revision, title: &str| TitleSample {
            revision,
            title: title.into(),
        };
        let update = |observations: &mut Observations, sample| {
            observations.update(
                &gate,
                &raster,
                &surface,
                Instant::now(),
                false,
                None,
                Some(sample),
            )
        };
        assert!(
            update(&mut observations, title(painted + 1_000, "Stale")).is_none(),
            "a title of another revision is ignored"
        );
        let titled = update(&mut observations, title(painted, "Round Eight Title"))
            .expect("the shown frame is republished with its title");
        assert_eq!(titled.title, "Round Eight Title");
        assert_eq!(titled.stamp, stamp);
        assert!(
            update(&mut observations, title(painted, "Round Eight Title")).is_none(),
            "an unchanged title republishes nothing"
        );
        assert_eq!(
            title_for(painted, observations.title.as_ref()),
            "Round Eight Title",
            "later rasters of the revision are painted with the sampled title"
        );
    }

    fn owned_chrome_tab(html: &str) -> (tempfile::TempDir, crate::BrowserRuntime, Arc<Tab>) {
        let profile = tempfile::tempdir().unwrap();
        let mut runtime = crate::BrowserRuntime::launch(
            profile.path().to_path_buf(),
            crate::BrowserLaunchOptions {
                headless: true,
                chromium_sandbox: false,
                ..Default::default()
            },
        )
        .unwrap();
        runtime.reattach("frame-stream-chrome");
        crate::setup_recording_for_runtime(&mut runtime).unwrap();
        let tab = runtime.get_active_tab().unwrap();
        tab.navigate_to(&format!("data:text/html,{html}"))
            .unwrap()
            .wait_until_navigated()
            .unwrap();
        (profile, runtime, tab)
    }

    #[derive(Clone, Debug)]
    struct Seen {
        title: String,
        spatial: bool,
        width: u32,
        dpr: f64,
        revision: u64,
    }

    fn run_stream(
        runtime: &mut crate::BrowserRuntime,
        tab: &Arc<Tab>,
        max_side: u32,
        done: impl Fn(&[Seen]) -> bool,
    ) -> Vec<Seen> {
        let gate = runtime.tab_gate(tab.get_target_id());
        let stream = ProjectFrameStream::reserve(
            tab.clone(),
            runtime.ownership.clone(),
            runtime.world_manager.clone(),
            gate,
        )
        .ok()
        .unwrap();
        let control = StreamControl::new(max_side);
        let frames = Arc::new(Mutex::new(Vec::<Seen>::new()));
        let worker = thread::spawn({
            let control = control.clone();
            let frames = frames.clone();
            move || {
                let identity = stream.identity();
                stream.run(
                    78,
                    &control,
                    || identity.check(),
                    || {},
                    Arc::new(|| {}),
                    |frame| {
                        let seen = Seen {
                            title: frame.title.clone(),
                            spatial: frame.spatial_input,
                            width: frame.width,
                            dpr: frame.viewport.device_scale_factor,
                            revision: frame.stamp.revision,
                        };
                        let published = identity.with_publication(
                            frame.stamp,
                            frame.spatial_input,
                            true,
                            |_| Ok(()),
                        )?;
                        if published {
                            frames.lock().unwrap().push(seen);
                        }
                        Ok(published)
                    },
                )
            }
        });
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline && !done(&frames.lock().unwrap()) {
            thread::sleep(Duration::from_millis(50));
        }
        control.stop();
        let _ = worker.join().unwrap();
        let frames = frames.lock().unwrap().clone();
        frames
    }

    #[test]
    fn a_frame_repeating_the_shown_pixels_keeps_their_raster_across_revisions() {
        let (gate, painted, _) = painted_pane();
        let since = gate.spatial_since(painted).unwrap();
        let raster = Mutex::new(0);
        let mut surface = SurfaceBaseline::default();
        let page = ProjectPage::rooted("https://example.test/");
        let at = |ms| stamped(since + Duration::from_millis(ms), PANE_SURFACE);
        let (shown, _) = surface.observe_pixels(&gate, &raster, at(1), Some((&page, "A")));
        let shown = shown.unwrap();
        let (repeat, _) = surface.observe_pixels(&gate, &raster, at(2), Some((&page, "A")));
        assert_eq!(repeat, Some(shown), "the same pixels keep their stamp");

        let guard = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        assert!(guard.begin_capture(painted));
        let replies = scripted(vec![Reply::Answered(Some("sharp"))]);
        let (answered, _) = await_capture(&guard, replies, Instant::now() + CAPTURE_HOLD).unwrap();
        drop(guard);
        let after = gate.spatial_since(answered).unwrap() + Duration::from_millis(5);
        let (carried, _) = surface.observe_pixels(
            &gate,
            &raster,
            stamped(after, PANE_SURFACE),
            Some((&page, "A")),
        );
        assert_eq!(
            carried,
            Some(FrameStamp {
                revision: answered,
                raster: shown.raster,
            }),
            "a repeat after a capture keeps the captured raster current"
        );
        let other_page = ProjectPage::rooted("https://example.test/other");
        let later = |ms| stamped(after + Duration::from_millis(ms), PANE_SURFACE);
        for (geometry, page, data) in [(later(1), &other_page, "A"), (later(2), &other_page, "B")] {
            let before = *raster.lock().unwrap();
            let (stamp, _) = surface.observe_pixels(&gate, &raster, geometry, Some((page, data)));
            assert_eq!(stamp.unwrap().raster, before + 1, "new pixels or document");
        }
        let before = *raster.lock().unwrap();
        let (stamp, _) = surface.observe(&gate, &raster, later(3));
        assert_eq!(stamp.unwrap().raster, before + 1, "unknown pixels are new");
    }

    #[test]
    fn the_shown_raster_survives_its_capture_and_the_answer_publishes_after_a_repeat() {
        let (gate, painted, authorizing) = painted_pane();
        let raster = Mutex::new(1);
        let stamp = FrameStamp {
            revision: painted,
            raster: 1,
        };
        let surface = Mutex::new(SurfaceBaseline::default());
        let shown_raw = |revision| RawFrame {
            raster_sequence: 1,
            page: ProjectPage::rooted("https://example.test/"),
            revision: Some(revision),
            session_id: 0,
            data: String::new(),
            geometry: PANE_SURFACE,
        };
        let mut observations = Observations::default();
        observations.layout.latest = Some(authorizing);
        observations.delivered(shown_raw(painted), pane_frame(stamp, true), Instant::now());
        observations.sharp_pending = true;
        let guard = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        assert!(guard.begin_capture(painted));
        let quiet = |observations: &mut Observations| {
            observations.update(&gate, &raster, &surface, Instant::now(), false, None, None)
        };
        assert!(quiet(&mut observations).is_none());
        assert!(
            observations.latest.is_some(),
            "the capture's write keeps the shown raster"
        );
        let replies = scripted(vec![Reply::Answered(Some("sharp"))]);
        let (answered, _) = await_capture(&guard, replies, Instant::now() + CAPTURE_HOLD).unwrap();
        drop(guard);
        assert!(quiet(&mut observations).is_none());
        assert_eq!(
            observations
                .repeated(&shown_raw(answered))
                .map(|f| f.is_some()),
            Some(false),
            "a repeat waits for the capture's answer instead of a display-only demotion"
        );
        let sharp = SharpCapture {
            from: painted,
            frame: pane_frame(
                FrameStamp {
                    revision: answered,
                    raster: 1,
                },
                true,
            ),
            verified: Some(sample(answered, 1.0, PANE_EXTENTS)),
            authorizing,
        };
        let published = observations
            .update(
                &gate,
                &raster,
                &surface,
                Instant::now(),
                false,
                Some(Observation::Sharp(Some(sharp))),
                None,
            )
            .expect("the sharp answer is shown");
        assert!(published.spatial_input);
        assert_eq!(published.stamp.revision, answered);
        assert!(!observations.sharp_pending);

        let (gate, painted, authorizing) = painted_pane();
        let mut observations = Observations::default();
        observations.layout.latest = Some(authorizing);
        observations.delivered(shown_raw(painted), pane_frame(stamp, true), Instant::now());
        observations.sharp_pending = true;
        let guard = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        assert!(guard.begin_capture(painted));
        let replies = scripted(vec![Reply::Answered(Some("sharp"))]);
        let (answered, _) = await_capture(&guard, replies, Instant::now() + CAPTURE_HOLD).unwrap();
        drop(guard);
        assert_eq!(
            observations
                .repeated(&shown_raw(answered))
                .map(|f| f.is_some()),
            Some(false)
        );
        let shown = observations
            .update(
                &gate,
                &raster,
                &surface,
                Instant::now(),
                false,
                Some(Observation::Sharp(None)),
                None,
            )
            .expect("a capture without a result shows the carried raster");
        assert!(!shown.spatial_input);
        assert_eq!(
            shown.stamp,
            FrameStamp {
                revision: answered,
                raster: 1
            }
        );
        assert!(
            observations.zoom_requested,
            "the carried raster asks for a mapping"
        );
    }

    #[test]
    fn an_authorizing_raster_refreshes_its_mapping_before_it_expires() {
        let (gate, painted, authorizing) = painted_pane();
        let raster = Mutex::new(1);
        let surface = Mutex::new(SurfaceBaseline::default());
        let stamp = FrameStamp {
            revision: painted,
            raster: 1,
        };
        let mut observations = Observations::default();
        observations.layout.latest = Some(authorizing);
        observations.delivered(
            RawFrame {
                raster_sequence: 1,
                page: ProjectPage::rooted("https://example.test/"),
                revision: Some(painted),
                session_id: 0,
                data: String::new(),
                geometry: PANE_SURFACE,
            },
            pane_frame(stamp, true),
            Instant::now(),
        );
        observations.zoom_requested = false;
        observations.title_requested = false;
        observations.sharp.candidate = None;
        let refresh = Instant::now() + ZOOM_REFRESH;
        observations.zoom_after = Some(refresh);
        assert!(observations.keeps_mapping());
        assert!(
            observations.deadline().is_some_and(|at| at <= refresh),
            "the pump wakes to refresh the mapping before it expires"
        );
        let fresh = sample(painted, 1.0, PANE_EXTENTS);
        assert!(observations
            .update(
                &gate,
                &raster,
                &surface,
                Instant::now(),
                false,
                Some(Observation::Zoom(stamp, fresh)),
                None,
            )
            .is_none());
        assert_eq!(gate.spatial_revision(), Some(painted), "the token survives");
        assert!(accepts(&gate, painted));

        let expired = observations
            .update(&gate, &raster, &surface, fresh.until, false, None, None)
            .expect("an unrefreshed mapping still expires");
        assert!(!expired.spatial_input);
        assert!(!observations.keeps_mapping());
    }

    #[test]
    #[ignore = "launches an isolated owned Chrome; enable with REFACT_FRAME_STREAM_CHROME=1"]
    fn owned_chrome_a_dpr_pane_gets_one_stable_sharp_frame() {
        if std::env::var("REFACT_FRAME_STREAM_CHROME").as_deref() != Ok("1") {
            return;
        }
        let (_profile, mut runtime, tab) =
            owned_chrome_tab("<title>Sharp</title><p style='font:40px serif'>static page");
        let pane = crate::PaneMetrics {
            width: 641,
            height: 479,
            device_scale_factor: Some(2.0),
            zoom: 1.0,
        };
        let gate = runtime.tab_gate(tab.get_target_id());
        {
            let guard = gate.acquire(GateUse::Resize, Instant::now()).unwrap();
            let write = guard.begin_pane_write();
            tab.call_method(
                headless_chrome::protocol::cdp::Emulation::SetDeviceMetricsOverride {
                    width: pane.width,
                    height: pane.height,
                    device_scale_factor: 2.0,
                    mobile: false,
                    scale: None,
                    screen_width: None,
                    screen_height: None,
                    position_x: None,
                    position_y: None,
                    dont_set_visible_size: None,
                    screen_orientation: None,
                    viewport: None,
                    display_feature: None,
                    device_posture: None,
                },
            )
            .unwrap();
            write.acknowledge(pane);
            guard.update_view(|view| view.applied_pane = Some(pane));
        }
        let sharp_of = |seen: &Seen| seen.spatial && seen.width == 1282 && seen.dpr == 2.0;
        let idle = Mutex::new(None);
        let frames = run_stream(&mut runtime, &tab, 1282, |frames| {
            let Some(sharp) = frames.iter().find(|seen| sharp_of(seen)) else {
                return false;
            };
            let mut idle = idle.lock().unwrap();
            let (since, change) = *idle
                .get_or_insert_with(|| (Instant::now(), gate.spatial_changes().last().copied()));
            if since.elapsed() < Duration::from_secs(7) {
                return false;
            }
            let input = gate.acquire(GateUse::Input, Instant::now()).unwrap();
            assert!(
                input.accepts_spatial(&sharp.revision.to_string()),
                "nothing on an idle static page retires its token: {:?}",
                gate.spatial_changes().last()
            );
            assert_eq!(
                gate.spatial_changes().last().copied(),
                change,
                "nothing on an idle static page advances the revision"
            );
            true
        });
        let sharp = frames
            .iter()
            .position(sharp_of)
            .unwrap_or_else(|| panic!("no sharp frame at DPR 2: {frames:?}"));
        assert!(
            frames[sharp..]
                .iter()
                .all(|seen| sharp_of(seen) && seen.revision == frames[sharp].revision),
            "a static page keeps its sharp frame: {frames:?}"
        );
        assert_eq!(frames[sharp].title, "Sharp", "{frames:?}");
    }

    #[test]
    #[ignore = "launches an isolated owned Chrome; enable with REFACT_FRAME_STREAM_CHROME=1"]
    fn owned_chrome_stream_frames_carry_the_document_title() {
        if std::env::var("REFACT_FRAME_STREAM_CHROME").as_deref() != Ok("1") {
            return;
        }
        let profile = tempfile::tempdir().unwrap();
        let mut runtime = crate::BrowserRuntime::launch(
            profile.path().to_path_buf(),
            crate::BrowserLaunchOptions {
                headless: true,
                chromium_sandbox: false,
                ..Default::default()
            },
        )
        .unwrap();
        runtime.reattach("frame-stream-title");
        crate::setup_recording_for_runtime(&mut runtime).unwrap();
        let tab = runtime.get_active_tab().unwrap();
        tab.navigate_to("data:text/html,<title>Stream Title</title><p>hello")
            .unwrap()
            .wait_until_navigated()
            .unwrap();
        tab.evaluate("document.title='Round Eight Title'", false)
            .unwrap();
        let gate = runtime.tab_gate(tab.get_target_id());
        let stream = ProjectFrameStream::reserve(
            tab.clone(),
            runtime.ownership.clone(),
            runtime.world_manager.clone(),
            gate,
        )
        .ok()
        .unwrap();
        let control = StreamControl::new(1600);
        let frames = Arc::new(Mutex::new(Vec::<(String, String, bool)>::new()));
        let worker = thread::spawn({
            let control = control.clone();
            let frames = frames.clone();
            move || {
                let identity = stream.identity();
                stream.run(
                    78,
                    &control,
                    || identity.check(),
                    || {},
                    Arc::new(|| {}),
                    |frame| {
                        frames.lock().unwrap().push((
                            frame.title.clone(),
                            frame.url.clone(),
                            frame.spatial_input,
                        ));
                        Ok(true)
                    },
                )
            }
        });
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline
            && !frames
                .lock()
                .unwrap()
                .iter()
                .any(|(title, _, _)| title == "Round Eight Title")
        {
            thread::sleep(Duration::from_millis(50));
        }
        control.stop();
        let result = worker.join().unwrap();
        let frames = frames.lock().unwrap().clone();
        assert!(
            frames
                .iter()
                .any(|(title, _, _)| title == "Round Eight Title"),
            "{frames:?} {result:?}"
        );
    }
}
