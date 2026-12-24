//! What clients with different capabilities see.

use super::air::{air, another};
use super::*;
use crate::backend::Topic;
use crate::testing::engine::assignment;

async fn working(capabilities: Value) -> (Editor, String, FakeChat, u64, String) {
    let (mut editor, session, chat) = Editor::with_session_and(capabilities).await;
    let prompt = editor.prompt(&session, "Do it");
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    editor.quiet().await;
    (editor, session, chat, prompt, id)
}

/// A shell call that prints two lines while it runs.
async fn run_command(editor: &mut Editor, chat: &FakeChat) -> Vec<(String, Value)> {
    let from = editor.log.len();
    chat.call_tools("a1", &[("t1", "shell", json!({"command": "make"}))]);
    chat.run("executing_tools");
    chat.start_process("p1", "t1", "make", "foreground");
    chat.print("p1", "one\n");
    editor.quiet().await;
    chat.print("p1", "two\n");
    let mut result = json!({"message_id": "r1", "role": "tool", "tool_call_id": "t1",
        "content": "one\ntwo\n\n\nThe command was running 0.1s, finished with exit code 0\n"});
    result["exec"] = json!({"process_id": "p1", "status": "exited", "exit_code": 0,
        "command": "make", "cwd": ROOT, "mode": "foreground", "duration_ms": 100});
    chat.add(result);
    chat.end_process("p1", "exited", Some(0));
    editor.quiet().await;
    assert_eq!(editor.engine.backend.subscribers(&chat.output_of("p1")), 0);
    let updates = editor.updates(from).into_iter();
    updates
        .filter(|(_, update)| update["toolCallId"] == "t1")
        .collect()
}

#[tokio::test(start_paused = true)]
async fn command_output_uses_the_channel_the_client_declared() {
    for (declared, channel) in [
        (json!({"terminal_output": true}), "terminal_output"),
        (
            json!({"terminal_output_delta": true, "terminal_output": true}),
            "terminal_output_delta",
        ),
    ] {
        let (mut editor, _, chat, _, _) = working(json!({"_meta": declared})).await;
        let updates = run_command(&mut editor, &chat).await;
        let (kind, first) = &updates[0];
        assert_eq!(kind, "tool_call");
        assert_eq!(
            first["content"][0],
            json!({"type": "terminal", "terminalId": "t1"})
        );
        assert_eq!(first["_meta"]["terminal_info"]["terminal_id"], "t1");
        let output: String = updates
            .iter()
            .filter_map(|(_, update)| update["_meta"][channel]["data"].as_str())
            .collect();
        assert_eq!(output, "one\ntwo\n", "{channel}");
        let exits: Vec<_> = updates
            .iter()
            .map(|(_, update)| &update["_meta"]["terminal_exit"])
            .filter(|exit| exit.is_object())
            .collect();
        assert_eq!(
            exits,
            [&json!({"terminal_id": "t1", "exit_code": 0, "signal": null})]
        );
    }

    let (mut editor, _, chat, _, _) = working(json!({})).await;
    let updates = run_command(&mut editor, &chat).await;
    assert!(updates
        .iter()
        .all(|(_, update)| update.get("_meta").is_none()));
    let contents = updates
        .iter()
        .rev()
        .map(|(_, update)| &update["content"][0]);
    let last = contents
        .into_iter()
        .find(|content| content.is_object())
        .unwrap();
    assert_eq!(last["type"], "content");
    let text = last["content"]["text"].as_str().unwrap();
    assert!(text.contains("one\ntwo"), "{text}");
}

/// What the call `t1` shows, by update.
fn contents(editor: &Editor, from: usize) -> Vec<String> {
    let updates = editor.updates(from).into_iter();
    updates
        .filter(|(_, update)| update["toolCallId"] == "t1")
        .filter_map(|(_, update)| {
            let text = &update["content"][0]["content"]["text"];
            text.as_str().map(str::to_owned)
        })
        .collect()
}

