use super::tool_calls::{record, script};
use super::*;

#[test]
fn a_streamed_answer_is_never_repeated() {
    let mut fixture = Fixture::open(&[user("u1", "Hi")]);
    fixture.state("generating");
    fixture.event(json!({"type": "stream_started", "message_id": "a1"}));
    let updates = fixture.ops(
        "a1",
        json!([
            {"op": "append_reasoning", "text": "Hm"},
            {"op": "append_content", "text": "Hel"},
            {"op": "append_content", "text": "lo"},
        ]),
    );
    assert_eq!(
        updates,
        [thought("a1", "Hm"), text("a1", "Hel"), text("a1", "lo")]
    );

    // A snapshot in the middle of the turn, with a word that no delta brought.
    let mut draft = assistant("a1", "Hello, wor");
    draft["reasoning_content"] = json!("Hm");
    draft["finish_reason"] = Value::Null;
    fixture.messages.push(draft);
    let applied = fixture.snapshot();
    assert_eq!(applied.updates, [text("a1", ", wor")]);
    assert_eq!(
        fixture.ops("a1", json!([{"op": "append_content", "text": "ld"}])),
        [text("a1", "ld")]
    );

    fixture.event(json!({"type": "stream_finished", "message_id": "a1", "finish_reason": "stop"}));
    let last = json!({"type": "message_added", "index": 1,
        "message": assistant("a1", "Hello, world!")});
    assert_eq!(fixture.event(last.clone()).updates, [text("a1", "!")]);
    assert_eq!(fixture.event(last).updates, []);
}

#[test]
fn a_changed_answer_is_rewritten_instead_of_extended() {
    let mut fixture = Fixture::open(&[user("u1", "Hi")]);
    fixture.state("generating");
    fixture.ops("a1", json!([{"op": "append_content", "text": "Hello"}]));
    let applied = fixture.added(assistant("a1", "Help!"));
    assert_eq!(
        applied.updates,
        [Update::Rewritten {
            message_id: "a1".into(),
            role: Role::Agent,
            blocks: vec![Block::Text("Help!".into())],
        }]
    );
    let applied = fixture.updated(assistant("a1", "Help! Me"));
    assert_eq!(applied.updates, [text("a1", " Me")]);

    let applied = fixture.updated(user("u1", "Bye"));
    assert_eq!(
        applied.updates,
        [Update::Rewritten {
            message_id: "u1".into(),
            role: Role::User,
            blocks: vec![Block::Text("Bye".into())],
        }]
    );
}

#[test]
fn a_message_comes_before_its_calls() {
    let mut fixture = Fixture::open(&[]);
    let mut answer = assistant_calls("a1", &[("t1", "tree", json!({}))], true);
    answer["content"] = json!("Let me look");
    let updates = fixture.added(answer).updates;
    assert_eq!(updates[0], text("a1", "Let me look"));
    assert_eq!(tool(&updates[1..], "t1").id, "t1");
}

#[test]
fn text_is_split_between_characters_only() {
    let mut fixture = Fixture::open(&[]);
    fixture.ops("a1", json!([{"op": "append_content", "text": "caf"}]));
    // The bytes sent so far end inside of `é`.
    let applied = fixture.added(assistant("a1", "caé"));
    assert!(matches!(applied.updates[..], [Update::Rewritten { .. }]));
}

#[test]
fn an_aborted_draft_leaves_with_its_calls() {
    let mut fixture = Fixture::open(&[user("u1", "Hi")]);
    fixture.state("generating");
    fixture.ops(
        "a1",
        json!([
            {"op": "append_content", "text": "Let me look"},
            {"op": "set_tool_calls", "tool_calls": [{"id": "t1", "type": "function",
                "function": {"name": "cat", "arguments": "{\"pa"}}]},
        ]),
    );
    fixture.event(json!({"type": "stream_finished", "message_id": "a1", "finish_reason": "abort"}));
    let applied = fixture.event(json!({"type": "message_removed", "message_id": "a1"}));
    assert_eq!(
        applied.updates,
        [
            Update::Tool(ToolUpdate {
                id: "t1".into(),
                status: Some(ToolStatus::Cancelled),
                ..ToolUpdate::default()
            }),
            Update::Removed {
                message_ids: vec!["a1".into()],
            },
        ]
    );
}

