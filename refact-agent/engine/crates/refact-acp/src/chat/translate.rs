//! What the client was told, so that it is told only what is new.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};

use sha2::{Digest, Sha256};

use crate::update::{
    Block, ChildAgent, Compaction, CompactionStatus, Failure, Goal, Location, PlanItem, Role,
    SessionInfo, TaskState, TerminalEvent, TerminalUpdate, TextDelta, ToolFacts, ToolKind,
    ToolStatus, ToolUpdate, Update, Usage, UserMessage,
};

mod seen;

pub use seen::Seen;

use super::output::{command_output, Process, Shown};
use super::state::{AgentRow, Body, FailureRow, Row, State, Touch};
use super::tools::Family;
use super::wire::count;

#[derive(Default)]
pub(super) struct Told {
    messages: HashMap<String, Message>,
    calls: HashMap<String, Call>,
    /// By call id.
    terminals: HashMap<String, Terminal>,
    failures: HashMap<String, (u32, FailureRow)>,
    compactions: HashMap<String, Compaction>,
    plan: Vec<PlanItem>,
    goal_plan: Option<(String, String)>,
    usage: Option<Usage>,
    goal: Option<Goal>,
    agents: HashMap<String, ChildAgent>,
    tasks: HashMap<String, TaskState>,
}

#[derive(Default)]
struct Message {
    text: Sent,
    thought: Sent,
    media: usize,
    sources: bool,
    /// A digest of a user message.
    user: Option<u64>,
}

#[derive(Default)]
struct Call {
    title: Option<String>,
    kind: Option<ToolKind>,
    status: Option<ToolStatus>,
    content: u64,
    locations: Option<Vec<Location>>,
    raw_input: u64,
    raw_output: u64,
    facts: Option<ToolFacts>,
}

#[derive(Default)]
struct Terminal {
    shown: Shown,
    exited: bool,
    /// Closed without a process. If one is announced after all, its output follows.
    by_record: bool,
}

/// Text that only grows, remembered by its length and digest.
#[derive(Default)]
struct Sent {
    bytes: usize,
    digest: Sha256,
}

impl Sent {
    fn extend(&mut self, text: &str) {
        self.bytes += text.len();
        self.digest.update(text);
    }

    /// What is missing from the sent text, or `None` when the text did not just grow.
    fn missing<'a>(&self, truth: &'a str) -> Option<&'a str> {
        let (sent, missing) = truth.split_at_checked(self.bytes)?;
        (self.bytes == 0 || Sha256::digest(sent) == self.digest.clone().finalize())
            .then_some(missing)
    }
}

