use std::path::Path;
use std::sync::Arc;

use crate::app_state::AppState;
use crate::chat::types::{ChatSession, ThreadParams};
use crate::global_context::GlobalContext;
use super::types::TaskBoard;

#[cfg(any(test, feature = "test-support"))]
tokio::task_local! {
    pub static REBIND_FAILURE: bool;
    pub static OWNER_REPAIR_SELECTED: (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
}

pub(crate) fn current_planner_chat_id(board: &TaskBoard) -> Option<String> {
    board
        .owner_chat_id
        .clone()
        .filter(|owner| !owner.trim().is_empty())
}

fn is_standalone_planner(id: &str, meta: &crate::chat::types::TaskMeta) -> bool {
    meta.role == "planner"
        && meta.agent_id.is_none()
        && meta.card_id.is_none()
        && meta
            .planner_chat_id
            .as_deref()
            .is_none_or(|planner| planner == id)
}

fn is_legacy_planner_origin(mode: &str, link: Option<&str>, has_parent: bool) -> bool {
    let mode = crate::yaml_configs::customization_registry::map_legacy_mode_to_id(mode);
    !matches!(mode, "" | "task_agent")
        && match link {
            None => !has_parent,
            Some("handoff" | "mode_transition" | "branch") => mode == "task_planner",
            _ => false,
        }
}

pub(crate) fn is_legacy_owner_candidate(id: &str, thread: &ThreadParams) -> bool {
    thread
        .task_meta
        .as_ref()
        .is_some_and(|meta| is_standalone_planner(id, meta))
        && thread.buddy_meta.is_none()
        && is_legacy_planner_origin(
            &thread.mode,
            thread.link_type.as_deref(),
            thread.parent_id.is_some(),
        )
}

pub fn is_saved_legacy_owner_candidate(
    id: &str,
    saved: &crate::chat::trajectories::LoadedTrajectory,
) -> bool {
    !saved.initial_planner_creation && is_legacy_owner_candidate(id, &saved.thread)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PlannerOwnerState {
    Unowned,
    Available,
    Missing,
    Invalid,
}

fn recovery_target_record(task_dir: &Path, chat_id: &str) -> std::path::PathBuf {
    task_dir.join(format!(".planner-recovery-{chat_id}"))
}

pub(super) async fn record_recovery_target(task_dir: &Path, chat_id: &str) -> Result<(), String> {
    crate::file_activity::write_file_durably(
        &recovery_target_record(task_dir, chat_id),
        chat_id.as_bytes(),
        crate::file_activity::ReplaceMode::CreateNew,
    )
    .await
    .map(|_| ())
}

pub async fn revoke_recovery_target(task_dir: &Path, chat_id: &str) -> Result<(), String> {
    match tokio::fs::remove_file(recovery_target_record(task_dir, chat_id)).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

pub async fn is_recovery_target(
    gcx: &Arc<GlobalContext>,
    task_dir: &Path,
    task_id: &str,
    chat_id: &str,
) -> Result<bool, String> {
    if saved_task_planner_state(task_dir, task_id, chat_id, true).await?
        != PlannerOwnerState::Available
    {
        return Ok(false);
    }
    let live = live_task_planner(gcx, task_dir, task_id, chat_id)?;
    if live == Some(false) {
        return Ok(false);
    }
    let path = recovery_target_record(task_dir, chat_id);
    match tokio::fs::symlink_metadata(&path).await {
        Ok(meta) if meta.is_file() => super::storage::require_regular_task_file(&path).await?,
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.to_string()),
    }
    Ok(tokio::fs::read(&path).await.map_err(|e| e.to_string())? == chat_id.as_bytes())
}

pub async fn saved_task_planner_state(
    task_dir: &Path,
    task_id: &str,
    chat_id: &str,
    require_planner_mode: bool,
) -> Result<PlannerOwnerState, String> {
    use PlannerOwnerState::*;
    if crate::chat::trajectories::validate_trajectory_id(chat_id).is_err() {
        return Ok(Invalid);
    }
    let planner_dir = task_dir.join("trajectories/planner");
    for dir in [task_dir.join("trajectories"), planner_dir.clone()] {
        match tokio::fs::symlink_metadata(&dir).await {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Ok(Invalid),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Missing),
            Err(error) => return Err(error.to_string()),
        }
    }
    let path = planner_dir.join(format!("{chat_id}.json"));
    match tokio::fs::symlink_metadata(&path).await {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Ok(Invalid),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Missing),
        Err(error) => return Err(error.to_string()),
    }
    super::storage::require_regular_task_file(&path).await?;
    let bytes = tokio::fs::read(&path)
        .await
        .map_err(|error| error.to_string())?;
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return Ok(Invalid);
    };
    if !is_saved_planner_identity(&value, task_id, chat_id, require_planner_mode) {
        return Ok(Invalid);
    }
    let messages = value
        .as_object_mut()
        .and_then(|root| root.remove("messages"));
    let Some(messages) = messages.filter(serde_json::Value::is_array) else {
        return Ok(Invalid);
    };
    let valid = tokio::task::spawn_blocking(move || {
        crate::chat::trajectories::parse_stored_messages(messages).is_ok()
    })
    .await
    .map_err(|error| error.to_string())?;
    Ok(if valid { Available } else { Invalid })
}

