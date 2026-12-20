//! Browser sources for chat feeds.
//!
//! [`observe`] binds one source descriptor (`{"domain":"browser","target":{..},"kind":..,
//! "options":{..}}`, plus the registry's top-level `initial` and `follow`) to one tab of a
//! runtime the chat may drive, and returns an armed [`Observer`]. Event sources get their own
//! CDP listener on that tab ([`refact_browser::TabEventTap`]), attached before `observe` returns;
//! they never read or advance the runtime's capture buffers or report cursors, so a `chrome`
//! report, another feed and a Python reader each see their own copy. DOM state sources are
//! sampled with read-only queries in the utility world. [`capture`] takes one still of the tab
//! or of a locator's box for the media sources.
//!
//! Every observation is `{kind, summary, data, fingerprint, observed_at_ms, prefiltered: true}`:
//! the tab scope and every option are applied here. State sources add `sample: {mode, value}`
//! and are sent only when determinate and changed (the first determinate reading is the
//! baseline); edges and `initial` belong to the registry. Nothing waits inside an emit: a full
//! queue drops the new observation and counts it ([`Observer::dropped`]).

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use headless_chrome::browser::transport::CommandDeadlineGuard;
use headless_chrome::protocol::cdp::types::Event;
use headless_chrome::protocol::cdp::Page;
use headless_chrome::Tab;
use regex::{Regex, RegexBuilder};
use serde_json::{json, Map, Value};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{mpsc, Mutex as AMutex, Notify};

use refact_browser::shell::events::AgentAccess;
use refact_browser::{BrowserRuntime, RuntimeOwnership, TabEventTap, UrlMatcher, WorldManager};
use refact_integrations::browser_models::{
    BrowserLocator, BrowserScreenshotClip, BrowserScreenshotOptions, BrowserScreenshotScale,
    BrowserScreenshotType, LocatorStrategy, UrlPattern,
};

use crate::app_state::AppState;

pub const SHARED_DEFAULT: &str = "shared_default";
/// Observations a consumer may lag behind before the source drops new ones and counts them.
pub const OBSERVER_BUFFER: usize = 256;
/// Why a `follow=document` source ends: its page committed another main-frame document. A
/// capture of a descriptor from [`bind_media_target`] fails with exactly this text from then on.
pub const DOCUMENT_ENDED: &str = "the page navigated to a new document (follow=document)";

const SUPERVISE_INTERVAL: Duration = Duration::from_millis(250);
const LOCK_BUDGET: Duration = Duration::from_secs(10);
const CDP_BUDGET: Duration = Duration::from_secs(3);
const CAPTURE_BUDGET: Duration = Duration::from_secs(10);
const DEFAULT_POLL_SECS: f64 = 0.25;
const MIN_POLL_SECS: f64 = 0.05;
const MAX_POLL_SECS: f64 = 3600.0;
const MAX_TEXT_CHARS: usize = 2_000;
const MAX_PAYLOAD_CHARS: usize = 4_096;
const MAX_URL_CHARS: usize = 300;
const MAX_ROWS: usize = 500;
const MAX_TRACKED: usize = 4_096;
const MAX_STACK_FRAMES: usize = 20;
const MAX_OPENER_HOPS: usize = 8;
const MAX_CAPTURE_WIDTH: u64 = 4_096;
const MAX_VISIBLE_SCAN: usize = 50;

const EVENT_KINDS: &[&str] = &[
    "console",
    "exception",
    "request",
    "response",
    "request_failed",
    "resource",
    "websocket",
    "navigation",
    "popup",
    "dialog",
    "download",
    "closed",
];
const DOM_KINDS: &[&str] = &[
    "appears",
    "disappears",
    "visible",
    "hidden",
    "attached",
    "detached",
    "enabled",
    "disabled",
    "checked",
    "count",
    "equals",
    "contains",
    "in",
    "changes",
    "rows_changed",
];
const MEDIA_KINDS: &[&str] = &["image", "clip", "filmstrip", "video", "pixels_changed"];

// ---------------------------------------------------------------------------------------------
// Targets

/// One tab of one runtime a chat may drive, resolved for an observer or a capture.
#[derive(Clone)]
pub struct BrowserTarget {
    pub runtime_id: String,
    /// `shared_default` or the named session's name.
    pub session: String,
    pub tab_id: String,
    pub runtime: Arc<AMutex<BrowserRuntime>>,
    pub ownership: Arc<RuntimeOwnership>,
    pub tab: Arc<Tab>,
    /// The connection epoch the tab belongs to; a reconnect ends the binding.
    pub epoch: u64,
    pub world: WorldManager,
    pub downloads_dir: PathBuf,
}

impl BrowserTarget {
    /// The identity an observation or a capture reports; no other tab metadata.
    pub fn describe(&self) -> Value {
        json!({"runtime_id": self.runtime_id, "tab_id": self.tab_id, "session": self.session})
    }

    /// Whether the bound tab is still the live tab of the same connection.
    pub fn is_live(&self) -> bool {
        self.ownership.is_connection_epoch(self.epoch)
            && self
                .ownership
                .live_tab(&self.tab_id)
                .is_some_and(|tab| Arc::ptr_eq(&tab, &self.tab))
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
struct TargetSpec {
    tab_id: Option<String>,
    session: Option<String>,
    expected_session_id: Option<String>,
    runtime_id: Option<String>,
    locator: Option<BrowserLocator>,
    /// `_epoch`: the connection epoch a registration resolved; a different one is refused.
    expected_epoch: Option<u64>,
    /// `_document`: the main-frame document (CDP loader id) [`bind_media_target`] bound a
    /// `follow=document` media descriptor to.
    expected_document: Option<String>,
}

impl TargetSpec {
    fn parse(value: Option<&Value>) -> Result<Self, String> {
        let map = match value {
            None | Some(Value::Null) => return Ok(Self::default()),
            Some(Value::Object(map)) => map,
            Some(_) => return Err("browser target must be an object".to_string()),
        };
        let text = |key: &str| -> Result<Option<String>, String> {
            match map.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(text)) if !text.trim().is_empty() => Ok(Some(text.clone())),
                Some(_) => Err(format!("browser target `{key}` must be a non-empty string")),
            }
        };
        let session = text("session")?.filter(|session| session != SHARED_DEFAULT);
        let expected_session_id = text("expected_session_id")?;
        if session.is_some() && expected_session_id.is_none() {
            return Err(
                "a named browser session target needs `expected_session_id` (the session UUID)"
                    .to_string(),
            );
        }
        let locator = match map.get("locator") {
            None | Some(Value::Null) => None,
            Some(value) => Some(
                serde_json::from_value::<BrowserLocator>(value.clone())
                    .map_err(|error| format!("invalid browser locator: {error}"))?,
            ),
        };
        let expected_epoch = match map.get("_epoch") {
            None | Some(Value::Null) => None,
            Some(value) => Some(
                value
                    .as_u64()
                    .ok_or("browser target `_epoch` must be a non-negative integer")?,
            ),
        };
        Ok(Self {
            tab_id: text("tab_id")?,
            session,
            expected_session_id,
            runtime_id: text("runtime_id")?,
            locator,
            expected_epoch,
            expected_document: text("_document")?,
        })
    }

    fn session_label(&self) -> String {
        self.session
            .clone()
            .unwrap_or_else(|| SHARED_DEFAULT.to_string())
    }
}

/// Resolves a browser target descriptor (`{tab_id, session, expected_session_id, runtime_id}`)
/// to a live tab the chat may drive: its named session bound to the session UUID, else its
/// project's runtime or its own runtime. An explicit `runtime_id` must be one of those. Without
/// `tab_id` the chat's own most recent tab (or an unowned active tab) is used; nothing is
/// opened, claimed or leased. A tab the user took over is refused, as for `chrome`.
pub async fn resolve_target(
    app: &AppState,
    chat_id: &str,
    target: &Value,
) -> Result<BrowserTarget, String> {
    let target = TargetSpec::parse(Some(target))?;
    let pick = tab_pick(&target, false);
    resolve(app, chat_id, &target, pick).await
}

/// Which tab of the runtime a source binds to.
#[derive(Clone, Debug, PartialEq)]
enum TabPick {
    Exact(String),
    /// The chat's own most recent tab, else an unowned active tab.
    ChatDefault,
    /// The runtime's active tab, for every `follow=active` source and capture.
    Active,
}

/// The tab a target binds to. `follow=active` always takes the runtime's active tab: a `tab_id`
/// it carries (the one a media binding pinned, or one passed along) is stale after the first
/// switch and is ignored by event and DOM sources exactly as by media captures, while a pinned
/// `runtime_id` and `_epoch` still hold. Otherwise an explicit `tab_id` is that tab, with no
/// ownership condition beyond the user's takeover.
fn tab_pick(target: &TargetSpec, active: bool) -> TabPick {
    match (&target.tab_id, active) {
        (_, true) => TabPick::Active,
        (Some(tab_id), false) => TabPick::Exact(tab_id.clone()),
        (None, false) => TabPick::ChatDefault,
    }
}

async fn resolve(
    app: &AppState,
    chat_id: &str,
    target: &TargetSpec,
    pick: TabPick,
) -> Result<BrowserTarget, String> {
    if chat_id.is_empty() {
        return Err("browser sources need the owning chat".to_string());
    }
    let candidates = match (&target.session, &target.expected_session_id) {
        (Some(name), Some(expected)) => vec![
            crate::wiring::integrations::named_browser_runtime(
                app.clone(),
                chat_id,
                name,
                expected,
            )
            .await?,
        ],
        _ => crate::wiring::integrations::chat_browser_runtimes(app.clone(), chat_id).await,
    };
    let candidates = candidates
        .into_iter()
        .filter(|(runtime_id, _)| {
            target
                .runtime_id
                .as_deref()
                .is_none_or(|wanted| wanted == runtime_id)
        })
        .collect::<Vec<_>>();
    if candidates.is_empty() {
        return Err(match &target.runtime_id {
            Some(runtime_id) => format!(
                "browser runtime {runtime_id} is not a live browser of this chat (closed, replaced or another chat's)"
            ),
            None => "this chat has no live browser to observe; open a page first".to_string(),
        });
    }
    let session = target.session_label();
    let mut refusals = Vec::new();
    for (runtime_id, runtime) in candidates {
        let bound = bind_tab(app, chat_id, &runtime_id, &runtime, pick.clone(), &session).await;
        match bound {
            Ok(bound)
                if target
                    .expected_epoch
                    .is_some_and(|epoch| epoch != bound.epoch) =>
            {
                return Err(format!(
                    "the browser connection of tab {} changed since this source was registered",
                    bound.tab_id
                ));
            }
            Ok(bound) => return Ok(bound),
            Err(error) => refusals.push(error),
        }
    }
    Err(refusals.join("; "))
}

async fn bind_tab(
    app: &AppState,
    chat_id: &str,
    runtime_id: &str,
    runtime: &Arc<AMutex<BrowserRuntime>>,
    pick: TabPick,
    session: &str,
) -> Result<BrowserTarget, String> {
    let guard = tokio::time::timeout(LOCK_BUDGET, runtime.clone().lock_owned())
        .await
        .map_err(|_| {
            format!(
                "browser runtime {runtime_id} stayed busy for {}s; retry after the current browser call",
                LOCK_BUDGET.as_secs()
            )
        })?;
    let chat_id = chat_id.to_string();
    let runtime_id = runtime_id.to_string();
    let session = session.to_string();
    let runtime = runtime.clone();
    let shutdown = app.runtime.shutdown_flag.clone();
    tokio::task::spawn_blocking(move || {
        let mut rt = guard;
        if !rt.ownership.is_current_generation() {
            return Err(format!("browser runtime {runtime_id} was replaced"));
        }
        let tab_id = match pick {
            TabPick::Exact(_) if rt.recovery_fence.is_some() => {
                return Err(
                    "browser state was lost; tab ids from before the relaunch cannot be observed"
                        .to_string(),
                );
            }
            TabPick::Exact(tab_id) => tab_id,
            TabPick::ChatDefault => default_chat_tab(&rt, &chat_id)?,
            TabPick::Active => rt
                .active_tab_target_id()
                .map(str::to_string)
                .ok_or_else(|| format!("browser runtime {runtime_id} has no active tab"))?,
        };
        if rt.find_tab(&tab_id).is_none() {
            return Err(format!("No tab found with id={tab_id}"));
        }
        if let Some(meta) = rt.tab_meta.get(&tab_id) {
            meta.check_agent_access(&tab_id)?;
        }
        let shell_access = rt
            .ownership
            .shell_events()
            .and_then(|events| events.tab(&tab_id))
            .map(|tab| tab.agent_access);
        if shell_access == Some(AgentAccess::UserOnly) {
            return Err(format!("The user has taken over tab {tab_id}"));
        }
        if !rt.adopted_tab_target_ids.contains(&tab_id) {
            // The tab exists but was never set up (a fresh popup, say): give it the runtime's
            // ordinary capture setup, exactly as the next `chrome` call would.
            let targets = BTreeSet::from([tab_id.clone()]);
            let deadline = Instant::now() + CDP_BUDGET;
            refact_browser::adopt_selected_tabs(&mut rt, &targets, deadline, &shutdown);
        }
        let tab = rt
            .find_tab(&tab_id)
            .ok_or_else(|| format!("No tab found with id={tab_id}"))?;
        let ownership = rt.ownership.clone();
        Ok(BrowserTarget {
            runtime_id,
            session,
            tab_id,
            runtime,
            epoch: ownership.connection_epoch(),
            ownership,
            tab,
            world: rt.world_manager.clone(),
            downloads_dir: rt.downloads_dir.clone(),
        })
    })
    .await
    .map_err(|error| format!("browser target resolution failed: {error}"))?
}

fn default_chat_tab(rt: &BrowserRuntime, chat_id: &str) -> Result<String, String> {
    let live = rt
        .live_tabs()
        .iter()
        .map(|tab| tab.get_target_id().to_string())
        .collect::<Vec<_>>();
    match refact_browser::choose_chat_tab(chat_id, &live, &rt.tab_meta, rt.active_tab_target_id()) {
        refact_browser::ChatTabChoice::Own(id) | refact_browser::ChatTabChoice::ClaimActive(id) => {
            Ok(id)
        }
        refact_browser::ChatTabChoice::CreateNew => {
            Err("this chat has no browser tab to observe yet; open a page first".to_string())
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Source descriptors

/// How an observer follows its target over time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Follow {
    /// The bound tab instance, across same-tab navigations; DOM locators are re-resolved.
    Target,
    /// The bound document: the observer ends at the first main-frame cross-document navigation.
    Document,
    /// Explicit dynamic tracking of the runtime's active tab (agent-accessible tabs only). A
    /// `tab_id` in the target is ignored; a `runtime_id` still pins the runtime.
    Active,
}

impl Follow {
    fn parse(value: Option<&Value>) -> Result<Self, String> {
        match value {
            None | Some(Value::Null) => Ok(Self::Target),
            Some(Value::String(mode)) => match mode.as_str() {
                "target" => Ok(Self::Target),
                "document" => Ok(Self::Document),
                "active" => Ok(Self::Active),
                other => Err(format!(
                    "follow must be target, document or active, not `{other}`"
                )),
            },
            Some(_) => Err("follow must be a string".to_string()),
        }
    }
}

struct SourceSpec {
    kind: String,
    target: TargetSpec,
    source: Source,
    follow: Follow,
    initial: bool,
}

enum Source {
    Events(EventMatcher),
    Dom(DomSpec),
    Popup { url: Option<UrlMatcher> },
    Closed,
}

impl SourceSpec {
    fn parse(spec: &Value) -> Result<Self, String> {
        let map = spec
            .as_object()
            .ok_or("a browser source descriptor must be an object")?;
        match map.get("domain") {
            None | Some(Value::Null) => {}
            Some(Value::String(domain)) if domain == "browser" => {}
            Some(other) => return Err(format!("not a browser source descriptor: domain {other}")),
        }
        let kind = map
            .get("kind")
            .and_then(Value::as_str)
            .ok_or("a browser source descriptor needs a `kind`")?
            .to_string();
        let empty = Map::new();
        let options = match map.get("options") {
            None | Some(Value::Null) => &empty,
            Some(Value::Object(options)) => options,
            Some(_) => return Err("browser source `options` must be an object".to_string()),
        };
        let target = TargetSpec::parse(map.get("target"))?;
        let follow = Follow::parse(map.get("follow"))?;
        let initial = match map.get("initial") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(initial)) => *initial,
            Some(_) => return Err("initial must be a boolean".to_string()),
        };
        let source = parse_source(&kind, options, target.locator.as_ref())?;
        Ok(Self {
            kind,
            target,
            source,
            follow,
            initial,
        })
    }

    /// The tab [`observe`] binds first: under `follow=active` the active tab, as for captures.
    fn tab_pick(&self) -> TabPick {
        tab_pick(&self.target, self.follow == Follow::Active)
    }
}

struct Opts<'a> {
    kind: &'a str,
    map: &'a Map<String, Value>,
}

impl<'a> Opts<'a> {
    fn allow(&self, allowed: &[&str]) -> Result<(), String> {
        let unknown = self
            .map
            .keys()
            .filter(|key| !allowed.contains(&key.as_str()))
            .map(String::as_str)
            .collect::<Vec<_>>();
        if unknown.is_empty() {
            return Ok(());
        }
        let accepted = if allowed.is_empty() {
            "none".to_string()
        } else {
            allowed.join(", ")
        };
        Err(format!(
            "browser `{}` source does not accept option(s) {}; it accepts {accepted}",
            self.kind,
            unknown.join(", ")
        ))
    }

    fn bad(&self, key: &str, expected: &str) -> String {
        format!("browser `{}` option `{key}` must be {expected}", self.kind)
    }

    fn get(&self, key: &str) -> Option<&'a Value> {
        self.map.get(key).filter(|value| !value.is_null())
    }

    fn string(&self, key: &str) -> Result<Option<String>, String> {
        match self.get(key) {
            None => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.clone())),
            Some(_) => Err(self.bad(key, "a string")),
        }
    }

    fn boolean(&self, key: &str) -> Result<Option<bool>, String> {
        match self.get(key) {
            None => Ok(None),
            Some(Value::Bool(flag)) => Ok(Some(*flag)),
            Some(_) => Err(self.bad(key, "true or false")),
        }
    }

    fn number(&self, key: &str) -> Result<Option<f64>, String> {
        match self.get(key) {
            None => Ok(None),
            Some(value) => value
                .as_f64()
                .filter(|number| number.is_finite())
                .map(Some)
                .ok_or_else(|| self.bad(key, "a number")),
        }
    }

    fn strings(&self, key: &str) -> Result<Option<Vec<String>>, String> {
        let one = |value: &Value| value.as_str().map(str::to_string);
        match self.get(key) {
            None => Ok(None),
            Some(Value::Array(items)) if !items.is_empty() => items
                .iter()
                .map(|item| one(item).ok_or_else(|| self.bad(key, "a string or a list of strings")))
                .collect::<Result<Vec<_>, _>>()
                .map(Some),
            Some(value) => one(value)
                .map(|text| Some(vec![text]))
                .ok_or_else(|| self.bad(key, "a string or a non-empty list of strings")),
        }
    }

    /// A scalar compared as text: strings as they are, numbers and booleans as JSON.
    fn scalar(&self, key: &str) -> Result<Option<String>, String> {
        match self.get(key) {
            None => Ok(None),
            Some(value) => scalar_text(value)
                .map(Some)
                .ok_or_else(|| self.bad(key, "a string, number or boolean")),
        }
    }

    /// A URL pattern: a string, or `{"source", "flags"}` for a regex. Network sources read a
    /// plain string as an exact URL unless it holds `*` or `{` (a glob where `**` crosses `/`),
    /// like `chrome` network waits; page URLs (`substring`) match it as a substring instead.
    fn url(&self, key: &str, substring: bool) -> Result<Option<UrlMatcher>, String> {
        let Some(value) = self.get(key) else {
            return Ok(None);
        };
        let pattern = serde_json::from_value::<UrlPattern>(value.clone())
            .map_err(|_| self.bad(key, "a URL string or {\"source\", \"flags\"}"))?;
        let matcher = match pattern {
            UrlPattern::Text(text) if text.is_empty() => {
                return Err(self.bad(key, "a non-empty pattern"));
            }
            UrlPattern::Text(text) if substring && !text.contains(['*', '{']) => {
                UrlMatcher::substring(&text)
            }
            UrlPattern::Text(text) => UrlMatcher::text(&text),
            UrlPattern::Regex {
                source,
                flags,
            } => UrlMatcher::regex(&source, &flags),
        };
        matcher
            .map(Some)
            .map_err(|error| format!("browser `{}` option `{key}`: {error}", self.kind))
    }

    fn regex(&self, key: &str) -> Result<Option<Regex>, String> {
        let Some(value) = self.get(key) else {
            return Ok(None);
        };
        let (source, flags) = match serde_json::from_value::<UrlPattern>(value.clone()) {
            Ok(UrlPattern::Text(source)) => (source, String::new()),
            Ok(UrlPattern::Regex {
                source,
                flags,
            }) => (source, flags),
            Err(_) => return Err(self.bad(key, "a regex string or {\"source\", \"flags\"}")),
        };
        if let Some(flag) = flags
            .chars()
            .find(|flag| !matches!(flag, 'i' | 'm' | 's' | 'u' | 'g'))
        {
            return Err(self.bad(
                key,
                &format!("a regex with flags from i, m, s (not `{flag}`)"),
            ));
        }
        RegexBuilder::new(&source)
            .case_insensitive(flags.contains('i'))
            .multi_line(flags.contains('m'))
            .dot_matches_new_line(flags.contains('s'))
            .build()
            .map(Some)
            .map_err(|error| format!("browser `{}` option `{key}`: {error}", self.kind))
    }

    fn text_filter(&self) -> Result<TextFilter, String> {
        Ok(TextFilter {
            contains: self.string("contains")?,
            regex: self.regex("regex")?,
        })
    }

    fn net_filter(&self, with_status: bool) -> Result<NetFilter, String> {
        let resource_types = self
            .strings("resource_type")?
            .map(|types| {
                types
                    .iter()
                    .map(|value| normalize_resource_type(self.kind, value))
                    .collect::<Result<HashSet<_>, _>>()
            })
            .transpose()?;
        let status = match self.get("status") {
            Some(value) if with_status => Some(parse_statuses(self.kind, value)?),
            _ => None,
        };
        Ok(NetFilter {
            url: self.url("pattern", false)?,
            method: self
                .string("method")?
                .map(|method| method.trim().to_ascii_uppercase()),
            status,
            resource_types,
        })
    }
}

