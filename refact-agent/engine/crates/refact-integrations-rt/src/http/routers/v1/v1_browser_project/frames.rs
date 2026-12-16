use super::viewers::{self, TabKey};
use super::*;
use base64::Engine;
use refact_browser::context_state::ViewportState;
use refact_browser::project_frame_stream::{
    Frame, FrameStamp, ProjectFrameStream, StreamControl, StreamFailure, StreamIdentity,
};
use refact_browser::screencast::ScreencastBusy;
use refact_browser::tab_gate::EffectiveEmulation;
use refact_browser::visibility::{ADMISSION_BUDGET, LeaseKind};
use refact_runtime_api::event_bus::browser_payloads::{BrowserFramePayload, BrowserFrameViewport};
use refact_runtime_api::event_bus::{GapReason, TopicKey};
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{LazyLock, Mutex, Weak};
use tokio::sync::{watch, Notify};
use tokio::time::Instant as Clock;

use crate::event_bus_core::hub::{Hub, Partition};

const MAX_FRAME_URL_JSON_BYTES: usize = 24 * 1024;
const MAX_FRAME_TITLE_BYTES: usize = 1024;
const DEFAULT_STREAM_SIDE: u32 = 1600;
const MAX_STREAM_SIDE: u32 = 2560;
const STREAM_JPEG_QUALITY: u32 = 78;
const OWNER_RECHECK_FLOOR: Duration = Duration::from_millis(50);

pub(crate) fn stream_side(pane: Option<PaneMetrics>) -> u32 {
    pane.map_or(DEFAULT_STREAM_SIDE, |pane| {
        (f64::from(pane.width.max(pane.height)) * pane.device_scale_factor.unwrap_or(1.0)).ceil()
            as u32
    })
    .clamp(MIN_FRAME_SIDE, MAX_STREAM_SIDE)
}

fn frame_payload(frame: &Frame, runtime_id: &str, tab_id: &str) -> BrowserFramePayload {
    let url = if frame.url.len() <= MAX_FRAME_URL_JSON_BYTES
        && serde_json::to_vec(&frame.url).is_ok_and(|json| json.len() <= MAX_FRAME_URL_JSON_BYTES)
    {
        frame.url.clone()
    } else {
        String::new()
    };
    let title = if frame.title.len() <= MAX_FRAME_TITLE_BYTES {
        frame.title.clone()
    } else {
        let end = frame
            .title
            .floor_char_boundary(MAX_FRAME_TITLE_BYTES - '…'.len_utf8());
        format!("{}…", &frame.title[..end])
    };
    BrowserFramePayload {
        runtime_id: runtime_id.to_string(),
        tab_id: tab_id.to_string(),
        mime: "image/jpeg".to_string(),
        width: frame.width,
        height: frame.height,
        url,
        title,
        viewport: BrowserFrameViewport {
            width: frame.viewport.width,
            height: frame.viewport.height,
            device_scale_factor: frame.viewport.device_scale_factor,
        },
        spatial_input: frame.spatial_input,
        spatial_revision: if frame.spatial_input {
            frame.stamp.revision.to_string()
        } else {
            String::new()
        },
        mapping_id: None,
        data: base64::prelude::BASE64_STANDARD.encode(&frame.jpeg),
        owner_viewer_id: None,
        owner_epoch: None,
    }
}

/// Stamps the tab's current pane owner and owner epoch on a frame about to be published.
fn stamp_owner(payload: &mut BrowserFramePayload) {
    let (owner, epoch) = viewers::stamp(&TabKey::new(&payload.runtime_id, &payload.tab_id));
    payload.owner_viewer_id = owner;
    payload.owner_epoch = epoch;
}

#[derive(Clone)]
struct ScopeFence {
    folders: Arc<std::sync::Mutex<Vec<PathBuf>>>,
    selected: Vec<PathBuf>,
}

impl ScopeFence {
    fn new(app: &AppState) -> Self {
        let folders = app.gcx.documents_state.workspace_folders.clone();
        let selected = folders
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        Self {
            folders,
            selected,
        }
    }

    fn check(&self) -> Result<(), StreamFailure> {
        if self
            .folders
            .lock()
            .is_ok_and(|folders| *folders == self.selected)
        {
            Ok(())
        } else {
            Err(StreamFailure::ScopeChanged)
        }
    }
    fn while_current<T>(
        &self,
        f: impl FnOnce() -> Result<T, StreamFailure>,
    ) -> Result<T, StreamFailure> {
        let folders = self
            .folders
            .lock()
            .map_err(|_| StreamFailure::ScopeChanged)?;
        if *folders != self.selected {
            return Err(StreamFailure::ScopeChanged);
        }
        f()
    }
}

