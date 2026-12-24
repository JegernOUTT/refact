//! What a client knows of a chat, kept while the client is away.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::super::state::{AgentRow, Body, FailureRow, State};
use super::{
    Call, Role, Sent, SessionInfo, Shown, Terminal, TerminalEvent, TerminalUpdate, Told,
    ToolStatus, ToolUpdate, Update,
};
use crate::update::FailureState;

/// More than one, because an unfinished answer can disappear.
const MESSAGES: usize = 16;

/// Ids, sizes and digests. What was said stays in the chat.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Seen {
    /// The latest messages of any kind, oldest first. Empty when the chat was.
    pub messages: Vec<String>,
    /// The last of them, if it was an answer: more of it may have come.
    pub answer: Option<SeenAnswer>,
    /// Calls that had not ended.
    pub open_calls: BTreeSet<String>,
    /// Calls that had ended, if the same answer or script can have made more.
    pub ended_calls: Vec<String>,
    /// Commands whose end the client did not hear of, by call. They can outlive it.
    pub commands: BTreeMap<String, SeenCommand>,
    /// Failures that a retry was to make good, with the latest revision.
    pub retries: BTreeMap<String, u32>,
    /// The client shows a goal, or a list of tasks.
    pub goal: bool,
    pub plan: bool,
    /// Prompts of the client that were not in the conversation yet.
    pub prompts: Vec<String>,
    /// Child agents that were at work, by session.
    pub children: BTreeMap<String, Seen>,
    /// The plan of a goal that the client shows, by id.
    pub goal_plan: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SeenCommand {
    pub process: String,
    #[serde(flatten)]
    pub shown: Shown,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SeenAnswer {
    /// The model was still writing it.
    pub unfinished: bool,
    pub text: Extent,
    pub thought: Extent,
    pub media: usize,
    pub sources: bool,
}

/// The beginning of a text.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Extent {
    pub bytes: usize,
    pub sha256: String,
}

fn hex(digest: &[u8]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

impl Extent {
    fn of(sent: &Sent) -> Self {
        Self {
            bytes: sent.bytes,
            sha256: hex(&sent.digest.clone().finalize()),
        }
    }

    /// The part of the text that the client has. `None` when it has something else.
    fn part<'a>(&self, truth: &'a str) -> Option<&'a str> {
        let part = truth.get(..self.bytes)?;
        (self.bytes == 0 || hex(&Sha256::digest(part)) == self.sha256).then_some(part)
    }
}

impl Told {
    pub fn seen(&self, state: &State) -> Seen {
        let from = state.rows.len().saturating_sub(MESSAGES);
        // As far as the client was told, or because its script goes on.
        let runs = |id: &str| {
            let told = self.calls.get(id).and_then(|told| told.status);
            let script = state.calls.get(id).and_then(|call| call.script.as_ref());
            matches!(told, Some(ToolStatus::Pending | ToolStatus::InProgress))
                || script.is_some_and(|script| script.runs())
        };
        let open = self.calls.keys().filter(|id| runs(id));
        let open_calls: BTreeSet<_> = open.cloned().collect();
        let mut ended_calls: Vec<String> = Vec::new();
        let mut may_grow = Vec::new();
        let mut answer = None;
        if let Some((id, Body::Agent(agent))) = state.rows.last().map(|row| (&row.id, &row.body)) {
            may_grow.extend(&agent.calls);
            let told = self.messages.get(id);
            answer = Some(SeenAnswer {
                unfinished: state.is_draft(id),
                text: told.map_or_else(Extent::default, |told| Extent::of(&told.text)),
                thought: told.map_or_else(Extent::default, |told| Extent::of(&told.thought)),
                media: told.map_or(0, |told| told.media),
                sources: told.is_some_and(|told| told.sources),
            });
        }
        let scripts = open_calls.iter().filter_map(|id| state.calls.get(id));
        may_grow.extend(scripts.flat_map(|call| &call.nested_calls));
        for id in may_grow {
            if self.calls.contains_key(id) && !runs(id) && !ended_calls.contains(id) {
                ended_calls.push(id.clone());
            }
        }
        let commands = self.terminals.iter().filter(|(_, told)| !told.exited);
        let commands = commands.filter_map(|(id, told)| {
            let command = SeenCommand {
                process: state.process_of(id)?.clone(),
                shown: told.shown,
            };
            Some((id.clone(), command))
        });
        let retries = self.failures.iter();
        let retries = retries.filter(|(_, (_, told))| told.state == FailureState::Retrying);
        Seen {
            messages: state.rows[from..]
                .iter()
                .map(|row| row.id.clone())
                .collect(),
            answer,
            open_calls,
            ended_calls,
            commands: commands.collect(),
            retries: retries
                .map(|(id, (revision, _))| (id.clone(), *revision))
                .collect(),
            goal: self.goal.is_some(),
            plan: !self.plan.is_empty(),
            prompts: state.missing_prompts(),
            children: BTreeMap::new(),
            goal_plan: self.goal_plan.as_ref().map(|(id, _)| id.clone()),
        }
    }

