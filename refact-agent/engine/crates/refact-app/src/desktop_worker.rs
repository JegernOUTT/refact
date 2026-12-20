//! The `--desktop-worker` role: the running Refact image (`refact` or `refact-lsp`) re-launched
//! by the engine's desktop controller (`refact_lsp::desktop`) to host one linked Cua Driver
//! runtime for a user-started Computer Use session.
//!
//! Protocol over the private stdin/stdout pipes, one JSON object per line:
//! - The first line out is `{"event":"ready","protocol":1}`, or
//!   `{"event":"unavailable","reason":..}` after which the worker exits 0.
//! - A request is `{"id":string,"op":string,"args":object}`. `op` is the exact Cua registry name
//!   of an allowlisted tool ([`READ_OPS`], [`ACT_OPS`]), one of the worker's own desktop
//!   operations ([`NATIVE_OPS`]) or a worker operation ([`WORKER_OPS`]).
//! - A reply is `{"id","ok":true,"data":..,"images":[{"m_type","m_content"}]}` or
//!   `{"id","ok":false,"error":..,"code":..}`. Every Cua tool result, a Cua refusal included, is
//!   `ok:true` and keeps `structured`, `action`, `text`, `is_error`, `error_code` and `degraded`
//!   in `data`; `ok:false` means no Cua result exists.
//! - The worker's own operations hold physical keys across requests and change window states on
//!   a Linux X11 session (`desktop_worker/x11.rs`); everywhere else they are `unsupported_op`.
//!   Their results use the same `data` fields, with `action.effect` `confirmed` (a read-back
//!   after sending shows the requested state), `delivered` (sent, not observed) or `unchanged`
//!   (nothing sent). Their failures are `ok:false` with a code.
//! - Reads run concurrently; acts, the worker's own operations included, run one at a time in
//!   arrival order. Stdin EOF ends the session: queued acts are answered `not_dispatched`,
//!   running reads `cancelled`, a running act may finish within a grace period, the keys and
//!   mouse buttons the agent still holds are released, most recent press first, then the
//!   runtime shuts down and the process exits 0.
//!
//! The runtime is configured once in Cua's `standard` permission mode and every call goes through
//! its process-lifetime compatibility context: no capability manifest, TTL or per-window grant.
//! Cua's own rules still apply and come back as Cua refusals. Stdout carries only the protocol;
//! diagnostics go to stderr.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::io::{self, BufRead, Write};
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures::FutureExt;
use serde_json::{json, Map, Value};
use tokio::sync::mpsc;

/// Held keys and window states on a Linux X11 session.
#[cfg(all(feature = "desktop", target_os = "linux", target_env = "gnu"))]
mod x11;

/// This role's switch: the controller launches `<running image> --desktop-worker`.
pub const DESKTOP_WORKER_ARG: &str = "--desktop-worker";
pub const PROTOCOL_VERSION: u32 = 1;
/// Longest accepted request line, newline excluded.
pub const MAX_REQUEST_BYTES: usize = 16 * 1024 * 1024;
pub const UNAVAILABLE_IN_BUILD: &str = "desktop control is not included in this build of Refact";

/// Cua tools that only observe. They run concurrently with each other and with an act.
pub const READ_OPS: &[&str] = &[
    "list_apps",
    "list_windows",
    "get_window_state",
    "get_desktop_state",
    "get_screen_size",
    "get_cursor_position",
    "get_accessibility_tree",
    "zoom",
    "verify_state",
    "check_permissions",
    "health_report",
    "clipboard_read",
];

/// Cua tools that deliver input or change desktop state. They run one at a time, in arrival order.
pub const ACT_OPS: &[&str] = &[
    "click",
    "double_click",
    "right_click",
    "drag",
    "scroll",
    "move_cursor",
    "mouse_button_down",
    "mouse_button_up",
    "mouse_drag",
    "type_text",
    "press_key",
    "hotkey",
    "set_value",
    "invoke_menu",
    "set_window_frame",
    "bring_to_front",
    "launch_app",
    "kill_app",
    "clipboard_write",
];

/// Operations answered by the worker itself.
pub const WORKER_OPS: &[&str] = &["describe", "ping", "cancel", "request_permissions"];

/// Desktop operations the worker performs itself rather than through Cua: physical keys held
/// across requests (`keyboard_down`/`keyboard_up` with `{key}`) and window states
/// (`minimize`/`maximize`/`restore` with `{pid, window_id}`). They are acts and run only on a
/// Linux X11 session; elsewhere they are refused as `unsupported_op` before anything is sent.
pub const NATIVE_OPS: &[&str] = &[
    "keyboard_down",
    "keyboard_up",
    "minimize",
    "maximize",
    "restore",
];

/// Why [`NATIVE_OPS`] are refused outside a Linux X11 session.
pub const NATIVE_NEEDS_X11: &str =
    "held keys and window states are only available on a Linux X11 desktop session";

/// Named keys of `keyboard_down`/`keyboard_up`, besides `f1`..`f24` and any single character.
pub const KEY_NAMES: &[&str] = &[
    "shift",
    "ctrl",
    "alt",
    "super",
    "capslock",
    "numlock",
    "return",
    "tab",
    "escape",
    "space",
    "backspace",
    "delete",
    "insert",
    "home",
    "end",
    "pageup",
    "pagedown",
    "up",
    "down",
    "left",
    "right",
    "plus",
    "minus",
    "equal",
    "asterisk",
    "slash",
    "backslash",
    "period",
    "comma",
    "semicolon",
    "colon",
    "underscore",
    "parenleft",
    "parenright",
];

const WRITER_FLUSH_TIMEOUT: Duration = Duration::from_secs(1);
const RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(500);

/// Stable `code` values of `ok:false` replies.
pub mod code {
    pub const INVALID_REQUEST: &str = "invalid_request";
    pub const DUPLICATE_ID: &str = "duplicate_id";
    pub const UNSUPPORTED_OP: &str = "unsupported_op";
    pub const INVALID_ARGUMENTS: &str = "invalid_arguments";
    pub const NOT_DISPATCHED: &str = "not_dispatched";
    pub const CANCELLED: &str = "cancelled";
    pub const SHUTDOWN: &str = "shutdown";
    pub const PROTOCOL: &str = "protocol";
    pub const DRIVER_ERROR: &str = "driver_error";
    /// The window a native operation names is gone, unmanaged or owned by another process.
    pub const STALE_TARGET: &str = "stale_target";
}

/// Runs the worker and exits when this process was started as `--desktop-worker`, otherwise
/// returns. Both binaries call it before installing runtimes, so the role never starts an
/// engine. It is compiled into every build: a build without Cua answers `unavailable`.
pub fn run_if_requested() {
    match worker_invocation(std::env::args_os()) {
        None => {}
        Some(true) => std::process::exit(run_worker_process()),
        Some(false) => {
            eprintln!("{DESKTOP_WORKER_ARG} takes no other arguments");
            std::process::exit(2);
        }
    }
}

/// `None` when the command line is not this role, otherwise whether it is exactly
/// `<image> --desktop-worker`.
pub fn worker_invocation(args: impl IntoIterator<Item = OsString>) -> Option<bool> {
    let mut args = args.into_iter().skip(1);
    if args.next().as_deref() != Some(OsStr::new(DESKTOP_WORKER_ARG)) {
        return None;
    }
    Some(args.next().is_none())
}

pub fn ready_line() -> String {
    json!({"event": "ready", "protocol": PROTOCOL_VERSION}).to_string()
}

pub fn unavailable_line(reason: &str) -> String {
    json!({"event": "unavailable", "reason": reason}).to_string()
}

fn run_worker_process() -> i32 {
    let (input, output) = match private_stdio() {
        Ok(stdio) => stdio,
        Err(error) => {
            eprintln!("desktop worker: cannot take the protocol pipes: {error}");
            return 1;
        }
    };
    init_tracing();
    let (outbox, writer) = match spawn_writer(output) {
        Ok(pair) => pair,
        Err(error) => {
            eprintln!("desktop worker: cannot start the reply writer: {error}");
            return 1;
        }
    };
    let warnings = match prepare_process() {
        Ok(warnings) => warnings,
        Err(reason) => {
            tracing::warn!("desktop worker unavailable: {reason}");
            outbox.send_line(unavailable_line(&reason));
            writer.finish(&outbox);
            return 0;
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(3)
        .thread_name("desktop-worker")
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let reason = format!("cannot start the worker runtime: {error}");
            outbox.send_line(unavailable_line(&reason));
            writer.finish(&outbox);
            return 0;
        }
    };
    let status = runtime.block_on(async {
        let backend = match create_backend(warnings).await {
            Ok(backend) => backend,
            Err(reason) => {
                tracing::warn!("desktop worker unavailable: {reason}");
                outbox.send_line(unavailable_line(&reason));
                return 0;
            }
        };
        let incoming = match spawn_reader(input) {
            Ok(incoming) => incoming,
            Err(error) => {
                tracing::error!("desktop worker: cannot start the request reader: {error}");
                backend.shutdown().await;
                return 1;
            }
        };
        outbox.send_line(ready_line());
        serve(incoming, outbox.clone(), backend, Grace::default()).await;
        0
    });
    runtime.shutdown_timeout(RUNTIME_SHUTDOWN_TIMEOUT);
    writer.finish(&outbox);
    status
}

fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_env("REFACT_DESKTOP_WORKER_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(io::stderr)
        .with_ansi(false)
        .try_init();
}

/// Moves the protocol onto private close-on-exec descriptors before anything else runs, then
/// points descriptor 0 at `/dev/null` and descriptor 1 at stderr. Applications started through
/// `launch_app` or helpers such as `xdg-open` can then neither consume requests nor write into
/// the reply stream, and stray prints from native libraries land in the diagnostics.
#[cfg(unix)]
fn private_stdio() -> io::Result<(Box<dyn io::Read + Send>, Box<dyn io::Write + Send>)> {
    use std::os::unix::io::FromRawFd;

    // SAFETY: descriptor-table operations on descriptors this process owns. The process is still
    // single-threaded, and each new descriptor gets exactly one owning `File`.
    unsafe {
        let input = libc::fcntl(libc::STDIN_FILENO, libc::F_DUPFD_CLOEXEC, 3);
        if input < 0 {
            return Err(io::Error::last_os_error());
        }
        let input = std::fs::File::from_raw_fd(input);
        let output = libc::fcntl(libc::STDOUT_FILENO, libc::F_DUPFD_CLOEXEC, 3);
        if output < 0 {
            return Err(io::Error::last_os_error());
        }
        let output = std::fs::File::from_raw_fd(output);
        let null = libc::open(
            b"/dev/null\0".as_ptr().cast::<libc::c_char>(),
            libc::O_RDWR | libc::O_CLOEXEC,
        );
        if null < 0 {
            return Err(io::Error::last_os_error());
        }
        let redirected = libc::dup2(null, libc::STDIN_FILENO) >= 0
            && (libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO) >= 0
                || libc::dup2(null, libc::STDOUT_FILENO) >= 0);
        let error = io::Error::last_os_error();
        if null > libc::STDERR_FILENO {
            libc::close(null);
        }
        if !redirected {
            return Err(error);
        }
        Ok((Box::new(input), Box::new(output)))
    }
}

#[cfg(not(unix))]
fn private_stdio() -> io::Result<(Box<dyn io::Read + Send>, Box<dyn io::Write + Send>)> {
    Ok((Box::new(io::stdin()), Box::new(io::stdout())))
}

/// Cua's Linux setup without its environment writes on worker threads: discovery runs here, while
/// the process is single-threaded, then the X11/XKB libraries load and the accessibility listener
/// starts.
#[cfg(all(feature = "desktop", target_os = "linux", target_env = "gnu"))]
fn prepare_process() -> Result<Vec<String>, String> {
    // A nested compositor would rewrite DISPLAY and WAYLAND_DISPLAY from a runtime thread.
    std::env::remove_var("CUA_WAYLAND_NEST");
    platform_linux::xauth::ensure_xauthority_discovered();
    let _ = platform_linux::session_bus::ensure_session_bus_discovered();
    if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
        return Err(format!(
            "no desktop session is reachable{}",
            platform_linux::no_display_hint()
        ));
    }
    platform_linux::preflight()
        .map_err(|error| format!("the desktop libraries could not be loaded: {error:#}"))?;
    // Input devices left by a killed worker go back to Cua's pool, as at daemon startup.
    platform_linux::recover_orphaned_mpx_devices();
    let mut warnings = Vec::new();
    if std::env::var_os("NO_AT_BRIDGE").as_deref() == Some(OsStr::new("1")) {
        warnings.push("NO_AT_BRIDGE=1 disables accessibility trees in this session".to_owned());
    } else {
        platform_linux::a11y::ensure_chromium_accessibility_enabled();
        if let Err(error) = platform_linux::atspi::ensure_listener_active() {
            warnings.push(format!(
                "the AT-SPI accessibility listener is not ready: {error:#}"
            ));
        }
    }
    for warning in &warnings {
        tracing::warn!("{warning}");
    }
    Ok(warnings)
}

#[cfg(all(
    feature = "desktop-native-preview",
    any(
        target_os = "macos",
        all(target_os = "windows", target_pointer_width = "64")
    )
))]
fn prepare_process() -> Result<Vec<String>, String> {
    Ok(Vec::new())
}

#[cfg(not(any(
    all(feature = "desktop", target_os = "linux", target_env = "gnu"),
    all(
        feature = "desktop-native-preview",
        any(
            target_os = "macos",
            all(target_os = "windows", target_pointer_width = "64")
        )
    )
)))]
fn prepare_process() -> Result<Vec<String>, String> {
    Err(UNAVAILABLE_IN_BUILD.to_owned())
}

#[cfg(any(
    all(feature = "desktop", target_os = "linux", target_env = "gnu"),
    all(
        feature = "desktop-native-preview",
        any(
            target_os = "macos",
            all(target_os = "windows", target_pointer_width = "64")
        )
    )
))]
async fn create_backend(warnings: Vec<String>) -> Result<Arc<dyn DesktopBackend>, String> {
    let backend: Arc<dyn DesktopBackend> = Arc::new(cua::create(warnings).await?);
    Ok(backend)
}

