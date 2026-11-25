use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use headless_chrome::browser::transport::CommandDeadlineGuard;
use headless_chrome::protocol::cdp::types::Event;
use headless_chrome::protocol::cdp::{Page, Runtime, DOM};
use headless_chrome::Tab;

use super::downloads::{files, random_id, RuntimeFiles};
use super::events::{now_ms, Chooser, ChooserClosedBy, ChooserMode, ShellEvent};
use super::journal::HumanActivityKind;
use super::uploads::lock;
use super::{PromptError, TabInstall};
use crate::RuntimeOwnership;

const DESCRIBE_DEADLINE: Duration = Duration::from_millis(1500);
const RELEASE_DEADLINE: Duration = Duration::from_millis(500);
const OBJECT_GROUP: &str = "refact-shell-chooser";

static INTERCEPTING: LazyLock<Mutex<Vec<Weak<Tab>>>> = LazyLock::new(|| Mutex::new(Vec::new()));
static LISTENING: LazyLock<Mutex<Vec<Weak<Tab>>>> = LazyLock::new(|| Mutex::new(Vec::new()));

fn known(list: &Mutex<Vec<Weak<Tab>>>, tab: &Tab) -> bool {
    let mut tabs = lock(list);
    tabs.retain(|known| known.strong_count() > 0);
    tabs.iter().any(|known| std::ptr::eq(known.as_ptr(), tab))
}

fn remember(list: &Mutex<Vec<Weak<Tab>>>, tab: &Arc<Tab>) {
    if !known(list, tab) {
        lock(list).push(Arc::downgrade(tab));
    }
}

/// A chooser the page opened that the agent did not claim; it waits for the user.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingChooser {
    pub chooser: Chooser,
    pub tab_id: String,
    pub frame_id: String,
    pub backend_node_id: u32,
    /// The input in the document that opened the chooser; it stops resolving once that
    /// document is gone, so files can never land in a later page.
    pub object_id: Option<String>,
    pub route: super::oopif::FrameRoute,
    pub epoch: u64,
}

#[derive(Default)]
pub struct Choosers(Mutex<HashMap<String, PendingChooser>>);

impl Choosers {
    fn map(&self) -> MutexGuard<'_, HashMap<String, PendingChooser>> {
        lock(&self.0)
    }

    #[cfg(test)]
    fn open(&self, pending: PendingChooser) -> Option<PendingChooser> {
        self.map().insert(pending.tab_id.clone(), pending)
    }

    pub fn pending(&self, tab_id: &str, chooser_id: &str, epoch: u64) -> Option<PendingChooser> {
        self.map()
            .get(tab_id)
            .filter(|pending| pending.chooser.chooser_id == chooser_id && pending.epoch == epoch)
            .cloned()
    }

    pub(super) fn take(&self, tab_id: &str, chooser_id: &str) -> Option<PendingChooser> {
        let mut map = self.map();
        map.get(tab_id)
            .is_some_and(|pending| pending.chooser.chooser_id == chooser_id)
            .then(|| map.remove(tab_id))
            .flatten()
    }

    /// The tab's chooser if it lived in `frame` (any frame when `None`).
    pub(super) fn take_frame(&self, tab_id: &str, frame: Option<&str>) -> Option<PendingChooser> {
        let mut map = self.map();
        map.get(tab_id)
            .is_some_and(|pending| frame.is_none_or(|frame| pending.frame_id == frame))
            .then(|| map.remove(tab_id))
            .flatten()
    }

    pub(super) fn prune(&self, stale: impl Fn(&PendingChooser) -> bool) -> Vec<PendingChooser> {
        let mut map = self.map();
        let tabs: Vec<String> = map
            .iter()
            .filter(|(_, pending)| stale(pending))
            .map(|(tab_id, _)| tab_id.clone())
            .collect();
        tabs.iter()
            .filter_map(|tab_id| map.remove(tab_id))
            .collect()
    }
}

