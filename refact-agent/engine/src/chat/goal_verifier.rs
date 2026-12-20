use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::json;
use tokio::sync::Mutex as AMutex;
use uuid::Uuid;

use crate::app_state::AppState;
use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::{
    ChatContent, ChatMessage, ChatMeta, ChatToolCall, ChatUsage, SamplingParameters,
};
use crate::chat::evidence::{
    evaluate_goal_gates, measured_criterion_verdicts, specs_from_criteria, unexecuted_record,
    EvidenceContext, EvidenceDefaults, EvidenceRecord, EvidenceService, EvidenceVerdict, GateBlock,
    GateOutcome, SystemEvidenceRunner, VerificationSpec,
};
use std::future::Future;
use crate::chat::internal_roles::{self, EventSubkind};
use crate::chat::prepare::{prepare_chat_passthrough, ChatPrepareOptions, PrepareOutcome, ToolChoice};
use crate::chat::prompts::{
    base_system_message, tool_availability_notice, BASE_SYSTEM_PROMPT, TOOL_AVAILABILITY_MARKER,
};
use crate::chat::stream_core::{
    normalize_tool_call_with_finish, run_llm_stream, ChoiceFinal, LlmStreamOutcome,
    StreamCollector, StreamRunParams, ABORT_ERROR_MESSAGE,
};
use crate::chat::types::*;
use crate::chat::tools::{
    check_tools_confirmation, execute_tools, provider_tool_declaration_denial,
    provider_tool_rejection_result, ExecuteToolsOptions,
};
use crate::chat::verifier_diff::git_head_commit;
use crate::chat::verify_cmd::VerifyCommandPolicy;
use crate::constants::CHAT_TOP_N;
use crate::global_context::GlobalContext;
use crate::llm::params::CacheControl;
use crate::scratchpad_abstract::HasTokenizerAndEot;
use crate::tasks::types::VerificationOutcome;
use crate::tools::tools_list::{chat_execution_catalog, provider_tool_descriptions};
use crate::worktrees::scope::ExecutionScope;
use crate::yaml_configs::mode_scope::ScopeBinding;
use refact_python_catalog::PYTHON_TOOL_NAME;
use refact_tool_api::ToolDesc;

const GOAL_VERIFIER_SOURCE: &str = "chat.goal_verifier";
const CARD_FINISH_SOURCE: &str = "chat.card_finish";
pub(crate) const INCONCLUSIVE: &str = "Verifier returned no usable verdict. The goal is unverified; retry validation after the 5-minute cooldown, not by resubmitting completion.";
const GOAL_VERIFIER_MAX_TOKENS: usize = 1024;
const GOAL_VERIFIER_TOOL_ROUND_TOKENS: usize = GOAL_VERIFIER_MAX_TOKENS / 2;
const GOAL_VERIFIER_BLOCKED_BACKOFF_MS: u64 = 300_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoalVerdict {
    Inconclusive,
    Met,
    Unmet(Vec<String>),
    /// Blocked on a named subject rather than on work. Carries what settles it,
    /// so waiting can never be confused with being stuck.
    Wait(GoalWait),
}

/// What an in-flight verification job forked from. A verdict is applied only
/// while all three still hold: the goal status epoch, the trajectory the judge
/// read, and the generation pause/snooze/cancellation bump.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GoalVerificationFork {
    pub epoch: Option<u64>,
    pub trajectory_version: u64,
    pub generation: u64,
    pub goal_revision: u64,
    pub owner_revision: u64,
}

impl GoalVerificationFork {
    pub fn capture(session: &ChatSession) -> Self {
        Self {
            epoch: Some(session.goal_verifier_ledger_seq()),
            trajectory_version: session.verifier_trajectory_revision,
            generation: session.goal_verification_generation(),
            goal_revision: crate::chat::goal_role::goal_revision(session),
            owner_revision: session.goal_verifier_owner_revision(),
        }
    }

