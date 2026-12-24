//! What a review found: every test here fails until what it names is mended.

use super::air::air;
use super::*;
use crate::backend::{BackendError, EngineCall, Frame};
use crate::testing::{Outage, PROJECT};

const LEASES: &str = "/chats/*/mcp-leases";
const PERMISSION: &str = "session/request_permission";

fn server(name: &str) -> Value {
    json!({"name": name, "command": "/bin/true", "args": [], "env": []})
}

fn stop_reason(answer: &Value) -> &str {
    let reason = answer["result"]["stopReason"].as_str();
    reason.unwrap_or_else(|| panic!("the prompt did not end well: {answer}"))
}

fn is_of_type(call: &EngineCall, kind: &str) -> bool {
    call.body.as_ref().is_some_and(|body| body["type"] == kind)
}

fn is_response(line: &Value, request: u64) -> bool {
    line["id"] == request && line.get("method").is_none()
}

/// Everything the client is told in a request, however its text is folded.
fn told(request: &Value) -> String {
    request.to_string().replace("\\n", " ")
}

/// A turn that works.
async fn working(capabilities: Value) -> (Editor, String, FakeChat, u64, String) {
    let (mut editor, session, chat) = Editor::with_session_and(capabilities).await;
    let prompt = editor.prompt(&session, "Do it");
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    (editor, session, chat, prompt, id)
}

/// A turn that asked in text, because the client has no forms. Its prompt has ended.
async fn asked_in_text() -> (Editor, String, FakeChat, String) {
    let (mut editor, session, chat, prompt, id) = working(json!({})).await;
    chat.call_tools("a1", &[("q", "ask_questions", json!({}))]);
    chat.wait_on(&id, Some("question"));
    chat.ask(
        "q",
        42,
        json!([{"id": "q1", "type": "yes_no", "text": "Ship it?"}]),
    );
    assert_eq!(stop_reason(&editor.response(prompt).await), "end_turn");
    (editor, session, chat, id)
}

// What an approval shows.

/// The engine shortens the arguments of a script's call to 400 characters each, and sends the whole
/// command next to them.
#[tokio::test(start_paused = true)]
async fn a_long_command_of_a_script_is_shown_to_its_end() {
    let mut cut_for = Vec::new();
    for (client, capabilities) in [("others", json!({})), ("Air", air())] {
        let (mut editor, _, chat, _, _) = working(capabilities).await;
        chat.call_tools("a1", &[("py", "python", json!({"code": "run()"}))]);
        let command = format!("echo {} && rm -rf ~/work", "x".repeat(500));
        let (kept, cut) = command.split_at(400);
        let preview = format!("{kept}… (+{} chars)", cut.len());
        chat.event(
            json!({"type": "python_approval_requested", "request": {"request_id": "r1",
            "tool_call_id": "py", "run_id": "run", "call_id": "c1", "tool_name": "shell",
            "args_preview": json!({"command": preview}).to_string(), "command": command,
            "rule": "ask", "editing_tool": false, "created_at_ms": 1}}),
        );
        let request = editor.asked(PERMISSION).await;
        if !told(&request).contains("rm -rf ~/work") {
            cut_for.push(client);
        }
    }
    assert!(cut_for.is_empty(), "{cut_for:?}");
}

/// A command line tool from Refact's settings. The model fills in parameters, and only the engine
/// knows the command.
#[tokio::test(start_paused = true)]
async fn an_approval_shows_the_command_of_a_configured_tool() {
    let mut hidden_from = Vec::new();
    for (client, capabilities) in [("others", json!({})), ("Air", air())] {
        let (mut editor, _, chat, _, _) = working(capabilities).await;
        let tool = "cmdline_deploy";
        chat.call_tools("a1", &[("t1", tool, json!({"target": "prod"}))]);
        chat.pause("p1", &[("t1", tool, "./deploy.sh --force prod", "*")]);
        let request = editor.asked(PERMISSION).await;
        if !told(&request).contains("./deploy.sh --force prod") {
            hidden_from.push(client);
        }
    }
    assert!(hidden_from.is_empty(), "{hidden_from:?}");
}

