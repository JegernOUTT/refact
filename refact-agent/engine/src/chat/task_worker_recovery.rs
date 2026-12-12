use std::sync::Arc;

use serde_json::json;
use tokio::sync::Mutex;

use super::session_runtime::{restore_session_if_trajectory_exists, SessionRestore};
use super::tools::{self, ExecuteToolsOptions, ToolBatchBinding};
use super::types::{ChatSession, SessionState};
use crate::app_state::AppState;
use crate::call_validation::{ChatToolCall, ChatToolFunction};
use crate::ext::hooks::HookEvent;
use crate::ext::hooks_runner::{run_control_hooks, ControlVerdict, HookActivityOwner, HookPayload};
use crate::tasks::{admission, storage, types::BoardCard};
use crate::yaml_configs::mode_scope::ScopeBinding;

const RESTART: &str = "restart_agent";

fn restart_call(card: &BoardCard, worker: &ChatSession, owner: &str) -> Option<ChatToolCall> {
    let interruption = worker.runtime.interruption.as_ref()?;
    if worker.runtime.state != SessionState::Interrupted
        || interruption.condition != "needs_fresh_admission"
        || interruption.owner_chat_id.as_deref() != Some(owner)
        || worker.board_restored_pending_tools
        || worker.has_pending_tool_result_window()
        || worker.planner_paused()
        || worker.closed
        || card.agent_chat_id.as_deref() != Some(&worker.chat_id)
    {
        return None;
    }
    Some(ChatToolCall {
        id: uuid::Uuid::new_v4().to_string(),
        index: None,
        tool_type: "function".into(),
        function: ChatToolFunction {
            name: RESTART.into(),
            arguments: json!({
                "card_id": card.id, "mode": "resume", "expected_previous_chat_id": worker.chat_id,
            })
            .to_string(),
        },
        extra_content: None,
        started_at_ms: None,
        completed_at_ms: None,
    })
}

async fn dispatch(
    app: &AppState,
    planner: &Arc<Mutex<ChatSession>>,
    call: ChatToolCall,
) -> Result<(), String> {
    let (thread, allowed, binding, revision) = {
        let session = planner.lock().await;
        (
            session.effective_thread(),
            session.active_command.allowed_tools.clone(),
            ScopeBinding::of(&session),
            session.settings_revision(),
        )
    };
    let scope = binding.resolve(&app.gcx);
    let model = Some(thread.model.as_str());
    let execution_scope = thread
        .worktree
        .as_ref()
        .map(|w| w.root.to_string_lossy().into_owned());
    let intent = super::generation::tool_catalog_intent_for_thread(app, &thread).await;
    let catalog = crate::tools::tools_list::chat_execution_catalog_in_scope(
        app,
        &thread,
        model,
        execution_scope.as_deref(),
        intent,
        &scope,
    )
    .await;
    if !catalog.index.tools.iter().any(|tool| {
        tool.name == RESTART
            && matches!(
                tool.source.source_type,
                refact_tool_api::ToolSourceType::Builtin
            )
    }) {
        return Err("restart_agent is unavailable in this planner".into());
    }
    let ccx = tools::build_tool_execution_context(app.clone(), 4096, &[], &thread, None).await?;
    crate::agents::tool_authority::authorize_tool(&ccx, Some(&catalog), &allowed, RESTART).await?;
    let pool = tools::acquire_session_turn_tool_pool(
        app,
        planner,
        &thread,
        &thread.mode,
        model,
        &catalog,
        None,
    )
    .await;
    let calls = [call];
    let (asks, denials) = tools::check_tools_confirmation_with_pool(
        app.clone(),
        &calls,
        &[],
        &thread,
        Some(&catalog),
        &thread.mode,
        model,
        &allowed,
        "",
        pool.as_ref(),
        Some(&scope),
    )
    .await;
    if !asks.is_empty() || !denials.is_empty() {
        return Err("restart_agent requires approval or is denied".into());
    }
    let owner = HookActivityOwner::capture(binding);
    let root = scope.root().ok_or("Planner project is unavailable")?;
    let payload = HookPayload::new(
        &HookEvent::PreToolUse,
        thread.id.clone(),
        root.display().to_string(),
    )
    .with_tool(
        RESTART,
        Some(serde_json::from_str(&calls[0].function.arguments).map_err(|e| e.to_string())?),
    )
    .credited_to(Some(owner.clone()));
    if !matches!(
        run_control_hooks(app.clone(), HookEvent::PreToolUse, payload).await,
        ControlVerdict::Allow
    ) {
        return Err("A hook refused or changed the pinned restart".into());
    }
    {
        let session = planner.lock().await;
        if session.settings_revision() != revision
            || session.closed
            || session.runtime.paused
            || session
                .abort_flag
                .load(std::sync::atomic::Ordering::Acquire)
            || session.active_command.allowed_tools != allowed
            || !app
                .chat
                .sessions
                .committed_session(&thread.id)
                .is_some_and(|live| Arc::ptr_eq(&live, planner))
        {
            return Err("Planner changed during restart".into());
        }
    }
    let options = ExecuteToolsOptions {
        checked_binding: Some(ToolBatchBinding {
            catalog,
            pool,
            mode: thread.mode.clone(),
            model: Some(thread.model.clone()),
            execution_scope,
        }),
        allowed_tools: allowed,
        activity_owner: Some(owner),
        wait_until_terminal: true,
        ..Default::default()
    };
    let (results, _) = tools::execute_tools_with_session(
        app.clone(),
        planner.clone(),
        &calls,
        &[],
        &thread,
        &thread.mode,
        model,
        options,
    )
    .await;
    let result = results
        .iter()
        .find(|msg| msg.tool_call_id == calls[0].id)
        .ok_or("Restart outcome unknown; inspect the current card")?;
    if result.tool_failed != Some(false) {
        return Err(super::diagnostics::safe_provider_error_diagnostic(
            &result.content.content_text_only(),
        ));
    }
    Ok(())
}

