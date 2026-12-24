//! A tool call with everything known about it, and how it is shown.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{json, Value};

use crate::update::{
    Block, ChangedFiles, FileDiff, Location, McpTool, TaskState, ToolContent, ToolFacts,
    ToolStatus, ToolUpdate,
};

use super::diff::{created, edited, proposed, relative, Changed, Chunk, Edits, Written};
use super::output::{bounded, command_output, fenced, plain, tail, Process, TEXT_LIMIT};
use super::tools::{canonical, family, mcp_arguments, mcp_server, present, preview, questions, Family};
use super::wire::{count, flag, list, object, string, text, FilePart, Message, Object, Part};

const LIVE_STDOUT: usize = 4 * 1024;
const LIVE_CODE: usize = 8 * 1024;
const RAW_OUTPUT: usize = 16 * 1024;
const TABLE_ROWS: usize = 20;
const NAMES: usize = 20;
/// The engine names no more.
const FILES_OF_A_SCRIPT: usize = 4096;
const TOO_LARGE: &str =
    "[This output is too large to show here. The chat in Refact has the full text.]";
const MORE_OUTPUT: &str = "[Refact keeps the full output with the files of this run.]";

/// What the engine writes for calls that an interruption kept from running or finishing.
const CANCELLED: [&str; 2] = [
    "Tool call cancelled by interruption.",
    "Tool call not run: the batch stopped before it started.",
];

#[derive(Default)]
pub(super) struct Call {
    pub name: String,
    /// As the model wrote them.
    arguments: Option<String>,
    pub args: Option<Object>,
    /// The arguments are complete: neither being written nor shortened.
    exact: bool,
    /// The call whose script made this one.
    pub parent: Option<String>,
    pub started: bool,
    /// What it is told as, when it ended without a result.
    pub closed: Option<ToolStatus>,
    pub results: Vec<Outcome>,
    pub nested: Option<Nested>,
    pub script: Option<Script>,
    /// To an `ask_questions` call.
    pub answer: Option<Value>,
    /// The request that brought the answer.
    pub answered_by: Option<String>,
    /// Calls that the script of this one made.
    pub nested_calls: Vec<String>,
    /// The provider ran it.
    pub server: bool,
}

/// One result row of a call.
pub(super) struct Outcome {
    pub row: String,
    failed: bool,
    cancelled: bool,
    /// The engine left out the content.
    pub deferred: bool,
    pub text: String,
    files: Vec<FilePart>,
    images: Vec<Block>,
    chunks: Vec<Chunk>,
    pub exec: Option<Value>,
    pub python: Option<Value>,
    output: Option<Value>,
    mcp: Option<McpTool>,
    pub agent: Option<String>,
    agent_runs: bool,
}

/// The state of a call made by a script.
pub(super) struct Nested {
    pub status: String,
    changed: Vec<Changed>,
}

#[derive(Default)]
pub(super) struct Script {
    pub run: String,
    pub stdout: String,
    pub displays: BTreeMap<u64, String>,
    /// It outlives the call.
    pub background: bool,
    pub state: Option<TaskState>,
}

impl Script {
    pub fn runs(&self) -> bool {
        self.state == Some(TaskState::Running)
    }

    pub fn print(&mut self, text: &str, limit: usize) {
        self.stdout.push_str(text);
        // Cut rarely, so that a line costs as much as it is long.
        if self.stdout.len() > 2 * limit {
            self.stdout = tail(&self.stdout, limit).to_owned();
        }
    }
}

pub(super) struct Context<'a> {
    pub root: &'a Path,
    pub terminal: bool,
    /// The client shows the goal's plan apart from the calls that write it.
    pub shows_plans: bool,
    pub process: Option<&'a Process>,
    /// Waits for a permission.
    pub asked: bool,
    /// Servers that the client lends, by their names in tools.
    pub lent: &'a [String],
}

impl Outcome {
    /// The child agent that a call started.
    fn link(&mut self, extra: &Value) {
        self.agent = string(extra, "background_agent_id");
        self.agent_runs = matches!(text(extra, "background_agent_status"), "queued" | "running");
    }

