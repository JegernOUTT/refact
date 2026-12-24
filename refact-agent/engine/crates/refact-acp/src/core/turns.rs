//! Prompts of this client: sending, following and stopping them.

use std::time::Duration;

use futures::FutureExt;
use serde_json::{json, Value};
use tokio::sync::oneshot;

use super::compact::Compact;
use super::content::{plain_text, Message};
use super::outcome::{
    end, end_of, failed, is_under_way, stands_still, LOST, NOT_ASKED, NOT_STOPPED, UNSURE,
};
use super::asks::Ask;
use super::paths::Folder;
use super::session::{after, request_id, Event, Link, Session};
use super::{questions, CoreError, PromptEvent, PromptEvents, PromptTicket, Steered};
use crate::backend::{BackendError, EngineCall, EngineReply};
use crate::chat::{Outcome, OutcomeKind, RunState};
use crate::update::{
    Block, Failure, FailureCategory, FailureState, GoalStatus, Severity, TurnEnd, Update,
};

/// How long to look for a message that the engine may or may not have received.
const SEARCH_TIMEOUT: Duration = Duration::from_secs(15);
/// How long the stream may take to report an end that the engine already confirmed.
pub(super) const STREAM_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the engine may take to confirm that a cancelled turn stopped.
pub(super) const STOP_TIMEOUT: Duration = Duration::from_secs(60);
/// How long it may take to answer the request to stop one, before the next request follows.
const STOP_PATIENCE: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, PartialEq)]
enum Words {
    Message(Value),
    /// To the question that the prompt answers.
    Answer(String),
}

#[derive(Clone, Debug, PartialEq)]
enum Phase {
    /// Not sent: the chat's stream has to come back first, or what the client lends to arrive, or a
    /// setting that was chosen for it, or a compaction or a stop of the chat to end.
    Held(Words),
    Sending,
    /// The engine may have received it.
    Unsure,
    /// With the stream's subscription at that time.
    Accepted(u32),
}

/// The answer to a question that a prompt carries, until the chat shows what became of it.
struct Answer {
    ask: u64,
    /// It decides about a command of a child agent. The engine does that at once, and begins no turn.
    decides: bool,
    /// The request that brings it, once it was sent.
    request: Option<String>,
    /// The engine has it, though perhaps still in its queue.
    accepted: bool,
}

pub(super) struct Prompt {
    ticket: PromptTicket,
    /// The engine's name for the turn: the request id of this prompt, or for an answer to a question
    /// that of the prompt which led to the question, if that is still open. Empty when nothing is
    /// known of either.
    id: String,
    phase: Phase,
    /// What to send once more if it turns out that Refact did not run.
    again: Option<Words>,
    answer: Option<Answer>,
    /// The question that the agent does not wait for once this message is in the chat.
    passes_over: Option<u64>,
    /// The engine's row for this prompt was seen.
    seen: bool,
    /// Its work begins after this message of the chat, which is its own once it was inserted.
    message: Option<String>,
    cancelled: bool,
    stopping: bool,
    /// The client learns how its turn ends.
    awaited: bool,
    events: PromptEvents,
}

impl Prompt {
    pub(super) fn is_awaited(&self) -> bool {
        self.awaited
    }

    pub(super) fn is_held(&self) -> bool {
        matches!(self.phase, Phase::Held(_))
    }

    pub(super) fn is_before(&self, ticket: PromptTicket) -> bool {
        self.ticket.0 < ticket.0
    }

    fn accept(&mut self, epoch: u32) {
        if !matches!(self.phase, Phase::Accepted(_)) {
            (self.events)(PromptEvent::Accepted);
        }
        self.phase = Phase::Accepted(epoch);
    }

    fn carries(&self, ask: u64) -> bool {
        self.answer.as_ref().is_some_and(|answer| answer.ask == ask)
    }

    /// Refact took it, and nothing more can be heard of the chat.
    fn disconnected(&self, code: &'static str, message: &str) -> TurnEnd {
        let is_read = self.answer.as_ref().is_none_or(|answer| answer.decides);
        let hint = match is_read && self.message.is_some() {
            true => "Refact has the message: look at the chat for what became of it",
            // An engine that stops forgets what waits in its queue.
            false => {
                "Refact took the message, but may not have got to it: look at the chat before you send it again"
            }
        };
        failed(code, format!("{message}. {hint}"))
    }
}

/// The failure that a prompt may be about to end with. The client has to learn of it once, although
/// both the conversation and the end of the prompt tell of it.
#[derive(Default)]
pub(super) struct Failing {
    failure: Option<Failure>,
    /// The message of the end with which it was told. Prompts that ran together end alike.
    told_with: Option<String>,
}

impl Failing {
    /// Kept back, because the end of the prompt will tell it.
    pub(super) fn is_held(&self) -> bool {
        self.failure.is_some() && self.told_with.is_none()
    }
}