fn scalar_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(_) | Value::Bool(_) => Some(value.to_string()),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq)]
enum StatusMatch {
    Code(u16),
    Class(u16),
}

impl StatusMatch {
    fn matches(&self, status: u16) -> bool {
        match self {
            Self::Code(code) => *code == status,
            Self::Class(class) => status / 100 == *class,
        }
    }
}

fn parse_statuses(kind: &str, value: &Value) -> Result<Vec<StatusMatch>, String> {
    let invalid = || {
        format!(
            "browser `{kind}` option `status` must be an HTTP code (100-599), a class like \"5xx\", or a list of them"
        )
    };
    let one = |value: &Value| -> Result<StatusMatch, String> {
        match value {
            Value::Number(number) => number
                .as_u64()
                .filter(|code| (100..=599).contains(code))
                .map(|code| StatusMatch::Code(code as u16))
                .ok_or_else(invalid),
            Value::String(text) => {
                let text = text.trim().to_ascii_lowercase();
                let class = text
                    .strip_suffix("xx")
                    .and_then(|digit| digit.parse::<u16>().ok())
                    .filter(|digit| (1..=5).contains(digit));
                match class {
                    Some(class) => Ok(StatusMatch::Class(class)),
                    None => text
                        .parse::<u16>()
                        .ok()
                        .filter(|code| (100..=599).contains(code))
                        .map(StatusMatch::Code)
                        .ok_or_else(invalid),
                }
            }
            _ => Err(invalid()),
        }
    };
    match value {
        Value::Array(items) if items.is_empty() => Err(invalid()),
        Value::Array(items) => items.iter().map(one).collect(),
        other => Ok(vec![one(other)?]),
    }
}

const RESOURCE_TYPES: &[&str] = &[
    "document",
    "stylesheet",
    "image",
    "media",
    "font",
    "script",
    "texttrack",
    "xhr",
    "fetch",
    "prefetch",
    "eventsource",
    "websocket",
    "manifest",
    "signedexchange",
    "ping",
    "cspviolationreport",
    "preflight",
    "other",
];

/// CDP resource types as lowercase labels (`XHR` and `Xhr` both read `xhr`).
fn resource_label(name: &str) -> String {
    name.chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_ascii_lowercase()
}

fn normalize_resource_type(kind: &str, value: &str) -> Result<String, String> {
    let label = match resource_label(value).as_str() {
        "css" => "stylesheet".to_string(),
        "js" | "javascript" => "script".to_string(),
        other => other.to_string(),
    };
    if RESOURCE_TYPES.contains(&label.as_str()) {
        Ok(label)
    } else {
        Err(format!(
            "browser `{kind}` resource type `{value}` is not one of {}",
            RESOURCE_TYPES.join(", ")
        ))
    }
}

/// What `resource(kind=...)` selects: a CDP resource type, or media classes that also look at
/// the response MIME type (a video can load as `media`, `fetch` or `other`).
#[derive(Clone, Debug, PartialEq)]
enum ResourceClass {
    Type(String),
    Image,
    Video,
    Audio,
}

impl ResourceClass {
    fn parse(kind: &str, value: &str) -> Result<Self, String> {
        match resource_label(value).as_str() {
            "image" | "images" => Ok(Self::Image),
            "video" => Ok(Self::Video),
            "audio" => Ok(Self::Audio),
            _ => normalize_resource_type(kind, value).map(Self::Type),
        }
    }

    fn matches(&self, resource_type: &str, mime: Option<&str>) -> bool {
        let mime = mime.unwrap_or_default().to_ascii_lowercase();
        match self {
            Self::Image => resource_type == "image" || mime.starts_with("image/"),
            Self::Video => {
                mime.starts_with("video/")
                    || (resource_type == "media" && !mime.starts_with("audio/"))
            }
            Self::Audio => mime.starts_with("audio/"),
            Self::Type(expected) => resource_type == expected,
        }
    }
}

#[derive(Clone, Default)]
struct NetFilter {
    url: Option<UrlMatcher>,
    method: Option<String>,
    status: Option<Vec<StatusMatch>>,
    resource_types: Option<HashSet<String>>,
}

impl NetFilter {
    fn matches_request(&self, request: &RequestInfo) -> bool {
        self.url
            .as_ref()
            .is_none_or(|url| url.is_match(&request.url))
            && self
                .method
                .as_ref()
                .is_none_or(|method| request.method.eq_ignore_ascii_case(method))
            && self
                .resource_types
                .as_ref()
                .is_none_or(|types| types.contains(&request.resource_type))
    }

    fn matches_status(&self, status: Option<u16>) -> bool {
        match (&self.status, status) {
            (None, _) => true,
            (Some(_), None) => false,
            (Some(statuses), Some(status)) => {
                statuses.iter().any(|expected| expected.matches(status))
            }
        }
    }
}

#[derive(Clone, Default)]
struct TextFilter {
    contains: Option<String>,
    regex: Option<Regex>,
}

