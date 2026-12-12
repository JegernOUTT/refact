use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use headless_chrome::Tab;
use headless_chrome::protocol::cdp::types::Event;
use headless_chrome::protocol::cdp::{DOM, Page, Runtime, Target};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{ElementHandle, FrameTree, HandleError, HandleRegistry, RefRegistry, wrapped_bootstrap};

pub const UTILITY_WORLD_NAME: &str = "__refact_utility__";
pub const BINDING_NAME: &str = "__refact_binding";
pub const INJECTED_INSTANCE_NAME: &str = "__refact_injected__";

pub type BindingCallback = Arc<dyn Fn(BindingCall) + Send + Sync>;

const OVERLAY_BINDING: &str = "overlay";
const MAX_OVERLAY_SELECTOR_CHARS: usize = 512;
const MAX_OVERLAY_TEXT_CHARS: usize = 500;
const MAX_OVERLAY_ANNOTATIONS: usize = 100;

static NEXT_PICKER_TOKEN: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct OverlayBox {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OverlayPick {
    pub selector: String,
    #[serde(rename = "innerText")]
    pub inner_text: String,
    pub bbox: OverlayBox,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverlayAnnotationKind {
    Element,
    Rect,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OverlayAnnotation {
    pub index: u32,
    #[serde(rename = "type")]
    pub kind: OverlayAnnotationKind,
    pub selector: String,
    #[serde(rename = "innerText")]
    pub inner_text: String,
    #[serde(default)]
    pub caption: String,
    pub bbox: OverlayBox,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct OverlayPicker {
    pub active: bool,
    pub token: u64,
    pub picked: Option<OverlayPick>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct OverlayAnnotations {
    pub active: bool,
    pub items: Vec<OverlayAnnotation>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct OverlaySelection {
    pub picker: OverlayPicker,
    pub annotations: OverlayAnnotations,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum OverlayReport {
    Picker {
        token: u64,
        picked: Option<OverlayPick>,
    },
    Annotations {
        token: u64,
        active: bool,
        items: Vec<OverlayAnnotation>,
    },
}

fn bounded(text: &mut String, max_chars: usize) {
    if let Some((end, _)) = text.char_indices().nth(max_chars) {
        text.truncate(end);
    }
}

impl OverlayBox {
    fn is_finite(&self) -> bool {
        [self.x, self.y, self.width, self.height]
            .iter()
            .all(|value| value.is_finite())
    }
}

impl OverlayPick {
    fn sanitized(mut self) -> Option<Self> {
        bounded(&mut self.selector, MAX_OVERLAY_SELECTOR_CHARS);
        bounded(&mut self.inner_text, MAX_OVERLAY_TEXT_CHARS);
        self.bbox.is_finite().then_some(self)
    }
}

impl OverlayAnnotation {
    fn sanitized(mut self) -> Option<Self> {
        bounded(&mut self.selector, MAX_OVERLAY_SELECTOR_CHARS);
        bounded(&mut self.inner_text, MAX_OVERLAY_TEXT_CHARS);
        bounded(&mut self.caption, MAX_OVERLAY_TEXT_CHARS);
        self.bbox.is_finite().then_some(self)
    }
}

pub trait HandleReleaser {
    fn release_scoped(&self, handle: &ElementHandle);
}

#[derive(Clone, Copy)]
pub struct TabHandleReleaser<'a> {
    world: &'a WorldManager,
    tab: &'a Tab,
}

impl HandleReleaser for TabHandleReleaser<'_> {
    fn release_scoped(&self, handle: &ElementHandle) {
        let _ = self.world.release_handle(self.tab, handle);
    }
}

pub struct ScopedHandle<R: HandleReleaser> {
    releaser: R,
    handle: Option<ElementHandle>,
}

pub type TabScopedHandle<'a> = ScopedHandle<TabHandleReleaser<'a>>;

impl<R: HandleReleaser> ScopedHandle<R> {
    pub fn new(releaser: R, handle: ElementHandle) -> Self {
        Self {
            releaser,
            handle: Some(handle),
        }
    }
}

impl<R: HandleReleaser> std::ops::Deref for ScopedHandle<R> {
    type Target = ElementHandle;

    fn deref(&self) -> &Self::Target {
        self.handle
            .as_ref()
            .expect("scoped element handle is only cleared while dropping")
    }
}

impl<R: HandleReleaser> Drop for ScopedHandle<R> {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            self.releaser.release_scoped(&handle);
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct BindingCall {
    pub tab_target_id: String,
    pub execution_context_id: Runtime::ExecutionContextId,
    pub payload: Value,
}

#[derive(Default)]
struct TabWorldState {
    installed: bool,
    listener_installed: bool,
    main_world_created: bool,
    frames: FrameTree,
    frame_contexts: HashMap<Page::FrameId, Runtime::ExecutionContextId>,
    context_frames: HashMap<Runtime::ExecutionContextId, Page::FrameId>,
    utility_contexts: HashSet<Runtime::ExecutionContextId>,
    utility_context_identities: HashMap<Runtime::ExecutionContextId, UtilityContextIdentity>,
    project_page: ProjectPage,
    project_navigation_observer: Option<ProjectNavigationObserver>,
    project_title_contexts: HashMap<Page::FrameId, ProjectTitleContext>,
    initialized_contexts: HashSet<Runtime::ExecutionContextId>,
    pointer_loader_events: std::collections::VecDeque<(String, String, String)>,
}

/// Called with the commit time and whether the navigation stayed within the document.
type ProjectNavigationObserver = Arc<dyn Fn(SystemTime, bool) + Send + Sync>;

struct UtilityContextIdentity {
    unique_id: String,
    frame_id: Option<Page::FrameId>,
}

struct ProjectTitleContext {
    numeric_id: Runtime::ExecutionContextId,
    unique_id: String,
    loader: Option<Arc<str>>,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct ProjectPage {
    root: Option<Arc<str>>,
    loader: Option<Arc<str>>,
    same_document: u64,
    pub(crate) url: Arc<str>,
    /// The URL before the latest commit: frames that may predate that commit carry it.
    pub(crate) previous_url: Arc<str>,
    pub(crate) cutoff: Option<SystemTime>,
}

impl ProjectPage {
    pub(crate) fn has_root(&self) -> bool {
        self.root.is_some() && self.loader.is_some()
    }

    fn seed(&mut self, id: &str, loader: &str, url: &str, fragment: Option<&str>) -> bool {
        if self.root.is_some() || self.cutoff.is_some() {
            return false;
        }
        self.root = Some(Arc::from(id));
        self.loader = Some(Arc::from(loader));
        self.url = bounded_url(url, fragment);
        true
    }

    fn committed(
        &mut self,
        id: &str,
        loader: &str,
        parent: Option<&str>,
        url: &str,
        fragment: Option<&str>,
        received: SystemTime,
    ) -> bool {
        if parent.is_some() || self.cutoff.is_some_and(|cutoff| received < cutoff) {
            return false;
        }
        self.root = Some(Arc::from(id));
        self.loader = Some(Arc::from(loader));
        self.same_document = 0;
        self.previous_url = std::mem::replace(&mut self.url, bounded_url(url, fragment));
        self.cutoff = Some(received);
        true
    }

    fn within_document(&mut self, id: &str, url: &str, received: SystemTime) -> bool {
        if self.root.as_deref() != Some(id) || self.cutoff.is_some_and(|cutoff| received < cutoff) {
            return false;
        }
        self.same_document += 1;
        self.previous_url = std::mem::replace(&mut self.url, bounded_url(url, None));
        self.cutoff = Some(received);
        true
    }

    fn detached(&mut self, id: &str, received: SystemTime) -> bool {
        if self.root.as_deref() != Some(id) || self.cutoff.is_some_and(|cutoff| received < cutoff) {
            return false;
        }
        *self = Self {
            cutoff: Some(received),
            ..Self::default()
        };
        true
    }

    #[cfg(test)]
    pub(crate) fn rooted(url: &str) -> Self {
        Self {
            root: Some(Arc::from("root")),
            loader: Some(Arc::from("loader")),
            url: Arc::from(url),
            ..Self::default()
        }
    }
}

pub(crate) fn bounded_url(url: &str, fragment: Option<&str>) -> Arc<str> {
    let fragment = fragment.unwrap_or_default();
    if url
        .encode_utf16()
        .chain(fragment.encode_utf16())
        .take(8193)
        .count()
        > 8192
    {
        Arc::from("")
    } else if fragment.is_empty() {
        Arc::from(url)
    } else {
        Arc::from(format!("{url}{fragment}"))
    }
}

#[derive(Default)]
struct WorldState {
    tabs: HashMap<String, TabWorldState>,
    binding_callbacks: HashMap<String, Vec<BindingCallback>>,
    overlays: HashMap<String, OverlayEntry>,
    pointer_receipts: HashMap<String, PointerReceipt>,
}

#[derive(Default)]
struct OverlayEntry {
    owner_epoch: u64,
    annotation_token: u64,
    selection: OverlaySelection,
}

#[derive(Clone, Default)]
pub struct WorldManager {
    state: Arc<Mutex<WorldState>>,
    listener_install: Arc<Mutex<()>>,
    pointer_loader_changed: Arc<std::sync::Condvar>,
    handles: HandleRegistry,
    pub(crate) refs: RefRegistry,
}

struct PointerReceipt {
    tab: String,
    context: i64,
    delivered: std::sync::mpsc::SyncSender<()>,
}

impl PointerReceipt {
    fn matches(&self, tab: &str, context: i64) -> bool {
        self.tab == tab && self.context == context
    }
}

pub(crate) enum HandleCallError {
    Handle(HandleError),
    LocalTimeout,
}

pub(crate) struct ArmedPointerReceipt {
    world: WorldManager,
    token: String,
    delivered: std::sync::mpsc::Receiver<()>,
}

impl ArmedPointerReceipt {
    pub(crate) fn token(&self) -> &str {
        &self.token
    }

    pub(crate) fn delivered(&self, wait: std::time::Duration) -> bool {
        self.delivered.recv_timeout(wait).is_ok()
    }
}

impl Drop for ArmedPointerReceipt {
    fn drop(&mut self) {
        self.world
            .state
            .lock()
            .unwrap()
            .pointer_receipts
            .remove(&self.token);
    }
}

fn pointer_loader_status(
    events: &std::collections::VecDeque<(String, String, String)>,
    frame: &str,
    initial: &str,
    milestone: &str,
) -> Option<bool> {
    let floor = events.iter().position(|(f, loader, event)| {
        f == frame && loader == initial && matches!(event.as_str(), "start" | "commit")
    });
    let loader = if let Some(floor) = floor {
        events
            .iter()
            .skip(floor)
            .rev()
            .find(|(f, _, event)| f == frame && matches!(event.as_str(), "start" | "commit"))
            .map_or(initial, |(_, loader, _)| loader.as_str())
    } else {
        initial
    };
    if events
        .iter()
        .any(|(f, l, event)| f == frame && l == loader && event == milestone)
    {
        Some(true)
    } else if events
        .iter()
        .any(|(_, l, event)| l == loader && event == "aborted")
    {
        Some(false)
    } else {
        None
    }
}

impl WorldManager {
    pub(crate) fn arm_pointer_receipt(&self, tab: &str, context: i64) -> ArmedPointerReceipt {
        let token = uuid::Uuid::new_v4().to_string();
        let (send, delivered) = std::sync::mpsc::sync_channel(1);
        self.state.lock().unwrap().pointer_receipts.insert(
            token.clone(),
            PointerReceipt {
                tab: tab.to_string(),
                context,
                delivered: send,
            },
        );
        ArmedPointerReceipt {
            world: self.clone(),
            token,
            delivered,
        }
    }

    pub(crate) fn deliver_pointer_receipt(&self, token: &str, tab: &str, context: i64) {
        let mut state = self.state.lock().unwrap();
        if state
            .pointer_receipts
            .get(token)
            .is_some_and(|receipt| receipt.matches(tab, context))
        {
            if let Some(receipt) = state.pointer_receipts.remove(token) {
                let _ = receipt.delivered.try_send(());
            }
        }
    }
    pub fn wait_for_pointer_loader(
        &self,
        target_id: &str,
        frame: &str,
        loader: &str,
        network: &crate::NetworkMonitorHandle,
        load: Option<refact_integrations::browser_models::BrowserLoadState>,
        timeout: std::time::Duration,
    ) -> Result<bool, String> {
        use refact_integrations::browser_models::BrowserLoadState;
        let name = match load {
            None => "commit",
            Some(BrowserLoadState::Domcontentloaded) => "DOMContentLoaded",
            Some(BrowserLoadState::Load) => "load",
            Some(BrowserLoadState::Networkidle) => "networkIdle",
        };
        let deadline = std::time::Instant::now() + timeout;
        let mut state = self.state.lock().unwrap();
        loop {
            if let Some(events) = state
                .tabs
                .get(target_id)
                .map(|tab| &tab.pointer_loader_events)
            {
                if let Some(status) = pointer_loader_status(events, frame, loader, name) {
                    return Ok(status);
                }
                if !events.iter().any(|(f, l, _)| f == frame && l == loader) {
                    drop(state);
                    let reached = network.pointer_loader_milestone(target_id, frame, loader, load);
                    if reached {
                        return Ok(true);
                    }
                    state = self.state.lock().unwrap();
                }
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(format!(
                    "Timed out after {}ms waiting for {name} of navigation loader {loader}",
                    timeout.as_millis()
                ));
            }
            (state, _) = self
                .pointer_loader_changed
                .wait_timeout(state, remaining.min(std::time::Duration::from_millis(50)))
                .unwrap();
        }
    }

    fn record_pointer_loader_event(&self, target_id: &str, frame: &str, loader: &str, name: &str) {
        if loader.is_empty()
            || !matches!(
                name,
                "DOMContentLoaded" | "load" | "networkIdle" | "start" | "commit" | "aborted"
            )
        {
            return;
        }
        let mut state = self.state.lock().unwrap();
        if let Some(tab) = state.tabs.get_mut(target_id) {
            let events = &mut tab.pointer_loader_events;
            if events.len() == 128 {
                events.pop_front();
            }
            events.push_back((frame.to_string(), loader.to_string(), name.to_string()));
            self.pointer_loader_changed.notify_all();
        }
    }

    pub fn register_binding_callback(&self, name: impl Into<String>, callback: BindingCallback) {
        self.state
            .lock()
            .unwrap()
            .binding_callbacks
            .entry(name.into())
            .or_default()
            .push(callback);
    }

    pub fn wrap_scoped<'a>(&'a self, tab: &'a Tab, handle: ElementHandle) -> TabScopedHandle<'a> {
        ScopedHandle::new(
            TabHandleReleaser {
                world: self,
                tab,
            },
            handle,
        )
    }

    pub fn wrap_scoped_all<'a>(
        &'a self,
        tab: &'a Tab,
        handles: Vec<ElementHandle>,
    ) -> Vec<TabScopedHandle<'a>> {
        handles
            .into_iter()
            .map(|handle| self.wrap_scoped(tab, handle))
            .collect()
    }

    pub fn tab_closed(&self, target_id: &str) {
        self.handles.contexts_cleared(target_id);
        self.refs.tab_closed(target_id);
        let removed = {
            let mut state = self.state.lock().unwrap();
            state.tabs.remove(target_id);
            state.overlays.remove(target_id).is_some()
        };
        if removed {
            crate::changes::notify(crate::changes::BrowserChange::Overlay);
        }
    }

    pub fn overlay_selection(&self, target_id: &str, owner_epoch: u64) -> OverlaySelection {
        self.state
            .lock()
            .unwrap()
            .overlays
            .get(target_id)
            .filter(|entry| entry.owner_epoch == owner_epoch)
            .map(|entry| entry.selection.clone())
            .unwrap_or_default()
    }

    pub fn overlay_needs_reset(&self, target_id: &str, owner_epoch: u64) -> bool {
        self.state
            .lock()
            .unwrap()
            .overlays
            .get(target_id)
            .is_none_or(|entry| entry.owner_epoch != owner_epoch)
    }

    pub fn prepare_overlay(&self, target_id: &str, owner_epoch: u64) {
        let mut state = self.state.lock().unwrap();
        let entry = state.overlays.entry(target_id.to_string()).or_default();
        if entry.owner_epoch == owner_epoch {
            return;
        }
        *entry = OverlayEntry {
            owner_epoch,
            ..Default::default()
        };
    }

    pub fn begin_picker(&self, target_id: &str) -> u64 {
        let token = NEXT_PICKER_TOKEN.fetch_add(1, Ordering::Relaxed);
        self.update_overlay(target_id, |entry| {
            entry.selection.picker = OverlayPicker {
                active: true,
                token,
                picked: None,
            };
        });
        token
    }

    pub fn end_picker(&self, target_id: &str, token: Option<u64>) {
        self.update_overlay(target_id, |entry| {
            let picker = &mut entry.selection.picker;
            if token.is_none_or(|token| picker.token == token) {
                picker.active = false;
            }
        });
    }

    pub fn annotation_token(&self, target_id: &str) -> u64 {
        let mut state = self.state.lock().unwrap();
        let entry = state.overlays.entry(target_id.to_string()).or_default();
        if entry.annotation_token == 0 {
            entry.annotation_token = NEXT_PICKER_TOKEN.fetch_add(1, Ordering::Relaxed);
        }
        entry.annotation_token
    }

    fn update_overlay(&self, target_id: &str, update: impl FnOnce(&mut OverlayEntry)) {
        let changed = {
            let mut state = self.state.lock().unwrap();
            let Some(entry) = state.overlays.get_mut(target_id) else {
                return;
            };
            let before = entry.selection.clone();
            update(entry);
            entry.selection != before
        };
        if changed {
            crate::changes::notify(crate::changes::BrowserChange::Overlay);
        }
    }

    fn apply_overlay_report(&self, target_id: &str, payload: &Value) {
        let Ok(report) = serde_json::from_value::<OverlayReport>(payload.clone()) else {
            return;
        };
        match report {
            OverlayReport::Picker {
                token,
                picked,
            } => {
                let picked = picked.and_then(OverlayPick::sanitized);
                self.update_overlay(target_id, |entry| {
                    let picker = &mut entry.selection.picker;
                    if picker.token == token && picker.active {
                        picker.active = false;
                        picker.picked = picked;
                    }
                });
            }
            OverlayReport::Annotations {
                token,
                active,
                items,
            } => {
                let items = items
                    .into_iter()
                    .take(MAX_OVERLAY_ANNOTATIONS)
                    .filter_map(OverlayAnnotation::sanitized)
                    .collect();
                self.update_overlay(target_id, |entry| {
                    if token != 0 && entry.annotation_token == token {
                        entry.selection.annotations = OverlayAnnotations {
                            active,
                            items,
                        };
                    }
                });
            }
        }
    }

    fn reset_overlay(&self, target_id: &str) {
        self.update_overlay(target_id, |entry| {
            entry.selection.picker.active = false;
            entry.selection.picker.picked = None;
            entry.selection.annotations = OverlayAnnotations::default();
            entry.annotation_token = 0;
        });
    }

    pub fn ensure_utility_world(&self, tab: &Tab) -> Result<Runtime::ExecutionContextId, String> {
        self.install_for_tab(tab)?;
        let frame_tree = tab
            .call_method(Page::GetFrameTree(None))
            .map_err(|error| format!("Failed to read browser frame tree: {error}"))?
            .frame_tree;
        let main_frame_id = frame_tree.frame.id.clone();
        self.record_frame_tree(tab.get_target_id(), &frame_tree);
        let mut frame_ids = Vec::new();
        collect_frame_ids(&frame_tree, &mut frame_ids);
        for frame_id in frame_ids {
            let context_id = match self.context_for_frame(tab.get_target_id(), &frame_id) {
                Some(context_id) => context_id,
                None => {
                    let context_id = tab
                        .call_method(Page::CreateIsolatedWorld {
                            frame_id: frame_id.clone(),
                            world_name: Some(UTILITY_WORLD_NAME.to_string()),
                            grant_univeral_access: Some(true),
                        })
                        .map_err(|error| {
                            format!(
                                "Failed to create browser utility world for frame {frame_id}: {error}"
                            )
                        })?
                        .execution_context_id;
                    if frame_id == main_frame_id
                        && self.note_main_world_created(tab.get_target_id())
                    {
                        self.refs.utility_world_recreated(tab.get_target_id());
                    }
                    context_id
                }
            };
            self.record_context(tab.get_target_id(), frame_id, context_id)?;
            self.ensure_bootstrap(tab, context_id)?;
        }
        self.context_for_frame(tab.get_target_id(), &main_frame_id)
            .ok_or_else(|| "Browser utility world has no main-frame context".to_string())
    }

    pub fn ensure_utility_world_for_frame(
        &self,
        tab: &Tab,
        frame_id: &str,
    ) -> Result<Runtime::ExecutionContextId, String> {
        let context_id = self.utility_world_for_frame(tab, frame_id)?;
        self.ensure_bootstrap(tab, context_id)?;
        Ok(context_id)
    }

    fn utility_world_for_frame(
        &self,
        tab: &Tab,
        frame_id: &str,
    ) -> Result<Runtime::ExecutionContextId, String> {
        self.install_for_tab(tab)?;
        if let Some(context_id) = self.context_for_frame(tab.get_target_id(), &frame_id.to_string())
        {
            return Ok(context_id);
        }
        let context_id = tab
            .call_method(Page::CreateIsolatedWorld {
                frame_id: frame_id.to_string(),
                world_name: Some(UTILITY_WORLD_NAME.to_string()),
                grant_univeral_access: Some(true),
            })
            .map_err(|error| {
                format!("Failed to create browser utility world for frame {frame_id}: {error}")
            })?
            .execution_context_id;
        self.record_context(tab.get_target_id(), frame_id.to_string(), context_id)?;
        Ok(context_id)
    }

    pub(crate) fn ensure_snapshot_world(&self, tab: &Tab) -> Result<String, String> {
        self.install_for_tab(tab)?;
        let tree = tab
            .call_method(Page::GetFrameTree(None))
            .map_err(|e| format!("Failed to read snapshot frame tree: {e}"))?
            .frame_tree;
        let main = tree.frame.id.clone();
        self.record_frame_tree(tab.get_target_id(), &tree);
        if self.context_for_frame(tab.get_target_id(), &main).is_none()
            && self.note_main_world_created(tab.get_target_id())
        {
            self.refs.utility_world_recreated(tab.get_target_id());
        }
        self.ensure_utility_world_for_frame(tab, &main)?;
        Ok(main)
    }

    pub fn eval_in_utility(&self, tab: &Tab, expression: &str) -> Result<Value, String> {
        let context_id = self.ensure_utility_world(tab)?;
        let result = tab
            .call_method(runtime_evaluate(expression.to_string(), context_id))
            .map_err(|error| format!("Failed to evaluate in browser utility world: {error}"))?;
        if let Some(exception) = result.exception_details {
            return Err(format!(
                "Browser utility-world evaluation failed: {}",
                exception_message(&exception)
            ));
        }
        Ok(result.result.value.unwrap_or(Value::Null))
    }

    /// Explicit operation-time overlay call (picker, annotate). Installs the overlay script into
    /// the isolated utility world of this one tab, on demand, then calls one of its
    /// `window.__refact_overlays` methods there. Never touches the page's main world.
    pub fn call_overlay(&self, tab: &Tab, method: &str, args: Value) -> Result<Value, String> {
        const OVERLAY_METHODS: [&str; 5] = [
            "startPicker",
            "cancelPicker",
            "startAnnotate",
            "clearAnnotations",
            "releaseAll",
        ];
        if !OVERLAY_METHODS.contains(&method) {
            return Err(format!("Unknown overlay method '{method}'"));
        }
        if !args.is_array() {
            return Err("Overlay call arguments must be a JSON array".to_string());
        }
        let context_id = self.ensure_utility_world(tab)?;
        let installed = tab
            .call_method(runtime_evaluate(
                "typeof globalThis.__refact_overlays === 'object' && globalThis.__refact_overlays !== null"
                    .to_string(),
                context_id,
            ))
            .map_err(|error| format!("Failed to inspect overlay world: {error}"))?;
        if installed.result.value != Some(Value::Bool(true)) {
            let result = tab
                .call_method(runtime_evaluate(OVERLAY_SCRIPT.to_string(), context_id))
                .map_err(|error| format!("Failed to install overlay script: {error}"))?;
            if let Some(exception) = result.exception_details {
                return Err(format!(
                    "Overlay script failed: {}",
                    exception_message(&exception)
                ));
            }
        }
        let args = serde_json::to_string(&args)
            .map_err(|error| format!("Failed to serialize overlay arguments: {error}"))?;
        let method = serde_json::to_string(method)
            .map_err(|error| format!("Failed to serialize overlay method: {error}"))?;
        let result = tab
            .call_method(runtime_evaluate(
                format!(
                    "(() => {{ const overlays = globalThis.__refact_overlays; if (!overlays) throw new Error('Overlay is not installed'); const fn = overlays[{method}]; if (typeof fn !== 'function') throw new Error('Overlay method is missing'); return fn.apply(overlays, {args}); }})()"
                ),
                context_id,
            ))
            .map_err(|error| format!("Failed to call overlay '{method}': {error}"))?;
        if let Some(exception) = result.exception_details {
            return Err(format!(
                "Overlay call '{method}' failed: {}",
                exception_message(&exception)
            ));
        }
        Ok(result.result.value.unwrap_or(Value::Null))
    }

    pub fn eval_in_utility_frame(
        &self,
        tab: &Tab,
        frame_id: &str,
        expression: &str,
    ) -> Result<Value, String> {
        let context_id = self.ensure_utility_world_for_frame(tab, frame_id)?;
        let result = tab
            .call_method(runtime_evaluate(expression.to_string(), context_id))
            .map_err(|error| {
                format!("Failed to evaluate in browser utility world for frame {frame_id}: {error}")
            })?;
        if let Some(exception) = result.exception_details {
            return Err(format!(
                "Browser utility-world evaluation failed in frame {frame_id}: {}",
                exception_message(&exception)
            ));
        }
        Ok(result.result.value.unwrap_or(Value::Null))
    }

    pub fn call_injected(&self, tab: &Tab, method: &str, args: Value) -> Result<Value, String> {
        if !args.is_array() {
            return Err("Injected call arguments must be a JSON array".to_string());
        }
        let method = serde_json::to_string(method)
            .map_err(|error| format!("Failed to serialize injected method: {error}"))?;
        let args = serde_json::to_string(&args)
            .map_err(|error| format!("Failed to serialize injected arguments: {error}"))?;
        self.eval_in_utility(
            tab,
            &format!(
                "(() => {{ const instance = globalThis[{instance_name:?}]; if (!instance) throw new Error('RefactInjected is not installed'); const method = instance[{method}]; if (typeof method !== 'function') throw new Error('Unknown RefactInjected method'); return method.apply(instance, {args}); }})()",
                instance_name = INJECTED_INSTANCE_NAME,
            ),
        )
    }

    /// Counts locator matches by value without materializing element handles, returning up to
    /// `preview_limit` outerHTML previews. Strict-mode callers use this so an ambiguous locator
    /// over hundreds of elements costs one CDP round trip instead of one handle release each.
    pub fn count_injected_matches(
        &self,
        tab: &Tab,
        locator: Value,
        preview_limit: usize,
    ) -> Result<(usize, Vec<String>), String> {
        let locator = serde_json::to_string(&locator)
            .map_err(|error| format!("Failed to serialize browser locator: {error}"))?;
        let value = self.eval_in_utility(
            tab,
            &format!(
                "(() => {{ const instance = globalThis[{instance_name:?}]; if (!instance) throw new Error('RefactInjected is not installed'); const elements = instance.resolveAll({locator}); return {{count: elements.length, previews: elements.slice(0, {preview_limit}).map((el) => String(el.outerHTML ?? el).substring(0, 200))}}; }})()",
                instance_name = INJECTED_INSTANCE_NAME,
            ),
        )?;
        let count = value
            .get("count")
            .and_then(Value::as_u64)
            .ok_or_else(|| "Locator match count did not return a number".to_string())?
            as usize;
        let previews = value
            .get("previews")
            .and_then(Value::as_array)
            .map(|previews| {
                previews
                    .iter()
                    .filter_map(|preview| preview.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        Ok((count, previews))
    }

    pub fn call_injected_handle(
        &self,
        tab: &Tab,
        method: &str,
        args: Value,
    ) -> Result<ElementHandle, HandleError> {
        if !args.is_array() {
            return Err(HandleError::Resolution(
                "Injected call arguments must be a JSON array".to_string(),
            ));
        }
        let context_id = self
            .ensure_utility_world(tab)
            .map_err(HandleError::Resolution)?;
        let frame_id = self
            .frame_for_context(tab.get_target_id(), context_id)
            .ok_or_else(|| {
                HandleError::Resolution(
                    "Browser utility world has no frame for its context".to_string(),
                )
            })?;
        let method = serde_json::to_string(method).map_err(|error| {
            HandleError::Resolution(format!("Failed to serialize injected method: {error}"))
        })?;
        let args = serde_json::to_string(&args).map_err(|error| {
            HandleError::Resolution(format!("Failed to serialize injected arguments: {error}"))
        })?;
        let expression = format!(
            "(() => {{ const instance = globalThis[{instance_name:?}]; if (!instance) throw new Error('RefactInjected is not installed'); const method = instance[{method}]; if (typeof method !== 'function') throw new Error('Unknown RefactInjected method'); return method.apply(instance, {args}); }})()",
            instance_name = INJECTED_INSTANCE_NAME,
        );
        let result = tab
            .call_method(runtime_evaluate_handle(expression, context_id))
            .map_err(|error| {
                HandleError::Protocol(format!("Failed to resolve browser element: {error}"))
            })?;
        if let Some(exception) = result.exception_details {
            return Err(HandleError::Resolution(exception_message(&exception)));
        }
        let object_id = result.result.object_id.ok_or_else(|| {
            HandleError::Resolution(
                result
                    .result
                    .description
                    .unwrap_or_else(|| "Element resolution returned no handle".to_string()),
            )
        })?;
        self.register_handle(tab, object_id, context_id, frame_id)
    }

    pub(crate) fn resolve_frame_ref_handle(
        &self,
        tab: &Tab,
        frame_id: &str,
        context_id: i64,
        reference: &crate::Ref,
    ) -> Result<ElementHandle, HandleError> {
        let expression = format!(
            "globalThis.__refact_injected__.resolveAriaRef({})",
            serde_json::to_string(reference).map_err(|e| HandleError::Protocol(e.to_string()))?
        );
        let result = tab
            .call_method(runtime_evaluate_handle(
                expression,
                context_id as Runtime::ExecutionContextId,
            ))
            .map_err(|e| HandleError::Protocol(e.to_string()))?;
        if let Some(exception) = result.exception_details {
            return Err(HandleError::Resolution(exception_message(&exception)));
        }
        let object_id = result
            .result
            .object_id
            .ok_or_else(|| HandleError::Resolution("Ref returned no element handle".into()))?;
        self.register_handle(
            tab,
            object_id,
            context_id as Runtime::ExecutionContextId,
            frame_id.to_string(),
        )
    }

    pub fn call_injected_handles(
        &self,
        tab: &Tab,
        method: &str,
        args: Value,
    ) -> Result<Vec<ElementHandle>, HandleError> {
        if !args.is_array() {
            return Err(HandleError::Resolution(
                "Injected call arguments must be a JSON array".to_string(),
            ));
        }
        let context_id = self
            .ensure_utility_world(tab)
            .map_err(HandleError::Resolution)?;
        let frame_id = self
            .frame_for_context(tab.get_target_id(), context_id)
            .ok_or_else(|| {
                HandleError::Resolution(
                    "Browser utility world has no frame for its context".to_string(),
                )
            })?;
        self.call_injected_handles_in_context(tab, method, args, context_id, frame_id)
    }

    pub fn call_injected_handles_in_frame(
        &self,
        tab: &Tab,
        frame_id: &str,
        method: &str,
        args: Value,
    ) -> Result<Vec<ElementHandle>, HandleError> {
        let context_id = self
            .ensure_utility_world_for_frame(tab, frame_id)
            .map_err(HandleError::Resolution)?;
        self.call_injected_handles_in_context(tab, method, args, context_id, frame_id.to_string())
    }

    fn call_injected_handles_in_context(
        &self,
        tab: &Tab,
        method: &str,
        args: Value,
        context_id: Runtime::ExecutionContextId,
        frame_id: Page::FrameId,
    ) -> Result<Vec<ElementHandle>, HandleError> {
        if !args.is_array() {
            return Err(HandleError::Resolution(
                "Injected call arguments must be a JSON array".to_string(),
            ));
        }
        let method = serde_json::to_string(method).map_err(|error| {
            HandleError::Resolution(format!("Failed to serialize injected method: {error}"))
        })?;
        let args = serde_json::to_string(&args).map_err(|error| {
            HandleError::Resolution(format!("Failed to serialize injected arguments: {error}"))
        })?;
        let expression = format!(
            "(() => {{ const instance = globalThis[{instance_name:?}]; if (!instance) throw new Error('RefactInjected is not installed'); const method = instance[{method}]; if (typeof method !== 'function') throw new Error('Unknown RefactInjected method'); return method.apply(instance, {args}); }})()",
            instance_name = INJECTED_INSTANCE_NAME,
        );
        let result = tab
            .call_method(runtime_evaluate_handle(expression, context_id))
            .map_err(|error| {
                HandleError::Protocol(format!("Failed to resolve browser elements: {error}"))
            })?;
        if let Some(exception) = result.exception_details {
            return Err(HandleError::Resolution(exception_message(&exception)));
        }
        let array_object_id = result.result.object_id.ok_or_else(|| {
            HandleError::Resolution("Element resolution returned no handle array".to_string())
        })?;
        let properties = tab
            .call_method(Runtime::GetProperties {
                object_id: array_object_id.clone(),
                own_properties: Some(true),
                accessor_properties_only: None,
                generate_preview: None,
                non_indexed_properties_only: Some(false),
            })
            .map_err(|error| {
                HandleError::Protocol(format!(
                    "Failed to inspect browser element handles: {error}"
                ))
            });
        let _ = tab.call_method(Runtime::ReleaseObject {
            object_id: array_object_id,
        });
        let mut properties = properties?.result;
        properties.sort_by_key(|property| property.name.parse::<usize>().ok());
        let mut handles = Vec::new();
        for property in properties {
            let Some(index) = property.name.parse::<usize>().ok() else {
                continue;
            };
            let Some(object_id) = property.value.and_then(|value| value.object_id) else {
                continue;
            };
            let handle = self.register_handle(tab, object_id, context_id, frame_id.clone())?;
            handles.push((index, handle));
        }
        handles.sort_by_key(|(index, _)| *index);
        Ok(handles.into_iter().map(|(_, handle)| handle).collect())
    }

    pub fn content_frame_for_handle(
        &self,
        tab: &Tab,
        handle: &ElementHandle,
    ) -> Result<Option<Page::FrameId>, HandleError> {
        self.handles.validate(tab.get_target_id(), handle)?;
        tab.call_method(DOM::DescribeNode {
            node_id: None,
            backend_node_id: None,
            object_id: Some(handle.object_id.clone()),
            depth: Some(0),
            pierce: None,
        })
        .map(|response| response.node.frame_id)
        .map_err(|error| {
            HandleError::Protocol(format!("Failed to resolve iframe content frame: {error}"))
        })
    }

    pub fn call_function_on(
        &self,
        tab: &Tab,
        handle: &ElementHandle,
        function_declaration: &str,
        arguments: Vec<Value>,
    ) -> Result<Value, HandleError> {
        self.call_function_on_typed(tab, handle, function_declaration, arguments)
            .map_err(|error| match error {
                HandleCallError::Handle(error) => error,
                HandleCallError::LocalTimeout => {
                    HandleError::Protocol("Local browser element read timed out".into())
                }
            })
    }

    pub(crate) fn call_function_on_typed(
        &self,
        tab: &Tab,
        handle: &ElementHandle,
        function_declaration: &str,
        arguments: Vec<Value>,
    ) -> Result<Value, HandleCallError> {
        self.handles
            .validate(tab.get_target_id(), handle)
            .map_err(HandleCallError::Handle)?;
        let arguments = arguments
            .into_iter()
            .map(|value| Runtime::CallArgument {
                value: Some(value),
                unserializable_value: None,
                object_id: None,
            })
            .collect();
        use headless_chrome::browser::transport::{CommandTimeout, transport_failures_on_this_thread};
        let witnessed_before = transport_failures_on_this_thread();
        let result = tab
            .call_method(Runtime::CallFunctionOn {
                function_declaration: function_declaration.to_string(),
                object_id: Some(handle.object_id.clone()),
                arguments: Some(arguments),
                silent: None,
                return_by_value: Some(true),
                generate_preview: None,
                user_gesture: Some(true),
                await_promise: Some(true),
                execution_context_id: None,
                object_group: None,
                throw_on_side_effect: None,
                unique_context_id: None,
                serialization_options: None,
            })
            .map_err(|error| {
                if error.is::<CommandTimeout>()
                    && transport_failures_on_this_thread() == witnessed_before
                {
                    return HandleCallError::LocalTimeout;
                }
                HandleCallError::Handle(HandleError::Protocol(format!(
                    "Failed to call browser element handle: {error}"
                )))
            })?;
        if let Some(exception) = result.exception_details {
            return Err(HandleCallError::Handle(HandleError::Protocol(
                exception_message(&exception),
            )));
        }
        Ok(result.result.value.unwrap_or(Value::Null))
    }

    pub fn call_function_handle_on(
        &self,
        tab: &Tab,
        handle: &ElementHandle,
        function_declaration: &str,
    ) -> Result<ElementHandle, HandleError> {
        self.handles.validate(tab.get_target_id(), handle)?;
        let result = tab
            .call_method(Runtime::CallFunctionOn {
                function_declaration: function_declaration.to_string(),
                object_id: Some(handle.object_id.clone()),
                arguments: None,
                silent: None,
                return_by_value: Some(false),
                generate_preview: None,
                user_gesture: Some(true),
                await_promise: Some(true),
                execution_context_id: None,
                object_group: None,
                throw_on_side_effect: None,
                unique_context_id: None,
                serialization_options: None,
            })
            .map_err(|error| {
                HandleError::Protocol(format!("Failed to retarget browser element: {error}"))
            })?;
        if let Some(exception) = result.exception_details {
            return Err(HandleError::Protocol(exception_message(&exception)));
        }
        let object_id = result.result.object_id.ok_or_else(|| {
            HandleError::Resolution("Element retargeting returned no handle".to_string())
        })?;
        self.register_handle(
            tab,
            object_id,
            handle.context_id as Runtime::ExecutionContextId,
            handle.frame_id.clone(),
        )
    }

    pub fn resolve_expression_handle(
        &self,
        tab: &Tab,
        expression: &str,
    ) -> Result<ElementHandle, HandleError> {
        let context_id = self
            .ensure_utility_world(tab)
            .map_err(HandleError::Resolution)?;
        let frame_id = self
            .frame_for_context(tab.get_target_id(), context_id)
            .ok_or_else(|| {
                HandleError::Resolution(
                    "Browser utility world has no frame for its context".to_string(),
                )
            })?;
        let result = tab
            .call_method(runtime_evaluate_handle(expression.to_string(), context_id))
            .map_err(|error| {
                HandleError::Protocol(format!("Failed to resolve browser element: {error}"))
            })?;
        if let Some(exception) = result.exception_details {
            return Err(HandleError::Resolution(exception_message(&exception)));
        }
        let object_id = result.result.object_id.ok_or_else(|| {
            HandleError::Resolution(
                result
                    .result
                    .description
                    .unwrap_or_else(|| "Element resolution returned no handle".to_string()),
            )
        })?;
        self.register_handle(tab, object_id, context_id, frame_id)
    }

    pub fn release_handle(&self, tab: &Tab, handle: &ElementHandle) -> Result<(), HandleError> {
        self.handles.validate(tab.get_target_id(), handle)?;
        let result = tab.call_method(Runtime::ReleaseObject {
            object_id: handle.object_id.clone(),
        });
        self.handles.dispose(tab.get_target_id(), handle);
        result.map_err(|error| {
            HandleError::Protocol(format!("Failed to release browser element handle: {error}"))
        })?;
        Ok(())
    }

    pub fn release_all(&self, tab: &Tab) -> Result<(), HandleError> {
        let handles = self.handles.contexts_cleared(tab.get_target_id());
        let mut first_error = None;
        for handle in handles {
            if let Err(error) = tab.call_method(Runtime::ReleaseObject {
                object_id: handle.object_id,
            }) {
                first_error.get_or_insert_with(|| {
                    HandleError::Protocol(format!(
                        "Failed to release browser element handle: {error}"
                    ))
                });
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn register_handle(
        &self,
        tab: &Tab,
        object_id: String,
        context_id: Runtime::ExecutionContextId,
        frame_id: Page::FrameId,
    ) -> Result<ElementHandle, HandleError> {
        let backend_node_id = tab
            .call_method(DOM::DescribeNode {
                node_id: None,
                backend_node_id: None,
                object_id: Some(object_id.clone()),
                depth: Some(0),
                pierce: None,
            })
            .ok()
            .map(|response| response.node.backend_node_id);
        let handle = ElementHandle {
            object_id,
            backend_node_id: backend_node_id.map(i64::from),
            context_id: i64::from(context_id),
            frame_id,
        };
        self.handles.register(tab.get_target_id(), handle.clone());
        Ok(handle)
    }

    fn install_for_tab(&self, tab: &Tab) -> Result<(), String> {
        let target_id = tab.get_target_id().to_string();
        if self.is_installed(&target_id) {
            return Ok(());
        }

        {
            let _install = self.listener_install.lock().unwrap();
            if !self
                .state
                .lock()
                .unwrap()
                .tabs
                .entry(target_id.clone())
                .or_default()
                .listener_installed
            {
                let listener_manager = self.clone();
                let listener_target_id = target_id.clone();
                tab.add_event_listener(Arc::new(move |event: &Event| {
                    listener_manager.handle_event(&listener_target_id, event);
                }))
                .map_err(|error| {
                    format!("Failed to add browser utility-world event listener: {error}")
                })?;
                self.state
                    .lock()
                    .unwrap()
                    .tabs
                    .entry(target_id.clone())
                    .or_default()
                    .listener_installed = true;
            }
        }

        tab.call_method(oopif_auto_attach()).map_err(|error| {
            format!("Failed to enable recursive browser target auto-attach: {error}")
        })?;

        tab.expose_function(BINDING_NAME, Arc::new(|_| {}))
            .map_err(|error| format!("Failed to register browser binding callback: {error}"))?;
        tab.call_method(Runtime::RemoveBinding {
            name: BINDING_NAME.to_string(),
        })
        .map_err(|error| format!("Failed to scope browser binding: {error}"))?;
        tab.call_method(Runtime::AddBinding {
            name: BINDING_NAME.to_string(),
            execution_context_id: None,
            execution_context_name: Some(UTILITY_WORLD_NAME.to_string()),
        })
        .map_err(|error| format!("Failed to add browser utility-world binding: {error}"))?;
        tab.call_method(clear_main_world_binding_script())
            .map_err(|error| format!("Failed to isolate browser binding: {error}"))?;
        tab.call_method(Runtime::Enable(None))
            .map_err(|error| format!("Failed to enable browser Runtime domain: {error}"))?;
        tab.call_method(utility_init_script()).map_err(|error| {
            format!("Failed to install browser utility-world bootstrap: {error}")
        })?;

        self.state
            .lock()
            .unwrap()
            .tabs
            .entry(target_id)
            .or_default()
            .installed = true;
        Ok(())
    }

    fn ensure_bootstrap(
        &self,
        tab: &Tab,
        context_id: Runtime::ExecutionContextId,
    ) -> Result<(), String> {
        if self.is_initialized(tab.get_target_id(), context_id) {
            return Ok(());
        }
        let probe = format!(
            "typeof globalThis[{instance_name:?}] === 'object'",
            instance_name = INJECTED_INSTANCE_NAME,
        );
        let installed = tab
            .call_method(runtime_evaluate(probe, context_id))
            .map_err(|error| format!("Failed to inspect browser utility world: {error}"))?;
        if installed.exception_details.is_none()
            && installed.result.value == Some(Value::Bool(true))
        {
            self.mark_initialized(tab.get_target_id(), context_id);
            return Ok(());
        }
        // The installed instance holds the window. Do not ask CDP to serialize it.
        let bootstrap = format!("void ({})", wrapped_bootstrap());
        let result = tab
            .call_method(runtime_evaluate(bootstrap, context_id))
            .map_err(|error| format!("Failed to bootstrap browser utility world: {error}"))?;
        if let Some(exception) = result.exception_details {
            return Err(format!(
                "Browser utility-world bootstrap failed: {}",
                exception_message(&exception)
            ));
        }
        let installed = tab
            .call_method(runtime_evaluate(
                format!(
                    "typeof globalThis[{instance_name:?}] === 'object'",
                    instance_name = INJECTED_INSTANCE_NAME,
                ),
                context_id,
            ))
            .map_err(|error| format!("Failed to confirm browser utility world: {error}"))?;
        if installed.result.value != Some(Value::Bool(true)) {
            return Err("Browser utility-world bootstrap did not install its instance".to_string());
        }
        self.mark_initialized(tab.get_target_id(), context_id);
        Ok(())
    }

    /// The callback runs with the page state locked so spatial invalidation precedes
    /// readers observing the new page. It must not reenter this manager.
    pub fn observe_project_page(&self, target_id: &str, observer: ProjectNavigationObserver) {
        self.state
            .lock()
            .unwrap()
            .tabs
            .entry(target_id.to_string())
            .or_default()
            .project_navigation_observer = Some(observer);
    }

    pub(crate) fn project_page(&self, target_id: &str) -> ProjectPage {
        self.state
            .lock()
            .unwrap()
            .tabs
            .get(target_id)
            .map(|tab| tab.project_page.clone())
            .unwrap_or_default()
    }

    pub(crate) fn cached_project_title_context(
        &self,
        target_id: &str,
        page: &ProjectPage,
    ) -> Option<String> {
        let state = self.state.lock().unwrap();
        let tab = state.tabs.get(target_id)?;
        if &tab.project_page != page {
            return None;
        }
        let context = tab.project_title_contexts.get(page.root.as_deref()?)?;
        (Some(page.loader.as_ref()?) == context.loader.as_ref()).then(|| context.unique_id.clone())
    }

    fn project_navigation(&self, target_id: &str, event: &Event, received: SystemTime) {
        let mut state = self.state.lock().unwrap();
        let tab = state.tabs.entry(target_id.to_string()).or_default();
        let transition = match event {
            Event::PageFrameNavigated(event) => {
                let frame = &event.params.frame;
                let committed = tab.project_page.committed(
                    &frame.id,
                    &frame.loader_id,
                    frame.parent_id.as_deref(),
                    &frame.url,
                    frame.url_fragment.as_deref(),
                    received,
                );
                if committed {
                    // Frame ids can be reused on reload. Require a fresh isolated context event.
                    tab.project_title_contexts.clear();
                }
                committed.then_some(false)
            }
            Event::PageNavigatedWithinDocument(event) => tab
                .project_page
                .within_document(&event.params.frame_id, &event.params.url, received)
                .then_some(true),
            Event::PageFrameDetached(event) => {
                let detached = tab.project_page.detached(&event.params.frame_id, received);
                if detached {
                    tab.project_title_contexts.clear();
                }
                detached.then_some(false)
            }
            _ => None,
        };
        if let Some(same_document) = transition {
            if let Some(observer) = &tab.project_navigation_observer {
                observer(received, same_document);
            }
        }
    }

    fn handle_event(&self, target_id: &str, event: &Event) {
        match event {
            Event::RuntimeExecutionContextCreated(event) => {
                let context = &event.params.context;
                self.record_context_creation(
                    target_id,
                    context.id,
                    &context.name,
                    &context.unique_id,
                    context.aux_data.as_ref(),
                );
            }
            Event::RuntimeExecutionContextDestroyed(event) => self.context_destroyed(
                target_id,
                event.params.execution_context_id,
                &event.params.execution_context_unique_id,
            ),
            Event::RuntimeExecutionContextsCleared(_) => self.contexts_cleared(target_id),
            Event::PageFrameAttached(event) => self.frame_attached(
                target_id,
                &event.params.frame_id,
                &event.params.parent_frame_id,
            ),
            Event::PageFrameDetached(detachment) => {
                self.project_navigation(target_id, event, SystemTime::now());
                self.frame_detached(target_id, &detachment.params.frame_id);
            }
            Event::NetworkRequestWillBeSent(event)
                if event.params.Type == Some(headless_chrome::protocol::cdp::Network::ResourceType::Document)
                    && event.params.request_id == event.params.loader_id =>
            {
                if let Some(frame_id) = &event.params.frame_id {
                    self.record_pointer_loader_event(target_id, frame_id, &event.params.loader_id, "start");
                }
            }
            Event::PageFrameStartedNavigating(event) if !matches!(event.params.navigation_Type, Page::FrameStartedNavigatingEventNavigation_TypeOption::SameDocument | Page::FrameStartedNavigatingEventNavigation_TypeOption::HistorySameDocument) => {
                self.record_pointer_loader_event(target_id, &event.params.frame_id, &event.params.loader_id, "start");
            }
            Event::PageFrameNavigated(navigation) => {
                self.project_navigation(target_id, event, SystemTime::now());
                self.frame_navigated(
                    target_id,
                    &navigation.params.frame.id,
                    navigation.params.frame.parent_id.is_none(),
                );
                self.record_pointer_loader_event(
                    target_id,
                    &navigation.params.frame.id,
                    &navigation.params.frame.loader_id,
                    "commit",
                );
            }
            Event::PageNavigatedWithinDocument(_) => {
                self.project_navigation(target_id, event, SystemTime::now());
            }
            Event::NetworkLoadingFailed(event)
                if event.params.Type
                    == headless_chrome::protocol::cdp::Network::ResourceType::Document =>
            {
                self.record_pointer_loader_event(
                    target_id,
                    "",
                    &event.params.request_id,
                    "aborted",
                );
            }
            Event::PageLifecycleEvent(event) => self.record_pointer_loader_event(
                target_id,
                &event.params.frame_id,
                &event.params.loader_id,
                &event.params.name,
            ),
            Event::RuntimeBindingCalled(event) if event.params.name == BINDING_NAME => self
                .dispatch_binding(
                    target_id,
                    event.params.execution_context_id,
                    &event.params.payload,
                ),
            Event::AttachedToTarget(event) if event.params.target_info.Type == "iframe" => self
                .frame_process_swapped(
                    target_id,
                    &event.params.target_info.target_id,
                    event.params.target_info.parent_frame_id.as_ref(),
                    &event.params.session_id,
                ),
            Event::DetachedFromTarget(event) => {
                self.frame_session_detached(target_id, &event.params.session_id)
            }
            _ => {}
        }
    }

    fn dispatch_binding(
        &self,
        target_id: &str,
        execution_context_id: Runtime::ExecutionContextId,
        payload: &str,
    ) {
        let is_utility_context = self
            .state
            .lock()
            .unwrap()
            .tabs
            .get(target_id)
            .map(|tab| tab.utility_contexts.contains(&execution_context_id))
            .unwrap_or(false);
        if !is_utility_context {
            return;
        }
        let Ok(payload) = serde_json::from_str::<Value>(payload) else {
            return;
        };
        let Some(name) = payload.get("name").and_then(Value::as_str) else {
            return;
        };
        if name == OVERLAY_BINDING {
            if let Some(report) = payload.get("payload") {
                self.apply_overlay_report(target_id, report);
            }
            return;
        }
        if name == "pointer-receipt" {
            if let Some(token) = payload.get("token").and_then(Value::as_str) {
                self.deliver_pointer_receipt(token, target_id, i64::from(execution_context_id));
            }
            return;
        }
        let callbacks = self
            .state
            .lock()
            .unwrap()
            .binding_callbacks
            .get(name)
            .cloned()
            .unwrap_or_default();
        let call = BindingCall {
            tab_target_id: target_id.to_string(),
            execution_context_id,
            payload,
        };
        for callback in callbacks {
            callback(call.clone());
        }
    }

    fn is_installed(&self, target_id: &str) -> bool {
        self.state
            .lock()
            .unwrap()
            .tabs
            .get(target_id)
            .map(|tab| tab.installed)
            .unwrap_or(false)
    }

    fn context_for_frame(
        &self,
        target_id: &str,
        frame_id: &Page::FrameId,
    ) -> Option<Runtime::ExecutionContextId> {
        self.state
            .lock()
            .unwrap()
            .tabs
            .get(target_id)?
            .frame_contexts
            .get(frame_id)
            .copied()
    }

    pub fn frame_tree(&self, target_id: &str) -> Option<FrameTree> {
        self.state
            .lock()
            .unwrap()
            .tabs
            .get(target_id)
            .map(|tab| tab.frames.clone())
    }

    fn frame_for_context(
        &self,
        target_id: &str,
        context_id: Runtime::ExecutionContextId,
    ) -> Option<Page::FrameId> {
        self.state
            .lock()
            .unwrap()
            .tabs
            .get(target_id)?
            .context_frames
            .get(&context_id)
            .cloned()
    }

    fn note_main_world_created(&self, target_id: &str) -> bool {
        let mut state = self.state.lock().unwrap();
        let tab = state.tabs.entry(target_id.to_string()).or_default();
        std::mem::replace(&mut tab.main_world_created, true)
    }

    fn is_initialized(&self, target_id: &str, context_id: Runtime::ExecutionContextId) -> bool {
        self.state
            .lock()
            .unwrap()
            .tabs
            .get(target_id)
            .map(|tab| tab.initialized_contexts.contains(&context_id))
            .unwrap_or(false)
    }

    fn mark_initialized(&self, target_id: &str, context_id: Runtime::ExecutionContextId) {
        self.state
            .lock()
            .unwrap()
            .tabs
            .entry(target_id.to_string())
            .or_default()
            .initialized_contexts
            .insert(context_id);
    }

    fn record_context_creation(
        &self,
        target_id: &str,
        context_id: Runtime::ExecutionContextId,
        context_name: &str,
        unique_id: &str,
        aux_data: Option<&Value>,
    ) {
        let frame_id = aux_data
            .filter(|data| data.get("type").and_then(Value::as_str) == Some("isolated"))
            .and_then(|data| data.get("frameId").and_then(Value::as_str))
            .filter(|id| !id.is_empty());
        let mut state = self.state.lock().unwrap();
        if context_name != UTILITY_WORLD_NAME {
            if let Some(tab) = state.tabs.get_mut(target_id) {
                if tab.utility_contexts.contains(&context_id) {
                    self.remove_context(target_id, tab, context_id);
                }
            }
            return;
        }
        let tab = state.tabs.entry(target_id.to_string()).or_default();
        let current = tab.utility_context_identities.get(&context_id);
        let resolved_in_other_frame = frame_id.is_some_and(|frame_id| {
            tab.context_frames
                .get(&context_id)
                .is_some_and(|known| known.as_str() != frame_id)
        });
        if resolved_in_other_frame
            || current.is_some_and(|identity| {
                identity.unique_id != unique_id
                    || frame_id.is_some_and(|frame_id| {
                        identity
                            .frame_id
                            .as_deref()
                            .is_some_and(|known| known != frame_id)
                    })
            })
        {
            self.remove_context(target_id, tab, context_id);
        }
        tab.utility_contexts.insert(context_id);
        if unique_id.is_empty() {
            return;
        }
        let identity = tab
            .utility_context_identities
            .entry(context_id)
            .or_insert_with(|| UtilityContextIdentity {
                unique_id: unique_id.to_string(),
                frame_id: None,
            });
        if let Some(frame_id) = frame_id {
            identity.frame_id = Some(frame_id.to_string());
            let page = &tab.project_page;
            if page.root.as_deref() == Some(frame_id)
                || (page.root.is_none() && page.cutoff.is_none())
            {
                tab.project_title_contexts.insert(
                    frame_id.to_string(),
                    ProjectTitleContext {
                        numeric_id: context_id,
                        unique_id: unique_id.to_string(),
                        loader: page.loader.clone(),
                    },
                );
            }
        }
    }

    #[cfg(test)]
    fn utility_context_unique_id(
        &self,
        target_id: &str,
        frame_id: &str,
        context_id: Runtime::ExecutionContextId,
    ) -> Option<String> {
        let state = self.state.lock().unwrap();
        let tab = state.tabs.get(target_id)?;
        let identity = tab.utility_context_identities.get(&context_id)?;
        (tab.frame_contexts.get(frame_id) == Some(&context_id)
            && identity.frame_id.as_deref() == Some(frame_id))
        .then(|| identity.unique_id.clone())
    }

    fn record_context(
        &self,
        target_id: &str,
        frame_id: Page::FrameId,
        context_id: Runtime::ExecutionContextId,
    ) -> Result<(), String> {
        let mut state = self.state.lock().unwrap();
        let tab = state.tabs.entry(target_id.to_string()).or_default();
        if tab
            .utility_context_identities
            .get(&context_id)
            .and_then(|identity| identity.frame_id.as_ref())
            .or_else(|| tab.context_frames.get(&context_id))
            .is_some_and(|current| current != &frame_id)
        {
            return Err("Browser utility context belongs to a different frame".to_string());
        }
        if let Some(previous) = tab.frame_contexts.get(&frame_id).copied() {
            if previous != context_id {
                self.remove_context(target_id, tab, previous);
            }
        }
        tab.frame_contexts.insert(frame_id.clone(), context_id);
        tab.context_frames.insert(context_id, frame_id.clone());
        tab.utility_contexts.insert(context_id);
        if tab.frames.frame(&frame_id).is_none() {
            tab.frames.attach(frame_id.clone(), None);
        }
        tab.frames
            .set_utility_context(&frame_id, None, i64::from(context_id));
        Ok(())
    }

    fn context_destroyed(
        &self,
        target_id: &str,
        context_id: Runtime::ExecutionContextId,
        unique_id: &str,
    ) {
        let mut state = self.state.lock().unwrap();
        let Some(tab) = state.tabs.get_mut(target_id) else {
            return;
        };
        if unique_id.is_empty()
            || !tab
                .utility_context_identities
                .get(&context_id)
                .is_some_and(|identity| identity.unique_id == unique_id)
        {
            return;
        }
        self.remove_context(target_id, tab, context_id);
    }

    fn remove_context(
        &self,
        target_id: &str,
        tab: &mut TabWorldState,
        context_id: Runtime::ExecutionContextId,
    ) {
        self.handles
            .context_destroyed(target_id, i64::from(context_id));
        tab.frames.destroy_context(None, i64::from(context_id));
        tab.utility_contexts.remove(&context_id);
        tab.utility_context_identities.remove(&context_id);
        tab.initialized_contexts.remove(&context_id);
        tab.project_title_contexts
            .retain(|_, context| context.numeric_id != context_id);
        if let Some(frame_id) = tab.context_frames.remove(&context_id) {
            if tab.frame_contexts.get(&frame_id) == Some(&context_id) {
                tab.frame_contexts.remove(&frame_id);
            }
        }
    }

    fn frame_navigated(&self, target_id: &str, frame_id: &Page::FrameId, top_level: bool) {
        if top_level {
            self.refs.top_level_navigation(target_id);
            self.reset_overlay(target_id);
        }
        let mut state = self.state.lock().unwrap();
        let Some(tab) = state.tabs.get_mut(target_id) else {
            return;
        };
        let invalidation = tab.frames.navigate(frame_id);
        self.remove_invalidated_contexts(target_id, tab, &invalidation, Some(frame_id));
        drop(state);
        for frame_id in invalidation.frame_ids {
            let _ = self.handles.frame_navigated(target_id, &frame_id);
        }
    }

    fn contexts_cleared(&self, target_id: &str) {
        let _ = self.handles.contexts_cleared(target_id);
        let mut state = self.state.lock().unwrap();
        let Some(tab) = state.tabs.get_mut(target_id) else {
            return;
        };
        tab.frames.clear_contexts();
        tab.frame_contexts.clear();
        tab.context_frames.clear();
        tab.utility_contexts.clear();
        tab.utility_context_identities.clear();
        tab.project_title_contexts.clear();
        tab.initialized_contexts.clear();
    }

    fn record_frame_tree(&self, target_id: &str, frame_tree: &Page::FrameTree) {
        let mut state = self.state.lock().unwrap();
        let tab = state.tabs.entry(target_id.to_string()).or_default();
        let frame = &frame_tree.frame;
        if tab.project_page.seed(
            &frame.id,
            &frame.loader_id,
            &frame.url,
            frame.url_fragment.as_deref(),
        ) {
            tab.project_title_contexts.retain(|id, context| {
                let root = id == &frame.id;
                if root {
                    context.loader = tab.project_page.loader.clone();
                }
                root
            });
        }
        tab.frames.record_cdp_tree(frame_tree);
    }

    fn frame_attached(&self, target_id: &str, frame_id: &str, parent_frame_id: &str) {
        self.state
            .lock()
            .unwrap()
            .tabs
            .entry(target_id.to_string())
            .or_default()
            .frames
            .attach(frame_id.to_string(), Some(parent_frame_id.to_string()));
    }

    pub(crate) fn frame_detached(&self, target_id: &str, frame_id: &str) {
        let mut state = self.state.lock().unwrap();
        let invalidation = state
            .tabs
            .get_mut(target_id)
            .map(|tab| {
                let invalidation = tab.frames.detach(frame_id);
                self.remove_invalidated_contexts(target_id, tab, &invalidation, Some(frame_id));
                invalidation
            })
            .unwrap_or_default();
        drop(state);
        for frame_id in invalidation.frame_ids {
            let _ = self.handles.frame_navigated(target_id, &frame_id);
        }
    }

    fn frame_process_swapped(
        &self,
        target_id: &str,
        frame_id: &str,
        parent_frame_id: Option<&String>,
        session_id: &str,
    ) {
        let mut state = self.state.lock().unwrap();
        let tab = state.tabs.entry(target_id.to_string()).or_default();
        let invalidation = tab.frames.process_swap(
            frame_id.to_string(),
            parent_frame_id.cloned(),
            session_id.to_string(),
        );
        self.remove_invalidated_contexts(target_id, tab, &invalidation, None);
        drop(state);
        for frame_id in invalidation.frame_ids {
            let _ = self.handles.frame_navigated(target_id, &frame_id);
        }
    }

    fn frame_session_detached(&self, target_id: &str, session_id: &str) {
        let mut state = self.state.lock().unwrap();
        let invalidation = state
            .tabs
            .get_mut(target_id)
            .map(|tab| {
                let invalidation = tab.frames.detach_session(session_id);
                self.remove_invalidated_contexts(target_id, tab, &invalidation, None);
                invalidation
            })
            .unwrap_or_default();
        drop(state);
        for frame_id in invalidation.frame_ids {
            let _ = self.handles.frame_navigated(target_id, &frame_id);
        }
    }

    fn remove_invalidated_contexts(
        &self,
        target_id: &str,
        tab: &mut TabWorldState,
        invalidation: &crate::FrameInvalidation,
        extra_frame: Option<&str>,
    ) {
        let mut contexts: HashSet<_> = invalidation
            .contexts
            .iter()
            .map(|context| context.context_id as Runtime::ExecutionContextId)
            .collect();
        for frame in invalidation
            .frame_ids
            .iter()
            .map(String::as_str)
            .chain(extra_frame)
        {
            if let Some(id) = tab.frame_contexts.get(frame) {
                contexts.insert(*id);
            }
        }
        contexts.extend(
            tab.utility_context_identities
                .iter()
                .filter_map(|(&id, identity)| {
                    let frame = identity.frame_id.as_deref()?;
                    (extra_frame == Some(frame)
                        || invalidation
                            .frame_ids
                            .iter()
                            .any(|invalid| invalid == frame))
                    .then_some(id)
                }),
        );
        for context_id in contexts {
            self.remove_context(target_id, tab, context_id);
        }
    }
}

fn collect_frame_ids(frame_tree: &Page::FrameTree, output: &mut Vec<Page::FrameId>) {
    output.push(frame_tree.frame.id.clone());
    if let Some(children) = &frame_tree.child_frames {
        for child in children {
            collect_frame_ids(child, output);
        }
    }
}

fn runtime_evaluate(
    expression: String,
    context_id: Runtime::ExecutionContextId,
) -> Runtime::Evaluate {
    Runtime::Evaluate {
        expression,
        object_group: None,
        include_command_line_api: None,
        silent: None,
        context_id: Some(context_id),
        return_by_value: Some(true),
        generate_preview: None,
        user_gesture: None,
        await_promise: Some(true),
        throw_on_side_effect: None,
        timeout: None,
        disable_breaks: None,
        repl_mode: None,
        allow_unsafe_eval_blocked_by_csp: None,
        unique_context_id: None,
        serialization_options: None,
    }
}

fn runtime_evaluate_handle(
    expression: String,
    context_id: Runtime::ExecutionContextId,
) -> Runtime::Evaluate {
    let mut evaluate = runtime_evaluate(expression, context_id);
    evaluate.return_by_value = Some(false);
    evaluate
}

fn exception_message(exception: &Runtime::ExceptionDetails) -> String {
    exception
        .exception
        .as_ref()
        .and_then(|value| value.description.as_deref())
        .unwrap_or(&exception.text)
        .to_string()
}

const OVERLAY_SCRIPT: &str = include_str!("browser_overlays.js");

pub(crate) fn utility_init_script() -> Page::AddScriptToEvaluateOnNewDocument {
    Page::AddScriptToEvaluateOnNewDocument {
        source: wrapped_bootstrap(),
        world_name: Some(UTILITY_WORLD_NAME.to_string()),
        include_command_line_api: None,
        run_immediately: Some(true),
    }
}

pub(crate) fn oopif_auto_attach() -> Target::SetAutoAttach {
    Target::SetAutoAttach {
        auto_attach: true,
        wait_for_debugger_on_start: false,
        flatten: Some(true),
        filter: None,
    }
}

fn clear_main_world_binding_script() -> Page::AddScriptToEvaluateOnNewDocument {
    Page::AddScriptToEvaluateOnNewDocument {
        source: format!("delete globalThis[{BINDING_NAME:?}]"),
        world_name: None,
        include_command_line_api: None,
        run_immediately: Some(true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tab_gate::{SpatialChange, TabGate};

    const TAB: &str = "tab";
    const FRAME: &str = "frame";
    const URL: &str = "https://example.test/";

    #[test]
    fn evicted_pointer_events_are_unknown_not_aborted() {
        let events = std::collections::VecDeque::from([(
            "other-frame".into(),
            "other-loader".into(),
            "load".into(),
        )]);
        assert_eq!(
            pointer_loader_status(&events, "frame", "evicted", "load"),
            None
        );
        assert_eq!(
            pointer_loader_status(&events, "frame", "evicted", "commit"),
            None
        );
    }

    #[test]
    fn evicted_pointer_wait_checks_the_committed_loader_before_using_load_state() {
        use refact_integrations::browser_models::BrowserLoadState;
        use std::time::Duration;

        let world = WorldManager::default();
        world
            .state
            .lock()
            .unwrap()
            .tabs
            .entry(TAB.into())
            .or_default();
        world.record_pointer_loader_event(TAB, FRAME, "clicked", "start");
        for i in 0..128 {
            world.record_pointer_loader_event(TAB, "other-frame", &format!("child-{i}"), "load");
        }
        let network = crate::NetworkMonitorHandle::default();
        let wait = |load| {
            world.wait_for_pointer_loader(TAB, FRAME, "clicked", &network, load, Duration::ZERO)
        };
        network.frame_committed(TAB, FRAME, "old");
        network.lifecycle(TAB, FRAME, "old", "load");
        assert!(wait(Some(BrowserLoadState::Load)).is_err());
        assert!(wait(None).is_err());
        network.lifecycle(TAB, FRAME, "clicked", "init");
        assert!(wait(None).is_err());
        network.frame_committed(TAB, FRAME, "clicked");
        assert_eq!(wait(None), Ok(true));
        assert!(wait(Some(BrowserLoadState::Load)).is_err());
        network.lifecycle(TAB, FRAME, "clicked", "load");
        assert_eq!(wait(Some(BrowserLoadState::Load)), Ok(true));
    }

    #[test]
    fn pointer_loader_follows_newer_same_frame_and_distinguishes_abort() {
        let mut events = std::collections::VecDeque::new();
        let push =
            |events: &mut std::collections::VecDeque<_>, frame: &str, loader: &str, event: &str| {
                events.push_back((frame.into(), loader.into(), event.into()))
            };
        push(&mut events, "frame", "old", "load");
        push(&mut events, "frame", "clicked", "start");
        push(&mut events, "", "clicked", "aborted");
        assert_eq!(
            pointer_loader_status(&events, "frame", "clicked", "load"),
            Some(false)
        );
        push(&mut events, "frame", "replacement", "start");
        push(&mut events, "other", "foreign", "commit");
        push(&mut events, "other", "foreign", "load");
        assert_eq!(
            pointer_loader_status(&events, "frame", "clicked", "load"),
            None
        );
        push(&mut events, "frame", "replacement", "commit");
        push(&mut events, "frame", "replacement", "load");
        assert_eq!(
            pointer_loader_status(&events, "frame", "clicked", "load"),
            Some(true)
        );
    }

    fn project_frame(id: &str, loader: &str) -> Value {
        serde_json::json!({
            "id": id,
            "loaderId": loader,
            "url": URL,
            "domainAndRegistry": "example.test",
            "securityOrigin": "https://example.test",
            "mimeType": "text/html",
            "secureContextType": "Secure",
            "crossOriginIsolatedContextType": "NotIsolated",
            "gatedAPIFeatures": [],
        })
    }

    fn dispatch_event(manager: &WorldManager, method: &str, params: Value) {
        let event = serde_json::from_value(serde_json::json!({"method": method, "params": params}))
            .unwrap();
        manager.handle_event(TAB, &event);
    }

    fn commit_project_frame(manager: &WorldManager, id: &str, loader: &str) {
        dispatch_event(
            manager,
            "Page.frameNavigated",
            serde_json::json!({"frame": project_frame(id, loader), "type": "Navigation"}),
        );
    }

    fn project_context_created(
        manager: &WorldManager,
        name: &str,
        unique_id: &str,
        aux_data: Option<Value>,
    ) {
        let mut context =
            serde_json::json!({"id": 7, "origin": URL, "name": name, "uniqueId": unique_id});
        if let Some(aux_data) = aux_data {
            context["auxData"] = aux_data;
        }
        dispatch_event(
            manager,
            "Runtime.executionContextCreated",
            serde_json::json!({"context": context}),
        );
    }

    fn project_context_destroyed(manager: &WorldManager, unique_id: &str) {
        dispatch_event(
            manager,
            "Runtime.executionContextDestroyed",
            serde_json::json!({"executionContextId": 7, "executionContextUniqueId": unique_id}),
        );
    }

    fn isolated_frame(frame: &str) -> Value {
        serde_json::json!({"frameId": frame, "type": "isolated", "isDefault": false})
    }

    #[test]
    fn overlay_reports_are_bound_to_utility_context_token_and_owner() {
        let manager = WorldManager::default();
        manager.record_context_creation(TAB, 7, UTILITY_WORLD_NAME, "utility", None);
        manager.record_context(TAB, FRAME.to_string(), 7).unwrap();
        manager.prepare_overlay(TAB, 11);
        let token = manager.begin_picker(TAB);
        let picked = |token| {
            serde_json::json!({"name":"overlay","payload":{
            "kind":"picker","token":token,"picked":{"selector":"button","innerText":"Private selection","bbox":{"x":1,"y":2,"width":3,"height":4}}
        }}).to_string()
        };
        manager.dispatch_binding(TAB, 8, &picked(token));
        manager.dispatch_binding(TAB, 7, &picked(token + 1));
        assert!(manager.overlay_selection(TAB, 11).picker.active);
        manager.dispatch_binding(TAB, 7, &picked(token));
        let first = manager.overlay_selection(TAB, 11);
        assert!(!first.picker.active);
        assert_eq!(first.picker.picked.unwrap().inner_text, "Private selection");
        let annotation = manager.annotation_token(TAB);
        let report = |token| {
            serde_json::json!({"name":"overlay","payload":{
            "kind":"annotations","token":token,"active":true,"items":[{"index":1,"type":"rect","selector":"","innerText":"","caption":"Private note","bbox":{"x":1,"y":2,"width":3,"height":4}}]
        }}).to_string()
        };
        manager.dispatch_binding(TAB, 7, &report(annotation));
        assert_eq!(
            manager.overlay_selection(TAB, 11).annotations.items.len(),
            1
        );
        assert_eq!(
            manager.overlay_selection(TAB, 12),
            OverlaySelection::default()
        );
        manager.prepare_overlay(TAB, 12);
        let new_token = manager.begin_picker(TAB);
        manager.dispatch_binding(TAB, 7, &report(annotation));
        manager.dispatch_binding(TAB, 7, &picked(token));
        let next = manager.overlay_selection(TAB, 12);
        assert!(next.picker.active);
        assert_eq!(next.picker.token, new_token);
        assert!(next.annotations.items.is_empty());
        manager.frame_navigated(TAB, &FRAME.to_string(), true);
        manager.dispatch_binding(TAB, 7, &picked(new_token));
        let after_nav = manager.overlay_selection(TAB, 12);
        assert_eq!(after_nav.picker.token, new_token);
        assert!(!after_nav.picker.active);
        assert!(after_nav.picker.picked.is_none());
        manager.tab_closed(TAB);
        assert_eq!(
            manager.overlay_selection(TAB, 12),
            OverlaySelection::default()
        );
    }

    #[derive(Clone, Default)]
    struct RecordingReleaser {
        released: Arc<Mutex<Vec<String>>>,
    }

    impl HandleReleaser for RecordingReleaser {
        fn release_scoped(&self, handle: &ElementHandle) {
            self.released.lock().unwrap().push(handle.object_id.clone());
        }
    }

    fn element(object_id: &str) -> ElementHandle {
        ElementHandle {
            object_id: object_id.to_string(),
            backend_node_id: Some(1),
            context_id: 7,
            frame_id: FRAME.to_string(),
        }
    }

    #[test]
    fn scoped_handle_releases_once_when_it_leaves_scope() {
        let releaser = RecordingReleaser::default();
        {
            let scoped = ScopedHandle::new(releaser.clone(), element("object-1"));
            assert_eq!(scoped.object_id, "object-1");
            assert!(releaser.released.lock().unwrap().is_empty());
        }
        assert_eq!(*releaser.released.lock().unwrap(), vec!["object-1"]);
    }

    #[test]
    fn scoped_handle_releases_while_unwinding_a_panic() {
        let releaser = RecordingReleaser::default();
        let panicking = releaser.clone();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _scoped = ScopedHandle::new(panicking, element("object-panic"));
            panic!("step failed before an explicit release");
        }));
        assert!(outcome.is_err());
        assert_eq!(*releaser.released.lock().unwrap(), vec!["object-panic"]);
    }

    #[test]
    fn closing_a_tab_forgets_its_world_and_ref_state() {
        let manager = WorldManager::default();
        manager.record_context_creation(TAB, 7, UTILITY_WORLD_NAME, "world-seven", None);
        manager.record_context(TAB, FRAME.to_string(), 7).unwrap();
        manager.refs.top_level_navigation(TAB);
        assert_eq!(manager.refs.ref_prefix(TAB).as_deref(), Some("f1"));
        manager.tab_closed(TAB);
        assert_eq!(manager.context_for_frame(TAB, &FRAME.to_string()), None);
        assert!(manager.frame_tree(TAB).is_none());
        assert_eq!(manager.refs.ref_prefix(TAB), None);
    }

    #[test]
    fn stream_context_identity_requires_a_live_named_utility_world_for_the_frame() {
        let manager = WorldManager::default();
        let identity = || manager.utility_context_unique_id(TAB, FRAME, 7);
        let create = |name, unique_id| {
            project_context_created(&manager, name, unique_id, Some(isolated_frame(FRAME)));
        };
        create(UTILITY_WORLD_NAME, "world-seven");
        assert_eq!(identity(), None);
        manager.record_context(TAB, FRAME.to_string(), 7).unwrap();
        assert_eq!(identity().as_deref(), Some("world-seven"));
        project_context_destroyed(&manager, "world-seven");
        assert_eq!(identity(), None);
        create("", "main-world");
        assert_eq!(identity(), None);
        create(UTILITY_WORLD_NAME, "");
        assert_eq!(identity(), None);
        create(UTILITY_WORLD_NAME, "replacement-world");
        manager.record_context(TAB, FRAME.to_string(), 7).unwrap();
        project_context_destroyed(&manager, "world-seven");
        assert_eq!(identity().as_deref(), Some("replacement-world"));
        manager.contexts_cleared(TAB);
        manager.record_context(TAB, FRAME.to_string(), 7).unwrap();
        assert_eq!(identity(), None);
    }

    #[test]
    fn reused_context_ignores_stale_destroy_events_without_revoking_replacement() {
        let manager = WorldManager::default();
        commit_project_frame(&manager, FRAME, "loader-one");
        let create = |unique_id| {
            project_context_created(
                &manager,
                UTILITY_WORLD_NAME,
                unique_id,
                Some(isolated_frame(FRAME)),
            );
            manager.record_context(TAB, FRAME.to_string(), 7).unwrap();
            manager.mark_initialized(TAB, 7);
        };
        create("old-world");
        assert_eq!(
            manager.utility_context_unique_id(TAB, FRAME, 7).as_deref(),
            Some("old-world")
        );
        let old_handle = element("old-object");
        manager.handles.register(TAB, old_handle.clone());
        create("replacement-world");
        assert!(manager.handles.validate(TAB, &old_handle).is_err());
        let replacement = element("replacement-object");
        manager.handles.register(TAB, replacement.clone());
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorded = calls.clone();
        manager.register_binding_callback(
            "fixture",
            Arc::new(move |call| {
                recorded
                    .lock()
                    .unwrap()
                    .push(call.payload["payload"].clone());
            }),
        );
        let bind = |value| {
            dispatch_event(
                &manager,
                "Runtime.bindingCalled",
                serde_json::json!({
                    "name": BINDING_NAME, "executionContextId": 7,
                    "payload": serde_json::json!({"name": "fixture", "payload": value}).to_string()
                }),
            )
        };
        let page = manager.project_page(TAB);
        for (stale, value) in [("old-world", 1), ("", 2)] {
            project_context_destroyed(&manager, stale);
            assert_eq!(
                manager.utility_context_unique_id(TAB, FRAME, 7).as_deref(),
                Some("replacement-world")
            );
            assert_eq!(
                manager.cached_project_title_context(TAB, &page).as_deref(),
                Some("replacement-world")
            );
            assert_eq!(manager.context_for_frame(TAB, &FRAME.to_string()), Some(7));
            assert!(manager.is_initialized(TAB, 7));
            assert!(manager.handles.validate(TAB, &replacement).is_ok());
            bind(value);
        }
        project_context_destroyed(&manager, "replacement-world");
        assert_eq!(manager.utility_context_unique_id(TAB, FRAME, 7), None);
        assert_eq!(manager.cached_project_title_context(TAB, &page), None);
        assert_eq!(manager.context_for_frame(TAB, &FRAME.to_string()), None);
        assert_eq!(manager.frame_for_context(TAB, 7), None);
        assert!(!manager.is_initialized(TAB, 7));
        assert!(manager.handles.validate(TAB, &replacement).is_err());
        bind(3);
        assert_eq!(
            *calls.lock().unwrap(),
            vec![serde_json::json!(1), serde_json::json!(2)]
        );
    }

    #[test]
    fn isolated_identity_stays_with_its_creation_frame_and_expires_on_detach() {
        let manager = WorldManager::default();
        commit_project_frame(&manager, FRAME, "loader-one");
        project_context_created(
            &manager,
            UTILITY_WORLD_NAME,
            "child-world",
            Some(isolated_frame("child")),
        );
        assert!(manager.record_context(TAB, FRAME.to_string(), 7).is_err());
        assert_eq!(manager.utility_context_unique_id(TAB, FRAME, 7), None);
        // A frame event can precede the command reply that would populate FrameTree.
        dispatch_event(
            &manager,
            "Page.frameDetached",
            serde_json::json!({"frameId": "child", "reason": "remove"}),
        );
        {
            let state = manager.state.lock().unwrap();
            assert!(!state.tabs[TAB].utility_context_identities.contains_key(&7));
            assert!(!state.tabs[TAB].utility_contexts.contains(&7));
        }
        project_context_created(
            &manager,
            UTILITY_WORLD_NAME,
            "root-world",
            Some(isolated_frame(FRAME)),
        );
        manager.record_context(TAB, FRAME.to_string(), 7).unwrap();
        project_context_destroyed(&manager, "child-world");
        assert_eq!(
            manager.utility_context_unique_id(TAB, FRAME, 7).as_deref(),
            Some("root-world")
        );
        dispatch_event(
            &manager,
            "Page.frameDetached",
            serde_json::json!({"frameId": FRAME, "reason": "remove"}),
        );
        assert_eq!(manager.context_for_frame(TAB, &FRAME.to_string()), None);
        assert_eq!(manager.frame_for_context(TAB, 7), None);
        assert!(!manager.state.lock().unwrap().tabs[TAB]
            .utility_context_identities
            .contains_key(&7));
    }

    #[test]
    fn project_page_reduces_root_commits_and_same_document_changes_only() {
        let start = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(10);
        let step = |seconds| start + std::time::Duration::from_secs(seconds);
        let mut page = ProjectPage::default();
        assert!(!page.has_root());
        assert!(!page.within_document("target-id", "https://example.test/#unknown", start));
        assert!(!page.committed("child", "child-loader", Some("root"), "child", None, start));
        assert!(page.committed(
            "root",
            "loader-one",
            None,
            "https://example.test/",
            Some("#old"),
            step(1)
        ));
        assert_eq!(page.url.as_ref(), "https://example.test/#old");
        assert!(page.has_root());
        assert!(!page.within_document("child", "child#fragment", step(2)));
        assert_eq!(page.cutoff, Some(step(1)));
        assert!(page.within_document("root", "https://example.test/?spa", step(3)));
        assert_eq!(page.loader.as_deref(), Some("loader-one"));
        assert_eq!(page.same_document, 1);
        assert!(!page.committed("root", "out-of-order", None, "old", None, step(2)));
        assert_eq!(page.url.as_ref(), "https://example.test/?spa");
        assert!(page.committed(
            "root",
            "loader-two",
            None,
            "https://example.test/?spa",
            None,
            step(4)
        ));
        assert_eq!(page.cutoff, Some(step(4)));
        assert_eq!(page.loader.as_deref(), Some("loader-two"));
        assert_eq!(page.same_document, 0);
        assert!(page.committed("new-root", "loader-three", None, "new", None, step(5)));
        assert!(!page.within_document("root", "stale", step(6)));
        assert_eq!(page.url.as_ref(), "new");
    }

    #[test]
    fn a_same_document_commit_fences_its_revision_and_remembers_the_previous_url() {
        let manager = WorldManager::default();
        let gate = Arc::new(TabGate::default());
        manager.observe_project_page(TAB, gate.navigation_observer());
        commit_project_frame(&manager, FRAME, "loader-one");
        let committed = manager.project_page(TAB);
        let committed_revision = gate.display_revision();
        assert_eq!(
            gate.spatial_since(committed_revision),
            committed.cutoff,
            "a cross-document commit admits frames stamped from the observed commit on"
        );
        assert!(!gate.awaits_post_commit_capture());
        let observed = SystemTime::now();
        dispatch_event(
            &manager,
            "Page.navigatedWithinDocument",
            serde_json::json!({
                "frameId": FRAME, "url": "https://example.test/?spa", "navigationType": "historyApi",
            }),
        );
        let page = manager.project_page(TAB);
        assert_eq!(page.url.as_ref(), "https://example.test/?spa");
        assert_eq!(page.previous_url, committed.url);
        let revision = gate.display_revision();
        assert_ne!(revision, committed_revision);
        assert_eq!(
            gate.spatial_changes().last(),
            Some(&(revision, SpatialChange::SameDocumentTransition))
        );
        assert!(gate.spatial_since(revision).unwrap() >= observed);
        assert!(gate.awaits_post_commit_capture());
        dispatch_event(
            &manager,
            "Page.navigatedWithinDocument",
            serde_json::json!({
                "frameId": "child", "url": "https://example.test/child#x", "navigationType": "fragment",
            }),
        );
        assert_eq!(
            gate.display_revision(),
            revision,
            "a child frame's fragment changes nothing"
        );
    }

    #[test]
    fn root_detach_invalidates_project_page_until_a_new_commit() {
        let manager = WorldManager::default();
        let cutoffs = Arc::new(Mutex::new(Vec::new()));
        let observed = cutoffs.clone();
        manager.observe_project_page(
            TAB,
            Arc::new(move |at, _| observed.lock().unwrap().push(at)),
        );
        commit_project_frame(&manager, FRAME, "loader-one");
        project_context_created(
            &manager,
            UTILITY_WORLD_NAME,
            "world",
            Some(isolated_frame(FRAME)),
        );
        let page = manager.project_page(TAB);
        assert_eq!(cutoffs.lock().unwrap().as_slice(), &[page.cutoff.unwrap()]);
        assert_eq!(
            manager.cached_project_title_context(TAB, &page).as_deref(),
            Some("world")
        );

        dispatch_event(
            &manager,
            "Page.frameDetached",
            serde_json::json!({"frameId": "child", "reason": "remove"}),
        );
        assert!(manager.project_page(TAB) == page);
        assert_eq!(cutoffs.lock().unwrap().as_slice(), &[page.cutoff.unwrap()]);

        dispatch_event(
            &manager,
            "Page.frameDetached",
            serde_json::json!({"frameId": FRAME, "reason": "swap"}),
        );
        let detached = manager.project_page(TAB);
        assert!(!detached.has_root());
        assert!(detached.url.is_empty());
        assert!(detached.cutoff >= page.cutoff);
        assert_eq!(
            cutoffs.lock().unwrap().as_slice(),
            &[page.cutoff.unwrap(), detached.cutoff.unwrap()]
        );
        assert!(manager.cached_project_title_context(TAB, &page).is_none());
        assert!(manager
            .cached_project_title_context(TAB, &detached)
            .is_none());

        let stale_tree = serde_json::from_value(
            serde_json::json!({"frame": project_frame(FRAME, "loader-one")}),
        )
        .unwrap();
        manager.record_frame_tree(TAB, &stale_tree);
        assert!(!manager.project_page(TAB).has_root());
        commit_project_frame(&manager, "new-root", "loader-two");
        assert!(manager.project_page(TAB).has_root());
    }

    #[test]
    fn project_title_cache_requires_named_isolated_root_context_and_current_loader() {
        let manager = WorldManager::default();
        commit_project_frame(&manager, FRAME, "loader-one");
        let first = manager.project_page(TAB);
        for (name, unique, aux) in [
            ("", "main", Some(isolated_frame(FRAME))),
            (UTILITY_WORLD_NAME, "no-aux", None),
            (UTILITY_WORLD_NAME, "child", Some(isolated_frame("child"))),
            (
                UTILITY_WORLD_NAME,
                "not-isolated",
                Some(serde_json::json!({"frameId": FRAME, "type": "default"})),
            ),
            (UTILITY_WORLD_NAME, "", Some(isolated_frame(FRAME))),
        ] {
            project_context_created(&manager, name, unique, aux);
            assert!(manager.cached_project_title_context(TAB, &first).is_none());
        }
        project_context_created(
            &manager,
            UTILITY_WORLD_NAME,
            "first-world",
            Some(isolated_frame(FRAME)),
        );
        assert_eq!(
            manager.cached_project_title_context(TAB, &first).as_deref(),
            Some("first-world")
        );

        commit_project_frame(&manager, FRAME, "loader-two");
        let second = manager.project_page(TAB);
        assert_eq!(first.url, second.url);
        assert!(manager.cached_project_title_context(TAB, &first).is_none());
        assert!(manager.cached_project_title_context(TAB, &second).is_none());
        project_context_created(
            &manager,
            UTILITY_WORLD_NAME,
            "second-world",
            Some(isolated_frame(FRAME)),
        );
        project_context_destroyed(&manager, "first-world");
        assert!(manager.cached_project_title_context(TAB, &first).is_none());
        assert_eq!(
            manager
                .cached_project_title_context(TAB, &second)
                .as_deref(),
            Some("second-world")
        );
        project_context_destroyed(&manager, "second-world");
        assert!(manager.cached_project_title_context(TAB, &second).is_none());

        project_context_created(
            &manager,
            UTILITY_WORLD_NAME,
            "fresh-world",
            Some(isolated_frame(FRAME)),
        );
        manager.contexts_cleared(TAB);
        assert!(manager.cached_project_title_context(TAB, &second).is_none());
    }

    #[test]
    fn destroyed_context_removes_frame_mapping() {
        let manager = WorldManager::default();
        project_context_created(
            &manager,
            UTILITY_WORLD_NAME,
            "world-seven",
            Some(isolated_frame(FRAME)),
        );
        manager.record_context(TAB, FRAME.to_string(), 7).unwrap();
        project_context_destroyed(&manager, "world-seven");
        assert_eq!(manager.context_for_frame(TAB, &FRAME.to_string()), None);
    }

    #[test]
    fn replacement_context_ignores_late_old_destruction() {
        let manager = WorldManager::default();
        project_context_created(
            &manager,
            UTILITY_WORLD_NAME,
            "world-seven",
            Some(isolated_frame(FRAME)),
        );
        manager.record_context(TAB, FRAME.to_string(), 7).unwrap();
        manager.record_context(TAB, FRAME.to_string(), 8).unwrap();
        project_context_destroyed(&manager, "world-seven");
        assert_eq!(manager.context_for_frame(TAB, &FRAME.to_string()), Some(8));
    }

    #[test]
    fn cleared_event_removes_every_context() {
        let manager = WorldManager::default();
        manager.record_context(TAB, FRAME.to_string(), 7).unwrap();
        manager.record_context(TAB, "child".to_string(), 8).unwrap();
        manager.contexts_cleared(TAB);
        assert_eq!(manager.context_for_frame(TAB, &FRAME.to_string()), None);
        assert_eq!(manager.context_for_frame(TAB, &"child".to_string()), None);
    }

    #[test]
    #[ignore = "launches an isolated owned Chrome; enable with REFACT_DISCOVERY_CHROME=1"]
    fn owned_chrome_bootstraps_a_cold_utility_world_by_value() {
        assert_eq!(std::env::var("REFACT_DISCOVERY_CHROME").as_deref(), Ok("1"));
        let profile = tempfile::tempdir().unwrap();
        let runtime = crate::BrowserRuntime::launch(
            profile.path().to_owned(),
            crate::BrowserLaunchOptions {
                headless: true,
                ..Default::default()
            },
        )
        .unwrap();
        let tab = runtime.browser.new_tab().unwrap();
        let tree = tab
            .call_method(Page::GetFrameTree(None))
            .unwrap()
            .frame_tree;
        let context = tab
            .call_method(Page::CreateIsolatedWorld {
                frame_id: tree.frame.id,
                world_name: Some(UTILITY_WORLD_NAME.to_owned()),
                grant_univeral_access: None,
            })
            .unwrap()
            .execution_context_id;
        let evaluate = |expression: &str| {
            let result = tab
                .call_method(runtime_evaluate(expression.to_owned(), context))
                .unwrap();
            assert!(result.exception_details.is_none());
            result.result.value.unwrap()
        };
        assert_eq!(
            evaluate("typeof globalThis.__refact_injected__"),
            "undefined"
        );
        let world = &runtime.world_manager;
        evaluate(
            "Object.defineProperty(globalThis, '__refact_injected__', { configurable: true, \
             set() { throw new Error('installation refused'); } }); true",
        );
        let error = world.ensure_bootstrap(&tab, context).unwrap_err();
        assert!(error.contains("installation refused"), "{error}");
        assert!(!world.is_initialized(tab.get_target_id(), context));
        assert_eq!(evaluate("delete globalThis.__refact_injected__"), true);

        world.ensure_bootstrap(&tab, context).unwrap();
        assert_eq!(
            evaluate(
                "const button = document.body.appendChild(document.createElement('button')); \
                 globalThis.__refact_injected__.getImplicitRole(button)",
            ),
            "button"
        );
    }

    #[test]
    fn utility_bootstrap_targets_named_world() {
        let script = utility_init_script();
        assert_eq!(script.world_name.as_deref(), Some(UTILITY_WORLD_NAME));
        assert_eq!(script.run_immediately, Some(true));
        assert!(script.source.contains(INJECTED_INSTANCE_NAME));
    }

    #[test]
    fn binding_cleanup_targets_main_world() {
        let script = clear_main_world_binding_script();
        assert_eq!(script.world_name, None);
        assert!(script.source.contains(BINDING_NAME));
    }

    #[test]
    fn oopif_auto_attach_is_recursive_and_flattened() {
        let attach = oopif_auto_attach();
        assert!(attach.auto_attach);
        assert_eq!(attach.flatten, Some(true));
    }

    #[test]
    fn stale_frame_errors_are_classified_case_insensitively() {
        for stale in [
            "Failed to create browser utility world for frame 42: No frame for given id",
            "Cannot find context with specified id",
            "Execution context was destroyed.",
            "cannot find object with given id",
        ] {
            assert!(
                crate::is_stale_frame_error(stale),
                "missed stale frame error: {stale}"
            );
        }

        for alive in [
            "",
            "Element not found",
            "Timed out after 5000ms",
            "Element handle object-1 is no longer valid",
            "Strict mode violation: frame locator resolved to 2 iframe elements",
            "Unable to make method calls because underlying connection is closed",
        ] {
            assert!(
                !crate::is_stale_frame_error(alive),
                "false positive stale frame error: {alive}"
            );
        }
    }

    #[test]
    fn detaching_a_frame_drops_its_utility_world_context() {
        let manager = WorldManager::default();
        manager.record_context_creation(TAB, 7, UTILITY_WORLD_NAME, "world-seven", None);
        manager.record_context(TAB, FRAME.to_string(), 7).unwrap();

        manager.frame_detached(TAB, FRAME);

        assert_eq!(manager.context_for_frame(TAB, &FRAME.to_string()), None);
    }

    #[test]
    fn binding_callbacks_receive_named_payloads_once() {
        let manager = WorldManager::default();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let callback_calls = calls.clone();
        manager.register_binding_callback(
            "record",
            Arc::new(move |call| callback_calls.lock().unwrap().push(call)),
        );
        manager.record_context_creation(TAB, 9, UTILITY_WORLD_NAME, "world-nine", None);
        manager.dispatch_binding(TAB, 9, r#"{"name":"record","payload":{"ok":true}}"#);
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].execution_context_id, 9);
        assert_eq!(calls[0].payload["payload"]["ok"], true);
    }
}
