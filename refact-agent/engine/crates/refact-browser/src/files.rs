use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use headless_chrome::browser::transport::Transport;
use headless_chrome::protocol::cdp::types::Event;
use std::time::{Duration, Instant};

use headless_chrome::Tab;
use headless_chrome::protocol::cdp::DOM;
use refact_integrations::browser_models::{DownloadInfo, DownloadState, UploadInfo};
use refact_privacy::builtin::user_files_changed;
use serde_json::{Value, json};

use crate::{ElementHandle, WorldManager};

const CANCELED_REASON: &str = "canceled";

thread_local! { static DOWNLOAD_SESSION_LOSSES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) }; }

/// Closures of the download monitor's own CDP session seen on this thread. That session is
/// separate from the tab's, so callers count its loss as a transport failure of their own.
pub fn download_session_losses_on_this_thread() -> u64 {
    DOWNLOAD_SESSION_LOSSES.with(std::cell::Cell::get)
}
const DOWNLOAD_POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, PartialEq, Eq)]
struct InputMetadata {
    tag: String,
    input_type: String,
    multiple: bool,
    webkitdirectory: bool,
}

pub fn set_input_files(
    tab: &Tab,
    world: &WorldManager,
    handle: &ElementHandle,
    paths: &[String],
    source: &str,
) -> Result<UploadInfo, String> {
    let target = world
        .call_function_handle_on(
            tab,
            handle,
            "function() { return this instanceof HTMLLabelElement ? this.control : this; }",
        )
        .map_err(|error| error.to_string())?;
    let result = input_metadata(tab, world, &target).and_then(|metadata| {
        let files = validate_input_paths(&metadata, paths)?;
        if files.is_empty() {
            clear_input_files(tab, world, &target)?;
        } else {
            tab.call_method(DOM::SetFileInputFiles {
                files: files.clone(),
                node_id: None,
                backend_node_id: None,
                object_id: Some(target.object_id.clone()),
            })
            .map_err(|error| format!("Failed to set input files: {error}"))?;
        }
        Ok(UploadInfo {
            paths: files.iter().map(|path| mask_text(path)).collect(),
            source: source.to_string(),
            in_memory_payloads: false,
        })
    });
    let _ = world.release_handle(tab, &target);
    result
}

const CLEAR_INPUT_FILES: &str = "function() { this.files = new DataTransfer().files; this.dispatchEvent(new Event('input', { bubbles: true, composed: true })); this.dispatchEvent(new Event('change', { bubbles: true })); return this.files.length; }";

fn clear_input_files(
    tab: &Tab,
    world: &WorldManager,
    handle: &ElementHandle,
) -> Result<(), String> {
    let remaining = world
        .call_function_on(tab, handle, CLEAR_INPUT_FILES, Vec::new())
        .map_err(|error| format!("Failed to clear input files: {error}"))?;
    match remaining.as_u64() {
        Some(0) => Ok(()),
        _ => Err(format!(
            "Failed to clear input files: {remaining} file(s) are still selected"
        )),
    }
}

fn input_metadata(
    tab: &Tab,
    world: &WorldManager,
    handle: &ElementHandle,
) -> Result<InputMetadata, String> {
    let value = world
        .call_function_on(
            tab,
            handle,
            "function() { return { tag: this.tagName ? this.tagName.toLowerCase() : '', input_type: this.type || '', multiple: !!this.multiple, webkitdirectory: !!this.webkitdirectory }; }",
            Vec::new(),
        )
        .map_err(|error| error.to_string())?;
    serde_json::from_value::<InputMetadataWire>(value)
        .map(InputMetadata::from)
        .map_err(|error| format!("Failed to inspect file input: {error}"))
}

#[derive(serde::Deserialize)]
struct InputMetadataWire {
    tag: String,
    input_type: String,
    multiple: bool,
    webkitdirectory: bool,
}

impl From<InputMetadataWire> for InputMetadata {
    fn from(value: InputMetadataWire) -> Self {
        Self {
            tag: value.tag,
            input_type: value.input_type,
            multiple: value.multiple,
            webkitdirectory: value.webkitdirectory,
        }
    }
}

fn validate_input_paths(metadata: &InputMetadata, paths: &[String]) -> Result<Vec<String>, String> {
    if metadata.tag != "input" || metadata.input_type != "file" {
        return Err(format!(
            "set_input_files requires <input type=\"file\">, found <{}{}>",
            metadata.tag,
            if metadata.input_type.is_empty() {
                String::new()
            } else {
                format!(" type=\"{}\"", metadata.input_type)
            }
        ));
    }
    if paths.len() > 1 && !metadata.multiple && !metadata.webkitdirectory {
        return Err("File input does not accept multiple files".to_string());
    }
    let mut canonical = Vec::with_capacity(paths.len());
    for path in paths {
        let path = Path::new(path);
        let value = path
            .canonicalize()
            .map_err(|_| format!("Upload path does not exist: {}", path.display()))?;
        if metadata.webkitdirectory {
            if paths.len() != 1 || !value.is_dir() {
                return Err("Directory upload requires exactly one directory path".to_string());
            }
        } else if !value.is_file() {
            return Err(format!("Upload path is not a file: {}", value.display()));
        }
        canonical.push(value.to_string_lossy().into_owned());
    }
    Ok(canonical)
}

/// An agent's armed chooser: only a chooser that opens on its tab within the window claims it.
struct Armed {
    tab_id: String,
    at: Instant,
    paths: Vec<String>,
}

const ARM_WINDOW: Duration = Duration::from_secs(10);

/// Who a report entry belongs to: the batch's tab and, when known, its chat.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ReportScope {
    tab_id: String,
    chat_id: Option<String>,
}

#[derive(Default)]
struct FileChooserState {
    armed: Option<Armed>,
    pending: Option<(u32, bool, Vec<String>, crate::shell::oopif::FrameRoute)>,
    uploads: Vec<(ReportScope, UploadInfo)>,
}

/// A download belongs to the batch's tab and chats; without the browser shell neither is
/// known and every report sees it.
fn in_report_scope(
    requested_tab: Option<&str>,
    requested_chat: Option<&str>,
    recorded_tab: Option<&str>,
    recorded_chats: &[String],
) -> bool {
    (recorded_tab.is_none() || recorded_tab == requested_tab)
        && (recorded_chats.is_empty()
            || requested_chat.is_some_and(|chat| recorded_chats.iter().any(|id| id == chat)))
}

#[derive(Default)]
pub struct FileChooserManager {
    state: Mutex<FileChooserState>,
}

