use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use refact_chat_api::GoalBudget;
use serde_json::{json, Value};
use tokio::sync::Mutex as AMutex;

use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::{ChatContent, ChatMessage, ContextEnum};
use crate::chat::goal_role::{self, GoalInstallReport};
use crate::chat::internal_roles::{self, EventSubkind};
use crate::chat::types::{ChatSession, PendingDelivery, PushMode};
use crate::tools::tools_description::{Tool, ToolDesc, ToolSource, ToolSourceType};
use crate::yaml_configs::customization_registry::map_legacy_mode_to_id;

pub(crate) fn goal_tasks_schema() -> Value {
    json!({
        "type": "array",
        "description": "Replace the complete task list; an empty list clears it.",
        "maxItems": 100,
        "items": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "id": {"type": "string", "minLength": 1, "maxLength": 50},
                "content": {"type": "string", "minLength": 1, "maxLength": 500},
                "status": {"enum": ["pending", "in_progress", "completed", "failed"]}
            },
            "required": ["id", "content", "status"]
        }
    })
}

pub(crate) fn parse_goal_tasks(
    args: &HashMap<String, Value>,
) -> Result<Option<Vec<refact_chat_api::GoalTask>>, String> {
    let Some(value) = args.get("tasks") else { return Ok(None) };
    let tasks: Vec<refact_chat_api::GoalTask> = serde_json::from_value(value.clone())
        .map_err(|error| format!("argument `tasks` is malformed: {error}"))?;
    if tasks.len() > 100 {
        return Err("Too many tasks (max 100)".into());
    }
    let mut ids = std::collections::HashSet::new();
    for (index, task) in tasks.iter().enumerate() {
        if task.id.trim().is_empty() || task.id.len() > 50 {
            return Err(format!("Task {index} has invalid id (max 50 bytes)"));
        }
        if task.content.trim().is_empty() || task.content.len() > 500 {
            return Err(format!("Task {index} has invalid content (max 500 bytes)"));
        }
        if !ids.insert(&task.id) {
            return Err(format!("Duplicate task id: {}", task.id));
        }
    }
    Ok(Some(tasks))
}

pub struct ToolSetGoal {
    pub config_path: String,
}

