//! What an agent writes about its goal, as Markdown.

use serde_json::Value;

use super::humanized;
use crate::chat::output::{bounded, plain, TEXT_LIMIT};
use crate::chat::wire::{list, plan_item, text, Object};
use crate::update::{PlanStatus, ToolContent};

/// The arguments of `set_goal` or `update_goal`. The plan is left out for a client that shows it
/// already.
pub(super) fn written(args: &Object, shows_plans: bool) -> Option<ToolContent> {
    let part = |key: &str| args.get(key).unwrap_or(&Value::Null);
    let lines = |key: &str, line: fn(&Value) -> String| {
        let rows = part(key).as_array().into_iter().flatten();
        rows.map(line).collect::<Vec<_>>().join("\n")
    };
    let mut shown = Vec::new();
    let mut section = |title: &str, body: &str| match (title.trim(), body.trim()) {
        (_, "") => {}
        ("", body) => shown.push(body.to_owned()),
        (title, body) => shown.push(format!("**{title}**\n\n{body}")),
    };
    section("", part("content").as_str().unwrap_or_default());
    section("", part("note").as_str().unwrap_or_default());
    let (completion, plan, recorded) = (part("completion"), part("plan"), part("fact"));
    section(text(completion, "summary"), text(completion, "report"));
    section("Progress", &progress(part("progress")));
    section(&humanized(text(recorded, "kind")), &fact(recorded));
    section("Success criteria", &lines("criteria", criterion));
    if !shows_plans {
        section("Plan", text(plan, "content"));
    }
    section("Added to the plan", text(plan, "note"));
    section("Tasks", &lines("tasks", task));
    (!shown.is_empty()).then(|| plain(bounded(&shown.join("\n\n"), TEXT_LIMIT)))
}

fn criterion(value: &Value) -> String {
    match text(value, "verify_command") {
        "" => format!("- {}", text(value, "text")),
        command => format!("- {} (`{command}`)", text(value, "text")),
    }
}

fn task(value: &Value) -> String {
    let task = plan_item(value);
    match task.status {
        PlanStatus::Completed => format!("- [x] {}", task.text),
        PlanStatus::Pending => format!("- [ ] {}", task.text),
        PlanStatus::InProgress => format!("- [ ] {} (in progress)", task.text),
        PlanStatus::Failed => format!("- [ ] {} (failed)", task.text),
    }
}

fn progress(value: &Value) -> String {
    let position = &value["position"];
    let blocker = &position["blocker"];
    facts(&[
        ("Stage", text(&position["stage"], "label")),
        ("Now", text(position, "activity")),
        (
            &humanized(text(blocker, "state")),
            text(blocker, "description"),
        ),
        ("To decide", text(&position["next_decision"], "description")),
        ("Result", text(value, "result")),
    ])
}

fn fact(value: &Value) -> String {
    let all = |key| {
        let texts = list(value, key).iter().filter_map(Value::as_str);
        texts.collect::<Vec<_>>().join("; ")
    };
    facts(&[
        ("Summary", text(value, "summary")),
        ("Candidate", text(value, "candidate")),
        ("Target", text(value, "target")),
        ("Basis", text(value, "basis")),
        ("Result", &text(value, "result").replace('_', " ")),
        ("Delivered", &all("deliverables")),
        ("Open", &all("open_gaps")),
    ])
}

fn facts(facts: &[(&str, &str)]) -> String {
    let known = facts.iter().filter(|(_, text)| !text.trim().is_empty());
    let lines = known.map(|(name, text)| format!("- {name}: {text}"));
    lines.collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn shown(args: Value, shows_plans: bool) -> Option<ToolContent> {
        written(args.as_object().unwrap(), shows_plans)
    }

    #[test]
    fn a_goal_reads_like_a_document() {
        let args = json!({
            "content": "Make add() handle strings\n",
            "criteria": [{"id": "C1", "text": "The tests pass", "verify_command": "make test"},
                {"id": "C2", "text": "It is documented"}],
            "plan": {"content": "1. Write a test\n2. Change `add`"},
            "tasks": [{"id": "1", "content": "Write a test", "status": "completed"},
                {"id": "2", "content": "Change it", "status": "in_progress"},
                {"id": "3", "content": "Ship it", "status": "pending"}],
            "push": "append",
        });
        let whole = "Make add() handle strings\n\n\
            **Success criteria**\n\n- The tests pass (`make test`)\n- It is documented\n\n\
            **Plan**\n\n1. Write a test\n2. Change `add`\n\n\
            **Tasks**\n\n- [x] Write a test\n- [ ] Change it (in progress)\n- [ ] Ship it";
        assert_eq!(shown(args.clone(), false), Some(plain(whole)));
        let (before, after) = whole.split_once("**Plan**").unwrap();
        let rest = after.split_once("**Tasks**").unwrap().1;
        assert_eq!(
            shown(args, true),
            Some(plain(format!("{before}**Tasks**{rest}")))
        );
    }

    #[test]
    fn a_change_of_the_goal_says_what_it_changes() {
        for (args, expected) in [
            (json!({"note": "Only numbers count"}), "Only numbers count"),
            (
                json!({"plan": {"note": "Skip step 2"}}),
                "**Added to the plan**\n\nSkip step 2",
            ),
            (
                json!({"completion": {"summary": "Done", "report": "All of it", "files_changed": []}}),
                "**Done**\n\nAll of it",
            ),
            (
                json!({"progress": {"position": {"stage": {"label": "Tests"}, "activity": "Fixing one",
                    "blocker": {"state": "waiting", "description": "The build"},
                    "next_decision": {"description": "Which name", "owner": {"kind": "user"}}},
                    "result": "9 of 10 pass"}}),
                "**Progress**\n\n- Stage: Tests\n- Now: Fixing one\n- Waiting: The build\n\
                    - To decide: Which name\n- Result: 9 of 10 pass",
            ),
            (
                json!({"fact": {"kind": "handed_off", "deliverables": ["a.rs", "b.rs"],
                    "open_gaps": ["No docs"], "result": "not_run"}}),
                "**Handed off**\n\n- Result: not run\n- Delivered: a.rs; b.rs\n- Open: No docs",
            ),
        ] {
            assert_eq!(shown(args, true), Some(plain(expected)));
        }
        assert_eq!(shown(json!({"plan": {"content": "1. Test"}}), true), None);
        assert_eq!(
            shown(json!({"tasks": 5, "note": {}, "plan": "x"}), false),
            None
        );
    }
}
