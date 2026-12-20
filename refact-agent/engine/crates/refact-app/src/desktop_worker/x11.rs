//! The worker's own operations on a Linux X11 desktop: physical keys held across requests,
//! pressed and released through XTEST, and EWMH window states (minimize, maximize, restore).
//!
//! Every call opens a short-lived connection inside the worker process, so the engine never
//! talks to the X server. Each request is sent at most once. A failure before the first input
//! request is `not_dispatched`; a later one is `driver_error`, because the input may have landed.
//! `confirmed` rests on a read-back after sending: the core keymap for keys, the window
//! manager's `_NET_WM_STATE` and ICCCM `WM_STATE` for windows. Without that proof an operation
//! that sent input reports `delivered`.

use std::fmt::Display;
use std::thread::sleep;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use x11rb::connection::{Connection as _, RequestConnection as _};
use x11rb::errors::ReplyError;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageEvent, ConnectionExt as _, EventMask, Window, KEY_PRESS_EVENT,
    KEY_RELEASE_EVENT,
};
use x11rb::protocol::xtest::{self, ConnectionExt as _};
use x11rb::rust_connection::RustConnection;

use super::{code, Failure, NativeCall, NativeEffect, NativeReceipt, WindowChange};

/// How long a window state change may take to show in the window manager's properties.
const CONFIRM_WITHIN: Duration = Duration::from_millis(750);
const CONFIRM_POLL: Duration = Duration::from_millis(25);
/// ICCCM `WM_STATE` value of an iconified (minimized) window.
const ICONIC_STATE: u32 = 3;
/// `_NET_WM_STATE` client message actions.
const NET_WM_STATE_REMOVE: u32 = 0;
const NET_WM_STATE_ADD: u32 = 1;
/// EWMH source indication of a pager or tool acting for the user, as Cua's activation sends.
const SOURCE_USER: u32 = 2;

/// Why held keys and window states cannot run in this session, or `None` when they may. Reads
/// Cua's session classification and the environment; opens no connection.
pub(super) fn unavailable() -> Option<String> {
    if platform_linux::desktop::desktop() != platform_linux::desktop::Desktop::X11 {
        return Some(
            "this is a Wayland session; held keys and window states need an X11 session".to_owned(),
        );
    }
    if std::env::var_os("DISPLAY").is_none_or(|display| display.is_empty()) {
        return Some("no X11 DISPLAY is set".to_owned());
    }
    None
}

/// Runs one native call against the X server. Blocks: call it off the async runtime.
pub(super) fn run(call: NativeCall) -> Result<NativeReceipt, Failure> {
    match call {
        NativeCall::KeyDown {
            key,
        } => key_down(&key),
        NativeCall::KeyUp {
            key,
            code,
        } => key_up(&key, code),
        NativeCall::Window {
            change,
            pid,
            window_id,
        } => change_window(change, pid, window_id),
    }
}

/// A failure before any input request was written: nothing reached the desktop.
fn before_input(error: impl Display) -> Failure {
    Failure::new(
        code::NOT_DISPATCHED,
        format!("the X server could not be queried, so nothing was sent: {error}"),
    )
}

/// A failure after an input request was written: the input may have been delivered.
fn after_input(error: impl Display) -> Failure {
    Failure::new(
        code::DRIVER_ERROR,
        format!(
            "the X server connection failed after input was sent; its effect is unknown: {error}"
        ),
    )
}

fn invalid(message: String) -> Failure {
    Failure::new(code::INVALID_ARGUMENTS, message)
}

fn unsupported(message: impl Into<String>) -> Failure {
    Failure::new(code::UNSUPPORTED_OP, message)
}

fn stale(message: String) -> Failure {
    Failure::new(code::STALE_TARGET, message)
}

/// One short-lived connection to the default X display.
struct Display11 {
    conn: RustConnection,
    root: Window,
}

