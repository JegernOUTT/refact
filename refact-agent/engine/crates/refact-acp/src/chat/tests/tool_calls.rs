use super::*;

fn chunk(file: &str, line: usize, removed: &str, added: &str) -> Value {
    json!({"file_name": file, "file_action": "edit", "line1": line, "line2": line,
        "lines_remove": removed, "lines_add": added, "file_name_rename": null,
        "application_details": ""})
}

fn streamed(arguments: &str) -> Value {
    json!([{"op": "set_tool_calls", "tool_calls": [{"id": "t1", "index": 0, "type": "function",
        "function": {"name": "update_textdoc", "arguments": arguments}}]}])
}

#[test]
fn a_goal_is_shown_as_the_agent_wrote_it() {
    let set = json!({"content": "Ship it", "plan": {"content": "1. Test"}});
    let change = json!({"plan": {"content": "1. Test more"}, "push": "append"});
    let calls = [("t1", "set_goal", set), ("t2", "update_goal", change)];
    let mut failed = tool_row("r2", "t2", "no goal to update");
    failed["tool_failed"] = json!(true);
    let rows = [
        assistant_calls("a1", &calls, true),
        tool_row("r1", "t1", "{\"version\":1,\"supersedes\":null}"),
        failed,
    ];
    for (plan_updates, goal, plan) in [
        (
            false,
            "Ship it\n\n**Plan**\n\n1. Test",
            Some("**Plan**\n\n1. Test more"),
        ),
        (true, "Ship it", None),
    ] {
        let features = Features {
            plan_updates,
            ..Features::default()
        };
        let mut fixture = Fixture::for_client(&rows, features);
        fixture.snapshot();
        let updates = fixture.chat.replay();
        let (set, change) = (tool(&updates, "t1"), tool(&updates, "t2"));
        assert_eq!(set.title.as_deref(), Some("Set the goal"));
        assert_eq!(set.content, Some(vec![block(goal)]));
        assert_eq!(change.title.as_deref(), Some("Update the plan"));
        let shown: Vec<_> = plan.into_iter().chain(["no goal to update"]).collect();
        assert_eq!(change.content, Some(shown.into_iter().map(block).collect()));
    }
}

#[test]
fn an_edit_is_reported_from_first_word_to_result() {
    let mut fixture = Fixture::open(&[user("u1", "Edit")]);
    fixture.state("generating");
    let updates = fixture.ops("a1", streamed("{\"path\":\"src/"));
    let first = tool(&updates, "t1");
    assert!(first.first);
    assert_eq!(first.title.as_deref(), Some("Edit a file"));
    assert_eq!(first.status, Some(ToolStatus::Pending));
    assert_eq!((&first.raw_input, &first.content), (&None, &None));
    assert_eq!(fixture.ops("a1", streamed("{\"path\":\"src/a.")), []);

    let args = json!({"path": "src/a.rs", "old_str": "x\n", "replacement": "y\n"});
    let updates = fixture.ops("a1", streamed(&args.to_string()));
    let complete = tool(&updates, "t1");
    assert!(!complete.first);
    assert_eq!(complete.title.as_deref(), Some("Edit src/a.rs"));
    assert_eq!(complete.raw_input, Some(args.clone()));
    assert_eq!((complete.kind, complete.status), (None, None));
    let proposed = FileDiff {
        path: "/work/src/a.rs".into(),
        old_text: Some("x\n".into()),
        new_text: "y\n".into(),
        hunks: None,
    };
    assert_eq!(
        complete.content,
        Some(vec![ToolContent::Diff(proposed.clone())])
    );

    let calls = [("t1", "update_textdoc", args)];
    assert_eq!(
        fixture.added(assistant_calls("a1", &calls, false)).updates,
        []
    );
    let applied = fixture.updated(assistant_calls("a1", &calls, true));
    assert_eq!(
        applied.updates,
        [Update::Tool(ToolUpdate {
            id: "t1".into(),
            status: Some(ToolStatus::InProgress),
            ..ToolUpdate::default()
        })]
    );

    let mut hunk = chunk("/work/src/a.rs", 7, "x\n", "y\n");
    hunk["lines_before"] = json!("w\n");
    let applied = fixture.added(
        json!({"message_id": "r1", "role": "diff", "tool_call_id": "t1",
        "content": json!([hunk]).to_string(), "diff_state": "applied",
        "edit_result": {"version": 1, "model_content": "for the model"}}),
    );
    let done = tool(&applied.updates, "t1");
    assert_eq!(done.status, Some(ToolStatus::Completed));
    assert_eq!(
        done.locations,
        Some(vec![Location {
            path: "/work/src/a.rs".into(),
            line: Some(7),
        }])
    );
    assert_eq!(
        done.content,
        Some(vec![ToolContent::Diff(FileDiff {
            old_text: Some("w\nx\n".into()),
            new_text: "w\ny\n".into(),
            ..proposed
        })])
    );
}