    pub fn read(message: Message) -> Self {
        let mut shown = Self {
            row: message.id.clone(),
            failed: message.failed,
            cancelled: false,
            deferred: message.deferred(),
            text: message.text(),
            files: Vec::new(),
            images: Vec::new(),
            chunks: Vec::new(),
            exec: object(&message.extra, "exec").cloned(),
            python: object(&message.extra, "python").cloned(),
            output: message.extra.get("tool_output").cloned(),
            mcp: object(&message.extra, "mcp").map(|mcp| McpTool {
                server: mcp_server(text(mcp, "server")).to_owned(),
                tool: text(mcp, "tool").to_owned(),
                ..McpTool::default()
            }),
            agent: None,
            agent_runs: false,
        };
        shown.link(&message.extra);
        shown.cancelled = shown.failed
            && CANCELLED
                .iter()
                .any(|sentence| shown.text.starts_with(sentence));
        if message.role == "diff" {
            if let Ok(Value::Array(chunks)) = serde_json::from_str(&shown.text) {
                shown.chunks = chunks.iter().filter_map(Chunk::read).collect();
                shown.text.clear();
            }
        }
        for part in message.parts {
            match part {
                Part::Block(block) => shown.images.push(block),
                Part::File(file) => shown.files.push(file),
                Part::Text(_) => {}
            }
        }
        shown
    }
}

/// Whether nothing was cut off for display.
pub(crate) fn unabridged(args: &Object) -> bool {
    args.iter().all(|(name, value)| {
        name != "…"
            && !value
                .as_str()
                .is_some_and(|value| value.ends_with(" chars)") && value.contains("… (+"))
    })
}

/// The output of a command, as far as the record of its script has it: that is the first line of the
/// text for the model, which can be a heading or empty.
fn recorded_output(summary: &str) -> String {
    let line = match summary {
        "Nothing in STDOUT/STDERR" => return String::new(),
        "STDOUT" | "STDERR" => String::new(),
        line => command_output(line),
    };
    if line.is_empty() {
        return MORE_OUTPUT.to_owned();
    }
    format!("{line}\n{MORE_OUTPUT}")
}

impl Call {
    /// `complete` when the model has finished writing the call. Without `arguments` the known ones
    /// stay. Returns whether anything is new.
    pub fn write(&mut self, name: &str, arguments: Option<String>, complete: bool) -> bool {
        let mut news = false;
        if !name.is_empty() && self.name != canonical(name) {
            self.name = canonical(name).to_owned();
            news = true;
        }
        if arguments.is_some() && arguments != self.arguments {
            self.args = arguments
                .as_deref()
                .and_then(|arguments| serde_json::from_str(arguments).ok());
            self.arguments = arguments;
            news = true;
        }
        let none = self
            .arguments
            .as_deref()
            .is_some_and(|arguments| arguments.trim().is_empty());
        if complete && none {
            self.args = Some(Object::new());
        }
        // An empty object can be a placeholder until the call is complete.
        let exact = self
            .args
            .as_ref()
            .is_some_and(|args| complete || !args.is_empty());
        news |= exact != self.exact;
        self.exact = exact;
        news
    }

    /// Takes over arguments that may have been shortened, unless the whole ones are known.
    pub fn describe(&mut self, arguments: String) {
        if !self.exact {
            self.write("", Some(arguments), true);
            self.exact &= self.args.as_ref().is_some_and(unabridged);
        }
    }

    /// Takes over the script's record of a nested call.
    pub fn record(&mut self, parent: &str, record: &Value) {
        self.parent = Some(parent.to_owned());
        self.started = true;
        let native = object(record, "native");
        self.name = canonical(text(record, "tool")).to_owned();
        // Summaries of old runs come without arguments.
        if let Some(whole) = native.and_then(|native| string(native, "arguments")) {
            self.write("", Some(whole), true);
        } else if let Some(arguments) = string(record, "args_preview") {
            self.describe(arguments);
        }
        self.nested = Some(Nested {
            status: text(record, "status").to_owned(),
            changed: list(record, "changed_files")
                .iter()
                .filter_map(Changed::read)
                .collect(),
        });
        if !self.ended() {
            return;
        }
        let mut shown = Outcome::read(Message::read(json!({
            "role": "tool",
            "message_id": "record",
            "content": native
                .map(|native| native["content"].clone())
                .unwrap_or_else(|| record["summary"].clone()),
        })));
        shown.chunks = list(record, "diffs")
            .iter()
            .filter_map(Chunk::read)
            .collect();
        if let Some(extra) = native.and_then(|native| object(native, "extra")) {
            shown.link(extra);
        }
        let known = self.results.first();
        if known.is_some_and(|known| !known.text.is_empty() || !known.chunks.is_empty())
            && shown.text.is_empty()
            && shown.chunks.is_empty()
        {
            return;
        }
        let ran = matches!(text(record, "status"), "ok" | "failed");
        if ran && native.is_none() && self.family() == Family::Shell {
            shown.text = recorded_output(&shown.text);
        }
        self.results = vec![shown];
    }