impl Display11 {
    fn open() -> Result<Self, Failure> {
        let (conn, screen) = RustConnection::connect(None).map_err(|error| {
            Failure::new(
                code::NOT_DISPATCHED,
                format!(
                    "cannot connect to the X server (DISPLAY={:?}), so nothing was sent: {error}",
                    std::env::var("DISPLAY").ok()
                ),
            )
        })?;
        let root = conn
            .setup()
            .roots
            .get(screen)
            .map(|screen| screen.root)
            .ok_or_else(|| before_input(format!("the X server has no screen {screen}")))?;
        Ok(Self {
            conn,
            root,
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Keys
// ---------------------------------------------------------------------------------------------

fn key_down(key: &str) -> Result<NativeReceipt, Failure> {
    let keysym = keysym(key).ok_or_else(|| invalid(format!("unknown key {key:?}")))?;
    let display = Display11::open()?;
    require_xtest(&display)?;
    let keycode = keycode_for(&display, key, keysym)?;
    let before = key_is_down(&display, keycode).map_err(before_input)?;
    display
        .conn
        .xtest_fake_input(KEY_PRESS_EVENT, keycode, 0, x11rb::NONE, 0, 0, 0)
        .map_err(after_input)?;
    let down = key_is_down(&display, keycode).map_err(after_input)?;
    let (effect, summary) = if down && !before {
        (
            NativeEffect::Confirmed(format!("the X server reports keycode {keycode} down")),
            format!("{key} is held down"),
        )
    } else if down {
        (
            NativeEffect::Delivered,
            format!("pressed {key}; it was already down, possibly on another input device"),
        )
    } else {
        (
            NativeEffect::Delivered,
            format!("pressed {key}, but the X server does not report it down"),
        )
    };
    Ok(NativeReceipt {
        effect,
        summary,
        facts: key_facts(key, keycode, true, down),
        code: Some(u32::from(keycode)),
    })
}

/// Releases `key`: the keycode this worker pressed when `pressed` is known, else the keycode the
/// current keymap gives the key. A key the server does not report down needs no release.
fn key_up(key: &str, pressed: Option<u32>) -> Result<NativeReceipt, Failure> {
    let display = Display11::open()?;
    require_xtest(&display)?;
    let keycode = match pressed.and_then(|code| u8::try_from(code).ok()) {
        Some(keycode) => keycode,
        None => {
            let keysym = keysym(key).ok_or_else(|| invalid(format!("unknown key {key:?}")))?;
            keycode_for(&display, key, keysym)?
        }
    };
    if !key_is_down(&display, keycode).map_err(before_input)? {
        return Ok(NativeReceipt {
            effect: NativeEffect::Unchanged,
            summary: format!("{key} is not down; nothing was sent"),
            facts: key_facts(key, keycode, false, false),
            code: None,
        });
    }
    display
        .conn
        .xtest_fake_input(KEY_RELEASE_EVENT, keycode, 0, x11rb::NONE, 0, 0, 0)
        .map_err(after_input)?;
    let down = key_is_down(&display, keycode).map_err(after_input)?;
    let (effect, summary) = if down {
        (
            NativeEffect::Delivered,
            format!("released {key}; it is still down, possibly on another input device"),
        )
    } else {
        (
            NativeEffect::Confirmed(format!("the X server reports keycode {keycode} up")),
            format!("{key} is released"),
        )
    };
    Ok(NativeReceipt {
        effect,
        summary,
        facts: key_facts(key, keycode, false, down),
        code: None,
    })
}

fn key_facts(key: &str, keycode: u8, held: bool, down: bool) -> Map<String, Value> {
    let mut facts = Map::new();
    facts.insert("key".to_owned(), json!(key));
    facts.insert("keycode".to_owned(), json!(keycode));
    facts.insert("held".to_owned(), json!(held));
    facts.insert("down".to_owned(), json!(down));
    facts
}

fn require_xtest(display: &Display11) -> Result<(), Failure> {
    match display
        .conn
        .extension_information(xtest::X11_EXTENSION_NAME)
    {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err(unsupported(
            "the X server has no XTEST extension, so keys cannot be pressed or held",
        )),
        Err(error) => Err(before_input(error)),
    }
}

/// Whether the core keyboard reports `keycode` down. The reply is also the round trip that makes
/// the server process every earlier request before this short-lived connection closes.
fn key_is_down(display: &Display11, keycode: u8) -> Result<bool, ReplyError> {
    let keys = display.conn.query_keymap()?.reply()?.keys;
    Ok(bit(&keys, keycode))
}

fn bit(keys: &[u8; 32], keycode: u8) -> bool {
    keys[usize::from(keycode / 8)] & (1 << (keycode % 8)) != 0
}

/// The keycode whose unshifted symbol is `keysym` in the current keyboard mapping.
fn keycode_for(display: &Display11, key: &str, keysym: u32) -> Result<u8, Failure> {
    let setup = display.conn.setup();
    let first = setup.min_keycode;
    let count = setup.max_keycode.saturating_sub(first).saturating_add(1);
    let mapping = display
        .conn
        .get_keyboard_mapping(first, count)
        .map_err(before_input)?
        .reply()
        .map_err(before_input)?;
    match place(first, mapping.keysyms_per_keycode, &mapping.keysyms, keysym) {
        Some(Placement::Base(keycode)) => Ok(keycode),
        Some(Placement::Shifted {
            base, ..
        }) => Err(invalid(format!(
            "{key:?} is the shifted symbol of its key in the current keyboard layout; hold shift \
             and the key {} instead",
            base_label(base)
        ))),
        None => Err(invalid(format!(
            "{key:?} is not on the current X keyboard map"
        ))),
    }
}

fn base_label(base: Option<u32>) -> String {
    match base
        .and_then(char::from_u32)
        .filter(|c| (' '..='~').contains(c))
    {
        Some(c) => format!("{c:?}"),
        None => "that carries it".to_owned(),
    }
}

/// X keysyms of the named keys in [`super::KEY_NAMES`]: Cua's Linux key vocabulary.
fn named_keysym(name: &str) -> Option<u32> {
    Some(match name {
        "shift" => 0xFFE1,
        "ctrl" => 0xFFE3,
        "alt" => 0xFFE9,
        "super" => 0xFFEB,
        "capslock" => 0xFFE5,
        "numlock" => 0xFF7F,
        "return" => 0xFF0D,
        "tab" => 0xFF09,
        "escape" => 0xFF1B,
        "space" => 0x20,
        "backspace" => 0xFF08,
        "delete" => 0xFFFF,
        "insert" => 0xFF63,
        "home" => 0xFF50,
        "end" => 0xFF57,
        "pageup" => 0xFF55,
        "pagedown" => 0xFF56,
        "up" => 0xFF52,
        "down" => 0xFF54,
        "left" => 0xFF51,
        "right" => 0xFF53,
        "plus" => 0x2B,
        "minus" => 0x2D,
        "equal" => 0x3D,
        "asterisk" => 0x2A,
        "slash" => 0x2F,
        "backslash" => 0x5C,
        "period" => 0x2E,
        "comma" => 0x2C,
        "semicolon" => 0x3B,
        "colon" => 0x3A,
        "underscore" => 0x5F,
        "parenleft" => 0x28,
        "parenright" => 0x29,
        _ => return None,
    })
}

/// The X keysym of a canonical key name (see [`super::canonical_key`]).
fn keysym(key: &str) -> Option<u32> {
    if let Some(keysym) = named_keysym(key) {
        return Some(keysym);
    }
    if let Some(number) = super::function_key_number(key) {
        // F1 is 0xFFBE, F24 0xFFD5.
        return Some(0xFFBE + u32::from(number) - 1);
    }
    let mut chars = key.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => char_keysym(c),
        _ => None,
    }
}

/// Latin-1 characters are their own keysyms; others use X's Unicode keysym range.
fn char_keysym(c: char) -> Option<u32> {
    let point = u32::from(c);
    match point {
        0x20..=0x7E | 0xA0..=0xFF => Some(point),
        0x100..=0x10_FFFF => Some(0x0100_0000 | point),
        _ => None,
    }
}

/// Where a keysym sits in the core keyboard mapping, first layout group only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Placement {
    /// The unshifted symbol of `keycode`: pressing it alone produces the keysym.
    Base(u8),
    /// Only the shifted symbol of `keycode`, whose unshifted symbol is `base`.
    Shifted { keycode: u8, base: Option<u32> },
}

/// Finds `keysym` in a `GetKeyboardMapping` reply that starts at `first_keycode`. An unshifted
/// match anywhere wins over a shifted one.
fn place(first_keycode: u8, per_keycode: u8, keysyms: &[u32], keysym: u32) -> Option<Placement> {
    let per_keycode = usize::from(per_keycode);
    if per_keycode == 0 {
        return None;
    }
    let mut shifted = None;
    for (index, symbols) in keysyms.chunks(per_keycode).enumerate() {
        let Ok(keycode) = u8::try_from(usize::from(first_keycode) + index) else {
            break;
        };
        let (base, shift) = levels(symbols);
        if base == Some(keysym) {
            return Some(Placement::Base(keycode));
        }
        if shifted.is_none() && shift == Some(keysym) {
            shifted = Some(Placement::Shifted {
                keycode,
                base,
            });
        }
    }
    shifted
}

/// The unshifted and shifted symbols of one keycode in the first group, with the core protocol's
/// rule for a missing shifted symbol: it repeats the unshifted one, except that a lone letter
/// stands for its lower case unshifted and its upper case shifted.
fn levels(symbols: &[u32]) -> (Option<u32>, Option<u32>) {
    let symbol = |index: usize| symbols.get(index).copied().filter(|keysym| *keysym != 0);
    match (symbol(0), symbol(1)) {
        (Some(only), None) if lower(only) != upper(only) => (Some(lower(only)), Some(upper(only))),
        (Some(only), None) => (Some(only), Some(only)),
        levels => levels,
    }
}

fn lower(keysym: u32) -> u32 {
    match keysym {
        0x41..=0x5A | 0xC0..=0xD6 | 0xD8..=0xDE => keysym + 0x20,
        _ => keysym,
    }
}

fn upper(keysym: u32) -> u32 {
    match keysym {
        0x61..=0x7A | 0xE0..=0xF6 | 0xF8..=0xFE => keysym - 0x20,
        _ => keysym,
    }
}

// ---------------------------------------------------------------------------------------------
// Window states
// ---------------------------------------------------------------------------------------------

/// The atoms the window operations use, looked up without creating them: 0 means the server
/// never interned the name, so no window manager uses it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Atoms {
    supporting_wm_check: Atom,
    supported: Atom,
    client_list: Atom,
    active_window: Atom,
    net_wm_state: Atom,
    hidden: Atom,
    maximized_vert: Atom,
    maximized_horz: Atom,
    fullscreen: Atom,
    /// ICCCM `WM_STATE`.
    wm_state: Atom,
    /// ICCCM `WM_CHANGE_STATE`.
    wm_change_state: Atom,
}

const ATOM_NAMES: [&str; 11] = [
    "_NET_SUPPORTING_WM_CHECK",
    "_NET_SUPPORTED",
    "_NET_CLIENT_LIST",
    "_NET_ACTIVE_WINDOW",
    "_NET_WM_STATE",
    "_NET_WM_STATE_HIDDEN",
    "_NET_WM_STATE_MAXIMIZED_VERT",
    "_NET_WM_STATE_MAXIMIZED_HORZ",
    "_NET_WM_STATE_FULLSCREEN",
    "WM_STATE",
    "WM_CHANGE_STATE",
];

impl Atoms {
    fn lookup(conn: &RustConnection) -> Result<Self, Failure> {
        let cookies = ATOM_NAMES
            .iter()
            .map(|name| conn.intern_atom(true, name.as_bytes()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(before_input)?;
        let mut atoms: [Atom; 11] = [0; 11];
        for (slot, cookie) in atoms.iter_mut().zip(cookies) {
            *slot = cookie.reply().map_err(before_input)?.atom;
        }
        // In the order of `ATOM_NAMES`.
        Ok(Self {
            supporting_wm_check: atoms[0],
            supported: atoms[1],
            client_list: atoms[2],
            active_window: atoms[3],
            net_wm_state: atoms[4],
            hidden: atoms[5],
            maximized_vert: atoms[6],
            maximized_horz: atoms[7],
            fullscreen: atoms[8],
            wm_state: atoms[9],
            wm_change_state: atoms[10],
        })
    }
}

/// A window's state as the window manager publishes it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct WindowState {
    /// `_NET_WM_STATE` has `_NET_WM_STATE_HIDDEN`.
    hidden: bool,
    /// ICCCM `WM_STATE` is IconicState.
    iconic: bool,
    maximized_vert: bool,
    maximized_horz: bool,
    fullscreen: bool,
}

impl WindowState {
    fn from_properties(net_wm_state: &[Atom], wm_state: Option<u32>, atoms: &Atoms) -> Self {
        let has = |atom: Atom| atom != 0 && net_wm_state.contains(&atom);
        Self {
            hidden: has(atoms.hidden),
            iconic: wm_state == Some(ICONIC_STATE),
            maximized_vert: has(atoms.maximized_vert),
            maximized_horz: has(atoms.maximized_horz),
            fullscreen: has(atoms.fullscreen),
        }
    }