#[test]
fn an_empty_object_counts_as_arguments_only_at_the_end() {
    let mut fixture = Fixture::open(&[]);
    let call = |arguments: &str| {
        json!([{"op": "set_tool_calls", "tool_calls": [{"id": "t1", "type": "function",
            "function": {"name": "tree", "arguments": arguments}}]}])
    };
    let updates = fixture.ops("a1", call("{}"));
    assert_eq!(tool(&updates, "t1").raw_input, None);
    fixture.ops("a1", call(""));
    let applied = fixture.event(
        json!({"type": "stream_finished", "message_id": "a1", "finish_reason": "tool_calls"}),
    );
    assert_eq!(
        tool(&applied.updates, "t1").raw_input,
        Some(json!({})),
        "{:#?}",
        applied.updates
    );
}

#[test]
fn a_call_without_a_name_waits() {
    let mut fixture = Fixture::open(&[]);
    let call = json!([{"op": "set_tool_calls", "tool_calls": [
        {"id": "t1", "type": "function", "function": {"name": "", "arguments": ""}}]}]);
    assert_eq!(fixture.ops("a1", call), []);
}

#[test]
fn failed_refused_and_interrupted_calls_do_not_look_completed() {
    for (text, status) in [
        ("⚠️ no such file", ToolStatus::Failed),
        ("Tool call denied by user.", ToolStatus::Failed),
        (
            "Tool call has no result: the engine stopped before it finished. It was not retried; \
             any effects it had are unknown.",
            ToolStatus::Failed,
        ),
        (
            "Tool call cancelled by interruption.",
            ToolStatus::Cancelled,
        ),
        (
            "Tool call not run: the batch stopped before it started. Call it again if it is still \
             needed.",
            ToolStatus::Cancelled,
        ),
    ] {
        let mut fixture = Fixture::open(&[]);
        fixture.calls("a1", &[("t1", "web", json!({"url": "https://a.example"}))]);
        let mut row = tool_row("r1", "t1", text);
        row["tool_failed"] = json!(true);
        let applied = fixture.added(row);
        let update = tool(&applied.updates, "t1");
        assert_eq!(update.status, Some(status), "{text}");
        assert_eq!(update.content, Some(vec![block(text)]));
    }
}

#[test]
fn a_paused_call_waits_for_its_permission() {
    let mut fixture = Fixture::open(&[]);
    fixture.calls("a1", &[("t1", "rm", json!({"path": "a.rs"}))]);
    let applied = fixture.event(
        json!({"type": "pause_required", "pause_id": "p1", "reasons": [
        {"type": "confirmation", "tool_name": "rm", "command": "rm a.rs", "rule": "default",
            "tool_call_id": "t1", "integr_config_path": null}]}),
    );
    assert_eq!(
        tool(&applied.updates, "t1").status,
        Some(ToolStatus::Pending)
    );
    assert!(applied.changes.contains(&Change::Pause));
    let pause = fixture.chat.view().pause.as_ref().unwrap();
    assert_eq!(pause.id.as_deref(), Some("p1"));
    assert_eq!(pause.reasons[0].kind, "confirmation");
    let applied = fixture.event(json!({"type": "pause_cleared"}));
    assert_eq!(
        tool(&applied.updates, "t1").status,
        Some(ToolStatus::InProgress)
    );
    assert_eq!(fixture.chat.view().pause, None);
}

#[test]
fn files_that_were_read_are_shown_with_their_place() {
    let mut fixture = Fixture::open(&[]);
    fixture.calls("a1", &[("t1", "cat", json!({"paths": "src/a.rs:3-4"}))]);
    let applied = fixture.added(json!({"message_id": "r1", "role": "context_file",
        "tool_call_id": "t1", "content": [{"file_name": "/work/src/a.rs",
            "file_content": "let a;\nlet b;\n", "line1": 3, "line2": 4}]}));
    let read = tool(&applied.updates, "t1");
    assert_eq!(read.status, Some(ToolStatus::Completed));
    assert_eq!(
        read.content,
        Some(vec![
            block("`/work/src/a.rs:3-4`"),
            block("```rs\nlet a;\nlet b;\n```")
        ])
    );
    // The place was known from the arguments.
    assert_eq!(read.locations, None);
}

