//! `/compact`: shortening the conversation. Refact does it itself, so the command never becomes a
//! message of the chat.

use std::time::Duration;

use futures::FutureExt;
use serde_json::{json, Value};
use tokio::time::Instant;
use tokio_util::sync::{CancellationToken, DropGuard};

use super::content::plain_text;
use super::outcome::{failed, NOT_STOPPED};
use super::session::{after, request_id, Event, Link, Session};
use super::turns::{Prompt, STOP_TIMEOUT, STREAM_TIMEOUT};
use super::{PromptEvent, PromptEvents, PromptTicket};
use crate::backend::{BackendError, EngineCall, EngineReply};
use crate::chat::Compactions;
use crate::components::catalog::COMPACT;
use crate::update::{
    Block, ChangedFiles, Failure, FailureCategory, FailureState, TextDelta, TurnEnd, Update,
};

/// A model writes the summary, which can take minutes. The daemon ends the request after 300 s, and
/// giving up before that would throw the work away.
const TIMEOUT: Duration = Duration::from_secs(310);
/// How far the chat's stream can be behind an answer of the engine.
const LAG: Duration = Duration::from_secs(1);
/// The chat can go on between the look at it and the start, and Refact can stop.
const MAX_LOOKS: u32 = 3;

const NOT_DONE: &str = "The conversation was not compacted";
const NOTHING: &str = "There is nothing to compact yet.";
const ALREADY: &str = "Refact is already compacting this conversation.";
const INSTRUCTIONS: &str =
    "Refact cannot take instructions or files for compacting, so nothing was done. Send /compact alone.";
const QUESTION: &str = "Answer the open question first, then send /compact again.";
const GOAL: &str =
    "Refact is working on the goal. Pause or stop it first, then send /compact again.";
const NEW_GOAL: &str =
    "Refact has not begun with the new goal or plan. Send /compact again after the next answer.";
const NO_RESULT: &str =
    "The last tool call has no result yet. Send /compact again after the next answer.";
const NO_SUMMARY: &str = ": the model wrote no useful summary.";
const GAVE_UP: &str = "The conversation was not compacted: the summary took too long, or Refact's engine stopped. Nothing was changed, so you can try again";
const UNSURE: &str = "Refact did not confirm whether it compacted the conversation. Look at the chat before you try again";

enum Stage {
    /// For its turn, the link and the settings before it, and at least until then.
    Waiting(Instant),
    Looking,
    /// Without the request the engine stops.
    Applying {
        _request: DropGuard,
    },
    /// The chat is about to show the same.
    Answered {
        /// Since when it can. If nothing else can tell, not before its stream is back.
        since: Option<Instant>,
        answer: Answer,
    },
}

enum Answer {
    Compacted,
    /// The chat shows an attempt that was `begun`.
    Refused {
        words: String,
        begun: bool,
    },
    Stopped,
    /// Nothing was begun.
    Failed {
        code: &'static str,
        error: String,
    },
    /// Only the chat can tell.
    Lost,
}

impl Answer {
    fn is_shown(&self, before: usize, chat: Compactions) -> bool {
        match self {
            Self::Refused {
                begun: false, ..
            }
            | Self::Failed {
                ..
            } => true,
            Self::Stopped => !chat.running,
            Self::Compacted
            | Self::Refused {
                ..
            }
            | Self::Lost => chat.ended != before,
        }
    }
}

pub(super) struct Compact {
    ticket: PromptTicket,
    /// Nothing but the command was sent.
    bare: bool,
    stage: Stage,
    looks: u32,
    /// The compactions that had ended before this one.
    before: usize,
    /// When the user stopped it.
    cancelled: Option<Instant>,
    /// Refact was asked to stop and has not answered.
    stopping: bool,
    awaited: bool,
    events: PromptEvents,
}

impl Compact {
    pub(super) fn has_begun(&self) -> bool {
        !matches!(self.stage, Stage::Waiting(_))
    }

    pub(super) fn is_awaited(&self) -> bool {
        self.awaited && self.has_begun()
    }

    fn answer(&mut self, answer: Answer) {
        self.stage = Stage::Answered {
            since: None,
            answer,
        };
    }

    fn may_be_at_work(&self) -> bool {
        matches!(
            self.stage,
            Stage::Applying { .. }
                | Stage::Answered {
                    answer: Answer::Lost,
                    ..
                }
        )
    }
}

