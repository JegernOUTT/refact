//! Human-controlled Browser workspace API over the one shared project browser runtime.
//!
//! The project is always the engine's trusted current project; clients never name a project,
//! chat or profile path. Browser view frames are scoped to bus interests, and no raw browser
//! control endpoint is ever returned.

use std::sync::{atomic::Ordering, Arc};
use std::task::Poll;
use std::time::{Duration, Instant};

use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header, HeaderValue, Response, StatusCode};
use axum::middleware;
use axum::routing::post;
use axum::Router;
use headless_chrome::browser::transport::{
    CommandTimeout, ConnectionClosed, PendingTargetCall, TargetCallPoll,
};
use headless_chrome::protocol::cdp::{types::Method, Input, Page};
use hyper::Body;
use serde::Deserialize;
use tokio::sync::Mutex as AMutex;

use crate::app_state::AppState;
use crate::custom_error::ScratchError;
use crate::http::routers::v1::browser_settings;
use crate::integrations::browser_runtime::project_browser::{
    current_project_scope, ensure_project_runtime, find_project_runtime, pinned_project_scope,
    ProjectBrowserScope,
};
use crate::integrations::browser_runtime::BrowserRuntime;
use refact_browser::changes::{self, BrowserChange};
use refact_browser::tab_gate::{
    gate_use_label, GateUse, InputAcknowledgment, InputHealth, InputReason, InputReply, InputState,
    TabGate, TabGateGuard,
};
use refact_browser::visibility::{LeaseKind, VisibilityLease, ADMISSION_BUDGET};
use refact_browser::{
    KeyEventPayload, KeyEventType, Keyboard, KeyboardDispatch, KeyboardDispatcher, MouseButton,
    MouseEventPayload, MouseEventType, PaneMetrics,
};
use refact_runtime_api::event_bus::browser_payloads::{
    BrowserInputError, BrowserInputHealth, BrowserInputReason, BrowserInputState, BrowserPaneSize,
    BrowserStatusPayload, BrowserTabStatus, BrowserViewportSize,
};

pub(crate) mod frames;

const MAX_BODY_BYTES: usize = 64 * 1024;
const MAX_TEXT_CHARS: usize = 8192;
const MAX_URL_CHARS: usize = 8192;
const MAX_COORD: f64 = 20_000.0;
const MAX_WHEEL_DELTA: f64 = 10_000.0;
const MIN_PANE_SIDE: u32 = 120;
const MAX_PANE_SIDE: u32 = 4096;
const MIN_FRAME_SIDE: u32 = 160;
const UI_LOCK_WAIT: Duration = Duration::from_millis(1500);
const UI_COMMAND_DEADLINE: Duration = Duration::from_secs(20);
const RENDERER_DEADLINE: Duration = Duration::from_secs(3);
const RELEASE_DEADLINE: Duration = Duration::from_secs(1);
const INPUT_BUSY: &str = "the browser did not confirm the input in time; it may have been applied";
const RESIZE_BUSY: &str = "the browser did not confirm the pane size in time; try again";
const START_DEADLINE: Duration = Duration::from_secs(120);
const STATUS_ATTEMPTS: usize = 3;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/browser/project/start", post(handle_start))
        .route("/browser/project/tab", post(handle_tab))
        .route("/browser/project/navigate", post(handle_navigate))
        .route("/browser/project/input", post(handle_input))
        .route("/browser/project/resize", post(handle_resize))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .route_layer(middleware::map_response(no_store))
}

/// Removing the error extension keeps the logging middleware from rebuilding the response,
/// which would drop this header.
async fn no_store(mut response: axum::response::Response) -> axum::response::Response {
    response.extensions_mut().remove::<ScratchError>();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn json_response(status: StatusCode, body: serde_json::Value) -> Response<Body> {
    Response::builder()
        .status(status)
        .header("Content-Type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn fail(status: StatusCode, message: impl Into<String>) -> ScratchError {
    ScratchError::new(status, message.into())
}

fn parse_body<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> Result<T, ScratchError> {
    if bytes.len() > MAX_BODY_BYTES {
        return Err(fail(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request body is too large",
        ));
    }
    let bytes = if bytes.iter().all(u8::is_ascii_whitespace) {
        b"{}".as_slice()
    } else {
        bytes
    };
    serde_json::from_slice(bytes).map_err(|error| {
        fail(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("JSON problem: {error}"),
        )
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyBody {}

/// A daemon-managed worker serves exactly the project root it was started for; editor
/// workspace updates must not move `/p/<project>/…` to another project. Direct workers use
/// the root a fresh chat would bind.
async fn scope(app: &AppState) -> Result<ProjectBrowserScope, ScratchError> {
    let resolved = match pinned_project_scope(app) {
        Some(pinned) => pinned,
        None => current_project_scope(app).await,
    };
    resolved.map_err(|error| {
        tracing::warn!("project browser scope unavailable: {error}");
        fail(
            StatusCode::SERVICE_UNAVAILABLE,
            "project root unavailable; open a project first",
        )
    })
}

type RuntimeArc = Arc<AMutex<BrowserRuntime>>;

fn busy() -> ScratchError {
    fail(
        StatusCode::CONFLICT,
        "the project browser is busy with another operation; try again",
    )
}

async fn lock_runtime(
    runtime: &RuntimeArc,
) -> Result<tokio::sync::MutexGuard<'_, BrowserRuntime>, ScratchError> {
    let guard = tokio::time::timeout(UI_LOCK_WAIT, runtime.lock())
        .await
        .map_err(|_| busy())?;
    if !guard.ownership.is_current_generation() {
        return Err(fail(
            StatusCode::CONFLICT,
            "the project browser was replaced; refresh its status",
        ));
    }
    Ok(guard)
}

fn blocking<T>(f: impl FnOnce() -> T) -> T {
    blocking_within(UI_COMMAND_DEADLINE, f)
}

fn blocking_within<T>(budget: Duration, f: impl FnOnce() -> T) -> T {
    let deadline = Instant::now() + budget;
    tokio::task::block_in_place(|| {
        let _guard = headless_chrome::browser::transport::CommandDeadlineGuard::new(deadline);
        f()
    })
}

fn cdp(error: impl std::fmt::Display) -> ScratchError {
    fail(
        StatusCode::BAD_GATEWAY,
        refact_core::string_utils::redact_sensitive(&error.to_string()),
    )
}

// ---------------------------------------------------------------------------------------
// Pane sizing: a pure UI viewport that never writes the tool-owned `context_state`.
// ---------------------------------------------------------------------------------------

fn tool_override_active(runtime: &BrowserRuntime, tab_id: Option<&str>) -> bool {
    runtime.context_state.viewport.is_some()
        || tab_id.is_some_and(|id| runtime.tab_devices.contains_key(id))
}

fn validate_pane(width: u32, height: u32, dpr: Option<f64>) -> Result<PaneMetrics, String> {
    if !(MIN_PANE_SIDE..=MAX_PANE_SIDE).contains(&width)
        || !(MIN_PANE_SIDE..=MAX_PANE_SIDE).contains(&height)
    {
        return Err(format!(
            "pane size must be between {MIN_PANE_SIDE} and {MAX_PANE_SIDE} CSS pixels per side"
        ));
    }
    if dpr.is_some_and(|dpr| !dpr.is_finite() || !(1.0..=2.0).contains(&dpr)) {
        return Err("device_scale_factor must be finite and between 1 and 2".into());
    }
    Ok(PaneMetrics {
        width,
        height,
        device_scale_factor: dpr,
    })
}

fn apply_pane_viewport(
    tab: &headless_chrome::Tab,
    guard: &TabGateGuard,
    size: PaneMetrics,
) -> Result<(), RendererFailure> {
    let pane_write = guard.begin_pane_write();
    set_pane_metrics(tab, size)?;
    pane_write.acknowledge(size);
    Ok(())
}

fn set_pane_metrics(tab: &headless_chrome::Tab, size: PaneMetrics) -> Result<(), RendererFailure> {
    tab.call_method(
        headless_chrome::protocol::cdp::Emulation::SetDeviceMetricsOverride {
            width: size.width,
            height: size.height,
            device_scale_factor: size.device_scale_factor.unwrap_or(0.0),
            mobile: false,
            scale: None,
            screen_width: None,
            screen_height: None,
            position_x: None,
            position_y: None,
            dont_set_visible_size: None,
            screen_orientation: None,
            viewport: None,
            display_feature: None,
            device_posture: None,
        },
    )
    .map(|_| ())
    .map_err(RendererFailure::from_cdp)
}

async fn sync_admitted_pane(
    app: &AppState,
    scope: &ProjectBrowserScope,
    runtime: &RuntimeArc,
    fence: &TabFence,
    gate: &Arc<TabGate>,
) -> Result<(), ScratchError> {
    const BEFORE: &str = "the pane size was not applied";
    const BEFORE_SUFFIX: &str = "; the pane size was not applied";
    const AFTER: &str = "the pane size may have been applied";
    const AFTER_SUFFIX: &str = "; the pane size may have been applied";
    let tab_id = fence.tab.get_target_id();
    let Ok(guard) = gate.acquire(GateUse::Resize, Instant::now()) else {
        return Ok(());
    };
    fence.validate_scope(app, scope, BEFORE).await?;
    let size = {
        let mut rt = fence.lock(runtime, BEFORE_SUFFIX).await?;
        if !Arc::ptr_eq(gate, &rt.tab_gate(tab_id)) {
            return Err(fence.replaced(BEFORE_SUFFIX));
        }
        let Some(size) = pane_to_apply(&rt, &guard, tab_id) else {
            return Ok(());
        };
        size
    };
    let write = guard.begin_pane_write();
    let applied = blocking_within(RENDERER_DEADLINE, || set_pane_metrics(&fence.tab, size));
    fence.validate_scope(app, scope, AFTER).await?;
    let mut rt = fence.lock(runtime, AFTER_SUFFIX).await?;
    if !Arc::ptr_eq(gate, &rt.tab_gate(tab_id)) {
        return Err(fence.replaced(AFTER_SUFFIX));
    }
    applied.map_err(|failure| renderer_failure_status(failure, &RESIZE_FAILURE))?;
    if !pane_sync_still_pending(
        &rt.pane,
        tab_id,
        size,
        tool_override_active(&rt, Some(tab_id)),
    ) || guard.view().applied_pane.is_some()
    {
        return Err(fail(
            StatusCode::CONFLICT,
            "the pending pane size changed; refresh browser status",
        ));
    }
    rt.pane.keep_tab_size(tab_id, size);
    write.acknowledge(size);
    Ok(())
}

fn pane_sync_still_pending(
    pane: &refact_browser::PaneSizes,
    tab_id: &str,
    size: PaneMetrics,
    tool_override: bool,
) -> bool {
    !tool_override && pane.desired(Some(tab_id)) == Some(size)
}

// ---------------------------------------------------------------------------------------
// Validation helpers
// ---------------------------------------------------------------------------------------

pub fn validate_navigate_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_URL_CHARS {
        return Err("url must be 1..=8192 characters".into());
    }
    if trimmed == "about:blank" {
        return Ok(trimmed.to_string());
    }
    let parsed = url::Url::parse(trimmed).map_err(|error| format!("invalid url: {error}"))?;
    match parsed.scheme() {
        "http" | "https" if parsed.host_str().is_some() => Ok(parsed.to_string()),
        _ => Err("only http, https and about:blank urls can be opened from the Browser tab".into()),
    }
}

pub fn modifier_mask(modifiers: &[String]) -> Result<u32, String> {
    if modifiers.len() > 4 {
        return Err("at most four modifiers are accepted".into());
    }
    let mut mask = 0;
    for modifier in modifiers {
        mask |= match modifier.to_ascii_lowercase().as_str() {
            "alt" => 1,
            "ctrl" | "control" => 2,
            "meta" | "cmd" | "command" => 4,
            "shift" => 8,
            other => {
                return Err(format!(
                    "unknown modifier '{}'",
                    other.chars().take(16).collect::<String>()
                ))
            }
        };
    }
    Ok(mask)
}

fn finite_coord(name: &str, value: Option<f64>) -> Result<f64, String> {
    let value = value.ok_or_else(|| format!("{name} is required"))?;
    if !value.is_finite() || !(0.0..=MAX_COORD).contains(&value) {
        return Err(format!("{name} must be a CSS pixel in 0..={MAX_COORD}"));
    }
    Ok(value)
}

fn wheel_delta(name: &str, value: Option<f64>) -> Result<f64, String> {
    let value = value.unwrap_or(0.0);
    if !value.is_finite() || value.abs() > MAX_WHEEL_DELTA {
        return Err(format!("{name} must be within +/-{MAX_WHEEL_DELTA}"));
    }
    Ok(value)
}

#[derive(Debug, PartialEq, Eq)]
pub enum FenceError {
    RuntimeChanged,
    TabChanged,
}

/// Input is accepted only for the runtime the UI is displaying and a tab that still exists;
/// the tab does not have to be the tool's active tab. The fence is checked under the runtime
/// lock and the events are dispatched after it is released, with a short renderer deadline.
pub fn check_fence(
    expected_runtime: &str,
    actual_runtime: &str,
    tab_exists: bool,
) -> Result<(), FenceError> {
    if expected_runtime != actual_runtime {
        return Err(FenceError::RuntimeChanged);
    }
    if !tab_exists {
        return Err(FenceError::TabChanged);
    }
    Ok(())
}

fn fence_error(error: FenceError) -> ScratchError {
    fail(
        match error {
            FenceError::RuntimeChanged => StatusCode::CONFLICT,
            FenceError::TabChanged => StatusCode::GONE,
        },
        match error {
            FenceError::RuntimeChanged => {
                "stale runtime_id: the project browser was replaced; refresh its status"
            }
            FenceError::TabChanged => "stale tab_id: no such tab; refresh before sending input",
        },
    )
}

fn tab_title(tab: &headless_chrome::Tab) -> String {
    tab.get_target_title()
}

fn tab_by_id(runtime: &BrowserRuntime, tab_id: &str) -> Option<Arc<headless_chrome::Tab>> {
    runtime.find_tab(tab_id)
}

fn stale_tab() -> ScratchError {
    fail(StatusCode::GONE, "stale tab_id: no such tab")
}

/// The named tab, or the active tab when no id is given.
fn chosen_tab(
    runtime: &BrowserRuntime,
    tab_id: Option<&str>,
) -> Result<Arc<headless_chrome::Tab>, ScratchError> {
    match tab_id {
        Some(id) => tab_by_id(runtime, id).ok_or_else(stale_tab),
        None => runtime
            .get_active_tab()
            .ok_or_else(|| fail(StatusCode::CONFLICT, "the project browser has no tab")),
    }
}

pub fn tab_status(
    tab: &crate::integrations::browser_models::TabInfo,
    meta: Option<&refact_browser::TabMeta>,
    input: Option<InputHealth>,
) -> BrowserTabStatus {
    BrowserTabStatus {
        tab_id: tab.id.clone(),
        url: tab.url.clone(),
        title: tab.title.clone(),
        active: tab.active,
        name: meta.and_then(|meta| meta.name.clone()),
        opened_by_chat: meta.and_then(|meta| meta.opened_by_chat.clone()),
        last_chat: meta.and_then(|meta| meta.last_chat.clone()),
        last_used_ms: meta.and_then(|meta| meta.last_used_ms),
        input: input.map(input_health_payload),
    }
}

fn input_health_payload(input: InputHealth) -> BrowserInputHealth {
    BrowserInputHealth {
        state: match input.state {
            InputState::Ready => BrowserInputState::Ready,
            InputState::Stalled => BrowserInputState::Stalled,
            InputState::Unavailable => BrowserInputState::Unavailable,
        },
        reason: input.reason.map(|reason| match reason {
            InputReason::AckTimeout => BrowserInputReason::AckTimeout,
            InputReason::Backlog => BrowserInputReason::Backlog,
            InputReason::ConnectionLost => BrowserInputReason::ConnectionLost,
        }),
        pending_events: input.pending_events,
        oldest_pending_ms: input.oldest_pending_ms,
        revision: input.revision,
        connection_epoch: input.connection_epoch,
        last_error: input.last_error.map(|error| BrowserInputError {
            code: error.code.into(),
            detail: error.detail.into(),
        }),
    }
}

fn status_json(status: &BrowserStatusPayload) -> serde_json::Value {
    serde_json::to_value(status).expect("browser status serializes")
}

fn not_running_status(scope: &ProjectBrowserScope) -> BrowserStatusPayload {
    BrowserStatusPayload {
        project_id: scope.project_id().to_string(),
        running: false,
        runtime_id: None,
        connected: false,
        busy: false,
        headless: None,
        active_tab: None,
        url: None,
        title: None,
        tabs: Vec::new(),
        viewport: None,
        pane: None,
        tool_viewport_override: None,
    }
}

fn busy_status(
    scope: &ProjectBrowserScope,
    runtime_id: Option<&str>,
    connected: bool,
) -> BrowserStatusPayload {
    BrowserStatusPayload {
        running: true,
        runtime_id: runtime_id.map(str::to_string),
        connected,
        busy: true,
        ..not_running_status(scope)
    }
}

async fn live_runtime(
    app: &AppState,
    scope: &ProjectBrowserScope,
) -> Result<(String, RuntimeArc), ScratchError> {
    find_project_runtime(app, scope).await.ok_or_else(|| {
        fail(
            StatusCode::NOT_FOUND,
            "the project browser is not running; start it first",
        )
    })
}

// ---------------------------------------------------------------------------------------
// Status / start
// ---------------------------------------------------------------------------------------

type TabEntry = (
    Arc<headless_chrome::Tab>,
    crate::integrations::browser_models::TabInfo,
    Option<refact_browser::TabMeta>,
    Arc<TabGate>,
);

/// Runtime state for a status response, taken under the runtime lock without CDP reads.
struct StatusCapture {
    runtime_id: String,
    tabs: Vec<TabEntry>,
    active: Option<Arc<headless_chrome::Tab>>,
    pane: Option<PaneMetrics>,
    ownership: Arc<refact_browser::RuntimeOwnership>,
    connection_epoch: u64,
    headless: bool,
    tool_viewport_override: bool,
}

/// Copies the runtime's own tab bookkeeping; tabs Chrome opened that are not adopted yet stay
/// out, since adopting them needs CDP and is left to the status producer.
fn capture_status(rt: &mut BrowserRuntime, runtime_id: &str) -> StatusCapture {
    rt.reconcile_tabs();
    let tabs = rt
        .live_tabs()
        .into_iter()
        .map(|tab| {
            let info = rt.tab_info(&tab, String::new());
            let meta = rt.tab_meta.get(&info.id).cloned();
            let gate = rt.tab_gate(&info.id);
            (tab, info, meta, gate)
        })
        .collect();
    let active = rt.get_active_tab();
    let pane = rt
        .pane
        .desired(active.as_ref().map(|tab| tab.get_target_id().as_str()));
    let tool_viewport_override =
        tool_override_active(rt, active.as_ref().map(|tab| tab.get_target_id().as_str()));
    StatusCapture {
        runtime_id: runtime_id.to_string(),
        tabs,
        active,
        pane,
        ownership: rt.ownership.clone(),
        connection_epoch: rt.ownership.connection_epoch(),
        headless: rt.headless(),
        tool_viewport_override,
    }
}

/// Completes a capture with CDP reads made after the runtime lock is released, and reports
/// whether its runtime was still the current generation afterwards.
fn render_status(
    scope: &ProjectBrowserScope,
    capture: StatusCapture,
) -> (BrowserStatusPayload, bool, Option<Instant>) {
    let StatusCapture {
        runtime_id,
        tabs,
        active,
        pane,
        ownership,
        connection_epoch,
        headless,
        tool_viewport_override,
    } = capture;
    let (tabs, url, title, viewport, input_deadline) = blocking_within(RENDERER_DEADLINE, || {
        let (url, title, viewport) = match &active {
            Some(tab) => (
                tab.get_url(),
                tab_title(tab),
                tab.call_method(Page::GetLayoutMetrics(None))
                    .ok()
                    .map(|metrics| BrowserViewportSize {
                        width: metrics.css_visual_viewport.client_width,
                        height: metrics.css_visual_viewport.client_height,
                    }),
            ),
            None => (String::new(), String::new(), None),
        };
        let now = Instant::now();
        let mut input_deadline = None;
        let tabs = tabs
            .into_iter()
            .map(|(tab, mut info, meta, gate)| {
                info.title = tab_title(&tab);
                let connected =
                    ownership.is_connection_epoch(connection_epoch) && tab.is_transport_open();
                let (input, deadline) = gate.input_status(now, connection_epoch, connected);
                input_deadline = input_deadline.into_iter().chain(deadline).min();
                tab_status(&info, meta.as_ref(), Some(input))
            })
            .collect::<Vec<_>>();
        (tabs, url, title, viewport, input_deadline)
    });
    (
        BrowserStatusPayload {
            project_id: scope.project_id().to_string(),
            running: true,
            runtime_id: Some(runtime_id),
            connected: ownership.is_connected(),
            busy: false,
            headless: Some(headless),
            active_tab: active.as_ref().map(|tab| tab.get_target_id().to_string()),
            url: Some(url),
            title: Some(title),
            tabs,
            viewport,
            pane: pane.map(|pane| BrowserPaneSize {
                width: pane.width,
                height: pane.height,
                device_scale_factor: pane.device_scale_factor,
            }),
            tool_viewport_override: Some(tool_viewport_override),
        },
        ownership.is_connection_epoch(connection_epoch),
        input_deadline,
    )
}

enum StatusSnapshot {
    Current(
        BrowserStatusPayload,
        Option<Instant>,
        Option<(Arc<refact_browser::RuntimeOwnership>, u64)>,
    ),
    Replaced(BrowserStatusPayload),
    Busy(BrowserStatusPayload, RuntimeArc),
}

/// The project browser's status: complete, superseded by a runtime replacement while it was
/// taken, or busy because the runtime stayed locked by another operation.
async fn status_snapshot(app: &AppState, scope: &ProjectBrowserScope) -> StatusSnapshot {
    let Some((runtime_id, runtime)) = find_project_runtime(app, scope).await else {
        return StatusSnapshot::Current(not_running_status(scope), None, None);
    };
    let record = crate::integrations::browser_runtime::runtime_owner_record(&runtime_id);
    let Ok(mut rt) = tokio::time::timeout(UI_LOCK_WAIT, runtime.lock()).await else {
        let connected = record.is_some_and(|record| record.is_connected());
        return StatusSnapshot::Busy(busy_status(scope, Some(&runtime_id), connected), runtime);
    };
    blocking(|| {
        refact_browser::adopt_new_tabs(&mut rt, None);
    });
    let capture = capture_status(&mut rt, &runtime_id);
    let fence = (capture.ownership.clone(), capture.connection_epoch);
    drop(rt);
    match render_status(scope, capture) {
        (status, true, deadline) => StatusSnapshot::Current(status, deadline, Some(fence)),
        (status, false, _) => StatusSnapshot::Replaced(status),
    }
}

pub(crate) enum BusStatus {
    Ready(BrowserStatusPayload),
    Busy(BrowserStatusPayload, RuntimeArc),
    Unavailable,
}

pub(crate) async fn bus_status(app: &AppState) -> (BusStatus, Option<Instant>) {
    for _ in 0..STATUS_ATTEMPTS {
        let Ok(captured_scope) = scope(app).await else {
            return (BusStatus::Unavailable, None);
        };
        let snapshot = status_snapshot(app, &captured_scope).await;
        if !scope(app)
            .await
            .is_ok_and(|current| current == captured_scope)
        {
            continue;
        }
        match snapshot {
            StatusSnapshot::Current(status, deadline, fence) => {
                if fence.is_none_or(|(owner, epoch)| owner.is_connection_epoch(epoch)) {
                    return (BusStatus::Ready(status), deadline);
                }
            }
            StatusSnapshot::Busy(status, runtime) => {
                return (BusStatus::Busy(status, runtime), None)
            }
            StatusSnapshot::Replaced(_) => {}
        }
    }
    (BusStatus::Unavailable, None)
}

pub(crate) async fn refresh_bus_input(
    app: &AppState,
    previous: &mut BrowserStatusPayload,
) -> Option<Option<Instant>> {
    let captured_scope = scope(app).await.ok()?;
    if previous.busy || previous.project_id != captured_scope.project_id() {
        return None;
    }
    let Some((runtime_id, runtime)) = find_project_runtime(app, &captured_scope).await else {
        return (!previous.running && scope(app).await.ok()? == captured_scope).then_some(None);
    };
    if !previous.running || previous.runtime_id.as_deref() != Some(runtime_id.as_str()) {
        return None;
    }
    let mut rt = tokio::time::timeout(UI_LOCK_WAIT, runtime.lock())
        .await
        .ok()?;
    let ownership = rt.ownership.clone();
    let epoch = ownership.connection_epoch();
    let tabs = rt.live_tabs();
    if !ownership.is_connection_epoch(epoch)
        || previous.connected != ownership.is_connected()
        || tabs.len() != previous.tabs.len()
        || tabs.iter().zip(&previous.tabs).any(|(tab, row)| {
            tab.get_target_id() != &row.tab_id
                || row
                    .input
                    .as_ref()
                    .is_none_or(|input| input.connection_epoch != epoch)
        })
    {
        return None;
    }
    let now = Instant::now();
    let mut next = None;
    let inputs = tabs
        .iter()
        .map(|tab| {
            let gate = rt.tab_gate(tab.get_target_id());
            let (health, deadline) = gate.input_status(now, epoch, tab.is_transport_open());
            next = next.into_iter().chain(deadline).min();
            input_health_payload(health)
        })
        .collect::<Vec<_>>();
    drop(rt);
    if scope(app).await.ok()? != captured_scope
        || !ownership.is_connection_epoch(epoch)
        || previous.connected != ownership.is_connected()
        || previous
            .tabs
            .iter()
            .any(|row| !ownership.has_tab(&row.tab_id))
    {
        return None;
    }
    for (row, input) in previous.tabs.iter_mut().zip(inputs) {
        row.input = Some(input);
    }
    Some(next)
}

/// The status reported after an already-dispatched mutation, from the capture taken in the
/// mutation's own critical section, so a busy runtime never stands in for its result. A
/// capture that raced a runtime replacement is followed by one fresh snapshot.
async fn status_after_mutation(
    app: &AppState,
    scope: &ProjectBrowserScope,
    capture: StatusCapture,
) -> Result<serde_json::Value, ScratchError> {
    match render_status(scope, capture) {
        (status, true, _) => Ok(status_json(&status)),
        (_, false, _) => match status_snapshot(app, scope).await {
            StatusSnapshot::Current(status, _, _)
            | StatusSnapshot::Replaced(status)
            | StatusSnapshot::Busy(status, _) => Ok(status_json(&status)),
        },
    }
}

async fn handle_start(
    State(app): State<AppState>,
    body: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    let _: EmptyBody = parse_body(&body)?;
    let scope = scope(&app).await?;
    let options = browser_settings::current().to_launch_options();
    let ensured = ensure_project_runtime(&app, &scope, options, Instant::now() + START_DEADLINE)
        .await
        .map_err(|error| fail(StatusCode::INTERNAL_SERVER_ERROR, error))?;
    let pending = {
        let mut rt = lock_runtime(&ensured.runtime).await?;
        let pending = rt.get_active_tab().and_then(|tab| {
            let gate = rt.tab_gate(tab.get_target_id());
            let guard = gate.acquire(GateUse::Resize, Instant::now()).ok()?;
            pane_to_apply(&rt, &guard, tab.get_target_id())?;
            Some((TabFence::new(&rt, tab), gate))
        });
        pending.ok_or_else(|| capture_status(&mut rt, &ensured.runtime_id))
    };
    let capture = match pending {
        Ok((fence, gate)) => {
            let _visibility = fence.admit(&app, &scope, RESIZE_SKIPPED).await?;
            sync_admitted_pane(&app, &scope, &ensured.runtime, &fence, &gate).await?;
            let mut rt = fence.lock(&ensured.runtime, "").await?;
            capture_status(&mut rt, &ensured.runtime_id)
        }
        Err(capture) => capture,
    };
    let mut value = status_after_mutation(&app, &scope, capture).await?;
    value["launched"] = serde_json::json!(ensured.launched);
    Ok(json_response(StatusCode::OK, value))
}

// ---------------------------------------------------------------------------------------
// Tabs and navigation
// ---------------------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TabBody {
    op: String,
    #[serde(default)]
    tab_id: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    chat_id: Option<String>,
}

fn checked_url(raw: Option<&str>) -> Result<Option<String>, ScratchError> {
    raw.map(|url| {
        validate_navigate_url(url).map_err(|error| fail(StatusCode::UNPROCESSABLE_ENTITY, error))
    })
    .transpose()
}

fn validate_tab_body(post: &TabBody) -> Result<(), ScratchError> {
    match post.op.as_str() {
        "new" if post.tab_id.is_some() => Err(unprocessable("op new does not take tab_id".into())),
        "new" => match post.chat_id.as_deref() {
            Some(chat_id) => crate::chat::trajectories::validate_trajectory_id(chat_id)
                .map_err(|_| unprocessable("invalid chat_id".into())),
            None => Ok(()),
        },
        "close" if post.url.is_some() || post.chat_id.is_some() => {
            Err(unprocessable("op close takes only tab_id".into()))
        }
        "close" if post.tab_id.is_none() => Err(unprocessable("tab_id is required".into())),
        "close" => Ok(()),
        _ => Err(unprocessable(
            "unknown tab op; expected new or close".into(),
        )),
    }
}

async fn handle_tab(
    State(app): State<AppState>,
    body: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    let post: TabBody = parse_body(&body)?;
    validate_tab_body(&post)?;
    let url = checked_url(post.url.as_deref())?;
    let scope = scope(&app).await?;
    let (runtime_id, runtime) = live_runtime(&app, &scope).await?;
    let value = match post.tab_id.as_deref() {
        None => {
            let (fence, gate) = {
                let mut rt = lock_runtime(&runtime).await?;
                rt.touch();
                let tab = blocking(|| rt.open_tab()).map_err(cdp)?;
                let gate = rt.tab_gate(tab.get_target_id());
                (TabFence::new(&rt, tab), gate)
            };
            let tab_id = fence.tab.get_target_id();
            let not_sent =
                |error| opened_tab_followup_error(tab_id, error, OpenNavigation::NotSent);
            let _visibility = fence
                .admit(&app, &scope, NAVIGATE_SKIPPED)
                .await
                .map_err(not_sent)?;
            {
                let _guard = take_gate(&gate, GateUse::Tool, NAVIGATE_SKIPPED).map_err(not_sent)?;
                let mut rt = fence
                    .lock(&runtime, "; the navigation was not started")
                    .await
                    .map_err(not_sent)?;
                if let Err(error) = blocking(|| {
                    crate::integrations::browser_runtime::setup_recording_for_tab(
                        &mut rt,
                        fence.tab.clone(),
                    )
                }) {
                    let cleanup = if fence.validate(&rt, "").is_ok()
                        && blocking(|| fence.tab.close(false)).is_ok_and(|closed| closed)
                    {
                        rt.select_tab_after_close(tab_id);
                        " The new tab was closed."
                    } else {
                        " The new tab's availability could not be confirmed."
                    };
                    return Err(not_sent(cdp(format!("{error}{cleanup}"))));
                }
                if let Some(chat_id) = post.chat_id.as_deref() {
                    refact_browser::record_chat_tab_use(
                        &mut rt.tab_meta,
                        chat_id,
                        &[tab_id.clone()],
                        Some(tab_id),
                        None,
                        crate::integrations::browser_runtime::project_browser::now_ms(),
                    );
                }
            }
            sync_admitted_pane(&app, &scope, &runtime, &fence, &gate)
                .await
                .map_err(not_sent)?;
            let (capture, navigation) = {
                let _guard = url
                    .as_ref()
                    .map(|_| take_gate(&gate, GateUse::Navigate, NAVIGATE_SKIPPED))
                    .transpose()
                    .map_err(not_sent)?;
                let mut rt = fence
                    .lock(&runtime, "; the navigation was not started")
                    .await
                    .map_err(not_sent)?;
                let mut navigation = OpenNavigation::NotSent;
                if let Some(url) = &url {
                    blocking(|| fence.tab.navigate_to(url)).map_err(|error| {
                        let effect_possible = error
                            .downcast_ref::<CommandTimeout>()
                            .is_none_or(|timeout| timeout.effect_unknown);
                        opened_tab_followup_error(
                            tab_id,
                            cdp(error),
                            if effect_possible {
                                OpenNavigation::Unknown
                            } else {
                                OpenNavigation::NotSent
                            },
                        )
                    })?;
                    navigation = OpenNavigation::Acknowledged;
                }
                (capture_status(&mut rt, &runtime_id), navigation)
            };
            new_tab_status(&scope, capture, tab_id, navigation)?
        }
        Some(tab_id) => {
            let capture = {
                let mut rt = lock_runtime(&runtime).await?;
                rt.touch();
                let tab = tab_by_id(&rt, tab_id).ok_or_else(stale_tab)?;
                if rt.live_tabs().len() <= 1 {
                    return Err(fail(
                        StatusCode::CONFLICT,
                        "the last tab cannot be closed; navigate it instead",
                    ));
                }
                if !blocking(|| tab.close(false)).map_err(cdp)? {
                    return Err(fail(
                        StatusCode::BAD_GATEWAY,
                        "the browser refused to close the tab; it is still open",
                    ));
                }
                rt.select_tab_after_close(tab_id);
                capture_status(&mut rt, &runtime_id)
            };
            status_after_mutation(&app, &scope, capture).await?
        }
    };
    Ok(json_response(StatusCode::OK, value))
}

#[derive(Clone, Copy)]
enum OpenNavigation {
    NotSent,
    Acknowledged,
    Unknown,
}

fn opened_tab_followup_error(
    tab_id: &str,
    error: ScratchError,
    navigation: OpenNavigation,
) -> ScratchError {
    let detail = match navigation {
        OpenNavigation::NotSent => "Navigation was not dispatched.",
        OpenNavigation::Acknowledged => "Chrome acknowledged the navigation request.",
        OpenNavigation::Unknown => "Navigation may have been applied.",
    };
    fail(error.status_code, format!("The tab {tab_id} was already created. {detail} Refresh project browser status before opening another tab. {}", error.message))
}

/// The status after `op: new`, from the inventory captured under the lock the tab was opened
/// with. It names the new tab unless that runtime generation was replaced meanwhile or the
/// inventory does not list the tab.
fn new_tab_status(
    scope: &ProjectBrowserScope,
    capture: StatusCapture,
    new_tab_id: &str,
    navigation: OpenNavigation,
) -> Result<serde_json::Value, ScratchError> {
    let (status, current, _) = render_status(scope, capture);
    let detail = if !current {
        Some("The project browser was replaced before the tab could be shown.")
    } else if !status.tabs.iter().any(|tab| tab.tab_id == new_tab_id) {
        Some("The new tab closed before it could be shown.")
    } else {
        None
    };
    if let Some(detail) = detail {
        return Err(opened_tab_followup_error(
            new_tab_id,
            fail(StatusCode::CONFLICT, detail),
            navigation,
        ));
    }
    let mut value = status_json(&status);
    value["new_tab_id"] = serde_json::json!(new_tab_id);
    Ok(value)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NavigateBody {
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    op: Option<String>,
    #[serde(default)]
    tab_id: Option<String>,
}

enum NavigationFailure {
    NoHistoryEntry,
    Cdp {
        error: RendererFailure,
        effect_possible: bool,
    },
}

impl NavigationFailure {
    fn cdp(
        error: impl std::fmt::Display,
        timeout: Option<&CommandTimeout>,
        dispatch: bool,
    ) -> Self {
        let effect_possible = dispatch && timeout.is_none_or(|timeout| timeout.effect_unknown);
        Self::Cdp {
            error: RendererFailure::from_cdp(error),
            effect_possible,
        }
    }
}

fn history_step(tab: &headless_chrome::Tab, offset: i64) -> Result<(), NavigationFailure> {
    let history = tab
        .call_method(Page::GetNavigationHistory(None))
        .map_err(|error| NavigationFailure::cdp(&error, error.downcast_ref(), false))?;
    let index = i64::from(history.current_index) + offset;
    let entry = usize::try_from(index)
        .ok()
        .and_then(|index| history.entries.get(index))
        .ok_or(NavigationFailure::NoHistoryEntry)?;
    tab.call_method(Page::NavigateToHistoryEntry {
        entry_id: entry.id,
    })
    .map(|_| ())
    .map_err(|error| NavigationFailure::cdp(&error, error.downcast_ref(), true))
}

async fn navigation_response(
    app: &AppState,
    scope: &ProjectBrowserScope,
    runtime: &RuntimeArc,
    fallback: StatusCapture,
) -> Response<Body> {
    let capture = match lock_runtime(runtime).await {
        Ok(mut rt) => capture_status(&mut rt, &fallback.runtime_id),
        Err(_) => fallback,
    };
    let (status, current, _) = render_status(scope, capture);
    if current {
        return json_response(StatusCode::OK, status_json(&status));
    }
    let busy = |runtime_id: Option<&str>, connected| {
        json_response(
            StatusCode::OK,
            status_json(&busy_status(scope, runtime_id, connected)),
        )
    };
    match tokio::time::timeout(UI_LOCK_WAIT, find_project_runtime(app, scope)).await {
        Ok(None) => json_response(StatusCode::OK, status_json(&not_running_status(scope))),
        Err(_) => busy(None, false),
        Ok(Some((id, runtime))) => {
            if let Ok(mut rt) = lock_runtime(&runtime).await {
                let capture = capture_status(&mut rt, &id);
                drop(rt);
                let (status, current, _) = render_status(scope, capture);
                if current {
                    return json_response(StatusCode::OK, status_json(&status));
                }
            }
            let owner = crate::integrations::browser_runtime::runtime_owner_record(&id)
                .filter(|owner| owner.is_current_generation());
            busy(
                owner.as_ref().map(|_| id.as_str()),
                owner.is_some_and(|owner| owner.is_connected()),
            )
        }
    }
}

async fn handle_navigate(
    State(app): State<AppState>,
    body: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    let post: NavigateBody = parse_body(&body)?;
    if post.url.is_some() == post.op.is_some() {
        return Err(fail(
            StatusCode::UNPROCESSABLE_ENTITY,
            "provide exactly one of url or op (back, forward, reload)",
        ));
    }
    if let Some(op) = post.op.as_deref() {
        if !matches!(op, "back" | "forward" | "reload") {
            return Err(fail(
                StatusCode::UNPROCESSABLE_ENTITY,
                "unknown navigate op; expected back, forward or reload",
            ));
        }
    }
    let url = checked_url(post.url.as_deref())?;
    let scope = scope(&app).await?;
    let (runtime_id, runtime) = live_runtime(&app, &scope).await?;
    let (tab, gate, fence) = {
        let mut rt = lock_runtime(&runtime).await?;
        rt.touch();
        let tab = chosen_tab(&rt, post.tab_id.as_deref())?;
        let gate = rt.tab_gate(tab.get_target_id());
        let fence = TabFence::new(&rt, tab.clone());
        (tab, gate, fence)
    };
    let _visibility = fence.admit(&app, &scope, NAVIGATE_SKIPPED).await?;
    let guard = take_gate(&gate, GateUse::Navigate, NAVIGATE_SKIPPED)?;
    let fallback = {
        let mut rt = fence
            .lock(&runtime, "; the navigation was not started")
            .await?;
        capture_status(&mut rt, &runtime_id)
    };
    let dispatched = blocking(|| match (&url, post.op.as_deref()) {
        (Some(url), _) => tab
            .navigate_to(url)
            .map(|_| ())
            .map_err(|error| NavigationFailure::cdp(&error, error.downcast_ref(), true)),
        (None, Some("back")) => history_step(&tab, -1),
        (None, Some("forward")) => history_step(&tab, 1),
        _ => tab
            .reload(false, None)
            .map(|_| ())
            .map_err(|error| NavigationFailure::cdp(&error, error.downcast_ref(), true)),
    });
    drop(guard);
    match dispatched {
        Ok(()) => Ok(navigation_response(&app, &scope, &runtime, fallback).await),
        Err(NavigationFailure::NoHistoryEntry) => {
            drop(fence.lock(&runtime, "").await?);
            Err(fail(
                StatusCode::CONFLICT,
                "there is no page in that direction",
            ))
        }
        Err(NavigationFailure::Cdp {
            error,
            effect_possible,
        }) => {
            let effect = if effect_possible {
                "; the navigation may have been applied"
            } else {
                "; the navigation was not started"
            };
            let details = if effect_possible {
                &NAVIGATE_FAILURE
            } else {
                &NAVIGATE_UNSENT_FAILURE
            };
            Err(failure_status(&runtime, &fence, error, details, effect).await)
        }
    }
}

// ---------------------------------------------------------------------------------------
// Input (fenced by runtime_id + tab_id, CSS-pixel coordinates)
// ---------------------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InputBody {
    runtime_id: String,
    tab_id: String,
    kind: String,
    spatial_revision: Option<String>,
    #[serde(default)]
    x: Option<f64>,
    #[serde(default)]
    y: Option<f64>,
    #[serde(default)]
    button: Option<String>,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    modifiers: Vec<String>,
    #[serde(default)]
    dx: Option<f64>,
    #[serde(default)]
    dy: Option<f64>,
}

fn parse_button(button: Option<&str>) -> Result<MouseButton, String> {
    match button.unwrap_or("left") {
        "left" => Ok(MouseButton::Left),
        "middle" => Ok(MouseButton::Middle),
        "right" => Ok(MouseButton::Right),
        _ => Err("button must be left, middle or right".into()),
    }
}

fn unprocessable(error: String) -> ScratchError {
    fail(StatusCode::UNPROCESSABLE_ENTITY, error)
}

/// The key chord for `/input`, every token checked against the keyboard layout before any
/// event is sent.
fn key_chord(key: &str, mask: u32) -> Result<String, String> {
    let key = crate::integrations::browser_actions::normalize_key_name(key);
    if !refact_browser::is_known_key(key) {
        return Err(format!(
            "unsupported key '{}'",
            key.chars().take(32).collect::<String>()
        ));
    }
    let mut tokens = [(1, "Alt"), (2, "Control"), (4, "Meta"), (8, "Shift")]
        .into_iter()
        .filter(|(bit, name)| mask & bit != 0 && *name != key)
        .map(|(_, name)| name)
        .collect::<Vec<_>>();
    tokens.push(key);
    Ok(tokens.join("+"))
}

enum Gesture {
    Click { x: f64, y: f64, button: MouseButton },
    Wheel { x: f64, y: f64, dx: f64, dy: f64 },
    Key(String),
    Text(String),
}

fn validate_input(post: &InputBody, mask: u32) -> Result<Gesture, String> {
    match post.kind.as_str() {
        "click" => Ok(Gesture::Click {
            x: finite_coord("x", post.x)?,
            y: finite_coord("y", post.y)?,
            button: parse_button(post.button.as_deref())?,
        }),
        "wheel" => Ok(Gesture::Wheel {
            x: finite_coord("x", post.x)?,
            y: finite_coord("y", post.y)?,
            dx: wheel_delta("dx", post.dx)?,
            dy: wheel_delta("dy", post.dy)?,
        }),
        "key" if post.text.is_none() => {
            let key = post.key.as_deref().unwrap_or_default();
            if key.is_empty() || key.chars().count() > 32 {
                return Err("key must be 1..=32 characters".into());
            }
            key_chord(key, mask).map(Gesture::Key)
        }
        "key" | "text" => {
            let text = post.text.clone().unwrap_or_default();
            if text.is_empty() || text.chars().count() > MAX_TEXT_CHARS {
                return Err(format!("text must be 1..={MAX_TEXT_CHARS} characters"));
            }
            Ok(Gesture::Text(text))
        }
        _ => Err("kind must be click, wheel, key or text".into()),
    }
}

#[derive(Debug)]
struct InputDispatchFailure {
    error: RendererFailure,
    effect_possible: bool,
    stale_frame: bool,
    event: &'static str,
}

impl InputDispatchFailure {
    fn from_cdp(
        error: impl std::fmt::Display,
        timeout: Option<&CommandTimeout>,
        description: &str,
        event: &'static str,
    ) -> Self {
        let mut failure = RendererFailure::from_message(format!("{description}: {error}"));
        let effect_possible = timeout.is_none_or(|timeout| timeout.effect_unknown);
        if timeout.is_some() {
            failure.kind = RendererFailureKind::TimedOut;
        }
        Self {
            error: failure,
            effect_possible,
            stale_frame: false,
            event,
        }
    }
}

enum PlannedInput {
    Mouse(MouseEventPayload),
    Key(KeyboardDispatch),
}

type InputReceipt = (&'static str, InputReply);

trait InputSink {
    fn send(&mut self, event: PlannedInput) -> Result<InputReceipt, InputDispatchFailure>;
}

struct PressTracker<'a, D> {
    inner: &'a mut D,
    guard: &'a TabGateGuard,
    pending: Vec<PlannedInput>,
    dispatched: bool,
}

impl<D: InputSink> PressTracker<'_, D> {
    fn send(&mut self, event: PlannedInput) -> Result<(), InputDispatchFailure> {
        let (press, release) = match &event {
            PlannedInput::Mouse(payload) if payload.event_type == MouseEventType::Pressed => (
                Some(PlannedInput::Mouse(MouseEventPayload {
                    event_type: MouseEventType::Released,
                    buttons: Some(0),
                    ..payload.clone()
                })),
                None,
            ),
            PlannedInput::Mouse(payload) if payload.event_type == MouseEventType::Released => (
                None,
                self.pending.iter().rposition(|event| {
                    matches!(event, PlannedInput::Mouse(release) if release.button == payload.button)
                }),
            ),
            PlannedInput::Key(KeyboardDispatch::Key(payload))
                if payload.event_type == KeyEventType::KeyUp => (
                None,
                self.pending.iter().rposition(|event| {
                    matches!(event, PlannedInput::Key(KeyboardDispatch::Key(release)) if release.code == payload.code)
                }),
            ),
            PlannedInput::Key(KeyboardDispatch::Key(payload)) => (
                Some(PlannedInput::Key(KeyboardDispatch::Key(KeyEventPayload {
                    event_type: KeyEventType::KeyUp,
                    text: None,
                    unmodified_text: None,
                    auto_repeat: None,
                    commands: None,
                    ..payload.clone()
                }))),
                None,
            ),
            _ => (None, None),
        };
        match self.inner.send(event) {
            Ok((kind, reply)) => {
                self.guard.track_input(kind, Instant::now(), reply);
                self.dispatched = true;
                self.pending.extend(press);
                if let Some(index) = release {
                    self.pending.remove(index);
                }
                Ok(())
            }
            Err(mut failure) => {
                if failure.effect_possible {
                    self.pending.extend(press);
                }
                failure.effect_possible |= self.dispatched;
                Err(failure)
            }
        }
    }

    fn release_pending(&mut self) {
        while let Some(release) = self.pending.pop() {
            if let Ok((kind, reply)) = self.inner.send(release) {
                self.guard.track_input(kind, Instant::now(), reply);
            }
        }
    }
}

struct TabInput<'a>(&'a headless_chrome::Tab);