    /// Adds or replaces a result row.
    pub fn result(&mut self, outcome: Outcome) {
        match self
            .results
            .iter_mut()
            .find(|known| known.row == outcome.row)
        {
            Some(known) if outcome.deferred && !known.deferred => {}
            Some(known) => *known = outcome,
            None => self.results.push(outcome),
        }
    }

    /// The record or a result says how it ended.
    pub fn ended(&self) -> bool {
        match &self.nested {
            Some(nested) => matches!(
                nested.status.as_str(),
                "ok" | "failed" | "denied" | "cancelled"
            ),
            None => !self.results.is_empty(),
        }
    }

    pub fn runs(&self) -> bool {
        !self.ended() && self.closed.is_none()
    }

    /// Also a script that outlives its call.
    pub fn goes_on(&self) -> bool {
        self.runs() || self.script.as_ref().is_some_and(Script::runs)
    }

    /// Unlike a call that was stopped, one that returned can have left work in the background.
    pub fn returned(&self) -> bool {
        !self.runs() && self.status(false) != ToolStatus::Cancelled
    }

    pub fn family(&self) -> Family {
        match family(&self.name) {
            // Such an MCP tool is shown like a shell: a client shows a command in full, and its
            // output apart from it.
            Family::Other if self.name.starts_with("mcp_") && self.command().is_some() => {
                Family::Shell
            }
            family => family,
        }
    }

    /// Whether the engine starts a process for it.
    pub fn has_process(&self) -> bool {
        family(&self.name) == Family::Shell
    }

    pub fn command(&self) -> Option<&str> {
        let arguments = mcp_arguments(&self.name, self.args.as_ref())?;
        arguments.get("command")?.as_str()
    }

    pub fn arg(&self, key: &str) -> Option<&str> {
        self.args.as_ref()?.get(key)?.as_str()
    }

    pub fn python(&self) -> Option<&Value> {
        self.results
            .iter()
            .find_map(|result| result.python.as_ref())
    }

    pub fn exec(&self) -> Option<&Value> {
        self.results.iter().find_map(|result| result.exec.as_ref())
    }

