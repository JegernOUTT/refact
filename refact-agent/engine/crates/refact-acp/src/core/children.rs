//! Sessions of child agents, for clients that show them.

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use super::session::{after, Event, Session, Source};
use crate::backend::{BackendError, EngineCall, EngineReply, Frame, Topic};
use crate::chat::{Change, Chat, RunState, Seen};
use crate::features::ChildSessions;
use crate::ids::SessionId;
use crate::update::{ChildAgent, ChildStatus, Severity, Update};

/// How long a finished child's stream is followed, because its end is reported on another one.
const LAST_WORDS: Duration = Duration::from_secs(5);

pub(super) struct Child {
    agent_id: String,
    parent: SessionId,
    pub(super) chat: Chat,
    replayed: bool,
    finished: bool,
    /// How it ended, until its last words were told.
    end: Option<ChildAgent>,
    /// What a returning client has of it.
    seen: Option<Seen>,
}

impl Child {
    /// As far as the client knows.
    pub(super) fn works(&self) -> bool {
        !self.finished || self.end.is_some()
    }

    /// What the client has of it. Until its chat arrives, nothing is added to that.
    pub(super) fn seen(&self) -> Option<Seen> {
        match self.replayed {
            true => self.chat.seen(),
            false => Some(self.seen.clone().unwrap_or_default()),
        }
    }

    /// Its own stream has nothing more to say, given that it has finished.
    fn is_quiet(&self) -> bool {
        let view = self.chat.view();
        self.replayed
            && matches!(
                view.run,
                RunState::Idle | RunState::Completed | RunState::Error | RunState::Interrupted
            )
    }
}

impl Session {
    pub(super) fn tell_agent(&mut self, parent: &SessionId, agent: ChildAgent) {
        let recalled = agent.session.as_ref().map(SessionId::to_string);
        if agent.status.is_final() && recalled.is_some_and(|id| self.recalled.contains_key(&id)) {
            // It was at work when the client left, and has last words to say before its end.
            let working = ChildAgent {
                status: ChildStatus::Running,
                error: None,
                ..agent.clone()
            };
            self.tell_agent(parent, working);
        }
        if let Some(child) = agent
            .session
            .as_ref()
            .and_then(|id| self.children.get_mut(id))
        {
            // The engine can report it more than once.
            let has_words = !child.is_quiet() && (!child.finished || child.end.is_some());
            if agent.status.is_final() && has_words {
                child.end = Some(agent.clone());
                self.meet(&agent);
                return;
            }
            // What was kept is out of date.
            child.end = None;
        }
        if agent.status.is_final() {
            self.tell_held_output();
        }
        self.client.update(parent, Update::Child(agent.clone()));
        self.meet(&agent);
    }

    fn tell_child_end(&mut self, id: &SessionId) {
        let kept = self.children.get_mut(id).and_then(|child| {
            let agent = child.end.take()?;
            Some((child.parent.clone(), agent))
        });
        if let Some((parent, agent)) = kept {
            self.tell_held_output();
            self.memory.stale = true;
            self.client.update(&parent, Update::Child(agent));
        }
    }

    /// Before the end of a prompt, which may be what the children worked for.
    pub(super) fn tell_child_ends(&mut self) {
        let ended: Vec<_> = self
            .children
            .iter()
            .filter(|(_, child)| child.end.is_some())
            .map(|(id, _)| id.clone())
            .collect();
        for id in ended {
            self.tell_child_end(&id);
        }
    }

    /// Follows a child that the client knows of.
    fn meet(&mut self, agent: &ChildAgent) {
        let Some(id) = &agent.session else {
            return;
        };
        if self.client.features().child_sessions == ChildSessions::None {
            return;
        }
        self.announced.insert(id.clone(), self.id.clone());
        let finished = agent.status.is_final();
        if let Some(child) = self.children.get_mut(id) {
            if finished && !child.finished {
                self.jobs
                    .push(after(LAST_WORDS, Event::ChildDone(id.clone())));
            }
            child.finished = finished;
            if finished || self.sources.follows(&Source::Child(id.clone())) {
                return;
            }
        } else {
            if finished {
                return;
            }
            let features = Arc::new(self.client.features().clone());
            // Without its session the client gets another one, with all of it.
            let seen = self.recalled.remove(&id.to_string());
            let seen = seen.filter(|_| self.client.has_child(id));
            let child = Child {
                agent_id: agent.agent_id.clone(),
                parent: agent.parent.clone(),
                chat: Chat::new(id.clone(), &self.workspace, features),
                replayed: false,
                finished,
                end: None,
                seen,
            };
            self.children.insert(id.clone(), child);
        }
        self.follow_child(id);
    }