/// Every project tab intercepts file choosers: the agent's armed chooser wins, any other
/// waits for the user instead of opening a native dialog on the engine's host.
pub fn install(context: &TabInstall<'_>) -> Result<(), String> {
    let Some(runtime_files) = files(context.ownership) else {
        return Ok(());
    };
    runtime_files.start(context.ownership);
    runtime_files.register_tab(context.tab);
    context
        .tab
        .call_method(Page::SetInterceptFileChooserDialog {
            enabled: true,
            cancel: None,
        })
        .map_err(|error| format!("Failed to intercept file choosers: {error}"))?;
    remember(&INTERCEPTING, context.tab);
    if known(&LISTENING, context.tab) {
        return Ok(());
    }
    let owner = Arc::downgrade(context.ownership);
    let me = Arc::downgrade(context.tab);
    let tab_id = context.tab.get_target_id().to_owned();
    context
        .tab
        .add_event_listener(Arc::new(move |event: &Event| {
            let Some(ownership) = owner
                .upgrade()
                .filter(|owner| owner.is_current_generation())
            else {
                return;
            };
            let Some(files) = files(&ownership) else {
                return;
            };
            if files
                .tab(&tab_id)
                .is_some_and(|tab| std::ptr::eq(Arc::as_ptr(&tab), me.as_ptr()))
            {
                page_event(&ownership, files, &tab_id, event);
            }
        }))
        .map_err(|error| format!("Failed to add file chooser listener: {error}"))?;
    remember(&LISTENING, context.tab);
    Ok(())
}

/// Replaces `set_file_chooser_dialog_interception(false)` after an agent chooser: project tabs
/// keep intercepting so user choosers never fall back to a native dialog.
pub fn release_interception(tab: &Tab) -> Result<(), String> {
    if known(&INTERCEPTING, tab) {
        return Ok(());
    }
    tab.set_file_chooser_dialog_interception(false, None)
        .map_err(|error| error.to_string())
}

fn page_event(ownership: &RuntimeOwnership, files: &RuntimeFiles, tab_id: &str, event: &Event) {
    match event {
        Event::PageFrameAttached(event) => files.note_frame(&event.params.frame_id, tab_id),
        Event::PageFrameNavigated(event) => {
            let frame = &event.params.frame;
            files.note_frame(&frame.id, tab_id);
            let main = frame.parent_id.is_none();
            close_for_frame(
                ownership,
                files,
                tab_id,
                (!main).then_some(frame.id.as_str()),
            );
            if main {
                files.uploads().tab_navigated(tab_id, now_ms());
            }
        }
        Event::PageFrameDetached(event) => {
            close_for_frame(ownership, files, tab_id, Some(&event.params.frame_id));
            if event.params.reason == Page::FrameDetachedEventReasonOption::Remove {
                files.forget_frame(&event.params.frame_id);
            }
        }
        Event::AttachedToTarget(event) if event.params.target_info.Type == "iframe" => {
            files.note_frame(&event.params.target_info.target_id, tab_id)
        }
        _ => {}
    }
}

pub(super) fn child_frame_gone(
    ownership: &RuntimeOwnership,
    epoch: u64,
    tab_id: &str,
    frame: &str,
) {
    if let Some(files) = files(ownership) {
        let pending = {
            let mut map = files.choosers.map();
            if !map
                .get(tab_id)
                .is_some_and(|pending| pending.epoch == epoch && pending.frame_id == frame)
            {
                return;
            }
            map.remove(tab_id)
        };
        if let Some(pending) = pending {
            closed(ownership, files, &pending, ChooserClosedBy::Navigation);
        }
    }
}

fn close_for_frame(
    ownership: &RuntimeOwnership,
    files: &RuntimeFiles,
    tab_id: &str,
    frame: Option<&str>,
) {
    if let Some(pending) = files.choosers.take_frame(tab_id, frame) {
        closed(ownership, files, &pending, ChooserClosedBy::Navigation);
    }
}

