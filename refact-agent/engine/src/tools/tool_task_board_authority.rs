use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::Mutex as AMutex;

use crate::at_commands::at_commands::AtCommandsContext;
use crate::app_state::AppState;
use crate::call_validation::{ChatContent, ChatMessage, ContextEnum};
use crate::chat::internal_roles::{EventSubkind, event};
use crate::chat::types::{PendingDelivery, PushMode};
use crate::chat::trajectories::chat_id_is_planner_for_task;
use crate::tasks::storage;
use crate::tasks::types::BoardReviewPolicy;
use crate::tools::task_tool_helpers::{require_bound_planner_task, required_string};
use crate::tools::tools_description::{
    MatchConfirmDeny, MatchConfirmDenyResult, Tool, ToolDesc, ToolSource, ToolSourceType,
};

pub struct ToolTaskBoardAuthority;

impl ToolTaskBoardAuthority {
    pub fn new() -> Self {
        Self
    }
}

fn parse_policy(args: &HashMap<String, Value>) -> Result<BoardReviewPolicy, String> {
    match required_string(args, "review_policy")?.as_str() {
        "owner_allowed" => Ok(BoardReviewPolicy::OwnerAllowed),
        "independent_required" => Ok(BoardReviewPolicy::IndependentRequired),
        other => Err(format!(
            "Invalid review_policy '{other}'; expected owner_allowed or independent_required"
        )),
    }
}

async fn planner_context(
    ccx: &Arc<AMutex<AtCommandsContext>>,
    args: &HashMap<String, Value>,
) -> Result<(Arc<crate::global_context::GlobalContext>, String, String), String> {
    let task_id = require_bound_planner_task(ccx, args).await?;
    let ccx = ccx.lock().await;
    Ok((ccx.app.gcx.clone(), task_id, ccx.chat_id.clone()))
}

async fn verified_target(
    gcx: Arc<crate::global_context::GlobalContext>,
    task_id: &str,
    args: &HashMap<String, Value>,
) -> Result<String, String> {
    let target = required_string(args, "target_chat_id")?;
    if !chat_id_is_planner_for_task(gcx, &target, task_id).await {
        return Err(
            "target_chat_id is not an authenticated planner chat for this task".to_string(),
        );
    }
    Ok(target)
}

const AUTHORITY_NOTICE: &str = "task_board.authority";

type ToolResult = Result<(bool, Vec<ContextEnum>), String>;

fn result(call_id: &str, receipt: Value) -> ToolResult {
    Ok((
        false,
        vec![ContextEnum::ChatMessage(ChatMessage {
            role: "tool".into(),
            content: ChatContent::SimpleText(receipt.to_string()),
            tool_call_id: call_id.into(),
            ..Default::default()
        })],
    ))
}

async fn ownership_notice(
    app: AppState,
    task_id: &str,
    directory: &std::path::Path,
    source_root: &std::path::Path,
    recipient: &str,
    key: &str,
    payload: Value,
    text: String,
) -> Value {
    let delivery = PendingDelivery::with_id(
        key,
        vec![event(
            EventSubkind::SystemNotice,
            AUTHORITY_NOTICE,
            payload,
            text,
        )],
        PushMode::Append,
        AUTHORITY_NOTICE,
        false,
    );
    let task_id = task_id.to_owned();
    let directory = directory.to_path_buf();
    let source_root = source_root.to_path_buf();
    let config_tasks = app.gcx.config_dir.join("tasks");
    let admit = move |session: &crate::chat::types::ChatSession| {
        let valid =
            session.thread.task_meta.as_ref().is_some_and(|meta| {
                meta.role == "planner"
                    && meta.task_id == task_id
                    && meta.card_id.is_none()
                    && meta.agent_id.is_none()
                    && meta
                        .planner_chat_id
                        .as_deref()
                        .is_none_or(|id| id == session.chat_id)
            }) && crate::coordination::scope::session_source_root(session).is_some_and(|root| {
                [root.join(".refact/tasks"), config_tasks.clone()]
                    .iter()
                    .any(|tasks| {
                        dunce::canonicalize(tasks.join(&task_id)).ok().as_deref()
                            == Some(directory.as_path())
                    })
                    && dunce::canonicalize(root).ok().as_ref() == Some(&source_root)
            });
        if valid {
            Ok(())
        } else {
            Err("Recipient is not a planner on this board".into())
        }
    };
    match crate::chat::delivery::deliver_to_chat_admitted(app, recipient, delivery, &admit).await {
        Ok(receipt) => json!({"outcome": receipt.outcome, "delivery_id": receipt.delivery_id}),
        Err(error) => json!({"outcome": "not_delivered", "error": error}),
    }
}

