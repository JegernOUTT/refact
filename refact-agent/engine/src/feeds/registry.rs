//! Chat feed registry: named subscriptions, matching, aggregation, journals,
//! reader cursors, wake policy and lifecycle. Sources, media capture and chat
//! delivery live in sibling modules and are reached through [`FeedHost`].
//!
//! Locking: the registry map lock is taken before a feed lock, never the
//! reverse. No lock is held across an `.await`. Envelopes are queued to the
//! per-feed delivery task under the feed lock so their order matches state
//! changes; attachments, cancellation and host release run after unlocking.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use regex::Regex;
use serde_json::{json, Map, Value};
use tokio::sync::{mpsc, watch, Notify};
use tokio::task::JoinHandle;
use tokio::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

use crate::app_state::AppState;

const MAX_ENDED_FEEDS_PER_CHAT: usize = 32;
const MAX_BUFFER: usize = 4096;
const MAX_READ_LIMIT: usize = 500;
const DEFAULT_READ_LIMIT: usize = 20;
const DEFAULT_LIST_ITEMS: usize = 20;
const MAX_ARMING_BUFFER: usize = 1024;
const MAX_DATA_BYTES: usize = 256 * 1024;
/// Decoded bytes of one media part (a finished clip fits).
pub(super) const MAX_PART_BYTES: usize = 32 * 1024 * 1024;
/// Decoded media bytes retained per feed; the newest item always keeps its media.
const MAX_FEED_MEDIA_BYTES: usize = 64 * 1024 * 1024;
const MAX_FEED_DATA_BYTES: usize = 16 * 1024 * 1024;
const MAX_DELIVERY_QUEUE: usize = 2048;
/// Encoded bytes waiting in one feed's delivery queue.
const MAX_QUEUE_BYTES: usize = 128 * 1024 * 1024;
const MAX_GAPS: usize = 64;
const MAX_GROUPS: usize = 4096;
const REPEAT_COALESCE: Duration = Duration::from_millis(250);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(60);
const ATTACH_CANCEL_GRACE: Duration = Duration::from_secs(5);
const WORKER_ABORT_GRACE: Duration = Duration::from_secs(5);
const MAX_NAME_LEN: usize = 128;
const SUMMARY_LEN: usize = 200;

const OPTION_KEYS: &[&str] = &[
    "fields",
    "initial",
    "debounce",
    "max_wait",
    "throttle",
    "dedupe",
    "group_by",
    "batch",
    "batch_size",
    "chat",
    "model",
    "wake_at",
    "push",
    "cooldown",
    "context",
    "duration",
    "max_events",
    "scope",
    "follow",
    "buffer",
    "overflow",
    "origin",
];
/// Options `update` may change. Sources, captures, projections and lifetime
/// binding need `replace=True` and a new id.
const UPDATE_KEYS: &[&str] = &[
    "debounce",
    "max_wait",
    "throttle",
    "dedupe",
    "group_by",
    "batch",
    "batch_size",
    "chat",
    "model",
    "wake_at",
    "push",
    "cooldown",
    "context",
    "duration",
    "max_events",
    "buffer",
    "overflow",
    "origin",
];
const FILTER_KEYS: &[&str] = &[
    "level",
    "contains",
    "regex",
    "status",
    "method",
    "pattern",
    "url",
    "resource_type",
    "phase",
];
const VOLATILE_KEYS: &[&str] = &[
    "ts",
    "time",
    "timestamp",
    "at_ms",
    "observed_at_ms",
    "request_id",
    "id",
    "seq",
];
const TEXT_KEYS: &[&str] = &["text", "message", "line", "url", "summary"];
const RESERVED_OBS_KEYS: &[&str] = &[
    "kind",
    "summary",
    "data",
    "fingerprint",
    "group",
    "observed_at_ms",
    "origin",
    "prefiltered",
    "parts",
    "sample",
    "failed",
];
const DOMAINS: &[&str] = &["browser", "desktop", "process", "timer", "channel"];
const INCLUDE_DOMAINS: &[&str] = &["browser", "desktop", "process"];
/// Capture kinds the media layer implements for `include`.
const INCLUDE_KINDS: &[&str] = &["image", "clip", "filmstrip"];
const PART_STATES: &[&str] = &[
    "pending",
    "collecting",
    "ready",
    "failed",
    "partial",
    "cancelled",
    "unavailable",
    "expired",
];
const TERMINAL_PART_STATES: &[&str] = &[
    "ready",
    "failed",
    "partial",
    "cancelled",
    "unavailable",
    "expired",
];

fn lk<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Result of handing an observation to a feed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Published {
    /// Accepted as a new logical item with this sequence number.
    Accepted(u64),
    /// Folded into an existing item as a dedupe repeat.
    Folded(u64),
    /// Held by debounce/throttle, or buffered while the feed is arming.
    Pending,
    /// Rejected by source filters, origin or a state predicate.
    Filtered,
    /// The feed is paused; nothing was matched.
    Paused,
    /// The feed is draining after its end; keep feeding media, nothing is admitted.
    Ending,
    /// The feed has ended. Source workers exit when their cancel token fires.
    Ended,
    /// No such feed in that chat.
    Unknown,
}

impl Published {
    fn label(&self) -> String {
        match self {
            Published::Accepted(seq) => format!("accepted:{seq}"),
            Published::Folded(seq) => format!("folded:{seq}"),
            Published::Pending => "pending".to_string(),
            Published::Filtered => "filtered".to_string(),
            Published::Paused => "paused".to_string(),
            Published::Ending => "ending".to_string(),
            Published::Ended => "ended".to_string(),
            Published::Unknown => "unknown".to_string(),
        }
    }
}

/// Per-feed bridge to sources, media and delivery. Production uses
/// [`AppHost`]; tests substitute a recorder.
#[async_trait]
pub(crate) trait FeedHost: Send + Sync + 'static {
    /// Install media history (non-empty `include`) and source workers. Only
    /// called for new registrations that have an external source or include.
    async fn arm(
        &self,
        spec: Value,
        cancel: CancellationToken,
        finish: CancellationToken,
        media_cancel: CancellationToken,
    ) -> Result<Option<JoinHandle<()>>, String>;
    /// Produce one `include` part for an accepted item.
    async fn attach(
        &self,
        seq: u64,
        part_id: String,
        request: Value,
        item: Value,
        cancel: CancellationToken,
    ) -> Result<Value, String>;
    /// Hand an envelope to chat delivery. Called in order, one at a time.
    async fn deliver(&self, spec: Value, envelope: Value);
    fn result_context(&self, spec: &Value, items: &[Value], status: &Value);
    /// Drop media history. Idempotent.
    fn release_media(&self);
    /// Engine shutdown: owned tasks stop and queued envelopes are dropped.
    fn shutdown(&self) -> CancellationToken;
    /// The delivery queue drained after the feed's final release; lets idle
    /// cleanup re-check `has_live`.
    async fn drained(&self);
}

/// Creates per-feed hosts and reaches parent-module services.
#[async_trait]
pub(crate) trait HostFactory: Send + Sync {
    async fn host(&self, chat_id: &str, id: &str) -> Result<Arc<dyn FeedHost>, String>;
    async fn media_capabilities(&self) -> Value;
    async fn cancel_wakes(&self, chat_id: &str, id: &str);
}

/// Production host: delivery owner captured at registration, bound include
/// requests and this feed's media history.
pub(crate) struct AppHost {
    app: AppState,
    owner: super::delivery::FeedOwner,
    chat_id: String,
    id: String,
    media: Mutex<Option<Arc<super::media::Media>>>,
    bound: Mutex<HashMap<String, Value>>,
}

#[async_trait]
impl FeedHost for AppHost {
    async fn arm(
        &self,
        spec: Value,
        cancel: CancellationToken,
        finish: CancellationToken,
        media_cancel: CancellationToken,
    ) -> Result<Option<JoinHandle<()>>, String> {
        let includes: Vec<Value> = spec
            .get("include")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        if !includes.is_empty() {
            let bound = super::bind_includes(&self.app, &self.chat_id, &includes).await?;
            if bound.len() != includes.len() {
                return Err("include binding returned a different number of captures".to_string());
            }
            let media =
                super::media::Media::arm(&self.app, &self.chat_id, &bound, media_cancel).await?;
            let mut map = HashMap::new();
            for (inc, b) in includes.iter().zip(bound.into_iter()) {
                let part_id = inc
                    .get("part_id")
                    .and_then(|p| p.as_str())
                    .unwrap_or("")
                    .to_string();
                let mut b = b;
                if let Value::Object(m) = &mut b {
                    m.insert("part_id".to_string(), json!(part_id));
                }
                map.insert(part_id, b);
            }
            *lk(&self.bound) = map;
            *lk(&self.media) = Some(Arc::new(media));
        }
        if !has_external_source(&spec) {
            return Ok(None);
        }
        match super::arm(
            self.app.clone(),
            self.chat_id.clone(),
            self.id.clone(),
            spec,
            cancel,
            finish,
        )
        .await
        {
            Ok(handle) => Ok(Some(handle)),
            Err(e) => {
                self.release_media();
                Err(e)
            }
        }
    }

    async fn attach(
        &self,
        seq: u64,
        part_id: String,
        request: Value,
        item: Value,
        cancel: CancellationToken,
    ) -> Result<Value, String> {
        let media = lk(&self.media).clone();
        let Some(media) = media else {
            return Err("media history is not available for this feed".to_string());
        };
        let request = lk(&self.bound).get(&part_id).cloned().unwrap_or(request);
        let (app, chat_id, id) = (self.app.clone(), self.chat_id.clone(), self.id.clone());
        super::attach(app, chat_id, id, seq, part_id, request, item, media, cancel).await
    }

    async fn deliver(&self, spec: Value, envelope: Value) {
        super::deliver(
            &self.app,
            &self.owner,
            &self.chat_id,
            &self.id,
            &spec,
            &envelope,
        )
        .await;
    }

    fn result_context(&self, spec: &Value, items: &[Value], status: &Value) {
        super::delivery::buffer_result(
            &self.app,
            &self.owner,
            &self.chat_id,
            &self.id,
            spec,
            items,
            status,
        );
    }

    fn release_media(&self) {
        let media = lk(&self.media).take();
        drop(media);
        lk(&self.bound).clear();
    }

    fn shutdown(&self) -> CancellationToken {
        self.app.gcx.shutdown.clone()
    }

    async fn drained(&self) {
        let Some(session) = self.app.chat.sessions.committed_session(&self.chat_id) else {
            return;
        };
        let notify = session.lock().await.state_changed.clone();
        notify.notify_waiters();
    }
}

struct AppHostFactory<'a> {
    app: &'a AppState,
}

#[async_trait]
impl<'a> HostFactory for AppHostFactory<'a> {
    async fn host(&self, chat_id: &str, id: &str) -> Result<Arc<dyn FeedHost>, String> {
        let owner = super::delivery::FeedOwner::capture(self.app, chat_id).await?;
        Ok(Arc::new(AppHost {
            app: self.app.clone(),
            owner,
            chat_id: chat_id.to_string(),
            id: id.to_string(),
            media: Mutex::new(None),
            bound: Mutex::new(HashMap::new()),
        }))
    }

    async fn media_capabilities(&self) -> Value {
        super::media::capabilities().await
    }

    async fn cancel_wakes(&self, chat_id: &str, id: &str) {
        super::delivery::cancel_wakes(self.app, chat_id, id).await;
    }
}

fn has_external_source(spec: &Value) -> bool {
    spec.get("sources")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter().any(|s| {
                let d = s.get("domain").and_then(|d| d.as_str()).unwrap_or("");
                d != "timer" && d != "channel"
            })
        })
        .unwrap_or(false)
}

/// Registration calls the host's `arm` for any external source or capture.
fn needs_arm(spec: &Value) -> bool {
    let include = spec
        .get("include")
        .and_then(|v| v.as_array())
        .map(|a| !a.is_empty())
        .unwrap_or(false);
    include || has_external_source(spec)
}

// ---------------------------------------------------------------------------
// Options
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Opts {
    fields: Option<Vec<String>>,
    initial: bool,
    debounce: f64,
    max_wait: Option<f64>,
    throttle: f64,
    dedupe: f64,
    group_by: Option<Vec<String>>,
    batch: f64,
    batch_size: usize,
    chat: String,
    model: String,
    wake_at: String,
    push: String,
    cooldown: f64,
    context: String,
    duration: Option<f64>,
    max_events: Option<u64>,
    scope: String,
    follow: String,
    buffer: usize,
    overflow: String,
    origin: String,
}

impl Default for Opts {
    fn default() -> Self {
        Opts {
            fields: None,
            initial: false,
            debounce: 0.0,
            max_wait: None,
            throttle: 0.0,
            dedupe: 0.0,
            group_by: None,
            batch: 0.0,
            batch_size: 20,
            chat: "thread".to_string(),
            model: "next".to_string(),
            wake_at: "first".to_string(),
            push: "append".to_string(),
            cooldown: 10.0,
            context: "auto".to_string(),
            duration: None,
            max_events: None,
            scope: "chat".to_string(),
            follow: "target".to_string(),
            buffer: 128,
            overflow: "drop_oldest".to_string(),
            origin: "any".to_string(),
        }
    }
}

fn opt_num(key: &str, v: &Value) -> Result<f64, String> {
    let n = v
        .as_f64()
        .ok_or_else(|| format!("'{key}' must be a number of seconds"))?;
    if !n.is_finite() || n < 0.0 {
        return Err(format!("'{key}' must be a finite number >= 0, got {n}"));
    }
    Ok(n)
}

fn opt_pos(key: &str, v: &Value) -> Result<f64, String> {
    let n = opt_num(key, v)?;
    if n <= 0.0 {
        return Err(format!("'{key}' must be > 0"));
    }
    Ok(n)
}

fn opt_count(key: &str, v: &Value, max: u64) -> Result<u64, String> {
    let n = v
        .as_u64()
        .ok_or_else(|| format!("'{key}' must be a positive integer"))?;
    if n == 0 || n > max {
        return Err(format!("'{key}' must be between 1 and {max}, got {n}"));
    }
    Ok(n)
}

fn opt_enum(key: &str, v: &Value, allowed: &[&str]) -> Result<String, String> {
    let s = v
        .as_str()
        .ok_or_else(|| format!("'{key}' must be one of {}", allowed.join(", ")))?;
    if !allowed.contains(&s) {
        return Err(format!(
            "'{key}' must be one of {}, got '{s}'",
            allowed.join(", ")
        ));
    }
    Ok(s.to_string())
}

fn opt_names(key: &str, v: &Value) -> Result<Vec<String>, String> {
    let list: Vec<&Value> = match v {
        Value::String(_) => vec![v],
        Value::Array(a) => a.iter().collect(),
        _ => return Err(format!("'{key}' must be a list of field names")),
    };
    if list.is_empty() || list.len() > 64 {
        return Err(format!("'{key}' must name between 1 and 64 fields"));
    }
    let mut out = Vec::new();
    for item in list {
        match item.as_str() {
            Some(s) if !s.trim().is_empty() => out.push(s.trim().to_string()),
            _ => return Err(format!("'{key}' entries must be non-empty strings")),
        }
    }
    Ok(out)
}

fn enum_or(key: &str, v: &Value, default: &str, allowed: &[&str]) -> Result<String, String> {
    if v.is_null() {
        return Ok(default.to_string());
    }
    opt_enum(key, v, allowed)
}

fn num_or(key: &str, v: &Value, default: f64) -> Result<f64, String> {
    if v.is_null() {
        return Ok(default);
    }
    opt_num(key, v)
}

fn pos_opt(key: &str, v: &Value) -> Result<Option<f64>, String> {
    if v.is_null() {
        return Ok(None);
    }
    opt_pos(key, v).map(Some)
}

fn names_opt(key: &str, v: &Value) -> Result<Option<Vec<String>>, String> {
    if v.is_null() {
        return Ok(None);
    }
    opt_names(key, v).map(Some)
}

/// Apply `args` options onto `opts`. A JSON null restores the default.
fn apply_options(opts: &mut Opts, args: &Map<String, Value>) -> Result<(), String> {
    let d = Opts::default();
    for (key, v) in args.iter() {
        let k = key.as_str();
        match k {
            "fields" => opts.fields = names_opt(k, v)?,
            "group_by" => opts.group_by = names_opt(k, v)?,
            "initial" => {
                opts.initial = match v {
                    Value::Null => d.initial,
                    Value::Bool(b) => *b,
                    _ => return Err("'initial' must be true or false".to_string()),
                }
            }
            "debounce" => opts.debounce = num_or(k, v, d.debounce)?,
            "throttle" => opts.throttle = num_or(k, v, d.throttle)?,
            "dedupe" => opts.dedupe = num_or(k, v, d.dedupe)?,
            "batch" => opts.batch = num_or(k, v, d.batch)?,
            "cooldown" => opts.cooldown = num_or(k, v, d.cooldown)?,
            "max_wait" => opts.max_wait = pos_opt(k, v)?,
            "duration" => opts.duration = pos_opt(k, v)?,
            "max_events" => {
                opts.max_events = if v.is_null() {
                    None
                } else {
                    Some(opt_count(k, v, u64::MAX)?)
                }
            }
            "batch_size" => {
                let max = usize::MAX as u64;
                opts.batch_size = if v.is_null() {
                    d.batch_size
                } else {
                    opt_count(k, v, max)? as usize
                }
            }
            "buffer" => {
                let max = MAX_BUFFER as u64;
                opts.buffer = if v.is_null() {
                    d.buffer
                } else {
                    opt_count(k, v, max)? as usize
                }
            }
            "chat" => opts.chat = enum_or(k, v, &d.chat, &["thread", "latest", "each", "off"])?,
            "model" => opts.model = enum_or(k, v, &d.model, &["off", "next", "wake"])?,
            "wake_at" => opts.wake_at = enum_or(k, v, &d.wake_at, &["first", "complete"])?,
            "push" => {
                if v.as_str() == Some("preempt") {
                    return Err(
                        "'push' cannot be 'preempt' for feeds; use 'append' or 'when_idle'"
                            .to_string(),
                    );
                }
                opts.push = enum_or(k, v, &d.push, &["append", "when_idle"])?
            }
            "context" => {
                opts.context = enum_or(k, v, &d.context, &["text", "auto", "images", "video"])?
            }
            "scope" => opts.scope = enum_or(k, v, &d.scope, &["run", "turn", "chat"])?,
            "follow" => opts.follow = enum_or(k, v, &d.follow, &["target", "document", "active"])?,
            "overflow" => {
                opts.overflow = enum_or(k, v, &d.overflow, &["drop_oldest", "latest", "stop"])?
            }
            "origin" => opts.origin = enum_or(k, v, &d.origin, &["any", "human", "agent"])?,
            _ => {}
        }
    }
    Ok(())
}

/// Cross-option checks. `explicit` holds the option keys given in this call.
fn validate_opts(opts: &Opts, explicit: &[String]) -> Result<(), String> {
    let given = |key: &str| explicit.iter().any(|k| k == key);
    if opts.chat == "off" && opts.model == "wake" {
        return Err(concat!(
            "chat='off' with model='wake' would be an invisible trigger; ",
            "show it in chat or use model='next' or 'off'"
        )
        .to_string());
    }
    if opts.model != "wake" {
        for key in ["wake_at", "push", "cooldown"] {
            if given(key) {
                return Err(format!("'{key}' only applies with model='wake'"));
            }
        }
    }
    if let Some(mw) = opts.max_wait {
        if opts.debounce <= 0.0 {
            return Err("'max_wait' needs debounce > 0".to_string());
        }
        if mw < opts.debounce {
            return Err(format!(
                "'max_wait' ({mw}) must be at least debounce ({})",
                opts.debounce
            ));
        }
    }
    if given("batch_size") && opts.batch <= 0.0 {
        return Err("'batch_size' needs batch > 0".to_string());
    }
    Ok(())
}

fn opts_json(o: &Opts) -> Value {
    let mut m = Map::new();
    m.insert("fields".into(), json!(o.fields));
    m.insert("initial".into(), json!(o.initial));
    m.insert("debounce".into(), json!(o.debounce));
    m.insert("max_wait".into(), json!(o.max_wait));
    m.insert("throttle".into(), json!(o.throttle));
    m.insert("dedupe".into(), json!(o.dedupe));
    m.insert("group_by".into(), json!(o.group_by));
    m.insert("batch".into(), json!(o.batch));
    m.insert("batch_size".into(), json!(o.batch_size));
    m.insert("chat".into(), json!(o.chat));
    m.insert("model".into(), json!(o.model));
    m.insert("wake_at".into(), json!(o.wake_at));
    m.insert("push".into(), json!(o.push));
    m.insert("cooldown".into(), json!(o.cooldown));
    m.insert("context".into(), json!(o.context));
    m.insert("duration".into(), json!(o.duration));
    m.insert("max_events".into(), json!(o.max_events));
    m.insert("scope".into(), json!(o.scope));
    m.insert("follow".into(), json!(o.follow));
    m.insert("buffer".into(), json!(o.buffer));
    m.insert("overflow".into(), json!(o.overflow));
    m.insert("origin".into(), json!(o.origin));
    Value::Object(m)
}

// ---------------------------------------------------------------------------
// Sources and generic filters
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum StatusMatch {
    Code(u64),
    Range(u64, u64),
}

impl StatusMatch {
    fn matches(&self, code: u64) -> bool {
        match self {
            StatusMatch::Code(c) => *c == code,
            StatusMatch::Range(a, b) => *a <= code && code <= *b,
        }
    }
}

#[derive(Clone, Debug)]
enum UrlPattern {
    Re(Regex),
    Exact(String),
}

impl UrlPattern {
    fn matches(&self, url: &str) -> bool {
        match self {
            UrlPattern::Re(re) => re.is_match(url),
            UrlPattern::Exact(s) => url == s || (s.starts_with('/') && url_path(url) == s),
        }
    }
}

fn url_path(url: &str) -> &str {
    let rest = match url.find("://") {
        Some(i) => &url[i + 3..],
        None => url,
    };
    let Some(start) = rest.find('/') else {
        return "/";
    };
    let path = &rest[start..];
    let end = path.find(['?', '#']).unwrap_or(path.len());
    &path[..end]
}

/// `re:<regex>` searches; a pattern with `*` or `{a,b}` is a full-URL glob
/// (`**` crosses `/`, `*` does not); anything else is an exact URL or path.
fn url_pattern(pattern: &str) -> Result<UrlPattern, String> {
    if let Some(re) = pattern.strip_prefix("re:") {
        return Regex::new(re)
            .map(UrlPattern::Re)
            .map_err(|e| format!("invalid pattern regex: {e}"));
    }
    if !pattern.contains('*') && !pattern.contains('{') {
        return Ok(UrlPattern::Exact(pattern.to_string()));
    }
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::from("^");
    let mut in_group = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '*' && chars.get(i + 1) == Some(&'*') {
            out.push_str(".*");
            i += 1;
        } else if c == '*' {
            out.push_str("[^/]*");
        } else if c == '{' && !in_group {
            out.push_str("(?:");
            in_group = true;
        } else if c == '}' && in_group {
            out.push(')');
            in_group = false;
        } else if c == ',' && in_group {
            out.push('|');
        } else {
            out.push_str(&regex::escape(&c.to_string()));
        }
        i += 1;
    }
    if in_group {
        return Err(format!("unbalanced '{{' in pattern '{pattern}'"));
    }
    out.push('$');
    Regex::new(&out)
        .map(UrlPattern::Re)
        .map_err(|e| format!("invalid pattern '{pattern}': {e}"))
}

fn str_list(key: &str, v: &Value) -> Result<Vec<String>, String> {
    let bad = || format!("'{key}' must be a string or a non-empty list of strings");
    match v {
        Value::String(s) => Ok(vec![s.clone()]),
        Value::Array(a) if !a.is_empty() => a
            .iter()
            .map(|x| x.as_str().map(str::to_string).ok_or_else(bad))
            .collect(),
        _ => Err(bad()),
    }
}

fn norm_level(s: &str) -> String {
    let l = s.trim().to_ascii_lowercase();
    match l.as_str() {
        "warn" => "warning".to_string(),
        "err" => "error".to_string(),
        _ => l,
    }
}

fn parse_status(v: &Value) -> Result<Vec<StatusMatch>, String> {
    let bad = "'status' must be a code, a class like '5xx', a range like '400-499' or a list";
    let items: Vec<&Value> = match v {
        Value::Array(a) if !a.is_empty() => a.iter().collect(),
        Value::Array(_) => return Err(bad.to_string()),
        other => vec![other],
    };
    let mut out = Vec::new();
    for it in items {
        if let Some(n) = it.as_u64() {
            out.push(StatusMatch::Code(n));
            continue;
        }
        let s = it.as_str().ok_or(bad)?.trim().to_ascii_lowercase();
        let invalid = || format!("invalid status '{s}'");
        if s.len() == 3 && s.ends_with("xx") {
            let d: u64 = s[..1].parse().map_err(|_| invalid())?;
            if !(1..=5).contains(&d) {
                return Err(invalid());
            }
            out.push(StatusMatch::Range(d * 100, d * 100 + 99));
        } else if let Some((a, b)) = s.split_once('-') {
            let a: u64 = a.trim().parse().map_err(|_| invalid())?;
            let b: u64 = b.trim().parse().map_err(|_| invalid())?;
            if a > b {
                return Err(invalid());
            }
            out.push(StatusMatch::Range(a, b));
        } else {
            let n: u64 = s.parse().map_err(|_| invalid())?;
            out.push(StatusMatch::Code(n));
        }
    }
    Ok(out)
}