    #[cfg(test)]
    pub fn at(session: &ChatSession, epoch: Option<u64>) -> Self {
        Self {
            epoch,
            ..Self::capture(session)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalVerifierReply {
    pub verdict: GoalVerdict,
    pub verifier_reply: String,
    pub tokens: u64,
    pub criteria_verdicts: Vec<CriterionVerdict>,
}

/// The executed half of goal verification: what the goal's criteria declared, what
/// running them produced, and what the gates make of it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GoalEvidence {
    pub specs: Vec<VerificationSpec>,
    pub records: Vec<EvidenceRecord>,
    pub gates: GateOutcome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoalVerificationBegin {
    Started,
    Blocked,
    NoActiveGoal,
    BudgetExhausted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoalVerificationApplyOutcome {
    Unavailable,
    Finalized,
    Rearmed,
    Continued,
    Stalled,
    Waiting,
    Superseded,
    NoGoal,
    Sealed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoalCompletionGateOutcome {
    Passthrough,
    Finalized,
    Rearmed,
    Waiting,
    BudgetExhausted(GoalStatus),
    VerificationUnavailable,
    VerificationStalled,
    Aborted,
}

fn epoch_ms_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

pub fn should_verify_goal_on_done(session: &ChatSession) -> bool {
    session.goal.as_ref().is_some_and(|goal| {
        goal.active
            && matches!(
                goal.status,
                GoalStatus::Active | GoalStatus::BudgetExhausted | GoalStatus::NoProgress
            )
    })
}

pub fn begin_goal_verification_if_needed(session: &mut ChatSession) -> GoalVerificationBegin {
    let Some(goal) = session.goal.as_ref() else {
        return GoalVerificationBegin::NoActiveGoal;
    };
    if !goal.active {
        return GoalVerificationBegin::NoActiveGoal;
    }
    if matches!(
        goal.status,
        GoalStatus::BudgetExhausted | GoalStatus::NoProgress
    ) {
        return GoalVerificationBegin::BudgetExhausted;
    }
    if goal.status != GoalStatus::Active {
        return GoalVerificationBegin::NoActiveGoal;
    }
    if goal.goal_budget_exhausted() {
        return GoalVerificationBegin::BudgetExhausted;
    }
    if session
        .goal_verification_blocked_until_ms
        .is_some_and(|until| epoch_ms_now() < until)
    {
        return GoalVerificationBegin::Blocked;
    }
    session.goal_set_status(GoalStatus::Verifying);
    GoalVerificationBegin::Started
}

pub async fn verify_goal_before_completion(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
    trigger: &str,
) -> GoalCompletionGateOutcome {
    verify_goal_before_completion_with_request(app, session_arc, trigger, None).await
}

async fn adopted_goal_not_running(session_arc: &Arc<AMutex<ChatSession>>) -> bool {
    let session = session_arc.lock().await;
    session.project_goal_custody.is_some() && session.project_goal_run.is_none()
}

pub(crate) async fn verify_goal_before_completion_with_request(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
    trigger: &str,
    request_id: Option<&str>,
) -> GoalCompletionGateOutcome {
    if request_id.is_some() {
        let mut session = session_arc.lock().await;
        crate::feeds::delivery::withdraw_stale_wakes(&app, &mut session);
        session.drain_pending_deliveries();
    }
    if adopted_goal_not_running(&session_arc).await {
        tracing::debug!("durable adopted goal verification is not enabled");
        return GoalCompletionGateOutcome::VerificationUnavailable;
    }
    match crate::tasks::goal::hydrate_session_task_goal_for_pursuit(app.gcx.clone(), &session_arc)
        .await
    {
        Ok(true) => {}
        Ok(false) => return GoalCompletionGateOutcome::Passthrough,
        Err(error) => {
            tracing::warn!(%error, "Task goal verification hydration refused");
            return GoalCompletionGateOutcome::VerificationUnavailable;
        }
    }
    let chat_id = session_arc.lock().await.chat_id.clone();
    if crate::agents::seal::is_sealed(&app, &chat_id).await {
        return GoalCompletionGateOutcome::Passthrough;
    }
    let (begin, fork) = {
        let mut session = session_arc.lock().await;
        if request_id
            .is_some_and(|id| super::goal_completion::current_request(&session, id).is_none())
        {
            return GoalCompletionGateOutcome::Passthrough;
        }
        let begin = begin_goal_verification_if_needed(&mut session);
        let fork = GoalVerificationFork::capture(&session);
        (begin, fork)
    };
    match begin {
        GoalVerificationBegin::Started => {}
        GoalVerificationBegin::Blocked => {
            return GoalCompletionGateOutcome::VerificationUnavailable
        }
        GoalVerificationBegin::BudgetExhausted => {
            let mut session = session_arc.lock().await;
            let status = apply_goal_budget_exhausted_terminal(&mut session, trigger)
                .unwrap_or(GoalStatus::BudgetExhausted);
            return GoalCompletionGateOutcome::BudgetExhausted(status);
        }
        GoalVerificationBegin::NoActiveGoal => return GoalCompletionGateOutcome::Passthrough,
    }
    {
        let session = session_arc.lock().await;
        if session.user_interrupt_flag.load(Ordering::SeqCst) {
            drop(session);
            abort_goal_verification(session_arc.clone()).await;
            return GoalCompletionGateOutcome::Aborted;
        }
    }

    let reply = match run_goal_verification(app.clone(), session_arc.clone()).await {
        Ok(reply) => reply,
        Err(error) => {
            if crate::agents::seal::is_sealed(&app, &chat_id).await {
                return GoalCompletionGateOutcome::Passthrough;
            }
            let aborted = {
                let session = session_arc.lock().await;
                session.user_interrupt_flag.load(Ordering::SeqCst) || error == ABORT_ERROR_MESSAGE
            };
            if aborted {
                abort_goal_verification(session_arc.clone()).await;
                return GoalCompletionGateOutcome::Aborted;
            }
            let mut session = session_arc.lock().await;
            return handle_verifier_failure(&mut session, trigger, &error);
        }
    };

    {
        let session = session_arc.lock().await;
        if session.user_interrupt_flag.load(Ordering::SeqCst) {
            drop(session);
            abort_goal_verification(session_arc.clone()).await;
            return GoalCompletionGateOutcome::Aborted;
        }
    }

    let outcome = apply_goal_verdict_for_chat(
        &app,
        &session_arc,
        trigger,
        reply,
        fork,
        PushMode::Append,
        request_id,
    )
    .await;
    if outcome == GoalVerificationApplyOutcome::Waiting {
        crate::chat::goal_wait::begin_goal_wait_park(app, session_arc).await;
    }
    match outcome {
        GoalVerificationApplyOutcome::Unavailable => {
            GoalCompletionGateOutcome::VerificationUnavailable
        }
        GoalVerificationApplyOutcome::Finalized => GoalCompletionGateOutcome::Finalized,
        GoalVerificationApplyOutcome::Rearmed => GoalCompletionGateOutcome::Rearmed,
        GoalVerificationApplyOutcome::Continued => GoalCompletionGateOutcome::Rearmed,
        GoalVerificationApplyOutcome::Stalled => GoalCompletionGateOutcome::VerificationStalled,
        GoalVerificationApplyOutcome::Waiting => GoalCompletionGateOutcome::Waiting,
        GoalVerificationApplyOutcome::Superseded => GoalCompletionGateOutcome::Rearmed,
        GoalVerificationApplyOutcome::NoGoal => GoalCompletionGateOutcome::Passthrough,
        GoalVerificationApplyOutcome::Sealed => GoalCompletionGateOutcome::Passthrough,
    }
}

pub fn handle_verifier_failure(
    session: &mut ChatSession,
    trigger: &str,
    error: &str,
) -> GoalCompletionGateOutcome {
    handle_verifier_failure_with_delivery(session, trigger, error, PushMode::Append, None)
}

pub fn handle_verifier_failure_with_delivery(
    session: &mut ChatSession,
    trigger: &str,
    error: &str,
    push: PushMode,
    tool_call_id: Option<&str>,
) -> GoalCompletionGateOutcome {
    let at_ms = epoch_ms_now();
    if session.goal_status == Some(GoalStatus::Verifying) {
        session.goal_set_status(GoalStatus::Active);
    }
    session.goal_verification_blocked_until_ms =
        Some(at_ms.saturating_add(GOAL_VERIFIER_BLOCKED_BACKOFF_MS));
    let reason = crate::llm::safe_truncate(error, 200);
    let event = internal_roles::event(
        EventSubkind::GoalPursuit,
        GOAL_VERIFIER_SOURCE,
        json!({"kind": "verification_blocked", "trigger": trigger, "at_ms": at_ms}),
        format!("Goal verification unavailable: {reason}"),
    );
    deliver_verifier_event(session, event, push, tool_call_id, false);
    GoalCompletionGateOutcome::VerificationUnavailable
}

fn apply_goal_budget_exhausted_terminal(
    session: &mut ChatSession,
    trigger: &str,
) -> Option<GoalStatus> {
    let at_ms = epoch_ms_now();
    let goal = session.goal.as_ref()?;
    let status = if matches!(
        goal.status,
        GoalStatus::BudgetExhausted | GoalStatus::NoProgress
    ) {
        goal.status
    } else {
        goal.goal_budget_exhaustion_status_at(at_ms)
            .unwrap_or(GoalStatus::BudgetExhausted)
    };
    let kind = terminal_goal_kind(status);
    let already_recorded = session.goal.as_ref().is_some_and(|goal| {
        goal.events
            .iter()
            .any(|event| event.kind == "goal_pursuit" && event.text.contains(kind))
    });
    session.goal_set_status(status);
    if !already_recorded {
        let message = goal_budget_exhausted_terminal_event(status, trigger, at_ms);
        session.goal_push_event(GoalEvent {
            at_ms,
            kind: "goal_pursuit".to_string(),
            text: message.content.content_text_only(),
        });
        deliver_verifier_event(session, message, PushMode::Append, None, false);
    }
    session.set_runtime_state(SessionState::Completed, None);
    Some(status)
}

fn terminal_goal_kind(status: GoalStatus) -> &'static str {
    match status {
        GoalStatus::NoProgress => "no_progress",
        _ => "budget_exhausted",
    }
}

fn goal_budget_exhausted_terminal_event(
    status: GoalStatus,
    trigger: &str,
    at_ms: u64,
) -> ChatMessage {
    let kind = terminal_goal_kind(status);
    internal_roles::event(
        EventSubkind::GoalPursuit,
        GOAL_VERIFIER_SOURCE,
        json!({
            "kind": kind,
            "trigger": trigger,
            "at_ms": at_ms,
        }),
        format!("Goal pursuit stopped before completion: {kind}."),
    )
}

async fn abort_goal_verification(session_arc: Arc<AMutex<ChatSession>>) {
    let mut session = session_arc.lock().await;
    if session.goal_status == Some(GoalStatus::Verifying) {
        session.goal_set_status(GoalStatus::Active);
    }
    session.set_runtime_state(SessionState::Idle, None);
}

pub fn goal_verification_message(goal_text: &str, criteria: &[GoalCriterion]) -> ChatMessage {
    let criteria_block = if criteria.is_empty() {
        String::new()
    } else {
        let list = criteria
            .iter()
            .map(|criterion| {
                let hint = criterion
                    .verify_hint
                    .as_deref()
                    .map(|hint| format!(" (verify: {hint})"))
                    .unwrap_or_default();
                format!("- [{}] {}{}", criterion.id, criterion.text, hint)
            })
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "\n\nStructured criteria:\n{list}\n\nFor EACH criterion also output a line `CRITERION <id>: MET` or `CRITERION <id>: UNMET — <short note>`."
        )
    };
    ChatMessage {
        message_id: Uuid::new_v4().to_string(),
        role: "user".to_string(),
        content: ChatContent::SimpleText(format!(
            "[goal verification]\n\nSynthesized goal:\n{goal_text}\n\nAcceptance criteria:\nUse every explicit criterion in the synthesized goal above.{criteria_block}\n\nJudge ONLY whether the work so far FULLY satisfies the goal and every criterion. Respond EXACTLY: first line `GOAL: MET` or `GOAL: UNMET`; if UNMET, a bullet list of unmet requirements.\n\nIf the remaining work is blocked on something that settles on its own, answer instead `GOAL: WAIT process:<id>` / `agent:<id>` / `event:<name>` / `deadline:<epoch_ms>`, optionally followed by ` until <epoch_ms>`. A bare `GOAL: WAIT` is not accepted."
        )),
        extra: serde_json::Map::from_iter([(
            "goal_verification".to_string(),
            json!({"hidden": true}),
        )]),
        ..Default::default()
    }
}

pub fn parse_goal_verdict(answer: &str, tool_called: bool) -> GoalVerdict {
    if tool_called {
        return GoalVerdict::Inconclusive;
    }
    let mut lines = answer
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let Some(first) = lines.next() else {
        return GoalVerdict::Inconclusive;
    };
    if first.eq_ignore_ascii_case("GOAL: MET") {
        return GoalVerdict::Met;
    }
    if let Some(wait) = parse_goal_wait(first) {
        return GoalVerdict::Wait(wait);
    }
    if first.eq_ignore_ascii_case("GOAL: UNMET") {
        let criteria_verdicts = parse_criteria_verdicts(answer);
        let gaps = lines
            .filter(|line| !line.starts_with("CRITERION "))
            .map(|line| line.trim_start_matches(['-', '*', '•', ' ']).trim())
            .filter(|line| !line.is_empty())
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        if !gaps.is_empty() {
            GoalVerdict::Unmet(gaps)
        } else {
            let criterion_gaps = criteria_verdicts
                .into_iter()
                .filter(|criterion| !criterion.met)
                .map(|criterion| {
                    if criterion.note.is_empty() {
                        format!("{}: unmet", criterion.id)
                    } else {
                        format!("{}: {}", criterion.id, criterion.note)
                    }
                })
                .collect::<Vec<_>>();
            if criterion_gaps.is_empty() {
                GoalVerdict::Inconclusive
            } else {
                GoalVerdict::Unmet(criterion_gaps)
            }
        }
    } else {
        GoalVerdict::Inconclusive
    }
}

fn strip_prefix_ignore_case<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    let head = line.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &line[prefix.len()..])
}

/// `GOAL: WAIT <kind>:<id> [until <epoch_ms>]`. A wait with no typed subject is
/// rejected here so it falls through to an inconclusive verdict — "waiting" on
/// nothing is indistinguishable from being stuck.
pub fn parse_goal_wait(line: &str) -> Option<GoalWait> {
    let rest = strip_prefix_ignore_case(line.trim(), "GOAL: WAIT")?.trim();
    let (token, deadline_ms) = match rest.split_once(" until ") {
        Some((token, until)) => (token.trim(), until.trim().parse::<u64>().ok()),
        None => (rest, None),
    };
    let (kind, value) = token.split_once(':')?;
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let subject = match kind.trim().to_ascii_lowercase().as_str() {
        "process" => GoalWaitSubject::Process {
            process_id: value.to_string(),
        },
        "agent" | "child" => GoalWaitSubject::Child {
            agent_id: value.to_string(),
        },
        "event" => GoalWaitSubject::Event {
            name: value.to_string(),
        },
        "deadline" => GoalWaitSubject::Deadline {
            until_ms: value.parse().ok()?,
        },
        _ => return None,
    };
    Some(GoalWait::new(subject, deadline_ms))
}

pub fn parse_criteria_verdicts(answer: &str) -> Vec<CriterionVerdict> {
    answer
        .lines()
        .filter_map(|line| {
            let rest = line.trim().strip_prefix("CRITERION ")?;
            let (id, verdict) = rest.split_once(':')?;
            let verdict = verdict.trim();
            let (met, note) = if let Some(note) = verdict.strip_prefix("UNMET") {
                (false, note)
            } else if let Some(note) = verdict.strip_prefix("MET") {
                (true, note)
            } else {
                return None;
            };
            Some(CriterionVerdict {
                id: id.trim().trim_matches(['[', ']']).to_string(),
                met,
                note: note.trim_start_matches(['—', '-', ':', ' ']).to_string(),
                source: VerdictSource::Judged,
                evidence: None,
            })
        })
        .collect()
}

struct GoalVerifierCollector;

impl StreamCollector for GoalVerifierCollector {
    fn on_delta_ops(&mut self, _choice_idx: usize, _ops: Vec<DeltaOp>) {}
    fn on_usage(&mut self, _usage: &ChatUsage) {}
    fn on_finish(&mut self, _choice_idx: usize, _finish_reason: Option<String>) {}
}

struct GoalVerifierPrepareInputs {
    thread: ThreadParams,
    messages: Vec<ChatMessage>,
    chat_id: String,
    tools: Vec<ToolDesc>,
    sampling_parameters: SamplingParameters,
    options: ChatPrepareOptions,
}

fn goal_text_for_verifier(session: &ChatSession) -> Result<String, String> {
    crate::chat::goal_role::try_synthesize_current_goal(session)?
        .or_else(|| session.goal.as_ref().map(|goal| goal.content.clone()))
        .ok_or_else(|| "no active goal to verify".to_string())
}

fn verifier_sampling_parameters(thread: &ThreadParams) -> SamplingParameters {
    SamplingParameters {
        max_new_tokens: GOAL_VERIFIER_MAX_TOKENS,
        temperature: Some(0.0),
        boost_reasoning: false,
        reasoning_effort: thread
            .reasoning_effort
            .as_ref()
            .and_then(|s| match s.as_str() {
                "low" => Some(crate::call_validation::ReasoningEffort::Low),
                "medium" => Some(crate::call_validation::ReasoningEffort::Medium),
                "high" => Some(crate::call_validation::ReasoningEffort::High),
                "xhigh" => Some(crate::call_validation::ReasoningEffort::XHigh),
                "max" => Some(crate::call_validation::ReasoningEffort::Max),
                _ => None,
            }),
        thinking_budget: thread.thinking_budget,
        ..Default::default()
    }
}

fn goal_verifier_prepare_inputs_from_parts(
    mut thread: ThreadParams,
    mut messages: Vec<ChatMessage>,
    goal_text: String,
    criteria: Vec<GoalCriterion>,
    chat_id: String,
    supports_tools: bool,
) -> GoalVerifierPrepareInputs {
    // Verifier requests are independent of the parent's frozen prompt and provider state.
    // Carry its instructions and evidence forward as context, never as another system prompt.
    messages.retain(|message| {
        message.tool_call_id != TOOL_AVAILABILITY_MARKER
            && !(message.role == "system"
                && matches!(&message.content, ChatContent::SimpleText(text) if text == BASE_SYSTEM_PROMPT))
    });
    for message in &mut messages {
        if message.role == "system" {
            message.role = "cd_instruction".into();
        }
    }
    messages.insert(0, base_system_message());
    let tool_names = if supports_tools {
        HashSet::from([PYTHON_TOOL_NAME.to_owned()])
    } else {
        HashSet::new()
    };
    messages.push(tool_availability_notice(&tool_names));
    if supports_tools {
        messages.push(ChatMessage::new(
            "cd_instruction".into(),
            "For this verification only, you may make one foreground Python tool round for computations on the supplied evidence. No host tools or delegation are available. Finish with the requested verdict.".into(),
        ));
    }
    messages.push(goal_verification_message(&goal_text, &criteria));
    thread.frozen_request_prefix = None;
    thread.previous_response_id = None;
    thread.max_tokens = Some(GOAL_VERIFIER_MAX_TOKENS);
    thread.temperature = Some(0.0);
    let mut sampling_parameters = verifier_sampling_parameters(&thread);
    if supports_tools {
        sampling_parameters.max_new_tokens = GOAL_VERIFIER_TOOL_ROUND_TOKENS;
    }
    let tools = provider_tool_descriptions(supports_tools).to_vec();
    let options = ChatPrepareOptions {
        prepend_system_prompt: false,
        allow_at_commands: false,
        allow_tool_prerun: false,
        supports_tools,
        tool_choice: supports_tools.then_some(ToolChoice::Auto),
        parallel_tool_calls: Some(false),
        cache_control: CacheControl::Ephemeral,
        code_mode_execution_tools: Some(
            tools
                .iter()
                .filter(|tool| tool_names.contains(&tool.name))
                .cloned()
                .collect(),
        ),
        ..Default::default()
    };
    GoalVerifierPrepareInputs {
        thread,
        messages,
        chat_id,
        tools,
        sampling_parameters,
        options,
    }
}

fn deliver_verifier_event(
    session: &mut ChatSession,
    event: ChatMessage,
    push: PushMode,
    tool_call_id: Option<&str>,
    wake: bool,
) {
    deliver_event(
        session,
        GOAL_VERIFIER_SOURCE,
        event,
        push,
        tool_call_id,
        wake,
    );
}

fn deliver_event(
    session: &mut ChatSession,
    source: &str,
    event: ChatMessage,
    push: PushMode,
    tool_call_id: Option<&str>,
    wake: bool,
) {
    let mut delivery = PendingDelivery::new(vec![event], push, source, wake);
    delivery.after_tool_call_id = tool_call_id.map(str::to_string);
    match session.enqueue_delivery(delivery) {
        Ok(DeliveryOutcome::Delivered) if wake => {
            session.queue_notify.notify_one();
        }
        Err(error) => tracing::warn!(%error, source, "Goal verifier delivery rejected"),
        _ => {}
    }
}

fn open_card_after_completion(session: &ChatSession, trigger: &str) -> Option<String> {
    if trigger != super::goal_completion::TRIGGER || session.runtime.state != SessionState::Idle {
        return None;
    }
    super::session_runtime::restorable_worker(
        session.thread.task_meta.clone(),
        session.thread.link_type.as_deref(),
    )
    .and_then(|meta| meta.card_id)
}

fn card_finish_notice(card_id: &str) -> ChatMessage {
    internal_roles::event(
        EventSubkind::SystemNotice,
        CARD_FINISH_SOURCE,
        json!({"kind": "card_finish_required", "card_id": card_id}),
        format!(
            "Your goal is verified, but card {card_id} is still open. Call agent_finish now \
             with your final report so the planner can review your work."
        ),
    )
}

#[cfg(test)]
fn goal_verifier_prepare_inputs(
    session: &ChatSession,
    supports_tools: bool,
) -> Result<GoalVerifierPrepareInputs, String> {
    Ok(goal_verifier_prepare_inputs_from_parts(
        session.thread.clone(),
        refact_core::active_context::active_context(&session.messages)
            .map_err(|error| error.to_string())?
            .messages,
        goal_text_for_verifier(session)?,
        session
            .goal
            .as_ref()
            .map(|goal| goal.criteria.clone())
            .unwrap_or_default(),
        session.chat_id.clone(),
        supports_tools,
    ))
}

async fn verifier_cancel_requested(session_arc: &Arc<AMutex<ChatSession>>) -> bool {
    let session = session_arc.lock().await;
    session.user_interrupt_flag.load(Ordering::SeqCst)
}

const READINESS_WAIT_PREFIX: &str = "review_readiness:";

#[derive(Clone)]
pub struct VerifierReadinessContinuation {
    pub nonce: String,
    pub cancelled: Arc<AtomicBool>,
    pub ready: bool,
    fork: GoalVerificationFork,
    thread: serde_json::Value,
    trigger: String,
    push: PushMode,
    tool_call_id: Option<String>,
    frontier: Vec<serde_json::Value>,
    command: ActiveCommandContext,
}

fn verifier_readiness_frontier_matches(
    session: &ChatSession,
    pending: &VerifierReadinessContinuation,
) -> bool {
    let current = GoalVerificationFork::capture(session);
    let same_goal = current.generation == pending.fork.generation
        && current.goal_revision == pending.fork.goal_revision
        && current.owner_revision == pending.fork.owner_revision
        && current.epoch == pending.fork.epoch;
    if !same_goal {
        return false;
    }
    if current.trajectory_version == pending.fork.trajectory_version {
        return true;
    }
    // validate_goal parks before its own tool result is appended. Permit exactly
    // that identified result, never another tool, user input, or prefix rewrite.
    let Some(tool_call_id) = pending.tool_call_id.as_deref() else {
        return false;
    };
    session.messages.len() == pending.frontier.len() + 1
        && session
            .messages
            .iter()
            .take(pending.frontier.len())
            .zip(&pending.frontier)
            .all(|(message, original)| {
                serde_json::to_value(message).ok().as_ref() == Some(original)
            })
        && session
            .messages
            .last()
            .is_some_and(|message| message.role == "tool" && message.tool_call_id == tool_call_id)
}

pub fn readiness_allowed_tool_result(session: &ChatSession, nonce: &str) -> Option<String> {
    let pending = session.verifier_readiness_pending.as_ref()?;
    (pending.nonce == nonce
        && !pending.cancelled.load(Ordering::SeqCst)
        && !session.closed
        && !session.user_interrupt_flag.load(Ordering::SeqCst)
        && serde_json::to_value(&session.thread).ok().as_ref() == Some(&pending.thread)
        && session.messages.len() == pending.frontier.len() + 1
        && verifier_readiness_frontier_matches(session, pending))
    .then(|| pending.tool_call_id.clone())
    .flatten()
}

fn restore_verifier_foreground_command(
    session: &mut ChatSession,
    pending: &VerifierReadinessContinuation,
) -> bool {
    if pending.trigger != "validate_goal"
        || pending.cancelled.load(Ordering::SeqCst)
        || session.closed
        || session.user_interrupt_flag.load(Ordering::SeqCst)
        || session.runtime.interruption.is_some()
        || !session.command_queue.is_empty()
        || session.planner_paused()
        || session.runtime.paused
        || !session.runtime.pause_reasons.is_empty()
        || session.turn_depth != 0
        || session.runner_lease.is_some()
        || session.verifier_readiness_pending.is_some()
        || !matches!(
            session.runtime.state,
            SessionState::Idle | SessionState::Completed
        )
    {
        return false;
    }
    session.active_command = pending.command.clone();
    true
}

fn fail_verifier_readiness_observer(session: &mut ChatSession, nonce: &str, error: &str) -> bool {
    let Some(pending) = session.verifier_readiness_pending.as_ref() else {
        return false;
    };
    if pending.nonce != nonce {
        return false;
    }
    let current = !pending.cancelled.load(Ordering::SeqCst)
        && !session.closed
        && !session.user_interrupt_flag.load(Ordering::SeqCst)
        && session.command_queue.is_empty()
        && verifier_readiness_frontier_matches(session, pending);
    let pending = session.verifier_readiness_pending.take().unwrap();
    pending.cancelled.store(true, Ordering::SeqCst);
    session.verifier_readiness_resume_nonce = None;
    if current {
        handle_verifier_failure_with_delivery(
            session,
            &pending.trigger,
            error,
            pending.push,
            pending.tool_call_id.as_deref(),
        );
    }
    session.queue_notify.notify_one();
    true
}

fn is_readiness_deferral(reply: &GoalVerifierReply) -> bool {
    reply.tokens == 0
        && matches!(&reply.verdict, GoalVerdict::Wait(GoalWait {
        subject: GoalWaitSubject::Event { name }, ..
    }) if name.starts_with(READINESS_WAIT_PREFIX))
}

pub(crate) async fn resume_ready_verifier(
    app: &AppState,
    session_arc: &Arc<AMutex<ChatSession>>,
) -> bool {
    if adopted_goal_not_running(session_arc).await {
        session_arc.lock().await.invalidate_review_readiness();
        return false;
    }
    if app.runtime.shutdown_flag.load(Ordering::Relaxed) {
        session_arc.lock().await.invalidate_review_readiness();
        return false;
    }

    let pending = {
        let mut session = session_arc.lock().await;
        let Some(pending) = session.verifier_readiness_pending.as_ref() else {
            return false;
        };
        if !pending.ready
            || session.turn_depth != 0
            || !session.command_queue.is_empty()
            || session.runtime.state != SessionState::Idle
            || session.planner_paused()
            || session.runtime.paused
            || !session.runtime.pause_reasons.is_empty()
            || session.runner_lease.is_some()
        {
            return false;
        }
        let current = !pending.cancelled.load(Ordering::SeqCst)
            && !session.closed
            && !session.user_interrupt_flag.load(Ordering::SeqCst)
            && verifier_readiness_frontier_matches(&session, pending)
            && serde_json::to_value(&session.thread).ok().as_ref() == Some(&pending.thread);
        let pending = session.verifier_readiness_pending.take().unwrap();
        if !current {
            return false;
        }
        session.verifier_readiness_resume_nonce = Some(pending.nonce.clone());
        session.goal_set_status(GoalStatus::Verifying);
        let mut witness = pending.clone();
        witness.ready = false;
        witness.fork = GoalVerificationFork {
            trajectory_version: pending.fork.trajectory_version,
            ..GoalVerificationFork::capture(&session)
        };
        session.verifier_readiness_pending = Some(witness);
        pending
    };
    let Ok(operation) = super::session_runtime::begin_board_operation(app, session_arc).await
    else {
        session_arc.lock().await.invalidate_review_readiness();
        return true;
    };
    drop(operation);
    let fork = GoalVerificationFork::capture(&*session_arc.lock().await);
    let result = run_goal_verification(app.clone(), session_arc.clone()).await;
    {
        let mut session = session_arc.lock().await;
        if !result.as_ref().is_ok_and(is_readiness_deferral)
            && session
                .verifier_readiness_pending
                .as_ref()
                .is_some_and(|live| live.nonce == pending.nonce)
        {
            session.verifier_readiness_pending = None;
            session.verifier_readiness_resume_nonce = None;
        }
    }
    match result {
        Ok(reply) => {
            let outcome = apply_goal_verdict_for_chat(
                app,
                session_arc,
                &pending.trigger,
                reply,
                fork,
                pending.push,
                pending.tool_call_id.as_deref(),
            )
            .await;
            let resume =
                !matches!(
                    outcome,
                    GoalVerificationApplyOutcome::Superseded
                        | GoalVerificationApplyOutcome::Unavailable
                        | GoalVerificationApplyOutcome::Sealed
                        | GoalVerificationApplyOutcome::NoGoal
                        | GoalVerificationApplyOutcome::Waiting
                ) && restore_verifier_foreground_command(&mut *session_arc.lock().await, &pending);
            if resume {
                super::generation::start_generation(app.clone(), session_arc.clone()).await;
            }
        }
        Err(error) => {
            handle_verifier_failure_with_delivery(
                &mut *session_arc.lock().await,
                &pending.trigger,
                &error,
                pending.push,
                pending.tool_call_id.as_deref(),
            );
        }
    }
    true
}

async fn defer_verifier_readiness(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
    receipt: crate::tool_jobs::JobReceipt,
    nonce: String,
) -> GoalVerifierReply {
    let cancelled = Arc::new(AtomicBool::new(false));
    let chat_id = {
        let mut session = session_arc.lock().await;
        session.verifier_readiness_pending = Some(VerifierReadinessContinuation {
            nonce: nonce.clone(),
            cancelled: cancelled.clone(),
            ready: false,
            fork: GoalVerificationFork::capture(&session),
            thread: serde_json::to_value(&session.thread).unwrap_or_default(),
            trigger: "finish".into(),
            push: PushMode::Append,
            tool_call_id: None,
            frontier: session
                .messages
                .iter()
                .map(|message| serde_json::to_value(message).unwrap_or_default())
                .collect(),
            command: session.active_command.clone(),
        });
        session.chat_id.clone()
    };
    let subject = format!("{READINESS_WAIT_PREFIX}{}", receipt.job_id);
    tokio::spawn(async move {
        let ready =
            crate::wiring::features::wait_for_review_readiness(&app, &chat_id, &receipt, &nonce)
                .await;
        if cancelled.load(Ordering::SeqCst) || app.runtime.shutdown_flag.load(Ordering::Relaxed) {
            return;
        }
        let mut session = session_arc.lock().await;
        match ready {
            Ok(()) => {
                if let Some(pending) = session
                    .verifier_readiness_pending
                    .as_mut()
                    .filter(|pending| pending.nonce == nonce)
                {
                    pending.ready = true;
                    session.queue_notify.notify_one();
                }
            }
            Err(error) => {
                fail_verifier_readiness_observer(&mut session, &nonce, &error);
            }
        }
    });
    GoalVerifierReply {
        verdict: GoalVerdict::Wait(GoalWait::new(
            GoalWaitSubject::Event {
                name: subject,
            },
            None,
        )),
        verifier_reply: String::new(),
        tokens: 0,
        criteria_verdicts: vec![],
    }
}

#[doc(hidden)]
pub fn verifier_tool_thread(
    thread: &ThreadParams,
    chat_id: &str,
    scope: &ScopeBinding,
    gcx: &GlobalContext,
) -> ThreadParams {
    ThreadParams {
        id: format!("subchat-goal-verifier-{}", Uuid::new_v4()),
        model: thread.model.clone(),
        mode: thread.mode.clone(),
        root_chat_id: Some(chat_id.to_owned()),
        link_type: Some(crate::chat::trajectories::internal_trace_link_type(
            "goal_verifier",
        )),
        context_tokens_cap: thread.context_tokens_cap,
        admission_scope: Some(scope.resolve(gcx).to_admission()),
        worktree: scope.worktree.clone(),
        ..Default::default()
    }
}

fn verifier_call_denial(
    call: &ChatToolCall,
    catalog: &refact_runtime_api::ToolCatalogSnapshot,
) -> Option<PauseReason> {
    provider_tool_declaration_denial(call, Some(catalog), true).or_else(|| {
        let args = call.function.parse_args().ok()?;
        if args.get("run_in_background") == Some(&json!(true))
            || crate::tools::tool_python::is_recovery_call(call)
        {
            Some(PauseReason {
                reason_type: "tool_unavailable".into(),
                tool_call_id: call.id.clone(),
                tool_name: call.function.name.clone(),
                command: String::new(),
                rule: "Goal verification only supports foreground Python computation".into(),
                integr_config_path: None,
            })
        } else {
            None
        }
    })
}

#[doc(hidden)]
pub async fn execute_verifier_tools(
    app: &AppState,
    thread: &ThreadParams,
    model: &str,
    n_ctx: usize,
    calls: &[ChatToolCall],
    messages: &[ChatMessage],
    abort: Arc<AtomicBool>,
    cancel: tokio_util::sync::CancellationToken,
) -> Vec<ChatMessage> {
    let catalog = chat_execution_catalog(app, thread, Some(model)).await;
    let mut restricted = (*catalog).clone();
    restricted
        .index
        .tools
        .retain(|tool| tool.name == PYTHON_TOOL_NAME);
    let restricted = Arc::new(restricted);
    let (mut allowed, mut results) = (Vec::new(), Vec::new());
    for call in calls {
        if let Some(denial) = verifier_call_denial(call, &restricted) {
            results.push(provider_tool_rejection_result(&denial));
        } else {
            allowed.push(call.clone());
        }
    }
    if allowed.is_empty() {
        return results;
    }
    let (confirmations, denials) = check_tools_confirmation(
        app.clone(),
        &allowed,
        messages,
        thread,
        Some(&restricted),
        &thread.mode,
        Some(model),
        &[],
        GOAL_VERIFIER_SOURCE,
    )
    .await;
    for denial in confirmations.into_iter().chain(denials) {
        allowed.retain(|call| call.id != denial.tool_call_id);
        results.push(provider_tool_rejection_result(&denial));
    }
    if !allowed.is_empty() {
        let mut context = AtCommandsContext::new_with_abort(
            app.clone(),
            n_ctx,
            CHAT_TOP_N,
            false,
            messages.to_vec(),
            thread.id.clone(),
            thread.root_chat_id.clone(),
            model.to_owned(),
            None,
            thread.worktree.clone(),
            Some(abort.clone()),
        )
        .await;
        context.subchat_scope = thread
            .admission_scope
            .as_ref()
            .map(crate::yaml_configs::mode_scope::ModeScope::from_admission);
        context.child_tool_ceiling = Some(crate::subchat::ToolsPolicy::None);
        context.execution_cancellation = cancel;
        let (executed, _) = crate::chat::trajectories::SUBCHAT_TRACE_THREAD
            .scope(
                Some(thread.clone()),
                execute_tools(
                    app.clone(),
                    &allowed,
                    messages,
                    thread,
                    &thread.mode,
                    Some(model),
                    ExecuteToolsOptions {
                        catalog: Some(restricted),
                        execution_context: Some(Arc::new(AMutex::new(context))),
                        native_abort: Some(abort),
                        wait_until_terminal: true,
                        ..Default::default()
                    },
                ),
            )
            .await;
        results.extend(executed);
    }
    results
}

pub async fn run_goal_verifier(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
) -> Result<GoalVerifierReply, String> {
    let chat_id = session_arc.lock().await.chat_id.clone();
    if crate::agents::seal::is_sealed(&app, &chat_id).await {
        return Err(ABORT_ERROR_MESSAGE.to_string());
    }
    let gcx = app.gcx.clone();
    let (thread, messages, goal_text, criteria, chat_id, abort_token, source_facts, scope) = {
        let session = session_arc.lock().await;
        let goal_text = goal_text_for_verifier(&session)?;
        (
            session.thread.clone(),
            refact_core::active_context::active_context(&session.messages)
                .map_err(|error| error.to_string())?
                .messages,
            goal_text,
            session
                .goal
                .as_ref()
                .map(|goal| goal.criteria.clone())
                .unwrap_or_default(),
            session.chat_id.clone(),
            session.execution_cancellation.clone(),
            session
                .goal
                .as_ref()
                .map(|goal| crate::wiring::buddy::SessionFacts {
                    chat_id: session.chat_id.clone(),
                    goal_version: goal.version,
                    goal_content: goal.content.clone(),
                    goal_criteria: goal.criteria.clone(),
                }),
            ScopeBinding::of(&session),
        )
    };

    if verifier_cancel_requested(&session_arc).await {
        return Err(ABORT_ERROR_MESSAGE.to_string());
    }

    let caps = crate::global_context::try_load_caps_quickly_if_not_present(gcx.clone(), 0)
        .await
        .map_err(|e| e.message)?;
    let model_rec = crate::caps::resolve_chat_model(caps, &thread.model)?;
    let mut thread = thread;
    // The verifier uses the companion's filtered context when applicable, but not the
    // companion's request settings: this fork must keep its own instructions and budget.
    let messages = if crate::chat::companion::is_companion(&thread) {
        let messages = crate::wiring::buddy::companion_context(
            gcx.clone(),
            &chat_id,
            &thread,
            messages,
            &model_rec.base.id,
        )
        .await?;
        thread.buddy_meta = None;
        messages
    } else {
        messages
    };
    let prepare_inputs = goal_verifier_prepare_inputs_from_parts(
        thread,
        messages,
        goal_text,
        criteria,
        chat_id,
        model_rec.supports_tools,
    );
    let model_n_ctx = if model_rec.base.n_ctx > 0 {
        model_rec.base.n_ctx
    } else {
        crate::chat::config::tokens().default_n_ctx
    };
    let effective_n_ctx = match prepare_inputs.thread.context_tokens_cap {
        Some(cap) if cap > 0 => cap.min(model_n_ctx),
        _ => model_n_ctx,
    };
    let tokenizer_arc = crate::tokens::cached_tokenizer(gcx.clone(), &model_rec.base).await?;
    let t = HasTokenizerAndEot::new(tokenizer_arc);
    let ccx = AtCommandsContext::new_from_app(
        app.clone(),
        effective_n_ctx,
        CHAT_TOP_N,
        false,
        prepare_inputs.messages.clone(),
        prepare_inputs.chat_id.clone(),
        prepare_inputs.thread.root_chat_id.clone(),
        model_rec.base.id.clone(),
        prepare_inputs.thread.task_meta.clone(),
        prepare_inputs.thread.worktree.clone(),
    )
    .await;
    let meta = ChatMeta {
        chat_id: prepare_inputs.chat_id,
        chat_mode: prepare_inputs.thread.mode.clone(),
        chat_remote: false,
        current_config_file: String::new(),
        context_tokens_cap: prepare_inputs.thread.context_tokens_cap,
        include_project_info: prepare_inputs.thread.include_project_info,
        request_attempt_id: session_arc
            .lock()
            .await
            .verifier_readiness_resume_nonce
            .take()
            .unwrap_or_else(|| Uuid::new_v4().to_string()),
        worktree: prepare_inputs.thread.worktree.clone(),
    };
    let ccx = Arc::new(AMutex::new(ccx));
    let mut sampling_parameters = prepare_inputs.sampling_parameters;
    let mut options = prepare_inputs.options;
    let prepared = prepare_chat_passthrough(
        gcx.clone(),
        ccx.clone(),
        &t,
        prepare_inputs.messages,
        &prepare_inputs.thread,
        &model_rec.base.id,
        &prepare_inputs.thread.mode,
        prepare_inputs.tools.clone(),
        &meta,
        &mut sampling_parameters,
        &options,
    )
    .await?;
    let prepared = match prepared {
        PrepareOutcome::Ready(prepared) => prepared,
        PrepareOutcome::Pending {
            receipt,
            turn_nonce,
        } => {
            return Ok(defer_verifier_readiness(app, session_arc, receipt, turn_nonce).await);
        }
    };

    if verifier_cancel_requested(&session_arc).await {
        return Err(ABORT_ERROR_MESSAGE.to_string());
    }

    let tool_thread = if model_rec.supports_tools {
        let mut scope = scope;
        if let Some(worktree) = ccx.lock().await.execution_scope_worktree() {
            scope.worktree = Some(worktree);
        }
        if !scope.is_bound() {
            return Err(crate::yaml_configs::mode_scope::CHAT_SCOPE_UNAVAILABLE.into());
        }
        let thread = verifier_tool_thread(&prepare_inputs.thread, &meta.chat_id, &scope, &gcx);
        crate::python_tool::require_provider_runtime_in_scope(
            &app,
            &thread,
            true,
            ExecutionScope::from_thread(&thread),
        )
        .await?;
        Some(thread)
    } else {
        None
    };

    let source_capture = match source_facts {
        Some(facts) => {
            match crate::wiring::buddy::capture_source(app.paths.cache_dir.clone(), &facts).await {
                Ok(capture) => capture,
                Err(_) => {
                    tracing::warn!("Native engineering source observation unavailable; no engineering proof will be issued");
                    None
                }
            }
        }
        None => None,
    };
    let verifier_abort_flag = Arc::new(AtomicBool::new(false));
    let stream = |llm_request: crate::llm::LlmRequest| StreamRunParams {
        recovery_budget: None,
        goal_run: None,
        llm_request,
        model_rec: model_rec.base.clone(),
        chat_id: None,
        allow_websocket: true,
        abort_flag: Some(verifier_abort_flag.clone()),
        abort_token: Some(abort_token.clone()),
        supports_tools: model_rec.supports_tools,
        supports_reasoning: model_rec.has_reasoning_support(),
        reasoning_type: model_rec.reasoning_type_string(),
        supports_temperature: model_rec.supports_temperature,
    };
    let first_limit = if tool_thread.is_some() {
        GOAL_VERIFIER_TOOL_ROUND_TOKENS
    } else {
        GOAL_VERIFIER_MAX_TOKENS
    };
    let choice = stream_verifier_choice(
        app.clone(),
        stream(verifier_cap_output(prepared.llm_request, first_limit)),
    )
    .await?;
    let reply = if let (Some(thread), Some(calls)) = (&tool_thread, verifier_tool_calls(&choice)) {
        if verifier_cancel_requested(&session_arc).await || abort_token.is_cancelled() {
            return Err(ABORT_ERROR_MESSAGE.into());
        }
        let first_tokens = verifier_choice_tokens(&choice);
        let mut messages = prepared.limited_messages;
        messages.push(verifier_tool_turn(choice, calls.clone()));
        let results = execute_verifier_tools(
            &app,
            thread,
            &model_rec.base.id,
            effective_n_ctx,
            &calls,
            &messages,
            verifier_abort_flag.clone(),
            abort_token.clone(),
        )
        .await;
        app.python_tool.registry.drop_chat(&thread.id).await;
        if verifier_cancel_requested(&session_arc).await || abort_token.is_cancelled() {
            return Err(ABORT_ERROR_MESSAGE.into());
        }
        if calls.iter().any(|call| {
            !results
                .iter()
                .any(|result| result.role == "tool" && result.tool_call_id == call.id)
        }) {
            return Err("Goal verifier Python round did not return every tool result".into());
        }
        messages.extend(results);
        messages.push(ChatMessage::new(
            "user".into(),
            "The tool round is over. Give the requested goal verdict now without calling tools."
                .into(),
        ));
        let finish_meta = ChatMeta {
            chat_id: thread.id.clone(),
            request_attempt_id: thread.id.clone(),
            ..meta
        };
        options.tool_choice = Some(ToolChoice::None);
        options.code_mode_execution_tools = Some(Vec::new());
        let mut sampling_parameters = verifier_sampling_parameters(&prepare_inputs.thread);
        sampling_parameters.max_new_tokens =
            GOAL_VERIFIER_MAX_TOKENS - GOAL_VERIFIER_TOOL_ROUND_TOKENS;
        // Continue with the already prepared and checked review evidence under the
        // verifier's own ID; the parent readiness receipt is single-consumption.
        let prepared = prepare_chat_passthrough(
            gcx,
            ccx,
            &t,
            messages,
            thread,
            &model_rec.base.id,
            &thread.mode,
            prepare_inputs.tools,
            &finish_meta,
            &mut sampling_parameters,
            &options,
        )
        .await?;
        let PrepareOutcome::Ready(prepared) = prepared else {
            return Err("Goal verifier continuation unexpectedly required review readiness".into());
        };
        let limit = GOAL_VERIFIER_MAX_TOKENS - GOAL_VERIFIER_TOOL_ROUND_TOKENS;
        let choice = stream_verifier_choice(
            app,
            stream(verifier_cap_output(prepared.llm_request, limit)),
        )
        .await?;
        let mut reply = goal_verifier_reply_from_choice(choice);
        reply.tokens = reply.tokens.saturating_add(first_tokens);
        reply
    } else {
        goal_verifier_reply_from_choice(choice)
    };
    if let Some(capture) = source_capture {
        if matches!(&reply.verdict, GoalVerdict::Met)
            && crate::wiring::buddy::bind_source(capture, &reply.verifier_reply)
                .await
                .is_err()
        {
            tracing::warn!("Native engineering source changed or authority expired during verification; no engineering proof issued");
        }
    }
    Ok(reply)
}

fn verifier_cap_output(
    mut request: crate::llm::LlmRequest,
    limit: usize,
) -> crate::llm::LlmRequest {
    request.params.max_tokens = request.params.max_tokens.min(limit);
    request
}

async fn stream_verifier_choice(
    app: AppState,
    params: StreamRunParams,
) -> Result<ChoiceFinal, String> {
    let mut collector = GoalVerifierCollector;
    match run_llm_stream(app, params, &mut collector)
        .await
        .map_err(|error| error.message)?
    {
        LlmStreamOutcome::Choices(choices) => Ok(choices.into_iter().next().unwrap_or_default()),
        LlmStreamOutcome::PausedForCacheGuard => Err("verification paused by cache guard".into()),
    }
}

#[doc(hidden)]
pub fn verifier_tool_calls(choice: &ChoiceFinal) -> Option<Vec<ChatToolCall>> {
    if choice.tool_calls_raw.is_empty() {
        return None;
    }
    choice
        .tool_calls_raw
        .iter()
        .map(|call| normalize_tool_call_with_finish(call, choice.finish_reason.as_deref()))
        .collect()
}

#[doc(hidden)]
pub fn verifier_tool_turn(choice: ChoiceFinal, calls: Vec<ChatToolCall>) -> ChatMessage {
    ChatMessage {
        message_id: Uuid::new_v4().to_string(),
        role: "assistant".into(),
        content: ChatContent::SimpleText(choice.content),
        tool_calls: Some(calls),
        reasoning_content: (!choice.reasoning.is_empty()).then_some(choice.reasoning),
        thinking_blocks: (!choice.thinking_blocks.is_empty()).then_some(choice.thinking_blocks),
        finish_reason: choice.finish_reason,
        ..Default::default()
    }
}

fn verifier_choice_tokens(choice: &ChoiceFinal) -> u64 {
    choice
        .usage
        .as_ref()
        .map_or(0, |usage| usage.total_tokens as u64)
}

fn goal_verifier_reply_from_choice(choice: ChoiceFinal) -> GoalVerifierReply {
    let tool_called = !choice.tool_calls_raw.is_empty();
    let verdict = parse_goal_verdict(&choice.content, tool_called);
    let tokens = verifier_choice_tokens(&choice);
    let criteria_verdicts = parse_criteria_verdicts(&choice.content);
    GoalVerifierReply {
        verdict,
        verifier_reply: choice.content,
        tokens,
        criteria_verdicts,
    }
}

/// Runs every executable contract the goal's criteria declare. A goal that declares
/// none resolves to empty evidence, which allows the judge exactly as before.
pub async fn resolve_goal_evidence(
    gcx: Arc<GlobalContext>,
    criteria: &[GoalCriterion],
    author: &str,
    worktree_root: Option<PathBuf>,
    scope: String,
) -> GoalEvidence {
    let defaults = EvidenceDefaults::from_settings();
    let specs = specs_from_criteria(criteria, author, &defaults);
    if specs.is_empty() {
        return GoalEvidence::default();
    }
    let root = match worktree_root {
        Some(root) => Some(root),
        None => crate::files_correction::get_project_dirs(gcx.clone())
            .await
            .into_iter()
            .next(),
    };
    let Some(root) = root else {
        let records = specs
            .iter()
            .map(|spec| {
                unexecuted_record(
                    spec,
                    EvidenceVerdict::Unavailable,
                    VerificationOutcome::InfrastructureFailed,
                    "no execution root is available for this chat".to_string(),
                )
            })
            .collect::<Vec<_>>();
        let gates = evaluate_goal_gates(&specs, &records);
        return GoalEvidence {
            specs,
            records,
            gates,
        };
    };
    let service = EvidenceService::new(
        VerifyCommandPolicy::load(gcx.clone()).await,
        EvidenceContext {
            commit: git_head_commit(&root).await,
            worktree: root,
            scope,
        },
    );
    let mut runner = SystemEvidenceRunner {
        gcx,
    };
    let records = service
        .accept_and_execute_all(specs.clone(), &mut runner)
        .await;
    let gates = evaluate_goal_gates(&specs, &records);
    GoalEvidence {
        specs,
        records,
        gates,
    }
}

/// Gate precedence, as a decision the caller cannot argue with: while a required gate
/// blocks, the judge's opinion is discarded even when it was already produced.
/// A required child lane that is not met gates the parent exactly like a failed
/// verification command. Built from `SubGoalRollup`, which reads structured
/// criterion verdicts and never the child's `result_summary`.
pub fn sub_goal_gate_blocks(rollup: &refact_chat_api::SubGoalRollup) -> Vec<GateBlock> {
    rollup
        .blocking()
        .into_iter()
        .map(|lane| GateBlock {
            spec_id: format!("subgoal:{}", lane.node_id),
            command: if lane.title.is_empty() {
                lane.node_id.clone()
            } else {
                lane.title.clone()
            },
            verdict: match lane.outcome {
                refact_chat_api::SubGoalOutcome::Failed => EvidenceVerdict::Failed,
                refact_chat_api::SubGoalOutcome::Blocked => EvidenceVerdict::Blocked,
                refact_chat_api::SubGoalOutcome::Superseded => EvidenceVerdict::Superseded,
                _ => EvidenceVerdict::NotRun,
            },
            exit_code: None,
            reason: lane.reason.clone(),
            from_cache: false,
        })
        .collect()
}

/// Folds the child rollup into the same `GateOutcome` the evidence gates use,
/// so `judge_allowed` already accounts for it and no second decision path
/// exists.
pub fn merge_sub_goal_gates(gates: &mut GateOutcome, rollup: &refact_chat_api::SubGoalRollup) {
    gates.required_total += rollup.required_total;
    gates.required_passed += rollup.required_met;
    gates.blocks.extend(sub_goal_gate_blocks(rollup));
}

pub fn goal_verdict_from_evidence(
    evidence: &GoalEvidence,
    judged: Option<GoalVerifierReply>,
) -> GoalVerifierReply {
    let measured = measured_criterion_verdicts(&evidence.specs, &evidence.records);
    match judged.filter(|_| evidence.gates.judge_allowed()) {
        Some(mut reply) => {
            reply.criteria_verdicts = merge_criteria_verdicts(measured, reply.criteria_verdicts);
            reply
        }
        None => gate_blocked_reply(&evidence.gates, measured),
    }
}

fn merge_criteria_verdicts(
    measured: Vec<CriterionVerdict>,
    judged: Vec<CriterionVerdict>,
) -> Vec<CriterionVerdict> {
    let mut merged = measured;
    for verdict in judged {
        if !merged.iter().any(|existing| existing.id == verdict.id) {
            merged.push(verdict);
        }
    }
    merged
}

fn gate_blocked_reply(
    gates: &GateOutcome,
    criteria_verdicts: Vec<CriterionVerdict>,
) -> GoalVerifierReply {
    let gaps = gates.reasons();
    let mut verifier_reply = String::from("GOAL: UNMET");
    for gap in &gaps {
        verifier_reply.push_str(&format!("\n- {gap}"));
    }
    for verdict in &criteria_verdicts {
        let state = if verdict.met { "MET" } else { "UNMET" };
        verifier_reply.push_str(&format!(
            "\nCRITERION {}: {} — {}",
            verdict.id, state, verdict.note
        ));
    }
    GoalVerifierReply {
        verdict: GoalVerdict::Unmet(gaps),
        verifier_reply,
        tokens: 0,
        criteria_verdicts,
    }
}

/// Goal verification end to end: gates first, the semantic judge only afterwards.
/// Runs the GoalValidation observation hooks once per call.
pub async fn run_goal_verification(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
) -> Result<GoalVerifierReply, String> {
    use futures::FutureExt;
    run_goal_verification_body(app, session_arc).boxed().await
}

async fn run_goal_verification_body(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
) -> Result<GoalVerifierReply, String> {
    if adopted_goal_not_running(&session_arc).await {
        return Err("durable adopted goal verification is not enabled".into());
    }
    let chat_id = session_arc.lock().await.chat_id.clone();
    if crate::agents::seal::is_sealed(&app, &chat_id).await {
        return Err(ABORT_ERROR_MESSAGE.to_string());
    }
    let result = run_goal_verification_inner(app.clone(), session_arc.clone()).await;
    if !result.as_ref().is_ok_and(is_readiness_deferral) {
        crate::chat::goal_validation_hook::emit_goal_validation(&app, &session_arc, &result).await;
    }
    result
}

async fn run_goal_verification_inner(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
) -> Result<GoalVerifierReply, String> {
    let (criteria, worktree_root, author, scope, sub_goals) = {
        let session = session_arc.lock().await;
        (
            session
                .goal
                .as_ref()
                .map(|goal| goal.criteria.clone())
                .unwrap_or_default(),
            session
                .thread
                .worktree
                .as_ref()
                .map(|worktree| worktree.root.clone()),
            session.chat_id.clone(),
            session.chat_id.clone(),
            session.sub_goal_rollup(),
        )
    };
    let mut evidence =
        resolve_goal_evidence(app.gcx.clone(), &criteria, &author, worktree_root, scope).await;
    evidence
        .gates
        .blocks
        .extend(crate::coordination::disagreement::completion_gate_blocks(&app).await);
    merge_sub_goal_gates(&mut evidence.gates, &sub_goals);
    judge_after_evidence(&evidence, || run_goal_verifier(app, session_arc)).await
}

pub(super) async fn judge_after_evidence<F, Fut>(
    evidence: &GoalEvidence,
    judge: F,
) -> Result<GoalVerifierReply, String>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<GoalVerifierReply, String>>,
{
    if !evidence.gates.judge_allowed() {
        return Ok(goal_verdict_from_evidence(evidence, None));
    }
    Ok(goal_verdict_from_evidence(evidence, Some(judge().await?)))
}

/// Applies a verifier verdict only when the parent chat history is still the
/// one the verifier forked from. The goal-status epoch alone cannot see queue
/// commands, edits, or compaction rewrites that landed mid-verification; a
/// `trajectory_version` mismatch means the verdict may describe messages that
/// no longer exist, so the goal is re-armed for a fresh verification instead.
pub async fn apply_goal_verdict_for_chat(
    app: &AppState,
    session_arc: &Arc<AMutex<ChatSession>>,
    trigger: &str,
    reply: GoalVerifierReply,
    fork: GoalVerificationFork,
    push: PushMode,
    tool_call_id: Option<&str>,
) -> GoalVerificationApplyOutcome {
    if adopted_goal_not_running(session_arc).await {
        let chat_id = session_arc.lock().await.chat_id.clone();
        crate::wiring::buddy::discard_pending_proof(&chat_id, &reply.verifier_reply);
        return GoalVerificationApplyOutcome::Superseded;
    }
    if is_readiness_deferral(&reply) {
        let chat_id = session_arc.lock().await.chat_id.clone();
        if crate::agents::seal::is_sealed(app, &chat_id).await {
            return GoalVerificationApplyOutcome::Sealed;
        }
        let mut session = session_arc.lock().await;
        if session.closed || GoalVerificationFork::capture(&session) != fork {
            return GoalVerificationApplyOutcome::Superseded;
        }
        if session.goal_status == Some(GoalStatus::Verifying) {
            session.goal_set_status(GoalStatus::Active);
        }
        // Pending is not a verdict, attempt, failure, or model-token charge.
        let fork = GoalVerificationFork::capture(&session);
        if let Some(pending) = session.verifier_readiness_pending.as_mut() {
            pending.trigger = trigger.to_string();
            pending.push = push;
            pending.tool_call_id = tool_call_id.map(str::to_string);
            pending.fork = fork;
        }
        if trigger != "validate_goal" {
            session.set_runtime_state(SessionState::Idle, None);
        }
        session.queue_notify.notify_one();
        return GoalVerificationApplyOutcome::Waiting;
    }
    let chat_id = session_arc.lock().await.chat_id.clone();
    if crate::agents::seal::is_sealed(app, &chat_id).await {
        crate::wiring::buddy::discard_pending_proof(&chat_id, &reply.verifier_reply);
        return GoalVerificationApplyOutcome::Sealed;
    }
    match crate::tasks::goal::hydrate_session_task_goal_for_pursuit(app.gcx.clone(), session_arc)
        .await
    {
        Ok(true) => {}
        Ok(false) => {
            crate::wiring::buddy::discard_pending_proof(&chat_id, &reply.verifier_reply);
            let mut session = session_arc.lock().await;
            if session.goal_status == Some(GoalStatus::Verifying) {
                session.goal_set_status_reason(GoalStatus::Paused, "read-only history");
                session.purge_goal_generated_wakes();
            }
            return GoalVerificationApplyOutcome::Superseded;
        }
        Err(_) => {
            crate::wiring::buddy::discard_pending_proof(&chat_id, &reply.verifier_reply);
            let mut session = session_arc.lock().await;
            if session.goal_status == Some(GoalStatus::Verifying) {
                session.goal_set_status_reason(GoalStatus::Paused, "goal owner unavailable");
                session.purge_goal_generated_wakes();
            }
            return GoalVerificationApplyOutcome::Superseded;
        }
    }
    let (outcome, completion) = {
        let mut session = session_arc.lock().await;
        let completion = if trigger == super::goal_completion::TRIGGER {
            match tool_call_id.and_then(|id| super::goal_completion::current_request(&session, id))
            {
                Some(request) => Some(request.report),
                None => {
                    crate::wiring::buddy::discard_pending_proof(
                        &session.chat_id,
                        &reply.verifier_reply,
                    );
                    if session.goal_status == Some(GoalStatus::Verifying) {
                        session.goal_set_status(GoalStatus::Active);
                    }
                    return GoalVerificationApplyOutcome::Superseded;
                }
            }
        } else {
            None
        };
        let outcome = apply_goal_verdict_guarded_with_delivery(
            &mut session,
            trigger,
            reply,
            fork,
            push,
            tool_call_id,
        );
        (outcome, completion)
    };
    if crate::tasks::goal::commit_session_task_goal(app.gcx.clone(), session_arc)
        .await
        .is_err()
    {
        return GoalVerificationApplyOutcome::Superseded;
    }
    if let (GoalVerificationApplyOutcome::Finalized, Some(report), Some(call_id)) =
        (outcome, completion, tool_call_id)
    {
        let root_id = {
            let mut session = session_arc.lock().await;
            session.add_message(report.message());
            session
                .thread
                .root_chat_id
                .clone()
                .or_else(|| Some(chat_id.clone()))
        };
        super::trajectories::maybe_save_trajectory_background(app.clone(), session_arc.clone());
        report.publish(app.gcx.clone(), chat_id, root_id, call_id.to_string());
    }
    outcome
}

#[cfg(test)]
pub fn apply_goal_verdict_guarded(
    session: &mut ChatSession,
    trigger: &str,
    reply: GoalVerifierReply,
    fork: GoalVerificationFork,
) -> GoalVerificationApplyOutcome {
    apply_goal_verdict_guarded_with_delivery(session, trigger, reply, fork, PushMode::Append, None)
}

pub fn apply_goal_verdict_guarded_with_delivery(
    session: &mut ChatSession,
    trigger: &str,
    reply: GoalVerifierReply,
    fork: GoalVerificationFork,
    push: PushMode,
    tool_call_id: Option<&str>,
) -> GoalVerificationApplyOutcome {
    let superseded = session.goal.is_some()
        && (session.verifier_trajectory_revision != fork.trajectory_version
            || session.goal_verification_generation() != fork.generation
            || crate::chat::goal_role::goal_revision(session) != fork.goal_revision
            || session.goal_verifier_owner_revision() != fork.owner_revision);
    if superseded {
        crate::wiring::buddy::discard_pending_proof(&session.chat_id, &reply.verifier_reply);
        if session.goal_status == Some(GoalStatus::Verifying) {
            session.goal_set_status(GoalStatus::Active);
        }
        return GoalVerificationApplyOutcome::Superseded;
    }
    apply_goal_verdict_with_delivery(session, trigger, reply, fork.epoch, push, tool_call_id)
}

pub fn apply_goal_verdict(
    session: &mut ChatSession,
    trigger: &str,
    reply: GoalVerifierReply,
    epoch: Option<u64>,
) -> GoalVerificationApplyOutcome {
    apply_goal_verdict_with_delivery(session, trigger, reply, epoch, PushMode::Append, None)
}

fn apply_goal_verdict_with_delivery(
    session: &mut ChatSession,
    trigger: &str,
    reply: GoalVerifierReply,
    epoch: Option<u64>,
    push: PushMode,
    tool_call_id: Option<&str>,
) -> GoalVerificationApplyOutcome {
    if session.goal.is_none() {
        crate::wiring::buddy::discard_pending_proof(&session.chat_id, &reply.verifier_reply);
        return GoalVerificationApplyOutcome::NoGoal;
    }
    if let Some(epoch) = epoch {
        if session.goal_status_changed_since(epoch) {
            crate::wiring::buddy::discard_pending_proof(&session.chat_id, &reply.verifier_reply);
            return GoalVerificationApplyOutcome::Superseded;
        }
    }
    let held_status = match session.goal_status {
        Some(status @ (GoalStatus::Paused | GoalStatus::Stopped)) => Some(status),
        _ => None,
    };

    let at_ms = epoch_ms_now();
    session.goal_record_verifier_attempt(reply.tokens);
    let rearm_candidate = held_status.is_none() && trigger != "validate_goal";
    let (verdict_text, gaps, event_kind, event_text) = match &reply.verdict {
        GoalVerdict::Inconclusive => {
            handle_verifier_failure_with_delivery(
                session,
                trigger,
                INCONCLUSIVE,
                push,
                tool_call_id,
            );
            return GoalVerificationApplyOutcome::Unavailable;
        }
        GoalVerdict::Met => (
            "met".to_string(),
            Vec::new(),
            "verified".to_string(),
            "Goal verification passed.".to_string(),
        ),
        GoalVerdict::Unmet(gaps) => (
            "unmet".to_string(),
            gaps.clone(),
            "verification_gaps".to_string(),
            format!("Goal verification found gaps:\n{}", gaps.join("\n")),
        ),
        GoalVerdict::Wait(wait) => (
            "wait".to_string(),
            Vec::new(),
            "waiting".to_string(),
            format!(
                "Goal pursuit waiting on {}; no goal rounds until it settles.",
                wait.subject.label()
            ),
        ),
    };
    session.goal_push_attempt(GoalAttempt {
        at_ms,
        trigger: trigger.to_string(),
        verdict: verdict_text,
        gaps: gaps.clone(),
        verifier_reply: reply.verifier_reply,
        criteria_verdicts: reply.criteria_verdicts,
    });
    let mut payload = json!({"kind": event_kind, "at_ms": at_ms, "gaps": gaps});
    if event_kind == "verification_gaps" && rearm_candidate {
        payload["account_progress"] = json!(true);
    }
    let event = internal_roles::event(
        EventSubkind::GoalPursuit,
        GOAL_VERIFIER_SOURCE,
        payload,
        event_text,
    );
    let mut card_notice = None;
    let outcome = match reply.verdict {
        GoalVerdict::Inconclusive => unreachable!("returned before recording a verdict"),
        GoalVerdict::Wait(wait) => {
            if let Some(status) = held_status {
                session.goal_set_status(status);
                session.set_runtime_state(SessionState::Idle, None);
                GoalVerificationApplyOutcome::Continued
            } else {
                session.goal_set_status(GoalStatus::Active);
                session.goal_begin_wait(wait, at_ms);
                if trigger != "validate_goal" {
                    session.set_runtime_state(SessionState::Idle, None);
                }
                GoalVerificationApplyOutcome::Waiting
            }
        }
        GoalVerdict::Met => {
            session.goal_set_status(GoalStatus::Completed);
            if let Some(goal) = &session.goal {
                if let Some(attempt) = goal.attempts.last() {
                    crate::wiring::buddy::finalize_met_proof(
                        &session.chat_id,
                        goal.version,
                        &goal.content,
                        &goal.criteria,
                        &attempt.verifier_reply,
                        attempt.at_ms,
                    );
                }
            }
            if let Some(card_id) = open_card_after_completion(session, trigger) {
                session.set_runtime_state(SessionState::Idle, None);
                card_notice = Some(card_finish_notice(&card_id));
            } else if trigger != "validate_goal" {
                session.set_runtime_state(SessionState::Completed, None);
            }
            GoalVerificationApplyOutcome::Finalized
        }
        GoalVerdict::Unmet(_) => {
            if let Some(attempt) = session.goal.as_ref().and_then(|goal| goal.attempts.last()) {
                crate::wiring::buddy::discard_pending_proof(
                    &session.chat_id,
                    &attempt.verifier_reply,
                );
            }
            if let Some(status) = held_status {
                session.goal_set_status(status);
                session.set_runtime_state(SessionState::Idle, None);
                GoalVerificationApplyOutcome::Continued
            } else {
                session.goal_set_status(GoalStatus::Active);
                session.goal_note_no_progress_turn();
                if trigger == "validate_goal" {
                    GoalVerificationApplyOutcome::Continued
                } else if session.goal_status != Some(GoalStatus::Active)
                    || session.goal.as_ref().is_some_and(|goal| {
                        goal.progress.no_progress_turns
                            >= crate::chat::goal_monitor::QUIESCENCE_NUDGES
                    })
                {
                    GoalVerificationApplyOutcome::Stalled
                } else {
                    session.set_runtime_state(SessionState::Idle, None);
                    GoalVerificationApplyOutcome::Rearmed
                }
            }
        }
    };
    deliver_verifier_event(
        session,
        event,
        push,
        tool_call_id,
        outcome == GoalVerificationApplyOutcome::Rearmed,
    );
    if let Some(notice) = card_notice {
        deliver_event(
            session,
            CARD_FINISH_SOURCE,
            notice,
            push,
            tool_call_id,
            true,
        );
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::goal_monitor::{
        try_apply_goal_nudge, GoalNudgeConfig, GoalNudgeOutcome, GoalNudgeSkip, GoalNudgeTrigger,
    };
    use refact_chat_api::FrozenRequestPrefix;
    use serde_json::json;
    use std::time::Instant;

    fn verifier_pending(session: &ChatSession) -> VerifierReadinessContinuation {
        VerifierReadinessContinuation {
            nonce: "verifier-original".into(),
            cancelled: Arc::new(AtomicBool::new(false)),
            ready: true,
            fork: GoalVerificationFork::capture(session),
            thread: serde_json::to_value(&session.thread).unwrap(),
            trigger: "validate_goal".into(),
            push: PushMode::Append,
            tool_call_id: Some("validate-original".into()),
            frontier: session
                .messages
                .iter()
                .map(|message| serde_json::to_value(message).unwrap())
                .collect(),
            command: session.active_command.clone(),
        }
    }

    #[test]
    fn progress_publication_preserves_parked_verification_and_other_commands_do_not() {
        let mut session = session_with_goal();
        session.verifier_readiness_pending = Some(verifier_pending(&session));
        let progress = serde_json::from_value(json!({
            "position": {"stage": {"label": "Waiting for checks"}}
        }))
        .unwrap();
        let command = refact_chat_api::CommandRequest {
            author: None,
            command: refact_chat_api::ChatCommand::UpdateGoal {
                note: None,
                plan: None,
                progress: Some(progress),
            },
            client_request_id: "report-progress".into(),
            priority: false,
            native_approval_guard: None,
            supervision_guard: None,
        };
        session.enqueue_command(command);
        let command = session.command_queue.pop_front().unwrap().command;
        let refact_chat_api::ChatCommand::UpdateGoal {
            progress: Some(progress),
            ..
        } = command
        else {
            panic!("expected progress update");
        };
        let revision = crate::chat::goal_role::goal_revision(&session);
        let persistence_version = session.trajectory_version;
        assert!(session.publish_work_progress(progress, None, revision));
        assert!(session.trajectory_version > persistence_version);
        let parked = session.verifier_readiness_pending.as_ref().unwrap();
        assert!(verifier_readiness_frontier_matches(&session, parked));
        session.increment_version();
        let parked = session.verifier_readiness_pending.as_ref().unwrap();
        assert!(!verifier_readiness_frontier_matches(&session, parked));
    }

    #[test]
    fn verifier_readiness_accepts_only_own_paired_result_not_human_or_rewrites() {
        for case in ["own", "other", "human", "rewrite", "goal"] {
            let mut session = session_with_goal();
            session.add_message(ChatMessage::new("user".into(), "original".into()));
            let pending = verifier_pending(&session);
            if case == "goal" {
                session.supersede_goal_verification();
            } else {
                let mut message = ChatMessage::new(
                    if case == "human" { "user" } else { "tool" }.into(),
                    "result".into(),
                );
                message.tool_call_id = if case == "other" {
                    "unrelated"
                } else {
                    "validate-original"
                }
                .into();
                session.add_message(message);
                if case == "rewrite" {
                    session.messages[0].content = ChatContent::SimpleText("rewritten".into());
                }
            }
            assert_eq!(
                verifier_readiness_frontier_matches(&session, &pending),
                case == "own",
                "{case}"
            );
            session.verifier_readiness_pending = Some(pending);
            assert_eq!(
                readiness_allowed_tool_result(&session, "verifier-original"),
                (case == "own").then(|| "validate-original".to_string()),
                "{case}"
            );
            assert!(readiness_allowed_tool_result(&session, "unrelated-nonce").is_none());
        }
    }

    #[tokio::test]
    async fn a_completion_request_drains_mail_but_not_a_stopped_feed_wake() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let mut session = ChatSession::new("completion-wake".into());
        session.start_stream().unwrap();
        let wake = crate::feeds::delivery::test_wake_delivery(&session.chat_id, "gone", 1);
        let key = wake.id.clone();
        assert_eq!(
            session.enqueue_delivery(wake).unwrap(),
            DeliveryOutcome::Queued
        );
        let kept = PendingDelivery::with_id(
            "kept",
            vec![ChatMessage::new("event".into(), "ordinary delivery".into())],
            PushMode::Append,
            "test",
            false,
        );
        assert_eq!(
            session.enqueue_delivery(kept).unwrap(),
            DeliveryOutcome::Queued
        );
        session.draft_message.take();
        session.set_runtime_state(SessionState::Idle, None);
        let session = Arc::new(AMutex::new(session));
        let outcome = verify_goal_before_completion_with_request(
            app,
            session.clone(),
            super::super::goal_completion::TRIGGER,
            Some("superseded"),
        )
        .await;
        assert!(matches!(outcome, GoalCompletionGateOutcome::Passthrough));
        let session = session.lock().await;
        assert_eq!(session.delivery_status(&key), DeliveryStatus::Failed);
        assert_eq!(session.delivery_status("kept"), DeliveryStatus::Delivered);
        assert!(session.delivery_wake_sources.is_empty());
        assert_eq!(session.messages.len(), 1);
        assert_eq!(
            session.messages[0].content.content_text_only(),
            "ordinary delivery"
        );
    }

    #[tokio::test]
    async fn adopted_goal_verifier_paths_fail_closed_without_mutation() {
        use refact_work_core::store::goals::{GoalWorkCustody, GoalWorkRevision};
        use refact_work_core::WorkKey;

        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let mut session = session_with_goal();
        session.goal_set_status(GoalStatus::Verifying);
        session.project_goal_custody = Some(GoalWorkCustody {
            key: WorkKey::goal("adopted-verifier"),
            origin_chat_id: "origin".into(),
            controller_chat_id: Some(session.chat_id.clone()),
            revision: GoalWorkRevision {
                custody: 1,
                state: 2,
            },
        });
        let fork = GoalVerificationFork::capture(&session);
        let session = Arc::new(AMutex::new(session));
        assert!(matches!(
            verify_goal_before_completion(app.clone(), session.clone(), "finish").await,
            GoalCompletionGateOutcome::VerificationUnavailable
        ));
        let outcome = apply_goal_verdict_for_chat(
            &app,
            &session,
            "finish",
            GoalVerifierReply {
                verdict: GoalVerdict::Met,
                verifier_reply: "late verdict".into(),
                tokens: 1,
                criteria_verdicts: vec![],
            },
            fork,
            PushMode::Append,
            None,
        )
        .await;
        assert_eq!(outcome, GoalVerificationApplyOutcome::Superseded);
        let live = session.lock().await;
        assert_eq!(live.goal_status, Some(GoalStatus::Verifying));
        assert!(live.goal.as_ref().unwrap().attempts.is_empty());
    }

    #[tokio::test]
    async fn completion_request_only_emits_report_for_current_met_verdict() {
        use super::super::queue::take_test_command;
        use crate::chat::{enqueue_test_send, queued_user_message};
        use refact_chat_api::NotificationEvent;
        use crate::knowledge_graph::kg_structs::KnowledgeFrontmatter;
        use crate::memories::{create_frontmatter, memories_add_dedup};

        let workspace = tempfile::tempdir().unwrap();
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        *app.gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![workspace.path().to_path_buf()];
        let existing = memories_add_dedup(
            app.gcx.clone(),
            &create_frontmatter(Some("Done"), &[], &[], &[], "task-report"),
            "Verified work",
        )
        .await
        .unwrap();
        let mut notifications = app.gcx.notification_events_tx.as_ref().unwrap().subscribe();
        let knowledge_index = app.gcx.knowledge_index.lock().await;
        for (verdict, stale, expected) in [
            (
                GoalVerdict::Unmet(vec!["missing evidence".into()]),
                false,
                false,
            ),
            (GoalVerdict::Met, true, false),
            (GoalVerdict::Met, false, true),
        ] {
            let mut session = session_with_goal();
            let goal_id = super::super::goal_role::current_base_goal(&session)
                .unwrap()
                .message_id;
            let revision = super::super::goal_role::goal_revision(&session);
            let mut result = ChatMessage::new("tool".into(), "verification_requested".into());
            result.tool_call_id = "complete".into();
            result.extra.insert(
                super::super::goal_completion::REQUEST_KEY.into(),
                json!({
                    "goal_id": goal_id, "revision":revision,
                    "report":{"summary":"Done", "report":"Verified work"},
                }),
            );
            session.add_message(result);
            session.goal_set_status(GoalStatus::Verifying);
            let fork = GoalVerificationFork::capture(&session);
            if stale {
                session.add_message(ChatMessage::new(
                    "user".into(),
                    "Stop and reconsider".into(),
                ));
            }
            let session = Arc::new(AMutex::new(session));
            let apply = apply_goal_verdict_for_chat(
                &app,
                &session,
                super::super::goal_completion::TRIGGER,
                GoalVerifierReply {
                    verdict,
                    verifier_reply: "evaluation".into(),
                    tokens: 0,
                    criteria_verdicts: vec![],
                },
                fork,
                PushMode::Append,
                Some("complete"),
            );
            let outcome = tokio::select! {
                biased;
                outcome = apply => outcome,
                event = notifications.recv() => {
                    panic!("completion notified but still blocking the queue: {event:?}");
                }
            };
            assert_eq!(outcome == GoalVerificationApplyOutcome::Finalized, expected);
            let mut live = session.lock().await;
            assert_eq!(
                live.messages
                    .iter()
                    .filter(|message| message
                        .extra
                        .get("goal_completion")
                        .and_then(serde_json::Value::as_bool)
                        == Some(true))
                    .count(),
                usize::from(expected)
            );
            if expected {
                assert!(matches!(
                    notifications.try_recv().unwrap(),
                    NotificationEvent::TaskDone { chat_id, tool_call_id, summary, knowledge_path: None }
                        if chat_id == live.chat_id && tool_call_id == "complete" && summary == "Done"
                ));
                assert_eq!(live.runtime.state, SessionState::Completed);
                for id in ["first", "second"] {
                    enqueue_test_send(&mut live, queued_user_message(id, json!({"content": id})));
                }
                live.turn_depth = 1;
                drop(live);
                assert!(take_test_command(&session).await.is_none());
                session.lock().await.turn_depth = 0;
                for id in ["first", "second"] {
                    let request = take_test_command(&session).await.unwrap();
                    assert_eq!(request.client_request_id, id);
                    assert!(session
                        .lock()
                        .await
                        .settings
                        .get_mut()
                        .unwrap()
                        .take_preparing(id)
                        .is_some());
                }
                assert!(take_test_command(&session).await.is_none());
            } else {
                assert!(matches!(
                    notifications.try_recv(),
                    Err(tokio::sync::broadcast::error::TryRecvError::Empty)
                ));
            }
        }
        drop(knowledge_index);
        app.gcx.goal_report_archives.wait_for_archive().await;
        let text = tokio::fs::read_to_string(existing.path()).await.unwrap();
        let (frontmatter, _) = KnowledgeFrontmatter::parse(&text);
        assert_eq!(frontmatter.occurrences, 2);
    }

    #[tokio::test]
    async fn readiness_deferral_has_no_verdict_attempt_or_token_charge() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let mut session = session_with_goal();
        session.goal_set_status(GoalStatus::Verifying);
        let fork = GoalVerificationFork::capture(&session);
        session.verifier_readiness_pending = Some(verifier_pending(&session));
        let before = session.goal.as_ref().unwrap().progress.clone();
        let session = Arc::new(AMutex::new(session));
        let reply = GoalVerifierReply {
            verdict: GoalVerdict::Wait(GoalWait::new(
                GoalWaitSubject::Event {
                    name: "review_readiness:job".into(),
                },
                None,
            )),
            verifier_reply: String::new(),
            tokens: 0,
            criteria_verdicts: vec![],
        };
        assert_eq!(
            apply_goal_verdict_for_chat(
                &app,
                &session,
                "validate_goal",
                reply,
                fork,
                PushMode::Append,
                Some("validate-original")
            )
            .await,
            GoalVerificationApplyOutcome::Waiting
        );
        let session = session.lock().await;
        assert_eq!(session.goal_status, Some(GoalStatus::Active));
        assert!(session.goal.as_ref().unwrap().attempts.is_empty());
        assert_eq!(session.goal.as_ref().unwrap().progress, before);
        assert!(session.command_queue.is_empty());
        assert!(session.review_readiness_resume_nonce.is_none());
    }