    fn minimized(&self) -> bool {
        self.hidden || self.iconic
    }

    fn maximized(&self) -> bool {
        self.maximized_vert && self.maximized_horz
    }

    fn json(&self) -> Value {
        json!({
            "minimized": self.minimized(),
            "maximized": self.maximized(),
            "maximized_vert": self.maximized_vert,
            "maximized_horz": self.maximized_horz,
            "fullscreen": self.fullscreen,
        })
    }
}

/// One message toward a window state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// ICCCM `WM_CHANGE_STATE` IconicState.
    Iconify,
    /// EWMH activation, which de-iconifies the window and moves focus to it.
    Activate,
    /// `_NET_WM_STATE` add both maximized states.
    AddMaximized,
    /// `_NET_WM_STATE` remove both maximized states.
    RemoveMaximized,
}

impl Step {
    fn name(self) -> &'static str {
        match self {
            Self::Iconify => "iconify",
            Self::Activate => "activate",
            Self::AddMaximized => "add_maximized",
            Self::RemoveMaximized => "remove_maximized",
        }
    }
}

/// The messages that take a window in `state` to `change`, in sending order. Empty exactly when
/// the state already holds ([`reached`]). Fullscreen is never touched.
fn plan(change: WindowChange, state: &WindowState) -> Vec<Step> {
    let mut steps = Vec::new();
    match change {
        WindowChange::Minimize => {
            if !state.minimized() {
                steps.push(Step::Iconify);
            }
        }
        WindowChange::Maximize => {
            if state.minimized() {
                steps.push(Step::Activate);
            }
            if !state.maximized() {
                steps.push(Step::AddMaximized);
            }
        }
        WindowChange::Restore => {
            if state.minimized() {
                steps.push(Step::Activate);
            }
            if state.maximized_vert || state.maximized_horz {
                steps.push(Step::RemoveMaximized);
            }
        }
    }
    steps
}

