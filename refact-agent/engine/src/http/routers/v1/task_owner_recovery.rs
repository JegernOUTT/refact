use std::collections::HashMap;
use std::path::{Path as FsPath, PathBuf};
use std::sync::{LazyLock, Mutex, Weak};
use std::time::{Duration, Instant};

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::app_state::AppState;
use crate::global_context::GlobalContext;
use crate::tasks::board_lock::BoardLockGuard;
use crate::tasks::custody::{self, PlannerOwnerState};
use crate::tasks::{storage, types::TaskBoard};

type ApiError = (StatusCode, Json<Value>);

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    expected_owner_chat_id: String,
    expected_owner_epoch: u64,
    target_chat_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ApplyRequest {
    expected_owner_chat_id: String,
    expected_owner_epoch: u64,
    target_chat_id: String,
    confirmation_token: String,
}

struct Confirmation {
    worker: Weak<GlobalContext>,
    dir: PathBuf,
    request: Request,
    expires: Instant,
}

static CONFIRMATIONS: LazyLock<Mutex<HashMap<String, Confirmation>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn error(status: StatusCode, code: &str, message: impl Into<String>) -> ApiError {
    (status, Json(json!({"code": code, "error": message.into()})))
}

fn storage_error(message: impl Into<String>) -> ApiError {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "owner_recovery_failed",
        message,
    )
}

async fn authenticate(
    app: &AppState,
    headers: &HeaderMap,
    task: &str,
    method: &str,
    suffix: &str,
) -> Result<PathBuf, ApiError> {
    let forbidden = || {
        error(
            StatusCode::FORBIDDEN,
            "operator_required",
            "Operator authorization required",
        )
    };
    if storage::bound_task_active() || crate::file_activity::current_actor().is_some() {
        return Err(forbidden());
    }
    crate::buddy::operator_runtime::authenticated_operator_request(app, headers)
        .map_err(|_| forbidden())?;
    storage::validate_task_id(task).map_err(|_| forbidden())?;
    let cmdline = &app.gcx.cmdline;
    let receipt = headers
        .get(crate::daemon::proxy::RECOVERY_OPERATOR_HEADER)
        .and_then(|header| header.to_str().ok())
        .and_then(|receipt| uuid::Uuid::parse_str(receipt).ok())
        .ok_or_else(forbidden)?;
    let mut daemon = reqwest::Url::parse(&cmdline.daemon_endpoint).map_err(|_| forbidden())?;
    if daemon.scheme() != "http"
        || daemon.host_str() != Some("127.0.0.1")
        || cmdline.project_id.is_empty()
    {
        return Err(forbidden());
    }
    daemon.set_path("/daemon/v1/internal/board-owner-recovery/operator");
    daemon.set_query(None);
    daemon.set_fragment(None);
    let check = crate::daemon::proxy::RecoveryOperatorCheck {
        receipt,
        project: cmdline.project_id.clone(),
        operation: format!("{method} /v1/tasks/{task}/board/owner-recovery{suffix}"),
    };
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(2))
        .build()
        .map_err(|_| forbidden())?;
    let response = client
        .post(daemon)
        .bearer_auth(cmdline.daemon_auth_token.as_deref().ok_or_else(forbidden)?)
        .json(&check)
        .send()
        .await
        .map_err(|_| forbidden())?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(forbidden());
    }
    response.json::<PathBuf>().await.map_err(|_| forbidden())
}

async fn lock_board(
    app: &AppState,
    task: &str,
    project_root: &FsPath,
) -> Result<(BoardLockGuard, TaskBoard), ApiError> {
    storage::load_task_meta(app.gcx.clone(), task)
        .await
        .map_err(|message| error(StatusCode::NOT_FOUND, "task_not_found", message))?;
    let (dir, guard) = storage::locked_task_dir(app.gcx.clone(), task)
        .await
        .map_err(storage_error)?;
    let project_root =
        dunce::canonicalize(project_root).map_err(|e| storage_error(e.to_string()))?;
    if dir != project_root.join(".refact/tasks").join(task) {
        return Err(error(
            StatusCode::FORBIDDEN,
            "project_task_required",
            "Recovery is only available for tasks stored in this project",
        ));
    }
    for ancestor in dir.ancestors().take(3) {
        if !tokio::fs::symlink_metadata(ancestor)
            .await
            .map_err(|e| storage_error(e.to_string()))?
            .is_dir()
        {
            return Err(storage_error("Unsafe recovery task directory"));
        }
    }
    storage::require_regular_task_file(&dir.join("board.yaml"))
        .await
        .map_err(storage_error)?;
    storage::require_regular_task_file(&dir.join("meta.yaml"))
        .await
        .map_err(storage_error)?;
    let board = storage::load_board_locked(app.gcx.clone(), task, &guard)
        .await
        .map_err(storage_error)?;
    Ok((guard, board))
}