    #[test]
    fn readiness_pending_prevents_goal_monitor_from_mutating_frontier() {
        let mut session = session_with_goal();
        session.set_runtime_state(SessionState::Idle, None);
        session.verifier_readiness_pending = Some(verifier_pending(&session));
        let version = session.trajectory_version;
        let messages = serde_json::to_value(&session.messages).unwrap();
        assert_eq!(
            try_apply_goal_nudge(
                &mut session,
                GoalNudgeTrigger::Monitor,
                epoch_ms_now(),
                Instant::now(),
                GoalNudgeConfig::default(),
                None,
            ),
            GoalNudgeOutcome::Skipped(GoalNudgeSkip::IntentionallyWaiting)
        );
        assert_eq!(session.trajectory_version, version);
        assert_eq!(serde_json::to_value(&session.messages).unwrap(), messages);
        assert!(session.command_queue.is_empty());
    }

    #[test]
    fn readiness_boundary_parks_after_own_result_before_frontier_changes() {
        let mut session = session_with_goal();
        session.verifier_readiness_pending = Some(verifier_pending(&session));
        let mut result = ChatMessage::new("tool".into(), "verification pending".into());
        result.tool_call_id = "validate-original".into();
        session.add_message(result);
        let version = session.trajectory_version;
        let messages = serde_json::to_value(&session.messages).unwrap();
        assert!(
            super::super::generation::park_pending_verifier_at_generation_boundary(&mut session)
        );
        assert_eq!(session.runtime.state, SessionState::Idle);
        assert_eq!(session.trajectory_version, version);
        assert_eq!(serde_json::to_value(&session.messages).unwrap(), messages);
        assert_eq!(
            readiness_allowed_tool_result(&session, "verifier-original"),
            Some("validate-original".into())
        );
    }

