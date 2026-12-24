//! The turn that answers accepted prompts, and the one outcome each prompt gets.
//!
//! A prompt is open from its admission until its `submission_finished`. The queue processor settles
//! the open prompts whenever it is about to choose work: the handler, tool loop, goal bookkeeping
//! and delivery drain of the previous command are done by then, so what they left on the session
//! tells whether the turn goes on, waits for someone or is over.

use std::sync::atomic::Ordering;

use refact_chat_api::{
    GoalStatus, PendingQuestionStatus, PromptContinuation, PromptOutcome, PromptOutcomeKind,
    PromptWait, SendEvent,
};
use sha2::{Digest, Sha256};

use super::generation::normalize_stop_reason;
use super::types::{ChatCommand, ChatSession, SessionState};
use crate::call_validation::ChatMessage;

/// Outcome codes that more than one place reports.
pub(crate) const STOPPED: &str = "stopped";
pub(crate) const SUPERSEDED: &str = "superseded";
pub(crate) const NOT_SENT: &str = "not_sent";
pub(super) const WORKER_STOPPED: &str = "worker_stopped";

const QUEUE_BOUNDARY: &str = "queue-boundary";
const MAX_OUTCOME_MESSAGE: usize = 2000;

#[derive(Default)]
pub(crate) struct PromptRun {
    /// The prompts this turn answers, the current one last. They end together.
    members: Vec<Member>,
    /// Taken from the queue; its message is not part of the turn yet.
    claimed: Option<Claimed>,
    /// Held back until the user decides about its browser context.
    parked: Option<String>,
    /// Ends the turn whatever else happens to it.
    stop: Option<PromptOutcome>,
    /// Why the current step ended without a reply; void once something continues the turn.
    failure: Option<PromptOutcome>,
    /// The current step ended with a reply that calls no tools, or a tool ended the turn.
    answered: bool,
    finish_reason: Option<String>,
    /// The command being run was stopped before its turn began.
    stopped_early: bool,
}

struct Member {
    request_id: String,
    message_id: Option<String>,
    reached_model: bool,
}

struct Claimed {
    request_id: String,
    stop: Option<PromptOutcome>,
    failure: Option<PromptOutcome>,
}

/// Where a prompt is, for a client that wants to stop exactly this one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PromptPlace {
    /// It is what the chat works on.
    Current,
    /// Its message is being prepared while an earlier prompt's turn is held.
    Steering,
    /// A later prompt has taken over its turn.
    Overtaken,
    Parked,
    Elsewhere,
}

impl PromptRun {
    fn forget(&mut self, request_id: &str) {
        self.members
            .retain(|member| member.request_id != request_id);
        if self
            .claimed
            .as_ref()
            .is_some_and(|claimed| claimed.request_id == request_id)
        {
            self.claimed = None;
        }
        if self.parked.as_deref() == Some(request_id) {
            self.parked = None;
        }
    }

    fn place(&self, request_id: &str) -> PromptPlace {
        let claimed = self.claimed.as_ref().map(|claimed| &claimed.request_id);
        if claimed.is_some_and(|id| id == request_id) {
            return if self.members.is_empty() {
                PromptPlace::Current
            } else {
                PromptPlace::Steering
            };
        }
        if self.parked.as_deref() == Some(request_id) {
            return PromptPlace::Parked;
        }
        match self
            .members
            .iter()
            .position(|member| member.request_id == request_id)
        {
            Some(index) if index + 1 == self.members.len() && claimed.is_none() => {
                PromptPlace::Current
            }
            Some(_) => PromptPlace::Overtaken,
            None => PromptPlace::Elsewhere,
        }
    }

    pub(crate) fn note_reached_model(&mut self) {
        for member in &mut self.members {
            member.reached_model = true;
        }
    }
}

pub(crate) fn cancelled(code: &str) -> PromptOutcome {
    PromptOutcome::with_code(PromptOutcomeKind::Cancelled, code)
}

fn worker_stopped(kind: PromptOutcomeKind) -> PromptOutcome {
    PromptOutcome::with_code(kind, WORKER_STOPPED)
        .explained("Refact closed or restarted this chat before the prompt's turn ended.")
}