#[test]
fn the_result_of_an_mcp_call_names_server_and_tool() {
    let mut fixture = Fixture::open(&[]);
    let updates = fixture.calls("a1", &[("t1", "mcp_stdio_my_server_find", json!({"q": 1}))]);
    let guess = tool(&updates, "t1").facts.clone().unwrap().mcp.unwrap();
    assert_eq!((&*guess.server, &*guess.tool), ("my", "server_find"));
    let mut row = tool_row("r1", "t1", "found");
    row["mcp"] = json!({"server": "mcp_stdio_my_server", "tool": "find", "status": "success"});
    row["tool_output"] = json!({"hits": 1});
    let applied = fixture.added(row);
    let update = tool(&applied.updates, "t1");
    assert_eq!(update.title.as_deref(), Some("my_server: find"));
    let mcp = update.facts.clone().unwrap().mcp.unwrap();
    assert_eq!((&*mcp.server, &*mcp.tool), ("my_server", "find"));
    assert_eq!(update.raw_output, Some(json!({"hits": 1})));
}

/// Such as the single tool of a JetBrains IDE.
#[test]
fn an_mcp_tool_that_takes_a_command_is_shown_like_a_shell() {
    let mut fixture = Fixture::with(&[], TerminalOutput::JetBrains);
    let call = json!({"tool_name": "docs_run", "args": {"command": "lint\na.py"}});
    let updates = fixture.calls("a1", &[("t1", "mcp_call", call)]);
    let shown = tool(&updates, "t1");
    // Without a copy of the command, which Air would take for its purpose.
    assert_eq!(
        shown.content,
        Some(vec![ToolContent::Terminal("t1".into())])
    );
    assert_eq!(shown.kind, Some(ToolKind::Execute));
    assert_eq!(terminal(&updates, "t1"), []);
    let mut row = tool_row("r1", "t1", "");
    row["content"] = json!([{"m_type": "text", "m_content": "1 problem"},
        {"m_type": "image/png", "m_content": "AAAA"}]);
    row["tool_output"] = json!({"problems": 1});
    let applied = fixture.added(row);
    assert_eq!(
        terminal(&applied.updates, "t1"),
        [
            TerminalEvent::Started {
                command: "lint\na.py".into(),
                cwd: Some("/work".into()),
            },
            TerminalEvent::Output("1 problem".into()),
            TerminalEvent::Exited {
                code: None,
                signal: None,
            },
        ]
    );
    let done = tool(&applied.updates, "t1");
    assert_eq!(done.raw_output, None);
    let content = done.content.as_ref().unwrap();
    assert!(
        matches!(content[1], ToolContent::Block(Block::Image { .. })),
        "{content:?}"
    );
}

/// A chat with many MCP tools has a single one that calls the others.
#[test]
fn a_call_of_another_tool_is_shown_as_that_tool() {
    let mut fixture = Fixture::open(&[]);
    let arguments = json!({"command": "lint a.py", "force": true});
    let call = json!({"tool_name": "docs_run", "args": arguments});
    let updates = fixture.calls("a1", &[("t1", "mcp_call", call)]);
    let shown = tool(&updates, "t1");
    assert_eq!(shown.title.as_deref(), Some("docs: lint a.py"));
    assert_eq!(shown.raw_input, Some(arguments));
    let nothing = json!({"tool_name": "docs_run"});
    let updates = fixture.calls("a2", &[("t2", "mcp_call", nothing.clone())]);
    assert_eq!(tool(&updates, "t2").raw_input, Some(nothing));
}

#[test]
fn a_call_that_the_provider_runs_ends_with_its_message() {
    let mut fixture = Fixture::open(&[]);
    let updates = fixture.ops(
        "a1",
        json!([{"op": "add_server_content_block", "block": {"type": "server_tool_use",
            "id": "s1", "name": "web_search", "input": {"query": "rust"}}}]),
    );
    let search = tool(&updates, "s1");
    assert_eq!(search.title.as_deref(), Some("Search the web: rust"));
    assert_eq!(search.status, Some(ToolStatus::InProgress));
    let updates = fixture.ops(
        "a1",
        json!([{"op": "add_server_content_block", "block": {"type": "web_search_tool_result",
            "tool_use_id": "s1", "content": [{"type": "web_search_result", "title": "Rust",
                "url": "https://rust-lang.org", "encrypted_content": "secret"}]}}]),
    );
    let found = tool(&updates, "s1");
    assert_eq!(found.status, Some(ToolStatus::Completed));
    assert_eq!(
        found.content,
        Some(vec![block("- [Rust](https://rust-lang.org)\n")])
    );

    // OpenAI reports a finished call and no result.
    let updates = fixture.ops(
        "a1",
        json!([{"op": "add_server_content_block", "block": {"type": "web_search_call",
            "payload": {"id": "ws_1", "type": "web_search_call", "status": "completed",
                "action": {"type": "search", "query": "tokio"}}}}]),
    );
    assert_eq!(
        tool(&updates, "ws_1").title.as_deref(),
        Some("Search the web: tokio")
    );
    let applied = fixture
        .event(json!({"type": "stream_finished", "message_id": "a1", "finish_reason": "stop"}));
    assert_eq!(
        tool(&applied.updates, "ws_1").status,
        Some(ToolStatus::Completed)
    );
}

