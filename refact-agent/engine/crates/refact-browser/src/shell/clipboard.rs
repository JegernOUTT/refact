use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use headless_chrome::browser::transport::CommandDeadlineGuard;
use headless_chrome::protocol::cdp::{Browser as BrowserDomain, Emulation, Runtime};
use headless_chrome::{Browser, Tab};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::oneshot;

use super::page_scripts::{
    frame_vanished, live_owner, main_frame, next_id, page_frames, parse_report, PageScript,
    PerEpoch, PerOwner,
};
use super::TabInstall;
use crate::{BindingCall, KeyEventPayload, KeyEventType, RuntimeOwnership, WorldManager};

pub const COPY_TIMEOUT: Duration = Duration::from_millis(800);
pub const PASTE_SETTLE: Duration = Duration::from_millis(1500);
pub const MAX_PASTE_CHARS: usize = 60_000;
pub const MAX_COPY_CHARS: usize = 2_000_000;
const REPORT_NAME: &str = "shell-clipboard";
const SCRIPT: PageScript = PageScript::new(include_str!("scripts/clipboard.js"));

static STATES: PerEpoch<RuntimeOwnership, ClipboardState> = PerEpoch::new();
static TRANSACTIONS: PerOwner<RuntimeOwnership, tokio::sync::Mutex<()>> = PerOwner::new();
static FOCUS_HOLDS: PerOwner<RuntimeOwnership, AtomicUsize> = PerOwner::new();
const FOCUS_RELEASE_DEADLINE: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CopyAction {
    Copy,
    Cut,
}

