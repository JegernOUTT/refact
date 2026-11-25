use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use refact_browser::changes::{self, BrowserChange, ChangeListener};
use refact_browser::{OverlayAnnotationKind, OverlayBox, OverlaySelection};
use refact_runtime_api::event_bus::browser_payloads::{
    BrowserAnnotation, BrowserAnnotationKind, BrowserAnnotationsState, BrowserBox,
    BrowserPickedElement, BrowserPickerState, BrowserSelectionPayload, BrowserStatusPayload,
};
use refact_runtime_api::event_bus::{ErrorCode, GapReason, Scope, Topic, TopicKey};
use serde::Serialize;
use tokio::sync::{broadcast, watch, Mutex};
use tokio::task::{AbortHandle, JoinSet};

use crate::app_state::AppState;
use crate::chat::types::ChatSession;
use crate::http::routers::v1::v1_browser_project::{bus_status, frames, refresh_bus_input, BusStatus};
use crate::integrations::browser_runtime::project_browser::pinned_project_scope;
use crate::integrations::browser_runtime::{
    peek_runtime_for_chat, runtime_owner_record, BrowserRuntime,
};

use super::device::{scope_id, track};
use super::hub::{Hub, Partition};

pub(crate) fn validate(key: &TopicKey) -> Result<(), ErrorCode> {
    let Scope::Project {
        chat_id: None,
        resource_id,
        variant: None,
        ..
    } = &key.scope
    else {
        return Err(ErrorCode::InvalidScope);
    };
    match key.topic {
        Topic::BrowserStatus if resource_id.is_none() => Ok(()),
        Topic::BrowserFrame | Topic::BrowserSelection
            if resource_id.as_deref().is_some_and(scope_id) =>
        {
            Ok(())
        }
        _ => Err(ErrorCode::InvalidScope),
    }
}

fn resource_id(key: &TopicKey) -> Option<&str> {
    match &key.scope {
        Scope::Project {
            resource_id, ..
        } => resource_id.as_deref(),
        Scope::Daemon => None,
    }
}

type Runtime = Arc<Mutex<BrowserRuntime>>;

fn chat_visible(app: &AppState, chat: &ChatSession, roots: &[std::path::PathBuf]) -> bool {
    if chat.closed {
        return false;
    }
    match pinned_project_scope(app) {
        Some(Ok(pinned)) => chat.work_project_root.as_deref() == Some(pinned.source_root()),
        Some(Err(_)) => false,
        None => match &chat.work_project_root {
            Some(root) => roots.contains(root),
            None => roots.is_empty() && chat.thread.task_meta.is_none(),
        },
    }
}

async fn selection_chat(app: &AppState, id: &str) -> Option<Arc<Mutex<ChatSession>>> {
    let chat = app.chat.sessions.read().await.get(id).cloned()?;
    let roots = crate::files_correction::get_unscoped_project_dirs(app.gcx.clone()).await;
    let visible = chat_visible(app, &*chat.lock().await, &roots);
    visible.then_some(chat)
}

fn selection_owner(runtime_id: &str, chat_id: &str) -> bool {
    runtime_owner_record(runtime_id).is_some_and(|owner| {
        owner.is_current_generation() && owner.attached_chat_id().as_deref() == Some(chat_id)
    })
}

async fn selection_runtime(app: &AppState, id: &str) -> Option<(String, Runtime)> {
    let (runtime_id, runtime) = peek_runtime_for_chat(app, id).await?;
    // Command lookup may adopt an unowned runtime. Merely subscribing must not see
    // the previous owner's retained element text or claim that runtime.
    selection_owner(&runtime_id, id).then_some((runtime_id, runtime))
}