impl TextFilter {
    fn matches(&self, text: &str) -> bool {
        self.contains
            .as_deref()
            .is_none_or(|needle| text.contains(needle))
            && self.regex.as_ref().is_none_or(|regex| regex.is_match(text))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DownloadStates {
    started: bool,
    completed: bool,
    canceled: bool,
}

#[derive(Clone)]
enum EventMatcher {
    Console {
        levels: Option<HashSet<String>>,
        text: TextFilter,
    },
    Exception {
        text: TextFilter,
    },
    Request(NetFilter),
    Response {
        filter: NetFilter,
        finished: bool,
    },
    RequestFailed(NetFilter),
    Resource {
        filter: NetFilter,
        class: Option<ResourceClass>,
        loaded: bool,
    },
    WebSocket {
        url: Option<UrlMatcher>,
        sent: Option<bool>,
        text: TextFilter,
    },
    Navigation {
        url: Option<UrlMatcher>,
        main_only: bool,
        same_document: Option<bool>,
    },
    Dialog {
        kind: Option<String>,
        text: TextFilter,
    },
    Download {
        states: DownloadStates,
        url: Option<UrlMatcher>,
    },
}

fn normalize_level(kind: &str, level: &str) -> Result<String, String> {
    let level = level.trim().to_ascii_lowercase();
    let level = match level.as_str() {
        "warn" => "warning".to_string(),
        "verbose" => "debug".to_string(),
        _ => level,
    };
    if level.is_empty() || !level.chars().all(|ch| ch.is_ascii_lowercase() || ch == '_') {
        return Err(format!(
            "browser `{kind}` level `{level}` is not a console level (log, info, warning, error, debug, ...)"
        ));
    }
    Ok(level)
}

// ---------------------------------------------------------------------------------------------
// DOM state sources

#[derive(Clone, Debug, PartialEq)]
enum Field {
    Text,
    Value,
    Attr(String),
}

impl Field {
    fn parse(kind: &str, value: Option<&str>) -> Result<Self, String> {
        match value {
            None | Some("text") => Ok(Self::Text),
            Some("value") => Ok(Self::Value),
            Some(other) => match other.strip_prefix("attr:") {
                Some(name)
                    if !name.is_empty()
                        && name.chars().all(|ch| {
                            ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | ':' | '.')
                        }) =>
                {
                    Ok(Self::Attr(name.to_string()))
                }
                _ => Err(format!(
                    "browser `{kind}` option `field` must be text, value or attr:NAME"
                )),
            },
        }
    }

    fn attribute(&self) -> Option<&str> {
        match self {
            Self::Attr(name) => Some(name),
            _ => None,
        }
    }

    /// Text compares with collapsed whitespace, as rendered; values and attributes exactly.
    fn normalize(&self, text: &str) -> String {
        match self {
            Self::Text => normalize_space(text),
            _ => text.to_string(),
        }
    }
}

fn normalize_space(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CountOp {
    Eq,
    Gt,
    Ge,
    Lt,
    Le,
}

impl CountOp {
    fn parse(kind: &str, value: Option<&str>) -> Result<Self, String> {
        match value {
            None | Some("eq") => Ok(Self::Eq),
            Some("gt") => Ok(Self::Gt),
            Some("ge") => Ok(Self::Ge),
            Some("lt") => Ok(Self::Lt),
            Some("le") => Ok(Self::Le),
            Some(other) => Err(format!(
                "browser `{kind}` option `op` must be eq, gt, ge, lt or le, not `{other}`"
            )),
        }
    }

    fn holds(self, count: u64, value: u64) -> bool {
        match self {
            Self::Eq => count == value,
            Self::Gt => count > value,
            Self::Ge => count >= value,
            Self::Lt => count < value,
            Self::Le => count <= value,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
enum DomCheck {
    AnyVisible(bool),
    Attached(bool),
    Enabled(bool),
    Checked(bool),
    Count { op: CountOp, value: u64 },
    Equals { field: Field, value: String },
    Contains { field: Field, value: String },
    In { field: Field, values: Vec<String> },
}

#[derive(Clone, Debug, PartialEq)]
enum DomSource {
    Level(DomCheck),
    Changes(Field),
    CountValue,
    Rows {
        key: String,
        columns: Option<Vec<String>>,
    },
}

impl DomSource {
    fn field(&self) -> Option<&Field> {
        match self {
            Self::Level(
                DomCheck::Equals {
                    field, ..
                }
                | DomCheck::Contains {
                    field, ..
                }
                | DomCheck::In {
                    field, ..
                },
            )
            | Self::Changes(field) => Some(field),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
struct DomSpec {
    kind: String,
    source: DomSource,
    poll: Duration,
    expression: String,
    label: String,
}

fn parse_dom(kind: &str, opts: &Opts, locator: Option<&BrowserLocator>) -> Result<DomSpec, String> {
    let locator = locator.ok_or_else(|| format!("browser `{kind}` sources need target.locator"))?;
    if matches!(locator.strategy, LocatorStrategy::Ref { .. }) {
        return Err(format!(
            "browser `{kind}` sources cannot use snapshot refs, which expire with their snapshot; use a role, text, label, test id or CSS locator"
        ));
    }
    if !locator.frames.is_empty() {
        return Err(format!(
            "browser `{kind}` sources do not support frame-scoped locators"
        ));
    }
    let field =
        || -> Result<Field, String> { Field::parse(kind, opts.string("field")?.as_deref()) };
    let required = |key: &str| format!("browser `{kind}` sources need option `{key}`");
    let (source, mut allowed): (DomSource, Vec<&str>) = match kind {
        "appears" | "visible" => (DomSource::Level(DomCheck::AnyVisible(true)), vec![]),
        "disappears" | "hidden" => (DomSource::Level(DomCheck::AnyVisible(false)), vec![]),
        "attached" => (DomSource::Level(DomCheck::Attached(true)), vec![]),
        "detached" => (DomSource::Level(DomCheck::Attached(false)), vec![]),
        "enabled" => (DomSource::Level(DomCheck::Enabled(true)), vec![]),
        "disabled" => (DomSource::Level(DomCheck::Enabled(false)), vec![]),
        "checked" => (
            DomSource::Level(DomCheck::Checked(opts.boolean("value")?.unwrap_or(true))),
            vec!["value"],
        ),
        "count" => match opts.get("value") {
            None if opts.get("op").is_some() => return Err(required("value")),
            None => (DomSource::CountValue, vec![]),
            Some(value) => {
                let value = value
                    .as_u64()
                    .ok_or_else(|| opts.bad("value", "a non-negative integer"))?;
                let op = CountOp::parse(kind, opts.string("op")?.as_deref())?;
                (
                    DomSource::Level(DomCheck::Count {
                        op,
                        value,
                    }),
                    vec!["value", "op"],
                )
            }
        },
        "equals" => {
            let value = opts.scalar("value")?.ok_or_else(|| required("value"))?;
            let field = field()?;
            (
                DomSource::Level(DomCheck::Equals {
                    field,
                    value,
                }),
                vec!["value", "field"],
            )
        }
        "contains" => {
            let value = opts.scalar("value")?.ok_or_else(|| required("value"))?;
            let field = field()?;
            (
                DomSource::Level(DomCheck::Contains {
                    field,
                    value,
                }),
                vec!["value", "field"],
            )
        }
        "in" => {
            let values = match opts.get("values") {
                Some(Value::Array(items)) if !items.is_empty() => items
                    .iter()
                    .map(|item| {
                        scalar_text(item).ok_or_else(|| opts.bad("values", "a list of scalars"))
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                Some(_) => return Err(opts.bad("values", "a non-empty list of scalars")),
                None => return Err(required("values")),
            };
            let field = field()?;
            (
                DomSource::Level(DomCheck::In {
                    field,
                    values,
                }),
                vec!["values", "field"],
            )
        }
        "changes" => (DomSource::Changes(field()?), vec!["field"]),
        "rows_changed" => {
            let key = opts
                .string("key")?
                .filter(|key| !key.trim().is_empty())
                .ok_or_else(|| required("key"))?;
            let columns = opts.strings("columns")?;
            (
                DomSource::Rows {
                    key,
                    columns,
                },
                vec!["key", "columns"],
            )
        }
        other => return Err(format!("unknown browser DOM source `{other}`")),
    };
    allowed.push("poll");
    opts.allow(&allowed)?;
    let poll = opts.number("poll")?.unwrap_or(DEFAULT_POLL_SECS);
    if !(MIN_POLL_SECS..=MAX_POLL_SECS).contains(&poll) {
        return Err(opts.bad(
            "poll",
            &format!("between {MIN_POLL_SECS} and {MAX_POLL_SECS} seconds"),
        ));
    }
    let locator_value = locator_value(locator)?;
    let locator_json = locator_value.to_string();
    let expression = match &source {
        DomSource::Rows {
            ..
        } => rows_expression(&locator_json),
        other => state_expression(&locator_json, other.field().and_then(Field::attribute)),
    };
    Ok(DomSpec {
        kind: kind.to_string(),
        source,
        poll: Duration::from_secs_f64(poll),
        expression,
        label: describe_locator(&locator_value),
    })
}

/// The locator as the injected engine resolves it (frame scoping is never passed down).
fn locator_value(locator: &BrowserLocator) -> Result<Value, String> {
    let mut value = serde_json::to_value(locator)
        .map_err(|error| format!("failed to serialize browser locator: {error}"))?;
    if let Some(map) = value.as_object_mut() {
        map.remove("frames");
    }
    Ok(value)
}

/// A short readable name for a locator: `role=button "Save"`, `css=#total`, `text=Ready`.
fn describe_locator(locator: &Value) -> String {
    let by = locator
        .get("by")
        .and_then(Value::as_str)
        .unwrap_or("locator");
    let field = |key: &str| locator.get(key).and_then(Value::as_str);
    let mut label = match (field("role"), field("value")) {
        (Some(role), _) => format!("{by}={role}"),
        (None, Some(value)) => format!("{by}={}", truncate_chars(value, 80)),
        (None, None) => by.to_string(),
    };
    if let Some(name) = field("name") {
        label.push_str(&format!(" \"{}\"", truncate_chars(name, 80)));
    }
    label
}

const STATE_SCRIPT: &str = r#"(async () => {
  const injected = globalThis["__refact_injected__"];
  if (!injected) return { ok: false, error: "RefactInjected is not installed" };
  let elements;
  try {
    elements = injected.resolveAll(__LOCATOR__);
  } catch (error) {
    return { ok: false, error: String((error && error.message) || error) };
  }
  const state = async (element, name) => {
    try {
      return (await injected.elementState(element, name)).matches === true;
    } catch (error) {
      return null;
    }
  };
  const clip = (value) => (value === null || value === undefined ? null : String(value).slice(0, __MAX_TEXT__));
  let visible = 0;
  for (const element of elements.slice(0, __MAX_VISIBLE__)) {
    if (await state(element, "visible")) visible += 1;
  }
  let first = null;
  if (elements.length > 0) {
    const element = elements[0];
    const attribute = __ATTRIBUTE__;
    first = {
      visible: await state(element, "visible"),
      enabled: await state(element, "enabled"),
      checked: await state(element, "checked"),
      text: clip(element.innerText ?? element.textContent ?? ""),
      value: "value" in element ? clip(element.value) : null,
      attr: attribute === null ? null : clip(element.getAttribute(attribute)),
    };
  }
  return { ok: true, count: elements.length, visible, first };
})()"#;

const ROWS_SCRIPT: &str = r#"(() => {
  const injected = globalThis["__refact_injected__"];
  if (!injected) return { ok: false, error: "RefactInjected is not installed" };
  let elements;
  try {
    elements = injected.resolveAll(__LOCATOR__);
  } catch (error) {
    return { ok: false, error: String((error && error.message) || error) };
  }
  if (elements.length === 0) return { ok: true, found: false, count: 0 };
  const table = elements[0];
  const clean = (cell) => String(cell.innerText ?? cell.textContent ?? "").replace(/\s+/g, " ").trim().slice(0, __MAX_CELL__);
  const rowSelector = 'tr, [role="row"]';
  const cellSelector = 'th, td, [role="cell"], [role="gridcell"], [role="columnheader"], [role="rowheader"]';
  const owner = 'table, [role="table"], [role="grid"], [role="treegrid"]';
  const own = (row) => !table.matches(owner) || row.closest(owner) === table;
  const rows = Array.from(table.querySelectorAll(rowSelector)).filter(own);
  const cellsOf = (row) => Array.from(row.querySelectorAll(cellSelector)).filter((cell) => cell.closest(rowSelector) === row);
  const headerRow = rows.find((row) => row.querySelector('th, [role="columnheader"]') && !row.querySelector('td, [role="cell"], [role="gridcell"]'));
  const headers = headerRow ? cellsOf(headerRow).map(clean) : [];
  const records = [];
  let total = 0;
  for (const row of rows) {
    if (row === headerRow) continue;
    const cells = cellsOf(row).map(clean);
    if (cells.length === 0) continue;
    total += 1;
    if (records.length >= __MAX_ROWS__) continue;
    const record = {};
    cells.forEach((value, index) => { record[headers[index] || `column_${index + 1}`] = value; });
    records.push(record);
  }
  return { ok: true, found: true, count: elements.length, headers, rows: records, total };
})()"#;

/// Fills `__NAME__` placeholders in one pass, so inserted values are never rescanned.
fn fill_template(template: &str, values: &[(&str, &str)]) -> String {
    let mut filled = String::with_capacity(template.len() + 256);
    let mut rest = template;
    while let Some(start) = rest.find("__") {
        match values
            .iter()
            .find(|(name, _)| rest[start..].starts_with(name))
        {
            Some((name, value)) => {
                filled.push_str(&rest[..start]);
                filled.push_str(value);
                rest = &rest[start + name.len()..];
            }
            None => {
                filled.push_str(&rest[..start + 2]);
                rest = &rest[start + 2..];
            }
        }
    }
    filled.push_str(rest);
    filled
}

fn state_expression(locator_json: &str, attribute: Option<&str>) -> String {
    let attribute = serde_json::to_string(&attribute).unwrap_or_else(|_| "null".to_string());
    fill_template(
        STATE_SCRIPT,
        &[
            ("__LOCATOR__", locator_json),
            ("__ATTRIBUTE__", &attribute),
            ("__MAX_TEXT__", &MAX_TEXT_CHARS.to_string()),
            ("__MAX_VISIBLE__", &MAX_VISIBLE_SCAN.to_string()),
        ],
    )
}

fn rows_expression(locator_json: &str) -> String {
    fill_template(
        ROWS_SCRIPT,
        &[
            ("__LOCATOR__", locator_json),
            ("__MAX_CELL__", "500"),
            ("__MAX_ROWS__", &MAX_ROWS.to_string()),
        ],
    )
}

#[derive(Clone, Debug, Default, PartialEq)]
struct FirstElement {
    visible: Option<bool>,
    enabled: Option<bool>,
    checked: Option<bool>,
    text: Option<String>,
    value: Option<String>,
    attr: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct DomReading {
    count: u64,
    visible: u64,
    first: Option<FirstElement>,
}

impl DomReading {
    /// `Ok(None)` when the page could not be read this time (unknown, which is not false);
    /// `Err` when the locator itself failed.
    fn parse(raw: &Value) -> Result<Option<Self>, String> {
        if raw.get("ok").and_then(Value::as_bool) == Some(true) {
            let first = raw
                .get("first")
                .filter(|first| first.is_object())
                .map(|first| {
                    let text =
                        |key: &str| first.get(key).and_then(Value::as_str).map(str::to_string);
                    FirstElement {
                        visible: first.get("visible").and_then(Value::as_bool),
                        enabled: first.get("enabled").and_then(Value::as_bool),
                        checked: first.get("checked").and_then(Value::as_bool),
                        text: text("text"),
                        value: text("value"),
                        attr: text("attr"),
                    }
                });
            return Ok(Some(Self {
                count: raw.get("count").and_then(Value::as_u64).unwrap_or(0),
                visible: raw.get("visible").and_then(Value::as_u64).unwrap_or(0),
                first,
            }));
        }
        match raw.get("error").and_then(Value::as_str) {
            // A missing `within` scope means nothing matches yet, not a broken locator.
            Some(error) if error.contains("Scope selector not found") => Ok(Some(Self::default())),
            Some(error) => Err(error.to_string()),
            None => Ok(None),
        }
    }

    fn observed(&self, field: &Field) -> Option<String> {
        let first = self.first.as_ref()?;
        match field {
            Field::Text => first.text.as_deref().map(normalize_space),
            Field::Value => first.value.clone(),
            Field::Attr(_) => first.attr.clone(),
        }
    }
}

impl DomCheck {
    fn holds(&self, reading: &DomReading) -> bool {
        let first = reading.first.as_ref();
        match self {
            Self::AnyVisible(expected) => (reading.visible > 0) == *expected,
            Self::Attached(expected) => (reading.count > 0) == *expected,
            Self::Enabled(expected) => first
                .and_then(|first| first.enabled)
                .is_some_and(|enabled| enabled == *expected),
            Self::Checked(expected) => first
                .and_then(|first| first.checked)
                .is_some_and(|checked| checked == *expected),
            Self::Count {
                op,
                value,
            } => op.holds(reading.count, *value),
            Self::Equals {
                field,
                value,
            } => reading
                .observed(field)
                .is_some_and(|observed| observed == field.normalize(value)),
            Self::Contains {
                field,
                value,
            } => reading
                .observed(field)
                .is_some_and(|observed| observed.contains(field.normalize(value).as_str())),
            Self::In {
                field,
                values,
            } => reading.observed(field).is_some_and(|observed| {
                values
                    .iter()
                    .any(|value| observed == field.normalize(value))
            }),
        }
    }
}

#[derive(Default)]
struct DomState {
    last: Option<Value>,
    rows: Option<Vec<(String, Map<String, Value>)>>,
}

impl DomState {
    /// The observation for one reading of a level or value source: only a determinate reading
    /// that differs from the last one sent (the first one is the baseline). `document` counts
    /// the tab's cross-document navigations; the sample key changes with it, so every new
    /// document starts from its own baseline.
    fn sample(
        &mut self,
        spec: &DomSpec,
        reading: &DomReading,
        tab_id: &str,
        document: u64,
    ) -> Option<Value> {
        let first_text = || {
            reading
                .first
                .as_ref()
                .and_then(|first| first.text.as_deref())
                .map(|text| Value::String(truncate_chars(&normalize_space(text), 200)))
                .unwrap_or(Value::Null)
        };
        let field_value = |field: &Field| {
            reading
                .observed(field)
                .map(Value::String)
                .unwrap_or(Value::Null)
        };
        let (mode, value, observed) = match &spec.source {
            DomSource::Level(check) => {
                let observed = spec
                    .source
                    .field()
                    .map(field_value)
                    .unwrap_or_else(first_text);
                ("level", Value::Bool(check.holds(reading)), observed)
            }
            DomSource::Changes(field) => {
                let observed = field_value(field);
                ("value", observed.clone(), observed)
            }
            DomSource::CountValue => ("value", json!(reading.count), json!(reading.count)),
            DomSource::Rows {
                ..
            } => return None,
        };
        if self.last.as_ref() == Some(&value) {
            return None;
        }
        let previous = self.last.replace(value.clone()).unwrap_or(Value::Null);
        let summary = format!("{} {}: {}", spec.label, spec.kind, short_value(&value));
        let fingerprint = format!("dom|{}|{}|{}", spec.kind, spec.label, value);
        let data = json!({
            "value": value,
            "previous": previous,
            "count": reading.count,
            "observed": observed,
            "tab_id": tab_id,
        });
        let mut sample = observation(&spec.kind, summary, data, fingerprint);
        sample["sample"] =
            json!({"mode": mode, "value": value, "key": format!("{tab_id}#{document}")});
        Some(sample)
    }

    /// Keyed row changes against the last determinate table: additions, changed cells and rows
    /// no longer shown. A row that is not shown is reported as missing, never as deleted.
    fn rows(
        &mut self,
        spec: &DomSpec,
        raw: &Value,
        initial: bool,
        tab_id: &str,
    ) -> Result<Option<Value>, String> {
        let DomSource::Rows {
            key,
            columns,
        } = &spec.source
        else {
            return Ok(None);
        };
        if raw.get("ok").and_then(Value::as_bool) != Some(true) {
            return match raw.get("error").and_then(Value::as_str) {
                Some(error) if !error.contains("Scope selector not found") => {
                    Err(error.to_string())
                }
                _ => Ok(None),
            };
        }
        if raw.get("found").and_then(Value::as_bool) != Some(true) {
            return Ok(None);
        }
        let empty = Vec::new();
        let raw_rows = raw.get("rows").and_then(Value::as_array).unwrap_or(&empty);
        let (current, without_key, duplicates) = project_rows(raw_rows, key, columns.as_deref());
        let previous = self.rows.replace(current.clone());
        let (added, changed, missing) = match &previous {
            None if !initial => return Ok(None),
            None => (
                current
                    .iter()
                    .map(|(_, row)| Value::Object(row.clone()))
                    .collect(),
                Vec::new(),
                Vec::new(),
            ),
            Some(previous) => diff_rows(previous, &current),
        };
        if added.is_empty() && changed.is_empty() && missing.is_empty() {
            return Ok(None);
        }
        let summary = format!(
            "{} rows: {} added, {} changed, {} missing",
            spec.label,
            added.len(),
            changed.len(),
            missing.len()
        );
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for (row_key, _) in &current {
            row_key.hash(&mut hasher);
        }
        (added.len(), changed.len(), missing.len()).hash(&mut hasher);
        let fingerprint = format!("rows|{}|{:x}", spec.label, hasher.finish());
        let data = json!({
            "added": added,
            "changed": changed,
            "missing": missing,
            "rows": current.len(),
            "total": raw.get("total").cloned().unwrap_or(Value::Null),
            "without_key": without_key,
            "duplicate_keys": duplicates,
            "tab_id": tab_id,
        });
        Ok(Some(observation(&spec.kind, summary, data, fingerprint)))
    }
}

type KeyedRows = Vec<(String, Map<String, Value>)>;

/// Rows keyed by `key`, keeping only `columns` (plus the key) when given. Rows without a key
/// and repeated keys are counted, not guessed at.
fn project_rows(
    rows: &[Value],
    key: &str,
    columns: Option<&[String]>,
) -> (KeyedRows, usize, usize) {
    let mut projected = Vec::new();
    let mut seen = HashSet::new();
    let (mut without_key, mut duplicates) = (0, 0);
    for row in rows {
        let Some(cells) = row.as_object() else {
            without_key += 1;
            continue;
        };
        let Some(row_key) = cells
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|row_key| !row_key.is_empty())
        else {
            without_key += 1;
            continue;
        };
        if !seen.insert(row_key.to_string()) {
            duplicates += 1;
            continue;
        }
        let kept = match columns {
            None => cells.clone(),
            Some(columns) => std::iter::once(key)
                .chain(columns.iter().map(String::as_str))
                .map(|column| {
                    let cell = cells.get(column).cloned().unwrap_or(Value::Null);
                    (column.to_string(), cell)
                })
                .collect(),
        };
        projected.push((row_key.to_string(), kept));
    }
    (projected, without_key, duplicates)
}

fn diff_rows(previous: &KeyedRows, current: &KeyedRows) -> (Vec<Value>, Vec<Value>, Vec<Value>) {
    let before = previous
        .iter()
        .map(|(key, row)| (key.as_str(), row))
        .collect::<HashMap<_, _>>();
    let now = current
        .iter()
        .map(|(key, _)| key.as_str())
        .collect::<HashSet<_>>();
    let mut added = Vec::new();
    let mut changed = Vec::new();
    for (key, row) in current {
        match before.get(key.as_str()) {
            None => added.push(Value::Object(row.clone())),
            Some(old) if *old != row => changed.push(json!({
                "key": key,
                "before": Value::Object((*old).clone()),
                "after": Value::Object(row.clone()),
            })),
            Some(_) => {}
        }
    }
    let missing = previous
        .iter()
        .filter(|(key, _)| !now.contains(key.as_str()))
        .map(|(key, _)| Value::String(key.clone()))
        .collect();
    (added, changed, missing)
}

// ---------------------------------------------------------------------------------------------
// Observations

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

fn observation(kind: &str, summary: String, data: Value, fingerprint: String) -> Value {
    json!({
        "kind": kind,
        "summary": truncate_chars(&summary, 300),
        "data": data,
        "fingerprint": fingerprint,
        "observed_at_ms": now_ms(),
        "prefiltered": true,
    })
}

fn truncate_chars(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

fn short_value(value: &Value) -> String {
    match value {
        Value::String(text) => truncate_chars(text, 80),
        other => truncate_chars(&other.to_string(), 80),
    }
}

/// A URL bounded for summaries and data; `data:`/`blob:` payloads are reduced to their type.
fn short_url(url: &str) -> String {
    let scheme = url
        .get(..5)
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if scheme == "data:" || scheme == "blob:" {
        let media_type = url[5..]
            .chars()
            .take_while(|ch| *ch != ',' && *ch != ';')
            .take(60)
            .collect::<String>();
        return format!("{scheme}{media_type} [embedded]");
    }
    truncate_chars(url, MAX_URL_CHARS)
}

/// The URL without query or fragment, so fingerprints do not split on volatile ids.
fn url_identity(url: &str) -> &str {
    url.split(['?', '#']).next().unwrap_or(url)
}

fn masked_url(url: &str) -> String {
    let masked = if url.starts_with("http://") || url.starts_with("https://") {
        match url.split_once('?') {
            Some((base, _)) => format!("{}?[REDACTED]", refact_browser::mask_text(base)),
            None => refact_browser::mask_text(url),
        }
    } else {
        refact_browser::mask_text(url)
    };
    short_url(&masked)
}

// ---------------------------------------------------------------------------------------------
// Tab events

/// The part of a CDP event an observer acts on; tests drive the handler with these directly.
#[derive(Clone, Debug, PartialEq)]
enum SourceEvent {
    Console {
        level: String,
        text: String,
        url: Option<String>,
        line: Option<i64>,
        source: Option<String>,
    },
    Exception {
        message: String,
        name: Option<String>,
        url: Option<String>,
        line: Option<i64>,
        column: Option<i64>,
        stack: Vec<String>,
    },
    Request {
        id: String,
        url: String,
        method: String,
        resource_type: String,
        frame_id: Option<String>,
        redirect: Option<RedirectHop>,
    },
    Response {
        id: String,
        url: String,
        status: u16,
        mime: String,
        resource_type: String,
    },
    Finished {
        id: String,
        bytes: u64,
    },
    Failed {
        id: String,
        error: String,
        canceled: bool,
        resource_type: String,
    },
    SocketCreated {
        id: String,
        url: String,
    },
    SocketFrame {
        id: String,
        sent: bool,
        opcode: u8,
        payload: String,
    },
    SocketClosed {
        id: String,
    },
    /// `main` is known for cross-document commits and resolved by frame id otherwise.
    Navigated {
        frame_id: String,
        main: Option<bool>,
        url: String,
        same_document: bool,
    },
    Dialog {
        kind: String,
        message: String,
        default_value: String,
        url: String,
    },
    DownloadBegin {
        guid: String,
        url: String,
        suggested_filename: String,
    },
    DownloadProgress {
        guid: String,
        state: String,
        received: u64,
        total: u64,
    },
    WindowOpen,
}

/// The response of the previous hop of a redirected request.
#[derive(Clone, Debug, PartialEq)]
struct RedirectHop {
    status: u16,
    mime: String,
}

fn json_text(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn json_line(value: &Value, key: &str) -> Option<i64> {
    value.get(key).and_then(Value::as_i64).map(|line| line + 1)
}

fn source_event(event: &Event) -> Option<SourceEvent> {
    let event = match event {
        Event::RuntimeConsoleAPICalled(call) => {
            let text = call
                .params
                .args
                .iter()
                .map(|arg| {
                    arg.value
                        .as_ref()
                        .map(|value| match value {
                            Value::String(text) => text.clone(),
                            other => other.to_string(),
                        })
                        .or_else(|| arg.description.clone())
                        .unwrap_or_default()
                })
                .collect::<Vec<_>>()
                .join(" ");
            let params = serde_json::to_value(&call.params).unwrap_or(Value::Null);
            let frame = &params["stackTrace"]["callFrames"][0];
            SourceEvent::Console {
                level: refact_browser::console_level_label(&format!("{:?}", call.params.Type)),
                text,
                url: json_text(frame, "url"),
                line: json_line(frame, "lineNumber"),
                source: None,
            }
        }
        Event::LogEntryAdded(added) => {
            let entry = &added.params.entry;
            let raw = serde_json::to_value(entry).unwrap_or(Value::Null);
            let level = refact_browser::console_level_label(&format!("{:?}", entry.level));
            SourceEvent::Console {
                level: if level == "verbose" {
                    "debug".to_string()
                } else {
                    level
                },
                text: entry.text.clone(),
                url: json_text(&raw, "url"),
                line: json_line(&raw, "lineNumber"),
                source: json_text(&raw, "source"),
            }
        }
        Event::RuntimeExceptionThrown(thrown) => exception_event(
            &serde_json::to_value(&thrown.params.exception_details).unwrap_or(Value::Null),
        ),
        Event::NetworkRequestWillBeSent(sent) => {
            let params = &sent.params;
            SourceEvent::Request {
                id: params.request_id.clone(),
                url: params.request.url.clone(),
                method: params.request.method.clone(),
                resource_type: params
                    .Type
                    .as_ref()
                    .map(|kind| resource_label(&format!("{kind:?}")))
                    .unwrap_or_else(|| "other".to_string()),
                frame_id: params.frame_id.clone(),
                redirect: params
                    .redirect_response
                    .as_ref()
                    .map(|response| RedirectHop {
                        status: response.status as u16,
                        mime: response.mime_type.clone(),
                    }),
            }
        }
        Event::NetworkResponseReceived(received) => {
            let params = &received.params;
            SourceEvent::Response {
                id: params.request_id.clone(),
                url: params.response.url.clone(),
                status: params.response.status as u16,
                mime: params.response.mime_type.clone(),
                resource_type: resource_label(&format!("{:?}", params.Type)),
            }
        }
        Event::NetworkLoadingFinished(finished) => SourceEvent::Finished {
            id: finished.params.request_id.clone(),
            bytes: finished.params.encoded_data_length.max(0.0) as u64,
        },
        Event::NetworkLoadingFailed(failed) => SourceEvent::Failed {
            id: failed.params.request_id.clone(),
            error: failed.params.error_text.clone(),
            canceled: failed.params.canceled.unwrap_or(false),
            resource_type: resource_label(&format!("{:?}", failed.params.Type)),
        },
        _ => return socket_or_page_event(event),
    };
    Some(event)
}

fn socket_or_page_event(event: &Event) -> Option<SourceEvent> {
    let event = match event {
        Event::NetworkWebSocketCreated(created) => SourceEvent::SocketCreated {
            id: created.params.request_id.clone(),
            url: created.params.url.clone(),
        },
        Event::NetworkWebSocketFrameSent(frame) => SourceEvent::SocketFrame {
            id: frame.params.request_id.clone(),
            sent: true,
            opcode: frame.params.response.opcode as u8,
            payload: frame.params.response.payload_data.clone(),
        },
        Event::NetworkWebSocketFrameReceived(frame) => SourceEvent::SocketFrame {
            id: frame.params.request_id.clone(),
            sent: false,
            opcode: frame.params.response.opcode as u8,
            payload: frame.params.response.payload_data.clone(),
        },
        Event::NetworkWebSocketClosed(closed) => SourceEvent::SocketClosed {
            id: closed.params.request_id.clone(),
        },
        Event::PageFrameNavigated(navigated) => {
            let frame = &navigated.params.frame;
            SourceEvent::Navigated {
                frame_id: frame.id.clone(),
                main: Some(frame.parent_id.is_none()),
                url: frame.url.clone(),
                same_document: false,
            }
        }
        Event::PageNavigatedWithinDocument(navigated) => SourceEvent::Navigated {
            frame_id: navigated.params.frame_id.clone(),
            main: None,
            url: navigated.params.url.clone(),
            same_document: true,
        },
        Event::PageJavascriptDialogOpening(dialog) => SourceEvent::Dialog {
            kind: format!("{:?}", dialog.params.Type).to_ascii_lowercase(),
            message: dialog.params.message.clone(),
            default_value: dialog.params.default_prompt.clone().unwrap_or_default(),
            url: dialog.params.url.clone(),
        },
        Event::PageDownloadWillBegin(begin) => {
            let params = serde_json::to_value(&begin.params).unwrap_or(Value::Null);
            SourceEvent::DownloadBegin {
                guid: json_text(&params, "guid").unwrap_or_default(),
                url: json_text(&params, "url").unwrap_or_default(),
                suggested_filename: json_text(&params, "suggestedFilename").unwrap_or_default(),
            }
        }
        Event::PageDownloadProgress(progress) => {
            let params = serde_json::to_value(&progress.params).unwrap_or(Value::Null);
            let bytes = |key: &str| {
                params
                    .get(key)
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0)
                    .max(0.0) as u64
            };
            SourceEvent::DownloadProgress {
                guid: json_text(&params, "guid").unwrap_or_default(),
                state: json_text(&params, "state").unwrap_or_else(|| "inProgress".to_string()),
                received: bytes("receivedBytes"),
                total: bytes("totalBytes"),
            }
        }
        Event::PageWindowOpen(_) => SourceEvent::WindowOpen,
        _ => return None,
    };
    Some(event)
}

fn exception_event(details: &Value) -> SourceEvent {
    let exception = &details["exception"];
    let description = json_text(exception, "description")
        .or_else(|| {
            exception
                .get("value")
                .and_then(scalar_text)
                .map(|value| format!("Uncaught {value}"))
        })
        .or_else(|| json_text(details, "text"))
        .unwrap_or_else(|| "Uncaught exception".to_string());
    let mut lines = description.lines();
    let message = lines.next().unwrap_or_default().trim().to_string();
    let mut stack = lines
        .map(str::trim)
        .filter(|line| line.starts_with("at "))
        .take(MAX_STACK_FRAMES)
        .map(str::to_string)
        .collect::<Vec<_>>();
    let frames = details["stackTrace"]["callFrames"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if stack.is_empty() {
        stack = frames
            .iter()
            .take(MAX_STACK_FRAMES)
            .map(|frame| {
                let function = frame["functionName"]
                    .as_str()
                    .filter(|name| !name.is_empty())
                    .unwrap_or("<anonymous>");
                let url = frame["url"].as_str().unwrap_or_default();
                let line = frame["lineNumber"].as_i64().unwrap_or(0) + 1;
                let column = frame["columnNumber"].as_i64().unwrap_or(0) + 1;
                format!("at {function} ({url}:{line}:{column})")
            })
            .collect();
    }
    let name = json_text(exception, "className").or_else(|| {
        message
            .split_once(':')
            .map(|(name, _)| name.trim())
            .filter(|name| {
                !name.is_empty()
                    && name
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '$')
            })
            .map(str::to_string)
    });
    SourceEvent::Exception {
        message,
        name,
        url: json_text(details, "url")
            .or_else(|| frames.first().and_then(|frame| json_text(frame, "url"))),
        line: json_line(details, "lineNumber"),
        column: json_line(details, "columnNumber"),
        stack,
    }
}

#[derive(Clone, Debug, Default)]
struct RequestInfo {
    url: String,
    method: String,
    resource_type: String,
    frame_id: Option<String>,
    status: Option<u16>,
    mime: Option<String>,
}

/// In-flight requests of one tab for one observer, bounded: the oldest entries go first.
#[derive(Default)]
struct RequestTable {
    entries: HashMap<String, (u64, RequestInfo)>,
    order: VecDeque<(String, u64)>,
    serial: u64,
}

impl RequestTable {
    fn insert(&mut self, id: String, info: RequestInfo) {
        self.serial += 1;
        self.order.push_back((id.clone(), self.serial));
        self.entries.insert(id, (self.serial, info));
        while self.entries.len() > MAX_TRACKED {
            let Some((oldest, serial)) = self.order.pop_front() else {
                break;
            };
            if self
                .entries
                .get(&oldest)
                .is_some_and(|(current, _)| *current == serial)
            {
                self.entries.remove(&oldest);
            }
        }
        if self.order.len() > MAX_TRACKED * 2 {
            let entries = &self.entries;
            self.order.retain(|(id, serial)| {
                entries
                    .get(id)
                    .is_some_and(|(current, _)| current == serial)
            });
        }
    }

    fn get_mut(&mut self, id: &str) -> Option<&mut RequestInfo> {
        self.entries.get_mut(id).map(|(_, info)| info)
    }

    fn remove(&mut self, id: &str) -> Option<RequestInfo> {
        self.entries.remove(id).map(|(_, info)| info)
    }
}

fn net_observation(
    kind: &str,
    tab_id: &str,
    id: &str,
    request: &RequestInfo,
    bytes: Option<u64>,
    failure: Option<(&str, bool)>,
) -> Value {
    let url = masked_url(&request.url);
    let mut data = json!({
        "url": url,
        "method": request.method,
        "status": request.status,
        "resource_type": request.resource_type,
        "request_id": id,
        "mime_type": request.mime,
        "frame_id": request.frame_id,
        "tab_id": tab_id,
    });
    if let Some(bytes) = bytes {
        data["bytes"] = json!(bytes);
    }
    let status = request
        .status
        .map(|status| status.to_string())
        .unwrap_or_else(|| "-".to_string());
    let (summary, outcome) = match failure {
        Some((error, canceled)) => {
            data["error"] = json!(error);
            data["canceled"] = json!(canceled);
            (
                format!("{} {url} failed: {error}", request.method),
                error.to_string(),
            )
        }
        None => (format!("{} {url} {status}", request.method), status),
    };
    let fingerprint = format!("{kind}|{}|{}|{outcome}", request.method, url_identity(&url));
    observation(kind, summary, data, fingerprint)
}

fn resource_observation(
    kind: &str,
    tab_id: &str,
    id: &str,
    request: &RequestInfo,
    bytes: Option<u64>,
    error: Option<&str>,
) -> Value {
    let url = masked_url(&request.url);
    let data = json!({
        "url": url,
        "mime": request.mime,
        "bytes": bytes,
        "status": request.status,
        "resource_type": request.resource_type,
        "request_id": id,
        "error": error,
        "tab_id": tab_id,
    });
    let summary = match error {
        Some(error) => format!("{} {url} failed: {error}", request.resource_type),
        None => format!("{} {url} loaded", request.resource_type),
    };
    let fingerprint = format!("{kind}|{}|{}", request.resource_type, url_identity(&url));
    observation(kind, summary, data, fingerprint)
}

struct DownloadTrack {
    url: String,
    suggested_filename: String,
    agent: bool,
}

#[derive(Default)]
struct Handled {
    observations: Vec<Value>,
    /// A main-frame cross-document navigation was committed.
    navigated: bool,
    /// The page asked to open a window; the popup watcher should look now.
    window_opened: bool,
}

/// The per-observer state behind one tab listener. `matcher: None` only watches navigations
/// and window opens for a DOM, popup or closed source.
struct EventHandler {
    kind: String,
    matcher: Option<EventMatcher>,
    tab_id: String,
    main_frame: String,
    requests: RequestTable,
    sockets: HashMap<String, String>,
    downloads: HashMap<String, DownloadTrack>,
    downloads_dir: PathBuf,
    /// Whether a download beginning now is the agent's (always true without a project shell).
    agent_download: Box<dyn Fn() -> bool + Send + Sync>,
}

impl EventHandler {
    fn new(kind: &str, matcher: Option<EventMatcher>, target: &BrowserTarget) -> Self {
        let ownership = Arc::downgrade(&target.ownership);
        let tab_id = target.tab_id.clone();
        Self {
            kind: kind.to_string(),
            matcher,
            tab_id: target.tab_id.clone(),
            // A page target's main frame id is its target id until a commit says otherwise.
            main_frame: target.tab_id.clone(),
            requests: RequestTable::default(),
            sockets: HashMap::new(),
            downloads: HashMap::new(),
            downloads_dir: target.downloads_dir.clone(),
            agent_download: Box::new(move || {
                ownership
                    .upgrade()
                    .is_some_and(|ownership| agent_batch_active(&ownership, &tab_id))
            }),
        }
    }

    fn handle(&mut self, event: SourceEvent) -> Handled {
        let mut handled = Handled::default();
        match event {
            SourceEvent::Navigated {
                frame_id,
                main,
                url,
                same_document,
            } => {
                let is_main = main.unwrap_or(frame_id == self.main_frame);
                if main == Some(true) {
                    self.main_frame = frame_id.clone();
                }
                handled.navigated = is_main && !same_document;
                if let Some(EventMatcher::Navigation {
                    url: filter,
                    main_only,
                    same_document: wanted,
                }) = &self.matcher
                {
                    let matches = (is_main || !main_only)
                        && wanted.is_none_or(|wanted| wanted == same_document)
                        && filter.as_ref().is_none_or(|filter| filter.is_match(&url));
                    if matches {
                        let url = masked_url(&url);
                        let data = json!({
                            "url": url,
                            "frame_id": frame_id,
                            "main_frame": is_main,
                            "same_document": same_document,
                            "tab_id": self.tab_id,
                        });
                        let summary = format!("navigated to {url}");
                        let fingerprint = format!("navigation|{}", url_identity(&url));
                        handled.observations.push(observation(
                            &self.kind,
                            summary,
                            data,
                            fingerprint,
                        ));
                    }
                }
            }
            SourceEvent::WindowOpen => handled.window_opened = true,
            event => self.matched(event, &mut handled.observations),
        }
        handled
    }

    fn matched(&mut self, event: SourceEvent, out: &mut Vec<Value>) {
        let Some(matcher) = &self.matcher else {
            return;
        };
        let (kind, tab_id) = (self.kind.as_str(), self.tab_id.as_str());
        match matcher {
            EventMatcher::Request(_)
            | EventMatcher::Response {
                ..
            }
            | EventMatcher::RequestFailed(_)
            | EventMatcher::Resource {
                ..
            } => network_event(kind, tab_id, matcher, &mut self.requests, event, out),
            EventMatcher::Console {
                levels,
                text,
            } => console_event(kind, tab_id, levels.as_ref(), text, event, out),
            EventMatcher::Exception {
                text,
            } => exception_observation(kind, tab_id, text, event, out),
            EventMatcher::WebSocket {
                url,
                sent,
                text,
            } => {
                let filter = SocketFilter {
                    url: url.as_ref(),
                    sent: *sent,
                    text,
                };
                websocket_event(kind, tab_id, &filter, &mut self.sockets, event, out)
            }
            EventMatcher::Dialog {
                kind: wanted,
                text,
            } => dialog_event(kind, tab_id, wanted.as_deref(), text, event, out),
            EventMatcher::Download {
                states,
                url,
            } => {
                let context = DownloadContext {
                    kind,
                    tab_id,
                    states: *states,
                    url: url.as_ref(),
                    downloads_dir: &self.downloads_dir,
                    agent_download: &*self.agent_download,
                };
                download_event(&context, &mut self.downloads, event, out)
            }
            EventMatcher::Navigation {
                ..
            } => {}
        }
    }
}

/// Whether an agent batch runs on `tab_id` or an opener of it, the project shell's rule for an
/// agent's download; without a shell every download of an agent-accessible tab is the agent's.
fn agent_batch_active(ownership: &RuntimeOwnership, tab_id: &str) -> bool {
    let Some(events) = ownership.shell_events() else {
        return true;
    };
    let journal = ownership.shell_journal();
    let mut tab = tab_id.to_string();
    for _ in 0..MAX_OPENER_HOPS {
        if journal.agent_active(&tab) {
            return true;
        }
        match events.tab(&tab).and_then(|state| state.opener_tab_id) {
            Some(opener) => tab = opener,
            None => return false,
        }
    }
    false
}

fn network_event(
    kind: &str,
    tab_id: &str,
    matcher: &EventMatcher,
    requests: &mut RequestTable,
    event: SourceEvent,
    out: &mut Vec<Value>,
) {
    match event {
        SourceEvent::Request {
            id,
            url,
            method,
            resource_type,
            frame_id,
            redirect,
        } => {
            if let Some(hop) = redirect {
                // The redirect answered the previous hop: that is its response and its end.
                if let Some(mut previous) = requests.remove(&id) {
                    previous.status = Some(hop.status);
                    previous.mime = Some(hop.mime);
                    if let EventMatcher::Response {
                        filter, ..
                    } = matcher
                    {
                        if filter.matches_request(&previous)
                            && filter.matches_status(previous.status)
                        {
                            out.push(net_observation(kind, tab_id, &id, &previous, None, None));
                        }
                    }
                }
            }
            let request = RequestInfo {
                url,
                method,
                resource_type,
                frame_id,
                status: None,
                mime: None,
            };
            if let EventMatcher::Request(filter) = matcher {
                if filter.matches_request(&request) {
                    out.push(net_observation(kind, tab_id, &id, &request, None, None));
                }
            }
            requests.insert(id, request);
        }
        SourceEvent::Response {
            id,
            url,
            status,
            mime,
            resource_type,
        } => {
            if requests.get_mut(&id).is_none() {
                // Started before this observer: the method is unknown, never guessed.
                let request = RequestInfo {
                    url: url.clone(),
                    resource_type,
                    ..RequestInfo::default()
                };
                requests.insert(id.clone(), request);
            }
            let Some(request) = requests.get_mut(&id) else {
                return;
            };
            request.status = Some(status);
            request.mime = Some(mime);
            if request.url.is_empty() {
                request.url = url;
            }
            if let EventMatcher::Response {
                filter,
                finished: false,
            } = matcher
            {
                if filter.matches_request(request) && filter.matches_status(request.status) {
                    out.push(net_observation(kind, tab_id, &id, request, None, None));
                }
            }
        }
        SourceEvent::Finished {
            id,
            bytes,
        } => {
            let Some(request) = requests.remove(&id) else {
                return;
            };
            match matcher {
                EventMatcher::Response {
                    filter,
                    finished: true,
                } if filter.matches_request(&request) && filter.matches_status(request.status) => {
                    out.push(net_observation(
                        kind,
                        tab_id,
                        &id,
                        &request,
                        Some(bytes),
                        None,
                    ));
                }
                EventMatcher::Resource {
                    filter,
                    class,
                    loaded,
                } => {
                    let http_failure = request.status.is_some_and(|status| status >= 400);
                    if *loaded != http_failure && resource_matches(filter, class.as_ref(), &request)
                    {
                        let error =
                            http_failure.then(|| format!("HTTP {}", request.status.unwrap_or(0)));
                        out.push(resource_observation(
                            kind,
                            tab_id,
                            &id,
                            &request,
                            Some(bytes),
                            error.as_deref(),
                        ));
                    }
                }
                _ => {}
            }
        }
        SourceEvent::Failed {
            id,
            error,
            canceled,
            resource_type,
        } => {
            let request = requests.remove(&id).unwrap_or(RequestInfo {
                resource_type,
                ..RequestInfo::default()
            });
            match matcher {
                EventMatcher::RequestFailed(filter) if filter.matches_request(&request) => {
                    let failure = Some((error.as_str(), canceled));
                    out.push(net_observation(kind, tab_id, &id, &request, None, failure));
                }
                EventMatcher::Resource {
                    filter,
                    class,
                    loaded: false,
                } if resource_matches(filter, class.as_ref(), &request) => {
                    out.push(resource_observation(
                        kind,
                        tab_id,
                        &id,
                        &request,
                        None,
                        Some(error.as_str()),
                    ));
                }
                _ => {}
            }
        }
        _ => {}
    }
}

fn resource_matches(
    filter: &NetFilter,
    class: Option<&ResourceClass>,
    request: &RequestInfo,
) -> bool {
    filter.matches_request(request)
        && class.is_none_or(|class| class.matches(&request.resource_type, request.mime.as_deref()))
}

fn console_event(
    kind: &str,
    tab_id: &str,
    levels: Option<&HashSet<String>>,
    filter: &TextFilter,
    event: SourceEvent,
    out: &mut Vec<Value>,
) {
    let SourceEvent::Console {
        level,
        text,
        url,
        line,
        source,
    } = event
    else {
        return;
    };
    if levels.is_some_and(|levels| !levels.contains(&level)) || !filter.matches(&text) {
        return;
    }
    let text = truncate_chars(&refact_browser::mask_text(&text), MAX_TEXT_CHARS);
    let summary = format!("console.{level}: {text}");
    let fingerprint = format!("console|{level}|{}", truncate_chars(&text, 200));
    let data = json!({
        "level": level,
        "text": text,
        "url": url.as_deref().map(masked_url),
        "line": line,
        "source": source,
        "tab_id": tab_id,
    });
    out.push(observation(kind, summary, data, fingerprint));
}

fn exception_observation(
    kind: &str,
    tab_id: &str,
    filter: &TextFilter,
    event: SourceEvent,
    out: &mut Vec<Value>,
) {
    let SourceEvent::Exception {
        message,
        name,
        url,
        line,
        column,
        stack,
    } = event
    else {
        return;
    };
    if !filter.matches(&message) {
        return;
    }
    let message = truncate_chars(&refact_browser::mask_text(&message), MAX_TEXT_CHARS);
    let url = url.as_deref().map(masked_url);
    let place = match (&url, line) {
        (Some(url), Some(line)) => format!(" ({url}:{line})"),
        (Some(url), None) => format!(" ({url})"),
        _ => String::new(),
    };
    let summary = format!("{message}{place}");
    let fingerprint = format!(
        "exception|{}|{}:{}:{}|{}",
        name.as_deref().unwrap_or_default(),
        url.as_deref().map(url_identity).unwrap_or_default(),
        line.unwrap_or(0),
        column.unwrap_or(0),
        truncate_chars(&message, 200)
    );
    let stack = stack
        .iter()
        .map(|frame| truncate_chars(&refact_browser::mask_text(frame), 300))
        .collect::<Vec<_>>();
    let data = json!({
        "message": message,
        "name": name,
        "url": url,
        "line": line,
        "column": column,
        "stack": stack,
        "tab_id": tab_id,
    });
    out.push(observation(kind, summary, data, fingerprint));
}

struct SocketFilter<'a> {
    url: Option<&'a UrlMatcher>,
    sent: Option<bool>,
    text: &'a TextFilter,
}

fn websocket_event(
    kind: &str,
    tab_id: &str,
    filter: &SocketFilter,
    sockets: &mut HashMap<String, String>,
    event: SourceEvent,
    out: &mut Vec<Value>,
) {
    match event {
        SourceEvent::SocketCreated {
            id,
            url,
        } => {
            if sockets.len() >= MAX_TRACKED {
                sockets.clear();
            }
            sockets.insert(id, url);
        }
        SourceEvent::SocketClosed {
            id,
        } => {
            sockets.remove(&id);
        }
        SourceEvent::SocketFrame {
            id,
            sent,
            opcode,
            payload,
        } => {
            let url = sockets.get(&id).cloned().unwrap_or_default();
            if filter.sent.is_some_and(|wanted| wanted != sent)
                || filter.url.is_some_and(|matcher| !matcher.is_match(&url))
                || !filter.text.matches(&payload)
            {
                return;
            }
            let direction = if sent { "sent" } else { "received" };
            let url = masked_url(&url);
            let payload = truncate_chars(&refact_browser::mask_text(&payload), MAX_PAYLOAD_CHARS);
            let summary = format!(
                "websocket {direction} {url}: {}",
                truncate_chars(&payload, 120)
            );
            let fingerprint = format!(
                "websocket|{direction}|{}|{}",
                url_identity(&url),
                truncate_chars(&payload, 200)
            );
            let data = json!({
                "url": url,
                "direction": direction,
                "payload": payload,
                "opcode": opcode,
                "request_id": id,
                "tab_id": tab_id,
            });
            out.push(observation(kind, summary, data, fingerprint));
        }
        _ => {}
    }
}

fn dialog_event(
    kind: &str,
    tab_id: &str,
    wanted: Option<&str>,
    filter: &TextFilter,
    event: SourceEvent,
    out: &mut Vec<Value>,
) {
    let SourceEvent::Dialog {
        kind: dialog,
        message,
        default_value,
        url,
    } = event
    else {
        return;
    };
    if wanted.is_some_and(|wanted| wanted != dialog) || !filter.matches(&message) {
        return;
    }
    let message = truncate_chars(&refact_browser::mask_text(&message), MAX_TEXT_CHARS);
    let summary = format!("{dialog} dialog: {message}");
    let fingerprint = format!("dialog|{dialog}|{}", truncate_chars(&message, 200));
    let data = json!({
        "type": dialog,
        "message": message,
        "default_value": refact_browser::mask_text(&default_value),
        "url": masked_url(&url),
        "tab_id": tab_id,
    });
    out.push(observation(kind, summary, data, fingerprint));
}

struct DownloadContext<'a> {
    kind: &'a str,
    tab_id: &'a str,
    states: DownloadStates,
    url: Option<&'a UrlMatcher>,
    downloads_dir: &'a std::path::Path,
    agent_download: &'a (dyn Fn() -> bool + Send + Sync),
}

fn download_event(
    context: &DownloadContext,
    downloads: &mut HashMap<String, DownloadTrack>,
    event: SourceEvent,
    out: &mut Vec<Value>,
) {
    let (guid, state, received, total) = match event {
        SourceEvent::DownloadBegin {
            guid,
            url,
            suggested_filename,
        } => {
            if downloads.len() >= MAX_TRACKED {
                downloads.clear();
            }
            let track = DownloadTrack {
                url,
                suggested_filename,
                agent: (context.agent_download)(),
            };
            downloads.insert(guid.clone(), track);
            if !context.states.started {
                return;
            }
            (guid, "started".to_string(), 0, 0)
        }
        SourceEvent::DownloadProgress {
            guid,
            state,
            received,
            total,
        } => {
            let state = match state.as_str() {
                "completed" if context.states.completed => "completed",
                "canceled" if context.states.canceled => "canceled",
                "completed" | "canceled" => {
                    downloads.remove(&guid);
                    return;
                }
                _ => return,
            };
            (guid, state.to_string(), received, total)
        }
        _ => return,
    };
    let terminal = state != "started";
    let track = if terminal {
        downloads.remove(&guid)
    } else {
        downloads.get(&guid).map(|track| DownloadTrack {
            url: track.url.clone(),
            suggested_filename: track.suggested_filename.clone(),
            agent: track.agent,
        })
    };
    // A download that began before this observer is attributed now; a user's is never reported.
    let track = track.unwrap_or_else(|| DownloadTrack {
        url: String::new(),
        suggested_filename: String::new(),
        agent: (context.agent_download)(),
    });
    if !track.agent
        || context
            .url
            .is_some_and(|matcher| !matcher.is_match(&track.url))
    {
        return;
    }
    let local_path = (state == "completed")
        .then(|| context.downloads_dir.join(&guid))
        .filter(|path| path.is_file())
        .map(|path| path.to_string_lossy().into_owned());
    let url = masked_url(&track.url);
    let filename = refact_browser::mask_text(&track.suggested_filename);
    let summary = format!(
        "download {state}: {}",
        if filename.is_empty() { &url } else { &filename }
    );
    let fingerprint = format!("download|{state}|{}", url_identity(&url));
    let data = json!({
        "guid": guid,
        "url": url,
        "suggested_filename": filename,
        "local_path": local_path,
        "state": state,
        "received_bytes": received,
        "total_bytes": total,
        "tab_id": context.tab_id,
    });
    out.push(observation(context.kind, summary, data, fingerprint));
}

// ---------------------------------------------------------------------------------------------
// Observers

#[derive(Default)]
struct Shared {
    stop: AtomicBool,
    document_ended: AtomicBool,
    access_lost: AtomicBool,
    dropped: AtomicU64,
    suppressed: AtomicU64,
    /// Sampling intervals whose page state could not be read.
    gaps: AtomicU64,
    gap_reason: Mutex<Option<String>>,
    /// Main-frame cross-document commits seen on the bound tab.
    documents: AtomicU64,
    wake: Notify,
    close_reason: Mutex<Option<String>>,
    taps: Mutex<Vec<TabEventTap>>,
}

impl Shared {
    fn replace_taps(&self, taps: Vec<TabEventTap>) {
        let previous = std::mem::replace(
            &mut *self.taps.lock().unwrap_or_else(|error| error.into_inner()),
            taps,
        );
        // Detach outside the lock; a tap's drop waits for the tab's event thread.
        drop(previous);
    }

    /// Ends the observer: no further emits, listeners detached, the driver woken to exit.
    fn close(&self, reason: Option<String>) {
        if let Some(reason) = reason {
            let mut slot = self
                .close_reason
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if slot.is_none() {
                *slot = Some(reason);
            }
        }
        self.stop.store(true, Ordering::Release);
        self.replace_taps(Vec::new());
        self.wake.notify_one();
    }

    fn record_gap(&self, reason: String) {
        self.gaps.fetch_add(1, Ordering::Relaxed);
        *self
            .gap_reason
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(reason);
    }
}

/// Where listeners and the driver put observations. Never waits: a full queue drops the
/// observation and counts it; from a user's takeover of the tab until the source ends,
/// observations are withheld and counted.
struct Sink {
    tx: mpsc::Sender<Value>,
    shared: Arc<Shared>,
}

impl Sink {
    fn is_stopped(&self) -> bool {
        self.shared.stop.load(Ordering::Acquire)
            || self.shared.document_ended.load(Ordering::Acquire)
    }

    fn emit(&self, observation: Value) {
        if self.is_stopped() {
            return;
        }
        if self.shared.access_lost.load(Ordering::Acquire) {
            self.shared.suppressed.fetch_add(1, Ordering::Relaxed);
            return;
        }
        match self.tx.try_send(observation) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                self.shared.dropped.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Closed(_)) => {
                self.shared.stop.store(true, Ordering::Release);
                self.shared.wake.notify_one();
            }
        }
    }

    fn end_document(&self) {
        self.shared.document_ended.store(true, Ordering::Release);
        self.shared.wake.notify_one();
    }
}

/// An armed browser source. Its listeners were attached before [`observe`] returned; dropping
/// it detaches them and stops sampling. `recv` yields `None` once the source has ended and every
/// buffered observation was read; [`Observer::close_reason`] then says why.
pub struct Observer {
    rx: mpsc::Receiver<Value>,
    shared: Arc<Shared>,
    target: Value,
    kind: String,
    /// The supervising task; aborted with the observer, never left running on its own.
    driver: Option<tokio::task::JoinHandle<()>>,
}

impl Observer {
    pub async fn recv(&mut self) -> Option<Value> {
        self.rx.recv().await
    }

    /// Why the source ended (tab closed, the user took the tab over, runtime closed or
    /// replaced, navigation under `follow=document`, a persistently unreadable page, engine
    /// shutdown); `None` while it runs or after a plain drop.
    pub fn close_reason(&self) -> Option<String> {
        self.shared
            .close_reason
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Observations dropped at the source because the consumer lagged behind.
    pub fn dropped(&self) -> u64 {
        self.shared.dropped.load(Ordering::Relaxed)
    }

    /// Observations withheld between a user's takeover of the tab and the end it causes.
    pub fn suppressed(&self) -> u64 {
        self.shared.suppressed.load(Ordering::Relaxed)
    }

    /// DOM sampling intervals whose page state could not be read (navigation in progress,
    /// an unresponsive page); [`Observer::gap_reason`] holds the latest cause. Unreadable for
    /// longer than a short limit ends the source with that cause as its close reason.
    pub fn gaps(&self) -> u64 {
        self.shared.gaps.load(Ordering::Relaxed)
    }

    pub fn gap_reason(&self) -> Option<String> {
        self.shared
            .gap_reason
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// `{runtime_id, tab_id, session}` of the bound tab at registration.
    pub fn target(&self) -> &Value {
        &self.target
    }

    pub fn kind(&self) -> &str {
        &self.kind
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        self.shared.close(None);
        if let Some(driver) = self.driver.take() {
            driver.abort();
        }
    }
}

fn attach_listener(
    target: &BrowserTarget,
    kind: &str,
    matcher: Option<&EventMatcher>,
    sink: &Arc<Sink>,
    follow: Follow,
) -> Result<TabEventTap, String> {
    let handler = Mutex::new(EventHandler::new(kind, matcher.cloned(), target));
    let sink = sink.clone();
    TabEventTap::attach(&target.tab, move |event| {
        if sink.is_stopped() {
            return;
        }
        let Some(event) = source_event(event) else {
            return;
        };
        let handled = match handler.lock() {
            Ok(mut handler) => handler.handle(event),
            Err(_) => return,
        };
        for observation in handled.observations {
            sink.emit(observation);
        }
        if handled.navigated {
            sink.shared.documents.fetch_add(1, Ordering::AcqRel);
            if follow == Follow::Document {
                sink.end_document();
            }
        }
        if handled.window_opened {
            sink.shared.wake.notify_one();
        }
    })
}

const POPUP_URL_GRACE: Duration = Duration::from_secs(10);
/// A DOM source whose page stays unreadable this long ends with the cause.
const SAMPLE_FAILURE_LIMIT: Duration = Duration::from_secs(10);

enum Job {
    Listen {
        matcher: EventMatcher,
    },
    Dom {
        spec: DomSpec,
        state: DomState,
        initial: bool,
        next_at: Instant,
        /// The document count the state's baseline belongs to.
        document: u64,
        failing_since: Option<Instant>,
    },
    Popup {
        url: Option<UrlMatcher>,
        known: HashSet<String>,
        /// Popups of this tab whose URL does not match yet, re-read for a short while.
        pending: Vec<(String, Arc<Tab>, Instant)>,
    },
    Closed,
}

/// Supervises one observer: ends it on tab or runtime loss, reconnects, shutdown, navigation
/// under `follow=document` or a dropped consumer; samples DOM state; watches for popups.
struct Driver {
    kind: String,
    target: BrowserTarget,
    follow: Follow,
    shutdown: Arc<AtomicBool>,
    sink: Arc<Sink>,
    job: Job,
    /// Set when the source must end with this cause (persistently unreadable page).
    fatal: Option<String>,
    /// `follow=active`: since when the bound tab is gone while the runtime stayed too busy to
    /// read its active tab.
    busy_since: Option<Instant>,
}

/// What a `follow=active` look at the runtime's active tab did.
#[derive(Debug, PartialEq)]
enum Retarget {
    /// Bound to the active tab, after its access checks and setup.
    Moved,
    /// Kept the bound tab: it is still the active tab, or the active tab may not be used.
    Stayed,
    /// The runtime was in a call; nothing was read.
    Busy,
}

/// Whether the user took a tab over, by the runtime's tab record or by the browser shell's
/// state: `bind_tab` refuses a tab on either, and `follow=active` never moves to it.
fn user_only(record: Option<&AgentAccess>, shell: Option<&AgentAccess>) -> bool {
    record == Some(&AgentAccess::UserOnly) || shell == Some(&AgentAccess::UserOnly)
}

/// The runtime's active tab as `follow=active` sees it, read under the runtime lock.
#[derive(Debug, Default)]
struct ActiveTab {
    tab_id: Option<String>,
    /// Open in the runtime.
    open: bool,
    taken_over: bool,
    /// Given the runtime's capture setup (a fresh popup is not yet).
    adopted: bool,
}

impl ActiveTab {
    fn read(rt: &BrowserRuntime) -> Self {
        let Some(tab_id) = rt.active_tab_target_id().map(str::to_string) else {
            return Self::default();
        };
        let shell = rt
            .ownership
            .shell_events()
            .and_then(|events| events.tab(&tab_id));
        let record = rt.tab_meta.get(&tab_id).map(|meta| &meta.agent_access);
        Self {
            open: rt.find_tab(&tab_id).is_some(),
            taken_over: user_only(record, shell.as_ref().map(|tab| &tab.agent_access)),
            adopted: rt.adopted_tab_target_ids.contains(&tab_id),
            tab_id: Some(tab_id),
        }
    }

    /// Where `follow=active` goes from its bound tab (`bound_live`: still open in this
    /// connection): `Some((tab_id, adopt))` moves there, after the runtime's ordinary setup when
    /// `adopt`; `None` stays. A tab the user took over is never bound, so nothing listens to or
    /// samples it, however the bound tab stopped being the active one.
    fn next(&self, bound: &str, bound_live: bool) -> Option<(String, bool)> {
        let tab_id = self.tab_id.as_deref()?;
        if (tab_id == bound && bound_live) || !self.open || self.taken_over {
            return None;
        }
        Some((tab_id.to_string(), !self.adopted))
    }
}

impl Job {
    /// After a `follow=active` move to another tab nothing observed on the previous one carries
    /// over: a DOM source reads its new baseline at once under the fresh `document` count (so a
    /// return to an earlier tab is a new baseline too, never compared with a reading from before
    /// the switch) and its failures start over; pending popups were the other tab's.
    fn rebind(&mut self, fresh_document: u64, now: Instant) {
        match self {
            Job::Dom {
                state,
                next_at,
                document,
                failing_since,
                ..
            } => {
                state.last = None;
                state.rows = None;
                *document = fresh_document;
                *failing_since = None;
                *next_at = now;
            }
            Job::Popup {
                pending, ..
            } => pending.clear(),
            Job::Listen {
                ..
            }
            | Job::Closed => {}
        }
    }
}

impl Driver {
    async fn run(mut self) {
        loop {
            if let Some(reason) = self.ended().await {
                self.sink.shared.close(reason);
                return;
            }
            let wait = self.step().await;
            tokio::select! {
                _ = self.sink.shared.wake.notified() => {}
                _ = tokio::time::sleep(wait) => {}
            }
        }
    }

    /// `Some(reason)` when the observer must end now; `Some(None)` when its consumer left.
    async fn ended(&mut self) -> Option<Option<String>> {
        if self.sink.shared.stop.load(Ordering::Acquire) || self.sink.tx.is_closed() {
            return Some(None);
        }
        if let Some(reason) = self.fatal.take() {
            return Some(Some(reason));
        }
        if self.shutdown.load(Ordering::Acquire) {
            return Some(Some("the engine is shutting down".to_string()));
        }
        if self.sink.shared.document_ended.load(Ordering::Acquire) {
            return Some(Some(DOCUMENT_ENDED.to_string()));
        }
        if !self.target.ownership.is_current_generation() {
            return Some(Some(format!(
                "browser runtime {} closed",
                self.target.runtime_id
            )));
        }
        if !self.target.ownership.is_connection_epoch(self.target.epoch) {
            return Some(Some(
                "the browser connection was replaced; tabs from before are gone".to_string(),
            ));
        }
        let mut alive = self.target.is_live();
        if !alive && self.follow == Follow::Active {
            match self.retarget().await {
                Retarget::Moved => alive = true,
                // The runtime is in a call (often the one that closed the tab): look again at
                // the next check, for as long as a capture would wait for the runtime.
                Retarget::Busy => {
                    let since = *self.busy_since.get_or_insert_with(Instant::now);
                    if since.elapsed() < LOCK_BUDGET {
                        return None;
                    }
                }
                Retarget::Stayed => {}
            }
        }
        if alive {
            self.busy_since = None;
            if self.refresh_access() {
                return Some(Some(format!(
                    "The user has taken over tab {}; the observation ended",
                    self.target.tab_id
                )));
            }
            return None;
        }
        if matches!(self.job, Job::Closed) {
            self.sink
                .emit(closed_observation(&self.kind, &self.target.tab_id));
        }
        Some(Some(format!("tab {} closed", self.target.tab_id)))
    }

    async fn step(&mut self) -> Duration {
        if self.follow == Follow::Active {
            self.retarget().await;
        }
        // Nothing is read from a tab the user took over, nor from a bound tab that is gone
        // (`follow=active` waiting for a busy runtime).
        let held = self.sink.shared.access_lost.load(Ordering::Acquire) || !self.target.is_live();
        match &mut self.job {
            Job::Listen {
                ..
            }
            | Job::Closed => SUPERVISE_INTERVAL,
            Job::Popup {
                url,
                known,
                pending,
            } => {
                let watch = PopupWatch {
                    kind: &self.kind,
                    target: &self.target,
                    sink: &self.sink,
                    url: url.as_ref(),
                };
                watch.poll(known, pending).await;
                SUPERVISE_INTERVAL
            }
            Job::Dom {
                spec,
                state,
                initial,
                next_at,
                document,
                failing_since,
            } => {
                let documents = self.sink.shared.documents.load(Ordering::Acquire);
                if documents != *document {
                    // A new document starts from its own baseline.
                    *document = documents;
                    state.last = None;
                    state.rows = None;
                }
                let now = Instant::now();
                if now >= *next_at {
                    *next_at = now + spec.poll;
                    if !held {
                        let read =
                            sample_dom(&self.target, &self.sink, spec, state, *initial, *document)
                                .await;
                        match read {
                            Ok(()) => *failing_since = None,
                            Err(error) => {
                                let since = *failing_since.get_or_insert(now);
                                if since.elapsed() >= SAMPLE_FAILURE_LIMIT {
                                    self.fatal = Some(format!(
                                        "the page could not be read for {}s: {error}",
                                        SAMPLE_FAILURE_LIMIT.as_secs()
                                    ));
                                } else {
                                    self.sink.shared.record_gap(error);
                                }
                            }
                        }
                    }
                }
                next_at
                    .saturating_duration_since(Instant::now())
                    .min(SUPERVISE_INTERVAL)
            }
        }
    }

    /// Whether the user has taken the tab over (as `chrome` refuses it). Observations are
    /// withheld from that moment; the caller ends the source.
    fn refresh_access(&self) -> bool {
        let tab_id = &self.target.tab_id;
        let shell = self
            .target
            .ownership
            .shell_events()
            .and_then(|events| events.tab(tab_id))
            .map(|tab| tab.agent_access == AgentAccess::UserOnly);
        let meta = self.target.runtime.try_lock().ok().map(|rt| {
            rt.tab_meta
                .get(tab_id)
                .is_some_and(|meta| meta.agent_access == AgentAccess::UserOnly)
        });
        let lost = match (shell, meta) {
            (None, None) => self.sink.shared.access_lost.load(Ordering::Acquire),
            (shell, meta) => shell.unwrap_or(false) || meta.unwrap_or(false),
        };
        self.sink.shared.access_lost.store(lost, Ordering::Release);
        lost
    }

    /// `follow=active`: rebinds to the runtime's active tab when it changed, checked as `bind_tab`
    /// checks a tab and before anything listens to or samples it: a tab the user took over (by
    /// its record or by the shell's state) is never bound, and a tab never set up (a fresh popup)
    /// first gets the runtime's ordinary setup off the async thread and is checked again after
    /// it. Never waits for a busy runtime.
    async fn retarget(&mut self) -> Retarget {
        let Ok(rt) = self.target.runtime.clone().try_lock_owned() else {
            return Retarget::Busy;
        };
        let bound_live = self.target.is_live();
        let Some((tab_id, adopt)) = ActiveTab::read(&rt).next(&self.target.tab_id, bound_live)
        else {
            return Retarget::Stayed;
        };
        let rt = if adopt {
            let shutdown = self.shutdown.clone();
            let targets = BTreeSet::from([tab_id.clone()]);
            let adopted = tokio::task::spawn_blocking(move || {
                let mut rt = rt;
                let deadline = Instant::now() + CDP_BUDGET;
                refact_browser::adopt_selected_tabs(&mut rt, &targets, deadline, &shutdown);
                rt
            })
            .await;
            let Ok(rt) = adopted else {
                return Retarget::Stayed;
            };
            // The setup sent CDP commands: the tab may have closed, stopped being the active
            // one or been taken over meanwhile.
            let again = ActiveTab::read(&rt).next(&self.target.tab_id, bound_live);
            if again.map(|(next, _)| next).as_deref() != Some(tab_id.as_str()) {
                return Retarget::Stayed;
            }
            rt
        } else {
            rt
        };
        if !rt.ownership.is_connection_epoch(self.target.epoch) {
            return Retarget::Stayed;
        }
        let Some(tab) = rt.find_tab(&tab_id) else {
            return Retarget::Stayed;
        };
        drop(rt);
        let rebound = BrowserTarget {
            tab_id,
            tab,
            ..self.target.clone()
        };
        let matcher = match &self.job {
            Job::Listen {
                matcher,
            } => Some(matcher),
            _ => None,
        };
        let needs_listener = matcher.is_some()
            || matches!(self.job, Job::Popup { .. } | Job::Dom { .. })
            || self.follow == Follow::Document;
        if needs_listener {
            match attach_listener(&rebound, &self.kind, matcher, &self.sink, self.follow) {
                Ok(tap) => self.sink.shared.replace_taps(vec![tap]),
                Err(_) => return Retarget::Stayed,
            }
        }
        // The previous tab's takeover state is not this tab's (checked just above), and a DOM
        // source starts over under a new sample key (it names the tab and the document count).
        self.sink.shared.access_lost.store(false, Ordering::Release);
        let document = self.sink.shared.documents.fetch_add(1, Ordering::AcqRel) + 1;
        self.job.rebind(document, Instant::now());
        self.target = rebound;
        Retarget::Moved
    }
}

struct PopupWatch<'a> {
    kind: &'a str,
    target: &'a BrowserTarget,
    sink: &'a Sink,
    url: Option<&'a UrlMatcher>,
}

impl PopupWatch<'_> {
    /// Reports tabs whose opener is the bound tab. New targets are asked for their opener once;
    /// a popup whose URL does not match yet is re-read (no CDP) for a short grace period.
    async fn poll(
        &self,
        known: &mut HashSet<String>,
        pending: &mut Vec<(String, Arc<Tab>, Instant)>,
    ) {
        let live = self.target.ownership.live_tabs();
        let live_ids = live
            .iter()
            .map(|tab| tab.get_target_id().to_string())
            .collect::<HashSet<_>>();
        let now = Instant::now();
        pending.retain(|(tab_id, _, since)| {
            live_ids.contains(tab_id) && now.duration_since(*since) < POPUP_URL_GRACE
        });
        let mut matured = Vec::new();
        pending.retain(|(tab_id, tab, _)| {
            let url = tab.get_url();
            let matches = self.url.is_none_or(|matcher| matcher.is_match(&url));
            if matches {
                matured.push((tab_id.clone(), url));
            }
            !matches
        });
        for (tab_id, url) in matured {
            self.sink.emit(popup_observation(
                self.kind,
                &tab_id,
                &url,
                &self.target.tab_id,
            ));
        }
        known.retain(|tab_id| live_ids.contains(tab_id));
        for tab in live {
            let tab_id = tab.get_target_id().to_string();
            if !known.insert(tab_id.clone()) {
                continue;
            }
            let probe = tab.clone();
            let opener = tokio::task::spawn_blocking(move || {
                let _deadline = CommandDeadlineGuard::local(Instant::now() + CDP_BUDGET);
                probe.get_target_info().ok().and_then(|info| info.opener_id)
            })
            .await
            .ok()
            .flatten();
            if opener.as_deref() != Some(self.target.tab_id.as_str()) {
                continue;
            }
            let url = tab.get_url();
            if self.url.is_none_or(|matcher| matcher.is_match(&url)) {
                self.sink.emit(popup_observation(
                    self.kind,
                    &tab_id,
                    &url,
                    &self.target.tab_id,
                ));
            } else {
                pending.push((tab_id, tab, Instant::now()));
            }
        }
    }
}

fn popup_observation(kind: &str, tab_id: &str, url: &str, opener: &str) -> Value {
    let url = masked_url(url);
    let data = json!({"tab_id": tab_id, "url": url, "opener_tab_id": opener});
    let summary = format!("popup opened: {url}");
    let fingerprint = format!("popup|{}", url_identity(&url));
    observation(kind, summary, data, fingerprint)
}

fn closed_observation(kind: &str, tab_id: &str) -> Value {
    observation(
        kind,
        format!("tab {tab_id} closed"),
        json!({"tab_id": tab_id}),
        format!("closed|{tab_id}"),
    )
}

async fn evaluate(target: &BrowserTarget, expression: &str) -> Result<Value, String> {
    let world = target.world.clone();
    let tab = target.tab.clone();
    let expression = expression.to_string();
    tokio::task::spawn_blocking(move || {
        let _deadline = CommandDeadlineGuard::local(Instant::now() + CDP_BUDGET);
        world.eval_in_utility(&tab, &expression)
    })
    .await
    .map_err(|error| format!("browser sampling failed: {error}"))?
}

/// One DOM reading into `state`, sending what changed. `Err` when the page could not be read
/// or the locator failed: registration reports it, the driver records a gap.
async fn sample_dom(
    target: &BrowserTarget,
    sink: &Sink,
    spec: &DomSpec,
    state: &mut DomState,
    initial: bool,
    document: u64,
) -> Result<(), String> {
    let raw = evaluate(target, &spec.expression).await?;
    let observation = match &spec.source {
        DomSource::Rows {
            ..
        } => state.rows(spec, &raw, initial, &target.tab_id)?,
        _ => {
            let reading = DomReading::parse(&raw)?
                .ok_or_else(|| "the page returned no reading".to_string())?;
            state.sample(spec, &reading, &target.tab_id, document)
        }
    };
    if let Some(observation) = observation {
        sink.emit(observation);
    }
    Ok(())
}

/// Arms one browser source descriptor for `chat_id` and returns its [`Observer`]. Every
/// listener is attached, and a DOM source's baseline read, before this returns, so an event
/// caused by the caller's next action is observed. See the module docs for the protocol.
pub async fn observe(app: &AppState, chat_id: &str, spec: &Value) -> Result<Observer, String> {
    let spec = SourceSpec::parse(spec)?;
    let target = resolve(app, chat_id, &spec.target, spec.tab_pick()).await?;
    let (tx, rx) = mpsc::channel(OBSERVER_BUFFER);
    let shared = Arc::new(Shared::default());
    let sink = Arc::new(Sink {
        tx,
        shared: shared.clone(),
    });
    let watch = |sink: &Arc<Sink>| attach_listener(&target, &spec.kind, None, sink, spec.follow);
    let job = match spec.source {
        Source::Events(matcher) => {
            let tap = attach_listener(&target, &spec.kind, Some(&matcher), &sink, spec.follow)?;
            shared.replace_taps(vec![tap]);
            Job::Listen {
                matcher,
            }
        }
        Source::Dom(dom) => {
            // The baseline read comes first, so an unreadable page or a failing locator is
            // refused with nothing left attached. The listener then counts documents (and ends
            // a `follow=document` source at the next one).
            let mut state = DomState::default();
            sample_dom(&target, &sink, &dom, &mut state, spec.initial, 0)
                .await
                .map_err(|error| {
                    format!(
                        "browser `{}` could not read its baseline: {error}",
                        spec.kind
                    )
                })?;
            shared.replace_taps(vec![watch(&sink)?]);
            Job::Dom {
                next_at: Instant::now() + dom.poll,
                spec: dom,
                state,
                initial: spec.initial,
                document: 0,
                failing_since: None,
            }
        }
        Source::Popup {
            url,
        } => {
            let known = target
                .ownership
                .live_tabs()
                .iter()
                .map(|tab| tab.get_target_id().to_string())
                .collect();
            shared.replace_taps(vec![watch(&sink)?]);
            Job::Popup {
                url,
                known,
                pending: Vec::new(),
            }
        }
        Source::Closed => {
            if spec.follow == Follow::Document {
                shared.replace_taps(vec![watch(&sink)?]);
            }
            Job::Closed
        }
    };
    let mut observer = Observer {
        rx,
        shared,
        target: target.describe(),
        kind: spec.kind.clone(),
        driver: None,
    };
    let driver = Driver {
        kind: spec.kind,
        target,
        follow: spec.follow,
        shutdown: app.runtime.shutdown_flag.clone(),
        sink,
        job,
        fatal: None,
        busy_since: None,
    };
    observer.driver = Some(tokio::spawn(driver.run()));
    Ok(observer)
}

// ---------------------------------------------------------------------------------------------
// Captures

struct CaptureSpec {
    target: TargetSpec,
    /// `follow=active`: each capture takes the runtime's active (agent-accessible) tab.
    active: bool,
    /// `follow=document`: each capture must still show the document in `target._document`.
    document: bool,
    width: Option<u32>,
    image_type: BrowserScreenshotType,
    quality: Option<u8>,
}

impl CaptureSpec {
    /// Reads the target and `width`, `format`, `quality`; a media descriptor's other options
    /// (`every`, `fps`, ...) belong to the media source and are left alone.
    fn parse(spec: &Value) -> Result<Self, String> {
        let map = spec
            .as_object()
            .ok_or("a browser capture descriptor must be an object")?;
        match map.get("domain") {
            None | Some(Value::Null) => {}
            Some(Value::String(domain)) if domain == "browser" => {}
            Some(other) => return Err(format!("not a browser capture descriptor: domain {other}")),
        }
        let target = TargetSpec::parse(map.get("target"))?;
        let follow = Follow::parse(map.get("follow"))?;
        if let Some(locator) = &target.locator {
            if matches!(locator.strategy, LocatorStrategy::Ref { .. }) || !locator.frames.is_empty()
            {
                return Err(
                    "browser captures need a role, text, label, test id or CSS locator without refs or frames"
                        .to_string(),
                );
            }
        }
        let empty = Map::new();
        let options = match map.get("options") {
            None | Some(Value::Null) => &empty,
            Some(Value::Object(options)) => options,
            Some(_) => return Err("browser capture `options` must be an object".to_string()),
        };
        let opts = Opts {
            kind: "capture",
            map: options,
        };
        let width = match opts.get("width") {
            None => None,
            Some(value) => Some(
                value
                    .as_u64()
                    .filter(|width| (1..=MAX_CAPTURE_WIDTH).contains(width))
                    .ok_or_else(|| {
                        opts.bad(
                            "width",
                            &format!("an integer from 1 to {MAX_CAPTURE_WIDTH}"),
                        )
                    })? as u32,
            ),
        };
        let image_type = match opts.string("format")?.as_deref() {
            None | Some("png") => BrowserScreenshotType::Png,
            Some("jpeg") | Some("jpg") => BrowserScreenshotType::Jpeg,
            Some("webp") => BrowserScreenshotType::Webp,
            Some(_) => return Err(opts.bad("format", "png, jpeg or webp")),
        };
        let quality = match opts.get("quality") {
            None => None,
            Some(value) => Some(
                value
                    .as_u64()
                    .filter(|quality| (1..=100).contains(quality))
                    .ok_or_else(|| opts.bad("quality", "an integer from 1 to 100"))?
                    as u8,
            ),
        };
        if quality.is_some() && image_type == BrowserScreenshotType::Png {
            return Err(opts.bad("quality", "used with jpeg or webp only"));
        }
        Ok(Self {
            target,
            active: follow == Follow::Active,
            document: follow == Follow::Document,
            width,
            image_type,
            quality,
        })
    }

    fn tab_pick(&self) -> TabPick {
        tab_pick(&self.target, self.active)
    }
}

const GEOMETRY_SCRIPT: &str = r#"(() => {
  const dpr = Number(globalThis.devicePixelRatio) || 1;
  const locator = __LOCATOR__;
  if (locator === null) return { dpr };
  const injected = globalThis["__refact_injected__"];
  if (!injected) throw new Error("RefactInjected is not installed");
  const elements = injected.resolveAll(locator);
  if (elements.length !== 1) return { dpr, count: elements.length };
  const rect = elements[0].getBoundingClientRect();
  return { dpr, count: 1, x: rect.left + globalThis.scrollX, y: rect.top + globalThis.scrollY, width: rect.width, height: rect.height };
})()"#;

/// One still of the target tab, or of the box of its `target.locator` (which must match exactly
/// one element), as `{m_type, m_content (base64), width, height, crop, url, captured_at_ms,
/// runtime_id, tab_id, session}`. `options.width` scales the image to that many pixels wide;
/// `format` (png, jpeg, webp) and `quality` pick the encoding; `follow: "active"` captures the
/// runtime's active tab at each call. A tab the user took over is refused, and a `target._epoch`
/// from registration must still be the connection's epoch. Under `follow: "document"` the
/// descriptor must come from [`bind_media_target`], and a frame of any other document than its
/// `target._document` fails with [`DOCUMENT_ENDED`]. It reuses the tab's existing connection and
/// screenshot geometry: no screencast, no second capture path.
pub async fn capture(app: &AppState, chat_id: &str, spec: &Value) -> Result<Value, String> {
    let request = CaptureSpec::parse(spec)?;
    bound_document(&request)?;
    let target = resolve(app, chat_id, &request.target, request.tab_pick()).await?;
    let locator_json = request
        .target
        .locator
        .as_ref()
        .map(|locator| locator_value(locator).map(|value| value.to_string()))
        .transpose()?;
    tokio::task::spawn_blocking(move || {
        capture_blocking(&target, locator_json.as_deref(), &request)
    })
    .await
    .map_err(|error| format!("browser capture failed: {error}"))?
}

/// Binds a browser media descriptor to the tab it resolves to now, for a media source to pass to
/// [`capture`] at every frame: returns it with `target.runtime_id`, `tab_id` and `_epoch` pinned
/// and, under `follow: "document"`, `target._document` (the main frame's current document).
/// Captures of the result fail with [`DOCUMENT_ENDED`] once the page committed another document;
/// re-binding a descriptor that already carries `_document` keeps that document and fails the
/// same way after a navigation. Nothing is opened, claimed or leased.
pub async fn bind_media_target(
    app: &AppState,
    chat_id: &str,
    mut spec: Value,
) -> Result<Value, String> {
    // Only the target and `follow`: the media source validates its own options, and `capture`
    // the still options it is later given.
    let map = spec
        .as_object()
        .ok_or("a browser media descriptor must be an object")?;
    let wanted = TargetSpec::parse(map.get("target"))?;
    let follow = Follow::parse(map.get("follow"))?;
    let target = resolve(
        app,
        chat_id,
        &wanted,
        tab_pick(&wanted, follow == Follow::Active),
    )
    .await?;
    let document = if follow == Follow::Document {
        let tab = target.tab.clone();
        let current = tokio::task::spawn_blocking(move || {
            let _deadline = CommandDeadlineGuard::local(Instant::now() + CDP_BUDGET);
            main_document(&tab)
        })
        .await
        .map_err(|error| format!("browser document binding failed: {error}"))??;
        if let Some(expected) = &wanted.expected_document {
            check_document(expected, &current)?;
        }
        Some(current)
    } else {
        None
    };
    pin_media_target(
        &mut spec,
        &target.runtime_id,
        &target.tab_id,
        target.epoch,
        document,
    );
    Ok(spec)
}

fn pin_media_target(
    spec: &mut Value,
    runtime_id: &str,
    tab_id: &str,
    epoch: u64,
    document: Option<String>,
) {
    let target = &mut spec["target"];
    target["runtime_id"] = json!(runtime_id);
    target["tab_id"] = json!(tab_id);
    target["_epoch"] = json!(epoch);
    if let Some(document) = document {
        target["_document"] = json!(document);
    }
}

/// The document a `follow=document` capture must still show; `None` under other follows.
fn bound_document(request: &CaptureSpec) -> Result<Option<&str>, String> {
    if !request.document {
        return Ok(None);
    }
    match request.target.expected_document.as_deref() {
        Some(document) => Ok(Some(document)),
        None => Err(
            "a follow=document capture needs `target._document`; bind the descriptor with bind_media_target first"
                .to_string(),
        ),
    }
}

/// The CDP loader id of the tab's committed main-frame document: a cross-document navigation
/// commits a new one, while history and fragment navigations within the document keep it.
fn main_document(tab: &Tab) -> Result<String, String> {
    tab.call_method(Page::GetFrameTree(None))
        .map(|tree| tree.frame_tree.frame.loader_id)
        .map_err(|error| format!("failed to read the page's document: {error}"))
}

fn check_document(expected: &str, current: &str) -> Result<(), String> {
    if expected == current {
        Ok(())
    } else {
        Err(DOCUMENT_ENDED.to_string())
    }
}

fn capture_blocking(
    target: &BrowserTarget,
    locator_json: Option<&str>,
    request: &CaptureSpec,
) -> Result<Value, String> {
    let deadline = Instant::now() + CAPTURE_BUDGET;
    let _deadline = CommandDeadlineGuard::local(deadline);
    if !target.is_live() {
        return Err(format!("tab {} is no longer open", target.tab_id));
    }
    let _visibility = target.ownership.acquire_visibility(
        target.epoch,
        &target.tab,
        refact_browser::visibility::LeaseKind::Operation,
        deadline,
    )?;
    let script = fill_template(
        GEOMETRY_SCRIPT,
        &[("__LOCATOR__", locator_json.unwrap_or("null"))],
    );
    let geometry = target.world.eval_in_utility(&target.tab, &script)?;
    let number = |key: &str| geometry.get(key).and_then(Value::as_f64).unwrap_or(0.0);
    let dpr = Some(number("dpr"))
        .filter(|dpr| dpr.is_finite() && *dpr > 0.0)
        .unwrap_or(1.0);
    let element = match locator_json {
        None => None,
        Some(_) => {
            match geometry.get("count").and_then(Value::as_u64).unwrap_or(0) {
                1 => {}
                0 => return Err("the capture locator matched no element".to_string()),
                count => {
                    return Err(format!(
                        "the capture locator matched {count} elements; narrow it to one"
                    ));
                }
            }
            let clip = BrowserScreenshotClip {
                x: number("x"),
                y: number("y"),
                width: number("width"),
                height: number("height"),
            };
            if !(clip.width > 0.0 && clip.height > 0.0) {
                return Err("the capture locator's element has an empty box".to_string());
            }
            Some(clip)
        }
    };
    let layout = target
        .tab
        .call_method(Page::GetLayoutMetrics(None))
        .map_err(|error| format!("failed to read the page layout: {error}"))?;
    let metrics = refact_browser::artifacts::ScreenshotMetrics {
        page_x: layout.visual_viewport.page_x,
        page_y: layout.visual_viewport.page_y,
        viewport_scale: layout.visual_viewport.scale.max(f64::EPSILON),
        device_scale_factor: dpr,
        viewport_width: layout.visual_viewport.client_width,
        viewport_height: layout.visual_viewport.client_height,
        content_width: layout.content_size.width,
        content_height: layout.content_size.height,
    };
    let options = BrowserScreenshotOptions {
        image_type: Some(request.image_type),
        quality: request.quality,
        scale: Some(BrowserScreenshotScale::Css),
        ..BrowserScreenshotOptions::default()
    };
    let refact_browser::artifacts::ScreenshotCapture {
        format,
        mime,
        quality,
        mut clip,
        capture_beyond_viewport,
        ..
    } = refact_browser::artifacts::screenshot_capture(&options, metrics, element)?;
    if let Some(width) = request.width {
        clip.scale = scaled_capture(f64::from(width), clip.width, dpr).unwrap_or(clip.scale);
    }
    let shot = target
        .tab
        .call_method(Page::CaptureScreenshot {
            format: Some(format),
            quality,
            clip: Some(clip),
            from_surface: Some(true),
            capture_beyond_viewport: Some(capture_beyond_viewport),
            optimize_for_speed: None,
        })
        .map_err(|error| format!("browser capture failed: {error}"))?;
    // Read after the screenshot, so a frame is never returned from a later document.
    if let Some(expected) = bound_document(request)? {
        check_document(expected, &main_document(&target.tab)?)?;
    }
    let bytes = base64::prelude::BASE64_STANDARD
        .decode(&shot.data)
        .map_err(|error| format!("browser capture returned invalid base64: {error}"))?;
    let (width, height) = image::ImageReader::new(Cursor::new(&bytes))
        .with_guessed_format()
        .map_err(|error| error.to_string())
        .and_then(|reader| reader.into_dimensions().map_err(|error| error.to_string()))
        .map_err(|error| format!("browser capture returned an unreadable image: {error}"))?;
    let crop = element
        .map(|clip| json!({"x": clip.x, "y": clip.y, "width": clip.width, "height": clip.height}));
    let mut result = json!({
        "m_type": mime,
        "m_content": shot.data,
        "width": width,
        "height": height,
        "device_scale_factor": dpr,
        "crop": crop,
        "url": masked_url(&target.tab.get_url()),
        "captured_at_ms": now_ms(),
    });
    if let (Some(result), Value::Object(identity)) = (result.as_object_mut(), target.describe()) {
        result.extend(identity);
    }
    Ok(result)
}

/// The page scale that renders `css_width` CSS pixels as `width` image pixels.
fn scaled_capture(width: f64, css_width: f64, device_scale_factor: f64) -> Option<f64> {
    let scale = width / (css_width * device_scale_factor);
    (scale.is_finite() && scale > 0.0).then_some(scale)
}

fn parse_source(
    kind: &str,
    options: &Map<String, Value>,
    locator: Option<&BrowserLocator>,
) -> Result<Source, String> {
    let opts = Opts {
        kind,
        map: options,
    };
    if MEDIA_KINDS.contains(&kind) {
        return Err(format!(
            "browser `{kind}` sources are produced by feeds media from capture(); observe() handles events and DOM state"
        ));
    }
    if DOM_KINDS.contains(&kind) {
        return parse_dom(kind, &opts, locator).map(Source::Dom);
    }
    if !EVENT_KINDS.contains(&kind) {
        return Err(format!(
            "unknown browser source kind `{kind}`; supported: {}, {}",
            EVENT_KINDS.join(", "),
            DOM_KINDS.join(", ")
        ));
    }
    if locator.is_some() {
        return Err(format!(
            "browser `{kind}` sources observe the whole page; target.locator applies to DOM and media sources"
        ));
    }
    let events = |matcher: EventMatcher| -> Result<Source, String> { Ok(Source::Events(matcher)) };
    match kind {
        "console" => {
            opts.allow(&["level", "contains", "regex"])?;
            let levels = opts
                .strings("level")?
                .map(|levels| {
                    levels
                        .iter()
                        .map(|level| normalize_level(kind, level))
                        .collect::<Result<HashSet<_>, _>>()
                })
                .transpose()?;
            events(EventMatcher::Console {
                levels,
                text: opts.text_filter()?,
            })
        }
        "exception" => {
            opts.allow(&["contains", "regex"])?;
            events(EventMatcher::Exception {
                text: opts.text_filter()?,
            })
        }
        "request" => {
            opts.allow(&["pattern", "method", "resource_type"])?;
            events(EventMatcher::Request(opts.net_filter(false)?))
        }
        "response" => {
            opts.allow(&["pattern", "method", "status", "resource_type", "phase"])?;
            let finished = match opts.string("phase")?.as_deref() {
                None | Some("headers") => false,
                Some("finished") => true,
                Some(_) => return Err(opts.bad("phase", "headers or finished")),
            };
            events(EventMatcher::Response {
                filter: opts.net_filter(true)?,
                finished,
            })
        }
        "request_failed" => {
            opts.allow(&["pattern", "method", "resource_type"])?;
            events(EventMatcher::RequestFailed(opts.net_filter(false)?))
        }
        "resource" => parse_resource(&opts).map(Source::Events),
        "websocket" => {
            opts.allow(&["pattern", "direction", "contains", "regex"])?;
            let sent = match opts.string("direction")?.as_deref() {
                None | Some("any") => None,
                Some("sent") => Some(true),
                Some("received") => Some(false),
                Some(_) => return Err(opts.bad("direction", "sent, received or any")),
            };
            events(EventMatcher::WebSocket {
                url: opts.url("pattern", false)?,
                sent,
                text: opts.text_filter()?,
            })
        }
        _ => parse_page_source(kind, &opts),
    }
}

fn parse_resource(opts: &Opts) -> Result<EventMatcher, String> {
    opts.allow(&["kind", "resource_type", "loaded", "pattern", "method"])?;
    let class = match (opts.string("kind")?, opts.strings("resource_type")?) {
        (Some(_), Some(_)) => {
            return Err(opts.bad(
                "kind",
                "given without resource_type (they are the same filter)",
            ));
        }
        (Some(kind), None) => Some(ResourceClass::parse(opts.kind, &kind)?),
        (None, Some(types)) if types.len() == 1 => {
            Some(ResourceClass::parse(opts.kind, &types[0])?)
        }
        (None, Some(_)) => return Err(opts.bad("resource_type", "a single type here")),
        (None, None) => None,
    };
    let filter = NetFilter {
        url: opts.url("pattern", false)?,
        method: opts
            .string("method")?
            .map(|method| method.trim().to_ascii_uppercase()),
        status: None,
        resource_types: None,
    };
    Ok(EventMatcher::Resource {
        filter,
        class,
        loaded: opts.boolean("loaded")?.unwrap_or(true),
    })
}

fn parse_page_source(kind: &str, opts: &Opts) -> Result<Source, String> {
    match kind {
        "navigation" => {
            opts.allow(&["pattern", "frame", "same_document"])?;
            let main_only = match opts.string("frame")?.as_deref() {
                None | Some("main") => true,
                Some("any") => false,
                Some(_) => return Err(opts.bad("frame", "main or any")),
            };
            Ok(Source::Events(EventMatcher::Navigation {
                url: opts.url("pattern", true)?,
                main_only,
                same_document: opts.boolean("same_document")?,
            }))
        }
        "dialog" => {
            opts.allow(&["type", "contains"])?;
            let dialog = opts.string("type")?;
            if let Some(dialog) = &dialog {
                if !["alert", "confirm", "prompt", "beforeunload"].contains(&dialog.as_str()) {
                    return Err(opts.bad("type", "alert, confirm, prompt or beforeunload"));
                }
            }
            Ok(Source::Events(EventMatcher::Dialog {
                kind: dialog,
                text: TextFilter {
                    contains: opts.string("contains")?,
                    regex: None,
                },
            }))
        }
        "download" => {
            opts.allow(&["state", "pattern"])?;
            let states = match opts.string("state")?.as_deref() {
                None | Some("completed") => DownloadStates {
                    started: false,
                    completed: true,
                    canceled: false,
                },
                Some("started") => DownloadStates {
                    started: true,
                    completed: false,
                    canceled: false,
                },
                Some("canceled") => DownloadStates {
                    started: false,
                    completed: false,
                    canceled: true,
                },
                Some("any") => DownloadStates {
                    started: true,
                    completed: true,
                    canceled: true,
                },
                Some(_) => return Err(opts.bad("state", "started, completed, canceled or any")),
            };
            Ok(Source::Events(EventMatcher::Download {
                states,
                url: opts.url("pattern", false)?,
            }))
        }
        "popup" => {
            opts.allow(&["pattern"])?;
            Ok(Source::Popup {
                url: opts.url("pattern", true)?,
            })
        }
        "closed" => {
            opts.allow(&[])?;
            Ok(Source::Closed)
        }
        other => Err(format!("unknown browser source kind `{other}`")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn descriptor(kind: &str, options: Value) -> Value {
        json!({"domain": "browser", "target": {"tab_id": "T1"}, "kind": kind, "options": options})
    }

    fn dom_descriptor(kind: &str, options: Value) -> Value {
        json!({
            "domain": "browser",
            "target": {"tab_id": "T1", "locator": {"by": "css", "value": "#status"}},
            "kind": kind,
            "options": options,
        })
    }

    fn parse_error(spec: Value) -> String {
        match SourceSpec::parse(&spec) {
            Ok(_) => panic!("{spec} must be refused"),
            Err(error) => error,
        }
    }

    fn matcher(kind: &str, options: Value) -> EventMatcher {
        match SourceSpec::parse(&descriptor(kind, options))
            .unwrap()
            .source
        {
            Source::Events(matcher) => matcher,
            _ => panic!("{kind} is not a listener source"),
        }
    }

    fn dom(kind: &str, options: Value) -> DomSpec {
        match SourceSpec::parse(&dom_descriptor(kind, options))
            .unwrap()
            .source
        {
            Source::Dom(spec) => spec,
            _ => panic!("{kind} is not a DOM source"),
        }
    }

    fn handler_with(
        kind: &str,
        matcher: Option<EventMatcher>,
        downloads_dir: PathBuf,
        agent: bool,
    ) -> EventHandler {
        EventHandler {
            kind: kind.to_string(),
            matcher,
            tab_id: "T1".to_string(),
            main_frame: "T1".to_string(),
            requests: RequestTable::default(),
            sockets: HashMap::new(),
            downloads: HashMap::new(),
            downloads_dir,
            agent_download: Box::new(move || agent),
        }
    }

    fn handler(kind: &str, options: Value) -> EventHandler {
        let matcher = Some(matcher(kind, options));
        handler_with(
            kind,
            matcher,
            PathBuf::from("/nonexistent/feeds-downloads"),
            true,
        )
    }

    fn feed(handler: &mut EventHandler, events: Vec<SourceEvent>) -> Vec<Value> {
        events
            .into_iter()
            .flat_map(|event| handler.handle(event).observations)
            .collect()
    }

    fn request(id: &str, method: &str, url: &str, resource_type: &str) -> SourceEvent {
        SourceEvent::Request {
            id: id.into(),
            url: url.into(),
            method: method.into(),
            resource_type: resource_type.into(),
            frame_id: Some("T1".into()),
            redirect: None,
        }
    }

    fn response(id: &str, url: &str, status: u16, mime: &str, resource_type: &str) -> SourceEvent {
        SourceEvent::Response {
            id: id.into(),
            url: url.into(),
            status,
            mime: mime.into(),
            resource_type: resource_type.into(),
        }
    }

    fn finished(id: &str, bytes: u64) -> SourceEvent {
        SourceEvent::Finished {
            id: id.into(),
            bytes,
        }
    }

    fn failed(id: &str, error: &str) -> SourceEvent {
        SourceEvent::Failed {
            id: id.into(),
            error: error.into(),
            canceled: false,
            resource_type: "fetch".into(),
        }
    }

    #[test]
    fn every_kind_parses_with_its_options_follow_and_initial() {
        for (kind, options) in [
            (
                "console",
                json!({"level": ["error", "warn"], "contains": "boom"}),
            ),
            (
                "exception",
                json!({"contains": "AUTOMATION", "regex": {"source": "boot_\\d+", "flags": "i"}}),
            ),
            (
                "request",
                json!({"pattern": "**/api/**", "method": "get", "resource_type": "fetch"}),
            ),
            (
                "response",
                json!({"pattern": {"source": "/pay$", "flags": "i"}, "status": ["5xx", 404], "phase": "finished"}),
            ),
            (
                "request_failed",
                json!({"pattern": "https://x.test/a", "resource_type": ["xhr", "fetch"]}),
            ),
            ("resource", json!({"kind": "video", "loaded": true})),
            (
                "websocket",
                json!({"pattern": "wss://x.test/**", "direction": "received", "contains": "tick"}),
            ),
            (
                "navigation",
                json!({"pattern": "checkout", "frame": "any", "same_document": false}),
            ),
            ("popup", json!({})),
            ("dialog", json!({"type": "confirm", "contains": "Delete"})),
            ("download", json!({"state": "any"})),
            ("closed", json!({})),
        ] {
            SourceSpec::parse(&descriptor(kind, options))
                .unwrap_or_else(|error| panic!("{kind}: {error}"));
        }
        for (kind, options) in [
            ("appears", json!({})),
            ("disappears", json!({"poll": 0.5})),
            ("checked", json!({"value": false})),
            ("count", json!({"value": 3, "op": "ge"})),
            ("count", json!({})),
            (
                "equals",
                json!({"value": "Ready", "field": "attr:data-state"}),
            ),
            ("contains", json!({"value": 42})),
            (
                "in",
                json!({"values": ["Queued", 1, true], "field": "value"}),
            ),
            ("changes", json!({"field": "text"})),
            (
                "rows_changed",
                json!({"key": "Order", "columns": ["State"]}),
            ),
        ] {
            SourceSpec::parse(&dom_descriptor(kind, options))
                .unwrap_or_else(|error| panic!("{kind}: {error}"));
        }
        let mut spec = descriptor("console", json!({}));
        spec["follow"] = json!("document");
        spec["initial"] = json!(true);
        spec["target"]["_epoch"] = json!(7);
        let parsed = SourceSpec::parse(&spec).unwrap();
        assert_eq!(parsed.follow, Follow::Document);
        assert!(parsed.initial);
        assert_eq!(parsed.target.tab_id.as_deref(), Some("T1"));
        assert_eq!(parsed.target.expected_epoch, Some(7));
        let shared = json!({"target": {"session": "shared_default"}, "kind": "console"});
        assert!(SourceSpec::parse(&shared).unwrap().target.session.is_none());
    }

    #[test]
    fn invalid_descriptors_are_refused_instead_of_ignored() {
        assert!(parse_error(descriptor("nope", json!({}))).contains("unknown browser source kind"));
        assert!(parse_error(descriptor("image", json!({"every": 5}))).contains("capture()"));
        assert!(parse_error(descriptor("response", json!({"statuz": 500}))).contains("statuz"));
        for status in [
            json!(99),
            json!("6xx"),
            json!([]),
            json!("abc"),
            json!(true),
        ] {
            assert!(
                parse_error(descriptor("response", json!({"status": status}))).contains("status")
            );
        }
        assert!(parse_error(descriptor("request", json!({"status": 500}))).contains("status"));
        assert!(parse_error(descriptor("console", json!({"level": "lo g"}))).contains("level"));
        assert!(
            parse_error(descriptor("resource", json!({"kind": "hologram"}))).contains("hologram")
        );
        assert!(parse_error(descriptor("response", json!({"pattern": ""}))).contains("pattern"));
        assert!(parse_error(descriptor("exception", json!({"regex": "("}))).contains("regex"));
        assert!(parse_error(descriptor("download", json!({"state": "done"}))).contains("state"));
        assert!(parse_error(descriptor("dialog", json!({"type": "toast"}))).contains("type"));
        assert!(parse_error(descriptor("appears", json!({}))).contains("target.locator"));
        let mut with_ref = dom_descriptor("appears", json!({}));
        with_ref["target"]["locator"] = json!({"by": "ref", "value": "e5"});
        assert!(parse_error(with_ref).contains("refs"));
        let mut framed = dom_descriptor("appears", json!({}));
        framed["target"]["locator"]["frames"] = json!([{"by": "css", "value": "iframe"}]);
        assert!(parse_error(framed).contains("frame"));
        let mut located = descriptor("console", json!({}));
        located["target"]["locator"] = json!({"by": "css", "value": "#x"});
        assert!(parse_error(located).contains("whole page"));
        assert!(parse_error(dom_descriptor("count", json!({"op": "gt"}))).contains("value"));
        assert!(parse_error(dom_descriptor("equals", json!({}))).contains("value"));
        assert!(
            parse_error(dom_descriptor("changes", json!({"field": "style"}))).contains("field")
        );
        assert!(parse_error(dom_descriptor("appears", json!({"poll": 0.0}))).contains("poll"));
        assert!(parse_error(dom_descriptor("appears", json!({"value": 1}))).contains("value"));
        let mut follow = descriptor("console", json!({}));
        follow["follow"] = json!("tab");
        assert!(parse_error(follow).contains("follow"));
        let named = json!({"target": {"tab_id": "T1", "session": "qa"}, "kind": "console"});
        assert!(parse_error(named).contains("expected_session_id"));
        assert!(parse_error(json!({"domain": "desktop", "kind": "console"})).contains("domain"));
        let mut epoch = descriptor("console", json!({}));
        epoch["target"]["_epoch"] = json!("seven");
        assert!(parse_error(epoch).contains("_epoch"));
    }

    #[test]
    fn responses_match_pattern_method_and_status_once_each() {
        let mut pay = handler(
            "response",
            json!({"pattern": "**/fixture/api/pay", "status": "5xx", "method": "POST"}),
        );
        let observed = feed(
            &mut pay,
            vec![
                request("1", "GET", "http://app.test/fixture/poll", "fetch"),
                response(
                    "1",
                    "http://app.test/fixture/poll",
                    200,
                    "application/json",
                    "fetch",
                ),
                request("2", "POST", "http://app.test/fixture/ack", "ping"),
                response(
                    "2",
                    "http://app.test/fixture/ack",
                    503,
                    "text/plain",
                    "ping",
                ),
                request("3", "POST", "http://app.test/fixture/api/pay", "fetch"),
                response(
                    "3",
                    "http://app.test/fixture/api/pay",
                    503,
                    "application/json",
                    "fetch",
                ),
                finished("3", 120),
                request("4", "POST", "http://app.test/fixture/api/pay", "fetch"),
                response(
                    "4",
                    "http://app.test/fixture/api/pay",
                    200,
                    "application/json",
                    "fetch",
                ),
            ],
        );
        assert_eq!(observed.len(), 1, "{observed:?}");
        let item = &observed[0];
        assert_eq!(item["kind"], "response");
        assert_eq!(item["prefiltered"], true);
        assert_eq!(item["summary"], "POST http://app.test/fixture/api/pay 503");
        assert_eq!(item["data"]["status"], 503);
        assert_eq!(item["data"]["method"], "POST");
        assert_eq!(item["data"]["request_id"], "3");
        assert_eq!(
            item["fingerprint"],
            "response|POST|http://app.test/fixture/api/pay|503"
        );

        let mut finished_phase = handler("response", json!({"phase": "finished", "status": 200}));
        let observed = feed(
            &mut finished_phase,
            vec![
                response("7", "http://app.test/late", 200, "text/html", "document"),
                finished("7", 2048),
            ],
        );
        assert_eq!(observed.len(), 1);
        assert_eq!(observed[0]["data"]["bytes"], 2048);
        assert_eq!(
            observed[0]["data"]["method"], "",
            "a request seen only from its response has no guessed method"
        );
    }

    #[test]
    fn redirects_are_responses_of_their_hop_and_urls_are_masked() {
        let mut redirects = handler("response", json!({"status": "3xx"}));
        let observed = feed(
            &mut redirects,
            vec![
                request("9", "GET", "http://app.test/old", "document"),
                SourceEvent::Request {
                    id: "9".into(),
                    url: "http://app.test/new".into(),
                    method: "GET".into(),
                    resource_type: "document".into(),
                    frame_id: None,
                    redirect: Some(RedirectHop {
                        status: 302,
                        mime: "text/html".into(),
                    }),
                },
                response("9", "http://app.test/new", 200, "text/html", "document"),
            ],
        );
        assert_eq!(observed.len(), 1);
        assert_eq!(observed[0]["data"]["url"], "http://app.test/old");
        assert_eq!(observed[0]["data"]["status"], 302);

        let mut secrets = handler("request", json!({"pattern": "**/login*"}));
        let observed = feed(
            &mut secrets,
            vec![request(
                "1",
                "POST",
                "http://app.test/login?token=abc123&next=home",
                "fetch",
            )],
        );
        let url = observed[0]["data"]["url"].as_str().unwrap();
        assert!(!url.contains("abc123"), "{url}");
        assert_eq!(url, "http://app.test/login?[REDACTED]");
        assert!(!observed[0].to_string().contains("abc123"));
        let mut exact = handler("request", json!({"pattern": "http://app.test/api/orders"}));
        let observed = feed(
            &mut exact,
            vec![
                request("1", "GET", "http://app.test/api/orders?page=2", "fetch"),
                request("2", "GET", "http://app.test/api/orders", "fetch"),
            ],
        );
        assert_eq!(observed.len(), 1, "a plain network pattern is an exact URL");
    }

    #[test]
    fn transport_failures_are_not_http_errors() {
        let mut failures = handler("request_failed", json!({}));
        let observed = feed(
            &mut failures,
            vec![
                request("1", "GET", "http://app.test/a", "fetch"),
                response("1", "http://app.test/a", 503, "text/plain", "fetch"),
                finished("1", 10),
                request("2", "GET", "http://app.test/b", "fetch"),
                failed("2", "net::ERR_CONNECTION_REFUSED"),
            ],
        );
        assert_eq!(observed.len(), 1, "a 503 is not a transport failure");
        assert_eq!(observed[0]["data"]["error"], "net::ERR_CONNECTION_REFUSED");
        assert_eq!(observed[0]["data"]["url"], "http://app.test/b");
    }

    #[test]
    fn resources_select_media_by_type_and_mime_and_broken_loads_on_request() {
        let mut video = handler("resource", json!({"kind": "video"}));
        let observed = feed(
            &mut video,
            vec![
                request("1", "GET", "http://cdn.test/a.mp4", "media"),
                response("1", "http://cdn.test/a.mp4", 206, "video/mp4", "media"),
                finished("1", 1000),
                request("2", "GET", "http://cdn.test/b.mp3", "media"),
                response("2", "http://cdn.test/b.mp3", 200, "audio/mpeg", "media"),
                finished("2", 500),
                request("3", "GET", "http://cdn.test/c.webm", "fetch"),
                response("3", "http://cdn.test/c.webm", 200, "video/webm", "fetch"),
                finished("3", 700),
                request("4", "GET", "http://cdn.test/d.mp4", "media"),
                response("4", "http://cdn.test/d.mp4", 404, "text/html", "media"),
                finished("4", 10),
            ],
        );
        let urls = observed
            .iter()
            .map(|item| item["data"]["url"].as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        assert_eq!(urls, ["http://cdn.test/a.mp4", "http://cdn.test/c.webm"]);
        assert_eq!(observed[0]["data"]["mime"], "video/mp4");
        assert_eq!(observed[0]["data"]["bytes"], 1000);

        let mut broken = handler("resource", json!({"kind": "image", "loaded": false}));
        let observed = feed(
            &mut broken,
            vec![
                request("1", "GET", "http://cdn.test/ok.png", "image"),
                response("1", "http://cdn.test/ok.png", 200, "image/png", "image"),
                finished("1", 10),
                request("2", "GET", "http://cdn.test/gone.png", "image"),
                response("2", "http://cdn.test/gone.png", 404, "text/html", "image"),
                finished("2", 10),
                request("3", "GET", "http://cdn.test/refused.png", "image"),
                SourceEvent::Failed {
                    id: "3".into(),
                    error: "net::ERR_BLOCKED_BY_CLIENT".into(),
                    canceled: false,
                    resource_type: "image".into(),
                },
            ],
        );
        let errors = observed
            .iter()
            .map(|item| item["data"]["error"].as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        assert_eq!(errors, ["HTTP 404", "net::ERR_BLOCKED_BY_CLIENT"]);
    }

    #[test]
    fn console_levels_and_text_filters_select_messages() {
        let mut errors = handler(
            "console",
            json!({"level": ["error", "warn"], "contains": "boom"}),
        );
        let console = |level: &str, text: &str| SourceEvent::Console {
            level: level.into(),
            text: text.into(),
            url: Some("http://app.test/app.js".into()),
            line: Some(3),
            source: None,
        };
        let observed = feed(
            &mut errors,
            vec![
                console("log", "boom"),
                console("error", "boom!"),
                console("warning", "big boom"),
                console("error", "fine"),
            ],
        );
        let levels = observed
            .iter()
            .map(|item| item["data"]["level"].as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        assert_eq!(levels, ["error", "warning"]);
        assert_eq!(observed[0]["summary"], "console.error: boom!");
        assert_eq!(observed[0]["data"]["line"], 3);
        assert_eq!(observed[0]["fingerprint"], "console|error|boom!");
    }

    #[test]
    fn exceptions_carry_message_name_place_and_stack() {
        let thrown = exception_event(&json!({
            "text": "Uncaught",
            "lineNumber": 11,
            "columnNumber": 4,
            "url": "http://app.test/boot.js",
            "exception": {
                "className": "Error",
                "description": "Error: AUTOMATION_E2E_BOOT_42\n    at boot (http://app.test/boot.js:12:5)\n    at http://app.test/boot.js:20:1",
            },
        }));
        let primitive = exception_event(&json!({
            "text": "Uncaught",
            "exception": {"type": "string", "value": "plain failure"},
        }));
        let SourceEvent::Exception {
            message,
            name,
            ..
        } = &primitive
        else {
            panic!("not an exception: {primitive:?}");
        };
        assert_eq!(message, "Uncaught plain failure");
        assert_eq!(name, &None);
        let mut exceptions = handler("exception", json!({"contains": "AUTOMATION"}));
        let observed = feed(&mut exceptions, vec![thrown, primitive]);
        assert_eq!(observed.len(), 1);
        let item = &observed[0];
        assert_eq!(item["data"]["message"], "Error: AUTOMATION_E2E_BOOT_42");
        assert_eq!(item["data"]["name"], "Error");
        assert_eq!(item["data"]["line"], 12);
        assert_eq!(item["data"]["column"], 5);
        assert_eq!(item["data"]["stack"].as_array().unwrap().len(), 2);
        assert_eq!(
            item["summary"],
            "Error: AUTOMATION_E2E_BOOT_42 (http://app.test/boot.js:12)"
        );
    }

    #[test]
    fn navigations_distinguish_frames_documents_and_feed_follow_document() {
        let mut navigation = handler("navigation", json!({}));
        let handled = navigation.handle(SourceEvent::Navigated {
            frame_id: "ad-frame".into(),
            main: Some(false),
            url: "http://ads.test/".into(),
            same_document: false,
        });
        assert!(handled.observations.is_empty() && !handled.navigated);
        let handled = navigation.handle(SourceEvent::Navigated {
            frame_id: "T1".into(),
            main: None,
            url: "http://app.test/#step2".into(),
            same_document: true,
        });
        assert_eq!(handled.observations.len(), 1);
        assert!(
            !handled.navigated,
            "a same-document navigation keeps the document"
        );
        let handled = navigation.handle(SourceEvent::Navigated {
            frame_id: "T1".into(),
            main: Some(true),
            url: "http://app.test/checkout".into(),
            same_document: false,
        });
        assert!(handled.navigated);
        assert_eq!(handled.observations[0]["data"]["main_frame"], true);
        assert_eq!(handled.observations[0]["data"]["same_document"], false);

        let mut checkout = handler(
            "navigation",
            json!({"pattern": "checkout", "same_document": false}),
        );
        let observed = feed(
            &mut checkout,
            vec![
                SourceEvent::Navigated {
                    frame_id: "T1".into(),
                    main: Some(true),
                    url: "http://app.test/cart".into(),
                    same_document: false,
                },
                SourceEvent::Navigated {
                    frame_id: "T1".into(),
                    main: Some(true),
                    url: "http://app.test/checkout?step=1".into(),
                    same_document: false,
                },
            ],
        );
        assert_eq!(observed.len(), 1, "page URL patterns match as substrings");

        let mut watch_only = handler_with("appears", None, PathBuf::new(), true);
        let handled = watch_only.handle(SourceEvent::Navigated {
            frame_id: "T1".into(),
            main: Some(true),
            url: "http://app.test/next".into(),
            same_document: false,
        });
        assert!(handled.navigated && handled.observations.is_empty());
        assert!(watch_only.handle(SourceEvent::WindowOpen).window_opened);
        assert!(watch_only
            .handle(console_event_for_test("error", "ignored"))
            .observations
            .is_empty());
    }

    fn console_event_for_test(level: &str, text: &str) -> SourceEvent {
        SourceEvent::Console {
            level: level.into(),
            text: text.into(),
            url: None,
            line: None,
            source: None,
        }
    }

    #[test]
    fn downloads_report_agent_states_with_the_saved_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("g1"), b"report").unwrap();
        let begin = |guid: &str| SourceEvent::DownloadBegin {
            guid: guid.into(),
            url: "http://app.test/export?token=abc".into(),
            suggested_filename: "report.csv".into(),
        };
        let progress = |guid: &str, state: &str| SourceEvent::DownloadProgress {
            guid: guid.into(),
            state: state.into(),
            received: 6,
            total: 6,
        };
        let events = || {
            vec![
                begin("g1"),
                progress("g1", "inProgress"),
                progress("g1", "completed"),
                begin("g2"),
                progress("g2", "canceled"),
            ]
        };
        let any = Some(matcher("download", json!({"state": "any"})));
        let mut all_states = handler_with("download", any, dir.path().to_path_buf(), true);
        let observed = feed(&mut all_states, events());
        let states = observed
            .iter()
            .map(|item| item["data"]["state"].as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        assert_eq!(states, ["started", "completed", "started", "canceled"]);
        assert_eq!(observed[0]["data"]["local_path"], Value::Null);
        let saved = dir.path().join("g1").to_string_lossy().into_owned();
        assert_eq!(observed[1]["data"]["local_path"], saved);
        assert_eq!(observed[1]["data"]["suggested_filename"], "report.csv");
        assert!(!observed[1]["data"]["url"].as_str().unwrap().contains("abc"));

        let completed = Some(matcher("download", json!({})));
        let mut default = handler_with("download", completed, dir.path().to_path_buf(), true);
        assert_eq!(
            feed(&mut default, events()).len(),
            1,
            "the default is completion only"
        );

        let any = Some(matcher("download", json!({"state": "any"})));
        let mut users = handler_with("download", any, dir.path().to_path_buf(), false);
        assert!(
            feed(&mut users, events()).is_empty(),
            "a user's download is never reported"
        );
    }

    #[test]
    fn websocket_frames_and_dialogs_honor_their_filters() {
        let mut socket = handler(
            "websocket",
            json!({"direction": "received", "contains": "tick"}),
        );
        let frame = |sent: bool, payload: &str| SourceEvent::SocketFrame {
            id: "w1".into(),
            sent,
            opcode: 1,
            payload: payload.into(),
        };
        let long = format!("tick {}", "x".repeat(MAX_PAYLOAD_CHARS + 50));
        let observed = feed(
            &mut socket,
            vec![
                SourceEvent::SocketCreated {
                    id: "w1".into(),
                    url: "wss://feed.test/live".into(),
                },
                frame(true, "tick"),
                frame(false, "tock"),
                frame(false, &long),
            ],
        );
        assert_eq!(observed.len(), 1);
        assert_eq!(observed[0]["data"]["url"], "wss://feed.test/live");
        assert_eq!(observed[0]["data"]["direction"], "received");
        let payload = observed[0]["data"]["payload"].as_str().unwrap();
        assert_eq!(
            payload.chars().count(),
            MAX_PAYLOAD_CHARS + 1,
            "bounded with an ellipsis"
        );

        let mut confirms = handler("dialog", json!({"type": "confirm", "contains": "Delete"}));
        let dialog = |kind: &str, message: &str| SourceEvent::Dialog {
            kind: kind.into(),
            message: message.into(),
            default_value: String::new(),
            url: "http://app.test/".into(),
        };
        let observed = feed(
            &mut confirms,
            vec![
                dialog("alert", "Delete done"),
                dialog("confirm", "Keep?"),
                dialog("confirm", "Delete order 42?"),
            ],
        );
        assert_eq!(observed.len(), 1);
        assert_eq!(observed[0]["data"]["type"], "confirm");
        assert_eq!(observed[0]["data"]["message"], "Delete order 42?");
    }

    fn reading(count: u64, visible: u64, text: Option<&str>) -> Value {
        json!({
            "ok": true,
            "count": count,
            "visible": visible,
            "first": text.map(|text| json!({
                "visible": visible > 0,
                "enabled": true,
                "checked": null,
                "text": text,
                "value": null,
                "attr": null,
            })),
        })
    }

    fn parsed(raw: Value) -> DomReading {
        DomReading::parse(&raw)
            .unwrap()
            .expect("a determinate reading")
    }

    #[test]
    fn dom_levels_send_the_baseline_then_only_changes_keyed_by_document() {
        let spec = dom("appears", json!({}));
        let mut state = DomState::default();
        let mut send =
            |raw: Value, document: u64| state.sample(&spec, &parsed(raw), "T1", document);
        let baseline =
            send(reading(0, 0, None), 0).expect("the first determinate reading is the baseline");
        assert_eq!(
            baseline["sample"],
            json!({"mode": "level", "value": false, "key": "T1#0"})
        );
        assert_eq!(baseline["kind"], "appears");
        assert!(send(reading(0, 0, None), 0).is_none());
        let shown = send(reading(1, 1, Some("  Payment \n done ")), 0).unwrap();
        assert_eq!(shown["data"]["value"], true);
        assert_eq!(shown["data"]["previous"], false);
        assert_eq!(shown["data"]["observed"], "Payment done");
        assert!(
            send(reading(2, 1, Some("Payment done")), 0).is_none(),
            "no new edge while visible"
        );
        let hidden = send(reading(1, 0, Some("Payment done")), 0).unwrap();
        assert_eq!(hidden["sample"]["value"], false);
        assert!(
            DomReading::parse(&json!({"ok": false})).unwrap().is_none(),
            "an unreadable page is unknown, not false"
        );
        let mut state = DomState::default();
        assert!(state
            .sample(&spec, &parsed(reading(1, 1, Some("x"))), "T1", 0)
            .is_some());
        state.last = None;
        let next_document = state
            .sample(&spec, &parsed(reading(1, 1, Some("x"))), "T1", 1)
            .unwrap();
        assert_eq!(
            next_document["sample"]["key"], "T1#1",
            "a new document is a new baseline"
        );
    }

    #[test]
    fn dom_conditions_compare_rendered_text_values_and_counts() {
        let holds = |kind: &str, options: Value, raw: Value| match dom(kind, options).source {
            DomSource::Level(check) => check.holds(&parsed(raw)),
            other => panic!("{kind} is not a level source: {other:?}"),
        };
        assert!(holds(
            "equals",
            json!({"value": "Ready  now"}),
            reading(1, 1, Some("Ready\n now"))
        ));
        assert!(!holds(
            "equals",
            json!({"value": "Ready"}),
            reading(1, 1, Some("Ready now"))
        ));
        assert!(holds(
            "contains",
            json!({"value": "Ready"}),
            reading(1, 1, Some("Ready now"))
        ));
        assert!(holds(
            "in",
            json!({"values": ["Queued", "Ready now"]}),
            reading(1, 1, Some("Ready now"))
        ));
        assert!(holds(
            "count",
            json!({"value": 2, "op": "ge"}),
            reading(3, 0, Some("a"))
        ));
        assert!(!holds(
            "count",
            json!({"value": 2, "op": "ge"}),
            reading(1, 0, Some("a"))
        ));
        assert!(holds("detached", json!({}), reading(0, 0, None)));
        assert!(
            !holds("enabled", json!({}), reading(0, 0, None)),
            "an absent element is not enabled"
        );
        assert!(
            !holds("disabled", json!({}), reading(0, 0, None)),
            "nor disabled"
        );
        let checkbox = |checked: bool| json!({"ok": true, "count": 1, "visible": 1, "first": {"checked": checked, "enabled": true}});
        assert!(holds("checked", json!({"value": false}), checkbox(false)));
        assert!(!holds("checked", json!({}), checkbox(false)));
        let attribute = json!({"ok": true, "count": 1, "visible": 1, "first": {"attr": "paid"}});
        assert!(holds(
            "equals",
            json!({"value": "paid", "field": "attr:data-state"}),
            attribute
        ));

        let changes = dom("changes", json!({"field": "value"}));
        let mut state = DomState::default();
        let value =
            |text: &str| json!({"ok": true, "count": 1, "visible": 1, "first": {"value": text}});
        assert!(state
            .sample(&changes, &parsed(value("1")), "T1", 0)
            .is_some());
        let changed = state
            .sample(&changes, &parsed(value("2")), "T1", 0)
            .unwrap();
        assert_eq!(changed["sample"]["mode"], "value");
        assert_eq!(changed["data"]["value"], "2");
        assert_eq!(changed["data"]["previous"], "1");
        let count = dom("count", json!({}));
        let mut state = DomState::default();
        let counted = state
            .sample(&count, &parsed(reading(4, 4, Some("a"))), "T1", 0)
            .unwrap();
        assert_eq!(counted["sample"]["value"], 4);
    }

    #[test]
    fn locator_failures_are_errors_but_a_missing_scope_is_absence() {
        assert_eq!(
            DomReading::parse(&json!({"ok": false, "error": "Scope selector not found"})).unwrap(),
            Some(DomReading::default())
        );
        assert!(
            DomReading::parse(&json!({"ok": false, "error": "Unknown locator strategy"})).is_err()
        );
    }

    #[test]
    fn rows_report_keyed_additions_changes_and_missing_rows() {
        let spec = dom(
            "rows_changed",
            json!({"key": "Order", "columns": ["State"]}),
        );
        let table =
            |rows: Value| json!({"ok": true, "found": true, "count": 1, "rows": rows, "total": 3});
        let mut state = DomState::default();
        let baseline = table(json!([
            {"Order": "1", "State": "New", "Note": "x"},
            {"Order": "2", "State": "New"},
        ]));
        assert!(
            state.rows(&spec, &baseline, false, "T1").unwrap().is_none(),
            "the first table is the baseline"
        );
        let next = table(json!([
            {"Order": "1", "State": "Paid", "Note": "not watched"},
            {"Order": "3", "State": "New"},
            {"Order": "3", "State": "duplicate"},
            {"State": "no key"},
        ]));
        let change = state.rows(&spec, &next, false, "T1").unwrap().unwrap();
        assert_eq!(change["kind"], "rows_changed");
        assert_eq!(
            change["data"]["added"],
            json!([{"Order": "3", "State": "New"}])
        );
        assert_eq!(
            change["data"]["changed"],
            json!([{"key": "1", "before": {"Order": "1", "State": "New"}, "after": {"Order": "1", "State": "Paid"}}])
        );
        assert_eq!(
            change["data"]["missing"],
            json!(["2"]),
            "an unseen row is missing, not deleted"
        );
        assert_eq!(change["data"]["duplicate_keys"], 1);
        assert_eq!(change["data"]["without_key"], 1);
        assert!(
            state.rows(&spec, &next, false, "T1").unwrap().is_none(),
            "no change, nothing sent"
        );
        let absent = json!({"ok": true, "found": false, "count": 0});
        assert!(state.rows(&spec, &absent, false, "T1").unwrap().is_none());
        assert!(state
            .rows(
                &spec,
                &json!({"ok": false, "error": "bad locator"}),
                false,
                "T1"
            )
            .is_err());

        let mut fresh = DomState::default();
        let first = table(json!([{"Order": "7", "State": "New", "Note": "y"}]));
        let initial = fresh.rows(&spec, &first, true, "T1").unwrap().unwrap();
        assert_eq!(
            initial["data"]["added"],
            json!([{"Order": "7", "State": "New"}])
        );
    }

    #[test]
    fn emits_never_wait_full_queues_count_drops_and_held_tabs_suppress() {
        let (tx, mut rx) = mpsc::channel(2);
        let shared = Arc::new(Shared::default());
        let sink = Sink {
            tx,
            shared: shared.clone(),
        };
        for index in 0..5 {
            sink.emit(json!({"index": index}));
        }
        assert_eq!(shared.dropped.load(Ordering::Relaxed), 3);
        assert_eq!(rx.try_recv().unwrap()["index"], 0);
        shared.access_lost.store(true, Ordering::Release);
        sink.emit(json!({"index": 9}));
        assert_eq!(shared.suppressed.load(Ordering::Relaxed), 1);
        shared.access_lost.store(false, Ordering::Release);
        assert_eq!(rx.try_recv().unwrap()["index"], 1);
        assert!(
            rx.try_recv().is_err(),
            "the suppressed observation never reached the queue"
        );
        drop(rx);
        sink.emit(json!({"index": 10}));
        assert!(
            shared.stop.load(Ordering::Acquire),
            "a gone consumer stops the source"
        );
        assert!(sink.is_stopped());
        let (tx, mut rx) = mpsc::channel(4);
        let documents = Sink {
            tx,
            shared: Arc::new(Shared::default()),
        };
        documents.end_document();
        documents.emit(json!({"after": "navigation"}));
        assert!(
            rx.try_recv().is_err(),
            "follow=document stops at the next document"
        );
    }

    #[tokio::test]
    async fn observers_drain_then_report_why_they_ended_and_drop_stops_the_source() {
        let (tx, rx) = mpsc::channel(4);
        let shared = Arc::new(Shared::default());
        let sink = Sink {
            tx,
            shared: shared.clone(),
        };
        let mut observer = Observer {
            rx,
            shared: shared.clone(),
            target: json!({"runtime_id": "R", "tab_id": "T1", "session": SHARED_DEFAULT}),
            kind: "console".into(),
            driver: None,
        };
        sink.emit(json!({"kind": "console"}));
        shared.record_gap("Execution context was destroyed".into());
        shared.close(Some("tab T1 closed".into()));
        shared.close(Some("a later reason".into()));
        sink.emit(json!({"kind": "after close"}));
        drop(sink);
        assert_eq!(
            observer.recv().await.unwrap()["kind"],
            "console",
            "buffered items still arrive"
        );
        assert!(observer.recv().await.is_none());
        assert_eq!(observer.close_reason().as_deref(), Some("tab T1 closed"));
        assert_eq!(observer.gaps(), 1);
        assert_eq!(
            observer.gap_reason().as_deref(),
            Some("Execution context was destroyed")
        );
        assert_eq!(observer.target()["tab_id"], "T1");
        assert_eq!(observer.kind(), "console");

        let (_tx, rx) = mpsc::channel::<Value>(1);
        let running = Arc::new(Shared::default());
        let driver = tokio::spawn(tokio::time::sleep(Duration::from_secs(3600)));
        let driver_probe = driver.abort_handle();
        let observer = Observer {
            rx,
            shared: running.clone(),
            target: Value::Null,
            kind: "exception".into(),
            driver: Some(driver),
        };
        drop(observer);
        assert!(
            running.stop.load(Ordering::Acquire),
            "dropping the observer stops its source"
        );
        assert_eq!(
            *running.close_reason.lock().unwrap(),
            None,
            "a plain drop is not a failure"
        );
        for _ in 0..100 {
            if driver_probe.is_finished() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            driver_probe.is_finished(),
            "the supervising task is aborted with the observer"
        );
    }

    #[test]
    fn follow_active_moves_only_to_an_open_active_tab_the_user_did_not_take_over() {
        assert!(
            user_only(None, Some(&AgentAccess::UserOnly)),
            "the shell's takeover alone refuses the tab, as in bind_tab"
        );
        assert!(user_only(Some(&AgentAccess::UserOnly), None));
        assert!(!user_only(None, None));
        let active = |tab_id: &str| ActiveTab {
            tab_id: Some(tab_id.to_string()),
            open: true,
            taken_over: false,
            adopted: true,
        };
        assert_eq!(active("T1").next("T1", true), None, "still the active tab");
        assert_eq!(
            active("T1").next("T1", false),
            Some(("T1".to_string(), false)),
            "a new instance under the same id is bound again"
        );
        assert_eq!(
            active("T2").next("T1", true),
            Some(("T2".to_string(), false))
        );
        assert_eq!(
            ActiveTab::default().next("T1", false),
            None,
            "no active tab"
        );
        let taken = ActiveTab {
            taken_over: true,
            ..active("T2")
        };
        assert_eq!(
            taken.next("T1", true),
            None,
            "a taken-over tab is never bound"
        );
        assert_eq!(
            taken.next("T1", false),
            None,
            "nor when the bound tab closed"
        );
        let gone = ActiveTab {
            open: false,
            ..active("T2")
        };
        assert_eq!(gone.next("T1", true), None);
        let popup = ActiveTab {
            adopted: false,
            ..active("T3")
        };
        assert_eq!(
            popup.next("T1", true),
            Some(("T3".to_string(), true)),
            "a fresh popup gets the runtime's setup before it is bound"
        );
    }

    #[test]
    fn follow_active_sources_and_captures_ignore_a_stale_tab_but_keep_their_runtime() {
        let target = json!({"tab_id": "T-stale", "runtime_id": "R1", "_epoch": 4});
        let mut events = json!({
            "domain": "browser", "target": target, "kind": "console", "options": {}, "follow": "active",
        });
        let source = SourceSpec::parse(&events).unwrap();
        assert_eq!(source.tab_pick(), TabPick::Active);
        assert_eq!(source.target.runtime_id.as_deref(), Some("R1"));
        assert_eq!(source.target.expected_epoch, Some(4));
        let mut state = dom_descriptor("appears", json!({}));
        state["follow"] = json!("active");
        assert_eq!(
            SourceSpec::parse(&state).unwrap().tab_pick(),
            TabPick::Active
        );
        let capture = CaptureSpec::parse(&json!({
            "domain": "browser", "target": target, "kind": "image", "follow": "active",
        }))
        .unwrap();
        assert_eq!(capture.tab_pick(), TabPick::Active);
        assert_eq!(capture.target.runtime_id.as_deref(), Some("R1"));
        events["follow"] = json!("target");
        assert_eq!(
            SourceSpec::parse(&events).unwrap().tab_pick(),
            TabPick::Exact("T-stale".to_string()),
            "an explicit tab is still that tab, shared or not"
        );
        events["target"] = json!({});
        assert_eq!(
            SourceSpec::parse(&events).unwrap().tab_pick(),
            TabPick::ChatDefault
        );
    }

    #[test]
    fn a_follow_active_move_starts_a_new_baseline_and_forgets_the_previous_tab() {
        let spec = dom("appears", json!({}));
        let mut state = DomState::default();
        let before = state
            .sample(&spec, &parsed(reading(1, 1, Some("x"))), "T1", 0)
            .unwrap();
        assert_eq!(before["sample"]["key"], "T1#0");
        let now = Instant::now();
        let mut job = Job::Dom {
            spec,
            state,
            initial: false,
            next_at: now + Duration::from_secs(3600),
            document: 0,
            failing_since: Some(now),
        };
        job.rebind(2, now);
        match &mut job {
            Job::Dom {
                spec,
                state,
                next_at,
                document,
                failing_since,
                ..
            } => {
                assert_eq!(*document, 2);
                assert_eq!(*next_at, now, "the new tab's baseline is read at once");
                assert!(
                    failing_since.is_none(),
                    "the old tab's failures are not carried"
                );
                let baseline = state
                    .sample(spec, &parsed(reading(1, 1, Some("x"))), "T1", *document)
                    .expect("an unchanged reading after a move is a new baseline");
                assert_eq!(
                    baseline["sample"]["key"], "T1#2",
                    "returning to a tab is never compared with its earlier binding"
                );
                assert_eq!(baseline["data"]["previous"], Value::Null);
            }
            _ => unreachable!(),
        }
        let mut popup = Job::Popup {
            url: None,
            known: HashSet::from(["T9".to_string()]),
            pending: Vec::new(),
        };
        popup.rebind(3, now);
        assert!(matches!(popup, Job::Popup { known, .. } if known.contains("T9")));
    }

    #[test]
    fn scripts_embed_locators_verbatim_in_one_pass() {
        let locator = r#"{"by":"text","value":"__ATTRIBUTE__ and __MAX_TEXT__"}"#;
        let script = state_expression(locator, Some("data-state"));
        assert!(script.contains(&format!("injected.resolveAll({locator})")));
        assert!(script.contains(r#"const attribute = "data-state";"#));
        assert!(script.contains(&format!(".slice(0, {MAX_TEXT_CHARS})")));
        assert!(!script.contains("__LOCATOR__") && !script.contains("__MAX_VISIBLE__"));
        assert!(state_expression(locator, None).contains("const attribute = null;"));
        let rows = rows_expression(r#"{"by":"css","value":"table"}"#);
        assert!(rows.contains(&format!("records.length >= {MAX_ROWS}")));
        assert!(rows.contains(r#"injected.resolveAll({"by":"css","value":"table"})"#));
        let geometry = fill_template(GEOMETRY_SCRIPT, &[("__LOCATOR__", "null")]);
        assert!(geometry.contains("const locator = null;"));
        assert_eq!(
            describe_locator(&json!({"by": "role", "role": "button", "name": "Save"})),
            "role=button \"Save\""
        );
        assert_eq!(
            describe_locator(&json!({"by": "css", "value": "#total"})),
            "css=#total"
        );
    }

    #[test]
    fn capture_requests_validate_their_options_and_scale_to_a_width() {
        let base = |options: Value| {
            json!({
                "domain": "browser",
                "target": {"tab_id": "T1", "locator": {"by": "test_id", "value": "chart"}, "_epoch": 3},
                "kind": "image",
                "follow": "active",
                "options": options,
            })
        };
        let spec = CaptureSpec::parse(&base(
            json!({"width": 800, "format": "jpeg", "quality": 70, "every": 5}),
        ))
        .unwrap();
        assert_eq!(spec.width, Some(800));
        assert_eq!(spec.image_type, BrowserScreenshotType::Jpeg);
        assert_eq!(spec.quality, Some(70));
        assert!(spec.active);
        assert_eq!(spec.target.expected_epoch, Some(3));
        for bad in [
            json!({"width": 0}),
            json!({"width": MAX_CAPTURE_WIDTH + 1}),
            json!({"format": "gif"}),
            json!({"quality": 50}),
            json!({"format": "webp", "quality": 101}),
        ] {
            assert!(CaptureSpec::parse(&base(bad.clone())).is_err(), "{bad}");
        }
        let mut with_ref = base(json!({}));
        with_ref["target"]["locator"] = json!({"by": "ref", "value": "e3"});
        assert!(CaptureSpec::parse(&with_ref).is_err());
        assert_eq!(scaled_capture(800.0, 400.0, 2.0), Some(1.0));
        assert_eq!(scaled_capture(800.0, 0.0, 1.0), None);
    }

    #[test]
    fn follow_document_captures_need_and_check_their_bound_document() {
        let spec = |follow: &str, target: Value| json!({"domain": "browser", "kind": "image", "follow": follow, "target": target});
        let bound = CaptureSpec::parse(&spec(
            "document",
            json!({"tab_id": "T1", "_epoch": 2, "_document": "L1"}),
        ))
        .unwrap();
        assert!(bound.document && !bound.active);
        assert_eq!(bound_document(&bound), Ok(Some("L1")));
        let unbound = CaptureSpec::parse(&spec("document", json!({"tab_id": "T1"}))).unwrap();
        assert!(bound_document(&unbound)
            .unwrap_err()
            .contains("bind_media_target"));
        let target = CaptureSpec::parse(&spec("target", json!({"_document": "L1"}))).unwrap();
        assert!(!target.document);
        assert_eq!(bound_document(&target), Ok(None));
        for bad in [json!(""), json!(7)] {
            assert!(CaptureSpec::parse(&spec("document", json!({"_document": bad}))).is_err());
        }
        assert_eq!(check_document("L1", "L1"), Ok(()));
        assert_eq!(check_document("L1", "L2"), Err(DOCUMENT_ENDED.to_string()));

        let locator = json!({"by": "test_id", "value": "chart"});
        let mut media = spec("document", json!({"locator": locator}));
        pin_media_target(&mut media, "rt-1", "T1", 4, Some("L1".to_string()));
        assert_eq!(
            media["target"],
            json!({"locator": locator, "runtime_id": "rt-1", "tab_id": "T1", "_epoch": 4, "_document": "L1"})
        );
        let rebound = CaptureSpec::parse(&media).unwrap();
        assert_eq!(rebound.target.expected_document.as_deref(), Some("L1"));
        assert_eq!(rebound.target.expected_epoch, Some(4));
        assert_eq!(bound_document(&rebound), Ok(Some("L1")));
        let mut still = json!({"domain": "browser", "kind": "image"});
        pin_media_target(&mut still, "rt-1", "T2", 5, None);
        assert_eq!(
            still["target"],
            json!({"runtime_id": "rt-1", "tab_id": "T2", "_epoch": 5})
        );
    }

    #[test]
    fn helpers_bound_urls_statuses_and_in_flight_requests() {
        assert_eq!(
            short_url("data:image/png;base64,AAAA"),
            "data:image/png [embedded]"
        );
        assert_eq!(url_identity("http://a.test/x?y=1#z"), "http://a.test/x");
        assert!(short_url(&"h".repeat(MAX_URL_CHARS + 20)).ends_with('…'));
        assert_eq!(
            parse_statuses("response", &json!(["2xx", 404, "503"])).unwrap(),
            vec![
                StatusMatch::Class(2),
                StatusMatch::Code(404),
                StatusMatch::Code(503)
            ]
        );
        assert!(StatusMatch::Class(5).matches(503) && !StatusMatch::Class(5).matches(404));

        let mut table = RequestTable::default();
        for index in 0..(MAX_TRACKED + 10) {
            table.insert(index.to_string(), RequestInfo::default());
        }
        assert_eq!(table.entries.len(), MAX_TRACKED);
        assert!(table.get_mut("0").is_none(), "the oldest requests go first");
        assert!(table.get_mut(&(MAX_TRACKED + 9).to_string()).is_some());
        table.insert("redirected".into(), RequestInfo::default());
        let newest = RequestInfo {
            url: "http://a.test/new".into(),
            ..RequestInfo::default()
        };
        table.insert("redirected".into(), newest);
        assert_eq!(table.remove("redirected").unwrap().url, "http://a.test/new");
        assert!(table.order.len() <= MAX_TRACKED * 2 + 1);
    }
}