/// Every update of such a client repeats the end of the output.
#[tokio::test(start_paused = true)]
async fn output_in_the_call_comes_twice_a_second_and_not_after_the_end() {
    let (mut editor, _, chat, prompt, id) = working(json!({})).await;
    chat.call_tools("a1", &[("t1", "shell", json!({"command": "make"}))]);
    chat.run("executing_tools");
    chat.start_process("p1", "t1", "make", "foreground");
    editor.quiet().await;
    let from = editor.log.len();
    for line in 0..100 {
        chat.print("p1", &format!("line {line}.\n"));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut result = json!({"message_id": "r1", "role": "tool", "tool_call_id": "t1",
        "content": "All of it\n\nThe command was running 2s, finished with exit code 0\n"});
    result["exec"] = json!({"process_id": "p1", "status": "exited", "exit_code": 0});
    chat.print("p1", "the last line\n");
    chat.add(result);
    chat.end_process("p1", "exited", Some(0));
    editor.quiet().await;
    let shown = contents(&editor, from);
    let lines = |text: &String| text.matches("line ").count();
    let (end, live) = shown.split_last().unwrap();
    assert!((4..=6).contains(&live.len()), "{shown:#?}");
    assert_eq!(lines(&live[0]), 1, "the first line comes at once");
    assert!(live.is_sorted_by(|a, b| lines(a) < lines(b)), "{shown:#?}");
    assert!(end.contains("All of it"), "{end}");

    // What waits is told before the end of the turn.
    chat.call_tools("a2", &[("t2", "shell", json!({"command": "watch"}))]);
    chat.start_process("p2", "t2", "watch", "foreground");
    chat.print("p2", "one\n");
    editor.quiet().await;
    chat.print("p2", "two\n");
    chat.print("p2", "three\n");
    let from = editor.log.len();
    chat.complete(&id);
    editor.response(prompt).await;
    let told: String = editor.log[from..].iter().map(Value::to_string).collect();
    assert!(told.contains("three"), "{told}");
}

/// The client gets all output once, and the agent keeps only a part for the next time.
#[tokio::test(start_paused = true)]
async fn a_session_that_is_loaded_while_it_is_open_repeats_only_so_much_output() {
    const COMMANDS: usize = 24;
    let text = format!("{}\n", "x".repeat(99)).repeat(4000);
    let zed = json!({"_meta": {"terminal_output": true}});
    let (mut editor, session, chat, _, _) = working(zed).await;
    for n in 0..COMMANDS {
        let (call, process) = (format!("t{n}"), format!("p{n}"));
        let shell = json!({"command": "make"});
        chat.call_tools(&format!("a{n}"), &[(&call, "shell", shell)]);
        chat.start_process(&process, &call, "make", "foreground");
        chat.print(&process, &text);
        editor.quiet().await;
        chat.end_process(&process, "exited", Some(0));
        chat.add(
            json!({"message_id": format!("r{n}"), "role": "tool", "tool_call_id": call,
            "content": "The output is too long", "exec": {"process_id": process,
                "status": "exited", "exit_code": 0, "mode": "foreground"}}),
        );
        editor.quiet().await;
    }
    let printed = |editor: &Editor, from: usize| -> usize {
        let updates = editor.updates(from).into_iter();
        let output = updates.filter_map(|(_, update)| {
            let data = update["_meta"]["terminal_output"]["data"].as_str();
            data.map(str::len)
        });
        output.sum()
    };
    assert_eq!(printed(&editor, 0), COMMANDS * text.len());
    let from = editor.log.len();
    editor.call("session/load", existing(&session)).await;
    let again = printed(&editor, from);
    let limit = 8 * 1024 * 1024;
    assert!(COMMANDS * text.len() > limit);
    assert!((limit / 2..=limit).contains(&again), "{again}");
}

/// Its script does not say yet that it made these calls, so the client has nothing of the output.
#[tokio::test(start_paused = true)]
async fn what_a_child_agent_prints_counts_for_the_session() {
    const COMMANDS: usize = 24;
    let text = format!("{}\n", "x".repeat(99)).repeat(4000);
    let engine = FakeEngine::new(ROOT);
    let child = engine.add_chat("child", vec![assignment("u1", "Look around")]);
    let mut editor = Editor::start_with(engine, another()).await;
    editor.call("session/new", new_session()).await;
    editor.engine.chat(1).set_agents(vec![agent("running")]);
    child.run_script("t1", "Build");
    for n in 0..COMMANDS {
        let process = format!("p{n}");
        child.start_process(&process, &format!("py_r1_{n}"), "make", "foreground");
        child.print(&process, &text);
        editor.quiet().await;
    }
    let from = editor.log.len();
    for n in 0..COMMANDS {
        let record = json!({"seq": n, "call_id": format!("py_r1_{n}"), "tool": "shell",
            "args_preview": "{}", "status": "running", "summary": ""});
        child.event(
            json!({"type": "python_run_update", "tool_call_id": "t1", "run_id": "r1",
            "update": {"kind": "call_started", "record": record}}),
        );
    }
    editor.quiet().await;
    let updates = editor.log[from..]
        .iter()
        .map(|message| &message["params"]["update"]);
    let output = updates
        .filter_map(|update| update["_meta"]["terminal_output_delta"]["data"].as_str())
        .map(str::len);
    let (told, limit): (usize, _) = (output.sum(), 8 * 1024 * 1024);
    assert!(COMMANDS * text.len() > limit);
    assert!((limit / 2..=limit).contains(&told), "{told}");
}

#[tokio::test(start_paused = true)]
async fn the_output_of_a_command_is_asked_for_in_the_name_of_its_chat() {
    let engine = FakeEngine::new(ROOT);
    let child = engine.add_chat("child", vec![]);
    let mut editor = Editor::start_with(engine, json!({"subagents": {}})).await;
    editor.call("session/new", new_session()).await;
    let chat = editor.engine.chat(1);
    chat.set_agents(vec![agent("running")]);
    editor.quiet().await;
    for (chat, process) in [(&chat, "p1"), (&child, "p2")] {
        chat.call_tools("a1", &[("t1", "shell", json!({"command": "make"}))]);
        chat.run("executing_tools");
        chat.start_process(process, "t1", "make", "foreground");
        let from = editor.log.len();
        chat.print(process, "compiling\n");
        editor.quiet().await;
        let told = editor.log[from..].iter().map(Value::to_string);
        let told: Vec<_> = told.filter(|told| told.contains("compiling")).collect();
        assert_eq!(told.len(), 1, "{process}: {told:?}");
    }
}

fn failed_row() -> Value {
    json!({"message_id": "e1", "role": "error", "content": "The provider is overloaded"})
}

fn compaction(phase: &str) -> Value {
    json!({"type": "runtime_updated", "state": "generating", "is_compressing": phase == "running",
        "compression_phase": phase, "compression_reason": "context_limit"})
}

/// Without a prompt that could fail, this is the only place that tells of it.
#[tokio::test(start_paused = true)]
async fn a_failure_outside_of_a_prompt_is_told_in_the_conversation() {
    let (mut editor, _, chat) = Editor::with_session().await;
    let from = editor.log.len();
    chat.add(failed_row());
    editor.quiet().await;
    let text = editor.text(from);
    assert!(text.contains("The provider is overloaded"), "{text}");
    let updates = editor.updates(from);
    assert!(updates.iter().all(|(kind, _)| kind != "notice"));

    let notices = json!({"session": {"notices": {}}});
    let (mut editor, _, chat) = Editor::with_session_and(notices).await;
    let from = editor.log.len();
    chat.add(failed_row());
    let notice = editor.update("notice").await;
    assert_eq!(notice["severity"], "error");
    let shown = format!("{} {}", notice["title"], notice["description"]);
    assert!(shown.contains("The provider is overloaded"), "{shown}");
    assert_eq!(editor.text(from), "");
}

#[tokio::test(start_paused = true)]
async fn a_failed_prompt_is_told_once() {
    for capabilities in [json!({}), json!({"session": {"notices": {}}})] {
        let (mut editor, _, chat, prompt, id) = working(capabilities).await;
        let from = editor.log.len();
        chat.add(failed_row());
        editor.quiet().await;
        chat.finish(&id, json!({"kind": "failed", "message": "The turn failed"}));
        let answer = editor.response(prompt).await;
        let (code, message) = error(&answer);
        assert_eq!(code, -32603);
        // The error has to say it all.
        assert!(message.contains("The provider is overloaded"), "{message}");
        assert!(message.contains("The turn failed"), "{message}");
        editor.quiet().await;
        let mut telling = editor.log[from..].iter().map(Value::to_string);
        assert_eq!(
            telling
                .by_ref()
                .filter(|m| m.contains("overloaded"))
                .count(),
            1
        );
    }
}

#[tokio::test(start_paused = true)]
async fn the_failure_of_one_prompt_is_not_repeated_in_the_next() {
    for capabilities in [json!({}), json!({"session": {"notices": {}}}), air()] {
        let (mut editor, session, chat, first, id) = working(capabilities).await;
        let second = editor.prompt(&session, "Next");
        let next = editor.sent(&chat, 1).await;
        editor.quiet().await;
        let from = editor.log.len();
        chat.add(failed_row());
        chat.finish(&id, json!({"kind": "failed", "message": "The turn failed"}));
        editor.response(first).await;
        chat.save(&next);
        chat.answer("a2", "On we go");
        chat.complete(&next);
        let answer = editor.response(second).await;
        assert_eq!(answer["result"], json!({"stopReason": "end_turn"}));
        let telling = editor.log[from..].iter().map(Value::to_string);
        let telling: Vec<_> = telling.filter(|m| m.contains("overloaded")).collect();
        assert_eq!(telling.len(), 1, "{telling:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_failure_that_the_turn_survived_is_told_in_its_place() {
    let (mut editor, _, chat, prompt, id) = working(json!({})).await;
    let from = editor.log.len();
    chat.add(failed_row());
    chat.answer("a1", "On we go");
    chat.complete(&id);
    let answer = editor.response(prompt).await;
    assert_eq!(answer["result"]["stopReason"], "end_turn");
    let text = editor.text(from);
    let (failure, next) = (text.find("overloaded"), text.find("On we go"));
    assert!(failure.is_some() && failure < next, "{text}");
}

#[tokio::test(start_paused = true)]
async fn a_compaction_is_shown_as_a_call_or_as_itself() {
    let (mut editor, _, chat, _, _) = working(json!({})).await;
    chat.event(compaction("running"));
    let call = editor.update("tool_call").await;
    assert_eq!(call["status"], "in_progress");
    assert_eq!(call["title"], "Compact the conversation");
    let from = editor.log.len();
    chat.event(compaction("applied"));
    editor.quiet().await;
    let updates = editor.updates(from);
    let (_, end) = updates
        .iter()
        .find(|(kind, _)| kind == "tool_call")
        .unwrap();
    assert_eq!(end["toolCallId"], call["toolCallId"]);
    assert_eq!(end["status"], "completed");

    let (mut editor, _, chat, _, _) = working(json!({"session": {"compaction": {}}})).await;
    chat.event(compaction("running"));
    let update = editor.update("compaction_update").await;
    assert_eq!(update["status"], "in_progress");
}

fn agent(status: &str) -> Value {
    json!({"agentId": "bg-1", "parentChatId": "new-1", "childChatId": "child", "kind": "subagent",
        "status": status, "title": "Subagent: Look around", "stepCount": 1, "targetFiles": [],
        "editedFiles": [],
        "changeSeq": 1})
}

#[tokio::test(start_paused = true)]
async fn child_agents_are_sessions_of_their_own() {
    let engine = FakeEngine::new(ROOT);
    let child = engine.add_chat("child", vec![assignment("u1", "Look around")]);
    child.patch(&json!({"worktree": {"id": "w", "root": "/work/elsewhere"}}));
    let mut editor = Editor::start_with(engine, json!({"subagents": {}})).await;
    let answer = editor.call("session/new", new_session()).await;
    let session = answer["result"]["sessionId"].as_str().unwrap().to_owned();
    let chat = editor.engine.chat(1);
    let from = editor.log.len();
    chat.set_agents(vec![agent("running")]);
    editor.quiet().await;
    let child_id = child.session().to_string();
    let seen: Vec<_> = editor.log[from..]
        .iter()
        .filter(|message| message["method"] == "session/update")
        .map(|message| {
            let params = &message["params"];
            let session = params["sessionId"].as_str().unwrap();
            (session, &params["update"])
        })
        .filter(|(_, update)| {
            let kind = update["sessionUpdate"].as_str().unwrap();
            kind == "subagent_update" || kind.contains("message")
        })
        .collect();
    let (outer, announced) = seen[0];
    assert_eq!(outer, session);
    assert_eq!(announced["sessionId"], child_id);
    assert_eq!(announced["title"], "Look around");
    assert_eq!(announced["state"]["state"], "running");
    assert_eq!(announced["capabilities"], json!({"cancel": {}}));
    // Where it works comes before what it says, and its task comes from the parent.
    assert_eq!(
        (seen[1].0, &seen[1].1["cwd"]),
        (session.as_str(), &json!("/work/elsewhere"))
    );
    assert_eq!(seen[2].0, child_id);
    assert_eq!(seen[2].1["sessionUpdate"], "session_message");
    assert_eq!(seen[2].1["senderSessionId"], session);
    let task = "Look around\n\n# Expected Result\nA short report.";
    assert_eq!(seen[2].1["content"][0]["text"], task);

    child.write("a1", "Found it");
    editor.quiet().await;
    let last = editor.log.last().unwrap();
    assert_eq!(last["params"]["sessionId"], child_id);
    assert_eq!(last["params"]["update"]["content"]["text"], "Found it");

    for method in [
        "session/load",
        "session/prompt",
        "session/close",
        "session/delete",
    ] {
        let mut params = existing(&child_id);
        params["prompt"] = json!([{"type": "text", "text": "Hi"}]);
        let answer = editor.call(method, params).await;
        assert_eq!(error(&answer).0, -32602, "{method}");
    }

    let cancels = "/background-agents/*/cancel";
    editor.notify("session/cancel", json!({"sessionId": child_id}));
    let call = editor
        .engine
        .backend
        .wait_for_call(Method::Post, cancels, 0)
        .await;
    assert_eq!(call.path, "/background-agents/bg-1/cancel");
    assert_eq!(call.body.unwrap()["chat_id"], chat.id);

    chat.set_agents(vec![agent("cancelled")]);
    let ended = editor
        .until(|message| message["params"]["update"]["state"]["state"] == "idle")
        .await;
    let update = &ended["params"]["update"];
    assert_eq!(update["state"]["stopReason"], "cancelled");
    assert_eq!(update["capabilities"], json!({}));
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert_eq!(editor.engine.backend.subscribers(&child.topic()), 0);
}

#[tokio::test(start_paused = true)]
async fn other_clients_hear_nothing_of_child_sessions() {
    let (mut editor, _, chat, _, _) = working(json!({})).await;
    let from = editor.log.len();
    chat.set_agents(vec![agent("running")]);
    editor.quiet().await;
    let kinds: Vec<_> = editor
        .updates(from)
        .into_iter()
        .map(|(kind, _)| kind)
        .collect();
    assert!(!kinds.contains(&"subagent_update".to_owned()), "{kinds:?}");
    let child = Topic::chat("chat.thread", "child");
    assert_eq!(editor.engine.backend.subscribers(&child), 0);
}

#[tokio::test(start_paused = true)]
async fn an_edit_is_a_diff_with_its_place() {
    let (mut editor, _, chat, _, _) = working(json!({})).await;
    chat.call_tools("a1", &[("t1", "update_textdoc", json!({"path": "a.rs"}))]);
    let from = editor.log.len();
    let chunk = json!([{"file_name": "/work/demo/a.rs", "file_action": "edit", "line1": 3,
        "line2": 4, "lines_remove": "old\n", "lines_add": "new\n", "file_name_rename": null,
        "is_file": true, "application_details": ""}]);
    chat.add(
        json!({"message_id": "d1", "role": "diff", "tool_call_id": "t1",
        "content": chunk.to_string()}),
    );
    editor.quiet().await;
    let updates = editor.updates(from);
    let (_, done) = updates
        .iter()
        .find(|(_, update)| update["status"] == "completed")
        .unwrap();
    let diff = &done["content"][0];
    assert_eq!(diff["type"], "diff");
    assert_eq!(diff["path"], "/work/demo/a.rs");
    assert_eq!(
        (&diff["oldText"], &diff["newText"]),
        (&json!("old\n"), &json!("new\n"))
    );
    assert_eq!(
        done["locations"][0],
        json!({"path": "/work/demo/a.rs", "line": 3})
    );
}

fn file_methods() -> Value {
    json!({"fs": {"readTextFile": true, "writeTextFile": true}})
}

/// Some clients answer with the file on disk, and then replace their buffer by what an agent writes.
#[tokio::test(start_paused = true)]
async fn an_editor_that_could_lose_unsaved_text_is_not_asked_for_it() {
    let engine = FakeEngine::new(ROOT);
    let mut editor = Editor::start_as("CodeCompanion.nvim", engine, file_methods()).await;
    editor.call("session/new", new_session()).await;
    editor.quiet().await;
    let link = "/chats/*/editor-link/subscribe";
    let links = editor.engine.backend.calls_to(Method::Post, link);
    assert_eq!(links.len(), 0);
}

#[test]
fn files_go_through_editors_that_are_known_for_it_or_that_the_user_trusts() {
    let through_editor = |name: &str, capabilities: Value, open_files: OpenFiles| {
        let request = json!({"protocolVersion": 1, "clientCapabilities": capabilities,
            "clientInfo": {"name": name, "version": "1"}});
        let request = serde_json::from_value(request).unwrap();
        let features = crate::v1::parse::features(&request, open_files);
        (features.read_files, features.write_files)
    };
    let (yes, no) = ((true, true), (false, false));
    for name in ["zed", "emagent-acp", "pulsar-acp-agent"] {
        for (open_files, expected) in [
            (OpenFiles::Auto, yes),
            (OpenFiles::On, yes),
            (OpenFiles::Off, no),
        ] {
            let through = through_editor(name, file_methods(), open_files);
            assert_eq!(through, expected, "{name} {open_files:?}");
        }
    }
    for name in ["CodeCompanion.nvim", "agent-shell", "Zed", "zed-fork", ""] {
        let through = |open_files| through_editor(name, file_methods(), open_files);
        assert_eq!(through(OpenFiles::Auto), no, "{name}");
        assert_eq!(through(OpenFiles::On), yes, "{name}");
    }
    let only_reads = json!({"fs": {"readTextFile": true}});
    let through = through_editor("zed", only_reads, OpenFiles::Auto);
    assert_eq!(through, (true, false));
    assert_eq!(through_editor("zed", json!({}), OpenFiles::On), no);
}

#[tokio::test(start_paused = true)]
async fn open_buffers_are_read_through_the_editor() {
    let engine = FakeEngine::new(ROOT);
    let (events, requests) = mpsc::unbounded::<Result<Value, crate::backend::BackendError>>();
    let requests = std::sync::Mutex::new(Some(requests));
    engine
        .backend
        .route_stream(Method::Post, "/chats/*/editor-link/subscribe", move |_| {
            let stream = requests.lock().unwrap().take();
            Ok(stream.expect("one subscription").boxed())
        });
    let answers = "/chats/*/editor-link/*/answer";
    engine.backend.route(Method::Post, answers, |_| {
        crate::testing::reply(200, json!({}))
    });
    let mut editor = Editor::start_as("zed", engine, file_methods()).await;
    let answer = editor.call("session/new", new_session()).await;
    let session = answer["result"]["sessionId"].clone();
    for event in [
        json!({"type": "ready", "link_id": "l", "generation": "g", "token": "t"}),
        json!({"type": "request", "id": "1", "op": "read_text", "path": "/work/demo/a.rs"}),
    ] {
        events.unbounded_send(Ok(event)).unwrap();
    }
    let request = editor.asked("fs/read_text_file").await;
    assert_eq!(
        request["params"],
        json!({"sessionId": session, "path": "/work/demo/a.rs"})
    );
    editor.answer(&request, json!({"content": "unsaved"}));
    let call = editor
        .engine
        .backend
        .wait_for_call(Method::Post, answers, 0)
        .await;
    assert_eq!(call.body.unwrap()["ok"]["text"], "unsaved");
}

/// The SDKs say only "Internal error" about a failure they did not expect, and put the reason into
/// `data`. Pulsar's client throws this one for every write to a file with unsaved changes.
#[tokio::test(start_paused = true)]
async fn the_reason_why_an_editor_refuses_a_write_reaches_the_chat() {
    let engine = FakeEngine::new(ROOT);
    let (events, requests) = mpsc::unbounded::<Result<Value, crate::backend::BackendError>>();
    let requests = std::sync::Mutex::new(Some(requests));
    engine
        .backend
        .route_stream(Method::Post, "/chats/*/editor-link/subscribe", move |_| {
            let stream = requests.lock().unwrap().take();
            Ok(stream.expect("one subscription").boxed())
        });
    let answers = "/chats/*/editor-link/*/answer";
    engine.backend.route(Method::Post, answers, |_| {
        crate::testing::reply(200, json!({}))
    });
    let mut editor = Editor::start_as("pulsar-acp-agent", engine, file_methods()).await;
    editor.call("session/new", new_session()).await;
    for event in [
        json!({"type": "ready", "link_id": "l", "generation": "g", "token": "t"}),
        json!({"type": "request", "id": "1", "op": "write_text", "path": "/work/demo/a.rs",
            "text": "new\n"}),
    ] {
        events.unbounded_send(Ok(event)).unwrap();
    }
    let request = editor.asked("fs/write_text_file").await;
    let reason = "Refusing to overwrite unsaved changes in /work/demo/a.rs";
    editor.send(json!({"jsonrpc": "2.0", "id": request["id"], "error": {
        "code": -32603, "message": "Internal error", "data": {"details": reason}}}));
    let call = editor
        .engine
        .backend
        .wait_for_call(Method::Post, answers, 0)
        .await;
    let error = call.body.unwrap()["error"].clone();
    assert_eq!(error["code"], -32603);
    let message = error["message"].as_str().unwrap();
    assert!(message.contains(reason), "the chat only hears: {message:?}");
}

#[test]
fn what_an_editor_says_about_an_error_is_passed_on_in_a_bounded_length() {
    let told = |data: Value| {
        let error = agent_client_protocol::Error::internal_error().data(data);
        crate::v1::client::reason(&error)
    };
    assert_eq!(told(json!("disk full")), "Internal error: disk full");
    let details = json!({"details": "disk full"});
    assert_eq!(told(details), "Internal error: disk full");
    let other = json!({"path": "a.rs"});
    assert_eq!(told(other), r#"Internal error: {"path":"a.rs"}"#);
    assert_eq!(told(Value::Null), "Internal error");
    // The engine keeps 500 characters.
    let long = told(json!("é".repeat(100_000)));
    assert_eq!(long.chars().count(), 500);
    let mut alone = agent_client_protocol::Error::internal_error();
    alone.message = "x".repeat(400);
    assert_eq!(crate::v1::client::reason(&alone), alone.message);
}

/// A project in a real directory, and a link to the directory above it.
#[cfg(unix)]
pub(super) struct LinkedProject {
    parent: PathBuf,
    pub real: PathBuf,
    pub given: PathBuf,
}

#[cfg(unix)]
impl LinkedProject {
    pub fn new() -> Self {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let parent = parent.join(format!("refact-acp-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(parent.join("real/demo/sub")).unwrap();
        std::os::unix::fs::symlink(parent.join("real"), parent.join("link")).unwrap();
        Self {
            real: parent.join("real/demo"),
            given: parent.join("link/demo"),
            parent,
        }
    }
}

#[cfg(unix)]
impl Drop for LinkedProject {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.parent).unwrap();
    }
}

#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn an_editor_that_came_through_a_link_hears_its_own_paths() {
    let project = LinkedProject::new();
    let engine = FakeEngine::new(&project.real);
    let mut place = crate::testing::workspace(crate::testing::PROJECT, &project.real);
    place.cwd = project.real.join("sub");
    engine.backend.add_workspace(place);
    let (events, requests) = mpsc::unbounded::<Result<Value, crate::backend::BackendError>>();
    let requests = std::sync::Mutex::new(Some(requests));
    let link = "/chats/*/editor-link/subscribe";
    engine.backend.route_stream(Method::Post, link, move |_| {
        let stream = requests.lock().unwrap().take();
        Ok(stream.expect("one subscription").boxed())
    });
    let answers = "/chats/*/editor-link/*/answer";
    engine.backend.route(Method::Post, answers, |_| {
        crate::testing::reply(200, json!({}))
    });
    let mut editor = Editor::start_as("zed", engine, file_methods()).await;

    // The session works in a directory below the project, which the same link leads to.
    let cwd = project.given.join("sub");
    let request = json!({"cwd": cwd, "mcpServers": []});
    let answer = editor.call("session/new", request).await;
    let session = answer["result"]["sessionId"].as_str().unwrap().to_owned();
    let chat = editor.engine.chat(0);
    let (given, real) = (project.given.join("a.rs"), project.real.join("a.rs"));
    std::fs::write(&real, "one\ntwo\nold\n").unwrap();

    let uri = |path: &std::path::Path| url::Url::from_file_path(path).unwrap().to_string();
    let prompt = json!({"sessionId": session, "prompt": [
        {"type": "resource_link", "name": "a.rs", "uri": format!("{}#L3", uri(&given))},
    ]});
    editor.request("session/prompt", prompt);
    let id = editor.sent(&chat, 0).await;
    let sent = chat.prompt(0).content.to_string();
    assert!(sent.contains(&format!("{}:3", real.display())), "{sent}");
    assert!(!sent.contains(given.to_str().unwrap()), "{sent}");
    chat.save(&id);

    chat.call_tools("a1", &[("t1", "update_textdoc", json!({"path": real}))]);
    let chunk = json!([{"file_name": real, "file_action": "edit", "line1": 3,
        "line2": 4, "lines_remove": "old\n", "lines_add": "new\n", "file_name_rename": null,
        "is_file": true, "application_details": ""}]);
    let from = editor.log.len();
    chat.add(
        json!({"message_id": "d1", "role": "diff", "tool_call_id": "t1",
        "content": chunk.to_string()}),
    );
    editor.quiet().await;
    let updates = editor.updates(from);
    let done = updates.iter().find(|(_, u)| u["status"] == "completed");
    let done = &done.unwrap().1;
    assert_eq!(done["content"][0]["path"], json!(given));
    assert_eq!(done["locations"][0]["path"], json!(given));

    for event in [
        json!({"type": "ready", "link_id": "l", "generation": "g", "token": "t"}),
        json!({"type": "request", "id": "1", "op": "read_text",
            "path": project.real.join("sub/b.rs")}),
        json!({"type": "request", "id": "2", "op": "write_text",
            "path": project.real.join("sub/b.rs"), "text": "x"}),
    ] {
        events.unbounded_send(Ok(event)).unwrap();
    }
    let read = editor.asked("fs/read_text_file").await;
    assert_eq!(read["params"]["path"], json!(cwd.join("b.rs")));
    let write = editor.asked("fs/write_text_file").await;
    assert_eq!(write["params"]["path"], json!(cwd.join("b.rs")));

    let answer = editor
        .call("session/list", json!({"cwd": project.given}))
        .await;
    assert_eq!(answer["result"]["sessions"][0]["cwd"], json!(project.given));
}

#[tokio::test(start_paused = true)]
async fn usage_and_plans_arrive_in_the_declared_form() {
    let goal = json!({"content": "Ship it", "version": 1, "revision": 1, "active": true,
        "status": "active", "progress": {"turns_used": 1, "started_at_ms": 5},
        "plan": {"content": "1. *Build*", "delta_count": 0},
        "tasks": [{"id": "1", "content": "Build", "status": "completed"},
            {"id": "2", "content": "Test", "status": "failed"}]});
    let entries = json!([
        {"content": "Build", "priority": "medium", "status": "completed"},
        {"content": "Failed: Test", "priority": "medium", "status": "pending"},
    ]);
    let (mut editor, _, chat, _, _) = working(json!({})).await;
    chat.set_goal(goal.clone());
    assert_eq!(editor.update("plan").await["entries"], entries);
    chat.add(
        json!({"message_id": "a1", "role": "assistant", "content": "Hi", "finish_reason": "stop",
        "usage": {"prompt_tokens": 1000, "completion_tokens": 10, "total_tokens": 1010,
            "metering_usd": {"total_usd": 0.25}}}),
    );
    let usage = editor.update("usage_update").await;
    assert_eq!(usage["size"], 200_000);
    assert_eq!(usage["cost"], json!({"amount": 0.25, "currency": "USD"}));
    let mut kinds = editor.updates(0).into_iter().map(|(kind, _)| kind);
    assert!(!kinds.any(|kind| kind.starts_with("plan_")));

    let (mut editor, _, chat, _, _) = working(json!({"plan": {}})).await;
    chat.set_goal(goal);
    let plan = editor.update("plan_update").await["plan"].clone();
    assert_eq!(
        (&plan["type"], &plan["entries"]),
        (&json!("items"), &entries)
    );
    let text = editor.update("plan_update").await["plan"].clone();
    assert_eq!(
        text,
        json!({"type": "markdown", "planId": "goal-1", "content": "1. *Build*"})
    );
    assert_ne!(plan["planId"], text["planId"]);
    chat.set_goal(Value::Null);
    assert_eq!(editor.update("plan_removed").await["planId"], "goal-1");
}
