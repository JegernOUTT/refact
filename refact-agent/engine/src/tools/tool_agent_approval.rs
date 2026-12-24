use std::collections::HashMap;
use std::sync::Arc;
use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::Mutex;
use crate::agents::approval::{parent_command_policy, question_text, Decider};
use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::{ChatContent, ChatMessage, ContextEnum};
use crate::tools::tools_description::{
    Tool, ToolDesc, ToolSource, ToolSourceType, MatchConfirmDeny, MatchConfirmDenyResult,
};

pub struct ToolAgentApproval {
    pub config_path: String,
}

#[cfg(test)]
#[path = "tool_agent_approval_hook_tests.rs"]
mod permission_hook_tests;

fn requested<'a>(args: &'a HashMap<String, Value>, name: &str) -> Result<&'a str, String> {
    args.get(name)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("missing {name}"))
}

#[async_trait]
impl Tool for ToolAgentApproval {
    fn tool_description(&self) -> ToolDesc {
        ToolDesc {
            name: "agent_approval".into(), display_name: "Agent command approval".into(),
            description: "Inspect or decide a child's exact pending command approval. Actions: list, approve, reject. Approval is scoped to the request, checked against parent permissions, and cannot override hard denials.".into(),
            input_schema: serde_json::json!({"type":"object","properties":{"action":{"type":"string","enum":["list","approve","reject"]},"request_id":{"type":"string"}},"required":["action"]}),
            output_schema: None, annotations: None, experimental: false, allow_parallel: false,
            source: ToolSource { source_type: ToolSourceType::Builtin, config_path: self.config_path.clone() },
        }
    }

    async fn match_against_confirm_deny(
        &self,
        ccx: Arc<Mutex<AtCommandsContext>>,
        args: &HashMap<String, Value>,
    ) -> Result<MatchConfirmDeny, String> {
        let action = requested(args, "action")?;
        if action != "approve" {
            return Ok(MatchConfirmDeny {
                result: MatchConfirmDenyResult::PASS,
                command: action.into(),
                rule: String::new(),
            });
        }
        let (app, chat_id) = {
            let context = ccx.lock().await;
            (context.app.clone(), context.chat_id.clone())
        };
        let pending = app
            .agent_approvals
            .get(
                &chat_id,
                requested(args, "request_id")?,
                crate::agents::approval::now_ms(),
            )
            .map_err(|e| format!("approval request: {e:?}"))?;
        let session = app
            .chat
            .sessions
            .read()
            .await
            .get(&chat_id)
            .cloned()
            .ok_or("parent session unavailable")?;
        let thread = session.lock().await.thread.clone();
        let (asks, denials) =
            parent_command_policy(&app, &thread, &pending, Decider::Parent).await?;
        let child =
            crate::agents::approval_target::ApprovalTarget::resolve(&app, &pending.child_work_id)
                .await?;
        let rule = denials.first().or(asks.first());
        let rule = rule.map(|reason| reason.rule.clone()).unwrap_or_default();
        Ok(MatchConfirmDeny {
            result: if !denials.is_empty() {
                MatchConfirmDenyResult::DENY
            } else if pending.requires_human || !asks.is_empty() {
                MatchConfirmDenyResult::CONFIRMATION
            } else {
                MatchConfirmDenyResult::PASS
            },
            command: question_text(&child.title, &pending, &rule),
            rule,
        })
    }

    async fn tool_execute(
        &mut self,
        ccx: Arc<Mutex<AtCommandsContext>>,
        tool_call_id: &String,
        args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        self.execute(ccx, tool_call_id, args, Decider::Parent).await
    }
}