    #[test]
    fn readiness_failure_backoff_is_scoped_and_does_not_fabricate_verdict() {
        let mut session = session_with_goal();
        session.verifier_readiness_pending = Some(verifier_pending(&session));
        assert!(!fail_verifier_readiness_observer(
            &mut session,
            "older-nonce",
            "cancelled"
        ));
        assert!(session.verifier_readiness_pending.is_some());
        assert!(session.goal_verification_blocked_until_ms.is_none());
        assert!(fail_verifier_readiness_observer(
            &mut session,
            "verifier-original",
            "cancelled"
        ));
        assert!(session.verifier_readiness_pending.is_none());
        assert!(session.goal_verification_blocked_until_ms.is_some());
        assert!(session.goal.as_ref().unwrap().attempts.is_empty());
        assert!(session.command_queue.is_empty());
    }

    #[test]
    fn readiness_foreground_resume_preserves_command_and_yields_to_human_cancel() {
        for case in ["resume", "human", "cancel", "paused"] {
            let mut session = session_with_goal();
            session.active_command.model_override = Some("restricted-model".into());
            let pending = verifier_pending(&session);
            session.active_command = ActiveCommandContext::default();
            session.set_runtime_state(SessionState::Idle, None);
            match case {
                "human" => {
                    session.enqueue_command(CommandRequest {
                        author: None,
                        native_approval_guard: None,
                        supervision_guard: None,
                        client_request_id: "human-priority".into(),
                        priority: true,
                        command: ChatCommand::Regenerate {},
                    });
                }
                "cancel" => pending.cancelled.store(true, Ordering::SeqCst),
                "paused" => session.runtime.paused = true,
                _ => {}
            }
            assert_eq!(
                restore_verifier_foreground_command(&mut session, &pending),
                case == "resume",
                "{case}"
            );
            if case == "resume" {
                assert_eq!(
                    session.active_command.model_override.as_deref(),
                    Some("restricted-model")
                );
                assert!(session.command_queue.is_empty());
            }
        }
    }