/// Generic filters taken from source options. A filter whose field is
/// missing from the observation's data does not match.
#[derive(Clone, Debug, Default)]
struct Filters {
    levels: Option<Vec<String>>,
    contains: Option<Vec<String>>,
    regex: Option<Regex>,
    status: Option<Vec<StatusMatch>>,
    methods: Option<Vec<String>>,
    pattern: Option<UrlPattern>,
    resource_types: Option<Vec<String>>,
    phases: Option<Vec<String>>,
}

fn parse_filters(options: &Map<String, Value>) -> Result<Filters, String> {
    let mut f = Filters::default();
    let get = |k: &str| options.get(k).filter(|v| !v.is_null());
    if let Some(v) = get("level") {
        f.levels = Some(
            str_list("level", v)?
                .iter()
                .map(|s| norm_level(s))
                .collect(),
        );
    }
    if let Some(v) = get("contains") {
        f.contains = Some(str_list("contains", v)?);
    }
    if let Some(v) = get("regex") {
        let s = v.as_str().ok_or("'regex' must be a string")?;
        f.regex = Some(Regex::new(s).map_err(|e| format!("invalid regex: {e}"))?);
    }
    if let Some(v) = get("status") {
        f.status = Some(parse_status(v)?);
    }
    if let Some(v) = get("method") {
        f.methods = Some(str_list("method", v)?);
    }
    if get("pattern").is_some() && get("url").is_some() {
        return Err("give either 'pattern' or 'url', not both".to_string());
    }
    if let Some(v) = get("pattern").or_else(|| get("url")) {
        let s = v
            .as_str()
            .ok_or("'pattern' must be a URL, glob or 're:' regex string")?;
        f.pattern = Some(url_pattern(s)?);
    }
    if let Some(v) = get("resource_type") {
        f.resource_types = Some(str_list("resource_type", v)?);
    }
    if let Some(v) = get("phase") {
        f.phases = Some(str_list("phase", v)?);
    }
    Ok(f)
}

fn field_str<'a>(data: &'a Value, key: &str) -> Option<&'a str> {
    data.get(key).and_then(|v| v.as_str())
}

fn status_code(v: &Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
}

fn any_eq(list: &[String], value: Option<&str>, fold_case: bool) -> bool {
    let Some(value) = value else {
        return false;
    };
    list.iter().any(|x| {
        if fold_case {
            x.eq_ignore_ascii_case(value)
        } else {
            x == value
        }
    })
}

impl Filters {
    fn matches(&self, data: &Value, summary: Option<&str>) -> bool {
        if let Some(levels) = &self.levels {
            let level = field_str(data, "level").map(norm_level);
            if !any_eq(levels, level.as_deref(), false) {
                return false;
            }
        }
        if let Some(methods) = &self.methods {
            if !any_eq(methods, field_str(data, "method"), true) {
                return false;
            }
        }
        if let Some(types) = &self.resource_types {
            if !any_eq(types, field_str(data, "resource_type"), true) {
                return false;
            }
        }
        if let Some(phases) = &self.phases {
            if !any_eq(phases, field_str(data, "phase"), false) {
                return false;
            }
        }
        if let Some(statuses) = &self.status {
            let Some(code) = data.get("status").and_then(status_code) else {
                return false;
            };
            if !statuses.iter().any(|s| s.matches(code)) {
                return false;
            }
        }
        if let Some(p) = &self.pattern {
            let Some(url) = field_str(data, "url") else {
                return false;
            };
            if !p.matches(url) {
                return false;
            }
        }
        if self.contains.is_none() && self.regex.is_none() {
            return true;
        }
        let mut texts: Vec<&str> = TEXT_KEYS
            .iter()
            .filter_map(|k| field_str(data, k))
            .collect();
        if let Some(s) = summary {
            texts.push(s);
        }
        if let Some(needles) = &self.contains {
            let hit = needles
                .iter()
                .any(|n| texts.iter().any(|t| t.contains(n.as_str())));
            if !hit {
                return false;
            }
        }
        if let Some(re) = &self.regex {
            if !texts.iter().any(|t| re.is_match(t)) {
                return false;
            }
        }
        true
    }
}

#[derive(Clone, Debug)]
struct Source {
    domain: String,
    kind: String,
    target: Value,
    /// Normalized descriptor as handed to workers (unknown keys preserved).
    desc: Map<String, Value>,
    filters: Filters,
    ended: bool,
}

fn check_numeric_options(
    kind: &str,
    options: &Map<String, Value>,
    what: &str,
) -> Result<(), String> {
    for (key, v) in options.iter() {
        let k = key.as_str();
        let positive = matches!(
            k,
            "fps" | "segment" | "every" | "width" | "height" | "frames"
        );
        let nonneg = matches!(k, "before" | "after");
        if v.is_null() || !(positive || nonneg || k == "ratio" || k == "quality") {
            continue;
        }
        let n = v
            .as_f64()
            .filter(|n| n.is_finite())
            .ok_or_else(|| format!("{what}: '{k}' must be a number"))?;
        if positive && n <= 0.0 {
            return Err(format!("{what}: '{k}' must be > 0, got {n}"));
        }
        if nonneg && n < 0.0 {
            return Err(format!("{what}: '{k}' must be >= 0, got {n}"));
        }
        if k == "ratio" && !(n > 0.0 && n <= 1.0) {
            return Err(format!(
                "{what}: 'ratio' must satisfy 0 < ratio <= 1, got {n}"
            ));
        }
        if k == "quality" && !(1.0..=100.0).contains(&n) {
            return Err(format!(
                "{what}: 'quality' must be between 1 and 100, got {n}"
            ));
        }
    }
    if kind == "clip" {
        let before = options.get("before").and_then(|v| v.as_f64());
        let after = options.get("after").and_then(|v| v.as_f64());
        if let (Some(b), Some(a)) = (before, after) {
            if b + a <= 0.0 {
                return Err(format!("{what}: a clip needs before + after > 0"));
            }
        }
    }
    Ok(())
}

fn parse_descriptor(v: &Value, what: &str, include: bool) -> Result<Source, String> {
    let obj = v.as_object().ok_or_else(|| {
        format!("{what} must be a descriptor such as page.exception() or feeds.every(30)")
    })?;
    let domain = obj
        .get("domain")
        .and_then(|d| d.as_str())
        .ok_or_else(|| format!("{what} needs a 'domain'"))?
        .to_string();
    let allowed = if include { INCLUDE_DOMAINS } else { DOMAINS };
    if !allowed.contains(&domain.as_str()) {
        return Err(format!(
            "{what}: domain '{domain}' must be one of {}",
            allowed.join(", ")
        ));
    }
    let kind = obj
        .get("kind")
        .and_then(|k| k.as_str())
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .ok_or_else(|| format!("{what} needs a non-empty 'kind'"))?
        .to_string();
    let target = match obj.get("target") {
        None | Some(Value::Null) => json!({}),
        Some(t @ Value::Object(_)) => t.clone(),
        Some(_) => return Err(format!("{what}: 'target' must be an object")),
    };
    let options = match obj.get("options") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => return Err(format!("{what}: 'options' must be an object")),
    };
    check_numeric_options(&kind, &options, what)?;
    let filters = if include {
        Filters::default()
    } else {
        parse_filters(&options)?
    };
    if !include && domain == "timer" {
        let every = options
            .get("every")
            .ok_or_else(|| format!("{what}: a timer needs 'every' seconds"))?;
        opt_pos("every", every)?;
        if let Some(c) = options.get("count").filter(|c| !c.is_null()) {
            opt_count("count", c, u64::MAX)?;
        }
    }
    if !include && domain == "channel" {
        let name = target.get("channel").and_then(|c| c.as_str()).unwrap_or("");
        if name.trim().is_empty() {
            return Err(format!("{what}: a channel source needs target.channel"));
        }
    }
    let mut desc = obj.clone();
    desc.insert("domain".into(), json!(domain));
    desc.insert("kind".into(), json!(kind));
    desc.insert("target".into(), target.clone());
    desc.insert("options".into(), Value::Object(options));
    Ok(Source {
        domain,
        kind,
        target,
        desc,
        filters,
        ended: false,
    })
}

// ---------------------------------------------------------------------------
// JSON helpers
// ---------------------------------------------------------------------------

/// Key-sorted JSON text; with `strip_private`, object keys starting with `_`
/// are left out at any depth (runtime binding data is not identity).
fn canonical(v: &Value, strip_private: bool) -> String {
    fn walk(v: &Value, strip: bool, out: &mut String) {
        match v {
            Value::Object(m) => {
                let mut keys: Vec<&String> = m
                    .keys()
                    .filter(|k| !(strip && k.starts_with('_')))
                    .collect();
                keys.sort();
                out.push('{');
                for (i, k) in keys.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&Value::String((*k).clone()).to_string());
                    out.push(':');
                    walk(&m[k.as_str()], strip, out);
                }
                out.push('}');
            }
            Value::Array(a) => {
                out.push('[');
                for (i, x) in a.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    walk(x, strip, out);
                }
                out.push(']');
            }
            other => out.push_str(&other.to_string()),
        }
    }
    let mut out = String::new();
    walk(v, strip_private, &mut out);
    out
}

fn hash_text(s: &str) -> String {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    format!("{:016x}", h.finish())
}

fn get_path<'a>(v: &'a Value, path: &str) -> Option<&'a Value> {
    let mut cur = v;
    for part in path.split('.') {
        cur = cur.get(part)?;
    }
    Some(cur)
}

