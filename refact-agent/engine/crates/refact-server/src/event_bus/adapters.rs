use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Weak};
use std::sync::atomic::{AtomicBool, Ordering};

use refact_runtime_api::event_bus::payload::{
    ChatSkillsPayload, HistoryListPayload, HistoryPagination, WorkspaceRootsPayload,
};
use refact_runtime_api::event_bus::{GapReason, Scope, Topic, TopicKey};
#[cfg(test)]
use refact_runtime_api::event_bus::ControlRequest;
use serde_json::{json, Value};
use tokio::sync::broadcast::error::RecvError;
use tokio::task::JoinHandle;

use crate::app_state::AppState;
use crate::chat::trajectory_index::TrajectoryIndexListingCaller;
use crate::chat::types::ChatSession;
use crate::global_context::GlobalContext;
use crate::http::routers::v1::{chat_activity, sidebar};

use super::{chat_key, project_key, publish_skills};
use super::hub::Partition;

// moved to crate::event_bus_core
#[doc(hidden)]
#[allow(unused_imports)]
pub(crate) use crate::event_bus_core::is_visible;
use crate::event_bus_core::in_project;

// moved to crate::event_bus_core::admission
pub(crate) use crate::event_bus_core::admission::{admission, Admission};

pub fn start(app: AppState) {
    {
        let state = app.gcx.event_bus_notifications.lock();
        let _ = app.gcx.event_bus.replace(
            Partition::Project,
            project_key(&app.gcx, Topic::Notifications),
            &state.snapshot(),
        );
    }
    let hub = app.gcx.event_bus.clone();
    hub.keep_producer(tokio::spawn(workspace_and_activity(app.clone())));
    hub.keep_producer(tokio::spawn(history(app.clone())));
    hub.keep_producer(tokio::spawn(super::account_lists::run(app.clone())));
    hub.keep_producer(tokio::spawn(super::projections::run(app.clone())));
    hub.keep_producer(tokio::spawn(chats(app)));
}

async fn workspace_and_activity(app: AppState) {
    let mut workspace = app.chat.workspace_changed_tx.subscribe();
    loop {
        let (workspace_roots, project_root) = sidebar::fetch_workspace_roots(app.gcx.clone()).await;
        let _ = app.gcx.event_bus.replace(
            Partition::Project,
            project_key(&app.gcx, Topic::WorkspaceRoots),
            &WorkspaceRootsPayload {
                workspace_roots,
                project_root,
            },
        );
        let key = project_key(&app.gcx, Topic::ChatActivity);
        if let Some(root) = chat_activity::active_root(app.gcx.clone()).await {
            let mut updates = chat_activity::subscribe(&app, &root);
            loop {
                let snapshot = updates.borrow_and_update().clone();
                match snapshot {
                    Some(Ok(snapshot)) => {
                        let _ =
                            app.gcx
                                .event_bus
                                .replace(Partition::Project, key.clone(), &*snapshot);
                        crate::daemon_link::worker_activity_changed();
                    }
                    Some(Err(_)) => app.gcx.event_bus.invalidate(
                        Partition::Project,
                        key.clone(),
                        GapReason::SourceLag,
                    ),
                    None => {}
                }
                tokio::select! {
                    biased;
                    result = workspace.recv() => if matches!(result, Err(RecvError::Closed)) { return; } else { break; },
                    result = updates.changed() => if result.is_err() { break; },
                }
            }
        } else {
            let _ =
                app.gcx
                    .event_bus
                    .replace(Partition::Project, key.clone(), &json!({"chats": []}));
            if matches!(workspace.recv().await, Err(RecvError::Closed)) {
                return;
            }
        }
        app.gcx
            .event_bus
            .invalidate(Partition::Project, key, GapReason::EpochChanged);
    }
}

async fn load_history(
    app: &AppState,
    key: &TopicKey,
) -> Option<HistoryListPayload<crate::chat::TrajectoryMeta>> {
    load_filtered_history(app, key, |_| true).await
}

pub(super) async fn load_filtered_history(
    app: &AppState,
    key: &TopicKey,
    allows: impl Fn(&str) -> bool,
) -> Option<HistoryListPayload<crate::chat::TrajectoryMeta>> {
    let variant = match &key.scope {
        Scope::Project {
            variant, ..
        } => variant.clone(),
        Scope::Daemon => None,
    };
    let limit = if variant.is_none() { 300 } else { 200 };
    let page = crate::chat::trajectories::list_trajectories_page_for_with_filter(
        app.clone(),
        limit,
        variant,
        true,
        TrajectoryIndexListingCaller::Sidebar,
        allows,
    )
    .await
    .ok()?;
    Some(HistoryListPayload::Snapshot {
        trajectories: page.items,
        pagination: HistoryPagination {
            next_cursor: page.next_cursor,
            has_more: page.has_more,
            total_count: page.total_count,
        },
    })
}

async fn history(app: AppState) {
    let mut changed = app.chat.trajectory_events_tx.subscribe();
    let mut roots = app.chat.workspace_changed_tx.subscribe();
    let hub = &app.gcx.event_bus;
    let mut interests = hub.interest_changes();
    let head = project_key(&app.gcx, Topic::HistoryList);
    let mut pages = BTreeSet::new();
    let mut head_dirty = true;
    loop {
        let desired: BTreeSet<_> = hub
            .interests()
            .into_iter()
            .filter(|(p, k)| {
                *p == Partition::Project
                    && k.topic == Topic::HistoryList
                    && super::keyed::resource_id(k).is_none()
            })
            .map(|(_, k)| k)
            .collect();
        for key in pages.difference(&desired) {
            hub.forget(Partition::Project, key);
            if *key == head {
                head_dirty = true;
            }
        }
        for key in desired.iter().filter(|key| {
            **key != head
                && (!pages.contains(*key) || hub.needs_checkpoint(&Partition::Project, key))
        }) {
            if let Some(snapshot) = load_history(&app, key).await {
                let _ = hub.replace(Partition::Project, key.clone(), &snapshot);
            } else {
                hub.invalidate(Partition::Project, key.clone(), GapReason::SourceLag);
                hub.finish_remote_checkpoint(&Partition::Project, key);
            }
        }
        pages = desired;
        let watched = pages.contains(&head);
        if watched && (head_dirty || hub.needs_checkpoint(&Partition::Project, &head)) {
            match load_history(&app, &head).await {
                Some(snapshot) => {
                    let _ = hub.replace(Partition::Project, head.clone(), &snapshot);
                }
                None => {
                    hub.invalidate(Partition::Project, head.clone(), GapReason::SourceLag);
                    hub.finish_remote_checkpoint(&Partition::Project, &head);
                }
            }
            head_dirty = false;
        }
        tokio::select! {
            result = roots.recv() => {
                if matches!(result, Err(RecvError::Closed)) { return; }
                for key in &pages { hub.invalidate(Partition::Project, key.clone(), GapReason::EpochChanged); }
                pages.clear();
                head_dirty = true;
            },
            result = changed.recv() => {
                // Every displayable event is a delta against the cached head snapshot; the list is
                // reloaded only when that anchor can no longer carry them and someone is watching.
                let mut next = Some(result);
                while let Some(result) = next.take() {
                    match result {
                        Ok(event) if crate::chat::trajectories::trajectory_event_is_displayable_chat(&event) || event.event_type == "deleted" => {
                            if !head_dirty && hub.publish_delta(Partition::Project, head.clone(), &event).is_err() {
                                head_dirty = true;
                            }
                        }
                        Ok(_) => {}
                        Err(RecvError::Lagged(_)) => {
                            hub.invalidate(Partition::Project, head.clone(), GapReason::SourceLag);
                            head_dirty = true;
                        }
                        Err(RecvError::Closed) => return,
                    }
                    next = match changed.try_recv() {
                        Ok(event) => Some(Ok(event)),
                        Err(tokio::sync::broadcast::error::TryRecvError::Lagged(n)) => Some(Err(RecvError::Lagged(n))),
                        Err(tokio::sync::broadcast::error::TryRecvError::Closed) => Some(Err(RecvError::Closed)),
                        Err(tokio::sync::broadcast::error::TryRecvError::Empty) => None,
                    };
                }
            },
            result = interests.changed() => if result.is_err() { return; },
        }
    }
}

