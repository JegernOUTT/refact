use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::Mutex as AMutex;

use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::{ChatContent, ChatMessage, ContextEnum};
use crate::chat::goal_role;
use crate::chat::internal_roles;
use crate::chat::types::{ChatSession, PendingDelivery, PushMode};
use crate::tools::tool_set_goal::{goal_tasks_schema, parse_goal_tasks};
use crate::tools::tools_description::{Tool, ToolDesc, ToolSource, ToolSourceType};

pub struct ToolUpdateGoal {
    pub config_path: String,
}

fn progress_schema() -> Value {
    fn object(properties: Value, required: &[&str]) -> Value {
        json!({"type":"object", "properties":properties, "required":required,"additionalProperties":false})
    }
    fn tagged(kind: &str, field: Option<(&str, &str)>) -> Value {
        let mut properties = json!({"kind":{"const":kind}});
        if let Some((name, ty)) = field {
            properties[name] = json!({"type":ty});
            object(properties, &["kind", name])
        } else {
            object(properties, &["kind"])
        }
    }

    let text = json!({"type":"string","minLength":1,"maxLength":500});
    object(
        json!({
            "position": object(json!({
                "stage": object(json!({
                    "label":{"type":"string","minLength":1,"maxLength":120},
                    "link":{"oneOf":[tagged("plan_task", Some(("id", "string"))), tagged("criterion", Some(("id", "string")))]}
                }), &["label"]),
                "activity":text,
                "next_decision":object(json!({
                    "description":text,
                    "owner":{"oneOf":[tagged("chat", Some(("id", "string"))), tagged("user", None),
                        tagged("check", Some(("id", "string"))), tagged("external", Some(("id", "string")))]}
                }), &["description", "owner"]),
                "blocker":object(json!({
                    "description":text,
                    "state":{"type":"string","enum":["blocked","waiting","paused","abandoned","unknown"]},
                    "subject":{"oneOf":[tagged("process", Some(("process_id", "string"))),
                        tagged("child", Some(("agent_id", "string"))), tagged("event", Some(("name", "string"))),
                        tagged("deadline", Some(("until_ms", "integer")))]}
                }), &["description", "state"])
            }), &[]),
            "result":text
        }),
        &["position"],
    )
}

fn fact_schema() -> Value {
    let text = json!({"type":"string","minLength":1,"maxLength":500});
    json!({"type":"object","additionalProperties":false,"required":["kind"],"properties":{
        "kind":{"enum":["handed_off","accepted","landed","verified_on_target","reconciled"]},
        "attempt":{"type":"integer","minimum":1},
        "summary":{"type":"string","maxLength":1000},
        "deliverables":{"type":"array","maxItems":50,"items":text},
        "open_gaps":{"type":"array","maxItems":50,"items":text},
        "basis":{"enum":["evidence","judgment","exception"]},
        "candidate":{"type":"string","minLength":1,"maxLength":200},
        "target":{"type":"string","minLength":1,"maxLength":200},
        "result":{"enum":["passed","failed","not_run"]}
    }})
}

/// Checks a goal fact has what its kind needs; each fact is recorded on its own.
fn parse_fact(value: &Value) -> Result<(String, Value), String> {
    let kind = value["kind"].as_str().unwrap_or_default().to_string();
    let required: &[&str] =
        match kind.as_str() {
            "handed_off" => &[],
            "accepted" => &["basis"],
            "landed" => &["candidate", "target"],
            "verified_on_target" => &["target", "result"],
            "reconciled" => &["attempt", "summary"],
            _ => return Err(
                "fact.kind must be handed_off, accepted, landed, verified_on_target or reconciled"
                    .into(),
            ),
        };
    if let Some(missing) = required
        .iter()
        .find(|field| value.get(**field).is_none_or(Value::is_null))
    {
        return Err(format!("a {kind} fact needs `{missing}`"));
    }
    if kind == "reconciled" && value["attempt"].as_u64().is_none_or(|attempt| attempt == 0) {
        return Err("a reconciled fact needs the interrupted attempt number".into());
    }
    let mut detail = value.clone();
    if let Some(fields) = detail.as_object_mut() {
        // An agent's statement is recorded as such; only the engine records observed facts.
        fields.insert("provenance".into(), Value::String("self_reported".into()));
    }
    Ok((kind, detail))
}