    fn session_with_goal() -> ChatSession {
        let mut session = ChatSession::new("goal-verifier-test".to_string());
        session.install_goal(
            "agent",
            "ship feature\n- tests pass",
            true,
            GoalBudget::default(),
        );
        session.set_runtime_state(SessionState::ExecutingTools, None);
        session
    }

    #[test]
    fn selected_verdict_delivery_waits_for_tool_result_and_whole_turn() {
        for push in [PushMode::Preempt, PushMode::Append, PushMode::WhenIdle] {
            let mut session = session_with_goal();
            session.turn_depth = 1;
            session.add_message(ChatMessage {
                role: "assistant".into(),
                tool_calls: Some(vec![crate::call_validation::ChatToolCall {
                    id: "validate".into(),
                    index: Some(0),
                    function: crate::call_validation::ChatToolFunction {
                        name: "validate_goal".into(),
                        arguments: "{}".into(),
                    },
                    tool_type: "function".into(),
                    extra_content: None,
                    started_at_ms: None,
                    completed_at_ms: None,
                }]),
                ..Default::default()
            });
            session.goal_set_status(GoalStatus::Verifying);
            let fork = GoalVerificationFork::at(&session, None);
            let outcome = apply_goal_verdict_guarded_with_delivery(
                &mut session,
                "validate_goal",
                GoalVerifierReply {
                    verdict: GoalVerdict::Met,
                    verifier_reply: "GOAL: MET".into(),
                    tokens: 1,
                    criteria_verdicts: Vec::new(),
                },
                fork,
                push,
                Some("validate"),
            );
            assert_eq!(outcome, GoalVerificationApplyOutcome::Finalized);
            assert_eq!(session.pending_deliveries[0].push, push);
            assert!(!session.abort_flag.load(Ordering::SeqCst));
            session.add_message(ChatMessage {
                role: "tool".into(),
                tool_call_id: "validate".into(),
                ..Default::default()
            });
            session.set_runtime_state(SessionState::Idle, None);
            session.drain_pending_deliveries();
            assert_eq!(
                session.pending_deliveries.is_empty(),
                push != PushMode::WhenIdle
            );
            session.turn_depth = 0;
            session.drain_pending_deliveries();
            assert!(session.pending_deliveries.is_empty());
            assert_eq!(
                session.messages.last().unwrap().extra["event"]["payload"]["kind"],
                json!("verified")
            );
        }
    }

