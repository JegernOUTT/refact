//! The chat's state, reduced from the engine's frames.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::backend::{Closed, Frame, Workspace};
use crate::features::{Features, TerminalOutput};
use crate::ids::SessionId;
use crate::update::{
    Block, ChangedFiles, ChildAgent, Compaction, CompactionStatus, FailureCategory, FailureState,
    Goal, GoalStatus, Notice, PlanItem, Role, Severity, Task, TaskKind, TaskState, ToolStatus,
    TurnEnd, Usage,
};

use super::calls::{display, Call, Context, Outcome as CallOutcome, Script};
use super::output::Process;
use super::tools::starts_agents;
use super::translate::Seen;
use super::view::{
    Activity, ChatView, Outcome, OutcomeKind, QuestionSet, RunState, Submission, SubmissionState,
};
use super::wire::{
    self, count, flag, list, object, string, text, Message, Object, Part, Spent, ToolCall,
};
use super::{Change, Desync};

const STDOUT: usize = 16 * 1024;
/// Rows at the end of a chat whose large outputs are fetched. Those of older rows stay the
/// summaries that the engine sends.
const FULL_ROWS: usize = 64;
/// Rows fetched one by one, at most.
const FETCHES: usize = 128;
/// Prompts remembered for a client that left before they arrived.
const PROMPTS: usize = 16;

/// What an event did, for the translator and the core.
#[derive(Default)]
pub(super) struct Effects {
    pub touched: Vec<Touch>,
    pub changes: Vec<Change>,
    /// Something beside the conversation may have changed.
    pub status: bool,
    /// Messages came that nobody here has seen.
    pub incomplete: bool,
}

/// What is missing from the recorded history.
pub(super) enum Gap {
    Page { before: usize },
    Row { index: usize },
}

pub(super) enum Touch {
    Row(String),
    /// Bytes added at the end of the message.
    Text(String, usize),
    /// Bytes added at the end of the reasoning.
    Thought(String, usize),
    Call(String),
    Removed(Vec<String>),
    /// New output, or the end of a process.
    Process(String),
    Compaction(Compaction),
    Notice(Notice),
}

impl Effects {
    fn change(&mut self, change: Change) {
        if !self.changes.contains(&change) {
            self.changes.push(change);
        }
    }

    fn call(&mut self, id: &str) {
        self.touched.push(Touch::Call(id.to_owned()));
    }
}

pub(super) struct Row {
    pub id: String,
    pub body: Body,
    spent: Spent,
    deferred: bool,
    /// Asked for once already.
    fetched: bool,
}

pub(super) enum Body {
    User(UserRow),
    Agent(AgentRow),
    /// Belongs to its call.
    Result,
    Failure(FailureRow),
    Compaction(Compaction),
    Hidden,
    /// The engine left out even its role.
    Missing,
}

pub(super) struct UserRow {
    pub blocks: Vec<Block>,
    pub client_message_id: Option<String>,
}

#[derive(Default)]
pub(super) struct AgentRow {
    pub text: String,
    pub thought: String,
    pub media: Vec<Block>,
    pub calls: Vec<String>,
    /// Title and address.
    pub sources: Vec<(String, String)>,
}

#[derive(Clone, PartialEq)]
pub(super) struct FailureRow {
    pub id: String,
    pub category: FailureCategory,
    pub state: FailureState,
    pub title: String,
    pub details: Option<String>,
}

pub(super) struct State {
    pub view: ChatView,
    session: SessionId,
    project_id: String,
    project_root: PathBuf,
    pub terminal: bool,
    shows_plans: bool,
    seq: Option<u64>,
    pub rows: Vec<Row>,
    /// The absolute index of the first row.
    pub start: usize,
    pub revision: Option<String>,
    cost_before: Option<f64>,
    /// Everything but the message being written.
    settled: Spent,
    draft: Option<String>,
    pub calls: HashMap<String, Call>,
    unanswered: Vec<QuestionSet>,
    /// The engine's id of a call in a script to the client's.
    nested: HashMap<String, String>,
    pub processes: BTreeMap<String, Process>,
    /// The engine's id of a call to its process.
    owners: HashMap<String, String>,
    /// The client's own, oldest first: the client's message id and the request id.
    prompts: Vec<(String, String)>,
    /// MCP servers that the client lends, by their names in tools.
    pub lent: Vec<String>,
    pub plan: Vec<PlanItem>,
    /// The goal's plan with its id, which each goal has anew.
    pub goal_plan: Option<(String, String)>,
    agent_seq: HashMap<String, u64>,
    agent_calls: HashMap<String, String>,
    phase: Option<String>,
    /// The running compaction, or a finished one whose report has not arrived.
    compaction: Option<String>,
    compactions: HashMap<String, String>,
    window: Option<u64>,
    /// The engine works on a turn, by its own progress report.
    turn: bool,
    retrying: bool,
    unsaved: bool,
    busy: bool,
    end: Option<TurnEnd>,
}

impl AgentRow {
    pub fn said(&self, role: Role) -> &str {
        match role {
            Role::Thought => &self.thought,
            Role::Agent | Role::User => &self.text,
        }
    }
}

impl State {
    pub fn new(session: SessionId, workspace: &Workspace, features: &Features) -> Self {
        Self {
            view: ChatView {
                root: Some(workspace.project.root.clone()),
                ..ChatView::default()
            },
            session,
            project_id: workspace.project.id.clone(),
            project_root: workspace.project.root.clone(),
            terminal: features.terminal_output != TerminalOutput::None,
            shows_plans: features.plan_updates,
            seq: None,
            rows: Vec::new(),
            start: 0,
            revision: None,
            cost_before: None,
            settled: Spent::default(),
            draft: None,
            calls: HashMap::new(),
            unanswered: Vec::new(),
            nested: HashMap::new(),
            processes: BTreeMap::new(),
            owners: HashMap::new(),
            prompts: Vec::new(),
            lent: Vec::new(),
            plan: Vec::new(),
            goal_plan: None,
            agent_seq: HashMap::new(),
            agent_calls: HashMap::new(),
            phase: None,
            compaction: None,
            compactions: HashMap::new(),
            window: None,
            turn: false,
            retrying: false,
            unsaved: false,
            busy: false,
            end: None,
        }
    }

    pub fn apply(&mut self, frame: Frame, fx: &mut Effects) -> Result<(), Desync> {
        let result = match frame {
            Frame::Snapshot(state) => self.snapshot(state, fx),
            Frame::Delta(event) => self.delta(event, fx),
            Frame::Stale(_) | Frame::Closed(Closed::NotFound | Closed::Ended(_)) => {
                self.view.current = false;
                fx.change(Change::Run);
                Ok(())
            }
        };
        if result.is_err() {
            self.view.current = false;
        }
        self.sort_questions(fx);
        if fx.status {
            self.track_turn();
        }
        result
    }

    fn delta(&mut self, event: Value, fx: &mut Effects) -> Result<(), Desync> {
        if text(&event, "type") == "snapshot" {
            return self.snapshot(event, fx);
        }
        if !self.view.current {
            return Ok(());
        }
        if let Some(seq) = seq(&event) {
            match self.seq {
                Some(last) if seq <= last => return Ok(()),
                Some(last) if seq != last + 1 => {
                    return Err(Desync(format!("event {seq} came after {last}")))
                }
                _ => self.seq = Some(seq),
            }
        }
        self.event(event, fx)
    }

    fn event(&mut self, mut event: Value, fx: &mut Effects) -> Result<(), Desync> {
        let kind = text(&event, "type").to_owned();
        if let Some(revision) = string(&event, "history_revision") {
            self.revision = Some(revision);
        }
        fx.status = kind != "stream_delta";
        match kind.as_str() {
            "stream_delta" => self.stream(&event, fx),
            "stream_started" => {
                self.draft(text(&event, "message_id"));
                self.run(RunState::Generating, fx);
            }
            "stream_finished" => {
                let broken = text(&event, "finish_reason") == "interrupted";
                self.stream_finished(text(&event, "message_id"), broken, fx);
            }
            "message_added" => {
                let index = count(&event, "index").map(|index| index as usize);
                self.message_added(Message::read(event["message"].take()), index, fx);
            }
            "message_updated" => {
                let index = count(&event, "index").map(|index| index as usize);
                let mut message = Message::read(event["message"].take());
                if message.id.is_empty() {
                    message.id = text(&event, "message_id").to_owned();
                }
                if let Some(row) = self.locate(&message.id, index) {
                    self.replace(row, message, fx);
                }
            }
            "message_removed" => {
                let index = count(&event, "index").map(|index| index as usize);
                self.message_removed(text(&event, "message_id"), index, fx);
            }
            "messages_truncated" => self.truncated(&event, fx)?,
            "runtime_updated" => self.runtime(&event, fx),
            "thread_updated" => self.thread_updated(event, fx),
            "pause_required" => {
                self.pause(wire::pause(&event, "reasons"), fx);
                self.run(RunState::Paused, fx);
            }
            "pause_cleared" => self.pause(None, fx),
            "python_approval_requested" => {
                if let Some(request) = wire::script_approval(&event["request"]) {
                    let approvals = &mut self.view.script_approvals;
                    approvals.retain(|known| known.request_id != request.request_id);
                    approvals.push(request);
                    self.approvals_changed(fx);
                }
            }
            "python_approval_resolved" => {
                let id = text(&event, "request_id");
                self.touch_asked(fx);
                self.view
                    .script_approvals
                    .retain(|known| known.request_id != id);
                fx.change(Change::ScriptApprovals);
            }
            "python_run_update" => self.script_updated(&event, fx),
            "background_agent_updated" => self.agent(&event["agent"], fx),
            "exec_process_spawned" => self.process_spawned(&event["process"], fx),
            "process_completed" => {
                if let Some(process) = self.processes.get_mut(text(&event, "process_id")) {
                    process.ended(&event);
                }
            }
            "queue_updated" => self.view.queue = wire::queue(&event),
            "recovery_updated" => self.recovery(&event["recovery"]),
            "turn_progress_updated" => self.turn = in_progress(&event["turn_progress"]),
            "send_event" => self.send_event(&event["event"], fx),
            "ack" => fx.change(Change::Ack {
                request_id: text(&event, "client_request_id").to_owned(),
                accepted: flag(&event, "accepted"),
                result: event["result"].take(),
            }),
            _ => fx.status = false,
        }
        Ok(())
    }

