//! How each tool is presented: title, kind, files and facts.

use std::path::Path;

use serde_json::Value;

use crate::update::{Location, McpTool, Skill, ToolContent, ToolKind};

use super::diff::{relative, steps, Step};
use super::output::{bounded, clip, fenced, plain, TEXT_LIMIT};
use super::wire::{list, text, Object};

mod goal;

const TITLE: usize = 160;
const COMMAND: usize = 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Family {
    /// Runs a command and shows its output.
    Shell,
    /// The `python` tool.
    Script,
    Edit,
    /// Returns text that is not Markdown: files, listings, matches.
    Listing,
    Questions,
    Other,
}

pub(super) struct Presentation {
    pub title: String,
    pub kind: ToolKind,
    pub locations: Vec<Location>,
    pub purpose: Option<String>,
    pub mcp: Option<McpTool>,
    pub skill: Option<Skill>,
    pub child_agent: bool,
}

pub(super) fn family(name: &str) -> Family {
    match name {
        "shell" | "process_start" | "shell_service" => Family::Shell,
        "python" => Family::Script,
        "create_textdoc"
        | "update_textdoc"
        | "update_textdoc_by_lines"
        | "update_textdoc_regex"
        | "update_textdoc_anchored"
        | "undo_textdoc"
        | "apply_patch"
        | "rm"
        | "mv" => Family::Edit,
        "cat"
        | "tree"
        | "glob"
        | "search_pattern"
        | "search_symbol_definition"
        | "process_read" => Family::Listing,
        "ask_questions" => Family::Questions,
        _ => Family::Other,
    }
}

/// The names that some providers use for the engine's tools.
pub(super) fn canonical(name: &str) -> &str {
    match name {
        "load_skill" => "activate_skill",
        "merge_worktree" => "worktree_merge",
        "ask" => "ask_questions",
        "delegate" => "subagent",
        "save_knowledge" => "create_knowledge",
        "hist_search" => "search_trajectories",
        "hist_get" => "get_trajectory_context",
        name => name,
    }
}

pub(super) fn starts_agents(name: &str) -> bool {
    matches!(
        name,
        "subagent" | "spawn_agent" | "restart_agent" | "spawn_agents_batch" | "spawn_ab"
    )
}

struct Args<'a>(Option<&'a Object>);

impl<'a> Args<'a> {
    fn get(&self, key: &str) -> Option<&'a str> {
        self.0?
            .get(key)?
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
    }

    /// `"<before> <argument>"`, or `otherwise` while the argument is unknown.
    fn title(&self, before: &str, key: &str, otherwise: &str) -> String {
        match self.get(key) {
            Some(value) => format!("{before} {value}"),
            None => otherwise.to_owned(),
        }
    }

    fn quoted(&self, before: &str, key: &str, otherwise: &str) -> String {
        match self.get(key) {
            Some(value) => format!("{before} `{value}`"),
            None => otherwise.to_owned(),
        }
    }
}

