use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use refact_runtime_api::event_bus::{ErrorCode, GapReason, Scope, Topic, TopicKey};
use serde::Serialize;
use serde_json::json;
use tokio::sync::broadcast::error::RecvError;

use crate::app_state::AppState;
use crate::chat::trajectory_index::TrajectoryIndexListingCaller::TaskTrajectoryApi;
use crate::global_context::GlobalContext;
use crate::tasks::{
    events::{TaskEvent, TaskEventEnvelope},
    storage,
};

use super::{chat_key, hub::Partition, project_id, project_key};

// moved to crate::event_bus_core::task_access
pub(crate) use crate::event_bus_core::task_access::{
    owns, resource_key, retarget, revoke_task_keys, task_removed, visible,
    worktree_binding_matches, Access, MAX_TASKS, RESOURCE_TOPICS,
};

const MAX_PYTHON_KEYS: usize = 256;
const MAX_JOB_KEYS: usize = 512;
pub(crate) fn job_key(gcx: &GlobalContext, chat_id: &str, job_id: &str) -> TopicKey {
    TopicKey {
        topic: Topic::JobsStatus,
        scope: Scope::Project {
            project_id: project_id(gcx).into(),
            chat_id: Some(chat_id.into()),
            resource_id: Some(job_id.into()),
            variant: None,
        },
    }
}

fn scope<'a>(
    gcx: &GlobalContext,
    key: &'a TopicKey,
) -> Result<(Option<&'a str>, Option<&'a str>), ErrorCode> {
    match &key.scope {
        Scope::Project {
            project_id: p,
            chat_id,
            resource_id,
            variant: None,
        } if p == project_id(gcx) => Ok((chat_id.as_deref(), resource_id.as_deref())),
        _ => Err(ErrorCode::Unauthorized),
    }
}

pub(crate) fn authorizes(app: &AppState, key: &TopicKey) -> Result<(), ErrorCode> {
    authorize_gcx(&app.gcx, key)
}

fn authorize_gcx(gcx: &GlobalContext, key: &TopicKey) -> Result<(), ErrorCode> {
    if !owns(key.topic) {
        return Ok(());
    }
    let (chat, resource) = scope(gcx, key)?;
    let current_roots = gcx
        .documents_state
        .workspace_folders
        .lock()
        .map_err(|_| ErrorCode::Unavailable)?;
    let access = gcx.python_tool.task_bus.0.read();
    if key.topic == Topic::TasksList {
        return Ok(());
    }
    if !access.ready || access.projects_changed || *current_roots != access.raw_roots {
        return Err(ErrorCode::Unavailable);
    }
    drop(current_roots);
    if RESOURCE_TOPICS.contains(&key.topic) {
        return resource
            .filter(|id| access.tasks.contains(*id))
            .map(|_| ())
            .ok_or(if access.task_capacity {
                ErrorCode::Unavailable
            } else {
                ErrorCode::NotFound
            });
    }
    let chat_id = chat.ok_or(ErrorCode::InvalidScope)?;
    let binding = gcx
        .chat_sessions
        .1
        .activity
        .binding(chat_id)
        .ok_or(ErrorCode::NotFound)?;
    if binding.closed
        || !match &binding.root {
            Some(root) => access.project_roots.contains(root),
            None => access.project_roots.is_empty() && !binding.task,
        }
    {
        return Err(ErrorCode::NotFound);
    }
    if key.topic == Topic::PythonWorkspace
        && access
            .python_owners
            .get(chat_id)
            .is_some_and(|owner| owner != &binding)
    {
        return Err(ErrorCode::NotFound);
    }
    if key.topic == Topic::PythonWorkspace
        && access.python_keys.len() >= MAX_PYTHON_KEYS
        && !access.python_keys.contains(chat_id)
    {
        return Err(ErrorCode::Unavailable);
    }
    if key.topic == Topic::JobsStatus {
        let job = resource.ok_or(ErrorCode::InvalidScope)?;
        let (_, scope_keys) = gcx
            .tool_jobs
            .bus_status(chat_id, job)
            .ok_or(ErrorCode::NotFound)?;
        if access.job_keys.len() >= MAX_JOB_KEYS
            && !access
                .job_keys
                .contains(&(chat_id.to_owned(), job.to_owned()))
        {
            return Err(ErrorCode::Unavailable);
        }
        if !worktree_binding_matches(
            binding.worktree.as_ref(),
            &access.project_roots,
            &scope_keys,
        ) {
            return Err(ErrorCode::NotFound);
        }
    }
    Ok(())
}

fn workspace_valid(gcx: &GlobalContext) -> bool {
    let Ok(raw) = gcx.documents_state.workspace_folders.lock() else {
        return false;
    };
    let access = gcx.python_tool.task_bus.0.read();
    !access.ready || (*raw == access.raw_roots && !access.projects_changed)
}

fn same_workspace(gcx: &GlobalContext, raw: &[PathBuf]) -> bool {
    gcx.documents_state
        .workspace_folders
        .lock()
        .is_ok_and(|current| *current == raw)
}

fn current_projects(gcx: &GlobalContext, roots: &[PathBuf]) -> bool {
    let Ok(current) = gcx.documents_state.workspace_folders.lock() else {
        return false;
    };
    let access = gcx.python_tool.task_bus.0.read();
    access.ready
        && !access.projects_changed
        && *current == access.raw_roots
        && access.project_roots == roots
}

pub(crate) fn forget_chat(gcx: &GlobalContext, id: &str) {
    gcx.event_bus
        .revoke_key(&chat_key(gcx, Topic::PythonWorkspace, id));
    gcx.python_tool.task_bus.0.write().python_owners.remove(id);
    for (chat_id, job_id) in gcx.tool_jobs.bus_job_ids() {
        if chat_id == id {
            gcx.event_bus
                .revoke_key(&job_key(gcx, id, &job_id));
        }
    }
}

fn publish(gcx: &GlobalContext, key: TopicKey, data: &impl Serialize) {
    if gcx
        .event_bus
        .replace(Partition::Project, key.clone(), data)
        .is_err()
    {
        gcx.event_bus
            .invalidate(Partition::Project, key.clone(), GapReason::SourceLag);
        gcx.event_bus.topic_error(&key, ErrorCode::Unavailable);
    }
}