    #[test]
    fn malformed_verdict_is_unavailable_but_real_gaps_are_unmet() {
        assert_eq!(
            parse_goal_verdict("GOAL: UNMET", false),
            GoalVerdict::Inconclusive
        );
        assert_eq!(
            parse_goal_verdict("GOAL: UNMET\n- missing test", false),
            GoalVerdict::Unmet(vec!["missing test".into()])
        );
        assert_eq!(
            parse_goal_verdict("GOAL: MET", true),
            GoalVerdict::Inconclusive
        );
        assert_eq!(parse_goal_verdict("", false), GoalVerdict::Inconclusive);
        assert_eq!(
            parse_goal_verdict("maybe", false),
            GoalVerdict::Inconclusive
        );
    }

    /// A wait carries its subject or it is not a wait. Every accepted form names
    /// something that can settle; the bare form is refused.
    #[test]
    fn a_wait_verdict_must_name_a_typed_subject() {
        let cases = [
            (
                "GOAL: WAIT process:proc-7",
                GoalWaitSubject::Process {
                    process_id: "proc-7".to_string(),
                },
                None,
            ),
            (
                "GOAL: WAIT agent:bgagent-3",
                GoalWaitSubject::Child {
                    agent_id: "bgagent-3".to_string(),
                },
                None,
            ),
            (
                "GOAL: WAIT event:ci-run-42 until 1730000000000",
                GoalWaitSubject::Event {
                    name: "ci-run-42".to_string(),
                },
                Some(1_730_000_000_000),
            ),
            (
                "GOAL: WAIT deadline:1730000000000",
                GoalWaitSubject::Deadline {
                    until_ms: 1_730_000_000_000,
                },
                Some(1_730_000_000_000),
            ),
        ];
        for (answer, subject, deadline_ms) in cases {
            let verdict = parse_goal_verdict(answer, false);
            let GoalVerdict::Wait(wait) = verdict else {
                panic!("{answer} did not parse as a wait: {verdict:?}");
            };
            assert_eq!(wait.subject, subject, "{answer}");
            assert_eq!(wait.deadline_ms, deadline_ms, "{answer}");
        }

        for untyped in [
            "GOAL: WAIT",
            "GOAL: WAIT ",
            "GOAL: WAIT for the build",
            "GOAL: WAIT process:",
            "GOAL: WAIT unicorn:7",
        ] {
            assert_eq!(
                parse_goal_verdict(untyped, false),
                GoalVerdict::Inconclusive,
                "{untyped} must not become a wait"
            );
        }

        assert_eq!(
            parse_goal_verdict("GOAL: WAIT process:proc-7", true),
            GoalVerdict::Inconclusive,
            "a verifier that called a tool is inconclusive, never waiting"
        );
    }

    /// Applying a wait parks the goal instead of finishing or failing it: no
    /// completion, no no-progress turn, and the subject is recorded.
    #[test]
    fn a_wait_verdict_parks_the_goal_without_completing_or_stalling_it() {
        let mut session = session_with_goal();
        session.goal_set_status(GoalStatus::Verifying);
        let wait = GoalWait::new(
            GoalWaitSubject::Process {
                process_id: "proc-7".to_string(),
            },
            Some(99_000),
        );

        let outcome = apply_goal_verdict(
            &mut session,
            "finish",
            GoalVerifierReply {
                verdict: GoalVerdict::Wait(wait),
                verifier_reply: "GOAL: WAIT process:proc-7".to_string(),
                tokens: 3,
                criteria_verdicts: Vec::new(),
            },
            None,
        );

        assert_eq!(outcome, GoalVerificationApplyOutcome::Waiting);
        assert_eq!(session.goal_status, Some(GoalStatus::Active));
        assert_ne!(session.goal_status, Some(GoalStatus::Completed));
        assert_eq!(session.runtime.state, SessionState::Idle);
        let goal = session.goal.as_ref().unwrap();
        assert_eq!(goal.progress.no_progress_turns, 0);
        assert_eq!(goal.attempts[0].verdict, "wait");
        assert_eq!(goal.wait.as_ref().unwrap().deadline_ms, Some(99_000));
        assert!(goal.wait.as_ref().unwrap().since_ms > 0);
        assert!(session.command_queue.is_empty());
        assert!(
            session.delivery_wake_sources.is_empty(),
            "a wait must not wake the chat back up"
        );
        assert_eq!(
            session.messages.last().unwrap().extra["event"]["payload"]["kind"],
            json!("waiting")
        );
    }