pub(crate) async fn admit(app: &AppState, key: &TopicKey) -> Result<(), ErrorCode> {
    super::validate_project_key(key, super::project_id(&app.gcx))?;
    match (key.topic, resource_id(key)) {
        (Topic::BrowserStatus, None) => Ok(()),
        (Topic::BrowserFrame, Some(id)) if frames::tab_exists(app, id).await => Ok(()),
        (Topic::BrowserSelection, Some(id))
            if selection_chat(app, id).await.is_some()
                && selection_runtime(app, id).await.is_some() =>
        {
            Ok(())
        }
        (Topic::BrowserFrame | Topic::BrowserSelection, _) => Err(ErrorCode::NotFound),
        _ => Err(ErrorCode::UnsupportedTopic),
    }
}

pub(crate) fn start(app: &AppState) {
    let (status_tx, status) = watch::channel(0u64);
    let (input_tx, input) = watch::channel(0u64);
    let (selection_tx, selection) = watch::channel(0u64);
    let (frame_tx, frame) = watch::channel(0u64);
    let listener: Arc<ChangeListener> = Arc::new(move |change| {
        let wake = |tx: &watch::Sender<u64>| tx.send_modify(|rev| *rev = rev.wrapping_add(1));
        match change {
            BrowserChange::Runtime | BrowserChange::Tabs => {
                wake(&status_tx);
                wake(&selection_tx);
                wake(&frame_tx);
            }
            BrowserChange::Titles => wake(&status_tx),
            BrowserChange::Overlay => wake(&selection_tx),
            BrowserChange::Screencast => wake(&frame_tx),
            BrowserChange::Input => wake(&input_tx),
        }
    });
    changes::listen(&listener);
    track(tokio::spawn(supervise_status(
        app.clone(),
        status,
        input,
        listener.clone(),
    )));
    track(tokio::spawn(supervise_resources(
        app.clone(),
        Topic::BrowserSelection,
        selection,
        listener.clone(),
    )));
    track(tokio::spawn(supervise_resources(
        app.clone(),
        Topic::BrowserFrame,
        frame,
        listener,
    )));
}

fn unavailable(hub: &Hub, key: &TopicKey) {
    hub.invalidate(Partition::Project, key.clone(), GapReason::SourceLag);
    hub.finish_remote_checkpoint(&Partition::Project, key);
}

fn publish(hub: &Hub, key: &TopicKey, payload: &impl Serialize) -> bool {
    if hub
        .replace(Partition::Project, key.clone(), payload)
        .is_ok()
    {
        true
    } else {
        unavailable(hub, key);
        false
    }
}

fn publish_status(hub: &Hub, key: &TopicKey, status: &BrowserStatusPayload) {
    let Scope::Project {
        project_id, ..
    } = &key.scope
    else {
        return;
    };
    // Subscribers match the topic scope; input refresh and `last` use the runtime-owner hash.
    let wire_status = BrowserStatusPayload {
        project_id: project_id.clone(),
        ..status.clone()
    };
    publish(hub, key, &wire_status);
}

async fn runtime_released(runtime: Option<Runtime>) {
    match runtime {
        Some(runtime) => drop(runtime.lock().await),
        None => std::future::pending().await,
    }
}

async fn input_due(deadline: Option<std::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
        None => std::future::pending().await,
    }
}

