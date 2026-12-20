mod actionability;
pub mod artifact_store;
pub mod artifacts;
pub mod assertions;
pub mod cdp;
pub mod changes;
pub mod clock;
pub mod context_state;
pub mod coverage;
pub mod devices;
pub mod dialogs;
pub mod drag;
pub mod files;
pub mod forms;
mod frames;
mod handles;
pub mod har;
mod hit_target;
pub mod http_client;
mod init_scripts;
mod injected_source;
mod keyboard;
pub mod launch;
mod locator_gen;
mod locator_handlers;
mod locators;
mod mouse;
mod network;
pub mod profiling;
pub mod project_frame_stream;
pub mod raw_cdp;
mod refs;
mod routing;
pub mod screencast;
pub mod sessions;
pub mod shell;
mod snapshot;
pub mod tab_gate;
mod us_keyboard_layout;
pub mod visibility;
pub mod webauthn;
pub mod websocket;
#[cfg(windows)]
pub mod windows_profiles;
mod world;

pub use actionability::{
    ACTION_RETRY_BACKOFF_MS, EXPECT_RETRY_BACKOFF_MS, LOCATOR_RETRY_BACKOFF_MS,
    MAX_CALL_LOG_ENTRIES, ActionKind, ActionabilityDiagnostic, ActionabilityDriver,
    ActionabilityEngine, ActionabilityError, ActionabilityExecutionMode, ActionabilitySuccess,
    ActionabilityTimeouts, CallLog, Clock, Deadline, ExpectPollResult, FUNCTION_POLL_BACKOFF_MS,
    LocatorOutcome, RequiredStates, SystemClock, TimeoutError, TimeoutKind, required_states,
};
pub use cdp::{
    CDP_INLINE_RESULT_LIMIT_BYTES, CdpGuardrail, CdpSession, bounded_cdp_text,
    classify_cdp_command, redact_cdp_result,
};
pub use dialogs::{DialogDecision, DialogManager, DialogResponse};
pub use drag::{
    CdpDragObserver, DragObserver, FileDropResult, FileDropTarget, drag_and_drop, drop_files,
    verify_file_drop,
};
pub use clock::{
    CLOCK_SOURCE, ClockManager, ClockOp, ClockState, current_wall_ms, parse_clock_ticks,
    parse_clock_time,
};
pub use context_state::{ContextState, MediaState, NetworkConditions, ViewportState};
pub use init_scripts::{InitScript, InitScriptManager, page_init_script};
pub use devices::DeviceDescriptor;
pub use handles::{
    CheckedState, ElementHandle, ElementState, ElementStateName, HandleError, HandleRegistry,
};
pub use frames::{
    FRAME_DETACHED_GUIDANCE, FRAME_DETACHED_PREFIX, FRAME_OWNER_MISSING_GUIDANCE,
    FrameExecutionContext, FrameHandle, FrameId, FrameInvalidation, FrameLocatorError,
    FrameSessionId, FrameTree, frame_detached_message, frame_owner_missing_message,
};
pub use files::{DownloadMonitor, DownloadTracker, FileChooserManager};
pub use hit_target::{
    CdpFrameHitTargetDriver, FrameHitTargetDriver, FrameOwnerGeometry, FramePointTranslation,
    FramePointTranslationGeometry, HitTargetController, HitTargetError, HitTargetPoint,
    HitTargetResult, InterceptorToken, complete_pointer_dispatch, install_interceptor, take_result,
    translate_point_to_frame, translate_point_to_frame_cdp,
};
pub use injected_source::{INJECTED_BUNDLE, wrapped_bootstrap};
pub use keyboard::{
    CdpKeyboardDispatcher, KeyEventPayload, KeyEventType, Keyboard, KeyboardDispatch,
    KeyboardDispatcher, KeyboardModifier, modifier_bitmask,
};
pub use us_keyboard_layout::has as is_known_key;
pub use launch::{
    BrowserGpuMode, BrowserLaunchOptions, BrowserProxyOptions, DEFAULT_IDLE_TIMEOUT,
    IGNORED_CHROME_DEFAULT_ARGS, MANDATORY_CHROME_ARGS, TRANSPORT_READ_TIMEOUT,
};
pub use locator_handlers::{
    DEFAULT_DISMISS_OVERLAYS_HANDLER, LocatorHandler, LocatorHandlerLease, LocatorHandlerOperation,
    LocatorHandlerProbe, LocatorHandlerRegistry, MAX_LOCATOR_HANDLER_STEPS,
};
pub use locator_gen::LocatorGenerationOptions;
pub use locators::{DEFAULT_TEST_ID_ATTRIBUTE, strict_mode_violation, test_id_locator};
pub use mouse::{
    CdpMouseDispatcher, ContentQuad, MainFrameCssPoint, MainFrameCssViewport, Mouse, MouseButton,
    MouseDispatch, MouseDispatcher, MouseError, MouseEventPayload, MouseEventType, MouseState,
    ScrollStrategy, TouchEventPayload, TouchEventType, clickable_point_from_quads,
};
pub use network::{
    NETWORK_IDLE_MS, NetworkLoadState, NetworkMonitorHandle, NetworkWaitFilters, RequestStarted,
    ResponseReceived, UrlMatcher, apply_network_report_mode, mask_text, summarize_network_entry,
};
pub use websocket::{WebSocketRegistry, install_websocket_router};
pub use refs::{ElementHandleInfo, Ref, RefError, RefParseError, RefRegistry, SnapshotGeneration};
pub use routing::{RouteRegistry, resolve_contained_path};
pub use snapshot::{
    AriaSnapshot, SnapshotBox, SnapshotFrame, SnapshotMode, SnapshotNode, SnapshotOptions,
    SnapshotSearchMatch, SnapshotSearchOptions, SnapshotSearchResult,
};
pub use us_keyboard_layout::{
    KEYPAD_LOCATION, KeyDefinition, KeyDescription, ShiftedKeyDefinition, US_KEYBOARD_LAYOUT,
};
pub use world::{
    BINDING_NAME, BindingCall, BindingCallback, HandleReleaser, INJECTED_INSTANCE_NAME,
    OverlayAnnotationKind, OverlayBox, OverlaySelection, ScopedHandle, TabHandleReleaser,
    TabScopedHandle, UTILITY_WORLD_NAME, WorldManager,
};

use std::collections::{BTreeMap, BTreeSet, HashMap, hash_map::DefaultHasher};
use std::hash::Hasher;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use headless_chrome::Browser;
use headless_chrome::protocol::cdp::types::Event;
use headless_chrome::protocol::cdp::{Network, Page};
use serde_json;
use tracing::{info, warn};
use uuid::Uuid;

use refact_chat_api::WindowBounds;
use refact_integrations::browser_types::{
    RecorderEvent, ConsoleEntry, NetworkEntry, MutationSummaryEntry, MAX_BUFFER_SIZE,
    SCROLL_DEBOUNCE_MS, apply_password_masking, enforce_buffer_limit, enforce_buffer_limit_for,
    flush_buffer_since,
};

const FRAME_RATE_LIMIT_MS: u128 = 500;
const FRAME_HASH_THRESHOLD: u64 = 50;

pub const MAX_CONSOLE_TEXT_BYTES: usize = 8 * 1024;
pub const NETWORK_MAX_TOTAL_BUFFER_BYTES: u32 = 32 * 1024 * 1024;
pub const NETWORK_MAX_RESOURCE_BUFFER_BYTES: u32 = 8 * 1024 * 1024;

pub fn normalize_timestamp_ms(ts: f64) -> f64 {
    if !ts.is_finite() || ts < 0.0 {
        return 0.0;
    }
    if ts < 10_000_000_000.0 {
        ts * 1000.0
    } else {
        ts
    }
}

pub fn console_level_label(debug_repr: &str) -> String {
    let mut label = String::with_capacity(debug_repr.len() + 2);
    for (index, ch) in debug_repr.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if index > 0 {
                label.push('_');
            }
            label.push(ch.to_ascii_lowercase());
        } else {
            label.push(ch);
        }
    }
    label
}

pub fn normalize_timestamp_ms_opt(ts: f64) -> Option<f64> {
    if !ts.is_finite() || ts < 0.0 {
        None
    } else if ts < 10_000_000_000.0 {
        Some(ts * 1000.0)
    } else {
        Some(ts)
    }
}

#[derive(Debug, Clone)]
pub struct AgentActionEntry {
    pub timestamp_ms: f64,
    pub action_type: String,
    pub summary: String,
}

fn flush_target_buffer<T: Clone>(
    entries: &[T],
    targets: &[Option<String>],
    cursors: &mut HashMap<String, usize>,
    target: &str,
) -> Vec<T> {
    let cursor = cursors.entry(target.into()).or_default();
    let start = (*cursor).min(entries.len());
    *cursor = entries.len();
    entries
        .iter()
        .zip(targets)
        .skip(start)
        .filter_map(|(entry, id)| (id.as_deref() == Some(target)).then(|| entry.clone()))
        .collect()
}

pub struct BrowserBuffers {
    pub action_buffer: Vec<RecorderEvent>,
    pub console_buffer: Vec<ConsoleEntry>,
    pub network_buffer: Vec<NetworkEntry>,
    pub mutation_summary: Vec<MutationSummaryEntry>,
    pub agent_action_buffer: Vec<AgentActionEntry>,
    pub last_send_action_cursor: usize,
    pub last_send_console_cursor: usize,
    pub last_report_console_cursor: usize,
    pub last_send_network_cursor: usize,
    pub last_report_network_cursor: usize,
    pub last_send_mutation_cursor: usize,
    pub last_timeline_action_cursor: usize,
    pub last_timeline_console_cursor: usize,
    pub last_timeline_network_cursor: usize,
    pub last_frame_hash: Option<u64>,
    pub last_send_url: Option<String>,
    pub last_frame_data: Option<Vec<u8>>,
    pub last_frame_time: Option<Instant>,
    pub mask_passwords: bool,
    pub raw_recorder_events: Arc<Mutex<Vec<String>>>,
    console_targets: Vec<Option<String>>,
    network_targets: Vec<Option<String>>,
    report_console_cursors: HashMap<String, usize>,
    report_network_cursors: HashMap<String, usize>,
    pub raw_console_entries: Arc<Mutex<Vec<(String, ConsoleEntry)>>>,
    pub raw_network_entries: Arc<Mutex<Vec<(String, NetworkEntry)>>>,
}

