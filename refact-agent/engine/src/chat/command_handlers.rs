use super::*;
use crate::wiring::buddy::{chat_reaction as maybe_enqueue_chat_reaction, AcceptedUserMessage};
use crate::chat::browser_context;
use crate::chat::generation::{
    prepare_session_preamble_and_knowledge, start_generation_with_enrichment,
};
use crate::chat::handlers::instant_settings::{
    published_caps, verify_session_locked, PinnedOrdinary, SendPin,
};
use crate::chat::{browser_decisions, delivery, prompt_run, session, trajectories, types};
use crate::chat::collaboration::history::{EditLock, HistoryEdit};
use crate::ext::hooks::HookEvent;
use crate::ext::hooks_runner::{
    ControlVerdict, HookPayload, PromptHookCaptureError, PromptHookCheck, PromptHookView,
    run_pinned_prompt_hooks,
};
use crate::ext::skill_activation::Activation;
use crate::ext::slash_expand::expand_slash_command;
use refact_buddy_core::user_action::UserAction;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum QueueCommandOutcome {
    Continue,
    AppendedWithoutDispatch,
    Finished,
}

pub(super) struct QueueCommandContext {
    author: Option<refact_chat_api::MessageAuthor>,
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
    request_id: String,
    native_guard: Option<refact_chat_api::NativeApprovalGuard>,
    supervision_guard: Option<refact_chat_api::SupervisionCommandGuard>,
    board_operation: AMutex<Option<crate::chat::session_runtime::BoardOperation>>,
}

impl QueueCommandContext {
    async fn release_board_operation(&self) {
        self.board_operation.lock().await.take();
    }

    #[cfg(test)]
    pub(super) fn for_test(
        app: AppState,
        session_arc: Arc<AMutex<ChatSession>>,
        request_id: &str,
    ) -> Self {
        Self {
            app,
            session_arc,
            request_id: request_id.into(),
            author: None,
            native_guard: None,
            supervision_guard: None,
            board_operation: AMutex::new(None),
        }
    }
}

#[cfg(test)]
pub(super) async fn prepare_user_message_for_test(
    context: &QueueCommandContext,
    content: serde_json::Value,
) -> PreparedUserMessage {
    prepare_user_message(context, content, vec![], vec![], false, None, vec![])
        .await
        .unwrap()
        .0
}

#[cfg(test)]
pub(super) async fn admit_test_pin(context: &QueueCommandContext) {
    crate::chat::enqueue_live_test_send(
        &context.app,
        &context.session_arc,
        crate::chat::queued_user_message(
            &context.request_id,
            serde_json::json!({"content": "test send"}),
        ),
    )
    .await;
    let mut session = context.session_arc.lock().await;
    session
        .command_queue
        .retain(|request| request.client_request_id != context.request_id);
    session.command_enqueued_at.remove(&context.request_id);
    session
        .settings
        .get_mut()
        .unwrap()
        .claim_queued(&context.request_id);
}

#[cfg(test)]
pub(super) async fn park_test_browser_pin(context: &QueueCommandContext, pending_message_id: &str) {
    let original = format!("{}-original", context.request_id);
    crate::chat::enqueue_live_test_send(
        &context.app,
        &context.session_arc,
        crate::chat::queued_user_message(&original, serde_json::json!({"content": "parked"})),
    )
    .await;
    let mut session = context.session_arc.lock().await;
    session
        .command_queue
        .retain(|request| request.client_request_id != original);
    session.command_enqueued_at.remove(&original);
    let pending = session.pending_browser_message.as_ref().unwrap();
    assert_eq!(pending.pending_message_id, pending_message_id);
    let settings = session.settings.get_mut().unwrap();
    let pin = settings.queued.remove(&original).unwrap();
    settings.park_browser(pending_message_id.into(), pin);
}

#[cfg(test)]
pub(super) async fn add_user_messages_for_test(
    context: &QueueCommandContext,
    prepared: PreparedUserMessage,
) -> bool {
    add_user_messages(context, prepared).await
}

/// Latches who starts the turn this command starts (A2); whether a turn may raise engine change
/// cards is decided from this latch, never from the transcript.
pub fn latch_turn_origin(session: &mut ChatSession, request: &CommandRequest) {
    latch_command_turn_origin(session, &request.client_request_id, &request.command);
}

fn latch_command_turn_origin(session: &mut ChatSession, request_id: &str, command: &ChatCommand) {
    let source = session.messages.iter().rev().find_map(|message| {
        message
            .extra
            .get(refact_chat_api::DELIVERY_EXTRA_KEY)?
            .get("source")?
            .as_str()
    });
    if let Some(origin) = refact_chat_history::history_gates::turn_origin_of(
        request_id,
        command,
        session.turn_origin.as_ref(),
        source,
        crate::agents::approval::now_ms(),
    ) {
        session.turn_origin = Some(origin);
    }
    match command {
        ChatCommand::UserMessage {
            client_message_id, ..
        } => session.turn_client = client_message_id.clone(),
        ChatCommand::RetryFromIndex {
            ..
        }
        | ChatCommand::Regenerate {}
        | ChatCommand::StartCompressionContinuation {}
        | ChatCommand::UpdateMessage {
            regenerate: true, ..
        }
        | ChatCommand::RemoveMessage {
            regenerate: true, ..
        } => session.turn_client = None,
        ChatCommand::DeliverMessages {
            delivery,
        } if delivery.wake => session.turn_client = None,
        _ => {}
    }
}

/// An accepted question answer starts the turn that continues after it; a refused one leaves
/// the turn it arrived during untouched.
pub fn latch_answer_turn(session: &mut ChatSession, request_id: &str) {
    session.turn_client = Some(request_id.to_owned());
}