/// Whether `state` is what `change` asks for.
fn reached(change: WindowChange, state: &WindowState) -> bool {
    match change {
        WindowChange::Minimize => state.minimized(),
        WindowChange::Maximize => state.maximized() && !state.minimized(),
        WindowChange::Restore => {
            !state.minimized() && !state.maximized_vert && !state.maximized_horz
        }
    }
}

/// What `steps` need from the window manager, by name, each listed once: their atoms in
/// `_NET_SUPPORTED`, and for iconifying a `WM_CHANGE_STATE` atom known to the server.
fn missing_support(steps: &[Step], atoms: &Atoms, supported: &[Atom]) -> Vec<&'static str> {
    let mut missing = Vec::new();
    for step in steps {
        let needs: Vec<(&'static str, Atom)> = match step {
            Step::Iconify => vec![
                ("_NET_WM_STATE", atoms.net_wm_state),
                ("_NET_WM_STATE_HIDDEN", atoms.hidden),
            ],
            Step::Activate => vec![("_NET_ACTIVE_WINDOW", atoms.active_window)],
            Step::AddMaximized | Step::RemoveMaximized => vec![
                ("_NET_WM_STATE", atoms.net_wm_state),
                ("_NET_WM_STATE_MAXIMIZED_VERT", atoms.maximized_vert),
                ("_NET_WM_STATE_MAXIMIZED_HORZ", atoms.maximized_horz),
            ],
        };
        if *step == Step::Iconify
            && atoms.wm_change_state == 0
            && !missing.contains(&"WM_CHANGE_STATE")
        {
            missing.push("WM_CHANGE_STATE");
        }
        for (name, atom) in needs {
            if (atom == 0 || !supported.contains(&atom)) && !missing.contains(&name) {
                missing.push(name);
            }
        }
    }
    missing
}