    /// A held goal is not overridden by a wait: the user's pause wins.
    #[test]
    fn a_wait_verdict_never_overrides_a_paused_goal() {
        let mut session = session_with_goal();
        session.goal_set_status(GoalStatus::Verifying);
        session.goal_set_status(GoalStatus::Paused);

        let outcome = apply_goal_verdict(
            &mut session,
            "finish",
            GoalVerifierReply {
                verdict: GoalVerdict::Wait(GoalWait::new(
                    GoalWaitSubject::Event {
                        name: "ci".to_string(),
                    },
                    None,
                )),
                verifier_reply: "GOAL: WAIT event:ci".to_string(),
                tokens: 3,
                criteria_verdicts: Vec::new(),
            },
            None,
        );

        assert_eq!(outcome, GoalVerificationApplyOutcome::Continued);
        assert_eq!(session.goal_status, Some(GoalStatus::Paused));
        assert!(session.goal_wait().is_none());
    }

    #[tokio::test]
    async fn verifier_cancel_uses_user_interrupt_not_existing_finish_abort() {
        let session_arc = Arc::new(AMutex::new(session_with_goal()));
        {
            let session = session_arc.lock().await;
            session.abort_flag.store(true, Ordering::SeqCst);
        }

        assert!(!verifier_cancel_requested(&session_arc).await);
        {
            let session = session_arc.lock().await;
            assert!(session.abort_flag.load(Ordering::SeqCst));
            session.user_interrupt_flag.store(true, Ordering::SeqCst);
        }
        assert!(verifier_cancel_requested(&session_arc).await);
    }

    #[test]
    fn verifier_fork_uses_active_history_only() {
        let mut session = session_with_goal();
        session.add_message(ChatMessage::new(
            "assistant".into(),
            "ARCHIVED_VERIFIER_SENTINEL".into(),
        ));
        let mut active = ChatMessage::new("user".into(), "active evidence".into());
        active.message_id = "active-evidence".into();
        let boundary = refact_core::active_context::make_reconstruction_report(
            vec![active],
            Default::default(),
        )
        .unwrap();
        session.messages.push(boundary);
        let inputs = goal_verifier_prepare_inputs(&session, false).unwrap();
        let serialized = serde_json::to_string(&inputs.messages).unwrap();
        assert!(serialized.contains("active evidence"));
        assert!(!serialized.contains("ARCHIVED_VERIFIER_SENTINEL"));
        assert!(session.messages.iter().any(|m| m
            .content
            .content_text_only()
            .contains("ARCHIVED_VERIFIER_SENTINEL")));
    }

    #[test]
    fn verifier_fork_rejects_legacy_without_migrating() {
        let mut session = session_with_goal();
        let mut legacy = ChatMessage::new("assistant".into(), "summary".into());
        legacy.summarized_range = Some((0, 0));
        session.messages.push(legacy);
        assert!(goal_verifier_prepare_inputs(&session, false).is_err());
        assert_eq!(
            session.messages.last().unwrap().summarized_range,
            Some((0, 0))
        );
    }

    #[test]
    fn verifier_request_uses_fixed_preamble_and_preserves_parent_state() {
        let mut session = session_with_goal();
        session.thread.frozen_request_prefix = Some(FrozenRequestPrefix {
            schema_version: 1,
            code_mode: false,
            created_at: "2026-01-01T00:00:00Z".into(),
            system_prompt: Some("never replay legacy cached system".into()),
            tools_canonical: Some(json!([{"name": "finish"}])),
        });
        session.thread.previous_response_id = Some("parent-response".into());
        session.add_message(ChatMessage::new(
            "system".into(),
            "parent mode instructions".into(),
        ));
        session.add_message(tool_availability_notice(&HashSet::from(["shell".into()])));
        session.add_message(ChatMessage::new("user".into(), "please ship".into()));
        session.add_message(ChatMessage {
            role: "assistant".into(),
            content: ChatContent::SimpleText("working".into()),
            thinking_blocks: Some(vec![json!({"type": "thinking", "signature": "sig-1"})]),
            ..Default::default()
        });
        let original = serde_json::to_value(&session.messages).unwrap();
        session.thread.code_mode_enabled = Some(false);
        let off = goal_verifier_prepare_inputs(&session, true).unwrap();
        session.thread.code_mode_enabled = Some(true);
        let on = goal_verifier_prepare_inputs(&session, true).unwrap();
        let text = goal_verifier_prepare_inputs(&session, false).unwrap();
        for inputs in [&off, &on, &text] {
            assert_eq!(inputs.messages[0].role, "system");
            assert_eq!(
                inputs.messages[0].content.content_text_only(),
                BASE_SYSTEM_PROMPT
            );
            assert_eq!(
                inputs
                    .messages
                    .iter()
                    .filter(|message| message.role == "system")
                    .count(),
                1
            );
            assert!(inputs.messages.iter().any(|m| m.role == "cd_instruction"
                && m.content.content_text_only() == "parent mode instructions"));
            assert!(inputs.messages.iter().any(|m| m
                .thinking_blocks
                .as_ref()
                .is_some_and(|b| b[0]["signature"] == "sig-1")));
            assert!(!inputs.messages.iter().any(|m| m
                .content
                .content_text_only()
                .contains("Available tools: shell")));
            assert!(inputs
                .messages
                .last()
                .unwrap()
                .extra
                .contains_key("goal_verification"));
            assert!(inputs.options.frozen_request_prefix.is_none());
            assert!(inputs.thread.frozen_request_prefix.is_none());
            assert!(inputs.thread.previous_response_id.is_none());
            assert!(!inputs.options.prepend_system_prompt);
            assert!(!inputs.options.allow_at_commands);
            assert!(!inputs.options.allow_tool_prerun);
            assert_eq!(inputs.options.parallel_tool_calls, Some(false));
        }
        let descriptors = serde_json::to_value(provider_tool_descriptions(true)).unwrap();
        for inputs in [&off, &on] {
            assert_eq!(serde_json::to_value(&inputs.tools).unwrap(), descriptors);
            assert!(matches!(inputs.options.tool_choice, Some(ToolChoice::Auto)));
            assert!(inputs.messages.iter().any(|m| m
                .content
                .content_text_only()
                .contains("Available tools: python")));
            assert_eq!(
                inputs.sampling_parameters.max_new_tokens,
                GOAL_VERIFIER_TOOL_ROUND_TOKENS
            );
        }
        assert!(text.tools.is_empty());
        assert!(text.options.tool_choice.is_none());
        assert!(text.messages.iter().any(|m| m
            .content
            .content_text_only()
            .contains("No tools are available")));
        assert_eq!(
            text.sampling_parameters.max_new_tokens,
            GOAL_VERIFIER_MAX_TOKENS
        );
        assert_eq!(serde_json::to_value(&session.messages).unwrap(), original);
        assert_eq!(
            session.thread.previous_response_id.as_deref(),
            Some("parent-response")
        );
        assert!(session.thread.frozen_request_prefix.is_some());
    }

    #[test]
    fn unusable_reply_charges_only_the_current_fork_and_never_creates_a_gap() {
        for stale in [false, true] {
            let mut session = session_with_goal();
            assert_eq!(
                begin_goal_verification_if_needed(&mut session),
                GoalVerificationBegin::Started
            );
            let fork = GoalVerificationFork::capture(&session);
            if stale {
                session.goal_set_status(GoalStatus::Paused);
            }
            let reply = goal_verifier_reply_from_choice(ChoiceFinal {
                content: "GOAL: UNMET".into(),
                usage: Some(ChatUsage {
                    total_tokens: 17,
                    ..Default::default()
                }),
                ..Default::default()
            });
            let hook = crate::chat::goal_validation_hook::goal_validation_extra(&Ok(reply.clone()));
            assert_eq!(hook["outcome"], "error");
            assert_eq!(hook["judge_tokens"], 17);
            assert_eq!(hook["gaps"], json!([]));
            let outcome = apply_goal_verdict_guarded(&mut session, "finish", reply, fork);
            let goal = session.goal.as_ref().unwrap();
            assert!(goal.attempts.is_empty());
            assert_eq!(goal.progress.no_progress_turns, 0);
            assert!(session.command_queue.is_empty());
            if stale {
                assert_eq!(outcome, GoalVerificationApplyOutcome::Superseded);
                assert_eq!(goal.status, GoalStatus::Paused);
                assert_eq!(goal.progress.tokens_used, 0);
                assert!(session.goal_verification_blocked_until_ms.is_none());
            } else {
                assert_eq!(outcome, GoalVerificationApplyOutcome::Unavailable);
                assert_eq!(goal.status, GoalStatus::Active);
                assert_eq!(goal.progress.tokens_used, 17);
                assert_eq!(goal.progress.turns_used, 1);
                assert_eq!(
                    begin_goal_verification_if_needed(&mut session),
                    GoalVerificationBegin::Blocked
                );
            }
        }
    }

    #[test]
    fn verifier_tool_call_never_counts_as_a_final_verdict() {
        let choice = ChoiceFinal {
            content: "GOAL: MET".into(),
            tool_calls_raw: vec![json!({"id":"malformed"})],
            ..Default::default()
        };
        assert!(verifier_tool_calls(&choice).is_none());
        assert_eq!(
            goal_verifier_reply_from_choice(choice).verdict,
            GoalVerdict::Inconclusive
        );
        let choice = ChoiceFinal {
            content: "GOAL: MET".into(),
            ..Default::default()
        };
        assert_eq!(
            goal_verifier_reply_from_choice(choice).verdict,
            GoalVerdict::Met
        );
    }

    #[test]
    fn validate_delivery_uses_selected_push_after_own_result() {
        for push in [PushMode::Preempt, PushMode::Append, PushMode::WhenIdle] {
            let mut session = session_with_goal();
            session.turn_depth = 1;
            session.goal_set_status(GoalStatus::Verifying);
            session.add_message(ChatMessage {
                role: "assistant".into(),
                tool_calls: Some(vec![crate::call_validation::ChatToolCall {
                    id: "validate".into(),
                    index: Some(0),
                    function: crate::call_validation::ChatToolFunction {
                        name: "validate_goal".into(),
                        arguments: "{}".into(),
                    },
                    tool_type: "function".into(),
                    extra_content: None,
                    started_at_ms: None,
                    completed_at_ms: None,
                }]),
                ..Default::default()
            });
            let fork = GoalVerificationFork::at(&session, None);
            let outcome = apply_goal_verdict_guarded_with_delivery(
                &mut session,
                "validate_goal",
                GoalVerifierReply {
                    verdict: GoalVerdict::Unmet(vec!["tests".into()]),
                    verifier_reply: "GOAL: UNMET".into(),
                    tokens: 1,
                    criteria_verdicts: Vec::new(),
                },
                fork,
                push,
                Some("validate"),
            );
            assert_eq!(outcome, GoalVerificationApplyOutcome::Continued);
            assert_eq!(session.pending_deliveries.len(), 1);
            assert_eq!(session.pending_deliveries[0].push, push);
            assert!(!session.abort_flag.load(Ordering::SeqCst));
            session.add_message(ChatMessage {
                role: "tool".into(),
                tool_call_id: "validate".into(),
                ..Default::default()
            });
            session.set_runtime_state(SessionState::Idle, None);
            session.drain_pending_deliveries();
            assert_eq!(
                session.pending_deliveries.is_empty(),
                push != PushMode::WhenIdle
            );
            session.turn_depth = 0;
            session.drain_pending_deliveries();
            assert!(session.pending_deliveries.is_empty());
            assert_eq!(
                session.messages.last().unwrap().extra["event"]["payload"]["kind"],
                "verification_gaps"
            );
        }
    }

    #[test]
    fn apply_goal_verdict_met_from_validate_goal_keeps_chat_running() {
        let mut session = session_with_goal();
        session.goal_set_status(GoalStatus::Verifying);

        let outcome = apply_goal_verdict(
            &mut session,
            "validate_goal",
            GoalVerifierReply {
                verdict: GoalVerdict::Met,
                verifier_reply: "GOAL: MET".to_string(),
                tokens: 11,
                criteria_verdicts: Vec::new(),
            },
            None,
        );

        assert_eq!(outcome, GoalVerificationApplyOutcome::Finalized);
        assert_eq!(session.runtime.state, SessionState::ExecutingTools);
        assert_eq!(session.goal_status, Some(GoalStatus::Completed));
        assert!(session.command_queue.is_empty());
    }

    fn card_session(link_type: Option<&str>, card_id: Option<&str>) -> ChatSession {
        let mut session = session_with_goal();
        session.thread.link_type = link_type.map(str::to_string);
        session.thread.task_meta = Some(TaskMeta {
            task_id: "task-1".into(),
            role: "agents".into(),
            agent_id: Some("agent-1".into()),
            card_id: card_id.map(str::to_string),
            planner_chat_id: Some("planner-1".into()),
        });
        session.set_runtime_state(SessionState::Idle, None);
        session.goal_set_status(GoalStatus::Verifying);
        session
    }

    fn met_reply() -> GoalVerifierReply {
        GoalVerifierReply {
            verdict: GoalVerdict::Met,
            verifier_reply: "GOAL: MET".to_string(),
            tokens: 7,
            criteria_verdicts: Vec::new(),
        }
    }

    fn card_finish_notices(session: &ChatSession) -> usize {
        session
            .messages
            .iter()
            .filter(|message| {
                message
                    .extra
                    .get("event")
                    .is_some_and(|event| event["source"] == CARD_FINISH_SOURCE)
            })
            .count()
    }

    async fn assert_one_ordinary_wake(session: &Arc<AMutex<ChatSession>>) {
        let selected = super::super::queue::select_next_command(session)
            .await
            .unwrap()
            .command
            .expect("the notice must wake the worker for another turn");
        assert!(matches!(selected.command, ChatCommand::Regenerate {}));
        assert!(!session.lock().await.goal_wake_turn);
        let next = super::super::queue::select_next_command(session)
            .await
            .unwrap();
        assert!(next.command.is_none());
    }

    #[tokio::test]
    async fn passed_completion_report_leaves_a_card_worker_to_call_agent_finish() {
        for link_type in [Some("task_agent"), None] {
            let mut session = card_session(link_type, Some("T-4"));

            let outcome = apply_goal_verdict(
                &mut session,
                super::super::goal_completion::TRIGGER,
                met_reply(),
                None,
            );

            assert_eq!(outcome, GoalVerificationApplyOutcome::Finalized);
            assert_eq!(session.goal_status, Some(GoalStatus::Completed));
            assert_eq!(session.runtime.state, SessionState::Idle, "{link_type:?}");
            assert_eq!(card_finish_notices(&session), 1, "{link_type:?}");
            let notice = session.messages.last().unwrap().content.content_text_only();
            assert!(
                notice.contains("T-4") && notice.contains("agent_finish"),
                "{notice}"
            );
            assert_one_ordinary_wake(&Arc::new(AMutex::new(session))).await;
        }
    }

