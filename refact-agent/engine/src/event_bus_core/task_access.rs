//! The task bus's access cache: which tasks, chats, jobs and Python workspaces the event bus may
//! deliver for the current workspace. Task storage updates it as tasks are created and removed;
//! the task-state topics in refact-server (`event_bus::task_state`) fill and read it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use refact_runtime_api::event_bus::{ErrorCode, Scope, Topic, TopicKey};

use crate::app_state::AppState;
use crate::chat::activity_sessions::ChatBinding;
use crate::global_context::GlobalContext;
use crate::tool_jobs::ScopeKey;

use super::project_id;

/// At most this many tasks are admitted; past it task topics report `Unavailable`.
pub const MAX_TASKS: usize = 256;
/// The per-task resource topics.
pub const RESOURCE_TOPICS: [Topic; 5] = [
    Topic::TaskDetail,
    Topic::TaskBoard,
    Topic::TaskDocuments,
    Topic::TaskMemories,
    Topic::TaskGoal,
];

#[derive(Default)]
pub struct Cache(pub parking_lot::RwLock<Access>);

#[derive(Default)]
pub struct Access {
    pub ready: bool,
    pub raw_roots: Vec<PathBuf>,
    pub project_roots: Vec<PathBuf>,
    pub projects_changed: bool,
    pub tasks: BTreeSet<String>,
    pub generation: u64,
    pub task_capacity: bool,
    pub job_keys: BTreeSet<(String, String)>,
    pub python_keys: BTreeSet<String>,
    pub python_owners: BTreeMap<String, ChatBinding>,
}

/// Whether the task-state topics own `topic` (their keys are authorized against this cache).
pub fn owns(topic: Topic) -> bool {
    RESOURCE_TOPICS.contains(&topic)
        || matches!(
            topic,
            Topic::TasksList | Topic::JobsStatus | Topic::PythonWorkspace
        )
}

pub fn retarget(access: &mut Access, raw_roots: &[PathBuf], project_roots: &[PathBuf]) -> bool {
    if !access.ready || access.projects_changed || access.project_roots != project_roots {
        return false;
    }
    access.raw_roots = raw_roots.to_vec();
    true
}

/// Runs under the workspace-folders lock, as the committed roots replace `before`.
pub fn workspace_roots_committed(
    gcx: &GlobalContext,
    before: &[PathBuf],
    after: &[PathBuf],
    project_roots: &[PathBuf],
) {
    let mut access = gcx.python_tool.task_bus.0.write();
    let followed = access.raw_roots == before && retarget(&mut access, after, project_roots);
    if access.ready && !followed {
        access.projects_changed = true;
    }
}

pub fn resource_key(gcx: &GlobalContext, topic: Topic, id: &str) -> TopicKey {
    TopicKey {
        topic,
        scope: Scope::Project {
            project_id: project_id(gcx).into(),
            chat_id: None,
            resource_id: Some(id.into()),
            variant: None,
        },
    }
}

pub fn task_created(gcx: &GlobalContext, task_dir: &Path, id: &str) {
    let Ok(raw) = gcx.documents_state.workspace_folders.lock() else {
        return;
    };
    let mut access = gcx.python_tool.task_bus.0.write();
    if access.ready
        && *raw == access.raw_roots
        && access
            .project_roots
            .iter()
            .any(|root| task_dir == root.join(".refact/tasks").join(id))
    {
        access.generation = access.generation.saturating_add(1);
        if access.tasks.len() < MAX_TASKS {
            access.tasks.insert(id.to_owned());
        } else {
            access.task_capacity = true;
        }
    }
}

pub fn task_removed(gcx: &GlobalContext, id: &str) {
    {
        let mut access = gcx.python_tool.task_bus.0.write();
        access.generation = access.generation.saturating_add(1);
        access.tasks.remove(id);
    }
    revoke_task_keys(gcx, id);
}

pub fn revoke_task_keys(gcx: &GlobalContext, id: &str) {
    for topic in RESOURCE_TOPICS {
        gcx.event_bus
            .revoke_key(&resource_key(gcx, topic, id));
    }
}

/// Whether `session` is an open chat of the current workspace.
pub fn visible(session: &crate::chat::types::ChatSession, roots: &[PathBuf]) -> bool {
    !session.closed
        && match &session.work_project_root {
            Some(root) => roots.iter().any(|dir| dir == root),
            None => roots.is_empty() && session.thread.task_meta.is_none(),
        }
}

/// Whether a job's worktree scope keys match the chat's worktree binding.
pub fn worktree_binding_matches(
    worktree: Option<&refact_chat_api::WorktreeMeta>,
    roots: &[PathBuf],
    keys: &[ScopeKey],
) -> bool {
    keys.iter().all(|key| match key {
        ScopeKey::Worktree {
            project,
            root,
        } => match worktree {
            Some(worktree) => &worktree.source_workspace_root == project && &worktree.root == root,
            None => project == root && roots.contains(root),
        },
        _ => true,
    })
}

/// Authorizes an explicit read of one tool job of `chat` (the tool-job result and cancel routes).
pub async fn authorize_explicit_job(
    app: &AppState,
    chat: &str,
    job: &str,
) -> Result<(), ErrorCode> {
    let roots = crate::files_correction::get_project_dirs(app.gcx.clone()).await;
    let session = app
        .chat
        .sessions
        .read()
        .await
        .get(chat)
        .cloned()
        .ok_or(ErrorCode::NotFound)?;
    let session = session.lock().await;
    let (_, keys) = app
        .runtime
        .tool_jobs
        .bus_status(chat, job)
        .ok_or(ErrorCode::NotFound)?;
    if visible(&session, &roots)
        && worktree_binding_matches(session.thread.worktree.as_ref(), &roots, &keys)
    {
        Ok(())
    } else {
        Err(ErrorCode::NotFound)
    }
}
