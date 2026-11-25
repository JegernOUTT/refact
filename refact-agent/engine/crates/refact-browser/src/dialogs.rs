use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use headless_chrome::browser::tab::dialog::Dialog as CdpDialog;
use headless_chrome::browser::transport::CommandDeadlineGuard;
use headless_chrome::protocol::cdp::types::Event;
use headless_chrome::protocol::cdp::Page;
use headless_chrome::Tab;
use refact_integrations::browser_models::{DialogAction, DialogInfo, DialogType};

use crate::shell::events::{now_ms, Dialog, DialogClosedBy, DialogKind, ShellEvent};
use crate::shell::PromptError;

pub const VIEWER_GRACE: Duration = Duration::from_secs(30);
const CLOSE_GRACE: Duration = Duration::from_secs(3);
const WATCH_TICK: Duration = Duration::from_millis(200);
const ANSWER_BUDGET: Duration = Duration::from_secs(5);
const REPORT_CAP: usize = 256;
const MESSAGE_CAP: usize = 4096;
const PROMPT_CAP: usize = 8192;
const FRAME_CAP: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialogResponse {
    pub accept: bool,
    pub prompt_text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialogDecision {
    pub response: DialogResponse,
    pub report: DialogInfo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Armed,
    Auto,
    Hold,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ShellFacts {
    pub agent_active: bool,
    pub viewer_attached: bool,
}

pub fn route(
    kind: &DialogType,
    armed: bool,
    holding: bool,
    suppressed: bool,
    user_closing: bool,
    shell: Option<ShellFacts>,
) -> Route {
    let unload = *kind == DialogType::Beforeunload;
    let users = shell.is_some_and(|facts| {
        unload && (user_closing || (facts.viewer_attached && !facts.agent_active))
    });
    if holding || users {
        return Route::Hold;
    }
    if armed {
        return Route::Armed;
    }
    match shell {
        Some(facts) if facts.viewer_attached && !facts.agent_active && !suppressed => Route::Hold,
        _ => Route::Auto,
    }
}

pub fn auto_accept(kind: &DialogType) -> bool {
    *kind == DialogType::Beforeunload
}

pub(crate) trait DialogShell: Send + Sync {
    fn current(&self) -> bool;
    fn facts(&self, tab_id: &str) -> ShellFacts;
    fn publish(&self, event: ShellEvent);
    fn unload_answered(&self, tab_id: &str, leave: bool);
    fn user_closing(&self, _tab_id: &str) -> bool {
        false
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AnswerError {
    NotShowing,
    Failed(String),
}

pub(crate) trait DialogAnswer: Send + Sync {
    fn answer(&self, accept: bool, prompt_text: Option<String>) -> Result<(), AnswerError>;
}

impl DialogAnswer for CdpDialog {
    fn answer(&self, accept: bool, prompt_text: Option<String>) -> Result<(), AnswerError> {
        if accept {
            self.accept(prompt_text)
        } else {
            self.dismiss()
        }
        .map_err(|error| {
            let error = error.to_string();
            if error.to_ascii_lowercase().contains("no dialog is showing") {
                AnswerError::NotShowing
            } else {
                AnswerError::Failed(error)
            }
        })
    }
}

struct Held {
    dialog: Dialog,
    default_prompt: String,
    seen_viewer: bool,
    detached_since: Option<Instant>,
    closing: Option<(DialogClosedBy, Instant)>,
    gone: bool,
}

struct TabDialogs {
    shell: Arc<dyn DialogShell>,
    answer: Arc<dyn DialogAnswer>,
    held: VecDeque<Held>,
    main_frame: String,
    document: String,
    suppressed: Option<String>,
    navigated: bool,
    frames: HashMap<String, (Option<String>, String)>,
}

impl TabDialogs {
    fn suppressed(&self) -> bool {
        self.suppressed.as_deref() == Some(self.document.as_str())
    }

    fn announce_front(&self, tab_id: &str) {
        if let Some(next) = self.held.front() {
            self.shell.publish(ShellEvent::DialogOpened {
                tab_id: tab_id.to_owned(),
                dialog: next.dialog.clone(),
            });
        }
    }

    fn close_front(&mut self, tab_id: &str, by: DialogClosedBy) {
        if let Some(held) = self.held.pop_front() {
            self.shell.publish(ShellEvent::DialogClosed {
                tab_id: tab_id.to_owned(),
                dialog_id: held.dialog.dialog_id,
                by,
            });
            self.navigated = false;
            self.announce_front(tab_id);
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Expired {
    tab_id: String,
    dialog_id: String,
    accept: bool,
}

#[derive(Default)]
struct DialogState {
    armed: Option<DialogResponse>,
    armed_tabs: HashMap<String, DialogResponse>,
    reports: VecDeque<(String, DialogInfo)>,
    installed_tabs: HashSet<String>,
    dialog_open: bool,
    tabs: HashMap<String, TabDialogs>,
    watching: bool,
    watchdog: Option<JoinHandle<()>>,
}

impl DialogState {
    fn live_tab(&mut self, tab_id: &str) -> Option<&mut TabDialogs> {
        self.tabs.get_mut(tab_id).filter(|tab| tab.shell.current())
    }

    fn armed_for(&self, tab_id: &str) -> bool {
        self.armed.is_some() || self.armed_tabs.contains_key(tab_id)
    }

    fn decide(
        &mut self,
        tab_id: Option<&str>,
        dialog_type: DialogType,
        message: &str,
        default_value: &str,
    ) -> DialogDecision {
        self.dialog_open = true;
        let armed = tab_id
            .and_then(|tab_id| self.armed_tabs.remove(tab_id))
            .or_else(|| self.armed.take());
        let automatic = armed.is_none();
        let response = armed.unwrap_or_else(|| DialogResponse {
            accept: auto_accept(&dialog_type),
            prompt_text: None,
        });
        DialogDecision {
            report: report(
                dialog_type,
                message,
                default_value,
                response.accept,
                automatic,
            ),
            response,
        }
    }

    fn record(&mut self, tab_id: &str, report: DialogInfo) {
        if self.reports.len() == REPORT_CAP {
            self.reports.pop_front();
        }
        self.reports.push_back((tab_id.to_owned(), report));
    }

    fn sweep(&mut self, now: Instant, grace: Duration) -> Vec<Expired> {
        self.tabs.retain(|_, tab| tab.shell.current());
        let mut expired = Vec::new();
        for (tab_id, tab) in &mut self.tabs {
            let Some(front) = tab.held.front_mut() else {
                continue;
            };
            if let Some((by, since)) = front.closing {
                if now.saturating_duration_since(since) >= CLOSE_GRACE {
                    tab.close_front(tab_id, by);
                }
                continue;
            }
            if tab.shell.facts(tab_id).viewer_attached {
                front.seen_viewer = true;
                front.detached_since = None;
                continue;
            }
            if !front.seen_viewer {
                continue;
            }
            let since = *front.detached_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= grace {
                expired.push(Expired {
                    tab_id: tab_id.clone(),
                    dialog_id: front.dialog.dialog_id.clone(),
                    accept: front.dialog.kind == DialogKind::Beforeunload,
                });
            }
        }
        expired
    }

    fn holding(&self) -> bool {
        self.tabs.values().any(|tab| !tab.held.is_empty())
    }
}

#[derive(Clone, Default)]
pub struct DialogManager {
    state: Arc<Mutex<DialogState>>,
}

impl DialogManager {
    fn lock(&self) -> MutexGuard<'_, DialogState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub fn prepare_reconnect(&self) {
        let mut state = self.lock();
        state.installed_tabs.clear();
        state.tabs.clear();
    }

    pub fn arm(&self, accept: bool, prompt_text: Option<String>) -> Result<(), String> {
        self.arm_slot(None, accept, prompt_text)
    }

    pub fn arm_for(
        &self,
        tab_id: &str,
        accept: bool,
        prompt_text: Option<String>,
    ) -> Result<(), String> {
        self.arm_slot(Some(tab_id), accept, prompt_text)
    }

    fn arm_slot(
        &self,
        tab_id: Option<&str>,
        accept: bool,
        prompt_text: Option<String>,
    ) -> Result<(), String> {
        let mut state = self.lock();
        if state.dialog_open {
            return Err(
                "A dialog is already open; HandleDialog arms only the next dialog".to_string(),
            );
        }
        let response = DialogResponse {
            accept,
            prompt_text,
        };
        match tab_id {
            Some(tab_id) => {
                state.armed_tabs.insert(tab_id.to_owned(), response);
            }
            None => state.armed = Some(response),
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn decide(
        &self,
        dialog_type: DialogType,
        message: &str,
        default_value: &str,
    ) -> DialogDecision {
        self.lock()
            .decide(None, dialog_type, message, default_value)
    }

    pub fn record(&self, tab_id: &str, report: DialogInfo) {
        self.lock().record(tab_id, report);
    }

    #[cfg(test)]
    pub fn take_reports(&self) -> Vec<DialogInfo> {
        std::mem::take(&mut self.lock().reports)
            .into_iter()
            .map(|(_, report)| report)
            .collect()
    }

    pub fn take_reports_for(&self, tab_id: &str) -> Vec<DialogInfo> {
        let mut state = self.lock();
        let (mine, rest) = std::mem::take(&mut state.reports)
            .into_iter()
            .partition::<VecDeque<_>, _>(|(tab, _)| tab == tab_id);
        state.reports = rest;
        mine.into_iter().map(|(_, report)| report).collect()
    }

    pub fn has_tab(&self, tab_id: &str) -> bool {
        self.lock().live_tab(tab_id).is_some()
    }

    pub(crate) fn answering(&self, tab_id: &str, dialog_id: &str) -> bool {
        self.lock().live_tab(tab_id).is_some_and(|tab| {
            tab.held
                .front()
                .is_some_and(|held| held.dialog.dialog_id == dialog_id && held.closing.is_some())
        })
    }

    pub fn pending(&self, tab_id: &str) -> Option<Dialog> {
        let mut state = self.lock();
        let tab = state.live_tab(tab_id)?;
        tab.held
            .front()
            .filter(|held| held.closing.is_none())
            .map(|held| held.dialog.clone())
    }

    pub(crate) fn attach(
        &self,
        tab_id: &str,
        shell: Arc<dyn DialogShell>,
        answer: Arc<dyn DialogAnswer>,
    ) {
        let mut state = self.lock();
        state.tabs.retain(|_, tab| tab.shell.current());
        match state.tabs.get_mut(tab_id) {
            Some(tab) => {
                tab.shell = shell;
                tab.answer = answer;
            }
            None => {
                state.tabs.insert(
                    tab_id.to_owned(),
                    TabDialogs {
                        shell,
                        answer,
                        held: VecDeque::new(),
                        main_frame: tab_id.to_owned(),
                        document: String::new(),
                        suppressed: None,
                        navigated: false,
                        frames: HashMap::new(),
                    },
                );
            }
        }
    }

    pub(crate) fn respond(
        &self,
        tab_id: &str,
        dialog_id: &str,
        accept: bool,
        prompt_text: Option<String>,
        suppress_further: bool,
        by: DialogClosedBy,
    ) -> Result<(), PromptError> {
        let (shell, answer, kind, message, default_prompt) = {
            let mut state = self.lock();
            let tab = state.live_tab(tab_id).ok_or(PromptError::Stale)?;
            let (shell, answer) = (tab.shell.clone(), tab.answer.clone());
            let held = tab
                .held
                .front_mut()
                .filter(|held| held.dialog.dialog_id == dialog_id && held.closing.is_none())
                .ok_or(PromptError::Stale)?;
            held.closing = Some((by, Instant::now()));
            (
                shell,
                answer,
                held.dialog.kind,
                held.dialog.message.clone(),
                held.default_prompt.clone(),
            )
        };
        let unload = kind == DialogKind::Beforeunload;
        if unload && accept {
            shell.unload_answered(tab_id, true);
        }
        let result = {
            let _deadline = CommandDeadlineGuard::local(Instant::now() + ANSWER_BUDGET);
            answer.answer(accept, if accept { prompt_text } else { None })
        };
        if unload && !accept && result.is_ok() {
            shell.unload_answered(tab_id, false);
        }
        let mut state = self.lock();
        match result {
            Ok(()) => {
                if let Some(tab) = state.tabs.get_mut(tab_id) {
                    if suppress_further {
                        tab.suppressed = Some(tab.document.clone());
                    }
                }
                if matches!(by, DialogClosedBy::Timeout | DialogClosedBy::Auto) {
                    let report = report(dialog_type(kind), &message, &default_prompt, accept, true);
                    state.record(tab_id, report);
                }
                Ok(())
            }
            Err(error) => {
                let gone = error == AnswerError::NotShowing;
                if let Some(held) = state
                    .tabs
                    .get_mut(tab_id)
                    .and_then(|tab| tab.held.front_mut())
                    .filter(|held| held.dialog.dialog_id == dialog_id)
                {
                    held.closing = gone.then(|| (DialogClosedBy::Page, Instant::now()));
                }
                Err(match error {
                    AnswerError::NotShowing => PromptError::Stale,
                    AnswerError::Failed(error) => {
                        PromptError::Failed(format!("Could not answer the dialog: {error}"))
                    }
                })
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn opening(
        &self,
        tab_id: &str,
        fallback: &dyn DialogAnswer,
        dialog_type: DialogType,
        message: &str,
        default_prompt: &str,
        frame_id: &str,
        url: &str,
    ) {
        let shell = self.lock().live_tab(tab_id).map(|tab| tab.shell.clone());
        let user_closing = dialog_type == DialogType::Beforeunload
            && shell.is_some_and(|shell| shell.user_closing(tab_id));
        let mut state = self.lock();
        let armed = state.armed_for(tab_id);
        if let Some(tab) = state
            .live_tab(tab_id)
            .filter(|tab| tab.held.front().is_some_and(|held| held.gone))
        {
            tab.close_front(tab_id, DialogClosedBy::Page);
        }
        let (holding, suppressed, facts, front_seen) = match state.live_tab(tab_id) {
            Some(tab) => (
                !tab.held.is_empty(),
                tab.suppressed(),
                Some(tab.shell.facts(tab_id)),
                tab.held.front().is_some_and(|held| held.seen_viewer),
            ),
            None => (false, false, None, false),
        };
        if route(
            &dialog_type,
            armed,
            holding,
            suppressed,
            user_closing,
            facts,
        ) == Route::Hold
        {
            if let Some(tab) = state.live_tab(tab_id) {
                let origin = dialog_origin(&tab.frames, frame_id, url);
                tab.held.push_back(Held {
                    dialog: Dialog {
                        dialog_id: uuid::Uuid::new_v4().simple().to_string(),
                        kind: dialog_kind(&dialog_type),
                        message: capped(message, MESSAGE_CAP),
                        default_prompt: capped(default_prompt, PROMPT_CAP),
                        frame_origin: origin,
                        during_agent: facts.is_some_and(|facts| facts.agent_active),
                        opened_ms: now_ms(),
                    },
                    default_prompt: capped(default_prompt, PROMPT_CAP),
                    seen_viewer: front_seen || facts.is_some_and(|facts| facts.viewer_attached),
                    detached_since: None,
                    closing: None,
                    gone: false,
                });
                if tab.held.len() == 1 {
                    tab.navigated = false;
                    tab.announce_front(tab_id);
                }
                self.ensure_watchdog(&mut state);
                return;
            }
        }
        let decision = state.decide(Some(tab_id), dialog_type, message, default_prompt);
        drop(state);
        let answered = {
            let _deadline = CommandDeadlineGuard::local(Instant::now() + ANSWER_BUDGET);
            fallback.answer(
                decision.response.accept,
                decision.response.prompt_text.clone(),
            )
        };
        if answered.is_ok() {
            self.record(tab_id, decision.report);
        }
    }

    fn closed(&self, tab_id: &str) {
        let mut state = self.lock();
        if let Some(tab) = state.live_tab(tab_id) {
            let navigated = tab.navigated;
            if let Some(front) = tab.held.front_mut() {
                let by = match front.closing {
                    Some((by, _)) if !front.gone => Some(by),
                    _ if navigated => Some(DialogClosedBy::Navigation),
                    _ => {
                        front.gone = true;
                        front.closing = Some((DialogClosedBy::Page, Instant::now()));
                        None
                    }
                };
                if let Some(by) = by {
                    tab.close_front(tab_id, by);
                }
                return;
            }
        }
        state.dialog_open = false;
    }

    fn navigating(&self, tab_id: &str, frame_id: &str) {
        if let Some(tab) = self.lock().live_tab(tab_id) {
            if tab.main_frame != frame_id || tab.held.is_empty() {
                return;
            }
            if tab.held.front().is_some_and(|held| held.gone) {
                tab.close_front(tab_id, DialogClosedBy::Navigation);
            } else {
                tab.navigated = true;
            }
        }
    }

    fn committed(&self, tab_id: &str, frame_id: &str, loader_id: &str) {
        let mut state = self.lock();
        let Some(tab) = state.live_tab(tab_id) else {
            return;
        };
        tab.main_frame = frame_id.to_owned();
        tab.document = loader_id.to_owned();
        tab.navigated = false;
        tab.frames.clear();
        let Some(front) = tab.held.pop_front() else {
            return;
        };
        tab.held.clear();
        tab.shell.publish(ShellEvent::DialogClosed {
            tab_id: tab_id.to_owned(),
            dialog_id: front.dialog.dialog_id,
            by: match front.closing {
                Some((by, _)) if !front.gone => by,
                _ => DialogClosedBy::Navigation,
            },
        });
    }

    fn frame_navigated(&self, tab_id: &str, frame_id: &str, parent_id: Option<&str>, url: &str) {
        if let Some(tab) = self.lock().live_tab(tab_id) {
            if tab.frames.len() < FRAME_CAP || tab.frames.contains_key(frame_id) {
                tab.frames.insert(
                    frame_id.to_owned(),
                    (parent_id.map(str::to_owned), url.to_owned()),
                );
            }
        }
    }

    fn ensure_watchdog(&self, state: &mut DialogState) {
        if state.watching {
            return;
        }
        if let Some(previous) = state.watchdog.take() {
            let _ = previous.join();
        }
        let manager = Arc::downgrade(&self.state);
        match std::thread::Builder::new()
            .name("browser-dialog-watch".into())
            .spawn(move || watch(manager))
        {
            Ok(handle) => {
                state.watching = true;
                state.watchdog = Some(handle);
            }
            Err(error) => tracing::warn!("Could not watch held browser dialogs: {error}"),
        }
    }

    pub fn install(&self, tab: &Tab) -> Result<(), String> {
        let target_id = tab.get_target_id().to_string();
        if !self.lock().installed_tabs.insert(target_id.clone()) {
            return Ok(());
        }
        let manager = self.clone();
        let dialog = tab.get_dialog();
        tab.add_event_listener(Arc::new(move |event: &Event| match event {
            Event::PageJavascriptDialogOpening(event) => manager.opening(
                &target_id,
                &dialog,
                dialog_type_from_cdp(&event.params.Type),
                &event.params.message,
                event.params.default_prompt.as_deref().unwrap_or_default(),
                &event.params.frame_id,
                &event.params.url,
            ),
            Event::PageJavascriptDialogClosed(_) => manager.closed(&target_id),
            Event::PageFrameNavigated(event) => {
                let frame = &event.params.frame;
                if frame.parent_id.is_none() {
                    manager.committed(&target_id, &frame.id, &frame.loader_id);
                }
                manager.frame_navigated(
                    &target_id,
                    &frame.id,
                    frame.parent_id.as_deref(),
                    &frame.url,
                );
            }
            Event::PageFrameRequestedNavigation(event) => {
                manager.navigating(&target_id, &event.params.frame_id)
            }
            Event::PageFrameStartedNavigating(event) => {
                manager.navigating(&target_id, &event.params.frame_id)
            }
            Event::PageFrameStartedLoading(event) => {
                manager.navigating(&target_id, &event.params.frame_id)
            }
            _ => {}
        }))
        .map_err(|error| format!("Failed to add browser dialog listener: {error}"))?;
        Ok(())
    }
}

fn watch(state: Weak<Mutex<DialogState>>) {
    loop {
        std::thread::sleep(WATCH_TICK);
        let Some(state) = state.upgrade() else {
            return;
        };
        let manager = DialogManager {
            state,
        };
        let expired = {
            let mut state = manager.lock();
            let expired = state.sweep(Instant::now(), VIEWER_GRACE);
            if expired.is_empty() && !state.holding() {
                state.watching = false;
                return;
            }
            expired
        };
        for expired in expired {
            let _ = manager.respond(
                &expired.tab_id,
                &expired.dialog_id,
                expired.accept,
                None,
                false,
                DialogClosedBy::Timeout,
            );
        }
    }
}

fn report(
    dialog_type: DialogType,
    message: &str,
    default_value: &str,
    accept: bool,
    automatic: bool,
) -> DialogInfo {
    DialogInfo {
        dialog_type,
        message: refact_core::string_utils::redact_sensitive(message),
        default_value: refact_core::string_utils::redact_sensitive(default_value),
        action: if accept {
            DialogAction::Accepted
        } else {
            DialogAction::Dismissed
        },
        automatic,
    }
}

fn capped(text: &str, chars: usize) -> String {
    text.chars().take(chars).collect()
}

pub fn frame_origin(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(url) => match url.origin() {
            origin @ url::Origin::Tuple(..) => origin.ascii_serialization(),
            url::Origin::Opaque(_) => format!("{}:", url.scheme()),
        },
        Err(_) => String::new(),
    }
}

fn dialog_origin(
    frames: &HashMap<String, (Option<String>, String)>,
    frame_id: &str,
    url: &str,
) -> String {
    let mut current = frame_id;
    if url.starts_with("about:") {
        for _ in 0..FRAME_CAP {
            let Some((Some(parent), _)) = frames.get(current) else {
                break;
            };
            let Some((_, parent_url)) = frames.get(parent) else {
                break;
            };
            if !parent_url.starts_with("about:") {
                return frame_origin(parent_url);
            }
            current = parent;
        }
    }
    frame_origin(url)
}

fn dialog_kind(value: &DialogType) -> DialogKind {
    match value {
        DialogType::Alert => DialogKind::Alert,
        DialogType::Confirm => DialogKind::Confirm,
        DialogType::Prompt => DialogKind::Prompt,
        DialogType::Beforeunload => DialogKind::Beforeunload,
    }
}

fn dialog_type(value: DialogKind) -> DialogType {
    match value {
        DialogKind::Alert => DialogType::Alert,
        DialogKind::Confirm => DialogType::Confirm,
        DialogKind::Prompt => DialogType::Prompt,
        DialogKind::Beforeunload => DialogType::Beforeunload,
    }
}

fn dialog_type_from_cdp(value: &Page::DialogType) -> DialogType {
    match value {
        Page::DialogType::Alert => DialogType::Alert,
        Page::DialogType::Confirm => DialogType::Confirm,
        Page::DialogType::Prompt => DialogType::Prompt,
        Page::DialogType::Beforeunload => DialogType::Beforeunload,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    struct FakeShell {
        current: AtomicBool,
        agent: AtomicBool,
        viewer: AtomicBool,
        closing: AtomicBool,
        events: Mutex<Vec<ShellEvent>>,
        unloads: Mutex<Vec<(String, bool)>>,
    }

    impl FakeShell {
        fn events(&self) -> Vec<ShellEvent> {
            self.events.lock().unwrap().clone()
        }
    }

    impl DialogShell for FakeShell {
        fn current(&self) -> bool {
            self.current.load(Ordering::SeqCst)
        }
        fn facts(&self, _tab_id: &str) -> ShellFacts {
            ShellFacts {
                agent_active: self.agent.load(Ordering::SeqCst),
                viewer_attached: self.viewer.load(Ordering::SeqCst),
            }
        }
        fn publish(&self, event: ShellEvent) {
            self.events.lock().unwrap().push(event);
        }
        fn unload_answered(&self, tab_id: &str, leave: bool) {
            self.unloads
                .lock()
                .unwrap()
                .push((tab_id.to_owned(), leave));
        }
        fn user_closing(&self, _tab_id: &str) -> bool {
            self.closing.load(Ordering::SeqCst)
        }
    }

    #[derive(Default)]
    struct FakeAnswer {
        calls: Mutex<Vec<(bool, Option<String>)>>,
        fail: Mutex<Option<AnswerError>>,
    }

    impl FakeAnswer {
        fn calls(&self) -> Vec<(bool, Option<String>)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl DialogAnswer for FakeAnswer {
        fn answer(&self, accept: bool, prompt_text: Option<String>) -> Result<(), AnswerError> {
            self.calls.lock().unwrap().push((accept, prompt_text));
            self.fail.lock().unwrap().take().map_or(Ok(()), Err)
        }
    }

    fn shell_tab(viewer: bool) -> (DialogManager, Arc<FakeShell>, Arc<FakeAnswer>) {
        let manager = DialogManager::default();
        let shell = Arc::new(FakeShell {
            current: AtomicBool::new(true),
            agent: AtomicBool::new(false),
            viewer: AtomicBool::new(viewer),
            closing: AtomicBool::new(false),
            events: Mutex::default(),
            unloads: Mutex::default(),
        });
        let answer = Arc::new(FakeAnswer::default());
        manager.attach("tab", shell.clone(), answer.clone());
        (manager, shell, answer)
    }

    fn open(manager: &DialogManager, fallback: &FakeAnswer, kind: DialogType) {
        manager.opening(
            "tab",
            fallback,
            kind,
            "Leave? password=hunter2",
            "draft",
            "tab",
            "https://example.com:8443/path?q=1",
        );
    }

    fn held(manager: &DialogManager) -> Dialog {
        manager.pending("tab").expect("a dialog is held")
    }

    fn closed(tab: &str, dialog: &Dialog, by: DialogClosedBy) -> ShellEvent {
        ShellEvent::DialogClosed {
            tab_id: tab.into(),
            dialog_id: dialog.dialog_id.clone(),
            by,
        }
    }

    fn opened(tab: &str, dialog: &Dialog) -> ShellEvent {
        ShellEvent::DialogOpened {
            tab_id: tab.into(),
            dialog: dialog.clone(),
        }
    }

    fn respond_as(
        manager: &DialogManager,
        dialog: &Dialog,
        accept: bool,
        by: DialogClosedBy,
    ) -> Result<(), PromptError> {
        manager.respond("tab", &dialog.dialog_id, accept, None, false, by)
    }

    #[test]
    fn unarmed_dialog_decision_table_never_leaves_a_dialog_open() {
        let cases = [
            (DialogType::Alert, false),
            (DialogType::Confirm, false),
            (DialogType::Prompt, false),
            (DialogType::Beforeunload, true),
        ];

        for (dialog_type, accept) in cases {
            let manager = DialogManager::default();
            let decision = manager.decide(dialog_type, "message", "default");
            assert_eq!(decision.response.accept, accept);
            assert!(decision.report.automatic);
            assert_eq!(
                decision.report.action,
                if accept {
                    DialogAction::Accepted
                } else {
                    DialogAction::Dismissed
                }
            );
        }
    }

    #[test]
    fn armed_response_is_consumed_by_only_the_next_dialog() {
        let manager = DialogManager::default();
        manager
            .arm(true, Some("typed response".to_string()))
            .unwrap();

        let armed = manager.decide(DialogType::Prompt, "Question", "Default");
        assert!(armed.response.accept);
        assert_eq!(
            armed.response.prompt_text.as_deref(),
            Some("typed response")
        );
        assert!(!armed.report.automatic);

        manager.state.lock().unwrap().dialog_open = false;
        let next = manager.decide(DialogType::Confirm, "Again", "");
        assert!(!next.response.accept);
        assert!(next.report.automatic);
    }

    #[test]
    fn report_masks_dialog_message_and_default_value() {
        let manager = DialogManager::default();
        let decision = manager.decide(
            DialogType::Prompt,
            "Enter password=hunter2",
            "token=secret-value",
        );

        assert_eq!(decision.report.dialog_type, DialogType::Prompt);
        assert_eq!(decision.report.message, "Enter password=[REDACTED]");
        assert_eq!(decision.report.default_value, "token=[REDACTED]");
        assert_eq!(decision.report.action, DialogAction::Dismissed);
        assert!(decision.report.automatic);
    }

    #[test]
    fn decision_table_gives_every_dialog_exactly_one_owner() {
        let watched = Some(ShellFacts {
            agent_active: false,
            viewer_attached: true,
        });
        let batch = Some(ShellFacts {
            agent_active: true,
            viewer_attached: true,
        });
        let unwatched = Some(ShellFacts {
            agent_active: false,
            viewer_attached: false,
        });
        for kind in [
            DialogType::Alert,
            DialogType::Confirm,
            DialogType::Prompt,
            DialogType::Beforeunload,
        ] {
            let user_wins = if kind == DialogType::Beforeunload {
                Route::Hold
            } else {
                Route::Armed
            };
            assert_eq!(
                route(&kind, true, false, false, false, watched),
                user_wins,
                "{kind:?}"
            );
            assert_eq!(
                route(&kind, true, false, false, false, batch),
                Route::Armed,
                "{kind:?}"
            );
            assert_eq!(
                route(&kind, true, false, false, false, unwatched),
                Route::Armed,
                "{kind:?}"
            );
            assert_eq!(
                route(&kind, false, false, false, false, watched),
                Route::Hold,
                "{kind:?}"
            );
            assert_eq!(
                route(&kind, false, false, false, false, batch),
                Route::Auto,
                "{kind:?}"
            );
            assert_eq!(
                route(&kind, false, false, false, false, unwatched),
                Route::Auto,
                "{kind:?}"
            );
            assert_eq!(
                route(&kind, false, false, false, false, None),
                Route::Auto,
                "{kind:?}"
            );
            assert_eq!(
                route(&kind, true, false, false, false, None),
                Route::Armed,
                "{kind:?}"
            );
            assert_eq!(
                route(&kind, true, true, false, false, watched),
                Route::Hold,
                "{kind:?}"
            );
            assert_eq!(
                route(&kind, false, true, false, false, unwatched),
                Route::Hold,
                "{kind:?}"
            );
        }
        assert_eq!(
            route(&DialogType::Confirm, false, false, true, false, watched),
            Route::Auto
        );
        assert_eq!(
            route(
                &DialogType::Beforeunload,
                false,
                false,
                true,
                false,
                watched
            ),
            Route::Hold
        );
        assert_eq!(
            route(
                &DialogType::Beforeunload,
                false,
                false,
                false,
                true,
                unwatched
            ),
            Route::Hold,
            "a user close waits for the user without a viewer"
        );
        assert_eq!(
            route(&DialogType::Beforeunload, false, false, false, true, batch),
            Route::Hold
        );
        assert_eq!(
            route(
                &DialogType::Beforeunload,
                true,
                false,
                false,
                true,
                unwatched
            ),
            Route::Hold,
            "a user close outranks an armed agent response"
        );
        assert_eq!(
            route(&DialogType::Beforeunload, true, false, false, true, batch),
            Route::Hold
        );
        assert_eq!(
            route(&DialogType::Confirm, false, false, false, true, unwatched),
            Route::Auto,
            "only beforeunload belongs to the close"
        );
        assert_eq!(
            route(&DialogType::Beforeunload, false, false, false, true, None),
            Route::Auto
        );
        assert!(auto_accept(&DialogType::Beforeunload));
        assert!(!auto_accept(&DialogType::Prompt));
    }

    #[test]
    fn a_watched_dialog_is_held_published_once_and_answered_once() {
        let (manager, shell, answer) = shell_tab(true);
        let fallback = FakeAnswer::default();
        open(&manager, &fallback, DialogType::Prompt);
        assert!(
            fallback.calls().is_empty(),
            "a held dialog is not auto-answered"
        );
        let dialog = held(&manager);
        assert_eq!(dialog.kind, DialogKind::Prompt);
        assert_eq!(dialog.message, "Leave? password=hunter2");
        assert_eq!(dialog.default_prompt, "draft");
        assert_eq!(dialog.frame_origin, "https://example.com:8443");
        assert!(!dialog.during_agent);
        assert_eq!(shell.events(), vec![opened("tab", &dialog)]);
        assert!(manager.pending("another-tab").is_none());
        assert!(!manager.answering("tab", &dialog.dialog_id));

        manager
            .respond(
                "tab",
                &dialog.dialog_id,
                true,
                Some("typed".into()),
                false,
                DialogClosedBy::User,
            )
            .unwrap();
        assert_eq!(answer.calls(), vec![(true, Some("typed".to_string()))]);
        assert!(
            manager.pending("tab").is_none(),
            "an answered dialog is not pending"
        );
        assert!(manager.answering("tab", &dialog.dialog_id));
        assert!(matches!(
            respond_as(&manager, &dialog, false, DialogClosedBy::Agent),
            Err(PromptError::Stale)
        ));
        assert_eq!(answer.calls().len(), 1, "never answer one dialog twice");

        manager.closed("tab");
        assert!(!manager.answering("tab", &dialog.dialog_id));
        assert_eq!(
            shell.events(),
            vec![
                opened("tab", &dialog),
                closed("tab", &dialog, DialogClosedBy::User)
            ]
        );
        assert!(
            manager.take_reports_for("tab").is_empty(),
            "user answers are not agent reports"
        );
    }

    #[test]
    fn stale_and_foreign_prompt_ids_never_reach_chrome() {
        let (manager, _shell, answer) = shell_tab(true);
        open(&manager, &FakeAnswer::default(), DialogType::Confirm);
        let dialog = held(&manager);
        for (tab, id) in [
            ("tab", "not-the-dialog"),
            ("other-tab", dialog.dialog_id.as_str()),
        ] {
            assert!(matches!(
                manager.respond(tab, id, true, None, false, DialogClosedBy::User),
                Err(PromptError::Stale)
            ));
        }
        assert!(answer.calls().is_empty());
        assert_eq!(held(&manager), dialog);
    }

    #[test]
    fn agent_batches_and_unwatched_tabs_answer_at_once_and_report_to_their_tab() {
        let (manager, shell, answer) = shell_tab(true);
        let fallback = FakeAnswer::default();
        shell.agent.store(true, Ordering::SeqCst);
        open(&manager, &fallback, DialogType::Confirm);
        manager.closed("tab");
        shell.agent.store(false, Ordering::SeqCst);
        shell.viewer.store(false, Ordering::SeqCst);
        open(&manager, &fallback, DialogType::Beforeunload);
        manager.closed("tab");

        assert_eq!(fallback.calls(), vec![(false, None), (true, None)]);
        assert!(answer.calls().is_empty());
        assert!(
            shell.events().is_empty(),
            "auto-answered dialogs are never shown"
        );
        assert!(manager.pending("tab").is_none());
        manager.record(
            "elsewhere",
            report(DialogType::Alert, "other chat", "", false, true),
        );
        let reports = manager.take_reports_for("tab");
        assert_eq!(
            reports
                .iter()
                .map(|report| (
                    report.dialog_type.clone(),
                    report.action.clone(),
                    report.automatic
                ))
                .collect::<Vec<_>>(),
            vec![
                (DialogType::Confirm, DialogAction::Dismissed, true),
                (DialogType::Beforeunload, DialogAction::Accepted, true),
            ]
        );
        assert_eq!(reports[0].message, "Leave? password=[REDACTED]");
        assert!(manager.take_reports_for("tab").is_empty());
        assert_eq!(
            manager.take_reports_for("elsewhere")[0].message,
            "other chat"
        );
    }

    #[test]
    fn reports_are_capped_oldest_first() {
        let manager = DialogManager::default();
        for index in 0..REPORT_CAP + 5 {
            manager.record(
                "tab",
                report(DialogType::Alert, &index.to_string(), "", false, true),
            );
        }
        let reports = manager.take_reports();
        assert_eq!(reports.len(), REPORT_CAP);
        assert_eq!(reports[0].message, "5");
    }

    #[test]
    fn an_armed_response_wins_over_a_watching_user() {
        let (manager, shell, answer) = shell_tab(true);
        let fallback = FakeAnswer::default();
        manager.arm(true, Some("from agent".into())).unwrap();
        open(&manager, &fallback, DialogType::Prompt);
        assert_eq!(
            fallback.calls(),
            vec![(true, Some("from agent".to_string()))]
        );
        assert!(answer.calls().is_empty());
        assert!(shell.events().is_empty());
        assert!(!manager.take_reports_for("tab")[0].automatic);
    }

    #[test]
    fn navigation_closes_a_held_dialog() {
        let (manager, shell, _answer) = shell_tab(true);
        let fallback = FakeAnswer::default();

        open(&manager, &fallback, DialogType::Alert);
        let by_page = held(&manager);
        manager.navigating("tab", "child-frame");
        manager.closed("tab");
        assert!(manager.pending("tab").is_none());
        assert_eq!(shell.events(), vec![opened("tab", &by_page)]);

        open(&manager, &fallback, DialogType::Beforeunload);
        let by_navigation = held(&manager);
        manager.navigating("tab", "tab");
        manager.closed("tab");

        open(&manager, &fallback, DialogType::Prompt);
        let closed_first = held(&manager);
        manager.closed("tab");
        manager.navigating("tab", "tab");

        open(&manager, &fallback, DialogType::Confirm);
        let by_commit = held(&manager);
        manager.committed("tab", "tab", "loader-2");
        assert!(manager.pending("tab").is_none());

        open(&manager, &fallback, DialogType::Alert);
        let unexplained = held(&manager);
        manager.closed("tab");
        let closed_at = Instant::now();
        assert!(manager.lock().sweep(closed_at, VIEWER_GRACE).is_empty());
        assert_eq!(shell.events().len(), 9, "the cause is not known yet");
        manager.lock().sweep(closed_at + CLOSE_GRACE, VIEWER_GRACE);

        assert!(fallback.calls().is_empty());
        assert_eq!(
            shell.events(),
            vec![
                opened("tab", &by_page),
                closed("tab", &by_page, DialogClosedBy::Page),
                opened("tab", &by_navigation),
                closed("tab", &by_navigation, DialogClosedBy::Navigation),
                opened("tab", &closed_first),
                closed("tab", &closed_first, DialogClosedBy::Navigation),
                opened("tab", &by_commit),
                closed("tab", &by_commit, DialogClosedBy::Navigation),
                opened("tab", &unexplained),
                closed("tab", &unexplained, DialogClosedBy::Page),
            ]
        );
    }

    #[test]
    fn sequential_dialogs_queue_and_open_in_order() {
        let (manager, shell, answer) = shell_tab(true);
        let fallback = FakeAnswer::default();
        open(&manager, &fallback, DialogType::Alert);
        let first = held(&manager);
        shell.viewer.store(false, Ordering::SeqCst);
        manager.arm(false, None).unwrap();
        open(&manager, &fallback, DialogType::Confirm);
        assert!(
            fallback.calls().is_empty(),
            "a queued dialog must not answer the showing one"
        );
        assert_eq!(held(&manager), first);
        assert_eq!(shell.events(), vec![opened("tab", &first)]);

        respond_as(&manager, &first, true, DialogClosedBy::User).unwrap();
        manager.closed("tab");
        let second = held(&manager);
        assert_eq!(second.kind, DialogKind::Confirm);
        assert_eq!(
            shell.events(),
            vec![
                opened("tab", &first),
                closed("tab", &first, DialogClosedBy::User),
                opened("tab", &second),
            ]
        );
        assert_eq!(answer.calls(), vec![(true, None)]);
    }

    #[test]
    fn a_held_dialog_auto_resolves_after_the_viewer_is_gone_for_the_grace_period() {
        let (manager, shell, answer) = shell_tab(true);
        open(&manager, &FakeAnswer::default(), DialogType::Confirm);
        let dialog = held(&manager);
        let start = Instant::now();
        let sweep = |at: Duration| manager.lock().sweep(start + at, VIEWER_GRACE);

        assert!(sweep(Duration::ZERO).is_empty());
        shell.viewer.store(false, Ordering::SeqCst);
        assert!(sweep(Duration::from_secs(1)).is_empty());
        assert!(sweep(Duration::from_secs(30)).is_empty());
        shell.viewer.store(true, Ordering::SeqCst);
        assert!(
            sweep(Duration::from_secs(31)).is_empty(),
            "a returning viewer resets the grace"
        );
        shell.viewer.store(false, Ordering::SeqCst);
        assert!(sweep(Duration::from_secs(32)).is_empty());
        assert!(sweep(Duration::from_secs(61)).is_empty());
        assert_eq!(
            sweep(Duration::from_secs(62)),
            vec![Expired {
                tab_id: "tab".into(),
                dialog_id: dialog.dialog_id.clone(),
                accept: false,
            }]
        );

        respond_as(&manager, &dialog, false, DialogClosedBy::Timeout).unwrap();
        manager.closed("tab");
        assert_eq!(answer.calls(), vec![(false, None)]);
        assert_eq!(
            shell.events().last(),
            Some(&closed("tab", &dialog, DialogClosedBy::Timeout))
        );
        let reports = manager.take_reports_for("tab");
        assert_eq!(reports.len(), 1);
        assert!(reports[0].automatic);
        assert_eq!(reports[0].action, DialogAction::Dismissed);

        shell.viewer.store(true, Ordering::SeqCst);
        open(&manager, &FakeAnswer::default(), DialogType::Beforeunload);
        shell.viewer.store(false, Ordering::SeqCst);
        let detached = Instant::now();
        assert!(manager.lock().sweep(detached, VIEWER_GRACE).is_empty());
        let expired = manager.lock().sweep(detached + VIEWER_GRACE, VIEWER_GRACE);
        assert!(
            expired[0].accept,
            "an abandoned beforeunload lets the page go"
        );
    }

    #[test]
    fn an_answer_whose_closed_event_is_lost_is_closed_after_a_grace() {
        let (manager, shell, _answer) = shell_tab(true);
        open(&manager, &FakeAnswer::default(), DialogType::Alert);
        let dialog = held(&manager);
        respond_as(&manager, &dialog, true, DialogClosedBy::Agent).unwrap();
        let answered = Instant::now();
        assert!(manager.lock().sweep(answered, VIEWER_GRACE).is_empty());
        assert_eq!(shell.events().len(), 1);
        manager.lock().sweep(answered + CLOSE_GRACE, VIEWER_GRACE);
        assert_eq!(
            shell.events(),
            vec![
                opened("tab", &dialog),
                closed("tab", &dialog, DialogClosedBy::Agent)
            ]
        );
    }

    #[test]
    fn a_replaced_runtime_forgets_held_dialogs_without_answering_them() {
        let (manager, shell, answer) = shell_tab(true);
        open(&manager, &FakeAnswer::default(), DialogType::Confirm);
        let dialog = held(&manager);
        shell.current.store(false, Ordering::SeqCst);
        assert!(manager.pending("tab").is_none());
        assert!(matches!(
            respond_as(&manager, &dialog, true, DialogClosedBy::User),
            Err(PromptError::Stale)
        ));
        assert!(manager
            .lock()
            .sweep(Instant::now(), VIEWER_GRACE)
            .is_empty());
        assert!(manager.lock().tabs.is_empty());
        assert!(answer.calls().is_empty());
        assert_eq!(shell.events(), vec![opened("tab", &dialog)]);
    }

    #[test]
    fn prevent_further_dialogs_lasts_for_the_current_document() {
        let (manager, shell, answer) = shell_tab(true);
        let fallback = FakeAnswer::default();
        manager.committed("tab", "tab", "document-1");
        open(&manager, &fallback, DialogType::Confirm);
        let first = held(&manager);
        manager
            .respond(
                "tab",
                &first.dialog_id,
                false,
                None,
                true,
                DialogClosedBy::User,
            )
            .unwrap();
        manager.closed("tab");

        open(&manager, &fallback, DialogType::Prompt);
        assert_eq!(
            fallback.calls(),
            vec![(false, None)],
            "suppressed: dismissed at once"
        );
        manager.closed("tab");
        open(&manager, &fallback, DialogType::Beforeunload);
        let unload = held(&manager);
        respond_as(&manager, &unload, false, DialogClosedBy::User).unwrap();
        manager.closed("tab");

        manager.committed("tab", "tab", "document-2");
        open(&manager, &fallback, DialogType::Confirm);
        let next_document = held(&manager);
        assert_eq!(fallback.calls().len(), 1);
        assert_eq!(answer.calls(), vec![(false, None), (false, None)]);
        assert_eq!(
            shell.events(),
            vec![
                opened("tab", &first),
                closed("tab", &first, DialogClosedBy::User),
                opened("tab", &unload),
                closed("tab", &unload, DialogClosedBy::User),
                opened("tab", &next_document),
            ]
        );
    }

    #[test]
    fn a_failed_answer_can_be_retried_and_a_vanished_dialog_is_stale() {
        let (manager, shell, answer) = shell_tab(true);
        open(&manager, &FakeAnswer::default(), DialogType::Confirm);
        let dialog = held(&manager);
        *answer.fail.lock().unwrap() = Some(AnswerError::Failed("transport closed".into()));
        let Err(PromptError::Failed(error)) =
            respond_as(&manager, &dialog, true, DialogClosedBy::User)
        else {
            panic!("a failed CDP answer is reported");
        };
        assert!(error.contains("transport closed"), "{error}");
        assert_eq!(held(&manager), dialog, "the user can answer again");
        respond_as(&manager, &dialog, true, DialogClosedBy::User).unwrap();
        manager.closed("tab");

        open(&manager, &FakeAnswer::default(), DialogType::Alert);
        let vanished = held(&manager);
        *answer.fail.lock().unwrap() = Some(AnswerError::NotShowing);
        assert!(matches!(
            respond_as(&manager, &vanished, true, DialogClosedBy::User),
            Err(PromptError::Stale)
        ));
        assert!(manager.pending("tab").is_none());
        manager.closed("tab");
        assert_eq!(
            shell.events().last(),
            Some(&closed("tab", &vanished, DialogClosedBy::Page))
        );
    }

    #[test]
    fn frame_origin_comes_from_the_frame_url() {
        assert_eq!(
            frame_origin("https://example.com:8443/path?q=1"),
            "https://example.com:8443"
        );
        assert_eq!(frame_origin("http://127.0.0.1:9/a"), "http://127.0.0.1:9");
        assert_eq!(
            frame_origin("https://user:pw@example.com/"),
            "https://example.com"
        );
        assert_eq!(frame_origin("data:text/html,<p>hi"), "data:");
        assert_eq!(frame_origin("about:blank"), "about:");
        assert_eq!(frame_origin("not a url"), "");
    }

    #[test]
    fn a_tab_scoped_arm_is_consumed_only_by_that_tabs_next_dialog() {
        let manager = DialogManager::default();
        manager
            .arm_for("agent-tab", true, Some("for agent tab".into()))
            .unwrap();
        let other = FakeAnswer::default();
        manager.opening(
            "other-tab",
            &other,
            DialogType::Prompt,
            "?",
            "",
            "frame",
            "https://a.test/",
        );
        manager.closed("other-tab");
        let mine = FakeAnswer::default();
        manager.opening(
            "agent-tab",
            &mine,
            DialogType::Prompt,
            "?",
            "",
            "frame",
            "https://a.test/",
        );
        manager.closed("agent-tab");
        manager.opening(
            "agent-tab",
            &mine,
            DialogType::Prompt,
            "?",
            "",
            "frame",
            "https://a.test/",
        );
        assert_eq!(other.calls(), vec![(false, None)]);
        assert_eq!(
            mine.calls(),
            vec![(true, Some("for agent tab".to_string())), (false, None)]
        );
        let reports = manager.take_reports_for("agent-tab");
        assert!(!reports[0].automatic);
        assert!(reports[1].automatic);
        assert!(manager.take_reports_for("other-tab")[0].automatic);
    }

    #[test]
    fn beforeunload_answers_keep_the_close_intent_in_step() {
        let (manager, shell, answer) = shell_tab(true);
        let fallback = FakeAnswer::default();
        open(&manager, &fallback, DialogType::Beforeunload);
        let stay = held(&manager);
        respond_as(&manager, &stay, false, DialogClosedBy::User).unwrap();
        manager.closed("tab");
        open(&manager, &fallback, DialogType::Beforeunload);
        let failed = held(&manager);
        *answer.fail.lock().unwrap() = Some(AnswerError::Failed("transport closed".into()));
        assert!(respond_as(&manager, &failed, false, DialogClosedBy::User).is_err());
        respond_as(&manager, &failed, true, DialogClosedBy::Timeout).unwrap();
        manager.closed("tab");
        open(&manager, &fallback, DialogType::Confirm);
        let confirm = held(&manager);
        respond_as(&manager, &confirm, false, DialogClosedBy::User).unwrap();
        assert_eq!(
            *shell.unloads.lock().unwrap(),
            vec![("tab".to_string(), false), ("tab".to_string(), true)],
            "Stay clears the close intent, Leave refreshes it, a failed answer and other dialogs do neither"
        );
    }

    #[test]
    fn a_user_close_holds_beforeunload_without_a_viewer_until_answered() {
        let (manager, shell, answer) = shell_tab(false);
        let fallback = FakeAnswer::default();
        shell.closing.store(true, Ordering::SeqCst);
        open(&manager, &fallback, DialogType::Beforeunload);
        let dialog = held(&manager);
        assert!(fallback.calls().is_empty(), "the close waits for the user");
        assert_eq!(shell.events(), vec![opened("tab", &dialog)]);
        let start = Instant::now();
        for seconds in [0, 31, 120, 600] {
            assert!(
                manager
                    .lock()
                    .sweep(start + Duration::from_secs(seconds), VIEWER_GRACE)
                    .is_empty(),
                "no viewer ever left it, so it never times out ({seconds} s)"
            );
        }
        shell.viewer.store(true, Ordering::SeqCst);
        manager
            .lock()
            .sweep(start + Duration::from_secs(601), VIEWER_GRACE);
        shell.viewer.store(false, Ordering::SeqCst);
        assert!(manager
            .lock()
            .sweep(start + Duration::from_secs(602), VIEWER_GRACE)
            .is_empty());
        assert_eq!(
            manager
                .lock()
                .sweep(start + Duration::from_secs(632), VIEWER_GRACE),
            vec![Expired {
                tab_id: "tab".into(),
                dialog_id: dialog.dialog_id.clone(),
                accept: true,
            }],
            "once a viewer saw it and left, the grace applies"
        );
        respond_as(&manager, &dialog, false, DialogClosedBy::User).unwrap();
        manager.closed("tab");
        assert_eq!(answer.calls(), vec![(false, None)]);
        assert_eq!(
            *shell.unloads.lock().unwrap(),
            vec![("tab".to_string(), false)]
        );

        open(&manager, &fallback, DialogType::Confirm);
        assert_eq!(
            fallback.calls(),
            vec![(false, None)],
            "other dialogs keep the rules"
        );
        manager.closed("tab");
        shell.closing.store(false, Ordering::SeqCst);
        open(&manager, &fallback, DialogType::Beforeunload);
        assert_eq!(
            fallback.calls(),
            vec![(false, None), (true, None)],
            "an agent or page close is auto-accepted without a viewer"
        );
    }

    #[test]
    fn a_users_beforeunload_keeps_the_agents_arm_for_the_next_dialog() {
        let (manager, shell, answer) = shell_tab(false);
        let fallback = FakeAnswer::default();
        manager
            .arm_for("tab", true, Some("agent text".into()))
            .unwrap();
        shell.closing.store(true, Ordering::SeqCst);
        open(&manager, &fallback, DialogType::Beforeunload);
        let unload = held(&manager);
        assert!(fallback.calls().is_empty(), "the close waits for the user");
        respond_as(&manager, &unload, false, DialogClosedBy::User).unwrap();
        manager.closed("tab");
        shell.closing.store(false, Ordering::SeqCst);
        shell.viewer.store(true, Ordering::SeqCst);
        open(&manager, &fallback, DialogType::Beforeunload);
        let navigation = held(&manager);
        respond_as(&manager, &navigation, true, DialogClosedBy::User).unwrap();
        manager.closed("tab");
        open(&manager, &fallback, DialogType::Prompt);
        assert_eq!(
            fallback.calls(),
            vec![(true, Some("agent text".to_string()))],
            "the arm answers the next dialog that is not the user's"
        );
        assert_eq!(answer.calls(), vec![(false, None), (true, None)]);
        assert!(!manager.take_reports_for("tab")[0].automatic);
    }

    #[test]
    fn a_commit_ends_the_held_dialog_and_drops_the_queued_ones() {
        let (manager, shell, answer) = shell_tab(true);
        let fallback = FakeAnswer::default();
        open(&manager, &fallback, DialogType::Alert);
        let first = held(&manager);
        open(&manager, &fallback, DialogType::Confirm);
        open(&manager, &fallback, DialogType::Prompt);
        assert_eq!(shell.events(), vec![opened("tab", &first)]);
        manager.committed("tab", "tab", "document-2");
        assert!(manager.pending("tab").is_none());
        assert_eq!(
            shell.events(),
            vec![
                opened("tab", &first),
                closed("tab", &first, DialogClosedBy::Navigation)
            ],
            "queued dialogs died with the document and are never shown"
        );
        open(&manager, &fallback, DialogType::Confirm);
        let fresh = held(&manager);
        assert_eq!(shell.events().last(), Some(&opened("tab", &fresh)));
        assert!(fallback.calls().is_empty());
        assert!(answer.calls().is_empty());
    }

    #[test]
    fn srcdoc_and_blank_frames_show_the_origin_of_their_parent() {
        let (manager, _shell, _answer) = shell_tab(true);
        let fallback = FakeAnswer::default();
        manager.frame_navigated("tab", "tab", None, "https://site.test/page");
        manager.frame_navigated("tab", "srcdoc", Some("tab"), "about:srcdoc");
        manager.frame_navigated("tab", "blank", Some("srcdoc"), "about:blank");
        manager.frame_navigated("tab", "other", Some("tab"), "https://other.test/frame");
        for (frame, url, origin) in [
            ("srcdoc", "about:srcdoc", "https://site.test"),
            ("blank", "about:blank", "https://site.test"),
            ("other", "https://other.test/frame", "https://other.test"),
            ("unknown", "about:blank", "about:"),
            ("tab", "data:text/html,x", "data:"),
        ] {
            manager.opening("tab", &fallback, DialogType::Alert, "hi", "", frame, url);
            let dialog = held(&manager);
            assert_eq!(dialog.frame_origin, origin, "{frame} {url}");
            respond_as(&manager, &dialog, true, DialogClosedBy::User).unwrap();
            manager.closed("tab");
        }
        manager.committed("tab", "tab", "document-2");
        manager.opening(
            "tab",
            &fallback,
            DialogType::Alert,
            "hi",
            "",
            "srcdoc",
            "about:srcdoc",
        );
        assert_eq!(
            held(&manager).frame_origin,
            "about:",
            "frames of the previous document are forgotten"
        );
    }
}