#[test]
fn rewinding_removes_what_was_shown() {
    let mut fixture = Fixture::open(&[
        user("u1", "One"),
        assistant("a1", "First"),
        user("u2", "Two"),
        assistant("a2", "Second"),
    ]);
    let applied = fixture
        .event(json!({"type": "messages_truncated", "from_index": 2, "history_revision": "2"}));
    assert_eq!(
        applied.updates,
        [Update::Removed {
            message_ids: vec!["u2".into(), "a2".into()],
        }]
    );
}

#[test]
fn lost_removals_are_found_in_the_next_snapshot() {
    let rows = [
        user("u1", "One"),
        assistant("a1", "First"),
        user("u2", "Two"),
        assistant("a2", "Second"),
    ];
    let mut fixture = Fixture::open(&rows);
    let applied = fixture.chat.apply(Frame::Stale("gap".into())).unwrap();
    assert_eq!(applied.updates, []);
    assert!(!fixture.chat.view().current);

    // Everything after `a1` went, and the window begins after `u1`.
    fixture.revision = 2;
    fixture.messages = vec![rows[0].clone(), rows[1].clone(), user("u3", "Three")];
    let applied = fixture.chat.apply(fixture.frame(1)).unwrap();
    assert!(fixture.chat.view().current);
    assert_eq!(
        applied.updates,
        [
            Update::UserMessage(UserMessage {
                message_id: "u3".into(),
                blocks: vec![Block::Text("Three".into())],
                own_prompt: None,
            }),
            Update::Removed {
                message_ids: vec!["u2".into(), "a2".into()],
            },
        ]
    );
}

#[test]
fn rows_that_merely_left_the_window_stay() {
    let rows = [user("u1", "One"), assistant("a1", "First")];
    let mut fixture = Fixture::open(&rows);
    fixture.revision = 2;
    fixture.messages.push(user("u2", "Two"));
    fixture.messages.push(assistant("a2", "Second"));
    let applied = fixture.chat.apply(fixture.frame(2)).unwrap();
    assert_eq!(applied.updates.len(), 2, "{:#?}", applied.updates);
}

/// The engine sends the latest rows only, and more came than that.
#[test]
fn messages_that_nobody_will_see_are_reported() {
    let rows = [
        user("u1", "One"),
        assistant_calls("a1", &[("t1", "cat", json!({"paths": "a"}))], true),
        tool_row("r1", "t1", "text"),
        assistant("a2", "First"),
        user("u2", "Two"),
    ];
    let ended = Update::Tool(ToolUpdate {
        id: "t1".into(),
        status: Some(ToolStatus::Cancelled),
        ..ToolUpdate::default()
    });
    for (known, start, incomplete) in [(2, 4, true), (2, 2, false), (0, 4, true), (0, 0, false)] {
        let mut fixture = Fixture::open(&rows[..known]);
        fixture.chat.apply(Frame::Stale("gap".into())).unwrap();
        fixture.messages = rows.to_vec();
        let applied = fixture.chat.apply(fixture.frame(start)).unwrap();
        assert_eq!(applied.incomplete, incomplete, "{known} {start}");
        let is_closed = applied.updates.contains(&ended);
        assert_eq!(is_closed, (known, start) == (2, 4), "{applied:#?}");
    }

    let mut unread = Fixture::closed(&rows, TerminalOutput::None);
    let applied = unread.chat.apply(unread.frame(4)).unwrap();
    assert_eq!((applied.incomplete, applied.updates), (false, vec![]));
}

/// The answer that was being written is there, but not the message that came before its end.
#[test]
fn a_message_that_is_missing_before_an_answer_is_reported() {
    let mut fixture = Fixture::open(&[user("u1", "One")]);
    fixture.state("generating");
    fixture.ops("a1", json!([{"op": "append_content", "text": "Fir"}]));
    fixture.chat.apply(Frame::Stale("gap".into())).unwrap();
    fixture.messages.push(user("u2", "Two"));
    fixture.messages.push(assistant("a1", "First"));
    let applied = fixture.chat.apply(fixture.frame(2)).unwrap();
    assert!(applied.incomplete, "{applied:#?}");
    assert_eq!(applied.updates, [text("a1", "st")]);
}