fn user_message(id: &str, message: Message) -> Value {
    let mut body = json!({
        "type": "user_message",
        "client_request_id": id,
        "client_message_id": id,
        "priority": false,
        "content": message.content,
    });
    if !message.context_files.is_empty() {
        body["context_files"] = json!(message.context_files);
    }
    body
}

fn is_open(view: &crate::chat::ChatView, id: &str) -> bool {
    view.submissions
        .get(id)
        .is_some_and(|row| row.outcome.is_none())
}

impl Session {
    pub(super) fn prompt(
        &mut self,
        ticket: PromptTicket,
        mut blocks: Vec<Block>,
        events: PromptEvents,
        awaited: bool,
    ) {
        if self.is_compact(&blocks) {
            self.compact(ticket, &blocks, events, awaited);
            return;
        }
        if let Some(paths) = &self.paths {
            paths.resolve(&mut blocks);
        }
        let text = plain_text(&blocks).filter(|text| questions::fits_comment(text));
        let answer = text.and_then(|text| Some((self.take_printed(&text)?, text)));
        let mut passes_over = None;
        let (id, words, answer) = match answer {
            // Which turn goes on with it shows once the engine took it.
            Some(((ask, decides), text)) => {
                let answer = Answer {
                    ask,
                    decides,
                    request: None,
                    accepted: false,
                };
                (String::new(), Words::Answer(text), Some(answer))
            }
            None => {
                passes_over = self.pass_over();
                let id = request_id();
                self.chat.expect_prompt(&id, &id);
                let folder = Folder {
                    workspace: &self.workspace,
                    paths: self.paths.as_ref(),
                };
                let body = user_message(&id, Message::in_folder(folder, &blocks));
                (id, Words::Message(body), None)
            }
        };
        self.prompts.push(Prompt {
            ticket,
            id,
            again: Some(words.clone()),
            phase: Phase::Held(words),
            answer,
            passes_over,
            seen: false,
            message: None,
            cancelled: false,
            stopping: false,
            awaited,
            events,
        });
        self.wake();
        self.send_held_prompts();
    }

    /// Whether something waits here that would begin a turn.
    pub(super) fn holds_work(&self) -> bool {
        self.prompts.iter().any(Prompt::is_held) || self.holds_goal_with_work()
    }

    pub(super) fn steer(
        &mut self,
        ticket: PromptTicket,
        blocks: Vec<Block>,
        may_start: bool,
        reply: oneshot::Sender<Result<Steered, CoreError>>,
    ) {
        let runs = !self.prompts.is_empty() || self.is_at_work();
        let begun = self.compact.as_ref().is_some_and(Compact::has_begun);
        let joins = !self.is_stopping() && !begun && !self.is_compact(&blocks);
        let to = if runs && joins {
            Steered::Injected
        } else if may_start {
            Steered::Started
        } else {
            let _ = reply.send(Ok(Steered::NoTurn));
            return;
        };
        let mut reply = Some(reply);
        let events = move |event| {
            let result = match event {
                PromptEvent::Ended {
                    end: TurnEnd::Failed {
                        message, ..
                    },
                    ..
                } => Err(CoreError::Failed(message)),
                PromptEvent::Ended {
                    end: TurnEnd::Cancelled,
                    ..
                } => Err(CoreError::Cancelled),
                _ => Ok(to),
            };
            if let Some(reply) = reply.take() {
                let _ = reply.send(result);
            }
        };
        self.prompt(ticket, blocks, Box::new(events), false);
    }

    /// The only place that sends a prompt, once for each request id.
    fn send(&mut self, id: &str, body: Value) {
        self.unused = false;
        // The client shows it already, whether or not it hears of it again.
        self.memory.stale = true;
        self.note();
        let id = id.to_owned();
        self.command(body, |result| Event::Sent {
            id,
            result,
        });
    }

    /// Sends what waits, in its order, once it arrives with everything that it may need.
    pub(super) fn send_held_prompts(&mut self) {
        if self.has_all_loans() {
            self.stop_waiting();
        }
        let held = self.prompts.iter().filter(|prompt| prompt.is_held());
        let held: Vec<_> = held.map(|prompt| prompt.ticket).collect();
        for ticket in held {
            self.send_goals();
            let Some(index) = self.index_of(ticket) else {
                continue;
            };
            if self.compacts_before(&self.prompts[index]) {
                continue;
            }
            let mut goals = self.goals.iter();
            let goal_waits = goals.any(|goal| goal.is_held() && goal.is_before(ticket));
            if goal_waits || !self.is_ready_for(ticket) {
                self.wait_for_loans();
                return;
            }
            let prompt = &mut self.prompts[index];
            match std::mem::replace(&mut prompt.phase, Phase::Sending) {
                Phase::Held(Words::Message(body)) => {
                    let id = prompt.id.clone();
                    self.send(&id, body);
                }
                Phase::Held(Words::Answer(text)) => self.send_answer(index, &text),
                phase => prompt.phase = phase,
            }
        }
        self.send_goals();
    }

