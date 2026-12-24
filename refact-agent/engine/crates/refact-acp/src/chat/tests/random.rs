//! Random chats. In the end, a client that came and went and one that lost the stream for a while
//! have on the screen what a client has that never left, except for messages that nobody could send
//! them. Of a chat that breaks this, the shortest beginning that does is reported.
//!
//! `SEED=1 CHATS=1500 cargo test -p refact-acp --all-features chat::tests::random`

use std::collections::{BTreeMap, BTreeSet};

use super::catch_up::{noted, read, stream};
use super::commands::{shell, shell_row};
use super::tool_calls::record;
use super::*;

/// The arguments of a call as far as they are written at first.
const HALF: &str = "{\"";

struct Dice(u64);

impl Dice {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn roll(&mut self, sides: u64) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) % sides
    }
}

struct Script {
    call: String,
    run: String,
    records: Vec<Value>,
    background: bool,
    turn: u64,
    /// The user stopped it. Its last updates come after the row that says so.
    stopped: bool,
}

struct Command {
    /// The call that shows it, by the id that the client gets.
    call: String,
    /// Its place among the calls of its script.
    record: Option<usize>,
    background: bool,
    turn: u64,
    output: Vec<String>,
    code: i64,
    killed: bool,
    over: bool,
}

/// As much of an engine as a chat needs.
struct Engine {
    dice: Dice,
    /// For ids and words.
    count: u64,
    state: &'static str,
    turn: u64,
    rows: Vec<Value>,
    draft: Option<Value>,
    /// What the last answer called and did not run yet, the next one last.
    calls: Vec<Value>,
    scripts: Vec<Script>,
    commands: BTreeMap<String, Command>,
    /// Another one whenever something else happened to the history than a new message.
    revision: u64,
    /// Messages that the user changed.
    edited: BTreeSet<String>,
    /// Scripts that went on in the background.
    detached: BTreeSet<String>,
    /// Everything comes to its end.
    closing: bool,
    events: Vec<Value>,
}

impl Engine {
    fn new(seed: u64) -> Self {
        Self {
            dice: Dice::new(seed),
            count: 0,
            state: "idle",
            turn: 0,
            rows: Vec::new(),
            draft: None,
            calls: Vec::new(),
            scripts: Vec::new(),
            commands: BTreeMap::new(),
            revision: 1,
            edited: BTreeSet::new(),
            detached: BTreeSet::new(),
            closing: false,
            events: Vec::new(),
        }
    }

    fn new_id(&mut self, kind: &str) -> String {
        self.count += 1;
        format!("{kind}{}", self.count)
    }

    fn add(&mut self, row: Value) {
        let index = self.rows.len();
        self.events
            .push(json!({"type": "message_added", "message": row, "index": index}));
        self.rows.push(row);
    }

    fn enter(&mut self, state: &'static str) {
        self.state = state;
        self.events
            .push(json!({"type": "runtime_updated", "state": state}));
    }

    /// The conversation as a new subscriber gets it.
    fn messages(&self) -> Vec<Value> {
        let begun = |draft: &&Value| {
            let parts = ["content", "reasoning_content", "tool_calls"];
            parts.iter().any(|part| !is_empty(&draft[part]))
        };
        let draft = self.draft.as_ref().filter(begun);
        self.rows.iter().chain(draft).cloned().collect()
    }

    fn running_scripts(&self) -> Value {
        let runs = self.scripts.iter().map(|script| {
            let status = if script.background {
                "background"
            } else {
                "running"
            };
            json!({"tool_call_id": script.call, "run_id": script.run, "status": status,
                "started_at_ms": 1, "calls": script.records, "stdout_tail": ""})
        });
        runs.collect()
    }

    /// What the scripts are at, by the ids that the client gets.
    fn running_calls(&self) -> Vec<String> {
        let mut found = Vec::new();
        for script in &self.scripts {
            let calls = script.records.iter();
            let running = calls.filter(|call| call["status"] == "running");
            let names = running.map(|call| call["call_id"].as_str().unwrap());
            found.extend(names.map(|name| format!("{}/{name}", script.call)));
        }
        found
    }

    fn step(&mut self) {
        if !self.closing && self.user_interferes() {
            return;
        }
        let running = self.commands.iter().filter(|(_, command)| !command.over);
        let running: Vec<_> = running.map(|(id, _)| id.clone()).collect();
        for id in running {
            self.command_goes_on(&id);
        }
        for index in (0..self.scripts.len()).rev() {
            self.script_goes_on(index);
        }
        if self.running_call().is_some() {
            return;
        }
        if let Some(draft) = self.draft.take() {
            self.write(draft);
        } else if let Some(call) = self.calls.pop() {
            self.run(&call);
        } else if self.state != "idle" {
            self.answer();
        } else if !self.closing {
            let id = self.new_id("u");
            self.add(user(&id, &id));
            self.turn += 1;
            self.answer();
        }
    }

    fn finish(&mut self) {
        self.closing = true;
        while self.state != "idle"
            || !self.scripts.is_empty()
            || self.commands.values().any(|command| !command.over)
        {
            self.step();
        }
    }

    // The user