/// For a prompt that was open when its chat was last saved: the file does not tell what followed.
pub(super) fn left_open() -> PromptOutcome {
    PromptOutcome::with_code(PromptOutcomeKind::Unknown, WORKER_STOPPED).explained(
        "Refact closed this chat or stopped, and cannot tell how far it got with this message. \
         Look at the chat before you send it again.",
    )
}

fn snake_case(name: &str) -> String {
    let mut code = String::with_capacity(name.len() + 4);
    for (index, letter) in name.char_indices() {
        if letter.is_ascii_uppercase() && index > 0 {
            code.push('_');
        }
        code.push(letter.to_ascii_lowercase());
    }
    code
}

impl ChatSession {
    fn prompt_run(&mut self) -> &mut PromptRun {
        &mut self.settings.get_mut().unwrap().prompt
    }

    pub(crate) fn has_open_prompts(&self) -> bool {
        let settings = self.settings.lock().unwrap();
        !settings.prompt.members.is_empty() || settings.prompt.claimed.is_some()
    }

    /// Whether no open prompt waits for anything but its user.
    pub(crate) fn open_prompt_waits_for_user(&self) -> bool {
        let waits = [PromptWait::Question, PromptWait::ToolApproval];
        !self.has_open_prompts() || self.prompt_wait().is_some_and(|wait| waits.contains(&wait))
    }

    pub(crate) fn prompt_place(&self, request_id: &str) -> PromptPlace {
        self.settings.lock().unwrap().prompt.place(request_id)
    }

    /// The prompt's message is taken up. A turn that is still open is joined once the message is
    /// part of it.
    pub(crate) fn claim_prompt(&mut self, request_id: &str) {
        let settings = self.settings.get_mut().unwrap();
        // Stop also gives up what still waits in the queue.
        let given_up = settings
            .preparing_pin(request_id)
            .is_some_and(|pin| pin.hook_cancellation.is_cancelled());
        let run = &mut settings.prompt;
        if run.parked.as_deref() == Some(request_id) {
            run.parked = None;
        }
        run.claimed = Some(Claimed {
            request_id: request_id.to_owned(),
            stop: given_up.then(|| cancelled(STOPPED)),
            failure: None,
        });
    }

    /// The chat's last message is the claimed prompt's, possibly before hooks allow a turn about it.
    pub(crate) fn note_prompt_appended(&mut self) {
        let settings = self.settings.get_mut().unwrap();
        if let (Some(claimed), Some(message)) = (&settings.prompt.claimed, self.messages.last()) {
            let sends = &mut settings.sends;
            sends.note_appended(&claimed.request_id, &message.message_id);
        }
    }

    /// The claimed prompt's message starts or steers the turn from here on.
    pub(crate) fn attach_prompt(&mut self, request_id: &str) {
        let message_id = self.settings.get_mut().unwrap().awaiting_message_id.clone();
        self.attach_message(request_id, message_id);
    }

    /// The answer to a question goes on with the open turn. Without one it starts a turn of its own,
    /// which ends like that of a prompt.
    pub(crate) fn append_answer(&mut self, request_id: &str, answer: ChatMessage) {
        let is_prompt = !self.has_open_prompts();
        if is_prompt {
            let settings_revision = self.settings_revision();
            let digest = Sha256::digest(answer.content.content_text_only().as_bytes());
            let sends = &mut self.settings.get_mut().unwrap().sends;
            let client_message_id = Some(request_id.to_owned());
            sends.remember_digest(
                request_id,
                digest.into(),
                settings_revision,
                client_message_id.clone(),
            );
            // Before the message, so that a client which sees the answer knows whether to wait.
            self.publish_send_event(SendEvent::SubmissionAccepted {
                request_id: request_id.to_owned(),
                client_message_id,
                settings_revision,
                priority: false,
            });
            self.claim_prompt(request_id);
        }
        self.append_admitted_input(answer);
        if is_prompt {
            let message_id = self.messages.last().map(|answer| answer.message_id.clone());
            self.attach_message(request_id, message_id);
        }
    }

