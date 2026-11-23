use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TrySendError};
use std::thread;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use headless_chrome::browser::transport::{
    CommandDeadlineGuard, CommandTimeout, TargetCallPoll, profile_counters, profiling_enabled,
};
use headless_chrome::protocol::cdp::{Page, Runtime, types::Event};
use headless_chrome::Tab;
use serde::Serialize;

use crate::screencast::{self, ScreencastBusy, ScreencastLease, ScreencastListener, ScreencastUse};
use crate::tab_gate::{EffectiveEmulation, GateUse, TabGate};
use crate::world::{ProjectPage, bounded_url};
use crate::{RuntimeOwnership, WorldManager};

pub const MAX_JPEG_BYTES: usize = 4 * 1024 * 1024;
const MAX_BASE64_BYTES: usize = MAX_JPEG_BYTES.div_ceil(3) * 4;
const CDP_BUDGET: Duration = Duration::from_secs(1);
const ZOOM_BUDGET: Duration = Duration::from_millis(500);
const POLL: Duration = Duration::from_millis(100);
const MAINTENANCE_INTERVAL: Duration = Duration::from_millis(500);
const ZOOM_REFRESH: Duration = Duration::from_secs(1);
const ZOOM_VALIDITY: Duration = Duration::from_secs(3);
const TITLE_REFRESH: Duration = Duration::from_secs(1);
const TITLE_BUDGET: Duration = Duration::from_millis(150);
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

pub struct ProjectFrameStream {
    tab: Arc<Tab>,
    epoch: u64,
    owner: Arc<RuntimeOwnership>,
    world: WorldManager,
    lease: ScreencastLease,
    gate: Arc<TabGate>,
    raster_sequence: Arc<AtomicU64>,
    delivery: Arc<Mutex<Option<(u64, Instant)>>>,
}

#[derive(Clone)]
pub struct StreamIdentity {
    tab: Arc<Tab>,
    epoch: u64,
    owner: Arc<RuntimeOwnership>,
    retired: Arc<AtomicBool>,
    gate: Arc<TabGate>,
    raster_sequence: Arc<AtomicU64>,
    delivery: Arc<Mutex<Option<(u64, Instant)>>>,
}

impl StreamIdentity {
    pub fn check(&self) -> Result<(), StreamFailure> {
        let live = self.owner.has_stream_tab(&self.tab);
        if !self.owner.is_connection_epoch(self.epoch) {
            return Err(StreamFailure::Replaced);
        }
        if self.retired.load(Ordering::Acquire) || !live {
            return Err(StreamFailure::Closed);
        }
        if !self.owner.is_connected() {
            return Err(unavailable("browser disconnected"));
        }
        Ok(())
    }

    pub fn is_current_frame(&self, frame: &Frame) -> bool {
        self.is_current_revision(frame.revision)
            && frame
                .sharp_raster
                .is_none_or(|raster| self.raster_sequence.load(Ordering::Acquire) == raster)
    }

    fn is_current_revision(&self, revision: u64) -> bool {
        self.gate.display_revision() == revision
    }

    pub fn admit_publication(&self, frame: &Frame) -> bool {
        if !self.is_current_frame(frame)
            || (frame.spatial_input && !self.gate.publish_recent_spatial(frame.revision))
        {
            return false;
        }
        self.tab.seal_command_dispatch_recording();
        if frame.spatial_input || frame.sharp_raster.is_none() {
            *self.delivery.lock().unwrap() = Some((frame.revision, Instant::now()));
        }
        true
    }
}

#[derive(Serialize, Clone, Copy)]
pub struct Viewport {
    pub width: f64,
    pub height: f64,
    pub device_scale_factor: f64,
}

#[derive(Clone)]
pub struct Frame {
    pub spatial_input: bool,
    pub revision: u64,
    pub sharp_raster: Option<u64>,
    pub width: u32,
    pub height: u32,
    pub url: String,
    pub title: String,
    pub viewport: Viewport,
    pub jpeg: Arc<[u8]>,
}

impl Drop for ProjectFrameStream {
    fn drop(&mut self) {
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
        world.observe_project_page(tab.get_target_id(), &gate);
        gate.invalidate_spatial();
        Ok(Self {
            tab,
            epoch: owner.connection_epoch(),
            owner,
            world,
            lease,
            gate,
            raster_sequence: Arc::default(),
            delivery: Arc::default(),
        })
    }

    pub fn identity(&self) -> StreamIdentity {
        StreamIdentity {
            tab: self.tab.clone(),
            epoch: self.epoch,
            owner: self.owner.clone(),
            retired: self.lease.retired.clone(),
            gate: self.gate.clone(),
            raster_sequence: self.raster_sequence.clone(),
            delivery: self.delivery.clone(),
        }
    }