/// The user took back a message from before the known ones, and stopped the next answer during a gap.
#[test]
fn an_answer_that_was_dropped_in_a_gap_does_not_go_on() {
    let ids = ["m1", "m2", "m3", "m4", "m5", "m6"];
    let rows = ids.map(|id| assistant(id, "Hello"));
    let mut fixture = Fixture::closed(&rows, TerminalOutput::None);
    fixture.chat.apply(fixture.frame(4)).unwrap();
    fixture.chat.replay();
    fixture.event(json!({"type": "messages_truncated", "from_index": 3, "history_revision": "2"}));
    (fixture.revision, fixture.state["runtime"]["state"]) = (2, json!("generating"));
    let call = json!({"id": "t1", "function": {"name": "cat", "arguments": "{\"paths\": \"a\"}"}});
    fixture.ops(
        "m7",
        json!([{"op": "set_tool_calls", "tool_calls": [call]}]),
    );
    fixture.chat.apply(Frame::Stale("gap".into())).unwrap();
    fixture.messages.truncate(3);
    fixture.messages.push(user("u1", "Something else"));
    let applied = fixture.chat.apply(fixture.frame(2)).unwrap();
    assert!(!applied.incomplete, "{applied:#?}");
    let status = tool(&applied.updates, "t1").status;
    assert_eq!(status, Some(ToolStatus::Cancelled), "{applied:#?}");
}

/// The model was still writing it when the stream broke. The window can begin right after it.
#[test]
fn the_missing_end_of_an_answer_is_reported() {
    for (start, incomplete) in [(1, false), (2, true)] {
        let mut fixture = Fixture::open(&[user("u1", "One")]);
        fixture.state("generating");
        fixture.ops("a1", json!([{"op": "append_content", "text": "Fir"}]));
        fixture.chat.apply(Frame::Stale("gap".into())).unwrap();
        fixture.state["runtime"]["state"] = json!("idle");
        fixture.messages.push(assistant("a1", "First"));
        fixture.messages.push(assistant("a2", "Second"));
        let applied = fixture.chat.apply(fixture.frame(start)).unwrap();
        assert_eq!(applied.incomplete, incomplete, "{applied:#?}");
        assert_eq!(applied.updates.contains(&text("a1", "st")), !incomplete);
    }
}

/// The chat was cut below what is known, and went on for longer than the window. The window begins
/// before the old end, but none of what is known is left.
#[test]
fn messages_missing_after_a_cut_are_reported() {
    let mut fixture = Fixture::open(&[
        user("u1", "One"),
        assistant("a1", "First"),
        user("u2", "Two"),
        assistant("a2", "Second"),
        user("u3", "Three"),
        assistant_calls("a3", &[("t1", "cat", json!({"paths": "a"}))], true),
    ]);
    fixture.chat.apply(Frame::Stale("gap".into())).unwrap();
    // Cut after `a1`. The new second and third message will never be seen.
    fixture.revision = 2;
    fixture.messages.truncate(2);
    for id in ["n1", "n2", "n3", "n4", "n5"] {
        fixture.messages.push(assistant(id, "More"));
    }
    let applied = fixture.chat.apply(fixture.frame(4)).unwrap();
    let ended = tools(&applied.updates)
        .iter()
        .any(|call| call.id == "t1" && call.status == Some(ToolStatus::Cancelled));
    assert_eq!((applied.incomplete, ended), (true, true), "{applied:#?}");
}

/// Its own call has returned, if only among the missing messages, but the script goes on, and with it what
/// it called.
#[test]
fn a_script_in_the_background_goes_on_though_messages_are_missing() {
    for is_known_to_return in [true, false] {
        let mut fixture = Fixture::open(&[]);
        let code = json!({"code": "await web(url='https://a.example')"});
        fixture.calls("a1", &[("t1", "python", code)]);
        script(
            &mut fixture,
            json!({"kind": "started", "background": false}),
        );
        let call = record(1, "web", json!({"url": "https://a.example"}), "running");
        script(
            &mut fixture,
            json!({"kind": "call_started", "record": call}),
        );
        script(&mut fixture, json!({"kind": "detached"}));
        let mut row = tool_row("r1", "t1", "The run continues in the background");
        row["python"] = json!({"schema": 1, "run_id": "r", "status": "running",
            "background": true, "calls": [call], "stdout_preview": "", "result_preview": "",
            "error": null});
        match is_known_to_return {
            true => drop(fixture.added(row)),
            false => fixture.messages.push(row),
        }

        fixture.chat.apply(Frame::Stale("gap".into())).unwrap();
        for id in ["m1", "m2", "m3"] {
            fixture.messages.push(assistant(id, "More"));
        }
        // The engine says in the same frame that both go on.
        fixture.state["runtime"]["python_runs"] = json!([{"tool_call_id": "t1", "run_id": "r",
            "status": "background", "started_at_ms": 1, "calls": [call], "stdout_tail": ""}]);
        let applied = fixture.chat.apply(fixture.frame(4)).unwrap();
        assert!(applied.incomplete);
        let told = tools(&applied.updates);
        let ended: Vec<_> = told.iter().map(|call| (&*call.id, call.status)).collect();
        let expected = match is_known_to_return {
            true => vec![],
            false => vec![("t1", Some(ToolStatus::Cancelled))],
        };
        assert_eq!(ended, expected);
    }
}