#[cfg(test)]
tokio::task_local! {
    static COMPANION_PREPARATION_GATE: (bool, Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
}

#[cfg(test)]
mod companion_command_gate_tests {
    use super::*;

    #[test]
    fn companion_rejects_settings_and_history_mutation() {
        for value in [
            serde_json::json!({"type":"set_params","patch":{"tool_use":"agent"}}),
            serde_json::json!({"type":"restore_messages","messages":[]}),
            serde_json::json!({"type":"regenerate"}),
        ] {
            let command: ChatCommand = serde_json::from_value(value).unwrap();
            assert!(!crate::chat::companion::command_allowed(&command));
        }
    }

    #[tokio::test]
    async fn companion_send_accepts_title_churn_but_rejects_a_changed_source() {
        for source_changed_at in [None, Some(false), Some(true)] {
            let after_append = source_changed_at == Some(true);
            let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
            let chat_id = uuid::Uuid::new_v4().to_string();
            let mut live = ChatSession::new(chat_id.clone());
            live.thread.buddy_meta = Some(refact_chat_api::BuddyThreadMeta {
                is_buddy_chat: true,
                buddy_chat_kind: "companion".into(),
                workflow_id: None,
                source_chat_id: Some("original-source".into()),
                source_project: Some("original-project".into()),
                source_created_at: Some("original-incarnation".into()),
            });
            live.set_planner_pause("fixture".into(), None);
            let live = Arc::new(AMutex::new(live));
            app.chat
                .sessions
                .write()
                .await
                .insert(chat_id, live.clone());
            let context = QueueCommandContext::for_test(app, live.clone(), "question");
            admit_test_pin(&context).await;
            let mut events = live.lock().await.subscribe();
            let entered = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            let mut send = Box::pin(COMPANION_PREPARATION_GATE.scope(
                (after_append, entered.clone(), release.clone()),
                Box::pin(handle_user_message(
                    &context,
                    serde_json::json!("What happened?"),
                    vec![],
                    vec![],
                    false,
                    Some("client-question".into()),
                    vec![],
                )),
            ));
            assert!(futures::poll!(&mut send).is_pending());
            assert!(futures::poll!(std::pin::pin!(entered.notified())).is_ready());
            {
                let mut session = live.lock().await;
                session.set_title("New title".into(), true);
                assert_eq!(
                    session.messages.iter().any(|m| m.role == "user"),
                    after_append
                );
                if source_changed_at.is_some() {
                    session
                        .thread
                        .buddy_meta
                        .as_mut()
                        .unwrap()
                        .source_created_at = Some("new-incarnation".into());
                }
            }
            release.notify_one();
            let outcome = send.await;
            let session = live.lock().await;
            let user_messages: Vec<_> = session
                .messages
                .iter()
                .filter(|m| m.role == "user")
                .collect();
            if after_append {
                assert!(matches!(
                    outcome,
                    QueueCommandOutcome::AppendedWithoutDispatch
                ));
                assert!(!session.has_pending_settings_dispatch());
                assert_eq!(user_messages.len(), 1);
                assert_eq!(
                    user_messages[0].content.content_text_only(),
                    "What happened?"
                );
                assert!(session.messages.iter().any(|m| m.role == "error"
                    && m.content
                        .content_text_only()
                        .contains("Companion source or model changed")));
            } else if source_changed_at.is_some() {
                assert!(matches!(outcome, QueueCommandOutcome::Continue));
                assert!(user_messages.is_empty());
                assert!(!session.has_pending_settings_dispatch());
                let mut refused = false;
                while let Ok(raw) = events.try_recv() {
                    let event = serde_json::from_str::<EventEnvelope>(&raw).unwrap().event;
                    refused |= matches!(event,
                        ChatEvent::Ack { client_request_id, accepted: false, result: Some(result) }
                            if client_request_id == "question"
                                && result["error"] == "Companion source or model changed while preparing the question; retry"
                    );
                }
                assert!(refused);
            } else {
                assert!(matches!(outcome, QueueCommandOutcome::Finished));
                assert_eq!(user_messages.len(), 1);
                assert_eq!(
                    user_messages[0].content.content_text_only(),
                    "What happened?"
                );
                assert_eq!(
                    user_messages[0].extra[CLIENT_MESSAGE_ID_EXTRA_KEY],
                    "client-question"
                );
                assert!(session.has_pending_settings_dispatch());
            }
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
pub async fn handle_queue_command(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
    request: CommandRequest,
) -> QueueCommandOutcome {
    handle_selected_command(app, session_arc, request, None).await
}

pub(super) async fn handle_selected_command(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
    request: CommandRequest,
    goal_wake: Option<GoalWakePin>,
) -> QueueCommandOutcome {
    let _native_mutation = {
        let mut session = session_arc.lock().await;
        match super::super::session::NativeMutationGuard::enter_locked(&session_arc, &mut session) {
            Ok(guard) => guard,
            Err(error) => {
                reject_queued_command(&mut session, &request, error);
                return QueueCommandOutcome::Continue;
            }
        }
    };
    {
        let mut session = session_arc.lock().await;
        if let Some(error) =
            crate::chat::companion::command_rejection(&session.thread, &request.command)
        {
            reject_guard(&mut session, &request.client_request_id, error.into());
            return QueueCommandOutcome::Continue;
        }
        session.retire_stopped_execution();
        if !is_guarded_retry(&request.command) {
            latch_turn_origin(&mut session, &request);
        }
    }
    let board_operation = if matches!(
        &request.command,
        ChatCommand::BrowserContextDecision { .. }
            | ChatCommand::UserMessage { .. }
            | ChatCommand::RetryFromIndex { .. }
            | ChatCommand::Regenerate {}
            | ChatCommand::RecoveryRetry { .. }
            | ChatCommand::AnswerQuestions { .. }
            | ChatCommand::SubmitQuestionResponse { .. }
            | ChatCommand::IdeToolResult { .. }
            | ChatCommand::UpdateMessage {
                regenerate: true,
                ..
            }
            | ChatCommand::RemoveMessage {
                regenerate: true,
                ..
            }
    ) {
        match super::super::session_runtime::begin_board_operation(&app, &session_arc).await {
            Ok(operation) => operation,
            Err(reason) => {
                let mut session = session_arc.lock().await;
                if matches!(request.command, ChatCommand::UserMessage { .. }) {
                    reject_unappended_send(
                        &mut session,
                        &request.client_request_id,
                        reason.recovery_message(),
                    );
                } else {
                    session.emit(ChatEvent::Ack {
                        client_request_id: request.client_request_id,
                        accepted: false,
                        result: Some(serde_json::json!({ "error": reason.recovery_message() })),
                    });
                }
                return QueueCommandOutcome::Continue;
            }
        }
    } else {
        None
    };
    let context = QueueCommandContext {
        app,
        session_arc,
        request_id: request.client_request_id,
        author: request.author,
        native_guard: request.native_approval_guard,
        supervision_guard: request.supervision_guard,
        board_operation: AMutex::new(board_operation),
    };
    if let ChatCommand::GoalControl {
        action,
        work: None,
    } = &request.command
    {
        if let Some(outcome) = handle_adopted_goal_control(&context, action).await {
            return outcome;
        }
    }
    if matches!(
        &request.command,
        ChatCommand::SetGoal { .. }
            | ChatCommand::UpdateGoal { .. }
            | ChatCommand::SetGoalBudget { .. }
            | ChatCommand::GoalControl { .. }
    ) {
        if let Err(error) = crate::tasks::goal::hydrate_session_task_goal_for_mutation(
            context.app.gcx.clone(),
            &context.session_arc,
        )
        .await
        {
            reject_guard(
                &mut *context.session_arc.lock().await,
                &context.request_id,
                error,
            );
            return QueueCommandOutcome::Continue;
        }
    }
    match request.command {
        ChatCommand::RecoveryRetry {
            run_id,
            expected_revision,
            options,
            model,
        } => {
            if let Some(model) = &model {
                if context.app.gcx.published_chat_caps.load().is_none() {
                    crate::global_context::publish_startup_local_chat_caps(&context.app.gcx).await;
                }
                let resolution = match published_caps(&context.app.gcx).await {
                    Ok(caps) => crate::caps::resolve_chat_model(caps, model).map(|_| ()),
                    Err(error) => Err(error.message),
                };
                if let Err(error) = resolution {
                    reject_guard(
                        &mut *context.session_arc.lock().await,
                        &context.request_id,
                        error,
                    );
                    return QueueCommandOutcome::Continue;
                }
            }
            let chat_id = context.session_arc.lock().await.chat_id.clone();
            if let Some(reason) = crate::agents::seal::seal_reason(&context.app, &chat_id).await {
                reject_guard(
                    &mut *context.session_arc.lock().await,
                    &context.request_id,
                    reason.message(),
                );
                return QueueCommandOutcome::Continue;
            }
            let mut session = context.session_arc.lock().await;
            let valid = options.validate().is_ok()
                && options.max_retries > 0
                && session.runtime.recovery.as_ref().is_some_and(|r| {
                    r.run_id == run_id
                        && r.revision == expected_revision
                        && matches!(
                            r.state,
                            refact_core::recovery::RecoveryState::NeedsAction
                                | refact_core::recovery::RecoveryState::Exhausted
                                | refact_core::recovery::RecoveryState::Cancelled
                        )
                });
            if !valid {
                reject_guard(
                    &mut session,
                    &context.request_id,
                    "Stale recovery revision or invalid retry options".into(),
                );
                return QueueCommandOutcome::Continue;
            }
            if session.planner_paused()
                || session.goal_status.as_ref().is_some_and(|status| {
                    matches!(status, refact_chat_api::GoalStatus::Paused)
                        || (*status == refact_chat_api::GoalStatus::Stopped
                            && !session.goal_stopped_by_abort
                            && !session
                                .goal
                                .as_ref()
                                .is_some_and(|g| g.stop_reason.as_deref() == Some("manual_abort")))
                })
            {
                reject_guard(
                    &mut session,
                    &context.request_id,
                    "Resume the paused or stopped goal before retrying".into(),
                );
                return QueueCommandOutcome::Continue;
            }
            session.reactivate_goal_stopped_by_manual_abort();
            session.archive_recovery();
            let mut record = session.runtime.recovery.clone().unwrap();
            record.run_id = uuid::Uuid::new_v4().to_string();
            record.revision += 1;
            record.policy = options.clone();
            record.policy_source = refact_core::recovery::RecoveryPolicySource::Thread;
            record.attempts.clear();
            record.manual = true;
            record.retries_used = 0;
            record.state = refact_core::recovery::RecoveryState::Attempting;
            record.terminal_reason = None;
            record.deadline_at_ms =
                Some(crate::chat::recovery::now_ms().saturating_add(options.total_timeout_ms));
            record.next_retry_at_ms = None;
            if let Some(model) = model {
                crate::chat::recovery::apply_model_patch(&mut session, &model);
            }
            session.recovery_budget = Some(std::sync::Arc::new(
                refact_core::recovery::RecoveryBudget::new_manual(options),
            ));
            session.abort_flag.store(false, Ordering::SeqCst);
            session.user_interrupt_flag.store(false, Ordering::SeqCst);
            let owned_run = record.run_id.clone();
            let budget = session.recovery_budget.clone().unwrap();
            session.update_recovery(Some(record));
            session.set_runtime_state(SessionState::Idle, None);
            drop(session);
            maybe_save_trajectory_background(context.app.clone(), context.session_arc.clone());
            let stopped_before_wait = {
                let session = context.session_arc.lock().await;
                session.abort_flag.load(Ordering::SeqCst)
                    || !session.runtime.recovery.as_ref().is_some_and(|r| {
                        r.run_id == owned_run
                            && matches!(
                                r.state,
                                refact_core::recovery::RecoveryState::Waiting
                                    | refact_core::recovery::RecoveryState::Attempting
                            )
                    })
            };
            context.release_board_operation().await;
            if stopped_before_wait {
                {
                    let mut session = context.session_arc.lock().await;
                    if session
                        .runtime
                        .recovery
                        .as_ref()
                        .is_some_and(|r| r.run_id == owned_run)
                        && session
                            .recovery_budget
                            .as_ref()
                            .is_some_and(|current| Arc::ptr_eq(current, &budget))
                    {
                        session.recovery_budget = None;
                        session.abort_flag.store(false, Ordering::SeqCst);
                        session.user_interrupt_flag.store(false, Ordering::SeqCst);
                        session.queue_notify.notify_one();
                    }
                }
                maybe_save_trajectory_background(context.app.clone(), context.session_arc.clone());
                return QueueCommandOutcome::Finished;
            }
            start_generation(context.app.clone(), context.session_arc.clone()).await;
            QueueCommandOutcome::Finished
        }
        ChatCommand::RecoveryRetryNow {
            ..
        }
        | ChatCommand::PythonApprovalDecision {
            ..
        }
        | ChatCommand::PythonRunControl {
            ..
        } => QueueCommandOutcome::Continue,
        ChatCommand::SetGoal {
            content,
            budget,
            criteria,
            plan,
        } => Box::pin(handle_set_goal(&context, content, budget, criteria, plan)).await,
        ChatCommand::SetGoalBudget {
            budget,
        } => Box::pin(handle_set_goal_budget(&context, budget)).await,
        ChatCommand::UpdateGoal {
            note,
            plan,
            progress,
        } => Box::pin(handle_update_goal(&context, note, plan, progress)).await,
        ChatCommand::GoalControl {
            action,
            work: None,
        } => Box::pin(handle_goal_control(&context, action)).await,
        ChatCommand::GoalControl {
            work: Some(_), ..
        } => {
            reject_guard(
                &mut *context.session_arc.lock().await,
                &context.request_id,
                "Revision-checked goal control must use the durable store".into(),
            );
            QueueCommandOutcome::Continue
        }
        ChatCommand::UserMessage {
            content,
            attachments,
            context_files,
            suppress_auto_enrichment,
            client_message_id,
            app_context_ids,
        } => {
            Box::pin(handle_user_message(
                &context,
                content,
                attachments,
                context_files,
                suppress_auto_enrichment,
                client_message_id,
                app_context_ids,
            ))
            .await
        }
        retry @ ChatCommand::RetryFromIndex {
            ..
        } => Box::pin(handle_retry_from_index(&context, retry)).await,
        ChatCommand::SetParams {
            patch,
        } => Box::pin(handle_set_params(&context, patch)).await,
        ChatCommand::SetAppWorkspace {
            expected_revision,
            workspace,
        } => {
            match crate::chat::app_workspace::set_app_workspace_in_session(
                context.app.clone(),
                context.session_arc.clone(),
                expected_revision,
                workspace,
            )
            .await
            {
                Ok(stored) => context.session_arc.lock().await.emit(ChatEvent::Ack {
                    client_request_id: context.request_id.clone(),
                    accepted: true,
                    result: Some(serde_json::json!({"revision": stored.revision})),
                }),
                Err(error) => context.session_arc.lock().await.emit(ChatEvent::Ack {
                    client_request_id: context.request_id.clone(),
                    accepted: false,
                    result: Some(error.to_json()),
                }),
            }
            QueueCommandOutcome::Finished
        }
        ChatCommand::Abort {} => Box::pin(handle_abort(&context)).await,
        ChatCommand::AnswerQuestions {
            tool_call_id,
            answers,
            asked_at_ms,
        } => {
            Box::pin(handle_answer_questions(
                &context,
                tool_call_id,
                answers,
                asked_at_ms,
                None,
            ))
            .await
        }
        ChatCommand::SubmitQuestionResponse {
            tool_call_id,
            asked_at_ms,
            response,
        } => {
            if context.supervision_guard.is_some() {
                let mut session = context.session_arc.lock().await;
                reject_question_answers(
                    &mut session,
                    &context.request_id,
                    "structured question responses require an explicit user response".into(),
                );
                return QueueCommandOutcome::Continue;
            }
            Box::pin(handle_answer_questions(
                &context,
                tool_call_id,
                Vec::new(),
                Some(asked_at_ms),
                Some(response),
            ))
            .await
        }
        ChatCommand::CleanBackgroundProcesses {
            include_services,
        } => {
            Box::pin(handle_clean_background_processes(
                &context,
                include_services,
            ))
            .await
        }
        ChatCommand::ToolDecision {
            tool_call_id,
            accepted,
            admitted_pause,
        } => {
            Box::pin(handle_tool_decision(
                &context,
                tool_call_id,
                accepted,
                admitted_pause,
            ))
            .await
        }
        ChatCommand::ToolDecisions {
            decisions,
            admitted_pause,
            ..
        } => Box::pin(handle_tool_decisions(&context, decisions, admitted_pause)).await,
        ChatCommand::IdeToolResult {
            tool_call_id,
            content,
            tool_failed,
        } => {
            Box::pin(handle_ide_tool_result(
                &context,
                tool_call_id,
                content,
                tool_failed,
            ))
            .await
        }
        ChatCommand::UpdateMessage {
            message_id,
            content,
            attachments,
            regenerate,
        } => {
            Box::pin(handle_update_message(
                &context,
                message_id,
                content,
                attachments,
                regenerate,
            ))
            .await
        }
        ChatCommand::RemoveMessage {
            message_id,
            regenerate,
        } => Box::pin(handle_remove_message(&context, message_id, regenerate)).await,
        ChatCommand::PatchMessages {
            patch,
        } => Box::pin(handle_patch_messages(&context, patch)).await,
        ChatCommand::StartCompressionContinuation {} => {
            // If an explicit turn got ahead of this command, never answer it again.
            if !fresh_compression_child(&*context.session_arc.lock().await) {
                return QueueCommandOutcome::Continue;
            }
            let enrichment = prepare_session_preamble_and_knowledge(
                context.app.clone(),
                context.session_arc.clone(),
            )
            .await;
            if aborted_before_start_generation(&context.session_arc).await {
                return QueueCommandOutcome::Continue;
            }
            start_generation_with_enrichment(context.app, context.session_arc, enrichment).await;
            QueueCommandOutcome::Finished
        }
        ChatCommand::Regenerate {} => Box::pin(handle_regenerate(&context, goal_wake)).await,
        ChatCommand::RestoreMessages {
            messages,
        } => Box::pin(handle_restore_messages(&context, messages)).await,
        ChatCommand::BranchFromChat {
            source_chat_id,
            up_to_message_id,
            member_owner,
        } => {
            Box::pin(handle_branch_from_chat(
                &context,
                source_chat_id,
                up_to_message_id,
                member_owner.as_ref(),
            ))
            .await
        }
        ChatCommand::BrowserContextDecision {
            pending_message_id,
            include_actions,
            include_console,
            include_network,
            include_mutations,
            include_screenshot,
            last_n_actions,
            last_n_console,
            last_n_network,
        } => {
            Box::pin(handle_browser_context_decision(
                &context,
                pending_message_id,
                include_actions,
                include_console,
                include_network,
                include_mutations,
                include_screenshot,
                last_n_actions,
                last_n_console,
                last_n_network,
            ))
            .await
        }
        ChatCommand::DeliverMessages {
            delivery,
        } => Box::pin(handle_deliver_messages(&context, delivery)).await,
        ChatCommand::UpdatePendingDelivery {
            delivery_id,
            push,
            cancel,
        } => {
            Box::pin(handle_update_pending_delivery(
                &context,
                delivery_id,
                push,
                cancel,
            ))
            .await
        }
    }
}

async fn handle_set_goal(
    context: &QueueCommandContext,
    content: String,
    budget: Option<GoalBudget>,
    criteria: Option<Vec<GoalCriterion>>,
    plan: Option<refact_chat_api::GoalPlanInstall>,
) -> QueueCommandOutcome {
    let app = context.app.clone();
    let session_arc = context.session_arc.clone();
    let request_id = &context.request_id;
    let supervision_guard = context.supervision_guard.as_ref();
    let policy = crate::chat::verify_cmd::VerifyCommandPolicy::load(app.gcx.clone()).await;
    if let Err(error) = crate::chat::evidence::validate_goal_verify_commands(
        criteria.as_deref().unwrap_or_default(),
        &policy,
    ) {
        reject_guard(&mut *session_arc.lock().await, request_id, error);
        return QueueCommandOutcome::Continue;
    }
    let result = {
        let mut session = session_arc.lock().await;
        let chat_id = session.chat_id.clone();
        match crate::supervision::authority::with_command_guard(supervision_guard, &chat_id, || {
            let budget = budget.map(|budget| {
                if supervision_guard.is_some() {
                    GoalBudget {
                        supervised: true,
                        ..budget
                    }
                } else {
                    budget.without_hard_limits()
                }
            });
            Ok(handle_set_goal_command(
                &mut session,
                content,
                budget,
                criteria,
                plan,
            ))
        }) {
            Ok(result) => result,
            Err(error) => {
                reject_guard(&mut session, &request_id, error);
                return QueueCommandOutcome::Continue;
            }
        }
    };
    match result {
        Ok(_) => {
            if let Err(error) =
                crate::tasks::goal::commit_session_task_goal(app.gcx.clone(), &session_arc).await
            {
                emit_goal_command_error(&mut *session_arc.lock().await, &context.request_id, error);
                return QueueCommandOutcome::Finished;
            }
            maybe_save_trajectory_background(app.clone(), session_arc.clone())
        }
        Err(error) => {
            warn!("SetGoal command rejected: {}", error);
            let mut session = session_arc.lock().await;
            emit_goal_command_error(&mut session, &context.request_id, error);
        }
    }
    QueueCommandOutcome::Finished
}

async fn handle_set_goal_budget(
    context: &QueueCommandContext,
    budget: GoalBudget,
) -> QueueCommandOutcome {
    let app = context.app.clone();
    let session_arc = context.session_arc.clone();
    let result = {
        let mut session = session_arc.lock().await;
        handle_set_goal_budget_command(&mut session, budget)
    };
    match result {
        Ok(_) => {
            if let Err(error) =
                crate::tasks::goal::commit_session_task_goal(app.gcx.clone(), &session_arc).await
            {
                emit_goal_command_error(&mut *session_arc.lock().await, &context.request_id, error);
                return QueueCommandOutcome::Finished;
            }
            maybe_save_trajectory_background(app.clone(), session_arc.clone())
        }
        Err(error) => {
            warn!("SetGoalBudget command rejected: {}", error);
            let mut session = session_arc.lock().await;
            emit_goal_command_error(&mut session, &context.request_id, error);
        }
    }
    QueueCommandOutcome::Finished
}

async fn handle_update_goal(
    context: &QueueCommandContext,
    note: Option<String>,
    plan: Option<refact_chat_api::GoalPlanMutation>,
    progress: Option<refact_chat_api::goal_progress::WorkProgressUpdate>,
) -> QueueCommandOutcome {
    let app = context.app.clone();
    let session_arc = context.session_arc.clone();
    let policy = crate::chat::verify_cmd::VerifyCommandPolicy::load(app.gcx.clone()).await;
    let result = {
        let mut session = session_arc.lock().await;
        handle_update_goal_command(&mut session, note, plan, progress).map(|result| {
            for advisory in crate::chat::evidence::unverifiable_goal_criteria(&session, &policy) {
                tracing::info!(chat_id = %session.chat_id, %advisory, "UpdateGoal appended with advisory");
            }
            result
        })
    };
    match result {
        Ok(_) => {
            if let Err(error) =
                crate::tasks::goal::commit_session_task_goal(app.gcx.clone(), &session_arc).await
            {
                emit_goal_command_error(&mut *session_arc.lock().await, &context.request_id, error);
                return QueueCommandOutcome::Finished;
            }
            maybe_save_trajectory_background(app.clone(), session_arc.clone())
        }
        Err(error) => {
            warn!("UpdateGoal command rejected: {}", error);
            let mut session = session_arc.lock().await;
            emit_goal_command_error(&mut session, &context.request_id, error);
        }
    }
    QueueCommandOutcome::Finished
}

/// Goal controls in a receiver of adopted work: resume claims a new durable attempt;
/// pause and stop of a live attempt use the ordinary path, which writes through.
async fn handle_adopted_goal_control(
    context: &QueueCommandContext,
    action: &str,
) -> Option<QueueCommandOutcome> {
    let session_arc = &context.session_arc;
    let running = {
        let session = session_arc.lock().await;
        session.project_goal_custody.as_ref()?;
        session.project_goal_run.is_some()
    };
    let result = match (action.trim().to_ascii_lowercase().as_str(), running) {
        ("resume", false) => {
            match crate::coordination::scope::operator_caller(&context.app).await {
                Ok(caller) => {
                    Box::pin(crate::chat::goal_retention::resume_saved_receiver_goal(
                        &context.app,
                        session_arc,
                        &caller.source_root,
                        None,
                    ))
                    .await
                }
                Err(_) => Err("No authorized project is available".to_string()),
            }
        }
        ("resume", true) => Err("The adopted goal is already running in this chat".to_string()),
        (_, false) => Err(crate::chat::goal_retention::ADOPTED_GOAL_NOT_RUNNING.to_string()),
        (_, true) => return None,
    };
    match result {
        Ok(_) => maybe_save_trajectory_background(context.app.clone(), session_arc.clone()),
        Err(error) => {
            warn!("Adopted goal control rejected: {}", error);
            emit_goal_command_error(&mut *session_arc.lock().await, &context.request_id, error);
        }
    }
    Some(QueueCommandOutcome::Finished)
}

async fn handle_goal_control(context: &QueueCommandContext, action: String) -> QueueCommandOutcome {
    let app = context.app.clone();
    let session_arc = context.session_arc.clone();
    let request_id = &context.request_id;
    let supervision_guard = context.supervision_guard.as_ref();
    let result = {
        let mut session = session_arc.lock().await;
        let chat_id = session.chat_id.clone();
        match crate::supervision::authority::with_command_guard(supervision_guard, &chat_id, || {
            Ok(handle_goal_control_command(&mut session, action))
        }) {
            Ok(result) => result,
            Err(error) => {
                reject_guard(&mut session, &request_id, error);
                return QueueCommandOutcome::Continue;
            }
        }
    };
    match result {
        Ok(control) => {
            if let Err(error) =
                crate::tasks::goal::commit_session_task_goal(app.gcx.clone(), &session_arc).await
            {
                emit_goal_command_error(&mut *session_arc.lock().await, &context.request_id, error);
                return QueueCommandOutcome::Finished;
            }
            if control["action"] == "resume"
                && supervision_guard.is_none()
                && !request_id
                    .starts_with(refact_chat_history::history_gates::ENGINE_REQUEST_PREFIX)
            {
                if let Err(error) = Box::pin(crate::chat::task_worker_recovery::on_planner_resume(
                    &app,
                    &session_arc,
                ))
                .await
                {
                    warn!(%error, "Worker recovery after planner resume unavailable");
                    session_arc.lock().await.add_message(internal_roles::event(
                        EventSubkind::SystemNotice, "chat.task_worker_recovery", serde_json::json!({}),
                        "Could not check interrupted workers after resume. Inspect the current board with check_agents.",
                    ));
                }
            }
            maybe_save_trajectory_background(app.clone(), session_arc.clone())
        }
        Err(error) => {
            warn!("GoalControl command rejected: {}", error);
            let mut session = session_arc.lock().await;
            emit_goal_command_error(&mut session, &context.request_id, error);
        }
    }
    QueueCommandOutcome::Finished
}

async fn handle_retry_from_index(
    context: &QueueCommandContext,
    retry: ChatCommand,
) -> QueueCommandOutcome {
    let app = context.app.clone();
    let session_arc = context.session_arc.clone();
    let anchors = match lock_history_for_edit(context).await {
        Ok(anchors) => anchors,
        Err(error) => {
            reject_guard(&mut *session_arc.lock().await, &context.request_id, error);
            return QueueCommandOutcome::Continue;
        }
    };
    let mut session = session_arc.lock().await;
    let guarded = is_guarded_retry(&retry);
    if guarded {
        if guarded_retry_blocked_at_dispatch(&session) {
            reject_guard(&mut session, &context.request_id, RETRY_BUSY.into());
            return QueueCommandOutcome::Continue;
        }
        if let Err(error) = validate_retry_guard(&session, &retry) {
            reject_guard(&mut session, &context.request_id, error);
            return QueueCommandOutcome::Continue;
        }
    }
    if let Some(edit) = HistoryEdit::of(&retry) {
        if let Err(locked) = anchors.check(&session.messages, &session.thread, &edit) {
            reject_locked_message(&mut session, &context.request_id, &locked);
            return QueueCommandOutcome::Continue;
        }
    }
    let mut pin = if guarded {
        latch_command_turn_origin(&mut session, &context.request_id, &retry);
        session.set_runtime_state(SessionState::Idle, None);
        session.drop_turn_settings();
        Some(Arc::new(PinnedOrdinary::capture(&session.thread)))
    } else {
        None
    };
    let ChatCommand::RetryFromIndex {
        index,
        content,
        attachments,
        ..
    } = retry
    else {
        unreachable!("handle_retry_from_index only accepts RetryFromIndex")
    };
    if session.runtime.recovery.is_some() {
        session.archive_recovery();
        session.update_recovery(None);
    }
    session.recovery_budget = None;
    let edit_root = guarded.then(|| {
        let original = &session.messages[index];
        original
            .extra
            .get("history_edit_root_id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(&original.message_id)
            .to_owned()
    });
    session.truncate_messages(index);
    let parsed_content = parse_content_with_attachments(&content, &attachments);
    let mut user_message =
        user_message_with_client_message_id(parsed_content, None, context.author.as_ref());
    if context
        .request_id
        .starts_with(refact_chat_history::history_gates::ENGINE_REQUEST_PREFIX)
    {
        let delivery = PendingDelivery::new(
            vec![user_message.clone()],
            PushMode::WhenIdle,
            "engine.chats.retry_from",
            false,
        );
        user_message = delivery.stamp_messages().pop().unwrap_or(user_message);
    }
    if let Some(pin) = &mut pin {
        Arc::make_mut(pin).upload_consent = crate::chat::attachments::UploadConsent::for_send(
            &user_message.message_id,
            &attachments,
        );
    }
    if let Some(edit_root) = edit_root {
        user_message.extra.insert(
            "history_edit_root_id".into(),
            serde_json::Value::String(edit_root),
        );
        user_message.extra.insert(
            "history_edit_request_id".into(),
            serde_json::Value::String(context.request_id.clone()),
        );
    }
    session.add_message(user_message);
    note_user_turn_resets_goal_pursuit(&mut session);
    if let Some(pin) = &pin {
        session.settings.get_mut().unwrap().turn_settings = Some(pin.clone());
        session.emit(ChatEvent::Ack {
            client_request_id: context.request_id.clone(),
            accepted: true,
            result: Some(serde_json::json!({"applied": true})),
        });
    }
    drop(session);
    drop(anchors);

    maybe_save_trajectory_background(app.clone(), session_arc.clone());
    context.release_board_operation().await;
    let enrichment = prepare_session_preamble_and_knowledge(app.clone(), session_arc.clone()).await;
    let aborted = aborted_before_start_generation(&session_arc).await;
    if !aborted {
        start_generation_with_enrichment(app.clone(), session_arc.clone(), enrichment).await;
    }
    if let Some(pin) = pin {
        let mut session = session_arc.lock().await;
        let settings = session.settings.get_mut().unwrap();
        if settings
            .turn_settings
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &pin))
        {
            settings.turn_settings = None;
        }
    }
    if aborted {
        QueueCommandOutcome::Continue
    } else {
        QueueCommandOutcome::Finished
    }
}

#[tokio::test]
async fn legacy_queued_code_mode_toggles_are_no_ops_and_ignore_invalid_values() {
    let root = tempfile::tempdir().unwrap();
    let app = crate::chat::handlers::test_app_with_workspace(root.path()).await;
    let mut session = ChatSession::new("queued-code-mode".into());
    session.thread.code_mode_enabled = Some(true);
    session.thread.codex_developer_instructions = false;
    session.thread.frozen_request_prefix =
        Some(crate::chat::trajectories::new_frozen_request_prefix(
            Some("old".into()),
            serde_json::json!([]),
        ));
    let prefix = session.thread.frozen_request_prefix.clone();
    let mut events = session.subscribe();
    let session_arc = Arc::new(AMutex::new(session));
    let context = QueueCommandContext {
        app,
        session_arc: session_arc.clone(),
        request_id: "queued-code-mode-toggle".into(),
        author: None,
        native_guard: None,
        supervision_guard: None,
        board_operation: AMutex::new(None),
    };
    for (preference, expected) in [
        (serde_json::json!(true), Some(serde_json::json!(true))),
        (serde_json::json!(false), Some(serde_json::json!(true))),
        (serde_json::json!(null), Some(serde_json::json!(true))),
        (serde_json::json!("false"), None),
    ] {
        assert!(matches!(
            handle_set_params(
                &context,
                serde_json::json!({"code_mode_enabled":preference})
            )
            .await,
            QueueCommandOutcome::Finished
        ));
        let session = session_arc.lock().await;
        assert_eq!(session.thread.code_mode_enabled, Some(true));
        assert_eq!(session.thread.frozen_request_prefix, prefix);
        assert!(!session.thread.codex_developer_instructions);
        let mut saw_thread_update = false;
        while let Ok(event) = events.try_recv() {
            let event: serde_json::Value = serde_json::from_str(&event).unwrap();
            if event["type"] == "thread_updated" {
                saw_thread_update = true;
                assert_eq!(event.get("code_mode_enabled"), expected.as_ref());
            }
        }
        assert!(saw_thread_update);
    }
}

async fn handle_set_params(
    context: &QueueCommandContext,
    patch: serde_json::Value,
) -> QueueCommandOutcome {
    let app = context.app.clone();
    let session_arc = context.session_arc.clone();
    if !patch.is_object() {
        warn!("SetParams patch must be an object, ignoring");
        return QueueCommandOutcome::Continue;
    }
    if let Err(error) = crate::chat::recovery::validate_policy_patch(&patch) {
        reject_guard(&mut *session_arc.lock().await, &context.request_id, error);
        return QueueCommandOutcome::Continue;
    }
    let mode_switch_reason = patch
        .get("reason")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let scope_patch = crate::chat::worktree_lifecycle::is_scope_patch(&patch);
    let _scope_transition = if scope_patch {
        Some(crate::chat::worktree_lifecycle::transition_lock(&session_arc).await)
    } else {
        None
    };
    let (chat_id, thread_before) = {
        let session = session_arc.lock().await;
        (session.chat_id.clone(), session.thread.clone())
    };
    if let Err(error) =
        check_worktree_setparams_authority(&app, &chat_id, &thread_before, &patch).await
    {
        let mut session = session_arc.lock().await;
        reject_guard(&mut session, &context.request_id, error);
        return QueueCommandOutcome::Continue;
    }
    {
        let mut session = session_arc.lock().await;
        if crate::chat::worktree_lifecycle::changes_attachment(&session.thread, &patch) {
            if let Err(error) = crate::chat::worktree_lifecycle::check_idle_attachment(&session) {
                reject_guard(&mut session, &context.request_id, error);
                return QueueCommandOutcome::Continue;
            }
        }
    }
    let worktree_update = match resolve_worktree_setparams_update(
        app.clone(),
        &chat_id,
        &thread_before,
        &patch,
    )
    .await
    {
        Ok(update) => update,
        Err(e) => {
            warn!("SetParams worktree update rejected: {}", e);
            let mut session = session_arc.lock().await;
            session.emit(ChatEvent::Ack {
                client_request_id: context.request_id.clone(),
                accepted: false,
                result: Some(serde_json::json!({"error": e})),
            });
            return QueueCommandOutcome::Continue;
        }
    };
    let mut session = session_arc.lock().await;
    if scope_patch {
        if let Err(error) =
            crate::chat::worktree_lifecycle::check_unchanged_attachment(&session, &thread_before)
        {
            reject_guard(&mut session, &context.request_id, error);
            return QueueCommandOutcome::Continue;
        }
    }
    if crate::chat::worktree_lifecycle::changes_attachment(&session.thread, &patch) {
        if let Err(error) = crate::chat::worktree_lifecycle::check_idle_attachment(&session) {
            reject_guard(&mut session, &context.request_id, error);
            return QueueCommandOutcome::Continue;
        }
    }
    let old_model = session.thread.model.clone();
    let old_mode = session.thread.mode.clone();
    let old_worktree = session.thread.worktree.clone();
    let (mut changed, sanitized_patch) = apply_live_setparams_patch(&mut session, &patch);
    let mode_changed = session.thread.mode != old_mode;
    let worktree_message = worktree_update
        .as_ref()
        .filter(|update| update.changed)
        .map(|update| match update.worktree.as_ref() {
            Some(worktree) => worktree_activation_message(worktree),
            None => worktree_disabled_message(update.previous_worktree.as_ref()),
        });
    if let Some(update) = worktree_update.clone() {
        session.thread.worktree = update.worktree;
        changed |= update.changed;
    }
    let refresh_code_mode = mode_changed
        || session.thread.model != old_model
        || session.thread.worktree != old_worktree;

    let title_in_patch = patch.get("title").and_then(|v| v.as_str());
    let is_gen_in_patch = patch.get("is_title_generated").and_then(|v| v.as_bool());
    if let Some(title) = title_in_patch {
        let is_generated = is_gen_in_patch.unwrap_or(false);
        session.set_title(title.to_string(), is_generated);
    } else if let Some(is_gen) = is_gen_in_patch {
        if session.thread.is_title_generated != is_gen {
            let title = session.thread.title.clone();
            session.set_title(title, is_gen);
            changed = true;
        }
    }
    let mut patch_for_chat_sse = sanitized_patch;
    if let Some(obj) = patch_for_chat_sse.as_object_mut() {
        obj.remove("title");
        obj.remove("is_title_generated");
        if let Some(update) = worktree_update {
            obj.insert("worktree".to_string(), update.sse_value);
        }
    }
    session.emit(ChatEvent::ThreadUpdated {
        params: patch_for_chat_sse,
    });
    if changed {
        session.increment_version();
        session.touch();
    }
    if mode_changed {
        add_mode_switch_event_and_plan_if_changed(
            app.clone(),
            &mut session,
            &old_mode,
            mode_switch_reason.as_deref(),
            "chat.session",
        )
        .await;
    }
    if session.thread.model != old_model {
        crate::chat::trajectory_ops::sanitize_messages_for_model_switch(&mut session.messages);
    }
    if mode_changed || session.thread.model != old_model {
        session.release_turn_only_state();
    }
    if mode_changed {
        session.invalidate_request_prefix();
    }
    if let Some(message) = worktree_message {
        session.add_message(message);
    }
    drop(session);
    if refresh_code_mode {
        crate::chat::generation::refresh_code_mode_status(&app, &session_arc).await;
    }
    if changed {
        maybe_save_trajectory_background(app.clone(), session_arc.clone());
    }
    QueueCommandOutcome::Finished
}

fn pending_attention_questions(
    app: &AppState,
    session: &ChatSession,
) -> Vec<(String, Vec<String>)> {
    let budget = app.attention();
    session
        .pending_questions
        .iter()
        .filter(|set| set.status == PendingQuestionStatus::Pending)
        .map(|set| {
            let waiter = format!("{}:{}", session.chat_id, set.tool_call_id);
            let question_ids = budget.questions_for_waiter(&waiter);
            (waiter, question_ids)
        })
        .collect()
}

fn leave_attention_questions(app: &AppState, questions: Vec<(String, Vec<String>)>) {
    let budget = app.attention();
    let now = Utc::now();
    for (waiter, question_ids) in questions {
        for question_id in question_ids {
            if let Err(error) = budget.leave(&question_id, &waiter, now) {
                tracing::debug!(%error, %question_id, %waiter, "attention waiter already left");
            }
        }
    }
}

/// The questions and the message held for a browser decision that a stop withdrew.
pub(crate) struct OpenDecisions {
    attention_questions: Vec<(String, Vec<String>)>,
    changed: bool,
}

impl OpenDecisions {
    pub(crate) fn withdraw(app: &AppState, session: &mut ChatSession) -> Self {
        let attention_questions = pending_attention_questions(app, session);
        let questions = session.cancel_pending_questions();
        if questions {
            // Nothing else tells the clients what is still open.
            let snapshot = session.snapshot();
            session.emit(snapshot);
        }
        let browser = withdraw_browser_message(session);
        Self {
            attention_questions,
            changed: questions || browser,
        }
    }

    /// Call it without the chat's lock. True when the chat has to be saved.
    pub(crate) fn finish(self, app: &AppState) -> bool {
        leave_attention_questions(app, self.attention_questions);
        self.changed
    }
}

pub(crate) fn withdraw_browser_message(session: &mut ChatSession) -> bool {
    let Some(pending) =
        browser_decisions::cancel_pending_browser_message(&mut session.pending_browser_message)
    else {
        return false;
    };
    if let Some(pin) = session
        .settings
        .get_mut()
        .unwrap()
        .take_browser(&pending.pending_message_id)
    {
        session.publish_send_event(refact_chat_api::SendEvent::SubmissionCancelled {
            request_id: pin.request_id.clone(),
            reason: "send_interrupted".into(),
        });
    }
    session.mark_persisted_runtime_changed();
    true
}

async fn handle_abort(context: &QueueCommandContext) -> QueueCommandOutcome {
    let app = context.app.clone();
    let session_arc = context.session_arc.clone();
    let mut session = session_arc.lock().await;
    session.suppress_delivery_wakes();
    // The registry stops under the chat's lock: a feed wake waiting on it is refused.
    let stopped = crate::feeds::delivery::stop_task(&app, &mut session);
    session.abort_stream();
    session.forget_early_stop();
    if session.planner_paused() || session.planner_pause_pending_tools {
        session.planner_pause_pending_tools = false;
        session.clear_pending_tool_calls_for_interruption();
    }
    let decisions = OpenDecisions::withdraw(&app, &mut session);
    let goal_stopped = session.stop_goal_on_manual_abort();
    drop(session);
    crate::feeds::delivery::finish_stop_task(&app, stopped).await;
    if decisions.finish(&app) || goal_stopped || session_arc.lock().await.trajectory_dirty {
        maybe_save_trajectory_background(app.clone(), session_arc.clone());
    }
    QueueCommandOutcome::Finished
}

async fn handle_answer_questions(
    context: &QueueCommandContext,
    tool_call_id: String,
    answers: Vec<QuestionAnswer>,
    asked_at_ms: Option<u64>,
    response: Option<refact_chat_api::QuestionResponse>,
) -> QueueCommandOutcome {
    let app = context.app.clone();
    let session_arc = context.session_arc.clone();
    let request_id = &context.request_id;
    let supervision_guard = context.supervision_guard.as_ref();
    let content = match &response {
        Some(response) => serde_json::json!({
            "type": "ask_questions_answer", "tool_call_id": tool_call_id,
            "response_protocol_version": 2, "answers": response.answers,
            "overall_comments": response.overall_comments,
            "skipped_meaning": "Skipped questions are not answered or approved. Decide how to proceed; do not silently apply a default or repeat the same question."
        }).to_string(),
        None => answer_questions_content(&tool_call_id, &answers),
    };
    let resolution_id = request_id.clone();
    let timeout_default_notice = request_id
        .strip_prefix("attention-timeout:")
        .and_then(|question_id| app.questions().get(question_id))
        .and_then(|question| question.default_answer);
    let mut attention_questions = Vec::new();
    let staged_at = {
        let mut session = session_arc.lock().await;
        if request_id.starts_with(delivery::VOICE_ANSWER_PREFIX)
            && !delivery::voice_question(&session).is_some_and(|set| {
                set.tool_call_id == tool_call_id && Some(set.asked_at_ms) == asked_at_ms
            })
        {
            let error =
                "Answer this question in Refact: the chat no longer waits only on it".to_string();
            crate::chat::decision_receipts::transition(
                &mut session,
                &resolution_id,
                "rejected",
                Some(error.clone()),
            );
            reject_question_answers(&mut session, &resolution_id, error);
            return QueueCommandOutcome::Continue;
        }
        let chat_id = session.chat_id.clone();
        match crate::supervision::authority::with_command_guard(supervision_guard, &chat_id, || {
            match response {
                Some(response) => session.submit_question_response(
                    &tool_call_id,
                    asked_at_ms.ok_or("question instance timestamp required")?,
                    response,
                    resolution_id.clone(),
                ),
                None => session.answer_pending_questions_at(
                    &tool_call_id,
                    answers,
                    resolution_id.clone(),
                    asked_at_ms,
                ),
            }
        }) {
            Ok(true) => {
                if !request_id.starts_with("attention-timeout:") {
                    let waiter = format!("{chat_id}:{tool_call_id}");
                    let question_ids = app.attention().questions_for_waiter(&waiter);
                    attention_questions.push((waiter, question_ids));
                }
                if let (Some(question_id), Some(default_answer)) = (
                    request_id.strip_prefix("attention-timeout:"),
                    timeout_default_notice,
                ) {
                    session.add_message(crate::chat::internal_roles::event(
                        crate::chat::internal_roles::EventSubkind::SystemNotice,
                        "chat.attention_timeout",
                        serde_json::json!({ "question_id": question_id }),
                        format!("No answer before the deadline; applied the documented default: {default_answer}"),
                    ));
                }
                let message = user_message_with_client_message_id(
                    ChatContent::SimpleText(content),
                    Some(request_id.clone()),
                    context.author.as_ref(),
                );
                let staged_at = std::time::Instant::now();
                if crate::agents::approval::is_user_approval(&tool_call_id) {
                    session.append_admitted_input(message);
                } else {
                    session.append_answer(&resolution_id, message);
                }
                crate::chat::decision_receipts::transition(
                    &mut session,
                    &resolution_id,
                    "applied",
                    None,
                );
                staged_at
            }
            Ok(false) => return QueueCommandOutcome::Continue,
            Err(error) => {
                crate::chat::decision_receipts::transition(
                    &mut session,
                    &resolution_id,
                    "rejected",
                    Some(error.clone()),
                );
                reject_question_answers(&mut session, &resolution_id, error);
                return QueueCommandOutcome::Continue;
            }
        }
    };
    leave_attention_questions(&app, attention_questions);
    match crate::agents::approval::answer_from_user(
        &app,
        &session_arc,
        &tool_call_id,
        &resolution_id,
    )
    .await
    {
        Ok(true) => return QueueCommandOutcome::Continue,
        Ok(false) => {}
        Err(error) => {
            let mut session = session_arc.lock().await;
            crate::chat::decision_receipts::transition(
                &mut session,
                &resolution_id,
                "rejected",
                Some(error.clone()),
            );
            reject_question_answers(&mut session, &resolution_id, error);
            return QueueCommandOutcome::Continue;
        }
    }
    {
        let mut session = session_arc.lock().await;
        let chat_id = session.chat_id.clone();
        if let Err(error) =
            crate::supervision::authority::with_command_guard(supervision_guard, &chat_id, || {
                note_user_turn_resets_goal_pursuit(&mut session);
                session.live_diagnostics.accept(staged_at);
                latch_answer_turn(&mut session, &resolution_id);
                session.set_runtime_state(SessionState::Generating, None);
                Ok(())
            })
        {
            reject_guard(&mut session, &resolution_id, error);
            return QueueCommandOutcome::Continue;
        }
    }
    context.release_board_operation().await;
    let enrichment = prepare_session_preamble_and_knowledge(app.clone(), session_arc.clone()).await;
    {
        let session = session_arc.lock().await;
        if !session.user_interrupt_flag.load(Ordering::SeqCst) {
            session.abort_flag.store(false, Ordering::SeqCst);
        }
    }
    if aborted_before_start_generation(&session_arc).await {
        return QueueCommandOutcome::Continue;
    }
    start_generation_with_enrichment(app, session_arc, enrichment).await;
    QueueCommandOutcome::Finished
}

async fn handle_clean_background_processes(
    context: &QueueCommandContext,
    include_services: bool,
) -> QueueCommandOutcome {
    let app = context.app.clone();
    let session_arc = context.session_arc.clone();
    let chat_id = {
        let session = session_arc.lock().await;
        session.chat_id.clone()
    };
    match session::clean_background_processes_for_chat(app.clone(), &chat_id, include_services)
        .await
    {
        Ok(killed) => {
            let mut session = session_arc.lock().await;
            session.add_background_process_cleanup_notice(killed.len());
            drop(session);
            maybe_save_trajectory_background(app.clone(), session_arc.clone());
        }
        Err(error) => {
            warn!("CleanBackgroundProcesses failed: {}", error);
            let mut session = session_arc.lock().await;
            session.append_error_message_deduped(&error);
            let compression_phase = session.compression_phase;
            let compression_reason = session.compression_reason;
            let event = session.runtime_update_event(
                SessionState::Error,
                Some(error),
                false,
                compression_phase,
                compression_reason,
            );
            session.emit(event);
            session.set_runtime_state(SessionState::Idle, None);
        }
    }
    QueueCommandOutcome::Finished
}

async fn handle_tool_decision(
    context: &QueueCommandContext,
    tool_call_id: String,
    accepted: bool,
    admitted_pause: Option<u64>,
) -> QueueCommandOutcome {
    let request_id = &context.request_id;
    let app = context.app.clone();
    let session_arc = context.session_arc.clone();
    let native_guard = context.native_guard.as_ref();
    let decisions = vec![ToolDecisionItem {
        tool_call_id: tool_call_id.clone(),
        accepted,
    }];
    super::handle_queued_tool_decisions(
        app.clone(),
        session_arc.clone(),
        &decisions,
        native_guard,
        &request_id,
        admitted_pause,
    )
    .await;
    QueueCommandOutcome::Finished
}

async fn handle_tool_decisions(
    context: &QueueCommandContext,
    decisions: Vec<ToolDecisionItem>,
    admitted_pause: Option<u64>,
) -> QueueCommandOutcome {
    let app = context.app.clone();
    let session_arc = context.session_arc.clone();
    let request_id = &context.request_id;
    let native_guard = context.native_guard.as_ref();
    super::handle_queued_tool_decisions(
        app.clone(),
        session_arc.clone(),
        &decisions,
        native_guard,
        &request_id,
        admitted_pause,
    )
    .await;
    QueueCommandOutcome::Finished
}

async fn handle_ide_tool_result(
    context: &QueueCommandContext,
    tool_call_id: String,
    content: String,
    tool_failed: bool,
) -> QueueCommandOutcome {
    let app = context.app.clone();
    let session_arc = context.session_arc.clone();
    let mut session = session_arc.lock().await;
    let completed = session.record_ide_tool_result(tool_call_id, content, tool_failed);
    if completed {
        session.release_turn_only_state();
        session.set_runtime_state(SessionState::Idle, None);
    }
    drop(session);
    if !completed {
        return QueueCommandOutcome::Continue;
    }
    context.release_board_operation().await;
    if aborted_before_start_generation(&session_arc).await {
        return QueueCommandOutcome::Continue;
    }
    start_generation(app.clone(), session_arc.clone()).await;
    QueueCommandOutcome::Finished
}

async fn handle_update_message(
    context: &QueueCommandContext,
    message_id: String,
    content: serde_json::Value,
    attachments: Vec<serde_json::Value>,
    regenerate: bool,
) -> QueueCommandOutcome {
    let app = context.app.clone();
    let session_arc = context.session_arc.clone();
    let anchors = match lock_history_for_edit(context).await {
        Ok(anchors) => anchors,
        Err(error) => {
            reject_guard(&mut *session_arc.lock().await, &context.request_id, error);
            return QueueCommandOutcome::Continue;
        }
    };
    let mut session = session_arc.lock().await;
    let edit = HistoryEdit::Update {
        message_id: &message_id,
        regenerate,
    };
    if let Err(locked) = anchors.check(&session.messages, &session.thread, &edit) {
        reject_locked_message(&mut session, &context.request_id, &locked);
        return QueueCommandOutcome::Continue;
    }
    let parsed_content = parse_content_with_attachments(&content, &attachments);
    let Some(idx) = session.update_message_with(&message_id, regenerate, |latest| {
        let mut updated_msg = latest.clone();
        updated_msg.content = parsed_content;
        if context
            .request_id
            .starts_with(refact_chat_history::history_gates::ENGINE_REQUEST_PREFIX)
        {
            let delivery = PendingDelivery::with_id(
                refact_core::chat_types::delivery_id_of_message(&updated_msg)
                    .map(str::to_string)
                    .unwrap_or_else(|| Uuid::new_v4().to_string()),
                vec![updated_msg.clone()],
                PushMode::WhenIdle,
                "engine.chats.edit_message",
                false,
            );
            updated_msg = delivery.stamp_messages().pop().unwrap_or(updated_msg);
        }
        updated_msg
    }) else {
        reject_guard(
            &mut session,
            &context.request_id,
            "This message cannot be edited in the current history.".into(),
        );
        return QueueCommandOutcome::Continue;
    };
    if session.runtime.state == SessionState::Generating {
        session.abort_stream();
    }
    if regenerate && idx + 1 < session.messages.len() {
        session.truncate_messages(idx + 1);
        session.set_runtime_state(SessionState::Idle, None);
        session.reactivate_goal_stopped_by_manual_abort();
        drop(session);
        drop(anchors);
        maybe_save_trajectory_background(app.clone(), session_arc.clone());
        context.release_board_operation().await;
        let enrichment =
            prepare_session_preamble_and_knowledge(app.clone(), session_arc.clone()).await;
        if aborted_before_start_generation(&session_arc).await {
            return QueueCommandOutcome::Continue;
        }
        start_generation_with_enrichment(app.clone(), session_arc.clone(), enrichment).await;
    }
    QueueCommandOutcome::Finished
}

async fn handle_remove_message(
    context: &QueueCommandContext,
    message_id: String,
    regenerate: bool,
) -> QueueCommandOutcome {
    let app = context.app.clone();
    let session_arc = context.session_arc.clone();
    let anchors = match lock_history_for_edit(context).await {
        Ok(anchors) => anchors,
        Err(error) => {
            reject_guard(&mut *session_arc.lock().await, &context.request_id, error);
            return QueueCommandOutcome::Continue;
        }
    };
    let mut session = session_arc.lock().await;
    let edit = HistoryEdit::Remove {
        message_id: &message_id,
        regenerate,
    };
    if let Err(locked) = anchors.check(&session.messages, &session.thread, &edit) {
        reject_locked_message(&mut session, &context.request_id, &locked);
        return QueueCommandOutcome::Continue;
    }
    let Some(idx) = session.remove_message(&message_id) else {
        reject_guard(
            &mut session,
            &context.request_id,
            "This message cannot be removed from the current history.".into(),
        );
        return QueueCommandOutcome::Continue;
    };
    if session.runtime.state == SessionState::Generating {
        session.abort_stream();
    }
    if regenerate && idx < session.messages.len() {
        session.truncate_messages(idx);
        session.set_runtime_state(SessionState::Idle, None);
        session.reactivate_goal_stopped_by_manual_abort();
        drop(session);
        drop(anchors);
        maybe_save_trajectory_background(app.clone(), session_arc.clone());
        context.release_board_operation().await;
        let enrichment =
            prepare_session_preamble_and_knowledge(app.clone(), session_arc.clone()).await;
        if aborted_before_start_generation(&session_arc).await {
            return QueueCommandOutcome::Continue;
        }
        start_generation_with_enrichment(app.clone(), session_arc.clone(), enrichment).await;
    }
    QueueCommandOutcome::Finished
}

/// A patch `chat.patch` queued, applied now that the turn that queued it has ended; a refusal is
/// shown in the chat, since the script that queued it has finished.
async fn handle_patch_messages(
    context: &QueueCommandContext,
    patch: refact_chat_api::QueuedPatch,
) -> QueueCommandOutcome {
    let anchors = match lock_history_for_edit(context).await {
        Ok(anchors) => anchors,
        Err(error) => {
            let mut session = context.session_arc.lock().await;
            session.append_error_message_deduped(&format!("chat.patch was not applied: {error}"));
            reject_guard(&mut session, &context.request_id, error);
            return QueueCommandOutcome::Continue;
        }
    };
    {
        let mut session = context.session_arc.lock().await;
        let edit = HistoryEdit::Patch {
            ops: &patch.ops,
        };
        if let Err(locked) = anchors.check(&session.messages, &session.thread, &edit) {
            session.append_error_message_deduped(&format!(
                "chat.patch was not applied: {}",
                locked.error()
            ));
            reject_locked_message(&mut session, &context.request_id, &locked);
            return QueueCommandOutcome::Continue;
        }
        let applied = match crate::wiring::python::hooks() {
            Some(runtime) => runtime.apply_queued_patch(&mut session, &patch),
            None => Err(crate::wiring::python::PYTHON_TOOL_NOT_INSTALLED.to_string()),
        };
        if let Err(reason) = applied {
            let error = format!("chat.patch was not applied: {reason}");
            session.append_error_message_deduped(&error);
            reject_guard(&mut session, &context.request_id, error);
            return QueueCommandOutcome::Continue;
        }
    }
    drop(anchors);
    maybe_save_trajectory_background(context.app.clone(), context.session_arc.clone());
    QueueCommandOutcome::Finished
}

/// Takes the chat's history guard and reads its locked messages, before the session lock (see
/// `collaboration::history` for the lock order). Hold the result from the check through the
/// history change and drop it before generation starts.
async fn lock_history_for_edit(context: &QueueCommandContext) -> Result<EditLock, String> {
    let chat_id = context.session_arc.lock().await.chat_id.clone();
    EditLock::acquire(&context.app, &chat_id).await
}

async fn handle_regenerate(
    context: &QueueCommandContext,
    goal_wake: Option<GoalWakePin>,
) -> QueueCommandOutcome {
    let app = context.app.clone();
    let session_arc = context.session_arc.clone();
    {
        let mut session = session_arc.lock().await;
        if goal_wake
            .as_ref()
            .is_some_and(|pin| !pin.can_prepare(&session))
        {
            return QueueCommandOutcome::Continue;
        }
        if context.request_id.starts_with("delivery-wake-")
            && session
                .runtime
                .recovery
                .as_ref()
                .is_some_and(|r| r.holds_goal())
        {
            // Not a stop: queued feed wakes leave their items as passive context instead of
            // being cancelled along with the other deliveries' wakes.
            crate::feeds::delivery::demote_wakes(&app, &mut session);
            session.suppress_delivery_wakes();
            return QueueCommandOutcome::Continue;
        }
        session.reactivate_goal_stopped_by_manual_abort();
    }
    maybe_save_trajectory_background(app.clone(), session_arc.clone());
    {
        let mut session = session_arc.lock().await;
        if session.runtime.recovery.is_some() {
            session.archive_recovery();
            session.update_recovery(None);
        }
        session.recovery_budget = None;
    }
    context.release_board_operation().await;
    let enrichment = super::super::generation::prepare_preamble_for_wake(
        app.clone(),
        session_arc.clone(),
        goal_wake.clone(),
    )
    .await;
    if aborted_before_start_generation(&session_arc).await {
        return QueueCommandOutcome::Continue;
    }
    super::super::generation::start_generation_for_wake(app, session_arc, enrichment, goal_wake)
        .await;
    QueueCommandOutcome::Finished
}

async fn handle_restore_messages(
    context: &QueueCommandContext,
    messages: Vec<serde_json::Value>,
) -> QueueCommandOutcome {
    let app = context.app.clone();
    let session_arc = context.session_arc.clone();
    let mut session = session_arc.lock().await;
    let messages: Vec<_> = messages
        .into_iter()
        .filter_map(|value| serde_json::from_value::<ChatMessage>(value).ok())
        .filter(is_allowed_for_restore)
        .map(|message| sanitize_message_for_restore(&message))
        .collect();
    if let Err(error) = session.check_local_goal_import(&messages) {
        reject_guard(&mut session, &context.request_id, error);
        return QueueCommandOutcome::Continue;
    }
    session.release_turn_only_state();
    for message in messages {
        session.add_message(message);
    }
    drop(session);
    maybe_save_trajectory_background(app.clone(), session_arc.clone());
    QueueCommandOutcome::Finished
}

pub(in crate::chat) fn fresh_branch_target(
    session: &ChatSession,
    owner: &refact_chat_api::ChatOwnerId,
    request: Option<&str>,
) -> bool {
    session.fresh_client_chat
        && session.thread.created_by.as_ref() == Some(owner)
        && session.thread.is_ownership_root()
        && session.thread.link_type.is_none()
        && session.thread.buddy_meta.is_none()
        && session.thread.worktree.is_none()
        && session.thread.app_workspace.is_none()
        && session.goal.is_none()
        && session.messages.is_empty()
        && session.pending_deliveries.is_empty()
        && session.runner_pending_deliveries.is_empty()
        && session.command_queue.is_empty()
        && session
            .recent_request_ids
            .iter()
            .map(String::as_str)
            .eq(request)
}

async fn handle_branch_from_chat(
    context: &QueueCommandContext,
    source_chat_id: String,
    up_to_message_id: String,
    member_owner: Option<&refact_chat_api::ChatOwnerId>,
) -> QueueCommandOutcome {
    let can_branch = |session: &ChatSession| {
        member_owner
            .is_none_or(|owner| fresh_branch_target(session, owner, Some(&context.request_id)))
    };
    let app = context.app.clone();
    let session_arc = context.session_arc.clone();
    if let Err(e) = trajectories::validate_trajectory_id(&source_chat_id) {
        warn!("BranchFromChat: invalid source_chat_id: {}", e);
        reject_guard(
            &mut *session_arc.lock().await,
            &context.request_id,
            "The chat to branch from has an invalid id".into(),
        );
        return QueueCommandOutcome::Continue;
    }
    let _transition = match crate::chat::worktree_lifecycle::try_transition_lock(&session_arc) {
        Ok(transition) => transition,
        Err(error) => {
            reject_guard(&mut *session_arc.lock().await, &context.request_id, error);
            return QueueCommandOutcome::Continue;
        }
    };
    let (before, version, requests, aborted, interrupted) = {
        let mut session = session_arc.lock().await;
        if session.project_goal_custody.is_some() || !can_branch(&session) {
            reject_guard(
                &mut session,
                &context.request_id,
                "Choose an unused chat as the branch destination".into(),
            );
            return QueueCommandOutcome::Continue;
        }
        if let Err(error) = crate::chat::worktree_lifecycle::check_idle_attachment(&session) {
            drop(session);
            reject_guard(&mut *session_arc.lock().await, &context.request_id, error);
            return QueueCommandOutcome::Continue;
        }
        (
            session.thread.clone(),
            session.trajectory_version,
            session.recent_request_ids.clone(),
            session
                .abort_flag
                .load(std::sync::atomic::Ordering::Acquire),
            session
                .user_interrupt_flag
                .load(std::sync::atomic::Ordering::Acquire),
        )
    };

    let sessions = app.chat.sessions.clone();

    let source_session_arc = match session::get_or_create_session_with_trajectory(
        app.clone(),
        &sessions,
        &source_chat_id,
    )
    .await
    {
        Ok(source) => source,
        Err(error) => {
            reject_guard(
                &mut *session_arc.lock().await,
                &context.request_id,
                error.to_string(),
            );
            return QueueCommandOutcome::Continue;
        }
    };

    if Arc::ptr_eq(&source_session_arc, &session_arc) {
        reject_guard(
            &mut *session_arc.lock().await,
            &context.request_id,
            "Cannot branch a chat into itself".into(),
        );
        return QueueCommandOutcome::Continue;
    }
    let _source_transition =
        match crate::chat::worktree_lifecycle::try_transition_lock(&source_session_arc) {
            Ok(transition) => transition,
            Err(error) => {
                reject_guard(&mut *session_arc.lock().await, &context.request_id, error);
                return QueueCommandOutcome::Continue;
            }
        };
    let (mut messages_to_copy, root_id, source_worktree, source_before) = {
        let source_session = source_session_arc.lock().await;
        if crate::chat::companion::is_companion(&source_session.thread) {
            drop(source_session);
            reject_guard(
                &mut *session_arc.lock().await,
                &context.request_id,
                "Cannot branch a source-bound companion conversation".into(),
            );
            return QueueCommandOutcome::Continue;
        }
        let mut msgs = Vec::new();
        let mut found = false;
        for m in &source_session.messages {
            if is_allowed_for_branch(m) {
                msgs.push(sanitize_message_for_branch(m));
            }
            if m.message_id == up_to_message_id {
                found = true;
                break;
            }
        }
        if !found {
            warn!(
                "BranchFromChat: up_to_message_id '{}' not found in source chat",
                up_to_message_id
            );
            drop(source_session);
            reject_guard(
                &mut *session_arc.lock().await,
                &context.request_id,
                "The message to branch from is not in the source chat".into(),
            );
            return QueueCommandOutcome::Continue;
        }
        crate::chat::trajectory_ops::demote_goal_ownership_for_branch(&mut msgs);
        let root = source_session
            .thread
            .root_chat_id
            .clone()
            .unwrap_or_else(|| source_chat_id.clone());
        (
            msgs,
            root,
            source_session.thread.worktree.clone(),
            source_session.thread.clone(),
        )
    };

    let mut target_thread = before.clone();
    target_thread.parent_id = Some(source_chat_id.clone());
    target_thread.link_type = Some("branch".to_string());
    target_thread.root_chat_id = Some(root_id);
    let patch = serde_json::json!({
        "parent_id": target_thread.parent_id,
        "link_type": target_thread.link_type,
        "root_chat_id": target_thread.root_chat_id,
        "worktree": source_worktree.as_ref().or(before.worktree.as_ref()),
    });
    if let Err(error) = check_worktree_setparams_authority(&app, &before.id, &before, &patch).await
    {
        reject_guard(&mut *session_arc.lock().await, &context.request_id, error);
        return QueueCommandOutcome::Continue;
    }
    {
        let session = session_arc.lock().await;
        let sessions = app.chat.sessions.try_read();
        if !sessions.as_ref().is_ok_and(|sessions| {
            sessions
                .get(&before.id)
                .is_some_and(|current| Arc::ptr_eq(current, &session_arc))
        }) || crate::chat::worktree_lifecycle::check_unchanged_attachment(&session, &before)
            .is_err()
            || session.trajectory_version != version
        {
            drop(sessions);
            drop(session);
            reject_guard(
                &mut *session_arc.lock().await,
                &context.request_id,
                "Branch target changed before checkout authorization; retry".into(),
            );
            return QueueCommandOutcome::Continue;
        }
    }
    {
        let source = source_session_arc.lock().await;
        let sessions = app.chat.sessions.try_read();
        if !sessions.as_ref().is_ok_and(|sessions| {
            sessions
                .get(&source_chat_id)
                .is_some_and(|current| Arc::ptr_eq(current, &source_session_arc))
        }) || crate::chat::worktree_lifecycle::check_unchanged_attachment(
            &source,
            &source_before,
        )
        .is_err()
        {
            drop(sessions);
            drop(source);
            reject_guard(
                &mut *session_arc.lock().await,
                &context.request_id,
                "Branch source checkout changed; retain current scope and retry".into(),
            );
            return QueueCommandOutcome::Continue;
        }
    }
    if let Some(worktree) = source_worktree.as_ref() {
        if worktree.kind == "task_agent" && before.worktree.as_ref() != Some(worktree) {
            reject_guard(
                &mut *session_arc.lock().await,
                &context.request_id,
                "Task-agent checkouts cannot be attached through branching".into(),
            );
            return QueueCommandOutcome::Continue;
        }
        let validated =
            add_thread_worktree_reference(app.clone(), &target_thread.id, &target_thread, worktree)
                .await;
        // A chat whose worktree is gone can be read, and moved elsewhere. So can its copy.
        let gone = Some(worktree).filter(|worktree| !worktree.root.exists());
        let Some(validated) = validated.or_else(|| gone.cloned()) else {
            reject_guard(
                &mut *session_arc.lock().await,
                &context.request_id,
                "Branch checkout is unavailable; retain the current checkout and retry".into(),
            );
            return QueueCommandOutcome::Continue;
        };
        target_thread.worktree = Some(validated);
    }
    {
        let source = source_session_arc.lock().await;
        let sessions = app.chat.sessions.try_read();
        if !sessions.as_ref().is_ok_and(|sessions| {
            sessions
                .get(&source_chat_id)
                .is_some_and(|current| Arc::ptr_eq(current, &source_session_arc))
        }) || crate::chat::worktree_lifecycle::check_unchanged_attachment(
            &source,
            &source_before,
        )
        .is_err()
        {
            drop(sessions);
            drop(source);
            reject_guard(
                &mut *session_arc.lock().await,
                &context.request_id,
                "Branch source no longer current; checkout retained".into(),
            );
            return QueueCommandOutcome::Continue;
        }
    }
    {
        let _app_workspace_lease =
            crate::chat::app_workspace::AppWorkspaceMutationLease::acquire(session_arc.clone())
                .await;
        let mut session = session_arc.lock().await;
        let sessions = app.chat.sessions.try_read();
        if !sessions.as_ref().is_ok_and(|sessions| {
            sessions
                .get(&before.id)
                .is_some_and(|current| Arc::ptr_eq(current, &session_arc))
        }) {
            reject_guard(
                &mut session,
                &context.request_id,
                "Branch target session changed or registry busy; retry".into(),
            );
            return QueueCommandOutcome::Continue;
        }
        if let Err(error) = crate::chat::worktree_lifecycle::check_idle_attachment(&session)
            .and_then(|_| {
                crate::chat::worktree_lifecycle::check_unchanged_attachment(&session, &before)
            })
            .and_then(|_| {
                if !can_branch(&session)
                    || session.trajectory_version != version
                    || session.recent_request_ids != requests
                    || session
                        .abort_flag
                        .load(std::sync::atomic::Ordering::Acquire)
                        != aborted
                    || session
                        .user_interrupt_flag
                        .load(std::sync::atomic::Ordering::Acquire)
                        != interrupted
                {
                    Err("Branch canceled because the target chat changed".into())
                } else {
                    Ok(())
                }
            })
        {
            reject_guard(&mut session, &context.request_id, error);
            return QueueCommandOutcome::Continue;
        }
        session.thread.parent_id = target_thread.parent_id;
        session.thread.link_type = target_thread.link_type;
        session.thread.root_chat_id = target_thread.root_chat_id;
        session.thread.created_by = None;
        session.thread.worktree = target_thread.worktree;
        session.publish_scope_binding();
        if let Some(forked) = session
            .thread
            .app_workspace
            .is_none()
            .then(|| {
                crate::chat::app_workspace::fork_app_workspace_for_new_chat(
                    source_before.app_workspace.as_ref(),
                )
            })
            .flatten()
        {
            crate::chat::app_workspace::install_forked_app_workspace(&mut session, forked);
        }
        drop(sessions);
        drop(session);
        for message in &mut messages_to_copy {
            if message.role == "system" {
                if let ChatContent::SimpleText(prompt) = &mut message.content {
                    *prompt = crate::chat::prompts::rewrite_artifacts_for_fork(
                        &app,
                        prompt,
                        &source_chat_id,
                        &before.id,
                    )
                    .await;
                }
            }
        }
        let mut session = session_arc.lock().await;
        for msg in messages_to_copy {
            session.add_message(msg);
        }
        session.close_tool_calls_left_in_original();
    }
    maybe_save_trajectory_background(app.clone(), session_arc.clone());
    match crate::python_tool::workspace::PythonWorkspace::fork(&app, &source_chat_id, &before.id)
        .await
    {
        Ok(outcome) => {
            if let Some(summary) = outcome.summary() {
                warn!("Python workspace branch: {summary}");
            }
        }
        Err(error) => warn!("Python workspace branch failed: {error}"),
    }
    QueueCommandOutcome::Finished
}

#[cfg(test)]
mod branch_artifacts_tests {
    use super::*;

    #[tokio::test]
    async fn branch_rewrites_only_copied_system_artifacts_after_destination_identity() {
        for frozen in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
                dir.path().join("cache"),
                dir.path().join("config"),
            )
            .await;
            gcx.documents_state
                .workspace_folders
                .lock()
                .unwrap()
                .push(dir.path().to_path_buf());
            let app = AppState::from_gcx(gcx).await;
            let source_id = "artifacts-source";
            let destination_id = "artifacts-destination";
            let source = Arc::new(AMutex::new(ChatSession::new(source_id.into())));
            let destination = Arc::new(AMutex::new(ChatSession::new(destination_id.into())));
            let prefix = frozen.then(|| refact_chat_api::FrozenRequestPrefix {
                schema_version: 1,
                code_mode: false,
                created_at: "original".into(),
                system_prompt: Some("destination-owned frozen system".into()),
                tools_canonical: Some(serde_json::json!([])),
            });
            destination.lock().await.thread.frozen_request_prefix = prefix.clone();
            destination.lock().await.thread.created_by = Some(
                refact_chat_api::ChatOwnerId::parse("0123456789abcdef0123456789abcdef").unwrap(),
            );
            {
                let mut sessions = app.chat.sessions.write().await;
                sessions.insert(source_id.into(), source.clone());
                sessions.insert(destination_id.into(), destination.clone());
            }
            let source_dir =
                crate::python_tool::workspace::PythonWorkspace::for_chat(&app, source_id)
                    .await
                    .unwrap()
                    .artifacts_dir();
            let original = format!(
                "Original instructions\n## Artifacts for the user\nWrite to {} and refact://artifact/{source_id}/chart.png\n## Other\nKeep refact://artifact/{source_id}/history.png",
                source_dir.display()
            );
            let historical = format!("refact://artifact/{source_id}/historical.png");
            {
                let mut session = source.lock().await;
                session.add_message(ChatMessage::new("system".into(), original.clone()));
                let mut message = ChatMessage::new("assistant".into(), historical.clone());
                message.message_id = "branch-end".into();
                session.add_message(message);
            }
            let context = QueueCommandContext {
                app: app.clone(),
                session_arc: destination.clone(),
                request_id: "branch-artifacts".into(),
                author: None,
                native_guard: None,
                supervision_guard: None,
                board_operation: AMutex::new(None),
            };
            let outcome =
                handle_branch_from_chat(&context, source_id.into(), "branch-end".into(), None)
                    .await;
            assert!(matches!(outcome, QueueCommandOutcome::Finished));
            let destination_dir =
                crate::python_tool::workspace::PythonWorkspace::for_chat(&app, destination_id)
                    .await
                    .unwrap()
                    .artifacts_dir();
            let expected = format!(
                "Original instructions\n## Artifacts for the user\nWrite to {} and refact://artifact/{destination_id}/chart.png\n## Other\nKeep refact://artifact/{source_id}/history.png",
                destination_dir.display()
            );
            let session = destination.lock().await;
            assert_eq!(session.thread.root_chat_id.as_deref(), Some(source_id));
            assert!(session.thread.created_by.is_none());
            assert_eq!(
                session.messages[0].content,
                ChatContent::SimpleText(expected)
            );
            assert_eq!(
                session.messages[1].content,
                ChatContent::SimpleText(historical)
            );
            assert_eq!(
                serde_json::to_value(&session.thread.frozen_request_prefix).unwrap(),
                serde_json::to_value(prefix).unwrap()
            );
            assert_eq!(
                source.lock().await.messages[0].content,
                ChatContent::SimpleText(original)
            );
        }
    }
}

async fn handle_browser_context_decision(
    context: &QueueCommandContext,
    pending_message_id: String,
    include_actions: bool,
    include_console: bool,
    include_network: bool,
    include_mutations: bool,
    include_screenshot: bool,
    last_n_actions: Option<usize>,
    last_n_console: Option<usize>,
    last_n_network: Option<usize>,
) -> QueueCommandOutcome {
    let app = context.app.clone();
    let session_arc = context.session_arc.clone();
    let request_id = &context.request_id;
    let native_guard = context.native_guard.as_ref();
    let root = native_guard_root(&app, native_guard).await;
    let (pending, scope) = {
        let mut session = session_arc.lock().await;
        if !consume_native_guard(&mut session, native_guard, root.as_deref(), &request_id) {
            return QueueCommandOutcome::Continue;
        }
        let scope = SendScope::capture(&session);
        let pending = browser_decisions::take_matching_browser_message(
            &mut session.pending_browser_message,
            &pending_message_id,
        )
        .inspect(|pending| {
            let settings = session.settings.get_mut().unwrap();
            if let Some(pin) = settings.take_browser(&pending.pending_message_id) {
                let prompt = pin.request_id.clone();
                settings.begin_preparation(request_id, pin);
                session.claim_prompt(&prompt);
            }
        });
        (pending, scope)
    };
    let pending = match pending {
        Ok(pending) => pending,
        Err(error) => {
            warn!(?error, "BrowserContextDecision: stale response rejected");
            let mut session = session_arc.lock().await;
            session.emit(ChatEvent::Ack {
                client_request_id: request_id.clone(),
                accepted: false,
                result: Some(
                    serde_json::json!({"error": "browser context decision is no longer current"}),
                ),
            });
            let snapshot = session.snapshot();
            session.emit(snapshot);
            return QueueCommandOutcome::Continue;
        }
    };
    let resolved_skill = if let Some(pin) = &pending.skill_activation {
        match crate::ext::skill_activation::resolve_chat_pin(&app, &session_arc, pin).await {
            Ok(skill) => Some(skill),
            Err(error) => {
                let mut session = session_arc.lock().await;
                session.note_prompt_failure(
                    PromptOutcome::with_code(PromptOutcomeKind::NotStarted, prompt_run::NOT_SENT)
                        .explained(error.clone()),
                );
                reject_unappended_send(&mut session, request_id, error);
                return QueueCommandOutcome::Continue;
            }
        }
    } else {
        None
    };

    let browser_chat_id = {
        let session = session_arc.lock().await;
        session.chat_id.clone()
    };

    let snapshot = browser_snapshot(&app, &browser_chat_id).await;
    let screenshot = if include_screenshot
        && snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.page_changed)
    {
        browser_context::capture_browser_screenshot(app.gcx.clone(), &browser_chat_id).await
    } else {
        None
    };

    let caps = published_caps(&app.gcx).await;
    let timing = {
        let mut session = session_arc.lock().await;
        let pin = session
            .settings
            .get_mut()
            .unwrap()
            .preparing_pin(request_id)
            .cloned();
        let Some(pin) = pin else {
            reject_guard(
                &mut session,
                request_id,
                "This message lost its admitted Send settings (for example after a restart); resend it".into(),
            );
            session.mark_persisted_runtime_changed();
            session.idle_unless_waiting_for_work();
            drop(session);
            maybe_save_trajectory_background(app, session_arc);
            return QueueCommandOutcome::Continue;
        };
        let _owner = match verify_preparing_send(context, &session, &scope, &pin) {
            Ok(owner) => owner,
            Err(reason) => {
                reject_unappended_send(&mut session, &pin.request_id, reason.into());
                reject_guard(
                    &mut session,
                    request_id,
                    format!("Browser decision was not applied: {reason}"),
                );
                session.mark_persisted_runtime_changed();
                session.idle_unless_waiting_for_work();
                return QueueCommandOutcome::Continue;
            }
        };
        let mut pin = session
            .settings
            .get_mut()
            .unwrap()
            .take_preparing(request_id)
            .unwrap();
        pin.refresh_before_preparation(&session, caps);
        let prompt = user_message_with_client_message_id(
            parse_content_with_attachments(&pending.content, &pending.attachments),
            pending.client_message_id.clone(),
            pin.author.as_ref(),
        );
        if session.runtime.recovery.is_some() {
            session.archive_recovery();
            session.update_recovery(None);
        }
        session.recovery_budget = None;

        let defers_events = session.draft_message.is_some()
            || session.has_pending_tool_result_window()
            || crate::chat::context_rebuild::compression_attempt_active(&session);
        let mut input = Vec::new();
        let mut deferred = Vec::new();
        if let Some(mut snap) = snapshot {
            browser_context::apply_decision_to_snapshot(
                &mut snap,
                include_actions,
                include_console,
                include_network,
                include_mutations,
                last_n_actions,
                last_n_console,
                last_n_network,
            );
            let ctx_messages = browser_context::make_context_messages(&snap, screenshot);
            if defers_events {
                deferred.push(ctx_messages.event);
            } else {
                input.push(ctx_messages.event);
            }
            if let Some(screenshot) = ctx_messages.screenshot {
                input.push(screenshot);
            }
        }
        if let Some(files) = manual_context_files_message(&pending.context_files) {
            input.push(files);
        }
        Arc::make_mut(&mut pin.ordinary).upload_consent =
            crate::chat::attachments::UploadConsent::for_send(
                &prompt.message_id,
                &pending.attachments,
            );
        input.push(prompt);
        for message in deferred {
            session.add_message(message);
        }
        for message in normalized_input(input) {
            session.append_admitted_input(message);
        }
        session.turn_client = pending.client_message_id.clone();
        if pending.suppress_auto_enrichment && pending.context_files.is_empty() {
            session.suppress_auto_enrichment_for_next_turn = true;
        }
        let timing = pin.timing.clone();
        if let Some(timing) = &timing {
            timing.mark(crate::chat::request_timing::Stage::UserAppend);
        }
        session.attach_send_dispatch(pin);
        session.live_diagnostics.accept(std::time::Instant::now());
        note_user_turn_resets_goal_pursuit(&mut session);

        if let Some(activation) = resolved_skill {
            if let Err(error) = session.admit_skill_invocation(activation) {
                session.append_error_message_deduped(&error);
            }
        }
        session.set_runtime_state(SessionState::Idle, None);
        crate::chat::decision_receipts::transition(&mut session, &request_id, "applied", None);
        trajectories::start_live_title(&app, &session_arc, &mut session);
        timing
    };
    browser_context::commit_browser_cursors(app.gcx.clone(), &browser_chat_id).await;
    maybe_save_trajectory_background(app.clone(), session_arc.clone());
    context.release_board_operation().await;
    let outcome = crate::chat::request_timing::ACTIVE
        .scope(timing.clone(), async {
            let enrichment =
                prepare_session_preamble_and_knowledge(app.clone(), session_arc.clone()).await;
            if aborted_before_start_generation(&session_arc).await {
                return QueueCommandOutcome::Continue;
            }
            start_generation_with_enrichment(app.clone(), session_arc.clone(), enrichment).await;
            QueueCommandOutcome::Finished
        })
        .await;
    if let Some(timing) = timing {
        timing.finish();
    }
    outcome
}