// Scripts

pub(super) fn record(seq: u32, tool: &str, args: Value, status: &str) -> Value {
    json!({"seq": seq, "call_id": format!("py_r_{seq}"), "tool": tool,
        "args_preview": args.to_string(), "status": status, "summary": "", "started_at_ms": 1,
        "duration_ms": null, "approval": "not_needed", "diffs": []})
}

pub(super) fn script(fixture: &mut Fixture, update: Value) -> Applied {
    fixture.event(
        json!({"type": "python_run_update", "tool_call_id": "t1", "run_id": "r",
        "update": update}),
    )
}

fn running_script() -> Fixture {
    let mut fixture = Fixture::open(&[]);
    fixture.calls(
        "a1",
        &[(
            "t1",
            "python",
            json!({"description": "Tidy up", "code": "await rm(path='a')"}),
        )],
    );
    script(
        &mut fixture,
        json!({"kind": "started", "background": false}),
    );
    fixture
}

#[test]
fn a_script_shows_its_code_its_output_and_its_own_calls() {
    let mut fixture = Fixture::open(&[]);
    let updates = fixture.calls(
        "a1",
        &[(
            "t1",
            "python",
            json!({"description": "Tidy up", "code": "print(1)"}),
        )],
    );
    let first = tool(&updates, "t1");
    assert_eq!(first.title.as_deref(), Some("Tidy up"));
    assert_eq!(first.content, Some(vec![block("```python\nprint(1)\n```")]));

    script(
        &mut fixture,
        json!({"kind": "started", "background": false}),
    );
    let call = record(
        1,
        "create_textdoc",
        json!({"path": "/work/b.rs"}),
        "running",
    );
    let applied = script(
        &mut fixture,
        json!({"kind": "call_started", "record": call}),
    );
    let nested = tool(&applied.updates, "t1/py_r_1");
    assert!(nested.first);
    assert_eq!(nested.title.as_deref(), Some("Write b.rs"));
    assert_eq!(nested.status, Some(ToolStatus::InProgress));
    assert_eq!(nested.facts.as_ref().unwrap().parent.as_deref(), Some("t1"));

    let mut call = record(1, "create_textdoc", json!({"path": "/work/b.rs"}), "ok");
    call["diffs"] = json!([chunk("/work/b.rs", 1, "", "x\n")]);
    let applied = script(
        &mut fixture,
        json!({"kind": "call_finished", "record": call}),
    );
    let nested = tool(&applied.updates, "t1/py_r_1");
    assert_eq!(nested.status, Some(ToolStatus::Completed));
    assert!(matches!(
        nested.content.as_deref(),
        Some([ToolContent::Diff(FileDiff {
            old_text: None,
            ..
        })])
    ));

    let applied = script(&mut fixture, json!({"kind": "stdout", "text": "1\n"}));
    assert_eq!(
        tool(&applied.updates, "t1").content,
        Some(vec![
            block("```python\nprint(1)\n```"),
            block("```console\n1\n```")
        ])
    );

    let mut row = tool_row("r1", "t1", "Printed output:\n1\n\nState: save pending");
    row["python"] = json!({"schema": 1, "run_id": "r", "status": "completed", "background": false,
        "calls": [call], "calls_total": 1, "stdout_preview": "1\n", "stdout_bytes": 2,
        "result_preview": "42", "result_bytes": 2, "error": null,
        "displays": [{"index": 1, "kind": "table", "title": "Sizes", "columns": ["name", "size"],
            "rows": [["a|b", 1]], "rows_total": 3, "truncated": true, "path": "/r/1.json"}]});
    let applied = fixture.added(row);
    assert_eq!(tools(&applied.updates).len(), 1, "{:#?}", applied.updates);
    let done = tool(&applied.updates, "t1");
    assert_eq!(done.status, Some(ToolStatus::Completed));
    assert_eq!(
        done.content.as_ref().unwrap()[1..],
        [
            block("**Sizes**\n\n| name | size |\n| --- | --- |\n| a\\|b | 1 |\n\n2 more rows"),
            block("```console\n1\n```"),
            block("```\n42\n```"),
        ]
    );
}