    fn user_interferes(&mut self) -> bool {
        let is_idle = self.state == "idle";
        match self.dice.roll(24) {
            0 if !is_idle => self.interrupt(),
            1 if is_idle => self.go_back(),
            _ => return false,
        }
        true
    }

    /// The call that the answer waits for.
    fn running_call(&self) -> Option<String> {
        let mut scripts = self.scripts.iter();
        let script = scripts.find(|script| !script.background && !script.stopped);
        let mut commands = self.commands.values();
        let command = commands.find(|command| {
            !command.over && !command.killed && !command.background && command.record.is_none()
        });
        let script = script.map(|script| &script.call);
        script.or(command.map(|command| &command.call)).cloned()
    }

    fn interrupt(&mut self) {
        if let Some(draft) = self.draft.take() {
            let id = &draft["message_id"];
            self.events.extend([
                json!({"type": "stream_finished", "message_id": id, "finish_reason": "abort"}),
                json!({"type": "message_removed", "message_id": id}),
            ]);
        }
        let running = self.running_call();
        for script in self.scripts.iter_mut().filter(|script| !script.background) {
            script.stopped = true;
        }
        // Also what the turn has started in the background.
        for command in self.commands.values_mut() {
            command.killed |= !command.over && command.turn == self.turn;
        }
        self.enter("idle");
        let waiting = std::mem::take(&mut self.calls).into_iter().rev();
        let waiting = waiting.map(|call| call["id"].as_str().unwrap().to_owned());
        for call in running.into_iter().chain(waiting).collect::<Vec<_>>() {
            let id = self.new_id("r");
            let mut row = tool_row(&id, &call, "Tool call cancelled by interruption.");
            row["tool_failed"] = json!(true);
            self.add(row);
        }
    }

    /// The user takes back a message and all that followed, or writes it anew.
    fn go_back(&mut self) {
        let prompts = self.rows.iter().enumerate();
        let prompts: Vec<_> = prompts
            .filter(|(_, row)| row["role"] == "user")
            .map(|(index, _)| index)
            .collect();
        if prompts.is_empty() {
            return;
        }
        let index = prompts[self.dice.roll(prompts.len() as u64) as usize];
        if self.dice.roll(2) == 0 {
            return self.cut(index);
        }
        let text = self.new_id("edit");
        let row = &mut self.rows[index];
        row["content"] = json!(text);
        let (row, id) = (row.clone(), row["message_id"].clone());
        self.edited.insert(id.as_str().unwrap().to_owned());
        self.revision += 1;
        self.events.push(
            json!({"type": "message_updated", "message_id": id, "message": row,
            "index": index, "history_revision": self.revision.to_string()}),
        );
        if index + 1 < self.rows.len() {
            self.cut(index + 1);
            self.turn += 1;
            self.answer();
        }
    }

    fn cut(&mut self, from: usize) {
        self.rows.truncate(from);
        self.revision += 1;
        self.events
            .push(json!({"type": "messages_truncated", "from_index": from,
            "history_revision": self.revision.to_string()}));
    }

    // The model

    fn answer(&mut self) {
        self.enter("generating");
        let id = self.new_id("a");
        self.events
            .push(json!({"type": "stream_started", "message_id": id}));
        self.draft = Some(json!({"message_id": id, "role": "assistant", "content": "",
            "reasoning_content": "", "tool_calls": []}));
    }

    fn write(&mut self, mut draft: Value) {
        let word = self.new_id("word") + " ";
        let choice = if self.closing { 11 } else { self.dice.roll(12) };
        let calls = draft["tool_calls"].as_array_mut().unwrap();
        let op = if let Some(call) = calls.last_mut().filter(|call| is_half(call)) {
            let name = call["function"]["name"].as_str().unwrap();
            let arguments = match name {
                "shell" => shell("make", "Build"),
                "python" => json!({"code": "await shell()"}),
                _ => json!({"paths": "a.rs"}),
            };
            call["function"]["arguments"] = json!(arguments.to_string());
            json!({"op": "set_tool_calls", "tool_calls": calls})
        } else if choice < 4 {
            let id = self.new_id("t");
            let name = ["python", "python", "shell", "cat"][self.dice.roll(4) as usize];
            calls.push(json!({"id": id, "type": "function",
                "function": {"name": name, "arguments": HALF}}));
            json!({"op": "set_tool_calls", "tool_calls": calls})
        } else if choice == 4 {
            self.draft = Some(draft);
            return self.interrupt();
        } else if !calls.is_empty() || (choice > 8 && !is_empty(&draft["content"])) {
            return self.end_answer(draft);
        } else {
            let thinks = choice == 5 && is_empty(&draft["content"]);
            let (part, op) = match thinks {
                true => ("reasoning_content", "append_reasoning"),
                false => ("content", "append_content"),
            };
            draft[part] = json!(draft[part].as_str().unwrap().to_owned() + &word);
            json!({"op": op, "text": word})
        };
        self.events.push(json!({"type": "stream_delta",
            "message_id": draft["message_id"], "ops": [op]}));
        self.draft = Some(draft);
    }

    fn end_answer(&mut self, mut draft: Value) {
        self.calls = draft["tool_calls"].as_array().unwrap().clone();
        self.calls.reverse();
        let (reason, next) = match self.calls.is_empty() {
            true => ("stop", "idle"),
            false => ("tool_calls", "executing_tools"),
        };
        self.events.push(json!({"type": "stream_finished",
            "message_id": draft["message_id"], "finish_reason": reason}));
        draft["finish_reason"] = json!(reason);
        self.add(draft);
        self.enter(next);
    }

