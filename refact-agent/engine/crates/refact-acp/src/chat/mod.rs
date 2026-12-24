//! One Refact chat, fed with the engine's frames.
//!
//! [`Chat`] keeps a read model for the core and works out what the client has to be told. No I/O.

mod calls;
mod diff;
mod output;
mod state;
mod tools;
mod translate;
mod view;
mod wire;

#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::sync::Arc;

use serde_json::Value;

use crate::backend::{EngineCall, Frame, Workspace};
use crate::features::Features;
use crate::ids::SessionId;
use crate::update::{ChangedFiles, Task, TaskKind, TaskState, Update};

use output::{Process, LIVE_TAIL};
use state::{Effects, Gap, State, Touch};
use translate::Told;

pub(crate) use calls::unabridged;
pub(crate) use output::fenced;
pub use output::bounded;
pub use translate::Seen;
pub use view::{
    Activity, ChatView, Compactions, Outcome, OutcomeKind, Pause, PauseReason, QuestionSet,
    RunState, ScriptApproval, Submission, SubmissionState,
};

/// Until [`Chat::replay`] or [`Chat::skip_history`] was called, frames only lead to changes: what
/// the client has to be told is not decided yet.
pub struct Chat {
    state: State,
    told: Told,
    chat_id: String,
    live: bool,
}

/// What a frame led to.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Applied {
    /// For the client, in order.
    pub updates: Vec<Update>,
    /// For the core: which parts of [`Chat::view`] may have changed.
    pub changes: Vec<Change>,
    /// More happened before these updates, which the client will not get.
    pub incomplete: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    Run,
    Settings,
    Pause,
    ScriptApprovals,
    Questions,
    Goal,
    Agents,
    /// By request id.
    Submission(String),
    /// A shell process of this chat started: follow `exec.process` and feed
    /// [`Chat::apply_process`]. One from the recorded history can be gone by now.
    Process {
        process_id: String,
        tool_call_id: Option<String>,
    },
    /// The engine's verdict on a queued command.
    Ack {
        request_id: String,
        accepted: bool,
        result: Value,
    },
}

/// The frame does not fit what is known, so a new snapshot is needed.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the chat stream lost its place: {0}")]
pub struct Desync(pub String);

impl Chat {
    pub fn new(session: SessionId, workspace: &Workspace, features: Arc<Features>) -> Self {
        Self {
            chat_id: session.chat_id().to_owned(),
            state: State::new(session, workspace, &features),
            told: Told::default(),
            live: false,
        }
    }

    pub fn view(&self) -> &ChatView {
        &self.state.view
    }

    pub fn activity(&self) -> Activity {
        self.state.activity()
    }

    pub fn is_busy(&self) -> bool {
        !matches!(self.activity(), Activity::Idle { .. })
    }

    /// Whether something goes on at the moment, and not only a turn that is open.
    pub fn runs(&self) -> bool {
        self.state.runs()
    }

    /// The files that tools changed for certain after this message, or in the whole chat, and the
    /// calls that did it.
    pub fn changed_files(&self, since: Option<&str>) -> (ChangedFiles, HashSet<&str>) {
        self.state.changed_files(since)
    }

    /// Whether somebody has written anything.
    pub fn is_used(&self) -> bool {
        self.state.is_used()
    }

    /// Whether the turn does nothing but wait, for child agents for example.
    pub fn waits(&self) -> bool {
        self.state.waits()
    }

    /// Whether the chat begins before the messages that were read.
    pub fn lacks_beginning(&self) -> bool {
        self.state.start > 0
    }

    /// The last message so far.
    pub fn last_message(&self) -> Option<&str> {
        self.state.rows.last().map(|row| row.id.as_str())
    }

    /// The request that brought the answer to these questions, if the conversation has it.
    pub fn answered_by(&self, questions: &str) -> Option<&str> {
        let call = self.state.calls.get(questions)?;
        call.answered_by.as_deref()
    }

    /// Whether this command goes on in the background.
    pub fn runs_command(&self, task: &str) -> bool {
        let mut tasks = self.state.tasks().into_iter();
        tasks.any(|known| {
            known.id == task && known.kind == TaskKind::Command && known.state == TaskState::Running
        })
    }

    /// Another number whenever the client was told that the call shows something else.
    pub fn content_of(&self, call: &str) -> Option<u64> {
        self.told.content_of(call)
    }