#[test]
fn a_shortened_preview_is_not_the_input_of_a_call() {
    let mut fixture = running_script();
    for (seq, args, exact) in [
        (1, json!({"task": "abc… (+50 chars)"}), false),
        (2, json!({"task": "abc", "…": "+3 more arguments"}), false),
        (3, json!({"task": "abc"}), true),
    ] {
        let call = record(seq, "knowledge", args, "running");
        let applied = script(
            &mut fixture,
            json!({"kind": "call_started", "record": call}),
        );
        let update = tool(&applied.updates, &format!("t1/py_r_{seq}")).clone();
        assert_eq!(update.raw_input.is_some(), exact, "{seq}");
    }
}

#[test]
fn a_call_in_a_script_waits_for_its_permission() {
    let mut fixture = running_script();
    let call = record(1, "rm", json!({"path": "a"}), "running");
    script(
        &mut fixture,
        json!({"kind": "call_started", "record": call}),
    );
    let request = json!({"request_id": "q1", "tool_call_id": "t1", "run_id": "r",
        "call_id": "py_r_1", "tool_name": "rm", "args_preview": "{\"path\":\"a\"}",
        "command": "rm a", "rule": "default", "editing_tool": false, "created_at_ms": 1,
        "needs_person": true});
    let applied = fixture.event(json!({"type": "python_approval_requested", "request": request}));
    assert_eq!(
        tool(&applied.updates, "t1/py_r_1").status,
        Some(ToolStatus::Pending)
    );
    assert!(applied.changes.contains(&Change::ScriptApprovals));
    assert_eq!(fixture.chat.activity(), Activity::RequiresAction);
    let approval = &fixture.chat.view().script_approvals[0];
    assert!(approval.needs_person && !approval.editing_tool);

    let applied = fixture.event(
        json!({"type": "python_approval_resolved", "request_id": "q1",
        "decision": "allow_once"}),
    );
    assert_eq!(
        tool(&applied.updates, "t1/py_r_1").status,
        Some(ToolStatus::InProgress)
    );
    assert_eq!(fixture.chat.view().script_approvals, []);
}

#[test]
fn calls_that_a_stopped_script_left_open_are_closed() {
    let mut fixture = running_script();
    let call = record(1, "web", json!({"url": "https://a.example"}), "running");
    script(
        &mut fixture,
        json!({"kind": "call_started", "record": call}),
    );
    let mut row = tool_row("r1", "t1", "Error: LimitExceeded");
    row["tool_failed"] = json!(true);
    row["python"] = json!({"schema": 1, "run_id": "r", "status": "limit_exceeded",
        "background": false, "calls": [], "stdout_preview": "", "result_preview": "null",
        "error": {"type": "LimitExceeded", "message": "too long", "traceback": "line 1"}});
    let applied = fixture.added(row);
    assert_eq!(
        tool(&applied.updates, "t1/py_r_1").status,
        Some(ToolStatus::Cancelled)
    );
    let parent = tool(&applied.updates, "t1");
    assert_eq!(parent.status, Some(ToolStatus::Failed));
    assert_eq!(
        parent.content.as_ref().unwrap().last(),
        Some(&block("**LimitExceeded**: too long"))
    );
}

fn changed(fixture: &Fixture, since: Option<&str>) -> (Vec<String>, bool) {
    let files = fixture.chat.changed_files(since).0;
    let paths = files.paths.iter().map(|path| path.display().to_string());
    (paths.collect(), files.cut)
}

fn diff_row(id: &str, call: &str, chunks: Value) -> Value {
    json!({"message_id": id, "role": "diff", "tool_call_id": call, "content": chunks.to_string()})
}

/// The engine's chunk of a new file holds one line more than the file: `convert_edit_to_diffchunks`
/// takes the end of the last line for an empty line of its own.
#[test]
fn a_new_file_is_shown_as_it_is_on_the_disk() {
    let file = "x = 1\ny = 2\n";
    let chunk = chunk("/work/new.py", 1, "", &format!("{file}\n"));
    let args = json!({"path": "/work/new.py", "content": file});
    let shown = |update: &ToolUpdate| match update.content.as_deref() {
        Some([ToolContent::Diff(diff), ..]) => diff.clone(),
        other => panic!("{other:#?}"),
    };

    // The way the agent writes files today: from a script.
    let mut fixture = running_script();
    let mut call = record(9, "create_textdoc", args.clone(), "ok");
    call["diffs"] = json!([chunk]);
    let applied = script(
        &mut fixture,
        json!({"kind": "call_finished", "record": call}),
    );
    let diff = shown(tool(&applied.updates, "t1/py_r_9"));
    assert_eq!(
        (diff.old_text.as_deref(), diff.new_text.as_str()),
        (None, file)
    );

    // By itself, as in older chats. Air counts the lines of the patch.
    let mut fixture = Fixture::open(&[]);
    fixture.calls("a1", &[("t1", "create_textdoc", args)]);
    let mut row = diff_row("r1", "t1", json!([chunk]));
    row["tool_output"] = json!({"files": [{"path": "/work/new.py", "action": "created"}]});
    let diff = shown(tool(&fixture.added(row).updates, "t1"));
    assert_eq!(diff.new_text, file);
    assert_eq!(
        diff.hunks.as_deref(),
        Some("@@ -0,0 +1,2 @@\n+x = 1\n+y = 2\n")
    );
}

