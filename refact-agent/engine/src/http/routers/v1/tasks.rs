use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use axum::extract::Path;
use axum::extract::Query;
use axum::http::{Response, StatusCode};
use axum::response::Json;
use axum::extract::State;
use hyper::Body;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::broadcast;
use chrono::Utc;

use crate::app_state::AppState;
use crate::global_context::GlobalContext;
use crate::custom_error::ScratchError;
use crate::tasks::comments::{self, CreateCardComment};
use crate::tasks::types::{BoardCard, StatusUpdate, TaskBoard, TaskMeta, TaskStatus, TrajectoryInfo};
use crate::chat::trajectories::TrajectoryEvent;
use crate::tasks::events::{TaskEvent, TaskEventEnvelope};
use crate::tasks::storage;
use crate::tools::tool_task_documents::{
    CreateDocumentRequest, TaskDocumentDetail, TaskDocumentHistoryResponse,
    TaskDocumentListResponse, append_task_document_for_api, create_task_document_for_api,
    delete_task_document_for_api, get_task_document_for_api, history_task_document_for_api,
    list_task_documents_for_api, pin_task_document_for_api,
    update_task_document_for_api_with_version, TaskDocumentUpdateError,
};
use crate::tools::tool_task_memory::{
    MemoryKind, MemoryNamespace, TaskMemoriesApiResponse, TaskMemoryArchiveApiResponse,
    TaskMemoryFacetsResponse, TaskMemoryListFilters, TaskMemoryMutationError,
    TaskMemoryPinApiResponse, TaskMemoryTriageApiResponse, archive_task_memory_for_api,
    list_task_memories_for_api, mark_task_memories_triaged_for_api, set_task_memory_pinned_for_api,
    task_memory_facets_for_api,
};

#[derive(Deserialize)]
pub struct CreateTaskRequest {
    pub name: String,
    #[serde(default)]
    pub target_files: Vec<String>,
}

#[derive(Deserialize)]
pub struct TaskMemoriesQuery {
    pub since: Option<String>,
    pub kind: Option<String>,
    pub namespace: Option<String>,
    pub search: Option<String>,
}

#[derive(Deserialize)]
pub struct PinTaskMemoryRequest {
    pub pinned: bool,
}

#[derive(Deserialize)]
pub struct TriageDoneRequest {
    pub cursor: Option<String>,
}

#[derive(Deserialize)]
pub struct UpdateBoardRequest {
    pub rev: u64,
    #[serde(flatten)]
    pub patch: BoardPatch,
}

#[derive(Deserialize)]
pub struct CreateCardCommentRequest {
    pub body: String,
    pub author_role: String,
    #[serde(default)]
    pub author_id: Option<String>,
    #[serde(default)]
    pub reply_to: Option<String>,
}

#[derive(Deserialize)]
pub struct CreateCardCommentByIdRequest {
    pub card_id: String,
    #[serde(flatten)]
    pub comment: CreateCardCommentRequest,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum BoardPatch {
    CreateCard {
        id: String,
        title: String,
        #[serde(default)]
        priority: Option<String>,
        #[serde(default)]
        depends_on: Vec<String>,
        #[serde(default)]
        instructions: String,
        #[serde(default)]
        target_files: Vec<String>,
    },
    UpdateCard {
        id: String,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        priority: Option<String>,
        #[serde(default)]
        depends_on: Option<Vec<String>>,
        #[serde(default)]
        instructions: Option<String>,
        #[serde(default)]
        target_files: Option<Vec<String>>,
    },
    MoveCard {
        id: String,
        column: String,
    },
    AssignAgent {
        card_id: String,
        agent_id: String,
        agent_chat_id: String,
    },
    AddStatusUpdate {
        card_id: String,
        message: String,
    },
    AddComment {
        card_id: String,
        body: String,
        author_role: String,
        author_id: Option<String>,
        reply_to: Option<String>,
    },
    SetFinalReport {
        card_id: String,
        report: String,
    },
    DeleteCard {
        card_id: String,
        #[serde(default)]
        force: Option<bool>,
    },
}

async fn enrich_task_with_session_state(gcx: Arc<GlobalContext>, task: &mut TaskMeta) {
    crate::tasks::events::enrich_task_with_session_state(gcx, task).await;
}

pub async fn list_tasks_with_session_state(
    gcx: Arc<GlobalContext>,
) -> Result<Vec<TaskMeta>, String> {
    let mut tasks = storage::list_tasks(gcx.clone()).await?;
    for task in &mut tasks {
        enrich_task_with_session_state(gcx.clone(), task).await;
    }
    Ok(tasks)
}

pub async fn handle_list_tasks(
    State(app): State<AppState>,
) -> Result<Json<Vec<TaskMeta>>, (StatusCode, String)> {
    let gcx = app.gcx.clone();
    let tasks = list_tasks_with_session_state(gcx)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(tasks))
}

pub async fn handle_create_task(
    State(app): State<AppState>,
    Json(req): Json<CreateTaskRequest>,
) -> Result<Json<TaskMeta>, (StatusCode, String)> {
    let gcx = app.gcx.clone();
    let mut meta = storage::create_task(gcx.clone(), &req.name)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    if !req.target_files.is_empty() {
        let now = Utc::now().to_rfc3339();
        storage::update_board_atomic(gcx.clone(), &meta.id, |board| {
            board.cards.push(BoardCard {
                id: "targets".to_string(),
                title: "Target files".to_string(),
                column: "planned".into(),
                priority: "P1".into(),
                depends_on: vec![],
                instructions: String::new(),
                assignee: None,
                agent_chat_id: None,
                status_updates: vec![],
                comments: vec![],
                final_report: None,
                final_report_structured: None,
                verifier_report: None,
                created_at: now,
                started_at: None,
                last_heartbeat_at: None,
                paused_at: None,
                paused_by: None,
                completed_at: None,
                agent_branch: None,
                agent_worktree: None,
                agent_worktree_name: None,
                base_branch: None,
                base_commit: None,
                ab_variants: None,
                target_files: req.target_files,
                scope_guard_mode: Default::default(),
                team_members: vec![],
                attention: None,
                deliverable: None,
                verification: Vec::new(),
            });
            Ok(())
        })
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
        meta = storage::update_task_stats(gcx.clone(), &meta.id)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    }
    Ok(Json(meta))
}

pub async fn handle_get_task(
    State(app): State<AppState>,
    Path(task_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let gcx = app.gcx.clone();
    let meta = storage::load_task_meta(gcx.clone(), &task_id)
        .await
        .map_err(|e| (StatusCode::NOT_FOUND, e))?;
    let board = storage::load_board(gcx.clone(), &task_id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let ready = board.get_ready_cards();

    Ok(Json(json!({
        "meta": meta,
        "board_summary": {
            "rev": board.rev,
            "cards_count": board.cards.len(),
            "ready": ready,
        }
    })))
}

#[derive(Deserialize, Default)]
pub struct DeleteTaskQuery {
    #[serde(default)]
    pub force: bool,
}

pub async fn handle_delete_task(
    State(app): State<AppState>,
    Path(task_id): Path<String>,
    Query(query): Query<DeleteTaskQuery>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let gcx = app.gcx.clone();
    if !query.force {
        let board = storage::load_board(gcx.clone(), &task_id)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
        let active_card_ids: Vec<String> = board
            .cards
            .iter()
            .filter(|c| {
                c.column == "doing" || c.agent_worktree.is_some() || c.agent_branch.is_some()
            })
            .map(|c| c.id.clone())
            .collect();
        if !active_card_ids.is_empty() {
            return Err((
                StatusCode::CONFLICT,
                format!(
                    "task has active agent cards: {}",
                    active_card_ids.join(", ")
                ),
            ));
        }
    }
    storage::delete_task(gcx, &task_id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(json!({"deleted": true})))
}

pub async fn handle_list_task_memories(
    State(app): State<AppState>,
    Path(task_id): Path<String>,
    Query(query): Query<TaskMemoriesQuery>,
) -> Result<Json<TaskMemoriesApiResponse>, (StatusCode, String)> {
    let since = query
        .since
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .map(crate::tools::tool_task_memory::parse_rfc3339_utc)
        .transpose()
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let kind = query
        .kind
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .map(str::parse::<MemoryKind>)
        .transpose()
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let namespace = query
        .namespace
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .map(str::parse::<MemoryNamespace>)
        .transpose()
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let search = query.search.filter(|value| !value.trim().is_empty());
    let result = list_task_memories_for_api(
        app.gcx.clone(),
        &task_id,
        TaskMemoryListFilters {
            since,
            kind,
            namespace,
            search,
        },
    )
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(result))
}

pub async fn handle_pin_task_memory(
    State(app): State<AppState>,
    Path((task_id, filename)): Path<(String, String)>,
    Json(req): Json<PinTaskMemoryRequest>,
) -> Result<Json<TaskMemoryPinApiResponse>, (StatusCode, String)> {
    let result = set_task_memory_pinned_for_api(app.gcx.clone(), &task_id, &filename, req.pinned)
        .await
        .map_err(map_memory_mutation_error)?;
    Ok(Json(result))
}

pub async fn handle_archive_task_memory(
    State(app): State<AppState>,
    Path((task_id, filename)): Path<(String, String)>,
) -> Result<Json<TaskMemoryArchiveApiResponse>, (StatusCode, String)> {
    let result = archive_task_memory_for_api(app.gcx.clone(), &task_id, &filename)
        .await
        .map_err(map_memory_mutation_error)?;
    Ok(Json(result))
}

fn map_memory_mutation_error(error: TaskMemoryMutationError) -> (StatusCode, String) {
    match error {
        TaskMemoryMutationError::InvalidInput(message) => (StatusCode::BAD_REQUEST, message),
        TaskMemoryMutationError::NotFound(message) => (StatusCode::NOT_FOUND, message),
        TaskMemoryMutationError::Conflict(message) => (StatusCode::CONFLICT, message),
        TaskMemoryMutationError::Other(message) => (StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}

pub async fn handle_task_memories_triage_done(
    State(app): State<AppState>,
    Path(task_id): Path<String>,
    Json(req): Json<TriageDoneRequest>,
) -> Result<Json<TaskMemoryTriageApiResponse>, (StatusCode, String)> {
    let cursor = req
        .cursor
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .map(crate::tools::tool_task_memory::parse_rfc3339_utc)
        .transpose()
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let result = mark_task_memories_triaged_for_api(app.gcx.clone(), &task_id, cursor)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(result))
}

pub async fn handle_task_memory_facets(
    State(app): State<AppState>,
    Path(task_id): Path<String>,
) -> Result<Json<TaskMemoryFacetsResponse>, (StatusCode, String)> {
    let result = task_memory_facets_for_api(app.gcx.clone(), &task_id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(result))
}

pub async fn handle_get_board(
    State(app): State<AppState>,
    Path(task_id): Path<String>,
) -> Result<Json<TaskBoard>, (StatusCode, String)> {
    let gcx = app.gcx.clone();
    let board = storage::load_board(gcx, &task_id)
        .await
        .map_err(|e| (StatusCode::NOT_FOUND, e))?;
    Ok(Json(board))
}

pub async fn handle_create_card_comment(
    State(app): State<AppState>,
    Path((task_id, card_id)): Path<(String, String)>,
    Json(req): Json<CreateCardCommentRequest>,
) -> Result<Json<TaskBoard>, (StatusCode, String)> {
    create_card_comment_for_api(app, task_id, card_id, req).await
}

pub async fn handle_create_card_comment_by_id(
    State(app): State<AppState>,
    Path(task_id): Path<String>,
    Json(req): Json<CreateCardCommentByIdRequest>,
) -> Result<Json<TaskBoard>, (StatusCode, String)> {
    create_card_comment_for_api(app, task_id, req.card_id, req.comment).await
}

async fn create_card_comment_for_api(
    app: AppState,
    task_id: String,
    card_id: String,
    req: CreateCardCommentRequest,
) -> Result<Json<TaskBoard>, (StatusCode, String)> {
    if card_id.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "Card ID cannot be empty".into()));
    }
    let (board, _) = comments::create_card_comment(
        app.gcx.clone(),
        &task_id,
        CreateCardComment {
            card_id,
            body: req.body,
            author_role: req.author_role,
            author_id: req.author_id,
            reply_to: req.reply_to,
        },
    )
    .await
    .map_err(map_patch_board_error)?;
    Ok(Json(board))
}

fn map_patch_board_error(error: String) -> (StatusCode, String) {
    if error.starts_with("Board rev mismatch:") || error.starts_with("active agent card:") {
        return (StatusCode::CONFLICT, error);
    }
    if error.starts_with('{') {
        let envelope: Result<Value, _> = serde_json::from_str(&error);
        match envelope
            .as_ref()
            .ok()
            .and_then(|value| value["code"].as_str())
        {
            Some("dependency_unsatisfied") => return (StatusCode::CONFLICT, error),
            Some("not_found_or_not_visible") => return (StatusCode::NOT_FOUND, error),
            _ => {}
        }
    }
    if error.starts_with("Task not found:")
        || (error.starts_with("Card ") && error.ends_with(" not found"))
        || error == "card not found"
    {
        return (StatusCode::NOT_FOUND, error);
    }
    if error.starts_with("Card ")
        || error.starts_with("Invalid column:")
        || error.starts_with("Invalid priority:")
        || error.starts_with("Dependency cycle includes ")
        || error == "comment body is empty"
        || error == "invalid author_role"
        || error == "reply_to references unknown comment"
    {
        return (StatusCode::BAD_REQUEST, error);
    }
    (StatusCode::INTERNAL_SERVER_ERROR, error)
}

fn validate_card_priority(priority: &str) -> Result<(), String> {
    match priority {
        "P0" | "P1" | "P2" => Ok(()),
        _ => Err(format!(
            "Invalid priority: {priority:?}; expected P0, P1, or P2"
        )),
    }
}