#[async_trait]
impl Tool for ToolUpdateGoal {
    fn tool_description(&self) -> ToolDesc {
        ToolDesc {
            name: "update_goal".to_string(),
            display_name: "Update Goal".to_string(),
            source: ToolSource {
                source_type: ToolSourceType::Builtin,
                config_path: self.config_path.clone(),
            },
            experimental: false,
            allow_parallel: false,
            description: "Update goal, tasks or progress. plan.content installs; plan.note appends. Only completion on an active goal requests verification. Facts are self-reported, not engine observations: handed_off pauses pursuit with deliverables and open gaps; accepted needs a basis; landed means applied; verified_on_target means checked there. After interruption check external effects before recording reconciled with attempt number.".to_string(),
            input_schema: json!({"type":"object", "properties": {
                "note":{"type":"string"}, "push":PushMode::schema(),
                "tasks": goal_tasks_schema(),
                "progress": progress_schema(),
                "completion": crate::chat::goal_completion::schema(),
                "fact": fact_schema(),
                "plan":{"oneOf":[
                    {"type":"object","properties":{"content":{"type":"string"}},"required":["content"],"additionalProperties":false},
                    {"type":"object","properties":{"note":{"type":"string"}},"required":["note"],"additionalProperties":false}
                ]}},"additionalProperties":false}),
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
        let note = args
            .get("note")
            .map(|_| string_arg(args, "note"))
            .transpose()?;
        let plan: Option<refact_chat_api::GoalPlanMutation> = args
            .get("plan")
            .map(|v| {
                serde_json::from_value(v.clone())
                    .map_err(|e| format!("argument `plan` is malformed: {e}"))
            })
            .transpose()?;
        let tasks = parse_goal_tasks(args)?;
        let progress = args
            .get("progress")
            .map(|value| {
                serde_json::from_value::<refact_chat_api::goal_progress::WorkProgressUpdate>(
                    value.clone(),
                )
                .map_err(|error| format!("invalid progress update: {error}"))
            })
            .transpose()?;
        let completion = crate::chat::goal_completion::parse(args.get("completion"))?;
        let fact = args.get("fact").map(parse_fact).transpose()?;
        let progress_only = (progress.is_some() || fact.is_some())
            && note.is_none()
            && plan.is_none()
            && tasks.is_none()
            && completion.is_none();
        if note.is_none()
            && plan.is_none()
            && tasks.is_none()
            && progress.is_none()
            && completion.is_none()
            && fact.is_none()
        {
            return Err(
                "provide at least one of note, plan, tasks, progress, completion, or fact".into(),
            );
        }
        if completion.is_some() && push != PushMode::Append {
            return Err("completion must use the append delivery mode".into());
        }
        if note.as_ref().is_some_and(|n| n.trim().is_empty()) {
            return Err("argument `note` must be non-empty".into());
        }

        let (app, chat_id, execution_cancellation, execution_abort, uses_session_origin) = {
            let cgcx = ccx.lock().await;
            (
                cgcx.app.clone(),
                cgcx.chat_id.clone(),
                cgcx.execution_cancellation.clone(),
                cgcx.execution_abort.clone(),
                !Arc::ptr_eq(&cgcx.abort_flag, &cgcx.execution_abort),
            )
        };
        let gcx = app.gcx.clone();
        let policy = crate::chat::verify_cmd::VerifyCommandPolicy::load(gcx.clone()).await;
        let session_arc = {
            let sessions = gcx.chat_sessions.read().await;
            sessions.get(&chat_id).cloned()
        }
        .ok_or_else(|| format!("chat session `{chat_id}` not found"))?;

        crate::tasks::goal::hydrate_session_task_goal_for_mutation(gcx.clone(), &session_arc)
            .await?;
        let (seq, result_truncation, advisory, completion) = {
            let mut session = session_arc.lock().await;
            if let Some(update) = &progress {
                if execution_cancellation.is_cancelled()
                    || execution_abort.load(std::sync::atomic::Ordering::Acquire)
                    || (uses_session_origin
                        && !Arc::ptr_eq(&execution_abort, &session.execution_abort))
                {
                    return Err("the originating turn was stopped or replaced; publish progress from the current turn".into());
                }
                goal_role::validate_work_progress(&session, update)?;
            }
            let mut messages = if progress_only {
                Vec::new()
            } else {
                goal_role::prepare_goal_update(
                    &session,
                    note.as_deref(),
                    plan.as_ref(),
                    "tool.update_goal",
                )?
            };
            let projection = session.try_accepted_control_projection()?;
            let base = goal_role::current_base_goal(&projection).ok_or("no goal to update")?;
            let goal_id = base.message_id.clone();
            if let Some(tasks) = tasks {
                messages.push(internal_roles::goal_delta(
                    "tool.update_goal",
                    json!({"target": "tasks", "goal_id": goal_id, "tasks": tasks}),
                    "",
                ));
            }
            let completion = completion.map(|report| {
                if !crate::chat::goal_verifier::should_verify_goal_on_done(&session) {
                    let status = session.goal.as_ref().map(|goal| json!(goal.status));
                    return Err(format!(
                        "completion requires an active goal (status: {}); check get_goal before retrying. For a paused goal, wait for the owner to resume pursuit.",
                        status.as_ref().and_then(Value::as_str).unwrap_or("missing")
                    ));
                }
                let mut proposed = projection.messages.clone();
                proposed.extend(messages.iter().cloned());
                Ok(crate::chat::goal_completion::Request {
                    goal_id,
                    revision: goal_role::goal_revision_from_messages(&proposed),
                    report,
                })
            }).transpose()?;
            let seq = goal_delta_count_including_queued(&session)? + usize::from(note.is_some());
            let result_truncation = messages.iter().find_map(|m| {
                let payload = m.extra.get("event")?.get("payload")?;
                payload["truncated"].as_bool().filter(|v| *v).map(|_| {
                    internal_roles::PlanDeltaTruncation {
                        original_chars: payload["original_chars"].as_u64().unwrap_or_default()
                            as usize,
                        kept_chars: payload["kept_chars"].as_u64().unwrap_or_default() as usize,
                    }
                })
            });
            if !messages.is_empty() {
                let mut delivery = PendingDelivery::new(messages, push, "tool.update_goal", false);
                delivery.after_tool_call_id = Some(tool_call_id.clone());
                session.enqueue_delivery(delivery)?;
            }
            if let Some(update) = &progress {
                let revision = goal_role::goal_revision(&session);
                if session.publish_work_progress(
                    update.clone(),
                    Some(tool_call_id.clone()),
                    revision,
                ) && session.task_goal_messages.is_none()
                {
                    session.emit_goal_status();
                }
            }
            if let Some((kind, detail)) = &fact {
                if session.goal.is_none() {
                    return Err("no goal to record a fact for".into());
                }
                session.goal_push_event(refact_chat_api::GoalEvent {
                    at_ms: crate::agents::approval::now_ms(),
                    kind: format!("work_{kind}"),
                    text: detail.to_string(),
                });
                if kind == "handed_off"
                    && session.goal.as_ref().is_some_and(|goal| {
                        matches!(
                            goal.status,
                            refact_chat_api::GoalStatus::Active
                                | refact_chat_api::GoalStatus::Verifying
                        )
                    })
                {
                    session
                        .goal_set_status_reason(refact_chat_api::GoalStatus::Paused, "handed_off");
                }
                if session.task_goal_messages.is_none() {
                    session.emit_goal_status();
                }
            }
            let advisory = crate::chat::evidence::unverifiable_goal_criteria(&session, &policy);
            (seq, result_truncation, advisory, completion)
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
        let mut result = update_goal_tool_result(seq, result_truncation);
        if let Some((kind, _)) = &fact {
            if progress.is_none() {
                crate::chat::trajectories::maybe_save_trajectory_background(
                    app.clone(),
                    session_arc.clone(),
                );
            }
            result["fact"] = json!(kind);
            result["facts"] =
                crate::chat::goal_role::work_facts(session_arc.lock().await.goal.as_ref());
        }
        if progress.is_some() {
            crate::chat::trajectories::maybe_save_trajectory_background(app, session_arc.clone());
            result["work_progress"] = json!(session_arc
                .lock()
                .await
                .goal
                .as_ref()
                .and_then(|goal| goal.work_progress.as_ref()));
        }
        if plan.is_some() {
            let session = session_arc.lock().await;
            let projection = session.try_accepted_control_projection()?;
            if let Some(plan) = goal_role::current_goal_plan(
                &projection.messages,
                crate::runtime_settings::plan_projection_limits(),
                false,
            ) {
                result["plan"] =
                    json!({"seq":plan.delta_count,"truncated":result_truncation.is_some()});
            }
        }
        let mut extra = serde_json::Map::new();
        if progress_only {
            extra.insert("goal_progress_only".into(), json!(true));
        }
        if let Some(completion) = completion {
            result["completion"] = json!("verification_requested");
            extra.insert(
                crate::chat::goal_completion::REQUEST_KEY.into(),
                json!(completion),
            );
        }
        let mut result = result.to_string();
        if !advisory.is_empty() {
            result.push_str(&format!("\n\nAdvisory:\n- {}", advisory.join("\n- ")));
        }

        Ok((
            false,
            vec![ContextEnum::ChatMessage(ChatMessage {
                role: "tool".to_string(),
                content: ChatContent::SimpleText(result),
                tool_call_id: tool_call_id.clone(),
                extra,
                ..Default::default()
            })],
        ))
    }
}

fn update_goal_tool_result(
    seq: usize,
    truncation: Option<internal_roles::PlanDeltaTruncation>,
) -> Value {
    let Some(truncation) = truncation else {
        return json!({"seq": seq, "truncated": false});
    };
    json!({
        "seq": seq,
        "truncated": true,
        "original_chars": truncation.original_chars,
        "kept_chars": truncation.kept_chars,
    })
}

fn goal_delta_count_including_queued(session: &ChatSession) -> Result<usize, String> {
    Ok(goal_role::effective_goal_delta_count(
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

    #[test]
    fn facts_are_kept_as_self_reported_and_reconciled_needs_its_attempt() {
        let (kind, detail) =
            parse_fact(&json!({"kind": "landed", "candidate": "c1", "target": "main"})).unwrap();
        assert_eq!(kind, "landed");
        assert_eq!(detail["provenance"], "self_reported");
        let (kind, detail) =
            parse_fact(&json!({"kind": "reconciled", "attempt": 2, "summary": "checked"})).unwrap();
        assert_eq!(kind, "reconciled");
        assert_eq!(detail["attempt"], 2);
        assert!(parse_fact(&json!({"kind": "reconciled", "summary": "checked"})).is_err());
        assert!(parse_fact(&json!({"kind": "reconciled", "attempt": 0, "summary": "x"})).is_err());
        assert!(parse_fact(&json!({"kind": "verified"})).is_err());
    }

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

    use refact_chat_api::GoalBudget;
    use crate::app_state::AppState;
    use crate::call_validation::{ChatToolCall, ChatToolFunction};
    use crate::chat::internal_roles::EVENT_ROLE;
    use crate::llm::adapter::{AdapterSettings, LlmWireAdapter};
    use crate::llm::adapters::openai_chat::OpenAiChatAdapter;

    const CHAT_ID: &str = "update-goal-chat";

    async fn ccx_for_session(
        session: ChatSession,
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
    async fn appends_goal_delta_event() {
        let mut session = ChatSession::new(CHAT_ID.to_string());
        crate::chat::goal_role::install_goal(
            &mut session,
            "agent",
            "base goal",
            true,
            GoalBudget::default(),
        );
        session.add_message(internal_roles::goal_delta(
            "tool.update_goal",
            json!({"seq": 1}),
            "first note",
        ));
        let (gcx, ccx) = ccx_for_session(session).await;
        let mut tool = ToolUpdateGoal {
            config_path: String::new(),
        };
        let args = HashMap::from([("note".to_string(), json!("second note"))]);

        let (_, messages) = tool
            .tool_execute(ccx.clone(), &"call".to_string(), &args)
            .await
            .unwrap();

        assert_eq!(
            tool_result_json(&messages),
            json!({"seq": 2, "truncated": false})
        );
        let session_arc = gcx
            .chat_sessions
            .read()
            .await
            .get(CHAT_ID)
            .cloned()
            .unwrap();
        let session = session_arc.lock().await;
        assert_eq!(delivery_messages(&session).len(), 1);
        assert_eq!(delivery_messages(&session)[0].role, EVENT_ROLE);
        assert_eq!(content_text(&delivery_messages(&session)[0]), "second note");
        let event = delivery_messages(&session)[0].extra["event"].clone();
        assert_eq!(event["subkind"], "goal_delta");
        assert_eq!(event["source"], "tool.update_goal");
        assert_eq!(event["payload"]["seq"], 2);
        assert_eq!(
            event["payload"]["goal_id"],
            goal_role::current_base_goal(&session).unwrap().message_id
        );
    }

    #[tokio::test]
    async fn missing_note_errors() {
        let session = ChatSession::new(CHAT_ID.to_string());
        let (_gcx, ccx) = ccx_for_session(session).await;
        let mut tool = ToolUpdateGoal {
            config_path: String::new(),
        };

        let err = tool
            .tool_execute(ccx, &"call".to_string(), &HashMap::new())
            .await
            .unwrap_err();

        assert_eq!(
            err,
            "provide at least one of note, plan, tasks, progress, completion, or fact"
        );
    }

    #[tokio::test]
    async fn progress_only_readback_is_not_goal_evidence() {
        let mut session = ChatSession::new(CHAT_ID.to_string());
        session.install_goal("agent", "Ship", true, GoalBudget::default());
        session.add_message(assistant_tool_call("progress-call", "update_goal", "{}"));
        let (gcx, ccx) = ccx_for_session(session).await;
        let args = HashMap::from([(
            "progress".into(),
            json!({
                "position": {"stage": {"label": "Checking CI"}}
            }),
        )]);
        let mut tool = ToolUpdateGoal {
            config_path: String::new(),
        };
        let (_, mut results) = tool
            .tool_execute(ccx.clone(), &"progress-call".into(), &args)
            .await
            .unwrap();
        assert_eq!(
            tool_result_json(&results)["work_progress"]["position"]["stage"]["label"],
            "Checking CI"
        );
        let ContextEnum::ChatMessage(reply) = results.pop().unwrap() else {
            panic!("expected progress tool result");
        };
        let session = gcx
            .chat_sessions
            .read()
            .await
            .get(CHAT_ID)
            .cloned()
            .unwrap();
        session.lock().await.add_message(reply);
        assert!(!session.lock().await.goal_turn_evidence);

        ccx.lock().await.execution_cancellation.cancel();
        let before = session.lock().await.goal_ledger.clone();
        assert!(tool.tool_execute(ccx, &"late".into(), &args).await.is_err());
        assert_eq!(session.lock().await.goal_ledger, before);
    }

    #[tokio::test]
    async fn outcome_facts_stay_separate_and_handoff_pauses_pursuit() {
        let mut session = ChatSession::new(CHAT_ID.to_string());
        session.install_goal("agent", "Ship", true, GoalBudget::default());
        session.add_message(assistant_tool_call("fact-call", "update_goal", "{}"));
        let (gcx, ccx) = ccx_for_session(session).await;
        let mut tool = ToolUpdateGoal {
            config_path: String::new(),
        };
        let handoff = HashMap::from([(
            "fact".into(),
            json!({
                "kind": "handed_off", "deliverables": ["patch"], "open_gaps": ["docs"]
            }),
        )]);
        let (_, results) = tool
            .tool_execute(ccx.clone(), &"fact-call".into(), &handoff)
            .await
            .unwrap();
        let result = tool_result_json(&results);
        assert_eq!(result["fact"], "handed_off");
        assert_eq!(result["facts"]["handed_off"]["open_gaps"][0], "docs");
        assert!(
            result["facts"].get("accepted").is_none(),
            "a handoff is not an acceptance"
        );
        let session = gcx
            .chat_sessions
            .read()
            .await
            .get(CHAT_ID)
            .cloned()
            .unwrap();
        assert_eq!(
            session.lock().await.goal.as_ref().unwrap().status,
            refact_chat_api::GoalStatus::Paused,
            "a handoff stops pursuit without verification"
        );
        let completion = HashMap::from([(
            "completion".into(),
            json!({
                "summary": "Done", "report": "Patch ready"
            }),
        )]);
        let error = tool
            .tool_execute(ccx.clone(), &"fact-call".into(), &completion)
            .await
            .unwrap_err();
        assert!(
            error.contains("status: paused") && error.contains("get_goal"),
            "{error}"
        );
        assert_eq!(
            session.lock().await.goal.as_ref().unwrap().status,
            refact_chat_api::GoalStatus::Paused
        );
        let landed = HashMap::from([(
            "fact".into(),
            json!({"kind": "landed", "candidate": "a18c", "target": "main"}),
        )]);
        let (_, results) = tool
            .tool_execute(ccx.clone(), &"fact-call".into(), &landed)
            .await
            .unwrap();
        let facts = &tool_result_json(&results)["facts"];
        assert_eq!(facts["landed"]["candidate"], "a18c");
        assert!(
            facts.get("verified_on_target").is_none(),
            "landed is not verified"
        );
        let incomplete = HashMap::from([("fact".into(), json!({"kind": "accepted"}))]);
        assert!(tool
            .tool_execute(ccx, &"fact-call".into(), &incomplete)
            .await
            .unwrap_err()
            .contains("basis"));
    }

    #[tokio::test]
    async fn update_goal_side_effects_are_after_tool_result() {
        let mut session = ChatSession::new(CHAT_ID.to_string());
        crate::chat::goal_role::install_goal(
            &mut session,
            "agent",
            "base goal",
            true,
            GoalBudget::default(),
        );
        session.add_message(assistant_tool_call(
            "call-goal",
            "update_goal",
            r#"{"note":"new"}"#,
        ));
        let (gcx, ccx) = ccx_for_session(session).await;
        let session_arc = gcx
            .chat_sessions
            .read()
            .await
            .get(CHAT_ID)
            .cloned()
            .unwrap();

        let mut tool = ToolUpdateGoal {
            config_path: String::new(),
        };
        let args = HashMap::from([("note".to_string(), json!("new"))]);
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
        assert_eq!(roles, vec!["goal", "assistant", "tool", "event"]);
        assert_eq!(
            session.messages[3].extra["event"]["subkind"],
            json!("goal_delta")
        );
        assert_openai_tool_result_not_preceded_by_hidden_role(session.messages.clone());
    }
}
