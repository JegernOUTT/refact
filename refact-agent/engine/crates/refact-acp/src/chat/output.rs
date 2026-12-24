//! Command output, and text that has to stay within bounds.

use std::collections::VecDeque;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::backend::Frame;
use crate::update::{Block, TaskState, ToolContent};

use super::wire::{count, flag, list, object, path, string, text};

/// What a client without a terminal sees of a running command.
pub(super) const LIVE_TAIL: usize = 8 * 1024;
/// As much as the engine keeps for a new subscriber.
const TAIL: usize = 256 * 1024;
pub(super) const TEXT_LIMIT: usize = 64 * 1024;
const LOST: &str = "\n[… some output is missing here …]\n";
/// Between the two streams in a shell result.
const NEXT_STREAM: &str = "```\n\nSTDERR\n```\n";

/// How much of a command's output a terminal shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Shown {
    pub bytes: u64,
    /// The next piece of the process's stream. The engine numbers them and keeps only the latest, so
    /// after a restart this is what tells old from new.
    pub next: u64,
}

/// A process the engine runs for a call.
#[derive(Default)]
pub(super) struct Process {
    /// The call that shows its output.
    pub call: Option<String>,
    pub command: String,
    pub cwd: Option<PathBuf>,
    pub foreground: bool,
    /// The engine confirmed that it runs.
    pub running: bool,
    pub exit: Option<Exit>,
    /// How the call's result says it ended, until the output stream says it too.
    pub settled: Option<Exit>,
    /// The end of the output.
    pub tail: String,
    /// The pieces of the stream in `tail`: the number after each, and its length.
    pieces: VecDeque<(u64, usize)>,
    /// Output is missing from `tail`.
    pub cut: bool,
    /// The number after the last piece of which a part is no longer in `tail`.
    gone: u64,
    /// The next sequence number to show. Zero without a stream.
    pub next: u64,
    /// All bytes that the command wrote, by the call's result.
    written: u64,
    /// The result is shortened for the model, or sorted by stream.
    edited: bool,
    /// The stream is over, whether or not it said how the process ended.
    lost: bool,
    /// The turn went by without its end.
    given_up: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Exit {
    pub code: Option<i32>,
    pub note: Option<&'static str>,
}

const STOPPED: &str = "[The command was stopped]";

impl Exit {
    fn state(self) -> TaskState {
        match (self.code, self.note) {
            (_, Some(STOPPED)) | (None, None) => TaskState::Stopped,
            (Some(0), None) => TaskState::Completed,
            _ => TaskState::Failed,
        }
    }

    fn in_words(self) -> Option<String> {
        self.note
            .map(str::to_owned)
            .or(self.code.map(|code| format!("[exit code {code}]")))
    }
}

/// `None` while it runs, and for a status this version does not know.
fn exit(process: &Value) -> Option<Exit> {
    let note = match text(process, "status") {
        "exited" => None,
        "failed" => Some("[The command could not be run]"),
        "killed" => Some(STOPPED),
        "timed_out" => Some("[The command timed out]"),
        _ => return None,
    };
    Some(Exit {
        code: process
            .get("exit_code")
            .and_then(Value::as_i64)
            .and_then(|code| i32::try_from(code).ok()),
        note,
    })
}

impl Process {
    /// From `exec_process_spawned`.
    pub fn spawned(process: &Value) -> Self {
        Self {
            command: text(process, "commandPreview").to_owned(),
            foreground: text(process, "mode") == "foreground",
            running: true,
            ..Self::default()
        }
    }

    /// From the result of the call that started it.
    pub fn recorded(exec: &Value) -> Self {
        Self {
            command: text(exec, "command").to_owned(),
            cwd: path(exec, "cwd"),
            foreground: text(exec, "mode") == "foreground",
            ..Self::default()
        }
    }

    /// From the note about a returning client.
    pub fn recalled(foreground: bool) -> Self {
        Self {
            foreground,
            ..Self::default()
        }
    }

    /// `None` for a recorded process that the engine has not confirmed.
    pub fn state(&self) -> Option<TaskState> {
        match self.running {
            true => Some(TaskState::Running),
            false => self.exit.map(Exit::state),
        }
    }

    /// Whether a recorded process can still be running.
    pub fn may_run(&self, exec: &Value) -> bool {
        !self.foreground && exit(exec).is_none()
    }

    /// From `process_completed`. The stream may still bring the rest of the output.
    pub fn ended(&mut self, event: &Value) {
        self.settled = exit(event).or(self.settled);
    }