    // Its tools

    fn run(&mut self, call: &Value) {
        let id = call["id"].as_str().unwrap();
        let row = self.new_id("r");
        match call["function"]["name"].as_str().unwrap() {
            "python" => {
                let run = self.new_id("run");
                self.scripts.push(Script {
                    call: id.to_owned(),
                    run,
                    records: Vec::new(),
                    background: false,
                    turn: self.turn,
                    stopped: false,
                });
                let started = json!({"kind": "started", "background": false});
                self.update(self.scripts.len() - 1, started);
            }
            "shell" => {
                let background = self.dice.roll(2) == 0;
                let process = self.spawn(id, id, None, background);
                if background {
                    let mut row = tool_row(&row, id, "Process started in background\n");
                    row["exec"] = json!({"process_id": process, "status": "running",
                        "command": "make", "cwd": "/work", "mode": "background"});
                    self.add(row);
                }
            }
            _ => self.add(tool_row(&row, id, "fn main")),
        }
    }

    fn spawn(
        &mut self,
        call: &str,
        shown_by: &str,
        record: Option<usize>,
        background: bool,
    ) -> String {
        let id = self.new_id("p");
        let mode = if background {
            "background"
        } else {
            "foreground"
        };
        self.events.push(
            json!({"type": "exec_process_spawned", "process": {"processId": id,
            "toolCallId": call, "commandPreview": "Build", "mode": mode,
            "status": "running"}}),
        );
        let mut scripts = self.scripts.iter();
        let script = scripts.find(|script| shown_by.starts_with(&format!("{}/", script.call)));
        let command = Command {
            call: shown_by.to_owned(),
            record,
            background,
            turn: script.map_or(self.turn, |script| script.turn),
            output: vec![format!("{id} starts\n")],
            code: self.dice.roll(3) as i64,
            killed: false,
            over: false,
        };
        self.commands.insert(id.clone(), command);
        id
    }

    fn command_goes_on(&mut self, id: &str) {
        let line = self.new_id("line") + "\n";
        let choice = self.dice.roll(6);
        let command = self.commands.get_mut(id).unwrap();
        if choice < 3 && !command.killed {
            command.output.push(line);
        }
        command.over = self.closing || choice == 5;
        if !command.over || command.background {
            return;
        }
        let (call, output, code) = (command.call.clone(), command.output.concat(), command.code);
        let killed = command.killed;
        if let Some(record) = command.record {
            self.events.push(command.ended(id));
            let runs = |script: &Script| call.starts_with(&format!("{}/", script.call));
            let script = self.scripts.iter().position(runs).unwrap();
            let status = match (killed, code) {
                (true, _) => "cancelled",
                (_, 0) => "ok",
                _ => "failed",
            };
            self.end_call(script, record, status);
        } else if !killed {
            let row = self.new_id("r");
            self.add(shell_row(&row, &call, id, &output, code as i32));
        } else if self.has_call(&call) {
            let exec = json!({"process_id": id, "status": "killed", "mode": "foreground"});
            self.late_result(&call, "exec", exec);
        }
    }

    fn update(&mut self, script: usize, update: Value) {
        let Script {
            call,
            run,
            ..
        } = &self.scripts[script];
        self.events.push(
            json!({"type": "python_run_update", "tool_call_id": call, "run_id": run,
            "update": update}),
        );
    }

    fn script_goes_on(&mut self, index: usize) {
        let script = &self.scripts[index];
        let waits = script
            .records
            .iter()
            .any(|call| call["status"] == "running");
        match self.dice.roll(8) {
            _ if self.closing && waits => {}
            _ if self.closing => self.end_script(index),
            4 if !waits => self.end_script(index),
            _ if script.stopped => {}
            0..=2 if script.records.len() < 5 => self.call(index),
            3 if !script.background => self.detach(index),
            _ => {}
        }
    }

    fn call(&mut self, script: usize) {
        let choice = self.dice.roll(6);
        let Script {
            call,
            run,
            records,
            ..
        } = &mut self.scripts[script];
        let place = records.len();
        let (tool, args) = match choice {
            0 => ("cat", json!({"paths": "a.rs"})),
            _ => ("shell", shell("make", "Build")),
        };
        let id = format!("py_{run}_{place}");
        let shown_by = format!("{call}/{id}");
        let mut record = record(place as u32, tool, args, "running");
        record["call_id"] = json!(id);
        records.push(record.clone());
        let started = json!({"kind": "call_started", "record": record});
        if tool == "cat" {
            self.update(script, started);
            return self.end_call(script, place, "ok");
        }
        // Either can be reported first.
        let background = choice > 3;
        if choice % 2 == 0 {
            self.update(script, started);
            self.spawn(&id, &shown_by, Some(place), background);
        } else {
            self.spawn(&id, &shown_by, Some(place), background);
            self.update(script, started);
        }
        if background {
            self.end_call(script, place, "ok");
        }
    }