fn set_path(out: &mut Map<String, Value>, path: &str, value: Value) {
    let parts: Vec<&str> = path.split('.').collect();
    let mut cur = out;
    for (i, part) in parts.iter().enumerate() {
        if i + 1 == parts.len() {
            cur.insert((*part).to_string(), value);
            return;
        }
        let entry = cur
            .entry((*part).to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !entry.is_object() {
            *entry = Value::Object(Map::new());
        }
        let Value::Object(next) = entry else {
            return;
        };
        cur = next;
    }
}

/// Keep only `fields` (dotted paths) of an object payload.
fn project(data: Value, fields: &Option<Vec<String>>) -> Value {
    let Some(fields) = fields else {
        return data;
    };
    if !data.is_object() {
        return data;
    }
    let mut out = Map::new();
    for f in fields {
        if let Some(v) = get_path(&data, f) {
            set_path(&mut out, f, v.clone());
        }
    }
    Value::Object(out)
}

fn without_volatile(data: &Value) -> Value {
    match data {
        Value::Object(m) => {
            let mut out = Map::new();
            for (k, v) in m.iter() {
                if !VOLATILE_KEYS.contains(&k.as_str()) {
                    out.insert(k.clone(), v.clone());
                }
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn clip_text(s: &str, max: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn derive_summary(kind: &str, data: &Value) -> String {
    for key in ["summary", "message", "text", "line", "title", "name"] {
        if let Some(s) = field_str(data, key).filter(|s| !s.trim().is_empty()) {
            return clip_text(s, SUMMARY_LEN);
        }
    }
    if let Some(url) = field_str(data, "url") {
        let method = field_str(data, "method").unwrap_or("");
        let mut s = format!("{method} {url}").trim().to_string();
        if let Some(code) = data.get("status").and_then(status_code) {
            s = format!("{s} → {code}");
        }
        return clip_text(&s, SUMMARY_LEN);
    }
    match data {
        Value::Null => kind.to_string(),
        Value::Object(m) if m.is_empty() => kind.to_string(),
        Value::String(s) => clip_text(s, SUMMARY_LEN),
        other => clip_text(&format!("{kind}: {other}"), SUMMARY_LEN),
    }
}

/// Bound a payload; oversized data keeps a textual preview and a flag.
fn bound_data(data: Value) -> Value {
    let text = data.to_string();
    if text.len() <= MAX_DATA_BYTES {
        return data;
    }
    let preview: String = text.chars().take(2000).collect();
    json!({"truncated": true, "bytes": text.len(), "preview": preview})
}

fn after(now: Instant, s: f64) -> Option<Instant> {
    let d = Duration::try_from_secs_f64(s.max(0.0)).ok()?;
    now.checked_add(d)
}

fn min_due(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, None) => x,
        (None, y) => y,
    }
}

fn is_due(at: Option<Instant>, now: Instant) -> bool {
    at.map(|t| t <= now).unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Items
// ---------------------------------------------------------------------------

fn is_terminal_part(state: &str) -> bool {
    TERMINAL_PART_STATES.contains(&state)
}

fn part_state(p: &Map<String, Value>) -> &str {
    p.get("state").and_then(|s| s.as_str()).unwrap_or("pending")
}

/// Encoded (base64 text) length of a part's inline content.
fn content_len(p: &Map<String, Value>) -> usize {
    p.get("m_content")
        .and_then(|c| c.as_str())
        .map(|c| c.len())
        .unwrap_or(0)
}

/// Decoded byte size of a part's base64 content.
fn part_bytes(p: &Map<String, Value>) -> usize {
    let Some(text) = p.get("m_content").and_then(|c| c.as_str()) else {
        return 0;
    };
    let padding = text.bytes().rev().take(2).filter(|b| *b == b'=').count();
    (text.len() / 4 * 3).saturating_sub(padding)
}

/// Normalize a part object: id, valid state, no nulls, bounded content.
fn clean_part(v: &Value, fallback_id: &str, default_state: &str) -> Map<String, Value> {
    let mut p = match v {
        Value::Object(m) => m.clone(),
        _ => Map::new(),
    };
    let nulls: Vec<String> = p
        .iter()
        .filter(|(_, v)| v.is_null())
        .map(|(k, _)| k.clone())
        .collect();
    for k in nulls {
        p.remove(&k);
    }
    let id = p
        .get("id")
        .and_then(|i| i.as_str())
        .filter(|i| !i.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| fallback_id.to_string());
    p.insert("id".into(), json!(id));
    let state = p
        .get("state")
        .and_then(|s| s.as_str())
        .filter(|s| PART_STATES.contains(s))
        .unwrap_or(default_state)
        .to_string();
    p.insert("state".into(), json!(state));
    if part_bytes(&p) > MAX_PART_BYTES {
        p.remove("m_content");
        p.insert("state".into(), json!("failed"));
        p.insert("reason".into(), json!("part exceeds the media size limit"));
    }
    p
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wake {
    /// Not yet eligible.
    None,
    /// Waiting for cooldown or the creator run.
    Pending,
    /// A wake was requested for this item.
    Requested,
    /// The wake was cancelled by an explicit stop or policy change.
    Cancelled,
}

#[derive(Clone, Debug)]
struct Item {
    seq: u64,
    revision: u64,
    version: u64,
    spec_revision: u64,
    kind: String,
    summary: String,
    source_index: usize,
    data: Value,
    state: String,
    parts: Vec<Map<String, Value>>,
    repeats: u64,
    folded: u64,
    observed_at_ms: i64,
    accepted_at_ms: i64,
    fingerprint: String,
    data_bytes: usize,
    failed: bool,
    visible: bool,
    wake: Wake,
    /// First sequence of the delivery group this item became visible with.
    group_seq: u64,
}

impl Item {
    fn is_terminal(&self) -> bool {
        self.state != "open"
    }

    fn media_bytes(&self) -> usize {
        self.parts.iter().map(part_bytes).sum()
    }

    /// Recompute the item state from its parts; returns true when it changed.
    fn recompute(&mut self) -> bool {
        let before = self.state.clone();
        let all_terminal = self.parts.iter().all(|p| is_terminal_part(part_state(p)));
        let next = if !all_terminal {
            "open"
        } else if self.failed {
            "failed"
        } else if self.parts.iter().all(|p| part_state(p) == "ready") {
            "complete"
        } else if self.parts.iter().all(|p| part_state(p) == "cancelled") {
            "cancelled"
        } else {
            "partial"
        };
        self.state = next.to_string();
        before != self.state
    }

    /// JSON view of the item. Parts are copied field by field, skipping
    /// `m_content` without media, and moved into the object (one copy).
    fn to_json(&self, feed_id: &str, media: bool) -> Value {
        let parts: Vec<Value> = self
            .parts
            .iter()
            .map(|p| {
                let mut out = Map::new();
                for (k, v) in p.iter() {
                    if media || k != "m_content" {
                        out.insert(k.clone(), v.clone());
                    }
                }
                Value::Object(out)
            })
            .collect();
        let mut v = json!({
            "feed_id": feed_id, "seq": self.seq, "revision": self.revision,
            "spec_revision": self.spec_revision, "version": self.version,
            "kind": self.kind, "summary": self.summary, "source_index": self.source_index,
            "data": self.data, "state": self.state,
            "repeats": self.repeats, "folded": self.folded,
            "observed_at_ms": self.observed_at_ms, "accepted_at_ms": self.accepted_at_ms,
        });
        v["parts"] = Value::Array(parts);
        v
    }
}

// ---------------------------------------------------------------------------
// Feed state machine
// ---------------------------------------------------------------------------

fn obj(pairs: Vec<(&str, Value)>) -> Value {
    let mut m = Map::new();
    for (k, v) in pairs {
        m.insert(k.to_string(), v);
    }
    Value::Object(m)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Arming,
    Running,
    Paused,
    Ending,
    Ended,
}

impl Phase {
    fn label(self) -> &'static str {
        match self {
            Phase::Arming => "arming",
            Phase::Running => "running",
            Phase::Paused => "paused",
            Phase::Ending => "ending",
            Phase::Ended => "ended",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EndMode {
    /// duration, max_events, scope end, sources ended: flush, drain, wakes allowed.
    Auto,
    /// stop(flush=true): flush and drain without new wakes.
    Flush,
    /// stop(), Stop task, replacement: detach now.
    Manual,
}

#[derive(Clone, Debug)]
struct Candidate {
    source_index: usize,
    kind: String,
    summary: String,
    data: Value,
    fingerprint: String,
    group: String,
    observed_at_ms: i64,
    parts: Vec<Map<String, Value>>,
    failed: bool,
    folded: u64,
}

#[derive(Default, Debug)]
struct Group {
    pending: Option<Candidate>,
    first_at: Option<Instant>,
    due: Option<Instant>,
    throttled: Option<Candidate>,
    throttle_due: Option<Instant>,
    last_emit: Option<Instant>,
}

impl Group {
    fn idle(&self) -> bool {
        self.pending.is_none() && self.throttled.is_none()
    }
}

#[derive(Clone, Debug)]
struct Gap {
    after_seq: u64,
    source_index: Option<usize>,
    reason: String,
    at_ms: i64,
}

impl Gap {
    fn to_json(&self) -> Value {
        json!({
            "after_seq": self.after_seq,
            "source_index": self.source_index,
            "reason": self.reason,
            "at_ms": self.at_ms,
        })
    }
}

#[derive(Clone, Debug)]
struct TimerSource {
    index: usize,
    every: f64,
    count: Option<u64>,
    ticks: u64,
    next: Option<Instant>,
}

struct AttachJob {
    seq: u64,
    part_id: String,
    request: Value,
    item: Value,
}

/// Side effects collected under the feed lock and run after it is released.
#[derive(Default)]
struct Fx {
    notify: bool,
    kick: bool,
    attach: Vec<AttachJob>,
    finish_sources: bool,
    cancel_sources: bool,
    cancel_attach: bool,
    release_media: bool,
    release: bool,
}

struct FeedState {
    id: String,
    chat_id: String,
    name: String,
    run_id: String,
    caller: Value,
    /// Idempotency keys: the registration spec and every updated spec.
    identities: Vec<String>,
    created_at_ms: i64,
    started_at_ms: i64,
    started: Instant,
    spec_revision: u64,
    opts: Opts,
    sources: Vec<Source>,
    include: Vec<Value>,
    spec_json: Value,
    phase: Phase,
    end_reason: Option<String>,
    arming: Vec<(usize, Value)>,
    pause_on_commit: bool,
    arming_dropped: u64,
    observed: u64,
    matched: u64,
    emitted: u64,
    coalesced: u64,
    dropped: u64,
    evicted: u64,
    partial: u64,
    wake_requested: u64,
    delivery_skipped: u64,
    gaps: VecDeque<Gap>,
    gap_count: u64,
    items: VecDeque<Item>,
    data_bytes: usize,
    last_seq: u64,
    version: u64,
    groups: HashMap<String, Group>,
    dedupe: HashMap<String, (u64, Option<Instant>)>,
    batch: Vec<u64>,
    batch_due: Option<Instant>,
    samples: HashMap<String, Value>,
    dirty: Vec<u64>,
    dirty_due: Option<Instant>,
    wakes_allowed: bool,
    /// Bumped by explicit stop, Stop task, replacement and leaving
    /// model="wake"; envelopes carry it as `wake_generation`.
    wake_generation: u64,
    last_wake: Option<Instant>,
    trailing: Vec<u64>,
    trailing_due: Option<Instant>,
    /// Wake-eligible items waiting for the creator run to end.
    held: Vec<u64>,
    /// Items delivered with `held: true`, re-delivered at the creator run end.
    held_seen: Vec<u64>,
    hold_run: bool,
    timers: Vec<TimerSource>,
    drain_due: Option<Instant>,
    attach_inflight: usize,
    worker_running: bool,
    /// Media history and attachment workers were released.
    media_released: bool,
    /// Delivery and host were released; nothing can produce envelopes.
    released: bool,
    /// Set by the first resume: later baselines never publish `initial`.
    resumed: bool,
    delivery: Option<Outbox>,
    queued: Arc<AtomicUsize>,
    queued_bytes: Arc<AtomicUsize>,
}

/// Envelope queue of one feed: (spec, envelope, encoded bytes).
type Outbox = mpsc::UnboundedSender<(Value, Value, usize)>;
type Inbox = mpsc::UnboundedReceiver<(Value, Value, usize)>;

impl FeedState {
    fn build_spec(&self) -> Value {
        let mut m = match opts_json(&self.opts) {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        let sources: Vec<Value> = self
            .sources
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let mut d = s.desc.clone();
                d.insert("index".into(), json!(i));
                Value::Object(d)
            })
            .collect();
        m.insert("id".into(), json!(self.id));
        m.insert("name".into(), json!(self.name));
        m.insert("chat_id".into(), json!(self.chat_id));
        m.insert("run_id".into(), json!(self.run_id));
        m.insert("revision".into(), json!(self.spec_revision));
        m.insert("caller".into(), self.caller.clone());
        m.insert("sources".into(), Value::Array(sources));
        // Captures track their target like the sources do (not part of identity).
        let include: Vec<Value> = self
            .include
            .iter()
            .map(|inc| {
                let mut inc = inc.clone();
                if let Value::Object(fields) = &mut inc {
                    fields.insert("follow".into(), json!(self.opts.follow));
                }
                inc
            })
            .collect();
        m.insert("include".into(), Value::Array(include));
        Value::Object(m)
    }

    fn item_pos(&self, seq: u64) -> Option<usize> {
        let first = self.items.front()?.seq;
        if seq < first {
            return None;
        }
        let pos = (seq - first) as usize;
        if pos < self.items.len() && self.items[pos].seq == seq {
            Some(pos)
        } else {
            self.items.iter().position(|i| i.seq == seq)
        }
    }

    fn item_ref(&self, seq: u64) -> Option<&Item> {
        self.item_pos(seq).map(|p| &self.items[p])
    }

    fn item_mut(&mut self, seq: u64) -> Option<&mut Item> {
        let pos = self.item_pos(seq)?;
        self.items.get_mut(pos)
    }

    fn set_wake(&mut self, seq: u64, wake: Wake) {
        if let Some(item) = self.item_mut(seq) {
            item.wake = wake;
        }
    }

    fn duration_due(&self) -> Option<Instant> {
        self.opts.duration.and_then(|d| after(self.started, d))
    }

    fn is_held(&self) -> bool {
        self.hold_run && self.opts.model != "off"
    }

    fn status_json(&self, items: usize, media: bool) -> Value {
        let sources: Vec<Value> = self
            .sources
            .iter()
            .map(|s| json!({"domain": s.domain, "kind": s.kind, "target": s.target, "ended": s.ended}))
            .collect();
        let mut v = obj(vec![
            ("id", json!(self.id)),
            ("name", json!(self.name)),
            ("chat_id", json!(self.chat_id)),
            ("state", json!(self.phase.label())),
            ("end_reason", json!(self.end_reason)),
            ("revision", json!(self.spec_revision)),
            ("version", json!(self.version)),
            ("chat", json!(self.opts.chat)),
            ("model", json!(self.opts.model)),
            ("scope", json!(self.opts.scope)),
            ("created_at_ms", json!(self.created_at_ms)),
            ("started_at_ms", json!(self.started_at_ms)),
            ("observed", json!(self.observed)),
            ("matched", json!(self.matched)),
            ("emitted", json!(self.emitted)),
            ("coalesced", json!(self.coalesced)),
            ("dropped", json!(self.dropped + self.arming_dropped)),
            ("evicted", json!(self.evicted)),
            ("partial", json!(self.partial)),
            ("wake_requested", json!(self.wake_requested)),
            ("wake_held", json!(self.held.len() + self.trailing.len())),
            ("delivery_skipped", json!(self.delivery_skipped)),
            ("last_seq", json!(self.last_seq)),
            ("oldest_seq", json!(self.items.front().map(|i| i.seq))),
            ("gaps", json!(self.gap_count)),
            (
                "last_gap",
                self.gaps.back().map(Gap::to_json).unwrap_or(Value::Null),
            ),
            ("sources", Value::Array(sources)),
            ("include", Value::Array(self.include.clone())),
            ("effective", opts_json(&self.opts)),
            ("caller", self.caller.clone()),
            (
                "tool_call_id",
                self.caller
                    .get("tool_call_id")
                    .cloned()
                    .unwrap_or(Value::Null),
            ),
        ]);
        if items > 0 {
            let skip = self.items.len().saturating_sub(items);
            let list: Vec<Value> = self
                .items
                .iter()
                .skip(skip)
                .map(|i| i.to_json(&self.id, media))
                .collect();
            v["items"] = Value::Array(list);
        }
        v
    }

    /// Queue one envelope for delivery. Order of calls is delivery order.
    fn send(
        &mut self,
        event: &str,
        change: Option<&str>,
        seqs: &[u64],
        wake_seqs: &[u64],
        wake: bool,
    ) {
        if self.delivery.is_none() {
            return;
        }
        let essential = wake || event == "state" || event == "wake";
        let held = self.is_held();
        let wake = wake && !held;
        if held && event != "state" {
            for s in seqs {
                if !self.held_seen.contains(s) {
                    self.held_seen.push(*s);
                }
            }
        }
        if !essential && self.queued.load(Ordering::Relaxed) >= MAX_DELIVERY_QUEUE {
            self.delivery_skipped += 1;
            return;
        }
        let queued_bytes = self.queued_bytes.load(Ordering::Relaxed);
        let mut all: Vec<u64> = seqs.to_vec();
        for s in wake_seqs {
            if !all.contains(s) {
                all.push(*s);
            }
        }
        all.sort_unstable();
        let picked: Vec<&Item> = all.iter().filter_map(|s| self.item_ref(*s)).collect();
        let media_len: usize = picked
            .iter()
            .flat_map(|i| i.parts.iter())
            .map(content_len)
            .sum();
        // Slow consumers must not pin unbounded media: past the byte budget an
        // optional envelope is skipped and an essential one goes without bytes.
        let over = queued_bytes + media_len > MAX_QUEUE_BYTES;
        if over && !essential {
            self.delivery_skipped += 1;
            return;
        }
        let with_media = !over;
        let bytes = if with_media { media_len } else { 0 };
        let items: Vec<Value> = picked
            .iter()
            .map(|i| {
                let mut v = i.to_json(&self.id, with_media);
                if !with_media && i.media_bytes() > 0 {
                    v["media_omitted"] = json!(true);
                }
                v
            })
            .collect();
        if !with_media {
            self.delivery_skipped += 1;
        }
        let wake_key = if wake {
            wake_key(&self.id, wake_seqs)
        } else {
            Value::Null
        };
        let envelope = obj(vec![
            ("event", json!(event)),
            ("change", json!(change)),
            ("version", json!(self.version)),
            ("feed", self.status_json(0, false)),
            ("items", Value::Array(items)),
            ("wake", json!(wake)),
            ("wake_key", wake_key),
            ("held", json!(held)),
            ("wake_generation", json!(self.wake_generation)),
        ]);
        let spec = self.spec_json.clone();
        if let Some(tx) = &self.delivery {
            self.queued.fetch_add(1, Ordering::Relaxed);
            self.queued_bytes.fetch_add(bytes, Ordering::Relaxed);
            if tx.send((spec, envelope, bytes)).is_err() {
                self.queued.fetch_sub(1, Ordering::Relaxed);
                self.queued_bytes.fetch_sub(bytes, Ordering::Relaxed);
            }
        }
    }

    fn gap_info(&self, after: u64, upto: u64) -> Value {
        let oldest = self
            .items
            .front()
            .map(|i| i.seq)
            .unwrap_or(self.last_seq + 1);
        let first_missing = after + 1;
        let last_missing = oldest.min(upto).saturating_sub(1);
        let missing = if last_missing >= first_missing && first_missing <= self.last_seq {
            last_missing - first_missing + 1
        } else {
            0
        };
        let events: Vec<Value> = self
            .gaps
            .iter()
            .filter(|g| g.after_seq >= after && g.after_seq < upto)
            .map(Gap::to_json)
            .collect();
        if missing == 0 && events.is_empty() {
            Value::Null
        } else {
            json!({"missing": missing, "events": events})
        }
    }

    fn add_gap(&mut self, source_index: Option<usize>, reason: &str) {
        self.record_gap(source_index, reason);
        self.version += 1;
        self.send("state", Some("gap"), &[], &[], false);
    }

    /// Decide whether the given items wake the model now. Items wake at most
    /// once; cooldown folds later ones into one trailing wake, and wakes are
    /// held while the creator run is open.
    fn request_wake(&mut self, seqs: &[u64], now: Instant, fx: &mut Fx) -> bool {
        if self.opts.model != "wake" || !self.wakes_allowed {
            return false;
        }
        let fresh: Vec<u64> = seqs
            .iter()
            .copied()
            .filter(|s| {
                self.item_ref(*s)
                    .map(|i| i.wake == Wake::None)
                    .unwrap_or(false)
            })
            .collect();
        if fresh.is_empty() {
            return false;
        }
        if self.hold_run {
            for s in &fresh {
                self.set_wake(*s, Wake::Pending);
            }
            self.held.extend(fresh);
            return false;
        }
        if let Some(last) = self.last_wake {
            if self.opts.cooldown > 0.0 {
                let ready_at = after(last, self.opts.cooldown);
                if ready_at.map(|r| now < r).unwrap_or(true) {
                    for s in &fresh {
                        self.set_wake(*s, Wake::Pending);
                    }
                    self.trailing.extend(fresh);
                    self.trailing_due = ready_at;
                    fx.kick = true;
                    return false;
                }
            }
        }
        for s in &fresh {
            self.set_wake(*s, Wake::Requested);
        }
        self.last_wake = Some(now);
        self.wake_requested += 1;
        true
    }

    fn pending_wakes(&self, seqs: Vec<u64>) -> Vec<u64> {
        seqs.into_iter()
            .filter(|s| {
                self.item_ref(*s)
                    .map(|i| i.wake == Wake::Pending)
                    .unwrap_or(false)
            })
            .collect()
    }

    fn fire_trailing(&mut self, now: Instant, fx: &mut Fx) {
        self.trailing_due = None;
        let seqs = std::mem::take(&mut self.trailing);
        let live = self.pending_wakes(seqs);
        if live.is_empty() {
            return;
        }
        for s in &live {
            self.set_wake(*s, Wake::None);
        }
        if self.request_wake(&live, now, fx) {
            self.send("wake", None, &live, &live, true);
        }
    }

    /// Make every wake envelope already queued for this feed stale
    /// (`Registry::wake_current` turns false) and drop pending wakes.
    fn invalidate_wakes(&mut self) {
        self.wake_generation += 1;
        self.cancel_pending_wakes();
    }

    fn cancel_pending_wakes(&mut self) {
        self.trailing.clear();
        self.held.clear();
        // Even an unflushed batch or a capture still waiting for post-roll predates Stop.
        for item in &mut self.items {
            if matches!(item.wake, Wake::None | Wake::Pending) {
                item.wake = Wake::Cancelled;
            }
        }
        self.trailing_due = None;
    }

    /// The creator Python run ended: re-deliver held items for the model and
    /// request their held wakes.
    fn release_hold(&mut self, now: Instant, fx: &mut Fx) {
        if !self.hold_run {
            return;
        }
        let was_held = self.is_held();
        self.hold_run = false;
        let seen: Vec<u64> = std::mem::take(&mut self.held_seen)
            .into_iter()
            .filter(|s| self.item_ref(*s).is_some())
            .collect();
        let held = std::mem::take(&mut self.held);
        let live = self.pending_wakes(held);
        for s in &live {
            self.set_wake(*s, Wake::None);
        }
        let wake = self.request_wake(&live, now, fx);
        if was_held && (!seen.is_empty() || wake) {
            let wake_seqs: Vec<u64> = if wake { live } else { Vec::new() };
            self.send("update", None, &seen, &wake_seqs, wake);
        } else if wake {
            self.send("wake", None, &live, &live, true);
        }
        fx.notify = true;
    }

    fn make_visible(&mut self, seqs: Vec<u64>, now: Instant, fx: &mut Fx) {
        let seqs: Vec<u64> = seqs
            .into_iter()
            .filter(|s| self.item_ref(*s).is_some())
            .collect();
        let Some(&group) = seqs.first() else {
            return;
        };
        for s in &seqs {
            if let Some(item) = self.item_mut(*s) {
                item.visible = true;
                item.group_seq = group;
            }
        }
        let eligible: Vec<u64> = if self.opts.model != "wake" {
            Vec::new()
        } else if self.opts.wake_at == "first" {
            seqs.clone()
        } else if seqs
            .iter()
            .all(|s| self.item_ref(*s).map(|i| i.is_terminal()).unwrap_or(true))
        {
            seqs.clone()
        } else {
            Vec::new()
        };
        let wake = self.request_wake(&eligible, now, fx);
        let wake_seqs: Vec<u64> = if wake { eligible } else { Vec::new() };
        self.send("item", None, &seqs, &wake_seqs, wake);
    }

    fn flush_batch(&mut self, now: Instant, fx: &mut Fx) {
        self.batch_due = None;
        let seqs = std::mem::take(&mut self.batch);
        self.make_visible(seqs, now, fx);
    }

    fn evict_oldest(&mut self) {
        let Some(item) = self.items.pop_front() else {
            return;
        };
        self.held_seen.retain(|seq| *seq != item.seq);
        self.held.retain(|seq| *seq != item.seq);
        self.trailing.retain(|seq| *seq != item.seq);
        self.dirty.retain(|seq| *seq != item.seq);
        self.evicted += 1;
        self.data_bytes = self.data_bytes.saturating_sub(item.data_bytes);
        let same = self
            .dedupe
            .get(&item.fingerprint)
            .map(|(seq, _)| *seq == item.seq)
            .unwrap_or(false);
        if same {
            self.dedupe.remove(&item.fingerprint);
        }
    }

    /// Strip media from the oldest items while the feed is over its budget.
    fn enforce_media(&mut self) {
        let mut total: usize = self.items.iter().map(|i| i.media_bytes()).sum();
        let newest = self.items.back().map(|i| i.seq).unwrap_or(0);
        for item in self.items.iter_mut() {
            if total <= MAX_FEED_MEDIA_BYTES || item.seq == newest {
                break;
            }
            for p in item.parts.iter_mut() {
                let bytes = part_bytes(p);
                if bytes == 0 {
                    continue;
                }
                p.remove("m_content");
                p.insert("state".into(), json!("expired"));
                p.insert("reason".into(), json!("media retention limit"));
                total = total.saturating_sub(bytes);
            }
        }
    }

    /// Commit a candidate as a logical item: allocate `seq`, open include
    /// parts, publish it (now or with its batch) and apply `max_events`.
    fn accept(&mut self, cand: Candidate, now: Instant, fx: &mut Fx) -> Published {
        if let Some(max) = self.opts.max_events {
            if self.emitted >= max {
                self.dropped += 1;
                return Published::Ending;
            }
        }
        if self.items.len() >= self.opts.buffer {
            match self.opts.overflow.as_str() {
                "stop" => {
                    self.dropped += 1;
                    self.add_gap(None, "buffer full with overflow='stop'");
                    self.begin_end("overflow", EndMode::Auto, now, fx);
                    return Published::Ending;
                }
                "latest" => {
                    while !self.items.is_empty() {
                        self.evict_oldest();
                    }
                }
                _ => {
                    while self.items.len() >= self.opts.buffer {
                        self.evict_oldest();
                    }
                }
            }
        }
        self.last_seq += 1;
        let seq = self.last_seq;
        self.emitted += 1;
        self.version += 1;
        let mut parts = cand.parts;
        let mut jobs: Vec<(String, Value)> = Vec::new();
        for inc in &self.include {
            let part_id = inc
                .get("part_id")
                .and_then(|p| p.as_str())
                .unwrap_or("capture")
                .to_string();
            let mut p = Map::new();
            p.insert("id".into(), json!(part_id));
            p.insert("state".into(), json!("pending"));
            p.insert(
                "kind".into(),
                inc.get("kind").cloned().unwrap_or(Value::Null),
            );
            p.insert(
                "domain".into(),
                inc.get("domain").cloned().unwrap_or(Value::Null),
            );
            parts.push(p);
            let mut request = inc.clone();
            if let Value::Object(fields) = &mut request {
                fields.insert("follow".into(), json!(self.opts.follow));
            }
            jobs.push((part_id, request));
        }
        let mut item = Item {
            seq,
            revision: 1,
            version: self.version,
            spec_revision: self.spec_revision,
            kind: cand.kind,
            summary: cand.summary,
            source_index: cand.source_index,
            data: cand.data,
            state: "open".to_string(),
            parts,
            repeats: 1,
            folded: cand.folded,
            observed_at_ms: cand.observed_at_ms,
            accepted_at_ms: now_ms(),
            fingerprint: cand.fingerprint.clone(),
            data_bytes: 0,
            failed: cand.failed,
            visible: false,
            wake: Wake::None,
            group_seq: seq,
        };
        item.recompute();
        if item.state == "partial" || item.state == "failed" {
            self.partial += 1;
        }
        item.data_bytes = item.data.to_string().len() + item.summary.len();
        self.data_bytes += item.data_bytes;
        let item_json = item.to_json(&self.id, false);
        self.items.push_back(item);
        while self.data_bytes > MAX_FEED_DATA_BYTES && self.items.len() > 1 {
            self.evict_oldest();
        }
        self.enforce_media();
        if self.opts.dedupe > 0.0 {
            self.dedupe
                .insert(cand.fingerprint, (seq, after(now, self.opts.dedupe)));
        }
        for (part_id, request) in jobs {
            self.attach_inflight += 1;
            fx.attach.push(AttachJob {
                seq,
                part_id,
                request,
                item: item_json.clone(),
            });
        }
        if self.opts.batch > 0.0 {
            self.batch.push(seq);
            if self.batch.len() == 1 {
                self.batch_due = after(now, self.opts.batch);
                fx.kick = true;
            }
            if self.batch.len() >= self.opts.batch_size {
                self.flush_batch(now, fx);
            }
        } else {
            self.make_visible(vec![seq], now, fx);
        }
        fx.notify = true;
        if let Some(max) = self.opts.max_events {
            if self.emitted >= max {
                self.begin_end("max_events", EndMode::Auto, now, fx);
            }
        }
        Published::Accepted(seq)
    }

    /// Mark unfinished parts: never started -> cancelled, started -> partial.
    fn abandon_open_parts(&mut self, reason: &str, fx: &mut Fx) {
        let mut changed: Vec<u64> = Vec::new();
        for item in self.items.iter_mut() {
            let mut touched = false;
            for p in item.parts.iter_mut() {
                let state = part_state(p).to_string();
                if is_terminal_part(&state) {
                    continue;
                }
                let next = if state == "pending" {
                    "cancelled"
                } else {
                    "partial"
                };
                p.insert("state".into(), json!(next));
                p.insert("reason".into(), json!(reason));
                touched = true;
            }
            if touched {
                item.revision += 1;
                item.recompute();
                changed.push(item.seq);
            }
        }
        let mut visible = Vec::new();
        for seq in &changed {
            self.version += 1;
            let version = self.version;
            if let Some(item) = self.item_mut(*seq) {
                item.version = version;
                if item.visible {
                    visible.push(*seq);
                }
            }
            self.partial += 1;
        }
        if !visible.is_empty() {
            self.send("update", None, &visible, &[], false);
        }
        if !changed.is_empty() {
            fx.notify = true;
        }
    }

    fn begin_end(&mut self, reason: &str, mode: EndMode, now: Instant, fx: &mut Fx) {
        match self.phase {
            Phase::Ended => return,
            Phase::Ending if mode != EndMode::Manual => return,
            _ => {}
        }
        if self.end_reason.is_none() || self.phase != Phase::Ending {
            self.end_reason = Some(reason.to_string());
        }
        if mode != EndMode::Auto {
            self.wakes_allowed = false;
            self.cancel_pending_wakes();
        }
        if mode == EndMode::Manual {
            let pending: u64 = self
                .groups
                .values()
                .map(|g| u64::from(g.pending.is_some()) + u64::from(g.throttled.is_some()))
                .sum();
            self.dropped += pending;
            self.groups.clear();
            if !self.batch.is_empty() {
                self.flush_batch(now, fx);
            }
            self.abandon_open_parts("stopped", fx);
            fx.cancel_attach = true;
            self.finish_end(fx);
            return;
        }
        self.phase = Phase::Ending;
        self.flush_groups(now, fx, true);
        if !self.batch.is_empty() {
            self.flush_batch(now, fx);
        }
        self.drain_due = now.checked_add(DRAIN_TIMEOUT);
        fx.finish_sources = true;
        fx.kick = true;
        fx.notify = true;
        self.version += 1;
        self.send("state", Some("ending"), &[], &[], false);
        self.check_drained(now, fx);
    }

    /// Ending -> Ended once the worker returned, attachments finished and no
    /// item is open, or when the drain deadline passed.
    fn check_drained(&mut self, now: Instant, fx: &mut Fx) {
        if self.phase != Phase::Ending {
            return;
        }
        let open = self.items.iter().any(|i| !i.is_terminal());
        let busy = self.worker_running || self.attach_inflight > 0 || open;
        if busy && !is_due(self.drain_due, now) {
            return;
        }
        if self.attach_inflight > 0 || open {
            self.abandon_open_parts("feed ended before the capture finished", fx);
            fx.cancel_attach = true;
        }
        self.finish_end(fx);
    }

    fn finish_end(&mut self, fx: &mut Fx) {
        self.phase = Phase::Ended;
        self.drain_due = None;
        self.batch_due = None;
        self.dirty_due = None;
        self.groups.clear();
        fx.cancel_sources = true;
        fx.notify = true;
        self.version += 1;
        self.send("state", Some("ended"), &[], &[], false);
        self.maybe_release(fx);
    }

    /// Drop delivery and host once nothing can produce another envelope.
    /// Release media as soon as the feed ended and no capture runs; release
    /// delivery once nothing can produce another envelope.
    fn maybe_release(&mut self, fx: &mut Fx) {
        if self.phase != Phase::Ended || self.attach_inflight > 0 {
            return;
        }
        if !self.media_released {
            self.media_released = true;
            fx.release_media = true;
        }
        if self.released {
            return;
        }
        let owes_redelivery =
            self.hold_run && (!self.held_seen.is_empty() || !self.held.is_empty());
        if !self.trailing.is_empty() || owes_redelivery {
            return;
        }
        self.released = true;
        self.delivery = None;
        fx.release = true;
    }

    fn publish(&mut self, index: usize, obs: Value, now: Instant, fx: &mut Fx) -> Published {
        let is_final = obs.get("final").and_then(|f| f.as_bool()).unwrap_or(false);
        match self.phase {
            Phase::Arming if self.pause_on_commit => return Published::Paused,
            Phase::Arming => {
                if self.arming.len() < MAX_ARMING_BUFFER {
                    self.arming.push((index, obs));
                } else {
                    self.arming_dropped += 1;
                }
                return Published::Pending;
            }
            Phase::Paused => {
                self.observed += 1;
                return Published::Paused;
            }
            Phase::Ended => return Published::Ended,
            Phase::Ending if !is_final => {
                self.observed += 1;
                return Published::Ending;
            }
            _ => {}
        }
        if index >= self.sources.len() {
            return Published::Filtered;
        }
        self.observed += 1;
        if self.phase == Phase::Running && is_due(self.duration_due(), now) {
            self.begin_end("duration", EndMode::Auto, now, fx);
            if !is_final {
                return Published::Ending;
            }
        }
        let default_kind = self.sources[index].kind.clone();
        let p = parse_obs(obs, &default_kind);
        if !p.prefiltered
            && !self.sources[index]
                .filters
                .matches(&p.data, p.summary.as_deref())
        {
            return Published::Filtered;
        }
        if self.opts.origin != "any" && p.origin.as_deref() != Some(self.opts.origin.as_str()) {
            return Published::Filtered;
        }
        if let Some(sample) = &p.sample {
            if !self.sample_passes(index, sample) {
                return Published::Filtered;
            }
        }
        self.matched += 1;
        let raw = bound_data(p.data);
        let summary = p
            .summary
            .map(|s| clip_text(&s, SUMMARY_LEN))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| derive_summary(&p.kind, &raw));
        let fingerprint = match &p.fingerprint {
            Some(f) => hash_text(&format!("{index}|{f}")),
            None => hash_text(&format!(
                "{index}|{}|{}",
                p.kind,
                canonical(&without_volatile(&raw), false)
            )),
        };
        let group = match (&self.opts.group_by, &p.group) {
            (Some(keys), _) => {
                let vals: Vec<Value> = keys
                    .iter()
                    .map(|k| get_path(&raw, k).cloned().unwrap_or(Value::Null))
                    .collect();
                canonical(&Value::Array(vals), false)
            }
            (None, Some(g)) => format!("{index}|{g}"),
            (None, None) => format!("{index}|{}", p.kind),
        };
        let parts: Vec<Map<String, Value>> = p
            .parts
            .iter()
            .enumerate()
            .map(|(i, v)| clean_part(v, &format!("part{i}"), "ready"))
            .collect();
        let cand = Candidate {
            source_index: index,
            kind: p.kind,
            summary,
            data: project(raw, &self.opts.fields),
            fingerprint,
            group,
            observed_at_ms: p.observed_at_ms,
            parts,
            failed: p.failed,
            folded: 0,
        };
        if self.opts.dedupe > 0.0 {
            if let Some((seq, until)) = self.dedupe.get(&cand.fingerprint).cloned() {
                let live = until.map(|u| now < u).unwrap_or(true);
                if live && self.item_ref(seq).is_some() {
                    return self.fold_repeat(seq, now, fx);
                }
            }
        }
        if self.phase == Phase::Ending {
            return self.accept(cand, now, fx);
        }
        self.stage(cand, now, fx)
    }

    /// Edge (`level`) and change (`value`) semantics for sampled state.
    /// The first sample is a baseline; `initial=True` lets it publish.
    fn sample_passes(&mut self, index: usize, sample: &Map<String, Value>) -> bool {
        let mode = sample
            .get("mode")
            .and_then(|m| m.as_str())
            .unwrap_or("value");
        let sub = sample.get("key").and_then(|k| k.as_str()).unwrap_or("");
        let key = format!("{index}|{sub}");
        let value = sample.get("value").cloned().unwrap_or(Value::Null);
        let prev = self.samples.get(&key).cloned();
        // `initial` publishes the registration baseline only; a resume
        // rebaselines silently (no historical replay).
        let initial = self.opts.initial && !self.resumed;
        if mode == "level" {
            let Some(current) = value.as_bool() else {
                // Unknown resets the baseline: a later true is not an edge.
                self.samples.insert(key, Value::Null);
                return false;
            };
            let emit = match prev {
                None => initial && current,
                Some(Value::Bool(before)) => !before && current,
                Some(_) => false,
            };
            self.samples.insert(key, Value::Bool(current));
            return emit;
        }
        let emit = match prev {
            None => initial,
            Some(before) => before != value,
        };
        self.samples.insert(key, value);
        emit
    }

    fn fold_repeat(&mut self, seq: u64, now: Instant, fx: &mut Fx) -> Published {
        self.version += 1;
        let version = self.version;
        let Some(item) = self.item_mut(seq) else {
            return Published::Filtered;
        };
        item.repeats += 1;
        item.revision += 1;
        item.version = version;
        let visible = item.visible;
        self.coalesced += 1;
        if visible {
            if !self.dirty.contains(&seq) {
                self.dirty.push(seq);
            }
            if self.dirty_due.is_none() {
                self.dirty_due = now.checked_add(REPEAT_COALESCE);
                fx.kick = true;
            }
        }
        fx.notify = true;
        Published::Folded(seq)
    }

    fn stage(&mut self, cand: Candidate, now: Instant, fx: &mut Fx) -> Published {
        let debounce = self.opts.debounce;
        if debounce <= 0.0 {
            if self.opts.throttle > 0.0 {
                return self.throttle_stage(cand, now, fx);
            }
            return self.accept(cand, now, fx);
        }
        if !self.groups.contains_key(&cand.group) && self.groups.len() >= MAX_GROUPS {
            self.prune(now);
        }
        let max_wait = self.opts.max_wait;
        let mut cand = cand;
        let g = self.groups.entry(cand.group.clone()).or_default();
        let mut folded = false;
        if let Some(prev) = g.pending.take() {
            cand.folded += prev.folded + 1;
            folded = true;
        }
        let first = *g.first_at.get_or_insert(now);
        let mut due = after(now, debounce);
        if let Some(mw) = max_wait {
            due = min_due(due, after(first, mw));
        }
        g.pending = Some(cand);
        g.due = due;
        if folded {
            self.coalesced += 1;
        }
        fx.kick = true;
        Published::Pending
    }

    fn throttle_stage(&mut self, cand: Candidate, now: Instant, fx: &mut Fx) -> Published {
        let throttle = self.opts.throttle;
        let g = self.groups.entry(cand.group.clone()).or_default();
        let ready = g
            .last_emit
            .map(|t| after(t, throttle).map(|r| now >= r).unwrap_or(false))
            .unwrap_or(true);
        if ready && g.throttled.is_none() {
            g.last_emit = Some(now);
            return self.accept(cand, now, fx);
        }
        let mut cand = cand;
        let mut folded = false;
        if let Some(prev) = g.throttled.take() {
            cand.folded += prev.folded + 1;
            folded = true;
        }
        g.throttle_due = g.last_emit.and_then(|t| after(t, throttle));
        g.throttled = Some(cand);
        if folded {
            self.coalesced += 1;
        }
        fx.kick = true;
        Published::Pending
    }

    /// Flush debounce/throttle groups that are due, or all of them.
    fn flush_groups(&mut self, now: Instant, fx: &mut Fx, all: bool) {
        let keys: Vec<String> = self
            .groups
            .iter()
            .filter(|(_, g)| {
                (all && !g.idle()) || is_due(g.due, now) || is_due(g.throttle_due, now)
            })
            .map(|(k, _)| k.clone())
            .collect();
        for key in keys {
            let debounced = match self.groups.get_mut(&key) {
                Some(g) if all || is_due(g.due, now) => {
                    g.due = None;
                    g.first_at = None;
                    g.pending.take()
                }
                _ => None,
            };
            if let Some(cand) = debounced {
                if self.opts.throttle > 0.0 && !all {
                    self.throttle_stage(cand, now, fx);
                } else {
                    self.accept(cand, now, fx);
                }
            }
            let throttled = match self.groups.get_mut(&key) {
                Some(g) if all || is_due(g.throttle_due, now) => {
                    g.throttle_due = None;
                    let cand = g.throttled.take();
                    if cand.is_some() {
                        g.last_emit = Some(now);
                    }
                    cand
                }
                _ => None,
            };
            if let Some(cand) = throttled {
                self.accept(cand, now, fx);
            }
        }
    }

    fn flush_dirty(&mut self) {
        self.dirty_due = None;
        let seqs: Vec<u64> = std::mem::take(&mut self.dirty)
            .into_iter()
            .filter(|s| self.item_ref(*s).is_some())
            .collect();
        if !seqs.is_empty() {
            self.send("update", None, &seqs, &[], false);
        }
    }

    fn fire_timer(&mut self, ti: usize, now: Instant, fx: &mut Fx) {
        let (index, every, ticks, done) = {
            let t = &mut self.timers[ti];
            t.ticks += 1;
            let base = t.next.unwrap_or(now);
            let late = now.saturating_duration_since(base).as_secs_f64();
            let steps = (late / t.every).floor() + 1.0;
            t.next = after(base, t.every * steps);
            let done = t.count.map(|c| t.ticks >= c).unwrap_or(false);
            if done {
                t.next = None;
            }
            (t.index, t.every, t.ticks, done)
        };
        let obs = json!({
            "kind": "tick",
            "summary": format!("tick {ticks}"),
            "data": {"tick": ticks, "every": every},
            "observed_at_ms": now_ms(),
        });
        self.publish(index, obs, now, fx);
        if done {
            self.source_done(index, "timer finished", now, fx);
        }
    }

    /// A source stopped producing. The feed ends gracefully when no source
    /// that can still produce remains (channels stay open until chat end).
    fn source_done(&mut self, index: usize, reason: &str, now: Instant, fx: &mut Fx) {
        let Some(source) = self.sources.get_mut(index) else {
            return;
        };
        if source.ended || source.domain == "channel" {
            return;
        }
        source.ended = true;
        if self.sources.iter().all(|s| s.ended) {
            self.begin_end(&format!("source_ended: {reason}"), EndMode::Auto, now, fx);
        }
    }

    fn next_due(&self) -> Option<Instant> {
        let mut due = None;
        for g in self.groups.values() {
            due = min_due(due, g.due);
            due = min_due(due, g.throttle_due);
        }
        due = min_due(due, self.batch_due);
        due = min_due(due, self.dirty_due);
        due = min_due(due, self.trailing_due);
        due = min_due(due, self.drain_due);
        if matches!(self.phase, Phase::Running | Phase::Paused) {
            due = min_due(due, self.duration_due());
        }
        if self.phase == Phase::Running {
            for t in &self.timers {
                due = min_due(due, t.next);
            }
        }
        due
    }

    fn on_tick(&mut self, now: Instant, fx: &mut Fx) {
        if matches!(self.phase, Phase::Running | Phase::Paused) && is_due(self.duration_due(), now)
        {
            self.begin_end("duration", EndMode::Auto, now, fx);
        }
        if self.phase == Phase::Running {
            let due: Vec<usize> = (0..self.timers.len())
                .filter(|i| is_due(self.timers[*i].next, now))
                .collect();
            for ti in due {
                self.fire_timer(ti, now, fx);
            }
        }
        if matches!(self.phase, Phase::Running | Phase::Ending) {
            self.flush_groups(now, fx, false);
        }
        if is_due(self.batch_due, now) {
            self.flush_batch(now, fx);
        }
        if is_due(self.dirty_due, now) {
            self.flush_dirty();
        }
        if is_due(self.trailing_due, now) {
            self.fire_trailing(now, fx);
        }
        self.check_drained(now, fx);
        self.prune(now);
    }

    /// Forget expired dedupe fingerprints and idle groups.
    fn prune(&mut self, now: Instant) {
        if self.dedupe.len() > 256 {
            self.dedupe
                .retain(|_, (_, until)| until.map(|u| now < u).unwrap_or(true));
        }
        if self.groups.len() > 256 {
            let throttle = self.opts.throttle;
            self.groups.retain(|_, g| {
                let recent = g
                    .last_emit
                    .map(|t| after(t, throttle).map(|r| now < r).unwrap_or(true))
                    .unwrap_or(false);
                !g.idle() || recent
            });
        }
    }

    /// Merge a part patch. `final_patch` marks an attachment's last word.
    fn patch(
        &mut self,
        seq: u64,
        part_id: &str,
        patch: &Value,
        final_patch: bool,
        now: Instant,
        fx: &mut Fx,
    ) -> bool {
        let Value::Object(fields) = patch else {
            return false;
        };
        let Some(pos) = self.item_pos(seq) else {
            return false;
        };
        let became_terminal = {
            let item = &mut self.items[pos];
            let Some(part) = item
                .parts
                .iter_mut()
                .find(|p| p.get("id").and_then(|i| i.as_str()) == Some(part_id))
            else {
                return false;
            };
            if is_terminal_part(part_state(part)) {
                return false;
            }
            for (k, v) in fields.iter() {
                if k == "id" {
                    continue;
                }
                if v.is_null() {
                    part.remove(k);
                } else {
                    part.insert(k.clone(), v.clone());
                }
            }
            if !PART_STATES.contains(&part_state(part)) {
                part.insert("state".into(), json!("collecting"));
            }
            if final_patch && !is_terminal_part(part_state(part)) {
                part.insert("state".into(), json!("partial"));
                part.entry("reason")
                    .or_insert(json!("capture finished without a terminal state"));
            }
            if part_bytes(part) > MAX_PART_BYTES {
                part.remove("m_content");
                part.insert("state".into(), json!("failed"));
                part.insert("reason".into(), json!("part exceeds the media size limit"));
            }
            item.revision += 1;
            let was_open = !item.is_terminal();
            item.recompute();
            was_open && item.is_terminal()
        };
        self.version += 1;
        let version = self.version;
        self.items[pos].version = version;
        let state = self.items[pos].state.clone();
        if became_terminal && (state == "partial" || state == "failed") {
            self.partial += 1;
        }
        self.enforce_media();
        self.after_item_change(seq, became_terminal, now, fx);
        fx.notify = true;
        true
    }

    fn after_item_change(&mut self, seq: u64, became_terminal: bool, now: Instant, fx: &mut Fx) {
        let Some(item) = self.item_ref(seq) else {
            return;
        };
        if !item.visible {
            return;
        }
        let group = item.group_seq;
        let mut wake_seqs: Vec<u64> = Vec::new();
        if became_terminal && self.opts.model == "wake" && self.opts.wake_at == "complete" {
            let members: Vec<&Item> = self
                .items
                .iter()
                .filter(|i| i.visible && i.group_seq == group)
                .collect();
            if members.iter().all(|i| i.is_terminal()) {
                wake_seqs = members.iter().map(|i| i.seq).collect();
            }
        }
        let wake = self.request_wake(&wake_seqs, now, fx);
        if !wake {
            wake_seqs.clear();
        }
        self.dirty.retain(|s| *s != seq);
        self.send("update", None, &[seq], &wake_seqs, wake);
    }

    fn record_gap(&mut self, source_index: Option<usize>, reason: &str) {
        self.gaps.push_back(Gap {
            after_seq: self.last_seq,
            source_index,
            reason: reason.to_string(),
            at_ms: now_ms(),
        });
        while self.gaps.len() > MAX_GAPS {
            self.gaps.pop_front();
        }
        self.gap_count += 1;
    }

    fn pause(&mut self, now: Instant, fx: &mut Fx) {
        if self.phase == Phase::Arming {
            self.pause_on_commit = true;
            self.arming.clear();
            return;
        }
        if self.phase != Phase::Running {
            return;
        }
        let pending: u64 = self
            .groups
            .values()
            .map(|g| u64::from(g.pending.is_some()) + u64::from(g.throttled.is_some()))
            .sum();
        self.dropped += pending;
        self.groups.clear();
        if !self.batch.is_empty() {
            self.flush_batch(now, fx);
        }
        self.phase = Phase::Paused;
        self.record_gap(None, "paused");
        self.version += 1;
        self.send("state", Some("paused"), &[], &[], false);
        fx.notify = true;
    }

    fn resume(&mut self, now: Instant, fx: &mut Fx) {
        if self.phase == Phase::Arming && self.pause_on_commit {
            self.pause_on_commit = false;
            self.resumed = true;
            return;
        }
        if self.phase != Phase::Paused {
            return;
        }
        if is_due(self.duration_due(), now) {
            self.begin_end("duration", EndMode::Auto, now, fx);
            return;
        }
        self.phase = Phase::Running;
        self.samples.clear();
        self.resumed = true;
        for t in self.timers.iter_mut() {
            if t.count.map(|c| t.ticks < c).unwrap_or(true) {
                t.next = after(now, t.every);
            }
        }
        self.version += 1;
        self.send("state", Some("resumed"), &[], &[], false);
        fx.kick = true;
        fx.notify = true;
    }

    fn apply_update(&mut self, opts: Opts, now: Instant, fx: &mut Fx) {
        let was_wake = self.opts.model == "wake";
        self.opts = opts;
        self.spec_revision += 1;
        self.spec_json = self.build_spec();
        let identity = spec_identity(&self.sources, &self.include, &self.opts);
        if !self.identities.contains(&identity) {
            self.identities.push(identity);
        }
        if was_wake && self.opts.model != "wake" {
            self.invalidate_wakes();
        }
        while self.items.len() > self.opts.buffer {
            self.evict_oldest();
        }
        if self.opts.debounce <= 0.0 && self.opts.throttle <= 0.0 {
            self.flush_groups(now, fx, true);
        }
        if self.opts.batch <= 0.0 && !self.batch.is_empty() {
            self.flush_batch(now, fx);
        }
        self.version += 1;
        self.send("state", Some("updated"), &[], &[], false);
        fx.kick = true;
        fx.notify = true;
        if self
            .opts
            .max_events
            .map(|m| self.emitted >= m)
            .unwrap_or(false)
        {
            self.begin_end("max_events", EndMode::Auto, now, fx);
        } else if matches!(self.phase, Phase::Running | Phase::Paused)
            && is_due(self.duration_due(), now)
        {
            self.begin_end("duration", EndMode::Auto, now, fx);
        }
    }

    fn flush_now(&mut self, now: Instant, fx: &mut Fx) {
        if matches!(self.phase, Phase::Arming | Phase::Ended) {
            return;
        }
        self.flush_groups(now, fx, true);
        if !self.batch.is_empty() {
            self.flush_batch(now, fx);
        }
        if !self.dirty.is_empty() {
            self.flush_dirty();
        }
        fx.notify = true;
    }
}

struct ParsedObs {
    kind: String,
    summary: Option<String>,
    data: Value,
    fingerprint: Option<String>,
    group: Option<String>,
    observed_at_ms: i64,
    origin: Option<String>,
    prefiltered: bool,
    parts: Vec<Value>,
    sample: Option<Map<String, Value>>,
    failed: bool,
}

fn take_str(m: &mut Map<String, Value>, key: &str) -> Option<String> {
    match m.remove(key) {
        Some(Value::String(s)) => Some(s),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    }
}

/// Split a source observation into reserved fields and its data payload.
fn parse_obs(obs: Value, default_kind: &str) -> ParsedObs {
    let mut m = match obs {
        Value::Object(m) => m,
        other => {
            let mut m = Map::new();
            m.insert("data".into(), json!({"value": other}));
            m
        }
    };
    let kind = take_str(&mut m, "kind")
        .filter(|k| !k.trim().is_empty())
        .unwrap_or_else(|| default_kind.to_string());
    let summary = take_str(&mut m, "summary");
    let fingerprint = take_str(&mut m, "fingerprint");
    let group = take_str(&mut m, "group");
    let origin = take_str(&mut m, "origin");
    let observed_at_ms = m
        .remove("observed_at_ms")
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
        .unwrap_or_else(now_ms);
    let prefiltered = m
        .remove("prefiltered")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let failed = m
        .remove("failed")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let parts = match m.remove("parts") {
        Some(Value::Array(a)) => a,
        _ => Vec::new(),
    };
    let sample = match m.remove("sample") {
        Some(Value::Object(s)) => Some(s),
        _ => None,
    };
    m.remove("final");
    let data = match m.remove("data") {
        Some(Value::Null) | None => {
            let mut d = Map::new();
            for (k, v) in m.iter() {
                if !RESERVED_OBS_KEYS.contains(&k.as_str()) {
                    d.insert(k.clone(), v.clone());
                }
            }
            Value::Object(d)
        }
        Some(d @ Value::Object(_)) => d,
        Some(other) => json!({"value": other}),
    };
    ParsedObs {
        kind,
        summary,
        data,
        fingerprint,
        group,
        observed_at_ms,
        origin,
        prefiltered,
        parts,
        sample,
        failed,
    }
}

fn wake_key(id: &str, seqs: &[u64]) -> Value {
    match (seqs.iter().min(), seqs.iter().max()) {
        (Some(a), Some(b)) if a == b => json!(format!("feed:{id}:{a}")),
        (Some(a), Some(b)) => json!(format!("feed:{id}:{a}-{b}")),
        _ => Value::Null,
    }
}

/// Idempotency key of a registration: sources, captures and options, with
/// runtime binding keys (leading `_`) ignored.
fn spec_identity(sources: &[Source], include: &[Value], opts: &Opts) -> String {
    let srcs: Vec<Value> = sources
        .iter()
        .map(|s| Value::Object(s.desc.clone()))
        .collect();
    let spec = json!({"sources": srcs, "include": include, "options": opts_json(opts)});
    hash_text(&canonical(&spec, true))
}

fn validate_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("a feed or channel name must not be empty".to_string());
    }
    if name.chars().count() > MAX_NAME_LEN {
        return Err(format!(
            "a feed or channel name must be at most {MAX_NAME_LEN} characters"
        ));
    }
    if name.chars().any(|c| c.is_control()) {
        return Err("a feed or channel name must not contain control characters".to_string());
    }
    Ok(())
}

fn arg_u64(args: &Map<String, Value>, key: &str, default: u64) -> Result<u64, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v
            .as_u64()
            .ok_or_else(|| format!("ValueError: '{key}' must be a non-negative integer")),
    }
}

fn arg_bool(args: &Map<String, Value>, key: &str, default: bool) -> Result<bool, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(format!("ValueError: '{key}' must be true or false")),
    }
}