enum Refusal {
    /// Nothing was begun, because the chat went on after the look at it.
    WentOn,
    /// Nothing was begun, and another look would find the same.
    NotNow(&'static str),
    Stopped,
    Failed(String),
}

/// The engine's reasons are written for its own UI.
fn refusal(reason: &str) -> Refusal {
    let why = match reason {
        "Chat changed since preview; preview again"
        | "Rebuild requires an idle session with no active stream"
        | "The chat must be open with no active assistant response to rebuild context." => {
            return Refusal::WentOn;
        }
        "There is no completed context to rebuild before the pending turn." => {
            return Refusal::NotNow(NOTHING);
        }
        "Another context operation is pending"
        | "Another context operation is pending. Try again after it finishes." => {
            return Refusal::NotNow(ALREADY);
        }
        "Rebuild requires nonempty context and completed tool results"
        | "A tool call in the current context has no result yet. Resolve the pending tool call before rebuilding." => {
            return Refusal::NotNow(NO_RESULT);
        }
        "Rebuild must wait for the pending turn that contains an accepted goal or plan" => {
            return Refusal::NotNow(NEW_GOAL);
        }
        "Context reconstruction cancelled" => return Refusal::Stopped,
        "Context rebuild canceled: session changed"
        | "Chat changed while PreCompact hook was running" => {
            ", because its messages or settings changed meanwhile.".to_owned()
        }
        "Reconstruction produced no useful completed context"
        | "Reconstruction requires a nonempty summary and next-action handoff"
        | "No reconstruction analysis answer generated" => NO_SUMMARY.to_owned(),
        other if other.starts_with("Invalid reconstruction reference") => NO_SUMMARY.to_owned(),
        "" => ".".to_owned(),
        other => match other.strip_prefix("blocked by PreCompact hook: ") {
            Some(why) => format!(": a hook refused it: {why}"),
            None => format!(": {other}"),
        },
    };
    Refusal::Failed(format!("{NOT_DONE}{why}"))
}

impl Session {
    /// Whether the message is `/compact`, alone or with more, and not a command of the user's own.
    pub(super) fn is_compact(&self, blocks: &[Block]) -> bool {
        let mut words = blocks.iter().filter_map(|block| match block {
            Block::Text(text) => text.split_whitespace().next(),
            _ => None,
        });
        let first = words.next().and_then(|word| word.strip_prefix('/'));
        first == Some(COMPACT) && self.catalog.offers_compact()
    }

    pub(super) fn compact(
        &mut self,
        ticket: PromptTicket,
        blocks: &[Block],
        mut events: PromptEvents,
        awaited: bool,
    ) {
        events(PromptEvent::Accepted);
        if self.compact.is_some() {
            self.say(ALREADY);
            self.outlive_prompt();
            events(ended(TurnEnd::EndTurn, None));
            return;
        }
        let text = plain_text(blocks);
        self.compact = Some(Compact {
            ticket,
            bare: text.is_some_and(|text| text.trim().strip_prefix('/') == Some(COMPACT)),
            stage: Stage::Waiting(Instant::now()),
            looks: 0,
            before: 0,
            cancelled: None,
            stopping: false,
            awaited,
            events,
        });
        let is_down = matches!(self.link, Link::Down { .. });
        if is_down || (self.link == Link::Up && self.is_interrupted()) {
            self.reopen();
        }
    }

    /// Whether `/compact` waits, like a prompt that is not sent yet.
    pub(super) fn holds_compact(&self) -> bool {
        let compact = self.compact.as_ref();
        compact.is_some_and(|compact| !compact.has_begun())
    }

    /// Whether something waits that was written before this setting was chosen. What waits for the
    /// end of a turn does not count, because that turn gets the setting at once.
    pub(super) fn waits_before(&self, setting: u64) -> bool {
        let in_turn = self.holds_compact() && self.link == Link::Up && self.chat.is_busy();
        let setting = PromptTicket(setting);
        let is_held = |prompt: &&Prompt| prompt.is_held() && prompt.is_before(setting);
        let mut held = self.prompts.iter().filter(is_held);
        let mut goals = self.goals.iter();
        (self.compacts_first(setting) && !in_turn)
            || held.any(|prompt| !(in_turn && self.compacts_before(prompt)))
            || goals.any(|goal| {
                let is_first = goal.is_held() && goal.is_before(setting);
                is_first && !(in_turn && self.compacts_first(goal.ticket))
            })
    }