impl BrowserBuffers {
    pub fn new(mask_passwords: bool) -> Self {
        Self {
            action_buffer: Vec::new(),
            console_buffer: Vec::new(),
            network_buffer: Vec::new(),
            mutation_summary: Vec::new(),
            agent_action_buffer: Vec::new(),
            last_send_action_cursor: 0,
            last_send_console_cursor: 0,
            last_report_console_cursor: 0,
            last_send_network_cursor: 0,
            last_report_network_cursor: 0,
            last_send_mutation_cursor: 0,
            last_timeline_action_cursor: 0,
            last_timeline_console_cursor: 0,
            last_timeline_network_cursor: 0,
            last_frame_hash: None,
            last_send_url: None,
            last_frame_data: None,
            last_frame_time: None,
            mask_passwords,
            raw_recorder_events: Arc::new(Mutex::new(Vec::new())),
            console_targets: Vec::new(),
            network_targets: Vec::new(),
            report_console_cursors: HashMap::new(),
            report_network_cursors: HashMap::new(),
            raw_console_entries: Arc::new(Mutex::new(Vec::new())),
            raw_network_entries: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn drain_raw_events(&mut self) {
        let raw = std::mem::take(&mut *self.raw_recorder_events.lock().unwrap());
        for s in raw {
            self.handle_recorder_event(&s);
        }
        let console = std::mem::take(&mut *self.raw_console_entries.lock().unwrap());
        self.console_targets.resize(self.console_buffer.len(), None);
        for (target, entry) in console {
            self.console_buffer.push(entry);
            self.console_targets.push(Some(target));
            if self.console_buffer.len() > MAX_BUFFER_SIZE {
                let excess = self.console_buffer.len() - MAX_BUFFER_SIZE;
                self.console_buffer.drain(..excess);
                self.console_targets.drain(..excess);
                self.report_console_cursors
                    .values_mut()
                    .for_each(|cursor| *cursor = cursor.saturating_sub(excess));
                self.last_send_console_cursor =
                    self.last_send_console_cursor.saturating_sub(excess);
                self.last_report_console_cursor =
                    self.last_report_console_cursor.saturating_sub(excess);
                self.last_timeline_console_cursor =
                    self.last_timeline_console_cursor.saturating_sub(excess);
            }
        }
        let network = std::mem::take(&mut *self.raw_network_entries.lock().unwrap());
        self.network_targets.resize(self.network_buffer.len(), None);
        for (target, entry) in network {
            self.network_buffer.push(entry);
            self.network_targets.push(Some(target));
            if self.network_buffer.len() > MAX_BUFFER_SIZE {
                let excess = self.network_buffer.len() - MAX_BUFFER_SIZE;
                self.network_buffer.drain(..excess);
                self.network_targets.drain(..excess);
                self.report_network_cursors
                    .values_mut()
                    .for_each(|cursor| *cursor = cursor.saturating_sub(excess));
                self.last_send_network_cursor =
                    self.last_send_network_cursor.saturating_sub(excess);
                self.last_report_network_cursor =
                    self.last_report_network_cursor.saturating_sub(excess);
                self.last_timeline_network_cursor =
                    self.last_timeline_network_cursor.saturating_sub(excess);
            }
        }
    }

    pub fn handle_recorder_event(&mut self, json_str: &str) {
        match serde_json::from_str::<RecorderEvent>(json_str) {
            Ok(event) => {
                let event = if self.mask_passwords {
                    apply_password_masking(&event)
                } else {
                    event
                };

                if event.is_scroll() {
                    if let Some(last) = self.action_buffer.last() {
                        if last.is_scroll() {
                            let last_ts = last.timestamp();
                            let new_ts = event.timestamp();
                            if (new_ts - last_ts) < SCROLL_DEBOUNCE_MS {
                                self.action_buffer.pop();
                            }
                        }
                    }
                }

                match &event {
                    RecorderEvent::MutationSummary {
                        added,
                        removed,
                        changed,
                        timestamp,
                    } => {
                        self.mutation_summary.push(MutationSummaryEntry {
                            timestamp: *timestamp,
                            added: *added,
                            removed: *removed,
                            changed: *changed,
                            descriptions: Vec::new(),
                        });
                        enforce_buffer_limit(
                            &mut self.mutation_summary,
                            &mut self.last_send_mutation_cursor,
                        );
                    }
                    // Toolbar clicks are not page actions, and nothing reads them from here.
                    RecorderEvent::ToolbarAction {
                        ..
                    } => {}
                    _ => {
                        self.action_buffer.push(event);
                        enforce_buffer_limit_for(
                            &mut self.action_buffer,
                            &mut [
                                &mut self.last_send_action_cursor,
                                &mut self.last_timeline_action_cursor,
                            ],
                        );
                    }
                }
            }
            Err(e) => {
                warn!("Failed to parse recorder event: {}: {}", e, json_str);
            }
        }
    }

    pub fn flush_action_buffer(&mut self) -> Vec<RecorderEvent> {
        flush_buffer_since(&self.action_buffer, &mut self.last_send_action_cursor)
    }

    pub fn flush_console_buffer(&mut self) -> Vec<ConsoleEntry> {
        flush_buffer_since(&self.console_buffer, &mut self.last_send_console_cursor)
    }

    pub fn tab_console<'a>(&'a self, target: &'a str) -> impl Iterator<Item = &'a ConsoleEntry> {
        self.console_buffer
            .iter()
            .zip(&self.console_targets)
            .filter_map(move |(entry, id)| (id.as_deref() == Some(target)).then_some(entry))
    }

    pub fn console_matches_target(&self, index: usize, target: &str) -> bool {
        self.console_targets.get(index).and_then(Option::as_deref) == Some(target)
    }

    pub fn flush_tab_report_console(&mut self, target: &str) -> Vec<ConsoleEntry> {
        flush_target_buffer(
            &self.console_buffer,
            &self.console_targets,
            &mut self.report_console_cursors,
            target,
        )
    }

    pub fn flush_tab_report_network(&mut self, target: &str) -> Vec<NetworkEntry> {
        flush_target_buffer(
            &self.network_buffer,
            &self.network_targets,
            &mut self.report_network_cursors,
            target,
        )
    }

    fn retire_target_report_cursors(&mut self, target: &str) {
        self.report_console_cursors.remove(target);
        self.report_network_cursors.remove(target);
    }

    #[cfg(test)]
    pub fn flush_report_console(&mut self) -> Vec<ConsoleEntry> {
        flush_buffer_since(&self.console_buffer, &mut self.last_report_console_cursor)
    }

    pub fn flush_network_buffer(&mut self) -> Vec<NetworkEntry> {
        flush_buffer_since(&self.network_buffer, &mut self.last_send_network_cursor)
    }

    #[cfg(test)]
    pub fn flush_report_network(&mut self) -> Vec<NetworkEntry> {
        flush_buffer_since(&self.network_buffer, &mut self.last_report_network_cursor)
    }

    pub fn flush_mutation_summary(&mut self) -> Vec<MutationSummaryEntry> {
        flush_buffer_since(&self.mutation_summary, &mut self.last_send_mutation_cursor)
    }

    pub fn drain_agent_actions(&mut self) -> Vec<AgentActionEntry> {
        std::mem::take(&mut self.agent_action_buffer)
    }

    pub fn push_agent_action(&mut self, action_type: &str, summary: &str) {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as f64;
        self.agent_action_buffer.push(AgentActionEntry {
            timestamp_ms: now_ms,
            action_type: action_type.to_string(),
            summary: summary.to_string(),
        });
        if self.agent_action_buffer.len() > MAX_BUFFER_SIZE {
            let excess = self.agent_action_buffer.len() - MAX_BUFFER_SIZE;
            self.agent_action_buffer.drain(..excess);
        }
    }

    pub fn flush_timeline_events(
        &mut self,
    ) -> (Vec<RecorderEvent>, Vec<ConsoleEntry>, Vec<NetworkEntry>) {
        let action_start = self
            .last_timeline_action_cursor
            .min(self.action_buffer.len());
        let new_actions = self.action_buffer[action_start..].to_vec();
        self.last_timeline_action_cursor = self.action_buffer.len();

        let console_start = self
            .last_timeline_console_cursor
            .min(self.console_buffer.len());
        let new_console = self.console_buffer[console_start..].to_vec();
        self.last_timeline_console_cursor = self.console_buffer.len();

        let network_start = self
            .last_timeline_network_cursor
            .min(self.network_buffer.len());
        let new_network = self.network_buffer[network_start..].to_vec();
        self.last_timeline_network_cursor = self.network_buffer.len();

        (new_actions, new_console, new_network)
    }

    pub fn commit_cursors(&mut self, url: Option<&str>) {
        self.flush_action_buffer();
        self.flush_console_buffer();
        self.flush_network_buffer();
        self.flush_mutation_summary();
        self.last_send_url = url.map(str::to_string);
    }

    pub fn page_changed(&self, url: &str) -> bool {
        self.last_send_url.as_deref() != Some(url)
    }

    pub fn is_frame_rate_limited(&self) -> bool {
        if let Some(last_time) = self.last_frame_time {
            last_time.elapsed().as_millis() < FRAME_RATE_LIMIT_MS
        } else {
            false
        }
    }

    pub fn should_emit_frame(&self, new_hash: u64) -> bool {
        if self.is_frame_rate_limited() {
            return false;
        }
        match self.last_frame_hash {
            Some(old_hash) => hash_distance(old_hash, new_hash) > FRAME_HASH_THRESHOLD,
            None => true,
        }
    }

    pub fn update_frame_state(&mut self, hash: u64, data: Vec<u8>) {
        self.last_frame_hash = Some(hash);
        self.last_frame_data = Some(data);
        self.last_frame_time = Some(Instant::now());
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TabMeta {
    pub name: Option<String>,
    pub opened_by_chat: Option<String>,
    pub last_chat: Option<String>,
    pub last_used_ms: Option<u64>,
    pub initiator: shell::events::Initiator,
    pub agent_access: shell::events::AgentAccess,
}

impl TabMeta {
    pub fn for_open(
        chat_id: Option<&str>,
        initiator: shell::events::Initiator,
        now_ms: u64,
    ) -> Self {
        let last_chat = chat_id.filter(|_| initiator != shell::events::Initiator::User);
        Self {
            opened_by_chat: chat_id.map(str::to_owned),
            last_chat: last_chat.map(str::to_owned),
            last_used_ms: last_chat.map(|_| now_ms),
            initiator,
            ..Self::default()
        }
    }

    pub fn check_agent_access(&self, tab_id: &str) -> Result<(), String> {
        if self.agent_access == shell::events::AgentAccess::UserOnly {
            Err(format!("The user has taken over tab {tab_id}"))
        } else {
            Ok(())
        }
    }

    pub fn is_unowned(&self) -> bool {
        self.opened_by_chat.is_none() && self.last_chat.is_none()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
pub struct PaneMetrics {
    pub width: u32,
    pub height: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_scale_factor: Option<f64>,
    #[serde(skip)]
    pub zoom: f64,
}

/// Viewport metrics the Browser UI asked for, per tab, with the last requested size as the
/// default for tabs that have none yet. Entries live and die with their runtime and tab.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PaneSizes {
    size: Option<PaneMetrics>,
    tab_sizes: HashMap<String, PaneMetrics>,
}

impl PaneSizes {
    pub fn desired(&self, tab_id: Option<&str>) -> Option<PaneMetrics> {
        tab_id
            .and_then(|id| self.tab_sizes.get(id).copied())
            .or(self.size)
    }

    pub fn tab_size(&self, tab_id: &str) -> Option<PaneMetrics> {
        self.tab_sizes.get(tab_id).copied()
    }

    pub fn remember(&mut self, tab_id: Option<&str>, size: PaneMetrics) {
        let before = self.clone();
        if size.zoom == 1.0 {
            self.size = Some(size);
        }
        if let Some(tab_id) = tab_id {
            self.tab_sizes.insert(tab_id.to_string(), size);
        }
        if *self != before {
            changes::notify(changes::BrowserChange::Tabs);
        }
    }

    /// A tab shown at the default size keeps it when the default later changes.
    pub fn keep_tab_size(&mut self, tab_id: &str, size: PaneMetrics) {
        if let std::collections::hash_map::Entry::Vacant(entry) =
            self.tab_sizes.entry(tab_id.to_string())
        {
            entry.insert(size);
            changes::notify(changes::BrowserChange::Tabs);
        }
    }

    pub fn forget_tab(&mut self, tab_id: &str) {
        if self.tab_sizes.remove(tab_id).is_some() {
            changes::notify(changes::BrowserChange::Tabs);
        }
    }

    pub fn retain_tabs(&mut self, live: &BTreeSet<String>) {
        let before = self.tab_sizes.len();
        self.tab_sizes.retain(|id, _| live.contains(id));
        if self.tab_sizes.len() != before {
            changes::notify(changes::BrowserChange::Tabs);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatTabChoice {
    Own(String),
    ClaimActive(String),
    CreateNew,
}

/// Default tab for a chat's shared-runtime call: its most recently used live tab, else the
/// active tab while nobody owns it, else a fresh tab of its own.
pub fn choose_chat_tab(
    chat_id: &str,
    live_tab_ids: &[String],
    tab_meta: &HashMap<String, TabMeta>,
    active_tab_id: Option<&str>,
) -> ChatTabChoice {
    let own = live_tab_ids
        .iter()
        .filter_map(|id| Some((id, tab_meta.get(id)?)))
        .filter(|(_, meta)| {
            meta.agent_access != shell::events::AgentAccess::UserOnly
                && meta.last_chat.as_deref() == Some(chat_id)
        })
        .max_by_key(|(_, meta)| meta.last_used_ms);
    if let Some((id, _)) = own {
        return ChatTabChoice::Own(id.clone());
    }
    match active_tab_id {
        Some(active)
            if tab_meta.get(active).is_none_or(|meta| {
                meta.is_unowned()
                    && meta.initiator != shell::events::Initiator::User
                    && meta.agent_access != shell::events::AgentAccess::UserOnly
            }) =>
        {
            ChatTabChoice::ClaimActive(active.to_string())
        }
        _ => ChatTabChoice::CreateNew,
    }
}

/// Records one chat call: tabs it opened become its own unless already owned, and the tab
/// it ended on becomes its most recently used tab, named when `tab_name` is given.
pub fn record_chat_tab_use(
    tab_meta: &mut HashMap<String, TabMeta>,
    chat_id: &str,
    new_tab_ids: &[String],
    tab_id: Option<&str>,
    tab_name: Option<&str>,
    now_ms: u64,
) {
    let before = tab_meta.clone();
    record_tab_meta(tab_meta, chat_id, new_tab_ids, tab_id, tab_name, now_ms);
    if *tab_meta != before {
        changes::notify(changes::BrowserChange::Tabs);
    }
}

fn record_tab_meta(
    tab_meta: &mut HashMap<String, TabMeta>,
    chat_id: &str,
    new_tab_ids: &[String],
    tab_id: Option<&str>,
    tab_name: Option<&str>,
    now_ms: u64,
) {
    for id in new_tab_ids {
        let meta = tab_meta.entry(id.clone()).or_default();
        if meta.opened_by_chat.is_none() {
            meta.opened_by_chat = Some(chat_id.to_string());
        }
    }
    if let Some(id) = tab_id {
        let meta = tab_meta.entry(id.to_string()).or_default();
        meta.last_chat = Some(chat_id.to_string());
        meta.last_used_ms = Some(now_ms);
        if let Some(name) = tab_name {
            meta.name = Some(name.to_string());
        }
    }
}

pub struct BrowserRuntime {
    pub runtime_id: String,
    pub ownership: Arc<RuntimeOwnership>,
    shell_services: Option<shell::Services>,
    shell_adoption: Option<tokio::task::JoinHandle<()>>,
    shell_history: Option<tokio::task::JoinHandle<()>>,
    pub recovery_fence: Option<String>,
    pub session_acknowledged: bool,
    pub losses: u64,
    pub context_state_dirty: bool,
    pub browser: Browser,
    document_checkpoint: Option<DocumentIdentity>,
    pub world_manager: WorldManager,
    pub dialog_manager: DialogManager,
    pub file_chooser_manager: Arc<FileChooserManager>,
    pub download_monitor: Arc<DownloadMonitor>,
    cdp_session: Option<Arc<cdp::CdpSession>>,
    pub active_tab_target_id: Option<String>,
    request_tab: Option<Option<String>>,
    closed_tab_target_ids: BTreeSet<String>,
    pub recording_tab_target_id: Option<String>,
    pub adopted_tab_target_ids: Vec<String>,
    pub tab_openers: HashMap<String, refact_integrations::browser_models::TabOpener>,
    pub tab_opened_by_step: HashMap<String, usize>,
    pub tab_meta: HashMap<String, TabMeta>,
    pub pane: PaneSizes,
    tab_gates: HashMap<String, Arc<tab_gate::TabGate>>,
    pub tab_devices: HashMap<String, context_state::ViewportState>,
    pub legacy_tab_viewports: HashMap<String, context_state::ViewportState>,
    pub profile_dir: PathBuf,
    pub downloads_dir: PathBuf,
    pub artifacts_dir: PathBuf,
    artifact_store: Arc<std::sync::OnceLock<Result<Arc<artifact_store::ArtifactStore>, String>>>,
    pub allowed_roots: Vec<PathBuf>,
    pub launch_options: BrowserLaunchOptions,
    pub buffers: BrowserBuffers,
    pub network_monitor: Arc<NetworkMonitorHandle>,
    pub route_registry: Arc<RouteRegistry>,
    route_interception_enabled: bool,
    fetch_policies: HashMap<String, routing::FetchPolicy>,
    pub websocket_registry: Arc<WebSocketRegistry>,
    pub har_recorder: Arc<har::HarRecorder>,
    pub coverage_manager: coverage::CoverageManager,
    pub screencast_manager: screencast::ScreencastManager,
    pub webauthn_manager: webauthn::WebAuthnManager,
    pub context_state: ContextState,
    pub launch_emulation: Option<context_state::LaunchEmulation>,
    pub cpu_throttled_tabs: BTreeSet<String>,
    pub clock: ClockManager,
    pub init_scripts: InitScriptManager,
    pub mouse_states: HashMap<String, MouseState>,
    pub idle_timeout: Duration,
    pub is_connected: bool,
    pub last_activity: Instant,
    pub frame_emitter_active: bool,
    pub locator_handlers: Arc<std::sync::Mutex<LocatorHandlerRegistry>>,
}

/// Ownership and health facts about a runtime that must stay readable while the runtime's
/// execution mutex is held by a long CDP call. Lookups by chat id and health probes read this
/// record instead of locking the runtime, so one wedged browser cannot stall the others.
pub struct RuntimeOwnership {
    runtime_id: String,
    browser: Browser,
    connection: RuntimeConnection<Browser>,
    endpoint: String,
    owner_epoch: std::sync::atomic::AtomicU64,
    closed_tabs: Mutex<BTreeSet<String>>,
    profile_dir: PathBuf,
    launch_options: BrowserLaunchOptions,
    state: Mutex<RuntimeOwnershipState>,
    probe_in_flight: std::sync::atomic::AtomicBool,
    invalidated: std::sync::atomic::AtomicBool,
    visibility: std::sync::OnceLock<Arc<visibility::Visibility>>,
    shell_events: std::sync::OnceLock<Arc<shell::events::ShellEvents>>,
    shell_adoption_wake: std::sync::OnceLock<Arc<tokio::sync::Notify>>,
    shell_journal: shell::journal::ActivityJournal,
    shell_tabs: shell::tab_state::RuntimeTabs,
    shell_files: shell::downloads::RuntimeFiles,
    dialogs: DialogManager,
    shell_auth: shell::auth::RuntimeAuth,
}

impl std::fmt::Debug for RuntimeOwnership {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeOwnership")
            .field("runtime_id", &self.runtime_id)
            .field("state", &self.snapshot())
            .finish()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuntimeOwnershipState {
    pub attached_chat_id: Option<String>,
    pub connected: bool,
    pub unresponsive_probes: u32,
}

struct RuntimeConnection<T> {
    transport: Mutex<Option<T>>,
    // Lock-free fence for callers that already hold gate/visibility state. Only
    // publish writes it, under the same mutex used by transport snapshots.
    epoch: std::sync::atomic::AtomicU64,
}

impl<T: Clone> RuntimeConnection<T> {
    fn new(transport: T) -> Self {
        Self {
            transport: Mutex::new(Some(transport)),
            epoch: std::sync::atomic::AtomicU64::new(0),
        }
    }

    fn epoch(&self) -> u64 {
        self.epoch.load(std::sync::atomic::Ordering::Acquire)
    }

    fn snapshot(&self, expected_epoch: Option<u64>) -> Option<(u64, T)> {
        let transport = self.transport.lock().unwrap_or_else(|e| e.into_inner());
        let epoch = self.epoch();
        if expected_epoch.is_some_and(|expected| expected != epoch) {
            return None;
        }
        Some((epoch, transport.as_ref()?.clone()))
    }

    fn retire(&self) {
        let retired = self
            .transport
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        drop(retired);
    }

    fn publish(&self, replacement: T) -> u64 {
        let mut transport = self.transport.lock().unwrap_or_else(|e| e.into_inner());
        let retired = transport.replace(replacement);
        let epoch = self.epoch.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
        drop(transport);
        drop(retired);
        epoch
    }

    fn apply_probe(
        &self,
        epoch: u64,
        state: &mut RuntimeOwnershipState,
        connected: bool,
    ) -> Option<bool> {
        let transport = self.transport.lock().unwrap_or_else(|e| e.into_inner());
        (transport.is_some() && self.epoch() == epoch).then(|| state.set_connected(connected))
    }
}

impl RuntimeOwnershipState {
    fn set_connected(&mut self, connected: bool) -> bool {
        let changed = self.connected != connected;
        self.connected = connected;
        if connected {
            self.unresponsive_probes = 0;
        }
        changed
    }
}

impl RuntimeOwnership {
    fn new(
        runtime_id: &str,
        browser: Browser,
        profile_dir: PathBuf,
        launch_options: BrowserLaunchOptions,
    ) -> Arc<Self> {
        Arc::new(Self {
            runtime_id: runtime_id.to_string(),
            endpoint: browser.get_ws_url(),
            connection: RuntimeConnection::new(browser.clone()),
            owner_epoch: std::sync::atomic::AtomicU64::new(1),
            closed_tabs: Mutex::new(BTreeSet::new()),
            browser,
            profile_dir,
            launch_options,
            state: Mutex::new(RuntimeOwnershipState {
                attached_chat_id: None,
                connected: true,
                unresponsive_probes: 0,
            }),
            probe_in_flight: std::sync::atomic::AtomicBool::new(false),
            invalidated: std::sync::atomic::AtomicBool::new(false),
            visibility: std::sync::OnceLock::new(),
            shell_events: std::sync::OnceLock::new(),
            shell_adoption_wake: std::sync::OnceLock::new(),
            shell_journal: shell::journal::ActivityJournal::default(),
            shell_tabs: Default::default(),
            shell_files: Default::default(),
            dialogs: DialogManager::default(),
            shell_auth: Default::default(),
        })
    }

    pub fn shell_events(&self) -> Option<&Arc<shell::events::ShellEvents>> {
        self.shell_events.get()
    }

    pub fn shell_adoption_wake(&self) -> Option<&Arc<tokio::sync::Notify>> {
        self.shell_adoption_wake.get()
    }

    pub fn shell_journal(&self) -> &shell::journal::ActivityJournal {
        &self.shell_journal
    }

    pub fn shell_files(&self) -> &shell::downloads::RuntimeFiles {
        &self.shell_files
    }

    pub fn viewer_attached(&self, tab_id: &str) -> bool {
        self.visibility
            .get()
            .is_some_and(|visibility| visibility.viewer_attached(tab_id))
    }

    pub fn invalidate(&self) {
        if let Some(events) = self.shell_events() {
            events.retire();
        }
        let retired = {
            let _owner = self.state.lock().unwrap_or_else(|e| e.into_inner());
            !self
                .invalidated
                .swap(true, std::sync::atomic::Ordering::AcqRel)
        };
        if retired {
            if let Some(visibility) = self.visibility.get() {
                visibility.stop();
            }
            changes::notify(changes::BrowserChange::Runtime);
        }
    }

    pub fn is_current_generation(&self) -> bool {
        !self.invalidated.load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn runtime_id(&self) -> &str {
        &self.runtime_id
    }

    pub fn profile_dir(&self) -> &std::path::Path {
        &self.profile_dir
    }

    pub fn launch_options(&self) -> &BrowserLaunchOptions {
        &self.launch_options
    }

    pub fn owns_browser_process(&self) -> bool {
        !self.profile_dir.as_os_str().is_empty()
    }

    pub fn snapshot(&self) -> RuntimeOwnershipState {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn attached_chat_id(&self) -> Option<String> {
        self.snapshot().attached_chat_id
    }

    pub fn is_connected(&self) -> bool {
        self.snapshot().connected
    }

    fn set_attached(&self, chat_id: Option<String>) {
        let changed = {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            let changed = state.attached_chat_id != chat_id;
            if changed {
                self.owner_epoch
                    .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                state.attached_chat_id = chat_id;
            }
            changed
        };
        if let Some(wake) = self.shell_adoption_wake() {
            wake.notify_one();
        }
        if changed {
            changes::notify(changes::BrowserChange::Runtime);
        }
    }

    /// Adopts the runtime for `chat_id` only while it is still unowned (or already owned by
    /// `chat_id`), so two chats racing for one free runtime cannot both win it.
    pub fn claim_if_unowned(&self, chat_id: &str) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        match state.attached_chat_id.as_deref() {
            None | Some("") => {
                self.owner_epoch
                    .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                state.attached_chat_id = Some(chat_id.to_string());
                drop(state);
                changes::notify(changes::BrowserChange::Runtime);
                true
            }
            Some(owner) => owner == chat_id,
        }
    }

    pub fn set_connected(&self, connected: bool) {
        let changed = self
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .set_connected(connected);
        if changed {
            changes::notify(changes::BrowserChange::Runtime);
        }
    }

    /// Runs a CDP health probe on a clone of the browser transport, which does not need the
    /// runtime mutex. Returns `None` when a probe is already in flight, so a wedged transport
    /// never stacks up probe threads.
    pub fn probe_connection(self: &Arc<Self>) -> Option<bool> {
        if self
            .probe_in_flight
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return None;
        }
        let result = self.probe_current_connection();
        self.probe_in_flight
            .store(false, std::sync::atomic::Ordering::SeqCst);
        result
    }

    fn probe_current_connection(&self) -> Option<bool> {
        self.is_current_generation().then_some(())?;
        let (epoch, browser) = self.connection.snapshot(None)?;
        let _deadline = headless_chrome::browser::transport::CommandDeadlineGuard::new(
            Instant::now() + Duration::from_secs(5),
        );
        let connected = browser.get_version().is_ok();
        let changed = {
            // Runtime invalidation also takes state. Connection retirement and
            // publication take only the connection mutex, never state or a gate.
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            self.is_current_generation().then_some(())?;
            self.connection.apply_probe(epoch, &mut state, connected)?
        };
        if changed {
            changes::notify(changes::BrowserChange::Runtime);
        }
        Some(connected)
    }

    /// Records that a bounded probe did not answer in time; returns the consecutive count.
    pub fn record_unresponsive_probe(&self) -> u32 {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.unresponsive_probes = state.unresponsive_probes.saturating_add(1);
        state.unresponsive_probes
    }

    pub fn connection_epoch(&self) -> u64 {
        self.connection.epoch()
    }

    pub fn is_connection_epoch(&self, epoch: u64) -> bool {
        self.is_current_generation() && self.connection_epoch() == epoch
    }

    pub fn render_on_demand(&self) -> bool {
        self.visibility.get().is_some()
    }

    fn visibility_connection(&self, epoch: u64) -> Option<Browser> {
        self.is_current_generation().then_some(())?;
        self.connection
            .snapshot(Some(epoch))
            .map(|(_, browser)| browser)
    }

    pub fn next_visibility_tick(&self) -> Option<Instant> {
        self.is_current_generation().then_some(())?;
        self.visibility.get()?.next_tick()
    }

    pub fn visibility_tick(&self, cancelled: &std::sync::atomic::AtomicBool) {
        if let Some(visibility) = self.visibility.get() {
            visibility.tick(self, cancelled);
        }
    }

    pub fn acquire_visibility(
        self: &Arc<Self>,
        epoch: u64,
        tab: &Arc<headless_chrome::Tab>,
        kind: visibility::LeaseKind,
        deadline: Instant,
    ) -> Result<Option<visibility::VisibilityLease>, String> {
        let Some(visibility) = self.visibility.get() else {
            return Ok(None);
        };
        let unavailable = || "browser visibility unavailable; action was not dispatched".to_owned();
        let current = || {
            self.is_connection_epoch(epoch)
                && self.has_stream_tab(tab)
                && self.is_connection_epoch(epoch)
                && self
                    .closed_tabs
                    .lock()
                    .is_ok_and(|tabs| !tabs.contains(tab.get_target_id().as_str()))
        };
        if !current() {
            return Err(unavailable());
        }
        let deadline = deadline.min(Instant::now() + visibility::ADMISSION_BUDGET);
        let lease = visibility.acquire(self, epoch, tab.get_target_id(), kind, deadline)?;
        if !current() {
            return Err(unavailable());
        }
        Ok(Some(lease))
    }

    pub fn owner_epoch(&self) -> u64 {
        self.owner_epoch.load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn with_chat_owner<T>(&self, chat_id: &str, f: impl FnOnce(u64) -> T) -> Option<T> {
        let state = self.state.lock().ok()?;
        (self.is_current_generation() && state.attached_chat_id.as_deref() == Some(chat_id))
            .then(|| f(self.owner_epoch()))
    }

    pub fn has_tab(&self, target_id: &str) -> bool {
        if self
            .closed_tabs
            .lock()
            .is_ok_and(|tabs| tabs.contains(target_id))
        {
            return false;
        }
        let Some((_, browser)) = self.connection.snapshot(None) else {
            return false;
        };
        browser
            .get_tabs()
            .lock()
            .is_ok_and(|tabs| tabs.iter().any(|tab| tab.get_target_id() == target_id))
    }

    pub(crate) fn has_stream_tab(&self, expected: &Arc<headless_chrome::Tab>) -> bool {
        let Some((_, browser)) = self.connection.snapshot(None) else {
            return false;
        };
        browser
            .get_tabs()
            .lock()
            .is_ok_and(|tabs| tabs.iter().any(|tab| Arc::ptr_eq(tab, expected)))
    }

    /// Every tab of the current connection of a current-generation runtime, except the tabs
    /// closed through the runtime. Reads neither the runtime mutex nor CDP, so observers can
    /// follow tabs while a long browser call holds the runtime.
    pub fn live_tabs(&self) -> Vec<Arc<headless_chrome::Tab>> {
        if !self.is_current_generation() {
            return Vec::new();
        }
        let closed = self
            .closed_tabs
            .lock()
            .map(|tabs| tabs.clone())
            .unwrap_or_default();
        let Some((_, browser)) = self.connection.snapshot(None) else {
            return Vec::new();
        };
        browser
            .get_tabs()
            .lock()
            .map(|tabs| {
                tabs.iter()
                    .filter(|tab| !closed.contains(tab.get_target_id().as_str()))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The live tab `target_id` of the current connection, as [`Self::live_tabs`] sees it.
    pub fn live_tab(&self, target_id: &str) -> Option<Arc<headless_chrome::Tab>> {
        self.live_tabs()
            .into_iter()
            .find(|tab| tab.get_target_id() == target_id)
    }

    pub fn process_id(&self) -> Option<u32> {
        self.browser.get_process_id()
    }
}

/// A connection epoch is not a new public session when the original document is verified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconnectOutcome {
    pub runtime_id: String,
    pub connection_epoch: u64,
    pub same_state_verified: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DocumentIdentity {
    target_id: String,
    frames: BTreeMap<String, String>,
}

/// Why reconnect cannot restore the per-tab devices of the tabs a fresh inventory still lists.
/// A device is restorable only when reconnect reattaches its tab and `replayable` holds: the
/// device is a chrome-tool viewport recorded for replay that no raw CDP command has touched
/// since. Project device emulation also overrides the user agent, which reconnect does not
/// replay. Devices of tabs that are gone are not checked.
fn reconnect_device_refusal(
    tab_devices: &HashMap<String, ViewportState>,
    replayable: impl Fn(&str, &ViewportState) -> bool,
    required: &BTreeSet<String>,
    inventory: &BTreeSet<String>,
) -> Option<String> {
    let live = || {
        tab_devices
            .iter()
            .filter(|(target_id, _)| inventory.contains(*target_id))
    };
    let unreplayed: BTreeSet<_> = live()
        .filter(|(target_id, _)| !required.contains(*target_id))
        .map(|(target_id, _)| target_id.clone())
        .collect();
    if !unreplayed.is_empty() {
        return Some(format!(
            "Reconnect refused: live device tabs {unreplayed:?} are neither adopted nor active, so their emulation cannot be replayed; live process retained"
        ));
    }
    let unknown: BTreeSet<_> = live()
        .filter(|(target_id, device)| !replayable(target_id, device))
        .map(|(target_id, _)| target_id.clone())
        .collect();
    (!unknown.is_empty()).then(|| format!(
        "Reconnect refused: the device emulation of tabs {unknown:?} is not known to be replayable (a project device, a stale record, or raw CDP was used in this engine process); live process retained"
    ))
}

/// The device is the chrome-tool viewport recorded for replay and no raw CDP command that could
/// have changed it was ever dispatched in this process (see [`raw_cdp`]).
fn legacy_device_replayable(
    legacy_tab_viewports: &HashMap<String, ViewportState>,
    raw_cdp_poisoned: bool,
    target_id: &str,
    device: &ViewportState,
) -> bool {
    !raw_cdp_poisoned && legacy_tab_viewports.get(target_id) == Some(device)
}

fn reconnect_context_is_default(state: &ContextState) -> bool {
    state.viewport.is_none()
        && state.media.color_scheme.is_none()
        && state.media.reduced_motion.is_none()
        && state.media.forced_colors.is_none()
        && state.media.contrast.is_none()
        && state.media.media.is_none()
        && state.locale.is_none()
        && state.timezone.is_none()
        && state.user_agent.is_none()
        && state.geolocation.is_none()
        && !state.offline
        && state.network_conditions.is_none()
        && state.extra_http_headers.is_empty()
        && state.permissions.is_empty()
        && state.http_credentials.is_none()
        && !state.block_service_workers
}

/// Discovery is asynchronous: connecting the browser socket does not register its tabs.
fn reconnect_targets_ready(required: &BTreeSet<String>, present: &BTreeSet<String>) -> bool {
    required.is_subset(present)
}

fn reconnect_target_requirements(
    adopted: &BTreeSet<String>,
    active: Option<&str>,
    inventory: &BTreeSet<String>,
) -> (BTreeSet<String>, BTreeSet<String>) {
    let missing = adopted.difference(inventory).cloned().collect();
    let mut required: BTreeSet<_> = adopted.intersection(inventory).cloned().collect();
    if let Some(active) = active {
        if inventory.contains(active) {
            required.insert(active.to_string());
        }
    }
    (required, missing)
}

fn same_document(
    before: Option<&DocumentIdentity>,
    after: Option<&DocumentIdentity>,
    active_target: Option<&str>,
) -> bool {
    matches!((before, after), (Some(before), Some(after)) if active_target == Some(before.target_id.as_str()) && before == after && !before.frames.is_empty())
}

fn reconnect_same_state_verified(
    missing: &BTreeSet<String>,
    before: Option<&DocumentIdentity>,
    after: Option<&DocumentIdentity>,
    active_target: Option<&str>,
) -> bool {
    missing.is_empty() && same_document(before, after, active_target)
}

fn document_identity(tab: &headless_chrome::Tab) -> Result<DocumentIdentity, String> {
    fn collect(
        tree: &Page::FrameTree,
        frames: &mut BTreeMap<String, String>,
    ) -> Result<(), String> {
        if tree.frame.loader_id.is_empty() {
            return Err("Document has no verifiable loader identity".into());
        }
        frames.insert(tree.frame.id.clone(), tree.frame.loader_id.clone());
        if let Some(children) = &tree.child_frames {
            for child in children {
                collect(child, frames)?;
            }
        }
        Ok(())
    }
    let tree = tab
        .call_method(Page::GetFrameTree(None))
        .map_err(|e| format!("Document verification: {e}"))?
        .frame_tree;
    let mut frames = BTreeMap::new();
    collect(&tree, &mut frames)?;
    Ok(DocumentIdentity {
        target_id: tab.get_target_id().to_string(),
        frames,
    })
}

impl BrowserRuntime {
    /// Holds the shared replay gate through the local raw send. A timeout after dispatch
    /// leaves the browser-side effect unknown; non-allowlisted commands therefore disqualify
    /// device replay until restart. The 30 s cap applies to the deadline, not gate release.
    pub fn send_raw_cdp(
        &mut self,
        method: &str,
        params: Option<&serde_json::Value>,
        target_id: Option<&str>,
    ) -> Result<serde_json::Value, String> {
        // One deadline governs gate admission, the session connection, the attach and the send
        // (see `CdpSession::send_before` for what it does and does not cut off).
        let deadline = raw_cdp::command_deadline(
            headless_chrome::browser::transport::CommandDeadlineGuard::current_deadline(),
        );
        let _in_flight = raw_cdp::shared(deadline)?;
        raw_cdp::note(method);
        #[cfg(any(test, feature = "test-support"))]
        raw_cdp::test_support::at_raw_send();
        let session = {
            // Opening the session dispatches nothing, so a guard may bound it.
            let _connect = headless_chrome::browser::transport::CommandDeadlineGuard::new(deadline);
            self.cdp_session()?
        };
        // Not under a nested guard: a dispatched command that then times out must stay a
        // witnessed transport failure with an unknown effect, as without the bound.
        session.send_before(method, params, target_id, deadline)
    }

    /// Records a chrome-tool device, kept in sync with its replay record.
    pub fn record_legacy_tab_device(
        &mut self,
        target_id: &str,
        viewport: context_state::ViewportState,
    ) {
        self.legacy_tab_viewports
            .insert(target_id.to_string(), viewport.clone());
        self.tab_devices.insert(target_id.to_string(), viewport);
    }

    /// The tab was restored to the shared context: drop its device and its replay record.
    pub fn forget_tab_device(&mut self, target_id: &str) {
        self.tab_devices.remove(target_id);
        self.legacy_tab_viewports.remove(target_id);
    }

    /// Every tab was restored to the shared context: drop all devices and replay records.
    pub fn forget_tab_devices(&mut self) {
        self.tab_devices.clear();
        self.legacy_tab_viewports.clear();
    }

    /// Call after successful work and before dispatch. A failed read clears the old baseline.
    pub fn checkpoint_document_identity(&mut self) -> Result<(), String> {
        self.document_checkpoint = None;
        let _deadline = headless_chrome::browser::transport::CommandDeadlineGuard::new(
            Instant::now() + Duration::from_secs(5),
        );
        let tab = self
            .get_active_tab()
            .ok_or("No active document to checkpoint")?;
        self.document_checkpoint = Some(document_identity(&tab)?);
        Ok(())
    }

    fn replay_launch_emulation(&self, tab: &headless_chrome::Tab) -> Result<(), String> {
        let Some(launch) = self.launch_emulation.as_ref() else {
            return Ok(());
        };
        let own_viewport = self.legacy_tab_viewports.get(tab.get_target_id());
        if let Some(viewport) = own_viewport.or(launch.viewport.as_ref()) {
            context_state::apply_viewport(tab, viewport)?;
        }
        if let Some(user_agent) = &launch.user_agent {
            context_state::apply_user_agent(tab, user_agent.clone(), None)?;
        }
        Ok(())
    }

    /// Reconnect only the pinned original browser. Never navigate, restore a URL or replay work.
    /// The caller must first verify the original process is alive and serialize by chat.
    pub fn reconnect_same_process(&mut self) -> Result<ReconnectOutcome, String> {
        if !self.ownership.is_current_generation() || !self.owns_browser_process() {
            return Err("Reconnect refused: no current owned browser process".into());
        }
        if self.context_state_dirty || self.clock.is_installed() || !self.init_scripts.is_empty() {
            return Err("Reconnect refused: dirty context or session-bound clock/init scripts cannot be verified without replay".into());
        }
        if !self.cpu_throttled_tabs.is_empty()
            || !reconnect_context_is_default(&self.context_state)
            || self.route_interception_enabled
            || !self.route_registry.is_empty()
            || self.coverage_manager.has_active_session()
            || self.screencast_manager.has_active_session()
            || self.webauthn_manager.has_active_session()
        {
            return Err("Reconnect refused: nondefault context, routes, coverage, screencast or WebAuthn are not qualified for session reattachment; live process retained".into());
        }
        let baseline = self.document_checkpoint.clone();
        let deadline = Instant::now() + Duration::from_secs(30);
        let _deadline = headless_chrome::browser::transport::CommandDeadlineGuard::new(deadline);
        let deadline =
            headless_chrome::browser::transport::CommandDeadlineGuard::current_deadline()
                .unwrap_or(deadline);
        if Instant::now() >= deadline {
            return Err("Reconnect refused: original deadline elapsed".into());
        }
        // Device replay must not overlap a raw CDP command of any runtime: hold the exclusive
        // gate from the device eligibility check below through replay and verification. Its
        // own CDP traffic does not take the shared gate.
        let _replay_gate = if self.tab_devices.is_empty() {
            None
        } else {
            let gate = raw_cdp::exclusive(deadline)
                .map_err(|error| format!("Reconnect refused: {error}; live process retained"))?;
            #[cfg(any(test, feature = "test-support"))]
            raw_cdp::test_support::at_reconnect();
            Some(gate)
        };
        let connection = Browser::connect_with_timeout(
            self.ownership.endpoint.clone(),
            self.launch_options.transport_read_timeout(),
        )
        .map_err(|e| format!("Reconnect failed (owned process retained): {e}"))?;
        changes::watch_targets(&connection);
        connection
            .set_default_command_timeout(Duration::from_secs(30))
            .map_err(|e| e.to_string())?;
        let inventory_session = cdp::CdpSession::connect(&self.ownership.endpoint)?;
        let adopted: BTreeSet<String> = self.adopted_tab_target_ids.iter().cloned().collect();
        let (reconnect_tabs, missing, inventory) = loop {
            if !self.ownership.is_current_generation() || Instant::now() >= deadline {
                connection.disconnect_transport();
                return Err("Reconnect refused: target registration timed out or runtime retired; owned process retained".into());
            }
            let response = inventory_session
                .send("Target.getTargets", None, None)
                .map_err(|e| format!("Reconnect target inventory failed: {e}"))?;
            let infos = response
                .get("targetInfos")
                .and_then(|v| v.as_array())
                .ok_or("Reconnect target inventory malformed")?;
            let mut inventory = BTreeSet::new();
            for target in infos {
                let kind = target
                    .get("type")
                    .and_then(|v| v.as_str())
                    .ok_or("Reconnect target type missing")?;
                if kind == "page" {
                    inventory.insert(
                        target
                            .get("targetId")
                            .and_then(|v| v.as_str())
                            .ok_or("Reconnect target ID missing")?
                            .to_string(),
                    );
                }
            }
            let (required, missing) = reconnect_target_requirements(
                &adopted,
                self.active_tab_target_id.as_deref(),
                &inventory,
            );
            // Checked against this fresh inventory: the old connection's cache never saw the
            // targets closed while its transport was dead.
            let raw_cdp_poisoned = raw_cdp::poisoned();
            if let Some(refusal) = reconnect_device_refusal(
                &self.tab_devices,
                |target_id, device| {
                    legacy_device_replayable(
                        &self.legacy_tab_viewports,
                        raw_cdp_poisoned,
                        target_id,
                        device,
                    )
                },
                &required,
                &inventory,
            ) {
                connection.disconnect_transport();
                return Err(refusal);
            }
            let tabs = connection
                .get_tabs()
                .lock()
                .map_err(|e| e.to_string())?
                .clone();
            let present = tabs
                .iter()
                .map(|tab| tab.get_target_id().to_string())
                .collect();
            if reconnect_targets_ready(&required, &present) {
                break (
                    tabs.into_iter()
                        .filter(|tab| required.contains(tab.get_target_id()))
                        .collect::<Vec<_>>(),
                    missing,
                    inventory,
                );
            }
            // The browser's event thread registers Tab objects asynchronously. Bound every
            // readiness wait by the same reconnect deadline, rechecking retirement each time.
            std::thread::park_timeout(
                Duration::from_millis(10).min(deadline.saturating_duration_since(Instant::now())),
            );
        };
        let tab = reconnect_tabs
            .iter()
            .find(|tab| Some(tab.get_target_id().as_str()) == self.active_tab_target_id.as_deref())
            .cloned();
        let after = tab.as_ref().and_then(|tab| document_identity(tab).ok());
        let verified = reconnect_same_state_verified(
            &missing,
            baseline.as_ref(),
            after.as_ref(),
            self.active_tab_target_id.as_deref(),
        );
        if !self.ownership.is_current_generation() || Instant::now() >= deadline {
            connection.disconnect_transport();
            return Err(
                "Reconnect refused: runtime retired or deadline elapsed before publication".into(),
            );
        }
        // Original owning Browser stays in RuntimeOwnership until actual runtime shutdown.
        // Retire the old transport before publishing a new connection or its callbacks.
        if let Some(visibility) = self.ownership.visibility.get() {
            visibility.before_reconnect();
        }
        self.ownership.connection.retire();
        self.browser.disconnect_transport();
        self.websocket_registry.prepare_reconnect();
        for (_, gate) in self.tab_gates.drain() {
            gate.retire();
        }
        // Devices of tabs the fresh inventory no longer lists are gone with their tabs; every
        // live device passed the gate and is restored after its replay.
        let gone_devices: Vec<String> = self
            .tab_devices
            .keys()
            .filter(|target_id| !inventory.contains(*target_id))
            .cloned()
            .collect();
        for target_id in &gone_devices {
            self.forget_tab_device(target_id);
        }
        let mut replayed_devices = std::mem::take(&mut self.tab_devices);
        self.fetch_policies.clear();
        self.browser = connection;
        let epoch = self.ownership.connection.publish(self.browser.clone());
        if let Some(events) = self.ownership.shell_events() {
            events.reset_epoch(epoch);
        }
        let refs = self.world_manager.refs.clone();
        for target in &self.adopted_tab_target_ids {
            refs.top_level_navigation(target);
        }
        for target in &missing {
            self.remove_tab_metadata(target);
            self.mouse_states.remove(target);
            if self.recording_tab_target_id.as_ref() == Some(target) {
                self.recording_tab_target_id = None;
            }
        }
        self.world_manager = WorldManager::default();
        self.world_manager.refs = refs;
        self.cdp_session = None;
        // Old queued callbacks can only write into retired queues, never the new generation.
        self.buffers.drain_raw_events();
        self.buffers.raw_recorder_events = Arc::new(Mutex::new(Vec::new()));
        self.buffers.raw_console_entries = Arc::new(Mutex::new(Vec::new()));
        self.buffers.raw_network_entries = Arc::new(Mutex::new(Vec::new()));
        self.network_monitor = Arc::new(NetworkMonitorHandle::default());
        self.dialog_manager.prepare_reconnect();
        self.file_chooser_manager = Arc::new(FileChooserManager::default());
        self.is_connected = false;
        self.ownership.set_connected(false);
        let restored = (|| {
            for tab in reconnect_tabs {
                // Session listeners only: no startup cleanup, user-script execution or navigation.
                shell::oopif::install(
                    &self.ownership,
                    &tab,
                    &self.world_manager,
                    self.file_chooser_manager.clone(),
                )?;
                self.world_manager.ensure_utility_world(&tab)?;
                self.observe_project_tab(tab.get_target_id());
                self.dialog_manager.install(&tab)?;
                setup_file_chooser_capture(
                    &tab,
                    self.file_chooser_manager.clone(),
                    &self.ownership,
                )?;
                setup_console_capture(&tab, self.buffers.raw_console_entries.clone())?;
                setup_tab_network_capture(
                    tab.clone(),
                    self.network_monitor.clone(),
                    self.buffers.raw_network_entries.clone(),
                    self.websocket_registry.clone(),
                    self.har_recorder.clone(),
                    Some(Arc::downgrade(&self.ownership)),
                )?;
                if self.websocket_registry.route_count() > 0 {
                    install_websocket_router(&tab, self.websocket_registry.clone())?;
                }
                shell::install_tab(self, &tab)?;
                self.apply_fetch_policy(&tab)?;
                self.replay_launch_emulation(&tab)?;
                if let Some(device) = replayed_devices.remove(tab.get_target_id()) {
                    self.tab_devices
                        .insert(tab.get_target_id().to_string(), device);
                }
            }
            if verified
                && !matches!((&baseline, &tab), (Some(before), Some(tab)) if document_identity(tab).is_ok_and(|after| after == *before))
            {
                return Err("Document changed during reconnect bootstrap".to_string());
            }
            Ok::<(), String>(())
        })();
        if let Err(error) = restored {
            self.browser.disconnect_transport();
            self.document_checkpoint = None;
            self.context_state_dirty = true;
            self.fence_after_relaunch(
                "Reconnect bootstrap failed; live process retained, state unverified",
            );
            return Err(error);
        }
        if !verified {
            self.document_checkpoint = None;
            self.fence_after_relaunch("Same-process reconnect could not verify the original target/document; process retained, no actions replayed");
        }
        if !self.ownership.is_current_generation() || Instant::now() >= deadline {
            self.browser.disconnect_transport();
            self.document_checkpoint = None;
            self.context_state_dirty = true;
            self.fence_after_relaunch(
                "Reconnect expired during bootstrap; live process retained, state unverified",
            );
            return Err(
                "Reconnect refused: runtime retired or deadline elapsed during listener bootstrap"
                    .into(),
            );
        }
        self.is_connected = true;
        self.ownership.set_connected(true);
        if let Some(visibility) = self.ownership.visibility.get() {
            visibility.reconnect(epoch);
        }
        Ok(ReconnectOutcome {
            runtime_id: self.runtime_id.clone(),
            connection_epoch: self.ownership.connection_epoch(),
            same_state_verified: verified,
        })
    }
}

impl BrowserRuntime {
    /// Arms every live tab with the page-world WebSocket mock. Called only after an explicit
    /// WebSocket route is added; default browsing never reaches this.
    pub fn arm_websocket_routes_on_all_tabs(&self) -> Result<(), String> {
        for tab in self.tabs_snapshot() {
            install_websocket_router(&tab, self.websocket_registry.clone())?;
        }
        Ok(())
    }
}

impl std::ops::Deref for BrowserRuntime {
    type Target = BrowserBuffers;
    fn deref(&self) -> &BrowserBuffers {
        &self.buffers
    }
}

impl std::ops::DerefMut for BrowserRuntime {
    fn deref_mut(&mut self) -> &mut BrowserBuffers {
        &mut self.buffers
    }
}

pub fn chrome_launch_options<'a>(
    options: &'a BrowserLaunchOptions,
    profile_dir: &std::path::Path,
    args: &'a [std::ffi::OsString],
    ignored_default_args: &'a [std::ffi::OsString],
) -> headless_chrome::LaunchOptions<'a> {
    headless_chrome::LaunchOptions {
        headless: options.headless,
        sandbox: options.chromium_sandbox,
        enable_gpu: options.gpu.enables_gpu(),
        ignore_certificate_errors: options.ignore_https_errors,
        window_size: options.window_size(),
        idle_browser_timeout: options.transport_read_timeout(),
        user_data_dir: Some(profile_dir.to_path_buf()),
        path: options.chrome_path.clone(),
        proxy_server: options.proxy.as_ref().map(|proxy| proxy.server.as_str()),
        args: args.iter().map(std::ffi::OsString::as_os_str).collect(),
        ignore_default_args: ignored_default_args
            .iter()
            .map(std::ffi::OsString::as_os_str)
            .collect(),
        ..Default::default()
    }
}

#[cfg(windows)]
fn windows_runtime_artifacts(
) -> Result<Arc<std::sync::OnceLock<Result<Arc<artifact_store::ArtifactStore>, String>>>, String> {
    let store = Arc::new(
        artifact_store::ArtifactStore::new(&std::env::temp_dir())
            .map_err(|error| format!("Failed to initialize Windows runtime artifacts: {error}"))?,
    );
    Ok(Arc::new(std::sync::OnceLock::from(Ok(store))))
}

impl BrowserRuntime {
    pub fn maintain_artifacts(&self) -> Result<(), String> {
        match self.artifact_store.get() {
            Some(Ok(store)) => store.maintenance(),
            Some(Err(error)) => Err(error.clone()),
            None => Ok(()),
        }
    }

    pub fn get_store(&self) -> Result<Arc<artifact_store::ArtifactStore>, String> {
        self.artifact_store
            .get_or_init(|| artifact_store::ArtifactStore::new(&self.artifacts_dir).map(Arc::new))
            .clone()
    }

    pub fn start_project_shell(
        &mut self,
        shutdown: Arc<std::sync::atomic::AtomicBool>,
        adoption: Arc<tokio::sync::Notify>,
    ) -> Result<(), String> {
        if self.shell_services.is_some() {
            return Ok(());
        }
        self.ownership.shell_events.get_or_init(|| {
            Arc::new(shell::events::ShellEvents::new(
                self.ownership.runtime_id(),
                self.ownership.connection_epoch(),
            ))
        });
        let adoption = self
            .ownership
            .shell_adoption_wake
            .get_or_init(|| adoption)
            .clone();
        self.shell_services = Some(shell::Services::start(
            &self.ownership,
            self.download_monitor.clone(),
            shutdown,
            adoption,
        )?);
        Ok(())
    }

    pub fn store_shell_history(&mut self, history: tokio::task::JoinHandle<()>) {
        if let Some(previous) = self.shell_history.replace(history) {
            previous.abort();
        }
    }

    pub fn store_shell_adoption(&mut self, adoption: tokio::task::JoinHandle<()>) {
        if let Some(previous) = self.shell_adoption.replace(adoption) {
            previous.abort();
        }
    }

    pub fn enable_project_visibility(
        &mut self,
        shutdown: Arc<std::sync::atomic::AtomicBool>,
        wake_scheduler: fn(),
    ) {
        if self.launch_options.headless && self.ownership.owns_browser_process() {
            let epoch = self.ownership.connection_epoch();
            let visibility = self.ownership.visibility.get_or_init(|| {
                Arc::new(visibility::Visibility::new(epoch, shutdown, wake_scheduler))
            });
            if !self.ownership.is_current_generation() {
                visibility.stop();
            }
        }
    }

    pub fn launch(profile_dir: PathBuf, options: BrowserLaunchOptions) -> Result<Self, String> {
        #[cfg(windows)]
        let artifact_store = windows_runtime_artifacts()?;
        std::fs::create_dir_all(&profile_dir)
            .map_err(|e| format!("Failed to create profile dir {:?}: {}", profile_dir, e))?;

        let idle_timeout = options.idle_timeout_or_default();
        let args = options.chrome_args();
        let ignored_default_args = options.ignored_default_args();
        let mask_passwords = options.mask_passwords;

        let launch_options =
            chrome_launch_options(&options, &profile_dir, &args, &ignored_default_args);

        let browser = Browser::new(launch_options).map_err(|e| e.to_string())?;
        changes::watch_targets(&browser);
        let runtime_id = Uuid::new_v4().to_string();
        let ownership = RuntimeOwnership::new(
            &runtime_id,
            browser.clone(),
            profile_dir.clone(),
            options.clone(),
        );
        let downloads_dir = options
            .downloads_dir
            .clone()
            .unwrap_or_else(|| profile_dir.join("downloads").join(&runtime_id));
        let artifacts_dir = profile_dir.join("artifacts").join(&runtime_id);
        let download_monitor = Arc::new(DownloadMonitor::connect(
            &browser.get_ws_url(),
            downloads_dir.clone(),
        )?);
        options.log_gpu_info(&browser, &runtime_id);

        info!(
            "BrowserRuntime {} launched {} (gpu {}) with profile {:?}",
            runtime_id,
            options.mode_label(),
            options.gpu.label(),
            profile_dir
        );

        Ok(Self {
            runtime_id,
            dialog_manager: ownership.dialogs.clone(),
            ownership,
            shell_services: None,
            shell_adoption: None,
            shell_history: None,
            recovery_fence: None,
            session_acknowledged: true,
            losses: 0,
            context_state_dirty: false,
            document_checkpoint: None,
            browser,
            world_manager: WorldManager::default(),
            file_chooser_manager: Arc::new(FileChooserManager::default()),
            download_monitor,
            cdp_session: None,
            active_tab_target_id: None,
            request_tab: None,
            closed_tab_target_ids: BTreeSet::new(),
            recording_tab_target_id: None,
            adopted_tab_target_ids: Vec::new(),
            tab_openers: HashMap::new(),
            tab_opened_by_step: HashMap::new(),
            tab_meta: HashMap::new(),
            pane: PaneSizes::default(),
            tab_gates: HashMap::new(),
            tab_devices: HashMap::new(),
            legacy_tab_viewports: HashMap::new(),
            profile_dir,
            downloads_dir,
            artifacts_dir,
            #[cfg(windows)]
            artifact_store,
            #[cfg(not(windows))]
            artifact_store: Arc::new(std::sync::OnceLock::new()),
            allowed_roots: Vec::new(),
            launch_options: options,
            buffers: BrowserBuffers::new(mask_passwords),
            network_monitor: Arc::new(NetworkMonitorHandle::default()),
            route_registry: Arc::new(RouteRegistry::default()),
            route_interception_enabled: false,
            fetch_policies: HashMap::new(),
            websocket_registry: Arc::new(WebSocketRegistry::default()),
            har_recorder: Arc::new(har::HarRecorder::default()),
            coverage_manager: coverage::CoverageManager::default(),
            screencast_manager: screencast::ScreencastManager::default(),
            webauthn_manager: webauthn::WebAuthnManager::default(),
            context_state: ContextState::default(),
            launch_emulation: None,
            cpu_throttled_tabs: BTreeSet::new(),
            clock: ClockManager::default(),
            init_scripts: InitScriptManager::default(),
            mouse_states: HashMap::new(),
            idle_timeout,
            is_connected: true,
            last_activity: Instant::now(),
            frame_emitter_active: false,
            locator_handlers: Arc::new(std::sync::Mutex::new(LocatorHandlerRegistry::default())),
        })
    }

    pub fn connect(ws_url: String, options: BrowserLaunchOptions) -> Result<Self, String> {
        #[cfg(windows)]
        let artifact_store = windows_runtime_artifacts()?;
        let idle_timeout = options.idle_timeout_or_default();
        let mask_passwords = options.mask_passwords;
        let browser =
            Browser::connect_with_timeout(ws_url.clone(), options.transport_read_timeout())
                .map_err(|e| format!("Failed to connect to browser at {}: {}", ws_url, e))?;
        changes::watch_targets(&browser);
        let runtime_id = Uuid::new_v4().to_string();
        let ownership = RuntimeOwnership::new(
            &runtime_id,
            browser.clone(),
            PathBuf::new(),
            options.clone(),
        );
        let downloads_dir = options.downloads_dir.clone().unwrap_or_else(|| {
            std::env::temp_dir()
                .join("refact-browser-downloads")
                .join(&runtime_id)
        });
        let artifacts_dir = std::env::temp_dir()
            .join("refact-browser-artifacts")
            .join(&runtime_id);
        let download_monitor = Arc::new(DownloadMonitor::connect(&ws_url, downloads_dir.clone())?);

        info!(
            "BrowserRuntime {} connected via WebSocket to {}",
            runtime_id, ws_url
        );

        Ok(Self {
            runtime_id,
            dialog_manager: ownership.dialogs.clone(),
            ownership,
            shell_services: None,
            shell_adoption: None,
            shell_history: None,
            recovery_fence: None,
            session_acknowledged: true,
            losses: 0,
            context_state_dirty: false,
            document_checkpoint: None,
            browser,
            world_manager: WorldManager::default(),
            file_chooser_manager: Arc::new(FileChooserManager::default()),
            download_monitor,
            cdp_session: None,
            active_tab_target_id: None,
            request_tab: None,
            closed_tab_target_ids: BTreeSet::new(),
            recording_tab_target_id: None,
            adopted_tab_target_ids: Vec::new(),
            tab_openers: HashMap::new(),
            tab_opened_by_step: HashMap::new(),
            tab_meta: HashMap::new(),
            pane: PaneSizes::default(),
            tab_gates: HashMap::new(),
            tab_devices: HashMap::new(),
            legacy_tab_viewports: HashMap::new(),
            profile_dir: PathBuf::new(),
            downloads_dir,
            artifacts_dir,
            #[cfg(windows)]
            artifact_store,
            #[cfg(not(windows))]
            artifact_store: Arc::new(std::sync::OnceLock::new()),
            allowed_roots: Vec::new(),
            launch_options: options,
            buffers: BrowserBuffers::new(mask_passwords),
            network_monitor: Arc::new(NetworkMonitorHandle::default()),
            route_registry: Arc::new(RouteRegistry::default()),
            route_interception_enabled: false,
            fetch_policies: HashMap::new(),
            websocket_registry: Arc::new(WebSocketRegistry::default()),
            har_recorder: Arc::new(har::HarRecorder::default()),
            coverage_manager: coverage::CoverageManager::default(),
            screencast_manager: screencast::ScreencastManager::default(),
            webauthn_manager: webauthn::WebAuthnManager::default(),
            context_state: ContextState::default(),
            launch_emulation: None,
            cpu_throttled_tabs: BTreeSet::new(),
            clock: ClockManager::default(),
            init_scripts: InitScriptManager::default(),
            mouse_states: HashMap::new(),
            idle_timeout,
            is_connected: true,
            last_activity: Instant::now(),
            frame_emitter_active: false,
            locator_handlers: Arc::new(std::sync::Mutex::new(LocatorHandlerRegistry::default())),
        })
    }

    pub fn mask_passwords(&self) -> bool {
        self.buffers.mask_passwords
    }

    /// The raw session, used only through [`cdp::CdpSession::send_before`].
    fn cdp_session(&mut self) -> Result<Arc<cdp::CdpSession>, String> {
        if let Some(session) = &self.cdp_session {
            return Ok(session.clone());
        }
        let session = Arc::new(cdp::CdpSession::connect(&self.browser.get_ws_url())?);
        self.cdp_session = Some(session.clone());
        Ok(session)
    }

    pub fn headless(&self) -> bool {
        self.launch_options.headless
    }

    pub fn set_allowed_roots(&mut self, roots: Vec<PathBuf>) {
        self.allowed_roots = roots;
    }

    pub fn owns_browser_process(&self) -> bool {
        !self.profile_dir.as_os_str().is_empty()
    }

    fn containment_roots(&self) -> Vec<PathBuf> {
        let mut roots = self.allowed_roots.clone();
        if self.owns_browser_process() {
            roots.push(self.profile_dir.join("artifacts"));
            roots.push(self.profile_dir.join("downloads"));
        }
        roots.push(self.downloads_dir.clone());
        #[cfg(windows)]
        if let Some(Ok(store)) = self.artifact_store.get() {
            roots.push(store.managed_directory().to_path_buf());
        }
        roots
    }

    pub fn contained_path(&self, path: &str, label: &str) -> Result<PathBuf, String> {
        resolve_contained_path(path, label, &self.artifacts_dir, &self.containment_roots())
    }

    pub fn window_bounds(&self) -> Option<&WindowBounds> {
        self.launch_options.window_bounds.as_ref()
    }

    pub fn set_window_bounds(&mut self, bounds: WindowBounds) {
        self.launch_options.window_bounds = Some(bounds);
    }

    fn tabs_snapshot(&self) -> Vec<Arc<headless_chrome::Tab>> {
        self.browser
            .get_tabs()
            .lock()
            .map(|tabs| tabs.iter().cloned().collect::<Vec<_>>())
            .unwrap_or_default()
    }

    fn route_interception_required(&self) -> bool {
        !self.route_registry.is_empty() || self.context_state.http_credentials.is_some()
    }

    pub fn route_interception_enabled(&self) -> bool {
        self.route_interception_enabled
    }

    pub fn route_interception_stale(&self) -> bool {
        self.route_interception_required() != self.route_interception_enabled
    }

    pub fn reconcile_route_interception(&mut self) -> Result<(), String> {
        self.reconcile_route_interception_on(&self.tabs_snapshot())
    }

    fn reconcile_route_interception_on(
        &mut self,
        tabs: &[Arc<headless_chrome::Tab>],
    ) -> Result<(), String> {
        let mut errors = Vec::new();
        for tab in tabs {
            if let Err(error) = self.apply_fetch_policy(tab) {
                errors.push(error);
            }
        }
        if !errors.is_empty() {
            return Err(errors.join("; "));
        }
        self.route_interception_enabled = self.route_interception_required();
        Ok(())
    }

    fn apply_fetch_policy(&mut self, tab: &headless_chrome::Tab) -> Result<(), String> {
        let id = tab.get_target_id();
        let policy = routing::FetchPolicy::compose(
            !self.route_registry.is_empty(),
            self.context_state.http_credentials.is_some(),
            self.ownership.shell_events().is_some()
                && shell::auth::wants_document_pattern(&self.ownership, id),
        );
        if self.fetch_policies.get(id).copied().unwrap_or_default() != policy {
            policy.apply(tab, &self.route_registry)?;
            if policy == routing::FetchPolicy::Disabled {
                self.fetch_policies.remove(id);
            } else {
                self.fetch_policies.insert(id.to_owned(), policy);
            }
        }
        Ok(())
    }

    pub fn add_route(
        &mut self,
        pattern: refact_integrations::browser_models::UrlPattern,
        handler: refact_integrations::browser_models::RouteHandler,
        times: Option<u32>,
    ) -> Result<(), String> {
        let handler = routing::normalize_route_handler(
            handler,
            &self.artifacts_dir,
            &self.containment_roots(),
        )?;
        self.route_registry.add(pattern.clone(), handler, times)?;
        if let Err(error) = self.reconcile_route_interception() {
            self.route_registry.remove(Some(&pattern));
            let _ = self.reconcile_route_interception();
            return Err(error);
        }
        Ok(())
    }

    pub fn remove_routes(
        &mut self,
        pattern: Option<&refact_integrations::browser_models::UrlPattern>,
    ) -> Result<usize, String> {
        self.remove_routes_on(pattern, &self.tabs_snapshot())
    }

    pub fn remove_routes_on(
        &mut self,
        pattern: Option<&refact_integrations::browser_models::UrlPattern>,
        tabs: &[Arc<headless_chrome::Tab>],
    ) -> Result<usize, String> {
        let previous_routes = self.route_registry.snapshot();
        let removed = self.route_registry.remove(pattern);
        if let Err(error) = self.reconcile_route_interception_on(tabs) {
            self.route_registry.restore(previous_routes)?;
            let _ = self.reconcile_route_interception_on(tabs);
            return Err(error);
        }
        Ok(removed)
    }

    pub fn set_har_replay(&mut self, replay: har::HarReplay) -> Result<(), String> {
        self.route_registry.set_har_replay(replay);
        if let Err(error) = self.reconcile_route_interception() {
            self.route_registry.clear_har_replay();
            let _ = self.reconcile_route_interception();
            return Err(error);
        }
        Ok(())
    }

    pub fn set_http_credentials(
        &mut self,
        username: String,
        password: String,
    ) -> Result<(), String> {
        let mut candidate = self.context_state.clone();
        candidate.http_credentials = Some((username, password));
        let tabs = self
            .browser
            .get_tabs()
            .lock()
            .map_err(|error| format!("Failed to list tabs: {error}"))?
            .clone();
        for tab in tabs {
            if let Err(error) = candidate.apply_to_tab(&tab) {
                self.context_state_dirty = true;
                return Err(error);
            }
        }
        // Interception needs the prospective credentials. Failure retains known-good config,
        // but cannot undo live authentication already applied to earlier tabs.
        let previous = std::mem::replace(&mut self.context_state, candidate);
        if let Err(error) = self.reconcile_route_interception() {
            self.context_state = previous;
            self.context_state_dirty = true;
            return Err(error);
        }
        Ok(())
    }

    pub fn attached_chat_id(&self) -> Option<String> {
        self.ownership.attached_chat_id()
    }

    pub fn reattach(&mut self, chat_id: &str) {
        info!(
            "BrowserRuntime {} reattached from {:?} to {}",
            self.runtime_id,
            self.attached_chat_id(),
            chat_id
        );
        self.ownership.set_attached(Some(chat_id.to_string()));
        self.last_activity = Instant::now();
    }

    pub fn detach(&mut self) {
        info!(
            "BrowserRuntime {} detached from {:?}",
            self.runtime_id,
            self.attached_chat_id()
        );
        self.ownership.set_attached(None);
    }

    pub fn check_connection(&mut self) -> bool {
        let _deadline = headless_chrome::browser::transport::CommandDeadlineGuard::new(
            Instant::now() + Duration::from_secs(5),
        );
        let connected = match self.browser.get_version() {
            Ok(_) => true,
            Err(error) => {
                if self.is_connected {
                    warn!(
                        "BrowserRuntime {} detected browser disconnect: {}",
                        self.runtime_id, error
                    );
                }
                false
            }
        };
        self.is_connected = connected;
        self.ownership.set_connected(connected);
        connected
    }

    /// Marks the runtime as relaunched without its previous documents: page-dependent steps
    /// are refused until a navigate/open_tab/set_content step succeeds.
    pub fn fence_after_relaunch(&mut self, reason: impl Into<String>) {
        self.recovery_fence = Some(reason.into());
        self.session_acknowledged = false;
        self.losses += 1;
    }

    pub fn acknowledge_session_generation(&mut self, generation: &str) -> Result<(), String> {
        if generation != self.runtime_id {
            return Err(format!(
                "Stale browser acknowledgement; current session_generation is {}. Submit a new request acknowledging this exact generation. Old tabs and refs are lost.",
                self.runtime_id
            ));
        }
        self.session_acknowledged = true;
        Ok(())
    }

    pub fn lift_recovery_fence(&mut self) {
        self.recovery_fence = None;
        if let Some(wake) = self.ownership.shell_adoption_wake() {
            wake.notify_one();
        }
    }

    pub fn is_idle_expired(&self) -> bool {
        self.last_activity.elapsed() > self.idle_timeout
    }

    pub fn touch(&mut self) {
        self.last_activity = Instant::now();
    }

    pub fn set_active_tab_target_id(&mut self, target_id: impl Into<String>) {
        let target_id = Some(target_id.into());
        if self.active_tab_target_id != target_id {
            self.active_tab_target_id = target_id;
            changes::notify(changes::BrowserChange::Tabs);
        }
    }

    pub fn active_tab_target_id(&self) -> Option<&str> {
        self.active_tab_target_id.as_deref()
    }

    /// While set, `get_active_tab` resolves only to this request-local tab (nothing once it
    /// is closed) instead of the runtime-wide active tab. Holders clear it before releasing
    /// the runtime lock.
    pub fn set_request_tab(&mut self, tab: Option<Option<String>>) {
        self.request_tab = tab;
    }

    /// Every browser tab except those closed through this runtime, in browser order.
    pub fn open_tabs(&self) -> Vec<Arc<headless_chrome::Tab>> {
        self.browser
            .get_tabs()
            .lock()
            .map(|tabs| {
                tabs.iter()
                    .filter(|tab| !self.closed_tab_target_ids.contains(tab.get_target_id()))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// An open tab by target id; a tab closed through this runtime is never returned, even
    /// while the browser still lists it.
    pub fn find_tab(&self, target_id: &str) -> Option<Arc<headless_chrome::Tab>> {
        if self.closed_tab_target_ids.contains(target_id) {
            return None;
        }
        self.browser
            .get_tabs()
            .lock()
            .ok()?
            .iter()
            .find(|tab| tab.get_target_id() == target_id)
            .cloned()
    }

    /// Adopted tabs that are still open, in adoption order; no CDP command is sent.
    pub fn live_tabs(&self) -> Vec<Arc<headless_chrome::Tab>> {
        self.browser
            .get_tabs()
            .lock()
            .map(|tabs| {
                self.adopted_tab_target_ids
                    .iter()
                    .filter_map(|target_id| {
                        tabs.iter()
                            .find(|tab| tab.get_target_id() == target_id)
                            .cloned()
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn tab_info(
        &self,
        tab: &headless_chrome::Tab,
        title: String,
    ) -> refact_integrations::browser_models::TabInfo {
        let target_id = tab.get_target_id().to_string();
        refact_integrations::browser_models::TabInfo {
            id: target_id.clone(),
            target_id: target_id.clone(),
            url: tab.get_url(),
            title,
            active: self.active_tab_target_id() == Some(target_id.as_str()),
            opener: self.tab_openers.get(&target_id).cloned(),
            opened_by_step: self.tab_opened_by_step.get(&target_id).copied(),
            name: self
                .tab_meta
                .get(&target_id)
                .and_then(|meta| meta.name.clone()),
        }
    }

    pub fn list_tab_infos(&self) -> Vec<refact_integrations::browser_models::TabInfo> {
        self.live_tabs()
            .iter()
            .map(|tab| self.tab_info(tab, tab.get_title().unwrap_or_default()))
            .collect()
    }

    fn browser_tab_ids(&self) -> BTreeSet<String> {
        self.browser
            .get_tabs()
            .lock()
            .map(|tabs| {
                tabs.iter()
                    .map(|tab| tab.get_target_id().to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn known_tab_ids(&self) -> BTreeSet<String> {
        let mut ids = self.browser_tab_ids();
        ids.retain(|id| !self.closed_tab_target_ids.contains(id));
        ids
    }

    pub fn remove_tab_metadata(&mut self, target_id: &str) {
        if let Some(events) = self.ownership.shell_events() {
            events.forget_adopted(target_id);
        }
        self.fetch_policies.remove(target_id);
        self.network_monitor.tab_closed(target_id);
        self.buffers.retire_target_report_cursors(target_id);
        if let Some(visibility) = self.ownership.visibility.get() {
            visibility.close(target_id);
        }
        screencast::retire_project_screencast(target_id);
        changes::notify(changes::BrowserChange::Tabs);
        self.adopted_tab_target_ids
            .retain(|adopted| adopted != target_id);
        self.tab_openers.remove(target_id);
        self.tab_opened_by_step.remove(target_id);
        self.tab_meta.remove(target_id);
        self.pane.forget_tab(target_id);
        if let Some(gate) = self.tab_gates.remove(target_id) {
            gate.retire();
        }
        self.tab_devices.remove(target_id);
        self.legacy_tab_viewports.remove(target_id);
        self.cpu_throttled_tabs.remove(target_id);
        self.clock.remove_tab(target_id);
    }

    /// The dispatch gate of one tab of this runtime generation.
    pub fn tab_gate(&mut self, target_id: &str) -> Arc<tab_gate::TabGate> {
        self.tab_gates
            .entry(target_id.to_string())
            .or_insert_with(|| {
                let gate = Arc::new(tab_gate::TabGate::default());
                if self.ownership.shell_events().is_some() {
                    let owner = Arc::downgrade(&self.ownership);
                    let epoch = self.ownership.connection_epoch();
                    let tab_id = target_id.to_owned();
                    gate.set_tool_zoom_hook(Arc::new(move || {
                        let Some(owner) = owner.upgrade() else { return };
                        let Some(events) = owner.shell_events() else {
                            return;
                        };
                        if events.tab(&tab_id).is_some_and(|tab| tab.zoom != 1.0) {
                            events.publish_in_epoch(
                                epoch,
                                shell::events::ShellEvent::TabUpdated {
                                    tab_id: tab_id.clone(),
                                    patch: shell::events::TabPatch {
                                        zoom: Some(1.0),
                                        ..Default::default()
                                    },
                                },
                            );
                        }
                    }));
                }
                gate
            })
            .clone()
    }

    fn observe_project_tab(&mut self, target_id: &str) -> Arc<tab_gate::TabGate> {
        let gate = self.tab_gate(target_id);
        self.world_manager
            .observe_project_page(target_id, gate.navigation_observer());
        gate
    }

    /// The gates of every open tab, in target id order.
    pub fn open_tab_gates(&mut self) -> Vec<(String, Arc<tab_gate::TabGate>)> {
        self.known_tab_ids()
            .into_iter()
            .map(|id| {
                let gate = self.tab_gate(&id);
                (id, gate)
            })
            .collect()
    }

    pub fn select_tab_after_close(&mut self, closed_target_id: &str) -> Option<String> {
        if let Some(events) = self.ownership.shell_events() {
            events.mark_closing(closed_target_id);
        }
        let fallback = tab_fallback_after_close(&mut self.adopted_tab_target_ids, closed_target_id);
        self.ownership
            .closed_tabs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(closed_target_id.to_string());
        self.remove_tab_metadata(closed_target_id);
        self.closed_tab_target_ids
            .insert(closed_target_id.to_string());
        if self.active_tab_target_id.as_deref() == Some(closed_target_id) {
            self.active_tab_target_id = fallback.clone();
        }
        if self.recording_tab_target_id.as_deref() == Some(closed_target_id) {
            self.recording_tab_target_id = fallback.clone();
        }
        fallback
    }

    pub fn reconcile_tabs(&mut self) {
        let before = (
            self.adopted_tab_target_ids.clone(),
            self.active_tab_target_id.clone(),
            self.tab_meta.len(),
        );
        self.reconcile_tab_state();
        if before
            != (
                self.adopted_tab_target_ids.clone(),
                self.active_tab_target_id.clone(),
                self.tab_meta.len(),
            )
        {
            changes::notify(changes::BrowserChange::Tabs);
        }
    }

    fn reconcile_tab_state(&mut self) {
        let listed = self.browser_tab_ids();
        self.closed_tab_target_ids.retain(|id| listed.contains(id));
        self.ownership
            .closed_tabs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|id| listed.contains(id));
        let present = self.known_tab_ids();
        self.network_monitor.retain_tabs(&present);
        self.buffers
            .report_console_cursors
            .retain(|id, _| present.contains(id));
        self.buffers
            .report_network_cursors
            .retain(|id, _| present.contains(id));
        self.adopted_tab_target_ids
            .retain(|target_id| present.contains(target_id));
        self.tab_openers
            .retain(|target_id, _| present.contains(target_id));
        self.tab_opened_by_step
            .retain(|target_id, _| present.contains(target_id));
        self.tab_meta
            .retain(|target_id, _| present.contains(target_id));
        self.pane.retain_tabs(&present);
        self.tab_gates.retain(|target_id, gate| {
            let live = present.contains(target_id);
            if !live {
                gate.retire();
            }
            live
        });
        self.tab_devices.retain(|id, _| present.contains(id));
        self.legacy_tab_viewports
            .retain(|id, _| present.contains(id));
        self.cpu_throttled_tabs.retain(|id| present.contains(id));
        self.clock.retain_tabs(&present);
        if self
            .active_tab_target_id
            .as_ref()
            .is_some_and(|target_id| !present.contains(target_id))
        {
            self.active_tab_target_id = self.adopted_tab_target_ids.first().cloned();
        }
        if self
            .recording_tab_target_id
            .as_ref()
            .is_some_and(|target_id| !present.contains(target_id))
        {
            self.recording_tab_target_id = self.adopted_tab_target_ids.first().cloned();
        }
    }

    /// Headless tabs sharing a window are hidden and throttled whenever another tab is in
    /// front, so each tab opened here gets its own window and stays visible.
    pub fn open_tab(&self) -> Result<Arc<headless_chrome::Tab>, String> {
        self.open_tab_with_background(false)
    }

    pub fn open_tab_with_background(
        &self,
        background: bool,
    ) -> Result<Arc<headless_chrome::Tab>, String> {
        self.browser
            .new_tab_with_options(headless_chrome::protocol::cdp::Target::CreateTarget {
                url: "about:blank".to_string(),
                left: None,
                top: None,
                width: None,
                height: None,
                window_state: None,
                browser_context_id: None,
                enable_begin_frame_control: None,
                new_window: self.headless().then_some(true),
                background: (background && !self.headless()).then_some(true),
                for_tab: None,
                hidden: None,
            })
            .map_err(|error| error.to_string())
    }

    pub fn get_tool_active_tab(&self) -> Option<Arc<headless_chrome::Tab>> {
        if self.recovery_fence.is_some() {
            return None;
        }
        self.get_active_tab()
    }

    pub fn get_active_tab(&self) -> Option<Arc<headless_chrome::Tab>> {
        if let Some(request_tab) = &self.request_tab {
            return self.find_tab(request_tab.as_deref()?);
        }
        let tabs_guard = self.open_tabs();
        if tabs_guard.is_empty() {
            return None;
        }
        if let Some(target_id) = &self.active_tab_target_id {
            if let Some(tab) = tabs_guard
                .iter()
                .find(|tab| tab.get_target_id() == target_id)
            {
                return Some(tab.clone());
            }
        }
        if self.recovery_fence.is_some() {
            return None;
        }
        if let Some(target_id) = &self.recording_tab_target_id {
            if let Some(tab) = tabs_guard
                .iter()
                .find(|tab| tab.get_target_id() == target_id)
            {
                return Some(tab.clone());
            }
        }
        tabs_guard.first().cloned()
    }
}

pub const TRANSPORT_DEAD_MARKERS: [&str; 5] = [
    "underlying connection is closed",
    "connectionclosed",
    "connection closed",
    "cdp session closed",
    "cdp command deadline exceeded",
];

pub fn is_transport_dead_error(error: &str) -> bool {
    transport_dead_marker(error).is_some()
}

/// Which dead-transport marker an error carries, so a relaunch can name the failure variant.
pub fn transport_dead_marker(error: &str) -> Option<&'static str> {
    let error = error.to_ascii_lowercase();
    // Outbound HTTP failures describe the remote peer, not the browser CDP transport.
    if error.starts_with("http request failed:") || error.starts_with("request failed:") {
        return None;
    }
    TRANSPORT_DEAD_MARKERS
        .iter()
        .copied()
        .find(|marker| error.contains(marker))
}

/// Console text longer than the cap keeps its head and says how much was dropped; one huge
/// `console.log` must not be copied into every buffer and report.
pub fn cap_console_text(text: String) -> String {
    if text.len() <= MAX_CONSOLE_TEXT_BYTES {
        return text;
    }
    let mut end = MAX_CONSOLE_TEXT_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}… [console text truncated: {} of {} bytes kept]",
        &text[..end],
        end,
        text.len()
    )
}

/// CDP errors raised when a frame id, its execution context, or a handle inside it belongs to a
/// generation of the document that the page has already replaced.
pub const STALE_FRAME_MARKERS: [&str; 5] = [
    "no frame for given id",
    "cannot find context with specified id",
    "execution context was destroyed",
    "cannot find object with given id",
    "could not find object with given id",
];

pub fn is_stale_frame_error(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    STALE_FRAME_MARKERS
        .iter()
        .any(|marker| error.contains(marker))
}

fn tab_fallback_after_close(adopted: &mut Vec<String>, closed_target_id: &str) -> Option<String> {
    let closed_index = adopted
        .iter()
        .position(|target_id| target_id == closed_target_id)?;
    adopted.remove(closed_index);
    if adopted.is_empty() {
        return None;
    }
    adopted
        .get(closed_index.saturating_sub(1).min(adopted.len() - 1))
        .cloned()
}

fn register_adopted_tab(adopted: &mut Vec<String>, target_id: String) -> bool {
    if adopted.contains(&target_id) {
        return false;
    }
    adopted.push(target_id);
    true
}

fn tab_opener(
    opener_id: Option<String>,
    frame_id: Option<String>,
) -> Option<refact_integrations::browser_models::TabOpener> {
    opener_id.map(|tab_id| refact_integrations::browser_models::TabOpener {
        tab_id,
        frame_id,
    })
}

impl Drop for BrowserRuntime {
    fn drop(&mut self) {
        if let Some(events) = self.ownership.shell_events() {
            events.retire();
        }
        self.ownership.invalidate();
        if let Some(history) = self.shell_history.take() {
            history.abort();
        }
        if let Some(adoption) = self.shell_adoption.take() {
            adoption.abort();
        }
        if let Some(services) = self.shell_services.take() {
            services.stop();
            self.ownership.shell_tabs.join_worker();
            self.ownership.shell_files.stop();
        }
        let tabs = self
            .browser
            .get_tabs()
            .lock()
            .map(|tabs| tabs.iter().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        self.coverage_manager.cleanup(&tabs);
        self.screencast_manager.cleanup(&tabs);
        let _ = self.webauthn_manager.cleanup(&tabs);
        for tab in &tabs {
            if self.fetch_policies.contains_key(tab.get_target_id()) {
                let _ = routing::FetchPolicy::Disabled.apply(tab, &self.route_registry);
            }
        }
        self.route_registry.remove(None);
        if self.launch_options.downloads_dir.is_none() && !self.owns_browser_process() {
            let _ = std::fs::remove_dir_all(&self.downloads_dir);
        }
        if !self.owns_browser_process() {
            let _ = std::fs::remove_dir_all(&self.artifacts_dir);
        }
    }
}

pub fn compute_frame_hash(data: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    hasher.write(data);
    hasher.finish()
}

pub fn hash_distance(a: u64, b: u64) -> u64 {
    (a ^ b).count_ones() as u64
}

type TabEventListener = dyn headless_chrome::browser::tab::EventListener<Event> + Send + Sync;

/// One extra listener on one tab's CDP event stream, detached when dropped. Each observer gets
/// its own tap, so it never shares or advances the runtime's capture buffers and cursors. The
/// callback runs on the tab's event thread while that thread holds the tab's listener list:
/// it must return quickly, never block on a consumer, and never attach or drop a tap itself.
pub struct TabEventTap {
    tab: std::sync::Weak<headless_chrome::Tab>,
    listener: std::sync::Weak<TabEventListener>,
    target_id: String,
}

impl TabEventTap {
    pub fn attach(
        tab: &Arc<headless_chrome::Tab>,
        callback: impl Fn(&Event) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let listener: Arc<TabEventListener> = Arc::new(callback);
        let listener = tab
            .add_event_listener(listener)
            .map_err(|error| format!("Failed to attach a browser event listener: {error}"))?;
        Ok(Self {
            tab: Arc::downgrade(tab),
            listener,
            target_id: tab.get_target_id().to_string(),
        })
    }

    pub fn target_id(&self) -> &str {
        &self.target_id
    }

    /// Whether the tab still holds this listener; false once the tab object is gone.
    pub fn is_attached(&self) -> bool {
        self.listener.strong_count() > 0
    }
}

impl Drop for TabEventTap {
    fn drop(&mut self) {
        if let Some(tab) = self.tab.upgrade() {
            let _ = tab.remove_event_listener(&self.listener);
        }
    }
}

pub fn setup_console_capture(
    tab: &Arc<headless_chrome::Tab>,
    console_buffer: Arc<Mutex<Vec<(String, ConsoleEntry)>>>,
) -> Result<(), String> {
    static INSTALLED: std::sync::LazyLock<Mutex<Vec<std::sync::Weak<headless_chrome::Tab>>>> =
        std::sync::LazyLock::new(|| Mutex::new(Vec::new()));
    let identity = Arc::downgrade(tab);
    if INSTALLED
        .lock()
        .unwrap()
        .iter()
        .any(|tab| tab.ptr_eq(&identity))
    {
        return Ok(());
    }
    tab.enable_log()
        .map_err(|e| format!("Failed to enable log: {}", e))?;
    tab.enable_runtime()
        .map_err(|e| format!("Failed to enable runtime: {}", e))?;

    let target_id = tab.get_target_id().to_string();
    let mut installed = INSTALLED.lock().unwrap();
    installed.retain(|tab| tab.strong_count() > 0);
    if installed.iter().any(|tab| tab.ptr_eq(&identity)) {
        return Ok(());
    }
    tab.add_event_listener(Arc::new(move |event: &Event| match event {
        Event::RuntimeConsoleAPICalled(e) => {
            let text = e
                .params
                .args
                .iter()
                .map(|arg| {
                    arg.value
                        .as_ref()
                        .map(|value| match value {
                            serde_json::Value::String(text) => text.clone(),
                            other => other.to_string(),
                        })
                        .or_else(|| arg.description.clone())
                        .unwrap_or_default()
                })
                .collect::<Vec<_>>()
                .join(" ");
            let entry = ConsoleEntry {
                timestamp: normalize_timestamp_ms(e.params.timestamp),
                level: console_level_label(&format!("{:?}", e.params.Type)),
                text: cap_console_text(text),
            };
            if let Ok(mut buf) = console_buffer.lock() {
                buf.push((target_id.clone(), entry));
                if buf.len() > MAX_BUFFER_SIZE {
                    let excess = buf.len() - MAX_BUFFER_SIZE;
                    buf.drain(..excess);
                }
            }
        }
        Event::LogEntryAdded(e) => {
            let entry = ConsoleEntry {
                timestamp: normalize_timestamp_ms(e.params.entry.timestamp),
                level: console_level_label(&format!("{:?}", e.params.entry.level)),
                text: cap_console_text(e.params.entry.text.clone()),
            };
            if let Ok(mut buf) = console_buffer.lock() {
                buf.push((target_id.clone(), entry));
                if buf.len() > MAX_BUFFER_SIZE {
                    let excess = buf.len() - MAX_BUFFER_SIZE;
                    buf.drain(..excess);
                }
            }
        }
        Event::RuntimeExceptionThrown(e) => {
            let details = &e.params.exception_details;
            let error = details
                .exception
                .as_ref()
                .and_then(|exception| exception.description.clone())
                .unwrap_or_else(|| details.text.clone());
            if let Ok(mut buf) = console_buffer.lock() {
                buf.push((
                    target_id.clone(),
                    ConsoleEntry {
                        timestamp: normalize_timestamp_ms(e.params.timestamp),
                        level: "page_error".to_string(),
                        text: cap_console_text(error),
                    },
                ));
                if buf.len() > MAX_BUFFER_SIZE {
                    let excess = buf.len() - MAX_BUFFER_SIZE;
                    buf.drain(..excess);
                }
            }
        }
        _ => {}
    }))
    .map_err(|e| format!("Failed to add console listener: {}", e))?;
    installed.push(identity);
    Ok(())
}

#[cfg(test)]
pub fn setup_network_capture(
    tab: Arc<headless_chrome::Tab>,
    monitor: Arc<NetworkMonitorHandle>,
    network_buffer: Arc<Mutex<Vec<(String, NetworkEntry)>>>,
    websocket_registry: Arc<WebSocketRegistry>,
    har_recorder: Arc<har::HarRecorder>,
) -> Result<(), String> {
    setup_tab_network_capture(
        tab,
        monitor,
        network_buffer,
        websocket_registry,
        har_recorder,
        None,
    )
}

fn setup_tab_network_capture(
    tab: Arc<headless_chrome::Tab>,
    monitor: Arc<NetworkMonitorHandle>,
    network_buffer: Arc<Mutex<Vec<(String, NetworkEntry)>>>,
    websocket_registry: Arc<WebSocketRegistry>,
    har_recorder: Arc<har::HarRecorder>,
    ownership: Option<std::sync::Weak<RuntimeOwnership>>,
) -> Result<(), String> {
    static INSTALLED: std::sync::LazyLock<Mutex<Vec<std::sync::Weak<headless_chrome::Tab>>>> =
        std::sync::LazyLock::new(|| Mutex::new(Vec::new()));
    let identity = Arc::downgrade(&tab);
    if INSTALLED
        .lock()
        .unwrap()
        .iter()
        .any(|tab| tab.ptr_eq(&identity))
    {
        return Ok(());
    }
    tab.call_method(Network::Enable {
        max_total_buffer_size: Some(NETWORK_MAX_TOTAL_BUFFER_BYTES),
        max_resource_buffer_size: Some(NETWORK_MAX_RESOURCE_BUFFER_BYTES),
        max_post_data_size: None,
        report_direct_socket_traffic: None,
        enable_durable_messages: None,
    })
    .map_err(|error| format!("Failed to enable network events: {error}"))?;

    let frame_tree = tab
        .call_method(Page::GetFrameTree(None))
        .map_err(|error| format!("Failed to read browser frame tree: {error}"))?
        .frame_tree;
    let network_target = tab.get_target_id().to_string();
    let main_frame_id = frame_tree.frame.id.clone();
    let main_loader = &frame_tree.frame.loader_id;
    attach_network_frame_tree(&monitor, &network_target, &frame_tree, None);
    if let Ok(ready_state) = tab.evaluate("document.readyState", false) {
        match ready_state.value.as_ref().and_then(|value| value.as_str()) {
            Some("interactive") => monitor.lifecycle(
                &network_target,
                &main_frame_id,
                main_loader,
                "DOMContentLoaded",
            ),
            Some("complete") => {
                monitor.lifecycle(
                    &network_target,
                    &main_frame_id,
                    main_loader,
                    "DOMContentLoaded",
                );
                monitor.lifecycle(&network_target, &main_frame_id, main_loader, "load");
            }
            _ => {}
        }
    }

    let mut installed = INSTALLED.lock().unwrap();
    installed.retain(|tab| tab.strong_count() > 0);
    if installed.iter().any(|tab| tab.ptr_eq(&identity)) {
        return Ok(());
    }
    let event_tab = identity.clone();
    tab.add_event_listener(Arc::new(move |event: &Event| {
        let request_key = |id: &str| format!("{}\0{}", network_target, id);
        let recordable = || {
            har_recorder.is_active()
                && !ownership
                    .as_ref()
                    .and_then(std::sync::Weak::upgrade)
                    .and_then(|owner| owner.shell_events()?.tab(&network_target))
                    .is_some_and(|tab| tab.agent_access == shell::events::AgentAccess::UserOnly)
        };
        match event {
            Event::NetworkRequestWillBeSent(event) => {
                let params = &event.params;
                monitor.request_started(RequestStarted {
                    request_id: request_key(&params.request_id),
                    loader_id: params.loader_id.clone(),
                    frame_id: params.frame_id.clone(),
                    method: params.request.method.clone(),
                    url: params.request.url.clone(),
                    resource_type: params
                        .Type
                        .as_ref()
                        .map(|resource_type| format!("{resource_type:?}"))
                        .unwrap_or_else(|| "Other".to_string()),
                    headers: cdp_headers(&params.request.headers),
                    timestamp: normalize_timestamp_ms(params.timestamp),
                    redirect_response: params.redirect_response.as_ref().map(|response| {
                        response_received(
                            request_key(&params.request_id),
                            normalize_timestamp_ms(params.timestamp),
                            response,
                        )
                    }),
                });
            }
            Event::NetworkRequestWillBeSentExtraInfo(event) => monitor.request_extra(
                request_key(&event.params.request_id),
                cdp_headers(&event.params.headers),
            ),
            Event::NetworkResponseReceived(event) => monitor.response_received(response_received(
                request_key(&event.params.request_id),
                normalize_timestamp_ms(event.params.timestamp),
                &event.params.response,
            )),
            Event::NetworkResponseReceivedExtraInfo(event) => monitor.response_extra(
                request_key(&event.params.request_id),
                cdp_headers(&event.params.headers),
            ),
            Event::NetworkLoadingFinished(event) => {
                if let Some(entry) = monitor
                    .loading_finished(
                        &request_key(&event.params.request_id),
                        normalize_timestamp_ms(event.params.timestamp),
                        Some(event.params.encoded_data_length.max(0.0) as u64),
                    )
                    .filter(|_| recordable())
                {
                    let request_id = event.params.request_id.clone();
                    let body_tab = event_tab.clone();
                    har_recorder.capture_body(
                        &entry,
                        Box::new(move || {
                            body_tab
                                .upgrade()?
                                .call_method(Network::GetResponseBody {
                                    request_id,
                                })
                                .ok()
                                .map(|response| {
                                    har::normalize_response_body(
                                        response.body,
                                        response.base_64_encoded,
                                        None,
                                    )
                                })
                        }),
                    );
                }
            }
            Event::NetworkLoadingFailed(event) => {
                if let Some(entry) = monitor
                    .loading_failed(
                        &request_key(&event.params.request_id),
                        normalize_timestamp_ms(event.params.timestamp),
                        event.params.error_text.clone(),
                    )
                    .filter(|_| recordable())
                {
                    har_recorder.record(&entry, None);
                }
            }
            Event::NetworkWebSocketCreated(event) => websocket_registry.record_created_on(
                &network_target,
                event.params.request_id.clone(),
                event.params.url.clone(),
            ),
            Event::NetworkWebSocketHandshakeResponseReceived(event) => websocket_registry
                .record_handshake(
                    &network_target,
                    &event.params.request_id,
                    event.params.response.status as u16,
                ),
            Event::NetworkWebSocketFrameSent(event) => websocket_registry.record_frame(
                &network_target,
                &event.params.request_id,
                true,
                event.params.response.payload_data.clone(),
                event.params.response.opcode as u8,
            ),
            Event::NetworkWebSocketFrameReceived(event) => websocket_registry.record_frame(
                &network_target,
                &event.params.request_id,
                false,
                event.params.response.payload_data.clone(),
                event.params.response.opcode as u8,
            ),
            Event::NetworkWebSocketClosed(event) => {
                websocket_registry.record_closed(&network_target, &event.params.request_id)
            }
            Event::NetworkWebSocketFrameError(event) => websocket_registry.record_error(
                &network_target,
                &event.params.request_id,
                event.params.error_message.clone(),
            ),
            Event::PageLifecycleEvent(event) => monitor.lifecycle(
                &network_target,
                &event.params.frame_id,
                &event.params.loader_id,
                &event.params.name,
            ),
            Event::PageFrameAttached(event) => monitor.attach_frame(
                &network_target,
                event.params.frame_id.clone(),
                Some(event.params.parent_frame_id.clone()),
            ),
            Event::PageFrameDetached(event) => {
                monitor.detach_frame(&network_target, &event.params.frame_id)
            }
            Event::PageFrameNavigated(event) => {
                let frame = &event.params.frame;
                monitor.attach_frame(&network_target, frame.id.clone(), frame.parent_id.clone());
                monitor.frame_committed(&network_target, &frame.id, &frame.loader_id);
                if frame.parent_id.is_none() {
                    websocket_registry.top_level_navigation(&network_target);
                }
            }
            _ => {}
        }
        let completed = monitor.drain_completed();
        if !completed.is_empty() {
            if let Ok(mut buffer) = network_buffer.lock() {
                buffer.extend(completed);
                if buffer.len() > MAX_BUFFER_SIZE {
                    let excess = buffer.len() - MAX_BUFFER_SIZE;
                    buffer.drain(..excess);
                }
            }
        }
    }))
    .map_err(|error| format!("Failed to add network listener: {error}"))?;
    installed.push(identity);
    Ok(())
}

fn attach_network_frame_tree(
    monitor: &NetworkMonitorHandle,
    target: &str,
    tree: &Page::FrameTree,
    parent_id: Option<String>,
) {
    let frame_id = tree.frame.id.clone();
    monitor.attach_frame(target, frame_id.clone(), parent_id);
    if let Some(children) = &tree.child_frames {
        for child in children {
            attach_network_frame_tree(monitor, target, child, Some(frame_id.clone()));
        }
    }
}

fn cdp_headers(headers: &Network::Headers) -> BTreeMap<String, String> {
    headers
        .0
        .as_ref()
        .and_then(|value| value.as_object())
        .map(|headers| {
            headers
                .iter()
                .map(|(name, value)| {
                    let value = value
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| value.to_string());
                    (name.clone(), value)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn response_received(
    request_id: String,
    timestamp: f64,
    response: &Network::Response,
) -> ResponseReceived {
    let timing = response.timing.as_ref();
    ResponseReceived {
        request_id,
        status: response.status as u16,
        status_text: response.status_text.clone(),
        headers: cdp_headers(&response.headers),
        timestamp,
        encoded_data_length: Some(response.encoded_data_length.max(0.0) as u64),
        from_service_worker: response.from_service_worker.unwrap_or(false),
        request_start: timing
            .map(|timing| normalize_timestamp_ms(timing.request_time) + timing.send_start.max(0.0)),
        response_start: timing.map(|timing| {
            normalize_timestamp_ms(timing.request_time) + timing.receive_headers_end.max(0.0)
        }),
    }
}

pub fn setup_recording_for_tab(
    runtime: &mut BrowserRuntime,
    tab: Arc<headless_chrome::Tab>,
) -> Result<(), String> {
    runtime.dialog_manager.install(&tab)?;
    let browser_context_id = tab
        .get_browser_context_id()
        .map_err(|error| format!("Failed to read browser context for downloads: {error}"))?;
    runtime
        .download_monitor
        .configure_context(browser_context_id.as_deref())?;
    setup_file_chooser_capture(
        &tab,
        runtime.file_chooser_manager.clone(),
        &runtime.ownership,
    )?;
    shell::oopif::install(
        &runtime.ownership,
        &tab,
        &runtime.world_manager,
        runtime.file_chooser_manager.clone(),
    )?;
    runtime.world_manager.ensure_utility_world(&tab)?;
    let gate = runtime.observe_project_tab(tab.get_target_id());
    setup_console_capture(&tab, runtime.buffers.raw_console_entries.clone())?;
    setup_tab_network_capture(
        tab.clone(),
        runtime.network_monitor.clone(),
        runtime.buffers.raw_network_entries.clone(),
        runtime.websocket_registry.clone(),
        runtime.har_recorder.clone(),
        Some(Arc::downgrade(&runtime.ownership)),
    )?;
    if runtime.websocket_registry.route_count() > 0 {
        install_websocket_router(&tab, runtime.websocket_registry.clone())?;
    }
    let launch = runtime
        .launch_emulation
        .get_or_insert_with(Default::default);
    let viewport = runtime.context_state.viewport.as_ref();
    if viewport.is_none() {
        let own_viewport = runtime.legacy_tab_viewports.get(tab.get_target_id());
        if let Some(launch_viewport) = own_viewport.or(launch.viewport.as_ref()) {
            context_state::apply_viewport(&tab, launch_viewport)?;
        }
    }
    let mut effective = runtime.context_state.clone();
    if effective.user_agent.is_none() {
        effective.user_agent = launch.user_agent.clone().map(|ua| (ua, None));
    }
    if viewport.is_some() {
        gate.set_effective_emulation(tab_gate::EffectiveEmulation::Unknown);
    }
    effective.apply_to_tab(&tab)?;
    if let Some(viewport) = viewport {
        gate.set_effective_emulation(tab_gate::EffectiveEmulation::ToolContext {
            dpr: viewport.device_scale_factor,
        });
    }
    runtime.init_scripts.apply_to_tab(&tab)?;
    shell::install_tab(runtime, &tab)?;
    runtime.apply_fetch_policy(&tab)?;
    let target_id = tab.get_target_id().to_string();
    if register_adopted_tab(&mut runtime.adopted_tab_target_ids, target_id.clone()) {
        changes::notify(changes::BrowserChange::Tabs);
    }
    if let Some(events) = runtime.ownership.shell_events() {
        events.mark_adopted(&target_id);
    }
    if runtime.recording_tab_target_id.is_none() {
        runtime.recording_tab_target_id = Some(target_id.clone());
    }
    if runtime.active_tab_target_id.is_none() {
        runtime.active_tab_target_id = Some(target_id);
    }
    Ok(())
}

pub fn adopt_new_tabs(
    runtime: &mut BrowserRuntime,
    opened_by_step: Option<usize>,
) -> Vec<refact_integrations::browser_models::TabInfo> {
    adopt_tabs(
        runtime,
        opened_by_step,
        |_| true,
        || false,
        |runtime, target_id, success| {
            success
                .then(|| {
                    runtime
                        .list_tab_infos()
                        .into_iter()
                        .find(|info| info.id == target_id)
                })
                .flatten()
        },
    )
}

pub fn adopt_selected_tabs(
    runtime: &mut BrowserRuntime,
    targets: &BTreeSet<String>,
    deadline: Instant,
    shutdown: &std::sync::atomic::AtomicBool,
) -> Vec<(String, bool)> {
    let _budget = headless_chrome::browser::transport::CommandDeadlineGuard::new(deadline);
    let ownership = runtime.ownership.clone();
    adopt_tabs(
        runtime,
        None,
        |id| targets.contains(id),
        || {
            shutdown.load(std::sync::atomic::Ordering::Acquire)
                || !ownership.is_current_generation()
                || Instant::now() >= deadline
        },
        |_, target_id, success| Some((target_id, success)),
    )
}

#[cfg(test)]
#[test]
fn selected_adoption_excludes_unselected_and_already_adopted_targets() {
    let targets = BTreeSet::from(["eligible", "already-adopted"]);
    let selected = |id: &str| targets.contains(id);
    let result = ["eligible", "already-adopted", "cooldown"]
        .into_iter()
        .filter(|id| should_adopt_target(id, &selected, *id == "already-adopted"))
        .collect::<Vec<_>>();
    assert_eq!(result, ["eligible"]);
}

fn should_adopt_target(target_id: &str, selected: &impl Fn(&str) -> bool, excluded: bool) -> bool {
    !excluded && selected(target_id)
}

fn adopt_tabs<T>(
    runtime: &mut BrowserRuntime,
    opened_by_step: Option<usize>,
    selected: impl Fn(&str) -> bool,
    cancelled: impl Fn() -> bool,
    receipt: impl Fn(&BrowserRuntime, String, bool) -> Option<T>,
) -> Vec<T> {
    if cancelled() || runtime.recovery_fence.is_some() {
        return Vec::new();
    }
    runtime.reconcile_tabs();
    let tabs = runtime
        .browser
        .get_tabs()
        .lock()
        .map(|tabs| tabs.iter().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    let mut adopted = Vec::new();
    for tab in tabs {
        let target_id = tab.get_target_id().to_string();
        if cancelled() {
            break;
        }
        if !should_adopt_target(
            &target_id,
            &selected,
            runtime.adopted_tab_target_ids.contains(&target_id)
                || runtime.closed_tab_target_ids.contains(&target_id),
        ) {
            continue;
        }
        let Ok(guard) = runtime
            .tab_gate(&target_id)
            .acquire(tab_gate::GateUse::Tool, Instant::now())
        else {
            continue;
        };
        if let Ok(info) = tab.get_target_info() {
            if let Some(opener) = tab_opener(info.opener_id, info.opener_frame_id) {
                runtime.tab_openers.insert(target_id.clone(), opener);
            }
        }
        if let Some(step_index) = opened_by_step {
            runtime
                .tab_opened_by_step
                .insert(target_id.clone(), step_index);
        }
        let success = !cancelled() && setup_recording_for_tab(runtime, tab).is_ok();
        adopted.extend(receipt(runtime, target_id, success));
        guard.update_view(|view| view.applied_pane = None);
    }
    adopted
}

pub fn wait_for_new_tabs(
    runtime: &mut BrowserRuntime,
    baseline: &BTreeSet<String>,
    opened_by_step: Option<usize>,
    timeout: Duration,
) -> Vec<refact_integrations::browser_models::TabInfo> {
    poll_new_tabs_until(
        timeout,
        || {
            adopt_new_tabs(runtime, opened_by_step);
            let discovered = runtime
                .list_tab_infos()
                .into_iter()
                .filter(|tab| !baseline.contains(&tab.id))
                .map(|tab| tab.id)
                .collect::<Vec<_>>();
            if let Some(step_index) = opened_by_step {
                for target_id in &discovered {
                    runtime
                        .tab_opened_by_step
                        .entry(target_id.clone())
                        .or_insert(step_index);
                }
            }
            runtime
                .list_tab_infos()
                .into_iter()
                .filter(|tab| discovered.contains(&tab.id))
                .collect()
        },
        std::thread::sleep,
    )
}

fn poll_new_tabs_until(
    timeout: Duration,
    mut discover: impl FnMut() -> Vec<refact_integrations::browser_models::TabInfo>,
    mut wait: impl FnMut(Duration),
) -> Vec<refact_integrations::browser_models::TabInfo> {
    let deadline = Instant::now() + timeout;
    loop {
        let tabs = discover();
        if !tabs.is_empty() || Instant::now() >= deadline {
            return tabs;
        }
        wait(Duration::from_millis(25).min(deadline.saturating_duration_since(Instant::now())));
    }
}

fn setup_file_chooser_capture(
    tab: &Arc<headless_chrome::Tab>,
    manager: Arc<FileChooserManager>,
    ownership: &Arc<RuntimeOwnership>,
) -> Result<(), String> {
    static INSTALLED: std::sync::LazyLock<Mutex<Vec<std::sync::Weak<headless_chrome::Tab>>>> =
        std::sync::LazyLock::new(|| Mutex::new(Vec::new()));
    let identity = Arc::downgrade(tab);
    let mut installed = INSTALLED.lock().unwrap();
    installed.retain(|tab| tab.strong_count() > 0);
    if installed.iter().any(|tab| tab.ptr_eq(&identity)) {
        return Ok(());
    }
    let epoch = ownership.connection_epoch();
    let ownership = Arc::downgrade(ownership);
    let tab_id = tab.get_target_id().to_owned();
    tab.add_event_listener(Arc::new(move |event: &Event| {
        if let Event::PageFileChooserOpened(event) = event {
            let claimed = manager.opened(
                &tab_id,
                event.params.backend_node_id,
                matches!(
                    event.params.mode,
                    Page::FileChooserOpenedEventModeOption::SelectMultiple
                ),
            );
            if !claimed {
                if let Some(ownership) = ownership.upgrade().filter(|owner| {
                    owner.is_connection_epoch(epoch) && owner.shell_events().is_some()
                }) {
                    shell::chooser::opened(&ownership, &tab_id, epoch, event);
                }
            }
        }
    }))
    .map_err(|error| format!("Failed to add file chooser listener: {error}"))?;
    installed.push(identity);
    Ok(())
}

pub fn desktop_launch_emulation() -> context_state::LaunchEmulation {
    let desktop = devices::lookup("desktop").expect("built-in desktop device");
    context_state::LaunchEmulation {
        viewport: Some(desktop.viewport.clone()),
        user_agent: Some(desktop.user_agent.clone()),
    }
}

pub fn setup_recording_for_runtime(runtime: &mut BrowserRuntime) -> Result<(), String> {
    if runtime.launch_emulation.is_none() {
        runtime.launch_emulation = Some(if runtime.ownership.render_on_demand() {
            context_state::LaunchEmulation::default()
        } else {
            desktop_launch_emulation()
        });
    }
    let startup_tabs: Vec<Arc<headless_chrome::Tab>> = runtime
        .browser
        .get_tabs()
        .lock()
        .map(|tabs| tabs.iter().cloned().collect())
        .unwrap_or_default();

    let primary_tab = startup_tabs
        .iter()
        .find(|tab| tab.get_url() != "about:blank")
        .cloned()
        .or_else(|| startup_tabs.first().cloned())
        .or_else(|| runtime.open_tab().ok())
        .ok_or_else(|| "Failed to select recording tab".to_string())?;

    let url = primary_tab.get_url();
    if url.starts_with("chrome://") {
        if let Err(e) = primary_tab.navigate_to("about:blank") {
            tracing::debug!(
                "Could not navigate chrome:// tab to about:blank (non-fatal): {}",
                e
            );
        } else {
            let _ = primary_tab.wait_until_navigated();
        }
    }

    setup_recording_for_tab(runtime, primary_tab.clone())?;

    let tabs_now: Vec<Arc<headless_chrome::Tab>> = runtime
        .browser
        .get_tabs()
        .lock()
        .map(|tabs| tabs.iter().cloned().collect())
        .unwrap_or_default();

    for tab in tabs_now {
        if tab.get_target_id() == primary_tab.get_target_id() {
            continue;
        }
        let url = tab.get_url();
        if url.starts_with("chrome://") || url == "about:blank" {
            let id = tab.get_target_id();
            let hub = runtime.ownership.shell_events();
            if let Some(hub) = hub {
                hub.mark_closing(id);
            }
            if !tab.close(false).is_ok_and(|closed| closed) {
                if let Some(hub) = hub {
                    hub.clear_closing(id);
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_publishes_transport_with_its_epoch_and_fences_old_probes() {
        let connection = RuntimeConnection::new("old-transport");
        let (old_epoch, old_transport) = connection.snapshot(None).unwrap();
        assert_eq!(
            connection.snapshot(Some(old_epoch)),
            Some((old_epoch, old_transport))
        );
        let mut health = RuntimeOwnershipState {
            connected: true,
            unresponsive_probes: 2,
            ..Default::default()
        };

        connection.retire();
        assert_eq!(connection.snapshot(None), None);
        assert_eq!(connection.snapshot(Some(old_epoch)), None);
        assert_eq!(connection.apply_probe(old_epoch, &mut health, false), None);
        assert!(health.connected);
        assert_eq!(health.unresponsive_probes, 2);

        let new_epoch = connection.publish("replacement-transport");
        assert_ne!(old_epoch, new_epoch);
        assert_eq!(
            connection.snapshot(None),
            Some((new_epoch, "replacement-transport"))
        );
        assert_eq!(
            connection.snapshot(Some(new_epoch)),
            Some((new_epoch, "replacement-transport"))
        );
        assert_eq!(connection.snapshot(Some(old_epoch)), None);
        assert_eq!(connection.apply_probe(old_epoch, &mut health, false), None);
        assert!(health.connected);
        assert_eq!(health.unresponsive_probes, 2);
        assert_eq!(
            connection.apply_probe(new_epoch, &mut health, false),
            Some(true)
        );
        assert!(!health.connected);
        assert_eq!(
            connection.apply_probe(new_epoch, &mut health, true),
            Some(true)
        );
        assert!(health.connected);
        assert_eq!(health.unresponsive_probes, 0);
    }

    fn meta(opened_by: Option<&str>, last: Option<&str>, used: Option<u64>) -> TabMeta {
        TabMeta {
            name: None,
            opened_by_chat: opened_by.map(str::to_string),
            last_chat: last.map(str::to_string),
            last_used_ms: used,
            ..TabMeta::default()
        }
    }

    #[test]
    fn claim_active_refuses_unowned_user_opened_or_private_tabs() {
        use shell::events::{AgentAccess, Initiator};
        let live = ["active".to_owned()];
        for meta in [
            TabMeta::for_open(None, Initiator::User, 0),
            TabMeta {
                agent_access: AgentAccess::UserOnly,
                ..TabMeta::default()
            },
        ] {
            assert!(meta.opened_by_chat.is_none() && meta.last_chat.is_none());
            assert_eq!(
                choose_chat_tab(
                    "chat",
                    &live,
                    &HashMap::from([(live[0].clone(), meta)]),
                    Some(&live[0])
                ),
                ChatTabChoice::CreateNew
            );
        }
        assert_eq!(
            choose_chat_tab("chat", &live, &HashMap::new(), Some(&live[0])),
            ChatTabChoice::ClaimActive(live[0].clone())
        );
    }

    #[test]
    fn agent_default_excludes_private_tabs_and_refuses_explicit_access() {
        let mut tab = TabMeta::for_open(Some("chat"), shell::events::Initiator::Agent, 20);
        tab.agent_access = shell::events::AgentAccess::UserOnly;
        let tabs = HashMap::from([("private".to_owned(), tab)]);
        assert_eq!(
            choose_chat_tab("chat", &["private".to_owned()], &tabs, Some("private")),
            ChatTabChoice::CreateNew
        );
        assert_eq!(
            tabs["private"].check_agent_access("private"),
            Err("The user has taken over tab private".into())
        );
    }

    #[test]
    fn user_opening_a_tab_sets_owner_but_does_not_displace_agent_default() {
        use shell::events::Initiator;
        let user = TabMeta::for_open(Some("chat"), Initiator::User, 20);
        assert_eq!(user.opened_by_chat.as_deref(), Some("chat"));
        assert_eq!(user.last_chat, None);
        assert_eq!(user.last_used_ms, None);
        let tabs = HashMap::from([
            (
                "agent".to_owned(),
                TabMeta::for_open(Some("chat"), Initiator::Agent, 10),
            ),
            ("user".to_owned(), user),
        ]);
        assert_eq!(
            choose_chat_tab(
                "chat",
                &["user".to_owned(), "agent".to_owned()],
                &tabs,
                Some("user")
            ),
            ChatTabChoice::Own("agent".into())
        );
    }

    #[test]
    fn pane_sizes_are_per_tab_and_drop_with_their_tab() {
        let metrics = |width, height| PaneMetrics {
            width,
            height,
            device_scale_factor: None,
            zoom: 1.0,
        };
        let mut pane = PaneSizes::default();
        assert_eq!(pane.desired(Some("a")), None);
        pane.remember(None, metrics(800, 600));
        assert_eq!(pane.desired(Some("a")), Some(metrics(800, 600)));
        assert_eq!(pane.desired(None), Some(metrics(800, 600)));
        pane.remember(Some("a"), metrics(640, 480));
        pane.remember(Some("b"), metrics(1024, 768));
        assert_eq!(pane.desired(Some("a")), Some(metrics(640, 480)));
        assert_eq!(pane.desired(Some("b")), Some(metrics(1024, 768)));
        assert_eq!(pane.desired(Some("c")), Some(metrics(1024, 768)));
        pane.keep_tab_size("c", metrics(1024, 768));
        pane.remember(Some("a"), metrics(700, 500));
        assert_eq!(pane.desired(Some("c")), Some(metrics(1024, 768)));
        assert_eq!(pane.desired(Some("a")), Some(metrics(700, 500)));
        pane.keep_tab_size("a", metrics(1, 1));
        assert_eq!(pane.tab_size("a"), Some(metrics(700, 500)));
        pane.forget_tab("b");
        assert_eq!(pane.tab_size("b"), None);
        for index in 0..300 {
            pane.remember(Some(&format!("t{index}")), metrics(900, 700));
        }
        pane.retain_tabs(&["a".to_string(), "t299".to_string()].into_iter().collect());
        assert_eq!(pane.tab_size("a"), Some(metrics(700, 500)));
        assert_eq!(pane.tab_size("t299"), Some(metrics(900, 700)));
        assert_eq!(pane.tab_size("c"), None);
        assert_eq!(pane.tab_size("t0"), None);
    }

    #[test]
    fn chat_tab_choice_prefers_own_recent_tab_then_unowned_active_then_new() {
        let live = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let mut tabs = HashMap::from([
            (
                "a".to_string(),
                meta(Some("chat-1"), Some("chat-1"), Some(10)),
            ),
            (
                "b".to_string(),
                meta(Some("chat-2"), Some("chat-1"), Some(30)),
            ),
            (
                "c".to_string(),
                meta(Some("chat-2"), Some("chat-2"), Some(40)),
            ),
            ("gone".to_string(), meta(None, Some("chat-1"), Some(99))),
        ]);
        assert_eq!(
            choose_chat_tab("chat-1", &live, &tabs, Some("c")),
            ChatTabChoice::Own("b".into())
        );
        assert_eq!(
            choose_chat_tab("chat-2", &live, &tabs, Some("a")),
            ChatTabChoice::Own("c".into())
        );
        assert_eq!(
            choose_chat_tab("chat-3", &live, &tabs, Some("c")),
            ChatTabChoice::CreateNew
        );
        tabs.insert("c".into(), meta(Some("chat-2"), None, None));
        assert_eq!(
            choose_chat_tab("chat-3", &live, &tabs, Some("c")),
            ChatTabChoice::CreateNew
        );
        tabs.insert("c".into(), meta(None, Some("chat-2"), Some(40)));
        assert_eq!(
            choose_chat_tab("chat-3", &live, &tabs, Some("c")),
            ChatTabChoice::CreateNew
        );
        tabs.insert("c".into(), TabMeta::default());
        assert_eq!(
            choose_chat_tab("chat-3", &live, &tabs, Some("c")),
            ChatTabChoice::ClaimActive("c".into())
        );
        tabs.remove("c");
        assert_eq!(
            choose_chat_tab("chat-3", &live, &tabs, Some("c")),
            ChatTabChoice::ClaimActive("c".into())
        );
        assert_eq!(
            choose_chat_tab("chat-3", &live, &tabs, None),
            ChatTabChoice::CreateNew
        );
        assert_eq!(
            choose_chat_tab("chat-1", &["a".to_string()], &tabs, Some("a")),
            ChatTabChoice::Own("a".into())
        );
    }

    #[test]
    fn chat_tab_use_claims_new_tabs_once_and_marks_the_final_tab() {
        let mut tabs = HashMap::from([("old".to_string(), meta(Some("chat-1"), None, None))]);
        record_chat_tab_use(
            &mut tabs,
            "chat-2",
            &["old".to_string(), "popup".to_string()],
            Some("popup"),
            Some("Docs"),
            50,
        );
        assert_eq!(tabs["old"], meta(Some("chat-1"), None, None));
        assert_eq!(
            tabs["popup"],
            TabMeta {
                name: Some("Docs".into()),
                ..meta(Some("chat-2"), Some("chat-2"), Some(50))
            }
        );
        record_chat_tab_use(&mut tabs, "chat-1", &[], Some("popup"), None, 70);
        assert_eq!(
            tabs["popup"],
            TabMeta {
                name: Some("Docs".into()),
                ..meta(Some("chat-2"), Some("chat-1"), Some(70))
            }
        );
        record_chat_tab_use(&mut tabs, "chat-1", &[], None, Some("ignored"), 90);
        assert_eq!(tabs.len(), 2);
        assert_eq!(tabs["popup"].last_used_ms, Some(70));
    }

    #[cfg(windows)]
    #[test]
    fn windows_owned_profile_artifact_ancestry_is_rejected() {
        let cache = tempfile::tempdir().unwrap();
        let profile = windows_profiles::WindowsOwnedProfile::create(cache.path()).unwrap();
        let old_root = profile.path().join("artifacts").join("runtime-fixture");
        let error = match artifact_store::ArtifactStore::new(&old_root) {
            Ok(_) => panic!("owned profile must not be pinned as an artifact ancestor"),
            Err(error) => error,
        };
        assert!(error.contains("os error 32"), "unexpected error: {error}");
        assert!(!old_root.exists());
        profile.cleanup(true, true).unwrap();
        assert!(!profile.path().exists());
    }

    #[cfg(windows)]
    #[test]
    fn windows_runtime_artifacts_are_isolated_and_outlive_runtime_state() {
        const REPORT: &[u8] = br#"{"headers":{"Authorization":"[REDACTED]"},"ok":true}"#;
        let cache = tempfile::tempdir().unwrap();
        let profile = windows_profiles::WindowsOwnedProfile::create(cache.path()).unwrap();
        let legacy_dir = profile.path().join("artifacts").join("runtime-fixture");
        let legacy_nested = legacy_dir.join("nested");
        std::fs::create_dir_all(&legacy_nested).unwrap();
        let legacy_file = legacy_nested.join("report.json");
        std::fs::write(&legacy_file, REPORT).unwrap();
        let state = windows_runtime_artifacts().unwrap();
        let shared_state = state.clone();
        assert!(Arc::ptr_eq(&state, &shared_state));
        let store = state.get().unwrap().as_ref().unwrap().clone();
        let artifacts_dir = store.managed_directory().to_path_buf();
        assert!(!artifacts_dir.starts_with(&legacy_dir));
        assert_eq!(
            artifacts_dir.parent().unwrap().canonicalize().unwrap(),
            std::env::temp_dir().canonicalize().unwrap()
        );
        assert!(artifacts_dir
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("managed-"));
        assert!(!artifacts_dir
            .canonicalize()
            .unwrap()
            .starts_with(profile.path().canonicalize().unwrap()));
        assert!(std::fs::rename(&artifacts_dir, artifacts_dir.with_extension("moved")).is_err());
        let saved = store.write(REPORT, "application/json").unwrap();
        assert_eq!(saved.path.parent(), Some(artifacts_dir.as_path()));
        let chunk = store.read_report(&saved.id, 0, REPORT.len()).unwrap();
        assert_eq!(chunk.content.as_bytes(), REPORT);
        assert_eq!(chunk.total_bytes, REPORT.len());
        assert_eq!(chunk.next_offset, None);
        assert_eq!(std::fs::read(&saved.path).unwrap(), REPORT);
        let other_state = windows_runtime_artifacts().unwrap();
        let other = other_state.get().unwrap().as_ref().unwrap();
        let other_dir = other.managed_directory().to_path_buf();
        assert_ne!(artifacts_dir, other_dir);
        assert!(other.read_report(&saved.id, 0, REPORT.len()).is_err());
        let sibling = other.write(REPORT, "application/json").unwrap();
        let attached_dir = std::env::temp_dir()
            .join("refact-browser-artifacts")
            .join(Uuid::new_v4().to_string());
        std::fs::create_dir_all(attached_dir.join("nested")).unwrap();
        std::fs::write(attached_dir.join("nested/report.json"), REPORT).unwrap();
        assert!(!artifacts_dir.starts_with(&attached_dir));
        for legacy_root in [&legacy_dir, &attached_dir] {
            let roots = [artifacts_dir.clone()];
            assert!(resolve_contained_path(
                saved.path.to_str().unwrap(),
                "Report",
                legacy_root,
                &[],
            )
            .is_err());
            assert_eq!(
                resolve_contained_path(
                    saved.path.to_str().unwrap(),
                    "Report",
                    legacy_root,
                    &roots,
                )
                .unwrap(),
                saved.path.canonicalize().unwrap()
            );
            assert_eq!(
                resolve_contained_path("nested/report.json", "Report", legacy_root, &roots)
                    .unwrap(),
                legacy_root
                    .join("nested/report.json")
                    .canonicalize()
                    .unwrap()
            );
            assert!(resolve_contained_path(&saved.id, "Report", legacy_root, &roots).is_err());
            let error = resolve_contained_path(
                sibling.path.to_str().unwrap(),
                "Report",
                legacy_root,
                &roots,
            )
            .unwrap_err();
            assert!(error.contains("escapes the allowed directories"), "{error}");
        }
        let traversal = format!(
            "../../{}/{}",
            other_dir.file_name().unwrap().to_str().unwrap(),
            sibling.id
        );
        assert!(resolve_contained_path(
            &traversal,
            "Report",
            &attached_dir,
            &[artifacts_dir.clone()],
        )
        .is_err());
        drop(other_state);
        assert!(!other_dir.exists());

        std::fs::remove_dir_all(&attached_dir).unwrap();
        assert!(!attached_dir.exists());
        profile.cleanup(true, true).unwrap();
        assert!(!profile.path().exists());
        assert!(!legacy_file.exists());
        drop(state);
        drop(shared_state);
        assert!(artifacts_dir.exists());
        assert_eq!(
            store
                .read_report(&saved.id, 0, REPORT.len())
                .unwrap()
                .content
                .as_bytes(),
            REPORT
        );
        drop(store);
        assert!(!artifacts_dir.exists());
        assert!(!saved.path.exists());
    }

    #[cfg(windows)]
    #[test]
    fn windows_unused_runtime_artifact_namespace_is_removed_on_drop() {
        let state = windows_runtime_artifacts().unwrap();
        let artifacts_dir = state
            .get()
            .unwrap()
            .as_ref()
            .unwrap()
            .managed_directory()
            .to_path_buf();
        assert!(state.get().unwrap().is_ok());
        assert_eq!(std::fs::read_dir(&artifacts_dir).unwrap().count(), 0);
        drop(state);
        assert!(!artifacts_dir.exists());
    }

    #[test]
    fn reconnect_waits_for_every_adopted_target_before_listener_bootstrap() {
        let required = BTreeSet::from(["active".to_string(), "background".to_string()]);
        assert!(!reconnect_targets_ready(&required, &BTreeSet::new()));
        assert!(!reconnect_targets_ready(
            &required,
            &BTreeSet::from(["active".to_string()])
        ));
        assert!(reconnect_targets_ready(&required, &required));
        let mut extra = required.clone();
        extra.insert("unadopted".into());
        assert!(reconnect_targets_ready(&required, &extra));
    }

    #[test]
    fn reconnect_inventory_excludes_absent_background_but_records_loss() {
        let adopted = BTreeSet::from(["active".to_string(), "background".to_string()]);
        let inventory = BTreeSet::from(["active".to_string()]);
        let (required, missing) =
            reconnect_target_requirements(&adopted, Some("active"), &inventory);
        assert_eq!(required, inventory);
        assert_eq!(missing, BTreeSet::from(["background".to_string()]));
        assert!(reconnect_targets_ready(&required, &inventory));
        let document = DocumentIdentity {
            target_id: "active".into(),
            frames: BTreeMap::from([("main".into(), "loader".into())]),
        };
        assert!(!reconnect_same_state_verified(
            &missing,
            Some(&document),
            Some(&document),
            Some("active")
        ));
        let (_, missing_all) = reconnect_target_requirements(&adopted, Some("active"), &adopted);
        assert!(missing_all.is_empty());
        assert!(reconnect_same_state_verified(
            &missing_all,
            Some(&document),
            Some(&document),
            Some("active")
        ));
        for active in [Some("active"), None] {
            let (required, missing) =
                reconnect_target_requirements(&adopted, active, &BTreeSet::new());
            assert!(reconnect_targets_ready(&required, &BTreeSet::new()));
            assert!(!reconnect_same_state_verified(
                &missing,
                Some(&document),
                None,
                active
            ));
        }
    }

    fn wait_until(mut done: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }

    #[test]
    #[ignore = "launches an isolated owned Chrome; enable with REFACT_RECONNECT_CHROME=1"]
    fn owned_chrome_event_taps_are_independent_and_detach_on_drop() {
        if std::env::var("REFACT_RECONNECT_CHROME").as_deref() != Ok("1") {
            return;
        }
        let profile = tempfile::tempdir().unwrap();
        let mut runtime = BrowserRuntime::launch(
            profile.path().to_path_buf(),
            BrowserLaunchOptions {
                headless: true,
                chromium_sandbox: false,
                ..Default::default()
            },
        )
        .unwrap();
        setup_recording_for_runtime(&mut runtime).unwrap();
        let tab = runtime.get_active_tab().unwrap();
        let ownership = runtime.ownership.clone();
        assert!(ownership
            .live_tab(tab.get_target_id())
            .is_some_and(|live| Arc::ptr_eq(&live, &tab)));
        assert!(ownership.live_tab("no-such-target").is_none());

        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = seen.clone();
        let tap = TabEventTap::attach(&tab, move |event| {
            if let Event::RuntimeConsoleAPICalled(call) = event {
                let text = call
                    .params
                    .args
                    .first()
                    .and_then(|arg| arg.value.as_ref())
                    .and_then(|value| value.as_str())
                    .unwrap_or_default()
                    .to_string();
                sink.lock().unwrap().push(text);
            }
        })
        .unwrap();
        assert!(tap.is_attached());
        assert_eq!(tap.target_id(), tab.get_target_id().as_str());

        tab.evaluate("console.log('first')", false).unwrap();
        assert!(wait_until(|| seen.lock().unwrap().len() == 1));
        // The tap consumed nothing: the runtime's own capture still sees the same call.
        assert!(wait_until(|| {
            runtime.drain_raw_events();
            runtime
                .console_buffer
                .iter()
                .any(|entry| entry.text == "first")
        }));

        drop(tap);
        tab.evaluate("console.log('second')", false).unwrap();
        assert!(wait_until(|| {
            runtime.drain_raw_events();
            runtime
                .console_buffer
                .iter()
                .any(|entry| entry.text == "second")
        }));
        assert_eq!(*seen.lock().unwrap(), vec!["first".to_string()]);
    }

    #[test]
    #[ignore = "launches an isolated owned Chrome; enable with REFACT_RECONNECT_CHROME=1"]
    fn owned_chrome_reconnect_replays_the_launch_profile() {
        if std::env::var("REFACT_RECONNECT_CHROME").as_deref() != Ok("1") {
            return;
        }
        let profile = tempfile::tempdir().unwrap();
        let mut runtime = BrowserRuntime::launch(
            profile.path().to_path_buf(),
            BrowserLaunchOptions {
                headless: true,
                chromium_sandbox: false,
                ..Default::default()
            },
        )
        .unwrap();
        runtime.reattach("owned-chrome-reconnect");
        setup_recording_for_runtime(&mut runtime).unwrap();
        let desktop = devices::lookup("desktop").unwrap();
        let assert_desktop = |profile: serde_json::Value, context: &str| {
            assert_eq!(profile[0], desktop.viewport.width, "{context}: {profile}");
            assert_eq!(profile[1], desktop.viewport.height, "{context}: {profile}");
            assert_eq!(
                profile[2], desktop.viewport.device_scale_factor,
                "{context}: {profile}"
            );
            assert_eq!(
                profile[3],
                desktop.user_agent.as_str(),
                "{context}: {profile}"
            );
        };
        let profile_of = |runtime: &BrowserRuntime| -> serde_json::Value {
            let tab = runtime.get_active_tab().unwrap();
            let rendered = tab
                .evaluate(
                    "JSON.stringify([innerWidth, innerHeight, devicePixelRatio, navigator.userAgent])",
                    false,
                )
                .unwrap()
                .value
                .unwrap();
            serde_json::from_str(rendered.as_str().unwrap()).unwrap()
        };
        assert_desktop(profile_of(&runtime), "a fresh per-chat session");
        runtime.checkpoint_document_identity().unwrap();
        runtime.browser.disconnect_transport();
        let outcome = runtime
            .reconnect_same_process()
            .unwrap_or_else(|error| panic!("a live per-chat session must reattach: {error}"));
        assert!(outcome.same_state_verified, "{outcome:?}");
        assert_desktop(
            profile_of(&runtime),
            "Chrome drops a tab's emulation with its CDP session, so the launch profile is replayed",
        );
    }

    #[test]
    #[ignore = "launches an isolated owned Chrome; enable with REFACT_RECONNECT_CHROME=1"]
    fn owned_chrome_legacy_tab_keeps_its_own_viewport_through_setup_and_reconnect() {
        if std::env::var("REFACT_RECONNECT_CHROME").as_deref() != Ok("1") {
            return;
        }
        let profile = tempfile::tempdir().unwrap();
        let mut runtime = BrowserRuntime::launch(
            profile.path().to_path_buf(),
            BrowserLaunchOptions {
                headless: true,
                chromium_sandbox: false,
                ..Default::default()
            },
        )
        .unwrap();
        runtime.reattach("owned-chrome-legacy-tab");
        setup_recording_for_runtime(&mut runtime).unwrap();
        let primary_id = runtime
            .get_active_tab()
            .unwrap()
            .get_target_id()
            .to_string();
        let phone = runtime.open_tab().unwrap();
        let phone_id = phone.get_target_id().to_string();
        let phone_viewport = ViewportState {
            width: 390,
            height: 844,
            device_scale_factor: 3.0,
            is_mobile: true,
            has_touch: false,
        };
        context_state::apply_viewport(&phone, &phone_viewport).unwrap();
        runtime
            .legacy_tab_viewports
            .insert(phone_id.clone(), phone_viewport);
        setup_recording_for_tab(&mut runtime, phone).unwrap();
        runtime.set_active_tab_target_id(phone_id.clone());
        let read = |runtime: &BrowserRuntime, target_id: &str| -> Vec<f64> {
            let rendered = runtime
                .find_tab(target_id)
                .unwrap()
                .evaluate(
                    "JSON.stringify([screen.width, screen.height, innerWidth, innerHeight, devicePixelRatio])",
                    false,
                )
                .unwrap()
                .value
                .unwrap();
            serde_json::from_str(rendered.as_str().unwrap()).unwrap()
        };
        let phone_profile = |runtime: &BrowserRuntime| {
            let read = read(runtime, &phone_id);
            vec![read[0], read[1], read[4]]
        };
        let desktop_profile = |runtime: &BrowserRuntime| {
            let read = read(runtime, &primary_id);
            vec![read[2], read[3], read[4]]
        };
        let desktop = devices::lookup("desktop").unwrap();
        let expected_desktop = vec![
            f64::from(desktop.viewport.width),
            f64::from(desktop.viewport.height),
            desktop.viewport.device_scale_factor,
        ];
        let expected_phone = vec![390.0, 844.0, 3.0];
        assert_eq!(
            phone_profile(&runtime),
            expected_phone,
            "setting a tab up keeps the viewport its opener gave it"
        );
        assert_eq!(
            desktop_profile(&runtime),
            expected_desktop,
            "a tab without a viewport of its own gets the launch profile"
        );
        runtime.checkpoint_document_identity().unwrap();
        runtime.browser.disconnect_transport();
        let outcome = runtime
            .reconnect_same_process()
            .unwrap_or_else(|error| panic!("a live per-chat session must reattach: {error}"));
        assert!(outcome.same_state_verified, "{outcome:?}");
        assert_eq!(
            phone_profile(&runtime),
            expected_phone,
            "Chrome drops a tab's emulation with its CDP session, so its own viewport is replayed"
        );
        assert_eq!(
            desktop_profile(&runtime),
            expected_desktop,
            "the other tab is replayed with the launch profile"
        );
    }

    #[test]
    #[ignore = "launches an isolated owned Chrome; enable with REFACT_RECONNECT_CHROME=1"]
    fn owned_chrome_reconnect_refuses_to_drop_a_live_device_tab_it_cannot_reattach() {
        if std::env::var("REFACT_RECONNECT_CHROME").as_deref() != Ok("1") {
            return;
        }
        let _scope = raw_cdp::test_support::poison_scope();
        let profile = tempfile::tempdir().unwrap();
        let mut runtime = BrowserRuntime::launch(
            profile.path().to_path_buf(),
            BrowserLaunchOptions {
                headless: true,
                chromium_sandbox: false,
                ..Default::default()
            },
        )
        .unwrap();
        runtime.reattach("owned-chrome-unadopted-device-tab");
        setup_recording_for_runtime(&mut runtime).unwrap();
        let primary_id = runtime
            .get_active_tab()
            .unwrap()
            .get_target_id()
            .to_string();
        // The chrome tool records a device even when the tab's recording setup failed, so the
        // tab is neither adopted nor (once another tab is selected) active.
        let phone = runtime.open_tab().unwrap();
        let phone_id = phone.get_target_id().to_string();
        let phone_viewport = ViewportState {
            width: 390,
            height: 844,
            device_scale_factor: 3.0,
            is_mobile: true,
            has_touch: false,
        };
        context_state::apply_viewport(&phone, &phone_viewport).unwrap();
        runtime.record_legacy_tab_device(&phone_id, phone_viewport.clone());
        runtime.set_active_tab_target_id(primary_id.clone());
        assert!(!runtime.adopted_tab_target_ids.contains(&phone_id));
        runtime.checkpoint_document_identity().unwrap();
        runtime.browser.disconnect_transport();
        let refused = runtime
            .reconnect_same_process()
            .expect_err("a live device tab reconnect would skip must refuse reattachment");
        assert!(refused.contains(&phone_id), "{refused}");
        assert_eq!(
            runtime.tab_devices.get(&phone_id),
            Some(&phone_viewport),
            "a refused reconnect keeps the device record"
        );
        assert_eq!(
            runtime.legacy_tab_viewports.get(&phone_id),
            Some(&phone_viewport)
        );
    }

    /// An owned browser with an adopted chrome-tool phone tab (active) beside the primary tab.
    fn owned_chrome_with_a_phone_device(
        name: &str,
    ) -> (tempfile::TempDir, BrowserRuntime, String, String) {
        let profile = tempfile::tempdir().unwrap();
        let mut runtime = BrowserRuntime::launch(
            profile.path().to_path_buf(),
            BrowserLaunchOptions {
                headless: true,
                chromium_sandbox: false,
                ..Default::default()
            },
        )
        .unwrap();
        runtime.reattach(name);
        setup_recording_for_runtime(&mut runtime).unwrap();
        let primary_id = runtime
            .get_active_tab()
            .unwrap()
            .get_target_id()
            .to_string();
        let phone = runtime.open_tab().unwrap();
        let phone_id = phone.get_target_id().to_string();
        // The chrome tool's order: set the tab up, apply its device, then record it.
        setup_recording_for_tab(&mut runtime, phone.clone()).unwrap();
        context_state::apply_viewport(&phone, &phone_viewport()).unwrap();
        runtime.record_legacy_tab_device(&phone_id, phone_viewport());
        runtime.set_active_tab_target_id(phone_id.clone());
        (profile, runtime, phone_id, primary_id)
    }

    /// A second runtime of this process on the same browser, through a differently spelled
    /// endpoint, as an explicit ws:// URL or container discovery can produce.
    fn aliased_second_runtime(owner: &BrowserRuntime) -> BrowserRuntime {
        let alias = owner.ownership.endpoint.replace("127.0.0.1", "localhost");
        assert_ne!(alias, owner.ownership.endpoint);
        BrowserRuntime::connect(
            alias,
            BrowserLaunchOptions {
                headless: true,
                ..Default::default()
            },
        )
        .unwrap()
    }

    fn user_agent_override() -> serde_json::Value {
        serde_json::json!({"userAgent": "Second Runtime Override/1"})
    }

    fn rendered_metrics(runtime: &BrowserRuntime, target_id: &str) -> Vec<f64> {
        let rendered = runtime
            .find_tab(target_id)
            .unwrap()
            .evaluate(
                "JSON.stringify([screen.width, screen.height, innerWidth, innerHeight, devicePixelRatio])",
                false,
            )
            .unwrap()
            .value
            .unwrap();
        serde_json::from_str(rendered.as_str().unwrap()).unwrap()
    }

    #[test]
    #[ignore = "launches an isolated owned Chrome; enable with REFACT_RECONNECT_CHROME=1"]
    fn owned_chrome_a_raw_write_through_an_aliased_second_runtime_poisons_device_reattachment() {
        if std::env::var("REFACT_RECONNECT_CHROME").as_deref() != Ok("1") {
            return;
        }
        let _scope = raw_cdp::test_support::poison_scope();
        let (_profile, mut owner, phone_id, _) =
            owned_chrome_with_a_phone_device("owned-chrome-aliased-raw-write");
        let mut second = aliased_second_runtime(&owner);
        second
            .send_raw_cdp(
                "Network.setUserAgentOverride",
                Some(&user_agent_override()),
                Some(&phone_id),
            )
            .unwrap();
        let user_agent = owner
            .find_tab(&phone_id)
            .unwrap()
            .evaluate("navigator.userAgent", false)
            .unwrap()
            .value
            .unwrap();
        assert_eq!(
            user_agent, "Second Runtime Override/1",
            "the write reached the owner's tab"
        );
        owner.checkpoint_document_identity().unwrap();
        owner.browser.disconnect_transport();
        let refused = owner
            .reconnect_same_process()
            .expect_err("replay cannot restore what another runtime's raw write changed");
        assert!(refused.contains(&phone_id), "{refused}");
    }

    #[test]
    #[ignore = "launches an isolated owned Chrome; enable with REFACT_RECONNECT_CHROME=1"]
    fn owned_chrome_reconnect_waits_for_an_in_flight_raw_write_then_refuses() {
        if std::env::var("REFACT_RECONNECT_CHROME").as_deref() != Ok("1") {
            return;
        }
        let _scope = raw_cdp::test_support::poison_scope();
        let (_profile, mut owner, phone_id, _) =
            owned_chrome_with_a_phone_device("owned-chrome-in-flight-raw-write");
        let mut second = aliased_second_runtime(&owner);
        owner.checkpoint_document_identity().unwrap();
        owner.browser.disconnect_transport();
        let hold = raw_cdp::test_support::hold_next_raw_send();
        std::thread::scope(|scope| {
            // Declared inside the scope: a failing assertion releases the hold before the
            // scope joins the held thread.
            let release = raw_cdp::test_support::ReleaseOnDrop(hold.clone());
            let target = phone_id.clone();
            let second = &mut second;
            let raw = scope.spawn(move || {
                second.send_raw_cdp(
                    "Network.setUserAgentOverride",
                    Some(&user_agent_override()),
                    Some(&target),
                )
            });
            assert!(
                hold.reached(Duration::from_secs(10)),
                "the raw write took the shared gate"
            );
            let owner = &mut owner;
            let reconnect = scope.spawn(move || owner.reconnect_same_process());
            assert!(
                raw_cdp::test_support::until_waiting(0, 1, Duration::from_secs(10)),
                "device replay waits at the gate for the raw write in flight"
            );
            assert!(!reconnect.is_finished());
            drop(release);
            raw.join().unwrap().unwrap();
            let refused = reconnect
                .join()
                .unwrap()
                .expect_err("the raw write landed before replay, so the device is unknown");
            assert!(refused.contains("raw CDP"), "{refused}");
        });
    }

    #[test]
    #[ignore = "launches an isolated owned Chrome; enable with REFACT_RECONNECT_CHROME=1"]
    fn owned_chrome_a_raw_write_waits_for_device_replay_then_poisons() {
        if std::env::var("REFACT_RECONNECT_CHROME").as_deref() != Ok("1") {
            return;
        }
        let _scope = raw_cdp::test_support::poison_scope();
        let (_profile, mut owner, phone_id, _) =
            owned_chrome_with_a_phone_device("owned-chrome-raw-write-during-replay");
        let as_phone = rendered_metrics(&owner, &phone_id);
        assert_eq!(as_phone[0..2], [390.0, 844.0], "the tab renders its device");
        let mut second = aliased_second_runtime(&owner);
        owner.checkpoint_document_identity().unwrap();
        owner.browser.disconnect_transport();
        let hold = raw_cdp::test_support::hold_next_reconnect();
        std::thread::scope(|scope| {
            // Declared inside the scope: a failing assertion releases the hold before the
            // scope joins the held thread.
            let release = raw_cdp::test_support::ReleaseOnDrop(hold.clone());
            let owner = &mut owner;
            let replayed = phone_id.clone();
            let reconnect = scope.spawn(move || {
                owner.reconnect_same_process().map(|outcome| {
                    (
                        outcome,
                        rendered_metrics(owner, &replayed),
                        owner.tab_devices.clone(),
                    )
                })
            });
            assert!(
                hold.reached(Duration::from_secs(10)),
                "reconnect took the exclusive gate"
            );
            let target = phone_id.clone();
            let second = &mut second;
            let raw = scope.spawn(move || {
                second.send_raw_cdp(
                    "Network.setUserAgentOverride",
                    Some(&user_agent_override()),
                    Some(&target),
                )
            });
            assert!(
                raw_cdp::test_support::until_waiting(1, 0, Duration::from_secs(10)),
                "the raw write waits at the gate for device replay"
            );
            assert!(!raw.is_finished());
            assert!(!raw_cdp::poisoned(), "it has not been dispatched yet");
            drop(release);
            let (outcome, after, devices) = reconnect
                .join()
                .unwrap()
                .unwrap_or_else(|error| panic!("no raw CDP preceded the replay: {error}"));
            assert!(outcome.same_state_verified, "{outcome:?}");
            assert_eq!(after, as_phone, "the device is replayed");
            assert_eq!(devices.get(&phone_id), Some(&phone_viewport()));
            raw.join().unwrap().unwrap();
            assert!(raw_cdp::poisoned(), "the write is dispatched after replay");
        });
    }

    #[test]
    #[ignore = "launches an isolated owned Chrome; enable with REFACT_RECONNECT_CHROME=1"]
    fn owned_chrome_a_device_tab_closed_while_disconnected_does_not_block_reattachment() {
        if std::env::var("REFACT_RECONNECT_CHROME").as_deref() != Ok("1") {
            return;
        }
        let _scope = raw_cdp::test_support::poison_scope();
        let (_profile, mut owner, phone_id, primary_id) =
            owned_chrome_with_a_phone_device("owned-chrome-poisoned-closed-device");
        owner
            .send_raw_cdp(
                "Network.setUserAgentOverride",
                Some(&user_agent_override()),
                Some(&phone_id),
            )
            .unwrap();
        assert!(raw_cdp::poisoned());
        let endpoint = owner.ownership.endpoint.clone();
        owner.set_active_tab_target_id(primary_id.clone());
        owner.checkpoint_document_identity().unwrap();
        owner.browser.disconnect_transport();
        // The old connection's cache never learns about this close: its transport is dead.
        let side = cdp::CdpSession::connect(&endpoint).unwrap();
        side.send(
            "Target.closeTarget",
            Some(&serde_json::json!({"targetId": phone_id})),
            None,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while side
            .send("Target.getTargets", None, None)
            .unwrap()
            .to_string()
            .contains(&phone_id)
        {
            assert!(Instant::now() < deadline, "the closed tab stayed listed");
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            owner.tab_devices.contains_key(&phone_id),
            "the stale record is still cached"
        );
        owner
            .reconnect_same_process()
            .unwrap_or_else(|error| panic!("a device tab that is gone must not block: {error}"));
        assert!(!owner.tab_devices.contains_key(&phone_id));
        assert!(!owner.legacy_tab_viewports.contains_key(&phone_id));
    }

    #[test]
    fn reconnect_context_policy_rejects_nondefault_configuration() {
        assert!(reconnect_context_is_default(&ContextState::default()));
        let mut state = ContextState::default();
        state.viewport = Some(ViewportState::default());
        assert!(!reconnect_context_is_default(&state));
        state = ContextState::default();
        state.offline = true;
        assert!(!reconnect_context_is_default(&state));
        state = ContextState::default();
        state.media.color_scheme = Some("dark".into());
        assert!(!reconnect_context_is_default(&state));
        state = ContextState::default();
        state.http_credentials = Some(("a".into(), "b".into()));
        assert!(!reconnect_context_is_default(&state));
    }

    fn phone_viewport() -> ViewportState {
        ViewportState {
            width: 390,
            height: 844,
            device_scale_factor: 3.0,
            is_mobile: true,
            has_touch: false,
        }
    }

    fn ids(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|id| id.to_string()).collect()
    }

    #[test]
    fn reconnect_device_policy_refuses_per_tab_device_emulation_it_cannot_replay() {
        let devices = HashMap::from([("device-tab".to_string(), ViewportState::default())]);
        let live = ids(&["device-tab"]);
        assert!(reconnect_device_refusal(&HashMap::new(), |_, _| false, &live, &live).is_none());
        assert!(reconnect_device_refusal(&devices, |_, _| true, &live, &live).is_none());
        let refused = reconnect_device_refusal(&devices, |_, _| false, &live, &live).unwrap();
        assert!(refused.starts_with("Reconnect refused"), "{refused}");
        assert!(refused.contains("device-tab"), "{refused}");
    }

    #[test]
    fn reconnect_device_policy_refuses_a_live_device_tab_it_would_not_reattach() {
        let devices = HashMap::from([
            ("adopted".to_string(), ViewportState::default()),
            ("skipped".to_string(), ViewportState::default()),
        ]);
        let refused = reconnect_device_refusal(
            &devices,
            |_, _| true,
            &ids(&["adopted", "active"]),
            &ids(&["adopted", "active", "skipped"]),
        )
        .unwrap();
        assert!(refused.contains("{\"skipped\"}"), "{refused}");
    }

    #[test]
    fn reconnect_device_policy_ignores_devices_of_tabs_the_fresh_inventory_lost() {
        let devices = HashMap::from([
            ("live".to_string(), ViewportState::default()),
            (
                "closed-while-disconnected".to_string(),
                ViewportState::default(),
            ),
        ]);
        assert!(reconnect_device_refusal(
            &devices,
            |target_id, _| target_id == "live",
            &ids(&["live", "closed-while-disconnected"]),
            &ids(&["live"]),
        )
        .is_none());
    }

    #[test]
    fn a_chrome_tool_device_is_replayable_only_as_recorded_and_before_any_raw_cdp() {
        let phone = phone_viewport();
        let recorded = HashMap::from([("phone-tab".to_string(), phone.clone())]);
        assert!(legacy_device_replayable(
            &recorded,
            false,
            "phone-tab",
            &phone
        ));
        let stale = HashMap::from([(
            "phone-tab".to_string(),
            ViewportState {
                width: 768,
                ..phone.clone()
            },
        )]);
        assert!(!legacy_device_replayable(
            &stale,
            false,
            "phone-tab",
            &phone
        ));
        assert!(!legacy_device_replayable(
            &HashMap::new(),
            false,
            "phone-tab",
            &phone
        ));
        assert!(
            !legacy_device_replayable(&recorded, true, "phone-tab", &phone),
            "after raw CDP was used, no device is known to be replayable"
        );
    }

    #[test]
    fn reconnect_identity_requires_target_and_every_frame_loader_not_url() {
        let original = DocumentIdentity {
            target_id: "target".into(),
            frames: BTreeMap::from([
                ("main".into(), "loader-a".into()),
                ("child".into(), "loader-b".into()),
            ]),
        };
        assert!(same_document(
            Some(&original),
            Some(&original),
            Some("target")
        ));
        assert!(!same_document(None, Some(&original), Some("target")));
        assert!(!same_document(Some(&original), None, Some("target")));
        assert!(!same_document(
            Some(&original),
            Some(&original),
            Some("other")
        ));
        let mut changed = original.clone();
        changed
            .frames
            .insert("main".into(), "new-loader-at-same-url".into());
        assert!(!same_document(
            Some(&original),
            Some(&changed),
            Some("target")
        ));
        changed = original.clone();
        changed.frames.remove("child");
        assert!(!same_document(
            Some(&original),
            Some(&changed),
            Some("target")
        ));
        changed = original.clone();
        changed.target_id = "new-target".into();
        assert!(!same_document(
            Some(&original),
            Some(&changed),
            Some("target")
        ));
    }

    #[test]
    fn huge_console_text_is_capped_on_a_char_boundary() {
        let short = "x".repeat(MAX_CONSOLE_TEXT_BYTES);
        assert_eq!(cap_console_text(short.clone()), short);

        let huge = format!(
            "{}é{}",
            "a".repeat(MAX_CONSOLE_TEXT_BYTES - 1),
            "b".repeat(1 << 20)
        );
        let capped = cap_console_text(huge.clone());
        assert!(
            capped.len() < MAX_CONSOLE_TEXT_BYTES + 128,
            "{}",
            capped.len()
        );
        assert!(capped.starts_with(&"a".repeat(MAX_CONSOLE_TEXT_BYTES - 1)));
        assert!(
            !capped.contains('é'),
            "a split multibyte char must be dropped whole"
        );
        assert!(capped.ends_with(&format!(
            "[console text truncated: {} of {} bytes kept]",
            MAX_CONSOLE_TEXT_BYTES - 1,
            huge.len()
        )));
    }

    #[test]
    fn transport_dead_errors_are_recognised_and_ordinary_failures_are_not() {
        for dead in [
            "Unable to make method calls because underlying connection is closed",
            "ConnectionClosed",
            "MethodCallError(ConnectionClosed)",
            "OpenTab: Failed: Unable to make method calls because underlying connection is closed",
            "WebSocket connection closed",
        ] {
            assert!(
                is_transport_dead_error(dead),
                "missed dead transport: {dead}"
            );
        }

        for alive in [
            "",
            "Timed out after 5000ms",
            "No tab found with id=abc",
            "Element is not visible",
            "Navigation failed: net::ERR_NAME_NOT_RESOLVED",
            "Failed to create profile dir",
        ] {
            assert!(
                !is_transport_dead_error(alive),
                "false positive dead transport: {alive}"
            );
        }
    }

    #[test]
    fn transport_read_timeout_is_not_wired_to_the_idle_eviction_knob() {
        let profile_dir = std::path::Path::new("/tmp/refact-browser-launch-options");
        for idle_timeout in [
            None,
            Some(Duration::from_secs(5)),
            Some(Duration::from_secs(7_200)),
        ] {
            let options = BrowserLaunchOptions {
                headless: true,
                idle_timeout,
                ..BrowserLaunchOptions::default()
            };
            assert_ne!(
                options.transport_read_timeout(),
                options.idle_timeout_or_default(),
                "transport read timeout collapsed onto the idle eviction knob for {idle_timeout:?}"
            );

            let args = options.chrome_args();
            let ignored_default_args = options.ignored_default_args();
            let launch = chrome_launch_options(&options, profile_dir, &args, &ignored_default_args);

            assert_eq!(
                launch.idle_browser_timeout,
                options.transport_read_timeout()
            );
            assert_ne!(
                launch.idle_browser_timeout,
                options.idle_timeout_or_default()
            );
            assert_eq!(launch.user_data_dir.as_deref(), Some(profile_dir));
            assert!(launch.headless);

            let ignored: Vec<_> = launch.ignore_default_args.iter().collect();
            for noisy in [
                "--verbose",
                "--log-level=0",
                "--enable-features=NetworkService,NetworkServiceInProcess",
            ] {
                assert!(
                    ignored.contains(&&std::ffi::OsStr::new(noisy)),
                    "{noisy} is not ignored"
                );
            }
            let last_log_level = launch
                .args
                .iter()
                .filter_map(|arg| arg.to_str()?.strip_prefix("--log-level="))
                .next_back();
            assert_eq!(
                last_log_level,
                Some("2"),
                "the launcher's hardcoded --log-level=0 must be overridden by a later flag"
            );
        }
    }

    fn make_test_buffers() -> BrowserBuffers {
        BrowserBuffers::new(true)
    }

    #[test]
    fn action_overflow_rewinds_every_action_cursor_not_just_the_send_cursor() {
        let mut buf = make_test_buffers();
        for i in 0..MAX_BUFFER_SIZE {
            buf.handle_recorder_event(&format!(
                r##"{{"type":"click","selector":"#btn","text":"OK","x":{},"y":0,"timestamp":{}}}"##,
                i, i
            ));
        }
        assert_eq!(buf.flush_action_buffer().len(), MAX_BUFFER_SIZE);
        assert_eq!(buf.flush_timeline_events().0.len(), MAX_BUFFER_SIZE);
        assert_eq!(buf.last_send_action_cursor, MAX_BUFFER_SIZE);
        assert_eq!(buf.last_timeline_action_cursor, MAX_BUFFER_SIZE);

        let overflow = 25;
        for i in 0..overflow {
            buf.handle_recorder_event(&format!(
                r##"{{"type":"click","selector":"#late","text":"OK","x":{},"y":0,"timestamp":{}}}"##,
                i, i
            ));
        }
        assert_eq!(buf.action_buffer.len(), MAX_BUFFER_SIZE);
        assert_eq!(buf.last_send_action_cursor, MAX_BUFFER_SIZE - overflow);
        assert_eq!(
            buf.last_timeline_action_cursor,
            MAX_BUFFER_SIZE - overflow,
            "a stale timeline cursor would silently drop the newest actions"
        );
        assert_eq!(buf.flush_timeline_events().0.len(), overflow);
        assert_eq!(buf.flush_action_buffer().len(), overflow);
    }

    // Independent consumers must not hide browser activity from chat context, reports, or timelines.
    #[test]
    fn differentiator_09_buffer_cursors_are_independent_for_every_consumer() {
        let mut buf = make_test_buffers();
        buf.handle_recorder_event(
            r##"{"type":"click","selector":"#button","text":"Go","x":1,"y":2,"timestamp":3}"##,
        );
        buf.console_buffer.push(ConsoleEntry {
            timestamp: 4.0,
            level: "log".to_string(),
            text: "console event".to_string(),
        });
        buf.network_buffer.push(NetworkEntry {
            timestamp: 5.0,
            method: "GET".to_string(),
            url: "https://example.com/data".to_string(),
            resource_type: "Fetch".to_string(),
            status: Some(200),
            ..NetworkEntry::default()
        });

        assert_eq!(buf.flush_report_console().len(), 1);
        assert_eq!(buf.flush_report_network().len(), 1);
        assert_eq!(buf.flush_action_buffer().len(), 1);
        assert_eq!(buf.flush_console_buffer().len(), 1);
        assert_eq!(buf.flush_network_buffer().len(), 1);
        let (actions, console, network) = buf.flush_timeline_events();
        assert_eq!(actions.len(), 1);
        assert_eq!(console.len(), 1);
        assert_eq!(network.len(), 1);
    }

    // Replay and observability depend on retaining every supported user event plus batched mutations.

    // A closed maximum-z toolbar stays human-visible while preventing page scripts from reaching its controls.

    // A fail-open install flag makes the health loop believe a crashed panel is healthy and never retry.

    // Divergent overlay copies drift apart; one module owns picker, annotate and the z-index ladder.

    // A registry emptied by times-expiry once left Fetch.enable installed on every tab,
    // stalling all traffic and driving pages into reload loops.

    // Persistent profiles and explicit ownership transitions keep browser state reusable across chat attachment.
}