#[cfg(not(any(
    all(feature = "desktop", target_os = "linux", target_env = "gnu"),
    all(
        feature = "desktop-native-preview",
        any(
            target_os = "macos",
            all(target_os = "windows", target_pointer_width = "64")
        )
    )
)))]
async fn create_backend(_warnings: Vec<String>) -> Result<Arc<dyn DesktopBackend>, String> {
    Err(UNAVAILABLE_IN_BUILD.to_owned())
}

/// A boxed `Send` future, the return type of [`DesktopBackend`] operations.
pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// What a finished operation sends back: reply data and images, or a failure.
pub type Outcome = Result<(Value, Vec<Image>), Failure>;

/// The desktop behind the worker: the linked Cua runtime in production, a fake in tests.
pub trait DesktopBackend: Send + Sync + 'static {
    /// Whether the allowlisted Cua tool `op` is registered in this runtime.
    fn supports(&self, op: &str) -> bool;
    /// Runs one Cua tool by its registry name with JSON object arguments.
    fn call(&self, op: &str, args: Value) -> BoxFuture<Result<RawToolResult, Failure>>;
    /// Runtime facts merged into the `describe` reply.
    fn describe(&self) -> BoxFuture<Value>;
    /// Asks the operating system for the permissions desktop control needs, where it can ask.
    fn request_permissions(&self) -> BoxFuture<Result<Value, Failure>>;
    /// Stops accepting operations and waits for running ones.
    fn shutdown(&self) -> BoxFuture<()>;
    /// Why the worker's own operation `op` ([`NATIVE_OPS`]) cannot run in this session, or
    /// `None` when it can.
    fn native_unavailable(&self, op: &str) -> Option<String>;
    /// Runs one of the worker's own operations. Each call sends its input at most once.
    fn native(&self, call: NativeCall) -> BoxFuture<Result<NativeReceipt, Failure>>;
}

/// The parts of a Cua `ToolResult` the worker forwards.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RawToolResult {
    pub text: String,
    pub images: Vec<RawImage>,
    pub structured_json: Option<String>,
    pub is_error: bool,
    pub error_code: Option<String>,
    pub action: Option<Value>,
    pub degraded: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawImage {
    pub mime_type: String,
    pub data_base64: String,
}

/// An image reply part, in the engine's multimodal element field names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    pub m_type: String,
    pub m_content: String,
}

/// An `ok:false` reply body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub code: &'static str,
    pub message: String,
}

impl Failure {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// A window state change of [`NATIVE_OPS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowChange {
    Minimize,
    Maximize,
    Restore,
}

impl WindowChange {
    pub fn op(self) -> &'static str {
        match self {
            Self::Minimize => "minimize",
            Self::Maximize => "maximize",
            Self::Restore => "restore",
        }
    }
}

/// A validated call of one of [`NATIVE_OPS`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeCall {
    /// Press `key`, a [`canonical_key`] name, and keep it down.
    KeyDown { key: String },
    /// Release `key`. `code` is the platform key code this worker pressed for it, so the release
    /// matches the press even after a keyboard layout change; `None` resolves `key` afresh.
    KeyUp { key: String, code: Option<u32> },
    /// Move a top-level window that `pid` owns into another state.
    Window {
        change: WindowChange,
        pid: u32,
        window_id: u32,
    },
}

impl NativeCall {
    pub fn op(&self) -> &'static str {
        match self {
            Self::KeyDown {
                ..
            } => "keyboard_down",
            Self::KeyUp {
                ..
            } => "keyboard_up",
            Self::Window {
                change, ..
            } => change.op(),
        }
    }
}

/// What a native operation achieved. `Confirmed` always carries the read-back it rests on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeEffect {
    /// A read-back after sending shows the requested state; the text says what was read.
    Confirmed(String),
    /// Sent; the requested state was not observed.
    Delivered,
    /// Nothing was sent: the requested state already held.
    Unchanged,
}

impl NativeEffect {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Confirmed(_) => "confirmed",
            Self::Delivered => "delivered",
            Self::Unchanged => "unchanged",
        }
    }
}

/// The typed receipt of one native operation.
#[derive(Debug, Clone, PartialEq)]
pub struct NativeReceipt {
    pub effect: NativeEffect,
    /// One line for people: what was sent and what was observed.
    pub summary: String,
    /// Facts merged into the reply's `structured` (key, keycode, held, window states, ...).
    pub facts: Map<String, Value>,
    /// After a key press: the platform key code now held, which its release must use.
    pub code: Option<u32>,
}

/// The canonical name of a `keyboard_down`/`keyboard_up` key: one character as given (`" "` is
/// `space`), or a lowercase name of [`KEY_NAMES`] or `f1`..`f24`, with the aliases the semantic
/// layer and DOM key names use folded in.
pub fn canonical_key(raw: &str) -> Result<String, Failure> {
    if raw == " " {
        return Ok("space".to_owned());
    }
    let trimmed = raw.trim();
    let mut chars = trimmed.chars();
    if let (Some(single), None) = (chars.next(), chars.next()) {
        if single.is_control() {
            return Err(Failure::new(
                code::INVALID_ARGUMENTS,
                format!("{raw:?} is a control character; name the key, such as return or tab"),
            ));
        }
        return Ok(single.to_string());
    }
    let lowered = trimmed.to_ascii_lowercase();
    let name = match lowered.as_str() {
        "enter" => "return",
        "esc" => "escape",
        "del" => "delete",
        "ins" => "insert",
        "pgup" | "page_up" => "pageup",
        "pgdn" | "page_down" => "pagedown",
        "arrowup" => "up",
        "arrowdown" => "down",
        "arrowleft" => "left",
        "arrowright" => "right",
        "control" | "ctl" => "ctrl",
        "option" | "opt" => "alt",
        "cmd" | "command" | "meta" | "win" | "windows" => "super",
        "dash" => "minus",
        "equals" => "equal",
        "star" => "asterisk",
        "dot" => "period",
        other => other,
    };
    if KEY_NAMES.contains(&name) || function_key_number(name).is_some() {
        Ok(name.to_owned())
    } else {
        Err(Failure::new(
            code::INVALID_ARGUMENTS,
            format!(
                "unknown key {raw:?}; use one character or a key name such as shift, ctrl, alt, \
                 super, return, escape, tab, up or f5"
            ),
        ))
    }
}

/// `n` of a canonical function key name `f1`..`f24`.
pub fn function_key_number(name: &str) -> Option<u8> {
    let digits = name.strip_prefix('f')?;
    let canonical = !digits.is_empty()
        && !digits.starts_with('0')
        && digits.bytes().all(|byte| byte.is_ascii_digit());
    if !canonical {
        return None;
    }
    digits
        .parse::<u8>()
        .ok()
        .filter(|number| (1..=24).contains(number))
}

/// Validates the arguments of a [`NATIVE_OPS`] request; nothing is queued or sent when this
/// fails. Fields other than `key`, `pid` and `window_id` are ignored, so a caller can never
/// choose the key code a release uses.
pub fn native_call(op: &str, args: &Value) -> Result<NativeCall, Failure> {
    let invalid = |message: String| Failure::new(code::INVALID_ARGUMENTS, message);
    match op {
        "keyboard_down" | "keyboard_up" => {
            let key = match args.get("key") {
                Some(Value::String(key)) if !key.is_empty() => canonical_key(key)?,
                _ => {
                    return Err(invalid(format!(
                        "{op} needs args.key, a key name or one character"
                    )))
                }
            };
            Ok(if op == "keyboard_down" {
                NativeCall::KeyDown {
                    key,
                }
            } else {
                NativeCall::KeyUp {
                    key,
                    code: None,
                }
            })
        }
        "minimize" | "maximize" | "restore" => {
            let change = match op {
                "minimize" => WindowChange::Minimize,
                "maximize" => WindowChange::Maximize,
                _ => WindowChange::Restore,
            };
            let id = |field: &str, max: u32| -> Result<u32, Failure> {
                args.get(field)
                    .and_then(Value::as_u64)
                    .and_then(|value| u32::try_from(value).ok())
                    .filter(|value| (1..=max).contains(value))
                    .ok_or_else(|| invalid(format!("{op} needs args.{field}, a positive integer")))
            };
            Ok(NativeCall::Window {
                change,
                pid: id("pid", i32::MAX.unsigned_abs())?,
                window_id: id("window_id", u32::MAX)?,
            })
        }
        _ => Err(Failure::new(
            code::UNSUPPORTED_OP,
            format!("`{op}` is not one of the desktop worker's own operations"),
        )),
    }
}

/// Reply data of a native operation in the fields of a Cua tool result, so the controller and the
/// semantic layer read it like any other act: `structured` holds the receipt facts, and `action`
/// the effect, route, delivery mode, summary and, when confirmed, the evidence.
pub fn native_data(op: &str, receipt: &NativeReceipt) -> Value {
    let keys = matches!(op, "keyboard_down" | "keyboard_up");
    let route = if keys { "global_input" } else { "system_api" };
    let mode = if keys && receipt.effect != NativeEffect::Unchanged {
        "foreground"
    } else {
        "not_applicable"
    };
    let mut structured = receipt.facts.clone();
    structured.insert("op".to_owned(), json!(op));
    structured.insert("effect".to_owned(), json!(receipt.effect.name()));
    let mut action = json!({
        "effect": receipt.effect.name(),
        "route": route,
        "delivery": {"mode": mode},
        "summary": receipt.summary,
    });
    if let NativeEffect::Confirmed(detail) = &receipt.effect {
        let kind = if keys {
            "value_readback"
        } else {
            "window_change"
        };
        action["evidence"] = json!([{"kind": kind, "detail": detail}]);
    }
    json!({
        "structured": structured,
        "action": action,
        "text": receipt.summary,
        "is_error": false,
        "error_code": null,
        "degraded": false,
    })
}

/// The receipt of a `keyboard_down` for a key this worker already holds: nothing is sent again.
fn already_held(key: &str, code: Option<u32>) -> NativeReceipt {
    let mut facts = Map::new();
    facts.insert("key".to_owned(), json!(key));
    facts.insert("keycode".to_owned(), json!(code));
    facts.insert("held".to_owned(), json!(true));
    NativeReceipt {
        effect: NativeEffect::Unchanged,
        summary: format!("{key} is already held in this session; nothing was sent"),
        facts,
        code: None,
    }
}

/// Whether a failed operation may still have reached the desktop.
fn may_have_sent(failure: &Failure) -> bool {
    !matches!(
        failure.code,
        code::INVALID_REQUEST
            | code::INVALID_ARGUMENTS
            | code::UNSUPPORTED_OP
            | code::NOT_DISPATCHED
            | code::STALE_TARGET
            | code::DUPLICATE_ID
    )
}

#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    Done {
        id: String,
        data: Value,
        images: Vec<Image>,
    },
    Failed {
        id: String,
        failure: Failure,
    },
}

impl Reply {
    pub fn done(id: impl Into<String>, data: Value) -> Self {
        Self::Done {
            id: id.into(),
            data,
            images: Vec::new(),
        }
    }

    pub fn failed(id: impl Into<String>, failure: Failure) -> Self {
        Self::Failed {
            id: id.into(),
            failure,
        }
    }

    pub fn from_outcome(id: impl Into<String>, outcome: Outcome) -> Self {
        match outcome {
            Ok((data, images)) => Self::Done {
                id: id.into(),
                data,
                images,
            },
            Err(failure) => Self::failed(id, failure),
        }
    }