    fn compacts_first(&self, ticket: PromptTicket) -> bool {
        let compact = self.compact.as_ref();
        compact.is_some_and(|compact| compact.ticket.0 < ticket.0)
    }

    /// Whether a prompt or a compaction that was written before this has not begun or not ended.
    pub(super) fn has_words_before(&self, ticket: PromptTicket) -> bool {
        let mut prompts = self.prompts.iter();
        prompts.any(|prompt| prompt.is_held() && prompt.is_before(ticket))
            || self.compacts_first(ticket)
    }

    /// Whether this prompt has to wait for a compaction that came before it. A message for the
    /// running turn does not, as long as that turn goes on.
    pub(super) fn compacts_before(&self, prompt: &Prompt) -> bool {
        self.compact.as_ref().is_some_and(|compact| {
            !prompt.is_before(compact.ticket) && (prompt.is_awaited() || compact.has_begun())
        })
    }

    /// The next step, when its time has come.
    pub(super) fn settle_compact(&mut self) {
        let Some(mut compact) = self.compact.take() else {
            return;
        };
        match self.advance_compact(&mut compact) {
            Some(end) => {
                self.end_compact(compact, end);
                self.send_held_prompts();
            }
            None => self.compact = Some(compact),
        }
    }

    /// How it ended, once it has.
    fn advance_compact(&mut self, compact: &mut Compact) -> Option<TurnEnd> {
        match &mut compact.stage {
            Stage::Waiting(until) => {
                if let Link::Down {
                    code,
                    message,
                } = &self.link
                {
                    let code = match *code {
                        "chat_not_found" => code,
                        _ => "not_sent",
                    };
                    return Some(failed(code, format!("{NOT_DONE}: {message}")));
                }
                if Instant::now() < *until || !self.comes_next(compact.ticket) {
                    return None;
                }
                if let Some(words) = self.obstacle(compact.bare) {
                    self.say(words);
                    return Some(TurnEnd::EndTurn);
                }
                if !self.chat.is_busy() {
                    self.preview_compact(compact);
                }
                None
            }
            Stage::Looking
            | Stage::Applying {
                ..
            } => {
                let overdue = |at: Instant| at.elapsed() >= STOP_TIMEOUT;
                let not_stopped = compact.cancelled.is_some_and(overdue);
                not_stopped.then(|| failed("not_stopped", NOT_STOPPED))
            }
            Stage::Answered {
                since,
                answer,
            } => {
                let compactions = self.chat.view().compactions;
                let shown = answer.is_shown(compact.before, compactions);
                if !shown && !matches!(self.link, Link::Down { .. }) {
                    // An engine that died takes a while to come back. Stop does not wait for that.
                    let is_lost = matches!(answer, Answer::Lost) && compact.cancelled.is_none();
                    if is_lost && self.is_interrupted() {
                        *since = None;
                        return None;
                    }
                    let since = since.get_or_insert_with(|| {
                        self.jobs.push(after(STREAM_TIMEOUT, Event::Done));
                        Instant::now()
                    });
                    if since.elapsed() < STREAM_TIMEOUT {
                        return None;
                    }
                }
                Some(match answer {
                    Answer::Compacted => TurnEnd::EndTurn,
                    Answer::Stopped => TurnEnd::Cancelled,
                    Answer::Refused {
                        words, ..
                    } => {
                        self.say(words);
                        TurnEnd::EndTurn
                    }
                    Answer::Failed {
                        code,
                        error,
                    } => failed(code, format!("{NOT_DONE}: {error}")),
                    Answer::Lost if shown && compactions.worked => TurnEnd::EndTurn,
                    Answer::Lost if compact.cancelled.is_some() => TurnEnd::Cancelled,
                    Answer::Lost if shown => failed("disconnected", GAVE_UP),
                    Answer::Lost => failed("unconfirmed", UNSURE),
                })
            }
        }
    }

    fn comes_next(&self, ticket: PromptTicket) -> bool {
        let mut prompts = self.prompts.iter();
        let is_first = prompts.all(|prompt| prompt.is_held() && !prompt.is_before(ticket))
            && !self.goals.iter().any(|goal| goal.is_before(ticket));
        let is_set = self.is_set_for(ticket) && !self.changes_setting();
        is_first && is_set && self.chat.view().current
    }

