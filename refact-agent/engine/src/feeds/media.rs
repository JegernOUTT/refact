//! Media capture for feeds: shared rolling frame samplers, event-centred clips,
//! labelled filmstrips and visual observers (periodic stills, encoded video
//! segments and pixel-change triggers).
//!
//! Frames come from `super::capture`, one still per call. One sampler per
//! (app instance, chat, capture spec) is shared by every interested registration
//! and stops as soon as the last lease is released, so overlapping subscriptions
//! never run competing capture loops for one target and no sampler outlives its
//! registrations. Video is silent and is encoded by the host `ffmpeg` binary
//! (WebM VP9/VP8 or MP4 H.264) from timestamped frames on a constant-rate
//! timeline with explicitly counted held frames. Nothing is downloaded; a
//! missing encoder is an explicit error and is reported by [`capabilities`].

use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use futures::future::BoxFuture;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{ImageEncoder, Rgb, RgbImage};
use refact_browser::screencast::FilmstripLayout;
use serde_json::{json, Map, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, watch, Notify};
use tokio_util::sync::CancellationToken;

use crate::app_state::AppState;

const MAX_FPS: f64 = 30.0;
const MIN_EVERY_S: f64 = 0.1;
const MAX_RING_FRAMES: usize = 1800;
const MAX_RING_BYTES: usize = 160 * 1024 * 1024;
const MAX_OUTPUT_BYTES: usize = 32 * 1024 * 1024;
const MAX_CANVAS_SIDE: u32 = 1920;
const MAX_SIDE: u32 = 4096;
const READY_TIMEOUT: Duration = Duration::from_secs(20);
const FAILURES_TO_END: u32 = 5;
const FAILURE_SPAN_TO_END: Duration = Duration::from_secs(2);
const RING_SLACK_S: f64 = 5.0;
const NEAREST_STILL: Duration = Duration::from_millis(250);
const GRID_SIDE: u32 = 256;
const DEFAULT_TOLERANCE: u8 = 24;
const FILMSTRIP_MAX_SIDE: u32 = 1600;
const FILMSTRIP_MAX_FRAMES: usize = 24;
const ENCODER_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const SLOT_EPSILON: Duration = Duration::from_millis(1);
const OBSERVER_QUEUE: usize = 16;

type CaptureFuture = BoxFuture<'static, Result<Value, String>>;
type CaptureFn = Arc<dyn Fn(Value) -> CaptureFuture + Send + Sync>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn secs(value: f64) -> Duration {
    Duration::from_secs_f64(value.max(0.0).min(1.0e6))
}

fn signed_s(a: Instant, b: Instant) -> f64 {
    if a >= b {
        a.duration_since(b).as_secs_f64()
    } else {
        -b.duration_since(a).as_secs_f64()
    }
}

fn round3(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn clock() -> (Instant, i64) {
    static CLOCK: OnceLock<(Instant, i64)> = OnceLock::new();
    *CLOCK.get_or_init(|| {
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as i64)
            .unwrap_or(0);
        (Instant::now(), ms)
    })
}

/// Calibrated wall-clock milliseconds for a monotonic instant.
fn epoch_ms(at: Instant) -> i64 {
    let (base, base_ms) = clock();
    if at >= base {
        base_ms + at.duration_since(base).as_millis() as i64
    } else {
        base_ms - base.duration_since(at).as_millis() as i64
    }
}

/// Monotonic instant for calibrated wall-clock milliseconds.
fn instant_at(ms: i64) -> Instant {
    let (base, base_ms) = clock();
    let delta = Duration::from_millis(ms.abs_diff(base_ms));
    if ms >= base_ms {
        base.checked_add(delta).unwrap_or(base)
    } else {
        base.checked_sub(delta).unwrap_or(base)
    }
}

/// Where frames come from. Production wraps `super::capture`; tests inject
/// synthetic frames.
#[derive(Clone)]
pub(crate) struct FrameSource {
    identity: String,
    capture: CaptureFn,
    shutdown: CancellationToken,
}

impl FrameSource {
    pub(crate) fn from_app(app: &AppState, chat_id: &str) -> Self {
        let identity = format!("app:{:p}|chat:{chat_id}", Arc::as_ptr(&app.gcx));
        let shutdown = app.gcx.shutdown.clone();
        let app = Arc::new(app.clone());
        let chat = chat_id.to_string();
        let capture: CaptureFn = Arc::new(move |spec: Value| -> CaptureFuture {
            let app = app.clone();
            let chat = chat.clone();
            Box::pin(async move { super::capture(&app, &chat, &spec).await })
        });
        Self {
            identity,
            capture,
            shutdown,
        }
    }

    #[cfg(test)]
    pub(crate) fn from_fn<F, Fut>(identity: impl Into<String>, f: F) -> Self
    where
        F: Fn(Value) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<Value, String>> + Send + 'static,
    {
        let capture: CaptureFn =
            Arc::new(move |spec: Value| -> CaptureFuture { Box::pin(f(spec)) });
        Self {
            identity: identity.into(),
            capture,
            shutdown: CancellationToken::new(),
        }
    }

    #[cfg(test)]
    fn with_shutdown(mut self, shutdown: CancellationToken) -> Self {
        self.shutdown = shutdown;
        self
    }

    fn capture(&self, spec: Value) -> CaptureFuture {
        (self.capture)(spec)
    }
}

/// Decodes `{m_type, m_content}` returned by `super::capture`.
fn decode_capture(value: &Value) -> Result<(String, Vec<u8>), String> {
    let mime = value
        .get("m_type")
        .and_then(Value::as_str)
        .ok_or("capture result has no m_type")?;
    if !mime.starts_with("image/") {
        return Err(format!("capture returned {mime}, expected an image"));
    }
    let mut content = value
        .get("m_content")
        .and_then(Value::as_str)
        .ok_or("capture result has no m_content")?;
    if content.starts_with("data:") {
        if let Some(index) = content.find(";base64,") {
            content = &content[index + 8..];
        }
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(content.trim())
        .map_err(|error| format!("capture image is not valid base64: {error}"))?;
    if bytes.is_empty() {
        return Err("capture returned an empty image".to_string());
    }
    Ok((mime.to_string(), bytes))
}

fn digest(bytes: &[u8]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

/// Key-order independent JSON text, used for sampler sharing keys.
fn canonical(value: &Value) -> String {
    fn walk(value: &Value, out: &mut String) {
        match value {
            Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                out.push('{');
                for (index, key) in keys.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    out.push_str(&Value::String((*key).clone()).to_string());
                    out.push(':');
                    if let Some(inner) = map.get(key.as_str()) {
                        walk(inner, out);
                    }
                }
                out.push('}');
            }
            Value::Array(items) => {
                out.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    walk(item, out);
                }
                out.push(']');
            }
            other => out.push_str(&other.to_string()),
        }
    }
    let mut out = String::new();
    walk(value, &mut out);
    out
}

// ---------------------------------------------------------------------------
// Descriptors and option validation
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
struct Target {
    follow: String,
    domain: String,
    target: Value,
}

impl Target {
    fn parse(spec: &Value, kind: &str) -> Result<Self, String> {
        let object = spec
            .as_object()
            .ok_or_else(|| format!("{kind} descriptor must be an object"))?;
        let domain = object
            .get("domain")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{kind} descriptor needs a domain"))?;
        if domain != "browser" && domain != "desktop" {
            return Err(format!(
                "{kind} needs a browser or desktop target, not domain '{domain}'"
            ));
        }
        let target = match object.get("target") {
            None | Some(Value::Null) => json!({}),
            Some(Value::Object(map)) => Value::Object(map.clone()),
            Some(_) => return Err(format!("{kind} descriptor target must be an object")),
        };
        Ok(Self {
            domain: domain.to_string(),
            follow: spec
                .get("follow")
                .and_then(Value::as_str)
                .unwrap_or("target")
                .to_owned(),
            target,
        })
    }
}

impl Target {
    /// Frames for rolling history, video and pixel watches. Browser frames are
    /// requested as JPEG (q85): they are re-encoded or only compared, and PNG
    /// would multiply capture time and ring memory. Other domains keep their
    /// default capture format.
    fn media_capture_spec(&self, width: Option<u32>) -> Value {
        if self.domain == "browser" {
            self.capture_spec(width, Some(85), Some("jpeg"))
        } else {
            self.capture_spec(width, None, None)
        }
    }

    /// One still image of this target, as accepted by `super::capture`. A
    /// browser `follow=active` capture takes the runtime's active tab every
    /// time, so the tab id its binding pinned is left out: stale after the
    /// first switch, it would split one active feed into samplers per initial
    /// tab. The pinned runtime and epoch still apply.
    fn capture_spec(&self, width: Option<u32>, quality: Option<u8>, format: Option<&str>) -> Value {
        let mut target = self.target.clone();
        if self.domain == "browser" && self.follow == "active" {
            if let Some(target) = target.as_object_mut() {
                target.remove("tab_id");
            }
        }
        let mut options = Map::new();
        if let Some(width) = width {
            options.insert("width".to_string(), json!(width));
        }
        if let Some(quality) = quality {
            options.insert("quality".to_string(), json!(quality));
        }
        if let Some(format) = format {
            options.insert("format".to_string(), json!(format));
        }
        json!({
            "domain": self.domain,
            "follow": self.follow,
            "target": target,
            "kind": "image",
            "options": Value::Object(options),
        })
    }
}

struct Opts<'a> {
    kind: &'a str,
    map: Option<&'a Map<String, Value>>,
}

impl<'a> Opts<'a> {
    fn new(spec: &'a Value, kind: &'a str, allowed: &[&str]) -> Result<Self, String> {
        let map = match spec.get("options") {
            None | Some(Value::Null) => None,
            Some(Value::Object(map)) => Some(map),
            Some(_) => return Err(format!("{kind} options must be an object")),
        };
        if let Some(map) = map {
            for (key, value) in map {
                if !value.is_null() && !allowed.contains(&key.as_str()) {
                    return Err(format!(
                        "{kind} does not support option '{key}' (supported: {})",
                        allowed.join(", ")
                    ));
                }
            }
        }
        Ok(Self {
            kind,
            map,
        })
    }

    fn get(&self, key: &str) -> Option<&'a Value> {
        self.map
            .and_then(|map| map.get(key))
            .filter(|value| !value.is_null())
    }

    fn number(&self, key: &str) -> Result<Option<f64>, String> {
        match self.get(key) {
            None => Ok(None),
            Some(value) => value
                .as_f64()
                .filter(|number| number.is_finite())
                .map(Some)
                .ok_or_else(|| format!("{} option '{key}' must be a number", self.kind)),
        }
    }

    fn positive(&self, key: &str, default: f64) -> Result<f64, String> {
        let value = self.number(key)?.unwrap_or(default);
        if value > 0.0 {
            Ok(value)
        } else {
            Err(format!("{} option '{key}' must be positive", self.kind))
        }
    }

    fn non_negative(&self, key: &str, default: f64) -> Result<f64, String> {
        let value = self.number(key)?.unwrap_or(default);
        if value >= 0.0 {
            Ok(value)
        } else {
            Err(format!("{} option '{key}' must not be negative", self.kind))
        }
    }

    fn integer(&self, key: &str, min: f64, max: f64) -> Result<Option<u32>, String> {
        match self.number(key)? {
            None => Ok(None),
            Some(value) if value.fract() == 0.0 && value >= min && value <= max => {
                Ok(Some(value as u32))
            }
            Some(_) => Err(format!(
                "{} option '{key}' must be an integer between {min} and {max}",
                self.kind
            )),
        }
    }

    fn text(&self, key: &str) -> Result<Option<String>, String> {
        match self.get(key) {
            None => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.clone())),
            Some(_) => Err(format!("{} option '{key}' must be a string", self.kind)),
        }
    }

    fn flag(&self, key: &str) -> Result<Option<bool>, String> {
        match self.get(key) {
            None => Ok(None),
            Some(Value::Bool(flag)) => Ok(Some(*flag)),
            Some(_) => Err(format!(
                "{} option '{key}' must be true or false",
                self.kind
            )),
        }
    }

    fn fps(&self, default: f64) -> Result<f64, String> {
        let fps = self.positive("fps", default)?;
        if fps > MAX_FPS {
            return Err(format!(
                "{} option 'fps' must not exceed {MAX_FPS}",
                self.kind
            ));
        }
        Ok(fps)
    }

    fn width(&self) -> Result<Option<u32>, String> {
        self.integer("width", 16.0, f64::from(MAX_SIDE))
    }

    fn quality(&self) -> Result<Option<u8>, String> {
        Ok(self
            .integer("quality", 1.0, 100.0)?
            .map(|quality| quality as u8))
    }
}

fn top_level_flag(spec: &Value, key: &str) -> Result<Option<bool>, String> {
    match spec.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(flag)) => Ok(Some(*flag)),
        Some(_) => Err(format!("'{key}' must be true or false")),
    }
}

fn top_level_seconds(spec: &Value, key: &str) -> Result<f64, String> {
    match spec.get(key) {
        None | Some(Value::Null) => Ok(0.0),
        Some(value) => match value.as_f64() {
            Some(seconds) if seconds.is_finite() && seconds >= 0.0 => Ok(seconds),
            _ => Err(format!("'{key}' must be a non-negative number of seconds")),
        },
    }
}

