//! Open approvals and questions of a session.

use std::time::Duration;

use futures::FutureExt;
use serde_json::Value;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::approvals::{self, ALLOW, ALLOW_EDITS};
use super::outcome::failed;
use super::questions;
use super::replaced;
use super::session::{after, request_id, Event, Link, Session};
use super::turns::not_arrived;
use crate::backend::{BackendError, EngineReply};
use crate::chat::{ChatView, Pause, PauseReason, QuestionSet, ScriptApproval};
use crate::client::{FormReply, PermissionReply, PermissionRequest};
use crate::update::{Severity, TextDelta, ToolContent, ToolStatus, ToolUpdate, Update};

/// How often the same question is asked when answers to it did not get through.
const MAX_ROUNDS: u8 = 3;
/// How long an answer that may have been lost gets to show up in the chat.
const DECISION_TIMEOUT: Duration = Duration::from_secs(10);
/// A client that cancels its prompt closes the form first, and the cancel follows right after.
const DISMISS_GRACE: Duration = Duration::from_millis(500);
/// For about 100 ms after the end of a prompt Air closes every new dialog, too.
const REOPEN_DELAY: Duration = Duration::from_secs(1);

/// What exactly the user is asked. When the engine asks something else, it is another question.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum About {
    Call {
        pause: Option<String>,
        reason: PauseReason,
    },
    Script(ScriptApproval),
    Questions(QuestionSet),
}