struct StreamGuard {
    identity: StreamIdentity,
    scope: Option<ScopeFence>,
    shutdown: Arc<std::sync::atomic::AtomicBool>,
    control: Arc<StreamControl>,
}

impl StreamGuard {
    fn check(&self) -> Result<(), StreamFailure> {
        if self.shutdown.load(Ordering::Relaxed) || self.control.is_stopped() {
            return Err(StreamFailure::Stopped);
        }
        if let Some(scope) = &self.scope {
            scope.check()?;
        }
        self.identity.check()
    }
}

#[derive(Default, PartialEq)]
enum FrameState {
    #[default]
    Streaming,
    Withdrawn,
    Unavailable,
}

#[derive(Default)]
struct FrameSlot {
    latest: Option<(Arc<StreamGuard>, FrameStamp, BrowserFramePayload)>,
    stopped: bool,
    state: FrameState,
}

impl FrameSlot {
    fn withdraw(&mut self, hub: &Hub, key: &TopicKey) {
        self.latest = None;
        self.state = FrameState::Withdrawn;
        hub.checkpoint_unavailable(Partition::Project, key.clone());
    }
}

#[derive(Clone, Default)]
pub(crate) struct FrameKeyState {
    slot: Arc<Mutex<FrameSlot>>,
    retry: Arc<Notify>,
    owner: Arc<Notify>,
}

/// The owner wake-up of each tab's frame producer, by tab id.
static OWNER_WAKERS: LazyLock<Mutex<HashMap<String, Weak<Notify>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Wakes the frame producer of the tab, which republishes its newest frame with the current
/// pane owner and applies the owner's pane.
pub(super) fn refresh_owner(key: &TabKey) {
    let waker = OWNER_WAKERS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(key.tab_id())
        .and_then(Weak::upgrade);
    if let Some(waker) = waker {
        waker.notify_one();
    }
}

/// Keeps a tab's viewers live and its owner wake-up registered while its producer runs.
struct Interest {
    tab_id: String,
    owner: Arc<Notify>,
}

impl Interest {
    fn new(tab_id: &str, owner: &Arc<Notify>) -> Self {
        OWNER_WAKERS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(tab_id.into(), Arc::downgrade(owner));
        viewers::set_interest(tab_id, true);
        Self {
            tab_id: tab_id.into(),
            owner: owner.clone(),
        }
    }
}

impl Drop for Interest {
    fn drop(&mut self) {
        {
            let mut wakers = OWNER_WAKERS
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if wakers
                .get(&self.tab_id)
                .is_some_and(|waker| waker.ptr_eq(&Arc::downgrade(&self.owner)))
            {
                wakers.remove(&self.tab_id);
            }
        }
        viewers::set_interest(&self.tab_id, false);
    }
}

impl FrameKeyState {
    pub(crate) fn stop(&self) {
        let mut slot = self.slot.lock().unwrap_or_else(|error| error.into_inner());
        slot.stopped = true;
        slot.latest = None;
    }

    async fn wait_for_retry(
        &self,
        hub: &Hub,
        key: &TopicKey,
        changes: &mut watch::Receiver<u64>,
        failure: StreamFailure,
    ) -> bool {
        changes.borrow_and_update();
        let withdrawn = mark_unavailable(&self.slot, hub, key);
        if withdrawn && failure == StreamFailure::Unavailable {
            return true;
        }
        tokio::select! {
            changed = changes.changed() => changed.is_ok(),
            _ = self.retry.notified() => true,
        }
    }

    /// Serves a subscriber waiting for a fresh cut of this key from the newest published frame,
    /// or asks an unavailable producer to try the tab again.
    pub(crate) fn checkpoint(&self, hub: &Hub, key: &TopicKey) {
        let mut slot = self.slot.lock().unwrap_or_else(|error| error.into_inner());
        if slot.stopped || !hub.needs_checkpoint(&Partition::Project, key) {
            return;
        }
        if let Some((guard, stamp, latest)) = &mut slot.latest {
            if replace_frame(hub, key, guard, *stamp, latest, false).unwrap_or(false) {
                return;
            }
            slot.withdraw(hub, key);
        }
        if slot.state != FrameState::Streaming {
            hub.finish_remote_checkpoint(&Partition::Project, key);
            if slot.state == FrameState::Unavailable {
                self.retry.notify_one();
            }
        }
    }
}

type SharedFrameSlot = Arc<Mutex<FrameSlot>>;