pub(super) async fn on_planner_resume(
    app: &AppState,
    planner: &Arc<Mutex<ChatSession>>,
) -> Result<(), String> {
    let (task, owner) = {
        let session = planner.lock().await;
        let Some(meta) = session
            .thread
            .task_meta
            .as_ref()
            .filter(|m| m.role == "planner")
        else {
            return Ok(());
        };
        if session.thread.mode != "task_planner"
            || session.planner_paused()
            || session.runtime.paused
            || !session.runtime.pause_reasons.is_empty()
            || !session
                .goal
                .as_ref()
                .is_some_and(|g| g.active && g.status == refact_chat_api::GoalStatus::Active)
        {
            return Ok(());
        }
        (meta.task_id.clone(), session.chat_id.clone())
    };
    let binding = storage::bound_planner_binding(app.gcx.clone(), &task, &owner).await?;
    let board = binding
        .scope(storage::load_board(app.gcx.clone(), &task))
        .await?;
    board.require_owner(&owner)?;
    for card in &board.cards {
        let Some(id) = card.agent_chat_id.as_deref() else {
            continue;
        };
        if card.column != "doing"
            || card.started_at.is_none()
            || card.completed_at.is_some()
            || card.paused_at.is_some()
            || card.paused_by.is_some()
            || card.agent_worktree_name.is_none()
            || card.ab_variants.is_some()
            || !card.team_members.is_empty()
            || board.card_claim(&card.id).is_some()
            || admission::current_attempt(id).is_some()
            || app.agent_executions.get(id).is_some()
        {
            continue;
        }
        let restored =
            restore_session_if_trajectory_exists(app.clone(), &app.chat.sessions, id).await;
        let result = match (restored, app.chat.sessions.committed_session(id)) {
            (SessionRestore::Open, Some(worker)) => {
                let call = {
                    let worker = worker.lock().await;
                    if !crate::tools::task_tool_helpers::matches_assigned_worker(
                        &worker.thread,
                        &task,
                        &card.id,
                        card.assignee.as_deref().unwrap_or_default(),
                        id,
                    ) {
                        continue;
                    }
                    restart_call(card, &worker, &owner)
                };
                match call {
                    Some(call) => dispatch(app, planner, call).await,
                    None => Err("Inspect the previous worker and checkout. Resolve any holds or unknown tool outcomes before using restart_agent with mode=resume. Do not replay tools.".into()),
                }
            }
            _ => Err(
                "Previous worker could not be restored; inspect the card and retained checkout"
                    .into(),
            ),
        };
        let message = match result {
            Ok(()) => format!(
                "{}: replacement worker queued on the retained checkout.",
                card.id
            ),
            Err(reason) => format!("{}: automatic recovery not confirmed. {reason}", card.id),
        };
        planner
            .lock()
            .await
            .add_message(super::internal_roles::event(
                super::internal_roles::EventSubkind::SystemNotice,
                "chat.task_worker_recovery",
                json!({"card_id":card.id,"previous_chat_id":id}),
                message,
            ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call_validation::{ChatMessage, ContextEnum};
    use crate::chat::task_agent_monitor_fixture::setup_monitor_case;
    use crate::tools::tools_description::Tool;
    use std::collections::HashMap;
    use serde_json::Value;

    struct Restart(Arc<Mutex<Vec<Value>>>);

    #[async_trait::async_trait]
    impl Tool for Restart {
        fn tool_description(&self) -> refact_tool_api::ToolDesc {
            refact_tool_api::ToolDesc {
                name: RESTART.into(),
                display_name: RESTART.into(),
                experimental: false,
                description: String::new(),
                allow_parallel: false,
                input_schema: json!({"type":"object", "properties": {}}),
                output_schema: None,
                annotations: None,
                source: refact_tool_api::ToolSource {
                    source_type: refact_tool_api::ToolSourceType::Builtin,
                    config_path: String::new(),
                },
            }
        }

        async fn tool_execute(
            &mut self,
            context: Arc<Mutex<crate::at_commands::at_commands::AtCommandsContext>>,
            call_id: &String,
            args: &HashMap<String, Value>,
        ) -> Result<(bool, Vec<ContextEnum>), String> {
            assert_eq!(context.lock().await.chat_id, "planner-test");
            self.0.lock().await.push(json!(args));
            let mut result = ChatMessage::new("tool".into(), "queued".into());
            result.tool_call_id = call_id.clone();
            Ok((false, vec![ContextEnum::ChatMessage(result)]))
        }
    }

    #[tokio::test]
    async fn only_a_clean_interrupted_worker_is_readmitted_on_owner_resume() {
        let (dir, mut app, task, id, worker, planner) = setup_monitor_case(
            "doing",
            SessionState::Idle,
            std::time::Duration::ZERO,
            Vec::new(),
        )
        .await;
        let root = dir.path().canonicalize().unwrap();
        crate::yaml_configs::customization_registry::tests::commit_project_registry(
            &app.gcx, &root,
        )
        .await;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let captured = calls.clone();
        app.tool_registry = Arc::new(
            crate::app_state::AppToolRegistry::with_fixture_tool_factory(
                app.gcx.clone(),
                Arc::new(move || vec![Box::new(Restart(captured.clone()))]),
            ),
        );
        storage::update_board_atomic(app.gcx.clone(), &task, |board| {
            board.transfer_owner("planner-test", 1);
            board.cards[0].agent_worktree_name = Some("retained".into());
            Ok(())
        })
        .await
        .unwrap();
        {
            let mut s = planner.lock().await;
            s.runtime.state = SessionState::Idle;
            s.draft_message = None;
            s.work_project_root = Some(root);
            s.thread.mode = "task_planner".into();
            s.thread.model = "test/model".into();
            s.install_goal("task_planner", "Finish cards", true, Default::default());
            s.goal_set_status_reason(refact_chat_api::GoalStatus::Active, "goal_control");
        }
        {
            let mut s = worker.lock().await;
            super::super::session_runtime::interrupt_board_execution(
                &mut s,
                admission::ExecutionUnavailable::Missing,
            );
            s.board_restored_pending_tools = true;
        }
        on_planner_resume(&app, &planner).await.unwrap();
        assert!(calls.lock().await.is_empty());
        worker.lock().await.board_restored_pending_tools = false;
        planner.lock().await.active_command.allowed_tools = vec!["check_agents".into()];
        on_planner_resume(&app, &planner).await.unwrap();
        assert!(calls.lock().await.is_empty());
        {
            let mut session = planner.lock().await;
            session.active_command.allowed_tools.clear();
            session.goal_set_status_reason(refact_chat_api::GoalStatus::Paused, "goal_control");
        }
        crate::tasks::goal::commit_session_task_goal(app.gcx.clone(), &planner)
            .await
            .unwrap();
        let request = serde_json::from_value(json!({
            "client_request_id": "resume-board", "type": "goal_control", "action": "resume"
        }))
        .unwrap();
        let outcome = super::super::queue::command_handlers::handle_queue_command(
            app.clone(),
            planner.clone(),
            request,
        )
        .await;
        assert!(matches!(
            outcome,
            super::super::queue::command_handlers::QueueCommandOutcome::Finished
        ));
        assert_eq!(
            planner.lock().await.goal_status,
            Some(refact_chat_api::GoalStatus::Active)
        );
        let notices: Vec<_> = planner
            .lock()
            .await
            .messages
            .iter()
            .filter(|m| m.role == "event")
            .map(|m| m.content.content_text_only())
            .collect();
        assert_eq!(
            *calls.lock().await,
            [json!({
                "card_id":"T-1", "mode":"resume", "expected_previous_chat_id":id
            })],
            "{notices:?}"
        );
        assert!(notices
            .last()
            .unwrap()
            .contains("replacement worker queued"));
    }
}