pub async fn handle_patch_board(
    State(app): State<AppState>,
    Path(task_id): Path<String>,
    Json(req): Json<UpdateBoardRequest>,
) -> Result<Json<TaskBoard>, (StatusCode, String)> {
    let gcx = app.gcx.clone();
    let expected_rev = req.rev;
    let patch = req.patch;
    let comment_card_id = match &patch {
        BoardPatch::AddComment {
            card_id, ..
        } => Some(card_id.clone()),
        _ => None,
    };
    let now = Utc::now().to_rfc3339();

    let update_result = storage::update_board_atomic(gcx.clone(), &task_id, move |board| {
        if board.rev != expected_rev {
            let conflict = storage::BoardConflict {
                expected: expected_rev,
                actual: board.rev,
            };
            return Err(conflict.message());
        }

        match patch {
            BoardPatch::CreateCard {
                id,
                title,
                priority,
                depends_on,
                instructions,
                target_files,
            } => {
                if board.cards.iter().any(|c| c.id == id) {
                    return Err(format!("Card {} already exists", id));
                }
                let priority = priority.unwrap_or_else(|| "P1".into());
                validate_card_priority(&priority)?;
                board.cards.push(BoardCard {
                    id,
                    title,
                    column: "planned".into(),
                    priority,
                    depends_on,
                    instructions,
                    assignee: None,
                    agent_chat_id: None,
                    status_updates: vec![],
                    comments: vec![],
                    final_report: None,
                    final_report_structured: None,
                    verifier_report: None,
                    created_at: now.clone(),
                    started_at: None,
                    last_heartbeat_at: None,
                    paused_at: None,
                    paused_by: None,
                    completed_at: None,
                    agent_branch: None,
                    agent_worktree: None,
                    agent_worktree_name: None,
                    base_branch: None,
                    base_commit: None,
                    ab_variants: None,
                    target_files,
                    scope_guard_mode: Default::default(),
                    team_members: vec![],
                    attention: None,
                    deliverable: None,
                    verification: Vec::new(),
                });
            }
            BoardPatch::UpdateCard {
                id,
                title,
                priority,
                depends_on,
                instructions,
                target_files,
            } => {
                let card = board
                    .get_card_mut(&id)
                    .ok_or_else(|| format!("Card {} not found", id))?;
                if let Some(p) = &priority {
                    validate_card_priority(p)?;
                }
                if let Some(t) = title {
                    card.title = t;
                }
                if let Some(p) = priority {
                    card.priority = p;
                }
                if let Some(d) = depends_on {
                    card.depends_on = d;
                }
                if let Some(i) = instructions {
                    card.instructions = i;
                }
                if let Some(files) = target_files {
                    card.target_files = files;
                }
            }
            BoardPatch::MoveCard {
                id,
                column,
            } => {
                let valid_columns = ["planned", "doing", "done", "failed", "regressed"];
                if !valid_columns.contains(&column.as_str()) {
                    return Err(format!("Invalid column: {}", column));
                }
                board
                    .ensure_column_move_allowed(&id, &column)
                    .map_err(storage::violation_error)?;
                let card = board
                    .get_card_mut(&id)
                    .ok_or_else(|| format!("Card {} not found", id))?;
                if column == "doing" && card.started_at.is_none() {
                    card.started_at = Some(now.clone());
                }
                if (column == "done" || column == "failed" || column == "regressed")
                    && card.completed_at.is_none()
                {
                    card.completed_at = Some(now.clone());
                }
                card.column = column;
            }
            BoardPatch::AssignAgent {
                card_id,
                agent_id,
                agent_chat_id,
            } => {
                let card = board
                    .get_card_mut(&card_id)
                    .ok_or_else(|| format!("Card {} not found", card_id))?;
                card.assignee = Some(agent_id);
                card.agent_chat_id = Some(agent_chat_id);
                if card.started_at.is_none() {
                    card.started_at = Some(now.clone());
                }
            }
            BoardPatch::AddStatusUpdate {
                card_id,
                message,
            } => {
                let card = board
                    .get_card_mut(&card_id)
                    .ok_or_else(|| format!("Card {} not found", card_id))?;
                card.status_updates.push(StatusUpdate {
                    timestamp: now.clone(),
                    message,
                });
            }
            BoardPatch::AddComment {
                card_id,
                body,
                author_role,
                author_id,
                reply_to,
            } => {
                comments::add_comment_to_board(
                    board,
                    CreateCardComment {
                        card_id,
                        body,
                        author_role,
                        author_id,
                        reply_to,
                    },
                )?;
            }
            BoardPatch::SetFinalReport {
                card_id,
                report,
            } => {
                let card = board
                    .get_card_mut(&card_id)
                    .ok_or_else(|| format!("Card {} not found", card_id))?;
                card.final_report = Some(report);
                card.final_report_structured = None;
            }
            BoardPatch::DeleteCard {
                card_id,
                force,
            } => {
                let card = board
                    .get_card(&card_id)
                    .ok_or_else(|| "card not found".to_string())?;
                let is_active = card.column == "doing"
                    || card.agent_chat_id.is_some()
                    || card.agent_worktree.is_some()
                    || card.agent_branch.is_some();
                if is_active && !force.unwrap_or(false) {
                    return Err(format!("active agent card: {}", card_id));
                }
                board.remove_card(&card_id);
            }
        }

        Ok(())
    })
    .await;

    let (board, _) = match update_result {
        Ok(result) => result,
        Err(e) => return Err(map_patch_board_error(e)),
    };

    storage::update_task_stats(gcx, &task_id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    if let Some(card_id) = comment_card_id {
        crate::tasks::events::emit_task_comments_changed(app.gcx.clone(), &task_id, &card_id).await;
    }

    Ok(Json(board))
}

pub async fn handle_get_planner_instructions(
    State(app): State<AppState>,
    Path(task_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let gcx = app.gcx.clone();
    let content = storage::load_planner_instructions(gcx, &task_id)
        .await
        .map_err(|e| (StatusCode::NOT_FOUND, e))?;
    Ok(Json(json!({"content": content})))
}

#[derive(Deserialize)]
pub struct SetPlannerInstructionsRequest {
    pub content: String,
}

pub async fn handle_set_planner_instructions(
    State(app): State<AppState>,
    Path(task_id): Path<String>,
    Json(req): Json<SetPlannerInstructionsRequest>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let gcx = app.gcx.clone();
    storage::save_planner_instructions(gcx, &task_id, &req.content)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(json!({"saved": true})))
}

pub async fn handle_get_ready_cards(
    State(app): State<AppState>,
    Path(task_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let gcx = app.gcx.clone();
    let board = storage::load_board(gcx, &task_id)
        .await
        .map_err(|e| (StatusCode::NOT_FOUND, e))?;
    let ready = board.get_ready_cards();
    Ok(Json(json!(ready)))
}

pub async fn handle_update_task_status(
    State(app): State<AppState>,
    Path(task_id): Path<String>,
    Json(req): Json<UpdateTaskStatusRequest>,
) -> Result<Json<TaskMeta>, (StatusCode, String)> {
    update_task_meta(
        app.gcx.clone(),
        &task_id,
        TaskMetaPatch {
            status: Some(req.status),
            ..Default::default()
        },
    )
    .await
    .map(Json)
}

#[derive(Default)]
pub(crate) struct TaskMetaPatch {
    pub status: Option<TaskStatus>,
    pub name: Option<String>,
    pub base_branch: Option<String>,
    pub base_commit: Option<String>,
    pub default_agent_model: Option<String>,
}

/// Applies a patch to a task's meta, saves it, emits the update and the Buddy events of a status change.
pub(crate) async fn update_task_meta(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    patch: TaskMetaPatch,
) -> Result<TaskMeta, (StatusCode, String)> {
    let mut meta = storage::load_task_meta(gcx.clone(), task_id)
        .await
        .map_err(|e| (StatusCode::NOT_FOUND, e))?;
    let old_status = meta.status;
    if let Some(status) = patch.status {
        meta.status = status;
    }
    if let Some(name) = patch.name {
        meta.name = name;
    }
    if let Some(branch) = patch.base_branch {
        meta.base_branch = Some(branch);
    }
    if let Some(commit) = patch.base_commit {
        meta.base_commit = Some(commit);
    }
    if let Some(model) = patch.default_agent_model {
        meta.default_agent_model = Some(model);
    }
    meta.updated_at = Utc::now().to_rfc3339();
    storage::save_task_meta(gcx.clone(), task_id, &meta)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    crate::tasks::events::emit_task_updated(gcx.clone(), task_id.to_string(), meta.clone()).await;
    if old_status != meta.status {
        match meta.status {
            TaskStatus::Completed => {
                crate::buddy::actor::buddy_apply(
                    crate::app_state::AppState::from_gcx(gcx.clone()).await,
                    crate::buddy::actor::BuddyMutation {
                        runtime_event: Some(crate::buddy::actor::make_runtime_event(
                            "task_completed",
                            &format!("Task done: {}", meta.name),
                            "task",
                            &format!("task_{}", task_id),
                            "completed",
                            None,
                        )),
                        xp: 30,
                        activity: Some(crate::buddy::types::BuddyActivity {
                            icon: "✅".to_string(),
                            title: format!("Task completed: {}", meta.name),
                            description: format!("Task {} finished successfully", task_id),
                            timestamp: Utc::now().to_rfc3339(),
                            activity_type: "task_completed".to_string(),
                            chat_id: None,
                            failure_category: None,
                            failure_summary: None,
                        }),
                        mood: Some("excited".to_string()),
                    },
                )
                .await;
            }
            TaskStatus::Abandoned => {
                crate::buddy::actor::buddy_apply(
                    crate::app_state::AppState::from_gcx(gcx.clone()).await,
                    crate::buddy::actor::BuddyMutation {
                        runtime_event: Some(crate::buddy::actor::make_runtime_event(
                            "task_abandoned",
                            &format!("Task abandoned: {}", meta.name),
                            "task",
                            &format!("task_{}", task_id),
                            "failed",
                            Some("high"),
                        )),
                        activity: Some(crate::buddy::types::BuddyActivity {
                            icon: "🗑️".to_string(),
                            title: format!("Task abandoned: {}", meta.name),
                            description: format!("Task {} was abandoned", task_id),
                            timestamp: Utc::now().to_rfc3339(),
                            activity_type: "task_abandoned".to_string(),
                            chat_id: None,
                            failure_category: None,
                            failure_summary: None,
                        }),
                        mood: Some("worried".to_string()),
                        ..Default::default()
                    },
                )
                .await;
            }
            _ => {}
        }
    }
    enrich_task_with_session_state(gcx.clone(), &mut meta).await;
    Ok(meta)
}

#[derive(Deserialize)]
pub struct UpdateTaskStatusRequest {
    pub status: TaskStatus,
}

#[derive(Deserialize)]
pub struct UpdateTaskMetaRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub base_branch: Option<String>,
    #[serde(default)]
    pub base_commit: Option<String>,
    #[serde(default)]
    pub default_agent_model: Option<String>,
}

pub async fn handle_update_task_meta(
    State(app): State<AppState>,
    Path(task_id): Path<String>,
    Json(req): Json<UpdateTaskMetaRequest>,
) -> Result<Json<TaskMeta>, (StatusCode, String)> {
    update_task_meta(
        app.gcx.clone(),
        &task_id,
        TaskMetaPatch {
            status: None,
            name: req.name,
            base_branch: req.base_branch,
            base_commit: req.base_commit,
            default_agent_model: req.default_agent_model,
        },
    )
    .await
    .map(Json)
}

pub async fn handle_list_task_trajectories(
    State(app): State<AppState>,
    Path((task_id, role)): Path<(String, String)>,
) -> Result<Json<Vec<TrajectoryInfo>>, (StatusCode, String)> {
    let gcx = app.gcx.clone();
    let trajectories = storage::list_task_trajectories(gcx, &task_id, &role, None)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(trajectories))
}

#[derive(Deserialize, Default)]
pub struct CreatePlannerChatRequest {
    #[serde(default)]
    pub mode: Option<String>,
}

pub async fn handle_create_planner_chat(
    State(app): State<AppState>,
    Path(task_id): Path<String>,
    body_bytes: hyper::body::Bytes,
) -> Result<Json<Value>, (StatusCode, String)> {
    let gcx = app.gcx.clone();
    let req: CreatePlannerChatRequest = if body_bytes.is_empty() {
        CreatePlannerChatRequest::default()
    } else {
        serde_json::from_slice(&body_bytes)
            .map_err(|e| (StatusCode::BAD_REQUEST, format!("Invalid JSON: {}", e)))?
    };
    let mode = req
        .mode
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| "task_planner".to_string());
    let canonical_mode = crate::yaml_configs::customization_registry::map_legacy_mode_to_id(&mode);
    if canonical_mode == "task_agent" {
        return Err((
            StatusCode::BAD_REQUEST,
            "task_agent chats cannot be created here".to_string(),
        ));
    }
    storage::load_task_meta(gcx.clone(), &task_id)
        .await
        .map_err(|e| (StatusCode::NOT_FOUND, e))?;

    let mode = if canonical_mode == "task_planner" {
        canonical_mode
    } else {
        &mode
    };
    let (chat_id, meta) = storage::create_task_chat(gcx, &task_id, mode)
        .await
        .map_err(|error| match error {
            storage::TaskChatCreateError::Board(error) => (StatusCode::CONFLICT, error),
            storage::TaskChatCreateError::Trajectory(error) => {
                (StatusCode::INTERNAL_SERVER_ERROR, error)
            }
        })?;
    Ok(Json(json!({
        "chat_id": chat_id,
        "mode": mode,
        "task_role": meta.role,
        "planner_chat_id": meta.planner_chat_id,
    })))
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct AgentReference {
    chat_id: String,
    card_id: Option<String>,
    source: &'static str,
}

#[derive(Deserialize, Default)]
struct PersistedTaskMetaBlock {
    #[serde(default)]
    task_id: String,
    #[serde(default)]
    card_id: Option<String>,
    #[serde(default)]
    planner_chat_id: Option<String>,
}

#[derive(Deserialize, Default)]
struct PersistedAgentTrajectoryBlock {
    #[serde(default)]
    chat_id: String,
    #[serde(default)]
    task_meta: Option<PersistedTaskMetaBlock>,
}

