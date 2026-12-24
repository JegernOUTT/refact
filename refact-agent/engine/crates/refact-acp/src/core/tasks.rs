//! Work beside the prompts of this client: turns that somebody or something else started, and
//! commands in the background.

use std::time::Duration;

use futures::FutureExt;
use serde_json::json;
use tokio::sync::oneshot;
use tokio::time::Instant;

use super::compact::Compact;
use super::outcome::stands_still;
use super::session::{after, request_id, Event, Link, Session, Source};
use super::CoreError;
use crate::backend::{BackendError, EngineCall, EngineReply};
use crate::chat::Activity;
use crate::ids::SessionId;
use crate::update::{Task, TaskKind, TaskState, TurnEnd, Update};

/// A turn without a prompt counts after this long. The end of a prompt can come a moment before that
/// of its turn, and the next prompt right after.
const PATIENCE: Duration = Duration::from_secs(1);

/// The chat's turn while no prompt of this client waits for its end.
#[derive(Default)]
pub(super) enum LoneTurn {
    #[default]
    None,
    Since(Instant),
    /// The client knows it by this id.
    Told {
        id: String,
        /// Refact was asked to stop it.
        stopped: bool,
    },
}

impl LoneTurn {
    pub(super) fn set_stopped(&mut self, now: bool) {
        if let Self::Told {
            stopped, ..
        } = self
        {
            *stopped = now;
        }
    }
}

impl Session {
    /// Whether a turn goes on as far as the client is concerned. One that only waits for words of the
    /// user is over: JetBrains Air would keep them back until its end.
    pub(super) fn is_at_work(&self) -> bool {
        self.chat.is_busy() && !self.waits_for_words()
    }

    /// Whether no dialog can answer the question any more that the turn waits for.
    fn waits_for_words(&self) -> bool {
        self.waits_for_answer() && !self.has_dialogs()
    }

    /// Whether the turn stands still because of a question, of the agent or of a child agent.
    pub(super) fn waits_for_answer(&self) -> bool {
        let view = self.chat.view();
        let mut open = view.submissions.iter().filter(|(_, row)| row.is_open());
        let mut stands = || !self.chat.runs() && open.all(|(id, _)| stands_still(view, id));
        !view.questions.is_empty() && self.chat.is_busy() && (self.chat.waits() || stands())
    }

    pub(super) fn settle_turn(&mut self) {
        let awaited = self.prompts.iter().any(|prompt| prompt.is_awaited())
            || self.compact.as_ref().is_some_and(Compact::is_awaited);
        let followed = !matches!(self.link, Link::Down { .. });
        let alone = followed && !awaited && self.is_at_work();
        let has_ended = !alone && !awaited && !matches!(self.lone_turn, LoneTurn::None);
        if has_ended && self.waits_for_words() {
            self.repeat_questions();
        }
        match &self.lone_turn {
            LoneTurn::None if alone => {
                self.lone_turn = LoneTurn::Since(Instant::now());
                self.jobs.push(after(PATIENCE, Event::Done));
            }
            LoneTurn::Since(start) if alone => {
                if start.elapsed() >= PATIENCE {
                    let id = format!("turn-{}", request_id());
                    self.lone_turn = LoneTurn::Told {
                        id: id.clone(),
                        stopped: false,
                    };
                    self.tell_turn(id, TaskState::Running);
                }
            }
            LoneTurn::Told {
                id,
                stopped,
            } if !alone => {
                let state = match self.chat.activity() {
                    // Its end belongs to the prompt now.
                    _ if awaited => TaskState::Completed,
                    _ if *stopped => TaskState::Stopped,
                    Activity::Idle {
                        end:
                            Some(
                                TurnEnd::Failed {
                                    ..
                                }
                                | TurnEnd::Refusal,
                            ),
                    } => TaskState::Failed,
                    Activity::Idle {
                        end: Some(TurnEnd::Cancelled),
                    } => TaskState::Stopped,
                    Activity::Idle {
                        ..
                    } => TaskState::Completed,
                    // It waits for words.
                    _ if followed => TaskState::Completed,
                    // It cannot be followed any more.
                    Activity::Running | Activity::RequiresAction => TaskState::Stopped,
                };
                let id = id.clone();
                self.lone_turn = LoneTurn::None;
                self.tell_turn(id, state);
            }
            LoneTurn::Since(_) if !alone => self.lone_turn = LoneTurn::None,
            _ => {}
        }
    }

    fn tell_turn(&mut self, id: String, state: TaskState) {
        self.tell(Update::Task(Task {
            id,
            kind: TaskKind::Turn,
            name: "Refact is working".into(),
            details: None,
            tool_id: None,
            state,
        }));
    }

    /// The client still shows the tasks from before this session, or that of a child, was closed,
    /// unless its chat has told their end by now.
    pub(super) fn settle_open_tasks(&mut self, session: &SessionId) {
        for task in self.client.open_tasks(session) {
            let child = self.children.get_mut(session).map(|child| &mut child.chat);
            let is_child = child.is_some();
            let chat = child.unwrap_or(&mut self.chat);
            let is_turn = matches!(&self.lone_turn, LoneTurn::Told { id, .. } if *id == task.id);
            if is_turn || chat.may_run(&task.id) {
                continue;
            }
            // No row names the commands that a script left running.
            if chat.recall_command(&task) {
                self.follow_process(match is_child {
                    true => Source::ChildProcess(session.clone(), task.id),
                    false => Source::Process(task.id),
                });
                continue;
            }
            let gone = Task {
                state: TaskState::Stopped,
                ..task
            };
            self.client.update(session, Update::Task(gone));
        }
    }

    pub(super) fn stop_task(
        &mut self,
        task: &str,
        reply: oneshot::Sender<Result<bool, CoreError>>,
    ) {
        if matches!(&self.lone_turn, LoneTurn::Told { id, .. } if id == task) {
            self.cancel();
            let _ = reply.send(Ok(true));
            return;
        }
        let children = self.children.iter().map(|(id, child)| (id, &child.chat));
        let owner = std::iter::once((&self.id, &self.chat))
            .chain(children)
            .find(|(_, chat)| chat.runs_command(task))
            .map(|(id, _)| id.chat_id().to_owned());
        let Some(owner) = owner else {
            let _ = reply.send(Ok(false));
            return;
        };
        let call = EngineCall::post(format!("/exec/{task}/kill"), json!({}));
        let call = call.query("chat_id", owner);
        let engine = self.engine.clone();
        let stopping = async move {
            let _ = reply.send(stopped(engine.call(call).await));
            Event::Done
        };
        self.jobs.push(stopping.boxed());
    }
}

/// The process itself tells how it ended.
fn stopped(result: Result<EngineReply, BackendError>) -> Result<bool, CoreError> {
    match result {
        Ok(reply) if reply.is_success() => Ok(true),
        Ok(reply) if reply.status == 404 => Ok(false),
        Ok(reply) => Err(CoreError::Failed(reply.error_text())),
        Err(error) => Err(error.into()),
    }
}