/// ICCCM 4.1.4: asks the window manager to iconify `window`, as `XIconifyWindow` does.
fn iconify_message(window: Window, wm_change_state: Atom) -> ClientMessageEvent {
    ClientMessageEvent::new(32, window, wm_change_state, [ICONIC_STATE, 0, 0, 0, 0])
}

/// EWMH `_NET_WM_STATE`: adds or removes both maximized states of `window` in one request.
fn maximize_message(window: Window, atoms: &Atoms, action: u32) -> ClientMessageEvent {
    ClientMessageEvent::new(
        32,
        window,
        atoms.net_wm_state,
        [
            action,
            atoms.maximized_vert,
            atoms.maximized_horz,
            SOURCE_USER,
            0,
        ],
    )
}

/// The 32-bit values of `property` on `window`; empty when it is absent.
fn values32(
    conn: &RustConnection,
    window: Window,
    property: Atom,
    kind: impl Into<Atom>,
) -> Result<Vec<u32>, ReplyError> {
    if property == 0 {
        return Ok(Vec::new());
    }
    let reply = conn
        .get_property(false, window, property, kind, 0, 4096)?
        .reply()?;
    Ok(reply
        .value32()
        .map(|values| values.collect::<Vec<u32>>())
        .unwrap_or_default())
}

/// The window named by `_NET_SUPPORTING_WM_CHECK` on `window`; `None` when absent or when
/// `window` no longer exists.
fn check_window(
    conn: &RustConnection,
    window: Window,
    atoms: &Atoms,
) -> Result<Option<Window>, Failure> {
    match values32(conn, window, atoms.supporting_wm_check, AtomEnum::WINDOW) {
        Ok(values) => Ok(values.first().copied().filter(|window| *window != 0)),
        Err(ReplyError::X11Error(_)) => Ok(None),
        Err(error) => Err(before_input(error)),
    }
}

/// Whether an EWMH window manager runs: the root's `_NET_SUPPORTING_WM_CHECK` names a window
/// whose own property names itself, which a property left behind by a dead manager does not.
fn window_manager_runs(display: &Display11, atoms: &Atoms) -> Result<bool, Failure> {
    let Some(check) = check_window(&display.conn, display.root, atoms)? else {
        return Ok(false);
    };
    Ok(check_window(&display.conn, check, atoms)? == Some(check))
}

/// The target must exist, be a top-level client the window manager manages and belong to `pid`.
fn verify_target(
    display: &Display11,
    atoms: &Atoms,
    pid: u32,
    window: Window,
) -> Result<(), Failure> {
    match display
        .conn
        .get_window_attributes(window)
        .map_err(before_input)?
        .reply()
    {
        Ok(_) => {}
        Err(ReplyError::X11Error(_)) => {
            return Err(stale(format!("window {window} no longer exists")))
        }
        Err(error) => return Err(before_input(error)),
    }
    let clients = values32(
        &display.conn,
        display.root,
        atoms.client_list,
        AtomEnum::WINDOW,
    )
    .map_err(before_input)?;
    if !clients.contains(&window) {
        return Err(stale(format!(
            "window {window} is not a top-level window the window manager manages"
        )));
    }
    // Cua's own owner check for window targets; it fails closed when the owner is unproven.
    if !platform_linux::x11::window_belongs_to_pid(u64::from(window), pid) {
        return Err(stale(format!(
            "window {window} does not belong to pid {pid}"
        )));
    }
    Ok(())
}

fn read_state(
    display: &Display11,
    atoms: &Atoms,
    window: Window,
) -> Result<WindowState, ReplyError> {
    let net_wm_state = values32(&display.conn, window, atoms.net_wm_state, AtomEnum::ATOM)?;
    let wm_state = values32(&display.conn, window, atoms.wm_state, atoms.wm_state)?;
    Ok(WindowState::from_properties(
        &net_wm_state,
        wm_state.first().copied(),
        atoms,
    ))
}