fn closed(
    ownership: &RuntimeOwnership,
    files: &RuntimeFiles,
    pending: &PendingChooser,
    by: ChooserClosedBy,
) {
    files
        .uploads()
        .chooser_gone(&pending.chooser.chooser_id, now_ms());
    files.wake();
    if by != ChooserClosedBy::Navigation {
        release_input(files, pending);
    }
    if let Some(events) = ownership.shell_events() {
        events.publish_in_epoch(
            pending.epoch,
            ShellEvent::FileChooserClosed {
                tab_id: pending.tab_id.clone(),
                chooser_id: pending.chooser.chooser_id.clone(),
                by,
            },
        );
    }
}

fn release_input(files: &RuntimeFiles, pending: &PendingChooser) {
    let (Some(object_id), Some(tab)) = (&pending.object_id, files.tab(&pending.tab_id)) else {
        return;
    };
    let _deadline = CommandDeadlineGuard::local(Instant::now() + RELEASE_DEADLINE);
    let _ = pending.route.call(
        &tab,
        Runtime::ReleaseObject {
            object_id: object_id.clone(),
        },
    );
}

#[derive(Debug, Default, PartialEq)]
struct InputDescription {
    accept: Vec<String>,
    directory: bool,
    frame_origin: String,
    object_id: Option<String>,
}

/// Unclaimed `Page.fileChooserOpened` (the agent's armed chooser has priority in lib.rs).
pub fn opened(
    ownership: &RuntimeOwnership,
    tab_id: &str,
    epoch: u64,
    event: &headless_chrome::protocol::cdp::Page::events::FileChooserOpenedEvent,
) {
    let Some(tab) = files(ownership).and_then(|files| files.tab(tab_id)) else {
        return;
    };
    opened_in(
        ownership,
        &tab,
        epoch,
        event,
        super::oopif::FrameRoute::local(&tab),
    );
}

pub(super) fn opened_in(
    ownership: &RuntimeOwnership,
    tab: &Tab,
    epoch: u64,
    event: &Page::events::FileChooserOpenedEvent,
    route: super::oopif::FrameRoute,
) {
    let tab_id = tab.get_target_id();
    let (Some(files), Some(events)) = (files(ownership), ownership.shell_events()) else {
        return;
    };
    let Some(backend_node_id) = event.params.backend_node_id else {
        return;
    };
    files.note_frame(&event.params.frame_id, tab_id);
    let input = describe(tab, &route, backend_node_id, &event.params.frame_id);
    let multiple = input.directory
        || event.params.mode == Page::FileChooserOpenedEventModeOption::SelectMultiple;
    let pending = PendingChooser {
        chooser: Chooser {
            chooser_id: random_id(),
            mode: if multiple {
                ChooserMode::Multiple
            } else {
                ChooserMode::Single
            },
            accept: input.accept,
            directory: input.directory,
            frame_origin: input.frame_origin,
            opened_ms: now_ms(),
        },
        tab_id: tab_id.to_owned(),
        frame_id: event.params.frame_id.clone(),
        backend_node_id,
        object_id: input.object_id,
        route,
        epoch,
    };
    let previous = {
        let mut map = files.choosers.map();
        if !ownership.is_connection_epoch(epoch) {
            return;
        }
        map.insert(pending.tab_id.clone(), pending.clone())
    };
    if let Some(previous) = previous {
        closed(ownership, files, &previous, ChooserClosedBy::Cancel);
    }
    events.publish_in_epoch(
        epoch,
        ShellEvent::FileChooserOpened {
            tab_id: pending.tab_id,
            chooser: pending.chooser,
        },
    );
}

/// `chooser/cancel`: the user dismissed the prompt; the page keeps its current files.
pub fn cancel(
    ownership: &RuntimeOwnership,
    tab_id: &str,
    chooser_id: &str,
) -> Result<(), PromptError> {
    let files = files(ownership).ok_or(PromptError::Stale)?;
    let pending = files
        .choosers
        .take(tab_id, chooser_id)
        .ok_or(PromptError::Stale)?;
    closed(ownership, files, &pending, ChooserClosedBy::Cancel);
    if pending.epoch != ownership.connection_epoch() {
        return Err(PromptError::Stale);
    }
    ownership
        .shell_journal()
        .record_human(tab_id, HumanActivityKind::FileChooser);
    Ok(())
}