    pub(super) fn wait_for_loans(&mut self) {
        if self.link == Link::Up && self.may_lack_loans() {
            self.reopen();
        }
        self.limit_wait();
    }

    /// In another mode than the chosen one it might do what the user did not want.
    pub(super) fn fail_prompts_for(&mut self, setting: u64, error: &str) {
        let waits = |prompt: &Prompt| prompt.is_held() && prompt.ticket.0 > setting;
        while let Some(index) = self.prompts.iter().position(waits) {
            let message = format!(
                "The message was not sent, because a setting that was chosen for it could not be changed: {error}"
            );
            self.end_at(index, failed("setting", message));
        }
        self.fail_goals_for(setting, error);
        self.fail_compact_for(setting, error);
    }

    fn send_answer(&mut self, index: usize, text: &str) {
        let carried = self.prompts[index].answer.as_ref().map(|answer| answer.ask);
        let Some(ask) = carried.filter(|ask| self.still_asks(*ask)) else {
            self.end_at(index, failed("not_asked", NOT_ASKED));
            return;
        };
        let view = self.chat.view();
        let turn = self
            .suspended
            .take()
            .filter(|id| is_open(view, id))
            .or_else(|| {
                let mut known = view.submissions.keys();
                known.find(|id| stands_still(view, id)).cloned()
            });
        let prompt = &mut self.prompts[index];
        prompt.id = turn.unwrap_or_default();
        prompt.message = self.chat.last_message().map(str::to_owned);
        prompt.phase = Phase::Accepted(self.epoch);
        let request = self.submit_answer(ask, |request, set| questions::reply(request, set, text));
        if let Some(answer) = &mut self.prompts[index].answer {
            answer.request = request;
        }
    }

    /// Refact did not run, so the prompt waits until it was started. It fails if that happens twice.
    fn hold_again(&mut self, index: usize) -> bool {
        let prompt = &mut self.prompts[index];
        let Some(words) = prompt.again.take().filter(|_| !prompt.cancelled) else {
            return false;
        };
        if let Some(answer) = &mut prompt.answer {
            answer.request = None;
            let turn = std::mem::take(&mut prompt.id);
            self.suspended = Some(turn).filter(|turn| !turn.is_empty());
        }
        prompt.phase = Phase::Held(words);
        self.look_for_refact();
        true
    }

    fn carrier_of(&self, ask: u64) -> Option<usize> {
        self.prompts.iter().position(|prompt| prompt.carries(ask))
    }

    /// The same for an answer to this question. False if no prompt carried it.
    pub(super) fn hold_answer_again(&mut self, ask: u64) -> bool {
        let index = self.carrier_of(ask);
        index.is_some_and(|index| self.hold_again(index))
    }

    /// The engine has the answer that a prompt carries.
    pub(super) fn on_answer_accepted(&mut self, ask: u64) {
        let Some(index) = self.carrier_of(ask) else {
            return;
        };
        self.tell_answer_accepted(index);
        if let Link::Down {
            code,
            message,
        } = &self.link
        {
            let end = self.prompts[index].disconnected(code, message);
            self.end_at(index, end);
            return;
        }
        let answer = &mut self.prompts[index].answer;
        if answer.take_if(|answer| answer.decides).is_some() {
            self.follow_turn(index);
        }
    }

    /// The engine has got to the answer, so the prompt ends with the turn that goes on.
    fn follow_turn(&mut self, index: usize) {
        let prompt = &self.prompts[index];
        if prompt.id.is_empty() {
            // A decision begins no turn, and an older Refact does not tell how that of an answer ends.
            self.end_at(index, TurnEnd::EndTurn);
        } else if !self.chat.view().submissions.contains_key(&prompt.id) {
            // Refact restarted since the answer was sent.
            let end = Self::lost(prompt.cancelled);
            self.end_at(index, end);
        } else if prompt.cancelled {
            self.stop_prompts();
        }
    }

    fn tell_answer_accepted(&mut self, index: usize) {
        let prompt = &mut self.prompts[index];
        let answer = prompt.answer.as_mut().filter(|answer| !answer.accepted);
        if let Some(answer) = answer {
            answer.accepted = true;
            (prompt.events)(PromptEvent::Accepted);
        }
    }

    /// Nobody got the answer that a prompt carries.
    pub(super) fn on_answer_lost(&mut self, ask: u64, end: TurnEnd) {
        if let Some(index) = self.carrier_of(ask) {
            self.prompts[index].answer = None;
            self.end_at(index, end);
        }
    }

    /// The question is not open any more, and nothing tells what became of the answer.
    pub(super) fn on_answer_unconfirmed(&mut self, ask: u64) {
        let Some(index) = self.carrier_of(ask) else {
            return;
        };
        let answer = self.prompts[index].answer.as_ref();
        match answer.is_some_and(|answer| answer.decides) {
            true => self.on_answer_accepted(ask),
            false => self.on_answer_lost(ask, failed("unconfirmed", UNSURE)),
        }
    }