    /// The reply as one protocol line, without the newline.
    pub fn to_line(&self) -> String {
        let value = match self {
            Self::Done {
                id,
                data,
                images,
            } => {
                let images: Vec<Value> = images
                    .iter()
                    .map(|image| json!({"m_type": image.m_type, "m_content": image.m_content}))
                    .collect();
                json!({"id": id, "ok": true, "data": data, "images": images})
            }
            Self::Failed {
                id,
                failure,
            } => {
                json!({"id": id, "ok": false, "error": failure.message, "code": failure.code})
            }
        };
        value.to_string()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    pub id: String,
    pub op: String,
    /// Always a JSON object.
    pub args: Value,
}

/// Parses one request line. A failure carries the request id when it could be read, else "".
pub fn parse_request(line: &[u8]) -> Result<Request, (String, Failure)> {
    let invalid = |id: String, message: &str| (id, Failure::new(code::INVALID_REQUEST, message));
    let value: Value = serde_json::from_slice(line).map_err(|error| {
        (
            String::new(),
            Failure::new(
                code::INVALID_REQUEST,
                format!("the request is not JSON: {error}"),
            ),
        )
    })?;
    let Value::Object(mut request) = value else {
        return Err(invalid(String::new(), "the request must be a JSON object"));
    };
    let id = match request.remove("id") {
        Some(Value::String(id)) if !id.is_empty() => id,
        _ => {
            return Err(invalid(
                String::new(),
                "the request id must be a non-empty string",
            ))
        }
    };
    let op = match request.remove("op") {
        Some(Value::String(op)) if !op.is_empty() => op,
        _ => return Err(invalid(id, "the request op must be a non-empty string")),
    };
    let args = match request.remove("args") {
        None | Some(Value::Null) => Value::Object(Map::new()),
        Some(args @ Value::Object(_)) => args,
        Some(_) => return Err(invalid(id, "the request args must be a JSON object")),
    };
    Ok(Request {
        id,
        op,
        args,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpKind {
    Read,
    Act,
    /// One of [`NATIVE_OPS`]: an act the worker performs itself.
    Native,
    Worker,
    Unsupported,
}

pub fn classify(op: &str) -> OpKind {
    if READ_OPS.contains(&op) {
        OpKind::Read
    } else if ACT_OPS.contains(&op) {
        OpKind::Act
    } else if NATIVE_OPS.contains(&op) {
        OpKind::Native
    } else if WORKER_OPS.contains(&op) {
        OpKind::Worker
    } else {
        OpKind::Unsupported
    }
}

/// Arguments as sent to Cua. `get_window_state` keeps the full typed snapshot unless the caller
/// chose a representation, which is the SDK's typed-API default for programmatic readers.
pub fn prepare_args(op: &str, mut args: Value) -> Value {
    if op == "get_window_state" {
        if let Some(object) = args.as_object_mut() {
            if !object.contains_key("tree_format") && !object.contains_key("full_output") {
                object.insert("full_output".to_owned(), Value::Bool(true));
            }
        }
    }
    args
}

/// Turns a Cua tool result into reply data and image parts.
pub fn normalize(raw: RawToolResult) -> Outcome {
    let structured = match raw.structured_json.as_deref() {
        None => Value::Null,
        Some(text) => serde_json::from_str(text).map_err(|error| {
            Failure::new(
                code::PROTOCOL,
                format!("Cua returned unreadable structured content: {error}"),
            )
        })?,
    };
    let mut images = Vec::with_capacity(raw.images.len());
    for image in raw.images {
        let mime_ok =
            image.mime_type.len() > "image/".len() && image.mime_type.starts_with("image/");
        if !mime_ok || image.data_base64.is_empty() {
            return Err(Failure::new(
                code::PROTOCOL,
                format!(
                    "Cua returned a malformed image part ({:?})",
                    image.mime_type
                ),
            ));
        }
        images.push(Image {
            m_type: image.mime_type,
            m_content: image.data_base64,
        });
    }
    let data = json!({
        "structured": structured,
        "action": raw.action,
        "text": raw.text,
        "is_error": raw.is_error,
        "error_code": raw.error_code,
        "degraded": raw.degraded,
    });
    Ok((data, images))
}

/// Allowlisted tools in a Cua `tools/list` document: the names present and their entries.
/// `None` when the document has no tool list, so nothing is known about registration.
pub fn offered_tools(list: &Value) -> (Option<HashSet<String>>, Vec<Value>) {
    let Some(entries) = list.get("tools").and_then(Value::as_array) else {
        return (None, Vec::new());
    };
    let mut names = HashSet::new();
    let mut tools = Vec::new();
    for entry in entries {
        let Some(name) = entry.get("name").and_then(Value::as_str) else {
            continue;
        };
        if matches!(classify(name), OpKind::Read | OpKind::Act) && names.insert(name.to_owned()) {
            tools.push(entry.clone());
        }
    }
    (Some(names), tools)
}

/// Allowlisted tools missing from a known registration.
pub fn missing_ops(registered: Option<&HashSet<String>>) -> Vec<&'static str> {
    let Some(names) = registered else {
        return Vec::new();
    };
    READ_OPS
        .iter()
        .chain(ACT_OPS)
        .copied()
        .filter(|op| !names.contains(*op))
        .collect()
}

/// The `describe` reply: protocol facts, which the backend cannot override, plus backend facts.
pub fn describe_payload(backend: Value) -> Value {
    let mut payload = json!({
        "protocol": PROTOCOL_VERSION,
        "available": true,
        "pid": std::process::id(),
        "platform": std::env::consts::OS,
        "ops": {"observe": READ_OPS, "act": ACT_OPS, "native": NATIVE_OPS, "worker": WORKER_OPS},
    });
    if let (Some(target), Value::Object(facts)) = (payload.as_object_mut(), backend) {
        for (key, value) in facts {
            if !target.contains_key(&key) {
                target.insert(key, value);
            }
        }
    }
    payload
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineRead {
    Eof,
    Line,
    TooLong,
}

/// Reads one `\n`-terminated line into `line`, without the newline. A line longer than `limit`
/// is consumed through its newline and reported as `TooLong`, so the stream stays in sync. A
/// final line without a newline still counts as a line.
pub fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    limit: usize,
    line: &mut Vec<u8>,
) -> io::Result<LineRead> {
    line.clear();
    let mut too_long = false;
    loop {
        let (complete, used) = {
            let available = match reader.fill_buf() {
                Ok(available) => available,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            };
            if available.is_empty() {
                return Ok(if too_long {
                    LineRead::TooLong
                } else if line.is_empty() {
                    LineRead::Eof
                } else {
                    LineRead::Line
                });
            }
            let newline = available.iter().position(|&byte| byte == b'\n');
            let chunk = &available[..newline.unwrap_or(available.len())];
            if !too_long {
                if line.len() + chunk.len() > limit {
                    too_long = true;
                    line.clear();
                } else {
                    line.extend_from_slice(chunk);
                }
            }
            match newline {
                Some(index) => (true, index + 1),
                None => (false, available.len()),
            }
        };
        reader.consume(used);
        if complete {
            return Ok(if too_long {
                LineRead::TooLong
            } else {
                LineRead::Line
            });
        }
    }
}

/// A request line from the reader thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Incoming {
    Line(Vec<u8>),
    TooLong,
}

/// Reads request lines on a dedicated thread; the channel closes at EOF or on a read error.
pub fn spawn_reader(
    input: Box<dyn io::Read + Send>,
) -> io::Result<mpsc::UnboundedReceiver<Incoming>> {
    let (lines, incoming) = mpsc::unbounded_channel();
    std::thread::Builder::new()
        .name("desktop-worker-stdin".to_owned())
        .spawn(move || {
            let mut reader = io::BufReader::with_capacity(64 * 1024, input);
            let mut line = Vec::new();
            loop {
                let message = match read_bounded_line(&mut reader, MAX_REQUEST_BYTES, &mut line) {
                    Ok(LineRead::Eof) => break,
                    Ok(LineRead::Line) => Incoming::Line(std::mem::take(&mut line)),
                    Ok(LineRead::TooLong) => Incoming::TooLong,
                    Err(error) => {
                        tracing::warn!("desktop worker: reading requests failed: {error}");
                        break;
                    }
                };
                if lines.send(message).is_err() {
                    break;
                }
            }
        })?;
    Ok(incoming)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outgoing {
    Line(String),
    Close,
}

/// Queues protocol lines for the single writer, so replies never interleave.
#[derive(Clone)]
pub struct Outbox(mpsc::UnboundedSender<Outgoing>);

impl Outbox {
    pub fn new(sender: mpsc::UnboundedSender<Outgoing>) -> Self {
        Self(sender)
    }

    pub fn send(&self, reply: Reply) {
        self.send_line(reply.to_line());
    }

    pub fn send_line(&self, line: String) {
        let _ = self.0.send(Outgoing::Line(line));
    }

    /// Lines queued before this are written; later ones are dropped.
    pub fn close(&self) {
        let _ = self.0.send(Outgoing::Close);
    }
}

struct WriterThread {
    done: std::sync::mpsc::Receiver<()>,
}

fn spawn_writer(mut output: Box<dyn io::Write + Send>) -> io::Result<(Outbox, WriterThread)> {
    let (sender, mut lines) = mpsc::unbounded_channel();
    let (done_sender, done) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("desktop-worker-stdout".to_owned())
        .spawn(move || {
            while let Some(Outgoing::Line(line)) = lines.blocking_recv() {
                let written = output
                    .write_all(line.as_bytes())
                    .and_then(|()| output.write_all(b"\n"))
                    .and_then(|()| output.flush());
                if let Err(error) = written {
                    tracing::warn!("desktop worker: the reply stream is closed: {error}");
                    break;
                }
            }
            let _ = done_sender.send(());
        })?;
    Ok((
        Outbox::new(sender),
        WriterThread {
            done,
        },
    ))
}

impl WriterThread {
    /// Writes what is queued, waiting a bounded time for a reader that stopped reading.
    fn finish(self, outbox: &Outbox) {
        outbox.close();
        let _ = self.done.recv_timeout(WRITER_FLUSH_TIMEOUT);
    }
}

/// How long stdin EOF waits for a running act (`act`), and for each release of a held key or
/// mouse button and the runtime shutdown (`shutdown`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Grace {
    pub act: Duration,
    pub shutdown: Duration,
}

impl Default for Grace {
    fn default() -> Self {
        // Inside the controller's kill grace after it closes stdin.
        Self {
            act: Duration::from_secs(3),
            shutdown: Duration::from_secs(1),
        }
    }
}

/// Serves requests until `incoming` closes (stdin EOF), then winds the session down: queued acts
/// are answered `not_dispatched`, running reads `cancelled`, a running act gets `grace.act` to
/// finish, keys and mouse buttons still held are released, most recent press first, and the
/// backend gets `grace.shutdown` to stop.
pub async fn serve(
    mut incoming: mpsc::UnboundedReceiver<Incoming>,
    outbox: Outbox,
    backend: Arc<dyn DesktopBackend>,
    grace: Grace,
) {
    let shared = Arc::new(Shared {
        backend,
        outbox,
        table: Mutex::new(Table::default()),
        held: Mutex::new(Held::default()),
    });
    let (lane, jobs) = mpsc::unbounded_channel();
    let lane_task = tokio::spawn(run_lane(Arc::clone(&shared), jobs));
    while let Some(message) = incoming.recv().await {
        match message {
            Incoming::TooLong => shared.reply(Reply::failed(
                "",
                Failure::new(
                    code::INVALID_REQUEST,
                    format!("the request line exceeds {MAX_REQUEST_BYTES} bytes"),
                ),
            )),
            Incoming::Line(line) => {
                if line.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                match parse_request(&line) {
                    Ok(request) => shared.accept(request, &lane),
                    Err((id, failure)) => shared.reply(Reply::failed(id, failure)),
                }
            }
        }
    }
    shared.close();
    drop(lane);
    if tokio::time::timeout(grace.act, lane_task).await.is_err() {
        tracing::warn!("desktop worker: an input operation was still running at shutdown");
    }
    // The session can end mid-gesture (stop, idle exit, parent death): nothing else releases a
    // key or button the agent still holds. Most recent press first, like letting go of a chord.
    let held = shared.held().drain();
    for release in held {
        if let Err(detail) = release_at_shutdown(&shared, release, grace.shutdown).await {
            tracing::warn!("desktop worker: releasing held input at shutdown failed: {detail}");
        }
    }
    if tokio::time::timeout(grace.shutdown, shared.backend.shutdown())
        .await
        .is_err()
    {
        tracing::warn!("desktop worker: the desktop runtime did not stop in time");
    }
}

/// Releases one held key or mouse button at the end of the session, within `limit`.
async fn release_at_shutdown(
    shared: &Shared,
    release: Release,
    limit: Duration,
) -> Result<(), String> {
    match release {
        Release::Button(args) => {
            let call = shared.backend.call("mouse_button_up", args);
            let work = guarded(Box::pin(async move { call.await.and_then(normalize) }));
            match tokio::time::timeout(limit, work).await {
                Ok(Ok((data, _))) if data["is_error"] == false => Ok(()),
                other => Err(format!("mouse button: {other:?}")),
            }
        }
        Release::Key {
            key,
            code,
        } => {
            let work = guarded(shared.backend.native(NativeCall::KeyUp {
                key: key.clone(),
                code,
            }));
            match tokio::time::timeout(limit, work).await {
                Ok(Ok(_)) => Ok(()),
                other => Err(format!("key {key}: {other:?}")),
            }
        }
    }
}

struct Shared {
    backend: Arc<dyn DesktopBackend>,
    outbox: Outbox,
    table: Mutex<Table>,
    held: Mutex<Held>,
}

/// Input the agent pressed and has not released. Stdin EOF releases it, most recent press first.
#[derive(Default)]
struct Held {
    presses: u64,
    /// Mouse buttons pressed through `mouse_button_down`, or whose press may have landed, by Cua
    /// cursor key: press order and the `mouse_button_up` arguments that release them.
    buttons: HashMap<String, (u64, Value)>,
    /// Keys pressed through `keyboard_down`, by canonical name: press order and the platform key
    /// code pressed, unknown when the press failed midway and may still have landed.
    keys: HashMap<String, (u64, Option<u32>)>,
}

/// One held input to release when the session ends.
#[derive(Debug, Clone, PartialEq)]
enum Release {
    Button(Value),
    Key { key: String, code: Option<u32> },
}

impl Held {
    fn next_press(&mut self) -> u64 {
        self.presses += 1;
        self.presses
    }

    fn press_button(&mut self, cursor: String, release: Value) {
        let order = self.next_press();
        self.buttons.insert(cursor, (order, release));
    }

    fn press_key(&mut self, key: String, code: Option<u32>) {
        let order = self.next_press();
        self.keys.insert(key, (order, code));
    }

    /// Everything still held, most recent press first; nothing is held afterwards.
    fn drain(&mut self) -> Vec<Release> {
        let buttons = self
            .buttons
            .drain()
            .map(|(_, (order, release))| (order, Release::Button(release)));
        let keys = self.keys.drain().map(|(key, (order, code))| {
            (
                order,
                Release::Key {
                    key,
                    code,
                },
            )
        });
        let mut held: Vec<(u64, Release)> = buttons.chain(keys).collect();
        held.sort_by(|a, b| b.0.cmp(&a.0));
        held.into_iter().map(|(_, release)| release).collect()
    }
}

/// Request bookkeeping. Whoever removes an entry sends that request's only reply.
#[derive(Default)]
struct Table {
    seen: HashSet<String>,
    entries: HashMap<String, (u64, Entry)>,
    next_seq: u64,
}

enum Entry {
    /// An act waiting in the lane.
    Queued,
    /// The act the lane is running.
    Act,
    /// A running read; the handle is set right after the task is spawned.
    Read(Option<tokio::task::AbortHandle>),
}

impl Table {
    fn insert(&mut self, id: String, entry: Entry) {
        let seq = self.next_seq;
        self.next_seq += 1;
        self.entries.insert(id, (seq, entry));
    }
}

struct LaneJob {
    id: String,
    work: Work,
}

/// What an act runs.
enum Work {
    /// A Cua tool call.
    Cua { op: String, args: Value },
    /// One of the worker's own operations.
    Native(NativeCall),
}

impl Shared {
    fn table(&self) -> MutexGuard<'_, Table> {
        self.table.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn held(&self) -> MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn reply(&self, reply: Reply) {
        self.outbox.send(reply);
    }

    fn accept(self: &Arc<Self>, request: Request, lane: &mpsc::UnboundedSender<LaneJob>) {
        if !self.table().seen.insert(request.id.clone()) {
            return self.reply(Reply::failed(
                request.id,
                Failure::new(
                    code::DUPLICATE_ID,
                    "this request id was already used in this worker",
                ),
            ));
        }
        let kind = classify(&request.op);
        match kind {
            OpKind::Unsupported => {
                let message = format!("`{}` is not a desktop worker operation", request.op);
                self.reply(Reply::failed(
                    request.id,
                    Failure::new(code::UNSUPPORTED_OP, message),
                ));
            }
            OpKind::Worker => self.worker_op(request),
            OpKind::Native => {
                if let Some(reason) = self.backend.native_unavailable(&request.op) {
                    let message = format!(
                        "`{}` is not available in this desktop session: {reason}",
                        request.op
                    );
                    return self.reply(Reply::failed(
                        request.id,
                        Failure::new(code::UNSUPPORTED_OP, message),
                    ));
                }
                match native_call(&request.op, &request.args) {
                    Ok(call) => self.enqueue(request.id, Work::Native(call), lane),
                    Err(failure) => self.reply(Reply::failed(request.id, failure)),
                }
            }
            OpKind::Read | OpKind::Act => {
                if !self.backend.supports(&request.op) {
                    let message =
                        format!("`{}` is not available in this desktop session", request.op);
                    return self.reply(Reply::failed(
                        request.id,
                        Failure::new(code::UNSUPPORTED_OP, message),
                    ));
                }
                let args = prepare_args(&request.op, request.args);
                if kind == OpKind::Act {
                    let work = Work::Cua {
                        op: request.op,
                        args,
                    };
                    self.enqueue(request.id, work, lane);
                } else {
                    let call = self.backend.call(&request.op, args);
                    self.spawn_read(
                        request.id,
                        Box::pin(async move { call.await.and_then(normalize) }),
                    );
                }
            }
        }
    }

    fn worker_op(self: &Arc<Self>, request: Request) {
        match request.op.as_str() {
            "ping" => self.reply(Reply::done(
                request.id,
                json!({"protocol": PROTOCOL_VERSION, "pid": std::process::id(), "available": true}),
            )),
            "cancel" => {
                let reply = match request.args.get("id").and_then(Value::as_str) {
                    Some(target) if !target.is_empty() => {
                        Reply::done(request.id, self.cancel(target))
                    }
                    _ => Reply::failed(
                        request.id,
                        Failure::new(
                            code::INVALID_ARGUMENTS,
                            "cancel needs args.id, the id of an earlier request",
                        ),
                    ),
                };
                self.reply(reply);
            }
            "describe" => {
                let facts = self.backend.describe();
                self.spawn_read(
                    request.id,
                    Box::pin(async move {
                        Ok::<_, Failure>((describe_payload(facts.await), Vec::<Image>::new()))
                    }),
                );
            }
            "request_permissions" => {
                let permissions = self.backend.request_permissions();
                self.spawn_read(
                    request.id,
                    Box::pin(
                        async move { permissions.await.map(|value| (value, Vec::<Image>::new())) },
                    ),
                );
            }
            other => {
                let message = format!("`{other}` is not a desktop worker operation");
                self.reply(Reply::failed(
                    request.id,
                    Failure::new(code::UNSUPPORTED_OP, message),
                ));
            }
        }
    }

    fn enqueue(&self, id: String, work: Work, lane: &mpsc::UnboundedSender<LaneJob>) {
        self.table().insert(id.clone(), Entry::Queued);
        if let Err(mpsc::error::SendError(job)) = lane.send(LaneJob {
            id,
            work,
        }) {
            if self.table().entries.remove(&job.id).is_some() {
                self.reply(Reply::failed(
                    job.id,
                    Failure::new(code::SHUTDOWN, "the desktop worker is shutting down"),
                ));
            }
        }
    }

    fn spawn_read(self: &Arc<Self>, id: String, work: BoxFuture<Outcome>) {
        self.table().insert(id.clone(), Entry::Read(None));
        let shared = Arc::clone(self);
        let task_id = id.clone();
        let task = tokio::spawn(async move {
            let outcome = guarded(work).await;
            shared.finish(&task_id, outcome);
        });
        if let Some((_, Entry::Read(handle))) = self.table().entries.get_mut(&id) {
            *handle = Some(task.abort_handle());
        }
    }

    /// Moves a queued act to running; false when it was cancelled meanwhile.
    fn start_act(&self, id: &str) -> bool {
        match self.table().entries.get_mut(id) {
            Some((_, entry)) if matches!(entry, Entry::Queued) => {
                *entry = Entry::Act;
                true
            }
            _ => false,
        }
    }

    fn finish(&self, id: &str, outcome: Outcome) {
        let mut table = self.table();
        if table.entries.remove(id).is_some() {
            self.outbox.send(Reply::from_outcome(id, outcome));
        }
    }

    /// A queued act is withdrawn and answered `not_dispatched`; a running read is aborted and
    /// answered `cancelled`. A running act is never interrupted, so native input cannot overlap
    /// the next act.
    fn cancel(&self, target: &str) -> Value {
        let mut table = self.table();
        let state = match table.entries.get(target) {
            None => return json!({"cancelled": false, "state": "unknown"}),
            Some((_, Entry::Act)) => return json!({"cancelled": false, "state": "running"}),
            Some((_, Entry::Queued)) => "queued",
            Some((_, Entry::Read(_))) => "running",
        };
        let failure = match table.entries.remove(target) {
            Some((_, Entry::Read(handle))) => {
                if let Some(handle) = handle {
                    handle.abort();
                }
                Failure::new(code::CANCELLED, "cancelled before the read completed")
            }
            _ => Failure::new(
                code::NOT_DISPATCHED,
                "cancelled before dispatch; nothing was sent to the desktop",
            ),
        };
        self.outbox.send(Reply::failed(target, failure));
        json!({"cancelled": true, "state": state})
    }

    /// Stdin EOF: answers everything that has not started or only reads, in request order.
    fn close(&self) {
        let mut table = self.table();
        let mut pending: Vec<(u64, String)> = table
            .entries
            .iter()
            .filter(|(_, (_, entry))| !matches!(entry, Entry::Act))
            .map(|(id, (seq, _))| (*seq, id.clone()))
            .collect();
        pending.sort();
        for (_, id) in pending {
            let failure = match table.entries.remove(&id) {
                Some((_, Entry::Queued)) => Failure::new(
                    code::NOT_DISPATCHED,
                    "the desktop session ended before this operation was dispatched",
                ),
                Some((_, Entry::Read(handle))) => {
                    if let Some(handle) = handle {
                        handle.abort();
                    }
                    Failure::new(
                        code::CANCELLED,
                        "the desktop session ended before this read completed",
                    )
                }
                _ => continue,
            };
            self.outbox.send(Reply::failed(id, failure));
        }
    }
}

async fn run_lane(shared: Arc<Shared>, mut jobs: mpsc::UnboundedReceiver<LaneJob>) {
    while let Some(job) = jobs.recv().await {
        if !shared.start_act(&job.id) {
            continue;
        }
        let outcome = match job.work {
            Work::Cua {
                op,
                args,
            } => run_act(&shared, op, args).await,
            Work::Native(call) => run_native(&shared, call).await,
        };
        shared.finish(&job.id, outcome);
    }
}

/// Runs a Cua act and keeps the held mouse buttons current, as `run_native` keeps the keys: a
/// `mouse_button_down` Cua accepted, or one that failed in a way that may still have pressed, is
/// recorded; one Cua refused, or that provably sent nothing, is not. An accepted
/// `mouse_button_up` forgets the cursor. A refusal that reports the cursor's hold state is taken
/// at its word.
async fn run_act(shared: &Shared, op: String, args: Value) -> Outcome {
    let pressing = op == "mouse_button_down";
    let hold = (pressing || op == "mouse_button_up").then(|| held_button(&args));
    let call = shared.backend.call(&op, args);
    let outcome = guarded(Box::pin(async move { call.await.and_then(normalize) })).await;
    if let Some((cursor, release)) = hold {
        let mut held = shared.held();
        match holds_after(pressing, &outcome) {
            // A cursor already recorded keeps its press order.
            Some(true) if !held.buttons.contains_key(&cursor) => held.press_button(cursor, release),
            Some(false) => {
                held.buttons.remove(&cursor);
            }
            _ => {}
        }
    }
    outcome
}

/// Whether the cursor of a `mouse_button_down` (`pressing`) or `mouse_button_up` holds a button
/// after `outcome`, or `None` when the outcome does not tell. Cua's refusals carry the cursor's
/// hold state as `held`; a failure that may have reached the desktop leaves a press uncertain,
/// so it counts as held until stdin EOF releases it, like a key.
fn holds_after(pressing: bool, outcome: &Outcome) -> Option<bool> {
    match outcome {
        Ok((data, _)) if data["is_error"] == false => Some(pressing),
        Ok((data, _)) => data.pointer("/structured/held").and_then(Value::as_bool),
        Err(failure) => (pressing && may_have_sent(failure)).then_some(true),
    }
}

/// Runs one of the worker's own operations and keeps the held keys current. A key this worker
/// already holds is not pressed again; a press that was accepted, or whose effect is unknown, is
/// recorded with the key code pressed; a release uses that key code and an accepted release
/// forgets the key.
async fn run_native(shared: &Shared, call: NativeCall) -> Outcome {
    let op = call.op();
    let call = match call {
        NativeCall::KeyDown {
            key,
        } => {
            let held = shared.held().keys.get(&key).copied();
            if let Some((_, code)) = held {
                return Ok((native_data(op, &already_held(&key, code)), Vec::new()));
            }
            NativeCall::KeyDown {
                key,
            }
        }
        NativeCall::KeyUp {
            key, ..
        } => {
            let code = shared.held().keys.get(&key).and_then(|(_, code)| *code);
            NativeCall::KeyUp {
                key,
                code,
            }
        }
        window => window,
    };
    let tracked = match &call {
        NativeCall::KeyDown {
            key,
        } => Some((key.clone(), true)),
        NativeCall::KeyUp {
            key, ..
        } => Some((key.clone(), false)),
        NativeCall::Window {
            ..
        } => None,
    };
    let result = guarded(shared.backend.native(call)).await;
    if let Some((key, pressing)) = tracked {
        match (&result, pressing) {
            (Ok(receipt), true) => shared.held().press_key(key, receipt.code),
            (Err(failure), true) if may_have_sent(failure) => shared.held().press_key(key, None),
            (Ok(_), false) => {
                shared.held().keys.remove(&key);
            }
            _ => {}
        }
    }
    result.map(|receipt| (native_data(op, &receipt), Vec::new()))
}

/// The Cua cursor key of a `mouse_button_down`/`mouse_button_up` call, resolved like Cua's
/// `resolve_session_key` (first non-empty `session`, then `cursor_id`, else `default`; Cua strips
/// the reserved `_session_id`), and the `mouse_button_up` arguments that address that cursor.
pub fn held_button(args: &Value) -> (String, Value) {
    let mut release = Map::new();
    for field in ["session", "cursor_id"] {
        if let Some(value) = args.get(field) {
            release.insert(field.to_owned(), value.clone());
        }
    }
    let cursor = ["session", "cursor_id"]
        .into_iter()
        .filter_map(|field| args.get(field).and_then(Value::as_str))
        .find(|cursor| !cursor.is_empty())
        .unwrap_or("default")
        .to_owned();
    (cursor, Value::Object(release))
}

/// Runs an operation, turning a panic into a failure reply instead of a request that is never
/// answered.
async fn guarded<T: 'static>(work: BoxFuture<Result<T, Failure>>) -> Result<T, Failure> {
    match AssertUnwindSafe(work).catch_unwind().await {
        Ok(outcome) => outcome,
        Err(panic) => {
            let detail = panic
                .downcast_ref::<&str>()
                .map(|text| (*text).to_owned())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".to_owned());
            tracing::error!("desktop worker: a desktop operation panicked: {detail}");
            Err(Failure::new(
                code::DRIVER_ERROR,
                format!("the desktop operation panicked; its effect is unknown: {detail}"),
            ))
        }
    }
}

/// The linked Cua Driver runtime.
#[cfg(any(
    all(feature = "desktop", target_os = "linux", target_env = "gnu"),
    all(
        feature = "desktop-native-preview",
        any(
            target_os = "macos",
            all(target_os = "windows", target_pointer_width = "64")
        )
    )
))]
mod cua {
    use std::collections::HashSet;
    use std::sync::Arc;

