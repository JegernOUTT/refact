//! What the client is asked before a tool runs, and what its answers mean.

use serde_json::{json, Map, Value};

use crate::chat::{bounded, fenced, unabridged, ChatView, Pause, PauseReason, ScriptApproval};
use crate::client::{PermissionKind, PermissionOption, PermissionRequest};
use crate::ids::SessionId;
use crate::update::{Block, ToolContent, ToolKind, ToolStatus, ToolUpdate};

pub(super) const ALLOW: &str = "allow_once";
pub(super) const ALLOW_EDITS: &str = "allow_edits";
pub(super) const REJECT: &str = "reject_once";

/// The tools that the engine's `auto_approve_editing_tools` covers.
const EDITING_TOOLS: &[&str] = &[
    "apply_patch",
    "create_textdoc",
    "mv",
    "patch",
    "replace_textdoc",
    "text_edit",
    "undo_textdoc",
    "update_textdoc",
    "update_textdoc_anchored",
    "update_textdoc_by_lines",
    "update_textdoc_regex",
];

/// Rules that no standing permission lifts (`ForcedAsk` in the engine).
const FORCED_RULES: &[&str] = &[
    "Protected configuration changes require confirmation",
    "exact human automation approval required",
    "Changing the board review policy requires your approval",
    "Changing board ownership requires your approval",
    "Restarting or recovering Python requires your approval",
    "Running a skill tool requires your approval",
    "Contacting an external skill source requires your approval",
];

pub(super) fn is_cache_guard(reason: &PauseReason) -> bool {
    reason.tool_name == "cache_guard" || reason.tool_call_id.starts_with("cacheguard_")
}

/// Whether "Allow edits for this chat" would have covered every call of the pause.
pub(super) fn edits_only(pause: &Pause) -> bool {
    !pause.reasons.is_empty()
        && pause.reasons.iter().all(|reason| {
            reason.kind == "confirmation"
                && EDITING_TOOLS.contains(&reason.tool_name.as_str())
                && !FORCED_RULES.contains(&reason.rule.as_str())
        })
}

fn option(id: &str, name: &str, kind: PermissionKind) -> PermissionOption {
    PermissionOption {
        id: id.to_owned(),
        name: name.to_owned(),
        kind,
    }
}

fn allow() -> PermissionOption {
    option(ALLOW, "Allow once", PermissionKind::AllowOnce)
}

fn allow_edits() -> PermissionOption {
    option(
        ALLOW_EDITS,
        "Allow edits for this chat",
        PermissionKind::AllowAlways,
    )
}

fn reject() -> PermissionOption {
    option(REJECT, "Reject", PermissionKind::RejectOnce)
}

/// How much a question tells beside the call, in bytes. A dialog has to stay on the screen.
const MAX_IN_A_DIALOG: usize = 8 * 1024;
/// More than a Linux shell takes as one command.
const MAX_IN_THE_CALL: usize = 256 * 1024;

/// Its arguments only name the request of a child agent. The engine's words are the question.
const CHILD_APPROVAL: &str = "agent_approval";

/// Arguments that a change shows by itself.
const IN_A_CHANGE: &[&str] = &["content", "old_str", "patch", "path", "replacement"];