fn mark_unavailable(slot: &SharedFrameSlot, hub: &Hub, key: &TopicKey) -> bool {
    let mut slot = slot.lock().unwrap_or_else(|error| error.into_inner());
    if slot.stopped {
        return false;
    }
    let previous = std::mem::replace(&mut slot.state, FrameState::Unavailable);
    if previous == FrameState::Streaming {
        slot.latest = None;
        hub.invalidate(Partition::Project, key.clone(), GapReason::SourceLag);
    }
    hub.finish_remote_checkpoint(&Partition::Project, key);
    previous == FrameState::Withdrawn
}

fn forget_stale_frame(slot: &SharedFrameSlot, hub: &Hub, key: &TopicKey) {
    let mut slot = slot.lock().unwrap_or_else(|error| error.into_inner());
    if slot.latest.as_ref().is_some_and(|(guard, stamp, _)| {
        guard.check().is_err() || !guard.identity.is_current_revision(stamp.revision)
    }) {
        slot.withdraw(hub, key);
    }
}

fn replace_frame(
    hub: &Hub,
    key: &TopicKey,
    guard: &StreamGuard,
    stamp: FrameStamp,
    payload: &mut BrowserFramePayload,
    live: bool,
) -> Result<bool, StreamFailure> {
    guard.check()?;
    stamp_owner(payload);
    guard
        .identity
        .with_publication(stamp, payload.spatial_input, live, |mapping| {
            payload.mapping_id = mapping.map(|id| id.to_string());
            if mapping.is_none() {
                payload.spatial_input = false;
                payload.spatial_revision.clear();
            }
            let publish = || {
                if guard.shutdown.load(Ordering::Acquire) || guard.control.is_stopped() {
                    return Err(StreamFailure::Stopped);
                }
                hub.replace(Partition::Project, key.clone(), payload)
                    .map_err(|_| StreamFailure::Unavailable)
            };
            match &guard.scope {
                Some(scope) => scope.while_current(publish),
                None => publish(),
            }
        })
}

fn publish_frame(
    slot: &SharedFrameSlot,
    hub: &Hub,
    key: &TopicKey,
    guard: &Arc<StreamGuard>,
    stamp: FrameStamp,
    mut payload: BrowserFramePayload,
) -> Result<bool, StreamFailure> {
    let mut slot = slot.lock().unwrap_or_else(|error| error.into_inner());
    if slot.stopped {
        return Err(StreamFailure::Stopped);
    }
    if !replace_frame(hub, key, guard, stamp, &mut payload, true)? {
        return Ok(false);
    }
    slot.latest = Some((guard.clone(), stamp, payload));
    slot.state = FrameState::Streaming;
    Ok(true)
}

/// Republishes the newest frame with the current pane owner, after the owner changed.
fn restamp_latest(slot: &SharedFrameSlot, hub: &Hub, key: &TopicKey) {
    let mut slot = slot.lock().unwrap_or_else(|error| error.into_inner());
    if slot.stopped {
        return;
    }
    if let Some((guard, stamp, latest)) = &mut slot.latest {
        if !guard.identity.is_current_revision(stamp.revision) {
            return;
        }
        let (owner, epoch) = (latest.owner_viewer_id.clone(), latest.owner_epoch);
        let mut restamped = latest.clone();
        stamp_owner(&mut restamped);
        if restamped.owner_viewer_id == owner && restamped.owner_epoch == epoch {
            return;
        }
        if replace_frame(hub, key, guard, *stamp, &mut restamped, false).unwrap_or(false) {
            *latest = restamped;
        }
    }
}

pub(crate) async fn tab_exists(app: &AppState, tab_id: &str) -> bool {
    let Ok(scope) = scope(app).await else {
        return false;
    };
    let Some((runtime_id, _)) = find_project_runtime(app, &scope).await else {
        return false;
    };
    crate::integrations::browser_runtime::runtime_owner_record(&runtime_id)
        .is_some_and(|record| record.is_current_generation() && record.has_tab(tab_id))
}

pub(crate) async fn reserve_when_released<T, F>(
    mut reserve: impl FnMut() -> F,
    released: &mut watch::Receiver<u64>,
    mut busy: impl FnMut(ScreencastBusy),
) -> Result<T, StreamFailure>
where
    F: Future<Output = Result<Result<T, ScreencastBusy>, StreamFailure>>,
{
    loop {
        released.borrow_and_update();
        match reserve().await? {
            Ok(reserved) => return Ok(reserved),
            Err(holder) => {
                busy(holder);
                if released.changed().await.is_err() {
                    return Err(StreamFailure::Stopped);
                }
            }
        }
    }
}

pub(crate) enum FrameEnd {
    Gone,
    Stopped,
}

struct Opened {
    stream: ProjectFrameStream,
    runtime_id: String,
    runtime: RuntimeArc,
    fence: TabFence,
    gate: Arc<TabGate>,
    guard: Arc<StreamGuard>,
    control: Arc<StreamControl>,
}