    pub fn run(
        self,
        quality: u32,
        max_side: u32,
        check: impl Fn() -> Result<(), StreamFailure>,
        maintain: impl Fn() + Send + Sync + 'static,
        mut publish: impl FnMut(Frame) -> Result<(), StreamFailure>,
    ) -> Result<(), StreamFailure> {
        check()?;
        let identity = self.identity();
        let surface = Arc::new(Mutex::new(SurfaceBaseline::default()));
        let start_cast = || {
            start(
                &self.tab,
                self.world.clone(),
                self.gate.clone(),
                self.raster_sequence.clone(),
                surface.clone(),
                quality,
                max_side,
            )
        };
        let profile_start = profiling_enabled().then(profile_counters);
        let mut first_frame = true;
        let mut watch = FrameWatch::new(Instant::now());
        let mut started = start_cast()?;
        let mut delivery = None;
        let mut latest: Option<(RawFrame, Frame)> = None;
        let mut latest_sharp: Option<Frame> = None;
        let mut zoom = None;
        let mut sampled_title = None;
        let mut scheduler = AuxiliarySchedule::new(Instant::now());
        let (aux_tx, aux_rx) = mpsc::sync_channel(1);
        let (title_tx, title_rx) = mpsc::sync_channel(1);
        let mut aux = AuxiliaryLane {
            reply: aux_tx,
            title_reply: title_tx,
            maintain: Arc::new(maintain),
            identity: identity.clone(),
            world: self.world.clone(),
            quality,
            max_side,
        };
        loop {
            check()?;
            let newer_delivery = *self.delivery.lock().unwrap();
            if newer_delivery != delivery {
                delivery = newer_delivery;
                if let Some((revision, at)) = delivery {
                    watch.delivered(revision, at);
                }
            }
            while let Ok(title) = title_rx.try_recv() {
                let title: TitleSample = title;
                if identity.is_current_revision(title.revision) {
                    sampled_title = Some(title);
                }
            }
            let mut revoke = zoom
                .filter(|sample: &ZoomSample| sample.until <= Instant::now())
                .map(|sample| sample.revision);
            while let Ok(result) = aux_rx.try_recv() {
                match result {
                    Auxiliary::Zoom(sample)
                        if identity.is_current_revision(sample.revision)
                            && sample.until > Instant::now()
                            && revoke.is_none() =>
                    {
                        let authorized = latest.as_ref().filter(|(_, frame)| {
                            frame.revision == sample.revision && frame.spatial_input
                        });
                        if authorized.is_some_and(|(raw, _)| sample.contradicts(raw.geometry, zoom))
                        {
                            revoke = Some(sample.revision);
                        } else if self.gate.refresh_mapping(sample.revision, sample.until) {
                            zoom = Some(sample);
                        }
                    }
                    Auxiliary::Sharp(mut frame)
                        if revoke.is_none()
                            && identity.is_current_frame(&frame)
                            && self.gate.mapping_is_recent(frame.revision, Instant::now()) =>
                    {
                        frame.title = title_for(frame.revision, sampled_title.as_ref());
                        latest_sharp = Some(frame.clone());
                        publish(frame)?;
                    }
                    _ => {}
                }
            }
            if let Some(old) = revoke {
                zoom = None;
                latest_sharp = None;
                scheduler.sharp.candidate = None;
                let new = self.gate.invalidate_mapping(old);
                if let Some(new) = new {
                    if let Some((raw, frame)) = latest.as_mut().filter(|(raw, frame)| {
                        frame.revision == old
                            && raw.raster_sequence == self.raster_sequence.load(Ordering::Acquire)
                    }) {
                        raw.revision = None;
                        frame.revision = new;
                        frame.spatial_input = false;
                        frame.viewport = raw
                            .geometry
                            .css_viewport(1.0, 1.0)
                            .expect("admitted geometry");
                        frame.sharp_raster = Some(raw.raster_sequence);
                        if let Some(title) =
                            sampled_title.as_mut().filter(|title| title.revision == old)
                        {
                            title.revision = new;
                        }
                        publish(frame.clone())?;
                    }
                }
            }
            if let Some((raw, frame)) = latest.as_mut().filter(|(raw, frame)| {
                identity.is_current_revision(frame.revision)
                    && raw.raster_sequence == self.raster_sequence.load(Ordering::Acquire)
            }) {
                let title = title_for(frame.revision, sampled_title.as_ref());
                let mapping = (!frame.spatial_input)
                    .then(|| raw.mapping(&self.gate, zoom))
                    .flatten();
                if mapping.is_some() || title != frame.title {
                    frame.title = title;
                    if let Some((viewport, zoom)) = mapping {
                        frame.viewport = viewport;
                        frame.spatial_input = true;
                        scheduler.sharp.candidate = Some(SharpCandidate::new(raw, frame, zoom));
                    }
                    if identity.is_current_frame(frame) {
                        if let Some(sharp) = latest_sharp
                            .as_mut()
                            .filter(|sharp| identity.is_current_frame(sharp))
                        {
                            sharp.title.clone_from(&frame.title);
                            publish(sharp.clone())?;
                        } else {
                            publish(frame.clone())?;
                        }
                    }
                }
            }
            match watch.poll(self.gate.display_revision(), Instant::now())? {
                FrameWatchAction::Wait => {}
                FrameWatchAction::Prime => {
                    started.stop()?;
                    check()?;
                    latest = None;
                    latest_sharp = None;
                    zoom = None;
                    sampled_title = None;
                    scheduler.sharp.candidate = None;
                    started = start_cast()?;
                }
            }
            started.check()?;
            let raw = match started.frames.recv_timeout(POLL) {
                Ok(raw) => raw,
                Err(RecvTimeoutError::Timeout) => {
                    aux.schedule(&mut scheduler, latest.as_ref(), delivery.is_some());
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(unavailable("screencast frame channel closed"));
                }
            };
            check()?;
            watch.candidate(Instant::now());
            let Some(revision) = raw
                .revision
                .filter(|revision| identity.is_current_revision(*revision))
            else {
                continue;
            };
            let (jpeg, width, height) = match raw.decode(max_side) {
                Ok(image) => image,
                Err(reason) => {
                    watch.last_rejection = reason;
                    continue;
                }
            };
            let mapping = raw.mapping(&self.gate, zoom);
            let Some(viewport) = mapping
                .map(|(viewport, _)| viewport)
                .or_else(|| raw.geometry.css_viewport(1.0, 1.0))
            else {
                watch.last_rejection = "invalid screencast viewport";
                continue;
            };
            let url = if raw.page.has_root() {
                raw.page.url.to_string()
            } else {
                bounded_url(&self.tab.cached_target_info().url, None).to_string()
            };
            let frame = Frame {
                revision,
                spatial_input: mapping.is_some(),
                sharp_raster: None,
                width,
                height,
                title: title_for(revision, sampled_title.as_ref()),
                url,
                viewport,
                jpeg,
            };
            check()?;
            if identity.is_current_frame(&frame) {
                latest_sharp = None;
                scheduler.sharp.candidate =
                    mapping.map(|(_, zoom)| SharpCandidate::new(&raw, &frame, zoom));
                publish(frame.clone())?;
                if first_frame {
                    first_frame = false;
                    if let Some(before) = profile_start {
                        let after = profile_counters();
                        tracing::debug!(
                            evaluate = after.evaluate - before.evaluate,
                            call_function = after.call_function - before.call_function,
                            frame_tree = after.frame_tree - before.frame_tree,
                            layout_metrics = after.layout_metrics - before.layout_metrics,
                            "Project Browser first compositor frame command counts"
                        );
                    }
                }
                latest = Some((raw, frame));
                aux.schedule(&mut scheduler, latest.as_ref(), delivery.is_some());
            }
        }
    }
}