pub(crate) fn start(app: AppState) {
    let hub = app.gcx.event_bus.clone();
    let gcx = std::sync::Arc::downgrade(&app.gcx);
    hub.set_key_delivery_guard(move |key| {
        gcx.upgrade().is_some_and(|gcx| {
            if key.topic == Topic::TasksList {
                return workspace_valid(&gcx);
            }
            authorize_gcx(&gcx, key).is_ok()
        })
    });
    hub.keep_producer(tokio::spawn(project(app)));
}

async fn pin_task_dir(
    gcx: &GlobalContext,
    id: &str,
    roots: &[PathBuf],
    dir: &Path,
) -> Result<storage::PinnedTaskRead, ErrorCode> {
    let canonical = tokio::fs::canonicalize(dir)
        .await
        .map_err(|_| ErrorCode::NotFound)?;
    let actual = dunce::simplified(&canonical);
    let pinned = storage::PinnedTaskRead::capture(actual.to_owned())
        .await
        .map_err(|_| ErrorCode::NotFound)?;
    if !roots
        .iter()
        .any(|root| actual == root.join(".refact/tasks").join(id))
    {
        let global = gcx.config_dir.join("tasks");
        if !gcx.cmdline.project_id.is_empty() || actual != global.join(id) {
            return Err(ErrorCode::NotFound);
        }
    }
    if dir != actual {
        return Err(ErrorCode::NotFound);
    }
    Ok(pinned)
}

pub(crate) struct AuthorizedTaskRead {
    task: storage::PinnedTaskRead,
    roots: Vec<PathBuf>,
}

impl AuthorizedTaskRead {
    pub(crate) fn dir(&self) -> &Path {
        self.task.dir()
    }

    pub(crate) async fn validate(&self, app: &AppState) -> Result<(), ErrorCode> {
        self.task
            .validate()
            .await
            .map_err(|_| ErrorCode::NotFound)?;
        if !same_workspace(&app.gcx, &self.roots) {
            return Err(ErrorCode::NotFound);
        }
        Ok(())
    }
}

pub(crate) async fn authorize_explicit_task(
    app: &AppState,
    id: &str,
) -> Result<AuthorizedTaskRead, ErrorCode> {
    let gcx = &app.gcx;
    let raw = crate::files_correction::get_raw_project_dirs(gcx.clone()).await;
    let roots = crate::files_correction::project_dirs_for_unscoped_paths(&gcx.cache_dir, &raw);
    let dir = storage::find_task_dir(gcx.clone(), id)
        .await
        .map_err(|_| ErrorCode::NotFound)?;
    let task = pin_task_dir(gcx, id, &roots, &dir).await?;
    let access = AuthorizedTaskRead {
        task,
        roots: raw,
    };
    access.validate(app).await?;
    Ok(access)
}

fn source_error(gcx: &GlobalContext, key: &TopicKey) {
    gcx.event_bus
        .invalidate(Partition::Project, key.clone(), GapReason::SourceLag);
    gcx.event_bus.topic_error(key, ErrorCode::Unavailable);
}

fn visible_delta(
    event: &TaskEventEnvelope,
    rows: &[crate::tasks::types::TaskMeta],
    old: &BTreeSet<String>,
) -> Option<TaskEventEnvelope> {
    let id = task_id(&event.event)?;
    let meta = rows.iter().find(|meta| meta.id == id);
    let event_body = match (&event.event, meta) {
        (
            TaskEvent::TaskCreated {
                ..
            },
            Some(meta),
        ) => TaskEvent::TaskCreated {
            task_id: id.into(),
            meta: meta.clone(),
        },
        (
            TaskEvent::TaskUpdated {
                ..
            }
            | TaskEvent::BoardChanged {
                ..
            },
            Some(meta),
        ) => TaskEvent::TaskUpdated {
            task_id: id.into(),
            meta: meta.clone(),
        },
        (
            TaskEvent::TaskDeleted {
                ..
            },
            None,
        ) if old.contains(id) => TaskEvent::TaskDeleted {
            task_id: id.into(),
        },
        (
            TaskEvent::TaskCommentsChanged {
                ..
            }
            | TaskEvent::TaskMemoriesChanged {
                ..
            },
            Some(_),
        ) => event.event.clone(),
        (
            TaskEvent::TaskDocumentChanged {
                ..
            },
            Some(_),
        ) => TaskEvent::TaskDocumentChanged {
            task_id: id.into(),
            slug: None,
        },
        _ => return None,
    };
    Some(TaskEventEnvelope {
        seq: event.seq,
        event: event_body,
    })
}