#[derive(Deserialize, Default)]
pub struct DeletePlannerChatQuery {
    #[serde(default)]
    pub force: bool,
}

fn delete_error(status: StatusCode, error: impl Into<String>) -> (StatusCode, Json<Value>) {
    (status, Json(json!({ "error": error.into() })))
}

fn forbid_owner_delete(board: &TaskBoard, chat_id: &str) -> Result<(), (StatusCode, Json<Value>)> {
    crate::tasks::custody::ensure_planner_deletable(board, chat_id).map_err(|error| {
        (
            StatusCode::CONFLICT,
            Json(json!({"code": "board_owner_delete_blocked", "error": error})),
        )
    })
}

async fn scan_persisted_agent_trajectory(
    path: &std::path::Path,
    task_id: &str,
    planner_chat_id: &str,
) -> Result<Option<AgentReference>, String> {
    let content = tokio::fs::read_to_string(path).await.map_err(|e| {
        format!(
            "Failed to read persisted agent trajectory {:?}: {}",
            path, e
        )
    })?;
    let trajectory: PersistedAgentTrajectoryBlock =
        serde_json::from_str(&content).map_err(|e| {
            format!(
                "Failed to parse persisted agent trajectory {:?}: {}",
                path, e
            )
        })?;
    let Some(task_meta) = trajectory.task_meta else {
        return Ok(None);
    };
    if task_meta.task_id != task_id || task_meta.planner_chat_id.as_deref() != Some(planner_chat_id)
    {
        return Ok(None);
    }
    let chat_id = if trajectory.chat_id.is_empty() {
        path.file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default()
            .to_string()
    } else {
        trajectory.chat_id
    };
    if chat_id.is_empty() {
        return Ok(None);
    }
    Ok(Some(AgentReference {
        chat_id,
        card_id: task_meta.card_id,
        source: "persisted",
    }))
}

async fn find_planner_referencing_agents(
    app: &AppState,
    task_id: &str,
    planner_chat_id: &str,
) -> Result<Vec<AgentReference>, String> {
    let mut refs = Vec::new();
    let mut seen = HashSet::new();
    let live_sessions = {
        let sessions = app.chat.sessions.read().await;
        sessions
            .iter()
            .map(|(chat_id, session)| (chat_id.clone(), session.clone()))
            .collect::<Vec<_>>()
    };
    for (chat_id, session_arc) in live_sessions {
        if chat_id == planner_chat_id {
            continue;
        }
        let task_meta = {
            let session = session_arc.lock().await;
            session.thread.task_meta.clone()
        };
        let Some(task_meta) = task_meta else {
            continue;
        };
        if task_meta.role == "agents"
            && task_meta.task_id == task_id
            && task_meta.planner_chat_id.as_deref() == Some(planner_chat_id)
        {
            seen.insert((chat_id.clone(), "live"));
            refs.push(AgentReference {
                chat_id,
                card_id: task_meta.card_id,
                source: "live",
            });
        }
    }

    let task_dir = storage::find_task_dir(app.gcx.clone(), task_id).await?;
    let agents_dir = storage::get_task_trajectory_dir(&task_dir, "agents", None);
    if !agents_dir.exists() {
        return Ok(refs);
    }
    let mut agent_dirs = tokio::fs::read_dir(&agents_dir).await.map_err(|e| {
        format!(
            "Failed to read persisted agent trajectories {:?}: {}",
            agents_dir, e
        )
    })?;
    while let Some(agent_dir) = agent_dirs.next_entry().await.map_err(|e| e.to_string())? {
        let file_type = agent_dir.file_type().await.map_err(|e| e.to_string())?;
        if !file_type.is_dir() {
            continue;
        }
        let mut trajectories = tokio::fs::read_dir(agent_dir.path()).await.map_err(|e| {
            format!(
                "Failed to read persisted agent directory {:?}: {}",
                agent_dir.path(),
                e
            )
        })?;
        while let Some(entry) = trajectories.next_entry().await.map_err(|e| e.to_string())? {
            let file_type = entry.file_type().await.map_err(|e| e.to_string())?;
            if !file_type.is_file()
                || entry.path().extension().and_then(|ext| ext.to_str()) != Some("json")
            {
                continue;
            }
            let Some(agent_ref) =
                scan_persisted_agent_trajectory(&entry.path(), task_id, planner_chat_id).await?
            else {
                continue;
            };
            if seen.insert((agent_ref.chat_id.clone(), agent_ref.source)) {
                refs.push(agent_ref);
            }
        }
    }
    Ok(refs)
}

async fn add_planner_deleted_status_updates(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    planner_chat_id: &str,
    agent_refs: &[AgentReference],
) -> Result<(), String> {
    let card_ids = agent_refs
        .iter()
        .filter_map(|agent_ref| agent_ref.card_id.clone())
        .collect::<HashSet<_>>();
    if card_ids.is_empty() {
        return Ok(());
    }
    let timestamp = Utc::now().to_rfc3339();
    let message = format!(
        "Planner chat {} deleted while this agent still referenced it; planner_chat_id link is now dangling.",
        planner_chat_id
    );
    storage::update_board_atomic(gcx, task_id, move |board| {
        for card in &mut board.cards {
            if card_ids.contains(&card.id) {
                card.status_updates.push(StatusUpdate {
                    timestamp: timestamp.clone(),
                    message: message.clone(),
                });
            }
        }
        Ok(())
    })
    .await
    .map(|_| ())
}