/// `lent`: the servers whose tools have such names because the client lends them.
pub(super) fn present(
    name: &str,
    args: Option<&Object>,
    root: &Path,
    lent: &[String],
) -> Presentation {
    let args = Args(args);
    let mut shown = Presentation {
        title: String::new(),
        kind: ToolKind::Other,
        locations: Vec::new(),
        purpose: None,
        mcp: None,
        skill: None,
        child_agent: starts_agents(name),
    };
    let file = |key: &str| {
        args.get(key).map(|path| Location {
            path: root.join(path),
            line: None,
        })
    };
    let named = |before: &str, location: &Option<Location>| match location {
        Some(location) => format!("{before} {}", relative(root, &location.path)),
        None => format!("{before} a file"),
    };
    let (title, kind) = match name {
        "python" => {
            let title = match args.get("action") {
                Some("hard_restart") => "Restart Python",
                _ => args.get("description").unwrap_or("Run a script"),
            };
            (title.to_owned(), ToolKind::Execute)
        }
        "shell" | "process_start" => {
            shown.purpose = args.get("description").map(str::to_owned);
            // Not reflowed: this is what the user approves.
            let command = args.get("command").unwrap_or("Run a command");
            shown.title = match command.char_indices().nth(COMMAND) {
                Some((end, _)) => format!("{}…", &command[..end]),
                None => command.to_owned(),
            };
            shown.kind = ToolKind::Execute;
            return shown;
        }
        "shell_service" => {
            let action = capitalized(args.get("action").unwrap_or("run"));
            let title = args.title(
                &format!("{action} service"),
                "service_name",
                "Run a service",
            );
            (title, ToolKind::Execute)
        }
        "process_read" => ("Read command output".into(), ToolKind::Read),
        "process_list" => ("List running commands".into(), ToolKind::Read),
        "process_kill" => ("Stop a command".into(), ToolKind::Execute),
        "process_write_stdin" => ("Send input to a command".into(), ToolKind::Execute),
        "cat" => {
            shown.locations = args.get("paths").map_or(Vec::new(), |paths| {
                paths
                    .split(',')
                    .filter_map(|path| read_range(root, path))
                    .collect()
            });
            (args.title("Read", "paths", "Read files"), ToolKind::Read)
        }
        "tree" => {
            shown.locations.extend(file("path"));
            let title = args.title("List files in", "path", "List the project's files");
            (title, ToolKind::Read)
        }
        "glob" => (
            args.quoted("Find files", "pattern", "Find files"),
            ToolKind::Search,
        ),
        "search_pattern" => {
            let mut title = args.quoted("Search for", "pattern", "Search the code");
            if let Some(scope) = args.get("scope").filter(|scope| *scope != "workspace") {
                title.push_str(&format!(" in {scope}"));
            }
            (title, ToolKind::Search)
        }
        "search_symbol_definition" => (
            args.quoted("Find the definition of", "symbols", "Find a definition"),
            ToolKind::Search,
        ),
        "knowledge" | "search_trajectories" | "task_mem_search" | "mcp_tool_search" => {
            let what = match name {
                "knowledge" => "Search knowledge",
                "search_trajectories" => "Search earlier chats",
                "task_mem_search" => "Search task memory",
                _ => "Search MCP tools",
            };
            let key = match name {
                "knowledge" => "search_key",
                _ => "query",
            };
            (args.title(&format!("{what}:"), key, what), ToolKind::Search)
        }
        "get_trajectory_context" => ("Read an earlier chat".into(), ToolKind::Read),
        "web" => (args.title("Fetch", "url", "Fetch a page"), ToolKind::Fetch),
        "web_search" => (
            args.title("Search the web:", "query", "Search the web"),
            ToolKind::Search,
        ),
        "chrome" => ("Use the browser".into(), ToolKind::Fetch),
        "create_textdoc" => {
            let location = file("path");
            let title = named("Write", &location);
            shown.locations.extend(location);
            (title, ToolKind::Edit)
        }
        "update_textdoc"
        | "update_textdoc_by_lines"
        | "update_textdoc_regex"
        | "update_textdoc_anchored" => {
            let location = file("path");
            let title = named("Edit", &location);
            shown.locations.extend(location);
            (title, ToolKind::Edit)
        }
        "undo_textdoc" => {
            let location = file("path");
            let title = named("Undo changes to", &location);
            shown.locations.extend(location);
            (title, ToolKind::Edit)
        }
        "apply_patch" => {
            let patch = args.get("patch").unwrap_or_default();
            shown.locations = patched_files(root, patch);
            let verb = match steps(patch).next() {
                Some(Step::Write(_)) if steps(patch).all(|s| matches!(s, Step::Write(_))) => {
                    "Write"
                }
                Some(Step::Delete(_)) if steps(patch).all(|s| matches!(s, Step::Delete(_))) => {
                    "Delete"
                }
                _ => "Edit",
            };
            let files: Vec<_> = shown
                .locations
                .iter()
                .map(|location| relative(root, &location.path))
                .collect();
            let title = match files.as_slice() {
                [] => "Edit files".to_owned(),
                [file] => format!("{verb} {file}"),
                [first, second] => format!("{verb} {first} and {second}"),
                [first, rest @ ..] => format!("{verb} {first} and {} more files", rest.len()),
            };
            (title, ToolKind::Edit)
        }
        "rm" => {
            let location = file("path");
            let title = named("Delete", &location);
            shown.locations.extend(location);
            (title, ToolKind::Delete)
        }
        "mv" => {
            let (from, to) = (file("source"), file("destination"));
            let title = match (&from, &to) {
                (Some(from), Some(to)) => format!(
                    "Move {} to {}",
                    relative(root, &from.path),
                    relative(root, &to.path)
                ),
                _ => "Move a file".to_owned(),
            };
            shown.locations.extend(from);
            (title, ToolKind::Move)
        }
        "activate_skill" => {
            shown.skill = args.get("name").map(|name| Skill {
                name: name.to_owned(),
                path: None,
            });
            (
                args.title("Load skill", "name", "Load a skill"),
                ToolKind::Read,
            )
        }
        "subagent" => {
            shown.child_agent = args.get("action") != Some("preview");
            (
                args.title("Start an agent:", "task", "Start an agent"),
                ToolKind::Think,
            )
        }
        "spawn_agent" | "restart_agent" => {
            let what = match name {
                "spawn_agent" => "Start an agent",
                _ => "Restart an agent",
            };
            (
                args.title(&format!("{what} for"), "card_id", what),
                ToolKind::Think,
            )
        }
        "spawn_agents_batch" | "spawn_ab" => ("Start agents".into(), ToolKind::Think),
        "ask_questions" => ("Ask you".into(), ToolKind::Other),
        "set_goal" => ("Set the goal".into(), ToolKind::Think),
        "update_goal" => {
            let keys = args.0.into_iter().flat_map(|args| args.keys());
            let mut changed = keys.map(String::as_str).filter(|key| *key != "push");
            let what = match (changed.next(), changed.next()) {
                (Some("plan"), None) => "Update the plan",
                (Some("tasks"), None) => "Update the tasks",
                _ => "Update the goal",
            };
            (what.into(), ToolKind::Think)
        }
        "get_goal" => ("Check the goal".into(), ToolKind::Think),
        "validate_goal" => ("Check whether the goal is met".into(), ToolKind::Think),
        "set_trajectory_label" => (
            args.title("Name this chat:", "label", "Name this chat"),
            ToolKind::Think,
        ),
        "wait" => ("Wait".into(), ToolKind::Other),
        "worktree_create" => ("Create a worktree".into(), ToolKind::Execute),
        "worktree_merge" => ("Merge the worktree".into(), ToolKind::Execute),
        "llm" => ("Ask a model".into(), ToolKind::Think),
        "mcp_call" => {
            shown.mcp = args
                .get("tool_name")
                .and_then(|tool| mcp_tool(tool, false, lent));
            (
                args.title("MCP:", "tool_name", "Call an MCP tool"),
                ToolKind::Other,
            )
        }
        _ => {
            shown.mcp = mcp_tool(name, true, lent);
            let title = match main_argument(&args) {
                Some(argument) => format!("{}: {argument}", humanized(name)),
                None => humanized(name),
            };
            (title, ToolKind::Other)
        }
    };
    shown.title = clip(&title, TITLE);
    shown.kind = kind;
    if let Some(mcp) = shown.mcp.take() {
        shown.is_mcp(mcp, name, args.0);
    }
    shown
}