fn digest(value: &impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

fn changed<T: PartialEq + Clone>(told: &mut Option<T>, now: Option<T>) -> Option<T> {
    if *told == now {
        return None;
    }
    told.clone_from(&now);
    now
}

fn changed_digest<T: Hash>(told: &mut u64, now: Option<T>) -> Option<T> {
    let digest = digest(&now);
    let is_new = *told != digest;
    *told = digest;
    now.filter(|_| is_new)
}

impl Told {
    /// Another number whenever the client was told that the call shows something else.
    pub fn content_of(&self, call: &str) -> Option<u64> {
        self.calls.get(call).map(|call| call.content)
    }

    /// Whether the client needs nothing more of what the command has printed so far, but its end if
    /// it has no terminal.
    pub fn has_output(&self, state: &State, process: &Process) -> bool {
        let call = process.call.as_deref();
        let told = call.and_then(|call| self.terminals.get(call));
        told.map_or(!state.terminal, |told| {
            told.exited || told.shown.next >= process.next
        })
    }

    pub fn touch(&mut self, state: &State, touch: Touch, out: &mut Vec<Update>) {
        match touch {
            Touch::Row(id) => self.row(state, &id, true, out),
            Touch::Text(id, bytes) => self.grown(state, &id, bytes, Role::Agent, out),
            Touch::Thought(id, bytes) => self.grown(state, &id, bytes, Role::Thought, out),
            Touch::Call(id) => self.call(state, &id, out),
            Touch::Process(id) => {
                let Some(process) = state.processes.get(&id) else {
                    return;
                };
                if let Some(call) = process.call.as_deref() {
                    let in_terminal = self.terminals.contains_key(call);
                    if in_terminal {
                        self.terminal(state, call, out);
                    }
                    // Output changes nothing else about a call with a terminal, but its end does.
                    if !in_terminal || !process.is_awaited() {
                        self.call(state, call, out);
                    }
                }
            }
            Touch::Removed(ids) => {
                let known = ids.into_iter().filter(|id| self.forget(id));
                removed(known.collect(), out);
            }
            Touch::Compaction(compaction) => self.compaction(compaction, out),
            Touch::Notice(notice) => out.push(Update::Notice(notice)),
        }
    }

    /// The whole conversation, as if nothing had been told.
    pub fn replay(&mut self, state: &State, out: &mut Vec<Update>) {
        *self = Self::default();
        for row in &state.rows {
            self.tell_row(state, row, false, out);
        }
        self.present(state, out);
    }

    /// Calls that go on, if only in the background, are reported in full when something happens to
    /// them, a script with all that it did: a client that skipped the history does not know them.
    pub fn forget_open_calls(&mut self, state: &State) {
        let terminals = &self.terminals;
        let goes_on = |id: &String| {
            state.calls.get(id).is_none_or(|call| call.goes_on())
                || terminals.get(id).is_some_and(|told| !told.exited)
        };
        self.calls.retain(|id, _| {
            let script = state.calls.get(id).and_then(|call| call.parent.as_ref());
            !goes_on(id) && !script.is_some_and(goes_on)
        });
        let calls = &self.calls;
        self.terminals.retain(|id, _| calls.contains_key(id));
    }

    /// Everything beside the conversation, told anew.
    pub fn present(&mut self, state: &State, out: &mut Vec<Update>) {
        self.plan.clear();
        self.goal_plan = None;
        self.usage = None;
        self.goal = None;
        self.agents.clear();
        self.tasks.clear();
        if let Some(compaction) = state.running_compaction() {
            self.compactions.remove(&compaction.id);
            self.compaction(compaction, out);
        }
        self.status(state, out);
    }

    pub fn status(&mut self, state: &State, out: &mut Vec<Update>) {
        if self.plan != state.plan {
            self.plan.clone_from(&state.plan);
            out.push(Update::Plan(state.plan.clone()));
        }
        if self.goal_plan != state.goal_plan {
            let told = std::mem::replace(&mut self.goal_plan, state.goal_plan.clone());
            let id = state.goal_plan.as_ref().map(|(id, _)| id);
            if let Some((gone, _)) = told.filter(|(told, _)| Some(told) != id) {
                out.push(Update::GoalPlan {
                    id: gone,
                    text: None,
                });
            }
            if let Some((id, text)) = state.goal_plan.clone() {
                out.push(Update::GoalPlan {
                    id,
                    text: Some(text),
                });
            }
        }
        if let Some(usage) = state.usage() {
            if self.usage.as_ref() != Some(&usage) {
                self.usage = Some(usage.clone());
                out.push(Update::Usage(usage));
            }
        }
        if self.goal != state.view.goal {
            self.goal.clone_from(&state.view.goal);
            out.push(Update::Info(SessionInfo {
                goal: Some(state.view.goal.clone()),
                ..SessionInfo::default()
            }));
        }
        for agent in &state.view.agents {
            if self.agents.get(&agent.agent_id) != Some(agent) {
                self.agents.insert(agent.agent_id.clone(), agent.clone());
                out.push(Update::Child(agent.clone()));
            }
        }
        for task in state.tasks() {
            if self.tasks.insert(task.id.clone(), task.state) != Some(task.state) {
                out.push(Update::Task(task));
            }
        }
    }

    fn row(&mut self, state: &State, id: &str, live: bool, out: &mut Vec<Update>) {
        if let Some(row) = state.row(id) {
            self.tell_row(state, row, live, out);
        }
    }

    fn tell_row(&mut self, state: &State, row: &Row, live: bool, out: &mut Vec<Update>) {
        let id = row.id.as_str();
        match &row.body {
            Body::User(user) => {
                let now = digest(&user.blocks);
                match self.messages.get_mut(id) {
                    Some(told) if told.user == Some(now) => {}
                    Some(told) => {
                        told.user = Some(now);
                        out.push(Update::Rewritten {
                            message_id: id.to_owned(),
                            role: Role::User,
                            blocks: user.blocks.clone(),
                        });
                    }
                    None => {
                        self.message(id).user = Some(now);
                        out.push(Update::UserMessage(UserMessage {
                            message_id: id.to_owned(),
                            blocks: user.blocks.clone(),
                            own_prompt: live.then(|| state.own_prompt(user)).flatten(),
                        }));
                    }
                }
            }
            Body::Agent(agent) => self.agent(state, id, agent, out),
            Body::Failure(failure) => self.failure(failure, out),
            Body::Compaction(compaction) => self.compaction(compaction.clone(), out),
            Body::Hidden | Body::Missing | Body::Result => {
                if self.forget(id) {
                    removed(vec![id.to_owned()], out);
                }
            }
        }
    }

    fn agent(&mut self, state: &State, id: &str, agent: &AgentRow, out: &mut Vec<Update>) {
        self.catch_up(id, Role::Thought, agent, out);
        self.catch_up(id, Role::Agent, agent, out);
        let told = self.messages.get(id).map_or(0, |told| told.media);
        if agent.media.len() > told {
            for block in &agent.media[told..] {
                out.push(Update::Media {
                    message_id: id.to_owned(),
                    block: block.clone(),
                });
            }
            self.message(id).media = agent.media.len();
        }
        for call in &agent.calls {
            self.call(state, call, out);
        }
        let told = self.messages.get(id).is_some_and(|told| told.sources);
        if !told && !agent.sources.is_empty() && !state.is_draft(id) {
            self.message(id).sources = true;
            // As a message of their own, Air would take them for the answer and fold the real one.
            out.push(appended(id, Role::Agent, &sources(&agent.sources)));
        }
    }

    fn message(&mut self, id: &str) -> &mut Message {
        self.messages.entry(id.to_owned()).or_default()
    }

    /// Whether the client knew the message.
    fn forget(&mut self, id: &str) -> bool {
        self.messages.remove(id).is_some()
    }

    /// The streaming path: work in proportion to the new text.
    fn grown(&mut self, state: &State, id: &str, bytes: usize, role: Role, out: &mut Vec<Update>) {
        let Some(Body::Agent(agent)) = state.row(id).map(|row| &row.body) else {
            return;
        };
        let sent = self.message(id).sent(role);
        match agent.said(role).get(sent.bytes..sent.bytes + bytes) {
            Some("") => {}
            Some(new) => {
                sent.extend(new);
                out.push(appended(id, role, new));
            }
            // Told already, together with another change of the same event.
            None => self.catch_up(id, role, agent, out),
        }
    }

    fn catch_up(&mut self, id: &str, role: Role, agent: &AgentRow, out: &mut Vec<Update>) {
        let truth = agent.said(role);
        if truth.is_empty() && !self.messages.contains_key(id) {
            return;
        }
        let told = self.message(id);
        let sent = told.sent(role);
        match sent.missing(truth) {
            Some("") => {}
            Some(new) => {
                sent.extend(new);
                out.push(appended(id, role, new));
            }
            None => {
                *sent = Sent::default();
                sent.extend(truth);
                let mut blocks = Vec::new();
                if !truth.is_empty() {
                    blocks.push(Block::Text(truth.to_owned()));
                }
                if role == Role::Agent {
                    told.media = agent.media.len();
                    blocks.extend(agent.media.iter().cloned());
                }
                out.push(Update::Rewritten {
                    message_id: id.to_owned(),
                    role,
                    blocks,
                });
            }
        }
    }

    fn call(&mut self, state: &State, id: &str, out: &mut Vec<Update>) {
        let Some(call) = state.calls.get(id).filter(|call| !call.name.is_empty()) else {
            return;
        };
        if let Some(parent) = &call.parent {
            if !self.calls.contains_key(id) && !self.calls.contains_key(parent) {
                // Reports its nested calls too.
                self.call(state, parent, out);
                if self.calls.contains_key(id) {
                    return;
                }
            }
        }
        let root = state.root();
        let mut now = call.show(id, &state.context(id, &root));
        match self.calls.get_mut(id) {
            None => {
                self.calls.insert(
                    id.to_owned(),
                    Call {
                        title: now.title.clone(),
                        kind: now.kind,
                        status: now.status,
                        content: digest(&now.content),
                        locations: now.locations.clone(),
                        raw_input: digest(&now.raw_input),
                        raw_output: digest(&now.raw_output),
                        facts: now.facts.clone(),
                    },
                );
                now.content = now.content.filter(|content| !content.is_empty());
                now.locations = now.locations.filter(|locations| !locations.is_empty());
                out.push(Update::Tool(now));
            }
            Some(told) => {
                let update = ToolUpdate {
                    title: changed(&mut told.title, now.title),
                    kind: changed(&mut told.kind, now.kind),
                    status: changed(&mut told.status, now.status),
                    content: changed_digest(&mut told.content, now.content),
                    locations: changed(&mut told.locations, now.locations),
                    raw_input: changed_digest(&mut told.raw_input, now.raw_input),
                    raw_output: changed_digest(&mut told.raw_output, now.raw_output),
                    facts: changed(&mut told.facts, now.facts),
                    ..ToolUpdate::default()
                };
                if update != ToolUpdate::default() {
                    out.push(Update::Tool(ToolUpdate {
                        id: id.to_owned(),
                        ..update
                    }));
                }
            }
        }
        self.terminal(state, id, out);
        for nested in &call.nested_calls {
            if !self.calls.contains_key(nested) {
                self.call(state, nested, out);
            }
        }
    }

    fn terminal(&mut self, state: &State, id: &str, out: &mut Vec<Update>) {
        let root = state.root();
        let context = state.context(id, &root);
        let Some(call) = state
            .calls
            .get(id)
            .filter(|call| context.terminal && call.family() == Family::Shell)
        else {
            return;
        };
        let mut tell = |event| {
            out.push(Update::Terminal(TerminalUpdate {
                tool_id: id.to_owned(),
                terminal_id: id.to_owned(),
                event,
            }))
        };
        let Some(process) = context.process else {
            // Refused, or run where nobody followed it: its result is all there is.
            let known = self.terminals.get(id);
            if call.runs() || known.is_some_and(|told| told.exited) {
                return;
            }
            if known.is_none() {
                tell(TerminalEvent::Started {
                    command: call.command().unwrap_or_default().to_owned(),
                    cwd: Some(match call.arg("workdir") {
                        Some(folder) => root.join(folder),
                        None => root.clone(),
                    }),
                });
                let output = command_output(&call.text());
                if !output.is_empty() {
                    tell(TerminalEvent::Output(output));
                }
            }
            let told = Terminal {
                exited: true,
                by_record: true,
                ..Terminal::default()
            };
            self.terminals.insert(id.to_owned(), told);
            tell(TerminalEvent::Exited {
                code: call
                    .exec()
                    .and_then(|exec| count(exec, "exit_code"))
                    .and_then(|code| i32::try_from(code).ok()),
                signal: None,
            });
            return;
        };
        let told = self.terminals.entry(id.to_owned()).or_insert_with(|| {
            tell(TerminalEvent::Started {
                command: process.command.clone(),
                cwd: process.cwd.clone(),
            });
            Terminal::default()
        });
        if std::mem::take(&mut told.by_record) {
            told.exited = false;
            tell(TerminalEvent::Output("\n".into()));
        }
        if told.exited {
            return;
        }
        let new = process.after(told.shown);
        told.shown.bytes += new.len() as u64;
        told.shown.next = told.shown.next.max(process.next);
        if !new.is_empty() {
            tell(TerminalEvent::Output(new));
        }
        if let Some(exit) = process.exit {
            told.exited = true;
            if let Some(note) = exit.note {
                tell(TerminalEvent::Output(format!("\n{note}\n")));
            }
            tell(TerminalEvent::Exited {
                code: exit.code,
                signal: None,
            });
        }
    }

    fn failure(&mut self, failure: &FailureRow, out: &mut Vec<Update>) {
        let revision = match self.failures.get(&failure.id) {
            Some((_, told)) if told == failure => return,
            Some((revision, _)) => revision + 1,
            None => 1,
        };
        self.failures
            .insert(failure.id.clone(), (revision, failure.clone()));
        out.push(Update::Failure(Failure {
            id: failure.id.clone(),
            revision,
            category: failure.category,
            state: failure.state,
            title: failure.title.clone(),
            details: failure.details.clone(),
        }));
    }

    fn compaction(&mut self, compaction: Compaction, out: &mut Vec<Update>) {
        // The report says more than the end of the phase, which can follow it.
        let known = self.compactions.get(&compaction.id).is_some_and(|told| {
            *told == compaction
                || (told.status == CompactionStatus::Completed && compaction.summary.is_none())
        });
        if !known {
            self.compactions
                .insert(compaction.id.clone(), compaction.clone());
            out.push(Update::Compaction(compaction));
        }
    }
}

impl Message {
    fn sent(&mut self, role: Role) -> &mut Sent {
        match role {
            Role::Thought => &mut self.thought,
            Role::Agent | Role::User => &mut self.text,
        }
    }
}

fn removed(message_ids: Vec<String>, out: &mut Vec<Update>) {
    if !message_ids.is_empty() {
        out.push(Update::Removed {
            message_ids,
        });
    }
}

fn appended(id: &str, role: Role, text: &str) -> Update {
    let delta = TextDelta {
        message_id: id.to_owned(),
        text: text.to_owned(),
    };
    match role {
        Role::Thought => Update::Thought(delta),
        Role::Agent | Role::User => Update::Text(delta),
    }
}

fn sources(sources: &[(String, String)]) -> String {
    let mut shown: Vec<&str> = Vec::new();
    let mut text = "\n\n**Sources**\n".to_owned();
    for (title, url) in sources {
        if !shown.contains(&url.as_str()) {
            shown.push(url);
            text.push_str(&format!("- [{title}]({url})\n"));
        }
    }
    text
}