#[async_trait]
impl Tool for ToolSetGoal {
    fn tool_description(&self) -> ToolDesc {
        ToolDesc {
            name: "set_goal".to_string(),
            display_name: "Set Goal".to_string(),
            source: ToolSource {
                source_type: ToolSourceType::Builtin,
                config_path: self.config_path.clone(),
            },
            experimental: false,
            allow_parallel: false,
            description: "Install the current owner's goal with optional success criteria, execution plan, and task list. Task-planning goals start paused until the user approves pursuit. Fails if a goal already exists — use update_goal to evolve it.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "push": PushMode::schema(),
                    "tasks": goal_tasks_schema(),
                    "plan": {"type":"object", "properties":{"content":{"type":"string"}}, "required":["content"], "additionalProperties":false},
                    "content": {"type": "string", "description": "Full goal body. Required."},
                    "criteria": {
                        "type": "array",
                        "description": "Optional structured success criteria the verifier checks one by one.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": {"type": "string", "description": "Short stable id, e.g. C1."},
                                "text": {"type": "string", "description": "The criterion itself."},
                                "verify_hint": {"type": "string", "description": "Optional prose hint for the judge. Never executed."},
                                "verify_command": {"type": "string", "description": crate::chat::verify_cmd::VERIFY_COMMAND_DESCRIPTION}
                            },
                            "required": ["id", "text"]
                        }
                    }
                },
                "required": ["content"],
            }),
            output_schema: None,
            annotations: None,
        }
    }

    async fn tool_execute(
        &mut self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        tool_call_id: &String,
        args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        let push = PushMode::from_args(args)?;
        let tasks = parse_goal_tasks(args)?;
        let content = string_arg(args, "content")?;
        if content.trim().is_empty() {
            return Err("argument `content` must be non-empty".to_string());
        }
        let plan: Option<refact_chat_api::GoalPlanInstall> = args
            .get("plan")
            .map(|v| {
                serde_json::from_value(v.clone())
                    .map_err(|e| format!("argument `plan` is malformed: {e}"))
            })
            .transpose()?;
        let plan_meta = plan
            .as_ref()
            .map(|p| goal_role::goal_plan_metadata(&p.content, "agent"))
            .transpose()?;
        let criteria: Vec<refact_chat_api::GoalCriterion> = match args.get("criteria") {
            None | Some(Value::Null) => Vec::new(),
            Some(value) => serde_json::from_value(value.clone())
                .map_err(|error| format!("argument `criteria` is malformed: {error}"))?,
        };

        let (gcx, chat_id) = {
            let cgcx = ccx.lock().await;
            (cgcx.app.gcx.clone(), cgcx.chat_id.clone())
        };
        let policy = crate::chat::verify_cmd::VerifyCommandPolicy::load(gcx.clone()).await;
        crate::chat::evidence::validate_goal_verify_commands(&criteria, &policy)?;
        let session_arc = {
            let sessions = gcx.chat_sessions.read().await;
            sessions.get(&chat_id).cloned()
        }
        .ok_or_else(|| format!("chat session `{chat_id}` not found"))?;

        crate::tasks::goal::hydrate_session_task_goal_for_mutation(gcx.clone(), &session_arc)
            .await?;
        let report = {
            let mut session = session_arc.lock().await;
            let previous = current_goal_including_queued(&session)?;
            crate::chat::queue::ensure_set_goal_allowed(&session)?;
            let current_mode = map_legacy_mode_to_id(&session.thread.mode).to_string();
            let report = queue_goal_side_effect(
                &mut session,
                &current_mode,
                &content,
                &criteria,
                push,
                tool_call_id,
                plan_meta,
                tasks,
                previous.as_ref(),
            )?;
            report
        };

        if let Err(error) =
            crate::tasks::goal::commit_session_task_goal(gcx.clone(), &session_arc).await
        {
            let mut session = session_arc.lock().await;
            session
                .pending_deliveries
                .retain(|d| d.after_tool_call_id.as_deref() != Some(tool_call_id.as_str()));
            drop(session);
            let _ = crate::tasks::goal::hydrate_session_task_goal(gcx, &session_arc).await;
            return Err(error);
        }
        let result = json!({
            "version": report.version,
            "supersedes": report.supersedes,
        });

        Ok((
            false,
            vec![ContextEnum::ChatMessage(ChatMessage {
                role: "tool".to_string(),
                content: ChatContent::SimpleText(result.to_string()),
                tool_call_id: tool_call_id.clone(),
                ..Default::default()
            })],
        ))
    }
}

fn queue_goal_side_effect(
    session: &mut ChatSession,
    mode: &str,
    body: &str,
    criteria: &[refact_chat_api::GoalCriterion],
    push: PushMode,
    tool_call_id: &str,
    plan: Option<Value>,
    tasks: Option<Vec<refact_chat_api::GoalTask>>,
    previous: Option<&ChatMessage>,
) -> Result<GoalInstallReport, String> {
    let version = previous
        .and_then(goal_role::goal_version)
        .map_or(1, |version| version + 1);
    let supersedes = previous.map(|message| message.message_id.clone());
    let mut message = internal_roles::goal(
        mode,
        version,
        body,
        supersedes.clone(),
        true,
        GoalBudget::default(),
    );
    if mode == "plan"
        || session
            .thread
            .task_meta
            .as_ref()
            .is_some_and(|meta| meta.role == "planner")
    {
        message.extra["goal"]["status"] = json!("paused");
    }
    message.extra["goal"]["owner"] = json!({"kind":"chat", "id":session.chat_id});
    message.extra["goal"]["revision"] = json!(1);
    message.extra["goal"]["tasks"] = json!(tasks.unwrap_or_default());
    if let Some(plan) = plan {
        message.extra["goal"]["plan"] = plan;
    }
    if !criteria.is_empty() {
        if let Some(meta) = message
            .extra
            .get_mut("goal")
            .and_then(|value| value.as_object_mut())
        {
            meta.insert("criteria".to_string(), json!(criteria));
        }
    }
    let mut delivery = PendingDelivery::new(
        vec![
            message,
            internal_roles::event(
                EventSubkind::SystemNotice,
                "tool.set_goal",
                json!({"version": version}),
                format!("Goal updated to v{version}"),
            ),
        ],
        push,
        "tool.set_goal",
        false,
    );
    delivery.after_tool_call_id = Some(tool_call_id.to_string());
    session.enqueue_delivery(delivery)?;
    Ok(GoalInstallReport {
        version,
        supersedes,
    })
}