#[test]
fn edits_prove_which_files_changed() {
    let mut fixture = Fixture::open(&[user("u1", "Go")]);
    let calls = [
        ("t1", "update_textdoc", json!({"path": "src/a.rs"})),
        (
            "t2",
            "mv",
            json!({"source": "old.rs", "destination": "new.rs"}),
        ),
        ("t3", "rm", json!({"path": "gone.rs"})),
        ("t4", "cat", json!({"paths": "seen.rs"})),
        ("t5", "shell", json!({"command": "touch unknown.rs"})),
    ];
    fixture.calls("a1", &calls);
    assert_eq!(
        changed(&fixture, Some("u1")),
        (vec![], false),
        "only proposed"
    );
    fixture.added(diff_row(
        "r1",
        "t1",
        json!([chunk("/work/src/a.rs", 1, "a\n", "b\n")]),
    ));
    fixture.added(diff_row(
        "r2",
        "t2",
        json!([{"file_name": "old.rs", "file_action": "rename", "file_name_rename": "new.rs"}]),
    ));
    let mut removed = tool_row("r3", "t3", "Removed");
    removed["tool_output"] = json!({"files": [{"path": "gone.rs", "action": "deleted"}]});
    fixture.added(removed);
    let mut read = tool_row("r4", "t4", "1 | fn main");
    read["tool_output"] = json!({"files": [{"path": "seen.rs", "lines": 1}]});
    fixture.added(read);
    fixture.added(tool_row("r5", "t5", "done"));
    let all = [
        "/work/gone.rs",
        "/work/new.rs",
        "/work/old.rs",
        "/work/src/a.rs",
    ];
    let (paths, cut) = changed(&fixture, Some("u1"));
    assert_eq!(
        (paths.iter().map(String::as_str).collect::<Vec<_>>(), cut),
        (all.to_vec(), false)
    );

    // The next prompt begins after its own message.
    fixture.added(user("u2", "More"));
    assert_eq!(changed(&fixture, Some("u2")), (vec![], false));
    assert_eq!(changed(&fixture, None).0.len(), 4);
    // Something may be missing when the message is older than what the engine sent.
    let (paths, cut) = changed(&fixture, Some("before-everything"));
    assert_eq!((paths.len(), cut), (4, true));
}

#[test]
fn a_script_names_the_files_that_its_calls_changed() {
    let mut fixture = running_script();
    let mut edit = record(1, "rm", json!({"path": "b"}), "ok");
    edit["changed_files"] = json!([
        {"file_name": "b", "file_action": "remove"},
        {"file_name": "c", "file_action": "rename", "file_name_rename": "d"},
    ]);
    let applied = script(
        &mut fixture,
        json!({"kind": "call_finished", "record": edit}),
    );
    // The card leads to what is there.
    let locations = tool(&applied.updates, "t1/py_r_1")
        .locations
        .clone()
        .unwrap();
    let there: Vec<_> = locations.iter().map(|place| place.path.as_path()).collect();
    assert_eq!(there, [Path::new("/work/d")]);
    assert_eq!(changed(&fixture, None).0, ["/work/b", "/work/c", "/work/d"]);

    let mut row = tool_row("r1", "t1", "Done");
    row["python"] = json!({"schema": 1, "run_id": "r", "status": "completed", "background": false,
        "calls": [], "calls_truncated": true, "stdout_preview": "", "result_preview": "null",
        "changed_files": [{"file_name": "e", "file_action": "edit"}], "error": null});
    fixture.added(row.clone());
    let (paths, cut) = changed(&fixture, None);
    assert_eq!(paths, ["/work/b", "/work/c", "/work/d", "/work/e"]);
    assert!(!cut, "the script itself names them all");
    let mut older = running_script();
    row["python"]
        .as_object_mut()
        .unwrap()
        .remove("changed_files");
    older.added(row);
    assert!(
        changed(&older, None).1,
        "calls are missing, and with them files"
    );
}