struct StopOnDrop(Arc<StreamControl>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.stop();
    }
}

#[derive(Default)]
struct ViewerAdmission(Arc<std::sync::atomic::AtomicBool>);

impl Drop for ViewerAdmission {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn opening_failure(error: ScratchError) -> StreamFailure {
    match error.status_code {
        StatusCode::GONE => StreamFailure::Closed,
        StatusCode::CONFLICT => StreamFailure::Replaced,
        _ => StreamFailure::Unavailable,
    }
}

pub(crate) async fn produce(
    app: AppState,
    key: TopicKey,
    tab_id: String,
    state: FrameKeyState,
    mut changes: watch::Receiver<u64>,
) -> FrameEnd {
    let hub = app.gcx.event_bus.clone();
    let slot = &state.slot;
    let _interest = Interest::new(&tab_id, &state.owner);
    let mut workspace = app.chat.workspace_changed_tx.subscribe();
    let follows_workspace = pinned_project_scope(&app).is_none();
    let mut reopen = false;
    loop {
        if app.gcx.shutdown_flag.load(Ordering::Relaxed) {
            return FrameEnd::Stopped;
        }
        changes.borrow_and_update();
        let workspace_fence = follows_workspace.then(|| ScopeFence::new(&app));
        let failure = tokio::select! {
            biased;
            _ = async {
                while !matches!(workspace.recv().await, Err(tokio::sync::broadcast::error::RecvError::Closed)) {
                    if workspace_fence.as_ref().is_some_and(|fence| fence.check().is_err()) { break; }
                }
            }, if follows_workspace => {
                mark_unavailable(slot, &hub, &key);
                StreamFailure::ScopeChanged
            }
            result = async {
                match open(&app, &tab_id, &mut changes, &hub, &key, slot, workspace_fence.clone()).await {
                    Ok(opened) => stream(opened, &hub, &key, &tab_id, slot, &state.owner, &mut changes).await,
                    Err(failure) => failure,
                }
            } => result,
        };
        match failure {
            StreamFailure::Closed => return FrameEnd::Gone,
            StreamFailure::Stopped => return FrameEnd::Stopped,
            StreamFailure::Replaced | StreamFailure::ScopeChanged if !reopen => {
                mark_unavailable(slot, &hub, &key);
                reopen = true;
            }
            StreamFailure::Replaced
            | StreamFailure::Unavailable
            | StreamFailure::CaptureUnresolved
            | StreamFailure::ScopeChanged => {
                reopen = false;
                tokio::select! {
                    biased;
                    retry = state.wait_for_retry(&hub, &key, &mut changes, failure) => {
                        if !retry { return FrameEnd::Stopped; }
                    }
                    _ = workspace.recv(), if follows_workspace => {}
                }
            }
        }
    }
}

async fn open(
    app: &AppState,
    tab_id: &str,
    changes: &mut watch::Receiver<u64>,
    hub: &Hub,
    key: &TopicKey,
    slot: &SharedFrameSlot,
    scope_fence: Option<ScopeFence>,
) -> Result<Opened, StreamFailure> {
    let check_scope = || scope_fence.as_ref().map_or(Ok(()), ScopeFence::check);
    let scope = scope(app).await.map_err(|_| StreamFailure::Unavailable)?;
    check_scope()?;
    let Some((runtime_id, runtime)) = find_project_runtime(app, &scope).await else {
        return Err(StreamFailure::Unavailable);
    };
    let (tab, gate, fence, desired) = {
        let mut rt = match tokio::time::timeout(UI_LOCK_WAIT, runtime.lock()).await {
            Ok(rt) => rt,
            Err(_) => {
                mark_unavailable(slot, hub, key);
                runtime.lock().await
            }
        };
        if !rt.ownership.is_current_generation() {
            return Err(StreamFailure::Replaced);
        }
        let tab = tab_by_id(&rt, tab_id).ok_or(StreamFailure::Closed)?;
        let gate = rt.tab_gate(tab_id);
        let fence = TabFence::new(&rt, tab.clone());
        (tab, gate, fence, rt.pane.desired(Some(tab_id)))
    };
    let admission = ViewerAdmission::default();
    let visibility = tokio::task::spawn_blocking({
        let owner = fence.ownership.clone();
        let epoch = fence.epoch;
        let tab = tab.clone();
        let cancelled = admission.0.clone();
        let shutdown = app.gcx.shutdown_flag.clone();
        let scope = scope_fence.clone();
        move || {
            let check = || {
                if cancelled.load(Ordering::Acquire) || shutdown.load(Ordering::Acquire) {
                    return Err(StreamFailure::Stopped);
                }
                if let Some(scope) = &scope {
                    scope.check()?;
                }
                if !owner.is_connection_epoch(epoch) {
                    return Err(StreamFailure::Replaced);
                }
                Ok(())
            };
            check()?;
            let lease = owner.acquire_visibility(
                epoch,
                &tab,
                LeaseKind::Viewer,
                Instant::now() + ADMISSION_BUDGET,
            );
            check()?;
            Ok(lease)
        }
    })
    .await
    .map_err(|_| StreamFailure::Unavailable)??;
    check_scope()?;
    let visibility = {
        let rt = runtime.lock().await;
        fence.validate(&rt, "").map_err(opening_failure)?;
        visibility.map_err(|_| StreamFailure::Unavailable)?
    };
    let mut stream = reserve_when_released(
        || async {
            check_scope()?;
            let rt = runtime.lock().await;
            fence.validate(&rt, "").map_err(opening_failure)?;
            Ok(ProjectFrameStream::reserve(
                tab.clone(),
                rt.ownership.clone(),
                rt.world_manager.clone(),
                gate.clone(),
            ))
        },
        changes,
        |_| {
            mark_unavailable(slot, hub, key);
        },
    )
    .await?;
    stream.keep_visibility(visibility);
    check_scope()?;
    let control = StreamControl::new(stream_side(desired));
    let guard = Arc::new(StreamGuard {
        identity: stream.identity(),
        scope: scope_fence,
        shutdown: app.gcx.shutdown_flag.clone(),
        control: control.clone(),
    });
    guard.check()?;
    Ok(Opened {
        stream,
        runtime_id,
        runtime,
        fence,
        gate,
        guard,
        control,
    })
}

#[allow(clippy::too_many_arguments)]
async fn stream(
    opened: Opened,
    hub: &Arc<Hub>,
    key: &TopicKey,
    tab_id: &str,
    slot: &SharedFrameSlot,
    owner: &Arc<Notify>,
    changes: &mut watch::Receiver<u64>,
) -> StreamFailure {
    let Opened {
        stream,
        runtime_id,
        runtime,
        fence,
        gate,
        guard,
        control,
    } = opened;
    let _stop = StopOnDrop(control.clone());
    let viewers_key = TabKey::new(&runtime_id, tab_id);
    let pane = Arc::new(Notify::new());
    let released = Arc::new(Notify::new());
    gate.set_release_waker(Some(Arc::new({
        let released = released.clone();
        move || released.notify_one()
    })));
    let _release_waker = ReleaseWaker(gate.clone());
    let lost_hint = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut pane_due = true;
    let mut pump = tokio::task::spawn_blocking({
        let control = control.clone();
        let pane = pane.clone();
        let hub = hub.clone();
        let key = key.clone();
        let slot = slot.clone();
        let tab_id = tab_id.to_string();
        let tab = fence.tab.clone();
        let guard = guard.clone();
        let lost_hint = lost_hint.clone();
        move || {
            let publish = |frame: Frame| {
                super::status_cache::set_viewport(
                    &tab,
                    &frame.url,
                    (frame.viewport.width, frame.viewport.height),
                );
                let payload = frame_payload(&frame, &runtime_id, &tab_id);
                publish_frame(&slot, &hub, &key, &guard, frame.stamp, payload)
            };
            match stream.run(
                STREAM_JPEG_QUALITY,
                &control,
                || guard.check(),
                || pane.notify_one(),
                Arc::new({
                    let (slot, hub, key, pane, lost_hint) = (
                        slot.clone(),
                        hub.clone(),
                        key.clone(),
                        pane.clone(),
                        lost_hint.clone(),
                    );
                    move || {
                        forget_stale_frame(&slot, &hub, &key);
                        lost_hint.store(true, Ordering::Release);
                        pane.notify_one();
                    }
                }),
                publish,
            ) {
                Ok(()) => StreamFailure::Stopped,
                Err(failure) => failure,
            }
        }
    });
    let mut waiting_for_release = false;
    loop {
        if pane_due {
            if let Err(failure) = guard.check() {
                return failure;
            }
            tokio::select! {
                result = &mut pump => return result.unwrap_or(StreamFailure::Unavailable),
                settled = sync_pane(&runtime, &fence, &gate, &viewers_key, tab_id, &control, &lost_hint) => {
                    waiting_for_release = !settled;
                    pane_due = false;
                    continue;
                },
                changed = changes.changed() => {
                    if changed.is_err() { return StreamFailure::Stopped; }
                    control.nudge();
                    continue;
                }
            }
        }
        let owner_recheck = viewers::next_expiry(&viewers_key)
            .map(|expiry| expiry.max(Clock::now() + OWNER_RECHECK_FLOOR));
        tokio::select! {
            result = &mut pump => return result.unwrap_or(StreamFailure::Unavailable),
            changed = changes.changed() => {
                if changed.is_err() { return StreamFailure::Stopped; }
                control.nudge();
                pane_due = true;
            }
            _ = pane.notified() => pane_due = true,
            _ = released.notified(), if waiting_for_release => pane_due = true,
            _ = owner.notified() => {
                restamp_latest(slot, hub, key);
                pane_due = true;
            }
            _ = async {
                match owner_recheck {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            } => {
                restamp_latest(slot, hub, key);
                pane_due = true;
            }
        }
    }
}

struct ReleaseWaker(Arc<TabGate>);

impl Drop for ReleaseWaker {
    fn drop(&mut self) {
        self.0.set_release_waker(None);
    }
}

/// Applies the pane owner's size, and writes again what Chrome dropped when it answered a
/// capture late. A late answer clears the applied pane, so only a tab without a pane or with a
/// tool viewport is checked under its gate, after a spatial change hinted at a loss. A busy tab
/// is retried once its gate is released.
async fn sync_pane(
    runtime: &RuntimeArc,
    fence: &TabFence,
    gate: &Arc<TabGate>,
    key: &TabKey,
    tab_id: &str,
    control: &StreamControl,
    lost_hint: &std::sync::atomic::AtomicBool,
) -> bool {
    let lost_possible = lost_hint.swap(false, Ordering::AcqRel);
    let (desired, tool_override) = {
        let mut rt = runtime.lock().await;
        if fence.validate(&rt, "").is_err() {
            return true;
        }
        viewers::sync(key, &mut rt, &fence.tab);
        (
            rt.pane.desired(Some(tab_id)),
            tool_override_active(&rt, Some(tab_id)),
        )
    };
    control.set_max_side(stream_side(desired));
    let unpaned = tool_override || desired.is_none();
    if (unpaned && !lost_possible) || (!unpaned && gate.applied_pane() == desired) {
        return true;
    }
    let Ok(guard) = gate.acquire(GateUse::Resize, Instant::now()) else {
        if unpaned {
            lost_hint.store(true, Ordering::Release);
        }
        return false;
    };
    if unpaned && !guard.emulation_lost() {
        return true;
    }
    let (size, lost, _owner_write) = match fence.lock(runtime, "").await {
        Ok(mut rt) => {
            let owner_write = viewers::sync_for_write(key, &mut rt, &fence.tab);
            let lost = guard
                .emulation_lost()
                .then(|| lost_emulation(&rt, tab_id))
                .flatten();
            (pane_to_apply(&rt, &guard, tab_id), lost, owner_write)
        }
        Err(_) => return true,
    };
    if let Some(lost) = lost {
        blocking_within(RENDERER_DEADLINE, || {
            restore_emulation(&fence.tab, &guard, lost)
        });
        return true;
    }
    let Some(size) = size else {
        return true;
    };
    if blocking_within(RENDERER_DEADLINE, || {
        apply_pane_viewport(&fence.tab, &guard, size)
    })
    .is_err()
    {
        guard.update_view(|view| view.applied_pane = None);
        return true;
    }
    match fence.lock(runtime, "").await {
        Ok(mut rt) => {
            rt.pane.keep_tab_size(tab_id, size);
            publish_zoom(fence, size.zoom);
            true
        }
        Err(_) => {
            guard.update_view(|view| view.applied_pane = None);
            true
        }
    }
}

/// The viewport a tool set for the tab; it wins over the pane.
fn tool_emulation(
    rt: &BrowserRuntime,
    tab_id: &str,
) -> Option<(ViewportState, EffectiveEmulation)> {
    if let Some(device) = rt.tab_devices.get(tab_id) {
        let dpr = device.device_scale_factor;
        return Some((
            device.clone(),
            EffectiveEmulation::ToolTabDevice {
                dpr,
            },
        ));
    }
    let viewport = rt.context_state.viewport.clone()?;
    let dpr = viewport.device_scale_factor;
    Some((
        viewport,
        EffectiveEmulation::ToolContext {
            dpr,
        },
    ))
}

/// What a late capture answer may have undone when no pane is to be applied: a tool's viewport,
/// or, without one and without any pane, the viewport the tab was launched with, if any.
enum LostEmulation {
    Tool(ViewportState, EffectiveEmulation),
    Default(Option<ViewportState>),
}

fn lost_emulation(rt: &BrowserRuntime, tab_id: &str) -> Option<LostEmulation> {
    if let Some((viewport, emulation)) = tool_emulation(rt, tab_id) {
        return Some(LostEmulation::Tool(viewport, emulation));
    }
    rt.pane.desired(Some(tab_id)).is_none().then(|| {
        LostEmulation::Default(
            rt.launch_emulation
                .as_ref()
                .and_then(|launch| launch.viewport.clone()),
        )
    })
}

/// Writes again what Chrome dropped when it answered a capture late; the gate then checks frames
/// against the written size, or against Chrome's own viewport once no override is left.
fn restore_emulation(tab: &headless_chrome::Tab, gate: &TabGateGuard, lost: LostEmulation) {
    let write = gate.begin_pane_write();
    match lost {
        LostEmulation::Tool(viewport, emulation) => {
            if refact_browser::context_state::apply_viewport(tab, &viewport).is_ok() {
                write.acknowledge_tool(emulation, (viewport.width, viewport.height));
            }
        }
        LostEmulation::Default(launch) => {
            if refact_browser::context_state::restore_viewport(tab, launch.as_ref()).is_ok() {
                match launch {
                    Some(viewport) => write.acknowledge_tool(
                        EffectiveEmulation::ToolContext {
                            dpr: viewport.device_scale_factor,
                        },
                        (viewport.width, viewport.height),
                    ),
                    None => write.acknowledge_default(),
                }
            }
        }
    }
}

#[cfg(test)]
pub(super) async fn wait_for_producer_stop(tab_id: &str) {
    tokio::time::timeout(Duration::from_secs(4), async {
        while OWNER_WAKERS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(tab_id)
            .is_some_and(|waker| waker.strong_count() > 0)
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the last subscriber stops the tab's frame producer");
}

#[cfg(test)]
mod tests {
    use super::*;
    use refact_browser::project_frame_stream::Viewport;
    use std::cell::Cell;

    #[tokio::test(start_paused = true)]
    async fn withdrawn_frame_reopens_once_on_watchdog_failure_without_external_demand() {
        use refact_runtime_api::event_bus::{Scope, Topic};

        let hub = Hub::new();
        let key = TopicKey {
            topic: Topic::BrowserFrame,
            scope: Scope::Project {
                project_id: "project".into(),
                chat_id: None,
                resource_id: Some("live-tab".into()),
                variant: None,
            },
        };
        let state = FrameKeyState::default();
        let (release, mut changes) = watch::channel(0u64);
        let withdraw = || {
            hub.replace(Partition::Project, key.clone(), &"last frame")
                .unwrap();
            state.slot.lock().unwrap().withdraw(&hub, &key);
            release.send_modify(|v| *v += 1);
        };
        withdraw();
        let withdrawn = hub.cursor(&Partition::Project, &key).unwrap();
        let again = state.wait_for_retry(&hub, &key, &mut changes, StreamFailure::Unavailable);
        assert!(tokio::time::timeout(Duration::from_secs(1), again)
            .await
            .expect("no external wake follows the watchdog"));
        assert_eq!(hub.cursor(&Partition::Project, &key), Some(withdrawn));
        for failure in [StreamFailure::Unavailable, StreamFailure::CaptureUnresolved] {
            if failure == StreamFailure::CaptureUnresolved {
                withdraw();
            }
            let retry = state.wait_for_retry(&hub, &key, &mut changes, failure);
            tokio::pin!(retry);
            assert!(futures::poll!(&mut retry).is_pending());
            tokio::time::advance(Duration::from_secs(600)).await;
            assert!(futures::poll!(&mut retry).is_pending());
            release.send_modify(|v| *v += 1);
            assert!(retry.await);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn viewer_admission_waits_for_a_release_signal_not_a_timer() {
        let state = Cell::new(Some(ScreencastBusy::ProjectView));
        let attempts = Cell::new(0);
        let busy = Cell::new(0);
        let (released, mut receiver) = watch::channel(0u64);
        let admission = reserve_when_released(
            || {
                attempts.set(attempts.get() + 1);
                std::future::ready(Ok(state.get().map_or(Ok(7), Err)))
            },
            &mut receiver,
            |_| busy.set(busy.get() + 1),
        );
        tokio::pin!(admission);
        assert!(futures::poll!(&mut admission).is_pending());
        tokio::time::advance(Duration::from_secs(600)).await;
        assert!(futures::poll!(&mut admission).is_pending());
        assert_eq!((attempts.get(), busy.get()), (1, 1));
        state.set(None);
        released.send_modify(|n| *n += 1);
        assert_eq!(admission.await.unwrap(), 7);
        assert_eq!(attempts.get(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn viewer_admission_rechecks_the_fence_and_stops_with_its_signal() {
        let retired = Cell::new(false);
        let (released, mut receiver) = watch::channel(0u64);
        let admission = reserve_when_released(
            || {
                std::future::ready(if retired.get() {
                    Err(StreamFailure::Closed)
                } else {
                    Ok(Err::<(), _>(ScreencastBusy::Tool))
                })
            },
            &mut receiver,
            |_| {},
        );
        tokio::pin!(admission);
        assert!(futures::poll!(&mut admission).is_pending());
        retired.set(true);
        released.send_modify(|n| *n += 1);
        assert_eq!(admission.await.err(), Some(StreamFailure::Closed));

        let (released, mut receiver) = watch::channel(0u64);
        let admission = reserve_when_released(
            || std::future::ready(Ok(Err::<(), _>(ScreencastBusy::ProjectView))),
            &mut receiver,
            |_| {},
        );
        drop(released);
        assert_eq!(admission.await.err(), Some(StreamFailure::Stopped));
    }

    #[test]
    fn stream_side_follows_the_applied_pane_within_bounds() {
        let pane = |width, height, dpr| {
            Some(PaneMetrics {
                width,
                height,
                device_scale_factor: dpr,
                zoom: 1.0,
            })
        };
        assert_eq!(stream_side(None), DEFAULT_STREAM_SIDE);
        assert_eq!(stream_side(pane(800, 600, Some(2.0))), 1600);
        assert_eq!(stream_side(pane(641, 480, Some(1.25))), 802);
        assert_eq!(stream_side(pane(1920, 1080, Some(2.0))), MAX_STREAM_SIDE);
        assert_eq!(stream_side(pane(120, 120, None)), MIN_FRAME_SIDE);
    }

    #[test]
    fn frame_payload_bounds_page_metadata_and_keeps_the_jpeg_verbatim() {
        let frame = Frame {
            stamp: FrameStamp {
                revision: 3,
                raster: 1,
            },
            spatial_input: true,
            width: 4,
            height: 3,
            url: format!(
                "https://example.test/{}",
                "x".repeat(MAX_FRAME_URL_JSON_BYTES)
            ),
            title: "🎞\u{0001}".repeat(MAX_FRAME_TITLE_BYTES),
            viewport: Viewport {
                width: 4.0,
                height: 3.0,
                device_scale_factor: 1.0,
            },
            jpeg: Arc::from([0xff, 0xd8, 0xff, 0xd9]),
        };
        let payload = frame_payload(&frame, "rt", "t");
        assert_eq!(payload.url, "");
        assert!(payload.title.len() <= MAX_FRAME_TITLE_BYTES && payload.title.ends_with('…'));
        assert!(frame.title.starts_with(payload.title.trim_end_matches('…')));
        assert_eq!(payload.spatial_revision, "3");
        assert_eq!(
            base64::prelude::BASE64_STANDARD
                .decode(&payload.data)
                .unwrap(),
            frame.jpeg.as_ref()
        );
        let wire = serde_json::to_value(&payload).unwrap();
        assert_eq!(wire["mime"], "image/jpeg");
        assert_eq!(wire["viewport"]["device_scale_factor"], 1.0);
        assert_eq!(wire["tab_id"], "t");
        assert_eq!(wire["spatial_input"], true);
        let display_only = frame_payload(
            &Frame {
                spatial_input: false,
                ..frame
            },
            "rt",
            "t",
        );
        assert!(!display_only.spatial_input);
        assert!(display_only.spatial_revision.is_empty());
        assert_eq!(display_only.data, payload.data);
    }

    #[test]
    fn frame_payloads_carry_the_pane_owner_with_its_epoch_only_when_the_tab_has_viewers() {
        let frame = Frame {
            stamp: FrameStamp {
                revision: 3,
                raster: 1,
            },
            spatial_input: true,
            width: 4,
            height: 3,
            url: "https://example.test/".into(),
            title: "t".into(),
            viewport: Viewport {
                width: 4.0,
                height: 3.0,
                device_scale_factor: 1.0,
            },
            jpeg: Arc::from([0xff, 0xd8, 0xff, 0xd9]),
        };
        let mut payload = frame_payload(&frame, "frames-unit-runtime", "frames-unit-tab");
        stamp_owner(&mut payload);
        let legacy = serde_json::to_value(&payload).unwrap();
        assert!(legacy.get("owner_viewer_id").is_none() && legacy.get("owner_epoch").is_none());
        payload.owner_viewer_id = Some("viewer-a".into());
        payload.owner_epoch = Some(7);
        let viewer = serde_json::to_value(&payload).unwrap();
        assert_eq!(viewer["owner_viewer_id"], "viewer-a");
        assert_eq!(viewer["owner_epoch"], 7);
        payload.owner_viewer_id = None;
        let unowned = serde_json::to_value(&payload).unwrap();
        assert!(unowned.get("owner_viewer_id").is_none());
        assert_eq!(
            unowned["owner_epoch"], 7,
            "a tab with viewers but no owner keeps its epoch"
        );
    }
}