pub fn is_saved_planner_identity(
    value: &serde_json::Value,
    task_id: &str,
    chat_id: &str,
    require_planner_mode: bool,
) -> bool {
    let mode = value["mode"].as_str().unwrap_or("agent");
    value["id"].as_str() == Some(chat_id)
        && value["buddy_meta"].is_null()
        && is_legacy_planner_origin(
            mode,
            value["link_type"].as_str(),
            !value["parent_id"].is_null(),
        )
        && (!require_planner_mode
            || crate::yaml_configs::customization_registry::map_legacy_mode_to_id(mode)
                == "task_planner")
        && serde_json::from_value::<crate::chat::types::TaskMeta>(value["task_meta"].clone())
            .is_ok_and(|meta| meta.task_id == task_id && is_standalone_planner(chat_id, &meta))
}

pub async fn planner_owner_state(
    gcx: &Arc<GlobalContext>,
    task_dir: &Path,
    task_id: &str,
    board: &TaskBoard,
) -> Result<PlannerOwnerState, String> {
    use PlannerOwnerState::*;
    let Some(owner) = &board.owner_chat_id else {
        return Ok(Unowned);
    };
    let saved = saved_task_planner_state(task_dir, task_id, owner, false).await?;
    if saved == Available {
        return Ok(Available);
    }
    if let Some(live) = live_task_planner(gcx, task_dir, task_id, owner)? {
        return Ok(if live { Available } else { Invalid });
    }
    if saved == Missing
        && crate::chat::trajectories::find_trajectory_path(gcx.clone(), owner)
            .await
            .is_some()
    {
        return Ok(Invalid);
    }
    Ok(saved)
}

fn live_task_planner(
    gcx: &Arc<GlobalContext>,
    task_dir: &Path,
    task_id: &str,
    chat_id: &str,
) -> Result<Option<bool>, String> {
    let session_arc = gcx
        .chat_sessions
        .try_read()
        .map_err(|_| "Session registry is busy; retry recovery")?
        .get(chat_id)
        .cloned();
    if let Some(session_arc) = session_arc {
        let session = session_arc
            .try_lock()
            .map_err(|_| "Planner session is busy; retry recovery")?;
        return Ok(Some(
            !session.closed
                && !session
                    .closed_flag
                    .load(std::sync::atomic::Ordering::Acquire)
                && session.chat_id == chat_id
                && is_legacy_owner_candidate(chat_id, &session.thread)
                && session
                    .thread
                    .task_meta
                    .as_ref()
                    .is_some_and(|meta| meta.task_id == task_id)
                && crate::coordination::scope::session_source_root(&session).is_some_and(|root| {
                    dunce::canonicalize(root)
                        .ok()
                        .is_some_and(|root| root.join(".refact/tasks").join(task_id) == task_dir)
                }),
        ));
    }
    Ok(None)
}