    /// Whether this task can still be running, as far as the chat knows.
    pub fn may_run(&self, task: &str) -> bool {
        self.state.may_run(task)
    }

    /// Takes up a command that the client shows as running. Follow its process when this is true;
    /// otherwise the chat does not know its call.
    pub fn recall_command(&mut self, task: &Task) -> bool {
        let call = task.tool_id.as_ref();
        let call = call.filter(|_| task.kind == TaskKind::Command);
        call.is_some_and(|call| self.state.recall_process(&task.id, call))
    }

    /// Applies one `chat.thread` frame. A snapshot in the middle of a turn is compared with what the
    /// client already has and never repeats it.
    pub fn apply(&mut self, frame: Frame) -> Result<Applied, Desync> {
        let mut effects = Effects::default();
        self.state.apply(frame, &mut effects)?;
        Ok(self.tell(effects))
    }

    /// Applies one `exec.process` frame.
    pub fn apply_process(&mut self, process_id: &str, frame: Frame) -> Vec<Update> {
        let mut effects = Effects::default();
        self.state.apply_process(process_id, frame, &mut effects);
        self.tell(effects).updates
    }

    /// Applies a frame whose output [`Chat::show_output`] tells later, unless something else about the
    /// call does before.
    pub fn hold_output(&mut self, process_id: &str, frame: Frame) -> Vec<Update> {
        let mut effects = Effects::default();
        self.state.apply_process(process_id, frame, &mut effects);
        effects.touched.clear();
        self.tell(effects).updates
    }

    pub fn show_output(&mut self, process_id: &str) -> Vec<Update> {
        let touched = vec![Touch::Process(process_id.to_owned())];
        self.tell(Effects {
            touched,
            ..Effects::default()
        })
        .updates
    }

    /// The memory that the output of commands takes.
    pub fn kept_output(&self) -> usize {
        self.state.processes.values().map(Process::size).sum()
    }

    /// Returns how much less is kept, about `excess` if there is as much.
    fn forget_output(&mut self, step: Forget, excess: usize) -> usize {
        let has_it = |process: &Process| self.live && self.told.has_output(&self.state, process);
        let is_over = |process: &Process| {
            let call = process.call.as_ref();
            let call = call.and_then(|call| self.state.calls.get(call));
            process.exit.is_some() && call.is_some_and(|call| call.ended())
        };
        let limit = match step {
            Forget::Shown | Forget::Untold => LIVE_TAIL,
            Forget::Over => 0,
        };
        let long = self.state.processes.iter();
        let long = long.filter(|(_, process)| process.tail.len() > limit);
        let found = long.filter(|(_, process)| match step {
            Forget::Shown => has_it(process),
            Forget::Untold => true,
            Forget::Over => has_it(process) && is_over(process),
        });
        let mut found: Vec<_> = found
            .map(|(id, process)| (process.size(), id.clone()))
            .collect();
        // The largest first, so that few commands lose something.
        found.sort_unstable_by(|a, b| b.cmp(a));
        let mut freed = 0;
        for (size, id) in found {
            if freed >= excess {
                break;
            }
            if let Some(process) = self.state.processes.get_mut(&id) {
                process.shorten(limit);
                freed += size - process.size();
            }
        }
        freed
    }

    fn tell(&mut self, effects: Effects) -> Applied {
        let mut updates = Vec::new();
        if self.live {
            for touch in effects.touched {
                self.told.touch(&self.state, touch, &mut updates);
            }
            if effects.status {
                self.told.status(&self.state, &mut updates);
            }
        }
        Applied {
            updates,
            changes: effects.changes,
            incomplete: self.live && effects.incomplete,
        }
    }

    /// The next request that completes the recorded history: an older page, or a row whose full text
    /// the engine left out. `None` when nothing is missing, or all that is worth fetching is there.
    ///
    /// For [`Chat::catch_up`], `seen` says what the client has already.
    pub fn missing_history(&self, seen: Option<&Seen>) -> Option<EngineCall> {
        let path = format!("/chats/{}/history", self.chat_id);
        let call = match self.state.gap(seen)? {
            Gap::Page {
                before,
            } => EngineCall::get(path).query("before", before.to_string()),
            Gap::Row {
                index,
            } => EngineCall::get(path + "/message").query("index", index.to_string()),
        };
        Some(call.query("revision", self.state.revision.clone()?))
    }