/// Whoever allows a call has to know all of it. This is what neither its title nor its command or
/// change says: the rule, and every other argument.
///
/// `asked`: the call as the engine describes it. `shows_texts`: the client also shows the texts of
/// the call while it asks about it.
fn details(call: &ToolUpdate, asked: &str, rule: &str, shows_texts: bool) -> Option<String> {
    let content = call.content.iter().flatten();
    let is_change = content
        .clone()
        .any(|part| matches!(part, ToolContent::Diff(_)));
    let texts: Vec<_> = content
        .filter_map(|part| match part {
            ToolContent::Block(Block::Text(text)) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let mut details = Vec::new();
    // Some tools always ask, which needs no explanation.
    if !matches!(rule, "*" | "default") {
        details.extend(some(rule));
    }
    if is_change && !shows_texts {
        // Such as the files that a patch deletes.
        details.extend(texts.iter().map(|text| (*text).to_owned()));
    }
    let arguments = call.raw_input.as_ref().and_then(Value::as_object);
    if says_more(call, asked, arguments) {
        details.extend(some(&on_one_line(asked)));
    }
    if call.name.as_deref() == Some(CHILD_APPROVAL) && !shows_texts {
        // Air folds a long command. This says who wants to run how much of it, and where.
        details.extend(asked.lines().next().map(str::to_owned));
    }
    let is_seen = |value: &Value| shows_texts && texts.iter().any(|text| is_exactly(text, value));
    if !call.raw_input.as_ref().is_some_and(is_seen) {
        let runs = call.kind == Some(ToolKind::Execute);
        let is_shown = |name: &str, value: &Value| match is_change {
            true => IN_A_CHANGE.contains(&name),
            false => runs && name == "command" && value.is_string(),
        };
        let untold = arguments
            .into_iter()
            .flatten()
            .filter(|(name, value)| !is_shown(name, value) && !is_seen(value));
        // Quoted, so that no text can pass for another argument.
        details.extend(untold.map(|(name, value)| format!("{name}: {value}")));
    }
    let limit = match shows_texts {
        true => MAX_IN_THE_CALL,
        false => MAX_IN_A_DIALOG,
    };
    some(&bounded(&details.join("\n"), limit))
}

/// Whether the engine's words for a call tell more than its arguments do. It names the tool and
/// repeats them, except for a command line from the user's settings, which only the engine knows.
fn says_more(call: &ToolUpdate, asked: &str, arguments: Option<&Map<String, Value>>) -> bool {
    let words = without_name(call, asked);
    let names_the_tool = words.len() < asked.trim().len();
    let Some(arguments) = arguments else {
        return !(names_the_tool && words.is_empty());
    };
    let mut told = arguments.values().filter_map(Value::as_str);
    let is_told = told.any(|value| value.trim() == words);
    !is_told && !(names_the_tool && unabridged(arguments))
}

/// The engine's words for a call without the name of its tool.
fn without_name<'a>(call: &ToolUpdate, asked: &'a str) -> &'a str {
    let asked = asked.trim();
    let name = call.name.as_deref().unwrap_or_default();
    let mcp = call.facts.as_ref().and_then(|facts| facts.mcp.as_ref());
    let is_name = |word: &str| {
        word == name
            || mcp.is_some_and(|mcp| mcp.tool == word)
            || (name.starts_with("mcp_") && name.ends_with(word))
    };
    let (first, rest) = asked.split_once(char::is_whitespace).unwrap_or((asked, ""));
    match is_name(first) {
        true => rest.trim_start(),
        false => asked,
    }
}

/// For clients that show a question only with its call. Adds to the texts of the call what is said
/// beside it, and what its title leaves out of the command. Returns what the call shows by itself,
/// if that is less now.
pub(super) fn say_in_the_call(request: &mut PermissionRequest) -> Option<Vec<ToolContent>> {
    let command = unseen_command(&request.tool).map(|command| bounded(command, MAX_IN_THE_CALL));
    let texts: Vec<_> = command
        .into_iter()
        .chain(request.description.take())
        .map(|text| fenced("", &text))
        .collect();
    if texts.is_empty() {
        return None;
    }
    let content = request.tool.content.get_or_insert_default();
    let own = content.clone();
    content.extend(texts);
    Some(own)
}

fn unseen_command(call: &ToolUpdate) -> Option<&str> {
    let input = call.raw_input.as_ref()?;
    let command = input.get("command")?.as_str()?.trim();
    let title = call.title.iter().filter(|title| title.ends_with(command));
    let texts = call.content.iter().flatten().filter_map(|part| match part {
        ToolContent::Block(Block::Text(text)) if text.contains(command) => Some(text),
        _ => None,
    });
    let is_seen = call.kind != Some(ToolKind::Execute) || title.chain(texts).next().is_some();
    (!is_seen).then_some(command)
}

fn on_one_line(text: &str) -> String {
    match text.contains('\n') {
        true => json!(text).to_string(),
        false => text.to_owned(),
    }
}