fn request_board_transfer_prompt(target: &str, owner_epoch: u64) -> String {
    format!(
        "Transfer board ownership to planner {target} (expected owner epoch {owner_epoch}). Do not change cards or resume the goal as part of the transfer."
    )
}

async fn request_transfer(app: AppState, task_id: &str, actor: &str, call_id: &str) -> ToolResult {
    let gcx = app.gcx.clone();
    let binding = storage::bound_planner_binding(gcx.clone(), task_id, actor).await?;
    let (directory, board, state) = binding
        .scope(async {
            let (directory, guard) = storage::locked_task_dir(gcx.clone(), task_id).await?;
            if crate::tasks::custody::saved_task_planner_state(&directory, task_id, actor, false)
                .await?
                != crate::tasks::custody::PlannerOwnerState::Available
            {
                return Err(
                    "Open or save this Task Planner chat before requesting ownership".to_string(),
                );
            }
            let board = storage::load_board_locked(gcx.clone(), task_id, &guard).await?;
            let state =
                crate::tasks::custody::planner_owner_state(&gcx, &directory, task_id, &board)
                    .await?;
            Ok::<_, String>((directory, board, state))
        })
        .await?;
    let mut receipt = json!({
        "type": "task_board_authority", "action": "request_transfer", "changed": false,
        "task_id": task_id, "owner_chat_id": board.owner_chat_id, "target_chat_id": actor,
        "owner_epoch": board.owner_epoch, "rev": board.rev,
    });
    let Some(owner) = board.owner_chat_id.as_deref() else {
        receipt["next_step"] = json!(
            "No planner owns this board. Use claim_owner in this chat; no handoff is needed."
        );
        return result(call_id, receipt);
    };
    if owner == actor {
        receipt["next_step"] =
            json!("This chat already owns the board. Retry the original board operation.");
        return result(call_id, receipt);
    }
    if state != crate::tasks::custody::PlannerOwnerState::Available {
        receipt["next_step"] = json!(
            "The recorded owner is unavailable. Open Board → Review ownership to recover it."
        );
        return result(call_id, receipt);
    }
    let prompt = request_board_transfer_prompt(actor, board.owner_epoch);
    let notice = ownership_notice(
        app, task_id, &directory, binding.source_root(), owner,
        &format!("board-transfer-request:{task_id}:{}:{actor}", board.owner_epoch),
        json!({"kind": "transfer_requested", "task_id": task_id, "owner_chat_id": owner,
            "target_chat_id": actor, "owner_epoch": board.owner_epoch}),
        format!("Planner `{actor}` requested board ownership. Nothing changed. To approve, send this in this chat: {prompt}"),
    ).await;
    receipt["next_step"] = match notice["outcome"].as_str() {
        Some("delivered" | "queued") => {
            json!("Open Board → Open owning planner to approve. Ownership has not changed.")
        }
        Some("duplicate") => json!(
            "This request was already posted for the current owner. Open the owning planner and use the handoff prompt if needed. Ownership has not changed."
        ),
        _ => json!(
            "The notice could not be delivered. Open Board → Open owning planner and send the handoff prompt there, or use Review ownership if the owner is unavailable. Ownership has not changed."
        ),
    };
    receipt["notice"] = notice;
    receipt["handoff_prompt"] = json!(prompt);
    result(call_id, receipt)
}

