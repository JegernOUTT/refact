use std::sync::Arc;
use tokio::sync::Mutex;
use crate::app_state::AppState;
use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::ChatToolCall;
use crate::chat::types::ThreadParams;
use refact_work_core::{ApprovalDecision, PendingApproval};

#[path = "approval_user.rs"]
mod user;
pub(crate) use user::{
    answer_from_user, apply_user_answer, is_user_approval, may_be_answered, question_text,
};

#[cfg(test)]
#[path = "approval_routing_tests.rs"]
mod routing_tests;

#[cfg(test)]
tokio::task_local! {
    static BEFORE_PARENT_APPROVAL_NOTICE: (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
    static BEFORE_APPROVAL_SETTLEMENT: (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
}

/// Approval requests that are waiting for nothing but their decision. A test that stops polling
/// a request must wait for this point: stopped earlier, the request could keep a lock (or a
/// queued claim on one) that the test's next step needs, and hang it.
#[cfg(any(test, feature = "test-support"))]
static AWAITING_DECISION: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Whether the approval request `request_id` is waiting for nothing but its decision right now
/// (test mode only).
#[cfg(any(test, feature = "test-support"))]
pub fn awaiting_decision(request_id: &str) -> bool {
    AWAITING_DECISION
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .any(|id| id == request_id)
}

/// Lists its request in [`awaiting_decision`] while it lives (test mode only). The decision wait
/// creates it when it starts and drops it when the wait settles or the request is dropped.
#[cfg(any(test, feature = "test-support"))]
struct AwaitingDecision(Option<String>);

#[cfg(any(test, feature = "test-support"))]
impl AwaitingDecision {
    fn mark(request_id: &str) -> Self {
        Self(crate::test_mode::active().then(|| {
            AWAITING_DECISION
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(request_id.to_owned());
            request_id.to_owned()
        }))
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for AwaitingDecision {
    fn drop(&mut self) {
        let Some(request_id) = self.0.take() else {
            return;
        };
        let mut awaiting = AWAITING_DECISION
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(index) = awaiting.iter().position(|id| *id == request_id) {
            awaiting.swap_remove(index);
        }
    }
}

struct PendingApprovalGuard {
    app: AppState,
    asker: String,
    parent: String,
    generation: u64,
    request_id: String,
    question_id: String,
    execution: Option<Arc<super::execution::RunExecution>>,
    abort: Option<Arc<std::sync::atomic::AtomicBool>>,
    abort_token: tokio_util::sync::CancellationToken,
}

impl Drop for PendingApprovalGuard {
    fn drop(&mut self) {
        let _ = self.app.agent_approvals.cancel(
            &self.parent,
            self.generation,
            &self.request_id,
            now_ms(),
        );
        let _ = self
            .app
            .questions()
            .cancel(&self.question_id, &self.asker, chrono::Utc::now());
        user::stop_asking(&self.app, &self.parent, &self.request_id);
        if let Some(execution) = &self.execution {
            execution.cancel();
        }
        if let Some(abort) = &self.abort {
            abort.store(true, std::sync::atomic::Ordering::Relaxed);
            self.abort_token.cancel();
        }
    }
}

/// Mirror an approval decision onto its tracked `PermissionEscalation`
/// question. The decision itself still belongs to the approval registry; this
/// only settles the question that tracks it, exactly once.
fn settle_escalation_question(
    app: &AppState,
    request_id: &str,
    asker: &str,
    answerer: &str,
    decision: ApprovalDecision,
) {
    let now = chrono::Utc::now();
    let questions = app.questions();
    let _ = match decision {
        ApprovalDecision::Approved => questions.answer(request_id, answerer, "approve".into(), now),
        ApprovalDecision::Rejected => questions.reject(request_id, answerer, now),
        ApprovalDecision::Cancelled => questions.cancel(request_id, asker, now),
        ApprovalDecision::Expired => {
            questions.expire(now);
            return;
        }
    };
}

pub fn now_ms() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}

pub async fn dangerous_confirmation_enabled(app: &AppState, chat_id: &str) -> bool {
    let mut current = chat_id.to_string();
    let mut visited = std::collections::HashSet::new();
    let max_depth = crate::runtime_settings::current()
        .coordination
        .max_subchat_depth;
    while visited.len() < max_depth && visited.insert(current.clone()) {
        let Some(owner) = app.chat.sessions.committed_session(&current) else {
            return false;
        };
        let thread = {
            let session = owner.lock().await;
            if session.closed
                || !session.thread.auto_approve_dangerous_commands
                || !app.chat.sessions.is_committed_owner(&current, &owner)
            {
                return false;
            }
            session.thread.clone()
        };
        let agent_id = app.agents.find_agent_id_by_child_chat_id(&current).await;
        if !app.chat.sessions.is_committed_owner(&current, &owner) {
            return false;
        }
        if let Some(agent_id) = agent_id {
            let Ok(target) = super::approval_target::ApprovalTarget::resolve(app, &agent_id).await
            else {
                return false;
            };
            let Some(config) = app.agent_executions.saved_config(&agent_id) else {
                return false;
            };
            if app.agent_executions.get(&current).is_none_or(|run| {
                run.is_cancelled() || run.state() == super::execution::ExecutionState::Gone
            }) || app
                .agents
                .abort_flag(&agent_id)
                .await
                .is_none_or(|abort| abort.load(std::sync::atomic::Ordering::Relaxed))
                || !config.stateful
                || !config.auto_approve_dangerous_commands
                || matches!(
                    config.tools,
                    crate::subchat::ToolsPolicy::All
                        | crate::subchat::ToolsPolicy::Supervised { .. }
                )
                || config.chat_id.as_deref() != Some(current.as_str())
                || config.parent_id.as_deref() != Some(target.parent_id.as_str())
                || thread.parent_id != config.parent_id
                || thread.root_chat_id != config.root_chat_id
            {
                return false;
            }
            current = target.parent_id;
        } else if thread
            .task_meta
            .as_ref()
            .is_some_and(|meta| matches!(meta.role.as_str(), "agent" | "agents"))
        {
            let Ok(target) =
                super::approval_target::ApprovalTarget::resolve(app, &format!("board:{current}"))
                    .await
            else {
                return false;
            };
            if thread.parent_id.as_deref() != Some(target.parent_id.as_str()) {
                return false;
            }
            current = target.parent_id;
        } else {
            return !matches!(
                thread.link_type.as_deref(),
                Some("subagent" | "delegate" | "task_agent")
            );
        }
    }
    false
}

pub async fn request(
    app: &AppState,
    ccx: &Arc<Mutex<AtCommandsContext>>,
    call: &ChatToolCall,
    reason: &str,
) -> Result<bool, String> {
    request_with_parking(app, ccx, call, reason, true).await
}

/// The error of an approval that ended without a decision: its run, chat or engine stopped.
pub(crate) const APPROVAL_CANCELLED: &str = "approval cancelled";

/// Whether `error` is [`APPROVAL_CANCELLED`], alone or followed by `: ` and who stopped it (as
/// the thread runner reports a stopped run).
pub(crate) fn is_approval_cancelled(error: &str) -> bool {
    error
        .strip_prefix(APPROVAL_CANCELLED)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(": "))
}

/// Approval for a call made inside a discussion-thread run (a collaboration fork).
///
/// `None` unless `ccx` belongs to a fork. A fork's approval goes only to its thread (the
/// requester, or a member who takes it over) and answers this one call. It never falls back to a
/// parent, a user chat or a chat-wide or run-wide permit. A cancelled execution or engine
/// shutdown ends it as [`APPROVAL_CANCELLED`] and a fork that is no longer live is refused:
/// nothing is approved either way.
pub(crate) async fn thread_fork_approval(
    app: &AppState,
    ccx: &Arc<Mutex<AtCommandsContext>>,
    call: &ChatToolCall,
    reason: &str,
) -> Option<Result<bool, String>> {
    let (chat_id, cancellation) = {
        let context = ccx.lock().await;
        (
            context.chat_id.clone(),
            context.execution_cancellation.clone(),
        )
    };
    if !crate::chat::collaboration::runner::is_fork(&chat_id) {
        return None;
    }
    let stopped = || cancellation.is_cancelled() || app.gcx.shutdown.is_cancelled();
    if stopped() {
        return Some(Err(APPROVAL_CANCELLED.into()));
    }
    let asked = async {
        #[cfg(test)]
        if let Ok(stub) = THREAD_APPROVAL_STUB.try_with(Clone::clone) {
            return stub.ask(&chat_id, call, reason).await;
        }
        crate::chat::collaboration::runner::thread_approval(app, ccx, call, reason).await
    };
    let answer = tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(APPROVAL_CANCELLED.to_string()),
        _ = app.gcx.shutdown.cancelled() => Err(APPROVAL_CANCELLED.to_string()),
        answer = asked => answer.unwrap_or_else(|| {
            tracing::warn!(chat_id = %chat_id, call_id = %call.id, "thread run is no longer live; approval refused");
            Err(APPROVAL_CANCELLED.to_string())
        }),
    };
    // A decision that raced the run's own stop does not let the call through.
    Some(if stopped() {
        Err(APPROVAL_CANCELLED.into())
    } else {
        answer
    })
}

// Stands in for the thread runner's answer in routing tests; the fork check stays real.
#[cfg(test)]
tokio::task_local! {
    pub(crate) static THREAD_APPROVAL_STUB: Arc<ThreadApprovalStub>;
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct ThreadApprovalStub {
    /// `(chat_id, call_id, reason)` of every request that reached the thread.
    pub(crate) asked: std::sync::Mutex<Vec<(String, String, String)>>,
    /// Requests dropped before their answer, as a cancelled caller drops them.
    pub(crate) abandoned: std::sync::atomic::AtomicUsize,
    pub(crate) entered: tokio::sync::Notify,
    answer: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<Option<Result<bool, String>>>>>,
}

#[cfg(test)]
impl ThreadApprovalStub {
    /// A thread that answers `answer` at once.
    pub(crate) fn answering(answer: Option<Result<bool, String>>) -> Arc<Self> {
        let (sender, stub) = Self::waiting();
        let _ = sender.send(answer);
        stub
    }

    /// A thread that answers when the returned sender does.
    pub(crate) fn waiting() -> (
        tokio::sync::oneshot::Sender<Option<Result<bool, String>>>,
        Arc<Self>,
    ) {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let stub = Self {
            answer: std::sync::Mutex::new(Some(receiver)),
            ..Default::default()
        };
        (sender, Arc::new(stub))
    }

    pub(crate) fn asked(&self) -> Vec<(String, String, String)> {
        self.asked.lock().unwrap().clone()
    }

    async fn ask(
        &self,
        chat_id: &str,
        call: &ChatToolCall,
        reason: &str,
    ) -> Option<Result<bool, String>> {
        struct Waiting<'a>(&'a ThreadApprovalStub, bool);
        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                if !self.1 {
                    self.0
                        .abandoned
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            }
        }
        self.asked
            .lock()
            .unwrap()
            .push((chat_id.into(), call.id.clone(), reason.into()));
        let mut waiting = Waiting(self, false);
        self.entered.notify_one();
        let receiver = self.answer.lock().unwrap().take();
        let answer = match receiver {
            Some(receiver) => receiver.await.unwrap_or(None),
            None => None,
        };
        waiting.1 = true;
        answer
    }
}