impl Presentation {
    pub fn is_mcp(&mut self, mut mcp: McpTool, name: &str, args: Option<&Object>) {
        let command = mcp_arguments(name, args).and_then(|args| args.get("command"));
        let command = command.and_then(Value::as_str);
        mcp.by_command = command.is_some();
        self.title = match command {
            Some(command) => {
                self.kind = ToolKind::Execute;
                clip(&format!("{}: {command}", mcp.server), COMMAND)
            }
            None => clip(&format!("{}: {}", mcp.server, mcp.tool), TITLE),
        };
        self.mcp = Some(mcp);
    }
}

/// `mcp_call` calls a tool that it names.
pub(super) fn mcp_arguments<'a>(name: &str, args: Option<&'a Object>) -> Option<&'a Object> {
    match name {
        "mcp_call" => args?.get("args")?.as_object(),
        _ => args,
    }
}

/// What the call is about to do, while there is no result.
pub(super) fn preview(name: &str, args: &Object, shows_plans: bool) -> Vec<ToolContent> {
    let args = Args(Some(args));
    match name {
        "python" => script(&args.0.and_then(|args| args.get("code")).cloned()),
        "apply_patch" => args
            .get("patch")
            .map(|patch| fenced("diff", patch))
            .into_iter()
            .collect(),
        "ask_questions" => questions(args.0, None).into_iter().collect(),
        "subagent" => args.get("task").map(plain).into_iter().collect(),
        "set_goal" | "update_goal" => args
            .0
            .and_then(|args| goal::written(args, shows_plans))
            .into_iter()
            .collect(),
        "mcp_tool_search" => Vec::new(),
        _ if name.starts_with("mcp_") => mcp_arguments(name, args.0)
            .and_then(mcp_preview)
            .into_iter()
            .collect(),
        _ => Vec::new(),
    }
}