/// `None` waits without a deadline; a huge timeout behaves the same.
fn arg_deadline(args: &Map<String, Value>, key: &str) -> Result<Option<Instant>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let n = v
                .as_f64()
                .filter(|n| n.is_finite() && *n >= 0.0)
                .ok_or_else(|| format!("ValueError: '{key}' must be a number of seconds >= 0"))?;
            Ok(after(Instant::now(), n))
        }
    }
}

fn value_error(e: String) -> String {
    if e.contains("Error: ") {
        e
    } else {
        format!("ValueError: {e}")
    }
}

async fn sleep_opt(due: Option<Instant>) {
    match due {
        Some(t) => tokio::time::sleep_until(t).await,
        None => std::future::pending::<()>().await,
    }
}

enum Waited {
    Changed,
    Timeout,
}

async fn wait_changed(
    rx: &mut watch::Receiver<u64>,
    deadline: Option<Instant>,
    run: Option<&CancellationToken>,
) -> Result<Waited, String> {
    let run_ended = async {
        match run {
            Some(t) => t.cancelled().await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::select! {
        biased;
        _ = run_ended => Err("RuntimeError: the Python run that was waiting has ended".to_string()),
        changed = rx.changed() => match changed {
            Ok(()) => Ok(Waited::Changed),
            Err(_) => Err("RuntimeError: the feed was removed".to_string()),
        },
        _ = sleep_opt(deadline) => Ok(Waited::Timeout),
    }
}

// ---------------------------------------------------------------------------
// Feed: shared state, tokens and background tasks
// ---------------------------------------------------------------------------

/// A job keeps the creator's model notifications until it hands over its real result.
/// Weak references never keep a closed chat, source or worker alive.
#[derive(Default)]
pub(crate) struct ResultFeeds(Vec<std::sync::Weak<Feed>>);

tokio::task_local! {
    pub(crate) static RESULT_FEEDS: std::cell::RefCell<ResultFeeds>;
}

impl ResultFeeds {
    pub(crate) fn landed(mut self) {
        for feed in self.0.drain(..).filter_map(|weak| weak.upgrade()) {
            let host = lk(&feed.host).clone();
            let context = feed.with(|st, now, fx| {
                if !st.hold_run {
                    return None;
                }
                st.hold_run = false;
                let seen = std::mem::take(&mut st.held_seen);
                let held = std::mem::take(&mut st.held);
                let live = st.pending_wakes(held);
                for seq in &live {
                    st.set_wake(*seq, Wake::None);
                }
                // The tool result already brings a request. Count the wake once but do not enqueue another one.
                st.request_wake(&live, now, fx);
                fx.notify = true;
                if st.opts.model == "off" || seen.is_empty() {
                    return None;
                }
                let items: Vec<_> = seen
                    .into_iter()
                    .filter_map(|seq| st.item_ref(seq))
                    .map(|item| item.to_json(&st.id, true))
                    .collect();
                Some((st.spec_json.clone(), items, st.status_json(0, false)))
            });
            if let (Some(host), Some((spec, items, status))) = (host, context) {
                host.result_context(&spec, &items, &status);
            }
        }
    }
}

impl Drop for ResultFeeds {
    fn drop(&mut self) {
        // A cancelled, superseded or evicted job must not wake the chat on its own.
        for feed in self.0.drain(..).filter_map(|weak| weak.upgrade()) {
            feed.with(|st, _, fx| {
                if st.hold_run {
                    st.hold_run = false;
                    st.held_seen.clear();
                    st.cancel_pending_wakes();
                    fx.notify = true;
                }
            });
        }
    }
}

struct Feed {
    id: String,
    chat_id: String,
    name: String,
    run_id: String,
    scope: String,
    /// (source index, channel name) for channel sources.
    channels: Vec<(usize, String)>,
    state: Mutex<FeedState>,
    changed: watch::Sender<u64>,
    timer: Arc<Notify>,
    source_cancel: CancellationToken,
    finish: CancellationToken,
    attach_cancel: CancellationToken,
    life: CancellationToken,
    discard: CancellationToken,
    host: Mutex<Option<Arc<dyn FeedHost>>>,
    /// Set by the delivery task once its queue is drained (or discarded).
    drained: AtomicBool,
    tasks: Mutex<Tasks>,
}

/// Every task a feed owns. Looping tasks hold `Weak<Feed>` so the handles
/// here never form a lasting cycle; attachment tasks end on their own.
#[derive(Default)]
struct Tasks {
    ticker: Option<JoinHandle<()>>,
    delivery: Option<JoinHandle<()>>,
    monitor: Option<JoinHandle<()>>,
    attachments: Vec<JoinHandle<()>>,
}

impl Feed {
    /// Run `f` under the feed lock, then execute the collected effects.
    fn with<R>(self: &Arc<Self>, f: impl FnOnce(&mut FeedState, Instant, &mut Fx) -> R) -> R {
        let mut fx = Fx::default();
        let out = {
            let mut guard = lk(&self.state);
            let st = &mut *guard;
            let out = f(st, Instant::now(), &mut fx);
            st.maybe_release(&mut fx);
            out
        };
        self.run_fx(fx);
        out
    }

    fn run_fx(self: &Arc<Self>, fx: Fx) {
        if fx.notify {
            self.changed.send_modify(|v| *v = v.wrapping_add(1));
        }
        if fx.kick {
            self.timer.notify_one();
        }
        if fx.finish_sources {
            self.finish.cancel();
        }
        if fx.cancel_sources {
            // The source monitor joins the worker and aborts it after a grace.
            self.finish.cancel();
            self.source_cancel.cancel();
        }
        if fx.cancel_attach {
            self.attach_cancel.cancel();
        }
        for job in fx.attach {
            self.spawn_attach(job);
        }
        if fx.release_media {
            self.release_media();
        }
        if fx.release {
            self.release();
        }
    }

    fn spawn_attach(self: &Arc<Self>, job: AttachJob) {
        let host = lk(&self.host).clone();
        let feed = self.clone();
        let cancel = self.attach_cancel.clone();
        let handle = tokio::spawn(async move {
            let AttachJob {
                seq,
                part_id,
                request,
                item,
            } = job;
            let result = match host {
                None => Err("the feed no longer captures media".to_string()),
                Some(host) => {
                    let shutdown = host.shutdown();
                    let work = host.attach(seq, part_id.clone(), request, item, cancel.clone());
                    let grace = async {
                        tokio::select! {
                            _ = cancel.cancelled() => {}
                            _ = shutdown.cancelled() => {}
                        }
                        tokio::time::sleep(ATTACH_CANCEL_GRACE).await;
                    };
                    tokio::select! {
                        r = work => r,
                        _ = grace => Err("capture cancelled".to_string()),
                    }
                }
            };
            feed.finish_attach(seq, &part_id, result);
        });
        let mut tasks = lk(&self.tasks);
        tasks.attachments.retain(|h| !h.is_finished());
        tasks.attachments.push(handle);
    }

    fn finish_attach(self: &Arc<Self>, seq: u64, part_id: &str, result: Result<Value, String>) {
        let patch = match result {
            Ok(Value::Object(mut m)) => {
                if m.get("state").map(|s| s.is_null()).unwrap_or(true) {
                    m.insert("state".into(), json!("ready"));
                }
                Value::Object(m)
            }
            Ok(Value::Null) => json!({"state": "ready"}),
            Ok(other) => json!({"state": "ready", "value": other}),
            Err(reason) => json!({"state": "failed", "reason": reason}),
        };
        self.with(|st, now, fx| {
            st.attach_inflight = st.attach_inflight.saturating_sub(1);
            st.patch(seq, part_id, &patch, true, now, fx);
            st.check_drained(now, fx);
        });
    }

    fn worker_done(self: &Arc<Self>) {
        self.with(|st, now, fx| {
            st.worker_running = false;
            st.check_drained(now, fx);
        });
    }

    /// Stop attachment workers and drop media history; delivery continues.
    fn release_media(&self) {
        self.attach_cancel.cancel();
        let host = lk(&self.host).clone();
        if let Some(host) = host {
            host.release_media();
        }
    }

    /// Final release: media, ticker and the host (and with it the owner).
    fn release(&self) {
        self.release_media();
        self.life.cancel();
        let host = lk(&self.host).take();
        drop(host);
    }

    /// Chat disposal: stop everything, deliver nothing further.
    fn dispose(self: &Arc<Self>) {
        let mut fx = Fx::default();
        {
            let mut guard = lk(&self.state);
            let st = &mut *guard;
            st.delivery = None;
            st.hold_run = false;
            st.held.clear();
            st.held_seen.clear();
            st.trailing.clear();
            st.trailing_due = None;
            if st.phase != Phase::Ended {
                st.end_reason = Some("chat_ended".to_string());
                st.groups.clear();
                st.batch.clear();
                st.batch_due = None;
                st.abandon_open_parts("chat ended", &mut fx);
                st.phase = Phase::Ended;
                st.version += 1;
            }
            st.media_released = true;
            st.released = true;
        }
        self.changed.send_modify(|v| *v = v.wrapping_add(1));
        self.discard.cancel();
        self.finish.cancel();
        self.source_cancel.cancel();
        self.release();
    }
}

/// Delivers queued envelopes in order. A normal end (the feed dropped its
/// sender) drains the queue and then tells the host so idle cleanup can
/// re-check `has_live`; chat disposal and engine shutdown drop the rest.
fn spawn_delivery(feed: &Arc<Feed>, host: Arc<dyn FeedHost>, mut rx: Inbox) -> JoinHandle<()> {
    let weak = Arc::downgrade(feed);
    let discard = feed.discard.clone();
    let shutdown = host.shutdown();
    let (queued, queued_bytes) = {
        let st = lk(&feed.state);
        (st.queued.clone(), st.queued_bytes.clone())
    };
    tokio::spawn(async move {
        let drained = loop {
            let next = tokio::select! {
                biased;
                _ = discard.cancelled() => None,
                _ = shutdown.cancelled() => None,
                m = rx.recv() => m,
            };
            let Some((spec, envelope, bytes)) = next else {
                break !discard.is_cancelled() && !shutdown.is_cancelled();
            };
            let interrupted = tokio::select! {
                biased;
                _ = discard.cancelled() => true,
                _ = shutdown.cancelled() => true,
                _ = host.deliver(spec, envelope) => false,
            };
            queued.fetch_sub(1, Ordering::Relaxed);
            queued_bytes.fetch_sub(bytes, Ordering::Relaxed);
            if interrupted {
                break false;
            }
        };
        if let Some(feed) = weak.upgrade() {
            feed.drained.store(true, Ordering::Release);
        }
        if drained {
            host.drained().await;
        }
    })
}

/// Runs due timers (debounce, throttle, batch, cooldown, duration, drain).
fn spawn_ticker(feed: &Arc<Feed>, shutdown: CancellationToken) -> JoinHandle<()> {
    let weak = Arc::downgrade(feed);
    let timer = feed.timer.clone();
    let life = feed.life.clone();
    tokio::spawn(async move {
        loop {
            let Some(feed) = weak.upgrade() else {
                break;
            };
            let due = lk(&feed.state).next_due();
            drop(feed);
            tokio::select! {
                biased;
                _ = life.cancelled() => break,
                _ = shutdown.cancelled() => break,
                _ = timer.notified() => {}
                _ = sleep_opt(due) => {
                    let Some(feed) = weak.upgrade() else {
                        break;
                    };
                    feed.tick();
                }
            }
        }
    })
}

/// Joins the source worker. After its cancel fires the worker gets a grace
/// period to finish, then it is aborted and joined; either way the feed
/// learns that its worker is gone.
fn spawn_monitor(feed: &Arc<Feed>, mut worker: JoinHandle<()>) -> JoinHandle<()> {
    let weak = Arc::downgrade(feed);
    let cancel = feed.source_cancel.clone();
    tokio::spawn(async move {
        let grace = async {
            cancel.cancelled().await;
            tokio::time::sleep(WORKER_ABORT_GRACE).await;
        };
        let finished = tokio::select! {
            _ = &mut worker => true,
            _ = grace => false,
        };
        if !finished {
            worker.abort();
            let _ = worker.await;
        }
        if let Some(feed) = weak.upgrade() {
            feed.worker_done();
        }
    })
}

impl Feed {
    fn tick(self: &Arc<Self>) {
        self.with(|st, now, fx| st.on_tick(now, fx));
    }

    /// Arming finished: start matching and replay buffered arrivals.
    fn commit(self: &Arc<Self>, initial: Vec<(usize, Value)>) {
        self.with(move |st, now, fx| {
            if st.phase != Phase::Arming {
                return;
            }
            st.phase = Phase::Running;
            if st.pause_on_commit {
                st.pause(now, fx);
                fx.kick = true;
                return;
            }
            st.version += 1;
            let first_tick_now = st.opts.initial && !st.resumed;
            for t in st.timers.iter_mut() {
                t.next = if first_tick_now {
                    Some(now)
                } else {
                    after(now, t.every)
                };
            }
            st.send("state", Some("started"), &[], &[], false);
            let dropped = st.arming_dropped;
            if dropped > 0 {
                st.add_gap(
                    None,
                    &format!("{dropped} observations dropped while arming"),
                );
            }
            let buffered = std::mem::take(&mut st.arming);
            for (i, obs) in buffered {
                st.publish(i, obs, now, fx);
            }
            if first_tick_now {
                for (i, obs) in initial {
                    st.publish(i, obs, now, fx);
                }
            }
            fx.kick = true;
            fx.notify = true;
        });
    }

    fn status(&self, items: usize, media: bool) -> Value {
        lk(&self.state).status_json(items, media)
    }

    fn handle_json(&self, reused: bool) -> Value {
        let st = lk(&self.state);
        let sources: Vec<Value> = st
            .sources
            .iter()
            .map(|s| json!({"domain": s.domain, "kind": s.kind, "target": s.target}))
            .collect();
        obj(vec![
            ("id", json!(st.id)),
            ("name", json!(st.name)),
            ("chat_id", json!(st.chat_id)),
            ("revision", json!(st.spec_revision)),
            ("state", json!(st.phase.label())),
            ("end_reason", json!(st.end_reason)),
            ("created_at_ms", json!(st.created_at_ms)),
            ("started_at_ms", json!(st.started_at_ms)),
            ("effective", opts_json(&st.opts)),
            ("reused", json!(reused)),
            ("cursor", json!(0)),
            ("version", json!(st.version)),
            ("sources", Value::Array(sources)),
        ])
    }

    fn update(self: &Arc<Self>, args: &Map<String, Value>) -> Result<(), String> {
        let mut opt_args = args.clone();
        opt_args.remove("id");
        opt_args.remove("name");
        for key in opt_args.keys() {
            if UPDATE_KEYS.contains(&key.as_str()) {
                continue;
            }
            let known = OPTION_KEYS.contains(&key.as_str()) || key == "sources" || key == "include";
            return Err(if known {
                format!("ValueError: '{key}' cannot be updated; use subscribe(..., replace=True) for a new feed")
            } else {
                format!("ValueError: unknown option '{key}'")
            });
        }
        let mut opts = lk(&self.state).opts.clone();
        apply_options(&mut opts, &opt_args).map_err(value_error)?;
        let explicit: Vec<String> = opt_args.keys().cloned().collect();
        validate_opts(&opts, &explicit).map_err(value_error)?;
        self.with(move |st, now, fx| {
            if st.phase == Phase::Ended {
                return Err(format!(
                    "ValueError: feed '{}' has ended; subscribe again (replace=True keeps the name)",
                    st.name
                ));
            }
            st.apply_update(opts, now, fx);
            Ok(())
        })
    }

    fn listens_to(&self, channel: &str) -> bool {
        self.channels.iter().any(|(_, c)| c == channel) && lk(&self.state).phase != Phase::Ended
    }
}

/// Guard that rolls a registration back unless it was committed (also when
/// the registering future is dropped mid-way).
struct ArmGuard<'a> {
    registry: &'a Registry,
    feed: Arc<Feed>,
    done: bool,
}

impl Drop for ArmGuard<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.registry.abort_registration(&self.feed);
        }
    }
}