/// `park=false` is for requests raised inside a running tool (a nested Python call):
/// that tool holds an operation on the execution, so parking would wait on itself.
pub async fn request_with_parking(
    app: &AppState,
    ccx: &Arc<Mutex<AtCommandsContext>>,
    call: &ChatToolCall,
    reason: &str,
    park: bool,
) -> Result<bool, String> {
    // A discussion-thread run has no parent to ask: its approvals belong to the thread.
    if let Some(answer) = thread_fork_approval(app, ccx, call, reason).await {
        return answer;
    }
    let target = super::approval_target::ApprovalTarget::from_context(app, ccx).await?;
    let (abort, abort_token, child_worktree) = {
        let context = ccx.lock().await;
        (
            context.abort_flag.clone(),
            context.execution_cancellation.clone(),
            context.execution_scope_worktree(),
        )
    };
    let agent_id = target.work_id.clone();
    let child_chat_id = target.chat_id.clone();
    let child_session = app
        .chat
        .sessions
        .committed_session(&child_chat_id)
        .ok_or("child session unavailable for approval")?;
    let parent_session = app
        .chat
        .sessions
        .committed_session(&target.parent_id)
        .ok_or("parent session unavailable for approval")?;
    let parent_run = app.agents.live_delivery_parent_run(&target.parent_id).await;
    let mandatory_human = crate::chat::tools::requires_actual_human_approval(reason);
    let cold_thread = {
        let parent = parent_session.lock().await;
        (!mandatory_human
            && parent.tool_catalog.is_none()
            && parent
                .thread
                .frozen_request_prefix
                .as_ref()
                .is_some_and(|prefix| prefix.code_mode))
        .then(|| parent.thread.clone())
    };
    let resolved = if let Some(thread) = &cold_thread {
        let model = (!thread.model.is_empty()).then_some(thread.model.as_str());
        Some(crate::tools::tools_list::chat_execution_catalog(app, thread, model).await)
    } else {
        None
    };
    let (parent_thread, escalate) = {
        let parent = parent_session.lock().await;
        if parent.closed
            || !app
                .chat
                .sessions
                .is_committed_owner(&target.parent_id, &parent_session)
        {
            return Err("parent session changed before approval".into());
        }
        let resolved = resolved.as_deref().filter(|_| {
            cold_thread.as_ref().is_some_and(|thread| {
                crate::tools::tools_list::same_provider_thread(&parent.thread, thread)
            })
        });
        (
            parent.thread.clone(),
            mandatory_human || !user::parent_can_answer_with_catalog(&parent, resolved),
        )
    };
    let request_id = uuid::Uuid::new_v4().to_string();
    let args = serde_json::from_str(&call.function.arguments)
        .map_err(|e| format!("invalid tool arguments: {e}"))?;
    let created = now_ms();
    let execution = super::command_approval::prepare(ccx, call, reason).await?;
    if ccx.lock().await.approved_executions.contains_key(&call.id) {
        return Err("command approval already exists for this tool call".into());
    }
    let pending = PendingApproval {
        id: request_id.clone(),
        child_work_id: agent_id.clone(),
        parent_chat_id: target.parent_id.clone(),
        run_generation: target.generation,
        tool_call_id: call.id.clone(),
        tool_name: call.function.name.clone(),
        args,
        requires_human: mandatory_human,
        digest: child_worktree
            .as_ref()
            .map(|worktree| worktree.root.to_string_lossy().into_owned()),
        created_at: created,
        expires_at: created.saturating_add(
            refact_work_core::coordination_settings()
                .approval_timeout_secs
                .saturating_mul(1000),
        ),
        execution,
    };
    let instructions = if pending.requires_human {
        "This operation requires exact human approval. Parent model policy or automatic approval cannot authorize it. Waiting for the user; nothing has been approved.".to_string()
    } else if escalate {
        "Escalated to the user because the parent session cannot answer: agent_approval is absent from its effective tool list. Waiting for user approval; nothing has been approved.".to_string()
    } else {
        format!("Use agent_approval with request_id {request_id} and action approve or reject.")
    };
    let mut route = crate::chat::alias::background_route(
        app,
        "approval_request",
        (Some(&child_chat_id), Some(&agent_id)),
        (Some(&target.parent_id), None),
    )
    .await;
    let mut child = target.title.clone();
    if let Some(route) = &mut route {
        route.question_id = Some(request_id.clone());
        child.push_str(&format!(
            " ({}, chat_id {})",
            route.from.alias, route.from.chat_id
        ));
    }
    let notice = crate::chat::internal_roles::event(
        crate::chat::internal_roles::EventSubkind::SystemNotice, crate::agents::push::NOTICE_APPROVAL,
        serde_json::json!({"agent_id":agent_id,"request_id":request_id,"tool_call_id":call.id}),
        format!("Child {} needs command approval (request {}): {} {}\nExecution binding: {}\nReason: {}\n{}", child, request_id, pending.tool_name, pending.args, serde_json::to_string(&pending.execution).map_err(|_| "approval binding serialization failed")?, reason, instructions),
    );
    if let Some(execution) = &pending.execution {
        let caps = crate::global_context::try_load_caps_quickly_if_not_present(app.gcx.clone(), 0)
            .await
            .map_err(|e| e.message)?;
        let model = crate::caps::resolve_chat_model(caps, &parent_thread.model)?;
        crate::agents::launch_spec::clear_model_paths(
            &app.gcx,
            &model.base,
            [std::path::Path::new(&execution.cwd)],
        )
        .map_err(|e| e.to_string())?;
    }
    app.agent_approvals
        .register(pending.clone(), created)
        .map_err(|e| format!("approval registration: {e:?}"))?;
    let execution = app.agent_executions.get(&child_chat_id);
    let mut pending_guard = PendingApprovalGuard {
        app: app.clone(),
        asker: agent_id.clone(),
        parent: target.parent_id.clone(),
        generation: pending.run_generation,
        request_id: request_id.clone(),
        question_id: request_id.clone(),
        execution: execution.clone(),
        abort: Some(abort.clone()),
        abort_token: abort_token.clone(),
    };
    if !escalate {
        app.questions()
            .ask(
                refact_chat_api::AskQuestion::new(
                    refact_chat_api::QuestionKind::PermissionEscalation,
                    &agent_id,
                    &target.parent_id,
                    format!("{}:{}", agent_id, call.id),
                    format!("{} {}", pending.tool_name, pending.args),
                )
                .with_id(&request_id)
                .with_options(Some(vec!["approve".into(), "reject".into()]))
                .with_expiry_secs(Some(
                    refact_work_core::coordination_settings().approval_timeout_secs,
                )),
                chrono::Utc::now(),
            )
            .map_err(|error| format!("approval question registration: {error}"))?;
    }
    let parked = match execution.as_ref().filter(|_| park) {
        Some(execution) => {
            execution.park().await.map_err(|e| e.to_string())?;
            true
        }
        None => false,
    };
    if !parked {
        pending_guard.execution = None;
        pending_guard.abort = None;
    }
    target.set_waiting(app, true).await?;
    user::show_waiting(app, &target, &child_session, escalate).await?;
    if escalate {
        pending_guard.question_id = user::ask(
            app,
            &pending,
            &parent_session,
            &agent_id,
            &target.title,
            reason,
        )
        .await?;
    }
    #[cfg(test)]
    if let Ok((entered, release)) = BEFORE_PARENT_APPROVAL_NOTICE.try_with(Clone::clone) {
        entered.notify_one();
        release.notified().await;
    }
    let mut delivery = refact_core::chat_types::PendingDelivery::new(
        vec![notice],
        refact_core::chat_types::PushMode::Append,
        crate::agents::push::NOTICE_APPROVAL.to_string(),
        !escalate,
    );
    delivery.route = route;
    let delivered = crate::chat::delivery::deliver_to_chat_with_expected_session(
        app.clone(),
        &target.parent_id,
        parent_session.clone(),
        parent_run.as_ref(),
        delivery,
    )
    .await;
    if let Err(error) = delivered {
        let _ = app.agent_approvals.cancel(
            &target.parent_id,
            pending.run_generation,
            &request_id,
            now_ms(),
        );
        return Err(error);
    }
    let decision = async {
        // From its first poll this future waits for nothing but the decision.
        #[cfg(any(test, feature = "test-support"))]
        let _awaiting = AwaitingDecision::mark(&request_id);
        if escalate {
            user::wait(app, &pending, &pending_guard.question_id).await?;
        }
        app.agent_approvals
            .wait(&request_id, now_ms())
            .await
            .map_err(|e| format!("approval wait: {e:?}"))
    };
    let waited = if parked {
        crate::questions::park_and_wait(app, &child_chat_id, &abort, decision).await
    } else {
        wait_unparked(app, execution.as_deref(), &abort_token, decision).await
    };
    let result = match waited {
        Ok(decision) => decision,
        Err(_) => {
            let _ = app.agent_approvals.cancel(
                &target.parent_id,
                pending.run_generation,
                &request_id,
                now_ms(),
            );
            Err("approval cancelled".to_string())
        }
    };
    if let Ok(decision) = &result {
        if !escalate {
            settle_escalation_question(app, &request_id, &agent_id, &target.parent_id, *decision);
        }
    }
    if abort.load(std::sync::atomic::Ordering::Relaxed)
        || app
            .runtime
            .shutdown_flag
            .load(std::sync::atomic::Ordering::Relaxed)
        || (!parked && execution.as_ref().is_some_and(|e| e.is_cancelled()))
    {
        if let Some(execution) = execution.as_ref().filter(|_| parked) {
            execution.cancel();
        }
        return Err("approval cancelled".into());
    }
    if let Some(execution) = execution.as_ref().filter(|_| parked) {
        tokio::select! {
            biased;
            _ = abort_token.cancelled() => { execution.cancel(); return Err("approval cancelled".into()); },
            _ = app.gcx.shutdown.cancelled() => { execution.cancel(); return Err("approval cancelled".into()); },
            result = execution.resume() => result.map_err(|error| error.to_string())?,
        }
    }
    let current = super::approval_target::ApprovalTarget::resolve(app, &agent_id).await?;
    let current_scope = ccx
        .lock()
        .await
        .execution_scope_worktree()
        .map(|worktree| worktree.root.to_string_lossy().into_owned());
    if current_scope != pending.digest {
        return Err("approval execution scope changed while awaiting decision".into());
    }
    current.check(&pending)?;
    if !app
        .chat
        .sessions
        .is_committed_owner(&child_chat_id, &child_session)
        || !app
            .chat
            .sessions
            .is_committed_owner(&target.parent_id, &parent_session)
    {
        return Err("approval session ownership changed while awaiting decision".into());
    }
    current.set_waiting(app, false).await?;
    if result? == ApprovalDecision::Approved {
        #[cfg(test)]
        if let Ok((entered, release)) = BEFORE_APPROVAL_SETTLEMENT.try_with(Clone::clone) {
            entered.notify_one();
            release.notified().await;
        }
        let pin_child = || {
            app.chat
                .sessions
                .owner_guard(&child_chat_id)
                .filter(|owner| owner.is_owner(&child_session))
                .ok_or("child session changed before recording approval")
        };
        let pin_parent = || {
            app.chat
                .sessions
                .owner_guard(&target.parent_id)
                .filter(|owner| owner.is_owner(&parent_session))
                .ok_or("parent session changed before recording approval")
        };
        {
            let mut session = child_session.lock().await;
            let _child = pin_child()?;
            let _parent = pin_parent()?;
            if session.closed {
                return Err("child session closed before recording approval".into());
            }
            app.agent_approvals
                .consume(&request_id, &call.id, &pending.args, now_ms())
                .map_err(|e| format!("approval binding: {e:?}"))?;
            if mandatory_human {
                crate::wiring::features::accept_automation_approval(&mut session, &call.id)?;
            }
        }
        if let Some(execution) = pending.execution {
            let mut context = ccx.lock().await;
            let _child = pin_child()?;
            let _parent = pin_parent()?;
            context.approved_executions.insert(
                call.id.clone(),
                super::command_approval::ApprovedExecution {
                    agent_id,
                    generation: pending.run_generation,
                    expires_at: pending.expires_at,
                    tool_name: pending.tool_name,
                    args: pending.args,
                    execution,
                    consumed: false,
                },
            );
        }
        pending_guard.execution = None;
        pending_guard.abort = None;
        Ok(true)
    } else {
        let denial = app.agent_approvals.denial_reason(&request_id);
        pending_guard.execution = None;
        pending_guard.abort = None;
        if let Some(denial) = denial {
            Err(denial)
        } else {
            Ok(false)
        }
    }
}