    // Snapshots

    fn snapshot(&mut self, mut state: Value, fx: &mut Effects) -> Result<(), Desync> {
        let (Some(Value::Array(messages)), Some(Value::Object(thread))) = (
            state.get_mut("messages").map(Value::take),
            state.get_mut("thread").map(Value::take),
        ) else {
            return Err(Desync("the snapshot has no conversation".into()));
        };
        self.seq = seq(&state);
        self.settings(thread, &state, fx);
        self.window_changed(messages, &state, fx);

        let runtime = state["runtime"].take();
        self.runtime(&runtime, fx);
        let paused = flag(&runtime, "paused");
        self.pause(
            wire::pause(&runtime, "pause_reasons").filter(|_| paused),
            fx,
        );
        self.scripts(list(&runtime, "python_runs"), fx);
        let approvals: Vec<_> = list(&runtime, "python_approvals")
            .iter()
            .filter_map(wire::script_approval)
            .collect();
        if approvals != self.view.script_approvals {
            self.touch_asked(fx);
            self.view.script_approvals = approvals;
            self.approvals_changed(fx);
        }
        self.view.queue = wire::queue(&runtime);
        self.recovery(&runtime["recovery"]);
        self.turn = in_progress(&state["turn_progress"]);

        let questions = list(&state, "pending_questions").iter();
        self.unanswered = questions.filter_map(wire::question_set).collect();
        self.goal(object(&state, "goal"), false, fx);
        self.submissions(list(&state, "submissions"), fx);
        for agent in list(&state, "background_agents") {
            self.agent(agent, fx);
        }
        if !self.view.current {
            self.view.current = true;
            fx.change(Change::Run);
        }
        fx.status = true;
        Ok(())
    }

    fn settings(&mut self, thread: Object, state: &Value, fx: &mut Effects) {
        let revision = string(state, "settings_revision");
        if thread != self.view.thread || revision != self.view.settings_revision {
            self.view.thread = thread;
            self.view.settings_revision = revision;
            self.view.root = Some(self.root());
            fx.change(Change::Settings);
        }
    }

    fn thread_updated(&mut self, event: Value, fx: &mut Effects) {
        let Value::Object(fields) = event else {
            return;
        };
        for (name, value) in fields {
            match name.as_str() {
                "type" | "seq" | "chat_id" => {}
                "settings_revision" => {
                    self.view.settings_revision = value.as_str().map(str::to_owned);
                }
                _ => {
                    self.view.thread.insert(name, value);
                }
            }
        }
        self.view.root = Some(self.root());
        fx.change(Change::Settings);
    }

    /// Where the chat's tools run.
    pub fn root(&self) -> PathBuf {
        self.view
            .thread
            .get("worktree")
            .and_then(|worktree| wire::path(worktree, "root"))
            .unwrap_or_else(|| self.project_root.clone())
    }

    /// Replaces the end of the conversation by the engine's, and finds out what left it.
    fn window_changed(&mut self, messages: Vec<Value>, state: &Value, fx: &mut Effects) {
        let history = &state["history"];
        let start = count(history, "start").unwrap_or(0) as usize;
        let revision = string(history, "revision");
        let mut old = std::mem::take(&mut self.rows);
        let old_ids: Vec<String> = old.iter().map(|row| row.id.clone()).collect();

        let same = revision.is_some() && revision == self.revision;
        // The end of the message that was being written is not known.
        let read = self.start + old.len() - usize::from(self.draft.is_some());
        let follows_on = same && start <= read;
        let older = start.checked_sub(self.start).filter(|_| follows_on);
        match older {
            Some(older) => {
                let rest = old.split_off(older);
                self.rows = std::mem::replace(&mut old, rest);
            }
            None => {
                self.start = start;
                self.cost_before = wire::spent(&history["usage_before"]).cost;
            }
        }
        self.revision = revision;
        self.draft = None;

        let mut known: HashMap<String, Row> =
            old.into_iter().map(|row| (row.id.clone(), row)).collect();
        let last = messages.len().checked_sub(1);
        let generating = text(&state["runtime"], "state") == "generating";
        let mut present = Vec::with_capacity(messages.len());
        for (position, message) in messages.into_iter().enumerate() {
            let message = self.identified(Message::read(message), start + position);
            if Some(position) == last
                && generating
                && message.role == "assistant"
                && !message.finished
            {
                self.draft = Some(message.id.clone());
            }
            let previous = known.remove(&message.id);
            present.push(message.id.clone());
            let row = self.absorb(message, previous, true, fx);
            self.rows.push(row);
        }

        // Rows before the first common one may just lie before the window.
        let first_common = || old_ids.iter().position(|id| present.contains(id));
        let from = match older {
            Some(older) => older,
            None if start == 0 || follows_on => 0,
            None => first_common().unwrap_or(old_ids.len()),
        };
        if start > 0 && !follows_on && (same || first_common().is_none()) {
            fx.incomplete = true;
            // The chat went on after them, and what became of them is between.
            let rows = old_ids.iter().filter_map(|id| known.get(id));
            let calls = rows.filter_map(|row| match &row.body {
                Body::Agent(agent) => Some(&agent.calls),
                _ => None,
            });
            for id in calls.flatten() {
                self.close(id, fx);
            }
        }
        let gone: Vec<Row> = old_ids[from..]
            .iter()
            .filter_map(|id| known.remove(id))
            .collect();
        self.forget(gone, fx);
        self.settle();
    }

    // Rows

    fn identified(&self, mut message: Message, index: usize) -> Message {
        if message.id.is_empty() {
            message.id = format!("row-{index}");
        }
        message
    }

    fn locate(&self, id: &str, index: Option<usize>) -> Option<usize> {
        self.rows.iter().rposition(|row| row.id == id).or_else(|| {
            index?.checked_sub(self.start).filter(|local| {
                self.rows
                    .get(*local)
                    .is_some_and(|row| matches!(row.body, Body::Missing))
            })
        })
    }

    fn message_added(&mut self, message: Message, index: Option<usize>, fx: &mut Effects) {
        let index = index.unwrap_or(self.start + self.rows.len());
        let message = self.identified(message, index);
        if let Some(row) = self.locate(&message.id, None) {
            self.replace(row, message, fx);
            return;
        }
        if index < self.start {
            self.start += 1;
            return;
        }
        let row = self.absorb(message, None, true, fx);
        let local = (index - self.start).min(self.rows.len());
        self.rows.insert(local, row);
        self.settle();
    }

    fn replace(&mut self, row: usize, message: Message, fx: &mut Effects) {
        if self.draft.as_deref() == Some(&message.id) {
            self.draft = None;
        }
        let previous = std::mem::replace(
            &mut self.rows[row],
            Row {
                id: String::new(),
                body: Body::Hidden,
                spent: Spent::default(),
                deferred: false,
                fetched: false,
            },
        );
        let new = self.absorb(message, Some(previous), true, fx);
        self.rows[row] = new;
        self.settle();
    }

    fn message_removed(&mut self, id: &str, index: Option<usize>, fx: &mut Effects) {
        if self.draft.as_deref() == Some(id) {
            self.draft = None;
        }
        if let Some(row) = self.locate(id, index) {
            let row = self.rows.remove(row);
            self.forget(vec![row], fx);
            self.settle();
        } else if index.is_some_and(|index| index < self.start) {
            self.start -= 1;
        }
    }

    fn truncated(&mut self, event: &Value, fx: &mut Effects) -> Result<(), Desync> {
        let Some(from) = count(event, "from_index").map(|from| from as usize) else {
            return Err(Desync(
                "the conversation was cut at an unknown place".into(),
            ));
        };
        if from < self.start {
            self.start = from;
            self.cost_before = wire::spent(&event["usage_before"]).cost;
        }
        let keep = (from - self.start).min(self.rows.len());
        let gone = if from == self.start {
            std::mem::take(&mut self.rows)
        } else {
            self.rows.split_off(keep)
        };
        self.draft = None;
        self.forget(gone, fx);
        self.settle();
        Ok(())
    }