struct AuxiliarySchedule {
    zoom: Option<(u64, Instant)>,
    title: Option<(u64, Instant)>,
    sharp: SettledCapture,
    maintenance: Instant,
}

impl AuxiliarySchedule {
    fn new(now: Instant) -> Self {
        Self {
            zoom: None,
            title: None,
            sharp: SettledCapture::default(),
            maintenance: now + MAINTENANCE_INTERVAL,
        }
    }

    fn next(
        &mut self,
        now: Instant,
        frame: Option<&Frame>,
        probe_zoom: bool,
    ) -> Option<AuxiliaryJob> {
        if now >= self.maintenance {
            self.maintenance = now + MAINTENANCE_INTERVAL;
            return Some(AuxiliaryJob::Maintain);
        }
        if let Some(frame) = frame {
            if probe_zoom && Self::due(self.zoom, frame.revision, now, ZOOM_REFRESH) {
                self.zoom = Some((frame.revision, now));
                return Some(AuxiliaryJob::Zoom(frame.revision));
            }
            if let Some(candidate) = self.sharp.take_due(now) {
                return Some(AuxiliaryJob::Sharp(candidate));
            }
            if Self::due(self.title, frame.revision, now, TITLE_REFRESH) {
                self.title = Some((frame.revision, now));
                return Some(AuxiliaryJob::Title(frame.revision));
            }
        }
        None
    }

    fn due(last: Option<(u64, Instant)>, revision: u64, now: Instant, interval: Duration) -> bool {
        last.is_none_or(|(last_revision, at)| last_revision != revision || now - at >= interval)
    }
}

struct AuxiliaryLane<F> {
    reply: mpsc::SyncSender<Auxiliary>,
    title_reply: mpsc::SyncSender<TitleSample>,
    maintain: Arc<F>,
    identity: StreamIdentity,
    world: WorldManager,
    quality: u32,
    max_side: u32,
}