pub fn ensure_planner_deletable(board: &TaskBoard, chat_id: &str) -> Result<(), &'static str> {
    if board.owner_chat_id.as_deref() == Some(chat_id) {
        return Err("The current board owner cannot be deleted. Transfer custody to another planner first, or use operator recovery if the owner is missing or invalid.");
    }
    Ok(())
}

pub(crate) async fn lock_planner_trajectory_deletion(
    gcx: Arc<GlobalContext>,
    file: &Path,
    chat_id: &str,
) -> Result<Option<super::board_lock::BoardLockGuard>, crate::custom_error::ScratchError> {
    let Some((task_id, guard)) = lock_task_planner_trajectory(gcx.clone(), file).await? else {
        return Ok(None);
    };
    let conflict =
        |error| crate::custom_error::ScratchError::new(axum::http::StatusCode::CONFLICT, error);
    super::storage::require_regular_task_file(file)
        .await
        .map_err(conflict)?;
    let board = super::storage::load_board_locked(gcx, &task_id, &guard)
        .await
        .map_err(conflict)?;
    ensure_planner_deletable(&board, chat_id).map_err(|error| conflict(error.into()))?;
    Ok(Some(guard))
}

pub(crate) async fn lock_task_planner_trajectory(
    gcx: Arc<GlobalContext>,
    file: &Path,
) -> Result<Option<(String, super::board_lock::BoardLockGuard)>, crate::custom_error::ScratchError>
{
    use crate::custom_error::ScratchError;
    use axum::http::StatusCode;
    let Some((trajectory_dir, task_dir)) = file.parent().and_then(|trajectory_dir| {
        let storage_dir = trajectory_dir.parent()?;
        (matches!(trajectory_dir.file_name()?.to_str()?, "planner" | "linked")
            && storage_dir.file_name()? == "trajectories")
            .then_some((trajectory_dir, storage_dir.parent()?))
    }) else {
        return Ok(None);
    };
    if !task_dir
        .parent()
        .is_some_and(|dir| dir.file_name().is_some_and(|name| name == "tasks"))
    {
        return Ok(None);
    }
    let conflict = |error| ScratchError::new(StatusCode::CONFLICT, error);
    let task_id = task_dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| conflict("Task trajectory has no task identity".into()))?;
    let (dir, guard) = super::storage::locked_task_dir(gcx.clone(), task_id)
        .await
        .map_err(conflict)?;
    let expected = dir
        .join("trajectories")
        .join(trajectory_dir.file_name().unwrap_or_default());
    if dunce::canonicalize(task_dir).ok().as_ref() != Some(&dir)
        || dunce::canonicalize(trajectory_dir).ok().as_ref() != Some(&expected)
    {
        return Err(conflict(
            "Task trajectory changed its storage location".into(),
        ));
    }
    Ok(Some((task_id.to_owned(), guard)))
}