impl About {
    /// Whether a child agent needs permission for a command.
    fn is_approval(&self) -> bool {
        matches!(self, Self::Questions(set) if set.is_approval())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum AskState {
    /// The client shows it.
    Asking,
    /// To be written into the conversation, after another one was answered.
    Queued,
    /// The next prompt can answer it. It is written into the conversation unless the client has it.
    Printed,
    /// By a prompt: its answer waits until it can be sent, or it is a message that passes the question
    /// over once it is in the chat.
    Taken,
    /// The chat is about to allow edits, by this request. The answer follows.
    Allowing(String),
    /// The engine got the answer, under this request id.
    Deciding(String),
    /// The engine may have got the answer, under this request id. The chat will show whether it did.
    Unsure(String),
    /// Open in Refact, but not asked here any more.
    Left,
}

pub(super) struct Ask {
    serial: u64,
    about: About,
    state: AskState,
    /// The client has the text.
    told: bool,
    offered: Vec<String>,
    /// The engine has the answer, though perhaps still in its queue.
    accepted: bool,
    /// A prompt has ended since the client opened the dialog, or directly before.
    outlived: bool,
    withdrawn: CancellationToken,
    rounds: u8,
}

impl Ask {
    /// The call that the client is asked about.
    fn call(&self) -> Option<String> {
        match &self.about {
            About::Call {
                reason, ..
            } => Some(reason.tool_call_id.clone()),
            About::Script(approval) => Some(approvals::script_call_id(approval)),
            About::Questions(_) => None,
        }
    }

    pub(super) fn is_printed(&self) -> bool {
        self.state == AskState::Printed
    }

    fn is_approval(&self) -> bool {
        self.about.is_approval()
    }
}

/// What a call shows by itself, while a question about it says more.
pub(super) struct OwnContent {
    call: String,
    content: Vec<ToolContent>,
    /// Of the call when the question was put.
    version: Option<u64>,
}

fn open_questions(view: &ChatView) -> Vec<About> {
    let mut open = Vec::new();
    if let Some(pause) = &view.pause {
        open.extend(pause.reasons.iter().map(|reason| About::Call {
            pause: pause.id.clone(),
            reason: reason.clone(),
        }));
    }
    open.extend(view.script_approvals.iter().cloned().map(About::Script));
    open.extend(view.questions.iter().cloned().map(About::Questions));
    open
}

impl Session {
    pub(super) fn reconcile_asks(&mut self) {
        if self.expect_answers() {
            self.print_next();
        }
    }

    /// Asks what is open, and withdraws what was settled elsewhere. What has to be printed is only
    /// chosen, so that a prompt which was written before can answer it. False if the chat is not
    /// followed at the moment.
    pub(super) fn expect_answers(&mut self) -> bool {
        let is_followed = self.link == Link::Up && self.chat.view().current;
        if !is_followed || self.is_closing() {
            return false;
        }
        let view = self.chat.view();
        let open = open_questions(view);
        // The engine takes an answer that is on its way, whatever was written meanwhile.
        let is_answered = |ask: &Ask| {
            let is_sent = matches!(ask.state, AskState::Deciding(_) | AskState::Unsure(_));
            let mut sets = view.passed_over.iter().cloned();
            is_sent && sets.any(|set| ask.about == About::Questions(set))
        };
        let (kept, settled): (Vec<_>, Vec<_>) = std::mem::take(&mut self.asks)
            .into_iter()
            .partition(|ask| open.contains(&ask.about) || is_answered(ask));
        self.asks = kept;
        for ask in settled {
            ask.withdrawn.cancel();
            self.close_guard_call(&ask);
            match &ask.about {
                About::Questions(set) if !set.is_approval() => {
                    self.on_question_settled(ask.serial, &set.tool_call_id);
                }
                About::Questions(_) if matches!(ask.state, AskState::Unsure(_)) => {
                    self.on_answer_accepted(ask.serial);
                }
                _ => {}
            }
        }
        self.settle_unsure_answers();
        let is_stopping = self.is_stopping();
        for about in open {
            // A client closes the forms of a prompt that it stops.
            let is_early = is_stopping && about.is_approval();
            if !is_early && self.asks.iter().all(|ask| ask.about != about) {
                self.ask(about, 1);
            }
        }
        self.choose_next();
        true
    }

    /// Now that the chat tells. An answer in the queue has arrived, and decides something soon.
    fn settle_unsure_answers(&mut self) {
        let unsure = self.asks.iter().filter_map(|ask| match &ask.state {
            AskState::Unsure(request) => Some((ask.serial, request.clone())),
            _ => None,
        });
        for (serial, request) in unsure.collect::<Vec<_>>() {
            if !self.chat.view().queue.contains(&request) {
                self.ask_again(serial, "Refact did not confirm the answer");
            } else if let Some(ask) = self.find(serial) {
                ask.state = AskState::Deciding(request);
                self.accept_answer(serial);
            }
        }
    }

    fn ask(&mut self, about: About, round: u8) {
        let serial = self.next_serial();
        let in_text = matches!(about, About::Questions(_)) && !self.client.features().forms;
        let mut ask = Ask {
            serial,
            about,
            state: match in_text {
                true => AskState::Queued,
                false => AskState::Asking,
            },
            told: false,
            offered: Vec::new(),
            accepted: false,
            outlived: self
                .last_end
                .is_some_and(|end| end.elapsed() < REOPEN_DELAY),
            withdrawn: CancellationToken::new(),
            rounds: round,
        };
        let request = match &ask.about {
            About::Call {
                pause,
                reason,
            } => Some(self.call_request(pause.as_ref(), reason)),
            About::Script(approval) => {
                let known = self.tools.get(&approvals::script_call_id(approval));
                let shows_texts = self.shows_texts();
                Some(approvals::ask_about_script(
                    &self.id,
                    approval,
                    known,
                    shows_texts,
                ))
            }
            About::Questions(set) if self.client.features().forms => {
                let form = questions::form(&self.id, set);
                let (client, withdrawn) = (self.client.clone(), ask.withdrawn.clone());
                self.jobs.push(
                    async move {
                        Event::Form {
                            ask: serial,
                            reply: client.ask(form, withdrawn).await,
                        }
                    }
                    .boxed(),
                );
                None
            }
            About::Questions(_) => None,
        };
        if let Some(mut request) = request {
            ask.offered = request.options.iter().map(|o| o.id.clone()).collect();
            let (client, withdrawn) = (self.client.clone(), ask.withdrawn.clone());
            let root = self.chat.view().root.clone();
            let root = root.unwrap_or_else(|| self.workspace.cwd.clone());
            let shows_texts = self.shows_texts();
            let version = self.chat.content_of(&request.tool.id);
            self.jobs.push(
                async move {
                    replaced::complete(&mut request, &root).await;
                    let own = match shows_texts {
                        true => approvals::say_in_the_call(&mut request),
                        false => None,
                    };
                    let own = own.map(|content| OwnContent {
                        call: request.tool.id.clone(),
                        content,
                        version,
                    });
                    Event::Permission {
                        ask: serial,
                        reply: client.ask_permission(request, withdrawn).await,
                        own,
                    }
                }
                .boxed(),
            );
        }
        self.asks.push(ask);
    }

    fn call_request(&mut self, id: Option<&String>, reason: &PauseReason) -> PermissionRequest {
        let pause = self.chat.view().pause.clone().unwrap_or_else(|| Pause {
            id: id.cloned(),
            reasons: vec![reason.clone()],
        });
        if approvals::is_cache_guard(reason) {
            self.tell(Update::Tool(approvals::cache_guard_call(reason)));
        }
        let known = self.tools.get(&reason.tool_call_id);
        approvals::ask_about_call(&self.id, &pause, reason, known, self.shows_texts())
    }

    /// JetBrains Air asks in a dialog of its own, without the texts of the call.
    fn shows_texts(&self) -> bool {
        !self.client.features().is_air()
    }

    /// What was said for the question leaves the call with it.
    pub(super) fn show_own(&mut self, own: OwnContent) {
        let asks = self.asks.iter().filter(|ask| ask.state == AskState::Asking);
        let is_asked = asks.filter_map(Ask::call).any(|call| call == own.call);
        // Otherwise the call has shown something else since.
        let is_shown = self.chat.content_of(&own.call) == own.version;
        if is_shown && !is_asked {
            let update = Update::Tool(ToolUpdate {
                id: own.call,
                content: Some(own.content),
                ..ToolUpdate::default()
            });
            match self.live {
                true => self.client.update(&self.id, update),
                false => self.untold.push(update),
            }
        }
    }

    /// The call that stood for the cache guard's question has no result of its own.
    fn close_guard_call(&mut self, ask: &Ask) {
        if let About::Call {
            reason, ..
        } = &ask.about
        {
            if approvals::is_cache_guard(reason) {
                self.tell(Update::Tool(ToolUpdate {
                    id: reason.tool_call_id.clone(),
                    status: Some(ToolStatus::Completed),
                    ..ToolUpdate::default()
                }));
            }
        }
    }

    /// The client takes its open dialogs back. Nothing is decided, and nothing is asked again except for
    /// child agents, which go on. They are forgotten here, unless their question is the last words.
    pub(super) fn withdraw_asks(&mut self) {
        let last = self.last_question;
        self.asks.retain_mut(|ask| {
            ask.withdrawn.cancel();
            let is_sent = matches!(ask.state, AskState::Deciding(_) | AskState::Unsure(_));
            let is_last = ask.is_approval() && ask.is_printed() && last == Some(ask.serial);
            if is_sent || is_last {
                return true;
            }
            ask.state = AskState::Left;
            ask.outlived = false;
            !ask.is_approval()
        });
    }

    fn find(&mut self, serial: u64) -> Option<&mut Ask> {
        self.asks.iter_mut().find(|ask| ask.serial == serial)
    }

    fn asking(&mut self, serial: u64) -> Option<&mut Ask> {
        self.find(serial)
            .filter(|ask| ask.state == AskState::Asking)
    }

    pub(super) fn on_permission(&mut self, serial: u64, reply: PermissionReply) {
        let Some(ask) = self.asking(serial) else {
            return;
        };
        let option = match reply {
            PermissionReply::Selected(option) if ask.offered.contains(&option) => option,
            PermissionReply::Selected(_) => {
                ask.state = AskState::Left;
                self.left_open("the editor gave an answer that was not offered");
                return;
            }
            // Not the user closed it, but the client with its prompt, as Air does.
            PermissionReply::Dismissed if ask.outlived => {
                ask.state = AskState::Left;
                self.jobs
                    .push(after(REOPEN_DELAY, Event::AskOnceMore(serial)));
                return;
            }
            PermissionReply::Dismissed => {
                ask.state = AskState::Left;
                return;
            }
            PermissionReply::Failed(error) => {
                ask.state = AskState::Left;
                self.left_open(&error);
                return;
            }
        };
        let request = request_id();
        ask.state = AskState::Deciding(request.clone());
        match ask.about.clone() {
            About::Call {
                ..
            } if option == ALLOW_EDITS => {
                ask.state = AskState::Allowing(request.clone());
                self.command(approvals::allow_edits_command(&request), move |result| {
                    Event::EditsAllowed {
                        ask: serial,
                        result,
                    }
                });
            }
            About::Call {
                pause,
                reason,
            } => {
                let decision = [(reason.tool_call_id, option == ALLOW)];
                let body = approvals::decisions(&request, pause.as_deref(), &decision);
                self.decide(vec![serial], body);
            }
            About::Script(approval) => {
                if let Some(body) =
                    approvals::script_decision(&request, &approval.request_id, &option)
                {
                    self.decide(vec![serial], body);
                }
            }
            // Questions are answered with a form.
            About::Questions(_) => {}
        }
        self.wake();
    }

    /// Unless a stop took it back or somebody decided meanwhile.
    pub(super) fn ask_once_more(&mut self, serial: u64) {
        self.asks
            .retain(|ask| ask.serial != serial || !ask.outlived);
    }

    /// What asks may outlive the prompt: a script that waits for a minute goes to the background.
    pub(super) fn outlive_prompt(&mut self) {
        self.last_end = Some(Instant::now());
        let is_shown = |ask: &&mut Ask| ask.state == AskState::Asking;
        for ask in self.asks.iter_mut().filter(is_shown) {
            ask.outlived = true;
        }
    }

    fn left_open(&mut self, why: &str) {
        self.notice(
            Severity::Warning,
            format!("The question stays open in Refact: {why}"),
        );
    }

    fn decide(&self, asks: Vec<u64>, body: Value) {
        self.command(body, move |result| Event::Decided {
            asks,
            result,
        });
    }

    /// The chat allows edits now, which covers every call of this pause.
    pub(super) fn on_edits_allowed(
        &mut self,
        serial: u64,
        result: Result<EngineReply, BackendError>,
    ) {
        let error = match result {
            Ok(reply) if reply.is_success() => return self.allow_pause(serial),
            Err(BackendError::OutcomeUnknown(_)) if approvals::allows_edits(self.chat.view()) => {
                return self.allow_pause(serial);
            }
            Err(BackendError::OutcomeUnknown(_)) => return self.look_later(vec![serial]),
            Ok(reply) => reply.error_text(),
            Err(error) => error.to_string(),
        };
        self.ask_again(serial, &format!("the setting did not change: {error}"));
    }

    fn allow_pause(&mut self, serial: u64) {
        let is_stopping = self.is_stopping();
        let Some(Ask {
            about: About::Call {
                pause, ..
            },
            state: state @ AskState::Allowing(_),
            ..
        }) = self.find(serial)
        else {
            return;
        };
        if is_stopping {
            *state = AskState::Left;
            return;
        }
        let pause = pause.clone();
        let request = request_id();
        let (mut serials, mut decisions) = (Vec::new(), Vec::new());
        for ask in &mut self.asks {
            let About::Call {
                pause: of,
                reason,
            } = &ask.about
            else {
                continue;
            };
            let decided = matches!(ask.state, AskState::Deciding(_) | AskState::Unsure(_));
            if *of == pause && !decided {
                decisions.push((reason.tool_call_id.clone(), true));
                serials.push(ask.serial);
                ask.state = AskState::Deciding(request.clone());
                ask.withdrawn.cancel();
            }
        }
        let body = approvals::decisions(&request, pause.as_deref(), &decisions);
        self.decide(serials, body);
    }

    pub(super) fn on_decided(
        &mut self,
        serials: &[u64],
        result: Result<EngineReply, BackendError>,
    ) {
        let error = match result {
            Ok(reply) if reply.is_success() => {
                for serial in serials {
                    self.accept_answer(*serial);
                }
                return;
            }
            // The engine asks something else by now, and its stream says what.
            Ok(reply) if reply.status == 409 && reply.body["code"] == "pause_changed" => return,
            Err(BackendError::NotSent(_)) if self.answers_later(serials) => return,
            Err(BackendError::OutcomeUnknown(_)) => return self.look_later(serials.to_vec()),
            Ok(reply) => reply.error_text(),
            Err(error) => error.to_string(),
        };
        for serial in serials {
            self.ask_again(*serial, &error);
        }
    }

    fn accept_answer(&mut self, serial: u64) {
        if let Some(ask) = self.find(serial) {
            ask.accepted = true;
        }
        self.on_answer_accepted(serial);
    }

    /// Whose answers the engine has accepted, but not in its queue. It is about to take them, or it
    /// restarted and has lost them.
    pub(super) fn missing_answers(&self) -> Vec<u64> {
        let queue = &self.chat.view().queue;
        let is_missing = |ask: &&Ask| {
            let is_question = matches!(ask.about, About::Questions(_));
            let is_gone = matches!(&ask.state, AskState::Deciding(id) if !queue.contains(id));
            is_question && ask.accepted && is_gone
        };
        let missing = self.asks.iter().filter(is_missing);
        missing.map(|ask| ask.serial).collect()
    }

    /// An answer in text waits for Refact like any other prompt.
    fn answers_later(&mut self, serials: &[u64]) -> bool {
        let [serial] = *serials else {
            return false;
        };
        let waits = self.hold_answer_again(serial);
        if let Some(ask) = self.find(serial).filter(|_| waits) {
            ask.state = AskState::Taken;
        }
        waits
    }

    pub(super) fn look_later(&mut self, serials: Vec<u64>) {
        self.jobs
            .push(after(DECISION_TIMEOUT, Event::DecisionDeadline(serials)));
    }

    pub(super) fn on_decision_deadline(&mut self, serials: &[u64]) {
        let allows_edits = approvals::allows_edits(self.chat.view());
        let queue = self.chat.view().queue.clone();
        for serial in serials {
            match self.find(*serial).map(|ask| &mut ask.state) {
                Some(AskState::Allowing(_)) if allows_edits => self.allow_pause(*serial),
                Some(AskState::Allowing(_)) => {
                    self.ask_again(
                        *serial,
                        "Refact did not confirm that this chat allows edits",
                    );
                }
                Some(AskState::Deciding(request)) if queue.contains(request) => {
                    self.accept_answer(*serial);
                }
                Some(state) => {
                    if let AskState::Deciding(request) = state {
                        *state = AskState::Unsure(std::mem::take(request));
                    }
                }
                None => self.on_answer_unconfirmed(*serial),
            }
        }
        // When the chat is gone, nothing will show it.
        self.fail_prompts();
    }

    /// The engine accepted a command and found out later that it cannot be done.
    pub(super) fn on_refused(&mut self, request: &str, error: &str) {
        let refused: Vec<_> = self
            .asks
            .iter()
            .filter(|ask| match &ask.state {
                AskState::Allowing(id) | AskState::Deciding(id) => id == request,
                _ => false,
            })
            .map(|ask| ask.serial)
            .collect();
        for serial in refused {
            self.ask_again(serial, error);
        }
        self.on_answer_refused(request, error);
    }

    /// An answer decided nothing. If the question is still open, the user answers it again.
    fn ask_again(&mut self, serial: u64, why: &str) {
        self.on_answer_lost(serial, failed("not_sent", not_arrived(why)));
        let is_answered = |ask: &Ask| {
            matches!(
                ask.state,
                AskState::Allowing(_) | AskState::Deciding(_) | AskState::Unsure(_)
            )
        };
        let mut asks = self.asks.iter();
        let Some(index) = asks.position(|ask| ask.serial == serial && is_answered(ask)) else {
            return;
        };
        let still_open = open_questions(self.chat.view()).contains(&self.asks[index].about);
        if self.chat.view().current && !still_open {
            return;
        }
        let round = self.asks[index].rounds;
        if round >= MAX_ROUNDS {
            self.asks[index].state = AskState::Left;
            self.left_open(why);
            return;
        }
        let ask = self.asks.remove(index);
        ask.withdrawn.cancel();
        self.notice(Severity::Warning, not_arrived(why));
        self.ask(ask.about, round + 1);
    }

    // Questions.

    pub(super) fn on_form(&mut self, serial: u64, reply: FormReply) {
        let Some(About::Questions(set)) = self.asking(serial).map(|ask| &ask.about) else {
            return;
        };
        let decides = set.is_approval();
        match reply {
            FormReply::Submitted(answers) if !decides || questions::is_chosen(set, &answers) => {
                let request = self.submit_answer(serial, |request, set| {
                    questions::submit(request, set, &answers)
                });
                self.form_answers.extend(request);
                self.wake();
            }
            FormReply::Declined if !decides => {
                let request = self
                    .submit_answer(serial, |request, set| questions::skip_all(request, set, ""));
                self.form_answers.extend(request);
                self.wake();
            }
            FormReply::Submitted(_) | FormReply::Declined => self.print_questions(serial),
            FormReply::Dismissed => {
                self.jobs
                    .push(after(DISMISS_GRACE, Event::PrintQuestions(serial)));
            }
            FormReply::Failed(error) => {
                tracing::warn!("the client could not show a form: {error}");
                self.print_questions(serial);
            }
        }
    }

    pub(super) fn submit_answer(
        &mut self,
        serial: u64,
        body: impl FnOnce(&str, &QuestionSet) -> Value,
    ) -> Option<String> {
        let request = request_id();
        let ask = self.find(serial)?;
        let About::Questions(set) = &ask.about else {
            return None;
        };
        let body = body(&request, set);
        ask.state = AskState::Deciding(request.clone());
        self.decide(vec![serial], body);
        Some(request)
    }

    pub(super) fn print_questions(&mut self, serial: u64) {
        if let Some(ask) = self.asking(serial) {
            ask.state = AskState::Queued;
            self.print_next();
        }
    }

    /// One after the other, so that it is clear what a prompt answers. But the agent's own questions
    /// do not wait for an approval, which stays open whatever the user says.
    fn choose_next(&mut self) {
        loop {
            let shown = |ask: &&Ask| matches!(ask.state, AskState::Printed | AskState::Taken);
            let shown = self.asks.iter().filter(shown);
            let shown: Vec<_> = shown.map(Ask::is_approval).collect();
            let is_next = |ask: &&mut Ask| {
                let waits = |approval: &bool| ask.is_approval() || !approval;
                ask.state == AskState::Queued && !shown.iter().any(waits)
            };
            let Some(ask) = self.asks.iter_mut().find(is_next) else {
                return;
            };
            ask.state = AskState::Printed;
        }
    }

    fn print_next(&mut self) {
        self.choose_next();
        let is_new = |ask: &&mut Ask| ask.is_printed() && !ask.told;
        while let Some(ask) = self.asks.iter_mut().find(is_new) {
            let About::Questions(set) = &ask.about else {
                return;
            };
            let text = TextDelta {
                message_id: request_id(),
                text: questions::as_text(set),
            };
            ask.told = true;
            let serial = ask.serial;
            self.tell(Update::Text(text));
            self.last_question = Some(serial);
        }
    }

    /// Prints the open questions again unless they are the last words. A prompt is about to end only
    /// because of them.
    pub(super) fn repeat_questions(&mut self) {
        let last = self.last_question;
        let is_last = |ask: &Ask| ask.is_printed() && last == Some(ask.serial);
        if !self.asks.iter().any(is_last) {
            self.forget_prints();
            self.print_next();
        }
    }

    /// The open questions in the conversation are to be printed again.
    pub(super) fn forget_prints(&mut self) {
        for ask in self.asks.iter_mut().filter(|ask| ask.is_printed()) {
            ask.told = false;
        }
    }

    /// The question that a prompt with this text answers, and whether that decides about a command.
    /// No other prompt answers it.
    pub(super) fn take_printed(&mut self, text: &str) -> Option<(u64, bool)> {
        let last = self.last_question;
        let fit = |ask: &Ask| match &ask.about {
            About::Questions(set) => questions::fit(set, text, last == Some(ask.serial)),
            _ => None,
        };
        let printed = self.asks.iter_mut().filter(|ask| ask.is_printed());
        let fitting = printed.filter_map(|ask| Some((fit(ask)?, ask)));
        let (_, ask) = fitting.max_by_key(|(fit, _)| *fit)?;
        ask.state = AskState::Taken;
        Some((ask.serial, ask.is_approval()))
    }

    /// The question of the agent that a message passes over, unless it never gets into the chat.
    pub(super) fn pass_over(&mut self) -> Option<u64> {
        self.last_question = None;
        let is_meant = |ask: &&mut Ask| ask.is_printed() && !ask.is_approval();
        let ask = self.asks.iter_mut().find(is_meant)?;
        ask.state = AskState::Taken;
        Some(ask.serial)
    }

    /// Whether the agent itself asks this, and still waits for an answer.
    pub(super) fn can_be_passed_over(&self, serial: u64) -> bool {
        let mut asks = self.asks.iter();
        let ask = asks.find(|ask| ask.serial == serial);
        ask.is_some_and(|ask| ask.state == AskState::Taken && !ask.is_approval())
    }

    /// The prompt ended, and neither its answer nor its message got anywhere: another one may answer.
    pub(super) fn give_back(&mut self, serial: u64) {
        if let Some(ask) = self.find(serial) {
            if ask.state == AskState::Taken {
                ask.state = AskState::Printed;
            }
        }
    }

    /// Whether the client has a dialog open, or its answer is on the way.
    pub(super) fn has_dialogs(&self) -> bool {
        let is_in_dialog = |ask: &Ask| match ask.state {
            AskState::Asking
            | AskState::Allowing(_)
            | AskState::Deciding(_)
            | AskState::Unsure(_) => true,
            AskState::Queued | AskState::Printed | AskState::Taken | AskState::Left => false,
        };
        self.asks.iter().any(is_in_dialog)
    }

    /// Whether the answer that waited can still be sent.
    pub(super) fn still_asks(&self, serial: u64) -> bool {
        let view = self.chat.view();
        let mut asks = self.asks.iter();
        let ask = asks.find(|ask| ask.serial == serial && ask.state == AskState::Taken);
        ask.is_some_and(|ask| !view.current || open_questions(view).contains(&ask.about))
    }

    pub(super) fn is_unsure(&self, serial: u64) -> bool {
        let mut asks = self.asks.iter();
        asks.any(|ask| ask.serial == serial && matches!(ask.state, AskState::Unsure(_)))
    }
}