/// Sends one step. `sent` says whether an earlier step already reached the server, which makes
/// any failure an unknown effect.
fn send_step(
    display: &Display11,
    atoms: &Atoms,
    window: Window,
    step: Step,
    sent: bool,
) -> Result<(), Failure> {
    let message = match step {
        Step::Activate => {
            // Cua's persistent activation, the `bring_to_front` path: `_NET_ACTIVE_WINDOW` with
            // the server time so focus-stealing prevention honours it, then input focus. It fails
            // only when it cannot open the display, before sending anything.
            return platform_linux::input::x11_activate_window_persistent(u64::from(window))
                .map(|_| ())
                .map_err(|error| {
                    if sent {
                        after_input(format!("{error:#}"))
                    } else {
                        before_input(format!("{error:#}"))
                    }
                });
        }
        Step::Iconify => iconify_message(window, atoms.wm_change_state),
        Step::AddMaximized => maximize_message(window, atoms, NET_WM_STATE_ADD),
        Step::RemoveMaximized => maximize_message(window, atoms, NET_WM_STATE_REMOVE),
    };
    display
        .conn
        .send_event(
            false,
            display.root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            message,
        )
        .map_err(after_input)?;
    display.conn.flush().map_err(after_input)?;
    Ok(())
}

fn target_words(change: WindowChange) -> &'static str {
    match change {
        WindowChange::Minimize => "minimized",
        WindowChange::Maximize => "maximized",
        WindowChange::Restore => "restored (neither minimized nor maximized)",
    }
}

/// The read-back a confirmed change rests on.
fn evidence(change: WindowChange, state: &WindowState) -> String {
    match change {
        WindowChange::Minimize if state.iconic => "WM_STATE is IconicState".to_owned(),
        WindowChange::Minimize => "_NET_WM_STATE has _NET_WM_STATE_HIDDEN".to_owned(),
        WindowChange::Maximize => {
            "_NET_WM_STATE has _NET_WM_STATE_MAXIMIZED_VERT and _NET_WM_STATE_MAXIMIZED_HORZ"
                .to_owned()
        }
        WindowChange::Restore => "_NET_WM_STATE has neither maximized state nor \
                                  _NET_WM_STATE_HIDDEN, and WM_STATE is not IconicState"
            .to_owned(),
    }
}

fn window_receipt(
    pid: u32,
    window: Window,
    before: &WindowState,
    state: &WindowState,
    sent: &[Step],
    effect: NativeEffect,
    summary: String,
) -> NativeReceipt {
    let mut facts = Map::new();
    facts.insert("pid".to_owned(), json!(pid));
    facts.insert("window_id".to_owned(), json!(window));
    facts.insert("before".to_owned(), before.json());
    facts.insert("state".to_owned(), state.json());
    let sent: Vec<&str> = sent.iter().map(|step| step.name()).collect();
    facts.insert("sent".to_owned(), json!(sent));
    NativeReceipt {
        effect,
        summary,
        facts,
        code: None,
    }
}