struct Channel {
    id: String,
    last: Option<Value>,
    emitted: u64,
}

struct Registration {
    sources: Vec<Source>,
    include: Vec<Value>,
    name: Option<String>,
    replace: bool,
    caller: Value,
    opts: Opts,
    identity: String,
}

enum Reserved {
    Existing(Arc<Feed>),
    New(Arc<Feed>, Option<Arc<Feed>>),
}

#[derive(Default)]
struct Inner {
    feeds: HashMap<String, Arc<Feed>>,
    names: HashMap<(String, String), String>,
    channels: HashMap<(String, String), Channel>,
    runs: HashMap<(String, String), CancellationToken>,
}

/// Engine-wide chat feed registry, stored as `app.runtime.feeds`.
#[derive(Default)]
pub struct Registry {
    inner: Mutex<Inner>,
}

fn registry_caps() -> Value {
    json!({
        "domains": DOMAINS,
        "internal": ["timer", "channel"],
        "include_domains": INCLUDE_DOMAINS,
        "options": OPTION_KEYS,
        "update": UPDATE_KEYS,
        "filters": FILTER_KEYS,
        "limits": {
            "buffer_max": MAX_BUFFER,
            "media_bytes_per_feed": MAX_FEED_MEDIA_BYTES,
            "part_bytes": MAX_PART_BYTES,
            "data_bytes": MAX_DATA_BYTES,
            "read_limit": MAX_READ_LIMIT,
        },
    })
}

fn prune_ended(inner: &mut Inner, chat_id: &str) {
    let mut ended: Vec<(i64, String)> = inner
        .feeds
        .values()
        .filter(|f| f.chat_id == chat_id)
        .filter_map(|f| {
            let st = lk(&f.state);
            let done = st.phase == Phase::Ended && st.released && f.drained.load(Ordering::Acquire);
            done.then(|| (st.created_at_ms, f.id.clone()))
        })
        .collect();
    if ended.len() <= MAX_ENDED_FEEDS_PER_CHAT {
        return;
    }
    ended.sort();
    let excess = ended.len() - MAX_ENDED_FEEDS_PER_CHAT;
    for (_, id) in ended.into_iter().take(excess) {
        if let Some(f) = inner.feeds.remove(&id) {
            let key = (f.chat_id.clone(), f.name.clone());
            if inner.names.get(&key) == Some(&f.id) {
                inner.names.remove(&key);
            }
        }
    }
}

fn parse_registration(mut args: Map<String, Value>) -> Result<Registration, String> {
    for key in args.keys() {
        let k = key.as_str();
        if !OPTION_KEYS.contains(&k)
            && !matches!(k, "sources" | "include" | "name" | "replace" | "caller")
        {
            return Err(format!("unknown subscribe option '{k}'"));
        }
    }
    let raw_sources = match args.remove("sources") {
        Some(Value::Array(a)) if !a.is_empty() => a,
        _ => {
            return Err(
                "subscribe needs at least one source, e.g. feeds.subscribe(page.exception())"
                    .to_string(),
            )
        }
    };
    let mut sources = Vec::new();
    for (i, v) in raw_sources.iter().enumerate() {
        sources.push(parse_descriptor(v, &format!("source {i}"), false)?);
    }
    let raw_include = match args.remove("include") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(a)) => a,
        Some(_) => {
            return Err(
                "'include' must be a list of capture descriptors such as page.image()".to_string(),
            )
        }
    };
    let mut include = Vec::new();
    let mut used: HashMap<String, usize> = HashMap::new();
    for (i, v) in raw_include.iter().enumerate() {
        let src = parse_descriptor(v, &format!("include {i}"), true)?;
        if !INCLUDE_KINDS.contains(&src.kind.as_str()) {
            return Err(format!(
                "include {i}: '{}' is not a capture; use image(), clip() or filmstrip() (video and pixels_changed are sources)",
                src.kind
            ));
        }
        let base = src
            .desc
            .get("options")
            .and_then(|o| o.get("id"))
            .and_then(|x| x.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| src.kind.clone());
        let n = used.entry(base.clone()).or_insert(0);
        let part_id = if *n == 0 {
            base.clone()
        } else {
            format!("{base}{}", *n)
        };
        *n += 1;
        let mut desc = src.desc;
        desc.insert("part_id".into(), json!(part_id));
        include.push(Value::Object(desc));
    }
    let name = match args.remove("name") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            validate_name(&s)?;
            Some(s.trim().to_string())
        }
        Some(_) => return Err("'name' must be a string".to_string()),
    };
    let replace = match args.remove("replace") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => b,
        Some(_) => return Err("'replace' must be true or false".to_string()),
    };
    let caller = match args.remove("caller") {
        None | Some(Value::Null) => json!({}),
        Some(v @ Value::Object(_)) => v,
        Some(_) => return Err("'caller' must be an object".to_string()),
    };
    let mut opts = Opts::default();
    apply_options(&mut opts, &args)?;
    let explicit: Vec<String> = args.keys().cloned().collect();
    validate_opts(&opts, &explicit)?;
    let identity = spec_identity(&sources, &include, &opts);
    Ok(Registration {
        sources,
        include,
        name,
        replace,
        caller,
        opts,
        identity,
    })
}

fn new_feed(id: String, name: String, chat_id: &str, run_id: &str, reg: Registration) -> Arc<Feed> {
    let now = Instant::now();
    let created = now_ms();
    let mut timers = Vec::new();
    let mut channels = Vec::new();
    for (i, s) in reg.sources.iter().enumerate() {
        let options = s.desc.get("options");
        let num = |k: &str| options.and_then(|o| o.get(k));
        if s.domain == "timer" {
            timers.push(TimerSource {
                index: i,
                every: num("every").and_then(|v| v.as_f64()).unwrap_or(1.0),
                count: num("count").and_then(|v| v.as_u64()),
                ticks: 0,
                next: None,
            });
        }
        if s.domain == "channel" {
            let ch = s
                .target
                .get("channel")
                .and_then(|c| c.as_str())
                .unwrap_or("");
            channels.push((i, ch.trim().to_string()));
        }
    }
    let scope = reg.opts.scope.clone();
    let mut st = FeedState {
        id: id.clone(),
        chat_id: chat_id.to_string(),
        name: name.clone(),
        run_id: run_id.to_string(),
        caller: reg.caller,
        identities: vec![reg.identity],
        created_at_ms: created,
        started_at_ms: created,
        started: now,
        spec_revision: 1,
        opts: reg.opts,
        sources: reg.sources,
        include: reg.include,
        spec_json: Value::Null,
        phase: Phase::Arming,
        end_reason: None,
        arming: Vec::new(),
        pause_on_commit: false,
        arming_dropped: 0,
        observed: 0,
        matched: 0,
        emitted: 0,
        coalesced: 0,
        dropped: 0,
        evicted: 0,
        partial: 0,
        wake_requested: 0,
        delivery_skipped: 0,
        gaps: VecDeque::new(),
        gap_count: 0,
        items: VecDeque::new(),
        data_bytes: 0,
        last_seq: 0,
        version: 0,
        groups: HashMap::new(),
        dedupe: HashMap::new(),
        batch: Vec::new(),
        batch_due: None,
        samples: HashMap::new(),
        dirty: Vec::new(),
        dirty_due: None,
        wakes_allowed: true,
        wake_generation: 1,
        last_wake: None,
        trailing: Vec::new(),
        trailing_due: None,
        held: Vec::new(),
        held_seen: Vec::new(),
        hold_run: !run_id.is_empty(),
        timers,
        drain_due: None,
        attach_inflight: 0,
        worker_running: false,
        media_released: false,
        released: false,
        resumed: false,
        delivery: None,
        queued: Arc::new(AtomicUsize::new(0)),
        queued_bytes: Arc::new(AtomicUsize::new(0)),
    };
    st.spec_json = st.build_spec();
    let (changed, _) = watch::channel(0u64);
    Arc::new(Feed {
        id,
        chat_id: chat_id.to_string(),
        name,
        run_id: run_id.to_string(),
        scope,
        channels,
        state: Mutex::new(st),
        changed,
        timer: Arc::new(Notify::new()),
        source_cancel: CancellationToken::new(),
        finish: CancellationToken::new(),
        attach_cancel: CancellationToken::new(),
        life: CancellationToken::new(),
        discard: CancellationToken::new(),
        host: Mutex::new(None),
        drained: AtomicBool::new(false),
        tasks: Mutex::new(Tasks::default()),
    })
}

impl Registry {
    /// Python `_refact_feeds` and GUI entry point.
    pub async fn execute(
        &self,
        app: &AppState,
        chat_id: &str,
        run_id: &str,
        op: &str,
        args: Value,
    ) -> Result<Value, String> {
        self.execute_with(
            &AppHostFactory {
                app,
            },
            chat_id,
            run_id,
            op,
            args,
        )
        .await
    }

    pub(crate) async fn execute_with(
        &self,
        hosts: &dyn HostFactory,
        chat_id: &str,
        run_id: &str,
        op: &str,
        args: Value,
    ) -> Result<Value, String> {
        if chat_id.is_empty() {
            return Err("ValueError: feeds need a chat".to_string());
        }
        let args = match args {
            Value::Null => Map::new(),
            Value::Object(m) => m,
            _ => return Err("ValueError: feeds arguments must be an object".to_string()),
        };
        match op {
            "subscribe" => self.subscribe(hosts, chat_id, run_id, args).await,
            "open" => Ok(self.lookup(chat_id, &args)?.handle_json(true)),
            "list" => {
                let items = arg_u64(&args, "items", DEFAULT_LIST_ITEMS as u64)? as usize;
                let media = arg_bool(&args, "media", true)?;
                Ok(self.list_json(chat_id, items, media))
            }
            "status" => Ok(self.lookup(chat_id, &args)?.status(0, false)),
            "read" => self.read(chat_id, &args),
            "next" => self.next(chat_id, run_id, &args).await,
            "get" => self.get_item(chat_id, run_id, &args).await,
            "changes" => self.changes(chat_id, run_id, &args).await,
            "pause" => {
                let feed = self.lookup(chat_id, &args)?;
                feed.with(|st, now, fx| st.pause(now, fx));
                Ok(feed.status(0, false))
            }
            "resume" => {
                let feed = self.lookup(chat_id, &args)?;
                feed.with(|st, now, fx| st.resume(now, fx));
                Ok(feed.status(0, false))
            }
            "update" => {
                let feed = self.lookup(chat_id, &args)?;
                feed.update(&args)?;
                Ok(feed.status(0, false))
            }
            "stop" => {
                let feed = self.lookup(chat_id, &args)?;
                let mode = if arg_bool(&args, "flush", false)? {
                    EndMode::Flush
                } else {
                    EndMode::Manual
                };
                feed.with(|st, now, fx| {
                    st.invalidate_wakes();
                    st.begin_end("stopped", mode, now, fx);
                });
                hosts.cancel_wakes(chat_id, &feed.id).await;
                Ok(feed.status(0, false))
            }
            "flush" => {
                let feed = self.lookup(chat_id, &args)?;
                feed.with(|st, now, fx| st.flush_now(now, fx));
                Ok(feed.status(0, false))
            }
            "channel" => self.channel(chat_id, &args),
            "emit" => self.emit(chat_id, &args),
            "capabilities" => {
                let media = hosts.media_capabilities().await;
                Ok(json!({"registry": registry_caps(), "media": media}))
            }
            other => Err(format!("ValueError: unknown feeds operation '{other}'")),
        }
    }

    fn feed(&self, chat_id: &str, id: &str) -> Option<Arc<Feed>> {
        let inner = lk(&self.inner);
        inner
            .feeds
            .get(id)
            .filter(|f| f.chat_id == chat_id)
            .cloned()
    }

    fn lookup(&self, chat_id: &str, args: &Map<String, Value>) -> Result<Arc<Feed>, String> {
        let inner = lk(&self.inner);
        if let Some(id) = args.get("id").and_then(|v| v.as_str()) {
            return inner
                .feeds
                .get(id)
                .filter(|f| f.chat_id == chat_id)
                .cloned()
                .ok_or_else(|| format!("LookupError: no feed with id '{id}' in this chat"));
        }
        let Some(name) = args.get("name").and_then(|v| v.as_str()) else {
            return Err("ValueError: pass a feed id or name".to_string());
        };
        let key = (chat_id.to_string(), name.trim().to_string());
        if let Some(feed) = inner.names.get(&key).and_then(|id| inner.feeds.get(id)) {
            return Ok(feed.clone());
        }
        inner
            .feeds
            .get(name)
            .filter(|f| f.chat_id == chat_id)
            .cloned()
            .ok_or_else(|| {
                format!("LookupError: no feed named '{name}' in this chat; see feeds.list()")
            })
    }

    fn run_token(&self, chat_id: &str, run_id: &str) -> Option<CancellationToken> {
        if run_id.is_empty() {
            return None;
        }
        let mut inner = lk(&self.inner);
        let key = (chat_id.to_string(), run_id.to_string());
        Some(
            inner
                .runs
                .entry(key)
                .or_insert_with(CancellationToken::new)
                .clone(),
        )
    }

    async fn subscribe(
        &self,
        hosts: &dyn HostFactory,
        chat_id: &str,
        run_id: &str,
        args: Map<String, Value>,
    ) -> Result<Value, String> {
        let reg = parse_registration(args).map_err(value_error)?;
        let (feed, replaced) = match self.reserve(chat_id, run_id, reg)? {
            Reserved::Existing(feed) => {
                let mut changes = feed.changed.subscribe();
                let run = self.run_token(chat_id, run_id);
                while lk(&feed.state).phase == Phase::Arming {
                    wait_changed(&mut changes, None, run.as_ref()).await?;
                }
                if self.feed(chat_id, &feed.id).is_none() {
                    return Err("RuntimeError: feed registration did not finish".into());
                }
                return Ok(feed.handle_json(true));
            }
            Reserved::New(feed, replaced) => (feed, replaced),
        };
        let mut guard = ArmGuard {
            registry: self,
            feed: feed.clone(),
            done: false,
        };
        if let Some(old) = replaced {
            old.with(|st, now, fx| {
                st.invalidate_wakes();
                st.begin_end("replaced", EndMode::Manual, now, fx);
            });
            hosts.cancel_wakes(chat_id, &old.id).await;
        }
        let host = hosts
            .host(chat_id, &feed.id)
            .await
            .map_err(|e| format!("RuntimeError: feed registration failed: {e}"))?;
        *lk(&feed.host) = Some(host.clone());
        let (tx, rx) = mpsc::unbounded_channel::<(Value, Value, usize)>();
        lk(&feed.state).delivery = Some(tx);
        let delivery = spawn_delivery(&feed, host.clone(), rx);
        let ticker = spawn_ticker(&feed, host.shutdown());
        {
            let mut tasks = lk(&feed.tasks);
            tasks.delivery = Some(delivery);
            tasks.ticker = Some(ticker);
        }
        let spec = lk(&feed.state).spec_json.clone();
        if needs_arm(&spec) {
            let media_cancel = feed.attach_cancel.child_token();
            let armed = host
                .arm(
                    spec,
                    feed.source_cancel.clone(),
                    feed.finish.clone(),
                    media_cancel,
                )
                .await
                .map_err(|e| format!("RuntimeError: feed registration failed: {e}"))?;
            if let Some(worker) = armed {
                // Mark it running before the monitor can observe its end.
                lk(&feed.state).worker_running = true;
                let monitor = spawn_monitor(&feed, worker);
                lk(&feed.tasks).monitor = Some(monitor);
            }
        }
        let initial = self.initial_channel_values(&feed);
        guard.done = true;
        feed.commit(initial);
        Ok(feed.handle_json(false))
    }