    fn attach_message(&mut self, request_id: &str, message_id: Option<String>) {
        let settings = self.settings.get_mut().unwrap();
        let run = &mut settings.prompt;
        if !run
            .claimed
            .as_ref()
            .is_some_and(|claimed| claimed.request_id == request_id)
        {
            return;
        }
        let claimed = run.claimed.take().unwrap();
        for earlier in &run.members {
            settings.sends.join(&earlier.request_id, request_id);
        }
        run.members.push(Member {
            request_id: request_id.to_owned(),
            message_id: message_id.clone(),
            reached_model: false,
        });
        run.stop = claimed.stop;
        self.end_wait_for_work();
        self.begin_prompt_step();
        if let Some(message_id) = message_id {
            self.publish_prompt_saved(request_id, &message_id);
        }
    }

    pub(crate) fn park_prompt(&mut self, request_id: &str) {
        let run = self.prompt_run();
        run.forget(request_id);
        run.parked = Some(request_id.to_owned());
        self.publish_prompt_wait(request_id, Some(PromptWait::Browser));
    }

    /// Whatever the chat works on is stopped: its open turn and the prompt being prepared.
    pub(crate) fn stop_prompts(&mut self, outcome: PromptOutcome) {
        let early = self.commands_taken > 0 && self.turn_depth == 0;
        let run = self.prompt_run();
        run.stopped_early |= early;
        if !run.members.is_empty() {
            run.stop.get_or_insert_with(|| outcome.clone());
        }
        if let Some(claimed) = &mut run.claimed {
            claimed.stop.get_or_insert(outcome);
        }
    }

    /// Stops a prompt whose turn a later one has taken over, or is about to. If no other prompt
    /// is part of that turn it is over, whatever becomes of the later one. True when that one is
    /// stopped as well, so that the chat works for nobody any more.
    pub(crate) fn stop_overtaken_prompt(&mut self, request_id: &str) -> bool {
        self.finish_prompt(request_id, cancelled(STOPPED));
        let run = self.prompt_run();
        if !run.members.is_empty() {
            return false;
        }
        run.stop = None;
        self.delivery_wake_sources.remove(QUEUE_BOUNDARY);
        self.end_wait_for_work();
        self.claimed_prompt_stopped()
    }

    /// Stops only the prompt being prepared; the turn it would have steered goes on without it.
    pub(crate) fn stop_claimed_prompt(&mut self) {
        let settings = self.settings.get_mut().unwrap();
        settings.cancel_preparing_hook();
        if let Some(claimed) = &mut settings.prompt.claimed {
            claimed.stop.get_or_insert_with(|| cancelled(STOPPED));
        }
    }

    pub(crate) fn claimed_prompt_stopped(&self) -> bool {
        let settings = self.settings.lock().unwrap();
        let claimed = settings.prompt.claimed.as_ref();
        claimed.is_some_and(|claimed| claimed.stop.is_some())
    }

    /// The command being run was stopped before its turn began, so no turn may begin. The abort
    /// flags stay raised until the command ends: nothing else would tell it.
    pub(crate) fn stopped_early(&self) -> bool {
        self.settings.lock().unwrap().prompt.stopped_early
    }

    /// The turn was stopped and must not reach the model any more.
    pub(crate) fn prompt_turn_stopped(&self) -> bool {
        let settings = self.settings.lock().unwrap();
        settings.prompt.stopped_early || settings.prompt.stop.is_some()
    }

    /// The command being run is the stop itself and begins no turn: the abort flags stay raised for
    /// whatever else watches them.
    pub(crate) fn forget_early_stop(&mut self) {
        self.prompt_run().stopped_early = false;
    }

    /// The command ended: its stop has taken effect and must not reach a later turn.
    pub(crate) fn finish_early_stop(&mut self) {
        if std::mem::take(&mut self.prompt_run().stopped_early) {
            self.abort_flag.store(false, Ordering::SeqCst);
            self.user_interrupt_flag.store(false, Ordering::SeqCst);
            self.begin_execution_origin();
        }
    }

    /// The turn takes another step: what the previous one left behind does not end it.
    pub(crate) fn begin_prompt_step(&mut self) {
        let run = self.prompt_run();
        run.failure = None;
        run.answered = false;
        run.finish_reason = None;
    }