/// The user's files were set on the input.
pub fn committed(ownership: &RuntimeOwnership, tab_id: &str, chooser_id: &str) {
    if let Some(files) = files(ownership) {
        if let Some(pending) = files.choosers.take(tab_id, chooser_id) {
            closed(ownership, files, &pending, ChooserClosedBy::User);
        }
    }
    ownership
        .shell_journal()
        .record_human(tab_id, HumanActivityKind::FileChooser);
}

/// The chooser's input is gone; nothing can be set on it any more.
pub fn target_gone(ownership: &RuntimeOwnership, tab_id: &str, chooser_id: &str) {
    if let Some(files) = files(ownership) {
        if let Some(pending) = files.choosers.take(tab_id, chooser_id) {
            closed(ownership, files, &pending, ChooserClosedBy::Cancel);
        }
    }
}

fn describe(
    tab: &Tab,
    route: &super::oopif::FrameRoute,
    backend_node_id: u32,
    frame_id: &str,
) -> InputDescription {
    let _deadline = CommandDeadlineGuard::local(Instant::now() + DESCRIBE_DEADLINE);
    let attributes = route
        .call(
            tab,
            DOM::DescribeNode {
                node_id: None,
                backend_node_id: Some(backend_node_id),
                object_id: None,
                depth: None,
                pierce: None,
            },
        )
        .ok()
        .and_then(|described| described.node.attributes)
        .unwrap_or_default();
    let (accept, directory) = input_attributes(&attributes);
    let frame_origin = route
        .call(tab, Page::GetFrameTree(None))
        .ok()
        .and_then(|tree| find_frame(&tree.frame_tree, frame_id).map(frame_origin))
        .unwrap_or_default();
    let object_id = route
        .call(
            tab,
            DOM::ResolveNode {
                node_id: None,
                backend_node_id: Some(backend_node_id),
                object_group: Some(OBJECT_GROUP.to_owned()),
                execution_context_id: None,
            },
        )
        .ok()
        .and_then(|resolved| resolved.object.object_id);
    InputDescription {
        accept,
        directory,
        frame_origin,
        object_id,
    }
}

/// `Ok(false)` when the chooser's input has left its document.
pub fn set_input_files(
    tab: &Tab,
    route: &super::oopif::FrameRoute,
    input: &str,
    paths: &[String],
) -> Result<bool, String> {
    let connected = route.call(
        tab,
        Runtime::CallFunctionOn {
            function_declaration:
                "function() { return this.isConnected === true && this.type === 'file'; }".into(),
            object_id: Some(input.to_owned()),
            arguments: None,
            silent: Some(true),
            return_by_value: Some(true),
            generate_preview: None,
            user_gesture: None,
            await_promise: None,
            execution_context_id: None,
            object_group: None,
            throw_on_side_effect: None,
            unique_context_id: None,
            serialization_options: None,
        },
    )?;
    if connected.result.value != Some(serde_json::Value::Bool(true)) {
        return Ok(false);
    }
    route
        .call(
            tab,
            DOM::SetFileInputFiles {
                files: paths.to_vec(),
                node_id: None,
                backend_node_id: None,
                object_id: Some(input.to_owned()),
            },
        )
        .map(|_| true)
}

fn input_attributes(attributes: &[String]) -> (Vec<String>, bool) {
    let mut accept = Vec::new();
    let mut directory = false;
    for pair in attributes.chunks(2) {
        let value = pair.get(1).map(String::as_str).unwrap_or_default();
        match pair[0].to_ascii_lowercase().as_str() {
            "accept" => {
                accept = value
                    .split(',')
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
                    .collect()
            }
            "webkitdirectory" => directory = true,
            _ => {}
        }
    }
    (accept, directory)
}