    /// The engine refused the answer that this request brought, after somebody else had answered.
    pub(super) fn on_answer_refused(&mut self, request: &str, error: &str) {
        let refused = self.prompts.iter().find_map(|prompt| {
            let answer = prompt.answer.as_ref()?;
            (answer.request.as_deref() == Some(request)).then_some(answer.ask)
        });
        if let Some(ask) = refused {
            self.on_answer_lost(ask, failed("not_sent", not_arrived(error)));
        }
    }

    /// The question is not open any more: a prompt answered it, somebody else did, or it was taken
    /// back.
    pub(super) fn on_question_settled(&mut self, ask: u64, question: &str) {
        let Some(index) = self.carrier_of(ask) else {
            return;
        };
        let prompt = &self.prompts[index];
        let answer = prompt.answer.as_ref();
        let Some(request) = answer.and_then(|answer| answer.request.as_ref()) else {
            return;
        };
        let has_turn = self.chat.view().submissions.contains_key(request);
        match self.chat.answered_by(question) {
            _ if has_turn => {}
            Some(by) if by == request => {}
            Some(_) => return self.on_answer_lost(ask, failed("not_asked", NOT_ASKED)),
            // The engine is about to refuse the answer, unless the turn that it belongs to tells.
            None if prompt.id.is_empty() => return self.look_later(vec![ask]),
            None => {}
        }
        let own = has_turn.then(|| request.clone());
        // Otherwise it went on with the turn under way, which was perhaps not known when it was sent.
        let turn = own.or_else(|| {
            let submissions = &self.chat.view().submissions;
            let known = submissions.get(&prompt.id);
            let is_over = known.is_some_and(|row| row.outcome.is_some());
            let mut others = submissions
                .keys()
                .filter(|_| is_over || prompt.id.is_empty());
            let is_meant = |id: &&String| is_under_way(self.chat.view(), id);
            others.find(is_meant).cloned()
        });
        // Refact restarted since, and has forgotten the one that it began for the answer.
        let is_old = matches!(prompt.phase, Phase::Accepted(epoch) if epoch < self.epoch);
        let is_forgotten = is_old && prompt.id.is_empty();
        let turn = turn.or_else(|| is_forgotten.then(|| request.clone()));
        self.tell_answer_accepted(index);
        let prompt = &mut self.prompts[index];
        prompt.answer = None;
        if let Some(turn) = turn {
            prompt.id = turn;
            prompt.stopping = false;
        }
        self.follow_turn(index);
    }

    /// A turn that is being stopped takes nothing in.
    pub(super) fn is_stopping(&self) -> bool {
        self.aborts > 0 || self.prompts.iter().any(|prompt| prompt.cancelled)
    }

    fn index_of(&self, ticket: PromptTicket) -> Option<usize> {
        self.prompts
            .iter()
            .position(|prompt| prompt.ticket == ticket)
    }

    pub(super) fn end_prompt(&mut self, ticket: PromptTicket, end: TurnEnd) {
        if let Some(index) = self.index_of(ticket) {
            self.end_at(index, end);
        }
    }

    fn end_at(&mut self, index: usize, end: TurnEnd) {
        self.drain_output();
        self.tell_child_ends();
        self.outlive_prompt();
        let mut prompt = self.prompts.remove(index);
        let answers = prompt.answer.as_ref().map(|answer| answer.ask);
        if let Some(ask) = answers.or(prompt.passes_over) {
            // A later message may still be on its way, and passes the question over as well.
            let can_pass = self.can_be_passed_over(ask);
            let passes =
                |later: &&mut Prompt| can_pass && later.answer.is_none() && !later.cancelled;
            match self.prompts[index..].iter_mut().find(passes) {
                Some(later) => later.passes_over = Some(ask),
                None => self.give_back(ask),
            }
        }
        let (end, failure) = self.tell_failure(&prompt, end);
        if self.prompts.is_empty() {
            self.failing = Failing::default();
        }
        if !self.holds_work() {
            self.stop_waiting();
        }
        let files = self.changed_files(prompt.message.as_deref());
        (prompt.events)(PromptEvent::Ended {
            end,
            failure,
            files,
        });
    }

    /// Keeps back a failure that a prompt of this client is likely to end with.
    pub(super) fn hold_failure(&mut self, update: Update) -> Option<Update> {
        let waiting = self.prompts.iter().any(|prompt| !prompt.cancelled);
        match update {
            Update::Failure(failure) if failure.state == FailureState::Final && waiting => {
                let last = self.failing.failure.as_ref();
                if last.is_none_or(|last| last.id != failure.id) {
                    self.release_failure();
                }
                self.failing.failure = Some(failure);
                None
            }
            update => {
                // The conversation goes on, so that was not the end.
                if is_conversation(&update) {
                    self.release_failure();
                }
                Some(update)
            }
        }
    }

    fn release_failure(&mut self) {
        let is_held = self.failing.is_held();
        if let Some(failure) = std::mem::take(&mut self.failing)
            .failure
            .filter(|_| is_held)
        {
            self.pass_on(Update::Failure(failure));
        }
    }