    /// The next step makes way for a queued message: the reply before it does not end the turn.
    pub(crate) fn yield_next_step(&mut self) -> bool {
        let yields = self.yield_to_queued_commands_at_boundary();
        if yields {
            self.begin_prompt_step();
        }
        yields
    }

    /// Why the turn ends without a finished reply, unless something continues it.
    pub(crate) fn note_prompt_failure(&mut self, outcome: PromptOutcome) {
        let run = self.prompt_run();
        if let Some(claimed) = &mut run.claimed {
            claimed.failure.get_or_insert(outcome);
        } else if !run.members.is_empty() {
            run.failure.get_or_insert(outcome);
        }
    }

    /// The reply was given up; `delivery` tells whether its request may have reached the model.
    pub(super) fn note_prompt_undelivered(
        &mut self,
        code: super::notifications::RecoveryCode,
        delivery: super::notifications::DeliveryState,
        message: &str,
    ) {
        use super::notifications::DeliveryState::*;
        let kind = match delivery {
            KnownUnsent | NoWork => PromptOutcomeKind::NotStarted,
            PossiblyDelivered => PromptOutcomeKind::Unknown,
            Delivered => PromptOutcomeKind::Failed,
        };
        let code = serde_json::to_value(code)
            .ok()
            .and_then(|code| code.as_str().map(str::to_owned))
            .unwrap_or_else(|| "reply_unavailable".into());
        self.note_prompt_failure(PromptOutcome::with_code(kind, code).explained(message));
    }

    /// A reply ended; `kept` is the message it became, if any. Without that or a reason, the model
    /// was never asked.
    pub(crate) fn note_prompt_reply(
        &mut self,
        finish_reason: Option<&str>,
        kept: Option<&ChatMessage>,
    ) {
        let answered = kept.is_some_and(|reply| !super::generation::calls_tools(reply));
        let run = self.prompt_run();
        if finish_reason.is_some() || kept.is_some() {
            run.note_reached_model();
        }
        run.finish_reason = finish_reason.map(str::to_owned);
        run.answered = answered;
    }

    /// The model ended without a usable reply, which the turn reports as a failure.
    pub(crate) fn note_prompt_finish_reason(&mut self, finish_reason: Option<&str>) {
        self.prompt_run().finish_reason = finish_reason.map(str::to_owned);
    }

    /// A tool ended the turn, so no reply follows its result.
    pub(crate) fn note_prompt_ended_by_tool(&mut self) {
        if !self.user_interrupt_flag.load(Ordering::Acquire) {
            self.prompt_run().answered = true;
        }
    }

    /// The prompt goes to its conversation: every client can see the message.
    pub(crate) fn publish_prompt_saved(&mut self, request_id: &str, message_id: &str) {
        if self.settings.get_mut().unwrap().sends.is_open(request_id) {
            self.publish_send_event(SendEvent::SubmissionSaved {
                request_id: request_id.to_owned(),
                message_id: message_id.to_owned(),
                journal_id: None,
                store_sequence: None,
            });
        }
    }

    fn publish_prompt_wait(&mut self, request_id: &str, waiting: Option<PromptWait>) {
        let changed = self
            .settings
            .get_mut()
            .unwrap()
            .sends
            .open(request_id)
            .is_some_and(|row| row.waiting != waiting);
        if changed {
            self.publish_send_event(SendEvent::SubmissionWaiting {
                request_id: request_id.to_owned(),
                waiting,
            });
        }
    }

    pub(crate) fn set_prompt_waiting(&mut self, waiting: Option<PromptWait>) {
        let members: Vec<_> = self
            .prompt_run()
            .members
            .iter()
            .map(|member| member.request_id.clone())
            .collect();
        for request_id in members {
            self.publish_prompt_wait(&request_id, waiting);
        }
    }

    /// The chat works, unless a script of the running tool asks for approval.
    pub fn note_prompt_running(&mut self) {
        let asking = match self.runtime.state {
            SessionState::ExecutingTools => !self.runtime.python_approvals.is_empty(),
            SessionState::Generating => false,
            _ => return,
        };
        self.set_prompt_waiting(asking.then_some(PromptWait::ToolApproval));
    }