    /// Tells what happened since. False when a part of it cannot be told, because the client has
    /// something that is no longer in the chat.
    pub fn tell_since(&mut self, state: &State, seen: &Seen, out: &mut Vec<Update>) -> bool {
        let plan = state.goal_plan.as_ref().map(|(id, _)| id);
        if let Some(gone) = seen.goal_plan.as_ref().filter(|id| Some(*id) != plan) {
            out.push(Update::GoalPlan {
                id: gone.clone(),
                text: None,
            });
        }
        *self = Self::default();
        // What there is now is told apart from this.
        if seen.plan && state.plan.is_empty() {
            out.push(Update::Plan(Vec::new()));
        }
        if seen.goal && state.view.goal.is_none() {
            out.push(Update::Info(SessionInfo {
                goal: Some(None),
                ..SessionInfo::default()
            }));
        }
        for id in seen.commands.keys().filter(|id| state.is_gone(id)) {
            out.push(Update::Terminal(TerminalUpdate {
                tool_id: id.clone(),
                terminal_id: id.clone(),
                event: TerminalEvent::Exited {
                    code: None,
                    signal: None,
                },
            }));
        }
        for id in seen.open_calls.iter().filter(|id| state.is_gone(id)) {
            out.push(Update::Tool(ToolUpdate {
                id: id.clone(),
                status: Some(state.end_of_gone(id)),
                ..ToolUpdate::default()
            }));
        }
        if seen.messages.is_empty() {
            // Scripts and commands outlive the messages that a user takes back.
            self.recall_open(state, seen);
            self.tell_open(state, seen, out);
            for row in &state.rows {
                self.row(state, &row.id, true, out);
            }
            return true;
        }
        let mut known = Vec::new();
        let Some(last) = state.last_seen(seen) else {
            self.replay(state, &mut known);
            self.forget_open_calls(state);
            self.recall_open(state, seen);
            self.tell_open(state, seen, out);
            return false;
        };
        let newest = &state.rows[last];
        let gone = seen.messages.iter().rev();
        let gone = gone.take_while(|id| **id != newest.id).count();
        let unfinished = seen.answer.as_ref().is_some_and(|answer| answer.unfinished);
        // An answer that was dropped before it was finished is nothing the client misses.
        let mut whole = gone == 0 || (gone == 1 && unfinished);
        let grown = match (&seen.answer, &newest.body) {
            (Some(answer), Body::Agent(agent)) if gone == 0 => Some((answer, agent)),
            _ => None,
        };
        let complete = if grown.is_some() { last } else { last + 1 };
        for row in &state.rows[..complete] {
            self.row(state, &row.id, false, &mut known);
        }
        // The note names every command and call that the client knows to go on.
        for terminal in self.terminals.values_mut() {
            terminal.exited = true;
        }
        self.forget_open_calls(state);
        self.recall_open(state, seen);
        if let Some((answer, agent)) = grown {
            whole &= self.recall_answer(&newest.id, answer, agent);
            self.agent(state, &newest.id, agent, out);
        }
        self.tell_open(state, seen, out);
        for (id, revision) in &seen.retries {
            if let Some((_, now)) = self.failures.remove(id) {
                let told = FailureRow {
                    state: FailureState::Retrying,
                    ..now.clone()
                };
                self.failures.insert(id.clone(), (*revision, told));
                self.failure(&now, out);
            }
        }
        for row in &state.rows[last + 1..] {
            self.row(state, &row.id, true, out);
        }
        whole
    }

    pub fn open_processes(&self, state: &State) -> Vec<String> {
        let open = self.terminals.iter().filter(|(_, told)| !told.exited);
        let processes = open.filter_map(|(call, _)| state.process_of(call));
        processes.cloned().collect()
    }

    /// The calls and commands that went on when the client left are as it saw them last.
    fn recall_open(&mut self, state: &State, seen: &Seen) {
        for id in &seen.open_calls {
            self.recall(state, seen, id);
        }
        for id in &seen.ended_calls {
            self.call(state, id, &mut Vec::new());
            // It can seem to run again if a message was cut off: that of its script, or the one with
            // the script's end.
            if let Some(told) = self.calls.get_mut(id) {
                told.status = told.status.filter(|status| {
                    !matches!(status, ToolStatus::Pending | ToolStatus::InProgress)
                });
            }
            if state.terminal {
                self.terminals.entry(id.clone()).or_default();
            }
        }
        for terminal in self.terminals.values_mut() {
            terminal.exited = true;
        }
        for (id, command) in &seen.commands {
            let terminal = Terminal {
                shown: command.shown,
                exited: state.is_gone(id),
                ..Terminal::default()
            };
            self.terminals.insert(id.clone(), terminal);
            // The history may not have been read as far back as its script.
            self.calls.entry(id.clone()).or_default();
        }
    }

    fn tell_open(&mut self, state: &State, seen: &Seen, out: &mut Vec<Update>) {
        for id in &seen.open_calls {
            self.call(state, id, out);
        }
        for id in seen.commands.keys() {
            self.terminal(state, id, out);
        }
    }

    /// The client knows this call, but not what became of it, nor what else its script did.
    fn recall(&mut self, state: &State, seen: &Seen, id: &str) {
        self.calls.insert(id.to_owned(), Call::default());
        self.terminals.remove(id);
        let Some(call) = state.calls.get(id) else {
            return;
        };
        for nested in &call.nested_calls {
            if !seen.open_calls.contains(nested) {
                self.calls.remove(nested);
                self.terminals.remove(nested);
            }
        }
    }

    fn recall_answer(&mut self, id: &str, answer: &SeenAnswer, agent: &AgentRow) -> bool {
        let mut whole = true;
        let told = self.message(id);
        for (role, extent) in [
            (Role::Thought, &answer.thought),
            (Role::Agent, &answer.text),
        ] {
            let said = agent.said(role);
            let part = extent.part(said);
            whole &= part.is_some();
            // Of a text that was replaced, nothing can be told.
            told.sent(role).extend(part.unwrap_or(said));
        }
        told.media = answer.media.min(agent.media.len());
        told.sources = answer.sources;
        whole
    }
}