    /// The end as the client learns it, with the record of the failure for clients that have some.
    fn tell_failure(&mut self, prompt: &Prompt, end: TurnEnd) -> (TurnEnd, Option<Failure>) {
        let TurnEnd::Failed {
            code,
            message,
        } = end
        else {
            self.release_failure();
            return (end, None);
        };
        // The user reads this after the question. But an answer that did not arrive can be repeated.
        let last_question = self.last_question.filter(|_| prompt.answer.is_some());
        let another = |with: &String| *with != message;
        if self.failing.told_with.as_ref().is_some_and(another) {
            self.failing = Failing::default();
        }
        // For this one clients have a dialog of their own.
        let needs_setup = code.as_deref() == Some("no_model");
        let has_records = self.client.features().failures && !needs_setup;
        if has_records && self.failing.failure.is_none() {
            let id = match prompt.id.as_str() {
                "" => request_id(),
                id => id.to_owned(),
            };
            self.failing.failure = Some(Failure {
                id: format!("{id}:error"),
                revision: 1,
                // The client offers to send it again, which is wrong for what Refact has already.
                category: match code.as_deref() {
                    Some("not_sent") => FailureCategory::Connection,
                    _ => FailureCategory::Unknown,
                },
                state: FailureState::Final,
                title: message.clone(),
                details: None,
            });
        }
        let is_held = self.failing.is_held();
        self.failing.told_with = Some(message.clone());
        self.memory.stale = true;
        let mut failure = self.failing.failure.clone();
        // Nobody hears how a message for the running turn ends. And one that is not in the chat ends
        // with an error, after which Air offers to send it again.
        if !prompt.awaited || (has_records && prompt.message.is_none()) {
            if let Some(failure) = failure.take().filter(|_| is_held) {
                self.pass_on(Update::Failure(failure));
            }
        }
        self.last_question = last_question;
        let message = match failure.take_if(|_| !has_records) {
            Some(failure) => explained(&failure, &message),
            None => message,
        };
        let end = TurnEnd::Failed {
            code,
            message,
        };
        (end, failure)
    }

    pub(super) fn on_sent(&mut self, id: &str, result: Result<EngineReply, BackendError>) {
        let Some(index) = self.prompts.iter().position(|prompt| prompt.id == id) else {
            // It ended before the answer to its request came.
            if self.forsaken.contains(id) && !matches!(result, Err(BackendError::NotSent(_))) {
                self.stop(vec![id.to_owned()]);
            }
            return;
        };
        if matches!(result, Err(BackendError::NotSent(_))) && self.hold_again(index) {
            return;
        }
        let prompt = &mut self.prompts[index];
        prompt.again = None;
        let refusal = match result {
            Ok(reply) if reply.is_success() => {
                prompt.accept(self.epoch);
                if let Link::Down {
                    code,
                    message,
                } = &self.link
                {
                    let end = prompt.disconnected(code, message);
                    self.end_at(index, end);
                } else if prompt.cancelled {
                    self.stop_prompts();
                }
                return;
            }
            Ok(reply) if self.catalog.has_usable_model() => failed("refused", reply.error_text()),
            Ok(reply) => failed("no_model", reply.error_text()),
            Err(BackendError::OutcomeUnknown(_)) => {
                if !prompt.seen {
                    prompt.phase = Phase::Unsure;
                    let ticket = prompt.ticket;
                    self.jobs
                        .push(after(SEARCH_TIMEOUT, Event::SearchDeadline(ticket)));
                }
                if self.prompts[index].cancelled {
                    self.stop_prompts();
                }
                return;
            }
            Err(error) => failed("not_sent", error.to_string()),
        };
        let end = if prompt.cancelled {
            TurnEnd::Cancelled
        } else {
            refusal
        };
        self.end_at(index, end);
    }

    pub(super) fn on_search_deadline(&mut self, ticket: PromptTicket) {
        let Some(index) = self.index_of(ticket) else {
            return;
        };
        let prompt = &self.prompts[index];
        // Without the stream nobody can tell, and the next snapshot will.
        let is_blind = matches!(prompt.phase, Phase::Accepted(_)) && !self.chat.view().current;
        if prompt.seen || (is_blind && !prompt.cancelled) {
            return;
        }
        let end = match prompt.phase {
            _ if prompt.cancelled => TurnEnd::Cancelled,
            Phase::Unsure => failed("unconfirmed", UNSURE),
            _ => failed("lost", LOST),
        };
        if prompt.cancelled {
            self.forsaken.insert(prompt.id.clone());
        }
        self.end_at(index, end);
    }