    /// The prompt was given up before its message became part of a turn.
    pub(crate) fn finish_refused_prompt(&mut self, request_id: &str, outcome: PromptOutcome) {
        let run = self.prompt_run();
        let claimed = run.claimed.as_mut();
        let stop = claimed
            .filter(|claimed| claimed.request_id == request_id)
            .and_then(|claimed| claimed.stop.take());
        self.finish_prompt(request_id, stop.unwrap_or(outcome));
    }

    /// Publishes the prompt's outcome, unless it already has one.
    pub(crate) fn finish_prompt(&mut self, request_id: &str, mut outcome: PromptOutcome) {
        let settings = self.settings.get_mut().unwrap();
        settings.prompt.forget(request_id);
        if !settings.sends.is_open(request_id) {
            return;
        }
        outcome.message = outcome
            .message
            .map(|message| crate::llm::safe_truncate(&message, MAX_OUTCOME_MESSAGE).to_string());
        self.publish_send_event(SendEvent::SubmissionFinished {
            request_id: request_id.to_owned(),
            outcome,
        });
    }

    /// Ends the prompts of the open turn together.
    fn finish_turn(&mut self, mut outcome: PromptOutcome) {
        if self.prompt_run().members.is_empty() {
            return;
        }
        let last_message_id = self.last_reply_id();
        let run = self.prompt_run();
        let members = std::mem::take(&mut run.members);
        run.stop = None;
        run.failure = None;
        run.answered = false;
        outcome.finish_reason = run.finish_reason.take();
        outcome.last_message_id = last_message_id;
        if outcome.kind != PromptOutcomeKind::Cancelled && self.goal_goes_on() {
            outcome.continuation = Some(PromptContinuation::Goal);
        }
        // The yielded turn is over: only a queued message may start work now.
        self.delivery_wake_sources.remove(QUEUE_BOUNDARY);
        for member in members {
            let mut outcome = outcome.clone();
            if outcome.kind == PromptOutcomeKind::NotStarted && member.reached_model {
                outcome.kind = PromptOutcomeKind::Failed;
            }
            self.finish_prompt(&member.request_id, outcome);
        }
    }

    /// Every open prompt ends here: the chat closes and nothing will tell what became of them.
    pub(crate) fn finish_prompts_on_close(&mut self) {
        let settings = self.settings.get_mut().unwrap();
        settings.prompt = PromptRun::default();
        for request_id in settings.sends.open_ids() {
            let sends = &self.settings.get_mut().unwrap().sends;
            let kind = if sends.was_appended(&request_id) {
                PromptOutcomeKind::Unknown
            } else {
                PromptOutcomeKind::NotStarted
            };
            self.finish_prompt(&request_id, worker_stopped(kind));
        }
    }

    /// The history was edited, rewound or replaced: a turn whose message is gone is over.
    pub(crate) fn note_prompt_history_changed(&mut self) {
        let settings = self.settings.get_mut().unwrap();
        let asked = settings.prompt.members.last();
        if asked
            .and_then(|member| member.message_id.as_ref())
            .is_some_and(|id| !self.messages.iter().any(|row| &row.message_id == id))
        {
            self.finish_turn(cancelled(SUPERSEDED));
        }
    }

    /// Called with nothing running, before the processor chooses its next work. True when a prompt
    /// ended.
    pub(crate) fn settle_prompts(&mut self) -> bool {
        let open = self.settings.get_mut().unwrap().sends.open_ids().len();
        if let Some(claimed) = self.prompt_run().claimed.take() {
            let outcome = claimed.stop.or(claimed.failure).unwrap_or_else(|| {
                PromptOutcome::with_code(PromptOutcomeKind::NotStarted, NOT_SENT)
            });
            self.finish_prompt(&claimed.request_id, outcome);
        }
        let settings = self.settings.get_mut().unwrap();
        if settings.browser.is_none() {
            if let Some(parked) = settings.prompt.parked.take() {
                let outcome = PromptOutcome::with_code(PromptOutcomeKind::NotStarted, NOT_SENT);
                self.finish_prompt(&parked, outcome);
            }
        }
        if !self.prompt_run().members.is_empty() {
            if let Some(outcome) = self.prompt_run().stop.take() {
                self.finish_turn(outcome);
            } else if let Some(waiting) = self.prompt_wait() {
                self.set_prompt_waiting(Some(waiting));
            } else if !self.prompt_turn_goes_on() {
                let outcome = self.prompt_turn_outcome();
                self.finish_turn(outcome);
            }
        }
        self.settings.get_mut().unwrap().sends.open_ids().len() < open
    }