async fn supervise_status(
    app: AppState,
    mut changes: watch::Receiver<u64>,
    mut input: watch::Receiver<u64>,
    _listener: Arc<ChangeListener>,
) {
    let hub = &app.gcx.event_bus;
    let key = super::project_key(&app.gcx, Topic::BrowserStatus);
    let mut workspace = app.chat.workspace_changed_tx.subscribe();
    let mut interests = hub.interest_changes();
    let mut last: Option<BrowserStatusPayload> = None;
    let mut initialized = false;
    let mut dirty = true;
    let mut busy = None;
    let mut input_deadline = None;
    let mut input_dirty = false;
    while !app.gcx.shutdown_flag.load(Ordering::Acquire) {
        if dirty {
            changes.borrow_and_update();
            input.borrow_and_update();
            input_dirty = false;
            let (snapshot, deadline) = bus_status(&app).await;
            match workspace.try_recv() {
                Ok(()) | Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(broadcast::error::TryRecvError::Closed) => return,
                Err(broadcast::error::TryRecvError::Empty) => {}
            }
            match changes.has_changed() {
                Ok(true) => continue,
                Ok(false) => {}
                Err(_) => return,
            }
            input_deadline = deadline;
            let (next, locked) = match snapshot {
                BusStatus::Ready(payload) => (Some(payload), None),
                BusStatus::Busy(payload, runtime) => (Some(payload), Some(runtime)),
                BusStatus::Unavailable => (None, None),
            };
            busy = locked;
            if !initialized || last != next || hub.cursor(&Partition::Project, &key).is_none() {
                match &next {
                    Some(payload) => {
                        publish_status(hub, &key, payload);
                    }
                    None => unavailable(hub, &key),
                }
            }
            last = next;
            initialized = true;
            dirty = false;
        }
        if input_dirty && busy.is_none() {
            input_dirty = false;
            input.borrow_and_update();
            if let Some(previous) = &last {
                let mut next = previous.clone();
                match refresh_bus_input(&app, &mut next).await {
                    Some(deadline) => {
                        match workspace.try_recv() {
                            Ok(()) | Err(broadcast::error::TryRecvError::Lagged(_)) => {
                                dirty = true;
                                continue;
                            }
                            Err(broadcast::error::TryRecvError::Closed) => return,
                            Err(broadcast::error::TryRecvError::Empty) => {}
                        }
                        match changes.has_changed() {
                            Ok(true) => {
                                dirty = true;
                                continue;
                            }
                            Ok(false) => {}
                            Err(_) => return,
                        }
                        input_deadline = deadline;
                        if *previous != next {
                            publish_status(hub, &key, &next);
                            last = Some(next);
                        }
                    }
                    None => {
                        dirty = true;
                        continue;
                    }
                }
            }
        }
        tokio::select! {
            result = changes.changed() => if result.is_err() { return; } else { dirty = true; },
            result = workspace.recv() => if matches!(result, Err(broadcast::error::RecvError::Closed)) { return; } else { dirty = true; },
            result = interests.changed() => if result.is_err() { return; } else if hub.cursor(&Partition::Project, &key).is_none() { dirty = true; },
            _ = runtime_released(busy.clone()) => dirty = true,
            result = input.changed() => if result.is_err() { return; } else { input_dirty = true; },
            _ = input_due(input_deadline) => { input_deadline = None; input_dirty = true; },
        }
    }
}

#[derive(Clone, Default)]
struct SelectionFence(Arc<parking_lot::Mutex<bool>>);

impl SelectionFence {
    fn stop(&self) {
        *self.0.lock() = true;
    }
}

struct Resource {
    selection: SelectionFence,
    frame: Option<frames::FrameKeyState>,
    task: Option<AbortHandle>,
}