    fn follow_child(&mut self, id: &SessionId) {
        let topic = Topic::chat("chat.thread", id.chat_id());
        self.sources
            .follow(Source::Child(id.clone()), self.engine.subscribe(topic));
    }

    pub(super) fn on_child_frame(&mut self, id: &SessionId, frame: Frame) {
        let is_snapshot = matches!(frame, Frame::Snapshot(_));
        let closed = matches!(frame, Frame::Closed(_));
        let Some(child) = self.children.get_mut(id) else {
            return;
        };
        let (mut updates, changes, mut incomplete) = match child.chat.apply(frame) {
            Ok(applied) => (applied.updates, applied.changes, applied.incomplete),
            Err(lost) => {
                tracing::warn!("child agent: {lost}");
                if is_snapshot {
                    self.sources.drop_source(&Source::Child(id.clone()));
                } else {
                    self.follow_child(id);
                }
                return;
            }
        };
        let mut open = Vec::new();
        let is_first = is_snapshot && !child.replayed;
        if is_first {
            child.replayed = true;
            updates = match child.seen.take() {
                Some(seen) => {
                    let (missed, whole) = child.chat.catch_up(&seen);
                    incomplete = !whole;
                    open = child.chat.open_processes();
                    missed
                        .into_iter()
                        .chain(child.chat.current_state())
                        .collect()
                }
                None => {
                    incomplete = child.chat.lacks_beginning();
                    child.chat.replay()
                }
            };
            // Only a client that loads a session waits for this.
            updates.retain(|update| *update != Update::ReplayComplete);
            let root = child.chat.view().root.clone();
            if let Some(cwd) = root.filter(|root| Some(root) != self.chat.view().root.as_ref()) {
                let place = Update::ChildDirectory {
                    session: id.clone(),
                    cwd,
                };
                self.client.update(&child.parent, place);
            }
        }
        if closed {
            self.sources.drop_source(&Source::Child(id.clone()));
        }
        if incomplete {
            // The older messages of a child are not read.
            self.tell_child(id, vec![self.incomplete(id)]);
        }
        self.tell_child(id, updates);
        let started = changes.into_iter().filter_map(|change| match change {
            Change::Process {
                process_id, ..
            } => Some(process_id),
            _ => None,
        });
        for process in started.chain(open) {
            self.follow_process(Source::ChildProcess(id.clone(), process));
        }
        if is_first {
            self.settle_open_tasks(id);
        }
        let quiet = |child: &Child| closed || child.is_quiet();
        if self.children.get(id).is_some_and(quiet) {
            self.tell_child_end(id);
        }
    }

    pub(super) fn tell_child(&mut self, id: &SessionId, updates: Vec<Update>) {
        self.memory.stale |= !updates.is_empty();
        for update in updates {
            match update {
                Update::Child(agent) => self.tell_agent(id, agent),
                update => self.client.update(id, update),
            }
        }
    }

    pub(super) fn on_child_done(&mut self, id: &SessionId) {
        if self.children.get(id).is_some_and(|child| child.finished) {
            self.tell_child_end(id);
            self.sources.retain(|source| match source {
                Source::Child(child) | Source::ChildProcess(child, _) => child != id,
                Source::Chat | Source::Process(_) => true,
            });
        }
    }

    pub(super) fn cancel_child(&mut self, id: &SessionId) {
        let Some(child) = self.children.get(id).filter(|child| !child.finished) else {
            return;
        };
        let path = format!("/background-agents/{}/cancel", child.agent_id);
        let body = json!({
            "chat_id": child.parent.chat_id(),
            "subtree": true,
            "reason": "Stopped in the editor",
        });
        self.call(EngineCall::post(path, body), Event::ChildCancelled);
    }

    pub(super) fn on_child_cancelled(&mut self, result: Result<EngineReply, BackendError>) {
        let error = match result {
            Ok(reply) if reply.is_success() => return,
            Ok(reply) => reply.error_text(),
            Err(error) => error.to_string(),
        };
        self.notice(
            Severity::Error,
            format!("Refact could not stop the child agent: {error}"),
        );
    }
}
