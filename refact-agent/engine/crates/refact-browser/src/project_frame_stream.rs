use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use headless_chrome::browser::transport::CommandDeadlineGuard;
use headless_chrome::protocol::cdp::{Page, types::Event};
use headless_chrome::Tab;
use serde::{Deserialize, Serialize};

use crate::screencast::{self, ScreencastBusy, ScreencastLease, ScreencastListener, ScreencastUse};
use crate::tab_gate::{GateUse, TabGate};
use crate::{RuntimeOwnership, WorldManager};

pub const MAX_JPEG_BYTES: usize = 4 * 1024 * 1024;
const MAX_BASE64_BYTES: usize = MAX_JPEG_BYTES.div_ceil(3) * 4;
const CDP_BUDGET: Duration = Duration::from_secs(1);
const METADATA_BUDGET: Duration = Duration::from_millis(200);
const POLL: Duration = Duration::from_millis(100);
const METADATA_REFRESH: Duration = Duration::from_secs(1);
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
}

pub struct StreamIdentity {
    tab: Arc<Tab>,
    epoch: u64,
    owner: Arc<RuntimeOwnership>,
    retired: Arc<AtomicBool>,
    gate: Arc<TabGate>,
    raster_sequence: Arc<AtomicU64>,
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
        self.gate.spatial_revision() == Some(revision)
    }

    pub fn publish_spatial(&self, revision: u64) -> bool {
        self.gate.publish_spatial(revision)
    }
}

#[derive(Serialize, Clone, Copy)]
pub struct Viewport {
    pub width: f64,
    pub height: f64,
    pub device_scale_factor: f64,
}

pub struct Frame {
    pub revision: u64,
    pub sharp_raster: Option<u64>,
    pub width: u32,
    pub height: u32,
    pub url: String,
    pub title: String,
    pub viewport: Viewport,
    pub jpeg: Vec<u8>,
}