#[test]
fn an_event_after_a_gap_is_refused_and_a_repeated_one_ignored() {
    let mut fixture = Fixture::open(&[]);
    let event = |seq: u64, text: &str| {
        Frame::Delta(
            json!({"type": "message_added", "seq": seq.to_string(), "index": 0,
            "message": assistant(text, text)}),
        )
    };
    assert_eq!(
        fixture.chat.apply(event(10, "old")).unwrap(),
        Applied::default()
    );
    assert!(fixture.chat.apply(event(12, "early")).is_err());
    assert!(!fixture.chat.view().current);
    // Nothing is believed until the next snapshot.
    assert_eq!(
        fixture.chat.apply(event(11, "late")).unwrap(),
        Applied::default()
    );
    assert!(fixture.chat.apply(Frame::Snapshot(json!("?"))).is_err());
    fixture.seq = 12;
    fixture.messages = vec![assistant("a1", "Hello")];
    assert_eq!(fixture.snapshot().updates, [text("a1", "Hello")]);
}

#[test]
fn the_echo_of_an_own_prompt_is_recognized() {
    let mut fixture = Fixture::open(&[]);
    fixture.chat.expect_prompt("client-1", "request-1");
    let mut mine = user("u1", "Mine");
    mine["client_message_id"] = json!("client-1");
    let mut other = user("u2", "Other");
    other["client_message_id"] = json!("client-2");
    let own = |applied: Applied| match &applied.updates[..] {
        [Update::UserMessage(message)] => message.own_prompt.clone(),
        other => panic!("{other:#?}"),
    };
    assert_eq!(own(fixture.added(mine)).as_deref(), Some("request-1"));
    assert_eq!(own(fixture.added(other)), None);
}

/// The model's stream breaks while it writes a call, before it has said anything. The engine drops
/// that message, and older engines do not say so with `message_removed`.
#[test]
fn a_call_whose_stream_broke_does_not_stay_open() {
    let mut fixture = Fixture::open(&[user("u1", "Hi")]);
    fixture.state("generating");
    fixture.event(json!({"type": "stream_started", "message_id": "a1"}));
    let ops = json!([
        {"op": "set_tool_calls", "tool_calls": [{"id": "t1", "type": "function",
            "function": {"name": "python", "arguments": "{\"code\": \"pri"}}]},
        {"op": "add_server_content_block", "block": {"type": "server_tool_use", "id": "s1",
            "name": "web_search", "input": {"query": "acp"}}},
    ]);
    assert!(tool(&fixture.ops("a1", ops), "t1").first);
    let end =
        json!({"type": "stream_finished", "message_id": "a1", "finish_reason": "interrupted"});
    let updates = fixture.event(end).updates;
    for call in ["t1", "s1"] {
        let status = tool(&updates, call).status;
        assert_eq!(status, Some(ToolStatus::Cancelled), "{call}");
    }
}

#[test]
fn what_the_engine_keeps_for_itself_stays_hidden() {
    let mut fixture = Fixture::open(&[]);
    for role in [
        "system",
        "plan",
        "goal",
        "event",
        "cd_instruction",
        "plain_text",
        "new_role",
    ] {
        let row = json!({"message_id": role, "role": role, "content": "secret"});
        assert_eq!(fixture.added(row).updates, [], "{role}");
    }
    let mut hidden = assistant("a1", "private");
    hidden["_ui_only"] = json!(true);
    assert_eq!(fixture.added(hidden).updates, []);
    let files = json!({"message_id": "f1", "role": "context_file",
        "content": [{"file_name": "a.rs", "file_content": "x", "line1": 1, "line2": 1}]});
    assert_eq!(fixture.added(files).updates, []);
}