    /// The rows left the conversation. Their open calls end with them.
    fn forget(&mut self, rows: Vec<Row>, fx: &mut Effects) {
        let mut removed = Vec::new();
        for row in rows {
            match row.body {
                Body::Agent(agent) => {
                    for id in &agent.calls {
                        self.close(id, fx);
                    }
                    removed.push(row.id);
                }
                Body::User(_) => removed.push(row.id),
                _ => {}
            }
        }
        if !removed.is_empty() {
            fx.touched.push(Touch::Removed(removed));
        }
    }

    fn close(&mut self, id: &str, fx: &mut Effects) {
        let nested = self.nested_calls(id);
        for id in nested.iter().map(String::as_str).chain([id]) {
            if let Some(call) = self.calls.get_mut(id) {
                if call.results.is_empty() && call.closed.is_none() {
                    call.closed = Some(ToolStatus::Cancelled);
                    fx.call(id);
                }
            }
        }
    }

    /// Turns a message into a row and files its calls and results. `live` unless it is an older
    /// page of the history.
    fn absorb(
        &mut self,
        message: Message,
        previous: Option<Row>,
        live: bool,
        fx: &mut Effects,
    ) -> Row {
        let had_all = previous.as_ref().is_some_and(|previous| !previous.deferred);
        let deferred = message.deferred() && !had_all;
        let id = message.id.clone();
        // Before what follows from it, so that a new message comes before its calls.
        fx.touched.push(Touch::Row(id.clone()));
        let mut spent = message.spent;
        let (body, fetched) = match previous {
            Some(previous) => {
                spent.used = spent.used.or(previous.spent.used);
                spent.cost = spent.cost.or(previous.spent.cost);
                (Some(previous.body), previous.fetched)
            }
            None => (None, false),
        };
        let role = if message.placeholder() {
            "placeholder"
        } else {
            message.role.as_str()
        };
        if let Some(Body::Agent(agent)) = &body {
            // An interrupted answer becomes private and its calls never ran.
            if message.ui_only() {
                for call in &agent.calls {
                    self.close(call, fx);
                }
            }
        }
        let body = match role {
            "placeholder" => body.unwrap_or(Body::Missing),
            "error" => Body::Failure(failure(&message)),
            "plain_text" if object(&message.extra, "error_info").is_some() => {
                Body::Failure(failure(&message))
            }
            _ if message.ui_only() => Body::Hidden,
            "user" => match body {
                Some(known @ Body::User(_)) if message.deferred() => known,
                _ => self.user(message, fx),
            },
            "assistant" => {
                let known = match body {
                    Some(Body::Agent(agent)) => agent,
                    _ => AgentRow::default(),
                };
                Body::Agent(self.answer(message, known, fx))
            }
            "tool" | "diff" | "context_file" if !message.call_id.is_empty() => {
                self.result(message, live, fx);
                Body::Result
            }
            "compression_report" => Body::Compaction(self.compacted(&message, live)),
            "event" => match wire::assignment(&message) {
                Some(task) => Body::User(UserRow {
                    blocks: vec![Block::Text(task)],
                    client_message_id: None,
                }),
                None => {
                    self.script_result(&message.extra, fx);
                    Body::Hidden
                }
            },
            _ => Body::Hidden,
        };
        Row {
            id,
            body,
            spent,
            deferred,
            fetched,
        }
    }

    fn user(&mut self, message: Message, fx: &mut Effects) -> Body {
        let text = message.text();
        if text.starts_with('{') && text.contains("ask_questions_answer") {
            if let Ok(answer) = serde_json::from_str::<Value>(&text) {
                if wire::text(&answer, "type") == "ask_questions_answer" {
                    let request = string(&message.extra, "client_message_id");
                    self.questions_answered(answer, request, fx);
                    return Body::Hidden;
                }
            }
        }
        let mut blocks: Vec<_> = message
            .parts
            .into_iter()
            .filter_map(|part| match part {
                Part::Text(text) => Some(Block::Text(text)),
                Part::Block(block) => Some(block),
                Part::File(_) => None,
            })
            .collect();
        if blocks.is_empty() && flag(&message.extra, "deferred_output") {
            blocks.push(Block::Text(
                "[This message is too large to show here. The chat in Refact has it.]".into(),
            ));
        }
        Body::User(UserRow {
            blocks,
            client_message_id: string(&message.extra, "client_message_id"),
        })
    }

    fn questions_answered(&mut self, answer: Value, by: Option<String>, fx: &mut Effects) {
        let id = text(&answer, "tool_call_id").to_owned();
        let is_meant = |set: &QuestionSet| set.tool_call_id == id;
        let mut open = self.unanswered.iter().filter(|set| is_meant(set));
        if open.any(|set| !set.is_approval()) {
            // The turn goes on. The engine says so a moment later.
            for submission in self.view.submissions.values_mut() {
                submission.waiting = None;
            }
        }
        self.unanswered.retain(|set| !is_meant(set));
        let call = self.calls.entry(id.clone()).or_default();
        call.answer = Some(answer);
        call.answered_by = by;
        fx.call(&id);
    }

    /// By the engine's own rule (`question_open`) a message of the user passes over what the agent
    /// asked before it. A child agent goes on waiting for its permission.
    fn sort_questions(&mut self, fx: &mut Effects) {
        let is_passed_over = |set: &QuestionSet| {
            let last = self.rows.iter().rev().find(|row| match &row.body {
                Body::User(_) | Body::Missing => true,
                Body::Agent(agent) => agent.calls.contains(&set.tool_call_id),
                _ => false,
            });
            !set.is_approval() && last.is_some_and(|row| matches!(row.body, Body::User(_)))
        };
        let sets = self.unanswered.iter().cloned();
        let (passed_over, asked) = sets.partition(is_passed_over);
        if asked != self.view.questions {
            self.view.questions = asked;
            fx.change(Change::Questions);
        }
        self.view.passed_over = passed_over;
    }

    fn answer(&mut self, message: Message, mut known: AgentRow, fx: &mut Effects) -> AgentRow {
        let deferred = message.deferred();
        let written = self.draft.as_deref() != Some(&message.id);
        let mut calls = Vec::new();
        for call in message.calls.iter().flatten() {
            calls.push(call.id.clone());
            let arguments = (!deferred).then(|| call.arguments.clone());
            self.write_call(call, arguments, written, fx);
            self.early_result(&call.id, fx);
        }
        for block in &message.server_blocks {
            if let Some(id) = self.server_call(block, fx) {
                if !calls.contains(&id) {
                    calls.push(id);
                }
            }
        }
        if deferred && !known.calls.is_empty() {
            calls = std::mem::take(&mut known.calls);
        }
        if written {
            for id in &calls {
                self.end_server_call(id, fx);
            }
        }
        for id in &known.calls {
            if !calls.contains(id) {
                self.close(id, fx);
            }
        }
        let sources = sources(&message.citations);
        let mut text = String::new();
        let mut media = Vec::new();
        let thought = message.thought;
        for part in message.parts {
            match part {
                Part::Text(part) => text.push_str(&part),
                Part::Block(block) => media.push(block),
                Part::File(_) => {}
            }
        }
        if deferred && !known.text.is_empty() {
            text = known.text;
        } else if deferred && calls.is_empty() {
            text = "[This message is too large to show here. The chat in Refact has it.]".into();
        }
        AgentRow {
            text,
            // The engine drops reasoning that it only streamed.
            thought: thought.unwrap_or(known.thought),
            media,
            calls,
            sources,
        }
    }

    fn write_call(
        &mut self,
        call: &ToolCall,
        arguments: Option<String>,
        complete: bool,
        fx: &mut Effects,
    ) {
        let known = self.calls.entry(call.id.clone()).or_default();
        let changed = known.write(&call.name, arguments, complete);
        if call.started && !known.started {
            known.started = true;
            fx.call(&call.id);
        } else if changed {
            fx.call(&call.id);
        }
    }

    fn result(&mut self, message: Message, live: bool, fx: &mut Effects) {
        let id = message.call_id.clone();
        let outcome = CallOutcome::read(message);
        if let Some(agent) = &outcome.agent {
            self.link_agent(agent, &id);
        }
        let exec = outcome.exec.clone();
        let python = outcome.python.clone();
        let result = outcome.text.clone();
        self.calls.entry(id.clone()).or_default().result(outcome);
        if let Some(run) = &python {
            for record in list(run, "calls") {
                self.record(&id, record, fx);
            }
            if !flag(run, "background") {
                self.end_script(&id, fx);
            }
        }
        self.command_result(&id, exec.as_ref(), &result, live, fx);
        fx.call(&id);
    }