async fn wait_unparked<T>(
    app: &AppState,
    execution: Option<&crate::agents::execution::RunExecution>,
    abort: &tokio_util::sync::CancellationToken,
    waiting: impl std::future::Future<Output = T>,
) -> Result<T, String> {
    let execution_stopped = async {
        if let Some(execution) = execution {
            execution.cancelled().await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    tokio::select! {
        biased;
        _ = abort.cancelled() => Err("question wait cancelled".into()),
        _ = app.gcx.shutdown.cancelled() => Err("question wait cancelled".into()),
        _ = execution_stopped => Err("question wait cancelled".into()),
        value = waiting => Ok(value),
    }
}

/// The user allowed a call that the model of the parent chat made. If it approves the request of a
/// child, that is their yes to the request too, but only through this call.
pub(crate) fn grant_by_user(app: &AppState, parent: &str, call_id: &str, tool: &str, args: &str) {
    let args = serde_json::from_str::<serde_json::Value>(args).unwrap_or_default();
    let Some(request_id) = args["request_id"].as_str() else {
        return;
    };
    if tool != "agent_approval" || args["action"] != "approve" {
        return;
    }
    let now = now_ms();
    if let Ok(request) = app.agent_approvals.get(parent, request_id, now) {
        // The call itself says why it is refused.
        let _ = app.agent_approvals.grant_user_once(
            parent,
            request_id,
            request.run_generation,
            call_id,
            now,
        );
    }
}

/// Who decides about the call of a child.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decider {
    /// The model of the parent chat, which needs `agent_approval` for it.
    Parent,
    User,
}

pub async fn parent_command_policy(
    app: &AppState,
    parent: &ThreadParams,
    pending: &PendingApproval,
    decider: Decider,
) -> Result<
    (
        Vec<crate::chat::types::PauseReason>,
        Vec<crate::chat::types::PauseReason>,
    ),
    String,
> {
    if now_ms() >= pending.expires_at {
        return Err("approval request expired".into());
    }
    match app.agent_approvals.wait_now(&pending.id, now_ms()) {
        Err(refact_work_core::ApprovalError::NotApproved) => {}
        Ok(ApprovalDecision::Expired) => return Err("approval request expired".into()),
        _ => return Err("approval request is no longer pending".into()),
    }
    let session = app
        .chat
        .sessions
        .read()
        .await
        .get(&pending.parent_chat_id)
        .cloned()
        .ok_or("parent session unavailable")?;
    let (allowed_tools, parent_scope) = {
        let session = session.lock().await;
        if session.closed || session.thread.id != parent.id || parent.id != pending.parent_chat_id {
            return Err("parent approval authority unavailable".into());
        }
        let mut binding = crate::yaml_configs::mode_scope::ScopeBinding::of(&session);
        binding.worktree = parent.worktree.clone();
        (session.active_command.allowed_tools.clone(), binding)
    };
    let target =
        super::approval_target::ApprovalTarget::resolve(app, &pending.child_work_id).await?;
    target.check(pending)?;
    let child_chat_id = target.chat_id;
    let child_session = app
        .chat
        .sessions
        .read()
        .await
        .get(&child_chat_id)
        .cloned()
        .ok_or("child execution scope unavailable")?;
    let child_thread = {
        let child = child_session.lock().await;
        if child.closed || child.abort_flag.load(std::sync::atomic::Ordering::Relaxed) {
            return Err("child approval execution was cancelled".into());
        }
        child.thread.clone()
    };
    if app
        .agent_executions
        .get(&child_chat_id)
        .is_some_and(|run| run.is_cancelled())
    {
        return Err("child approval execution was cancelled".into());
    }
    let child_worktree = child_thread.worktree.clone();
    if child_worktree
        .as_ref()
        .map(|worktree| worktree.root.to_string_lossy().into_owned())
        != pending.digest
    {
        return Err("child approval execution scope no longer matches the request".into());
    }
    let scope = parent_scope.resolve(&app.gcx);
    let mode = crate::yaml_configs::mode_scope::committed_mode_config(
        &app.gcx,
        &scope,
        &parent.mode,
        Some(&parent.model),
    )
    .await
    .ok_or("parent approval mode unavailable")?;
    let needs_tool = decider == Decider::Parent;
    if needs_tool
        && crate::yaml_configs::customization_registry::match_tool_confirm_action(
            &mode.tool_confirm.rules,
            "agent_approval",
        )
        .as_deref()
            == Some("deny")
    {
        return Err("parent mode denies command approval".into());
    }
    let ceiling = super::tool_authority::current_ceiling(
        app,
        &pending.parent_chat_id,
        &parent.model,
        &parent.mode,
    )
    .await?;
    let may_decide = !needs_tool || ceiling.allows_tool("agent_approval");
    if !may_decide || !ceiling.allows_tool(&pending.tool_name) {
        return Err("parent is not authorized to approve the requested child tool".into());
    }
    let mut effective = parent.clone();
    effective.worktree = child_worktree;
    let catalog = app
        .tool_registry
        .acquire_tool_catalog(
            &parent.mode,
            Some(&parent.model),
            parent
                .worktree
                .as_ref()
                .map(|w| w.root.to_string_lossy().into_owned())
                .as_deref(),
        )
        .await;
    if !catalog
        .index
        .tools
        .iter()
        .any(|tool| tool.name == pending.tool_name)
        || (!allowed_tools.is_empty()
            && !allowed_tools.iter().any(|tool| tool == &pending.tool_name))
    {
        return Err("parent is not authorized to execute the requested child tool".into());
    }
    let call: ChatToolCall = serde_json::from_value(serde_json::json!({
        "id":pending.tool_call_id,"type":"function","function":{"name":pending.tool_name,"arguments":serde_json::to_string(&pending.args).map_err(|e| e.to_string())?}
    })).map_err(|e| e.to_string())?;
    let child_context = Arc::new(Mutex::new(
        AtCommandsContext::new_from_app(
            app.clone(),
            1000,
            1,
            false,
            vec![],
            child_chat_id,
            child_thread.root_chat_id,
            child_thread.model,
            child_thread.task_meta,
            child_thread.worktree,
        )
        .await,
    ));
    super::tool_authority::ensure_context_tool(&child_context, &pending.tool_name).await?;
    let binding = super::command_approval::validate_pending(&child_context, &call, pending).await?;
    if binding != pending.execution {
        return Err("child approval execution binding changed".into());
    }
    Ok(crate::chat::tools::check_tools_confirmation_with_pool(
        app.clone(),
        &[call],
        &[],
        &effective,
        Some(&catalog),
        &parent.mode,
        Some(&parent.model),
        &allowed_tools,
        "agent_approval",
        None,
        Some(&scope),
    )
    .await)
}

#[cfg(any(test, feature = "test-support"))]
pub mod tests {
    use super::*;
    #[cfg(test)]
    use crate::call_validation::ChatMessage;

    #[tokio::test]
    async fn dropping_pending_approval_cancels_it_without_changing_an_existing_decision() {
        for approve in [false, true] {
            let gcx = crate::global_context::tests::make_test_gcx().await;
            let app = AppState::from_gcx(gcx).await;
            let registry = &app.agent_approvals;
            let now = now_ms();
            registry
                .register(
                    PendingApproval {
                        id: "request".into(),
                        child_work_id: "child".into(),
                        parent_chat_id: "parent".into(),
                        run_generation: 1,
                        tool_call_id: "call".into(),
                        tool_name: "shell".into(),
                        args: serde_json::json!({}),
                        requires_human: false,
                        digest: None,
                        created_at: now,
                        expires_at: now + 60_000,
                        execution: None,
                    },
                    now,
                )
                .unwrap();
            if approve {
                registry.decide("parent", 1, "request", true, now).unwrap();
            }
            drop(PendingApprovalGuard {
                app: app.clone(),
                asker: "child".into(),
                parent: "parent".into(),
                generation: 1,
                request_id: "request".into(),
                question_id: "request".into(),
                execution: None,
                abort: None,
                abort_token: tokio_util::sync::CancellationToken::new(),
            });
            assert_eq!(
                registry.wait_now("request", now).unwrap(),
                if approve {
                    ApprovalDecision::Approved
                } else {
                    ApprovalDecision::Cancelled
                }
            );
        }
    }

    pub struct Fixture {
        pub dir: tempfile::TempDir,
        pub app: AppState,
        pub ccx: Arc<Mutex<AtCommandsContext>>,
        pub agent_id: String,
        pub generation: u64,
        pub execution: Arc<crate::agents::execution::RunExecution>,
    }

    pub async fn fixture() -> Fixture {
        fixture_with_hooks(true).await
    }

    pub async fn fixture_with_hooks(enabled: bool) -> Fixture {
        use crate::agents::types::{CreateAgentRequest, BgAgentKind};
        use refact_work_core::{AdmissionRequest, WorkKey, WorkScope, ProjectKey, CheckoutKey};
        let dir = crate::test_paths::tempdir();
        let mut gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        Arc::get_mut(&mut gcx).unwrap().hooks_config.enabled = enabled;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().into()];
        crate::yaml_configs::customization_registry::tests::commit_project_registry(
            &gcx,
            dir.path(),
        )
        .await;
        let mut shell_policy = crate::tools::shell_gate::ShellGatePolicy::default();
        shell_policy.execution.foreground_timeout_secs = 20;
        crate::tools::shell_gate::save_policy(gcx.clone(), &shell_policy)
            .await
            .unwrap();
        let mut caps = crate::caps::CodeAssistantCaps::default();
        caps.chat_models.insert(
            "test/model".into(),
            Arc::new(crate::caps::ChatModelRecord {
                base: crate::caps::BaseModelRecord {
                    id: "test/model".into(),
                    n_ctx: 65_536,
                    ..Default::default()
                },
                supports_tools: true,
                ..Default::default()
            }),
        );
        {
            crate::global_context::tests::install_stamped_caps(
                &gcx,
                Arc::new(caps),
                now_ms() / 1000,
            )
            .await;
        }
        let app = AppState::from_gcx(gcx).await;
        let mut parent = crate::chat::types::ChatSession::new("parent".into());
        parent.thread.model = "test/model".into();
        parent.work_project_root = Some(dir.path().into());
        parent.set_runtime_state(crate::chat::types::SessionState::Generating, None);
        app.chat
            .sessions
            .write()
            .await
            .insert("parent".into(), Arc::new(Mutex::new(parent)));
        let (record, _, _) = app
            .agents
            .create(CreateAgentRequest {
                parent_chat_id: "parent".into(),
                parent_root_chat_id: Some("parent".into()),
                parent_tool_call_id: None,
                kind: BgAgentKind::Subagent,
                config_name: "test".into(),
                title: "child".into(),
                prompt: "test".into(),
                target_files: vec![],
                model: "test/model".into(),
                model_type: None,
                goal_summary: None,
                plan_present: false,
                worktree_id: None,
                worktree_branch: None,
            })
            .await
            .unwrap();
        let child_id = "subchat-approval-test";
        app.agents
            .mark_running(&record.agent_id, child_id.into())
            .await
            .unwrap();
        app.agent_executions.remember_config(
            &record.agent_id,
            crate::subchat::SubchatConfig {
                parent_inherited_launch: None,
                runner_lease_token: None,
                native_job_fence: None,
                unlimited_configured_steps: false,
                history_source_model: None,
                tool_name: "subagent".into(),
                stateful: true,
                autonomous_no_confirm: false,
                auto_approve_editing_tools: false,
                auto_approve_dangerous_commands: false,
                chat_id: Some(child_id.into()),
                title: Some("child".into()),
                parent_id: Some("parent".into()),
                link_type: Some("subagent".into()),
                root_chat_id: Some("parent".into()),
                tools: crate::subchat::ToolsPolicy::Only(vec![
                    "shell".into(),
                    "process_start".into(),
                ]),
                max_steps: 10,
                prepend_system_prompt: false,
                wrap_up: None,
                task_meta: None,
                worktree: None,
                model: "test/model".into(),
                mode: "agent".into(),
                n_ctx: 8192,
                implicit_context_window: false,
                max_new_tokens: 512,
                temperature: None,
                reasoning_effort: None,
                cache_control: crate::llm::params::CacheControl::Ephemeral,
                parent_tool_call_id: None,
                parent_subchat_tx: None,
                abort_flag: None,
                abort_token: None,
                soft_abort: false,
                background_agent_id: Some(record.agent_id.clone()),
                subchat_depth: 1,
                final_step_force_answer: false,
                buddy_meta: None,
                step_progress: None,
                activity_stamp: None,
                trace_parent: crate::subchat::TraceParent::rooted("parent", "parent"),
                bound_scope: None,
            },
        );
        let mut child = crate::chat::types::ChatSession::new(child_id.into());
        child.thread.model = "test/model".into();
        child.work_project_root = Some(dir.path().into());
        app.chat
            .sessions
            .write()
            .await
            .insert(child_id.into(), Arc::new(Mutex::new(child)));
        let permit = app
            .work_scheduler
            .reserve(AdmissionRequest::new(
                WorkKey::background_agent(&record.agent_id).run(record.run_generation),
                WorkScope::new(ProjectKey::new("project"), CheckoutKey::new("root")),
            ))
            .unwrap()
            .acquire()
            .await
            .unwrap();
        let execution = app.agent_executions.install(child_id, permit).unwrap();
        let ccx = Arc::new(Mutex::new(
            AtCommandsContext::new_from_app(
                app.clone(),
                8192,
                10,
                false,
                vec![],
                child_id.into(),
                Some("parent".into()),
                "test/model".into(),
                None,
                None,
            )
            .await,
        ));
        ccx.lock().await.background_agent_id = Some(record.agent_id.clone());
        Fixture {
            dir,
            app,
            ccx,
            agent_id: record.agent_id,
            generation: record.run_generation,
            execution,
        }
    }

    impl Fixture {
        pub fn call(&self, tool: &str) -> ChatToolCall {
            let command = if cfg!(windows) {
                r#"[System.IO.File]::AppendAllText((Join-Path (Get-Location) 'approval.txt'), "approved`n", [System.Text.Encoding]::ASCII)"#
            } else {
                "echo approved >> approval.txt"
            };
            serde_json::from_value(serde_json::json!({"id":"command","type":"function","function":{
                "name":tool, "arguments":serde_json::json!({"command":command, "description":"Record approval", "workdir":self.dir.path(), "tty":false, "needs_confirmation":true}).to_string()
            }})).unwrap()
        }

        pub async fn waiting<F: std::future::Future<Output = Result<bool, String>>>(
            &self,
            future: std::pin::Pin<&mut F>,
        ) -> PendingApproval {
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                self.waiting_until(future, false),
            )
            .await
            .unwrap()
        }

        /// Like [`Self::waiting`], but keeps polling the request until it waits only for the
        /// decision. A test that then decides through the parent without polling the request
        /// needs this: suspended earlier, the request could hold a lock, or a queued claim on
        /// one, that the decision path waits for, and hang the test. The request either gets
        /// there or ends, and ending first fails the test at once.
        pub async fn waiting_for_decision<F: std::future::Future<Output = Result<bool, String>>>(
            &self,
            future: std::pin::Pin<&mut F>,
        ) -> PendingApproval {
            // A diagnostic bound far above what a loaded machine needs: a request that never
            // reaches its decision wait fails here instead of hanging the test, which drops the
            // request (cancelling it) as it unwinds.
            const WATCHDOG: std::time::Duration = std::time::Duration::from_secs(120);
            tokio::time::timeout(WATCHDOG, self.waiting_until(future, true))
                .await
                .unwrap_or_else(|_| {
                    panic!("watchdog: the approval request did not reach its decision wait within {WATCHDOG:?}")
                })
        }

        async fn waiting_until<F: std::future::Future<Output = Result<bool, String>>>(
            &self,
            mut future: std::pin::Pin<&mut F>,
            decision_wait: bool,
        ) -> PendingApproval {
            tokio::select! {
                result = future.as_mut() => panic!("approval ended before decision: {result:?}"),
                pending = async {
                    loop {
                        if let Some(pending) = self
                            .app
                            .agent_approvals
                            .list_for_parent("parent", now_ms())
                            .first()
                            .cloned()
                            .filter(|pending| !decision_wait || super::awaiting_decision(&pending.id))
                        {
                            let waiting = if self.agent_id.starts_with("board:") {
                                let id = self.ccx.lock().await.chat_id.clone();
                                let child = self
                                    .app
                                    .chat
                                    .sessions
                                    .read()
                                    .await
                                    .get(&id)
                                    .cloned()
                                    .unwrap();
                                let waiting = child.lock().await.runtime.state
                                    == crate::chat::types::SessionState::WaitingUserInput;
                                waiting
                            } else {
                                self.app
                                    .agents
                                    .get_any(&self.agent_id)
                                    .await
                                    .unwrap()
                                    .status
                                    == crate::agents::types::BgAgentStatus::WaitingForApproval
                            };
                            if waiting {
                                if !self.agent_id.starts_with("board:") {
                                    self.app
                                        .agents
                                        .flush_pending_writes_for_test()
                                        .await
                                        .unwrap();
                                }
                                break pending;
                            }
                        }
                        tokio::task::yield_now().await;
                    }
                } => pending,
            }
        }

        pub async fn execute(
            &self,
            call: &ChatToolCall,
        ) -> Result<refact_runtime_api::ToolExecutionResult, String> {
            self.app
                .tool_registry
                .execute_tool(
                    &self.ccx,
                    "agent",
                    Some("test/model"),
                    &call.id,
                    &call.function.name,
                    serde_json::from_str(&call.function.arguments).unwrap(),
                )
                .await?
                .ok_or("tool not registered".into())
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.execution.cancel();
            self.app.agent_executions.finish("subchat-approval-test");
        }
    }

    #[tokio::test]
    async fn child_command_approval_parks_without_side_effects_then_resumes_with_exact_binding() {
        let fixture = fixture().await;
        let call = fixture.call("shell");
        let mut request_future =
            Box::pin(request(&fixture.app, &fixture.ccx, &call, "needs decision"));
        let pending = fixture.waiting_for_decision(request_future.as_mut()).await;
        assert_eq!(
            fixture.execution.state(),
            crate::agents::execution::ExecutionState::Parked
        );
        assert!(pending.execution.is_some());
        assert!(!fixture.dir.path().join("approval.txt").exists());
        fixture
            .app
            .agent_approvals
            .decide("parent", fixture.generation, &pending.id, true, now_ms())
            .unwrap();
        assert!(request_future.await.unwrap());
        assert_eq!(
            fixture.execution.state(),
            crate::agents::execution::ExecutionState::Running
        );
        assert!(fixture
            .ccx
            .lock()
            .await
            .approved_executions
            .contains_key("command"));
        let output = fixture.execute(&call).await.unwrap();
        assert!(
            output
                .messages
                .iter()
                .all(|message| message.tool_failed != Some(true)),
            "child command failed: {:?}",
            output
                .messages
                .iter()
                .filter(|message| message.tool_failed == Some(true))
                .map(|message| message.content.content_text_only())
                .collect::<Vec<_>>()
        );
        let bytes = std::fs::read(fixture.dir.path().join("approval.txt")).unwrap();
        assert!(!bytes.is_empty());
        assert!(fixture
            .execute(&call)
            .await
            .err()
            .unwrap()
            .contains("already been used"));
        assert_eq!(
            bytes,
            std::fs::read(fixture.dir.path().join("approval.txt")).unwrap()
        );
        assert!(request(&fixture.app, &fixture.ccx, &call, "retry")
            .await
            .err()
            .unwrap()
            .contains("already exists"));
    }

    #[tokio::test]
    async fn dropped_approval_cancels_its_parked_execution_and_pending_request() {
        let fixture = fixture().await;
        let call = fixture.call("process_start");
        let mut future = Box::pin(request(&fixture.app, &fixture.ccx, &call, "needs decision"));
        let pending = fixture.waiting_for_decision(future.as_mut()).await;
        assert!(super::awaiting_decision(&pending.id));
        drop(future);
        assert!(
            !super::awaiting_decision(&pending.id),
            "a dropped request no longer waits for its decision"
        );
        assert_eq!(
            fixture.execution.state(),
            crate::agents::execution::ExecutionState::Gone
        );
        assert_eq!(fixture.app.work_scheduler.snapshot().outstanding, 0);
        assert_eq!(
            fixture.app.agent_approvals.wait_now(&pending.id, now_ms()),
            Ok(ApprovalDecision::Cancelled)
        );
        assert!(fixture.ccx.lock().await.approved_executions.is_empty());
        assert!(!fixture.dir.path().join("approval.txt").exists());
    }

    #[tokio::test]
    async fn changed_command_arguments_or_tool_cannot_reuse_an_approved_call() {
        for change_tool in [false, true] {
            let fixture = fixture().await;
            let call = fixture.call("shell");
            let mut future = Box::pin(request(&fixture.app, &fixture.ccx, &call, "needs decision"));
            let pending = fixture.waiting_for_decision(future.as_mut()).await;
            fixture
                .app
                .agent_approvals
                .decide("parent", fixture.generation, &pending.id, true, now_ms())
                .unwrap();
            assert!(future.await.unwrap());
            let mut changed = call.clone();
            if change_tool {
                changed.function.name = "process_start".into();
            } else {
                let mut args: serde_json::Value =
                    serde_json::from_str(&call.function.arguments).unwrap();
                args["run_in_background"] = true.into();
                changed.function.arguments = args.to_string();
            }
            assert!(fixture
                .execute(&changed)
                .await
                .err()
                .unwrap()
                .contains("approved tool or arguments changed"));
            assert!(fixture
                .execute(&call)
                .await
                .err()
                .unwrap()
                .contains("already been used"));
            assert!(!fixture.dir.path().join("approval.txt").exists());
        }
    }

    pub async fn board_fixture() -> Fixture {
        let mut fixture = fixture().await;
        fixture.app.agent_executions.finish("subchat-approval-test");
        let child_id = format!("board-child-{}", uuid::Uuid::new_v4());
        let task_id = "approval-task";
        let parent = fixture
            .app
            .chat
            .sessions
            .read()
            .await
            .get("parent")
            .cloned()
            .unwrap();
        parent.lock().await.thread.task_meta = Some(crate::chat::types::TaskMeta {
            task_id: task_id.into(),
            role: "planner".into(),
            planner_chat_id: Some("parent".into()),
            ..Default::default()
        });
        let mut child = crate::chat::types::ChatSession::new(child_id.clone());
        child.thread.model = "test/model".into();
        child.thread.mode = "task_agent".into();
        child.work_project_root = Some(fixture.dir.path().into());
        child.thread.task_meta = Some(crate::chat::types::TaskMeta {
            task_id: task_id.into(),
            role: "agents".into(),
            card_id: Some("card".into()),
            agent_id: Some("worker".into()),
            planner_chat_id: Some("parent".into()),
        });
        let meta = child.thread.task_meta.clone();
        fixture
            .app
            .chat
            .sessions
            .write()
            .await
            .insert(child_id.clone(), Arc::new(Mutex::new(child)));
        std::fs::create_dir_all(fixture.dir.path().join(".refact/tasks").join(task_id)).unwrap();
        let mut board = crate::tasks::types::TaskBoard::default();
        board.owner_chat_id = Some("parent".into());
        let card: crate::tasks::types::BoardCard = serde_json::from_value(serde_json::json!({
            "id":"card", "title":"Approval card", "column":"doing", "created_at":"2026-01-01T00:00:00Z", "agent_chat_id":child_id, "assignee":"worker"
        })).unwrap();
        board.cards.push(card);
        crate::tasks::storage::save_board(fixture.app.gcx.clone(), task_id, &board)
            .await
            .unwrap();
        crate::tasks::admission::reserve(&fixture.app, &child_id, "project", "parent", 0)
            .await
            .unwrap();
        crate::tasks::admission::wait_for_permit(&child_id)
            .await
            .unwrap();
        fixture.execution = fixture.app.agent_executions.get(&child_id).unwrap();
        fixture.generation = fixture.execution.admission_generation();
        fixture.agent_id = format!("board:{child_id}");
        fixture.ccx = Arc::new(Mutex::new(
            AtCommandsContext::new_from_app(
                fixture.app.clone(),
                4096,
                10,
                false,
                vec![],
                child_id,
                Some("parent".into()),
                "test/model".into(),
                meta,
                None,
            )
            .await,
        ));
        fixture
    }

    #[tokio::test]
    async fn approval_checks_progress_during_unrelated_session_map_write() {
        use crate::chat::types::{ChatSession, SessionState};
        use std::time::Duration;

        let fixture = board_fixture().await;
        let app = &fixture.app;
        let child_id = fixture.ccx.lock().await.chat_id.clone();
        let child = app.chat.sessions.committed_session(&child_id).unwrap();
        let parent = app.chat.sessions.committed_session("parent").unwrap();
        parent.lock().await.thread.auto_approve_dangerous_commands = true;

        let writer = app.chat.sessions.write().await;
        tokio::time::timeout(Duration::from_secs(5), async {
            assert!(super::dangerous_confirmation_enabled(app, "parent").await);
            let target =
                super::super::approval_target::ApprovalTarget::resolve(app, &fixture.agent_id)
                    .await
                    .unwrap();
            assert_eq!(target.generation, fixture.generation);
            target.set_waiting(app, true).await.unwrap();
            super::user::show_waiting(app, &target, &child, true)
                .await
                .unwrap();
            assert_eq!(
                child.lock().await.runtime.state,
                SessionState::WaitingUserInput
            );
            assert!(child.lock().await.messages.iter().any(|message| {
                message
                    .content
                    .content_text_only()
                    .contains("Waiting for user command approval")
            }));
            target.set_waiting(app, false).await.unwrap();
            assert_eq!(
                child.lock().await.runtime.state,
                SessionState::ExecutingTools
            );
        })
        .await
        .expect("approval checks must not wait for the global session writer");
        drop(writer);

        let target = super::super::approval_target::ApprovalTarget::resolve(app, &fixture.agent_id)
            .await
            .unwrap();
        let replacement = Arc::new(Mutex::new(ChatSession::new(child_id.clone())));
        app.chat
            .sessions
            .write()
            .await
            .insert(child_id, replacement.clone());
        assert!(target.set_waiting(app, true).await.is_err());
        let before = child.lock().await.messages.len();
        assert!(super::user::show_waiting(app, &target, &child, true)
            .await
            .is_err());
        assert_eq!(child.lock().await.messages.len(), before);
        assert!(replacement.lock().await.messages.is_empty());
        assert_eq!(replacement.lock().await.runtime.state, SessionState::Idle);
        assert_eq!(
            child.lock().await.runtime.state,
            SessionState::ExecutingTools
        );
        parent.lock().await.thread.auto_approve_dangerous_commands = false;
        assert!(!super::dangerous_confirmation_enabled(app, "parent").await);
    }

    // A paused wrapper batch that keeps the turn's binding runs as it was paused: one approval
    // grants the exact wrapper once, and a repeated decision changes nothing. Without that binding
    // (a restored chat's, or one dropped with a model switch) the resume admits the batch again as
    // the turn's preflight does, and the preflight refuses a direct `agent_approval` call.
    #[tokio::test]
    async fn user_decision_queue_grants_the_exact_wrapper_once_without_running_a_model() {
        for bound in [true, false] {
            let fixture = fixture().await;
            let call = fixture.call("shell");
            let mut waiting = Box::pin(request(&fixture.app, &fixture.ccx, &call, "user decision"));
            let pending = fixture.waiting_for_decision(waiting.as_mut()).await;
            let parent = fixture
                .app
                .chat
                .sessions
                .read()
                .await
                .get("parent")
                .cloned()
                .unwrap();
            let wrapper: ChatToolCall = serde_json::from_value(serde_json::json!({
                "id":"user-approved-wrapper", "type":"function", "function":{
                    "name":"agent_approval", "arguments":serde_json::json!({"action":"approve", "request_id":pending.id}).to_string()
                }
            })).unwrap();
            let index = {
                let mut session = parent.lock().await;
                let index = session.messages.len();
                session.add_message(ChatMessage {
                    role: "assistant".into(),
                    tool_calls: Some(vec![wrapper.clone()]),
                    ..Default::default()
                });
                session.set_paused_with_reasons_and_auto_approved(
                    vec![crate::chat::types::PauseReason {
                        reason_type: "confirmation".into(),
                        tool_name: "agent_approval".into(),
                        command: "Approve exact child call".into(),
                        rule: "explicit user approval".into(),
                        tool_call_id: wrapper.id.clone(),
                        integr_config_path: None,
                    }],
                    vec![],
                    Some(index),
                );
                session
                    .user_interrupt_flag
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                index
            };
            if bound {
                keep_turn_binding(&fixture, &parent, index).await;
            }
            let decision = crate::chat::types::ToolDecisionItem {
                tool_call_id: wrapper.id.clone(),
                accepted: true,
            };
            crate::chat::handle_tool_decisions_guarded(
                fixture.app.clone(),
                parent.clone(),
                std::slice::from_ref(&decision),
                None,
                "approval-test",
            )
            .await;
            if !bound {
                // Without it the resume admits the batch again, as the turn's preflight admits
                // one: a direct `agent_approval` call is not declared to the provider, so it is
                // refused, visibly, and the child is granted nothing.
                let session = parent.lock().await;
                assert_ne!(
                    session.runtime.state,
                    crate::chat::types::SessionState::Paused
                );
                let results: Vec<_> = session
                    .messages
                    .iter()
                    .filter(|message| message.role == "tool" && message.tool_call_id == wrapper.id)
                    .collect();
                assert_eq!(results.len(), 1, "{results:?}");
                assert_eq!(results[0].tool_failed, Some(true), "{results:?}");
                assert_eq!(
                    results[0]
                        .extra
                        .get("error_kind")
                        .and_then(|kind| kind.as_str()),
                    Some("tool_does_not_exist"),
                    "{results:?}"
                );
                drop(session);
                assert_eq!(
                    fixture.app.agent_approvals.wait_now(&pending.id, now_ms()),
                    Err(refact_work_core::ApprovalError::NotApproved)
                );
                continue;
            }
            let approved = tokio::time::timeout(std::time::Duration::from_secs(120), waiting)
                .await
                .expect("the child's approval was not settled");
            assert!(approved.unwrap(), "bound: {bound}");
            crate::chat::handle_tool_decisions_guarded(
                fixture.app.clone(),
                parent.clone(),
                &[decision],
                None,
                "approval-test",
            )
            .await;
            let session = parent.lock().await;
            let results: Vec<_> = session
                .messages
                .iter()
                .filter(|message| message.role == "tool" && message.tool_call_id == wrapper.id)
                .collect();
            assert_eq!(results.len(), 1);
            assert_ne!(results[0].tool_failed, Some(true));
            assert!(!fixture.dir.path().join("approval.txt").exists());
        }
    }

    #[tokio::test]
    async fn user_rejection_releases_child_and_changed_wrapper_cannot_acquire_authority() {
        for changed in [false, true] {
            let fixture = fixture().await;
            let call = fixture.call("shell");
            let mut waiting = Box::pin(request(&fixture.app, &fixture.ccx, &call, "user decision"));
            let pending = fixture.waiting_for_decision(waiting.as_mut()).await;
            let parent = fixture
                .app
                .chat
                .sessions
                .read()
                .await
                .get("parent")
                .cloned()
                .unwrap();
            let wrapper: ChatToolCall = serde_json::from_value(serde_json::json!({
                "id":"wrapper", "type":"function", "function":{
                    "name":"agent_approval", "arguments":serde_json::json!({"action":"approve", "request_id":pending.id}).to_string()
                }
            })).unwrap();
            {
                let mut session = parent.lock().await;
                let index = session.messages.len();
                session.add_message(ChatMessage {
                    role: "assistant".into(),
                    tool_calls: Some(vec![wrapper]),
                    ..Default::default()
                });
                session.set_paused_with_reasons_and_auto_approved(
                    vec![crate::chat::types::PauseReason {
                        reason_type: "confirmation".into(),
                        tool_name: "agent_approval".into(),
                        command: "Approve exact child call".into(),
                        rule: "explicit user approval".into(),
                        tool_call_id: "wrapper".into(),
                        integr_config_path: None,
                    }],
                    vec![],
                    Some(index),
                );
                if changed {
                    session.messages[index].tool_calls.as_mut().unwrap()[0]
                        .function
                        .arguments =
                        serde_json::json!({"action":"reject", "request_id":pending.id}).to_string();
                }
                session
                    .user_interrupt_flag
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            crate::chat::handle_tool_decisions_guarded(
                fixture.app.clone(),
                parent.clone(),
                &[crate::chat::types::ToolDecisionItem {
                    tool_call_id: "wrapper".into(),
                    accepted: changed,
                }],
                None,
                "approval-test",
            )
            .await;
            if changed {
                assert_eq!(
                    fixture.app.agent_approvals.wait_now(&pending.id, now_ms()),
                    Ok(ApprovalDecision::Cancelled)
                );
                assert!(parent
                    .lock()
                    .await
                    .messages
                    .iter()
                    .any(|message| message.tool_call_id == "wrapper"
                        && message.tool_failed == Some(true)));
                drop(waiting);
            } else {
                assert_eq!(
                    fixture.app.agent_approvals.wait_now(&pending.id, now_ms()),
                    Ok(ApprovalDecision::Rejected)
                );
                assert!(!waiting.await.unwrap());
            }
            assert!(!fixture.dir.path().join("approval.txt").exists());
        }
    }

    #[tokio::test]
    async fn both_runtimes_reject_changed_environment_and_cancelled_execution() {
        for board in [false, true] {
            for tool in ["shell", "process_start"] {
                for change in ["environment", "abort", "execution", "expiry", "shutdown"] {
                    let fixture = if board {
                        board_fixture().await
                    } else {
                        fixture().await
                    };
                    let call = fixture.call(tool);
                    let mut waiting =
                        Box::pin(request(&fixture.app, &fixture.ccx, &call, "exact binding"));
                    let pending = fixture.waiting_for_decision(waiting.as_mut()).await;
                    fixture
                        .app
                        .agent_approvals
                        .decide("parent", fixture.generation, &pending.id, true, now_ms())
                        .unwrap();
                    assert!(waiting.await.unwrap());
                    match change {
                        "environment" => {
                            std::fs::write(
                                fixture.app.gcx.config_dir.join("variables.yaml"),
                                "APPROVAL_BINDING_TEST: changed\n",
                            )
                            .unwrap();
                        }
                        "abort" => fixture
                            .ccx
                            .lock()
                            .await
                            .abort_flag
                            .store(true, std::sync::atomic::Ordering::SeqCst),
                        "execution" => fixture.execution.cancel(),
                        "expiry" => {
                            fixture
                                .ccx
                                .lock()
                                .await
                                .approved_executions
                                .get_mut(&call.id)
                                .unwrap()
                                .expires_at = 0
                        }
                        _ => fixture
                            .app
                            .runtime
                            .shutdown_flag
                            .store(true, std::sync::atomic::Ordering::SeqCst),
                    }
                    let error = fixture
                        .execute(&call)
                        .await
                        .err()
                        .expect("changed approval executed");
                    let expected = match change {
                        "environment" => "environment or privilege changed",
                        "expiry" => "expired before execution",
                        _ => "cancelled before execution",
                    };
                    assert!(error.contains(expected), "{board} {tool} {change}: {error}");
                    assert!(!fixture.dir.path().join("approval.txt").exists());
                    if board {
                        let child_id = fixture.ccx.lock().await.chat_id.clone();
                        crate::tasks::admission::end(&child_id).await;
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn approvals_wait_for_mutations_to_drain_before_releasing_capacity() {
        for board in [false, true] {
            let fixture = if board {
                board_fixture().await
            } else {
                fixture().await
            };
            let operation = fixture.execution.begin_operation().await.unwrap();
            let call = fixture.call("shell");
            let mut waiting = Box::pin(request(&fixture.app, &fixture.ccx, &call, "drain"));
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                loop {
                    assert!(futures::poll!(waiting.as_mut()).is_pending());
                    if fixture.execution.pending_waits() > 0 {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert!(fixture.execution.holds_permit());
            assert_eq!(fixture.execution.active_operations(), 1);
            assert!(
                fixture
                    .app
                    .agent_approvals
                    .list_for_parent("parent", now_ms())
                    .iter()
                    .all(|pending| !super::awaiting_decision(&pending.id)),
                "a request still parking does not wait for its decision yet"
            );
            drop(operation);
            let pending = fixture.waiting_for_decision(waiting.as_mut()).await;
            assert!(!fixture.execution.holds_permit());
            fixture
                .app
                .agent_approvals
                .decide("parent", fixture.generation, &pending.id, false, now_ms())
                .unwrap();
            assert!(!waiting.await.unwrap());
            assert!(
                !super::awaiting_decision(&pending.id),
                "a settled request no longer waits for its decision"
            );
            assert!(fixture.execution.holds_permit());
            assert!(!fixture.dir.path().join("approval.txt").exists());
            if board {
                let child_id = fixture.ccx.lock().await.chat_id.clone();
                crate::tasks::admission::end(&child_id).await;
            }
        }
    }

    #[cfg(test)]
    async fn pause_wrappers(
        fixture: &Fixture,
        requests: &[&PendingApproval],
    ) -> (
        Arc<Mutex<crate::chat::types::ChatSession>>,
        usize,
        Vec<ChatToolCall>,
    ) {
        let parent = fixture
            .app
            .chat
            .sessions
            .read()
            .await
            .get("parent")
            .cloned()
            .unwrap();
        let wrappers: Vec<ChatToolCall> = requests.iter().enumerate().map(|(index, request)| {
            serde_json::from_value(serde_json::json!({
                "id":format!("wrapper-{index}"), "type":"function", "function":{
                    "name":"agent_approval", "arguments":serde_json::json!({"action":"approve", "request_id":request.id}).to_string()
                }
            })).unwrap()
        }).collect();
        let mut session = parent.lock().await;
        let index = session.messages.len();
        session.add_message(ChatMessage {
            role: "assistant".into(),
            tool_calls: Some(wrappers.clone()),
            ..Default::default()
        });
        session.set_paused_with_reasons_and_auto_approved(
            wrappers
                .iter()
                .map(|call| crate::chat::types::PauseReason {
                    reason_type: "confirmation".into(),
                    tool_name: "agent_approval".into(),
                    command: "Approve exact child call".into(),
                    rule: "explicit user approval".into(),
                    tool_call_id: call.id.clone(),
                    integr_config_path: None,
                })
                .collect(),
            vec![],
            Some(index),
        );
        session
            .user_interrupt_flag
            .store(true, std::sync::atomic::Ordering::SeqCst);
        drop(session);
        (parent, index, wrappers)
    }

    /// Keeps with the pause of the batch at `index` the chat's turn binding (catalog, mode, model
    /// and scope), as the turn's preflight keeps it with each batch it pauses: the approval resume
    /// then runs the batch as it was paused. A pause without one (a restored chat's) is admitted
    /// again on resume, and its gates apply: the provider does not declare `agent_approval`.
    #[cfg(test)]
    async fn keep_turn_binding(
        fixture: &Fixture,
        parent: &Arc<Mutex<crate::chat::types::ChatSession>>,
        index: usize,
    ) {
        let (thread, messages, calls, message_id) = {
            let session = parent.lock().await;
            let message = &session.messages[index];
            (
                session.thread.clone(),
                session.messages.clone(),
                message.tool_calls.clone().unwrap_or_default(),
                message.message_id.clone(),
            )
        };
        let admission = crate::chat::tools::admit_tool_batch(
            &fixture.app,
            parent,
            &thread,
            calls,
            &messages,
            &thread.mode,
            Some(thread.model.as_str()),
            &[],
            "",
            None,
        )
        .await;
        parent.lock().await.paused_tool_binding = Some((message_id, admission.binding));
    }

    #[tokio::test]
    async fn partial_user_decisions_bind_original_wrappers_and_never_grant_early() {
        for mutation in ["unchanged", "arguments", "tool", "removed"] {
            let fixture = fixture().await;
            let call = fixture.call("shell");
            let mut waiting = Box::pin(request(&fixture.app, &fixture.ccx, &call, "decision"));
            let first = fixture.waiting_for_decision(waiting.as_mut()).await;
            let mut second = first.clone();
            second.id = uuid::Uuid::new_v4().to_string();
            second.tool_call_id = "second-command".into();
            fixture
                .app
                .agent_approvals
                .register(second.clone(), now_ms())
                .unwrap();
            let (parent, index, wrappers) = pause_wrappers(&fixture, &[&first, &second]).await;
            // The turn asked: its pause keeps the binding the resume runs the wrappers under.
            keep_turn_binding(&fixture, &parent, index).await;
            let decision = crate::chat::types::ToolDecisionItem {
                tool_call_id: wrappers[0].id.clone(),
                accepted: true,
            };
            crate::chat::handle_tool_decisions_guarded(
                fixture.app.clone(),
                parent.clone(),
                &[decision.clone(), decision.clone()],
                None,
                "approval-test",
            )
            .await;
            assert_eq!(
                fixture.app.agent_approvals.consume_user_once(
                    "parent",
                    &first.id,
                    first.run_generation,
                    &wrappers[0].id,
                    now_ms(),
                ),
                Err(refact_work_core::ApprovalError::NotApproved)
            );
            assert_eq!(parent.lock().await.runtime.pause_reasons.len(), 1);
            assert_eq!(
                fixture.execution.state(),
                super::super::execution::ExecutionState::Parked
            );
            {
                let mut session = parent.lock().await;
                let calls = session.messages[index].tool_calls.as_mut().unwrap();
                match mutation {
                    "arguments" => {
                        calls[0].function.arguments =
                            serde_json::json!({"action":"approve", "request_id":second.id})
                                .to_string()
                    }
                    "tool" => calls[0].function = call.function.clone(),
                    "removed" => {
                        calls.remove(0);
                    }
                    _ => {}
                }
            }
            crate::chat::handle_tool_decisions_guarded(
                fixture.app.clone(),
                parent.clone(),
                &[crate::chat::types::ToolDecisionItem {
                    tool_call_id: wrappers[1].id.clone(),
                    accepted: true,
                }],
                None,
                "approval-test",
            )
            .await;
            assert_eq!(
                fixture.app.agent_approvals.wait_now(&first.id, now_ms()),
                Ok(if mutation == "unchanged" {
                    ApprovalDecision::Approved
                } else {
                    ApprovalDecision::Cancelled
                })
            );
            assert_eq!(
                fixture.app.agent_approvals.wait_now(&second.id, now_ms()),
                Ok(ApprovalDecision::Approved)
            );
            assert_eq!(waiting.await.unwrap(), mutation == "unchanged");
            crate::chat::handle_tool_decisions_guarded(
                fixture.app.clone(),
                parent.clone(),
                &[decision],
                None,
                "approval-test",
            )
            .await;
            let session = parent.lock().await;
            for wrapper in &wrappers {
                let count = session
                    .messages
                    .iter()
                    .filter(|message| message.role == "tool" && message.tool_call_id == wrapper.id)
                    .count();
                assert_eq!(
                    count,
                    usize::from(mutation != "removed" || wrapper.id != wrappers[0].id),
                    "{mutation}"
                );
            }
            assert!(session.approval_wrapper_calls.is_empty());
            assert!(!fixture.dir.path().join("approval.txt").exists());
        }
    }

    #[tokio::test]
    async fn conflicting_user_decisions_deny_once_in_either_order() {
        for reject_first in [false, true] {
            let fixture = fixture().await;
            let call = fixture.call("shell");
            let mut waiting = Box::pin(request(&fixture.app, &fixture.ccx, &call, "decision"));
            let pending = fixture.waiting_for_decision(waiting.as_mut()).await;
            let (parent, _, wrappers) = pause_wrappers(&fixture, &[&pending]).await;
            let decisions: Vec<_> = [!reject_first, reject_first, true]
                .into_iter()
                .map(|accepted| crate::chat::types::ToolDecisionItem {
                    tool_call_id: wrappers[0].id.clone(),
                    accepted,
                })
                .collect();
            crate::chat::handle_tool_decisions_guarded(
                fixture.app.clone(),
                parent.clone(),
                &decisions,
                None,
                "approval-test",
            )
            .await;
            assert_eq!(
                fixture.app.agent_approvals.wait_now(&pending.id, now_ms()),
                Ok(ApprovalDecision::Rejected)
            );
            assert!(!waiting.await.unwrap());
            assert_eq!(
                parent
                    .lock()
                    .await
                    .messages
                    .iter()
                    .filter(
                        |message| message.role == "tool" && message.tool_call_id == wrappers[0].id
                    )
                    .count(),
                1
            );
            assert!(!fixture.dir.path().join("approval.txt").exists());
        }
    }

    #[tokio::test]
    async fn restored_wrapper_has_no_implicit_user_authority() {
        let fixture = fixture().await;
        let call = fixture.call("shell");
        let mut waiting = Box::pin(request(&fixture.app, &fixture.ccx, &call, "decision"));
        let pending = fixture.waiting_for_decision(waiting.as_mut()).await;
        let (parent, _, wrappers) = pause_wrappers(&fixture, &[&pending]).await;
        {
            let mut session = parent.lock().await;
            let mut restored = crate::chat::types::ChatSession::new_with_trajectory(
                "parent".into(),
                session.messages.clone(),
                session.thread.clone(),
                session.created_at.clone(),
                None,
                vec![],
                None,
            );
            assert!(restored.approval_wrapper_calls.is_empty());
            restored.runtime = session.runtime.clone();
            restored.work_project_root = Some(fixture.dir.path().into());
            restored
                .user_interrupt_flag
                .store(true, std::sync::atomic::Ordering::SeqCst);
            *session = restored;
        }
        crate::chat::handle_tool_decisions_guarded(
            fixture.app.clone(),
            parent.clone(),
            &[crate::chat::types::ToolDecisionItem {
                tool_call_id: wrappers[0].id.clone(),
                accepted: true,
            }],
            None,
            "approval-test",
        )
        .await;
        assert_eq!(
            fixture.app.agent_approvals.wait_now(&pending.id, now_ms()),
            Err(refact_work_core::ApprovalError::NotApproved)
        );
        assert!(parent
            .lock()
            .await
            .messages
            .iter()
            .any(|message| message.tool_call_id == wrappers[0].id
                && message.tool_failed == Some(true)));
        drop(waiting);
        assert_eq!(fixture.app.work_scheduler.snapshot().outstanding, 0);
        assert!(!fixture.dir.path().join("approval.txt").exists());
    }

    #[tokio::test]
    async fn board_approval_cannot_survive_reassignment_or_cancelled_ownership() {
        for reassign in [false, true] {
            let fixture = board_fixture().await;
            let child_id = fixture.ccx.lock().await.chat_id.clone();
            let call = fixture.call("shell");
            let mut request = Box::pin(super::request(&fixture.app, &fixture.ccx, &call, "test"));
            let pending = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                loop {
                    assert!(futures::poll!(request.as_mut()).is_pending());
                    if fixture.execution.state() == super::super::execution::ExecutionState::Parked
                    {
                        if let Some(pending) = fixture
                            .app
                            .agent_approvals
                            .list_for_parent("parent", now_ms())
                            .first()
                            .cloned()
                        {
                            break pending;
                        }
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            if reassign {
                crate::tasks::storage::update_board_atomic(
                    fixture.app.gcx.clone(),
                    "approval-task",
                    |board| {
                        board.get_card_mut("card").unwrap().agent_chat_id =
                            Some("replacement".into());
                        Ok(())
                    },
                )
                .await
                .unwrap();
            } else {
                fixture.execution.cancel();
            }
            assert!(super::super::approval_target::ApprovalTarget::resolve(
                &fixture.app,
                &pending.child_work_id
            )
            .await
            .is_err());
            let parent = fixture
                .app
                .chat
                .sessions
                .read()
                .await
                .get("parent")
                .cloned()
                .unwrap();
            parent.lock().await.thread.auto_approve_dangerous_commands = true;
            let context = Arc::new(Mutex::new(
                AtCommandsContext::new_from_app(
                    fixture.app.clone(),
                    1000,
                    1,
                    false,
                    vec![],
                    "parent".into(),
                    None,
                    "test/model".into(),
                    None,
                    None,
                )
                .await,
            ));
            assert!(fixture
                .app
                .tool_registry
                .execute_tool(
                    &context,
                    "agent",
                    Some("test/model"),
                    "stale-approve",
                    "agent_approval",
                    serde_json::json!({"action":"approve", "request_id":pending.id})
                        .as_object()
                        .unwrap()
                        .clone(),
                )
                .await
                .is_err());
            assert_eq!(
                fixture.app.agent_approvals.wait_now(&pending.id, now_ms()),
                Err(refact_work_core::ApprovalError::NotApproved)
            );
            drop(request);
            assert!(!fixture.dir.path().join("approval.txt").exists());
            crate::tasks::admission::end(&child_id).await;
        }
    }

    #[tokio::test]
    async fn child_control_tools_are_reachable_in_parent_modes_without_widening_buddy() {
        let fixture = fixture().await;
        for mode in ["agent", "task_planner", "task_agent"] {
            let catalog = fixture
                .app
                .tool_registry
                .acquire_tool_catalog(mode, Some("test/model"), None)
                .await;
            for name in [
                "subagent",
                "agent_approval",
                "agent_lifecycle",
                "work_overview",
                "work_inspect",
            ] {
                assert!(
                    catalog.index.tools.iter().any(|tool| tool.name == name),
                    "{mode} cannot reach {name}"
                );
            }
        }
        let catalog = fixture
            .app
            .tool_registry
            .acquire_tool_catalog("buddy", Some("test/model"), None)
            .await;
        for name in ["subagent", "agent_approval", "agent_lifecycle"] {
            assert!(
                !catalog.index.tools.iter().any(|tool| tool.name == name),
                "unexpected {name} authority in buddy"
            );
        }
    }

    #[tokio::test]
    async fn auto_approve_wrapper_requires_current_consent_and_cannot_expand_tool_authority() {
        let fixture = fixture().await;
        let call = fixture.call("shell");
        let mut future = Box::pin(request(&fixture.app, &fixture.ccx, &call, "needs decision"));
        let pending = fixture.waiting_for_decision(future.as_mut()).await;
        let parent_ccx = Arc::new(Mutex::new(
            AtCommandsContext::new_from_app(
                fixture.app.clone(),
                4096,
                10,
                false,
                vec![],
                "parent".into(),
                None,
                "test/model".into(),
                None,
                None,
            )
            .await,
        ));
        let args = serde_json::json!({"action":"approve", "request_id":pending.id})
            .as_object()
            .unwrap()
            .clone();
        let wrapper: ChatToolCall = serde_json::from_value(serde_json::json!({
            "id":"wrapper", "type":"function", "function":{
                "name":"agent_approval", "arguments":serde_json::to_string(&args).unwrap()
            }
        }))
        .unwrap();
        let parent_session = fixture
            .app
            .chat
            .sessions
            .read()
            .await
            .get("parent")
            .cloned()
            .unwrap();
        let thread = parent_session.lock().await.thread.clone();
        let (asks, denials) = crate::chat::tools::check_tools_confirmation(
            fixture.app.clone(),
            &[wrapper.clone()],
            &[],
            &thread,
            None,
            "agent",
            Some("test/model"),
            &[],
            "test",
        )
        .await;
        assert!(denials.is_empty(), "{denials:?}");
        assert_eq!(asks.len(), 1);
        assert_eq!(asks[0].tool_call_id, "wrapper");
        let error = match fixture
            .app
            .tool_registry
            .execute_tool(
                &parent_ccx,
                "agent",
                Some("test/model"),
                "wrapper",
                "agent_approval",
                args.clone(),
            )
            .await
        {
            Err(error) => error,
            Ok(None) => panic!("agent_approval is absent from the public agent catalog"),
            Ok(Some(result)) => panic!(
                "agent_approval executed without a user grant: {:?}",
                result
                    .messages
                    .iter()
                    .map(|message| message.content.content_text_only())
                    .collect::<Vec<_>>()
            ),
        };
        assert!(error.contains("explicit user approval"), "{error}");
        assert_eq!(
            fixture.app.agent_approvals.wait_now(&pending.id, now_ms()),
            Err(refact_work_core::ApprovalError::NotApproved)
        );
        parent_session
            .lock()
            .await
            .thread
            .auto_approve_dangerous_commands = true;
        let thread = parent_session.lock().await.thread.clone();
        let mut protected = vec![wrapper];
        for (name, args) in [
            (
                "agent_lifecycle",
                serde_json::json!({"agent_id": fixture.agent_id, "action": "close"}),
            ),
            (
                "pause",
                serde_json::json!({"target":{"kind":"child", "agent_id":fixture.agent_id}, "expected_run_generation":fixture.generation}),
            ),
            (
                "resume",
                serde_json::json!({"target":{"kind":"child", "agent_id":fixture.agent_id}, "expected_run_generation":fixture.generation}),
            ),
        ] {
            protected.push(serde_json::from_value(serde_json::json!({
                "id":name, "type":"function", "function":{"name":name, "arguments":args.to_string()}
            })).unwrap());
        }
        let (asks, denials) = crate::chat::tools::check_tools_confirmation(
            fixture.app.clone(),
            &protected,
            &[],
            &thread,
            None,
            "agent",
            Some("test/model"),
            &[],
            "test",
        )
        .await;
        assert!(asks.is_empty(), "{asks:?}");
        assert!(denials.is_empty(), "{denials:?}");
        let mut foreign = crate::chat::types::ChatSession::new("foreign".into());
        foreign.thread.auto_approve_dangerous_commands = true;
        fixture
            .app
            .chat
            .sessions
            .write()
            .await
            .insert("foreign".into(), Arc::new(Mutex::new(foreign)));
        parent_ccx.lock().await.chat_id = "foreign".into();
        assert!(fixture
            .app
            .tool_registry
            .execute_tool(
                &parent_ccx,
                "agent",
                Some("test/model"),
                "wrapper",
                "agent_approval",
                args.clone(),
            )
            .await
            .err()
            .unwrap()
            .contains("NotOwner"));
        parent_ccx.lock().await.chat_id = "parent".into();
        parent_session
            .lock()
            .await
            .thread
            .auto_approve_dangerous_commands = false;
        assert!(fixture
            .app
            .tool_registry
            .execute_tool(
                &parent_ccx,
                "agent",
                Some("test/model"),
                "wrapper",
                "agent_approval",
                args.clone(),
            )
            .await
            .err()
            .unwrap()
            .contains("explicit user approval"));
        parent_session
            .lock()
            .await
            .thread
            .auto_approve_dangerous_commands = true;
        let parent = fixture
            .app
            .chat
            .sessions
            .read()
            .await
            .get("parent")
            .cloned()
            .unwrap();
        parent.lock().await.active_command.allowed_tools = vec!["cat".into()];
        assert!(fixture
            .app
            .tool_registry
            .execute_tool(
                &parent_ccx,
                "agent",
                Some("test/model"),
                "wrapper",
                "agent_approval",
                args.clone()
            )
            .await
            .err()
            .unwrap()
            .contains("not authorized"));
        parent.lock().await.active_command.allowed_tools.clear();
        let approved = fixture
            .app
            .tool_registry
            .execute_tool(
                &parent_ccx,
                "agent",
                Some("test/model"),
                "wrapper",
                "agent_approval",
                args.clone(),
            )
            .await
            .unwrap()
            .unwrap();
        let response: serde_json::Value =
            serde_json::from_str(&approved.messages[0].content.content_text_only()).unwrap();
        assert_eq!(response["decision"], "approved");
        assert_eq!(response["approval_source"], "parent_policy");
        assert!(future.await.unwrap());
        let repeated = fixture
            .app
            .tool_registry
            .execute_tool(
                &parent_ccx,
                "agent",
                Some("test/model"),
                "wrapper",
                "agent_approval",
                args,
            )
            .await
            .unwrap()
            .unwrap();
        assert!(repeated.messages[0]
            .content
            .content_text_only()
            .contains("already_decided"));
        for (state, expected) in [
            (ApprovalDecision::Rejected, "no longer pending"),
            (ApprovalDecision::Expired, "expired"),
        ] {
            let mut terminal = pending.clone();
            terminal.id = format!("terminal-{state:?}");
            terminal.tool_call_id = terminal.id.clone();
            terminal.created_at = now_ms();
            terminal.expires_at = terminal.created_at + 60_000;
            fixture
                .app
                .agent_approvals
                .register(terminal.clone(), now_ms())
                .unwrap();
            if state == ApprovalDecision::Rejected {
                fixture
                    .app
                    .agent_approvals
                    .decide("parent", fixture.generation, &terminal.id, false, now_ms())
                    .unwrap();
            } else {
                fixture.app.agent_approvals.expire(terminal.expires_at);
            }
            assert_eq!(
                fixture.app.agent_approvals.wait_now(&terminal.id, now_ms()),
                Ok(state)
            );
            assert!(fixture
                .app
                .tool_registry
                .execute_tool(
                    &parent_ccx,
                    "agent",
                    Some("test/model"),
                    "terminal-wrapper",
                    "agent_approval",
                    serde_json::json!({"action":"approve", "request_id":terminal.id})
                        .as_object()
                        .unwrap()
                        .clone(),
                )
                .await
                .err()
                .unwrap()
                .contains(expected));
            assert_eq!(
                fixture.app.agent_approvals.wait_now(&terminal.id, now_ms()),
                Ok(state)
            );
        }
        assert!(!fixture.dir.path().join("approval.txt").exists());
    }
}

#[cfg(test)]
mod thread_fork_tests {
    use super::*;

    const FORK: &str = "collab-run1-p0-t1";

    async fn app_with_main() -> AppState {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let mut main = crate::chat::types::ChatSession::new("main".into());
        main.set_runtime_state(crate::chat::types::SessionState::Generating, None);
        app.chat
            .sessions
            .write()
            .await
            .insert("main".into(), Arc::new(Mutex::new(main)));
        app
    }

    async fn context(app: &AppState, chat_id: &str) -> Arc<Mutex<AtCommandsContext>> {
        Arc::new(Mutex::new(
            AtCommandsContext::new_from_app(
                app.clone(),
                8192,
                10,
                false,
                vec![],
                chat_id.into(),
                Some("main".into()),
                "test/model".into(),
                None,
                None,
            )
            .await,
        ))
    }

    fn call() -> ChatToolCall {
        serde_json::from_value(
            serde_json::json!({"id":"native","type":"function","function":{
                "name":"shell","arguments":serde_json::json!({"command":"echo hi"}).to_string()
            }}),
        )
        .unwrap()
    }

    /// The main chat a fork was asked from hears nothing of the fork's approvals.
    async fn main_untouched(app: &AppState) {
        let main = app.chat.sessions.read().await["main"].clone();
        let main = main.lock().await;
        assert!(main.messages.is_empty());
        assert!(main.runtime.python_approvals.is_empty());
        assert_eq!(
            main.runtime.state,
            crate::chat::types::SessionState::Generating
        );
        assert!(app
            .agent_approvals
            .list_for_parent("main", now_ms())
            .is_empty());
        assert!(app.chat.sessions.read().await.get(FORK).is_none());
    }

    #[tokio::test]
    async fn fork_confirmations_are_answered_by_the_thread_only() {
        for (answer, expected) in [
            (Some(Ok(true)), Ok(true)),
            (Some(Ok(false)), Ok(false)),
            (
                Some(Err("approval was taken over".to_string())),
                Err("approval was taken over".to_string()),
            ),
            (None, Err(APPROVAL_CANCELLED.to_string())),
        ] {
            let app = app_with_main().await;
            let ccx = context(&app, FORK).await;
            // A spoofed agent identity on a fork still cannot reach a parent.
            ccx.lock().await.background_agent_id = Some("agent-of-main".into());
            let stub = ThreadApprovalStub::answering(answer.clone());
            let result = THREAD_APPROVAL_STUB
                .scope(stub.clone(), request(&app, &ccx, &call(), "confirm shell"))
                .await;
            assert_eq!(result, expected, "{answer:?}");
            assert_eq!(
                stub.asked(),
                vec![(
                    FORK.to_string(),
                    "native".to_string(),
                    "confirm shell".to_string()
                )]
            );
            assert!(ccx.lock().await.approved_executions.is_empty());
            main_untouched(&app).await;
        }
    }

    #[tokio::test]
    async fn cancelled_forks_drop_their_thread_request() {
        for stop in ["already cancelled", "fork cancelled", "engine shutdown"] {
            let app = app_with_main().await;
            let ccx = context(&app, FORK).await;
            let (answer, stub) = ThreadApprovalStub::waiting();
            if stop == "already cancelled" {
                ccx.lock().await.execution_cancellation.cancel();
            }
            let call = call();
            let result = THREAD_APPROVAL_STUB
                .scope(stub.clone(), async {
                    let mut waiting = std::pin::pin!(request_with_parking(
                        &app,
                        &ccx,
                        &call,
                        "confirm shell",
                        false
                    ));
                    if stop != "already cancelled" {
                        tokio::select! {
                            _ = stub.entered.notified() => {}
                            result = &mut waiting => panic!("{stop}: ended before the thread asked: {result:?}"),
                        }
                        if stop == "fork cancelled" {
                            ccx.lock().await.execution_cancellation.cancel();
                        } else {
                            app.gcx.shutdown.cancel();
                        }
                    }
                    tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
                        .await
                        .expect("a cancelled approval ends")
                })
                .await;
            assert_eq!(result, Err(APPROVAL_CANCELLED.to_string()), "{stop}");
            if stop == "already cancelled" {
                assert!(stub.asked().is_empty());
            } else {
                assert_eq!(
                    stub.abandoned.load(std::sync::atomic::Ordering::SeqCst),
                    1,
                    "{stop}"
                );
                assert!(answer.send(Some(Ok(true))).is_err(), "{stop}");
            }
            main_untouched(&app).await;
        }
    }

    #[tokio::test]
    async fn other_chats_keep_their_own_approval_route() {
        let app = app_with_main().await;
        let ccx = context(&app, "main").await;
        let stub = ThreadApprovalStub::answering(Some(Ok(true)));
        assert!(THREAD_APPROVAL_STUB
            .scope(
                stub.clone(),
                thread_fork_approval(&app, &ccx, &call(), "confirm shell")
            )
            .await
            .is_none());
        // Without an agent or board identity the usual route refuses as it always did.
        let result = THREAD_APPROVAL_STUB
            .scope(stub.clone(), request(&app, &ccx, &call(), "confirm shell"))
            .await;
        assert!(result.is_err());
        assert!(stub.asked().is_empty());
    }
}