async fn handle_deliver_messages(
    context: &QueueCommandContext,
    delivery: PendingDelivery,
) -> QueueCommandOutcome {
    let app = context.app.clone();
    let session_arc = context.session_arc.clone();
    // Normally routed straight into the pending queue by
    // `chat::delivery`; reaching the command loop means a producer
    // pushed it as a plain command, so honour it here too.
    let wake = delivery.wake;
    let outcome = {
        let mut session = session_arc.lock().await;
        session.enqueue_delivery(delivery)
    };
    match outcome {
        Ok(DeliveryOutcome::Delivered) => {
            note_delivered_messages_reset_goal_pursuit(&session_arc).await;
            maybe_save_trajectory_background(app.clone(), session_arc.clone());
            if wake && !aborted_before_start_generation(&session_arc).await {
                start_generation(app.clone(), session_arc.clone()).await;
            }
        }
        Ok(_) => {
            if let Err(error) =
                crate::tasks::goal::commit_session_task_goal(app.gcx.clone(), &session_arc).await
            {
                emit_goal_command_error(&mut *session_arc.lock().await, &context.request_id, error);
                return QueueCommandOutcome::Finished;
            }
            maybe_save_trajectory_background(app.clone(), session_arc.clone());
        }
        Err(error) => {
            warn!("DeliverMessages rejected: {}", error);
            let mut session = session_arc.lock().await;
            emit_goal_command_error(&mut session, &context.request_id, error);
        }
    }
    QueueCommandOutcome::Finished
}