    /// Why waiting would not help.
    fn obstacle(&self, bare: bool) -> Option<&'static str> {
        let view = self.chat.view();
        if !bare {
            Some(INSTRUCTIONS)
        } else if view.compactions.running {
            Some(ALREADY)
        } else if self.waits_for_answer() {
            Some(QUESTION)
        } else if self.chat.is_busy() && self.pursues_goal() {
            Some(GOAL)
        } else if !self.chat.is_used() {
            Some(NOTHING)
        } else {
            None
        }
    }

    fn preview_compact(&mut self, compact: &mut Compact) {
        compact.stage = Stage::Looking;
        compact.looks += 1;
        let ticket = compact.ticket;
        let path = self.chat_path("/trajectory/llm-compress/preview");
        self.call(EngineCall::post(path, json!({})), move |result| {
            Event::Compact {
                ticket,
                result,
            }
        });
    }

    fn apply_compact(&mut self, compact: &mut Compact, version: u64) {
        let view = self.chat.view();
        // The engine would begin while the tools of a turn run, and the next step of that turn would
        // cancel it.
        if self.link != Link::Up || !view.current || self.chat.is_busy() {
            compact.stage = Stage::Waiting(Instant::now());
            return;
        }
        compact.before = view.compactions.ended;
        let request = CancellationToken::new();
        let dropped = request.clone();
        compact.stage = Stage::Applying {
            _request: request.drop_guard(),
        };
        let ticket = compact.ticket;
        let body = json!({"options": {"expected_trajectory_version": version}});
        let path = self.chat_path("/trajectory/llm-compress/apply");
        let call = EngineCall::post(path, body).timeout(TIMEOUT);
        let engine = self.engine.clone();
        let applying = async move {
            tokio::select! {
                result = engine.call(call) => Event::Compact {
                    ticket,
                    result,
                },
                () = dropped.cancelled() => Event::Done,
            }
        };
        self.jobs.push(applying.boxed());
    }

    pub(super) fn on_compact(
        &mut self,
        ticket: PromptTicket,
        result: Result<EngineReply, BackendError>,
    ) {
        let Some(mut compact) = self.compact.take_if(|compact| compact.ticket == ticket) else {
            return;
        };
        let is_unsent = matches!(result, Err(BackendError::NotSent(_)));
        if is_unsent && compact.looks < MAX_LOOKS && compact.cancelled.is_none() {
            compact.stage = Stage::Waiting(Instant::now());
            self.compact = Some(compact);
            self.look_for_refact();
            return;
        }
        let answer = match compact.stage {
            Stage::Looking => self.on_compact_looked(&mut compact, result),
            Stage::Applying {
                ..
            } => self.on_compact_applied(&mut compact, result),
            Stage::Waiting(_)
            | Stage::Answered {
                ..
            } => None,
        };
        if let Some(answer) = answer {
            compact.answer(answer);
        }
        self.compact = Some(compact);
    }

    fn on_compact_looked(
        &mut self,
        compact: &mut Compact,
        result: Result<EngineReply, BackendError>,
    ) -> Option<Answer> {
        let body = match result {
            Ok(reply) if reply.is_success() => reply.body,
            // Looking changes nothing, so a lost answer is no worse than a request that was not sent.
            result => return Some(not_begun(result)),
        };
        match body["trajectory_version"].as_u64() {
            Some(version) if body["eligible"] == true => {
                self.apply_compact(compact, version);
                None
            }
            _ => self.on_compact_refused(compact, &body, false),
        }
    }

    fn on_compact_applied(
        &mut self,
        compact: &mut Compact,
        result: Result<EngineReply, BackendError>,
    ) -> Option<Answer> {
        match result {
            Ok(reply) if reply.is_success() && reply.body["applied"] == true => {
                Some(Answer::Compacted)
            }
            Err(BackendError::OutcomeUnknown(_)) => Some(Answer::Lost),
            _ if compact.cancelled.is_some() => Some(Answer::Stopped),
            Ok(reply) if reply.is_success() => self.on_compact_refused(compact, &reply.body, true),
            result => Some(not_begun(result)),
        }
    }

    fn on_compact_refused(
        &mut self,
        compact: &mut Compact,
        body: &Value,
        begun: bool,
    ) -> Option<Answer> {
        let (words, begun) = match refusal(body["reason"].as_str().unwrap_or_default()) {
            Refusal::WentOn if compact.looks < MAX_LOOKS => {
                compact.stage = Stage::Waiting(Instant::now() + LAG);
                self.jobs.push(after(LAG, Event::Done));
                return None;
            }
            Refusal::WentOn => (format!("{NOT_DONE}, because it kept changing."), false),
            Refusal::NotNow(words) => (words.to_owned(), false),
            Refusal::Stopped => return Some(Answer::Stopped),
            Refusal::Failed(words) => (words, begun),
        };
        Some(Answer::Refused {
            words,
            begun,
        })
    }

