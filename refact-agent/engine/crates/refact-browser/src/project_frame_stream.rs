use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use headless_chrome::browser::transport::CommandDeadlineGuard;
use headless_chrome::protocol::cdp::{Page, Runtime, types::Event};
use headless_chrome::Tab;
use serde::Serialize;

use crate::screencast::{self, ScreencastBusy, ScreencastLease, ScreencastListener, ScreencastUse};
use crate::tab_gate::{EffectiveEmulation, GateUse, TabGate};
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamFailure {
    Replaced,
    Closed,
    Unavailable,
    ScopeChanged,
    Stopped,
}

fn unavailable(reason: &'static str) -> StreamFailure {
    tracing::warn!(reason, "Project Browser frame stream unavailable");
    StreamFailure::Unavailable
}

#[derive(Default)]
struct Mailbox {
    generation: u64,
    frames: VecDeque<RawFrame>,
    overflow: bool,
    pane: bool,
    signaled: bool,
    mapping_requested: bool,
    observation: Option<Observation>,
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
    Overflow,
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

    fn take_observations(&self) -> (bool, Option<Observation>, Option<TitleSample>) {
        let mut mailbox = self.mailbox();
        (
            std::mem::take(&mut mailbox.mapping_requested),
            mailbox.observation.take(),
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
        mailbox.observation = None;
        mailbox.title = None;
        mailbox.overflow = false;
        mailbox.generation
    }

    fn generation_is_live(&self, generation: u64) -> bool {
        let mailbox = self.mailbox();
        !mailbox.stopped && mailbox.generation == generation
    }

    fn push_frame(&self, generation: u64, frame: RawFrame) {
        let mut mailbox = self.mailbox();
        if mailbox.stopped || mailbox.generation != generation {
            return;
        }
        if mailbox.frames.len() >= MAX_QUEUED_FRAMES {
            mailbox.overflow = true;
        } else {
            mailbox.frames.push_back(frame);
        }
        drop(mailbox);
        self.wake.notify_all();
    }

    fn wait(&self, deadline: Option<Instant>) -> Wake {
        let mut mailbox = self.mailbox();
        loop {
            if mailbox.stopped {
                return Wake::Stopped;
            }
            if mailbox.overflow {
                return Wake::Overflow;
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
}

#[derive(Clone)]
pub struct StreamIdentity {
    tab: Arc<Tab>,
    epoch: u64,
    owner: Arc<RuntimeOwnership>,
    retired: Arc<AtomicBool>,
    gate: Arc<TabGate>,
    raster_sequence: Arc<Mutex<u64>>,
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
        publish: impl FnOnce(bool) -> Result<(), StreamFailure>,
    ) -> Result<bool, StreamFailure> {
        self.check()?;
        with_raster_publication(
            &self.gate,
            &self.raster_sequence,
            stamp,
            spatial,
            live,
            |spatial| {
                self.check()?;
                publish(spatial)?;
                if live {
                    self.tab.seal_command_dispatch_recording();
                }
                Ok(())
            },
        )
    }
}

fn with_raster_publication<E>(
    gate: &TabGate,
    raster: &Mutex<u64>,
    stamp: FrameStamp,
    spatial: bool,
    live: bool,
    publish: impl FnOnce(bool) -> Result<(), E>,
) -> Result<bool, E> {
    gate.with_publication(stamp.revision, spatial, live, Instant::now, |spatial| {
        let raster = raster.lock().unwrap_or_else(|e| e.into_inner());
        if *raster != stamp.raster {
            return Ok(false);
        }
        publish(spatial)?;
        Ok(true)
    })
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
        self.gate.invalidate_spatial();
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
        gate.invalidate_spatial();
        Ok(Self {
            tab,
            epoch: owner.connection_epoch(),
            owner,
            world,
            lease,
            _visibility: None,
            gate,
            raster_sequence: Arc::default(),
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
        let mut watch = FrameWatch::new(self.gate.spatial_revision(), Instant::now());
        let mut started = start_cast(max_side)?;
        let mut observations = Observations::default();
        loop {
            check()?;
            if control.take_pane() {
                sync_pane();
            }
            let size_changed = control.max_side() != max_side;
            let restart = size_changed
                || matches!(
                    watch.poll(self.gate.spatial_revision(), Instant::now())?,
                    FrameWatchAction::Prime
                );
            if restart {
                control.begin_generation();
                drop(started);
                check()?;
                max_side = control.max_side();
                self.gate.invalidate_mapping_if_present();
                observations = Observations::default();
                started = start_cast(max_side)?;
            }
            let now = Instant::now();
            let (requested, result, title) = control.take_observations();
            let painted = observations.update(
                &self.gate,
                &self.raster_sequence,
                &surface,
                now,
                requested,
                result,
                title,
            );
            if let Some(frame) = painted {
                if publish(frame.clone())? {
                    watch.delivered(frame.stamp.revision);
                }
            } else if observations.latest.is_none() {
                spatial_changed();
            }
            observations.schedule(&identity, &self.world, control, now, quality, max_side);
            let deadline = earliest(watch.next_deadline(), observations.deadline());
            let raw = match control.wait(deadline) {
                Wake::Frame(raw) => raw,
                Wake::Signal | Wake::Deadline => continue,
                Wake::Overflow => return Err(unavailable("screencast frame queue overflow")),
                Wake::Stopped => return Err(StreamFailure::Stopped),
            };
            if within(CDP_BUDGET, || self.tab.ack_screencast(raw.session_id)).is_err() {
                check()?;
                return Err(unavailable("screencast frame acknowledgement failed"));
            }
            let Some(revision) = raw
                .revision
                .filter(|rev| identity.is_current_revision(*rev))
            else {
                continue;
            };
            watch.candidate(Instant::now());
            let mut raw = raw;
            let frame = match raw.paint(
                &identity,
                max_side,
                observations.zoom,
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
            if publish(frame.clone())? {
                watch.delivered(revision);
                observations.delivered(raw, frame, Instant::now());
            }
        }
    }
}

impl StreamIdentity {
    fn sharp_frame(&self, candidate: SharpCandidate, quality: u32, max_side: u32) -> Option<Frame> {
        let current = || {
            self.check().is_ok()
                && self.raster() == candidate.stamp.raster
                && self.gate.spatial_revision() == Some(candidate.stamp.revision)
        };
        if !current() || candidate.page_scale != 1.0 || candidate.zoom != 1.0 {
            return None;
        }
        let guard = self.gate.acquire(GateUse::Frame, Instant::now()).ok()?;
        let pane = guard.view().applied_pane?;
        let dpr = pane.device_scale_factor?;
        let viewport = candidate.viewport;
        if !current()
            || dpr <= 1.0
            || (dpr - viewport.device_scale_factor).abs() > 0.0001
            || (f64::from(pane.width) - viewport.width).abs() > 0.01
            || (f64::from(pane.height) - viewport.height).abs() > 0.01
        {
            return None;
        }
        let scale = sharp_scale(pane.width, pane.height, dpr, max_side);
        if (viewport.width.max(viewport.height) * dpr * scale).round()
            <= f64::from(candidate.width.max(candidate.height))
        {
            return None;
        }
        let data = within(SHARP_DEADLINE, || {
            let layout = self.tab.call_method(Page::GetLayoutMetrics(None)).ok()?;
            let visual = layout.css_visual_viewport;
            if !current() || visual.scale != 1.0 || visual.zoom != Some(1.0) {
                return None;
            }
            self.tab
                .call_method(Page::CaptureScreenshot {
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
                })
                .ok()
                .map(|shot| shot.data)
        })?;
        drop(guard);
        if !current() || data.len() > MAX_BASE64_BYTES {
            return None;
        }
        let jpeg = base64::prelude::BASE64_STANDARD.decode(data).ok()?;
        let (width, height) = jpeg_dimensions(&jpeg)?;
        if !current()
            || jpeg.len() > MAX_JPEG_BYTES
            || width.max(height) > max_side
            || width.max(height) <= candidate.width.max(candidate.height)
            || (f64::from(width) - viewport.width * dpr * scale).abs() > 1.0
            || (f64::from(height) - viewport.height * dpr * scale).abs() > 1.0
        {
            return None;
        }
        Some(Frame {
            stamp: candidate.stamp,
            spatial_input: true,
            width,
            height,
            url: candidate.url,
            title: candidate.title,
            viewport,
            jpeg: jpeg.into(),
        })
    }
}

enum FrameWatchAction {
    Wait,
    Prime,
}

struct FrameWatch {
    revision: Option<u64>,
    started: bool,
    deadline: Option<Instant>,
    primed: bool,
    rejected_since: Option<Instant>,
    last_rejection: &'static str,
}

impl FrameWatch {
    fn new(revision: Option<u64>, now: Instant) -> Self {
        Self {
            revision,
            started: false,
            deadline: revision.map(|_| now + FIRST_FRAME_BUDGET),
            primed: false,
            rejected_since: None,
            last_rejection: "stale screencast frame",
        }
    }

    fn poll(
        &mut self,
        revision: Option<u64>,
        now: Instant,
    ) -> Result<FrameWatchAction, StreamFailure> {
        if self.revision != revision {
            self.revision = revision;
            self.deadline = revision.map(|_| {
                now + if self.started {
                    RESUME_FRAME_BUDGET
                } else {
                    FIRST_FRAME_BUDGET
                }
            });
            self.primed = false;
            self.rejected_since = None;
        }
        if revision.is_none() {
            return Ok(FrameWatchAction::Wait);
        }
        if self
            .rejected_since
            .is_some_and(|since| now.duration_since(since) >= FIRST_FRAME_BUDGET)
        {
            return Err(unavailable(self.last_rejection));
        }
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            if self.primed || !self.started {
                let reason = if self.rejected_since.is_some() {
                    self.last_rejection
                } else if self.primed {
                    "no screencast frame after resuming"
                } else {
                    "no initial screencast frame"
                };
                return Err(unavailable(reason));
            }
            self.primed = true;
            self.deadline = Some(now + FIRST_FRAME_BUDGET);
            return Ok(FrameWatchAction::Prime);
        }
        Ok(FrameWatchAction::Wait)
    }

    fn candidate(&mut self, now: Instant) {
        self.rejected_since.get_or_insert(now);
        self.last_rejection = "stale screencast frame";
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.revision?;
        earliest(
            self.deadline,
            self.rejected_since.map(|since| since + FIRST_FRAME_BUDGET),
        )
    }

    fn delivered(&mut self, revision: u64) {
        self.revision = Some(revision);
        self.started = true;
        self.deadline = None;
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

struct SharpCandidate {
    arrived: Instant,
    stamp: FrameStamp,
    width: u32,
    height: u32,
    viewport: Viewport,
    url: String,
    title: String,
    page_scale: f64,
    zoom: f64,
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

    fn take_due(&mut self) -> Option<SharpCandidate> {
        if self.candidate.as_ref()?.arrived.elapsed() < SHARP_SETTLE
            || self
                .attempted
                .is_some_and(|at| at.elapsed() < SHARP_COOLDOWN)
        {
            return None;
        }
        self.attempted = Some(Instant::now());
        self.candidate.take()
    }
}

#[derive(Default)]
struct Observations {
    latest: Option<(RawFrame, Frame)>,
    zoom: Option<ZoomSample>,
    proved_zoom: Option<f64>,
    contradicted_raster: bool,
    zoom_requested: bool,
    zoom_after: Option<Instant>,
    title: Option<TitleSample>,
    title_requested: bool,
    title_after: Option<Instant>,
    sharp: SettledCapture,
}

enum Observation {
    Zoom(FrameStamp, ZoomSample),
    Sharp(Frame),
}

impl Observations {
    fn delivered(&mut self, raw: RawFrame, frame: Frame, now: Instant) {
        self.proved_zoom = self.zoom.map(|sample| sample.zoom);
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
        self.sharp.candidate =
            self.zoom
                .filter(|_| frame.spatial_input)
                .map(|sample| SharpCandidate {
                    arrived: now,
                    stamp: frame.stamp,
                    width: frame.width,
                    height: frame.height,
                    viewport: frame.viewport,
                    url: frame.url.clone(),
                    title: frame.title.clone(),
                    page_scale: raw.geometry.page_scale,
                    zoom: sample.zoom,
                });
    }

    fn deadline(&self) -> Option<Instant> {
        earliest(
            self.zoom.map(|sample| sample.until),
            earliest(
                self.zoom_after.filter(|_| self.zoom_requested),
                self.sharp.due_at(),
            ),
        )
    }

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
        if self
            .latest
            .as_ref()
            .is_some_and(|(_, f)| !revision_is(f.stamp.revision))
        {
            self.latest = None;
            self.zoom = None;
            self.proved_zoom = None;
            self.sharp.candidate = None;
            self.zoom_requested = false;
            self.title_requested = false;
        }
        if let Some(title) = title.filter(|t| revision_is(t.revision)) {
            self.title = Some(title);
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
        let expired = self.zoom.is_some_and(|sample| sample.until <= now);
        let contradicted = self.proved_zoom.is_some_and(|proved_zoom| {
            sample.is_some_and(|sample| sample.zoom != proved_zoom || !sample.matches(raw.geometry))
        });
        if expired || contradicted {
            if expired && !contradicted && !raster_is(frame.stamp) {
                // A queued newer raster can still paint. The expired proof cannot authorize it.
                return None;
            }
            self.zoom = None;
            self.sharp.candidate = None;
            self.zoom_requested = requested && !contradicted;
            let next = gate.invalidate_mapping(revision)?;
            if let Some((base, _, _)) = surface.0.as_mut().filter(|(base, _, _)| *base == revision)
            {
                *base = next;
            }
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
            let emulation = gate.effective_emulation(revision);
            if let Some(viewport) = raw.mapping(sample.page_confirmed, emulation, Some(sample), now)
            {
                if gate.refresh_mapping(revision, now, sample.until) {
                    self.zoom = Some(sample);
                    self.proved_zoom = Some(sample.zoom);
                    if !frame.spatial_input {
                        frame.spatial_input = true;
                        frame.viewport = viewport;
                        let promoted = frame.clone();
                        self.settle_sharp(now);
                        return Some(promoted);
                    }
                }
            }
        } else if let Some(Observation::Sharp(mut sharp)) = observation {
            if raster_current && sharp.stamp == frame.stamp && frame.spatial_input {
                sharp.title.clone_from(&frame.title);
                *frame = sharp;
                changed = true;
            }
        }
        (changed && raster_current).then(|| frame.clone())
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
        let Some((raw, frame)) = &self.latest else {
            return;
        };
        let stamp = frame.stamp;
        if !identity.is_current_revision(stamp.revision) || identity.raster() != stamp.raster {
            self.zoom_requested = false;
            self.sharp.candidate = None;
            return;
        }
        if self.zoom_requested && self.zoom_after.is_none_or(|at| now >= at) {
            self.zoom_requested = false;
            if raw.page.has_root()
                && identity
                    .gate
                    .effective_emulation(stamp.revision)
                    .dpr()
                    .is_some()
            {
                self.zoom_after = Some(now + ZOOM_REFRESH);
                observe_off_pump(identity, control, false, move |identity, mailbox| {
                    if !identity.is_current_revision(stamp.revision) {
                        return;
                    }
                    let until = Instant::now() + ZOOM_VALIDITY;
                    let Some(visual) = within(ZOOM_BUDGET, || {
                        identity.tab.call_method(Page::GetLayoutMetrics(None))
                    })
                    .ok()
                    .map(|layout| layout.css_visual_viewport) else {
                        return;
                    };
                    if let Some(zoom) = visual
                        .zoom
                        .filter(|zoom| positive(*zoom) && positive(visual.scale))
                    {
                        let sample = ZoomSample {
                            revision: stamp.revision,
                            zoom,
                            page_scale: visual.scale,
                            page_confirmed: true,
                            until,
                        };
                        mailbox.signal(|m| m.observation = Some(Observation::Zoom(stamp, sample)));
                    }
                });
            }
        }
        if self.title_requested && self.title_after.is_none_or(|at| now >= at) {
            self.title_requested = false;
            self.title_after = Some(now + Duration::from_secs(1));
            if let Some(context) =
                world.cached_project_title_context(identity.tab.get_target_id(), &raw.page)
            {
                observe_off_pump(identity, control, true, move |identity, mailbox| {
                    if identity.is_current_revision(stamp.revision) {
                        if let Some(title) = read_title(identity, stamp.revision, context) {
                            mailbox.signal(|m| m.title = Some(title));
                        }
                    }
                });
            }
        }
        if let Some(candidate) = self.sharp.take_due() {
            observe_off_pump(identity, control, false, move |identity, mailbox| {
                if let Some(frame) = identity.sharp_frame(candidate, quality, max_side) {
                    mailbox.signal(|m| m.observation = Some(Observation::Sharp(frame)));
                }
            });
        }
    }
}

fn observe_off_pump(
    identity: &StreamIdentity,
    control: &Arc<StreamControl>,
    title: bool,
    observe: impl FnOnce(&StreamIdentity, &ObservationMailbox) + Send + 'static,
) {
    let Some(permit) = identity.gate.try_auxiliary(title) else {
        return;
    };
    let identity = identity.clone();
    let mailbox = ObservationMailbox {
        generation: control.mailbox().generation,
        control: control.clone(),
    };
    let _ = std::thread::Builder::new()
        .name("project-frame-observe".into())
        .spawn(move || {
            let _permit = permit;
            if mailbox.control.generation_is_live(mailbox.generation) && identity.check().is_ok() {
                observe(&identity, &mailbox);
            }
        });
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

#[derive(Clone, Copy)]
struct Geometry {
    width: f64,
    height: f64,
    offset_top: f64,
    page_scale: f64,
    timestamp: Option<f64>,
}

#[derive(Default)]
struct SurfaceBaseline(Option<(u64, Geometry, SystemTime)>);

impl SurfaceBaseline {
    fn observe(
        &mut self,
        gate: &TabGate,
        raster: &Mutex<u64>,
        geometry: Geometry,
    ) -> (Option<FrameStamp>, bool) {
        let captured_at = geometry.capture_time();
        if !geometry.valid() || (geometry.timestamp.is_some() && captured_at.is_none()) {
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
                (Some(revision), !last.same_surface(&geometry))
            }
            None => (None, false),
        };
        let (admitted, invalidated) =
            gate.admit_surface(captured_at, baseline_revision, changed, raster);
        if let (Some((revision, _)), Some(captured)) = (admitted, captured_at) {
            self.0 = Some((revision, geometry, captured));
        }
        (
            admitted.map(|(revision, raster)| FrameStamp {
                revision,
                raster,
            }),
            invalidated,
        )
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

#[derive(Clone, Copy)]
struct ZoomSample {
    revision: u64,
    zoom: f64,
    page_scale: f64,
    page_confirmed: bool,
    until: Instant,
}

impl ZoomSample {
    fn matches(self, geometry: Geometry) -> bool {
        (self.page_scale - geometry.page_scale).abs() <= 0.01
    }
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

fn bounded_title(title: &str) -> String {
    let mut units = title.encode_utf16();
    let mut bounded = String::from_utf16_lossy(&units.by_ref().take(512).collect::<Vec<_>>());
    if units.next().is_some() {
        bounded.push('…');
    }
    bounded
}

impl RawFrame {
    fn paint(
        &self,
        identity: &StreamIdentity,
        max_side: u32,
        zoom: Option<ZoomSample>,
        title: Option<&TitleSample>,
    ) -> Result<Frame, &'static str> {
        let revision = self.revision.ok_or("stale screencast frame")?;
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
        let mapping = self.mapping(
            self.page.has_root(),
            identity.gate.effective_emulation(revision),
            zoom,
            Instant::now(),
        );
        let viewport = mapping
            .or_else(|| self.geometry.css_viewport(1.0, 1.0))
            .ok_or("invalid screencast viewport")?;
        let url = if self.page.has_root() {
            self.page.url.to_string()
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
            title: title
                .filter(|sample| sample.revision == revision)
                .map(|sample| sample.title.clone())
                .unwrap_or_default(),
            viewport,
            jpeg: jpeg.into(),
        })
    }

    fn mapping(
        &self,
        has_root: bool,
        emulation: EffectiveEmulation,
        sample: Option<ZoomSample>,
        now: Instant,
    ) -> Option<Viewport> {
        let revision = self.revision?;
        let sample = sample.filter(|sample| {
            sample.revision == revision && now < sample.until && sample.matches(self.geometry)
        })?;
        if !has_root {
            return None;
        }
        let dpr = emulation.dpr()? * sample.zoom;
        if !positive(dpr) {
            return None;
        }
        let mut viewport = self.geometry.css_viewport(sample.zoom, dpr)?;
        if let EffectiveEmulation::Pane(pane) = emulation {
            if (self.geometry.width - f64::from(pane.width)).abs() > 2.0
                || (self.geometry.height - self.geometry.offset_top - f64::from(pane.height)).abs()
                    > 2.0
            {
                return None;
            }
            if self.geometry.page_scale == 1.0 && sample.zoom == 1.0 {
                viewport.width = f64::from(pane.width);
                viewport.height = f64::from(pane.height);
            }
        }
        Some(viewport)
    }
}

fn positive(value: f64) -> bool {
    value.is_finite() && value > 0.0
}

fn within<T>(duration: Duration, call: impl FnOnce() -> T) -> T {
    let _deadline = CommandDeadlineGuard::new(Instant::now() + duration);
    call()
}

fn unix_seconds(now: SystemTime) -> f64 {
    now.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

struct Started<'a> {
    tab: &'a Tab,
    listener: ScreencastListener,
}

impl Drop for Started<'_> {
    fn drop(&mut self) {
        let _ = self.tab.remove_event_listener(&self.listener);
        let _ = within(CDP_BUDGET, || screencast::stop_screencast(self.tab));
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
                        gate.invalidate_spatial();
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
                                surface.observe(&gate, &raster_sequence, geometry)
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
    within(CDP_BUDGET, || {
        screencast::start_screencast(tab, quality, Some(max_side), Some(max_side))
    })
    .map_err(|_| unavailable("screencast start failed"))?;
    Ok(started)
}

fn jpeg_dimensions(mut data: &[u8]) -> Option<(u32, u32)> {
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
        let mut watch = FrameWatch::new(Some(1), now);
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

    use super::*;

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
}