    fn reserve(&self, chat_id: &str, run_id: &str, reg: Registration) -> Result<Reserved, String> {
        let mut guard = lk(&self.inner);
        let inner = &mut *guard;
        let mut replaced = None;
        if let Some(name) = &reg.name {
            let key = (chat_id.to_string(), name.clone());
            let existing = inner
                .names
                .get(&key)
                .and_then(|id| inner.feeds.get(id))
                .cloned();
            if let Some(old) = existing {
                let same = lk(&old.state).identities.contains(&reg.identity);
                if same && !reg.replace {
                    return Ok(Reserved::Existing(old));
                }
                if !reg.replace {
                    return Err(format!(
                        "ValueError: feed '{name}' already exists with a different spec (id {}); use update() for timing or delivery changes, or subscribe(..., replace=True)",
                        old.id
                    ));
                }
                replaced = Some(old);
            }
        }
        prune_ended(inner, chat_id);
        let id = format!("feed-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
        let name = match &reg.name {
            Some(n) => n.clone(),
            None => {
                let base = format!("{}-{}", reg.sources[0].kind, &id[5..11]);
                let mut name = base.clone();
                let mut n = 1;
                while inner
                    .names
                    .contains_key(&(chat_id.to_string(), name.clone()))
                {
                    n += 1;
                    name = format!("{base}-{n}");
                }
                name
            }
        };
        let feed = new_feed(id.clone(), name.clone(), chat_id, run_id, reg);
        inner.feeds.insert(id.clone(), feed.clone());
        inner.names.insert((chat_id.to_string(), name), id);
        for (_, ch) in &feed.channels {
            inner
                .channels
                .entry((chat_id.to_string(), ch.clone()))
                .or_insert_with(new_channel);
        }
        if !run_id.is_empty() {
            inner
                .runs
                .entry((chat_id.to_string(), run_id.to_string()))
                .or_insert_with(CancellationToken::new);
        }
        Ok(Reserved::New(feed, replaced))
    }

    fn abort_registration(&self, feed: &Arc<Feed>) {
        {
            let mut inner = lk(&self.inner);
            inner.feeds.remove(&feed.id);
            let key = (feed.chat_id.clone(), feed.name.clone());
            if inner.names.get(&key) == Some(&feed.id) {
                inner.names.remove(&key);
            }
        }
        {
            let mut guard = lk(&feed.state);
            let st = &mut *guard;
            st.phase = Phase::Ended;
            st.end_reason = Some("registration failed".to_string());
            st.delivery = None;
            st.arming.clear();
            st.media_released = true;
            st.released = true;
        }
        feed.drained.store(true, Ordering::Release);
        feed.changed.send_modify(|v| *v = v.wrapping_add(1));
        feed.discard.cancel();
        feed.finish.cancel();
        feed.source_cancel.cancel();
        feed.release();
    }

    fn initial_channel_values(&self, feed: &Arc<Feed>) -> Vec<(usize, Value)> {
        if feed.channels.is_empty() || !lk(&feed.state).opts.initial {
            return Vec::new();
        }
        let inner = lk(&self.inner);
        feed.channels
            .iter()
            .filter_map(|(i, name)| {
                let key = (feed.chat_id.clone(), name.clone());
                inner
                    .channels
                    .get(&key)
                    .and_then(|c| c.last.clone())
                    .map(|v| (*i, v))
            })
            .collect()
    }

    fn read(&self, chat_id: &str, args: &Map<String, Value>) -> Result<Value, String> {
        let feed = self.lookup(chat_id, args)?;
        let after = arg_u64(args, "after", 0)?;
        let limit =
            (arg_u64(args, "limit", DEFAULT_READ_LIMIT as u64)? as usize).clamp(1, MAX_READ_LIMIT);
        let st = lk(&feed.state);
        let page: Vec<&Item> = st
            .items
            .iter()
            .filter(|i| i.seq > after)
            .take(limit)
            .collect();
        let next = match page.last() {
            Some(i) => i.seq,
            None if st.items.is_empty() => after.max(st.last_seq),
            None => after,
        };
        let upto = page.first().map(|i| i.seq).unwrap_or(st.last_seq + 1);
        let more = st.items.back().map(|i| i.seq > next).unwrap_or(false);
        let items: Vec<Value> = page.iter().map(|i| i.to_json(&st.id, true)).collect();
        Ok(json!({
            "items": items,
            "next": next,
            "oldest": st.items.front().map(|i| i.seq),
            "latest": st.last_seq,
            "more": more,
            "gap": st.gap_info(after, upto),
            "state": st.phase.label(),
        }))
    }

    /// Wait for the first item after `after` (a reader-owned cursor).
    async fn next(
        &self,
        chat_id: &str,
        run_id: &str,
        args: &Map<String, Value>,
    ) -> Result<Value, String> {
        let feed = self.lookup(chat_id, args)?;
        let after = arg_u64(args, "after", 0)?;
        let deadline = arg_deadline(args, "timeout")?;
        let run = self.run_token(chat_id, run_id);
        let mut rx = feed.changed.subscribe();
        loop {
            {
                let st = lk(&feed.state);
                if let Some(item) = st.items.iter().find(|i| i.seq > after) {
                    return Ok(json!({
                        "item": item.to_json(&st.id, true),
                        "cursor": item.seq,
                        "gap": st.gap_info(after, item.seq),
                        "timeout": false,
                        "ended": false,
                        "state": st.phase.label(),
                        "end_reason": st.end_reason,
                    }));
                }
                if st.phase == Phase::Ended {
                    return Ok(json!({
                        "item": null,
                        "cursor": after,
                        "gap": st.gap_info(after, st.last_seq + 1),
                        "timeout": false,
                        "ended": true,
                        "state": st.phase.label(),
                        "end_reason": st.end_reason,
                    }));
                }
            }
            if let Waited::Timeout = wait_changed(&mut rx, deadline, run.as_ref()).await? {
                let st = lk(&feed.state);
                return Ok(json!({
                    "item": null,
                    "cursor": after,
                    "gap": null,
                    "timeout": true,
                    "ended": false,
                    "state": st.phase.label(),
                    "end_reason": st.end_reason,
                }));
            }
        }
    }

    async fn get_item(
        &self,
        chat_id: &str,
        run_id: &str,
        args: &Map<String, Value>,
    ) -> Result<Value, String> {
        let feed = self.lookup(chat_id, args)?;
        let seq = args
            .get("seq")
            .and_then(|v| v.as_u64())
            .ok_or("ValueError: 'seq' must be a positive integer")?;
        let complete = match args.get("wait_for") {
            None | Some(Value::Null) => false,
            Some(Value::String(s)) if s == "complete" => true,
            Some(_) => return Err("ValueError: wait_for must be None or 'complete'".to_string()),
        };
        let deadline = arg_deadline(args, "timeout")?;
        let run = self.run_token(chat_id, run_id);
        let mut rx = feed.changed.subscribe();
        loop {
            {
                let st = lk(&feed.state);
                match st.item_ref(seq) {
                    Some(item) if !complete || item.is_terminal() || st.phase == Phase::Ended => {
                        return Ok(
                            json!({"item": item.to_json(&st.id, true), "timeout": false, "evicted": false}),
                        );
                    }
                    Some(_) => {}
                    None if seq <= st.last_seq => {
                        return Ok(json!({"item": null, "timeout": false, "evicted": true}));
                    }
                    None if !complete || st.phase == Phase::Ended => {
                        return Ok(json!({"item": null, "timeout": false, "evicted": false}));
                    }
                    None => {}
                }
            }
            if let Waited::Timeout = wait_changed(&mut rx, deadline, run.as_ref()).await? {
                let st = lk(&feed.state);
                let item = st
                    .item_ref(seq)
                    .map(|i| i.to_json(&st.id, true))
                    .unwrap_or(Value::Null);
                return Ok(json!({"item": item, "timeout": true, "evicted": false}));
            }
        }
    }

    /// Items whose revision changed after a version cursor (part deltas).
    async fn changes(
        &self,
        chat_id: &str,
        run_id: &str,
        args: &Map<String, Value>,
    ) -> Result<Value, String> {
        let feed = self.lookup(chat_id, args)?;
        let after = arg_u64(args, "after", 0)?;
        let limit = (arg_u64(args, "limit", 50)? as usize).clamp(1, MAX_READ_LIMIT);
        let poll = match args.get("timeout") {
            None | Some(Value::Null) => true,
            Some(v) => v.as_f64() == Some(0.0),
        };
        let deadline = if poll {
            None
        } else {
            arg_deadline(args, "timeout")?
        };
        let run = self.run_token(chat_id, run_id);
        let mut rx = feed.changed.subscribe();
        loop {
            {
                let st = lk(&feed.state);
                let mut changed: Vec<&Item> =
                    st.items.iter().filter(|i| i.version > after).collect();
                changed.sort_by_key(|i| i.version);
                let more = changed.len() > limit;
                changed.truncate(limit);
                let ended = st.phase == Phase::Ended;
                if let Some(last) = changed.last() {
                    let cursor = last.version;
                    let items: Vec<Value> =
                        changed.iter().map(|i| i.to_json(&st.id, true)).collect();
                    return Ok(
                        json!({"items": items, "cursor": cursor, "more": more, "timeout": false, "ended": ended}),
                    );
                }
                if ended || poll {
                    let cursor = if ended { after.max(st.version) } else { after };
                    return Ok(
                        json!({"items": [], "cursor": cursor, "more": false, "timeout": false, "ended": ended}),
                    );
                }
            }
            if let Waited::Timeout = wait_changed(&mut rx, deadline, run.as_ref()).await? {
                return Ok(
                    json!({"items": [], "cursor": after, "more": false, "timeout": true, "ended": false}),
                );
            }
        }
    }

    fn channel(&self, chat_id: &str, args: &Map<String, Value>) -> Result<Value, String> {
        let name = args
            .get("name")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        validate_name(&name).map_err(value_error)?;
        let feeds: Vec<Arc<Feed>> = {
            let mut inner = lk(&self.inner);
            inner
                .channels
                .entry((chat_id.to_string(), name.clone()))
                .or_insert_with(new_channel);
            inner
                .feeds
                .values()
                .filter(|f| f.chat_id == chat_id)
                .cloned()
                .collect()
        };
        let subscribers = feeds.iter().filter(|f| f.listens_to(&name)).count();
        let (id, emitted) = {
            let inner = lk(&self.inner);
            inner
                .channels
                .get(&(chat_id.to_string(), name.clone()))
                .map(|c| (c.id.clone(), c.emitted))
                .unwrap_or_default()
        };
        Ok(json!({
            "name": name,
            "id": id,
            "descriptor": {"domain": "channel", "target": {"channel": name}, "kind": "emit", "options": {}},
            "subscribers": subscribers,
            "emitted": emitted,
        }))
    }

    /// Publish a Python value to every feed of this chat that listens to the channel.
    fn emit(&self, chat_id: &str, args: &Map<String, Value>) -> Result<Value, String> {
        for key in args.keys() {
            if !matches!(
                key.as_str(),
                "channel" | "value" | "summary" | "kind" | "parts"
            ) {
                return Err(format!("ValueError: unknown emit argument '{key}'"));
            }
        }
        let name = args
            .get("channel")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .ok_or("ValueError: emit needs a channel name")?;
        let value = args.get("value").cloned().unwrap_or(Value::Null);
        let size = value.to_string().len();
        if size > MAX_DATA_BYTES {
            return Err(format!(
                "ValueError: emitted value is {size} bytes, over the {MAX_DATA_BYTES}-byte limit; emit a summary or save an artifact"
            ));
        }
        let mut obs = Map::new();
        let kind = args.get("kind").and_then(|k| k.as_str()).unwrap_or("emit");
        obs.insert("kind".into(), json!(kind));
        if let Some(s) = args.get("summary").and_then(|s| s.as_str()) {
            obs.insert("summary".into(), json!(s));
        }
        let data = match value {
            Value::Object(_) => value,
            other => json!({"value": other}),
        };
        obs.insert("data".into(), data);
        match args.get("parts") {
            None | Some(Value::Null) => {}
            Some(p @ Value::Array(_)) => {
                obs.insert("parts".into(), p.clone());
            }
            Some(_) => return Err("ValueError: 'parts' must be a list".to_string()),
        }
        let obs = Value::Object(obs);
        let feeds: Vec<Arc<Feed>> = {
            let mut inner = lk(&self.inner);
            let key = (chat_id.to_string(), name.clone());
            let Some(ch) = inner.channels.get_mut(&key) else {
                return Err(format!(
                    "LookupError: unknown channel '{name}'; create it with feeds.channel(name)"
                ));
            };
            ch.emitted += 1;
            ch.last = Some(obs.clone());
            inner
                .feeds
                .values()
                .filter(|f| f.chat_id == chat_id)
                .cloned()
                .collect()
        };
        let mut results = Vec::new();
        let mut accepted = 0;
        for feed in feeds {
            for (index, ch) in feed.channels.iter() {
                if *ch != name {
                    continue;
                }
                let outcome = feed.publish(*index, obs.clone());
                if matches!(outcome, Published::Accepted(_) | Published::Folded(_)) {
                    accepted += 1;
                }
                results.push(json!({"id": feed.id, "name": feed.name, "outcome": outcome.label()}));
            }
        }
        Ok(
            json!({"channel": name, "subscribers": results.len(), "accepted": accepted, "results": results}),
        )
    }

    /// Engine-side list for the GUI and automation: one status per feed of
    /// the chat (live first), each with its latest `items`.
    pub fn list_json(&self, chat_id: &str, items: usize, media: bool) -> Value {
        let feeds: Vec<Arc<Feed>> = {
            let inner = lk(&self.inner);
            inner
                .feeds
                .values()
                .filter(|f| f.chat_id == chat_id)
                .cloned()
                .collect()
        };
        let mut rows: Vec<(bool, i64, String, Value)> = feeds
            .iter()
            .map(|f| {
                let st = lk(&f.state);
                (
                    st.phase == Phase::Ended,
                    st.created_at_ms,
                    f.id.clone(),
                    st.status_json(items, media),
                )
            })
            .collect();
        rows.sort_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2)));
        Value::Array(rows.into_iter().map(|r| r.3).collect())
    }

    /// Status plus every retained item of one feed (archive snapshots).
    pub fn snapshot(&self, chat_id: &str, id: &str, media: bool) -> Option<Value> {
        self.feed(chat_id, id).map(|f| f.status(usize::MAX, media))
    }

    /// Cheap change check: the feed's monotonic `version` (bumped by every
    /// item change and state change), without serializing anything. Lets the
    /// archive skip a snapshot whose version it already persisted.
    pub fn version(&self, chat_id: &str, id: &str) -> Option<u64> {
        self.feed(chat_id, id).map(|f| lk(&f.state).version)
    }

    /// Whether a wake envelope carrying `generation` (its `wake_generation`)
    /// may still be admitted: the feed is registered for this chat and no
    /// explicit stop, Stop task, replacement or switch away from
    /// model="wake" happened since. Removed feeds are never current.
    pub fn wake_current(&self, chat_id: &str, id: &str, generation: u64) -> bool {
        self.feed(chat_id, id)
            .map(|f| lk(&f.state).wake_generation == generation)
            .unwrap_or(false)
    }

    /// Display/archive snapshot under one feed lock: status plus the latest
    /// items (256; chat="latest" keeps 1, chat="off" none). Items whose exact
    /// revision is already saved come without media bytes.
    pub(super) fn display_snapshot(
        &self,
        chat_id: &str,
        id: &str,
        saved: &HashMap<u64, u64>,
    ) -> Option<Value> {
        let feed = self.feed(chat_id, id)?;
        let st = lk(&feed.state);
        let mut status = st.status_json(0, false);
        let keep = match st.opts.chat.as_str() {
            "latest" => 1,
            "off" => 0,
            _ => 256,
        };
        let skip = st.items.len().saturating_sub(keep);
        let items: Vec<Value> = st
            .items
            .iter()
            .skip(skip)
            .map(|i| i.to_json(&st.id, saved.get(&i.seq) != Some(&i.revision)))
            .collect();
        status["items"] = Value::Array(items);
        Some(status)
    }

    /// Whether the chat still has a feed that collects, owes delivery or has
    /// not drained its delivery queue yet (chat="off" feeds included).
    pub fn has_live(&self, chat_id: &str) -> bool {
        let feeds: Vec<Arc<Feed>> = {
            let inner = lk(&self.inner);
            inner
                .feeds
                .values()
                .filter(|f| f.chat_id == chat_id)
                .cloned()
                .collect()
        };
        feeds.iter().any(|f| {
            let st = lk(&f.state);
            st.phase != Phase::Ended || !st.released || !f.drained.load(Ordering::Acquire)
        })
    }

    /// Source worker entry point: one observation from `sources[source_index]`.
    pub async fn publish(
        &self,
        chat_id: &str,
        id: &str,
        source_index: usize,
        obs: Value,
    ) -> Published {
        match self.feed(chat_id, id) {
            Some(feed) => feed.publish(source_index, obs),
            None => Published::Unknown,
        }
    }

    /// Intermediate attachment state, e.g. `{"state": "collecting"}`.
    pub async fn patch_part(
        &self,
        chat_id: &str,
        id: &str,
        seq: u64,
        part_id: &str,
        patch: Value,
    ) -> bool {
        let Some(feed) = self.feed(chat_id, id) else {
            return false;
        };
        feed.with(|st, now, fx| st.patch(seq, part_id, &patch, false, now, fx))
    }

    /// A source lost observations; readers see it as gap metadata.
    pub fn source_gap(&self, chat_id: &str, id: &str, source_index: usize, reason: &str) {
        if let Some(feed) = self.feed(chat_id, id) {
            feed.with(|st, _, fx| {
                if st.phase != Phase::Ended {
                    st.add_gap(Some(source_index), reason);
                    fx.notify = true;
                }
            });
        }
    }

    /// A source stopped for good. The feed ends when none can produce.
    pub fn source_ended(&self, chat_id: &str, id: &str, source_index: usize, reason: &str) {
        if let Some(feed) = self.feed(chat_id, id) {
            feed.with(|st, now, fx| {
                if st.phase == Phase::Ended {
                    return;
                }
                st.add_gap(Some(source_index), &format!("source ended: {reason}"));
                st.source_done(source_index, reason, now, fx);
                fx.notify = true;
            });
        }
    }

    fn chat_feeds(&self, chat_id: &str) -> Vec<Arc<Feed>> {
        let inner = lk(&self.inner);
        inner
            .feeds
            .values()
            .filter(|f| f.chat_id == chat_id)
            .cloned()
            .collect()
    }

    /// The Python run ended: fail its waits, end `scope="run"` feeds and
    /// release model deliveries held behind it.
    pub fn end_run(&self, chat_id: &str, run_id: &str) {
        if run_id.is_empty() {
            return;
        }
        let token = lk(&self.inner)
            .runs
            .remove(&(chat_id.to_string(), run_id.to_string()));
        if let Some(token) = token {
            token.cancel();
        }
        for feed in self.chat_feeds(chat_id) {
            if feed.run_id != run_id {
                continue;
            }
            let run_scoped = feed.scope == "run";
            let deferred = RESULT_FEEDS
                .try_with(|batch| batch.borrow_mut().0.push(Arc::downgrade(&feed)))
                .is_ok();
            feed.with(|st, now, fx| {
                if !deferred {
                    st.release_hold(now, fx);
                }
                if run_scoped {
                    st.begin_end("run_ended", EndMode::Auto, now, fx);
                }
            });
        }
    }

    /// A dropped Python task has no result boundary to absorb its held notifications.
    pub fn abandon_run(&self, chat_id: &str, run_id: &str) {
        RESULT_FEEDS.sync_scope(Default::default(), || self.end_run(chat_id, run_id));
    }

    /// The owning task turn ended: end `scope="turn"` feeds gracefully.
    pub fn end_turn(&self, chat_id: &str) {
        for feed in self.chat_feeds(chat_id) {
            if feed.scope == "turn" {
                feed.with(|st, now, fx| st.begin_end("turn_ended", EndMode::Auto, now, fx));
            }
        }
    }

    /// Explicit Stop task: end run/turn feeds, cancel pending wakes and pause
    /// chat feeds that could wake the chat again. A stop handler that holds the
    /// chat's lock runs [`Self::stop_task_now`] under it and
    /// [`Self::withdraw_stopped_wakes`] after releasing it instead.
    pub async fn stop_task(&self, app: &AppState, chat_id: &str) {
        let stopped = self.stop_task_now(chat_id);
        self.withdraw_stopped_wakes(app, chat_id, stopped).await;
    }

    #[cfg(test)]
    pub(crate) async fn stop_task_with(&self, hosts: &dyn HostFactory, chat_id: &str) {
        let stopped = self.stop_task_now(chat_id);
        Self::cancel_stopped_wakes(hosts, chat_id, stopped).await;
    }

    /// The synchronous part of Stop task, for a stop handler that holds the
    /// chat's lock: cancels the chat's run waits, makes every queued wake stale
    /// (`wake_current` turns false), ends run/turn feeds and pauses waking chat
    /// feeds before that lock is released, so a wake waiting on the lock is
    /// refused when it takes it. Never awaits nor takes the chat's lock.
    /// Returns the feeds whose pending wakes [`Self::withdraw_stopped_wakes`]
    /// withdraws once the lock is released.
    pub fn stop_task_now(&self, chat_id: &str) -> Vec<String> {
        let tokens: Vec<CancellationToken> = {
            let mut inner = lk(&self.inner);
            let keys: Vec<(String, String)> = inner
                .runs
                .keys()
                .filter(|(c, _)| c.as_str() == chat_id)
                .cloned()
                .collect();
            keys.iter().filter_map(|k| inner.runs.remove(k)).collect()
        };
        for token in tokens {
            token.cancel();
        }
        let mut affected = Vec::new();
        for feed in self.chat_feeds(chat_id) {
            let short = feed.scope == "run" || feed.scope == "turn";
            feed.with(|st, now, fx| {
                // Queued wakes of every feed go stale, also ending/ended ones.
                st.invalidate_wakes();
                st.hold_run = false;
                st.held_seen.clear();
                if st.phase == Phase::Ended {
                    return;
                }
                if st.phase == Phase::Ending {
                    st.wakes_allowed = false;
                }
                if short {
                    st.begin_end("task_stopped", EndMode::Manual, now, fx);
                } else if st.opts.model == "wake" {
                    st.pause(now, fx);
                }
            });
            affected.push(feed.id.clone());
        }
        affected
    }

    /// The part of Stop task after the chat's lock is released: withdraws what
    /// the feeds [`Self::stop_task_now`] stopped still have pending in the
    /// chat. Takes the chat's lock.
    pub async fn withdraw_stopped_wakes(
        &self,
        app: &AppState,
        chat_id: &str,
        stopped: Vec<String>,
    ) {
        Self::cancel_stopped_wakes(
            &AppHostFactory {
                app,
            },
            chat_id,
            stopped,
        )
        .await;
    }

    async fn cancel_stopped_wakes(hosts: &dyn HostFactory, chat_id: &str, stopped: Vec<String>) {
        for id in stopped {
            hosts.cancel_wakes(chat_id, &id).await;
        }
    }

    /// Chat disposal: stop and forget every feed and channel of the chat
    /// without further deliveries.
    pub fn end_chat(&self, chat_id: &str) {
        let (feeds, tokens) = {
            let mut guard = lk(&self.inner);
            let inner = &mut *guard;
            let ids: Vec<String> = inner
                .feeds
                .iter()
                .filter(|(_, f)| f.chat_id == chat_id)
                .map(|(k, _)| k.clone())
                .collect();
            let feeds: Vec<Arc<Feed>> =
                ids.iter().filter_map(|id| inner.feeds.remove(id)).collect();
            inner.names.retain(|(c, _), _| c.as_str() != chat_id);
            inner.channels.retain(|(c, _), _| c.as_str() != chat_id);
            let keys: Vec<(String, String)> = inner
                .runs
                .keys()
                .filter(|(c, _)| c.as_str() == chat_id)
                .cloned()
                .collect();
            let tokens: Vec<CancellationToken> =
                keys.iter().filter_map(|k| inner.runs.remove(k)).collect();
            (feeds, tokens)
        };
        for token in tokens {
            token.cancel();
        }
        for feed in feeds {
            feed.dispose();
        }
    }
}

impl Feed {
    fn publish(self: &Arc<Self>, index: usize, obs: Value) -> Published {
        self.with(|st, now, fx| st.publish(index, obs, now, fx))
    }
}