    /// The turn is parked until agents finish or its timer fires.
    pub(crate) fn waits_for_work(&self) -> bool {
        self.runtime.state == SessionState::WaitingUserInput
            && (self.wake_up_at.is_some() || !self.waiting_for_card_ids.is_empty())
    }

    fn end_wait_for_work(&mut self) {
        if self.waits_for_work() {
            self.set_runtime_state(SessionState::Idle, None);
        }
    }

    /// A message was given up, which does not end what the turn before it waits for.
    pub(crate) fn idle_unless_waiting_for_work(&mut self) {
        if !self.waits_for_work() {
            self.set_runtime_state(SessionState::Idle, None);
        }
    }

    fn prompt_wait(&self) -> Option<PromptWait> {
        if self.runtime.interruption.is_some() {
            return None;
        }
        if self.review_readiness_pending.is_some() || self.verifier_readiness_pending.is_some() {
            return Some(PromptWait::Readiness);
        }
        // A pause holds back work, of which a completed run has none left.
        if self.planner_paused() && self.runtime.state != SessionState::Completed {
            return Some(PromptWait::PlannerPause);
        }
        match self.runtime.state {
            // The engine also pauses a turn it cannot go on with. Nobody is asked then.
            SessionState::Paused if !self.runtime.pause_reasons.is_empty() => {
                Some(PromptWait::ToolApproval)
            }
            SessionState::WaitingIde => Some(PromptWait::Ide),
            SessionState::WaitingUserInput if !self.waiting_for_card_ids.is_empty() => {
                Some(PromptWait::Agents)
            }
            SessionState::WaitingUserInput if self.wake_up_at.is_some() => Some(PromptWait::Timer),
            SessionState::WaitingUserInput | SessionState::Idle if self.question_open() => {
                Some(PromptWait::Question)
            }
            _ => None,
        }
    }

    /// A question asked since the last message of the user is open. What landed in the chat after
    /// it, or what the model said about that, does not answer it, nor does a refused message or the
    /// answer to another question.
    fn question_open(&self) -> bool {
        let answers = |message: &ChatMessage| {
            let id = message
                .extra
                .get(refact_chat_api::CLIENT_MESSAGE_ID_EXTRA_KEY);
            let id = id.and_then(serde_json::Value::as_str);
            let mut sets = self.pending_questions.iter();
            id.is_some() && sets.any(|set| set.resolution_id.as_deref() == id)
        };
        self.messages
            .iter()
            .rev()
            .take_while(|message| {
                message.role != "user"
                    || !super::generation::is_prompt_turn_message(message)
                    || answers(message)
            })
            .flat_map(|message| message.tool_calls.iter().flatten())
            .any(|call| {
                self.pending_questions.iter().any(|set| {
                    set.status == PendingQuestionStatus::Pending && set.tool_call_id == call.id
                })
            })
    }

    /// The processor will continue this turn by itself.
    fn prompt_turn_goes_on(&self) -> bool {
        let answered = self.settings.lock().unwrap().prompt.answered;
        let held = self
            .runtime
            .recovery
            .as_ref()
            .is_some_and(|recovery| recovery.holds_goal());
        let wakes = !held
            && self
                .delivery_wake_sources
                .iter()
                .any(|source| *source != "goal" && (*source != QUEUE_BOUNDARY || !answered));
        let continues = || {
            self.command_queue.iter().any(|request| {
                matches!(
                    request.command,
                    ChatCommand::Regenerate {} | ChatCommand::StartCompressionContinuation {}
                )
            })
        };
        wakes
            || (!answered && continues())
            || super::decision_receipts::refusal_acknowledgement_running(self)
    }