impl ToolAgentApproval {
    pub(crate) async fn execute(
        &self,
        ccx: Arc<Mutex<AtCommandsContext>>,
        tool_call_id: &str,
        args: &HashMap<String, Value>,
        decider: Decider,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        let (app, chat_id) = {
            let context = ccx.lock().await;
            (context.app.clone(), context.chat_id.clone())
        };
        let action = requested(args, "action")?;
        let now = crate::agents::approval::now_ms();
        let value = if action == "list" {
            let requests: Vec<_> = app
                .agent_approvals
                .list_for_parent(&chat_id, now)
                .into_iter()
                .map(|request| {
                    serde_json::json!({
                        "request_id": request.id,
                        "agent_id": request.child_work_id,
                        "run_generation": request.run_generation,
                        "created_at": request.created_at,
                        "expires_at": request.expires_at,
                    })
                })
                .collect();
            serde_json::json!({"requests": requests, "details": "Exact command details remain in the privacy-checked approval notice."})
        } else {
            if action != "approve" && action != "reject" {
                return Err("action must be list, approve or reject".into());
            }
            let id = requested(args, "request_id")?;
            let pending = app
                .agent_approvals
                .get(&chat_id, id, now)
                .map_err(|e| format!("approval request: {e:?}"))?;
            let target = crate::agents::approval_target::ApprovalTarget::resolve(
                &app,
                &pending.child_work_id,
            )
            .await?;
            target.check(&pending)?;
            let generation = target.generation;
            if let Ok(decision) = app.agent_approvals.wait_now(id, now) {
                let wanted = if action == "approve" {
                    refact_work_core::ApprovalDecision::Approved
                } else {
                    refact_work_core::ApprovalDecision::Rejected
                };
                if decision == wanted
                    && generation == pending.run_generation
                    && target.parent_id == chat_id
                {
                    return Ok((false, vec![ContextEnum::ChatMessage(ChatMessage {
                        role: "tool".into(), tool_call_id: tool_call_id.into(),
                        content: ChatContent::SimpleText(serde_json::json!({"request_id":id,"decision":action,"already_decided":true,"scope":"once"}).to_string()),
                        ..Default::default()
                    })]));
                }
            }
            if target.parent_id != chat_id || generation != pending.run_generation {
                return Err("approval request belongs to a stale or unauthorized child run".into());
            }
            let mut approval_source = "rejection";
            if action == "approve" {
                let session = app
                    .chat
                    .sessions
                    .read()
                    .await
                    .get(&chat_id)
                    .cloned()
                    .ok_or("parent session unavailable")?;
                let thread = session.lock().await.thread.clone();
                let (asks, denials) =
                    parent_command_policy(&app, &thread, &pending, decider).await?;
                if !denials.is_empty() {
                    return Err("parent policy denies this command".into());
                }
                if pending.requires_human || !asks.is_empty() {
                    app.agent_approvals.consume_user_once(
                        &chat_id, id, pending.run_generation, tool_call_id, crate::agents::approval::now_ms(),
                    ).map_err(|_| "This command requires explicit user approval; the parent cannot approve beyond its delegated command authority.".to_string())?;
                    approval_source = "user_once";
                } else {
                    approval_source = "parent_policy";
                }
            }
            let (session_id, project_dir) = {
                let session = app
                    .chat
                    .sessions
                    .read()
                    .await
                    .get(&chat_id)
                    .cloned()
                    .ok_or("parent session unavailable")?;
                let session = session.lock().await;
                let session_id = session.chat_id.clone();
                drop(session);
                let project_dir =
                    crate::ext::hooks_runner::get_project_dir_string(app.clone()).await;
                (session_id, project_dir)
            };
            let hook_decision = crate::ext::hooks_runner::apply_permission_decision(
                app.clone(),
                session_id,
                project_dir,
                crate::ext::hooks_runner::PermissionDecisionRequest {
                    tool_name: pending.tool_name.clone(),
                    tool_input: pending.args.clone(),
                    accepted: action == "approve",
                    source: format!("child_approval:{approval_source}"),
                    request_id: Some(id.to_string()),
                    tool_call_id: pending.tool_call_id.clone(),
                    reason_type: "agent_approval".into(),
                },
            )
            .await;
            let decision_at = crate::agents::approval::now_ms();
            let current = app
                .agent_approvals
                .get(&chat_id, id, decision_at)
                .map_err(|e| format!("approval request: {e:?}"))?;
            if current != pending || decision_at >= pending.expires_at {
                return Err("approval request expired or changed before decision".into());
            }
            let current_target = crate::agents::approval_target::ApprovalTarget::resolve(
                &app,
                &pending.child_work_id,
            )
            .await?;
            current_target.check(&pending)?;
            if hook_decision.accepted {
                if decider == Decider::Parent {
                    crate::agents::tool_authority::ensure_context_tool(&ccx, "agent_approval")
                        .await?;
                }
                let session = app
                    .chat
                    .sessions
                    .read()
                    .await
                    .get(&chat_id)
                    .cloned()
                    .ok_or("parent session unavailable")?;
                let thread = session.lock().await.thread.clone();
                let (asks, denials) =
                    parent_command_policy(&app, &thread, &pending, decider).await?;
                if !denials.is_empty()
                    || ((pending.requires_human || !asks.is_empty())
                        && approval_source != "user_once")
                {
                    return Err("parent command approval policy changed before decision".into());
                }
            }
            let decision = app
                .agent_approvals
                .decide_with_reason(
                    &chat_id,
                    pending.run_generation,
                    id,
                    hook_decision.accepted,
                    hook_decision.denial_reason.clone(),
                    crate::agents::approval::now_ms(),
                )
                .map_err(|e| format!("approval decision: {e:?}"))?;
            let mut response = serde_json::json!({"request_id":id,"agent_id":pending.child_work_id,"decision":format!("{decision:?}").to_lowercase(),"scope":"once","approval_source":approval_source});
            if let Some(reason) = hook_decision.denial_reason {
                response["hook_overrode_approval"] = serde_json::Value::Bool(true);
                response["denial_reason"] = serde_json::Value::String(reason);
            }
            response
        };
        Ok((
            false,
            vec![ContextEnum::ChatMessage(ChatMessage {
                role: "tool".into(),
                tool_call_id: tool_call_id.into(),
                content: ChatContent::SimpleText(value.to_string()),
                ..Default::default()
            })],
        ))
    }
}