    /// The output that a terminal lacks.
    pub fn after(&self, shown: Shown) -> String {
        let (new, misses) = if self.next > 0 {
            let pieces = self.pieces.iter().rev();
            let new = pieces.take_while(|(end, _)| *end > shown.next);
            let new = new.map(|(_, length)| length).sum();
            (new, self.gone > shown.next)
        } else {
            let new = self.written.saturating_sub(shown.bytes);
            if new > 0 && shown.bytes > 0 && self.edited {
                return format!("{LOST}{}", self.tail);
            }
            let new = usize::try_from(new).unwrap_or(usize::MAX);
            (new, self.gone > 0 && new > self.tail.len())
        };
        let start = self.tail.len().saturating_sub(new);
        let text = self.tail.get(start..).unwrap_or(&self.tail);
        if misses && !text.starts_with(LOST) {
            return format!("{LOST}{text}");
        }
        text.to_owned()
    }

    pub fn learn(&mut self, exec: &Value) {
        if let Some(command) = string(exec, "command") {
            self.command = command;
        }
        self.cwd = path(exec, "cwd").or(self.cwd.take());
    }

    pub fn apply(&mut self, frame: Frame) {
        match frame {
            Frame::Snapshot(state) => {
                if let Some(output) = object(&state, "output") {
                    let start = count(output, "start").unwrap_or(0);
                    if start > self.next || (self.next == 0 && flag(output, "truncated")) {
                        self.cut = true;
                        self.push(start.max(1), LOST);
                    }
                    self.chunks(output);
                }
                if let Some(process) = object(&state, "process") {
                    self.learn(process);
                    self.status(process);
                }
            }
            Frame::Delta(change) => match text(&change, "type") {
                "output" => self.chunks(&change),
                "status" => {
                    if let Some(process) = object(&change, "process") {
                        self.status(process);
                    }
                }
                _ => {}
            },
            Frame::Stale(_) => {}
            Frame::Closed(_) => {
                self.running = false;
                self.lost = true;
                // A foreground command still gets its result.
                let unknown = Exit {
                    code: None,
                    note: None,
                };
                self.exit = self
                    .exit
                    .or(self.settled)
                    .or((!self.foreground).then_some(unknown));
            }
        }
    }

    fn status(&mut self, process: &Value) {
        self.exit = exit(process);
        self.running = self.exit.is_none();
    }

    fn chunks(&mut self, output: &Value) {
        for chunk in list(output, "chunks") {
            let Some(seq) = count(chunk, "seq") else {
                continue;
            };
            let text = text(chunk, "text");
            // Raw chunks are numbered by byte, transcript chunks by number.
            let end = count(chunk, "offset").unwrap_or(seq + 1);
            if seq >= self.next {
                self.push(end, text);
            } else if end > self.next && count(chunk, "offset").is_some() {
                let known = usize::try_from(self.next - seq).unwrap_or(usize::MAX);
                self.push(end, text.get(known..).unwrap_or_default());
            }
            self.next = self.next.max(end);
        }
        self.next = self.next.max(count(output, "next").unwrap_or(0));
    }

    /// `end` is the number after the piece.
    fn push(&mut self, end: u64, piece: &str) {
        self.tail.push_str(piece);
        self.pieces.push_back((end, piece.len()));
        // Cut rarely, so that a line costs as much as it is long.
        if self.tail.len() > 2 * TAIL {
            self.shorten(TAIL);
        }
    }

    /// Keeps the end of the output only.
    pub fn shorten(&mut self, limit: usize) {
        let kept = tail(&self.tail, limit).to_owned();
        let mut gone = self.tail.len() - kept.len();
        self.cut |= gone > 0;
        self.tail = kept;
        while let Some((end, length)) = self.pieces.front_mut().filter(|_| gone > 0) {
            self.gone = *end;
            if *length > gone {
                *length -= gone;
                break;
            }
            gone -= *length;
            self.pieces.pop_front();
        }
        self.pieces.shrink_to(2 * self.pieces.len());
    }

    /// The memory that the output takes.
    pub fn size(&self) -> usize {
        self.tail.len() + self.pieces.len() * size_of::<(u64, usize)>()
    }