    fn goal_goes_on(&self) -> bool {
        self.delivery_wake_sources.contains("goal")
            || self.goal.as_ref().is_some_and(|goal| {
                goal.active && matches!(goal.status, GoalStatus::Active | GoalStatus::Verifying)
            }) && !super::goal_monitor::goal_is_quiescent(self)
    }

    fn last_reply_id(&self) -> Option<String> {
        let settings = self.settings.lock().unwrap();
        let run = &settings.prompt;
        let own = run
            .members
            .first()
            .and_then(|member| member.message_id.as_deref());
        self.messages
            .iter()
            .rev()
            .take_while(|message| Some(message.message_id.as_str()) != own)
            .find(|message| {
                message.role == "assistant" && !super::diagnostics::is_ui_only_message(message)
            })
            .map(|message| message.message_id.clone())
    }

    /// How the turn ended, from what it left behind. Only a finished reply completes a prompt.
    fn prompt_turn_outcome(&self) -> PromptOutcome {
        use PromptOutcomeKind::*;
        let settings = self.settings.lock().unwrap();
        let run = &settings.prompt;
        if let Some(outcome) = &run.failure {
            return outcome.clone();
        }
        let finish_reason = run.finish_reason.as_deref().unwrap_or_default();
        if normalize_stop_reason(finish_reason).is_some()
            || finish_reason == "model_context_window_exceeded"
        {
            return PromptOutcome::new(MaxTokens);
        }
        // Anthropic wants to be asked for the rest of such a reply, which Refact does not do.
        if finish_reason == "pause_turn" {
            return PromptOutcome::with_code(Failed, "reply_paused").explained(
                "The provider paused its reply before it was finished. Send a message to go on.",
            );
        }
        if matches!(finish_reason, "refusal" | "content_filter") {
            return PromptOutcome::new(Refused);
        }
        let reached_model = run
            .members
            .last()
            .is_some_and(|member| member.reached_model);
        if self.runtime.interruption.is_some() || self.runtime.state == SessionState::Interrupted {
            return PromptOutcome::with_code(Failed, "interrupted")
                .explained(self.runtime.error.clone().unwrap_or_default());
        }
        if self.runtime.state == SessionState::Error || self.runtime.error.is_some() {
            return self.failed_turn_outcome(if reached_model { Failed } else { NotStarted });
        }
        if !reached_model {
            return PromptOutcome::with_code(NotStarted, NOT_SENT);
        }
        if self.runtime.state == SessionState::Completed {
            return PromptOutcome::new(Completed);
        }
        if matches!(finish_reason, "error" | "tool_error") {
            return PromptOutcome::with_code(Failed, "provider_error");
        }
        if !run.answered {
            return PromptOutcome::with_code(Unknown, "reply_missing")
                .explained("The turn ended without a reply from the model.");
        }
        PromptOutcome::new(Completed)
    }

    /// The chat works on this prompt from here on, as if it had come through the queue.
    #[cfg(test)]
    pub(crate) fn begin_prompt_for_test(&mut self, request_id: &str) {
        let settings_revision = self.settings_revision();
        let sends = &mut self.settings.get_mut().unwrap().sends;
        sends.remember_digest(request_id, [0; 32], settings_revision, None);
        self.publish_send_event(SendEvent::SubmissionAccepted {
            request_id: request_id.into(),
            client_message_id: None,
            settings_revision,
            priority: false,
        });
        self.claim_prompt(request_id);
        self.attach_prompt(request_id);
    }

    fn failed_turn_outcome(&self, kind: PromptOutcomeKind) -> PromptOutcome {
        use refact_core::recovery::RecoveryState;
        let error = self.runtime.recovery.as_ref().filter(|recovery| {
            matches!(
                recovery.state,
                RecoveryState::NeedsAction | RecoveryState::Exhausted
            )
        });
        match error.map(|recovery| &recovery.latest_error) {
            Some(error) => PromptOutcome::with_code(kind, snake_case(&error.category)).explained(
                if error.raw_error.trim().is_empty() {
                    error.title.clone()
                } else {
                    format!("{}: {}", error.title, error.raw_error)
                },
            ),
            None => PromptOutcome::with_code(kind, "turn_failed")
                .explained(self.runtime.error.clone().unwrap_or_default()),
        }
    }
}