pub(super) async fn has_saved_planner_history(
    planner_dir: &std::path::Path,
    task_id: &str,
) -> Result<bool, String> {
    use crate::chat::trajectories::{INITIAL_PLANNER_CREATION_KEY, PLANNER_BOOTSTRAP_CREATION};
    match tokio::fs::symlink_metadata(planner_dir).await {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err("Unsafe task planner directory".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.to_string()),
    }
    let mut entries = tokio::fs::read_dir(planner_dir)
        .await
        .map_err(|error| error.to_string())?;
    while let Some(entry) = entries.next_entry().await.map_err(|e| e.to_string())? {
        let path = entry.path();
        if entry.file_name() == "index.json"
            || path.extension().is_none_or(|ext| ext != "json")
            || !entry
                .file_type()
                .await
                .map_err(|e| e.to_string())?
                .is_file()
        {
            continue;
        }
        let body = tokio::fs::read(&path).await.map_err(|e| e.to_string())?;
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&body) else {
            return Ok(true);
        };
        let id = value["id"].as_str().unwrap_or_default();
        let mode = value["mode"].as_str().unwrap_or("agent");
        let link = value["link_type"].as_str();
        let creation = value[INITIAL_PLANNER_CREATION_KEY].as_str();
        if path.file_stem().and_then(|stem| stem.to_str()) == Some(id)
            && value["buddy_meta"].is_null()
            && serde_json::from_value::<crate::chat::types::TaskMeta>(value["task_meta"].clone())
                .is_ok_and(|meta| meta.task_id == task_id && is_standalone_planner(id, &meta))
            && creation != Some(PLANNER_BOOTSTRAP_CREATION)
            && is_legacy_planner_origin(mode, link, !value["parent_id"].is_null())
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) async fn repair_owner_on_planner_use(
    app: &AppState,
    session_arc: &Arc<tokio::sync::Mutex<ChatSession>>,
) -> Result<(), String> {
    use crate::chat::{trajectories, trajectory_index};
    let (path, chat_id, meta, source) = {
        let session = session_arc.lock().await;
        let Some(path) = &session.restored_planner_path else {
            return Ok(());
        };
        if session.closed || !is_legacy_owner_candidate(&session.chat_id, &session.thread) {
            return Ok(());
        }
        let Some(source) = crate::coordination::scope::session_source_root(&session) else {
            return Ok(());
        };
        (
            path.clone(),
            session.chat_id.clone(),
            session.thread.task_meta.clone().unwrap(),
            source,
        )
    };
    if super::storage::bound_task_active() || crate::file_activity::current_actor().is_some() {
        return Ok(());
    }
    let gcx = &app.gcx;
    let task = &meta.task_id;
    let binding = super::storage::TaskDirectoryBinding::capture(gcx.clone(), &source, task).await?;
    let board = binding
        .scope(super::storage::load_board(gcx.clone(), task))
        .await?;
    if board.owner_chat_id.is_none() && !board.reviewer_chat_ids.contains(&chat_id) {
        let dir = binding
            .scope(super::storage::find_task_dir(gcx.clone(), task))
            .await?
            .join("trajectories/planner");
        if dunce::canonicalize(&dir).ok().as_ref() != Some(&dir)
            || path != dir.join(format!("{chat_id}.json"))
        {
            return Ok(());
        }
        super::storage::require_regular_task_file(&path).await?;
        let entries = trajectory_index::list_trajectory_entries_with_rollout_shared_for(
            &app.chat.trajectory_index_coordinator,
            &dir,
            None,
            trajectory_index::TrajectoryIndexListingCaller::ChatPathLookup,
        )
        .await?;
        let mut candidates: Vec<_> = entries
            .iter()
            .filter_map(|entry| {
                if trajectories::validate_trajectory_id(&entry.id).is_err()
                    || entry.file_name != format!("{}.json", entry.id)
                    || board.reviewer_chat_ids.contains(&entry.id)
                {
                    return None;
                }
                Some((
                    chrono::DateTime::parse_from_rfc3339(&entry.created_at).ok()?,
                    &entry.id,
                    entry,
                ))
            })
            .collect();
        candidates.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(a.1)));
        for (created, id, entry) in candidates {
            let candidate_path = dir.join(&entry.file_name);
            if super::storage::require_regular_task_file(&candidate_path)
                .await
                .is_err()
            {
                continue;
            }
            let Some(saved) = trajectories::load_trajectory_for_chat(gcx.clone(), id).await else {
                continue;
            };
            if saved.source_path != candidate_path
                || !is_saved_legacy_owner_candidate(id, &saved)
                || !saved
                    .thread
                    .task_meta
                    .as_ref()
                    .is_some_and(|saved_meta| saved_meta.task_id == *task)
            {
                continue;
            }
            if chrono::DateTime::parse_from_rfc3339(&saved.created_at).ok() != Some(created) {
                return Err("Saved planner creation order changed; retry".into());
            }
            #[cfg(any(test, feature = "test-support"))]
            if let Ok((selected, resume)) = OWNER_REPAIR_SELECTED.try_with(Clone::clone) {
                selected.notify_one();
                resume.notified().await;
            }
            binding
                .scope(super::storage::link_ownerless_planner(
                    gcx.clone(),
                    task,
                    &chat_id,
                    || {
                        let sessions = gcx
                            .chat_sessions
                            .try_read()
                            .map_err(|_| "Session registry is busy; retry")?;
                        if !sessions
                            .get(&chat_id)
                            .is_some_and(|current| Arc::ptr_eq(current, session_arc))
                        {
                            return Err("Restored planner session changed; retry".into());
                        }
                        let session = session_arc
                            .try_lock()
                            .map_err(|_| "Planner session is busy; retry")?;
                        if session.closed
                            || session
                                .closed_flag
                                .load(std::sync::atomic::Ordering::Acquire)
                            || session.restored_planner_path.as_ref() != Some(&path)
                            || session.thread.task_meta.as_ref() != Some(&meta)
                            || crate::coordination::scope::session_source_root(&session).as_ref()
                                != Some(&source)
                            || !is_legacy_owner_candidate(&chat_id, &session.thread)
                        {
                            return Err("Restored planner identity changed; retry".into());
                        }
                        Ok(())
                    },
                    &dir,
                    entry,
                ))
                .await?;
            break;
        }
    }
    session_arc.lock().await.restored_planner_path = None;
    Ok(())
}