impl Drop for Resource {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Resource {
    fn stop(&self) {
        self.selection.stop();
        if let Some(frame) = &self.frame {
            frame.stop();
        }
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

async fn supervise_resources(
    app: AppState,
    topic: Topic,
    changes: watch::Receiver<u64>,
    _listener: Arc<ChangeListener>,
) {
    let hub = &app.gcx.event_bus;
    let mut interests = hub.interest_changes();
    let mut tasks = JoinSet::new();
    let mut resources: BTreeMap<TopicKey, Resource> = BTreeMap::new();
    let mut gone = BTreeMap::new();
    while !app.gcx.shutdown_flag.load(Ordering::Acquire) {
        interests.borrow_and_update();
        let desired: BTreeSet<_> = hub
            .interests()
            .into_iter()
            .filter(|(partition, key)| *partition == Partition::Project && key.topic == topic)
            .map(|(_, key)| key)
            .collect();
        resources.retain(|key, resource| {
            if desired.contains(key) {
                return true;
            }
            resource.stop();
            hub.forget(Partition::Project, key);
            false
        });
        gone.retain(|key, _| desired.contains(key));
        for key in desired {
            if let Some(code) = gone.get(&key) {
                if hub.needs_checkpoint(&Partition::Project, &key) {
                    hub.finish_remote_checkpoint(&Partition::Project, &key);
                    hub.topic_error(&key, *code);
                }
                continue;
            }
            if let Some(resource) = resources.get(&key) {
                if let Some(frame) = &resource.frame {
                    frame.checkpoint(hub, &key);
                }
                continue;
            }
            let Some(id) = resource_id(&key).map(str::to_owned) else {
                continue;
            };
            let frame = (topic == Topic::BrowserFrame).then(frames::FrameKeyState::default);
            let selection = SelectionFence::default();
            let task = tasks.spawn({
                let selection = selection.clone();
                let (app, key, frame, changes) =
                    (app.clone(), key.clone(), frame.clone(), changes.clone());
                async move {
                    let missing = if let Some(frame) = frame {
                        matches!(
                            frames::produce(app, key.clone(), id, frame, changes).await,
                            frames::FrameEnd::Gone
                        )
                    } else {
                        forward_selection(app, &key, &id, changes, selection).await
                    };
                    (key, missing)
                }
            });
            resources.insert(
                key,
                Resource {
                    selection,
                    frame,
                    task: Some(task),
                },
            );
        }
        tokio::select! {
            change = interests.changed() => if change.is_err() { break; },
            result = tasks.join_next_with_id(), if !tasks.is_empty() => {
                let (id, result) = match result {
                    Some(Ok((id, result))) => (id, Some(result)),
                    Some(Err(error)) if error.is_cancelled() => continue,
                    Some(Err(error)) => (error.id(), None),
                    None => continue,
                };
                // An unsubscribe/re-subscribe may have installed a new producer while
                // this completed task was waiting to be joined.
                let key = match result.as_ref() {
                    Some((key, _)) => key.clone(),
                    None => match resources.iter().find(|(_, r)| r.task.as_ref().is_some_and(|task| task.id() == id)) {
                        Some((key, _)) => key.clone(),
                        None => continue,
                    },
                };
                if !resources.get(&key).and_then(|r| r.task.as_ref()).is_some_and(|task| task.id() == id) {
                    continue;
                }
                resources.remove(&key);
                hub.forget(Partition::Project, &key);
                let missing = result.is_some_and(|(_, missing)| missing);
                hub.finish_remote_checkpoint(&Partition::Project, &key);
                let code = if missing { ErrorCode::NotFound } else { ErrorCode::Unavailable };
                hub.topic_error(&key, code);
                gone.insert(key, code);
            }
        }
    }
    for (key, resource) in resources {
        drop(resource);
        hub.forget(Partition::Project, &key);
    }
}

async fn forward_selection(
    app: AppState,
    key: &TopicKey,
    id: &str,
    mut changes: watch::Receiver<u64>,
    fence: SelectionFence,
) -> bool {
    let hub = &app.gcx.event_bus;
    let mut workspace = app.chat.workspace_changed_tx.subscribe();
    let mut interests = hub.interest_changes();
    let Some(chat) = selection_chat(&app, id).await else {
        return true;
    };
    let mut chat_events = chat.lock().await.subscribe();
    let mut last = None;
    let mut initialized = false;
    let mut dirty = true;
    let mut busy = None;
    while !app.gcx.shutdown_flag.load(Ordering::Acquire) {
        if dirty || hub.needs_checkpoint(&Partition::Project, key) {
            changes.borrow_and_update();
            let Some((runtime_id, runtime)) = selection_runtime(&app, id).await else {
                return true;
            };
            let folders = &app.gcx.documents_state.workspace_folders;
            let raw_before = match folders.lock() {
                Ok(roots) => roots.clone(),
                Err(_) => return true,
            };
            let roots = crate::files_correction::project_dirs_for_unscoped_paths(
                &app.gcx.cache_dir,
                &raw_before,
            );
            let sessions = app.chat.sessions.read().await;
            if !sessions
                .get(id)
                .is_some_and(|current| Arc::ptr_eq(current, &chat))
            {
                return true;
            }
            // A busy chat can be locked by code that needs the session store; never wait on it
            // while holding the store. Wait outside it and recheck all authority afterwards.
            let Ok(session) = chat.try_lock() else {
                drop(sessions);
                tokio::select! {
                    _ = chat.lock() => {},
                    _ = workspace.recv() => {},
                    _ = changes.changed() => {},
                }
                dirty = true;
                continue;
            };
            let raw_now = match folders.lock() {
                Ok(roots) => roots,
                Err(_) => return true,
            };
            if *raw_now != raw_before {
                dirty = true;
                continue;
            }
            if !chat_visible(&app, &session, &roots) {
                return true;
            }
            let stopped = fence.0.lock();
            if *stopped {
                return false;
            }
            if let Ok(rt) = runtime.try_lock() {
                let result = rt.ownership.with_chat_owner(id, |epoch| {
                    let tab_id = rt
                        .get_active_tab()
                        .map(|tab| tab.get_target_id().to_string());
                    let overlay = tab_id
                        .as_deref()
                        .map(|id| rt.world_manager.overlay_selection(id, epoch))
                        .unwrap_or_default();
                    let next = selection_payload(runtime_id, tab_id, overlay);
                    if last.as_ref() != Some(&next)
                        || hub.needs_checkpoint(&Partition::Project, key)
                    {
                        publish(hub, key, &next);
                    }
                    last = Some(next);
                });
                if result.is_none() {
                    return true;
                }
                busy = None;
            } else {
                busy = Some(runtime.clone());
                if !initialized || last.take().is_some() {
                    unavailable(hub, key);
                } else {
                    hub.finish_remote_checkpoint(&Partition::Project, key);
                }
            }
            initialized = true;
            dirty = false;
        }
        tokio::select! {
            result = changes.changed() => if result.is_err() { return false; } else { dirty = true; },
            result = workspace.recv() => if matches!(result, Err(broadcast::error::RecvError::Closed)) { return false; } else { dirty = true; },
            result = interests.changed() => if result.is_err() { return false; },
            result = chat_events.recv() => if matches!(result, Err(broadcast::error::RecvError::Closed)) { return true; } else { dirty = true; },
            _ = runtime_released(busy.clone()) => dirty = true,
        }
    }
    false
}

fn bbox(value: OverlayBox) -> BrowserBox {
    BrowserBox {
        x: value.x,
        y: value.y,
        width: value.width,
        height: value.height,
    }
}

fn selection_payload(
    runtime_id: String,
    tab_id: Option<String>,
    overlay: OverlaySelection,
) -> BrowserSelectionPayload {
    BrowserSelectionPayload {
        runtime_id: Some(runtime_id),
        tab_id,
        picker: BrowserPickerState {
            active: overlay.picker.active,
            token: overlay.picker.token,
            picked: overlay.picker.picked.map(|picked| BrowserPickedElement {
                selector: picked.selector,
                inner_text: picked.inner_text,
                bbox: bbox(picked.bbox),
            }),
        },
        annotations: BrowserAnnotationsState {
            active: overlay.annotations.active,
            items: overlay
                .annotations
                .items
                .into_iter()
                .map(|item| BrowserAnnotation {
                    index: item.index,
                    kind: match item.kind {
                        OverlayAnnotationKind::Element => BrowserAnnotationKind::Element,
                        OverlayAnnotationKind::Rect => BrowserAnnotationKind::Rect,
                    },
                    selector: item.selector,
                    inner_text: item.inner_text,
                    caption: item.caption,
                    bbox: bbox(item.bbox),
                })
                .collect(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event_bus::hub::Principal;
    use refact_runtime_api::event_bus::{
        ControlEnvelope, ControlRecord, ControlRequest, DataType, Interest, WireRecord,
    };
    use std::time::Duration;

    #[tokio::test]
    async fn browser_status_snapshot_uses_wire_project_id_not_runtime_owner_hash() {
        const WIRE_PROJECT_ID: &str = "daemon-project";
        let project = tempfile::tempdir().unwrap();
        let mut gcx = crate::global_context::tests::make_test_gcx().await;
        let cmdline = &mut Arc::get_mut(&mut gcx).unwrap().cmdline;
        cmdline.daemon_endpoint = "http://daemon.invalid".into();
        cmdline.project_id = WIRE_PROJECT_ID.into();
        cmdline.workspace_folder = project.path().to_str().unwrap().into();
        let app = AppState::from_gcx(gcx).await;
        let timeout = Duration::from_secs(5);

        let BusStatus::Ready(mut canonical) = bus_status(&app).await.0 else {
            panic!("expected status for the pinned project without a running browser");
        };
        let scope = pinned_project_scope(&app).unwrap().unwrap();
        assert_eq!(canonical.project_id, scope.project_id());
        assert_ne!(canonical.project_id, WIRE_PROJECT_ID);
        assert!(!canonical.running);

        let hub = &app.gcx.event_bus;
        let principal = Principal::new("engine-operator".into());
        let mut observer = hub
            .open(principal.clone(), crate::event_bus::identity(&app.gcx))
            .unwrap();
        let Some(WireRecord::Control(ControlEnvelope {
            record: ControlRecord::Hello(hello),
            ..
        })) = tokio::time::timeout(timeout, observer.next())
            .await
            .expect("Hub hello was not published")
        else {
            panic!("expected Hub hello");
        };
        let key = TopicKey {
            topic: Topic::BrowserStatus,
            scope: Scope::project(WIRE_PROJECT_ID),
        };
        admit(&app, &key).await.unwrap();
        hub.commit(
            &principal,
            ControlRequest {
                connection_id: hello.connection_id,
                request_id: 1,
                replace: Some(vec![Interest {
                    topic: key.topic,
                    scope: key.scope.clone(),
                    cursor: None,
                    credits: None,
                }]),
                reset: None,
            },
            |requested| {
                assert_eq!(requested, &key);
                Ok(Partition::Project)
            },
        )
        .unwrap();

        let initial = tokio::time::timeout(timeout, async {
            assert!(matches!(
                observer.next().await,
                Some(WireRecord::Control(ControlEnvelope {
                    record: ControlRecord::SubscriptionAck(_),
                    ..
                }))
            ));
            observer.next().await
        })
        .await
        .expect("initial Browser status disposition was not published");
        let Some(WireRecord::Data(initial)) = initial else {
            panic!("expected the initial Browser status data record");
        };
        assert_eq!(initial.topic, key.topic);
        assert_eq!(initial.scope, key.scope);
        assert_eq!(initial.data_type, DataType::Unavailable);

        let (_status_tx, status) = watch::channel(0);
        let (_input_tx, input) = watch::channel(0);
        let read_snapshot = async {
            loop {
                if let WireRecord::Data(record) = observer.next().await.expect("Hub closed") {
                    break record;
                }
            }
        };
        let record = tokio::select! {
            _ = supervise_status(app.clone(), status, input, Arc::new(|_: BrowserChange| {})) => {
                panic!("Browser status producer stopped before publishing");
            }
            result = tokio::time::timeout(timeout, read_snapshot) => {
                result.expect("Browser status snapshot was not published")
            }
        };

        assert_eq!(record.topic, key.topic);
        assert_eq!(record.scope, key.scope);
        assert_eq!(record.data_type, DataType::Snapshot);
        let mut expected = serde_json::to_value(&canonical).unwrap();
        expected["project_id"] = WIRE_PROJECT_ID.into();
        assert_eq!(record.payload, expected);

        assert_eq!(refresh_bus_input(&app, &mut canonical).await, Some(None));
        assert_eq!(canonical.project_id, scope.project_id());
    }
}