fn notify_input_settled() {
    changes::notify(BrowserChange::Input);
}

fn input_reply<C: Method + 'static>(call: PendingTargetCall<C>) -> InputReply
where
    C::ReturnObject: Send + 'static,
{
    let mut call = Some(call);
    Box::new(move || {
        let outcome = call.take().expect("settled reply polled again").poll();
        map_input_reply(outcome, &mut call)
    })
}

fn map_input_reply<C: Method>(
    outcome: TargetCallPoll<C>,
    call: &mut Option<PendingTargetCall<C>>,
) -> Poll<InputAcknowledgment> {
    match outcome {
        TargetCallPoll::Pending(pending) => {
            *call = Some(pending);
            Poll::Pending
        }
        TargetCallPoll::Settled(Ok(_)) => Poll::Ready(InputAcknowledgment::Confirmed),
        TargetCallPoll::Settled(Err(error)) if error.is::<ConnectionClosed>() => {
            Poll::Ready(InputAcknowledgment::ConnectionLost)
        }
        TargetCallPoll::Settled(Err(_)) => Poll::Ready(InputAcknowledgment::Rejected),
    }
}

impl TabInput<'_> {
    fn send_method<C>(
        &self,
        method: C,
        event: &'static str,
    ) -> Result<InputReceipt, InputDispatchFailure>
    where
        C: Method + serde::Serialize + 'static,
        C::ReturnObject: Send + 'static,
    {
        self.0
            .send_method_with_waker(method, Arc::new(notify_input_settled))
            .map(|call| (event, input_reply(call)))
            .map_err(|error| {
                let mut failure = InputDispatchFailure::from_cdp(
                    &error,
                    error.downcast_ref(),
                    "Failed to send browser input event",
                    event,
                );
                if error.is::<ConnectionClosed>() {
                    failure.effect_possible = false;
                }
                failure
            })
    }
}

fn mouse_event_label(event: MouseEventType) -> &'static str {
    match event {
        MouseEventType::Moved => "Input.dispatchMouseEvent/mouseMoved",
        MouseEventType::Pressed => "Input.dispatchMouseEvent/mousePressed",
        MouseEventType::Released => "Input.dispatchMouseEvent/mouseReleased",
        MouseEventType::Wheel => "Input.dispatchMouseEvent/mouseWheel",
    }
}

fn mouse_command(payload: MouseEventPayload) -> Input::DispatchMouseEvent {
    use Input::{DispatchMouseEventTypeOption as Type, MouseButton as Button};
    Input::DispatchMouseEvent {
        Type: match payload.event_type {
            MouseEventType::Moved => Type::MouseMoved,
            MouseEventType::Pressed => Type::MousePressed,
            MouseEventType::Released => Type::MouseReleased,
            MouseEventType::Wheel => Type::MouseWheel,
        },
        x: payload.x,
        y: payload.y,
        modifiers: Some(payload.modifiers),
        timestamp: None,
        button: payload.button.map(|button| match button {
            MouseButton::Left => Button::Left,
            MouseButton::Middle => Button::Middle,
            MouseButton::Right => Button::Right,
            _ => unreachable!("Project Browser only accepts primary mouse buttons"),
        }),
        buttons: payload.buttons,
        click_count: payload.click_count,
        force: payload.force,
        tangential_pressure: None,
        tilt_x: None,
        tilt_y: None,
        twist: None,
        delta_x: payload.delta_x,
        delta_y: payload.delta_y,
        pointer_Type: None,
    }
}

impl InputSink for TabInput<'_> {
    fn send(&mut self, event: PlannedInput) -> Result<InputReceipt, InputDispatchFailure> {
        use Input::DispatchKeyEventTypeOption as Type;
        match event {
            PlannedInput::Mouse(payload) => {
                let kind = mouse_event_label(payload.event_type);
                self.send_method(mouse_command(payload), kind)
            }
            PlannedInput::Key(KeyboardDispatch::Key(payload)) => {
                let (event_type, kind) = match payload.event_type {
                    KeyEventType::KeyDown => (Type::KeyDown, "Input.dispatchKeyEvent/keyDown"),
                    KeyEventType::RawKeyDown => {
                        (Type::RawKeyDown, "Input.dispatchKeyEvent/rawKeyDown")
                    }
                    KeyEventType::KeyUp => (Type::KeyUp, "Input.dispatchKeyEvent/keyUp"),
                };
                self.send_method(
                    Input::DispatchKeyEvent {
                        Type: event_type,
                        modifiers: Some(payload.modifiers),
                        timestamp: None,
                        text: payload.text,
                        unmodified_text: payload.unmodified_text,
                        key_identifier: None,
                        code: Some(payload.code),
                        key: Some(payload.key),
                        windows_virtual_key_code: Some(payload.windows_virtual_key_code),
                        native_virtual_key_code: None,
                        auto_repeat: payload.auto_repeat,
                        is_keypad: payload.is_keypad,
                        is_system_key: None,
                        location: Some(payload.location),
                        commands: payload.commands,
                    },
                    kind,
                )
            }
            PlannedInput::Key(KeyboardDispatch::InsertText(text)) => self.send_method(
                Input::InsertText {
                    text,
                },
                "Input.insertText",
            ),
        }
    }
}

fn mouse_payload(event_type: MouseEventType, x: f64, y: f64, mask: u32) -> MouseEventPayload {
    MouseEventPayload {
        event_type,
        x,
        y,
        button: None,
        buttons: None,
        modifiers: mask,
        click_count: None,
        force: None,
        delta_x: None,
        delta_y: None,
    }
}

fn button_bit(button: MouseButton) -> u32 {
    match button {
        MouseButton::None => 0,
        MouseButton::Left => 1,
        MouseButton::Right => 2,
        MouseButton::Middle => 4,
    }
}

#[derive(Default)]
struct RecordingKeyboard(Vec<PlannedInput>);

impl KeyboardDispatcher for RecordingKeyboard {
    fn dispatch(&mut self, event: KeyboardDispatch) -> Result<(), String> {
        self.0.push(PlannedInput::Key(event));
        Ok(())
    }
}