    #[tokio::test]
    async fn passed_completion_tool_call_wakes_its_card_worker_after_the_verdict() {
        let workspace = tempfile::tempdir().unwrap();
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        *app.gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![workspace.path().to_path_buf()];
        let mut session = card_session(Some("task_agent"), Some("T-4"));
        let goal_id = super::super::goal_role::current_base_goal(&session)
            .unwrap()
            .message_id;
        let revision = super::super::goal_role::goal_revision(&session);
        let mut result = ChatMessage::new("tool".into(), "verification_requested".into());
        result.tool_call_id = "complete".into();
        result.extra.insert(
            super::super::goal_completion::REQUEST_KEY.into(),
            json!({
                "goal_id": goal_id, "revision": revision,
                "report": {"summary": "Done", "report": "Verified work"},
            }),
        );
        session.add_message(result);
        let fork = GoalVerificationFork::capture(&session);
        let session = Arc::new(AMutex::new(session));

        let outcome = apply_goal_verdict_for_chat(
            &app,
            &session,
            super::super::goal_completion::TRIGGER,
            met_reply(),
            fork,
            PushMode::Append,
            Some("complete"),
        )
        .await;

        assert_eq!(outcome, GoalVerificationApplyOutcome::Finalized);
        {
            let live = session.lock().await;
            assert_eq!(live.runtime.state, SessionState::Idle);
            let after: Vec<String> = live
                .messages
                .iter()
                .skip_while(|message| message.tool_call_id != "complete")
                .skip(1)
                .map(|message| match message.extra.get("event") {
                    Some(event) => format!("{}@{}", event["subkind"], event["source"]),
                    None => message.role.clone(),
                })
                .collect();
            assert_eq!(
                after,
                [
                    r#""goal_pursuit"@"chat.goal_verifier""#,
                    r#""system_notice"@"chat.card_finish""#,
                    "plain_text",
                ]
            );
        }
        assert_one_ordinary_wake(&session).await;
    }

    #[test]
    fn other_passed_verdicts_keep_their_previous_session_state() {
        let completion = super::super::goal_completion::TRIGGER;
        let trace = super::super::trajectories::internal_trace_link_type("title_generation");
        let mut ordinary = session_with_goal();
        ordinary.goal_set_status(GoalStatus::Verifying);
        let mut stopping = card_session(Some("task_agent"), Some("T-4"));
        stopping.set_runtime_state(SessionState::ExecutingTools, None);
        let mut asking = card_session(Some("task_agent"), Some("T-4"));
        asking.set_runtime_state(SessionState::WaitingUserInput, None);
        let worker = || card_session(Some("task_agent"), Some("T-4"));
        let cases = [
            (
                "ordinary chat",
                ordinary,
                completion,
                SessionState::Completed,
            ),
            (
                "native subagent",
                card_session(Some("subagent"), Some("T-4")),
                completion,
                SessionState::Completed,
            ),
            (
                "delegate",
                card_session(Some("delegate"), Some("T-4")),
                completion,
                SessionState::Completed,
            ),
            (
                "internal trace",
                card_session(Some(&trace), Some("T-4")),
                completion,
                SessionState::Completed,
            ),
            (
                "worker without a card",
                card_session(Some("task_agent"), None),
                completion,
                SessionState::Completed,
            ),
            (
                "stop in the same step",
                stopping,
                completion,
                SessionState::Completed,
            ),
            (
                "question in the same step",
                asking,
                completion,
                SessionState::Completed,
            ),
            (
                "finished card",
                worker(),
                "agent_finish",
                SessionState::Completed,
            ),
            (
                "validated card",
                worker(),
                "validate_goal",
                SessionState::Idle,
            ),
        ];
        for (name, mut session, trigger, state) in cases {
            let outcome = apply_goal_verdict(&mut session, trigger, met_reply(), None);

            assert_eq!(outcome, GoalVerificationApplyOutcome::Finalized, "{name}");
            assert_eq!(session.goal_status, Some(GoalStatus::Completed), "{name}");
            assert_eq!(session.runtime.state, state, "{name}");
            assert_eq!(card_finish_notices(&session), 0, "{name}");
            assert!(session.delivery_wake_sources.is_empty(), "{name}");
        }
    }

    #[test]
    fn apply_goal_verdict_unmet_preserves_stop_requested_during_verification() {
        let mut session = session_with_goal();
        session.goal_set_status(GoalStatus::Verifying);
        session.goal_set_status(GoalStatus::Stopped);

        let outcome = apply_goal_verdict(
            &mut session,
            "finish",
            GoalVerifierReply {
                verdict: GoalVerdict::Unmet(vec!["missing test".to_string()]),
                verifier_reply: "GOAL: UNMET\n- missing test".to_string(),
                tokens: 13,
                criteria_verdicts: Vec::new(),
            },
            None,
        );

        assert_eq!(outcome, GoalVerificationApplyOutcome::Continued);
        assert_eq!(session.runtime.state, SessionState::Idle);
        assert_eq!(session.goal_status, Some(GoalStatus::Stopped));
        assert!(!session
            .command_queue
            .iter()
            .any(|request| matches!(request.command, ChatCommand::Regenerate {})));
    }

    #[test]
    fn verifier_failure_returns_unavailable_without_fabricated_unmet() {
        let mut session = session_with_goal();
        session.goal_set_status(GoalStatus::Verifying);

        let outcome = handle_verifier_failure(&mut session, "finish", "model not found");

        assert_eq!(outcome, GoalCompletionGateOutcome::VerificationUnavailable);
        assert_eq!(session.goal_status, Some(GoalStatus::Active));
        let goal = session.goal.as_ref().unwrap();
        assert!(goal.attempts.is_empty());
        assert!(session.command_queue.is_empty());
        let blocked_events = session
            .messages
            .iter()
            .filter(|message| {
                message
                    .extra
                    .get("event")
                    .and_then(|event| event.get("payload"))
                    .and_then(|payload| payload.get("kind"))
                    .and_then(|kind| kind.as_str())
                    == Some("verification_blocked")
            })
            .count();
        assert_eq!(blocked_events, 1);
        assert!(goal
            .events
            .iter()
            .any(|event| event.text.contains("Goal verification unavailable")));
    }

    #[test]
    fn verifier_failure_preserves_stop_requested_during_verification() {
        let mut session = session_with_goal();
        session.goal_set_status(GoalStatus::Verifying);
        session.goal_set_status(GoalStatus::Stopped);

        let outcome = handle_verifier_failure(&mut session, "finish", "network error");

        assert_eq!(outcome, GoalCompletionGateOutcome::VerificationUnavailable);
        assert_eq!(session.goal_status, Some(GoalStatus::Stopped));
        assert!(session.command_queue.is_empty());
        assert!(session.goal_verification_blocked_until_ms.is_some());
    }

    #[test]
    fn apply_goal_verdict_discards_verdict_when_status_changed_after_epoch() {
        let mut session = session_with_goal();
        session.goal_set_status(GoalStatus::Verifying);
        let epoch = session.goal_ledger_last_seq();
        session.goal_set_status_reason(GoalStatus::Stopped, "goal_control");
        let attempts_before = session.goal.as_ref().unwrap().attempts.len();

        let outcome = apply_goal_verdict(
            &mut session,
            "finish",
            GoalVerifierReply {
                verdict: GoalVerdict::Unmet(vec!["missing".to_string()]),
                verifier_reply: "GOAL: UNMET\n- missing".to_string(),
                tokens: 5,
                criteria_verdicts: Vec::new(),
            },
            Some(epoch),
        );

        assert_eq!(outcome, GoalVerificationApplyOutcome::Superseded);
        assert_eq!(session.goal_status, Some(GoalStatus::Stopped));
        assert_eq!(
            session.goal.as_ref().unwrap().attempts.len(),
            attempts_before
        );
        assert!(session.command_queue.is_empty());
    }

    #[test]
    fn apply_goal_verdict_unmet_preserves_pause_requested_during_verification() {
        let mut session = session_with_goal();
        session.goal_set_status(GoalStatus::Verifying);
        session.goal_set_status(GoalStatus::Paused);

        let outcome = apply_goal_verdict(
            &mut session,
            "finish",
            GoalVerifierReply {
                verdict: GoalVerdict::Unmet(vec!["missing test".to_string()]),
                verifier_reply: "GOAL: UNMET\n- missing test".to_string(),
                tokens: 13,
                criteria_verdicts: Vec::new(),
            },
            None,
        );

        assert_eq!(outcome, GoalVerificationApplyOutcome::Continued);
        assert_eq!(session.runtime.state, SessionState::Idle);
        assert_eq!(session.goal_status, Some(GoalStatus::Paused));
        assert!(!session
            .command_queue
            .iter()
            .any(|request| matches!(request.command, ChatCommand::Regenerate {})));
    }

    const EVIDENCE_AUTHOR: &str = "agent-1";

    fn evidence_defaults() -> EvidenceDefaults {
        EvidenceDefaults {
            timeout_secs: 60,
            output_cap_bytes: 4_000,
        }
    }

    fn criterion(id: &str, command: Option<&str>, hint: Option<&str>) -> GoalCriterion {
        GoalCriterion {
            id: id.to_string(),
            text: format!("{id} holds"),
            verify_hint: hint.map(ToString::to_string),
            verify_command: command.map(ToString::to_string),
        }
    }

    fn goal_evidence(
        criteria: &[GoalCriterion],
        outcomes: &[(EvidenceVerdict, Option<i32>)],
    ) -> GoalEvidence {
        let specs = specs_from_criteria(criteria, EVIDENCE_AUTHOR, &evidence_defaults());
        let records = specs
            .iter()
            .zip(outcomes)
            .map(|(spec, (verdict, exit_code))| {
                let mut record = unexecuted_record(
                    spec,
                    *verdict,
                    VerificationOutcome::Unknown,
                    format!("verdict {}", verdict.label()),
                );
                record.exit_code = *exit_code;
                record
            })
            .collect::<Vec<_>>();
        let gates = evaluate_goal_gates(&specs, &records);
        GoalEvidence {
            specs,
            records,
            gates,
        }
    }

    fn judge_says(text: &str, verdict: GoalVerdict) -> GoalVerifierReply {
        GoalVerifierReply {
            verdict,
            verifier_reply: text.to_string(),
            tokens: 42,
            criteria_verdicts: parse_criteria_verdicts(text),
        }
    }

    fn session_with_criteria(criteria: Vec<GoalCriterion>) -> ChatSession {
        let mut session = ChatSession::new("goal-gate-test".to_string());
        session.install_goal_with_criteria(
            "agent",
            "ship feature\n- tests pass",
            true,
            GoalBudget::default(),
            criteria,
        );
        session.set_runtime_state(SessionState::ExecutingTools, None);
        session
    }

    fn unmet_gaps(reply: &GoalVerifierReply) -> Vec<String> {
        match &reply.verdict {
            GoalVerdict::Unmet(gaps) => gaps.clone(),
            other => panic!("expected an unmet verdict, got {other:?}"),
        }
    }

    fn verdict_for(reply: &GoalVerifierReply, id: &str) -> CriterionVerdict {
        reply
            .criteria_verdicts
            .iter()
            .find(|verdict| verdict.id == id)
            .unwrap_or_else(|| panic!("no verdict for {id}"))
            .clone()
    }

    #[test]
    fn a_failing_required_gate_makes_the_goal_unmet_even_when_the_judge_says_met() {
        let criteria = vec![criterion("C1", Some("cargo test --lib"), None)];
        let evidence = goal_evidence(&criteria, &[(EvidenceVerdict::Failed, Some(1))]);
        let judged = judge_says("GOAL: MET\nCRITERION C1: MET", GoalVerdict::Met);

        assert!(
            !evidence.gates.judge_allowed(),
            "a failing required gate must keep the judge out of the decision"
        );
        let reply = goal_verdict_from_evidence(&evidence, Some(judged));

        let gaps = unmet_gaps(&reply);
        assert!(gaps[0].contains("cargo test --lib"), "{}", gaps[0]);
        assert!(gaps[0].contains("exit code 1"), "{}", gaps[0]);
        let verdict = verdict_for(&reply, "C1");
        assert!(!verdict.met);
        assert_eq!(verdict.source, VerdictSource::Measured);
        assert_eq!(verdict.evidence.unwrap().exit_code, Some(1));

        let mut session = session_with_criteria(criteria);
        session.goal_set_status(GoalStatus::Verifying);
        let outcome = apply_goal_verdict(&mut session, "finish", reply, None);

        assert_eq!(outcome, GoalVerificationApplyOutcome::Rearmed);
        assert_eq!(session.goal_status, Some(GoalStatus::Active));
        assert_ne!(session.goal_status, Some(GoalStatus::Completed));
        let attempt = &session.goal.as_ref().unwrap().attempts[0];
        assert_eq!(attempt.verdict, "unmet");
        assert_eq!(attempt.criteria_verdicts[0].source, VerdictSource::Measured);
    }

    #[test]
    fn evidence_decides_measured_criteria_and_the_judge_decides_the_rest() {
        let criteria = vec![
            criterion("C1", Some("cargo test --lib"), None),
            criterion("C2", None, Some("read the docs")),
        ];
        let evidence = goal_evidence(&criteria, &[(EvidenceVerdict::Passed, Some(0))]);
        assert!(evidence.gates.judge_allowed());

        let reply = goal_verdict_from_evidence(
            &evidence,
            Some(judge_says(
                "GOAL: UNMET\nCRITERION C1: UNMET — the model doubts it\nCRITERION C2: UNMET — docs missing",
                GoalVerdict::Unmet(vec!["docs missing".to_string()]),
            )),
        );

        let measured = verdict_for(&reply, "C1");
        assert_eq!(measured.source, VerdictSource::Measured);
        assert!(
            measured.met,
            "executed evidence outranks the model here too"
        );
        let reference = measured.evidence.unwrap();
        assert_eq!(reference.spec_id, "criterion:C1");
        assert_eq!(reference.command, "cargo test --lib");
        assert_eq!(reference.exit_code, Some(0));
        assert_eq!(reference.verdict, "passed");

        let judged = verdict_for(&reply, "C2");
        assert_eq!(judged.source, VerdictSource::Judged);
        assert!(judged.evidence.is_none());
        assert_eq!(judged.note, "docs missing");
        assert_eq!(unmet_gaps(&reply), vec!["docs missing".to_string()]);
    }

    #[test]
    fn a_gate_verdict_is_still_discarded_when_the_goal_or_trajectory_moved_on() {
        let criteria = vec![criterion("C1", Some("cargo test --lib"), None)];
        let evidence = goal_evidence(&criteria, &[(EvidenceVerdict::Failed, Some(1))]);

        let mut stale_epoch = session_with_criteria(criteria.clone());
        stale_epoch.goal_set_status(GoalStatus::Verifying);
        let fork = GoalVerificationFork::capture(&stale_epoch);
        stale_epoch.goal_set_status_reason(GoalStatus::Stopped, "goal_control");

        assert_eq!(
            apply_goal_verdict_guarded(
                &mut stale_epoch,
                "finish",
                goal_verdict_from_evidence(&evidence, None),
                fork,
            ),
            GoalVerificationApplyOutcome::Superseded
        );
        assert!(stale_epoch.goal.as_ref().unwrap().attempts.is_empty());

        let mut stale_version = session_with_criteria(criteria);
        stale_version.goal_set_status(GoalStatus::Verifying);
        let fork = GoalVerificationFork::at(&stale_version, None);
        stale_version.increment_version();

        assert_eq!(
            apply_goal_verdict_guarded(
                &mut stale_version,
                "finish",
                goal_verdict_from_evidence(&evidence, None),
                fork,
            ),
            GoalVerificationApplyOutcome::Superseded
        );
        assert!(stale_version.goal.as_ref().unwrap().attempts.is_empty());
        assert_eq!(stale_version.goal_status, Some(GoalStatus::Active));
    }
}