    /// The engine's successful answer to [`Chat::missing_history`]. An answer that a change of the
    /// chat made useless is ignored.
    pub fn add_history(
        &mut self,
        seen: Option<&Seen>,
        call: &EngineCall,
        body: Value,
    ) -> Result<(), Desync> {
        if self.missing_history(seen).as_ref() != Some(call) {
            return Ok(());
        }
        match self.state.gap(seen) {
            Some(Gap::Page {
                ..
            }) => self.state.prepend(body),
            Some(Gap::Row {
                index,
            }) => self.state.complete(index, body),
            None => Ok(()),
        }
    }

    /// The whole recorded conversation and the chat's present state, ending with
    /// [`Update::ReplayComplete`].
    pub fn replay(&mut self) -> Vec<Update> {
        let mut updates = Vec::new();
        self.told.replay(&self.state, &mut updates);
        self.live = true;
        updates.push(Update::ReplayComplete);
        updates
    }

    /// Treats everything known as already shown to the client, except calls that still run.
    pub fn skip_history(&mut self) {
        self.replay();
        self.told.forget_open_calls(&self.state);
    }

    /// What the client knows now, to be kept while it is away. `None` before it was told anything, and
    /// when the chat was cut further back than it was read: without messages, a note says that the
    /// chat was empty.
    pub fn seen(&self) -> Option<Seen> {
        let has_rows = self.state.start == 0 || !self.state.rows.is_empty();
        (self.live && has_rows).then(|| self.told.seen(&self.state))
    }

    /// What happened since the client saw the chat last, and whether that is all of it: something
    /// that the client has may have left the chat, which cannot be told.
    pub fn catch_up(&mut self, seen: &Seen) -> (Vec<Update>, bool) {
        for prompt in &seen.prompts {
            self.state.expect_prompt(prompt, prompt);
        }
        for (call, command) in &seen.commands {
            self.state.recall_process(&command.process, call);
        }
        let mut updates = Vec::new();
        let whole = self.told.tell_since(&self.state, seen, &mut updates);
        self.live = true;
        (updates, whole)
    }

    /// The processes whose end the client did not hear of. After [`Chat::catch_up`], follow those that
    /// no [`Change::Process`] named.
    pub fn open_processes(&self) -> Vec<String> {
        self.told.open_processes(&self.state)
    }

    /// The chat's present state without the conversation: plan, usage, goal, child agents, background
    /// tasks and a running compaction. For after [`Chat::skip_history`].
    pub fn current_state(&mut self) -> Vec<Update> {
        let mut updates = Vec::new();
        self.told.present(&self.state, &mut updates);
        updates
    }

    /// Announces a prompt this connection is about to send, so that its echo is recognized. The
    /// echo's `own_prompt` is the request id.
    pub fn expect_prompt(&mut self, client_message_id: &str, request_id: &str) {
        self.state.expect_prompt(client_message_id, request_id);
    }

    /// The names of MCP servers that the client lends, for the titles of their calls.
    pub fn set_lent_servers<'a>(&mut self, names: impl Iterator<Item = &'a str>) {
        self.state.lent = names.map(tools::lent_server).collect();
    }

    /// The model's context window, which the engine does not report in the chat.
    pub fn set_context_window(&mut self, tokens: Option<u64>) -> Vec<Update> {
        self.state.set_window(tokens);
        self.tell(Effects {
            status: true,
            ..Effects::default()
        })
        .updates
    }
}

/// What goes first when there is too much output.
#[derive(Clone, Copy)]
enum Forget {
    /// All but the end of what the client has.
    Shown,
    /// All but the end of the rest.
    Untold,
    /// The end, too, of commands that are over.
    Over,
}

/// Forgets output of commands until these chats together keep no more than `limit`. Only the end of
/// what is still running, and of what the client has not got, is kept beyond that.
pub fn limit_output(chats: &mut [&mut Chat], limit: usize) {
    let kept: usize = chats.iter().map(|chat| chat.kept_output()).sum();
    let mut excess = kept.saturating_sub(limit);
    for step in [Forget::Shown, Forget::Untold, Forget::Over] {
        for chat in chats.iter_mut() {
            if excess == 0 {
                return;
            }
            excess = excess.saturating_sub(chat.forget_output(step, excess));
        }
    }
}