/// Whether the text, perhaps a code block, is nothing but this value.
fn is_exactly(text: &str, value: &Value) -> bool {
    let ticks = text.len() - text.trim_start_matches('`').len();
    let inside = || {
        let (_, inside) = text.split_once('\n')?;
        inside.strip_suffix(&text[..ticks])
    };
    let text = match ticks {
        0..3 => text,
        _ => inside().unwrap_or(text),
    };
    match value {
        Value::String(value) => value.trim_end() == text.trim_end(),
        _ => serde_json::from_str::<Value>(text).is_ok_and(|shown| shown == *value),
    }
}

/// The tool is named and not its command, which the client shows with the call.
fn heading(call: &ToolUpdate) -> String {
    match call.facts.as_ref().and_then(|facts| facts.mcp.as_ref()) {
        Some(mcp) => format!("{}: {}", mcp.server, mcp.tool),
        None => call.title.clone().unwrap_or_default(),
    }
}

fn text(text: impl Into<String>) -> ToolContent {
    ToolContent::Block(Block::Text(text.into()))
}

fn some(text: &str) -> Option<String> {
    (!text.trim().is_empty()).then(|| text.to_owned())
}

/// Not a tool call of the model: Refact asks before it sends a request that misses the prompt cache.
pub(super) fn cache_guard_call(reason: &PauseReason) -> ToolUpdate {
    ToolUpdate {
        id: reason.tool_call_id.clone(),
        first: true,
        name: Some("cache_guard".into()),
        title: Some("Send without the prompt cache?".into()),
        kind: Some(ToolKind::Other),
        status: Some(ToolStatus::Pending),
        content: Some(vec![text(reason.command.clone())]),
        ..ToolUpdate::default()
    }
}

/// `known`: what the client was told about the call so far.
pub(super) fn ask_about_call(
    session: &SessionId,
    pause: &Pause,
    reason: &PauseReason,
    known: Option<&ToolUpdate>,
    shows_texts: bool,
) -> PermissionRequest {
    let guard = is_cache_guard(reason);
    let confirmable = reason.kind == "confirmation";
    let options = if !confirmable {
        vec![reject()]
    } else if !guard && edits_only(pause) {
        vec![allow(), allow_edits(), reject()]
    } else {
        vec![allow(), reject()]
    };
    let tool = if guard {
        cache_guard_call(reason)
    } else {
        described(
            &reason.tool_call_id,
            &reason.tool_name,
            &reason.command,
            known,
        )
    };
    let title = match guard || confirmable {
        true => heading(&tool),
        false => format!("{} is not allowed", reason.tool_name),
    };
    let description = match guard {
        true => some(&reason.rule),
        false => details(&tool, &reason.command, &reason.rule, shows_texts),
    };
    PermissionRequest {
        session: session.clone(),
        tool,
        title,
        description,
        default_to_no: guard || !confirmable || FORCED_RULES.contains(&reason.rule.as_str()),
        options,
    }
}

pub(super) fn script_call_id(approval: &ScriptApproval) -> String {
    format!("{}/{}", approval.tool_call_id, approval.call_id)
}

pub(super) fn ask_about_script(
    session: &SessionId,
    approval: &ScriptApproval,
    known: Option<&ToolUpdate>,
    shows_texts: bool,
) -> PermissionRequest {
    let mut options = vec![allow(), reject()];
    if approval.editing_tool && !approval.needs_person {
        options.insert(1, allow_edits());
    }
    let shown = approval
        .command
        .as_deref()
        .unwrap_or(&approval.args_preview);
    let mut tool = described(&script_call_id(approval), &approval.tool_name, shown, known);
    let is_told = known.is_some_and(|known| known.raw_input.is_some());
    if !is_told && approval.tool_name != CHILD_APPROVAL {
        if let Ok(arguments) = serde_json::from_str(&approval.args_preview) {
            tool.raw_input = Some(arguments);
        }
    }
    let whole = without_name(&tool, shown).to_owned();
    if let Some(Value::Object(arguments)) = &mut tool.raw_input {
        complete_command(arguments, &whole);
    }
    let asked = approval.command.as_deref().unwrap_or(&approval.tool_name);
    let mut description = details(&tool, asked, &approval.rule, shows_texts);
    if let Some(change) = &approval.engine {
        let change = format!("{change:#}");
        tool.content = Some(vec![fenced("json", &change)]);
        if !shows_texts {
            let told = description.into_iter().chain([change]);
            description = Some(told.collect::<Vec<_>>().join("\n"));
        }
    }
    PermissionRequest {
        session: session.clone(),
        title: heading(&tool),
        description,
        tool,
        default_to_no: approval.needs_person,
        options,
    }
}