impl FileChooserManager {
    pub fn arm(&self, tab_id: &str, paths: &[String]) -> Result<(), String> {
        self.arm_at(tab_id, paths, Instant::now())
    }

    fn arm_at(&self, tab_id: &str, paths: &[String], now: Instant) -> Result<(), String> {
        let files = canonical_files(paths)?;
        let mut state = self.state.lock().unwrap();
        if state
            .armed
            .as_ref()
            .is_some_and(|armed| now <= armed.at + ARM_WINDOW)
        {
            return Err("A file chooser is already armed".to_string());
        }
        state.armed = Some(Armed {
            tab_id: tab_id.to_string(),
            at: now,
            paths: files,
        });
        Ok(())
    }

    pub fn is_armed(&self) -> bool {
        self.state.lock().unwrap().armed.is_some()
    }

    /// Claims a chooser for the agent when it armed one for this tab moments ago; any other
    /// chooser belongs to the user.
    pub fn opened(&self, tab_id: &str, backend_node_id: Option<u32>, multiple: bool) -> bool {
        self.opened_in(tab_id, backend_node_id, multiple, Default::default())
    }

    pub(crate) fn opened_in(
        &self,
        tab_id: &str,
        backend_node_id: Option<u32>,
        multiple: bool,
        route: crate::shell::oopif::FrameRoute,
    ) -> bool {
        self.opened_with_route_at(tab_id, backend_node_id, multiple, route, Instant::now())
    }

    #[cfg(test)]
    fn opened_at(
        &self,
        tab_id: &str,
        backend_node_id: Option<u32>,
        multiple: bool,
        now: Instant,
    ) -> bool {
        self.opened_with_route_at(tab_id, backend_node_id, multiple, Default::default(), now)
    }

    fn opened_with_route_at(
        &self,
        tab_id: &str,
        backend_node_id: Option<u32>,
        multiple: bool,
        route: crate::shell::oopif::FrameRoute,
        now: Instant,
    ) -> bool {
        let mut state = self.state.lock().unwrap();
        let Some(armed) = state.armed.as_ref() else {
            return false;
        };
        if armed.tab_id != tab_id {
            return false;
        }
        if now > armed.at + ARM_WINDOW {
            state.armed = None;
            return false;
        }
        let Some(backend_node_id) = backend_node_id else {
            return false;
        };
        let paths = state
            .armed
            .take()
            .map(|armed| armed.paths)
            .unwrap_or_default();
        state.pending = Some((backend_node_id, multiple, paths, route));
        true
    }