    /// After a snapshot: which prompts does the engine still know?
    pub(super) fn find_prompts(&mut self) {
        let missing = self.missing_answers();
        if !missing.is_empty() {
            self.look_later(missing);
        }
        let mut index = 0;
        while index < self.prompts.len() {
            let known = self
                .chat
                .view()
                .submissions
                .contains_key(&self.prompts[index].id);
            let prompt = &mut self.prompts[index];
            match prompt.phase {
                _ if known || prompt.id.is_empty() || prompt.answer.is_some() => {}
                // The engine restarted since. It has the message, but not what became of it.
                Phase::Accepted(epoch) if prompt.seen || epoch < self.epoch => {
                    let end = Self::lost(prompt.cancelled);
                    self.end_at(index, end);
                    continue;
                }
                // The snapshot may be older than the message.
                Phase::Accepted(_) => {
                    let ticket = prompt.ticket;
                    self.jobs
                        .push(after(SEARCH_TIMEOUT, Event::SearchDeadline(ticket)));
                }
                Phase::Held(_) | Phase::Sending | Phase::Unsure => {}
            }
            index += 1;
        }
    }

    pub(super) fn settle_prompts(&mut self) {
        let view = self.chat.view();
        let found: Vec<_> = self
            .forsaken
            .iter()
            .filter(|id| is_open(view, id))
            .cloned()
            .collect();
        if !found.is_empty() {
            self.forsaken.retain(|id| !found.contains(id));
            self.stop(found);
        }
        let mut index = 0;
        let mut found_late = false;
        while index < self.prompts.len() {
            let view = self.chat.view();
            let prompt = &mut self.prompts[index];
            if let Some(row) = view.submissions.get(&prompt.id) {
                prompt.seen = true;
                if matches!(prompt.phase, Phase::Unsure | Phase::Sending) {
                    prompt.accept(self.epoch);
                    found_late |= prompt.cancelled;
                }
                let inserted = row.message_id.clone().filter(|_| prompt.message.is_none());
                if let Some(message_id) = inserted {
                    prompt.message = Some(message_id.clone());
                    (prompt.events)(PromptEvent::Inserted {
                        message_id,
                    });
                }
            }
            let mut end = end_of(view, &prompt.id, prompt.cancelled);
            if prompt.answer.is_some() {
                // This turn may be over before the engine gets to the answer.
                end = end.filter(|_| prompt.cancelled).map(|_| TurnEnd::Cancelled);
            }
            let waits = || {
                stands_still(view, &prompt.id)
                    || (is_under_way(view, &prompt.id) && self.chat.waits())
            };
            if end.is_none()
                && !prompt.cancelled
                && prompt.answer.is_none()
                && self.asks.iter().any(Ask::is_printed)
                && waits()
            {
                self.suspended = Some(prompt.id.clone());
                end = Some(TurnEnd::EndTurn);
                self.repeat_questions();
            }
            match end {
                Some(end) => self.end_at(index, end),
                None => index += 1,
            }
        }
        if found_late {
            self.stop_prompts();
        }
        // The last that was heard of the chat can be that it has the message.
        self.fail_prompts();
    }

    /// The chat cannot be followed any more.
    pub(super) fn fail_prompts(&mut self) {
        let Link::Down {
            code,
            message,
        } = self.link.clone()
        else {
            return;
        };
        let mut index = 0;
        while index < self.prompts.len() {
            let prompt = &self.prompts[index];
            let answer = prompt.answer.as_ref();
            let end = match &prompt.phase {
                Phase::Held(_) if code == "chat_not_found" => failed(code, message.clone()),
                Phase::Held(_) => failed("not_sent", message.clone()),
                Phase::Accepted(_) if answer.is_none_or(|answer| answer.accepted) => {
                    prompt.disconnected(code, &message)
                }
                Phase::Accepted(_) if answer.is_some_and(|answer| self.is_unsure(answer.ask)) => {
                    failed("unconfirmed", UNSURE)
                }
                // Their own requests tell.
                Phase::Accepted(_) | Phase::Sending | Phase::Unsure => {
                    index += 1;
                    continue;
                }
            };
            self.end_at(index, end);
        }
    }

    // Stopping.

    pub(super) fn cancel_prompt(&mut self, ticket: PromptTicket) {
        if self.cancel_deferred(Some(ticket)) {
            return;
        }
        if let Some(index) = self.index_of(ticket) {
            self.mark_cancelled(index);
            self.stop_prompts();
        } else if self.cancel_compact(Some(ticket)) {
            self.abort(Vec::new());
        } else {
            self.send_held_prompts();
        }
    }

    pub(super) fn cancel(&mut self) {
        let is_own =
            self.cancel_deferred(None) || !self.prompts.is_empty() || self.compact.is_some();
        self.take_back_goals();
        self.withdraw_asks();
        if !is_own && self.may_work() {
            self.suspended = None;
            self.abort(Vec::new());
            return;
        }
        // Like Stop in Refact, also goal pursuit until the next message.
        let ids = self.cancel_own_prompts();
        let compacts = self.cancel_compact(None);
        let unnamed = self.prompts.iter().any(|prompt| prompt.id.is_empty());
        if compacts || unnamed || self.is_only_goal() || self.is_turn_of_goal() {
            self.abort(ids);
        } else {
            self.stop(ids);
        }
        self.end_unsent();
    }