async fn handle_update_pending_delivery(
    context: &QueueCommandContext,
    delivery_id: String,
    push: Option<PushMode>,
    cancel: bool,
) -> QueueCommandOutcome {
    let app = context.app.clone();
    let session_arc = context.session_arc.clone();
    let chat_id = {
        let session = session_arc.lock().await;
        session.chat_id.clone()
    };
    if let Err(error) =
        delivery::update_pending_delivery_in_chat(app.clone(), &chat_id, &delivery_id, push, cancel)
            .await
    {
        warn!("UpdatePendingDelivery rejected: {}", error);
    }
    QueueCommandOutcome::Finished
}

pub(super) struct PreparedUserMessage {
    content: serde_json::Value,
    attachments: Vec<serde_json::Value>,
    context_files: Vec<serde_json::Value>,
    suppress_auto_enrichment: bool,
    client_message_id: Option<String>,
    app_context_ids: Vec<String>,
    skill_activation: Option<Activation>,
    skill_error: Option<String>,
    browser_chat_id: String,
    browser_ctx_result: Option<(browser_context::BrowserContextMessages, bool)>,
}

struct BrowserPreparation {
    pin: SendPin,
    scope: SendScope,
    turn_id: Option<u32>,
}

async fn handle_user_message(
    context: &QueueCommandContext,
    content: serde_json::Value,
    attachments: Vec<serde_json::Value>,
    context_files: Vec<serde_json::Value>,
    suppress_auto_enrichment: bool,
    client_message_id: Option<String>,
    app_context_ids: Vec<String>,
) -> QueueCommandOutcome {
    let (pin, scope, is_companion, chat_id) = {
        let mut session = context.session_arc.lock().await;
        let pin = session
            .settings
            .get_mut()
            .unwrap()
            .preparing_pin(&context.request_id)
            .cloned();
        let Some(pin) = pin else {
            reject_unappended_send(
                &mut session,
                &context.request_id,
                "Send is no longer active; retry".into(),
            );
            return QueueCommandOutcome::Continue;
        };
        let scope = SendScope::capture(&session);
        (
            pin,
            scope,
            crate::chat::companion::is_companion(&session.thread),
            session.chat_id.clone(),
        )
    };
    if is_companion {
        if !attachments.is_empty() || !context_files.is_empty() || !app_context_ids.is_empty() {
            reject_unappended_send(
                &mut *context.session_arc.lock().await,
                &context.request_id,
                "Companion questions must be text-only".into(),
            );
            return QueueCommandOutcome::Continue;
        }
        let Some(text) = content.as_str() else {
            reject_unappended_send(
                &mut *context.session_arc.lock().await,
                &context.request_id,
                "Companion questions must be text-only".into(),
            );
            return QueueCommandOutcome::Continue;
        };
        let message = user_message_with_client_message_id(
            parse_content_with_attachments(&serde_json::json!(text), &[]),
            client_message_id,
            context.author.as_ref(),
        );
        #[cfg(test)]
        if let Ok((false, entered, release)) = COMPANION_PREPARATION_GATE.try_with(Clone::clone) {
            entered.notify_one();
            release.notified().await;
        }
        {
            let mut session = context.session_arc.lock().await;
            let _owner = match verify_preparing_send(context, &session, &scope, &pin) {
                Ok(owner) => owner,
                Err(reason) => {
                    reject_unappended_send(&mut session, &context.request_id, reason.into());
                    return QueueCommandOutcome::Continue;
                }
            };
            session.append_admitted_input(message);
            crate::chat::request_timing::mark(crate::chat::request_timing::Stage::UserAppend);
        }
        #[cfg(test)]
        if let Ok((true, entered, release)) = COMPANION_PREPARATION_GATE.try_with(Clone::clone) {
            entered.notify_one();
            release.notified().await;
        }
        maybe_save_trajectory_background(context.app.clone(), context.session_arc.clone());
        let caps = published_caps(&context.app.gcx).await;
        {
            let mut session = context.session_arc.lock().await;
            let _owner = match verify_preparing_send(context, &session, &scope, &pin) {
                Ok(owner) => owner,
                Err(reason) => {
                    report_appended_send_failure(&mut session, reason);
                    return QueueCommandOutcome::AppendedWithoutDispatch;
                }
            };
            let mut pin = session
                .settings
                .get_mut()
                .unwrap()
                .take_preparing(&context.request_id)
                .unwrap();
            pin.refresh_before_preparation(&session, caps);
            session.attach_send_dispatch(pin);
            session.live_diagnostics.accept(std::time::Instant::now());
        }
        context.release_board_operation().await;
        start_generation(context.app.clone(), context.session_arc.clone()).await;
        return QueueCommandOutcome::Finished;
    }
    if let Some(reason) = crate::agents::seal::seal_reason(&context.app, &chat_id).await {
        let mut session = context.session_arc.lock().await;
        reject_unappended_send(&mut session, &context.request_id, reason.message());
        return QueueCommandOutcome::Continue;
    }
    let appended = {
        let mut session = context.session_arc.lock().await;
        let _owner = match verify_preparing_send(context, &session, &scope, &pin) {
            Ok(owner) => owner,
            Err(reason) => {
                reject_unappended_send(&mut session, &context.request_id, reason.into());
                return QueueCommandOutcome::Continue;
            }
        };
        if session.thread.browser_meta.is_none() && !needs_explicit_prompt_expansion(&content) {
            let app_messages = match crate::chat::app_context::messages_for(
                &chat_id,
                &context.request_id,
                &app_context_ids,
            ) {
                Ok(messages) => messages,
                Err(reason) => {
                    reject_unappended_send(&mut session, &context.request_id, reason);
                    return QueueCommandOutcome::Continue;
                }
            };
            let parsed = parse_content_with_attachments(&content, &attachments);
            let input = user_context_batch(
                parsed.clone(),
                client_message_id.clone(),
                context.author.as_ref(),
                &context_files,
                app_messages,
            );
            let quarantined = context.app.gcx.hooks_config.enabled;
            let batch = append_user_context_batch(&mut session, input, quarantined);
            crate::chat::app_context::commit(&session.chat_id, &context.request_id);
            Some((batch, parsed))
        } else {
            None
        }
    };
    if appended.is_some() {
        maybe_save_trajectory_background(context.app.clone(), context.session_arc.clone());
    }
    if let Err(reason) = Box::pin(run_send_prompt_hooks(
        context,
        &scope,
        &pin,
        &content,
        appended.as_ref(),
    ))
    .await
    {
        let mut session = context.session_arc.lock().await;
        let cancelled = matches!(reason, PromptSendFailure::Cancelled)
            || session.claimed_prompt_stopped()
            || pin.hook_cancellation.is_cancelled()
            || session.user_interrupt_flag.load(Ordering::Acquire);
        let reason = reason.message();
        if appended.is_none() {
            if cancelled {
                session.publish_send_event(refact_chat_api::SendEvent::SubmissionCancelled {
                    request_id: context.request_id.clone(),
                    reason: "send_interrupted".into(),
                });
            } else {
                reject_unappended_send(&mut session, &context.request_id, reason.clone());
            }
        }
        if !cancelled && !session.closed {
            report_appended_send_failure(&mut session, &reason);
        }
        return if appended.is_some() {
            QueueCommandOutcome::AppendedWithoutDispatch
        } else {
            QueueCommandOutcome::Continue
        };
    }
    let (prepared, browser_preparation) = if appended.is_some() {
        (
            PreparedUserMessage {
                content,
                attachments,
                context_files,
                suppress_auto_enrichment,
                client_message_id,
                app_context_ids,
                skill_activation: None,
                skill_error: None,
                browser_chat_id: chat_id.clone(),
                browser_ctx_result: None,
            },
            None,
        )
    } else {
        let mut session = context.session_arc.lock().await;
        let _owner = match verify_preparing_send(context, &session, &scope, &pin) {
            Ok(owner) => owner,
            Err(reason) => {
                reject_unappended_send(&mut session, &context.request_id, reason.into());
                return QueueCommandOutcome::Continue;
            }
        };
        drop(_owner);
        drop(session);
        match Box::pin(prepare_user_message(
            context,
            content,
            attachments,
            context_files,
            suppress_auto_enrichment,
            client_message_id,
            app_context_ids,
        ))
        .await
        {
            Ok(prepared) => prepared,
            Err(error) => {
                reject_unappended_send(
                    &mut *context.session_arc.lock().await,
                    &context.request_id,
                    error,
                );
                return QueueCommandOutcome::Continue;
            }
        }
    };
    if let Some(error) = &prepared.skill_error {
        reject_unappended_send(
            &mut *context.session_arc.lock().await,
            &context.request_id,
            error.clone(),
        );
        return QueueCommandOutcome::Continue;
    }
    if appended.is_none()
        && !prepared.app_context_ids.is_empty()
        && prepared
            .browser_ctx_result
            .as_ref()
            .is_some_and(|(_, oversized)| *oversized)
    {
        reject_unappended_send(
            &mut *context.session_arc.lock().await,
            &context.request_id,
            "App context cannot be sent while browser context is oversized; detach browser context and resend".into(),
        );
        return QueueCommandOutcome::Continue;
    }
    if !Box::pin(handle_oversized_browser_context(
        context,
        &prepared,
        browser_preparation.as_ref(),
    ))
    .await
    {
        return QueueCommandOutcome::Continue;
    }
    let app = context.app.clone();
    let session_arc = context.session_arc.clone();
    if !Box::pin(finish_user_message(
        context,
        prepared,
        &scope,
        appended.as_ref(),
    ))
    .await
    {
        return if appended.is_some() {
            QueueCommandOutcome::AppendedWithoutDispatch
        } else {
            QueueCommandOutcome::Continue
        };
    }
    context.release_board_operation().await;
    let enrichment = prepare_session_preamble_and_knowledge(app.clone(), session_arc.clone()).await;
    if aborted_before_start_generation(&session_arc).await {
        return QueueCommandOutcome::AppendedWithoutDispatch;
    }
    start_generation_with_enrichment(app, session_arc, enrichment).await;
    QueueCommandOutcome::Finished
}