    pub fn complete(
        &self,
        tab: &Tab,
        chat_id: Option<&str>,
        timeout: Duration,
    ) -> Result<UploadInfo, String> {
        let deadline = Instant::now() + timeout;
        let (backend_node_id, multiple, paths, route) = loop {
            if let Some(pending) = self.state.lock().unwrap().pending.take() {
                break pending;
            }
            if Instant::now() >= deadline {
                self.state.lock().unwrap().armed = None;
                return Err("Timed out waiting for file chooser".to_string());
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        if paths.len() > 1 && !multiple {
            return Err("File chooser does not accept multiple files".to_string());
        }
        route
            .call(
                tab,
                DOM::SetFileInputFiles {
                    files: paths.clone(),
                    node_id: None,
                    backend_node_id: Some(backend_node_id),
                    object_id: None,
                },
            )
            .map_err(|error| format!("Failed to set file chooser files: {error}"))?;
        let upload = UploadInfo {
            paths: paths.iter().map(|path| mask_text(path)).collect(),
            source: "file_chooser".to_string(),
            in_memory_payloads: false,
        };
        self.record_for(tab.get_target_id(), chat_id, upload.clone());
        Ok(upload)
    }

    /// The uploads the batch made on its tab; other tabs' and other chats' uploads stay for
    /// their own reports.
    pub fn take_uploads_for(&self, tab_id: Option<&str>, chat_id: Option<&str>) -> Vec<UploadInfo> {
        let mut state = self.state.lock().unwrap();
        let (taken, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut state.uploads)
            .into_iter()
            .partition(|(scope, _)| {
                Some(scope.tab_id.as_str()) == tab_id && scope.chat_id.as_deref() == chat_id
            });
        state.uploads = kept;
        taken.into_iter().map(|(_, upload)| upload).collect()
    }

    /// Batch end: an arm the batch did not use expires with it.
    pub fn end_batch(&self, tab_id: Option<&str>, chat_id: Option<&str>) -> Vec<UploadInfo> {
        self.disarm();
        self.take_uploads_for(tab_id, chat_id)
    }

    pub fn record_for(&self, tab_id: &str, chat_id: Option<&str>, upload: UploadInfo) {
        self.state.lock().unwrap().uploads.push((
            ReportScope {
                tab_id: tab_id.to_string(),
                chat_id: chat_id.map(str::to_string),
            },
            upload,
        ));
    }

    pub fn disarm(&self) {
        let mut state = self.state.lock().unwrap();
        state.armed = None;
        state.pending = None;
    }
}

fn canonical_files(paths: &[String]) -> Result<Vec<String>, String> {
    let metadata = InputMetadata {
        tag: "input".to_string(),
        input_type: "file".to_string(),
        multiple: true,
        webkitdirectory: false,
    };
    validate_input_paths(&metadata, paths)
}

#[derive(Debug, Clone)]
struct TrackedDownload {
    sequence: u64,
    info: DownloadInfo,
    reported: bool,
    user: bool,
    tab_id: Option<String>,
    chats: Vec<String>,
}

const RETAINED_TERMINAL_DOWNLOADS: usize = 50;

#[derive(Default)]
struct DownloadTrackerState {
    sequence: u64,
    downloads: Vec<TrackedDownload>,
    indexes: HashMap<String, usize>,
}

impl DownloadTrackerState {
    fn prune_terminal(&mut self) {
        let terminal = self
            .downloads
            .iter()
            .filter(|download| is_terminal(&download.info.state))
            .count();
        if terminal <= RETAINED_TERMINAL_DOWNLOADS {
            return;
        }
        let mut droppable = terminal - RETAINED_TERMINAL_DOWNLOADS;
        self.downloads.retain(|download| {
            if droppable == 0 || !is_terminal(&download.info.state) {
                return true;
            }
            droppable -= 1;
            false
        });
        self.indexes = self
            .downloads
            .iter()
            .enumerate()
            .map(|(index, download)| (download.info.guid.clone(), index))
            .collect();
    }
}

fn is_terminal(state: &DownloadState) -> bool {
    matches!(state, DownloadState::Completed | DownloadState::Canceled)
}

#[derive(Default)]
pub struct DownloadTracker {
    state: Mutex<DownloadTrackerState>,
}

impl DownloadTracker {
    pub fn cursor(&self) -> u64 {
        self.state.lock().unwrap().sequence
    }

    pub fn begin(
        &self,
        guid: String,
        url: String,
        frame_id: String,
        suggested_filename: String,
        local_path: String,
    ) {
        let mut state = self.state.lock().unwrap();
        state.prune_terminal();
        state.sequence += 1;
        let sequence = state.sequence;
        let index = state.downloads.len();
        state.indexes.insert(guid.clone(), index);
        state.downloads.push(TrackedDownload {
            sequence,
            info: DownloadInfo {
                guid,
                url: mask_text(&url),
                frame_id,
                suggested_filename: mask_text(&suggested_filename),
                local_path,
                received_bytes: 0,
                total_bytes: 0,
                state: DownloadState::InProgress,
                failure_reason: None,
            },
            reported: false,
            user: false,
            tab_id: None,
            chats: Vec::new(),
        });
    }

    /// The browser shell decides at `downloadWillBegin` whose download it is; a user's
    /// download never reaches an agent report or wait.
    pub fn attribute(&self, guid: &str, agent: bool, tab_id: Option<&str>, chats: Vec<String>) {
        let mut tracker = self.state.lock().unwrap();
        let Some(index) = tracker.indexes.get(guid).copied() else {
            return;
        };
        let download = &mut tracker.downloads[index];
        download.user = !agent;
        download.tab_id = tab_id.map(str::to_string);
        download.chats = chats;
    }

    pub fn progress(
        &self,
        guid: &str,
        received_bytes: u64,
        total_bytes: u64,
        state: DownloadState,
    ) {
        let mut tracker = self.state.lock().unwrap();
        let Some(index) = tracker.indexes.get(guid).copied() else {
            return;
        };
        let download = &mut tracker.downloads[index].info;
        let already_canceled = download.state == DownloadState::Canceled;
        download.received_bytes = received_bytes;
        download.total_bytes = total_bytes;
        match state {
            DownloadState::Canceled => {
                download
                    .failure_reason
                    .get_or_insert_with(|| CANCELED_REASON.to_string());
            }
            DownloadState::InProgress if already_canceled => return,
            _ => download.failure_reason = None,
        }
        let terminal = is_terminal(&state);
        download.state = state;
        if terminal {
            tracker.prune_terminal();
        }
    }

    fn is_agent(&self, guid: &str) -> bool {
        let state = self.state.lock().unwrap();
        state
            .indexes
            .get(guid)
            .is_some_and(|&index| !state.downloads[index].user)
    }

    fn received_bytes(&self, guid: &str) -> Option<u64> {
        let state = self.state.lock().unwrap();
        state
            .indexes
            .get(guid)
            .map(|&index| state.downloads[index].info.received_bytes)
    }

    pub fn latest_active(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap()
            .downloads
            .iter()
            .rev()
            .find(|download| !download.user && download.info.state == DownloadState::InProgress)
            .map(|download| download.info.guid.clone())
    }

    #[cfg(test)]
    fn mark_canceled(&self, guid: &str, reason: &str) -> Option<DownloadInfo> {
        let mut tracker = self.state.lock().unwrap();
        let index = tracker.indexes.get(guid).copied()?;
        let download = &mut tracker.downloads[index].info;
        download.state = DownloadState::Canceled;
        download.failure_reason = Some(reason.to_string());
        Some(download.clone())
    }

    pub fn completed_after(&self, cursor: u64) -> Option<DownloadInfo> {
        self.state
            .lock()
            .unwrap()
            .downloads
            .iter()
            .find(|download| {
                !download.user && download.sequence > cursor && is_terminal(&download.info.state)
            })
            .map(|download| download.info.clone())
    }

    pub fn take_report(&self) -> Vec<DownloadInfo> {
        self.take_matching(|_| true)
    }

    pub fn take_report_for(
        &self,
        tab_id: Option<&str>,
        chat_id: Option<&str>,
    ) -> Vec<DownloadInfo> {
        self.take_matching(|download| {
            in_report_scope(tab_id, chat_id, download.tab_id.as_deref(), &download.chats)
        })
    }

    fn take_matching(&self, scope: impl Fn(&TrackedDownload) -> bool) -> Vec<DownloadInfo> {
        let mut state = self.state.lock().unwrap();
        let downloads = state
            .downloads
            .iter_mut()
            .filter_map(|download| {
                if download.reported
                    || download.user
                    || !is_terminal(&download.info.state)
                    || !scope(download)
                {
                    return None;
                }
                download.reported = true;
                Some(download.info.clone())
            })
            .collect();
        downloads
    }

    fn update(&self, info: DownloadInfo) {
        let mut state = self.state.lock().unwrap();
        if let Some(index) = state.indexes.get(&info.guid).copied() {
            state.downloads[index].info = info;
        }
    }
}

type ShellObserver = dyn Fn(&Event) + Send + Sync;

#[derive(Clone)]
pub struct DownloadCanceller(std::sync::Weak<Transport>);

impl DownloadCanceller {
    pub fn cancel(&self, guid: &str) -> Result<(), String> {
        let transport = self
            .0
            .upgrade()
            .ok_or_else(|| "the browser's download session has closed".to_string())?;
        transport
            .call_method_json("Browser.cancelDownload", json!({"guid": guid}), None)
            .map(|_| ())
            .map_err(|error| format!("Download CDP command failed: {error}"))
    }
}

pub struct DownloadMonitor {
    transport: Arc<Transport>,
    events: Mutex<Receiver<Event>>,
    shell_observer: std::sync::OnceLock<Arc<ShellObserver>>,
    tracker: DownloadTracker,
    directory: PathBuf,
    incoming: std::sync::OnceLock<PathBuf>,
}

impl DownloadMonitor {
    pub fn connect(ws_url: &str, directory: PathBuf) -> Result<Self, String> {
        std::fs::create_dir_all(&directory)
            .map_err(|error| format!("Failed to create downloads directory: {error}"))?;
        let url = url::Url::parse(ws_url)
            .map_err(|error| format!("Invalid download CDP URL: {error}"))?;
        let transport = Arc::new(
            Transport::new(url, None, Duration::from_secs(86_400), None)
                .map_err(|error| format!("Failed to connect download CDP session: {error}"))?,
        );
        let events = Mutex::new(transport.listen_to_browser_events());
        Ok(Self {
            transport,
            events,
            shell_observer: std::sync::OnceLock::new(),
            tracker: DownloadTracker::default(),
            directory,
            incoming: std::sync::OnceLock::new(),
        })
    }

    pub(crate) fn install_shell_observer(&self, observer: Arc<ShellObserver>) {
        let _ = self.shell_observer.set(observer);
    }

    /// Chrome writes every download of the runtime into `dir`, which agents never read; an
    /// agent's download moves to the agent's directory as it completes.
    pub(crate) fn use_incoming(&self, dir: PathBuf) {
        if let Err(error) = crate::shell::uploads::private_dir(&dir) {
            tracing::warn!("Could not prepare the private downloads directory: {error}");
        }
        let _ = self.incoming.set(dir);
    }

    pub(crate) fn attribute(
        &self,
        guid: &str,
        agent: bool,
        tab_id: Option<&str>,
        chats: Vec<String>,
    ) {
        self.tracker.attribute(guid, agent, tab_id, chats);
    }

    /// Where Chrome writes the download while it runs.
    pub(crate) fn download_path(&self, guid: &str) -> PathBuf {
        self.incoming.get().unwrap_or(&self.directory).join(guid)
    }

    /// Where an agent's download is once it completed.
    pub(crate) fn agent_path(&self, guid: &str) -> PathBuf {
        self.directory.join(guid)
    }

    /// Cancels downloads by Chrome guid without the runtime: the handle neither needs the
    /// runtime lock nor keeps this monitor's session alive.
    pub(crate) fn canceller(&self) -> DownloadCanceller {
        DownloadCanceller(Arc::downgrade(&self.transport))
    }

    pub(crate) fn drain_shell_events(&self) {
        self.drain_events();
    }

    pub(crate) fn refresh_shell_discovery(&self) -> Result<(), String> {
        let _deadline = headless_chrome::browser::transport::CommandDeadlineGuard::local(
            Instant::now() + Duration::from_millis(500),
        );
        self.send_command("Target.setDiscoverTargets", json!({"discover": false}))?;
        self.send_command("Target.setDiscoverTargets", json!({"discover": true}))
    }

    pub fn configure_context(&self, browser_context_id: Option<&str>) -> Result<(), String> {
        let configure = |context_id: Option<&str>| {
            let mut params = json!({
                "behavior": "allowAndName",
                "downloadPath": self.incoming.get().unwrap_or(&self.directory).to_string_lossy(),
                "eventsEnabled": true
            });
            if let Some(context_id) = context_id {
                params["browserContextId"] = Value::String(context_id.to_string());
            }
            self.send_command("Browser.setDownloadBehavior", params)
        };
        match configure(browser_context_id) {
            Err(error)
                if browser_context_id.is_some()
                    && error.contains("Failed to find browser context") =>
            {
                configure(None)
            }
            result => result,
        }
    }

    fn send_command(&self, method: &str, params: Value) -> Result<(), String> {
        self.transport
            .call_method_json(method, params, None)
            .map(|_| ())
            .map_err(|error| format!("Download CDP command failed: {error}"))
    }

    // A command never borrows this receiver or its lock. Only event consumers
    // serialize, and draining is capped so an event flood cannot starve callers.
    fn drain_events(&self) {
        if let Ok(events) = self.events.try_lock() {
            for _ in 0..256 {
                match events.try_recv() {
                    Ok(event) => self.dispatch_event(&event),
                    Err(_) => break,
                }
            }
        }
    }

    fn dispatch_event(&self, event: &Event) {
        self.handle_typed_event(event);
        if let Some(observer) = self.shell_observer.get() {
            observer(event);
        }
    }

    fn handle_typed_event(&self, event: &Event) {
        let (method, params) = match event {
            Event::BrowserDownloadWillBegin(event) => (
                "Browser.downloadWillBegin",
                serde_json::to_value(&event.params),
            ),
            Event::BrowserDownloadProgress(event) => (
                "Browser.downloadProgress",
                serde_json::to_value(&event.params),
            ),
            _ => return,
        };
        if let Ok(params) = params {
            self.handle_event(&json!({"method": method, "params": params}));
        }
    }

    pub fn cursor(&self) -> u64 {
        self.drain_events();
        self.tracker.cursor()
    }

    pub fn cancel_download(&self, id: Option<&str>) -> Result<DownloadInfo, String> {
        self.drain_events();
        let guid = match id {
            Some(id) => id.to_string(),
            None => self
                .tracker
                .latest_active()
                .ok_or_else(|| "No download is in progress".to_string())?,
        };
        let completed = || format!("download {guid} already completed; nothing to cancel");
        {
            let state = self.tracker.state.lock().unwrap();
            let tracked = state
                .indexes
                .get(&guid)
                .map(|&index| &state.downloads[index]);
            if tracked.is_some_and(|download| download.user) {
                return Err(format!("Unknown download id {guid}"));
            }
            if tracked.is_some_and(|download| download.info.state == DownloadState::Completed) {
                return Err(completed());
            }
        }
        let result = self.send_command("Browser.cancelDownload", json!({"guid": guid}));
        self.drain_events();
        let mut state = self.tracker.state.lock().unwrap();
        let Some(&index) = state.indexes.get(&guid) else {
            result?;
            return Err(format!("Unknown download id {guid}"));
        };
        let download = &mut state.downloads[index].info;
        if download.state == DownloadState::Completed {
            return Err(completed());
        }
        result?;
        download.state = DownloadState::Canceled;
        download.failure_reason = Some(CANCELED_REASON.to_string());
        Ok(download.clone())
    }

    pub fn wait_for_download(
        &self,
        cursor: u64,
        timeout: Duration,
        save_as: Option<&str>,
    ) -> Result<DownloadInfo, String> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(download) = self.tracker.completed_after(cursor) {
                if download.state == DownloadState::Canceled {
                    return Ok(download);
                }
                return self.finish_download(download, save_as);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(format!(
                    "Timed out waiting for download after {}ms",
                    timeout.as_millis()
                ));
            }
            match self.events.try_lock() {
                Ok(events) => match events.recv_timeout(remaining.min(DOWNLOAD_POLL_INTERVAL)) {
                    Ok(event) => self.dispatch_event(&event),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => {
                        DOWNLOAD_SESSION_LOSSES
                            .with(|losses| losses.set(losses.get().saturating_add(1)));
                        return Err("Download CDP session closed".into());
                    }
                },
                Err(std::sync::TryLockError::WouldBlock) => {
                    std::thread::sleep(remaining.min(Duration::from_millis(5)))
                }
                Err(_) => return Err("Download event receiver poisoned".into()),
            }
        }
    }