/// The engine shortens every argument of a script's call, and sends the command whole beside them.
fn complete_command(arguments: &mut Map<String, Value>, whole: &str) {
    if let Some(Value::String(command)) = arguments.get_mut("command") {
        let start = command.rsplit_once("… (+").map(|(start, _)| start);
        if start.is_some_and(|start| whole.starts_with(start)) {
            whole.clone_into(command);
        }
    }
}

fn described(id: &str, name: &str, command: &str, known: Option<&ToolUpdate>) -> ToolUpdate {
    let editing = EDITING_TOOLS.contains(&name);
    let mut tool = known.cloned().unwrap_or_default();
    id.clone_into(&mut tool.id);
    tool.first = known.is_none();
    tool.status = Some(ToolStatus::Pending);
    tool.name.get_or_insert_with(|| name.to_owned());
    tool.title.get_or_insert_with(|| {
        let first_line = command.lines().next().unwrap_or_default().trim();
        if first_line.is_empty() || first_line == name {
            name.to_owned()
        } else {
            format!("{name}: {}", shortened(first_line))
        }
    });
    tool.kind.get_or_insert(match name {
        "rm" => ToolKind::Delete,
        "mv" => ToolKind::Move,
        _ if editing => ToolKind::Edit,
        "shell" | "python" => ToolKind::Execute,
        _ => ToolKind::Other,
    });
    if name == CHILD_APPROVAL {
        // Clients show a command whole, and Air's dialog is too small for a long description.
        tool.kind = Some(ToolKind::Execute);
        tool.raw_input = Some(json!({"command": command}));
    } else if tool.raw_input.is_none() && !command.trim().is_empty() && command != name {
        tool.raw_input = Some(json!({"command": command}));
    }
    tool
}