#[async_trait]
impl Tool for ToolTaskBoardAuthority {
    async fn tool_execute(
        &mut self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        tool_call_id: &String,
        args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        let action = required_string(args, "action")?;
        let (gcx, task_id, actor) = planner_context(&ccx, args).await?;
        let app = ccx.lock().await.app.clone();
        if action == "request_transfer" {
            if args.contains_key("target_chat_id") || args.contains_key("expected_owner_epoch") {
                return Err(
                    "request_transfer always requests ownership for the current planner".into(),
                );
            }
            return request_transfer(app, &task_id, &actor, tool_call_id).await;
        }
        let target = match action.as_str() {
            "add_reviewer" | "remove_reviewer" | "transfer_owner" => {
                Some(verified_target(gcx.clone(), &task_id, args).await?)
            }
            "claim_owner" | "set_review_policy" | "get" | "override_dependencies" | "attest" => {
                None
            }
            other => return Err(format!("Unknown board authority action '{other}'")),
        };
        let policy = (action == "set_review_policy")
            .then(|| parse_policy(args))
            .transpose()?;
        if action == "get" {
            let board = storage::load_board(gcx, &task_id).await?;
            let receipt = json!({
                "type": "task_board_authority",
                "action": action,
                "changed": false,
                "task_id": task_id,
                "owner_chat_id": board.owner_chat_id,
                "reviewer_chat_ids": board.reviewer_chat_ids,
                "review_policy": board.review_policy,
                "target_chat_id": target,
                "rev": board.rev,
            });
            return Ok((
                false,
                vec![ContextEnum::ChatMessage(ChatMessage {
                    role: "tool".to_string(),
                    content: ChatContent::SimpleText(receipt.to_string()),
                    tool_call_id: tool_call_id.clone(),
                    ..Default::default()
                })],
            ));
        }
        if action == "override_dependencies" {
            let card_id = required_string(args, "card_id")?;
            let reason = required_string(args, "reason")?;
            let (board, unsatisfied) =
                storage::override_card_dependencies(gcx, &task_id, &card_id, &actor, &reason)
                    .await?;
            let receipt = json!({
                "type": "task_board_authority",
                "action": action,
                "changed": true,
                "task_id": task_id,
                "card_id": card_id,
                "overridden_by": actor,
                "reason": reason,
                "unsatisfied_dependencies": unsatisfied,
                "rev": board.rev,
            });
            return Ok((
                false,
                vec![ContextEnum::ChatMessage(ChatMessage {
                    role: "tool".to_string(),
                    content: ChatContent::SimpleText(receipt.to_string()),
                    tool_call_id: tool_call_id.clone(),
                    ..Default::default()
                })],
            ));
        }
        if action == "attest" {
            let card_id = required_string(args, "card_id")?;
            let (board, attestation) =
                storage::attest_card_review(gcx, &task_id, &card_id, &actor).await?;
            let receipt = json!({
                "type": "task_board_authority",
                "action": action,
                "task_id": task_id,
                "card_id": card_id,
                "reviewer_chat_id": attestation.reviewer_chat_id,
                "reviewed_at": attestation.reviewed_at,
                "rev": board.rev,
            });
            return Ok((
                false,
                vec![ContextEnum::ChatMessage(ChatMessage {
                    role: "tool".to_string(),
                    content: ChatContent::SimpleText(receipt.to_string()),
                    tool_call_id: tool_call_id.clone(),
                    ..Default::default()
                })],
            ));
        }
        let expected_owner_epoch = match args.get("expected_owner_epoch") {
            None => None,
            Some(value) if action == "transfer_owner" => Some(
                value
                    .as_u64()
                    .ok_or("expected_owner_epoch must be a nonnegative integer")?,
            ),
            Some(_) => return Err("expected_owner_epoch applies only to transfer_owner".into()),
        };
        let actor_for_update = actor.clone();
        let target_for_update = target.clone();
        let action_for_update = action.clone();
        let transfer_target = (action == "transfer_owner")
            .then_some(target.as_deref())
            .flatten();
        let binding = storage::bound_planner_binding(gcx.clone(), &task_id, &actor).await?;
        let update = storage::update_board_atomic_with_planner_binding(
            gcx.clone(),
            &binding,
            &actor,
            transfer_target,
            move |board, _| {
                match action_for_update.as_str() {
                    "claim_owner" => board.authorize_owner(&actor_for_update)?,
                    "add_reviewer" => {
                        board.require_owner(&actor_for_update)?;
                        let target = target_for_update.as_ref().expect("target validated");
                        if board.owner_chat_id.as_deref() == Some(target.as_str()) {
                            return Err(
                                "task board owner cannot also be an assigned reviewer".to_string()
                            );
                        }
                        if !board.reviewer_chat_ids.contains(target) {
                            board.reviewer_chat_ids.push(target.clone());
                        }
                    }
                    "remove_reviewer" => {
                        board.require_owner(&actor_for_update)?;
                        board.remove_reviewer(
                            target_for_update.as_deref().expect("target validated"),
                        );
                    }
                    "transfer_owner" => {
                        board.require_owner(&actor_for_update)?;
                        if expected_owner_epoch.is_some_and(|epoch| epoch != board.owner_epoch) {
                            return Err("Board ownership changed after this request. Inspect the current owner before approving a new transfer".into());
                        }
                        let target = target_for_update.as_ref().expect("target validated");
                        if target == &actor_for_update {
                            return Err("This planner already owns the board".into());
                        }
                        board.remove_reviewer(target);
                        board
                            .try_transfer_owner(
                                target,
                                chrono::Utc::now().timestamp_millis().max(0) as u64,
                            )
                            .map_err(|error| error.to_string())?;
                        board.clear_verifier_reports();
                    }
                    "set_review_policy" => {
                        board.require_owner(&actor_for_update)?;
                        board.review_policy = policy.expect("policy validated");
                        board.clear_verifier_reports();
                    }
                    _ => unreachable!(),
                }
                Ok(true)
            },
        ).await;
        let (board, changed) = match update {
            Ok(result) => result,
            Err(error)
                if matches!(action.as_str(), "claim_owner" | "transfer_owner")
                    && error == "task board mutation requires the owning planner chat" =>
            {
                let current = storage::bound_planner_binding(gcx.clone(), &task_id, &actor).await?;
                let board = current.scope(storage::load_board(gcx, &task_id)).await?;
                return result(
                    tool_call_id,
                    json!({
                        "type": "task_board_authority", "action": action, "changed": false,
                        "task_id": task_id, "owner_chat_id": board.owner_chat_id, "target_chat_id": actor,
                        "next_step": "This chat does not own the board. Use request_transfer to ask the owner to hand it to this chat, or open the owning planner on the Board tab.",
                    }),
                );
            }
            Err(error) => return Err(error),
        };
        let mut receipt = json!({
            "type": "task_board_authority",
            "action": action,
            "changed": changed,
            "task_id": task_id,
            "owner_chat_id": board.owner_chat_id,
            "reviewer_chat_ids": board.reviewer_chat_ids,
            "review_policy": board.review_policy,
            "target_chat_id": target,
            "rev": board.rev,
        });
        if let Some(target) = transfer_target {
            if let Err(error) = crate::tasks::custody::rebind_task_agents(gcx, &task_id).await {
                tracing::warn!(%error, "planner custody reconciliation deferred");
            }
            let mut notices = serde_json::Map::new();
            for (name, recipient, text) in [
                (
                    "previous_owner",
                    actor.as_str(),
                    format!("Board ownership transferred to planner `{target}`."),
                ),
                (
                    "new_owner",
                    target,
                    format!("Planner `{actor}` transferred board ownership to this chat."),
                ),
            ] {
                let notice = ownership_notice(
                    app.clone(),
                    &task_id,
                    binding.task_dir(),
                    binding.source_root(),
                    recipient,
                    &format!("board-transfer:{task_id}:{}:{name}", board.owner_epoch),
                    json!({"kind": "ownership_transferred", "task_id": task_id,
                        "previous_owner_chat_id": actor, "owner_chat_id": target,
                        "owner_epoch": board.owner_epoch}),
                    text,
                )
                .await;
                notices.insert(name.into(), notice);
            }
            receipt["notices"] = Value::Object(notices);
        }
        result(tool_call_id, receipt)
    }