struct InputPlan {
    kind: &'static str,
    events: Vec<PlannedInput>,
    cleanup_capacity: usize,
}

impl InputPlan {
    fn new(gesture: Gesture, mask: u32) -> Result<Self, String> {
        let (kind, events, cleanup_capacity) = match gesture {
            Gesture::Click {
                x,
                y,
                button,
            } => {
                let pressed = |event_type, buttons| MouseEventPayload {
                    button: Some(button),
                    buttons: Some(buttons),
                    click_count: Some(1),
                    ..mouse_payload(event_type, x, y, mask)
                };
                let events = [
                    mouse_payload(MouseEventType::Moved, x, y, mask),
                    pressed(MouseEventType::Pressed, button_bit(button)),
                    pressed(MouseEventType::Released, 0),
                ];
                (
                    "click",
                    events.into_iter().map(PlannedInput::Mouse).collect(),
                    1,
                )
            }
            Gesture::Wheel {
                x,
                y,
                dx,
                dy,
            } => (
                "wheel",
                vec![PlannedInput::Mouse(MouseEventPayload {
                    delta_x: Some(dx),
                    delta_y: Some(dy),
                    ..mouse_payload(MouseEventType::Wheel, x, y, mask)
                })],
                0,
            ),
            Gesture::Key(chord) => {
                let mut recording = RecordingKeyboard::default();
                Keyboard::new(&mut recording).press(&chord, None)?;
                let presses = recording.0.iter().filter(|event| {
                    matches!(event, PlannedInput::Key(KeyboardDispatch::Key(key)) if key.event_type != KeyEventType::KeyUp)
                }).count();
                ("key", recording.0, presses)
            }
            Gesture::Text(text) => (
                "text",
                vec![PlannedInput::Key(KeyboardDispatch::InsertText(text))],
                0,
            ),
        };
        Ok(Self {
            kind,
            events,
            cleanup_capacity,
        })
    }

    fn capacity(&self) -> usize {
        self.events.len() + self.cleanup_capacity
    }

    fn spatial(&self) -> bool {
        matches!(self.kind, "click" | "wheel")
    }
}

fn send_input_plan<D: InputSink>(
    guard: &TabGateGuard,
    sink: &mut D,
    plan: InputPlan,
    spatial_current: impl FnOnce() -> bool,
) -> Result<(), InputDispatchFailure> {
    let started = Instant::now();
    let kind = plan.kind;
    let mut input = PressTracker {
        inner: sink,
        guard,
        pending: Vec::new(),
        dispatched: false,
    };
    let result = blocking_within(RENDERER_DEADLINE, || {
        if plan.spatial() && !spatial_current() {
            return Err(InputDispatchFailure {
                error: RendererFailure::from_message("stale browser frame".into()),
                effect_possible: false,
                stale_frame: true,
                event: "spatial fence",
            });
        }
        plan.events
            .into_iter()
            .try_for_each(|event| input.send(event))
    });
    if let Err(failure) = &result {
        if !failure.stale_frame {
            tracing::warn!(
                gesture = kind,
                event = failure.event,
                effect_possible = failure.effect_possible,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "Project Browser input dispatch failed"
            );
        }
        if !input.pending.is_empty() {
            blocking_within(RELEASE_DEADLINE, || input.release_pending());
        }
        if failure.effect_possible {
            guard.mark_input_unconfirmed();
        }
    }
    result
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RendererFailureKind {
    TimedOut,
    PageChanging,
    Failed,
}

#[derive(Debug)]
struct RendererFailure {
    kind: RendererFailureKind,
    message: String,
}

/// The one place renderer errors are classified: a missed deadline, a page whose session is
/// detached or being swapped by a navigation while the target remains, or a real failure.
fn classify_renderer_error(message: &str) -> RendererFailureKind {
    const PAGE_CHANGING: [&str; 6] = [
        "Not attached to an active page",
        "Cannot find context with specified id",
        "Execution context was destroyed",
        "Inspected target navigated or closed",
        "Session with given id not found",
        "Target closed",
    ];
    if message.contains("CDP command deadline exceeded") {
        RendererFailureKind::TimedOut
    } else if PAGE_CHANGING.iter().any(|known| message.contains(known)) {
        RendererFailureKind::PageChanging
    } else {
        RendererFailureKind::Failed
    }
}

impl RendererFailure {
    fn from_message(message: String) -> Self {
        Self {
            kind: classify_renderer_error(&message),
            message,
        }
    }

    fn from_cdp<E: std::fmt::Display>(error: E) -> Self {
        Self::from_message(error.to_string())
    }
}

struct FailureDetails {
    timed_out: &'static str,
    page_changing: &'static str,
    failed_prefix: &'static str,
}

const RESIZE_FAILURE: FailureDetails = FailureDetails {
    timed_out: RESIZE_BUSY,
    page_changing: "the page is changing; the pane size was not confirmed; try again",
    failed_prefix: "applying the pane size failed: ",
};

const INPUT_FAILURE: FailureDetails = FailureDetails {
    timed_out: INPUT_BUSY,
    page_changing: "the page was changing while the input was sent; it may have been applied",
    failed_prefix: "the input may have been partly applied: ",
};

const INPUT_UNSENT_FAILURE: FailureDetails = FailureDetails {
    timed_out: "the browser did not return in time; the input was not sent",
    page_changing: "the page is changing; the input was not sent",
    failed_prefix: "the input was not sent: ",
};

const NAVIGATE_FAILURE: FailureDetails = FailureDetails {
    timed_out: "the browser did not confirm the navigation in time; it may have been applied",
    page_changing: "the page was changing when navigation was requested; it may have been applied",
    failed_prefix: "navigation failed and may have been applied: ",
};

const NAVIGATE_UNSENT_FAILURE: FailureDetails = FailureDetails {
    timed_out: "the browser did not return in time; the navigation was not started",
    page_changing: "the page is changing; the navigation was not started; try again",
    failed_prefix: "the navigation was not started: ",
};

struct TabFence {
    ownership: Arc<refact_browser::RuntimeOwnership>,
    owner_epoch: u64,
    epoch: u64,
    tab: Arc<headless_chrome::Tab>,
}

impl TabFence {
    fn new(rt: &BrowserRuntime, tab: Arc<headless_chrome::Tab>) -> Self {
        Self {
            ownership: rt.ownership.clone(),
            owner_epoch: rt.ownership.owner_epoch(),
            epoch: rt.ownership.connection_epoch(),
            tab,
        }
    }

    fn validate(&self, rt: &BrowserRuntime, effect: &str) -> Result<(), ScratchError> {
        if !Arc::ptr_eq(&rt.ownership, &self.ownership) || !self.current() {
            return Err(self.replaced(effect));
        }
        match rt.find_tab(self.tab.get_target_id()) {
            None => Err(fail(
                StatusCode::GONE,
                format!("stale tab_id: no such tab{effect}"),
            )),
            Some(tab) if !Arc::ptr_eq(&tab, &self.tab) => Err(self.replaced(effect)),
            Some(_) => Ok(()),
        }
    }

    fn current(&self) -> bool {
        self.ownership.is_connection_epoch(self.epoch)
            && self.ownership.owner_epoch() == self.owner_epoch
    }

    async fn admit(
        &self,
        app: &AppState,
        expected_scope: &ProjectBrowserScope,
        unsent: &str,
    ) -> Result<Option<VisibilityLease>, ScratchError> {
        let admits = if self.ownership.render_on_demand() {
            blocking_within(ADMISSION_BUDGET, || {
                self.ownership.acquire_visibility(
                    self.epoch,
                    &self.tab,
                    LeaseKind::Operation,
                    Instant::now() + ADMISSION_BUDGET,
                )
            })
        } else {
            Ok(None)
        };
        self.validate_scope(app, expected_scope, unsent).await?;
        admits.map_err(|error| {
            let detail = refact_core::string_utils::redact_sensitive(&error);
            fail(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("{unsent}; {detail}"),
            )
        })
    }

    async fn validate_scope(
        &self,
        app: &AppState,
        expected_scope: &ProjectBrowserScope,
        unsent: &str,
    ) -> Result<(), ScratchError> {
        if !scope(app).await.is_ok_and(|live| live == *expected_scope) {
            return Err(fail(
                StatusCode::CONFLICT,
                format!("the browser project changed; {unsent}"),
            ));
        }
        if !self.current()
            || self.ownership.attached_chat_id().as_deref()
                != Some(expected_scope.owner_id().as_str())
        {
            return Err(self.replaced(&format!("; {unsent}")));
        }
        Ok(())
    }

    fn replaced(&self, effect: &str) -> ScratchError {
        fail(
            StatusCode::CONFLICT,
            format!("the project browser was replaced or reconnected; refresh its status{effect}"),
        )
    }

    async fn lock<'a>(
        &self,
        runtime: &'a RuntimeArc,
        effect: &str,
    ) -> Result<tokio::sync::MutexGuard<'a, BrowserRuntime>, ScratchError> {
        let rt = tokio::time::timeout(UI_LOCK_WAIT, runtime.lock()).await;
        if !self.current() {
            return Err(self.replaced(effect));
        }
        let rt = rt.map_err(|_| {
            fail(
                StatusCode::CONFLICT,
                format!("the browser could not verify the tab before the deadline{effect}"),
            )
        })?;
        self.validate(&rt, effect)?;
        Ok(rt)
    }
}

async fn failure_status(
    runtime: &RuntimeArc,
    fence: &TabFence,
    failure: RendererFailure,
    details: &FailureDetails,
    effect: &str,
) -> ScratchError {
    if let Ok(rt) = tokio::time::timeout(UI_LOCK_WAIT, runtime.lock()).await {
        if let Err(error) = fence.validate(&rt, effect) {
            return error;
        }
    }
    if !fence.current() {
        return fence.replaced(effect);
    }
    renderer_failure_status(failure, details)
}

fn renderer_failure_status(failure: RendererFailure, details: &FailureDetails) -> ScratchError {
    match failure.kind {
        RendererFailureKind::TimedOut => fail(StatusCode::CONFLICT, details.timed_out),
        RendererFailureKind::PageChanging => fail(StatusCode::CONFLICT, details.page_changing),
        RendererFailureKind::Failed => fail(
            StatusCode::BAD_GATEWAY,
            format!(
                "{}{}",
                details.failed_prefix,
                refact_core::string_utils::redact_sensitive(&failure.message)
            ),
        ),
    }
}

const RESIZE_SKIPPED: &str = "the pane size was not applied; try again";
const INPUT_SKIPPED: &str = "the input was not sent";
const NAVIGATE_SKIPPED: &str = "the navigation was not started; try again";

fn gate_busy(holder: GateUse, skipped: &str) -> ScratchError {
    fail(
        StatusCode::CONFLICT,
        format!(
            "this tab is busy with {}; {skipped}",
            gate_use_label(holder)
        ),
    )
}

/// Takes the tab's gate within the renderer budget; the runtime lock must not be held.
fn take_gate(
    gate: &Arc<TabGate>,
    user: GateUse,
    skipped: &str,
) -> Result<TabGateGuard, ScratchError> {
    blocking_within(RENDERER_DEADLINE, || {
        gate.acquire(user, Instant::now() + RENDERER_DEADLINE)
    })
    .map_err(|holder| gate_busy(holder, skipped))
}

/// The pane size the tab should be given now, if any; a tool viewport wins over the pane.
fn pane_to_apply(rt: &BrowserRuntime, guard: &TabGateGuard, tab_id: &str) -> Option<PaneMetrics> {
    if tool_override_active(rt, Some(tab_id)) {
        guard.update_view(|view| view.applied_pane = None);
        return None;
    }
    let size = rt.pane.desired(Some(tab_id))?;
    (guard.view().applied_pane != Some(size)).then_some(size)
}

fn shutdown_input_response() -> Response<Body> {
    json_response(
        StatusCode::SERVICE_UNAVAILABLE,
        serde_json::json!({
            "code": "engine_shutting_down",
            "detail": "the engine is shutting down; the input was not sent",
        }),
    )
}

fn stalled_input_response(
    runtime_id: &str,
    tab_id: &str,
    input: InputHealth,
    detail: &str,
) -> Response<Body> {
    json_response(
        StatusCode::CONFLICT,
        serde_json::json!({
            "code": "page_not_responding",
            "detail": detail,
            "runtime_id": runtime_id,
            "tab_id": tab_id,
            "input": input,
        }),
    )
}

async fn handle_input(
    State(app): State<AppState>,
    body: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    let post: InputBody = parse_body(&body)?;
    let mask = modifier_mask(&post.modifiers).map_err(unprocessable)?;
    let gesture = validate_input(&post, mask).map_err(unprocessable)?;
    let plan = InputPlan::new(gesture, mask).map_err(unprocessable)?;
    let shutdown = &app.runtime.shutdown_flag;
    if shutdown.load(Ordering::Relaxed) {
        return Ok(shutdown_input_response());
    }
    let scope = scope(&app).await?;
    let (runtime_id, runtime) = live_runtime(&app, &scope).await?;
    let (tab, gate, fence) = {
        let mut rt = lock_runtime(&runtime).await?;
        let tab = tab_by_id(&rt, &post.tab_id);
        check_fence(&post.runtime_id, &runtime_id, tab.is_some()).map_err(fence_error)?;
        let tab = tab.ok_or_else(|| fence_error(FenceError::TabChanged))?;
        let gate = rt.tab_gate(&post.tab_id);
        let fence = TabFence::new(&rt, tab.clone());
        (tab, gate, fence)
    };
    let visibility = fence.admit(&app, &scope, INPUT_SKIPPED).await;
    if shutdown.load(Ordering::Relaxed) {
        return Ok(shutdown_input_response());
    }
    let _visibility = visibility?;
    let guard = take_gate(&gate, GateUse::Input, INPUT_SKIPPED);
    if shutdown.load(Ordering::Relaxed) {
        return Ok(shutdown_input_response());
    }
    let guard = guard?;
    fence
        .lock(&runtime, "; the input was not sent")
        .await?
        .touch();
    if let Some(expected) = post.spatial_revision.as_deref() {
        if !plan.spatial() {
            return Err(unprocessable(
                "spatial_revision is only accepted for click or wheel".into(),
            ));
        }
        if !guard.accepts_spatial(expected) {
            return Err(fail(
                StatusCode::CONFLICT,
                "stale browser frame; the input was not sent",
            ));
        }
    }
    if shutdown.load(Ordering::Relaxed) {
        return Ok(shutdown_input_response());
    }
    if let Err(input) = guard.admit_input(
        plan.capacity(),
        Instant::now(),
        fence.epoch,
        tab.is_transport_open(),
    ) {
        drop(guard);
        drop(fence.lock(&runtime, "; the input was not sent").await?);
        let detail = match input.reason {
            Some(InputReason::AckTimeout) => {
                "The page is not responding to browser input. This input was not sent."
            }
            Some(InputReason::Backlog) => {
                "The page has too much unconfirmed input. This input was not sent."
            }
            _ => {
                return Err(renderer_failure_status(
                    RendererFailure::from_cdp(ConnectionClosed {}),
                    &INPUT_UNSENT_FAILURE,
                ))
            }
        };
        return Ok(stalled_input_response(
            &runtime_id,
            &post.tab_id,
            input,
            detail,
        ));
    }
    if shutdown.load(Ordering::Relaxed) {
        return Ok(shutdown_input_response());
    }
    let result = send_input_plan(&guard, &mut TabInput(&tab), plan, || {
        post.spatial_revision
            .as_deref()
            .is_none_or(|expected| guard.accepts_spatial(expected))
    });
    let input = gate.input_health(Instant::now(), fence.epoch, tab.is_transport_open());
    drop(guard);
    if let Err(error) = result {
        if error.stale_frame {
            return Err(fail(
                StatusCode::CONFLICT,
                "stale browser frame; the input was not sent",
            ));
        }
        return Err(failure_status(
            &runtime,
            &fence,
            error.error,
            if error.effect_possible {
                &INPUT_FAILURE
            } else {
                &INPUT_UNSENT_FAILURE
            },
            if error.effect_possible {
                "; the input may have been applied"
            } else {
                "; the input was not sent"
            },
        )
        .await);
    }
    let _final = fence.lock(&runtime, "; the input was sent").await?;
    Ok(json_response(
        StatusCode::ACCEPTED,
        serde_json::json!({
            "ok": true, "runtime_id": runtime_id, "tab_id": post.tab_id,
            "input_delivery": "sent", "input": input,
        }),
    ))
}

// ---------------------------------------------------------------------------------------
// Resize and frame
// ---------------------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResizeBody {
    width: u32,
    height: u32,
    device_scale_factor: Option<f64>,
    runtime_id: Option<String>,
    #[serde(default)]
    tab_id: Option<String>,
}

async fn handle_resize(
    State(app): State<AppState>,
    body: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    let post: ResizeBody = parse_body(&body)?;
    let size =
        validate_pane(post.width, post.height, post.device_scale_factor).map_err(unprocessable)?;
    let scope = scope(&app).await?;
    let (runtime_id, runtime) = live_runtime(&app, &scope).await?;
    let (tab, gate, fence) = {
        let mut rt = lock_runtime(&runtime).await?;
        if let Some(expected) = post.runtime_id.as_deref() {
            check_fence(expected, &runtime_id, true).map_err(fence_error)?;
            if !rt.ownership.is_current_generation() {
                return Err(fence_error(FenceError::RuntimeChanged));
            }
        }
        let tab = match post.tab_id.as_deref() {
            Some(id) => Some(tab_by_id(&rt, id).ok_or_else(stale_tab)?),
            None => rt.get_active_tab(),
        };
        let Some(tab) = tab else {
            rt.pane.remember(None, size);
            return Ok(resize_response(
                &runtime_id,
                size,
                false,
                Some("no_active_tab"),
            ));
        };
        let gate = rt.tab_gate(tab.get_target_id());
        let fence = TabFence::new(&rt, tab.clone());
        (tab, gate, fence)
    };
    let tab_id = tab.get_target_id().to_string();
    let remember_cached = |rt: &mut BrowserRuntime, guard: &TabGateGuard| {
        if tool_override_active(rt, Some(&tab_id)) {
            guard.update_view(|view| view.applied_pane = None);
            rt.pane.remember(Some(&tab_id), size);
            gate.request_frame_mapping();
            Some(resize_response(
                &runtime_id,
                size,
                false,
                Some("tool_viewport_override_active"),
            ))
        } else if guard.view().applied_pane == Some(size) {
            rt.pane.remember(Some(&tab_id), size);
            gate.request_frame_mapping();
            Some(resize_response(&runtime_id, size, true, None))
        } else {
            None
        }
    };
    fence.validate_scope(&app, &scope, RESIZE_SKIPPED).await?;
    {
        let guard = take_gate(&gate, GateUse::Resize, RESIZE_SKIPPED)?;
        let mut rt = fence
            .lock(&runtime, "; the pane size was not applied")
            .await?;
        if let Some(response) = remember_cached(&mut rt, &guard) {
            return Ok(response);
        }
    }
    let _visibility = fence.admit(&app, &scope, RESIZE_SKIPPED).await?;
    let guard = take_gate(&gate, GateUse::Resize, RESIZE_SKIPPED)?;
    {
        let mut rt = fence
            .lock(&runtime, "; the pane size was not applied")
            .await?;
        if let Some(response) = remember_cached(&mut rt, &guard) {
            return Ok(response);
        }
    }
    if let Err(failure) = blocking_within(RENDERER_DEADLINE, || {
        apply_pane_viewport(&tab, &guard, size)
    }) {
        guard.update_view(|view| view.applied_pane = None);
        return Err(failure_status(
            &runtime,
            &fence,
            failure,
            &RESIZE_FAILURE,
            "; the pane size may have been applied",
        )
        .await);
    }
    // Mark the cache unknown until the runtime confirms it can commit the new size.
    guard.update_view(|view| view.applied_pane = None);
    let mut rt = fence.lock(&runtime, "; the pane size was applied").await?;
    rt.pane.remember(Some(&tab_id), size);
    guard.update_view(|view| view.applied_pane = Some(size));
    gate.request_frame_mapping();
    Ok(resize_response(&runtime_id, size, true, None))
}

