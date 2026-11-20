use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::Mutex as AMutex;

use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::{ChatContent, ChatMessage, ContextEnum};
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
        let actor_for_update = actor.clone();
        let target_for_update = target.clone();
        let action_for_update = action.clone();
        let transfer_target = (action == "transfer_owner")
            .then_some(target.as_deref())
            .flatten();
        let (board, changed) = storage::update_board_atomic_validating_planner(
            gcx.clone(),
            &task_id,
            transfer_target,
            move |board| {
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
                        let target = target_for_update.as_ref().expect("target validated");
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
        )
        .await?;
        if action == "transfer_owner" {
            let task = task_id.clone();
            tokio::spawn(async move {
                if let Err(error) = crate::tasks::custody::rebind_task_agents(gcx, &task).await {
                    tracing::warn!(%error, "planner custody reconciliation deferred");
                }
            });
        }
        let receipt = json!({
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
        Ok((
            false,
            vec![ContextEnum::ChatMessage(ChatMessage {
                role: "tool".to_string(),
                content: ChatContent::SimpleText(receipt.to_string()),
                tool_call_id: tool_call_id.clone(),
                ..Default::default()
            })],
        ))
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
            description: "Claim or transfer task-board ownership, manage authenticated reviewers, request a review-policy change (requires the user's approval), attest a done card's passing verifier report as an assigned reviewer, record an explicit dependency override for one card, or inspect current board authority.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["get", "claim_owner", "add_reviewer", "remove_reviewer", "transfer_owner", "set_review_policy", "override_dependencies", "attest"]},
                    "task_id": {"type": "string"},
                    "target_chat_id": {"type": "string"},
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

    #[tokio::test]
    async fn planner_review_policy_uses_human_preflight_but_inspection_does_not() {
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
        assert_eq!(asks.len(), 1, "{asks:?}");
        assert_eq!(asks[0].tool_call_id, "set");
        assert!(requires_actual_human_approval(&asks[0].rule));
        assert!(asks[0].command.contains("independent_required"));
    }
}