    /// Takes over the end of the output from the call's result, which can overtake the stream.
    pub fn settle(&mut self, exec: &Value, result: &str) {
        self.learn(exec);
        let Some(exit) = exit(exec).filter(|_| self.exit.is_none()) else {
            return;
        };
        self.settled = Some(exit);
        let output = command_output(result);
        let shown = self.tail.trim_end();
        let missing = match output.strip_prefix(shown) {
            Some(missing) if !self.cut => missing,
            // Interleaved or shortened differently: wait for the stream.
            _ => {
                if self.lost {
                    self.finish();
                }
                return;
            }
        };
        let already = &self.tail[shown.len()..];
        let missing = missing.strip_prefix(already).unwrap_or(missing).to_owned();
        self.finish();
        self.push(self.next + 1, &missing);
        let recorded = output.len() as u64;
        let written = object(exec, "transcript");
        let written = written.and_then(|sizes| count(sizes, "total_bytes_appended"));
        self.written = written.unwrap_or(recorded);
        self.edited = self.written != recorded || result.contains(NEXT_STREAM);
    }

    /// Whether the call has to wait with its own end, because its report has overtaken the output.
    pub fn is_awaited(&self) -> bool {
        self.foreground && self.running && !self.given_up
    }

    /// The turn is over, so nothing more is waited for.
    pub fn finish(&mut self) {
        self.given_up = true;
        if self.exit.is_none() && self.settled.is_some() {
            self.exit = self.settled;
            self.running = false;
        }
    }