fn check_ring_budget(kind: &str, span_s: f64, fps: f64) -> Result<(), String> {
    let frames = span_s * fps;
    if frames > MAX_RING_FRAMES as f64 {
        return Err(format!(
            "{kind} would keep {frames:.0} frames ({span_s:.1}s at {fps} fps), above the limit of {MAX_RING_FRAMES}; lower fps or the time window"
        ));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VideoFormat {
    Auto,
    Webm,
    Mp4,
}

fn video_format(opts: &Opts) -> Result<VideoFormat, String> {
    match opts.text("format")?.as_deref() {
        None => Ok(VideoFormat::Auto),
        Some("webm") => Ok(VideoFormat::Webm),
        Some("mp4") => Ok(VideoFormat::Mp4),
        Some(other) => Err(format!(
            "{} option 'format' must be webm or mp4, not {other}",
            opts.kind
        )),
    }
}

fn still_format(opts: &Opts) -> Result<Option<String>, String> {
    match opts.text("format")?.as_deref() {
        None => Ok(None),
        Some(format @ ("jpeg" | "png")) => Ok(Some(format.to_string())),
        Some(other) => Err(format!(
            "{} option 'format' must be jpeg or png, not {other}",
            opts.kind
        )),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StillFormat {
    Jpeg,
    Png,
}

/// What a registration asks of a sampler.
struct Demand {
    cap: Value,
    interval: Duration,
    retain: Duration,
}

#[derive(Clone, Debug)]
struct StillPlan {
    target: Target,
    width: Option<u32>,
    quality: Option<u8>,
    format: Option<String>,
}

impl StillPlan {
    fn capture_spec(&self) -> Value {
        self.target
            .capture_spec(self.width, self.quality, self.format.as_deref())
    }
}

#[derive(Clone, Debug)]
struct ClipPlan {
    target: Target,
    before: f64,
    after: f64,
    fps: f64,
    width: Option<u32>,
    format: VideoFormat,
    max_delay: f64,
}

impl ClipPlan {
    fn demand(&self) -> Demand {
        Demand {
            cap: self.target.media_capture_spec(self.width),
            interval: secs(1.0 / self.fps),
            retain: secs(self.before + self.after + self.max_delay + RING_SLACK_S),
        }
    }
}

#[derive(Clone, Debug)]
struct FilmstripPlan {
    target: Target,
    before: f64,
    after: f64,
    frames: usize,
    fps: f64,
    max_side: u32,
    format: StillFormat,
    quality: u8,
    max_delay: f64,
}

impl FilmstripPlan {
    fn demand(&self) -> Demand {
        Demand {
            cap: self.target.media_capture_spec(None),
            interval: secs(1.0 / self.fps),
            retain: secs(self.before + self.after + self.max_delay + RING_SLACK_S),
        }
    }
}

/// Media attachments requested by a subscription's `include`.
#[derive(Clone, Debug)]
enum MediaInclude {
    Still(StillPlan),
    Clip(ClipPlan),
    Filmstrip(FilmstripPlan),
}

impl MediaInclude {
    /// `Ok(None)` for include kinds that are not media (text, values, ...).
    fn parse(spec: &Value) -> Result<Option<Self>, String> {
        let kind = spec.get("kind").and_then(Value::as_str).unwrap_or("");
        match kind {
            "image" => Self::parse_still(spec).map(Some),
            "clip" => Self::parse_clip(spec).map(Some),
            "filmstrip" => Self::parse_filmstrip(spec).map(Some),
            "video" | "pixels_changed" => Err(format!(
                "{kind}(...) is a source; in include use clip(...) or filmstrip(...)"
            )),
            _ => Ok(None),
        }
    }

    fn parse_still(spec: &Value) -> Result<Self, String> {
        let every = spec.get("options").and_then(|options| options.get("every"));
        if every.map_or(false, |every| !every.is_null()) {
            return Err(
                "image(every=...) is a source; in include use image() without every".to_string(),
            );
        }
        let target = Target::parse(spec, "image")?;
        let opts = Opts::new(spec, "image", &["width", "quality", "format"])?;
        Ok(Self::Still(StillPlan {
            target,
            width: opts.width()?,
            quality: opts.quality()?,
            format: still_format(&opts)?,
        }))
    }

    fn parse_clip(spec: &Value) -> Result<Self, String> {
        let target = Target::parse(spec, "clip")?;
        let opts = Opts::new(spec, "clip", &["before", "after", "fps", "width", "format"])?;
        let before = opts.non_negative("before", 3.0)?;
        let after = opts.non_negative("after", 2.0)?;
        if before + after <= 0.0 {
            return Err("clip needs a nonzero span: before + after must be positive".to_string());
        }
        let fps = opts.fps(6.0)?;
        let max_delay = top_level_seconds(spec, "max_delay_s")?;
        check_ring_budget("clip", before + after + max_delay + RING_SLACK_S, fps)?;
        Ok(Self::Clip(ClipPlan {
            target,
            before,
            after,
            fps,
            width: opts.width()?,
            format: video_format(&opts)?,
            max_delay,
        }))
    }

    fn parse_filmstrip(spec: &Value) -> Result<Self, String> {
        let target = Target::parse(spec, "filmstrip")?;
        let allowed = [
            "before", "after", "frames", "fps", "width", "format", "quality",
        ];
        let opts = Opts::new(spec, "filmstrip", &allowed)?;
        let before = opts.non_negative("before", 2.0)?;
        let after = opts.non_negative("after", 2.0)?;
        if before + after <= 0.0 {
            return Err(
                "filmstrip needs a nonzero span: before + after must be positive".to_string(),
            );
        }
        let frames = opts
            .integer("frames", 1.0, FILMSTRIP_MAX_FRAMES as f64)?
            .unwrap_or(6) as usize;
        let default_fps = (frames as f64 * 2.0 / (before + after)).clamp(1.0, 10.0);
        let fps = opts.fps(default_fps)?;
        let max_delay = top_level_seconds(spec, "max_delay_s")?;
        check_ring_budget("filmstrip", before + after + max_delay + RING_SLACK_S, fps)?;
        let format = match still_format(&opts)?.as_deref() {
            Some("png") => StillFormat::Png,
            _ => StillFormat::Jpeg,
        };
        Ok(Self::Filmstrip(FilmstripPlan {
            target,
            before,
            after,
            frames,
            fps,
            max_side: opts.width()?.unwrap_or(FILMSTRIP_MAX_SIDE),
            format,
            quality: opts.quality()?.unwrap_or(85),
            max_delay,
        }))
    }

    /// Rolling history needed before the trigger, kept only when requested,
    /// with the key a plain `image()` still of the same target and width uses
    /// to reuse those frames.
    fn ring_demand(&self) -> Option<(Demand, f64, String)> {
        match self {
            Self::Clip(plan) if plan.before > 0.0 => {
                let loose = canonical(&plan.target.capture_spec(plan.width, None, None));
                Some((plan.demand(), plan.before, loose))
            }
            Self::Filmstrip(plan) if plan.before > 0.0 => {
                let loose = canonical(&plan.target.capture_spec(None, None, None));
                Some((plan.demand(), plan.before, loose))
            }
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
struct StillsPlan {
    target: Target,
    every: f64,
    width: Option<u32>,
    quality: Option<u8>,
    format: Option<String>,
    initial: bool,
}

#[derive(Clone, Debug)]
struct PixelsPlan {
    target: Target,
    ratio: f64,
    fps: f64,
    tolerance: u8,
    width: Option<u32>,
    initial: bool,
}

#[derive(Clone, Debug)]
struct VideoPlan {
    target: Target,
    segment: f64,
    fps: f64,
    width: Option<u32>,
    format: VideoFormat,
}

/// Visual sources: `image(every=...)`, `pixels_changed(...)` and `video(segment=...)`.
#[derive(Clone, Debug)]
enum ObservePlan {
    Stills(StillsPlan),
    Pixels(PixelsPlan),
    Video(VideoPlan),
}

fn initial_flag(spec: &Value, opts: &Opts) -> Result<bool, String> {
    Ok(top_level_flag(spec, "initial")?
        .or(opts.flag("initial")?)
        .unwrap_or(false))
}

impl ObservePlan {
    fn parse(spec: &Value) -> Result<Self, String> {
        let kind = spec.get("kind").and_then(Value::as_str).unwrap_or("");
        match kind {
            "image" => Self::parse_stills(spec),
            "pixels_changed" => Self::parse_pixels(spec),
            "video" => Self::parse_video(spec),
            other => Err(format!(
                "media observe handles image(every=...), pixels_changed(...) and video(...), not '{other}'"
            )),
        }
    }

    fn parse_stills(spec: &Value) -> Result<Self, String> {
        let target = Target::parse(spec, "image")?;
        let allowed = ["every", "width", "quality", "format", "initial"];
        let opts = Opts::new(spec, "image", &allowed)?;
        let every = opts
            .number("every")?
            .ok_or("an image source needs every=<seconds>; capture() takes a single still")?;
        if every < MIN_EVERY_S {
            return Err(format!(
                "image option 'every' must be at least {MIN_EVERY_S}s"
            ));
        }
        Ok(Self::Stills(StillsPlan {
            target,
            every,
            width: opts.width()?,
            quality: opts.quality()?,
            format: still_format(&opts)?,
            initial: initial_flag(spec, &opts)?,
        }))
    }

    fn parse_pixels(spec: &Value) -> Result<Self, String> {
        let target = Target::parse(spec, "pixels_changed")?;
        let allowed = ["ratio", "fps", "tolerance", "width", "initial"];
        let opts = Opts::new(spec, "pixels_changed", &allowed)?;
        let ratio = opts.positive("ratio", 0.02)?;
        if ratio > 1.0 {
            return Err("pixels_changed option 'ratio' must be in (0, 1]".to_string());
        }
        let tolerance = opts
            .integer("tolerance", 0.0, 254.0)?
            .map(|tolerance| tolerance as u8)
            .unwrap_or(DEFAULT_TOLERANCE);
        Ok(Self::Pixels(PixelsPlan {
            target,
            ratio,
            fps: opts.fps(2.0)?,
            tolerance,
            width: opts.width()?,
            initial: initial_flag(spec, &opts)?,
        }))
    }

    fn parse_video(spec: &Value) -> Result<Self, String> {
        let target = Target::parse(spec, "video")?;
        let opts = Opts::new(spec, "video", &["segment", "fps", "width", "format"])?;
        let segment = opts.positive("segment", 10.0)?;
        let fps = opts.fps(6.0)?;
        check_ring_budget("video", 2.0 * segment + RING_SLACK_S, fps)?;
        Ok(Self::Video(VideoPlan {
            target,
            segment,
            fps,
            width: opts.width()?,
            format: video_format(&opts)?,
        }))
    }

    fn demand(&self) -> Demand {
        match self {
            Self::Stills(plan) => Demand {
                cap: plan
                    .target
                    .capture_spec(plan.width, plan.quality, plan.format.as_deref()),
                interval: secs(plan.every),
                retain: Duration::ZERO,
            },
            Self::Pixels(plan) => Demand {
                cap: plan.target.media_capture_spec(plan.width),
                interval: secs(1.0 / plan.fps),
                retain: Duration::ZERO,
            },
            Self::Video(plan) => Demand {
                cap: plan.target.media_capture_spec(plan.width),
                interval: secs(1.0 / plan.fps),
                retain: secs(2.0 * plan.segment + RING_SLACK_S),
            },
        }
    }
}

// ---------------------------------------------------------------------------
// Shared samplers
// ---------------------------------------------------------------------------

/// One captured still. Identical consecutive captures share their bytes.
#[derive(Clone)]
struct Frame {
    seq: u64,
    at: Instant,
    mime: Arc<str>,
    bytes: Arc<Vec<u8>>,
    digest: u64,
    repeat: bool,
}

struct RingState {
    frames: VecDeque<Frame>,
    bytes: usize,
    seq: u64,
    leases: HashMap<u64, (Duration, Duration)>,
    next_lease: u64,
    ended: Option<String>,
    failures: u64,
    last_error: Option<String>,
    dropped: u64,
}

impl RingState {
    fn new() -> Self {
        Self {
            frames: VecDeque::new(),
            bytes: 0,
            seq: 0,
            leases: HashMap::new(),
            next_lease: 0,
            ended: None,
            failures: 0,
            last_error: None,
            dropped: 0,
        }
    }

    /// Fastest requested interval and longest requested retention.
    fn demand(&self) -> Option<(Duration, Duration)> {
        let interval = self.leases.values().map(|(interval, _)| *interval).min()?;
        let retain = self
            .leases
            .values()
            .map(|(_, retain)| *retain)
            .max()
            .unwrap_or(Duration::ZERO);
        Some((interval, retain))
    }

    fn push(&mut self, at: Instant, mime: &str, bytes: Vec<u8>) -> u64 {
        let digest = digest(&bytes);
        let shared = self
            .frames
            .back()
            .filter(|previous| {
                previous.digest == digest && previous.bytes.as_slice() == bytes.as_slice()
            })
            .map(|previous| (previous.bytes.clone(), previous.mime.clone()));
        let (bytes, mime, repeat) = match shared {
            Some((bytes, mime)) => (bytes, mime, true),
            None => {
                self.bytes += bytes.len();
                (Arc::new(bytes), Arc::<str>::from(mime), false)
            }
        };
        self.seq += 1;
        self.frames.push_back(Frame {
            seq: self.seq,
            at,
            mime,
            bytes,
            digest,
            repeat,
        });
        self.seq
    }

    /// Drops frames older than `retain` and enforces count/byte caps; the latest
    /// frame is always kept.
    fn trim(&mut self, now: Instant, retain: Duration) {
        while self.frames.len() > 1 {
            let expired = now.saturating_duration_since(self.frames[0].at) > retain;
            let over = self.frames.len() > MAX_RING_FRAMES || self.bytes > MAX_RING_BYTES;
            if !expired && !over {
                break;
            }
            let Some(removed) = self.frames.pop_front() else {
                break;
            };
            let still_shared = self
                .frames
                .front()
                .map_or(false, |next| Arc::ptr_eq(&next.bytes, &removed.bytes));
            if !still_shared {
                self.bytes = self.bytes.saturating_sub(removed.bytes.len());
            }
            if !expired {
                self.dropped += 1;
            }
        }
    }
}

/// A capture loop shared by every lease on the same (identity, capture spec).
struct Sampler {
    key: String,
    cap: Value,
    state: Mutex<RingState>,
    /// The capture task; aborted when the last lease is released. The task
    /// holds the sampler, never the other way round, so dropping the handle or
    /// aborting it cannot leave a cycle behind.
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    tick: watch::Sender<u64>,
    wake: Notify,
    stop: CancellationToken,
}

/// Frames and health of a sampler at one moment.
struct RingView {
    frames: Vec<Frame>,
    last_error: Option<String>,
}

impl Sampler {
    fn new(key: String, cap: Value) -> Self {
        let (tick, _) = watch::channel(0u64);
        Self {
            key,
            cap,
            state: Mutex::new(RingState::new()),
            task: Mutex::new(None),
            tick,
            wake: Notify::new(),
            stop: CancellationToken::new(),
        }
    }

    /// `None` once the sampler is ending; the caller then starts a new one.
    fn add_lease(&self, interval: Duration, retain: Duration) -> Option<u64> {
        let mut state = lock(&self.state);
        if state.ended.is_some() || self.stop.is_cancelled() {
            return None;
        }
        let faster = state
            .demand()
            .map_or(true, |(current, _)| interval < current);
        state.next_lease += 1;
        let id = state.next_lease;
        state.leases.insert(id, (interval, retain));
        drop(state);
        if faster {
            self.wake.notify_one();
        }
        Some(id)
    }

    /// Drops one lease; the last one ends the sampler at once: the capture task
    /// is aborted (cancelling an in-flight capture), waiters are woken with an
    /// end reason and the shared entry is forgotten.
    fn release(&self, id: u64) {
        let task = {
            let mut state = lock(&self.state);
            state.leases.remove(&id);
            if !state.leases.is_empty() {
                return;
            }
            if state.ended.is_none() {
                state.ended = Some("released".to_string());
            }
            // Cancelled under the state lock so a concurrent add_lease either
            // joins before this point or sees the sampler as ending.
            self.stop.cancel();
            lock(&self.task).take()
        };
        if let Some(task) = task {
            task.abort();
        }
        self.tick.send_modify(|_| {});
        self.forget();
    }

    fn demand(&self) -> Option<(Duration, Duration)> {
        lock(&self.state).demand()
    }

    fn push(&self, at: Instant, mime: &str, bytes: Vec<u8>) {
        let seq = {
            let mut state = lock(&self.state);
            let seq = state.push(at, mime, bytes);
            let retain = state
                .demand()
                .map(|(_, retain)| retain)
                .unwrap_or(Duration::ZERO);
            state.trim(Instant::now(), retain);
            seq
        };
        self.tick.send_replace(seq);
    }

    fn fail(&self, error: &str) {
        {
            let mut state = lock(&self.state);
            state.failures += 1;
            state.last_error = Some(error.to_string());
        }
        self.tick.send_modify(|_| {});
    }

    /// Called by the capture task itself when capture stops on its own
    /// (repeated failures, engine shutdown).
    fn end(&self, reason: String) {
        {
            let mut state = lock(&self.state);
            if state.ended.is_none() {
                state.ended = Some(reason);
            }
            self.stop.cancel();
            drop(lock(&self.task).take());
        }
        self.tick.send_modify(|_| {});
        self.forget();
    }

    fn forget(&self) {
        let mut hub = lock(hub());
        let current = hub.get(&self.key).map_or(false, |weak| {
            std::ptr::eq(weak.as_ptr(), self as *const Sampler)
        });
        if current {
            hub.remove(&self.key);
        }
    }

    fn latest(&self) -> (Option<Frame>, Option<String>) {
        let state = lock(&self.state);
        (state.frames.back().cloned(), state.ended.clone())
    }

    fn view(&self) -> RingView {
        let state = lock(&self.state);
        RingView {
            frames: state.frames.iter().cloned().collect(),
            last_error: state.last_error.clone(),
        }
    }
}

fn hub() -> &'static Mutex<HashMap<String, Weak<Sampler>>> {
    static HUB: OnceLock<Mutex<HashMap<String, Weak<Sampler>>>> = OnceLock::new();
    HUB.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Interest in a shared sampler. The sampler stops when its last lease drops.
struct Lease {
    sampler: Arc<Sampler>,
    id: u64,
}

impl Lease {
    fn acquire(source: &FrameSource, demand: &Demand) -> Lease {
        let key = format!("{}|{}", source.identity, canonical(&demand.cap));
        let mut hub = lock(hub());
        hub.retain(|_, weak| weak.strong_count() > 0);
        if let Some(existing) = hub.get(&key).and_then(Weak::upgrade) {
            if let Some(id) = existing.add_lease(demand.interval, demand.retain) {
                return Lease {
                    sampler: existing,
                    id,
                };
            }
        }
        let sampler = Arc::new(Sampler::new(key.clone(), demand.cap.clone()));
        let id = sampler
            .add_lease(demand.interval, demand.retain)
            .unwrap_or_default();
        hub.insert(key, Arc::downgrade(&sampler));
        drop(hub);
        let task = tokio::spawn(run_sampler(sampler.clone(), source.clone()));
        *lock(&sampler.task) = Some(task);
        Lease {
            sampler,
            id,
        }
    }

    fn subscribe(&self) -> watch::Receiver<u64> {
        self.sampler.tick.subscribe()
    }

    /// Waits for the first frame; fails on the first capture error, on source end,
    /// on timeout or when `cancel` fires.
    async fn ready(&self, timeout: Duration, cancel: &CancellationToken) -> Result<Frame, String> {
        let mut changes = self.subscribe();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            {
                let state = lock(&self.sampler.state);
                if let Some(frame) = state.frames.back() {
                    return Ok(frame.clone());
                }
                if let Some(reason) = &state.ended {
                    return Err(format!("capture source ended: {reason}"));
                }
                if let Some(error) = &state.last_error {
                    return Err(format!("capture failed: {error}"));
                }
            }
            tokio::select! {
                changed = tokio::time::timeout_at(deadline, changes.changed()) => match changed {
                    Ok(Ok(())) => {}
                    Ok(Err(_)) => return Err("capture source closed".to_string()),
                    Err(_) => {
                        return Err(format!(
                            "no frame was captured within {}s",
                            timeout.as_secs()
                        ))
                    }
                },
                _ = cancel.cancelled() => {
                    return Err("registration was cancelled during capture warm-up".to_string())
                }
            }
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.sampler.release(self.id);
    }
}

async fn run_sampler(sampler: Arc<Sampler>, source: FrameSource) {
    let mut consecutive: u32 = 0;
    let mut failing_since: Option<Instant> = None;
    let reason = loop {
        if sampler.stop.is_cancelled() {
            break "released".to_string();
        }
        if source.shutdown.is_cancelled() {
            break "engine shutdown".to_string();
        }
        let Some((interval, _)) = sampler.demand() else {
            break "released".to_string();
        };
        let started = Instant::now();
        let captured = tokio::select! {
            result = source.capture(sampler.cap.clone()) => result,
            _ = sampler.stop.cancelled() => break "released".to_string(),
            _ = source.shutdown.cancelled() => break "engine shutdown".to_string(),
        };
        let done = Instant::now();
        match captured.and_then(|value| decode_capture(&value)) {
            Ok((mime, bytes)) => {
                consecutive = 0;
                failing_since = None;
                let at = started + done.duration_since(started) / 2;
                sampler.push(at, &mime, bytes);
            }
            Err(error) => {
                if error == super::browser::DOCUMENT_ENDED {
                    break error;
                }
                consecutive += 1;
                let since = *failing_since.get_or_insert(done);
                sampler.fail(&error);
                if consecutive >= FAILURES_TO_END
                    && done.duration_since(since) >= FAILURE_SPAN_TO_END
                {
                    break format!(
                        "{consecutive} consecutive captures failed; last error: {error}"
                    );
                }
            }
        }
        let next = started + interval;
        if next > Instant::now() {
            tokio::select! {
                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(next)) => {}
                _ = sampler.wake.notified() => {}
                _ = sampler.stop.cancelled() => break "released".to_string(),
                _ = source.shutdown.cancelled() => break "engine shutdown".to_string(),
            }
        } else {
            tokio::task::yield_now().await;
        }
    };
    sampler.end(reason);
}

// ---------------------------------------------------------------------------
// Timelines
// ---------------------------------------------------------------------------

/// Frames that describe one time window, as indexes into a time-sorted list.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Coverage {
    first: usize,
    last: usize,
    start: Instant,
    end: Instant,
}

/// A frame captured at or shortly before `win_start` stands for the state at
/// `win_start`; history never reaches before the earliest retained frame.
/// `complete_end` says capture continued through `win_end`; otherwise the
/// timeline ends one interval after the last frame.
fn cover(
    times: &[Instant],
    win_start: Instant,
    win_end: Instant,
    interval: Duration,
    complete_end: bool,
) -> Option<Coverage> {
    let stale = (interval * 2).max(Duration::from_secs(1));
    let last = times.iter().rposition(|at| *at <= win_end)?;
    let (first, start) = match times.iter().rposition(|at| *at <= win_start) {
        Some(index) if win_start.duration_since(times[index]) <= stale => (index, win_start),
        _ => {
            let index = times
                .iter()
                .position(|at| *at > win_start && *at <= win_end)?;
            (index, times[index])
        }
    };
    if first > last {
        return None;
    }
    let last_at = times[last];
    let mut end = if complete_end && win_end.duration_since(last_at) <= stale {
        win_end
    } else {
        (last_at + interval).min(win_end)
    };
    if end <= start {
        end = start + interval;
    }
    Some(Coverage {
        first,
        last,
        start,
        end,
    })
}

/// Constant-rate output timeline: each slot shows the latest frame captured at
/// or before the slot time, so repeated slots are explicitly held frames.
fn plan_slots(times: &[Instant], start: Instant, end: Instant, fps: f64) -> Vec<usize> {
    let span = end.saturating_duration_since(start).as_secs_f64();
    let count = ((span * fps).round() as usize).max(1);
    let mut slots = Vec::with_capacity(count);
    let mut index = 0usize;
    for slot in 0..count {
        let at = start + secs(slot as f64 / fps);
        while index + 1 < times.len() && times[index + 1] <= at + SLOT_EPSILON {
            index += 1;
        }
        slots.push(index);
    }
    slots
}

fn held_slots(slots: &[usize]) -> usize {
    slots.windows(2).filter(|pair| pair[0] == pair[1]).count()
}

fn distinct_slots(slots: &[usize]) -> usize {
    if slots.is_empty() {
        0
    } else {
        slots.windows(2).filter(|pair| pair[0] != pair[1]).count() + 1
    }
}

/// Evenly spread picks over [start, end]; each pick is the frame showing that moment.
fn pick_frames(times: &[Instant], start: Instant, end: Instant, count: usize) -> Vec<usize> {
    let mut picks: Vec<usize> = Vec::new();
    if times.is_empty() || count == 0 {
        return picks;
    }
    let span = end.saturating_duration_since(start).as_secs_f64();
    for slot in 0..count {
        let fraction = if count == 1 {
            0.5
        } else {
            slot as f64 / (count - 1) as f64
        };
        let at = start + secs(span * fraction);
        let index = times
            .iter()
            .rposition(|time| *time <= at + SLOT_EPSILON)
            .unwrap_or(0);
        if picks.last() != Some(&index) {
            picks.push(index);
        }
    }
    picks
}

fn gap(a: Instant, b: Instant) -> Duration {
    if a >= b {
        a.duration_since(b)
    } else {
        b.duration_since(a)
    }
}

/// Makes sure the frame showing the trigger moment is one of the picks.
fn include_trigger(picks: &mut Vec<usize>, trigger: usize, times: &[Instant]) {
    if picks.contains(&trigger) {
        return;
    }
    let at = times[trigger];
    let mut closest: Option<(usize, Duration)> = None;
    for (slot, index) in picks.iter().enumerate() {
        let distance = gap(times[*index], at);
        if closest.map_or(true, |(_, best)| distance < best) {
            closest = Some((slot, distance));
        }
    }
    match closest {
        Some((slot, _)) => picks[slot] = trigger,
        None => picks.push(trigger),
    }
    picks.sort_unstable();
    picks.dedup();
}

// ---------------------------------------------------------------------------
// Pixels
// ---------------------------------------------------------------------------

/// Even output size: the first frame's geometry, scaled to `requested` width or
/// down to `MAX_CANVAS_SIDE`, never above `MAX_SIDE` on either side.
fn canvas_size(width: u32, height: u32, requested: Option<u32>) -> (u32, u32) {
    let w = f64::from(width.max(1));
    let h = f64::from(height.max(1));
    let mut scale = match requested {
        Some(target) => f64::from(target) / w,
        None => (f64::from(MAX_CANVAS_SIDE) / w.max(h)).min(1.0),
    };
    if w.max(h) * scale > f64::from(MAX_SIDE) {
        scale = f64::from(MAX_SIDE) / w.max(h);
    }
    let even = |value: f64| -> u32 {
        let value = (value.round() as u32).max(2);
        value - value % 2
    };
    (even(w * scale), even(h * scale))
}

fn decode_rgb(bytes: &[u8]) -> Result<RgbImage, String> {
    image::load_from_memory(bytes)
        .map(|image| image.to_rgb8())
        .map_err(|error| format!("cannot decode captured frame: {error}"))
}

/// Scales `image` to fit `width` x `height`, centred on black. The flag reports
/// whether padding was needed (different geometry).
fn fit_rgb(image: RgbImage, width: u32, height: u32) -> (RgbImage, bool) {
    let (source_w, source_h) = image.dimensions();
    if (source_w, source_h) == (width, height) {
        return (image, false);
    }
    let scale_w = f64::from(width) / f64::from(source_w.max(1));
    let scale_h = f64::from(height) / f64::from(source_h.max(1));
    let scale = scale_w.min(scale_h);
    let fit_w = ((f64::from(source_w) * scale).round() as u32).clamp(1, width);
    let fit_h = ((f64::from(source_h) * scale).round() as u32).clamp(1, height);
    let resized = if (fit_w, fit_h) == (source_w, source_h) {
        image
    } else {
        image::imageops::resize(&image, fit_w, fit_h, FilterType::Triangle)
    };
    if (fit_w, fit_h) == (width, height) {
        return (resized, false);
    }
    let mut canvas = RgbImage::from_pixel(width, height, Rgb([0, 0, 0]));
    let x = i64::from((width - fit_w) / 2);
    let y = i64::from((height - fit_h) / 2);
    image::imageops::replace(&mut canvas, &resized, x, y);
    (canvas, true)
}

/// A frame normalised to a bounded comparison grid.
struct Grid {
    source: (u32, u32),
    size: (u32, u32),
    pixels: Vec<u8>,
}

fn grid_of(bytes: &[u8]) -> Result<Grid, String> {
    let image = decode_rgb(bytes)?;
    let source = image.dimensions();
    let longest = source.0.max(source.1).max(1);
    let scale = (f64::from(GRID_SIDE) / f64::from(longest)).min(1.0);
    let size = (
        ((f64::from(source.0) * scale).round() as u32).max(1),
        ((f64::from(source.1) * scale).round() as u32).max(1),
    );
    let grid = if size == source {
        image
    } else {
        image::imageops::resize(&image, size.0, size.1, FilterType::Triangle)
    };
    Ok(Grid {
        source,
        size,
        pixels: grid.into_raw(),
    })
}

async fn grid_async(bytes: Arc<Vec<u8>>) -> Result<Grid, String> {
    tokio::task::spawn_blocking(move || grid_of(&bytes))
        .await
        .map_err(|error| format!("frame analysis failed: {error}"))?
}

/// Share of comparable pixels whose largest channel difference exceeds
/// `tolerance`; `None` when the geometry changed and frames are not comparable.
fn changed_ratio(baseline: &Grid, current: &Grid, tolerance: u8) -> Option<f64> {
    if baseline.source != current.source || baseline.size != current.size {
        return None;
    }
    let total = baseline.pixels.len() / 3;
    if total == 0 {
        return Some(0.0);
    }
    let changed = baseline
        .pixels
        .chunks_exact(3)
        .zip(current.pixels.chunks_exact(3))
        .filter(|(left, right)| {
            left.iter()
                .zip(right.iter())
                .any(|(a, b)| a.abs_diff(*b) > tolerance)
        })
        .count();
    Some(changed as f64 / total as f64)
}

const GLYPH_WIDTH: u32 = 5;
const LABEL_SCALE: u32 = 2;
const LABEL_COLOR: Rgb<u8> = Rgb([235, 235, 235]);
const TRIGGER_COLOR: Rgb<u8> = Rgb([255, 176, 0]);
const SHEET_BACKGROUND: Rgb<u8> = Rgb([18, 18, 20]);

/// 5x7 bitmaps for offset labels such as "-1.5s".
fn glyph(character: char) -> Option<[u8; 7]> {
    Some(match character {
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        '+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        's' => [0x00, 0x00, 0x0F, 0x10, 0x0E, 0x01, 0x1E],
        _ => return None,
    })
}

fn draw_text(canvas: &mut RgbImage, x: u32, y: u32, text: &str, color: Rgb<u8>) {
    let (width, height) = canvas.dimensions();
    let mut cursor = x;
    for character in text.chars() {
        if let Some(rows) = glyph(character) {
            for (row_index, row) in rows.iter().enumerate() {
                for column in 0..GLYPH_WIDTH {
                    if row & (1 << (GLYPH_WIDTH - 1 - column)) == 0 {
                        continue;
                    }
                    for dy in 0..LABEL_SCALE {
                        for dx in 0..LABEL_SCALE {
                            let px = cursor + column * LABEL_SCALE + dx;
                            let py = y + row_index as u32 * LABEL_SCALE + dy;
                            if px < width && py < height {
                                canvas.put_pixel(px, py, color);
                            }
                        }
                    }
                }
            }
        }
        cursor += (GLYPH_WIDTH + 1) * LABEL_SCALE;
    }
}

/// Signed offset from the trigger, e.g. "-1.5s", "0.0s", "+12s".
fn offset_label(seconds: f64) -> String {
    if seconds.abs() >= 9.95 {
        let rounded = seconds.round() as i64;
        return format!("{rounded:+}s");
    }
    let rounded = (seconds * 10.0).round() / 10.0;
    if rounded == 0.0 {
        "0.0s".to_string()
    } else {
        format!("{rounded:+.1}s")
    }
}

fn draw_frame(canvas: &mut RgbImage, x: u32, y: u32, width: u32, height: u32, color: Rgb<u8>) {
    let (canvas_w, canvas_h) = canvas.dimensions();
    if canvas_w == 0 || canvas_h == 0 {
        return;
    }
    let left = x.saturating_sub(2);
    let top = y.saturating_sub(2);
    let right = (x + width + 1).min(canvas_w - 1);
    let bottom = (y + height + 1).min(canvas_h - 1);
    for px in left..=right {
        for py in [top, top + 1, bottom.saturating_sub(1), bottom] {
            if py < canvas_h {
                canvas.put_pixel(px, py, color);
            }
        }
    }
    for py in top..=bottom {
        for px in [left, left + 1, right.saturating_sub(1), right] {
            if px < canvas_w {
                canvas.put_pixel(px, py, color);
            }
        }
    }
}

#[derive(Clone)]
struct Cell {
    bytes: Arc<Vec<u8>>,
    offset_s: f64,
    trigger: bool,
}

struct Sheet {
    bytes: Vec<u8>,
    mime: &'static str,
    width: u32,
    height: u32,
    columns: usize,
    rows: usize,
}

/// One labelled composite (the shared screencast grid), trigger cell outlined.
fn compose_filmstrip(
    cells: &[Cell],
    max_side: u32,
    format: StillFormat,
    quality: u8,
) -> Result<Sheet, String> {
    let images = cells
        .iter()
        .map(|cell| decode_rgb(&cell.bytes))
        .collect::<Result<Vec<_>, _>>()?;
    let (first_w, first_h) = images
        .first()
        .map(|image| image.dimensions())
        .ok_or("a filmstrip needs at least one frame")?;
    let layout = FilmstripLayout::plan(images.len(), first_w, first_h, max_side)?;
    let (width, height) = layout.canvas_size();
    let mut canvas = RgbImage::from_pixel(width, height, SHEET_BACKGROUND);
    for (index, (image, cell)) in images.into_iter().zip(cells.iter()).enumerate() {
        let (fitted, _) = fit_rgb(image, layout.cell_width, layout.cell_height);
        let (x, y) = layout.cell_origin(index);
        image::imageops::replace(&mut canvas, &fitted, i64::from(x), i64::from(y));
        let color = if cell.trigger {
            draw_frame(
                &mut canvas,
                x,
                y,
                layout.cell_width,
                layout.cell_height,
                TRIGGER_COLOR,
            );
            TRIGGER_COLOR
        } else {
            LABEL_COLOR
        };
        let label = offset_label(cell.offset_s);
        draw_text(&mut canvas, x, y + layout.cell_height + 2, &label, color);
    }
    let mut bytes = Vec::new();
    let mime = match format {
        StillFormat::Png => {
            image::DynamicImage::ImageRgb8(canvas)
                .write_to(
                    &mut std::io::Cursor::new(&mut bytes),
                    image::ImageFormat::Png,
                )
                .map_err(|error| format!("filmstrip encode failed: {error}"))?;
            "image/png"
        }
        StillFormat::Jpeg => {
            JpegEncoder::new_with_quality(&mut bytes, quality)
                .write_image(
                    canvas.as_raw(),
                    width,
                    height,
                    image::ExtendedColorType::Rgb8,
                )
                .map_err(|error| format!("filmstrip encode failed: {error}"))?;
            "image/jpeg"
        }
    };
    Ok(Sheet {
        bytes,
        mime,
        width,
        height,
        columns: layout.columns,
        rows: layout.rows,
    })
}

// ---------------------------------------------------------------------------
// Video encoding (host ffmpeg, silent)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
struct EncoderCaps {
    ffmpeg: Option<PathBuf>,
    vp9: bool,
    vp8: bool,
    h264: bool,
    error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Codec {
    Vp9,
    Vp8,
    H264,
}

impl Codec {
    fn name(self) -> &'static str {
        match self {
            Codec::Vp9 => "vp9",
            Codec::Vp8 => "vp8",
            Codec::H264 => "h264",
        }
    }

    fn container(self) -> &'static str {
        match self {
            Codec::Vp9 | Codec::Vp8 => "webm",
            Codec::H264 => "mp4",
        }
    }

    fn mime(self) -> &'static str {
        match self {
            Codec::Vp9 | Codec::Vp8 => "video/webm",
            Codec::H264 => "video/mp4",
        }
    }

    fn args(self, gop: u32) -> Vec<String> {
        let codec: &[&str] = match self {
            Codec::Vp9 => &[
                "-c:v",
                "libvpx-vp9",
                "-deadline",
                "realtime",
                "-cpu-used",
                "8",
                "-b:v",
                "0",
                "-crf",
                "33",
            ],
            Codec::Vp8 => &[
                "-c:v",
                "libvpx",
                "-deadline",
                "realtime",
                "-cpu-used",
                "8",
                "-b:v",
                "1500k",
                "-crf",
                "10",
            ],
            Codec::H264 => &[
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-crf",
                "23",
                "-movflags",
                "+faststart",
            ],
        };
        let mut args: Vec<String> = codec.iter().map(|arg| arg.to_string()).collect();
        args.push("-g".to_string());
        args.push(gop.to_string());
        args
    }
}

#[derive(Clone, Debug)]
struct Encoder {
    ffmpeg: PathBuf,
    codec: Codec,
}

fn select_encoder(caps: &EncoderCaps, format: VideoFormat) -> Result<Encoder, String> {
    let Some(ffmpeg) = caps.ffmpeg.clone() else {
        let reason = caps
            .error
            .clone()
            .unwrap_or_else(|| "ffmpeg was not found on PATH".to_string());
        return Err(format!("video encoding is unavailable: {reason}"));
    };
    let missing = match format {
        VideoFormat::Webm | VideoFormat::Auto if caps.vp9 => {
            return Ok(Encoder {
                ffmpeg,
                codec: Codec::Vp9,
            })
        }
        VideoFormat::Webm | VideoFormat::Auto if caps.vp8 => {
            return Ok(Encoder {
                ffmpeg,
                codec: Codec::Vp8,
            })
        }
        VideoFormat::Mp4 | VideoFormat::Auto if caps.h264 => {
            return Ok(Encoder {
                ffmpeg,
                codec: Codec::H264,
            })
        }
        VideoFormat::Mp4 => "libx264 (MP4)",
        VideoFormat::Webm => "libvpx-vp9 or libvpx (WebM)",
        VideoFormat::Auto => "libvpx-vp9, libvpx (WebM) or libx264 (MP4)",
    };
    Err(format!(
        "video encoding is unavailable: the host ffmpeg ({}) has no {missing} encoder",
        ffmpeg.display()
    ))
}

async fn probe_encoders(ffmpeg: Option<PathBuf>) -> EncoderCaps {
    let Some(path) = ffmpeg else {
        return EncoderCaps {
            error: Some("ffmpeg was not found on PATH".to_string()),
            ..EncoderCaps::default()
        };
    };
    let mut command = tokio::process::Command::new(&path);
    command
        .args(["-hide_banner", "-encoders"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let failure = |error: String| EncoderCaps {
        error: Some(error),
        ..EncoderCaps::default()
    };
    let output = match tokio::time::timeout(ENCODER_PROBE_TIMEOUT, command.output()).await {
        Ok(Ok(output)) if output.status.success() => output,
        Ok(Ok(output)) => {
            return failure(format!(
                "{} -encoders exited with {}",
                path.display(),
                output.status
            ))
        }
        Ok(Err(error)) => return failure(format!("cannot run {}: {error}", path.display())),
        Err(_) => return failure(format!("{} -encoders timed out", path.display())),
    };
    let listing = String::from_utf8_lossy(&output.stdout);
    let has = |name: &str| {
        listing
            .lines()
            .any(|line| line.split_whitespace().nth(1) == Some(name))
    };
    EncoderCaps {
        vp9: has("libvpx-vp9"),
        vp8: has("libvpx"),
        h264: has("libx264"),
        ffmpeg: Some(path),
        error: None,
    }
}

/// Host encoder availability, probed once per process.
async fn encoder_caps() -> EncoderCaps {
    static CAPS: tokio::sync::OnceCell<EncoderCaps> = tokio::sync::OnceCell::const_new();
    CAPS.get_or_init(|| probe_encoders(which::which("ffmpeg").ok()))
        .await
        .clone()
}

fn capabilities_from(caps: &EncoderCaps) -> Value {
    let mut webm = Vec::new();
    if caps.vp9 {
        webm.push("vp9");
    }
    if caps.vp8 {
        webm.push("vp8");
    }
    let mp4: Vec<&str> = if caps.h264 { vec!["h264"] } else { Vec::new() };
    let available = caps.ffmpeg.is_some() && (caps.vp9 || caps.vp8 || caps.h264);
    let reason = match select_encoder(caps, VideoFormat::Auto) {
        Err(error) => json!(error),
        Ok(_) => Value::Null,
    };
    let path: Option<String> = caps.ffmpeg.as_ref().map(|path| path.display().to_string());
    let default_format = if caps.vp9 || caps.vp8 { "webm" } else { "mp4" };
    let video = json!({
        "available": available,
        "encoder": "ffmpeg",
        "path": path,
        "formats": {"webm": webm, "mp4": mp4},
        "default_format": default_format,
        "audio": false,
        "max_fps": MAX_FPS,
        "reason": reason,
    });
    json!({
        "image": {"available": true, "every_min_s": MIN_EVERY_S},
        "pixels_changed": {"available": true, "grid_side": GRID_SIDE},
        "filmstrip": {"available": true, "max_frames": FILMSTRIP_MAX_FRAMES, "formats": ["jpeg", "png"]},
        "clip": video.clone(),
        "video": video,
    })
}

/// What visual media this host can produce, for `feeds.capabilities()`.
pub async fn capabilities() -> Value {
    capabilities_from(&encoder_caps().await)
}

/// An encoded clip or segment and the timeline it was built from.
struct Encoded {
    bytes: Vec<u8>,
    slots: usize,
    distinct: usize,
    held: usize,
    width: u32,
    height: u32,
    padded: bool,
}

fn fps_arg(fps: f64) -> String {
    if (fps - fps.round()).abs() < 1e-9 {
        format!("{}", fps.round() as u64)
    } else {
        let text = format!("{fps:.6}");
        text.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

fn tail(text: &str, max: usize) -> String {
    let text = text.trim();
    let count = text.chars().count();
    if count <= max {
        return text.to_string();
    }
    let kept: String = text.chars().skip(count - max).collect();
    format!("...{kept}")
}

fn check_container(codec: Codec, bytes: &[u8]) -> Result<(), String> {
    let valid = match codec.container() {
        "webm" => bytes.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]),
        _ => bytes.get(4..8) == Some(&b"ftyp"[..]),
    };
    if valid {
        Ok(())
    } else {
        Err(format!(
            "ffmpeg did not produce a valid {} file",
            codec.container()
        ))
    }
}

/// Encodes `frames` (time-sorted) on a constant-rate timeline over [start, end].
async fn encode_video(
    encoder: &Encoder,
    frames: Vec<Frame>,
    start: Instant,
    end: Instant,
    fps: f64,
    width: Option<u32>,
) -> Result<Encoded, String> {
    if frames.is_empty() {
        return Err("no frames to encode".to_string());
    }
    let times: Vec<Instant> = frames.iter().map(|frame| frame.at).collect();
    let slots = plan_slots(&times, start, end, fps);
    let first = &frames[slots[0]];
    let (source_w, source_h) = refact_core::chat_types::probe_image_dimensions(&first.bytes)?;
    let (canvas_w, canvas_h) = canvas_size(source_w, source_h, width);
    let budget = Duration::from_secs(60) + secs(2.0 * slots.len() as f64 / fps);
    let run = run_ffmpeg(encoder, frames, slots.clone(), fps, canvas_w, canvas_h);
    let (bytes, padded) = match tokio::time::timeout(budget, run).await {
        Ok(result) => result?,
        Err(_) => {
            return Err(format!(
                "ffmpeg did not finish encoding within {}s",
                budget.as_secs()
            ))
        }
    };
    Ok(Encoded {
        bytes,
        slots: slots.len(),
        distinct: distinct_slots(&slots),
        held: held_slots(&slots),
        width: canvas_w,
        height: canvas_h,
        padded,
    })
}

async fn run_ffmpeg(
    encoder: &Encoder,
    frames: Vec<Frame>,
    slots: Vec<usize>,
    fps: f64,
    width: u32,
    height: u32,
) -> Result<(Vec<u8>, bool), String> {
    let dir = tempfile::Builder::new()
        .prefix("refact-media-")
        .tempdir()
        .map_err(|error| format!("cannot create a temporary encoding directory: {error}"))?;
    let codec = encoder.codec;
    let output = dir.path().join(format!("media.{}", codec.container()));
    let gop = ((fps * 2.0).round() as u32).max(1);
    let mut command = tokio::process::Command::new(&encoder.ffmpeg);
    command
        .args(["-hide_banner", "-nostats", "-loglevel", "error"])
        .args(["-f", "rawvideo", "-pixel_format", "rgb24"])
        .arg("-video_size")
        .arg(format!("{width}x{height}"))
        .arg("-framerate")
        .arg(fps_arg(fps))
        .args(["-i", "pipe:0", "-an"])
        .args(codec.args(gop))
        .args(["-pix_fmt", "yuv420p", "-f", codec.container(), "-y"])
        .arg(&output)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .map_err(|error| format!("cannot start {}: {error}", encoder.ffmpeg.display()))?;
    let mut stdin = child.stdin.take().ok_or("ffmpeg stdin is unavailable")?;
    let mut stderr = child.stderr.take().ok_or("ffmpeg stderr is unavailable")?;
    let writer = async move {
        let mut cached: Option<(usize, Arc<Vec<u8>>)> = None;
        let mut padded = false;
        for index in slots {
            let hit = cached
                .as_ref()
                .and_then(|(cached_index, raw)| (*cached_index == index).then(|| raw.clone()));
            let raw = match hit {
                Some(raw) => raw,
                None => {
                    let bytes = frames[index].bytes.clone();
                    let (raw, was_padded) = tokio::task::spawn_blocking(move || {
                        decode_rgb(&bytes).map(|image| {
                            let (fitted, was_padded) = fit_rgb(image, width, height);
                            (fitted.into_raw(), was_padded)
                        })
                    })
                    .await
                    .map_err(|error| format!("frame preparation failed: {error}"))??;
                    padded |= was_padded;
                    let raw = Arc::new(raw);
                    cached = Some((index, raw.clone()));
                    raw
                }
            };
            stdin
                .write_all(raw.as_slice())
                .await
                .map_err(|error| format!("ffmpeg stopped reading frames: {error}"))?;
        }
        stdin
            .flush()
            .await
            .map_err(|error| format!("ffmpeg stopped reading frames: {error}"))?;
        drop(stdin);
        Ok::<bool, String>(padded)
    };
    let reader = async move {
        let mut log = Vec::new();
        let _ = stderr.read_to_end(&mut log).await;
        log
    };
    let (written, log) = tokio::join!(writer, reader);
    let status = child
        .wait()
        .await
        .map_err(|error| format!("ffmpeg did not finish: {error}"))?;
    if !status.success() {
        let log = String::from_utf8_lossy(&log);
        return Err(format!(
            "ffmpeg {} encoding failed ({status}): {}",
            codec.name(),
            tail(&log, 600)
        ));
    }
    let padded = written?;
    let bytes = tokio::fs::read(&output)
        .await
        .map_err(|error| format!("cannot read the encoded video: {error}"))?;
    check_container(codec, &bytes)?;
    if bytes.len() > MAX_OUTPUT_BYTES {
        return Err(format!(
            "the encoded video is {} bytes, above the {MAX_OUTPUT_BYTES} byte limit; lower fps, width or duration",
            bytes.len()
        ));
    }
    drop(dir);
    Ok((bytes, padded))
}

// ---------------------------------------------------------------------------
// Attachments: rolling history, clips, filmstrips and event stills
// ---------------------------------------------------------------------------

fn put(map: &mut Map<String, Value>, key: &str, value: Value) {
    map.insert(key.to_string(), value);
}

fn put_dimensions(map: &mut Map<String, Value>, bytes: &[u8]) {
    if let Ok((width, height)) = refact_core::chat_types::probe_image_dimensions(bytes) {
        put(map, "width", json!(width));
        put(map, "height", json!(height));
    }
}

struct Ring {
    key: String,
    loose: String,
    before: f64,
    lease: Lease,
}

/// Frames covering one event-centred window.
struct Window {
    frames: Vec<Frame>,
    start: Instant,
    end: Instant,
    at: Instant,
    before: f64,
    after: f64,
    reasons: Vec<String>,
}

impl Window {
    fn available_before(&self) -> f64 {
        signed_s(self.at, self.start).max(0.0)
    }

    fn available_after(&self) -> f64 {
        signed_s(self.end, self.at).max(0.0)
    }

    fn fields(&self) -> Map<String, Value> {
        let mut map = Map::new();
        put(&mut map, "at_ms", json!(epoch_ms(self.at)));
        put(&mut map, "start_ms", json!(epoch_ms(self.start)));
        put(&mut map, "end_ms", json!(epoch_ms(self.end)));
        put(&mut map, "requested_before", json!(self.before));
        put(
            &mut map,
            "available_before",
            json!(round3(self.available_before())),
        );
        put(&mut map, "requested_after", json!(self.after));
        put(
            &mut map,
            "available_after",
            json!(round3(self.available_after())),
        );
        put(&mut map, "partial", json!(!self.reasons.is_empty()));
        if !self.reasons.is_empty() {
            put(&mut map, "reason", json!(self.reasons.join("; ")));
        }
        map
    }
}

fn video_fields(map: &mut Map<String, Value>, codec: Codec, encoded: &Encoded, fps: f64) {
    put(map, "m_type", json!(codec.mime()));
    put(map, "m_content", json!(b64(&encoded.bytes)));
    put(map, "container", json!(codec.container()));
    put(map, "codec", json!(codec.name()));
    put(map, "fps", json!(fps));
    put(map, "frames", json!(encoded.slots));
    put(map, "captured_frames", json!(encoded.distinct));
    put(map, "held_frames", json!(encoded.held));
    put(map, "duration_s", json!(round3(encoded.slots as f64 / fps)));
    put(map, "width", json!(encoded.width));
    put(map, "height", json!(encoded.height));
    put(map, "bytes", json!(encoded.bytes.len()));
    put(map, "audio", json!(false));
    if encoded.padded {
        put(
            map,
            "transform",
            json!("frames with another geometry were scaled to fit the first frame's canvas, centred on black"),
        );
    }
}

/// Media attachments for one subscription. Rolling history is kept only for
/// includes that ask for pre-trigger time (`before > 0`) and stops when the
/// registration's token is cancelled or this value is dropped.
pub struct Media {
    source: FrameSource,
    rings: Arc<Mutex<Vec<Ring>>>,
    cancel: CancellationToken,
    watcher: Option<tokio::task::JoinHandle<()>>,
}

impl Media {
    /// Validates `includes`, checks encoder availability for clips and warms the
    /// rolling history; fails registration if a needed source cannot capture.
    pub async fn arm(
        app: &AppState,
        chat_id: &str,
        includes: &[Value],
        cancel: CancellationToken,
    ) -> Result<Self, String> {
        Self::arm_with(FrameSource::from_app(app, chat_id), includes, cancel).await
    }

    pub(crate) async fn arm_with(
        source: FrameSource,
        includes: &[Value],
        cancel: CancellationToken,
    ) -> Result<Self, String> {
        let mut plans = Vec::new();
        for include in includes {
            if let Some(plan) = MediaInclude::parse(include)? {
                plans.push(plan);
            }
        }
        if plans
            .iter()
            .any(|plan| matches!(plan, MediaInclude::Clip(_)))
        {
            let caps = encoder_caps().await;
            for plan in &plans {
                if let MediaInclude::Clip(clip) = plan {
                    select_encoder(&caps, clip.format)?;
                }
            }
        }
        let mut rings = Vec::new();
        for plan in &plans {
            if let Some((demand, before, loose)) = plan.ring_demand() {
                rings.push(Ring {
                    key: canonical(&demand.cap),
                    loose,
                    before,
                    lease: Lease::acquire(&source, &demand),
                });
            }
        }
        for ring in &rings {
            ring.lease.ready(READY_TIMEOUT, &cancel).await?;
        }
        let has_rings = !rings.is_empty();
        let rings = Arc::new(Mutex::new(rings));
        let watcher = has_rings.then(|| {
            let rings = rings.clone();
            let cancel = cancel.clone();
            tokio::spawn(async move {
                cancel.cancelled().await;
                lock(&rings).clear();
            })
        });
        Ok(Self {
            source,
            rings,
            cancel,
            watcher,
        })
    }

    /// Produces one attachment for `spec` (an include descriptor). An optional
    /// top-level `at_ms` (Unix epoch ms) places the event; it defaults to now.
    /// `image` returns the nearest rolling frame (within 250 ms) or one fresh
    /// capture; `clip` waits for post-roll and encodes; `filmstrip` composes a
    /// labelled sheet. Cancellation during post-roll returns partial evidence.
    pub async fn collect(&self, spec: &Value) -> Result<Value, String> {
        let kind = spec
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let include = MediaInclude::parse(spec)?.ok_or_else(|| {
            format!("media collect handles image, clip and filmstrip, not '{kind}'")
        })?;
        let now = Instant::now();
        let at = match spec.get("at_ms") {
            None | Some(Value::Null) => now,
            Some(value) => {
                let ms = value
                    .as_f64()
                    .filter(|ms| ms.is_finite())
                    .ok_or("at_ms must be a number of Unix epoch milliseconds")?;
                instant_at(ms as i64).min(now)
            }
        };
        match include {
            MediaInclude::Still(plan) => self.collect_still(&plan, at).await,
            MediaInclude::Clip(plan) => self.collect_clip(&plan, at).await,
            MediaInclude::Filmstrip(plan) => self.collect_filmstrip(&plan, at).await,
        }
    }

    /// Warm-up and health of each rolling history, for feed status.
    pub fn status(&self) -> Value {
        let rings = lock(&self.rings);
        let items: Vec<Value> = rings
            .iter()
            .map(|ring| {
                let state = lock(&ring.lease.sampler.state);
                let history = match (state.frames.front(), state.frames.back()) {
                    (Some(oldest), Some(newest)) => {
                        newest.at.duration_since(oldest.at).as_secs_f64()
                    }
                    _ => 0.0,
                };
                let interval = state.demand().map(|(interval, _)| interval.as_secs_f64());
                let ready = history + interval.unwrap_or(0.0) >= ring.before;
                let fps = interval.map(|interval| round3(1.0 / interval.max(1e-6)));
                json!({
                    "capture": ring.lease.sampler.cap,
                    "fps": fps,
                    "frames": state.frames.len(),
                    "history_s": round3(history),
                    "requested_before": ring.before,
                    "ready": ready,
                    "dropped": state.dropped,
                    "capture_failures": state.failures,
                    "ended": state.ended,
                })
            })
            .collect();
        json!({"rings": items})
    }

    fn ring_sampler(&self, key: &str) -> Option<Arc<Sampler>> {
        lock(&self.rings)
            .iter()
            .find(|ring| ring.key == key)
            .map(|ring| ring.lease.sampler.clone())
    }

    /// Rolling history whose frames qualify for a still: the exact capture spec,
    /// or for a still without format/quality the same target and width.
    fn still_sampler(&self, plan: &StillPlan) -> Option<Arc<Sampler>> {
        let exact = canonical(&plan.capture_spec());
        let loose = (plan.format.is_none() && plan.quality.is_none())
            .then(|| canonical(&plan.target.capture_spec(plan.width, None, None)));
        let found = lock(&self.rings)
            .iter()
            .find(|ring| ring.key == exact || loose.as_deref() == Some(ring.loose.as_str()))
            .map(|ring| ring.lease.sampler.clone());
        found
    }

    async fn collect_still(&self, plan: &StillPlan, at: Instant) -> Result<Value, String> {
        let cap = plan.capture_spec();
        let nearest = self.still_sampler(plan).and_then(|sampler| {
            let state = lock(&sampler.state);
            let best = state
                .frames
                .iter()
                .filter(|frame| gap(frame.at, at) <= NEAREST_STILL)
                .min_by_key(|frame| gap(frame.at, at))
                .cloned();
            best
        });
        let (frame_at, mime, bytes, origin) = match nearest {
            Some(frame) => (frame.at, frame.mime.to_string(), frame.bytes, "ring"),
            None => {
                if self.cancel.is_cancelled() {
                    return Err("the subscription was stopped".to_string());
                }
                let started = Instant::now();
                let value = tokio::select! {
                    result = self.source.capture(cap) => result?,
                    _ = self.cancel.cancelled() => return Err("the subscription was stopped".to_string()),
                };
                let done = Instant::now();
                let (mime, bytes) = decode_capture(&value)?;
                let frame_at = started + done.duration_since(started) / 2;
                (frame_at, mime, Arc::new(bytes), "capture")
            }
        };
        let mut map = Map::new();
        put(&mut map, "kind", json!("image"));
        put(&mut map, "m_type", json!(mime));
        put(&mut map, "m_content", json!(b64(&bytes)));
        put(&mut map, "at_ms", json!(epoch_ms(frame_at)));
        put(&mut map, "event_at_ms", json!(epoch_ms(at)));
        put(
            &mut map,
            "offset_ms",
            json!((signed_s(frame_at, at) * 1000.0).round() as i64),
        );
        put(&mut map, "source", json!(origin));
        put_dimensions(&mut map, &bytes);
        Ok(Value::Object(map))
    }

    async fn collect_clip(&self, plan: &ClipPlan, at: Instant) -> Result<Value, String> {
        let encoder = select_encoder(&encoder_caps().await, plan.format)?;
        let window = self
            .window(plan.demand(), at, plan.before, plan.after)
            .await?;
        let encoded = encode_video(
            &encoder,
            window.frames.clone(),
            window.start,
            window.end,
            plan.fps,
            plan.width,
        )
        .await?;
        let mut map = window.fields();
        put(&mut map, "kind", json!("clip"));
        video_fields(&mut map, encoder.codec, &encoded, plan.fps);
        Ok(Value::Object(map))
    }

    /// Frames for [at - before, at + after]: armed history when available,
    /// otherwise a temporary sampler started now. Waits for post-roll, the
    /// source ending or cancellation, and reports any shortfall.
    async fn window(
        &self,
        demand: Demand,
        at: Instant,
        before: f64,
        after: f64,
    ) -> Result<Window, String> {
        if self.cancel.is_cancelled() {
            return Err("the subscription was stopped".to_string());
        }
        let key = canonical(&demand.cap);
        let mut _temporary: Option<Lease> = None;
        let sampler = match self.ring_sampler(&key) {
            Some(sampler) => sampler,
            None => {
                let lease = Lease::acquire(&self.source, &demand);
                let sampler = lease.sampler.clone();
                _temporary = Some(lease);
                sampler
            }
        };
        let interval = sampler
            .demand()
            .map_or(demand.interval, |(current, _)| current.min(demand.interval));
        let win_start = at.checked_sub(secs(before)).unwrap_or(at);
        let win_end = at + secs(after);
        let deadline = win_end + interval + Duration::from_millis(150);
        let mut changes = sampler.tick.subscribe();
        let mut cut: Option<String> = None;
        loop {
            let (latest, ended) = sampler.latest();
            if latest.map_or(false, |frame| frame.at >= win_end) {
                break;
            }
            if self.cancel.is_cancelled() {
                cut = Some("stopped before the post-roll completed".to_string());
                break;
            }
            if let Some(reason) = ended {
                cut = Some(format!("capture source ended: {reason}"));
                break;
            }
            if Instant::now() >= deadline {
                break;
            }
            tokio::select! {
                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {}
                changed = changes.changed() => {
                    if changed.is_err() {
                        cut = Some("capture source closed".to_string());
                        break;
                    }
                }
                _ = self.cancel.cancelled() => {
                    cut = Some("stopped before the post-roll completed".to_string());
                    break;
                }
            }
        }
        let view = sampler.view();
        let times: Vec<Instant> = view.frames.iter().map(|frame| frame.at).collect();
        let coverage = cover(&times, win_start, win_end, interval, cut.is_none()).ok_or_else(
            || match &view.last_error {
                Some(error) => {
                    format!("no frames were captured for this window; last capture error: {error}")
                }
                None => "no frames were captured for this window".to_string(),
            },
        )?;
        let mut window = Window {
            frames: view.frames[coverage.first..=coverage.last].to_vec(),
            start: coverage.start,
            end: coverage.end,
            at,
            before,
            after,
            reasons: Vec::new(),
        };
        let tolerance = interval.as_secs_f64() + 0.05;
        let available_before = window.available_before();
        if available_before + tolerance < before {
            let reason = format!(
                "pre-roll covers {available_before:.2}s of {before:.2}s (history starts when capture started)"
            );
            window.reasons.push(reason);
        }
        let available_after = window.available_after();
        if available_after + tolerance < after {
            let reason = cut.unwrap_or_else(|| {
                format!("post-roll covers {available_after:.2}s of {after:.2}s (capture gap)")
            });
            window.reasons.push(reason);
        }
        Ok(window)
    }

    async fn collect_filmstrip(&self, plan: &FilmstripPlan, at: Instant) -> Result<Value, String> {
        let window = self
            .window(plan.demand(), at, plan.before, plan.after)
            .await?;
        let times: Vec<Instant> = window.frames.iter().map(|frame| frame.at).collect();
        let mut picks = pick_frames(&times, window.start, window.end, plan.frames);
        let trigger = times.iter().rposition(|time| *time <= at + SLOT_EPSILON);
        if let Some(trigger) = trigger {
            include_trigger(&mut picks, trigger, &times);
        }
        let cells: Vec<Cell> = picks
            .iter()
            .map(|index| Cell {
                bytes: window.frames[*index].bytes.clone(),
                offset_s: signed_s(window.frames[*index].at, at),
                trigger: Some(*index) == trigger,
            })
            .collect();
        let frames: Vec<Value> = picks
            .iter()
            .map(|index| {
                let frame_at = window.frames[*index].at;
                let offset_ms = (signed_s(frame_at, at) * 1000.0).round() as i64;
                let is_trigger = Some(*index) == trigger;
                json!({
                    "at_ms": epoch_ms(frame_at),
                    "offset_ms": offset_ms,
                    "trigger": is_trigger,
                })
            })
            .collect();
        let (format, quality, max_side) = (plan.format, plan.quality, plan.max_side);
        let sheet = tokio::task::spawn_blocking(move || {
            compose_filmstrip(&cells, max_side, format, quality)
        })
        .await
        .map_err(|error| format!("filmstrip composition failed: {error}"))??;
        let mut map = window.fields();
        put(&mut map, "kind", json!("filmstrip"));
        put(&mut map, "m_type", json!(sheet.mime));
        put(&mut map, "m_content", json!(b64(&sheet.bytes)));
        put(&mut map, "width", json!(sheet.width));
        put(&mut map, "height", json!(sheet.height));
        put(&mut map, "columns", json!(sheet.columns));
        put(&mut map, "rows", json!(sheet.rows));
        put(&mut map, "frames", Value::Array(frames));
        Ok(Value::Object(map))
    }
}

impl Drop for Media {
    fn drop(&mut self) {
        if let Some(watcher) = self.watcher.take() {
            watcher.abort();
        }
        lock(&self.rings).clear();
    }
}

// ---------------------------------------------------------------------------
// Visual sources
// ---------------------------------------------------------------------------

/// A running visual source. `recv` yields items until the source ends; then
/// `end_reason` explains why ("finished", "stopped", capture or encoder failure).
pub struct Observer {
    rx: mpsc::Receiver<Value>,
    finish: CancellationToken,
    kill: CancellationToken,
    reason: Arc<Mutex<Option<String>>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Observer {
    pub async fn recv(&mut self) -> Option<Value> {
        self.rx.recv().await
    }

    /// Graceful stop: stills and pixel watches end at once; video first emits
    /// its final partial segment (`final: true`). `recv` then returns `None`.
    pub fn finish(&self) {
        self.finish.cancel();
    }

    pub fn end_reason(&self) -> Option<String> {
        lock(&self.reason).clone()
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        self.kill.cancel();
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

struct Emitter {
    tx: mpsc::Sender<Value>,
    finish: CancellationToken,
    kill: CancellationToken,
}

impl Emitter {
    async fn send(&self, value: Value) -> bool {
        tokio::select! {
            sent = self.tx.send(value) => sent.is_ok(),
            _ = self.kill.cancelled() => false,
        }
    }

    /// Waits for a new frame; `Err` carries the end reason.
    async fn next_change(&self, changes: &mut watch::Receiver<u64>) -> Result<(), String> {
        tokio::select! {
            changed = changes.changed() => changed.map_err(|_| "capture source closed".to_string()),
            _ = self.finish.cancelled() => Err("finished".to_string()),
            _ = self.kill.cancelled() => Err("stopped".to_string()),
        }
    }
}

fn lag_ms(at: Instant) -> u64 {
    Instant::now().saturating_duration_since(at).as_millis() as u64
}

/// Starts `image(every=...)`, `pixels_changed(...)` or `video(segment=...)`.
/// The first capture happens before this returns, so an unusable source or a
/// missing encoder fails the registration.
pub async fn observe(app: &AppState, chat_id: &str, spec: &Value) -> Result<Observer, String> {
    observe_with(FrameSource::from_app(app, chat_id), spec).await
}

pub(crate) async fn observe_with(source: FrameSource, spec: &Value) -> Result<Observer, String> {
    let plan = ObservePlan::parse(spec)?;
    let encoder = match &plan {
        ObservePlan::Video(video) => Some(select_encoder(&encoder_caps().await, video.format)?),
        _ => None,
    };
    let lease = Lease::acquire(&source, &plan.demand());
    let first = lease
        .ready(READY_TIMEOUT, &CancellationToken::new())
        .await?;
    let (tx, rx) = mpsc::channel(OBSERVER_QUEUE);
    let finish = CancellationToken::new();
    let kill = CancellationToken::new();
    let reason = Arc::new(Mutex::new(None));
    let emitter = Emitter {
        tx,
        finish: finish.clone(),
        kill: kill.clone(),
    };
    let task_reason = reason.clone();
    let task = tokio::spawn(async move {
        let ended = match (plan, encoder) {
            (ObservePlan::Stills(plan), _) => run_stills(plan, lease, first, &emitter).await,
            (ObservePlan::Pixels(plan), _) => run_pixels(plan, lease, first, &emitter).await,
            (ObservePlan::Video(plan), Some(encoder)) => {
                run_video(plan, encoder, lease, first, &emitter).await
            }
            (ObservePlan::Video(_), None) => "video encoder unavailable".to_string(),
        };
        *lock(&task_reason) = Some(ended);
        drop(emitter);
    });
    Ok(Observer {
        rx,
        finish,
        kill,
        reason,
        task: Some(task),
    })
}

fn still_item(frame: &Frame, index: u64) -> Value {
    let mut map = Map::new();
    put(&mut map, "kind", json!("image"));
    put(&mut map, "index", json!(index));
    put(&mut map, "m_type", json!(&*frame.mime));
    put(&mut map, "m_content", json!(b64(&frame.bytes)));
    put(&mut map, "at_ms", json!(epoch_ms(frame.at)));
    put(&mut map, "lag_ms", json!(lag_ms(frame.at)));
    if frame.repeat {
        put(&mut map, "unchanged", json!(true));
    }
    put_dimensions(&mut map, &frame.bytes);
    Value::Object(map)
}

async fn run_stills(plan: StillsPlan, lease: Lease, first: Frame, out: &Emitter) -> String {
    let every = secs(plan.every);
    let tolerance = every.mul_f64(0.25).min(Duration::from_secs(1));
    let mut index: u64 = 0;
    if plan.initial {
        if !out.send(still_item(&first, index)).await {
            return "receiver closed".to_string();
        }
        index += 1;
    }
    let mut last_seq = first.seq;
    let mut due = first.at + every;
    let mut changes = lease.subscribe();
    loop {
        if let Err(reason) = out.next_change(&mut changes).await {
            return reason;
        }
        let (latest, ended) = lease.sampler.latest();
        if let Some(reason) = ended {
            return format!("capture source ended: {reason}");
        }
        let Some(frame) = latest else {
            continue;
        };
        if frame.seq <= last_seq || frame.at + tolerance < due {
            continue;
        }
        if !out.send(still_item(&frame, index)).await {
            return "receiver closed".to_string();
        }
        index += 1;
        last_seq = frame.seq;
        due = if frame.at.saturating_duration_since(due) > every {
            frame.at + every
        } else {
            due + every
        };
    }
}

fn pixels_item(
    frame: &Frame,
    index: u64,
    ratio: Option<f64>,
    plan: &PixelsPlan,
    baseline_at: Instant,
) -> Value {
    let mut map = Map::new();
    put(&mut map, "kind", json!("pixels_changed"));
    put(&mut map, "index", json!(index));
    put(&mut map, "m_type", json!(&*frame.mime));
    put(&mut map, "m_content", json!(b64(&frame.bytes)));
    put(&mut map, "at_ms", json!(epoch_ms(frame.at)));
    put(&mut map, "lag_ms", json!(lag_ms(frame.at)));
    put(
        &mut map,
        "ratio",
        json!(ratio.map(|ratio| (ratio * 10_000.0).round() / 10_000.0)),
    );
    put(&mut map, "threshold", json!(plan.ratio));
    put(&mut map, "tolerance", json!(plan.tolerance));
    put(&mut map, "baseline_at_ms", json!(epoch_ms(baseline_at)));
    put(&mut map, "geometry_changed", json!(false));
    put_dimensions(&mut map, &frame.bytes);
    Value::Object(map)
}

async fn run_pixels(plan: PixelsPlan, lease: Lease, first: Frame, out: &Emitter) -> String {
    let mut baseline = match grid_async(first.bytes.clone()).await {
        Ok(grid) => grid,
        Err(error) => return format!("cannot analyse the first frame: {error}"),
    };
    let mut baseline_at = first.at;
    let mut baseline_digest = first.digest;
    let mut index: u64 = 0;
    if plan.initial {
        let mut item = pixels_item(&first, index, None, &plan, baseline_at);
        item["initial"] = json!(true);
        if !out.send(item).await {
            return "receiver closed".to_string();
        }
        index += 1;
    }
    let mut last_seq = first.seq;
    let mut changes = lease.subscribe();
    let mut decode_failures = 0u32;
    loop {
        if let Err(reason) = out.next_change(&mut changes).await {
            return reason;
        }
        let (latest, ended) = lease.sampler.latest();
        if let Some(reason) = ended {
            return format!("capture source ended: {reason}");
        }
        let Some(frame) = latest else {
            continue;
        };
        if frame.seq <= last_seq {
            continue;
        }
        last_seq = frame.seq;
        if frame.digest == baseline_digest {
            continue;
        }
        let grid = match grid_async(frame.bytes.clone()).await {
            Ok(grid) => {
                decode_failures = 0;
                grid
            }
            Err(error) => {
                decode_failures += 1;
                if decode_failures >= FAILURES_TO_END {
                    return format!("cannot analyse captured frames: {error}");
                }
                continue;
            }
        };
        let ratio = changed_ratio(&baseline, &grid, plan.tolerance);
        if ratio.map_or(true, |ratio| ratio >= plan.ratio) {
            let mut item = pixels_item(&frame, index, ratio, &plan, baseline_at);
            if ratio.is_none() {
                item["geometry_changed"] = json!(true);
            }
            if !out.send(item).await {
                return "receiver closed".to_string();
            }
            index += 1;
            baseline = grid;
            baseline_at = frame.at;
            baseline_digest = frame.digest;
        }
    }
}

async fn run_video(
    plan: VideoPlan,
    encoder: Encoder,
    lease: Lease,
    first: Frame,
    out: &Emitter,
) -> String {
    let segment = secs(plan.segment);
    let interval = secs(1.0 / plan.fps);
    let grace = interval + Duration::from_millis(150);
    let tolerance = interval + Duration::from_millis(50);
    let mut changes = lease.subscribe();
    let mut segment_start = first.at;
    let mut index: u64 = 0;
    let mut skipped: u64 = 0;
    loop {
        let segment_end = segment_start + segment;
        let deadline = segment_end + grace;
        let mut stop: Option<String> = None;
        loop {
            let (latest, ended) = lease.sampler.latest();
            if latest.map_or(false, |frame| frame.at >= segment_end) {
                break;
            }
            if let Some(reason) = ended {
                stop = Some(format!("capture source ended: {reason}"));
                break;
            }
            if Instant::now() >= deadline {
                break;
            }
            tokio::select! {
                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {}
                changed = changes.changed() => {
                    if changed.is_err() {
                        stop = Some("capture source closed".to_string());
                        break;
                    }
                }
                _ = out.finish.cancelled() => {
                    stop = Some("finished".to_string());
                    break;
                }
                _ = out.kill.cancelled() => return "stopped".to_string(),
            }
        }
        let closing = stop.is_some();
        let window_end = if closing {
            segment_end.min(Instant::now())
        } else {
            segment_end
        };
        let view = lease.sampler.view();
        let times: Vec<Instant> = view.frames.iter().map(|frame| frame.at).collect();
        let worth_encoding =
            !closing || window_end.saturating_duration_since(segment_start) >= interval;
        let coverage = if worth_encoding {
            cover(&times, segment_start, window_end, interval, !closing)
        } else {
            None
        };
        match coverage {
            Some(coverage) => {
                let frames = view.frames[coverage.first..=coverage.last].to_vec();
                let encoded = tokio::select! {
                    result = encode_video(&encoder, frames, coverage.start, coverage.end, plan.fps, plan.width) => result,
                    _ = out.kill.cancelled() => return "stopped".to_string(),
                };
                let encoded = match encoded {
                    Ok(encoded) => encoded,
                    Err(error) => return format!("video segment encoding failed: {error}"),
                };
                let mut map = Map::new();
                put(&mut map, "kind", json!("video"));
                put(&mut map, "index", json!(index));
                put(&mut map, "start_ms", json!(epoch_ms(coverage.start)));
                put(&mut map, "end_ms", json!(epoch_ms(coverage.end)));
                video_fields(&mut map, encoder.codec, &encoded, plan.fps);
                let mut reasons = Vec::new();
                if coverage.start > segment_start + tolerance {
                    reasons.push("no frames at the start of the segment (capture gap)".to_string());
                }
                if coverage.end + tolerance < segment_end {
                    reasons.push(match &stop {
                        Some(reason) if reason == "finished" => {
                            "finished before the segment closed".to_string()
                        }
                        Some(reason) => reason.clone(),
                        None => "no frames at the end of the segment (capture gap)".to_string(),
                    });
                }
                put(&mut map, "partial", json!(!reasons.is_empty()));
                if !reasons.is_empty() {
                    put(&mut map, "reason", json!(reasons.join("; ")));
                }
                put(&mut map, "final", json!(closing));
                put(&mut map, "skipped_segments", json!(skipped));
                put(&mut map, "lag_ms", json!(lag_ms(coverage.end)));
                if !out.send(Value::Object(map)).await {
                    return "receiver closed".to_string();
                }
                skipped = 0;
            }
            None if !closing => skipped += 1,
            None => {}
        }
        if let Some(reason) = stop {
            return reason;
        }
        segment_start = segment_end;
        index += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn png(width: u32, height: u32, color: [u8; 3]) -> Vec<u8> {
        encode_png(RgbImage::from_pixel(width, height, Rgb(color)))
    }

    fn png_with_block(width: u32, height: u32, block_w: u32, block_h: u32) -> Vec<u8> {
        encode_png(RgbImage::from_fn(width, height, |x, y| {
            if x < block_w && y < block_h {
                Rgb([250, 250, 250])
            } else {
                Rgb([10, 10, 10])
            }
        }))
    }

    fn encode_png(image: RgbImage) -> Vec<u8> {
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgb8(image)
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .unwrap();
        bytes
    }

    fn capture_value(bytes: &[u8]) -> Value {
        json!({"m_type": "image/png", "m_content": b64(bytes)})
    }

    fn descriptor(kind: &str, options: Value) -> Value {
        json!({"domain": "browser", "target": {"tab_id": "tab-1"}, "kind": kind, "options": options})
    }

    fn at_now(mut spec: Value) -> Value {
        spec["at_ms"] = json!(epoch_ms(Instant::now()));
        spec
    }

    /// Frames whose colour changes on every call; counts capture calls.
    fn changing_source(identity: &str) -> (FrameSource, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let source = FrameSource::from_fn(identity.to_string(), move |_spec: Value| {
            let call = counter.fetch_add(1, Ordering::SeqCst);
            let shade = (call * 37 % 256) as u8;
            let bytes = png(64, 48, [shade, 255 - shade, 128]);
            async move { Ok::<Value, String>(capture_value(&bytes)) }
        });
        (source, calls)
    }

    fn decode_content(value: &Value) -> Vec<u8> {
        base64::engine::general_purpose::STANDARD
            .decode(value["m_content"].as_str().unwrap())
            .unwrap()
    }

    /// ffprobe report for an encoded file, or `None` when ffprobe is not installed.
    fn ffprobe(bytes: &[u8], extension: &str) -> Option<Value> {
        let probe = which::which("ffprobe").ok()?;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("probe.{extension}"));
        std::fs::write(&path, bytes).unwrap();
        let output = std::process::Command::new(probe)
            .args(["-v", "error", "-count_frames", "-show_entries"])
            .arg("stream=codec_name,width,height,nb_read_frames:format=duration,format_name")
            .args(["-of", "json"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "ffprobe rejected the encoded file: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Some(serde_json::from_slice(&output.stdout).unwrap())
    }

    /// Checks that `value` describes a playable file with the reported properties.
    fn assert_playable(value: &Value) {
        let bytes = decode_content(value);
        assert_eq!(bytes.len() as u64, value["bytes"].as_u64().unwrap());
        let container = value["container"].as_str().unwrap();
        let Some(report) = ffprobe(&bytes, container) else {
            eprintln!("ffprobe is not installed; skipped playback verification");
            return;
        };
        let stream = &report["streams"][0];
        assert_eq!(stream["codec_name"], value["codec"]);
        assert_eq!(stream["width"], value["width"]);
        assert_eq!(stream["height"], value["height"]);
        let decoded: u64 = stream["nb_read_frames"].as_str().unwrap().parse().unwrap();
        assert_eq!(decoded, value["frames"].as_u64().unwrap());
        let duration: f64 = report["format"]["duration"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        let expected = value["duration_s"].as_f64().unwrap();
        assert!(
            (duration - expected).abs() < 0.11,
            "duration {duration} vs {expected}"
        );
    }

    async fn video_encoder() -> Option<Encoder> {
        match select_encoder(&encoder_caps().await, VideoFormat::Auto) {
            Ok(encoder) => Some(encoder),
            Err(error) => {
                eprintln!("skipping video test: {error}");
                None
            }
        }
    }

    #[test]
    fn ring_shares_repeated_bytes_and_trims_by_age() {
        let t0 = Instant::now();
        let mut ring = RingState::new();
        let a = png(8, 8, [1, 2, 3]);
        let b = png(8, 8, [9, 9, 9]);
        ring.push(t0, "image/png", a.clone());
        ring.push(t0 + Duration::from_millis(100), "image/png", a.clone());
        ring.push(t0 + Duration::from_millis(200), "image/png", b.clone());
        assert_eq!(ring.bytes, a.len() + b.len());
        assert!(ring.frames[1].repeat);
        assert!(Arc::ptr_eq(&ring.frames[0].bytes, &ring.frames[1].bytes));
        assert!(!ring.frames[2].repeat);
        ring.trim(t0 + Duration::from_millis(250), Duration::from_millis(120));
        assert_eq!(ring.frames.len(), 1);
        assert_eq!(ring.bytes, b.len());
        assert_eq!(ring.dropped, 0, "age-based trimming is not loss");
        ring.trim(t0 + Duration::from_secs(60), Duration::ZERO);
        assert_eq!(ring.frames.len(), 1, "the latest frame is always kept");
    }

    #[test]
    fn slots_follow_a_constant_rate_timeline_and_count_held_frames() {
        let t0 = Instant::now();
        let times = [
            t0,
            t0 + Duration::from_millis(100),
            t0 + Duration::from_millis(350),
        ];
        let slots = plan_slots(&times, t0, t0 + Duration::from_millis(500), 10.0);
        assert_eq!(slots, vec![0, 1, 1, 1, 2]);
        assert_eq!(held_slots(&slots), 2);
        assert_eq!(distinct_slots(&slots), 3);
        assert_eq!(
            plan_slots(&times, t0, t0, 10.0),
            vec![0],
            "a zero span still yields one frame"
        );
    }

    #[test]
    fn coverage_reports_missing_history_and_a_cut_post_roll() {
        let t0 = Instant::now();
        let ms = |value: u64| t0 + Duration::from_millis(value);
        let interval = Duration::from_millis(100);
        let times: Vec<Instant> = (0..10).map(|i| ms(1000 + i * 100)).collect();
        let full = cover(&times, ms(1200), ms(1700), interval, true).unwrap();
        assert_eq!(
            (full.first, full.last, full.start, full.end),
            (2, 7, ms(1200), ms(1700))
        );
        let warming = cover(&times, ms(500), ms(1500), interval, true).unwrap();
        assert_eq!((warming.first, warming.start), (0, times[0]));
        let cut = cover(&times[..5], ms(1200), ms(1900), interval, false).unwrap();
        assert_eq!((cut.last, cut.end), (4, times[4] + interval));
        assert!(cover(&times, t0, ms(900), interval, true).is_none());
    }

    #[test]
    fn canvas_is_even_bounded_and_letterboxes_other_geometry() {
        assert_eq!(canvas_size(64, 48, None), (64, 48));
        assert_eq!(canvas_size(1281, 721, None), (1280, 720));
        assert_eq!(canvas_size(3840, 2160, None), (1920, 1080));
        assert_eq!(canvas_size(100, 50, Some(41)), (40, 20));
        let (fitted, padded) = fit_rgb(RgbImage::from_pixel(32, 32, Rgb([200, 0, 0])), 64, 32);
        assert!(padded);
        assert_eq!(fitted.dimensions(), (64, 32));
        assert_eq!(*fitted.get_pixel(0, 16), Rgb([0, 0, 0]));
        assert!(fitted.get_pixel(32, 16)[0] > 190);
        let (same, padded) = fit_rgb(RgbImage::from_pixel(32, 16, Rgb([1, 1, 1])), 64, 32);
        assert!(!padded);
        assert_eq!(same.dimensions(), (64, 32));
    }

    #[test]
    fn pixel_ratio_respects_tolerance_and_detects_geometry_changes() {
        let base = grid_of(&png(40, 40, [100, 100, 100])).unwrap();
        let noisy = grid_of(&png(40, 40, [110, 95, 100])).unwrap();
        assert_eq!(changed_ratio(&base, &noisy, 24), Some(0.0));
        assert_eq!(changed_ratio(&base, &noisy, 5), Some(1.0));
        let block = grid_of(&png_with_block(40, 40, 20, 4)).unwrap();
        let dark = grid_of(&png(40, 40, [10, 10, 10])).unwrap();
        let ratio = changed_ratio(&dark, &block, 24).unwrap();
        assert!((ratio - 0.05).abs() < 1e-9, "{ratio}");
        let resized = grid_of(&png(41, 40, [100, 100, 100])).unwrap();
        assert_eq!(changed_ratio(&base, &resized, 24), None);
        let large = grid_of(&png(1024, 512, [0, 0, 0])).unwrap();
        assert_eq!(large.size, (256, 128));
    }

    #[test]
    fn filmstrip_outlines_the_trigger_and_labels_signed_offsets() {
        let cells: Vec<Cell> = [(-1.0, false), (0.0, true), (1.0, false)]
            .iter()
            .enumerate()
            .map(|(index, (offset_s, trigger))| Cell {
                bytes: Arc::new(png(64, 48, [(20 + 60 * index) as u8, 40, 40])),
                offset_s: *offset_s,
                trigger: *trigger,
            })
            .collect();
        let sheet = compose_filmstrip(&cells, 1600, StillFormat::Png, 85).unwrap();
        assert_eq!(sheet.mime, "image/png");
        let layout = FilmstripLayout::plan(3, 64, 48, 1600).unwrap();
        assert_eq!((sheet.width, sheet.height), layout.canvas_size());
        assert_eq!((sheet.columns, sheet.rows), (3, 1));
        let image = image::load_from_memory(&sheet.bytes).unwrap().to_rgb8();
        let (x, y) = layout.cell_origin(1);
        assert_eq!(*image.get_pixel(x - 1, y - 1), TRIGGER_COLOR);
        let (x0, y0) = layout.cell_origin(0);
        assert_ne!(*image.get_pixel(x0 - 1, y0 - 1), TRIGGER_COLOR);
        let label_top = y0 + layout.cell_height + 2;
        let lit = (0..layout.cell_width)
            .any(|dx| (0..14).any(|dy| *image.get_pixel(x0 + dx, label_top + dy) == LABEL_COLOR));
        assert!(lit, "the first cell carries a label");
        let jpeg = compose_filmstrip(&cells, 1600, StillFormat::Jpeg, 80).unwrap();
        assert_eq!(jpeg.mime, "image/jpeg");
        assert!(image::load_from_memory(&jpeg.bytes).is_ok());
        assert_eq!(offset_label(-1.46), "-1.5s");
        assert_eq!(offset_label(0.04), "0.0s");
        assert_eq!(offset_label(-0.04), "0.0s");
        assert_eq!(offset_label(0.5), "+0.5s");
        assert_eq!(offset_label(12.3), "+12s");
        assert_eq!(offset_label(-30.0), "-30s");
    }

    #[test]
    fn picks_spread_over_the_window_and_include_the_trigger() {
        let t0 = Instant::now();
        let times: Vec<Instant> = (0..20)
            .map(|i| t0 + Duration::from_millis(i * 100))
            .collect();
        let picks = pick_frames(&times, times[0], times[19], 4);
        assert_eq!(picks, vec![0, 6, 12, 19]);
        let mut with_trigger = picks.clone();
        include_trigger(&mut with_trigger, 9, &times);
        assert_eq!(with_trigger, vec![0, 9, 12, 19]);
        assert_eq!(
            pick_frames(&times[..1], t0, t0 + Duration::from_secs(1), 6),
            vec![0]
        );
    }

    #[test]
    fn options_are_validated_at_registration() {
        let invalid_includes = [
            descriptor("clip", json!({"before": 0, "after": 0})),
            descriptor("clip", json!({"fps": 0})),
            descriptor("clip", json!({"fps": 31})),
            descriptor("clip", json!({"before": -1})),
            descriptor("clip", json!({"quality": 50})),
            descriptor("clip", json!({"format": "gif"})),
            descriptor("clip", json!({"width": 8})),
            descriptor("clip", json!({"before": 60, "after": 60, "fps": 30})),
            descriptor("filmstrip", json!({"frames": 25})),
            descriptor("filmstrip", json!({"frames": 2.5})),
            descriptor("image", json!({"every": 5})),
            descriptor("video", json!({"segment": 10})),
            json!({"domain": "process", "target": {}, "kind": "clip"}),
            json!({"domain": "browser", "target": "tab-1", "kind": "clip"}),
        ];
        for spec in invalid_includes {
            assert!(MediaInclude::parse(&spec).is_err(), "accepted {spec}");
        }
        assert!(MediaInclude::parse(&json!({"kind": "text"}))
            .unwrap()
            .is_none());
        assert!(matches!(
            MediaInclude::parse(&descriptor("clip", json!({}))).unwrap(),
            Some(MediaInclude::Clip(ClipPlan { before, after, .. })) if before == 3.0 && after == 2.0
        ));
        let invalid_sources = [
            descriptor("image", json!({})),
            descriptor("image", json!({"every": 0.01})),
            descriptor("pixels_changed", json!({"ratio": 0})),
            descriptor("pixels_changed", json!({"ratio": 1.5})),
            descriptor("pixels_changed", json!({"tolerance": 300})),
            descriptor("video", json!({"segment": 0})),
            descriptor("video", json!({"segment": 120, "fps": 30})),
            descriptor("video", json!({"every": 1})),
            descriptor("clip", json!({})),
        ];
        for spec in invalid_sources {
            assert!(ObservePlan::parse(&spec).is_err(), "accepted {spec}");
        }
        let mut stills = descriptor("image", json!({"every": 2}));
        stills["initial"] = json!(true);
        stills["follow"] = json!("target");
        assert!(matches!(
            ObservePlan::parse(&stills).unwrap(),
            ObservePlan::Stills(StillsPlan {
                initial: true,
                ..
            })
        ));
        stills["initial"] = Value::Null;
        assert!(matches!(
            ObservePlan::parse(&stills).unwrap(),
            ObservePlan::Stills(StillsPlan {
                initial: false,
                ..
            })
        ));
    }

    #[test]
    fn an_active_capture_cannot_share_a_pinned_sampler() {
        let mut spec = json!({"domain":"browser", "target":{"tab_id":"t"}});
        let pinned = Target::parse(&spec, "image").unwrap();
        spec["follow"] = json!("active");
        let active = Target::parse(&spec, "image").unwrap();
        assert_eq!(active.capture_spec(None, None, None)["follow"], "active");
        assert_ne!(
            canonical(&pinned.media_capture_spec(None)),
            canonical(&active.media_capture_spec(None))
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn active_registrations_share_one_sampler_across_tab_switches() {
        let bound = |tab_id: &str, follow: &str| {
            let spec = json!({
                "domain": "browser",
                "follow": follow,
                "target": {"runtime_id": "R1", "tab_id": tab_id, "_epoch": 2},
            });
            Target::parse(&spec, "image").unwrap()
        };
        let before = bound("tab-1", "active").media_capture_spec(None);
        let after = bound("tab-2", "active").media_capture_spec(None);
        assert_eq!(canonical(&before), canonical(&after));
        assert!(before["target"].get("tab_id").is_none(), "{before}");
        assert_eq!(before["target"]["runtime_id"], "R1");
        assert_eq!(before["target"]["_epoch"], 2);
        assert_eq!(before["follow"], "active");
        assert_ne!(
            canonical(&bound("tab-1", "target").media_capture_spec(None)),
            canonical(&bound("tab-2", "target").media_capture_spec(None)),
            "pinned tabs keep their own samplers"
        );
        let (source, _calls) = changing_source("test-active-share");
        let demand = |cap: Value| Demand {
            cap,
            interval: Duration::from_millis(50),
            retain: Duration::ZERO,
        };
        let first = Lease::acquire(&source, &demand(before));
        let second = Lease::acquire(&source, &demand(after));
        assert!(
            Arc::ptr_eq(&first.sampler, &second.sampler),
            "one capture loop for the one active feed"
        );
        drop((first, second));
    }

    #[test]
    fn sharing_keys_ignore_key_order() {
        let a = json!({"domain": "browser", "target": {"tab_id": "t", "session": "s"}, "kind": "image"});
        let b = json!({"kind": "image", "target": {"session": "s", "tab_id": "t"}, "domain": "browser"});
        assert_eq!(canonical(&a), canonical(&b));
        assert_ne!(canonical(&a), canonical(&json!({"domain": "desktop"})));
    }

    #[tokio::test]
    async fn a_missing_encoder_is_an_explicit_error_and_capability() {
        let caps = probe_encoders(None).await;
        let error = select_encoder(&caps, VideoFormat::Auto).err().unwrap();
        assert!(error.contains("ffmpeg"), "{error}");
        let report = capabilities_from(&caps);
        assert_eq!(report["video"]["available"], false);
        assert!(report["video"]["reason"]
            .as_str()
            .unwrap()
            .contains("ffmpeg"));
        assert_eq!(report["filmstrip"]["available"], true);
        assert_eq!(report["pixels_changed"]["available"], true);
        let broken = probe_encoders(Some(PathBuf::from("/nonexistent/refact-test-ffmpeg"))).await;
        assert!(broken.error.is_some());
        assert!(select_encoder(&broken, VideoFormat::Webm).is_err());
        let only_h264 = EncoderCaps {
            ffmpeg: Some(PathBuf::from("ffmpeg")),
            h264: true,
            ..EncoderCaps::default()
        };
        assert!(select_encoder(&only_h264, VideoFormat::Webm).is_err());
        assert_eq!(
            select_encoder(&only_h264, VideoFormat::Auto).unwrap().codec,
            Codec::H264
        );
        assert_eq!(
            capabilities_from(&only_h264)["video"]["default_format"],
            "mp4"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn samplers_are_shared_per_identity_and_stop_with_the_last_lease() {
        let (source, calls) = changing_source("test-share");
        let demand = |retain_ms: u64| Demand {
            cap: json!({"domain": "browser", "target": {"tab_id": "tab-1"}, "kind": "image", "options": {}}),
            interval: Duration::from_millis(50),
            retain: Duration::from_millis(retain_ms),
        };
        let first = Lease::acquire(&source, &demand(0));
        let second = Lease::acquire(&source, &demand(1000));
        assert!(Arc::ptr_eq(&first.sampler, &second.sampler));
        let (other_source, other_calls) = changing_source("test-share-other");
        let other = Lease::acquire(&other_source, &demand(0));
        assert!(!Arc::ptr_eq(&first.sampler, &other.sampler));
        tokio::time::sleep(Duration::from_millis(500)).await;
        let shared_calls = calls.load(Ordering::SeqCst);
        assert!(
            (4..=14).contains(&shared_calls),
            "one loop at 20 fps, got {shared_calls}"
        );
        assert!(other_calls.load(Ordering::SeqCst) > 0);
        let old = first.sampler.clone();
        drop(first);
        assert!(
            lock(&old.task).is_some(),
            "one lease still holds the sampler"
        );
        drop(second);
        assert!(old.stop.is_cancelled());
        assert!(
            lock(&old.task).is_none(),
            "the capture task was taken and aborted"
        );
        assert_eq!(lock(&old.state).ended.as_deref(), Some("released"));
        tokio::time::sleep(Duration::from_millis(150)).await;
        let settled = calls.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            settled,
            "capture stopped with the last lease"
        );
        let fresh = Lease::acquire(&source, &demand(0));
        assert!(!Arc::ptr_eq(&fresh.sampler, &old));
        drop(other);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn registration_fails_when_the_source_cannot_capture() {
        let source = FrameSource::from_fn("test-failing", |_spec: Value| async {
            Err::<Value, String>("tab-1 is closed".to_string())
        });
        let filmstrip = descriptor("filmstrip", json!({"before": 1}));
        let error = Media::arm_with(source.clone(), &[filmstrip], CancellationToken::new())
            .await
            .err()
            .unwrap();
        assert!(error.contains("tab-1 is closed"), "{error}");
        let error = observe_with(source, &descriptor("image", json!({"every": 1})))
            .await
            .err()
            .unwrap();
        assert!(error.contains("tab-1 is closed"), "{error}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stills_reuse_the_nearest_rolling_frame_or_capture_once() {
        let (source, calls) = changing_source("test-still-ring");
        let strip = descriptor("filmstrip", json!({"before": 0.5, "after": 0.1, "fps": 10}));
        let still = descriptor("image", json!({}));
        let media = Media::arm_with(source, &[strip, still.clone()], CancellationToken::new())
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let from_ring = media.collect(&at_now(still)).await.unwrap();
        assert_eq!(from_ring["source"], "ring");
        assert!(from_ring["offset_ms"].as_i64().unwrap().abs() <= 250);
        assert_eq!(from_ring["width"], 64);
        let before = calls.load(Ordering::SeqCst);
        let sized = media
            .collect(&at_now(descriptor("image", json!({"width": 32}))))
            .await
            .unwrap();
        assert_eq!(sized["source"], "capture");
        assert!(calls.load(Ordering::SeqCst) > before);
        let status = media.status();
        assert_eq!(status["rings"][0]["requested_before"], 0.5);
        assert!(status["rings"][0]["frames"].as_u64().unwrap() >= 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn clips_are_playable_event_centred_videos() {
        if video_encoder().await.is_none() {
            return;
        }
        let (source, _) = changing_source("test-clip-playable");
        let clip = descriptor("clip", json!({"before": 0.6, "after": 0.4, "fps": 10}));
        let media = Media::arm_with(source, &[clip.clone()], CancellationToken::new())
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(900)).await;
        let value = media.collect(&at_now(clip)).await.unwrap();
        assert_eq!(value["kind"], "clip");
        assert!(value["m_type"].as_str().unwrap().starts_with("video/"));
        assert_eq!(value["partial"], false, "{}", value["reason"]);
        assert_eq!(value["available_before"], 0.6);
        assert_eq!(value["available_after"], 0.4);
        assert_eq!(value["frames"], 10);
        assert_eq!(value["audio"], false);
        let captured = value["captured_frames"].as_u64().unwrap();
        let held = value["held_frames"].as_u64().unwrap();
        assert_eq!(captured + held, 10);
        assert!(
            captured >= 6,
            "most slots come from distinct captures, got {captured}"
        );
        assert_playable(&value);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pre_roll_is_not_retroactive_and_stopping_returns_partial_evidence() {
        if video_encoder().await.is_none() {
            return;
        }
        let (source, _) = changing_source("test-clip-partial");
        let clip = descriptor("clip", json!({"before": 2, "after": 0.3, "fps": 10}));
        let media = Media::arm_with(source, &[clip.clone()], CancellationToken::new())
            .await
            .unwrap();
        let early = media.collect(&at_now(clip)).await.unwrap();
        assert!(early["available_before"].as_f64().unwrap() < 1.0);
        assert_eq!(early["partial"], true);
        assert!(early["reason"].as_str().unwrap().contains("pre-roll"));
        assert_playable(&early);

        let (source, _) = changing_source("test-clip-cancel");
        let token = CancellationToken::new();
        let long = descriptor("clip", json!({"before": 0.3, "after": 5, "fps": 10}));
        let media = Media::arm_with(source, &[long.clone()], token.clone())
            .await
            .unwrap();
        let trigger = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            trigger.cancel();
        });
        let started = Instant::now();
        let stopped = media.collect(&at_now(long.clone())).await.unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "stop does not wait for post-roll"
        );
        assert_eq!(stopped["partial"], true);
        assert!(
            stopped["reason"].as_str().unwrap().contains("stopped"),
            "{}",
            stopped["reason"]
        );
        assert!(stopped["available_after"].as_f64().unwrap() < 1.0);
        assert_playable(&stopped);
        assert!(
            media.collect(&at_now(long)).await.is_err(),
            "a stopped subscription collects nothing"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn filmstrips_collect_a_labelled_composite_around_the_event() {
        let (source, _) = changing_source("test-filmstrip");
        let strip = descriptor(
            "filmstrip",
            json!({"before": 0.5, "after": 0.2, "frames": 4, "fps": 10, "format": "png"}),
        );
        let media = Media::arm_with(source, &[strip.clone()], CancellationToken::new())
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(700)).await;
        let value = media.collect(&at_now(strip)).await.unwrap();
        assert_eq!(value["kind"], "filmstrip");
        assert_eq!(value["m_type"], "image/png");
        let frames = value["frames"].as_array().unwrap();
        assert!((2..=4).contains(&frames.len()), "{} cells", frames.len());
        assert_eq!(
            frames
                .iter()
                .filter(|frame| frame["trigger"] == true)
                .count(),
            1
        );
        assert!(frames.first().unwrap()["offset_ms"].as_i64().unwrap() < 0);
        let image = image::load_from_memory(&decode_content(&value))
            .unwrap()
            .to_rgb8();
        assert_eq!(u64::from(image.width()), value["width"].as_u64().unwrap());
        assert_eq!(u64::from(image.height()), value["height"].as_u64().unwrap());
        let layout = FilmstripLayout::plan(frames.len(), 64, 48, FILMSTRIP_MAX_SIDE).unwrap();
        assert_eq!((image.width(), image.height()), layout.canvas_size());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn image_sources_sample_on_their_interval_and_release_on_drop() {
        let (source, calls) = changing_source("test-stills");
        let mut spec = descriptor("image", json!({"every": 0.2}));
        spec["initial"] = json!(true);
        let mut observer = observe_with(source, &spec).await.unwrap();
        let wait = Duration::from_secs(2);
        let first = tokio::time::timeout(wait, observer.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first["kind"], "image");
        assert_eq!(first["index"], 0);
        assert_eq!(first["m_type"], "image/png");
        let second = tokio::time::timeout(wait, observer.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(second["index"], 1);
        let spacing = second["at_ms"].as_i64().unwrap() - first["at_ms"].as_i64().unwrap();
        assert!(
            spacing >= 140,
            "stills arrive about every 200 ms, got {spacing} ms"
        );
        let third = tokio::time::timeout(wait, observer.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(third["index"], 2);
        assert!(
            calls.load(Ordering::SeqCst) <= 6,
            "no capture beyond the requested rate"
        );
        drop(observer);
        tokio::time::sleep(Duration::from_millis(150)).await;
        let settled = calls.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            settled,
            "dropping the observer stops capture"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pixel_sources_fire_only_on_visual_change() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let source = FrameSource::from_fn("test-pixels", move |_spec: Value| {
            let call = counter.fetch_add(1, Ordering::SeqCst);
            let bytes = if call < 5 {
                png(80, 60, [10, 10, 10])
            } else {
                png_with_block(80, 60, 40, 30)
            };
            async move { Ok::<Value, String>(capture_value(&bytes)) }
        });
        let spec = descriptor("pixels_changed", json!({"ratio": 0.1, "fps": 20}));
        let mut observer = observe_with(source, &spec).await.unwrap();
        let item = tokio::time::timeout(Duration::from_secs(3), observer.recv())
            .await
            .expect("a change is reported")
            .expect("the source is still running");
        assert_eq!(item["kind"], "pixels_changed");
        assert_eq!(item["index"], 0);
        assert_eq!(item["ratio"], 0.25);
        assert_eq!(item["geometry_changed"], false);
        assert!(item["baseline_at_ms"].as_i64().unwrap() < item["at_ms"].as_i64().unwrap());
        let quiet = tokio::time::timeout(Duration::from_millis(500), observer.recv()).await;
        assert!(quiet.is_err(), "identical frames are not new changes");
        observer.finish();
        let end = tokio::time::timeout(Duration::from_secs(2), observer.recv())
            .await
            .unwrap();
        assert!(end.is_none());
        assert_eq!(observer.end_reason().as_deref(), Some("finished"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn video_sources_emit_playable_segments_and_a_final_partial_one() {
        if video_encoder().await.is_none() {
            return;
        }
        let (source, _) = changing_source("test-video-segments");
        let spec = descriptor("video", json!({"segment": 1.0, "fps": 10}));
        let mut observer = observe_with(source, &spec).await.unwrap();
        let first = tokio::time::timeout(Duration::from_secs(10), observer.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first["kind"], "video");
        assert_eq!(first["index"], 0);
        assert_eq!(first["partial"], false, "{}", first["reason"]);
        assert_eq!(first["final"], false);
        assert_eq!(first["frames"], 10);
        assert_eq!(first["skipped_segments"], 0);
        assert!(first["end_ms"].as_i64().unwrap() > first["start_ms"].as_i64().unwrap());
        assert_playable(&first);
        tokio::time::sleep(Duration::from_millis(300)).await;
        observer.finish();
        let mut rest = Vec::new();
        while let Some(item) = tokio::time::timeout(Duration::from_secs(10), observer.recv())
            .await
            .unwrap()
        {
            rest.push(item);
        }
        let last = rest.last().expect("a final segment after finish");
        assert_eq!(last["final"], true);
        assert_eq!(last["partial"], true);
        assert!(last["duration_s"].as_f64().unwrap() < 1.0);
        let previous_end = if rest.len() >= 2 {
            rest[rest.len() - 2]["end_ms"].clone()
        } else {
            first["end_ms"].clone()
        };
        assert_eq!(last["start_ms"], previous_end, "segments are contiguous");
        assert_playable(last);
        assert_eq!(observer.end_reason().as_deref(), Some("finished"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelling_a_registration_stops_its_rolling_history() {
        let (source, calls) = changing_source("test-media-cancel");
        let token = CancellationToken::new();
        let strip = descriptor("filmstrip", json!({"before": 1, "fps": 20}));
        let media = Media::arm_with(source, &[strip.clone()], token.clone())
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(calls.load(Ordering::SeqCst) >= 2);
        token.cancel();
        tokio::time::sleep(Duration::from_millis(150)).await;
        let settled = calls.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(calls.load(Ordering::SeqCst), settled);
        assert!(media.collect(&at_now(strip)).await.is_err());
        assert_eq!(media.status()["rings"].as_array().unwrap().len(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn engine_shutdown_interrupts_waiting_samplers_and_ends_sources() {
        let shutdown = CancellationToken::new();
        let (source, calls) = changing_source("test-shutdown");
        let source = source.with_shutdown(shutdown.clone());
        let slow = descriptor("image", json!({"every": 30, "width": 32}));
        let mut observer = observe_with(source.clone(), &slow).await.unwrap();
        let strip = descriptor("filmstrip", json!({"before": 1, "fps": 2}));
        let media = Media::arm_with(source, &[strip], CancellationToken::new())
            .await
            .unwrap();
        shutdown.cancel();
        let end = tokio::time::timeout(Duration::from_secs(2), observer.recv())
            .await
            .expect("a 30 s sampler stops waiting at shutdown");
        assert!(end.is_none());
        let reason = observer.end_reason().unwrap();
        assert!(reason.contains("engine shutdown"), "{reason}");
        let settled = calls.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(calls.load(Ordering::SeqCst), settled);
        let ended = media.status()["rings"][0]["ended"].clone();
        assert_eq!(ended, "engine shutdown");
    }
}