    fn handle_event(&self, value: &Value) {
        let Some(method) = value.get("method").and_then(Value::as_str) else {
            return;
        };
        let params = value.get("params").cloned().unwrap_or(Value::Null);
        match method {
            "Browser.downloadWillBegin" => {
                let guid = string_field(&params, "guid");
                let shell = self.shell_observer.get().is_some() || self.incoming.get().is_some();
                if self.incoming.get().is_some() {
                    user_files_changed();
                }
                self.tracker.begin(
                    guid.clone(),
                    string_field(&params, "url"),
                    string_field(&params, "frameId"),
                    string_field(&params, "suggestedFilename"),
                    self.agent_path(&guid).to_string_lossy().into_owned(),
                );
                if shell {
                    self.tracker.attribute(&guid, false, None, Vec::new());
                }
            }
            "Browser.downloadProgress" => {
                let guid = string_field(&params, "guid");
                let state = match params.get("state").and_then(Value::as_str) {
                    Some("completed") => DownloadState::Completed,
                    Some("canceled") => DownloadState::Canceled,
                    _ => DownloadState::InProgress,
                };
                if let Some(incoming) = self.incoming.get() {
                    self.settle_incoming(incoming, &guid, &state);
                }
                self.tracker.progress(
                    &guid,
                    number_field(&params, "receivedBytes"),
                    number_field(&params, "totalBytes"),
                    state,
                );
            }
            _ => {}
        }
    }