async fn refresh_tasks(
    app: &AppState,
    dirty: Option<&BTreeSet<String>>,
    delta: Option<&TaskEventEnvelope>,
    listed: &mut BTreeSet<String>,
    memory_revisions: &mut BTreeMap<String, u64>,
) {
    let gcx = &app.gcx;
    let roots = gcx.python_tool.task_bus.0.read().project_roots.clone();
    let read_generation = gcx.python_tool.task_bus.0.read().generation;
    let list_key = project_key(gcx, Topic::TasksList);
    let Ok(index) = storage::list_tasks(gcx.clone()).await else {
        source_error(gcx, &list_key);
        return;
    };
    let mut rows = Vec::new();
    let mut admitted = BTreeMap::new();
    let mut at_capacity = false;
    for row in index {
        let Ok(dir) = storage::find_task_dir(gcx.clone(), &row.id).await else {
            continue;
        };
        let Ok(task) = pin_task_dir(gcx, &row.id, &roots, &dir).await else {
            continue;
        };
        let Ok(mut meta) = task.load_meta(&row.id).await else {
            continue;
        };
        if admitted.len() == MAX_TASKS {
            at_capacity = true;
            break;
        }
        crate::tasks::events::enrich_task_with_session_state(gcx.clone(), &mut meta).await;
        if task.validate().await.is_ok() {
            admitted.insert(row.id, task);
            rows.push(meta);
        }
    }
    if !current_projects(gcx, &roots) {
        return;
    }
    let ids: BTreeSet<_> = admitted.keys().cloned().collect();
    let (previous, generation) = {
        let mut access = gcx.python_tool.task_bus.0.write();
        if access.generation != read_generation {
            return;
        }
        access.task_capacity = at_capacity;
        let old = std::mem::replace(&mut access.tasks, ids.clone());
        (old, access.generation)
    };
    for id in previous.difference(&ids) {
        revoke_task_keys(gcx, id);
    }
    memory_revisions.retain(|id, _| ids.contains(id));
    let list_delta = delta.and_then(|event| visible_delta(event, &rows, listed));
    *listed = ids;
    let snapshot = TaskEventEnvelope {
        seq: delta.map_or_else(
            || {
                gcx.task_events_seq
                    .as_ref()
                    .map_or(0, |seq| seq.load(Ordering::Acquire))
            },
            |event| event.seq,
        ),
        event: TaskEvent::Snapshot {
            tasks: rows.clone(),
        },
    };
    if gcx
        .event_bus
        .publish(
            Partition::Project,
            list_key.clone(),
            &snapshot,
            list_delta.as_ref(),
        )
        .is_err()
    {
        source_error(gcx, &list_key);
    }
    for meta in rows {
        let id = &meta.id;
        if dirty.is_some_and(|ids| !ids.contains(id)) && previous.contains(id) {
            continue;
        }
        let task = &admitted[id];
        let board = task.load_board(gcx).await;
        let (planners, agents) = tokio::join!(
            storage::list_task_trajectories_from_dir(
                gcx.clone(),
                task.dir(),
                "planner",
                None,
                TaskTrajectoryApi,
                true
            ),
            storage::list_task_trajectories_from_dir(
                gcx.clone(),
                task.dir(),
                "agents",
                None,
                TaskTrajectoryApi,
                true
            ),
        );
        let docs = crate::tools::tool_task_documents::project_task_documents(task.dir(), id).await;
        let goal = crate::tasks::goal::projected_goal(task, id).await;
        let current = {
            let access = gcx.python_tool.task_bus.0.read();
            access.generation == generation && access.tasks.contains(id)
        };
        if task.validate().await.is_err() || !current_projects(gcx, &roots) || !current {
            for topic in RESOURCE_TOPICS {
                source_error(gcx, &resource_key(gcx, topic, id));
            }
            continue;
        }
        let board_key = resource_key(gcx, Topic::TaskBoard, id);
        let detail_key = resource_key(gcx, Topic::TaskDetail, id);
        if let Ok(board) = board {
            let board_summary = json!({"rev": board.rev, "cards_count": board.cards.len(), "ready": board.get_ready_cards()});
            publish(gcx, board_key, &board);
            match (planners, agents) {
                (Ok(planner_trajectories), Ok(agent_trajectories)) => publish(
                    gcx,
                    detail_key,
                    &json!({"meta": meta, "board_summary": board_summary, "planner_trajectories": planner_trajectories, "agent_trajectories": agent_trajectories}),
                ),
                _ => source_error(gcx, &detail_key),
            }
        } else {
            source_error(gcx, &board_key);
            source_error(gcx, &detail_key);
        }
        let docs_key = resource_key(gcx, Topic::TaskDocuments, id);
        match docs {
            Ok(docs) => publish(gcx, docs_key, &docs),
            Err(_) => source_error(gcx, &docs_key),
        }
        let revision = memory_revisions.entry(id.clone()).or_default();
        *revision = revision.saturating_add(1);
        publish(
            gcx,
            resource_key(gcx, Topic::TaskMemories, id),
            &json!({"revision": revision}),
        );
        let goal_key = resource_key(gcx, Topic::TaskGoal, id);
        match goal {
            Ok(goal) => publish(gcx, goal_key, &json!({"goal": goal})),
            Err(_) => source_error(gcx, &goal_key),
        }
    }
}

async fn refresh_python(app: &AppState, id: &str) {
    let gcx = &app.gcx;
    let key = chat_key(gcx, Topic::PythonWorkspace, id);
    if crate::chat::trajectories::validate_trajectory_id(id).is_err() {
        return;
    }
    let Some(binding) = app.chat.sessions.1.activity.binding(id) else {
        gcx.event_bus.revoke_key(&key);
        return;
    };
    let old_owner = gcx
        .python_tool
        .task_bus
        .0
        .read()
        .python_owners
        .get(id)
        .cloned();
    if old_owner.is_some_and(|old| old != binding) {
        gcx.event_bus.forget(Partition::Project, &key);
        gcx.python_tool.task_bus.0.write().python_owners.remove(id);
    }
    if !visible_chat(app, id).await {
        gcx.event_bus.revoke_key(&key);
        return;
    }
    match crate::python_tool::workspace_view::bus_view(app, id, &binding).await {
        Ok(view) => {
            if app.chat.sessions.1.activity.binding(id).as_ref() == Some(&binding)
                && visible_chat(app, id).await
            {
                gcx.python_tool
                    .task_bus
                    .0
                    .write()
                    .python_owners
                    .insert(id.into(), binding);
                publish(gcx, key, &view);
            }
        }
        Err(_) => source_error(gcx, &key),
    }
}

async fn visible_chat(app: &AppState, id: &str) -> bool {
    let roots = {
        let access = app.python_tool.task_bus.0.read();
        if !access.ready {
            return false;
        }
        access.project_roots.clone()
    };
    let session = app.chat.sessions.read().await.get(id).cloned();
    match session {
        Some(session) => visible(&*session.lock().await, &roots),
        None => false,
    }
}

async fn refresh_job(app: &AppState, chat: &str, job: &str) {
    let gcx = &app.gcx;
    let key = job_key(gcx, chat, job);
    let Some((status, keys)) = gcx.tool_jobs.bus_status(chat, job) else {
        gcx.event_bus.revoke_key(&key);
        return;
    };
    let roots = gcx.python_tool.task_bus.0.read().project_roots.clone();
    let session = app.chat.sessions.read().await.get(chat).cloned();
    if let Some(session) = session {
        let session = session.lock().await;
        if visible(&session, &roots)
            && worktree_binding_matches(session.thread.worktree.as_ref(), &roots, &keys)
        {
            drop(session);
            publish(gcx, key, &status);
            return;
        }
    }
    gcx.event_bus.revoke_key(&key);
}