    fn compacted(&mut self, message: &Message, live: bool) -> Compaction {
        let id = match self.compactions.get(&message.id) {
            Some(id) => id.clone(),
            None => {
                let running = live.then(|| self.compaction.take()).flatten();
                let id = running.unwrap_or_else(|| message.id.clone());
                self.compactions.insert(message.id.clone(), id.clone());
                id
            }
        };
        let report = &message.extra["compression_report"];
        let metrics = object(report, "metrics").unwrap_or(report);
        Compaction {
            manual: text(report, "trigger") == "manual",
            tokens_before: count(metrics, "tokens_before"),
            tokens_after: count(metrics, "tokens_after"),
            summary: Some(message.text()).filter(|text| !text.is_empty()),
            ..compaction(id, CompactionStatus::Completed)
        }
    }

    fn settle(&mut self) {
        let mut settled = Spent {
            used: None,
            cost: self.cost_before,
        };
        for row in &self.rows {
            if self.draft.as_ref() == Some(&row.id) {
                continue;
            }
            settled.used = row.spent.used.or(settled.used);
            if let Some(cost) = row.spent.cost {
                settled.cost = Some(settled.cost.unwrap_or(0.0) + cost);
            }
        }
        self.settled = settled;
    }

    // Streaming

    fn draft(&mut self, id: &str) -> Option<usize> {
        if id.is_empty() {
            return None;
        }
        self.draft = Some(id.to_owned());
        Some(self.locate(id, None).unwrap_or_else(|| {
            self.rows.push(Row {
                id: id.to_owned(),
                body: Body::Agent(AgentRow::default()),
                spent: Spent::default(),
                deferred: false,
                fetched: false,
            });
            self.rows.len() - 1
        }))
    }

    fn stream(&mut self, event: &Value, fx: &mut Effects) {
        let id = text(event, "message_id").to_owned();
        // The engine leaves an empty draft out of its snapshots, so this can be news.
        let known = self.locate(&id, None).or_else(|| self.draft(&id));
        let Some(row) = known else {
            return;
        };
        for op in list(event, "ops") {
            let Body::Agent(agent) = &mut self.rows[row].body else {
                return;
            };
            match text(op, "op") {
                "append_content" => {
                    let new = text(op, "text");
                    agent.text.push_str(new);
                    fx.touched.push(Touch::Text(id.clone(), new.len()));
                }
                "append_reasoning" => {
                    let new = text(op, "text");
                    agent.thought.push_str(new);
                    fx.touched.push(Touch::Thought(id.clone(), new.len()));
                }
                "set_reasoning" => {
                    agent.thought = text(op, "text").to_owned();
                    fx.touched.push(Touch::Row(id.clone()));
                }
                "set_tool_calls" => {
                    for call in list(op, "tool_calls").iter().filter_map(wire::tool_call) {
                        self.streamed_call(row, &call.id);
                        let arguments = Some(call.arguments.clone());
                        self.write_call(&call, arguments, false, fx);
                    }
                }
                "add_server_content_block" => {
                    if let Some(call) = self.server_call(&op["block"], fx) {
                        self.streamed_call(row, &call);
                    }
                }
                "add_citation" => agent
                    .sources
                    .extend(sources(std::slice::from_ref(&op["citation"]))),
                "set_usage" => {
                    self.rows[row].spent = wire::spent(&op["usage"]);
                    fx.status = true;
                }
                _ => {}
            }
        }
    }

    fn streamed_call(&mut self, row: usize, call: &str) {
        if let Body::Agent(agent) = &mut self.rows[row].body {
            if !agent.calls.iter().any(|known| known == call) {
                agent.calls.push(call.to_owned());
            }
        }
    }

    fn stream_finished(&mut self, id: &str, broken: bool, fx: &mut Effects) {
        if self.draft.as_deref() == Some(id) {
            self.draft = None;
        }
        let Some(row) = self.locate(id, None) else {
            return;
        };
        if let Body::Agent(agent) = &self.rows[row].body {
            for id in agent.calls.clone() {
                if broken {
                    // The engine drops the message, and never runs its calls.
                    self.close(&id, fx);
                    continue;
                }
                if self
                    .calls
                    .get_mut(&id)
                    .is_some_and(|call| call.write("", None, true))
                {
                    fx.call(&id);
                }
                self.end_server_call(&id, fx);
            }
        }
        self.settle();
    }

    // Calls that the provider ran itself

    fn server_call(&mut self, block: &Value, fx: &mut Effects) -> Option<String> {
        let kind = text(block, "type");
        if let Some(id) = string(block, "tool_use_id") {
            let result = json!({"role": "tool", "message_id": "server",
                "tool_failed": block["content"]["error_code"].is_string(),
                "content": found_pages(&block["content"])});
            let call = self.calls.get_mut(&id)?;
            call.result(CallOutcome::read(Message::read(result)));
            fx.call(&id);
            return Some(id);
        }
        let (body, name, arguments) = if kind == "server_tool_use" {
            (block, text(block, "name").to_owned(), &block["input"])
        } else {
            let body = object(block, "payload")?;
            let name = kind.strip_suffix("_call")?.to_owned();
            let arguments = object(body, "action").unwrap_or(&Value::Null);
            (body, name, arguments)
        };
        let id = string(body, "id")?;
        let call = self.calls.entry(id.clone()).or_default();
        call.server = true;
        call.started = true;
        let arguments = match arguments {
            Value::Object(_) => arguments.to_string(),
            _ => "{}".to_owned(),
        };
        call.write(&name, Some(arguments), true);
        if let Some(image) = string(body, "result").filter(|_| kind == "image_generation_call") {
            let content = json!([{"m_type": "image/png", "m_content": image}]);
            let result = json!({"role": "tool", "message_id": "server", "content": content});
            call.result(CallOutcome::read(Message::read(result)));
        }
        fx.call(&id);
        Some(id)
    }

    /// No result row follows for these calls: they are over with their message.
    fn end_server_call(&mut self, id: &str, fx: &mut Effects) {
        let Some(call) = self.calls.get_mut(id) else {
            return;
        };
        if call.server && call.results.is_empty() {
            let result = json!({"role": "tool", "message_id": "server"});
            call.result(CallOutcome::read(Message::read(result)));
            fx.call(id);
        }
    }

    // Scripts

    fn script(&mut self, id: &str, run: &str) -> &mut Script {
        let script = self
            .calls
            .entry(id.to_owned())
            .or_default()
            .script
            .get_or_insert_with(Script::default);
        if script.run != run {
            *script = Script {
                run: run.to_owned(),
                ..Script::default()
            };
        }
        script
    }

    fn script_updated(&mut self, event: &Value, fx: &mut Effects) {
        let id = text(event, "tool_call_id").to_owned();
        let update = &event["update"];
        let script = self.script(&id, text(event, "run_id"));
        match text(update, "kind") {
            "started" => {
                script.background = flag(update, "background");
                script.state = Some(TaskState::Running);
            }
            "stdout" => script.print(text(update, "text"), STDOUT),
            "detached" => script.background = true,
            "display" => {
                let shown = &update["display"];
                script
                    .displays
                    .insert(count(shown, "index").unwrap_or(0), display(shown));
            }
            "finished" => {
                script.state = Some(script_end(update));
                if script.background {
                    self.close_calls_of(&id, fx);
                }
            }
            "call_started" | "call_finished" => {
                self.record(&id, &update["record"], fx);
                return;
            }
            _ => return,
        }
        if let Some(call) = self.calls.get_mut(&id) {
            call.started = true;
        }
        fx.call(&id);
    }

    /// The result of a script in the background has a row of its own.
    fn script_result(&mut self, extra: &Value, fx: &mut Effects) {
        let job = object(extra, "tool_job_result");
        let call = job.and_then(|job| string(job, "tool_call_id"));
        if let (Some(call), Some(run)) = (call, object(extra, "python")) {
            let script = self.script(&call, text(run, "run_id"));
            script.background = true;
            script.state = Some(script_end(run));
            for record in list(run, "calls") {
                self.record(&call, record, fx);
            }
            self.close_calls_of(&call, fx);
        }
    }