impl Drop for ProjectFrameStream {
    fn drop(&mut self) {
        // No stream listener will observe document changes after this lease ends.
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
            gate,
            raster_sequence: Arc::default(),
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
        }
    }

    pub fn run(
        self,
        quality: u32,
        max_side: u32,
        check: impl Fn() -> Result<(), StreamFailure>,
        mut maintain: impl FnMut(),
        mut publish: impl FnMut(Frame) -> Result<(), StreamFailure>,
    ) -> Result<(), StreamFailure> {
        check()?;
        let identity = self.identity();
        let surface = Arc::new(Mutex::new(SurfaceBaseline::default()));
        let mut started = start(
            &self.tab,
            self.gate.clone(),
            self.raster_sequence.clone(),
            surface.clone(),
            quality,
            max_side,
        )?;
        let mut sample: Option<Metadata> = None;
        let mut last_timestamp = 0.0;
        let mut watch = FrameWatch::new(self.gate.spatial_revision(), Instant::now());
        let mut settled = SettledCapture::default();
        loop {
            check()?;
            maintain();
            match watch.poll(self.gate.spatial_revision(), Instant::now())? {
                FrameWatchAction::Wait => {}
                FrameWatchAction::Prime => {
                    drop(started);
                    check()?;
                    started = start(
                        &self.tab,
                        self.gate.clone(),
                        self.raster_sequence.clone(),
                        surface.clone(),
                        quality,
                        max_side,
                    )?;
                }
            }
            if started.overflow.load(Ordering::Acquire) {
                return Err(unavailable("screencast frame queue overflow"));
            }
            let raw = match started.frames.recv_timeout(POLL) {
                Ok(raw) => raw,
                Err(RecvTimeoutError::Timeout) => {
                    if let Some(frame) = settled
                        .take_due()
                        .and_then(|candidate| self.sharp_frame(candidate, quality, max_side))
                    {
                        check()?;
                        if identity.is_current_frame(&frame) {
                            publish(frame)?;
                        }
                    }
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(unavailable("screencast frame channel closed"));
                }
            };
            if within(CDP_BUDGET, || self.tab.ack_screencast(raw.session_id)).is_err() {
                check()?;
                return Err(unavailable("screencast frame acknowledgement failed"));
            }
            let Some(revision) = raw.revision else {
                continue;
            };
            let Some(valid_since) = self.gate.spatial_since(revision) else {
                continue;
            };
            watch.candidate(Instant::now());
            if raw.geometry.timestamp.is_some_and(|time| {
                time < raw.valid_after || time < unix_seconds(valid_since) || time < last_timestamp
            }) {
                continue;
            }
            if let Some(time) = raw.geometry.timestamp {
                last_timestamp = time;
            }
            if let Some(cached) = sample.as_mut().filter(|cached| cached.matches(&raw)) {
                if cached.sampled_at.elapsed() >= METADATA_REFRESH {
                    match Metadata::read(&self.tab, &self.world, &raw) {
                        Ok(next) => *cached = next,
                        Err(_) => cached.sampled_at = Instant::now(),
                    }
                }
            } else {
                match Metadata::read(&self.tab, &self.world, &raw) {
                    Ok(next) => sample = Some(next),
                    Err(reason) => {
                        watch.last_rejection = reason;
                        continue;
                    }
                }
            }
            let sample = sample.as_ref().expect("accepted metadata");
            if !identity.is_current_revision(revision) {
                continue;
            }
            let jpeg = base64::prelude::BASE64_STANDARD
                .decode(raw.data)
                .ok()
                .filter(|data| data.len() <= MAX_JPEG_BYTES)
                .ok_or_else(|| unavailable("invalid or oversized screencast JPEG"))?;
            let (width, height) = jpeg_dimensions(&jpeg)
                .ok_or_else(|| unavailable("invalid screencast JPEG dimensions"))?;
            // Chromium may finish encoding an old surface after its geometry changed.
            // Do not pair it with the new viewport, even if it arrived last.
            if !raw.geometry.matches_image(width, height) {
                watch.last_rejection = "screencast image geometry mismatch";
                continue;
            }
            if width.max(height) > max_side {
                return Err(unavailable("oversized screencast JPEG dimensions"));
            }
            let viewport = raw
                .geometry
                .css_viewport(sample)
                .ok_or_else(|| unavailable("invalid screencast viewport"))?;
            let frame = Frame {
                revision,
                sharp_raster: None,
                width,
                height,
                url: sample.url.clone(),
                title: sample.title.clone(),
                viewport,
                jpeg,
            };
            check()?;
            if identity.is_current_frame(&frame) {
                settled.candidate = Some(SharpCandidate {
                    arrived: Instant::now(),
                    raster_sequence: raw.raster_sequence,
                    revision,
                    width,
                    height,
                    viewport,
                    url: frame.url.clone(),
                    title: frame.title.clone(),
                    page_scale: raw.geometry.page_scale,
                    zoom: sample.zoom,
                });
                publish(frame)?;
                watch.delivered(revision);
            }
        }
    }

    fn sharp_frame(&self, candidate: SharpCandidate, quality: u32, max_side: u32) -> Option<Frame> {
        let current = || {
            self.raster_sequence.load(Ordering::Acquire) == candidate.raster_sequence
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
            if !current() || visual.scale != 1.0 || visual.zoom.unwrap_or(1.0) != 1.0 {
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
            revision: candidate.revision,
            sharp_raster: Some(candidate.raster_sequence),
            width,
            height,
            url: candidate.url,
            title: candidate.title,
            viewport,
            jpeg,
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

    fn delivered(&mut self, revision: u64) {
        self.revision = Some(revision);
        self.started = true;
        self.deadline = None;
        self.rejected_since = None;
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

#[derive(Default)]
struct SettledCapture {
    candidate: Option<SharpCandidate>,
    attempted: Option<Instant>,
}

impl SettledCapture {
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

struct RawFrame {
    raster_sequence: u64,
    frame_id: Arc<str>,
    revision: Option<u64>,
    valid_after: f64,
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
    fn observe(&mut self, gate: &TabGate, geometry: Geometry) -> Option<u64> {
        let captured_at = geometry
            .timestamp
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
            .and_then(|duration| UNIX_EPOCH.checked_add(duration));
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
    fn matches_image(&self, width: u32, height: u32) -> bool {
        let height_dip = self.height - self.offset_top;
        if self.width <= 0.0 || height_dip <= 0.0 {
            return false;
        }
        let scale = (f64::from(width) / self.width).min(f64::from(height) / height_dip);
        // Account for capture dimensions rounded in Chrome, and for integral DIP metadata.
        (self.width * scale - f64::from(width)).abs() <= 3.0
            && (height_dip * scale - f64::from(height)).abs() <= 3.0
    }

    fn css_viewport(&self, metadata: &Metadata) -> Option<Viewport> {
        let scale = metadata.zoom * self.page_scale;
        let width = self.width / scale;
        let height = (self.height - self.offset_top) / scale;
        (width.is_finite() && width > 0.0 && height.is_finite() && height > 0.0).then_some(
            Viewport {
                width,
                height,
                device_scale_factor: metadata.dpr,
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

struct Metadata {
    revision: Option<u64>,
    sampled_at: Instant,
    surface: Geometry,
    url: String,
    title: String,
    dpr: f64,
    zoom: f64,
}

const METADATA_EXPRESSION: &str = r"(() => {
    if (window !== window.top) return null;
    const root = document.compatMode === 'BackCompat' ? document.body : document.documentElement;
    const view = window.visualViewport;
    if (!view) return null;
    const dpr = devicePixelRatio;
    const view_width = view.width;
    const view_height = view.height;
    const view_scale = view.scale;
    const gutter_x = root ? innerWidth - root.clientWidth : 0;
    const gutter_y = root ? innerHeight - root.clientHeight : 0;
    const origin = performance.timeOrigin / 1000;
    if (![dpr, view_width, view_height, view_scale, gutter_x, gutter_y, origin]
        .every(Number.isFinite)) return null;
    const href = location.href;
    const title = document.title;
    if (typeof href !== 'string' || typeof title !== 'string') return null;
    return {
        url: href.length <= 8192 ? href : '',
        title: (title.length <= 512 ? title : title.slice(0, 512) + '…')
            .replace(/[\uD800-\uDFFF]/gu, '\uFFFD'),
        dpr, view_width, view_height, view_scale, gutter_x, gutter_y, origin,
    };
})()";

#[derive(Deserialize)]
struct DocumentMetadata {
    url: String,
    title: String,
    dpr: f64,
    view_width: f64,
    view_height: f64,
    view_scale: f64,
    gutter_x: f64,
    gutter_y: f64,
    origin: f64,
}

impl Metadata {
    fn read(tab: &Tab, world: &WorldManager, raw: &RawFrame) -> Result<Self, &'static str> {
        let DocumentMetadata {
            url,
            title,
            dpr,
            view_width,
            view_height,
            view_scale,
            gutter_x,
            gutter_y,
            origin,
        } = within(METADATA_BUDGET, || {
            let value =
                world.eval_project_stream_metadata(tab, &raw.frame_id, METADATA_EXPRESSION)?;
            serde_json::from_value(value).ok()
        })
        .ok_or("screencast document metadata unavailable")?;
        if !dpr.is_finite() || dpr <= 0.0 || !view_scale.is_finite() || view_scale <= 0.0 {
            return Err("invalid screencast metadata geometry");
        }
        if raw
            .geometry
            .timestamp
            .is_some_and(|timestamp| timestamp < origin)
        {
            return Err("screencast frame predates document metadata");
        }
        let metrics = within(METADATA_BUDGET, || {
            tab.call_method(Page::GetLayoutMetrics(None))
        })
        .map_err(|_| "screencast layout metadata unavailable")?;
        let zoom = metrics.css_visual_viewport.zoom.unwrap_or(1.0);
        let full_width = (view_width * view_scale + gutter_x.max(0.0)) * zoom;
        let full_height = (view_height * view_scale + gutter_y.max(0.0)) * zoom;
        if (raw.geometry.width - full_width).abs() > 2.0
            || (raw.geometry.height - raw.geometry.offset_top - full_height).abs() > 2.0
            || (view_scale - raw.geometry.page_scale).abs() > 0.01
        {
            return Err("screencast metadata geometry mismatch");
        }
        Ok(Self {
            revision: raw.revision,
            sampled_at: Instant::now(),
            surface: raw.geometry,
            url,
            title,
            dpr,
            zoom,
        })
    }

    fn matches(&self, raw: &RawFrame) -> bool {
        self.revision == raw.revision && self.surface.same_surface(&raw.geometry)
    }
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
    frames: Receiver<RawFrame>,
    overflow: Arc<AtomicBool>,
}

impl Drop for Started<'_> {
    fn drop(&mut self) {
        let _ = self.tab.remove_event_listener(&self.listener);
        let _ = within(CDP_BUDGET, || screencast::stop_screencast(self.tab));
    }
}

fn start(
    tab: &Tab,
    gate: Arc<TabGate>,
    raster_sequence: Arc<AtomicU64>,
    surface: Arc<Mutex<SurfaceBaseline>>,
    quality: u32,
    max_side: u32,
) -> Result<Started<'_>, StreamFailure> {
    let tree = within(CDP_BUDGET, || tab.call_method(Page::GetFrameTree(None)))
        .map_err(|_| unavailable("screencast frame tree unavailable"))?;
    let page_state = Mutex::new((Arc::<str>::from(tree.frame_tree.frame.id), 0.0));
    let (sender, frames) = mpsc::sync_channel(4);
    let overflow = Arc::new(AtomicBool::new(false));
    let listener = tab
        .add_event_listener(Arc::new({
            let overflow = overflow.clone();
            let raster_sequence = raster_sequence.clone();
            move |event: &Event| {
                let mut state = page_state.lock().unwrap();
                match event {
                    Event::PageFrameNavigated(event) if event.params.frame.parent_id.is_none() => {
                        *state = (
                            Arc::from(event.params.frame.id.as_str()),
                            unix_seconds(SystemTime::now()),
                        );
                        gate.invalidate_spatial();
                    }
                    Event::PageNavigatedWithinDocument(event)
                        if event.params.frame_id.as_str() == state.0.as_ref() =>
                    {
                        state.1 = unix_seconds(SystemTime::now());
                        gate.invalidate_spatial();
                    }
                    Event::PageFrameResized(_) => {
                        gate.invalidate_spatial();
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
                        let revision = surface.lock().unwrap().observe(&gate, geometry);
                        let sequence = raster_sequence.fetch_add(1, Ordering::AcqRel) + 1;
                        let data = (revision.is_some() && params.data.len() <= MAX_BASE64_BYTES)
                            .then(|| params.data.clone())
                            .unwrap_or_default();
                        let frame = RawFrame {
                            raster_sequence: sequence,
                            data,
                            frame_id: state.0.clone(),
                            revision,
                            valid_after: state.1,
                            session_id: params.session_id,
                            geometry,
                        };
                        if let Err(TrySendError::Full(_)) = sender.try_send(frame) {
                            overflow.store(true, Ordering::Release);
                        }
                    }
                    _ => {}
                }
            }
        }))
        .map_err(|_| unavailable("screencast listener failed"))?;
    let started = Started {
        tab,
        listener,
        frames,
        overflow,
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

    #[test]
    fn event_surface_maps_jpeg_pixels_to_css_without_using_jpeg_scale_as_dpr() {
        let geometry = Geometry {
            width: 400.0,
            height: 800.0,
            offset_top: 0.0,
            page_scale: 0.5,
            timestamp: Some(15.0),
        };
        let sample = Metadata {
            revision: Some(2),
            sampled_at: Instant::now(),
            surface: geometry,
            url: "about:blank".into(),
            title: "test".into(),
            dpr: 3.0,
            zoom: 1.0,
        };
        assert!(geometry.matches_image(200, 400));
        assert!(!geometry.matches_image(400, 200));
        let viewport = geometry.css_viewport(&sample).unwrap();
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