#[derive(PartialEq, Eq)]
struct CompanionSendScope {
    binding: refact_chat_api::BuddyThreadMeta,
    model: String,
    mode: String,
}

impl CompanionSendScope {
    fn capture(thread: &ThreadParams) -> Option<Self> {
        let binding = thread.buddy_meta.as_ref()?;
        crate::chat::companion::is_companion(thread).then(|| Self {
            binding: binding.clone(),
            model: thread.model.clone(),
            mode: thread.mode.clone(),
        })
    }
}

/// Identity and execution ownership, not a fence on ordinary reply settings.
struct SendScope {
    companion: Option<CompanionSendScope>,
    owner: (
        Option<refact_chat_api::TaskMeta>,
        bool,
        Option<String>,
        Option<String>,
    ),
    project: Option<std::path::PathBuf>,
    worktree: Option<WorktreeMeta>,
    execution: Arc<AtomicBool>,
    incarnation: refact_chat_api::versioned_settings::SettingsIncarnation,
}

impl SendScope {
    fn capture(session: &ChatSession) -> Self {
        Self {
            companion: CompanionSendScope::capture(&session.thread),
            owner: crate::chat::handlers::send_owner_scope(session),
            project: session.work_project_root.clone(),
            worktree: session.thread.worktree.clone(),
            execution: session.execution_abort.clone(),
            incarnation: session.settings_revision().incarnation(),
        }
    }

    fn check(
        &self,
        app: &AppState,
        session: &ChatSession,
        pin: &SendPin,
    ) -> Result<(), &'static str> {
        if pin.hook_cancellation.is_cancelled()
            || !Arc::ptr_eq(&session.execution_abort, &self.execution)
            || session.abort_flag.load(Ordering::Acquire)
            || session.user_interrupt_flag.load(Ordering::Acquire)
        {
            return Err("Send was interrupted");
        }
        if self.companion != CompanionSendScope::capture(&session.thread) {
            return Err("Companion source or model changed while preparing the question; retry");
        }
        let worktree_key = |w: &WorktreeMeta| {
            (
                w.id.clone(),
                w.root.clone(),
                w.source_workspace_root.clone(),
            )
        };
        if session.runner_lease.is_some()
            || session.runtime.interruption.is_some()
            || self.incarnation != session.settings_revision().incarnation()
            || pin.revision.incarnation() != self.incarnation
            || self.owner != crate::chat::handlers::send_owner_scope(session)
            || self.project != session.work_project_root
            || self.worktree.as_ref().map(worktree_key)
                != session.thread.worktree.as_ref().map(worktree_key)
            || super::super::session_runtime::reserved_for_delete(
                &app.chat.sessions,
                &session.chat_id,
            )
        {
            return Err("Conversation ownership or workspace changed while preparing Send; retry");
        }
        Ok(())
    }
}

fn verify_preparing_send(
    context: &QueueCommandContext,
    session: &ChatSession,
    scope: &SendScope,
    pin: &SendPin,
) -> Result<crate::chat::session::SessionOwnerGuard, &'static str> {
    let owner = context
        .app
        .chat
        .sessions
        .owner_guard(&session.chat_id)
        .filter(|owner| owner.is_owner(&context.session_arc))
        .ok_or("Conversation changed while preparing Send; retry")?;
    let verified = verify_session_locked(&context.app, &context.session_arc, session, pin, false);
    let verified = verified
        .map_err(|reason| match reason {
            "scope_changed" | "settings_incarnation_changed" => {
                "Conversation changed while preparing Send; retry"
            }
            "engine_stopping" => "Engine is stopping",
            "send_interrupted" => "Send was interrupted",
            other => other,
        })
        .and_then(|_| scope.check(&context.app, session, pin))
        .and_then(|_| {
            if session.claimed_prompt_stopped() {
                return Err("Send was interrupted");
            }
            session
                .settings
                .lock()
                .unwrap()
                .preparing_pin(&context.request_id)
                .is_some_and(|current| Arc::ptr_eq(&current.compression_cap, &pin.compression_cap))
                .then_some(())
                .ok_or("Send is no longer active; retry")
        });
    verified.map(|()| owner)
}

fn report_appended_send_failure(session: &mut ChatSession, reason: &str) {
    if session.claimed_prompt_stopped() {
        return;
    }
    session.note_prompt_failure(
        PromptOutcome::with_code(PromptOutcomeKind::NotStarted, prompt_run::NOT_SENT)
            .explained(reason),
    );
    if let Some(id) = session.turn_progress().map(|p| p.turn_id.get()) {
        session.advance_turn_progress(id, refact_chat_api::TurnProgressStage::Blocked);
    }
    session.append_error_message_deduped(reason);
    let event = session.runtime_update_event(
        types::SessionState::Error,
        Some(reason.to_owned()),
        false,
        session.compression_phase,
        session.compression_reason,
    );
    session.emit(event);
    session.idle_unless_waiting_for_work();
}

fn needs_explicit_prompt_expansion(content: &serde_json::Value) -> bool {
    content.as_str().is_some_and(|text| {
        text.split_whitespace()
            .any(|word| word.len() > 1 && (word.starts_with('/') || word.starts_with('@')))
    })
}

enum PromptSendFailure {
    Denied(String),
    Preflight(String),
    Cancelled,
}

impl PromptSendFailure {
    fn message(self) -> String {
        match self {
            Self::Denied(reason) => format!("Message blocked by hook: {reason}"),
            Self::Preflight(reason) => reason,
            Self::Cancelled => "Send was interrupted".into(),
        }
    }
}

async fn run_send_prompt_hooks(
    context: &QueueCommandContext,
    scope: &SendScope,
    pin: &SendPin,
    content: &serde_json::Value,
    appended: Option<&(AppendedUserContext, ChatContent)>,
) -> Result<(), PromptSendFailure> {
    let app = &context.app;
    if !app.gcx.hooks_config.enabled {
        return Ok(());
    }
    let session_arc = &context.session_arc;
    let (chat_id, turn_id, session_scope) = {
        let session = session_arc.lock().await;
        (
            session.chat_id.clone(),
            session.turn_progress().map(|p| p.turn_id.get()),
            crate::yaml_configs::mode_scope::ScopeBinding::of(&session),
        )
    };
    let activity_owner = crate::ext::hooks_runner::HookActivityOwner::capture(session_scope);
    let view = PromptHookView::capture(
        app,
        scope.project.clone(),
        scope
            .worktree
            .as_ref()
            .map(|w| (w.root.clone(), w.source_workspace_root.clone())),
        pin.hook_cancellation.clone(),
    ).await.map_err(|error| match error {
        PromptHookCaptureError::MissingCheckout | PromptHookCaptureError::UnresolvedRegistration => {
            PromptSendFailure::Preflight(
                "The attached worktree is unavailable. Restore it or explicitly detach it before sending.".into(),
            )
        }
        PromptHookCaptureError::Cancelled => PromptSendFailure::Cancelled,
        other => PromptSendFailure::Preflight(format!("Could not prepare prompt hooks: {other}")),
    })?;
    crate::chat::request_timing::mark(crate::chat::request_timing::Stage::HookSnapshot);
    if !view.has_hooks() {
        return Ok(());
    }
    let prompt_text = match content {
        serde_json::Value::String(s) => s.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    };
    let payload = HookPayload::new(
        &HookEvent::UserPromptSubmit,
        chat_id,
        view.project_dir().to_owned(),
    )
    .with_user_prompt(prompt_text)
    .credited_to(Some(activity_owner));
    let progress_pending = AtomicBool::new(false);
    let verdict = run_pinned_prompt_hooks(
        app.clone(),
        view,
        payload,
        async {
            progress_pending.store(turn_id.is_some(), Ordering::Relaxed);
        },
        || async {
            let mut current = session_arc.lock().await;
            let owner = app
                .chat
                .sessions
                .owner_guard(&current.chat_id)
                .filter(|owner| owner.is_owner(session_arc))
                .ok_or(PromptHookCheck::Stale)?;
            if scope.check(app, &current, pin).is_err()
                || appended.is_some_and(|(batch, content)| {
                    !batch.contains_user_prompt(&current, content)
                        || (batch.quarantined && batch.quarantined_indices(&current).is_none())
                })
                || !crate::chat::handlers::instant_settings::admission_scope_open(&current)
                || !current
                    .settings
                    .lock()
                    .unwrap()
                    .preparing_pin(&context.request_id)
                    .is_some_and(|candidate| {
                        Arc::ptr_eq(&candidate.compression_cap, &pin.compression_cap)
                    })
            {
                return Err(PromptHookCheck::Stale);
            }
            if let Some(id) = turn_id.filter(|_| progress_pending.swap(false, Ordering::Relaxed)) {
                current.advance_turn_progress(id, refact_chat_api::TurnProgressStage::Hooks);
            }
            Ok((current, owner))
        },
    )
    .await;
    crate::chat::request_timing::mark(crate::chat::request_timing::Stage::HookVerdict);
    match verdict {
        Ok(ControlVerdict::Allow) => Ok(()),
        Ok(ControlVerdict::Deny(reason)) => Err(PromptSendFailure::Denied(reason)),
        Ok(ControlVerdict::Rewrite(_)) => Err(PromptSendFailure::Denied(
            "Prompt hooks cannot rewrite the submitted message".into(),
        )),
        Err(PromptHookCheck::Cancelled) => Err(PromptSendFailure::Cancelled),
        Err(reason) => Err(PromptSendFailure::Preflight(format!(
            "Could not verify prompt hooks: {}",
            reason.message()
        ))),
    }
}

async fn prepare_user_message(
    context: &QueueCommandContext,
    mut content: serde_json::Value,
    attachments: Vec<serde_json::Value>,
    context_files: Vec<serde_json::Value>,
    suppress_auto_enrichment: bool,
    client_message_id: Option<String>,
    app_context_ids: Vec<String>,
) -> Result<(PreparedUserMessage, Option<BrowserPreparation>), String> {
    let app = context.app.clone();
    let session_arc = context.session_arc.clone();
    let mut skill_activation_info = None;
    let mut skill_error = None;
    if let Some(text) = content.as_str() {
        let (scope, chat_id) = {
            let session = session_arc.lock().await;
            (
                crate::worktrees::scope::ExecutionScope::from_thread(&session.thread),
                session.chat_id.clone(),
            )
        };
        let remote_slash = crate::ext::slash_expand::remote_slash_parts(text).is_some();
        let expanded = if remote_slash
            && (context.native_guard.is_some()
                || context.supervision_guard.is_some()
                || context
                    .request_id
                    .starts_with(refact_chat_history::history_gates::ENGINE_REQUEST_PREFIX))
        {
            Err("MCP skills require direct user invocation".into())
        } else {
            expand_slash_command(app.clone(), text, scope.as_ref(), &chat_id).await
        };
        match expanded {
            Ok(Some(expanded)) => {
                skill_activation_info = expanded.skill_to_activate;
                content = serde_json::Value::String(expanded.expanded_text);
                let mut session = session_arc.lock().await;
                session.active_command = if skill_activation_info.is_some() {
                    ActiveCommandContext::default()
                } else {
                    ActiveCommandContext {
                        name: expanded.source_command,
                        allowed_tools: expanded.allowed_tools,
                        model_override: expanded.model_override,
                        context_fork: expanded.context_fork,
                    }
                };
            }
            Ok(None) => {
                let mut session = session_arc.lock().await;
                session.active_command = ActiveCommandContext::default();
            }
            Err(e) => {
                let mut session = session_arc.lock().await;
                session.active_command = ActiveCommandContext::default();
                if remote_slash {
                    return Err(e);
                }
                skill_error = Some(e);
            }
        }
    }

    let (has_browser_meta, attach_screenshot_on_send, browser_preparation) = {
        let mut session = session_arc.lock().await;
        let bm = session.thread.browser_meta.as_ref();
        let has_browser_meta = bm.is_some();
        let attach = bm.is_some_and(|m| m.attach_screenshot_on_send);
        let turn_id = session.turn_progress().map(|p| p.turn_id.get());
        if let Some(id) = turn_id.filter(|_| has_browser_meta) {
            session.advance_turn_progress(id, refact_chat_api::TurnProgressStage::ExplicitContext);
        }
        let pin = session
            .settings
            .get_mut()
            .unwrap()
            .preparing_pin(&context.request_id)
            .cloned();
        let browser_preparation = pin
            .filter(|_| has_browser_meta)
            .map(|pin| BrowserPreparation {
                pin,
                scope: SendScope::capture(&session),
                turn_id,
            });
        (has_browser_meta, attach, browser_preparation)
    };
    let browser_chat_id = session_arc.lock().await.chat_id.clone();

    let browser_ctx_result = prepare_browser_context(
        &app,
        &browser_chat_id,
        has_browser_meta,
        attach_screenshot_on_send,
    )
    .await;

    let prepared = PreparedUserMessage {
        content,
        attachments,
        context_files,
        suppress_auto_enrichment,
        client_message_id,
        app_context_ids,
        skill_activation: skill_activation_info,
        skill_error,
        browser_chat_id,
        browser_ctx_result,
    };
    Ok((prepared, browser_preparation))
}

#[cfg(test)]
pub(crate) struct BrowserSnapshotFixture {
    pub(crate) snapshot: fn() -> browser_context::BrowserContextSnapshot,
    pub(crate) before_next_read:
        std::sync::Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
}

#[cfg(test)]
tokio::task_local! {
    pub(crate) static BROWSER_SNAPSHOT_FIXTURE: Arc<BrowserSnapshotFixture>;
}

async fn browser_snapshot(
    app: &AppState,
    chat_id: &str,
) -> Option<browser_context::BrowserContextSnapshot> {
    #[cfg(test)]
    if let Ok(fixture) = BROWSER_SNAPSHOT_FIXTURE.try_with(Arc::clone) {
        let gate = fixture.before_next_read.lock().unwrap().take();
        if let Some((entered, resume)) = gate {
            entered.notify_one();
            resume.notified().await;
        }
        return Some((fixture.snapshot)());
    }
    browser_context::get_browser_context_for_chat(app.gcx.clone(), chat_id).await
}

async fn prepare_browser_context(
    app: &AppState,
    chat_id: &str,
    has_browser_meta: bool,
    attach_screenshot: bool,
) -> Option<(browser_context::BrowserContextMessages, bool)> {
    #[cfg(test)]
    if has_browser_meta && BROWSER_SNAPSHOT_FIXTURE.try_with(|_| ()).is_ok() {
        let snapshot = browser_snapshot(app, chat_id).await?;
        assert!(snapshot.total_bytes > 100 * 1024);
        return Some((
            browser_context::make_context_messages(&snapshot, None),
            true,
        ));
    }
    browser_context::maybe_insert_browser_context(
        app.gcx.clone(),
        chat_id,
        has_browser_meta,
        attach_screenshot,
    )
    .await
}

async fn handle_oversized_browser_context(
    context: &QueueCommandContext,
    prepared: &PreparedUserMessage,
    preparation: Option<&BrowserPreparation>,
) -> bool {
    let content = &prepared.content;
    let attachments = &prepared.attachments;
    let context_files = &prepared.context_files;
    let suppress_auto_enrichment = prepared.suppress_auto_enrichment;
    let client_message_id = &prepared.client_message_id;
    let skill_activation = &prepared.skill_activation;
    let browser_chat_id = &prepared.browser_chat_id;
    let browser_ctx_result = &prepared.browser_ctx_result;
    let is_oversize = browser_ctx_result
        .as_ref()
        .map_or(false, |(_, oversize)| *oversize);

    if is_oversize {
        if let Some(preparation) = preparation {
            let snapshot = browser_snapshot(&context.app, browser_chat_id).await;
            if let Some(ref snap) = snapshot {
                let action_bytes = serde_json::to_string(&snap.actions)
                    .unwrap_or_default()
                    .len();
                let console_bytes = serde_json::to_string(&snap.console)
                    .unwrap_or_default()
                    .len();
                let network_bytes = serde_json::to_string(&snap.network)
                    .unwrap_or_default()
                    .len();
                let mutation_bytes = serde_json::to_string(&snap.mutations)
                    .unwrap_or_default()
                    .len();
                let pending_message_id = Uuid::new_v4().to_string();
                let pending = PendingBrowserMessage {
                    pending_message_id: pending_message_id.clone(),
                    content: content.clone(),
                    attachments: attachments.clone(),
                    client_message_id: client_message_id.clone(),
                    context_files: context_files.clone(),
                    suppress_auto_enrichment,
                    skill_activation: skill_activation
                        .as_ref()
                        .map(|activation| activation.pin.clone()),
                };
                let event = ChatEvent::BrowserContextOversize {
                    total_bytes: action_bytes + console_bytes + network_bytes + mutation_bytes,
                    action_count: snap.actions.len(),
                    action_bytes,
                    console_count: snap.console.len(),
                    console_bytes,
                    network_count: snap.network.len(),
                    network_bytes,
                    mutation_bytes,
                    pending_message_id: pending_message_id.clone(),
                };
                park_browser_decision(context, preparation, pending, event).await;
                return false;
            }
        }
        reject_unappended_send(
            &mut *context.session_arc.lock().await,
            &context.request_id,
            "Browser context changed before it could be reviewed; retry".into(),
        );
        return false;
    }
    true
}

async fn park_browser_decision(
    context: &QueueCommandContext,
    preparation: &BrowserPreparation,
    pending: PendingBrowserMessage,
    event: ChatEvent,
) {
    let request_id = &context.request_id;
    let mut session = context.session_arc.lock().await;
    let _owner =
        match verify_preparing_send(context, &session, &preparation.scope, &preparation.pin) {
            Ok(owner) => owner,
            Err(reason) => {
                reject_unappended_send(&mut session, request_id, reason.into());
                return;
            }
        };
    let progress = session.turn_progress();
    if progress.map(|progress| progress.turn_id.get()) != preparation.turn_id
        || progress.is_some_and(|progress| progress.stage.is_terminal())
    {
        reject_unappended_send(
            &mut session,
            request_id,
            "Browser context no longer belongs to this Send; retry".into(),
        );
        return;
    }
    let pin = session
        .settings
        .get_mut()
        .unwrap()
        .take_preparing(request_id)
        .unwrap();
    if let Some(old) = session.pending_browser_message.take() {
        if let Some(old_pin) = session
            .settings
            .get_mut()
            .unwrap()
            .take_browser(&old.pending_message_id)
        {
            session.publish_send_event(refact_chat_api::SendEvent::SubmissionRejected {
                request_id: old_pin.request_id.clone(),
                reason: "browser_decision_replaced".into(),
                phase: "preparation".into(),
                retryable: true,
            });
            session.emit(ChatEvent::Ack {
                client_request_id: old_pin.request_id.clone(),
                accepted: false,
                result: Some(serde_json::json!({
                    "code": "browser_decision_replaced",
                    "pending_message_id": old.pending_message_id,
                    "error": "A newer message replaced this pending browser decision. Your message was not sent.",
                })),
            });
        }
    }
    session
        .settings
        .get_mut()
        .unwrap()
        .sends
        .park(&pin.request_id);
    session
        .settings
        .get_mut()
        .unwrap()
        .park_browser(pending.pending_message_id.clone(), pin);
    session.pending_browser_message = Some(pending);
    session.park_prompt(request_id);
    session.mark_persisted_runtime_changed();
    session.emit(event);
    session.set_runtime_state(SessionState::WaitingUserInput, None);
}

fn normalized_input(mut messages: Vec<ChatMessage>) -> Vec<ChatMessage> {
    for message in &mut messages {
        crate::chat::tools::redact_tool_message_urls(message);
        if message.message_id.is_empty() {
            message.message_id = Uuid::new_v4().to_string();
        }
    }
    messages
}

fn user_context_batch(
    content: ChatContent,
    client_message_id: Option<String>,
    author: Option<&refact_chat_api::MessageAuthor>,
    context_files: &[serde_json::Value],
    app_context: Vec<ChatMessage>,
) -> Vec<ChatMessage> {
    let mut input = Vec::new();
    if let Some(files) = manual_context_files_message(context_files) {
        input.push(files);
    }
    input.extend(app_context);
    input.push(user_message_with_client_message_id(
        content,
        client_message_id,
        author,
    ));
    input
}

struct AppendedUserContext {
    ids: Vec<String>,
    quarantined: bool,
}

impl AppendedUserContext {
    fn contains_user_prompt(&self, session: &ChatSession, content: &ChatContent) -> bool {
        let Some(user_id) = self.ids.last() else {
            return false;
        };
        session.messages.iter().rev().any(|message| {
            message.message_id == *user_id && message.role == "user" && message.content == *content
        })
    }

    fn quarantined_indices(&self, session: &ChatSession) -> Option<Vec<usize>> {
        let start =
            refact_core::active_context::active_context_mutable_start(&session.messages).ok()?;
        self.ids
            .iter()
            .map(|id| {
                session
                    .messages
                    .iter()
                    .enumerate()
                    .skip(start)
                    .find_map(|(index, message)| {
                        (message.message_id == *id
                            && crate::chat::diagnostics::is_ui_only_message(message))
                        .then_some(index)
                    })
            })
            .collect()
    }
}

fn append_user_context_batch(
    session: &mut ChatSession,
    input: Vec<ChatMessage>,
    quarantined: bool,
) -> AppendedUserContext {
    let mut ids = Vec::with_capacity(input.len());
    for mut message in normalized_input(input) {
        if quarantined {
            message
                .extra
                .insert("_ui_only".into(), serde_json::Value::Bool(true));
        }
        ids.push(message.message_id.clone());
        session.append_admitted_input(message);
    }
    crate::chat::request_timing::mark(crate::chat::request_timing::Stage::UserAppend);
    AppendedUserContext {
        ids,
        quarantined,
    }
}

fn release_appended_user_context(
    session: &mut ChatSession,
    batch: &AppendedUserContext,
    content: &ChatContent,
) -> bool {
    if !batch.contains_user_prompt(session, content) {
        return false;
    }
    if !batch.quarantined {
        return true;
    }
    let Some(indices) = batch.quarantined_indices(session) else {
        return false;
    };
    for index in indices {
        session.messages[index].extra.remove("_ui_only");
        session.refresh_persistence_message(index);
        let message = session.messages[index].clone();
        session.emit(ChatEvent::MessageUpdated {
            message_id: message.message_id.clone(),
            message,
        });
    }
    session.invalidate_instant_enrichment();
    session.increment_version();
    session.touch();
    true
}

#[cfg(test)]
async fn add_user_messages(context: &QueueCommandContext, prepared: PreparedUserMessage) -> bool {
    let scope = SendScope::capture(&*context.session_arc.lock().await);
    finish_user_message(context, prepared, &scope, None).await
}