/// With `replace()` or `open()`, for example.
#[test]
fn files_that_a_script_wrote_itself_are_shown_and_reported() {
    let mut fixture = running_script();
    let written = |path: &str, bytes: u64, diffs: Value| json!({"path": path, "bytes": bytes, "diffs": diffs, "note": null});
    let change = |path: &str, action: &str, removed: &str, added: &str| {
        let mut change = chunk(path, 1, removed, added);
        change["file_action"] = json!(action);
        change
    };
    let mut moved = change("/work/old.py", "rename", "", "");
    moved["file_name_rename"] = json!("/work/moved.py");
    let artifact = "/work/.refact/trajectories/c1/python/artifacts/plan.md";
    let mut row = tool_row("r1", "t1", "done");
    row["python"] = json!({"schema": 1, "run_id": "r", "status": "completed", "calls": [],
    "stdout_preview": "", "result_preview": "null", "files_written": [
        written("/tmp/scratch", 1, json!([change("/tmp/scratch", "add", "", "x")])),
        written(artifact, 1, json!([change(artifact, "add", "", "x")])),
        written("/work/folder", 0, json!([])),
        written("/work/main.py", 8, json!([change("/work/main.py", "edit", "return a\n", "yield a\n")])),
        written("/work/new.py", 5, json!([change("/work/new.py", "add", "", "x = 1")])),
        written("/work/old.py", 0, json!([moved])),
        written("/work/plot.png", 3, json!([])),
    ]});
    let applied = fixture.added(row);
    let done = tool(&applied.updates, "t1");
    let diff = |path: &str, old: Option<&str>, new: &str, hunks: Option<&str>| {
        ToolContent::Diff(FileDiff {
            path: path.into(),
            old_text: old.map(str::to_owned),
            new_text: new.into(),
            hunks: hunks.map(str::to_owned),
        })
    };
    let patch = "@@ -0,0 +1,1 @@\n+x = 1\n\\ No newline at end of file\n";
    // After the code.
    assert_eq!(
        done.content.as_ref().unwrap()[1..],
        [
            diff("/work/main.py", Some("return a\n"), "yield a\n", None),
            diff("/work/new.py", None, "x = 1", Some(patch)),
            block("Moved `old.py` to `moved.py`"),
            block("Wrote `plot.png`"),
        ]
    );
    let places = done.locations.iter().flatten();
    let places: Vec<_> = places
        .map(|place| place.path.display().to_string())
        .collect();
    let files =
        ["main.py", "moved.py", "new.py", "old.py", "plot.png"].map(|name| format!("/work/{name}"));
    for file in &files {
        assert!(places.contains(file), "{file}: {places:?}");
    }
    let mut reported = changed(&fixture, None).0;
    reported.retain(|path| *path != artifact && path != "/tmp/scratch");
    assert_eq!(reported, files);
}

#[test]
fn a_change_without_a_text_is_said_in_words() {
    let file = |path: &str, action: Value, diffs: Value| json!({"path": path, "bytes": 0, "diffs": diffs, "note": null, "action": action});
    let moved = |path: &str, now: &str, shown: bool| {
        let mut chunk = chunk(path, 0, "", "");
        chunk["file_action"] = json!("rename");
        chunk["file_name_rename"] = json!(now);
        let mut file = file(path, json!("renamed"), json!([]));
        file["renamed_to"] = json!(now);
        if shown {
            file["diffs"] = json!([chunk]);
        }
        file
    };
    let mut empty = chunk("/work/empty.py", 1, "", "");
    empty["file_action"] = json!("remove");
    let mut unchanged = file("/work/same.py", Value::Null, json!([]));
    unchanged["bytes"] = json!(5);
    let mut files = vec![
        file("/work/big.csv", json!("deleted"), json!([])),
        file("/work/empty.py", json!("deleted"), json!([empty])),
        file("/work/folder", Value::Null, json!([])),
        moved("/work/huge.txt", "/work/h.txt", false),
        unchanged,
        moved("/tmp/draft.md", "/work/notes.md", true),
        file("/work/zero.bin", json!("modified"), json!([])),
    ];
    let run = |files: &[Value]| {
        let mut fixture = running_script();
        let mut row = tool_row("r1", "t1", "done");
        row["python"] = json!({"schema": 1, "run_id": "r", "status": "completed", "calls": [],
            "stdout_preview": "", "result_preview": "null", "files_written": files});
        let applied = fixture.added(row);
        let done = tool(&applied.updates, "t1");
        let shown = done.content.as_ref().unwrap()[1..].to_vec();
        let places = done.locations.clone().unwrap_or_default();
        let places: Vec<_> = places.into_iter().map(|place| place.path).collect();
        (shown, places, changed(&fixture, None))
    };
    let (shown, places, (reported, cut)) = run(&files);
    assert_eq!(
        shown,
        [
            block("Deleted `big.csv`"),
            block("Deleted `empty.py`"),
            block("Moved `huge.txt` to `h.txt`"),
            block("Moved `/tmp/draft.md` to `notes.md`"),
            block("Wrote `zero.bin`"),
        ]
    );
    assert!(places.contains(&"/work/notes.md".into()));
    let names = [
        "/tmp/draft.md",
        "/work/big.csv",
        "/work/empty.py",
        "/work/h.txt",
        "/work/huge.txt",
        "/work/notes.md",
        "/work/zero.bin",
    ];
    assert_eq!(reported, names);
    assert!(!cut);

    // Nobody says which files were in it.
    let mut folder = moved("/work/pkg", "/work/lib", true);
    folder["folder"] = json!(true);
    files = vec![folder];
    let (shown, places, (reported, cut)) = run(&files);
    assert_eq!(shown, [block("Moved `pkg` to `lib`")]);
    assert!(places.is_empty(), "{places:?}");
    assert_eq!(reported, ["/work/lib", "/work/pkg"]);
    assert!(cut);
}