/// The arguments, unless the title has them all.
fn mcp_preview(args: &Object) -> Option<ToolContent> {
    match args.get("command").and_then(Value::as_str) {
        _ if args.is_empty() => None,
        Some(command) if args.len() == 1 => {
            (clip(command, TITLE) != command).then(|| fenced("", &bounded(command, TEXT_LIMIT)))
        }
        _ => {
            let args = serde_json::to_string_pretty(args).ok()?;
            Some(fenced("json", &bounded(&args, TEXT_LIMIT)))
        }
    }
}

fn script(code: &Option<Value>) -> Vec<ToolContent> {
    code.as_ref()
        .and_then(Value::as_str)
        .map(|code| fenced("python", code))
        .into_iter()
        .collect()
}

/// The questions, with the answers once there are some.
pub(super) fn questions(args: Option<&Object>, answer: Option<&Value>) -> Option<ToolContent> {
    let asked = args?.get("questions")?.as_array()?;
    let mut shown = String::new();
    for question in asked {
        shown.push_str(&format!("**{}**\n", text(question, "text")));
        let Some(answer) = answer else {
            for option in list(question, "options").iter().filter_map(Value::as_str) {
                shown.push_str(&format!("- {option}\n"));
            }
            shown.push('\n');
            continue;
        };
        let given = list(answer, "answers")
            .iter()
            .find(|given| given["id"] == question["id"]);
        shown.push_str(&match given {
            Some(given) if text(given, "disposition") != "skipped" => readable(&given["answer"]),
            _ => "Skipped".to_owned(),
        });
        if let Some(why) = given.and_then(|given| super::wire::string(given, "explanation")) {
            shown.push_str(&format!(" ({why})"));
        }
        shown.push_str("\n\n");
    }
    if let Some(comment) = answer.and_then(|answer| super::wire::string(answer, "overall_comments"))
    {
        shown.push_str(&comment);
    }
    Some(plain(shown.trim_end()))
}

fn readable(answer: &Value) -> String {
    match answer {
        Value::Bool(true) => "Yes".into(),
        Value::Bool(false) => "No".into(),
        Value::String(text) => text.clone(),
        Value::Array(choices) => choices.iter().map(readable).collect::<Vec<_>>().join(", "),
        other => other.to_string(),
    }
}

/// `mcp_<transport>_<server>_<tool>`: the server's own name may contain `_` too. Unless the client
/// lends it, this is a guess until the result names both.
fn mcp_tool(name: &str, prefixed: bool, lent: &[String]) -> Option<McpTool> {
    let bare = match name.strip_prefix("mcp_") {
        Some(bare) => bare,
        None if prefixed => return None,
        None => name,
    };
    let bare = mcp_server(bare);
    let of_lent = lent.iter().find_map(|server| {
        let tool = bare.strip_prefix(server)?.strip_prefix('_')?;
        Some((server.as_str(), tool))
    });
    let (server, tool) = of_lent.or_else(|| bare.split_once('_'))?;
    Some(McpTool {
        server: server.to_owned(),
        tool: tool.to_owned(),
        ..McpTool::default()
    })
}

/// The name of a lent server as the engine puts it into the names of tools.
pub(super) fn lent_server(name: &str) -> String {
    const MAX: usize = 24;
    let words = name.split(|letter: char| !letter.is_ascii_alphanumeric());
    let words: Vec<_> = words.filter(|word| !word.is_empty()).collect();
    let mut name = words.join("_").to_ascii_lowercase();
    name.truncate(MAX);
    match name.trim_end_matches('_') {
        "" => "server".into(),
        name => name.into(),
    }
}