async fn finish_user_message(
    context: &QueueCommandContext,
    prepared: PreparedUserMessage,
    scope: &SendScope,
    appended: Option<&(AppendedUserContext, ChatContent)>,
) -> bool {
    let app = context.app.clone();
    let session_arc = context.session_arc.clone();
    let PreparedUserMessage {
        content,
        attachments,
        context_files,
        suppress_auto_enrichment,
        client_message_id,
        app_context_ids,
        skill_activation,
        skill_error: _,
        browser_chat_id: _,
        browser_ctx_result,
    } = prepared;
    let request_id = &context.request_id;
    let app_context_msgs = if appended.is_some() {
        Vec::new()
    } else {
        let chat_id = session_arc.lock().await.chat_id.clone();
        match crate::chat::app_context::messages_for(&chat_id, request_id, &app_context_ids) {
            Ok(messages) => messages,
            Err(error) => {
                reject_unappended_send(&mut *session_arc.lock().await, request_id, error);
                return false;
            }
        }
    };
    let parsed_content = appended.map_or_else(
        || parse_content_with_attachments(&content, &attachments),
        |(_, content)| content.clone(),
    );
    let caps = published_caps(&app.gcx).await;
    {
        let mut session = session_arc.lock().await;
        let fail_send = |session: &mut ChatSession, reason: String| {
            if appended.is_some() {
                if !session.closed && !session.user_interrupt_flag.load(Ordering::Acquire) {
                    report_appended_send_failure(session, &reason);
                }
            } else {
                reject_unappended_send(session, request_id, reason);
            }
        };
        let pin = session
            .settings
            .get_mut()
            .unwrap()
            .preparing_pin(request_id)
            .cloned();
        let Some(pin) = pin else {
            fail_send(&mut session, "Send is no longer active; retry".into());
            return false;
        };
        let _owner = match verify_preparing_send(context, &session, scope, &pin) {
            Ok(owner) => owner,
            Err(reason) => {
                fail_send(&mut session, reason.into());
                return false;
            }
        };
        if let Some((batch, _)) = appended {
            if !release_appended_user_context(&mut session, batch, &parsed_content) {
                fail_send(
                    &mut session,
                    "Message changed while preparing its reply; resend to retry".into(),
                );
                return false;
            }
            session.active_command = ActiveCommandContext::default();
        }
        let mut pin = session
            .settings
            .get_mut()
            .unwrap()
            .take_preparing(request_id)
            .unwrap();
        pin.refresh_before_preparation(&session, caps);
        let defers_events = session.draft_message.is_some()
            || session.has_pending_tool_result_window()
            || crate::chat::context_rebuild::compression_attempt_active(&session);
        let mut input = Vec::new();
        let mut deferred = Vec::new();
        if let Some((ctx_messages, _)) = browser_ctx_result {
            if defers_events {
                deferred.push(ctx_messages.event);
            } else {
                input.push(ctx_messages.event);
            }
            if let Some(screenshot) = ctx_messages.screenshot {
                input.push(screenshot);
            }
        }
        if appended.is_none() {
            input.extend(user_context_batch(
                parsed_content.clone(),
                client_message_id,
                context.author.as_ref(),
                &context_files,
                app_context_msgs,
            ));
        }
        if session.runtime.recovery.is_some() {
            session.archive_recovery();
            session.update_recovery(None);
        }
        session.recovery_budget = None;

        for message in deferred {
            session.add_message(message);
        }
        let appended_batch;
        let batch = if let Some((batch, _)) = appended {
            batch
        } else {
            appended_batch = append_user_context_batch(&mut session, input, false);
            crate::chat::app_context::commit(&session.chat_id, request_id);
            &appended_batch
        };
        if let Some(id) = batch.ids.last() {
            Arc::make_mut(&mut pin.ordinary).upload_consent =
                crate::chat::attachments::UploadConsent::for_send(id, &attachments);
        }
        let accepted_user_message = AcceptedUserMessage {
            chat_id: session.chat_id.clone(),
            thread: session.thread.clone(),
            content: parsed_content.clone(),
        };
        let observation_app = app.clone();
        crate::chat::observations::publish(
            &app,
            &session_arc,
            &mut session,
            crate::chat::observations::Kind::Reaction,
            async move {
                maybe_enqueue_chat_reaction(observation_app, accepted_user_message).await;
            },
        );
        let model_available = pin.caps_error.is_none();
        session.attach_send_dispatch(pin);
        session.live_diagnostics.accept(std::time::Instant::now());
        note_user_turn_resets_goal_pursuit(&mut session);
        if session
            .messages
            .iter()
            .filter(|m| m.role == "user" && !refact_core::chat_types::is_never_model_visible(m))
            .count()
            == 1
        {
            if model_available {
                trajectories::start_live_title(&app, &session_arc, &mut session);
            }
            let chat_id = session.chat_id.clone();
            let first_user_text_preview = parsed_content
                .content_text_only()
                .chars()
                .take(80)
                .collect();
            let sink = app.activity_sink.clone();
            crate::chat::observations::publish(
                &app,
                &session_arc,
                &mut session,
                crate::chat::observations::Kind::Activity,
                async move {
                    sink.record_user_action(UserAction::ChatStarted {
                        chat_id,
                        first_user_text_preview,
                        ts: Utc::now(),
                    })
                    .await;
                },
            );
        }

        if suppress_auto_enrichment && context_files.is_empty() {
            session.suppress_auto_enrichment_for_next_turn = true;
        }

        if let Some(activation) = skill_activation {
            if let Err(error) = session.admit_skill_invocation(activation) {
                session.append_error_message_deduped(&error);
            }
        }
    }

    maybe_save_trajectory_background(app.clone(), session_arc.clone());

    if context.native_guard.is_none() && context.supervision_guard.is_none() {
        if let Err(error) = Box::pin(crate::tasks::custody::repair_owner_on_planner_use(
            &app,
            &session_arc,
        ))
        .await
        {
            tracing::warn!(%error, "Legacy planner custody repair deferred");
        }
    }
    true
}

#[cfg(test)]
#[path = "attachment_send_tests.rs"]
mod attachment_send_tests;

#[cfg(test)]
mod legacy_planner_use_tests {
    use super::*;
    use crate::tasks::storage;
    use serde_json::{json, Value};

    const WINNER: &str = "0334176e-f87d-47fa-bb9c-56993803cddb";

    async fn fixture() -> (tempfile::TempDir, AppState, String, std::path::PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            temp.path().join("cache"),
            temp.path().join("config"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![temp.path().to_owned()];
        let task = storage::create_task(gcx.clone(), "legacy board")
            .await
            .unwrap()
            .id;
        let dir = storage::find_task_dir(gcx.clone(), &task).await.unwrap();
        (temp, AppState::from_gcx(gcx).await, task, dir)
    }

    async fn store(dir: &std::path::Path, task: &str, id: &str, created: &str, extra: Value) {
        let mut data = json!({"id":id,"mode":"task_planner","model":"","title":"legacy","tool_use":"agent",
            "messages":[], "created_at":created,"updated_at":"2030-01-01T00:00:00Z",
            "task_meta":{"task_id":task,"role":"planner"}});
        data.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        tokio::fs::write(
            dir.join("trajectories/planner").join(format!("{id}.json")),
            serde_json::to_vec(&data).unwrap(),
        )
        .await
        .unwrap();
    }

    async fn open(app: &AppState, id: &str) -> QueueCommandContext {
        let session_arc =
            crate::chat::get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, id)
                .await
                .unwrap();
        QueueCommandContext {
            app: app.clone(),
            session_arc,
            request_id: "send".into(),
            author: None,
            native_guard: None,
            supervision_guard: None,
            board_operation: AMutex::new(None),
        }
    }

    async fn send(context: &QueueCommandContext) {
        let prepared = PreparedUserMessage {
            content: json!("hello"),
            attachments: vec![],
            context_files: vec![],
            suppress_auto_enrichment: true,
            client_message_id: None,
            app_context_ids: vec![],
            skill_activation: None,
            skill_error: None,
            browser_chat_id: context.session_arc.lock().await.chat_id.clone(),
            browser_ctx_result: None,
        };
        admit_test_pin(context).await;
        assert!(Box::pin(add_user_messages(context, prepared)).await);
    }

    #[tokio::test]
    async fn actual_planner_send_repairs_latest_valid_saved_planner_not_the_caller() {
        let (_temp, app, task, dir) = fixture().await;
        let opener = uuid::Uuid::new_v4().to_string();
        store(&dir, &task, &opener, "2020-01-01T00:00:00Z", json!({})).await;
        store(&dir, &task, WINNER, "2026-01-29T13:43:29.349859043+00:00", json!({"link_type":"handoff", "parent_id":"prior", "root_chat_id":opener,"updated_at":"2026-01-29T13:43:30Z"})).await;
        for (id, extra) in [
            (
                "linked",
                json!({"task_meta":{"task_id":task,"role":"linked"}}),
            ),
            (
                "agent",
                json!({"task_meta":{"task_id":task,"role":"agents"}}),
            ),
            (
                "foreign",
                json!({"task_meta":{"task_id":"another","role":"planner"}}),
            ),
            (
                "copy",
                json!({"mode":"review","parent_id":WINNER,"link_type":"mode_transition"}),
            ),
            ("corrupt", json!({"messages":[42]})),
            ("wrong-id", json!({"id":"other"})),
        ] {
            store(&dir, &task, id, "2027-01-01T00:00:00Z", extra).await;
        }
        let context = open(&app, &opener).await;
        let before = storage::load_board(app.gcx.clone(), &task).await.unwrap();
        assert_eq!(
            before.owner_chat_id, None,
            "read-only open must not assign custody"
        );
        send(&context).await;
        let after = storage::load_board(app.gcx.clone(), &task).await.unwrap();
        assert_eq!(after.owner_chat_id.as_deref(), Some(WINNER));
        assert_eq!(after.rev, before.rev + 1);
        assert_eq!(after.owner_epoch, before.owner_epoch + 1);
        assert_eq!(after.owner_custody.last().unwrap().from, None);
        assert_eq!(after.owner_custody.last().unwrap().to, WINNER);
        assert!(context.session_arc.lock().await.goal.is_none());
        assert!(!dir.join("goal.json").exists());
    }

    #[tokio::test]
    async fn actual_planner_send_never_overwrites_existing_or_concurrent_owner() {
        for race in [false, true] {
            let (_temp, app, task, dir) = fixture().await;
            let opener = uuid::Uuid::new_v4().to_string();
            store(&dir, &task, &opener, "2020-01-01T00:00:00Z", json!({})).await;
            let context = open(&app, &opener).await;
            let selected = Arc::new(tokio::sync::Notify::new());
            let resume = Arc::new(tokio::sync::Notify::new());
            let mut use_planner = Box::pin(
                crate::tasks::custody::OWNER_REPAIR_SELECTED
                    .scope((selected.clone(), resume.clone()), send(&context)),
            );
            if race {
                tokio::select! {
                    _ = &mut use_planner => panic!("selection must precede custody publication"),
                    _ = selected.notified() => {},
                }
            }
            storage::update_board_atomic(app.gcx.clone(), &task, |b| {
                b.try_transfer_owner("explicit-dangling", 1)
                    .map_err(|e| e.to_string())
            })
            .await
            .unwrap();
            let expected = tokio::fs::read(dir.join("board.yaml")).await.unwrap();
            resume.notify_one();
            use_planner.await;
            assert_eq!(
                tokio::fs::read(dir.join("board.yaml")).await.unwrap(),
                expected
            );
            assert!(!dir.join("goal.json").exists());
        }
    }

    #[tokio::test]
    async fn ownerless_planner_send_can_chat_but_cannot_mutate_or_pursue_task_goal() {
        use crate::tasks::goal::{
            hydrate_session_task_goal, hydrate_session_task_goal_for_mutation,
            hydrate_session_task_goal_for_pursuit,
        };

        let (_temp, app, task, dir) = fixture().await;
        let opener = uuid::Uuid::new_v4().to_string();
        store(&dir, &task, &opener, "not-a-persisted-date", json!({})).await;
        let context = open(&app, &opener).await;
        send(&context).await;
        hydrate_session_task_goal(app.gcx.clone(), &context.session_arc)
            .await
            .expect("normal chat generation should not require ownership");
        assert!(
            !hydrate_session_task_goal_for_pursuit(app.gcx.clone(), &context.session_arc)
                .await
                .unwrap()
        );
        assert_eq!(
            hydrate_session_task_goal_for_mutation(app.gcx.clone(), &context.session_arc)
                .await
                .unwrap_err(),
            "task board has no owner; claim ownership first"
        );
        let board = storage::load_board(app.gcx.clone(), &task).await.unwrap();
        assert_eq!(board.owner_chat_id, None);
        assert!(board
            .require_owner(&opener)
            .unwrap_err()
            .contains("has no owner"));
        assert!(!dir.join("goal.json").exists());
    }
}

#[cfg(test)]
mod answer_replay_tests {
    use super::*;

    #[tokio::test]
    async fn replayed_answer_preserves_original_accepted_diagnostics_without_new_message() {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        gcx.documents_state
            .workspace_folders
            .lock()
            .unwrap()
            .push(dir.path().to_path_buf());
        let app = AppState::from_gcx(gcx).await;
        let mut session = ChatSession::new("answer-replay-diagnostics".into());
        session.thread.mode = "chat".into();
        session.thread.include_project_info = false;
        session.thread.auto_enrichment_enabled = Some(false);
        session.add_message(ChatMessage {
            message_id: "system".into(),
            role: "system".into(),
            content: ChatContent::SimpleText("Test system prompt".into()),
            ..Default::default()
        });
        let answers = vec![QuestionAnswer {
            id: "question".into(),
            answer: serde_json::json!("original answer"),
        }];
        let answer_content = answer_questions_content("ask-replay", &answers);
        session.add_message(user_message_with_client_message_id(
            ChatContent::SimpleText(answer_content.clone()),
            Some("answer-request".into()),
            None,
        ));
        session
            .pending_questions
            .push(refact_chat_api::PendingQuestionSet {
                tool_call_id: "ask-replay".into(),
                questions: vec![refact_chat_api::PendingQuestion {
                    id: "question".into(),
                    question_type: "text".into(),
                    text: "What should be used?".into(),
                    options: None,
                }],
                asked_at_ms: 123,
                status: PendingQuestionStatus::Answered,
                answers: answers.clone(),
                resolution_id: Some("answer-request".into()),
                response_protocol_version: 1,
                response: None,
                turn_client: None,
            });
        let original_accepted_at = std::time::Instant::now() - std::time::Duration::from_secs(30);
        session.live_diagnostics.accept(original_accepted_at);
        let queued = crate::chat::queued_user_message(
            "next-user",
            serde_json::json!({"content": "next turn"}),
        );
        session.command_queue.push_back(queued);
        let original_messages = serde_json::to_vec(&session.messages).unwrap();
        let original_questions = session.pending_questions.clone();
        let session_arc = Arc::new(AMutex::new(session));
        app.chat
            .sessions
            .write()
            .await
            .insert("answer-replay-diagnostics".into(), session_arc.clone());
        let context = QueueCommandContext {
            app,
            session_arc: session_arc.clone(),
            request_id: "answer-request".into(),
            author: None,
            native_guard: None,
            supervision_guard: None,
            board_operation: AMutex::new(None),
        };

        let outcome =
            handle_answer_questions(&context, "ask-replay".into(), answers, Some(123), None).await;

        assert!(matches!(outcome, QueueCommandOutcome::Continue));
        let session = session_arc.lock().await;
        assert_eq!(session.runtime.state, SessionState::Idle);
        assert!(session.delivery_wake_sources.is_empty());
        assert!(session.draft_message.is_none());
        assert_eq!(session.command_queue.len(), 1);
        assert_eq!(session.command_queue[0].client_request_id, "next-user");
        assert_eq!(
            serde_json::to_vec(&session.messages).unwrap(),
            original_messages
        );
        assert_eq!(session.pending_questions, original_questions);
        let users: Vec<_> = session
            .messages
            .iter()
            .filter(|m| m.role == "user")
            .collect();
        assert_eq!(users.len(), 1, "replay added another answer message");
        assert_eq!(users[0].content.content_text_only(), answer_content);
        assert_eq!(session.live_diagnostics.accepted_count, 1);
        assert_eq!(
            session.live_diagnostics.accepted_at,
            Some(original_accepted_at)
        );
        assert_eq!(
            session.live_diagnostics.phase,
            Some(("accepted", original_accepted_at)),
            "replay advanced the original turn's diagnostics"
        );
    }
}

#[cfg(test)]
mod queued_browser_tests {
    use super::*;

    async fn fixture(chat_id: &str) -> (tempfile::TempDir, AppState, Arc<AMutex<ChatSession>>) {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        gcx.documents_state
            .workspace_folders
            .lock()
            .unwrap()
            .push(dir.path().to_path_buf());
        let app = AppState::from_gcx(gcx).await;
        let mut session = ChatSession::new(chat_id.into());
        session.add_message(ChatMessage {
            message_id: "original".into(),
            role: "user".into(),
            content: ChatContent::SimpleText("first".into()),
            ..Default::default()
        });
        let session_arc = Arc::new(AMutex::new(session));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.into(), session_arc.clone());
        (dir, app, session_arc)
    }

    fn context(
        app: &AppState,
        session_arc: &Arc<AMutex<ChatSession>>,
        request_id: &str,
    ) -> QueueCommandContext {
        QueueCommandContext {
            app: app.clone(),
            session_arc: session_arc.clone(),
            request_id: request_id.into(),
            author: None,
            native_guard: None,
            supervision_guard: None,
            board_operation: AMutex::new(None),
        }
    }

    fn pending(id: &str, content: &str) -> PendingBrowserMessage {
        PendingBrowserMessage {
            pending_message_id: id.into(),
            content: serde_json::json!(content),
            attachments: vec![],
            client_message_id: Some(format!("{content}-client")),
            context_files: vec![],
            suppress_auto_enrichment: false,
            skill_activation: None,
        }
    }

    #[tokio::test]
    async fn browser_decision_resumes_the_original_pinned_send_as_a_new_user_message() {
        let (_dir, app, session_arc) = fixture("browser-decision-resume").await;
        let mut request = crate::chat::queued_user_message(
            "original-send",
            serde_json::json!({"content": "second"}),
        );
        let sender = refact_chat_api::MessageAuthor {
            id: "a".into(),
            name: "Alice".into(),
            at_ms: 42,
        };
        request.author = Some(sender.clone());
        crate::chat::enqueue_live_test_send(&app, &session_arc, request).await;
        let descriptor = pending("pending-browser", "second");
        {
            let mut session = session_arc.lock().await;
            assert!(session.command_queue.pop_front().is_some());
            let settings = session.settings.get_mut().unwrap();
            let pin = settings.queued.remove("original-send").unwrap();
            settings.park_browser("pending-browser".into(), pin);
            session.pending_browser_message = Some(descriptor);
            session.set_planner_pause("test hold".into(), None);
            session.turn_client = Some("earlier-turn".into());
        }
        handle_browser_context_decision(
            &context(&app, &session_arc, "decision-request"),
            "pending-browser".into(),
            false,
            false,
            false,
            false,
            false,
            None,
            None,
            None,
        )
        .await;
        let session = session_arc.lock().await;
        assert!(session.pending_browser_message.is_none());
        let users: Vec<_> = session
            .messages
            .iter()
            .filter(|m| m.role == "user")
            .collect();
        assert_eq!(users.len(), 2, "a resumed Send is appended, never merged");
        assert_eq!(users[0].content.content_text_only(), "first");
        assert_eq!(users[1].content.content_text_only(), "second");
        let settings = session.settings.lock().unwrap();
        assert_eq!(users[1].extra["author"], serde_json::json!(sender));
        assert_eq!(session.turn_client.as_deref(), Some("second-client"));
        assert!(settings.browser.is_none());
        assert_eq!(
            settings.awaiting_dispatch.as_ref().unwrap().request_id,
            "original-send",
            "the decision resumes the original Send pin; it is not a new Send"
        );
        drop(settings);
        assert!(
            session.draft_message.is_none(),
            "decision bypassed planner hold"
        );
    }

    #[tokio::test]
    async fn restored_browser_decision_without_its_send_pin_is_refused_not_dispatched() {
        let (_dir, app, session_arc) = fixture("browser-decision-pinless").await;
        let mut events = session_arc.lock().await.subscribe();
        session_arc.lock().await.pending_browser_message =
            Some(pending("restored-browser", "lost"));
        handle_browser_context_decision(
            &context(&app, &session_arc, "decision-request"),
            "restored-browser".into(),
            false,
            false,
            false,
            false,
            false,
            None,
            None,
            None,
        )
        .await;
        let session = session_arc.lock().await;
        assert!(session.pending_browser_message.is_none());
        assert_eq!(session.messages.len(), 1);
        assert!(session.settings.lock().unwrap().awaiting_dispatch.is_none());
        assert!(session.draft_message.is_none());
        let mut refused = false;
        while let Ok(raw) = events.try_recv() {
            let event: serde_json::Value = serde_json::from_str(&raw).unwrap();
            refused |= event["type"] == "ack"
                && event["client_request_id"] == "decision-request"
                && event["accepted"] == false;
        }
        assert!(refused);
    }

    /// One prompt waits for its timer, and the message of a second one is held back until the user
    /// decides about its browser context.
    #[tokio::test]
    async fn giving_up_a_held_message_leaves_the_wait_of_another_prompt() {
        use tower::ServiceExt;

        for given_up in ["stopped", "interrupted", "restored"] {
            let chat = format!("browser-beside-a-timer-{given_up}");
            let (_dir, app, session_arc) = fixture(&chat).await;
            session_arc.lock().await.pending_browser_message = Some(pending("browser", "second"));
            park_test_browser_pin(&context(&app, &session_arc, "second"), "browser").await;
            let timer = Some(Utc::now() + chrono::Duration::hours(1));
            {
                let mut session = session_arc.lock().await;
                session.begin_prompt_for_test("first");
                session.park_prompt("second-original");
                session.wake_up_at = timer;
                session.set_runtime_state(SessionState::WaitingUserInput, None);
                let settings = session.settings.get_mut().unwrap();
                match given_up {
                    "interrupted" => {
                        let (_, pin) = settings.browser.as_ref().unwrap();
                        pin.hook_cancellation.cancel();
                    }
                    "restored" => settings.browser = None,
                    _ => {}
                }
            }
            if given_up == "stopped" {
                let path = format!("/v1/chats/{chat}/queue/second-original?scope=prompt");
                let request = hyper::Request::delete(path)
                    .body(hyper::Body::empty())
                    .unwrap();
                let router = crate::http::routers::make_refact_http_server(app.clone());
                let answer = router.oneshot(request).await.unwrap();
                assert_eq!(answer.status(), hyper::StatusCode::OK);
            } else {
                handle_browser_context_decision(
                    &context(&app, &session_arc, "decision"),
                    "browser".into(),
                    false,
                    false,
                    false,
                    false,
                    false,
                    None,
                    None,
                    None,
                )
                .await;
            }
            let mut session = session_arc.lock().await;
            assert!(session.pending_browser_message.is_none(), "{given_up}");
            assert_eq!(session.wake_up_at, timer, "{given_up}");
            session.settle_prompts();
            let rows = session.submission_projections();
            let first = rows.iter().find(|row| row.request_id == "first").unwrap();
            assert_eq!(
                (first.waiting, &first.outcome),
                (Some(refact_chat_api::PromptWait::Timer), &None),
                "{given_up}"
            );
        }
    }

    #[tokio::test]
    async fn browser_context_and_screenshot_precede_the_appended_user_message() {
        let (_dir, app, session_arc) = fixture("browser-context-order").await;
        crate::chat::enqueue_live_test_send(
            &app,
            &session_arc,
            crate::chat::queued_user_message("queued", serde_json::json!({"content": "second"})),
        )
        .await;
        {
            let mut session = session_arc.lock().await;
            session.command_queue.pop_front();
            session.settings.get_mut().unwrap().claim_queued("queued");
        }
        let prepared = PreparedUserMessage {
            content: serde_json::json!("second"),
            attachments: vec![],
            context_files: vec![],
            suppress_auto_enrichment: false,
            client_message_id: None,
            app_context_ids: Vec::new(),
            skill_activation: None,
            skill_error: None,
            browser_chat_id: "browser-context-order".into(),
            browser_ctx_result: Some((
                browser_context::BrowserContextMessages {
                    event: ChatMessage {
                        message_id: "browser-event".into(),
                        role: "event".into(),
                        content: ChatContent::SimpleText("browser context".into()),
                        ..Default::default()
                    },
                    screenshot: Some(ChatMessage {
                        message_id: "browser-image".into(),
                        role: "user".into(),
                        content: ChatContent::Multimodal(vec![
                            crate::call_validation::MultimodalElement {
                                m_type: "image/png".into(),
                                m_content: "image-bytes".into(),
                            },
                        ]),
                        ..Default::default()
                    }),
                },
                false,
            )),
        };
        assert!(add_user_messages(&context(&app, &session_arc, "queued"), prepared).await);
        let session = session_arc.lock().await;
        let ids: Vec<_> = session
            .messages
            .iter()
            .map(|m| m.message_id.as_str())
            .collect();
        assert_eq!(&ids[..3], ["original", "browser-event", "browser-image"]);
        assert_eq!(session.messages[3].content.content_text_only(), "second");
        assert_eq!(session.messages[0].content.content_text_only(), "first");
    }
}

