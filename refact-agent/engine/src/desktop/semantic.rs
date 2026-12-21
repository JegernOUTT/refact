//! Desktop semantic layer behind the Python `desktop` facade.
//!
//! The facade sends `_refact_desktop(op, args)`; the controller forwards every operation except
//! session, progress, checkpoint and vision ops to [`execute`]. Locators arrive as plain JSON
//! recipes (`{"scope": {...}, "path": [...]}`) and are resolved here, at the moment of each
//! operation, against Cua observations obtained through [`super::Desktop::raw`] (op = exact Cua
//! registry tool name). One facade call can issue several Cua calls: resolve the target, check
//! `when`, deliver input once, then poll `until`. Input is never re-sent after a dispatch; only a
//! refusal that proves nothing was delivered (`background_unavailable`, stale element token) is
//! retried on another route or with a fresh observation.
//!
//! Errors are `"<PythonBuiltin>: message"` strings (LookupError, TimeoutError, ValueError,
//! NotImplementedError, PermissionError, RuntimeError); the facade re-raises that builtin.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use regex::Regex;
use serde_json::{json, Map, Value};
use tokio::time::Instant;

/// Spreadsheet/grid writers (append, write_matrix) live in a child module that uses this
/// module's resolution, table model and delivery helpers.
mod grid;

type Res<T> = Result<T, String>;

const RECEIPT_LIMIT: usize = 256;
const DEFAULT_TIMEOUT_S: f64 = 5.0;
const DEFAULT_POLL_MS: u64 = 250;
const MAX_ELEMENTS: u64 = 3000;
const WALK_TIMEOUT_MS: u64 = 3000;
const SHOT_MAX_DIMENSION: u64 = 1600;
const ANCESTOR_LIMIT: usize = 512;

/// Semantic operations served by [`execute`] (session, progress, checkpoint, resume and vision
/// ops belong to the controller).
pub const OPS: &[&str] = &[
    "status",
    "apps",
    "windows",
    "displays",
    "cursor",
    "launch",
    "pin",
    "bind",
    "inspect",
    "exists",
    "count",
    "all",
    "value",
    "attributes",
    "bounds",
    "snapshot",
    "read",
    "wait",
    "capture",
    "crop",
    "highlight",
    "rows",
    "page",
    "observe",
    "last",
    "receipt",
    "clipboard_read",
    "clipboard_types",
    "click",
    "hover",
    "drag",
    "scroll",
    "scroll_into_view",
    "press",
    "type",
    "set",
    "select",
    "insert",
    "clear",
    "fill",
    "menu",
    "focus",
    "set_frame",
    "close",
    "minimize",
    "maximize",
    "restore",
    "quit",
    "kill",
    "copy",
    "paste",
    "upsert",
    "append",
    "write_matrix",
    "click_each",
    "clipboard_write",
    "keyboard_press",
    "keyboard_type",
    "keyboard_down",
    "keyboard_up",
    "mouse_move",
    "mouse_down",
    "mouse_up",
    "mouse_click",
    "mouse_drag",
    "mouse_scroll",
];

const ACTION_OPS: &[&str] = &[
    "launch",
    "click",
    "hover",
    "drag",
    "scroll",
    "scroll_into_view",
    "press",
    "type",
    "set",
    "select",
    "insert",
    "clear",
    "fill",
    "menu",
    "focus",
    "set_frame",
    "close",
    "minimize",
    "maximize",
    "restore",
    "quit",
    "kill",
    "copy",
    "paste",
    "upsert",
    "append",
    "write_matrix",
    "click_each",
    "clipboard_write",
    "keyboard_press",
    "keyboard_type",
    "keyboard_down",
    "keyboard_up",
    "mouse_move",
    "mouse_down",
    "mouse_up",
    "mouse_click",
    "mouse_drag",
    "mouse_scroll",
];

// ---------------------------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------------------------

const PY_CLASSES: &[&str] = &[
    "LookupError",
    "TimeoutError",
    "ValueError",
    "NotImplementedError",
    "PermissionError",
    "RuntimeError",
    "TypeError",
];

fn lookup(msg: impl AsRef<str>) -> String {
    format!("LookupError: {}", msg.as_ref())
}

fn timed_out(msg: impl AsRef<str>) -> String {
    format!("TimeoutError: {}", msg.as_ref())
}

fn invalid(msg: impl AsRef<str>) -> String {
    format!("ValueError: {}", msg.as_ref())
}

fn unsupported(msg: impl AsRef<str>) -> String {
    format!("NotImplementedError: {}", msg.as_ref())
}

fn runtime(msg: impl AsRef<str>) -> String {
    format!("RuntimeError: {}", msg.as_ref())
}

fn permission(msg: impl AsRef<str>) -> String {
    format!("PermissionError: {}", msg.as_ref())
}

fn has_class_prefix(e: &str) -> bool {
    PY_CLASSES
        .iter()
        .any(|c| e.starts_with(c) && e[c.len()..].starts_with(": "))
}

fn is_lookup(e: &str) -> bool {
    e.starts_with("LookupError: ")
}

/// A lookup failure meaning "absent now" (worth waiting for), not an ambiguity.
fn is_missing(e: &str) -> bool {
    let msg = e.trim_start_matches("LookupError: ");
    is_lookup(e)
        && (msg.starts_with("no ")
            || msg.starts_with("stale target")
            || msg.starts_with("cannot determine"))
}

/// Leading `code:` token of a controller/worker/Cua error (`background_unavailable: ...`).
fn leading_code(e: &str) -> Option<String> {
    let (head, _) = e.split_once(':')?;
    let head = head.trim();
    let valid = !head.is_empty()
        && head.len() <= 64
        && head
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if valid {
        Some(head.to_string())
    } else {
        None
    }
}

/// Leading codes of `Desktop::raw` failures after which an input may have taken effect.
const EFFECT_UNKNOWN_CODES: &[&str] = &[
    "effect_unknown",
    "timeout",
    "protocol",
    "shutdown",
    "driver_error",
    "cancelled",
    "native_tool_error",
];

/// Leading codes of `Desktop::raw` failures that prove nothing was delivered.
const NOT_DISPATCHED_CODES: &[&str] = &[
    "not_dispatched",
    "desktop_off",
    "unavailable",
    "invalid_request",
    "invalid_arguments",
    "invalid_action_target",
    "unsupported_op",
    "background_unavailable",
    "stale_target",
    "clipboard_unavailable",
    "refused",
    "set_value_unavailable",
    "menu_path_unavailable",
    "element_bounds_unavailable",
    "capture_not_found",
    "point_outside_window",
    "target_occluded",
    "window_scope_unproven",
];

/// Driver vocabulary in errors and hints, said the way a Python script spells it.
const DRIVER_WORDS: &[(&str, &str)] = &[
    ("delivery_mode:\"foreground\"", "delivery=\"foreground\""),
    ("delivery_mode: \"foreground\"", "delivery=\"foreground\""),
    ("delivery_mode:\"background\"", "delivery=\"background\""),
    ("delivery_mode: \"background\"", "delivery=\"background\""),
    ("coordinate_frame:\"desktop\"", "desktop.point(x, y)"),
    ("scope:\"desktop\"", "desktop.point(x, y)"),
    ("call get_window_state again", "read the window again"),
    ("a run_steps call with observe:{}", "until="),
    ("run_steps call with observe:{}", "until="),
    ("get_window_state", "snapshot()"),
    ("element_token", "element"),
    ("Cua Driver", "the desktop driver"),
    ("cua-driver", "the desktop driver"),
];

/// Python name of a driver tool, for messages.
fn verb_of(tool: &str) -> &str {
    match tool {
        "press_key" => "press",
        "type_text" => "type",
        "set_value" => "set",
        "invoke_menu" => "menu",
        "bring_to_front" => "focus",
        "move_cursor" => "hover",
        "get_window_state" => "snapshot",
        "get_desktop_state" => "capture",
        "list_windows" => "windows",
        "list_apps" => "apps",
        "launch_app" => "launch",
        "set_window_frame" => "set_frame",
        other => other,
    }
}

/// `text` with the driver's tool and argument names replaced by the Python API's.
fn pythonize(text: &str) -> String {
    DRIVER_WORDS
        .iter()
        .fold(text.to_string(), |acc, (from, to)| acc.replace(from, to))
}

/// A key name the driver does not know: rejected before anything is sent.
fn is_unknown_key(e: &str) -> bool {
    e.starts_with("Unknown key")
}

/// Map an error string from `Desktop::raw` to a Python builtin class prefix.
fn map_raw_error(op: &str, e: &str) -> String {
    if has_class_prefix(e) {
        return e.to_string();
    }
    pythonize(&classify_raw_error(verb_of(op), e))
}

fn classify_raw_error(op: &str, e: &str) -> String {
    if is_unknown_key(e) {
        return invalid(format!("{op}: {e}"));
    }
    let lower = e.to_lowercase();
    let code = leading_code(e);
    match code.as_deref() {
        Some(c) if c != "timeout" && EFFECT_UNKNOWN_CODES.contains(&c) => runtime(format!(
            "{op}: {e}; the effect of an input is unknown, so check the application before repeating it"
        )),
        Some("unsupported_op") => unsupported(format!(
            "{op} is not available from the desktop driver on this platform ({e})"
        )),
        Some("invalid_arguments") | Some("invalid_request") | Some("invalid_action_target") => {
            invalid(format!("{op}: {e}"))
        }
        Some("desktop_off") => permission(format!(
            "Computer Use is not on for this chat; the user starts it from the chat ({e})"
        )),
        Some("timeout") => timed_out(format!("{op}: {e}; the effect of an input is unknown")),
        _ => {
            if lower.contains("stale") {
                lookup(format!("stale target ({op}): {e}"))
            } else if lower.contains("permission")
                || lower.contains("not authorized")
                || lower.contains("accessibility access")
                || lower.contains("security prompt")
            {
                permission(format!("{op}: {e}"))
            } else {
                runtime(format!("{op}: {e}"))
            }
        }
    }
}

/// Whether input could have been delivered when `raw` failed with `e`. Only a coded refusal or a
/// stale element token proves nothing was sent; any other failure leaves the effect unknown.
fn failure_state(e: &str) -> &'static str {
    match leading_code(e).as_deref() {
        Some(c) if EFFECT_UNKNOWN_CODES.contains(&c) => "effect_unknown",
        Some(c) if NOT_DISPATCHED_CODES.contains(&c) => "not_dispatched",
        None if e == "element_token is stale; call get_window_state again" => "not_dispatched",
        None if is_unknown_key(e) => "not_dispatched",
        _ => "effect_unknown",
    }
}

// ---------------------------------------------------------------------------------------------
// Receipts
// ---------------------------------------------------------------------------------------------

/// Per-chat receipts of desktop actions plus the keys and pointer button held by
/// `desktop.keyboard.down`, `desktop.mouse.down` and multi-point drags.
#[derive(Default)]
pub struct Receipts {
    inner: Mutex<ReceiptState>,
}

#[derive(Default)]
struct ReceiptState {
    chats: HashMap<String, VecDeque<Value>>,
    /// The pointer button held in each chat. Cua holds at most one button per cursor and this
    /// layer always drives the default cursor, so a chat holds at most one.
    held: HashMap<String, String>,
    held_keys: HashMap<String, Vec<String>>,
}

impl Receipts {
    fn lock(&self) -> std::sync::MutexGuard<'_, ReceiptState> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn next_id(&self) -> String {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        format!("d{}", NEXT.fetch_add(1, Ordering::Relaxed))
    }

    fn store(&self, chat_id: &str, receipt: Value) {
        let mut state = self.lock();
        let log = state.chats.entry(chat_id.to_string()).or_default();
        log.push_back(receipt);
        while log.len() > RECEIPT_LIMIT {
            log.pop_front();
        }
    }

    /// Receipt of the most recent desktop action in this chat.
    pub fn last(&self, chat_id: &str) -> Option<Value> {
        self.lock()
            .chats
            .get(chat_id)
            .and_then(|log| log.back().cloned())
    }

    /// Receipt by id (most recent first), within the retained window.
    pub fn get(&self, chat_id: &str, id: &str) -> Option<Value> {
        let state = self.lock();
        let log = state.chats.get(chat_id)?;
        log.iter()
            .rev()
            .find(|r| r.get("id").and_then(Value::as_str) == Some(id))
            .cloned()
    }

    /// Whether any pointer button or key is held in this chat.
    pub fn has_held(&self, chat_id: &str) -> bool {
        let state = self.lock();
        state.held.contains_key(chat_id)
            || state
                .held_keys
                .get(chat_id)
                .is_some_and(|keys| !keys.is_empty())
    }

    // Cua's button belongs to its worker. XTest keys can outlive a crash; a fresh
    // worker checks the actual key state before releasing an unresolved key.
    pub(super) fn forget_worker_button(&self, chat_id: &str) {
        self.lock().held.remove(chat_id);
    }

    /// Records `key` as held; false when it already was.
    fn hold_key(&self, chat_id: &str, key: &str) -> bool {
        let mut state = self.lock();
        let keys = state.held_keys.entry(chat_id.to_string()).or_default();
        if keys.iter().any(|k| k == key) {
            return false;
        }
        keys.push(key.to_string());
        true
    }

    fn release_key(&self, chat_id: &str, key: &str) {
        let mut state = self.lock();
        if let Some(keys) = state.held_keys.get_mut(chat_id) {
            keys.retain(|k| k != key);
        }
    }

    /// Keys held in this chat, in press order.
    fn held_keys(&self, chat_id: &str) -> Vec<String> {
        self.lock()
            .held_keys
            .get(chat_id)
            .cloned()
            .unwrap_or_default()
    }

    /// The pointer button held in this chat.
    fn held_button(&self, chat_id: &str) -> Option<String> {
        self.lock().held.get(chat_id).cloned()
    }

    /// Records `button` as held unless a button already is; then `Err` names that button.
    fn hold(&self, chat_id: &str, button: &str) -> Result<(), String> {
        let mut state = self.lock();
        if let Some(held) = state.held.get(chat_id) {
            return Err(held.clone());
        }
        state.held.insert(chat_id.to_string(), button.to_string());
        Ok(())
    }

    /// Forgets the held pointer button when it is `button`.
    fn release(&self, chat_id: &str, button: &str) {
        let mut state = self.lock();
        if state.held.get(chat_id).is_some_and(|held| held == button) {
            state.held.remove(chat_id);
        }
    }
}

/// Receipt of the most recent desktop action in this chat (for progress UI).
pub fn last_receipt(receipts: &Receipts, chat_id: &str) -> Option<Value> {
    receipts.last(chat_id)
}

// ---------------------------------------------------------------------------------------------
// Driver
// ---------------------------------------------------------------------------------------------

/// One Cua tool call through the controller (`Desktop::raw`), plus the exclusive input slot for
/// composite gestures (held buttons, clipboard edits).
#[async_trait]
pub(crate) trait Driver: Send + Sync {
    async fn raw(&self, op: &str, args: Value) -> Result<Value, String>;

    async fn hold_input(&self) -> Result<(), String> {
        Ok(())
    }

    fn release_input(&self) -> bool {
        false
    }
}

struct Live<'a> {
    desktop: &'a super::Desktop,
    chat_id: &'a str,
    epoch: Option<u64>,
}

#[async_trait]
impl Driver for Live<'_> {
    async fn raw(&self, op: &str, args: Value) -> Result<Value, String> {
        self.desktop
            .controller
            .raw_in_session(
                self.chat_id,
                self.epoch,
                op,
                args,
                super::controller::DEFAULT_DEADLINE,
            )
            .await
    }

    async fn hold_input(&self) -> Result<(), String> {
        self.desktop
            .controller
            .hold_in_session(self.chat_id, self.epoch)
            .await
    }

    fn release_input(&self) -> bool {
        self.desktop
            .controller
            .release_in_session(self.chat_id, self.epoch)
    }
}

/// Run one semantic desktop operation for `chat_id`.
pub async fn execute(
    desktop: &super::Desktop,
    chat_id: &str,
    op: &str,
    args: Value,
) -> Result<Value, String> {
    let (epoch, receipts) = desktop.controller.operation(chat_id);
    let live = Live {
        desktop,
        chat_id,
        epoch,
    };
    run(&live, &receipts, chat_id, op, args).await
}

/// Release keys and the pointer button still held in this chat; call at run end or cancellation.
/// Retire a failed worker for final cleanup, retaining unresolved keys until checked.
pub async fn release_held(desktop: &super::Desktop, chat_id: &str) -> Vec<Value> {
    let (epoch, receipts) = desktop.controller.operation(chat_id);
    let released = release_for_session(desktop, chat_id, epoch, &receipts).await;
    if receipts.has_held(chat_id) {
        tracing::warn!(
            chat_id,
            "retiring desktop worker after failed release: {released:?}"
        );
        desktop.controller.failed_release(chat_id, epoch);
    }
    released
}

pub(super) async fn release_for_session(
    desktop: &super::Desktop,
    chat_id: &str,
    epoch: Option<u64>,
    receipts: &Receipts,
) -> Vec<Value> {
    let live = Live {
        desktop,
        chat_id,
        epoch,
    };
    release_held_with(&live, receipts, chat_id).await
}

/// Lifts the held keys, then the held button. Each is forgotten once its release succeeded, the
/// button also when Cua answers that its cursor holds nothing; any other failure keeps it held for
/// a later release. The button goes up without coordinates, like the worker's own release at
/// stdin EOF: Cua lifts it where it went down, whereas screenshot coordinates are refused once a
/// newer read without a screenshot retired their frame. The input is given up only when nothing
/// is held anymore.
async fn release_held_with(d: &dyn Driver, receipts: &Receipts, chat_id: &str) -> Vec<Value> {
    let mut released = Vec::new();
    if !receipts.has_held(chat_id) {
        d.release_input();
        return released;
    }
    for key in receipts.held_keys(chat_id) {
        let outcome = d.raw("keyboard_up", json!({"key": key})).await;
        if outcome.is_ok() {
            receipts.release_key(chat_id, &key);
        }
        let error = outcome.err();
        released.push(json!({
            "key": key, "ok": error.is_none(), "held": error.is_some(), "error": error,
        }));
    }
    if let Some(button) = receipts.held_button(chat_id) {
        let outcome = d.raw("mouse_button_up", json!({})).await;
        let held = outcome.as_ref().err().is_some_and(|e| !nothing_held(e));
        if !held {
            receipts.release(chat_id, &button);
        }
        let error = outcome.err();
        released.push(json!({
            "button": button, "ok": error.is_none(), "held": held, "error": error,
        }));
    }
    if !receipts.has_held(chat_id) {
        d.release_input();
    }
    released
}

/// Whether a failed `mouse_button_up` shows that no button was held, so nothing is held now. Cua
/// refuses to release a cursor that holds nothing with this uncoded message; the hold state it
/// reports alongside is not forwarded with an error.
fn nothing_held(e: &str) -> bool {
    e.contains("No mouse button is currently held")
}

// ---------------------------------------------------------------------------------------------
// Argument helpers
// ---------------------------------------------------------------------------------------------

fn s(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(Value::as_str).map(str::to_string)
}

fn f(v: &Value, k: &str) -> Option<f64> {
    v.get(k).and_then(Value::as_f64)
}

fn u(v: &Value, k: &str) -> Option<u64> {
    v.get(k).and_then(Value::as_u64)
}

fn b(v: &Value, k: &str) -> Option<bool> {
    v.get(k).and_then(Value::as_bool)
}

fn arg<'a>(args: &'a Value, k: &str) -> Res<&'a Value> {
    match args.get(k) {
        Some(v) if !v.is_null() => Ok(v),
        _ => Err(invalid(format!("missing argument '{k}'"))),
    }
}

fn num_arg(args: &Value, k: &str) -> Res<f64> {
    let v = arg(args, k)?;
    let n = v
        .as_f64()
        .ok_or_else(|| invalid(format!("'{k}' must be a number")))?;
    if n.is_finite() {
        Ok(n)
    } else {
        Err(invalid(format!("'{k}' must be finite")))
    }
}

fn opt_num(args: &Value, k: &str) -> Res<Option<f64>> {
    match args.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => match v.as_f64() {
            Some(n) if n.is_finite() => Ok(Some(n)),
            _ => Err(invalid(format!("'{k}' must be a finite number"))),
        },
    }
}

fn timeout_arg(args: &Value, default_s: f64) -> Res<Duration> {
    let t = opt_num(args, "timeout")?.unwrap_or(default_s);
    if t < 0.0 {
        return Err(invalid("timeout must be a non-negative number of seconds"));
    }
    let duration = Duration::try_from_secs_f64(t).map_err(|_| invalid("timeout out of range"))?;
    Instant::now()
        .checked_add(duration)
        .ok_or_else(|| invalid("timeout out of range"))?;
    Ok(duration)
}

fn poll_interval(args: &Value) -> Duration {
    let ms = u(args, "_poll_ms")
        .unwrap_or(DEFAULT_POLL_MS)
        .clamp(5, 5000);
    Duration::from_millis(ms)
}

fn value_text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Bool(x) => x.to_string(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(x) = n.as_f64() {
                if x.fract() == 0.0 && x.abs() < 1e15 {
                    format!("{}", x as i64)
                } else {
                    x.to_string()
                }
            } else {
                n.to_string()
            }
        }
        Value::String(t) => t.clone(),
        other => other.to_string(),
    }
}

fn elapsed_ms(start: Instant) -> u64 {
    start.elapsed().as_millis() as u64
}

/// Typographic apostrophes and quotes that labels use where a script types ASCII ones
/// ("Don’t Save" vs "Don't Save").
const APOSTROPHES: &[char] = &['\u{2018}', '\u{2019}', '\u{201b}', '\u{02bc}', '\u{2032}'];
const DOUBLE_QUOTES: &[char] = &['\u{201c}', '\u{201d}', '\u{201f}', '\u{2033}'];

fn norm_text(t: &str) -> String {
    let t = t
        .replace('\u{2026}', "...")
        .replace('\u{a0}', " ")
        .replace('\u{fffc}', "")
        .replace(APOSTROPHES, "'")
        .replace(DOUBLE_QUOTES, "\"");
    t.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn text_eq(a: &str, b: &str) -> bool {
    norm_text(a) == norm_text(b)
}

/// The integer a decimal text spells, with or without zero decimals ("42", "-7", "42.00").
fn integer_text(text: &str) -> Option<i128> {
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    fraction
        .chars()
        .all(|c| c == '0')
        .then(|| whole.parse::<i128>().ok())
        .flatten()
}

/// Both texts are numbers of equal value ("42" and "42.0"): integers exactly, others up to
/// floating-point rounding noise (0.30000000000000004 for 0.3), two units in the last place.
fn numbers_equal(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim(), b.trim());
    if let (Some(x), Some(y)) = (integer_text(a), integer_text(b)) {
        return x == y;
    }
    match (a.parse::<f64>(), b.parse::<f64>()) {
        (Ok(x), Ok(y)) if x.is_finite() && y.is_finite() => {
            x == y
                || (x - y).abs() <= 4.0 * f64::EPSILON
                || (x.is_sign_negative() == y.is_sign_negative()
                    && x.to_bits().abs_diff(y.to_bits()) <= 2)
        }
        _ => false,
    }
}

/// Equality of a control's value with an expected value. With `numeric` the same number in
/// another spelling counts too: a slider or spin button formats its value itself (42 reads back
/// as "42.0"). A text field's value is text, where "01234" is not "1234".
fn value_eq(actual: &str, expected: &str, numeric: bool) -> bool {
    text_eq(actual, expected)
        || (numeric && numbers_equal(&norm_text(actual), &norm_text(expected)))
}

fn text_contains(hay: &str, needle: &str) -> bool {
    norm_text(hay)
        .to_lowercase()
        .contains(&norm_text(needle).to_lowercase())
}

// ---------------------------------------------------------------------------------------------
// Locator model (the wire recipe built by the facade)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
struct WinSel {
    app: Option<String>,
    title: Option<String>,
    contains: Option<String>,
    regex: Option<Regex>,
    id: Option<u64>,
    pid: Option<u32>,
    index: Option<i64>,
}

#[derive(Clone, Debug)]
enum Scope {
    Window(WinSel),
    Active,
    App(String),
    Pinned {
        pid: u32,
        id: u64,
    },
    Screen,
    Display(i64),
    Point {
        x: f64,
        y: f64,
        frame: Option<Value>,
    },
    Windows(Option<String>),
}

#[derive(Clone, Debug, Default, PartialEq)]
enum StepKind {
    #[default]
    Find,
    Dialog,
    Row,
    Where,
    Cell,
}

#[derive(Clone, Debug, Default)]
struct Step {
    kind: StepKind,
    role: Option<String>,
    name: Option<String>,
    id: Option<String>,
    contains: Option<String>,
    regex: Option<Regex>,
    value: Option<Value>,
    nth: Option<i64>,
    near: Option<(Vec<Step>, Option<f64>)>,
    key: Vec<(String, String)>,
    column: Option<String>,
    raw: Value,
}

#[derive(Clone, Debug)]
struct Locator {
    scope: Scope,
    path: Vec<Step>,
    optional: bool,
    raw: Value,
}

fn compile_regex(pattern: &str) -> Res<Regex> {
    Regex::new(pattern).map_err(|e| invalid(format!("invalid regex {pattern:?}: {e}")))
}

fn parse_scope(v: &Value) -> Res<Scope> {
    let kind = s(v, "kind").unwrap_or_default();
    match kind.as_str() {
        "window" => {
            let regex = match s(v, "regex") {
                Some(p) => Some(compile_regex(&p)?),
                None => None,
            };
            let sel = WinSel {
                app: s(v, "app"),
                title: s(v, "title"),
                contains: s(v, "contains"),
                regex,
                id: u(v, "id"),
                pid: u(v, "pid").map(|p| p as u32),
                index: v.get("index").and_then(Value::as_i64),
            };
            let empty = sel.app.is_none()
                && sel.title.is_none()
                && sel.contains.is_none()
                && sel.regex.is_none()
                && sel.id.is_none()
                && sel.pid.is_none();
            if empty {
                return Err(invalid(
                    "window() needs an app name, title=, contains=, regex=, id= or pid=",
                ));
            }
            Ok(Scope::Window(sel))
        }
        "active" => Ok(Scope::Active),
        "app" => Ok(Scope::App(
            s(v, "name").ok_or_else(|| invalid("app() needs a name"))?,
        )),
        "pinned" => {
            let pid = u(v, "pid").ok_or_else(|| invalid("pinned scope needs pid"))?;
            let id = u(v, "id").ok_or_else(|| invalid("pinned scope needs id"))?;
            Ok(Scope::Pinned {
                pid: pid as u32,
                id,
            })
        }
        "screen" => Ok(Scope::Screen),
        "display" => Ok(Scope::Display(
            v.get("index").and_then(Value::as_i64).unwrap_or(0),
        )),
        "point" => Ok(Scope::Point {
            x: f(v, "x").ok_or_else(|| invalid("point needs x"))?,
            y: f(v, "y").ok_or_else(|| invalid("point needs y"))?,
            frame: v.get("frame").filter(|fr| fr.is_object()).cloned(),
        }),
        "windows" => Ok(Scope::Windows(s(v, "app"))),
        other => Err(invalid(format!("unknown desktop scope kind {other:?}"))),
    }
}

fn parse_pairs(v: Option<&Value>, what: &str) -> Res<Vec<(String, String)>> {
    let Some(map) = v.and_then(Value::as_object) else {
        return Err(invalid(format!("{what} needs column=value pairs")));
    };
    if map.is_empty() {
        return Err(invalid(format!("{what} needs at least one column")));
    }
    Ok(map
        .iter()
        .map(|(k, val)| (k.clone(), value_text(val)))
        .collect())
}

fn parse_steps(v: Option<&Value>) -> Res<Vec<Step>> {
    let mut out = Vec::new();
    if let Some(items) = v.and_then(Value::as_array) {
        for item in items {
            out.push(parse_step(item)?);
        }
    }
    Ok(out)
}

fn parse_step(v: &Value) -> Res<Step> {
    let kind = match s(v, "kind").as_deref() {
        Some("find") | None => StepKind::Find,
        Some("dialog") => StepKind::Dialog,
        Some("row") => StepKind::Row,
        Some("where") => StepKind::Where,
        Some("cell") => StepKind::Cell,
        Some(other) => return Err(invalid(format!("unknown locator step {other:?}"))),
    };
    let regex = match s(v, "regex") {
        Some(p) => Some(compile_regex(&p)?),
        None => None,
    };
    let near = match v.get("near").filter(|n| n.is_object()) {
        Some(n) => Some((parse_steps(n.get("path"))?, f(n, "max"))),
        None => None,
    };
    let mut step = Step {
        kind: kind.clone(),
        role: s(v, "role"),
        name: s(v, "name"),
        id: s(v, "id"),
        contains: s(v, "contains"),
        regex,
        value: v.get("value").filter(|x| !x.is_null()).cloned(),
        nth: v.get("nth").and_then(Value::as_i64),
        near,
        key: Vec::new(),
        column: s(v, "column"),
        raw: v.clone(),
    };
    match kind {
        StepKind::Row => step.key = parse_pairs(v.get("key"), "row()")?,
        StepKind::Where => step.key = parse_pairs(v.get("fields"), "where()")?,
        StepKind::Cell => {
            if step.column.is_none() {
                return Err(invalid("cell() needs a column name"));
            }
        }
        _ => {}
    }
    Ok(step)
}

fn parse_locator(v: &Value) -> Res<Locator> {
    let scope = parse_scope(v.get("scope").unwrap_or(&Value::Null))?;
    let path = parse_steps(v.get("path"))?;
    Ok(Locator {
        scope,
        path,
        optional: b(v, "optional").unwrap_or(false),
        raw: v.clone(),
    })
}

fn describe_step(step: &Value) -> String {
    let kind = s(step, "kind").unwrap_or_else(|| "find".into());
    let head = match (kind.as_str(), s(step, "role")) {
        ("find", Some(role)) => role,
        _ => kind,
    };
    let mut parts = Vec::new();
    for key in ["name", "id", "contains", "regex", "column"] {
        if let Some(text) = s(step, key) {
            parts.push(format!("{key}={text:?}"));
        }
    }
    for key in ["key", "fields"] {
        if let Some(map) = step.get(key).and_then(Value::as_object) {
            for (col, val) in map {
                parts.push(format!("{col}={:?}", value_text(val)));
            }
        }
    }
    let mut out = format!("{head}({})", parts.join(", "));
    if let Some(n) = step.get("nth").and_then(Value::as_i64) {
        out.push_str(&format!(".nth({n})"));
    }
    out
}

fn describe_scope(scope: &Value) -> String {
    match s(scope, "kind").as_deref() {
        Some("window") => {
            let mut parts = Vec::new();
            for key in ["app", "title", "contains", "regex", "id", "pid", "index"] {
                if let Some(v) = scope.get(key).filter(|v| !v.is_null()) {
                    parts.push(format!("{key}={}", v));
                }
            }
            format!("window({})", parts.join(", "))
        }
        Some("pinned") => format!(
            "pinned({}, id={})",
            s(scope, "title")
                .or_else(|| s(scope, "app"))
                .unwrap_or_default(),
            u(scope, "id").unwrap_or(0)
        ),
        Some("app") => format!("app({:?})", s(scope, "name").unwrap_or_default()),
        Some("point") => format!(
            "point({}, {})",
            f(scope, "x").unwrap_or(0.0),
            f(scope, "y").unwrap_or(0.0)
        ),
        Some(kind) => format!("{kind}()"),
        None => "desktop".into(),
    }
}

/// Human description of a locator recipe, for errors and receipts.
fn describe_locator(v: Option<&Value>) -> String {
    let Some(v) = v.filter(|v| v.is_object()) else {
        return "desktop".into();
    };
    let mut out = describe_scope(v.get("scope").unwrap_or(&Value::Null));
    if let Some(path) = v.get("path").and_then(Value::as_array) {
        for step in path {
            out.push('.');
            out.push_str(&describe_step(step));
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Windows
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Rect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

impl Rect {
    fn center(&self) -> (f64, f64) {
        (self.x + self.w / 2.0, self.y + self.h / 2.0)
    }

    fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }

    fn inside(&self, outer: &Rect) -> bool {
        self.x >= outer.x - 1.0
            && self.y >= outer.y - 1.0
            && self.x + self.w <= outer.x + outer.w + 1.0
            && self.y + self.h <= outer.y + outer.h + 1.0
    }

    fn positive(&self) -> bool {
        self.w > 0.0 && self.h > 0.0
    }

    fn json(&self) -> Value {
        json!({"x": self.x, "y": self.y, "width": self.w, "height": self.h})
    }
}

fn rect_from(v: Option<&Value>) -> Option<Rect> {
    let v = v?;
    let x = f(v, "x")?;
    let y = f(v, "y")?;
    let w = f(v, "w").or_else(|| f(v, "width"))?;
    let h = f(v, "h").or_else(|| f(v, "height"))?;
    Some(Rect {
        x,
        y,
        w,
        h,
    })
}

#[derive(Clone, Debug, Default)]
struct Win {
    id: u64,
    pid: u32,
    app: String,
    title: String,
    bounds: Rect,
    on_screen: bool,
    minimized: bool,
    z: Option<i64>,
    kind: Option<String>,
}

impl Win {
    fn visible(&self) -> bool {
        self.on_screen && !self.minimized && self.bounds.w > 1.0 && self.bounds.h > 1.0
    }

    fn label(&self) -> String {
        if self.title.is_empty() {
            format!("{} (id {})", self.app, self.id)
        } else {
            format!("{} - {} (id {})", self.app, self.title, self.id)
        }
    }

    fn target(&self) -> Value {
        json!({"kind": "window", "pid": self.pid, "window_id": self.id})
    }

    fn pinned_scope(&self) -> Value {
        json!({"kind": "pinned", "pid": self.pid, "id": self.id, "app": self.app, "title": self.title})
    }

    fn summary(&self, active: bool) -> Value {
        json!({
            "id": self.id, "pid": self.pid, "app": self.app, "title": self.title,
            "bounds": self.bounds.json(), "on_screen": self.on_screen,
            "minimized": self.minimized, "active": active,
        })
    }
}

fn win_from(v: &Value) -> Option<Win> {
    Some(Win {
        id: u(v, "window_id")?,
        pid: u(v, "pid").unwrap_or(0) as u32,
        app: s(v, "app_name").unwrap_or_default(),
        title: s(v, "title").unwrap_or_default(),
        bounds: rect_from(v.get("bounds")).unwrap_or_default(),
        on_screen: b(v, "is_on_screen").unwrap_or(true),
        minimized: b(v, "minimized").unwrap_or(false),
        z: v.get("z_index").and_then(Value::as_i64),
        kind: s(v, "kind"),
    })
}

fn sort_front_to_back(wins: &mut [&Win]) {
    wins.sort_by(|a, b| match (a.z, b.z) {
        (Some(x), Some(y)) => y.cmp(&x),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    });
}

fn describe_sel(sel: &WinSel) -> String {
    let mut parts = Vec::new();
    if let Some(v) = &sel.app {
        parts.push(format!("{v:?}"));
    }
    if let Some(v) = &sel.title {
        parts.push(format!("title={v:?}"));
    }
    if let Some(v) = &sel.contains {
        parts.push(format!("contains={v:?}"));
    }
    if let Some(v) = &sel.regex {
        parts.push(format!("regex={:?}", v.as_str()));
    }
    if let Some(v) = sel.id {
        parts.push(format!("id={v}"));
    }
    if let Some(v) = sel.pid {
        parts.push(format!("pid={v}"));
    }
    format!("window({})", parts.join(", "))
}

fn list_labels(wins: &[&Win], limit: usize) -> String {
    if wins.is_empty() {
        return "none".into();
    }
    let mut labels: Vec<String> = wins
        .iter()
        .take(limit)
        .map(|w| format!("'{}'", w.label()))
        .collect();
    if wins.len() > limit {
        labels.push(format!("... {} more", wins.len() - limit));
    }
    labels.join(", ")
}

fn app_filter<'a>(wins: Vec<&'a Win>, app: &str) -> Vec<&'a Win> {
    let want = app.to_lowercase();
    let exact: Vec<&Win> = wins
        .iter()
        .copied()
        .filter(|w| w.app.to_lowercase() == want)
        .collect();
    if !exact.is_empty() {
        return exact;
    }
    wins.into_iter()
        .filter(|w| w.app.to_lowercase().contains(&want))
        .collect()
}

fn normal_windows(wins: &[Win]) -> Vec<&Win> {
    wins.iter()
        .filter(|w| w.kind.as_deref() != Some("window_sharing_indicator"))
        .collect()
}

fn pick_index<'a>(pool: &[&'a Win], index: i64) -> Option<&'a Win> {
    let n = pool.len() as i64;
    let i = if index < 0 { n + index } else { index };
    if i < 0 || i >= n {
        None
    } else {
        Some(pool[i as usize])
    }
}

fn select_window(wins: &[Win], sel: &WinSel) -> Res<Win> {
    let all = normal_windows(wins);
    let mut cands = all.clone();
    if let Some(id) = sel.id {
        cands.retain(|w| w.id == id);
    }
    if let Some(pid) = sel.pid {
        cands.retain(|w| w.pid == pid);
    }
    if let Some(app) = &sel.app {
        cands = app_filter(cands, app);
    }
    if let Some(t) = &sel.title {
        cands.retain(|w| text_eq(&w.title, t));
    }
    if let Some(c) = &sel.contains {
        cands.retain(|w| text_contains(&w.title, c));
    }
    if let Some(re) = &sel.regex {
        cands.retain(|w| re.is_match(&w.title));
    }
    let mut shown: Vec<&Win> = all.iter().copied().filter(|w| w.visible()).collect();
    sort_front_to_back(&mut shown);
    if cands.is_empty() {
        return Err(lookup(format!(
            "no window matches {}; open windows: {}",
            describe_sel(sel),
            list_labels(&shown, 12)
        )));
    }
    let mut visible: Vec<&Win> = cands.iter().copied().filter(|w| w.visible()).collect();
    sort_front_to_back(&mut visible);
    if let Some(index) = sel.index {
        let mut pool = if visible.is_empty() {
            cands.clone()
        } else {
            visible.clone()
        };
        sort_front_to_back(&mut pool);
        return pick_index(&pool, index).cloned().ok_or_else(|| {
            lookup(format!(
                "{} has {} matching windows; index {index} is out of range",
                describe_sel(sel),
                pool.len()
            ))
        });
    }
    match visible.len() {
        1 => Ok(visible[0].clone()),
        0 if cands.len() == 1 => Ok(cands[0].clone()),
        0 => Err(lookup(format!(
            "{} matches {} hidden or minimized windows: {}; add title=, id= or index=",
            describe_sel(sel),
            cands.len(),
            list_labels(&cands, 8)
        ))),
        n => Err(lookup(format!(
            "{} matches {n} windows: {}; add title=, contains=, id= or index=",
            describe_sel(sel),
            list_labels(&visible, 8)
        ))),
    }
}

fn pick_active(wins: &[Win], active_pids: &[u32]) -> Option<Win> {
    let mut vis: Vec<&Win> = normal_windows(wins)
        .into_iter()
        .filter(|w| w.visible())
        .collect();
    sort_front_to_back(&mut vis);
    if let Some(w) = vis.iter().find(|w| active_pids.contains(&w.pid)) {
        return Some((*w).clone());
    }
    match vis.first() {
        Some(w) if w.z.is_some() => Some((*w).clone()),
        _ => None,
    }
}

fn select_app_window(wins: &[Win], name: &str, active_pids: &[u32]) -> Res<Win> {
    let cands = app_filter(normal_windows(wins), name);
    if cands.is_empty() {
        let mut apps: Vec<String> = normal_windows(wins).iter().map(|w| w.app.clone()).collect();
        apps.sort();
        apps.dedup();
        return Err(lookup(format!(
            "no window of app {name:?}; apps with windows: {}",
            apps.join(", ")
        )));
    }
    let mut visible: Vec<&Win> = cands.iter().copied().filter(|w| w.visible()).collect();
    sort_front_to_back(&mut visible);
    if let Some(w) = visible.iter().find(|w| active_pids.contains(&w.pid)) {
        return Ok((*w).clone());
    }
    Ok(visible.first().copied().unwrap_or(cands[0]).clone())
}

// ---------------------------------------------------------------------------------------------
// Context, cache and Cua reads
// ---------------------------------------------------------------------------------------------

struct Ctx<'a> {
    d: &'a dyn Driver,
    receipts: &'a Receipts,
    chat: &'a str,
    poll: Duration,
    /// Decisions made on the caller's behalf (a hidden duplicate skipped, an unreadable
    /// value); an action's receipt carries them as warnings.
    notes: Mutex<Vec<String>>,
}

impl Ctx<'_> {
    fn note(&self, text: impl Into<String>) {
        let text = text.into();
        let mut notes = self.notes.lock().unwrap_or_else(|e| e.into_inner());
        if !notes.contains(&text) {
            notes.push(text);
        }
    }

    fn take_notes(&self) -> Vec<String> {
        std::mem::take(&mut *self.notes.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Read-only Cua call; errors mapped to Python classes.
    async fn call(&self, tool: &str, args: Value) -> Res<Value> {
        self.d
            .raw(tool, args)
            .await
            .map_err(|e| map_raw_error(tool, &e))
    }

    async fn pause(&self) {
        tokio::time::sleep(self.poll).await;
    }
}

/// Observations shared by one moment of an operation (one fetch per window).
#[derive(Default)]
struct Cache {
    windows: Option<Vec<Win>>,
    active: Option<Vec<u32>>,
    trees: HashMap<u64, Tree>,
}

async fn windows_cached(ctx: &Ctx<'_>, cache: &mut Cache) -> Res<Vec<Win>> {
    if let Some(wins) = &cache.windows {
        return Ok(wins.clone());
    }
    let data = ctx.call("list_windows", json!({})).await?;
    let wins: Vec<Win> = data
        .get("windows")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(win_from).collect())
        .unwrap_or_default();
    cache.windows = Some(wins.clone());
    Ok(wins)
}

async fn active_pids(ctx: &Ctx<'_>, cache: &mut Cache) -> Res<Vec<u32>> {
    if let Some(pids) = &cache.active {
        return Ok(pids.clone());
    }
    let data = ctx.call("list_apps", json!({})).await?;
    let pids: Vec<u32> = data
        .get("apps")
        .and_then(Value::as_array)
        .map(|apps| {
            apps.iter()
                .filter(|a| b(a, "active") == Some(true))
                .filter_map(|a| u(a, "pid"))
                .map(|p| p as u32)
                .collect()
        })
        .unwrap_or_default();
    cache.active = Some(pids.clone());
    Ok(pids)
}

async fn resolve_window(ctx: &Ctx<'_>, scope: &Scope, cache: &mut Cache) -> Res<Win> {
    match scope {
        Scope::Pinned { pid, id } => {
            let wins = windows_cached(ctx, cache).await?;
            wins.into_iter()
                .find(|w| w.id == *id && w.pid == *pid)
                .ok_or_else(|| {
                    lookup(format!(
                        "stale target: the pinned window {id} (pid {pid}) no longer exists"
                    ))
                })
        }
        Scope::Window(sel) => {
            let wins = windows_cached(ctx, cache).await?;
            select_window(&wins, sel)
        }
        Scope::Active => {
            let wins = windows_cached(ctx, cache).await?;
            let pids = active_pids(ctx, cache).await?;
            pick_active(&wins, &pids).ok_or_else(|| {
                lookup("cannot determine the focused window (no stacking or active-app information)")
            })
        }
        Scope::App(name) => {
            let wins = windows_cached(ctx, cache).await?;
            let pids = active_pids(ctx, cache).await?;
            select_app_window(&wins, name, &pids)
        }
        Scope::Screen | Scope::Display(_) => Err(invalid(
            "this operation needs a window or element; screen() supports capture, image feeds and points",
        )),
        Scope::Point { .. } => Err(invalid("this operation needs a window or element, not a point")),
        Scope::Windows(_) => Err(invalid("this operation needs one window")),
    }
}

// ---------------------------------------------------------------------------------------------
// Accessibility tree
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
struct Node {
    token: Option<String>,
    role: String,
    norm: String,
    label: Option<String>,
    value: Option<String>,
    automation_id: Option<String>,
    enabled: Option<bool>,
    selected: Option<bool>,
    actions: Vec<String>,
    frame: Option<Rect>,
    shot: Option<Rect>,
    parent: Option<usize>,
    depth: u64,
    actionable: bool,
    /// Listed but not on screen (scrolled away, a closed popover, another mode's panel).
    offscreen: bool,
    /// Keyboard focus, when the driver reports it.
    focused: Option<bool>,
}

#[derive(Clone, Debug, Default)]
struct Tree {
    win: Win,
    snapshot_id: Option<String>,
    nodes: Vec<Node>,
    complete: bool,
    truncated: bool,
    degraded: Option<String>,
    /// The walk spanned other windows of the process and this window's part could not be told
    /// apart: what it lacks is unknown, not absent.
    unproven: bool,
    capture_id: Option<String>,
    shot_size: Option<(f64, f64)>,
    images: Vec<Value>,
    state: Value,
    children: Vec<Vec<usize>>,
}

/// The driver's advisory for a listed element that is not on screen. It is appended to the
/// element's description, which is the label of a control without a name.
const OFFSCREEN_NOTE: &str =
    "off-screen: scroll it into view before a pixel action; element actions still reach it";

/// A label without the driver's off-screen advisory, and whether the advisory was present.
fn split_offscreen_note(label: Option<String>) -> (Option<String>, bool) {
    let Some(text) = label else {
        return (None, false);
    };
    match text.strip_suffix(OFFSCREEN_NOTE) {
        Some(head) => {
            let head = head.trim_end().trim_end_matches(';').trim_end();
            (Some(head.to_string()).filter(|h| !h.is_empty()), true)
        }
        None => (Some(text), false),
    }
}

fn node_from(v: &Value, actionable: bool) -> Node {
    let role = s(v, "role").unwrap_or_default();
    let (label, offscreen) = split_offscreen_note(s(v, "label").filter(|t| !t.trim().is_empty()));
    Node {
        token: if actionable {
            s(v, "element_token")
        } else {
            None
        },
        norm: norm_role(&role),
        role,
        label,
        value: s(v, "value"),
        automation_id: s(v, "automation_id"),
        enabled: b(v, "enabled"),
        selected: b(v, "selected"),
        actions: v
            .get("actions")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
        frame: rect_from(v.get("frame")),
        shot: rect_from(v.get("screenshot_frame")),
        parent: None,
        depth: u(v, "depth").unwrap_or(0),
        actionable,
        offscreen: offscreen || b(v, "offscreen") == Some(true),
        focused: b(v, "focused"),
    }
}

/// Roles of an accessibility top-level that stands for a native window.
fn is_window_role(norm: &str) -> bool {
    matches!(
        norm,
        "frame"
            | "window"
            | "dialog"
            | "alert"
            | "filechooser"
            | "colorchooser"
            | "fontchooser"
            | "standardwindow"
    )
}

/// How well an accessibility frame's name names a native window title: 2 when equal, 1 when one
/// is the other plus a " - " suffix (a browser profile, an application name), else 0.
fn title_match(label: &str, title: &str) -> u8 {
    let (label, title) = (norm_text(label), norm_text(title));
    if label.is_empty() || title.is_empty() {
        return 0;
    }
    if label == title {
        return 2;
    }
    let suffixed = |long: &str, short: &str| {
        long.strip_prefix(short).is_some_and(|rest| {
            [" - ", " — ", " – "]
                .iter()
                .any(|sep| rest.starts_with(sep))
        })
    };
    u8::from(suffixed(&label, &title) || suffixed(&title, &label))
}

/// Set by [`scope_state_to_window`] when it could not tell this window's part of the walk.
const OWNERSHIP_UNPROVEN: &str = "_window_ownership_unproven";

/// Drop the frames of other windows from a window's elements. AT-SPI publishes one tree per
/// process, and when the driver cannot tell which top-level renders the window it walks all of
/// them (`accessibility_window_scoped` false); a locator would then reach a control of another
/// window of the same app. A top-level is another window's when its name names another window of
/// the process better than this one; a walk the driver scoped to the window keeps a frame that
/// names this window as well as another. Unnamed top-levels (menus, popovers, alerts without a
/// title) stay. An application-wide walk with a frame that names this window and another equally,
/// or whose frames were all another window's, cannot be attributed at all: nothing of it is kept
/// and what it lacks is unknown, never proven absent. A driver that does not report the scope
/// walks one window.
fn scope_state_to_window(state: &mut Value, win: &Win, wins: &[Win]) {
    let Some(scoped) = b(state, "accessibility_window_scoped") else {
        return;
    };
    let siblings: Vec<&Win> = wins
        .iter()
        .filter(|w| w.pid == win.pid && w.id != win.id)
        .collect();
    if siblings.is_empty() {
        return;
    }
    let Some(elements) = state.get("elements").and_then(Value::as_array) else {
        return;
    };
    let present: HashSet<u64> = elements
        .iter()
        .filter_map(|e| u(e, "element_index"))
        .collect();
    let mut dropped: HashSet<u64> = HashSet::new();
    let mut names_target = false;
    let mut tied = false;
    for e in elements {
        let Some(index) = u(e, "element_index") else {
            continue;
        };
        let top = u(e, "parent_index").map_or(true, |p| !present.contains(&p));
        if !top || !is_window_role(&norm_role(&s(e, "role").unwrap_or_default())) {
            continue;
        }
        let label = s(e, "label").unwrap_or_default();
        let own = title_match(&label, &win.title);
        let other = siblings
            .iter()
            .map(|w| title_match(&label, &w.title))
            .max()
            .unwrap_or(0);
        if other > own {
            dropped.insert(index);
        } else if !scoped && other > 0 && other == own {
            tied = true;
        } else if own > 0 {
            names_target = true;
        }
    }
    let unattributable =
        tied || (!dropped.is_empty() && !names_target && !win.title.trim().is_empty());
    if unattributable {
        state["elements"] = json!([]);
        if state.get("observations").is_some() {
            state["observations"] = json!([]);
        }
        state["elements_complete"] = json!(false);
        state[OWNERSHIP_UNPROVEN] = json!(true);
        state["degraded_reason"] = json!(format!(
            "the accessibility tree of {} spans its other windows and the part of {:?} cannot be \
             told apart; its elements could not be read",
            win.app, win.title
        ));
        return;
    }
    if dropped.is_empty() {
        return;
    }
    let parents: HashMap<u64, u64> = elements
        .iter()
        .filter_map(|e| Some((u(e, "element_index")?, u(e, "parent_index")?)))
        .collect();
    let foreign = |start: Option<u64>| {
        let mut cursor = start;
        for _ in 0..=parents.len() {
            match cursor {
                Some(i) if dropped.contains(&i) => return true,
                Some(i) => cursor = parents.get(&i).copied(),
                None => return false,
            }
        }
        false
    };
    let keep_elements: Vec<Value> = elements
        .iter()
        .filter(|e| !foreign(u(e, "element_index")))
        .cloned()
        .collect();
    let keep_rows: Option<Vec<Value>> =
        state
            .get("observations")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter(|row| !foreign(u(row, "parent_index")))
                    .cloned()
                    .collect()
            });
    state["elements"] = Value::Array(keep_elements);
    if let Some(rows) = keep_rows {
        state["observations"] = Value::Array(rows);
    }
}
fn build_tree(win: Win, mut state: Value) -> Tree {
    let images = match state.as_object_mut().and_then(|m| m.remove("images")) {
        Some(Value::Array(items)) => items,
        _ => Vec::new(),
    };
    let mut nodes: Vec<Node> = Vec::new();
    let mut by_index: HashMap<u64, usize> = HashMap::new();
    let elements = state
        .get("elements")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for el in &elements {
        if let Some(index) = u(el, "element_index") {
            by_index.insert(index, nodes.len());
        }
        nodes.push(node_from(el, true));
    }
    for (i, el) in elements.iter().enumerate() {
        nodes[i].parent = u(el, "parent_index")
            .and_then(|p| by_index.get(&p).copied())
            .filter(|p| *p != i);
    }
    if let Some(rows) = state.get("observations").and_then(Value::as_array) {
        for row in rows {
            let mut node = node_from(row, false);
            node.parent = u(row, "parent_index").and_then(|p| by_index.get(&p).copied());
            nodes.push(node);
        }
    }
    let truncated = b(&state, "truncated").unwrap_or(false)
        || b(&state, "observations_truncated").unwrap_or(false);
    let complete = b(&state, "elements_complete").unwrap_or(!truncated) && !truncated;
    let shot_size = match (
        f(&state, "screenshot_width"),
        f(&state, "screenshot_height"),
    ) {
        (Some(w), Some(h)) => Some((w, h)),
        _ => None,
    };
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); nodes.len()];
    for (i, node) in nodes.iter().enumerate() {
        if let Some(p) = node.parent {
            children[p].push(i);
        }
    }
    Tree {
        children,
        snapshot_id: s(&state, "snapshot_id"),
        complete,
        truncated,
        degraded: s(&state, "degraded_reason").or_else(|| {
            b(&state, "degraded")
                .filter(|d| *d)
                .map(|_| "degraded".to_string())
        }),
        unproven: b(&state, OWNERSHIP_UNPROVEN).unwrap_or(false),
        capture_id: s(&state, "capture_id"),
        shot_size,
        images,
        nodes,
        win,
        state,
    }
}

fn norm_role(role: &str) -> String {
    let trimmed = role.trim();
    let base = match trimmed.strip_prefix("AX") {
        Some(rest) if !rest.is_empty() => rest,
        _ => trimmed,
    };
    base.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Normalized native roles of a semantic category (AT-SPI, AX and UIA spellings).
fn category(key: &str) -> Option<&'static [&'static str]> {
    let roles: &'static [&'static str] = match key {
        "button" => &[
            "button",
            "pushbutton",
            "togglebutton",
            "menubutton",
            "splitbutton",
            "imagebutton",
            "defaultbutton",
            "pushbuttonmenu",
        ],
        "field" => &[
            "text",
            "entry",
            "textfield",
            "textarea",
            "edit",
            "passwordtext",
            "password",
            "securetextfield",
            "searchfield",
            "spinbutton",
            "spinner",
            "editabletext",
            "textbox",
            "editbar",
        ],
        "tab" => &["pagetab", "tab", "tabitem"],
        "combo" => &["combobox", "popupbutton", "dropdown", "dropdownbutton"],
        "checkbox" => &[
            "checkbox",
            "checkmenuitem",
            "togglebutton",
            "switch",
            "toggleswitch",
        ],
        "radio" => &["radiobutton", "radiomenuitem"],
        "group" => &[
            "group",
            "panel",
            "filler",
            "pane",
            "section",
            "form",
            "grouping",
            "groupbox",
            "region",
            "landmark",
            "box",
            "splitgroup",
        ],
        "table" => &[
            "table",
            "treetable",
            "grid",
            "datagrid",
            "tree",
            "outline",
            "list",
            "listbox",
            "treegrid",
            "listview",
        ],
        "list" => &[
            "list",
            "listbox",
            "listview",
            "tree",
            "outline",
            "treetable",
        ],
        "row" => &[
            "tablerow",
            "row",
            "listitem",
            "treeitem",
            "dataitem",
            "outlinerow",
        ],
        "cell" => &["tablecell", "cell", "gridcell"],
        "header" => &[
            "tablecolumnheader",
            "columnheader",
            "headeritem",
            "header",
            "tableheader",
        ],
        "item" => &[
            "listitem",
            "treeitem",
            "menuitem",
            "tablerow",
            "row",
            "cell",
            "tablecell",
            "option",
            "dataitem",
            "radiomenuitem",
            "checkmenuitem",
            "gridcell",
        ],
        "link" => &["link", "hyperlink"],
        "menu_item" => &["menuitem", "checkmenuitem", "radiomenuitem", "menubaritem"],
        "menu" => &["menu", "menubar", "popupmenu", "contextmenu"],
        "image" => &["image", "icon", "graphic", "img"],
        "slider" => &["slider", "dial"],
        "dialog" => &[
            "dialog",
            "alert",
            "sheet",
            "filechooser",
            "colorchooser",
            "fontchooser",
            "alertdialog",
            "systemdialog",
        ],
        "window" => &["window", "frame"],
        "toggle" => &[
            "checkbox",
            "checkmenuitem",
            "togglebutton",
            "switch",
            "toggleswitch",
            "radiobutton",
            "radiomenuitem",
        ],
        "formfield" => &[
            "text",
            "entry",
            "textfield",
            "textarea",
            "edit",
            "passwordtext",
            "password",
            "securetextfield",
            "searchfield",
            "spinbutton",
            "spinner",
            "editabletext",
            "textbox",
            "editbar",
            "combobox",
            "popupbutton",
            "dropdown",
            "dropdownbutton",
            "slider",
            "dial",
        ],
        "scroll" => &["scrollpane", "scrollarea", "viewport", "scrollbar"],
        _ => return None,
    };
    Some(roles)
}

const CATEGORY_KEYS: &[&str] = &[
    "button",
    "field",
    "tab",
    "combo",
    "checkbox",
    "radio",
    "group",
    "table",
    "list",
    "row",
    "cell",
    "header",
    "item",
    "link",
    "menu_item",
    "menu",
    "image",
    "slider",
    "dialog",
    "window",
];

fn category_key(role: &str) -> String {
    role.trim().to_lowercase().replace([' ', '-'], "_")
}

fn in_category(node: &Node, key: &str) -> bool {
    category(key).is_some_and(|roles| roles.contains(&node.norm.as_str()))
}

/// A control whose value is a number it formats itself (a slider, a spin button, a progress bar).
fn holds_number(node: &Node) -> bool {
    in_category(node, "slider")
        || matches!(
            node.norm.as_str(),
            "spinbutton"
                | "spinner"
                | "incrementor"
                | "scrollbar"
                | "progressbar"
                | "progressindicator"
                | "levelindicator"
        )
}

fn kinds_of(node: &Node) -> Vec<&'static str> {
    CATEGORY_KEYS
        .iter()
        .copied()
        .filter(|k| in_category(node, k))
        .collect()
}

fn parent_of(tree: &Tree, i: usize) -> Option<usize> {
    tree.nodes.get(i).and_then(|n| n.parent)
}

fn is_descendant(tree: &Tree, i: usize, ancestor: usize) -> bool {
    let mut cur = parent_of(tree, i);
    let mut steps = 0;
    while let Some(p) = cur {
        if p == ancestor {
            return true;
        }
        steps += 1;
        if steps > ANCESTOR_LIMIT {
            return false;
        }
        cur = parent_of(tree, p);
    }
    false
}

fn role_matches(tree: &Tree, i: usize, role: &str) -> bool {
    let node = &tree.nodes[i];
    let key = category_key(role);
    if key == "tab" && node.norm == "radiobutton" {
        let mut cur = parent_of(tree, i);
        let mut steps = 0;
        while let Some(p) = cur {
            if ["tabgroup", "pagetablist", "tablist"].contains(&tree.nodes[p].norm.as_str()) {
                return true;
            }
            steps += 1;
            if steps > ANCESTOR_LIMIT {
                break;
            }
            cur = parent_of(tree, p);
        }
        return false;
    }
    match category(&key) {
        Some(roles) => roles.contains(&node.norm.as_str()),
        None => node.norm == norm_role(role),
    }
}

// ---------------------------------------------------------------------------------------------
// Path matching
// ---------------------------------------------------------------------------------------------

/// A search scope inside one tree: the union of the subtrees of `nodes` (whole tree when empty).
#[derive(Clone, Debug, Default)]
struct Unit {
    nodes: Vec<usize>,
    inclusive: bool,
    row: Option<RowRef>,
}

#[derive(Clone, Debug)]
struct RowRef {
    headers: Vec<String>,
    cells: Vec<Option<usize>>,
}

impl Unit {
    fn whole() -> Self {
        Unit::default()
    }

    fn node(i: usize) -> Self {
        Unit {
            nodes: vec![i],
            inclusive: false,
            row: None,
        }
    }

    fn anchor(&self) -> Option<usize> {
        self.nodes.first().copied()
    }
}

fn names_of<'a>(node: &'a Node, text_mode: bool) -> Vec<&'a str> {
    let mut out = Vec::new();
    if let Some(label) = node.label.as_deref() {
        out.push(label);
    }
    if text_mode {
        if let Some(value) = node.value.as_deref().filter(|v| !v.trim().is_empty()) {
            out.push(value);
        }
    }
    out
}

fn node_matches(tree: &Tree, i: usize, step: &Step) -> bool {
    let node = &tree.nodes[i];
    let text_mode = step.role.as_deref().map(category_key).as_deref() == Some("text");
    if let Some(role) = &step.role {
        if !text_mode && !role_matches(tree, i, role) {
            return false;
        }
    }
    let names = names_of(node, text_mode);
    if text_mode && names.is_empty() {
        return false;
    }
    if let Some(name) = &step.name {
        if !names.iter().any(|t| text_eq(t, name)) {
            return false;
        }
    }
    if let Some(needle) = &step.contains {
        if !names.iter().any(|t| text_contains(t, needle)) {
            return false;
        }
    }
    if let Some(re) = &step.regex {
        if !names.iter().any(|t| re.is_match(t)) {
            return false;
        }
    }
    if let Some(id) = &step.id {
        if node.automation_id.as_deref() != Some(id.as_str()) {
            return false;
        }
    }
    if let Some(expected) = &step.value {
        let numeric = holds_number(node) || expected.is_number();
        if !value_eq(
            node.value.as_deref().unwrap_or(""),
            &value_text(expected),
            numeric,
        ) {
            return false;
        }
    }
    true
}

fn apply_nth(found: Vec<usize>, nth: Option<i64>) -> Vec<usize> {
    match nth {
        None => found,
        Some(k) => {
            let n = found.len() as i64;
            let i = if k < 0 { n + k } else { k };
            if i < 0 || i >= n {
                Vec::new()
            } else {
                vec![found[i as usize]]
            }
        }
    }
}

fn center_of(node: &Node) -> Option<(f64, f64)> {
    node.frame.filter(|r| r.positive()).map(|r| r.center())
}

fn unit_candidates(tree: &Tree, unit: &Unit) -> Vec<usize> {
    if unit.nodes.is_empty() {
        return (0..tree.nodes.len()).collect();
    }
    let mut out = Vec::new();
    for &scope in &unit.nodes {
        if unit.inclusive {
            out.push(scope);
        }
        out.extend(descendants(tree, scope));
    }
    out.sort_unstable();
    out.dedup();
    out
}

fn find_in_units(tree: &Tree, units: &[Unit], step: &Step) -> Vec<usize> {
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    for unit in units {
        for i in unit_candidates(tree, unit) {
            if node_matches(tree, i, step) && seen.insert(i) {
                found.push(i);
            }
        }
    }
    found.sort_unstable();
    let text_mode = step.role.as_deref().map(category_key).as_deref() == Some("text");
    if text_mode && found.len() > 1 {
        // A label inside a matching control is the same visible text: keep the outermost match.
        let all = found.clone();
        found.retain(|&i| !all.iter().any(|&a| a != i && is_descendant(tree, i, a)));
    }
    found
}

/// The element holding a table's column headers and cells when the toolkit lists no table object
/// (GTK3 tree views under a plain pane): the nearest common ancestor of the column headers in
/// `unit`, when it also holds cells.
fn virtual_table(tree: &Tree, unit: &Unit) -> Option<usize> {
    let headers: Vec<usize> = unit_candidates(tree, unit)
        .into_iter()
        .filter(|&i| in_category(&tree.nodes[i], "header"))
        .collect();
    let first = *headers.first()?;
    if headers
        .iter()
        .any(|&h| parent_of(tree, h) != parent_of(tree, first))
    {
        // Headers under different parents are several tables; none of them is "the" table.
        return None;
    }
    let mut cursor = parent_of(tree, first);
    for _ in 0..ANCESTOR_LIMIT {
        let candidate = cursor?;
        let in_unit = unit.nodes.is_empty()
            || unit
                .nodes
                .iter()
                .any(|&s| s == candidate || is_descendant(tree, candidate, s));
        if !in_unit {
            return None;
        }
        if headers.iter().all(|&h| is_descendant(tree, h, candidate))
            && descendants(tree, candidate)
                .into_iter()
                .any(|i| in_category(&tree.nodes[i], "cell"))
        {
            return Some(candidate);
        }
        cursor = parent_of(tree, candidate);
    }
    None
}

fn is_unnamed_table_step(step: &Step) -> bool {
    step.role.as_deref().map(category_key).as_deref() == Some("table")
        && step.name.is_none()
        && step.contains.is_none()
        && step.regex.is_none()
        && step.id.is_none()
        && step.value.is_none()
}

fn apply_find(tree: &Tree, units: &[Unit], step: &Step) -> Res<Vec<Unit>> {
    let mut found = find_in_units(tree, units, step);
    if found.is_empty() && is_unnamed_table_step(step) {
        found = units
            .iter()
            .filter_map(|u| virtual_table(tree, u))
            .collect();
        found.sort_unstable();
        found.dedup();
    }
    if let Some((anchor_path, max)) = &step.near {
        let anchors = resolve_steps(tree, vec![Unit::whole()], anchor_path)?;
        let anchor = match anchors.as_slice() {
            [one] => one.anchor(),
            [] => return Err(lookup("near(): the anchor was not found")),
            _ => return Err(lookup("near(): the anchor matches several elements")),
        };
        let origin = anchor.and_then(|a| center_of(&tree.nodes[a]));
        let Some((ax, ay)) = origin else {
            return Err(lookup("near(): the anchor has no on-screen bounds"));
        };
        let mut scored: Vec<(f64, usize)> = found
            .iter()
            .filter(|&&i| Some(i) != anchor)
            .filter_map(|&i| {
                center_of(&tree.nodes[i])
                    .map(|(x, y)| (((x - ax).powi(2) + (y - ay).powi(2)).sqrt(), i))
            })
            .filter(|(d, _)| max.map_or(true, |m| *d <= m))
            .collect();
        scored.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        found = match step.nth {
            Some(_) => scored.into_iter().map(|(_, i)| i).collect(),
            None => scored.into_iter().take(1).map(|(_, i)| i).collect(),
        };
    }
    Ok(apply_nth(found, step.nth)
        .into_iter()
        .map(Unit::node)
        .collect())
}

fn apply_dialog(tree: &Tree, units: &[Unit], step: &Step) -> Vec<Unit> {
    let mut found: Vec<usize> = Vec::new();
    for unit in units {
        for i in unit_candidates(tree, unit) {
            let node = &tree.nodes[i];
            if !in_category(node, "dialog") || found.contains(&i) {
                continue;
            }
            let label = node.label.as_deref().unwrap_or("");
            let name_ok = step.name.as_deref().map_or(true, |n| text_eq(label, n));
            let contains_ok = step
                .contains
                .as_deref()
                .map_or(true, |c| text_contains(label, c));
            if name_ok && contains_ok {
                found.push(i);
            }
        }
    }
    apply_nth(found, step.nth)
        .into_iter()
        .map(Unit::node)
        .collect()
}

fn resolve_steps(tree: &Tree, start: Vec<Unit>, steps: &[Step]) -> Res<Vec<Unit>> {
    let mut units = start;
    for step in steps {
        units = apply_step(tree, &units, step)?;
        if units.is_empty() {
            break;
        }
    }
    Ok(units)
}

fn apply_step(tree: &Tree, units: &[Unit], step: &Step) -> Res<Vec<Unit>> {
    match step.kind {
        StepKind::Find => apply_find(tree, units, step),
        StepKind::Dialog => Ok(apply_dialog(tree, units, step)),
        StepKind::Row | StepKind::Where => apply_rows(tree, units, step),
        StepKind::Cell => apply_cell(units, step),
    }
}

// ---------------------------------------------------------------------------------------------
// Tables
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct TRow {
    node: Option<usize>,
    cells: Vec<Option<usize>>,
    texts: Vec<String>,
}

#[derive(Clone, Debug)]
struct TableModel {
    table: usize,
    headers: Vec<String>,
    rows: Vec<TRow>,
}

/// Visible text of a node: its value, else its label, else the text below it.
fn node_text(tree: &Tree, i: usize) -> String {
    let node = &tree.nodes[i];
    if let Some(v) = node.value.as_deref().filter(|v| !v.trim().is_empty()) {
        return norm_text(v);
    }
    if let Some(l) = node.label.as_deref() {
        return norm_text(l);
    }
    let mut parts = Vec::new();
    for j in descendants(tree, i) {
        {
            let child = &tree.nodes[j];
            let text = child
                .value
                .as_deref()
                .filter(|v| !v.trim().is_empty())
                .or(child.label.as_deref());
            if let Some(t) = text {
                let t = norm_text(t);
                if !t.is_empty() && !parts.contains(&t) {
                    parts.push(t);
                }
            }
        }
    }
    parts.join(" ")
}

fn nearest_row(tree: &Tree, i: usize, table: usize) -> Option<usize> {
    let mut cur = parent_of(tree, i);
    let mut steps = 0;
    while let Some(p) = cur {
        if p == table {
            return None;
        }
        if in_category(&tree.nodes[p], "row") {
            return Some(p);
        }
        steps += 1;
        if steps > ANCESTOR_LIMIT {
            return None;
        }
        cur = parent_of(tree, p);
    }
    None
}

fn column_of(tree: &Tree, cell: usize, header_frames: &[Option<Rect>], position: usize) -> usize {
    let center = center_of(&tree.nodes[cell]);
    let all_framed = !header_frames.is_empty() && header_frames.iter().all(|h| h.is_some());
    if let (Some((cx, _)), true) = (center, all_framed) {
        let mut best = 0;
        let mut best_d = f64::MAX;
        for (k, frame) in header_frames.iter().enumerate() {
            let r = frame.unwrap_or_default();
            if cx >= r.x && cx < r.x + r.w {
                return k;
            }
            let d = (r.center().0 - cx).abs();
            if d < best_d {
                best_d = d;
                best = k;
            }
        }
        return best;
    }
    position
}

/// Nodes below `i` in walk order (preorder over the parent links).
fn descendants(tree: &Tree, i: usize) -> Vec<usize> {
    let mut out = Vec::new();
    let mut stack: Vec<usize> = tree.children.get(i).cloned().unwrap_or_default();
    stack.reverse();
    let mut seen = HashSet::new();
    while let Some(n) = stack.pop() {
        if !seen.insert(n) {
            continue;
        }
        out.push(n);
        if let Some(kids) = tree.children.get(n) {
            for &k in kids.iter().rev() {
                stack.push(k);
            }
        }
    }
    out
}

fn make_row(
    tree: &Tree,
    node: Option<usize>,
    cells: &[usize],
    header_frames: &[Option<Rect>],
    columns: usize,
) -> TRow {
    let width = columns.max(cells.len()).max(1);
    let mut slots: Vec<Option<usize>> = vec![None; width];
    for (pos, &cell) in cells.iter().enumerate() {
        let mut k = column_of(tree, cell, header_frames, pos);
        if k >= width {
            k = width - 1;
        }
        if slots[k].is_some() {
            // Two cells under one header: keep document order in the next free slot.
            if let Some(free) = (k..width).find(|j| slots[*j].is_none()) {
                k = free;
            }
        }
        if slots[k].is_none() {
            slots[k] = Some(cell);
        }
    }
    let texts = slots
        .iter()
        .map(|c| c.map(|i| node_text(tree, i)).unwrap_or_default())
        .collect();
    TRow {
        node,
        cells: slots,
        texts,
    }
}

fn table_model(tree: &Tree, table: usize) -> TableModel {
    let desc = descendants(tree, table);
    let mut header_idx: Vec<usize> = desc
        .iter()
        .copied()
        .filter(|&i| in_category(&tree.nodes[i], "header"))
        .collect();
    let headers_framed = header_idx.iter().all(|&i| tree.nodes[i].frame.is_some());
    if headers_framed {
        header_idx.sort_by(|a, b| {
            let ax = tree.nodes[*a].frame.unwrap_or_default().x;
            let bx = tree.nodes[*b].frame.unwrap_or_default().x;
            ax.partial_cmp(&bx).unwrap_or(std::cmp::Ordering::Equal)
        });
    }
    let headers: Vec<String> = header_idx.iter().map(|&i| node_text(tree, i)).collect();
    let header_frames: Vec<Option<Rect>> =
        header_idx.iter().map(|&i| tree.nodes[i].frame).collect();
    let columns = headers.len();
    let row_nodes: Vec<usize> = desc
        .iter()
        .copied()
        .filter(|&i| in_category(&tree.nodes[i], "row") && !in_category(&tree.nodes[i], "header"))
        .collect();
    let mut rows = Vec::new();
    if !row_nodes.is_empty() {
        for &r in &row_nodes {
            let cells: Vec<usize> = descendants(tree, r)
                .into_iter()
                .filter(|&i| {
                    in_category(&tree.nodes[i], "cell") && nearest_row(tree, i, table) == Some(r)
                })
                .collect();
            if cells.is_empty() {
                let header_row = descendants(tree, r)
                    .into_iter()
                    .any(|i| in_category(&tree.nodes[i], "header"));
                if !header_row {
                    rows.push(make_row(tree, Some(r), &[r], &[], 1));
                }
            } else {
                rows.push(make_row(tree, Some(r), &cells, &header_frames, columns));
            }
        }
    } else {
        let cells: Vec<usize> = desc
            .iter()
            .copied()
            .filter(|&i| in_category(&tree.nodes[i], "cell"))
            .collect();
        for group in group_cells(tree, &cells, columns) {
            rows.push(make_row(tree, None, &group, &header_frames, columns));
        }
    }
    TableModel {
        table,
        headers,
        rows,
    }
}

/// Cells of a table without row objects, grouped into visual rows.
fn group_cells(tree: &Tree, cells: &[usize], columns: usize) -> Vec<Vec<usize>> {
    let framed: Vec<(usize, Rect)> = cells
        .iter()
        .filter_map(|&c| tree.nodes[c].frame.filter(|r| r.positive()).map(|r| (c, r)))
        .collect();
    if !cells.is_empty() && framed.len() == cells.len() {
        let mut heights: Vec<f64> = framed.iter().map(|(_, r)| r.h).collect();
        heights.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let tolerance = (heights[heights.len() / 2] / 2.0).max(1.0);
        let mut sorted = framed;
        sorted.sort_by(|a, b| {
            let (ay, by) = (a.1.center().1, b.1.center().1);
            ay.partial_cmp(&by)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(
                    a.1.x
                        .partial_cmp(&b.1.x)
                        .unwrap_or(std::cmp::Ordering::Equal),
                )
        });
        let mut groups: Vec<Vec<(usize, Rect)>> = Vec::new();
        for item in sorted {
            let same_row = groups
                .last()
                .and_then(|g| g.first())
                .is_some_and(|first| (first.1.center().1 - item.1.center().1).abs() <= tolerance);
            if same_row {
                if let Some(g) = groups.last_mut() {
                    g.push(item);
                }
            } else {
                groups.push(vec![item]);
            }
        }
        return groups
            .into_iter()
            .map(|mut g| {
                g.sort_by(|a, b| {
                    a.1.x
                        .partial_cmp(&b.1.x)
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
                g.into_iter().map(|(c, _)| c).collect()
            })
            .collect();
    }
    if columns > 0 {
        return cells.chunks(columns).map(|c| c.to_vec()).collect();
    }
    cells.iter().map(|&c| vec![c]).collect()
}

fn column_names(model: &TableModel) -> Vec<String> {
    let width = model
        .rows
        .iter()
        .map(|r| r.texts.len())
        .max()
        .unwrap_or(0)
        .max(model.headers.len());
    (0..width)
        .map(|k| match model.headers.get(k) {
            Some(h) if !h.is_empty() => h.clone(),
            _ => format!("col{}", k + 1),
        })
        .collect()
}

fn column_index(names: &[String], column: &str) -> Option<usize> {
    let mut hits = names
        .iter()
        .enumerate()
        .filter(|(_, name)| text_eq(name, column));
    let (index, _) = hits.next()?;
    hits.next().is_none().then_some(index)
}

fn row_ref(model: &TableModel, row: &TRow) -> RowRef {
    RowRef {
        headers: column_names(model),
        cells: row.cells.clone(),
    }
}

fn row_matches(names: &[String], row: &TRow, pairs: &[(String, String)]) -> Res<bool> {
    for (col, want) in pairs {
        let k = column_index(names, col).ok_or_else(|| {
            lookup(format!(
                "column {col:?} not found; columns: {}",
                names.join(", ")
            ))
        })?;
        let have = row.texts.get(k).map(String::as_str).unwrap_or("");
        if !text_eq(have, want) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The table a row/where step applies to: the unit itself, or the single table inside it.
fn table_of(tree: &Tree, unit: &Unit) -> Res<usize> {
    if let Some(a) = unit.anchor() {
        if in_category(&tree.nodes[a], "table") && unit.row.is_none() {
            return Ok(a);
        }
    }
    let mut tables: Vec<usize> = unit_candidates(tree, unit)
        .into_iter()
        .filter(|&i| in_category(&tree.nodes[i], "table"))
        .filter(|&i| !unit.nodes.contains(&i))
        .collect();
    if tables.is_empty() {
        if let Some(a) = unit.anchor().filter(|_| unit.row.is_none()) {
            if virtual_table(tree, &Unit::node(a)) == Some(a) {
                return Ok(a);
            }
        }
        tables.extend(virtual_table(tree, unit));
    }
    let outer: Vec<usize> = tables
        .iter()
        .copied()
        .filter(|&t| !tables.iter().any(|&o| o != t && is_descendant(tree, t, o)))
        .collect();
    match outer.as_slice() {
        [one] => Ok(*one),
        [] => Err(lookup(
            "no table found for row()/where() here; address it with .table(name)",
        )),
        _ => Err(lookup(format!(
            "row()/where() is ambiguous: {} tables here; address one with .table(name)",
            outer.len()
        ))),
    }
}

fn apply_rows(tree: &Tree, units: &[Unit], step: &Step) -> Res<Vec<Unit>> {
    let mut out = Vec::new();
    for unit in units {
        let table = table_of(tree, unit)?;
        let model = table_model(tree, table);
        let names = column_names(&model);
        let mut matched = Vec::new();
        for row in &model.rows {
            if row_matches(&names, row, &step.key)? {
                matched.push(row.clone());
            }
        }
        let picked: Vec<TRow> = match step.nth {
            None => matched,
            Some(k) => {
                let n = matched.len() as i64;
                let i = if k < 0 { n + k } else { k };
                if i < 0 || i >= n {
                    Vec::new()
                } else {
                    vec![matched[i as usize].clone()]
                }
            }
        };
        for row in picked {
            let (nodes, inclusive) = match row.node {
                Some(n) => (vec![n], false),
                None => (row.cells.iter().flatten().copied().collect(), true),
            };
            out.push(Unit {
                nodes,
                inclusive,
                row: Some(row_ref(&model, &row)),
            });
        }
    }
    Ok(out)
}

fn apply_cell(units: &[Unit], step: &Step) -> Res<Vec<Unit>> {
    let column = step.column.clone().unwrap_or_default();
    let mut out = Vec::new();
    for unit in units {
        let row = unit.row.as_ref().ok_or_else(|| {
            invalid("cell() needs a row scope: table.row(...) or table.where(...)")
        })?;
        let k = column_index(&row.headers, &column).ok_or_else(|| {
            lookup(format!(
                "column {column:?} not found; columns: {}",
                row.headers.join(", ")
            ))
        })?;
        if let Some(Some(cell)) = row.cells.get(k) {
            out.push(Unit {
                nodes: vec![*cell],
                inclusive: true,
                row: None,
            });
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Observation and resolution
// ---------------------------------------------------------------------------------------------

/// Read the window's accessibility tree (and a screenshot when `shot`), reusing this moment's
/// read. A screenshot read replaces the cached one because it renews element tokens.
async fn fetch_tree(ctx: &Ctx<'_>, win: &Win, shot: bool, cache: &mut Cache) -> Res<Tree> {
    if let Some(tree) = cache.trees.get(&win.id) {
        if !shot || tree.shot_size.is_some() {
            return Ok(tree.clone());
        }
    }
    let mut args = json!({
        "pid": win.pid,
        "window_id": win.id,
        "tree_format": "elements",
        "include_accessibility_tree": true,
        "include_screenshot": shot,
        "max_elements": MAX_ELEMENTS,
        "timeout_ms": WALK_TIMEOUT_MS,
    });
    if shot {
        args["max_image_dimension"] = json!(SHOT_MAX_DIMENSION);
    }
    let mut state = ctx.call("get_window_state", args).await?;
    if u(&state, "window_id").is_some_and(|id| id != win.id)
        || u(&state, "pid").is_some_and(|pid| pid != u64::from(win.pid))
    {
        return Err(lookup(
            "stale target: the snapshot belongs to a different window",
        ));
    }
    scope_to_window(ctx, &mut state, win, cache).await?;
    let tree = build_tree(win.clone(), state);
    cache.trees.insert(win.id, tree.clone());
    Ok(tree)
}

/// [`scope_state_to_window`] against the current window list. A window list that cannot be read
/// leaves the elements as the driver scoped them.
async fn scope_to_window(
    ctx: &Ctx<'_>,
    state: &mut Value,
    win: &Win,
    cache: &mut Cache,
) -> Res<()> {
    match windows_cached(ctx, cache).await {
        Ok(wins) => scope_state_to_window(state, win, &wins),
        Err(e) if fatal(&e) => return Err(e),
        Err(_) => {}
    }
    Ok(())
}

struct Resolved {
    win: Win,
    tree: Option<Tree>,
    units: Vec<Unit>,
    failure: Option<String>,
}

impl Resolved {
    fn tree(&self) -> Res<&Tree> {
        self.tree
            .as_ref()
            .ok_or_else(|| runtime("internal: the window tree was not read"))
    }
}

/// Another window of the same process acting as the dialog (separate dialog windows).
async fn dialog_window(
    ctx: &Ctx<'_>,
    win: &Win,
    step: &Step,
    cache: &mut Cache,
) -> Res<Option<Win>> {
    let wins = windows_cached(ctx, cache).await?;
    let mut cands: Vec<&Win> = normal_windows(&wins)
        .into_iter()
        .filter(|w| w.pid == win.pid && w.id != win.id && w.visible())
        .filter(|w| step.name.as_deref().map_or(true, |n| text_eq(&w.title, n)))
        .filter(|w| {
            step.contains
                .as_deref()
                .map_or(true, |c| text_contains(&w.title, c))
        })
        .collect();
    sort_front_to_back(&mut cands);
    if let Some(k) = step.nth {
        return Ok(pick_index(&cands, k).cloned());
    }
    match cands.len() {
        0 => Ok(None),
        1 => Ok(Some(cands[0].clone())),
        n => Err(lookup(format!(
            "dialog() matches {n} windows of {}: {}; name the dialog",
            win.app,
            list_labels(&cands, 6)
        ))),
    }
}

fn describe_failure(tree: &Tree, units: &[Unit], step: &Step) -> String {
    let wanted = describe_step(&step.raw);
    let mut hint = String::new();
    if step.kind == StepKind::Find {
        let mut probe = step.clone();
        probe.name = None;
        probe.contains = None;
        probe.regex = None;
        probe.value = None;
        probe.id = None;
        probe.nth = None;
        probe.near = None;
        let names: Vec<String> = find_in_units(tree, units, &probe)
            .into_iter()
            .filter_map(|i| tree.nodes[i].label.clone())
            .take(12)
            .map(|l| format!("{l:?}"))
            .collect();
        if !names.is_empty() {
            hint = format!("; similar elements here: {}", names.join(", "));
        }
    }
    let coverage = match (&tree.degraded, tree.unproven, tree.complete) {
        (Some(reason), true, _) => format!("; {reason}"),
        (_, _, true) => String::new(),
        _ => "; the accessibility tree was incomplete, so absence is not proven".to_string(),
    };
    format!("no {wanted} in {}{hint}{coverage}", tree.win.label())
}

/// Resolve a locator now: window, tree and the final matches (no waiting).
async fn resolve(ctx: &Ctx<'_>, loc: &Locator, shot: bool, cache: &mut Cache) -> Res<Resolved> {
    let mut win = resolve_window(ctx, &loc.scope, cache).await?;
    let mut tree = fetch_tree(ctx, &win, shot, cache).await?;
    let mut units = vec![Unit::whole()];
    let mut failure = None;
    for step in &loc.path {
        let next = if step.kind == StepKind::Dialog {
            let inside = apply_dialog(&tree, &units, step);
            if !inside.is_empty() {
                inside
            } else {
                match dialog_window(ctx, &win, step, cache).await? {
                    Some(dialog) => {
                        win = dialog;
                        tree = fetch_tree(ctx, &win, shot, cache).await?;
                        vec![Unit::whole()]
                    }
                    None => Vec::new(),
                }
            }
        } else {
            match apply_step(&tree, &units, step) {
                // An unattributable tree holds nothing, so a missing table there proves nothing.
                Err(e) if tree.unproven && is_missing(&e) => Vec::new(),
                other => other?,
            }
        };
        if next.is_empty() {
            failure = Some(describe_failure(&tree, &units, step));
            units = next;
            break;
        }
        units = next;
    }
    Ok(Resolved {
        win,
        tree: Some(tree),
        units,
        failure,
    })
}

fn on_screen(node: &Node) -> bool {
    !node.offscreen && node.frame.is_some_and(|r| r.positive())
}

/// Among several matches, the position of the only one on screen. The others are hidden
/// duplicates (another mode's panel, a closed popover) that a script cannot see either.
fn prefer_on_screen(tree: &Tree, units: &[Unit]) -> Option<usize> {
    if units.len() < 2 {
        return None;
    }
    let mut showing = units
        .iter()
        .enumerate()
        .filter(|(_, unit)| unit.anchor().is_some_and(|i| on_screen(&tree.nodes[i])))
        .map(|(k, _)| k);
    let first = showing.next()?;
    showing.next().is_none().then_some(first)
}

fn ambiguity(r: &Resolved, loc: &Locator) -> String {
    let tree = r.tree.as_ref();
    let samples: Vec<String> = r
        .units
        .iter()
        .take(6)
        .filter_map(|unit| {
            let tree = tree?;
            let i = unit.anchor()?;
            let n = &tree.nodes[i];
            let at = if on_screen(n) {
                n.frame
                    .map(|f| format!(" at ({:.0}, {:.0})", f.x, f.y))
                    .unwrap_or_default()
            } else {
                " (not on screen)".to_string()
            };
            Some(format!(
                "{} {:?}{at}",
                n.role,
                n.label.clone().unwrap_or_default()
            ))
        })
        .collect();
    format!(
        "{} matches {} elements in {}: {}; narrow the scope or choose with .nth(i)",
        describe_locator(Some(&loc.raw)),
        r.units.len(),
        r.win.label(),
        samples.join("; ")
    )
}

enum Found {
    One(Resolved, usize),
    Missing(String),
}

/// One attempt at a single target; ambiguity is an error, absence is reported as `Missing`.
async fn find_one(ctx: &Ctx<'_>, loc: &Locator, shot: bool, cache: &mut Cache) -> Res<Found> {
    let r = match resolve(ctx, loc, shot, cache).await {
        Ok(r) => r,
        Err(e) if is_missing(&e) => {
            return Ok(Found::Missing(
                e.trim_start_matches("LookupError: ").to_string(),
            ))
        }
        Err(e) => return Err(e),
    };
    match r.units.len() {
        0 => Ok(Found::Missing(r.failure.clone().unwrap_or_else(|| {
            format!("no {} found", describe_locator(Some(&loc.raw)))
        }))),
        1 => {
            let anchor = r.units[0].anchor();
            match anchor {
                Some(i) => Ok(Found::One(r, i)),
                None => Err(invalid(
                    "this operation needs an element, not the whole window",
                )),
            }
        }
        n => match r
            .tree
            .as_ref()
            .and_then(|tree| prefer_on_screen(tree, &r.units))
        {
            Some(k) => {
                let i = r.units[k]
                    .anchor()
                    .ok_or_else(|| runtime("internal: an on-screen match without an element"))?;
                ctx.note(format!(
                    "{} matched {n} elements; used the only one on screen",
                    describe_locator(Some(&loc.raw))
                ));
                Ok(Found::One(r, i))
            }
            None => Err(lookup(ambiguity(&r, loc))),
        },
    }
}

/// Wait (until `deadline`) for exactly one match. `Ok(None)` only for `.optional()` locators.
async fn wait_one(
    ctx: &Ctx<'_>,
    loc: &Locator,
    shot: bool,
    deadline: Instant,
) -> Res<Option<(Resolved, usize)>> {
    loop {
        let mut cache = Cache::default();
        match find_one(ctx, loc, shot, &mut cache).await? {
            Found::One(r, i) => return Ok(Some((r, i))),
            Found::Missing(why) => {
                if Instant::now() >= deadline || why.starts_with("stale target") {
                    if loc.optional {
                        return Ok(None);
                    }
                    return Err(lookup(why));
                }
            }
        }
        ctx.pause().await;
    }
}

// ---------------------------------------------------------------------------------------------
// Values
// ---------------------------------------------------------------------------------------------

fn parse_toggle(text: &str) -> Option<bool> {
    match text.trim().to_lowercase().as_str() {
        "1" | "true" | "on" | "checked" | "yes" | "selected" => Some(true),
        "0" | "false" | "off" | "unchecked" | "no" | "unselected" => Some(false),
        _ => None,
    }
}

fn is_toggle(node: &Node) -> bool {
    in_category(node, "checkbox") || in_category(node, "radio")
}

fn toggle_state(node: &Node) -> Option<bool> {
    node.selected
        .or_else(|| node.value.as_deref().and_then(parse_toggle))
}

/// Current value of a node as the facade reports it.
fn node_value(tree: &Tree, i: usize) -> Res<Value> {
    let node = &tree.nodes[i];
    if is_toggle(node) {
        return toggle_state(node).map(Value::Bool).ok_or_else(|| {
            runtime(format!(
                "the {} {:?} does not expose its checked state to accessibility",
                node.role,
                node.label.clone().unwrap_or_default()
            ))
        });
    }
    if in_category(node, "field") || in_category(node, "combo") || in_category(node, "slider") {
        return Ok(node.value.clone().map(Value::String).unwrap_or(Value::Null));
    }
    let text = node_text(tree, i);
    if text.is_empty() && node.value.is_none() && node.label.is_none() {
        return Ok(Value::Null);
    }
    Ok(Value::String(text))
}

/// Comparable digest of a node for `changes()`.
fn node_digest(tree: &Tree, i: usize) -> Value {
    let node = &tree.nodes[i];
    match node_value(tree, i) {
        Ok(v) if !v.is_null() => {
            json!({"value": v, "enabled": node.enabled, "selected": node.selected})
        }
        _ => {
            json!({"text": node_text(tree, i), "enabled": node.enabled, "selected": node.selected})
        }
    }
}

fn window_digest(tree: &Tree) -> Value {
    let rows: Vec<Value> = tree
        .nodes
        .iter()
        .map(|n| json!([n.norm, n.label, n.value, n.enabled, n.selected]))
        .collect();
    json!({"title": tree.win.title, "rows": rows})
}

/// Stable locator path for a node (role, name and position among equal matches).
fn path_for(tree: &Tree, i: usize) -> Value {
    let node = &tree.nodes[i];
    let role = kinds_of(node)
        .into_iter()
        .find(|k| !["item", "list", "window"].contains(k))
        .map(str::to_string)
        .unwrap_or_else(|| node.role.clone());
    let mut step = json!({"kind": "find", "role": role});
    if let Some(label) = &node.label {
        step["name"] = json!(label);
    }
    if let Some(id) = &node.automation_id {
        step["id"] = json!(id);
    }
    if let Ok(parsed) = parse_step(&step) {
        let found = find_in_units(tree, &[Unit::whole()], &parsed);
        if found.len() > 1 {
            if let Some(k) = found.iter().position(|&x| x == i) {
                step["nth"] = json!(k);
            }
        }
    }
    json!([step])
}

fn element_json(tree: &Tree, i: usize) -> Value {
    let node = &tree.nodes[i];
    let value = node_value(tree, i).unwrap_or(Value::Null);
    json!({
        "role": node.role,
        "kinds": kinds_of(node),
        "name": node.label,
        "value": value,
        "enabled": node.enabled,
        "selected": node.selected,
        "bounds": node.frame.map(|r| r.json()),
        "id": node.automation_id,
        "actions": node.actions,
        "actionable": node.actionable,
        "depth": node.depth,
        "offscreen": node.offscreen,
        "focused": node.focused,
    })
}

fn coverage_json(tree: &Tree) -> Value {
    json!({
        "complete": tree.complete,
        "truncated": tree.truncated,
        "degraded": tree.degraded,
        "snapshot": tree.snapshot_id,
        "elements": tree.nodes.len(),
    })
}

// ---------------------------------------------------------------------------------------------
// Conditions
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
enum CondKind {
    Visible,
    Hidden,
    Enabled,
    Selected,
    Focused,
    Equals,
    In,
    Contains,
    Matches,
    Appears,
    Disappears,
    Changes,
}

impl CondKind {
    fn needs_target(self) -> bool {
        matches!(
            self,
            CondKind::Enabled
                | CondKind::Selected
                | CondKind::Focused
                | CondKind::Equals
                | CondKind::In
                | CondKind::Contains
                | CondKind::Matches
        )
    }

    fn transition(self) -> bool {
        matches!(
            self,
            CondKind::Appears | CondKind::Disappears | CondKind::Changes
        )
    }
}

#[derive(Clone, Debug)]
struct Leaf {
    kind: CondKind,
    loc: Locator,
    value: Value,
    values: Vec<Value>,
    flag: bool,
    regex: Option<Regex>,
    /// `changes()` of the focus: which window is active, not what it shows.
    focus: bool,
}

#[derive(Clone, Debug)]
enum Expr {
    Leaf(usize),
    Any(Vec<Expr>),
    All(Vec<Expr>),
    Not(Box<Expr>),
}

#[derive(Clone, Debug)]
struct Watch {
    leaves: Vec<Leaf>,
    cases: Vec<(String, Expr)>,
}

const MEDIA_KINDS: &[&str] = &["image", "clip", "video", "filmstrip", "pixels_changed"];

fn cond_kind(kind: &str) -> Res<CondKind> {
    Ok(match kind {
        "visible" | "exists" | "opened" => CondKind::Visible,
        "hidden" => CondKind::Hidden,
        "enabled" => CondKind::Enabled,
        "selected" => CondKind::Selected,
        "equals" => CondKind::Equals,
        "in" => CondKind::In,
        "contains" => CondKind::Contains,
        "matches" => CondKind::Matches,
        "appears" => CondKind::Appears,
        "disappears" | "closed" => CondKind::Disappears,
        "changes" | "value" => CondKind::Changes,
        "focused" => CondKind::Focused,
        k if MEDIA_KINDS.contains(&k) => {
            return Err(invalid(format!("{k} is a feed source, not a condition")))
        }
        other => return Err(invalid(format!("unknown desktop condition {other:?}"))),
    })
}

fn parse_expr(v: &Value, leaves: &mut Vec<Leaf>) -> Res<Expr> {
    if !v.is_object() {
        return Err(invalid(
            "a condition must be a descriptor such as q.visible()",
        ));
    }
    if let Some(domain) = s(v, "domain") {
        if domain != "desktop" {
            return Err(unsupported(format!(
                "desktop operations evaluate desktop conditions only, not {domain} conditions"
            )));
        }
    }
    let kind = s(v, "kind").ok_or_else(|| invalid("condition without kind"))?;
    let empty = json!({});
    let options = v.get("options").filter(|o| o.is_object()).unwrap_or(&empty);
    match kind.as_str() {
        "any_of" | "all_of" => {
            let items = options
                .get("items")
                .and_then(Value::as_array)
                .filter(|items| !items.is_empty())
                .ok_or_else(|| invalid(format!("{kind}() needs at least one condition")))?;
            let mut exprs = Vec::new();
            for item in items {
                exprs.push(parse_expr(item, leaves)?);
            }
            Ok(if kind == "any_of" {
                Expr::Any(exprs)
            } else {
                Expr::All(exprs)
            })
        }
        "not" => {
            let item = options
                .get("item")
                .ok_or_else(|| invalid("not_() needs a condition"))?;
            Ok(Expr::Not(Box::new(parse_expr(item, leaves)?)))
        }
        _ => {
            let ck = cond_kind(&kind)?;
            let loc = parse_locator(v.get("target").unwrap_or(&Value::Null))?;
            let value = options.get("value").cloned().unwrap_or(Value::Null);
            let flag = value.as_bool().unwrap_or(true);
            let regex = if ck == CondKind::Matches {
                Some(compile_regex(&value_text(&value))?)
            } else {
                None
            };
            let values = options
                .get("values")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if ck == CondKind::In && values.is_empty() {
                return Err(invalid("in_() needs at least one value"));
            }
            let focus = ck == CondKind::Changes
                && options.get("focus").and_then(Value::as_bool) == Some(true)
                && matches!(loc.scope, Scope::Active)
                && loc.path.is_empty();
            leaves.push(Leaf {
                kind: ck,
                loc,
                value,
                values,
                flag,
                regex,
                focus,
            });
            Ok(Expr::Leaf(leaves.len() - 1))
        }
    }
}

/// `until=`/`wait` cases: one descriptor (case "matched") or `{name: descriptor}` in order.
fn parse_watch(v: &Value) -> Res<Watch> {
    let mut leaves = Vec::new();
    let mut cases = Vec::new();
    let single = v.get("kind").and_then(Value::as_str).is_some();
    if single {
        cases.push(("matched".to_string(), parse_expr(v, &mut leaves)?));
    } else if let Some(map) = v.as_object() {
        for (name, cond) in map {
            if ["skipped", "missing", "timeout", "unknown", "matched"].contains(&name.as_str()) {
                return Err(invalid(format!("case name {name:?} is reserved")));
            }
            cases.push((name.clone(), parse_expr(cond, &mut leaves)?));
        }
    }
    if cases.is_empty() {
        return Err(invalid(
            "expected a condition or a non-empty dict of named conditions",
        ));
    }
    Ok(Watch {
        leaves,
        cases,
    })
}

/// `when=`: one level condition.
fn parse_guard(v: &Value) -> Res<Watch> {
    let watch = parse_watch(v)?;
    if watch.cases.len() != 1 || watch.cases[0].0 != "matched" {
        return Err(invalid("when= takes one condition, not named cases"));
    }
    if watch.leaves.iter().any(|l| l.kind.transition()) {
        return Err(invalid(
            "when= needs a level condition (visible, equals, ...), not appears/disappears/changes",
        ));
    }
    Ok(watch)
}

#[derive(Clone, Debug, Default)]
struct Obs {
    known: bool,
    count: usize,
    value: Option<Value>,
    enabled: Option<bool>,
    selected: Option<bool>,
    focused: Option<bool>,
    digest: Value,
    error: Option<String>,
}

impl Obs {
    fn absent() -> Self {
        Obs {
            known: true,
            ..Obs::default()
        }
    }

    fn unknown(error: String) -> Self {
        Obs {
            error: Some(error),
            ..Obs::default()
        }
    }
}

fn fatal(e: &str) -> bool {
    e.starts_with("ValueError: ")
        || e.starts_with("NotImplementedError: ")
        || e.starts_with("PermissionError: ")
}

/// Whether `win` is the focused window; `None` when the platform reports no focus.
async fn window_is_active(ctx: &Ctx<'_>, win: &Win, cache: &mut Cache) -> Res<Option<bool>> {
    let wins = windows_cached(ctx, cache).await?;
    let pids = active_pids(ctx, cache).await?;
    Ok(pick_active(&wins, &pids).map(|active| active.id == win.id && active.pid == win.pid))
}

async fn observe_leaf(ctx: &Ctx<'_>, leaf: &Leaf, cache: &mut Cache) -> Res<Obs> {
    if let Scope::Windows(app) = &leaf.loc.scope {
        let wins = match windows_cached(ctx, cache).await {
            Ok(wins) => wins,
            Err(e) if fatal(&e) => return Err(e),
            Err(e) => return Ok(Obs::unknown(e)),
        };
        let mut listed: Vec<&Win> = normal_windows(&wins)
            .into_iter()
            .filter(|w| w.visible())
            .collect();
        if let Some(app) = app {
            listed = app_filter(listed, app);
        }
        let mut ids: Vec<Value> = listed.iter().map(|w| json!([w.id, w.title])).collect();
        ids.sort_by_key(|v| v.to_string());
        return Ok(Obs {
            known: true,
            count: listed.len(),
            digest: Value::Array(ids),
            ..Obs::default()
        });
    }
    if leaf.loc.path.is_empty() {
        return match resolve_window(ctx, &leaf.loc.scope, cache).await {
            Ok(win) => {
                let digest = if leaf.kind == CondKind::Changes {
                    if leaf.focus {
                        json!({"id": win.id, "pid": win.pid, "app": win.app})
                    } else if matches!(leaf.loc.scope, Scope::Active) {
                        json!({"id": win.id, "pid": win.pid, "title": win.title})
                    } else {
                        match fetch_tree(ctx, &win, false, cache).await {
                            Ok(tree) if tree.unproven => {
                                return Ok(Obs::unknown(tree.degraded.unwrap_or_default()))
                            }
                            Ok(tree) => window_digest(&tree),
                            Err(e) if fatal(&e) => return Err(e),
                            Err(e) => return Ok(Obs::unknown(e)),
                        }
                    }
                } else {
                    Value::Null
                };
                let focused = if leaf.kind == CondKind::Focused {
                    match window_is_active(ctx, &win, cache).await {
                        Ok(active) => active,
                        Err(e) if fatal(&e) => return Err(e),
                        Err(e) => return Ok(Obs::unknown(e)),
                    }
                } else {
                    None
                };
                Ok(Obs {
                    known: true,
                    count: 1,
                    value: Some(json!(win.title)),
                    focused,
                    digest,
                    ..Obs::default()
                })
            }
            Err(e) if is_missing(&e) => Ok(Obs::absent()),
            Err(e) if fatal(&e) => Err(e),
            Err(e) => Ok(Obs::unknown(e)),
        };
    }
    match resolve(ctx, &leaf.loc, false, cache).await {
        Ok(r) if r.units.is_empty() && r.tree.as_ref().is_some_and(|t| t.unproven) => {
            Ok(Obs::unknown(
                r.tree
                    .and_then(|t| t.degraded)
                    .or(r.failure)
                    .unwrap_or_default(),
            ))
        }
        Ok(r) => {
            let single = match (r.units.len(), r.tree.as_ref()) {
                (1, _) => Some(0),
                (_, Some(tree)) => prefer_on_screen(tree, &r.units),
                _ => None,
            };
            let mut obs = Obs {
                known: true,
                count: if single.is_some() { 1 } else { r.units.len() },
                ..Obs::default()
            };
            if let (Some(k), Some(tree)) = (single, r.tree.as_ref()) {
                if let Some(i) = r.units[k].anchor() {
                    let node = &tree.nodes[i];
                    if leaf.kind == CondKind::Focused && node.focused.is_none() {
                        return Err(unsupported(
                            "focused() of an element is not reported by the desktop driver here; \
                             use focused() on its window",
                        ));
                    }
                    obs.value = node_value(tree, i).ok();
                    obs.enabled = node.enabled;
                    obs.focused = node.focused;
                    obs.selected = if is_toggle(node) {
                        toggle_state(node)
                    } else {
                        node.selected
                    };
                    obs.digest = node_digest(tree, i);
                }
            }
            Ok(obs)
        }
        Err(e) if is_missing(&e) => Ok(Obs::absent()),
        Err(e) if fatal(&e) => Err(e),
        Err(e) => Ok(Obs::unknown(e)),
    }
}

async fn sample(ctx: &Ctx<'_>, leaves: &[Leaf], cache: &mut Cache) -> Res<Vec<Obs>> {
    let mut out = Vec::with_capacity(leaves.len());
    for leaf in leaves {
        out.push(observe_leaf(ctx, leaf, cache).await?);
    }
    Ok(out)
}

#[derive(Clone, Debug, Default)]
struct LeafState {
    seen_absent: bool,
    seen_present: bool,
    baseline: Value,
    armed: bool,
}

fn arm(obs: &[Obs]) -> Vec<LeafState> {
    obs.iter()
        .map(|o| LeafState {
            seen_absent: o.known && o.count == 0,
            seen_present: o.known && o.count > 0,
            baseline: o.digest.clone(),
            armed: o.known,
        })
        .collect()
}

fn advance(states: &mut [LeafState], obs: &[Obs]) {
    for (st, o) in states.iter_mut().zip(obs) {
        if !o.known {
            continue;
        }
        if o.count == 0 {
            st.seen_absent = true;
        } else {
            st.seen_present = true;
        }
        if !st.armed {
            st.baseline = o.digest.clone();
            st.armed = true;
        }
    }
}

fn values_equal(actual: &Value, expected: &Value) -> bool {
    match (actual, expected) {
        (Value::Bool(a), Value::Bool(e)) => a == e,
        (Value::Bool(a), other) => parse_toggle(&value_text(other)) == Some(*a),
        (_, Value::Null) => value_text(actual).is_empty(),
        _ => value_eq(
            &value_text(actual),
            &value_text(expected),
            actual.is_number() || expected.is_number(),
        ),
    }
}

fn eval_leaf(leaf: &Leaf, obs: &Obs, st: &LeafState) -> Option<bool> {
    if !obs.known {
        return None;
    }
    let present = obs.count > 0;
    match leaf.kind {
        CondKind::Visible => Some(present),
        CondKind::Hidden => Some(!present),
        CondKind::Appears => Some(st.seen_absent && present),
        CondKind::Disappears => Some(st.seen_present && !present),
        CondKind::Changes => st.armed.then(|| obs.digest != st.baseline),
        kind => {
            if obs.count == 0 {
                return Some(false);
            }
            if obs.count > 1 {
                return None;
            }
            let text = obs.value.as_ref().map(value_text);
            match kind {
                CondKind::Enabled => obs.enabled.map(|e| e == leaf.flag),
                CondKind::Selected => obs.selected.map(|e| e == leaf.flag),
                CondKind::Focused => obs.focused.map(|e| e == leaf.flag),
                CondKind::Equals => obs.value.as_ref().map(|v| values_equal(v, &leaf.value)),
                CondKind::In => obs
                    .value
                    .as_ref()
                    .map(|v| leaf.values.iter().any(|w| values_equal(v, w))),
                CondKind::Contains => text.map(|t| text_contains(&t, &value_text(&leaf.value))),
                CondKind::Matches => {
                    text.map(|t| leaf.regex.as_ref().is_some_and(|re| re.is_match(&t)))
                }
                _ => None,
            }
        }
    }
}

fn eval(expr: &Expr, leaves: &[Leaf], obs: &[Obs], states: &[LeafState]) -> Option<bool> {
    match expr {
        Expr::Leaf(i) => eval_leaf(&leaves[*i], &obs[*i], &states[*i]),
        Expr::Any(items) => {
            let mut unknown = false;
            for item in items {
                match eval(item, leaves, obs, states) {
                    Some(true) => return Some(true),
                    None => unknown = true,
                    Some(false) => {}
                }
            }
            if unknown {
                None
            } else {
                Some(false)
            }
        }
        Expr::All(items) => {
            let mut unknown = false;
            for item in items {
                match eval(item, leaves, obs, states) {
                    Some(false) => return Some(false),
                    None => unknown = true,
                    Some(true) => {}
                }
            }
            if unknown {
                None
            } else {
                Some(true)
            }
        }
        Expr::Not(item) => eval(item, leaves, obs, states).map(|v| !v),
    }
}

fn last_seen(watch: &Watch, obs: &[Obs]) -> String {
    let parts: Vec<String> = watch
        .leaves
        .iter()
        .zip(obs)
        .take(4)
        .map(|(leaf, o)| {
            let what = describe_locator(Some(&leaf.loc.raw));
            if let Some(e) = &o.error {
                format!("{what}: unobservable ({e})")
            } else if o.count == 0 {
                format!("{what}: absent")
            } else if o.count > 1 {
                format!("{what}: {} matches", o.count)
            } else {
                format!(
                    "{what}: {}",
                    o.value.as_ref().map(value_text).unwrap_or_default()
                )
            }
        })
        .collect();
    parts.join("; ")
}

/// Poll the cases until one holds (first in insertion order wins) or the deadline passes.
async fn run_watch(
    ctx: &Ctx<'_>,
    watch: &Watch,
    states: &mut Vec<LeafState>,
    deadline: Instant,
) -> Res<Result<String, String>> {
    loop {
        let mut cache = Cache::default();
        let obs = sample(ctx, &watch.leaves, &mut cache).await?;
        if states.len() != obs.len() {
            *states = arm(&obs);
        }
        for (name, expr) in &watch.cases {
            if eval(expr, &watch.leaves, &obs, states) == Some(true) {
                return Ok(Ok(name.clone()));
            }
        }
        advance(states, &obs);
        if Instant::now() >= deadline {
            return Ok(Err(last_seen(watch, &obs)));
        }
        ctx.pause().await;
    }
}

/// Evaluate `when=` once against this moment's observations.
async fn check_guard(ctx: &Ctx<'_>, guard: &Watch, cache: &mut Cache) -> Res<bool> {
    let obs = sample(ctx, &guard.leaves, cache).await?;
    for (leaf, o) in guard.leaves.iter().zip(&obs) {
        let what = describe_locator(Some(&leaf.loc.raw));
        if let Some(e) = &o.error {
            return Err(runtime(format!("when= could not observe {what}: {e}")));
        }
        if o.count == 0 && leaf.kind.needs_target() && !leaf.loc.optional {
            return Err(lookup(format!(
                "no {what} for when= (a missing target is a lookup failure, not a false condition)"
            )));
        }
    }
    let states = arm(&obs);
    eval(&guard.cases[0].1, &guard.leaves, &obs, &states).ok_or_else(|| {
        lookup(format!(
            "when= is indeterminate (ambiguous target or unreadable state): {}",
            last_seen(guard, &obs)
        ))
    })
}

// ---------------------------------------------------------------------------------------------
// Actions: receipts, delivery and dispatch
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
enum Delivery {
    Auto,
    Background,
    Foreground,
}

fn delivery_arg(args: &Value) -> Res<Delivery> {
    match s(args, "delivery").as_deref() {
        None | Some("auto") => Ok(Delivery::Auto),
        Some("background") => Ok(Delivery::Background),
        Some("foreground") => Ok(Delivery::Foreground),
        Some(other) => Err(invalid(format!(
            "delivery must be 'auto', 'background' or 'foreground', not {other:?}"
        ))),
    }
}

struct Outcome {
    effect: String,
    case: Value,
    value: Value,
}

impl Outcome {
    fn new(effect: &str, case: Value, value: Value) -> Self {
        Outcome {
            effect: effect.to_string(),
            case,
            value,
        }
    }

    fn delivered() -> Self {
        Outcome::new("delivered", Value::Null, Value::Null)
    }

    fn skipped() -> Self {
        Outcome::new("skipped", json!("skipped"), Value::Null)
    }

    fn missing() -> Self {
        Outcome::new("skipped", json!("missing"), Value::Null)
    }

    fn unchanged() -> Self {
        Outcome::new("unchanged", Value::Null, Value::Null)
    }
}

struct Receipt {
    id: String,
    op: String,
    target: String,
    started: Instant,
    steps: Vec<Value>,
    route: Option<String>,
    delivery: Option<String>,
    driver_effect: Option<String>,
    evidence: Vec<Value>,
    warnings: Vec<String>,
    dispatched: bool,
    unknown: bool,
    multi: bool,
    value: Value,
}

impl Receipt {
    fn new(receipts: &Receipts, op: &str, target: String) -> Self {
        Receipt {
            id: receipts.next_id(),
            op: op.to_string(),
            target,
            started: Instant::now(),
            steps: Vec::new(),
            route: None,
            delivery: None,
            driver_effect: None,
            evidence: Vec::new(),
            warnings: Vec::new(),
            dispatched: false,
            unknown: false,
            multi: false,
            value: Value::Null,
        }
    }

    fn step(&mut self, tool: &str, started: Instant, error: Option<&str>) {
        self.steps
            .push(json!({"tool": tool, "ms": elapsed_ms(started), "error": error}));
    }

    fn warn(&mut self, text: impl Into<String>) {
        let text = pythonize(&text.into());
        if !self.warnings.contains(&text) {
            self.warnings.push(text);
        }
    }

    fn note_action(&mut self, action: &Value) {
        if let Some(route) = s(action, "route") {
            self.route = Some(route);
        }
        if let Some(mode) = action.pointer("/delivery/mode").and_then(Value::as_str) {
            self.delivery = Some(mode.to_string());
        }
        if let Some(effect) = s(action, "effect") {
            if effect == "suspected_noop" || effect == "unverifiable" {
                let hint = s(action, "hint")
                    .or_else(|| s(action, "summary"))
                    .unwrap_or_default();
                self.warn(format!("driver reported {effect}: {hint}"));
            }
            self.driver_effect = Some(effect);
        }
        if let Some(items) = action.get("evidence").and_then(Value::as_array) {
            self.evidence.extend(items.iter().cloned());
        }
    }
}

impl Receipt {
    fn json(&self, effect: &str, case: Value, value: Value, error: Option<&str>) -> Value {
        let warning = if self.warnings.is_empty() {
            Value::Null
        } else {
            json!(self.warnings.join("; "))
        };
        json!({
            "id": self.id,
            "op": self.op,
            "target": self.target,
            "effect": effect,
            "case": case,
            "route": self.route,
            "delivery": self.delivery,
            "driver_effect": self.driver_effect,
            "elapsed_ms": elapsed_ms(self.started),
            "value": value,
            "steps": self.steps,
            "evidence": self.evidence,
            "warning": warning,
            "error": error,
        })
    }

    fn failed(&self, error: &str) -> Value {
        let timed_out_case = if error.starts_with("TimeoutError: ") {
            json!("timeout")
        } else {
            Value::Null
        };
        let (effect, case) = if self.unknown {
            ("effect_unknown", Value::Null)
        } else if self.dispatched && self.multi {
            ("partial", Value::Null)
        } else if self.dispatched {
            ("delivered", timed_out_case)
        } else {
            ("not_dispatched", Value::Null)
        };
        self.json(effect, case, self.value.clone(), Some(error))
    }
}

fn action_of(v: &Value) -> Value {
    match v.get("action") {
        Some(a) if a.is_object() => a.clone(),
        _ => v.clone(),
    }
}

/// `"<code>: <hint>"` when the driver answered an input with an explicit refusal (nothing sent).
fn refusal(action: &Value) -> Option<String> {
    if s(action, "effect").as_deref() != Some("refused") {
        return None;
    }
    let code = action
        .pointer("/error/code")
        .and_then(Value::as_str)
        .filter(|c| !c.is_empty())
        .unwrap_or("refused");
    let hint = action
        .pointer("/error/hint")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| s(action, "summary"))
        .unwrap_or_else(|| "the driver refused the input".into());
    Some(format!("{code}: {hint}"))
}

/// Whether a failed or refused delivery attempt may be repeated in the foreground: only when
/// its leading machine code is exactly `background_unavailable` (nothing was sent).
fn retry_in_foreground(error: &str) -> bool {
    leading_code(error).as_deref() == Some("background_unavailable")
}

/// Deliver one input tool call. With `Delivery::Auto` a failure whose leading code is exactly
/// `background_unavailable` (nothing sent) is retried once in the foreground. Nothing else is
/// ever re-sent: a failure that may have taken effect marks the receipt `effect_unknown` and is
/// raised at once.
async fn input(
    ctx: &Ctx<'_>,
    rc: &mut Receipt,
    tool: &str,
    args: Value,
    delivery: Option<Delivery>,
) -> Res<Value> {
    let modes: Vec<Option<&str>> = match delivery {
        None => vec![None],
        Some(Delivery::Auto) => vec![Some("background"), Some("foreground")],
        Some(Delivery::Background) => vec![Some("background")],
        Some(Delivery::Foreground) => vec![Some("foreground")],
    };
    let last = modes.len() - 1;
    for (k, mode) in modes.into_iter().enumerate() {
        let mut call_args = args.clone();
        if let Some(mode) = mode {
            call_args["delivery_mode"] = json!(mode);
        }
        let started = Instant::now();
        let (error, refused) = match ctx.d.raw(tool, call_args).await {
            Ok(v) => {
                let action = action_of(&v);
                match refusal(&action) {
                    Some(error) => (error, true),
                    None => {
                        rc.step(tool, started, None);
                        rc.note_action(&action);
                        rc.dispatched = true;
                        return Ok(v);
                    }
                }
            }
            Err(e) => (e, false),
        };
        rc.step(tool, started, Some(&error));
        if !refused && failure_state(&error) == "effect_unknown" {
            rc.unknown = true;
            return Err(map_raw_error(tool, &error));
        }
        if k < last && retry_in_foreground(&error) {
            rc.warn("background delivery was unavailable; retried in the foreground");
            continue;
        }
        return Err(map_raw_error(tool, &error));
    }
    Err(runtime(format!("{tool}: no delivery route was available")))
}

fn button_arg(args: &Value) -> Res<String> {
    let button = s(args, "button").unwrap_or_else(|| "left".into());
    if ["left", "right", "middle"].contains(&button.as_str()) {
        Ok(button)
    } else {
        Err(invalid(format!(
            "button must be 'left', 'right' or 'middle', not {button:?}"
        )))
    }
}

fn count_arg(args: &Value) -> Res<u64> {
    let count = u(args, "count").unwrap_or(1);
    if (1..=3).contains(&count) {
        Ok(count)
    } else {
        Err(invalid("count must be 1, 2 or 3"))
    }
}

fn target_loc(args: &Value) -> Res<Locator> {
    parse_locator(arg(args, "target")?)
}

const DESKTOP_TARGET: &str = "primary";

fn desktop_target() -> Value {
    json!({"kind": "desktop", "display_id": DESKTOP_TARGET})
}

// ---------------------------------------------------------------------------------------------
// Dispatcher
// ---------------------------------------------------------------------------------------------

/// Ops whose facade result is the operation's value (the receipt is still recorded).
const VALUE_RESULT_OPS: &[&str] = &["click_each", "upsert", "launch"];

pub(crate) async fn run(
    d: &dyn Driver,
    receipts: &Receipts,
    chat_id: &str,
    op: &str,
    args: Value,
) -> Res<Value> {
    let args = match args {
        Value::Null => json!({}),
        Value::Object(map) => Value::Object(map),
        _ => return Err(invalid("desktop arguments must be an object")),
    };
    let ctx = Ctx {
        d,
        receipts,
        chat: chat_id,
        poll: poll_interval(&args),
        notes: Mutex::new(Vec::new()),
    };
    if ACTION_OPS.contains(&op) {
        return action(&ctx, op, &args).await;
    }
    match op {
        "status" => status(&ctx).await,
        "apps" => apps(&ctx, &args).await,
        "windows" => windows(&ctx, &args).await,
        "displays" => displays(&ctx).await,
        "cursor" => cursor(&ctx).await,
        "pin" => pin(&ctx, &args).await,
        "bind" => bind(&ctx, &args).await,
        "inspect" => inspect(&ctx, &args).await,
        "exists" => exists(&ctx, &args).await,
        "count" => count(&ctx, &args).await,
        "all" => all(&ctx, &args).await,
        "value" => value(&ctx, &args).await,
        "attributes" => attributes(&ctx, &args).await,
        "bounds" => bounds(&ctx, &args).await,
        "snapshot" => snapshot(&ctx, &args).await,
        "read" => read(&ctx, &args).await,
        "wait" => wait(&ctx, &args).await,
        "capture" => capture(&ctx, &args).await,
        "crop" => crop_frame(&args),
        "highlight" => highlight(&ctx, &args).await,
        "rows" => rows(&ctx, &args).await,
        "page" => page(&ctx, &args).await,
        "observe" => observe(&ctx, &args).await,
        "resolve" => resolve_op(&ctx, &args).await,
        "table_model" => table_op(&ctx, &args).await,
        "last" => Ok(receipts.last(chat_id).unwrap_or(Value::Null)),
        "receipt" => {
            let id = s(&args, "id").ok_or_else(|| invalid("receipt() needs an id"))?;
            receipts
                .get(chat_id, &id)
                .ok_or_else(|| lookup(format!("no desktop receipt {id:?} in this chat")))
        }
        "clipboard_read" => clipboard_read(&ctx).await,
        "clipboard_types" => clipboard_types(&ctx).await,
        _ => Err(unsupported(format!("unknown desktop operation {op:?}"))),
    }
}

async fn action(ctx: &Ctx<'_>, op: &str, args: &Value) -> Res<Value> {
    let mut rc = Receipt::new(ctx.receipts, op, describe_locator(args.get("target")));
    let performed = perform(ctx, op, args, &mut rc).await;
    for note in ctx.take_notes() {
        rc.warn(note);
    }
    match performed {
        Ok(out) => {
            let value = out.value.clone();
            let receipt = rc.json(&out.effect, out.case, out.value, None);
            ctx.receipts.store(ctx.chat, receipt.clone());
            if VALUE_RESULT_OPS.contains(&op) {
                Ok(value)
            } else {
                Ok(receipt)
            }
        }
        Err(e) => {
            ctx.receipts.store(ctx.chat, rc.failed(&e));
            Err(e)
        }
    }
}

async fn perform(ctx: &Ctx<'_>, op: &str, args: &Value, rc: &mut Receipt) -> Res<Outcome> {
    match op {
        "launch" => op_launch(ctx, args, rc).await,
        "click" => op_click(ctx, args, rc).await,
        "hover" => op_hover(ctx, args, rc).await,
        "drag" => op_drag(ctx, args, rc).await,
        "scroll" => op_scroll(ctx, args, rc).await,
        "scroll_into_view" => op_scroll_into_view(ctx, args, rc).await,
        "press" => op_press(ctx, args, rc).await,
        "type" => op_type(ctx, args, rc).await,
        "insert" => op_type(ctx, args, rc).await,
        "set" => op_set(ctx, args, rc).await,
        "select" => op_select(ctx, args, rc).await,
        "clear" => op_clear(ctx, args, rc).await,
        "fill" => op_fill(ctx, args, rc).await,
        "menu" => op_menu(ctx, args, rc).await,
        "focus" => op_focus(ctx, args, rc).await,
        "set_frame" => op_set_frame(ctx, args, rc).await,
        "close" => op_close(ctx, args, rc).await,
        "quit" => op_quit(ctx, args, rc).await,
        "kill" => op_kill(ctx, args, rc).await,
        "copy" => op_copy(ctx, args, rc).await,
        "paste" => op_paste(ctx, args, rc).await,
        "upsert" => op_upsert(ctx, args, rc).await,
        "click_each" => op_click_each(ctx, args, rc).await,
        "clipboard_write" => op_clipboard_write(ctx, args, rc).await,
        "keyboard_press" => op_keyboard_press(ctx, args, rc).await,
        "keyboard_type" => op_keyboard_type(ctx, args, rc).await,
        "mouse_move" => op_mouse_move(ctx, args, rc).await,
        "mouse_down" => op_mouse_button(ctx, args, rc, true).await,
        "mouse_up" => op_mouse_button(ctx, args, rc, false).await,
        "mouse_click" => op_mouse_click(ctx, args, rc).await,
        "mouse_drag" => op_mouse_drag(ctx, args, rc).await,
        "mouse_scroll" => op_mouse_scroll(ctx, args, rc).await,
        "minimize" | "maximize" | "restore" => op_window_state(ctx, op, args, rc).await,
        "append" => grid::append(ctx, args, rc).await,
        "write_matrix" => grid::write_matrix(ctx, args, rc).await,
        "keyboard_down" => op_keyboard_hold(ctx, args, rc, true).await,
        "keyboard_up" => op_keyboard_hold(ctx, args, rc, false).await,
        _ => Err(unsupported(format!("unknown desktop action {op:?}"))),
    }
}

// ---------------------------------------------------------------------------------------------
// Fused element actions: guard -> resolve -> baseline -> input -> until
// ---------------------------------------------------------------------------------------------

struct Fused {
    guard: Option<Watch>,
    until: Option<Watch>,
    timeout: Duration,
    deadline: Instant,
    delivery: Delivery,
}

fn fused_args(args: &Value) -> Res<Fused> {
    let guard = match args.get("when").filter(|v| !v.is_null()) {
        Some(v) => Some(parse_guard(v)?),
        None => None,
    };
    let until = match args.get("until").filter(|v| !v.is_null()) {
        Some(v) => Some(parse_watch(v)?),
        None => None,
    };
    let timeout = timeout_arg(args, DEFAULT_TIMEOUT_S)?;
    Ok(Fused {
        guard,
        until,
        timeout,
        deadline: Instant::now() + timeout,
        delivery: delivery_arg(args)?,
    })
}

struct Ready {
    win: Win,
    tree: Option<Tree>,
    node: Option<usize>,
    states: Vec<LeafState>,
}

impl Ready {
    fn element(&self) -> Option<&Node> {
        self.tree.as_ref()?.nodes.get(self.node?)
    }
}

enum Prepared {
    Skip(Outcome),
    Go(Ready),
}

/// Check `when`, wait for the target (window or one element) and take the `until` baseline, all
/// from one moment's observations.
async fn prepare(ctx: &Ctx<'_>, loc: &Locator, fused: &Fused, shot: bool) -> Res<Prepared> {
    loop {
        let mut cache = Cache::default();
        if let Some(guard) = &fused.guard {
            if !check_guard(ctx, guard, &mut cache).await? {
                return Ok(Prepared::Skip(Outcome::skipped()));
            }
        }
        let found: Result<Ready, String> = if loc.path.is_empty() {
            match resolve_window(ctx, &loc.scope, &mut cache).await {
                Ok(win) => {
                    let tree = if shot {
                        Some(fetch_tree(ctx, &win, true, &mut cache).await?)
                    } else {
                        None
                    };
                    Ok(Ready {
                        win,
                        tree,
                        node: None,
                        states: Vec::new(),
                    })
                }
                Err(e) if is_missing(&e) => Err(e.trim_start_matches("LookupError: ").to_string()),
                Err(e) => return Err(e),
            }
        } else {
            match find_one(ctx, loc, shot, &mut cache).await? {
                Found::One(r, i) => Ok(Ready {
                    win: r.win,
                    tree: r.tree,
                    node: Some(i),
                    states: Vec::new(),
                }),
                Found::Missing(why) => Err(why),
            }
        };
        match found {
            Ok(mut ready) => {
                if let Some(until) = &fused.until {
                    let obs = sample(ctx, &until.leaves, &mut cache).await?;
                    ready.states = arm(&obs);
                }
                return Ok(Prepared::Go(ready));
            }
            Err(why) => {
                if Instant::now() >= fused.deadline || why.starts_with("stale target") {
                    if loc.optional {
                        return Ok(Prepared::Skip(Outcome::missing()));
                    }
                    return Err(lookup(why));
                }
            }
        }
        ctx.pause().await;
    }
}

async fn finish(ctx: &Ctx<'_>, fused: &Fused, mut states: Vec<LeafState>) -> Res<Outcome> {
    let Some(until) = &fused.until else {
        return Ok(Outcome::delivered());
    };
    match run_watch(ctx, until, &mut states, fused.deadline).await? {
        Ok(case) => Ok(Outcome::new("confirmed", json!(case), Value::Null)),
        Err(seen) => Err(timed_out(format!(
            "until= did not hold within {:.1}s; the input was delivered and may still take \
             effect; last observed: {seen}",
            fused.timeout.as_secs_f64()
        ))),
    }
}

fn is_stale(e: &str) -> bool {
    e.contains("stale target")
}

struct PointSpec {
    target: Value,
    x: f64,
    y: f64,
    capture: Option<String>,
    desktop: bool,
    /// The screen point of a capture-bound point, for when the capture no longer admits input.
    fallback: Option<FramePoint>,
}

/// A point of a capture in screen coordinates, with the captured window (pid, id, bounds) when
/// the capture was a window's.
#[derive(Clone, Debug)]
struct FramePoint {
    window: Option<(u32, u64, Rect)>,
    x: f64,
    y: f64,
}

fn point_spec(scope: &Scope) -> Res<Option<PointSpec>> {
    let Scope::Point {
        x,
        y,
        frame,
    } = scope
    else {
        return Ok(None);
    };
    let Some(fr) = frame else {
        return Ok(Some(PointSpec {
            target: desktop_target(),
            x: *x,
            y: *y,
            capture: None,
            desktop: true,
            fallback: None,
        }));
    };
    let ox = fr
        .pointer("/offset/x")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let oy = fr
        .pointer("/offset/y")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let capture = s(fr, "capture_id");
    let scale = f(fr, "scale").filter(|s| s.is_finite() && *s > 0.0);
    if s(fr, "space").as_deref() == Some("window") {
        let pid = fr
            .pointer("/window/pid")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid("frame point without its source window"))?;
        let id = fr
            .pointer("/window/id")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid("frame point without its source window"))?;
        let target = json!({"kind": "window", "pid": pid, "window_id": id});
        let fallback = match (rect_from(fr.pointer("/window/bounds")), scale) {
            (Some(bounds), Some(scale)) => Some(FramePoint {
                window: Some((pid as u32, id, bounds)),
                x: bounds.x + (x + ox) * scale,
                y: bounds.y + (y + oy) * scale,
            }),
            _ => None,
        };
        return Ok(Some(PointSpec {
            target,
            x: x + ox,
            y: y + oy,
            capture,
            desktop: false,
            fallback,
        }));
    }
    Ok(Some(PointSpec {
        target: desktop_target(),
        x: x + ox,
        y: y + oy,
        capture,
        desktop: true,
        fallback: scale.map(|scale| FramePoint {
            window: None,
            x: (x + ox) * scale,
            y: (y + oy) * scale,
        }),
    }))
}

/// Centre of the target in its window's screenshot pixels, read with a fresh screenshot so the
/// driver knows the pixel scale; points pass through unchanged.
async fn element_point(ctx: &Ctx<'_>, loc: &Locator) -> Res<PointSpec> {
    if let Some(p) = point_spec(&loc.scope)? {
        return Ok(p);
    }
    let mut cache = Cache::default();
    if loc.path.is_empty() {
        let win = resolve_window(ctx, &loc.scope, &mut cache).await?;
        let tree = fetch_tree(ctx, &win, true, &mut cache).await?;
        let (w, h) = tree.shot_size.ok_or_else(|| {
            runtime(format!(
                "no screenshot of {} for pointer input",
                win.label()
            ))
        })?;
        return Ok(PointSpec {
            target: win.target(),
            x: w / 2.0,
            y: h / 2.0,
            capture: tree.capture_id.clone(),
            desktop: false,
            fallback: None,
        });
    }
    match find_one(ctx, loc, true, &mut cache).await? {
        Found::One(r, i) => {
            let tree = r.tree()?;
            let node = &tree.nodes[i];
            let rect = node.shot.filter(|rect| rect.positive()).ok_or_else(|| {
                runtime(format!(
                    "{} {:?} has no on-screen position in {}",
                    node.role,
                    node.label.clone().unwrap_or_default(),
                    r.win.label()
                ))
            })?;
            let (x, y) = rect.center();
            Ok(PointSpec {
                target: r.win.target(),
                x,
                y,
                capture: tree.capture_id.clone(),
                desktop: false,
                fallback: None,
            })
        }
        Found::Missing(why) => Err(lookup(why)),
    }
}

/// Centre of the target in desktop coordinates (for gestures spanning windows).
async fn desktop_point(ctx: &Ctx<'_>, loc: &Locator) -> Res<(f64, f64)> {
    if let Some(p) = point_spec(&loc.scope)? {
        if p.desktop {
            return Ok((p.x, p.y));
        }
        return Err(invalid(
            "a frame point of a window cannot be combined with another window",
        ));
    }
    let mut cache = Cache::default();
    if loc.path.is_empty() {
        let win = resolve_window(ctx, &loc.scope, &mut cache).await?;
        return Ok(win.bounds.center());
    }
    match find_one(ctx, loc, false, &mut cache).await? {
        Found::One(r, i) => {
            let tree = r.tree()?;
            center_of(&tree.nodes[i]).ok_or_else(|| runtime("the target has no on-screen bounds"))
        }
        Found::Missing(why) => Err(lookup(why)),
    }
}

fn action_verb(action: &str) -> String {
    action
        .rsplit('.')
        .next()
        .unwrap_or(action)
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .flat_map(char::to_lowercase)
        .collect()
}

/// A list or table cell whose only activation is `activate`: firing it activates the row (opens
/// the file, submits the dialog), which is a double-click, not a click.
fn activates_like_double_click(node: &Node) -> bool {
    let verbs: Vec<String> = node.actions.iter().map(|a| action_verb(a)).collect();
    matches!(node.norm.as_str(), "tablecell" | "cell" | "gridcell")
        && verbs.iter().any(|v| v == "activate")
        && !verbs.iter().any(|v| {
            matches!(
                v.as_str(),
                "click" | "press" | "toggle" | "jump" | "check" | "uncheck" | "select"
            )
        })
}

/// Why a click on `node` needs the real pointer: an accessibility action can only fire the
/// element's default action, so the driver would turn a right-click into a press, a double-click
/// into one activation and a cell click into a row activation. Background routes by point fire
/// such actions too (a background middle click invokes the control on Windows).
fn pointer_only_click(node: Option<&Node>, button: &str, count: u64) -> Option<&'static str> {
    if button != "left" {
        Some("a right or middle click")
    } else if count != 1 {
        Some("a double or triple click")
    } else if node.is_some_and(activates_like_double_click) {
        Some("a click on this list or table cell (its accessibility action activates the row)")
    } else {
        None
    }
}

/// Click a resolved node: by element token when it has one, else at its on-screen centre.
async fn click_node(
    ctx: &Ctx<'_>,
    rc: &mut Receipt,
    loc: &Locator,
    ready: &Ready,
    button: &str,
    count: u64,
    delivery: Delivery,
) -> Res<()> {
    let why = pointer_only_click(ready.element(), button, count);
    let sent = match (why, delivery) {
        (Some(why), Delivery::Background) => {
            return Err(invalid(format!(
                "{why} needs real pointer input; background delivery may fire the element's \
                 default action instead"
            )))
        }
        (Some(_), _) => Delivery::Foreground,
        (None, delivery) => delivery,
    };
    if let Some(token) = token_of(ready) {
        let args = json!({
            "target": ready.win.target(), "element_token": token, "button": button, "count": count,
        });
        input(ctx, rc, "click", args, Some(sent)).await?;
    } else {
        let p = element_point(ctx, loc).await?;
        click_point(ctx, rc, &p, button, count, sent).await?;
    }
    if let (Some(why), Delivery::Auto) = (why, delivery) {
        rc.warn(format!("{why} was sent with the real pointer"));
    }
    Ok(())
}

async fn click_point(
    ctx: &Ctx<'_>,
    rc: &mut Receipt,
    p: &PointSpec,
    button: &str,
    count: u64,
    delivery: Delivery,
) -> Res<()> {
    let mut args =
        json!({"target": p.target, "x": p.x, "y": p.y, "button": button, "count": count});
    if let Some(capture) = &p.capture {
        args["capture_id"] = json!(capture);
    }
    let delivery = if p.desktop {
        Delivery::Foreground
    } else {
        delivery
    };
    match input(ctx, rc, "click", args, Some(delivery)).await {
        Ok(_) => {}
        Err(e)
            if !rc.dispatched
                && !rc.unknown
                && delivery != Delivery::Background
                && e.contains("capture_not_found") =>
        {
            let Some(point) = &p.fallback else {
                return Err(e);
            };
            click_frame_point(ctx, rc, point, button, count).await?;
        }
        Err(e) => return Err(e),
    }
    if rc.route.as_deref() == Some("synthetic_events") {
        rc.warn(
            "the click was sent as synthetic events, which some toolkits (Tk) ignore; check \
             its effect, or click with delivery=\"foreground\"",
        );
    }
    Ok(())
}

/// The visible window in front of `win` whose area holds screen point (x, y). Without a stacking
/// order any other visible window there counts.
fn covering_window<'a>(wins: &'a [Win], win: &Win, x: f64, y: f64) -> Option<&'a Win> {
    normal_windows(wins).into_iter().find(|w| {
        w.id != win.id
            && w.visible()
            && w.bounds.contains(x, y)
            && match (w.z, win.z) {
                (Some(front), Some(own)) => front > own,
                _ => true,
            }
    })
}

/// A capture-bound click the driver no longer admits (a capture admits one click, and a later
/// read of its window retires it): click the same screen point with the real pointer, after
/// checking that the captured window is still on screen where it was and that no other window
/// covers the point. The caller never takes this route for a background request.
async fn click_frame_point(
    ctx: &Ctx<'_>,
    rc: &mut Receipt,
    point: &FramePoint,
    button: &str,
    count: u64,
) -> Res<()> {
    let mut cache = Cache::default();
    let wins = windows_cached(ctx, &mut cache).await?;
    if let Some((pid, id, bounds)) = &point.window {
        let win = wins
            .iter()
            .find(|w| w.id == *id && w.pid == *pid)
            .ok_or_else(|| lookup("stale target: the captured window closed; capture it again"))?;
        if !win.visible() {
            return Err(lookup(
                "stale target: the captured window is no longer on screen (minimized or on \
                 another workspace); capture it again",
            ));
        }
        if !near_rect(&win.bounds, bounds, 2.0) {
            return Err(lookup(
                "stale target: the captured window moved or was resized since the capture; \
                 capture it again",
            ));
        }
        if !bounds.contains(point.x, point.y) {
            return Err(invalid("the point lies outside the captured window"));
        }
        if let Some(cover) = covering_window(&wins, win, point.x, point.y) {
            return Err(runtime(format!(
                "{} covers that point of the captured window; focus() the window and capture it \
                 again",
                cover.label()
            )));
        }
    }
    rc.warn(
        "the capture no longer admits input (a capture admits one click); clicked the same \
         screen point after checking that the window had not moved and nothing covered it",
    );
    let args = json!({
        "target": desktop_target(), "x": point.x, "y": point.y, "button": button, "count": count,
    });
    input(ctx, rc, "click", args, Some(Delivery::Foreground)).await?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Pointer actions
// ---------------------------------------------------------------------------------------------

/// `when` + `until` baseline for targets that need no resolution (points). `None` = skipped.
async fn guard_and_arm(ctx: &Ctx<'_>, fused: &Fused) -> Res<Option<Vec<LeafState>>> {
    let mut cache = Cache::default();
    if let Some(guard) = &fused.guard {
        if !check_guard(ctx, guard, &mut cache).await? {
            return Ok(None);
        }
    }
    match &fused.until {
        Some(until) => Ok(Some(arm(&sample(ctx, &until.leaves, &mut cache).await?))),
        None => Ok(Some(Vec::new())),
    }
}

fn ready_point(ready: &Ready) -> Res<PointSpec> {
    let tree = ready
        .tree
        .as_ref()
        .ok_or_else(|| runtime("internal: no screenshot read for pointer input"))?;
    let rect = match ready.node {
        Some(i) => {
            let node = &tree.nodes[i];
            node.shot.filter(|r| r.positive()).ok_or_else(|| {
                runtime(format!(
                    "{} {:?} has no on-screen position in {}",
                    node.role,
                    node.label.clone().unwrap_or_default(),
                    ready.win.label()
                ))
            })?
        }
        None => {
            let (w, h) = tree
                .shot_size
                .ok_or_else(|| runtime(format!("no screenshot of {}", ready.win.label())))?;
            Rect {
                x: 0.0,
                y: 0.0,
                w,
                h,
            }
        }
    };
    let (x, y) = rect.center();
    Ok(PointSpec {
        target: ready.win.target(),
        x,
        y,
        capture: tree.capture_id.clone(),
        desktop: false,
        fallback: None,
    })
}

/// Resolve a pointer target to a point (with `when` checked and `until` armed).
async fn pointer_target(
    ctx: &Ctx<'_>,
    loc: &Locator,
    fused: &Fused,
) -> Res<Result<(PointSpec, Vec<LeafState>), Outcome>> {
    if let Some(p) = point_spec(&loc.scope)? {
        return Ok(match guard_and_arm(ctx, fused).await? {
            Some(states) => Ok((p, states)),
            None => Err(Outcome::skipped()),
        });
    }
    match prepare(ctx, loc, fused, true).await? {
        Prepared::Skip(outcome) => Ok(Err(outcome)),
        Prepared::Go(ready) => {
            let p = ready_point(&ready)?;
            Ok(Ok((p, ready.states)))
        }
    }
}

async fn op_click(ctx: &Ctx<'_>, args: &Value, rc: &mut Receipt) -> Res<Outcome> {
    let loc = target_loc(args)?;
    let button = button_arg(args)?;
    let count = count_arg(args)?;
    let fused = fused_args(args)?;
    if let Some(p) = point_spec(&loc.scope)? {
        // A background middle click at a point invokes the control there on Windows.
        let delivery =
            match (button.as_str(), fused.delivery) {
                ("middle", Delivery::Background) => return Err(invalid(
                    "a middle click needs real pointer input; background delivery may fire the \
                     default action of the control at the point instead",
                )),
                ("middle", _) => Delivery::Foreground,
                (_, delivery) => delivery,
            };
        let Some(states) = guard_and_arm(ctx, &fused).await? else {
            return Ok(Outcome::skipped());
        };
        click_point(ctx, rc, &p, &button, count, delivery).await?;
        return finish(ctx, &fused, states).await;
    }
    for attempt in 0..2 {
        let ready = match prepare(ctx, &loc, &fused, false).await? {
            Prepared::Skip(outcome) => return Ok(outcome),
            Prepared::Go(ready) => ready,
        };
        match click_node(ctx, rc, &loc, &ready, &button, count, fused.delivery).await {
            Ok(()) => return finish(ctx, &fused, ready.states).await,
            Err(e) if attempt == 0 && is_stale(&e) && !rc.dispatched && !rc.unknown => continue,
            Err(e) => return Err(e),
        }
    }
    Err(lookup(
        "stale target: the element kept changing while it was being clicked",
    ))
}

async fn op_hover(ctx: &Ctx<'_>, args: &Value, rc: &mut Receipt) -> Res<Outcome> {
    let loc = target_loc(args)?;
    let fused = fused_args(args)?;
    let (p, states) = match pointer_target(ctx, &loc, &fused).await? {
        Ok(found) => found,
        Err(outcome) => return Ok(outcome),
    };
    input(
        ctx,
        rc,
        "move_cursor",
        json!({"target": p.target, "x": p.x, "y": p.y}),
        None,
    )
    .await?;
    finish(ctx, &fused, states).await
}

async fn op_drag(ctx: &Ctx<'_>, args: &Value, rc: &mut Receipt) -> Res<Outcome> {
    let loc = target_loc(args)?;
    let to = parse_locator(arg(args, "to")?)?;
    let fused = fused_args(args)?;
    let (from_p, states) = match pointer_target(ctx, &loc, &fused).await? {
        Ok(found) => found,
        Err(outcome) => return Ok(outcome),
    };
    let to_p = element_point(ctx, &to).await?;
    if !from_p.desktop && !to_p.desktop && from_p.target == to_p.target {
        let drag = json!({
            "target": from_p.target, "from_x": from_p.x, "from_y": from_p.y,
            "to_x": to_p.x, "to_y": to_p.y,
        });
        input(ctx, rc, "drag", drag, Some(fused.delivery)).await?;
    } else {
        let (fx, fy) = desktop_point(ctx, &loc).await?;
        let (tx, ty) = desktop_point(ctx, &to).await?;
        let drag = json!({
            "target": desktop_target(), "from_x": fx, "from_y": fy, "to_x": tx, "to_y": ty,
        });
        input(ctx, rc, "drag", drag, Some(Delivery::Foreground)).await?;
    }
    finish(ctx, &fused, states).await
}

fn scroll_moves(args: &Value) -> Res<Vec<(&'static str, u64)>> {
    let dy = opt_num(args, "dy")?.unwrap_or(0.0);
    let dx = opt_num(args, "dx")?.unwrap_or(0.0);
    let amount = |d: f64| (d.abs().round() as u64).clamp(1, 50);
    let mut moves = Vec::new();
    if dy != 0.0 {
        moves.push((if dy > 0.0 { "down" } else { "up" }, amount(dy)));
    }
    if dx != 0.0 {
        moves.push((if dx > 0.0 { "right" } else { "left" }, amount(dx)));
    }
    if moves.is_empty() {
        return Err(invalid("scroll() needs dy= or dx="));
    }
    Ok(moves)
}

fn by_arg(args: &Value) -> Res<Option<String>> {
    match s(args, "by") {
        None => Ok(None),
        Some(by) if by == "line" || by == "page" => Ok(Some(by)),
        Some(other) => Err(invalid(format!(
            "by= must be 'line' or 'page', not {other:?}"
        ))),
    }
}

async fn scroll_at(
    ctx: &Ctx<'_>,
    rc: &mut Receipt,
    p: &PointSpec,
    direction: &str,
    amount: u64,
    by: Option<&str>,
    delivery: Delivery,
) -> Res<()> {
    let mut scroll = json!({
        "target": p.target, "direction": direction, "amount": amount, "x": p.x, "y": p.y,
    });
    if let Some(by) = by {
        scroll["by"] = json!(by);
    }
    let delivery = if p.desktop {
        Delivery::Foreground
    } else {
        delivery
    };
    input(ctx, rc, "scroll", scroll, Some(delivery)).await?;
    Ok(())
}

async fn op_scroll(ctx: &Ctx<'_>, args: &Value, rc: &mut Receipt) -> Res<Outcome> {
    let loc = target_loc(args)?;
    let moves = scroll_moves(args)?;
    let by = by_arg(args)?;
    let fused = fused_args(args)?;
    let (p, states) = match pointer_target(ctx, &loc, &fused).await? {
        Ok(found) => found,
        Err(outcome) => return Ok(outcome),
    };
    for (direction, amount) in moves {
        scroll_at(
            ctx,
            rc,
            &p,
            direction,
            amount,
            by.as_deref(),
            fused.delivery,
        )
        .await?;
    }
    finish(ctx, &fused, states).await
}

fn scroll_container(tree: &Tree, i: usize) -> Option<usize> {
    let mut cur = parent_of(tree, i);
    let mut steps = 0;
    while let Some(p) = cur {
        let node = &tree.nodes[p];
        let scrolls =
            in_category(node, "scroll") || in_category(node, "table") || in_category(node, "list");
        if scrolls && node.frame.is_some_and(|r| r.positive()) {
            return Some(p);
        }
        steps += 1;
        if steps > ANCESTOR_LIMIT {
            return None;
        }
        cur = parent_of(tree, p);
    }
    None
}

async fn op_scroll_into_view(ctx: &Ctx<'_>, args: &Value, rc: &mut Receipt) -> Res<Outcome> {
    let loc = target_loc(args)?;
    if loc.path.is_empty() {
        return Err(invalid("scroll_into_view() needs an element"));
    }
    let timeout = timeout_arg(args, DEFAULT_TIMEOUT_S)?;
    let deadline = Instant::now() + timeout;
    let delivery = delivery_arg(args)?;
    let mut scrolled = false;
    loop {
        let mut cache = Cache::default();
        let (r, i) = match find_one(ctx, &loc, true, &mut cache).await? {
            Found::One(r, i) => (r, i),
            Found::Missing(why) => return Err(lookup(why)),
        };
        let tree = r.tree()?;
        let frame = tree.nodes[i]
            .frame
            .ok_or_else(|| runtime("the target reports no bounds, so its visibility is unknown"))?;
        let container = scroll_container(tree, i);
        let view = container
            .and_then(|c| tree.nodes[c].frame)
            .unwrap_or(r.win.bounds);
        if frame.inside(&view) {
            return Ok(if scrolled {
                Outcome::new("confirmed", json!("matched"), Value::Null)
            } else {
                Outcome::unchanged()
            });
        }
        if Instant::now() >= deadline {
            return Err(timed_out(format!(
                "scroll_into_view() did not bring the target into view within {:.1}s",
                timeout.as_secs_f64()
            )));
        }
        let direction = if frame.y < view.y {
            "up"
        } else if frame.y + frame.h > view.y + view.h {
            "down"
        } else if frame.x < view.x {
            "left"
        } else {
            "right"
        };
        let area = container
            .and_then(|c| tree.nodes[c].shot)
            .filter(|r| r.positive())
            .or_else(|| {
                tree.shot_size.map(|(w, h)| Rect {
                    x: 0.0,
                    y: 0.0,
                    w,
                    h,
                })
            })
            .ok_or_else(|| runtime("no screenshot to place the scroll"))?;
        let (x, y) = area.center();
        let p = PointSpec {
            target: r.win.target(),
            x,
            y,
            capture: None,
            desktop: false,
            fallback: None,
        };
        scroll_at(ctx, rc, &p, direction, 3, None, delivery).await?;
        scrolled = true;
        ctx.pause().await;
    }
}

// ---------------------------------------------------------------------------------------------
// Keyboard
// ---------------------------------------------------------------------------------------------

const MODIFIERS: &[&str] = &["ctrl", "alt", "shift", "cmd", "fn"];

fn key_alias(token: &str) -> String {
    let t = token.trim().to_lowercase();
    match t.as_str() {
        "control" | "ctl" => "ctrl".into(),
        "command" | "meta" | "super" | "win" | "windows" => "cmd".into(),
        "option" | "opt" => "alt".into(),
        "return" => "enter".into(),
        "esc" => "escape".into(),
        "mod" | "primary" => {
            if std::env::consts::OS == "macos" {
                "cmd".into()
            } else {
                "ctrl".into()
            }
        }
        _ => t,
    }
}

/// "Ctrl+Shift+S" -> ("s", ["ctrl", "shift"]); "Ctrl++" -> ("plus", ["ctrl"]).
fn parse_chord(chord: &str) -> Res<(String, Vec<String>)> {
    let trimmed = chord.trim();
    if trimmed.is_empty() {
        return Err(invalid("press() needs a key such as 'Enter' or 'Ctrl+S'"));
    }
    if trimmed == "+" {
        return Ok(("plus".into(), Vec::new()));
    }
    let (body, plus_key) = match trimmed.strip_suffix("++") {
        Some(head) => (head, true),
        None => (trimmed, false),
    };
    let mut tokens: Vec<String> = body.split('+').map(key_alias).collect();
    if plus_key {
        tokens.push("plus".into());
    }
    if tokens.iter().any(|t| t.is_empty()) {
        return Err(invalid(format!("malformed key chord {chord:?}")));
    }
    let key = tokens.pop().unwrap_or_default();
    for m in &tokens {
        if !MODIFIERS.contains(&m.as_str()) {
            return Err(invalid(format!(
                "{m:?} is not a modifier in {chord:?}; use ctrl, alt, shift, cmd or mod"
            )));
        }
    }
    Ok((key, tokens))
}

fn token_of(ready: &Ready) -> Option<String> {
    ready.element()?.token.clone()
}

async fn op_press(ctx: &Ctx<'_>, args: &Value, rc: &mut Receipt) -> Res<Outcome> {
    let loc = target_loc(args)?;
    let (key, mods) = parse_chord(&s(args, "chord").unwrap_or_default())?;
    let fused = fused_args(args)?;
    let ready = match prepare(ctx, &loc, &fused, false).await? {
        Prepared::Skip(outcome) => return Ok(outcome),
        Prepared::Go(ready) => ready,
    };
    let mut press = json!({"key": key, "target": ready.win.target()});
    if !mods.is_empty() {
        press["modifiers"] = json!(mods);
    }
    if let Some(token) = token_of(&ready) {
        press["element_token"] = json!(token);
    }
    input(ctx, rc, "press_key", press, Some(fused.delivery)).await?;
    finish(ctx, &fused, ready.states).await
}

async fn op_type(ctx: &Ctx<'_>, args: &Value, rc: &mut Receipt) -> Res<Outcome> {
    let loc = target_loc(args)?;
    let text = s(args, "text").unwrap_or_default();
    let fused = fused_args(args)?;
    let ready = match prepare(ctx, &loc, &fused, false).await? {
        Prepared::Skip(outcome) => return Ok(outcome),
        Prepared::Go(ready) => ready,
    };
    if text.is_empty() {
        return Ok(Outcome::unchanged());
    }
    let mut typing = json!({"text": text, "target": ready.win.target()});
    if let Some(token) = token_of(&ready) {
        typing["element_token"] = json!(token);
    }
    input(ctx, rc, "type_text", typing, Some(fused.delivery)).await?;
    finish(ctx, &fused, ready.states).await
}

async fn op_keyboard_press(ctx: &Ctx<'_>, args: &Value, rc: &mut Receipt) -> Res<Outcome> {
    let (key, mods) = parse_chord(&s(args, "chord").unwrap_or_default())?;
    let mut press = json!({"key": key, "target": desktop_target()});
    if !mods.is_empty() {
        press["modifiers"] = json!(mods);
    }
    input(ctx, rc, "press_key", press, Some(Delivery::Foreground)).await?;
    Ok(Outcome::delivered())
}

async fn op_keyboard_type(ctx: &Ctx<'_>, args: &Value, rc: &mut Receipt) -> Res<Outcome> {
    let text = s(args, "text").unwrap_or_default();
    if text.is_empty() {
        return Ok(Outcome::unchanged());
    }
    let typing = json!({"text": text, "target": desktop_target()});
    input(ctx, rc, "type_text", typing, Some(Delivery::Foreground)).await?;
    Ok(Outcome::delivered())
}

// ---------------------------------------------------------------------------------------------
// Desired state: set / select / clear / fill
// ---------------------------------------------------------------------------------------------

enum Expect {
    Bool(bool),
    Text(String),
    Selected,
}

impl Expect {
    fn holds(&self, tree: &Tree, i: usize) -> bool {
        let node = &tree.nodes[i];
        match self {
            Expect::Bool(want) => toggle_state(node) == Some(*want),
            Expect::Text(want) => value_eq(
                node.value.as_deref().unwrap_or(""),
                want,
                holds_number(node),
            ),
            Expect::Selected => node.selected == Some(true),
        }
    }

    fn describe(&self) -> String {
        match self {
            Expect::Bool(want) => format!("checked={want}"),
            Expect::Text(want) => format!("{want:?}"),
            Expect::Selected => "selected".into(),
        }
    }
}

/// Read the target back until it shows the expected state (at least ~1.5 s after the write).
async fn confirm(
    ctx: &Ctx<'_>,
    loc: &Locator,
    ready: &Ready,
    deadline: Instant,
    expect: &Expect,
) -> Res<Outcome> {
    let original = ready
        .element()
        .ok_or_else(|| invalid("confirmation needs an element"))?;
    let until = deadline.max(Instant::now() + Duration::from_millis(1500));
    let mut last = String::from("nothing (target not found)");
    let mut readable = false;
    let mut window_gone = false;
    loop {
        let mut cache = Cache::default();
        let current = match find_one(ctx, loc, false, &mut cache).await? {
            Found::One(r, i) => {
                let tree = r.tree()?;
                let current = &tree.nodes[i];
                if r.win.id != ready.win.id
                    || r.win.pid != ready.win.pid
                    || current.norm != original.norm
                    || current.actionable != original.actionable
                    || (original.automation_id.is_some()
                        && current.automation_id != original.automation_id)
                {
                    return Err(lookup(
                        "the input was delivered but the locator now resolves to a different control",
                    ));
                }
                Some((tree.clone(), i))
            }
            Found::Missing(_) => match refind_in_place(ctx, ready, original, &mut cache).await? {
                Refound::At(tree, i) => Some((tree, i)),
                Refound::WindowGone => {
                    window_gone = true;
                    None
                }
                Refound::No => None,
            },
        };
        if let Some((tree, i)) = current {
            window_gone = false;
            let value = node_value(&tree, i).unwrap_or(Value::Null);
            if expect.holds(&tree, i) {
                return Ok(Outcome::new("confirmed", Value::Null, value));
            }
            last = value_text(&value);
            readable |= !last.trim().is_empty();
        }
        if Instant::now() >= until {
            if window_gone {
                return Err(runtime(format!(
                    "the input was delivered, but {} closed before {} could be read back; \
                     the write may have submitted a dialog",
                    ready.win.label(),
                    expect.describe()
                )));
            }
            if !readable && matches!(expect, Expect::Text(_)) && in_category(original, "combo") {
                ctx.note(format!(
                    "{} does not expose its selection, so {} could not be read back",
                    original.role,
                    expect.describe()
                ));
                return Ok(Outcome::delivered());
            }
            return Err(runtime(format!(
                "the input was delivered but the target did not reach {}; it reads {last:?}",
                expect.describe()
            )));
        }
        ctx.pause().await;
    }
}

enum Refound {
    At(Tree, usize),
    WindowGone,
    No,
}

/// The written control again when the locator lost it because its name followed its new
/// contents (an entry labelled by its own text): the one control of the same role and kind at
/// the same place in the same window. Used only to read a value back, never to send input.
async fn refind_in_place(
    ctx: &Ctx<'_>,
    ready: &Ready,
    original: &Node,
    cache: &mut Cache,
) -> Res<Refound> {
    let wins = match windows_cached(ctx, cache).await {
        Ok(wins) => wins,
        Err(e) if fatal(&e) => return Err(e),
        Err(_) => return Ok(Refound::No),
    };
    if !wins
        .iter()
        .any(|w| w.id == ready.win.id && w.pid == ready.win.pid)
    {
        return Ok(Refound::WindowGone);
    }
    let Some(frame) = original.frame.filter(Rect::positive) else {
        return Ok(Refound::No);
    };
    let tree = match fetch_tree(ctx, &ready.win, false, cache).await {
        Ok(tree) => tree,
        Err(e) if fatal(&e) => return Err(e),
        Err(_) => return Ok(Refound::No),
    };
    let same: Vec<usize> = tree
        .nodes
        .iter()
        .enumerate()
        .filter(|(_, n)| {
            n.norm == original.norm
                && n.actionable == original.actionable
                && n.automation_id == original.automation_id
                && n.frame.is_some_and(|f| near_rect(&f, &frame, 2.0))
        })
        .map(|(i, _)| i)
        .collect();
    Ok(match same.as_slice() {
        [i] => Refound::At(tree, *i),
        _ => Refound::No,
    })
}

async fn set_node(
    ctx: &Ctx<'_>,
    rc: &mut Receipt,
    loc: &Locator,
    ready: &Ready,
    desired: &Value,
    fused: &Fused,
) -> Res<Outcome> {
    let node = ready
        .element()
        .ok_or_else(|| invalid("set() needs an element, not a window"))?;
    if is_toggle(node) {
        let want = match desired {
            Value::Bool(v) => *v,
            other => parse_toggle(&value_text(other))
                .ok_or_else(|| invalid("a checkbox or radio button takes True or False"))?,
        };
        let have = toggle_state(node).ok_or_else(|| {
            runtime("this control does not expose its checked state; use click() to toggle it explicitly")
        })?;
        if have == want {
            return Ok(Outcome::unchanged());
        }
        if in_category(node, "radio") && !want {
            return Err(invalid(
                "a radio button cannot be cleared with set(False); select another option",
            ));
        }
        click_node(ctx, rc, loc, ready, "left", 1, fused.delivery).await?;
        return confirm(ctx, loc, ready, fused.deadline, &Expect::Bool(want)).await;
    }
    let want = value_text(desired);
    if node.value.is_some()
        && value_eq(
            node.value.as_deref().unwrap_or(""),
            &want,
            holds_number(node),
        )
    {
        return Ok(Outcome::unchanged());
    }
    if in_category(node, "combo") {
        return choose_option(ctx, rc, loc, ready, &want, fused).await;
    }
    let token = node.token.clone().ok_or_else(|| {
        runtime(format!(
            "the {} {:?} cannot receive a value (no element handle); try click() then type()",
            node.role,
            node.label.clone().unwrap_or_default()
        ))
    })?;
    let write = json!({
        "pid": ready.win.pid, "window_id": ready.win.id, "element_token": token, "value": want,
    });
    match input(ctx, rc, "set_value", write, Some(fused.delivery)).await {
        Ok(_) => {}
        Err(e)
            if !rc.dispatched
                && !rc.unknown
                && no_write_route(&e)
                && in_category(node, "field")
                && fused.delivery != Delivery::Background =>
        {
            retype_value(ctx, rc, ready, &token, &want).await?;
        }
        Err(e) => return Err(e),
    }
    confirm(ctx, loc, ready, fused.deadline, &Expect::Text(want)).await
}

/// The driver refused a value write because the control has no accessibility write route.
fn no_write_route(e: &str) -> bool {
    e.contains("set_value_unavailable") || e.contains("no_value_route")
}

/// `set()` of a text field without an accessibility write route (web inputs): select its text
/// and type the value, as a user would. The keys go in the foreground and address the element,
/// so the driver focuses it first and refuses when it cannot; a background key route could land
/// in another control. The caller reads the value back.
async fn retype_value(
    ctx: &Ctx<'_>,
    rc: &mut Receipt,
    ready: &Ready,
    token: &str,
    want: &str,
) -> Res<()> {
    rc.warn("the field has no accessibility write route; its text was selected and retyped");
    rc.multi = true;
    let (key, modifiers) = parse_chord("Mod+A")?;
    let target = ready.win.target();
    let select_all =
        json!({"key": key, "modifiers": modifiers, "target": target, "element_token": token});
    input(ctx, rc, "press_key", select_all, Some(Delivery::Foreground)).await?;
    if want.is_empty() {
        let erase = json!({"key": "backspace", "target": target, "element_token": token});
        input(ctx, rc, "press_key", erase, Some(Delivery::Foreground)).await?;
    } else {
        let typing = json!({"text": want, "target": target, "element_token": token});
        input(ctx, rc, "type_text", typing, Some(Delivery::Foreground)).await?;
    }
    Ok(())
}

/// Find a list/menu item named `want` in the window or a popup window of the same process.
async fn find_option(
    ctx: &Ctx<'_>,
    win: &Win,
    want: &str,
    cache: &mut Cache,
) -> Res<Option<(Win, Tree, usize)>> {
    let wins = windows_cached(ctx, cache).await?;
    let mut others: Vec<&Win> = normal_windows(&wins)
        .into_iter()
        .filter(|w| w.pid == win.pid && w.id != win.id && w.visible())
        .collect();
    sort_front_to_back(&mut others);
    let mut order: Vec<Win> = others.into_iter().take(3).cloned().collect();
    order.push(win.clone());
    let step = Step {
        role: Some("item".into()),
        name: Some(want.to_string()),
        raw: json!({"kind": "find", "role": "item", "name": want}),
        ..Step::default()
    };
    for w in order {
        let tree = fetch_tree(ctx, &w, false, cache).await?;
        let found = find_in_units(&tree, &[Unit::whole()], &step);
        if let Some(&i) = found.first() {
            return Ok(Some((w, tree, i)));
        }
    }
    Ok(None)
}

async fn choose_option(
    ctx: &Ctx<'_>,
    rc: &mut Receipt,
    loc: &Locator,
    ready: &Ready,
    want: &str,
    fused: &Fused,
) -> Res<Outcome> {
    if let Some(token) = token_of(ready) {
        let write = json!({
            "pid": ready.win.pid, "window_id": ready.win.id, "element_token": token, "value": want,
        });
        match input(ctx, rc, "set_value", write, Some(fused.delivery)).await {
            Ok(_) => {
                return confirm(
                    ctx,
                    loc,
                    ready,
                    fused.deadline,
                    &Expect::Text(want.to_string()),
                )
                .await
            }
            // Fall back to opening the list only when set_value provably sent nothing.
            Err(e) if fatal(&e) || rc.unknown => return Err(e),
            Err(_) => {}
        }
    }
    click_node(ctx, rc, loc, ready, "left", 1, fused.delivery).await?;
    let deadline = fused.deadline.max(Instant::now() + Duration::from_secs(2));
    loop {
        let mut cache = Cache::default();
        if let Some((win, tree, item)) = find_option(ctx, &ready.win, want, &mut cache).await? {
            let token = tree.nodes[item].token.clone().ok_or_else(|| {
                runtime(format!(
                    "the option {want:?} is visible but cannot be activated"
                ))
            })?;
            let click = json!({"target": win.target(), "element_token": token, "button": "left", "count": 1});
            input(ctx, rc, "click", click, Some(fused.delivery)).await?;
            return confirm(
                ctx,
                loc,
                ready,
                fused.deadline,
                &Expect::Text(want.to_string()),
            )
            .await;
        }
        if Instant::now() >= deadline {
            return Err(lookup(format!(
                "no option {want:?} appeared after opening the list"
            )));
        }
        ctx.pause().await;
    }
}

async fn with_until(
    ctx: &Ctx<'_>,
    fused: &Fused,
    states: Vec<LeafState>,
    out: Outcome,
) -> Res<Outcome> {
    if fused.until.is_none() {
        return Ok(out);
    }
    let fin = finish(ctx, fused, states).await?;
    let effect = if out.effect == "unchanged" {
        out.effect
    } else {
        fin.effect
    };
    Ok(Outcome {
        effect,
        case: fin.case,
        value: out.value,
    })
}

async fn op_set(ctx: &Ctx<'_>, args: &Value, rc: &mut Receipt) -> Res<Outcome> {
    let loc = target_loc(args)?;
    let desired = args
        .get("value")
        .filter(|v| !v.is_null())
        .cloned()
        .ok_or_else(|| invalid("set() needs a value"))?;
    let fused = fused_args(args)?;
    let ready = match prepare(ctx, &loc, &fused, false).await? {
        Prepared::Skip(outcome) => return Ok(outcome),
        Prepared::Go(ready) => ready,
    };
    let out = set_node(ctx, rc, &loc, &ready, &desired, &fused).await?;
    with_until(ctx, &fused, ready.states, out).await
}

async fn op_clear(ctx: &Ctx<'_>, args: &Value, rc: &mut Receipt) -> Res<Outcome> {
    let loc = target_loc(args)?;
    let fused = fused_args(args)?;
    let ready = match prepare(ctx, &loc, &fused, false).await? {
        Prepared::Skip(outcome) => return Ok(outcome),
        Prepared::Go(ready) => ready,
    };
    let out = set_node(ctx, rc, &loc, &ready, &json!(""), &fused).await?;
    with_until(ctx, &fused, ready.states, out).await
}

async fn select_node(
    ctx: &Ctx<'_>,
    rc: &mut Receipt,
    loc: &Locator,
    ready: &Ready,
    fused: &Fused,
) -> Res<Outcome> {
    let node = ready
        .element()
        .ok_or_else(|| invalid("select() needs an element"))?;
    let toggle = is_toggle(node);
    if (toggle && toggle_state(node) == Some(true)) || node.selected == Some(true) {
        return Ok(Outcome::unchanged());
    }
    let expect = if toggle {
        Some(Expect::Bool(true))
    } else if node.selected.is_some() {
        Some(Expect::Selected)
    } else {
        None
    };
    click_node(ctx, rc, loc, ready, "left", 1, fused.delivery).await?;
    match expect {
        Some(expect) => confirm(ctx, loc, ready, fused.deadline, &expect).await,
        None => Ok(Outcome::delivered()),
    }
}

fn child_step(role: &str, name: &str) -> Step {
    Step {
        role: Some(role.to_string()),
        name: Some(name.to_string()),
        raw: json!({"kind": "find", "role": role, "name": name}),
        ..Step::default()
    }
}

async fn op_select(ctx: &Ctx<'_>, args: &Value, rc: &mut Receipt) -> Res<Outcome> {
    let loc = target_loc(args)?;
    let fused = fused_args(args)?;
    let option = args.get("option").filter(|v| !v.is_null()).cloned();
    let ready = match prepare(ctx, &loc, &fused, false).await? {
        Prepared::Skip(outcome) => return Ok(outcome),
        Prepared::Go(ready) => ready,
    };
    let is_combo = ready
        .element()
        .is_some_and(|node| in_category(node, "combo"));
    let out = match option {
        Some(option) if is_combo => set_node(ctx, rc, &loc, &ready, &option, &fused).await?,
        Some(option) => {
            let mut item_loc = loc.clone();
            item_loc.path.push(child_step("item", &value_text(&option)));
            let sub = Fused {
                guard: None,
                until: None,
                timeout: fused.timeout,
                deadline: fused.deadline,
                delivery: fused.delivery,
            };
            let item = match prepare(ctx, &item_loc, &sub, false).await? {
                Prepared::Skip(outcome) => return Ok(outcome),
                Prepared::Go(item) => item,
            };
            select_node(ctx, rc, &item_loc, &item, &fused).await?
        }
        None => select_node(ctx, rc, &loc, &ready, &fused).await?,
    };
    with_until(ctx, &fused, ready.states, out).await
}

/// A form control by its accessible name, else the one nearest to a visible label text.
async fn find_field(
    ctx: &Ctx<'_>,
    scope: &Locator,
    label: &str,
    toggle: bool,
    fused: &Fused,
) -> Res<(Locator, Ready)> {
    let role = if toggle { "toggle" } else { "formfield" };
    let mut by_name = scope.clone();
    by_name.path.push(child_step(role, label));
    let mut by_label = scope.clone();
    let mut near = Step {
        role: Some(role.to_string()),
        raw: json!({"kind": "find", "role": role, "near": {"path": [{"kind": "find", "role": "text", "name": label}], "max": 400}}),
        ..Step::default()
    };
    near.near = Some((vec![child_step("text", label)], Some(400.0)));
    by_label.path.push(near);
    loop {
        let mut cache = Cache::default();
        match find_one(ctx, &by_name, false, &mut cache).await? {
            Found::One(r, i) => {
                let ready = Ready {
                    win: r.win,
                    tree: r.tree,
                    node: Some(i),
                    states: Vec::new(),
                };
                return Ok((by_name, ready));
            }
            Found::Missing(_) => {}
        }
        match find_one(ctx, &by_label, false, &mut cache).await {
            Ok(Found::One(r, i)) => {
                let ready = Ready {
                    win: r.win,
                    tree: r.tree,
                    node: Some(i),
                    states: Vec::new(),
                };
                return Ok((by_label, ready));
            }
            Ok(Found::Missing(_)) => {}
            Err(e) if is_lookup(&e) => {}
            Err(e) => return Err(e),
        }
        if Instant::now() >= fused.deadline {
            return Err(lookup(format!(
                "no form field labelled {label:?} in {}",
                describe_locator(Some(&scope.raw))
            )));
        }
        ctx.pause().await;
    }
}

async fn op_fill(ctx: &Ctx<'_>, args: &Value, rc: &mut Receipt) -> Res<Outcome> {
    rc.multi = true;
    let scope = target_loc(args)?;
    let fields = args
        .get("fields")
        .and_then(Value::as_array)
        .cloned()
        .ok_or_else(|| invalid("fill() needs a mapping of labels to values"))?;
    let fused = fused_args(args)?;
    let mut cache = Cache::default();
    let states = match &fused.until {
        Some(until) => arm(&sample(ctx, &until.leaves, &mut cache).await?),
        None => Vec::new(),
    };
    let mut outcomes: Vec<Value> = Vec::new();
    let mut changed = false;
    for pair in &fields {
        let label = pair.get(0).map(value_text).unwrap_or_default();
        let value = pair.get(1).cloned().unwrap_or(Value::Null);
        if label.is_empty() || value.is_null() {
            return Err(invalid("fill() needs non-empty labels and non-null values"));
        }
        let per = Fused {
            guard: None,
            until: None,
            timeout: fused.timeout,
            deadline: Instant::now() + fused.timeout,
            delivery: fused.delivery,
        };
        let result = match find_field(ctx, &scope, &label, value.is_boolean(), &per).await {
            Ok((loc, ready)) => set_node(ctx, rc, &loc, &ready, &value, &per).await,
            Err(e) => Err(e),
        };
        match result {
            Ok(out) => {
                changed |= out.effect != "unchanged";
                outcomes.push(json!({"field": label, "effect": out.effect, "value": out.value}));
                rc.value = json!(outcomes);
            }
            Err(e) => {
                outcomes.push(json!({"field": label, "effect": "failed", "error": e}));
                rc.value = json!(outcomes);
                return Err(format!("{e} (fill stopped at field {label:?})"));
            }
        }
    }
    let effect = if changed { "confirmed" } else { "unchanged" };
    with_until(
        ctx,
        &fused,
        states,
        Outcome::new(effect, Value::Null, json!(outcomes)),
    )
    .await
}

// ---------------------------------------------------------------------------------------------
// Windows, menus and apps
// ---------------------------------------------------------------------------------------------

/// Window of any target (window locators or the window containing an element).
async fn prepare_window(ctx: &Ctx<'_>, loc: &Locator, fused: &Fused) -> Res<Prepared> {
    let mut window_loc = loc.clone();
    window_loc.path.clear();
    if loc.path.is_empty() {
        return prepare(ctx, &window_loc, fused, false).await;
    }
    match prepare(ctx, loc, fused, false).await? {
        Prepared::Skip(outcome) => Ok(Prepared::Skip(outcome)),
        Prepared::Go(ready) => Ok(Prepared::Go(Ready {
            node: None,
            tree: None,
            ..ready
        })),
    }
}

async fn op_menu(ctx: &Ctx<'_>, args: &Value, rc: &mut Receipt) -> Res<Outcome> {
    let loc = target_loc(args)?;
    let path: Vec<String> = arg(args, "path")?
        .as_array()
        .map(|items| items.iter().map(value_text).collect())
        .unwrap_or_default();
    if path.is_empty() || path.iter().any(|p| p.trim().is_empty()) {
        return Err(invalid(
            "menu() needs labels such as menu('File', 'Export...')",
        ));
    }
    let fused = fused_args(args)?;
    let ready = match prepare_window(ctx, &loc, &fused).await? {
        Prepared::Skip(outcome) => return Ok(outcome),
        Prepared::Go(ready) => ready,
    };
    let call = json!({"pid": ready.win.pid, "window_id": ready.win.id, "path": path});
    match input(ctx, rc, "invoke_menu", call, Some(fused.delivery)).await {
        Ok(_) => {}
        Err(e) if !rc.dispatched && !rc.unknown && e.contains("menu_path_unavailable") => {
            popover_menu(ctx, rc, &ready.win, &path, &fused, &e).await?;
        }
        Err(e) => return Err(e),
    }
    finish(ctx, &fused, ready.states).await
}

/// A control a popover menu shows as an item.
fn is_menu_entry(node: &Node) -> bool {
    ["menu_item", "button", "checkbox", "radio", "item"]
        .iter()
        .any(|k| in_category(node, k))
}

/// The window's own menu button when it has no menu bar: the one on-screen button named like a
/// menu ("Main Menu", "Application Menu", "Open Menu").
fn menu_button(tree: &Tree) -> Option<usize> {
    let mut found = tree.nodes.iter().enumerate().filter(|(_, n)| {
        on_screen(n)
            && in_category(n, "button")
            && n.label
                .as_deref()
                .is_some_and(|l| norm_text(l).to_lowercase().split(' ').any(|w| w == "menu"))
    });
    let (first, _) = found.next()?;
    found.next().is_none().then_some(first)
}

/// Where an on-screen menu entry sits: its window, role and the roles and names of its ancestors.
type EntryPlace = (u64, String, Vec<(String, Option<String>)>);

/// A menu entry showing now: its window, element handle, place and rounded frame.
struct MenuEntry {
    win: Win,
    token: Option<String>,
    place: EntryPlace,
    frame: Option<(i64, i64, i64, i64)>,
}

/// The entries of one name showing before a press: how many each place held, and the frames of
/// each window and role. An entry that appears with the menu is told from a control that was
/// already showing, even one that moved or whose container was renamed: its window and role and
/// its place both hold more entries than before, and no earlier entry of that window and role had
/// its frame.
#[derive(Default)]
struct Showing {
    places: HashMap<EntryPlace, usize>,
    frames: HashMap<(u64, String), Vec<Option<(i64, i64, i64, i64)>>>,
}

impl Showing {
    fn of(entries: &[MenuEntry]) -> Showing {
        let mut out = Showing::default();
        for entry in entries {
            *out.places.entry(entry.place.clone()).or_default() += 1;
            out.frames
                .entry((entry.place.0, entry.place.1.clone()))
                .or_default()
                .push(entry.frame);
        }
        out
    }

    /// The entries of `now` that were not showing before.
    fn appeared(&self, now: Vec<MenuEntry>) -> Vec<MenuEntry> {
        let after = Showing::of(&now);
        now.into_iter()
            .filter(|entry| {
                let kind = (entry.place.0, entry.place.1.clone());
                let before = self.frames.get(&kind).map_or(&[][..], Vec::as_slice);
                let held = |counts: &HashMap<EntryPlace, usize>| {
                    counts.get(&entry.place).copied().unwrap_or(0)
                };
                after.frames.get(&kind).map_or(0, Vec::len) > before.len()
                    && held(&after.places) > held(&self.places)
                    && !before.contains(&entry.frame)
            })
            .collect()
    }
}

fn ancestry(tree: &Tree, i: usize) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    let mut cursor = tree.nodes[i].parent;
    while let Some(p) = cursor {
        if out.len() >= tree.nodes.len() {
            break;
        }
        out.push((tree.nodes[p].norm.clone(), tree.nodes[p].label.clone()));
        cursor = tree.nodes[p].parent;
    }
    out
}

/// The on-screen entries named `name` in `win` and in up to three other visible windows of its
/// process (popups).
async fn menu_entries(
    ctx: &Ctx<'_>,
    win: &Win,
    name: &str,
    cache: &mut Cache,
) -> Res<Vec<MenuEntry>> {
    let wins = windows_cached(ctx, cache).await?;
    let mut order: Vec<Win> = normal_windows(&wins)
        .into_iter()
        .filter(|w| w.pid == win.pid && w.id != win.id && w.visible())
        .take(3)
        .cloned()
        .collect();
    order.push(win.clone());
    let mut found = Vec::new();
    for w in order {
        let tree = fetch_tree(ctx, &w, false, cache).await?;
        if tree.unproven {
            return Err(runtime(tree.degraded.unwrap_or_default()));
        }
        for (i, n) in tree.nodes.iter().enumerate() {
            if on_screen(n)
                && is_menu_entry(n)
                && n.label.as_deref().is_some_and(|l| text_eq(l, name))
            {
                let round = |v: f64| v.round() as i64;
                found.push(MenuEntry {
                    win: w.clone(),
                    token: n.token.clone(),
                    place: (w.id, n.norm.clone(), ancestry(&tree, i)),
                    frame: n
                        .frame
                        .map(|r| (round(r.x), round(r.y), round(r.w), round(r.h))),
                });
            }
        }
    }
    Ok(found)
}

async fn showing(ctx: &Ctx<'_>, win: &Win, name: &str, cache: &mut Cache) -> Res<Showing> {
    Ok(Showing::of(&menu_entries(ctx, win, name, cache).await?))
}

/// The one entry named `name` that appeared since `seen`, with what shows for the `next` name in
/// the same read (a later read would retire the entry's handle): `None` while none has appeared.
async fn new_entry(
    ctx: &Ctx<'_>,
    win: &Win,
    name: &str,
    seen: &Showing,
    next: Option<&str>,
) -> Res<Option<(Win, String, Showing)>> {
    let mut cache = Cache::default();
    let fresh = seen.appeared(menu_entries(ctx, win, name, &mut cache).await?);
    let (w, token) = match fresh.as_slice() {
        [] => return Ok(None),
        [MenuEntry {
            win,
            token: Some(token),
            ..
        }] => (win.clone(), token.clone()),
        [_] => return Err(runtime(format!("the menu item {name:?} cannot be pressed"))),
        _ => {
            return Err(lookup(format!(
                "the menu item {name:?} matches {} controls that appeared with the menu",
                fresh.len()
            )))
        }
    };
    let next = match next {
        Some(next) => showing(ctx, win, next, &mut cache).await?,
        None => Showing::default(),
    };
    Ok(Some((w, token, next)))
}

/// `menu()` for a window without a menu bar (GTK header bars keep their menus in popovers):
/// open the popover with the button named like the first label, or with the window's one menu
/// button, then press each following item once it appears. An entry of that name that was
/// already showing before the press that opens its menu is never the item. `refused` is the
/// menu-bar refusal.
async fn popover_menu(
    ctx: &Ctx<'_>,
    rc: &mut Receipt,
    win: &Win,
    path: &[String],
    fused: &Fused,
    refused: &str,
) -> Res<()> {
    let mut cache = Cache::default();
    let tree = fetch_tree(ctx, win, false, &mut cache).await?;
    if tree.unproven {
        return Err(runtime(format!(
            "{refused}; {}",
            tree.degraded.unwrap_or_default()
        )));
    }
    if tree.nodes.iter().any(|n| n.norm == "menubar") {
        return Err(refused.to_string());
    }
    let named_opener = path.len() > 1;
    let opener = if named_opener {
        let hits: Vec<usize> = (0..tree.nodes.len())
            .filter(|&i| {
                let n = &tree.nodes[i];
                on_screen(n)
                    && in_category(n, "button")
                    && n.label.as_deref().is_some_and(|l| text_eq(l, &path[0]))
            })
            .collect();
        match hits.as_slice() {
            [one] => Some(*one),
            _ => None,
        }
    } else {
        None
    };
    let (opener, items) = match opener {
        Some(i) => (i, &path[1..]),
        None => match menu_button(&tree) {
            Some(i) => (i, path),
            None => {
                return Err(format!(
                    "{refused}; the window has no menu bar and no single menu button to open \
                     instead"
                ))
            }
        },
    };
    let token = tree.nodes[opener]
        .token
        .clone()
        .ok_or_else(|| runtime("the window's menu button cannot be pressed (no element handle)"))?;
    let label = tree.nodes[opener].label.clone().unwrap_or_default();
    let mut seen = match items.first() {
        Some(first) => showing(ctx, win, first, &mut cache).await?,
        None => Showing::default(),
    };
    rc.warn(format!(
        "the window has no menu bar; opened its {label:?} button and pressed the item"
    ));
    rc.multi = true;
    let click =
        json!({"target": win.target(), "element_token": token, "button": "left", "count": 1});
    input(ctx, rc, "click", click, Some(fused.delivery)).await?;
    for (k, item) in items.iter().enumerate() {
        let deadline = fused.deadline.max(Instant::now() + Duration::from_secs(2));
        let next = items.get(k + 1).map(String::as_str);
        loop {
            if let Some((w, token, showing_next)) = new_entry(ctx, win, item, &seen, next).await? {
                seen = showing_next;
                let click = json!({"target": w.target(), "element_token": token, "button": "left", "count": 1});
                input(ctx, rc, "click", click, Some(fused.delivery)).await?;
                break;
            }
            if Instant::now() >= deadline {
                return Err(lookup(format!(
                    "no menu item {item:?} appeared after opening the {label:?} menu; the menu \
                     may still be open"
                )));
            }
            ctx.pause().await;
        }
    }
    Ok(())
}

/// Window operations that only exist as foreground acts refuse an explicit background request.
fn foreground_only(op: &str, fused: &Fused) -> Res<()> {
    if fused.delivery == Delivery::Background {
        return Err(invalid(format!(
            "{op}() acts on the window in the foreground; it has no background route"
        )));
    }
    Ok(())
}

async fn op_focus(ctx: &Ctx<'_>, args: &Value, rc: &mut Receipt) -> Res<Outcome> {
    let loc = target_loc(args)?;
    let fused = fused_args(args)?;
    foreground_only("focus", &fused)?;
    let ready = match prepare_window(ctx, &loc, &fused).await? {
        Prepared::Skip(outcome) => return Ok(outcome),
        Prepared::Go(ready) => ready,
    };
    let call = json!({"pid": ready.win.pid, "window_id": ready.win.id});
    input(ctx, rc, "bring_to_front", call, None).await?;
    finish(ctx, &fused, ready.states).await
}

fn near_rect(a: &Rect, b: &Rect, tolerance: f64) -> bool {
    let dx = (a.x - b.x).abs().max((a.y - b.y).abs());
    let dw = (a.w - b.w).abs().max((a.h - b.h).abs());
    dx <= tolerance && dw <= tolerance
}

async fn op_set_frame(ctx: &Ctx<'_>, args: &Value, rc: &mut Receipt) -> Res<Outcome> {
    let loc = target_loc(args)?;
    let fused = fused_args(args)?;
    let ready = match prepare_window(ctx, &loc, &fused).await? {
        Prepared::Skip(outcome) => return Ok(outcome),
        Prepared::Go(ready) => ready,
    };
    let current = ready.win.bounds;
    let want = Rect {
        x: opt_num(args, "x")?.unwrap_or(current.x),
        y: opt_num(args, "y")?.unwrap_or(current.y),
        w: opt_num(args, "width")?.unwrap_or(current.w),
        h: opt_num(args, "height")?.unwrap_or(current.h),
    };
    if want.w < 1.0 || want.h < 1.0 {
        return Err(invalid("width and height must be at least 1"));
    }
    if near_rect(&want, &current, 0.5) {
        return Ok(Outcome::unchanged());
    }
    let call = json!({
        "pid": ready.win.pid, "window_id": ready.win.id,
        "x": want.x, "y": want.y, "width": want.w, "height": want.h,
    });
    input(ctx, rc, "set_window_frame", call, None).await?;
    let deadline = Instant::now() + Duration::from_millis(1500);
    loop {
        let mut cache = Cache::default();
        let wins = windows_cached(ctx, &mut cache).await?;
        let Some(w) = wins.iter().find(|w| w.id == ready.win.id) else {
            return Err(lookup(
                "stale target: the window closed while it was being moved",
            ));
        };
        if near_rect(&w.bounds, &want, 2.0) {
            return Ok(Outcome::new("confirmed", Value::Null, w.bounds.json()));
        }
        if Instant::now() >= deadline {
            rc.warn("the window manager placed the window differently than requested");
            return Ok(Outcome::new("delivered", Value::Null, w.bounds.json()));
        }
        ctx.pause().await;
    }
}

fn is_macos() -> bool {
    std::env::consts::OS == "macos"
}

async fn op_close(ctx: &Ctx<'_>, args: &Value, rc: &mut Receipt) -> Res<Outcome> {
    let loc = target_loc(args)?;
    let fused = fused_args(args)?;
    foreground_only("close", &fused)?;
    let ready = match prepare_window(ctx, &loc, &fused).await? {
        Prepared::Skip(outcome) => return Ok(outcome),
        Prepared::Go(ready) => ready,
    };
    let keys = if is_macos() {
        json!(["cmd", "w"])
    } else {
        json!(["alt", "f4"])
    };
    let call = json!({"keys": keys, "target": ready.win.target()});
    input(ctx, rc, "hotkey", call, Some(Delivery::Foreground)).await?;
    finish(ctx, &fused, ready.states).await
}

async fn op_quit(ctx: &Ctx<'_>, args: &Value, rc: &mut Receipt) -> Res<Outcome> {
    if !is_macos() {
        return Err(unsupported(
            "quit() has no portable request on this platform; close() the app's windows, or kill() \
             an app launched in this session",
        ));
    }
    let loc = target_loc(args)?;
    let fused = fused_args(args)?;
    let ready = match prepare_window(ctx, &loc, &fused).await? {
        Prepared::Skip(outcome) => return Ok(outcome),
        Prepared::Go(ready) => ready,
    };
    let call = json!({"keys": ["cmd", "q"], "target": ready.win.target()});
    input(ctx, rc, "hotkey", call, Some(Delivery::Foreground)).await?;
    finish(ctx, &fused, ready.states).await
}

async fn op_kill(ctx: &Ctx<'_>, args: &Value, rc: &mut Receipt) -> Res<Outcome> {
    let loc = target_loc(args)?;
    let fused = fused_args(args)?;
    let ready = match prepare_window(ctx, &loc, &fused).await? {
        Prepared::Skip(outcome) => return Ok(outcome),
        Prepared::Go(ready) => ready,
    };
    let result = input(ctx, rc, "kill_app", json!({"pid": ready.win.pid}), None).await?;
    Ok(Outcome::new(
        "delivered",
        Value::Null,
        json!({"pid": ready.win.pid, "status": s(&result, "status")}),
    ))
}

async fn clipboard_text(ctx: &Ctx<'_>) -> Res<Option<String>> {
    let data = ctx
        .call("clipboard_read", json!({"include_text": true}))
        .await?;
    Ok(s(&data, "text"))
}

async fn clipboard_read(ctx: &Ctx<'_>) -> Res<Value> {
    Ok(clipboard_text(ctx)
        .await?
        .map(Value::String)
        .unwrap_or(Value::Null))
}

async fn clipboard_types(ctx: &Ctx<'_>) -> Res<Value> {
    let data = ctx
        .call("clipboard_read", json!({"include_text": false}))
        .await?;
    Ok(data.get("types").cloned().unwrap_or_else(|| json!([])))
}

async fn op_clipboard_write(ctx: &Ctx<'_>, args: &Value, rc: &mut Receipt) -> Res<Outcome> {
    let mut call = Map::new();
    for key in ["text", "image_path", "file_path"] {
        if let Some(v) = s(args, key) {
            call.insert(key.to_string(), json!(v));
        }
    }
    if call.len() != 1 {
        return Err(invalid(
            "clipboard.write() takes text, or one of image_path / file_path",
        ));
    }
    let result = input(ctx, rc, "clipboard_write", Value::Object(call), None).await?;
    Ok(Outcome::new(
        "delivered",
        Value::Null,
        result.get("types").cloned().unwrap_or(Value::Null),
    ))
}

fn mod_chord(key: &str) -> (String, Vec<String>) {
    let modifier = if is_macos() { "cmd" } else { "ctrl" };
    (key.to_string(), vec![modifier.to_string()])
}

/// Send the platform copy/paste chord to the target (element focus when it has a handle).
async fn chord_to(
    ctx: &Ctx<'_>,
    rc: &mut Receipt,
    ready: &Ready,
    key: &str,
    delivery: Delivery,
) -> Res<()> {
    let (key, mods) = mod_chord(key);
    let mut press = json!({"key": key, "modifiers": mods, "target": ready.win.target()});
    if let Some(token) = token_of(ready) {
        press["element_token"] = json!(token);
    }
    input(ctx, rc, "press_key", press, Some(delivery)).await?;
    Ok(())
}

async fn op_copy(ctx: &Ctx<'_>, args: &Value, rc: &mut Receipt) -> Res<Outcome> {
    let loc = target_loc(args)?;
    let fused = fused_args(args)?;
    let ready = match prepare(ctx, &loc, &fused, false).await? {
        Prepared::Skip(outcome) => return Ok(outcome),
        Prepared::Go(ready) => ready,
    };
    ctx.d
        .hold_input()
        .await
        .map_err(|e| map_raw_error("copy", &e))?;
    let result = copy_held(ctx, rc, &ready, fused.delivery).await;
    if !ctx.receipts.has_held(ctx.chat) {
        ctx.d.release_input();
    }
    result
}

async fn copy_held(
    ctx: &Ctx<'_>,
    rc: &mut Receipt,
    ready: &Ready,
    delivery: Delivery,
) -> Res<Outcome> {
    let before = clipboard_text(ctx).await.unwrap_or(None);
    chord_to(ctx, rc, ready, "c", delivery).await?;
    let deadline = Instant::now() + Duration::from_millis(1500);
    loop {
        let now = clipboard_text(ctx).await?;
        if now != before || Instant::now() >= deadline {
            if now == before {
                rc.warn("the clipboard did not change; the selection may be empty");
            }
            let value = now.map(Value::String).unwrap_or(Value::Null);
            return Ok(Outcome::new("delivered", Value::Null, value));
        }
        ctx.pause().await;
    }
}

async fn op_paste(ctx: &Ctx<'_>, args: &Value, rc: &mut Receipt) -> Res<Outcome> {
    let loc = target_loc(args)?;
    let fused = fused_args(args)?;
    let ready = match prepare(ctx, &loc, &fused, false).await? {
        Prepared::Skip(outcome) => return Ok(outcome),
        Prepared::Go(ready) => ready,
    };
    let text = s(args, "text");
    ctx.d
        .hold_input()
        .await
        .map_err(|e| map_raw_error("paste", &e))?;
    let mut delivered = Ok(Value::Null);
    if let Some(text) = &text {
        delivered = input(ctx, rc, "clipboard_write", json!({"text": text}), None).await;
    }
    if delivered.is_ok() {
        delivered = chord_to(ctx, rc, &ready, "v", fused.delivery)
            .await
            .map(|_| Value::Null);
    }
    if !ctx.receipts.has_held(ctx.chat) {
        ctx.d.release_input();
    }
    delivered?;
    let out = finish(ctx, &fused, ready.states).await?;
    Ok(Outcome {
        value: text.map(Value::String).unwrap_or(Value::Null),
        ..out
    })
}

// ---------------------------------------------------------------------------------------------
// Physical pointer
// ---------------------------------------------------------------------------------------------

async fn cursor_or(ctx: &Ctx<'_>, args: &Value) -> Res<(f64, f64)> {
    match (opt_num(args, "x")?, opt_num(args, "y")?) {
        (Some(x), Some(y)) => Ok((x, y)),
        (None, None) => {
            let c = ctx.call("get_cursor_position", json!({})).await?;
            match (f(&c, "x"), f(&c, "y")) {
                (Some(x), Some(y)) => Ok((x, y)),
                _ => Err(runtime(
                    "the pointer position is unavailable; pass x= and y=",
                )),
            }
        }
        _ => Err(invalid("give both x and y, or neither")),
    }
}

/// Window under a desktop point plus the scale from desktop units to its screenshot pixels
/// (pointer-button tools take window-local screenshot pixels).
async fn window_under(ctx: &Ctx<'_>, x: f64, y: f64) -> Res<(Win, f64, f64)> {
    let mut cache = Cache::default();
    let wins = windows_cached(ctx, &mut cache).await?;
    let mut under: Vec<&Win> = normal_windows(&wins)
        .into_iter()
        .filter(|w| w.visible() && w.bounds.contains(x, y))
        .collect();
    sort_front_to_back(&mut under);
    let win = under
        .first()
        .map(|w| (*w).clone())
        .ok_or_else(|| lookup(format!("no window under ({x}, {y})")))?;
    let state = ctx
        .call(
            "get_window_state",
            json!({
                "pid": win.pid, "window_id": win.id, "include_accessibility_tree": false,
                "include_screenshot": true, "max_image_dimension": SHOT_MAX_DIMENSION,
            }),
        )
        .await?;
    let sx = f(&state, "screenshot_width").unwrap_or(win.bounds.w) / win.bounds.w.max(1.0);
    let sy = f(&state, "screenshot_height").unwrap_or(win.bounds.h) / win.bounds.h.max(1.0);
    Ok((win, sx, sy))
}

fn local_point(win: &Win, sx: f64, sy: f64, x: f64, y: f64) -> Value {
    json!({
        "pid": win.pid,
        "window_id": win.id,
        "x": ((x - win.bounds.x) * sx).round(),
        "y": ((y - win.bounds.y) * sy).round(),
    })
}

async fn op_mouse_move(ctx: &Ctx<'_>, args: &Value, rc: &mut Receipt) -> Res<Outcome> {
    let (x, y) = (num_arg(args, "x")?, num_arg(args, "y")?);
    input(
        ctx,
        rc,
        "move_cursor",
        json!({"target": desktop_target(), "x": x, "y": y}),
        None,
    )
    .await?;
    Ok(Outcome::delivered())
}

async fn op_mouse_click(ctx: &Ctx<'_>, args: &Value, rc: &mut Receipt) -> Res<Outcome> {
    let (x, y) = (num_arg(args, "x")?, num_arg(args, "y")?);
    let call = json!({
        "target": desktop_target(), "x": x, "y": y,
        "button": button_arg(args)?, "count": count_arg(args)?,
    });
    input(ctx, rc, "click", call, Some(Delivery::Foreground)).await?;
    Ok(Outcome::delivered())
}

async fn op_mouse_scroll(ctx: &Ctx<'_>, args: &Value, rc: &mut Receipt) -> Res<Outcome> {
    let moves = scroll_moves(args)?;
    let (x, y) = cursor_or(ctx, args).await?;
    let p = PointSpec {
        target: desktop_target(),
        x,
        y,
        capture: None,
        desktop: true,
        fallback: None,
    };
    for (direction, amount) in moves {
        scroll_at(ctx, rc, &p, direction, amount, None, Delivery::Foreground).await?;
    }
    Ok(Outcome::delivered())
}

async fn op_mouse_button(
    ctx: &Ctx<'_>,
    args: &Value,
    rc: &mut Receipt,
    down: bool,
) -> Res<Outcome> {
    let button = button_arg(args)?;
    if down {
        mouse_down(ctx, args, rc, &button).await
    } else {
        mouse_up(ctx, args, rc, &button).await
    }
}

/// The refusal of a press while `held` is down: Cua holds one button per cursor.
fn still_held(held: &str) -> String {
    runtime(format!(
        "the {held} mouse button is still held; release it with mouse.up(button={held:?}) first"
    ))
}

/// Forgets the held `button` and gives up the chat's input once nothing else is held.
fn forget_button(ctx: &Ctx<'_>, button: &str) {
    ctx.receipts.release(ctx.chat, button);
    if !ctx.receipts.has_held(ctx.chat) {
        ctx.d.release_input();
    }
}

/// Presses and holds `button`. The hold is recorded before the press is sent, so run-end cleanup
/// still releases it when this call is abandoned while the worker runs the press; only a press
/// that provably sent nothing is forgotten again.
async fn mouse_down(ctx: &Ctx<'_>, args: &Value, rc: &mut Receipt, button: &str) -> Res<Outcome> {
    if let Some(held) = ctx.receipts.held_button(ctx.chat) {
        return Err(still_held(&held));
    }
    let (x, y) = cursor_or(ctx, args).await?;
    let (win, sx, sy) = window_under(ctx, x, y).await?;
    let mut call = local_point(&win, sx, sy, x, y);
    call["button"] = json!(button);
    ctx.d
        .hold_input()
        .await
        .map_err(|e| map_raw_error("mouse_button_down", &e))?;
    if let Err(held) = ctx.receipts.hold(ctx.chat, button) {
        return Err(still_held(&held));
    }
    let result = input(ctx, rc, "mouse_button_down", call, None).await;
    if result.is_err() && !rc.unknown {
        forget_button(ctx, button);
    }
    result?;
    Ok(Outcome::delivered())
}

/// Releases the held button: with x and y at that desktop point (`coordinate_frame: desktop`,
/// which Cua maps into the window the press went to), without them where it went down. Neither
/// needs a window under the pointer now nor a screenshot frame a newer read may have retired.
/// Releasing another button than the held one is refused, as Cua would lift the held one. A
/// failed release keeps the button held, unless Cua answers that nothing is held.
async fn mouse_up(ctx: &Ctx<'_>, args: &Value, rc: &mut Receipt, button: &str) -> Res<Outcome> {
    let call = match (opt_num(args, "x")?, opt_num(args, "y")?) {
        (Some(x), Some(y)) => json!({"x": x, "y": y, "coordinate_frame": "desktop"}),
        (None, None) => json!({}),
        _ => return Err(invalid("give both x and y, or neither")),
    };
    if let Some(held) = ctx.receipts.held_button(ctx.chat) {
        if held != button {
            return Err(invalid(format!(
                "the {held} mouse button is held, not the {button} one; release it with mouse.up(button={held:?})"
            )));
        }
    }
    match input(ctx, rc, "mouse_button_up", call, None).await {
        Ok(_) => {
            forget_button(ctx, button);
            Ok(Outcome::delivered())
        }
        Err(e) if nothing_held(&e) => {
            forget_button(ctx, button);
            Ok(Outcome::unchanged())
        }
        Err(e) => Err(e),
    }
}

fn path_points(args: &Value) -> Res<Vec<(f64, f64)>> {
    let items = arg(args, "path")?
        .as_array()
        .ok_or_else(|| invalid("drag() needs a list of (x, y) points"))?;
    let mut points = Vec::new();
    for item in items {
        let x = item.get(0).and_then(Value::as_f64);
        let y = item.get(1).and_then(Value::as_f64);
        match (x, y) {
            (Some(x), Some(y)) => points.push((x, y)),
            _ => return Err(invalid("drag() points must be (x, y) pairs")),
        }
    }
    if points.len() < 2 {
        return Err(invalid("drag() needs at least two points"));
    }
    Ok(points)
}

async fn op_mouse_drag(ctx: &Ctx<'_>, args: &Value, rc: &mut Receipt) -> Res<Outcome> {
    let points = path_points(args)?;
    let button = button_arg(args)?;
    let duration_ms =
        opt_num(args, "duration")?.map(|d| (d * 1000.0).round().clamp(0.0, 10_000.0) as u64);
    if points.len() == 2 {
        let mut call = json!({
            "target": desktop_target(), "from_x": points[0].0, "from_y": points[0].1,
            "to_x": points[1].0, "to_y": points[1].1, "button": button,
        });
        if let Some(ms) = duration_ms {
            call["duration_ms"] = json!(ms);
        }
        input(ctx, rc, "drag", call, Some(Delivery::Foreground)).await?;
        return Ok(Outcome::delivered());
    }
    rc.multi = true;
    if let Some(held) = ctx.receipts.held_button(ctx.chat) {
        return Err(still_held(&held));
    }
    let (win, sx, sy) = window_under(ctx, points[0].0, points[0].1).await?;
    let mut press = local_point(&win, sx, sy, points[0].0, points[0].1);
    press["button"] = json!(button);
    ctx.d
        .hold_input()
        .await
        .map_err(|e| map_raw_error("mouse_drag", &e))?;
    // Recorded before the press is sent, like `mouse_down`.
    if let Err(held) = ctx.receipts.hold(ctx.chat, &button) {
        return Err(still_held(&held));
    }
    if let Err(e) = input(ctx, rc, "mouse_button_down", press, None).await {
        if !rc.unknown {
            forget_button(ctx, &button);
        }
        return Err(e);
    }
    let mut failure = None;
    for &(x, y) in &points[1..] {
        let mut step = local_point(&win, sx, sy, x, y);
        if let Some(ms) = duration_ms {
            step["duration_ms"] = json!(ms / (points.len() as u64 - 1).max(1));
        }
        if let Err(e) = input(ctx, rc, "mouse_drag", step, None).await {
            failure = Some(e);
            break;
        }
    }
    let last = points[points.len() - 1];
    let release = input(
        ctx,
        rc,
        "mouse_button_up",
        local_point(&win, sx, sy, last.0, last.1),
        None,
    )
    .await;
    if release.as_ref().err().is_none_or(|e| nothing_held(e)) {
        forget_button(ctx, &button);
    }
    if let Some(e) = failure {
        return Err(e);
    }
    release?;
    Ok(Outcome::delivered())
}

async fn op_keyboard_hold(
    ctx: &Ctx<'_>,
    args: &Value,
    rc: &mut Receipt,
    down: bool,
) -> Res<Outcome> {
    let key = key_alias(&s(args, "key").unwrap_or_default());
    if key.is_empty() {
        return Err(invalid("keyboard.down()/up() needs a key"));
    }
    if down {
        ctx.d
            .hold_input()
            .await
            .map_err(|e| map_raw_error("keyboard_down", &e))?;
        // Recorded before the press is sent, so run-end cleanup still releases a key whose
        // press this call abandoned; a press that provably sent nothing is forgotten again,
        // unless the key was already held before it.
        let fresh = ctx.receipts.hold_key(ctx.chat, &key);
        let result = input(ctx, rc, "keyboard_down", json!({"key": key}), None).await;
        if result.is_err() && !rc.unknown {
            if fresh {
                ctx.receipts.release_key(ctx.chat, &key);
            }
            if !ctx.receipts.has_held(ctx.chat) {
                ctx.d.release_input();
            }
        }
        Ok(driver_outcome(&result?))
    } else {
        let done = input(ctx, rc, "keyboard_up", json!({"key": key}), None).await?;
        ctx.receipts.release_key(ctx.chat, &key);
        if !ctx.receipts.has_held(ctx.chat) {
            ctx.d.release_input();
        }
        Ok(driver_outcome(&done))
    }
}

/// Outcome named by the worker's own action effect: `confirmed` (read back), `unchanged`
/// (nothing sent, already in that state), otherwise delivered.
fn driver_outcome(v: &Value) -> Outcome {
    match s(&action_of(v), "effect").as_deref() {
        Some("confirmed") => Outcome::new("confirmed", Value::Null, Value::Null),
        Some("unchanged") => Outcome::unchanged(),
        _ => Outcome::delivered(),
    }
}

async fn op_window_state(ctx: &Ctx<'_>, op: &str, args: &Value, rc: &mut Receipt) -> Res<Outcome> {
    let loc = target_loc(args)?;
    let fused = fused_args(args)?;
    let ready = match prepare_window(ctx, &loc, &fused).await? {
        Prepared::Skip(outcome) => return Ok(outcome),
        Prepared::Go(ready) => ready,
    };
    let call = json!({"pid": ready.win.pid, "window_id": ready.win.id});
    let done = input(ctx, rc, op, call, None).await?;
    with_until(ctx, &fused, ready.states, driver_outcome(&done)).await
}

// ---------------------------------------------------------------------------------------------
// Desktop reads
// ---------------------------------------------------------------------------------------------

async fn status(ctx: &Ctx<'_>) -> Res<Value> {
    let platform = std::env::consts::OS;
    let info = match ctx.d.raw("describe", json!({})).await {
        Ok(info) => info,
        Err(e) => {
            let mapped = map_raw_error("describe", &e);
            let offline = mapped.starts_with("PermissionError: ")
                || matches!(
                    leading_code(&e).as_deref(),
                    Some("unavailable") | Some("desktop_off")
                );
            if offline {
                let enabled = leading_code(&e).as_deref() != Some("desktop_off");
                return Ok(json!({
                    "enabled": enabled, "available": false, "platform": platform, "reason": e,
                    "screen": null, "windows": 0, "active": null, "cursor": null,
                    "missing_ops": [], "permissions": null,
                }));
            }
            return Err(mapped);
        }
    };
    let missing = info
        .get("missing_ops")
        .cloned()
        .unwrap_or_else(|| json!([]));
    if b(&info, "available") == Some(false) {
        return Ok(json!({
            "enabled": true, "available": false,
            "platform": s(&info, "platform").unwrap_or_else(|| platform.into()),
            "reason": s(&info, "reason"), "screen": null, "windows": 0, "active": null,
            "cursor": null, "missing_ops": missing, "permissions": info.get("permissions"),
        }));
    }
    let mut cache = Cache::default();
    let wins = windows_cached(ctx, &mut cache).await?;
    let pids = active_pids(ctx, &mut cache).await.unwrap_or_default();
    let active = pick_active(&wins, &pids).map(|w| w.summary(true));
    let visible = normal_windows(&wins)
        .into_iter()
        .filter(|w| w.visible())
        .count();
    let screen = ctx.call("get_screen_size", json!({})).await.ok().map(|v| {
        json!({"width": v.get("width"), "height": v.get("height"), "scale": v.get("scale_factor")})
    });
    let cursor = ctx
        .call("get_cursor_position", json!({}))
        .await
        .ok()
        .map(|v| json!({"x": v.get("x"), "y": v.get("y")}));
    Ok(json!({
        "enabled": true,
        "available": true,
        "platform": s(&info, "platform").unwrap_or_else(|| platform.into()),
        "reason": null,
        "screen": screen,
        "windows": visible,
        "active": active,
        "cursor": cursor,
        "missing_ops": missing,
        "permissions": info.get("permissions"),
        "warnings": info.get("warnings"),
    }))
}

/// Applications, one entry per app with all of its processes in `pids`. Processes the driver
/// does not classify as applications (kernel threads, daemons) are left out unless `all` is set,
/// which lists every process the driver reports, one entry each.
async fn apps(ctx: &Ctx<'_>, args: &Value) -> Res<Value> {
    let data = ctx.call("list_apps", json!({})).await?;
    let items = data
        .get("apps")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let entry = |a: &Value| {
        json!({
            "name": a.get("name"), "pid": a.get("pid"), "running": a.get("running"),
            "active": a.get("active"), "bundle_id": a.get("bundle_id"), "kind": a.get("kind"),
        })
    };
    if b(args, "all") == Some(true) {
        return Ok(Value::Array(items.iter().map(entry).collect()));
    }
    let classified = items
        .iter()
        .any(|a| a.get("kind").is_some_and(|k| !k.is_null()));
    let mut apps: Vec<Value> = Vec::new();
    let mut by_key: HashMap<String, usize> = HashMap::new();
    for a in &items {
        let has_windows = a
            .get("windows")
            .and_then(Value::as_array)
            .is_some_and(|w| !w.is_empty());
        let unclassified = a.get("kind").map_or(true, Value::is_null);
        if classified && unclassified && !has_windows && b(a, "active") != Some(true) {
            continue;
        }
        let key = s(a, "bundle_id")
            .or_else(|| s(a, "name"))
            .unwrap_or_else(|| a.get("pid").map(Value::to_string).unwrap_or_default());
        let pid = a
            .get("pid")
            .filter(|_| b(a, "running") != Some(false))
            .filter(|p| p.as_u64().map_or(true, |p| p > 0))
            .cloned();
        match by_key.get(&key) {
            Some(&k) => {
                let app = &mut apps[k];
                if let (Some(pids), Some(pid)) = (app["pids"].as_array_mut(), pid) {
                    if !pids.contains(&pid) {
                        pids.push(pid);
                    }
                }
                for flag in ["running", "active"] {
                    if b(a, flag) == Some(true) {
                        app[flag] = json!(true);
                    }
                }
                if app["pid"].as_u64() == Some(0) {
                    if let Some(first) = app["pids"].get(0).cloned() {
                        app["pid"] = first;
                    }
                }
            }
            None => {
                let mut app = entry(a);
                app["pids"] = Value::Array(pid.into_iter().collect());
                by_key.insert(key, apps.len());
                apps.push(app);
            }
        }
    }
    Ok(Value::Array(apps))
}

async fn windows(ctx: &Ctx<'_>, args: &Value) -> Res<Value> {
    let mut cache = Cache::default();
    let wins = windows_cached(ctx, &mut cache).await?;
    let pids = active_pids(ctx, &mut cache).await.unwrap_or_default();
    let active_id = pick_active(&wins, &pids).map(|w| w.id);
    let mut listed: Vec<&Win> = normal_windows(&wins);
    if let Some(target) = args.get("target").filter(|t| t.is_object()) {
        let loc = parse_locator(target)?;
        let app = match &loc.scope {
            Scope::App(name) => name.clone(),
            _ => resolve_window(ctx, &loc.scope, &mut cache).await?.app,
        };
        listed = app_filter(listed, &app);
    }
    if let Some(app) = s(args, "app") {
        listed = app_filter(listed, &app);
    }
    if let Some(title) = s(args, "title") {
        listed.retain(|w| text_contains(&w.title, &title));
    }
    sort_front_to_back(&mut listed);
    Ok(Value::Array(
        listed
            .iter()
            .map(|w| w.summary(Some(w.id) == active_id))
            .collect(),
    ))
}

async fn displays(ctx: &Ctx<'_>) -> Res<Value> {
    let v = ctx.call("get_screen_size", json!({})).await?;
    Ok(json!([{
        "index": 0, "primary": true, "width": v.get("width"), "height": v.get("height"),
        "scale": v.get("scale_factor"), "monitors": v.get("monitors"),
    }]))
}

async fn cursor(ctx: &Ctx<'_>) -> Res<Value> {
    let v = ctx.call("get_cursor_position", json!({})).await?;
    Ok(json!({"x": v.get("x"), "y": v.get("y"), "source": v.get("source")}))
}

fn looks_like_bundle(app: &str) -> bool {
    is_macos() && !app.contains(' ') && !app.contains('/') && app.split('.').count() >= 3
}

async fn op_launch(ctx: &Ctx<'_>, args: &Value, rc: &mut Receipt) -> Res<Outcome> {
    let app = s(args, "app")
        .filter(|a| !a.trim().is_empty())
        .ok_or_else(|| invalid("launch() needs an app"))?;
    let wait = b(args, "wait").unwrap_or(true);
    let timeout = timeout_arg(args, 10.0)?;
    let mut cache = Cache::default();
    let before: HashSet<u64> = windows_cached(ctx, &mut cache)
        .await?
        .iter()
        .map(|w| w.id)
        .collect();
    let mut req = json!({});
    if app.contains('/') || app.contains('\\') {
        req["launch_path"] = json!(app);
    } else if looks_like_bundle(&app) {
        req["bundle_id"] = json!(app);
    } else {
        req["name"] = json!(app);
    }
    if let Some(urls) = args.get("urls").filter(|v| v.is_array()) {
        req["urls"] = urls.clone();
    }
    if let Some(extra) = args.get("args").filter(|v| v.is_array()) {
        req["additional_arguments"] = extra.clone();
    }
    let result = input(ctx, rc, "launch_app", req, None).await?;
    let pid = u(&result, "pid").map(|p| p as u32);
    let name = s(&result, "name").unwrap_or_else(|| app.clone());
    let deadline = Instant::now() + timeout;
    let mut found: Option<Win> = None;
    while wait {
        let mut cache = Cache::default();
        let wins = windows_cached(ctx, &mut cache).await?;
        let mut mine: Vec<&Win> = normal_windows(&wins)
            .into_iter()
            .filter(|w| w.visible() && pid.map_or(true, |p| w.pid == p))
            .collect();
        if pid.is_none() {
            mine = app_filter(mine, &name);
        }
        sort_front_to_back(&mut mine);
        if let Some(w) = mine.iter().find(|w| !before.contains(&w.id)) {
            found = Some((*w).clone());
            break;
        }
        if Instant::now() >= deadline {
            found = mine.first().map(|w| (*w).clone());
            if found.is_some() {
                rc.warn("no new window appeared; using the app's existing front window");
            }
            break;
        }
        ctx.pause().await;
    }
    let value = json!({
        "name": name,
        "pid": pid,
        "window": found.as_ref().map(|w| w.summary(false)),
        "scope": found.as_ref().map(|w| w.pinned_scope()),
    });
    Ok(Outcome::new("delivered", Value::Null, value))
}

async fn pin(ctx: &Ctx<'_>, args: &Value) -> Res<Value> {
    let loc = target_loc(args)?;
    let mut cache = Cache::default();
    let win = resolve_window(ctx, &loc.scope, &mut cache).await?;
    Ok(json!({"scope": win.pinned_scope(), "window": win.summary(false)}))
}

/// JSON pointers of every locator target inside a descriptor (any_of/all_of/not included).
fn target_pointers(v: &Value, base: String, out: &mut Vec<String>) {
    if v.get("target").is_some_and(|t| t.get("scope").is_some()) {
        out.push(format!("{base}/target"));
    }
    if let Some(items) = v.pointer("/options/items").and_then(Value::as_array) {
        for (k, item) in items.iter().enumerate() {
            target_pointers(item, format!("{base}/options/items/{k}"), out);
        }
    }
    if let Some(item) = v.pointer("/options/item") {
        target_pointers(item, format!("{base}/options/item"), out);
    }
}

/// A focus source (`changes()` of a bare `active()` with `focus`): what it observes is which
/// window has the focus, so pinning it would watch one window's content instead.
fn watches_focus(descriptor: &Value, target_pointer: &str) -> bool {
    let leaf = target_pointer
        .strip_suffix("/target")
        .and_then(|p| descriptor.pointer(p));
    leaf.is_some_and(|leaf| {
        leaf["kind"] == "changes"
            && leaf["options"]["focus"] == true
            && leaf["target"]["path"].as_array().is_none_or(Vec::is_empty)
    })
}

/// Pin every window/app scope of a descriptor to the instance that exists now, so a feed never
/// silently follows a different window. Screen, display, point and windows stay dynamic, and so
/// does a focus source.
async fn bind(ctx: &Ctx<'_>, args: &Value) -> Res<Value> {
    let mut out = args.clone();
    let mut pointers = Vec::new();
    target_pointers(args, String::new(), &mut pointers);
    let mut cache = Cache::default();
    for pointer in pointers {
        let scope_ptr = format!("{pointer}/scope");
        let Some(scope_json) = out.pointer(&scope_ptr).cloned() else {
            continue;
        };
        let scope = parse_scope(&scope_json)?;
        if matches!(scope, Scope::Active) && watches_focus(args, &pointer) {
            continue;
        }
        if matches!(
            scope,
            Scope::Window(_) | Scope::App(_) | Scope::Pinned { .. } | Scope::Active
        ) {
            let win = resolve_window(ctx, &scope, &mut cache).await?;
            if let Some(slot) = out.pointer_mut(&scope_ptr) {
                *slot = win.pinned_scope();
            }
        }
    }
    Ok(out)
}

async fn resolve_now(ctx: &Ctx<'_>, loc: &Locator) -> Res<Resolved> {
    let mut cache = Cache::default();
    if loc.path.is_empty() {
        let win = resolve_window(ctx, &loc.scope, &mut cache).await?;
        let tree = fetch_tree(ctx, &win, false, &mut cache).await?;
        return Ok(Resolved {
            win,
            tree: Some(tree),
            units: vec![Unit::whole()],
            failure: None,
        });
    }
    resolve(ctx, loc, false, &mut cache).await
}

async fn inspect(ctx: &Ctx<'_>, args: &Value) -> Res<Value> {
    let loc = target_loc(args)?;
    let r = resolve_now(ctx, &loc).await?;
    let tree = r.tree()?;
    let matches: Vec<Value> = r
        .units
        .iter()
        .filter_map(Unit::anchor)
        .take(5)
        .map(|i| element_json(tree, i))
        .collect();
    let element = if r.units.len() == 1 {
        matches.first().cloned()
    } else {
        None
    };
    Ok(json!({
        "found": !r.units.is_empty(),
        "count": if loc.path.is_empty() { 1 } else { r.units.len() },
        "window": r.win.summary(false),
        "element": if loc.path.is_empty() { Value::Null } else { element.unwrap_or(Value::Null) },
        "matches": if loc.path.is_empty() { json!([]) } else { json!(matches) },
        "reason": r.failure,
        "coverage": coverage_json(tree),
    }))
}

/// Why a resolve that found nothing proves nothing: its tree could not be attributed.
fn unattributed(r: &Resolved) -> Option<String> {
    let tree = r
        .tree
        .as_ref()
        .filter(|t| t.unproven && r.units.is_empty())?;
    Some(
        tree.degraded
            .clone()
            .unwrap_or_else(|| r.failure.clone().unwrap_or_default()),
    )
}

/// Matches of `loc` now: `Err(reason)` inside when they cannot be counted.
async fn count_now(ctx: &Ctx<'_>, loc: &Locator) -> Res<Result<usize, String>> {
    let mut cache = Cache::default();
    if loc.path.is_empty() {
        return match resolve_window(ctx, &loc.scope, &mut cache).await {
            Ok(_) => Ok(Ok(1)),
            Err(e) if is_missing(&e) => Ok(Ok(0)),
            Err(e) => Err(e),
        };
    }
    match resolve(ctx, loc, false, &mut cache).await {
        Ok(r) => Ok(unattributed(&r).map_or(Ok(r.units.len()), Err)),
        Err(e) if is_missing(&e) => Ok(Ok(0)),
        Err(e) => Err(e),
    }
}

async fn exists(ctx: &Ctx<'_>, args: &Value) -> Res<Value> {
    let loc = target_loc(args)?;
    let deadline = Instant::now() + timeout_arg(args, 0.0)?;
    loop {
        let now = count_now(ctx, &loc).await?;
        if now.as_ref().is_ok_and(|n| *n > 0) {
            return Ok(json!(true));
        }
        if Instant::now() >= deadline {
            return now.map(|_| json!(false)).map_err(runtime);
        }
        ctx.pause().await;
    }
}

async fn count(ctx: &Ctx<'_>, args: &Value) -> Res<Value> {
    let loc = target_loc(args)?;
    count_now(ctx, &loc)
        .await?
        .map(|n| json!(n))
        .map_err(runtime)
}

async fn all(ctx: &Ctx<'_>, args: &Value) -> Res<Value> {
    let loc = target_loc(args)?;
    if loc.path.is_empty() {
        return Err(invalid("all() needs an element query"));
    }
    let mut cache = Cache::default();
    let r = match resolve(ctx, &loc, false, &mut cache).await {
        Ok(r) => r,
        Err(e) if is_missing(&e) => return Ok(json!([])),
        Err(e) => return Err(e),
    };
    if let Some(reason) = unattributed(&r) {
        return Err(runtime(reason));
    }
    let tree = r.tree()?;
    let items: Vec<Value> = r
        .units
        .iter()
        .filter_map(Unit::anchor)
        .enumerate()
        .map(|(k, i)| {
            let mut el = element_json(tree, i);
            el["nth"] = json!(k);
            el
        })
        .collect();
    Ok(Value::Array(items))
}

async fn value(ctx: &Ctx<'_>, args: &Value) -> Res<Value> {
    let loc = target_loc(args)?;
    let deadline = Instant::now() + timeout_arg(args, DEFAULT_TIMEOUT_S)?;
    if loc.path.is_empty() {
        let mut cache = Cache::default();
        return Ok(json!(
            resolve_window(ctx, &loc.scope, &mut cache).await?.title
        ));
    }
    match wait_one(ctx, &loc, false, deadline).await? {
        Some((r, i)) => node_value(r.tree()?, i),
        None => Ok(Value::Null),
    }
}

async fn attributes(ctx: &Ctx<'_>, args: &Value) -> Res<Value> {
    let loc = target_loc(args)?;
    let deadline = Instant::now() + timeout_arg(args, DEFAULT_TIMEOUT_S)?;
    if loc.path.is_empty() {
        let mut cache = Cache::default();
        return Ok(resolve_window(ctx, &loc.scope, &mut cache)
            .await?
            .summary(false));
    }
    match wait_one(ctx, &loc, false, deadline).await? {
        Some((r, i)) => {
            let tree = r.tree()?;
            let node = &tree.nodes[i];
            let mut el = element_json(tree, i);
            el["raw_value"] = json!(node.value);
            el["screenshot_bounds"] = node.shot.map(|r| r.json()).unwrap_or(Value::Null);
            el["window"] = r.win.summary(false);
            Ok(el)
        }
        None => Ok(Value::Null),
    }
}

async fn bounds(ctx: &Ctx<'_>, args: &Value) -> Res<Value> {
    let loc = target_loc(args)?;
    let deadline = Instant::now() + timeout_arg(args, DEFAULT_TIMEOUT_S)?;
    if loc.path.is_empty() {
        let mut cache = Cache::default();
        return Ok(resolve_window(ctx, &loc.scope, &mut cache)
            .await?
            .bounds
            .json());
    }
    match wait_one(ctx, &loc, false, deadline).await? {
        Some((r, i)) => Ok(r.tree()?.nodes[i]
            .frame
            .map(|f| f.json())
            .unwrap_or(Value::Null)),
        None => Ok(Value::Null),
    }
}

async fn wait(ctx: &Ctx<'_>, args: &Value) -> Res<Value> {
    let watch = parse_watch(arg(args, "cases")?)?;
    let timeout = timeout_arg(args, DEFAULT_TIMEOUT_S)?;
    let started = Instant::now();
    let deadline = started + timeout;
    let mut states = Vec::new();
    match run_watch(ctx, &watch, &mut states, deadline).await? {
        Ok(case) => Ok(json!({"case": case, "elapsed_ms": elapsed_ms(started)})),
        Err(seen) => Err(timed_out(format!(
            "nothing held within {:.1}s; last observed: {seen}",
            timeout.as_secs_f64()
        ))),
    }
}

const SNAPSHOT_MAX_ELEMENTS: u64 = 20_000;
const SNAPSHOT_MAX_WALK_MS: u64 = 60_000;

/// Walk time a snapshot buys per element it asks for with `limit` (slow AT-SPI trees answer a few
/// hundred nodes a second).
const SNAPSHOT_MS_PER_ELEMENT: u64 = 5;

/// Walk budget of a snapshot: `limit` raises the element cap above the default and buys walk time
/// for that many elements; `timeout` (seconds) sets the walk time explicitly.
fn snapshot_budget(limit: Option<usize>, timeout: Option<f64>) -> Res<(u64, u64)> {
    let elements = limit
        .map(|l| (l as u64).clamp(MAX_ELEMENTS, SNAPSHOT_MAX_ELEMENTS))
        .unwrap_or(MAX_ELEMENTS);
    let walk_ms = match (timeout, limit) {
        (Some(t), _) if !t.is_finite() || t <= 0.0 => {
            return Err(invalid(
                "snapshot(timeout=) must be a positive number of seconds",
            ))
        }
        (Some(t), _) => ((t * 1000.0) as u64).clamp(1, SNAPSHOT_MAX_WALK_MS),
        (None, Some(l)) => (l as u64)
            .saturating_mul(SNAPSHOT_MS_PER_ELEMENT)
            .clamp(WALK_TIMEOUT_MS, SNAPSHOT_MAX_WALK_MS),
        (None, None) => WALK_TIMEOUT_MS,
    };
    Ok((elements, walk_ms))
}

async fn snapshot(ctx: &Ctx<'_>, args: &Value) -> Res<Value> {
    let loc = target_loc(args)?;
    let mut cache = Cache::default();
    let win = resolve_window(ctx, &loc.scope, &mut cache).await?;
    let since = s(args, "since");
    let limit = u(args, "limit").map(|l| l as usize);
    let (max_elements, walk_ms) = snapshot_budget(limit, f(args, "timeout"))?;
    let mut read = json!({
        "pid": win.pid, "window_id": win.id, "tree_format": "elements",
        "include_accessibility_tree": true, "include_screenshot": false,
        "max_elements": max_elements, "timeout_ms": walk_ms,
    });
    if let Some(since) = &since {
        read["since"] = json!(since);
    }
    let mut state = ctx.call("get_window_state", read).await?;
    scope_to_window(ctx, &mut state, &win, &mut cache).await?;
    let tree = build_tree(win.clone(), state);
    let root = if loc.path.is_empty() {
        None
    } else {
        let units = resolve_steps(&tree, vec![Unit::whole()], &loc.path)?;
        match units.as_slice() {
            [one] => one.anchor(),
            [] => {
                return Err(lookup(format!(
                    "no {} for snapshot()",
                    describe_locator(Some(&loc.raw))
                )))
            }
            _ => {
                return Err(lookup(format!(
                    "{} matches several elements",
                    describe_locator(Some(&loc.raw))
                )))
            }
        }
    };
    let base_depth = root.map(|i| tree.nodes[i].depth).unwrap_or(0);
    let max_depth = u(args, "depth");
    let mut members: Vec<usize> = match root {
        Some(i) => {
            let mut v = vec![i];
            v.extend(descendants(&tree, i));
            v
        }
        None => (0..tree.nodes.len()).collect(),
    };
    if let Some(d) = max_depth {
        members.retain(|&i| tree.nodes[i].depth <= base_depth + d);
    }
    let mut complete = tree.complete;
    if let Some(l) = limit {
        if members.len() > l {
            members.truncate(l);
            complete = false;
        }
    }
    let elements: Vec<Value> = members
        .iter()
        .map(|&i| {
            let mut el = element_json(&tree, i);
            el["path"] = path_for(&tree, i);
            el
        })
        .collect();
    let since_status = s(&tree.state, "since_status");
    let kind = match since_status.as_deref() {
        Some("diff") => "diff",
        Some("no_change") => "no_change",
        _ => "full",
    };
    Ok(json!({
        "revision": tree.snapshot_id,
        "kind": kind,
        "since_status": since_status,
        "complete": complete,
        "coverage": coverage_json(&tree),
        "window": win.summary(false),
        "scope": win.pinned_scope(),
        "elements": elements,
        "diff": s(&tree.state, "tree_diff"),
    }))
}

async fn read(ctx: &Ctx<'_>, args: &Value) -> Res<Value> {
    let loc = target_loc(args)?;
    let slots = arg(args, "slots")?
        .as_object()
        .cloned()
        .ok_or_else(|| invalid("read() needs named locators"))?;
    let scope_raw = loc.raw.get("scope").cloned().unwrap_or(Value::Null);
    let mut parsed = Vec::new();
    for (name, spec) in &slots {
        if spec.get("scope") != Some(&scope_raw) {
            return Err(invalid(format!(
                "read() slot {name:?} is in another window; read other windows separately (asyncio.gather)"
            )));
        }
        parsed.push((name.clone(), parse_locator(spec)?));
    }
    let deadline = Instant::now() + timeout_arg(args, DEFAULT_TIMEOUT_S)?;
    loop {
        let mut cache = Cache::default();
        let win = resolve_window(ctx, &loc.scope, &mut cache).await?;
        let tree = fetch_tree(ctx, &win, false, &mut cache).await?;
        let mut out = Map::new();
        let mut missing = None;
        for (name, slot) in &parsed {
            let units = resolve_steps(&tree, vec![Unit::whole()], &slot.path)?;
            match units.as_slice() {
                [one] => {
                    let i = one.anchor().ok_or_else(|| {
                        invalid(format!("read() slot {name:?} is the window itself"))
                    })?;
                    out.insert(name.clone(), node_value(&tree, i)?);
                }
                [] if slot.optional => {
                    out.insert(name.clone(), Value::Null);
                }
                [] => {
                    missing = Some(format!(
                        "no {} in {} for read() slot {name:?}",
                        describe_locator(Some(&slot.raw)),
                        win.label()
                    ));
                    break;
                }
                _ => {
                    return Err(lookup(format!(
                        "read() slot {name:?} matches several elements; narrow it"
                    )))
                }
            }
        }
        match missing {
            None => return Ok(Value::Object(out)),
            Some(why) if Instant::now() >= deadline => return Err(lookup(why)),
            Some(_) => {}
        }
        ctx.pause().await;
    }
}

// ---------------------------------------------------------------------------------------------
// Frames: capture, crop, marks and highlight
// ---------------------------------------------------------------------------------------------

fn decode_image(content: &str) -> Res<image::DynamicImage> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(content.trim())
        .map_err(|e| invalid(format!("frame image is not base64: {e}")))?;
    image::load_from_memory(&bytes)
        .map_err(|e| runtime(format!("cannot decode the frame image: {e}")))
}

fn encode_png(img: &image::DynamicImage) -> Res<String> {
    let mut buf = std::io::Cursor::new(Vec::new());
    img.write_to(&mut buf, image::ImageFormat::Png)
        .map_err(|e| runtime(format!("cannot encode the frame image: {e}")))?;
    Ok(base64::engine::general_purpose::STANDARD.encode(buf.into_inner()))
}

fn crop_image(content: &str, rect: Rect) -> Res<(String, u32, u32)> {
    let img = decode_image(content)?;
    let (w, h) = (img.width(), img.height());
    let x = rect.x.max(0.0).floor() as u32;
    let y = rect.y.max(0.0).floor() as u32;
    if x >= w || y >= h {
        return Err(invalid(format!(
            "crop origin ({x}, {y}) is outside the {w}x{h} image"
        )));
    }
    let cw = (rect.w.ceil() as u32).clamp(1, w - x);
    let ch = (rect.h.ceil() as u32).clamp(1, h - y);
    let cropped = img.crop_imm(x, y, cw, ch);
    Ok((encode_png(&cropped)?, cw, ch))
}

const DIGITS: [u16; 10] = [
    0b111_101_101_101_111,
    0b010_110_010_010_111,
    0b111_001_111_100_111,
    0b111_001_111_001_111,
    0b101_101_111_001_001,
    0b111_100_111_001_111,
    0b111_100_111_101_111,
    0b111_001_001_001_001,
    0b111_101_111_101_111,
    0b111_101_111_001_111,
];

fn put(img: &mut image::RgbaImage, x: i64, y: i64, color: [u8; 4]) {
    if x >= 0 && y >= 0 && (x as u32) < img.width() && (y as u32) < img.height() {
        img.put_pixel(x as u32, y as u32, image::Rgba(color));
    }
}

fn draw_box(img: &mut image::RgbaImage, rect: Rect, thickness: i64, color: [u8; 4]) {
    let (x0, y0) = (rect.x.round() as i64, rect.y.round() as i64);
    let (x1, y1) = (
        (rect.x + rect.w).round() as i64,
        (rect.y + rect.h).round() as i64,
    );
    for t in 0..thickness {
        for x in x0..=x1 {
            put(img, x, y0 + t, color);
            put(img, x, y1 - t, color);
        }
        for y in y0..=y1 {
            put(img, x0 + t, y, color);
            put(img, x1 - t, y, color);
        }
    }
}

/// Draw `n` with a 3x5 pixel font scaled by 2 on a dark tag at (x, y).
fn draw_number(img: &mut image::RgbaImage, x: i64, y: i64, n: usize) {
    let text = n.to_string();
    let scale = 2;
    let width = text.len() as i64 * 4 * scale + scale;
    for dy in 0..(5 * scale + 2 * scale) {
        for dx in 0..width {
            put(img, x + dx, y + dy, [20, 20, 20, 230]);
        }
    }
    for (k, ch) in text.chars().enumerate() {
        let glyph = DIGITS[ch.to_digit(10).unwrap_or(0) as usize];
        for row in 0..5 {
            for col in 0..3 {
                if glyph & (1 << (14 - (row * 3 + col))) != 0 {
                    for sy in 0..scale {
                        for sx in 0..scale {
                            let px = x + scale + (k as i64 * 4 + col) * scale + sx;
                            let py = y + scale + row * scale + sy;
                            put(img, px, py, [255, 235, 59, 255]);
                        }
                    }
                }
            }
        }
    }
}

fn first_image(v: &Value) -> Res<(String, String)> {
    let img = v
        .get("images")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .ok_or_else(|| runtime("the driver returned no image for this capture"))?;
    let content = s(img, "m_content").ok_or_else(|| runtime("capture image without content"))?;
    let mime = s(img, "m_type").unwrap_or_else(|| "image/png".into());
    Ok((mime, content))
}

fn window_frame(win: &Win, tree: &Tree, mime: String, content: String) -> Value {
    let (w, h) = tree.shot_size.unwrap_or((0.0, 0.0));
    json!({
        "m_type": mime,
        "m_content": content,
        "width": w,
        "height": h,
        "capture_id": tree.capture_id,
        "space": "window",
        "window": {"pid": win.pid, "id": win.id, "bounds": win.bounds.json()},
        "source": {"label": win.label(), "scope": win.pinned_scope()},
        "scale": tree.state.get("screenshot_scale"),
        "offset": {"x": 0, "y": 0},
        "revision": tree.snapshot_id,
    })
}

async fn screen_frame(ctx: &Ctx<'_>, loc: &Locator, width: Option<u64>) -> Res<Value> {
    if let Scope::Display(index) = loc.scope {
        if index != 0 {
            return Err(unsupported(
                "only the primary display (index 0) can be captured",
            ));
        }
    }
    let mut req = json!({});
    if let Some(w) = width {
        req["max_image_dimension"] = json!(w);
    }
    let state = ctx.call("get_desktop_state", req).await?;
    let (mime, content) = first_image(&state)?;
    Ok(json!({
        "m_type": mime,
        "m_content": content,
        "width": state.get("screenshot_width"),
        "height": state.get("screenshot_height"),
        "capture_id": state.get("capture_id"),
        "space": "desktop",
        "source": {"label": "screen"},
        "scale": state.get("screenshot_scale"),
        "offset": {"x": 0, "y": 0},
    }))
}

/// Read a window with a screenshot (optionally a custom long edge) and its tree.
async fn shot_tree(ctx: &Ctx<'_>, win: &Win, width: Option<u64>) -> Res<Tree> {
    let state = ctx
        .call(
            "get_window_state",
            json!({
                "pid": win.pid, "window_id": win.id, "tree_format": "elements",
                "include_accessibility_tree": true, "include_screenshot": true,
                "max_elements": MAX_ELEMENTS, "timeout_ms": WALK_TIMEOUT_MS,
                "max_image_dimension": width.unwrap_or(SHOT_MAX_DIMENSION),
            }),
        )
        .await?;
    Ok(build_tree(win.clone(), state))
}

async fn capture_frame(
    ctx: &Ctx<'_>,
    loc: &Locator,
    width: Option<u64>,
    marks: bool,
) -> Res<Value> {
    match &loc.scope {
        Scope::Screen | Scope::Display(_) => return screen_frame(ctx, loc, width).await,
        Scope::Point {
            ..
        }
        | Scope::Windows(_) => {
            return Err(invalid(
                "capture() needs a window, element, display or the screen",
            ))
        }
        _ => {}
    }
    let mut cache = Cache::default();
    let win = resolve_window(ctx, &loc.scope, &mut cache).await?;
    let tree = shot_tree(ctx, &win, width).await?;
    let units = resolve_steps(&tree, vec![Unit::whole()], &loc.path)?;
    let (mime, content) = first_image(&json!({"images": tree.images.clone()}))?;
    let mut frame = window_frame(&win, &tree, mime, content);
    if !loc.path.is_empty() {
        let i = match units.as_slice() {
            [one] => one
                .anchor()
                .ok_or_else(|| invalid("capture target is the window"))?,
            [] => {
                return Err(lookup(format!(
                    "no {} to capture",
                    describe_locator(Some(&loc.raw))
                )))
            }
            _ => {
                return Err(lookup(format!(
                    "{} matches several elements",
                    describe_locator(Some(&loc.raw))
                )))
            }
        };
        let rect = tree.nodes[i]
            .shot
            .filter(|r| r.positive())
            .ok_or_else(|| runtime("the element has no on-screen area to capture"))?;
        let (cropped, cw, ch) = crop_image(frame["m_content"].as_str().unwrap_or(""), rect)?;
        frame["m_type"] = json!("image/png");
        frame["m_content"] = json!(cropped);
        frame["width"] = json!(cw);
        frame["height"] = json!(ch);
        frame["offset"] = json!({"x": rect.x.max(0.0).floor(), "y": rect.y.max(0.0).floor()});
    }
    if marks {
        add_marks(&tree, &mut frame)?;
    }
    Ok(frame)
}

/// Number the actionable elements on the frame and list them as `marks`.
fn add_marks(tree: &Tree, frame: &mut Value) -> Res<()> {
    let ox = frame
        .pointer("/offset/x")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let oy = frame
        .pointer("/offset/y")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let fw = f(frame, "width").unwrap_or(0.0);
    let fh = f(frame, "height").unwrap_or(0.0);
    let mut img = decode_image(frame["m_content"].as_str().unwrap_or(""))?.to_rgba8();
    let mut marks = Vec::new();
    for (i, node) in tree.nodes.iter().enumerate() {
        if !node.actionable || node.token.is_none() {
            continue;
        }
        let Some(r) = node.shot.filter(|r| r.positive()) else {
            continue;
        };
        let local = Rect {
            x: r.x - ox,
            y: r.y - oy,
            w: r.w,
            h: r.h,
        };
        if local.x + local.w <= 0.0 || local.y + local.h <= 0.0 || local.x >= fw || local.y >= fh {
            continue;
        }
        let n = marks.len() + 1;
        draw_box(&mut img, local, 2, [255, 64, 129, 255]);
        draw_number(&mut img, local.x.round() as i64, local.y.round() as i64, n);
        let mut mark = element_json(tree, i);
        mark["n"] = json!(n);
        mark["frame_bounds"] = local.json();
        mark["path"] = path_for(tree, i);
        marks.push(mark);
    }
    frame["m_type"] = json!("image/png");
    frame["m_content"] = json!(encode_png(&image::DynamicImage::ImageRgba8(img))?);
    frame["marks"] = Value::Array(marks);
    Ok(())
}

async fn capture(ctx: &Ctx<'_>, args: &Value) -> Res<Value> {
    let loc = target_loc(args)?;
    capture_frame(
        ctx,
        &loc,
        u(args, "width"),
        b(args, "marks").unwrap_or(false),
    )
    .await
}

fn crop_frame(args: &Value) -> Res<Value> {
    let frame = arg(args, "frame")?;
    let content = s(frame, "m_content").ok_or_else(|| invalid("crop() needs the frame image"))?;
    let rect = Rect {
        x: num_arg(args, "x")?,
        y: num_arg(args, "y")?,
        w: num_arg(args, "width")?,
        h: num_arg(args, "height")?,
    };
    if !rect.positive() || rect.x < 0.0 || rect.y < 0.0 {
        return Err(invalid(
            "crop rectangle must have a non-negative origin and positive size",
        ));
    }
    let (cropped, w, h) = crop_image(&content, rect)?;
    Ok(json!({"m_type": "image/png", "m_content": cropped, "width": w, "height": h}))
}

async fn highlight(ctx: &Ctx<'_>, args: &Value) -> Res<Value> {
    let loc = target_loc(args)?;
    let label = s(args, "label");
    if let Some(p) = point_spec(&loc.scope)? {
        let mut frame = if p.desktop {
            screen_frame(
                ctx,
                &Locator {
                    scope: Scope::Screen,
                    path: Vec::new(),
                    optional: false,
                    raw: json!({}),
                },
                None,
            )
            .await?
        } else {
            let pid = p.target.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32;
            let id = p
                .target
                .get("window_id")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let mut cache = Cache::default();
            let win = resolve_window(
                ctx,
                &Scope::Pinned {
                    pid,
                    id,
                },
                &mut cache,
            )
            .await?;
            let tree = shot_tree(ctx, &win, None).await?;
            let (mime, content) = first_image(&json!({"images": tree.images.clone()}))?;
            window_frame(&win, &tree, mime, content)
        };
        let mut img = decode_image(frame["m_content"].as_str().unwrap_or(""))?.to_rgba8();
        let ring = Rect {
            x: p.x - 12.0,
            y: p.y - 12.0,
            w: 24.0,
            h: 24.0,
        };
        draw_box(&mut img, ring, 3, [255, 64, 129, 255]);
        frame["m_type"] = json!("image/png");
        frame["m_content"] = json!(encode_png(&image::DynamicImage::ImageRgba8(img))?);
        frame["label"] = json!(label);
        frame["point"] = json!({"x": p.x, "y": p.y});
        return Ok(frame);
    }
    let mut cache = Cache::default();
    let win = resolve_window(ctx, &loc.scope, &mut cache).await?;
    let tree = shot_tree(ctx, &win, None).await?;
    let (mime, content) = first_image(&json!({"images": tree.images.clone()}))?;
    let mut frame = window_frame(&win, &tree, mime, content);
    let rect = if loc.path.is_empty() {
        let (w, h) = tree.shot_size.unwrap_or((0.0, 0.0));
        Rect {
            x: 0.0,
            y: 0.0,
            w,
            h,
        }
    } else {
        let units = resolve_steps(&tree, vec![Unit::whole()], &loc.path)?;
        let i = match units.as_slice() {
            [one] => one
                .anchor()
                .ok_or_else(|| invalid("highlight target is the window"))?,
            [] => {
                return Err(lookup(format!(
                    "no {} to highlight in {}",
                    describe_locator(Some(&loc.raw)),
                    win.label()
                )))
            }
            _ => {
                return Err(lookup(format!(
                    "{} matches several elements",
                    describe_locator(Some(&loc.raw))
                )))
            }
        };
        tree.nodes[i]
            .shot
            .filter(|r| r.positive())
            .ok_or_else(|| runtime("the element has no on-screen area to highlight"))?
    };
    let mut img = decode_image(frame["m_content"].as_str().unwrap_or(""))?.to_rgba8();
    draw_box(&mut img, rect, 3, [255, 64, 129, 255]);
    frame["m_type"] = json!("image/png");
    frame["m_content"] = json!(encode_png(&image::DynamicImage::ImageRgba8(img))?);
    frame["label"] = json!(label);
    frame["bounds"] = rect.json();
    Ok(frame)
}

// ---------------------------------------------------------------------------------------------
// Table operations
// ---------------------------------------------------------------------------------------------

fn key_list(v: Option<&Value>) -> Res<Vec<String>> {
    match v {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::String(k)) => Ok(vec![k.clone()]),
        Some(Value::Array(items)) => items
            .iter()
            .map(|k| {
                k.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| invalid("key= columns must be strings"))
            })
            .collect(),
        Some(_) => Err(invalid(
            "key= must be a column name or a list of column names",
        )),
    }
}

fn key_of(row: &Value, keys: &[String]) -> Res<String> {
    let mut parts = Vec::new();
    for k in keys {
        let v = row
            .get(k)
            .ok_or_else(|| lookup(format!("key column {k:?} is not in the rows")))?;
        parts.push(value_text(v));
    }
    Ok(serde_json::to_string(&parts).unwrap_or_default())
}

/// Resolve a table locator (or the single table in a window/scope) and build its model.
async fn table_at(ctx: &Ctx<'_>, loc: &Locator, deadline: Instant) -> Res<(Win, Tree, TableModel)> {
    loop {
        let mut cache = Cache::default();
        let attempt: Result<(), String> = match resolve(ctx, loc, false, &mut cache).await {
            Ok(r) => match r.units.len() {
                1 => {
                    let tree = r.tree.clone().unwrap_or_default();
                    match table_of(&tree, &r.units[0]) {
                        Ok(table) => {
                            let model = table_model(&tree, table);
                            return Ok((r.win, tree, model));
                        }
                        Err(e) if is_missing(&e) => Err(e),
                        Err(e) => return Err(e),
                    }
                }
                0 => Err(lookup(r.failure.unwrap_or_else(|| "no table found".into()))),
                _ => return Err(lookup(ambiguity(&r, loc))),
            },
            Err(e) if is_missing(&e) => Err(e),
            Err(e) => return Err(e),
        };
        if let Err(e) = attempt {
            if Instant::now() >= deadline {
                return Err(e);
            }
        }
        ctx.pause().await;
    }
}

fn rows_json(model: &TableModel, columns: Option<&[String]>) -> Res<Vec<Value>> {
    let names = column_names(model);
    let mut unique = HashSet::new();
    if names.iter().any(|name| !unique.insert(norm_text(name))) {
        return Err(lookup("ambiguous duplicate table column headers"));
    }
    let picked: Vec<(String, usize)> = match columns {
        None => names
            .iter()
            .cloned()
            .enumerate()
            .map(|(k, n)| (n, k))
            .collect(),
        Some(cols) => {
            let mut out = Vec::new();
            for (pos, c) in cols.iter().enumerate() {
                let k = match column_index(&names, c) {
                    Some(k) => k,
                    None if model.headers.is_empty() => pos,
                    None => {
                        return Err(lookup(format!(
                            "column {c:?} not found; columns: {}",
                            names.join(", ")
                        )))
                    }
                };
                out.push((c.clone(), k));
            }
            out
        }
    };
    Ok(model
        .rows
        .iter()
        .map(|row| {
            let mut map = Map::new();
            for (name, k) in &picked {
                map.insert(
                    name.clone(),
                    json!(row.texts.get(*k).cloned().unwrap_or_default()),
                );
            }
            Value::Object(map)
        })
        .collect())
}

async fn scroll_table(ctx: &Ctx<'_>, win: &Win, tree: &Tree, model: &TableModel) -> Res<()> {
    let token = tree.nodes[model.table].token.clone().ok_or_else(|| {
        unsupported("this table cannot be scrolled through accessibility; read the visible rows with page()")
    })?;
    let scroll = json!({
        "target": win.target(), "element_token": token, "direction": "down", "by": "page", "amount": 1,
    });
    // A read that pages the table: background first, the foreground only after a failure whose
    // leading code is exactly `background_unavailable`; never repeated after any other failure.
    for mode in ["background", "foreground"] {
        let mut call = scroll.clone();
        call["delivery_mode"] = json!(mode);
        let error = match ctx.d.raw("scroll", call).await {
            Ok(v) => match refusal(&action_of(&v)) {
                None => return Ok(()),
                Some(refused) => refused,
            },
            Err(e) => e,
        };
        if mode == "background" && retry_in_foreground(&error) {
            continue;
        }
        return Err(map_raw_error("scroll", &error));
    }
    Err(runtime("scroll: no delivery route was available"))
}

/// Rows of the current view, or of every page (scrolling) when `all_pages`.
async fn collect_rows(
    ctx: &Ctx<'_>,
    loc: &Locator,
    columns: Option<&[String]>,
    keys: &[String],
    all_pages: bool,
    deadline: Instant,
) -> Res<Vec<Value>> {
    if all_pages && keys.is_empty() {
        return Err(invalid(
            "all_pages=True needs key= to merge pages without duplicating rows",
        ));
    }
    let mut collected: Vec<Value> = Vec::new();
    let mut seen = HashMap::<String, usize>::new();
    let mut previous = None;
    let mut stagnant = false;
    let mut source = None;
    loop {
        let (win, tree, model) = table_at(ctx, loc, deadline).await?;
        let identity = (
            win.id,
            win.pid,
            tree.nodes[model.table].automation_id.clone(),
            column_names(&model),
        );
        if source.as_ref().is_some_and(|old| old != &identity) {
            return Err(lookup(
                "the table changed during traversal; start a new read",
            ));
        }
        source = Some(identity);
        if !tree.complete || tree.truncated || tree.degraded.is_some() {
            return Err(lookup(
                "the accessible table is incomplete; use page() for partial data",
            ));
        }
        let rows = rows_json(&model, columns)?;
        let mut page_keys = HashSet::new();
        let mut fresh = 0;
        for row in rows {
            if keys.is_empty() {
                collected.push(row);
                continue;
            }
            let k = key_of(&row, keys)?;
            if !page_keys.insert(k.clone()) {
                return Err(lookup(format!(
                    "duplicate key {k} in the table; choose a unique key="
                )));
            }
            if let Some(&index) = seen.get(&k) {
                if collected[index] != row {
                    return Err(lookup(format!(
                        "conflicting rows for key {k} while scrolling"
                    )));
                }
            } else {
                seen.insert(k, collected.len());
                collected.push(row);
                fresh += 1;
            }
        }
        if !all_pages
            || tree.nodes[model.table].token.is_none()
                && scroll_container(&tree, model.table).is_none()
        {
            return Ok(collected);
        }
        if fresh == 0 && previous.is_some() {
            if previous.as_ref() != Some(&page_keys) {
                return Err(lookup(
                    "the table cycled through previously seen rows; use page() for partial data",
                ));
            }
            if stagnant {
                return Ok(collected);
            }
            stagnant = true;
        } else {
            stagnant = false;
        }
        if Instant::now() >= deadline {
            return Err(timed_out(
                "table traversal timed out; use page() to continue in smaller pieces",
            ));
        }
        previous = Some(page_keys);
        scroll_table(ctx, &win, &tree, &model).await?;
        ctx.pause().await;
    }
}

fn columns_arg(args: &Value) -> Option<Vec<String>> {
    args.get("columns")
        .and_then(Value::as_array)
        .map(|items| items.iter().map(value_text).collect())
}

async fn rows(ctx: &Ctx<'_>, args: &Value) -> Res<Value> {
    let loc = target_loc(args)?;
    let keys = key_list(args.get("key"))?;
    let columns = columns_arg(args);
    let deadline = Instant::now() + timeout_arg(args, DEFAULT_TIMEOUT_S)?;
    let all_pages = b(args, "all_pages").unwrap_or(false);
    let out = collect_rows(ctx, &loc, columns.as_deref(), &keys, all_pages, deadline).await?;
    Ok(Value::Array(out))
}

async fn page(ctx: &Ctx<'_>, args: &Value) -> Res<Value> {
    let loc = target_loc(args)?;
    let keys = key_list(args.get("key"))?;
    let columns = columns_arg(args);
    let size = match args.get("size") {
        None => 50,
        Some(n) => n
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| *n > 0)
            .ok_or_else(|| invalid("size must be a positive integer"))?,
    };
    let deadline = Instant::now() + timeout_arg(args, DEFAULT_TIMEOUT_S)?;
    let cursor = args.get("cursor").filter(|c| !c.is_null()).cloned();
    if cursor
        .as_ref()
        .is_some_and(|c| !c.is_object() || (c["after"].is_string() == c["skip"].is_u64()))
    {
        return Err(invalid("pass the cursor returned by page()"));
    }
    let after = cursor.as_ref().and_then(|c| s(c, "after"));
    let skip = cursor.as_ref().and_then(|c| u(c, "skip")).unwrap_or(0) as usize;
    if after.is_some() && keys.is_empty() {
        return Err(invalid(
            "this cursor continues after a key; pass the same key= as before",
        ));
    }
    let mut scrolled = 0;
    loop {
        let (win, tree, model) = table_at(ctx, &loc, deadline).await?;
        let identity = json!({"window":win.target(),"table":tree.nodes[model.table].automation_id,"target":loc.raw,"columns":columns,"key":keys,"headers":column_names(&model)});
        if cursor.as_ref().is_some_and(|c| c["source"] != identity) {
            return Err(lookup(
                "page cursor belongs to a different table or projection",
            ));
        }
        let rows = rows_json(&model, columns.as_deref())?;
        if !keys.is_empty() {
            let mut unique = HashSet::new();
            for row in &rows {
                if !unique.insert(key_of(row, &keys)?) {
                    return Err(lookup("duplicate key in the current table page"));
                }
            }
        }
        let start = match &after {
            None if skip > rows.len() => {
                return Err(lookup("page cursor is past the end of the current view"))
            }
            None => skip,
            Some(k) => {
                let mut found = None;
                for (pos, row) in rows.iter().enumerate() {
                    if &key_of(row, &keys)? == k {
                        found = Some(pos + 1);
                    }
                }
                found.ok_or_else(|| {
                    lookup("the cursor's row is not visible any more (data changed or scrolled away); start a new page()")
                })?
            }
        };
        let can_scroll = !keys.is_empty() && tree.nodes[model.table].token.is_some();
        if start >= rows.len() && can_scroll && after.is_some() && scrolled < 1 {
            scroll_table(ctx, &win, &tree, &model).await?;
            scrolled += 1;
            ctx.pause().await;
            continue;
        }
        let items: Vec<Value> = rows.iter().skip(start).take(size).cloned().collect();
        let end = start + items.len();
        let more_visible = end < rows.len();
        let next = if more_visible || (can_scroll && !items.is_empty()) {
            match (items.last(), keys.is_empty()) {
                (Some(last), false) => json!({"after": key_of(last, &keys)?,"source":identity}),
                _ => json!({"skip": end,"source":identity}),
            }
        } else {
            Value::Null
        };
        let complete =
            next.is_null() && tree.complete && !tree.truncated && tree.degraded.is_none();
        return Ok(json!({
            "items": items,
            "next": next,
            "complete": complete,
            "coverage": {"visible_rows": rows.len(), "start": start, "tree": coverage_json(&tree)},
        }));
    }
}

/// What upsert did with one record.
enum Upserted {
    Changed,
    Unchanged,
    Inserted,
}

fn key_text(pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{k}={v:?}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The row of a fresh table snapshot that carries the key, if any; a repeated key is an error.
fn keyed_row<'m>(
    model: &'m TableModel,
    names: &[String],
    pairs: &[(String, String)],
) -> Res<Option<&'m TRow>> {
    let mut found = None;
    for row in &model.rows {
        if row_matches(names, row, pairs)? {
            if found.is_some() {
                return Err(lookup(format!(
                    "duplicate key {} in the table; choose a unique key=",
                    key_text(pairs)
                )));
            }
            found = Some(row);
        }
    }
    Ok(found)
}

/// Read the cell under `column` of the keyed row until it shows `want` or `deadline` passes.
/// Every read takes a fresh snapshot and finds the row by key and the column by name again.
async fn read_back_cell(
    ctx: &Ctx<'_>,
    loc: &Locator,
    pairs: &[(String, String)],
    column: &str,
    want: &str,
    deadline: Instant,
) -> Res<()> {
    let mut last = String::from("nothing (the row was not found)");
    loop {
        let (_, _, model) = table_at(ctx, loc, deadline).await?;
        let names = column_names(&model);
        if let Some(row) = keyed_row(&model, &names, pairs)? {
            let k = column_index(&names, column).ok_or_else(|| {
                lookup(format!(
                    "column {column:?} is gone after the write; columns: {}",
                    names.join(", ")
                ))
            })?;
            let have = row.texts.get(k).map(String::as_str).unwrap_or("");
            if text_eq(have, want) {
                return Ok(());
            }
            last = format!("{have:?}");
        }
        if Instant::now() >= deadline {
            return Err(runtime(format!(
                "the cell under {column:?} in the row {} reads {last} after writing {want:?}",
                key_text(pairs)
            )));
        }
        ctx.pause().await;
    }
}

/// Upsert one keyed record. A key missing from the table goes into the first trailing blank row
/// (grid writer); otherwise each differing cell is set. Before every cell write the row is found
/// again by key in a fresh snapshot (element tokens from before an input are never reused), and
/// after it the cell is read back by column name.
#[allow(clippy::too_many_arguments)]
async fn upsert_record(
    ctx: &Ctx<'_>,
    loc: &Locator,
    record: &Value,
    keys: &[String],
    pairs: &[(String, String)],
    delivery: Delivery,
    timeout: Duration,
    rc: &mut Receipt,
    snapshot: Option<(Win, Tree, TableModel)>,
) -> Res<Upserted> {
    let fields = record
        .as_object()
        .ok_or_else(|| invalid("upsert() records must be dicts"))?;
    let first = match snapshot {
        Some(current) => current,
        None => table_at(ctx, loc, Instant::now() + timeout).await?,
    };
    let present = {
        let names = column_names(&first.2);
        keyed_row(&first.2, &names, pairs)?.is_some()
    };
    if !present {
        return if grid::insert_keyed(ctx, loc, record, keys, rc, delivery).await? {
            Ok(Upserted::Inserted)
        } else {
            Err(lookup(format!(
                "no row has the key {} and the table has no blank row after its data to insert it into",
                key_text(pairs)
            )))
        };
    }
    let mut current = Some(first);
    let mut wrote = false;
    for (column, value) in fields {
        if keys.iter().any(|k| k == column) {
            continue;
        }
        let want = value_text(value);
        let (win, tree, model) = match current.take() {
            Some(fresh) => fresh,
            None => table_at(ctx, loc, Instant::now() + timeout).await?,
        };
        let names = column_names(&model);
        let k = column_index(&names, column).ok_or_else(|| {
            lookup(format!(
                "column {column:?} not found; columns: {}",
                names.join(", ")
            ))
        })?;
        let row = keyed_row(&model, &names, pairs)?.ok_or_else(|| {
            lookup(format!(
                "the row {} disappeared while it was being written",
                key_text(pairs)
            ))
        })?;
        if text_eq(row.texts.get(k).map(String::as_str).unwrap_or(""), &want) {
            // Nothing was sent, so this snapshot still describes the table.
            current = Some((win, tree, model));
            continue;
        }
        let token = row
            .cells
            .get(k)
            .copied()
            .flatten()
            .and_then(|c| tree.nodes.get(c))
            .filter(|node| node.enabled != Some(false))
            .and_then(|node| node.token.clone())
            .ok_or_else(|| {
                unsupported(format!(
                    "the cell under {column:?} in the row {} is not editable through accessibility",
                    key_text(pairs)
                ))
            })?;
        let write =
            json!({"pid": win.pid, "window_id": win.id, "element_token": token, "value": want});
        input(ctx, rc, "set_value", write, Some(delivery)).await?;
        wrote = true;
        let deadline = Instant::now() + timeout.max(Duration::from_millis(1500));
        read_back_cell(ctx, loc, pairs, column, &want, deadline).await?;
    }
    Ok(if wrote {
        Upserted::Changed
    } else {
        Upserted::Unchanged
    })
}

async fn op_upsert(ctx: &Ctx<'_>, args: &Value, rc: &mut Receipt) -> Res<Outcome> {
    rc.multi = true;
    let loc = target_loc(args)?;
    let keys = key_list(args.get("key"))?;
    if keys.is_empty() {
        return Err(invalid("upsert() needs key="));
    }
    let records = arg(args, "records")?
        .as_array()
        .cloned()
        .ok_or_else(|| invalid("upsert() needs a list of records"))?;
    let delivery = delivery_arg(args)?;
    let timeout = timeout_arg(args, DEFAULT_TIMEOUT_S)?;
    // Check every record before any input: dicts of scalars that carry each key, no key twice.
    let mut keyed: Vec<Vec<(String, String)>> = Vec::with_capacity(records.len());
    let mut seen: HashSet<Vec<String>> = HashSet::new();
    for (n, record) in records.iter().enumerate() {
        let fields = record
            .as_object()
            .ok_or_else(|| invalid(format!("upsert() record {n} is not a dict")))?;
        if let Some((column, _)) = fields.iter().find(|(_, v)| v.is_array() || v.is_object()) {
            return Err(invalid(format!(
                "upsert() record {n}: the value under {column:?} must be a scalar or None"
            )));
        }
        let mut pairs = Vec::with_capacity(keys.len());
        for k in &keys {
            match fields.get(k).filter(|v| !value_text(v).trim().is_empty()) {
                Some(v) => pairs.push((k.clone(), value_text(v))),
                None => {
                    return Err(invalid(format!(
                        "upsert() record {n} has no value for the key column {k:?}"
                    )))
                }
            }
        }
        if !seen.insert(pairs.iter().map(|(_, v)| norm_text(v)).collect()) {
            return Err(invalid(format!(
                "upsert() records repeat the key {}",
                key_text(&pairs)
            )));
        }
        keyed.push(pairs);
    }
    // Every column must exist in the live table before anything is written.
    let snapshot = table_at(ctx, &loc, Instant::now() + timeout).await?;
    let names = column_names(&snapshot.2);
    for record in &records {
        for column in record
            .as_object()
            .into_iter()
            .flat_map(|fields| fields.keys())
        {
            if column_index(&names, column).is_none() {
                return Err(lookup(format!(
                    "column {column:?} not found; columns: {}",
                    names.join(", ")
                )));
            }
        }
    }
    let total = records.len();
    let progress =
        |done: usize, changed: &[Value], unchanged: &[Value], inserted: &[Value], failed: Value| {
            json!({
                "processed": done, "remaining": total - done, "changed": changed,
                "unchanged": unchanged, "inserted": inserted, "failed": failed,
            })
        };
    let (mut changed, mut unchanged, mut inserted) = (Vec::new(), Vec::new(), Vec::new());
    let mut snapshot = Some(snapshot);
    for (n, (record, pairs)) in records.iter().zip(&keyed).enumerate() {
        let key_json = json!(pairs.iter().map(|(_, v)| v.clone()).collect::<Vec<_>>());
        rc.value = progress(n, &changed, &unchanged, &inserted, json!([]));
        let result = upsert_record(
            ctx,
            &loc,
            record,
            &keys,
            pairs,
            delivery,
            timeout,
            rc,
            snapshot.take(),
        )
        .await;
        match result {
            Ok(Upserted::Changed) => changed.push(key_json),
            Ok(Upserted::Unchanged) => unchanged.push(key_json),
            Ok(Upserted::Inserted) => inserted.push(key_json),
            Err(e) => {
                let failed = json!([{"key": key_json, "error": e}]);
                rc.value = progress(n, &changed, &unchanged, &inserted, failed);
                return Err(format!(
                    "{e} (upsert stopped at record {n} of {total}, key {}; await desktop.last() \
                     shows the progress)",
                    key_text(pairs)
                ));
            }
        }
    }
    rc.value = progress(total, &changed, &unchanged, &inserted, json!([]));
    let effect = if changed.is_empty() && inserted.is_empty() {
        "unchanged"
    } else {
        "confirmed"
    };
    Ok(Outcome::new(effect, Value::Null, rc.value.clone()))
}

/// Replace every occurrence of the `where` step by the item's `row` step (binds conditions to
/// the same key for the whole item).
fn rebind(v: &Value, from: &Value, to: &Value) -> Value {
    if v == from {
        return to.clone();
    }
    match v {
        Value::Array(items) => Value::Array(items.iter().map(|x| rebind(x, from, to)).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, x)| (k.clone(), rebind(x, from, to)))
                .collect(),
        ),
        other => other.clone(),
    }
}

async fn op_click_each(ctx: &Ctx<'_>, args: &Value, rc: &mut Receipt) -> Res<Outcome> {
    rc.multi = true;
    let loc = target_loc(args)?;
    let k = loc
        .path
        .iter()
        .position(|st| st.kind == StepKind::Where)
        .ok_or_else(|| invalid("click_each() needs a target under table.where(...)"))?;
    let keys = key_list(args.get("key"))?;
    if keys.is_empty() {
        return Err(invalid("click_each() needs key="));
    }
    let scope_raw = loc.raw.get("scope").cloned().unwrap_or(Value::Null);
    let path_raw: Vec<Value> = loc
        .raw
        .get("path")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let table_raw: Vec<Value> = path_raw[..k].to_vec();
    let where_raw = path_raw[k].clone();
    let rest_raw: Vec<Value> = path_raw[k + 1..].to_vec();
    let table_loc = parse_locator(&json!({"scope": scope_raw, "path": table_raw}))?;
    let timeout = timeout_arg(args, DEFAULT_TIMEOUT_S)?;
    let all_pages = b(args, "all_pages").unwrap_or(false);
    let rows = collect_rows(
        ctx,
        &table_loc,
        None,
        &keys,
        all_pages,
        Instant::now() + timeout,
    )
    .await?;
    let filters = loc.path[k].key.clone();
    let mut items: Vec<Map<String, Value>> = Vec::new();
    for row in &rows {
        let matches = filters
            .iter()
            .all(|(col, want)| row.get(col).is_some_and(|v| text_eq(&value_text(v), want)));
        if !matches {
            continue;
        }
        let mut item = Map::new();
        for key in &keys {
            item.insert(key.clone(), row.get(key).cloned().unwrap_or(Value::Null));
        }
        items.push(item);
    }
    let mut outcomes = Vec::new();
    let total = items.len();
    let mut failures = 0usize;
    for item in items {
        let row_raw = json!({"kind": "row", "key": item});
        let mut item_path = table_raw.clone();
        item_path.push(row_raw.clone());
        item_path.extend(rest_raw.iter().cloned());
        let target = json!({"scope": scope_raw, "path": item_path});
        let mut membership = Vec::new();
        for (col, want) in &filters {
            let mut cell_path = table_raw.clone();
            cell_path.push(row_raw.clone());
            cell_path.push(json!({"kind": "cell", "column": col}));
            membership.push(json!({
                "domain": "desktop", "kind": "equals",
                "target": {"scope": scope_raw, "path": cell_path}, "options": {"value": want},
            }));
        }
        if let Some(when) = args.get("when").filter(|w| !w.is_null()) {
            membership.push(rebind(when, &where_raw, &row_raw));
        }
        let mut item_args = json!({
            "target": target,
            "button": args.get("button").cloned().unwrap_or_else(|| json!("left")),
            "count": 1,
            "timeout": timeout.as_secs_f64(),
            "delivery": args.get("delivery").cloned().unwrap_or_else(|| json!("auto")),
            "when": {"domain": "desktop", "kind": "all_of", "target": {}, "options": {"items": membership}},
            "_poll_ms": ctx.poll.as_millis() as u64,
        });
        if let Some(until) = args.get("until").filter(|u| !u.is_null()) {
            item_args["until"] = rebind(until, &where_raw, &row_raw);
        }
        let mut item_rc = Receipt::new(ctx.receipts, "click", describe_locator(Some(&target)));
        let result = op_click(ctx, &item_args, &mut item_rc).await;
        let (case, effect, error) = match result {
            Ok(out) => {
                let receipt = item_rc.json(&out.effect, out.case.clone(), out.value, None);
                ctx.receipts.store(ctx.chat, receipt);
                (out.case, out.effect, None)
            }
            Err(e) => {
                let receipt = item_rc.failed(&e);
                let effect = s(&receipt, "effect").unwrap_or_default();
                ctx.receipts.store(ctx.chat, receipt);
                let case = if e.starts_with("TimeoutError: ") {
                    "timeout"
                } else if is_missing(&e) {
                    "missing"
                } else {
                    "unknown"
                };
                (json!(case), effect, Some(e))
            }
        };
        rc.dispatched |= item_rc.dispatched;
        rc.unknown |= item_rc.unknown;
        if error.is_some() {
            failures += 1;
        }
        let stop = item_rc.unknown.then(|| error.clone().unwrap_or_default());
        let mut outcome = item.clone();
        outcome.insert("case".into(), case);
        outcome.insert("effect".into(), json!(effect));
        outcome.insert("id".into(), json!(item_rc.id));
        outcome.insert("error".into(), json!(error));
        outcomes.push(Value::Object(outcome));
        if let Some(e) = stop {
            let completed = outcomes.len();
            rc.value = Value::Array(outcomes);
            // That click may have landed; later rows are not clicked against an unknown state.
            return Err(format!(
                "{e} (click_each stopped after row {} of {total}: the effect of its click is unknown)",
                completed
            ));
        }
    }
    let effect = if failures > 0 && rc.dispatched {
        "partial"
    } else if failures > 0 {
        "not_dispatched"
    } else if rc.dispatched {
        "delivered"
    } else if total == 0 {
        "unchanged"
    } else {
        "skipped"
    };
    Ok(Outcome::new(effect, Value::Null, Value::Array(outcomes)))
}

// ---------------------------------------------------------------------------------------------
// Feed observations and integration seams
// ---------------------------------------------------------------------------------------------

/// One observation for a feed source: a frame for media kinds, a presence/level boolean for
/// conditions (appears/disappears/opened/closed report presence), a comparable value for
/// `changes`. `Err` means indeterminate; a pinned window that is gone is absent for conditions
/// and a stale-target LookupError for values and media.
async fn observe(ctx: &Ctx<'_>, args: &Value) -> Res<Value> {
    let spec = match args.get("spec") {
        Some(inner) if inner.is_object() => inner.clone(),
        _ => args.clone(),
    };
    let kind = s(&spec, "kind").ok_or_else(|| invalid("observe() needs a source kind"))?;
    if MEDIA_KINDS.contains(&kind.as_str()) {
        let loc = parse_locator(spec.get("target").unwrap_or(&Value::Null))?;
        let width = spec.pointer("/options/width").and_then(Value::as_u64);
        let frame = capture_frame(ctx, &loc, width, false).await?;
        return Ok(json!({
            "m_type": frame.get("m_type"), "m_content": frame.get("m_content"),
            "width": frame.get("width"), "height": frame.get("height"),
            "capture_id": frame.get("capture_id"),
        }));
    }
    let watch = parse_watch(&spec)?;
    let mut cache = Cache::default();
    let obs = sample(ctx, &watch.leaves, &mut cache).await?;
    for o in &obs {
        if let Some(e) = &o.error {
            return Err(runtime(format!("indeterminate observation: {e}")));
        }
    }
    let top_kind = watch.leaves.first().map(|l| l.kind);
    let single_leaf = matches!(watch.cases[0].1, Expr::Leaf(_));
    if single_leaf {
        let o = &obs[0];
        match top_kind {
            Some(CondKind::Changes) => {
                if o.count == 0 {
                    if let Scope::Pinned {
                        ..
                    } = watch.leaves[0].loc.scope
                    {
                        if watch.leaves[0].loc.path.is_empty() {
                            return Err(lookup(
                                "stale target: the observed window no longer exists",
                            ));
                        }
                    }
                    return Ok(Value::Null);
                }
                return Ok(o.digest.clone());
            }
            Some(CondKind::Appears) | Some(CondKind::Disappears) => return Ok(json!(o.count > 0)),
            _ => {}
        }
    }
    if !single_leaf && watch.leaves.iter().any(|l| l.kind == CondKind::Changes) {
        return Err(invalid(
            "changes() cannot be combined inside any_of/all_of/not_ for feeds",
        ));
    }
    let mut states = arm(&obs);
    for st in states.iter_mut() {
        // Inside composites a transition reads as its level: appears = present, disappears = absent.
        st.seen_absent = true;
        st.seen_present = true;
    }
    eval(&watch.cases[0].1, &watch.leaves, &obs, &states)
        .map(Value::Bool)
        .ok_or_else(|| {
            runtime(format!(
                "indeterminate observation: {}",
                last_seen(&watch, &obs)
            ))
        })
}

/// Public seam: resolve a facade locator now and describe the element with its driver handle.
async fn resolve_op(ctx: &Ctx<'_>, args: &Value) -> Res<Value> {
    let loc = target_loc(args)?;
    let shot = b(args, "screenshot").unwrap_or(false);
    let mut cache = Cache::default();
    if loc.path.is_empty() {
        let win = resolve_window(ctx, &loc.scope, &mut cache).await?;
        return Ok(
            json!({"window": win.summary(false), "scope": win.pinned_scope(), "element": null}),
        );
    }
    match find_one(ctx, &loc, shot, &mut cache).await? {
        Found::One(r, i) => {
            let tree = r.tree()?;
            let node = &tree.nodes[i];
            let mut el = element_json(tree, i);
            el["token"] = json!(node.token);
            el["screenshot_bounds"] = node.shot.map(|r| r.json()).unwrap_or(Value::Null);
            el["path"] = path_for(tree, i);
            Ok(json!({
                "window": r.win.summary(false),
                "scope": r.win.pinned_scope(),
                "element": el,
                "capture_id": tree.capture_id,
                "snapshot": tree.snapshot_id,
            }))
        }
        Found::Missing(why) => Err(lookup(why)),
    }
}

/// Public seam: the table model with cell handles, for app-specific table writers.
async fn table_op(ctx: &Ctx<'_>, args: &Value) -> Res<Value> {
    let loc = target_loc(args)?;
    let deadline = Instant::now() + timeout_arg(args, DEFAULT_TIMEOUT_S)?;
    let (win, tree, model) = table_at(ctx, &loc, deadline).await?;
    let rows: Vec<Value> = model
        .rows
        .iter()
        .map(|row| {
            let cells: Vec<Value> = row
                .cells
                .iter()
                .zip(&row.texts)
                .map(|(cell, text)| match cell {
                    Some(c) => {
                        let node = &tree.nodes[*c];
                        json!({
                            "text": text, "token": node.token, "role": node.role,
                            "bounds": node.frame.map(|r| r.json()),
                            "screenshot_bounds": node.shot.map(|r| r.json()),
                        })
                    }
                    None => json!({"text": text, "token": null}),
                })
                .collect();
            let token = row.node.and_then(|n| tree.nodes[n].token.clone());
            json!({"texts": row.texts, "cells": cells, "token": token})
        })
        .collect();
    Ok(json!({
        "window": win.summary(false),
        "scope": win.pinned_scope(),
        "table_token": tree.nodes[model.table].token,
        "headers": column_names(&model),
        "rows": rows,
        "coverage": coverage_json(&tree),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Scripted Cua driver: queued answers per op first, then a fixed answer; records every call.
    #[derive(Default)]
    struct Fake {
        calls: Mutex<Vec<(String, Value)>>,
        queued: Mutex<HashMap<String, VecDeque<Result<Value, String>>>>,
        fixed: HashMap<String, Value>,
        /// Ops that never answer, like a worker still running them.
        stalled: Vec<String>,
        /// Whether the chat holds the input: `hold_input` without a later `release_input`.
        input: Mutex<bool>,
    }

    impl Fake {
        fn on(self, op: &str, answer: Result<Value, String>) -> Self {
            self.queued
                .lock()
                .unwrap()
                .entry(op.to_string())
                .or_default()
                .push_back(answer);
            self
        }

        fn always(mut self, op: &str, answer: Value) -> Self {
            self.fixed.insert(op.to_string(), answer);
            self
        }

        fn calls(&self, op: &str) -> Vec<Value> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(name, _)| name == op)
                .map(|(_, args)| args.clone())
                .collect()
        }

        fn stall(mut self, op: &str) -> Self {
            self.stalled.push(op.to_string());
            self
        }

        fn holds_input(&self) -> bool {
            *self.input.lock().unwrap()
        }
    }

    #[async_trait]
    impl Driver for Fake {
        async fn raw(&self, op: &str, args: Value) -> Result<Value, String> {
            self.calls.lock().unwrap().push((op.to_string(), args));
            if self.stalled.iter().any(|stalled| stalled == op) {
                std::future::pending::<()>().await;
            }
            let queued = self
                .queued
                .lock()
                .unwrap()
                .get_mut(op)
                .and_then(VecDeque::pop_front);
            match queued {
                Some(answer) => answer,
                None => self
                    .fixed
                    .get(op)
                    .cloned()
                    .ok_or_else(|| format!("unsupported_op: the fake has no answer for {op}")),
            }
        }

        async fn hold_input(&self) -> Result<(), String> {
            *self.input.lock().unwrap() = true;
            Ok(())
        }

        fn release_input(&self) -> bool {
            std::mem::take(&mut *self.input.lock().unwrap())
        }
    }

    fn ctx<'a>(d: &'a dyn Driver, receipts: &'a Receipts) -> Ctx<'a> {
        Ctx {
            d,
            receipts,
            chat: "chat",
            poll: Duration::from_millis(5),
            notes: Mutex::new(Vec::new()),
        }
    }

    fn windows() -> Value {
        json!({"windows": [{
            "window_id": 7, "pid": 42, "app_name": "Sheets", "title": "Main",
            "bounds": {"x": 0, "y": 0, "width": 800, "height": 600},
            "is_on_screen": true, "z_index": 1,
        }]})
    }

    /// A window state with one "Runs" table (ID, State) holding `rows`.
    fn grid(rows: &[(&str, &str)]) -> Value {
        let mut elements = vec![
            json!({"element_index": 0, "role": "AXWindow", "label": "Main"}),
            json!({"element_index": 1, "parent_index": 0, "role": "AXTable", "label": "Runs", "element_token": "table"}),
            json!({"element_index": 2, "parent_index": 1, "role": "AXColumnHeader", "label": "ID"}),
            json!({"element_index": 3, "parent_index": 1, "role": "AXColumnHeader", "label": "State"}),
        ];
        for (n, (id, state)) in rows.iter().enumerate() {
            let row = 4 + 3 * n as u64;
            elements.push(json!({"element_index": row, "parent_index": 1, "role": "AXRow"}));
            elements.push(json!({
                "element_index": row + 1, "parent_index": row, "role": "AXCell",
                "value": id, "element_token": format!("id{n}"),
            }));
            elements.push(json!({
                "element_index": row + 2, "parent_index": row, "role": "AXCell",
                "value": state, "element_token": format!("state{n}"),
            }));
        }
        json!({"elements": elements, "elements_complete": true})
    }

    fn table() -> Value {
        json!({
            "scope": {"kind": "window", "app": "Sheets"},
            "path": [{"kind": "find", "role": "table", "name": "Runs"}],
        })
    }

    fn form_field(role: &str, label: &str, value: &str, token: &str) -> Value {
        json!({"element_index":0,"role":role,"label":label,"value":value,"element_token":token})
    }

    fn form_write(role: &str, before: Value, after: Value) -> (Fake, Value) {
        let fake = Fake::default()
            .always("list_windows", windows())
            .on("get_window_state", Ok(json!({"elements": [before]})))
            .always("get_window_state", after)
            .always(
                "set_value",
                json!({"effect":"confirmed","evidence":[{"kind":"value_readback"}]}),
            );
        let args = json!({
            "target": {"scope": {"kind":"window","app":"Sheets"},
                       "path": [{"kind":"find","role":role,"name":"Name"}]},
            "value":"Ada", "timeout":0,
        });
        (fake, args)
    }

    #[tokio::test(start_paused = true)]
    async fn field_readback_uses_the_named_control_after_token_renewal() {
        let before = form_field("text", "Name", "", "old");
        let mut next = form_field("text", "Name", "Ada", "fresh");
        next["element_index"] = json!(1);
        let other = form_field("text", "Other", "Ada", "other");
        let mut pending = next.clone();
        pending["value"] = json!("Bob");
        let (fake, args) = form_write("field", before, json!({"elements":[other, next]}));
        let fake = fake.on("get_window_state", Ok(json!({"elements":[other, pending]})));
        let receipts = Receipts::default();
        let result = run(&fake, &receipts, "chat", "set", args).await.unwrap();
        assert_eq!(result["effect"], "confirmed");
        assert_eq!(result["value"], "Ada");
        assert_eq!(fake.calls("get_window_state").len(), 3);
        let writes = fake.calls("set_value");
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0]["element_token"], "old");
        assert_eq!(writes[0]["window_id"], 7);
        assert_eq!(writes[0]["pid"], 42);
        assert_eq!(writes[0]["value"], "Ada");
    }

    #[tokio::test(start_paused = true)]
    async fn a_text_field_holding_the_same_number_spelled_differently_is_written() {
        let before = form_field("text", "Name", "1234", "old");
        let after = form_field("text", "Name", "01234", "old");
        let (fake, mut args) = form_write("field", before, json!({"elements": [after]}));
        args["value"] = json!("01234");
        let receipts = Receipts::default();
        let result = run(&fake, &receipts, "chat", "set", args).await.unwrap();
        assert_eq!(result["effect"], "confirmed");
        let writes = fake.calls("set_value");
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0]["value"], "01234");
    }

    #[tokio::test(start_paused = true)]
    async fn a_slider_holds_a_value_it_reads_back_formatted() {
        let before = form_field("slider", "Name", "10.0", "old");
        let after = form_field("slider", "Name", "42.0", "old");
        let (fake, mut args) = form_write("slider", before, json!({"elements": [after.clone()]}));
        args["value"] = json!(42);
        let receipts = Receipts::default();
        let result = run(&fake, &receipts, "chat", "set", args.clone())
            .await
            .unwrap();
        assert_eq!(result["effect"], "confirmed");
        assert_eq!(fake.calls("set_value").len(), 1);
        let (fake, _) = form_write("slider", after.clone(), json!({"elements": [after]}));
        let result = run(&fake, &receipts, "chat", "set", args).await.unwrap();
        assert_eq!(result["effect"], "unchanged");
        assert!(fake.calls("set_value").is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn field_readback_rejects_wrong_missing_ambiguous_and_replaced_controls() {
        let mut before = form_field("text", "Name", "", "old");
        before["automation_id"] = json!("customer");
        let mut same = form_field("text", "Name", "Ada", "new");
        same["automation_id"] = json!("customer");
        let mut other = same.clone();
        other["automation_id"] = json!("supplier");
        other["element_index"] = json!(1);
        other["element_token"] = json!("other");
        let mut wrong = same.clone();
        wrong["value"] = json!("Bob");
        let mut different_role = same.clone();
        different_role["role"] = json!("spin button");
        for elements in [
            json!([wrong]),
            json!([different_role]),
            json!([]),
            json!([form_field("text", "Ada", "Ada", "new")]),
            json!([same, other]),
            json!([other]),
        ] {
            let (fake, args) = form_write("field", before.clone(), json!({"elements":elements}));
            let receipts = Receipts::default();
            let result = run(&fake, &receipts, "chat", "set", args).await;
            assert!(
                result.is_err(),
                "unexpected confirmation for {elements}: {result:?}"
            );
            assert_eq!(receipts.last("chat").unwrap()["effect"], "delivered");
            assert_eq!(fake.calls("set_value").len(), 1);
            assert!(fake.calls("click").is_empty());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn field_readback_rejects_another_window_or_process_matching_the_locator() {
        let before = form_field("text", "Name", "", "old");
        let after = json!({"elements":[form_field("text", "Name", "Ada", "new")]});
        for (key, foreign) in [("window_id", 8), ("pid", 43)] {
            let mut replacement = windows();
            replacement["windows"][0][key] = json!(foreign);
            let (fake, args) = form_write("field", before.clone(), after.clone());
            let fake = fake
                .on("list_windows", Ok(windows()))
                .always("list_windows", replacement);
            let receipts = Receipts::default();
            let result = run(&fake, &receipts, "chat", "set", args).await;
            assert!(result.unwrap_err().contains("different control"));
            assert_eq!(receipts.last("chat").unwrap()["effect"], "delivered");
            assert_eq!(fake.calls("set_value").len(), 1);

            let mut foreign_snapshot = after.clone();
            foreign_snapshot[key] = json!(foreign);
            let (fake, args) = form_write("field", before.clone(), foreign_snapshot);
            let error = run(&fake, &receipts, "chat", "set", args)
                .await
                .unwrap_err();
            assert!(error.contains("did not reach"), "{error}");
            assert_eq!(receipts.last("chat").unwrap()["effect"], "delivered");
            assert_eq!(fake.calls("set_value").len(), 1);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn combo_readback_failure_never_selects_again_after_dispatch() {
        let before = form_field("combo box", "Name", "Bob", "old");
        let after = json!({"elements":[form_field("combo box", "Name", "Bob", "new")]});
        let (fake, args) = form_write("combo", before, after);
        let receipts = Receipts::default();
        let error = run(&fake, &receipts, "chat", "set", args)
            .await
            .unwrap_err();
        assert_eq!(fake.calls("set_value").len(), 1);
        assert!(fake.calls("click").is_empty());
        assert!(
            error.contains("did not reach") && error.contains("Bob"),
            "{error}"
        );
        assert_eq!(receipts.last("chat").unwrap()["effect"], "delivered");
    }

    #[tokio::test(start_paused = true)]
    async fn combo_readback_can_use_the_popup_after_a_refused_write() {
        let before = form_field("combo box", "Name", "Bob", "combo");
        let after = json!({"elements":[form_field("combo box", "Name", "Ada", "new")]});
        let (fake, args) = form_write("combo", before, after);
        let fake = fake
            .on(
                "set_value",
                Ok(json!({"effect":"refused", "error":{"code":"no_value_route"}})),
            )
            .always("click", json!({"effect":"delivered"}))
            .on(
                "get_window_state",
                Ok(json!({"elements":[form_field("list item", "Ada", "", "option")]})),
            );
        let receipts = Receipts::default();
        let result = run(&fake, &receipts, "chat", "set", args).await.unwrap();
        assert_eq!(result["effect"], "confirmed");
        assert_eq!(result["value"], "Ada");
        let clicks = fake.calls("click");
        assert_eq!(clicks.len(), 2);
        assert_eq!(clicks[0]["element_token"], "combo");
        assert_eq!(clicks[1]["element_token"], "option");
        assert_eq!(fake.calls("set_value").len(), 1);
    }

    #[test]
    fn leading_codes_decide_dispatch_and_fallback() {
        assert_eq!(
            leading_code("background_unavailable: no").as_deref(),
            Some("background_unavailable")
        );
        assert_eq!(leading_code("Error: x"), None);
        assert_eq!(
            leading_code("element_token is stale; call get_window_state again"),
            None
        );
        assert_eq!(failure_state("effect_unknown: lost"), "effect_unknown");
        assert_eq!(failure_state("timeout: slow"), "effect_unknown");
        assert_eq!(failure_state("driver_error: boom"), "effect_unknown");
        assert_eq!(
            failure_state("not_dispatched: queue closed"),
            "not_dispatched"
        );
        assert_eq!(failure_state("stale_target: gone"), "not_dispatched");
        assert_eq!(
            failure_state("element_token is stale; call get_window_state again"),
            "not_dispatched"
        );
        assert_eq!(failure_state("the AX action failed"), "effect_unknown");
        assert_eq!(
            failure_state("stale response after sending click"),
            "effect_unknown"
        );
        assert_eq!(failure_state("unexpected: stale target"), "effect_unknown");
        assert!(retry_in_foreground(
            "background_unavailable: Background delivery is unavailable"
        ));
        assert!(!retry_in_foreground("driver_error: background_unavailable"));
        assert!(!retry_in_foreground(
            "the route background_unavailable was used"
        ));
    }

    #[test]
    fn raw_errors_map_to_python_classes() {
        assert!(map_raw_error("click", "unsupported_op: no").starts_with("NotImplementedError: "));
        assert!(map_raw_error("click", "invalid_arguments: bad").starts_with("ValueError: "));
        assert!(map_raw_error("click", "desktop_off: off").starts_with("PermissionError: "));
        assert!(map_raw_error("click", "timeout: slow").starts_with("TimeoutError: "));
        assert!(
            map_raw_error("click", "stale_target: gone").starts_with("LookupError: stale target")
        );
        let unknown = map_raw_error("click", "effect_unknown: no answer; the token went stale");
        assert!(
            unknown.starts_with("RuntimeError: ") && unknown.contains("unknown"),
            "{unknown}"
        );
        assert_eq!(
            map_raw_error("click", "LookupError: no x"),
            "LookupError: no x"
        );
    }

    #[test]
    fn chords_split_into_key_and_modifiers() {
        assert_eq!(
            parse_chord("Ctrl+Shift+S").unwrap(),
            (
                "s".to_string(),
                vec!["ctrl".to_string(), "shift".to_string()]
            )
        );
        assert_eq!(
            parse_chord("Ctrl++").unwrap(),
            ("plus".to_string(), vec!["ctrl".to_string()])
        );
        assert_eq!(parse_chord("Return").unwrap().0, "enter");
        assert!(parse_chord("").unwrap_err().starts_with("ValueError: "));
        assert!(parse_chord("S+Ctrl")
            .unwrap_err()
            .starts_with("ValueError: "));
    }

    #[test]
    fn failed_receipts_name_what_was_sent() {
        let receipts = Receipts::default();
        let mut rc = Receipt::new(&receipts, "upsert", "t".into());
        assert_eq!(rc.failed("LookupError: no row")["effect"], "not_dispatched");
        rc.dispatched = true;
        assert_eq!(rc.failed("TimeoutError: slow")["case"], "timeout");
        rc.multi = true;
        assert_eq!(rc.failed("RuntimeError: x")["effect"], "partial");
        rc.unknown = true;
        assert_eq!(rc.failed("RuntimeError: x")["effect"], "effect_unknown");
    }

    #[tokio::test]
    async fn auto_delivery_falls_back_only_on_the_exact_code() {
        let fake = Fake::default()
            .on(
                "click",
                Err("background_unavailable: Background delivery is unavailable".into()),
            )
            .on(
                "click",
                Ok(json!({"action": {"effect": "confirmed", "route": "ax"}})),
            );
        let receipts = Receipts::default();
        let mut rc = Receipt::new(&receipts, "click", "t".into());
        let c = ctx(&fake, &receipts);
        input(&c, &mut rc, "click", json!({"x": 1}), Some(Delivery::Auto))
            .await
            .unwrap();
        let modes: Vec<Value> = fake
            .calls("click")
            .iter()
            .map(|a| a["delivery_mode"].clone())
            .collect();
        assert_eq!(modes, vec![json!("background"), json!("foreground")]);
        assert!(rc.dispatched && !rc.unknown);
    }

    #[tokio::test]
    async fn a_refusal_coded_background_unavailable_falls_back_too() {
        let refused = json!({"action": {
            "effect": "refused", "error": {"code": "background_unavailable", "hint": "no"},
        }});
        let fake = Fake::default()
            .on("click", Ok(refused))
            .on("click", Ok(json!({"action": {"effect": "confirmed"}})));
        let receipts = Receipts::default();
        let mut rc = Receipt::new(&receipts, "click", "t".into());
        let c = ctx(&fake, &receipts);
        input(&c, &mut rc, "click", json!({}), Some(Delivery::Auto))
            .await
            .unwrap();
        assert_eq!(fake.calls("click").len(), 2);
    }

    #[tokio::test]
    async fn effect_unknown_is_raised_once_and_never_replayed() {
        let fake = Fake::default()
            .on(
                "click",
                Err("effect_unknown: `click` got no answer (background_unavailable?)".into()),
            )
            .on("click", Ok(json!({"action": {"effect": "confirmed"}})));
        let receipts = Receipts::default();
        let mut rc = Receipt::new(&receipts, "click", "t".into());
        let c = ctx(&fake, &receipts);
        let err = input(&c, &mut rc, "click", json!({}), Some(Delivery::Auto))
            .await
            .unwrap_err();
        assert_eq!(fake.calls("click").len(), 1);
        assert!(rc.unknown);
        assert!(err.starts_with("RuntimeError: "), "{err}");
        assert_eq!(rc.failed(&err)["effect"], "effect_unknown");
    }

    #[tokio::test]
    async fn a_mention_of_the_code_is_not_the_code() {
        let fake = Fake::default().on(
            "click",
            Err("invalid_request: background_unavailable is not a delivery mode".into()),
        );
        let receipts = Receipts::default();
        let mut rc = Receipt::new(&receipts, "click", "t".into());
        let c = ctx(&fake, &receipts);
        let err = input(&c, &mut rc, "click", json!({}), Some(Delivery::Auto))
            .await
            .unwrap_err();
        assert!(err.starts_with("ValueError: "), "{err}");
        assert_eq!(fake.calls("click").len(), 1);
        assert!(!rc.unknown && !rc.dispatched);
    }

    #[tokio::test]
    async fn status_reports_enabled_without_raising() {
        let receipts = Receipts::default();
        let off = Fake::default().on("describe", Err("desktop_off: Computer Use is off".into()));
        let v = run(&off, &receipts, "chat", "status", json!({}))
            .await
            .unwrap();
        assert_eq!(v["enabled"], false);
        assert_eq!(v["available"], false);
        assert_eq!(v["reason"], "desktop_off: Computer Use is off");
        let unavailable = Fake::default().on(
            "describe",
            Ok(json!({"available": false, "reason": "no display"})),
        );
        let v = run(&unavailable, &receipts, "chat", "status", json!({}))
            .await
            .unwrap();
        assert_eq!(v["enabled"], true);
        assert_eq!(v["available"], false);
        assert_eq!(v["reason"], "no display");
    }

    #[tokio::test]
    async fn release_held_lifts_keys_then_buttons() {
        let fake = Fake::default()
            .always("keyboard_up", json!({}))
            .always("mouse_button_up", json!({}));
        let receipts = Receipts::default();
        assert!(receipts.hold_key("chat", "shift"));
        receipts.hold("chat", "left").unwrap();
        fake.hold_input().await.unwrap();
        let released = release_held_with(&fake, &receipts, "chat").await;
        assert_eq!(released.len(), 2);
        assert_eq!(fake.calls("keyboard_up"), vec![json!({"key": "shift"})]);
        // Exactly the worker's own EOF release: no pid, window or screenshot coordinates, which
        // Cua refuses once a read without a screenshot retired their frame.
        assert_eq!(fake.calls("mouse_button_up"), vec![json!({})]);
        assert_eq!(released[1]["button"], "left");
        assert_eq!(released[1]["held"], false);
        assert!(!receipts.has_held("chat"));
        assert!(!fake.holds_input());
        assert!(release_held_with(&fake, &receipts, "chat").await.is_empty());
        assert_eq!(
            fake.calls("mouse_button_up").len(),
            1,
            "nothing held, nothing sent"
        );
    }

    #[tokio::test]
    async fn release_held_keeps_what_it_could_not_release_and_the_input() {
        let fake = Fake::default()
            .on(
                "keyboard_up",
                Err("timeout: `keyboard_up` got no answer".into()),
            )
            .on(
                "mouse_button_up",
                Err("effect_unknown: the worker stopped".into()),
            )
            .on(
                "mouse_button_up",
                Err("No mouse button is currently held for cursor 'default'.".into()),
            )
            .always("keyboard_up", json!({}));
        let receipts = Receipts::default();
        receipts.hold_key("chat", "shift");
        receipts.hold("chat", "left").unwrap();
        fake.hold_input().await.unwrap();
        let first = release_held_with(&fake, &receipts, "chat").await;
        assert_eq!(
            (first[0]["ok"].clone(), first[0]["held"].clone()),
            (json!(false), json!(true))
        );
        assert_eq!(
            (first[1]["ok"].clone(), first[1]["held"].clone()),
            (json!(false), json!(true))
        );
        assert_eq!(receipts.held_keys("chat"), ["shift"]);
        assert_eq!(receipts.held_button("chat").as_deref(), Some("left"));
        assert!(
            fake.holds_input(),
            "the input stays held while a key or button is"
        );
        // Retried: the key goes up and Cua answers that its cursor holds no button.
        let second = release_held_with(&fake, &receipts, "chat").await;
        assert_eq!(second[0]["ok"], true);
        assert_eq!(
            (second[1]["ok"].clone(), second[1]["held"].clone()),
            (json!(false), json!(false))
        );
        assert!(!receipts.has_held("chat"));
        assert!(!fake.holds_input());
    }

    /// Pointer-button driver: one 800x600 window under every point of it, its screenshot at half
    /// scale, and every press and release accepted.
    fn pointer() -> Fake {
        Fake::default()
            .always("list_windows", windows())
            .always(
                "get_window_state",
                json!({"screenshot_width": 400, "screenshot_height": 300}),
            )
            .always("mouse_button_down", json!({}))
            .always("mouse_button_up", json!({}))
            .always("keyboard_down", json!({}))
            .always("keyboard_up", json!({}))
    }

    fn lookups(fake: &Fake) -> usize {
        ["list_windows", "get_window_state", "get_cursor_position"]
            .iter()
            .map(|op| fake.calls(op).len())
            .sum()
    }

    #[tokio::test(start_paused = true)]
    async fn losing_the_worker_during_key_up_keeps_the_key_but_not_the_lock() {
        use crate::desktop::controller::{testing::FakeLauncher, Controller, Tuning};
        use crate::desktop::Desktop;

        let (launcher, mut remotes) = FakeLauncher::new();
        let desktop = Desktop::with_controller(Controller::new(launcher, Tuning::default()));
        desktop.start("a").await.unwrap();
        let mut first = remotes.recv().await.unwrap();
        let (epoch, receipts) = desktop.controller.operation("a");
        let (down, ()) = tokio::join!(
            desktop.execute("a", "keyboard_down", json!({"key":"shift"})),
            async {
                let req = first.request().await;
                assert_eq!(req["op"], "keyboard_down");
                first.answer(&req, json!({"structured":{"held":true}}));
            }
        );
        down.unwrap();
        let (failed, ()) = tokio::join!(release_held(&desktop, "a"), async move {
            assert_eq!(first.request().await["op"], "keyboard_up");
            first.exit();
        });
        assert!(failed[0]["error"]
            .as_str()
            .unwrap()
            .starts_with("effect_unknown:"));
        assert_eq!(receipts.held_keys("a"), ["shift"]);
        desktop.start("b").await.unwrap();
        let _second = remotes.recv().await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), desktop.hold_input("b"))
            .await
            .unwrap()
            .unwrap();
        assert!(desktop.release_input("b"));
        let (released, ()) = tokio::join!(release_held(&desktop, "a"), async {
            let mut fresh = remotes.recv().await.unwrap();
            let req = fresh.request().await;
            assert_eq!(req["op"], "keyboard_up");
            assert_eq!(req["args"]["key"], "shift");
            fresh.answer(&req, json!({"structured":{"held":false}}));
        });
        assert_eq!(released[0]["ok"], true);
        assert_eq!(desktop.session_epoch("a"), epoch);
        assert!(!receipts.has_held("a"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_run_end_release_reserves_input_only_until_worker_exit() {
        use crate::desktop::controller::{testing::FakeLauncher, Controller, Tuning};
        use crate::desktop::Desktop;

        let (launcher, mut remotes) = FakeLauncher::new();
        launcher.ignore_eof();
        let desktop = Desktop::with_controller(Controller::new(
            launcher,
            Tuning {
                grace: Duration::from_secs(1),
                ..Tuning::default()
            },
        ));
        desktop.start("a").await.unwrap();
        let mut first = remotes.recv().await.unwrap();
        let (epoch, receipts) = desktop.controller.operation("a");
        desktop.start("b").await.unwrap();
        let _second = remotes.recv().await.unwrap();
        let (down, ()) = tokio::join!(
            desktop.execute("a", "mouse_down", json!({"x":100, "y":50})),
            async {
                for (op, data) in [
                    ("list_windows", windows()),
                    ("get_window_state", json!({})),
                    ("mouse_button_down", json!({})),
                ] {
                    let req = first.request().await;
                    assert_eq!(req["op"], op);
                    first.answer(&req, json!({"structured":data}));
                }
            }
        );
        down.unwrap();
        assert!(receipts.has_held("a"));
        let mut next = Box::pin(desktop.hold_input("b"));
        assert!(futures::poll!(&mut next).is_pending());
        let (report, ()) = tokio::join!(release_held(&desktop, "a"), async {
            let req = first.request().await;
            assert_eq!(req["op"], "mouse_button_up");
            first.answer(&req, json!({"is_error":true, "text":"BadWindow"}));
        });
        assert_eq!(report[0]["error"], "BadWindow");
        first.input_closed().await;
        assert!(futures::poll!(&mut next).is_pending());
        first.killed().await;
        tokio::time::timeout(Duration::from_secs(1), next)
            .await
            .unwrap()
            .unwrap();
        assert!(desktop.release_input("b"));
        assert_eq!(desktop.session_epoch("a"), epoch);
        assert!(!receipts.has_held("a"));
        assert!(release_held(&desktop, "a").await.is_empty());
        assert!(first.has_no_request());
    }

    #[tokio::test]
    async fn mouse_up_releases_the_held_button_without_a_window_or_screenshot_lookup() {
        let fake = pointer();
        let receipts = Receipts::default();
        let down = json!({"button": "left", "x": 100, "y": 50});
        run(&fake, &receipts, "chat", "mouse_down", down.clone())
            .await
            .unwrap();
        assert_eq!(
            fake.calls("mouse_button_down"),
            [json!({"pid": 42, "window_id": 7, "x": 50.0, "y": 25.0, "button": "left"})]
        );
        assert_eq!(receipts.held_button("chat").as_deref(), Some("left"));
        assert!(fake.holds_input());
        let looked_up = lookups(&fake);
        // A point off every window: desktop pixels Cua maps into the window the press went to.
        let up = json!({"button": "left", "x": 900, "y": 700});
        let receipt = run(&fake, &receipts, "chat", "mouse_up", up).await.unwrap();
        assert_eq!(receipt["effect"], "delivered");
        assert!(!receipts.has_held("chat"));
        assert!(!fake.holds_input());
        assert_eq!(lookups(&fake), looked_up, "a release looks nothing up");
        run(&fake, &receipts, "chat", "mouse_down", down)
            .await
            .unwrap();
        let looked_up = lookups(&fake);
        // No point: Cua releases where the button went down.
        let up = json!({"button": "left", "x": null, "y": null});
        run(&fake, &receipts, "chat", "mouse_up", up).await.unwrap();
        assert_eq!(lookups(&fake), looked_up, "a release looks nothing up");
        assert_eq!(
            fake.calls("mouse_button_up"),
            [
                json!({"x": 900.0, "y": 700.0, "coordinate_frame": "desktop"}),
                json!({}),
            ]
        );
        assert!(!receipts.has_held("chat"));
        let half = run(&fake, &receipts, "chat", "mouse_up", json!({"x": 1}))
            .await
            .unwrap_err();
        assert!(half.starts_with("ValueError: give both x and y"), "{half}");
    }

    #[tokio::test]
    async fn a_second_press_or_a_release_of_another_button_is_refused_before_dispatch() {
        let fake = pointer();
        let receipts = Receipts::default();
        let down = json!({"button": "left", "x": 10, "y": 10});
        run(&fake, &receipts, "chat", "mouse_down", down)
            .await
            .unwrap();
        let again = json!({"button": "right", "x": 20, "y": 20});
        let error = run(&fake, &receipts, "chat", "mouse_down", again)
            .await
            .unwrap_err();
        assert!(
            error.starts_with("RuntimeError: the left mouse button is still held"),
            "{error}"
        );
        assert_eq!(receipts.last("chat").unwrap()["effect"], "not_dispatched");
        let drag = json!({"path": [[1, 1], [2, 2], [3, 3]]});
        let error = run(&fake, &receipts, "chat", "mouse_drag", drag)
            .await
            .unwrap_err();
        assert!(
            error.starts_with("RuntimeError: the left mouse button is still held"),
            "{error}"
        );
        let other = run(
            &fake,
            &receipts,
            "chat",
            "mouse_up",
            json!({"button": "right"}),
        )
        .await
        .unwrap_err();
        assert!(
            other.starts_with("ValueError: the left mouse button is held, not the right one"),
            "{other}"
        );
        assert_eq!(fake.calls("mouse_button_down").len(), 1);
        assert!(fake.calls("mouse_button_up").is_empty());
        assert_eq!(receipts.held_button("chat").as_deref(), Some("left"));
        assert!(fake.holds_input());
    }

    #[tokio::test]
    async fn a_failed_release_keeps_the_button_and_the_input_until_cua_reports_nothing_held() {
        let fake = pointer()
            .on(
                "mouse_button_up",
                Err("timeout: `mouse_button_up` got no answer".into()),
            )
            .on(
                "mouse_button_up",
                Err("No mouse button is currently held for cursor 'default'.".into()),
            );
        let receipts = Receipts::default();
        run(
            &fake,
            &receipts,
            "chat",
            "mouse_down",
            json!({"x": 10, "y": 10}),
        )
        .await
        .unwrap();
        let error = run(&fake, &receipts, "chat", "mouse_up", json!({}))
            .await
            .unwrap_err();
        assert!(error.starts_with("TimeoutError: "), "{error}");
        assert_eq!(receipts.last("chat").unwrap()["effect"], "effect_unknown");
        assert_eq!(receipts.held_button("chat").as_deref(), Some("left"));
        assert!(fake.holds_input());
        let receipt = run(&fake, &receipts, "chat", "mouse_up", json!({}))
            .await
            .unwrap();
        assert_eq!(receipt["effect"], "unchanged");
        assert!(!receipts.has_held("chat"));
        assert!(!fake.holds_input());
    }

    #[tokio::test]
    async fn a_press_with_an_unknown_effect_stays_held_and_one_that_sent_nothing_does_not() {
        let fake = pointer()
            .on("keyboard_down", Ok(json!({})))
            .on(
                "keyboard_down",
                Err("not_dispatched: the worker restarted first".into()),
            )
            .on(
                "mouse_button_down",
                Err("not_dispatched: the worker restarted first".into()),
            )
            .on(
                "mouse_button_down",
                Err("driver_error: the connection dropped after the press".into()),
            );
        let receipts = Receipts::default();
        run(
            &fake,
            &receipts,
            "chat",
            "keyboard_down",
            json!({"key": "shift"}),
        )
        .await
        .unwrap();
        let again = run(
            &fake,
            &receipts,
            "chat",
            "keyboard_down",
            json!({"key": "shift"}),
        )
        .await
        .unwrap_err();
        assert!(again.contains("not_dispatched"), "{again}");
        assert_eq!(
            receipts.held_keys("chat"),
            ["shift"],
            "held before the refused press"
        );
        let press = json!({"x": 10, "y": 10});
        run(&fake, &receipts, "chat", "mouse_down", press.clone())
            .await
            .unwrap_err();
        assert_eq!(receipts.last("chat").unwrap()["effect"], "not_dispatched");
        assert_eq!(receipts.held_button("chat"), None);
        assert!(fake.holds_input(), "shift is still held, so is the input");
        let unknown = run(&fake, &receipts, "chat", "mouse_down", press)
            .await
            .unwrap_err();
        assert!(unknown.starts_with("RuntimeError: "), "{unknown}");
        assert_eq!(receipts.last("chat").unwrap()["effect"], "effect_unknown");
        assert_eq!(receipts.held_button("chat").as_deref(), Some("left"));
        let released = release_held_with(&fake, &receipts, "chat").await;
        assert_eq!(released.len(), 2);
        assert_eq!(fake.calls("keyboard_up"), [json!({"key": "shift"})]);
        assert_eq!(fake.calls("mouse_button_up"), [json!({})]);
        assert!(!receipts.has_held("chat"));
        assert!(!fake.holds_input());
    }

    #[tokio::test]
    async fn a_press_abandoned_while_the_worker_runs_it_is_still_released() {
        let fake = pointer().stall("mouse_button_down").stall("keyboard_down");
        let receipts = Receipts::default();
        let press = run(
            &fake,
            &receipts,
            "chat",
            "mouse_down",
            json!({"x": 10, "y": 10}),
        );
        assert!(tokio::time::timeout(Duration::from_millis(20), press)
            .await
            .is_err());
        let key = run(
            &fake,
            &receipts,
            "chat",
            "keyboard_down",
            json!({"key": "a"}),
        );
        assert!(tokio::time::timeout(Duration::from_millis(20), key)
            .await
            .is_err());
        assert_eq!(
            fake.calls("mouse_button_down").len(),
            1,
            "the press was sent"
        );
        assert_eq!(fake.calls("keyboard_down").len(), 1, "the press was sent");
        assert_eq!(receipts.held_button("chat").as_deref(), Some("left"));
        assert_eq!(receipts.held_keys("chat"), ["a"]);
        let released = release_held_with(&fake, &receipts, "chat").await;
        assert_eq!(released.len(), 2);
        assert_eq!(fake.calls("keyboard_up"), [json!({"key": "a"})]);
        assert_eq!(fake.calls("mouse_button_up"), [json!({})]);
        assert!(!receipts.has_held("chat"));
        assert!(!fake.holds_input());
    }

    #[tokio::test]
    async fn paging_rejects_ambiguous_or_foreign_cursors_and_conflicting_keys() {
        let fake = Fake::default()
            .always("list_windows", windows())
            .always("get_window_state", grid(&[("1", "Old"), ("2", "Same")]));
        let r = Receipts::default();
        let mut args = json!({"target":table(),"key":"ID","size":1});
        let first = run(&fake, &r, "chat", "page", args.clone()).await.unwrap();
        assert_eq!(first["items"], json!([{"ID":"1","State":"Old"}]));
        args["cursor"] = first["next"].clone();
        let second = run(&fake, &r, "chat", "page", args.clone()).await.unwrap();
        assert_eq!(second["items"][0]["ID"], "2");
        args["columns"] = json!(["ID"]);
        let error = run(&fake, &r, "chat", "page", args.clone())
            .await
            .unwrap_err();
        assert!(error.contains("different table or projection"), "{error}");
        args["cursor"] = json!({});
        assert!(run(&fake, &r, "chat", "page", args)
            .await
            .unwrap_err()
            .starts_with("ValueError:"));
        let fake = fake
            .on("get_window_state", Ok(grid(&[("1", "Different")])))
            .always("scroll", json!({"effect":"delivered"}));
        let args = json!({"target":table(),"key":"ID","all_pages":true,"_poll_ms":5});
        let error = run(&fake, &r, "chat", "rows", args).await.unwrap_err();
        assert!(error.contains("conflicting rows"), "{error}");
        assert_eq!(fake.calls("scroll").len(), 1);
    }

    #[tokio::test]
    async fn upsert_refinds_the_row_before_each_write_and_reads_it_back() {
        let fake = Fake::default()
            .always("list_windows", windows())
            .on("get_window_state", Ok(grid(&[("1", "Old"), ("2", "Same")])))
            .always("get_window_state", grid(&[("1", "New"), ("2", "Same")]))
            .always("set_value", json!({"action": {"effect": "confirmed"}}));
        let receipts = Receipts::default();
        let args = json!({
            "target": table(),
            "records": [{"ID": "1", "State": "New"}, {"ID": "2", "State": "Same"}],
            "key": "ID",
            "_poll_ms": 5,
        });
        let value = run(&fake, &receipts, "chat", "upsert", args).await.unwrap();
        assert_eq!(value["changed"], json!([["1"]]));
        assert_eq!(value["unchanged"], json!([["2"]]));
        assert_eq!(value["inserted"], json!([]));
        assert_eq!(value["remaining"], 0);
        let writes = fake.calls("set_value");
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0]["element_token"], "state0");
        assert_eq!(writes[0]["value"], "New");
        // One snapshot before writing, one read-back, one fresh snapshot for the second record.
        assert_eq!(fake.calls("get_window_state").len(), 3);
        assert_eq!(receipts.last("chat").unwrap()["effect"], "confirmed");
    }

    #[tokio::test]
    async fn upsert_inserts_a_new_key_into_the_trailing_blank_row() {
        let fake = Fake::default()
            .always("list_windows", windows())
            .on("get_window_state", Ok(grid(&[("1", "Old"), ("", "")])))
            .on("get_window_state", Ok(grid(&[("1", "Old"), ("", "")])))
            .on("get_window_state", Ok(grid(&[("1", "Old"), ("9", "")])))
            .always("get_window_state", grid(&[("1", "Old"), ("9", "x")]))
            .always("set_value", json!({"action": {"effect": "confirmed"}}));
        let receipts = Receipts::default();
        let args = json!({
            "target": table(), "records": [{"ID": "9", "State": "x"}], "key": "ID", "_poll_ms": 5,
        });
        let value = run(&fake, &receipts, "chat", "upsert", args).await.unwrap();
        assert_eq!(value["inserted"], json!([["9"]]));
        let tokens: Vec<Value> = fake
            .calls("set_value")
            .iter()
            .map(|a| a["element_token"].clone())
            .collect();
        assert_eq!(tokens, vec![json!("id1"), json!("state1")]);
    }

    #[tokio::test]
    async fn upsert_failures_raise_and_are_never_unchanged() {
        let fake = Fake::default()
            .always("list_windows", windows())
            .always("get_window_state", grid(&[("1", "Old")]))
            .on(
                "set_value",
                Err("effect_unknown: `set_value` got no answer".into()),
            );
        let receipts = Receipts::default();
        let args = json!({
            "target": table(),
            "records": [{"ID": "1", "State": "New"}, {"ID": "3", "State": "x"}],
            "key": "ID",
            "_poll_ms": 5,
        });
        let err = run(&fake, &receipts, "chat", "upsert", args)
            .await
            .unwrap_err();
        assert!(err.starts_with("RuntimeError: "), "{err}");
        assert_eq!(fake.calls("set_value").len(), 1);
        let receipt = receipts.last("chat").unwrap();
        assert_eq!(receipt["effect"], "effect_unknown");
        assert_eq!(receipt["value"]["processed"], 0);
        assert_eq!(receipt["value"]["remaining"], 2);
        assert_eq!(receipt["value"]["failed"][0]["key"], json!(["1"]));
    }

    #[tokio::test]
    async fn upsert_without_a_blank_row_fails_before_any_input() {
        let fake = Fake::default()
            .always("list_windows", windows())
            .always("get_window_state", grid(&[("1", "Old")]));
        let receipts = Receipts::default();
        let args = json!({
            "target": table(), "records": [{"ID": "9", "State": "x"}], "key": "ID", "_poll_ms": 5,
        });
        let err = run(&fake, &receipts, "chat", "upsert", args)
            .await
            .unwrap_err();
        assert!(err.starts_with("LookupError: no row has the key"), "{err}");
        assert!(fake.calls("set_value").is_empty());
        assert_eq!(receipts.last("chat").unwrap()["effect"], "not_dispatched");
    }

    #[tokio::test]
    async fn upsert_checks_records_and_columns_before_writing() {
        let fake = Fake::default()
            .always("list_windows", windows())
            .always("get_window_state", grid(&[("1", "Old")]));
        let receipts = Receipts::default();
        let unknown_column = json!({
            "target": table(), "records": [{"ID": "1", "Color": "red"}], "key": "ID",
        });
        let err = run(&fake, &receipts, "chat", "upsert", unknown_column)
            .await
            .unwrap_err();
        assert!(
            err.starts_with("LookupError: column \"Color\" not found"),
            "{err}"
        );
        let repeated = json!({
            "target": table(), "records": [{"ID": "1"}, {"ID": " 1 "}], "key": "ID",
        });
        let err = run(&fake, &receipts, "chat", "upsert", repeated)
            .await
            .unwrap_err();
        assert!(
            err.starts_with("ValueError: upsert() records repeat the key"),
            "{err}"
        );
        assert!(fake.calls("set_value").is_empty());
    }

    fn win_locator(path: Value) -> Value {
        json!({"scope": {"kind": "window", "app": "Sheets"}, "path": path})
    }

    fn shown(x: f64, y: f64) -> Value {
        json!({"x": x, "y": y, "w": 40, "h": 20})
    }

    #[test]
    fn typed_quotes_dots_and_numbers_match_what_the_app_shows() {
        assert!(text_eq("Don't Save...", "Don\u{2019}t Save\u{2026}"));
        assert!(text_eq("\"Quoted\"", "\u{201c}Quoted\u{201d}"));
        assert!(text_eq("ID", "\u{fffc}ID\u{fffc}"));
        assert!(!text_eq("Dont Save", "Don\u{2019}t Save"));
        assert!(value_eq("42.0", "42", true));
        assert!(value_eq(" 1e3 ", "1000", true));
        assert!(!value_eq("42.5", "42", true));
        assert!(value_eq("0.30000000000000004", "0.3", true));
        assert!(!value_eq("1000000001", "1000000000", true));
        assert!(!value_eq("1700000000001", "1700000000000", true));
        assert!(!value_eq("2000000000000001", "2000000000000000", true));
        assert!(!value_eq("2000000000000001.0", "2000000000000000", true));
        assert!(!value_eq("9007199254740993", "9007199254740992", true));
        assert!(!value_eq("4503599627370497", "4503599627370496.0", true));
        assert!(value_eq("-7.00", "-7", true));
        assert!(!value_eq("", "0", true));
        assert!(!value_eq("abc", "abd", true));
        // A text field's value is text: a leading zero or another spelling is another value.
        assert!(!value_eq("1234", "01234", false));
        assert!(!value_eq("42.0", "42", false));
        assert!(values_equal(&json!("42.0"), &json!(42)));
        assert!(!values_equal(&json!("42.1"), &json!(42)));
        assert!(!values_equal(&json!("1234"), &json!("01234")));
    }

    #[test]
    fn the_off_screen_advisory_is_a_flag_not_part_of_the_name() {
        let noted = format!("Clear Display [Escape]; {OFFSCREEN_NOTE}");
        let node = node_from(&json!({"role": "push button", "label": noted}), true);
        assert_eq!(node.label.as_deref(), Some("Clear Display [Escape]"));
        assert!(node.offscreen && !on_screen(&node));
        let bare = node_from(
            &json!({"role": "push button", "label": OFFSCREEN_NOTE}),
            true,
        );
        assert_eq!(bare.label, None);
        assert!(bare.offscreen);
        let plain = node_from(
            &json!({"role": "push button", "label": "7", "frame": shown(1.0, 1.0)}),
            true,
        );
        assert_eq!(plain.label.as_deref(), Some("7"));
        assert!(!plain.offscreen && on_screen(&plain));
        assert_eq!(
            element_json(
                &build_tree(
                    Win::default(),
                    json!({"elements": [
                        {"element_index": 0, "role": "push button", "label": noted, "focused": false},
                    ]})
                ),
                0
            )["offscreen"],
            true
        );
    }

    #[tokio::test]
    async fn a_hidden_duplicate_does_not_make_a_click_ambiguous() {
        let visible = json!({
            "element_index": 0, "role": "push button", "label": "7", "element_token": "shown",
            "frame": shown(10.0, 10.0),
        });
        let hidden = json!({
            "element_index": 1, "role": "push button", "element_token": "hidden",
            "label": format!("7; {OFFSCREEN_NOTE}"),
        });
        let fake = Fake::default()
            .always("list_windows", windows())
            .always(
                "get_window_state",
                json!({"elements": [hidden, visible.clone()]}),
            )
            .always("click", json!({"action": {"effect": "confirmed"}}));
        let receipts = Receipts::default();
        let seven = json!({
            "target": win_locator(json!([{"kind": "find", "role": "button", "name": "7"}])),
            "timeout": 0,
        });
        let result = run(&fake, &receipts, "chat", "click", seven.clone())
            .await
            .unwrap();
        let clicks = fake.calls("click");
        assert_eq!(clicks.len(), 1);
        assert_eq!(clicks[0]["element_token"], "shown");
        assert!(
            result["warning"]
                .as_str()
                .is_some_and(|w| w.contains("only one on screen")),
            "{result}"
        );

        let mut twin = visible.clone();
        twin["element_index"] = json!(1);
        twin["element_token"] = json!("twin");
        twin["frame"] = shown(100.0, 10.0);
        let fake = Fake::default()
            .always("list_windows", windows())
            .always("get_window_state", json!({"elements": [visible, twin]}));
        let error = run(&fake, &receipts, "chat", "click", seven)
            .await
            .unwrap_err();
        assert!(error.starts_with("LookupError: "), "{error}");
        assert!(fake.calls("click").is_empty());
    }

    fn focused_on(scope: &Value, path: Value) -> Value {
        json!({"domain": "desktop", "kind": "focused", "target": {"scope": scope, "path": path}, "options": {}})
    }

    #[tokio::test]
    async fn feeds_pin_windows_but_keep_watching_the_focus() {
        let fake = Fake::default()
            .always("list_windows", windows())
            .always("list_apps", json!({"apps": [{"pid": 42, "active": true}]}));
        let receipts = Receipts::default();
        let leaf = |kind: &str, path: Value, options: Value| {
            json!({
                "domain": "desktop", "kind": kind, "options": options,
                "target": {"scope": {"kind": "active"}, "path": path},
            })
        };
        let focus = json!({"focus": true});
        let field = json!([{"kind": "find", "role": "field", "name": "Name"}]);
        let any = json!({
            "domain": "desktop", "kind": "any_of", "target": {},
            "options": {"items": [
                leaf("changes", json!([]), focus.clone()),
                leaf("changes", json!([]), json!({})),
                leaf("focused", json!([]), json!({})),
                leaf("changes", field, focus.clone()),
            ]},
        });
        let bound = run(&fake, &receipts, "chat", "bind", any).await.unwrap();
        let kinds: Vec<Value> = (0..4)
            .map(|k| bound["options"]["items"][k]["target"]["scope"]["kind"].clone())
            .collect();
        assert_eq!(
            kinds,
            [
                json!("active"),
                json!("pinned"),
                json!("pinned"),
                json!("pinned")
            ]
        );
        assert_eq!(bound["options"]["items"][1]["target"]["scope"]["id"], 7);
        let single = run(
            &fake,
            &receipts,
            "chat",
            "bind",
            leaf("changes", json!([]), focus.clone()),
        )
        .await
        .unwrap();
        assert_eq!(single["target"]["scope"], json!({"kind": "active"}));

        // A focus source changes with the active window, not with its title.
        let mut renamed = windows();
        renamed["windows"][0]["title"] = json!("Main *");
        let mut other = windows();
        other["windows"][0]["window_id"] = json!(8);
        let fake = Fake::default()
            .on("list_windows", Ok(windows()))
            .on("list_windows", Ok(renamed.clone()))
            .on("list_windows", Ok(renamed.clone()))
            .on("list_windows", Ok(other))
            .always("list_apps", json!({"apps": [{"pid": 42, "active": true}]}));
        let observe = |options: Value| json!({"spec": leaf("changes", json!([]), options)});
        let mut seen = Vec::new();
        for options in [focus.clone(), focus.clone(), json!({}), focus] {
            seen.push(
                run(&fake, &receipts, "chat", "observe", observe(options))
                    .await
                    .unwrap(),
            );
        }
        assert_eq!(seen[0], seen[1]);
        assert_eq!(seen[2]["title"], "Main *");
        assert_ne!(seen[0], seen[3]);
    }

    #[tokio::test]
    async fn focused_is_observed_for_windows_and_for_reported_elements() {
        let mut front = windows()["windows"][0].clone();
        front["z_index"] = json!(2);
        let back = json!({
            "window_id": 8, "pid": 43, "app_name": "Notes", "title": "Other",
            "bounds": {"x": 0, "y": 0, "width": 300, "height": 200},
            "is_on_screen": true, "z_index": 1,
        });
        let field = |focus: Option<bool>| {
            let mut f = form_field("text", "Name", "", "f");
            if let Some(focus) = focus {
                f["focused"] = json!(focus);
            }
            json!({"elements": [f]})
        };
        let fake = Fake::default()
            .always("list_windows", json!({"windows": [back, front]}))
            .always("list_apps", json!({"apps": []}))
            .always("get_window_state", field(Some(true)))
            .always("type_text", json!({"action": {"effect": "confirmed"}}));
        let receipts = Receipts::default();
        let sheets = json!({"kind": "window", "app": "Sheets"});
        let notes = json!({"kind": "window", "app": "Notes"});
        let name = json!([{"kind": "find", "role": "field", "name": "Name"}]);
        let typing = |when: Value| json!({"target": {"scope": sheets, "path": name}, "text": "x", "when": when, "timeout": 0});
        let sent = run(
            &fake,
            &receipts,
            "chat",
            "type",
            typing(focused_on(&sheets, json!([]))),
        )
        .await
        .unwrap();
        assert_eq!(sent["effect"], "delivered");
        let skipped = run(
            &fake,
            &receipts,
            "chat",
            "type",
            typing(focused_on(&notes, json!([]))),
        )
        .await
        .unwrap();
        assert_eq!(skipped["case"], "skipped");
        assert_eq!(fake.calls("type_text").len(), 1);
        let element = run(
            &fake,
            &receipts,
            "chat",
            "type",
            typing(focused_on(&sheets, name.clone())),
        )
        .await
        .unwrap();
        assert_eq!(element["effect"], "delivered");
        assert_eq!(fake.calls("type_text").len(), 2);

        let unreported = Fake::default()
            .always("list_windows", windows())
            .always("list_apps", json!({"apps": []}))
            .always("get_window_state", field(None));
        let error = run(
            &unreported,
            &receipts,
            "chat",
            "type",
            typing(focused_on(&sheets, name.clone())),
        )
        .await
        .unwrap_err();
        assert!(error.starts_with("NotImplementedError: "), "{error}");
        assert!(unreported.calls("type_text").is_empty());
    }

    #[tokio::test]
    async fn apps_lists_each_app_once_without_background_processes() {
        let apps = json!({"apps": [
            {"pid": 11, "name": "Slack", "bundle_id": "slack", "kind": "desktop", "running": true,
             "active": false, "windows": [{"window_id": 1}]},
            {"pid": 12, "name": "Slack", "bundle_id": "slack", "kind": "desktop", "running": true,
             "active": false, "windows": []},
            {"pid": 2, "name": "kworker/0:1", "kind": null, "running": true, "windows": []},
            {"pid": 30, "name": "python3", "kind": null, "running": true,
             "windows": [{"window_id": 5}]},
            {"pid": 0, "name": "Calculator", "bundle_id": "org.gnome.Calculator", "kind": "desktop",
             "running": false, "windows": []},
        ]});
        let fake = Fake::default().always("list_apps", apps);
        let receipts = Receipts::default();
        let listed = run(&fake, &receipts, "chat", "apps", json!({}))
            .await
            .unwrap();
        let names: Vec<&str> = listed
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["Slack", "python3", "Calculator"]);
        assert_eq!(listed[0]["pids"], json!([11, 12]));
        assert_eq!(listed[1]["pids"], json!([30]));
        assert_eq!(listed[2]["pids"], json!([]));
        assert_eq!(listed[2]["running"], false);
        let all = run(&fake, &receipts, "chat", "apps", json!({"all": true}))
            .await
            .unwrap();
        assert_eq!(all.as_array().unwrap().len(), 5);
    }

    #[tokio::test]
    async fn right_double_and_row_clicks_use_the_real_pointer_or_refuse() {
        let button = json!({
            "element_index": 0, "role": "push button", "label": "7", "element_token": "b",
            "actions": ["click"], "frame": shown(10.0, 10.0),
        });
        let row_cell = json!({
            "element_index": 1, "role": "table cell", "label": "item000", "element_token": "c",
            "actions": ["activate"], "frame": shown(10.0, 40.0),
        });
        let toggle_cell = json!({
            "element_index": 2, "role": "table cell", "label": "done", "element_token": "t",
            "actions": ["activate", "toggle"], "frame": shown(60.0, 40.0),
        });
        let pixel_button = json!({
            "element_index": 3, "role": "push button", "label": "8", "actions": ["click"],
            "frame": shown(110.0, 10.0),
            "screenshot_frame": {"x": 100, "y": 0, "width": 20, "height": 20},
        });
        let pixel_cell = json!({
            "element_index": 4, "role": "table cell", "label": "item001", "actions": ["activate"],
            "frame": shown(10.0, 70.0),
            "screenshot_frame": {"x": 0, "y": 60, "width": 20, "height": 20},
        });
        let fake = Fake::default()
            .always("list_windows", windows())
            .always(
                "get_window_state",
                json!({
                    "elements": [button, row_cell, toggle_cell, pixel_button, pixel_cell],
                    "screenshot_width": 400, "screenshot_height": 300,
                }),
            )
            .always("click", json!({"action": {"effect": "confirmed"}}));
        let receipts = Receipts::default();
        let click = |name: &str, extra: Value| {
            let mut args = json!({
                "target": win_locator(json!([{"kind": "find", "name": name}])), "timeout": 0,
            });
            for (k, v) in extra.as_object().unwrap() {
                args[k.as_str()] = v.clone();
            }
            args
        };
        let right = run(
            &fake,
            &receipts,
            "chat",
            "click",
            click("7", json!({"button": "right"})),
        )
        .await
        .unwrap();
        assert!(
            right["warning"]
                .as_str()
                .is_some_and(|w| w.contains("real pointer")),
            "{right}"
        );
        run(
            &fake,
            &receipts,
            "chat",
            "click",
            click("7", json!({"count": 2})),
        )
        .await
        .unwrap();
        let error = run(
            &fake,
            &receipts,
            "chat",
            "click",
            click("7", json!({"button": "right", "delivery": "background"})),
        )
        .await
        .unwrap_err();
        assert!(error.starts_with("ValueError: "), "{error}");
        run(
            &fake,
            &receipts,
            "chat",
            "click",
            click("item000", json!({})),
        )
        .await
        .unwrap();
        run(&fake, &receipts, "chat", "click", click("done", json!({})))
            .await
            .unwrap();
        // Without a token the click goes to a point, whose background routes may still fire the
        // control's action: a right-click and a plain click on an activate-only cell take the real
        // pointer, and background delivery is refused for them.
        for (name, gesture) in [
            ("8", json!({"button": "right"})),
            ("8", json!({"button": "middle"})),
            ("8", json!({"count": 2})),
            ("item001", json!({})),
        ] {
            let mut extra = gesture.clone();
            extra["delivery"] = json!("background");
            let error = run(&fake, &receipts, "chat", "click", click(name, extra))
                .await
                .unwrap_err();
            assert!(
                error.starts_with("ValueError: "),
                "{name} {gesture}: {error}"
            );
        }
        run(
            &fake,
            &receipts,
            "chat",
            "click",
            click("8", json!({"button": "right"})),
        )
        .await
        .unwrap();
        run(
            &fake,
            &receipts,
            "chat",
            "click",
            click("item001", json!({})),
        )
        .await
        .unwrap();
        let points: Vec<(Value, Value)> = fake
            .calls("click")
            .iter()
            .skip(4)
            .map(|c| (c["x"].clone(), c["y"].clone()))
            .collect();
        assert_eq!(
            points,
            [(json!(110.0), json!(10.0)), (json!(10.0), json!(70.0))]
        );
        let sent: Vec<(Value, Value, Value, Value)> = fake
            .calls("click")
            .iter()
            .map(|c| {
                (
                    c["element_token"].clone(),
                    c["button"].clone(),
                    c["count"].clone(),
                    c["delivery_mode"].clone(),
                )
            })
            .collect();
        assert_eq!(
            sent,
            [
                (json!("b"), json!("right"), json!(1), json!("foreground")),
                (json!("b"), json!("left"), json!(2), json!("foreground")),
                (json!("c"), json!("left"), json!(1), json!("foreground")),
                (json!("t"), json!("left"), json!(1), json!("background")),
                (Value::Null, json!("right"), json!(1), json!("foreground")),
                (Value::Null, json!("left"), json!(1), json!("foreground")),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_field_renamed_by_its_text_is_read_back_at_its_place() {
        let mut before = form_field("text", "Name", "", "old");
        before["frame"] = shown(10.0, 20.0);
        let mut renamed = form_field("text", "Ada", "Ada", "new");
        renamed["frame"] = shown(10.0, 20.0);
        let (fake, args) = form_write("field", before.clone(), json!({"elements": [renamed]}));
        let receipts = Receipts::default();
        let result = run(&fake, &receipts, "chat", "set", args).await.unwrap();
        assert_eq!(result["effect"], "confirmed");
        assert_eq!(result["value"], "Ada");

        let mut moved = form_field("text", "Ada", "Ada", "new");
        moved["frame"] = shown(10.0, 80.0);
        let (fake, args) = form_write("field", before, json!({"elements": [moved]}));
        let error = run(&fake, &receipts, "chat", "set", args)
            .await
            .unwrap_err();
        assert!(error.contains("did not reach"), "{error}");
        assert_eq!(fake.calls("set_value").len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_write_that_closes_its_window_says_it_may_have_submitted_a_dialog() {
        let before = form_field("text", "Name", "", "old");
        let (fake, args) = form_write("field", before, json!({"elements": []}));
        let fake = fake
            .on("list_windows", Ok(windows()))
            .always("list_windows", json!({"windows": []}));
        let receipts = Receipts::default();
        let error = run(&fake, &receipts, "chat", "set", args)
            .await
            .unwrap_err();
        assert!(
            error.contains("closed") && error.contains("submitted a dialog"),
            "{error}"
        );
        assert_eq!(receipts.last("chat").unwrap()["effect"], "delivered");
        assert_eq!(fake.calls("set_value").len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_combo_that_never_shows_its_selection_is_delivered_with_a_warning() {
        let before = form_field("combo box", "Name", "", "combo");
        let after = json!({"elements": [form_field("combo box", "Name", "", "new")]});
        let (fake, args) = form_write("combo", before, after);
        let receipts = Receipts::default();
        let result = run(&fake, &receipts, "chat", "set", args).await.unwrap();
        assert_eq!(result["effect"], "delivered");
        assert!(
            result["warning"]
                .as_str()
                .is_some_and(|w| w.contains("does not expose its selection")),
            "{result}"
        );
        assert_eq!(fake.calls("set_value").len(), 1);
        assert!(fake.calls("click").is_empty());
    }

    fn frame_el(index: u64, label: &str) -> Value {
        json!({"element_index": index, "role": "frame", "label": label, "depth": 0})
    }

    fn child_el(index: u64, parent: u64, label: &str) -> Value {
        json!({"element_index": index, "parent_index": parent, "role": "push button", "label": label, "depth": 1})
    }

    fn native(id: u64, pid: u32, title: &str) -> Win {
        Win {
            id,
            pid,
            app: "Files".into(),
            title: title.into(),
            ..Win::default()
        }
    }

    fn kept(state: &Value) -> Vec<u64> {
        state["elements"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["element_index"].as_u64().unwrap())
            .collect()
    }

    #[test]
    fn frames_of_the_apps_other_windows_are_dropped() {
        let movies = native(1, 9, "Movies");
        let wins = [
            movies.clone(),
            native(2, 9, "downloads"),
            native(3, 10, "downloads"),
        ];
        let mut state = json!({"elements": [
            frame_el(0, "Movies"), child_el(1, 0, "Back"),
            frame_el(2, "downloads"), child_el(3, 2, "Stop"),
            {"element_index": 4, "role": "window", "depth": 0}, child_el(5, 4, "Open"),
        ], "observations": [
            {"parent_index": 3, "role": "label", "label": "x"},
            {"parent_index": 1, "role": "label", "label": "y"},
        ], "elements_complete": true});
        let unscoped = state.clone();
        state["accessibility_window_scoped"] = json!(false);
        scope_state_to_window(&mut state, &movies, &wins);
        assert_eq!(kept(&state), [0, 1, 4, 5]);
        assert_eq!(state["observations"].as_array().unwrap().len(), 1);
        assert_eq!(state["elements_complete"], true);

        // A driver that does not report the walk's scope walked one window.
        let mut state = unscoped.clone();
        scope_state_to_window(&mut state, &movies, &wins);
        assert_eq!(state, unscoped);

        // Only another window's frame was walked: nothing of this window can be claimed.
        let target = native(5, 9, "CU Form Test - Google Chrome");
        let chat = native(6, 9, "Refact.ai Chat - Google Chrome");
        let mut state = json!({"elements": [
            frame_el(0, "Refact.ai Chat - Google Chrome"), child_el(1, 0, "Stop generation"),
        ], "elements_complete": true, "accessibility_window_scoped": false});
        scope_state_to_window(&mut state, &target, &[target.clone(), chat]);
        assert!(kept(&state).is_empty());
        assert_eq!(state["elements_complete"], false);
        assert!(state["degraded_reason"]
            .as_str()
            .is_some_and(|r| r.contains("CU Form Test")));

        // An untitled alert keeps its own top-level; the main window's goes.
        let main = native(7, 9, "doc.txt - gedit");
        let alert = native(8, 9, "");
        let mut state = json!({"elements": [
            frame_el(0, "doc.txt - gedit"), child_el(1, 0, "Save"),
            {"element_index": 2, "role": "alert", "label": "Question", "depth": 0},
            child_el(3, 2, "Cancel"),
        ], "accessibility_window_scoped": false});
        scope_state_to_window(&mut state, &alert, &[main, alert.clone()]);
        assert_eq!(kept(&state), [2, 3]);
        assert!(state.get("elements_complete").is_none());

        // In an application-wide walk two windows with one title cannot be told apart, even when
        // only one of their frames was walked: nothing is kept, not even a control under no frame.
        let home = native(10, 9, "Home");
        let twins = [home.clone(), native(11, 9, "Home")];
        for frames in [
            json!([frame_el(0, "Home"), frame_el(1, "Home")]),
            json!([
                frame_el(0, "Home"),
                child_el(1, 0, "Save"),
                child_el(2, 9, "Save")
            ]),
        ] {
            let mut state = json!({"elements": frames, "accessibility_window_scoped": false,
                                   "observations": [{"role": "label", "label": "x"}]});
            scope_state_to_window(&mut state, &home, &twins);
            assert!(kept(&state).is_empty());
            assert_eq!(state["observations"], json!([]));
            assert_eq!(state["elements_complete"], false);
            assert_eq!(state[OWNERSHIP_UNPROVEN], true);
        }

        // A walk the driver scoped to the window keeps its frame despite a sibling's title, but
        // not a frame that names the sibling better.
        let mut state = json!({"elements": [frame_el(0, "Home"), child_el(1, 0, "Back")],
                               "elements_complete": true, "accessibility_window_scoped": true});
        let before = state.clone();
        scope_state_to_window(&mut state, &home, &twins);
        assert_eq!(state, before);
        let mut state = json!({"elements": [frame_el(0, "Movies")],
                               "accessibility_window_scoped": true});
        scope_state_to_window(&mut state, &home, &[home.clone(), native(11, 9, "Movies")]);
        assert!(kept(&state).is_empty());

        // A process with one window keeps what the driver walked.
        let only = native(12, 9, "Movies");
        let mut state = json!({"elements": [frame_el(0, "Something else")],
                               "accessibility_window_scoped": false});
        let before = state.clone();
        scope_state_to_window(&mut state, &only, &[only.clone(), native(13, 14, "Movies")]);
        assert_eq!(state, before);

        assert_eq!(title_match("Movies", "Movies"), 2);
        assert_eq!(title_match("Movies - Files", "Movies"), 1);
        assert_eq!(title_match("Movies", "Movies \u{2014} Files"), 1);
        assert_eq!(title_match("Movies", "Movies Files"), 0);
        assert_eq!(title_match("Movies2", "Movies"), 0);
        assert_eq!(title_match("", "Movies"), 0);
    }

    #[tokio::test]
    async fn a_guard_on_windows_that_cannot_be_told_apart_dispatches_nothing() {
        let mut twins = windows();
        let mut twin = twins["windows"][0].clone();
        twin["window_id"] = json!(8);
        twins["windows"].as_array_mut().unwrap().push(twin);
        let fake = Fake::default()
            .always("list_windows", twins)
            .always(
                "get_window_state",
                json!({"elements": [
                    frame_el(0, "Main"), child_el(1, 0, "Blocking"),
                    frame_el(2, "Main"), child_el(3, 2, "Blocking"),
                ], "accessibility_window_scoped": false}),
            )
            .always("press_key", json!({"action": {"effect": "confirmed"}}));
        let receipts = Receipts::default();
        let window = json!({"kind": "window", "id": 7});
        let blocking = json!({"domain": "desktop", "kind": "hidden", "options": {},
            "target": {"scope": window, "path": [{"kind": "find", "name": "Blocking"}]}});
        let args = json!({"target": {"scope": window, "path": []}, "chord": "Enter",
                          "when": blocking, "timeout": 0});
        let error = run(&fake, &receipts, "chat", "press", args.clone())
            .await
            .unwrap_err();
        assert!(error.starts_with("RuntimeError: "), "{error}");
        assert!(error.contains("cannot be told apart"), "{error}");
        // A row lookup finds no table there, which proves nothing either.
        let mut by_row = args;
        by_row["when"]["target"]["path"] = json!([{"kind": "row", "key": {"ID": "1"}}]);
        let error = run(&fake, &receipts, "chat", "press", by_row)
            .await
            .unwrap_err();
        assert!(error.starts_with("RuntimeError: "), "{error}");
        assert!(fake.calls("press_key").is_empty());

        // Reads cannot answer from it either.
        let query =
            json!({"target": {"scope": window, "path": [{"kind": "find", "name": "Blocking"}]}});
        for op in ["exists", "count", "all"] {
            let error = run(&fake, &receipts, "chat", op, query.clone())
                .await
                .unwrap_err();
            assert!(error.contains("cannot be told apart"), "{op}: {error}");
        }
        let changes = json!({"spec": {"domain": "desktop", "kind": "changes", "options": {},
                                      "target": {"scope": window, "path": []}}});
        let error = run(&fake, &receipts, "chat", "observe", changes)
            .await
            .unwrap_err();
        assert!(error.contains("cannot be told apart"), "{error}");
    }

    #[tokio::test]
    async fn a_locator_never_reaches_another_window_of_the_same_app() {
        let target = json!({
            "window_id": 7, "pid": 42, "app_name": "Sheets", "title": "Main",
            "bounds": {"x": 0, "y": 0, "width": 800, "height": 600}, "is_on_screen": true,
            "z_index": 2,
        });
        let mut other = target.clone();
        other["window_id"] = json!(8);
        other["title"] = json!("Chat");
        other["z_index"] = json!(1);
        let fake = Fake::default()
            .always("list_windows", json!({"windows": [target, other]}))
            .always(
                "get_window_state",
                json!({"elements": [frame_el(0, "Chat"), child_el(1, 0, "Stop")],
                       "accessibility_window_scoped": false}),
            )
            .always("click", json!({"action": {"effect": "confirmed"}}));
        let receipts = Receipts::default();
        let args = json!({
            "target": {"scope": {"kind": "window", "app": "Sheets", "title": "Main"},
                       "path": [{"kind": "find", "role": "button", "name": "Stop"}]},
            "timeout": 0,
        });
        let error = run(&fake, &receipts, "chat", "click", args)
            .await
            .unwrap_err();
        assert!(error.starts_with("LookupError: "), "{error}");
        assert!(fake.calls("click").is_empty());
    }

    #[test]
    fn snapshot_limits_buy_walk_time() {
        assert_eq!(
            snapshot_budget(None, None).unwrap(),
            (MAX_ELEMENTS, WALK_TIMEOUT_MS)
        );
        assert_eq!(
            snapshot_budget(Some(100), None).unwrap(),
            (MAX_ELEMENTS, WALK_TIMEOUT_MS)
        );
        assert_eq!(
            snapshot_budget(Some(10_000), None).unwrap(),
            (10_000, 50_000)
        );
        assert_eq!(
            snapshot_budget(Some(100_000), None).unwrap(),
            (SNAPSHOT_MAX_ELEMENTS, SNAPSHOT_MAX_WALK_MS)
        );
        assert_eq!(
            snapshot_budget(None, Some(20.0)).unwrap(),
            (MAX_ELEMENTS, 20_000)
        );
        // Wrapping multiplication would make this 4 ms.
        assert_eq!(
            snapshot_budget(Some((u64::MAX / 5 + 1) as usize), None).unwrap(),
            (SNAPSHOT_MAX_ELEMENTS, SNAPSHOT_MAX_WALK_MS)
        );
        assert_eq!(
            snapshot_budget(None, Some(1e300)).unwrap(),
            (MAX_ELEMENTS, SNAPSHOT_MAX_WALK_MS)
        );
        assert!(snapshot_budget(None, Some(0.0))
            .unwrap_err()
            .starts_with("ValueError: "));
        assert!(snapshot_budget(None, Some(f64::NAN)).is_err());
    }

    #[tokio::test]
    async fn snapshot_asks_the_driver_for_the_requested_budget() {
        let fake = Fake::default().always("list_windows", windows()).always(
            "get_window_state",
            json!({"elements": [frame_el(0, "Main")]}),
        );
        let receipts = Receipts::default();
        let args = json!({"target": win_locator(json!([])), "limit": 10_000});
        run(&fake, &receipts, "chat", "snapshot", args)
            .await
            .unwrap();
        let reads = fake.calls("get_window_state");
        assert_eq!(reads[0]["max_elements"], 10_000);
        assert_eq!(reads[0]["timeout_ms"], 50_000);
    }

    #[tokio::test]
    async fn a_tree_view_without_a_table_object_reads_as_a_table() {
        let cell = |i: u64, text: &str, x: f64, y: f64| {
            json!({"element_index": i, "parent_index": 1, "role": "table cell", "label": text,
                   "element_token": format!("c{i}"), "frame": {"x": x, "y": y, "w": 50, "h": 20}})
        };
        let state = json!({"elements": [
            frame_el(0, "Main"),
            {"element_index": 1, "parent_index": 0, "role": "scroll pane"},
            {"element_index": 2, "parent_index": 1, "role": "table column header", "label": "ID",
             "frame": {"x": 0, "y": 0, "w": 50, "h": 20}},
            {"element_index": 3, "parent_index": 1, "role": "table column header", "label": "State",
             "frame": {"x": 50, "y": 0, "w": 50, "h": 20}},
            cell(4, "101", 0.0, 20.0), cell(5, "Failed", 50.0, 20.0),
            cell(6, "102", 0.0, 40.0), cell(7, "Passed", 50.0, 40.0),
        ], "elements_complete": true});
        let fake = Fake::default()
            .always("list_windows", windows())
            .always("get_window_state", state);
        let receipts = Receipts::default();
        let args = json!({
            "target": win_locator(json!([{"kind": "find", "role": "table"}])), "key": "ID",
        });
        let rows = run(&fake, &receipts, "chat", "rows", args).await.unwrap();
        assert_eq!(
            rows,
            json!([{"ID": "101", "State": "Failed"}, {"ID": "102", "State": "Passed"}])
        );
    }

    #[test]
    fn a_header_row_is_not_a_data_row() {
        let state = json!({"elements": [
            {"element_index": 0, "role": "table", "label": "Runs"},
            {"element_index": 1, "parent_index": 0, "role": "table row", "label": "\u{fffc}\u{fffc}"},
            {"element_index": 2, "parent_index": 1, "role": "column header", "label": "ID"},
            {"element_index": 3, "parent_index": 1, "role": "column header", "label": "State"},
            {"element_index": 4, "parent_index": 0, "role": "table row"},
            {"element_index": 5, "parent_index": 4, "role": "table cell", "label": "101"},
            {"element_index": 6, "parent_index": 4, "role": "table cell", "label": "Failed"},
        ]});
        let tree = build_tree(Win::default(), state);
        let model = table_model(&tree, 0);
        assert_eq!(model.headers, ["ID", "State"]);
        assert_eq!(model.rows.len(), 1);
        assert_eq!(model.rows[0].texts, ["101", "Failed"]);
    }

    #[tokio::test(start_paused = true)]
    async fn menu_opens_the_menu_button_of_a_window_without_a_menu_bar() {
        let frame = frame_el(0, "Main");
        let button = json!({
            "element_index": 1, "parent_index": 0, "role": "toggle button", "label": "Main Menu",
            "element_token": "menu", "frame": shown(700.0, 5.0),
        });
        let item = json!({
            "element_index": 2, "parent_index": 0, "role": "push button",
            "label": "Save As\u{2026}", "element_token": "save", "frame": shown(600.0, 60.0),
        });
        let refused = json!({"action": {"effect": "refused",
            "error": {"code": "menu_path_unavailable", "hint": "segment 0 was not found"}}});
        // The page already shows a "Save As..." button; the popover adds its own item.
        let page_button = json!({
            "element_index": 3, "parent_index": 0, "role": "push button",
            "label": "Save As...", "element_token": "page", "frame": shown(100.0, 400.0),
        });
        let closed = json!({"elements": [frame.clone(), button.clone(), page_button.clone()]});
        let fake = Fake::default()
            .always("list_windows", windows())
            .on("get_window_state", Ok(closed.clone()))
            .on("get_window_state", Ok(closed.clone()))
            .always(
                "get_window_state",
                json!({"elements": [frame.clone(), button.clone(), page_button.clone(), item]}),
            )
            .always("invoke_menu", refused.clone())
            .always("click", json!({"action": {"effect": "confirmed"}}));
        let receipts = Receipts::default();
        let args = json!({"target": win_locator(json!([])), "path": ["Save As..."], "timeout": 1});
        let result = run(&fake, &receipts, "chat", "menu", args.clone())
            .await
            .unwrap();
        let pressed: Vec<Value> = fake
            .calls("click")
            .iter()
            .map(|c| c["element_token"].clone())
            .collect();
        assert_eq!(pressed, [json!("menu"), json!("save")]);
        assert!(
            result["warning"]
                .as_str()
                .is_some_and(|w| w.contains("no menu bar")),
            "{result}"
        );

        // When the menu shows no new item, the control that was already there is not pressed,
        // even after it moved or its window's frame was renamed.
        let mut moved = page_button.clone();
        moved["frame"] = shown(100.0, 420.0);
        let opened = json!({"elements": [frame.clone(), button.clone(), moved]});
        let renamed =
            json!({"elements": [frame_el(0, "Main *"), button.clone(), page_button.clone()]});
        let mut shifted = page_button.clone();
        shifted["frame"] = shown(100.0, 420.0);
        let renamed_and_moved =
            json!({"elements": [frame_el(0, "Main *"), button.clone(), shifted]});
        for after in [closed.clone(), opened, renamed, renamed_and_moved] {
            let fake = Fake::default()
                .always("list_windows", windows())
                .on("get_window_state", Ok(closed.clone()))
                .on("get_window_state", Ok(closed.clone()))
                .always("get_window_state", after)
                .always("invoke_menu", refused.clone())
                .always("click", json!({"action": {"effect": "confirmed"}}));
            let error = run(&fake, &receipts, "chat", "menu", args.clone())
                .await
                .unwrap_err();
            assert!(error.starts_with("LookupError: "), "{error}");
            let pressed: Vec<Value> = fake
                .calls("click")
                .iter()
                .map(|c| c["element_token"].clone())
                .collect();
            assert_eq!(pressed, [json!("menu")]);
        }

        // A window with a menu bar keeps the menu-bar refusal and presses nothing.
        let menubar = json!({"element_index": 3, "parent_index": 0, "role": "menu bar"});
        let fake = Fake::default()
            .always("list_windows", windows())
            .always(
                "get_window_state",
                json!({"elements": [frame, button, menubar]}),
            )
            .always("invoke_menu", refused)
            .always("click", json!({"action": {"effect": "confirmed"}}));
        let error = run(&fake, &receipts, "chat", "menu", args)
            .await
            .unwrap_err();
        assert!(error.contains("menu_path_unavailable"), "{error}");
        assert!(fake.calls("click").is_empty());
        assert_eq!(receipts.last("chat").unwrap()["effect"], "not_dispatched");
    }

    /// A driver whose every window read renews the element tokens and retires the earlier ones,
    /// as Cua's snapshot store does: a click with a token of an older read is refused. Each click
    /// opens the next level of a "File" > "Export" > "PDF" header-bar menu.
    #[derive(Default)]
    struct Retiring {
        reads: Mutex<u64>,
        opened: Mutex<usize>,
        pressed: Mutex<Vec<String>>,
        input: Mutex<bool>,
    }

    #[async_trait]
    impl Driver for Retiring {
        async fn raw(&self, op: &str, args: Value) -> Result<Value, String> {
            match op {
                "list_windows" => Ok(windows()),
                "invoke_menu" => Ok(json!({"action": {"effect": "refused",
                    "error": {"code": "menu_path_unavailable", "hint": "no menu bar"}}})),
                "get_window_state" => {
                    let mut reads = self.reads.lock().unwrap();
                    *reads += 1;
                    let opened = *self.opened.lock().unwrap();
                    let mut elements = vec![frame_el(0, "Main")];
                    // (handle, role, label, clicks before it shows); the page has its own "PDF".
                    for (k, (id, role, label, level)) in [
                        ("pdf-page", "push button", "PDF", 0),
                        ("file", "push button", "File", 0),
                        ("export", "menu item", "Export", 1),
                        ("pdf-item", "menu item", "PDF", 2),
                    ]
                    .into_iter()
                    .enumerate()
                    .filter(|(_, (.., level))| *level <= opened)
                    {
                        elements.push(json!({
                            "element_index": k + 1, "parent_index": 0, "role": role,
                            "label": label, "element_token": format!("{id}@{reads}"),
                            "frame": shown(10.0 + 100.0 * k as f64, 10.0),
                        }));
                    }
                    Ok(json!({"elements": elements}))
                }
                "click" => {
                    let token = args["element_token"].as_str().unwrap_or_default();
                    let (id, read) = token.split_once('@').unwrap_or_default();
                    if read != self.reads.lock().unwrap().to_string() {
                        return Ok(json!({"action": {"effect": "refused", "error": {
                            "code": "element_token_stale", "hint": "a later read replaced it"}}}));
                    }
                    self.pressed.lock().unwrap().push(id.to_string());
                    *self.opened.lock().unwrap() += 1;
                    Ok(json!({"action": {"effect": "confirmed"}}))
                }
                other => Err(format!("unsupported_op: {other}")),
            }
        }

        async fn hold_input(&self) -> Result<(), String> {
            *self.input.lock().unwrap() = true;
            Ok(())
        }

        fn release_input(&self) -> bool {
            std::mem::take(&mut *self.input.lock().unwrap())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_popover_submenu_is_pressed_with_the_handle_of_the_read_that_found_it() {
        let driver = Retiring::default();
        let receipts = Receipts::default();
        let args = json!({
            "target": win_locator(json!([])), "path": ["File", "Export", "PDF"], "timeout": 1,
        });
        run(&driver, &receipts, "chat", "menu", args).await.unwrap();
        assert_eq!(
            *driver.pressed.lock().unwrap(),
            ["file", "export", "pdf-item"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_field_without_a_write_route_is_retyped() {
        let primary = if cfg!(target_os = "macos") {
            "cmd"
        } else {
            "ctrl"
        };
        let refused = json!({"action": {"effect": "refused", "error": {
            "code": "set_value_unavailable",
            "hint": "no_value_route: cached element exposes neither EditableText nor Value",
        }}});
        let confirmed = json!({"action": {"effect": "confirmed"}});
        let before = form_field("entry", "Name", "Bob", "old");
        let after = json!({"elements": [form_field("entry", "Name", "Ada", "new")]});
        let (fake, args) = form_write("field", before.clone(), after);
        let fake = fake
            .always("set_value", refused.clone())
            .always("press_key", confirmed.clone())
            .always("type_text", confirmed.clone());
        let receipts = Receipts::default();
        let result = run(&fake, &receipts, "chat", "set", args.clone())
            .await
            .unwrap();
        assert_eq!(result["effect"], "confirmed");
        let keys = fake.calls("press_key");
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0]["key"], "a");
        assert_eq!(keys[0]["modifiers"], json!([primary]));
        assert_eq!(keys[0]["element_token"], "old");
        assert_eq!(keys[0]["delivery_mode"], "foreground");
        let typed = fake.calls("type_text");
        assert_eq!(typed.len(), 1);
        assert_eq!(typed[0]["text"], "Ada");
        assert_eq!(typed[0]["element_token"], "old");
        assert_eq!(typed[0]["delivery_mode"], "foreground");

        let cleared = json!({"elements": [form_field("entry", "Name", "", "new")]});
        let (fake, mut clear) = form_write("field", before.clone(), cleared);
        clear.as_object_mut().unwrap().remove("value");
        let fake = fake
            .always("set_value", refused.clone())
            .always("press_key", confirmed.clone());
        run(&fake, &receipts, "chat", "clear", clear).await.unwrap();
        let keys: Vec<Value> = fake
            .calls("press_key")
            .iter()
            .map(|k| k["key"].clone())
            .collect();
        assert_eq!(keys, [json!("a"), json!("backspace")]);

        let (fake, mut background) = form_write("field", before, json!({"elements": []}));
        background["delivery"] = json!("background");
        let fake = fake
            .always("set_value", refused.clone())
            .always("press_key", confirmed.clone());
        let error = run(&fake, &receipts, "chat", "set", background)
            .await
            .unwrap_err();
        assert!(error.contains("set_value_unavailable"), "{error}");
        assert!(fake.calls("press_key").is_empty());
        assert_eq!(receipts.last("chat").unwrap()["effect"], "not_dispatched");

        // Select-all and typing are for text fields: a slider or a grid cell keeps the refusal.
        for role in ["slider", "table cell"] {
            let cell = form_field(role, "Name", "1", "old");
            let (fake, mut args) = form_write(
                if role == "slider" { "slider" } else { "cell" },
                cell,
                json!({"elements": []}),
            );
            args["value"] = json!("2");
            let fake = fake
                .always("set_value", refused.clone())
                .always("press_key", confirmed.clone())
                .always("type_text", confirmed.clone());
            let error = run(&fake, &receipts, "chat", "set", args)
                .await
                .unwrap_err();
            assert!(error.contains("set_value_unavailable"), "{role}: {error}");
            assert!(fake.calls("press_key").is_empty(), "{role}");
            assert!(fake.calls("type_text").is_empty(), "{role}");
        }
    }

    #[tokio::test]
    async fn a_middle_click_at_a_point_takes_the_real_pointer() {
        let point = json!({"scope": {"kind": "point", "x": 50, "y": 40, "frame": {
            "space": "window", "capture_id": "cap1", "scale": 1.0, "offset": {"x": 0, "y": 0},
            "window": {"pid": 42, "id": 7,
                       "bounds": {"x": 0, "y": 0, "width": 800, "height": 600}},
        }}, "path": []});
        let fake = Fake::default()
            .always("list_windows", windows())
            .always("click", json!({"action": {"effect": "confirmed"}}));
        let receipts = Receipts::default();
        let click = |button: &str, delivery: &str| json!({"target": point.clone(), "button": button, "delivery": delivery});
        let error = run(
            &fake,
            &receipts,
            "chat",
            "click",
            click("middle", "background"),
        )
        .await
        .unwrap_err();
        assert!(error.starts_with("ValueError: "), "{error}");
        assert!(fake.calls("click").is_empty());
        for (button, delivery) in [("middle", "auto"), ("right", "background")] {
            run(&fake, &receipts, "chat", "click", click(button, delivery))
                .await
                .unwrap();
        }
        let sent: Vec<(Value, Value)> = fake
            .calls("click")
            .iter()
            .map(|c| (c["button"].clone(), c["delivery_mode"].clone()))
            .collect();
        assert_eq!(
            sent,
            [
                (json!("middle"), json!("foreground")),
                (json!("right"), json!("background"))
            ]
        );
    }

    #[tokio::test]
    async fn a_spent_capture_is_clicked_at_its_screen_point_only_if_nothing_moved_or_covers_it() {
        let point = json!({"scope": {"kind": "point", "x": 50, "y": 40, "frame": {
            "space": "window", "capture_id": "cap1", "scale": 2.0, "offset": {"x": 10, "y": 0},
            "window": {"pid": 42, "id": 7,
                       "bounds": {"x": 100, "y": 200, "width": 800, "height": 600}},
        }}, "path": []});
        let spent = json!({"action": {"effect": "refused",
            "error": {"code": "capture_not_found", "hint": "capture id is unknown"}}});
        let mut placed = windows();
        placed["windows"][0]["bounds"] = json!({"x": 100, "y": 200, "width": 800, "height": 600});
        let fake = Fake::default()
            .always("list_windows", placed.clone())
            .on("click", Ok(spent.clone()))
            .always("click", json!({"action": {"effect": "confirmed"}}));
        let receipts = Receipts::default();
        let result = run(&fake, &receipts, "chat", "click", json!({"target": point}))
            .await
            .unwrap();
        let clicks = fake.calls("click");
        assert_eq!(clicks.len(), 2);
        assert_eq!(clicks[0]["capture_id"], "cap1");
        assert_eq!(clicks[1]["target"]["kind"], "desktop");
        assert_eq!(clicks[1]["x"].as_f64(), Some(220.0));
        assert_eq!(clicks[1]["y"].as_f64(), Some(280.0));
        assert_eq!(clicks[1]["delivery_mode"], "foreground");
        assert!(clicks[1].get("capture_id").is_none());
        assert!(
            result["warning"]
                .as_str()
                .is_some_and(|w| w.contains("admits one click")),
            "{result}"
        );

        let mut moved = placed.clone();
        moved["windows"][0]["bounds"]["x"] = json!(150);
        let mut covered = placed.clone();
        covered["windows"].as_array_mut().unwrap().push(json!({
            "window_id": 9, "pid": 50, "app_name": "Other", "title": "Cover",
            "bounds": {"x": 200, "y": 250, "width": 100, "height": 100},
            "is_on_screen": true, "z_index": 2,
        }));
        let mut minimized = placed.clone();
        minimized["windows"][0]["minimized"] = json!(true);
        let mut hidden = placed.clone();
        hidden["windows"][0]["is_on_screen"] = json!(false);
        for (windows_now, class) in [
            (moved, "LookupError: "),
            (covered, "RuntimeError: "),
            (minimized, "LookupError: "),
            (hidden, "LookupError: "),
        ] {
            let fake = Fake::default()
                .always("list_windows", windows_now)
                .on("click", Ok(spent.clone()))
                .always("click", json!({"action": {"effect": "confirmed"}}));
            let error = run(&fake, &receipts, "chat", "click", json!({"target": point}))
                .await
                .unwrap_err();
            assert!(error.starts_with(class), "{error}");
            assert_eq!(fake.calls("click").len(), 1);
            assert_eq!(receipts.last("chat").unwrap()["effect"], "not_dispatched");
        }

        // A background request never turns into a real pointer click.
        let fake = Fake::default()
            .always("list_windows", placed)
            .on("click", Ok(spent))
            .always("click", json!({"action": {"effect": "confirmed"}}));
        let background = json!({"target": point, "delivery": "background"});
        let error = run(&fake, &receipts, "chat", "click", background)
            .await
            .unwrap_err();
        assert!(error.contains("capture"), "{error}");
        let clicks = fake.calls("click");
        assert_eq!(clicks.len(), 1);
        assert_eq!(clicks[0]["delivery_mode"], "background");
        assert_eq!(receipts.last("chat").unwrap()["effect"], "not_dispatched");
    }

    #[test]
    fn errors_speak_the_python_api() {
        let error = map_raw_error("press_key", "Unknown key: nope");
        assert!(
            error.starts_with("ValueError: press: Unknown key"),
            "{error}"
        );
        assert_eq!(failure_state("Unknown key: nope"), "not_dispatched");
        let error = map_raw_error(
            "click",
            "refused: retry with delivery_mode:\"foreground\"; Cua Driver will activate it",
        );
        assert!(
            error.contains("delivery=\"foreground\"") && error.contains("the desktop driver"),
            "{error}"
        );
        assert!(!error.contains("delivery_mode"), "{error}");
        assert_eq!(
            failure_state("set_value_unavailable: no route"),
            "not_dispatched"
        );
        assert_eq!(
            failure_state("menu_path_unavailable: segment 0"),
            "not_dispatched"
        );
    }
}