/// The board-selected worker chat is the durable attempt identity. Hold the
/// same lock used to select its successor through session/writer publication.
/// Terminal history without a successor remains available for inspection.
pub(crate) async fn lock_restored_worker_binding(
    gcx: Arc<GlobalContext>,
    meta: &crate::chat::types::TaskMeta,
    chat_id: &str,
    source_path: Option<&Path>,
    allow_unsaved: bool,
) -> Result<
    (
        super::board_lock::BoardLockGuard,
        crate::chat::types::WorkerRestoreAuthority,
    ),
    WorkerBindingError,
> {
    use WorkerBindingError::Unavailable;
    let card_id = meta
        .card_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .ok_or(WorkerBindingError::InvalidIdentity)?;
    let agent_id = meta
        .agent_id
        .as_deref()
        .ok_or_else(|| Unavailable("worker ID is missing".into()))?;
    for id in [&meta.task_id[..], agent_id, chat_id] {
        super::storage::validate_task_id(id).map_err(Unavailable)?;
    }
    let (dir, guard) = if let Some(path) = source_path {
        // Different visible projects can have the same task ID. The validated
        // trajectory's exact storage path picks the board, not workspace order.
        let tasks_dir = path
            .ancestors()
            .nth(5)
            .ok_or_else(|| Unavailable("invalid worker trajectory path".into()))?;
        let visible = super::storage::get_all_tasks_dirs(gcx.clone()).await;
        if !visible
            .iter()
            .any(|root| dunce::canonicalize(root).ok().as_deref() == Some(tasks_dir))
        {
            return Err(Unavailable(
                "worker trajectory does not belong to a visible task".into(),
            ));
        }
        let dir = tasks_dir.join(&meta.task_id);
        let expected = super::storage::get_task_trajectory_dir(&dir, "agents", Some(agent_id))
            .join(format!("{chat_id}.json"));
        if path != expected {
            return Err(Unavailable(
                "worker trajectory does not belong to its task and agent".into(),
            ));
        }
        match tokio::fs::symlink_metadata(path).await {
            Ok(metadata)
                if metadata.is_file()
                    && !metadata.file_type().is_symlink()
                    && dunce::canonicalize(path)
                        .map_err(|error| Unavailable(error.to_string()))?
                        == expected => {}
            Err(error) if allow_unsaved && error.kind() == std::io::ErrorKind::NotFound => {
                let parent = path.parent().expect("expected worker path has a parent");
                if dunce::canonicalize(parent).map_err(|error| Unavailable(error.to_string()))?
                    != parent
                {
                    return Err(Unavailable(
                        "unsaved worker trajectory has an unsafe parent".into(),
                    ));
                }
            }
            _ => {
                return Err(Unavailable(
                    "worker trajectory backing is unavailable or unsafe".into(),
                ))
            }
        }
        let guard = super::board_lock::acquire_board(&dir)
            .await
            .map_err(Unavailable)?;
        if guard.dir() != dir {
            return Err(Unavailable("worker task directory changed".into()));
        }
        (dir, guard)
    } else {
        super::storage::locked_task_dir(gcx.clone(), &meta.task_id)
            .await
            .map_err(Unavailable)?
    };
    let board = super::storage::PinnedTaskRead::capture(dir)
        .await
        .map_err(Unavailable)?
        .load_board(&gcx)
        .await
        .map_err(Unavailable)?;
    // Only the board's independently recorded attempt identity authenticates
    // displaced history. It grants no execution authority, whatever the card's
    // current owner, claim, or column (or even if the card was later removed).
    let retired = board.retired_workers.get(chat_id);
    if retired.is_some_and(|identity| identity.card_id != card_id || identity.agent_id != agent_id)
    {
        return Err(WorkerBindingError::InvalidIdentity);
    }
    let Some(card) = board.get_card(card_id) else {
        return if retired.is_some() {
            Ok((
                guard,
                crate::chat::types::WorkerRestoreAuthority::RetiredHistorical,
            ))
        } else {
            Err(WorkerBindingError::InvalidIdentity)
        };
    };
    let primary = card.agent_chat_id.as_deref() == Some(chat_id)
        && card.assignee.as_deref() == Some(agent_id);
    let alternate = card.team_members.iter().any(|member| {
        member.agent_chat_id.as_deref() == Some(chat_id)
            && member.agent_id.as_deref() == Some(agent_id)
    }) || card.ab_variants.as_ref().is_some_and(|variants| {
        [&variants.a, &variants.b]
            .iter()
            .any(|variant| variant.chat_id == chat_id && variant.agent_id == agent_id)
            && variants
                .winner
                .as_deref()
                .and_then(|key| variants.variant(key))
                .is_none_or(|winner| winner.chat_id != chat_id)
    });
    let foreign_claim = board
        .card_claim(card_id)
        .is_some_and(|claim| claim.claimant_chat_id != chat_id);
    if !primary && !alternate {
        return if retired.is_some() {
            Ok((
                guard,
                crate::chat::types::WorkerRestoreAuthority::RetiredHistorical,
            ))
        } else {
            Err(WorkerBindingError::InvalidIdentity)
        };
    }
    // A restart rollback can restore the exact prior primary binding. The
    // current board, not its historical index, decides current authority.
    if !alternate && foreign_claim {
        // The source still authenticates, but an in-progress claim fences
        // execution. Don't retire the writer on an uncommitted transfer.
        return Err(WorkerBindingError::Replaced);
    }
    Ok((guard, crate::chat::types::WorkerRestoreAuthority::Current))
}