    /// Ends this client's prompts, and a goal only when one of them is its turn.
    pub(super) fn stop_own_prompts(&mut self) {
        if self.pursues_goal() {
            self.drop_compact();
        }
        let ids = self.cancel_own_prompts();
        let compacts = self.cancel_compact(None);
        let is_its_turn = !ids.is_empty() && self.is_only_goal() && !self.is_turn_of_goal();
        if compacts || is_its_turn {
            self.abort(ids);
        } else {
            self.stop(ids);
        }
        self.end_unsent();
    }

    /// Returns those that the engine has to stop.
    fn cancel_own_prompts(&mut self) -> Vec<String> {
        self.suspended = None;
        for index in 0..self.prompts.len() {
            self.mark_cancelled(index);
        }
        self.prompts_to_stop()
    }

    /// Whether nothing is lost for others when everything stops.
    fn is_only_goal(&self) -> bool {
        self.pursues_goal() && !self.others_work()
    }

    fn mark_cancelled(&mut self, index: usize) {
        let prompt = &mut self.prompts[index];
        if !prompt.cancelled {
            prompt.cancelled = true;
            let event = Event::EndDeadline {
                ticket: prompt.ticket,
                end: failed("not_stopped", NOT_STOPPED),
            };
            self.jobs.push(after(STOP_TIMEOUT, event));
        }
    }

    /// Ends cancelled prompts without a turn that would have to stop first.
    fn end_unsent(&mut self) {
        let is_over = |prompt: &Prompt| {
            prompt.cancelled && (matches!(prompt.phase, Phase::Held(_)) || prompt.id.is_empty())
        };
        while let Some(index) = self.prompts.iter().position(is_over) {
            self.end_at(index, TurnEnd::Cancelled);
        }
    }

    /// Cancelled prompts that the engine may work on, the last one first, so that stopping one does
    /// not start the next.
    fn prompts_to_stop(&mut self) -> Vec<String> {
        let mut ids = Vec::new();
        for prompt in self.prompts.iter_mut().rev() {
            let sent = matches!(prompt.phase, Phase::Accepted(_) | Phase::Unsure);
            if prompt.cancelled && sent && !prompt.stopping && !prompt.id.is_empty() {
                prompt.stopping = true;
                ids.push(prompt.id.clone());
            }
        }
        ids
    }

    fn stop_prompts(&mut self) {
        let ids = self.prompts_to_stop();
        self.stop(ids);
        self.end_unsent();
    }

    fn stop(&mut self, ids: Vec<String>) {
        if !ids.is_empty() {
            self.stop_and(ids, None);
        }
    }

    /// What Stop does in Refact, after stopping `first`.
    fn abort(&mut self, first: Vec<String>) {
        self.lone_turn.set_stopped(true);
        let abort = json!({"type": "abort", "client_request_id": request_id()});
        self.stop_and(
            first,
            Some(EngineCall::post(self.chat_path("/commands"), abort)),
        );
    }

    fn stop_and(&mut self, ids: Vec<String>, abort: Option<EngineCall>) {
        self.stops += 1;
        self.aborts += usize::from(abort.is_some());
        let engine = self.engine.clone();
        let calls: Vec<_> = ids
            .into_iter()
            .map(|id| {
                let path = self.chat_path(&format!("/queue/{id}"));
                (id, EngineCall::delete(path).query("scope", "prompt"))
            })
            .collect();
        self.jobs.push(
            async move {
                // One after the other, or the engine starts the prompt that waits when the running
                // one stops. An engine that does not answer keeps nobody waiting for long.
                let (mut prompts, mut late) = (Vec::new(), Vec::new());
                for (id, call) in calls {
                    let mut stop = Box::pin(async { (id, engine.call(call).await) });
                    match tokio::time::timeout(STOP_PATIENCE, &mut stop).await {
                        Ok(stopped) => prompts.push(stopped),
                        Err(_) => late.push(stop),
                    }
                }
                let aborted = match abort {
                    Some(call) => Some(engine.call(call).await),
                    None => None,
                };
                prompts.extend(futures::future::join_all(late).await);
                Event::Stopped {
                    prompts,
                    aborted,
                }
            }
            .boxed(),
        );
    }