fn task_id(event: &TaskEvent) -> Option<&str> {
    match event {
        TaskEvent::TaskCreated {
            task_id, ..
        }
        | TaskEvent::TaskUpdated {
            task_id, ..
        }
        | TaskEvent::TaskDeleted {
            task_id,
        }
        | TaskEvent::BoardChanged {
            task_id, ..
        }
        | TaskEvent::TaskCommentsChanged {
            task_id, ..
        }
        | TaskEvent::TaskDocumentChanged {
            task_id, ..
        }
        | TaskEvent::TaskMemoriesChanged {
            task_id,
        } => Some(task_id),
        _ => None,
    }
}

async fn project(app: AppState) {
    let gcx = &app.gcx;
    let mut shutdown = gcx.event_bus.shutdown_receiver();
    let mut workspace = app.chat.workspace_changed_tx.subscribe();
    let mut topology = app.chat.sessions.1.activity.subscribe_topology();
    let mut tasks = app.chat.task_events_tx.subscribe();
    let mut goals = app.python_tool.task_goal_changes.0.subscribe();
    let mut trajectories = app.chat.trajectory_events_tx.subscribe();
    let mut python = app.python_tool.registry.workspace_changes().0.subscribe();
    let mut job = app.runtime.tool_jobs.subscribe_status();
    let mut memory_revisions = BTreeMap::new();
    let mut python_ids: BTreeSet<String> = BTreeSet::new();
    let mut job_ids: BTreeSet<(String, String)> = BTreeSet::new();
    let mut rebuild = true;
    let mut full_tasks = true;
    let mut full_chats = true;
    let mut full_jobs = true;
    let mut dirty_tasks = BTreeSet::new();
    let mut listed = BTreeSet::new();
    let mut task_delta: Option<TaskEventEnvelope> = None;
    let mut dirty_python: BTreeSet<String> = BTreeSet::new();
    let mut dirty_jobs: BTreeSet<(String, String)> = BTreeSet::new();
    while !gcx.shutdown_flag.load(Ordering::Acquire) && !*shutdown.borrow() {
        if rebuild {
            let raw_roots = crate::files_correction::get_raw_project_dirs(gcx.clone()).await;
            let project_roots = crate::files_correction::project_dirs_for_unscoped_paths(
                &gcx.cache_dir,
                &raw_roots,
            );
            let retargeted = match gcx.documents_state.workspace_folders.lock() {
                Ok(live) if *live != raw_roots => continue,
                Ok(_live) => retarget(
                    &mut gcx.python_tool.task_bus.0.write(),
                    &raw_roots,
                    &project_roots,
                ),
                Err(_) => false,
            };
            if !retargeted {
                let old_tasks = std::mem::take(&mut gcx.python_tool.task_bus.0.write().tasks);
                for id in old_tasks {
                    task_removed(gcx, &id);
                }
                for id in std::mem::take(&mut python_ids) {
                    gcx.event_bus
                        .revoke_key(&chat_key(gcx, Topic::PythonWorkspace, &id));
                }
                for (chat, id) in std::mem::take(&mut job_ids) {
                    gcx.event_bus
                        .revoke_key(&job_key(gcx, &chat, &id));
                }
                memory_revisions.clear();
                listed.clear();
                task_delta = None;
                gcx.event_bus.invalidate(
                    Partition::Project,
                    project_key(gcx, Topic::TasksList),
                    GapReason::EpochChanged,
                );
                let live = gcx.documents_state.workspace_folders.lock();
                if live.as_ref().is_ok_and(|live| **live != raw_roots) {
                    continue;
                }
                *gcx.python_tool.task_bus.0.write() = Access {
                    ready: true,
                    raw_roots,
                    project_roots,
                    tasks: BTreeSet::new(),
                    ..Access::default()
                };
                drop(live);
            }
            full_tasks = true;
            full_chats = true;
            full_jobs = true;
            rebuild = false;
        }
        if full_tasks || !dirty_tasks.is_empty() {
            refresh_tasks(
                &app,
                (!full_tasks).then_some(&dirty_tasks),
                task_delta.as_ref(),
                &mut listed,
                &mut memory_revisions,
            )
            .await;
            full_tasks = false;
            dirty_tasks.clear();
            task_delta = None;
        }
        if full_chats {
            let live: BTreeSet<_> = app
                .chat
                .sessions
                .1
                .activity
                .bindings()
                .into_iter()
                .filter_map(|(id, binding)| (!binding.closed).then_some(id))
                .collect();
            for id in python_ids.difference(&live) {
                forget_chat(gcx, id);
            }
            python_ids.retain(|id| live.contains(id));
            dirty_python.extend(
                live.into_iter()
                    .filter(|id| !python_ids.contains(id))
                    .take(MAX_PYTHON_KEYS - python_ids.len()),
            );
            gcx.python_tool.task_bus.0.write().python_keys = python_ids.clone();
            full_chats = false;
        }
        for id in std::mem::take(&mut dirty_python) {
            if python_ids.len() < MAX_PYTHON_KEYS || python_ids.contains(&id) {
                refresh_python(&app, &id).await;
                if gcx
                    .event_bus
                    .cursor(
                        &Partition::Project,
                        &chat_key(gcx, Topic::PythonWorkspace, &id),
                    )
                    .is_some()
                {
                    python_ids.insert(id.clone());
                    gcx.python_tool.task_bus.0.write().python_keys.insert(id);
                }
            }
        }
        if full_jobs {
            let next: BTreeSet<_> = gcx
                .tool_jobs
                .bus_job_ids()
                .into_iter()
                .take(MAX_JOB_KEYS)
                .collect();
            for (chat, id) in job_ids.difference(&next) {
                gcx.event_bus
                    .revoke_key(&job_key(gcx, chat, id));
            }
            job_ids.retain(|pair| next.contains(pair));
            gcx.python_tool.task_bus.0.write().job_keys = job_ids.clone();
            dirty_jobs.extend(next);
            full_jobs = false;
        }
        for (chat, id) in std::mem::take(&mut dirty_jobs) {
            let key = job_key(gcx, &chat, &id);
            if job_ids.len() < MAX_JOB_KEYS || job_ids.contains(&(chat.clone(), id.clone())) {
                refresh_job(&app, &chat, &id).await;
                if gcx.event_bus.cursor(&Partition::Project, &key).is_some() {
                    job_ids.insert((chat.clone(), id.clone()));
                    gcx.python_tool
                        .task_bus
                        .0
                        .write()
                        .job_keys
                        .insert((chat, id));
                } else {
                    job_ids.remove(&(chat.clone(), id.clone()));
                    gcx.python_tool
                        .task_bus
                        .0
                        .write()
                        .job_keys
                        .remove(&(chat, id));
                }
            }
        }
        tokio::select! {
            biased;
            _ = shutdown.changed() => return,
            result = workspace.recv() => match result { Err(RecvError::Closed) => return, _ => rebuild = true },
            result = topology.changed() => { if result.is_err() { return; } full_chats = true; full_jobs = true; },
            result = tasks.recv() => match result {
                Ok(event) => { if let Some(id) = task_id(&event.event) { dirty_tasks.insert(id.to_owned()); task_delta = Some(event); } },
                Err(RecvError::Lagged(_)) => { gcx.event_bus.invalidate(Partition::Project, project_key(gcx, Topic::TasksList), GapReason::SourceLag); full_tasks = true; },
                Err(RecvError::Closed) => return,
            },
            result = goals.recv() => match result {
                Ok(id) => { dirty_tasks.insert(id); },
                Err(RecvError::Lagged(_)) => full_tasks = true,
                Err(RecvError::Closed) => return,
            },
            result = trajectories.recv() => match result {
                Ok(event) => { if let Some(id) = event.task_id { dirty_tasks.insert(id); } },
                Err(RecvError::Lagged(_)) => full_tasks = true,
                Err(RecvError::Closed) => return,
            },
            result = python.recv() => match result {
                Ok(id) => { dirty_python.insert(id); },
                Err(RecvError::Lagged(_)) => { dirty_python.extend(python_ids.iter().cloned()); full_chats = true; },
                Err(RecvError::Closed) => return,
            },
            result = job.recv() => match result {
                Ok(pair) => { dirty_jobs.insert(pair); },
                Err(RecvError::Lagged(_)) => full_jobs = true,
                Err(RecvError::Closed) => return,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{Body, BoxBody},
        http::{header, Request, StatusCode},
        Router,
    };
    use hyper::body::HttpBody;
    use tokio::sync::{broadcast, Mutex, Notify};
    use tower::ServiceExt;

    async fn fixture() -> (AppState, Router, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        std::sync::Arc::get_mut(&mut gcx)
            .unwrap()
            .cmdline
            .daemon_auth_token = Some("task-bus-login".into());
        *gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![dir.path().canonicalize().unwrap()];
        let app = AppState::from_gcx(gcx).await;
        let router = crate::http::routers::v1::make_v1_router(app.clone()).with_state(app.clone());
        (app, router, dir)
    }

    async fn route(
        router: &Router,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Body,
    ) -> axum::response::Response {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json");
        let req = match token {
            Some(token) => req.header(header::AUTHORIZATION, format!("Bearer {token}")),
            None => req,
        };
        router
            .clone()
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap()
    }

    async fn frame(body: &mut BoxBody) -> serde_json::Value {
        let bytes = tokio::time::timeout(std::time::Duration::from_secs(5), body.data())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        serde_json::from_slice(bytes.strip_prefix(b"data:").unwrap()).unwrap()
    }

    async fn open(router: &Router) -> (BoxBody, serde_json::Value) {
        let response = route(
            router,
            "GET",
            "/event-bus",
            Some("task-bus-login"),
            Body::empty(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body();
        let hello = frame(&mut body).await;
        (body, hello["payload"]["connection_id"].clone())
    }

    async fn control(
        router: &Router,
        connection: &serde_json::Value,
        key: &TopicKey,
        cursor: Option<&serde_json::Value>,
    ) -> StatusCode {
        let mut interest = serde_json::to_value(key).unwrap();
        if let Some(cursor) = cursor {
            interest["cursor"] = cursor.clone();
        }
        let request = json!({"connection_id":connection,"request_id":1,"replace":[interest]});
        route(
            router,
            "POST",
            "/event-bus/control",
            Some("task-bus-login"),
            Body::from(request.to_string()),
        )
        .await
        .status()
    }

    #[tokio::test]
    async fn retained_task_read_never_falls_back_after_same_id_directory_removal() {
        let (app, _router, _dir) = fixture().await;
        let meta = storage::create_task(app.gcx.clone(), "workspace task")
            .await
            .unwrap();
        let task = authorize_explicit_task(&app, &meta.id).await.unwrap();
        let local = task.dir().to_owned();
        let shared = app.gcx.config_dir.join("tasks").join(&meta.id);
        tokio::fs::create_dir_all(&shared).await.unwrap();
        let mut foreign = meta.clone();
        foreign.name = "different namespace".into();
        tokio::fs::write(
            shared.join("meta.yaml"),
            serde_yaml::to_string(&foreign).unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(
            task.task.load_meta(&meta.id).await.unwrap().name,
            "workspace task"
        );
        tokio::fs::rename(&local, local.with_extension("removed"))
            .await
            .unwrap();
        assert_eq!(
            storage::find_task_dir(app.gcx.clone(), &meta.id)
                .await
                .unwrap(),
            shared
        );
        assert!(task.task.load_meta(&meta.id).await.is_err());
        assert_eq!(task.validate(&app).await, Err(ErrorCode::NotFound));
        tokio::fs::create_dir_all(&local).await.unwrap();
        tokio::fs::write(
            local.join("meta.yaml"),
            serde_yaml::to_string(&foreign).unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(task.validate(&app).await, Err(ErrorCode::NotFound));
        assert!(task.task.load_meta(&meta.id).await.is_err());
    }

    #[tokio::test]
    async fn malformed_goal_clears_the_previous_cached_snapshot() {
        let (app, _router, _dir) = fixture().await;
        let gcx = &app.gcx;
        let raw_roots = crate::files_correction::get_raw_project_dirs(gcx.clone()).await;
        *gcx.python_tool.task_bus.0.write() = Access {
            ready: true,
            project_roots: crate::files_correction::project_dirs_for_unscoped_paths(
                &gcx.cache_dir,
                &raw_roots,
            ),
            raw_roots,
            ..Access::default()
        };
        let task = storage::create_task(gcx.clone(), "goal fixture")
            .await
            .unwrap();
        let key = resource_key(gcx, Topic::TaskGoal, &task.id);
        let mut listed = BTreeSet::new();
        let mut memories = BTreeMap::new();
        refresh_tasks(&app, None, None, &mut listed, &mut memories).await;
        let cursor = gcx.event_bus.cursor(&Partition::Project, &key).unwrap();
        let dir = storage::find_task_dir(gcx.clone(), &task.id).await.unwrap();
        tokio::fs::write(dir.join("goal.json"), "not valid JSON")
            .await
            .unwrap();
        refresh_tasks(&app, None, None, &mut listed, &mut memories).await;
        assert!(gcx.event_bus.cursor(&Partition::Project, &key).is_none());
        let principal = super::super::hub::Principal::new("cache-test".into());
        let mut conn = gcx
            .event_bus
            .open(principal.clone(), super::super::identity(gcx))
            .unwrap();
        let hello = serde_json::to_value(conn.next().await.unwrap()).unwrap();
        let request = serde_json::from_value(json!({
            "connection_id": hello["payload"]["connection_id"],
            "request_id": 1,
            "replace": [{"topic": key.topic, "scope": key.scope, "cursor": &cursor}],
        }))
        .unwrap();
        gcx.event_bus
            .commit(&principal, request, |_| Ok(Partition::Project))
            .unwrap();
        assert_eq!(
            serde_json::to_value(conn.next().await.unwrap()).unwrap()["type"],
            "subscription_ack"
        );
        let gap = serde_json::to_value(conn.next().await.unwrap()).unwrap();
        assert_eq!(gap["type"], "gap");
        assert_ne!(gap["epoch"], cursor.epoch);
        let data = serde_json::to_value(conn.next().await.unwrap()).unwrap();
        assert_eq!(data["type"], "unavailable");
        assert_eq!(data["epoch"], gap["epoch"]);
    }

    #[tokio::test]
    async fn retired_state_reads_and_explicit_artifacts_require_the_right_login() {
        let (_app, router, _dir) = fixture().await;
        for (path, expected) in [
            ("/tasks", StatusCode::METHOD_NOT_ALLOWED),
            ("/tasks/task", StatusCode::METHOD_NOT_ALLOWED),
            ("/tasks/task/board", StatusCode::METHOD_NOT_ALLOWED),
            ("/tasks/task/board/ready", StatusCode::NOT_FOUND),
            ("/tasks/task/goal", StatusCode::NOT_FOUND),
            (
                "/tasks/task/planner-instructions",
                StatusCode::METHOD_NOT_ALLOWED,
            ),
            ("/tasks/task/trajectories/planner", StatusCode::NOT_FOUND),
            ("/task/task/documents", StatusCode::METHOD_NOT_ALLOWED),
            ("/chats/chat/tool-jobs/job", StatusCode::NOT_FOUND),
            ("/python/workspace?chat_id=chat", StatusCode::NOT_FOUND),
        ] {
            assert_eq!(
                route(&router, "GET", path, Some("task-bus-login"), Body::empty())
                    .await
                    .status(),
                expected,
                "{path}"
            );
        }
        for (method, path) in [
            ("GET", "/chats/chat/tool-jobs/job/result"),
            ("POST", "/chats/chat/tool-jobs/job/cancel"),
            ("GET", "/task/task/documents/doc"),
            ("GET", "/task/task/documents/doc/history"),
            ("GET", "/task/task/memories"),
            ("GET", "/task/task/memories/facets"),
        ] {
            for token in [None, Some("wrong-login")] {
                assert_eq!(
                    route(&router, method, path, token, Body::empty())
                        .await
                        .status(),
                    StatusCode::FORBIDDEN,
                    "{path}"
                );
            }
            assert_eq!(
                route(&router, method, path, Some("task-bus-login"), Body::empty())
                    .await
                    .status(),
                StatusCode::NOT_FOUND,
                "{path}"
            );
        }
    }

    #[tokio::test]
    async fn producer_delivers_only_the_bound_job_and_revokes_live_and_replay() {
        let (app, router, dir) = fixture().await;
        let mut session = crate::chat::types::ChatSession::new("first".into());
        session.work_project_root = Some(dir.path().canonicalize().unwrap());
        app.chat
            .sessions
            .write()
            .await
            .insert("first".into(), std::sync::Arc::new(Mutex::new(session)));
        let mut session = crate::chat::types::ChatSession::new("second".into());
        session.work_project_root = Some(dir.path().canonicalize().unwrap());
        app.chat
            .sessions
            .write()
            .await
            .insert("second".into(), std::sync::Arc::new(Mutex::new(session)));
        let gcx = &app.gcx;
        let signal = std::sync::Arc::new(Notify::new());
        let release = signal.clone();
        let receipt = app
            .runtime
            .tool_jobs
            .submit_background(
                crate::tool_jobs::JobBinding {
                    scoped_authorization: None,
                    scope_keys: vec![],
                    chat_id: "first".into(),
                    tool_call_id: "call".into(),
                    tool_name: "test".into(),
                    model: "fixture-model".into(),
                    turn_id: "turn".into(),
                },
                move |_| async move {
                    release.notified().await;
                    (
                        crate::tool_jobs::JobStatus::Succeeded,
                        crate::tool_jobs::JobResult {
                            had_corrections: false,
                            messages: vec![],
                            context_files: vec![],
                        },
                    )
                },
            )
            .await
            .unwrap();
        let mut changed = app.runtime.tool_jobs.subscribe_status();
        let key = job_key(gcx, "first", &receipt.job_id);
        *gcx.python_tool.task_bus.0.write() = Access {
            ready: true,
            raw_roots: vec![dir.path().canonicalize().unwrap()],
            project_roots: vec![dir.path().canonicalize().unwrap()],
            tasks: BTreeSet::new(),
            ..Access::default()
        };
        let weak = std::sync::Arc::downgrade(gcx);
        gcx.event_bus.set_key_delivery_guard(move |key| {
            weak.upgrade()
                .is_some_and(|gcx| authorize_gcx(&gcx, key).is_ok())
        });
        refresh_job(&app, "first", &receipt.job_id).await;
        let (_foreign_body, foreign) = open(&router).await;
        assert_eq!(
            control(
                &router,
                &foreign,
                &job_key(gcx, "second", &receipt.job_id),
                None
            )
            .await,
            StatusCode::NOT_FOUND
        );
        let (mut body, connection) = open(&router).await;
        assert_eq!(
            control(&router, &connection, &key, None).await,
            StatusCode::OK
        );
        assert_eq!(frame(&mut body).await["type"], "subscription_ack");
        let initial = frame(&mut body).await;
        assert_eq!(initial["payload"]["status"], "running");
        assert_eq!(initial["payload"].as_object().unwrap().len(), 8);
        assert!(initial["payload"].get("result").is_none());
        signal.notify_one();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(5), changed.recv())
                .await
                .unwrap(),
            Ok(("first".into(), receipt.job_id.clone()))
        );
        refresh_job(&app, "first", &receipt.job_id).await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().join("foreign")];
        let denied = frame(&mut body).await;
        assert_eq!(denied["type"], "topic_error");
        assert_eq!(denied["payload"]["code"], "unauthorized");
        let (_resume_body, resume) = open(&router).await;
        let cursor = json!({"epoch":initial["epoch"],"seq":initial["seq"]});
        assert_eq!(
            control(&router, &resume, &key, Some(&cursor)).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert!(!matches!(
            changed.try_recv(),
            Err(broadcast::error::TryRecvError::Lagged(_))
        ));
        app.runtime.tool_jobs.shutdown().await;
    }

    async fn settle(mut ready: impl FnMut() -> bool) {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while !ready() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the task bus did not settle");
    }

    async fn next_record(conn: &mut super::super::hub::Connection) -> serde_json::Value {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                let record = conn.next().await.expect("the event-bus connection closed");
                let record = serde_json::to_value(record).unwrap();
                if record["type"] != "heartbeat" {
                    return record;
                }
            }
        })
        .await
        .expect("no event-bus record arrived")
    }

    async fn subscribe(
        gcx: &GlobalContext,
        keys: &[&TopicKey],
    ) -> (
        super::super::hub::Connection,
        String,
        Vec<serde_json::Value>,
    ) {
        let principal = super::super::hub::Principal::new("task-roots".into());
        let mut conn = gcx
            .event_bus
            .open(principal.clone(), super::super::identity(gcx))
            .unwrap();
        let hello = next_record(&mut conn).await;
        let connection = hello["payload"]["connection_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let replace: Vec<_> = keys
            .iter()
            .map(|key| json!({"topic": key.topic, "scope": key.scope}))
            .collect();
        let request = serde_json::from_value(
            json!({"connection_id": connection, "request_id": 1, "replace": replace}),
        )
        .unwrap();
        gcx.event_bus
            .commit(&principal, request, |_| Ok(Partition::Project))
            .unwrap();
        assert_eq!(next_record(&mut conn).await["type"], "subscription_ack");
        let mut snapshots = Vec::new();
        for _ in keys {
            let snapshot = next_record(&mut conn).await;
            assert_eq!(snapshot["type"], "snapshot", "{snapshot}");
            snapshots.push(snapshot);
        }
        (conn, connection, snapshots)
    }

    async fn memories_revision(conn: &mut super::super::hub::Connection) -> u64 {
        let record = next_record(conn).await;
        assert_eq!(record["type"], "snapshot", "{record}");
        assert_eq!(record["topic"], "task.memories", "{record}");
        record["payload"]["revision"].as_u64().unwrap()
    }

    async fn source_repo_fixture() -> (AppState, tempfile::TempDir, PathBuf, String) {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        std::fs::create_dir(&source).unwrap();
        for args in [
            &["init", "-b", "main"][..],
            &["config", "core.hooksPath", ".git/no-hooks"],
            &["config", "commit.gpgsign", "false"],
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "--allow-empty",
                "-m",
                "initial",
            ],
        ] {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(&source)
                .status()
                .unwrap();
            assert!(status.success());
        }
        let source = source.canonicalize().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![source.clone()];
        let app = AppState::from_gcx(gcx.clone()).await;
        let task = storage::create_task(gcx, "worktree roots").await.unwrap();
        (app, dir, source, task.id)
    }

    async fn create_worktree(gcx: &std::sync::Arc<GlobalContext>, source: &Path) -> PathBuf {
        let service = refact_worktrees::service::WorktreeService::new_async(
            gcx.cache_dir.clone(),
            source.to_path_buf(),
        )
        .await
        .unwrap();
        service
            .create_worktree(refact_worktrees::types::CreateWorktreeRequest {
                kind: Some("chat".into()),
                ..Default::default()
            })
            .await
            .unwrap()
            .worktree
            .meta
            .root
    }

    async fn add_worktree_root(gcx: &std::sync::Arc<GlobalContext>, source: &Path) {
        let worktree = create_worktree(gcx, source).await;
        assert!(crate::privacy::change_workspace_roots(gcx, |folders| {
            crate::workspace_roots::add_workspace_root_to_set(folders, worktree.clone())
        })
        .await
        .unwrap());
    }

    async fn set_roots(gcx: &std::sync::Arc<GlobalContext>, roots: Vec<PathBuf>) {
        assert!(crate::privacy::change_workspace_roots(gcx, |folders| {
            *folders = roots.clone();
            true
        })
        .await
        .unwrap());
    }

    #[tokio::test]
    async fn adding_a_registered_worktree_root_keeps_task_subscriptions() {
        let (app, _dir, source, task) = source_repo_fixture().await;
        let gcx = &app.gcx;
        start(app.clone());
        let board = resource_key(gcx, Topic::TaskBoard, &task);
        let memories = resource_key(gcx, Topic::TaskMemories, &task);
        settle(|| {
            gcx.event_bus
                .cursor(&Partition::Project, &memories)
                .is_some()
        })
        .await;
        let (mut conn, connection, snapshots) = subscribe(gcx, &[&board, &memories]).await;
        let mut revision = snapshots
            .iter()
            .find(|record| record["topic"] == "task.memories")
            .and_then(|record| record["payload"]["revision"].as_u64())
            .unwrap();
        let published = gcx.event_bus.cursor(&Partition::Project, &memories);
        app.python_tool
            .task_goal_changes
            .0
            .send(task.clone())
            .unwrap();
        settle(|| gcx.event_bus.cursor(&Partition::Project, &memories) != published).await;

        add_worktree_root(gcx, &source).await;
        assert_eq!(authorizes(&app, &board), Ok(()));
        let queued = memories_revision(&mut conn).await;
        assert!(queued > revision);
        revision = queued;
        app.python_tool
            .task_goal_changes
            .0
            .send(task.clone())
            .unwrap();
        let refreshed = memories_revision(&mut conn).await;
        assert!(refreshed > revision);
        revision = refreshed;

        crate::files_in_workspace::notify_workspace_changed(gcx);
        assert!(memories_revision(&mut conn).await > revision);
        assert_eq!(authorizes(&app, &board), Ok(()));
        let current = gcx.event_bus.current_keys(&connection);
        assert!(current.contains(&board) && current.contains(&memories));
    }

    #[tokio::test]
    async fn a_refresh_in_flight_across_a_worktree_root_change_still_publishes() {
        let (app, _dir, source, task) = source_repo_fixture().await;
        let gcx = &app.gcx;
        let raw_roots = crate::files_correction::get_raw_project_dirs(gcx.clone()).await;
        *gcx.python_tool.task_bus.0.write() = Access {
            ready: true,
            project_roots: crate::files_correction::project_dirs_for_unscoped_paths(
                &gcx.cache_dir,
                &raw_roots,
            ),
            raw_roots,
            ..Access::default()
        };
        let board = resource_key(gcx, Topic::TaskBoard, &task);
        let memories = resource_key(gcx, Topic::TaskMemories, &task);
        let mut listed = BTreeSet::new();
        let mut revisions = BTreeMap::new();
        refresh_tasks(&app, None, None, &mut listed, &mut revisions).await;
        let published = gcx.event_bus.cursor(&Partition::Project, &memories);
        assert!(published.is_some());

        let mut refresh = Box::pin(refresh_tasks(&app, None, None, &mut listed, &mut revisions));
        tokio::select! {
            biased;
            _ = &mut refresh => panic!("the refresh finished before the root change"),
            _ = std::future::ready(()) => {}
        }
        add_worktree_root(gcx, &source).await;
        refresh.await;
        assert!(gcx.event_bus.cursor(&Partition::Project, &memories) != published);
        assert!(gcx.event_bus.cursor(&Partition::Project, &board).is_some());
    }

    async fn assert_departure_and_return_reset_task_access(return_with_worktree: bool) {
        let (app, dir, source, task) = source_repo_fixture().await;
        let gcx = &app.gcx;
        let mut returned = vec![source.clone()];
        if return_with_worktree {
            returned.push(create_worktree(gcx, &source).await);
        }
        start(app.clone());
        let board = resource_key(gcx, Topic::TaskBoard, &task);
        let memories = resource_key(gcx, Topic::TaskMemories, &task);
        settle(|| {
            gcx.event_bus
                .cursor(&Partition::Project, &memories)
                .is_some()
        })
        .await;
        let (mut conn, connection, _) = subscribe(gcx, &[&board, &memories]).await;
        let other = dir.path().join("other");
        std::fs::create_dir(&other).unwrap();
        set_roots(gcx, vec![other.canonicalize().unwrap()]).await;
        set_roots(gcx, returned).await;
        assert_eq!(authorizes(&app, &board), Err(ErrorCode::Unavailable));
        assert!(!workspace_valid(gcx));
        let roots = gcx.python_tool.task_bus.0.read().project_roots.clone();
        assert!(!current_projects(gcx, &roots));

        crate::files_in_workspace::notify_workspace_changed(gcx);
        let revoked = next_record(&mut conn).await;
        assert_eq!(revoked["type"], "topic_error", "{revoked}");
        assert_eq!(revoked["payload"]["code"], "revoked", "{revoked}");
        assert!(!gcx.event_bus.current_keys(&connection).contains(&board));
        settle(|| authorizes(&app, &board) == Ok(())).await;
    }

    #[tokio::test]
    async fn returning_to_the_same_roots_after_leaving_resets_task_access() {
        assert_departure_and_return_reset_task_access(false).await;
    }

    #[tokio::test]
    async fn returning_through_a_worktree_after_leaving_resets_task_access() {
        assert_departure_and_return_reset_task_access(true).await;
    }

    #[tokio::test]
    async fn leaving_the_task_project_revokes_task_subscriptions() {
        let (app, _router, dir) = fixture().await;
        let gcx = &app.gcx;
        let task = storage::create_task(gcx.clone(), "left project")
            .await
            .unwrap();
        start(app.clone());
        let board = resource_key(gcx, Topic::TaskBoard, &task.id);
        settle(|| gcx.event_bus.cursor(&Partition::Project, &board).is_some()).await;
        let (mut conn, connection, _) = subscribe(gcx, &[&board]).await;
        let other = dir.path().join("other");
        std::fs::create_dir(&other).unwrap();
        set_roots(gcx, vec![other.canonicalize().unwrap()]).await;
        assert_eq!(authorizes(&app, &board), Err(ErrorCode::Unavailable));

        crate::files_in_workspace::notify_workspace_changed(gcx);
        let revoked = next_record(&mut conn).await;
        assert_eq!(revoked["type"], "topic_error", "{revoked}");
        assert_eq!(revoked["payload"]["code"], "revoked", "{revoked}");
        assert!(!gcx.event_bus.current_keys(&connection).contains(&board));
        settle(|| authorizes(&app, &board) == Err(ErrorCode::NotFound)).await;
    }
}