/// The server's name without what the engine puts before it.
pub(super) fn mcp_server(name: &str) -> &str {
    let bare = name.strip_prefix("mcp_").unwrap_or(name);
    ["stdio_", "sse_", "http_", "ide_"]
        .iter()
        .find_map(|transport| bare.strip_prefix(transport))
        .unwrap_or(bare)
}

/// `path`, `path:10` or `path:10-20`.
fn read_range(root: &Path, path: &str) -> Option<Location> {
    let path = path.trim();
    if path.is_empty() {
        return None;
    }
    let range = path.rsplit_once(':').filter(|(file, range)| {
        !file.is_empty()
            && !range.is_empty()
            && range.bytes().all(|b| b.is_ascii_digit() || b == b'-')
    });
    Some(match range {
        Some((file, range)) => Location {
            path: root.join(file),
            line: range
                .split('-')
                .next()
                .and_then(|line| line.parse().ok())
                .filter(|line| *line > 0),
        },
        None => Location {
            path: root.join(path),
            line: None,
        },
    })
}

fn patched_files(root: &Path, patch: &str) -> Vec<Location> {
    let mut files: Vec<Location> = Vec::new();
    for step in steps(patch) {
        let path = root.join(step.file());
        if !files.iter().any(|known| known.path == path) {
            files.push(Location {
                path,
                line: None,
            });
        }
    }
    files
}

fn main_argument(args: &Args) -> Option<String> {
    [
        "url",
        "query",
        "path",
        "name",
        "title",
        "card_id",
        "message",
        "description",
    ]
    .iter()
    .find_map(|key| args.get(key))
    .map(|value| clip(value, 80))
}

fn humanized(name: &str) -> String {
    let words = name
        .split(|c: char| c == '_' || c == '-' || c == '.' || c.is_whitespace())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    capitalized(&words)
}