#[cfg(test)]
mod recovery_acceptance_regressions {
    use super::*;

    fn waiting_recovery() -> refact_core::recovery::RecoveryRecord {
        use refact_core::recovery::*;
        RecoveryRecord {
            operation_id: "operation".into(),
            run_id: "run".into(),
            revision: 7,
            state: RecoveryState::Waiting,
            policy: RecoveryPolicy::default(),
            policy_source: RecoveryPolicySource::Thread,
            manual: false,
            retries_used: 1,
            latest_error: RecoveryError {
                category: "NetworkError".into(),
                title: "network".into(),
                explanation: "offline".into(),
                suggested_action: "retry".into(),
                is_retryable: true,
                raw_error: "offline".into(),
            },
            next_retry_at_ms: None,
            deadline_at_ms: None,
            terminal_reason: None,
            attempts: vec![],
        }
    }

    async fn context(name: &str) -> QueueCommandContext {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let mut session = ChatSession::new(name.into());
        session.thread.mode = "chat".into();
        session.thread.include_project_info = false;
        session.thread.auto_enrichment_enabled = Some(false);
        session.add_message(ChatMessage::new("system".into(), "test system".into()));
        session.add_message(ChatMessage::new("user".into(), "first".into()));
        session.update_recovery(Some(waiting_recovery()));
        session.recovery_budget = Some(Arc::new(
            refact_core::recovery::RecoveryBudget::new_manual(Default::default()),
        ));
        session
            .user_interrupt_flag
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let session_arc = Arc::new(AMutex::new(session));
        app.chat
            .sessions
            .write()
            .await
            .insert(name.into(), session_arc.clone());
        QueueCommandContext {
            app,
            session_arc,
            request_id: "new-request".into(),
            author: None,
            native_guard: None,
            supervision_guard: None,
            board_operation: AMutex::new(None),
        }
    }

    #[tokio::test]
    async fn recovery_checks_model_override_without_waiting_for_caps_publication() {
        let context = context("recovery-caps-publication").await;
        let model = crate::chat::install_test_send_caps(&context.app).await;
        let (mut events, history) = {
            let session = context.session_arc.lock().await;
            (
                session.subscribe(),
                serde_json::to_value(&session.messages).unwrap(),
            )
        };
        let _publication = context.app.gcx.caps_state.write().await;
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            Box::pin(handle_queue_command(
                context.app.clone(),
                context.session_arc.clone(),
                CommandRequest {
                    author: None,
                    client_request_id: context.request_id.clone(),
                    priority: false,
                    native_approval_guard: None,
                    supervision_guard: None,
                    command: ChatCommand::RecoveryRetry {
                        run_id: "run".into(),
                        expected_revision: 6,
                        options: Default::default(),
                        model: Some(model),
                    },
                },
            )),
        )
        .await
        .expect("recovery model validation must not wait on capability publication");
        assert!(matches!(outcome, QueueCommandOutcome::Continue));
        let mut rejected_stale = false;
        while let Ok(raw) = events.try_recv() {
            let event = serde_json::from_str::<EventEnvelope>(&raw).unwrap().event;
            rejected_stale |= matches!(
                event,
                ChatEvent::Ack { client_request_id, accepted: false, result: Some(result) }
                    if client_request_id == context.request_id
                        && result["error"] == "Stale recovery revision or invalid retry options"
            );
        }
        assert!(rejected_stale);