#[test]
fn the_chat_of_a_child_agent_begins_with_its_task() {
    let spawned = json!({"config_name": "subagent"});
    let told = |source: &str, payload: &Value, content: &str| {
        let mut row = assignment("e1", "");
        row["event"]["source"] = json!(source);
        row["event"]["payload"] = payload.clone();
        row["content"] = json!(content);
        let updates = Fixture::open(&[]).added(row).updates;
        let [Update::UserMessage(message)] = &updates[..] else {
            assert_eq!(updates, []);
            return None;
        };
        assert_eq!(
            (&message.message_id[..], &message.own_prompt),
            ("e1", &None)
        );
        match &message.blocks[..] {
            [Block::Text(text)] => Some(text.clone()),
            other => panic!("{other:?}"),
        }
    };
    let as_the_tool_writes_it = |task: &str| {
        let row = assignment("e1", task);
        told("agents.spawn", &spawned, row["content"].as_str().unwrap())
    };
    let expected = |task: &str| Some(format!("{task}\n\n# Expected Result\nA short report."));
    // Also a task that is about such prompts.
    for task in [
        "Look around",
        "Shorten\n\n# Your Task\nand\n\n# Active peers\nin it",
    ] {
        assert_eq!(as_the_tool_writes_it(task), expected(task));
    }
    // Refact starts some children without the tool.
    let bare = "Check it\n\n## Configured child role instructions\nYou are careful.";
    let spawn = "agents.spawn";
    assert_eq!(told(spawn, &spawned, bare).as_deref(), Some("Check it"));
    // The report about a child, in the chat of its parent.
    let report = json!({"config_name": "subagent", "agent_id": "bg-1", "status": "completed"});
    assert_eq!(told(spawn, &report, "It has finished"), None);
    assert_eq!(told("agents.message", &spawned, "Hello"), None);
    assert_eq!(told(spawn, &Value::Null, "Hello"), None);
    assert_eq!(told(spawn, &spawned, " "), None);
}

#[test]
fn a_message_that_becomes_private_is_taken_back() {
    let mut fixture = Fixture::open(&[]);
    fixture.ops(
        "a1",
        json!([
            {"op": "append_content", "text": "Half an ans"},
            {"op": "set_tool_calls", "tool_calls": [{"id": "t1", "type": "function",
                "function": {"name": "tree", "arguments": ""}}]},
        ]),
    );
    let mut interrupted = assistant("a1", "Half an ans");
    interrupted["_ui_only"] = json!(true);
    interrupted["finish_reason"] = json!("interrupted");
    let updates = fixture.added(interrupted).updates;
    assert_eq!(updates.len(), 2);
    assert_eq!(
        updates[0],
        Update::Removed {
            message_ids: vec!["a1".into()],
        }
    );
    assert_eq!(
        tool(&updates, "t1").status,
        Some(ToolStatus::Cancelled),
        "the call never ran"
    );
}

#[test]
fn images_and_attachments_are_content() {
    let mut fixture = Fixture::open(&[]);
    let row = json!({"message_id": "u1", "role": "user", "content": [
        {"m_type": "text", "m_content": "Look"},
        {"m_type": "image/png", "m_content": "aGk="},
        {"m_type": "attachment",
            "m_content": "{\"name\":\"a.pdf\",\"mime\":\"application/pdf\",\"bytes\":3,\"path\":\"attachment-0.pdf\"}"},
    ]});
    let image = Block::Image {
        mime_type: "image/png".into(),
        data: "aGk=".into(),
    };
    assert_eq!(
        fixture.added(row).updates,
        [Update::UserMessage(UserMessage {
            message_id: "u1".into(),
            blocks: vec![
                Block::Text("Look".into()),
                image.clone(),
                Block::Text("[Attached file: a.pdf]".into())
            ],
            own_prompt: None,
        })]
    );
    let row = json!({"message_id": "a1", "role": "assistant", "finish_reason": "stop", "content": [
        {"m_type": "text", "m_content": "Here"},
        {"m_type": "image/png", "m_content": "aGk="},
    ]});
    assert_eq!(
        fixture.added(row).updates,
        [
            text("a1", "Here"),
            Update::Media {
                message_id: "a1".into(),
                block: image
            }
        ]
    );
}

#[test]
fn sources_follow_the_finished_answer_once() {
    let mut fixture = Fixture::open(&[]);
    let page = json!({"type": "url_citation", "url": "https://a.example/x", "title": "A"});
    let updates = fixture.ops(
        "a1",
        json!([{"op": "append_content", "text": "It is so"}, {"op": "add_citation", "citation": page}]),
    );
    assert_eq!(updates, [text("a1", "It is so")]);
    let mut done = assistant("a1", "It is so.");
    done["citations"] = json!([page, page, {"url": "javascript:alert(1)", "title": "B"}]);
    assert_eq!(
        fixture.added(done.clone()).updates,
        [
            text("a1", "."),
            text("a1", "\n\n**Sources**\n- [A](https://a.example/x)\n")
        ]
    );
    assert_eq!(fixture.updated(done).updates, []);
}