    fn end_call(&mut self, script: usize, place: usize, status: &str) {
        let record = &mut self.scripts[script].records[place];
        record["status"] = json!(status);
        let ended = json!({"kind": "call_finished", "record": record});
        self.update(script, ended);
    }

    fn detach(&mut self, index: usize) {
        self.update(index, json!({"kind": "detached"}));
        let id = self.new_id("r");
        let script = &mut self.scripts[index];
        script.background = true;
        self.detached.insert(script.call.clone());
        let mut row = tool_row(&id, &script.call, "The run continues in the background");
        row["python"] = script.recorded("running");
        self.add(row);
    }

    fn end_script(&mut self, index: usize) {
        let stopped = self.scripts[index].stopped;
        let status = if stopped { "cancelled" } else { "completed" };
        self.update(index, json!({"kind": "finished", "status": status}));
        let script = self.scripts.remove(index);
        let record = script.recorded(status);
        if script.background && self.has_call(&script.call) {
            self.late_result(&script.call, "python", record);
        } else if !script.background && !stopped {
            let id = self.new_id("r");
            let mut row = tool_row(&id, &script.call, "done");
            row["python"] = record;
            self.add(row);
        }
    }

    /// Of a call that has its result row already.
    fn late_result(&mut self, call: &str, kind: &str, record: Value) {
        let mut row = json!({"message_id": self.new_id("r"), "role": "event", "content": "done",
            "tool_job_result": {"tool_call_id": call}});
        row[kind] = record;
        self.add(row);
    }

    // What there is in the end

    fn has_message(&self, id: &str) -> bool {
        self.rows.iter().any(|row| row["message_id"] == id)
    }

    /// Whether the call is in the history, or the script that made it.
    fn has_call(&self, id: &str) -> bool {
        let id = id.split('/').next().unwrap();
        let calls = self
            .rows
            .iter()
            .filter_map(|row| row["tool_calls"].as_array());
        calls.flatten().any(|call| call["id"] == id)
    }

    fn has_late_result(&self, call: &str) -> bool {
        let mut rows = self.rows.iter();
        rows.any(|row| row["tool_job_result"]["tool_call_id"] == call)
    }

    fn is_command_of_a_script(&self, id: &str) -> bool {
        let mut commands = self.commands.values();
        commands.any(|command| command.call == id && command.record.is_some())
    }

    /// Everything that went on in the background, and how it ended.
    fn tasks(&self) -> BTreeMap<&str, TaskState> {
        let commands = self.commands.iter();
        let commands = commands.filter(|(_, command)| command.background);
        let commands = commands.map(|(id, command)| match command.code {
            _ if command.killed => (id.as_str(), TaskState::Stopped),
            0 => (id.as_str(), TaskState::Completed),
            _ => (id.as_str(), TaskState::Failed),
        });
        let scripts = self.detached.iter();
        commands
            .chain(scripts.map(|id| (id.as_str(), TaskState::Completed)))
            .collect()
    }
}

impl Script {
    fn recorded(&self, status: &str) -> Value {
        json!({"schema": 1, "run_id": self.run, "status": status, "background": self.background,
            "calls": self.records, "calls_total": self.records.len()})
    }
}

impl Command {
    /// All that a client with a terminal shows of it.
    fn in_a_terminal(&self) -> Terminal {
        let mut output = self.output.concat();
        if self.killed {
            output.push_str("\n[The command was stopped]\n");
        }
        Terminal {
            output,
            exit: Some((!self.killed).then_some(self.code as i32)),
        }
    }

    /// `process_completed`, and in the process's own stream.
    fn ended(&self, id: &str) -> Value {
        let (status, code) = match (self.over, self.killed) {
            (false, _) => ("running", None),
            (true, true) => ("killed", None),
            (true, false) => ("exited", Some(self.code)),
        };
        json!({"type": "process_completed", "process_id": id, "status": status,
            "exit_code": code})
    }
}

/// Of messages and their calls.
fn names(rows: &[Value]) -> Vec<String> {
    let calls = rows.iter().filter_map(|row| row["tool_calls"].as_array());
    let calls = calls.flatten().map(|call| &call["id"]);
    let ids = rows.iter().map(|row| &row["message_id"]).chain(calls);
    ids.map(|id| id.as_str().unwrap().to_owned()).collect()
}

fn goes_on(call: &BTreeMap<&'static str, String>) -> bool {
    let status = call.get("status").map(String::as_str);
    matches!(status, Some("Pending" | "InProgress"))
}

fn is_empty(part: &Value) -> bool {
    *part == "" || *part == json!([])
}

fn is_half(call: &Value) -> bool {
    call["function"]["arguments"] == HALF
}