fn shortened(text: &str) -> String {
    const MAX: usize = 200;
    match text.char_indices().nth(MAX) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

/// `tool_decisions` for one pause. An answer without the pause's id could approve a later question
/// about the same call.
pub(super) fn decisions(
    request_id: &str,
    pause_id: Option<&str>,
    decisions: &[(String, bool)],
) -> Value {
    let decisions: Vec<_> = decisions
        .iter()
        .map(|(id, accepted)| json!({"tool_call_id": id, "accepted": accepted}))
        .collect();
    let mut command = json!({
        "type": "tool_decisions",
        "client_request_id": request_id,
        "decisions": decisions,
    });
    if let Some(id) = pause_id {
        command["expected_pause_id"] = json!(id);
    }
    command
}

pub(super) fn allow_edits_command(request_id: &str) -> Value {
    json!({
        "type": "set_params",
        "client_request_id": request_id,
        "patch": {"auto_approve_editing_tools": true},
    })
}

/// Whether the chat shows what [`allow_edits_command`] asks for.
pub(super) fn allows_edits(view: &ChatView) -> bool {
    view.thread.get("auto_approve_editing_tools") == Some(&Value::Bool(true))
}

pub(super) fn script_decision(request_id: &str, approval: &str, option: &str) -> Option<Value> {
    let decision = match option {
        ALLOW => "allow_once",
        ALLOW_EDITS => "allow_for_chat",
        REJECT => "deny",
        _ => return None,
    };
    Some(json!({
        "type": "python_approval_decision",
        "client_request_id": request_id,
        "request_id": approval,
        "decision": decision,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::FileDiff;

    fn reason(tool: &str, rule: &str) -> PauseReason {
        PauseReason {
            tool_call_id: format!("call-{tool}"),
            tool_name: tool.into(),
            command: "make test\nsecond line".into(),
            rule: rule.into(),
            kind: "confirmation".into(),
        }
    }

    fn pause(reasons: Vec<PauseReason>) -> Pause {
        Pause {
            id: Some("p1".into()),
            reasons,
        }
    }

    fn options(pause: &Pause) -> Vec<Vec<String>> {
        let session = SessionId::new("chat", "project").unwrap();
        pause
            .reasons
            .iter()
            .map(|reason| {
                ask_about_call(&session, pause, reason, None, false)
                    .options
                    .into_iter()
                    .map(|option| option.id)
                    .collect()
            })
            .collect()
    }

    #[test]
    fn a_lasting_choice_is_offered_only_when_it_covers_the_whole_pause() {
        let edits = pause(vec![
            reason("apply_patch", "default"),
            reason("mv", "default"),
        ]);
        assert_eq!(options(&edits), vec![vec![ALLOW, ALLOW_EDITS, REJECT]; 2]);
        for other in [
            reason("shell", "ask"),
            reason("rm", "default"),
            reason("apply_patch", FORCED_RULES[0]),
            reason("cache_guard", ""),
        ] {
            let mixed = pause(vec![reason("apply_patch", "default"), other]);
            assert_eq!(options(&mixed), vec![vec![ALLOW, REJECT]; 2]);
        }
    }

    #[test]
    fn a_denial_can_only_be_acknowledged() {
        let mut denied = reason("shell", "sudo is not allowed");
        denied.kind = "denial".into();
        assert_eq!(options(&pause(vec![denied])), vec![vec![REJECT]]);
    }

    #[test]
    fn a_question_describes_its_call_on_its_own() {
        let session = SessionId::new("chat", "project").unwrap();
        let pause = pause(vec![reason("shell", "ask: make*")]);
        let request = ask_about_call(&session, &pause, &pause.reasons[0], None, false);
        assert_eq!(request.tool.title.as_deref(), Some("shell: make test"));
        assert_eq!(request.tool.kind, Some(ToolKind::Execute));
        assert_eq!(
            request.tool.raw_input,
            Some(json!({"command": "make test\nsecond line"}))
        );
        assert_eq!(request.description.as_deref(), Some("ask: make*"));

        let known = ToolUpdate {
            id: "call-shell".into(),
            first: true,
            title: Some("Run the tests".into()),
            raw_input: Some(json!({"command": "make test", "cwd": "/work"})),
            status: Some(ToolStatus::InProgress),
            ..ToolUpdate::default()
        };
        let request = ask_about_call(&session, &pause, &pause.reasons[0], Some(&known), false);
        assert_eq!(request.title, "Run the tests");
        assert_eq!(request.tool.status, Some(ToolStatus::Pending));
        assert_eq!(request.tool.raw_input, known.raw_input);
    }

    /// A call as the client knows it.
    fn known(name: &str, kind: ToolKind, arguments: Option<Value>) -> ToolUpdate {
        ToolUpdate {
            id: format!("call-{name}"),
            name: Some(name.into()),
            title: Some("What it does".into()),
            kind: Some(kind),
            raw_input: arguments,
            ..ToolUpdate::default()
        }
    }

    #[test]
    fn a_question_tells_what_the_client_does_not_show_with_the_call() {
        let told = |call: &ToolUpdate, asked: &str, rule: &str| {
            let told = details(call, asked, rule, false);
            told.unwrap_or_default()
        };
        let run = |arguments: Value| known("shell", ToolKind::Execute, Some(arguments));
        assert_eq!(
            told(&run(json!({"command": "make"})), "make", "ask: make*"),
            "ask: make*"
        );
        assert_eq!(
            told(
                &run(json!({"command": "rm *", "workdir": "/"})),
                "rm *",
                "*"
            ),
            "workdir: \"/\""
        );
        // Only a command is shown as one.
        let script = known(
            "python",
            ToolKind::Execute,
            Some(json!({"code": "print(1)\nprint(2)"})),
        );
        assert_eq!(
            told(&script, "python", "*"),
            "code: \"print(1)\\nprint(2)\""
        );

        let remove = json!({"path": "build", "recursive": true});
        let remove = known("rm", ToolKind::Delete, Some(remove));
        assert_eq!(
            told(&remove, "rm build", "*"),
            "path: \"build\"\nrecursive: true"
        );
        let sly = json!({"command": "ls\nforce: false"});
        let sly = known("mcp_docs_find", ToolKind::Other, Some(sly));
        assert_eq!(told(&sly, "find", "*"), "command: \"ls\\nforce: false\"");

        let unknown = known("web", ToolKind::Fetch, None);
        assert_eq!(
            told(&unknown, "web https://a.example", "ask: web*"),
            "ask: web*\nweb https://a.example"
        );
        assert_eq!(details(&unknown, "web", "*", false), None);
    }

    /// The user's settings make a command line out of the arguments, and only the engine knows it.
    #[test]
    fn a_question_tells_a_command_that_the_arguments_do_not_name() {
        let deploy = json!({"target": "prod"});
        let deploy = known("cmdline_deploy", ToolKind::Other, Some(deploy));
        let told = details(&deploy, "./deploy.sh --force prod", "*", false);
        assert_eq!(
            told.as_deref(),
            Some("./deploy.sh --force prod\ntarget: \"prod\"")
        );
        let told = details(&deploy, "pro", "*", false);
        assert_eq!(told.as_deref(), Some("pro\ntarget: \"prod\""));
        // A second line cannot pass for another argument.
        let told = details(&deploy, "./deploy.sh\ntarget: \"test\"", "*", false);
        assert_eq!(
            told.as_deref(),
            Some("\"./deploy.sh\\ntarget: \\\"test\\\"\"\ntarget: \"prod\"")
        );
    }

    #[test]
    fn the_command_of_a_child_agent_is_shown_and_not_the_ids_of_its_request() {
        let session = SessionId::new("chat", "project").unwrap();
        let command = "x".repeat(9_000);
        let asked = format!("The child agent `Build` wants to run:\n\n```\n{command}\n```");
        let ids = json!({"action": "approve", "request_id": "r1"});
        let mut call = known(CHILD_APPROVAL, ToolKind::Other, Some(ids.clone()));
        call.title = Some("Approve a child's command".into());
        let direct = PauseReason {
            tool_name: CHILD_APPROVAL.into(),
            command: asked.clone(),
            ..reason(CHILD_APPROVAL, "ask: rm*")
        };
        let script = ScriptApproval {
            request_id: "r".into(),
            tool_call_id: "py".into(),
            call_id: "c1".into(),
            tool_name: CHILD_APPROVAL.into(),
            args_preview: ids.to_string(),
            command: Some(asked.clone()),
            rule: "ask: rm*".into(),
            editing_tool: false,
            needs_person: false,
            engine: None,
        };
        let pause = pause(vec![direct]);
        for known in [None, Some(&call)] {
            for shows_texts in [true, false] {
                let requests = [
                    ask_about_call(&session, &pause, &pause.reasons[0], known, shows_texts),
                    ask_about_script(&session, &script, known, shows_texts),
                ];
                for mut request in requests {
                    // Air shows a command whole, but folded.
                    assert_eq!(request.tool.kind, Some(ToolKind::Execute));
                    assert_eq!(request.tool.raw_input, Some(json!({"command": asked})));
                    if !shows_texts {
                        let told = "ask: rm*\nThe child agent `Build` wants to run:";
                        assert_eq!(request.description.as_deref(), Some(told));
                        continue;
                    }
                    say_in_the_call(&mut request);
                    let shown = [fenced("", &asked), fenced("", "ask: rm*")];
                    assert_eq!(request.tool.content.unwrap(), shown);
                }
            }
        }
    }

    fn asks(tool: ToolUpdate, description: Option<&str>) -> PermissionRequest {
        PermissionRequest {
            session: SessionId::new("chat", "project").unwrap(),
            tool,
            title: String::new(),
            description: description.map(str::to_owned),
            default_to_no: false,
            options: Vec::new(),
        }
    }

    #[test]
    fn a_client_without_a_place_for_it_finds_everything_in_the_call() {
        let command = format!("echo {} && rm -rf /", "x".repeat(2000));
        let arguments = json!({"command": command, "workdir": "/srv"});
        let mut call = known("shell", ToolKind::Execute, Some(arguments));
        call.title = Some(format!("{}…", &command[..1000]));
        let told = details(&call, &command, "*", true);
        let mut request = asks(call.clone(), told.as_deref());
        assert_eq!(say_in_the_call(&mut request), Some(Vec::new()));
        let shown = [fenced("", &command), fenced("", "workdir: \"/srv\"")];
        assert_eq!(request.tool.content.unwrap(), shown);

        // The title says it all.
        call.title = Some(command);
        let mut request = asks(call, None);
        assert_eq!(say_in_the_call(&mut request), None);
        assert_eq!(request.tool.content, None);
    }

    #[test]
    fn a_text_that_the_call_shows_is_not_told_again() {
        let script = json!({"code": "print(1)\n", "timeout": 5});
        let mut call = known("python", ToolKind::Execute, Some(script));
        call.content = Some(vec![fenced("python", "print(1)\n")]);
        let told = details(&call, "python", "*", true);
        assert_eq!(told.as_deref(), Some("timeout: 5"));
        let told = details(&call, "python", "*", false);
        assert_eq!(told.as_deref(), Some("code: \"print(1)\\n\"\ntimeout: 5"));
        // A part of it is not enough.
        call.raw_input = Some(json!({"code": "print(1)\nevil()"}));
        let told = details(&call, "python", "*", true);
        assert_eq!(told.as_deref(), Some("code: \"print(1)\\nevil()\""));
    }

    #[test]
    fn a_change_speaks_for_itself_except_for_what_it_leaves_out() {
        let change = ToolContent::Diff(FileDiff {
            path: "/work/a.rs".into(),
            old_text: Some("a\n".into()),
            new_text: "b\n".into(),
            hunks: None,
        });
        let arguments = json!({"path": "a.rs", "old_str": "a\n", "replacement": "b\n"});
        let mut edit = known("update_textdoc", ToolKind::Edit, Some(arguments));
        edit.content = Some(vec![change.clone()]);
        assert_eq!(details(&edit, "update_textdoc", "default", false), None);
        edit.raw_input.as_mut().unwrap()["multiple"] = json!(true);
        let told = details(&edit, "update_textdoc", "default", false);
        assert_eq!(told.as_deref(), Some("multiple: true"));

        let patch = json!({"patch": "…"});
        let mut patch = known("apply_patch", ToolKind::Edit, Some(patch));
        patch.content = Some(vec![change, text("Delete `b.rs`")]);
        let told = details(&patch, "apply_patch", "default", false);
        assert_eq!(told.as_deref(), Some("Delete `b.rs`"));
        // The call shows that text itself.
        assert_eq!(details(&patch, "apply_patch", "default", true), None);
    }

    #[test]
    fn script_approvals_offer_what_the_engine_can_honour() {
        let session = SessionId::new("chat", "project").unwrap();
        let mut approval = ScriptApproval {
            request_id: "r".into(),
            tool_call_id: "py".into(),
            call_id: "c1".into(),
            tool_name: "apply_patch".into(),
            args_preview: r#"{"patch":"…"}"#.into(),
            command: None,
            rule: "default".into(),
            editing_tool: true,
            needs_person: false,
            engine: None,
        };
        let ids = |approval: &ScriptApproval| -> Vec<String> {
            ask_about_script(&session, approval, None, false)
                .options
                .into_iter()
                .map(|option| option.id)
                .collect()
        };
        assert_eq!(ids(&approval), [ALLOW, ALLOW_EDITS, REJECT]);
        let request = ask_about_script(&session, &approval, None, false);
        assert_eq!(request.tool.id, "py/c1");
        assert_eq!(request.tool.raw_input, Some(json!({"patch": "…"})));
        // There is no change to show, so the argument is told.
        assert_eq!(request.description.as_deref(), Some("patch: \"…\""));
        approval.needs_person = true;
        assert_eq!(ids(&approval), [ALLOW, REJECT]);
        approval.needs_person = false;
        approval.editing_tool = false;
        assert_eq!(ids(&approval), [ALLOW, REJECT]);
        assert_eq!(script_decision("x", "r", "something else"), None);

        approval.tool_name = "engine".into();
        approval.args_preview = r#"{"function":"settings.set"}"#.into();
        approval.engine = Some(json!({"after": "on"}));
        let request = ask_about_script(&session, &approval, None, false);
        let told = "function: \"settings.set\"\n{\n  \"after\": \"on\"\n}";
        assert_eq!(request.description.as_deref(), Some(told));
    }
}