    pub(super) fn on_stopped(
        &mut self,
        prompts: Vec<(String, Result<EngineReply, BackendError>)>,
        aborted: Option<Result<EngineReply, BackendError>>,
    ) {
        self.stops -= 1;
        self.aborts -= usize::from(aborted.is_some());
        if let Some(aborted) = &aborted {
            let stopped = aborted.as_ref().is_ok_and(EngineReply::is_success);
            self.on_compact_stopped(stopped);
        }
        match aborted {
            Some(Ok(reply)) if !reply.is_success() => self.not_stopped(&reply.error_text()),
            Some(Err(error)) => self.not_stopped(&error.to_string()),
            _ => {}
        }
        for (id, result) in prompts {
            let Some(index) = self.prompts.iter().position(|prompt| prompt.id == id) else {
                continue;
            };
            let prompt = &mut self.prompts[index];
            let ticket = prompt.ticket;
            let error = match result {
                Ok(reply) if reply.is_success() => match reply.body["status"].as_str() {
                    Some("dequeued") => {
                        self.end_at(index, TurnEnd::Cancelled);
                        continue;
                    }
                    Some("finished") => {
                        // Its last updates may still be on their way.
                        let end = end(&outcome(&reply.body["outcome"]), true);
                        self.jobs.push(after(
                            STREAM_TIMEOUT,
                            Event::EndDeadline {
                                ticket,
                                end,
                            },
                        ));
                        continue;
                    }
                    _ => continue,
                },
                Ok(reply) if reply.status == 404 => {
                    if prompt.seen {
                        self.jobs.push(after(
                            STREAM_TIMEOUT,
                            Event::EndDeadline {
                                ticket,
                                end: TurnEnd::Cancelled,
                            },
                        ));
                    } else {
                        // Should the message turn up later after all, it is stopped then.
                        self.forsaken.insert(id);
                        self.end_at(index, TurnEnd::Cancelled);
                    }
                    continue;
                }
                Ok(reply) => reply.error_text(),
                // It may have worked: the stream will tell.
                Err(BackendError::OutcomeUnknown(_)) => continue,
                Err(error) => error.to_string(),
            };
            prompt.stopping = false;
            self.not_stopped(&error);
        }
        self.send_held_prompts();
    }

    fn not_stopped(&mut self, error: &str) {
        self.lone_turn.set_stopped(false);
        self.notice(Severity::Error, format!("Refact could not stop: {error}"));
    }

    pub(super) fn fail_unstopped_prompts(&mut self) {
        while !self.prompts.is_empty() {
            self.end_at(0, failed("not_stopped", NOT_STOPPED));
        }
        self.fail_unstopped_compact();
    }

    pub(super) fn pursues_goal(&self) -> bool {
        self.chat
            .view()
            .goal
            .as_ref()
            .is_some_and(|goal| goal.status == GoalStatus::Active)
    }

    /// Whether the chat works, or may for all that is known.
    fn may_work(&self) -> bool {
        let view = self.chat.view();
        let rests = matches!(
            view.run,
            RunState::Idle | RunState::Completed | RunState::Error | RunState::Interrupted
        );
        !rests || !view.current || self.chat.runs()
    }

    /// The messages that the chat works on, or will.
    fn open_messages(&self) -> impl Iterator<Item = &String> {
        let rows = self.chat.view().submissions.iter();
        rows.filter(|(id, row)| row.is_open() && !self.form_answers.contains(*id))
            .map(|(id, _)| id)
    }

    /// Whether the goal goes on by itself, in a turn that ends with none of the messages.
    fn is_turn_of_goal(&self) -> bool {
        // A row still says that its message is queued while hooks look at it.
        let queue = &self.chat.view().queue;
        let only_wait = self.open_messages().all(|id| queue.contains(id));
        self.pursues_goal() && self.may_work() && only_wait
    }

    /// Whether the chat works on a message of another client, or will.
    fn others_work(&self) -> bool {
        let is_own = |id: &String| self.prompts.iter().any(|prompt| prompt.id == *id);
        self.open_messages().any(|id| !is_own(id))
    }
}

fn is_conversation(update: &Update) -> bool {
    match update {
        Update::Tool(tool) => tool.first,
        Update::UserMessage(_)
        | Update::Text(_)
        | Update::Thought(_)
        | Update::Media {
            ..
        }
        | Update::Compaction(_) => true,
        _ => false,
    }
}

/// Everything that is known about the failure, for clients that hear of it only here.
fn explained(failure: &Failure, message: &str) -> String {
    let mut text = failure.title.clone();
    for more in [failure.details.as_deref(), Some(message)]
        .into_iter()
        .flatten()
    {
        if !text.contains(more.trim()) {
            text.push_str("\n\n");
            text.push_str(more.trim());
        }
    }
    text
}

pub(super) fn not_arrived(why: &str) -> String {
    format!("Your answer did not arrive: {why}")
}

/// The outcome in the answer to a cancel, for when the stream does not deliver it.
fn outcome(value: &Value) -> Outcome {
    let text = |key: &str| value[key].as_str().map(str::to_owned);
    Outcome {
        kind: match value["kind"].as_str() {
            Some("completed") => OutcomeKind::Completed,
            Some("max_tokens") => OutcomeKind::MaxTokens,
            Some("refused") => OutcomeKind::Refused,
            Some("declined") => OutcomeKind::Declined,
            Some("cancelled") => OutcomeKind::Cancelled,
            Some("failed") => OutcomeKind::Failed,
            Some("not_started") => OutcomeKind::NotStarted,
            _ => OutcomeKind::Unknown,
        },
        code: text("code"),
        message: text("message"),
        last_message_id: text("last_message_id"),
        continuation: text("continuation"),
    }
}