impl<F: Fn() + Send + Sync + 'static> AuxiliaryLane<F> {
    fn schedule(
        &mut self,
        schedule: &mut AuxiliarySchedule,
        latest: Option<&(RawFrame, Frame)>,
        first_delivered: bool,
    ) {
        let Some(permit) = self.identity.gate.try_auxiliary() else {
            return;
        };
        let identity = self.identity.clone();
        let latest = latest
            .filter(|(_, frame)| first_delivered && identity.is_current_revision(frame.revision));
        let probe_zoom = latest.is_some_and(|(raw, frame)| {
            raw.page.has_root()
                && identity
                    .gate
                    .effective_emulation(frame.revision)
                    .dpr()
                    .is_some()
        });
        let Some(job) = schedule.next(Instant::now(), latest.map(|(_, frame)| frame), probe_zoom)
        else {
            return;
        };
        let title_context = if let AuxiliaryJob::Title(revision) = &job {
            let Some((raw, _)) = latest else { return };
            let Some(context) = self
                .world
                .cached_project_title_context(identity.tab.get_target_id(), &raw.page)
            else {
                return;
            };
            if !identity.is_current_revision(*revision) {
                return;
            }
            let Some(title_permit) = identity
                .gate
                .try_schedule_title(Instant::now(), TITLE_REFRESH)
            else {
                return;
            };
            Some((context, title_permit))
        } else {
            None
        };
        let permit = if title_context.is_some() {
            drop(permit);
            None
        } else {
            Some(permit)
        };
        let reply = self.reply.clone();
        let title_reply = self.title_reply.clone();
        let maintain = self.maintain.clone();
        let (quality, max_side) = (self.quality, self.max_side);
        let _ = thread::Builder::new()
            .name("project-frame-aux".into())
            .spawn(move || {
                let _permit = permit;
                if identity.check().is_err() {
                    return;
                }
                let result = match job {
                    AuxiliaryJob::Zoom(revision) if identity.is_current_revision(revision) => {
                        let until = Instant::now() + ZOOM_VALIDITY;
                        within(ZOOM_BUDGET, || {
                            identity.tab.call_method(Page::GetLayoutMetrics(None))
                        })
                        .ok()
                        .and_then(|metrics| {
                            let visual = metrics.css_visual_viewport;
                            let zoom = visual.zoom?;
                            (positive(zoom) && positive(visual.scale)).then_some(Auxiliary::Zoom(
                                ZoomSample {
                                    revision,
                                    zoom,
                                    page_scale: visual.scale,
                                    until,
                                },
                            ))
                        })
                    }
                    AuxiliaryJob::Sharp(candidate) => identity
                        .sharp_frame(candidate, quality, max_side)
                        .map(Auxiliary::Sharp),
                    AuxiliaryJob::Title(revision) if identity.is_current_revision(revision) => {
                        if let Some((context, _permit)) = title_context {
                            if let Some(title) = read_title(&identity, revision, context) {
                                let _ = title_reply.try_send(title);
                            }
                        }
                        None
                    }
                    AuxiliaryJob::Maintain => {
                        maintain();
                        None
                    }
                    _ => None,
                };
                if let Some(result) = result {
                    let _ = reply.try_send(result);
                }
            });
    }
}