    pub(super) fn fail_compact_for(&mut self, setting: u64, error: &str) {
        let is_for = |compact: &&mut Compact| compact.ticket.0 > setting && !compact.has_begun();
        if let Some(compact) = self.compact.as_mut().filter(is_for) {
            compact.answer(Answer::Failed {
                code: "setting",
                error: format!("a setting that was chosen for it could not be changed: {error}"),
            });
        }
    }

    /// Not part of the chat, which knows nothing of the command.
    fn say(&mut self, words: &str) {
        // Clients without message ids append it to the text before it.
        let gap = if self.chat.is_busy() { "\n\n" } else { "" };
        self.pass_on(Update::Text(TextDelta {
            message_id: request_id(),
            text: format!("{gap}{words}{gap}"),
        }));
    }

    fn end_compact(&mut self, mut compact: Compact, end: TurnEnd) {
        if matches!(end, TurnEnd::Failed { .. }) {
            // The user reads this after the question.
            self.last_question = None;
        }
        let mut failure = record(&end).filter(|_| self.client.features().failures);
        if !compact.awaited {
            // The client only learns how it began.
            if let Some(failure) = failure.take() {
                self.pass_on(Update::Failure(failure));
            }
        }
        self.outlive_prompt();
        (compact.events)(ended(end, failure));
    }

    // Stopping.

    /// Ends it if the engine has not begun. Otherwise the chat has to be stopped, which the caller
    /// does when this returns true.
    pub(super) fn cancel_compact(&mut self, only: Option<PromptTicket>) -> bool {
        let is_meant = |compact: &mut Compact| only.is_none_or(|only| compact.ticket == only);
        let Some(mut compact) = self.compact.take_if(is_meant) else {
            return false;
        };
        if matches!(compact.stage, Stage::Waiting(_) | Stage::Looking) {
            self.end_compact(compact, TurnEnd::Cancelled);
            return false;
        }
        let stops = compact.may_be_at_work() && !std::mem::replace(&mut compact.stopping, true);
        if stops && compact.cancelled.is_none() {
            compact.cancelled = Some(Instant::now());
            self.jobs.push(after(STOP_TIMEOUT, Event::Done));
        }
        self.compact = Some(compact);
        stops
    }

    /// Without its request the engine stops as well. Stopping the chat would also pause its goal.
    pub(super) fn drop_compact(&mut self) {
        if let Some(compact) = self.compact.take() {
            self.end_compact(compact, TurnEnd::Cancelled);
        }
    }

    /// The engine's answer to a stop of the chat.
    pub(super) fn on_compact_stopped(&mut self, stopped: bool) {
        let Some(compact) = &mut self.compact else {
            return;
        };
        if std::mem::take(&mut compact.stopping) && stopped && compact.may_be_at_work() {
            compact.answer(Answer::Stopped);
        }
    }

    pub(super) fn fail_unstopped_compact(&mut self) {
        if let Some(compact) = self.compact.take() {
            self.end_compact(compact, failed("not_stopped", NOT_STOPPED));
        }
    }
}

fn ended(end: TurnEnd, failure: Option<Failure>) -> PromptEvent {
    PromptEvent::Ended {
        end,
        failure,
        files: ChangedFiles::default(),
    }
}

/// For clients that show records. For a service or a connection they offer to try it again.
fn record(end: &TurnEnd) -> Option<Failure> {
    let TurnEnd::Failed {
        code,
        message,
    } = end
    else {
        return None;
    };
    Some(Failure {
        id: format!("{}:error", request_id()),
        revision: 1,
        category: match code.as_deref() {
            Some("not_sent") => FailureCategory::Connection,
            Some("refused" | "disconnected") => FailureCategory::Service,
            _ => FailureCategory::Unknown,
        },
        state: FailureState::Final,
        title: message.clone(),
        details: None,
    })
}

fn not_begun(result: Result<EngineReply, BackendError>) -> Answer {
    let (code, error) = match result {
        Ok(reply) => ("refused", reply.error_text()),
        Err(error) => ("not_sent", error.to_string()),
    };
    Answer::Failed {
        code,
        error,
    }
}
