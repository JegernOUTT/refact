//! What Air is told next to the standard fields, or instead of them.

use std::path::Path;

use agent_client_protocol::v1::schema::{Diff, Meta, SessionInfoUpdate, SessionUpdate};
use serde_json::{json, Value};

use super::index::is_offered;
use super::requests::GOAL;
use super::{patch, record, Record};
use crate::client::PermissionRequest;
use crate::features::Features;
use crate::update::{
    Compaction, CompactionStatus, Failure, FailureCategory, FailureState, FileDiff, Goal,
    GoalStatus, ModeKind, Notice, SessionInfo, Severity, Skill, Task, TaskKind, TaskState,
    ToolUpdate,
};

/// An update that says nothing else.
pub(super) fn alone(key: &str, value: impl Into<Value>) -> SessionUpdate {
    SessionUpdate::SessionInfoUpdate(SessionInfoUpdate::new().meta(record(key, value)))
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

// Tool calls.

pub(in crate::v1) fn tool(tool: &ToolUpdate, features: &Features) -> Option<Meta> {
    let facts = tool.facts.as_ref().filter(|_| features.is_air())?;
    let mut air = Record::default();
    if let Some(purpose) = &facts.command_description {
        air.set("commandTitle", purpose.as_str());
    }
    // Of an MCP call, Air shows a single line. Without the mark, it shows the whole command.
    let mcp = facts.mcp.as_ref().filter(|mcp| !mcp.by_command);
    if let Some(mcp) = mcp {
        air.set("mcp", json!({"server": mcp.server, "tool": mcp.tool}));
    }
    if let Some(Skill {
        name,
        path,
    }) = &facts.skill
    {
        let mut skill = json!({"name": name});
        if let Some(path) = path {
            skill["path"] = text(path).into();
        }
        air.set("skill", skill);
    }
    // Its card stays open until the task ends. A child agent has a session instead.
    if facts.backgrounded && !facts.child_agent && features.air_has("asyncTasks") {
        air.set("asyncTasks", json!({"backgrounded": true}));
    }
    let mut meta = air.meta();
    if mcp.is_some() {
        meta.get_or_insert_default()
            .insert("is_mcp_tool_call".into(), true.into());
    }
    meta
}

/// `None` for clients that do not follow tasks. `tag` stands for the connection.
pub(in crate::v1) fn task(task: &Task, tag: &str, features: &Features) -> Option<Value> {
    if !features.air_has("asyncTasks") {
        return None;
    }
    let id = format!("{}~{tag}", task.id);
    let state = match task.state {
        TaskState::Running => {
            return Some(json!({
                "sessionUpdate": "async_task_spawned",
                "asyncTaskId": id,
                "name": task.name,
                "taskType": match task.kind {
                    TaskKind::Command => "shell",
                    TaskKind::Script => "task",
                    TaskKind::Turn => "turn",
                },
                "description": task.details,
                "showInTranscript": false,
                "canStop": task.kind != TaskKind::Script,
                "toolCallId": task.tool_id,
            }));
        }
        TaskState::Completed => "completed",
        TaskState::Failed => "failed",
        TaskState::Stopped => "stopped",
    };
    Some(json!({
        "sessionUpdate": "async_task_state_update",
        "asyncTaskId": id,
        "state": state,
    }))
}

/// The task that has this id in Air.
pub(super) fn task_of(id: &str) -> &str {
    id.rsplit_once('~').map_or(id, |(task, _)| task)
}

/// A patch instead of two texts. `None` when the texts have to do.
pub(in crate::v1) fn patched(diff: &FileDiff, features: &Features) -> Option<Diff> {
    let hunks = diff
        .hunks
        .as_ref()
        .filter(|_| features.air_has("diffPatch"))?;
    let text = patch::of_new_file(&diff.path, hunks)?;
    let patch = json!({"version": 1, "format": "git_patch", "text": text});
    let mut meta = record("diffPatch", patch)?;
    meta.insert("kind".into(), "add".into());
    Some(Diff::new(diff.path.clone(), "").meta(meta))
}

pub(in crate::v1) fn compaction(compaction: &Compaction, features: &Features) -> Option<Meta> {
    if !features.is_air() {
        return None;
    }
    let mut facts = json!({"version": 1});
    // Only the report says who asked for it.
    if compaction.status == CompactionStatus::Completed {
        let manual = compaction.manual;
        facts["trigger"] = if manual { "manual" } else { "automatic" }.into();
    }
    for (key, tokens) in [
        ("preTokens", compaction.tokens_before),
        ("postTokens", compaction.tokens_after),
    ] {
        if let Some(tokens) = tokens {
            facts[key] = tokens.into();
        }
    }
    if let Some(error) = &compaction.error {
        facts["error"] = error.as_str().into();
    }
    record("contextCompaction", facts)
}

// Failures and notices: records that stay in the conversation.

pub(in crate::v1) fn failure(failure: Failure) -> SessionUpdate {
    alone("sessionFailure", failure_record(failure))
}

/// For the response to a prompt that ended with this failure.
pub(in crate::v1) fn failed(failure: Failure) -> Option<Meta> {
    record("sessionFailure", failure_record(failure))
}

fn failure_record(failure: Failure) -> Value {
    use FailureCategory::{Access, Connection, Limit, Request, Service, Unknown};
    let is_final = failure.state == FailureState::Final;
    let actions: &[&str] = match failure.category {
        _ if !is_final => &[],
        Limit | Service | Connection | Access => &["retry"],
        Request | Unknown => &[],
    };
    let mut title = failure.title;
    if is_final && failure.category == Access {
        title.push_str(". Sign in to the provider again in Refact, or choose another model");
    }
    let mut told = json!({
        "id": failure.id,
        "revision": failure.revision,
        "category": match failure.category {
            Limit => "limit",
            Request => "request",
            // There is a category for refused logins, but Air shows nothing of it: it expects an
            // error then, which locks the input until the user has signed in.
            Service | Access => "service",
            Connection => "connection",
            Unknown => "unknown",
        },
        "severity": if is_final { "error" } else { "warning" },
        "title": title,
        "actions": actions,
    });
    if let Some(details) = failure.details {
        told["details"] = details.into();
    }
    told
}

pub(in crate::v1) fn notice(notice: Notice) -> SessionUpdate {
    alone(
        "sessionFailure",
        json!({
            "id": notice.id,
            "revision": 1,
            "category": "unknown",
            "severity": if notice.severity == Severity::Error { "error" } else { "warning" },
            "title": notice.text,
            "actions": [],
        }),
    )
}

// The session.

pub(in crate::v1) fn session_info(info: &SessionInfo, features: &Features) -> Option<Meta> {
    if !features.is_air() {
        return None;
    }
    let mut air = Record::default();
    if let Some(archived) = info.archived.filter(|_| is_offered(features)) {
        air.set("archived", archived);
    }
    if let Some(now) = &info.goal {
        air.set("goal", now.as_ref().map_or(Value::Null, goal));
    }
    air.meta()
}

fn goal(goal: &Goal) -> Value {
    let mut told = json!({
        "objective": goal.objective,
        "status": match goal.status {
            GoalStatus::Active => "active",
            GoalStatus::Paused => "paused",
            GoalStatus::Blocked => "blocked",
            GoalStatus::Limited => "limited",
            GoalStatus::Complete => "complete",
        },
        "iterations": goal.iterations,
        "controlMethod": GOAL,
    });
    if let Some(reason) = &goal.last_reason {
        told["lastReason"] = reason.as_str().into();
    }
    for (key, number) in [
        ("createdAt", goal.created_at_ms),
        ("tokensUsed", goal.tokens_used),
        ("tokenBudget", goal.token_budget),
        ("timeUsedSeconds", goal.seconds_used),
    ] {
        if let Some(number) = number {
            told[key] = number.into();
        }
    }
    told
}

/// Everything from before `session/load` has been sent.
pub(in crate::v1) fn replay_end(features: &Features) -> Option<SessionUpdate> {
    features
        .air_has("loadReplayEnd")
        .then(|| alone("loadReplayEnd", true))
}

// Settings and commands.

pub(in crate::v1) fn recommended(value: Option<&str>, features: &Features) -> Option<Meta> {
    let value = value.filter(|_| features.air_has("recommendedValue"))?;
    record("recommendedValue", value)
}

/// `recommended` is known for the model in use only.
pub(in crate::v1) fn efforts(
    efforts: &[String],
    recommended: Option<&str>,
    features: &Features,
) -> Option<Meta> {
    if efforts.is_empty() || !features.is_air() {
        return None;
    }
    let mut told = json!({"values": efforts});
    if let Some(effort) = recommended.filter(|effort| efforts.iter().any(|known| known == effort)) {
        told["recommended"] = effort.into();
    }
    record("reasoningEfforts", told)
}

pub(in crate::v1) fn mode(mode: Option<ModeKind>, features: &Features) -> Option<Meta> {
    let kind = match mode.filter(|_| features.is_air())? {
        ModeKind::Standard => "standard",
        ModeKind::Plan => "plan",
        ModeKind::FullAccess => "full_access",
    };
    record("kind", kind)
}

pub(in crate::v1) fn command(skill: Option<&Skill>, features: &Features) -> Option<Meta> {
    let path = skill.filter(|_| features.is_air())?.path.as_deref()?;
    let mut air = Record::default();
    air.set("kind", "skill");
    air.set("skillPath", text(path));
    air.meta()
}

// Questions to the user.

/// Air does not wrap a description, and a long line would push the buttons out of view.
const LINE: usize = 80;

fn folded(text: &str) -> String {
    let mut lines = Vec::new();
    for mut line in text.lines() {
        while let Some((end, _)) = line.char_indices().nth(LINE) {
            let cut = line[..end].rfind(' ').map_or(end, |space| space + 1);
            lines.push(line[..cut].trim_end());
            line = &line[cut..];
        }
        lines.push(line);
    }
    lines.join("\n")
}

pub(in crate::v1) fn permission(request: &PermissionRequest, features: &Features) -> Option<Meta> {
    if !features.is_air() || request.title.trim().is_empty() {
        return None;
    }
    let mut told = json!({"version": 1, "title": request.title});
    if let Some(description) = &request.description {
        told["description"] = folded(description).into();
    }
    if request.default_to_no {
        told["defaultToNo"] = true.into();
    }
    record("permission", told)
}

/// Marks a text field as the free answer to a question of the same form.
pub(in crate::v1) fn free_answer(question: &str, features: &Features) -> Option<Meta> {
    if !features.is_air() {
        return None;
    }
    let mark = json!({"questionId": question, "isCustomAnswer": true});
    let mut meta = record("customAnswer", mark.clone())?;
    // The only key that released versions of Air read.
    meta.insert("_askUserQuestionCustomAnswer".into(), mark);
    Some(meta)
}

/// The same for the whole form.
pub(in crate::v1) fn free_answers(fields: Vec<String>, features: &Features) -> Option<Meta> {
    if fields.is_empty() || !features.is_air() {
        return None;
    }
    record("customAnswerFields", fields)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_lines_are_folded_between_words() {
        let words = "word ".repeat(17);
        let word = "é".repeat(LINE + 1);
        let text = format!("short\n\n{words}end\n{word}");
        let folded = folded(&text);
        let lines: Vec<_> = folded.lines().collect();
        let first = "word ".repeat(16);
        assert_eq!(lines[..4], ["short", "", first.trim_end(), "word end"]);
        assert_eq!(lines[4..], [&"é".repeat(LINE), "é"]);
        assert_eq!(super::folded(&"x".repeat(LINE)), "x".repeat(LINE));
    }
}