        let session = context.session_arc.lock().await;
        assert_eq!(session.runtime.recovery.as_ref().unwrap().revision, 7);
        assert_eq!(serde_json::to_value(&session.messages).unwrap(), history);
    }

    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn x1_recovery_retry_publishes_local_caps_for_a_cold_model_override() {
        use crate::chat::generation_retry_tests::serve_statuses;
        use crate::global_context::tests::configure_local_test_models;
        use refact_core::recovery::RecoveryState;

        let context = context("cold-recovery-override").await;
        crate::client_state::refresh::publish_current_modes_for_test(&context.app.gcx).await;
        {
            let mut live = context.session_arc.lock().await;
            live.thread.mode = "ask".into();
            live.replace_messages(vec![
                crate::chat::prompts::base_system_message(),
                ChatMessage::new("user".into(), "first".into()),
            ]);
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        configure_local_test_models(&context.app.gcx, endpoint).await;
        assert!(context.app.gcx.published_chat_caps.load().is_none());
        let discovery = context.app.gcx.caps_state.read().await.reading_lock.clone();
        let _held = discovery.lock().await;
        let (mut events, history, model) = {
            let mut session = context.session_arc.lock().await;
            let mut record = waiting_recovery();
            record.state = RecoveryState::NeedsAction;
            session.update_recovery(Some(record));
            (
                session.subscribe(),
                serde_json::to_value(&session.messages).unwrap(),
                session.thread.model.clone(),
            )
        };
        let retry = |id: &str, model: &str| {
            Box::pin(handle_queue_command(
                context.app.clone(),
                context.session_arc.clone(),
                CommandRequest {
                    author: None,
                    client_request_id: id.into(),
                    priority: false,
                    native_approval_guard: None,
                    supervision_guard: None,
                    command: ChatCommand::RecoveryRetry {
                        run_id: "run".into(),
                        expected_revision: 7,
                        options: refact_core::recovery::RecoveryPolicy {
                            delay_ms: 0,
                            ..Default::default()
                        },
                        model: Some(model.into()),
                    },
                },
            ))
        };
        let invalid = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            retry("invalid-model", "test/missing"),
        )
        .await
        .expect("cold recovery validation must not wait for discovery");
        assert!(matches!(invalid, QueueCommandOutcome::Continue));
        assert!(context.app.gcx.published_chat_caps.load().is_some());
        let mut rejection = None;
        while let Ok(raw) = events.try_recv() {
            if let ChatEvent::Ack {
                client_request_id,
                accepted: false,
                result,
            } = serde_json::from_str::<EventEnvelope>(&raw).unwrap().event
            {
                if client_request_id == "invalid-model" {
                    rejection = result;
                }
            }
        }
        let rejection = rejection.unwrap();
        assert!(
            rejection["error"]
                .as_str()
                .unwrap()
                .starts_with("Model 'test/missing' not found."),
            "{rejection}"
        );
        {
            let session = context.session_arc.lock().await;
            assert_eq!(session.thread.model, model);
            assert_eq!(session.runtime.recovery.as_ref().unwrap().revision, 7);
            assert_eq!(serde_json::to_value(&session.messages).unwrap(), history);
        }
        // Exercise the valid override without reusing the publication from the invalid command.
        context.app.gcx.published_chat_caps.store(None);
        let (hits, provider) =
            serve_statuses(listener, vec![(200, None, "data: [DONE]\n\n")]).await;
        let _provider = tokio_util::task::AbortOnDropHandle::new(provider);
        let accepted = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            retry("valid-model", "test/first"),
        )
        .await
        .expect("a configured model retry must finish");
        assert!(matches!(accepted, QueueCommandOutcome::Finished));
        assert_eq!(context.session_arc.lock().await.thread.model, "test/first");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn eligible_recovery_dispatches_while_caps_writer_is_held() {
        use crate::chat::generation_retry_tests::{generation_fixture, serve_statuses};
        use refact_core::recovery::RecoveryState;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (app, session_arc) = generation_fixture(listener.local_addr().unwrap()).await;
        let (hits, provider) = serve_statuses(
            listener,
            vec![
                (401, None, r#"{"error":{"message":"invalid api key"}}"#),
                (
                    200,
                    None,
                    concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Recovered\"}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            ),
                ),
            ],
        )
        .await;
        let provider = tokio_util::task::AbortOnDropHandle::new(provider);
        let deadline = std::time::Duration::from_secs(10);
        tokio::time::timeout(deadline, start_generation(app.clone(), session_arc.clone()))
            .await
            .expect("initial fixture request must finish");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let (model, run_id, revision, history) = {
            let session = session_arc.lock().await;
            let record = session.runtime.recovery.as_ref().unwrap();
            assert_eq!(record.state, RecoveryState::NeedsAction);
            assert!(session.thread.auto_compact_enabled_effective());
            (
                session.thread.model.clone(),
                record.run_id.clone(),
                record.revision,
                serde_json::to_value(&session.messages).unwrap(),
            )
        };
        let retry = |id: &str, model: String| {
            Box::pin(handle_queue_command(
                app.clone(),
                session_arc.clone(),
                CommandRequest {
                    author: None,
                    client_request_id: id.into(),
                    priority: false,
                    native_approval_guard: None,
                    supervision_guard: None,
                    command: ChatCommand::RecoveryRetry {
                        run_id: run_id.clone(),
                        expected_revision: revision,
                        options: Default::default(),
                        model: Some(model),
                    },
                },
            ))
        };
        let mut events = session_arc.lock().await.subscribe();
        let _publication = app.gcx.caps_state.write().await;
        let invalid = tokio::time::timeout(deadline, retry("invalid-model", "test/missing".into()))
            .await
            .unwrap();
        assert!(matches!(invalid, QueueCommandOutcome::Continue));
        let mut unknown_model_rejected = false;
        while let Ok(raw) = events.try_recv() {
            let event = serde_json::from_str::<EventEnvelope>(&raw).unwrap().event;
            unknown_model_rejected |= matches!(
                event,
                ChatEvent::Ack { client_request_id, accepted: false, result: Some(result) }
                    if client_request_id == "invalid-model"
                        && result["error"].as_str().is_some_and(|error| {
                            error.starts_with("Model 'test/missing' not found.")
                        })
            );
        }
        assert!(unknown_model_rejected);
        {
            let session = session_arc.lock().await;
            assert_eq!(
                session.runtime.recovery.as_ref().unwrap().revision,
                revision
            );
            assert_eq!(serde_json::to_value(&session.messages).unwrap(), history);
            assert_eq!(session.thread.model, model);
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let valid = tokio::time::timeout(deadline, retry("valid-model", model))
            .await
            .expect("eligible recovery must finish without the caps writer");
        assert!(matches!(valid, QueueCommandOutcome::Finished));
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        provider.await.unwrap();
        let session = session_arc.lock().await;
        let record = session.runtime.recovery.as_ref().unwrap();
        assert_ne!(record.run_id, run_id);
        assert_eq!(record.state, RecoveryState::Succeeded);
        assert!(session.messages.iter().any(|message| {
            message.role == "assistant" && message.content.content_text_only() == "Recovered"
        }));
    }

    async fn pending_question_with_waiter(context: &QueueCommandContext) -> String {
        let mut session = context.session_arc.lock().await;
        session
            .pending_questions
            .push(refact_chat_api::PendingQuestionSet {
                tool_call_id: "ask".into(),
                questions: vec![],
                asked_at_ms: 1,
                status: PendingQuestionStatus::Pending,
                answers: vec![],
                resolution_id: None,
                response_protocol_version: 1,
                response: None,
                turn_client: None,
            });
        let waiter = format!("{}:ask", session.chat_id);
        let admission = context
            .app
            .attention()
            .join(
                crate::attention::AttentionRequest::new(
                    crate::attention::AttentionScope::new(session.chat_id.clone(), "test"),
                    refact_chat_api::QuestionKind::UserInput,
                    "agent",
                    "user",
                    "continue?",
                ),
                &waiter,
                Utc::now(),
            )
            .unwrap();
        assert_eq!(
            context.app.attention().blocked_runs(&admission.question_id),
            1
        );
        admission.question_id
    }

    #[tokio::test]
    async fn late_question_response_appends_after_intervening_send_and_event() {
        let context = context("accepted-cancel-attention").await;
        let workspace = tempfile::tempdir().unwrap();
        *context
            .app
            .gcx
            .documents_state
            .workspace_folders
            .lock()
            .unwrap() = vec![workspace.path().to_path_buf()];
        let question_id = pending_question_with_waiter(&context).await;
        crate::chat::install_test_send_caps(&context.app).await;
        context
            .session_arc
            .lock()
            .await
            .user_interrupt_flag
            .store(false, std::sync::atomic::Ordering::SeqCst);
        admit_test_pin(&context).await;
        assert!(add_user_messages(&context, prepared()).await);
        assert_eq!(context.app.attention().blocked_runs(&question_id), 1);
        assert_eq!(
            context.session_arc.lock().await.pending_questions[0].status,
            PendingQuestionStatus::Pending
        );
        let before = {
            let mut session = context.session_arc.lock().await;
            session.add_message(ChatMessage::new("event".into(), "intervening event".into()));
            session
                .user_interrupt_flag
                .store(true, std::sync::atomic::Ordering::SeqCst);
            serde_json::to_value(&session.messages).unwrap()
        };
        let response = refact_chat_api::QuestionResponse::default();
        Box::pin(handle_answer_questions(
            &context,
            "ask".into(),
            vec![],
            Some(1),
            Some(response.clone()),
        ))
        .await;
        Box::pin(handle_answer_questions(
            &context,
            "ask".into(),
            vec![],
            Some(1),
            Some(response),
        ))
        .await;
        let session = context.session_arc.lock().await;
        let previous = before.as_array().unwrap();
        let after = serde_json::to_value(&session.messages).unwrap();
        let after = after.as_array().unwrap();
        assert_eq!(&after[..previous.len()], previous.as_slice());
        assert_eq!(after.len(), previous.len() + 1);
        let answer: serde_json::Value =
            serde_json::from_str(&session.messages.last().unwrap().content.content_text_only())
                .unwrap();
        assert_eq!(answer["type"], "ask_questions_answer");
        assert_eq!(answer["tool_call_id"], "ask");
        assert_eq!(context.app.attention().blocked_runs(&question_id), 0);
    }

    fn prepared() -> PreparedUserMessage {
        PreparedUserMessage {
            content: serde_json::json!("new user"),
            attachments: vec![],
            context_files: vec![],
            suppress_auto_enrichment: true,
            client_message_id: None,
            app_context_ids: vec![],
            skill_activation: None,
            skill_error: None,
            browser_chat_id: "test".into(),
            browser_ctx_result: None,
        }
    }

    async fn edit_snapshot(regenerate: bool) {
        let mut context = context("snapshot-edit").await;
        context.request_id = "engine-snapshot-edit".into();
        let id = {
            let mut session = context.session_arc.lock().await;
            session.messages[1]
                .extra
                .insert("delivery".into(), serde_json::json!({"id":"first"}));
            session.refresh_persistence_history();
            let mut latest = session.messages[1].clone();
            latest
                .extra
                .insert("delivery".into(), serde_json::json!({"id":"latest"}));
            session.add_message(ChatMessage::new("assistant".into(), "answer".into()));
            session.add_message(latest.clone());
            latest.message_id
        };
        handle_update_message(
            &context,
            id.clone(),
            serde_json::json!("edited"),
            vec![],
            regenerate,
        )
        .await;
        let session = context.session_arc.lock().await;
        assert_eq!(
            session.dropped_deliveries.iter().any(|d| d.id == "first"),
            regenerate
        );
        let updated = if regenerate {
            assert_eq!(session.messages.len(), 2);
            &session.messages[1]
        } else {
            assert_eq!(session.messages.len(), 5);
            assert_eq!(session.messages[1].content.content_text_only(), "first");
            assert_eq!(session.messages[3].content.content_text_only(), "answer");
            &session.messages[4]
        };
        assert_eq!(updated.message_id, id);
        assert_eq!(updated.content.content_text_only(), "edited");
        assert_eq!(updated.extra["delivery"]["id"], "latest");
        assert_eq!(
            updated.extra["delivery"]["source"],
            "engine.chats.edit_message"
        );
        assert_eq!(
            serde_json::to_value(session.persistence_history.iter().collect::<Vec<_>>()).unwrap(),
            serde_json::to_value(&session.messages).unwrap()
        );
    }

    #[tokio::test]
    async fn snapshot_command_edit_keeps_latest_delivery() {
        edit_snapshot(false).await;
    }

    #[tokio::test]
    async fn snapshot_command_regenerate_keeps_the_edit_at_the_approved_cut() {
        edit_snapshot(true).await;
    }

    #[tokio::test]
    async fn snapshot_command_cannot_edit_or_truncate_an_embedded_message() {
        let context = context("snapshot-embedded").await;
        let (id, before) = {
            let mut session = context.session_arc.lock().await;
            let user = session.messages[1].clone();
            let report = refact_core::active_context::make_reconstruction_report(
                vec![user.clone()],
                Default::default(),
            )
            .unwrap();
            session.add_message(report);
            session.add_message(user.clone());
            session.add_message(ChatMessage::new("assistant".into(), "keep".into()));
            (
                user.message_id,
                serde_json::to_value(&session.messages).unwrap(),
            )
        };
        handle_update_message(
            &context,
            id,
            serde_json::json!("not authorized"),
            vec![],
            true,
        )
        .await;
        let session = context.session_arc.lock().await;
        assert_eq!(session.messages.len(), 6);
        assert_eq!(serde_json::to_value(&session.messages).unwrap(), before);
        assert!(session.user_interrupt_flag.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn snapshot_command_refused_removal_preserves_the_current_draft() {
        let context = context("snapshot-remove").await;
        let (id, draft, before) = {
            let mut session = context.session_arc.lock().await;
            let user = session.messages[1].clone();
            session.add_message(user.clone());
            let (draft, _) = session.start_stream().unwrap();
            (
                user.message_id,
                draft,
                serde_json::to_value(&session.messages).unwrap(),
            )
        };
        let result = handle_remove_message(&context, id, true).await;
        let session = context.session_arc.lock().await;
        assert!(matches!(result, QueueCommandOutcome::Continue));
        assert_eq!(session.draft_message.as_ref().unwrap().message_id, draft);
        assert_eq!(session.runtime.state, SessionState::Generating);
        assert!(!session.abort_flag.load(Ordering::SeqCst));
        assert_eq!(serde_json::to_value(&session.messages).unwrap(), before);
    }

    #[tokio::test]
    async fn guarded_retry_rejects_changed_target_or_settings_before_truncation() {
        let context = context("guarded-retry-stale").await;
        let (message_id, revision) = {
            let session = context.session_arc.lock().await;
            (
                session.messages[1].message_id.clone(),
                String::from(session.settings_revision()),
            )
        };
        let (mut events, before) = {
            let mut session = context.session_arc.lock().await;
            session.add_message(ChatMessage::new("assistant".into(), "keep this".into()));
            (
                session.subscribe(),
                serde_json::to_value(&session.messages).unwrap(),
            )
        };
        for (expected_message_id, expected_settings_revision) in [
            ("wrong-id".into(), revision),
            (message_id, "stale-revision".into()),
        ] {
            let outcome = handle_retry_from_index(
                &context,
                ChatCommand::RetryFromIndex {
                    index: 1,
                    content: serde_json::json!("must not replace"),
                    attachments: vec![],
                    expected_message_id: Some(expected_message_id),
                    expected_settings_revision: Some(expected_settings_revision),
                },
            )
            .await;
            assert!(matches!(outcome, QueueCommandOutcome::Continue));
        }

        let session = context.session_arc.lock().await;
        assert_eq!(serde_json::to_value(&session.messages).unwrap(), before);
        assert!(session.runtime.recovery.is_some());
        assert!(session.recovery_budget.is_some());
        let mut acknowledgements = 0;
        while let Ok(raw) = events.try_recv() {
            match serde_json::from_str::<EventEnvelope>(&raw).unwrap().event {
                ChatEvent::Ack {
                    client_request_id,
                    accepted,
                    ..
                } => {
                    assert_eq!(client_request_id, context.request_id);
                    assert!(!accepted);
                    acknowledgements += 1;
                }
                ChatEvent::MessagesTruncated {
                    ..
                } => panic!("rejected retry truncated history"),
                _ => {}
            }
        }
        assert_eq!(acknowledgements, 2);
    }

    #[tokio::test]
    async fn guarded_retry_acknowledges_only_after_replacing_message() {
        let context = context("guarded-retry-applied").await;
        let original_id = context.session_arc.lock().await.messages[1]
            .message_id
            .clone();
        let (mut events, retry) = {
            let mut session = context.session_arc.lock().await;
            session.set_runtime_state(SessionState::Generating, None);
            let command = ChatCommand::RetryFromIndex {
                index: 1,
                content: serde_json::json!("updated user message"),
                attachments: vec![],
                expected_message_id: Some(session.messages[1].message_id.clone()),
                expected_settings_revision: Some(String::from(session.settings_revision())),
            };
            (session.subscribe(), command)
        };
        handle_retry_from_index(&context, retry).await;

        let (mut truncated, mut appended, mut applied) = (false, false, false);
        while let Ok(raw) = events.try_recv() {
            match serde_json::from_str::<EventEnvelope>(&raw).unwrap().event {
                ChatEvent::MessagesTruncated {
                    from_index: 1,
                } => truncated = true,
                ChatEvent::MessageAdded {
                    message,
                    index: 1,
                } if message.role == "user" => {
                    assert!(truncated);
                    assert_eq!(message.content.content_text_only(), "updated user message");
                    assert_eq!(message.extra["history_edit_request_id"], context.request_id);
                    assert_ne!(message.message_id, original_id);
                    assert_eq!(message.extra["history_edit_root_id"], original_id);
                    appended = true;
                }
                ChatEvent::Ack {
                    client_request_id,
                    accepted,
                    result,
                } => {
                    assert_eq!(client_request_id, context.request_id);
                    assert!(accepted && appended && !applied);
                    assert_eq!(result, Some(serde_json::json!({"applied": true})));
                    applied = true;
                }
                _ => {}
            }
        }
        assert!(applied);
        let session = context.session_arc.lock().await;
        assert!(session.settings.lock().unwrap().turn_settings.is_none());
        let snapshot = serde_json::to_value(session.snapshot()).unwrap();
        assert_eq!(
            snapshot["messages"][1]["history_edit_request_id"],
            context.request_id
        );
    }

    #[tokio::test]
    async fn retry_archives_before_truncation_without_trailing_fallback() {
        for index in [2, 3] {
            let context = context(&format!("retry-recovery-{index}")).await;
            handle_retry_from_index(
                &context,
                ChatCommand::RetryFromIndex {
                    index,
                    content: serde_json::json!("new user"),
                    attachments: vec![],
                    expected_message_id: None,
                    expected_settings_revision: None,
                },
            )
            .await;
            let session = context.session_arc.lock().await;
            let user_index = session
                .messages
                .iter()
                .position(|m| m.content.content_text_only() == "new user")
                .unwrap();
            assert!(
                !session.messages[user_index + 1..]
                    .iter()
                    .any(|m| m.role == "error"),
                "fallback appeared after replacement user"
            );
            let errors: Vec<_> = session
                .messages
                .iter()
                .filter(|m| m.role == "error")
                .collect();
            assert_eq!(errors.len(), if index == 2 { 0 } else { 1 });
            if let Some(error) = errors.first() {
                assert_eq!(error.extra["recovery_record"]["state"], "cancelled");
                assert_eq!(
                    error.extra["recovery_record"]["terminal_reason"],
                    "superseded"
                );
            }
        }
    }

    #[tokio::test]
    async fn browser_decision_archives_before_appending_user() {
        let context = context("browser-archive-order").await;
        context.session_arc.lock().await.pending_browser_message = Some(PendingBrowserMessage {
            pending_message_id: "pending".into(),
            content: serde_json::json!("new user"),
            attachments: vec![],
            client_message_id: None,
            context_files: vec![],
            suppress_auto_enrichment: true,
            skill_activation: None,
        });
        let workspace = tempfile::tempdir().unwrap();
        *context
            .app
            .gcx
            .documents_state
            .workspace_folders
            .lock()
            .unwrap() = vec![workspace.path().to_path_buf()];
        crate::chat::install_test_send_caps(&context.app).await;
        park_test_browser_pin(&context, "pending").await;
        {
            let mut session = context.session_arc.lock().await;
            session.user_interrupt_flag.store(false, Ordering::SeqCst);
            session.set_planner_pause("test hold".into(), None);
        }
        let mut events = context.session_arc.lock().await.subscribe();
        handle_browser_context_decision(
            &context,
            "pending".into(),
            false,
            false,
            false,
            false,
            false,
            None,
            None,
            None,
        )
        .await;
        let mut order = Vec::new();
        while let Ok(raw) = events.try_recv() {
            let envelope: refact_chat_api::EventEnvelope = serde_json::from_str(&raw).unwrap();
            match envelope.event {
                ChatEvent::MessageAdded {
                    message, ..
                } if message.content.content_text_only() == "new user" => order.push("user"),
                ChatEvent::MessageUpdated {
                    message, ..
                } if message.role == "error" => order.push("error"),
                _ => {}
            }
        }
        assert_eq!(order, ["error", "user"]);
        let session = context.session_arc.lock().await;
        assert!(session.runtime.recovery.is_none());
        let error_index = session
            .messages
            .iter()
            .position(|m| m.role == "error")
            .unwrap();
        let user_index = session
            .messages
            .iter()
            .position(|m| m.content.content_text_only() == "new user")
            .unwrap();
        assert!(error_index < user_index);
        assert_eq!(
            session.messages[error_index].extra["recovery_record"]["state"],
            "cancelled"
        );
    }

    #[tokio::test]
    async fn accepted_user_archives_before_first_append() {
        let context = context("accept-recovery").await;
        crate::chat::install_test_send_caps(&context.app).await;
        context
            .session_arc
            .lock()
            .await
            .user_interrupt_flag
            .store(false, Ordering::SeqCst);
        admit_test_pin(&context).await;
        assert!(add_user_messages(&context, prepared()).await);
        let session = context.session_arc.lock().await;
        assert!(session.runtime.recovery.is_none());
        assert!(session.recovery_budget.is_none());
        let error_index = session
            .messages
            .iter()
            .position(|m| m.role == "error")
            .unwrap();
        let user_index = session
            .messages
            .iter()
            .position(|m| m.content.content_text_only() == "new user")
            .unwrap();
        assert!(error_index < user_index);
        assert_eq!(
            session.messages[error_index].extra["recovery_record"]["state"],
            "cancelled"
        );
    }

    #[tokio::test]
    async fn rejected_app_context_preserves_live_recovery_and_stamp() {
        let context = context("reject-recovery").await;
        let (before, budget) = {
            let session = context.session_arc.lock().await;
            (
                serde_json::to_value(&session.messages).unwrap(),
                session.recovery_budget.clone().unwrap(),
            )
        };
        handle_user_message(
            &context,
            serde_json::json!("new user"),
            vec![],
            vec![],
            true,
            None,
            vec!["missing-ticket".into()],
        )
        .await;
        let session = context.session_arc.lock().await;
        assert_eq!(
            session.runtime.recovery.as_ref().map(|r| r.state),
            Some(refact_core::recovery::RecoveryState::Waiting)
        );
        assert!(Arc::ptr_eq(
            session.recovery_budget.as_ref().unwrap(),
            &budget
        ));
        assert_eq!(serde_json::to_value(&session.messages).unwrap(), before);
    }

    #[serial_test::serial(trajectory_perf)]
    #[tokio::test]
    async fn pending_questions_do_not_gate_the_accepted_user_and_archived_recovery() {
        let context = context("reject-cancel-save-recovery").await;
        let question_id = pending_question_with_waiter(&context).await;
        crate::chat::install_test_send_caps(&context.app).await;
        context
            .session_arc
            .lock()
            .await
            .user_interrupt_flag
            .store(false, std::sync::atomic::Ordering::SeqCst);
        admit_test_pin(&context).await;
        let (prepared, _) = prepare_user_message(
            &context,
            serde_json::json!("new user"),
            vec![],
            vec![],
            true,
            None,
            vec![],
        )
        .await
        .unwrap();
        assert!(add_user_messages(&context, prepared).await);
        let session = context.session_arc.lock().await;
        assert!(session.runtime.recovery.is_none());
        assert!(session.recovery_budget.is_none());
        assert_eq!(
            session.pending_questions[0].status,
            PendingQuestionStatus::Pending
        );
        assert_eq!(context.app.attention().blocked_runs(&question_id), 1);
        let prior_error = session.messages.iter().find(|m| m.role == "error").unwrap();
        assert_eq!(prior_error.extra["recovery_record"]["state"], "cancelled");
        assert!(session
            .messages
            .iter()
            .any(|m| m.content.content_text_only() == "new user"));
        assert_ne!(session.runtime.state, SessionState::Error);
    }

    #[tokio::test]
    #[serial_test::serial(coordination_metrics, runtime_settings)]
    async fn invalid_project_recovery_file_does_not_fail_regenerate() {
        use crate::chat::generation_retry_tests::{generation_fixture, serve_statuses};
        use refact_core::recovery::RecoveryPolicySource;

        crate::runtime_settings::reset_for_test();
        let project = tempfile::tempdir().unwrap();
        let path = crate::runtime_settings::project_coordination_path(project.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "recovery_max_retries: 101\n").unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (app, session_arc) = generation_fixture(listener.local_addr().unwrap()).await;
        let root = dunce::canonicalize(project.path()).unwrap();
        *app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
        crate::yaml_configs::customization_registry::tests::commit_project_registry(
            &app.gcx, &root,
        )
        .await;
        let caps = app
            .gcx
            .published_chat_caps
            .load_full()
            .unwrap()
            .caps
            .clone();
        crate::global_context::tests::install_stamped_caps(&app.gcx, caps, 0).await;
        let answer = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Answered\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let (hits, provider) = serve_statuses(listener, vec![(200, None, answer); 3]).await;
        let _provider = tokio_util::task::AbortOnDropHandle::new(provider);
        {
            let mut session = session_arc.lock().await;
            session.thread.recovery_policy = None;
            session.work_project_root = Some(project.path().to_path_buf());
        }
        let notices = |session: &ChatSession| {
            session
                .messages
                .iter()
                .filter(|message| {
                    message
                        .extra
                        .get("event")
                        .and_then(|event| event.get("source"))
                        == Some(&serde_json::json!("chat.recovery_settings"))
                })
                .cloned()
                .collect::<Vec<_>>()
        };
        let turn = |id: &'static str, prompt: Option<&'static str>| {
            let (app, session_arc) = (app.clone(), session_arc.clone());
            async move {
                if let Some(prompt) = prompt {
                    let message = ChatMessage::new("user".into(), prompt.into());
                    session_arc.lock().await.add_message(message);
                }
                let request = CommandRequest {
                    author: None,
                    client_request_id: id.into(),
                    priority: false,
                    native_approval_guard: None,
                    supervision_guard: None,
                    command: ChatCommand::Regenerate {},
                };
                let turn = handle_queue_command(app, session_arc, request);
                tokio::time::timeout(std::time::Duration::from_secs(10), Box::pin(turn))
                    .await
                    .expect("the turn must finish");
            }
        };

        turn("invalid-project-file", None).await;
        {
            let session = session_arc.lock().await;
            assert_eq!(
                hits.load(Ordering::SeqCst),
                1,
                "{:?}",
                session.runtime.error
            );
            assert_eq!(session.runtime.error, None);
            assert_eq!(session.recovery_policy_source, RecoveryPolicySource::Global);
            assert_eq!(session.messages.last().unwrap().role, "assistant");
            let notices = notices(&session);
            assert_eq!(notices.len(), 1);
            let text = notices[0].content.content_text_only();
            assert!(
                text.contains("recovery_max_retries") && text.contains("global"),
                "{text}"
            );
            assert!(refact_chat_api::diagnostics::is_never_model_visible(
                &notices[0]
            ));
        }

        std::fs::write(&path, "recovery_auto_retry_enabled: false\n").unwrap();
        turn("valid-project-file", Some("again")).await;
        {
            let session = session_arc.lock().await;
            assert_eq!(
                hits.load(Ordering::SeqCst),
                2,
                "{:?}",
                session.runtime.error
            );
            assert_eq!(
                session.recovery_policy_source,
                RecoveryPolicySource::Project
            );
            assert_eq!(notices(&session).len(), 1);
        }

        std::fs::write(&path, "recovery_auto_retry_enabled: maybe\n").unwrap();
        turn("invalid-again", Some("once more")).await;
        let session = session_arc.lock().await;
        assert_eq!(
            hits.load(Ordering::SeqCst),
            3,
            "{:?}",
            session.runtime.error
        );
        assert_eq!(
            session.recovery_policy_source,
            RecoveryPolicySource::Project
        );
        let notices = notices(&session);
        assert_eq!(notices.len(), 2);
        let text = notices[1].content.content_text_only();
        assert!(text.contains("last valid"), "{text}");
        drop(session);
        crate::runtime_settings::reset_for_test();
    }
}

#[cfg(test)]
mod anchor_lock_tests {
    use super::*;
    use crate::chat::collaboration::history::{self, test_locks, BRANCH_ALTERNATIVE, LOCKED_CODE};

    fn row(id: &str, role: &str, text: &str) -> ChatMessage {
        ChatMessage {
            message_id: id.into(),
            ..ChatMessage::new(role.into(), text.into())
        }
    }

    fn rows() -> Vec<ChatMessage> {
        vec![
            row("sys", "system", "test system"),
            row("u1", "user", "first"),
            row("a1", "assistant", "answer"),
            row("u2", "user", "second"),
            row("a2", "assistant", "second answer"),
        ]
    }

    async fn context(name: &str, locked: &[&str]) -> (QueueCommandContext, String) {
        let chat_id = format!("{name}-{}", uuid::Uuid::new_v4());
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let mut session = ChatSession::new(chat_id.clone());
        session.thread.mode = "chat".into();
        session.thread.include_project_info = false;
        session.thread.auto_enrichment_enabled = Some(false);
        for message in rows() {
            session.add_message(message);
        }
        // An accepted edit stops before generation.
        session.user_interrupt_flag.store(true, Ordering::SeqCst);
        test_locks::set(&chat_id, locked.iter().copied());
        let session_arc = Arc::new(AMutex::new(session));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.clone(), session_arc.clone());
        (
            QueueCommandContext::for_test(app, session_arc, "anchor-edit"),
            chat_id,
        )
    }

    async fn history(context: &QueueCommandContext) -> serde_json::Value {
        serde_json::to_value(&context.session_arc.lock().await.messages).unwrap()
    }

    /// The refusal of the last command; panics if anything rewrote history first.
    fn refusal(events: &mut tokio::sync::broadcast::Receiver<Arc<String>>) -> serde_json::Value {
        let mut refused = None;
        while let Ok(raw) = events.try_recv() {
            match serde_json::from_str::<EventEnvelope>(&raw).unwrap().event {
                ChatEvent::Ack {
                    accepted: false,
                    result: Some(result),
                    ..
                } => refused = Some(result),
                ChatEvent::MessagesTruncated {
                    ..
                }
                | ChatEvent::MessageRemoved {
                    ..
                }
                | ChatEvent::MessageUpdated {
                    ..
                } => panic!("a refused edit changed history"),
                _ => {}
            }
        }
        refused.expect("the command was refused")
    }

    fn retry(index: usize, guard: Option<(&str, String)>) -> ChatCommand {
        ChatCommand::RetryFromIndex {
            index,
            content: serde_json::json!("retried"),
            attachments: vec![],
            expected_message_id: guard.as_ref().map(|(id, _)| id.to_string()),
            expected_settings_revision: guard.map(|(_, revision)| revision),
        }
    }

    #[tokio::test]
    async fn retry_from_an_older_message_is_refused_before_any_change() {
        let (context, _) = context("anchor-retry", &["a2"]).await;
        let (mut events, before, revision) = {
            let session = context.session_arc.lock().await;
            (
                session.subscribe(),
                serde_json::to_value(&session.messages).unwrap(),
                String::from(session.settings_revision()),
            )
        };
        for command in [retry(1, None), retry(1, Some(("u1", revision)))] {
            let outcome = handle_retry_from_index(&context, command).await;
            assert!(matches!(outcome, QueueCommandOutcome::Continue));
            let refused = refusal(&mut events);
            assert_eq!(refused["code"], LOCKED_CODE);
            assert_eq!(refused["message_id"], "a2");
            assert_eq!(refused["alternative"], BRANCH_ALTERNATIVE);
            assert!(refused["error"]
                .as_str()
                .unwrap()
                .contains("Branch from here"));
        }
        let session = context.session_arc.lock().await;
        assert_eq!(serde_json::to_value(&session.messages).unwrap(), before);
        assert!(session.settings.lock().unwrap().turn_settings.is_none());
    }

    #[tokio::test]
    async fn retry_after_the_anchor_still_rewinds() {
        let (context, _) = context("anchor-retry-later", &["a1"]).await;
        handle_retry_from_index(&context, retry(3, None)).await;
        let session = context.session_arc.lock().await;
        let ids: Vec<_> = session
            .messages
            .iter()
            .map(|m| m.message_id.as_str())
            .collect();
        assert_eq!(&ids[..3], ["sys", "u1", "a1"]);
        assert_eq!(session.messages.len(), 4);
        assert_eq!(session.messages[3].content.content_text_only(), "retried");
    }

    #[tokio::test]
    async fn edits_and_removals_keep_locked_rows_and_allow_unrelated_changes() {
        let (context, _) = context("anchor-edit", &["a1"]).await;
        let mut events = context.session_arc.lock().await.subscribe();
        let before = history(&context).await;
        let text = || serde_json::json!("rewritten");
        let mut refused = |outcome: QueueCommandOutcome, action: &str| {
            assert!(matches!(outcome, QueueCommandOutcome::Continue));
            let refused = refusal(&mut events);
            assert_eq!(refused["message_id"], "a1");
            assert!(
                refused["error"].as_str().unwrap().contains(action),
                "{refused}"
            );
        };
        refused(
            handle_update_message(&context, "a1".into(), text(), vec![], false).await,
            "edited",
        );
        refused(
            handle_update_message(&context, "u1".into(), text(), vec![], true).await,
            "rewinding",
        );
        refused(
            handle_remove_message(&context, "a1".into(), false).await,
            "deleted",
        );
        refused(
            handle_remove_message(&context, "u1".into(), true).await,
            "rewinding",
        );
        assert_eq!(history(&context).await, before);

        assert!(matches!(
            handle_update_message(&context, "u2".into(), text(), vec![], false).await,
            QueueCommandOutcome::Finished
        ));
        assert!(matches!(
            handle_remove_message(&context, "a2".into(), false).await,
            QueueCommandOutcome::Finished
        ));
        let session = context.session_arc.lock().await;
        let ids: Vec<_> = session
            .messages
            .iter()
            .map(|m| m.message_id.as_str())
            .collect();
        assert_eq!(ids, ["sys", "u1", "a1", "u2"]);
        assert_eq!(session.messages[2].content.content_text_only(), "answer");
        assert_eq!(session.messages[3].content.content_text_only(), "rewritten");
    }

    #[tokio::test]
    async fn chat_patch_of_a_locked_message_is_refused_and_shown() {
        let (context, _) = context("anchor-patch", &["a1"]).await;
        let before = history(&context).await;
        let patch = refact_chat_api::QueuedPatch {
            ops: vec![serde_json::json!({"op":"edit","message_id":"a1","text":"rewritten"})],
            prefix: String::new(),
            tail: 0,
            turn_at_ms: 0,
            boundary: None,
            items: String::new(),
        };
        let outcome = handle_patch_messages(&context, patch).await;
        assert!(matches!(outcome, QueueCommandOutcome::Continue));
        let session = context.session_arc.lock().await;
        assert_eq!(
            serde_json::to_value(&session.messages[..5]).unwrap(),
            before
        );
        let notice = session.messages.last().unwrap().content.content_text_only();
        assert!(
            notice.contains("chat.patch was not applied") && notice.contains("Message a1"),
            "{notice}"
        );
    }

    #[tokio::test]
    async fn an_unreadable_store_refuses_destructive_edits() {
        let (context, chat_id) = context("anchor-store-down", &[]).await;
        test_locks::fail(&chat_id, "store offline");
        let mut events = context.session_arc.lock().await.subscribe();
        let before = history(&context).await;
        let outcome = handle_remove_message(&context, "a2".into(), false).await;
        assert!(matches!(outcome, QueueCommandOutcome::Continue));
        let refused = refusal(&mut events);
        assert!(refused["error"].as_str().unwrap().contains("store offline"));
        assert_eq!(history(&context).await, before);
    }

    #[tokio::test]
    async fn a_first_reply_holding_the_guard_wins_over_a_concurrent_rewind() {
        let (context, chat_id) = context("anchor-race-reply", &[]).await;
        let before = history(&context).await;
        let store = history::guard(&chat_id).await;
        let mut rewind = Box::pin(handle_retry_from_index(&context, retry(1, None)));
        assert!(futures::poll!(&mut rewind).is_pending());
        assert_eq!(
            history(&context).await,
            before,
            "the rewind waits for the reply"
        );
        test_locks::set(&chat_id, ["a1"]);
        drop(store);
        assert!(matches!(rewind.await, QueueCommandOutcome::Continue));
        assert_eq!(history(&context).await, before);
    }

    #[tokio::test]
    async fn an_edit_that_wins_makes_the_first_reply_stale() {
        let (context, chat_id) = context("anchor-race-edit", &[]).await;
        assert!(matches!(
            handle_remove_message(&context, "a2".into(), false).await,
            QueueCommandOutcome::Finished
        ));
        let _store = history::guard(&chat_id).await;
        let error = history::validate_anchor(&context.app, &chat_id, "a2")
            .await
            .unwrap_err();
        assert!(error.is_stale(), "{error}");
    }

    #[tokio::test]
    async fn branching_from_a_locked_message_stays_available() {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        gcx.documents_state
            .workspace_folders
            .lock()
            .unwrap()
            .push(dir.path().to_path_buf());
        let app = AppState::from_gcx(gcx).await;
        let source_id = format!("anchor-branch-source-{}", uuid::Uuid::new_v4());
        let destination_id = format!("anchor-branch-destination-{}", uuid::Uuid::new_v4());
        test_locks::set(&source_id, ["a1"]);
        test_locks::set(&destination_id, Vec::<String>::new());
        let source = Arc::new(AMutex::new(ChatSession::new(source_id.clone())));
        for message in rows() {
            source.lock().await.add_message(message);
        }
        let destination = Arc::new(AMutex::new(ChatSession::new(destination_id.clone())));
        {
            let mut sessions = app.chat.sessions.write().await;
            sessions.insert(source_id.clone(), source.clone());
            sessions.insert(destination_id.clone(), destination.clone());
        }
        let before = serde_json::to_value(&source.lock().await.messages).unwrap();
        let context = QueueCommandContext::for_test(app, destination.clone(), "anchor-branch");
        let outcome = handle_branch_from_chat(&context, source_id, "a1".into(), None).await;
        assert!(matches!(outcome, QueueCommandOutcome::Finished));
        let copied: Vec<_> = destination
            .lock()
            .await
            .messages
            .iter()
            .map(|m| m.content.content_text_only())
            .collect();
        assert_eq!(&copied[..3], ["test system", "first", "answer"]);
        assert_eq!(
            serde_json::to_value(&source.lock().await.messages).unwrap(),
            before
        );
    }
}

#[cfg(test)]
mod voice_answer_tests {
    use super::*;

    #[tokio::test]
    async fn a_spoken_answer_never_resumes_a_chat_that_needs_another_decision() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let response: refact_chat_api::QuestionResponse =
            serde_json::from_value(serde_json::json!({
                "answers": [{"id": "area", "disposition": "custom", "answer": "the engine"}],
                "overall_comments": ""
            }))
            .unwrap();
        let pause: PauseReason = serde_json::from_value(serde_json::json!({
            "type": "confirmation", "tool_name": "shell", "command": "shell", "rule": "ask",
            "tool_call_id": "run", "integr_config_path": null
        }))
        .unwrap();
        for (state, confirming, asked_at_ms) in [
            (SessionState::Paused, true, 5),
            (SessionState::WaitingUserInput, true, 5),
            (SessionState::WaitingUserInput, false, 6),
        ] {
            let mut chat = ChatSession::new(uuid::Uuid::new_v4().to_string());
            chat.register_pending_questions(
                serde_json::from_value(serde_json::json!({
                    "tool_call_id": "ask", "asked_at_ms": 5, "status": "pending",
                    "questions": [{"id": "area", "type": "free_text", "text": "Which part?"}]
                }))
                .unwrap(),
            )
            .unwrap();
            chat.runtime.state = state;
            if confirming {
                chat.runtime.pause_reasons.push(pause.clone());
            }
            let session = Arc::new(AMutex::new(chat));
            let mut events = session.lock().await.subscribe();
            let context =
                QueueCommandContext::for_test(app.clone(), session.clone(), "voice-answer:1");
            let outcome = handle_answer_questions(
                &context,
                "ask".into(),
                Vec::new(),
                Some(asked_at_ms),
                Some(response.clone()),
            )
            .await;
            assert!(matches!(outcome, QueueCommandOutcome::Continue));
            let chat = session.lock().await;
            assert_eq!(
                chat.pending_questions[0].status,
                PendingQuestionStatus::Pending
            );
            assert_eq!(chat.runtime.pause_reasons.len(), usize::from(confirming));
            assert_eq!(chat.runtime.state, state);
            assert!(!chat.messages.iter().any(|message| message.role == "user"));
            let mut refused = false;
            while let Ok(raw) = events.try_recv() {
                let event = serde_json::from_str::<EventEnvelope>(&raw).unwrap().event;
                refused |= matches!(event,
                    ChatEvent::Ack { client_request_id, accepted: false, .. }
                        if client_request_id == "voice-answer:1");
            }
            assert!(refused, "{state:?}");
        }
    }

    #[tokio::test]
    async fn only_an_accepted_answer_takes_over_the_turn_a_voice_request_started() {
        let workspace = tempfile::tempdir().unwrap();
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        *app.gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![workspace.path().to_path_buf()];
        crate::chat::install_test_send_caps(&app).await;
        let chat_id = uuid::Uuid::new_v4().to_string();
        let mut chat = ChatSession::new(chat_id.clone());
        chat.thread.mode = "chat".into();
        chat.thread.include_project_info = false;
        chat.thread.auto_enrichment_enabled = Some(false);
        chat.add_message(ChatMessage::new("system".into(), "test system".into()));
        let send = serde_json::json!({
            "type": "user_message", "content": "Research", "client_message_id": "voice-request"
        });
        latch_turn_origin(&mut chat, &crate::chat::test_command_request("send", send));
        chat.runtime.state = SessionState::Paused;
        chat.runtime.pause_reasons.push(
            serde_json::from_value(serde_json::json!({
                "type": "confirmation", "tool_name": "shell", "command": "shell", "rule": "ask",
                "tool_call_id": "run", "integr_config_path": null
            }))
            .unwrap(),
        );
        let session = Arc::new(AMutex::new(chat));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id, session.clone());
        let asked = |tool_call_id: &str| {
            serde_json::from_value(serde_json::json!({
                "tool_call_id": tool_call_id, "asked_at_ms": 5, "status": "pending",
                "questions": [{"id": "area", "type": "free_text", "text": "Which part?"}]
            }))
            .unwrap()
        };
        let spoken = serde_json::json!({
            "type": "submit_question_response", "tool_call_id": "ask", "asked_at_ms": 5,
            "response": {
                "answers": [{"id": "area", "disposition": "custom", "answer": "the engine"}],
                "overall_comments": ""
            }
        });
        let typed = serde_json::json!({
            "type": "answer_questions", "tool_call_id": "ask", "answers": []
        });
        let dispatch = |request_id: &str, command: serde_json::Value| {
            Box::pin(handle_queue_command(
                app.clone(),
                session.clone(),
                crate::chat::test_command_request(request_id, command),
            ))
        };
        for (request_id, command) in [
            ("voice-answer:stale", spoken.clone()),
            ("stale-answer", typed.clone()),
            ("attention-timeout:gone", typed),
        ] {
            assert!(
                matches!(
                    dispatch(request_id, command).await,
                    QueueCommandOutcome::Continue
                ),
                "{request_id}"
            );
        }
        {
            let mut chat = session.lock().await;
            assert!(!chat.messages.iter().any(|message| message.role == "user"));
            chat.register_pending_questions(asked("ask")).unwrap();
            assert_eq!(chat.question_origin("ask"), Some("voice-request"));
            let snapshot = serde_json::to_value(chat.snapshot()).unwrap();
            assert_eq!(
                snapshot["pending_questions"][0]["turn_client"],
                "voice-request"
            );
            chat.runtime.pause_reasons.clear();
            chat.runtime.state = SessionState::WaitingUserInput;
            chat.user_interrupt_flag.store(true, Ordering::SeqCst);
        }
        dispatch("voice-answer:1", spoken).await;
        let mut chat = session.lock().await;
        assert_eq!(
            chat.pending_questions[0].status,
            PendingQuestionStatus::Answered
        );
        assert!(chat.messages.iter().any(|message| message.role == "user"
            && message.extra[CLIENT_MESSAGE_ID_EXTRA_KEY] == "voice-answer:1"));
        chat.register_pending_questions(asked("next")).unwrap();
        assert_eq!(chat.question_origin("next"), Some("voice-answer:1"));
        assert_eq!(chat.question_origin("ask"), Some("voice-request"));
    }
}