    /// For a client without a terminal: the end of the output, and how the command ended. `None` as
    /// long as there is nothing to see, and when the output was forgotten.
    pub fn live_view(&self) -> Option<ToolContent> {
        if self.cut && self.tail.is_empty() {
            return None;
        }
        let mut shown = tail(&self.tail, LIVE_TAIL).to_owned();
        if shown.len() < self.tail.len() || self.cut {
            shown.insert_str(0, "…\n");
        }
        // The call itself says that a foreground command succeeded.
        let exit = self
            .exit
            .filter(|exit| !self.foreground || exit.state() != TaskState::Completed);
        if let Some(end) = exit.and_then(Exit::in_words) {
            if !shown.is_empty() && !shown.ends_with('\n') {
                shown.push('\n');
            }
            shown.push_str(&end);
        }
        (!shown.is_empty()).then(|| fenced("console", &shown))
    }
}

/// The output within a shell result, which wraps it for the model.
pub(super) fn command_output(result: &str) -> String {
    let mut rest = result;
    while rest.starts_with("⚠️ Worktree scope:") {
        rest = rest.split_once('\n').map_or("", |(_, rest)| rest);
    }
    let end = ["\n\nThe command was running ", "\n\n⚠️ The command "]
        .iter()
        .filter_map(|status| rest.rfind(status))
        .max();
    let body = &rest[..end.unwrap_or(rest.len())];
    if body == "Nothing in STDOUT/STDERR" {
        return String::new();
    }
    let mut streams = String::new();
    let mut body = body;
    for name in ["STDOUT\n```\n", "STDERR\n```\n"] {
        let Some(stream) = body.strip_prefix(name) else {
            continue;
        };
        let stop = stream
            .find(NEXT_STREAM)
            .or_else(|| stream.rfind("```"))
            .unwrap_or(stream.len());
        streams.push_str(&stream[..stop]);
        body = stream[stop..].trim_start_matches("```").trim_start();
    }
    if streams.is_empty() {
        body.to_owned()
    } else {
        streams
    }
}

/// The last `limit` bytes, from a line start if there is one.
pub(super) fn tail(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let mut start = text.len() - limit;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    let tail = &text[start..];
    match tail.find('\n') {
        Some(line) if line + 1 < tail.len() => &tail[line + 1..],
        _ => tail,
    }
}

pub(super) fn head(text: &str, limit: usize) -> &str {
    let mut end = text.len().min(limit);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Says so when it leaves something out.
pub fn bounded(text: &str, limit: usize) -> String {
    let head = head(text, limit);
    if head.len() == text.len() {
        return text.to_owned();
    }
    format!(
        "{head}\n[… {} more bytes. The chat in Refact has the full text.]",
        text.len() - head.len()
    )
}

/// One line of at most `limit` characters.
pub(super) fn clip(text: &str, limit: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= limit {
        return line;
    }
    line.chars().take(limit - 1).chain(['…']).collect()
}

pub(super) fn plain(text: impl Into<String>) -> ToolContent {
    ToolContent::Block(Block::Text(text.into()))
}

/// A Markdown code block that its own text cannot close.
pub(crate) fn fenced(language: &str, text: &str) -> ToolContent {
    let mut ticks = 3;
    for run in text.split(|c| c != '`') {
        ticks = ticks.max(run.len() + 1);
    }
    let fence = "`".repeat(ticks);
    let end = if text.is_empty() || text.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    plain(format!("{fence}{language}\n{text}{end}{fence}"))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn shell_results_lose_what_is_meant_for_the_model() {
        for (result, output) in [
            (
                "⚠️ Worktree scope: shell cwd/workdir is enforced as '/w'\nhello\n\n\n\
                 The command was running 0.012s, finished with exit code 0\n",
                "hello\n",
            ),
            (
                "STDOUT\n```\nout\n```\n\nSTDERR\n```\nerr ```\n```\n\n\
                 The command was running 0.012s, finished with exit code 1\n",
                "out\nerr ```\n",
            ),
            (
                "Nothing in STDOUT/STDERR\n\n\
                 The command was running 0.012s, finished with exit code 0\n",
                "",
            ),
            ("Denied by policy: rm", "Denied by policy: rm"),
        ] {
            assert_eq!(command_output(result), output);
        }
    }

    #[test]
    fn a_code_block_survives_its_content() {
        assert_eq!(
            fenced("console", "a ```` b"),
            plain("`````console\na ```` b\n`````")
        );
    }

    #[test]
    fn bounded_text_says_what_is_missing() {
        assert_eq!(bounded("héllo", 10), "héllo");
        assert_eq!(
            bounded("héllo", 2),
            "h\n[… 5 more bytes. The chat in Refact has the full text.]"
        );
        assert_eq!(tail("one\ntwo\nthree", 7), "three");
    }

    #[test]
    fn repeated_and_overlapping_output_is_shown_once() {
        let mut process = Process::default();
        let chunk = |seq: u64, text: &str| {
            json!({"seq": seq, "stream": "combined", "text": text,
                "offset": seq + text.len() as u64})
        };
        let snapshot = |start: u64, next: u64, chunks: Vec<Value>, truncated: bool| {
            Frame::Snapshot(json!({
                "process": {"process_id": "p", "status": "running", "command": "make"},
                "output": {"mode": "raw", "start": start, "next": next, "chunks": chunks,
                    "truncated": truncated},
            }))
        };
        let after = |process: &Process, next: u64| {
            let bytes = next;
            process.after(Shown {
                bytes,
                next,
            })
        };
        process.apply(snapshot(0, 3, vec![chunk(0, "abc")], false));
        assert!(process.running);
        process.apply(snapshot(0, 6, vec![chunk(0, "abcdef")], false));
        assert_eq!(after(&process, 3), "def");
        process.apply(Frame::Delta(
            json!({"type": "output", "chunks": [chunk(6, "g")], "next": 7}),
        ));
        assert_eq!(after(&process, 6), "g");
        assert_eq!(after(&process, 7), "");
        // The engine dropped bytes 7 to 9 before this client saw them.
        process.apply(snapshot(10, 11, vec![chunk(10, "k")], true));
        assert_eq!(process.tail, format!("abcdefg{LOST}k"));
        assert_eq!(after(&process, 7), format!("{LOST}k"));
        assert_eq!(after(&process, 10), "k", "one that saw them misses nothing");
        let status = json!({"type": "status", "process": {"status": "rebooting"}});
        process.apply(Frame::Delta(status));
        assert!(process.running, "an unknown status is not an end");
    }

    #[test]
    fn output_of_which_only_the_end_was_kept_says_so() {
        let mut process = Process::default();
        let chunk = json!({"seq": 0, "stream": "stdout", "text": "one\ntwo\n"});
        process.apply(Frame::Delta(
            json!({"type": "output", "chunks": [chunk], "next": 1}),
        ));
        process.shorten(4);
        assert_eq!(process.after(Shown::default()), format!("{LOST}two\n"));
        let all = Shown {
            bytes: 8,
            next: 1,
        };
        assert_eq!(process.after(all), "");
    }

    #[test]
    fn a_result_that_overtakes_the_stream_brings_the_rest_of_the_output() {
        let exec = json!({"status": "exited", "exit_code": 2, "command": "make", "cwd": "/w"});
        let mut process = Process {
            tail: "one\n".into(),
            running: true,
            ..Process::default()
        };
        process.settle(&exec, "one\ntwo\n");
        assert_eq!(process.tail, "one\ntwo\n");
        assert_eq!(process.exit.unwrap().code, Some(2));

        let mut interleaved = Process {
            tail: "err\nout\n".into(),
            running: true,
            ..Process::default()
        };
        interleaved.settle(&exec, "out\nerr\n");
        assert_eq!(interleaved.tail, "err\nout\n");
        assert_eq!(interleaved.exit, None, "the stream still brings the rest");
        interleaved.finish();
        assert_eq!(interleaved.exit.unwrap().code, Some(2));
    }
}