    /// Runs before the tracker learns the progress, so an agent never sees its download
    /// completed before the file is in the agent's directory.
    fn settle_incoming(&self, incoming: &Path, guid: &str, state: &DownloadState) {
        let source = incoming.join(guid);
        match state {
            DownloadState::InProgress => {
                if self.tracker.received_bytes(guid) == Some(0) {
                    user_files_changed();
                }
            }
            DownloadState::Completed if source.exists() && self.tracker.is_agent(guid) => {
                let target = self.agent_path(guid);
                let moved = std::fs::rename(&source, &target).is_ok()
                    || std::fs::copy(&source, &target)
                        .map(|_| {
                            let _ = std::fs::remove_file(&source);
                        })
                        .is_ok();
                if !moved {
                    tracing::warn!(
                        "Could not move the agent's download {guid} out of the private directory"
                    );
                }
                user_files_changed();
            }
            DownloadState::Completed => {}
            DownloadState::Canceled => {
                let _ = std::fs::remove_file(&source);
                user_files_changed();
            }
        }
    }

    fn finish_download(
        &self,
        mut download: DownloadInfo,
        save_as: Option<&str>,
    ) -> Result<DownloadInfo, String> {
        let source = PathBuf::from(&download.local_path);
        if let Ok(metadata) = source.metadata() {
            download.received_bytes = metadata.len();
            download.total_bytes = download.total_bytes.max(metadata.len());
        }
        if let Some(save_as) = save_as {
            let file_name = Path::new(save_as)
                .file_name()
                .and_then(|value| value.to_str())
                .filter(|value| *value == save_as && !value.is_empty())
                .ok_or_else(|| {
                    "save_as must be a file name inside runtime download storage".to_string()
                })?;
            let target = self.directory.join(file_name);
            std::fs::copy(&source, &target)
                .map_err(|error| format!("Failed to save download as {file_name}: {error}"))?;
            download.local_path = target.to_string_lossy().into_owned();
        }
        self.tracker.update(download.clone());
        Ok(download)
    }

    pub fn take_report_for(
        &self,
        tab_id: Option<&str>,
        chat_id: Option<&str>,
    ) -> Vec<DownloadInfo> {
        self.drain_events();
        self.tracker.take_report_for(tab_id, chat_id)
    }
}