fn current_goal_including_queued(session: &ChatSession) -> Result<Option<ChatMessage>, String> {
    Ok(goal_role::current_base_goal(
        &session.try_accepted_control_projection()?,
    ))
}

fn string_arg(args: &HashMap<String, Value>, name: &str) -> Result<String, String> {
    match args.get(name) {
        Some(Value::String(value)) => Ok(value.clone()),
        Some(value) => Err(format!("argument `{name}` is not a string: {value:?}")),
        None => Err(format!("argument `{name}` is missing")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn delivery_messages(session: &ChatSession) -> Vec<ChatMessage> {
        session
            .messages
            .iter()
            .filter(|message| message.extra.contains_key("delivery"))
            .chain(
                session
                    .pending_deliveries
                    .iter()
                    .flat_map(|delivery| delivery.messages.iter()),
            )
            .cloned()
            .collect()
    }

    use crate::app_state::AppState;
    use crate::call_validation::{ChatToolCall, ChatToolFunction};
    use crate::chat::internal_roles::{EVENT_ROLE, GOAL_ROLE};
    use crate::llm::adapter::{AdapterSettings, LlmWireAdapter};
    use crate::llm::adapters::openai_chat::OpenAiChatAdapter;
    use crate::tools::tools_list::get_tools_for_mode;

    const CHAT_ID: &str = "set-goal-chat";

    async fn ccx_for_session(
        mode: &str,
    ) -> (
        Arc<crate::global_context::GlobalContext>,
        Arc<AMutex<AtCommandsContext>>,
    ) {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        crate::yaml_configs::project_configs_bootstrap::global_configs_try_create_all(
            &gcx.config_dir,
        )
        .await
        .unwrap();
        let mut session = ChatSession::new(CHAT_ID.to_string());
        session.thread.mode = mode.to_string();
        gcx.chat_sessions
            .write()
            .await
            .insert(CHAT_ID.to_string(), Arc::new(AMutex::new(session)));
        (gcx.clone(), make_ccx(gcx).await)
    }

    async fn make_ccx(
        gcx: Arc<crate::global_context::GlobalContext>,
    ) -> Arc<AMutex<AtCommandsContext>> {
        Arc::new(AMutex::new(
            AtCommandsContext::new_from_app(
                AppState::from_gcx(gcx).await,
                4096,
                20,
                false,
                vec![],
                CHAT_ID.to_string(),
                None,
                "model".to_string(),
                None,
                None,
            )
            .await,
        ))
    }

    fn content_text(message: &ChatMessage) -> &str {
        match &message.content {
            ChatContent::SimpleText(text) => text,
            ChatContent::Multimodal(_) | ChatContent::ContextFiles(_) => {
                panic!("expected text message")
            }
        }
    }

    fn tool_result_json(messages: &[ContextEnum]) -> Value {
        match &messages[0] {
            ContextEnum::ChatMessage(message) => {
                serde_json::from_str(content_text(message)).unwrap()
            }
            ContextEnum::ContextFile(_) => panic!("expected tool chat message"),
        }
    }

    fn assistant_tool_call(tool_call_id: &str, name: &str, arguments: &str) -> ChatMessage {
        ChatMessage {
            role: "assistant".to_string(),
            content: ChatContent::SimpleText(String::new()),
            tool_calls: Some(vec![ChatToolCall {
                id: tool_call_id.to_string(),
                index: Some(0),
                function: ChatToolFunction {
                    name: name.to_string(),
                    arguments: arguments.to_string(),
                },
                tool_type: "function".to_string(),
                extra_content: None,
                started_at_ms: None,
                completed_at_ms: None,
            }]),
            ..Default::default()
        }
    }

    fn default_settings() -> AdapterSettings {
        AdapterSettings {
            api_key: "test-key".to_string(),
            auth_token: String::new(),
            endpoint: "https://api.openai.com/v1/chat/completions".to_string(),
            extra_headers: Default::default(),
            model_name: "gpt-4.1".to_string(),
            supports_tools: true,
            supports_reasoning: true,
            reasoning_type: None,
            supports_temperature: true,
            supports_max_completion_tokens: false,
            eof_is_done: false,
            native_web_search_enabled: false,
            supports_cache_control: false,
        }
    }

    fn assert_openai_tool_result_not_preceded_by_hidden_role(messages: Vec<ChatMessage>) {
        let req = crate::llm::canonical::LlmRequest::new("gpt-4.1".to_string(), messages);
        let body = OpenAiChatAdapter
            .build_http(&req, &default_settings())
            .unwrap()
            .body;
        let wire_messages = body["messages"].as_array().unwrap();
        let tool_index = wire_messages
            .iter()
            .position(|message| message["role"] == "tool")
            .expect("tool result missing from wire messages");
        let prior = &wire_messages[tool_index - 1];
        assert_eq!(prior["role"], "assistant");
        assert!(
            prior.get("tool_calls").is_some(),
            "prior message: {prior:?}"
        );
    }

    #[tokio::test]
    async fn set_goal_supersedes_copied_goal_but_not_owned_goal() {
        let (gcx, ccx) = ccx_for_session("agent").await;
        let session_arc = gcx
            .chat_sessions
            .read()
            .await
            .get(CHAT_ID)
            .cloned()
            .unwrap();
        let copied_id = {
            let mut session = session_arc.lock().await;
            let mut source = ChatSession::new("source-chat".to_string());
            source.install_goal("agent", "source goal", true, GoalBudget::default());
            let mut copied = source.messages.clone();
            crate::chat::trajectory_ops::demote_goal_ownership_for_branch(&mut copied);
            let copied_id = copied[0].message_id.clone();
            for message in copied {
                session.add_message(message);
            }
            assert!(!session.goal.as_ref().unwrap().active);
            copied_id
        };

        let mut tool = ToolSetGoal {
            config_path: String::new(),
        };
        let args = HashMap::from([("content".to_string(), json!("branch goal"))]);
        let (_, results) = tool
            .tool_execute(ccx.clone(), &"call-goal".to_string(), &args)
            .await
            .unwrap();
        assert_eq!(
            tool_result_json(&results),
            json!({"version": 2, "supersedes": copied_id})
        );
        {
            let mut session = session_arc.lock().await;
            session.drain_post_tool_side_effects();
            session.drain_pending_deliveries();
            let goal = session.goal.as_ref().unwrap();
            assert_eq!(goal.version, 2);
            assert!(goal.active);
            assert_eq!(goal.status, refact_chat_api::GoalStatus::Active);
            assert_eq!(goal.content, "branch goal");
        }

        let error = tool
            .tool_execute(ccx, &"call-again".to_string(), &args)
            .await
            .unwrap_err();
        assert_eq!(error, "goal already exists; use update_goal");
    }

    #[tokio::test]
    async fn set_goal_side_effects_are_after_tool_result() {
        let (gcx, ccx) = ccx_for_session("plan").await;
        let session_arc = gcx
            .chat_sessions
            .read()
            .await
            .get(CHAT_ID)
            .cloned()
            .unwrap();
        session_arc.lock().await.add_message(assistant_tool_call(
            "call-goal",
            "set_goal",
            r#"{"content":"new"}"#,
        ));

        let mut tool = ToolSetGoal {
            config_path: String::new(),
        };
        let args = HashMap::from([("content".to_string(), json!("new"))]);
        let (_, results) = tool
            .tool_execute(ccx, &"call-goal".to_string(), &args)
            .await
            .unwrap();

        let mut session = session_arc.lock().await;
        for message in results {
            let ContextEnum::ChatMessage(message) = message else {
                panic!("expected chat message")
            };
            session.add_message(message);
        }
        session.drain_post_tool_side_effects();
        session.drain_pending_deliveries();

        let roles: Vec<_> = session
            .messages
            .iter()
            .map(|message| message.role.as_str())
            .collect();
        assert_eq!(roles, vec!["assistant", "tool", "goal", "event"]);
        assert_openai_tool_result_not_preceded_by_hidden_role(session.messages.clone());
        assert_eq!(
            session.goal.as_ref().unwrap().status,
            refact_chat_api::GoalStatus::Paused
        );
        assert_eq!(
            crate::agentic::mode_transition_persistence::transition_source_goal(&session)
                .unwrap()
                .status,
            refact_chat_api::GoalStatus::Paused
        );
    }
}