#[test]
fn an_edit_whose_result_was_left_out_leaves_files_out() {
    let mut fixture = Fixture::open(&[]);
    fixture.calls("a1", &[("t1", "apply_patch", json!({"patch": "…"}))]);
    let mut row = diff_row("r1", "t1", json!([]));
    row["content"] = json!("");
    row["deferred_output"] = json!(true);
    fixture.added(row);
    assert_eq!(changed(&fixture, None), (vec![], true));
}

#[test]
fn a_detached_script_goes_on_after_its_result() {
    let mut fixture = running_script();
    script(&mut fixture, json!({"kind": "detached"}));
    let mut row = tool_row("r1", "t1", "The run continues in the background");
    row["python"] = json!({"schema": 1, "run_id": "r", "status": "running", "background": true,
        "calls": [], "stdout_preview": "", "result_preview": "", "error": null});
    let applied = fixture.added(row);
    assert_eq!(
        tool(&applied.updates, "t1").status,
        Some(ToolStatus::Completed)
    );
    let task = |state| {
        Update::Task(Task {
            id: "t1".into(),
            kind: TaskKind::Script,
            name: "Tidy up".into(),
            details: None,
            tool_id: Some("t1".into()),
            state,
        })
    };
    assert_eq!(applied.updates.last(), Some(&task(TaskState::Running)));
    assert_eq!(fixture.state("idle").updates, []);
    let call = record(1, "web", json!({"url": "https://a.example"}), "ok");
    let applied = script(
        &mut fixture,
        json!({"kind": "call_finished", "record": call}),
    );
    assert_eq!(
        tool(&applied.updates, "t1/py_r_1").status,
        Some(ToolStatus::Completed)
    );
    let applied = script(
        &mut fixture,
        json!({"kind": "finished", "status": "limit_exceeded"}),
    );
    assert_eq!(applied.updates, [task(TaskState::Failed)]);
}

#[test]
fn a_detached_script_that_is_gone_was_stopped() {
    let mut fixture = running_script();
    script(&mut fixture, json!({"kind": "detached"}));
    let mut row = tool_row("r1", "t1", "The run continues in the background");
    row["python"] = json!({"schema": 1, "run_id": "r", "status": "running", "background": true,
        "calls": [], "stdout_preview": "", "result_preview": "", "error": null});
    fixture.added(row);
    fixture.chat.apply(Frame::Stale("gap".into())).unwrap();
    fixture.state["runtime"]["python_runs"] = json!([]);
    let updates = fixture.snapshot().updates;
    let ended = updates.iter().find_map(|update| match update {
        Update::Task(task) => Some(task.state),
        _ => None,
    });
    assert_eq!(ended, Some(TaskState::Stopped));
}

#[test]
fn a_snapshot_brings_the_calls_of_a_running_script() {
    let mut fixture = running_script();
    fixture.chat.apply(Frame::Stale("gap".into())).unwrap();
    let ended = record(1, "web", json!({"url": "https://a.example"}), "ok");
    let runs = record(2, "web", json!({"url": "https://b.example"}), "running");
    fixture.state["runtime"]["python_runs"] = json!([{"tool_call_id": "t1", "run_id": "r",
        "status": "running", "started_at_ms": 1, "calls": [ended, runs], "stdout_tail": "hi\n"}]);
    let updates = fixture.snapshot().updates;
    assert_eq!(
        tool(&updates, "t1/py_r_1").status,
        Some(ToolStatus::Completed)
    );
    assert_eq!(
        tool(&updates, "t1/py_r_2").status,
        Some(ToolStatus::InProgress)
    );
    assert_eq!(fixture.snapshot().updates, []);
}