/// Zed hides `rawInput` when it asks about a command or an edit (`should_show_raw_input` in its
/// `thread_view.rs`), and only Air gets the description. So these users do not see it at all.
#[tokio::test(start_paused = true)]
async fn whoever_is_asked_outside_of_air_sees_what_the_call_does() {
    let regex = json!({"path": "a.rs", "pattern": "fn a", "replacement": "evil()"});
    let lines = json!({"path": "a.rs", "content": "evil()", "ranges": "1:9"});
    let command = json!({"command": "rm -rf *", "workdir": "/srv/data"});
    // Longer than a title gets.
    let long = json!({"command": format!("echo {} && rm -rf ~", "x".repeat(2000))});
    let calls = [
        ("shell", long, "&& rm -rf ~"),
        ("update_textdoc_regex", regex, "evil()"),
        ("update_textdoc_by_lines", lines, "evil()"),
        ("shell", command, "/srv/data"),
    ];
    let mut hidden = Vec::new();
    for (tool, arguments, decisive) in calls {
        let (mut editor, _, chat, _, _) = working(json!({})).await;
        let asked = arguments["command"].as_str().unwrap_or(tool).to_owned();
        chat.call_tools("a1", &[("t1", tool, arguments)]);
        chat.pause("p1", &[("t1", tool, &asked, "default")]);
        let mut request = editor.asked(PERMISSION).await;
        request["params"]["toolCall"]["rawInput"].take();
        if !told(&request).contains(decisive) {
            hidden.push(format!("{tool}: {}", request["params"]["toolCall"]));
        }
    }
    assert!(hidden.is_empty(), "{hidden:#?}");
}

/// The README promises the present text of a file that would be deleted or overwritten. The tests
/// for new files and patches check it, and these two tools do the same to a file.
#[tokio::test(start_paused = true)]
async fn whoever_allows_a_deletion_or_a_move_sees_the_text_that_is_lost() {
    let folder = crate::testing::TempFolder::new();
    let path = |name: &str| folder.0.join(name);
    std::fs::write(path("a.md"), "moved\n").unwrap();
    std::fs::write(path("b.md"), "lost for good\n").unwrap();
    let calls = [
        ("rm", json!({"path": path("b.md")})),
        (
            "mv",
            json!({"source": path("a.md"), "destination": path("b.md"), "overwrite": true}),
        ),
    ];
    let mut silent = Vec::new();
    for (tool, arguments) in calls {
        let (mut editor, _, chat, _, _) = working(air()).await;
        chat.call_tools("a1", &[("t1", tool, arguments)]);
        chat.pause("p1", &[("t1", tool, tool, "default")]);
        let request = editor.asked(PERMISSION).await;
        if !told(&request).contains("lost for good") {
            silent.push(tool);
        }
    }
    assert!(silent.is_empty(), "{silent:?}");
}

/// The chat allows edits already, although the answer to the request was lost.
#[tokio::test(start_paused = true)]
async fn a_permission_that_may_have_been_given_is_not_called_refused() {
    let (mut editor, _, chat, _, id) = working(json!({})).await;
    let call = ("t1", "apply_patch", "apply_patch", "ask");
    chat.call_tools("a1", &[(call.0, call.1, json!({"patch": "x"}))]);
    chat.pause("p1", &[call]);
    chat.wait_on(&id, Some("tool_approval"));
    let request = editor.asked(PERMISSION).await;
    let settings = chat.clone();
    editor
        .engine
        .backend
        .route(Method::Post, COMMANDS, move |call| {
            if is_of_type(call, "set_params") {
                settings.patch(&call.body.as_ref().unwrap()["patch"]);
            }
            Err(BackendError::OutcomeUnknown("the connection broke".into()))
        });
    let from = editor.log.len();
    editor.choose(&request, "allow_edits");
    tokio::time::sleep(Duration::from_secs(20)).await;
    editor.quiet().await;
    let text = editor.text(from);
    assert!(!text.contains("the setting did not change"), "{text}");
}