const CHAT_TOPICS: [Topic; 5] = [
    Topic::ChatThread,
    Topic::ChatSettings,
    Topic::ChatSubmission,
    Topic::ChatSkills,
    Topic::ChatPersistence,
];

struct Forwarder {
    session: Weak<tokio::sync::Mutex<ChatSession>>,
    task: JoinHandle<()>,
    done: Arc<AtomicBool>,
}

impl Drop for Forwarder {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn chats(app: AppState) {
    let hub = &app.gcx.event_bus;
    let mut interests = hub.interest_changes();
    let mut workspace = app.chat.workspace_changed_tx.subscribe();
    let mut topology = app.chat.sessions.1.activity.subscribe_topology();
    let finished = Arc::new(tokio::sync::Notify::new());
    let mut forwarders: BTreeMap<String, Forwarder> = BTreeMap::new();
    let mut parked: BTreeMap<String, Weak<tokio::sync::Mutex<ChatSession>>> = BTreeMap::new();
    loop {
        let desired: BTreeSet<_> = hub
            .interests()
            .into_iter()
            .filter(|(_, key)| CHAT_TOPICS.contains(&key.topic))
            .filter_map(|(p, key)| match (p, key.scope) {
                (
                    Partition::Project,
                    Scope::Project {
                        chat_id: Some(chat_id),
                        ..
                    },
                ) => Some(chat_id),
                _ => None,
            })
            .collect();
        forwarders.retain(|id, forwarder| {
            if desired.contains(id)
                && !forwarder.done.load(Ordering::Acquire)
                && !forwarder.task.is_finished()
            {
                return true;
            }
            if desired.contains(id) {
                parked.insert(id.clone(), forwarder.session.clone());
            } else {
                forget_chat(&app.gcx, id);
            }
            false
        });
        parked.retain(|id, _| desired.contains(id));
        let sessions = app.gcx.chat_sessions.read().await;
        let current: Vec<_> = desired
            .iter()
            .filter(|id| !forwarders.contains_key(*id))
            .map(|id| (id.clone(), sessions.get(id).cloned()))
            .collect();
        drop(sessions);
        for (id, session) in current {
            match session {
                // A parked chat restarts only on a new session object, i.e. when it was reopened.
                Some(session)
                    if parked
                        .get(&id)
                        .is_none_or(|old| !std::ptr::eq(old.as_ptr(), Arc::as_ptr(&session))) =>
                {
                    parked.remove(&id);
                    let weak_session = Arc::downgrade(&session);
                    let gcx = Arc::downgrade(&app.gcx);
                    let done = Arc::new(AtomicBool::new(false));
                    let (done_task, finished) = (done.clone(), finished.clone());
                    forwarders.insert(
                        id.clone(),
                        Forwarder {
                            session: weak_session,
                            done,
                            task: tokio::spawn(async move {
                                chat_forward(gcx, id, session).await;
                                done_task.store(true, Ordering::Release);
                                finished.notify_one();
                            }),
                        },
                    );
                }
                Some(_) => release_chat_waiters(&app.gcx, &id),
                None => {
                    if parked.contains_key(&id) {
                        release_chat_waiters(&app.gcx, &id);
                    } else {
                        unload_chat(&app.gcx, &id);
                        parked.insert(id, Weak::new());
                    }
                }
            }
        }
        tokio::select! {
            result = interests.changed() => if result.is_err() { break; },
            result = topology.changed(), if !parked.is_empty() => if result.is_err() { break; },
            _ = finished.notified() => {},
            result = workspace.recv() => {
                if matches!(result, Err(RecvError::Closed)) { break; }
                let dirs = crate::files_correction::get_unscoped_project_dirs(app.gcx.clone()).await;
                let running: Vec<_> = forwarders
                    .iter()
                    .filter(|(_, forwarder)| !forwarder.task.is_finished())
                    .filter_map(|(id, forwarder)| Some((id.clone(), forwarder.session.upgrade()?)))
                    .collect();
                for (id, session) in running {
                    // Close and unload are handled by the forwarder itself; only a project change revokes.
                    if !in_project(&*session.lock().await, &dirs) {
                        forwarders.remove(&id);
                        revoke_chat(&app.gcx, &id);
                    }
                }
            }
        }
    }
}

/// Interest is gone: drop the cached chat projections without any client-visible error.
fn forget_chat(gcx: &GlobalContext, id: &str) {
    for topic in CHAT_TOPICS {
        gcx.event_bus
            .forget(Partition::Project, &chat_key(gcx, topic, id));
    }
}

/// Unload or close is not an access change: subscribers keep their keys and see `unavailable`
/// until the chat is reopened and republishes a fresh snapshot in a new epoch.
fn unload_chat(gcx: &GlobalContext, id: &str) {
    for topic in CHAT_TOPICS {
        let key = chat_key(gcx, topic, id);
        gcx.event_bus
            .invalidate(Partition::Project, key, GapReason::SourceLag);
    }
    release_chat_waiters(gcx, id);
}

fn release_chat_waiters(gcx: &GlobalContext, id: &str) {
    for topic in CHAT_TOPICS {
        gcx.event_bus
            .finish_remote_checkpoint(&Partition::Project, &chat_key(gcx, topic, id));
    }
}

/// The chat left this project's visibility: revoke exactly its keys on every connection.
fn revoke_chat(gcx: &GlobalContext, id: &str) {
    super::task_state::forget_chat(gcx, id);
    for topic in CHAT_TOPICS
        .into_iter()
        .chain([Topic::AgentsStatus, Topic::ChatCollaboration])
    {
        gcx.event_bus.revoke_key(&chat_key(gcx, topic, id));
    }
    super::projections::recheck_visibility(gcx);
}

enum ForwardExit {
    Unloaded,
    Revoked,
    Shutdown,
}

async fn chat_forward(
    gcx: Weak<GlobalContext>,
    id: String,
    session: Arc<tokio::sync::Mutex<ChatSession>>,
) {
    let exit = forward_chat(&gcx, &id, &session).await;
    let Some(gcx) = gcx.upgrade() else {
        return;
    };
    finish_chat_forward(&gcx, &id, &session, exit).await;
}

async fn finish_chat_forward(
    gcx: &GlobalContext,
    id: &str,
    session: &Arc<tokio::sync::Mutex<ChatSession>>,
    exit: ForwardExit,
) {
    let sessions = gcx.chat_sessions.read().await;
    if sessions
        .get(id)
        .is_some_and(|current| !Arc::ptr_eq(current, session))
    {
        return;
    }
    match exit {
        ForwardExit::Unloaded => unload_chat(gcx, id),
        ForwardExit::Revoked => revoke_chat(gcx, id),
        ForwardExit::Shutdown => {}
    }
}

fn skills_payload(session: &ChatSession) -> ChatSkillsPayload {
    use refact_runtime_api::event_bus::payload::ActiveSkillSummary;
    ChatSkillsPayload {
        skills_available: session.skills_available_count,
        skills_free_slots: session.free_skill_slots(),
        skills_slot_limit: crate::ext::skill_activation::MAX_ACTIVE_SKILLS,
        skills_enabled: session.skills_available_count > 0,
        skills_included: session.skills_included.clone(),
        active_skill: session.thread.active_skill.clone(),
        active_skills: session
            .thread
            .active_skills
            .iter()
            .flatten()
            .map(|pin| ActiveSkillSummary {
                id: pin.id.clone(),
                revision: pin.revision.clone(),
                origin: pin.origin,
            })
            .collect(),
        automatic_context_off: session
            .thread
            .skills_status
            .as_ref()
            .and_then(|status| status.automatic_context_off),
    }
}

async fn forward_chat(
    gcx: &Weak<GlobalContext>,
    id: &str,
    session: &Arc<tokio::sync::Mutex<ChatSession>>,
) -> ForwardExit {
    let mut first = true;
    let mut stream = None;
    let mut expected_inner = 0;
    let mut cuts = BTreeMap::new();
    let mut repair = BTreeSet::new();
    let mut unavailable = BTreeSet::new();
    let mut pending_thread_cut = None;
    let mut last_skills = None;
    let Some(context) = gcx.upgrade() else {
        return ForwardExit::Shutdown;
    };
    let mut interests = context.event_bus.interest_changes();
    drop(context);
    loop {
        let Some(context) = gcx.upgrade() else {
            return ForwardExit::Shutdown;
        };
        let dirs = crate::files_correction::get_unscoped_project_dirs(context.clone()).await;
        let (mut payload, snapshot_seq, skills, closed) = {
            let locked = session.lock().await;
            if locked.closed {
                return ForwardExit::Unloaded;
            }
            if !in_project(&locked, &dirs) {
                return ForwardExit::Revoked;
            }
            if first {
                let key = chat_key(&context, Topic::ChatPersistence, id);
                if context
                    .event_bus
                    .demand(&Partition::Project, &key)
                    .is_some()
                {
                    let Some(owner) = context.chat_sessions.owner_guard(id) else {
                        return ForwardExit::Unloaded;
                    };
                    if !owner.is_owner(session) {
                        return ForwardExit::Shutdown;
                    }
                    checkpoint_persistence(&context, &locked, &key);
                }
            }
            let Ok(snapshot) = locked.ui_checkpoint() else {
                return ForwardExit::Unloaded;
            };
            let snapshot_seq = locked.event_seq;
            let skills = skills_payload(&locked);
            if first {
                stream = Some(locked.subscribe_ui_thread());
                expected_inner = snapshot_seq;
                cuts.clear();
                repair.clear();
                unavailable.clear();
                pending_thread_cut = None;
            }
            (snapshot, snapshot_seq, skills, locked.closed_flag.clone())
        };
        prepare_thread_snapshot(&mut payload);
        for topic in [
            Topic::ChatThread,
            Topic::ChatSettings,
            Topic::ChatSubmission,
        ] {
            let key = chat_key(&context, topic, id);
            let repairing = repair.remove(&topic);
            if topic == Topic::ChatThread && pending_thread_cut.is_some() {
                continue;
            }
            if !first
                && !repairing
                && !context
                    .event_bus
                    .needs_checkpoint(&Partition::Project, &key)
            {
                continue;
            }
            let snapshot = project_chat_snapshot(topic, &payload);
            if topic == Topic::ChatThread
                && !first
                && !repairing
                && !unavailable.contains(&topic)
                && expected_inner < snapshot_seq
            {
                pending_thread_cut = Some((snapshot_seq, snapshot));
                continue;
            }
            let result = if first {
                context.event_bus.reset(Partition::Project, key, &snapshot)
            } else {
                context
                    .event_bus
                    .checkpoint(Partition::Project, key, &snapshot)
            };
            if result.is_err() {
                unavailable.insert(topic);
                context
                    .event_bus
                    .checkpoint_unavailable(Partition::Project, chat_key(&context, topic, id));
            } else {
                unavailable.remove(&topic);
                if !first {
                    cuts.insert(topic, snapshot_seq);
                }
            }
        }
        if first
            || context.event_bus.needs_checkpoint(
                &Partition::Project,
                &chat_key(&context, Topic::ChatSkills, id),
            )
        {
            publish_skills(&context, id, skills.clone());
            last_skills = Some(skills);
        }
        first = false;
        drop(context);
        loop {
            if closed.load(Ordering::Acquire) {
                return ForwardExit::Unloaded;
            }
            let Some(context) = gcx.upgrade() else {
                return ForwardExit::Shutdown;
            };
            if pending_thread_cut
                .as_ref()
                .is_some_and(|(seq, _)| *seq == expected_inner)
            {
                let (_, snapshot) = pending_thread_cut.take().unwrap();
                let key = chat_key(&context, Topic::ChatThread, id);
                if context
                    .event_bus
                    .checkpoint(Partition::Project, key.clone(), &snapshot)
                    .is_err()
                {
                    unavailable.insert(Topic::ChatThread);
                    context
                        .event_bus
                        .checkpoint_unavailable(Partition::Project, key);
                }
            }
            let persistence = chat_key(&context, Topic::ChatPersistence, id);
            if context
                .event_bus
                .needs_checkpoint(&Partition::Project, &persistence)
            {
                let dirs =
                    crate::files_correction::get_unscoped_project_dirs(context.clone()).await;
                let locked = session.lock().await;
                if locked.closed {
                    return ForwardExit::Unloaded;
                }
                if !in_project(&locked, &dirs) {
                    return ForwardExit::Revoked;
                }
                let Some(owner) = context.chat_sessions.owner_guard(id) else {
                    return ForwardExit::Unloaded;
                };
                if !owner.is_owner(session) {
                    return ForwardExit::Shutdown;
                }
                checkpoint_persistence(&context, &locked, &persistence);
            }
            let refresh = CHAT_TOPICS.into_iter().any(|topic| {
                topic != Topic::ChatPersistence
                    && (topic != Topic::ChatThread || pending_thread_cut.is_none())
                    && context
                        .event_bus
                        .needs_checkpoint(&Partition::Project, &chat_key(&context, topic, id))
            });
            if refresh {
                break;
            }
            drop(context);
            let raw = tokio::select! {
                result = stream.as_mut().expect("initial chat subscription").recv() => match result {
                    Ok(raw) => raw,
                    Err(RecvError::Lagged(_)) => {
                        if let Some(context) = gcx.upgrade() {
                            for topic in [Topic::ChatThread, Topic::ChatSettings, Topic::ChatSubmission] {
                                context.event_bus.invalidate(Partition::Project, chat_key(&context, topic, id), GapReason::SourceLag);
                            }
                        }
                        first = true;
                        break;
                    }
                    Err(RecvError::Closed) => return ForwardExit::Unloaded,
                },
                changed = interests.changed() => { if changed.is_err() { return ForwardExit::Shutdown; } continue; },
            };
            let Some(context) = gcx.upgrade() else {
                return ForwardExit::Shutdown;
            };
            let mut event = raw.as_ref().clone();
            let seq = event["seq"].as_str().and_then(|s| s.parse::<u64>().ok());
            if seq != expected_inner.checked_add(1) || event["chat_id"].as_str() != Some(id) {
                for topic in [
                    Topic::ChatThread,
                    Topic::ChatSettings,
                    Topic::ChatSubmission,
                ] {
                    context.event_bus.invalidate(
                        Partition::Project,
                        chat_key(&context, topic, id),
                        GapReason::SourceLag,
                    );
                }
                first = true;
                break;
            }
            expected_inner = seq.unwrap();
            let topic = match event["topic"].as_str() {
                Some("chat.settings") if event["type"] == "send_event" => Topic::ChatSettings,
                Some("chat.submission") if event["type"] == "send_event" => Topic::ChatSubmission,
                _ => Topic::ChatThread,
            };
            let snapshot = event["type"] == "snapshot";
            // ThreadUpdated flattens its params into the event envelope.
            let skill_update =
                event["type"] == "thread_updated" && event.get("active_skills").is_some();
            if snapshot || skill_update {
                let locked = session.lock().await;
                if locked.closed {
                    return ForwardExit::Unloaded;
                }
                if !in_project(&locked, &dirs) {
                    return ForwardExit::Revoked;
                }
                let skills = skills_payload(&locked);
                if last_skills.as_ref() != Some(&skills) {
                    publish_skills(&context, id, skills.clone());
                    last_skills = Some(skills);
                }
            }
            if snapshot {
                prepare_thread_snapshot(&mut event);
            }
            // The thread sees every inner sequence; a source snapshot is a checkpoint, never
            // a delta. Settings/submission keep their independent typed event lanes.
            for lane in [
                Some(Topic::ChatThread),
                (topic != Topic::ChatThread).then_some(topic),
            ]
            .into_iter()
            .flatten()
            {
                if (!snapshot && unavailable.contains(&lane))
                    || cuts.get(&lane).is_some_and(|cut| expected_inner <= *cut)
                {
                    continue;
                }
                cuts.remove(&lane);
                let key = chat_key(&context, lane, id);
                let result = if snapshot {
                    context
                        .event_bus
                        .checkpoint(Partition::Project, key, &event)
                } else {
                    context
                        .event_bus
                        .publish_delta(Partition::Project, key, &event)
                };
                if result.is_err() {
                    repair.insert(lane);
                    if lane == Topic::ChatThread {
                        pending_thread_cut = None;
                    }
                } else {
                    unavailable.remove(&lane);
                    if lane == Topic::ChatThread
                        && snapshot
                        && pending_thread_cut
                            .as_ref()
                            .is_some_and(|(seq, _)| *seq == expected_inner)
                    {
                        pending_thread_cut = None;
                    }
                }
            }
            if !repair.is_empty() {
                break;
            }
        }
    }
}

fn checkpoint_persistence(context: &GlobalContext, session: &ChatSession, key: &TopicKey) {
    if crate::chat::trajectories::is_internal_trace_link_type(session.thread.link_type.as_deref()) {
        // Trace status comes from its own publisher, not a live trajectory writer.
        context
            .event_bus
            .finish_remote_checkpoint(&Partition::Project, key);
    } else if !session.publish_persistence_status(context, key, false) {
        context
            .event_bus
            .checkpoint_unavailable(Partition::Project, key.clone());
    }
}

fn prepare_thread_snapshot(payload: &mut Value) {
    if let Some(thread) = payload.get_mut("thread").and_then(Value::as_object_mut) {
        thread.remove("frozen_request_prefix");
    }
    payload["engine_instance_id"] = json!(crate::chat::native_decisions::native_engine_identity());
}

fn project_chat_snapshot(topic: Topic, payload: &Value) -> Value {
    match topic {
        Topic::ChatSettings => {
            json!({"type": "snapshot", "chat_id": payload["chat_id"], "seq": payload["seq"], "thread": payload["thread"], "settings_revision": payload["settings_revision"]})
        }
        Topic::ChatSubmission => {
            json!({"type": "snapshot", "chat_id": payload["chat_id"], "seq": payload["seq"], "submissions": payload.get("submissions").cloned().unwrap_or_else(|| json!([]))})
        }
        _ => payload.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::STANDARD, Engine};
    use refact_chat_api::{ChatEvent, ChatMessage, FrozenRequestPrefix, PendingQuestionSet};
    use refact_runtime_api::event_bus::{
        ControlEnvelope, ControlRecord, Cursor, DataEnvelope, DataType, Identity, Interest,
        SnapshotBegin, SnapshotChunk, WireRecord,
    };
    use super::super::hub::{Connection, Principal};

    #[tokio::test]
    async fn history_head_loads_300_indexed_chats_without_raising_the_public_limit() {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        let app = AppState::from_gcx(gcx.clone()).await;
        let trajectories =
            crate::chat::trajectories::get_global_trajectories_dir(gcx.clone()).await;
        std::fs::create_dir_all(&trajectories).unwrap();
        for i in 0..301 {
            let id = format!("chat-{i:03}");
            let row = json!({
                "id": id,
                "title": "Saved chat",
                "model": "model",
                "mode": "agent",
                "tool_use": "agent",
                "messages": [],
                "created_at": "2024-01-01T00:00:00Z",
                "updated_at": "2024-01-01T00:00:00Z",
                "include_project_info": true,
                "checkpoints_enabled": true,
            });
            std::fs::write(trajectories.join(format!("{id}.json")), row.to_string()).unwrap();
        }

        let mut key = project_key(&gcx, Topic::HistoryList);
        let HistoryListPayload::Snapshot {
            trajectories,
            pagination,
        } = load_history(&app, &key).await.unwrap()
        else {
            panic!("expected a history snapshot");
        };
        assert_eq!(trajectories.len(), 300);
        assert_eq!(trajectories.first().unwrap().id, "chat-300");
        assert_eq!(trajectories.last().unwrap().id, "chat-001");
        assert!(pagination.has_more);
        assert_eq!(pagination.total_count, 301);
        let Scope::Project {
            variant, ..
        } = &mut key.scope
        else {
            panic!("history must be project-scoped");
        };
        *variant = Some(pagination.next_cursor.unwrap());

        let HistoryListPayload::Snapshot {
            trajectories,
            pagination,
        } = load_history(&app, &key).await.unwrap()
        else {
            panic!("expected a history snapshot");
        };
        assert_eq!(trajectories.len(), 1);
        assert_eq!(trajectories[0].id, "chat-000");
        assert!(!pagination.has_more);
        assert_eq!(pagination.next_cursor, None);

        let public_page = crate::chat::list_trajectories_page(app, 300, None, true)
            .await
            .unwrap();
        assert_eq!(public_page.items.len(), 200);
        assert!(public_page.has_more);
    }

    async fn next(conn: &mut Connection) -> WireRecord {
        tokio::time::timeout(std::time::Duration::from_secs(5), conn.next())
            .await
            .expect("the event bus must not stall")
            .expect("the event bus must stay connected")
    }

    async fn data(conn: &mut Connection) -> DataEnvelope {
        match next(conn).await {
            WireRecord::Data(frame) => frame,
            other => panic!("expected data, got {other:?}"),
        }
    }

    async fn subscribe(
        gcx: &GlobalContext,
        interests: Vec<(TopicKey, Option<Cursor>)>,
        wait_for_initial_cut: bool,
    ) -> Connection {
        let principal = Principal::new("snapshot-test".into());
        let mut conn = gcx
            .event_bus
            .open(
                principal.clone(),
                Identity::Worker {
                    instance_id: "test-worker".into(),
                    project_id: super::super::project_id(gcx).into(),
                },
            )
            .unwrap();
        let WireRecord::Control(ControlEnvelope {
            record: ControlRecord::Hello(hello),
            ..
        }) = next(&mut conn).await
        else {
            panic!("hello first");
        };
        gcx.event_bus
            .commit_with_fresh_snapshots(
                &principal,
                ControlRequest {
                    connection_id: hello.connection_id,
                    request_id: 1,
                    replace: Some(
                        interests
                            .into_iter()
                            .map(|(key, cursor)| Interest {
                                topic: key.topic,
                                scope: key.scope,
                                cursor,
                                credits: None,
                            })
                            .collect(),
                    ),
                    reset: None,
                },
                |_| Ok(Partition::Project),
                |_| wait_for_initial_cut,
            )
            .unwrap();
        assert!(matches!(
            next(&mut conn).await,
            WireRecord::Control(ControlEnvelope {
                record: ControlRecord::SubscriptionAck(_),
                ..
            })
        ));
        conn
    }

    fn cursor(frame: &DataEnvelope) -> Cursor {
        Cursor {
            epoch: frame.epoch.clone(),
            seq: frame.seq,
        }
    }

    #[tokio::test]
    async fn idle_persistence_subscribe_and_reset_deliver_saved_status_without_a_write() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        let workspace = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(workspace.path()).unwrap();
        *app.workspace
            .documents_state
            .workspace_folders
            .lock()
            .unwrap() = vec![root.clone()];
        let id = uuid::Uuid::new_v4().to_string();
        let mut live = ChatSession::new(id.clone());
        live.work_project_root = Some(root);
        live.increment_version();
        let session = Arc::new(tokio::sync::Mutex::new(live));
        gcx.chat_sessions
            .write()
            .await
            .insert(id.clone(), session.clone());
        crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;

        let key = chat_key(&gcx, Topic::ChatPersistence, &id);
        let mut retained = subscribe(&gcx, vec![(key.clone(), None)], false).await;
        let saved = loop {
            let frame = data(&mut retained).await;
            if frame.payload["status"] == "saved"
                && frame.payload["saved_version"].is_u64()
                && frame.payload["saved_version"] == frame.payload["live_version"]
            {
                break frame;
            }
        };
        let principal = Principal::new("persistence-reset-test".into());
        let mut conn = gcx
            .event_bus
            .open(principal.clone(), super::super::identity(&gcx))
            .unwrap();
        let WireRecord::Control(ControlEnvelope {
            record: ControlRecord::Hello(hello),
            ..
        }) = next(&mut conn).await
        else {
            panic!("hello first");
        };
        let control = |request_id, replace, reset| {
            gcx.event_bus
                .commit_with_fresh_snapshots(
                    &principal,
                    ControlRequest {
                        connection_id: hello.connection_id.clone(),
                        request_id,
                        replace,
                        reset,
                    },
                    |_| Ok(Partition::Project),
                    |_| true,
                )
                .unwrap()
        };
        control(
            1,
            Some(vec![Interest {
                topic: key.topic,
                scope: key.scope.clone(),
                cursor: None,
                credits: None,
            }]),
            None,
        );
        assert!(gcx.event_bus.needs_checkpoint(&Partition::Project, &key));
        let _forwarder = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(chats(app)));
        for request_id in 1..=2 {
            if request_id == 2 {
                control(2, None, Some(vec![key.clone()]));
            }
            assert!(
                matches!(next(&mut conn).await, WireRecord::Control(ControlEnvelope {
                record: ControlRecord::SubscriptionAck(ack), ..
            }) if ack.request_id == request_id)
            );
            let frame = data(&mut conn).await;
            assert_eq!(frame.topic, Topic::ChatPersistence);
            assert_eq!(frame.data_type, DataType::Snapshot);
            assert_eq!(frame.payload, saved.payload);
            assert_eq!(cursor(&frame), cursor(&saved));
            assert!(!gcx.event_bus.needs_checkpoint(&Partition::Project, &key));
        }