pub(crate) enum WorkerBindingError {
    Replaced,
    InvalidIdentity,
    Unavailable(String),
}

pub async fn rebind_task_agents(gcx: Arc<GlobalContext>, task_id: &str) -> Result<usize, String> {
    rebind_task_agents_with_status(gcx, task_id)
        .await
        .map(|result| result.rebound)
}

#[derive(Default)]
pub(crate) struct AgentRebindStatus {
    pub(crate) rebound: usize,
    pub(crate) busy: bool,
}

pub(crate) async fn rebind_task_agents_with_status(
    gcx: Arc<GlobalContext>,
    task_id: &str,
) -> Result<AgentRebindStatus, String> {
    #[cfg(any(test, feature = "test-support"))]
    if REBIND_FAILURE.try_with(|fail| *fail).unwrap_or(false) {
        return Err("injected custody reconciliation failure".into());
    }
    let app = AppState::from_gcx(gcx.clone()).await;
    let board = super::storage::load_board(gcx.clone(), task_id).await?;
    let chats = board
        .cards
        .iter()
        .filter(|card| card.column == "doing")
        .flat_map(|card| {
            let mut chats = card.agent_chat_id.iter().cloned().collect::<Vec<_>>();
            chats.extend(
                card.team_members
                    .iter()
                    .filter_map(|member| member.agent_chat_id.clone()),
            );
            if let Some(variants) = &card.ab_variants {
                chats.extend(
                    [&variants.a, &variants.b]
                        .into_iter()
                        .filter(|variant| variant.finish.is_none())
                        .map(|variant| variant.chat_id.clone()),
                );
            }
            chats
        })
        .collect::<std::collections::HashSet<_>>();
    let mut matching = Vec::new();
    for chat in chats {
        let live = gcx.chat_sessions.read().await.get(&chat).cloned();
        if let Some(session) = live {
            matching.push(session);
        } else if let Err(error) =
            crate::chat::trajectories::rebind_persisted_task_agent(gcx.clone(), task_id, &chat)
                .await
        {
            tracing::warn!(%error, "persisted custody reconciliation deferred");
        }
    }
    let mut result = AgentRebindStatus::default();
    if matching.is_empty() {
        return Ok(result);
    }
    let (_, guard) = match super::storage::locked_task_dir(gcx.clone(), task_id).await {
        Ok(locked) => locked,
        Err(error) => {
            tracing::warn!(%error, "live custody reconciliation deferred");
            return Ok(result);
        }
    };
    let board = match super::storage::load_board_locked(gcx.clone(), task_id, &guard).await {
        Ok(board) => board,
        Err(error) => {
            tracing::warn!(%error, "live custody reconciliation deferred");
            return Ok(result);
        }
    };
    let Some(owner) = current_planner_chat_id(&board) else {
        return Ok(result);
    };
    let mut changed_sessions = Vec::new();
    for session_arc in matching {
        let changed = {
            let Ok(mut session) = session_arc.try_lock() else {
                result.busy = true;
                continue;
            };
            let Some(old) = session
                .thread
                .task_meta
                .clone()
                .filter(|meta| meta.role == "agents" && meta.task_id == task_id)
            else {
                continue;
            };
            let Some(bound) = old.planner_chat_id.as_deref() else {
                continue;
            };
            if session.closed || bound == owner || !board.planner_binding_is_current(bound) {
                continue;
            }
            let Some(card) = old
                .card_id
                .as_deref()
                .and_then(|id| board.get_card(id))
                .filter(|card| card.column == "doing")
            else {
                continue;
            };
            let chat = session.chat_id.as_str();
            let bound_card = card.agent_chat_id.as_deref() == Some(chat)
                || card
                    .team_members
                    .iter()
                    .any(|member| member.agent_chat_id.as_deref() == Some(chat))
                || card.ab_variants.as_ref().is_some_and(|variants| {
                    [&variants.a, &variants.b]
                        .iter()
                        .any(|variant| variant.chat_id == chat && variant.finish.is_none())
                });
            if !bound_card {
                continue;
            }
            let mut new = old.clone();
            new.planner_chat_id = Some(owner.clone());
            if let Some(agent_id) = old.agent_id.as_deref() {
                if !app.agent_executions.rebind_config(
                    agent_id,
                    &old,
                    new.clone(),
                    Some(owner.clone()),
                    Some(owner.clone()),
                ) {
                    continue;
                }
            }
            session.apply_custody_rebind(new, Some(owner.clone()), Some(owner.clone()));
            Some((session.chat_id.clone(), bound.to_string(), owner.clone()))
        };
        if let Some((chat, old, owner)) = changed {
            changed_sessions.push((session_arc, chat, old, owner));
        }
    }
    drop(guard);
    result.rebound = changed_sessions.len();
    for (session_arc, chat, old, owner) in changed_sessions {
        if let Err(error) = gcx.agents.rebind_parent(&chat, &old, &owner).await {
            tracing::warn!(%error, "agent registry custody reconciliation deferred");
        }
        if crate::chat::session_runtime::board_execution(&app, &session_arc)
            .await
            .is_ok()
        {
            let mut session = session_arc.lock().await;
            if session.runtime.interruption.take().is_some() {
                if !session.runtime.paused
                    && session.runtime.pause_reasons.is_empty()
                    && session.runtime.state == crate::chat::types::SessionState::Interrupted
                {
                    session.set_runtime_state(crate::chat::types::SessionState::Idle, None);
                }
            }
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::types::SessionState;

    #[tokio::test]
    async fn live_custody_rebind_converges_config_trajectory_and_registry() {
        let (_temp, app, task, chat, session, _) =
            crate::chat::task_agent_monitor::tests::setup_monitor_case(
                "doing",
                SessionState::Generating,
                std::time::Duration::ZERO,
                vec![],
            )
            .await;
        let agent_id = session
            .lock()
            .await
            .thread
            .task_meta
            .as_ref()
            .unwrap()
            .agent_id
            .clone()
            .unwrap();
        let (record, _, _) = app
            .agents
            .create_with_id(
                crate::agents::types::CreateAgentRequest {
                    parent_chat_id: "planner-test".into(),
                    parent_root_chat_id: Some("planner-test".into()),
                    parent_tool_call_id: None,
                    kind: crate::agents::types::BgAgentKind::Subagent,
                    config_name: "subagent".into(),
                    title: "custody".into(),
                    prompt: "test".into(),
                    target_files: vec![],
                    model: "test".into(),
                    model_type: None,
                    goal_summary: None,
                    plan_present: false,
                    worktree_id: None,
                    worktree_branch: None,
                },
                agent_id,
            )
            .await
            .unwrap();
        app.agents
            .mark_running(&record.agent_id, chat.clone())
            .await
            .unwrap();
        let mut config = crate::subchat::test_support::minimal_config(&chat, "planner-test");
        {
            let mut live = session.lock().await;
            live.work_project_root = Some(_temp.path().to_path_buf());
            let meta = live.thread.task_meta.as_mut().unwrap();
            meta.agent_id = Some(record.agent_id.clone());
            config.task_meta = Some(meta.clone());
            live.thread.parent_id = config.parent_id.clone();
            live.thread.root_chat_id = config.root_chat_id.clone();
        }
        app.agent_executions
            .remember_config(&record.agent_id, config);
        super::super::storage::update_board_atomic(app.gcx.clone(), &task, |board| {
            board.transfer_owner("planner-test", 1);
            board.transfer_owner("successor", 2);
            Ok(())
        })
        .await
        .unwrap();
        {
            let held = session.lock().await;
            let deferred = rebind_task_agents_with_status(app.gcx.clone(), &task)
                .await
                .unwrap();
            assert!(deferred.busy);
            assert_eq!(deferred.rebound, 0);
            assert_eq!(
                held.thread
                    .task_meta
                    .as_ref()
                    .unwrap()
                    .planner_chat_id
                    .as_deref(),
                Some("planner-test")
            );
        }
        let settled = rebind_task_agents_with_status(app.gcx.clone(), &task)
            .await
            .unwrap();
        assert!(!settled.busy);
        assert_eq!(settled.rebound, 1);
        let live = session.lock().await;
        assert_eq!(live.runtime.state, SessionState::Generating);
        assert!(live.runtime.interruption.is_none());
        assert_eq!(
            live.thread
                .task_meta
                .as_ref()
                .unwrap()
                .planner_chat_id
                .as_deref(),
            Some("successor")
        );
        assert_eq!(live.thread.parent_id.as_deref(), Some("successor"));
        drop(live);
        assert_eq!(
            app.agent_executions
                .saved_config(&record.agent_id)
                .unwrap()
                .task_meta
                .unwrap()
                .planner_chat_id
                .as_deref(),
            Some("successor")
        );
        crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;
        let stored = crate::chat::trajectories::load_trajectory_for_chat(app.gcx.clone(), &chat)
            .await
            .unwrap();
        assert_eq!(
            stored.thread.task_meta.unwrap().planner_chat_id.as_deref(),
            Some("successor")
        );
        assert_eq!(
            app.agents
                .get_any(&record.agent_id)
                .await
                .unwrap()
                .parent_chat_id,
            "successor"
        );
        assert_eq!(rebind_task_agents(app.gcx.clone(), &task).await.unwrap(), 0);
    }
}