async fn check_request(
    app: &AppState,
    task: &str,
    dir: &FsPath,
    board: &TaskBoard,
    req: &Request,
) -> Result<(), ApiError> {
    if board.owner_chat_id.as_deref() != Some(&req.expected_owner_chat_id)
        || board.owner_epoch != req.expected_owner_epoch
    {
        return Err(error(
            StatusCode::CONFLICT,
            "owner_changed",
            "Board ownership changed; refresh and review it again",
        ));
    }
    let state = custody::planner_owner_state(&app.gcx, dir, task, board)
        .await
        .map_err(storage_error)?;
    if !matches!(
        state,
        PlannerOwnerState::Missing | PlannerOwnerState::Invalid
    ) {
        return Err(error(StatusCode::CONFLICT, "owner_not_recoverable", "The current owner is a valid planner, even if idle. Use normal planner handoff instead."));
    }
    if req.target_chat_id == req.expected_owner_chat_id
        || !custody::is_recovery_target(&app.gcx, dir, task, &req.target_chat_id)
            .await
            .map_err(storage_error)?
    {
        return Err(error(StatusCode::BAD_REQUEST, "invalid_target", "Select a newly created Task Planner chat for this task. Legacy or imported chats cannot be used for recovery."));
    }
    Ok(())
}

pub(super) async fn status(
    State(app): State<AppState>,
    Path(task): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let root = authenticate(&app, &headers, &task, "GET", "").await?;
    let (guard, board) = lock_board(&app, &task, &root).await?;
    let state = custody::planner_owner_state(&app.gcx, guard.dir(), &task, &board)
        .await
        .map_err(storage_error)?;
    Ok(Json(json!({
        "owner_chat_id": board.owner_chat_id,
        "owner_epoch": board.owner_epoch,
        "owner_state": state,
    })))
}

pub(super) async fn preview(
    State(app): State<AppState>,
    Path(task): Path<String>,
    headers: HeaderMap,
    Json(req): Json<Request>,
) -> Result<Json<Value>, ApiError> {
    let root = authenticate(&app, &headers, &task, "POST", "/preview").await?;
    prepare_recovery(&app, &task, &root, req).await
}

async fn prepare_recovery(
    app: &AppState,
    task: &str,
    root: &FsPath,
    req: Request,
) -> Result<Json<Value>, ApiError> {
    let (guard, board) = lock_board(app, task, root).await?;
    check_request(app, task, guard.dir(), &board, &req).await?;
    let token = uuid::Uuid::new_v4().to_string();
    let mut confirmations = CONFIRMATIONS
        .lock()
        .map_err(|_| storage_error("Operator confirmation store unavailable"))?;
    let now = Instant::now();
    confirmations.retain(|_, entry| entry.expires > now && entry.worker.strong_count() != 0);
    if confirmations.len() >= 256 {
        return Err(error(
            StatusCode::TOO_MANY_REQUESTS,
            "confirmation_limit",
            "Too many recovery previews; retry after they expire",
        ));
    }
    let result = Json(json!({
        "expected_owner_chat_id": req.expected_owner_chat_id,
        "expected_owner_epoch": req.expected_owner_epoch,
        "target_chat_id": req.target_chat_id,
        "confirmation_token": token,
    }));
    confirmations.insert(
        token,
        Confirmation {
            worker: std::sync::Arc::downgrade(&app.gcx),
            dir: guard.dir().to_owned(),
            request: req,
            expires: now + Duration::from_secs(120),
        },
    );
    Ok(result)
}