fn new_channel() -> Channel {
    Channel {
        id: format!(
            "channel-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..12]
        ),
        last: None,
        emitted: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[derive(Default)]
    struct Recorder {
        envelopes: Mutex<Vec<Value>>,
        arms: Mutex<Vec<Value>>,
        attaches: Mutex<Vec<(u64, String)>>,
        cancelled_wakes: Mutex<Vec<String>>,
        arm_error: Mutex<Option<String>>,
        gate: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        attach_delay: Mutex<Option<Duration>>,
        deliver_delay: Mutex<Option<Duration>>,
        releases: AtomicUsize,
        drained: AtomicUsize,
        hold_worker: AtomicBool,
        /// The worker ignores both tokens; only an abort ends it.
        stubborn_worker: AtomicBool,
        worker_dropped: Arc<AtomicBool>,
        shutdown: CancellationToken,
    }

    /// Flags the worker future as dropped (normal end or abort).
    struct DropFlag(Arc<AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    struct TestHost(Arc<Recorder>);

    #[async_trait]
    impl FeedHost for TestHost {
        fn result_context(&self, _spec: &Value, items: &[Value], status: &Value) {
            lk(&self.0.envelopes)
                .push(json!({"event":"result", "feed":status, "items":items, "wake":false}));
        }
        async fn arm(
            &self,
            spec: Value,
            cancel: CancellationToken,
            finish: CancellationToken,
            _media_cancel: CancellationToken,
        ) -> Result<Option<JoinHandle<()>>, String> {
            lk(&self.0.arms).push(spec);
            let gate = lk(&self.0.gate).take();
            if let Some(gate) = gate {
                let _ = gate.await;
            }
            if let Some(e) = lk(&self.0.arm_error).clone() {
                return Err(e);
            }
            let hold = self.0.hold_worker.load(Ordering::SeqCst);
            let stubborn = self.0.stubborn_worker.load(Ordering::SeqCst);
            let flag = DropFlag(self.0.worker_dropped.clone());
            Ok(Some(tokio::spawn(async move {
                let _flag = flag;
                if stubborn {
                    std::future::pending::<()>().await;
                } else if hold {
                    cancel.cancelled().await;
                } else {
                    tokio::select! {
                        _ = cancel.cancelled() => {}
                        _ = finish.cancelled() => {}
                    }
                }
            })))
        }

        async fn attach(
            &self,
            seq: u64,
            part_id: String,
            _request: Value,
            _item: Value,
            cancel: CancellationToken,
        ) -> Result<Value, String> {
            lk(&self.0.attaches).push((seq, part_id));
            let delay = *lk(&self.0.attach_delay);
            if let Some(d) = delay {
                tokio::select! {
                    _ = tokio::time::sleep(d) => {}
                    _ = cancel.cancelled() => return Err("cancelled".to_string()),
                }
            }
            Ok(json!({"m_type": "image/png", "m_content": "aGk="}))
        }

        async fn deliver(&self, _spec: Value, envelope: Value) {
            let delay = *lk(&self.0.deliver_delay);
            if let Some(d) = delay {
                tokio::time::sleep(d).await;
            }
            lk(&self.0.envelopes).push(envelope);
        }

        fn release_media(&self) {
            self.0.releases.fetch_add(1, Ordering::SeqCst);
        }

        fn shutdown(&self) -> CancellationToken {
            self.0.shutdown.clone()
        }

        async fn drained(&self) {
            self.0.drained.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct TestHosts(Arc<Recorder>);

    #[async_trait]
    impl HostFactory for TestHosts {
        async fn host(&self, _chat_id: &str, _id: &str) -> Result<Arc<dyn FeedHost>, String> {
            Ok(Arc::new(TestHost(self.0.clone())))
        }

        async fn media_capabilities(&self) -> Value {
            json!({"video": false})
        }

        async fn cancel_wakes(&self, _chat_id: &str, id: &str) {
            lk(&self.0.cancelled_wakes).push(id.to_string());
        }
    }

    const CHAT: &str = "chat-1";

    struct Env {
        reg: Registry,
        rec: Arc<Recorder>,
        hosts: TestHosts,
    }

    impl Env {
        fn new() -> Self {
            let rec = Arc::new(Recorder::default());
            Env {
                reg: Registry::default(),
                hosts: TestHosts(rec.clone()),
                rec,
            }
        }

        async fn op(&self, run: &str, op: &str, args: Value) -> Result<Value, String> {
            self.reg
                .execute_with(&self.hosts, CHAT, run, op, args)
                .await
        }

        async fn ok(&self, op: &str, args: Value) -> Value {
            match self.op("", op, args).await {
                Ok(v) => v,
                Err(e) => panic!("{op} failed: {e}"),
            }
        }

        fn envelopes(&self) -> Vec<Value> {
            lk(&self.rec.envelopes).clone()
        }

        fn events(&self, event: &str) -> Vec<Value> {
            self.envelopes()
                .into_iter()
                .filter(|e| e["event"] == event)
                .collect()
        }

        fn wakes(&self) -> Vec<Value> {
            self.envelopes()
                .into_iter()
                .filter(|e| e["wake"] == true)
                .collect()
        }
    }

    /// Let delivery, ticker and attachment tasks run without advancing time.
    async fn settle() {
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
    }

    fn chan(name: &str) -> Value {
        json!({"domain": "channel", "target": {"channel": name}, "kind": "emit", "options": {}})
    }

    fn browser(kind: &str, options: Value) -> Value {
        json!({"domain": "browser", "target": {"tab_id": "t1"}, "kind": kind, "options": options})
    }

    fn id_of(handle: &Value) -> String {
        handle["id"].as_str().expect("feed id").to_string()
    }

    #[tokio::test(start_paused = true)]
    async fn channel_items_reach_independent_readers_and_pages() {
        let env = Env::new();
        let ch = env.ok("channel", json!({"name": "progress"})).await;
        assert_eq!(ch["descriptor"]["target"]["channel"], "progress");
        let sub = env
            .ok(
                "subscribe",
                json!({"sources": [ch["descriptor"].clone()], "name": "p", "model": "off"}),
            )
            .await;
        let id = id_of(&sub);
        assert_eq!(sub["state"], "running");
        for i in 1..=3 {
            env.ok("emit", json!({"channel": "progress", "value": {"done": i}}))
                .await;
        }
        let a = env
            .ok("next", json!({"id": id, "after": 0, "timeout": 0}))
            .await;
        assert_eq!(a["item"]["seq"], 1);
        assert_eq!(a["item"]["data"]["done"], 1);
        assert_eq!(a["cursor"], 1);
        let b = env
            .ok("next", json!({"id": id, "after": 0, "timeout": 0}))
            .await;
        assert_eq!(b["item"]["seq"], 1, "a second reader keeps its own cursor");
        let page = env
            .ok("read", json!({"id": id, "after": 1, "limit": 1}))
            .await;
        assert_eq!(page["items"].as_array().unwrap().len(), 1);
        assert_eq!(page["items"][0]["seq"], 2);
        assert_eq!(page["next"], 2);
        assert_eq!(page["more"], true);
        assert!(page["gap"].is_null());
        let status = env.ok("status", json!({"id": id})).await;
        assert_eq!(status["emitted"], 3);
        settle().await;
        assert_eq!(env.events("item").len(), 3);
        assert_eq!(env.events("state")[0]["change"], "started");
        let caps = env.ok("capabilities", json!({})).await;
        assert_eq!(caps["media"]["video"], false);
        assert!(caps["registry"]["domains"]
            .as_array()
            .unwrap()
            .contains(&json!("timer")));
    }

    #[tokio::test(start_paused = true)]
    async fn named_subscription_is_reused_and_needs_replace_for_a_new_spec() {
        let env = Env::new();
        let spec = json!({"sources": [chan("c")], "name": "watch", "model": "off"});
        let first = env.ok("subscribe", spec.clone()).await;
        let again = env.ok("subscribe", spec.clone()).await;
        assert_eq!(first["id"], again["id"]);
        assert_eq!(again["reused"], true);
        let changed = json!({"sources": [chan("c")], "name": "watch", "model": "next"});
        let err = env.op("", "subscribe", changed).await.unwrap_err();
        assert!(err.starts_with("ValueError:"), "{err}");
        let replaced = env
            .ok(
                "subscribe",
                json!({"sources": [chan("c")], "name": "watch", "model": "next", "replace": true}),
            )
            .await;
        assert_ne!(replaced["id"], first["id"]);
        let old = env.ok("status", json!({"id": first["id"]})).await;
        assert_eq!(old["state"], "ended");
        assert_eq!(old["end_reason"], "replaced");
        assert_eq!(lk(&env.rec.cancelled_wakes).clone(), vec![id_of(&first)]);
        let opened = env.ok("open", json!({"name": "watch"})).await;
        assert_eq!(opened["id"], replaced["id"]);
        assert_eq!(opened["cursor"], 0);
        let a = env
            .ok("subscribe", json!({"sources": [chan("c")], "model": "off"}))
            .await;
        let b = env
            .ok("subscribe", json!({"sources": [chan("c")], "model": "off"}))
            .await;
        assert_ne!(a["id"], b["id"], "anonymous subscriptions are never reused");
        let missing = env
            .op("", "open", json!({"name": "nope"}))
            .await
            .unwrap_err();
        assert!(missing.starts_with("LookupError:"), "{missing}");
    }

    #[tokio::test(start_paused = true)]
    async fn invalid_registrations_are_rejected_without_side_effects() {
        let env = Env::new();
        let cases = vec![
            json!({"sources": []}),
            json!({"sources": [chan("c")], "chat": "off", "model": "wake"}),
            json!({"sources": [chan("c")], "max_events": 0}),
            json!({"sources": [chan("c")], "bogus": 1}),
            json!({"sources": [chan("c")], "wake_at": "complete"}),
            json!({"sources": [chan("c")], "debounce": 2, "max_wait": 1}),
            json!({"sources": [chan("c")], "model": "wake", "push": "preempt"}),
            json!({"sources": [chan("c")], "duration": -1}),
            json!({"sources": [browser("response", json!({"status": "9xx"}))]}),
            json!({"sources": [browser("pixels_changed", json!({"ratio": 1.5}))]}),
            json!({"sources": [browser("clip", json!({"before": 0, "after": 0}))]}),
            json!({"sources": [browser("console", json!({"regex": "("}))]}),
            json!({"sources": [{"domain": "timer", "kind": "every", "options": {"every": 0}}]}),
            json!({"sources": [{"domain": "mail", "kind": "x"}]}),
            json!({"sources": [chan("c")], "include": [{"domain": "timer", "kind": "image"}]}),
            json!({"sources": [chan("c")], "include": [{"domain": "browser", "kind": "video"}]}),
            json!({"sources": [chan("c")], "include": [{"domain": "browser", "kind": "text"}]}),
        ];
        for args in cases {
            let err = env
                .op("", "subscribe", args.clone())
                .await
                .expect_err(&args.to_string());
            assert!(err.starts_with("ValueError:"), "{args}: {err}");
        }
        assert_eq!(env.ok("list", json!({})).await, json!([]));
        assert!(lk(&env.rec.arms).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn identical_events_fold_into_one_item_with_one_wake() {
        let env = Env::new();
        env.ok("channel", json!({"name": "errors"})).await;
        let sub = env
            .ok(
                "subscribe",
                json!({"sources": [chan("errors")], "dedupe": 5, "model": "wake", "cooldown": 0}),
            )
            .await;
        let id = id_of(&sub);
        for _ in 0..100 {
            env.ok(
                "emit",
                json!({"channel": "errors", "value": {"message": "boom"}}),
            )
            .await;
        }
        env.ok(
            "emit",
            json!({"channel": "errors", "value": {"message": "other"}}),
        )
        .await;
        let page = env.ok("read", json!({"id": id})).await;
        let items = page["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["repeats"], 100);
        assert_eq!(items[1]["repeats"], 1);
        tokio::time::sleep(Duration::from_secs(1)).await;
        settle().await;
        let wakes = env.wakes();
        assert_eq!(wakes.len(), 2, "one wake per distinct incident: {wakes:?}");
        assert_eq!(wakes[0]["wake_key"], format!("feed:{id}:1"));
        let updates = env.events("update");
        assert_eq!(updates.last().unwrap()["items"][0]["repeats"], 100);
        assert_eq!(env.ok("status", json!({"id": id})).await["coalesced"], 99);
        tokio::time::sleep(Duration::from_secs(5)).await;
        env.ok(
            "emit",
            json!({"channel": "errors", "value": {"message": "boom"}}),
        )
        .await;
        let page = env.ok("read", json!({"id": id, "after": 2})).await;
        assert_eq!(
            page["items"][0]["seq"], 3,
            "a repeat after the window is a new item"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_job_result_absorbs_held_items_once_and_a_later_incident_still_wakes() {
        let env = Env::new();
        env.ok("channel", json!({"name":"ci"})).await;
        let sub = env
            .op(
                "run",
                "subscribe",
                json!({"sources":[chan("ci")],"model":"wake","cooldown":0}),
            )
            .await
            .unwrap();
        let id = id_of(&sub);
        env.ok("emit", json!({"channel":"ci", "summary":"one"}))
            .await;
        let batch = RESULT_FEEDS
            .scope(Default::default(), async {
                env.reg.end_run(CHAT, "run");
                RESULT_FEEDS.with(|slot| slot.take())
            })
            .await;
        env.ok("emit", json!({"channel":"ci", "summary":"two"}))
            .await;
        settle().await;
        assert!(env.wakes().is_empty());
        assert_eq!(env.events("item").len(), 2);
        assert!(env.events("result").is_empty());
        batch.landed();
        assert_eq!(env.events("result")[0]["items"][1]["summary"], "two");
        assert_eq!(env.events("result")[0]["items"][0]["summary"], "one");
        assert_eq!(env.events("result").len(), 1);
        env.ok("emit", json!({"channel":"ci", "summary":"three"}))
            .await;
        settle().await;
        assert_eq!(env.wakes().len(), 1);
        assert_eq!(env.wakes()[0]["items"][0]["seq"], 3);
        assert_eq!(env.wakes()[0]["wake_key"], format!("feed:{id}:3"));
        env.reg.end_chat(CHAT);
    }

    #[tokio::test(start_paused = true)]
    async fn one_shot_wake_waits_for_the_creator_run_and_survives_auto_end() {
        let env = Env::new();
        env.ok("channel", json!({"name": "done"})).await;
        let args = json!({"sources": [chan("done")], "model": "wake", "max_events": 1});
        let sub = env.op("run-1", "subscribe", args).await.unwrap();
        let id = id_of(&sub);
        env.op(
            "run-1",
            "emit",
            json!({"channel": "done", "value": {"ok": true}}),
        )
        .await
        .unwrap();
        settle().await;
        let status = env.ok("status", json!({"id": id})).await;
        assert_eq!(status["state"], "ended");
        assert_eq!(status["end_reason"], "max_events");
        assert!(
            env.wakes().is_empty(),
            "no wake while the creator run is open"
        );
        let shown = env.events("item");
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0]["held"], true);
        assert!(env.reg.has_live(CHAT), "the feed still owes its held wake");
        env.reg.end_run(CHAT, "run-1");
        settle().await;
        let wakes = env.wakes();
        assert_eq!(wakes.len(), 1);
        assert_eq!(wakes[0]["held"], false);
        assert_eq!(wakes[0]["items"][0]["seq"], 1);
        assert!(!env.reg.has_live(CHAT));
        assert!(
            lk(&env.rec.cancelled_wakes).is_empty(),
            "automatic end never cancels wakes"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn cooldown_folds_later_incidents_into_one_trailing_wake() {
        let env = Env::new();
        env.ok("channel", json!({"name": "c"})).await;
        let sub = env
            .ok(
                "subscribe",
                json!({"sources": [chan("c")], "model": "wake", "cooldown": 10}),
            )
            .await;
        for i in 0..3 {
            env.ok("emit", json!({"channel": "c", "value": {"n": i}}))
                .await;
        }
        settle().await;
        assert_eq!(env.wakes().len(), 1);
        tokio::time::sleep(Duration::from_secs(11)).await;
        settle().await;
        let wakes = env.wakes();
        assert_eq!(wakes.len(), 2);
        assert_eq!(wakes[1]["event"], "wake");
        let seqs: Vec<u64> = wakes[1]["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["seq"].as_u64().unwrap())
            .collect();
        assert_eq!(seqs, vec![2, 3]);
        assert_eq!(wakes[1]["wake_key"], format!("feed:{}:2-3", id_of(&sub)));
    }

    #[tokio::test(start_paused = true)]
    async fn debounce_waits_for_quiet_but_max_wait_caps_it() {
        let env = Env::new();
        env.ok("channel", json!({"name": "c"})).await;
        let args = json!({"sources": [chan("c")], "model": "off", "debounce": 1, "max_wait": 2});
        let id = id_of(&env.ok("subscribe", args).await);
        for i in 0..4 {
            env.ok("emit", json!({"channel": "c", "value": {"n": i}}))
                .await;
            tokio::time::sleep(Duration::from_millis(600)).await;
        }
        let page = env.ok("read", json!({"id": id})).await;
        let items = page["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["data"]["n"], 3);
        assert_eq!(items[0]["folded"], 3);
    }

    #[tokio::test(start_paused = true)]
    async fn throttle_emits_first_then_the_latest_pending_candidate() {
        let env = Env::new();
        env.ok("channel", json!({"name": "c"})).await;
        let args = json!({"sources": [chan("c")], "model": "off", "throttle": 3});
        let id = id_of(&env.ok("subscribe", args).await);
        for i in 0..3 {
            env.ok("emit", json!({"channel": "c", "value": {"n": i}}))
                .await;
        }
        assert_eq!(
            env.ok("read", json!({"id": id})).await["items"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        tokio::time::sleep(Duration::from_secs(4)).await;
        let page = env.ok("read", json!({"id": id})).await;
        let items = page["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[1]["data"]["n"], 2);
        assert_eq!(items[1]["folded"], 1);
    }

    #[tokio::test(start_paused = true)]
    async fn batch_publishes_one_envelope_with_one_wake() {
        let env = Env::new();
        env.ok("channel", json!({"name": "c"})).await;
        let args = json!({"sources": [chan("c")], "model": "wake", "batch": 2, "batch_size": 10});
        env.ok("subscribe", args).await;
        for i in 0..3 {
            env.ok("emit", json!({"channel": "c", "value": {"n": i}}))
                .await;
        }
        settle().await;
        assert!(env.events("item").is_empty());
        tokio::time::sleep(Duration::from_secs(3)).await;
        settle().await;
        let shown = env.events("item");
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0]["items"].as_array().unwrap().len(), 3);
        assert_eq!(shown[0]["wake"], true);
        assert_eq!(env.wakes().len(), 1);
    }

    fn image_include() -> Value {
        json!({"domain": "browser", "target": {"tab_id": "t1"}, "kind": "image", "options": {}})
    }

    #[tokio::test(start_paused = true)]
    async fn captures_complete_the_item_and_wake_once_when_complete() {
        let env = Env::new();
        *lk(&env.rec.attach_delay) = Some(Duration::from_secs(2));
        let args = json!({
            "sources": [browser("exception", json!({}))],
            "include": [image_include()],
            "model": "wake",
            "wake_at": "complete",
        });
        let id = id_of(&env.ok("subscribe", args).await);
        let spec = lk(&env.rec.arms)[0].clone();
        assert_eq!(spec["include"][0]["part_id"], "image");
        assert_eq!(
            spec["include"][0]["follow"], "target",
            "captures track like sources"
        );
        assert_eq!(spec["sources"][0]["index"], 0);
        let obs = json!({"summary": "TypeError: x", "data": {"message": "x"}});
        assert_eq!(
            env.reg.publish(CHAT, &id, 0, obs).await,
            Published::Accepted(1)
        );
        settle().await;
        let first = env.ok("get", json!({"id": id, "seq": 1})).await;
        assert_eq!(first["item"]["state"], "open");
        assert_eq!(first["item"]["parts"][0]["state"], "pending");
        assert_eq!(first["item"]["summary"], "TypeError: x");
        assert!(
            env.wakes().is_empty(),
            "wake_at=complete waits for the capture"
        );
        let args = json!({"id": id, "seq": 1, "wait_for": "complete", "timeout": 10});
        let done = env.ok("get", args).await;
        assert_eq!(done["item"]["state"], "complete");
        assert_eq!(done["item"]["parts"][0]["m_type"], "image/png");
        settle().await;
        let wakes = env.wakes();
        assert_eq!(wakes.len(), 1);
        assert_eq!(wakes[0]["event"], "update");
        let late = env
            .reg
            .patch_part(CHAT, &id, 1, "image", json!({"state": "collecting"}))
            .await;
        assert!(!late, "terminal parts ignore late patches");
        assert_eq!(
            lk(&env.rec.attaches).clone(),
            vec![(1, "image".to_string())]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn manual_stop_detaches_marks_parts_and_is_idempotent() {
        let env = Env::new();
        *lk(&env.rec.attach_delay) = Some(Duration::from_secs(30));
        let args = json!({
            "sources": [browser("console", json!({"level": "error"}))],
            "include": [{"domain": "browser", "kind": "clip", "options": {"before": 1, "after": 1}}],
            "model": "wake",
        });
        let id = id_of(&env.op("run-9", "subscribe", args).await.unwrap());
        let quiet = json!({"data": {"level": "warning", "text": "meh"}});
        assert_eq!(
            env.reg.publish(CHAT, &id, 0, quiet).await,
            Published::Filtered
        );
        let loud = json!({"data": {"level": "error", "text": "bad"}});
        assert_eq!(
            env.reg.publish(CHAT, &id, 0, loud).await,
            Published::Accepted(1)
        );
        settle().await;
        env.ok("stop", json!({"id": id})).await;
        let st = env.ok("stop", json!({"id": id})).await;
        assert_eq!(st["state"], "ended");
        assert_eq!(st["end_reason"], "stopped");
        let item = env.ok("get", json!({"id": id, "seq": 1})).await;
        assert_eq!(item["item"]["parts"][0]["state"], "cancelled");
        assert_eq!(item["item"]["state"], "cancelled");
        assert_eq!(
            lk(&env.rec.cancelled_wakes).len(),
            2,
            "each explicit stop cancels wakes"
        );
        let after_stop = env
            .reg
            .publish(CHAT, &id, 0, json!({"data": {"level": "error"}}))
            .await;
        assert_eq!(after_stop, Published::Ended);
        let next = env
            .op("run-9", "next", json!({"id": id, "after": 1}))
            .await
            .unwrap();
        assert_eq!(next["ended"], true);
        env.reg.end_run(CHAT, "run-9");
        tokio::time::sleep(Duration::from_secs(40)).await;
        settle().await;
        assert!(env.wakes().is_empty(), "a stopped feed never wakes later");
        assert!(!env.reg.has_live(CHAT));
        assert!(env.rec.releases.load(Ordering::SeqCst) >= 1);
    }

    #[tokio::test(start_paused = true)]
    async fn duration_end_drains_and_admits_only_final_pieces() {
        let env = Env::new();
        env.rec.hold_worker.store(true, Ordering::SeqCst);
        let args = json!({"sources": [browser("video", json!({"segment": 10}))], "duration": 5, "model": "off"});
        let id = id_of(&env.ok("subscribe", args).await);
        tokio::time::sleep(Duration::from_secs(6)).await;
        let st = env.ok("status", json!({"id": id})).await;
        assert_eq!(st["state"], "ending");
        assert_eq!(st["end_reason"], "duration");
        let late = env
            .reg
            .publish(CHAT, &id, 0, json!({"data": {"n": 1}}))
            .await;
        assert_eq!(late, Published::Ending);
        let last = json!({"final": true, "kind": "segment", "data": {"partial": true}});
        assert_eq!(
            env.reg.publish(CHAT, &id, 0, last).await,
            Published::Accepted(1)
        );
        tokio::time::sleep(Duration::from_secs(61)).await;
        let st = env.ok("status", json!({"id": id})).await;
        assert_eq!(st["state"], "ended");
        assert_eq!(st["emitted"], 1);
    }

    #[tokio::test(start_paused = true)]
    async fn max_events_caps_final_pieces_too() {
        let env = Env::new();
        env.rec.hold_worker.store(true, Ordering::SeqCst);
        let args =
            json!({"sources": [browser("video", json!({}))], "max_events": 1, "model": "off"});
        let id = id_of(&env.ok("subscribe", args).await);
        let first = env
            .reg
            .publish(CHAT, &id, 0, json!({"data": {"n": 1}}))
            .await;
        assert_eq!(first, Published::Accepted(1));
        assert_eq!(env.ok("status", json!({"id": id})).await["state"], "ending");
        let fin = env
            .reg
            .publish(CHAT, &id, 0, json!({"final": true, "data": {"n": 2}}))
            .await;
        assert_eq!(fin, Published::Ending);
        assert_eq!(env.ok("status", json!({"id": id})).await["emitted"], 1);
    }

    fn appears() -> Value {
        json!({"domain": "desktop", "kind": "appears", "target": {}})
    }

    fn sample(mode: &str, v: Value) -> Value {
        json!({"prefiltered": true, "data": {"value": v}, "sample": {"mode": mode, "value": v}})
    }

    #[tokio::test(start_paused = true)]
    async fn samples_publish_rising_edges_and_changes_only() {
        let env = Env::new();
        let id = id_of(
            &env.ok("subscribe", json!({"sources": [appears()], "model": "off"}))
                .await,
        );
        let levels = vec![
            (json!(true), false),
            (json!(false), false),
            (json!(true), true),
            (json!(true), false),
            (Value::Null, false),
            (json!(true), false),
            (json!(false), false),
            (json!(true), true),
        ];
        for (v, emits) in levels {
            let r = env
                .reg
                .publish(CHAT, &id, 0, sample("level", v.clone()))
                .await;
            assert_eq!(
                matches!(r, Published::Accepted(_)),
                emits,
                "level {v}: {r:?}"
            );
        }
        let args = json!({"sources": [appears()], "model": "off", "initial": true});
        let first = id_of(&env.ok("subscribe", args).await);
        let r = env
            .reg
            .publish(CHAT, &first, 0, sample("level", json!(true)))
            .await;
        assert!(
            matches!(r, Published::Accepted(_)),
            "initial=True publishes a true baseline"
        );
        let changes = id_of(
            &env.ok("subscribe", json!({"sources": [appears()], "model": "off"}))
                .await,
        );
        let values = vec![
            ("a", false),
            ("a", false),
            ("b", true),
            ("b", false),
            ("a", true),
        ];
        for (v, emits) in values {
            let r = env
                .reg
                .publish(CHAT, &changes, 0, sample("value", json!(v)))
                .await;
            assert_eq!(
                matches!(r, Published::Accepted(_)),
                emits,
                "value {v}: {r:?}"
            );
        }
    }

    #[test]
    fn generic_filters_match_status_methods_urls_levels_and_text() {
        let opts =
            json!({"status": ["5xx", 404], "method": ["get", "POST"], "pattern": "**/api/**"});
        let f = parse_filters(opts.as_object().unwrap()).unwrap();
        assert!(f.matches(
            &json!({"status": 503, "method": "GET", "url": "http://x/api/pay?x=1"}),
            None
        ));
        assert!(f.matches(
            &json!({"status": "404", "method": "post", "url": "https://h/v1/api/a"}),
            None
        ));
        assert!(!f.matches(
            &json!({"status": 200, "method": "GET", "url": "http://x/api/pay"}),
            None
        ));
        assert!(!f.matches(
            &json!({"status": 503, "method": "GET", "url": "http://x/other"}),
            None
        ));
        assert!(!f.matches(&json!({"method": "GET", "url": "http://x/api/pay"}), None));
        let f = parse_filters(
            json!({"level": "warn", "contains": "boom"})
                .as_object()
                .unwrap(),
        )
        .unwrap();
        assert!(f.matches(&json!({"level": "Warning", "text": "a boom"}), None));
        assert!(!f.matches(&json!({"level": "error", "text": "boom"}), None));
        let f = parse_filters(json!({"regex": "ERROR|panic"}).as_object().unwrap()).unwrap();
        assert!(f.matches(&json!({"line": "thread main panicked"}), None));
        assert!(!f.matches(&json!({"line": "all good"}), None));
        assert!(f.matches(&json!({}), Some("ERROR in summary")));
        let exact = url_pattern("/api/save").unwrap();
        assert!(exact.matches("http://localhost:5173/api/save?draft=1"));
        assert!(!exact.matches("http://localhost:5173/api/save/2"));
        let glob = url_pattern("http://h/*/x").unwrap();
        assert!(glob.matches("http://h/a/x"));
        assert!(!glob.matches("http://h/a/b/x"));
        assert!(url_pattern("re:/v[0-9]+/")
            .unwrap()
            .matches("http://h/v2/items"));
        assert!(url_pattern("http://h/{a,b}").unwrap().matches("http://h/b"));
        assert!(parse_filters(json!({"pattern": "x", "url": "y"}).as_object().unwrap()).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn overflow_drops_oldest_and_reports_the_gap() {
        let env = Env::new();
        env.ok("channel", json!({"name": "c"})).await;
        let args = json!({"sources": [chan("c")], "model": "off", "buffer": 2});
        let id = id_of(&env.ok("subscribe", args).await);
        for i in 0..3 {
            env.ok("emit", json!({"channel": "c", "value": {"n": i}}))
                .await;
        }
        let page = env.ok("read", json!({"id": id})).await;
        assert_eq!(page["oldest"], 2);
        assert_eq!(page["gap"]["missing"], 1);
        assert_eq!(page["items"][0]["seq"], 2);
        let next = env
            .ok("next", json!({"id": id, "after": 0, "timeout": 0}))
            .await;
        assert_eq!(next["item"]["seq"], 2);
        assert_eq!(next["gap"]["missing"], 1);
        assert_eq!(env.ok("status", json!({"id": id})).await["evicted"], 1);
    }

    #[tokio::test(start_paused = true)]
    async fn next_times_out_without_unsubscribing_and_run_end_fails_waits() {
        let env = Arc::new(Env::new());
        env.ok("channel", json!({"name": "c"})).await;
        let args = json!({"sources": [chan("c")], "model": "off", "scope": "run"});
        let id = id_of(&env.op("run-2", "subscribe", args).await.unwrap());
        let r = env
            .op("run-2", "next", json!({"id": id, "after": 0, "timeout": 1}))
            .await
            .unwrap();
        assert_eq!(r["timeout"], true);
        assert_eq!(
            env.ok("status", json!({"id": id})).await["state"],
            "running"
        );
        let waiter = {
            let env = env.clone();
            let id = id.clone();
            tokio::spawn(
                async move { env.op("run-2", "next", json!({"id": id, "after": 0})).await },
            )
        };
        settle().await;
        env.reg.end_run(CHAT, "run-2");
        let err = waiter.await.unwrap().unwrap_err();
        assert!(err.contains("run that was waiting has ended"), "{err}");
        assert_eq!(
            env.ok("status", json!({"id": id})).await["state"],
            "ended",
            "scope=run ends with its run"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn pause_drops_pending_records_a_gap_and_update_applies_to_new_items() {
        let env = Env::new();
        env.ok("channel", json!({"name": "c"})).await;
        let args = json!({"sources": [chan("c")], "model": "off", "debounce": 5});
        let id = id_of(&env.ok("subscribe", args).await);
        env.ok("emit", json!({"channel": "c", "value": {"n": 1}}))
            .await;
        let st = env.ok("pause", json!({"id": id})).await;
        assert_eq!(st["state"], "paused");
        assert_eq!(st["dropped"], 1);
        let r = env
            .ok("emit", json!({"channel": "c", "value": {"n": 2}}))
            .await;
        assert_eq!(r["results"][0]["outcome"], "paused");
        let st = env.ok("resume", json!({"id": id})).await;
        assert_eq!(st["state"], "running");
        assert_eq!(st["gaps"], 1);
        let st = env.ok("update", json!({"id": id, "debounce": 0})).await;
        assert_eq!(st["revision"], 2);
        env.ok("emit", json!({"channel": "c", "value": {"n": 3}}))
            .await;
        let page = env.ok("read", json!({"id": id})).await;
        assert_eq!(page["items"][0]["data"]["n"], 3);
        assert_eq!(page["items"][0]["spec_revision"], 2);
        let err = env
            .op("", "update", json!({"id": id, "sources": []}))
            .await
            .unwrap_err();
        assert!(err.contains("replace=True"), "{err}");
        let err = env
            .op(
                "",
                "update",
                json!({"id": id, "chat": "off", "model": "wake"}),
            )
            .await
            .unwrap_err();
        assert!(err.starts_with("ValueError:"), "{err}");
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_named_registration_waits_for_arm_and_observes_stop_or_failure() {
        for outcome in ["ready", "failure", "stop"] {
            let env = Env::new();
            let (open, gate) = tokio::sync::oneshot::channel();
            *lk(&env.rec.gate) = Some(gate);
            let args =
                json!({"name":"orders","sources":[browser("exception",json!({}))],"model":"wake"});
            let mut first = Box::pin(env.op("run", "subscribe", args.clone()));
            assert!(futures::poll!(&mut first).is_pending());
            let mut second = Box::pin(env.op("run", "subscribe", args.clone()));
            assert!(futures::poll!(&mut second).is_pending());
            let mut observer = Box::pin(env.op("", "subscribe", args));
            assert!(futures::poll!(&mut observer).is_pending());
            let id = id_of(&env.reg.list_json(CHAT, 0, false)[0]);
            assert_eq!(
                env.reg
                    .publish(CHAT, &id, 0, json!({"summary":"early"}))
                    .await,
                Published::Pending
            );
            if outcome == "failure" {
                *lk(&env.rec.arm_error) = Some("closed".into());
            } else if outcome == "stop" {
                env.reg.stop_task_with(&env.hosts, CHAT).await;
                assert_eq!(
                    env.reg
                        .publish(CHAT, &id, 0, json!({"summary":"late"}))
                        .await,
                    Published::Paused
                );
            }
            open.send(()).unwrap();
            let (one, two, observed) = tokio::join!(first, second, observer);
            assert_eq!(lk(&env.rec.arms).len(), 1);
            if outcome == "failure" {
                assert!(one.unwrap_err().contains("closed"));
                assert!(two.is_err() && observed.is_err());
                assert!(!env.reg.has_live(CHAT));
            } else {
                let reused = observed.unwrap();
                assert_eq!(reused["id"], id);
                assert_eq!(reused["reused"], true);
                if outcome == "stop" {
                    assert!(two.unwrap_err().contains("run that was waiting has ended"));
                    assert_eq!(one.unwrap()["state"], "paused");
                    assert_eq!(reused["state"], "paused");
                    assert_eq!(env.reg.list_json(CHAT, 0, false)[0]["emitted"], 0);
                } else {
                    assert_eq!(two.unwrap(), reused);
                    assert_eq!(one.unwrap()["state"], "running");
                    assert_eq!(reused["state"], "running");
                    assert_eq!(env.reg.list_json(CHAT, 0, false)[0]["emitted"], 1);
                }
                settle().await;
                assert!(env.wakes().is_empty());
            }
            env.reg.end_chat(CHAT);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn failed_arming_leaves_nothing_behind() {
        let env = Env::new();
        *lk(&env.rec.arm_error) = Some("tab is gone".to_string());
        let args = json!({"sources": [browser("exception", json!({}))], "name": "x"});
        let err = env.op("", "subscribe", args.clone()).await.unwrap_err();
        assert!(
            err.starts_with("RuntimeError:") && err.contains("tab is gone"),
            "{err}"
        );
        assert_eq!(env.ok("list", json!({})).await, json!([]));
        assert!(!env.reg.has_live(CHAT));
        *lk(&env.rec.arm_error) = None;
        let ok = env.ok("subscribe", args).await;
        assert_eq!(ok["reused"], false, "the name was released");
        settle().await;
        assert!(env.envelopes().iter().all(|e| e["feed"]["id"] == ok["id"]));
    }

    #[tokio::test(start_paused = true)]
    async fn arrivals_while_arming_are_buffered_and_replayed() {
        let env = Arc::new(Env::new());
        let (open, gate) = tokio::sync::oneshot::channel::<()>();
        *lk(&env.rec.gate) = Some(gate);
        let task = {
            let env = env.clone();
            let args = json!({"sources": [browser("exception", json!({}))], "model": "off"});
            tokio::spawn(async move { env.ok("subscribe", args).await })
        };
        settle().await;
        let list = env.reg.list_json(CHAT, 0, false);
        assert_eq!(list[0]["state"], "arming");
        let id = id_of(&list[0]);
        let early = env
            .reg
            .publish(CHAT, &id, 0, json!({"message": "early"}))
            .await;
        assert_eq!(early, Published::Pending);
        open.send(()).unwrap();
        let handle = task.await.unwrap();
        assert_eq!(handle["state"], "running");
        let page = env.ok("read", json!({"id": id})).await;
        assert_eq!(page["items"][0]["data"]["message"], "early");
    }

    #[tokio::test(start_paused = true)]
    async fn timer_ticks_count_then_ends_the_feed() {
        let env = Env::new();
        let timer =
            json!({"domain": "timer", "kind": "every", "options": {"every": 2, "count": 3}});
        let id = id_of(
            &env.ok("subscribe", json!({"sources": [timer], "model": "off"}))
                .await,
        );
        tokio::time::sleep(Duration::from_secs(7)).await;
        let page = env.ok("read", json!({"id": id})).await;
        let ticks: Vec<u64> = page["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["data"]["tick"].as_u64().unwrap())
            .collect();
        assert_eq!(ticks, vec![1, 2, 3]);
        let st = env.ok("status", json!({"id": id})).await;
        assert_eq!(st["state"], "ended");
        assert!(st["end_reason"]
            .as_str()
            .unwrap()
            .starts_with("source_ended"));
    }

    #[tokio::test(start_paused = true)]
    async fn stop_task_ends_short_feeds_and_pauses_waking_chat_feeds() {
        let env = Env::new();
        env.ok("channel", json!({"name": "c"})).await;
        let short = json!({"sources": [chan("c")], "model": "off", "scope": "run"});
        let run_feed = env.op("run-4", "subscribe", short).await.unwrap();
        let waking = json!({"sources": [chan("c")], "model": "wake"});
        let chat_feed = env.op("run-4", "subscribe", waking).await.unwrap();
        env.reg.stop_task_with(&env.hosts, CHAT).await;
        let a = env.ok("status", json!({"id": run_feed["id"]})).await;
        assert_eq!(a["state"], "ended");
        assert_eq!(a["end_reason"], "task_stopped");
        let b = env.ok("status", json!({"id": chat_feed["id"]})).await;
        assert_eq!(b["state"], "paused");
        assert_eq!(lk(&env.rec.cancelled_wakes).len(), 2);
        let r = env.ok("emit", json!({"channel": "c", "value": 1})).await;
        assert_eq!(r["accepted"], 0);
        env.reg.end_run(CHAT, "run-4");
        settle().await;
        assert!(env.wakes().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn stop_task_does_not_rearm_a_batch_or_an_unfinished_capture() {
        for batch in [0, 10] {
            let env = Env::new();
            *lk(&env.rec.attach_delay) = Some(Duration::from_secs(2));
            let args = json!({"sources":[browser("exception", json!({}))], "model":"wake",
                "batch":batch, "cooldown":0, "wake_at":if batch == 0 {"complete"} else {"first"},
                "include":[image_include()]});
            let id = id_of(&env.ok("subscribe", args).await);
            let observed = json!({"summary":"error"});
            assert_eq!(
                env.reg.publish(CHAT, &id, 0, observed.clone()).await,
                Published::Accepted(1)
            );
            env.reg.stop_task_with(&env.hosts, CHAT).await;
            env.ok("resume", json!({"id":id})).await;
            let item = env
                .ok(
                    "get",
                    json!({"id":id, "seq":1, "wait_for":"complete", "timeout":5}),
                )
                .await;
            assert_eq!(item["item"]["state"], "complete");
            settle().await;
            assert!(
                env.wakes().is_empty(),
                "pre-stop item woke after Stop: batch={batch}"
            );
            assert_eq!(
                env.reg.publish(CHAT, &id, 0, observed).await,
                Published::Accepted(2)
            );
            env.ok("flush", json!({"id":id})).await;
            env.ok(
                "get",
                json!({"id":id, "seq":2, "wait_for":"complete", "timeout":5}),
            )
            .await;
            settle().await;
            assert_eq!(env.wakes().len(), 1);
            assert_eq!(env.wakes()[0]["items"][0]["seq"], 2);
            env.reg.end_chat(CHAT);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn held_notifications_track_only_retained_items() {
        let env = Env::new();
        env.ok("channel", json!({"name":"build"})).await;
        let args = json!({"sources":[chan("build")], "buffer":2, "model":"wake"});
        let id = id_of(&env.op("run", "subscribe", args).await.unwrap());
        for n in 1..=10 {
            env.ok("emit", json!({"channel":"build", "value":n})).await;
        }
        let status = env.ok("status", json!({"id":id})).await;
        assert_eq!(status["wake_held"], 2);
        assert_eq!(status["evicted"], 8);
        let batch = RESULT_FEEDS.sync_scope(Default::default(), || {
            env.reg.end_run(CHAT, "run");
            RESULT_FEEDS.with(|slot| slot.take())
        });
        batch.landed();
        let entries = env.events("result");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["items"][0]["seq"], 9);
        assert_eq!(entries[0]["items"][1]["seq"], 10);
        env.reg.end_chat(CHAT);
    }

    #[tokio::test(start_paused = true)]
    async fn stop_task_now_stops_before_the_chat_lock_is_released() {
        let env = Env::new();
        env.ok("channel", json!({"name": "c"})).await;
        let short = json!({"sources": [chan("c")], "model": "off", "scope": "run"});
        let run_feed = id_of(&env.op("run-5", "subscribe", short).await.unwrap());
        let waking = json!({"sources": [chan("c")], "model": "wake"});
        let chat_feed = id_of(&env.op("run-5", "subscribe", waking).await.unwrap());
        assert!(env.reg.wake_current(CHAT, &chat_feed, 1));
        // What a stop handler runs under the chat's lock: no await, nothing withdrawn yet.
        let stopped = env.reg.stop_task_now(CHAT);
        assert!(
            !env.reg.wake_current(CHAT, &chat_feed, 1),
            "queued wakes are stale before the lock is released"
        );
        assert!(env.reg.wake_current(CHAT, &chat_feed, 2));
        assert!(
            lk(&env.rec.cancelled_wakes).is_empty(),
            "withdrawing takes the chat's lock, so it waits for its release"
        );
        let a = env.ok("status", json!({"id": run_feed})).await;
        assert_eq!(a["state"], "ended");
        assert_eq!(a["end_reason"], "task_stopped");
        let b = env.ok("status", json!({"id": chat_feed})).await;
        assert_eq!(b["state"], "paused");
        assert_eq!(stopped.len(), 2);
        Registry::cancel_stopped_wakes(&env.hosts, CHAT, stopped).await;
        assert_eq!(lk(&env.rec.cancelled_wakes).len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn source_gaps_and_losses_reach_readers_and_delivery() {
        let env = Env::new();
        let sources = json!([
            browser("console", json!({})),
            browser("exception", json!({}))
        ]);
        let id = id_of(
            &env.ok("subscribe", json!({"sources": sources, "model": "off"}))
                .await,
        );
        let before = env.reg.version(CHAT, &id).unwrap();
        env.reg.source_gap(CHAT, &id, 0, "observer lagged");
        assert!(env.reg.version(CHAT, &id).unwrap() > before);
        env.reg.source_ended(CHAT, &id, 0, "tab closed");
        let st = env.ok("status", json!({"id": id})).await;
        assert_eq!(st["state"], "running", "one source remains");
        env.reg.source_ended(CHAT, &id, 1, "tab closed");
        settle().await;
        let st = env.ok("status", json!({"id": id})).await;
        assert_eq!(st["state"], "ended");
        assert_eq!(st["gaps"], 3);
        let gaps: Vec<Value> = env
            .events("state")
            .into_iter()
            .filter(|e| e["change"] == "gap")
            .collect();
        assert_eq!(gaps.len(), 3);
        assert_eq!(gaps[0]["feed"]["last_gap"]["reason"], "observer lagged");
        let page = env.ok("read", json!({"id": id})).await;
        assert_eq!(page["gap"]["events"].as_array().unwrap().len(), 3);
        assert!(env.reg.version(CHAT, "feed-missing").is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn wake_generation_invalidates_queued_wakes() {
        let env = Env::new();
        env.ok("channel", json!({"name": "c"})).await;
        let args = json!({"sources": [chan("c")], "name": "w", "model": "wake", "cooldown": 0});
        let id = id_of(&env.ok("subscribe", args).await);
        env.ok("emit", json!({"channel": "c", "value": 1})).await;
        settle().await;
        let first = env.wakes();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0]["wake_generation"], 1);
        assert!(env.reg.wake_current(CHAT, &id, 1));
        env.ok("update", json!({"id": id, "model": "next"})).await;
        assert!(
            !env.reg.wake_current(CHAT, &id, 1),
            "leaving model=wake invalidates"
        );
        assert!(env.reg.wake_current(CHAT, &id, 2));
        env.ok("update", json!({"id": id, "model": "wake"})).await;
        assert!(
            env.reg.wake_current(CHAT, &id, 2),
            "entering wake does not bump"
        );
        env.ok("stop", json!({"id": id})).await;
        assert!(env.reg.wake_current(CHAT, &id, 3));
        env.ok("stop", json!({"id": id})).await;
        assert!(
            env.reg.wake_current(CHAT, &id, 4),
            "stopping an ended feed still bumps"
        );
        env.reg.stop_task_with(&env.hosts, CHAT).await;
        assert!(
            env.reg.wake_current(CHAT, &id, 5),
            "Stop task bumps released feeds too"
        );
        let args = json!({"sources": [chan("c")], "name": "r", "model": "wake"});
        let old = id_of(&env.ok("subscribe", args).await);
        let args = json!({
            "sources": [chan("c")], "name": "r", "model": "wake", "cooldown": 1, "replace": true,
        });
        env.ok("subscribe", args).await;
        assert!(!env.reg.wake_current(CHAT, &old, 1));
        assert!(
            env.reg.wake_current(CHAT, &old, 2),
            "replacement bumps the old feed"
        );
        env.reg.end_chat(CHAT);
        assert!(
            !env.reg.wake_current(CHAT, &old, 2),
            "removed feeds are never current"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn has_live_holds_until_the_delivery_queue_drains_then_notifies() {
        let env = Env::new();
        *lk(&env.rec.deliver_delay) = Some(Duration::from_secs(1));
        env.ok("channel", json!({"name": "c"})).await;
        let args = json!({"sources": [chan("c")], "chat": "off", "model": "off"});
        let id = id_of(&env.ok("subscribe", args).await);
        for i in 0..3 {
            env.ok("emit", json!({"channel": "c", "value": i})).await;
        }
        env.ok("stop", json!({"id": id})).await;
        assert_eq!(env.ok("status", json!({"id": id})).await["state"], "ended");
        assert!(
            env.reg.has_live(CHAT),
            "queued envelopes keep the chat alive"
        );
        assert_eq!(env.rec.drained.load(Ordering::SeqCst), 0);
        tokio::time::sleep(Duration::from_secs(30)).await;
        settle().await;
        assert!(!env.reg.has_live(CHAT));
        assert_eq!(
            env.rec.drained.load(Ordering::SeqCst),
            1,
            "idle cleanup notified once"
        );
        assert_eq!(
            env.events("item").len(),
            3,
            "the queue drained, nothing discarded"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn engine_shutdown_stops_owned_tasks_without_a_drain_notice() {
        let env = Env::new();
        *lk(&env.rec.deliver_delay) = Some(Duration::from_secs(5));
        env.ok("channel", json!({"name": "c"})).await;
        let id = id_of(
            &env.ok("subscribe", json!({"sources": [chan("c")], "model": "off"}))
                .await,
        );
        env.ok("emit", json!({"channel": "c", "value": 1})).await;
        env.rec.shutdown.cancel();
        tokio::time::sleep(Duration::from_secs(1)).await;
        settle().await;
        let feed = env.reg.feed(CHAT, &id).unwrap();
        {
            let tasks = lk(&feed.tasks);
            assert!(tasks.ticker.as_ref().unwrap().is_finished());
            assert!(tasks.delivery.as_ref().unwrap().is_finished());
        }
        assert_eq!(env.rec.drained.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stubborn_worker_is_aborted_after_the_grace_and_joined() {
        let env = Env::new();
        env.rec.stubborn_worker.store(true, Ordering::SeqCst);
        let args = json!({"sources": [browser("exception", json!({}))], "model": "off"});
        let id = id_of(&env.ok("subscribe", args).await);
        env.ok("stop", json!({"id": id})).await;
        settle().await;
        assert!(
            !env.rec.worker_dropped.load(Ordering::SeqCst),
            "the worker gets a grace"
        );
        tokio::time::sleep(Duration::from_secs(6)).await;
        settle().await;
        assert!(
            env.rec.worker_dropped.load(Ordering::SeqCst),
            "aborted after the grace"
        );
        let feed = env.reg.feed(CHAT, &id).unwrap();
        assert!(lk(&feed.tasks).monitor.as_ref().unwrap().is_finished());
        assert!(!env.reg.has_live(CHAT));
    }

    #[tokio::test(start_paused = true)]
    async fn display_snapshot_limits_items_and_skips_saved_media() {
        let env = Env::new();
        let args = json!({
            "sources": [browser("exception", json!({}))],
            "include": [image_include()],
            "model": "off",
        });
        let id = id_of(&env.ok("subscribe", args).await);
        for n in 0..3 {
            env.reg
                .publish(CHAT, &id, 0, json!({"data": {"n": n}}))
                .await;
        }
        settle().await;
        let snap = env
            .reg
            .display_snapshot(CHAT, &id, &HashMap::new())
            .unwrap();
        let items = snap["items"].as_array().unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0]["parts"][0]["m_content"], "aGk=");
        let rev = items[0]["revision"].as_u64().unwrap();
        let saved: HashMap<u64, u64> = [(1, rev), (2, rev + 7)].into_iter().collect();
        let snap = env.reg.display_snapshot(CHAT, &id, &saved).unwrap();
        assert!(
            snap["items"][0]["parts"][0].get("m_content").is_none(),
            "exact revision saved"
        );
        assert_eq!(snap["items"][0]["parts"][0]["m_type"], "image/png");
        assert_eq!(
            snap["items"][1]["parts"][0]["m_content"], "aGk=",
            "older revision saved"
        );
        env.ok("update", json!({"id": id, "chat": "latest"})).await;
        let snap = env
            .reg
            .display_snapshot(CHAT, &id, &HashMap::new())
            .unwrap();
        assert_eq!(snap["items"].as_array().unwrap().len(), 1);
        assert_eq!(snap["items"][0]["seq"], 3);
        env.ok("update", json!({"id": id, "chat": "off"})).await;
        let snap = env
            .reg
            .display_snapshot(CHAT, &id, &HashMap::new())
            .unwrap();
        assert!(snap["items"].as_array().unwrap().is_empty());
        assert!(env
            .reg
            .display_snapshot(CHAT, "feed-missing", &HashMap::new())
            .is_none());
    }

    #[test]
    fn item_json_copies_media_only_when_asked() {
        let mut part = Map::new();
        part.insert("id".into(), json!("image"));
        part.insert("state".into(), json!("ready"));
        part.insert("m_type".into(), json!("image/png"));
        part.insert("m_content".into(), json!("aGk="));
        let item = Item {
            seq: 1,
            revision: 2,
            version: 3,
            spec_revision: 1,
            kind: "k".into(),
            summary: "s".into(),
            source_index: 0,
            data: json!({"a": 1}),
            state: "complete".into(),
            parts: vec![part],
            repeats: 1,
            folded: 0,
            observed_at_ms: 0,
            accepted_at_ms: 0,
            fingerprint: String::new(),
            data_bytes: 0,
            failed: false,
            visible: true,
            wake: Wake::None,
            group_seq: 1,
        };
        let lean = item.to_json("feed-x", false);
        assert!(lean["parts"][0].get("m_content").is_none());
        assert_eq!(lean["parts"][0]["m_type"], "image/png");
        assert_eq!(lean["data"]["a"], 1);
        let full = item.to_json("feed-x", true);
        assert_eq!(full["parts"][0]["m_content"], "aGk=");
        assert_eq!(full["feed_id"], "feed-x");
        assert_eq!(
            part_bytes(&item.parts[0]),
            2,
            "decoded size of base64 content"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn end_chat_disposes_feeds_channels_and_held_deliveries() {
        let env = Env::new();
        env.ok("channel", json!({"name": "c"})).await;
        env.op(
            "run-3",
            "subscribe",
            json!({"sources": [chan("c")], "model": "wake"}),
        )
        .await
        .unwrap();
        env.op("run-3", "emit", json!({"channel": "c", "value": 1}))
            .await
            .unwrap();
        env.reg.end_chat(CHAT);
        settle().await;
        assert_eq!(env.ok("list", json!({})).await, json!([]));
        assert!(!env.reg.has_live(CHAT));
        let err = env
            .op("", "emit", json!({"channel": "c", "value": 2}))
            .await
            .unwrap_err();
        assert!(err.starts_with("LookupError:"), "{err}");
        env.reg.end_run(CHAT, "run-3");
        settle().await;
        assert!(env.wakes().is_empty());
    }
}