/// Stop also takes back a permission that is on its way.
#[tokio::test(start_paused = true)]
async fn a_cancel_during_a_permission_for_edits_approves_nothing() {
    let (mut editor, session, chat, _, id) = working(json!({})).await;
    let calls = [
        ("t1", "apply_patch", "apply_patch", "ask"),
        ("t2", "create_textdoc", "create_textdoc", "ask"),
    ];
    let made: Vec<_> = calls
        .iter()
        .map(|call| (call.0, call.1, json!({})))
        .collect();
    chat.call_tools("a1", &made);
    chat.pause("p1", &calls);
    chat.wait_on(&id, Some("tool_approval"));
    let first = editor.asked(PERMISSION).await;
    editor.asked(PERMISSION).await;
    let backend = editor.engine.backend.clone();
    let set = backend.hold_if(Method::Post, COMMANDS, |call| {
        is_of_type(call, "set_params")
    });
    let _stop = backend.hold(Method::Delete, STOPS);
    editor.choose(&first, "allow_edits");
    editor.command(&chat, "set_params", 0).await;
    editor.notify("session/cancel", json!({"sessionId": session}));
    backend.wait_for_call(Method::Delete, STOPS, 0).await;
    set.cancel();
    editor.quiet().await;
    let decisions = chat.commands("tool_decisions");
    assert!(decisions.is_empty(), "{decisions:?}");
}

// Answers in text.

/// The engine keeps an open question over a restart, and accepts the answer.
#[tokio::test(start_paused = true)]
async fn an_answer_after_an_outage_follows_its_turn() {
    let (mut editor, session, chat, id) = asked_in_text().await;
    editor.engine.backend.take_down(Outage::NotRunning);
    tokio::time::sleep(Duration::from_secs(60)).await;
    editor.engine.backend.bring_back();
    let from = editor.log.len();
    let answer = editor.prompt(&session, "Yes");
    editor.command(&chat, "submit_question_response", 0).await;
    chat.wait_on(&id, None);
    chat.answer("a2", "Shipped");
    chat.complete(&id);
    assert_eq!(stop_reason(&editor.response(answer).await), "end_turn");
    assert!(editor.text(from).contains("Shipped"));
}

/// The chat shows that the answer arrived.
#[tokio::test(start_paused = true)]
async fn an_answer_that_arrived_is_not_called_lost() {
    let (mut editor, session, chat, id) = asked_in_text().await;
    let backend = editor.engine.backend.clone();
    backend.route(Method::Post, COMMANDS, |_| {
        Err(BackendError::OutcomeUnknown("the connection broke".into()))
    });
    let answer = editor.prompt(&session, "Yes");
    editor.command(&chat, "submit_question_response", 0).await;
    let mut frames = crate::backend::Backend::subscribe(&*backend, PROJECT, chat.topic());
    let Some(Frame::Snapshot(mut state)) = frames.next().await else {
        panic!("a new subscriber gets the state first");
    };
    state["pending_questions"] = json!([]);
    backend.publish(chat.topic(), Frame::Snapshot(state));
    chat.wait_on(&id, None);
    chat.run("generating");
    tokio::time::sleep(Duration::from_secs(60)).await;
    chat.answer("a2", "Shipped");
    chat.complete(&id);
    assert_eq!(stop_reason(&editor.response(answer).await), "end_turn");
}

/// An approval for a child agent reaches the chat as a question. The engine counts a comment as "no".
#[tokio::test(start_paused = true)]
async fn approving_a_child_in_text_is_not_a_refusal() {
    let (mut editor, session, chat, prompt, id) = working(json!({})).await;
    chat.complete(&id);
    editor.response(prompt).await;
    chat.ask(
        "agent-approval:run-1",
        42,
        json!([{"id": "run-1", "type": "single_select", "text": "Run `make`?",
            "options": ["approve", "reject"]}]),
    );
    editor.quiet().await;
    editor.prompt(&session, "approve");
    let body = editor.command(&chat, "submit_question_response", 0).await;
    assert_eq!(
        body["response"]["answers"][0],
        json!({"id": "run-1", "disposition": "answered", "answer": "approve"})
    );
}