fn find_frame<'a>(tree: &'a Page::FrameTree, frame_id: &str) -> Option<&'a Page::Frame> {
    if tree.frame.id == frame_id {
        return Some(&tree.frame);
    }
    tree.child_frames
        .iter()
        .flatten()
        .find_map(|child| find_frame(child, frame_id))
}

fn frame_origin(frame: &Page::Frame) -> String {
    if !frame.security_origin.is_empty() && frame.security_origin != "://" {
        return frame.security_origin.clone();
    }
    url::Url::parse(&frame.url)
        .map(|url| url.origin().ascii_serialization())
        .unwrap_or_else(|_| "null".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending(tab_id: &str, chooser_id: &str, frame_id: &str, epoch: u64) -> PendingChooser {
        PendingChooser {
            chooser: Chooser {
                chooser_id: chooser_id.into(),
                mode: ChooserMode::Single,
                accept: Vec::new(),
                directory: false,
                frame_origin: String::new(),
                opened_ms: 1,
            },
            tab_id: tab_id.into(),
            frame_id: frame_id.into(),
            backend_node_id: 1,
            object_id: None,
            route: Default::default(),
            epoch,
        }
    }

    #[test]
    fn input_attributes_give_accept_types_and_folder_mode() {
        let attributes: Vec<String> = [
            "type",
            "file",
            "ACCEPT",
            "image/*, .pdf ,",
            "webkitdirectory",
            "",
        ]
        .map(str::to_owned)
        .to_vec();
        assert_eq!(
            input_attributes(&attributes),
            (vec!["image/*".to_owned(), ".pdf".to_owned()], true)
        );
        assert_eq!(
            input_attributes(&["multiple".to_owned()]),
            (Vec::new(), false)
        );
    }

    #[test]
    fn a_pending_chooser_answers_only_to_its_id_and_epoch() {
        let choosers = Choosers::default();
        assert_eq!(choosers.open(pending("tab", "first", "main", 2)), None);
        let replaced = choosers.open(pending("tab", "second", "child", 2));
        assert_eq!(
            replaced.map(|old| old.chooser.chooser_id).as_deref(),
            Some("first")
        );
        assert!(choosers.pending("tab", "first", 2).is_none());
        assert!(choosers.pending("tab", "second", 3).is_none());
        assert!(choosers.pending("other", "second", 2).is_none());
        assert!(choosers.pending("tab", "second", 2).is_some());
        assert!(choosers.take("tab", "first").is_none());
        assert!(choosers.take_frame("tab", Some("main")).is_none());
        assert_eq!(
            choosers
                .take_frame("tab", Some("child"))
                .map(|p| p.chooser.chooser_id)
                .as_deref(),
            Some("second")
        );
        choosers.open(pending("tab", "third", "child", 2));
        assert!(choosers.take_frame("tab", None).is_some());
        assert!(choosers.take("tab", "third").is_none());
        choosers.open(pending("a", "x", "main", 1));
        choosers.open(pending("b", "y", "main", 2));
        let pruned = choosers.prune(|pending| pending.epoch != 2);
        assert_eq!(pruned.len(), 1);
        assert_eq!(pruned[0].tab_id, "a");
        assert!(choosers.pending("b", "y", 2).is_some());
    }

    #[test]
    fn frame_origin_prefers_the_security_origin() {
        let frame = |url: &str, security_origin: &str| -> Page::Frame {
            serde_json::from_value(serde_json::json!({
                "id": "f", "loaderId": "l", "url": url, "domainAndRegistry": "",
                "securityOrigin": security_origin, "mimeType": "text/html",
                "secureContextType": "Secure", "crossOriginIsolatedContextType": "NotIsolated",
                "gatedAPIFeatures": [],
            }))
            .unwrap()
        };
        assert_eq!(
            frame_origin(&frame("about:blank", "https://parent.test")),
            "https://parent.test"
        );
        assert_eq!(
            frame_origin(&frame("https://site.test:8443/a?b", "")),
            "https://site.test:8443"
        );
        assert_eq!(frame_origin(&frame("data:text/html,hi", "://")), "null");
    }
}