/// What the user sees, worked out from the updates alone.
#[derive(Default)]
struct Screen {
    /// Messages and calls, as they appeared.
    order: Vec<String>,
    said: BTreeMap<(String, &'static str), String>,
    calls: BTreeMap<String, BTreeMap<&'static str, String>>,
    terminals: BTreeMap<String, Terminal>,
    /// Calls that seemed to be over, but others of the same answer may just have come first.
    given_up: BTreeSet<String>,
    /// Calls that may be told anew.
    unclear: BTreeSet<String>,
    tasks: BTreeMap<String, Task>,
    /// What no client can make sense of.
    wrong: Vec<String>,
}

#[derive(Debug, Default, PartialEq)]
struct Terminal {
    output: String,
    /// The exit code, once the command is over.
    exit: Option<Option<i32>>,
}

fn in_words(part: Option<impl std::fmt::Debug>) -> Option<String> {
    part.map(|part| format!("{part:?}"))
}

impl Screen {
    fn show(&mut self, updates: Vec<Update>) {
        for update in updates {
            match update {
                Update::UserMessage(message) => {
                    let text = format!("{:?}", message.blocks);
                    self.say(message.message_id, "user", &text);
                }
                Update::Text(delta) => self.say(delta.message_id, "agent", &delta.text),
                Update::Thought(delta) => self.say(delta.message_id, "thought", &delta.text),
                Update::Rewritten {
                    message_id,
                    role: Role::User,
                    blocks,
                } => {
                    self.said
                        .insert((message_id, "user"), format!("{blocks:?}"));
                }
                Update::Rewritten {
                    ..
                } => self.wrong.push(format!("{update:?}")),
                Update::Removed {
                    message_ids,
                } => self.said.retain(|(id, _), _| !message_ids.contains(id)),
                Update::Tool(tool) => self.show_call(tool),
                Update::Terminal(update) => self.show_terminal(update),
                Update::Task(task) => self.show_task(task),
                _ => {}
            }
        }
    }

    fn appears(&mut self, id: &str) {
        if !self.order.iter().any(|known| known == id) {
            self.order.push(id.to_owned());
        }
    }

    fn say(&mut self, id: String, role: &'static str, text: &str) {
        self.appears(&id);
        self.said.entry((id, role)).or_default().push_str(text);
    }

    fn show_call(&mut self, mut tool: ToolUpdate) {
        if tool.first && self.unclear.remove(&tool.id) {
            self.calls.remove(&tool.id);
            self.terminals.remove(&tool.id);
        }
        let is_known = self.calls.contains_key(&tool.id);
        if tool.first == is_known {
            self.wrong
                .push(format!("{tool:?}, but is it known: {is_known}"));
        }
        self.appears(&tool.id);
        let facts = tool.facts.as_mut();
        let backgrounded = facts.map(|facts| std::mem::take(&mut facts.backgrounded));
        let shown = self.calls.entry(tool.id).or_default();
        for (part, now) in [
            ("title", in_words(tool.title)),
            ("kind", in_words(tool.kind)),
            ("status", in_words(tool.status)),
            ("content", in_words(tool.content)),
            ("locations", in_words(tool.locations)),
            ("input", in_words(tool.raw_input)),
            ("output", in_words(tool.raw_output)),
            ("facts", in_words(tool.facts)),
            ("backgrounded", in_words(backgrounded)),
        ] {
            match now {
                Some(now) if now == "[]" => drop(shown.remove(part)),
                Some(now) => drop(shown.insert(part, now)),
                None => {}
            }
        }
    }

    fn show_terminal(&mut self, update: TerminalUpdate) {
        match (update.event, self.terminals.get_mut(&update.tool_id)) {
            (
                TerminalEvent::Started {
                    ..
                },
                None,
            ) => {
                self.terminals.insert(update.tool_id, Terminal::default());
            }
            (
                TerminalEvent::Output(text),
                Some(Terminal {
                    output,
                    exit,
                }),
            ) if exit.is_none() || self.given_up.contains(&update.tool_id) => {
                output.push_str(&text);
                *exit = None;
            }
            (
                TerminalEvent::Exited {
                    code, ..
                },
                Some(Terminal {
                    exit: exit @ None, ..
                }),
            ) => *exit = Some(code),
            (event, known) => {
                let what = format!("{event:?} of {} {known:?}", update.tool_id);
                self.wrong.push(what);
            }
        }
    }

    /// The end of a task that the client does not show is no news to it.
    fn show_task(&mut self, task: Task) {
        let known = self.tasks.get(&task.id).map(|known| known.state);
        match (known, task.state == TaskState::Running) {
            (None, false) => return,
            (Some(state), true) if state != TaskState::Running => {
                self.wrong.push(format!("{task:?} was over: {state:?}"));
            }
            _ => {}
        }
        self.tasks.insert(task.id.clone(), task);
    }

    /// What was over may be told anew, as nobody can say that the client has it.
    fn forget(&mut self, is_unclear: impl Fn(&str) -> bool, note: &Seen) {
        let is_over = |id: &&String| {
            let script = id.split('/').next().unwrap();
            let is_noted = note.open_calls.contains(*id)
                || note.ended_calls.contains(*id)
                || note.commands.contains_key(*id);
            is_unclear(script) && !is_noted
        };
        self.unclear = self.calls.keys().filter(is_over).cloned().collect();
    }

    fn open_calls(&self) -> impl Iterator<Item = &String> {
        let open = self.calls.iter().filter(|(_, call)| goes_on(call));
        open.map(|(id, _)| id)
    }

