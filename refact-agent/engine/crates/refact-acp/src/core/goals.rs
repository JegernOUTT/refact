//! Changing the chat's goal.

use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::oneshot;

use super::session::{after, request_id, Event, Link, Session};
use super::{CoreError, GoalChange, PromptTicket};
use crate::backend::{BackendError, EngineReply};
use crate::update::{Goal, GoalStatus};

/// How long an accepted change may take to show up in the chat.
const TIMEOUT: Duration = Duration::from_secs(10);
const UNCONFIRMED: &str =
    "Refact did not confirm the change of the goal. Look at the chat before you try again.";

/// A change that the chat does not show yet.
pub(super) struct PendingGoal {
    pub(super) ticket: PromptTicket,
    change: GoalChange,
    /// None as long as it waits here.
    request: Option<String>,
    /// The engine took it, or may have.
    sent: bool,
    /// It waits once more if it turns out that Refact did not run.
    again: bool,
    reply: oneshot::Sender<Result<(), CoreError>>,
}

impl PendingGoal {
    pub(super) fn is_held(&self) -> bool {
        self.request.is_none()
    }

    pub(super) fn is_before(&self, ticket: PromptTicket) -> bool {
        self.ticket.0 < ticket.0
    }

    /// Whether a turn would begin with it.
    fn holds_work(&self) -> bool {
        self.is_held() && self.change.starts_work()
    }
}

impl GoalChange {
    fn command(&self, request: &str) -> Value {
        let action = match self {
            Self::Set(objective) => {
                return json!({
                    "type": "set_goal", "client_request_id": request, "content": objective,
                });
            }
            Self::Pause => "pause",
            Self::Resume => "resume",
            Self::Clear => "clear",
        };
        json!({"type": "goal_control", "client_request_id": request, "action": action})
    }

    /// Stop would have ended it too.
    pub(super) fn starts_work(&self) -> bool {
        matches!(self, Self::Set(_) | Self::Resume)
    }

    fn shows_in(&self, goal: Option<&Goal>) -> bool {
        match (self, goal) {
            (Self::Clear, goal) => goal.is_none(),
            (_, None) => false,
            (Self::Set(objective), Some(goal)) => goal.objective.trim() == objective.trim(),
            (Self::Pause, Some(goal)) => goal.status == GoalStatus::Paused,
            (Self::Resume, Some(goal)) => goal.status == GoalStatus::Active,
        }
    }
}

impl Session {
    pub(super) fn change_goal(
        &mut self,
        ticket: PromptTicket,
        change: GoalChange,
        reply: oneshot::Sender<Result<(), CoreError>>,
    ) {
        self.goals.push(PendingGoal {
            ticket,
            change,
            request: None,
            sent: false,
            again: true,
            reply,
        });
        self.wake();
    }

    pub(super) fn holds_goals(&self) -> bool {
        self.goals.iter().any(PendingGoal::is_held)
    }

    pub(super) fn holds_goal_with_work(&self) -> bool {
        self.goals.iter().any(PendingGoal::holds_work)
    }

    /// In their order. What starts work leaves like a prompt, after everything that was written or
    /// chosen before it. The rest is for the work that goes on, and does not wait for that.
    pub(super) fn send_goals(&mut self) {
        while let Some(index) = self.goals.iter().position(PendingGoal::is_held) {
            let goal = &self.goals[index];
            if self.link != Link::Up || (goal.holds_work() && self.has_words_before(goal.ticket)) {
                return;
            }
            if goal.holds_work() && !self.is_ready_for(goal.ticket) {
                self.wait_for_loans();
                return;
            }
            let request = request_id();
            let command = goal.change.command(&request);
            self.goals[index].request = Some(request.clone());
            self.unused = false;
            self.command(command, |result| Event::GoalSent {
                request,
                result,
            });
        }
    }

    pub(super) fn on_goal_sent(
        &mut self,
        request: String,
        result: Result<EngineReply, BackendError>,
    ) {
        let mut goals = self.goals.iter_mut();
        let Some(goal) = goals.find(|goal| goal.request.as_ref() == Some(&request)) else {
            return;
        };
        let error = match result {
            Ok(reply) if !reply.is_success() => reply.error_text(),
            Ok(_) | Err(BackendError::OutcomeUnknown(_)) => {
                goal.sent = true;
                self.jobs.push(after(TIMEOUT, Event::GoalDeadline(request)));
                return;
            }
            Err(BackendError::NotSent(_)) if std::mem::take(&mut goal.again) => {
                goal.request = None;
                self.look_for_refact();
                return;
            }
            Err(error) => error.to_string(),
        };
        self.fail_goal(&request, error);
    }

    /// Also for a change that the engine accepted at first.
    pub(super) fn fail_goal(&mut self, request: &str, error: impl Into<String>) {
        let is_meant = |goal: &mut PendingGoal| goal.request.as_deref() == Some(request);
        self.fail_goals(is_meant, error.into());
    }

    fn fail_goals(&mut self, which: impl FnMut(&mut PendingGoal) -> bool, error: String) {
        for goal in self.goals.extract_if(.., which) {
            let _ = goal.reply.send(Err(CoreError::Failed(error.clone())));
        }
    }

    /// In another mode than the chosen one it might be pursued in a way that the user did not want.
    pub(super) fn fail_goals_for(&mut self, setting: u64, error: &str) {
        let is_for = |goal: &mut PendingGoal| goal.holds_work() && goal.ticket.0 > setting;
        let error = format!(
            "The goal was not changed, because a setting that was chosen for it could not be changed: {error}"
        );
        self.fail_goals(is_for, error);
    }

    /// Refact cannot be reached.
    pub(super) fn fail_held_goals(&mut self, error: &str) {
        self.fail_goals(|goal| goal.is_held(), error.to_owned());
    }

    /// Nothing begins after Stop or a close. A reply that is dropped says that it was cancelled.
    pub(super) fn take_back_goals(&mut self) {
        self.goals.retain(|goal| !goal.holds_work());
    }

    pub(super) fn on_goal_deadline(&mut self, request: &str) {
        self.fail_goal(request, UNCONFIRMED);
    }

    pub(super) fn settle_goals(&mut self) {
        if self.holds_goals() {
            self.send_held_prompts();
        }
        let view = self.chat.view();
        if !view.current {
            return;
        }
        let shown = |goal: &mut PendingGoal| goal.sent && goal.change.shows_in(view.goal.as_ref());
        let done: Vec<_> = self.goals.extract_if(.., shown).collect();
        for goal in done {
            let _ = goal.reply.send(Ok(()));
        }
    }
}