fn resize_response(
    runtime_id: &str,
    size: PaneMetrics,
    applied: bool,
    reason: Option<&str>,
) -> Response<Body> {
    json_response(
        StatusCode::OK,
        serde_json::json!({
            "runtime_id": runtime_id,
            "applied": applied,
            "reason": reason,
            "viewport": size,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use refact_browser::CdpKeyboardDispatcher;
    use refact_core::image_policy::ImagePolicy;
    use base64::Engine;
    use crate::event_bus::hub::{Connection, Partition, Principal};
    use refact_runtime_api::event_bus::{
        ControlEnvelope, ControlRecord, DataType, ErrorCode, Topic, TopicKey, WireRecord,
    };
    use axum::body::Body;
    use axum::http::Request;
    use hyper::body::to_bytes;
    use tower::ServiceExt;

    #[test]
    fn navigate_urls_are_limited_to_http_https_and_blank() {
        assert_eq!(validate_navigate_url("about:blank").unwrap(), "about:blank");
        assert!(validate_navigate_url(" https://example.com/a ").is_ok());
        assert!(validate_navigate_url("http://localhost:3000").is_ok());
        for bad in [
            "",
            "javascript:alert(1)",
            "file:///etc/passwd",
            "chrome://settings",
            "data:text/html,hi",
            "view-source:https://example.com",
            "https://",
            "not a url",
        ] {
            assert!(validate_navigate_url(bad).is_err(), "{bad}");
        }
        assert!(validate_navigate_url(&format!("https://e.com/{}", "a".repeat(9000))).is_err());
    }

    #[test]
    fn modifiers_are_mapped_and_bounded() {
        assert_eq!(modifier_mask(&[]).unwrap(), 0);
        let all: Vec<String> = ["Alt", "ctrl", "Meta", "SHIFT"]
            .iter()
            .map(|m| m.to_string())
            .collect();
        assert_eq!(modifier_mask(&all).unwrap(), 15);
        assert!(modifier_mask(&["Hyper".to_string()]).is_err());
        assert!(modifier_mask(&vec!["Alt".to_string(); 5]).is_err());
    }

    #[test]
    fn input_fence_rejects_stale_runtime_and_unknown_tab_but_not_background_tabs() {
        assert_eq!(check_fence("rt", "rt", true), Ok(()));
        assert_eq!(
            check_fence("rt-old", "rt", true),
            Err(FenceError::RuntimeChanged)
        );
        assert_eq!(
            check_fence("rt-old", "rt", false),
            Err(FenceError::RuntimeChanged)
        );
        assert_eq!(check_fence("rt", "rt", false), Err(FenceError::TabChanged));
    }

    #[test]
    fn pane_sync_rejects_a_superseded_inherited_size_but_preserves_a_tab_size() {
        let mut pane = refact_browser::PaneSizes::default();
        let old = validate_pane(640, 480, None).unwrap();
        let new = validate_pane(800, 600, Some(2.0)).unwrap();
        pane.remember(None, old);
        pane.keep_tab_size("pinned", old);
        assert!(pane_sync_still_pending(&pane, "inheriting", old, false));
        pane.remember(Some("peer"), new);
        assert!(!pane_sync_still_pending(&pane, "inheriting", old, false));
        assert!(pane_sync_still_pending(&pane, "inheriting", new, false));
        assert!(pane_sync_still_pending(&pane, "pinned", old, false));
        assert!(!pane_sync_still_pending(&pane, "pinned", old, true));
        assert!(pane.tab_size("inheriting").is_none());
    }

    #[test]
    fn pane_and_coordinates_are_bounded() {
        assert!(validate_pane(800, 600, None).is_ok());
        for invalid in [f64::NAN, f64::INFINITY, 0.99, 2.01] {
            assert!(validate_pane(800, 600, Some(invalid)).is_err());
        }
        assert_eq!(
            validate_pane(800, 600, Some(1.25))
                .unwrap()
                .device_scale_factor,
            Some(1.25)
        );
        assert!(validate_pane(10, 600, None).is_err());
        assert!(validate_pane(800, 100_000, None).is_err());
        assert!(finite_coord("x", Some(f64::NAN)).is_err());
        assert!(finite_coord("x", Some(-1.0)).is_err());
        assert!(finite_coord("x", None).is_err());
        assert!(finite_coord("x", Some(10.5)).is_ok());
        assert!(wheel_delta("dy", Some(1e9)).is_err());
        assert_eq!(wheel_delta("dy", None).unwrap(), 0.0);
    }

    #[derive(Default)]
    struct ScriptedInput {
        attempted: Vec<String>,
        sent: Vec<String>,
        replies: Vec<Option<std::sync::mpsc::Sender<InputAcknowledgment>>>,
        fail_once: Vec<(String, bool)>,
    }

    impl ScriptedInput {
        fn failing(label: &str, effect_unknown: bool) -> Self {
            Self {
                fail_once: vec![(label.to_string(), effect_unknown)],
                ..Self::default()
            }
        }

        fn reply(&mut self, index: usize, reply: InputAcknowledgment) -> bool {
            self.replies[index].take().unwrap().send(reply).is_ok()
        }
    }

    impl InputSink for ScriptedInput {
        fn send(&mut self, event: PlannedInput) -> Result<InputReceipt, InputDispatchFailure> {
            let label = match event {
                PlannedInput::Mouse(payload) => format!(
                    "{:?}@{},{}:{:?}",
                    payload.event_type, payload.x, payload.y, payload.button
                ),
                PlannedInput::Key(KeyboardDispatch::Key(payload)) => {
                    format!("{:?}:{}", payload.event_type, payload.key)
                }
                PlannedInput::Key(KeyboardDispatch::InsertText(text)) => format!("text:{text}"),
            };
            self.attempted.push(label.clone());
            if let Some(index) = self
                .fail_once
                .iter()
                .position(|(failing, _)| *failing == label)
            {
                let (_, effect_unknown) = self.fail_once.remove(index);
                if effect_unknown {
                    self.sent.push(label);
                }
                let timeout = CommandTimeout {
                    method: "Input test dispatch",
                    effect_unknown,
                };
                return Err(InputDispatchFailure::from_cdp(
                    &timeout,
                    Some(&timeout),
                    "dispatching fixture input",
                    "fixture event",
                ));
            }
            self.sent.push(label);
            let (tx, rx) = std::sync::mpsc::channel();
            self.replies.push(Some(tx));
            Ok((
                "fixture event",
                Box::new(move || match rx.try_recv() {
                    Ok(reply) => Poll::Ready(reply),
                    Err(std::sync::mpsc::TryRecvError::Empty) => Poll::Pending,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        Poll::Ready(InputAcknowledgment::ConnectionLost)
                    }
                }),
            ))
        }
    }

    const TIMEOUT: &str =
        "CDP command deadline exceeded: Input.dispatchKeyEvent (effect_unknown=true)";

    fn click() -> Gesture {
        Gesture::Click {
            x: 10.0,
            y: 20.0,
            button: MouseButton::Left,
        }
    }

    fn fixture_input(
        gate: &Arc<TabGate>,
        input: &mut ScriptedInput,
        gesture: Gesture,
        now: Instant,
    ) -> Result<Result<(), InputDispatchFailure>, InputHealth> {
        let plan = InputPlan::new(gesture, 0).unwrap();
        let guard = gate.acquire(GateUse::Input, Instant::now()).unwrap();
        guard.admit_input(plan.capacity(), now, 7, true)?;
        Ok(send_input_plan(&guard, input, plan, || true))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_gestures_send_in_order_without_replies_and_release_the_gate() {
        let gate = Arc::new(TabGate::default());
        let mut input = ScriptedInput::default();
        fixture_input(&gate, &mut input, click(), Instant::now())
            .unwrap()
            .unwrap();
        drop(gate.acquire(GateUse::Frame, Instant::now()).unwrap());
        fixture_input(
            &gate,
            &mut input,
            Gesture::Key(key_chord("a", 2).unwrap()),
            Instant::now(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(gate.holder(), None);
        assert_eq!(
            input.sent,
            [
                "Moved@10,20:None",
                "Pressed@10,20:Some(Left)",
                "Released@10,20:Some(Left)",
                "RawKeyDown:Control",
                "RawKeyDown:a",
                "KeyUp:a",
                "KeyUp:Control",
            ]
        );
        assert_eq!(gate.input_health(Instant::now(), 7, true).pending_events, 7);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn age_stall_blocks_new_input_without_releasing_or_replaying() {
        let gate = Arc::new(TabGate::default());
        let mut input = ScriptedInput::default();
        fixture_input(&gate, &mut input, click(), Instant::now())
            .unwrap()
            .unwrap();
        let now = Instant::now();
        let ready = gate.input_health(now, 7, true);
        assert_eq!(ready.state, InputState::Ready);
        let later = now + Duration::from_secs(3);
        let refusal = fixture_input(&gate, &mut input, click(), later).unwrap_err();
        assert_eq!(refusal.state, InputState::Stalled);
        assert_eq!(refusal.reason, Some(InputReason::AckTimeout));
        assert_eq!(refusal.pending_events, 3);
        assert!(refusal.oldest_pending_ms.unwrap() >= 3000);
        assert!(refusal.revision > ready.revision);
        assert_eq!(
            input.attempted.len(),
            3,
            "neither resend nor cleanup is allowed"
        );
        assert_eq!(
            gate.input_health(later + Duration::from_millis(1), 7, true)
                .revision,
            refusal.revision
        );
        for i in [2, 1, 0] {
            assert!(input.reply(i, InputAcknowledgment::Confirmed));
        }
        let restored = gate.input_health(later, 7, true);
        assert_eq!(restored.state, InputState::Ready);
        assert_eq!(restored.pending_events, 0);
        assert_eq!(restored.oldest_pending_ms, None);
        assert!(restored.revision > refusal.revision);
        fixture_input(&gate, &mut input, Gesture::Text("next".into()), later)
            .unwrap()
            .unwrap();
        assert_eq!(&input.sent[3..], ["text:next"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn backlog_reserves_whole_chord_and_stays_latched_until_low_water() {
        let gate = Arc::new(TabGate::default());
        let mut input = ScriptedInput::default();
        let now = Instant::now();
        let chord = || Gesture::Key(key_chord("a", 15).unwrap());
        for _ in 0..50 {
            fixture_input(&gate, &mut input, Gesture::Text("a".into()), now)
                .unwrap()
                .unwrap();
        }
        let refusal = fixture_input(&gate, &mut input, chord(), now).unwrap_err();
        assert_eq!(refusal.reason, Some(InputReason::Backlog));
        assert_eq!(refusal.pending_events, 50);
        assert_eq!(
            input.attempted.len(),
            50,
            "ten chord writes and five cleanup slots must fit before the first write"
        );
        for i in 1..34 {
            assert!(input.reply(i, InputAcknowledgment::Confirmed));
        }
        assert_eq!(
            fixture_input(&gate, &mut input, chord(), now)
                .unwrap_err()
                .pending_events,
            17
        );
        let later = Instant::now() + Duration::from_secs(3);
        assert!(input.reply(34, InputAcknowledgment::Confirmed));
        for i in 35..50 {
            assert!(input.reply(i, InputAcknowledgment::Confirmed));
        }
        assert_eq!(
            fixture_input(&gate, &mut input, chord(), later)
                .unwrap_err()
                .reason,
            Some(InputReason::AckTimeout)
        );
        assert!(input.reply(0, InputAcknowledgment::Confirmed));
        fixture_input(&gate, &mut input, chord(), later)
            .unwrap()
            .unwrap();
        assert_eq!(input.attempted.len(), 60);
        assert_eq!(gate.input_health(later, 7, true).state, InputState::Ready);
    }

    #[test]
    fn input_reply_distinguishes_connection_loss_from_rejection() {
        let mut call: Option<PendingTargetCall<Input::InsertText>> = None;
        assert!(matches!(
            map_input_reply(
                TargetCallPoll::Settled(Err(ConnectionClosed {}.into())),
                &mut call
            ),
            Poll::Ready(InputAcknowledgment::ConnectionLost)
        ));
        let rejection = headless_chrome::types::RemoteError {
            code: -32602,
            message: "Invalid parameters".into(),
        };
        assert!(matches!(
            map_input_reply(TargetCallPoll::Settled(Err(rejection.into())), &mut call),
            Poll::Ready(InputAcknowledgment::Rejected)
        ));
    }

    #[test]
    fn ack_edge_before_ledger_insertion_is_followed_by_another_input_wake() {
        let gate = Arc::new(TabGate::default());
        let guard = gate.acquire(GateUse::Input, Instant::now()).unwrap();
        guard.admit_input(1, Instant::now(), 7, true).unwrap();
        let edges = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let listener: Arc<changes::ChangeListener> = {
            let edges = edges.clone();
            let thread = std::thread::current().id();
            Arc::new(move |change| {
                if change == BrowserChange::Input && std::thread::current().id() == thread {
                    edges.fetch_add(1, Ordering::SeqCst);
                }
            })
        };
        changes::listen(&listener);

        notify_input_settled();
        assert_eq!(edges.load(Ordering::SeqCst), 1);
        assert!(gate
            .input_status(Instant::now(), 7, true)
            .0
            .last_error
            .is_none());

        guard.track_input(
            "fixture event",
            Instant::now(),
            Box::new(|| Poll::Ready(InputAcknowledgment::Rejected)),
        );
        assert_eq!(edges.load(Ordering::SeqCst), 2);
        let (health, deadline) = gate.input_status(Instant::now(), 7, true);
        assert_eq!(health.pending_events, 0);
        assert!(health.last_error.is_some());
        assert!(deadline.is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rejection_is_reported_but_does_not_stall_or_release() {
        let gate = Arc::new(TabGate::default());
        let mut input = ScriptedInput::default();
        fixture_input(&gate, &mut input, click(), Instant::now())
            .unwrap()
            .unwrap();
        assert!(input.reply(1, InputAcknowledgment::Rejected));
        let health = gate.input_health(Instant::now(), 7, true);
        assert_eq!(health.state, InputState::Ready);
        assert_eq!(health.pending_events, 2);
        assert_eq!(health.revision, 1);
        assert_eq!(
            serde_json::to_value(health.last_error).unwrap(),
            serde_json::json!({
                "code": "input_unconfirmed",
                "detail": "Chrome did not confirm earlier browser input; it may have been partly applied.",
            })
        );
        assert_eq!(input.attempted.len(), 3);

        for i in [0, 2] {
            assert!(input.reply(i, InputAcknowledgment::Confirmed));
        }
        let older = gate.input_health(Instant::now(), 7, true);
        assert_eq!(older.pending_events, 0);
        assert_eq!(older.last_error, health.last_error);
        assert_eq!(older.revision, health.revision);

        fixture_input(&gate, &mut input, click(), Instant::now())
            .unwrap()
            .unwrap();
        assert!(input.reply(3, InputAcknowledgment::Confirmed));
        assert!(input.reply(4, InputAcknowledgment::Rejected));
        let mixed = gate.input_health(Instant::now(), 7, true);
        assert_eq!(mixed.pending_events, 1);
        assert_eq!(mixed.last_error, health.last_error);
        assert_eq!(mixed.revision, health.revision);

        assert!(input.reply(5, InputAcknowledgment::Confirmed));
        let older = gate.input_health(Instant::now(), 7, true);
        assert_eq!(older.pending_events, 0);
        assert_eq!(older.last_error, health.last_error);
        assert_eq!(older.revision, health.revision);

        fixture_input(
            &gate,
            &mut input,
            Gesture::Text("next".into()),
            Instant::now(),
        )
        .unwrap()
        .unwrap();
        assert!(input.reply(6, InputAcknowledgment::Confirmed));
        let recovered = gate.input_health(Instant::now(), 7, true);
        assert_eq!(recovered.pending_events, 0);
        assert_eq!(recovered.last_error, None);
        assert_eq!(recovered.revision, health.revision + 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn write_failure_runs_one_reverse_cleanup_and_never_replays_a_key() {
        let gate = Arc::new(TabGate::default());
        let mut input = ScriptedInput::failing("RawKeyDown:a", true);
        let failure = fixture_input(
            &gate,
            &mut input,
            Gesture::Key(key_chord("a", 3).unwrap()),
            Instant::now(),
        )
        .unwrap()
        .unwrap_err();
        assert_eq!(failure.error.kind, RendererFailureKind::TimedOut);
        assert!(failure.effect_possible);
        assert_eq!(
            input.attempted,
            [
                "RawKeyDown:Alt",
                "RawKeyDown:Control",
                "RawKeyDown:a",
                "KeyUp:a",
                "KeyUp:Control",
                "KeyUp:Alt",
            ]
        );
        let health = gate.input_health(Instant::now(), 7, true);
        assert_eq!(health.pending_events, 5, "cleanup writes are tracked too");
        assert!(health.last_error.is_some());

        for i in 0..5 {
            assert!(input.reply(i, InputAcknowledgment::Confirmed));
        }
        let released = gate.input_health(Instant::now(), 7, true);
        assert_eq!(released.pending_events, 0);
        assert_eq!(released.last_error, health.last_error);
        assert_eq!(released.revision, health.revision);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn click_write_failure_releases_only_a_possibly_held_button() {
        for (label, effect_unknown, expected) in [
            ("Moved@10,20:None", false, vec![]),
            ("Pressed@10,20:Some(Left)", false, vec!["Moved@10,20:None"]),
            (
                "Pressed@10,20:Some(Left)",
                true,
                vec![
                    "Moved@10,20:None",
                    "Pressed@10,20:Some(Left)",
                    "Released@10,20:Some(Left)",
                ],
            ),
            (
                "Released@10,20:Some(Left)",
                true,
                vec![
                    "Moved@10,20:None",
                    "Pressed@10,20:Some(Left)",
                    "Released@10,20:Some(Left)",
                    "Released@10,20:Some(Left)",
                ],
            ),
        ] {
            let gate = Arc::new(TabGate::default());
            let mut input = ScriptedInput::failing(label, effect_unknown);
            let failure = fixture_input(&gate, &mut input, click(), Instant::now())
                .unwrap()
                .unwrap_err();
            assert_eq!(failure.effect_possible, !expected.is_empty());
            assert_eq!(input.sent, expected);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stale_spatial_revision_is_rejected_before_sending_any_input() {
        let gate = Arc::new(TabGate::default());
        let guard = gate.acquire(GateUse::Input, Instant::now()).unwrap();
        let mut input = ScriptedInput::default();
        let failure = send_input_plan(
            &guard,
            &mut input,
            InputPlan::new(click(), 0).unwrap(),
            || false,
        )
        .unwrap_err();
        assert!(failure.stale_frame && !failure.effect_possible);
        assert!(input.attempted.is_empty());
        assert_eq!(gate.input_health(Instant::now(), 7, true).pending_events, 0);
    }

    fn run_gesture(
        mut input: ScriptedInput,
        gesture: Gesture,
        mask: u32,
    ) -> (Result<(), InputDispatchFailure>, Vec<String>) {
        let gate = Arc::new(TabGate::default());
        let guard = gate.acquire(GateUse::Input, Instant::now()).unwrap();
        let plan = InputPlan::new(gesture, mask).unwrap();
        guard
            .admit_input(plan.capacity(), Instant::now(), 7, true)
            .unwrap();
        let result = send_input_plan(&guard, &mut input, plan, || true);
        (result, input.attempted)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_gesture_releases_what_it_pressed_exactly_once() {
        let click = || Gesture::Click {
            x: 10.0,
            y: 20.0,
            button: MouseButton::Left,
        };
        let (result, sent) = run_gesture(ScriptedInput::default(), click(), 0);
        assert!(result.is_ok());
        assert_eq!(
            sent,
            [
                "Moved@10,20:None",
                "Pressed@10,20:Some(Left)",
                "Released@10,20:Some(Left)"
            ]
        );

        let (result, sent) = run_gesture(
            ScriptedInput::failing("Released@10,20:Some(Left)", true),
            click(),
            0,
        );
        assert!(result.unwrap_err().error.kind == RendererFailureKind::TimedOut);
        assert_eq!(
            sent,
            [
                "Moved@10,20:None",
                "Pressed@10,20:Some(Left)",
                "Released@10,20:Some(Left)",
                "Released@10,20:Some(Left)",
            ],
            "the release is retried once after the gesture failed"
        );

        let (result, sent) = run_gesture(
            ScriptedInput::failing("Pressed@10,20:Some(Left)", true),
            click(),
            0,
        );
        assert!(result.is_err());
        assert_eq!(
            sent,
            [
                "Moved@10,20:None",
                "Pressed@10,20:Some(Left)",
                "Released@10,20:Some(Left)",
            ],
            "a press that may have been applied is released"
        );

        let (result, sent) =
            run_gesture(ScriptedInput::failing("Moved@10,20:None", true), click(), 0);
        assert!(result.is_err());
        assert_eq!(
            sent,
            ["Moved@10,20:None"],
            "nothing was pressed, nothing is released"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_key_chord_releases_the_key_then_the_modifiers() {
        let chord = || Gesture::Key(key_chord("a", 2).unwrap());
        let (result, sent) = run_gesture(ScriptedInput::default(), chord(), 2);
        assert!(result.is_ok());
        assert_eq!(
            sent,
            [
                "RawKeyDown:Control",
                "RawKeyDown:a",
                "KeyUp:a",
                "KeyUp:Control"
            ]
        );

        let mut both_ups_fail = ScriptedInput::failing("KeyUp:a", true);
        both_ups_fail
            .fail_once
            .push(("KeyUp:Control".to_string(), true));
        let (result, sent) = run_gesture(both_ups_fail, chord(), 2);
        assert!(result.is_err());
        assert_eq!(
            sent,
            [
                "RawKeyDown:Control",
                "RawKeyDown:a",
                "KeyUp:a",
                "KeyUp:a",
                "KeyUp:Control",
            ],
            "after the first write failure, one reverse cleanup attempts both releases even if its last write also fails"
        );

        let (result, sent) = run_gesture(ScriptedInput::failing("RawKeyDown:a", true), chord(), 2);
        assert!(result.is_err());
        assert_eq!(
            sent,
            [
                "RawKeyDown:Control",
                "RawKeyDown:a",
                "KeyUp:a",
                "KeyUp:Control"
            ],
            "one reverse cleanup writes both releases, without retrying the failed key down"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn typed_not_dispatched_timeout_does_not_invent_a_release() {
        let click = || Gesture::Click {
            x: 10.0,
            y: 20.0,
            button: MouseButton::Left,
        };
        let (result, sent) = run_gesture(
            ScriptedInput::failing("Moved@10,20:None", false),
            click(),
            0,
        );
        let failure = result.unwrap_err();
        assert_eq!(failure.error.kind, RendererFailureKind::TimedOut);
        assert!(!failure.effect_possible);
        assert_eq!(sent, ["Moved@10,20:None"]);

        let (result, sent) = run_gesture(
            ScriptedInput::failing("Pressed@10,20:Some(Left)", false),
            click(),
            0,
        );
        assert!(
            result.unwrap_err().effect_possible,
            "the sent mouse move can already have changed the page"
        );
        assert_eq!(sent, ["Moved@10,20:None", "Pressed@10,20:Some(Left)"]);
        let (result, sent) = run_gesture(
            ScriptedInput::failing("KeyDown:a", false),
            Gesture::Key("a".into()),
            0,
        );
        assert!(!result.unwrap_err().effect_possible);
        assert_eq!(sent, ["KeyDown:a"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stale_between_input_admission_and_write_does_not_move_press_or_release() {
        let gate = Arc::new(TabGate::default());
        gate.invalidate_spatial();
        let revision = gate.spatial_revision().unwrap();
        let now = Instant::now();
        assert!(gate.refresh_mapping(revision, now, now + Duration::from_secs(2)));
        assert!(gate
            .with_publication(
                revision,
                true,
                true,
                || now,
                |authorized| Ok::<_, ()>(authorized)
            )
            .unwrap());
        let token = revision.to_string();
        let guard = gate.acquire(GateUse::Input, Instant::now()).unwrap();
        let plan = InputPlan::new(click(), 0).unwrap();
        assert!(guard.accepts_spatial(&token));
        guard
            .admit_input(plan.capacity(), Instant::now(), 7, true)
            .unwrap();
        gate.invalidate_spatial();
        let mut input = ScriptedInput::default();
        let failure = send_input_plan(&guard, &mut input, plan, || guard.accepts_spatial(&token))
            .unwrap_err();
        assert!(failure.stale_frame && !failure.effect_possible);
        assert!(input.attempted.is_empty());
    }

    #[test]
    fn keys_are_validated_before_dispatch_and_dispatch_errors_are_not_validation_errors() {
        assert_eq!(key_chord("Return", 0).unwrap(), "Enter");
        assert_eq!(key_chord("a", 1 | 8).unwrap(), "Alt+Shift+a");
        for (key, mask) in [("Alt", 1), ("Control", 2), ("Meta", 4), ("Shift", 8)] {
            assert_eq!(key_chord(key, mask).unwrap(), key);
        }
        assert_eq!(key_chord("Shift", 2 | 8).unwrap(), "Control+Shift");
        assert!(key_chord("NoSuchKey", 0)
            .unwrap_err()
            .contains("unsupported key"));
        let unrelated = renderer_failure_status(
            RendererFailure::from_message(
                "Failed to dispatch browser key event: Method call error -32602: Invalid parameters"
                    .into(),
            ),
            &INPUT_FAILURE,
        );
        assert_eq!(unrelated.status_code, StatusCode::BAD_GATEWAY);
        assert!(unrelated
            .message
            .starts_with("the input may have been partly applied"));
        let timed_out = renderer_failure_status(
            RendererFailure::from_message(TIMEOUT.into()),
            &INPUT_FAILURE,
        );
        assert_eq!(timed_out.status_code, StatusCode::CONFLICT);
        assert_eq!(timed_out.message, INPUT_BUSY);
    }

    #[test]
    fn a_page_mid_navigation_is_transient_not_a_gateway_error() {
        for message in [
            "Method call error -32000: Not attached to an active page",
            "Method call error -32000: Cannot find context with specified id",
            "Method call error -32000: Execution context was destroyed.",
            "Method call error -32000: Inspected target navigated or closed",
            "Method call error -32001: Session with given id not found.",
        ] {
            assert_eq!(
                classify_renderer_error(message),
                RendererFailureKind::PageChanging,
                "{message}"
            );
            for (details, expected) in [
                (&RESIZE_FAILURE, RESIZE_FAILURE.page_changing),
                (&INPUT_FAILURE, INPUT_FAILURE.page_changing),
            ] {
                let status =
                    renderer_failure_status(RendererFailure::from_message(message.into()), details);
                assert_eq!(status.status_code, StatusCode::CONFLICT, "{message}");
                assert_eq!(status.message, expected);
            }
        }
        assert!(INPUT_FAILURE
            .page_changing
            .contains("may have been applied"));
        assert_eq!(
            classify_renderer_error(TIMEOUT),
            RendererFailureKind::TimedOut
        );
        assert_eq!(
            classify_renderer_error("Method call error -32602: Invalid parameters"),
            RendererFailureKind::Failed
        );
    }

    #[test]
    fn status_tabs_carry_name_and_ownership_or_explicit_nulls() {
        let tab = crate::integrations::browser_models::TabInfo {
            id: "t1".into(),
            target_id: "t1".into(),
            url: "https://example.com/".into(),
            title: "Example".into(),
            active: false,
            opener: None,
            opened_by_step: Some(2),
            name: Some("ignored, meta wins".into()),
        };
        assert_eq!(
            serde_json::to_value(tab_status(&tab, None, None)).unwrap(),
            serde_json::json!({
                "tab_id": "t1", "url": "https://example.com/", "title": "Example", "active": false,
                "name": null, "opened_by_chat": null, "last_chat": null, "last_used_ms": null,
            })
        );
        let meta = refact_browser::TabMeta {
            name: Some("Docs".into()),
            opened_by_chat: Some("chat-a".into()),
            last_chat: Some("chat-b".into()),
            last_used_ms: Some(1_700_000_000_000),
        };
        assert_eq!(
            serde_json::to_value(tab_status(&tab, Some(&meta), None)).unwrap(),
            serde_json::json!({
                "tab_id": "t1", "url": "https://example.com/", "title": "Example", "active": false,
                "name": "Docs", "opened_by_chat": "chat-a", "last_chat": "chat-b",
                "last_used_ms": 1_700_000_000_000u64,
            })
        );
    }

    #[test]
    fn typed_tab_input_serializes_the_main_health_contract() {
        let health = InputHealth {
            state: InputState::Stalled,
            reason: Some(InputReason::AckTimeout),
            pending_events: 2,
            oldest_pending_ms: Some(3000),
            revision: 12,
            connection_epoch: 3,
            last_error: Some(refact_browser::tab_gate::InputError {
                code: "input_unconfirmed",
                detail:
                    "Chrome did not confirm earlier browser input; it may have been partly applied.",
            }),
        };
        let typed = input_health_payload(health);
        let value = serde_json::to_value(&typed).unwrap();
        assert_eq!(value, serde_json::to_value(health).unwrap());
        assert_eq!(
            serde_json::from_value::<BrowserInputHealth>(value).unwrap(),
            typed
        );
    }

    const PROJECT_ID: &str = "project-fixture";

    async fn harness(daemon_managed: bool) -> (AppState, axum::Router, tempfile::TempDir) {
        let mut gcx = crate::global_context::tests::make_test_gcx().await;
        let project = tempfile::tempdir().unwrap();
        let cmdline = &mut Arc::get_mut(&mut gcx).unwrap().cmdline;
        if daemon_managed {
            cmdline.daemon_endpoint = "http://127.0.0.1:8488".into();
            cmdline.project_id = PROJECT_ID.into();
            cmdline.daemon_auth_token = Some("general-worker-auth".into());
        }
        cmdline.workspace_folder = project.path().to_str().unwrap().into();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![project.path().into()];
        let app = crate::app_state::AppState::from_gcx(gcx).await;
        (
            app.clone(),
            crate::http::routers::make_refact_http_server(app),
            project,
        )
    }

    fn request(path: &str, body: Body) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(format!("/v1/browser/project/{path}"))
            .header("content-type", "application/json")
            .body(body)
            .unwrap()
    }

    async fn post(
        router: &axum::Router,
        path: &str,
        body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        let response = router
            .clone()
            .oneshot(request(path, Body::from(body.to_string())))
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body()).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    #[tokio::test]
    async fn retired_browser_observation_routes_are_not_mounted() {
        let (_app, router, _project) = harness(false).await;
        for path in [
            "/v1/browser/status",
            "/v1/browser/element-pick/result",
            "/v1/browser/annotate/result",
            "/v1/browser/project/status",
            "/v1/browser/project/frame",
            "/v1/browser/project/frames/subscribe",
        ] {
            let response = router
                .clone()
                .oneshot(
                    Request::post(path)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            r#"{"chat_id":"chat-1","runtime_id":"runtime-1","tab_id":"tab-1"}"#,
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
            assert!(
                !response.headers().contains_key(header::CACHE_CONTROL),
                "retired Browser route middleware served {path}"
            );
        }
    }

    #[tokio::test]
    async fn browser_bus_status_recovers_when_a_workspace_opens_without_polling() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        let key = bus_key(&app, Topic::BrowserStatus, None);
        let mut observer = subscribe_browser(&app, key.clone()).await.unwrap();
        wait_unavailable(&mut observer).await;
        assert!(gcx.event_bus.cursor(&Partition::Project, &key).is_none());
        crate::event_bus::browser_topics::start(&app);
        wait_unavailable(&mut observer).await;
        assert!(gcx.event_bus.cursor(&Partition::Project, &key).is_some());
        let project = tempfile::tempdir().unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![project.path().into()];
        app.chat.workspace_changed_tx.send(()).unwrap();
        let status = status_until(&mut observer, |_| true).await;
        let expected = ProjectBrowserScope::from_source_root(project.path()).unwrap();
        let refact_runtime_api::event_bus::Scope::Project {
            project_id, ..
        } = &key.scope
        else {
            panic!("expected a project-scoped Browser status key");
        };
        let (BusStatus::Ready(runtime_status), _) = bus_status(&app).await else {
            panic!("expected a stopped Browser status for the opened workspace");
        };
        assert_eq!(runtime_status.project_id, expected.project_id());
        assert_ne!(&runtime_status.project_id, project_id);
        assert_eq!(
            status,
            serde_json::json!({"project_id":project_id,"running":false,"connected":false,"tabs":[]})
        );
        assert!(matches!(
            frame_stream(&app, "absent").await,
            Err(ErrorCode::NotFound)
        ));
        assert!(matches!(
            subscribe_browser(&app, bus_key(&app, Topic::BrowserSelection, Some("absent"))).await,
            Err(ErrorCode::NotFound)
        ));
        let mut foreign = key.clone();
        foreign.scope = refact_runtime_api::event_bus::Scope::project("foreign");
        assert!(matches!(
            subscribe_browser(&app, foreign).await,
            Err(ErrorCode::Unauthorized)
        ));
        gcx.shutdown_flag
            .store(true, std::sync::atomic::Ordering::Release);
        gcx.event_bus.close();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn project_browser_routes_need_no_credentials_in_any_mode() {
        for daemon_managed in [false, true] {
            let (_app, router, _project) = harness(daemon_managed).await;
            for peer in [None, Some("192.0.2.5:8080"), Some("127.0.0.1:8080")] {
                let mut req = request("resize", Body::from(r#"{"width":800,"height":600}"#));
                req.headers_mut().insert(
                    header::ORIGIN,
                    HeaderValue::from_static("http://devbox.lan:8001"),
                );
                if let Some(peer) = peer {
                    req.extensions_mut().insert(axum::extract::ConnectInfo(
                        peer.parse::<std::net::SocketAddr>().unwrap(),
                    ));
                }
                let response = router.clone().oneshot(req).await.unwrap();
                assert_eq!(
                    response.status(),
                    StatusCode::NOT_FOUND,
                    "{daemon_managed} {peer:?}"
                );
                assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn scope_follows_the_session_project_when_the_cli_folder_is_empty() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        assert!(gcx.cmdline.workspace_folder.is_empty());
        let project = tempfile::tempdir().unwrap();
        let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
        assert!(matches!(
            bus_status(&app).await,
            (BusStatus::Unavailable, None)
        ));
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![project.path().into()];
        let value = ready_status(&app).await;
        let expected = ProjectBrowserScope::from_source_root(project.path()).unwrap();
        assert_eq!(value["project_id"], expected.project_id());
        assert_eq!(scope(&app).await.unwrap(), expected);
        assert_eq!(
            crate::integrations::browser_runtime::project_browser::current_project_scope(&app)
                .await
                .unwrap(),
            expected
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn managed_worker_scope_stays_on_its_pinned_project_root() {
        let mut gcx = crate::global_context::tests::make_test_gcx().await;
        let project_a = tempfile::tempdir().unwrap();
        let project_b = tempfile::tempdir().unwrap();
        {
            let cmdline = &mut Arc::get_mut(&mut gcx).unwrap().cmdline;
            cmdline.daemon_endpoint = "http://127.0.0.1:8488".into();
            cmdline.project_id = PROJECT_ID.into();
            cmdline.workspace_folder = project_a.path().to_str().unwrap().into();
        }
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![project_a.path().into()];
        let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
        let expected = ProjectBrowserScope::from_source_root(project_a.path()).unwrap();
        for roots in [vec![project_b.path().to_path_buf()], Vec::new()] {
            *gcx.documents_state.workspace_folders.lock().unwrap() = roots;
            assert_eq!(scope(&app).await.unwrap(), expected);
            let value = ready_status(&app).await;
            assert_eq!(value["project_id"], expected.project_id());
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn status_without_runtime_reports_not_running() {
        let (app, _router, _project) = harness(false).await;
        let value = ready_status(&app).await;
        assert_eq!(value["running"], false);
        assert_eq!(value["connected"], false);
        assert_eq!(value["tabs"], serde_json::json!([]));
        assert!(value["project_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty()));
    }

    #[tokio::test]
    async fn input_only_bus_refresh_is_scoped_and_does_not_change_no_runtime_status() {
        let (app, _router, _project) = harness(false).await;
        let (status, deadline) = bus_status(&app).await;
        assert!(deadline.is_none());
        let BusStatus::Ready(mut status) = status else {
            panic!("expected status for a scoped project without a running browser");
        };
        let original = status.clone();
        assert_eq!(refresh_bus_input(&app, &mut status).await, Some(None));
        assert_eq!(status, original);

        status.project_id = "foreign-project".into();
        let foreign = status.clone();
        assert_eq!(refresh_bus_input(&app, &mut status).await, None);
        assert_eq!(status, foreign);

        status = original;
        status.running = true;
        status.runtime_id = Some("retired-runtime".into());
        let retired = status.clone();
        assert_eq!(refresh_bus_input(&app, &mut status).await, None);
        assert_eq!(status, retired);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_refuses_input_before_needing_a_browser() {
        let (app, router, _project) = harness(false).await;
        let input =
            serde_json::json!({"runtime_id": "r", "tab_id": "t", "kind": "key", "key": "a"});
        assert_eq!(
            post(&router, "input", input.clone()).await.0,
            StatusCode::NOT_FOUND
        );

        app.runtime.shutdown_flag.store(true, Ordering::Relaxed);
        assert_eq!(
            post(&router, "input", input).await,
            (
                StatusCode::SERVICE_UNAVAILABLE,
                serde_json::json!({
                    "code": "engine_shutting_down",
                    "detail": "the engine is shutting down; the input was not sent",
                }),
            ),
        );
        let browser = ready_status(&app).await;
        assert_eq!(browser["running"], false);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn operations_require_a_running_project_browser() {
        let (_app, router, _project) = harness(false).await;
        for (path, body) in [
            ("tab", serde_json::json!({"op": "new"})),
            ("tab", serde_json::json!({"op": "new", "chat_id": "chat-a"})),
            ("tab", serde_json::json!({"op": "close", "tab_id": "t"})),
            ("navigate", serde_json::json!({"op": "reload"})),
            ("resize", serde_json::json!({"width": 800, "height": 600})),
            (
                "resize",
                serde_json::json!({"width": 800, "height": 600, "tab_id": "t"}),
            ),
            (
                "input",
                serde_json::json!({"runtime_id": "r", "tab_id": "t", "kind": "key", "key": "a"}),
            ),
        ] {
            let response = router
                .clone()
                .oneshot(request(path, Body::from(body.to_string())))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            let bytes = to_bytes(response.into_body()).await.unwrap();
            let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert!(value["detail"].as_str().unwrap().contains("not running"));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bad_requests_are_rejected_before_touching_a_browser() {
        let (_app, router, _project) = harness(false).await;
        let cases = [
            ("navigate", serde_json::json!({})),
            (
                "navigate",
                serde_json::json!({"url": "https://a.com", "op": "reload"}),
            ),
            ("navigate", serde_json::json!({"url": "file:///etc/passwd"})),
            ("navigate", serde_json::json!({"op": "sideways"})),
            ("tab", serde_json::json!({"op": "open"})),
            ("tab", serde_json::json!({"op": "select", "tab_id": "t"})),
            (
                "tab",
                serde_json::json!({"op": "new", "chat_id": "../escape"}),
            ),
            ("tab", serde_json::json!({"op": "new", "chat_id": ""})),
            ("tab", serde_json::json!({"op": "new", "tab_id": "t"})),
            ("tab", serde_json::json!({"op": "close"})),
            (
                "tab",
                serde_json::json!({"op": "close", "tab_id": "t", "chat_id": "chat-a"}),
            ),
            (
                "resize",
                serde_json::json!({"width": 800, "height": 600, "tab": "t"}),
            ),
            (
                "tab",
                serde_json::json!({"op": "new", "url": "javascript:1"}),
            ),
            ("resize", serde_json::json!({"width": 5, "height": 600})),
            (
                "input",
                serde_json::json!({"runtime_id": "r", "tab_id": "t", "kind": "click", "x": -4, "y": 1}),
            ),
            (
                "input",
                serde_json::json!({"runtime_id": "r", "tab_id": "t", "kind": "key", "key": "a", "modifiers": ["Hyper"]}),
            ),
            (
                "input",
                serde_json::json!({"runtime_id": "r", "tab_id": "t", "kind": "eval"}),
            ),
            (
                "input",
                serde_json::json!({"runtime_id": "r", "tab_id": "t", "kind": "key", "key": "NoSuchKey"}),
            ),
        ];
        for (path, body) in cases {
            let (status, _) = post(&router, path, body.clone()).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path} {body}");
        }
        let response = router
            .clone()
            .oneshot(request("tab", Body::from("{not json")))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    const LIVE_PAGE: &str = "data:text/html,<html><body style='margin:0'><div id=c style='font:80px sans-serif'>0</div><input id=i style='position:absolute;left:0;top:200px;width:300px;height:40px'><script>let n=0;function tick(){n++;document.getElementById('c').textContent=String(n);requestAnimationFrame(tick)}requestAnimationFrame(tick);document.addEventListener('mousedown',e=>{if(e.target.id!=='i')document.body.style.background='red'})</script></body></html>";

    fn eval_string(tab: &headless_chrome::Tab, expression: &str) -> String {
        tab.evaluate(expression, false)
            .unwrap()
            .value
            .and_then(|value| value.as_str().map(str::to_string))
            .unwrap_or_default()
    }

    async fn observe_page(tab: &headless_chrome::Tab, expression: &str, expected: &str) {
        let deadline = Instant::now() + Duration::from_secs(18);
        loop {
            let result =
                blocking_within(Duration::from_secs(2), || tab.evaluate(expression, false));
            match result {
                Ok(value)
                    if value.value.as_ref().and_then(serde_json::Value::as_str)
                        == Some(expected) =>
                {
                    return
                }
                Ok(value) if Instant::now() >= deadline => {
                    assert_eq!(
                        value.value.as_ref().and_then(serde_json::Value::as_str),
                        Some(expected)
                    );
                }
                Err(error) if !error.is::<CommandTimeout>() || Instant::now() >= deadline => {
                    panic!("reading {expression}: {error}");
                }
                _ => {}
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// A local HTTP endpoint whose single request is held until released, so a batch can be
    /// paused mid-step while other requests use the runtime.
    async fn held_request_server() -> (
        String,
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hold_url = format!("http://{}/hold", listener.local_addr().unwrap());
        let (arrived_tx, arrived_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = [0u8; 4096];
            let _ = stream.read(&mut buffer).await.unwrap();
            arrived_tx.send(()).unwrap();
            release_rx.await.unwrap();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await
                .unwrap();
        });
        (hold_url, arrived_rx, release_tx, server)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn pinned_switch_after_an_external_close_fails_with_real_chrome() {
        use crate::integrations::browser_controller::execute_request_with_runtime;
        use crate::integrations::browser_models::{parse_browser_action_request, TabTarget};
        use crate::integrations::browser_runtime::project_browser::chat_default_target;

        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let cache = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let mut gcx = crate::global_context::tests::make_test_gcx().await;
        Arc::get_mut(&mut gcx).unwrap().cache_dir = cache.path().to_path_buf();
        let app = crate::app_state::AppState::from_gcx(gcx).await;
        let scope = ProjectBrowserScope::from_source_root(project.path()).unwrap();
        let ensured = ensure_project_runtime(
            &app,
            &scope,
            crate::integrations::browser_runtime::BrowserLaunchOptions::headless(true),
            Instant::now() + START_DEADLINE,
        )
        .await
        .unwrap();
        let runtime = ensured.runtime.clone();
        let target = |chat: &'static str| {
            let runtime = runtime.clone();
            async move {
                let mut rt = runtime.lock().await;
                tokio::task::block_in_place(|| match chat_default_target(&mut rt, chat).unwrap() {
                    TabTarget::Id {
                        id,
                    } => id,
                    TabTarget::Active => panic!("{chat} must get a tab id"),
                })
            }
        };
        let tab_a = target("chat-a").await;
        let tab_b = target("chat-b").await;
        let (hold_url, arrived_rx, release_tx, server) = held_request_server().await;
        let request = parse_browser_action_request(serde_json::json!({
            "target": {"type": "id", "id": tab_a},
            "page_context": "none",
            "continue_on_error": true,
            "steps": [
                {"action": "http_request", "url": hold_url},
                {"action": "switch_tab", "tab": {"type": "active"}},
                {"action": "page_content"},
            ],
        }))
        .unwrap();
        let batch = tokio::spawn({
            let runtime = runtime.clone();
            async move { execute_request_with_runtime(runtime, request, &ImagePolicy::default()).await }
        });
        tokio::time::timeout(Duration::from_secs(30), arrived_rx)
            .await
            .unwrap()
            .unwrap();
        {
            let mut rt = runtime.lock().await;
            let tab = tab_by_id(&rt, &tab_a).unwrap();
            rt.select_tab_after_close(&tab_a);
            assert!(tokio::task::block_in_place(|| tab.close(false).unwrap()));
        }
        release_tx.send(()).unwrap();
        let report = tokio::time::timeout(Duration::from_secs(60), batch)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        server.await.unwrap();
        for index in [1, 2] {
            let step = &report.steps[index];
            assert!(
                !step.ok && step.data.is_none(),
                "after its tab was closed elsewhere the batch must not switch or read: {step:?}"
            );
        }
        assert!(tab_by_id(&*runtime.lock().await, &tab_b).is_some());
        drop((ensured, runtime));
        assert!(
            crate::integrations::browser_runtime::project_browser::stop_project_runtime(
                &app, &scope
            )
            .await
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn interleaved_chat_batches_stay_on_their_own_tabs_with_real_chrome() {
        use crate::integrations::browser_controller::execute_request_with_runtime;
        use crate::integrations::browser_models::{parse_browser_action_request, TabTarget};
        use crate::integrations::browser_runtime::project_browser::chat_default_target;

        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let cache = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let mut gcx = crate::global_context::tests::make_test_gcx().await;
        Arc::get_mut(&mut gcx).unwrap().cache_dir = cache.path().to_path_buf();
        let app = crate::app_state::AppState::from_gcx(gcx).await;
        let scope = ProjectBrowserScope::from_source_root(project.path()).unwrap();
        let ensured = ensure_project_runtime(
            &app,
            &scope,
            crate::integrations::browser_runtime::BrowserLaunchOptions::headless(true),
            Instant::now() + START_DEADLINE,
        )
        .await
        .unwrap();
        let runtime = ensured.runtime.clone();
        let (tab_a, tab_b) = {
            let mut rt = runtime.lock().await;
            tokio::task::block_in_place(|| {
                let TabTarget::Id {
                    id: a,
                } = chat_default_target(&mut rt, "chat-a").unwrap()
                else {
                    panic!("chat-a must get a tab id");
                };
                let TabTarget::Id {
                    id: b,
                } = chat_default_target(&mut rt, "chat-b").unwrap()
                else {
                    panic!("chat-b must get a tab id");
                };
                assert_ne!(a, b);
                for (id, marker) in [(&a, "page-a"), (&b, "page-b")] {
                    let tab = tab_by_id(&rt, id).unwrap();
                    tab.navigate_to(&format!("data:text/html,<p>{marker}</p>"))
                        .unwrap();
                    tab.wait_until_navigated().unwrap();
                }
                (a, b)
            })
        };

        let (hold_url, arrived_rx, release_tx, server) = held_request_server().await;

        let request_a = parse_browser_action_request(serde_json::json!({
            "target": {"type": "id", "id": tab_a},
            "page_context": "none",
            "continue_on_error": true,
            "steps": [
                {"action": "http_request", "url": hold_url},
                {"action": "page_content"},
                {"action": "close_tab"},
                {"action": "page_content"},
                {"action": "switch_tab", "tab": {"type": "active"}},
                {"action": "page_content"},
                {"action": "switch_tab", "tab": {"type": "id", "id": tab_a}},
            ],
        }))
        .unwrap();
        let batch_a = tokio::spawn({
            let runtime = runtime.clone();
            async move {
                execute_request_with_runtime(runtime, request_a, &ImagePolicy::default()).await
            }
        });
        tokio::time::timeout(Duration::from_secs(30), arrived_rx)
            .await
            .unwrap()
            .unwrap();

        let request_b = parse_browser_action_request(serde_json::json!({
            "target": {"type": "id", "id": tab_b},
            "page_context": "none",
            "steps": [{"action": "page_content"}],
        }))
        .unwrap();
        let report_b =
            execute_request_with_runtime(runtime.clone(), request_b, &ImagePolicy::default())
                .await
                .unwrap();
        assert!(report_b.ok, "{report_b:?}");
        assert!(report_b.steps[0].data.as_ref().unwrap()["html"]
            .as_str()
            .unwrap()
            .contains("page-b"));
        assert_eq!(
            runtime.lock().await.active_tab_target_id(),
            Some(tab_b.as_str()),
            "the peer batch moved the runtime's active tab"
        );

        release_tx.send(()).unwrap();
        let report_a = tokio::time::timeout(Duration::from_secs(60), batch_a)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        server.await.unwrap();
        assert!(
            report_a.steps[..3].iter().all(|step| step.ok),
            "{report_a:?}"
        );
        assert!(
            !report_a.steps[3].ok
                && report_a.steps[3].data.is_none()
                && report_a.steps[3]
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains("No active tab")),
            "a step after closing the batch's own tab must not read a peer tab: {:?}",
            report_a.steps[3]
        );
        for index in [4, 5, 6] {
            let step = &report_a.steps[index];
            assert!(
                !step.ok && step.data.is_none(),
                "switching or reading after the batch's tab closed must not reach another tab: {step:?}"
            );
        }
        assert_eq!(
            runtime.lock().await.active_tab_target_id(),
            Some(tab_b.as_str()),
            "the closed batch must not take over the peer's tab"
        );
        let html = report_a.steps[1].data.as_ref().unwrap()["html"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            html.contains("page-a") && !html.contains("page-b"),
            "page_content must read the batch's own tab: {html}"
        );
        assert_eq!(
            report_a.tab_id, None,
            "closing its tab must not move the batch to a peer tab"
        );
        {
            let rt = runtime.lock().await;
            assert!(
                tab_by_id(&rt, &tab_a).is_none(),
                "implicit close_tab must close the batch's tab"
            );
            assert!(
                tab_by_id(&rt, &tab_b).is_some(),
                "the peer chat's tab must survive"
            );
        }
        drop((ensured, runtime));
        assert!(
            crate::integrations::browser_runtime::project_browser::stop_project_runtime(
                &app, &scope
            )
            .await
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn status_after_a_mutation_survives_a_runtime_replacement_with_real_chrome() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let cache = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let mut gcx = crate::global_context::tests::make_test_gcx().await;
        Arc::get_mut(&mut gcx).unwrap().cache_dir = cache.path().to_path_buf();
        let app = crate::app_state::AppState::from_gcx(gcx).await;
        let scope = ProjectBrowserScope::from_source_root(project.path()).unwrap();
        let ensured = ensure_project_runtime(
            &app,
            &scope,
            crate::integrations::browser_runtime::BrowserLaunchOptions::headless(true),
            Instant::now() + START_DEADLINE,
        )
        .await
        .unwrap();
        let runtime_id = ensured.runtime_id.clone();
        let capture_now = || async {
            let mut rt = ensured.runtime.lock().await;
            capture_status(&mut rt, &runtime_id)
        };
        let (opened, active, capture) = {
            let mut rt = ensured.runtime.lock().await;
            let opened = tokio::task::block_in_place(|| {
                crate::integrations::browser_runtime::project_browser::open_project_tab(
                    &mut rt, None,
                )
                .unwrap()
            });
            let active = rt.get_active_tab().unwrap().get_target_id().to_string();
            (opened, active, capture_status(&mut rt, &runtime_id))
        };
        let opened_id = opened.get_target_id().to_string();
        let value = new_tab_status(&scope, capture, &opened_id, OpenNavigation::NotSent).unwrap();
        assert_eq!(value["new_tab_id"], opened_id.as_str());
        ensured
            .runtime
            .lock()
            .await
            .select_tab_after_close(&opened_id);
        tokio::task::block_in_place(|| opened.close(false).unwrap());
        let gone = new_tab_status(
            &scope,
            capture_now().await,
            &opened_id,
            OpenNavigation::NotSent,
        )
        .unwrap_err();
        assert_eq!(gone.status_code, StatusCode::CONFLICT, "{}", gone.message);
        assert!(gone.message.contains("closed"), "{}", gone.message);
        assert!(gone.message.contains(&opened_id) && gone.message.contains("not dispatched"));

        let capture = capture_now().await;
        ensured.runtime.lock().await.ownership.invalidate();
        let after = status_after_mutation(&app, &scope, capture)
            .await
            .expect("a dispatched mutation must not fail on its trailing status");
        assert_eq!(after["running"], false, "{after}");
        let replaced = new_tab_status(
            &scope,
            capture_now().await,
            &active,
            OpenNavigation::Acknowledged,
        )
        .unwrap_err();
        assert_eq!(replaced.status_code, StatusCode::CONFLICT);
        assert!(replaced.message.contains(&active) && replaced.message.contains("acknowledged"));
        assert!(
            replaced.message.contains("replaced"),
            "{}",
            replaced.message
        );

        drop(ensured);
        assert!(
            crate::integrations::browser_runtime::remove_browser_runtime(app.clone(), &runtime_id)
                .await
        );
    }

    async fn post_owned(
        router: axum::Router,
        path: &'static str,
        body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        let response = router
            .oneshot(request(path, Body::from(body.to_string())))
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body()).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    struct LiveProject {
        _cache: tempfile::TempDir,
        _project: tempfile::TempDir,
        app: crate::app_state::AppState,
        router: axum::Router,
        scope: ProjectBrowserScope,
        ensured: crate::integrations::browser_runtime::project_browser::EnsuredProjectRuntime,
    }

    impl LiveProject {
        async fn start() -> Self {
            Self::start_with_status(true).await
        }

        async fn start_with_status(start_bus: bool) -> Self {
            let cache = tempfile::tempdir().unwrap();
            let project = tempfile::tempdir().unwrap();
            let mut gcx = crate::global_context::tests::make_test_gcx().await;
            Arc::get_mut(&mut gcx).unwrap().cache_dir = cache.path().to_path_buf();
            *gcx.documents_state.workspace_folders.lock().unwrap() = vec![project.path().into()];
            let app = crate::app_state::AppState::from_gcx(gcx).await;
            let router = crate::http::routers::make_refact_http_server(app.clone());
            let scope = ProjectBrowserScope::from_source_root(project.path()).unwrap();
            let ensured = ensure_project_runtime(
                &app,
                &scope,
                crate::integrations::browser_runtime::BrowserLaunchOptions::headless(true),
                Instant::now() + START_DEADLINE,
            )
            .await
            .unwrap();
            if start_bus {
                crate::event_bus::browser_topics::start(&app);
            }
            Self {
                _cache: cache,
                _project: project,
                app,
                router,
                scope,
                ensured,
            }
        }

        async fn stop(self) {
            let Self {
                app,
                scope,
                ensured,
                ..
            } = self;
            drop(ensured);
            app.gcx
                .shutdown_flag
                .store(true, std::sync::atomic::Ordering::Release);
            app.gcx.event_bus.close();
            assert!(
                crate::integrations::browser_runtime::project_browser::stop_project_runtime(
                    &app, &scope
                )
                .await
            );
        }
    }

    async fn ready_status(app: &AppState) -> serde_json::Value {
        match bus_status(app).await.0 {
            BusStatus::Ready(payload) => status_json(&payload),
            BusStatus::Busy(payload, _) => panic!("browser busy: {payload:?}"),
            BusStatus::Unavailable => panic!("browser status unavailable"),
        }
    }

    fn bus_key(app: &AppState, topic: Topic, resource: Option<&str>) -> TopicKey {
        let mut key = crate::event_bus::project_key(&app.gcx, topic);
        if let refact_runtime_api::event_bus::Scope::Project {
            resource_id, ..
        } = &mut key.scope
        {
            *resource_id = resource.map(str::to_owned);
        }
        key
    }

    async fn subscribe_browser(app: &AppState, key: TopicKey) -> Result<Connection, ErrorCode> {
        let hub = &app.gcx.event_bus;
        let principal = Principal::new("engine-operator".into());
        let mut connection = hub.open(principal.clone(), crate::event_bus::identity(&app.gcx))?;
        let Some(WireRecord::Control(ControlEnvelope {
            record: ControlRecord::Hello(hello),
            ..
        })) = connection.next().await
        else {
            panic!("expected hello");
        };
        let admission = crate::event_bus::browser_topics::admit(app, &key).await;
        let control = serde_json::from_value(serde_json::json!({"connection_id": hello.connection_id, "request_id": 1, "replace": [key]})).unwrap();
        hub.commit_with_fresh_snapshots(
            &principal,
            control,
            |_| admission.map(|()| Partition::Project),
            |key| key.topic != Topic::BrowserStatus,
        )?;
        Ok(connection)
    }

    async fn status_until(
        connection: &mut Connection,
        matches: impl Fn(&serde_json::Value) -> bool,
    ) -> serde_json::Value {
        tokio::time::timeout(Duration::from_secs(12), async {
            loop {
                if let WireRecord::Data(record) = connection
                    .next()
                    .await
                    .expect("event bus connection closed")
                {
                    if record.topic == Topic::BrowserStatus
                        && record.data_type == DataType::Snapshot
                        && matches(&record.payload)
                    {
                        return record.payload;
                    }
                }
            }
        })
        .await
        .expect("no matching status snapshot before deadline")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn browser_status_tracks_tab_commands_on_the_same_subscription() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let mut observer =
            subscribe_browser(&live.app, bus_key(&live.app, Topic::BrowserStatus, None))
                .await
                .unwrap();
        let before = status_until(&mut observer, |payload| payload["connected"] == true).await;
        let count = before["tabs"].as_array().unwrap().len();
        let (code, opened) = post(&live.router, "tab", serde_json::json!({"op":"new"})).await;
        assert_eq!(code, StatusCode::OK, "{opened}");
        let tab = opened["new_tab_id"].as_str().unwrap();
        let (port, server) = page_server().await;
        let url = format!("http://127.0.0.1:{port}/status-test");
        let opened = status_until(&mut observer, |payload| {
            payload["tabs"]
                .as_array()
                .is_some_and(|tabs| tabs.iter().any(|item| item["tab_id"] == tab))
        })
        .await;
        assert_eq!(opened["tabs"].as_array().unwrap().len(), count + 1);
        let (code, payload) = post(
            &live.router,
            "navigate",
            serde_json::json!({"tab_id":tab,"url":url}),
        )
        .await;
        assert_eq!(code, StatusCode::OK, "{payload}");
        status_until(&mut observer, |payload| {
            payload["tabs"].as_array().is_some_and(|tabs| {
                tabs.iter()
                    .any(|item| item["tab_id"] == tab && item["url"] == url.as_str())
            })
        })
        .await;
        let (code, payload) = post(
            &live.router,
            "tab",
            serde_json::json!({"op":"close","tab_id":tab}),
        )
        .await;
        assert_eq!(code, StatusCode::OK, "{payload}");
        status_until(&mut observer, |payload| {
            payload["tabs"]
                .as_array()
                .is_some_and(|tabs| tabs.len() == count)
        })
        .await;
        server.abort();
        drop(observer);
        live.stop().await;
    }

    async fn frame_stream(app: &AppState, tab: &str) -> Result<Connection, ErrorCode> {
        subscribe_browser(app, bus_key(app, Topic::BrowserFrame, Some(tab))).await
    }

    async fn stream_record(body: &mut Connection) -> (serde_json::Value, hyper::body::Bytes) {
        tokio::time::timeout(Duration::from_secs(12), async {
            let mut parts = Vec::new();
            loop {
                match body.next().await.expect("event bus connection closed") {
                    WireRecord::Data(record) => match record.data_type {
                        DataType::Snapshot => {
                            let jpeg = base64::prelude::BASE64_STANDARD
                                .decode(record.payload["data"].as_str().unwrap())
                                .unwrap();
                            return (record.payload, jpeg.into());
                        }
                        DataType::SnapshotBegin => parts.clear(),
                        DataType::SnapshotChunk => parts.extend(
                            base64::prelude::BASE64_STANDARD
                                .decode(record.payload["data"].as_str().unwrap())
                                .unwrap(),
                        ),
                        DataType::SnapshotEnd => {
                            let frame: serde_json::Value = serde_json::from_slice(&parts).unwrap();
                            let jpeg = base64::prelude::BASE64_STANDARD
                                .decode(frame["data"].as_str().unwrap())
                                .unwrap();
                            return (frame, jpeg.into());
                        }
                        DataType::Unavailable | DataType::Gap => parts.clear(),
                        ref other => panic!("unexpected frame record: {other:?}"),
                    },
                    WireRecord::Control(ControlEnvelope {
                        record: ControlRecord::TopicError(error),
                        ..
                    }) => panic!("unexpected topic error: {error:?}"),
                    WireRecord::Control(_) => {}
                }
            }
        })
        .await
        .expect("no browser frame before deadline")
    }

    async fn frame_of(app: &AppState, tab: &str) -> serde_json::Value {
        stream_record(&mut frame_stream(app, tab).await.unwrap())
            .await
            .0
    }

    async fn wait_unavailable(stream: &mut Connection) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match stream.next().await.expect("event bus connection closed") {
                    WireRecord::Data(record) if record.data_type == DataType::Unavailable => return,
                    WireRecord::Control(ControlEnvelope {
                        record: ControlRecord::TopicError(error),
                        ..
                    }) => panic!("unexpected terminal error: {error:?}"),
                    _ => {}
                }
            }
        })
        .await
        .expect("no browser unavailable before deadline");
    }

    async fn wait_for_frame_error(stream: &mut Connection, expected: ErrorCode) {
        tokio::time::timeout(Duration::from_secs(12), async {
            loop {
                match stream.next().await.expect("event bus connection closed") {
                    WireRecord::Control(ControlEnvelope {
                        record: ControlRecord::TopicError(error),
                        ..
                    }) => {
                        assert_eq!(error.code, expected);
                        return;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("no browser topic error before deadline");
    }

    async fn busy_page(
        live: &LiveProject,
        html: &'static str,
    ) -> (
        Arc<headless_chrome::Tab>,
        tokio::task::JoinHandle<()>,
        Arc<tokio::sync::Notify>,
    ) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let busy = Arc::new(tokio::sync::Notify::new());
        let server = tokio::spawn({
            let busy = busy.clone();
            async move {
                axum::Server::from_tcp(listener)
                    .unwrap()
                    .serve(
                        Router::new()
                            .route(
                                "/",
                                axum::routing::get(
                                    move || async move { axum::response::Html(html) },
                                ),
                            )
                            .route(
                                "/busy",
                                axum::routing::get(move || async move {
                                    busy.notify_one();
                                }),
                            )
                            .into_make_service(),
                    )
                    .await
                    .unwrap();
            }
        });
        let tab = {
            let mut runtime = live.ensured.runtime.lock().await;
            blocking(|| {
                crate::integrations::browser_runtime::project_browser::open_project_tab(
                    &mut runtime,
                    None,
                )
                .unwrap()
            })
        };
        let (status, resized) = post(
            &live.router,
            "resize",
            serde_json::json!({
                "tab_id": tab.get_target_id(), "width": 640, "height": 480, "device_scale_factor": 2,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resized}");
        blocking(|| {
            tab.navigate_to(&url)
                .unwrap()
                .wait_until_navigated()
                .unwrap();
        });
        (tab, server, busy)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn tool_screencast_auto_stop_releases_render_demand_with_real_chrome() {
        use refact_browser::screencast::MAX_SESSION_DURATION_MS;

        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let runtime = &live.ensured.runtime;
        let scheduler = tokio::spawn(
            crate::integrations::browser_runtime::browser_visibility_background_task(
                live.app.clone(),
            ),
        );
        let (tab, server, _) = busy_page(&live, "<!doctype html><body>Static cast fixture").await;
        observe_page(&tab, "document.visibilityState", "hidden").await;
        let started = Instant::now();
        let report = tool_batch(
            runtime,
            tab.get_target_id(),
            serde_json::json!([{"action": "screencast_start", "max_width": 320, "max_height": 240}]),
        ).await.await.unwrap();
        assert!(report.ok, "{:?}", report.steps);
        assert_eq!(
            blocking(|| eval_string(&tab, "document.visibilityState")),
            "visible"
        );
        tokio::time::timeout(Duration::from_secs(40), async {
            while blocking(|| eval_string(&tab, "document.visibilityState")) != "hidden" {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        })
        .await
        .expect("the cast releases its visibility lease without explicit stop");
        assert!(started.elapsed() >= Duration::from_millis(MAX_SESSION_DURATION_MS));
        let rt = runtime.lock().await;
        let stopped = blocking(|| rt.screencast_manager.stop(&tab)).unwrap();
        assert!(stopped.auto_stopped);
        assert!(!stopped.frames.is_empty());
        drop(rt);
        server.abort();
        live.app.gcx.shutdown_flag.store(true, Ordering::Relaxed);
        scheduler.await.unwrap();
        drop(tab);
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn click_chord_and_text_are_sent_before_application_with_real_chrome() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let (tab, server, busy) = busy_page(
            &live,
            r#"<!doctype html><title>Busy input</title><input style="width:250px;height:100px">
                <script>
                    window.events = [];
                    for (const name of ['mousemove', 'mousedown', 'mouseup', 'click', 'keydown', 'keyup', 'input']) {
                        document.addEventListener(name, e => {
                            const value = e.key ?? e.data;
                            events.push([value ? e.type + ':' + value : e.type, Date.now()]);
                        });
                    }
                    const signal = new Worker(URL.createObjectURL(new Blob([
                        'onmessage = ({data}) => fetch(data)'
                    ], {type: 'text/javascript'})));
                    let count = 0;
                    function work() {
                        if (!count) signal.postMessage(location.origin + '/busy');
                        const end = performance.now() + 1500;
                        while (performance.now() < end) {}
                        document.body.dataset.frame = ++count;
                        if (events.length < 10 && count < 8) requestAnimationFrame(work);
                    }
                    window.startWork = () => requestAnimationFrame(work);
                </script>"#,
        )
        .await;
        blocking(|| eval_string(&tab, "startWork(); 'started'"));
        tokio::time::timeout(Duration::from_secs(10), busy.notified())
            .await
            .expect("busy animation started running");
        let mut sent_at = Vec::new();
        for mut body in [
            serde_json::json!({"kind": "click", "x": 60, "y": 60}),
            serde_json::json!({"kind": "key", "key": "k", "modifiers": ["Shift"]}),
            serde_json::json!({"kind": "text", "text": "!"}),
        ] {
            body["runtime_id"] = serde_json::json!(live.ensured.runtime_id);
            body["tab_id"] = serde_json::json!(tab.get_target_id());
            let (status, reply) = post(&live.router, "input", body).await;
            sent_at.push(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as u64,
            );
            assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
            assert_eq!(reply["input_delivery"], "sent");
        }
        let expected = "mousemove,mousedown,mouseup,click,keydown:Shift,keydown:k,input:k,keyup:k,keyup:Shift,input:!";
        observe_page(&tab, "events.map(([name]) => name).join(',')", expected).await;
        let events = blocking(|| eval_string(&tab, "JSON.stringify(events)"));
        let events: Vec<(String, u64)> = serde_json::from_str(&events).unwrap();
        assert_eq!(
            events
                .iter()
                .map(|event| event.0.as_str())
                .collect::<Vec<_>>()
                .join(","),
            expected
        );
        for (index, range) in [0..4, 4..9, 9..10].into_iter().enumerate() {
            assert!(events[range].iter().all(|(_, at)| *at >= sent_at[index]),
                "gesture {index} was handled before HTTP 202: sent at {sent_at:?}; page events {events:?}");
        }
        assert_eq!(
            blocking(|| eval_string(&tab, "document.querySelector('input').value")),
            "k!"
        );
        drop(tab);
        server.abort();
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn pane_dpr_sharpens_real_pixels_and_fences_spatial_input() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let runtime_id = live.ensured.runtime_id.as_str();
        let tab = {
            let mut rt = live.ensured.runtime.lock().await;
            blocking(|| {
                crate::integrations::browser_runtime::project_browser::open_project_tab(
                    &mut rt, None,
                )
            })
            .unwrap()
        };
        let tab_id = tab.get_target_id().as_str();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(axum::Server::from_tcp(listener).unwrap().serve(
            Router::new()
                .route("/start", axum::routing::get(|| async {
                    axum::response::Html(concat!(
                        "<!doctype html><title>First local page</title><style>",
                        "body{margin:0}#stripes{height:60px;background:repeating-linear-gradient(90deg,#000 0 .5px,#fff .5px 1px)}",
                        "#field,#link{position:absolute;left:120px}#field{top:100px}#link{top:200px}",
                        "</style><div id=stripes></div><input id=field aria-label=Field>",
                        "<a id=link href=/next>Open local next page</a>",
                    ))
                }))
                .route("/next", axum::routing::get(|| async {
                    axum::response::Html("<!doctype html><title>Next local page</title><h1>Next</h1>")
                }))
                .into_make_service(),
        ));
        let resize = |id: &str, dpr| {
            post(
                &live.router,
                "resize",
                serde_json::json!({
                    "runtime_id": id, "tab_id": tab_id, "width": 641, "height": 479, "device_scale_factor": dpr,
                }),
            )
        };
        let (status, invalid) = resize("retired", 2.0).await;
        assert_eq!(status, StatusCode::CONFLICT, "{invalid}");
        assert!(live
            .ensured
            .runtime
            .lock()
            .await
            .pane
            .tab_size(tab_id)
            .is_none());
        assert_eq!(resize(runtime_id, 1.0).await.0, StatusCode::OK);
        let (status, nav) = post(
            &live.router,
            "navigate",
            serde_json::json!({
                "url": format!("{base}/start"), "tab_id": tab_id,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "navigation ACK: {nav}");
        let mut body = frame_stream(&live.app, tab_id).await.unwrap();
        async fn matching(
            body: &mut Connection,
            (dpr, width, title): (f64, u32, &str),
        ) -> (serde_json::Value, hyper::body::Bytes) {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let (frame, jpeg) = stream_record(body).await;
                    assert_ne!(
                        frame["type"], "error",
                        "waiting for {title} at DPR {dpr}, width {width}: {frame}"
                    );
                    if frame["title"] == title
                        && frame["viewport"]["device_scale_factor"] == dpr
                        && frame["width"]
                            .as_u64()
                            .is_some_and(|w| w >= u64::from(width))
                    {
                        assert_eq!(frame["viewport"]["width"], 641.0);
                        assert_eq!(frame["viewport"]["height"], 479.0);
                        return (frame, jpeg);
                    }
                }
            })
            .await
            .unwrap_or_else(|_| panic!("no frame for {title} at DPR {dpr}, width {width}"))
        }
        let (old, soft) = matching(&mut body, (1.0, 641, "First local page")).await;
        let old_token = old["spatial_revision"].as_str().unwrap();
        let (status, resized) = resize(runtime_id, 2.0).await;
        assert_eq!(status, StatusCode::OK, "{resized}");
        assert_eq!(resized["viewport"]["device_scale_factor"], 2.0);
        let click = |token: &str, x, y| {
            post(
                &live.router,
                "input",
                serde_json::json!({
                    "runtime_id": runtime_id, "tab_id": tab_id, "kind": "click",
                    "spatial_revision": token, "x": x, "y": y,
                }),
            )
        };
        let (status, stale) = click(old_token, 130.0, 207.0).await;
        assert_eq!(status, StatusCode::CONFLICT, "{stale}");
        assert_eq!(
            stale["detail"],
            "stale browser frame; the input was not sent"
        );
        assert_eq!(
            blocking(|| eval_string(&tab, "document.title")),
            "First local page"
        );
        let (sharp, jpeg) = matching(&mut body, (2.0, 1282, "First local page")).await;
        let latest = sharp["spatial_revision"].as_str().unwrap();
        assert_ne!(old_token, latest);
        let soft = image::load_from_memory(&soft).unwrap().to_luma8();
        let sharp = image::load_from_memory(&jpeg).unwrap().to_luma8();
        assert_eq!(soft.dimensions(), (641, 479));
        assert_eq!(sharp.dimensions(), (1282, 958));
        let contrast = |image: &image::GrayImage| {
            let values = (16..24)
                .map(|x| image.get_pixel(x, 20).0[0])
                .collect::<Vec<_>>();
            values.iter().max().unwrap() - values.iter().min().unwrap()
        };
        assert!(
            contrast(&sharp) > 190 && contrast(&soft) < 50,
            "the larger frame contains actual half-CSS-pixel detail"
        );
        let click_painted = |x, y| click(latest, x * 641.0 / 1282.0, y * 479.0 / 958.0);
        assert_eq!(click_painted(260.0, 222.0).await.0, StatusCode::ACCEPTED);
        let (status, typed) = post(
            &live.router,
            "input",
            serde_json::json!({
                "runtime_id":runtime_id,"tab_id":tab_id,"kind":"text","text":"some text",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{typed}");
        observe_page(&tab, "document.getElementById('field').value", "some text").await;
        matching(&mut body, (2.0, 1282, "First local page")).await;
        let started = Instant::now();
        let (status, ack) = click_painted(260.0, 414.0).await;
        let gesture_ack = started.elapsed();
        assert_eq!(
            status,
            StatusCode::ACCEPTED,
            "first link gesture receipt: {ack}"
        );
        assert!(started.elapsed() < RENDERER_DEADLINE);
        let (next, _) = matching(&mut body, (2.0, 1282, "Next local page")).await;
        assert_eq!(next["url"], format!("{base}/next"));
        assert_ne!(next["spatial_revision"], latest);
        eprintln!(
            "local link input ACK in {gesture_ack:?}; sharp destination paint in {:?}",
            started.elapsed()
        );
        drop(body);
        server.abort();
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn live_frame_subscription_fences_closes_and_maps_resizes_with_real_chrome() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let rt = &live.ensured.runtime;
        let runtime = &live.ensured.runtime_id;
        let title_prefix = format!("🎞{}", "x".repeat(509));
        let (tab, world) = {
            let mut rt = rt.lock().await;
            blocking(|| {
                let tab = crate::integrations::browser_runtime::project_browser::open_project_tab(
                    &mut rt, None,
                )
                .unwrap();
                let url = format!(
                    concat!(
                        "data:text/html;charset=utf-8,<!doctype html><title>{}🎞Static frame</title>",
                        "<style>html::-webkit-scrollbar{{width:80px}}body{{height:2000px}}</style>",
                        "<h1>Static</h1><!--{}-->"
                    ),
                    title_prefix,
                    "x".repeat(9000),
                );
                tab.navigate_to(&url)
                    .unwrap()
                    .wait_until_navigated()
                    .unwrap();
                (tab, rt.world_manager.clone())
            })
        };
        let tab_id = tab.get_target_id().as_str();
        assert!(matches!(
            frame_stream(&live.app, "absent").await,
            Err(ErrorCode::NotFound)
        ));
        let resize = |width, height| {
            post(
                &live.router,
                "resize",
                serde_json::json!({"width":width,"height":height,"tab_id":tab_id}),
            )
        };
        assert_eq!(resize(640, 480).await.0, StatusCode::OK);
        assert_eq!(
            blocking(|| eval_string(
                &tab,
                "String(innerWidth - document.documentElement.clientWidth)"
            )),
            "80",
            "the fixture must use a wider-than-default painted scrollbar"
        );

        let mut body = frame_stream(&live.app, tab_id).await.unwrap();
        let (frame, jpeg) = stream_record(&mut body).await;
        assert_eq!(frame["runtime_id"], runtime.as_str());
        assert_eq!(frame["tab_id"], tab_id);
        assert_eq!(
            frame["title"],
            format!("{title_prefix}\u{fffd}…"),
            "the sampler preserves intact Unicode and replaces a split surrogate before adding the ellipsis"
        );
        assert_eq!(
            frame["url"], "",
            "the sampler omits an oversized source URL whole"
        );
        assert_eq!(frame["viewport"]["width"], 640.0);
        let decoded = image::load_from_memory(&jpeg).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (640, 480));
        assert_eq!(
            (frame["width"].as_u64(), frame["height"].as_u64()),
            (Some(640), Some(480))
        );
        // Additional viewers share the producer instead of contending for the screencast.
        let mut peer = frame_stream(&live.app, tab_id).await.unwrap();
        let (peer_frame, _) = stream_record(&mut peer).await;
        assert_eq!(peer_frame["spatial_revision"], frame["spatial_revision"]);
        drop(peer);
        let report = tool_batch(
            rt,
            tab_id,
            serde_json::json!([
                {"action":"capture_frames","frame_count":2,"duration_ms":100},
                {"action":"screencast_start"}
            ]),
        )
        .await
        .await
        .unwrap();
        assert!(report.steps[0].ok, "{report:?}");
        let warnings = &report.steps[0].data.as_ref().unwrap()["warnings"];
        assert!(
            warnings.as_array().unwrap().iter().any(|warning| warning
                .as_str()
                .unwrap()
                .contains("captured with timed screenshots")),
            "{warnings}"
        );
        assert!(
            report.steps[1]
                .error
                .as_deref()
                .is_some_and(|error| error.contains("hide the pane")),
            "{report:?}"
        );
        assert_eq!(resize(500, 600).await.0, StatusCode::OK);
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let (frame, _) = stream_record(&mut body).await;
                assert_ne!(frame["type"], "error", "{frame}");
                if frame["viewport"]["width"] == 500.0 {
                    assert_eq!(frame["viewport"]["height"], 600.0, "{frame}");
                    break;
                }
            }
        })
        .await
        .expect("resize was reflected in stream metadata on a static page");

        let main_context = || {
            let tree = world.frame_tree(tab_id)?;
            tree.frame(tree.main_frame_id()?)?.utility_context.clone()
        };
        let initial_context = main_context().expect("the sampler evaluated in the isolated world");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let destination = format!("http://{}/destination", listener.local_addr().unwrap());
        let server = tokio::spawn(
            axum::Server::from_tcp(listener).unwrap().serve(
                Router::new()
                    .route(
                        "/destination",
                        axum::routing::get(|| async {
                            axum::response::Html(
                                "<!doctype html><title>Destination</title><h1 id=details>Details</h1>",
                            )
                        }),
                    )
                    .into_make_service(),
            ),
        );
        blocking(|| {
            tab.navigate_to(&destination)
                .unwrap()
                .wait_until_navigated()
                .unwrap();
        });
        let mut destination_context = None;
        for suffix in ["", "#details"] {
            if !suffix.is_empty() {
                blocking(|| tab.evaluate("location.hash = 'details'", false).unwrap());
            }
            let url = format!("{destination}{suffix}");
            tokio::time::timeout(Duration::from_secs(6), async {
                loop {
                    let (frame, _) = stream_record(&mut body).await;
                    assert_ne!(frame["type"], "error", "{frame}");
                    if frame["url"] == url {
                        assert_eq!(frame["title"], "Destination");
                        assert_eq!(frame["viewport"]["width"], 500.0);
                        break;
                    }
                }
            })
            .await
            .unwrap_or_else(|_| panic!("the same subscription must report {url}"));
            let context = main_context().expect("the sampler evaluated in the isolated world");
            if let Some(previous) = &destination_context {
                assert_eq!(&context, previous, "a fragment change keeps its world");
            } else {
                assert_ne!(context, initial_context, "a new document gets a new world");
                destination_context = Some(context);
            }
        }

        drop(body);
        let (stream, (resize_status, resized)) =
            tokio::time::timeout(Duration::from_secs(8), async {
                tokio::join!(frame_stream(&live.app, tab_id), resize(520, 610))
            })
            .await
            .expect("a new interest and resize complete");
        assert_eq!(resize_status, StatusCode::OK, "{resized}");
        let mut body = stream.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let (frame, _) = stream_record(&mut body).await;
                assert_ne!(frame["type"], "error", "{frame}");
                if frame["viewport"]["width"] == 520.0 {
                    assert_eq!(frame["viewport"]["height"], 610.0, "{frame}");
                    break;
                }
            }
        })
        .await
        .expect("the replacement stream delivers the resized viewport");
        let (status, closed) = post(
            &live.router,
            "tab",
            serde_json::json!({"op":"close","tab_id":tab_id}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{closed}");
        wait_for_frame_error(&mut body, ErrorCode::NotFound).await;
        assert!(matches!(
            frame_stream(&live.app, tab_id).await,
            Err(ErrorCode::NotFound)
        ));
        drop((tab, body));
        server.abort();
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn new_tab_is_acknowledged_while_a_peer_holds_the_runtime_with_real_chrome() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let runtime = live.ensured.runtime.clone();
        let (hold_url, arrived_rx, release_tx, server) = held_request_server().await;

        // The new tab's page load is held, so the handler is inside its critical section; the
        // peer then queues on the runtime mutex and takes it the moment that section ends.
        let opening = tokio::spawn(post_owned(
            live.router.clone(),
            "tab",
            serde_json::json!({"op": "new", "url": hold_url}),
        ));
        tokio::time::timeout(Duration::from_secs(10), arrived_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(
            runtime.try_lock().is_err(),
            "the handler must hold the runtime while it opens the tab"
        );
        let mut peer = Box::pin(runtime.clone().lock_owned());
        assert!(futures::poll!(peer.as_mut()).is_pending());
        release_tx.send(()).unwrap();
        let held = tokio::time::timeout(Duration::from_secs(10), peer)
            .await
            .expect("the peer takes the runtime when the handler's critical section ends");
        let (status, created) = tokio::time::timeout(Duration::from_secs(10), opening)
            .await
            .expect("the response must not wait for the peer to release the runtime")
            .unwrap();
        assert!(
            runtime.try_lock().is_err(),
            "the peer still holds the runtime"
        );
        assert_eq!(
            status,
            StatusCode::OK,
            "a tab opened while a peer holds the runtime must be acknowledged: {created}"
        );
        let new_tab_id = created["new_tab_id"].as_str().unwrap().to_string();
        assert!(created.get("busy").is_none(), "{created}");
        assert!(created["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tab| tab["tab_id"] == new_tab_id.as_str()));
        assert!(held.find_tab(&new_tab_id).is_some());
        drop(held);
        server.await.unwrap();
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn mutation_responses_leave_foreign_tab_adoption_to_status_with_real_chrome() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start_with_status(false).await;
        let runtime = live.ensured.runtime.clone();
        let stray = {
            let rt = runtime.lock().await;
            tokio::task::block_in_place(|| rt.browser.new_tab().unwrap())
        };
        let stray_id = stray.get_target_id().to_string();
        let adopted = |rt: &BrowserRuntime| rt.adopted_tab_target_ids.contains(&stray_id);
        assert!(!adopted(&*runtime.lock().await));

        let (status, navigated) = post(
            &live.router,
            "navigate",
            serde_json::json!({"op": "reload"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{navigated}");
        let (status, opened) = post(&live.router, "tab", serde_json::json!({"op": "new"})).await;
        assert_eq!(status, StatusCode::OK, "{opened}");
        for response in [&navigated, &opened] {
            assert!(response["tabs"]
                .as_array()
                .unwrap()
                .iter()
                .all(|tab| tab["tab_id"] != stray_id.as_str()));
        }
        assert!(
            !adopted(&*runtime.lock().await),
            "a mutation must not adopt tabs it did not open"
        );

        let listed = ready_status(&live.app).await;
        assert!(adopted(&*runtime.lock().await), "status adopts new tabs");
        assert!(listed["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tab| tab["tab_id"] == stray_id.as_str()));
        drop(stray);
        live.stop().await;
    }

    /// Serves a small page on every request until the test ends.
    async fn page_server() -> (u16, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut buffer = [0u8; 4096];
                    let _ = stream.read(&mut buffer).await;
                    let body = "<html><body><input id=i oninput=\"window.__typed=true\"><script>window.downs=0;window.ups=0;addEventListener('keydown',()=>downs++);addEventListener('keyup',()=>ups++)</script></body></html>";
                    let _ = stream
                        .write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            )
                            .as_bytes(),
                        )
                        .await;
                });
            }
        });
        (port, server)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn a_page_that_does_not_paint_never_blocks_other_tabs_with_real_chrome() {
        use crate::integrations::browser_runtime::project_browser::open_project_tab;

        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let runtime = live.ensured.runtime.clone();
        let runtime_id = live.ensured.runtime_id.clone();
        let (port, server) = page_server().await;
        const BUSY_MS: u64 = 12_000;
        let (stuck, stuck_server, busy) = busy_page(
            &live,
            r#"<!doctype html><input><script>
                window.downs = 0; window.ups = 0;
                addEventListener('keydown', () => downs++);
                addEventListener('keyup', () => ups++);
                const signal = new Worker(URL.createObjectURL(new Blob([
                    'onmessage = ({data}) => fetch(data)'
                ], {type: 'text/javascript'})));
                window.startWork = () => setTimeout(() => {
                    signal.postMessage(location.origin + '/busy');
                    const end = Date.now() + 12000;
                    while (Date.now() < end) {}
                }, 0);
            </script>"#,
        )
        .await;
        let other = open_served_tab(&runtime, format!("http://localhost:{port}/")).await;
        assert_eq!(
            blocking(|| eval_string(&other, "i.focus(); String(document.activeElement === i)")),
            "true"
        );
        let (stuck_id, other_id) = (
            stuck.get_target_id().to_string(),
            other.get_target_id().to_string(),
        );
        let mut observer =
            subscribe_browser(&live.app, bus_key(&live.app, Topic::BrowserStatus, None))
                .await
                .unwrap();
        let tab_input = |payload: &serde_json::Value| -> serde_json::Value {
            payload["tabs"]
                .as_array()
                .and_then(|tabs| tabs.iter().find(|tab| tab["tab_id"] == stuck_id.as_str()))
                .map(|tab| tab["input"].clone())
                .unwrap_or_default()
        };
        status_until(&mut observer, |payload| {
            tab_input(payload)["state"] == "ready"
        })
        .await;
        let busy_since = Instant::now();
        blocking(|| eval_string(&stuck, "startWork(); 'started'"));
        tokio::time::timeout(Duration::from_secs(6), busy.notified())
            .await
            .unwrap();

        let mut stalled = frame_stream(&live.app, &stuck_id).await.unwrap();
        let mut second = frame_stream(&live.app, &stuck_id).await.unwrap();
        let started = Instant::now();
        assert!(runtime_lock_is_free(&runtime).await);
        let frame = frame_of(&live.app, &other_id).await;
        assert_eq!(frame["tab_id"], other_id.as_str());
        let (status, typed) = post(
            &live.router,
            "input",
            serde_json::json!({"runtime_id": runtime_id, "tab_id": other_id, "kind": "text", "text": "hi"}),
        ).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{typed}");
        observe_page(&other, "i.value", "hi").await;
        assert!(started.elapsed() < Duration::from_millis(BUSY_MS));
        assert!(busy_since.elapsed() < Duration::from_millis(BUSY_MS));
        // Both viewers see the same transient outcome, not a competing capture error.
        tokio::join!(
            wait_unavailable(&mut stalled),
            wait_unavailable(&mut second)
        );
        drop(second);

        let key = |key: &str| {
            post(
                &live.router,
                "input",
                serde_json::json!({"runtime_id": runtime_id, "tab_id": stuck_id, "kind": "key", "key": key}),
            )
        };
        let (status, pressed) = key("a").await;
        assert_eq!(status, StatusCode::ACCEPTED, "{pressed}");
        assert_eq!(pressed["input_delivery"], "sent");
        assert_eq!(pressed["input"]["state"], "ready");
        let stalled_health = tab_input(
            &status_until(&mut observer, |payload| {
                tab_input(payload)["state"] == "stalled"
            })
            .await,
        );
        assert_eq!(stalled_health["reason"], "ack_timeout");
        assert!(stalled_health["oldest_pending_ms"].as_u64().unwrap() >= 3000);
        let (status, refused) = key("b").await;
        assert_eq!(status, StatusCode::CONFLICT, "{refused}");
        assert_eq!(refused["code"], "page_not_responding");
        assert_eq!(
            refused["detail"],
            "The page is not responding to browser input. This input was not sent."
        );
        assert_eq!(refused["runtime_id"], runtime_id);
        assert_eq!(refused["tab_id"], stuck_id);
        assert_eq!(refused["input"]["reason"], "ack_timeout");
        assert!(busy_since.elapsed() < Duration::from_millis(BUSY_MS));
        let other_frame = frame_of(&live.app, &other_id).await;
        assert_eq!(other_frame["tab_id"], other_id);
        assert!(busy_since.elapsed() < Duration::from_millis(BUSY_MS));
        let recovered_health = tab_input(
            &status_until(&mut observer, |payload| {
                tab_input(payload)["state"] == "ready"
            })
            .await,
        );
        assert_eq!(recovered_health["pending_events"], 0);
        assert!(
            recovered_health["revision"].as_u64().unwrap()
                > stalled_health["revision"].as_u64().unwrap()
        );
        observe_page(
            &stuck,
            "String(window.downs) + '/' + String(window.ups)",
            "1/1",
        )
        .await;
        let (status, resumed) = key("c").await;
        assert_eq!(status, StatusCode::ACCEPTED, "{resumed}");
        observe_page(
            &stuck,
            "String(window.downs) + '/' + String(window.ups)",
            "2/2",
        )
        .await;
        // A renderer/page event, not a client polling loop, wakes the suspended producer.
        tokio::task::block_in_place(|| {
            stuck
                .evaluate("document.title = 'Recovered paint'", false)
                .unwrap()
        });
        let (recovered, _) = stream_record(&mut stalled).await;
        assert_eq!(recovered["tab_id"], stuck_id);
        drop((stalled, observer));
        stuck_server.abort();
        server.abort();
        drop((stuck, other, runtime));
        live.stop().await;
    }

    async fn gate_of(runtime: &RuntimeArc, tab_id: &str) -> Arc<TabGate> {
        runtime.lock().await.tab_gate(tab_id)
    }

    async fn wait_for_gate_holder(runtime: &RuntimeArc, tab_id: &str, holder: GateUse) {
        let gate = gate_of(runtime, tab_id).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while gate.holder() != Some(holder) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the tab's gate must be taken");
    }

    async fn wait_for_dispatches(gate: &TabGate, count: usize) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while gate.waiting_dispatches() < count {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("dispatchers must reach the held gate before the test continues");
    }

    async fn runtime_lock_is_free(runtime: &RuntimeArc) -> bool {
        tokio::time::timeout(Duration::from_millis(500), async {
            while runtime.try_lock().is_err() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .is_ok()
    }

    async fn open_served_tab(runtime: &RuntimeArc, url: String) -> Arc<headless_chrome::Tab> {
        let mut rt = runtime.lock().await;
        tokio::task::block_in_place(|| {
            let tab = crate::integrations::browser_runtime::project_browser::open_project_tab(
                &mut rt, None,
            )
            .unwrap();
            tab.navigate_to(&url)
                .unwrap()
                .wait_until_navigated()
                .unwrap();
            tab
        })
    }

    fn start_busy_loop(tab: &headless_chrome::Tab, busy_ms: u64) -> Instant {
        tokio::task::block_in_place(|| {
            tab.evaluate(
                &format!(
                    "setTimeout(() => {{ const end = Date.now() + {busy_ms}; while (Date.now() < end) {{}} }}, 0); 0"
                ),
                false,
            )
            .unwrap();
        });
        Instant::now()
    }

    fn frame_pixels(frame: &serde_json::Value) -> (u32, u32) {
        let bytes = base64::prelude::BASE64_STANDARD
            .decode(frame["data"].as_str().unwrap())
            .unwrap();
        let image = image::load_from_memory(&bytes).unwrap();
        (image.width(), image.height())
    }

    fn inner_width(tab: &headless_chrome::Tab) -> String {
        tokio::task::block_in_place(|| eval_string(tab, "String(window.innerWidth)"))
    }

    async fn tool_batch(
        runtime: &RuntimeArc,
        tab_id: &str,
        steps: serde_json::Value,
    ) -> tokio::task::JoinHandle<crate::integrations::browser_models::ExecutionReport> {
        use crate::integrations::browser_controller::execute_request_with_runtime;
        use crate::integrations::browser_models::parse_browser_action_request;
        let request = parse_browser_action_request(serde_json::json!({
            "target": {"type": "id", "id": tab_id},
            "page_context": "none",
            "steps": steps,
        }))
        .unwrap();
        let runtime = runtime.clone();
        tokio::spawn(async move {
            execute_request_with_runtime(runtime, request, &ImagePolicy::default())
                .await
                .unwrap()
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn status_only_subscription_observes_tool_viewport_commit_and_reset() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let runtime = &live.ensured.runtime;
        let tab = runtime.lock().await.get_active_tab().unwrap();
        let id = tab.get_target_id();
        let mut observer =
            subscribe_browser(&live.app, bus_key(&live.app, Topic::BrowserStatus, None))
                .await
                .unwrap();
        let before = status_until(&mut observer, |payload| {
            payload["active_tab"] == id.as_str()
        })
        .await;
        assert_eq!(before["tool_viewport_override"], false);

        let report = tool_batch(
            runtime,
            id,
            serde_json::json!([
                {"action": "set_viewport", "width": 543, "height": 397},
            ]),
        )
        .await
        .await
        .unwrap();
        assert!(report.ok, "{report:?}");
        let applied = status_until(&mut observer, |payload| {
            payload["tool_viewport_override"] == true
        })
        .await;
        assert_eq!(applied["runtime_id"], before["runtime_id"]);
        assert_eq!(applied["active_tab"], id.as_str());
        assert_eq!(applied["viewport"]["width"].as_f64(), Some(543.0));
        assert_eq!(applied["viewport"]["height"].as_f64(), Some(397.0));

        let report = tool_batch(runtime, id, serde_json::json!([{"action": "reset"}]))
            .await
            .await
            .unwrap();
        assert!(report.ok, "{report:?}");
        let cleared = status_until(&mut observer, |payload| {
            payload["tool_viewport_override"] == false
        })
        .await;
        assert_eq!(cleared["runtime_id"], before["runtime_id"]);
        assert_eq!(cleared["active_tab"], id.as_str());
        drop((observer, tab));
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn viewport_writer_waits_for_a_chrome_tab_discovered_after_its_first_snapshot() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let runtime = live.ensured.runtime.clone();
        let tab = runtime.lock().await.get_active_tab().unwrap();
        let old_gate = gate_of(&runtime, tab.get_target_id()).await;
        let old_guard = old_gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        let writer = tool_batch(
            &runtime,
            tab.get_target_id(),
            serde_json::json!([
                {"action": "set_viewport", "width": 501, "height": 401}
            ]),
        )
        .await;
        wait_for_dispatches(&old_gate, 1).await;
        // Bypass engine adoption: this is a target Chrome knows about but the writer has not seen.
        let late = {
            let rt = runtime.lock().await;
            tokio::task::block_in_place(|| rt.open_tab()).unwrap()
        };
        let gate = gate_of(&runtime, late.get_target_id()).await;
        let current_width = inner_width(&late);
        assert_ne!(current_width, "501");
        let hold = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        drop(old_guard);
        wait_for_dispatches(&gate, 1).await;
        assert_eq!(inner_width(&late), current_width);
        drop(hold);
        let report = writer.await.unwrap();
        assert!(report.ok, "{report:?}");
        assert_eq!(inner_width(&late), "501");
        drop((tab, late, runtime));
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn fill_waits_before_stealing_focus_and_types_into_its_own_field() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let runtime = live.ensured.runtime.clone();
        let (port, server) = page_server().await;
        let tab = open_served_tab(&runtime, format!("http://127.0.0.1:{port}/")).await;
        tokio::task::block_in_place(|| {
            tab.evaluate(
                "i.insertAdjacentHTML('afterend', '<input id=j>'); i.focus(); 'ready'",
                false,
            )
            .unwrap()
        });
        let gate = gate_of(&runtime, tab.get_target_id()).await;
        let held = gate.acquire(GateUse::Input, Instant::now()).unwrap();
        let fill = tool_batch(&runtime, tab.get_target_id(), serde_json::json!([
            {"action": "fill", "locator": {"by": "css", "value": "#j"}, "text": "tool", "verify": true}
        ])).await;
        wait_for_dispatches(&gate, 1).await;
        // The owner types into a different field. Fill must not have run its focus/select yet.
        tokio::task::block_in_place(|| {
            assert_eq!(eval_string(&tab, "document.activeElement.id"), "i");
            Keyboard::new(CdpKeyboardDispatcher::new(&tab))
                .insert_text("human")
                .unwrap();
        });
        drop(held);
        let report = fill.await.unwrap();
        assert!(report.ok, "{report:?}");
        tokio::task::block_in_place(|| {
            assert_eq!(
                eval_string(&tab, "[i.value,j.value].join('|')"),
                "human|tool"
            )
        });
        server.abort();
        drop((tab, runtime));
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn locator_keyboard_actions_retain_focus_while_a_peer_queues() {
        use crate::integrations::browser_controller::focus_for_keyboard;
        use crate::integrations::browser_models::BrowserLocator;
        use refact_browser::tab_gate::enter_step_gates;

        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let runtime = live.ensured.runtime.clone();
        let (port, server) = page_server().await;
        let tab = open_served_tab(&runtime, format!("http://127.0.0.1:{port}/")).await;
        let id = tab.get_target_id().clone();
        let gate = gate_of(&runtime, &id).await;
        let world = runtime.lock().await.world_manager.clone();
        tokio::task::block_in_place(|| {
            tab.evaluate(
                "i.insertAdjacentHTML('afterend', '<input id=j>'); i.focus()",
                false,
            )
            .unwrap()
        });
        for (action, text) in [
            ("insert_text", "inserted"),
            ("press_sequentially", "pressed"),
        ] {
            tokio::task::block_in_place(|| {
                tab.evaluate("i.value=''; j.value=''; i.focus()", false)
                    .unwrap()
            });
            let tab_copy = tab.clone();
            let gate_copy = gate.clone();
            let world_copy = world.clone();
            let (focused_tx, focused_rx) = tokio::sync::oneshot::channel();
            let (type_tx, type_rx) = std::sync::mpsc::channel();
            let work = tokio::task::spawn_blocking(move || {
                let tab = tab_copy;
                let _scope = enter_step_gates(
                    vec![(tab.get_target_id().clone(), gate_copy)],
                    Instant::now() + Duration::from_secs(12),
                );
                let locator: BrowserLocator =
                    serde_json::from_value(serde_json::json!({"by":"css", "value":"#j"})).unwrap();
                let hold = focus_for_keyboard(
                    &tab,
                    &world_copy,
                    0,
                    &locator,
                    action,
                    None,
                    &mut Vec::new(),
                    &ImagePolicy::default(),
                )
                .unwrap();
                assert_eq!(eval_string(&tab, "document.activeElement.id"), "j");
                focused_tx.send(()).unwrap();
                type_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                let mut keyboard = Keyboard::new(CdpKeyboardDispatcher::new(&tab));
                match action {
                    "insert_text" => keyboard.insert_text(text).unwrap(),
                    _ => keyboard.press_sequentially(text, None).unwrap(),
                }
                drop(hold);
            });
            tokio::time::timeout(Duration::from_secs(8), focused_rx)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                gate.holder(),
                Some(GateUse::Tool),
                "{action} must still own focus before dispatch"
            );
            let competing = tool_batch(&runtime, &id, serde_json::json!([
                {"action":"fill", "locator":{"by":"css", "value":"#i"}, "text":"peer", "verify":true}
            ])).await;
            wait_for_dispatches(&gate, 1).await;
            type_tx.send(()).unwrap();
            work.await.unwrap();
            assert!(competing.await.unwrap().ok);
            assert_eq!(
                tokio::task::block_in_place(|| eval_string(&tab, "[i.value,j.value].join('|')")),
                format!("peer|{text}")
            );
        }
        server.abort();
        drop((tab, runtime));
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn passive_wait_does_not_restore_a_mouse_snapshot_and_two_presses_compose() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let runtime = live.ensured.runtime.clone();
        let (port, server) = page_server().await;
        let tab = open_served_tab(&runtime, format!("http://127.0.0.1:{port}/")).await;
        let id = tab.get_target_id();
        tokio::task::block_in_place(|| {
            tab.evaluate("window.events=[]; addEventListener('mousedown', e => events.push([e.clientX,e.clientY,e.buttons])); addEventListener('contextmenu', e => e.preventDefault()); 'ready'", false).unwrap()
        });
        let moved = tool_batch(
            &runtime,
            id,
            serde_json::json!([{"action":"mouse_move", "x":50, "y":60}]),
        )
        .await
        .await
        .unwrap();
        assert!(moved.ok, "{moved:?}");
        let passive = tool_batch(&runtime, id, serde_json::json!([
            {"action":"wait_for_function", "expression":"() => { document.documentElement.dataset.waiting = 'yes'; return document.documentElement.dataset.finish === 'yes'; }", "timeout_ms":15000}
        ])).await;
        tokio::time::timeout(Duration::from_secs(10), async {
            while tokio::task::block_in_place(|| {
                eval_string(&tab, "document.documentElement.dataset.waiting")
            }) != "yes"
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let gate = gate_of(&runtime, id).await;
        let held = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        let left = tool_batch(
            &runtime,
            id,
            serde_json::json!([{"action":"mouse_down", "button":"left"}]),
        )
        .await;
        let right = tool_batch(
            &runtime,
            id,
            serde_json::json!([{"action":"mouse_down", "button":"right"}]),
        )
        .await;
        wait_for_dispatches(&gate, 2).await;
        drop(held);
        for press in [left, right] {
            let report = press.await.unwrap();
            assert!(report.ok, "{report:?}");
        }
        tokio::task::block_in_place(|| {
            tab.evaluate("document.documentElement.dataset.finish='yes'", false)
                .unwrap()
        });
        let waited = passive.await.unwrap();
        assert!(waited.ok, "{waited:?}");
        let middle = tool_batch(
            &runtime,
            id,
            serde_json::json!([{"action":"mouse_down", "button":"middle"}]),
        )
        .await
        .await
        .unwrap();
        assert!(middle.ok, "{middle:?}");
        let logged = tokio::task::block_in_place(|| eval_string(&tab, "JSON.stringify(events)"));
        assert!(
            logged == "[[50,60,1],[50,60,3],[50,60,7]]"
                || logged == "[[50,60,2],[50,60,3],[50,60,7]]",
            "event sequence: {logged}"
        );
        server.abort();
        drop((tab, runtime));
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn project_tool_open_tab_keeps_old_viewport_and_input_live_while_loading() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let runtime = live.ensured.runtime.clone();
        let (port, server) = page_server().await;
        let old = open_served_tab(&runtime, format!("http://127.0.0.1:{port}/")).await;
        let id = old.get_target_id();
        let original_ua = tokio::task::block_in_place(|| eval_string(&old, "navigator.userAgent"));
        let (status, result) = post(
            &live.router,
            "resize",
            serde_json::json!({"tab_id":id,"width":630,"height":470}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{result}");
        let old_gate = gate_of(&runtime, id).await;
        let held = old_gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        let (url, arrived, release, holding_server) = held_request_server().await;
        const OWNER: &str = "opener-chat";
        const PEER: &str = "peer-chat";
        const ORIGINAL_OWNER: &str = "original-tab-chat";
        {
            let mut rt = runtime.lock().await;
            refact_browser::record_chat_tab_use(
                &mut rt.tab_meta,
                ORIGINAL_OWNER,
                std::slice::from_ref(id),
                Some(id),
                None,
                1,
            );
        }
        let work = runtime.clone();
        let gcx = live.app.gcx.clone();
        let request =
            crate::integrations::browser_models::parse_browser_action_request(serde_json::json!({
                "target":{"type":"id","id":id}, "page_context":"none",
                "steps":[{"action":"open_tab","url":url}]
            }))
            .unwrap();
        let opening = tokio::spawn(async move {
            crate::integrations::browser_controller::execute_request_with_project_chat(
                work,
                request,
                &ImagePolicy::default(),
                gcx,
                Some(OWNER),
            )
            .await
            .unwrap()
        });
        tokio::time::timeout(Duration::from_secs(5), arrived)
            .await
            .unwrap()
            .unwrap();
        let (pending_id, peer_id) = {
            use crate::integrations::browser_models::TabTarget;
            use crate::integrations::browser_runtime::project_browser::chat_default_target;
            let mut rt = runtime.lock().await;
            let pending = rt.active_tab_target_id().unwrap().to_owned();
            assert_ne!(&pending, id);
            let TabTarget::Id {
                id: peer,
            } = tokio::task::block_in_place(|| chat_default_target(&mut rt, PEER)).unwrap()
            else {
                panic!("the peer must resolve to a concrete tab");
            };
            assert_ne!(peer, pending, "peer must not claim the loading tool tab");
            assert_ne!(&peer, id);
            assert_eq!(rt.tab_meta[&pending].opened_by_chat.as_deref(), Some(OWNER));
            assert_eq!(rt.tab_meta[&peer].opened_by_chat.as_deref(), Some(PEER));
            assert_eq!(
                rt.tab_meta[id].opened_by_chat.as_deref(),
                Some(ORIGINAL_OWNER)
            );
            (pending, peer)
        };
        drop(held);
        assert!(!opening.is_finished());
        let (status, clicked) = post(
            &live.router,
            "input",
            serde_json::json!({
                "runtime_id": live.ensured.runtime_id, "tab_id":id,"kind":"click","x":20,"y":14
            }),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{clicked}");
        let (status, typed) = post(
            &live.router,
            "input",
            serde_json::json!({
                "runtime_id": live.ensured.runtime_id, "tab_id":id,"kind":"text","text":"human"
            }),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{typed}");
        release.send(()).unwrap();
        holding_server.await.unwrap();
        let plain = opening.await.unwrap();
        assert!(plain.ok, "{plain:?}");
        let plain_id = plain.tab_id.unwrap();
        assert_eq!(plain_id, pending_id);
        assert_ne!(plain_id, peer_id);
        let (status, resized) = post(
            &live.router,
            "resize",
            serde_json::json!({"tab_id":plain_id,"width":570,"height":420}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resized}");
        assert_eq!(resized["applied"], true, "{resized}");
        assert_eq!(inner_width(&old), "630");
        assert_eq!(
            tokio::task::block_in_place(|| eval_string(&old, "i.value")),
            "human"
        );
        let device = tool_batch(
            &runtime,
            id,
            serde_json::json!([{"action":"open_tab","device":"Desktop Chrome"}]),
        )
        .await
        .await
        .unwrap();
        assert!(device.ok, "{device:?}");
        let device_id = device.tab_id.unwrap();
        let frame = frame_of(&live.app, &device_id).await;
        assert_eq!(frame["viewport"]["width"], 1280.0);
        assert_eq!(frame["viewport"]["height"], 720.0);
        let rt = runtime.lock().await;
        assert!(rt.context_state.viewport.is_none() && rt.context_state.user_agent.is_none());
        let plain = rt.find_tab(&plain_id).unwrap();
        let device = rt.find_tab(&device_id).unwrap();
        drop(rt);
        assert_eq!(inner_width(&plain), "570");
        assert_eq!(inner_width(&old), "630");
        tokio::task::block_in_place(|| {
            assert_eq!(eval_string(&old, "navigator.userAgent"), original_ua);
            assert_eq!(eval_string(&plain, "navigator.userAgent"), original_ua);
            assert_eq!(
                eval_string(&device, "navigator.userAgent"),
                refact_browser::devices::lookup("Desktop Chrome")
                    .unwrap()
                    .user_agent
            );
        });
        server.abort();
        drop((old, plain, device, runtime));
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn navigation_acknowledges_dispatch_even_when_runtime_status_is_contended() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let runtime = live.ensured.runtime.clone();
        let (tab, fallback) = {
            let mut rt = runtime.lock().await;
            let tab = rt.get_active_tab().unwrap();
            (tab, capture_status(&mut rt, &live.ensured.runtime_id))
        };
        let (port, server) = page_server().await;
        let url = format!("http://127.0.0.1:{port}/accepted");
        tokio::task::block_in_place(|| {
            tab.navigate_to(&url)
                .unwrap()
                .wait_until_navigated()
                .unwrap()
        });
        assert_eq!(tab.get_url(), url);
        let locked = runtime.lock().await;
        let reply = tokio::time::timeout(
            Duration::from_secs(6),
            navigation_response(&live.app, &live.scope, &runtime, fallback),
        )
        .await
        .unwrap();
        assert_eq!(reply.status(), StatusCode::OK);
        let response: serde_json::Value =
            serde_json::from_slice(&to_bytes(reply.into_body()).await.unwrap()).unwrap();
        assert_eq!(response["runtime_id"], live.ensured.runtime_id);
        assert_eq!(response["url"], url);
        assert_eq!(response["active_tab"], tab.get_target_id().as_str());
        drop(locked);
        drop((tab, runtime));
        server.abort();
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn acknowledged_navigation_never_returns_the_replaced_generation_inventory() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let (port, server) = page_server().await;
        let old = live.ensured.runtime.clone();
        let old_id = live.ensured.runtime_id.clone();
        let (tab, fallback) = {
            let mut rt = old.lock().await;
            (
                rt.get_active_tab().unwrap(),
                capture_status(&mut rt, &old_id),
            )
        };
        let url = format!("http://127.0.0.1:{port}/old-generation");
        tokio::task::block_in_place(|| {
            tab.navigate_to(&url)
                .unwrap()
                .wait_until_navigated()
                .unwrap()
        });
        assert_eq!(tab.get_url(), url);
        old.lock().await.ownership.invalidate();
        let retired_capture = capture_status(&mut *old.lock().await, &old_id);
        let absent = navigation_response(&live.app, &live.scope, &old, retired_capture).await;
        assert_eq!(absent.status(), StatusCode::OK);
        let empty: serde_json::Value =
            serde_json::from_slice(&to_bytes(absent.into_body()).await.unwrap()).unwrap();
        assert_eq!(empty["running"], false);
        assert!(empty.get("runtime_id").is_none());
        assert_eq!(empty["tabs"], serde_json::json!([]));
        assert!(
            crate::integrations::browser_runtime::remove_browser_runtime(live.app.clone(), &old_id)
                .await
        );
        let replacement = ensure_project_runtime(
            &live.app,
            &live.scope,
            crate::integrations::browser_runtime::BrowserLaunchOptions::headless(true),
            Instant::now() + START_DEADLINE,
        )
        .await
        .unwrap();
        let new_id = replacement.runtime_id.clone();
        assert_ne!(old_id, new_id);
        let replacement_tab = replacement.runtime.lock().await.get_active_tab().unwrap();
        let sentinel = format!("http://127.0.0.1:{port}/replacement-sentinel");
        tokio::task::block_in_place(|| {
            replacement_tab
                .navigate_to(&sentinel)
                .unwrap()
                .wait_until_navigated()
                .unwrap()
        });
        assert_eq!(replacement_tab.get_url(), sentinel);
        let fallback_copy = capture_status(&mut *old.lock().await, &old_id);
        let held = replacement.runtime.lock().await;
        let busy = navigation_response(&live.app, &live.scope, &old, fallback_copy).await;
        drop(held);
        assert_eq!(busy.status(), StatusCode::OK);
        let busy: serde_json::Value =
            serde_json::from_slice(&to_bytes(busy.into_body()).await.unwrap()).unwrap();
        assert_eq!(busy["runtime_id"], new_id);
        assert_eq!(busy["running"], true);
        assert_eq!(busy["busy"], true);
        assert_eq!(busy["tabs"], serde_json::json!([]));
        assert_eq!(replacement_tab.get_url(), sentinel);
        let fallback_copy = capture_status(&mut *old.lock().await, &old_id);
        let registry = live.app.integrations.browser_runtimes.lock().await;
        let unknown = navigation_response(&live.app, &live.scope, &old, fallback_copy).await;
        drop(registry);
        assert_eq!(unknown.status(), StatusCode::OK);
        let unknown: serde_json::Value =
            serde_json::from_slice(&to_bytes(unknown.into_body()).await.unwrap()).unwrap();
        assert_eq!(unknown["running"], true);
        assert_eq!(unknown["busy"], true);
        assert_eq!(unknown["tabs"], serde_json::json!([]));
        assert!(unknown.get("runtime_id").is_none());
        let reply = navigation_response(&live.app, &live.scope, &old, fallback).await;
        assert_eq!(reply.status(), StatusCode::OK);
        let status: serde_json::Value =
            serde_json::from_slice(&to_bytes(reply.into_body()).await.unwrap()).unwrap();
        assert_eq!(status["runtime_id"], new_id);
        assert_eq!(
            status["active_tab"],
            replacement_tab.get_target_id().as_str()
        );
        assert_eq!(
            status["url"], sentinel,
            "navigation must not be replayed on replacement"
        );
        assert!(status["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["tab_id"] != tab.get_target_id().as_str()));
        server.abort();
        drop((old, tab, replacement, replacement_tab));
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn completed_renderer_work_is_fenced_against_tab_close_and_generation_replacement() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let runtime = live.ensured.runtime.clone();
        let (tab, fence) = {
            let rt = runtime.lock().await;
            let tab = rt.get_active_tab().unwrap();
            (tab.clone(), TabFence::new(&rt, tab))
        };
        let id = tab.get_target_id();
        assert!(blocking_within(RENDERER_DEADLINE, || {
            let gate = Arc::new(TabGate::default());
            let guard = gate.acquire(GateUse::Resize, Instant::now()).unwrap();
            apply_pane_viewport(&tab, &guard, validate_pane(630, 470, None).unwrap())
        })
        .is_ok());
        assert_eq!(inner_width(&tab), "630");
        tokio::task::block_in_place(|| assert!(tab.close(false).unwrap()));
        runtime.lock().await.select_tab_after_close(id);
        let closed = fence
            .lock(&runtime, "; the pane size was applied")
            .await
            .err()
            .unwrap();
        assert_eq!(closed.status_code, StatusCode::GONE);
        assert!(closed.message.ends_with("the pane size was applied"));
        assert_eq!(runtime.lock().await.pane.tab_size(id), None);
        runtime.lock().await.ownership.invalidate();
        let retired = fence
            .lock(&runtime, "; the input was sent")
            .await
            .err()
            .unwrap();
        assert_eq!(retired.status_code, StatusCode::CONFLICT);
        assert!(retired.message.ends_with("the input was sent"));
        let LiveProject {
            app,
            ensured,
            ..
        } = live;
        let runtime_id = ensured.runtime_id.clone();
        drop((tab, runtime, ensured));
        assert!(
            crate::integrations::browser_runtime::remove_browser_runtime(app, &runtime_id).await
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn frame_reports_the_current_document_title_after_navigation() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let runtime = live.ensured.runtime.clone();
        let (port, server) = page_server().await;
        let tab = open_served_tab(&runtime, format!("http://127.0.0.1:{port}/title")).await;
        let id = tab.get_target_id();
        tokio::task::block_in_place(|| {
            tab.evaluate("document.title='Round Eight Title'", false)
                .unwrap()
        });
        let frame = frame_of(&live.app, id).await;
        assert_eq!(frame["title"], "Round Eight Title");
        assert_eq!(frame["url"], format!("http://127.0.0.1:{port}/title"));
        server.abort();
        drop((tab, runtime));
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn same_tab_view_changes_wait_for_the_tab_gate_with_real_chrome() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let runtime = live.ensured.runtime.clone();
        let (port, server) = page_server().await;
        let tab = open_served_tab(&runtime, format!("http://127.0.0.1:{port}/")).await;
        let tab_id = tab.get_target_id().to_string();
        let (status, resized) = post(
            &live.router,
            "resize",
            serde_json::json!({"width": 640, "height": 480, "tab_id": tab_id}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resized}");
        let frame = frame_of(&live.app, &tab_id).await;
        assert_eq!(frame_pixels(&frame), (640, 480), "{}", frame["viewport"]);
        assert_eq!(frame["viewport"]["width"], 640.0);
        assert_eq!(frame["viewport"]["height"], 480.0);

        let held = gate_of(&runtime, &tab_id)
            .await
            .acquire(GateUse::Frame, Instant::now())
            .unwrap();
        let resize = tokio::spawn(post_owned(
            live.router.clone(),
            "resize",
            serde_json::json!({"width": 800, "height": 600, "tab_id": tab_id}),
        ));
        let tool = tool_batch(
            &runtime,
            &tab_id,
            serde_json::json!([{"action": "set_viewport", "width": 500, "height": 400}]),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert_eq!(
            inner_width(&tab),
            "640",
            "neither the pane resize nor the tool viewport may apply while a frame holds the tab"
        );
        assert!(!resize.is_finished() && !tool.is_finished());
        drop(held);
        let (status, resized) = resize.await.unwrap();
        assert_eq!(status, StatusCode::OK, "{resized}");
        let report = tool.await.unwrap();
        assert!(report.ok, "{report:?}");
        assert_eq!(
            inner_width(&tab),
            "500",
            "the tool viewport wins over the pane"
        );

        let frame = frame_of(&live.app, &tab_id).await;
        assert_eq!(frame_pixels(&frame), (500, 400), "{}", frame["viewport"]);
        assert_eq!(frame["viewport"]["width"], 500.0);
        assert_eq!(frame["viewport"]["height"], 400.0);
        let (status, resized) = post(
            &live.router,
            "resize",
            serde_json::json!({"width": 700, "height": 500, "tab_id": tab_id, "device_scale_factor": 2.0}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resized}");
        assert_eq!(resized["applied"], false);
        assert_eq!(resized["reason"], "tool_viewport_override_active");
        assert_eq!(resized["viewport"]["device_scale_factor"], 2.0);
        assert_eq!(
            runtime
                .lock()
                .await
                .pane
                .tab_size(&tab_id)
                .unwrap()
                .device_scale_factor,
            Some(2.0)
        );
        assert_ne!(
            blocking(|| eval_string(&tab, "String(devicePixelRatio)")),
            "2"
        );
        frame_of(&live.app, &tab_id).await;
        assert_eq!(
            inner_width(&tab),
            "500",
            "a frame never overrides a tool viewport"
        );
        server.abort();
        drop((tab, runtime));
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn tool_dispatches_wait_for_the_tab_gate_but_passive_waits_do_not_with_real_chrome() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let runtime = live.ensured.runtime.clone();
        let runtime_id = live.ensured.runtime_id.clone();
        let (port, server) = page_server().await;
        let tab = open_served_tab(&runtime, format!("http://127.0.0.1:{port}/")).await;
        let other = open_served_tab(&runtime, format!("http://localhost:{port}/")).await;
        let (tab_id, other_id) = (
            tab.get_target_id().to_string(),
            other.get_target_id().to_string(),
        );

        let held = gate_of(&runtime, &tab_id)
            .await
            .acquire(GateUse::Input, Instant::now())
            .unwrap();
        let navigation = tool_batch(
            &runtime,
            &tab_id,
            serde_json::json!([{"action": "navigate", "url": format!("http://127.0.0.1:{port}/next")}]),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let started = Instant::now();
        let frame = frame_of(&live.app, &other_id).await;
        assert_eq!(frame["tab_id"], other_id);
        let (status, value) = post(&live.router, "input", serde_json::json!({"runtime_id": runtime_id, "tab_id": other_id, "kind": "text", "text": "x"})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{value}");
        assert_eq!(ready_status(&live.app).await["connected"], true);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "other tabs must be served while one tab's gate is held, took {:?}",
            started.elapsed()
        );
        assert!(
            runtime_lock_is_free(&runtime).await,
            "the runtime lock must stay free"
        );
        assert!(!navigation.is_finished());
        assert!(
            !tab.get_url().ends_with("/next"),
            "a tool navigation must wait for the tab's gate"
        );
        drop(held);
        let report = tokio::time::timeout(Duration::from_secs(30), navigation)
            .await
            .unwrap()
            .unwrap();
        assert!(report.ok, "{report:?}");
        assert!(tab.get_url().ends_with("/next"), "{}", tab.get_url());

        let waiting = tool_batch(
            &runtime,
            &tab_id,
            serde_json::json!([{"action": "wait_for_function", "expression": "() => window.__typed === true", "timeout_ms": 15000}]),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let started = Instant::now();
        let frame = frame_of(&live.app, &tab_id).await;
        assert_eq!(frame["tab_id"], tab_id);
        for body in [
            serde_json::json!({"runtime_id": runtime_id, "tab_id": tab_id, "kind": "click", "x": 20, "y": 15}),
            serde_json::json!({"runtime_id": runtime_id, "tab_id": tab_id, "kind": "text", "text": "signed in"}),
        ] {
            let (status, typed) = post(&live.router, "input", body).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{typed}");
        }
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the Browser view must work during a tool wait, took {:?}",
            started.elapsed()
        );
        let report = tokio::time::timeout(Duration::from_secs(20), waiting)
            .await
            .unwrap()
            .unwrap();
        assert!(report.ok, "the wait must see the user's input: {report:?}");
        server.abort();
        drop((tab, other, runtime));
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn renderer_failures_report_closed_tabs_and_replaced_runtimes_with_real_chrome() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let runtime = live.ensured.runtime.clone();
        let runtime_id = live.ensured.runtime_id.clone();
        let (port, server) = page_server().await;
        let closing = open_served_tab(&runtime, format!("http://127.0.0.1:{port}/")).await;
        let replacing = open_served_tab(&runtime, format!("http://localhost:{port}/")).await;
        let (closing_id, replacing_id) = (
            closing.get_target_id().to_string(),
            replacing.get_target_id().to_string(),
        );

        let mut closing_frames = frame_stream(&live.app, &closing_id).await.unwrap();
        let mut replacing_frames = frame_stream(&live.app, &replacing_id).await.unwrap();
        stream_record(&mut closing_frames).await;
        stream_record(&mut replacing_frames).await;
        start_busy_loop(&closing, 10_000);
        let (status, closed) = post(
            &live.router,
            "tab",
            serde_json::json!({"op": "close", "tab_id": closing_id}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{closed}");
        wait_for_frame_error(&mut closing_frames, ErrorCode::NotFound).await;

        runtime.lock().await.ownership.invalidate();
        wait_unavailable(&mut replacing_frames).await;
        assert!(matches!(
            frame_stream(&live.app, &replacing_id).await,
            Err(ErrorCode::NotFound)
        ));
        drop((closing_frames, replacing_frames));
        server.abort();
        let LiveProject {
            app,
            ensured,
            ..
        } = live;
        drop((closing, replacing, runtime, ensured));
        assert!(
            crate::integrations::browser_runtime::remove_browser_runtime(app, &runtime_id).await
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn frames_during_a_browser_view_navigation_are_never_gateway_errors_with_real_chrome() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let runtime = live.ensured.runtime.clone();
        let tab = {
            let mut rt = runtime.lock().await;
            tokio::task::block_in_place(|| {
                crate::integrations::browser_runtime::project_browser::open_project_tab(
                    &mut rt, None,
                )
                .unwrap()
            })
        };
        let tab_id = tab.get_target_id().to_string();
        let (hold_url, arrived_rx, release_tx, server) = held_request_server().await;
        let mut stream = frame_stream(&live.app, &tab_id).await.unwrap();
        let (before, _) = stream_record(&mut stream).await;
        let navigation = tokio::spawn(post_owned(
            live.router.clone(),
            "navigate",
            serde_json::json!({"url": hold_url, "tab_id": tab_id}),
        ));
        arrived_rx.await.unwrap();
        release_tx.send(()).unwrap();
        let committed = tokio::time::timeout(Duration::from_secs(25), async {
            loop {
                let (frame, _) = stream_record(&mut stream).await;
                if frame["url"] == hold_url.as_str() {
                    return frame;
                }
            }
        })
        .await
        .expect("same subscription must recover after navigation");
        assert_ne!(committed["spatial_revision"], before["spatial_revision"]);
        drop(stream);
        let (status, navigated) = navigation.await.unwrap();
        assert_eq!(status, StatusCode::OK, "{navigated}");
        server.await.unwrap();
        drop((tab, runtime));
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn popup_wait_ignores_tabs_opened_by_others_with_real_chrome() {
        use crate::integrations::browser_controller::execute_request_with_runtime;
        use crate::integrations::browser_models::{parse_browser_action_request, TabTarget};
        use crate::integrations::browser_runtime::project_browser::chat_default_target;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let cache = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let mut gcx = crate::global_context::tests::make_test_gcx().await;
        Arc::get_mut(&mut gcx).unwrap().cache_dir = cache.path().to_path_buf();
        let app = crate::app_state::AppState::from_gcx(gcx).await;
        let scope = ProjectBrowserScope::from_source_root(project.path()).unwrap();
        let ensured = ensure_project_runtime(
            &app,
            &scope,
            crate::integrations::browser_runtime::BrowserLaunchOptions::headless(true),
            Instant::now() + START_DEADLINE,
        )
        .await
        .unwrap();
        let runtime = ensured.runtime.clone();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let (arrived_tx, mut arrived_rx) = tokio::sync::mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Notify::new());
        let server = tokio::spawn({
            let release = release.clone();
            async move {
                loop {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let arrived_tx = arrived_tx.clone();
                    let release = release.clone();
                    tokio::spawn(async move {
                        let mut buffer = [0u8; 4096];
                        let read = stream.read(&mut buffer).await.unwrap_or(0);
                        let held =
                            String::from_utf8_lossy(&buffer[..read]).starts_with("GET /hold");
                        let body = if held {
                            let released = release.notified();
                            let _ = arrived_tx.send(());
                            released.await;
                            "ok"
                        } else {
                            "<button id=open onclick=\"fetch('/hold').then(()=>window.open('about:blank'))\">open</button>"
                        };
                        let _ = stream
                            .write_all(
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                    body.len()
                                )
                                .as_bytes(),
                            )
                            .await;
                    });
                }
            }
        });
        let page = format!("{origin}/page");
        let tab_a = {
            let mut rt = runtime.lock().await;
            tokio::task::block_in_place(|| {
                let TabTarget::Id {
                    id,
                } = chat_default_target(&mut rt, "chat-a").unwrap()
                else {
                    panic!("chat-a must get a tab id");
                };
                let tab = tab_by_id(&rt, &id).unwrap();
                tab.navigate_to(&page).unwrap();
                tab.wait_until_navigated().unwrap();
                id
            })
        };
        let request = parse_browser_action_request(serde_json::json!({
            "target": {"type": "id", "id": tab_a},
            "page_context": "none",
            "steps": [
                {"action": "wait_for_popup", "timeout_ms": 15000},
                {"action": "click", "locator": {"by": "css", "value": "#open"}},
            ],
        }))
        .unwrap();
        let batch = tokio::spawn({
            let runtime = runtime.clone();
            async move { execute_request_with_runtime(runtime, request, &ImagePolicy::default()).await }
        });
        tokio::time::timeout(Duration::from_secs(30), arrived_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let unrelated = {
            let rt = runtime.lock().await;
            tokio::task::block_in_place(|| rt.open_tab().unwrap().get_target_id().to_string())
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        release.notify_waiters();
        let report = tokio::time::timeout(Duration::from_secs(60), batch)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        server.abort();
        assert!(report.ok, "{report:?}");
        let popup = report.steps[0].data.as_ref().unwrap()["tab_id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_ne!(
            popup, unrelated,
            "an unrelated tab must not satisfy the popup wait"
        );
        assert_eq!(
            runtime.lock().await.tab_openers[&popup].tab_id,
            tab_a,
            "the popup must be opened by the batch's tab"
        );
        drop((ensured, runtime));
        assert!(
            crate::integrations::browser_runtime::project_browser::stop_project_runtime(
                &app, &scope
            )
            .await
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn background_project_tabs_render_and_take_input_with_real_chrome() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let cache = tempfile::tempdir().unwrap();
        let mut gcx = crate::global_context::tests::make_test_gcx().await;
        let project = tempfile::tempdir().unwrap();
        {
            let gcx = Arc::get_mut(&mut gcx).unwrap();
            gcx.cache_dir = cache.path().to_path_buf();
            gcx.cmdline.workspace_folder = project.path().to_str().unwrap().into();
        }
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![project.path().into()];
        let app = crate::app_state::AppState::from_gcx(gcx).await;
        let router = crate::http::routers::make_refact_http_server(app.clone());
        let scope = ProjectBrowserScope::from_source_root(project.path()).unwrap();
        let ensured = ensure_project_runtime(
            &app,
            &scope,
            crate::integrations::browser_runtime::BrowserLaunchOptions::headless(true),
            Instant::now() + START_DEADLINE,
        )
        .await
        .unwrap();
        let runtime_id = ensured.runtime_id.clone();
        crate::event_bus::browser_topics::start(&app);

        let (status, resized) = post(
            &router,
            "resize",
            serde_json::json!({"width": 640, "height": 480}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resized}");
        let before = ready_status(&app).await;
        let first = before["active_tab"].as_str().unwrap().to_string();
        assert_eq!(before["tabs"][0]["opened_by_chat"], serde_json::Value::Null);
        assert!(before.get("migration").is_none());

        let (status, created) = post(
            &router,
            "tab",
            serde_json::json!({"op": "new", "chat_id": "chat-live-1"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created}");
        let second = created["new_tab_id"].as_str().unwrap().to_string();
        assert_ne!(second, first);
        assert_eq!(
            created["active_tab"],
            first.as_str(),
            "op new must keep the active tab"
        );
        let entry = created["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tab| tab["tab_id"] == second.as_str())
            .unwrap()
            .clone();
        assert_eq!(entry["opened_by_chat"], "chat-live-1");
        assert_eq!(entry["last_chat"], "chat-live-1");
        assert!(entry["last_used_ms"].as_u64().is_some());
        assert_eq!(entry["active"], false);
        assert_eq!(entry["name"], serde_json::Value::Null);

        let (first_tab, second_tab, browser) = {
            let rt = ensured.runtime.lock().await;
            (
                tab_by_id(&rt, &first).unwrap(),
                tab_by_id(&rt, &second).unwrap(),
                rt.browser.clone(),
            )
        };
        tokio::task::block_in_place(|| {
            for tab in [&first_tab, &second_tab] {
                tab.navigate_to(LIVE_PAGE).unwrap();
                tab.wait_until_navigated().unwrap();
            }
            let shared_window = browser.new_tab().unwrap();
            shared_window.navigate_to(LIVE_PAGE).unwrap();
            shared_window.wait_until_navigated().unwrap();
            std::thread::sleep(Duration::from_millis(500));
            eprintln!(
                "evidence: plain new_tab visibility={} rAF counter={} (shares a window); project tabs: first={} second={}",
                eval_string(&shared_window, "document.visibilityState"),
                eval_string(&shared_window, "document.getElementById('c').textContent"),
                eval_string(&first_tab, "document.visibilityState"),
                eval_string(&second_tab, "document.visibilityState"),
            );
            let _ = shared_window.close(false);
            for tab in [&first_tab, &second_tab] {
                assert_eq!(eval_string(tab, "document.visibilityState"), "visible");
                let before = eval_string(tab, "document.getElementById('c').textContent");
                std::thread::sleep(Duration::from_millis(300));
                let after = eval_string(tab, "document.getElementById('c').textContent");
                assert!(
                    after.parse::<u64>().unwrap() > before.parse::<u64>().unwrap() + 3,
                    "rAF must keep running in every project tab: {before} -> {after}"
                );
            }
        });

        let frame_a = frame_of(&app, &first).await;
        assert_eq!(frame_a["tab_id"], first.as_str());
        assert_eq!(frame_a["viewport"]["width"], 640.0);
        let mut stream_b = frame_stream(&app, &second).await.unwrap();
        let (frame_b1, _) = stream_record(&mut stream_b).await;
        assert_eq!(frame_b1["tab_id"], second.as_str());
        assert_eq!(
            frame_b1["viewport"]["width"], 640.0,
            "pane size applies to the viewed tab"
        );
        let frame_b2 = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let (frame, _) = stream_record(&mut stream_b).await;
                if frame["data"] != frame_b1["data"] {
                    break frame;
                }
            }
        })
        .await
        .expect("background tab frames must advance");
        drop(stream_b);
        assert_ne!(
            frame_b1["data"], frame_b2["data"],
            "background tab frames must be live"
        );

        let (status, clicked) = post(
            &router,
            "input",
            serde_json::json!({"runtime_id": runtime_id, "tab_id": second, "kind": "click", "x": 500, "y": 400}),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{clicked}");
        let (status, _) = post(
            &router,
            "input",
            serde_json::json!({"runtime_id": runtime_id, "tab_id": second, "kind": "click", "x": 20, "y": 215}),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let (status, typed) = post(
            &router,
            "input",
            serde_json::json!({"runtime_id": runtime_id, "tab_id": second, "kind": "text", "text": "hello"}),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{typed}");
        observe_page(&second_tab, "getComputedStyle(document.body).backgroundColor+'|'+document.getElementById('i').value", "rgb(255, 0, 0)|hello").await;
        tokio::task::block_in_place(|| {
            assert_eq!(
                eval_string(&first_tab, "getComputedStyle(document.body).backgroundColor+'|'+document.getElementById('i').value"),
                "rgba(0, 0, 0, 0)|"
            );
        });
        let after_input = ready_status(&app).await;
        assert_eq!(after_input["active_tab"], first.as_str());

        let (status, created) = post(&router, "tab", serde_json::json!({"op": "new"})).await;
        assert_eq!(status, StatusCode::OK, "{created}");
        let retired = created["new_tab_id"].as_str().unwrap().to_string();
        let retired_tab = {
            let mut rt = ensured.runtime.lock().await;
            let tab = tab_by_id(&rt, &retired).unwrap();
            rt.select_tab_after_close(&retired);
            tab
        };
        for (path, body) in [
            (
                "resize",
                serde_json::json!({"width": 800, "height": 600, "tab_id": retired}),
            ),
            (
                "input",
                serde_json::json!({"runtime_id": runtime_id, "tab_id": retired, "kind": "key", "key": "a"}),
            ),
        ] {
            let (status, stale) = post(&router, path, body).await;
            assert_eq!(
                status,
                StatusCode::GONE,
                "a tab retired by close must answer 410 while Chrome still lists it: {path} {stale}"
            );
        }
        assert!(matches!(
            frame_stream(&app, &retired).await,
            Err(ErrorCode::NotFound)
        ));
        assert!(matches!(
            frame_stream(&app, "missing").await,
            Err(ErrorCode::NotFound)
        ));
        let listed = ready_status(&app).await;
        assert!(
            listed["tabs"]
                .as_array()
                .unwrap()
                .iter()
                .all(|tab| tab["tab_id"] != retired.as_str()),
            "{listed}"
        );
        tokio::task::block_in_place(|| retired_tab.close(false).unwrap());

        for (path, body) in [
            (
                "resize",
                serde_json::json!({"width": 800, "height": 600, "tab_id": "missing"}),
            ),
            (
                "navigate",
                serde_json::json!({"op": "reload", "tab_id": "missing"}),
            ),
            (
                "tab",
                serde_json::json!({"op": "close", "tab_id": "missing"}),
            ),
            (
                "input",
                serde_json::json!({"runtime_id": runtime_id, "tab_id": "missing", "kind": "key", "key": "a"}),
            ),
        ] {
            let (status, stale) = post(&router, path, body).await;
            assert_eq!(status, StatusCode::GONE, "{path} {stale}");
            assert!(
                stale["detail"].as_str().unwrap().contains("stale tab_id"),
                "{path} {stale}"
            );
        }
        let (status, _) = post(
            &router,
            "input",
            serde_json::json!({"runtime_id": "rt-old", "tab_id": second, "kind": "key", "key": "a"}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);

        let (third, fourth) = {
            let mut rt = ensured.runtime.lock().await;
            tokio::task::block_in_place(|| {
                use crate::integrations::browser_models::TabTarget;
                use crate::integrations::browser_runtime::project_browser::chat_default_target;
                assert_eq!(
                    chat_default_target(&mut rt, "chat-live-1").unwrap(),
                    TabTarget::Id {
                        id: second.clone()
                    }
                );
                assert_eq!(
                    chat_default_target(&mut rt, "chat-live-2").unwrap(),
                    TabTarget::Id {
                        id: first.clone()
                    },
                    "an unowned active tab is claimed by id"
                );
                assert_eq!(
                    rt.tab_meta[&first].last_chat.as_deref(),
                    Some("chat-live-2"),
                    "the claim is stamped before the runtime lock is released"
                );
                let TabTarget::Id {
                    id: fourth,
                } = chat_default_target(&mut rt, "chat-live-4").unwrap()
                else {
                    panic!("a claimed active tab must not be shared");
                };
                assert!(fourth != first && fourth != second);
                refact_browser::record_chat_tab_use(
                    &mut rt.tab_meta,
                    "chat-live-2",
                    &[],
                    Some(&first),
                    Some("Docs"),
                    1,
                );
                let TabTarget::Id {
                    id: third,
                } = chat_default_target(&mut rt, "chat-live-3").unwrap()
                else {
                    panic!("an owned active tab must not be claimed");
                };
                assert!(third != first && third != second);
                assert_eq!(rt.active_tab_target_id(), Some(first.as_str()));
                assert_eq!(
                    rt.tab_meta[&third].opened_by_chat.as_deref(),
                    Some("chat-live-3")
                );
                assert_eq!(
                    rt.list_tab_infos()
                        .iter()
                        .find(|tab| tab.id == first)
                        .unwrap()
                        .name
                        .as_deref(),
                    Some("Docs")
                );
                (third, fourth)
            })
        };

        for (tab, size) in [(&third, 700), (&fourth, 900)] {
            let (status, resized) = post(
                &router,
                "resize",
                serde_json::json!({"width": size, "height": 500, "tab_id": tab}),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{resized}");
        }
        let fourth_tab = tab_by_id(&*ensured.runtime.lock().await, &fourth).unwrap();
        assert!(tokio::task::block_in_place(|| fourth_tab
            .close(false)
            .unwrap()));
        let pruned = async {
            loop {
                let _ = ready_status(&app).await;
                if ensured
                    .runtime
                    .lock()
                    .await
                    .pane
                    .tab_size(&fourth)
                    .is_none()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), pruned)
            .await
            .expect("a tab closed outside the Browser API must lose its pane size");
        assert_eq!(
            ensured.runtime.lock().await.pane.tab_size(&third),
            Some(PaneMetrics {
                width: 700,
                height: 500,
                device_scale_factor: None
            }),
            "pruning must keep live tabs' sizes"
        );
        for tab in [&second, &third] {
            let (status, closed) = post(
                &router,
                "tab",
                serde_json::json!({"op": "close", "tab_id": tab}),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{closed}");
        }
        {
            let rt = ensured.runtime.lock().await;
            assert!(!rt.tab_meta.contains_key(&second));
            assert_eq!(rt.pane.tab_size(&third), None);
        }
        let (status, last) = post(
            &router,
            "tab",
            serde_json::json!({"op": "close", "tab_id": first}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{last}");
        drop((first_tab, second_tab, browser, ensured));
        assert!(
            crate::integrations::browser_runtime::project_browser::stop_project_runtime(
                &app, &scope
            )
            .await
        );
    }
}