pub async fn handle_delete_planner_chat(
    State(app): State<AppState>,
    Path((task_id, chat_id)): Path<(String, String)>,
    Query(query): Query<DeletePlannerChatQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let gcx = app.gcx.clone();
    crate::chat::trajectories::validate_trajectory_id(&chat_id)
        .map_err(|e| delete_error(e.status_code, e.message))?;
    storage::load_task_meta(gcx.clone(), &task_id)
        .await
        .map_err(|e| delete_error(StatusCode::NOT_FOUND, e))?;
    let board = storage::load_board(gcx.clone(), &task_id)
        .await
        .map_err(|e| delete_error(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    forbid_owner_delete(&board, &chat_id)?;
    let task_dir = storage::find_task_dir(gcx.clone(), &task_id)
        .await
        .map_err(|e| delete_error(StatusCode::NOT_FOUND, e))?;
    let planner_dir = storage::get_task_trajectory_dir(&task_dir, "planner", None);
    let expected_file_path = planner_dir.join(format!("{}.json", chat_id));
    let file_path = if expected_file_path.exists() {
        expected_file_path
    } else {
        match crate::chat::trajectories::find_trajectory_path(gcx.clone(), &chat_id).await {
            Some(found_path) if found_path.exists() => found_path,
            _ => {
                return Err(delete_error(
                    StatusCode::NOT_FOUND,
                    "Planner chat not found",
                ))
            }
        }
    };
    let canon_dir = tokio::fs::canonicalize(&planner_dir)
        .await
        .map_err(|e| delete_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let canon_file = tokio::fs::canonicalize(&file_path)
        .await
        .map_err(|e| delete_error(StatusCode::NOT_FOUND, e.to_string()))?;
    let linked_dir = storage::get_task_trajectory_dir(&task_dir, "linked", None);
    let canon_linked_dir = tokio::fs::canonicalize(&linked_dir)
        .await
        .ok()
        .filter(|dir| {
            canon_dir
                .parent()
                .is_some_and(|parent| *dir == parent.join("linked"))
        });
    let belongs_to_task = canon_file.parent() == Some(canon_dir.as_path())
        || canon_linked_dir
            .as_deref()
            .is_some_and(|dir| canon_file.parent() == Some(dir));

    if !belongs_to_task {
        return Err(delete_error(
            StatusCode::FORBIDDEN,
            "Planner chat does not belong to this task",
        ));
    }

    let agent_refs = find_planner_referencing_agents(&app, &task_id, &chat_id)
        .await
        .map_err(|e| delete_error(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    if !agent_refs.is_empty() && !query.force {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({
                "error": "planner chat has active or persisted agent references",
                "agent_refs": agent_refs,
                "hint": "Pass ?force=true to delete anyway."
            })),
        ));
    }

    let (locked_dir, board_guard) = storage::locked_task_dir(gcx.clone(), &task_id)
        .await
        .map_err(|e| delete_error(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let board = storage::load_board_locked(gcx.clone(), &task_id, &board_guard)
        .await
        .map_err(|e| delete_error(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    forbid_owner_delete(&board, &chat_id)?;
    if dunce::canonicalize(&task_dir).ok().as_ref() != Some(&locked_dir)
        || tokio::fs::canonicalize(&file_path).await.ok().as_ref() != Some(&canon_file)
    {
        return Err(delete_error(
            StatusCode::CONFLICT,
            "Planner trajectory changed while awaiting its board lock",
        ));
    }
    crate::tasks::custody::revoke_recovery_target(&locked_dir, &chat_id)
        .await
        .map_err(|e| delete_error(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    tokio::fs::remove_file(&file_path)
        .await
        .map_err(|e| delete_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    drop(board_guard);
    if !agent_refs.is_empty() {
        tracing::warn!(?agent_refs, %chat_id, "Force deleted planner chat referenced by task agents");
        if let Err(error) =
            add_planner_deleted_status_updates(gcx.clone(), &task_id, &chat_id, &agent_refs).await
        {
            tracing::warn!(%error, %chat_id, "Could not record status notes after forced planner deletion");
        }
    }
    if let Some(dir) = file_path.parent() {
        if let Err(e) = crate::chat::trajectory_index::remove_trajectory_index_entry_with_rollout(
            &app.chat.trajectory_index_coordinator,
            dir,
            &chat_id,
        )
        .await
        {
            tracing::warn!(
                "Failed to remove planner trajectory {} from index {:?}: {}",
                chat_id,
                dir,
                e
            );
        }
    }

    let removed_session = {
        let sessions = gcx.chat_sessions.clone();
        let mut sessions_guard = sessions.write().await;
        sessions_guard.remove(&chat_id)
    };
    if let Some(session_arc) = removed_session {
        match tokio::time::timeout(std::time::Duration::from_millis(500), session_arc.lock()).await
        {
            Ok(mut session) => {
                session.abort_stream();
                session.close_event_channel();
                session.queue_notify.notify_waiters();
            }
            Err(_) => {
                tracing::warn!("Timed out closing deleted planner chat session {}", chat_id);
            }
        }
    }

    if let Some(tx) = &gcx.trajectory_events_tx {
        let _ = tx.send(TrajectoryEvent {
            event_type: "deleted".to_string(),
            id: chat_id,
            updated_at: None,
            title: None,
            is_title_generated: None,
            session_state: None,
            error: None,
            message_count: None,
            parent_id: None,
            link_type: None,
            root_chat_id: None,
            task_id: None,
            task_role: None,
            agent_id: None,
            card_id: None,
            model: None,
            mode: None,
            worktree: None,
            total_lines_added: None,
            total_lines_removed: None,
            tasks_total: None,
            tasks_done: None,
            tasks_failed: None,
            total_prompt_tokens: None,
            total_completion_tokens: None,
            total_tokens: None,
            total_cache_read_tokens: None,
            total_cache_creation_tokens: None,
            total_cost_usd: None,
        });
    }

    Ok(Json(json!({"deleted": true})))
}

pub async fn handle_tasks_subscribe(
    State(app): State<AppState>,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    let (tx, rx, seq_counter, snapshot_seq, tasks) = {
        let tx = match &gcx.task_events_tx {
            Some(tx) => tx.clone(),
            None => {
                return Err(ScratchError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Task events not available".to_string(),
                ))
            }
        };
        let seq_counter = gcx.task_events_seq.clone().ok_or_else(|| {
            ScratchError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "Task events seq not available".to_string(),
            )
        })?;
        let snapshot_seq = seq_counter.fetch_add(1, Ordering::SeqCst);
        let rx = tx.subscribe();
        let tasks = list_tasks_with_session_state(gcx.clone())
            .await
            .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e))?;
        (tx, rx, seq_counter, snapshot_seq, tasks)
    };

    let stream = async_stream::stream! {
        let envelope = TaskEventEnvelope { seq: snapshot_seq, event: TaskEvent::Snapshot { tasks } };
        let json = serde_json::to_string(&envelope).unwrap_or_default();
        yield Ok::<_, std::convert::Infallible>(format!("data: {}\n\n", json));

        let mut rx = rx;
        let mut heartbeat = tokio::time::interval_at(
            tokio::time::Instant::now() + std::time::Duration::from_secs(10),
            std::time::Duration::from_secs(10),
        );
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                result = rx.recv() => {
                    match result {
                        Ok(envelope) => {
                            let json = serde_json::to_string(&envelope).unwrap_or_default();
                            yield Ok::<_, std::convert::Infallible>(format!("data: {}\n\n", json));
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            let seq = seq_counter.fetch_add(1, Ordering::SeqCst);
                            rx = tx.subscribe();
                            match list_tasks_with_session_state(gcx.clone()).await {
                                Ok(tasks) => {
                                    let envelope = TaskEventEnvelope { seq, event: TaskEvent::Snapshot { tasks } };
                                    let json = serde_json::to_string(&envelope).unwrap_or_default();
                                    yield Ok::<_, std::convert::Infallible>(format!("data: {}\n\n", json));
                                }
                                Err(error) => {
                                    let payload = serde_json::json!({
                                        "type": "error",
                                        "retryable": true,
                                        "error": error,
                                    });
                                    yield Ok::<_, std::convert::Infallible>(format!("event: error\ndata: {}\n\n", payload));
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                _ = heartbeat.tick() => {
                    let ts = Utc::now().to_rfc3339();
                    let seq = seq_counter.fetch_add(1, Ordering::SeqCst);
                    let envelope = TaskEventEnvelope { seq, event: TaskEvent::Heartbeat { ts } };
                    let json = serde_json::to_string(&envelope).unwrap_or_default();
                    yield Ok::<_, std::convert::Infallible>(format!("data: {}\n\n", json));
                }

                _ = async {
                    let shutdown_flag = gcx.shutdown_flag.clone();
                    while !shutdown_flag.load(std::sync::atomic::Ordering::SeqCst) {
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    }
                } => {
                    break;
                }
            }
        }
    };

    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "text/event-stream")
        .header("Cache-Control", "no-cache")
        .header("Connection", "keep-alive")
        .body(Body::wrap_stream(stream))
        .unwrap())
}

#[derive(Deserialize)]
pub struct GetDocumentQuery {
    pub version: Option<u64>,
}

#[derive(Deserialize)]
pub struct UpdateTaskDocumentRequest {
    pub content: String,
    pub pinned: Option<bool>,
    pub expected_version: Option<u64>,
}

#[derive(Deserialize)]
pub struct AppendTaskDocumentRequest {
    pub section: String,
}

#[derive(Deserialize)]
pub struct PinTaskDocumentRequest {
    pub pinned: bool,
}

fn map_doc_error(e: String) -> (StatusCode, String) {
    if e.contains("already exists")
        || e.contains("invalid kind")
        || e.contains("slug must")
        || e.contains("slug cannot")
    {
        (StatusCode::BAD_REQUEST, e)
    } else if e.contains("does not exist") || e.contains("not found") {
        (StatusCode::NOT_FOUND, e)
    } else {
        (StatusCode::INTERNAL_SERVER_ERROR, e)
    }
}

pub async fn handle_list_task_documents(
    State(app): State<AppState>,
    Path(task_id): Path<String>,
) -> Result<Json<TaskDocumentListResponse>, (StatusCode, String)> {
    let result = list_task_documents_for_api(app.gcx.clone(), &task_id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(result))
}

pub async fn handle_get_task_document(
    State(app): State<AppState>,
    Path((task_id, slug)): Path<(String, String)>,
    Query(query): Query<GetDocumentQuery>,
) -> Result<Json<TaskDocumentDetail>, (StatusCode, String)> {
    let result = get_task_document_for_api(app.gcx.clone(), &task_id, &slug, query.version)
        .await
        .map_err(map_doc_error)?;
    Ok(Json(result))
}

pub async fn handle_create_task_document(
    State(app): State<AppState>,
    Path(task_id): Path<String>,
    Json(req): Json<CreateDocumentRequest>,
) -> Result<Json<TaskDocumentDetail>, (StatusCode, String)> {
    let result = create_task_document_for_api(app.gcx.clone(), &task_id, req)
        .await
        .map_err(map_doc_error)?;
    Ok(Json(result))
}

pub async fn handle_update_task_document(
    State(app): State<AppState>,
    Path((task_id, slug)): Path<(String, String)>,
    Json(req): Json<UpdateTaskDocumentRequest>,
) -> Result<Json<TaskDocumentDetail>, axum::response::Response> {
    let result = update_task_document_for_api_with_version(
        app.gcx.clone(),
        &task_id,
        &slug,
        req.content,
        req.pinned,
        req.expected_version,
    )
    .await
    .map_err(map_doc_mutation_error)?;
    Ok(Json(result))
}

fn map_doc_mutation_error(error: TaskDocumentUpdateError) -> axum::response::Response {
    use axum::response::IntoResponse;

    match error {
        TaskDocumentUpdateError::VersionConflict {
            expected_version,
            actual_version,
        } => (
            StatusCode::CONFLICT,
            Json(json!({
                "code": "task_document_version_conflict",
                "expected_version": expected_version,
                "actual_version": actual_version,
            })),
        )
            .into_response(),
        TaskDocumentUpdateError::InvalidInput(message) => {
            (StatusCode::BAD_REQUEST, message).into_response()
        }
        TaskDocumentUpdateError::NotFound(message) => {
            (StatusCode::NOT_FOUND, message).into_response()
        }
        TaskDocumentUpdateError::Other(message) => {
            (StatusCode::INTERNAL_SERVER_ERROR, message).into_response()
        }
    }
}

pub async fn handle_append_task_document(
    State(app): State<AppState>,
    Path((task_id, slug)): Path<(String, String)>,
    Json(req): Json<AppendTaskDocumentRequest>,
) -> Result<Json<TaskDocumentDetail>, axum::response::Response> {
    let result = append_task_document_for_api(app.gcx.clone(), &task_id, &slug, req.section)
        .await
        .map_err(map_doc_mutation_error)?;
    Ok(Json(result))
}

pub async fn handle_delete_task_document(
    State(app): State<AppState>,
    Path((task_id, slug)): Path<(String, String)>,
) -> Result<StatusCode, (StatusCode, String)> {
    delete_task_document_for_api(app.gcx.clone(), &task_id, &slug)
        .await
        .map_err(map_doc_error)?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn handle_pin_task_document(
    State(app): State<AppState>,
    Path((task_id, slug)): Path<(String, String)>,
    Json(req): Json<PinTaskDocumentRequest>,
) -> Result<Json<TaskDocumentDetail>, axum::response::Response> {
    let result = pin_task_document_for_api(app.gcx.clone(), &task_id, &slug, req.pinned)
        .await
        .map_err(map_doc_mutation_error)?;
    Ok(Json(result))
}

pub async fn handle_history_task_document(
    State(app): State<AppState>,
    Path((task_id, slug)): Path<(String, String)>,
) -> Result<Json<TaskDocumentHistoryResponse>, (StatusCode, String)> {
    let result = history_task_document_for_api(app.gcx.clone(), &task_id, &slug)
        .await
        .map_err(map_doc_error)?;
    Ok(Json(result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::trajectories::save_trajectory_snapshot;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use refact_chat_api::{ChatMessage, TaskMeta as ChatTaskMeta};
    use refact_chat_history::trajectory_snapshot::TrajectorySnapshot;
    use uuid::Uuid;

    async fn setup_task(root: &std::path::Path, task_id: &str) -> Arc<GlobalContext> {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.to_path_buf()];
        let task_dir = root.join(".refact/tasks").join(task_id);
        tokio::fs::create_dir_all(task_dir.join("trajectories/planner"))
            .await
            .unwrap();
        tokio::fs::create_dir_all(task_dir.join("trajectories/agents/agent-1"))
            .await
            .unwrap();
        let now = Utc::now().to_rfc3339();
        let meta = TaskMeta {
            schema_version: 1,
            id: task_id.to_string(),
            name: task_id.to_string(),
            status: TaskStatus::Planning,
            created_at: now.clone(),
            updated_at: now,
            cards_total: 0,
            cards_done: 0,
            cards_failed: 0,
            agents_active: 0,
            base_branch: None,
            base_commit: None,
            default_agent_model: None,
            is_name_generated: false,
            last_agents_summary_at: None,
            planner_session_state: None,
        };
        storage::save_task_meta(gcx.clone(), task_id, &meta)
            .await
            .unwrap();
        storage::save_board(gcx.clone(), task_id, &TaskBoard::default())
            .await
            .unwrap();
        gcx
    }

    fn app(gcx: Arc<GlobalContext>) -> AppState {
        gcx.app_state(gcx.clone())
    }

    async fn create_chat(app: &AppState, task: &str, body: &'static [u8]) -> Value {
        handle_create_planner_chat(
            State(app.clone()),
            Path(task.into()),
            hyper::body::Bytes::from_static(body),
        )
        .await
        .unwrap()
        .0
    }

    #[tokio::test]
    async fn linked_creation_and_extra_planner_leave_board_goal_and_agent_binding_unchanged() {
        let temp = tempfile::tempdir().unwrap();
        let task = "task-chat-custody";
        let gcx = setup_task(temp.path(), task).await;
        let app = app(gcx.clone());
        let dir = storage::find_task_dir(gcx.clone(), task).await.unwrap();
        let board_path = dir.join("board.yaml");
        let goal_path = dir.join("goal.json");
        let virgin_board = tokio::fs::read(&board_path).await.unwrap();

        let linked = create_chat(&app, task, br#"{"mode":"agent"}"#).await;
        let linked_id = linked["chat_id"].as_str().unwrap();
        assert_eq!(linked["task_role"], "linked");
        assert_eq!(linked["planner_chat_id"], Value::Null);
        assert_eq!(tokio::fs::read(&board_path).await.unwrap(), virgin_board);
        assert!(!goal_path.exists());

        let first = create_chat(&app, task, b"").await;
        let owner = first["chat_id"].as_str().unwrap();
        assert_eq!(first["task_role"], "planner");
        assert_eq!(first["planner_chat_id"], owner);
        let board = storage::load_board(gcx.clone(), task).await.unwrap();
        assert_eq!(board.owner_chat_id.as_deref(), Some(owner));
        assert_eq!(board.owner_epoch, 1);
        assert_eq!(board.rev, 1);
        assert_eq!(board.owner_custody.len(), 1);
        assert_eq!(board.owner_custody[0].from, None);
        assert_eq!(board.owner_custody[0].to, owner);
        assert!(!goal_path.exists());

        handle_patch_board(
            State(app.clone()),
            Path(task.into()),
            Json(create_card_request(board.rev, "T-1")),
        )
        .await
        .unwrap();
        storage::update_board_atomic(gcx.clone(), task, |board| {
            let card = board.get_card_mut("T-1").unwrap();
            card.column = "doing".into();
            card.assignee = Some("agent-1".into());
            card.agent_chat_id = Some("bound-agent".into());
            Ok(())
        })
        .await
        .unwrap();
        save_trajectory_snapshot(
            gcx.clone(),
            snapshot(
                "bound-agent",
                task,
                "agents",
                Some("agent-1"),
                Some("T-1"),
                Some(owner),
            ),
        )
        .await
        .unwrap();
        crate::tasks::goal::commit_task_goal(
            gcx.clone(),
            task,
            owner,
            0,
            vec![crate::chat::internal_roles::goal(
                "task_planner",
                1,
                "Release without lost custody",
                None,
                false,
                Default::default(),
            )],
            vec![],
        )
        .await
        .unwrap();
        let board_before = tokio::fs::read(&board_path).await.unwrap();
        let goal_before = tokio::fs::read(&goal_path).await.unwrap();
        let agent_path = dir.join("trajectories/agents/agent-1/bound-agent.json");
        let agent_before = tokio::fs::read(&agent_path).await.unwrap();

        let linked_after = create_chat(&app, task, br#"{"mode":"agent"}"#).await;
        let extra = create_chat(&app, task, br#"{"mode":"task_planner"}"#).await;
        let extra_id = extra["chat_id"].as_str().unwrap();
        let linked_after_id = linked_after["chat_id"].as_str().unwrap();
        assert_eq!(linked_after["planner_chat_id"], owner);
        assert_eq!(extra["planner_chat_id"], extra_id);
        assert_ne!(extra_id, owner);
        let rows = handle_list_task_trajectories(
            State(app.clone()),
            Path((task.into(), "planner".into())),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(rows.len(), 4);
        for (id, role, planner_id) in [
            (linked_id, "linked", None),
            (linked_after_id, "linked", Some(owner)),
            (extra_id, "planner", Some(extra_id)),
        ] {
            let row = rows.iter().find(|row| row.id == id).unwrap();
            assert_eq!(row.task_role.as_deref(), Some(role));
            let restored = crate::chat::trajectories::load_trajectory_for_chat(gcx.clone(), id)
                .await
                .unwrap();
            assert_eq!(
                restored.source_path.parent().unwrap().file_name().unwrap(),
                role
            );
            let meta = restored.thread.task_meta.unwrap();
            assert_eq!(meta.role, role);
            assert_eq!(meta.planner_chat_id.as_deref(), planner_id);
            assert!(restored.goal.is_none());
        }
        assert_eq!(tokio::fs::read(&board_path).await.unwrap(), board_before);
        assert_eq!(tokio::fs::read(&goal_path).await.unwrap(), goal_before);
        assert_eq!(tokio::fs::read(&agent_path).await.unwrap(), agent_before);
    }

    #[tokio::test]
    async fn chat_creation_preserves_legacy_ownerless_planner_and_defers_goal_import() {
        let temp = tempfile::tempdir().unwrap();
        let task = "task-with-legacy-planner";
        let gcx = setup_task(temp.path(), task).await;
        let app = app(gcx.clone());
        let dir = storage::find_task_dir(gcx.clone(), task).await.unwrap();
        let board_path = dir.join("board.yaml");
        let planner_path = dir.join("trajectories/planner/legacy-planner.json");
        let mut legacy = snapshot("legacy-planner", task, "planner", None, None, None);
        legacy.messages.push(crate::chat::internal_roles::goal(
            "task_planner",
            1,
            "Retain legacy planning history",
            None,
            false,
            Default::default(),
        ));
        save_trajectory_snapshot(gcx.clone(), legacy).await.unwrap();
        let mut old_format: Value =
            serde_json::from_slice(&tokio::fs::read(&planner_path).await.unwrap()).unwrap();
        old_format.as_object_mut().unwrap().remove("mode");
        tokio::fs::write(&planner_path, serde_json::to_vec(&old_format).unwrap())
            .await
            .unwrap();
        let board_before = tokio::fs::read(&board_path).await.unwrap();
        let legacy_before = tokio::fs::read(&planner_path).await.unwrap();

        let linked = create_chat(&app, task, br#"{"mode":"agent"}"#).await;
        let extra = create_chat(&app, task, b"").await;
        for created in [linked, extra] {
            let id = created["chat_id"].as_str().unwrap();
            let restored = crate::chat::trajectories::load_trajectory_for_chat(gcx.clone(), id)
                .await
                .unwrap();
            assert!(!crate::tasks::custody::is_saved_legacy_owner_candidate(
                id, &restored
            ));
            assert!(restored.thread.link_type.is_none());
            assert!(restored.goal.is_none());
        }
        let legacy = crate::chat::trajectories::load_trajectory_for_chat(gcx, "legacy-planner")
            .await
            .unwrap();
        assert_eq!(legacy.thread.mode, "agent");
        assert!(crate::tasks::custody::is_saved_legacy_owner_candidate(
            "legacy-planner",
            &legacy
        ));
        assert_eq!(tokio::fs::read(&board_path).await.unwrap(), board_before);
        assert_eq!(tokio::fs::read(&planner_path).await.unwrap(), legacy_before);
        assert!(!dir.join("goal.json").exists());
    }

    #[tokio::test]
    async fn planner_listing_matches_restored_roles_of_legacy_owner_reviewer_and_copy() {
        let temp = tempfile::tempdir().unwrap();
        let task = "task-legacy-planner-roles";
        let gcx = setup_task(temp.path(), task).await;
        storage::update_board_atomic(gcx.clone(), task, |board| {
            board.owner_chat_id = Some("legacy-owner".into());
            board.reviewer_chat_ids.push("legacy-reviewer".into());
            Ok(())
        })
        .await
        .unwrap();
        for id in ["legacy-owner", "legacy-reviewer", "legacy-copy"] {
            let mut old = snapshot(id, task, "planner", None, None, None);
            old.mode = "agent".into();
            old.link_type = Some("handoff".into());
            save_trajectory_snapshot(gcx.clone(), old).await.unwrap();
        }
        let rows = handle_list_task_trajectories(
            State(app(gcx.clone())),
            Path((task.into(), "planner".into())),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(rows.len(), 3);
        for (id, role) in [
            ("legacy-owner", "planner"),
            ("legacy-reviewer", "planner"),
            ("legacy-copy", "linked"),
        ] {
            let row = rows.iter().find(|row| row.id == id).unwrap();
            assert_eq!(row.task_role.as_deref(), Some(role));
            let restored = crate::chat::trajectories::load_trajectory_for_chat(gcx.clone(), id)
                .await
                .unwrap();
            assert_eq!(restored.thread.task_meta.unwrap().role, role);
        }
    }

    #[tokio::test]
    async fn simultaneous_first_planner_creates_publish_exactly_one_bootstrap() {
        let temp = tempfile::tempdir().unwrap();
        let task = "task-bootstrap-race";
        let gcx = setup_task(temp.path(), task).await;
        let app = app(gcx.clone());
        let (dir, gate) = storage::locked_task_dir(gcx.clone(), task).await.unwrap();
        let a_waiting = Arc::new(tokio::sync::Notify::new());
        let b_waiting = Arc::new(tokio::sync::Notify::new());
        use crate::tasks::board_lock::BOARD_LOCK_CONTENDED;
        let mut a =
            Box::pin(BOARD_LOCK_CONTENDED.scope(a_waiting.clone(), create_chat(&app, task, b"")));
        let mut b =
            Box::pin(BOARD_LOCK_CONTENDED.scope(b_waiting.clone(), create_chat(&app, task, b"")));
        let wait = async {
            tokio::join!(a_waiting.notified(), b_waiting.notified());
        };
        tokio::select! {
            result = &mut a => panic!("first create completed before board unlock: {result}"),
            result = &mut b => panic!("second create completed before board unlock: {result}"),
            result = tokio::time::timeout(std::time::Duration::from_secs(5), wait) => result.unwrap(),
        }
        assert_eq!(
            storage::load_board(gcx.clone(), task)
                .await
                .unwrap()
                .owner_chat_id,
            None
        );
        drop(gate);
        let (a, b) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(a, b)
        })
        .await
        .unwrap();
        assert_ne!(a["chat_id"], b["chat_id"]);
        let board = storage::load_board(gcx, task).await.unwrap();
        let owner = board.owner_chat_id.as_deref().unwrap();
        assert!(a["chat_id"] == owner || b["chat_id"] == owner);
        assert_eq!(board.rev, 1);
        assert_eq!(board.owner_epoch, 1);
        assert_eq!(board.owner_custody.len(), 1);
        assert_eq!(board.owner_custody[0].from, None);
        assert_eq!(board.owner_custody[0].to, owner);
        for receipt in [a, b] {
            let id = receipt["chat_id"].as_str().unwrap();
            assert!(dir
                .join("trajectories/planner")
                .join(format!("{id}.json"))
                .is_file());
        }
    }

    #[tokio::test]
    async fn interrupted_first_planner_creation_does_not_block_bootstrap_retry() {
        let temp = tempfile::tempdir().unwrap();
        let task = "task-bootstrap-retry";
        let gcx = setup_task(temp.path(), task).await;
        let app = app(gcx.clone());
        let dir = storage::find_task_dir(gcx.clone(), task).await.unwrap();
        let original_board = tokio::fs::read(dir.join("board.yaml")).await.unwrap();
        let saved = Arc::new(tokio::sync::Notify::new());
        let mut first = Box::pin(
            storage::BEFORE_PLANNER_BOOTSTRAP_PUBLISH
                .scope(saved.clone(), create_chat(&app, task, b"")),
        );
        tokio::select! {
            result = &mut first => panic!("create must wait after saving its trajectory: {result}"),
            result = tokio::time::timeout(std::time::Duration::from_secs(5), saved.notified()) => result.unwrap(),
        }
        let staged_id = format!("planner-{task}-1");
        assert!(dir
            .join("trajectories/planner")
            .join(format!("{staged_id}.json"))
            .is_file());
        drop(first);
        assert_eq!(
            tokio::fs::read(dir.join("board.yaml")).await.unwrap(),
            original_board
        );
        let staged = crate::chat::trajectories::load_trajectory_for_chat(gcx.clone(), &staged_id)
            .await
            .unwrap();
        assert!(!crate::tasks::custody::is_saved_legacy_owner_candidate(
            &staged_id, &staged
        ));
        assert!(!dir.join("goal.json").exists());

        let retry = create_chat(&app, task, b"").await;
        let owner = retry["chat_id"].as_str().unwrap();
        assert_ne!(owner, staged_id);
        let board = storage::load_board(gcx, task).await.unwrap();
        assert_eq!(board.owner_chat_id.as_deref(), Some(owner));
        assert_eq!(board.rev, 1);
        assert_eq!(board.owner_epoch, 1);
        assert_eq!(board.owner_custody.len(), 1);
        assert_eq!(board.owner_custody[0].from, None);
        assert_eq!(board.owner_custody[0].to, owner);
    }

    #[tokio::test]
    async fn handle_create_task_with_target_files_returns_updated_card_counts() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![temp.path().to_path_buf()];

        let Json(meta) = handle_create_task(
            State(app(gcx.clone())),
            Json(CreateTaskRequest {
                name: "Task with targets".to_string(),
                target_files: vec!["src/lib.rs".to_string()],
            }),
        )
        .await
        .unwrap();

        assert_eq!(meta.cards_total, 1);
        let tasks_dir = temp.path().join(".refact/tasks");
        let index = crate::tasks::index::read_task_index(&tasks_dir)
            .await
            .unwrap()
            .unwrap();
        let entry = index
            .entries
            .iter()
            .find(|entry| entry.id == meta.id)
            .unwrap();
        assert_eq!(entry.meta.cards_total, 1);
    }

    fn snapshot(
        chat_id: &str,
        task_id: &str,
        role: &str,
        agent_id: Option<&str>,
        card_id: Option<&str>,
        planner_chat_id: Option<&str>,
    ) -> TrajectorySnapshot {
        TrajectorySnapshot {
            recovery: None,
            recovery_policy: None,
            pending_browser_decision: None,
            goal: None,
            goal_ledger: Vec::new(),
            goal_verification_blocked_until_ms: None,
            chat_id: chat_id.to_string(),
            title: chat_id.to_string(),
            model: "test-model".to_string(),
            mode: "task_planner".to_string(),
            tool_use: "agent".to_string(),
            messages: vec![ChatMessage::new("user".to_string(), "hello".to_string())],
            created_at: Utc::now().to_rfc3339(),
            boost_reasoning: false,
            checkpoints_enabled: false,
            context_tokens_cap: None,
            auto_compression_cap: None,
            auto_compression_cap_pending: true,
            include_project_info: false,
            is_title_generated: false,
            auto_approve_editing_tools: false,
            auto_approve_dangerous_commands: false,
            autonomous_no_confirm: false,
            version: 1,
            task_meta: Some(ChatTaskMeta {
                task_id: task_id.to_string(),
                role: role.to_string(),
                agent_id: agent_id.map(str::to_string),
                card_id: card_id.map(str::to_string),
                planner_chat_id: planner_chat_id
                    .map(str::to_string)
                    .or_else(|| (role == "planner").then(|| chat_id.to_string())),
            }),
            worktree: None,
            parent_id: None,
            link_type: None,
            root_chat_id: None,
            reasoning_effort: None,
            thinking_budget: None,
            temperature: None,
            frequency_penalty: None,
            max_tokens: None,
            parallel_tool_calls: None,
            previous_response_id: None,
            active_skill: None,
            auto_enrichment_enabled: None,
            code_mode_enabled: None,
            buddy_meta: None,
            auto_compact_enabled: None,
            frozen_request_prefix: None,
            claude_code_identity: None,
            reactive_compact_attempts: None,
            wake_up_at: None,
            waiting_for_card_ids: Vec::new(),
            pending_questions: Vec::new(),
            native_decision_receipts: Vec::new(),
            pending_deliveries: Vec::new(),
            dropped_deliveries: Vec::new(),
            app_workspace: None,
        }
    }

    async fn save_snapshot(gcx: Arc<GlobalContext>, snapshot: TrajectorySnapshot) {
        save_trajectory_snapshot(gcx, snapshot).await.unwrap();
    }

    async fn save_planner(gcx: Arc<GlobalContext>, task_id: &str, chat_id: &str) {
        save_snapshot(gcx, snapshot(chat_id, task_id, "planner", None, None, None)).await;
    }

    async fn save_agent(
        gcx: Arc<GlobalContext>,
        task_id: &str,
        chat_id: &str,
        agent_id: &str,
        card_id: Option<&str>,
        planner_chat_id: &str,
    ) {
        save_snapshot(
            gcx,
            snapshot(
                chat_id,
                task_id,
                "agents",
                Some(agent_id),
                card_id,
                Some(planner_chat_id),
            ),
        )
        .await;
    }

    async fn insert_live_agent_session(
        gcx: Arc<GlobalContext>,
        task_id: &str,
        chat_id: &str,
        agent_id: &str,
        card_id: Option<&str>,
        planner_chat_id: &str,
    ) {
        let mut session = crate::chat::types::ChatSession::new(chat_id.to_string());
        session.thread.task_meta = Some(ChatTaskMeta {
            task_id: task_id.to_string(),
            role: "agents".to_string(),
            agent_id: Some(agent_id.to_string()),
            card_id: card_id.map(str::to_string),
            planner_chat_id: Some(planner_chat_id.to_string()),
        });
        gcx.chat_sessions.write().await.insert(
            chat_id.to_string(),
            Arc::new(tokio::sync::Mutex::new(session)),
        );
    }

    async fn insert_live_planner_session_with_state(
        gcx: Arc<GlobalContext>,
        task_id: &str,
        chat_id: &str,
        state: crate::chat::types::SessionState,
    ) {
        let mut session = crate::chat::types::ChatSession::new(chat_id.to_string());
        session.thread.task_meta = Some(ChatTaskMeta {
            task_id: task_id.to_string(),
            role: "planner".to_string(),
            agent_id: None,
            card_id: None,
            planner_chat_id: Some(chat_id.to_string()),
        });
        session.set_runtime_state(state, None);
        gcx.chat_sessions.write().await.insert(
            chat_id.to_string(),
            Arc::new(tokio::sync::Mutex::new(session)),
        );
    }

    async fn insert_live_planner_session(gcx: Arc<GlobalContext>, task_id: &str, chat_id: &str) {
        insert_live_planner_session_with_state(
            gcx,
            task_id,
            chat_id,
            crate::chat::types::SessionState::Idle,
        )
        .await;
    }

    fn status<T>(result: Result<Json<T>, (StatusCode, String)>) -> StatusCode {
        match result {
            Ok(_) => panic!("expected request to fail"),
            Err((status, _)) => status,
        }
    }

    fn delete_status(result: Result<Json<Value>, (StatusCode, Json<Value>)>) -> StatusCode {
        match result {
            Ok(_) => panic!("expected request to fail"),
            Err((status, _)) => status,
        }
    }

    fn delete_error_body(
        result: Result<Json<Value>, (StatusCode, Json<Value>)>,
    ) -> (StatusCode, Value) {
        match result {
            Ok(_) => panic!("expected request to fail"),
            Err((status, Json(body))) => (status, body),
        }
    }

    fn no_force() -> Query<DeletePlannerChatQuery> {
        Query(DeletePlannerChatQuery {
            force: false,
        })
    }

    fn force() -> Query<DeletePlannerChatQuery> {
        Query(DeletePlannerChatQuery {
            force: true,
        })
    }

    fn create_card_request(rev: u64, id: &str) -> UpdateBoardRequest {
        UpdateBoardRequest {
            rev,
            patch: BoardPatch::CreateCard {
                id: id.to_string(),
                title: format!("Card {}", id),
                priority: None,
                depends_on: Vec::new(),
                instructions: String::new(),
                target_files: Vec::new(),
            },
        }
    }

    async fn patch_for_test(
        gcx: &Arc<GlobalContext>,
        task_id: &str,
        patch: Value,
    ) -> Result<TaskBoard, (StatusCode, String)> {
        handle_patch_board(
            State(app(gcx.clone())),
            Path(task_id.to_string()),
            Json(serde_json::from_value(patch).unwrap()),
        )
        .await
        .map(|Json(board)| board)
    }

    #[tokio::test]
    async fn board_priority_validation_preserves_legacy_cards_and_rejected_revision() {
        let temp = tempfile::tempdir().unwrap();
        let task_id = "priority-validation";
        let gcx = setup_task(temp.path(), task_id).await;
        let board_path = temp
            .path()
            .join(".refact/tasks")
            .join(task_id)
            .join("board.yaml");
        let legacy = "rev: 7\ncards:\n- id: legacy\n  title: Old title\n  column: planned\n  priority: P3\n  created_at: '2026-01-01T00:00:00Z'\n";
        std::fs::write(&board_path, legacy).unwrap();
        let Json(board) = handle_get_board(State(app(gcx.clone())), Path(task_id.to_string()))
            .await
            .unwrap();
        assert_eq!(board.rev, 7);
        assert_eq!(board.cards[0].priority, "P3");
        assert_eq!(
            serde_json::to_value(&board).unwrap()["cards"][0]["target_files"],
            json!([])
        );
        assert_eq!(std::fs::read_to_string(&board_path).unwrap(), legacy);

        for action in ["create_card", "update_card"] {
            let id = if action == "create_card" {
                "new"
            } else {
                "legacy"
            };
            for priority in ["P3", "", "p1"] {
                let error = patch_for_test(
                    &gcx,
                    task_id,
                    json!({
                        "rev": 7, "action": action, "id": id,
                        "title": "Must not persist", "priority": priority,
                    }),
                )
                .await
                .unwrap_err();
                assert_eq!(error.0, StatusCode::BAD_REQUEST, "{action}: {priority:?}");
                assert_eq!(std::fs::read_to_string(&board_path).unwrap(), legacy);
            }
        }

        let board = patch_for_test(
            &gcx,
            task_id,
            json!({
                "rev": 7, "action": "update_card", "id": "legacy", "title": "New title",
            }),
        )
        .await
        .unwrap();
        assert_eq!(board.rev, 8);
        assert_eq!(board.cards[0].title, "New title");
        assert_eq!(board.cards[0].priority, "P3");
        let mut rev = board.rev;
        for priority in ["P0", "P1", "P2"] {
            for (action, id) in [("create_card", priority), ("update_card", "legacy")] {
                let board = patch_for_test(
                    &gcx,
                    task_id,
                    json!({
                        "rev": rev, "action": action, "id": id,
                        "title": "Valid priority", "priority": priority,
                    }),
                )
                .await
                .unwrap();
                rev += 1;
                assert_eq!(board.rev, rev);
                assert_eq!(board.get_card(id).unwrap().priority, priority);
            }
        }
        let saved = storage::load_board(gcx, task_id).await.unwrap();
        assert_eq!(saved.rev, rev);
        assert_eq!(saved.get_card("legacy").unwrap().priority, "P2");
    }

    #[tokio::test]
    async fn board_graph_refusals_distinguish_invalid_input_and_state_conflict() {
        let temp = tempfile::tempdir().unwrap();
        let task_id = "graph-status";
        let gcx = setup_task(temp.path(), task_id).await;
        let first = patch_for_test(
            &gcx,
            task_id,
            json!({
                "rev": 0, "action": "create_card", "id": "A", "title": "Prerequisite",
            }),
        )
        .await
        .unwrap();
        let board = patch_for_test(
            &gcx,
            task_id,
            json!({
                "rev": first.rev, "action": "create_card", "id": "B", "title": "Dependent",
                "depends_on": ["A"],
            }),
        )
        .await
        .unwrap();
        let board_path = temp
            .path()
            .join(".refact/tasks")
            .join(task_id)
            .join("board.yaml");
        let before = std::fs::read(&board_path).unwrap();
        let cycle = patch_for_test(
            &gcx,
            task_id,
            json!({
                "rev": board.rev, "action": "update_card", "id": "A", "depends_on": ["B"],
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(cycle.0, StatusCode::BAD_REQUEST);
        assert_eq!(std::fs::read(&board_path).unwrap(), before);
        let blocked = patch_for_test(
            &gcx,
            task_id,
            json!({
                "rev": board.rev, "action": "move_card", "id": "B", "column": "doing",
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(blocked.0, StatusCode::CONFLICT);
        assert_eq!(
            serde_json::from_str::<Value>(&blocked.1).unwrap()["code"],
            "dependency_unsatisfied"
        );
        assert_eq!(std::fs::read(&board_path).unwrap(), before);

        std::fs::write(&board_path, "cards: invalid\n").unwrap();
        let corrupt = patch_for_test(
            &gcx,
            task_id,
            json!({
                "rev": board.rev, "action": "move_card", "id": "B", "column": "doing",
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(corrupt.0, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            std::fs::read_to_string(board_path).unwrap(),
            "cards: invalid\n"
        );
    }

    #[tokio::test]
    async fn handle_patch_board_concurrent_patches_one_succeeds_one_409() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = setup_task(temp.path(), "task-concurrent").await;
        let mut board = storage::load_board(gcx.clone(), "task-concurrent")
            .await
            .unwrap();
        board.rev = 5;
        storage::save_board(gcx.clone(), "task-concurrent", &board)
            .await
            .unwrap();

        static GATE_READY: AtomicUsize = AtomicUsize::new(0);
        GATE_READY.store(0, AtomicOrdering::SeqCst);
        async fn wait_for_both_ready() {
            GATE_READY.fetch_add(1, AtomicOrdering::SeqCst);
            while GATE_READY.load(AtomicOrdering::SeqCst) < 2 {
                tokio::task::yield_now().await;
            }
        }

        let first = {
            let gcx = gcx.clone();
            tokio::spawn(async move {
                wait_for_both_ready().await;
                handle_patch_board(
                    State(app(gcx)),
                    Path("task-concurrent".to_string()),
                    Json(create_card_request(5, "card-a")),
                )
                .await
            })
        };
        let second = {
            let gcx = gcx.clone();
            tokio::spawn(async move {
                wait_for_both_ready().await;
                handle_patch_board(
                    State(app(gcx)),
                    Path("task-concurrent".to_string()),
                    Json(create_card_request(5, "card-b")),
                )
                .await
            })
        };

        let results = vec![first.await.unwrap(), second.await.unwrap()];
        let successes = results.iter().filter(|result| result.is_ok()).count();
        let conflicts = results
            .iter()
            .filter(|result| {
                matches!(
                    result,
                    Err((StatusCode::CONFLICT, message)) if message.contains("actual 6")
                )
            })
            .count();

        assert_eq!(successes, 1);
        assert_eq!(conflicts, 1);

        let successful_board = results
            .into_iter()
            .find_map(Result::ok)
            .map(|json| json.0)
            .unwrap();
        assert_eq!(successful_board.rev, 6);
        let has_card_a = successful_board.get_card("card-a").is_some();
        let has_card_b = successful_board.get_card("card-b").is_some();
        assert_ne!(has_card_a, has_card_b);

        let stored = storage::load_board(gcx, "task-concurrent").await.unwrap();
        assert_eq!(stored.rev, 6);
        assert_eq!(stored.cards.len(), 1);
        assert_eq!(stored.get_card("card-a").is_some(), has_card_a);
        assert_eq!(stored.get_card("card-b").is_some(), has_card_b);
    }

    #[tokio::test]
    async fn board_patch_add_comment_persists() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = setup_task(temp.path(), "task-comment").await;
        let created = handle_patch_board(
            State(app(gcx.clone())),
            Path("task-comment".to_string()),
            Json(create_card_request(0, "card-a")),
        )
        .await
        .unwrap()
        .0;
        assert!(created.get_card("card-a").is_some());

        let board = handle_patch_board(
            State(app(gcx.clone())),
            Path("task-comment".to_string()),
            Json(UpdateBoardRequest {
                rev: 1,
                patch: BoardPatch::AddComment {
                    card_id: "card-a".to_string(),
                    body: "Looks good from the tiny chaos desk.".to_string(),
                    author_role: "planner".to_string(),
                    author_id: Some("planner-chat".to_string()),
                    reply_to: None,
                },
            }),
        )
        .await
        .unwrap()
        .0;

        assert_eq!(board.rev, 2);
        let stored = storage::load_board(gcx, "task-comment").await.unwrap();
        let comment = &stored.get_card("card-a").unwrap().comments[0];
        assert_eq!(comment.author_role, "planner");
        assert_eq!(comment.author_id.as_deref(), Some("planner-chat"));
        assert_eq!(comment.body, "Looks good from the tiny chaos desk.");
        assert!(comment.reply_to.is_none());
        assert_eq!(comment.id.len(), 36);
        assert!(Uuid::parse_str(&comment.id).is_ok());
    }

    #[tokio::test]
    async fn comment_routes_preserve_opaque_card_identity_and_task_scope() {
        use axum::http::Request;
        use tower::ServiceExt;

        async fn post(router: &axum::Router, uri: &str, body: Value) -> (StatusCode, Vec<u8>) {
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(uri)
                        .header("content-type", "application/json")
                        .body(Body::from(body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let bytes = hyper::body::to_bytes(response.into_body()).await.unwrap();
            (status, bytes.to_vec())
        }

        let temp = tempfile::tempdir().unwrap();
        let task_id = "task-opaque-comments";
        let gcx = setup_task(temp.path(), task_id).await;
        let long_id = "legacy".repeat(50);
        let card_ids = [
            ".",
            "..",
            "A/B",
            "x?y",
            " x?y&card_id=control#%2F+ ",
            &long_id,
        ];
        let mut board = storage::load_board(gcx.clone(), task_id).await.unwrap();
        for card_id in card_ids.iter().copied().chain(["control"]) {
            board = handle_patch_board(
                State(app(gcx.clone())),
                Path(task_id.to_string()),
                Json(create_card_request(board.rev, card_id)),
            )
            .await
            .unwrap()
            .0;
            assert_eq!(board.get_card(card_id).unwrap().id, card_id);
        }
        let (board, _) = storage::update_board_atomic(gcx.clone(), task_id, |board| {
            board.owner_chat_id = Some("planner-opaque".into());
            comments::add_comment_to_board(
                board,
                CreateCardComment {
                    card_id: "control".into(),
                    body: "Existing control comment".into(),
                    author_role: "user".into(),
                    author_id: None,
                    reply_to: None,
                },
            )?;
            Ok(())
        })
        .await
        .unwrap();
        let control = serde_json::to_value(board.get_card("control").unwrap()).unwrap();
        assert_eq!(board.get_card("control").unwrap().comments.len(), 1);
        let foreign = storage::create_task(gcx.clone(), "Foreign task")
            .await
            .unwrap();
        let mut foreign_board = board.clone();
        foreign_board.card_attempt_generations.clear();
        foreign_board.get_card_mut("control").unwrap().id = "foreign-only".into();
        storage::save_board_checked(gcx.clone(), &foreign.id, 0, &foreign_board)
            .await
            .unwrap();
        let foreign_before =
            serde_json::to_value(storage::load_board(gcx.clone(), &foreign.id).await.unwrap())
                .unwrap();
        assert!(foreign_before["cards"]
            .as_array()
            .unwrap()
            .iter()
            .any(|card| {
                card["id"] == "foreign-only" && card["comments"].as_array().unwrap().len() == 1
            }));
        let router = crate::http::routers::make_refact_http_server(app(gcx.clone()));
        let uri = format!(
            "/v1/tasks/{task_id}/cards/comments?card_id=control&task_id={}",
            foreign.id
        );
        let mut expected_rev = board.rev;
        for card_id in card_ids {
            let (status, bytes) = post(&router, &uri, json!({
                "card_id": card_id, "body": format!("Comment on {card_id}"), "author_role": "user",
            })).await;
            assert_eq!(status, StatusCode::OK, "card {card_id}");
            let returned: TaskBoard = serde_json::from_slice(&bytes).unwrap();
            expected_rev += 1;
            assert_eq!(returned.rev, expected_rev);
            assert_eq!(returned.owner_chat_id.as_deref(), Some("planner-opaque"));
            let target = returned.get_card(card_id).unwrap();
            assert_eq!(target.comments.len(), 1);
            assert_eq!(
                target.comments[0].body,
                format!("Comment on {card_id}").trim()
            );
            assert_eq!(
                serde_json::to_value(returned.get_card("control").unwrap()).unwrap(),
                control
            );
        }
        let (status, _) = post(
            &router,
            &format!("/v1/tasks/{task_id}/cards/A%2FB/comments"),
            json!({
                "body": "Legacy path comment", "author_role": "user"
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        expected_rev += 1;
        let before_rejections = storage::load_board(gcx.clone(), task_id).await.unwrap();
        assert_eq!(before_rejections.rev, expected_rev);
        assert_eq!(
            before_rejections.get_card("A/B").unwrap().comments[1].body,
            "Legacy path comment"
        );
        for (card_id, expected) in [
            ("foreign-only", StatusCode::NOT_FOUND),
            ("", StatusCode::BAD_REQUEST),
        ] {
            let (status, _) = post(
                &router,
                &uri,
                json!({
                    "card_id": card_id, "body": "Must not be written", "author_role": "user"
                }),
            )
            .await;
            assert_eq!(status, expected, "card {card_id}");
        }
        let (status, _) = post(
            &router,
            &uri,
            json!({
                "body": "Missing target", "author_role": "user"
            }),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let (status, _) = post(
            &router,
            &uri,
            json!({
                "card_id": "x".repeat(15 * 1024 * 1024),
                "body": "Over transport limit", "author_role": "user"
            }),
        )
        .await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        let stored = storage::load_board(gcx.clone(), task_id).await.unwrap();
        assert_eq!(
            serde_json::to_value(&stored).unwrap(),
            serde_json::to_value(before_rejections).unwrap()
        );
        assert_eq!(
            serde_json::to_value(stored.get_card("control").unwrap()).unwrap(),
            control
        );
        assert_eq!(
            serde_json::to_value(storage::load_board(gcx, &foreign.id).await.unwrap()).unwrap(),
            foreign_before
        );
    }

    #[tokio::test]
    async fn add_comment_rejects_whitespace_only_body() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = setup_task(temp.path(), "task-ws-body").await;
        let _ = handle_patch_board(
            State(app(gcx.clone())),
            Path("task-ws-body".to_string()),
            Json(create_card_request(0, "card-a")),
        )
        .await
        .unwrap();

        let result = handle_patch_board(
            State(app(gcx.clone())),
            Path("task-ws-body".to_string()),
            Json(UpdateBoardRequest {
                rev: 1,
                patch: BoardPatch::AddComment {
                    card_id: "card-a".to_string(),
                    body: "   \t\n  ".to_string(),
                    author_role: "user".to_string(),
                    author_id: None,
                    reply_to: None,
                },
            }),
        )
        .await;

        assert_eq!(status(result), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn add_comment_validates_author_role_enum() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = setup_task(temp.path(), "task-role-enum").await;
        let _ = handle_patch_board(
            State(app(gcx.clone())),
            Path("task-role-enum".to_string()),
            Json(create_card_request(0, "card-a")),
        )
        .await
        .unwrap();

        let result = handle_patch_board(
            State(app(gcx.clone())),
            Path("task-role-enum".to_string()),
            Json(UpdateBoardRequest {
                rev: 1,
                patch: BoardPatch::AddComment {
                    card_id: "card-a".to_string(),
                    body: "Hello.".to_string(),
                    author_role: "invalid_role".to_string(),
                    author_id: None,
                    reply_to: None,
                },
            }),
        )
        .await;

        assert_eq!(status(result), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn add_comment_rejects_unknown_reply_to() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = setup_task(temp.path(), "task-reply-to").await;
        let _ = handle_patch_board(
            State(app(gcx.clone())),
            Path("task-reply-to".to_string()),
            Json(create_card_request(0, "card-a")),
        )
        .await
        .unwrap();

        let result = handle_patch_board(
            State(app(gcx.clone())),
            Path("task-reply-to".to_string()),
            Json(UpdateBoardRequest {
                rev: 1,
                patch: BoardPatch::AddComment {
                    card_id: "card-a".to_string(),
                    body: "Reply to nothing.".to_string(),
                    author_role: "user".to_string(),
                    author_id: None,
                    reply_to: Some("nonexistent-id".to_string()),
                },
            }),
        )
        .await;

        assert_eq!(status(result), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn delete_attested_card_prunes_metadata_before_reusing_id() {
        let temp = tempfile::tempdir().unwrap();
        let task_id = "task-del-attested";
        let gcx = setup_task(temp.path(), task_id).await;
        let _ = handle_patch_board(
            State(app(gcx.clone())),
            Path(task_id.to_string()),
            Json(create_card_request(0, "card-a")),
        )
        .await
        .unwrap();
        let (reviewed, ()) = storage::update_board_atomic(gcx.clone(), task_id, |board| {
            let report = crate::tasks::types::VerifierReport {
                passed: true,
                ..Default::default()
            };
            board.owner_chat_id = Some("planner-chat".into());
            board.reviewer_chat_ids = vec!["reviewer-chat".into()];
            let card = board.get_card_mut("card-a").unwrap();
            card.column = "done".into();
            card.verifier_report = Some(report.clone());
            board.attest_review("card-a", "reviewer-chat", &report, "t0".into(), false)?;
            board
                .claim_card("card-a", "agent-chat", "key", "t0".into())
                .unwrap();
            board
                .record_dependency_override("card-a", "planner-chat", "verified", "t0".into())
                .unwrap();
            board
                .finalize_card("card-a", "planner-chat", false, "t0".into())
                .unwrap();
            Ok(())
        })
        .await
        .unwrap();

        let Json(deleted) = handle_patch_board(
            State(app(gcx.clone())),
            Path(task_id.to_string()),
            Json(UpdateBoardRequest {
                rev: reviewed.rev,
                patch: BoardPatch::DeleteCard {
                    card_id: "card-a".into(),
                    force: None,
                },
            }),
        )
        .await
        .expect("deleting an attested and finalized card must persist");

        assert_eq!(deleted.rev, reviewed.rev + 1);
        assert!(deleted.get_card("card-a").is_none());
        assert!(deleted.review_attestations.is_empty());
        assert!(deleted.card_claims.is_empty());
        assert!(deleted.dependency_overrides.is_empty());
        assert!(deleted.card_outcomes.is_empty());
        let persisted = storage::load_board(gcx.clone(), task_id).await.unwrap();
        assert_eq!(
            serde_json::to_value(&persisted).unwrap(),
            serde_json::to_value(&deleted).unwrap()
        );

        let Json(recreated) = handle_patch_board(
            State(app(gcx.clone())),
            Path(task_id.to_string()),
            Json(create_card_request(deleted.rev, "card-a")),
        )
        .await
        .unwrap();

        assert_eq!(recreated.rev, deleted.rev + 1);
        assert_eq!(recreated.get_card("card-a").unwrap().column, "planned");
        assert!(!recreated.card_is_finalized("card-a"));
        assert!(recreated.review_attestations.is_empty());
        assert!(recreated.card_claims.is_empty());
        assert!(recreated.dependency_overrides.is_empty());
        assert!(recreated.card_outcomes.is_empty());
        let persisted = storage::load_board(gcx, task_id).await.unwrap();
        assert_eq!(
            serde_json::to_value(&persisted).unwrap(),
            serde_json::to_value(&recreated).unwrap()
        );
    }

    #[tokio::test]
    async fn delete_card_refuses_active_agent_card_without_force() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = setup_task(temp.path(), "task-del-active").await;
        let _ = handle_patch_board(
            State(app(gcx.clone())),
            Path("task-del-active".to_string()),
            Json(create_card_request(0, "card-a")),
        )
        .await
        .unwrap();
        storage::update_board_atomic(gcx.clone(), "task-del-active", |board| {
            if let Some(card) = board.get_card_mut("card-a") {
                card.column = "doing".to_string();
                card.agent_chat_id = Some("agent-chat".to_string());
            }
            Ok(())
        })
        .await
        .unwrap();
        let board = storage::load_board(gcx.clone(), "task-del-active")
            .await
            .unwrap();

        let result = handle_patch_board(
            State(app(gcx.clone())),
            Path("task-del-active".to_string()),
            Json(UpdateBoardRequest {
                rev: board.rev,
                patch: BoardPatch::DeleteCard {
                    card_id: "card-a".to_string(),
                    force: None,
                },
            }),
        )
        .await;

        assert_eq!(status(result), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn delete_card_with_force_removes_active_agent_card() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = setup_task(temp.path(), "task-del-force").await;
        let _ = handle_patch_board(
            State(app(gcx.clone())),
            Path("task-del-force".to_string()),
            Json(create_card_request(0, "card-a")),
        )
        .await
        .unwrap();
        storage::update_board_atomic(gcx.clone(), "task-del-force", |board| {
            if let Some(card) = board.get_card_mut("card-a") {
                card.column = "doing".to_string();
                card.agent_chat_id = Some("agent-chat".to_string());
            }
            Ok(())
        })
        .await
        .unwrap();
        let board = storage::load_board(gcx.clone(), "task-del-force")
            .await
            .unwrap();

        let result = handle_patch_board(
            State(app(gcx.clone())),
            Path("task-del-force".to_string()),
            Json(UpdateBoardRequest {
                rev: board.rev,
                patch: BoardPatch::DeleteCard {
                    card_id: "card-a".to_string(),
                    force: Some(true),
                },
            }),
        )
        .await;

        assert!(result.is_ok());
        let board = storage::load_board(gcx, "task-del-force").await.unwrap();
        assert!(board.get_card("card-a").is_none());
    }

    #[tokio::test]
    async fn delete_task_refuses_active_worktree_without_force() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = setup_task(temp.path(), "task-del-wt").await;
        let _ = handle_patch_board(
            State(app(gcx.clone())),
            Path("task-del-wt".to_string()),
            Json(create_card_request(0, "card-wt")),
        )
        .await
        .unwrap();
        storage::update_board_atomic(gcx.clone(), "task-del-wt", |board| {
            if let Some(card) = board.get_card_mut("card-wt") {
                card.agent_worktree = Some("/tmp/worktree".to_string());
            }
            Ok(())
        })
        .await
        .unwrap();

        let result = handle_delete_task(
            State(app(gcx.clone())),
            Path("task-del-wt".to_string()),
            Query(DeleteTaskQuery {
                force: false,
            }),
        )
        .await;

        let (status_code, msg) = result.unwrap_err();
        assert_eq!(status_code, StatusCode::CONFLICT);
        assert!(msg.contains("card-wt"));
    }

    mod handle_delete_planner_chat {
        use super::*;

        #[tokio::test]
        async fn delete_planner_chat_rejected_when_live_agent_references_it() {
            let temp = tempfile::tempdir().unwrap();
            let gcx = setup_task(temp.path(), "task-1").await;
            save_planner(gcx.clone(), "task-1", "planner-chat").await;
            insert_live_agent_session(
                gcx.clone(),
                "task-1",
                "agent-chat",
                "agent-1",
                Some("card-a"),
                "planner-chat",
            )
            .await;
            let planner_path = temp
                .path()
                .join(".refact/tasks/task-1/trajectories/planner/planner-chat.json");

            let result = handle_delete_planner_chat(
                State(app(gcx)),
                Path(("task-1".to_string(), "planner-chat".to_string())),
                no_force(),
            )
            .await;
            let (status, body) = delete_error_body(result);

            assert_eq!(status, StatusCode::CONFLICT);
            assert_eq!(
                body["error"],
                "planner chat has active or persisted agent references"
            );
            assert_eq!(body["hint"], "Pass ?force=true to delete anyway.");
            assert_eq!(body["agent_refs"][0]["chat_id"], "agent-chat");
            assert_eq!(body["agent_refs"][0]["card_id"], "card-a");
            assert_eq!(body["agent_refs"][0]["source"], "live");
            assert!(planner_path.exists());
        }

        #[tokio::test]
        async fn delete_planner_chat_rejected_when_persisted_agent_references_it() {
            let temp = tempfile::tempdir().unwrap();
            let gcx = setup_task(temp.path(), "task-1").await;
            save_planner(gcx.clone(), "task-1", "planner-chat").await;
            save_agent(
                gcx.clone(),
                "task-1",
                "agent-chat",
                "agent-1",
                Some("card-a"),
                "planner-chat",
            )
            .await;
            let planner_path = temp
                .path()
                .join(".refact/tasks/task-1/trajectories/planner/planner-chat.json");

            let result = handle_delete_planner_chat(
                State(app(gcx)),
                Path(("task-1".to_string(), "planner-chat".to_string())),
                no_force(),
            )
            .await;
            let (status, body) = delete_error_body(result);

            assert_eq!(status, StatusCode::CONFLICT);
            assert_eq!(body["agent_refs"].as_array().unwrap().len(), 1);
            assert_eq!(body["agent_refs"][0]["chat_id"], "agent-chat");
            assert_eq!(body["agent_refs"][0]["card_id"], "card-a");
            assert_eq!(body["agent_refs"][0]["source"], "persisted");
            assert!(planner_path.exists());
        }

        #[tokio::test]
        async fn delete_planner_chat_force_true_proceeds_with_warning_and_status_update() {
            let temp = tempfile::tempdir().unwrap();
            let gcx = setup_task(temp.path(), "task-1").await;
            save_planner(gcx.clone(), "task-1", "planner-chat").await;
            let _ = handle_patch_board(
                State(app(gcx.clone())),
                Path("task-1".to_string()),
                Json(create_card_request(0, "card-a")),
            )
            .await
            .unwrap();
            save_agent(
                gcx.clone(),
                "task-1",
                "agent-chat",
                "agent-1",
                Some("card-a"),
                "planner-chat",
            )
            .await;
            let planner_path = temp
                .path()
                .join(".refact/tasks/task-1/trajectories/planner/planner-chat.json");

            let result = handle_delete_planner_chat(
                State(app(gcx.clone())),
                Path(("task-1".to_string(), "planner-chat".to_string())),
                force(),
            )
            .await;

            assert!(result.is_ok());
            assert!(!planner_path.exists());
            let board = storage::load_board(gcx, "task-1").await.unwrap();
            let card = board.get_card("card-a").unwrap();
            let status_update = card.status_updates.last().unwrap();
            assert_eq!(
            status_update.message,
            "Planner chat planner-chat deleted while this agent still referenced it; planner_chat_id link is now dangling."
        );
        }

        #[tokio::test]
        async fn delete_planner_chat_with_no_refs_succeeds_without_force() {
            let temp = tempfile::tempdir().unwrap();
            let gcx = setup_task(temp.path(), "task-1").await;
            save_planner(gcx.clone(), "task-1", "planner-chat").await;
            let planner_path = temp
                .path()
                .join(".refact/tasks/task-1/trajectories/planner/planner-chat.json");
            assert!(planner_path.exists());

            let result = handle_delete_planner_chat(
                State(app(gcx)),
                Path(("task-1".to_string(), "planner-chat".to_string())),
                no_force(),
            )
            .await;

            assert!(result.is_ok());
            assert!(!planner_path.exists());
        }
    }

    #[tokio::test]
    async fn delete_planner_chat_rejects_other_task() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = setup_task(temp.path(), "task-1").await;
        storage::create_task(gcx.clone(), "other task")
            .await
            .unwrap();
        let task_2_path = temp.path().join(".refact/tasks/task-2");
        let created_task_path = std::fs::read_dir(temp.path().join(".refact/tasks"))
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| {
                path.file_name().and_then(|name| name.to_str()) != Some("task-1")
                    && path.join("meta.yaml").exists()
            })
            .unwrap();
        std::fs::rename(&created_task_path, &task_2_path).unwrap();
        let meta_path = task_2_path.join("meta.yaml");
        let mut meta: TaskMeta =
            serde_yaml::from_str(&std::fs::read_to_string(&meta_path).unwrap()).unwrap();
        meta.id = "task-2".to_string();
        std::fs::write(&meta_path, serde_yaml::to_string(&meta).unwrap()).unwrap();
        save_snapshot(
            gcx.clone(),
            snapshot("shared-chat", "task-2", "planner", None, None, None),
        )
        .await;

        let result = handle_delete_planner_chat(
            State(app(gcx)),
            Path(("task-1".to_string(), "shared-chat".to_string())),
            no_force(),
        )
        .await;

        assert_eq!(delete_status(result), StatusCode::FORBIDDEN);
        assert!(temp
            .path()
            .join(".refact/tasks/task-2/trajectories/planner/shared-chat.json")
            .exists());
    }

    #[tokio::test]
    async fn delete_planner_chat_rejects_traversal() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = setup_task(temp.path(), "task-1").await;

        let result = handle_delete_planner_chat(
            State(app(gcx)),
            Path(("task-1".to_string(), "../../etc/passwd".to_string())),
            no_force(),
        )
        .await;

        assert_eq!(delete_status(result), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn delete_planner_chat_rejects_invalid_chat_id() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = setup_task(temp.path(), "task-1").await;

        let result = handle_delete_planner_chat(
            State(app(gcx)),
            Path(("task-1".to_string(), "bad.chat".to_string())),
            no_force(),
        )
        .await;

        assert_eq!(delete_status(result), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn document_mutations_refuse_missing_files_but_surface_read_faults() {
        let temp = tempfile::tempdir().unwrap();
        let task_id = "doc-mutation-status";
        let gcx = setup_task(temp.path(), task_id).await;
        let documents = temp
            .path()
            .join(".refact/tasks")
            .join(task_id)
            .join("documents");
        let broken = documents.join("broken.md");
        std::fs::create_dir_all(&broken).unwrap();

        for (task, slug, status) in [
            ("absent-task", "missing", StatusCode::NOT_FOUND),
            (task_id, "missing", StatusCode::NOT_FOUND),
            (task_id, "broken", StatusCode::INTERNAL_SERVER_ERROR),
        ] {
            let state = State(app(gcx.clone()));
            let path = Path((task.to_string(), slug.to_string()));
            let append = handle_append_task_document(
                state.clone(),
                Path(path.0.clone()),
                Json(AppendTaskDocumentRequest {
                    section: "Change".into(),
                }),
            )
            .await
            .unwrap_err();
            let pin = handle_pin_task_document(
                state,
                path,
                Json(PinTaskDocumentRequest {
                    pinned: true,
                }),
            )
            .await
            .unwrap_err();
            assert_eq!(append.status(), status, "append {task}/{slug}");
            assert_eq!(pin.status(), status, "pin {task}/{slug}");
        }
        assert!(!documents.join("missing.md").exists());
        assert!(broken.is_dir());
    }

    #[tokio::test]
    async fn memory_mutations_only_resolve_active_files_and_preserve_io_failures() {
        let temp = tempfile::tempdir().unwrap();
        let task_id = "memory-mutation-status";
        let gcx = setup_task(temp.path(), task_id).await;
        let memories = temp
            .path()
            .join(".refact/tasks")
            .join(task_id)
            .join("memories");
        std::fs::create_dir_all(&memories).unwrap();
        let path = |name: &str| Path((task_id.to_string(), name.to_string()));
        let state = State(app(gcx));
        let pin = |name| {
            handle_pin_task_memory(
                state.clone(),
                path(name),
                Json(PinTaskMemoryRequest {
                    pinned: true,
                }),
            )
        };
        let archive = |name| handle_archive_task_memory(state.clone(), path(name));
        assert_eq!(pin("absent.md").await.unwrap_err().0, StatusCode::NOT_FOUND);
        assert_eq!(
            archive("absent.md").await.unwrap_err().0,
            StatusCode::NOT_FOUND
        );
        let missing = || Path(("absent-task".to_string(), "absent.md".to_string()));
        assert_eq!(
            handle_pin_task_memory(
                state.clone(),
                missing(),
                Json(PinTaskMemoryRequest {
                    pinned: true
                })
            )
            .await
            .unwrap_err()
            .0,
            StatusCode::NOT_FOUND,
        );
        assert_eq!(
            handle_archive_task_memory(state.clone(), missing())
                .await
                .unwrap_err()
                .0,
            StatusCode::NOT_FOUND,
        );

        let filename = "fixture.md";
        std::fs::write(
            memories.join(filename),
            "---\nrole: agents\n---\n\nA memory.\n",
        )
        .unwrap();
        let archived = archive(filename).await.unwrap().0;
        assert_eq!(archived.archived_filename, filename);
        let archived_path = memories.join("archived").join(filename);
        let archived_bytes = std::fs::read(&archived_path).unwrap();
        assert_eq!(
            archive(filename).await.unwrap_err().0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(pin(filename).await.unwrap_err().0, StatusCode::NOT_FOUND);
        assert!(!memories.join(filename).exists());
        assert_eq!(std::fs::read(&archived_path).unwrap(), archived_bytes);

        std::fs::rename(&memories, memories.with_extension("saved")).unwrap();
        std::fs::write(&memories, "not a directory").unwrap();
        assert_eq!(
            pin(filename).await.unwrap_err().0,
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            archive(filename).await.unwrap_err().0,
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            std::fs::read_to_string(memories).unwrap(),
            "not a directory"
        );
    }

    #[tokio::test]
    async fn handle_pin_task_document_returns_detail() {
        use crate::tools::tool_task_documents::CreateDocumentRequest;
        let temp = tempfile::tempdir().unwrap();
        let gcx = setup_task(temp.path(), "task-doc-pin").await;
        let _ = handle_create_task_document(
            State(app(gcx.clone())),
            Path("task-doc-pin".to_string()),
            Json(CreateDocumentRequest {
                slug: "pin-plan".to_string(),
                name: "Pin Plan".to_string(),
                kind: "plan".to_string(),
                content: "body text".to_string(),
                pinned: Some(false),
                relevant_cards: None,
            }),
        )
        .await
        .unwrap();

        let result = handle_pin_task_document(
            State(app(gcx.clone())),
            Path(("task-doc-pin".to_string(), "pin-plan".to_string())),
            Json(PinTaskDocumentRequest {
                pinned: true,
            }),
        )
        .await
        .unwrap();

        assert_eq!(result.0.slug, "pin-plan");
        assert_eq!(result.0.content, "body text");
        assert!(result.0.pinned);
        assert_eq!(result.0.version, 2);
    }

    #[tokio::test]
    async fn handle_update_task_document_concurrent_same_version_one_winner() {
        let temp = tempfile::tempdir().unwrap();
        let task_id = "task-doc-concurrent";
        let gcx = setup_task(temp.path(), task_id).await;
        handle_create_task_document(
            State(app(gcx.clone())),
            Path(task_id.to_string()),
            Json(CreateDocumentRequest {
                slug: "shared".to_string(),
                name: "Shared".to_string(),
                kind: "spec".to_string(),
                content: "original".to_string(),
                pinned: Some(false),
                relevant_cards: None,
            }),
        )
        .await
        .unwrap();
        let mut events = gcx.task_events_tx.as_ref().unwrap().subscribe();
        let sequence_before = gcx.task_events_seq.as_ref().unwrap().load(Ordering::SeqCst);
        let barrier = Arc::new(tokio::sync::Barrier::new(3));
        let write = |content: &'static str, pinned: bool| {
            let gcx = gcx.clone();
            let barrier = barrier.clone();
            tokio::spawn(async move {
                barrier.wait().await;
                handle_update_task_document(
                    State(app(gcx)),
                    Path((task_id.to_string(), "shared".to_string())),
                    Json(UpdateTaskDocumentRequest {
                        content: content.to_string(),
                        pinned: Some(pinned),
                        expected_version: Some(1),
                    }),
                )
                .await
            })
        };
        let mut first = write("first body", true);
        let mut second = write("second body", false);
        let results = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let (first, second, _) = tokio::join!(&mut first, &mut second, barrier.wait());
            (first.unwrap(), second.unwrap())
        })
        .await;
        let (winner, conflict) = match results {
            Ok((Ok(Json(winner)), Err(conflict))) | Ok((Err(conflict), Ok(Json(winner)))) => {
                (winner, conflict)
            }
            Ok(other) => panic!("expected one document winner and one conflict: {:?}", other),
            Err(_) => {
                first.abort();
                second.abort();
                let _ = tokio::join!(first, second);
                panic!("document mutations did not complete");
            }
        };
        assert_eq!(winner.version, 2);
        assert!(
            (winner.content == "first body" && winner.pinned)
                || (winner.content == "second body" && !winner.pinned)
        );
        assert_eq!(conflict.status(), StatusCode::CONFLICT);
        let body = hyper::body::to_bytes(conflict.into_body()).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({
                "code": "task_document_version_conflict",
                "expected_version": 1,
                "actual_version": 2,
            })
        );
        let stored = get_task_document_for_api(gcx.clone(), task_id, "shared", None)
            .await
            .unwrap();
        assert_eq!(stored.version, 2);
        assert_eq!(stored.content, winner.content);
        assert_eq!(stored.pinned, winner.pinned);
        let history = history_task_document_for_api(gcx.clone(), task_id, "shared")
            .await
            .unwrap();
        assert_eq!(history.history.len(), 1);
        assert_eq!(history.history[0].version, 1);
        let old = get_task_document_for_api(gcx.clone(), task_id, "shared", Some(1))
            .await
            .unwrap();
        assert_eq!(old.content, "original");
        assert!(!old.pinned);
        let event = events.try_recv().unwrap();
        assert_eq!(event.seq, sequence_before);
        assert!(matches!(event.event,
            TaskEvent::TaskDocumentChanged { task_id: id, slug: Some(slug) }
                if id == task_id && slug == "shared"
        ));
        assert!(matches!(
            events.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        assert_eq!(
            gcx.task_events_seq.as_ref().unwrap().load(Ordering::SeqCst),
            sequence_before + 1
        );
    }

    #[tokio::test]
    async fn handle_update_task_document_accepts_pinned_in_same_request() {
        use crate::tools::tool_task_documents::CreateDocumentRequest;
        let temp = tempfile::tempdir().unwrap();
        let gcx = setup_task(temp.path(), "task-doc-update-pin").await;
        let _ = handle_create_task_document(
            State(app(gcx.clone())),
            Path("task-doc-update-pin".to_string()),
            Json(CreateDocumentRequest {
                slug: "combined-plan".to_string(),
                name: "Combined Plan".to_string(),
                kind: "plan".to_string(),
                content: "v1".to_string(),
                pinned: Some(true),
                relevant_cards: None,
            }),
        )
        .await
        .unwrap();

        let result = handle_update_task_document(
            State(app(gcx.clone())),
            Path((
                "task-doc-update-pin".to_string(),
                "combined-plan".to_string(),
            )),
            Json(UpdateTaskDocumentRequest {
                content: "v2".to_string(),
                pinned: Some(false),
                expected_version: Some(1),
            }),
        )
        .await
        .unwrap();

        assert_eq!(result.0.content, "v2");
        assert!(!result.0.pinned);
        assert_eq!(result.0.version, 2);
        let history = handle_history_task_document(
            State(app(gcx.clone())),
            Path((
                "task-doc-update-pin".to_string(),
                "combined-plan".to_string(),
            )),
        )
        .await
        .unwrap();
        assert_eq!(history.0.history.len(), 1);
        assert_eq!(history.0.history[0].version, 1);

        use crate::at_commands::at_commands::AtCommandsContext;
        use crate::tools::tool_task_documents::ToolDocPin;
        use crate::tools::tools_description::Tool;
        let context = AtCommandsContext::new_from_app(
            app(gcx.clone()),
            4096,
            20,
            false,
            vec![],
            "planner-chat".to_string(),
            None,
            "model".to_string(),
            Some(ChatTaskMeta {
                task_id: "task-doc-update-pin".to_string(),
                role: "planner".to_string(),
                agent_id: None,
                card_id: None,
                planner_chat_id: None,
            }),
            None,
        )
        .await;
        let mut tool = ToolDocPin::new();
        tool.tool_execute(
            Arc::new(tokio::sync::Mutex::new(context)),
            &"pin-call".to_string(),
            &std::collections::HashMap::from([
                ("slug".to_string(), json!("combined-plan")),
                ("pinned".to_string(), json!(true)),
            ]),
        )
        .await
        .unwrap();
        let mut events = gcx.task_events_tx.as_ref().unwrap().subscribe();
        let sequence_before = gcx.task_events_seq.as_ref().unwrap().load(Ordering::SeqCst);
        let conflict = handle_update_task_document(
            State(app(gcx.clone())),
            Path((
                "task-doc-update-pin".to_string(),
                "combined-plan".to_string(),
            )),
            Json(UpdateTaskDocumentRequest {
                content: "stale body".to_string(),
                pinned: Some(false),
                expected_version: Some(2),
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(conflict.status(), StatusCode::CONFLICT);
        assert_eq!(conflict.headers()["content-type"], "application/json");
        let body = hyper::body::to_bytes(conflict.into_body()).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({
                "code": "task_document_version_conflict",
                "expected_version": 2,
                "actual_version": 3,
            })
        );
        let current =
            get_task_document_for_api(gcx.clone(), "task-doc-update-pin", "combined-plan", None)
                .await
                .unwrap();
        assert_eq!(current.version, 3);
        assert_eq!(current.content, "v2");
        assert!(current.pinned);
        assert!(matches!(
            events.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        assert_eq!(
            gcx.task_events_seq.as_ref().unwrap().load(Ordering::SeqCst),
            sequence_before
        );
        let history =
            history_task_document_for_api(gcx.clone(), "task-doc-update-pin", "combined-plan")
                .await
                .unwrap();
        assert_eq!(history.history.len(), 2);
        assert_eq!(history.history[1].version, 2);

        let legacy: UpdateTaskDocumentRequest = serde_json::from_value(json!({
            "content": "legacy body",
            "pinned": true,
        }))
        .unwrap();
        let result = handle_update_task_document(
            State(app(gcx)),
            Path((
                "task-doc-update-pin".to_string(),
                "combined-plan".to_string(),
            )),
            Json(legacy),
        )
        .await
        .unwrap();
        assert_eq!(result.0.version, 4);
        assert_eq!(result.0.content, "legacy body");
        assert!(result.0.pinned);
    }
}

#[derive(Deserialize, Default)]
pub struct TaskGoalQuery {
    #[serde(default)]
    include_history: bool,
}

pub async fn handle_get_task_goal(
    State(app): State<AppState>,
    Path(task_id): Path<String>,
    Query(query): Query<TaskGoalQuery>,
) -> Result<Json<Option<refact_chat_api::GoalSnapshot>>, (StatusCode, String)> {
    let record = crate::tasks::goal::resolve_task_goal(app.gcx.clone(), &task_id)
        .await
        .map_err(|error| (StatusCode::CONFLICT, error))?;
    Ok(Json(record.and_then(|record| {
        let mut snapshot = record.snapshot(&task_id)?;
        snapshot.plan = crate::chat::goal_role::current_goal_plan(
            &record.messages,
            crate::runtime_settings::plan_projection_limits(),
            query.include_history,
        );
        Some(snapshot)
    })))
}