    /// What is on both screens, in the order of this one. A script's calls are shown with it.
    fn in_order(&self, other: &Self) -> Vec<&String> {
        let both = self.order.iter().filter(|id| other.order.contains(id));
        let mut both: Vec<_> = both.collect();
        both.sort_by_key(|id| id.split_once('/').map(|(script, _)| script));
        both
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Habit {
    Stays,
    /// All that remains is a note.
    Leaves,
    LosesTheStream,
}

struct Client {
    habit: Habit,
    fixture: Fixture,
    output: TerminalOutput,
    is_there: bool,
    note: Seen,
    /// The history when it left.
    left: Vec<Value>,
    screen: Screen,
    /// The commands whose output it still reads.
    reads: BTreeSet<String>,
    /// What was there, messages and calls, when it found nothing that it knew: nobody can say what
    /// of it is new. And what came and went while it lost the stream for long.
    untold: BTreeSet<String>,
    /// Where the rows began that it got last.
    window: usize,
    /// Scripts and other calls that went on when it lost the stream.
    going_on: Vec<String>,
    /// Those whose end may be among the messages that it lost.
    cut_off: BTreeSet<String>,
}

impl Client {
    fn new(habit: Habit, output: TerminalOutput) -> Self {
        Self {
            habit,
            fixture: Fixture::with(&[], output),
            output,
            is_there: true,
            note: Seen::default(),
            left: Vec::new(),
            screen: Screen::default(),
            reads: BTreeSet::new(),
            untold: BTreeSet::new(),
            window: 0,
            going_on: Vec::new(),
            cut_off: BTreeSet::new(),
        }
    }

    /// One that loads the chat now.
    fn load(engine: &Engine, output: TerminalOutput) -> Self {
        let mut client = Self::new(Habit::Stays, output);
        client.fixture = Fixture::closed(&engine.rows, output);
        let applied = client.fixture.snapshot();
        client.take(applied);
        client.screen.show(client.fixture.chat.replay());
        client.reads.extend(client.fixture.chat.open_processes());
        client
    }

    fn take(&mut self, applied: Applied) {
        for change in applied.changes {
            if let Change::Process {
                process_id, ..
            } = change
            {
                self.reads.insert(process_id);
            }
        }
        self.screen.show(applied.updates);
    }

    /// The output has a stream of its own for each command.
    fn read(&mut self, engine: &Engine, id: String) {
        let command = &engine.commands[&id];
        let pieces: Vec<_> = command.output.iter().map(String::as_str).collect();
        let Frame::Snapshot(mut state) = stream("", 0, &pieces) else {
            unreachable!()
        };
        state["process"] = command.ended(&id);
        let updates = self.fixture.chat.apply_process(&id, Frame::Snapshot(state));
        self.screen.show(updates);
        if command.over {
            self.reads.remove(&id);
        }
    }

    fn go(&mut self, engine: &Engine) {
        if self.habit == Habit::LosesTheStream {
            let gap = Frame::Stale("a gap".into());
            self.fixture.chat.apply(gap).unwrap();
        } else if self.fixture.chat.seen().is_some() {
            self.note = noted(&self.fixture.chat);
        } else {
            // The note would be an old one.
            return;
        }
        self.is_there = false;
        self.left.clone_from(&engine.rows);
        let scripts = engine.scripts.iter().map(|script| script.call.clone());
        self.going_on = scripts.chain(self.screen.open_calls().cloned()).collect();
    }

    /// The engine sends the latest rows, in this case at least so many. With bad luck a client has lost
    /// more than that, or its note.
    fn come_back(&mut self, engine: &Engine, latest: usize, is_unlucky: bool) {
        self.is_there = true;
        let rows = engine.messages();
        let is_changed = self.fixture.revision != engine.revision;
        let known = rows.iter().zip(&self.left);
        let known = known.take_while(|(now, then)| now == then).count();
        let leaves = self.habit == Habit::Leaves;
        let end = if leaves || is_unlucky {
            rows.len()
        } else {
            known
        };
        // While the chat grows, it does not begin before the last one.
        let mut start = end.saturating_sub(latest).max(self.window.min(known));
        // The engine has a call and its results together.
        while start > 0 && rows.get(start).is_some_and(|row| row["role"] == "tool") {
            start -= 1;
        }
        self.window = start;
        if leaves {
            self.fixture = Fixture::closed(&[], self.output);
            self.reads.clear();
        } else {
            self.fixture.revision = engine.revision;
        }
        self.fixture.messages.clone_from(&rows);
        self.fixture.state["runtime"]["state"] = json!(engine.state);
        self.fixture.state["runtime"]["python_runs"] = engine.running_scripts();
        let applied = self.fixture.chat.apply(self.fixture.frame(start)).unwrap();
        if !leaves {
            for call in engine.running_calls() {
                let told = tools(&applied.updates).into_iter();
                let mut ends = told.filter(|told| told.id == call).map(|told| told.status);
                if ends.any(|end| matches!(end, Some(ToolStatus::Cancelled | ToolStatus::Failed))) {
                    self.screen.wrong.push(format!("{call} is not over"));
                }
            }
            // If the chat was cut, too, nobody can say whether something came between.
            let is_right = applied.incomplete == (start > known);
            if !is_right && !(is_changed && applied.incomplete) {
                let wrong = format!("it heard that messages are missing: {}", applied.incomplete);
                self.screen.wrong.push(wrong);
            }
            if start > known {
                self.screen.given_up.extend(self.going_on.iter().cloned());
                self.cut_off.append(&mut self.going_on.drain(..).collect());
                self.untold.extend(names(&rows[known..start]));
            }
        }
        self.take(applied);
        if leaves && is_unlucky {
            self.start_anew(&rows);
        } else if leaves {
            read(&mut self.fixture, &self.note, &rows, &rows);
            self.catch_up(engine);
        }
    }

    /// What the core does for a client without a note, which shows nothing yet.
    fn start_anew(&mut self, rows: &[Value]) {
        self.screen = Screen {
            wrong: std::mem::take(&mut self.screen.wrong),
            ..Screen::default()
        };
        self.untold.extend(names(rows));
        let chat = &mut self.fixture.chat;
        chat.skip_history();
        self.reads.extend(chat.open_processes());
        self.screen.show(chat.current_state());
    }

    /// What the core does for a client with a note.
    fn catch_up(&mut self, engine: &Engine) {
        let (updates, whole) = self.fixture.chat.catch_up(&self.note);
        let name = |id: &Value| id.as_str().unwrap().to_owned();
        let rows = engine.messages();
        let messages: Vec<_> = rows.iter().map(|row| name(&row["message_id"])).collect();
        let known = &self.note.messages;
        let knows_some = known.is_empty() || messages.iter().any(|id| known.contains(id));
        let mut left = self.left.iter().map(|row| name(&row["message_id"]));
        if whole != (knows_some && left.all(|id| engine.has_message(&id))) {
            let wrong = format!("it heard that this is all of it: {whole}");
            self.screen.wrong.push(wrong);
        }
        if !knows_some {
            self.untold.extend(names(&rows));
        }
        // The end of a script can have been cut off, and so it seems to go on.
        let seems_open = |id: &str| engine.detached.contains(id) && !engine.has_late_result(id);
        let is_unclear = |id: &str| self.untold.contains(id) || seems_open(id);
        self.screen.forget(is_unclear, &self.note);
        self.screen.show(updates);
        let chat = &mut self.fixture.chat;
        self.reads.extend(chat.open_processes());
        self.screen.show(chat.current_state());
        // No client without terminals shows tasks.
        if self.output == TerminalOutput::None {
            return;
        }
        for task in self.screen.tasks.values_mut() {
            if task.state != TaskState::Running || chat.may_run(&task.id) {
                continue;
            }
            if chat.recall_command(task) {
                self.reads.insert(task.id.clone());
            } else {
                task.state = TaskState::Stopped;
            }
        }
    }

    /// Everything is over. What is wrong on its screen, compared with that of a client that has just
    /// loaded the chat.
    fn mistakes(&self, loaded: &Self, engine: &Engine) -> Vec<String> {
        let (shown, truth) = (&self.screen, &loaded.screen);
        let mut found = shown.wrong.clone();
        found.extend(truth.wrong.iter().map(|wrong| format!("loaded: {wrong}")));

        for (key, text) in &truth.said {
            let said = shown.said.get(key);
            // Who was away is not told what the user wrote anew.
            let is_old = self.habit != Habit::Stays && engine.edited.contains(&key.0);
            if said != Some(text) && !is_old && !self.is_untold(&key.0) {
                found.push(format!("{key:?}: {said:?} instead of {text:?}"));
            }
        }
        // Who was away can only leave it as it is.
        let gone = shown.said.keys().filter(|(id, _)| !engine.has_message(id));
        for key in gone.filter(|_| self.habit == Habit::Stays) {
            found.push(format!("{key:?} is no longer in the chat"));
        }
        let [order, expected] = [(shown, truth), (truth, shown)].map(|(screen, other)| {
            let mut both = screen.in_order(other);
            both.retain(|id| !self.is_untold(id));
            both
        });
        if order != expected {
            found.push(format!("{order:?} instead of {expected:?}"));
        }

        for (id, call) in &truth.calls {
            let Some(known) = shown.calls.get(id) else {
                if !self.is_untold(id) && !self.is_cut_off(id) {
                    found.push(format!("{id} is missing"));
                }
                continue;
            };
            let parts: BTreeSet<_> = known.keys().chain(call.keys()).collect();
            for part in parts.into_iter().filter(|_| !self.is_cut_off(id)) {
                let (now, expected) = (known.get(part), call.get(part));
                // The history does not name the process of such a command, and lacks the end of a
                // script's call if the end of the script was cut off.
                let is_known = match *part {
                    "content" | "backgrounded" => !engine.is_command_of_a_script(id),
                    "status" => expected.is_none_or(|status| status != "InProgress"),
                    _ => true,
                };
                if now != expected && is_known {
                    found.push(format!("{id}: {part} {now:?} instead of {expected:?}"));
                }
            }
        }
        for id in shown.open_calls() {
            // So it is in the history if the end of its script was cut off.
            let expected = truth.calls.get(id).filter(|_| self.habit != Habit::Stays);
            if expected.is_none_or(|call| self.is_cut_off(id) && !goes_on(call)) {
                found.push(format!("{id} goes on"));
            }
        }
        for command in engine.commands.values() {
            found.extend(self.lacks_output(loaded, command));
        }
        for (id, terminal) in &shown.terminals {
            if terminal.exit.is_none() {
                found.push(format!("the terminal of {id} is open: {terminal:?}"));
            }
        }

        if self.output == TerminalOutput::None {
            return found;
        }
        let tasks = engine.tasks();
        for (id, task) in &shown.tasks {
            let tool = task.tool_id.as_ref().unwrap();
            // Nothing in the history says how it ended.
            let is_lost = match task.kind {
                TaskKind::Script => !engine.has_late_result(id) || self.is_cut_off(id),
                _ => !truth.calls.contains_key(tool),
            };
            let is_unknown = self.is_untold(tool);
            let is_right = match task.state {
                state if tasks.get(id.as_str()) == Some(&state) => true,
                TaskState::Stopped => is_lost || is_unknown,
                // Nobody follows a command from before its time any more once it has come and gone twice.
                TaskState::Running => self.habit == Habit::Leaves && is_unknown,
                _ => false,
            };
            if !is_right {
                found.push(format!("{task:?}, but it is {:?}", tasks.get(id.as_str())));
            }
        }
        let missing = tasks.keys().filter(|id| !shown.tasks.contains_key(**id));
        for id in missing.filter(|_| self.habit == Habit::Stays) {
            found.push(format!("nobody heard of the task {id}"));
        }
        found
    }

    fn is_untold(&self, id: &str) -> bool {
        self.untold.contains(id.split('/').next().unwrap())
    }

    fn is_cut_off(&self, id: &str) -> bool {
        let script = id.split('/').next().unwrap();
        [id, script].iter().any(|id| self.cut_off.contains(*id))
    }

    /// The history does not name the process of a command that a script ran, and has no output of one
    /// that was stopped. A client that was away can have missed what only the stream says.
    fn lacks_output(&self, loaded: &Self, command: &Command) -> Option<String> {
        let id = &command.call;
        let shows = |client: &Self| match client.output {
            TerminalOutput::None => client.screen.calls.get(id)?.get("content").cloned(),
            _ => in_words(client.screen.terminals.get(id)),
        };
        let (shown, by_history) = (shows(self), shows(loaded));
        let is_whole = match (&shown, self.output) {
            (Some(shown), TerminalOutput::None) => {
                let output = format!("{:?}", command.output.concat());
                command.record.is_none() || shown.contains(output.trim_matches('"'))
            }
            (Some(shown), _) => *shown == format!("{:?}", command.in_a_terminal()),
            (None, _) => by_history.is_none() || self.is_untold(id),
        };
        let is_whole = is_whole || self.is_cut_off(id);
        // Without a terminal it is not told what else a script's command printed in the background.
        let is_left = self.output == TerminalOutput::None
            && self.habit == Habit::Leaves
            && command.background;
        let was_away = self.habit != Habit::Stays;
        let is_right =
            is_whole || is_left || (was_away && (by_history.is_none() || shown == by_history));
        (!is_right).then(|| format!("{id}: {shown:?} instead of {:?}", command.in_a_terminal()))
    }
}

fn mistakes(seed: u64, output: TerminalOutput, steps: usize) -> Vec<String> {
    let mut engine = Engine::new(seed);
    let mut dice = Dice::new(!seed);
    let habits = [Habit::Stays, Habit::Leaves, Habit::LosesTheStream];
    let mut clients = habits.map(|habit| Client::new(habit, output));
    for step in 0..=steps {
        let is_last = step == steps;
        if is_last {
            engine.finish();
        } else {
            engine.step();
        }
        let events = std::mem::take(&mut engine.events);
        for client in clients.iter_mut().filter(|client| client.is_there) {
            for event in &events {
                let applied = client.fixture.event(event.clone());
                client.take(applied);
            }
            for id in client.reads.clone() {
                if dice.roll(2) == 0 {
                    client.read(&engine, id);
                }
            }
        }
        for client in &mut clients {
            // The engine never sends an unfinished answer alone.
            let (moves, latest) = (dice.roll(6) == 0, 2 + dice.roll(5) as usize);
            if !client.is_there && (moves || is_last) {
                client.come_back(&engine, latest, dice.roll(4) == 0);
            } else if moves && !is_last && client.habit != Habit::Stays {
                client.go(&engine);
            }
        }
    }
    let mut loaded = Client::load(&engine, output);
    for client in clients.iter_mut().chain([&mut loaded]) {
        for id in client.reads.clone() {
            client.read(&engine, id);
        }
    }
    let found = clients.iter().flat_map(|client| {
        let habit = client.habit;
        let found = client.mistakes(&loaded, &engine).into_iter();
        found.map(move |mistake| format!("{habit:?}: {mistake}"))
    });
    found.collect()
}

#[test]
fn whoever_was_away_sees_what_the_others_see() {
    let number = |name: &str, default: u64| {
        let set = std::env::var(name).ok();
        set.map_or(default, |set| set.parse().expect("a number"))
    };
    let from = number("SEED", 0);
    for seed in from..from + number("CHATS", 60) {
        for output in [TerminalOutput::Zed, TerminalOutput::None] {
            let fails = |steps: &usize| !mistakes(seed, output, *steps).is_empty();
            let steps = 40 + (seed % 60) as usize;
            if fails(&steps) {
                let steps = (0..=steps).find(fails).unwrap();
                let found = mistakes(seed, output, steps);
                panic!("SEED={seed}, {output:?}, {steps} steps: {found:#?}");
            }
        }
    }
}