    /// The text of all results.
    pub fn text(&self) -> String {
        self.results
            .iter()
            .map(|result| result.text.as_str())
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    pub fn status(&self, asked: bool) -> ToolStatus {
        if let Some(nested) = &self.nested {
            return match (nested.status.as_str(), self.closed) {
                ("ok", _) => ToolStatus::Completed,
                ("failed" | "denied", _) => ToolStatus::Failed,
                ("cancelled", _) => ToolStatus::Cancelled,
                (_, Some(closed)) => closed,
                _ if asked => ToolStatus::Pending,
                _ => ToolStatus::InProgress,
            };
        }
        if self.results.iter().any(|result| result.cancelled) {
            ToolStatus::Cancelled
        } else if self.results.iter().any(|result| result.failed) {
            ToolStatus::Failed
        } else if !self.results.is_empty() {
            ToolStatus::Completed
        } else if let Some(closed) = self.closed {
            closed
        } else if self.started && !asked {
            ToolStatus::InProgress
        } else {
            ToolStatus::Pending
        }
    }

    /// How a call of this script ended that its record leaves out: like the script. The engine keeps
    /// the latest calls only.
    pub fn end_of_unrecorded(&self) -> ToolStatus {
        let has_record = self.python().is_some_and(|run| !flag(run, "background"));
        let goes_well = self.script.as_ref().is_some_and(|script| {
            matches!(
                script.state,
                Some(TaskState::Running | TaskState::Completed)
            )
        });
        match self.status(false) {
            ToolStatus::Failed | ToolStatus::Cancelled => ToolStatus::Cancelled,
            _ if has_record || goes_well => ToolStatus::Completed,
            _ => ToolStatus::Cancelled,
        }
    }

    /// The whole call as a first report.
    pub fn show(&self, id: &str, context: &Context) -> ToolUpdate {
        let args = self.args.as_ref();
        let mut shown = present(&self.name, args, context.root, context.lent);
        let result_mcp = self.results.iter().find_map(|result| result.mcp.clone());
        if let Some(mcp) = result_mcp {
            shown.is_mcp(mcp, &self.name, args);
        }
        let (content, found) = self.content(id, context);
        if !found.is_empty() {
            shown.locations = found;
        }
        // Without a terminal, the result of a command brings the output itself.
        let by_stream = context.terminal || self.nested.is_some();
        let status = match context.process.filter(|_| by_stream && self.ended()) {
            Some(process) if process.is_awaited() => ToolStatus::InProgress,
            _ => self.status(context.asked),
        };
        // Those of the tool that is meant, as the title says its name.
        let meant = shown.mcp.as_ref().and(mcp_arguments(&self.name, args));
        let raw_input = meant.or(args).filter(|_| self.exact).cloned();
        ToolUpdate {
            id: id.to_owned(),
            first: true,
            name: Some(self.name.clone()),
            title: Some(shown.title),
            kind: Some(shown.kind),
            status: Some(status),
            content: Some(content),
            locations: Some(shown.locations),
            raw_input: raw_input.map(Value::Object),
            raw_output: self.raw_output(context),
            facts: Some(ToolFacts {
                parent: self.parent.clone(),
                command_description: shown.purpose,
                mcp: shown.mcp,
                skill: shown.skill,
                child_agent: shown.child_agent,
                backgrounded: self.backgrounded(context.process),
            }),
        }
    }

    fn backgrounded(&self, process: Option<&Process>) -> bool {
        let running = |exec: &Value| matches!(text(exec, "status"), "starting" | "running");
        self.script.as_ref().is_some_and(|script| script.background)
            || self.python().is_some_and(|run| flag(run, "background"))
            || (self.family() == Family::Shell && self.exec().is_some_and(running))
            || self.results.iter().any(|result| result.agent_runs)
            || (self.returned()
                && process.is_some_and(|process| process.running && !process.foreground))
    }

    /// Adds the files that this call changed for certain.
    pub fn changed_files(&self, root: &Path, found: &mut ChangedFiles) {
        for result in &self.results {
            let chunks = result.chunks.iter().flat_map(Chunk::names);
            found.paths.extend(chunks.map(|name| root.join(name)));
            let edited = result.output.iter().flat_map(edited);
            found.paths.extend(edited.map(|name| root.join(name)));
            found.cut |= result.deferred && matches!(self.family(), Family::Edit | Family::Script);
        }
        let nested = self.nested.iter().flat_map(|nested| &nested.changed);
        for changed in nested {
            found
                .paths
                .extend(changed.names().map(|name| root.join(name)));
        }
        let Some(run) = self.python() else {
            return;
        };
        for written in Written::all(run) {
            found
                .paths
                .extend(written.names().map(|name| root.join(name)));
            found.cut |= written.folder;
        }
        let by_script = list(run, "changed_files");
        for changed in by_script.iter().filter_map(Changed::read) {
            found
                .paths
                .extend(changed.names().map(|name| root.join(name)));
        }
        // An older engine names the files with each call only, and not with every one.
        let calls_left_out = flag(run, "calls_truncated") && run.get("changed_files").is_none();
        found.cut |= calls_left_out || by_script.len() >= FILES_OF_A_SCRIPT;
    }

    fn raw_output(&self, context: &Context) -> Option<Value> {
        if let (Family::Shell, Some(exec)) = (self.family(), self.exec()) {
            // The terminal has the output and the exit, and this would be shown in their place.
            return (!context.terminal).then(|| {
                json!({
                    "status": exec["status"],
                    "exit_code": exec["exit_code"],
                    "duration_ms": exec["duration_ms"],
                })
            });
        }
        if self.family() != Family::Other {
            return None;
        }
        self.results
            .iter()
            .find_map(|result| result.output.as_ref())
            .filter(|output| output.to_string().len() <= RAW_OUTPUT)
            .cloned()
    }

    fn content(&self, id: &str, context: &Context) -> (Vec<ToolContent>, Vec<Location>) {
        let nothing = Vec::new;
        match self.family() {
            Family::Shell if context.terminal => {
                let terminal = ToolContent::Terminal(id.to_owned());
                let images = self.results.iter().flat_map(|result| &result.images);
                let images = images.cloned().map(ToolContent::Block);
                return (std::iter::once(terminal).chain(images).collect(), nothing());
            }
            Family::Script => {
                let mut content = self.script_content();
                let (written, locations) = self.written(context.root);
                content.extend(written);
                return (content, locations);
            }
            Family::Questions if self.status(false) != ToolStatus::Failed => {
                let shown = questions(self.args.as_ref(), self.answer.as_ref());
                return (shown.into_iter().collect(), nothing());
            }
            _ => {}
        }
        if self.results.is_empty() {
            return match context.process {
                Some(process) if self.family() == Family::Shell => {
                    (process.live_view().into_iter().collect(), nothing())
                }
                _ => (self.proposal(context), nothing()),
            };
        }
        let mut content = Vec::new();
        let mut locations = Vec::new();
        let about_goal = matches!(self.name.as_str(), "set_goal" | "update_goal");
        if about_goal {
            content.extend(self.proposal(context));
        }
        for result in &self.results {
            if result.deferred {
                content.push(plain(TOO_LARGE));
                continue;
            }
            let (diffs, files) = Edits {
                tool: &self.name,
                chunks: &result.chunks,
                created: created(result.output.as_ref()),
                root: context.root,
            }
            .show();
            content.extend(diffs);
            locations.extend(files);
            for file in &result.files {
                let location = Location {
                    path: context.root.join(&file.name),
                    line: file.line,
                };
                content.extend(show_file(file));
                locations.push(location);
            }
            // The engine's receipt for a goal is for the model.
            if !result.text.is_empty() && (result.failed || !about_goal) {
                let text = bounded(&result.text, TEXT_LIMIT);
                content.push(match self.family() {
                    Family::Shell => self.console(result),
                    Family::Listing => fenced("", &text),
                    _ => plain(text),
                });
            }
            content.extend(result.images.iter().cloned().map(ToolContent::Block));
        }
        if let Some(nested) = &self.nested {
            if locations.is_empty() {
                let changed = nested.changed.iter().filter_map(Changed::now);
                locations.extend(changed.map(|path| Location {
                    path: context.root.join(path),
                    line: None,
                }));
            }
            // The record has the first line of what a command printed. A stream that is open brings
            // all of it, but not always before the record.
            if let Some(process) = context.process.filter(|_| self.family() == Family::Shell) {
                match process.live_view() {
                    Some(printed) => content = vec![printed],
                    None if process.running => content.clear(),
                    None => {}
                }
            }
        }
        (content, locations)
    }

    fn console(&self, result: &Outcome) -> ToolContent {
        let mut shown = bounded(&command_output(&result.text), TEXT_LIMIT);
        let code = result
            .exec
            .as_ref()
            .and_then(|exec| count(exec, "exit_code"));
        if let Some(code) = code.filter(|code| *code != 0) {
            if !shown.is_empty() && !shown.ends_with('\n') {
                shown.push('\n');
            }
            shown.push_str(&format!("[exit code {code}]"));
        }
        fenced("console", &shown)
    }

    /// What the call will do, for the time before its result and for permission requests.
    fn proposal(&self, context: &Context) -> Vec<ToolContent> {
        let root = context.root;
        let Some(args) = self.args.as_ref().filter(|_| self.exact) else {
            return Vec::new();
        };
        let diff = |old: Option<&str>, new: &str| {
            let path = self.arg("path")?;
            Some(ToolContent::Diff(FileDiff {
                path: root.join(path),
                old_text: old.map(str::to_owned),
                new_text: new.to_owned(),
                hunks: None,
            }))
        };
        let change = match self.name.as_str() {
            "create_textdoc" => self.arg("content").and_then(|content| diff(None, content)),
            "update_textdoc" => self
                .arg("old_str")
                .zip(self.arg("replacement"))
                .and_then(|(old, new)| diff(Some(old), new)),
            "apply_patch" => {
                let changes = proposed(root, self.arg("patch").unwrap_or_default());
                if !changes.is_empty() {
                    return changes;
                }
                return preview(&self.name, args, context.shows_plans);
            }
            _ => return preview(&self.name, args, context.shows_plans),
        };
        change.into_iter().collect()
    }

    /// The project's files that a script wrote without a tool.
    fn written(&self, root: &Path) -> (Vec<ToolContent>, Vec<Location>) {
        let mut chunks = Vec::new();
        let mut unseen = Vec::new();
        let mut folders = Vec::new();
        for file in self.python().into_iter().flat_map(Written::all) {
            if !file.is_in(root) {
                continue;
            }
            if file.folder {
                folders.extend(file.names().map(|name| root.join(name)));
            }
            if file.chunks.is_empty() {
                unseen.push(Location {
                    path: file.path,
                    line: None,
                });
            }
            chunks.extend(file.chunks);
        }
        let (mut content, mut locations) = Edits {
            tool: &self.name,
            chunks: &chunks,
            created: None,
            root,
        }
        .show();
        // A client opens them as files.
        locations.retain(|place| !folders.contains(&place.path));
        if !unseen.is_empty() {
            content.push(plain(format!("Wrote {}", names(root, &unseen))));
            locations.extend(unseen);
        }
        (content, locations)
    }

    fn script_content(&self) -> Vec<ToolContent> {
        let mut content = Vec::new();
        let finished = !self.results.is_empty();
        if let Some(code) = self.arg("code") {
            let limit = if finished { TEXT_LIMIT } else { LIVE_CODE };
            content.push(fenced("python", &bounded(code, limit)));
        }
        let Some(run) = self.python() else {
            if finished {
                let text = self.text();
                if !text.is_empty() {
                    content.push(plain(bounded(&text, TEXT_LIMIT)));
                }
            } else if let Some(script) = &self.script {
                content.extend(script.displays.values().map(plain));
                if !script.stdout.is_empty() {
                    content.push(fenced("console", tail(&script.stdout, LIVE_STDOUT)));
                }
            }
            return content;
        };
        content.extend(list(run, "displays").iter().map(display).map(plain));
        // A detached run goes on printing after its result.
        let live = self
            .script
            .as_ref()
            .filter(|_| flag(run, "background"))
            .map(|script| tail(&script.stdout, LIVE_STDOUT));
        let printed = live
            .filter(|live| !live.is_empty())
            .unwrap_or_else(|| text(run, "stdout_preview"));
        if !printed.is_empty() {
            content.push(fenced("console", printed));
        }
        if let Some(result) = string(run, "result_preview").filter(|result| result != "null") {
            content.push(fenced("", &result));
        }
        if let Some(error) = object(run, "error") {
            content.push(plain(format!(
                "**{}**: {}",
                text(error, "type"),
                text(error, "message")
            )));
        }
        let calls = count(run, "calls_total").unwrap_or(0);
        if calls > self.nested_calls.len() as u64 {
            content.push(plain(format!(
                "[The script made {calls} calls. The chat in Refact shows all of them.]"
            )));
        }
        for result in &self.results {
            content.extend(result.images.iter().cloned().map(ToolContent::Block));
            if result.deferred {
                content.push(plain(TOO_LARGE));
            }
        }
        content
    }
}

/// The names of files in the project, as many as somebody may want to read.
fn names(root: &Path, files: &[Location]) -> String {
    let shown = files.iter().take(NAMES);
    let shown: Vec<_> = shown
        .map(|file| format!("`{}`", relative(root, &file.path)))
        .collect();
    let mut names = shown.join(", ");
    if files.len() > NAMES {
        names.push_str(&format!(" and {} more", files.len() - NAMES));
    }
    names
}

fn show_file(file: &FilePart) -> [ToolContent; 2] {
    let range = match (file.line, file.last_line) {
        (Some(first), Some(last)) => format!(":{first}-{last}"),
        (Some(first), None) => format!(":{first}"),
        _ => String::new(),
    };
    let language = Path::new(&file.name)
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default();
    [
        plain(format!("`{}{range}`", file.name)),
        fenced(language, &bounded(&file.text, TEXT_LIMIT)),
    ]
}

/// A table, chart or text that a script showed, as Markdown.
pub(super) fn display(display: &Value) -> String {
    let mut shown = match string(display, "title") {
        Some(title) => format!("**{title}**\n\n"),
        None => String::new(),
    };
    if let Some(text) = string(display, "text") {
        shown.push_str(&bounded(&text, TEXT_LIMIT));
        return shown;
    }
    let cell = |value: &Value| match value {
        Value::Null => String::new(),
        Value::String(text) => text.replace('|', "\\|").replace('\n', " "),
        other => other.to_string(),
    };
    let row = |cells: &[Value]| {
        let cells: Vec<_> = cells.iter().map(cell).collect();
        format!("| {} |\n", cells.join(" | "))
    };
    let columns = list(display, "columns");
    shown.push_str(&row(columns));
    shown.push_str(&format!("|{}\n", " --- |".repeat(columns.len())));
    let rows = list(display, "rows");
    for cells in rows.iter().take(TABLE_ROWS) {
        shown.push_str(&row(cells
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()));
    }
    let total = count(display, "rows_total").unwrap_or(rows.len() as u64);
    let hidden = total.saturating_sub(rows.len().min(TABLE_ROWS) as u64);
    if hidden > 0 {
        shown.push_str(&format!("\n{hidden} more rows"));
    }
    shown
}
