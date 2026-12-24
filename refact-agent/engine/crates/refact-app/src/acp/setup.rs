//! `refact acp setup`: adds Refact to an editor's list of ACP agents.
//!
//! The files belong to the user. Only the text of our own entry changes, and whatever is unclear is
//! refused.

use std::ffi::OsString;
use std::io::{ErrorKind, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::json;

use super::jsonc::{self, Member, Node, Object, Value};
use crate::daemon::lock;

const NAME: &str = "Refact";
const SERVERS: &str = "agent_servers";
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Client {
    JetBrains,
    Zed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupAction {
    Add { replace: bool },
    Check,
    Remove,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupOptions {
    pub client: Client,
    pub action: SetupAction,
    pub command: Option<PathBuf>,
    pub file: Option<PathBuf>,
    pub json: bool,
}

pub fn parse_args(args: &[OsString]) -> Result<SetupOptions, String> {
    let (mut client, mut command, mut file) = (None, None, None);
    let (mut check, mut remove, mut replace, mut json) = (false, false, false, false);
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.to_string_lossy().as_ref() {
            "--client" => {
                client = Some(match args.next().and_then(|value| value.to_str()) {
                    Some("jetbrains") => Client::JetBrains,
                    Some("zed") => Client::Zed,
                    _ => return Err("--client requires jetbrains or zed".into()),
                })
            }
            "--command" => command = Some(super::path_value("--command", args.next())?),
            "--file" => file = Some(super::path_value("--file", args.next())?),
            "--check" => check = true,
            "--remove" => remove = true,
            "--replace" => replace = true,
            "--json" => json = true,
            other => return Err(format!("unexpected acp setup argument `{other}`")),
        }
    }
    let action = match (check, remove) {
        (true, true) => return Err("--check and --remove exclude each other".into()),
        (true, false) => SetupAction::Check,
        (false, true) if replace => {
            return Err("--remove takes no --replace: it removes only its own entry".into())
        }
        (false, true) => SetupAction::Remove,
        (false, false) => SetupAction::Add {
            replace,
        },
    };
    Ok(SetupOptions {
        client: client.ok_or("--client jetbrains|zed is required")?,
        action,
        command,
        file,
        json,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Added,
    Updated,
    Unchanged,
    Removed,
    Absent,
    Conflict,
}

impl Status {
    fn name(self) -> &'static str {
        match self {
            Self::Added => "added",
            Self::Updated => "updated",
            Self::Unchanged => "unchanged",
            Self::Removed => "removed",
            Self::Absent => "absent",
            Self::Conflict => "conflict",
        }
    }
}

#[derive(Debug, PartialEq)]
struct Outcome {
    status: Status,
    /// The command of the entry; for an entry that is not there yet, what an add would write.
    command: Option<String>,
}

#[derive(Debug, PartialEq)]
struct SetupError {
    kind: &'static str,
    message: String,
}

fn error(kind: &'static str, message: impl Into<String>) -> SetupError {
    SetupError {
        kind,
        message: message.into(),
    }
}

pub fn run(options: SetupOptions) -> i32 {
    let file = options
        .file
        .clone()
        .map_or_else(|| default_file(options.client), Ok);
    let done = file.and_then(|file| Ok((apply(&options, &file)?, file)));
    let (code, answer) = match &done {
        Ok((outcome, file)) => {
            let refused =
                outcome.status == Status::Conflict && options.action != SetupAction::Check;
            let answer = json!({
                "ok": true,
                "status": outcome.status.name(),
                "file": file.to_string_lossy(),
                "command": outcome.command,
            });
            (i32::from(refused), answer)
        }
        Err(error) => {
            let answer = json!({
                "ok": false,
                "error": error.message,
                "kind": error.kind,
                "exit_code": 1,
            });
            (1, answer)
        }
    };
    if options.json {
        let _ = writeln!(std::io::stdout(), "{answer}");
        return code;
    }
    match done {
        Ok((outcome, file)) => {
            let text = describe(options.action, &outcome, &file);
            if code == 0 {
                let _ = writeln!(std::io::stdout(), "{text}");
            } else {
                eprintln!("{text}");
            }
        }
        Err(error) => eprintln!("error: {}", error.message),
    }
    code
}

fn describe(action: SetupAction, outcome: &Outcome, file: &Path) -> String {
    let file = file.display();
    let command = outcome.command.as_deref().unwrap_or("no command");
    match (action, outcome.status) {
        (_, Status::Added) => format!("Added Refact to {file}, starting {command}"),
        (SetupAction::Check, Status::Updated) => {
            format!("Refact in {file} starts {command}; adding it again would change that")
        }
        (_, Status::Updated) => format!("Refact in {file} now starts {command}"),
        (_, Status::Unchanged) => format!("Refact is set up in {file}"),
        (_, Status::Removed) => format!("Removed Refact from {file}"),
        (_, Status::Absent) => format!("Refact is not set up in {file}"),
        (_, Status::Conflict) => format!(
            "{file} has an entry named {NAME} that this command did not add ({command}); --replace overwrites it"
        ),
    }
}

fn default_file(client: Client) -> Result<PathBuf, SetupError> {
    let path = match client {
        Client::JetBrains => dirs::home_dir().map(|home| home.join(".jetbrains").join("acp.json")),
        Client::Zed => zed_config_dir().map(|dir| dir.join("settings.json")),
    };
    path.ok_or_else(|| error("not_writable", "the home directory is unknown; use --file"))
}

/// As in Zed's `crates/paths`.
fn zed_config_dir() -> Option<PathBuf> {
    if cfg!(windows) {
        dirs::config_dir().map(|dir| dir.join("Zed"))
    } else if cfg!(target_os = "macos") {
        dirs::home_dir().map(|home| home.join(".config").join("zed"))
    } else {
        std::env::var_os("FLATPAK_XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(dirs::config_dir)
            .map(|dir| dir.join("zed"))
    }
}

fn apply(options: &SetupOptions, path: &Path) -> Result<Outcome, SetupError> {
    if options.action == SetupAction::Remove {
        return edit(path, remove);
    }
    let command = command_line(options.command.as_deref())?;
    match options.action {
        SetupAction::Add {
            replace,
        } => {
            verify(Path::new(&command))?;
            if belongs_to_an_editor(Path::new(&command)) {
                eprintln!(
                    "warning: {command} belongs to an editor or its plugin and may vanish with the next update; prefer an installed refact"
                );
            }
            edit(path, |text| add(text, options.client, &command, replace))
        }
        _ => {
            let file = ConfigFile::read(path)?;
            let (outcome, _) = add(file.text()?, options.client, &command, false)?;
            Ok(match outcome.status {
                Status::Added => Outcome {
                    status: Status::Absent,
                    ..outcome
                },
                Status::Updated => Outcome {
                    status: Status::Updated,
                    command: current_command(file.text()?)?,
                },
                _ => outcome,
            })
        }
    }
}

fn edit(
    path: &Path,
    change: impl FnOnce(&str) -> Result<(Outcome, Option<String>), SetupError>,
) -> Result<Outcome, SetupError> {
    let lock_path = crate::daemon::paths::cache_root().join("acp-setup.lock");
    let not_locked = |e: std::io::Error| {
        error(
            "not_writable",
            format!("cannot lock {}: {e}", lock_path.display()),
        )
    };
    let mut lock_file = lock::open_lock(&lock_path).map_err(not_locked)?;
    let _held = lock::lock_blocking(&mut lock_file).map_err(not_locked)?;
    let file = ConfigFile::read(path)?;
    let (outcome, text) = change(file.text()?)?;
    if let Some(text) = text {
        file.replace(&text)?;
    }
    Ok(outcome)
}

/// How the file is written, so that what is added looks like the rest.
struct Style {
    newline: &'static str,
    unit: String,
}

fn line_start(text: &str, at: usize) -> usize {
    text[..at].rfind('\n').map_or(0, |newline| newline + 1)
}

fn is_blank(text: &str) -> bool {
    text.chars().all(|c| matches!(c, ' ' | '\t' | '\r'))
}

/// The indentation of the line that `at` is in.
fn indent(text: &str, at: usize) -> &str {
    let line = &text[line_start(text, at)..];
    &line[..line.len() - line.trim_start_matches([' ', '\t']).len()]
}

fn begins_line(text: &str, at: usize) -> bool {
    is_blank(&text[line_start(text, at)..at])
}

impl Style {
    fn of(text: &str, root: Option<&Object>) -> Self {
        let first = root.and_then(|root| root.members.first());
        let unit = first
            .filter(|member| begins_line(text, member.span.start))
            .map(|member| indent(text, member.span.start))
            .filter(|indent| !indent.is_empty())
            .unwrap_or("  ");
        Self {
            newline: if text.contains("\r\n") { "\r\n" } else { "\n" },
            unit: unit.to_owned(),
        }
    }

    /// `{` and `}` around `members`, closed at `indent`.
    fn object(&self, members: &[String], indent: &str) -> String {
        let Self {
            newline,
            unit,
        } = self;
        let members = members.join(&format!(",{newline}{indent}{unit}"));
        format!("{{{newline}{indent}{unit}{members}{newline}{indent}}}")
    }
}

fn quoted(text: &str) -> String {
    serde_json::Value::from(text).to_string()
}

fn entry_members(client: Client, command: &str) -> Vec<String> {
    let mut members = vec![
        format!("\"command\": {}", quoted(command)),
        "\"args\": [\"acp\"]".to_owned(),
    ];
    match client {
        // Gives the agent the IDE's own tools. The user's MCP servers are passed on by default.
        Client::JetBrains => members.push("\"use_idea_mcp\": true".to_owned()),
        Client::Zed => members.insert(0, "\"type\": \"custom\"".to_owned()),
    }
    members
}

fn invalid(message: impl std::fmt::Display) -> SetupError {
    error("invalid_json", format!("the file is not valid: {message}"))
}

fn root_object(node: &Node) -> Result<&Object, SetupError> {
    node.as_object()
        .ok_or_else(|| invalid("it must contain a JSON object"))
}

fn servers(root: &Object) -> Result<Option<&Node>, SetupError> {
    let Some((_, member)) = root.get(SERVERS).map_err(invalid)? else {
        return Ok(None);
    };
    match member.value.as_object() {
        Some(_) => Ok(Some(&member.value)),
        None => Err(invalid(format!("\"{SERVERS}\" must be an object"))),
    }
}

/// The index of our entry among its siblings, and the entry.
fn find_entry(root: &Object) -> Result<Option<(&Object, usize, &Member)>, SetupError> {
    let Some(servers) = servers(root)?.and_then(Node::as_object) else {
        return Ok(None);
    };
    let entry = servers.get(NAME).map_err(invalid)?;
    Ok(entry.map(|(index, member)| (servers, index, member)))
}

struct Entry<'a> {
    command: Option<&'a Node>,
    ours: bool,
}

impl<'a> Entry<'a> {
    fn of(node: &'a Node) -> Result<Self, SetupError> {
        let Some(entry) = node.as_object() else {
            return Ok(Self {
                command: None,
                ours: false,
            });
        };
        let field = |key| Ok(entry.get(key).map_err(invalid)?.map(|(_, m)| &m.value));
        let command = field("command")?.filter(|value| value.as_str().is_some());
        let args = field("args")?;
        let runs_acp = args.is_some_and(|args| match &args.value {
            Value::Array(args) => args.first().and_then(Node::as_str) == Some("acp"),
            _ => false,
        });
        // A JetBrains IDE can run the command elsewhere, such as in WSL. Paths of this system mean
        // nothing there.
        let runs_here = field("execution_environment")?.is_none_or(is_local);
        Ok(Self {
            command,
            ours: runs_acp && runs_here && command.and_then(Node::as_str).is_some_and(is_refact),
        })
    }

    fn command_text(&self) -> Option<String> {
        self.command.and_then(Node::as_str).map(str::to_owned)
    }
}

fn is_local(environment: &Node) -> bool {
    environment
        .as_object()
        .and_then(|environment| environment.get("type").ok().flatten())
        .is_some_and(|(_, kind)| kind.value.as_str() == Some("local"))
}

fn is_refact(command: &str) -> bool {
    let name = command.rsplit(['/', '\\']).next().unwrap_or_default();
    name == "refact" || name.eq_ignore_ascii_case("refact.exe")
}

fn same_command(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        let plain = |path: &str| path.trim_start_matches(r"\\?\").replace('/', "\\");
        plain(a).eq_ignore_ascii_case(&plain(b))
    } else {
        a == b
    }
}

fn current_command(text: &str) -> Result<Option<String>, SetupError> {
    let Some(node) = jsonc::parse(text).map_err(invalid)? else {
        return Ok(None);
    };
    match find_entry(root_object(&node)?)? {
        Some((_, _, member)) => Ok(Entry::of(&member.value)?.command_text()),
        None => Ok(None),
    }
}

fn splice(text: &str, range: Range<usize>, new: &str) -> String {
    [&text[..range.start], new, &text[range.end..]].concat()
}

/// What adding does, and the new text of the file when that changes it.
fn add(
    text: &str,
    client: Client,
    command: &str,
    replace: bool,
) -> Result<(Outcome, Option<String>), SetupError> {
    let done = |status, command: Option<String>, text| {
        Ok((
            Outcome {
                status,
                command,
            },
            text,
        ))
    };
    let node = jsonc::parse(text).map_err(invalid)?;
    let root = node.as_ref().map(root_object).transpose()?;
    let style = Style::of(text, root);
    let members = entry_members(client, command);
    let (Some(node), Some(root)) = (&node, root) else {
        let entry = format!(
            "\"{NAME}\": {}",
            style.object(&members, &style.unit.repeat(2))
        );
        let servers = format!("\"{SERVERS}\": {}", style.object(&[entry], &style.unit));
        let file = style.object(&[servers], "") + style.newline;
        // Comments may be all there is.
        let separator = if text.trim_start_matches('\u{feff}').trim().is_empty() {
            ""
        } else {
            style.newline
        };
        let new = format!("{}{separator}{file}", text.trim_end());
        return done(Status::Added, Some(command.to_owned()), Some(new));
    };
    if let Some((_, _, member)) = find_entry(root)? {
        let entry = Entry::of(&member.value)?;
        let current = entry.command_text();
        return match entry.command.filter(|_| entry.ours) {
            Some(_)
                if current
                    .as_deref()
                    .is_some_and(|it| same_command(it, command)) =>
            {
                done(Status::Unchanged, current, None)
            }
            Some(old) => done(
                Status::Updated,
                Some(command.to_owned()),
                Some(splice(text, old.span.clone(), &quoted(command))),
            ),
            None if replace => {
                let new = style.object(&members, indent(text, member.span.start));
                done(
                    Status::Updated,
                    Some(command.to_owned()),
                    Some(splice(text, member.value.span.clone(), &new)),
                )
            }
            None => done(Status::Conflict, current, None),
        };
    }
    let new = match servers(root)? {
        Some(servers) => insert(text, servers, &style, NAME, |indent| {
            style.object(&members, indent)
        }),
        None => insert(text, node, &style, SERVERS, |indent| {
            let inner = format!("{indent}{}", style.unit);
            let entry = format!("\"{NAME}\": {}", style.object(&members, &inner));
            style.object(&[entry], indent)
        }),
    };
    done(Status::Added, Some(command.to_owned()), Some(new))
}

/// Adds a member to the object at `node`, after what is there.
fn insert(
    text: &str,
    node: &Node,
    style: &Style,
    key: &str,
    value: impl Fn(&str) -> String,
) -> String {
    let Some(object) = node.as_object() else {
        unreachable!("callers pass objects");
    };
    let newline = style.newline;
    let outer = indent(text, node.span.start);
    let last = object.members.last();
    let inner = object
        .members
        .iter()
        .find(|member| begins_line(text, member.span.start))
        .map_or_else(
            || format!("{outer}{}", style.unit),
            |member| indent(text, member.span.start).to_owned(),
        );
    let mut added = format!("{newline}{inner}\"{key}\": {}", value(&inner));
    if last.is_some_and(|last| last.comma_end.is_some()) {
        added.push(',');
    }
    let closing = node.span.end - 1;
    if !text[object.content_end..closing].contains('\n') {
        added.push_str(newline);
        added.push_str(outer);
    }
    let mut new = splice(text, object.content_end..object.content_end, &added);
    if let Some(last) = last.filter(|last| last.comma_end.is_none()) {
        new.insert(last.span.end, ',');
    }
    new
}

/// Removes our entry, with the comma and the lines it leaves behind.
fn remove(text: &str) -> Result<(Outcome, Option<String>), SetupError> {
    let outcome = |status, command| Outcome {
        status,
        command,
    };
    let node = jsonc::parse(text).map_err(invalid)?;
    let entry = match &node {
        Some(node) => find_entry(root_object(node)?)?,
        None => None,
    };
    let Some((servers, index, member)) = entry else {
        return Ok((outcome(Status::Absent, None), None));
    };
    let entry = Entry::of(&member.value)?;
    let command = entry.command_text();
    if !entry.ours {
        return Ok((outcome(Status::Conflict, command), None));
    }
    let mut range = member.span.start..member.comma_end.unwrap_or(member.span.end);
    let before = &text[..range.start];
    let after = &text[range.end..];
    let leading = before.len() - before.trim_end_matches([' ', '\t']).len();
    let trailing = after.len() - after.trim_start_matches([' ', '\t']).len();
    let line_end = after[trailing..]
        .strip_prefix("\r\n")
        .map(|_| 2)
        .or_else(|| after[trailing..].strip_prefix('\n').map(|_| 1));
    match (begins_line(text, range.start), line_end) {
        (true, Some(line_end)) => {
            range = range.start - leading..range.end + trailing + line_end;
        }
        (false, _) if leading > 0 => range.start -= leading,
        _ => range.end += trailing,
    }
    let mut new = splice(text, range, "");
    let orphaned = member.comma_end.is_none().then(|| index.checked_sub(1));
    if let Some(comma_end) = orphaned
        .flatten()
        .and_then(|previous| servers.members[previous].comma_end)
    {
        new.remove(comma_end - 1);
    }
    Ok((outcome(Status::Removed, command), Some(new)))
}

/// The command to write: the given one, or this binary under the most lasting path that leads to it.
fn command_line(given: Option<&Path>) -> Result<String, SetupError> {
    let command = match given {
        Some(command) => {
            if !command.is_absolute() {
                return Err(error("bad_command", "--command must be an absolute path"));
            }
            if !command.is_file() {
                return Err(error(
                    "bad_command",
                    format!("{} does not exist", command.display()),
                ));
            }
            command.to_path_buf()
        }
        None => {
            let running = crate::daemon::state::resolve_current_executable()
                .map_err(|e| error("bad_command", e))?;
            lasting_path(&running, &install_candidates(&running))
        }
    };
    let command = dunce::simplified(&command);
    let text = command.to_str().ok_or_else(|| {
        error(
            "bad_command",
            format!("{} is not valid Unicode", command.display()),
        )
    })?;
    if !is_refact(text) {
        return Err(error(
            "bad_command",
            format!("{text} is not named refact, so this command could not find its entry again"),
        ));
    }
    Ok(text.to_owned())
}

fn install_candidates(running: &Path) -> Vec<PathBuf> {
    let name = if cfg!(windows) {
        "refact.exe"
    } else {
        "refact"
    };
    let shared = dirs::home_dir().map(|home| home.join(".refact").join("bin").join(name));
    let path = std::env::var_os("PATH").unwrap_or_default();
    // Scoop keeps `apps/refact/current` next to the versions.
    let current = running
        .parent()
        .and_then(Path::parent)
        .map(|versions| versions.join("current").join(name));
    shared
        .into_iter()
        .chain(std::env::split_paths(&path).map(|dir| dir.join(name)))
        .chain(current)
        .collect()
}

fn lasting_path(running: &Path, candidates: &[PathBuf]) -> PathBuf {
    let resolved = running.canonicalize();
    candidates
        .iter()
        .find(|candidate| {
            candidate.is_absolute()
                && candidate
                    .canonicalize()
                    .is_ok_and(|path| resolved.as_ref().is_ok_and(|resolved| path == *resolved))
        })
        .cloned()
        .unwrap_or_else(|| running.to_path_buf())
}

fn belongs_to_an_editor(command: &Path) -> bool {
    let parts: Vec<_> = command
        .components()
        .filter_map(|part| part.as_os_str().to_str())
        .collect();
    let has = |name: &str| parts.iter().any(|part| part.eq_ignore_ascii_case(name));
    // On Linux, plugins are right below the folder of their IDE. Toolbox keeps the IDEs there too.
    has("JetBrains") || (has(".vscode") && has("extensions"))
}

/// An editor could not start a binary that has no `acp` command.
fn verify(command: &Path) -> Result<(), SetupError> {
    let same = |other: std::io::Result<PathBuf>| {
        other.is_ok_and(|other| command.canonicalize().is_ok_and(|command| command == other))
    };
    if same(std::env::current_exe().and_then(|exe| exe.canonicalize())) {
        return Ok(());
    }
    let failed = |reason: String| error("bad_command", format!("{} {reason}", command.display()));
    let mut child = Command::new(command)
        .args(["acp", "--help"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| failed(format!("cannot be started: {e}")))?;
    let deadline = Instant::now() + PROBE_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(failed("did not answer".into()));
            }
        }
    };
    let mut help = String::new();
    if let Some(mut stdout) = child.stdout.take() {
        let _ = std::io::Read::read_to_string(&mut stdout, &mut help);
    }
    if status.success() && help.starts_with("refact acp") {
        Ok(())
    } else {
        Err(failed("has no acp command; update Refact".into()))
    }
}

struct ConfigFile {
    /// Where the content is, behind any links.
    target: PathBuf,
    /// Absent when there is no file yet.
    content: Option<Vec<u8>>,
}

impl ConfigFile {
    fn read(path: &Path) -> Result<Self, SetupError> {
        let failed = |e: std::io::Error| {
            error(
                "not_writable",
                format!("cannot read {}: {e}", path.display()),
            )
        };
        match std::fs::symlink_metadata(path) {
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Ok(Self {
                    target: path.to_path_buf(),
                    content: None,
                })
            }
            Err(e) => return Err(failed(e)),
            Ok(_) => {}
        }
        let target = path.canonicalize().map_err(failed)?;
        let content = std::fs::read(&target).map_err(failed)?;
        Ok(Self {
            target,
            content: Some(content),
        })
    }

    fn text(&self) -> Result<&str, SetupError> {
        std::str::from_utf8(self.content.as_deref().unwrap_or_default())
            .map_err(|_| invalid("it is not UTF-8"))
    }

    fn replace(&self, text: &str) -> Result<(), SetupError> {
        let failed = |e: std::io::Error| {
            error(
                "not_writable",
                format!("cannot write {}: {e}", self.target.display()),
            )
        };
        let changed = || {
            error(
                "changed_concurrently",
                format!("{} was changed meanwhile; try again", self.target.display()),
            )
        };
        let dir = self
            .target
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        if self.content.is_none() {
            std::fs::create_dir_all(dir).map_err(failed)?;
        }
        let mut new = tempfile::NamedTempFile::new_in(dir).map_err(failed)?;
        new.write_all(text.as_bytes()).map_err(failed)?;
        if self.content.is_some() {
            // A rename would replace even a file that is write-protected.
            let old = std::fs::OpenOptions::new()
                .write(true)
                .open(&self.target)
                .map_err(failed)?;
            let permissions = old.metadata().map_err(failed)?.permissions();
            new.as_file().set_permissions(permissions).map_err(failed)?;
        }
        new.as_file().sync_all().map_err(failed)?;
        match &self.content {
            Some(content) => {
                if std::fs::read(&self.target).map_err(failed)? != *content {
                    return Err(changed());
                }
                new.persist(&self.target).map_err(|e| failed(e.error))?;
            }
            None => {
                new.persist_noclobber(&self.target)
                    .map_err(|e| match e.error.kind() {
                        ErrorKind::AlreadyExists => changed(),
                        _ => failed(e.error),
                    })?;
            }
        }
        if std::fs::read(&self.target).map_err(failed)? != text.as_bytes() {
            return Err(changed());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMMAND: &str = "/opt/refact/bin/refact";

    fn added(text: &str, client: Client) -> String {
        let (outcome, new) = add(text, client, COMMAND, false).unwrap();
        assert_eq!(outcome.status, Status::Added, "{text}");
        assert_eq!(outcome.command.as_deref(), Some(COMMAND));
        let new = new.unwrap();
        let (again, nothing) = add(&new, client, COMMAND, false).unwrap();
        assert_eq!((again.status, nothing), (Status::Unchanged, None), "{new}");
        new
    }

    fn removed(text: &str) -> String {
        let (outcome, new) = remove(text).unwrap();
        assert_eq!(outcome.status, Status::Removed);
        let new = new.unwrap();
        assert_eq!(remove(&new).unwrap().0.status, Status::Absent);
        new
    }

    #[test]
    fn a_missing_or_blank_file_gets_only_our_entry() {
        let expected = "{\n  \"agent_servers\": {\n    \"Refact\": {\n      \"command\": \"/opt/refact/bin/refact\",\n      \"args\": [\"acp\"],\n      \"use_idea_mcp\": true\n    }\n  }\n}\n";
        assert_eq!(added("", Client::JetBrains), expected);
        assert_eq!(added(" \n\n", Client::JetBrains), expected);
        assert_eq!(
            added("\u{feff}", Client::JetBrains),
            format!("\u{feff}{expected}")
        );
        let commented = added("// mine\r\n", Client::Zed);
        assert!(commented.starts_with("// mine\r\n{\r\n"), "{commented}");
        assert!(commented.contains("\"type\": \"custom\",\r\n      \"command\""));
        assert_eq!(
            commented.matches('\n').count(),
            commented.matches("\r\n").count()
        );
        assert!(!commented.contains("use_idea_mcp"));
    }

    #[test]
    fn an_added_entry_leaves_every_other_byte_and_can_be_taken_out_again() {
        let entry = |indent: &str, newline: &str| {
            [
                "\"Refact\": {",
                "\t\"command\": \"/opt/refact/bin/refact\",",
                "\t\"args\": [\"acp\"],",
                "\t\"use_idea_mcp\": true",
                "}",
            ]
            .map(|line| format!("{newline}{indent}{}", line.replace('\t', "    ")))
            .concat()
        };
        for newline in ["\n", "\r\n"] {
            for (before, comma, middle, after) in [
                // A comment after the last agent stays with it.
                (
                    "\u{feff}// top\n{\n    \"agent_servers\": {\n        \"Other\": {\"command\": \"x\"}",
                    ",",
                    " // keep, \"Refact\"",
                    "\n    }, /* } */\n    \"z\": [1,2 , 3]\n}",
                ),
                // Trailing commas are this file's style.
                (
                    "{\n    \"agent_servers\": {\n        \"Other\": {},",
                    "",
                    "",
                    "\n    },\n}\n\n",
                ),
            ] {
                let lines = |text: &str| text.replace('\n', newline);
                let (before, middle, after) = (lines(before), lines(middle), lines(after));
                let original = format!("{before}{middle}{after}");
                let trailing = if comma.is_empty() { "," } else { "" };
                let entry = entry("        ", newline);
                let new = added(&original, Client::JetBrains);
                assert_eq!(new, format!("{before}{comma}{middle}{entry}{trailing}{after}"));
                assert_eq!(removed(&new), original);
            }
        }
    }

    #[test]
    fn compact_and_empty_objects_are_extended() {
        for (text, starts, ends) in [
            (
                "{}",
                "{\n  \"agent_servers\": {\n    \"Refact\"",
                "\n    }\n  }\n}",
            ),
            (
                "{\"agent_servers\":{}}",
                "{\"agent_servers\":{\n  \"Refact\"",
                "\n  }\n}}",
            ),
            (
                "{\"agent_servers\": {\"a\": {}}, \"b\": 1}",
                "{\"agent_servers\": {\"a\": {},\n  \"Refact\"",
                "\n  }\n}, \"b\": 1}",
            ),
            (
                "{\n\t\"theme\": \"x\"\n}",
                "{\n\t\"theme\": \"x\",\n\t\"agent_servers\": {\n\t\t\"Refact\"",
                "\n\t\t}\n\t}\n}",
            ),
        ] {
            let new = added(text, Client::Zed);
            assert!(new.starts_with(starts) && new.ends_with(ends), "{new}");
            removed(&new);
        }
        assert_eq!(
            removed("{\"agent_servers\": {\"Refact\": {\"command\": \"refact\", \"args\": [\"acp\"]}, \"b\": {}}}"),
            "{\"agent_servers\": {\"b\": {}}}"
        );
        assert_eq!(
            removed("{\"agent_servers\": {\"a\": {}, \"Refact\": {\"command\": \"refact\", \"args\": [\"acp\"]}}}"),
            "{\"agent_servers\": {\"a\": {}}}"
        );
        assert_eq!(
            removed("{\"agent_servers\": {\n  \"Refact\": {\"command\": \"refact\", \"args\": [\"acp\"]}, // why\n  \"b\": {}\n}}"),
            "{\"agent_servers\": {\n  // why\n  \"b\": {}\n}}"
        );
    }

    #[test]
    fn an_update_changes_only_the_command() {
        let text = |command: &str| {
            format!("{{\"agent_servers\": {{\"Refact\": {{ \"env\": {{\"A\": \"b\"}}, \"command\" : {command}/**/,\n\"args\":[ \"acp\", \"--no-start\" ], \"use_idea_mcp\": false, \"execution_environment\": {{\"type\":\"local\"}}, }}}}}}")
        };
        let old = text("\"/old/versions/8.0/refact\"");
        let (outcome, new) = add(&old, Client::JetBrains, COMMAND, false).unwrap();
        assert_eq!(outcome.status, Status::Updated);
        assert_eq!(new.unwrap(), text(&quoted(COMMAND)));

        let windows = r"C:\Users\Ä b\refact.exe";
        let (_, new) = add(&old, Client::JetBrains, windows, false).unwrap();
        let new = new.unwrap();
        assert!(new.contains(r#""C:\\Users\\Ä b\\refact.exe""#), "{new}");
        assert_eq!(current_command(&new).unwrap().as_deref(), Some(windows));
    }

    #[test]
    fn an_entry_that_is_not_ours_is_a_conflict() {
        for (entry, command) in [
            (
                "{\"command\": \"/usr/bin/python3\", \"args\": [\"acp\"]}",
                Some("/usr/bin/python3"),
            ),
            (
                "{\"command\": \"/x/refact\", \"args\": [\"--no-start\", \"acp\"]}",
                Some("/x/refact"),
            ),
            ("{\"command\": \"/x/refact\"}", Some("/x/refact")),
            ("{\"command\": 5, \"args\": [\"acp\"]}", None),
            // Works in WSL, and a path of this system would not.
            (
                "{\"command\": \"/x/refact\", \"args\": [\"acp\"], \"execution_environment\": {\"type\": \"wsl\"}}",
                Some("/x/refact"),
            ),
            (
                "{\"command\": \"/x/refact\", \"args\": [\"acp\"], \"execution_environment\": \"new\"}",
                Some("/x/refact"),
            ),
            ("null", None),
        ] {
            let text = format!("{{\"agent_servers\": {{\n  \"Refact\": {entry}, \"x\": 1}}}}");
            let conflict = (
                Outcome {
                    status: Status::Conflict,
                    command: command.map(str::to_owned),
                },
                None,
            );
            assert_eq!(add(&text, Client::Zed, COMMAND, false).unwrap(), conflict);
            assert_eq!(remove(&text).unwrap(), conflict);
            let (outcome, new) = add(&text, Client::Zed, COMMAND, true).unwrap();
            assert_eq!(outcome.status, Status::Updated);
            let new = new.unwrap();
            assert!(new.ends_with("\n  }, \"x\": 1}}"), "{new}");
            assert_eq!(current_command(&new).unwrap().as_deref(), Some(COMMAND));
        }
    }

    #[test]
    fn unclear_files_are_refused() {
        for text in [
            "{\"agent_servers\": {",
            "[]",
            "{\"agent_servers\": []}",
            "{\"agent_servers\": {}, \"agent_servers\": {}}",
            "{\"agent_servers\": {\"Refact\": {}, \"Refact\": {}}}",
            "{\"agent_servers\": {\"Refact\": {\"command\": \"refact\", \"command\": \"x\"}}}",
        ] {
            let error = add(text, Client::Zed, COMMAND, true).unwrap_err();
            assert_eq!(error.kind, "invalid_json", "{text}");
            assert_eq!(remove(text).unwrap_err().kind, "invalid_json", "{text}");
        }
    }

    #[test]
    fn a_change_by_somebody_else_is_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new").join("acp.json");
        let absent = ConfigFile::read(&path).unwrap();
        ConfigFile::read(&path).unwrap().replace("{}").unwrap();
        assert_eq!(
            absent.replace("ours").unwrap_err().kind,
            "changed_concurrently"
        );

        let read = ConfigFile::read(&path).unwrap();
        std::fs::write(&path, "{ }").unwrap();
        assert_eq!(
            read.replace("ours").unwrap_err().kind,
            "changed_concurrently"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ }");
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
    }

    #[cfg(unix)]
    #[test]
    fn links_and_permissions_survive_and_protected_files_are_refused() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let (real, link) = (dir.path().join("real.json"), dir.path().join("acp.json"));
        std::fs::write(&real, "{}").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o640)).unwrap();
        symlink("real.json", &link).unwrap();
        ConfigFile::read(&link).unwrap().replace("{ }").unwrap();
        assert_eq!(std::fs::read_link(&link).unwrap(), Path::new("real.json"));
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "{ }");
        assert_eq!(real.metadata().unwrap().permissions().mode() & 0o777, 0o640);

        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o440)).unwrap();
        if std::fs::OpenOptions::new().write(true).open(&real).is_err() {
            let error = ConfigFile::read(&link).unwrap().replace("{}").unwrap_err();
            assert_eq!(error.kind, "not_writable");
            assert_eq!(std::fs::read_to_string(&real).unwrap(), "{ }");
        }
        std::fs::remove_file(&real).unwrap();
        assert_eq!(ConfigFile::read(&link).err().unwrap().kind, "not_writable");
    }

    #[cfg(unix)]
    #[test]
    fn the_running_binary_is_named_by_its_most_lasting_path() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let versioned = dir.path().join("Cellar/8.9.0/refact");
        std::fs::create_dir_all(versioned.parent().unwrap()).unwrap();
        std::fs::write(&versioned, "").unwrap();
        let other = dir.path().join("other");
        std::fs::write(&other, "").unwrap();
        let stable = dir.path().join("refact");
        symlink(&versioned, &stable).unwrap();
        let candidates = [dir.path().join("missing"), other, stable.clone()];
        assert_eq!(lasting_path(&versioned, &candidates), stable);
        assert_eq!(lasting_path(&versioned, &candidates[..2]), versioned);
    }

    #[test]
    fn a_program_of_an_editor_may_vanish() {
        for vanishing in [
            "/home/me/.local/share/JetBrains/PyCharm2026.3/refact/bin/refact",
            "/home/me/.local/share/JetBrains/Toolbox/apps/pycharm/plugins/refact/bin/refact",
            "/Users/me/Library/Application Support/JetBrains/PyCharm2026.3/plugins/refact/refact",
            "/home/me/.vscode/extensions/smallcloud.codify-8.0.0/assets/refact",
        ] {
            assert!(belongs_to_an_editor(Path::new(vanishing)), "{vanishing}");
        }
        for lasting in [
            "/home/me/.refact/bin/refact",
            "/home/me/plugins/refact",
            "/home/me/extensions/refact",
        ] {
            assert!(!belongs_to_an_editor(Path::new(lasting)), "{lasting}");
        }
    }

    #[test]
    fn commands_that_an_editor_could_not_start_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        for command in [Path::new("refact"), &dir.path().join("refact"), dir.path()] {
            assert_eq!(command_line(Some(command)).unwrap_err().kind, "bad_command");
        }
        let misnamed = dir.path().join("refact-8.9");
        std::fs::write(&misnamed, "").unwrap();
        assert_eq!(
            command_line(Some(&misnamed)).unwrap_err().kind,
            "bad_command"
        );
        #[cfg(unix)]
        for (script, works) in [
            (
                "#!/bin/sh\n[ \"$*\" = 'acp --help' ] && echo 'refact acp [OPTIONS]'\n",
                true,
            ),
            (
                "#!/bin/sh\necho 'error: unknown subcommand `acp`' >&2\nexit 2\n",
                false,
            ),
        ] {
            use std::os::unix::fs::PermissionsExt;
            let command = dir.path().join("refact");
            std::fs::write(&command, script).unwrap();
            std::fs::set_permissions(&command, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert!(command_line(Some(&command)).is_ok());
            assert_eq!(verify(&command).is_ok(), works, "{script}");
        }
    }

    #[test]
    fn options_are_parsed_and_contradictions_refused() {
        let parse =
            |line: &str| parse_args(&line.split(' ').map(OsString::from).collect::<Vec<_>>());
        assert_eq!(
            parse("--client zed --command /a/refact --file /b.json --replace --json").unwrap(),
            SetupOptions {
                client: Client::Zed,
                action: SetupAction::Add {
                    replace: true
                },
                command: Some("/a/refact".into()),
                file: Some("/b.json".into()),
                json: true,
            }
        );
        assert_eq!(
            parse("--client jetbrains --check").unwrap().action,
            SetupAction::Check
        );
        assert_eq!(
            parse("--remove --client jetbrains").unwrap().action,
            SetupAction::Remove
        );
        for line in [
            "--json",
            "--client vim",
            "--client",
            "--client zed --check --remove",
            "--client zed --remove --replace",
            "--client zed --file",
            "--client zed extra",
        ] {
            assert!(parse(line).is_err(), "{line}");
        }
    }
}