        session.lock().await.increment_version();
        loop {
            let frame = data(&mut conn).await;
            assert_eq!(frame.topic, Topic::ChatPersistence);
            assert_eq!(frame.data_type, DataType::Delta);
            if frame.payload["saved_version"].as_u64().unwrap_or(0)
                > saved.payload["saved_version"].as_u64().unwrap()
            {
                assert_eq!(frame.payload["status"], "saved");
                break;
            }
        }
    }

    #[tokio::test]
    async fn old_forwarder_cannot_erase_a_replacement_persistence_snapshot() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let id = uuid::Uuid::new_v4().to_string();
        let old = Arc::new(tokio::sync::Mutex::new(ChatSession::new(id.clone())));
        let replacement = Arc::new(tokio::sync::Mutex::new(ChatSession::new(id.clone())));
        gcx.chat_sessions
            .write()
            .await
            .insert(id.clone(), old.clone());
        let key = chat_key(&gcx, Topic::ChatPersistence, &id);
        let mut conn = subscribe(&gcx, vec![(key.clone(), None)], true).await;
        let payload = json!({
            "incarnation": "replacement", "status": "saved", "live_version": 1,
            "saved_version": 1, "pending_since": null,
        });
        {
            let mut sessions = gcx.chat_sessions.write().await;
            gcx.event_bus
                .reset(Partition::Project, key, &payload)
                .unwrap();
            sessions.insert(id.clone(), replacement);
        }
        finish_chat_forward(&gcx, &id, &old, ForwardExit::Unloaded).await;
        let frame = data(&mut conn).await;
        assert_eq!(frame.topic, Topic::ChatPersistence);
        assert_eq!(frame.data_type, DataType::Snapshot);
        assert_eq!(frame.payload, payload);
    }

    #[tokio::test]
    async fn writerless_chat_resolves_persistence_interest_as_unavailable() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        let id = uuid::Uuid::new_v4().to_string();
        let session = Arc::new(tokio::sync::Mutex::new(ChatSession::new(id.clone())));
        gcx.chat_sessions.write().await.insert(id.clone(), session);
        let key = chat_key(&gcx, Topic::ChatPersistence, &id);
        let mut conn = subscribe(&gcx, vec![(key.clone(), None)], true).await;
        assert!(gcx.event_bus.needs_checkpoint(&Partition::Project, &key));
        let _forwarder = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(chats(app)));
        let frame = data(&mut conn).await;
        assert_eq!(frame.topic, Topic::ChatPersistence);
        assert_eq!(frame.data_type, DataType::Unavailable);
        assert!(!gcx.event_bus.needs_checkpoint(&Partition::Project, &key));
    }

    #[tokio::test]
    async fn chat_skills_projection_updates_all_active_skills_without_reconnect() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        let workspace = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(workspace.path()).unwrap();
        *app.workspace
            .documents_state
            .workspace_folders
            .lock()
            .unwrap() = vec![root.clone()];
        let id = uuid::Uuid::new_v4().to_string();
        let key = chat_key(&gcx, Topic::ChatSkills, &id);
        let mut live = ChatSession::new(id.clone());
        live.work_project_root = Some(root);
        let session = Arc::new(tokio::sync::Mutex::new(live));
        gcx.chat_sessions.write().await.insert(id, session.clone());
        let mut conn = subscribe(&gcx, vec![(key.clone(), None)], true).await;
        let _worker = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(chats(app)));
        let initial = data(&mut conn).await;
        assert_eq!(initial.topic, key.topic);
        assert_eq!(initial.scope, key.scope);
        assert_eq!(initial.data_type, DataType::Snapshot);
        let limit = crate::ext::skill_activation::MAX_ACTIVE_SKILLS;
        assert_eq!(initial.payload["skills_available"], 0);
        assert_eq!(initial.payload["skills_free_slots"], limit);
        assert_eq!(initial.payload["skills_slot_limit"], limit);
        assert_eq!(initial.payload["skills_included"], json!([]));
        assert_eq!(initial.payload["active_skill"], Value::Null);

        let pin = |id: &str| refact_chat_api::ActiveSkill {
            id: id.into(),
            revision: "exact-revision".into(),
            origin: refact_chat_api::SkillActivationOrigin::Slash,
            arguments: "not part of chat.skills".into(),
        };
        let summary = |id: &str| {
            json!({
                "id": id, "revision": "exact-revision", "origin": "slash"
            })
        };
        for (offset, (pins, summaries)) in [
            (vec![pin("first")], vec![summary("first")]),
            (
                vec![pin("first"), pin("temporary:second")],
                vec![summary("first"), summary("temporary:second")],
            ),
            (vec![], vec![]),
        ]
        .into_iter()
        .enumerate()
        {
            {
                let mut live = session.lock().await;
                live.thread.skills_status = Some(refact_chat_api::SkillsStatus {
                    automatic_context_off: Some(true),
                    ..Default::default()
                });
                live.install_skill_pins(pins);
            }
            let update = data(&mut conn).await;
            assert_eq!(update.topic, key.topic);
            assert_eq!(update.scope, key.scope);
            assert_eq!(update.data_type, DataType::Snapshot);
            assert_eq!(update.epoch, initial.epoch);
            assert_eq!(update.seq.0, initial.seq.0 + offset as u64 + 1);
            assert_eq!(update.payload["automatic_context_off"], true);
            assert_eq!(update.payload["skills_free_slots"], limit - summaries.len());
            assert_eq!(update.payload["skills_slot_limit"], limit);
            if summaries.is_empty() {
                assert_eq!(update.payload["active_skill"], Value::Null);
                assert!(update.payload.get("active_skills").is_none());
            } else {
                assert_eq!(update.payload["active_skill"], "first");
                assert_eq!(update.payload["active_skills"], json!(summaries));
            }
        }
    }

    #[tokio::test]
    async fn process_spawn_preserves_chat_source_sequence_and_epoch() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let id = uuid::Uuid::new_v4().to_string();
        let key = chat_key(&gcx, Topic::ChatThread, &id);
        let session = Arc::new(tokio::sync::Mutex::new(ChatSession::new(id.clone())));
        gcx.chat_sessions
            .write()
            .await
            .insert(id.clone(), session.clone());
        let mut conn = subscribe(&gcx, vec![(key, None)], true).await;
        let _worker = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(chat_forward(
            Arc::downgrade(&gcx),
            id.clone(),
            session.clone(),
        )));
        let initial = data(&mut conn).await;
        assert_eq!(initial.data_type, DataType::Snapshot);
        assert_eq!(initial.payload["seq"], "0");
        {
            let mut session = session.lock().await;
            session.emit(ChatEvent::ExecProcessSpawned {
                process: refact_chat_api::ExecProcessSpawn {
                    process_id: uuid::Uuid::new_v4().to_string(),
                    command_preview: "Live terminal".into(),
                    mode: "background".into(),
                    tty: true,
                    status: "running".into(),
                    started_at: 1_700_000_000_000,
                    tool_call_id: None,
                },
            });
            session.emit(ChatEvent::Ack {
                client_request_id: "after-spawn".into(),
                accepted: true,
                result: None,
            });
        }
        for (offset, event_type) in [(1, "exec_process_spawned"), (2, "ack")] {
            let delta = data(&mut conn).await;
            assert_eq!(delta.data_type, DataType::Delta);
            assert_eq!(delta.epoch, initial.epoch);
            assert_eq!(delta.seq.0, initial.seq.0 + offset);
            assert_eq!(delta.payload["chat_id"], id);
            assert_eq!(delta.payload["seq"], offset.to_string());
            assert_eq!(delta.payload["type"], event_type);
        }
    }

    #[tokio::test]
    async fn replay_rollover_forwards_queued_acks_before_checkpointing() {
        use refact_runtime_api::event_bus::MAX_REPLAY_RECORDS;

        let gcx = crate::global_context::tests::make_test_gcx().await;
        let id = uuid::Uuid::new_v4().to_string();
        let key = chat_key(&gcx, Topic::ChatThread, &id);
        let session = Arc::new(tokio::sync::Mutex::new(ChatSession::new(id.clone())));
        gcx.chat_sessions
            .write()
            .await
            .insert(id.clone(), session.clone());
        let mut conn = subscribe(&gcx, vec![(key, None)], true).await;
        let _worker = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(chat_forward(
            Arc::downgrade(&gcx),
            id.clone(),
            session.clone(),
        )));
        let initial = data(&mut conn).await;
        assert_eq!(initial.data_type, DataType::Snapshot);
        let emit_ack = |session: &mut ChatSession, index: usize| {
            session.emit(ChatEvent::Ack {
                client_request_id: format!("ack-{index}"),
                accepted: true,
                result: None,
            });
        };
        for index in 0..MAX_REPLAY_RECORDS {
            emit_ack(&mut *session.lock().await, index);
            let frame = data(&mut conn).await;
            assert_eq!(frame.payload["client_request_id"], format!("ack-{index}"));
        }
        let end = MAX_REPLAY_RECORDS + 4;
        {
            let mut locked = session.lock().await;
            for index in MAX_REPLAY_RECORDS..end {
                emit_ack(&mut locked, index);
            }
        }
        for index in MAX_REPLAY_RECORDS..end {
            let frame = data(&mut conn).await;
            assert_eq!(frame.epoch, initial.epoch);
            assert_eq!(frame.data_type, DataType::Delta);
            assert_eq!(frame.payload["client_request_id"], format!("ack-{index}"));
            assert_eq!(frame.payload["seq"], (index + 1).to_string());
            assert_eq!(frame.payload["accepted"], true);
        }
        let checkpoint = data(&mut conn).await;
        assert_eq!(checkpoint.data_type, DataType::Snapshot);
        assert_eq!(checkpoint.epoch, initial.epoch);
        assert_eq!(checkpoint.payload["seq"], end.to_string());
    }

    fn assert_question(payload: &Value, seq: u64) {
        assert_eq!(payload["type"], "snapshot");
        assert_eq!(payload["seq"], seq.to_string());
        assert_eq!(
            payload["pending_questions"][0]["questions"][0]["text"],
            "Proceed with the plan?"
        );
        assert!(payload["thread"].get("frozen_request_prefix").is_none());
    }

    #[tokio::test]
    async fn oversized_transcript_opens_and_delivers_live_tool_rows_and_ack_in_order() {
        const MIB: usize = 1024 * 1024;
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let id = uuid::Uuid::new_v4().to_string();
        let key = chat_key(&gcx, Topic::ChatThread, &id);
        let mut locked = ChatSession::new(id.clone());
        for index in 0..130 {
            let mut row = ChatMessage::new("tool".into(), "x".repeat(MIB / 2));
            row.message_id = format!("tool-{index}");
            row.tool_call_id = format!("call-{index}");
            locked.messages.push(row);
        }
        assert!(130 * (MIB / 2) > 64 * MIB);
        let session = Arc::new(tokio::sync::Mutex::new(locked));
        gcx.chat_sessions
            .write()
            .await
            .insert(id.clone(), session.clone());
        let mut conn = subscribe(&gcx, vec![(key, None)], true).await;
        let _worker = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(chat_forward(
            Arc::downgrade(&gcx),
            id,
            session.clone(),
        )));
        let initial = data(&mut conn).await;
        assert_eq!(initial.data_type, DataType::Snapshot);
        assert_eq!(initial.payload["history"]["start"], 0);
        let revision = initial.payload["history"]["revision"].as_str().unwrap();
        let tail = initial.payload["messages"].as_array().unwrap();
        assert_eq!(tail.len(), 130);
        assert_eq!(tail[0]["message_id"], "tool-0");
        assert_eq!(tail[129]["message_id"], "tool-129");
        assert!(tail
            .iter()
            .all(|row| row["content"] == "" && row["deferred_output"] == true));
        {
            let mut live = session.lock().await;
            let mut tool = ChatMessage::new("tool".into(), "y".repeat(MIB));
            tool.message_id = "live-tool".into();
            tool.tool_call_id = "live-call".into();
            tool.tool_failed = Some(true);
            live.add_message(tool);
            live.emit(ChatEvent::Ack {
                client_request_id: "after-large-tool".into(),
                accepted: true,
                result: None,
            });
        }
        let message = data(&mut conn).await;
        assert_eq!(message.data_type, DataType::Delta);
        assert_eq!(message.epoch, initial.epoch);
        assert_eq!(message.seq.0, initial.seq.0 + 1);
        assert_eq!(message.payload["index"], 130);
        assert_eq!(message.payload["message"]["message_id"], "live-tool");
        assert_eq!(message.payload["message"]["tool_call_id"], "live-call");
        assert_eq!(message.payload["message"]["tool_failed"], true);
        assert_eq!(message.payload["message"]["deferred_output"], true);
        assert_eq!(message.payload["message"]["content"], "");
        assert!(message.payload.get("history_revision").is_none());
        let ack = data(&mut conn).await;
        assert_eq!(ack.data_type, DataType::Delta);
        assert_eq!(ack.epoch, initial.epoch);
        assert_eq!(ack.seq.0, message.seq.0 + 1);
        assert_eq!(ack.payload["seq"], "2");
        assert_eq!(ack.payload["client_request_id"], "after-large-tool");
        let live = session.lock().await;
        assert_eq!(
            live.ui_checkpoint().unwrap()["history"]["revision"],
            revision
        );
        assert_eq!(
            live.messages
                .last()
                .unwrap()
                .content
                .content_text_only()
                .len(),
            MIB
        );
    }

    async fn question_checkpoint(chunked: bool) {
        use crate::chat::trajectories::{find_trajectory_path, wait_live_writer_for_test};
        use tokio_util::task::AbortOnDropHandle;

        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        let workspace = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(workspace.path()).unwrap();
        *app.workspace
            .documents_state
            .workspace_folders
            .lock()
            .unwrap() = vec![root.clone()];
        let id = uuid::Uuid::new_v4().to_string();
        let thread = chat_key(&gcx, Topic::ChatThread, &id);
        let settings = chat_key(&gcx, Topic::ChatSettings, &id);
        let submission = chat_key(&gcx, Topic::ChatSubmission, &id);
        let prefix = FrozenRequestPrefix {
            schema_version: 1,
            code_mode: false,
            created_at: "2026-11-24T00:00:00Z".into(),
            system_prompt: Some("context ".repeat(24 * 1024)),
            tools_canonical: Some(json!([{"type":"function", "function":{
                "name":"ask_questions", "description":"helper ".repeat(10 * 1024),
                "parameters":{"type":"object"}
            }}])),
        };
        let mut session = ChatSession::new(id.clone());
        session.work_project_root = Some(root);
        session.thread.frozen_request_prefix = Some(prefix.clone());
        session.add_message(ChatMessage::new(
            "user".into(),
            "Plan before proceeding".into(),
        ));
        let session = Arc::new(tokio::sync::Mutex::new(session));
        app.chat
            .sessions
            .write()
            .await
            .insert(id.clone(), session.clone());
        let mut positioned = subscribe(
            &gcx,
            vec![
                (thread.clone(), None),
                (settings.clone(), None),
                (submission.clone(), None),
            ],
            true,
        )
        .await;
        let worker = AbortOnDropHandle::new(tokio::spawn(chat_forward(
            Arc::downgrade(&gcx),
            id.clone(),
            session.clone(),
        )));
        let mut initial = BTreeMap::new();
        for _ in 0..3 {
            let frame = data(&mut positioned).await;
            assert_eq!(frame.data_type, DataType::Snapshot);
            assert_eq!(frame.payload["seq"], "0");
            assert!(frame.payload["thread"]
                .get("frozen_request_prefix")
                .is_none());
            initial.insert(frame.topic, cursor(&frame));
        }
        {
            let mut locked = session.lock().await;
            let mut tool_call = ChatMessage::new("assistant".into(), "I have one question.".into());
            tool_call.tool_calls = Some(serde_json::from_value(json!([{
                "id":"call_question", "type":"function", "function":{"name":"ask_questions", "arguments":"{}"}
            }])).unwrap());
            if chunked {
                let mut large = ChatMessage::new("user".into(), "x".repeat(264 * 1024));
                large.message_id = "giant-user".into();
                locked.messages.push(large);
            }
            locked.messages.push(tool_call);
            let pending: PendingQuestionSet = serde_json::from_value(json!({
                "tool_call_id":"call_question", "questions":[{"id":"continue", "type":"yes_no", "text":"Proceed with the plan?"}],
                "asked_at_ms":1, "status":"pending"
            })).unwrap();
            locked.register_pending_questions(pending).unwrap();
            if chunked {
                // Large non-message state still uses the existing chunk protocol.
                let mut large_set: PendingQuestionSet = serde_json::from_value(json!({
                    "tool_call_id":"large_question", "questions":[{"id":"large", "type":"yes_no", "text":"x".repeat(264 * 1024)}],
                    "asked_at_ms":1, "status":"pending"
                })).unwrap();
                large_set.tool_call_id = "large_question".into();
                locked.register_pending_questions(large_set).unwrap();
            }
        }
        wait_live_writer_for_test(&app, &session).await;
        let path = find_trajectory_path(gcx.clone(), &id)
            .await
            .expect("saved chat");
        let persisted: Value =
            serde_json::from_slice(&tokio::fs::read(path).await.unwrap()).unwrap();
        assert_eq!(persisted["frozen_request_prefix"], json!(prefix));
        assert_eq!(
            persisted["pending_questions"][0]["tool_call_id"],
            "call_question"
        );
        {
            let mut locked = session.lock().await;
            let mut legacy = locked.snapshot();
            if let ChatEvent::Snapshot {
                thread, ..
            } = &mut legacy
            {
                thread.frozen_request_prefix = Some(prefix.clone());
            }
            assert!(serde_json::to_vec(&legacy).unwrap().len() > 260_096);
            assert_eq!(locked.thread.frozen_request_prefix.as_ref(), Some(&prefix));
            let snapshot = locked.snapshot();
            locked.emit(snapshot);
            // The delta can already be queued when the consumer starts the checkpoint.
            locked.emit(ChatEvent::Ack {
                client_request_id: "after".into(),
                accepted: true,
                result: None,
            });
        }
        let first = data(&mut positioned).await;
        assert_eq!(first.topic, Topic::ChatThread);
        assert_eq!(first.epoch, initial[&Topic::ChatThread].epoch);
        assert_eq!(first.seq.0, initial[&Topic::ChatThread].seq.0 + 1);
        let cut = cursor(&first);
        if chunked {
            assert_eq!(first.data_type, DataType::SnapshotBegin);
            let begin: SnapshotBegin = serde_json::from_value(first.payload).unwrap();
            let mut bytes = Vec::new();
            for index in 0..begin.chunk_count {
                let part = data(&mut positioned).await;
                assert_eq!(cursor(&part), cut);
                assert_eq!(part.data_type, DataType::SnapshotChunk);
                let chunk: SnapshotChunk = serde_json::from_value(part.payload).unwrap();
                assert_eq!(chunk.index, index);
                bytes.extend(STANDARD.decode(chunk.data).unwrap());
            }
            assert_eq!(bytes.len(), begin.byte_length);
            let end = data(&mut positioned).await;
            assert_eq!(cursor(&end), cut);
            assert_eq!(end.data_type, DataType::SnapshotEnd);
            let payload: Value = serde_json::from_slice(&bytes).unwrap();
            assert_question(&payload, 1);
            assert_eq!(payload["history"]["start"], 0);
            assert_eq!(payload["messages"][1]["message_id"], "giant-user");
            assert_eq!(payload["messages"][1]["deferred_output"], true);
            assert_eq!(payload["messages"][1]["content"], "");
        } else {
            assert_eq!(first.data_type, DataType::Snapshot);
            assert_question(&first.payload, 1);
            let mut late = subscribe(&gcx, vec![(thread.clone(), None)], false).await;
            let joined = data(&mut late).await;
            assert_eq!(cursor(&joined), cut);
            assert_eq!(joined.data_type, DataType::Snapshot);
            assert_question(&joined.payload, 1);
        }
        let after = data(&mut positioned).await;
        assert_eq!(after.data_type, DataType::Delta);
        assert_eq!(after.epoch, cut.epoch);
        assert_eq!(after.seq.0, cut.seq.0 + 1);
        assert_eq!(after.payload["seq"], "2");
        assert_eq!(after.payload["client_request_id"], "after");
        let mut reconnected = subscribe(&gcx, vec![(thread, Some(cut))], false).await;
        let replay = data(&mut reconnected).await;
        assert_eq!(cursor(&replay), cursor(&after));
        assert_eq!(replay.data_type, DataType::Delta);
        for lane in [settings, submission] {
            assert_eq!(
                gcx.event_bus.cursor(&Partition::Project, &lane),
                Some(initial[&lane.topic].clone())
            );
        }
        assert!(!worker.is_finished());
    }

    #[tokio::test]
    async fn ask_questions_snapshot_keeps_positioned_and_late_clients_in_epoch() {
        question_checkpoint(false).await;
    }

    #[tokio::test]
    async fn oversized_public_question_snapshot_is_chunked_in_epoch_before_following_deltas() {
        question_checkpoint(true).await;
    }
}