    #[cfg(all(
        feature = "desktop-native-preview",
        any(
            target_os = "macos",
            all(target_os = "windows", target_pointer_width = "64")
        )
    ))]
    use refact_cua_native_preview::{cua_driver_sdk, cursor_overlay};

    use cua_driver_sdk::{
        ConfiguredDriverOptions, CuaDriver, DriverError, DriverExecutionMode, DriverHostOptions,
        RuntimeAuthorizationOptions, SessionPermissionMode, ToolResult,
    };
    use serde_json::{json, Value};

    use super::{
        code, missing_ops, offered_tools, BoxFuture, DesktopBackend, Failure, NativeCall,
        NativeReceipt, RawImage, RawToolResult, NATIVE_OPS,
    };

    // Calls use the process-lifetime compatibility context, so these never expire anything the
    // worker relies on; the runtime ceiling only requires non-zero session limits.
    const MAX_SESSION_TTL_SECONDS: u64 = 24 * 60 * 60;
    const MAX_IDLE_TTL_SECONDS: u64 = 60 * 60;

    pub(super) struct CuaBackend {
        driver: Arc<CuaDriver>,
        registered: Option<HashSet<String>>,
        tools: Vec<Value>,
        metadata: Value,
        warnings: Vec<String>,
        /// Why the worker's own operations cannot run in this session; `None` when they can.
        native_unavailable: Option<String>,
    }

    /// Held keys and window states run on a Linux X11 session only. The session type is fixed
    /// for the life of the worker, so this is read once; it opens no X connection.
    #[cfg(all(feature = "desktop", target_os = "linux", target_env = "gnu"))]
    fn native_unavailable() -> Option<String> {
        super::x11::unavailable()
    }

    #[cfg(not(all(feature = "desktop", target_os = "linux", target_env = "gnu")))]
    fn native_unavailable() -> Option<String> {
        Some(super::NATIVE_NEEDS_X11.to_owned())
    }

    /// The X11 work blocks on the X server, so it runs on a blocking thread.
    #[cfg(all(feature = "desktop", target_os = "linux", target_env = "gnu"))]
    fn start_native(call: NativeCall) -> BoxFuture<Result<NativeReceipt, Failure>> {
        Box::pin(async move {
            match tokio::task::spawn_blocking(move || super::x11::run(call)).await {
                Ok(result) => result,
                Err(error) => Err(Failure::new(
                    code::DRIVER_ERROR,
                    format!("the X11 operation did not finish; its effect is unknown: {error}"),
                )),
            }
        })
    }

    #[cfg(not(all(feature = "desktop", target_os = "linux", target_env = "gnu")))]
    fn start_native(_call: NativeCall) -> BoxFuture<Result<NativeReceipt, Failure>> {
        Box::pin(async {
            Err::<NativeReceipt, Failure>(Failure::new(
                code::UNSUPPORTED_OP,
                super::NATIVE_NEEDS_X11,
            ))
        })
    }

    /// Creates the one Cua runtime of this process.
    pub(super) async fn create(mut warnings: Vec<String>) -> Result<CuaBackend, String> {
        let options = ConfiguredDriverOptions {
            claude_code_compatibility: false,
            authorization: RuntimeAuthorizationOptions {
                allowed_modes: vec![SessionPermissionMode::Standard],
                compatibility_mode: SessionPermissionMode::Standard,
                compatibility_capability_manifest_path: None,
                compatibility_bounded_manifest_path: None,
                unrestricted_acknowledged: false,
                max_session_ttl_seconds: MAX_SESSION_TTL_SECONDS,
                max_idle_ttl_seconds: MAX_IDLE_TTL_SECONDS,
            },
        };
        let host = DriverHostOptions {
            cursor: cursor_overlay::CursorConfig {
                enabled: false,
                ..Default::default()
            },
            // Refact owns permission prompts (`request_permissions`); Cua only reports status.
            host_owns_permission_ux: true,
            host_bundle_id: None,
            claude_code_compatibility: false,
            // Done by the worker before any thread starts; see `prepare_process`.
            prepare_desktop_environment: false,
            register_host_tools: None,
            authorization_host: None,
            activity_observer: None,
        };
        let driver = CuaDriver::try_create_configured_for_host(options, host)
            .map_err(|error| format!("the Cua Driver runtime did not start: {error}"))?;
        if driver.execution_mode() != DriverExecutionMode::Embedded {
            return Err("the Cua Driver runtime did not start in this process".to_owned());
        }
        let metadata = match driver.metadata().await {
            Ok(metadata) => serde_json::to_value(metadata).unwrap_or(Value::Null),
            Err(error) => {
                warnings.push(format!("Cua Driver metadata is unavailable: {error}"));
                Value::Null
            }
        };
        let listed = driver
            .list_tools_json()
            .await
            .map_err(|error| error.to_string());
        let (registered, tools) = match listed.and_then(|text| {
            serde_json::from_str::<Value>(&text).map_err(|error| error.to_string())
        }) {
            Ok(list) => offered_tools(&list),
            Err(error) => {
                warnings.push(format!("the Cua tool list is unavailable: {error}"));
                (None, Vec::new())
            }
        };
        Ok(CuaBackend {
            driver,
            registered,
            tools,
            metadata,
            warnings,
            native_unavailable: native_unavailable(),
        })
    }

    impl DesktopBackend for CuaBackend {
        fn supports(&self, op: &str) -> bool {
            self.registered
                .as_ref()
                .is_none_or(|names| names.contains(op))
        }

        fn call(&self, op: &str, args: Value) -> BoxFuture<Result<RawToolResult, Failure>> {
            let driver = Arc::clone(&self.driver);
            let name = op.to_owned();
            let arguments = args.to_string();
            Box::pin(async move {
                driver
                    .call_tool(name, arguments)
                    .await
                    .map(raw_result)
                    .map_err(driver_failure)
            })
        }

        fn describe(&self) -> BoxFuture<Value> {
            let permissions = cua_driver_sdk::current_mac_os_permission_status();
            let mut missing = missing_ops(self.registered.as_ref());
            if self.native_unavailable.is_some() {
                missing.extend(NATIVE_OPS.iter().copied());
            }
            let facts = json!({
                "permission_mode": "standard",
                "driver": self.metadata,
                "permissions": {
                    "accessibility": permissions.accessibility,
                    "screen_recording": permissions.screen_recording,
                },
                "missing_ops": missing,
                "native": {
                    "available": self.native_unavailable.is_none(),
                    "reason": self.native_unavailable,
                },
                "tools": self.tools,
                "warnings": self.warnings,
            });
            Box::pin(async move { facts })
        }

        fn request_permissions(&self) -> BoxFuture<Result<Value, Failure>> {
            Box::pin(async move {
                match tokio::task::spawn_blocking(cua_driver_sdk::request_mac_os_permissions).await
                {
                    Ok(status) => Ok(json!({
                        "accessibility": status.accessibility,
                        "screen_recording": status.screen_recording,
                    })),
                    Err(error) => Err(Failure::new(
                        code::DRIVER_ERROR,
                        format!("the permission request failed: {error}"),
                    )),
                }
            })
        }

        fn shutdown(&self) -> BoxFuture<()> {
            let driver = Arc::clone(&self.driver);
            Box::pin(async move {
                if let Err(error) = driver.shutdown().await {
                    tracing::warn!("desktop worker: Cua Driver shutdown failed: {error}");
                }
            })
        }

        fn native_unavailable(&self, _op: &str) -> Option<String> {
            self.native_unavailable.clone()
        }

        fn native(&self, call: NativeCall) -> BoxFuture<Result<NativeReceipt, Failure>> {
            start_native(call)
        }
    }

    fn raw_result(result: ToolResult) -> RawToolResult {
        RawToolResult {
            action: result
                .action
                .as_ref()
                .and_then(|action| serde_json::to_value(action).ok()),
            text: result.text,
            images: result
                .images
                .into_iter()
                .map(|image| RawImage {
                    mime_type: image.mime_type,
                    data_base64: image.data_base64,
                })
                .collect(),
            structured_json: result.structured_json,
            is_error: result.is_error,
            error_code: result.error_code,
            degraded: result.degraded,
        }
    }

    fn driver_failure(error: DriverError) -> Failure {
        let kind = match &error {
            DriverError::InvalidArguments {
                ..
            } => code::INVALID_ARGUMENTS,
            DriverError::Shutdown => code::SHUTDOWN,
            DriverError::Protocol {
                ..
            } => code::PROTOCOL,
            _ => code::DRIVER_ERROR,
        };
        Failure::new(kind, error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};
    use std::ffi::OsString;
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use serde_json::{json, Map, Value};
    use tokio::sync::{mpsc, Notify};
    use tokio::time::timeout;

    const WAIT: Duration = Duration::from_secs(5);

    /// Supplies desktop observations: records which operations reached it, holds a call while its
    /// `hold` gate is closed, and answers with a refusal or an image when asked to.
    struct FakeDesktop {
        starts: mpsc::UnboundedSender<String>,
        gates: Mutex<HashMap<String, Arc<Notify>>>,
        dispatched: Mutex<Vec<String>>,
        calls: Mutex<Vec<(String, Value)>>,
        natives: Mutex<Vec<NativeCall>>,
        native_off: Mutex<Option<String>>,
        registered: Option<HashSet<String>>,
        shutdowns: AtomicUsize,
    }

    impl FakeDesktop {
        fn new(registered: Option<&[&str]>) -> (Arc<Self>, mpsc::UnboundedReceiver<String>) {
            let (starts, started) = mpsc::unbounded_channel();
            let desktop = Arc::new(Self {
                starts,
                gates: Mutex::default(),
                dispatched: Mutex::default(),
                calls: Mutex::default(),
                natives: Mutex::default(),
                native_off: Mutex::default(),
                registered: registered
                    .map(|names| names.iter().map(|name| (*name).to_owned()).collect()),
                shutdowns: AtomicUsize::new(0),
            });
            (desktop, started)
        }

        /// Native calls that reached the desktop, in dispatch order.
        fn natives(&self) -> Vec<NativeCall> {
            self.natives.lock().unwrap().clone()
        }

        /// From now on the worker's own operations cannot run, for `reason`.
        fn turn_native_off(&self, reason: &str) {
            *self.native_off.lock().unwrap() = Some(reason.to_owned());
        }

        fn gate(&self, name: &str) -> Arc<Notify> {
            Arc::clone(
                self.gates
                    .lock()
                    .unwrap()
                    .entry(name.to_owned())
                    .or_default(),
            )
        }

        fn release(&self, name: &str) {
            self.gate(name).notify_one();
        }

        fn dispatched(&self) -> Vec<String> {
            self.dispatched.lock().unwrap().clone()
        }

        /// Arguments of every call of `op`, in dispatch order.
        fn calls_to(&self, op: &str) -> Vec<Value> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(called, _)| called == op)
                .map(|(_, args)| args.clone())
                .collect()
        }

        fn shutdowns(&self) -> usize {
            self.shutdowns.load(Ordering::SeqCst)
        }
    }

    impl DesktopBackend for FakeDesktop {
        fn supports(&self, op: &str) -> bool {
            self.registered
                .as_ref()
                .is_none_or(|names| names.contains(op))
        }

        fn call(&self, op: &str, args: Value) -> BoxFuture<Result<RawToolResult, Failure>> {
            let label = args
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or(op)
                .to_owned();
            self.dispatched.lock().unwrap().push(label.clone());
            self.calls
                .lock()
                .unwrap()
                .push((op.to_owned(), args.clone()));
            let gate = args
                .get("hold")
                .and_then(Value::as_str)
                .map(|name| self.gate(name));
            let refusal = args
                .get("refuse")
                .and_then(Value::as_str)
                .map(str::to_owned);
            // The hold state a refusal reports, like Cua's mouse tools.
            let held = args.get("held").cloned();
            // A call that fails without a Cua result: `not_dispatched` sent nothing, anything
            // else may have reached the desktop.
            let failure = args.get("fail").and_then(Value::as_str).map(|fail| {
                let kind = if fail == code::NOT_DISPATCHED {
                    code::NOT_DISPATCHED
                } else {
                    code::DRIVER_ERROR
                };
                Failure::new(kind, format!("{label} failed: {fail}"))
            });
            let images = if args.get("with_image") == Some(&Value::Bool(true)) {
                vec![RawImage {
                    mime_type: "image/png".to_owned(),
                    data_base64: "iVBORw0KGgo=".to_owned(),
                }]
            } else {
                Vec::new()
            };
            let starts = self.starts.clone();
            Box::pin(async move {
                let _ = starts.send(label.clone());
                if let Some(gate) = gate {
                    gate.notified().await;
                }
                if let Some(failure) = failure {
                    return Err(failure);
                }
                Ok::<_, Failure>(match refusal {
                    Some(refused) => RawToolResult {
                        text: format!("refused: {refused}"),
                        structured_json: Some(
                            match held {
                                Some(held) => json!({"code": refused, "held": held}),
                                None => json!({"code": refused}),
                            }
                            .to_string(),
                        ),
                        is_error: true,
                        error_code: Some(refused),
                        images,
                        ..RawToolResult::default()
                    },
                    None => RawToolResult {
                        text: format!("{label} done"),
                        structured_json: Some(json!({"label": label, "args": args}).to_string()),
                        images,
                        ..RawToolResult::default()
                    },
                })
            })
        }

        fn describe(&self) -> BoxFuture<Value> {
            Box::pin(async {
                json!({"permission_mode": "standard", "protocol": 99, "warnings": ["listener late"]})
            })
        }

        fn request_permissions(&self) -> BoxFuture<Result<Value, Failure>> {
            Box::pin(async {
                Ok::<_, Failure>(json!({"accessibility": true, "screen_recording": false}))
            })
        }

        fn shutdown(&self) -> BoxFuture<()> {
            self.shutdowns.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {})
        }

        fn native_unavailable(&self, _op: &str) -> Option<String> {
            self.native_off.lock().unwrap().clone()
        }

        /// A press answers with the key's first character as its key code, except `q` (not on
        /// the keymap, nothing sent) and `z` (the connection dropped after the press, so its
        /// effect is unknown).
        fn native(&self, call: NativeCall) -> BoxFuture<Result<NativeReceipt, Failure>> {
            let label = match &call {
                NativeCall::KeyDown {
                    key,
                } => format!("keyboard_down {key}"),
                NativeCall::KeyUp {
                    key,
                    code,
                } => format!("keyboard_up {key} {code:?}"),
                NativeCall::Window {
                    change,
                    pid,
                    window_id,
                } => format!("{} {pid}:{window_id}", change.op()),
            };
            self.dispatched.lock().unwrap().push(label.clone());
            self.natives.lock().unwrap().push(call.clone());
            let starts = self.starts.clone();
            Box::pin(async move {
                let _ = starts.send(label);
                let receipt = |effect, summary: String, keycode| NativeReceipt {
                    effect,
                    summary,
                    facts: Map::new(),
                    code: keycode,
                };
                match call {
                    NativeCall::KeyDown {
                        key,
                    } if key == "q" => Err(Failure::new(
                        code::INVALID_ARGUMENTS,
                        "q is not on the keyboard map",
                    )),
                    NativeCall::KeyDown {
                        key,
                    } if key == "z" => Err(Failure::new(
                        code::DRIVER_ERROR,
                        "the X connection dropped after the press",
                    )),
                    NativeCall::KeyDown {
                        key,
                    } => {
                        let keycode = key.chars().next().map(u32::from);
                        let effect = NativeEffect::Confirmed(format!("{key} reads down"));
                        Ok(receipt(effect, format!("{key} held"), keycode))
                    }
                    NativeCall::KeyUp {
                        key, ..
                    } => {
                        let effect = NativeEffect::Confirmed(format!("{key} reads up"));
                        Ok(receipt(effect, format!("{key} released"), None))
                    }
                    NativeCall::Window {
                        change, ..
                    } => Ok(receipt(
                        NativeEffect::Delivered,
                        format!("{} sent", change.op()),
                        None,
                    )),
                }
            })
        }
    }

    /// `serve` with an in-memory request channel and reply channel.
    struct Harness {
        input: Option<mpsc::UnboundedSender<Incoming>>,
        output: mpsc::UnboundedReceiver<Outgoing>,
        starts: mpsc::UnboundedReceiver<String>,
        desktop: Arc<FakeDesktop>,
        server: tokio::task::JoinHandle<()>,
    }

    impl Harness {
        fn start(registered: Option<&[&str]>, grace: Grace) -> Self {
            let (desktop, starts) = FakeDesktop::new(registered);
            let (input, incoming) = mpsc::unbounded_channel();
            let (outgoing, output) = mpsc::unbounded_channel();
            let backend: Arc<dyn DesktopBackend> = desktop.clone();
            let server = tokio::spawn(serve(incoming, Outbox::new(outgoing), backend, grace));
            Self {
                input: Some(input),
                output,
                starts,
                desktop,
                server,
            }
        }

        fn send_message(&self, message: Incoming) {
            self.input
                .as_ref()
                .expect("stdin is open")
                .send(message)
                .expect("the server is reading");
        }

        fn send(&self, line: &str) {
            self.send_message(Incoming::Line(line.as_bytes().to_vec()));
        }

        async fn reply(&mut self) -> Value {
            match timeout(WAIT, self.output.recv())
                .await
                .expect("a reply in time")
            {
                Some(Outgoing::Line(line)) => serde_json::from_str(&line).expect("a JSON reply"),
                other => panic!("expected a reply line, got {other:?}"),
            }
        }

        async fn reply_to(&mut self, line: &str) -> Value {
            self.send(line);
            self.reply().await
        }

        /// The label of the next operation that reached the desktop.
        async fn started(&mut self) -> String {
            timeout(WAIT, self.starts.recv())
                .await
                .expect("a desktop call in time")
                .expect("the fake desktop is alive")
        }

        fn close_input(&mut self) {
            self.input.take();
        }

        async fn finish(mut self) -> Arc<FakeDesktop> {
            self.close_input();
            timeout(WAIT, &mut self.server)
                .await
                .expect("serve returns after stdin EOF")
                .expect("serve does not panic");
            self.desktop
        }
    }

    fn id_and_code(reply: &Value) -> (&str, &str) {
        (
            reply["id"].as_str().unwrap_or("<no id>"),
            reply["code"].as_str().unwrap_or("<no code>"),
        )
    }

    #[test]
    fn only_the_exact_worker_command_line_selects_this_role() {
        let args = |list: &[&str]| -> Vec<OsString> {
            list.iter().map(|arg| OsString::from(*arg)).collect()
        };
        assert_eq!(
            worker_invocation(args(&["refact", "--desktop-worker"])),
            Some(true)
        );
        assert_eq!(
            worker_invocation(args(&["refact-lsp", "--desktop-worker", "--generation"])),
            Some(false)
        );
        assert_eq!(
            worker_invocation(args(&["refact", "--desktop-spike-worker"])),
            None
        );
        assert_eq!(
            worker_invocation(args(&["refact", "chat", "--desktop-worker"])),
            None
        );
        assert_eq!(worker_invocation(args(&["refact"])), None);
    }

    #[test]
    fn handshake_lines_and_switch_match_the_controller_contract() {
        assert_eq!(
            serde_json::from_str::<Value>(&ready_line()).unwrap(),
            json!({"event": "ready", "protocol": 1})
        );
        assert_eq!(
            serde_json::from_str::<Value>(&unavailable_line("no display")).unwrap(),
            json!({"event": "unavailable", "reason": "no display"})
        );
        assert_eq!(DESKTOP_WORKER_ARG, refact_lsp::desktop::WORKER_ARG);
    }

    #[test]
    fn requests_parse_in_the_protocol_shape_and_failures_keep_a_readable_id() {
        assert_eq!(
            parse_request(br#"{"id":"1","op":"click","args":{"x":1}}"#).unwrap(),
            Request {
                id: "1".to_owned(),
                op: "click".to_owned(),
                args: json!({"x": 1}),
            }
        );
        for line in [
            r#"{"id":"2","op":"ping"}"#,
            r#"{"id":"2","op":"ping","args":null}"#,
        ] {
            assert_eq!(
                parse_request(line.as_bytes()).unwrap().args,
                json!({}),
                "{line}"
            );
        }
        for (line, id) in [
            ("{oops", ""),
            ("[1]", ""),
            (r#"{"op":"click"}"#, ""),
            (r#"{"id":"","op":"click"}"#, ""),
            (r#"{"id":5,"op":"click"}"#, ""),
            (r#"{"id":"3","op":""}"#, "3"),
            (r#"{"id":"4","op":"click","args":"x"}"#, "4"),
            (r#"{"id":"5","op":"click","args":[1]}"#, "5"),
        ] {
            let (got, failure) = parse_request(line.as_bytes()).unwrap_err();
            assert_eq!(
                (got.as_str(), failure.code),
                (id, code::INVALID_REQUEST),
                "{line}"
            );
        }
    }

    #[test]
    fn bounded_lines_span_buffer_refills_and_resynchronize_after_an_oversized_line() {
        let input: &[u8] = b"{\"a\":1}\n0123456789ABCDEF\nok\nlast";
        let mut reader = io::BufReader::with_capacity(4, input);
        let mut line = Vec::new();
        let mut next = || {
            let kind = read_bounded_line(&mut reader, 8, &mut line).unwrap();
            (kind, String::from_utf8(line.clone()).unwrap())
        };
        assert_eq!(next(), (LineRead::Line, "{\"a\":1}".to_owned()));
        assert_eq!(next(), (LineRead::TooLong, String::new()));
        assert_eq!(next(), (LineRead::Line, "ok".to_owned()));
        assert_eq!(next(), (LineRead::Line, "last".to_owned()));
        assert_eq!(next(), (LineRead::Eof, String::new()));
    }

    #[test]
    fn replies_are_single_wire_lines() {
        let image = Image {
            m_type: "image/png".to_owned(),
            m_content: "iVBORw0KGgo=".to_owned(),
        };
        let done = Reply::from_outcome("1", Ok((json!({"text": "a\nb"}), vec![image]))).to_line();
        assert!(!done.contains('\n'));
        assert_eq!(
            serde_json::from_str::<Value>(&done).unwrap(),
            json!({"id": "1", "ok": true, "data": {"text": "a\nb"},
                   "images": [{"m_type": "image/png", "m_content": "iVBORw0KGgo="}]})
        );
        let failed = Reply::failed("2", Failure::new(code::NOT_DISPATCHED, "not sent")).to_line();
        assert_eq!(
            serde_json::from_str::<Value>(&failed).unwrap(),
            json!({"id": "2", "ok": false, "error": "not sent", "code": "not_dispatched"})
        );
        let empty = Reply::done("3", Value::Null).to_line();
        assert_eq!(
            serde_json::from_str::<Value>(&empty).unwrap()["images"],
            json!([])
        );
    }

    #[test]
    fn normalize_keeps_refusals_as_data_and_rejects_malformed_parts() {
        let action = json!({"effect": "confirmed", "route": "accessibility"});
        let (data, images) = normalize(RawToolResult {
            text: "clicked".to_owned(),
            images: vec![RawImage {
                mime_type: "image/png".to_owned(),
                data_base64: "iVBORw0KGgo=".to_owned(),
            }],
            structured_json: Some(action.to_string()),
            action: Some(action.clone()),
            ..RawToolResult::default()
        })
        .unwrap();
        assert_eq!(
            data,
            json!({"structured": action, "action": action, "text": "clicked",
                   "is_error": false, "error_code": null, "degraded": false})
        );
        assert_eq!(
            images,
            [Image {
                m_type: "image/png".to_owned(),
                m_content: "iVBORw0KGgo=".to_owned(),
            }]
        );
        let (refusal, _) = normalize(RawToolResult {
            text: "refused".to_owned(),
            is_error: true,
            error_code: Some("background_unavailable".to_owned()),
            ..RawToolResult::default()
        })
        .unwrap();
        assert_eq!(refusal["is_error"], true);
        assert_eq!(refusal["error_code"], "background_unavailable");
        assert_eq!(refusal["structured"], Value::Null);
        for (mime_type, data_base64) in [
            ("text/plain", "aGk="),
            ("image/", "aGk="),
            ("image/png", ""),
        ] {
            let failure = normalize(RawToolResult {
                images: vec![RawImage {
                    mime_type: mime_type.to_owned(),
                    data_base64: data_base64.to_owned(),
                }],
                ..RawToolResult::default()
            })
            .unwrap_err();
            assert_eq!(failure.code, code::PROTOCOL, "{mime_type}");
        }
        let unreadable = normalize(RawToolResult {
            structured_json: Some("{".to_owned()),
            ..RawToolResult::default()
        });
        assert_eq!(unreadable.unwrap_err().code, code::PROTOCOL);
    }

    #[test]
    fn the_allowlist_partitions_cua_names_and_leaves_out_scripting_and_configuration() {
        let mut names = HashSet::new();
        for op in READ_OPS
            .iter()
            .chain(ACT_OPS)
            .chain(NATIVE_OPS)
            .chain(WORKER_OPS)
        {
            assert!(names.insert(*op), "{op} is listed twice");
        }
        assert!(READ_OPS.iter().all(|op| classify(op) == OpKind::Read));
        assert!(ACT_OPS.iter().all(|op| classify(op) == OpKind::Act));
        assert!(NATIVE_OPS.iter().all(|op| classify(op) == OpKind::Native));
        assert!(WORKER_OPS.iter().all(|op| classify(op) == OpKind::Worker));
        for op in [
            "page",
            "browser_navigate",
            "run_steps",
            "set_config",
            "get_config",
            "start_recording",
            "start_session",
            "parse_visual_regions",
            "set_agent_cursor_enabled",
            "screenshot",
            "Click",
            "",
        ] {
            assert_eq!(classify(op), OpKind::Unsupported, "{op}");
        }
    }

    #[test]
    fn prepare_args_defaults_only_an_unshaped_window_snapshot() {
        assert_eq!(
            prepare_args("get_window_state", json!({"pid": 7, "window_id": 9})),
            json!({"pid": 7, "window_id": 9, "full_output": true})
        );
        for shaped in [
            json!({"pid": 7, "window_id": 9, "tree_format": "elements"}),
            json!({"pid": 7, "window_id": 9, "full_output": false}),
        ] {
            assert_eq!(prepare_args("get_window_state", shaped.clone()), shaped);
        }
        assert_eq!(prepare_args("click", json!({"x": 1})), json!({"x": 1}));
    }

    #[test]
    fn offered_tools_keeps_allowlisted_registrations_and_reports_missing_ones() {
        let list = json!({"tools": [
            {"name": "click", "inputSchema": {"type": "object"}},
            {"name": "page", "inputSchema": {}},
            {"name": "list_windows"},
            {"description": "nameless"},
        ]});
        let (registered, tools) = offered_tools(&list);
        let registered = registered.expect("a tool list");
        assert_eq!(
            registered,
            HashSet::from(["click".to_owned(), "list_windows".to_owned()])
        );
        assert_eq!(tools, [list["tools"][0].clone(), list["tools"][2].clone()]);
        let missing = missing_ops(Some(&registered));
        assert!(missing.contains(&"type_text"));
        assert!(!missing.contains(&"click"));
        assert_eq!(missing.len(), READ_OPS.len() + ACT_OPS.len() - 2);
        assert_eq!(offered_tools(&json!({"error": "x"})), (None, Vec::new()));
        assert!(missing_ops(None).is_empty());
    }

    #[test]
    fn the_entry_owner_sends_the_only_reply() {
        let (desktop, _starts) = FakeDesktop::new(None);
        let (outgoing, mut output) = mpsc::unbounded_channel();
        let shared = Shared {
            backend: desktop,
            outbox: Outbox::new(outgoing),
            table: Mutex::default(),
            held: Mutex::default(),
        };
        shared.table().insert("1".to_owned(), Entry::Read(None));
        assert_eq!(
            shared.cancel("1"),
            json!({"cancelled": true, "state": "running"})
        );
        shared.finish("1", Ok((json!({"late": true}), Vec::new())));
        shared.table().insert("2".to_owned(), Entry::Queued);
        shared.finish("2", Ok((json!({}), Vec::new())));
        shared.finish("2", Ok((json!({}), Vec::new())));
        assert!(!shared.start_act("2"), "a finished request cannot start");
        let mut lines = Vec::new();
        while let Ok(message) = output.try_recv() {
            match message {
                Outgoing::Line(line) => lines.push(serde_json::from_str::<Value>(&line).unwrap()),
                Outgoing::Close => panic!("the server never closes the outbox"),
            }
        }
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(id_and_code(&lines[0]), ("1", code::CANCELLED));
        assert_eq!(
            (lines[1]["id"].as_str(), lines[1]["ok"].as_bool()),
            (Some("2"), Some(true))
        );
    }

    #[tokio::test]
    async fn acts_run_one_at_a_time_in_arrival_order_while_reads_overlap() {
        let mut h = Harness::start(None, Grace::default());
        h.send(r#"{"id":"1","op":"click","args":{"label":"first act","hold":"first"}}"#);
        assert_eq!(h.started().await, "first act");
        h.send(r#"{"id":"2","op":"type_text","args":{"label":"second act"}}"#);
        h.send(r#"{"id":"3","op":"list_windows","args":{"label":"read"}}"#);
        assert_eq!(h.started().await, "read");
        let read = h.reply().await;
        assert_eq!(
            (read["id"].as_str(), read["ok"].as_bool()),
            (Some("3"), Some(true))
        );
        assert_eq!(read["data"]["structured"]["label"], "read");
        assert_eq!(h.desktop.dispatched(), ["first act", "read"]);
        h.desktop.release("first");
        assert_eq!(h.reply().await["id"], "1");
        assert_eq!(h.started().await, "second act");
        assert_eq!(h.reply().await["id"], "2");
        h.finish().await;
    }

    #[tokio::test]
    async fn cancelling_a_queued_act_answers_not_dispatched_and_it_never_reaches_the_desktop() {
        let mut h = Harness::start(None, Grace::default());
        h.send(r#"{"id":"1","op":"click","args":{"label":"running","hold":"running"}}"#);
        assert_eq!(h.started().await, "running");
        h.send(r#"{"id":"2","op":"press_key","args":{"label":"queued"}}"#);
        h.send(r#"{"id":"3","op":"cancel","args":{"id":"2"}}"#);
        assert_eq!(id_and_code(&h.reply().await), ("2", code::NOT_DISPATCHED));
        assert_eq!(
            h.reply().await,
            json!({"id": "3", "ok": true, "data": {"cancelled": true, "state": "queued"}, "images": []})
        );
        h.desktop.release("running");
        assert_eq!(h.reply().await["id"], "1");
        // The lane is FIFO: a later act starting proves the withdrawn one was skipped.
        h.send(r#"{"id":"4","op":"hotkey","args":{"label":"later"}}"#);
        assert_eq!(h.started().await, "later");
        assert_eq!(h.reply().await["id"], "4");
        assert_eq!(h.desktop.dispatched(), ["running", "later"]);
        h.finish().await;
    }

    #[tokio::test]
    async fn a_running_act_is_never_interrupted_by_cancel() {
        let mut h = Harness::start(None, Grace::default());
        h.send(r#"{"id":"1","op":"drag","args":{"label":"drag","hold":"drag"}}"#);
        assert_eq!(h.started().await, "drag");
        h.send(r#"{"id":"2","op":"cancel","args":{"id":"1"}}"#);
        assert_eq!(
            h.reply().await["data"],
            json!({"cancelled": false, "state": "running"})
        );
        h.desktop.release("drag");
        let done = h.reply().await;
        assert_eq!(
            (done["id"].as_str(), done["ok"].as_bool()),
            (Some("1"), Some(true))
        );
        h.send(r#"{"id":"3","op":"cancel","args":{"id":"1"}}"#);
        assert_eq!(
            h.reply().await["data"],
            json!({"cancelled": false, "state": "unknown"})
        );
        h.send(r#"{"id":"4","op":"cancel","args":{}}"#);
        assert_eq!(
            id_and_code(&h.reply().await),
            ("4", code::INVALID_ARGUMENTS)
        );
        h.finish().await;
    }

    #[tokio::test]
    async fn cancelling_a_running_read_answers_it_as_cancelled() {
        let mut h = Harness::start(None, Grace::default());
        h.send(
            r#"{"id":"1","op":"get_window_state","args":{"pid":7,"window_id":9,"label":"snapshot","hold":"snapshot"}}"#,
        );
        assert_eq!(h.started().await, "snapshot");
        h.send(r#"{"id":"2","op":"cancel","args":{"id":"1"}}"#);
        assert_eq!(id_and_code(&h.reply().await), ("1", code::CANCELLED));
        assert_eq!(
            h.reply().await["data"],
            json!({"cancelled": true, "state": "running"})
        );
        h.finish().await;
    }

    #[tokio::test]
    async fn stdin_eof_withdraws_queued_acts_cancels_reads_and_lets_the_running_act_finish() {
        let mut h = Harness::start(
            None,
            Grace {
                act: WAIT,
                shutdown: WAIT,
            },
        );
        h.send(r#"{"id":"1","op":"click","args":{"label":"running","hold":"running"}}"#);
        assert_eq!(h.started().await, "running");
        h.send(r#"{"id":"2","op":"type_text","args":{"label":"queued"}}"#);
        h.send(r#"{"id":"3","op":"list_windows","args":{"label":"read","hold":"read"}}"#);
        assert_eq!(h.started().await, "read");
        h.close_input();
        assert_eq!(id_and_code(&h.reply().await), ("2", code::NOT_DISPATCHED));
        assert_eq!(id_and_code(&h.reply().await), ("3", code::CANCELLED));
        assert!(
            !h.server.is_finished(),
            "the running act is inside its grace period"
        );
        assert_eq!(h.desktop.shutdowns(), 0);
        h.desktop.release("running");
        let finished = h.reply().await;
        assert_eq!(
            (finished["id"].as_str(), finished["ok"].as_bool()),
            (Some("1"), Some(true))
        );
        let desktop = h.finish().await;
        assert_eq!(desktop.shutdowns(), 1);
        assert_eq!(desktop.dispatched(), ["running", "read"]);
    }

    #[tokio::test]
    async fn stdin_eof_stops_waiting_for_a_stuck_act_after_the_grace_period() {
        let short = Duration::from_millis(50);
        let mut h = Harness::start(
            None,
            Grace {
                act: short,
                shutdown: short,
            },
        );
        h.send(r#"{"id":"1","op":"click","args":{"label":"stuck","hold":"never released"}}"#);
        assert_eq!(h.started().await, "stuck");
        h.close_input();
        timeout(WAIT, &mut h.server)
            .await
            .expect("serve returns despite the stuck act")
            .expect("serve does not panic");
        assert_eq!(h.desktop.shutdowns(), 1);
        assert!(
            h.output.try_recv().is_err(),
            "an act without a result stays unanswered, so the controller reports its effect as unknown"
        );
    }

    #[test]
    fn held_buttons_are_keyed_like_cua_cursors() {
        assert_eq!(
            held_button(&json!({"pid": 7, "window_id": 9, "x": 1, "y": 2})),
            ("default".to_owned(), json!({}))
        );
        assert_eq!(
            held_button(&json!({"session": "", "cursor_id": "agent", "pid": 7})),
            (
                "agent".to_owned(),
                json!({"session": "", "cursor_id": "agent"})
            )
        );
        assert_eq!(
            held_button(&json!({"session": "s1", "cursor_id": "agent"})),
            (
                "s1".to_owned(),
                json!({"session": "s1", "cursor_id": "agent"})
            )
        );
    }

    #[tokio::test]
    async fn stdin_eof_releases_mouse_buttons_the_agent_still_holds() {
        let mut h = Harness::start(None, Grace::default());
        let presses = [
            r#"{"id":"1","op":"mouse_button_down","args":{"pid":7,"window_id":9,"x":1,"y":2,"cursor_id":"agent"}}"#,
            r#"{"id":"2","op":"mouse_button_down","args":{"pid":7,"window_id":9,"x":1,"y":2,"session":"refused","refuse":"already_held"}}"#,
            r#"{"id":"3","op":"mouse_button_down","args":{"pid":7,"window_id":9,"x":1,"y":2,"session":"lifted"}}"#,
            r#"{"id":"4","op":"mouse_button_up","args":{"session":"lifted"}}"#,
        ];
        for press in presses {
            assert_eq!(h.reply_to(press).await["ok"], true, "{press}");
        }
        assert_eq!(
            h.desktop.calls_to("mouse_button_up"),
            [json!({"session": "lifted"})]
        );
        let desktop = h.finish().await;
        assert_eq!(
            desktop.calls_to("mouse_button_up"),
            [json!({"session": "lifted"}), json!({"cursor_id": "agent"})],
            "only the accepted press without a release is released"
        );
        assert_eq!(desktop.shutdowns(), 1);
    }

    #[tokio::test]
    async fn stdin_eof_releases_a_mouse_press_that_may_have_landed_but_not_one_known_refused() {
        let mut h = Harness::start(None, Grace::default());
        let steps = [
            // The connection dropped after the press was sent: it may have landed.
            (
                r#"{"id":"1","op":"mouse_button_down","args":{"pid":7,"window_id":9,"x":1,"y":2,"cursor_id":"uncertain","fail":"driver_error"}}"#,
                false,
            ),
            // Provably nothing was sent.
            (
                r#"{"id":"2","op":"mouse_button_down","args":{"pid":7,"window_id":9,"x":1,"y":2,"session":"unsent","fail":"not_dispatched"}}"#,
                false,
            ),
            // Cua refused before pressing.
            (
                r#"{"id":"3","op":"mouse_button_down","args":{"pid":7,"window_id":9,"x":1,"y":2,"session":"refused","refuse":"screenshot_context_missing","held":false}}"#,
                true,
            ),
            // Cua refused but reports that the cursor still holds its button.
            (
                r#"{"id":"4","op":"mouse_button_down","args":{"pid":7,"window_id":9,"x":1,"y":2,"session":"kept","refuse":"release_unconfirmed","held":true}}"#,
                true,
            ),
            // Pressed, then a release Cua refused as nothing was held anymore.
            (
                r#"{"id":"5","op":"mouse_button_down","args":{"pid":7,"window_id":9,"x":1,"y":2,"session":"gone"}}"#,
                true,
            ),
            (
                r#"{"id":"6","op":"mouse_button_up","args":{"session":"gone","refuse":"not_held","held":false}}"#,
                true,
            ),
            // Pressed, then a release that failed without a Cua result: still held.
            (
                r#"{"id":"7","op":"mouse_button_down","args":{"pid":7,"window_id":9,"x":1,"y":2,"session":"stuck"}}"#,
                true,
            ),
            (
                r#"{"id":"8","op":"mouse_button_up","args":{"session":"stuck","fail":"driver_error"}}"#,
                false,
            ),
        ];
        for (step, ok) in steps {
            assert_eq!(h.reply_to(step).await["ok"], ok, "{step}");
        }
        let desktop = h.finish().await;
        assert_eq!(
            desktop.calls_to("mouse_button_up"),
            [
                json!({"session": "gone", "refuse": "not_held", "held": false}),
                json!({"session": "stuck", "fail": "driver_error"}),
                // Stdin EOF, most recent press first.
                json!({"session": "stuck"}),
                json!({"session": "kept"}),
                json!({"cursor_id": "uncertain"}),
            ],
            "the unsent, refused and released presses are not released again"
        );
        assert_eq!(desktop.shutdowns(), 1);
    }

    #[test]
    fn a_mouse_press_counts_as_held_when_it_may_have_landed() {
        let result = |is_error: bool, structured: Value| -> Outcome {
            Ok((
                json!({"structured": structured, "is_error": is_error}),
                Vec::new(),
            ))
        };
        let failed = |code: &'static str| -> Outcome { Err(Failure::new(code, "failed")) };
        assert_eq!(holds_after(true, &result(false, Value::Null)), Some(true));
        assert_eq!(holds_after(false, &result(false, Value::Null)), Some(false));
        let refused = json!({"code": "screenshot_context_missing"});
        assert_eq!(holds_after(true, &result(true, refused.clone())), None);
        assert_eq!(holds_after(false, &result(true, refused)), None);
        assert_eq!(
            holds_after(true, &result(true, json!({"held": true}))),
            Some(true)
        );
        assert_eq!(
            holds_after(false, &result(true, json!({"held": false}))),
            Some(false)
        );
        for uncertain in [code::DRIVER_ERROR, code::PROTOCOL, code::SHUTDOWN] {
            assert_eq!(
                holds_after(true, &failed(uncertain)),
                Some(true),
                "{uncertain}"
            );
            assert_eq!(holds_after(false, &failed(uncertain)), None, "{uncertain}");
        }
        for unsent in [code::NOT_DISPATCHED, code::INVALID_ARGUMENTS] {
            assert_eq!(holds_after(true, &failed(unsent)), None, "{unsent}");
        }
    }

    #[tokio::test]
    async fn operations_outside_the_allowlist_or_the_registry_are_refused_without_dispatch() {
        let mut h = Harness::start(Some(&["list_windows", "click"]), Grace::default());
        for (id, op) in [
            ("1", "page"),
            ("2", "set_config"),
            ("3", "run_steps"),
            ("4", "get_desktop_state"),
        ] {
            h.send(&json!({"id": id, "op": op, "args": {}}).to_string());
            assert_eq!(
                id_and_code(&h.reply().await),
                (id, code::UNSUPPORTED_OP),
                "{op}"
            );
        }
        h.send(r#"{"id":"5","op":"list_windows"}"#);
        assert_eq!(h.reply().await["ok"], true);
        assert_eq!(h.desktop.dispatched(), ["list_windows"]);
        h.finish().await;
    }

    #[tokio::test]
    async fn a_reused_request_id_is_refused_and_not_dispatched_again() {
        let mut h = Harness::start(None, Grace::default());
        h.send(r#"{"id":"7","op":"click","args":{"label":"once"}}"#);
        assert_eq!(h.reply().await["ok"], true);
        h.send(r#"{"id":"7","op":"click","args":{"label":"twice"}}"#);
        assert_eq!(id_and_code(&h.reply().await), ("7", code::DUPLICATE_ID));
        assert_eq!(h.desktop.dispatched(), ["once"]);
        h.finish().await;
    }

    #[tokio::test]
    async fn malformed_lines_are_answered_and_the_stream_continues() {
        let mut h = Harness::start(None, Grace::default());
        h.send("not json");
        assert_eq!(id_and_code(&h.reply().await), ("", code::INVALID_REQUEST));
        h.send(r#"{"id":"9","op":"click","args":[1]}"#);
        assert_eq!(id_and_code(&h.reply().await), ("9", code::INVALID_REQUEST));
        h.send_message(Incoming::TooLong);
        assert_eq!(id_and_code(&h.reply().await), ("", code::INVALID_REQUEST));
        h.send("   ");
        h.send(r#"{"id":"10","op":"ping"}"#);
        let pong = h.reply().await;
        assert_eq!(pong["id"], "10", "a blank line gets no reply");
        assert_eq!(pong["data"]["protocol"], PROTOCOL_VERSION);
        assert!(h.desktop.dispatched().is_empty());
        h.finish().await;
    }

    #[tokio::test]
    async fn cua_results_keep_refusals_and_screenshots_in_their_wire_places() {
        let mut h = Harness::start(None, Grace::default());
        h.send(r#"{"id":"1","op":"scroll","args":{"refuse":"background_unavailable"}}"#);
        let refused = h.reply().await;
        assert_eq!(refused["ok"], true);
        assert_eq!(refused["data"]["is_error"], true);
        assert_eq!(refused["data"]["error_code"], "background_unavailable");
        assert_eq!(
            refused["data"]["structured"]["code"],
            "background_unavailable"
        );
        h.send(r#"{"id":"2","op":"get_desktop_state","args":{"with_image":true}}"#);
        let shot = h.reply().await;
        assert_eq!(
            shot["images"],
            json!([{"m_type": "image/png", "m_content": "iVBORw0KGgo="}])
        );
        assert_eq!(shot["data"]["is_error"], false);
        h.finish().await;
    }

    #[tokio::test]
    async fn window_snapshots_default_to_the_full_typed_shape_through_the_server() {
        let mut h = Harness::start(None, Grace::default());
        h.send(r#"{"id":"1","op":"get_window_state","args":{"pid":7,"window_id":9}}"#);
        assert_eq!(
            h.reply().await["data"]["structured"]["args"],
            json!({"pid": 7, "window_id": 9, "full_output": true})
        );
        h.send(r#"{"id":"2","op":"click","args":{"x":1,"y":2}}"#);
        assert_eq!(
            h.reply().await["data"]["structured"]["args"],
            json!({"x": 1, "y": 2})
        );
        h.finish().await;
    }

    #[tokio::test]
    async fn describe_reports_protocol_facts_that_the_backend_cannot_override() {
        let mut h = Harness::start(None, Grace::default());
        h.send(r#"{"id":"1","op":"describe"}"#);
        let described = h.reply().await;
        let data = &described["data"];
        assert_eq!(data["protocol"], PROTOCOL_VERSION);
        assert_eq!(data["available"], true);
        assert_eq!(data["pid"], std::process::id());
        assert_eq!(data["permission_mode"], "standard");
        assert_eq!(data["warnings"], json!(["listener late"]));
        assert_eq!(data["ops"]["act"], json!(ACT_OPS));
        assert_eq!(data["ops"]["native"], json!(NATIVE_OPS));
        h.send(r#"{"id":"2","op":"request_permissions"}"#);
        assert_eq!(
            h.reply().await["data"],
            json!({"accessibility": true, "screen_recording": false})
        );
        h.finish().await;
    }

    #[test]
    fn key_names_fold_aliases_keep_single_characters_and_refuse_unknown_names() {
        for (raw, canonical) in [
            ("Shift", "shift"),
            ("control", "ctrl"),
            ("cmd", "super"),
            ("Meta", "super"),
            ("option", "alt"),
            ("Enter", "return"),
            ("esc", "escape"),
            ("ArrowLeft", "left"),
            ("PageDown", "pagedown"),
            ("page_up", "pageup"),
            ("F5", "f5"),
            ("f24", "f24"),
            ("star", "asterisk"),
            (" ", "space"),
            (" tab ", "tab"),
            (" x ", "x"),
            ("a", "a"),
            ("A", "A"),
            ("*", "*"),
            ("é", "é"),
        ] {
            assert_eq!(canonical_key(raw).unwrap(), canonical, "{raw:?}");
        }
        for raw in [
            "", "  ", "f0", "f25", "f05", "f+5", "hyper", "ctrl+a", "\u{7}",
        ] {
            assert_eq!(
                canonical_key(raw).unwrap_err().code,
                code::INVALID_ARGUMENTS,
                "{raw:?}"
            );
        }
        assert_eq!(function_key_number("f12"), Some(12));
        assert_eq!(function_key_number("f"), None);
    }

    #[test]
    fn native_arguments_are_validated_before_anything_is_queued() {
        assert_eq!(
            native_call("keyboard_down", &json!({"key": "Control"})).unwrap(),
            NativeCall::KeyDown {
                key: "ctrl".to_owned()
            }
        );
        assert_eq!(
            native_call("keyboard_up", &json!({"key": "a", "code": 7})).unwrap(),
            NativeCall::KeyUp {
                key: "a".to_owned(),
                code: None
            },
            "a caller cannot choose the key code a release uses"
        );
        assert_eq!(
            native_call("maximize", &json!({"pid": 7, "window_id": 4194311})).unwrap(),
            NativeCall::Window {
                change: WindowChange::Maximize,
                pid: 7,
                window_id: 4194311
            }
        );
        for (op, args) in [
            ("keyboard_down", json!({})),
            ("keyboard_down", json!({"key": ""})),
            ("keyboard_up", json!({"key": 5})),
            ("keyboard_down", json!({"key": "hyper"})),
            ("minimize", json!({"window_id": 9})),
            ("minimize", json!({"pid": 0, "window_id": 9})),
            ("restore", json!({"pid": -1, "window_id": 9})),
            ("restore", json!({"pid": 7.5, "window_id": 9})),
            ("maximize", json!({"pid": 7, "window_id": "9"})),
            ("maximize", json!({"pid": 7, "window_id": 4294967296u64})),
            ("minimize", json!({"pid": 2147483648u64, "window_id": 9})),
        ] {
            assert_eq!(
                native_call(op, &args).unwrap_err().code,
                code::INVALID_ARGUMENTS,
                "{op} {args}"
            );
        }
    }

    #[test]
    fn native_receipts_read_like_cua_results_and_only_confirmed_carries_evidence() {
        let mut facts = Map::new();
        facts.insert("key".to_owned(), json!("shift"));
        let pressed = NativeReceipt {
            effect: NativeEffect::Confirmed("the X server reports keycode 50 down".to_owned()),
            summary: "shift is held down".to_owned(),
            facts,
            code: Some(50),
        };
        assert_eq!(
            native_data("keyboard_down", &pressed),
            json!({
                "structured": {"key": "shift", "op": "keyboard_down", "effect": "confirmed"},
                "action": {
                    "effect": "confirmed",
                    "route": "global_input",
                    "delivery": {"mode": "foreground"},
                    "summary": "shift is held down",
                    "evidence": [{"kind": "value_readback",
                                  "detail": "the X server reports keycode 50 down"}],
                },
                "text": "shift is held down",
                "is_error": false,
                "error_code": null,
                "degraded": false,
            })
        );
        let sent = NativeReceipt {
            effect: NativeEffect::Delivered,
            summary: "maximize sent".to_owned(),
            facts: Map::new(),
            code: None,
        };
        let data = native_data("maximize", &sent);
        assert_eq!(
            data["action"],
            json!({"effect": "delivered", "route": "system_api",
                   "delivery": {"mode": "not_applicable"}, "summary": "maximize sent"})
        );
        assert_eq!(
            data["structured"],
            json!({"op": "maximize", "effect": "delivered"})
        );
        let held = native_data("keyboard_down", &already_held("shift", Some(50)));
        assert_eq!(held["action"]["effect"], "unchanged");
        assert_eq!(held["action"]["delivery"]["mode"], "not_applicable");
        assert_eq!(held["structured"]["held"], true);
        assert!(held["action"].get("evidence").is_none());
    }

    #[tokio::test]
    async fn held_keys_and_buttons_are_released_most_recent_first_when_stdin_closes() {
        let mut h = Harness::start(None, Grace::default());
        for step in [
            r#"{"id":"1","op":"keyboard_down","args":{"key":"Control"}}"#,
            r#"{"id":"2","op":"mouse_button_down","args":{"pid":7,"window_id":9,"x":1,"y":2,"cursor_id":"agent"}}"#,
            r#"{"id":"3","op":"keyboard_down","args":{"key":"a"}}"#,
            r#"{"id":"4","op":"keyboard_up","args":{"key":"a"}}"#,
            r#"{"id":"5","op":"keyboard_down","args":{"key":"shift"}}"#,
        ] {
            assert_eq!(h.reply_to(step).await["ok"], true, "{step}");
        }
        let again = h
            .reply_to(r#"{"id":"6","op":"keyboard_down","args":{"key":"ctrl"}}"#)
            .await;
        assert_eq!(again["ok"], true);
        assert_eq!(
            again["data"]["action"]["effect"], "unchanged",
            "a held key is not pressed twice"
        );
        let desktop = h.finish().await;
        assert_eq!(
            desktop.dispatched(),
            [
                "keyboard_down ctrl",
                "mouse_button_down",
                "keyboard_down a",
                "keyboard_up a Some(97)",
                "keyboard_down shift",
                // Stdin EOF: the most recent press is released first.
                "keyboard_up shift Some(115)",
                "mouse_button_up",
                "keyboard_up ctrl Some(99)",
            ]
        );
        assert_eq!(
            desktop.calls_to("mouse_button_up"),
            [json!({"cursor_id": "agent"})]
        );
        assert_eq!(desktop.shutdowns(), 1);
    }

    #[tokio::test]
    async fn a_press_that_sent_nothing_is_not_held_but_one_with_an_unknown_effect_is() {
        let mut h = Harness::start(None, Grace::default());
        let refused = h
            .reply_to(r#"{"id":"1","op":"keyboard_down","args":{"key":"q"}}"#)
            .await;
        assert_eq!(id_and_code(&refused), ("1", code::INVALID_ARGUMENTS));
        let unknown = h
            .reply_to(r#"{"id":"2","op":"keyboard_down","args":{"key":"z"}}"#)
            .await;
        assert_eq!(id_and_code(&unknown), ("2", code::DRIVER_ERROR));
        let desktop = h.finish().await;
        assert_eq!(
            desktop.dispatched(),
            ["keyboard_down q", "keyboard_down z", "keyboard_up z None"],
            "only the press that may have landed is released, by name"
        );
    }

    #[tokio::test]
    async fn a_release_uses_the_key_code_of_this_sessions_press() {
        let mut h = Harness::start(None, Grace::default());
        for step in [
            r#"{"id":"1","op":"keyboard_down","args":{"key":"Alt"}}"#,
            r#"{"id":"2","op":"keyboard_up","args":{"key":"option"}}"#,
            r#"{"id":"3","op":"keyboard_up","args":{"key":"b"}}"#,
        ] {
            assert_eq!(h.reply_to(step).await["ok"], true, "{step}");
        }
        let expected = [
            NativeCall::KeyDown {
                key: "alt".to_owned(),
            },
            NativeCall::KeyUp {
                key: "alt".to_owned(),
                code: Some(97),
            },
            NativeCall::KeyUp {
                key: "b".to_owned(),
                code: None,
            },
        ];
        assert_eq!(h.desktop.natives(), expected);
        let desktop = h.finish().await;
        assert_eq!(
            desktop.natives(),
            expected,
            "nothing is held at the end, so nothing more is released"
        );
    }

    #[tokio::test]
    async fn native_ops_are_refused_without_dispatch_where_they_cannot_run() {
        let mut h = Harness::start(None, Grace::default());
        let missing_key = h
            .reply_to(r#"{"id":"1","op":"keyboard_down","args":{}}"#)
            .await;
        assert_eq!(id_and_code(&missing_key), ("1", code::INVALID_ARGUMENTS));
        let missing_window = h
            .reply_to(r#"{"id":"2","op":"restore","args":{"pid":7}}"#)
            .await;
        assert_eq!(id_and_code(&missing_window), ("2", code::INVALID_ARGUMENTS));
        h.desktop.turn_native_off("this is a Wayland session");
        for (id, op) in [
            ("3", "keyboard_down"),
            ("4", "keyboard_up"),
            ("5", "minimize"),
            ("6", "maximize"),
            ("7", "restore"),
        ] {
            let line = json!({"id": id, "op": op, "args": {"key": "a", "pid": 7, "window_id": 9}});
            let reply = h.reply_to(&line.to_string()).await;
            assert_eq!(id_and_code(&reply), (id, code::UNSUPPORTED_OP), "{op}");
            assert!(
                reply["error"]
                    .as_str()
                    .is_some_and(|error| error.contains("Wayland session")),
                "{reply}"
            );
        }
        assert!(h.desktop.dispatched().is_empty());
        let desktop = h.finish().await;
        assert!(desktop.natives().is_empty());
    }

    #[tokio::test]
    async fn window_states_wait_their_turn_in_the_act_lane() {
        let mut h = Harness::start(None, Grace::default());
        h.send(r#"{"id":"1","op":"click","args":{"label":"click","hold":"click"}}"#);
        assert_eq!(h.started().await, "click");
        h.send(r#"{"id":"2","op":"minimize","args":{"pid":7,"window_id":9}}"#);
        h.send(r#"{"id":"3","op":"list_windows","args":{"label":"read"}}"#);
        assert_eq!(
            h.started().await,
            "read",
            "reads still overlap the running act"
        );
        assert_eq!(h.reply().await["id"], "3");
        h.desktop.release("click");
        assert_eq!(h.reply().await["id"], "1");
        assert_eq!(h.started().await, "minimize 7:9");
        let minimized = h.reply().await;
        assert_eq!(minimized["id"], "2");
        assert_eq!(minimized["data"]["action"]["route"], "system_api");
        assert_eq!(minimized["data"]["structured"]["effect"], "delivered");
        assert_eq!(
            h.desktop.natives(),
            [NativeCall::Window {
                change: WindowChange::Minimize,
                pid: 7,
                window_id: 9
            }]
        );
        h.finish().await;
    }

    #[tokio::test]
    async fn a_cancelled_key_press_is_never_sent_or_released() {
        let mut h = Harness::start(None, Grace::default());
        h.send(r#"{"id":"1","op":"click","args":{"label":"click","hold":"click"}}"#);
        assert_eq!(h.started().await, "click");
        h.send(r#"{"id":"2","op":"keyboard_down","args":{"key":"shift"}}"#);
        h.send(r#"{"id":"3","op":"cancel","args":{"id":"2"}}"#);
        assert_eq!(id_and_code(&h.reply().await), ("2", code::NOT_DISPATCHED));
        assert_eq!(h.reply().await["data"]["state"], "queued");
        h.desktop.release("click");
        assert_eq!(h.reply().await["id"], "1");
        let desktop = h.finish().await;
        assert_eq!(desktop.dispatched(), ["click"]);
    }
}