    fn scripts(&mut self, runs: &[Value], fx: &mut Effects) {
        for run in runs {
            let id = text(run, "tool_call_id").to_owned();
            let script = self.script(&id, text(run, "run_id"));
            script.background = text(run, "status") == "background";
            script.state = Some(TaskState::Running);
            let printed = text(run, "stdout_tail");
            if printed.len() > script.stdout.len() {
                script.stdout = printed.to_owned();
            }
            for shown in list(run, "displays") {
                script
                    .displays
                    .insert(count(shown, "index").unwrap_or(0), display(shown));
            }
            if let Some(call) = self.calls.get_mut(&id) {
                call.started = true;
            }
            fx.call(&id);
            for record in list(run, "calls") {
                self.record(&id, record, fx);
                let call = format!("{id}/{}", text(record, "call_id"));
                let call = self.calls.get_mut(&call);
                if let Some(call) = call.filter(|_| text(record, "status") == "running") {
                    // Messages may be missing, but this is not over.
                    call.closed = None;
                }
            }
        }
        let over: Vec<_> = self
            .calls
            .iter()
            .filter(|(id, call)| {
                call.script.as_ref().is_some_and(Script::runs)
                    && !runs.iter().any(|run| text(run, "tool_call_id") == **id)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in over {
            self.end_script(&id, fx);
        }
    }

    /// It is gone, and nobody said how it ended.
    fn end_script(&mut self, id: &str, fx: &mut Effects) {
        let script = self.calls.get_mut(id).and_then(|call| call.script.as_mut());
        if let Some(script) = script.filter(|script| script.runs()) {
            script.state = Some(TaskState::Stopped);
        }
        self.close_calls_of(id, fx);
    }

    fn close_calls_of(&mut self, id: &str, fx: &mut Effects) {
        let end = self.calls.get(id).map(Call::end_of_unrecorded);
        for id in self.nested_calls(id) {
            if let Some(call) = self.calls.get_mut(&id).filter(|call| call.runs()) {
                call.closed = end;
                fx.call(&id);
            }
        }
        fx.call(id);
    }

    fn nested_calls(&self, id: &str) -> Vec<String> {
        let call = self.calls.get(id);
        call.map_or_else(Vec::new, |call| call.nested_calls.clone())
    }

    fn record(&mut self, parent: &str, record: &Value, fx: &mut Effects) {
        let Some(engine_id) = string(record, "call_id") else {
            return;
        };
        let id = format!("{parent}/{engine_id}");
        let call = self.calls.entry(id.clone()).or_default();
        // Updates and results repeat each other in any order.
        if call.ended() && text(record, "status") == "running" {
            return;
        }
        call.record(parent, record);
        if let Some(agent) = call.results.iter().find_map(|result| result.agent.clone()) {
            self.link_agent(&agent, &id);
        }
        if let Some(call) = self.calls.get_mut(parent) {
            if !call.nested_calls.contains(&id) {
                call.nested_calls.push(id.clone());
            }
        }
        self.nested.insert(engine_id.clone(), id.clone());
        // Its process can have been announced first.
        if let Some(process) = self.owners.remove(&engine_id) {
            self.calls.remove(&engine_id);
            if let Some(process) = self.processes.get_mut(&process) {
                process.call = None;
            }
            self.attach(&engine_id, &process, fx);
        }
        fx.call(&id);
    }

    // Commands

    fn process_spawned(&mut self, process: &Value, fx: &mut Effects) {
        let Some(id) = string(process, "processId") else {
            return;
        };
        let spawned = Process::spawned(process);
        let owner = string(process, "toolCallId")
            .or_else(|| self.only_call_without_process(&spawned.command));
        fx.change(Change::Process {
            process_id: id.clone(),
            tool_call_id: owner.clone(),
        });
        self.processes.entry(id.clone()).or_insert(spawned);
        if let Some(owner) = owner {
            self.attach(&owner, &id, fx);
        }
    }

    /// Older engines do not say which call started a process. Guess only when there is one.
    fn only_call_without_process(&self, purpose: &str) -> Option<String> {
        let open: Vec<_> = self
            .calls
            .iter()
            .filter(|(id, call)| {
                call.has_process() && call.started && call.runs() && self.process_of(id).is_none()
            })
            .collect();
        let named: Vec<_> = open
            .iter()
            .filter(|(_, call)| call.arg("description") == Some(purpose))
            .collect();
        match (named.as_slice(), open.as_slice()) {
            ([(id, _)], _) | ([], [(id, _)]) => Some((*id).clone()),
            _ => None,
        }
    }

    fn attach(&mut self, owner: &str, process: &str, fx: &mut Effects) {
        let owner = self
            .nested
            .get(owner)
            .cloned()
            .unwrap_or_else(|| owner.to_owned());
        let taken = self
            .processes
            .get(process)
            .is_some_and(|process| process.call.is_some());
        if taken || self.owners.contains_key(&owner) {
            return;
        }
        self.owners.insert(owner.clone(), process.to_owned());
        let call = self.calls.entry(owner.clone()).or_default();
        call.started = true;
        let (command, folder) = (
            call.arg("command").map(str::to_owned),
            call.arg("workdir").map(PathBuf::from),
        );
        let root = self.root();
        if let Some(process) = self.processes.get_mut(process) {
            if let Some(command) = command {
                process.command = command;
            }
            if process.cwd.is_none() {
                process.cwd = Some(folder.map_or(root.clone(), |folder| root.join(folder)));
            }
            process.call = Some(owner.clone());
        }
        fx.call(&owner);
    }

    pub fn process_of(&self, call: &str) -> Option<&String> {
        self.owners.get(call)
    }

    /// A process that a returning client knows of. The history names only those whose call returned.
    /// False when the call is not here.
    pub fn recall_process(&mut self, id: &str, call: &str) -> bool {
        let Some(known) = self.calls.get(call) else {
            return false;
        };
        let process = Process::recalled(known.runs());
        self.processes.entry(id.to_owned()).or_insert(process);
        self.attach(call, id, &mut Effects::default());
        true
    }

    fn command_result(
        &mut self,
        id: &str,
        exec: Option<&Value>,
        result: &str,
        live: bool,
        fx: &mut Effects,
    ) {
        // Other tools report processes that belong to an earlier call.
        let has_process = self.calls.get(id).is_some_and(Call::has_process);
        let Some(exec) = exec.filter(|_| has_process) else {
            return;
        };
        let Some(process_id) = string(exec, "process_id") else {
            return;
        };
        if !self.processes.contains_key(&process_id) {
            let process = Process::recorded(exec);
            // It may have ended since, which only the process itself tells.
            if process.may_run(exec) && live {
                fx.change(Change::Process {
                    process_id: process_id.clone(),
                    tool_call_id: Some(id.to_owned()),
                });
            }
            self.processes.insert(process_id.clone(), process);
        }
        self.attach(id, &process_id, fx);
        if let Some(process) = self.processes.get_mut(&process_id) {
            process.settle(exec, result);
            fx.touched.push(Touch::Process(process_id));
        }
    }

    /// The page of the history that was read before this one can begin with the result of the call.
    fn early_result(&mut self, id: &str, fx: &mut Effects) {
        let call = self.calls.get(id).filter(|_| !self.owners.contains_key(id));
        let result = call.and_then(|call| Some((call.exec()?.clone(), call.text())));
        if let Some((exec, result)) = result {
            self.command_result(id, Some(&exec), &result, false, fx);
        }
    }

    pub fn apply_process(&mut self, id: &str, frame: Frame, fx: &mut Effects) {
        let Some(process) = self.processes.get_mut(id) else {
            return;
        };
        let was = process.state();
        process.apply(frame);
        fx.status = was != process.state();
        fx.touched.push(Touch::Process(id.to_owned()));
        if fx.status {
            self.track_turn();
        }
    }

    // Runtime

    fn run(&mut self, run: RunState, fx: &mut Effects) {
        if run != self.view.run {
            self.view.run = run;
            fx.change(Change::Run);
        }
    }

    fn runtime(&mut self, runtime: &Value, fx: &mut Effects) {
        if let Some(state) = string(runtime, "state") {
            self.run(wire::run_state(&state), fx);
        }
        let error = string(runtime, "error");
        if (error.is_some() || self.view.run != RunState::Error) && error != self.view.error {
            self.view.error = error;
            fx.change(Change::Run);
        }
        if let (Some(pause), Some(id)) = (&mut self.view.pause, string(runtime, "pause_id")) {
            if pause.id.as_ref() != Some(&id) {
                pause.id = Some(id);
                fx.change(Change::Pause);
            }
        }
        self.compaction_phase(runtime, fx);
        if let Some(projection) = object(runtime, "goal_projection") {
            self.goal(object(projection, "goal"), true, fx);
        }
        let status = string(runtime, "goal_status");
        if let (Some(mut goal), Some(status)) = (self.view.goal.clone(), status) {
            if let Some(status) = wire::goal_status(&status, flag(runtime, "goal_active")) {
                goal.status = status;
            }
            if let Some(turns) = count(runtime, "goal_turns_used") {
                goal.iterations = turns as u32;
            }
            goal.tokens_used = count(runtime, "goal_tokens_used").or(goal.tokens_used);
            self.goal_is(Some(goal), true, fx);
        }
    }

    fn compaction_phase(&mut self, runtime: &Value, fx: &mut Effects) {
        let phase = string(runtime, "compression_phase");
        if phase == self.phase {
            return;
        }
        let before = std::mem::replace(&mut self.phase, phase);
        self.count_compactions(before.as_deref());
        let (status, error) = match self.phase.as_deref() {
            Some("running") => {
                self.compaction = Some(format!("compaction-{}", self.seq.unwrap_or(0)));
                (CompactionStatus::Running, None)
            }
            Some("applied") => (CompactionStatus::Completed, None),
            // `checking` decides whether to compact and is nothing to show.
            _ if before.as_deref() != Some("running") => return,
            _ => (
                CompactionStatus::Failed,
                Some(not_compacted(text(runtime, "compression_reason")).to_owned()),
            ),
        };
        // Absent when the report was there first.
        let Some(id) = self.compaction.clone() else {
            return;
        };
        if status == CompactionStatus::Failed {
            self.compaction = None;
        }
        fx.touched.push(Touch::Compaction(Compaction {
            error,
            ..compaction(id, status)
        }));
    }

    fn count_compactions(&mut self, before: Option<&str>) {
        let phase = self.phase.as_deref();
        let is_at_work = |phase| matches!(phase, Some("checking" | "running"));
        let compactions = &mut self.view.compactions;
        compactions.running = phase == Some("running");
        // After a gap only the end may be left to see.
        if !is_at_work(phase) && (is_at_work(before) || phase.is_some()) {
            compactions.ended += 1;
            let has_report = before == Some("running") && self.compaction.is_none();
            compactions.worked = phase == Some("applied") || has_report;
        }
    }

    fn pause(&mut self, pause: Option<super::view::Pause>, fx: &mut Effects) {
        if pause == self.view.pause {
            return;
        }
        self.touch_asked(fx);
        self.view.pause = pause;
        self.touch_asked(fx);
        fx.change(Change::Pause);
    }

    fn approvals_changed(&mut self, fx: &mut Effects) {
        // They show more of the arguments than the records of the calls.
        for approval in &self.view.script_approvals {
            let id = self.nested.get(&approval.call_id);
            if let Some(call) = id.and_then(|id| self.calls.get_mut(id)) {
                call.describe(approval.args_preview.clone());
            }
        }
        self.touch_asked(fx);
        fx.change(Change::ScriptApprovals);
    }

    /// Reports the calls that wait for a permission, which are not running meanwhile.
    fn touch_asked(&self, fx: &mut Effects) {
        for reason in self.view.pause.iter().flat_map(|pause| &pause.reasons) {
            if self.calls.contains_key(&reason.tool_call_id) {
                fx.call(&reason.tool_call_id);
            }
        }
        for approval in &self.view.script_approvals {
            if let Some(id) = self.nested.get(&approval.call_id) {
                fx.call(id);
            }
        }
    }

    fn asked(&self, id: &str) -> bool {
        let paused = self.view.pause.iter().flat_map(|pause| &pause.reasons);
        paused.into_iter().any(|reason| reason.tool_call_id == id)
            || self
                .view
                .script_approvals
                .iter()
                .any(|approval| self.nested.get(&approval.call_id).is_some_and(|c| c == id))
    }

    fn recovery(&mut self, recovery: &Value) {
        self.retrying = matches!(text(recovery, "state"), "waiting" | "attempting");
    }

    /// `live` when the goal changes at this moment.
    fn goal(&mut self, value: Option<&Value>, live: bool, fx: &mut Effects) {
        let status =
            value.and_then(|goal| wire::goal_status(text(goal, "status"), flag(goal, "active")));
        let (Some(value), Some(status)) = (value, status) else {
            self.plan = Vec::new();
            self.goal_plan = None;
            self.goal_is(None, live, fx);
            return;
        };
        let (budget, progress) = (&value["budget"], &value["progress"]);
        let goal = Goal {
            objective: text(value, "content").to_owned(),
            status,
            iterations: count(progress, "turns_used").unwrap_or(0) as u32,
            last_reason: wire::goal_reason(value, self.plans_first()),
            created_at_ms: count(progress, "started_at_ms").filter(|at| *at > 0),
            tokens_used: count(progress, "tokens_used"),
            token_budget: count(budget, "max_tokens")
                .filter(|limit| *limit > 0 && flag(budget, "supervised")),
            seconds_used: None,
        };
        self.plan = list(value, "tasks").iter().map(wire::plan_item).collect();
        self.goal_plan = object(value, "plan")
            .and_then(|plan| string(plan, "content"))
            .map(|text| {
                let version = count(value, "version").unwrap_or(0);
                (format!("goal-{version}"), text)
            });
        self.goal_is(Some(goal), live, fx);
    }

    fn goal_is(&mut self, mut goal: Option<Goal>, live: bool, fx: &mut Effects) {
        if let (Some(goal), Some(before)) = (&mut goal, &self.view.goal) {
            let started = goal
                .created_at_ms
                .filter(|_| goal.created_at_ms == before.created_at_ms);
            goal.seconds_used = match (started, goal.status, before.status) {
                (None, ..) | (_, GoalStatus::Active, _) => None,
                (Some(started), _, GoalStatus::Active) if live => seconds_since(started),
                (_, _, GoalStatus::Active) => None,
                _ => before.seconds_used,
            };
        }
        if goal != self.view.goal {
            self.view.goal = goal;
            fx.change(Change::Goal);
        }
    }

    /// In this chat an agent plans, and the user agrees to the goal before it is pursued.
    fn plans_first(&self) -> bool {
        let thread = &self.view.thread;
        let role = thread.get("task_meta").map(|task| text(task, "role"));
        thread.get("mode").and_then(Value::as_str) == Some("plan") || role == Some("planner")
    }

    fn agent(&mut self, value: &Value, fx: &mut Effects) {
        let Some(id) = string(value, "agentId") else {
            return;
        };
        let seq = count(value, "changeSeq").unwrap_or(0);
        if self.agent_seq.get(&id).is_some_and(|known| *known > seq) {
            return;
        }
        self.agent_seq.insert(id.clone(), seq);
        let session = |key| {
            let chat = string(value, key)?;
            SessionId::new(&chat, &self.project_id).ok()
        };
        let known = self
            .view
            .agents
            .iter()
            .position(|agent| agent.agent_id == id);
        let mut status = wire::child_status(text(value, "status"));
        if text(value, "status") == "closed" {
            // Closing keeps how the agent's work ended.
            if let Some(known) = known.map(|known| &self.view.agents[known]) {
                if known.status.is_final() {
                    status = known.status;
                }
            }
        }
        if let Some(call) = string(value, "parentToolCallId") {
            let call = self.nested.get(&call).cloned().unwrap_or(call);
            self.agent_calls.insert(id.clone(), call);
        }
        let agent = ChildAgent {
            parent: session("parentChatId").unwrap_or_else(|| self.session.clone()),
            session: session("childChatId"),
            tool_id: self.agent_calls.get(&id).cloned(),
            title: wire::child_title(text(value, "title")).to_owned(),
            status,
            progress: string(value, "progress"),
            result: string(value, "resultSummary"),
            error: string(value, "error"),
            model: string(value, "model"),
            agent_id: id,
        };
        match known {
            Some(known) if self.view.agents[known] == agent => return,
            Some(known) => self.view.agents[known] = agent,
            None => self.view.agents.push(agent),
        }
        fx.change(Change::Agents);
    }

    fn link_agent(&mut self, agent: &str, call: &str) {
        // Other tools mention agents too.
        let starts = self
            .calls
            .get(call)
            .is_some_and(|call| starts_agents(&call.name));
        if !starts || self.agent_calls.contains_key(agent) {
            return;
        }
        self.agent_calls.insert(agent.to_owned(), call.to_owned());
        for known in &mut self.view.agents {
            if known.agent_id == agent {
                known.tool_id = Some(call.to_owned());
            }
        }
    }

    // Prompts

    pub fn expect_prompt(&mut self, client_message_id: &str, request_id: &str) {
        self.prompts
            .push((client_message_id.to_owned(), request_id.to_owned()));
    }

    pub fn own_prompt(&self, user: &UserRow) -> Option<String> {
        let sent = user.client_message_id.as_ref()?;
        let mut own = self.prompts.iter().rev();
        own.find(|(id, _)| id == sent)
            .map(|(_, request)| request.clone())
    }

    fn submissions(&mut self, rows: &[Value], fx: &mut Effects) {
        let mut before = std::mem::take(&mut self.view.submissions);
        for row in rows {
            let Some((id, mut submission)) = wire::submission(row) else {
                continue;
            };
            let known = before.remove(&id);
            if let Some(known) = &known {
                submission.outcome = known.outcome.clone().or(submission.outcome);
                if known.outcome.is_none() {
                    if let Some(outcome) = &submission.outcome {
                        self.ended(outcome.clone(), fx);
                    }
                }
            }
            if known.as_ref() != Some(&submission) {
                fx.change(Change::Submission(id.clone()));
            }
            self.view.submissions.insert(id, submission);
        }
        for id in before.into_keys() {
            fx.change(Change::Submission(id));
        }
    }

    fn send_event(&mut self, event: &Value, fx: &mut Effects) {
        let kind = text(event, "kind");
        match kind {
            "settings_applied" | "settings_rejected" => {
                if let Some(revision) = string(event, "current_revision") {
                    self.view.settings_revision = Some(revision);
                    fx.change(Change::Settings);
                }
                return;
            }
            "persistence" => return self.persistence(event, fx),
            _ => {}
        }
        let Some(id) = string(event, "request_id") else {
            return;
        };
        let state = match kind {
            "submission_accepted" => SubmissionState::Queued,
            "submission_preparing" => SubmissionState::Preparing,
            "submission_saved" => SubmissionState::Saved,
            "submission_dispatched" => SubmissionState::Dispatched,
            "submission_rejected" => SubmissionState::Rejected,
            "submission_cancelled" => SubmissionState::Cancelled,
            "submission_waiting" | "submission_finished" => SubmissionState::Saved,
            _ => return,
        };
        let submission = self
            .view
            .submissions
            .entry(id.clone())
            .or_insert(Submission {
                state,
                message_id: None,
                reason: None,
                waiting: None,
                joined_to: None,
                outcome: None,
            });
        match kind {
            "submission_waiting" => submission.waiting = string(event, "waiting"),
            "submission_finished" => {
                if submission.outcome.is_none() {
                    let outcome = wire::outcome(&event["outcome"]);
                    submission.waiting = None;
                    submission.outcome = Some(outcome.clone());
                    self.ended(outcome, fx);
                }
            }
            _ => {
                submission.state = state;
                submission.message_id =
                    string(event, "message_id").or(submission.message_id.take());
                submission.reason = string(event, "reason").or(submission.reason.take());
            }
        }
        fx.change(Change::Submission(id));
    }

    fn persistence(&mut self, event: &Value, fx: &mut Effects) {
        let unsaved = text(event, "state") == "error";
        if unsaved && !self.unsaved {
            fx.touched.push(Touch::Notice(Notice {
                id: "persistence".into(),
                severity: Severity::Warning,
                text: "Refact cannot save this chat to disk right now.".into(),
                link: None,
            }));
        }
        self.unsaved = unsaved;
    }

    /// The turn of a prompt is over.
    fn ended(&mut self, outcome: Outcome, fx: &mut Effects) {
        self.end = Some(turn_end(outcome));
        for (id, process) in &mut self.processes {
            process.finish();
            fx.touched.push(Touch::Process(id.clone()));
        }
    }

    // Derived state

    fn track_turn(&mut self) {
        let busy = self.works();
        if busy && !self.busy {
            self.end = None;
        }
        self.busy = busy;
    }

    fn works(&self) -> bool {
        // The engine is idle for a moment between a tool and the next answer.
        self.runs() || self.view.submissions.values().any(Submission::is_open)
    }

    /// Whether something goes on at the moment. A turn can be open without that.
    pub fn runs(&self) -> bool {
        matches!(
            self.view.run,
            RunState::Generating | RunState::ExecutingTools | RunState::WaitingIde
        ) || self.turn
            || self.retrying
            || self.phase.as_deref() == Some("running")
    }

    pub fn activity(&self) -> Activity {
        // What a child agent asks holds up the child.
        let mut questions = self.view.questions.iter();
        let asks = self.view.pause.is_some()
            || !self.view.script_approvals.is_empty()
            || questions.any(|set| !set.is_approval());
        if asks {
            return Activity::RequiresAction;
        }
        if self.busy {
            return Activity::Running;
        }
        let failed = || {
            (self.view.run == RunState::Error).then(|| TurnEnd::Failed {
                code: None,
                message: self
                    .view
                    .error
                    .clone()
                    .unwrap_or_else(|| "The turn failed".into()),
            })
        };
        Activity::Idle {
            end: self.end.clone().or_else(failed),
        }
    }

    /// Whether a call of the last turn, or of its script, is there to wait and goes on.
    pub fn waits(&self) -> bool {
        let rows = self.rows.iter().rev();
        let turn = rows.take_while(|row| !matches!(row.body, Body::User(_)));
        let mut calls = turn.filter_map(|row| match &row.body {
            Body::Agent(agent) => Some(&agent.calls),
            _ => None,
        });
        let waits = |id: &String| {
            let call = self.calls.get(id);
            call.is_some_and(|call| call.name == "wait" && call.runs())
        };
        calls.any(|calls| {
            let known = calls.iter().filter_map(|id| self.calls.get(id));
            let mut nested = known.flat_map(|call| &call.nested_calls);
            calls.iter().any(waits) || nested.any(waits)
        })
    }

    /// What tools changed after this message, or in the whole chat, and the calls that did it.
    pub fn changed_files(&self, since: Option<&str>) -> (ChangedFiles, HashSet<&str>) {
        let found = since.map(|id| self.rows.iter().position(|row| row.id == id));
        let (first, cut) = match found {
            Some(Some(row)) => (row + 1, false),
            // The message is older than what is known.
            Some(None) => (0, true),
            None => (0, self.start > 0),
        };
        let mut files = ChangedFiles {
            cut,
            ..ChangedFiles::default()
        };
        let mut calls = HashSet::new();
        let root = self.root();
        let mut open: Vec<&str> = Vec::new();
        for row in &self.rows[first..] {
            if let Body::Agent(agent) = &row.body {
                open.extend(agent.calls.iter().map(String::as_str));
            }
        }
        while let Some(id) = open.pop() {
            if let Some(call) = self.calls.get(id).filter(|_| calls.insert(id)) {
                call.changed_files(&root, &mut files);
                open.extend(call.nested_calls.iter().map(String::as_str));
            }
        }
        (files, calls)
    }

    /// The commands and scripts that went on when their call returned.
    pub fn tasks(&self) -> Vec<Task> {
        let returned = |id: &str| self.calls.get(id).filter(|call| call.returned());
        let name = |call: &Call, otherwise: &str| {
            let purpose = call.arg("description").map(str::trim);
            let purpose = purpose.filter(|purpose| !purpose.is_empty());
            purpose.unwrap_or(otherwise).to_owned()
        };
        let commands = self.processes.iter().filter_map(|(id, process)| {
            let tool = process.call.as_deref().filter(|_| !process.foreground)?;
            Some(Task {
                id: id.clone(),
                kind: TaskKind::Command,
                name: name(returned(tool)?, &process.command),
                details: Some(process.command.clone()),
                tool_id: Some(tool.to_owned()),
                state: process.state()?,
            })
        });
        let scripts = self.calls.iter().filter_map(|(id, call)| {
            let script = call.script.as_ref().filter(|script| script.background)?;
            let state = script.state?;
            // If its message was cut off, a client can still show it as running.
            let ends = call.name.is_empty() && state != TaskState::Running;
            (call.returned() || ends).then(|| Task {
                id: id.clone(),
                kind: TaskKind::Script,
                name: name(call, "Script"),
                details: None,
                tool_id: Some(id.clone()),
                state,
            })
        });
        let mut tasks: Vec<_> = commands.chain(scripts).collect();
        tasks.sort_by(|a, b| a.id.cmp(&b.id));
        tasks
    }

    /// Whether this task can still be running.
    pub fn may_run(&self, task: &str) -> bool {
        let process = self.processes.get(task);
        let script = self.calls.get(task).and_then(|call| call.script.as_ref());
        process.is_some_and(|process| process.exit.is_none()) || script.is_some_and(Script::runs)
    }

    pub fn set_window(&mut self, tokens: Option<u64>) {
        self.window = tokens;
    }

    pub fn usage(&self) -> Option<Usage> {
        let draft = self
            .rows
            .last()
            .filter(|row| self.draft.as_ref() == Some(&row.id))
            .map(|row| row.spent)
            .unwrap_or_default();
        let cap = self
            .view
            .thread
            .get("context_tokens_cap")
            .and_then(Value::as_u64)
            .filter(|cap| *cap > 0);
        Some(Usage {
            used: draft.used.or(self.settled.used)?,
            size: self.window.into_iter().chain(cap).min(),
            cost_usd: match (self.settled.cost, draft.cost) {
                (Some(settled), Some(draft)) => Some(settled + draft),
                (settled, draft) => settled.or(draft),
            },
        })
    }

    pub fn context<'a>(&'a self, id: &str, root: &'a Path) -> Context<'a> {
        Context {
            root,
            terminal: self.terminal,
            shows_plans: self.shows_plans,
            process: self
                .process_of(id)
                .and_then(|process| self.processes.get(process)),
            asked: self.asked(id),
            lent: &self.lent,
        }
    }

    pub fn row(&self, id: &str) -> Option<&Row> {
        self.rows.iter().rfind(|row| row.id == id)
    }

    pub fn is_draft(&self, id: &str) -> bool {
        self.draft.as_deref() == Some(id)
    }

    pub fn running_compaction(&self) -> Option<Compaction> {
        let id = self.compaction.clone()?;
        (self.phase.as_deref() == Some("running"))
            .then(|| compaction(id, CompactionStatus::Running))
    }

    // Older history

    pub fn is_used(&self) -> bool {
        let mut rows = self.rows.iter();
        rows.any(|row| matches!(row.body, Body::User(_) | Body::Agent(_)))
    }

    /// The latest row that a returning client knows.
    pub fn last_seen(&self, seen: &Seen) -> Option<usize> {
        self.rows
            .iter()
            .rposition(|row| seen.messages.contains(&row.id))
    }

    /// The latest prompts of this client that are not in the conversation.
    pub fn missing_prompts(&self) -> Vec<String> {
        let arrived: HashSet<_> = self
            .rows
            .iter()
            .filter_map(|row| match &row.body {
                Body::User(user) => user.client_message_id.as_ref(),
                _ => None,
            })
            .collect();
        let missing = self.prompts.iter().map(|(id, _)| id);
        let mut missing: Vec<_> = missing
            .filter(|id| !arrived.contains(id))
            .cloned()
            .collect();
        missing.drain(..missing.len().saturating_sub(PROMPTS));
        missing
    }

    fn has_call(&self, id: &str) -> bool {
        self.calls.get(id).is_some_and(|call| !call.name.is_empty())
    }

    /// The script that made this call, if it is here.
    fn script_of(&self, call: &str) -> Option<&Call> {
        let (script, _) = call.split_once('/')?;
        self.calls.get(script).filter(|_| self.has_call(script))
    }

    /// Whether a call that was there has left the chat, or the record of its script, and is not only
    /// further back than was read.
    pub fn is_gone(&self, call: &str) -> bool {
        let is_read = self.start == 0 || self.script_of(call).is_some();
        is_read && !self.has_call(call)
    }

    /// What is told of a call that is gone.
    pub fn end_of_gone(&self, call: &str) -> ToolStatus {
        let script = self.script_of(call);
        script.map_or(ToolStatus::Cancelled, Call::end_of_unrecorded)
    }

    /// Whether the calls are here that the client saw unfinished.
    fn has_calls_of(&self, seen: &Seen) -> bool {
        let mut calls = seen.open_calls.iter().chain(seen.commands.keys());
        calls.all(|id| self.has_call(id) || self.script_of(id).is_some())
    }

    /// Without `seen` the whole history counts, else only what came after it and the calls that were
    /// not over then.
    pub fn gap(&self, seen: Option<&Seen>) -> Option<Gap> {
        self.revision.as_ref()?;
        let seen = seen.filter(|seen| !seen.messages.is_empty());
        let has_all = |seen: &&Seen| self.last_seen(seen).is_some() && self.has_calls_of(seen);
        if self.start > 0 && !seen.as_ref().is_some_and(has_all) {
            return Some(Gap::Page {
                before: self.start,
            });
        }
        let first = match seen {
            // It can have left the chat.
            Some(seen) => self.last_seen(seen)?,
            None => 0,
        };
        if self.rows.iter().filter(|row| row.fetched).count() >= FETCHES {
            return None;
        }
        let recent = self.rows.len().saturating_sub(FULL_ROWS);
        self.rows
            .iter()
            .enumerate()
            .skip(first)
            .rev()
            .find(|(index, row)| {
                let said = matches!(row.body, Body::User(_) | Body::Agent(_) | Body::Missing);
                row.deferred && !row.fetched && (said || *index >= recent)
            })
            .map(|(index, _)| Gap::Row {
                index: self.start + index,
            })
    }

    pub fn prepend(&mut self, mut page: Value) -> Result<(), Desync> {
        let start = count(&page, "start").map(|start| start as usize);
        let Some(Value::Array(messages)) = page.get_mut("messages").map(Value::take) else {
            return Err(Desync("a page of the history has no messages".into()));
        };
        let start = start
            .filter(|start| start + messages.len() == self.start && !messages.is_empty())
            .ok_or_else(|| Desync("a page of the history does not fit".into()))?;
        let mut fx = Effects::default();
        let mut rows = Vec::with_capacity(messages.len() + self.rows.len());
        for (position, message) in messages.into_iter().enumerate() {
            let message = self.identified(Message::read(message), start + position);
            rows.push(self.absorb(message, None, false, &mut fx));
        }
        rows.append(&mut self.rows);
        self.rows = rows;
        self.start = start;
        self.cost_before = wire::spent(&page["usage_before"]).cost;
        self.settle();
        self.sort_questions(&mut fx);
        Ok(())
    }

    pub fn complete(&mut self, index: usize, message: Value) -> Result<(), Desync> {
        let message = self.identified(Message::read(message), index);
        let local = index.checked_sub(self.start);
        let Some(row) = local.filter(|local| *local < self.rows.len()) else {
            return Err(Desync("a message of the history does not fit".into()));
        };
        let missing = matches!(self.rows[row].body, Body::Missing);
        if message.role.is_empty() || (!missing && self.rows[row].id != message.id) {
            return Err(Desync("a message of the history does not fit".into()));
        }
        let mut fx = Effects::default();
        self.replace(row, message, &mut fx);
        self.rows[row].fetched = true;
        self.sort_questions(&mut fx);
        Ok(())
    }
}

fn seq(event: &Value) -> Option<u64> {
    match event.get("seq")? {
        Value::String(seq) => seq.parse().ok(),
        seq => seq.as_u64(),
    }
}

/// `None` when the clock was set back since.
fn seconds_since(at_ms: u64) -> Option<u64> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    Some((now.as_millis() as u64).checked_sub(at_ms)? / 1000)
}

/// From its last event or from its record.
fn script_end(run: &Value) -> TaskState {
    match text(run, "status") {
        "completed" => TaskState::Completed,
        "cancelled" => TaskState::Stopped,
        _ => TaskState::Failed,
    }
}

fn in_progress(turn: &Value) -> bool {
    !matches!(
        text(turn, "stage"),
        "" | "completed" | "failed" | "cancelled" | "blocked"
    )
}

pub(super) fn turn_end(outcome: Outcome) -> TurnEnd {
    let fallback = match outcome.kind {
        OutcomeKind::Completed | OutcomeKind::Declined => return TurnEnd::EndTurn,
        OutcomeKind::MaxTokens => return TurnEnd::MaxTokens,
        OutcomeKind::Refused => return TurnEnd::Refusal,
        OutcomeKind::Cancelled => return TurnEnd::Cancelled,
        OutcomeKind::Failed => "The turn failed",
        OutcomeKind::NotStarted => "Nothing was sent to the model",
        OutcomeKind::Unknown => "Refact could not tell how the turn ended",
    };
    TurnEnd::Failed {
        code: outcome.code,
        message: outcome.message.unwrap_or_else(|| fallback.into()),
    }
}

fn failure(message: &Message) -> FailureRow {
    let nothing = Value::Null;
    let recovery = object(&message.extra, "recovery_record").unwrap_or(&nothing);
    // The latest attempt can fail differently from the first.
    let info = object(recovery, "latest_error")
        .filter(|error| string(error, "title").is_some())
        .or_else(|| object(&message.extra, "error_info"))
        .unwrap_or(&nothing);
    let category = match text(info, "category") {
        "ProviderRateLimit" | "BillingQuota" | "ContextTooLarge" => FailureCategory::Limit,
        "AuthenticationFailed" => FailureCategory::Access,
        "InvalidRequest" | "ToolSchemaInvalid" | "ContentPolicy" | "Privacy"
        | "ModelUnavailable" => FailureCategory::Request,
        "ProviderTransient" | "StreamCorrupted" => FailureCategory::Service,
        "NetworkFailure" => FailureCategory::Connection,
        _ => FailureCategory::Unknown,
    };
    let state = match text(recovery, "state") {
        "waiting" | "attempting" => FailureState::Retrying,
        "succeeded" => FailureState::Recovered,
        _ => FailureState::Final,
    };
    let mut title = match string(info, "title") {
        Some(title) if title != "Unknown error" => title,
        _ => "The request to the model failed".to_owned(),
    };
    match state {
        FailureState::Retrying => {
            let retry = count(recovery, "retries_used").unwrap_or(0) + 1;
            match count(&recovery["policy"], "max_retries") {
                Some(limit) => {
                    title.push_str(&format!(". Retrying ({} of {limit})", retry.min(limit)));
                }
                None => title.push_str(". Retrying"),
            }
        }
        FailureState::Recovered => title.push_str(". A retry succeeded"),
        FailureState::Final => {}
    }
    // The engine has removed secrets from this text, unlike from `latest_error`.
    let report = message.text();
    let details = [string(info, "explanation"), Some(report)];
    let details = details
        .into_iter()
        .flatten()
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    FailureRow {
        id: string(&message.extra, "recovery_operation_id").unwrap_or_else(|| message.id.clone()),
        category,
        state,
        title,
        details: (!details.is_empty()).then_some(details),
    }
}

fn compaction(id: String, status: CompactionStatus) -> Compaction {
    Compaction {
        id,
        status,
        manual: false,
        tokens_before: None,
        tokens_after: None,
        summary: None,
        error: None,
    }
}

fn not_compacted(reason: &str) -> &'static str {
    match reason {
        "insufficient_savings" => "Compacting would not have saved enough",
        "no_summary_model" => "No model is available to summarize the conversation",
        "input_too_large" => "The conversation is too large to summarize",
        "source_changed" => "The conversation changed meanwhile",
        "pre_compact_denied" => "A hook refused it",
        "no_eligible_segment" => "There is nothing to summarize",
        "pending_tool_calls" => "A tool call is still running",
        _ => "The conversation was not compacted",
    }
}

fn sources(citations: &[Value]) -> Vec<(String, String)> {
    citations
        .iter()
        .filter_map(|citation| {
            let url = string(citation, "url")
                .filter(|url| url.starts_with("https://") || url.starts_with("http://"))?;
            let title = string(citation, "title").unwrap_or_else(|| url.clone());
            Some((title, url))
        })
        .collect()
}

fn found_pages(content: &Value) -> String {
    sources(content.as_array().map(Vec::as_slice).unwrap_or_default())
        .iter()
        .map(|(title, url)| format!("- [{title}]({url})\n"))
        .collect()
}