fn capitalized(words: &str) -> String {
    let mut chars = words.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => "Tool".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn shown(name: &str, args: Value) -> Presentation {
        present(name, args.as_object(), Path::new("/work"), &[])
    }

    #[test]
    fn titles_say_what_the_call_does() {
        for (name, args, title, kind) in [
            (
                "python",
                json!({"description": "Count TODO markers", "code": "1"}),
                "Count TODO markers",
                ToolKind::Execute,
            ),
            (
                "shell",
                json!({"command": "cargo test\n  --locked", "description": "Run the tests"}),
                "cargo test\n  --locked",
                ToolKind::Execute,
            ),
            (
                "search_pattern",
                json!({"pattern": "fn main", "scope": "/work/src/"}),
                "Search for `fn main` in /work/src/",
                ToolKind::Search,
            ),
            (
                "update_textdoc",
                json!({"path": "/work/src/a.rs"}),
                "Edit src/a.rs",
                ToolKind::Edit,
            ),
            (
                "mv",
                json!({"source": "a.rs", "destination": "/work/b.rs"}),
                "Move a.rs to b.rs",
                ToolKind::Move,
            ),
            (
                "board_move",
                json!({"card_id": "T-1", "column": "doing"}),
                "Board move: T-1",
                ToolKind::Other,
            ),
        ] {
            let shown = shown(name, args);
            assert_eq!((shown.title.as_str(), shown.kind), (title, kind));
        }
        assert_eq!(
            present("rm", None, Path::new("/work"), &[]).title,
            "Delete a file",
            "the arguments are still being written"
        );
    }

    #[test]
    fn files_are_absolute_and_carry_their_line() {
        let read = shown("cat", json!({"paths": "src/a.rs:10-20, /etc/hosts,b.rs:7"}));
        let files: Vec<_> = read
            .locations
            .iter()
            .map(|location| (location.path.to_str().unwrap(), location.line))
            .collect();
        assert_eq!(
            files,
            [
                ("/work/src/a.rs", Some(10)),
                ("/etc/hosts", None),
                ("/work/b.rs", Some(7))
            ]
        );

        let patch = "*** Begin Patch\n*** Update File: a.rs\n@@\n-x\n+y\n*** Add File: b.rs\n+z\n\
                     *** Delete File: /work/c.rs\n*** End Patch";
        let patched = shown("apply_patch", json!({"patch": patch}));
        assert_eq!(patched.title, "Edit a.rs and 2 more files");
        assert_eq!(patched.locations[2].path, Path::new("/work/c.rs"));
        for (steps, title) in [
            ("*** Delete File: a.rs", "Delete a.rs"),
            (
                "*** Add File: a.rs\n+a\n*** Add File: b.rs\n+b",
                "Write a.rs and b.rs",
            ),
            (
                "*** Delete File: a.rs\n*** Add File: b.rs\n+b",
                "Edit a.rs and b.rs",
            ),
            (
                "*** Update File: a.rs\n*** Move to: b.rs\n@@\n-a\n+b",
                "Edit a.rs and b.rs",
            ),
        ] {
            let patch = format!("*** Begin Patch\n{steps}\n*** End Patch");
            assert_eq!(shown("apply_patch", json!({"patch": patch})).title, title);
        }
    }

    #[test]
    fn mcp_calls_name_their_server() {
        for (name, args) in [
            ("mcp_stdio_github_create_issue", json!({})),
            ("mcp_github_create_issue", json!({})),
            (
                "mcp_call",
                json!({"tool_name": "github_create_issue", "args": {}}),
            ),
        ] {
            let shown = shown(name, args);
            assert_eq!(shown.title, "github: create_issue");
            assert_eq!(shown.mcp.unwrap().server, "github");
        }
        assert_eq!(shown("mcp_tool_search", json!({"query": "x"})).mcp, None);
    }

    #[test]
    fn a_lent_server_is_known_by_its_whole_name() {
        assert_eq!(lent_server("jetbrains_air_ide"), "jetbrains_air_ide");
        assert_eq!(lent_server("My -- Tools!"), "my_tools");
        assert_eq!(
            lent_server("a very long name for a server"),
            "a_very_long_name_for_a_s"
        );
        assert_eq!(
            lent_server("twenty-three letters is-"),
            "twenty_three_letters_is"
        );
        assert_eq!(lent_server("日本"), "server");

        let lent = ["docs".to_owned(), lent_server("jetbrains_air_ide")];
        let shown = |args: Value| {
            let name = "mcp_ide_jetbrains_air_ide_execute_tool";
            present(name, args.as_object(), Path::new("/work"), &lent)
        };
        let unknown = shown(json!({}));
        assert_eq!(unknown.title, "jetbrains_air_ide: execute_tool");
        assert_eq!(unknown.kind, ToolKind::Other);
        let known = shown(json!({"command": "lint_files --files\n'[]'"}));
        assert_eq!(known.title, "jetbrains_air_ide: lint_files --files '[]'");
        assert_eq!(known.kind, ToolKind::Execute);
        let mcp = known.mcp.unwrap();
        assert_eq!((&*mcp.tool, mcp.by_command), ("execute_tool", true));
        assert!(!unknown.mcp.unwrap().by_command);
    }

    #[test]
    fn an_mcp_call_shows_the_arguments_that_its_title_lacks() {
        let preview = |name: &str, args: Value| preview(name, args.as_object().unwrap(), false);
        let arguments = [fenced("json", "{\n  \"title\": \"A bug\"\n}")];
        let args = json!({"title": "A bug"});
        assert_eq!(preview("mcp_github_create_issue", args.clone()), arguments);
        let call = json!({"tool_name": "github_create_issue", "args": args});
        assert_eq!(preview("mcp_call", call), arguments);
        assert_eq!(preview("mcp_ide_a_run", json!({"command": "x"})), []);
        assert_eq!(preview("mcp_ide_a_run", json!({})), []);
        let lines = json!({"command": "x\ny"});
        assert_eq!(preview("mcp_ide_a_run", lines), [fenced("", "x\ny")]);
        assert_eq!(preview("mcp_tool_search", json!({"query": "x"})), []);
    }

    #[test]
    fn a_launch_preview_starts_no_agent() {
        assert!(shown("subagent", json!({"task": "Look"})).child_agent);
        assert!(!shown("subagent", json!({"task": "Look", "action": "preview"})).child_agent);
    }
}