fn change_window(change: WindowChange, pid: u32, window: Window) -> Result<NativeReceipt, Failure> {
    let display = Display11::open()?;
    let atoms = Atoms::lookup(&display.conn)?;
    if !window_manager_runs(&display, &atoms)? {
        return Err(unsupported("no EWMH window manager runs on this X display"));
    }
    verify_target(&display, &atoms, pid, window)?;
    let before = read_state(&display, &atoms, window).map_err(|error| match error {
        ReplyError::X11Error(_) => stale(format!("window {window} no longer exists")),
        error => before_input(error),
    })?;
    let steps = plan(change, &before);
    if steps.is_empty() {
        let summary = format!(
            "window {window} is already {}; nothing was sent",
            target_words(change)
        );
        return Ok(window_receipt(
            pid,
            window,
            &before,
            &before,
            &[],
            NativeEffect::Unchanged,
            summary,
        ));
    }
    let supported = values32(&display.conn, display.root, atoms.supported, AtomEnum::ATOM)
        .map_err(before_input)?;
    let missing = missing_support(&steps, &atoms, &supported);
    if !missing.is_empty() {
        return Err(unsupported(format!(
            "the window manager cannot {} this window: it does not support {}",
            change.op(),
            missing.join(", ")
        )));
    }
    let mut sent = false;
    for step in &steps {
        send_step(&display, &atoms, window, *step, sent)?;
        sent = true;
    }
    // The window manager acts asynchronously; its published state is the proof.
    let deadline = Instant::now() + CONFIRM_WITHIN;
    let mut state = before;
    loop {
        match read_state(&display, &atoms, window) {
            Ok(now) => state = now,
            // The window closed or the connection failed: the result cannot be observed.
            Err(_) => break,
        }
        if reached(change, &state) {
            let summary = format!("window {window} is {}", target_words(change));
            let effect = NativeEffect::Confirmed(evidence(change, &state));
            return Ok(window_receipt(
                pid, window, &before, &state, &steps, effect, summary,
            ));
        }
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        sleep(CONFIRM_POLL.min(deadline.saturating_duration_since(now)));
    }
    let summary = format!(
        "asked the window manager to {} window {window}; it has not shown the window {} yet",
        change.op(),
        target_words(change)
    );
    Ok(window_receipt(
        pid,
        window,
        &before,
        &state,
        &steps,
        NativeEffect::Delivered,
        summary,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn atoms() -> Atoms {
        Atoms {
            supporting_wm_check: 1,
            supported: 2,
            client_list: 3,
            active_window: 4,
            net_wm_state: 5,
            hidden: 6,
            maximized_vert: 7,
            maximized_horz: 8,
            fullscreen: 9,
            wm_state: 10,
            wm_change_state: 11,
        }
    }

    fn every_state() -> Vec<WindowState> {
        (0..32u8)
            .map(|bits| WindowState {
                hidden: bits & 1 != 0,
                iconic: bits & 2 != 0,
                maximized_vert: bits & 4 != 0,
                maximized_horz: bits & 8 != 0,
                fullscreen: bits & 16 != 0,
            })
            .collect()
    }

    #[test]
    fn every_key_name_has_a_keysym_from_cuas_vocabulary() {
        for name in super::super::KEY_NAMES {
            assert!(keysym(name).is_some(), "{name}");
        }
        for number in 1..=24u8 {
            assert_eq!(
                keysym(&format!("f{number}")),
                Some(0xFFBE + u32::from(number) - 1)
            );
        }
        for (key, expected) in [
            ("return", 0xFF0D),
            ("escape", 0xFF1B),
            ("super", 0xFFEB),
            ("ctrl", 0xFFE3),
            ("shift", 0xFFE1),
            ("space", 0x20),
            ("f12", 0xFFC9),
            ("a", 0x61),
            ("A", 0x41),
            ("é", 0xE9),
            ("Ж", 0x0100_0416),
        ] {
            assert_eq!(keysym(key), Some(expected), "{key}");
        }
        for unknown in ["f25", "hyper", "ab", ""] {
            assert_eq!(keysym(unknown), None, "{unknown:?}");
        }
    }

    #[test]
    fn the_unshifted_symbol_wins_and_a_shifted_one_names_its_key() {
        let mapping = [
            0x31, 0x21, 0, 0, // 10: 1 !
            0x61, 0x41, 0, 0, // 11: a A
            0xFFE1, 0, 0, 0, // 12: Shift_L
            0x42, 0, 0, 0, // 13: a lone B stands for b and B
            0x38, 0x2A, 0, 0, // 14: 8 *
            0, 0, 0x6C1, 0x6E1, // 15: second layout group only
        ];
        assert_eq!(place(10, 4, &mapping, 0x61), Some(Placement::Base(11)));
        assert_eq!(place(10, 4, &mapping, 0xFFE1), Some(Placement::Base(12)));
        assert_eq!(place(10, 4, &mapping, 0x62), Some(Placement::Base(13)));
        assert_eq!(
            place(10, 4, &mapping, 0x42),
            Some(Placement::Shifted {
                keycode: 13,
                base: Some(0x62)
            })
        );
        assert_eq!(
            place(10, 4, &mapping, 0x2A),
            Some(Placement::Shifted {
                keycode: 14,
                base: Some(0x38)
            })
        );
        assert_eq!(place(10, 4, &mapping, 0x6C1), None);
        assert_eq!(place(10, 4, &mapping, 0x7A), None);
        assert_eq!(place(10, 0, &mapping, 0x61), None);
        // A later unshifted match beats an earlier shifted one: 1 * then * alone.
        let azerty = [0x31, 0x2A, 0x2A, 0];
        assert_eq!(place(10, 2, &azerty, 0x2A), Some(Placement::Base(11)));
        assert_eq!(base_label(Some(0x38)), "'8'");
        assert_eq!(base_label(Some(0xFFE1)), "that carries it");
    }

    #[test]
    fn keymap_bits_address_keycodes() {
        let mut keys = [0u8; 32];
        keys[6] = 0b0000_0100;
        keys[31] = 0b1000_0000;
        assert!(bit(&keys, 50));
        assert!(!bit(&keys, 49) && !bit(&keys, 51));
        assert!(bit(&keys, 255));
        assert!(!bit(&keys, 8));
    }

    #[test]
    fn a_plan_sends_only_what_the_state_lacks_and_is_empty_exactly_when_the_target_holds() {
        let changes = [
            WindowChange::Minimize,
            WindowChange::Maximize,
            WindowChange::Restore,
        ];
        for state in every_state() {
            for change in changes {
                let steps = plan(change, &state);
                assert_eq!(
                    steps.is_empty(),
                    reached(change, &state),
                    "{change:?} {state:?}"
                );
                assert_eq!(
                    steps.contains(&Step::Activate),
                    state.minimized() && change != WindowChange::Minimize,
                    "{change:?} {state:?}"
                );
            }
        }
        let normal = WindowState::default();
        assert_eq!(plan(WindowChange::Minimize, &normal), [Step::Iconify]);
        assert_eq!(plan(WindowChange::Maximize, &normal), [Step::AddMaximized]);
        assert!(plan(WindowChange::Restore, &normal).is_empty());
        let half = WindowState {
            maximized_horz: true,
            ..normal
        };
        assert_eq!(plan(WindowChange::Maximize, &half), [Step::AddMaximized]);
        assert_eq!(plan(WindowChange::Restore, &half), [Step::RemoveMaximized]);
        let minimized_maximized = WindowState {
            iconic: true,
            maximized_vert: true,
            maximized_horz: true,
            ..normal
        };
        assert_eq!(
            plan(WindowChange::Maximize, &minimized_maximized),
            [Step::Activate]
        );
        assert_eq!(
            plan(WindowChange::Restore, &minimized_maximized),
            [Step::Activate, Step::RemoveMaximized]
        );
        assert!(plan(WindowChange::Minimize, &minimized_maximized).is_empty());
        let fullscreen = WindowState {
            fullscreen: true,
            ..normal
        };
        assert!(
            plan(WindowChange::Restore, &fullscreen).is_empty(),
            "fullscreen is left alone"
        );
    }

    #[test]
    fn window_state_reads_the_ewmh_atoms_and_the_icccm_state() {
        let atoms = atoms();
        assert_eq!(
            WindowState::from_properties(&[7, 8, 99], Some(1), &atoms),
            WindowState {
                maximized_vert: true,
                maximized_horz: true,
                ..WindowState::default()
            }
        );
        let hidden = WindowState::from_properties(&[6], None, &atoms);
        assert!(hidden.minimized() && hidden.hidden && !hidden.iconic);
        let iconic = WindowState::from_properties(&[], Some(ICONIC_STATE), &atoms);
        assert!(iconic.minimized() && iconic.iconic);
        assert!(!WindowState::from_properties(&[9], Some(1), &atoms).minimized());
        let never_interned = Atoms {
            hidden: 0,
            ..atoms
        };
        assert!(!WindowState::from_properties(&[0], None, &never_interned).hidden);
        assert_eq!(
            WindowState::from_properties(&[7, 9], None, &atoms).json(),
            json!({"minimized": false, "maximized": false, "maximized_vert": true,
                   "maximized_horz": false, "fullscreen": true})
        );
    }

    #[test]
    fn messages_follow_the_icccm_and_ewmh_layouts() {
        let atoms = atoms();
        let iconify = iconify_message(0x0420_0007, atoms.wm_change_state);
        assert_eq!(
            (iconify.format, iconify.window, iconify.type_),
            (32, 0x0420_0007, 11)
        );
        assert_eq!(iconify.data.as_data32(), [ICONIC_STATE, 0, 0, 0, 0]);
        let add = maximize_message(0x0420_0007, &atoms, NET_WM_STATE_ADD);
        assert_eq!((add.format, add.window, add.type_), (32, 0x0420_0007, 5));
        assert_eq!(add.data.as_data32(), [1, 7, 8, SOURCE_USER, 0]);
        let remove = maximize_message(0x0420_0007, &atoms, NET_WM_STATE_REMOVE);
        assert_eq!(remove.data.as_data32(), [0, 7, 8, SOURCE_USER, 0]);
        let wire: [u8; 32] = add.into();
        assert_eq!(wire[0], x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT);
    }

    #[test]
    fn steps_need_their_ewmh_support_and_each_missing_name_is_reported_once() {
        let atoms = atoms();
        let all = [2, 4, 5, 6, 7, 8, 9];
        let every_step = [
            Step::Iconify,
            Step::Activate,
            Step::AddMaximized,
            Step::RemoveMaximized,
        ];
        assert!(missing_support(&every_step, &atoms, &all).is_empty());
        assert_eq!(
            missing_support(&[Step::AddMaximized, Step::RemoveMaximized], &atoms, &[5]),
            [
                "_NET_WM_STATE_MAXIMIZED_VERT",
                "_NET_WM_STATE_MAXIMIZED_HORZ"
            ]
        );
        assert_eq!(
            missing_support(&[Step::Activate], &atoms, &[5, 6]),
            ["_NET_ACTIVE_WINDOW"]
        );
        let unknown_change_state = Atoms {
            wm_change_state: 0,
            ..atoms
        };
        assert_eq!(
            missing_support(&[Step::Iconify], &unknown_change_state, &all),
            ["WM_CHANGE_STATE"]
        );
        let never_interned = Atoms {
            hidden: 0,
            ..atoms
        };
        assert_eq!(
            missing_support(&[Step::Iconify], &never_interned, &[0, 5]),
            ["_NET_WM_STATE_HIDDEN"],
            "an atom the server never interned is never supported"
        );
    }

    #[test]
    fn confirmed_window_changes_name_the_property_they_read() {
        let iconic = WindowState {
            iconic: true,
            ..WindowState::default()
        };
        assert_eq!(
            evidence(WindowChange::Minimize, &iconic),
            "WM_STATE is IconicState"
        );
        let hidden = WindowState {
            hidden: true,
            ..WindowState::default()
        };
        assert!(evidence(WindowChange::Minimize, &hidden).contains("_NET_WM_STATE_HIDDEN"));
        let receipt = window_receipt(
            7,
            9,
            &hidden,
            &WindowState::default(),
            &[Step::Activate],
            NativeEffect::Confirmed(evidence(WindowChange::Restore, &WindowState::default())),
            "window 9 is restored".to_owned(),
        );
        assert_eq!(receipt.facts["sent"], json!(["activate"]));
        assert_eq!(receipt.facts["before"]["minimized"], true);
        assert_eq!(receipt.facts["state"]["minimized"], false);
        assert_eq!(receipt.code, None);
    }
}