impl StreamIdentity {
    fn sharp_frame(&self, candidate: SharpCandidate, quality: u32, max_side: u32) -> Option<Frame> {
        let current = || {
            self.check().is_ok()
                && self.raster_sequence.load(Ordering::Acquire) == candidate.raster_sequence
                && self.gate.spatial_revision() == Some(candidate.revision)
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
            spatial_input: true,
            revision: candidate.revision,
            sharp_raster: Some(candidate.raster_sequence),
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
    initial_deadline: Instant,
    delivered_revision: Option<u64>,
    resume: Option<(Instant, bool)>,
    rejected_since: Option<Instant>,
    last_rejection: &'static str,
}

impl FrameWatch {
    fn new(now: Instant) -> Self {
        Self {
            initial_deadline: now + FIRST_FRAME_BUDGET,
            delivered_revision: None,
            resume: None,
            rejected_since: None,
            last_rejection: "stale screencast frame",
        }
    }

    fn poll(&mut self, revision: u64, now: Instant) -> Result<FrameWatchAction, StreamFailure> {
        let Some(delivered) = self.delivered_revision else {
            return if now >= self.initial_deadline {
                Err(unavailable(if self.rejected_since.is_some() {
                    self.last_rejection
                } else {
                    "no initial screencast frame"
                }))
            } else {
                Ok(FrameWatchAction::Wait)
            };
        };
        if self
            .rejected_since
            .is_some_and(|since| now - since >= FIRST_FRAME_BUDGET)
        {
            return Err(unavailable(self.last_rejection));
        }
        if delivered != revision || self.resume.is_some() {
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

    fn candidate(&mut self, now: Instant) {
        self.rejected_since.get_or_insert(now);
        self.last_rejection = "stale screencast frame";
    }

    fn delivered(&mut self, revision: u64, at: Instant) {
        let before_deadline = self.delivered_revision.is_some() || at < self.initial_deadline;
        let before_resume_expiry = self.resume.is_none_or(|(until, primed)| {
            at < (if primed {
                until
            } else {
                until + FIRST_FRAME_BUDGET
            })
        });
        if before_deadline && before_resume_expiry {
            self.delivered_revision = Some(revision);
            self.resume = None;
            self.rejected_since = None;
        }
    }
}

fn sharp_scale(width: u32, height: u32, dpr: f64, max_side: u32) -> f64 {
    (f64::from(max_side) / (f64::from(width.max(height)) * dpr)).min(1.0)
}

struct SharpCandidate {
    arrived: Instant,
    raster_sequence: u64,
    revision: u64,
    width: u32,
    height: u32,
    viewport: Viewport,
    url: String,
    title: String,
    page_scale: f64,
    zoom: f64,
}

impl SharpCandidate {
    fn new(raw: &RawFrame, frame: &Frame, zoom: f64) -> Self {
        Self {
            arrived: Instant::now(),
            raster_sequence: raw.raster_sequence,
            revision: frame.revision,
            width: frame.width,
            height: frame.height,
            viewport: frame.viewport,
            url: frame.url.clone(),
            title: frame.title.clone(),
            page_scale: raw.geometry.page_scale,
            zoom,
        }
    }
}

#[derive(Default)]
struct SettledCapture {
    candidate: Option<SharpCandidate>,
    attempted: Option<Instant>,
}

impl SettledCapture {
    fn take_due(&mut self, now: Instant) -> Option<SharpCandidate> {
        if now - self.candidate.as_ref()?.arrived < SHARP_SETTLE
            || self.attempted.is_some_and(|at| now - at < SHARP_COOLDOWN)
        {
            return None;
        }
        self.attempted = Some(now);
        self.candidate.take()
    }
}

struct RawFrame {
    raster_sequence: u64,
    page: ProjectPage,
    revision: Option<u64>,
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
    fn observe(&mut self, gate: &TabGate, geometry: Geometry) -> Option<u64> {
        let captured_at = geometry
            .timestamp
            .and_then(|seconds| UNIX_EPOCH.checked_add(Duration::try_from_secs_f64(seconds).ok()?));
        if !geometry.valid() || (geometry.timestamp.is_some() && captured_at.is_none()) {
            if !captured_at
                .zip(self.0)
                .is_some_and(|(at, (_, _, last))| at < last)
            {
                gate.revoke_ambiguous_surface(captured_at);
            }
            return None;
        }
        let (baseline_revision, changed) = match self.0 {
            Some((revision, last, captured)) => {
                if captured_at.is_some_and(|time| time < captured) {
                    return None;
                }
                (Some(revision), !last.same_surface(&geometry))
            }
            None => (None, false),
        };
        let revision = gate.admit_surface(captured_at, baseline_revision, changed)?;
        if let Some(captured) = captured_at {
            self.0 = Some((revision, geometry, captured));
        }
        Some(revision)
    }
}

impl Geometry {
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
    until: Instant,
}

impl ZoomSample {
    fn matches(self, geometry: Geometry) -> bool {
        (self.page_scale - geometry.page_scale).abs() <= 0.01
    }

    fn contradicts(self, authorized_geometry: Geometry, old: Option<Self>) -> bool {
        old.is_none_or(|old| old.zoom != self.zoom) || !self.matches(authorized_geometry)
    }
}

enum AuxiliaryJob {
    Zoom(u64),
    Sharp(SharpCandidate),
    Maintain,
    Title(u64),
}

enum Auxiliary {
    Zoom(ZoomSample),
    Sharp(Frame),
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

    fn mapping(&self, gate: &TabGate, sample: Option<ZoomSample>) -> Option<(Viewport, f64)> {
        let revision = self.revision?;
        let sample = sample.filter(|sample| {
            sample.revision == revision
                && sample.until > Instant::now()
                && sample.matches(self.geometry)
        })?;
        let emulation = gate.effective_emulation(revision);
        let dpr = emulation.dpr()? * sample.zoom;
        if !self.page.has_root() || !positive(dpr) {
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
        Some((viewport, sample.zoom))
    }
}

fn positive(value: f64) -> bool {
    value.is_finite() && value > 0.0
}

struct TitleSample {
    revision: u64,
    title: String,
}

fn read_title(identity: &StreamIdentity, revision: u64, context: String) -> Option<TitleSample> {
    let deadline = Instant::now() + TITLE_BUDGET;
    let dispatch = within(TITLE_BUDGET, || {
        identity.tab.send_method(Runtime::Evaluate {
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
    });
    let mut pending = match dispatch {
        Ok(pending) => pending,
        Err(error) => {
            if error
                .downcast_ref::<CommandTimeout>()
                .is_some_and(|timeout| timeout.effect_unknown)
            {
                while identity.is_current_revision(revision) && identity.tab.is_transport_open() {
                    thread::sleep(POLL);
                }
            }
            return None;
        }
    };
    loop {
        if !identity.is_current_revision(revision) || !identity.tab.is_transport_open() {
            return None;
        }
        match pending.poll() {
            TargetCallPoll::Pending(next) => {
                pending = next;
                thread::sleep(Duration::from_millis(25));
            }
            TargetCallPoll::Settled(result) => {
                let result = result.ok()?;
                if Instant::now() >= deadline || result.exception_details.is_some() {
                    return None;
                }
                let value = result.result.value?;
                return Some(TitleSample {
                    revision,
                    title: bounded_title(value.as_str()?),
                });
            }
        }
    }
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
    gate: Arc<TabGate>,
    listener: Option<ScreencastListener>,
    frames: Receiver<RawFrame>,
    overflow: Arc<AtomicBool>,
    ack_failed: Arc<AtomicBool>,
}

impl Started<'_> {
    fn check(&self) -> Result<(), StreamFailure> {
        if self.ack_failed.load(Ordering::Acquire) {
            return Err(unavailable("screencast frame acknowledgement failed"));
        }
        if self.overflow.load(Ordering::Acquire) {
            return Err(unavailable("screencast frame queue overflow"));
        }
        Ok(())
    }

    fn stop(&mut self) -> Result<(), StreamFailure> {
        let Some(listener) = self.listener.take() else {
            return Ok(());
        };
        self.gate.invalidate_spatial();
        let _ = self.tab.remove_event_listener(&listener);
        within(CDP_BUDGET, || screencast::stop_screencast(self.tab))
            .map_err(|_| unavailable("screencast stop failed"))
    }
}

impl Drop for Started<'_> {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn receive_frame<T>(
    ack: impl FnOnce() -> bool,
    enqueue: impl FnOnce() -> Result<(), TrySendError<T>>,
    overflow: &AtomicBool,
    ack_failed: &AtomicBool,
) {
    if matches!(enqueue(), Err(TrySendError::Full(_))) {
        overflow.store(true, Ordering::Release);
    }
    if !ack() {
        ack_failed.store(true, Ordering::Release);
    }
}

#[allow(clippy::too_many_arguments)]
fn start(
    tab: &Arc<Tab>,
    world: WorldManager,
    gate: Arc<TabGate>,
    raster_sequence: Arc<AtomicU64>,
    surface: Arc<Mutex<SurfaceBaseline>>,
    quality: u32,
    max_side: u32,
) -> Result<Started<'_>, StreamFailure> {
    let (sender, frames) = mpsc::sync_channel(4);
    let overflow = Arc::new(AtomicBool::new(false));
    let ack_failed = Arc::new(AtomicBool::new(false));
    let listener = tab
        .add_event_listener(Arc::new({
            let overflow = overflow.clone();
            let ack_failed = ack_failed.clone();
            let ack_tab = Arc::downgrade(tab);
            let target_id = tab.get_target_id().clone();
            let gate = gate.clone();
            move |event: &Event| match event {
                Event::PageFrameResized(_) => gate.invalidate_spatial(),
                Event::PageScreencastFrame(event) => {
                    let params = &event.params;
                    receive_frame(
                        || {
                            ack_tab.upgrade().is_some_and(|tab| {
                                within(CDP_BUDGET, || {
                                    tab.send_method(Page::ScreencastFrameAck {
                                        session_id: params.session_id,
                                    })
                                })
                                .is_ok()
                            })
                        },
                        || {
                            let meta = &params.metadata;
                            let geometry = Geometry {
                                width: meta.device_width,
                                height: meta.device_height,
                                offset_top: meta.offset_top,
                                page_scale: meta.page_scale_factor,
                                timestamp: meta.timestamp,
                            };
                            let page = world.project_page(&target_id);
                            let revision = surface.lock().unwrap().observe(&gate, geometry).filter(
                                |_| match (page.cutoff, geometry.timestamp) {
                                    (Some(cutoff), Some(captured)) => {
                                        captured >= unix_seconds(cutoff)
                                    }
                                    _ => true,
                                },
                            );
                            let sequence = raster_sequence.fetch_add(1, Ordering::AcqRel) + 1;
                            let data = (revision.is_some()
                                && params.data.len() <= MAX_BASE64_BYTES)
                                .then(|| params.data.clone())
                                .unwrap_or_default();
                            let frame = RawFrame {
                                raster_sequence: sequence,
                                data,
                                page,
                                revision,
                                geometry,
                            };
                            sender.try_send(frame)
                        },
                        &overflow,
                        &ack_failed,
                    );
                }
                _ => {}
            }
        }))
        .map_err(|_| unavailable("screencast listener failed"))?;
    let started = Started {
        tab,
        gate,
        listener: Some(listener),
        frames,
        overflow,
        ack_failed,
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
    fn stream_watchdog_acks_during_a_long_write_then_waits_for_the_new_revision() {
        let now = Instant::now();
        let mut watch = FrameWatch::new(now);
        watch.delivered(1, now);
        let (send, receive) = mpsc::sync_channel(4);
        let overflow = AtomicBool::new(false);
        let failed = AtomicBool::new(false);
        let mut acked = Vec::new();
        for id in 0..32 {
            receive_frame(
                || {
                    acked.push(id);
                    true
                },
                || send.try_send(id),
                &overflow,
                &failed,
            );
        }
        assert_eq!(acked, (0..32).collect::<Vec<_>>());
        assert_eq!(receive.try_iter().collect::<Vec<_>>(), [0, 1, 2, 3]);
        assert!(overflow.load(Ordering::Acquire));
        assert!(!failed.load(Ordering::Acquire));
        assert!(matches!(watch.poll(2, now), Ok(FrameWatchAction::Wait)));
        assert!(matches!(
            watch.poll(3, now + RESUME_FRAME_BUDGET),
            Ok(FrameWatchAction::Prime)
        ));
        assert!(matches!(
            watch.poll(4, now + RESUME_FRAME_BUDGET + FIRST_FRAME_BUDGET),
            Err(StreamFailure::Unavailable)
        ));
    }

    #[test]
    fn failed_maintenance_and_revision_churn_do_not_extend_the_initial_deadline() {
        let now = Instant::now();
        let mut watch = FrameWatch::new(now);
        let mut scheduler = AuxiliarySchedule::new(now);
        for revision in 1..6 {
            let at = now + Duration::from_secs(revision);
            assert!(matches!(
                scheduler.next(at, None, false),
                Some(AuxiliaryJob::Maintain)
            ));
            assert!(matches!(
                watch.poll(revision, at),
                Ok(FrameWatchAction::Wait)
            ));
        }
        assert!(matches!(
            watch.poll(6, now + FIRST_FRAME_BUDGET),
            Err(StreamFailure::Unavailable)
        ));
    }

    #[test]
    fn zoom_refresh_compares_against_authorized_raster_not_previous_sample() {
        let gate = Arc::new(TabGate::default());
        gate.invalidate_spatial();
        let revision = gate.display_revision();
        let initial = ZoomSample {
            revision,
            zoom: 1.0,
            page_scale: 1.0,
            until: Instant::now() + ZOOM_VALIDITY,
        };
        let first = ZoomSample {
            page_scale: 1.009,
            ..initial
        };
        let drift = ZoomSample {
            page_scale: 1.018,
            ..initial
        };
        let raster = geometry(None);
        assert!(!first.contradicts(raster, Some(initial)));
        assert!(drift.contradicts(raster, Some(first)));
        assert!(gate.refresh_mapping(revision, initial.until));
        assert!(gate.publish_recent_spatial(revision));
        let input = gate.acquire(GateUse::Input, Instant::now()).unwrap();
        assert!(input.accepts_spatial(&revision.to_string()));
        assert!(gate.invalidate_mapping(revision).is_some());
        assert!(!input.accepts_spatial(&revision.to_string()));
        assert!(!gate.refresh_mapping(revision, drift.until));
    }

    #[test]
    fn ambiguous_current_geometry_revokes_but_older_malformed_data_does_not() {
        let gate = Arc::new(TabGate::default());
        gate.invalidate_spatial();
        let revision = gate.display_revision();
        let since = gate.spatial_since(revision).unwrap();
        let stamp = unix_seconds(since + Duration::from_secs(1));
        let mut baseline = SurfaceBaseline::default();
        assert_eq!(
            baseline.observe(&gate, geometry(Some(stamp))),
            Some(revision)
        );
        assert!(gate.publish_spatial(revision));
        let input = gate.acquire(GateUse::Input, Instant::now()).unwrap();
        let invalid = Geometry {
            page_scale: 0.0,
            ..geometry(Some(stamp - 0.5))
        };
        assert_eq!(baseline.observe(&gate, invalid), None);
        assert!(input.accepts_spatial(&revision.to_string()));
        assert_eq!(
            baseline.observe(
                &gate,
                Geometry {
                    timestamp: Some(stamp + 0.5),
                    ..invalid
                }
            ),
            None
        );
        assert!(!input.accepts_spatial(&revision.to_string()));
        assert_ne!(gate.display_revision(), revision);
        assert_eq!(baseline.observe(&gate, geometry(None)), None);
    }

    #[test]
    fn changed_surface_without_capture_time_revokes_input_until_timestamped_recovery() {
        let gate = Arc::new(TabGate::default());
        gate.invalidate_spatial();
        let old = gate.spatial_revision().unwrap();
        let since = gate.spatial_since(old).unwrap();
        let mut baseline = SurfaceBaseline::default();
        let geometry = |width, timestamp| Geometry {
            width,
            height: 480.0,
            offset_top: 0.0,
            page_scale: 1.0,
            timestamp,
        };
        let confirmed = unix_seconds(since + Duration::from_secs(1));
        let input = gate.acquire(GateUse::Input, Instant::now()).unwrap();

        assert_eq!(baseline.observe(&gate, geometry(640.0, None)), None);
        assert_eq!(
            baseline.observe(&gate, geometry(640.0, Some(confirmed))),
            Some(old)
        );
        assert!(gate.publish_spatial(old));
        assert!(input.accepts_spatial(&old.to_string()));
        assert_eq!(baseline.observe(&gate, geometry(640.0, None)), Some(old));

        assert_eq!(baseline.observe(&gate, geometry(800.0, None)), None);
        assert!(!input.accepts_spatial(&old.to_string()));
        assert!(!gate.publish_spatial(old));
        let next = gate.spatial_revision().unwrap();
        assert_ne!(next, old);
        assert_eq!(baseline.observe(&gate, geometry(800.0, None)), None);
        assert_eq!(baseline.observe(&gate, geometry(640.0, None)), None);
        assert_eq!(gate.spatial_revision(), Some(next));
        let after_ambiguity = gate.spatial_since(next).unwrap();
        let stale = unix_seconds(after_ambiguity - Duration::from_secs(1));
        assert_eq!(baseline.observe(&gate, geometry(800.0, Some(stale))), None);
        assert!(!input.accepts_spatial(&next.to_string()));

        let recovered =
            (confirmed + 1.0).max(unix_seconds(after_ambiguity + Duration::from_secs(1)));
        assert_eq!(
            baseline.observe(&gate, geometry(800.0, Some(recovered))),
            Some(next)
        );
        assert!(!input.accepts_spatial(&next.to_string()));
        assert!(gate.publish_spatial(next));
        assert!(input.accepts_spatial(&next.to_string()));
        assert!(!input.accepts_spatial(&old.to_string()));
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
    fn a_transition_rejects_late_pixels_even_at_the_same_dip_size() {
        let gate = TabGate::default();
        gate.invalidate_spatial();
        let initial = gate.display_revision();
        let start = gate.spatial_since(initial).unwrap();
        let time = |ms| unix_seconds(start + Duration::from_millis(ms));
        let mut surface = SurfaceBaseline::default();
        assert_eq!(surface.observe(&gate, geometry(None)), None);
        assert_eq!(
            surface.observe(&gate, geometry(Some(time(20)))),
            Some(initial)
        );
        assert!(gate.publish_spatial(initial));
        gate.invalidate_spatial_at(start + Duration::from_millis(100));
        let second = gate.display_revision();
        assert!(!gate.publish_spatial(initial));
        assert_eq!(surface.observe(&gate, geometry(Some(time(20)))), None);
        assert_eq!(surface.observe(&gate, geometry(None)), None);
        assert_eq!(
            surface.observe(&gate, geometry(Some(time(110)))),
            Some(second)
        );
        assert_eq!(surface.observe(&gate, geometry(Some(time(105)))), None);
        let mut restarted = SurfaceBaseline::default();
        gate.invalidate_spatial_at(start + Duration::from_millis(200));
        assert_eq!(restarted.observe(&gate, geometry(None)), None);
        assert_eq!(restarted.observe(&gate, geometry(Some(time(110)))), None);
    }

    #[test]
    fn geometry_bounds_and_browser_zoom_are_independent_of_jpeg_density() {
        let mut surface = geometry(Some(100.0));
        surface.page_scale = 0.5;
        assert!(surface.matches_image(320, 240));
        let viewport = surface.css_viewport(1.25, 1.25 * 1.25).unwrap();
        assert_eq!(
            (
                viewport.width,
                viewport.height,
                viewport.device_scale_factor
            ),
            (1024.0, 768.0, 1.5625)
        );
        for invalid in [
            Geometry {
                width: f64::NAN,
                ..surface
            },
            Geometry {
                height: f64::INFINITY,
                ..surface
            },
            Geometry {
                offset_top: -0.01,
                ..surface
            },
            Geometry {
                offset_top: 500.0,
                ..surface
            },
            Geometry {
                page_scale: 0.0,
                ..surface
            },
            Geometry {
                page_scale: f64::INFINITY,
                ..surface
            },
            Geometry {
                timestamp: Some(f64::NAN),
                ..surface
            },
        ] {
            assert!(!invalid.valid());
            assert!(!invalid.matches_image(320, 240));
        }
        let jpeg = [0xff, 0xd8, 0xff, 0xc2, 0, 8, 8, 0x01, 0xe0, 0x02, 0x80, 3];
        let mut raw = RawFrame {
            raster_sequence: 1,
            page: ProjectPage::default(),
            revision: Some(1),
            data: base64::prelude::BASE64_STANDARD.encode(jpeg),
            geometry: surface,
        };
        assert!(raw.decode(640).is_ok());
        assert_eq!(
            raw.decode(639).unwrap_err(),
            "oversized screencast JPEG dimensions"
        );
        raw.data = "oops".into();
        assert_eq!(
            raw.decode(640).unwrap_err(),
            "invalid screencast JPEG dimensions"
        );
    }

    #[test]
    fn optional_lane_has_no_zoom_or_title_work_before_first_display_and_never_waits_for_a_probe() {
        let now = Instant::now();
        let mut schedule = AuxiliarySchedule::new(now);
        let gate = Arc::new(TabGate::default());
        assert!(schedule.next(now, None, true).is_none());
        let permit = gate.try_auxiliary().unwrap();
        assert!(gate.try_auxiliary().is_none());
        let mut watch = FrameWatch::new(now);
        watch.delivered(1, now);
        assert!(matches!(
            watch.poll(1, now + FIRST_FRAME_BUDGET),
            Ok(FrameWatchAction::Wait)
        ));
        let aux = gate.clone();
        drop(gate);
        assert!(aux.try_auxiliary().is_none());
        drop(permit);
        assert!(aux.try_auxiliary().is_some());
        assert!(matches!(
            schedule.next(now + MAINTENANCE_INTERVAL, None, false),
            Some(AuxiliaryJob::Maintain)
        ));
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