fn consume(app: &AppState, dir: &FsPath, req: &Request, token: &str) -> Result<(), ApiError> {
    let mut confirmations = CONFIRMATIONS
        .lock()
        .map_err(|_| storage_error("Operator confirmation store unavailable"))?;
    if confirmations.get(token).is_some_and(|entry| {
        entry.expires > Instant::now()
            && entry.dir == dir
            && entry.request == *req
            && entry.worker.ptr_eq(&std::sync::Arc::downgrade(&app.gcx))
    }) {
        confirmations.remove(token);
        return Ok(());
    }
    Err(error(
        StatusCode::FORBIDDEN,
        "confirmation_required",
        "Review and confirm the exact recovery again",
    ))
}

pub(super) async fn apply(
    State(app): State<AppState>,
    Path(task): Path<String>,
    headers: HeaderMap,
    Json(body): Json<ApplyRequest>,
) -> Result<Json<TaskBoard>, ApiError> {
    let root = authenticate(&app, &headers, &task, "POST", "").await?;
    apply_recovery(&app, &task, &root, body).await
}

async fn apply_recovery(
    app: &AppState,
    task: &str,
    root: &FsPath,
    body: ApplyRequest,
) -> Result<Json<TaskBoard>, ApiError> {
    let req = Request {
        expected_owner_chat_id: body.expected_owner_chat_id,
        expected_owner_epoch: body.expected_owner_epoch,
        target_chat_id: body.target_chat_id,
    };
    let (guard, board) = lock_board(app, task, root).await?;
    consume(app, guard.dir(), &req, &body.confirmation_token)?;
    check_request(app, task, guard.dir(), &board, &req).await?;
    let recovered =
        storage::commit_recovered_owner(app.gcx.clone(), task, guard, &board, &req.target_chat_id)
            .await
            .map_err(storage_error)?;
    if let Err(error) = custody::rebind_task_agents(app.gcx.clone(), task).await {
        tracing::warn!(%error, %task, "Committed recovery custody reconciliation deferred");
    }
    Ok(Json(recovered))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn worker(root: &FsPath, label: &str) -> AppState {
        let mut gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            root.join(format!("cache-{label}")),
            root.join(format!("config-{label}")),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.to_owned()];
        std::sync::Arc::get_mut(&mut gcx)
            .unwrap()
            .cmdline
            .daemon_auth_token = Some("worker-token".into());
        AppState::from_gcx(gcx).await
    }

    fn request(board: &TaskBoard, target: &str) -> Request {
        Request {
            expected_owner_chat_id: board.owner_chat_id.clone().unwrap(),
            expected_owner_epoch: board.owner_epoch,
            target_chat_id: target.into(),
        }
    }

    fn apply_body(request: &Request, token: &str) -> ApplyRequest {
        ApplyRequest {
            expected_owner_chat_id: request.expected_owner_chat_id.clone(),
            expected_owner_epoch: request.expected_owner_epoch,
            target_chat_id: request.target_chat_id.clone(),
            confirmation_token: token.to_owned(),
        }
    }

    #[tokio::test]
    async fn deleting_and_transferring_custody_serialize_in_both_orders() {
        use super::super::tasks::{handle_delete_planner_chat, DeletePlannerChatQuery};
        use axum::extract::Query;
        let tmp = tempfile::tempdir().unwrap();
        let app = worker(tmp.path(), "delete").await;
        let task = storage::create_task(app.gcx.clone(), "Transfer and delete")
            .await
            .unwrap()
            .id;
        let (owner, _) = storage::create_task_chat(app.gcx.clone(), &task, "task_planner")
            .await
            .ok()
            .unwrap();
        let (target, _) = storage::create_task_chat(app.gcx.clone(), &task, "task_planner")
            .await
            .ok()
            .unwrap();
        let (deleted, _) = storage::create_task_chat(app.gcx.clone(), &task, "task_planner")
            .await
            .ok()
            .unwrap();
        let delete = |chat: String, force| {
            handle_delete_planner_chat(
                State(app.clone()),
                Path((task.clone(), chat)),
                Query(DeletePlannerChatQuery {
                    force,
                }),
            )
        };
        let dir = storage::find_task_dir(app.gcx.clone(), &task)
            .await
            .unwrap();
        let board_path = dir.join("board.yaml");
        let before = tokio::fs::read(&board_path).await.unwrap();
        for force in [false, true] {
            assert_eq!(
                delete(owner.clone(), force).await.unwrap_err().1 .0["code"],
                "board_owner_delete_blocked"
            );
        }
        assert_eq!(tokio::fs::read(&board_path).await.unwrap(), before);
        assert_eq!(
            crate::chat::trajectories::delete_trajectory(&app, &owner)
                .await
                .unwrap_err()
                .status_code,
            StatusCode::CONFLICT
        );

        let (target_file, agent_file) = (
            dir.join("trajectories/planner")
                .join(format!("{target}.json")),
            dir.join("trajectories/agents/assigned/agent.json"),
        );
        tokio::fs::create_dir_all(agent_file.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(agent_file, json!({"chat_id":"agent", "task_meta":{"task_id": task, "planner_chat_id":target,"card_id":"T-1"}}).to_string()).await.unwrap();
        storage::update_board_atomic(app.gcx.clone(), &task, |board| {
            board.cards.push(
                serde_json::from_value(
                    json!({"id":"T-1","title":"Referenced","column":"planned","created_at":"test"}),
                )
                .unwrap(),
            );
            Ok(())
        })
        .await
        .unwrap();
        let (guard, board) = lock_board(&app, &task, tmp.path()).await.unwrap();
        let pending = std::sync::Arc::new(tokio::sync::Notify::new());
        let mut deletion = std::pin::pin!(
            storage::TASK_BOARD_LOCK_WAIT.scope(pending.clone(), delete(target.clone(), true))
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                res = &mut deletion => panic!("delete did not wait for board lock: {res:?}"),
                _ = pending.notified() => {},
            }
        })
        .await
        .unwrap();
        let committed =
            storage::commit_recovered_owner(app.gcx.clone(), &task, guard, &board, &target)
                .await
                .unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), deletion)
                .await
                .unwrap()
                .unwrap_err()
                .1
                 .0["code"],
            "board_owner_delete_blocked"
        );
        assert!(target_file.is_file());
        let after = storage::load_board(app.gcx.clone(), &task).await.unwrap();
        assert_eq!(after.rev, committed.rev);
        assert!(after.get_card("T-1").unwrap().status_updates.is_empty());

        delete(deleted.clone(), true).await.unwrap();
        assert!(crate::tasks::goal::move_planner_controller(
            app.gcx.clone(),
            &task,
            &target,
            &deleted
        )
        .await
        .is_err());
        assert_eq!(
            storage::load_board(app.gcx.clone(), &task)
                .await
                .unwrap()
                .owner_chat_id
                .as_deref(),
            Some(target.as_str())
        );
    }

    #[tokio::test]
    async fn recovery_requires_operator_transport_and_never_treats_idle_as_missing() {
        let temp = tempfile::tempdir().unwrap();
        let app = worker(temp.path(), "idle").await;
        let task = storage::create_task(app.gcx.clone(), "Idle owner")
            .await
            .unwrap()
            .id;
        let (guard, board) = lock_board(&app, &task, temp.path()).await.unwrap();
        assert_eq!(
            custody::planner_owner_state(&app.gcx, guard.dir(), &task, &board)
                .await
                .unwrap(),
            PlannerOwnerState::Unowned
        );
        drop(guard);
        let (owner, _) = storage::create_task_chat(app.gcx.clone(), &task, "task_planner")
            .await
            .ok()
            .unwrap();
        let (target, _) = storage::create_task_chat(app.gcx.clone(), &task, "task_planner")
            .await
            .ok()
            .unwrap();
        let (guard, board) = lock_board(&app, &task, temp.path()).await.unwrap();
        assert_eq!(board.owner_chat_id.as_deref(), Some(owner.as_str()));
        assert!(app.gcx.chat_sessions.read().await.get(&owner).is_none());
        assert_eq!(
            custody::planner_owner_state(&app.gcx, guard.dir(), &task, &board)
                .await
                .unwrap(),
            PlannerOwnerState::Available
        );
        drop(guard);
        let req = request(&board, &target);
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer worker-token".parse().unwrap());
        let denied = preview(
            State(app.clone()),
            Path(task.clone()),
            headers,
            Json(req.clone()),
        )
        .await
        .unwrap_err();
        assert_eq!(
            (denied.0, denied.1 .0["code"].as_str().unwrap()),
            (StatusCode::FORBIDDEN, "operator_required")
        );
        assert_eq!(
            prepare_recovery(&app, &task, temp.path(), req)
                .await
                .unwrap_err()
                .1
                 .0["code"],
            "owner_not_recoverable"
        );
        let other_root = tempfile::tempdir().unwrap();
        app.gcx
            .documents_state
            .workspace_folders
            .lock()
            .unwrap()
            .push(other_root.path().to_owned());
        assert_eq!(
            lock_board(&app, &task, other_root.path())
                .await
                .unwrap_err()
                .1
                 .0["code"],
            "project_task_required"
        );
        let (guard, board) = lock_board(&app, &task, temp.path()).await.unwrap();
        tokio::fs::write(guard.dir().join("trajectories/planner").join(format!("{owner}.json")), json!({"id":owner,"mode":"task_planner","messages":[{"role":42}],"task_meta":{"task_id":task,"role":"planner"}}).to_string()).await.unwrap();
        assert_eq!(
            custody::planner_owner_state(&app.gcx, guard.dir(), &task, &board)
                .await
                .unwrap(),
            PlannerOwnerState::Invalid
        );
    }

    #[tokio::test]
    async fn recovery_fences_stale_owner_epoch_and_keeps_board_and_goal_on_restart() {
        let temp = tempfile::tempdir().unwrap();
        let app = worker(temp.path(), "first").await;
        let task = storage::create_task(app.gcx.clone(), "Orphaned owner")
            .await
            .unwrap()
            .id;
        let dir = storage::find_task_dir(app.gcx.clone(), &task)
            .await
            .unwrap();
        let (_, ()) = storage::update_board_atomic(app.gcx.clone(), &task, |board| {
            board.try_transfer_owner("absent", 1).map_err(|e| e.to_string())?;
            board.cards.push(serde_json::from_value(json!({"id": "T-1", "title": "Keep me", "column":"doing", "created_at":"test", "agent_worktree":"/kept/worktree", "agent_branch":"retained-branch"})).unwrap());
            Ok(())
        }).await.unwrap();
        let goal_path = dir.join("goal.json");
        let goal_bytes = br#"{"revision":1,"messages":[],"ledger":[]}"#;
        tokio::fs::write(&goal_path, goal_bytes).await.unwrap();
        let (target, _) = storage::create_task_chat(app.gcx.clone(), &task, "task_planner")
            .await
            .ok()
            .unwrap();
        let other_task = storage::create_task(app.gcx.clone(), "Other project task")
            .await
            .unwrap()
            .id;
        let (other, _) = storage::create_task_chat(app.gcx.clone(), &other_task, "task_planner")
            .await
            .ok()
            .unwrap();
        let (guard, board) = lock_board(&app, &task, temp.path()).await.unwrap();
        assert_eq!(board.owner_chat_id.as_deref(), Some("absent"));
        assert_eq!(
            custody::planner_owner_state(&app.gcx, guard.dir(), &task, &board)
                .await
                .unwrap(),
            PlannerOwnerState::Missing
        );
        drop(guard);
        let req = request(&board, &target);
        let denied = prepare_recovery(&app, &task, temp.path(), request(&board, &other))
            .await
            .unwrap_err();
        assert_eq!(denied.1 .0["code"], "invalid_target");
        crate::chat::trajectories::save_initial_task_chat(
            app.gcx.clone(),
            "unregistered",
            "task_planner",
            crate::chat::types::TaskMeta {
                task_id: task.clone(),
                role: "planner".into(),
                ..Default::default()
            },
            Some(crate::chat::trajectories::NON_OWNING_PLANNER_CREATION),
        )
        .await
        .unwrap();
        assert_eq!(
            prepare_recovery(&app, &task, temp.path(), request(&board, "unregistered"))
                .await
                .unwrap_err()
                .1
                 .0["code"],
            "invalid_target"
        );
        let (removed, _) = storage::create_task_chat(app.gcx.clone(), &task, "task_planner")
            .await
            .ok()
            .unwrap();
        let removed_req = request(&board, &removed);
        let removed_preview = prepare_recovery(&app, &task, temp.path(), removed_req.clone())
            .await
            .unwrap();
        let removed_token = removed_preview.0["confirmation_token"].as_str().unwrap();
        crate::chat::trajectories::delete_trajectory(&app, &removed)
            .await
            .unwrap();
        assert_eq!(
            apply_recovery(
                &app,
                &task,
                temp.path(),
                apply_body(&removed_req, removed_token)
            )
            .await
            .unwrap_err()
            .1
             .0["code"],
            "invalid_target"
        );
        let old_preview = prepare_recovery(&app, &task, temp.path(), req.clone())
            .await
            .unwrap();
        let old_token = old_preview.0["confirmation_token"].as_str().unwrap();
        let (board, ()) = storage::update_board_atomic(app.gcx.clone(), &task, |board| {
            board
                .try_transfer_owner("invalid", 2)
                .map_err(|e| e.to_string())?;
            board
                .try_transfer_owner("absent", 3)
                .map_err(|e| e.to_string())?;
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(
            apply_recovery(&app, &task, temp.path(), apply_body(&req, old_token))
                .await
                .unwrap_err()
                .1
                 .0["code"],
            "owner_changed"
        );
        let owner_file = dir.join("trajectories/planner/absent.json");
        tokio::fs::write(&owner_file, br#"{"id":"absent","mode":"task_planner","messages":[],"task_meta":{"task_id":"foreign","role":"planner"}}"#).await.unwrap();
        let (guard, current) = lock_board(&app, &task, temp.path()).await.unwrap();
        assert_eq!(
            custody::planner_owner_state(&app.gcx, guard.dir(), &task, &current)
                .await
                .unwrap(),
            PlannerOwnerState::Invalid
        );
        drop(guard);
        let req = request(&board, &target);
        let preview = prepare_recovery(&app, &task, temp.path(), req.clone())
            .await
            .unwrap();
        let token = preview.0["confirmation_token"].as_str().unwrap();
        let mut wrong = req.clone();
        wrong.target_chat_id = other;
        assert_eq!(
            apply_recovery(&app, &task, temp.path(), apply_body(&wrong, token))
                .await
                .unwrap_err()
                .1
                 .0["code"],
            "confirmation_required"
        );
        let recovered = custody::REBIND_FAILURE
            .scope(
                true,
                apply_recovery(&app, &task, temp.path(), apply_body(&req, token)),
            )
            .await
            .unwrap()
            .0;
        assert_eq!(recovered.owner_chat_id.as_deref(), Some(target.as_str()));
        assert_eq!(recovered.owner_epoch, board.owner_epoch + 1);
        assert_eq!(recovered.rev, board.rev + 1);
        assert_eq!(
            recovered.owner_custody.last().unwrap().from.as_deref(),
            Some("absent")
        );
        assert_eq!(
            serde_json::to_value(&recovered.cards).unwrap(),
            serde_json::to_value(&board.cards).unwrap()
        );
        assert_eq!(
            apply_recovery(&app, &task, temp.path(), apply_body(&req, token))
                .await
                .unwrap_err()
                .1
                 .0["code"],
            "confirmation_required"
        );
        drop(app);
        let restarted = worker(temp.path(), "restarted").await;
        let (guard, current) = lock_board(&restarted, &task, temp.path()).await.unwrap();
        assert_eq!(
            serde_json::to_value(&current).unwrap(),
            serde_json::to_value(&recovered).unwrap()
        );
        assert_eq!(
            custody::planner_owner_state(&restarted.gcx, guard.dir(), &task, &current)
                .await
                .unwrap(),
            PlannerOwnerState::Available
        );
        assert_eq!(tokio::fs::read(goal_path).await.unwrap(), goal_bytes);
    }
}
