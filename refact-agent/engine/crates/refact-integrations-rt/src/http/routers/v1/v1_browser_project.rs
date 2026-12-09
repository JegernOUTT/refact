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
use axum::response::IntoResponse;
use axum::routing::post;
use axum::Router;
use headless_chrome::browser::transport::{
    CommandDeadlineGuard, CommandTimeout, ConnectionClosed, PendingTargetCall, TargetCallPoll,
};
use headless_chrome::protocol::cdp::{types::Method, Input, Page};
use hyper::Body;
use serde::Deserialize;
use tokio::sync::Mutex as AMutex;

use crate::app_state::AppState;
use crate::custom_error::ScratchError;
use crate::browser_settings;
use crate::integrations::browser_runtime::project_browser::{
    current_project_scope, ensure_project_runtime, find_project_runtime, pinned_project_scope,
    ProjectBrowserScope,
};
use crate::integrations::browser_runtime::BrowserRuntime;
use refact_browser::changes::{self, BrowserChange};
use refact_browser::shell::events::{AgentAccess, CloseReason, Initiator};
use refact_browser::shell::journal::HumanActivityKind;
use refact_browser::shell::tab_state::{self, Transition};
use refact_browser::tab_gate::{
    gate_use_label, CaptureState, GateUse, InputAcknowledgment, InputHealth, InputReason,
    InputReply, InputState, TabGate, TabGateGuard,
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

pub(crate) mod adoption;
pub(crate) mod frames;
#[cfg(test)]
mod input_activity_tests;
#[cfg(test)]
mod route_guard_tests;
pub mod shell;
mod status_cache;
#[cfg(test)]
mod tool_viewport_tests;
#[cfg(test)]
mod viewer_tests;
mod viewers;

const MAX_BODY_BYTES: usize = 64 * 1024;
const MAX_TEXT_CHARS: usize = 8192;
const MAX_URL_CHARS: usize = 8192;
const MAX_COORD: f64 = 20_000.0;
const MAX_WHEEL_DELTA: f64 = 10_000.0;
const MAX_PANE_ASPECT: u32 = 6;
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

pub fn router(app: AppState) -> Router<AppState> {
    Router::new()
        .route("/browser/project/start", post(handle_start))
        .route("/browser/project/tab", post(handle_tab))
        .route("/browser/project/navigate", post(handle_navigate))
        .route("/browser/project/input", post(handle_input))
        .route("/browser/project/resize", post(handle_resize))
        .route(
            "/browser/project/viewer/release",
            post(handle_viewer_release),
        )
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .route_layer(middleware::map_response(no_store))
        .merge(shell::router())
        .route_layer(middleware::from_fn_with_state(app, shell::guard::layer))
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

pub(super) struct DockError {
    error: ScratchError,
    code: Option<&'static str>,
    holder: Option<&'static str>,
}

impl From<ScratchError> for DockError {
    fn from(error: ScratchError) -> Self {
        Self {
            code: match error.status_code {
                StatusCode::UNPROCESSABLE_ENTITY => Some("invalid_request"),
                StatusCode::GONE => Some("tab_gone"),
                StatusCode::NOT_FOUND => Some("not_found"),
                StatusCode::BAD_GATEWAY => Some("browser_error"),
                _ => None,
            },
            error,
            holder: None,
        }
    }
}

impl DockError {
    fn coded(status: StatusCode, code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            error: fail(status, detail),
            code: Some(code),
            holder: None,
        }
    }
}

impl IntoResponse for DockError {
    fn into_response(self) -> axum::response::Response {
        match self.code {
            Some(code) if self.holder.is_some() => json_response(
                self.error.status_code,
                serde_json::json!({ "detail": self.error.message, "code": code, "holder": self.holder }),
            ).into_response(),
            Some(code) => shell::error(self.error.status_code, code, self.error.message),
            None => self.error.into_response(),
        }
    }
}

fn coded_conflict(code: &'static str, detail: impl Into<String>) -> DockError {
    DockError::coded(StatusCode::CONFLICT, code, detail)
}

pub(super) fn input_stale_response(failure: &InputDispatchFailure) -> Option<DockError> {
    failure.stale_frame.then(stale_frame)
}

pub(super) fn stale_frame() -> DockError {
    coded_conflict("stale_frame", "stale browser frame; the input was not sent")
}

/// Coordinates without a painted token also wait, after a capture Chrome answered late, until a
/// verified frame shows the view again.
pub(super) fn coordinate_capture_state(guard: &TabGateGuard, tokened: bool) -> CaptureState {
    if tokened {
        guard.capture_state()
    } else {
        guard.tokenless_capture_state()
    }
}

/// Coordinates cannot be trusted while a sharp capture may still be resizing the view.
pub(super) fn capture_refusal(state: CaptureState) -> Option<DockError> {
    match state {
        CaptureState::Clear => None,
        CaptureState::Pending => Some(coded_conflict(
            "capture_pending",
            "the browser view is being captured; the input was not sent",
        )),
        CaptureState::Unresolved => Some(coded_conflict(
            "capture_unresolved",
            "the browser view could not be verified; close and reopen the tab if this persists; \
             the input was not sent",
        )),
    }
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
pub(super) async fn scope(app: &AppState) -> Result<ProjectBrowserScope, ScratchError> {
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

pub(super) async fn lock_runtime(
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
    if width.max(height) > MAX_PANE_ASPECT * width.min(height) {
        return Err(format!(
            "pane aspect ratio must be at most {MAX_PANE_ASPECT}:1"
        ));
    }
    if dpr.is_some_and(|dpr| !dpr.is_finite() || !(0.25..=10.0).contains(&dpr)) {
        return Err("device_scale_factor must be finite and between 0.25 and 10".into());
    }
    if f64::from(width.max(height)) * dpr.unwrap_or(1.0) > 8192.0 {
        return Err("pane raster must not exceed 8192 pixels per side".into());
    }
    Ok(PaneMetrics {
        width,
        height,
        device_scale_factor: dpr,
        zoom: 1.0,
    })
}

fn zoomed_pane(unzoomed: PaneMetrics, zoom: Option<f64>) -> Result<(PaneMetrics, f64), String> {
    let Some(requested) = zoom else {
        return Ok((unzoomed, 1.0));
    };
    if !requested.is_finite() || !(0.25..=5.0).contains(&requested) {
        return Err("zoom must be finite and between 0.25 and 5".into());
    }
    let width = f64::from(unzoomed.width);
    let height = f64::from(unzoomed.height);
    let dpr = unzoomed.device_scale_factor.unwrap_or(1.0);
    let lower = 0.25_f64
        .max(width.max(height) / f64::from(MAX_PANE_SIDE))
        .max(0.25 / dpr);
    let upper = 5.0_f64
        .min(width.min(height) / f64::from(MIN_PANE_SIDE))
        .min(10.0 / dpr);
    let fit = |zoom: f64| {
        let width = (width / zoom).round() as u32;
        let height = (height / zoom).round() as u32;
        validate_pane(width, height, Some(dpr * zoom)).map(|size| PaneMetrics {
            zoom,
            ..size
        })
    };
    if let Ok(size) = fit(requested) {
        return Ok((size, requested));
    }
    let zoom = requested.clamp(lower, upper);
    if zoom == 1.0 {
        return Ok((unzoomed, zoom));
    }
    if let Ok(size) = fit(zoom) {
        return Ok((size, zoom));
    }
    // Rounding can cross the aspect or raster limit at a boundary; keep the nearest
    // valid step along the path from the unzoomed size.
    for step in 1..=64 {
        let candidate = zoom + (1.0 - zoom) * f64::from(step) / 64.0;
        if let Ok(size) = fit(candidate) {
            return Ok((size, candidate));
        }
    }
    Ok((unzoomed, 1.0))
}

fn publish_zoom(fence: &TabFence, zoom: f64) {
    use refact_browser::shell::events::{ShellEvent, TabPatch};
    if let Some(events) = fence.ownership.shell_events() {
        if events
            .tab(fence.tab.get_target_id())
            .is_some_and(|tab| tab.zoom == zoom)
        {
            return;
        }
        events.publish_in_epoch(
            fence.epoch,
            ShellEvent::TabUpdated {
                tab_id: fence.tab.get_target_id().clone(),
                patch: TabPatch {
                    zoom: Some(zoom),
                    ..TabPatch::default()
                },
            },
        );
        changes::notify(BrowserChange::Tabs);
    }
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

/// Sync a pending pane after visibility admission. A busy tab is left to its next frame.
pub(super) async fn sync_admitted_pane(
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
    let (size, _owner_write) = {
        let mut rt = fence.lock(runtime, BEFORE_SUFFIX).await?;
        if !Arc::ptr_eq(gate, &rt.tab_gate(tab_id)) {
            return Err(fence.replaced(BEFORE_SUFFIX));
        }
        let key = viewers::TabKey::new(fence.ownership.runtime_id(), tab_id);
        let owner_write = viewers::sync_for_write(&key, &mut rt, &fence.tab);
        let Some(size) = pane_to_apply(&rt, &guard, tab_id) else {
            return Ok(());
        };
        (size, owner_write)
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
    publish_zoom(fence, size.zoom);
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
    let (prefix, raw) = trimmed
        .strip_prefix("view-source:")
        .map_or(("", trimmed), |url| ("view-source:", url));
    let parsed = url::Url::parse(raw).map_err(|error| format!("invalid url: {error}"))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err("only http, https, about:blank and view-source:http(s) urls can be opened from the Browser tab".into());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("url must not contain credentials".into());
    }
    Ok(format!("{prefix}{parsed}"))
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

pub(super) fn finite_coord(name: &str, value: Option<f64>) -> Result<f64, String> {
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

pub(super) fn tab_by_id(
    runtime: &BrowserRuntime,
    tab_id: &str,
) -> Option<Arc<headless_chrome::Tab>> {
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
        tool_viewport_override: None,
        zoom: None,
        agent_access: None,
        initiator: None,
        opener_tab_id: None,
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

pub(super) async fn live_runtime(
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
    bool,
);

/// Runtime state for a status response, taken under the runtime lock without CDP reads.
struct StatusCapture {
    captured_at: Instant,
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
            let tool_override = tool_override_active(rt, Some(&info.id));
            (tab, info, meta, gate, tool_override)
        })
        .collect();
    let active = rt.get_active_tab();
    let pane = rt
        .pane
        .desired(active.as_ref().map(|tab| tab.get_target_id().as_str()));
    let tool_viewport_override =
        tool_override_active(rt, active.as_ref().map(|tab| tab.get_target_id().as_str()));
    StatusCapture {
        captured_at: Instant::now(),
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
/// whether its runtime was still the current generation afterwards. The viewport comes from the
/// latest frame of the active tab when one was measured for its document.
fn render_status(
    scope: &ProjectBrowserScope,
    capture: StatusCapture,
) -> (BrowserStatusPayload, bool, Option<Instant>) {
    let StatusCapture {
        captured_at,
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
        let shell = ownership.shell_events();
        let title_of = |tab: &headless_chrome::Tab| {
            shell
                .as_ref()
                .and_then(|events| events.tab(tab.get_target_id()))
                .filter(|state| !state.title.is_empty() && state.url == tab.get_url())
                .map(|state| state.title)
                .unwrap_or_else(|| tab_title(tab))
        };
        let (url, title, viewport) = match &active {
            Some(tab) => {
                let url = tab.get_url();
                let viewport = status_cache::viewport(tab, &url).or_else(|| {
                    tab.call_method(Page::GetLayoutMetrics(None))
                        .ok()
                        .map(|metrics| BrowserViewportSize {
                            width: metrics.css_visual_viewport.client_width,
                            height: metrics.css_visual_viewport.client_height,
                        })
                });
                (url, title_of(tab), viewport)
            }
            None => (String::new(), String::new(), None),
        };
        let now = Instant::now();
        let mut input_deadline = None;
        let tabs = tabs
            .into_iter()
            .map(|(tab, mut info, meta, gate, tool_override)| {
                info.url = tab.get_url();
                info.title = title_of(&tab);
                let connected =
                    ownership.is_connection_epoch(connection_epoch) && tab.is_transport_open();
                let (input, deadline) = gate.input_status(now, connection_epoch, connected);
                input_deadline = input_deadline.into_iter().chain(deadline).min();
                let shell = shell.as_ref().and_then(|events| events.tab(&info.id));
                let mut row = tab_status(&info, meta.as_ref(), Some(input));
                row.tool_viewport_override = Some(tool_override);
                row.agent_access = wire_name(
                    &meta
                        .as_ref()
                        .map(|meta| meta.agent_access)
                        .unwrap_or(AgentAccess::Shared),
                );
                row.initiator = wire_name(
                    &meta
                        .as_ref()
                        .map(|meta| meta.initiator)
                        .filter(|initiator| *initiator != Initiator::Unknown)
                        .or_else(|| shell.as_ref().map(|tab| tab.initiator))
                        .unwrap_or(Initiator::Unknown),
                );
                row.opener_tab_id = Some(
                    info.opener
                        .as_ref()
                        .map(|opener| opener.tab_id.clone())
                        .or_else(|| shell.as_ref().and_then(|tab| tab.opener_tab_id.clone())),
                );
                row.zoom = Some(if tool_override {
                    1.0
                } else {
                    shell.map_or(1.0, |tab| tab.zoom)
                });
                row
            })
            .collect::<Vec<_>>();
        (tabs, url, title, viewport, input_deadline)
    });
    let status = BrowserStatusPayload {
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
    };
    let current = ownership.is_connection_epoch(connection_epoch);
    if current {
        status_cache::store(scope, &ownership, connection_epoch, captured_at, &status);
    }
    (status, current, input_deadline)
}

fn wire_name(value: &impl serde::Serialize) -> Option<String> {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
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

/// The status of a runtime held by another operation: its last complete snapshot, marked busy,
/// while that snapshot still describes this project's current runtime generation and connection.
fn busy_runtime_status(scope: &ProjectBrowserScope, runtime_id: &str) -> BrowserStatusPayload {
    let record = crate::integrations::browser_runtime::runtime_owner_record(runtime_id);
    let current = record.as_ref().filter(|owner| {
        owner.is_current_generation()
            && owner.attached_chat_id().as_deref() == Some(scope.owner_id().as_str())
    });
    status_cache::busy_status(scope, current, Some(runtime_id))
}

/// The project browser's status: complete, superseded by a runtime replacement while it was
/// taken, or busy because the runtime stayed locked by another operation. Tabs Chrome opened
/// that are not adopted yet are handed to the shell adoption job, which adopts them without the
/// runtime lock; a runtime without that job adopts them here.
async fn status_snapshot(app: &AppState, scope: &ProjectBrowserScope) -> StatusSnapshot {
    let Some((runtime_id, runtime)) = find_project_runtime(app, scope).await else {
        return StatusSnapshot::Current(not_running_status(scope), None, None);
    };
    let Ok(mut rt) = tokio::time::timeout(UI_LOCK_WAIT, runtime.lock()).await else {
        return StatusSnapshot::Busy(busy_runtime_status(scope, &runtime_id), runtime);
    };
    let adoption_shutdown = &app.runtime.shutdown_flag;
    let pending = if rt.ownership.shell_adoption_wake().is_some() {
        (!adoption_shutdown.load(Ordering::Acquire)).then(|| adoption::unadopted_tabs(&rt))
    } else {
        blocking(|| {
            refact_browser::adopt_new_tabs(&mut rt, None);
        });
        None
    };
    let capture = capture_status(&mut rt, &runtime_id);
    let fence = (capture.ownership.clone(), capture.connection_epoch);
    drop(rt);
    if let Some(targets) = pending.filter(|_| {
        capture
            .ownership
            .is_connection_epoch(capture.connection_epoch)
    }) {
        adoption::schedule(
            scope,
            &runtime,
            &capture,
            targets,
            adoption_shutdown.clone(),
        );
    }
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
            viewers::sync(
                &viewers::TabKey::new(&ensured.runtime_id, tab.get_target_id()),
                &mut rt,
                &tab,
            );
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

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum OpenInitiator {
    User,
    Agent,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum TabBody {
    New {
        url: Option<String>,
        chat_id: Option<String>,
        opener_tab_id: Option<String>,
        #[serde(default)]
        background: bool,
        initiator: Option<OpenInitiator>,
    },
    Close {
        tab_id: String,
        #[serde(default)]
        run_unload_handlers: bool,
    },
    Duplicate {
        tab_id: String,
    },
    ReopenClosed {},
    SetAccess {
        tab_id: String,
        agent_access: AgentAccess,
    },
}

fn checked_url(raw: Option<&str>) -> Result<Option<String>, ScratchError> {
    raw.map(|url| validate_navigate_url(url).map_err(unprocessable))
        .transpose()
}

async fn handle_tab(
    State(app): State<AppState>,
    body: hyper::body::Bytes,
) -> Result<Response<Body>, DockError> {
    let post: TabBody = parse_body(&body)?;
    let new_url = match &post {
        TabBody::New {
            url,
            chat_id,
            ..
        } => {
            if let Some(chat_id) = chat_id {
                crate::chat::trajectories::validate_trajectory_id(chat_id)
                    .map_err(|_| unprocessable("invalid chat_id".into()))?;
            }
            checked_url(url.as_deref())?
        }
        _ => None,
    };
    let scope = scope(&app).await?;
    let (runtime_id, runtime) = live_runtime(&app, &scope).await?;
    let value = match post {
        TabBody::Close {
            tab_id,
            run_unload_handlers,
        } => {
            let (gate, fence) = {
                let mut rt = lock_runtime(&runtime).await?;
                let tab = tab_by_id(&rt, &tab_id).ok_or_else(stale_tab)?;
                (rt.tab_gate(&tab_id), TabFence::new(&rt, tab))
            };
            let _visibility = if run_unload_handlers {
                Some(fence.admit(&app, &scope, "the tab was not closed").await?)
            } else {
                None
            };
            let capture = {
                let _guard = if run_unload_handlers {
                    Some(take_gate(
                        &gate,
                        GateUse::Navigate,
                        "the tab was not closed",
                    )?)
                } else {
                    None
                };
                let mut rt = fence.lock(&runtime, "; the tab was not closed").await?;
                rt.touch();
                let pending = tab_state::pending_user_close_ids(&fence.ownership);
                let available = rt.live_tabs().into_iter().filter(|tab| {
                    tab.get_target_id() != &tab_id && !pending.contains(tab.get_target_id())
                });
                if available.count() == 0 {
                    return Err(fail(
                        StatusCode::CONFLICT,
                        "the last tab cannot be closed; navigate it instead",
                    )
                    .into());
                }
                tab_state::mark_close(&fence.ownership, &tab_id, CloseReason::User);
                match blocking_within(RENDERER_DEADLINE, || fence.tab.close(run_unload_handlers)) {
                    Ok(true) => {
                        if !run_unload_handlers {
                            rt.select_tab_after_close(&tab_id);
                            tab_state::target_destroyed(&fence.ownership, fence.epoch, &tab_id);
                        }
                    }
                    result => {
                        tab_state::clear_close(&fence.ownership, &tab_id);
                        let error = match result {
                            Err(error) => cdp(format!(
                                "The tab may have closed; check status before retrying. {error}"
                            )),
                            _ => fail(
                                StatusCode::BAD_GATEWAY,
                                "the browser refused to close the tab; it is still open",
                            ),
                        };
                        return Err(error.into());
                    }
                }
                capture_status(&mut rt, &runtime_id)
            };
            status_after_mutation(&app, &scope, capture).await?
        }
        TabBody::SetAccess {
            tab_id,
            agent_access,
        } => {
            let capture = {
                let mut rt = lock_runtime(&runtime).await?;
                tab_by_id(&rt, &tab_id).ok_or_else(stale_tab)?;
                rt.touch();
                let ownership = rt.ownership.clone();
                let meta = rt.tab_meta.entry(tab_id.clone()).or_default();
                meta.agent_access = agent_access;
                tab_state::sync_meta(&ownership, &tab_id, meta);
                changes::notify(BrowserChange::Tabs);
                capture_status(&mut rt, &runtime_id)
            };
            status_after_mutation(&app, &scope, capture).await?
        }
        open => {
            let (fence, gate, url, initiator) = {
                let mut rt = lock_runtime(&runtime).await?;
                rt.touch();
                let mut reopened = None;
                let (url, chat_id, opener, background, initiator, access) = match open {
                    TabBody::New {
                        chat_id,
                        opener_tab_id,
                        background,
                        initiator,
                        ..
                    } => {
                        if let Some(id) = &opener_tab_id {
                            tab_by_id(&rt, id).ok_or_else(stale_tab)?;
                        }
                        let initiator = match initiator.unwrap_or(OpenInitiator::Agent) {
                            OpenInitiator::User => Initiator::User,
                            OpenInitiator::Agent => Initiator::Agent,
                        };
                        (
                            new_url,
                            chat_id,
                            opener_tab_id,
                            background,
                            initiator,
                            AgentAccess::Shared,
                        )
                    }
                    TabBody::Duplicate {
                        tab_id,
                    } => {
                        let source = tab_by_id(&rt, &tab_id).ok_or_else(stale_tab)?;
                        let meta = rt.tab_meta.get(&tab_id);
                        let access = meta
                            .map(|meta| meta.agent_access)
                            .or_else(|| {
                                rt.ownership
                                    .shell_events()?
                                    .tab(&tab_id)
                                    .map(|tab| tab.agent_access)
                            })
                            .unwrap_or(AgentAccess::Shared);
                        (
                            checked_url(Some(&source.get_url()))?,
                            meta.and_then(|meta| meta.opened_by_chat.clone()),
                            Some(tab_id),
                            false,
                            Initiator::User,
                            access,
                        )
                    }
                    TabBody::ReopenClosed {} => {
                        let (entry, url) =
                            recent_reopen_candidate(&rt.ownership).ok_or_else(|| {
                                DockError::coded(
                                    StatusCode::NOT_FOUND,
                                    "nothing_to_reopen",
                                    "there is no closed tab to reopen",
                                )
                            })?;
                        let access = entry.agent_access;
                        reopened = Some(entry);
                        (Some(url), None, None, false, Initiator::User, access)
                    }
                    _ => unreachable!(),
                };
                let tab = blocking(|| {
                    crate::integrations::browser_runtime::project_browser::open_project_tab_with(
                        &mut rt,
                        chat_id.as_deref(),
                        initiator,
                        opener.as_deref(),
                        background,
                        access,
                    )
                })
                .map_err(cdp)?;
                if let Some(entry) = reopened {
                    tab_state::remove_recent_closed(&rt.ownership, &entry);
                }
                let gate = rt.tab_gate(tab.get_target_id());
                (TabFence::new(&rt, tab), gate, url, initiator)
            };
            finish_open_tab(
                &app,
                &scope,
                &runtime_id,
                &runtime,
                fence,
                gate,
                url,
                initiator,
            )
            .await?
        }
    };
    Ok(json_response(StatusCode::OK, value))
}

fn recent_reopen_candidate(
    ownership: &refact_browser::RuntimeOwnership,
) -> Option<(tab_state::ClosedTab, String)> {
    for entry in tab_state::recent_closed(ownership) {
        if let Ok(url) = validate_navigate_url(&entry.url) {
            return Some((entry, url));
        }
        tab_state::remove_recent_closed(ownership, &entry);
    }
    None
}

async fn finish_open_tab(
    app: &AppState,
    scope: &ProjectBrowserScope,
    runtime_id: &str,
    runtime: &RuntimeArc,
    fence: TabFence,
    gate: Arc<TabGate>,
    url: Option<String>,
    initiator: Initiator,
) -> Result<serde_json::Value, DockError> {
    let tab_id = fence.tab.get_target_id();
    let not_sent = |error| opened_tab_followup_error(tab_id, error, OpenNavigation::NotSent);
    let _visibility = fence
        .admit(app, scope, NAVIGATE_SKIPPED)
        .await
        .map_err(not_sent)?;
    sync_admitted_pane(app, scope, runtime, &fence, &gate)
        .await
        .map_err(not_sent)?;
    let (capture, navigation) = {
        let _guard = if url.is_some() {
            Some(
                take_gate(&gate, GateUse::Navigate, NAVIGATE_SKIPPED).map_err(|mut error| {
                    error.error = not_sent(error.error);
                    error
                })?,
            )
        } else {
            None
        };
        let mut rt = fence
            .lock(runtime, "; the navigation was not started")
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
            if initiator == Initiator::User {
                fence
                    .ownership
                    .shell_journal()
                    .record_human(tab_id, HumanActivityKind::Navigate);
            }
        }
        (capture_status(&mut rt, runtime_id), navigation)
    };
    Ok(new_tab_status(scope, capture, tab_id, navigation)?)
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
    transition: Option<UrlTransition>,
    ignore_cache: Option<bool>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum UrlTransition {
    Typed,
    Link,
    Bookmark,
    Suggestion,
}

impl NavigateBody {
    fn transition(&self) -> Option<Transition> {
        match self.op.as_deref() {
            Some("back") => Some(Transition::Back),
            Some("forward") => Some(Transition::Forward),
            Some("reload") => Some(Transition::Reload),
            None => Some(match self.transition.unwrap_or(UrlTransition::Link) {
                UrlTransition::Typed => Transition::Typed,
                UrlTransition::Link => Transition::Link,
                UrlTransition::Bookmark => Transition::Bookmark,
                UrlTransition::Suggestion => Transition::Suggestion,
            }),
            _ => None,
        }
    }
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
) -> Result<Response<Body>, DockError> {
    let post: NavigateBody = parse_body(&body)?;
    if post.url.is_some() == post.op.is_some() {
        return Err(unprocessable(
            "provide exactly one of url or op (back, forward, reload, stop)".into(),
        )
        .into());
    }
    if post
        .op
        .as_deref()
        .is_some_and(|op| !matches!(op, "back" | "forward" | "reload" | "stop"))
    {
        return Err(unprocessable(
            "unknown navigate op; expected back, forward, reload or stop".into(),
        )
        .into());
    }
    if post.transition.is_some() && post.url.is_none() {
        return Err(unprocessable("transition requires a url".into()).into());
    }
    if post.ignore_cache.is_some() && post.op.as_deref() != Some("reload") {
        return Err(unprocessable("ignore_cache is only accepted for reload".into()).into());
    }
    if app.runtime.shutdown_flag.load(Ordering::Relaxed) {
        return Err(DockError::coded(
            StatusCode::SERVICE_UNAVAILABLE,
            "engine_shutting_down",
            NAVIGATE_SKIPPED,
        ));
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
    if gate.holder() == Some(GateUse::Tool) {
        return Err(gate_busy(GateUse::Tool, NAVIGATE_SKIPPED));
    }
    let guard = take_gate(&gate, GateUse::Navigate, NAVIGATE_SKIPPED)?;
    let fallback = {
        let mut rt = fence
            .lock(&runtime, "; the navigation was not started")
            .await?;
        capture_status(&mut rt, &runtime_id)
    };
    let tab_id = tab.get_target_id();
    let transition = post.transition();
    if let (None, Some(transition)) = (&url, transition) {
        tab_state::mark_transition(&fence.ownership, tab_id, transition);
    }
    let dispatched = blocking(|| match (&url, post.op.as_deref()) {
        (Some(url), _) => tab_state::navigate_with_transition(
            &fence.ownership,
            tab_id,
            url,
            transition.unwrap_or(Transition::Link),
            |command| tab.call_method(command),
        )
        .map_err(|error| NavigationFailure::cdp(&error, error.downcast_ref(), true))
        .and_then(|result| match result.error_text {
            Some(error) => Err(NavigationFailure::cdp(
                format!("Navigate failed: {error}"),
                None,
                true,
            )),
            None => Ok(()),
        }),
        (None, Some("back")) => history_step(&tab, -1),
        (None, Some("forward")) => history_step(&tab, 1),
        (None, Some("stop")) => tab
            .stop_loading()
            .map(|_| ())
            .map_err(|error| NavigationFailure::cdp(&error, error.downcast_ref(), true)),
        _ => tab
            .reload(post.ignore_cache.unwrap_or(false), None)
            .map(|_| ())
            .map_err(|error| NavigationFailure::cdp(&error, error.downcast_ref(), true)),
    });
    if dispatched.is_ok() {
        fence
            .ownership
            .shell_journal()
            .record_human(tab_id, HumanActivityKind::Navigate);
    } else if transition.is_some() && fence.ownership.is_connection_epoch(fence.epoch) {
        tab_state::clear_transition(&fence.ownership, tab_id);
    }
    drop(guard);
    match dispatched {
        Ok(()) => Ok(navigation_response(&app, &scope, &runtime, fallback).await),
        Err(NavigationFailure::NoHistoryEntry) => {
            drop(fence.lock(&runtime, "").await?);
            Err(fail(StatusCode::CONFLICT, "there is no page in that direction").into())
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
            Err(failure_status(&runtime, &fence, error, details, effect)
                .await
                .into())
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
    viewer_id: Option<String>,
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
    events: Option<Vec<PointerEvent>>,
    code: Option<String>,
    location: Option<u32>,
    auto_repeat: Option<bool>,
    commands: Option<Vec<EditingCommand>>,
    #[serde(default)]
    report_default_prevented: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PointerEvent {
    phase: PointerPhase,
    x: f64,
    y: f64,
    button: PointerButton,
    buttons: u32,
    click_count: u32,
    t: f64,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum PointerPhase {
    Move,
    Down,
    Up,
}

fn input_activity(kind: &str, events: Option<&[PointerEvent]>) -> Option<HumanActivityKind> {
    let hover_only = refact_browser::shell::journal::is_hover_only(
        events
            .into_iter()
            .flatten()
            .map(|event| matches!(event.phase, PointerPhase::Move) && event.buttons == 0),
    );
    (!hover_only).then_some(match kind {
        "click" | "pointer" => HumanActivityKind::Pointer,
        "wheel" => HumanActivityKind::Wheel,
        "key" => HumanActivityKind::Key,
        _ => HumanActivityKind::Text,
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum PointerButton {
    None,
    Left,
    Middle,
    Right,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
enum EditingCommand {
    Copy,
    Cut,
    Paste,
    SelectAll,
    Undo,
    Redo,
}

impl EditingCommand {
    fn name(self) -> &'static str {
        match self {
            Self::Copy => "copy",
            Self::Cut => "cut",
            Self::Paste => "paste",
            Self::SelectAll => "selectAll",
            Self::Undo => "undo",
            Self::Redo => "redo",
        }
    }
}

fn pointer_plan(events: &[PointerEvent], mask: u32) -> Result<Vec<MouseEventPayload>, String> {
    if !(1..=16).contains(&events.len()) {
        return Err("pointer must contain 1..=16 events".into());
    }
    events
        .iter()
        .map(|event| {
            let button = match event.button {
                PointerButton::None => MouseButton::None,
                PointerButton::Left => MouseButton::Left,
                PointerButton::Middle => MouseButton::Middle,
                PointerButton::Right => MouseButton::Right,
            };
            let bit = button.bit();
            let phase = match event.phase {
                PointerPhase::Move if bit == 0 || event.buttons & bit != 0 => MouseEventType::Moved,
                PointerPhase::Down if bit != 0 && event.buttons & bit != 0 => {
                    MouseEventType::Pressed
                }
                PointerPhase::Up if bit != 0 && event.buttons & bit == 0 => {
                    MouseEventType::Released
                }
                _ => return Err("pointer phase, button and buttons do not agree".into()),
            };
            if event.buttons > 7
                || event.click_count > i32::MAX as u32
                || !event.t.is_finite()
                || event.t < 0.0
            {
                return Err("invalid pointer buttons, click_count or timestamp".into());
            }
            Ok(MouseEventPayload {
                button: Some(button),
                buttons: Some(event.buttons),
                click_count: Some(event.click_count),
                ..mouse_payload(
                    phase,
                    finite_coord("x", Some(event.x))?,
                    finite_coord("y", Some(event.y))?,
                    mask,
                )
            })
        })
        .collect()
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

pub(super) enum Gesture {
    Click { x: f64, y: f64, button: MouseButton },
    Wheel { x: f64, y: f64, dx: f64, dy: f64 },
    Key(String),
    Pointer(Vec<MouseEventPayload>),
    Text(String),
}

fn validate_input(post: &InputBody, mask: u32) -> Result<Gesture, String> {
    let key_v2 = post.code.is_some()
        || post.location.is_some()
        || post.auto_repeat.is_some()
        || post.commands.is_some()
        || post.report_default_prevented;
    if key_v2 && (post.kind != "key" || post.text.is_some()) {
        return Err("key metadata requires kind:key with a key, not text".into());
    }
    if post.events.is_some() && post.kind != "pointer" {
        return Err("events are only accepted for kind:pointer".into());
    }
    if post
        .code
        .as_ref()
        .is_some_and(|code| code.chars().count() > 32)
        || post.location.is_some_and(|location| location > 3)
    {
        return Err("code must be at most 32 characters and location must be 0..=3".into());
    }
    if let Some(commands) = &post.commands {
        let mut seen = std::collections::HashSet::new();
        if commands.iter().any(|command| !seen.insert(command.name())) {
            return Err("editing commands must be distinct".into());
        }
    }
    match post.kind.as_str() {
        "pointer" => {
            pointer_plan(post.events.as_deref().unwrap_or_default(), mask).map(Gesture::Pointer)
        }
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
        _ => Err("kind must be click, pointer, wheel, key or text".into()),
    }
}

#[derive(Debug)]
pub(super) struct InputDispatchFailure {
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

pub(super) enum PlannedInput {
    Mouse(MouseEventPayload),
    Key(KeyboardDispatch),
}

type InputReceipt = (&'static str, InputReply);

pub(super) trait InputSink {
    fn send(&mut self, event: PlannedInput) -> Result<InputReceipt, InputDispatchFailure>;
}

const POINTER_IDLE: Duration = Duration::from_secs(10);
const POINTER_TICK: Duration = Duration::from_millis(25);

#[derive(Default)]
struct PointerState {
    drag: Option<Drag>,
    batches: std::collections::HashMap<Option<String>, std::sync::Weak<PointerBatchCounter>>,
    worker: Option<tokio::task::JoinHandle<()>>,
}

#[derive(Default)]
struct PointerBatchCounter(std::sync::atomic::AtomicUsize);

struct PointerBatch(Arc<PointerBatchCounter>);

impl Drop for PointerBatch {
    fn drop(&mut self) {
        self.0 .0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct Drag {
    viewer: Option<String>,
    held: u32,
    last: MouseEventPayload,
    expires: Instant,
}

struct PointerTab {
    owner: std::sync::Weak<refact_browser::RuntimeOwnership>,
    tab: std::sync::Weak<headless_chrome::Tab>,
    gate: std::sync::Weak<TabGate>,
    world: refact_browser::WorldManager,
    epoch: u64,
    state: std::sync::Mutex<PointerState>,
}

static POINTER_TABS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<viewers::TabKey, Arc<PointerTab>>>,
> = std::sync::LazyLock::new(Default::default);

impl PointerTab {
    fn state(&self) -> std::sync::MutexGuard<'_, PointerState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn current(&self) -> bool {
        self.owner
            .upgrade()
            .is_some_and(|owner| owner.is_connection_epoch(self.epoch))
            && self
                .tab
                .upgrade()
                .is_some_and(|tab| tab.is_transport_open())
    }

    fn reserve(&self, viewer: &Option<String>) -> Option<PointerBatch> {
        let mut state = self.state();
        state
            .batches
            .retain(|_, counter| counter.strong_count() != 0);
        let counter = state
            .batches
            .get(viewer)
            .and_then(std::sync::Weak::upgrade)
            .unwrap_or_default();
        counter
            .0
            .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < 2).then_some(count + 1)
            })
            .ok()?;
        state
            .batches
            .insert(viewer.clone(), Arc::downgrade(&counter));
        Some(PointerBatch(counter))
    }

    fn held_for(&self, viewer: &Option<String>, now: Instant) -> u32 {
        self.state()
            .drag
            .as_ref()
            .filter(|drag| drag.viewer == *viewer && drag.expires > now)
            .map_or(0, |drag| drag.held)
    }

    fn release(&self, guard: &TabGateGuard, predicate: impl FnOnce(&Drag) -> bool) {
        if !self.current() {
            return;
        }
        let drag = {
            let mut state = self.state();
            if !state.drag.as_ref().is_some_and(predicate) {
                return;
            }
            state.drag.take()
        };
        if let (Some(mut drag), Some(tab)) = (drag, self.tab.upgrade()) {
            let _deadline = CommandDeadlineGuard::new(Instant::now() + RELEASE_DEADLINE);
            let dispatch = TabInput(&tab);
            track_cleanup(
                guard,
                dispatch.send_method(Input::CancelDragging(None), "Input.cancelDragging"),
            );
            drag.last.x = -1.0;
            drag.last.y = -1.0;
            for button in [MouseButton::Left, MouseButton::Right, MouseButton::Middle] {
                if drag.held & button.bit() != 0 {
                    let _ = self
                        .world
                        .eval_in_utility(&tab, "globalThis.__refactPointerRelease?.arm()");
                    drag.held &= !button.bit();
                    track_cleanup(
                        guard,
                        dispatch.send_ordered_mouse(drag.last.release(button, drag.held)),
                    );
                    let _ = self
                        .world
                        .eval_in_utility(&tab, "globalThis.__refactPointerRelease?.disarm()");
                }
            }
        }
    }

    fn record(
        self: &Arc<Self>,
        viewer: &Option<String>,
        event: MouseEventPayload,
        shutdown: Arc<std::sync::atomic::AtomicBool>,
    ) {
        let mut state = self.state();
        let held = state.drag.as_ref().map_or(0, |drag| drag.held);
        let bit = event.button.unwrap_or(MouseButton::None).bit();
        let held = match event.event_type {
            MouseEventType::Pressed => held | bit,
            MouseEventType::Released => held & !bit,
            _ => held,
        };
        state.drag = (held != 0).then(|| Drag {
            viewer: viewer.clone(),
            held,
            last: event,
            expires: Instant::now() + POINTER_IDLE,
        });
        if state.drag.is_some()
            && state
                .worker
                .as_ref()
                .is_none_or(|worker| worker.is_finished())
        {
            let weak = Arc::downgrade(self);
            state.worker = Some(tokio::spawn(async move {
                loop {
                    tokio::time::sleep(POINTER_TICK).await;
                    let Some(pointer) = weak.upgrade() else { break };
                    if shutdown.load(Ordering::Relaxed) || !pointer.current() {
                        break;
                    }
                    let Some(gate) = pointer.gate.upgrade() else {
                        break;
                    };
                    let mut state = pointer.state();
                    let Some(drag) = &state.drag else {
                        state.worker = None;
                        break;
                    };
                    if drag.expires > Instant::now() {
                        continue;
                    }
                    drop(state);
                    if let Ok(guard) = gate.acquire(GateUse::Input, Instant::now()) {
                        blocking_within(RELEASE_DEADLINE, || {
                            pointer.release(&guard, |drag| drag.expires <= Instant::now())
                        });
                    };
                }
            }));
        }
    }
}

fn track_cleanup(guard: &TabGateGuard, result: Result<InputReceipt, InputDispatchFailure>) {
    match result {
        Ok((event, reply)) => guard.track_input_cleanup(event, Instant::now(), reply),
        Err(_) => guard.mark_input_unconfirmed(),
    }
}

fn pointer_tab(
    key: &viewers::TabKey,
    fence: &TabFence,
    gate: &Arc<TabGate>,
    world: refact_browser::WorldManager,
) -> Arc<PointerTab> {
    let mut entries = POINTER_TABS
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    entries.retain(|_, pointer| pointer.current() && pointer.gate.strong_count() > 0);
    entries
        .entry(key.clone())
        .or_insert_with(|| {
            let pointer = Arc::new(PointerTab {
                owner: Arc::downgrade(&fence.ownership),
                tab: Arc::downgrade(&fence.tab),
                gate: Arc::downgrade(gate),
                world,
                epoch: fence.epoch,
                state: Default::default(),
            });
            let weak = Arc::downgrade(&pointer);
            gate.set_before_tool(Arc::new(move |guard| {
                if let Some(pointer) = weak.upgrade() {
                    pointer.release(guard, |_| true);
                }
            }));
            pointer
        })
        .clone()
}

fn pointer_viewer_disconnected(
    key: &viewers::TabKey,
    tab: &Arc<headless_chrome::Tab>,
    viewer: &str,
) {
    let pointer = POINTER_TABS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(key)
        .cloned();
    let Some(pointer) = pointer.filter(|pointer| pointer.tab.ptr_eq(&Arc::downgrade(tab))) else {
        return;
    };
    if let Some(drag) = pointer
        .state()
        .drag
        .as_mut()
        .filter(|drag| drag.viewer.as_deref() == Some(viewer))
    {
        drag.expires = Instant::now();
    };
}

struct PointerInput<'a> {
    tab: TabInput<'a>,
    pointer: &'a Arc<PointerTab>,
    viewer: &'a Option<String>,
    shutdown: Arc<std::sync::atomic::AtomicBool>,
}

impl InputSink for PointerInput<'_> {
    fn send(&mut self, event: PlannedInput) -> Result<InputReceipt, InputDispatchFailure> {
        let mouse = match &event {
            PlannedInput::Mouse(mouse) => Some(mouse.clone()),
            _ => None,
        };
        let result = match &event {
            PlannedInput::Mouse(mouse)
                if mouse.event_type != MouseEventType::Moved || mouse.buttons != Some(0) =>
            {
                self.tab.send_ordered_mouse(mouse.clone())
            }
            _ => self.tab.send(event),
        };
        if let Some(mouse) = mouse.filter(|mouse| {
            result.as_ref().map_or_else(
                |error| error.effect_possible && mouse.event_type == MouseEventType::Pressed,
                |_| true,
            )
        }) {
            self.pointer
                .record(self.viewer, mouse, self.shutdown.clone());
        }
        result
    }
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

pub(super) struct TabInput<'a>(pub(super) &'a headless_chrome::Tab);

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
    fn send_ordered_mouse(
        &self,
        payload: MouseEventPayload,
    ) -> Result<InputReceipt, InputDispatchFailure> {
        let event = mouse_event_label(payload.event_type);
        // Chrome can coalesce outstanding mouse moves across its native drag transition.
        self.send_ordered_method(mouse_command(payload), event)
    }

    fn send_ordered_method<C>(
        &self,
        command: C,
        event: &'static str,
    ) -> Result<InputReceipt, InputDispatchFailure>
    where
        C: Method + serde::Serialize,
    {
        let call = self.send_target_method(command, event)?;
        call.wait().map_err(|error| {
            InputDispatchFailure::from_cdp(
                &error,
                error.downcast_ref(),
                "Failed to confirm browser input event",
                event,
            )
        })?;
        Ok((
            event,
            Box::new(|| Poll::Ready(InputAcknowledgment::Confirmed)),
        ))
    }

    fn send_target_method<C>(
        &self,
        method: C,
        event: &'static str,
    ) -> Result<PendingTargetCall<C>, InputDispatchFailure>
    where
        C: Method + serde::Serialize,
    {
        self.0
            .send_method_with_waker(method, Arc::new(notify_input_settled))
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

    fn send_method<C>(
        &self,
        method: C,
        event: &'static str,
    ) -> Result<InputReceipt, InputDispatchFailure>
    where
        C: Method + serde::Serialize + 'static,
        C::ReturnObject: Send + 'static,
    {
        self.send_target_method(method, event)
            .map(|call| (event, input_reply(call)))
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
    payload.into_cdp()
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
                let clipboard = payload.commands.as_ref().is_some_and(|commands| {
                    commands
                        .iter()
                        .any(|cmd| matches!(cmd.as_str(), "copy" | "cut" | "paste"))
                });
                let command = Input::DispatchKeyEvent {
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
                };
                if clipboard {
                    self.send_ordered_method(command, kind)
                } else {
                    self.send_method(command, kind)
                }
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

#[derive(Default)]
struct RecordingKeyboard(Vec<KeyEventPayload>);

impl KeyboardDispatcher for RecordingKeyboard {
    fn dispatch(&mut self, event: KeyboardDispatch) -> Result<(), String> {
        let KeyboardDispatch::Key(event) = event else {
            return Err("key chord unexpectedly produced text insertion".into());
        };
        self.0.push(event);
        Ok(())
    }
}

pub(super) struct InputPlan {
    kind: &'static str,
    events: Vec<PlannedInput>,
    cleanup_capacity: usize,
}

impl InputPlan {
    pub(super) fn new(gesture: Gesture, mask: u32) -> Result<Self, String> {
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
                    pressed(MouseEventType::Pressed, button.bit()),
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
            Gesture::Pointer(events) => (
                "pointer",
                events.into_iter().map(PlannedInput::Mouse).collect(),
                4,
            ),
            Gesture::Key(chord) => {
                let mut recording = RecordingKeyboard::default();
                Keyboard::new(&mut recording).press(&chord, None)?;
                return Ok(Self::from_key_events(recording.0));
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

    fn apply_key_metadata(&mut self, post: &InputBody) -> Option<String> {
        let mut key_events = self
            .events
            .iter_mut()
            .filter_map(|event| match event {
                PlannedInput::Key(KeyboardDispatch::Key(key)) => Some(key),
                _ => None,
            })
            .collect::<Vec<_>>();
        let index = key_events
            .iter()
            .rposition(|key| key.event_type != KeyEventType::KeyUp)?;
        let press = &mut key_events[index];
        let original = press.code.clone();
        let commands = post
            .commands
            .as_ref()
            .map(|items| items.iter().map(|command| command.name().into()).collect());
        press.apply_ui_metadata(
            post.code.as_deref(),
            post.location,
            post.auto_repeat,
            commands,
        );
        let code = press.code.clone();
        if let Some(release) = key_events[index + 1..]
            .iter_mut()
            .find(|event| event.code == original)
        {
            release.apply_ui_metadata(post.code.as_deref(), post.location, None, None);
        }
        Some(code)
    }

    fn drop_unmatched_releases(&mut self, mut held: u32) -> usize {
        let len = self.events.len();
        self.events.retain_mut(|event| {
            let PlannedInput::Mouse(event) = event else {
                return true;
            };
            let bit = event.button.unwrap_or(MouseButton::None).bit();
            match event.event_type {
                MouseEventType::Pressed => held |= bit,
                MouseEventType::Released if held & bit == 0 => return false,
                MouseEventType::Released => held &= !bit,
                MouseEventType::Moved => {
                    let buttons = event.buttons.unwrap_or(0) & held;
                    event.buttons = Some(buttons);
                    if buttons & bit == 0 {
                        event.button = Some(MouseButton::None);
                    }
                }
                MouseEventType::Wheel => {}
            }
            true
        });
        len - self.events.len()
    }

    pub(super) fn capacity(&self) -> usize {
        self.events.len() + self.cleanup_capacity
    }

    pub(super) fn spatial(&self) -> bool {
        matches!(self.kind, "click" | "wheel" | "pointer")
    }
}

pub(super) fn send_input_plan<D: InputSink>(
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
        if kind != "pointer" && !input.pending.is_empty() {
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

pub(super) struct TabFence {
    ownership: Arc<refact_browser::RuntimeOwnership>,
    owner_epoch: u64,
    epoch: u64,
    tab: Arc<headless_chrome::Tab>,
}

impl TabFence {
    pub(super) fn new(rt: &BrowserRuntime, tab: Arc<headless_chrome::Tab>) -> Self {
        Self {
            ownership: rt.ownership.clone(),
            owner_epoch: rt.ownership.owner_epoch(),
            epoch: rt.ownership.connection_epoch(),
            tab,
        }
    }

    pub(super) fn validate(&self, rt: &BrowserRuntime, effect: &str) -> Result<(), ScratchError> {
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

    pub(super) fn current(&self) -> bool {
        self.ownership.is_connection_epoch(self.epoch)
            && self.ownership.owner_epoch() == self.owner_epoch
    }

    /// Admission may restore a minimized window. Call without either runtime or tab lock, then
    /// validate this same fence under the runtime lock after taking the dispatch gate.
    pub(super) async fn admit(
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

    pub(super) async fn lock<'a>(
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

fn gate_busy(holder: GateUse, skipped: &str) -> DockError {
    let detail = format!(
        "this tab is busy with {}; {skipped}",
        gate_use_label(holder)
    );
    let mut error = coded_conflict("tab_busy", detail);
    error.holder = Some(if holder == GateUse::Tool {
        "agent"
    } else {
        "user"
    });
    error
}

/// Takes the tab's gate within the renderer budget; the runtime lock must not be held.
pub(super) fn take_gate(
    gate: &Arc<TabGate>,
    user: GateUse,
    skipped: &str,
) -> Result<TabGateGuard, DockError> {
    take_gate_within(gate, user, skipped, RENDERER_DEADLINE)
}

pub(super) fn take_gate_within(
    gate: &Arc<TabGate>,
    user: GateUse,
    skipped: &str,
    budget: Duration,
) -> Result<TabGateGuard, DockError> {
    blocking_within(budget, || gate.acquire(user, Instant::now() + budget))
        .map_err(|holder| gate_busy(holder, skipped))
}

/// The pane size the tab should be given now, if any; a tool viewport wins over the pane.
pub(super) fn pane_to_apply(
    rt: &BrowserRuntime,
    guard: &TabGateGuard,
    tab_id: &str,
) -> Option<PaneMetrics> {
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
) -> Result<Response<Body>, DockError> {
    let post: InputBody = parse_body(&body)?;
    if let Some(id) = &post.viewer_id {
        viewers::validate(id)?;
    }
    let mask = modifier_mask(&post.modifiers).map_err(unprocessable)?;
    let gesture = validate_input(&post, mask).map_err(unprocessable)?;
    let mut plan = InputPlan::new(gesture, mask).map_err(unprocessable)?;
    let code = plan.apply_key_metadata(&post);
    let activity = input_activity(plan.kind, post.events.as_deref());
    let shutdown = &app.runtime.shutdown_flag;
    if shutdown.load(Ordering::Relaxed) {
        return Ok(shutdown_input_response());
    }
    let scope = scope(&app).await?;
    let (runtime_id, runtime) = live_runtime(&app, &scope).await?;
    let (tab, gate, fence, pointer_world) = {
        let mut rt = lock_runtime(&runtime).await?;
        let tab = tab_by_id(&rt, &post.tab_id);
        check_fence(&post.runtime_id, &runtime_id, tab.is_some()).map_err(fence_error)?;
        let tab = tab.ok_or_else(|| fence_error(FenceError::TabChanged))?;
        let gate = rt.tab_gate(&post.tab_id);
        let fence = TabFence::new(&rt, tab.clone());
        let pointer_world = (plan.kind == "pointer").then(|| rt.world_manager.clone());
        (tab, gate, fence, pointer_world)
    };
    let key = viewers::TabKey::new(&runtime_id, &post.tab_id);
    let pointer = pointer_world.map(|world| pointer_tab(&key, &fence, &gate, world));
    if pointer.is_some() {
        gate.input_health(Instant::now(), fence.epoch, tab.is_transport_open());
    }
    let _batch =
        if let Some(pointer) = &pointer {
            let Some(batch) = pointer.reserve(&post.viewer_id) else {
                let input = gate.input_health(Instant::now(), fence.epoch, tab.is_transport_open());
                return Ok(stalled_input_response(&runtime_id, &post.tab_id, input,
                "This viewer already has two pointer batches in flight. This input was not sent."));
            };
            Some(batch)
        } else {
            None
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
    gate.settle_capture(Instant::now());
    let world = {
        let mut rt = fence.lock(&runtime, "; the input was not sent").await?;
        rt.touch();
        post.report_default_prevented
            .then(|| rt.world_manager.clone())
    };
    let coordinates = plan.spatial();
    if post.spatial_revision.is_some() && !coordinates {
        return Err(
            unprocessable("spatial_revision is only accepted for coordinate input".into()).into(),
        );
    }
    let tokened = post.spatial_revision.is_some();
    if let Some(refusal) = coordinates
        .then(|| capture_refusal(coordinate_capture_state(&guard, tokened)))
        .flatten()
    {
        return Err(refusal);
    }
    if let Some(expected) = post.spatial_revision.as_deref() {
        if !guard.accepts_spatial(expected) {
            return Err(stale_frame());
        }
    }
    if shutdown.load(Ordering::Relaxed) {
        return Ok(shutdown_input_response());
    }
    let clipboard_transaction = if post.commands.as_ref().is_some_and(|commands| {
        commands.iter().any(|cmd| {
            matches!(
                cmd,
                EditingCommand::Copy | EditingCommand::Cut | EditingCommand::Paste
            )
        })
    }) {
        let lock = refact_browser::shell::clipboard::transaction_lock(&fence.ownership);
        Some(tokio::time::timeout(RENDERER_DEADLINE, lock.lock_owned()).await.map_err(|_| {
            DockError::coded(StatusCode::SERVICE_UNAVAILABLE, "runtime_busy",
                "another clipboard operation is in progress; the input was not sent; it is safe to retry")
        })?)
    } else {
        None
    };
    if let Err(input) = guard.admit_input(
        plan.capacity(),
        Instant::now(),
        fence.epoch,
        tab.is_transport_open(),
    ) {
        drop(clipboard_transaction);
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
                )
                .into());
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
    let mut probe = world.zip(code).and_then(|(world, code)| {
        blocking_within(refact_browser::shell::keys::REPORT_TIMEOUT, || {
            refact_browser::shell::keys::Probe::arm(
                &fence.ownership,
                fence.epoch,
                &world,
                &tab,
                &code,
            )
        })
    });
    let spatial_current = || {
        post.spatial_revision
            .as_deref()
            .is_none_or(|expected| guard.accepts_spatial(expected))
            && !(coordinates && coordinate_capture_state(&guard, tokened) != CaptureState::Clear)
    };
    let mut dropped_pointer_events = 0;
    let mut sent = true;
    let result = if let Some(pointer) = &pointer {
        if spatial_current() {
            let now = Instant::now();
            dropped_pointer_events =
                plan.drop_unmatched_releases(pointer.held_for(&post.viewer_id, now));
            sent = !plan.events.is_empty();
            if sent {
                blocking_within(RELEASE_DEADLINE, || {
                    pointer.release(&guard, |drag| {
                        drag.viewer != post.viewer_id || drag.expires <= now
                    })
                });
            }
        }
        let mut sink = PointerInput {
            tab: TabInput(&tab),
            pointer,
            viewer: &post.viewer_id,
            shutdown: shutdown.clone(),
        };
        let result = send_input_plan(&guard, &mut sink, plan, spatial_current);
        if result.as_ref().is_err_and(|error| error.effect_possible) {
            blocking_within(RELEASE_DEADLINE, || pointer.release(&guard, |_| true));
        }
        result
    } else {
        send_input_plan(&guard, &mut TabInput(&tab), plan, spatial_current)
    };
    drop(clipboard_transaction);
    let input = gate.input_health(Instant::now(), fence.epoch, tab.is_transport_open());
    if result.is_ok() && sent {
        if let Some(id) = post.viewer_id.as_deref() {
            viewers::input(&key, &tab, id);
        }
        if let Some(activity) = activity {
            fence
                .ownership
                .shell_journal()
                .record_human(&post.tab_id, activity);
        }
    }
    let prevented = if result.is_ok() {
        match probe.as_mut() {
            Some(probe) => probe.report().await,
            None => None,
        }
    } else {
        None
    };
    drop(guard);
    if let Err(error) = result {
        if let Some(stale) = input_stale_response(&error) {
            return Err(stale);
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
        .await
        .into());
    }
    let effect = if sent {
        "; the input was sent"
    } else {
        "; the input was not sent"
    };
    let mut rt = fence.lock(&runtime, effect).await?;
    if sent && post.viewer_id.is_some() {
        viewers::sync(&key, &mut rt, &tab);
    }
    let mut value = serde_json::json!({
        "ok": true, "runtime_id": runtime_id, "tab_id": post.tab_id,
        "input_delivery": "sent", "input": input,
    });
    if dropped_pointer_events != 0 {
        value["dropped_pointer_events"] = dropped_pointer_events.into();
    }
    if post.report_default_prevented {
        value["default_prevented"] = serde_json::json!(prevented);
    }
    Ok(json_response(StatusCode::ACCEPTED, value))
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
    viewer_id: Option<String>,
    zoom: Option<f64>,
    #[serde(default)]
    claim: bool,
}

async fn handle_resize(
    State(app): State<AppState>,
    body: hyper::body::Bytes,
) -> Result<Response<Body>, DockError> {
    let post: ResizeBody = parse_body(&body)?;
    if let Some(id) = &post.viewer_id {
        viewers::validate(id)?;
        if post.tab_id.is_none() {
            return Err(unprocessable("tab_id is required with viewer_id".into()).into());
        }
    }
    let unzoomed =
        validate_pane(post.width, post.height, post.device_scale_factor).map_err(unprocessable)?;
    let (size, zoom) = zoomed_pane(unzoomed, post.zoom).map_err(unprocessable)?;
    let scope = scope(&app).await?;
    let (runtime_id, runtime) = live_runtime(&app, &scope).await?;
    let claim = post.viewer_id.as_deref().filter(|_| post.claim);
    let (tab, gate, fence) = {
        let mut rt = lock_runtime(&runtime).await?;
        if let Some(expected) = post.runtime_id.as_deref() {
            check_fence(expected, &runtime_id, true).map_err(fence_error)?;
            if !rt.ownership.is_current_generation() {
                return Err(fence_error(FenceError::RuntimeChanged).into());
            }
        }
        let tab = match post.tab_id.as_deref() {
            Some(id) => Some(tab_by_id(&rt, id).ok_or_else(stale_tab)?),
            None => rt.get_active_tab(),
        };
        let Some(tab) = tab else {
            rt.pane.remember(None, unzoomed);
            return Ok(resize_response(
                &runtime_id,
                size,
                false,
                Some("no_active_tab"),
                None,
                1.0,
            ));
        };
        if let Some(id) = post.viewer_id.as_deref().filter(|_| claim.is_none()) {
            let key = viewers::TabKey::new(&runtime_id, tab.get_target_id());
            let ownership = viewers::resize(&key, &tab, id, size, false);
            if !ownership.owner {
                return Ok(resize_response(
                    &runtime_id,
                    size,
                    false,
                    Some(viewers::OWNED_BY_ANOTHER),
                    Some(ownership.epoch),
                    echoed_zoom(&rt, tab.get_target_id()),
                ));
            }
        }
        let gate = rt.tab_gate(tab.get_target_id());
        let fence = TabFence::new(&rt, tab.clone());
        (tab, gate, fence)
    };
    let tab_id = tab.get_target_id().to_string();
    let key = viewers::TabKey::new(&runtime_id, &tab_id);
    let non_owner_response = |rt: &BrowserRuntime, epoch| {
        resize_response(
            &runtime_id,
            size,
            false,
            Some(viewers::OWNED_BY_ANOTHER),
            Some(epoch),
            echoed_zoom(rt, &tab_id),
        )
    };
    // Ownership changes are ordered with pane writes: a claim takes effect only under the hold of
    // the tab gate that settles or applies its size, so a claim refused for a busy tab changes
    // neither the owner nor the pane.
    let settle = |rt: &mut BrowserRuntime, guard: &TabGateGuard, dispatch_hold: bool| {
        let override_active = tool_override_active(rt, Some(&tab_id));
        let cached = guard.view().applied_pane == Some(size);
        let epoch = match (post.viewer_id.as_deref(), claim) {
            (_, Some(id)) => {
                if !override_active && !cached && !dispatch_hold {
                    return None;
                }
                Some(viewers::resize(&key, &tab, id, size, true).epoch)
            }
            (Some(id), None) => {
                let ownership = viewers::owns(&key, &tab, id);
                if !ownership.owner {
                    return Some(non_owner_response(rt, ownership.epoch));
                }
                Some(ownership.epoch)
            }
            (None, None) => {
                viewers::discard_pending(&key, &tab);
                None
            }
        };
        if post.viewer_id.is_some() {
            viewers::sync(&key, rt, &tab);
        }
        if override_active {
            guard.update_view(|view| view.applied_pane = None);
            rt.pane.remember(None, unzoomed);
            rt.pane.remember(Some(&tab_id), size);
            gate.request_frame_mapping();
            publish_zoom(&fence, 1.0);
            return Some(resize_response(
                &runtime_id,
                size,
                false,
                Some("tool_viewport_override_active"),
                epoch,
                1.0,
            ));
        }
        if cached {
            rt.pane.remember(None, unzoomed);
            rt.pane.remember(Some(&tab_id), size);
            gate.request_frame_mapping();
            publish_zoom(&fence, zoom);
            return Some(resize_response(&runtime_id, size, true, None, epoch, zoom));
        }
        None
    };
    fence.validate_scope(&app, &scope, RESIZE_SKIPPED).await?;
    {
        let guard = take_gate(&gate, GateUse::Resize, RESIZE_SKIPPED)?;
        let mut rt = fence
            .lock(&runtime, "; the pane size was not applied")
            .await?;
        if let Some(response) = settle(&mut rt, &guard, false) {
            return Ok(response);
        }
    }
    let _visibility = fence.admit(&app, &scope, RESIZE_SKIPPED).await?;
    let guard = take_gate(&gate, GateUse::Resize, RESIZE_SKIPPED)?;
    {
        let mut rt = fence
            .lock(&runtime, "; the pane size was not applied")
            .await?;
        if let Some(response) = settle(&mut rt, &guard, true) {
            return Ok(response);
        }
    }
    let owner_write = match viewers::fence_pane_write(&key, &tab, post.viewer_id.as_deref()) {
        Ok(write) => write,
        Err(ownership) => {
            let rt = fence
                .lock(&runtime, "; the pane size was not applied")
                .await?;
            return Ok(non_owner_response(&rt, ownership.epoch));
        }
    };
    let applied = blocking_within(RENDERER_DEADLINE, || {
        apply_pane_viewport(&tab, &guard, size)
    });
    if let Err(failure) = applied {
        guard.update_view(|view| view.applied_pane = None);
        return Err(failure_status(
            &runtime,
            &fence,
            failure,
            &RESIZE_FAILURE,
            "; the pane size may have been applied",
        )
        .await
        .into());
    }
    // Mark the cache unknown until the runtime confirms it can commit the new size.
    guard.update_view(|view| view.applied_pane = None);
    let mut rt = fence.lock(&runtime, "; the pane size was applied").await?;
    guard.update_view(|view| view.applied_pane = Some(size));
    rt.pane.remember(None, unzoomed);
    rt.pane.remember(Some(&tab_id), size);
    gate.request_frame_mapping();
    let epoch = post.viewer_id.is_some().then(|| owner_write.epoch());
    drop(owner_write);
    publish_zoom(&fence, zoom);
    let activity = if post.zoom.is_some() {
        HumanActivityKind::Zoom
    } else {
        HumanActivityKind::Resize
    };
    fence
        .ownership
        .shell_journal()
        .record_human(&tab_id, activity);
    Ok(resize_response(&runtime_id, size, true, None, epoch, zoom))
}

fn echoed_zoom(runtime: &BrowserRuntime, tab_id: &str) -> f64 {
    if tool_override_active(runtime, Some(tab_id)) {
        return 1.0;
    }
    runtime
        .ownership
        .shell_events()
        .and_then(|events| events.tab(tab_id))
        .map_or(1.0, |tab| tab.zoom)
}

fn resize_response(
    runtime_id: &str,
    size: PaneMetrics,
    applied: bool,
    reason: Option<&str>,
    owner_epoch: Option<u64>,
    zoom: f64,
) -> Response<Body> {
    let mut body = serde_json::json!({
        "runtime_id": runtime_id,
        "applied": applied,
        "reason": reason,
        "viewport": size,
        "zoom": zoom,
    });
    if let Some(epoch) = owner_epoch {
        body["owner_epoch"] = epoch.into();
    }
    json_response(StatusCode::OK, body)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ViewerReleaseBody {
    runtime_id: String,
    tab_id: String,
    viewer_id: String,
}

/// A viewer that leaves a tab gives up its pane: it expires after the reconnect grace, so a
/// remount that resizes again keeps its standing. Unknown runtimes, tabs and viewers are
/// accepted too, so a release is idempotent.
async fn handle_viewer_release(body: hyper::body::Bytes) -> Result<Response<Body>, DockError> {
    let post: ViewerReleaseBody = parse_body(&body)?;
    viewers::validate(&post.viewer_id)?;
    viewers::release(
        &viewers::TabKey::new(&post.runtime_id, &post.tab_id),
        &post.viewer_id,
    );
    Ok(Response::builder()
        .status(StatusCode::NO_CONTENT)
        .body(Body::empty())
        .expect("fixed empty response"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use refact_browser::CdpKeyboardDispatcher;
    use refact_core::image_policy::ImagePolicy;
    use base64::Engine;
    use crate::event_bus_core::hub::{Connection, Partition, Principal};
    use refact_runtime_api::event_bus::{
        ControlEnvelope, ControlRecord, DataType, ErrorCode, Topic, TopicKey, WireRecord,
    };
    use axum::body::Body;
    use axum::http::Request;
    use hyper::body::to_bytes;
    use tower::ServiceExt;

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
        for invalid in [f64::NAN, f64::INFINITY, 0.24, 10.01] {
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
        let response = input_stale_response(&failure).unwrap().into_response();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body()).await.unwrap()).unwrap();
        assert_eq!(
            body,
            serde_json::json!({"detail":"stale browser frame; the input was not sent", "code":"stale_frame"})
        );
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
            ..refact_browser::TabMeta::default()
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

    pub(super) fn request(path: &str, body: Body) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(format!("/v1/browser/project/{path}"))
            .header("content-type", "application/json")
            .body(body)
            .unwrap()
    }

    pub(super) async fn post(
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
            "/v1/browser/project/frames/ack",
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
                req.headers_mut()
                    .insert(header::HOST, HeaderValue::from_static("127.0.0.1:8001"));
                req.headers_mut().insert(
                    header::ORIGIN,
                    HeaderValue::from_static("http://127.0.0.1:8001"),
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

    pub(super) fn eval_string(tab: &headless_chrome::Tab, expression: &str) -> String {
        tab.evaluate(expression, false)
            .unwrap()
            .value
            .and_then(|value| value.as_str().map(str::to_string))
            .unwrap_or_default()
    }

    pub(super) async fn observe_page(tab: &headless_chrome::Tab, expression: &str, expected: &str) {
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

    /// A local HTTP endpoint that holds its first `GET /hold` until released, so a batch can be
    /// paused mid-step while other requests use the runtime. Chrome also opens speculative
    /// connections that close or idle without a request, so every connection is read and only
    /// the hold request arrives and gets the answer.
    async fn held_request_server() -> (
        String,
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hold_url = format!("http://{}/hold", listener.local_addr().unwrap());
        let (arrived_tx, arrived_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let mut heads = tokio::task::JoinSet::new();
            let mut stream = loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        heads.spawn(request_head(accepted.unwrap().0));
                    }
                    Some(read) = heads.join_next() => {
                        let (stream, head) = read.unwrap();
                        if head.starts_with("GET /hold ") {
                            break stream;
                        }
                    }
                }
            };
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

    pub(super) struct LiveProject {
        _cache: tempfile::TempDir,
        _project: tempfile::TempDir,
        pub(super) app: crate::app_state::AppState,
        pub(super) router: axum::Router,
        scope: ProjectBrowserScope,
        pub(super) ensured:
            crate::integrations::browser_runtime::project_browser::EnsuredProjectRuntime,
    }

    impl LiveProject {
        pub(super) async fn start() -> Self {
            Self::start_with_status(true).await
        }

        pub(super) async fn start_with_status(start_bus: bool) -> Self {
            let _ = tracing_subscriber::fmt()
                .with_env_filter("refact_browser=warn")
                .with_test_writer()
                .try_init();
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

        pub(super) async fn stop(self) {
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

    pub(super) async fn ready_status(app: &AppState) -> serde_json::Value {
        match bus_status(app).await.0 {
            BusStatus::Ready(payload) => status_json(&payload),
            BusStatus::Busy(payload, _) => panic!("browser busy: {payload:?}"),
            BusStatus::Unavailable => panic!("browser status unavailable"),
        }
    }

    pub(super) fn bus_key(app: &AppState, topic: Topic, resource: Option<&str>) -> TopicKey {
        let mut key = crate::event_bus_core::project_key(&app.gcx, topic);
        if let refact_runtime_api::event_bus::Scope::Project {
            resource_id, ..
        } = &mut key.scope
        {
            *resource_id = resource.map(str::to_owned);
        }
        key
    }

    pub(super) async fn subscribe_browser(
        app: &AppState,
        key: TopicKey,
    ) -> Result<Connection, ErrorCode> {
        let hub = &app.gcx.event_bus;
        let principal = Principal::new("engine-operator".into());
        let mut connection = hub.open(principal.clone(), crate::event_bus_core::identity(&app.gcx))?;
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

    pub(super) async fn status_until(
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

    pub(super) async fn frame_stream(app: &AppState, tab: &str) -> Result<Connection, ErrorCode> {
        subscribe_browser(app, bus_key(app, Topic::BrowserFrame, Some(tab))).await
    }

    pub(super) async fn stream_record(
        body: &mut Connection,
    ) -> (serde_json::Value, hyper::body::Bytes) {
        let (frame, jpeg, _) = stream_record_seq(body).await;
        (frame, jpeg)
    }

    /// The next whole frame record with the bus sequence it is acknowledged by.
    pub(super) async fn stream_record_seq(
        body: &mut Connection,
    ) -> (
        serde_json::Value,
        hyper::body::Bytes,
        refact_runtime_api::event_bus::Seq,
    ) {
        tokio::time::timeout(Duration::from_secs(12), async {
            let mut parts = Vec::new();
            let mut began = false;
            loop {
                match body.next().await.expect("event bus connection closed") {
                    WireRecord::Data(record) => match record.data_type {
                        DataType::Snapshot => {
                            let jpeg = base64::prelude::BASE64_STANDARD
                                .decode(record.payload["data"].as_str().unwrap())
                                .unwrap();
                            return (record.payload, jpeg.into(), record.seq);
                        }
                        DataType::SnapshotBegin => {
                            parts.clear();
                            began = true;
                        }
                        DataType::SnapshotChunk if !began => {}
                        DataType::SnapshotChunk => parts.extend(
                            base64::prelude::BASE64_STANDARD
                                .decode(record.payload["data"].as_str().unwrap())
                                .unwrap(),
                        ),
                        DataType::SnapshotEnd if !began => {}
                        DataType::SnapshotEnd => {
                            let frame: serde_json::Value = serde_json::from_slice(&parts).unwrap();
                            let jpeg = base64::prelude::BASE64_STANDARD
                                .decode(frame["data"].as_str().unwrap())
                                .unwrap();
                            return (frame, jpeg.into(), record.seq);
                        }
                        DataType::Unavailable | DataType::Gap => {
                            parts.clear();
                            began = false;
                        }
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

    /// Acknowledges the frame records of one credited subscription, like the GUI does.
    #[derive(Clone)]
    pub(super) struct FrameAcker {
        connection_id: String,
        principal: Principal,
        key: TopicKey,
    }

    impl FrameAcker {
        pub(super) fn ack(&self, app: &AppState, seq: &serde_json::Value) -> Result<(), ErrorCode> {
            app.gcx.event_bus.ack(
                &self.principal,
                &refact_runtime_api::event_bus::AckRequest {
                    connection_id: self.connection_id.clone(),
                    topic: self.key.topic,
                    scope: self.key.scope.clone(),
                    seq: serde_json::from_value(seq.clone()).unwrap(),
                },
            )
        }
    }

    /// A frame subscription with receiver-driven credits.
    pub(super) async fn credited_frame_stream(
        app: &AppState,
        tab: &str,
        credits: u32,
    ) -> Result<(Connection, FrameAcker), ErrorCode> {
        let key = bus_key(app, Topic::BrowserFrame, Some(tab));
        let hub = &app.gcx.event_bus;
        let principal = Principal::new("engine-operator".into());
        let mut connection = hub.open(principal.clone(), crate::event_bus_core::identity(&app.gcx))?;
        let Some(WireRecord::Control(ControlEnvelope {
            record: ControlRecord::Hello(hello),
            ..
        })) = connection.next().await
        else {
            panic!("expected hello");
        };
        let admission = crate::event_bus::browser_topics::admit(app, &key).await;
        let mut interest = serde_json::to_value(&key).unwrap();
        interest["credits"] = credits.into();
        let control = serde_json::from_value(serde_json::json!({
            "connection_id": hello.connection_id, "request_id": 1, "replace": [interest],
        }))
        .unwrap();
        hub.commit_with_fresh_snapshots(
            &principal,
            control,
            |_| admission.map(|()| Partition::Project),
            |_| true,
        )?;
        Ok((
            connection,
            FrameAcker {
                connection_id: hello.connection_id,
                principal,
                key,
            },
        ))
    }

    pub(super) async fn frame_of(app: &AppState, tab: &str) -> serde_json::Value {
        stream_record(&mut frame_stream(app, tab).await.unwrap())
            .await
            .0
    }

    pub(super) async fn wait_unavailable(stream: &mut Connection) {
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

    pub(super) async fn wait_for_frame_error(stream: &mut Connection, expected: ErrorCode) {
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
                .route("/counter", axum::routing::get(|| async { axum::response::Html(DPR_COUNTER_PAGE) }))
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
        let gate = gate_of(&live.ensured.runtime, tab_id).await;
        fn painted_revision(frame: &serde_json::Value) -> &str {
            frame["spatial_revision"].as_str().unwrap()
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
        let (current, _) = matching(&mut body, (2.0, 1282, "First local page")).await;
        let current_token = current["spatial_revision"].as_str().unwrap();
        let started = Instant::now();
        let (status, ack) =
            click(current_token, 260.0 * 641.0 / 1282.0, 414.0 * 479.0 / 958.0).await;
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
        assert_ne!(next["spatial_revision"], current["spatial_revision"]);
        eprintln!(
            "local link input ACK in {gesture_ack:?}; sharp destination paint in {:?}",
            started.elapsed()
        );
        let (status, resized) = post(
            &live.router,
            "resize",
            serde_json::json!({
                "runtime_id": runtime_id, "tab_id": tab_id, "width": 649, "height": 499,
                "device_scale_factor": 1.8,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resized}");
        let (status, stale) = click(painted_revision(&next), 300.0, 300.0).await;
        assert_eq!(status, StatusCode::CONFLICT, "{stale}");
        let (status, nav) = post(
            &live.router,
            "navigate",
            serde_json::json!({"url": format!("{base}/counter"), "tab_id": tab_id}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{nav}");
        let pane = (649.0, 499.0, 1.8);
        let (_, soft) = next_decoded_frame(&mut body, Duration::from_secs(10), |frame, image| {
            interactive_at(frame, pane)
                && image.width() == 649
                && rgb_near(css_rgb(frame, image, DPR_MARKER_AT), DPR_MARKER[0])
        })
        .await
        .expect("an interactive DPR 1.8 frame of the counter page");
        let clicking = Instant::now();
        let mut clicks = 0;
        let mut steady = None;
        let mut sharp = None;
        let mut tokens = Vec::new();
        while clicks < 6 || clicking.elapsed() < Duration::from_secs(7) {
            let (frame, image) =
                next_decoded_frame(&mut body, Duration::from_secs(6), |frame, image| {
                    interactive_at(frame, pane)
                        && image.width() > 649
                        && rgb_near(css_rgb(frame, image, DPR_MARKER_AT), DPR_MARKER[clicks % 3])
                })
                .await
                .unwrap_or_else(|| {
                    panic!(
                        "no sharp interactive frame after {clicks} clicks; spatial changes: {:?}",
                        gate.spatial_changes()
                    )
                });
            steady.get_or_insert_with(|| {
                gate.spatial_changes().last().map(|(revision, _)| *revision)
            });
            let token = painted_revision(&frame).to_string();
            assert_eq!(
                blocking(|| eval_string(&tab, "document.title")),
                format!("clicks {clicks}")
            );
            let (status, ack) = click(&token, 400.0, 350.0).await;
            assert_eq!(
                status,
                StatusCode::ACCEPTED,
                "click {clicks} with a sharp frame's token: {ack}; spatial changes: {:?}",
                gate.spatial_changes()
            );
            tokens.push(token);
            clicks += 1;
            observe_page(&tab, "String(window.clicks)", &clicks.to_string()).await;
            sharp.get_or_insert(image);
            next_decoded_frame(&mut body, Duration::from_secs(3), |frame, image| {
                interactive_at(frame, pane)
                    && rgb_near(css_rgb(frame, image, DPR_MARKER_AT), DPR_MARKER[clicks % 3])
            })
            .await
            .unwrap_or_else(|| {
                panic!(
                    "click {clicks} never reached a delivered interactive frame; spatial changes: {:?}",
                    gate.spatial_changes()
                )
            });
        }
        assert!(
            tokens.windows(2).all(|pair| pair[0] != pair[1]),
            "each sharp capture paints a new token: {tokens:?}"
        );
        let (settled, _) = next_decoded_frame(&mut body, Duration::from_secs(6), |frame, image| {
            interactive_at(frame, pane)
                && image.width() > 649
                && rgb_near(css_rgb(frame, image, DPR_MARKER_AT), DPR_MARKER[clicks % 3])
        })
        .await
        .unwrap_or_else(|| {
            panic!(
                "no sharp frame of the last click: {:?}",
                gate.spatial_changes()
            )
        });
        let token = painted_revision(&settled).to_string();
        let settled_change = gate.spatial_changes().last().copied();
        let idle = Instant::now();
        while idle.elapsed() < Duration::from_secs(7) {
            if let Some((frame, image)) =
                next_decoded_frame(&mut body, Duration::from_millis(500), |_, _| true).await
            {
                assert!(
                    rgb_near(
                        css_rgb(&frame, &image, DPR_MARKER_AT),
                        DPR_MARKER[clicks % 3]
                    ),
                    "an idle frame must not show older content: {frame}"
                );
                if frame["spatial_input"] == true {
                    assert_eq!(
                        painted_revision(&frame),
                        token,
                        "an idle static page keeps its token: {frame}"
                    );
                }
            }
        }
        assert_eq!(
            gate.spatial_changes().last().copied(),
            settled_change,
            "nothing on an idle static page retires its token"
        );
        assert_eq!(
            blocking(|| eval_string(&tab, "document.title")),
            format!("clicks {clicks}")
        );
        let (status, ack) = click(&token, 400.0, 350.0).await;
        assert_eq!(
            status,
            StatusCode::ACCEPTED,
            "a click {:?} after the last repaint with the painted token: {ack}; spatial changes: {:?}",
            idle.elapsed(),
            gate.spatial_changes()
        );
        clicks += 1;
        observe_page(&tab, "String(window.clicks)", &clicks.to_string()).await;
        assert_eq!(blocking(|| eval_string(&tab, "window.last")), "400,350");
        let changes = gate.spatial_changes();
        let unexpected = changes
            .iter()
            .filter(|(revision, reason)| {
                Some(*revision) > steady.flatten()
                    && !matches!(
                        reason,
                        refact_browser::tab_gate::SpatialChange::CaptureStarted
                            | refact_browser::tab_gate::SpatialChange::CaptureFinished
                    )
            })
            .collect::<Vec<_>>();
        assert!(
            unexpected.is_empty(),
            "only sharp captures retire tokens on a static DPR 1.8 page: {unexpected:?} in {changes:?}"
        );
        eprintln!(
            "DPR 1.8 static page: {clicks} clicks over {:?}; spatial changes {changes:?}",
            clicking.elapsed()
        );
        let alternations = |image: &image::RgbImage, y: u32| {
            (16..40)
                .map(|x| image.get_pixel(x, y).0[1])
                .collect::<Vec<_>>()
                .windows(2)
                .filter(|pair| pair[0].abs_diff(pair[1]) > 96)
                .count()
        };
        let sharp = sharp.unwrap();
        assert_eq!(sharp.dimensions(), (1168, 898));
        let (sharp_detail, soft_detail) = (alternations(&sharp, 36), alternations(&soft, 20));
        eprintln!(
            "DPR 1.8 device-pixel stripe alternations: sharp {sharp_detail}, soft {soft_detail}"
        );
        assert!(
            sharp_detail >= 18 && soft_detail <= 12,
            "the DPR 1.8 sharp frame resolves single device-pixel stripes the soft frame cannot"
        );
        let (status, resized) = post(
            &live.router,
            "resize",
            serde_json::json!({
                "runtime_id": runtime_id, "tab_id": tab_id, "width": 653, "height": 499,
                "device_scale_factor": 1.8,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resized}");
        let (status, stale) = click(&token, 400.0, 350.0).await;
        assert_eq!(status, StatusCode::CONFLICT, "{stale}");
        assert_eq!(
            blocking(|| eval_string(&tab, "String(window.clicks)")),
            clicks.to_string()
        );
        drop(body);
        server.abort();
        live.stop().await;
    }

    const DPR_COUNTER_PAGE: &str = concat!(
        "<!doctype html><title>clicks 0</title><style>body{margin:0;background:#fff}",
        "#stripes{height:60px;background:repeating-linear-gradient(90deg,",
        "#000 0 calc(1px / 1.8),#fff calc(1px / 1.8) calc(2px / 1.8))}",
        "#marker{position:absolute;left:20px;top:80px;width:200px;height:200px;",
        "background:rgb(220,30,30)}</style><div id=stripes></div><div id=marker></div><script>",
        "const colors=['rgb(220,30,30)','rgb(30,160,30)','rgb(30,60,220)'];window.clicks=0;",
        "window.last='';addEventListener('click',e=>{clicks++;last=e.clientX+','+e.clientY;",
        "marker.style.background=colors[clicks%3];document.title='clicks '+clicks})</script>"
    );
    const DPR_MARKER: [[u8; 3]; 3] = [[220, 30, 30], [30, 160, 30], [30, 60, 220]];
    const DPR_MARKER_AT: (f64, f64) = (120.0, 180.0);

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
        // The adoption pump adopts such tabs on its own; pause it so only the mutations act.
        runtime
            .lock()
            .await
            .store_shell_adoption(tokio::spawn(async {}));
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

        {
            let mut rt = runtime.lock().await;
            let wake = rt.ownership.shell_adoption_wake().cloned().unwrap();
            let pump = adoption::start(
                Arc::downgrade(&runtime),
                Arc::downgrade(&rt.ownership),
                rt.attached_chat_id().unwrap(),
                live.app.gcx.shutdown_flag.clone(),
                wake,
            );
            rt.store_shell_adoption(pump);
        }
        let mut listed = ready_status(&live.app).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while !adopted(&*runtime.lock().await) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("status hands new tabs to the adoption pump, which adopts them");
        if !listed["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tab| tab["tab_id"] == stray_id.as_str())
        {
            listed = ready_status(&live.app).await;
        }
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

    pub(super) async fn gate_of(runtime: &RuntimeArc, tab_id: &str) -> Arc<TabGate> {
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

    pub(super) async fn open_served_tab(
        runtime: &RuntimeArc,
        url: String,
    ) -> Arc<headless_chrome::Tab> {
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

    pub(super) async fn tool_batch(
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
        // The adoption pump may briefly hold the new tab's gate while it adopts the target.
        let hold = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match gate.acquire(GateUse::Frame, Instant::now()) {
                    Ok(hold) => break hold,
                    Err(GateUse::Tool) => tokio::time::sleep(Duration::from_millis(20)).await,
                    Err(other) => panic!("the new tab's gate is held by {other:?}"),
                }
            }
        })
        .await
        .expect("background adoption releases the new tab's gate");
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
                device_scale_factor: None,
                zoom: 1.0,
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

    #[test]
    fn navigate_urls_allow_only_http_https_blank_and_http_source() {
        assert_eq!(validate_navigate_url("about:blank").unwrap(), "about:blank");
        assert!(validate_navigate_url(" https://example.com/a ").is_ok());
        assert!(validate_navigate_url("http://localhost:3000").is_ok());
        assert_eq!(
            validate_navigate_url("view-source:https://example.com").unwrap(),
            "view-source:https://example.com/"
        );
        for bad in [
            "",
            "javascript:alert(1)",
            "file:///etc/passwd",
            "chrome://settings",
            "data:text/html,hi",
            "view-source:file:///etc/passwd",
            "view-source:about:blank",
            "view-source:view-source:https://example.com",
            "https://name:password@example.com",
            "https://",
            "not a url",
        ] {
            assert!(validate_navigate_url(bad).is_err(), "{bad}");
        }
        assert!(validate_navigate_url(&format!("https://e.com/{}", "a".repeat(9000))).is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn project_browser_accepts_matching_lan_origin_only_on_a_lan_bind() {
        use axum::extract::ConnectInfo;
        use std::net::SocketAddr;
        for daemon_managed in [false, true] {
            for (bind, expected) in [
                ("0.0.0.0", StatusCode::NOT_FOUND),
                ("127.0.0.1", StatusCode::FORBIDDEN),
            ] {
                let mut gcx = crate::global_context::tests::make_test_gcx().await;
                let project = tempfile::tempdir().unwrap();
                let cmdline = &mut Arc::get_mut(&mut gcx).unwrap().cmdline;
                cmdline.http_host = Some(bind.into());
                if daemon_managed {
                    cmdline.daemon_endpoint = "http://127.0.0.1:8488".into();
                    cmdline.project_id = PROJECT_ID.into();
                    cmdline.workspace_folder = project.path().to_str().unwrap().into();
                }
                *gcx.documents_state.workspace_folders.lock().unwrap() =
                    vec![project.path().into()];
                let app = AppState::from_gcx(gcx).await;
                let router = crate::http::routers::make_refact_http_server(app);
                for peer in [None, Some("127.0.0.1:9999"), Some("192.0.2.1:9999")] {
                    let mut req = request("resize", Body::from(r#"{"width":800,"height":600}"#));
                    if let Some(peer) = peer {
                        req.extensions_mut()
                            .insert(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
                    }
                    req.headers_mut()
                        .insert(header::HOST, HeaderValue::from_static("devbox.lan:8001"));
                    req.headers_mut().insert(
                        header::ORIGIN,
                        HeaderValue::from_static("http://devbox.lan:8001"),
                    );
                    let response = router.clone().oneshot(req).await.unwrap();
                    assert_eq!(
                        response.status(),
                        expected,
                        "daemon={daemon_managed}, bind={bind}, peer={peer:?}"
                    );
                    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
                    let body: serde_json::Value =
                        serde_json::from_slice(&to_bytes(response.into_body()).await.unwrap())
                            .unwrap();
                    if expected == StatusCode::FORBIDDEN {
                        assert_eq!(body["code"], "untrusted_caller");
                    } else {
                        assert!(
                            body["detail"]
                                .as_str()
                                .is_some_and(|detail| detail.contains("not running")),
                            "{body}"
                        );
                    }
                }
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shell_v2_route_validation_does_not_need_chrome() {
        let (_app, router, _project) = harness(false).await;
        for (path, request) in [
            (
                "tab",
                serde_json::json!({"op":"new","opener_tab_id":"t","background":true,"initiator":"user"}),
            ),
            ("tab", serde_json::json!({"op":"duplicate","tab_id":"t"})),
            ("tab", serde_json::json!({"op":"reopen_closed"})),
            (
                "tab",
                serde_json::json!({"op":"set_access","tab_id":"t","agent_access":"user_only"}),
            ),
            (
                "navigate",
                serde_json::json!({"op":"reload","ignore_cache":true}),
            ),
            ("navigate", serde_json::json!({"op":"stop"})),
            (
                "navigate",
                serde_json::json!({"url":"view-source:https://example.test/","transition":"typed"}),
            ),
            (
                "input",
                serde_json::json!({"kind":"key","runtime_id":"r","tab_id":"t","key":"a","code":"KeyA","location":0,"auto_repeat":true,"commands":["selectAll"],"report_default_prevented":true}),
            ),
            (
                "input",
                serde_json::json!({"kind":"pointer","runtime_id":"r","tab_id":"t","events":[{"phase":"move","x":1,"y":2,"button":"none","buttons":0,"click_count":0,"t":0}]}),
            ),
            (
                "resize",
                serde_json::json!({"width":640,"height":480,"zoom":2}),
            ),
        ] {
            let (status, body) = post(&router, path, request.clone()).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path} {request}: {body}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn viewer_resize_requires_a_tab_before_runtime_lookup() {
        let (_app, router, _project) = harness(false).await;
        let (status, body) = post(
            &router,
            "resize",
            serde_json::json!({"width":640,"height":480,"viewer_id":"viewer"}),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["code"], "invalid_request");
        assert_eq!(body["detail"], "tab_id is required with viewer_id");
    }

    #[test]
    fn shell_v2_input_validation_and_dispatch_plans() {
        let mut data = serde_json::json!({
            "runtime_id":"r", "tab_id":"t", "kind":"pointer", "modifiers":["Shift"],
            "events":[{"phase":"down","x":20,"y":40,"button":"left","buttons":1,"click_count":2,"t":0}]
        });
        let parse = |data| serde_json::from_value::<InputBody>(data).unwrap();
        let plan = InputPlan::new(validate_input(&parse(data.clone()), 8).unwrap(), 8).unwrap();
        assert!(plan.spatial());
        assert!(matches!(&plan.events[0], PlannedInput::Mouse(event)
            if event.event_type == MouseEventType::Pressed && event.click_count == Some(2)
            && event.buttons == Some(1) && event.modifiers == 8));
        data["events"][0]["buttons"] = 0.into();
        assert!(validate_input(&parse(data.clone()), 8).is_err());
        data["events"] = serde_json::json!([]);
        assert!(validate_input(&parse(data), 8).is_err());

        let mut data = serde_json::json!({
            "runtime_id":"r", "tab_id":"t", "kind":"key", "key":"a", "code":"KeyQ",
            "location":2, "auto_repeat":true, "commands":["selectAll"], "modifiers":["Ctrl"]
        });
        let post = parse(data.clone());
        let mut plan = InputPlan::new(validate_input(&post, 2).unwrap(), 2).unwrap();
        assert_eq!(plan.apply_key_metadata(&post).as_deref(), Some("KeyQ"));
        assert!(
            matches!(&plan.events[1], PlannedInput::Key(KeyboardDispatch::Key(event))
            if event.code == "KeyQ" && event.location == 2 && event.auto_repeat == Some(true)
            && event.commands.as_ref().unwrap() == &["selectAll"])
        );
        assert!(
            matches!(&plan.events[2], PlannedInput::Key(KeyboardDispatch::Key(event))
            if event.code == "KeyQ" && event.location == 2 && event.commands.is_none())
        );
        data["location"] = 4.into();
        assert!(validate_input(&parse(data.clone()), 2).is_err());
        data["commands"] = serde_json::json!(["insertHTML"]);
        assert!(serde_json::from_value::<InputBody>(data).is_err());
    }

    #[test]
    fn shell_v2_zoom_is_clamped_to_safe_css_and_raster_dimensions() {
        let pane = validate_pane(640, 480, Some(1.5)).unwrap();
        let (scaled, zoom) = zoomed_pane(pane, Some(2.0)).unwrap();
        assert_eq!(
            (
                scaled.width,
                scaled.height,
                scaled.device_scale_factor,
                zoom
            ),
            (320, 240, Some(3.0), 2.0)
        );
        let (limited, zoom) = zoomed_pane(pane, Some(5.0)).unwrap();
        assert_eq!(
            (
                limited.width,
                limited.height,
                limited.device_scale_factor,
                zoom
            ),
            (160, 120, Some(6.0), 4.0)
        );
        assert!(validate_pane(120, 120, Some(0.25)).is_ok());
        assert!(validate_pane(819, 819, Some(10.0)).is_ok());
        assert!(validate_pane(820, 819, Some(10.0)).is_err());
        assert!(validate_pane(721, 120, Some(1.0)).is_err());
        assert!(zoomed_pane(pane, Some(5.01)).is_err());
        for (width, height, requested, css_width) in [(239, 239, 2.0, 120), (3277, 600, 0.8, 4096)]
        {
            let pane = validate_pane(width, height, Some(1.0)).unwrap();
            let (scaled, applied) = zoomed_pane(pane, Some(requested)).unwrap();
            assert_eq!((scaled.width, applied), (css_width, requested));
        }
    }

    #[test]
    fn shell_v2_tab_ops_reject_fields_for_a_different_operation() {
        for bad in [
            serde_json::json!({"op":"new","initiator":"page"}),
            serde_json::json!({"op":"duplicate","tab_id":"a","url":"about:blank"}),
            serde_json::json!({"op":"close","run_unload_handlers":true}),
            serde_json::json!({"op":"reopen_closed","tab_id":"a"}),
            serde_json::json!({"op":"set_access","tab_id":"a","agent_access":"agent"}),
        ] {
            assert!(
                serde_json::from_value::<TabBody>(bad.clone()).is_err(),
                "{bad}"
            );
        }
    }

    async fn shell_fixture(
        live: &LiveProject,
        page: &'static str,
    ) -> (Arc<headless_chrome::Tab>, tokio::task::JoinHandle<()>) {
        let (url, server) = serve_fixture(page).await;
        let tab = live.ensured.runtime.lock().await.get_active_tab().unwrap();
        let (status, body) = post(
            &live.router,
            "navigate",
            serde_json::json!({"url":url,"transition":"typed"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        observe_page(&tab, "document.readyState", "complete").await;
        (tab, server)
    }

    async fn shell_input(
        live: &LiveProject,
        tab: &headless_chrome::Tab,
        mut input: serde_json::Value,
    ) -> serde_json::Value {
        input["runtime_id"] = live.ensured.runtime_id.clone().into();
        input["tab_id"] = tab.get_target_id().clone().into();
        let (status, body) = post(&live.router, "input", input).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        body
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn shell_v2_zoom_keeps_physical_raster_and_fences_pointer_mapping() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let (tab, server) = shell_fixture(
            &live,
            include_str!("../../../../../../tests/browser_fixtures/shell-zoom.html"),
        )
        .await;
        let runtime = &live.ensured.runtime_id;
        let tab_id = tab.get_target_id();
        let (status, body) = post(
            &live.router,
            "resize",
            serde_json::json!({
                "runtime_id":runtime,"tab_id":tab_id,"viewer_id":"zoom","claim":true,
                "width":640,"height":480,"device_scale_factor":1.0,"zoom":2
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["zoom"], 2.0);
        assert!(body["owner_epoch"].is_u64());
        observe_page(
            &tab,
            "document.querySelector('#metrics').value",
            "320,240,2,1",
        )
        .await;
        let mut stream = frame_stream(&live.app, tab_id).await.unwrap();
        let (frame, image) =
            next_decoded_frame(&mut stream, Duration::from_secs(10), |frame, image| {
                frame["viewport"]["width"] == 320.0
                    && image.width() == 640
                    && frame["spatial_input"] == true
            })
            .await
            .expect("zoomed sharp raster of the old physical width");
        let dark = image.get_pixel(20, 12)[0];
        let light = image.get_pixel(21, 12)[0];
        assert!(
            dark.abs_diff(light) > 90,
            "stripes were blurred: {dark}, {light}"
        );
        shell_input(
            &live,
            &tab,
            serde_json::json!({"kind":"pointer","viewer_id":"zoom",
            "spatial_revision":frame["spatial_revision"],"events":[
                {"phase":"down","x":100,"y":80,"button":"left","buttons":1,"click_count":1,"t":0},
                {"phase":"up","x":100,"y":80,"button":"left","buttons":0,"click_count":1,"t":1}
            ]}),
        )
        .await;
        observe_page(&tab, "document.title", "100,80").await;
        let status = ready_status(&live.app).await;
        let row = status["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["tab_id"] == tab_id.as_str())
            .unwrap();
        assert_eq!(row["zoom"], 2.0, "{status}");
        drop(stream);
        server.abort();
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn bus_status_reports_document_titles_and_a_null_opener() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let (tab, server) =
            shell_fixture(&live, "<!doctype html><title>Status document title</title>").await;
        let (status, opened) = post(
            &live.router,
            "tab",
            serde_json::json!({"op":"new","url":tab.get_url(),"initiator":"user"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{opened}");
        let id = opened["new_tab_id"].as_str().unwrap().to_string();
        let hub = live
            .ensured
            .runtime
            .lock()
            .await
            .ownership
            .shell_events()
            .unwrap()
            .clone();
        tokio::time::timeout(Duration::from_secs(10), async {
            while hub.tab(&id).map(|state| state.title).as_deref() != Some("Status document title")
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the shell state learns the document title");
        let (BusStatus::Ready(status), _) = bus_status(&live.app).await else {
            panic!("browser status is not ready");
        };
        let row = status.tabs.iter().find(|row| row.tab_id == id).unwrap();
        assert_eq!(row.title, "Status document title");
        assert_eq!(row.opener_tab_id, Some(None));
        let json = serde_json::to_value(&status).unwrap();
        let entry = json["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["tab_id"] == id.as_str())
            .unwrap();
        assert_eq!(entry.get("opener_tab_id"), Some(&serde_json::Value::Null));
        server.abort();
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn shell_v2_tab_duplicate_reopen_access_and_agent_navigation_refusal() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let (tab, server) =
            shell_fixture(&live, "<!doctype html><title>Tab operations</title>").await;
        let (status, empty) = post(
            &live.router,
            "tab",
            serde_json::json!({"op":"reopen_closed"}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(empty["code"], "nothing_to_reopen");
        let tab_id = tab.get_target_id();
        let (status, created) = post(&live.router, "tab", serde_json::json!({
            "op":"new","opener_tab_id":tab_id,"chat_id":"chat-a","initiator":"user","background":true,"url":tab.get_url()
        })).await;
        assert_eq!(status, StatusCode::OK, "{created}");
        let user = created["new_tab_id"].as_str().unwrap();
        let entry = created["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tab| tab["tab_id"] == user)
            .unwrap();
        assert_eq!(entry["opened_by_chat"], "chat-a");
        assert_eq!(entry["last_chat"], serde_json::Value::Null);
        assert_eq!(entry["last_used_ms"], serde_json::Value::Null);
        assert_eq!(entry["opener_tab_id"], tab_id.as_str());
        assert_eq!(entry["initiator"], "user");
        {
            use crate::integrations::browser_models::TabTarget;
            use crate::integrations::browser_runtime::project_browser::chat_default_target;
            let mut rt = live.ensured.runtime.lock().await;
            let old = rt.get_active_tab().unwrap().get_target_id().clone();
            rt.set_active_tab_target_id(user);
            let choice = blocking(|| chat_default_target(&mut rt, "chat-a")).unwrap();
            assert!(matches!(choice, TabTarget::Id { id } if id != user));
            rt.set_active_tab_target_id(old);
        }
        let (status, access) = post(
            &live.router,
            "tab",
            serde_json::json!({
                "op":"set_access","tab_id":user,"agent_access":"user_only"
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{access}");
        assert!(access["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tab| tab["tab_id"] == user && tab["agent_access"] == "user_only"));
        let (status, duplicate) = post(
            &live.router,
            "tab",
            serde_json::json!({"op":"duplicate","tab_id":user}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{duplicate}");
        let duplicate_id = duplicate["new_tab_id"].as_str().unwrap();
        assert_ne!(duplicate_id, user);
        assert!(duplicate["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tab| tab["tab_id"] == duplicate_id && tab["agent_access"] == "user_only"));
        let copy = live
            .ensured
            .runtime
            .lock()
            .await
            .find_tab(duplicate_id)
            .unwrap();
        observe_page(&copy, "document.title", "Tab operations").await;
        let (status, closed) = post(
            &live.router,
            "tab",
            serde_json::json!({"op":"close","tab_id":duplicate_id}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{closed}");
        let ownership = live.ensured.runtime.lock().await.ownership.clone();
        tokio::time::timeout(Duration::from_secs(5), async {
            while tab_state::recent_closed(&ownership).is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        let hub = ownership.shell_events().unwrap();
        let mut invalid = refact_browser::shell::events::TabState::new("reopen-invalid");
        invalid.url = "data:text/html,private".into();
        let epoch = ownership.connection_epoch();
        hub.publish_in_epoch(
            epoch,
            refact_browser::shell::events::ShellEvent::TabCreated {
                tab: invalid,
                opener_tab_id: None,
                disposition: refact_browser::shell::events::Disposition::Background,
                initiator: refact_browser::shell::events::CreationInitiator::User,
            },
        );
        tab_state::mark_close(&ownership, "reopen-invalid", CloseReason::User);
        tab_state::target_destroyed(&ownership, epoch, "reopen-invalid");
        assert_eq!(tab_state::recent_closed(&ownership).len(), 2);
        let (status, reopened) = post(
            &live.router,
            "tab",
            serde_json::json!({"op":"reopen_closed"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{reopened}");
        let reopened_id = reopened["new_tab_id"].as_str().unwrap();
        assert_ne!(reopened_id, duplicate_id);
        assert!(tab_state::recent_closed(&ownership).is_empty());
        assert!(reopened["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tab| tab["tab_id"] == reopened_id && tab["agent_access"] == "user_only"));
        let copy = live
            .ensured
            .runtime
            .lock()
            .await
            .find_tab(reopened_id)
            .unwrap();
        observe_page(&copy, "document.title", "Tab operations").await;
        let gate = gate_of(&live.ensured.runtime, tab_id).await;
        let hold = gate.acquire(GateUse::Tool, Instant::now()).unwrap();
        let (status, busy) = post(
            &live.router,
            "navigate",
            serde_json::json!({"op":"stop","tab_id":tab_id}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{busy}");
        assert_eq!(busy["code"], "tab_busy");
        assert_eq!(busy["holder"], "agent");
        drop(hold);
        server.abort();
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn shell_v2_keys_report_page_prevention_and_run_edit_commands() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let (tab, server) = shell_fixture(
            &live,
            include_str!("../../../../../../tests/browser_fixtures/contenteditable.html"),
        )
        .await;
        blocking(|| tab.evaluate("(() => { document.querySelector('#editor').focus(); addEventListener('keydown', e => { if (e.code === 'KeyF' && e.ctrlKey) e.preventDefault(); }); })()", false)).unwrap();
        for (key, code, expected) in [("f", "KeyF", true), ("g", "KeyG", false)] {
            let reply = shell_input(&live, &tab, serde_json::json!({
                "kind":"key","key":key,"code":code,"modifiers":["Ctrl"],"report_default_prevented":true
            })).await;
            assert_eq!(reply["default_prevented"], expected, "{reply}");
        }
        shell_input(
            &live,
            &tab,
            serde_json::json!({"kind":"text","text":"selection"}),
        )
        .await;
        observe_page(
            &tab,
            "document.querySelector('#editor').textContent",
            "selection",
        )
        .await;
        shell_input(
            &live,
            &tab,
            serde_json::json!({"kind":"key","key":"F2","commands":["selectAll"]}),
        )
        .await;
        observe_page(&tab, "getSelection().toString()", "selection").await;
        blocking(|| {
            tab.evaluate(
                "addEventListener('copy', () => document.title = 'copied')",
                false,
            )
        })
        .unwrap();
        shell_input(
            &live,
            &tab,
            serde_json::json!({"kind":"key","key":"F2","commands":["copy"]}),
        )
        .await;
        assert_eq!(eval_string(&tab, "document.title"), "copied");
        shell_input(
            &live,
            &tab,
            serde_json::json!({"kind":"key","key":"F2","commands":["cut"]}),
        )
        .await;
        observe_page(&tab, "document.querySelector('#editor').textContent", "").await;
        shell_input(
            &live,
            &tab,
            serde_json::json!({"kind":"key","key":"F2","commands":["paste"]}),
        )
        .await;
        observe_page(
            &tab,
            "document.querySelector('#editor').textContent",
            "selection",
        )
        .await;
        shell_input(
            &live,
            &tab,
            serde_json::json!({"kind":"key","key":"F2","commands":["undo"]}),
        )
        .await;
        observe_page(&tab, "document.querySelector('#editor').textContent", "").await;
        shell_input(
            &live,
            &tab,
            serde_json::json!({"kind":"key","key":"F2","commands":["redo"]}),
        )
        .await;
        observe_page(
            &tab,
            "document.querySelector('#editor').textContent",
            "selection",
        )
        .await;
        blocking(|| tab.evaluate("addEventListener('keydown', e => { if (e.code === 'KeyF') { const until = performance.now() + 300; while (performance.now() < until) {} } }, true)", false)).unwrap();
        let start = Instant::now();
        let report = shell_input(&live, &tab, serde_json::json!({"kind":"key","key":"f","code":"KeyF","report_default_prevented":true})).await;
        assert_eq!(
            report.get("default_prevented"),
            Some(&serde_json::Value::Null)
        );
        assert!(start.elapsed() >= refact_browser::shell::keys::REPORT_TIMEOUT);
        server.abort();
        live.stop().await;
    }

    fn shell_pointer_event(
        phase: &str,
        x: u32,
        y: u32,
        buttons: u32,
        clicks: u32,
    ) -> serde_json::Value {
        serde_json::json!({"phase":phase,"x":x,"y":y,"button":if phase == "move" && buttons == 0 { "none" } else { "left" },"buttons":buttons,"click_count":clicks,"t":0})
    }

    #[test]
    fn ee_r3_pointer_batch_limit_is_two_per_viewer() {
        let tab = PointerTab {
            owner: std::sync::Weak::new(),
            tab: std::sync::Weak::new(),
            gate: std::sync::Weak::new(),
            world: Default::default(),
            epoch: 0,
            state: Default::default(),
        };
        let a = Some(String::from("viewer-a"));
        let b = Some(String::from("viewer-b"));
        let first = tab.reserve(&a).unwrap();
        let _second = tab.reserve(&a).unwrap();
        assert!(tab.reserve(&a).is_none());
        let _other = tab.reserve(&b).unwrap();
        drop(first);
        assert!(tab.reserve(&a).is_some());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn shell_v2_pointer_hover_stylesheet_menu_drag_selection_and_triple_click() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let (tab, server) = shell_fixture(&live, concat!(
            "<!doctype html><style>body{margin:0;font:24px sans-serif}#sub{display:none}#menu:hover #sub{display:block}</style>",
            "<div id='menu' style='position:absolute;left:10px;top:10px;width:200px;height:40px'>Menu",
            "<div id='sub' style='position:absolute;top:40px;width:200px;height:40px'>Sub</div></div>",
            "<p id='sel' style='margin:150px 0 0 10px'>Select these words please</p>",
        ))
        .await;
        let (status, resized) = post(
            &live.router,
            "resize",
            serde_json::json!({
                "runtime_id":live.ensured.runtime_id,"tab_id":tab.get_target_id(),
                "width":800,"height":600,"device_scale_factor":1
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resized}");
        observe_page(&tab, "String(innerWidth)", "800").await;
        let pointer = |events: serde_json::Value| {
            shell_input(
                &live,
                &tab,
                serde_json::json!({"kind":"pointer","viewer_id":"selection","events":events}),
            )
        };
        let event = shell_pointer_event;
        pointer(serde_json::json!([event("move", 60, 30, 0, 0)])).await;
        observe_page(
            &tab,
            "getComputedStyle(document.querySelector('#sub')).display",
            "block",
        )
        .await;
        pointer(serde_json::json!([event("move", 60, 65, 0, 0)])).await;
        observe_page(
            &tab,
            "String(document.querySelector('#sub').matches(':hover'))",
            "true",
        )
        .await;
        pointer(serde_json::json!([event("move", 12, 165, 0, 0)])).await;
        pointer(serde_json::json!([
            event("down", 12, 165, 1, 1),
            event("move", 40, 165, 1, 0)
        ]))
        .await;
        for x in (70..=400).step_by(30) {
            pointer(serde_json::json!([event("move", x, 165, 1, 0)])).await;
        }
        pointer(serde_json::json!([event("up", 400, 165, 0, 1)])).await;
        observe_page(
            &tab,
            "String(getSelection()).trim()",
            "Select these words please",
        )
        .await;
        blocking(|| tab.evaluate("getSelection().removeAllRanges()", false)).unwrap();
        pointer(serde_json::json!([
            event("move", 100, 165, 0, 0),
            event("down", 100, 165, 1, 1),
            event("up", 100, 165, 0, 1),
            event("down", 100, 165, 1, 2),
            event("up", 100, 165, 0, 2),
            event("down", 100, 165, 1, 3),
            event("up", 100, 165, 0, 3)
        ]))
        .await;
        observe_page(
            &tab,
            "String(getSelection()).trim()",
            "Select these words please",
        )
        .await;
        server.abort();
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn ee_r3_busy_hover_batches_do_not_consume_request_slots() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let (tab, server) = shell_fixture(&live, "<!doctype html><button style='width:180px;height:100px' onclick='document.title=\"clicked\"'>Click</button>").await;
        start_busy_loop(&tab, 400);
        let mut saw_pending = false;
        for x in 20..30 {
            let reply = shell_input(&live, &tab, serde_json::json!({"kind":"pointer","viewer_id":"viewer","events":[shell_pointer_event("move", x, 20, 0, 0)]})).await;
            saw_pending |= reply["input"]["pending_events"].as_u64().unwrap() >= 2;
        }
        assert!(saw_pending, "test must exercise unacknowledged hover input");
        shell_input(&live, &tab, serde_json::json!({"kind":"pointer","viewer_id":"viewer","events":[shell_pointer_event("down", 20, 20, 1, 1),shell_pointer_event("up", 20, 20, 0, 1)]})).await;
        observe_page(&tab, "document.title", "clicked").await;
        server.abort();
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn ee_r3_pointer_takeover_releases_without_click_and_masks_unheld_moves() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let (tab, server) = shell_fixture(&live, concat!(
            "<!doctype html><button id='danger' style='width:160px;height:80px'>Test</button>",
            "<script>window.events=[]; for(const type of ['mousedown','mouseup','click','mousemove'])",
            "addEventListener(type,e=>events.push([type,e.target.id,e.buttons]));</script>",
        )).await;
        let pointer = |viewer, phase, x, buttons| {
            shell_input(
                &live,
                &tab,
                serde_json::json!({
                    "kind":"pointer","viewer_id":viewer,"events":[shell_pointer_event(phase,x,20,buttons,1)]
                }),
            )
        };
        pointer("a", "down", 20, 1).await;
        pointer("b", "move", 50, 1).await;
        observe_page(
            &tab,
            "String(events.some(event=>event[0]==='mousemove' && event[1]==='danger'))",
            "true",
        )
        .await;
        assert_eq!(
            eval_string(
                &tab,
                "JSON.stringify(events.filter(event=>event[0]!=='mousemove').map(event=>event[0]))"
            ),
            "[\"mousedown\",\"mouseup\"]"
        );
        assert_eq!(
            eval_string(
                &tab,
                "String(events.findLast(event=>event[0]==='mousemove')[2])"
            ),
            "0"
        );
        server.abort();
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn ee_r3_new_tab_inherits_unzoomed_runtime_pane() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let (tab, server) = shell_fixture(&live, "<!doctype html><title>Zoom scope</title>").await;
        let (status, zoomed) = post(&live.router, "resize", serde_json::json!({
            "tab_id":tab.get_target_id(), "width":640,"height":480,"device_scale_factor":1,"zoom":2
        })).await;
        assert_eq!(status, StatusCode::OK, "{zoomed}");
        assert_eq!(zoomed["zoom"], 2.0);
        observe_page(&tab, "String(innerWidth)", "320").await;
        let (status, opened) = post(
            &live.router,
            "tab",
            serde_json::json!({"op":"new","url":tab.get_url(),"initiator":"user"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{opened}");
        let id = opened["new_tab_id"].as_str().unwrap();
        let (new_tab, hub) = {
            let rt = live.ensured.runtime.lock().await;
            (
                rt.find_tab(id).unwrap(),
                rt.ownership.shell_events().unwrap().clone(),
            )
        };
        observe_page(&new_tab, "document.title", "Zoom scope").await;
        assert_eq!(inner_width(&new_tab), "640");
        assert_eq!(
            opened["tabs"]
                .as_array()
                .unwrap()
                .iter()
                .find(|tab| tab["tab_id"] == id)
                .unwrap()["zoom"],
            1.0
        );
        assert_eq!(hub.tab(id).unwrap().zoom, 1.0);
        server.abort();
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn ee_r3_zoom_echo_and_tab_state_follow_tool_override() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        use refact_browser::context_state::ViewportState;
        use refact_browser::tab_gate::EffectiveEmulation;
        let live = LiveProject::start().await;
        let (tab, server) = shell_fixture(&live, "<!doctype html><title>Override</title>").await;
        let id = tab.get_target_id();
        let size = |viewer, claim| serde_json::json!({"tab_id":id,"viewer_id":viewer,"claim":claim,"width":640,"height":480,"device_scale_factor":1.0,"zoom":2});
        let (status, body) = post(&live.router, "resize", size("owner", true)).await;
        assert_eq!((status, body["zoom"].as_f64()), (StatusCode::OK, Some(2.0)));
        let (gate, hub) = {
            let mut rt = live.ensured.runtime.lock().await;
            let gate = rt.tab_gate(id);
            let hub = rt.ownership.shell_events().unwrap().clone();
            assert_eq!(hub.tab(id).unwrap().zoom, 2.0);
            rt.context_state.viewport = Some(ViewportState {
                width: 400,
                height: 300,
                device_scale_factor: 1.0,
                ..Default::default()
            });
            (gate, hub)
        };
        gate.set_effective_emulation(EffectiveEmulation::ToolContext {
            dpr: 1.0,
        });
        assert_eq!(hub.tab(id).unwrap().zoom, 1.0);
        for (viewer, claim, reason) in [
            ("other", false, viewers::OWNED_BY_ANOTHER),
            ("owner", false, "tool_viewport_override_active"),
            ("other", true, "tool_viewport_override_active"),
        ] {
            let (status, body) = post(&live.router, "resize", size(viewer, claim)).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["reason"], reason);
            assert_eq!(body["zoom"], 1.0);
        }
        live.ensured.runtime.lock().await.context_state.viewport = None;
        let mut frames = frame_stream(&live.app, id).await.unwrap();
        stream_record(&mut frames).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while hub.tab(id).unwrap().zoom != 2.0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the viewed tab's pane and zoom come back once the tool viewport is gone");
        drop(frames);
        server.abort();
        live.stop().await;
    }

    #[test]
    fn shell_v2_pointer_plan_checks_held_buttons_in_batch_order() {
        let up = shell_pointer_event("up", 20, 20, 0, 1);
        let down = shell_pointer_event("down", 20, 20, 1, 1);
        let request: InputBody = serde_json::from_value(serde_json::json!({
            "runtime_id":"r", "tab_id":"t", "kind":"pointer", "events":[up, down, up, up]
        }))
        .unwrap();
        let mut plan = InputPlan::new(validate_input(&request, 0).unwrap(), 0).unwrap();
        assert_eq!(plan.drop_unmatched_releases(MouseButton::Right.bit()), 2);
        assert!(
            matches!(plan.events.as_slice(), [PlannedInput::Mouse(down), PlannedInput::Mouse(up)]
            if down.event_type == MouseEventType::Pressed && up.event_type == MouseEventType::Released)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn shell_v2_pointer_unmatched_up_does_not_release_another_viewers_press() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let (tab, server) = shell_fixture(&live, "<!doctype html><script>window.ups = 0; addEventListener('mouseup', () => ups++)</script>").await;
        let pointer = |viewer, phase, buttons| {
            shell_input(
                &live,
                &tab,
                serde_json::json!({
                    "kind":"pointer", "viewer_id":viewer, "events":[shell_pointer_event(phase, 20, 20, buttons, 1)]
                }),
            )
        };
        pointer("owner", "down", 1).await;
        let dropped = pointer("other", "up", 0).await;
        assert_eq!(dropped["input_delivery"], "sent");
        assert_eq!(dropped["dropped_pointer_events"], 1);
        assert_eq!(eval_string(&tab, "String(ups)"), "0");
        assert_eq!(pointer("owner", "up", 0).await["input_delivery"], "sent");
        observe_page(&tab, "String(ups)", "1").await;
        server.abort();
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn shell_v2_pointer_hover_draw_drop_double_click_and_release() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let (tab, hover) = shell_fixture(
            &live,
            include_str!("../../../../../../tests/browser_fixtures/hover-menu.html"),
        )
        .await;
        let viewer = "pointer-test";
        let pointer = |events| {
            shell_input(
                &live,
                &tab,
                serde_json::json!({"kind":"pointer","viewer_id":viewer,"events":events}),
            )
        };
        let event = shell_pointer_event;
        pointer(vec![event("move", 20, 16, 0, 0)]).await;
        observe_page(
            &tab,
            "getComputedStyle(document.querySelector('#menu')).display",
            "block",
        )
        .await;
        blocking(|| tab.evaluate("document.querySelector('#trigger').ondblclick = e => document.title = String(e.detail)", false)).unwrap();
        pointer(vec![
            event("down", 20, 16, 1, 1),
            event("up", 20, 16, 0, 1),
            event("down", 20, 16, 1, 2),
            event("up", 20, 16, 0, 2),
        ])
        .await;
        observe_page(&tab, "document.title", "2").await;
        hover.abort();

        let (_, canvas) = shell_fixture(
            &live,
            include_str!("../../../../../../tests/browser_fixtures/canvas-draw.html"),
        )
        .await;
        observe_page(
            &tab,
            "String(Boolean(document.querySelector('#canvas')))",
            "true",
        )
        .await;
        pointer(vec![
            event("down", 20, 20, 1, 1),
            event("move", 50, 20, 1, 0),
        ])
        .await;
        observe_page(&tab, "(() => { const ctx = document.querySelector('#canvas').getContext('2d'); const ink = (x, y) => ctx.getImageData(x,y,1,1).data[3] > 0; return String((ink(30,11) || ink(30,12)) && !ink(30,20)); })()", "true").await;
        pointer(vec![event("move", 90, 40, 1, 0), event("up", 90, 40, 0, 1)]).await;
        observe_page(
            &tab,
            "document.querySelector('#canvas').dataset.drawn",
            "yes",
        )
        .await;

        blocking(|| tab.evaluate("addEventListener('mouseup', () => document.title += 'u'); document.title = 'release:'", false)).unwrap();
        let gate = gate_of(&live.ensured.runtime, tab.get_target_id()).await;
        pointer(vec![event("down", 20, 20, 1, 1)]).await;
        let tool = gate.acquire(GateUse::Tool, Instant::now()).unwrap();
        observe_page(&tab, "document.title", "release:u").await;
        drop(tool);
        let (status, resized) = post(
            &live.router,
            "resize",
            serde_json::json!({
                "runtime_id":live.ensured.runtime_id,"tab_id":tab.get_target_id(),
                "viewer_id":viewer,"width":800,"height":600
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resized}");
        let frames = frame_stream(&live.app, tab.get_target_id()).await.unwrap();
        pointer(vec![event("down", 20, 20, 1, 1)]).await;
        drop(frames);
        tokio::time::timeout(
            Duration::from_secs(3),
            observe_page(&tab, "document.title", "release:uu"),
        )
        .await
        .expect("last viewer drop releases well before idle timeout");
        let idle_started = Instant::now();
        pointer(vec![event("down", 20, 20, 1, 1)]).await;
        observe_page(&tab, "document.title", "release:uuu").await;
        assert!(idle_started.elapsed() >= POINTER_IDLE);
        canvas.abort();

        let (_, drag) = shell_fixture(
            &live,
            include_str!("../../../../../../tests/browser_fixtures/drag-drop.html"),
        )
        .await;
        observe_page(
            &tab,
            "String(Boolean(document.querySelector('#target')))",
            "true",
        )
        .await;
        blocking(|| tab.evaluate(concat!(
            "document.querySelector('#source').addEventListener('dragstart', e => e.currentTarget.dataset.started = 'yes');",
            "document.querySelector('#target').addEventListener('dragover', e => e.currentTarget.dataset.over = 'yes');",
        ), false)).unwrap();
        let started = Instant::now();
        pointer(vec![
            event("move", 20, 15, 0, 0),
            event("down", 20, 15, 1, 1),
            event("move", 35, 15, 1, 0),
            event("move", 45, 29, 1, 0),
            event("move", 55, 34, 1, 0),
            event("up", 55, 34, 0, 1),
        ])
        .await;
        eprintln!("six-event native drag batch: {:?}", started.elapsed());
        observe_page(
            &tab,
            "document.querySelector('#source').dataset.started",
            "yes",
        )
        .await;
        observe_page(
            &tab,
            "document.querySelector('#target').dataset.over",
            "yes",
        )
        .await;
        observe_page(
            &tab,
            "document.querySelector('#target').dataset.dropped",
            "dragged",
        )
        .await;
        drag.abort();
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn shell_v2_close_with_unload_keeps_the_tab_until_the_viewer_decides() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let (tab, server) = shell_fixture(
            &live,
            include_str!("../../../../../../tests/browser_fixtures/shell-beforeunload.html"),
        )
        .await;
        let tab_id = tab.get_target_id();
        let runtime_id = &live.ensured.runtime_id;
        let (status, body) = post(
            &live.router,
            "tab",
            serde_json::json!({"op":"new","initiator":"user"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let second = body["new_tab_id"].as_str().unwrap();
        let mut stream = frame_stream(&live.app, tab_id).await.unwrap();
        next_decoded_frame(&mut stream, Duration::from_secs(10), |_, _| true)
            .await
            .unwrap();
        shell_input(
            &live,
            &tab,
            serde_json::json!({"kind":"click","x":50,"y":25}),
        )
        .await;
        observe_page(
            &tab,
            "String(navigator.userActivation.hasBeenActive)",
            "true",
        )
        .await;
        let ownership = live.ensured.runtime.lock().await.ownership.clone();
        let (status, body) = post(
            &live.router,
            "tab",
            serde_json::json!({"op":"close","tab_id":tab_id,"run_unload_handlers":true}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let dialog = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(dialog) = refact_browser::shell::dialogs::pending(&ownership, tab_id) {
                    break dialog;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("Page.close raised beforeunload in the attached viewer");
        assert_eq!(
            dialog.kind,
            refact_browser::shell::events::DialogKind::Beforeunload
        );
        let (status, body) = post(
            &live.router,
            "tab",
            serde_json::json!({"op":"close","tab_id":second}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let (status, body) = post(
            &live.router,
            "dialog/respond",
            serde_json::json!({
                "runtime_id":runtime_id,"tab_id":tab_id,"dialog_id":dialog.dialog_id,"accept":false
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(live.ensured.runtime.lock().await.find_tab(tab_id).is_some());
        assert!(tab_state::recent_closed(&ownership).is_empty());
        drop(stream);
        server.abort();
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn shell_v2_stop_cancels_a_pending_resource_and_hard_reload_bypasses_cache() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        use std::sync::atomic::AtomicUsize;
        let live = LiveProject::start().await;
        let tab = live.ensured.runtime.lock().await.get_active_tab().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let resource_hits = Arc::new(AtomicUsize::new(0));
        let (pending_tx, mut pending_rx) = tokio::sync::mpsc::channel(1);
        let server = tokio::spawn(axum::Server::from_tcp(listener).unwrap().serve(
            Router::new().route("/", axum::routing::get(|| async {
                axum::response::Html("<!doctype html><title>Cache test</title><script src='/resource'></script>")
            })).route("/resource", axum::routing::get({
                let resource_hits = resource_hits.clone();
                move || {
                    let resource_hits = resource_hits.clone();
                    async move {
                        let hits = resource_hits.fetch_add(1, Ordering::Relaxed) + 1;
                        ([("Cache-Control", "public, max-age=3600")], format!("document.title = 'asset-{hits}';"))
                    }
                }
            })).route("/slow", axum::routing::get(|| async {
                axum::response::Html("<!doctype html><title>Waiting for slow script</title><script src='/pending'></script>")
            })).route("/pending", axum::routing::get(move || {
                let pending_tx = pending_tx.clone();
                async move {
                    let _ = pending_tx.send(()).await;
                    std::future::pending::<&'static str>().await
                }
            })).into_make_service(),
        ));
        let (status, value) = post(&live.router, "navigate", serde_json::json!({"url":url})).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        observe_page(&tab, "document.title", "asset-1").await;
        let (status, value) = post(
            &live.router,
            "navigate",
            serde_json::json!({"op":"reload", "ignore_cache":true}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{value}");
        observe_page(&tab, "document.title", "asset-2").await;
        let (status, value) = post(
            &live.router,
            "navigate",
            serde_json::json!({"url":format!("{url}slow")}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), pending_rx.recv())
                .await
                .unwrap(),
            Some(())
        );
        assert_eq!(eval_string(&tab, "document.readyState"), "loading");
        let (status, value) =
            post(&live.router, "navigate", serde_json::json!({"op":"stop"})).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        observe_page(&tab, "document.readyState", "complete").await;
        server.abort();
        live.stop().await;
    }

    async fn request_head(mut stream: tokio::net::TcpStream) -> (tokio::net::TcpStream, String) {
        use tokio::io::AsyncReadExt;
        let mut head = Vec::new();
        let mut buffer = [0u8; 4096];
        while !head.windows(4).any(|end| end == b"\r\n\r\n") {
            match stream.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(read) => head.extend_from_slice(&buffer[..read]),
            }
        }
        (stream, String::from_utf8_lossy(&head).into_owned())
    }

    #[tokio::test]
    async fn held_request_server_waits_for_the_hold_request_not_a_speculative_connection() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpStream;
        let (hold_url, mut arrived, release, server) = held_request_server().await;
        let address = hold_url
            .strip_prefix("http://")
            .and_then(|url| url.strip_suffix("/hold"))
            .unwrap()
            .to_owned();
        for _ in 0..2 {
            drop(TcpStream::connect(&address).await.unwrap());
        }
        let idle = TcpStream::connect(&address).await.unwrap();
        let mut favicon = TcpStream::connect(&address).await.unwrap();
        favicon
            .write_all(b"GET /favicon.ico HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            arrived.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty),
            "connections Chrome opens speculatively are not the held request"
        );
        let mut request = TcpStream::connect(&address).await.unwrap();
        request
            .write_all(b"GET /hold HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), &mut arrived)
            .await
            .expect("the hold request arrives while a speculative connection stays idle")
            .unwrap();
        release.send(()).unwrap();
        let mut response = String::new();
        tokio::time::timeout(
            Duration::from_secs(5),
            request.read_to_string(&mut response),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            response,
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
        );
        server.await.unwrap();
        drop((idle, favicon));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn render_demand_wakes_only_the_watched_or_operated_window_with_real_chrome() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let scheduler = tokio::spawn(
            crate::integrations::browser_runtime::browser_visibility_background_task(
                live.app.clone(),
            ),
        );
        const PAGE: &str = r#"<!doctype html><body style="margin:0;background:rgb(0,0,0)"><button id="hit" onclick="clicks++">Count</button><script>
            window.paint = 0;
            window.timer = 0;
            window.clicks = 0;
            requestAnimationFrame(function loop() {
                paint++;
                document.body.style.background = window.marker ?? `rgb(${paint * 13 % 128}, ${paint * 29 % 128}, 0)`;
                requestAnimationFrame(loop);
            });
            setInterval(() => timer++, 25);
        </script>"#;
        let (first, first_server, _) = busy_page(&live, PAGE).await;
        let (second, second_server, _) = busy_page(&live, PAGE).await;
        let subscribe = |tab: Arc<headless_chrome::Tab>| {
            let app = live.app.clone();
            async move { frame_stream(&app, tab.get_target_id()).await.unwrap() }
        };
        let probe = |tab: &headless_chrome::Tab| -> (String, u64, u64, u64) {
            let sample = blocking(|| {
                eval_string(
                    tab,
                    "JSON.stringify([document.visibilityState,paint,timer,clicks])",
                )
            });
            serde_json::from_str(&sample).unwrap()
        };
        let hidden = |tab: Arc<headless_chrome::Tab>, budget| {
            let app = live.app.clone();
            async move {
                tokio::time::timeout(budget, async {
                    loop {
                        ready_status(&app).await;
                        if probe(&tab).0 == "hidden" {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                })
                .await
                .expect("unwatched page is minimized despite status polling");
            }
        };
        async fn fresh_frame(
            body: &mut Connection,
            matches: impl Fn(&[u8]) -> bool,
        ) -> hyper::body::Bytes {
            tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    let (record, bytes) = stream_record(body).await;
                    assert_eq!(record["mime"], "image/jpeg");
                    assert!(bytes.starts_with(&[0xff, 0xd8]));
                    if matches(&bytes) {
                        return bytes;
                    }
                }
            })
            .await
            .expect("stream produces the expected JPEG")
        }

        fn marker_pixel(jpeg: &[u8], [r, g, b]: [u8; 3]) -> bool {
            let image = image::load_from_memory(jpeg).unwrap().to_rgb8();
            let pixel = image.get_pixel(image.width() / 2, image.height() / 2);
            [r, g, b]
                .into_iter()
                .zip(pixel.0)
                .all(|(expected, actual)| expected.abs_diff(actual) <= 12)
        }

        let dock_grace_budget = Duration::from_secs(12);
        let mut first_frames = subscribe(first.clone()).await;
        fresh_frame(&mut first_frames, |_| true).await;
        hidden(second.clone(), dock_grace_budget).await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        let settled = probe(&second);
        // Select B in the runtime inventory without bringing its Chrome window to the front.
        live.ensured
            .runtime
            .lock()
            .await
            .set_active_tab_target_id(second.get_target_id().clone());
        for _ in 0..5 {
            let report = ready_status(&live.app).await;
            assert_eq!(report["active_tab"], second.get_target_id().as_str());
            assert_eq!(
                probe(&second).0,
                "hidden",
                "status must not restore the selected B"
            );
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        let passive = tool_batch(
            &live.ensured.runtime,
            second.get_target_id(),
            serde_json::json!([
                {"action":"switch_tab","tab":{"type":"id","id":second.get_target_id()}},
                {"action":"list_tabs"},
                {"action":"tab_log"},
                {"action":"network_requests"}
            ]),
        )
        .await
        .await
        .unwrap();
        assert!(passive.ok, "{:?}", passive.steps);
        let still = probe(&second);
        assert_eq!(still.0, "hidden");
        assert_eq!(still.1, settled.1, "rAF does not advance while minimized");
        assert!(still.2 > settled.2, "timers still advance while minimized");
        assert_eq!(probe(&first).0, "visible");

        let mut second_frames = subscribe(second.clone()).await;
        let second_image = fresh_frame(&mut second_frames, |_| true).await;
        fresh_frame(&mut second_frames, |bytes| bytes != second_image.as_ref()).await;
        assert_eq!(probe(&second).0, "visible");
        drop(second_frames);
        hidden(second.clone(), dock_grace_budget).await;

        // Stop Chrome's cast of a static page without releasing the producer's ownership; an
        // invalidated spatial revision can get a live frame only if its watchdog restarts the cast.
        blocking(|| eval_string(&first, "window.marker = 'rgb(240,0,0)'"));
        fresh_frame(&mut first_frames, |bytes| marker_pixel(bytes, [240, 0, 0])).await;
        let first_gate = gate_of(&live.ensured.runtime, first.get_target_id()).await;
        blocking(|| first.stop_screencast()).unwrap();
        first_gate.invalidate_spatial();
        let restarted = first_gate
            .spatial_changes()
            .last()
            .map(|(revision, _)| *revision)
            .unwrap();
        let mut older = Vec::new();
        let restart = tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let (record, _) = stream_record(&mut first_frames).await;
                let Ok(revision) = record["spatial_revision"].as_str().unwrap().parse::<u64>()
                else {
                    continue;
                };
                if revision >= restarted {
                    break;
                }
                older.push(revision);
            }
        })
        .await;
        assert!(
            restart.is_ok(),
            "a restarted static cast delivered no frame at or after revision {restarted}; \
             older frames {older:?}; spatial changes {:?}",
            first_gate.spatial_changes()
        );
        blocking(|| eval_string(&first, "window.marker = 'rgb(0,0,240)'"));
        fresh_frame(&mut first_frames, |bytes| marker_pixel(bytes, [0, 0, 240])).await;
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert_eq!(
            probe(&first).0,
            "visible",
            "viewer survives the cast restart"
        );
        assert_eq!(probe(&second).0, "hidden");

        let action = tool_batch(
            &live.ensured.runtime,
            second.get_target_id(),
            serde_json::json!([
                {"action":"wait_for_function", "expression": r#"() => {
                    window.firstAgentPaint ??= new Promise(resolve => requestAnimationFrame(() => {
                        window.atRenderBarrier = true;
                        resolve();
                    }));
                    return window.firstAgentPaint.then(() => window.releaseBarrier === true);
                }"#, "timeout_ms": 25_000},
                {"action":"click", "locator":{"by":"css","value":"#hit"}}
            ]),
        )
        .await;
        observe_page(&second, "String(window.atRenderBarrier)", "true").await;
        assert_eq!(probe(&second).0, "visible");
        // Keep B behind the barrier past the dock viewer/operation graces. Only then arm a
        // color that cannot occur in a queued JPEG from A.
        tokio::time::sleep(Duration::from_secs(7)).await;
        assert!(
            !action.is_finished(),
            "B must still be at the fixture barrier"
        );
        assert_eq!(
            probe(&second).0,
            "visible",
            "live agent lease did not expire"
        );
        assert_eq!(probe(&second).3, 0);
        blocking(|| eval_string(&first, "window.marker = 'rgb(0,240,0)'"));
        fresh_frame(&mut first_frames, |bytes| marker_pixel(bytes, [0, 240, 0])).await;
        assert!(
            !action.is_finished(),
            "A delivered a live JPEG before B was released"
        );
        blocking(|| eval_string(&second, "String(window.releaseBarrier = true)"));
        let report = tokio::time::timeout(Duration::from_secs(10), action)
            .await
            .expect("action returns after the fixture releases B")
            .unwrap();
        assert!(report.ok, "{:?}", report.steps);
        assert_eq!(probe(&second).3, 1);
        assert_eq!(probe(&first).0, "visible");
        assert_eq!(
            probe(&second).0,
            "visible",
            "operation grace begins at release"
        );
        hidden(second.clone(), dock_grace_budget).await;
        assert_eq!(
            probe(&first).0,
            "visible",
            "A is still watched after B's operation grace"
        );
        drop(first_frames);
        hidden(first.clone(), dock_grace_budget).await;
        first_server.abort();
        second_server.abort();
        live.app.gcx.shutdown_flag.store(true, Ordering::Relaxed);
        scheduler.await.unwrap();
        live.stop().await;
    }

    pub(super) async fn wait_for_page_string(
        tab: &headless_chrome::Tab,
        expression: &str,
        expected: &str,
    ) {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let value = blocking(|| tab.evaluate(expression, false).ok()?.value);
                if value.as_ref().and_then(serde_json::Value::as_str) == Some(expected) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the page observed the expected semantic effect");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn frame_stream_delivers_on_a_busy_page_with_real_chrome() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let (tab, server, busy) = busy_page(
            &live,
            r#"<!doctype html><title>Busy compositor</title>
                <style>
                    body { background: #254; }
                    button { position:absolute; top:0; left:0; width:80px; height:80px; }
                    div { width: 80px; height: 80px; background: white; will-change: transform;
                          margin-top:100px; animation: slide .4s linear infinite alternate; }
                    @keyframes slide { to { transform: translateX(200px); } }
                </style><div></div>
                <button onclick="document.body.dataset.clicks=+(document.body.dataset.clicks||0)+1">Target</button>
                <script>
                    const worker = new Worker(URL.createObjectURL(new Blob([
                        'onmessage = (e) => fetch(e.data)'
                    ], {type: 'text/javascript'})));
                    window.startBusyAnimation = (duration) => {
                        let count = 0;
                        requestAnimationFrame(function tick() {
                            const until = performance.now() + duration;
                            if (!count) worker.postMessage(location.origin + '/busy');
                            while (performance.now() < until) {}
                            if (++count < 8) requestAnimationFrame(tick);
                        });
                    };
                </script>"#,
        )
        .await;
        let task_ms = std::env::var("REFACT_BROWSER_BUSY_TASK_MS")
            .map_or(1500, |value| value.parse::<u64>().unwrap());
        let task_scheduled = Instant::now();
        blocking(|| {
            tab.evaluate(&format!("startBusyAnimation({task_ms}); 0"), false)
                .unwrap();
        });
        tokio::time::timeout(Duration::from_secs(3), busy.notified())
            .await
            .expect("worker signalled from inside the renderer task");
        let dispatch = tab.record_command_dispatches();
        let subscribe = || async { frame_stream(&live.app, tab.get_target_id()).await.unwrap() };
        let click = |revision: serde_json::Value| {
            post(
                &live.router,
                "input",
                serde_json::json!({
                    "runtime_id": live.ensured.runtime_id, "tab_id": tab.get_target_id(),
                    "kind": "click", "x": 24, "y": 24,
                    "spatial_revision": revision,
                }),
            )
        };
        let mut body = subscribe().await;
        for index in 0..2 {
            let (frame, jpeg) = stream_record(&mut body).await;
            assert_eq!(
                frame["tab_id"],
                tab.get_target_id().as_str(),
                "after {:?}: {frame}",
                task_scheduled.elapsed()
            );
            assert!(jpeg.starts_with(&[0xff, 0xd8]));
            if index == 0 {
                assert!(task_scheduled.elapsed() < Duration::from_millis(task_ms));
                assert_eq!(frame["spatial_input"], false);
                assert_eq!(frame["spatial_revision"], "");
                let before = dispatch
                    .snapshot()
                    .before_publication
                    .expect("first frame sealed the dispatch receipt");
                assert_eq!(
                    before.start_screencast, 1,
                    "the transport recorder must observe the cast start: {before:?}"
                );
                assert_eq!(
                    (before.runtime, before.frame_tree, before.layout_metrics),
                    (0, 0, 0),
                    "renderer probes preceded the first published frame: {before:?}"
                );
                let (status, rejection) = click(frame["spatial_revision"].clone()).await;
                assert_eq!(status, StatusCode::CONFLICT, "{rejection}");
                assert_eq!(
                    rejection["detail"],
                    "stale browser frame; the input was not sent"
                );
                assert_eq!(rejection["code"], "stale_frame");
                assert_eq!(
                    dispatch.snapshot().total.input,
                    0,
                    "a rejected click must not reach CDP"
                );
            }
        }
        drop(body);
        let mut reconnected = subscribe().await;
        let (frame, jpeg) = stream_record(&mut reconnected).await;
        assert!(jpeg.starts_with(&[0xff, 0xd8]));
        let gate = gate_of(&live.ensured.runtime, tab.get_target_id()).await;
        let authorized = tokio::time::timeout(Duration::from_secs(20), async {
            let mut frame = frame;
            loop {
                if frame["spatial_input"] == true
                    && frame["spatial_revision"]
                        .as_str()
                        .and_then(|rev| rev.parse().ok())
                        .is_some_and(|revision| gate.spatial_revision() == Some(revision))
                {
                    break frame;
                }
                (frame, _) = stream_record(&mut reconnected).await;
            }
        })
        .await
        .expect("reconnect must eventually deliver a current authorizing frame");
        let (status, accepted) = click(authorized["spatial_revision"].clone()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
        assert!(dispatch.snapshot().total.input > 0);
        observe_page(&tab, "document.body.dataset.clicks", "1").await;
        drop(reconnected);
        server.abort();
        live.stop().await;
    }

    fn interactive_at(frame: &serde_json::Value, (width, height, dpr): (f64, f64, f64)) -> bool {
        frame["spatial_input"] == true
            && frame["viewport"]["width"] == width
            && frame["viewport"]["height"] == height
            && frame["viewport"]["device_scale_factor"] == dpr
    }

    fn css_rgb(frame: &serde_json::Value, image: &image::RgbImage, (x, y): (f64, f64)) -> [u8; 3] {
        let scale_x = f64::from(image.width()) / frame["viewport"]["width"].as_f64().unwrap();
        let scale_y = f64::from(image.height()) / frame["viewport"]["height"].as_f64().unwrap();
        image
            .get_pixel((x * scale_x) as u32, (y * scale_y) as u32)
            .0
    }

    fn rgb_near(actual: [u8; 3], expected: [u8; 3]) -> bool {
        actual
            .iter()
            .zip(expected)
            .all(|(actual, expected)| actual.abs_diff(expected) <= 48)
    }

    async fn next_decoded_frame(
        body: &mut Connection,
        within: Duration,
        mut accept: impl FnMut(&serde_json::Value, &image::RgbImage) -> bool,
    ) -> Option<(serde_json::Value, image::RgbImage)> {
        let deadline = tokio::time::Instant::now() + within;
        loop {
            let (frame, jpeg) = tokio::time::timeout_at(deadline, stream_record(body))
                .await
                .ok()?;
            let image = image::load_from_memory(&jpeg).unwrap().to_rgb8();
            assert_eq!(
                (u64::from(image.width()), u64::from(image.height())),
                (
                    frame["width"].as_u64().unwrap(),
                    frame["height"].as_u64().unwrap()
                ),
                "{frame}"
            );
            if accept(&frame, &image) {
                return Some((frame, image));
            }
        }
    }

    pub(super) async fn serve_fixture(page: &'static str) -> (String, tokio::task::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::Server::from_tcp(listener)
                .unwrap()
                .serve(
                    Router::new()
                        .route(
                            "/",
                            axum::routing::get(move || async move { axum::response::Html(page) }),
                        )
                        .into_make_service(),
                )
                .await
                .unwrap();
        });
        (url, server)
    }

    async fn fractional_pane_stream(
        live: &LiveProject,
        (width, height, dpr): (u32, u32, f64),
        page: &'static str,
    ) -> (
        Arc<headless_chrome::Tab>,
        Connection,
        tokio::task::JoinHandle<()>,
    ) {
        let tab = {
            let mut rt = live.ensured.runtime.lock().await;
            blocking(|| {
                crate::integrations::browser_runtime::project_browser::open_project_tab(
                    &mut rt, None,
                )
            })
            .unwrap()
        };
        let (url, server) = serve_fixture(page).await;
        let ids = serde_json::json!({
            "runtime_id": live.ensured.runtime_id, "tab_id": tab.get_target_id(),
        });
        let (status, resized) = post(
            &live.router,
            "resize",
            serde_json::json!({
                "runtime_id": ids["runtime_id"], "tab_id": ids["tab_id"], "width": width,
                "height": height, "device_scale_factor": dpr,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resized}");
        assert_eq!(resized["applied"], true, "{resized}");
        let (status, nav) = post(
            &live.router,
            "navigate",
            serde_json::json!({"url": url, "tab_id": ids["tab_id"]}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{nav}");
        let stream = frame_stream(&live.app, tab.get_target_id()).await.unwrap();
        (tab, stream, server)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn fractional_dpr_moving_page_stays_clickable_through_read_only_eval() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let (tab, mut body, server) = fractional_pane_stream(
            &live,
            (649, 499, 1.8),
            concat!(
                "<!doctype html><title>moving</title><style>body{margin:0;height:8000px;",
                "background:repeating-linear-gradient(#fff 0 40px,#bbb 40px 80px)}",
                "#spin{position:fixed;left:300px;top:40px;width:80px;height:80px;background:#e33}",
                "</style><div id=spin></div><script>window.clicks=0;",
                "addEventListener('click',()=>clicks++);let a=0;function tick(){a+=3;",
                "spin.style.transform='rotate('+a+'deg)';requestAnimationFrame(tick)}",
                "requestAnimationFrame(tick);setInterval(()=>scrollBy(0,4),100)</script>"
            ),
        )
        .await;
        let tab_id = tab.get_target_id().to_string();
        let gate = gate_of(&live.ensured.runtime, &tab_id).await;
        let pane = (649.0, 499.0, 1.8);
        let started = Instant::now();
        let mut clicks = 0;
        while clicks < 8 || started.elapsed() < Duration::from_secs(7) {
            let (frame, _) = next_decoded_frame(&mut body, Duration::from_secs(5), |frame, _| {
                interactive_at(frame, pane)
            })
            .await
            .unwrap_or_else(|| {
                panic!(
                    "no interactive frame of the moving page after {clicks} clicks: {:?}",
                    gate.spatial_changes()
                )
            });
            let token = frame["spatial_revision"].as_str().unwrap().to_string();
            let read =
                blocking(|| eval_string(&tab, "document.title + ':' + Math.round(scrollY / 4)"));
            assert!(read.starts_with("moving:"), "{read}");
            if clicks % 3 == 2 {
                tokio::time::sleep(Duration::from_millis(600)).await;
            }
            let (status, ack) = post(
                &live.router,
                "input",
                serde_json::json!({
                    "runtime_id": live.ensured.runtime_id, "tab_id": tab_id, "kind": "click",
                    "spatial_revision": token, "x": 520.0, "y": 420.0,
                }),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::ACCEPTED,
                "click {clicks} on a moving DPR 1.8 page: {ack}; spatial changes: {:?}",
                gate.spatial_changes()
            );
            clicks += 1;
            observe_page(&tab, "String(window.clicks)", &clicks.to_string()).await;
        }
        let scrolled: f64 = blocking(|| eval_string(&tab, "String(scrollY)"))
            .parse()
            .unwrap();
        assert!(scrolled > 100.0, "the page kept scrolling: {scrolled}");
        drop(body);
        server.abort();
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn tall_fractional_pane_frames_keep_their_geometry() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        const CELLS: [[u8; 3]; 8] = [
            [220, 30, 30],
            [30, 160, 30],
            [30, 60, 220],
            [220, 200, 30],
            [200, 30, 200],
            [30, 190, 200],
            [235, 235, 235],
            [230, 120, 20],
        ];
        let live = LiveProject::start().await;
        let (tab, mut body, server) = fractional_pane_stream(
            &live,
            (320, 1900, 1.8),
            concat!(
                "<!doctype html><title>bands</title><style>body{margin:0}",
                "div{position:absolute;width:160px;height:475px}</style><script>",
                "window.hits=[];addEventListener('click',e=>hits.push(e.clientX+','+e.clientY))",
                "</script><div style='left:0;top:0;background:rgb(220,30,30)'></div>",
                "<div style='left:160px;top:0;background:rgb(30,160,30)'></div>",
                "<div style='left:0;top:475px;background:rgb(30,60,220)'></div>",
                "<div style='left:160px;top:475px;background:rgb(220,200,30)'></div>",
                "<div style='left:0;top:950px;background:rgb(200,30,200)'></div>",
                "<div style='left:160px;top:950px;background:rgb(30,190,200)'></div>",
                "<div style='left:0;top:1425px;background:rgb(235,235,235)'></div>",
                "<div style='left:160px;top:1425px;background:rgb(230,120,20)'></div>"
            ),
        )
        .await;
        let tab_id = tab.get_target_id().to_string();
        let gate = gate_of(&live.ensured.runtime, &tab_id).await;
        let pane = (320.0, 1900.0, 1.8);
        let cells = |frame: &serde_json::Value, image: &image::RgbImage| {
            (0..CELLS.len())
                .map(|cell| {
                    let center = (
                        80.0 + 160.0 * (cell % 2) as f64,
                        237.5 + 475.0 * (cell / 2) as f64,
                    );
                    css_rgb(frame, image, center)
                })
                .collect::<Vec<_>>()
        };
        let sane = |frame: &serde_json::Value, image: &image::RgbImage| {
            let aspect = f64::from(image.width()) / f64::from(image.height());
            (aspect - 320.0 / 1900.0).abs() < 0.004
                && cells(frame, image)
                    .into_iter()
                    .zip(CELLS)
                    .all(|(actual, expected)| rgb_near(actual, expected))
        };
        let (soft, image) = next_decoded_frame(&mut body, Duration::from_secs(10), |frame, _| {
            interactive_at(frame, pane) && frame["title"] == "bands"
        })
        .await
        .expect("an interactive frame of the tall DPR 1.8 pane");
        assert!(sane(&soft, &image), "{soft}: {:?}", cells(&soft, &image));
        let (sharp, image) =
            next_decoded_frame(&mut body, Duration::from_secs(6), |frame, image| {
                interactive_at(frame, pane) && image.height() > 1900
            })
            .await
            .unwrap_or_else(|| panic!("no sharp tall frame: {:?}", gate.spatial_changes()));
        assert!(sane(&sharp, &image), "{sharp}: {:?}", cells(&sharp, &image));
        let (status, ack) = post(
            &live.router,
            "input",
            serde_json::json!({
                "runtime_id": live.ensured.runtime_id, "tab_id": tab_id, "kind": "click",
                "spatial_revision": sharp["spatial_revision"], "x": 250.0, "y": 1700.0,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{ack}");
        observe_page(&tab, "hits.join(';')", "250,1700").await;
        let settled = Instant::now();
        while settled.elapsed() < Duration::from_secs(3) {
            let Some((frame, image)) =
                next_decoded_frame(&mut body, Duration::from_millis(500), |_, _| true).await
            else {
                continue;
            };
            assert_eq!(
                (
                    frame["viewport"]["width"].as_f64(),
                    frame["viewport"]["height"].as_f64()
                ),
                (Some(320.0), Some(1900.0)),
                "every frame, display-only or not, shows the pane geometry: {frame}"
            );
            assert!(sane(&frame, &image), "{frame}: {:?}", cells(&frame, &image));
        }
        drop(body);
        server.abort();
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn a_wide_custom_scrollbar_keeps_a_fractional_pane_clickable() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let (tab, mut body, server) = fractional_pane_stream(
            &live,
            (649, 499, 1.8),
            concat!(
                "<!doctype html><title>scrollbar</title><style>",
                "html::-webkit-scrollbar{width:129px;background:rgb(30,60,220)}",
                "body{margin:0;height:3000px;background:rgb(230,230,230)}</style><script>",
                "window.hits=[];addEventListener('click',e=>hits.push(e.clientX+','+e.clientY))",
                "</script>"
            ),
        )
        .await;
        let tab_id = tab.get_target_id().to_string();
        let gate = gate_of(&live.ensured.runtime, &tab_id).await;
        let (frame, image) =
            next_decoded_frame(&mut body, Duration::from_secs(10), |frame, image| {
                interactive_at(frame, (649.0, 499.0, 1.8))
                    && image.width() > 649
                    && frame["title"] == "scrollbar"
            })
            .await
            .unwrap_or_else(|| {
                panic!(
                    "a pane with a 129px scrollbar never became clickable: {:?}",
                    gate.spatial_changes()
                )
            });
        assert_eq!(
            blocking(|| eval_string(
                &tab,
                "String(innerWidth - document.documentElement.clientWidth)"
            )),
            "129"
        );
        assert!(rgb_near(
            css_rgb(&frame, &image, (600.0, 250.0)),
            [30, 60, 220]
        ));
        let (status, ack) = post(
            &live.router,
            "input",
            serde_json::json!({
                "runtime_id": live.ensured.runtime_id, "tab_id": tab_id, "kind": "click",
                "spatial_revision": frame["spatial_revision"], "x": 200.0, "y": 150.0,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{ack}");
        observe_page(&tab, "hits.join(';')", "200,150").await;
        drop(body);
        server.abort();
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn coordinate_input_waits_for_a_capture_and_stays_refused_while_unresolved() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let page = concat!(
            "<!doctype html><title>legacy</title><input id=field><script>window.hits=[];",
            "addEventListener('click',e=>hits.push(e.clientX+','+e.clientY))</script>"
        );
        let (url, server) = serve_fixture(page).await;
        let tab = open_served_tab(&live.ensured.runtime, url.clone()).await;
        let tab_id = tab.get_target_id().to_string();
        let gate = gate_of(&live.ensured.runtime, &tab_id).await;
        let input = |tab_id: String, body: serde_json::Value| {
            let mut request = serde_json::json!({
                "runtime_id": live.ensured.runtime_id, "tab_id": tab_id,
            });
            request
                .as_object_mut()
                .unwrap()
                .extend(body.as_object().unwrap().clone());
            post(&live.router, "input", request)
        };
        let click = |x: f64| {
            input(
                tab_id.clone(),
                serde_json::json!({"kind": "click", "x": x, "y": 40.0}),
            )
        };
        let tokened = |x: f64| {
            input(
                tab_id.clone(),
                serde_json::json!({"kind": "click", "x": x, "y": 40.0, "spatial_revision": "1"}),
            )
        };
        let hits = || blocking(|| eval_string(&tab, "hits.join(';')"));
        let (status, ack) = click(10.0).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{ack}");
        observe_page(&tab, "hits.join(';')", "10,40").await;

        let answered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let capture = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        assert!(capture.begin_capture(gate.spatial_revision().unwrap()));
        capture.leave_capture_pending(Box::new({
            let answered = answered.clone();
            move || {
                if answered.load(Ordering::Acquire) {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }
        }));
        drop(capture);
        for (status, refused) in [click(20.0).await, tokened(21.0).await] {
            assert_eq!(status, StatusCode::CONFLICT, "{refused}");
            assert_eq!(refused["code"], "capture_pending", "{refused}");
        }
        let (status, typed) = input(
            tab_id.clone(),
            serde_json::json!({"kind": "text", "text": "k"}),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::ACCEPTED,
            "keys are not coordinates: {typed}"
        );
        assert_eq!(
            gate.settle_capture(Instant::now() + Duration::from_secs(11)),
            CaptureState::Unresolved
        );
        for _ in 0..3 {
            for (status, refused) in [click(22.0).await, tokened(23.0).await] {
                assert_eq!(status, StatusCode::CONFLICT, "{refused}");
                assert_eq!(refused["code"], "capture_unresolved", "{refused}");
                assert!(
                    refused["detail"]
                        .as_str()
                        .unwrap()
                        .contains("close and reopen the tab"),
                    "{refused}"
                );
            }
        }
        for _ in 0..2 {
            let mut stream = frame_stream(&live.app, &tab_id).await.unwrap();
            wait_unavailable(&mut stream).await;
        }
        assert_eq!(gate.capture_state(), CaptureState::Unresolved);
        assert_eq!(hits(), "10,40", "nothing refused was dispatched");

        answered.store(true, Ordering::Release);
        let mut body = frame_stream(&live.app, &tab_id).await.unwrap();
        let (record, _) = stream_record(&mut body).await;
        assert_eq!(
            record["tab_id"],
            tab_id.as_str(),
            "a late answer lets the stream recover"
        );
        assert_eq!(gate.capture_state(), CaptureState::Clear);
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let (status, answer) = click(30.0).await;
                if status == StatusCode::ACCEPTED {
                    break;
                }
                assert_eq!(status, StatusCode::CONFLICT, "{answer}");
                assert_eq!(
                    answer["code"], "capture_pending",
                    "a late answer may have restored another view; coordinates without a token \
                     wait until a frame shows the restored view: {answer}"
                );
                assert_eq!(hits(), "10,40", "nothing refused was dispatched");
                let _ = tokio::time::timeout(Duration::from_millis(300), stream_record(&mut body))
                    .await;
            }
        })
        .await
        .expect("a tab without a pane gets its own viewport back without a resize");
        let changes = gate.spatial_changes();
        let answered_at = changes
            .iter()
            .rposition(|(_, reason)| {
                *reason == refact_browser::tab_gate::SpatialChange::CaptureFinished
            })
            .expect("the late answer is recorded");
        assert!(
            changes[answered_at..].iter().any(|(_, reason)| {
                *reason == refact_browser::tab_gate::SpatialChange::WriteFinished
            }),
            "the viewport was written again after the late answer: {changes:?}"
        );
        observe_page(&tab, "hits.join(';')", "10,40;30,40").await;
        let (status, resized) = post(
            &live.router,
            "resize",
            serde_json::json!({
                "runtime_id": live.ensured.runtime_id, "tab_id": tab_id,
                "width": 640, "height": 480, "device_scale_factor": 1,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resized}");
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let (frame, _) = stream_record(&mut body).await;
                if frame["spatial_input"] == true {
                    break;
                }
            }
        })
        .await
        .expect("the applied pane is verified by a fresh frame");
        drop(body);
        let (status, ack) = click(35.0).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{ack}");
        observe_page(&tab, "hits.join(';')", "10,40;30,40;35,40").await;

        let capture = gate.acquire(GateUse::Frame, Instant::now()).unwrap();
        assert!(capture.begin_capture(gate.spatial_revision().unwrap()));
        capture.leave_capture_pending(Box::new(|| Poll::Pending));
        drop(capture);
        assert_eq!(
            gate.settle_capture(Instant::now() + Duration::from_secs(11)),
            CaptureState::Unresolved
        );
        let (status, closed) = post(
            &live.router,
            "tab",
            serde_json::json!({"op": "close", "tab_id": tab_id}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{closed}");
        let reopened = open_served_tab(&live.ensured.runtime, url).await;
        let reopened_id = reopened.get_target_id().to_string();
        let fresh = gate_of(&live.ensured.runtime, &reopened_id).await;
        assert_eq!(fresh.capture_state(), CaptureState::Clear);
        let (status, ack) = input(
            reopened_id,
            serde_json::json!({"kind": "click", "x": 40.0, "y": 40.0}),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::ACCEPTED,
            "a reopened tab takes input: {ack}"
        );
        observe_page(&reopened, "hits.join(';')", "40,40").await;
        drop((tab, reopened));
        server.abort();
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn mutation_reply_does_not_wait_for_unrelated_work_and_pump_adopts_without_status() {
        use refact_browser::shell::events::{Read, ShellEvent};
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let runtime = live.ensured.runtime.clone();
        let (browser, events) = {
            let rt = runtime.lock().await;
            (
                rt.browser.clone(),
                rt.ownership.shell_events().unwrap().clone(),
            )
        };
        let (mut cursor, _) = events.begin(None);
        let (hold_url, arrived_rx, release_tx, server) = held_request_server().await;
        let opening = tokio::spawn(post_owned(
            live.router.clone(),
            "tab",
            serde_json::json!({"op":"new", "url":hold_url}),
        ));
        tokio::time::timeout(Duration::from_secs(10), arrived_rx)
            .await
            .unwrap()
            .unwrap();
        let mut peer = Box::pin(runtime.clone().lock_owned());
        assert!(futures::poll!(peer.as_mut()).is_pending());
        let stray = tokio::task::block_in_place(|| browser.new_tab().unwrap());
        let stray_id = stray.get_target_id();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let notified = events.changed().notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                match events.next(&mut cursor) {
                    Read::Event(event) if matches!(&*event.event, ShellEvent::TabCreated { tab, .. } if &tab.tab_id == stray_id) => break,
                    Read::Event(_) => {},
                    Read::Waiting => notified.await,
                    _ => panic!("current generation changed while setting up the test"),
                }
            }
        }).await.expect("the pump sees unrelated tabs without a runtime lock or /status");
        release_tx.send(()).unwrap();
        let held = tokio::time::timeout(Duration::from_secs(10), peer)
            .await
            .unwrap();
        assert!(!held.adopted_tab_target_ids.contains(stray_id));
        let (status, response) = tokio::time::timeout(Duration::from_secs(3), opening)
            .await
            .expect("mutation response must not wait for the unrelated runtime holder")
            .unwrap();
        assert!(runtime.try_lock().is_err());
        assert_eq!(status, StatusCode::OK, "{response}");
        assert!(response["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|tab| tab["tab_id"] != stray_id.as_str()));
        drop(held);
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if runtime
                    .lock()
                    .await
                    .adopted_tab_target_ids
                    .contains(stray_id)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the pump woke adoption without any /status call");
        server.await.unwrap();

        let (navigate_url, arrived, release, navigate_server) = held_request_server().await;
        let navigation = tokio::spawn(post_owned(
            live.router.clone(),
            "navigate",
            serde_json::json!({"url": navigate_url}),
        ));
        tokio::time::timeout(Duration::from_secs(3), arrived)
            .await
            .unwrap()
            .unwrap();
        let held = runtime.lock().await;
        let second_stray = tokio::task::block_in_place(|| browser.new_tab().unwrap());
        let second_id = second_stray.get_target_id();
        assert!(!held.adopted_tab_target_ids.contains(second_id));
        release.send(()).unwrap();
        let (status, receipt) = tokio::time::timeout(Duration::from_secs(3), navigation)
            .await
            .expect("navigation receipt must not wait for unrelated adoption")
            .unwrap();
        assert_eq!(status, StatusCode::OK, "{receipt}");
        assert_eq!(receipt["url"], navigate_url);
        assert!(receipt["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|tab| tab["tab_id"] != second_id.as_str()));
        drop(held);
        navigate_server.await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if runtime
                    .lock()
                    .await
                    .adopted_tab_target_ids
                    .contains(second_id)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the post-navigation popup adopts without /status");
        drop((second_stray, stray, events, browser, runtime));
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn admitted_unadopted_target_inherits_init_scripts_but_not_another_tabs_clock() {
        use crate::integrations::browser_controller::dispatch_late_target_fanout_for_test;
        use crate::integrations::browser_models::{BrowserStep, ClockTicks};

        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let runtime = live.ensured.runtime.clone();
        let original = runtime.lock().await.get_active_tab().unwrap();
        let setup = tool_batch(
            &runtime,
            original.get_target_id(),
            serde_json::json!([
                {"action":"add_init_script", "content":"globalThis.initSequence = ['old']"},
                {"action":"clock_install", "time":"2020-02-02T00:00:00Z"},
                {"action":"clock_pause_at", "time":"2020-02-02T00:10:00Z"}
            ]),
        )
        .await
        .await
        .unwrap();
        assert!(setup.ok, "{:?}", setup.steps);
        let before = blocking(|| eval_string(&original, "String(Date.now())"));
        let expected = (before.parse::<i64>().unwrap() + 1000).to_string();
        let mut rt = runtime.lock().await;
        let late = blocking(|| rt.open_tab()).unwrap();
        let script = dispatch_late_target_fanout_for_test(
            &mut rt,
            &late,
            &BrowserStep::AddInitScript {
                content: "globalThis.initSequence = [...(globalThis.initSequence || []), 'new']"
                    .into(),
            },
        );
        let init_sequence = blocking(|| {
            late.navigate_to("data:text/html,<title>late</title>")
                .unwrap()
                .wait_until_navigated()
                .unwrap();
            eval_string(&late, "JSON.stringify(globalThis.initSequence)")
        });
        let clock = dispatch_late_target_fanout_for_test(
            &mut rt,
            &late,
            &BrowserStep::ClockRunFor {
                ticks: ClockTicks::Millis(1000),
            },
        );
        drop(rt);
        let original_time = blocking(|| eval_string(&original, "String(Date.now())"));
        let late_clock = blocking(|| eval_string(&late, "typeof globalThis.__refactClock"));
        let late_time = blocking(|| eval_string(&late, "String(Date.now())"));
        drop((late, original, runtime));
        live.stop().await;
        assert!(script.ok && clock.ok, "script={script:?} clock={clock:?}");
        assert_eq!(init_sequence, r#"["old","new"]"#);
        assert_eq!(original_time, expected);
        assert_eq!(late_clock, "undefined");
        assert!(late_time.parse::<i64>().unwrap() > expected.parse::<i64>().unwrap());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn a_credited_frame_subscription_over_the_worker_http_bus_waits_for_http_acks_with_real_chrome(
    ) {
        use hyper::body::HttpBody as _;
        use refact_runtime_api::event_bus::Seq;

        struct Sse {
            body: axum::body::BoxBody,
            buffer: Vec<u8>,
        }

        impl Sse {
            async fn record(&mut self) -> WireRecord {
                loop {
                    if let Some(end) = self.buffer.windows(2).position(|w| w == b"\n\n") {
                        let event: Vec<u8> = self.buffer.drain(..end + 2).collect();
                        let text = String::from_utf8(event).unwrap();
                        if let Some(data) = text.lines().find_map(|line| line.strip_prefix("data:"))
                        {
                            return serde_json::from_str(data.trim_start()).unwrap();
                        }
                        continue;
                    }
                    let chunk = self.body.data().await.expect("open event bus").unwrap();
                    self.buffer.extend_from_slice(&chunk);
                }
            }

            /// The next whole frame record and the sequence it is acknowledged by.
            async fn frame(&mut self) -> (serde_json::Value, Seq) {
                let mut parts = Vec::new();
                let mut began = false;
                loop {
                    match self.record().await {
                        WireRecord::Data(record) if record.topic == Topic::BrowserFrame => {
                            match record.data_type {
                                DataType::Snapshot => return (record.payload, record.seq),
                                DataType::SnapshotBegin => {
                                    parts.clear();
                                    began = true;
                                }
                                DataType::SnapshotChunk if began => parts.extend(
                                    base64::prelude::BASE64_STANDARD
                                        .decode(record.payload["data"].as_str().unwrap())
                                        .unwrap(),
                                ),
                                DataType::SnapshotEnd if began => {
                                    return (serde_json::from_slice(&parts).unwrap(), record.seq)
                                }
                                _ => {
                                    parts.clear();
                                    began = false;
                                }
                            }
                        }
                        WireRecord::Control(ControlEnvelope {
                            record: ControlRecord::TopicError(error),
                            ..
                        }) => panic!("unexpected topic error: {error:?}"),
                        _ => {}
                    }
                }
            }
        }

        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let cache = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let mut gcx = crate::global_context::tests::make_test_gcx().await;
        {
            let gcx = Arc::get_mut(&mut gcx).unwrap();
            gcx.cache_dir = cache.path().to_path_buf();
            gcx.cmdline.http_host = Some("127.0.0.1".into());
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
        crate::event_bus::browser_topics::start(&app);
        let live = LiveProject {
            _cache: cache,
            _project: project,
            app,
            router,
            scope,
            ensured,
        };
        let (url, server) = serve_fixture(concat!(
            "<!doctype html><title>animated</title><style>body{margin:0;height:100vh}</style>",
            "<script>let n=0;function tick(){document.body.style.background=",
            "'hsl('+(n++%360)+',70%,50%)';requestAnimationFrame(tick)}",
            "requestAnimationFrame(tick)</script>"
        ))
        .await;
        let tab = open_served_tab(&live.ensured.runtime, url).await;
        let key = bus_key(&live.app, Topic::BrowserFrame, Some(tab.get_target_id()));
        let bus = |method: &str, path: &str, body: Option<serde_json::Value>| {
            let mut builder = Request::builder()
                .method(method)
                .uri(path)
                .header(header::HOST, "127.0.0.1:8001");
            let body = match body {
                Some(body) => {
                    builder = builder
                        .header(header::ORIGIN, "http://127.0.0.1:8001")
                        .header("sec-fetch-site", "same-origin")
                        .header(header::CONTENT_TYPE, "application/json");
                    Body::from(body.to_string())
                }
                None => Body::empty(),
            };
            let mut request = builder.body(body).unwrap();
            request.extensions_mut().insert(axum::extract::ConnectInfo(
                std::net::SocketAddr::from(([127, 0, 0, 1], 41000)),
            ));
            request
        };
        let response = live
            .router
            .clone()
            .oneshot(bus("GET", "/v1/event-bus", None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut sse = Sse {
            body: response.into_body(),
            buffer: Vec::new(),
        };
        let WireRecord::Control(ControlEnvelope {
            record: ControlRecord::Hello(hello),
            ..
        }) = sse.record().await
        else {
            panic!("hello first");
        };
        let mut interest = serde_json::to_value(&key).unwrap();
        interest["credits"] = 1.into();
        let control = serde_json::json!({
            "connection_id": hello.connection_id, "request_id": 1, "replace": [interest],
        });
        let response = live
            .router
            .clone()
            .oneshot(bus("POST", "/v1/event-bus/control", Some(control)))
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body()).await.unwrap();
        assert_eq!(status, StatusCode::OK, "{body:?}");
        let ack = |seq: Seq| {
            bus(
                "POST",
                "/v1/event-bus/ack",
                Some(serde_json::json!({
                    "connection_id": hello.connection_id, "topic": "browser.frame",
                    "scope": key.scope, "seq": seq.to_string(),
                })),
            )
        };
        let (_, mut seq) = tokio::time::timeout(Duration::from_secs(12), sse.frame())
            .await
            .expect("the first frame");
        for round in 0..3 {
            let delivered = Instant::now();
            assert!(
                tokio::time::timeout(Duration::from_millis(1_200), sse.frame())
                    .await
                    .is_err(),
                "round {round}: the animated page repaints, but an unacked frame holds the credit"
            );
            let response = live.router.clone().oneshot(ack(seq)).await.unwrap();
            assert_eq!(response.status(), StatusCode::NO_CONTENT, "round {round}");
            let response = live.router.clone().oneshot(ack(seq)).await.unwrap();
            assert_eq!(
                response.status(),
                StatusCode::NOT_FOUND,
                "round {round}: a frame is acked once"
            );
            let (_, next) = tokio::time::timeout(Duration::from_secs(1), sse.frame())
                .await
                .unwrap_or_else(|_| panic!("round {round}: the ack releases the next frame"));
            assert!(
                delivered.elapsed() < Duration::from_millis(2_900),
                "round {round}: the frame followed the ack, not the 3 s regrant"
            );
            assert_ne!(next, seq);
            seq = next;
        }
        drop(sse);
        server.abort();
        live.stop().await;
    }
}