    fn tool_depends_on(&self) -> Vec<String> {
        Vec::new()
    }

    fn tool_description(&self) -> ToolDesc {
        ToolDesc {
            name: "task_board_authority".to_string(),
            display_name: "Task Board Authority".to_string(),
            source: ToolSource {
                source_type: ToolSourceType::Builtin,
                config_path: String::new(),
            },
            experimental: false,
            allow_parallel: false,
            description: "Inspect board authority with get. Claim an unowned board with claim_owner. If another planner owns it, request_transfer posts a notice in the owning planner without transferring ownership or starting a chat turn. The owner uses transfer_owner with target_chat_id and user approval; both chats get notices after transfer. Other actions manage the review policy, reviewers, attestations, and dependency overrides.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["get", "claim_owner", "request_transfer", "add_reviewer", "remove_reviewer", "transfer_owner", "set_review_policy", "override_dependencies", "attest"]},
                    "task_id": {"type": "string"},
                    "target_chat_id": {"type": "string"},
                    "expected_owner_epoch": {"type": "integer", "minimum": 0, "description": "For transfer_owner, pass the owner epoch from the handoff notice when approving a request."},
                    "review_policy": {"type": "string", "enum": ["owner_allowed", "independent_required"]},
                    "card_id": {"type": "string", "description": "Card targeted by override_dependencies or attest"},
                    "reason": {"type": "string", "description": "Recorded justification for override_dependencies"}
                },
                "required": ["action"]
            }),
            output_schema: None,
            annotations: None,
        }
    }

    async fn match_against_confirm_deny(
        &self,
        _ccx: Arc<AMutex<AtCommandsContext>>,
        args: &HashMap<String, Value>,
    ) -> Result<MatchConfirmDeny, String> {
        match required_string(args, "action")?.as_str() {
            "get" => Ok(MatchConfirmDeny {
                result: MatchConfirmDenyResult::PASS,
                command: "inspect task board authority".to_string(),
                rule: "read_only".to_string(),
            }),
            "claim_owner" | "transfer_owner" => {
                let command = if required_string(args, "action")? == "transfer_owner" {
                    let target = required_string(args, "target_chat_id")?;
                    match args.get("expected_owner_epoch").and_then(Value::as_u64) {
                        Some(epoch) => format!(
                            "Transfer board ownership to planner {target} (owner epoch {epoch})"
                        ),
                        None => format!("Transfer board ownership to planner {target}"),
                    }
                } else {
                    "Claim ownership of this task board".into()
                };
                Ok(MatchConfirmDeny {
                    result: MatchConfirmDenyResult::CONFIRMATION,
                    command,
                    rule: crate::chat::tools::ForcedAsk::BoardOwnership.rule().into(),
                })
            }
            "request_transfer" => Ok(MatchConfirmDeny {
                result: MatchConfirmDenyResult::CONFIRMATION,
                command: "Post a board-ownership request in the owning planner".into(),
                rule: "explicit_user_consent".into(),
            }),
            "set_review_policy" => {
                let policy = parse_policy(args)?;
                Ok(MatchConfirmDeny {
                    result: MatchConfirmDenyResult::CONFIRMATION,
                    command: format!("Set board review policy to {}", json!(policy)),
                    rule: crate::chat::tools::ForcedAsk::BoardReviewPolicy
                        .rule()
                        .to_string(),
                })
            }
            _ => Ok(MatchConfirmDeny {
                result: MatchConfirmDenyResult::CONFIRMATION,
                command: "change task board authority".to_string(),
                rule: "explicit_user_consent".to_string(),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::tools::{check_tools_confirmation, requires_actual_human_approval};
    use crate::chat::types::ThreadParams;

    async fn run_authority(
        app: &AppState,
        task: &str,
        actor: &str,
        args: Value,
    ) -> Result<Value, String> {
        let ccx = Arc::new(AMutex::new(
            AtCommandsContext::new_from_app(
                app.clone(),
                4096,
                20,
                false,
                vec![],
                actor.into(),
                None,
                "model".into(),
                Some(crate::chat::types::TaskMeta {
                    task_id: task.into(),
                    role: "planner".into(),
                    planner_chat_id: Some(actor.into()),
                    ..Default::default()
                }),
                None,
            )
            .await,
        ));
        let args = args.as_object().unwrap().clone().into_iter().collect();
        let (_, messages) = ToolTaskBoardAuthority::new()
            .tool_execute(ccx, &"board-authority".into(), &args)
            .await?;
        let ContextEnum::ChatMessage(message) = &messages[0] else {
            panic!("expected a tool receipt")
        };
        Ok(serde_json::from_str(&message.content.content_text_only()).unwrap())
    }

    #[tokio::test]
    async fn ownership_request_notifies_without_waking_and_only_owner_can_transfer() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            temp.path().join("cache"),
            temp.path().join("config"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![temp.path().into()];
        let app = AppState::from_gcx(gcx.clone()).await;
        crate::chat::install_test_send_caps(&app).await;
        let task = storage::create_task(gcx.clone(), "Board handoff")
            .await
            .unwrap()
            .id;
        let (owner, _) = storage::create_task_chat(gcx.clone(), &task, "task_planner")
            .await
            .unwrap();
        let (target, _) = storage::create_task_chat(gcx.clone(), &task, "task_planner")
            .await
            .unwrap();
        let before = storage::load_board(gcx.clone(), &task).await.unwrap();
        let epoch = before.owner_epoch;
        let request = json!({"action":"request_transfer"});
        let receipt = run_authority(&app, &task, &target, request.clone())
            .await
            .unwrap();
        assert_eq!(receipt["changed"], false);
        assert_eq!(receipt["owner_chat_id"], owner);
        assert_eq!(receipt["notice"]["outcome"], "delivered");
        assert_eq!(
            receipt["handoff_prompt"],
            request_board_transfer_prompt(&target, epoch)
        );
        let duplicate = run_authority(&app, &task, &target, request).await.unwrap();
        assert_eq!(duplicate["notice"]["outcome"], "duplicate");
        let denied = run_authority(&app, &task, &target, json!({"action":"claim_owner"}))
            .await
            .unwrap();
        assert_eq!(denied["changed"], false);
        assert_eq!(denied["owner_chat_id"], owner);
        let direct = run_authority(
            &app,
            &task,
            &target,
            json!({"action":"transfer_owner","target_chat_id":owner}),
        )
        .await
        .unwrap();
        assert_eq!(direct["changed"], false);
        let stale = run_authority(
            &app,
            &task,
            &owner,
            json!({
                "action":"transfer_owner", "target_chat_id":target, "expected_owner_epoch":epoch+1,
            }),
        )
        .await
        .unwrap_err();
        assert!(stale.contains("ownership changed after this request"));
        let unchanged = storage::load_board(gcx.clone(), &task).await.unwrap();
        assert_eq!(unchanged.rev, before.rev);
        assert_eq!(unchanged.owner_chat_id.as_deref(), Some(owner.as_str()));
        let owner_session = app.chat.sessions.read().await.get(&owner).cloned().unwrap();
        {
            let state = owner_session.lock().await;
            let notices: Vec<_> = state
                .messages
                .iter()
                .filter(|m| {
                    m.extra
                        .get("event")
                        .is_some_and(|event| event["source"] == AUTHORITY_NOTICE)
                })
                .collect();
            assert_eq!(notices.len(), 1);
            assert_eq!(
                notices[0].extra["event"]["payload"]["target_chat_id"],
                target
            );
            assert!(!state.is_pending_wake_up());
            assert!(
                !state
                    .queue_processor_running
                    .load(std::sync::atomic::Ordering::Relaxed)
            );
        }
        let transferred = run_authority(
            &app,
            &task,
            &owner,
            json!({
                "action":"transfer_owner", "target_chat_id":target, "expected_owner_epoch":epoch,
            }),
        )
        .await
        .unwrap();
        assert_eq!(transferred["changed"], true);
        assert_eq!(transferred["owner_chat_id"], target);
        let after = storage::load_board(gcx, &task).await.unwrap();
        assert_eq!(after.owner_epoch, epoch + 1);
        assert_eq!(after.owner_chat_id.as_deref(), Some(target.as_str()));
        assert_eq!(
            serde_json::to_value(&after.cards).unwrap(),
            serde_json::to_value(&before.cards).unwrap()
        );
        for recipient in [&owner, &target] {
            let session = app
                .chat
                .sessions
                .read()
                .await
                .get(recipient)
                .cloned()
                .unwrap();
            let state = session.lock().await;
            assert!(state.messages.iter().any(|m| {
                m.extra.get("event").is_some_and(|event| {
                    event["source"] == AUTHORITY_NOTICE
                        && event["payload"]["kind"] == "ownership_transferred"
                        && event["payload"]["owner_chat_id"] == target
                })
            }));
            assert!(!state.is_pending_wake_up());
            assert!(
                !state
                    .queue_processor_running
                    .load(std::sync::atomic::Ordering::Relaxed)
            );
        }
    }

    #[tokio::test]
    async fn planner_authority_mutations_require_human_preflight_but_inspection_does_not() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        crate::yaml_configs::project_configs_bootstrap::global_configs_try_create_all(
            &gcx.config_dir,
        )
        .await
        .unwrap();
        let app = crate::app_state::AppState::from_gcx(gcx).await;
        let thread = ThreadParams {
            id: "review-policy-test".into(),
            mode: "task_planner".into(),
            autonomous_no_confirm: true,
            ..Default::default()
        };
        let tool = "task_board_authority";
        let calls: Vec<_> = [
            ("read", json!({"action":"get"})),
            ("claim", json!({"action":"claim_owner"})),
            (
                "transfer",
                json!({"action":"transfer_owner", "target_chat_id":"planner-2"}),
            ),
            (
                "set",
                json!({"action":"set_review_policy", "review_policy":"independent_required"}),
            ),
        ]
        .into_iter()
        .map(|(id, args)| {
            serde_json::from_value(json!({
                "id":id, "type":"function", "function":{"name":tool, "arguments":args.to_string()}
            }))
            .unwrap()
        })
        .collect();
        let (asks, denials) = check_tools_confirmation(
            app,
            &calls,
            &[],
            &thread,
            None,
            "task_planner",
            None,
            &[tool.into()],
            "test",
        )
        .await;
        assert!(denials.is_empty(), "{denials:?}");
        assert_eq!(asks.len(), 3, "{asks:?}");
        assert!(
            asks.iter()
                .all(|ask| requires_actual_human_approval(&ask.rule))
        );
        assert!(asks.iter().any(|ask| ask.tool_call_id == "claim"));
        assert!(
            asks.iter()
                .any(|ask| ask.tool_call_id == "transfer" && ask.command.contains("planner-2"))
        );
        assert!(
            asks.iter().any(
                |ask| ask.tool_call_id == "set" && ask.command.contains("independent_required")
            )
        );
    }
}
