use super::*;

pub(super) fn conversation() -> Vec<Value> {
    let mut answer = assistant_calls("a1", &[("t1", "cat", json!({"paths": "a.rs"}))], true);
    answer["content"] = json!("Reading");
    answer["reasoning_content"] = json!("Hm");
    let mut answered = assistant("a2", "Done");
    answered["usage"] = json!({"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 115,
        "cache_read_input_tokens": 100, "metering_usd": {"prompt_usd": 0.1, "generated_usd": 0.1,
            "total_usd": 0.25}});
    vec![
        json!({"message_id": "s", "role": "system", "content": "secret"}),
        user("u1", "Read"),
        answer,
        tool_row("r1", "t1", "1 | fn main"),
        answered,
    ]
}

/// Says each kind of update once, in order.
pub(super) fn outline(updates: &[Update]) -> Vec<String> {
    updates
        .iter()
        .map(|update| match update {
            Update::UserMessage(message) => format!("user {}", message.message_id),
            Update::Text(delta) => format!("text {}: {}", delta.message_id, delta.text),
            Update::Thought(delta) => format!("thought {}: {}", delta.message_id, delta.text),
            Update::Tool(tool) => format!("tool {} {:?}", tool.id, tool.status),
            Update::Terminal(terminal) => format!("terminal {}", terminal.terminal_id),
            Update::Failure(failure) => format!("failure {}", failure.id),
            Update::Usage(_) => "usage".into(),
            Update::ReplayComplete => "complete".into(),
            other => format!("{other:?}"),
        })
        .collect()
}

const WHOLE: [&str; 7] = [
    "user u1",
    "thought a1: Hm",
    "text a1: Reading",
    "tool t1 Some(Completed)",
    "text a2: Done",
    "usage",
    "complete",
];

#[test]
fn a_replay_tells_the_final_state_in_order() {
    let mut fixture = Fixture::closed(&conversation(), TerminalOutput::None);
    let applied = fixture.snapshot();
    assert_eq!(applied.updates, [], "nothing is told before the replay");
    assert!(applied.changes.contains(&Change::Run));
    let updates = fixture.chat.replay();
    assert_eq!(outline(&updates), WHOLE);
    assert_eq!(outline(&fixture.chat.replay()), WHOLE);
    assert_eq!(fixture.snapshot().updates, []);
}

/// Answers history requests like the engine, one row per page.
pub(super) fn serve(rows: &[Value], call: &EngineCall) -> Value {
    let query = |name: &str| {
        let found = call.query.iter().find(|(key, _)| key == name);
        found.map(|(_, value)| value.clone()).unwrap()
    };
    assert_eq!(query("revision"), "1");
    if call.path == "/chats/c1/history/message" {
        return rows[query("index").parse::<usize>().unwrap()].clone();
    }
    assert_eq!(call.path, "/chats/c1/history");
    let before: usize = query("before").parse().unwrap();
    json!({"start": before - 1, "revision": "1", "messages": [rows[before - 1]]})
}

#[test]
fn older_pages_complete_the_conversation() {
    let rows = conversation();
    let mut fixture = Fixture::closed(&rows, TerminalOutput::None);
    fixture.chat.apply(fixture.frame(4)).unwrap();
    let mut calls = 0;
    while let Some(call) = fixture.chat.missing_history(None) {
        calls += 1;
        fixture
            .chat
            .add_history(None, &call, serve(&rows, &call))
            .unwrap();
    }
    assert_eq!(calls, 4);
    assert_eq!(outline(&fixture.chat.replay()), WHOLE);
}

#[test]
fn an_answer_that_no_longer_fits_is_ignored() {
    let rows = conversation();
    let mut fixture = Fixture::closed(&rows, TerminalOutput::None);
    fixture.chat.apply(fixture.frame(4)).unwrap();
    let old = fixture.chat.missing_history(None).unwrap();
    fixture.event(
        json!({"type": "message_removed", "message_id": "a2", "index": 4,
        "history_revision": "2"}),
    );
    assert_eq!(
        fixture.chat.add_history(None, &old, serve(&rows, &old)),
        Ok(())
    );
    let fresh = fixture.chat.missing_history(None).unwrap();
    assert_ne!(fresh, old);
    for nonsense in [Value::Null, json!("<html>"), json!([1])] {
        assert!(fixture.chat.add_history(None, &fresh, nonsense).is_err());
    }
    let elsewhere = json!({"start": 1, "revision": "2", "messages": [rows[1]]});
    assert!(fixture.chat.add_history(None, &fresh, elsewhere).is_err());
}