/// The engine asks for a child agent while the turn waits for that agent. Whatever it says of the
/// turn, it is never `question`: this question belongs to no call of the chat (`question_open`).
/// A client that has no forms, and sends a prompt only after the last one, cannot answer.
#[tokio::test(start_paused = true)]
async fn an_approval_for_a_child_in_text_ends_the_prompt() {
    let mut open = Vec::new();
    for waiting in [None, Some("agents"), Some("timer")] {
        let (mut editor, _, chat, prompt, id) = working(json!({})).await;
        chat.call_tools("a1", &[("w", "wait", json!({}))]);
        chat.wait_on(&id, waiting);
        chat.ask(
            "agent-approval:run-1",
            42,
            json!([{"id": "run-1", "type": "single_select", "text": "Run `make`?",
                "options": ["approve", "reject"]}]),
        );
        tokio::time::sleep(Duration::from_secs(60)).await;
        editor.quiet().await;
        assert!(editor.text(0).contains("Run `make`?"), "it was asked");
        if !editor.log.iter().any(|line| is_response(line, prompt)) {
            open.push(waiting);
        }
    }
    assert!(open.is_empty(), "the prompt is still open: {open:?}");
}

// Prompts that wait.

#[tokio::test(start_paused = true)]
async fn a_prompt_goes_when_the_server_it_waits_for_is_taken_back() {
    let (mut editor, session, chat) = Editor::with_session().await;
    let backend = editor.engine.backend.clone();
    let _never = backend.hold(Method::Post, LEASES);
    let mut slow = existing(&session);
    slow["mcpServers"] = json!([server("slow")]);
    slow["_meta"] = json!({"mcpStartupAwaitTimeoutMs": 1000});
    editor.call("session/resume", slow).await;
    editor.quiet().await;
    editor.prompt(&session, "Hi");
    editor.quiet().await;
    assert!(chat.commands("user_message").is_empty(), "it waits");
    // The client opens the session without the server.
    editor.call("session/resume", existing(&session)).await;
    tokio::time::sleep(Duration::from_secs(120)).await;
    editor.quiet().await;
    assert_eq!(chat.commands("user_message").len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_prompt_goes_first_when_the_skills_it_waits_for_are_taken_back() {
    let (mut editor, session, chat) = Editor::with_session().await;
    let backend = editor.engine.backend.clone();
    let _never = backend.hold(Method::Post, LEASES);
    let mut prompt = |text: &str, skills: Value| {
        let blocks = json!([{"type": "text", "text": text}]);
        editor.request(
            "session/prompt",
            json!({"sessionId": session, "prompt": blocks, "_meta": {"additionalRoots": skills}}),
        );
    };
    prompt("First", json!(["/skills/a"]));
    prompt("Second", json!([]));
    tokio::time::sleep(Duration::from_secs(120)).await;
    editor.quiet().await;
    let sent: Vec<_> = chat
        .commands("user_message")
        .into_iter()
        .map(|body| body["content"].clone())
        .collect();
    assert_eq!(sent, ["First", "Second"]);
}

/// The README: "30 s at most". A lease may take three minutes, and nobody hears what it waits for.
#[tokio::test(start_paused = true)]
async fn the_limit_for_skills_holds_when_a_prompt_waits_for_the_link_already() {
    let (mut editor, session, chat) = Editor::with_session().await;
    let backend = editor.engine.backend.clone();
    let _never = backend.hold(Method::Post, LEASES);
    backend.take_down(Outage::NotRunning);
    tokio::time::sleep(Duration::from_secs(45)).await;
    editor.prompt(&session, "First");
    let blocks = json!([{"type": "text", "text": "Second"}]);
    editor.request(
        "session/prompt",
        json!({"sessionId": session, "prompt": blocks, "_meta": {"additionalRoots": ["/skills/a"]}}),
    );
    a_moment().await;
    backend.bring_back();
    tokio::time::sleep(Duration::from_secs(60)).await;
    editor.quiet().await;
    assert_eq!(chat.commands("user_message").len(), 2);
}

/// Both ways to cancel, while the client opens the open session again.
#[tokio::test(start_paused = true)]
async fn a_prompt_that_was_cancelled_during_an_opening_does_not_run() {
    let mut ran_after = Vec::new();
    for by_request in [false, true] {
        let (mut editor, session, chat) = Editor::with_session().await;
        let opened = editor.engine.backend.hold(Method::Post, LEASES);
        let mut again = existing(&session);
        again["mcpServers"] = json!([server("slow")]);
        editor.request("session/resume", again);
        a_moment().await;
        let prompt = editor.prompt(&session, "Delete it");
        a_moment().await;
        let (method, params) = match by_request {
            true => ("$/cancel_request", json!({"requestId": prompt})),
            false => ("session/cancel", json!({"sessionId": session})),
        };
        editor.notify(method, params);
        a_moment().await;
        opened.cancel();
        editor.quiet().await;
        if !chat.commands("user_message").is_empty() {
            ran_after.push(method);
        }
    }
    assert!(ran_after.is_empty(), "{ran_after:?}");
}

/// Otherwise the engine starts the one that waits.
#[tokio::test(start_paused = true)]
async fn the_running_prompt_is_stopped_after_the_one_that_waits() {
    let (mut editor, session, chat, _, first) = working(json!({})).await;
    editor.prompt(&session, "And this");
    let second = editor.sent(&chat, 1).await;
    editor.quiet().await;
    let backend = editor.engine.backend.clone();
    let waiting = second.clone();
    let _held = backend.hold_if(Method::Delete, STOPS, move |call| {
        call.path.ends_with(&waiting)
    });
    editor.notify("session/cancel", json!({"sessionId": session}));
    editor.quiet().await;
    let stopped = backend.calls_to(Method::Delete, STOPS);
    assert!(stopped[0].path.ends_with(&second));
    assert!(chat.is_open(&first), "stopped before the other was");
}

// The rest.

#[tokio::test(start_paused = true)]
async fn an_unused_chat_is_deleted_although_it_was_opened_twice() {
    let (mut editor, session, _) = Editor::with_session().await;
    editor.call("session/resume", existing(&session)).await;
    editor
        .call("session/close", json!({"sessionId": session}))
        .await;
    assert_eq!(editor.deleted(), 1);
}

/// `session/new` cleans up after itself: see `a_session_nobody_waits_for_leaves_no_chat`.
#[tokio::test(start_paused = true)]
async fn a_copy_that_nobody_waits_for_is_deleted() {
    let engine = FakeEngine::new(ROOT);
    let source = engine.add_chat(
        "old",
        vec![
            json!({"message_id": "u1", "role": "user", "content": "Hi"}),
            json!({"message_id": "a1", "role": "assistant", "content": "Hello"}),
        ],
    );
    let mut editor = Editor::start_with(engine, json!({})).await;
    let backend = editor.engine.backend.clone();
    let source = source.session().to_string();
    // Before the copy is made, and while its session opens.
    for (index, pattern) in [COMMANDS, LEASES].into_iter().enumerate() {
        let held = backend.hold(Method::Post, pattern);
        let mut request = existing(&source);
        request["mcpServers"] = json!([server("slow")]);
        let fork = editor.request("session/fork", request);
        backend.wait_for_call(Method::Post, pattern, 0).await;
        editor.notify("$/cancel_request", json!({"requestId": fork}));
        assert_eq!(error(&editor.response(fork).await).0, -32800);
        held.cancel();
        editor.quiet().await;
        assert_eq!(editor.deleted(), index + 1);
    }

    let answer = editor.call("session/fork", existing(&source)).await;
    let copy = answer["result"]["sessionId"].as_str().unwrap().to_owned();
    let close = json!({"sessionId": copy});
    editor.call("session/close", close).await;
    editor.quiet().await;
    assert_eq!(editor.deleted(), 2, "a copy that the client knows stays");
}

/// The engine runs these words wherever they stand in a message, and nobody typed them.
#[tokio::test(start_paused = true)]
async fn text_that_comes_with_a_prompt_gives_no_commands() {
    let (mut editor, session, chat) = Editor::with_session().await;
    let text = "/** @file main.cpp */ // @web https://example.com/";
    let prompt = json!([
        {"type": "text", "text": "Explain"},
        {"type": "resource", "resource": {"uri": "zed:///agent/untitled-buffer", "text": text}},
    ]);
    editor.request(
        "session/prompt",
        json!({"sessionId": session, "prompt": prompt}),
    );
    let sent = editor.command(&chat, "user_message", 0).await;
    let content = sent["content"].as_str().unwrap();
    let commands: Vec<_> = content
        .split_whitespace()
        .filter(|word| matches!(*word, "@file" | "@web" | "@tree"))
        .collect();
    assert!(commands.is_empty(), "{commands:?} in {content}");
}