impl CopyAction {
    pub fn command(self) -> EditCommand {
        match self {
            Self::Copy => EditCommand::Copy,
            Self::Cut => EditCommand::Cut,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditCommand {
    Copy,
    Cut,
    Paste,
}

impl EditCommand {
    pub fn name(self) -> &'static str {
        match self {
            Self::Copy => "copy",
            Self::Cut => "cut",
            Self::Paste => "paste",
        }
    }
}

pub fn command_events(command: EditCommand) -> Vec<KeyEventPayload> {
    let (key, code, virtual_key) = match command {
        EditCommand::Copy => ("c", "KeyC", 67),
        EditCommand::Cut => ("x", "KeyX", 88),
        EditCommand::Paste => ("v", "KeyV", 86),
    };
    let press = KeyEventPayload {
        event_type: KeyEventType::RawKeyDown,
        modifiers: if cfg!(target_os = "macos") { 4 } else { 2 },
        windows_virtual_key_code: virtual_key,
        code: code.into(),
        key: key.into(),
        text: None,
        unmodified_text: None,
        auto_repeat: None,
        location: 0,
        is_keypad: None,
        commands: Some(vec![command.name().into()]),
    };
    let release = KeyEventPayload {
        event_type: KeyEventType::KeyUp,
        commands: None,
        ..press.clone()
    };
    vec![press, release]
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Copied {
    pub text: Option<String>,
    pub html: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyError {
    TooLarge,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Copy,
    Cut,
    Paste,
}

#[derive(Debug, Deserialize)]
struct Wire {
    id: String,
    kind: Kind,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    html: Option<String>,
}

impl Wire {
    fn copied(self) -> Result<Copied, CopyError> {
        let present = |value: Option<String>| -> Result<Option<String>, CopyError> {
            match value.filter(|value| !value.is_empty()) {
                Some(value) if value.chars().count() > MAX_COPY_CHARS => Err(CopyError::TooLarge),
                other => Ok(other),
            }
        };
        Ok(Copied {
            text: present(self.text)?,
            html: present(self.html)?,
        })
    }
}

struct Pending {
    tab_id: String,
    sender: oneshot::Sender<Wire>,
}

#[derive(Default)]
struct ClipboardState {
    pending: Mutex<HashMap<String, Pending>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

fn state(ownership: &Arc<RuntimeOwnership>, world: &WorldManager) -> Arc<ClipboardState> {
    STATES.get_or_init(ownership, |epoch| {
        let state = Arc::new(ClipboardState::default());
        let weak = Arc::downgrade(ownership);
        let shared = state.clone();
        world.register_binding_callback(
            REPORT_NAME,
            Arc::new(move |call: BindingCall| {
                if live_owner(&weak, epoch).is_some() {
                    shared.on_report(&call);
                }
            }),
        );
        state
    })
}

impl ClipboardState {
    fn on_report(&self, call: &BindingCall) {
        let Some(wire) = parse_report::<Wire>(call) else {
            return;
        };
        let pending = {
            let mut pending = lock(&self.pending);
            if pending
                .get(&wire.id)
                .is_none_or(|entry| entry.tab_id != call.tab_target_id)
            {
                return;
            }
            pending.remove(&wire.id)
        };
        if let Some(pending) = pending {
            let _ = pending.sender.send(wire);
        }
    }
}

pub fn install(context: &TabInstall<'_>) -> Result<(), String> {
    state(context.ownership, context.world);
    Ok(())
}

pub fn transaction_lock(ownership: &Arc<RuntimeOwnership>) -> Arc<tokio::sync::Mutex<()>> {
    TRANSACTIONS.get_or_init(ownership, || Arc::new(tokio::sync::Mutex::new(())))
}

pub struct Probe {
    id: String,
    state: Arc<ClipboardState>,
    receiver: oneshot::Receiver<Wire>,
}

impl Probe {
    pub fn begin(ownership: &Arc<RuntimeOwnership>, world: &WorldManager, tab_id: &str) -> Self {
        let state = state(ownership, world);
        let id = next_id("clip-");
        let (sender, receiver) = oneshot::channel();
        lock(&state.pending).insert(
            id.clone(),
            Pending {
                tab_id: tab_id.to_owned(),
                sender,
            },
        );
        Self {
            id,
            state,
            receiver,
        }
    }

    pub fn arm_copy(&self, world: &WorldManager, tab: &Tab) -> Result<(), String> {
        self.arm(world, tab, "armCopy")
    }

    pub fn arm_paste(&self, world: &WorldManager, tab: &Tab) -> Result<(), String> {
        self.arm(world, tab, "armPaste")
    }

    fn arm(&self, world: &WorldManager, tab: &Tab, method: &str) -> Result<(), String> {
        let args = [json!(self.id)];
        for (index, frame) in page_frames(tab)?.iter().enumerate() {
            match SCRIPT.call(world, tab, frame, method, &args) {
                Ok(_) => {}
                Err(error) if index > 0 => {
                    if !frame_vanished(&error) {
                        tracing::debug!(%frame, %error, "Clipboard probe skipped a frame");
                    }
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    pub fn disarm(&self, world: &WorldManager, tab: &Tab) {
        let Ok(frames) = page_frames(tab) else {
            return;
        };
        for frame in frames {
            let _ = SCRIPT.call(world, tab, &frame, "disarm", &[json!(self.id)]);
        }
    }

    async fn wire(&mut self, timeout: Duration) -> Option<Wire> {
        tokio::time::timeout(timeout, &mut self.receiver)
            .await
            .ok()
            .and_then(Result::ok)
    }

    pub async fn copied(&mut self, timeout: Duration) -> Result<Copied, CopyError> {
        match self.wire(timeout).await {
            Some(wire) if wire.kind != Kind::Paste => wire.copied(),
            _ => Ok(Copied::default()),
        }
    }

    pub async fn pasted(&mut self, timeout: Duration) -> bool {
        self.wire(timeout)
            .await
            .is_some_and(|wire| wire.kind == Kind::Paste)
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        lock(&self.state.pending).remove(&self.id);
    }
}

#[derive(Deserialize)]
struct Written {
    ok: bool,
    #[serde(default)]
    error: Option<String>,
}

fn web_origin(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    matches!(parsed.scheme(), "http" | "https").then(|| parsed.origin().ascii_serialization())
}

fn set_sanitized_write(
    browser: &Browser,
    origin: &str,
    browser_context_id: Option<String>,
    setting: BrowserDomain::PermissionSetting,
) -> Result<(), String> {
    browser
        .call_method(BrowserDomain::SetPermission {
            permission: BrowserDomain::PermissionDescriptor {
                name: "clipboard-write".into(),
                sysex: None,
                user_visible_only: None,
                allow_without_sanitization: Some(false),
                allow_without_gesture: None,
                pan_tilt_zoom: None,
            },
            setting,
            origin: Some(origin.to_owned()),
            embedding_origin: None,
            browser_context_id,
        })
        .map(|_| ())
        .map_err(|error| error.to_string())
}

fn evaluate_write(
    tab: &Tab,
    context: Runtime::ExecutionContextId,
    text: &str,
    html: Option<&str>,
) -> Result<(), String> {
    let expression = SCRIPT.expression("write", &[json!(text), json!(html.unwrap_or_default())])?;
    let result = tab
        .call_method(Runtime::Evaluate {
            expression,
            object_group: None,
            include_command_line_api: None,
            silent: None,
            context_id: Some(context),
            return_by_value: Some(true),
            generate_preview: None,
            user_gesture: Some(true),
            await_promise: Some(true),
            throw_on_side_effect: None,
            timeout: None,
            disable_breaks: None,
            repl_mode: None,
            allow_unsafe_eval_blocked_by_csp: None,
            unique_context_id: None,
            serialization_options: None,
        })
        .map_err(|error| format!("Failed to write the browser clipboard: {error}"))?;
    if let Some(exception) = result.exception_details {
        return Err(format!("Clipboard write script failed: {}", exception.text));
    }
    let written: Written = serde_json::from_value(result.result.value.unwrap_or_default())
        .map_err(|error| {
            format!("Clipboard write script returned an unexpected result: {error}")
        })?;
    if written.ok {
        Ok(())
    } else {
        Err(format!(
            "The page refused the clipboard write: {}",
            written.error.unwrap_or_default()
        ))
    }
}

pub fn write(
    browser: &Browser,
    world: &WorldManager,
    tab: &Tab,
    text: &str,
    html: Option<&str>,
) -> Result<(), String> {
    let (main, url) = main_frame(tab)?;
    tab.call_method(Emulation::SetFocusEmulationEnabled {
        enabled: true,
    })
    .map_err(|error| format!("Failed to focus the page for clipboard access: {error}"))?;
    let context = world.ensure_utility_world_for_frame(tab, &main)?;
    let refused = match evaluate_write(tab, context, text, html) {
        Ok(()) => return Ok(()),
        Err(error) => error,
    };
    let Some(origin) = web_origin(&url) else {
        return Err(refused);
    };
    let contexts =
        std::iter::once(None).chain(tab.get_browser_context_id().ok().flatten().map(Some));
    for browser_context_id in contexts {
        if let Err(error) = set_sanitized_write(
            browser,
            &origin,
            browser_context_id.clone(),
            BrowserDomain::PermissionSetting::Granted,
        ) {
            tracing::debug!(%error, "Clipboard write permission was not granted");
            continue;
        }
        let written = evaluate_write(tab, context, text, html);
        if let Err(error) = set_sanitized_write(
            browser,
            &origin,
            browser_context_id,
            BrowserDomain::PermissionSetting::Prompt,
        ) {
            tracing::debug!(%error, "Clipboard write permission was not withdrawn");
        }
        if written.is_ok() {
            return Ok(());
        }
    }
    Err(refused)
}

pub fn release_focus(tab: &Tab) {
    let _deadline = CommandDeadlineGuard::new(Instant::now() + FOCUS_RELEASE_DEADLINE);
    if let Err(error) = tab.call_method(Emulation::SetFocusEmulationEnabled {
        enabled: false,
    }) {
        tracing::debug!(%error, "Failed to release focus emulation");
    }
}

fn focus_ledger(ownership: &Arc<RuntimeOwnership>) -> Arc<AtomicUsize> {
    FOCUS_HOLDS.get_or_init(ownership, || Arc::new(AtomicUsize::new(0)))
}

pub fn focus_holds(ownership: &Arc<RuntimeOwnership>) -> usize {
    focus_ledger(ownership).load(Ordering::SeqCst)
}

pub struct FocusEmulation {
    holds: Arc<AtomicUsize>,
    release: Option<Box<dyn FnOnce() + Send>>,
}

impl FocusEmulation {
    pub fn hold(ownership: &Arc<RuntimeOwnership>, tab: &Arc<Tab>) -> Self {
        let tab = tab.clone();
        Self::releasing(focus_ledger(ownership), move || release_focus(&tab))
    }

    fn releasing(holds: Arc<AtomicUsize>, release: impl FnOnce() + Send + 'static) -> Self {
        holds.fetch_add(1, Ordering::SeqCst);
        Self {
            holds,
            release: Some(Box::new(release)),
        }
    }
}

impl Drop for FocusEmulation {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            release();
        }
        self.holds.fetch_sub(1, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(payload: serde_json::Value, tab: &str) -> BindingCall {
        BindingCall {
            tab_target_id: tab.into(),
            execution_context_id: 1,
            payload,
        }
    }

    fn probe(state: &Arc<ClipboardState>, id: &str, tab: &str) -> Probe {
        let (sender, receiver) = oneshot::channel();
        lock(&state.pending).insert(
            id.into(),
            Pending {
                tab_id: tab.into(),
                sender,
            },
        );
        Probe {
            id: id.into(),
            state: state.clone(),
            receiver,
        }
    }

    #[test]
    fn edit_commands_ride_the_press_and_never_the_release() {
        for (command, key, code, virtual_key) in [
            (EditCommand::Copy, "c", "KeyC", 67),
            (EditCommand::Cut, "x", "KeyX", 88),
            (EditCommand::Paste, "v", "KeyV", 86),
        ] {
            let events = command_events(command);
            assert_eq!(events.len(), 2);
            assert_eq!(events[0].event_type, KeyEventType::RawKeyDown);
            assert_eq!(events[0].commands, Some(vec![command.name().to_owned()]));
            assert_eq!(events[1].event_type, KeyEventType::KeyUp);
            assert_eq!(events[1].commands, None);
            for event in &events {
                assert_eq!(event.key, key);
                assert_eq!(event.code, code);
                assert_eq!(event.windows_virtual_key_code, virtual_key);
                assert_eq!(event.modifiers, events[0].modifiers);
                assert_eq!(event.text, None);
            }
            assert_eq!(
                events[0].modifiers,
                if cfg!(target_os = "macos") { 4 } else { 2 }
            );
        }
    }

    #[test]
    fn copy_actions_use_the_contract_spelling() {
        assert_eq!(
            serde_json::from_value::<CopyAction>(json!("copy")).unwrap(),
            CopyAction::Copy
        );
        assert_eq!(
            serde_json::from_value::<CopyAction>(json!("cut")).unwrap(),
            CopyAction::Cut
        );
        assert!(serde_json::from_value::<CopyAction>(json!("paste")).is_err());
        assert_eq!(CopyAction::Cut.command(), EditCommand::Cut);
    }

    #[test]
    fn reports_normalise_empty_data_and_reject_oversize_selections() {
        let wire = |payload| parse_report::<Wire>(&call(payload, "tab")).unwrap();
        let copied = wire(json!({"id": "c", "kind": "copy", "text": "", "html": null}))
            .copied()
            .unwrap();
        assert_eq!(copied, Copied::default());
        let copied = wire(json!({"id": "c", "kind": "cut", "text": "abc", "html": "<b>abc</b>"}))
            .copied()
            .unwrap();
        assert_eq!(copied.text.as_deref(), Some("abc"));
        assert_eq!(copied.html.as_deref(), Some("<b>abc</b>"));
        let huge = "x".repeat(MAX_COPY_CHARS + 1);
        assert_eq!(
            wire(json!({"id": "c", "kind": "copy", "text": huge})).copied(),
            Err(CopyError::TooLarge)
        );
        let exact = "y".repeat(MAX_COPY_CHARS);
        assert!(wire(json!({"id": "c", "kind": "copy", "html": exact}))
            .copied()
            .is_ok());
        assert!(parse_report::<Wire>(&call(json!({"id": "c", "kind": "drag"}), "tab")).is_none());
    }

    #[test]
    fn only_web_origins_are_granted_clipboard_write() {
        assert_eq!(
            web_origin("http://127.0.0.1:8080/a/b?q=1#x").as_deref(),
            Some("http://127.0.0.1:8080")
        );
        assert_eq!(
            web_origin("https://user:pw@example.com/path").as_deref(),
            Some("https://example.com")
        );
        for url in [
            "about:blank",
            "data:text/html,hi",
            "file:///tmp/a.html",
            "view-source:https://example.com",
            "not a url",
        ] {
            assert_eq!(web_origin(url), None, "{url}");
        }
    }

    #[tokio::test]
    async fn copy_waits_for_its_own_report_and_reports_nothing_after_the_deadline() {
        let state = Arc::new(ClipboardState::default());
        let mut waiting = probe(&state, "clip-1", "tab");
        state.on_report(&call(
            json!({"id": "clip-2", "kind": "copy", "text": "no"}),
            "tab",
        ));
        state.on_report(&call(
            json!({"id": "clip-1", "kind": "copy", "text": "no"}),
            "other",
        ));
        assert_eq!(
            waiting.copied(Duration::from_millis(30)).await,
            Ok(Copied::default())
        );
        let mut matching = probe(&state, "clip-3", "tab");
        state.on_report(&call(
            json!({"id": "clip-3", "kind": "copy", "text": "yes", "html": null}),
            "tab",
        ));
        assert_eq!(
            matching.copied(Duration::from_millis(200)).await,
            Ok(Copied {
                text: Some("yes".into()),
                html: None
            })
        );
    }

    #[tokio::test]
    async fn a_paste_probe_ignores_copy_reports_and_confirms_the_paste_event() {
        let state = Arc::new(ClipboardState::default());
        let mut waiting = probe(&state, "clip-1", "tab");
        state.on_report(&call(
            json!({"id": "clip-1", "kind": "copy", "text": "x"}),
            "tab",
        ));
        assert!(!waiting.pasted(Duration::from_millis(30)).await);
        let mut confirmed = probe(&state, "clip-2", "tab");
        state.on_report(&call(json!({"id": "clip-2", "kind": "paste"}), "tab"));
        assert!(confirmed.pasted(Duration::from_millis(200)).await);
        let mut unconfirmed = probe(&state, "clip-3", "tab");
        assert!(!unconfirmed.pasted(Duration::from_millis(50)).await);
    }

    #[tokio::test]
    async fn a_copy_probe_discards_a_paste_report() {
        let state = Arc::new(ClipboardState::default());
        let mut waiting = probe(&state, "clip-1", "tab");
        state.on_report(&call(json!({"id": "clip-1", "kind": "paste"}), "tab"));
        assert_eq!(
            waiting.copied(Duration::from_millis(100)).await,
            Ok(Copied::default())
        );
    }

    #[tokio::test]
    async fn the_transaction_lock_is_shared_per_owner_and_serialises_its_holders() {
        let locks: PerOwner<(), tokio::sync::Mutex<()>> = PerOwner::new();
        let owner = Arc::new(());
        let lock = locks.get_or_init(&owner, || Arc::new(tokio::sync::Mutex::new(())));
        let same = locks.get_or_init(&owner, || Arc::new(tokio::sync::Mutex::new(())));
        assert!(Arc::ptr_eq(&lock, &same));
        let first = lock.clone().lock_owned().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(30), same.clone().lock_owned())
                .await
                .is_err()
        );
        drop(first);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), same.clone().lock_owned())
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn a_cancelled_operation_still_releases_the_focus_it_held() {
        let released = Arc::new(AtomicUsize::new(0));
        let holds = Arc::new(AtomicUsize::new(0));
        let operation = tokio::spawn({
            let released = released.clone();
            let holds = holds.clone();
            async move {
                let _focus = FocusEmulation::releasing(holds, move || {
                    released.fetch_add(1, Ordering::SeqCst);
                });
                std::future::pending::<()>().await;
            }
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(
            (
                released.load(Ordering::SeqCst),
                holds.load(Ordering::SeqCst)
            ),
            (0, 1),
            "the focus is held while the operation is pending"
        );
        operation.abort();
        assert!(operation.await.unwrap_err().is_cancelled());
        assert_eq!(
            (
                released.load(Ordering::SeqCst),
                holds.load(Ordering::SeqCst)
            ),
            (1, 0),
            "aborting the operation releases the focus it held"
        );
    }

    #[test]
    fn focus_is_released_once_when_its_holder_ends_normally_or_unwinds() {
        let released = Arc::new(AtomicUsize::new(0));
        let holds = Arc::new(AtomicUsize::new(0));
        {
            let counter = released.clone();
            let _focus = FocusEmulation::releasing(holds.clone(), move || {
                counter.fetch_add(1, Ordering::SeqCst);
            });
            assert_eq!(holds.load(Ordering::SeqCst), 1);
        }
        assert_eq!(
            (
                released.load(Ordering::SeqCst),
                holds.load(Ordering::SeqCst)
            ),
            (1, 0)
        );
        let counter = released.clone();
        let ledger = holds.clone();
        let unwound = std::panic::catch_unwind(move || {
            let _focus = FocusEmulation::releasing(ledger, move || {
                counter.fetch_add(1, Ordering::SeqCst);
            });
            panic!("the operation failed");
        });
        assert!(unwound.is_err());
        assert_eq!(
            (
                released.load(Ordering::SeqCst),
                holds.load(Ordering::SeqCst)
            ),
            (2, 0)
        );
    }

    #[test]
    fn write_results_parse_both_outcomes() {
        let ok: Written = serde_json::from_value(json!({"ok": true})).unwrap();
        assert!(ok.ok && ok.error.is_none());
        let failed: Written =
            serde_json::from_value(json!({"ok": false, "error": "NotAllowedError"})).unwrap();
        assert!(!failed.ok);
        assert_eq!(failed.error.as_deref(), Some("NotAllowedError"));
        assert!(serde_json::from_value::<Written>(json!({"error": "x"})).is_err());
    }
}

#[cfg(test)]
mod live_tests {
    use super::*;
    use crate::shell::page_scripts::live::{block_on, headless_shell, Live};

    const WAIT: Duration = Duration::from_secs(3);

    fn paste(live: &Live, text: &str, html: Option<&str>) -> bool {
        let mut probe = Probe::begin(live.ownership(), live.world(), &live.tab_id());
        probe.arm_paste(live.world(), &live.tab).unwrap();
        write(&live.runtime.browser, live.world(), &live.tab, text, html).unwrap();
        live.keys(&command_events(EditCommand::Paste));
        let delivered = block_on(probe.pasted(WAIT));
        probe.disarm(live.world(), &live.tab);
        release_focus(&live.tab);
        delivered
    }

    fn copy(live: &Live, action: CopyAction) -> Copied {
        let mut probe = Probe::begin(live.ownership(), live.world(), &live.tab_id());
        probe.arm_copy(live.world(), &live.tab).unwrap();
        live.keys(&command_events(action.command()));
        let copied = block_on(probe.copied(Duration::from_millis(1500)));
        probe.disarm(live.world(), &live.tab);
        copied.unwrap()
    }

    fn focus(live: &Live, id: &str) {
        live.eval(&format!("document.getElementById({id:?}).focus(); 0"));
    }

    fn paste_scenario(live: &Live) {
        live.open("/shell-clipboard.html");
        focus(live, "target");
        assert!(
            paste(live, "pasted-from-bridge", None),
            "the page must receive a paste event"
        );
        assert_eq!(
            live.eval("document.getElementById('target').value"),
            "pasted-from-bridge"
        );
        assert_eq!(
            live.json("window.pasteEvents"),
            serde_json::json!([{"trusted": true, "target": "target", "text": "pasted-from-bridge", "html": ""}])
        );
        assert_eq!(
            live.eval("navigator.clipboard.readText().then(() => 'allowed', (e) => e.name)"),
            "NotAllowedError",
            "pasting must never open the clipboard to page reads"
        );

        focus(live, "ce");
        assert!(paste(live, "plain part", Some("<b>bold</b> html part")));
        assert_eq!(
            live.eval("document.getElementById('ce').innerHTML"),
            "<b>bold</b> html part"
        );
        let events = live.json("window.pasteEvents");
        let last = &events.as_array().unwrap()[1];
        assert_eq!(
            (last["trusted"].as_bool(), last["target"].as_str()),
            (Some(true), Some("ce"))
        );
        assert_eq!(last["text"], "plain part");
        assert!(last["html"]
            .as_str()
            .unwrap()
            .contains("<b>bold</b> html part"));

        focus(live, "area");
        assert!(paste(live, "line one\nline two", None));
        assert_eq!(
            live.eval("document.getElementById('area').value"),
            "line one\nline two"
        );
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_paste_delivers_a_trusted_paste_event_with_the_text_and_keeps_page_reads_denied()
    {
        paste_scenario(&Live::start());
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_headless_shell_paste_delivers_a_trusted_paste_event_when_installed() {
        let Some(shell) = headless_shell() else {
            eprintln!("SKIPPED: Chrome Headless Shell is not installed; Headless Shell paste is NOT validated by this run");
            return;
        };
        let live = Live::start_with(Some(shell), Vec::new());
        paste_scenario(&live);
        assert_eq!(
            live.eval(
                "navigator.permissions.query({name: 'clipboard-write'}).then((status) => status.state)"
            ),
            "prompt",
            "the grant that let the write through must not outlive the paste"
        );
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_focus_holds_are_counted_per_runtime_until_the_guard_drops() {
        let live = Live::start();
        let other = Live::start();
        let ownership = live.ownership();
        assert_eq!(focus_holds(ownership), 0);
        let first = FocusEmulation::hold(ownership, &live.tab);
        let second = FocusEmulation::hold(ownership, &live.tab);
        assert_eq!(
            (focus_holds(ownership), focus_holds(other.ownership())),
            (2, 0),
            "holds are counted for the runtime that took them"
        );
        drop(first);
        assert_eq!(focus_holds(ownership), 1);
        drop(second);
        assert_eq!(focus_holds(ownership), 0);
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_clipboard_write_reports_failure_on_a_page_without_clipboard_access() {
        let live = Live::start();
        live.tab
            .navigate_to("data:text/html,<input id=t>")
            .unwrap()
            .wait_until_navigated()
            .unwrap();
        let error = write(
            &live.runtime.browser,
            live.world(),
            &live.tab,
            "secret",
            None,
        )
        .unwrap_err();
        assert!(
            error.starts_with("The page refused the clipboard write"),
            "{error}"
        );
        assert_eq!(live.eval("document.getElementById('t').value"), "");
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_copy_returns_the_selection_or_what_the_page_put_on_the_clipboard() {
        let live = Live::start();
        live.open("/shell-clipboard.html");

        live.eval("window.selectSource(); 0");
        let selected = copy(&live, CopyAction::Copy);
        assert_eq!(selected.text.as_deref(), Some("Copy this selection text"));
        assert!(selected.html.unwrap().contains("Copy this selection text"));

        live.eval("window.copyMode = 'page'; window.selectSource(); 0");
        let custom = copy(&live, CopyAction::Copy);
        assert_eq!(custom.text.as_deref(), Some("PAGE-COPY-TEXT"));
        assert_eq!(custom.html.as_deref(), Some("<b>PAGE-COPY-HTML</b>"));

        let input = "document.getElementById('target').value = 'typed text'; document.getElementById('target').focus(); document.getElementById('target').select(); 0";
        live.eval(input);
        let cut_custom = copy(&live, CopyAction::Cut);
        assert_eq!(cut_custom.text.as_deref(), Some("PAGE-CUT-TEXT"));
        assert_eq!(cut_custom.html.as_deref(), Some("<b>PAGE-CUT-HTML</b>"));
        assert_eq!(
            live.eval("document.getElementById('target').value"),
            "typed text",
            "a page that handled the cut keeps its text"
        );
        live.eval("window.copyMode = 'default'; 0");

        live.eval(input);
        let cut = copy(&live, CopyAction::Cut);
        assert_eq!(cut.text.as_deref(), Some("typed text"));
        assert_eq!(cut.html, None);
        assert_eq!(live.eval("document.getElementById('target').value"), "");

        let types: Vec<String> = serde_json::from_value(
            live.json("window.copyEvents.map((e) => e.type + ':' + e.trusted)"),
        )
        .unwrap();
        assert_eq!(types, ["copy:true", "copy:true", "cut:true", "cut:true"]);
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_copy_never_returns_a_password_and_an_empty_selection_returns_nothing() {
        let live = Live::start();
        live.open("/shell-clipboard.html");
        focus(&live, "pw");
        live.eval("document.getElementById('pw').select(); 0");
        assert_eq!(copy(&live, CopyAction::Copy), Copied::default());
        assert_eq!(copy(&live, CopyAction::Cut), Copied::default());
        assert_eq!(live.eval("document.getElementById('pw').value"), "hunter2");
        live.eval("getSelection().removeAllRanges(); document.activeElement.blur(); 0");
        assert_eq!(copy(&live, CopyAction::Copy), Copied::default());
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_clipboard_probes_ignore_events_the_page_made_up() {
        let live = Live::start();
        live.open("/shell-clipboard.html");
        live.eval("window.selectSource(); 0");
        let mut copying = Probe::begin(live.ownership(), live.world(), &live.tab_id());
        copying.arm_copy(live.world(), &live.tab).unwrap();
        live.eval("document.dispatchEvent(new ClipboardEvent('copy', { bubbles: true, cancelable: true, clipboardData: new DataTransfer() })); 0");
        assert_eq!(
            block_on(copying.copied(Duration::from_millis(500))),
            Ok(Copied::default()),
            "a script-made copy event must not answer the probe"
        );
        copying.disarm(live.world(), &live.tab);

        let mut pasting = Probe::begin(live.ownership(), live.world(), &live.tab_id());
        pasting.arm_paste(live.world(), &live.tab).unwrap();
        live.eval("document.dispatchEvent(new ClipboardEvent('paste', { bubbles: true, cancelable: true, clipboardData: new DataTransfer() })); 0");
        assert!(
            !block_on(pasting.pasted(Duration::from_millis(500))),
            "a script-made paste event must not confirm a paste"
        );
        pasting.disarm(live.world(), &live.tab);
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_copy_reads_selections_inside_email_and_number_inputs() {
        let live = Live::start();
        live.open("/shell-clipboard.html");
        for (id, expected) in [("email", "user@example.test"), ("num", "12345")] {
            focus(&live, id);
            live.eval(&format!("document.getElementById({id:?}).select(); 0"));
            let copied = copy(&live, CopyAction::Copy);
            assert_eq!(copied.text.as_deref(), Some(expected), "{id}");
            assert_eq!(copied.html, None, "{id}");
        }
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_copy_and_paste_report_again_after_a_cdp_reconnect() {
        let mut live = Live::start();
        live.open("/shell-clipboard.html");
        live.eval("window.selectSource(); 0");
        assert_eq!(
            copy(&live, CopyAction::Copy).text.as_deref(),
            Some("Copy this selection text")
        );
        live.reconnect();
        live.eval("window.selectSource(); 0");
        assert_eq!(
            copy(&live, CopyAction::Copy).text.as_deref(),
            Some("Copy this selection text"),
            "the copy event must reach the replacement world"
        );
        focus(&live, "target");
        assert!(
            paste(&live, "after reconnect", None),
            "the paste event must reach the replacement world"
        );
        assert_eq!(
            live.eval("document.getElementById('target').value"),
            "after reconnect"
        );
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_a_disarmed_probe_never_sees_later_clipboard_events() {
        let live = Live::start();
        live.open("/shell-clipboard.html");
        live.eval("window.selectSource(); 0");
        let mut probe = Probe::begin(live.ownership(), live.world(), &live.tab_id());
        probe.arm_copy(live.world(), &live.tab).unwrap();
        probe.disarm(live.world(), &live.tab);
        live.keys(&command_events(EditCommand::Copy));
        assert_eq!(
            block_on(probe.copied(Duration::from_millis(500))),
            Ok(Copied::default())
        );
        assert_eq!(
            live.json("window.copyEvents.length").as_i64(),
            Some(1),
            "the page still got the copy event"
        );
    }
}