#[test]
fn large_rows_are_fetched_and_very_old_outputs_stay_summaries() {
    let call = |n: usize| {
        let id = format!("t{n}");
        assistant_calls(
            &format!("a{n}"),
            &[(&id, "web", json!({"url": "https://a"}))],
            true,
        )
    };
    let result = |n: usize| tool_row(&format!("r{n}"), &format!("t{n}"), &format!("page {n}"));
    let rows: Vec<Value> = (0..40).flat_map(|n| [call(n), result(n)]).collect();
    // What the engine sends in place of the oldest and the newest result.
    let summary = |n: usize| {
        json!({"message_id": format!("r{n}"), "role": "tool", "content": "",
            "tool_call_id": format!("t{n}"), "deferred_output": true})
    };
    let mut sent = rows.clone();
    sent[1] = summary(0);
    sent[79] = summary(39);
    sent[78] = json!({"role": "plain_text", "content": "", "deferred_history_row": true});
    let mut fixture = Fixture::closed(&sent, TerminalOutput::None);
    fixture.snapshot();
    let mut asked = Vec::new();
    while let Some(call) = fixture.chat.missing_history(None) {
        asked.push(call.query[0].1.clone());
        fixture
            .chat
            .add_history(None, &call, serve(&rows, &call))
            .unwrap();
    }
    assert_eq!(asked, ["79", "78"]);
    let updates = fixture.chat.replay();
    assert_eq!(tool(&updates, "t39").content, Some(vec![block("page 39")]));
    let old = tool(&updates, "t0");
    assert_eq!(old.status, Some(ToolStatus::Completed));
    assert_eq!(
        old.content,
        Some(vec![block(
            "[This output is too large to show here. The chat in Refact has the full text.]"
        )])
    );
}

#[test]
fn a_summary_does_not_erase_what_was_streamed() {
    let mut fixture = Fixture::open(&[]);
    let args = json!({"path": "a.rs", "content": "x\n"});
    fixture.ops(
        "a1",
        json!([
            {"op": "append_content", "text": "Writing"},
            {"op": "set_tool_calls", "tool_calls": [{"id": "t1", "type": "function",
                "function": {"name": "create_textdoc", "arguments": args.to_string()}}]},
        ]),
    );
    let applied = fixture.added(
        json!({"message_id": "a1", "role": "assistant", "content": "",
        "finish_reason": "tool_calls", "deferred_output": true, "tool_calls": [{"id": "t1",
            "type": "function", "function": {"name": "create_textdoc", "arguments": "{}"}}]}),
    );
    assert_eq!(applied.updates, []);
}

#[test]
fn a_skipped_history_is_not_told_but_open_calls_are() {
    let mut rows = conversation();
    rows.push(assistant_calls(
        "a3",
        &[("t2", "web", json!({"url": "https://a.example"}))],
        true,
    ));
    let mut fixture = Fixture::closed(&rows, TerminalOutput::None);
    fixture.state["runtime"]["state"] = json!("executing_tools");
    fixture.snapshot();
    fixture.chat.skip_history();
    assert_eq!(outline(&fixture.chat.current_state()), ["usage"]);
    assert_eq!(fixture.snapshot().updates.len(), 1, "the call that runs");
    let applied = fixture.updated(assistant("a2", "Done."));
    assert_eq!(applied.updates, [text("a2", ".")]);

    let mut fixture = Fixture::closed(&rows, TerminalOutput::None);
    fixture.snapshot();
    fixture.chat.skip_history();
    let applied = fixture.added(tool_row("r2", "t2", "page"));
    let update = tool(&applied.updates, "t2");
    assert!(update.first, "the client never saw it");
    assert_eq!(update.status, Some(ToolStatus::Completed));
    assert_eq!(update.title.as_deref(), Some("Fetch https://a.example"));
}

#[test]
fn a_replayed_command_brings_its_terminal() {
    let mut row = tool_row(
        "r1",
        "t1",
        "hi\n\n\nThe command was running 0.1s, finished with exit code 0\n",
    );
    row["exec"] = json!({"process_id": "p1", "status": "exited", "exit_code": 0,
        "command": "echo hi", "cwd": "/work", "mode": "foreground"});
    let rows = [
        assistant_calls(
            "a1",
            &[("t1", "shell", json!({"command": "echo hi"}))],
            true,
        ),
        row,
    ];
    let mut fixture = Fixture::closed(&rows, TerminalOutput::Zed);
    fixture.snapshot();
    let updates = fixture.chat.replay();
    assert!(tool(&updates, "t1").first);
    assert_eq!(
        terminal(&updates, "t1"),
        [
            TerminalEvent::Started {
                command: "echo hi".into(),
                cwd: Some("/work".into()),
            },
            TerminalEvent::Output("hi\n".into()),
            TerminalEvent::Exited {
                code: Some(0),
                signal: None,
            },
        ]
    );
}