fn string_field(value: &Value, name: &str) -> String {
    value
        .get(name)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn number_field(value: &Value, name: &str) -> u64 {
    value
        .get(name)
        .and_then(Value::as_f64)
        .unwrap_or(0.0)
        .max(0.0) as u64
}

fn mask_text(value: &str) -> String {
    refact_core::string_utils::redact_sensitive(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use tempfile::tempdir;

    fn mock_monitor(
        script: impl FnOnce(tungstenite::WebSocket<std::net::TcpStream>) + Send + 'static,
    ) -> (
        DownloadMonitor,
        tempfile::TempDir,
        std::thread::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!(
            "ws://{}/devtools/browser/test",
            listener.local_addr().unwrap()
        );
        let peer = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            script(tungstenite::accept(stream).unwrap());
        });
        let dir = tempdir().unwrap();
        (
            DownloadMonitor::connect(&url, dir.path().join("downloads")).unwrap(),
            dir,
            peer,
        )
    }

    fn read_call(ws: &mut tungstenite::WebSocket<std::net::TcpStream>) -> Value {
        serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap()
    }
    fn send(ws: &mut tungstenite::WebSocket<std::net::TcpStream>, value: Value) {
        ws.send(tungstenite::Message::text(value.to_string()))
            .unwrap();
    }

    #[test]
    fn a_closed_download_session_counts_as_a_transport_loss() {
        let (monitor, _dir, peer) = mock_monitor(|mut ws| {
            std::thread::sleep(Duration::from_millis(100));
            let _ = ws.close(None);
            let _ = ws.flush();
        });
        peer.join().unwrap();
        let before = download_session_losses_on_this_thread();
        let error = monitor
            .wait_for_download(0, Duration::from_secs(3), None)
            .unwrap_err();
        assert_eq!(error, "Download CDP session closed");
        assert_eq!(download_session_losses_on_this_thread(), before + 1);
        std::thread::scope(|scope| {
            scope
                .spawn(|| assert_eq!(download_session_losses_on_this_thread(), 0))
                .join()
                .unwrap();
        });
    }

    #[test]
    fn a_download_wait_timeout_on_a_live_session_is_not_a_transport_loss() {
        let (monitor, _dir, peer) = mock_monitor(|mut ws| {
            let _ = ws.read();
        });
        let before = download_session_losses_on_this_thread();
        let error = monitor
            .wait_for_download(0, Duration::from_millis(100), None)
            .unwrap_err();
        assert!(error.contains("Timed out waiting"), "{error}");
        assert_eq!(download_session_losses_on_this_thread(), before);
        drop(monitor);
        peer.join().unwrap();
    }

    #[test]
    fn download_monitor_configures_events_and_cancels_during_wait_without_stealing_reply() {
        let (monitor, _dir, peer) = mock_monitor(|mut ws| {
            let configure = read_call(&mut ws);
            assert_eq!(configure["method"], "Browser.setDownloadBehavior");
            assert_eq!(configure["params"]["browserContextId"], "context");
            send(
                &mut ws,
                json!({"method":"Browser.downloadWillBegin", "params":{
                "guid":"download", "url":"https://example.test/file", "frameId":"frame", "suggestedFilename":"file.bin"}}),
            );
            send(&mut ws, json!({"id":configure["id"], "result":{}}));
            let cancel = read_call(&mut ws);
            assert_eq!(cancel["method"], "Browser.cancelDownload");
            assert_eq!(cancel["params"]["guid"], "download");
            send(
                &mut ws,
                json!({"method":"Browser.downloadProgress", "params":{
                "guid":"download", "receivedBytes":3, "totalBytes":9, "state":"canceled"}}),
            );
            send(&mut ws, json!({"id":cancel["id"], "result":{}}));
            let _ = ws.read();
        });
        monitor.configure_context(Some("context")).unwrap();
        std::thread::scope(|scope| {
            let waiting =
                scope.spawn(|| monitor.wait_for_download(0, Duration::from_secs(2), None));
            assert_eq!(
                monitor.cancel_download(Some("download")).unwrap().state,
                DownloadState::Canceled
            );
            assert_eq!(
                waiting.join().unwrap().unwrap().state,
                DownloadState::Canceled
            );
        });
        drop(monitor);
        peer.join().unwrap();
    }

    #[test]
    fn cancel_download_refuses_completed_download_without_mutating_its_receipt() {
        let (monitor, dir, peer) = mock_monitor(|mut ws| {
            if let Ok(message) = ws.read() {
                let call: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
                send(&mut ws, json!({"id":call["id"],"result":{}}));
            }
        });
        let path = dir.path().join("finished.bin");
        std::fs::write(&path, b"done").unwrap();
        monitor.tracker.begin(
            "finished".into(),
            "https://example.test/file".into(),
            "frame".into(),
            "finished.bin".into(),
            path.to_string_lossy().into_owned(),
        );
        monitor
            .tracker
            .progress("finished", 4, 4, DownloadState::Completed);
        let refusal = monitor.cancel_download(Some("finished"));
        let receipt = monitor.tracker.completed_after(0).unwrap();
        drop(monitor);
        peer.join().unwrap();

        assert_eq!(
            refusal.unwrap_err(),
            "download finished already completed; nothing to cancel"
        );
        assert_eq!(receipt.state, DownloadState::Completed);
        assert_eq!(receipt.received_bytes, 4);
        assert_eq!(receipt.failure_reason, None);
        assert_eq!(std::fs::read(path).unwrap(), b"done");
    }

    #[test]
    fn download_monitor_deadline_is_bounded_and_uncertain_cancel_is_not_replayed() {
        use headless_chrome::browser::transport::CommandDeadlineGuard;
        let (release, released) = std::sync::mpsc::channel();
        let (monitor, _dir, peer) = mock_monitor(move |mut ws| {
            let call = read_call(&mut ws);
            assert_eq!(call["method"], "Browser.cancelDownload");
            released.recv_timeout(Duration::from_secs(3)).unwrap();
            send(&mut ws, json!({"id":call["id"], "result":{}}));
            let next = read_call(&mut ws);
            assert_eq!(
                next["method"], "Browser.setDownloadBehavior",
                "uncertain cancel replayed"
            );
            send(&mut ws, json!({"id":next["id"], "result":{}}));
            let _ = ws.read();
        });
        let started = Instant::now();
        let guard = CommandDeadlineGuard::new(started + Duration::from_millis(100));
        let error = monitor.cancel_download(Some("download")).unwrap_err();
        drop(guard);
        assert!(
            error.contains("deadline exceeded") && error.contains("effect_unknown=true"),
            "{error}"
        );
        assert!(started.elapsed() < Duration::from_secs(1));
        release.send(()).unwrap();
        monitor.configure_context(None).unwrap();
        let started = Instant::now();
        assert!(monitor
            .wait_for_download(0, Duration::from_millis(100), None)
            .unwrap_err()
            .contains("Timed out waiting"));
        assert!(started.elapsed() < Duration::from_secs(1));
        drop(monitor);
        peer.join().unwrap();
    }

    fn metadata(multiple: bool) -> InputMetadata {
        InputMetadata {
            tag: "input".to_string(),
            input_type: "file".to_string(),
            multiple,
            webkitdirectory: false,
        }
    }

    fn begin_download(tracker: &DownloadTracker, guid: &str) {
        tracker.begin(
            guid.to_string(),
            format!("https://example.test/{guid}"),
            "frame".to_string(),
            format!("{guid}.bin"),
            format!("/tmp/{guid}.bin"),
        );
    }

    fn tracked_guids(tracker: &DownloadTracker) -> Vec<String> {
        tracker
            .state
            .lock()
            .unwrap()
            .downloads
            .iter()
            .map(|download| download.info.guid.clone())
            .collect()
    }

    #[test]
    fn pruning_keeps_active_downloads_and_a_consistent_index_map() {
        let tracker = DownloadTracker::default();
        begin_download(&tracker, "still-running");
        for index in 0..(RETAINED_TERMINAL_DOWNLOADS + 5) {
            let guid = format!("done-{index}");
            begin_download(&tracker, &guid);
            tracker.progress(&guid, 1, 1, DownloadState::Completed);
        }
        let retained = tracked_guids(&tracker);
        assert!(retained.contains(&"still-running".to_string()));
        assert_eq!(tracker.latest_active().as_deref(), Some("still-running"));

        let state = tracker.state.lock().unwrap();
        for (guid, index) in &state.indexes {
            assert_eq!(&state.downloads[*index].info.guid, guid);
        }
        assert_eq!(state.indexes.len(), state.downloads.len());
        drop(state);

        tracker.progress("done-54", 9, 9, DownloadState::Canceled);
        assert_eq!(
            tracker
                .mark_canceled("still-running", "aborted")
                .map(|info| info.guid)
                .as_deref(),
            Some("still-running")
        );
    }

    #[test]
    fn rejects_non_file_input() {
        let mut value = metadata(false);
        value.input_type = "text".to_string();
        assert!(validate_input_paths(&value, &[])
            .unwrap_err()
            .contains("requires <input type=\"file\">"));
    }

    #[test]
    fn rejects_multiple_files_for_single_input() {
        let dir = tempdir().unwrap();
        let first = dir.path().join("one.txt");
        let second = dir.path().join("two.txt");
        std::fs::write(&first, "one").unwrap();
        std::fs::write(&second, "two").unwrap();
        let paths = vec![
            first.to_string_lossy().into_owned(),
            second.to_string_lossy().into_owned(),
        ];
        assert_eq!(
            validate_input_paths(&metadata(false), &paths).unwrap_err(),
            "File input does not accept multiple files"
        );
    }

    #[test]
    fn rejects_missing_upload_path() {
        let error =
            validate_input_paths(&metadata(true), &["/missing/refact-upload.txt".to_string()])
                .unwrap_err();
        assert!(error.contains("Upload path does not exist"));
    }

    #[test]
    fn canceled_progress_records_a_failure_reason_and_completion_does_not() {
        let tracker = DownloadTracker::default();
        let cursor = tracker.cursor();
        tracker.begin(
            "a".into(),
            "https://example/a".into(),
            "f".into(),
            "a.txt".into(),
            "/tmp/a".into(),
        );
        tracker.progress("a", 3, 9, DownloadState::InProgress);
        assert!(tracker.completed_after(cursor).is_none());
        tracker.progress("a", 3, 9, DownloadState::Canceled);
        let canceled = tracker.completed_after(cursor).unwrap();
        assert_eq!(canceled.failure_reason.as_deref(), Some(CANCELED_REASON));

        let second = DownloadTracker::default();
        let cursor = second.cursor();
        second.begin(
            "b".into(),
            "https://example/b".into(),
            "f".into(),
            "b.txt".into(),
            "/tmp/b".into(),
        );
        second.progress("b", 9, 9, DownloadState::Completed);
        assert_eq!(second.completed_after(cursor).unwrap().failure_reason, None);
    }

    #[test]
    fn cancel_targets_the_latest_in_progress_download_and_keeps_its_reason() {
        let tracker = DownloadTracker::default();
        assert_eq!(tracker.latest_active(), None);
        tracker.begin(
            "a".into(),
            "https://example/a".into(),
            "f".into(),
            "a.txt".into(),
            "/tmp/a".into(),
        );
        tracker.begin(
            "b".into(),
            "https://example/b".into(),
            "f".into(),
            "b.txt".into(),
            "/tmp/b".into(),
        );
        assert_eq!(tracker.latest_active().as_deref(), Some("b"));

        let canceled = tracker.mark_canceled("b", CANCELED_REASON).unwrap();
        assert_eq!(canceled.state, DownloadState::Canceled);
        assert_eq!(canceled.failure_reason.as_deref(), Some(CANCELED_REASON));
        assert_eq!(tracker.latest_active().as_deref(), Some("a"));
        assert!(tracker.mark_canceled("missing", CANCELED_REASON).is_none());

        tracker.progress("b", 2, 9, DownloadState::Canceled);
        assert_eq!(
            tracker.take_report()[0].failure_reason.as_deref(),
            Some(CANCELED_REASON)
        );
    }

    #[test]
    fn user_downloads_never_reach_agent_reports_or_waits() {
        let tracker = DownloadTracker::default();
        let cursor = tracker.cursor();
        begin_download(&tracker, "agent");
        begin_download(&tracker, "user");
        tracker.attribute("user", false, Some("tab-a"), Vec::new());
        tracker.attribute("agent", true, Some("tab-a"), Vec::new());
        assert_eq!(tracker.latest_active().as_deref(), Some("agent"));
        tracker.progress("user", 1, 1, DownloadState::Completed);
        assert_eq!(tracker.completed_after(cursor), None);
        tracker.progress("agent", 1, 1, DownloadState::Completed);
        assert_eq!(
            tracker
                .completed_after(cursor)
                .map(|download| download.guid)
                .as_deref(),
            Some("agent")
        );
        let reported: Vec<String> = tracker
            .take_report()
            .into_iter()
            .map(|download| download.guid)
            .collect();
        assert_eq!(reported, ["agent"]);
        assert_eq!(tracker.latest_active(), None);
    }

    #[test]
    fn download_reports_are_scoped_to_the_batch_tab_and_chat() {
        let tracker = DownloadTracker::default();
        let chats = |ids: &[&str]| ids.iter().map(|id| id.to_string()).collect::<Vec<_>>();
        for (guid, tab, owners) in [
            ("a", Some("tab-a"), chats(&["chat-a"])),
            ("b", Some("tab-a"), chats(&["chat-b"])),
            ("both", Some("tab-a"), chats(&["chat-a", "chat-b"])),
            ("other-tab", Some("tab-b"), chats(&["chat-a"])),
            ("unscoped", None, Vec::new()),
        ] {
            begin_download(&tracker, guid);
            tracker.attribute(guid, true, tab, owners);
            tracker.progress(guid, 1, 1, DownloadState::Completed);
        }
        let guids = |downloads: Vec<DownloadInfo>| {
            downloads
                .into_iter()
                .map(|download| download.guid)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            guids(tracker.take_report_for(Some("tab-a"), Some("chat-a"))),
            ["a", "both", "unscoped"]
        );
        assert!(guids(tracker.take_report_for(Some("tab-a"), None)).is_empty());
        assert_eq!(
            guids(tracker.take_report_for(Some("tab-a"), Some("chat-b"))),
            ["b"]
        );
        assert_eq!(
            guids(tracker.take_report_for(Some("tab-b"), Some("chat-a"))),
            ["other-tab"]
        );
    }

    #[test]
    fn upload_reports_are_scoped_to_the_batch_tab_and_chat() {
        let manager = FileChooserManager::default();
        let upload = |source: &str| UploadInfo {
            paths: Vec::new(),
            source: source.into(),
            in_memory_payloads: false,
        };
        manager.record_for("tab-a", Some("chat-a"), upload("a"));
        manager.record_for("tab-a", Some("chat-b"), upload("b"));
        manager.record_for("tab-b", Some("chat-a"), upload("other-tab"));
        manager.record_for("tab-a", Some("chat-a"), upload("a2"));
        manager.record_for("tab-a", None, upload("direct"));
        let sources = |uploads: Vec<UploadInfo>| {
            uploads
                .into_iter()
                .map(|upload| upload.source)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            sources(manager.take_uploads_for(Some("tab-a"), Some("chat-b"))),
            ["b"]
        );
        assert_eq!(
            sources(manager.end_batch(Some("tab-a"), Some("chat-a"))),
            ["a", "a2"]
        );
        assert!(sources(manager.take_uploads_for(Some("tab-a"), Some("chat-a"))).is_empty());
        assert!(sources(manager.take_uploads_for(None, Some("chat-a"))).is_empty());
        assert_eq!(
            sources(manager.take_uploads_for(Some("tab-a"), None)),
            ["direct"]
        );
        assert_eq!(
            sources(manager.take_uploads_for(Some("tab-b"), Some("chat-a"))),
            ["other-tab"]
        );
    }

    #[test]
    fn an_arm_is_claimed_only_on_its_tab_within_ten_seconds_of_one_batch() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "a").unwrap();
        let paths = vec![file.to_string_lossy().into_owned()];
        let manager = FileChooserManager::default();
        let start = Instant::now();
        manager.arm_at("tab-a", &paths, start).unwrap();
        assert!(
            !manager.opened_at("tab-b", Some(4), false, start),
            "another tab's chooser is the user's"
        );
        assert!(manager.is_armed());
        assert!(manager.opened_at("tab-a", Some(5), false, start + ARM_WINDOW));
        assert!(!manager.is_armed());
        assert!(
            !manager.opened_at("tab-a", Some(6), false, start + ARM_WINDOW),
            "an arm claims one chooser"
        );
        manager.arm_at("tab-a", &paths, start).unwrap();
        assert!(
            !manager.opened_at(
                "tab-a",
                Some(7),
                false,
                start + ARM_WINDOW + Duration::from_millis(1)
            ),
            "an expired arm claims nothing"
        );
        assert!(!manager.is_armed());
        manager.arm_at("tab-a", &paths, start).unwrap();
        assert_eq!(manager.end_batch(Some("tab-a"), None), Vec::new());
        assert!(!manager.is_armed(), "the batch end drops an unused arm");
        assert!(!manager.opened_at("tab-a", Some(8), false, start));
    }

    #[test]
    fn a_download_the_shell_could_not_attribute_never_reaches_the_agent() {
        let (monitor, _dir, peer) = mock_monitor(|mut ws| {
            send(
                &mut ws,
                json!({"method":"Browser.downloadWillBegin", "params":{
                "guid":"gap", "url":"https://example.test/gap", "frameId":"frame", "suggestedFilename":"gap.bin"}}),
            );
            send(
                &mut ws,
                json!({"method":"Browser.downloadProgress", "params":{
                "guid":"gap", "receivedBytes":3, "totalBytes":3, "state":"completed"}}),
            );
            let _ = ws.read();
        });
        monitor.install_shell_observer(Arc::new(|_| {}));
        let error = monitor
            .wait_for_download(0, Duration::from_millis(300), None)
            .unwrap_err();
        assert!(error.contains("Timed out waiting"), "{error}");
        assert!(monitor.take_report_for(None, None).is_empty());
        assert_eq!(monitor.tracker.latest_active(), None);
        drop(monitor);
        peer.join().unwrap();
    }

    #[test]
    fn downloads_land_in_the_private_directory_and_only_an_agents_moves_to_the_agent_directory() {
        let (resume, resumed) = std::sync::mpsc::channel::<()>();
        let (monitor, dir, peer) = mock_monitor(move |mut ws| {
            let configure = read_call(&mut ws);
            assert_eq!(configure["method"], "Browser.setDownloadBehavior");
            let written = PathBuf::from(configure["params"]["downloadPath"].as_str().unwrap());
            for guid in ["agent", "user"] {
                send(
                    &mut ws,
                    json!({"method":"Browser.downloadWillBegin", "params":{
                    "guid": guid, "url": format!("https://example.test/{guid}"), "frameId":"frame",
                    "suggestedFilename": format!("{guid}.bin")}}),
                );
            }
            send(&mut ws, json!({"id": configure["id"], "result": {}}));
            resumed.recv_timeout(Duration::from_secs(3)).unwrap();
            for guid in ["agent", "user"] {
                std::fs::write(written.join(guid), guid).unwrap();
                send(
                    &mut ws,
                    json!({"method":"Browser.downloadProgress", "params":{
                    "guid": guid, "receivedBytes": guid.len(), "totalBytes": guid.len(),
                    "state":"completed"}}),
                );
            }
            let _ = ws.read();
        });
        let incoming = dir.path().join("refact-shell").join("incoming").join("rt");
        let agent_dir = dir.path().join("downloads");
        monitor.use_incoming(incoming.clone());
        monitor.configure_context(None).unwrap();
        monitor.drain_events();
        monitor.attribute("agent", true, None, Vec::new());
        resume.send(()).unwrap();
        let agent = monitor
            .wait_for_download(0, Duration::from_secs(3), None)
            .unwrap();
        assert_eq!(agent.guid, "agent");
        assert_eq!(PathBuf::from(&agent.local_path), agent_dir.join("agent"));
        assert_eq!(std::fs::read(agent_dir.join("agent")).unwrap(), b"agent");
        assert!(!incoming.join("agent").exists());
        let user_done = || {
            monitor.drain_events();
            let state = monitor.tracker.state.lock().unwrap();
            state
                .indexes
                .get("user")
                .is_some_and(|&index| state.downloads[index].info.state == DownloadState::Completed)
        };
        let deadline = Instant::now() + Duration::from_secs(3);
        while !user_done() {
            assert!(Instant::now() < deadline, "the user's download completes");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            incoming.join("user").is_file() && !agent_dir.join("user").exists(),
            "a user's download stays where only the shell reads it"
        );
        assert_eq!(
            monitor
                .take_report_for(None, None)
                .into_iter()
                .map(|download| download.guid)
                .collect::<Vec<_>>(),
            ["agent"]
        );
        drop(monitor);
        peer.join().unwrap();
    }

    #[test]
    fn the_shell_cancels_through_a_handle_that_does_not_keep_the_session_alive() {
        let (monitor, _dir, peer) = mock_monitor(|mut ws| {
            let call = read_call(&mut ws);
            assert_eq!(call["method"], "Browser.cancelDownload");
            assert_eq!(call["params"]["guid"], "user-guid");
            send(&mut ws, json!({"id": call["id"], "result": {}}));
            let _ = ws.read();
        });
        let canceller = monitor.canceller();
        assert_eq!(canceller.cancel("user-guid"), Ok(()));
        drop(monitor);
        peer.join().unwrap();
        assert_eq!(
            canceller.cancel("user-guid").unwrap_err(),
            "the browser's download session has closed"
        );
    }

    #[test]
    fn the_agent_cannot_cancel_a_users_download() {
        let (monitor, _dir, peer) = mock_monitor(|mut ws| {
            let _ = ws.read();
        });
        monitor.tracker.begin(
            "user".into(),
            "https://example.test/u".into(),
            "frame".into(),
            "u.bin".into(),
            "/tmp/u.bin".into(),
        );
        monitor.attribute("user", false, Some("tab"), Vec::new());
        assert_eq!(
            monitor.cancel_download(Some("user")).unwrap_err(),
            "Unknown download id user"
        );
        assert_eq!(
            monitor.cancel_download(None).unwrap_err(),
            "No download is in progress"
        );
        drop(monitor);
        peer.join().unwrap();
    }
}
