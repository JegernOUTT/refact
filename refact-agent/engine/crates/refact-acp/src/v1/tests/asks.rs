use std::path::PathBuf;

use uuid::Uuid;

use super::air::{air, of};
use super::review_prompts::ask_for_a_child;
use super::*;
use crate::backend::BackendError;
use crate::testing::{reply, Outage};

const PERMISSION: &str = "session/request_permission";
const FORM: &str = "elicitation/create";

/// A session whose turn paused for these calls of `(id, tool, command, rule)`.
async fn paused(calls: &[(&str, &str, &str, &str)]) -> (Editor, String, FakeChat, u64, String) {
    let (mut editor, session, chat) = Editor::with_session().await;
    let prompt = editor.prompt(&session, "Do it");
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    let made: Vec<_> = calls
        .iter()
        .map(|(id, tool, command, _)| (*id, *tool, json!({"command": command})))
        .collect();
    chat.call_tools("a1", &made);
    chat.pause("p1", calls);
    chat.wait_on(&id, Some("tool_approval"));
    (editor, session, chat, prompt, id)
}

fn options(request: &Value) -> Vec<&str> {
    let options = request["params"]["options"].as_array().unwrap();
    options
        .iter()
        .map(|option| option["optionId"].as_str().unwrap())
        .collect()
}

fn withdrawn(editor: &Editor, request: &Value) -> bool {
    editor.log.iter().any(|message| {
        message["method"] == "$/cancel_request" && message["params"]["requestId"] == request["id"]
    })
}

#[tokio::test(start_paused = true)]
async fn an_approval_answers_exactly_the_question_that_was_shown() {
    let (mut editor, session, chat, prompt, id) =
        paused(&[("t1", "shell", "make deploy", "deploy")]).await;
    let request = editor.asked(PERMISSION).await;
    assert_eq!(request["params"]["sessionId"], session);
    let call = &request["params"]["toolCall"];
    assert_eq!(call["toolCallId"], "t1");
    assert_eq!(call["title"], "make deploy");
    assert_eq!(call["status"], "pending");
    assert_eq!(call["rawInput"]["command"], "make deploy");
    assert_eq!(options(&request), ["allow_once", "reject_once"]);

    editor.choose(&request, "allow_once");
    let decision = editor.command(&chat, "tool_decisions", 0).await;
    assert_eq!(decision["expected_pause_id"], "p1");
    assert_eq!(
        decision["decisions"],
        json!([{"tool_call_id": "t1", "accepted": true}])
    );
    chat.tool_result("t1", "deployed");
    chat.complete(&id);
    assert_eq!(
        editor.response(prompt).await["result"]["stopReason"],
        "end_turn"
    );
    assert_eq!(chat.commands("tool_decisions").len(), 1);
}

#[tokio::test(start_paused = true)]
async fn each_call_of_a_pause_is_decided_on_its_own() {
    let calls = [
        ("t1", "shell", "make a", "ask"),
        ("t2", "apply_patch", "apply_patch", "ask"),
    ];
    let (mut editor, _, chat, _, _) = paused(&calls).await;
    let first = editor.asked(PERMISSION).await;
    let second = editor.asked(PERMISSION).await;
    // A chat-wide permission for edits would not cover the command.
    assert_eq!(options(&second), ["allow_once", "reject_once"]);
    editor.choose(&second, "reject_once");
    let decision = editor.command(&chat, "tool_decisions", 0).await;
    assert_eq!(
        decision["decisions"],
        json!([{"tool_call_id": "t2", "accepted": false}])
    );
    editor.quiet().await;
    assert!(!withdrawn(&editor, &first));
    editor.choose(&first, "allow_once");
    let decision = editor.command(&chat, "tool_decisions", 1).await;
    assert_eq!(
        decision["decisions"],
        json!([{"tool_call_id": "t1", "accepted": true}])
    );
}

#[tokio::test(start_paused = true)]
async fn edits_can_be_allowed_for_the_chat() {
    let calls = [
        ("t1", "apply_patch", "apply_patch", "ask"),
        ("t2", "create_textdoc", "create_textdoc", "ask"),
    ];
    let (mut editor, _, chat, _, _) = paused(&calls).await;
    let first = editor.asked(PERMISSION).await;
    let second = editor.asked(PERMISSION).await;
    assert_eq!(
        options(&first),
        ["allow_once", "allow_edits", "reject_once"]
    );
    // Not before the engine confirmed the setting.
    let released = editor.engine.backend.hold(Method::Post, COMMANDS);
    editor.choose(&first, "allow_edits");
    let setting = editor.command(&chat, "set_params", 0).await;
    assert_eq!(
        setting["patch"],
        json!({"auto_approve_editing_tools": true})
    );
    editor.quiet().await;
    assert!(chat.commands("tool_decisions").is_empty());
    released.cancel();
    let decision = editor.command(&chat, "tool_decisions", 0).await;
    assert_eq!(
        decision["decisions"],
        json!([
            {"tool_call_id": "t1", "accepted": true},
            {"tool_call_id": "t2", "accepted": true},
        ])
    );
    editor.quiet().await;
    assert!(withdrawn(&editor, &second));
}

#[tokio::test(start_paused = true)]
async fn a_setting_that_did_not_change_approves_nothing() {
    let (mut editor, _, chat, _, _) = paused(&[("t1", "apply_patch", "apply_patch", "ask")]).await;
    let request = editor.asked(PERMISSION).await;
    editor.engine.backend.route(Method::Post, COMMANDS, |_| {
        reply(409, json!({"error": "not now"}))
    });
    editor.choose(&request, "allow_edits");
    let again = editor.asked(PERMISSION).await;
    assert_eq!(again["params"]["toolCall"]["toolCallId"], "t1");
    assert!(chat.commands("tool_decisions").is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_answer_in_the_web_ui_withdraws_the_question() {
    let (mut editor, _, chat, prompt, id) = paused(&[("t1", "shell", "make", "ask")]).await;
    let request = editor.asked(PERMISSION).await;
    chat.unpause();
    editor.quiet().await;
    assert!(withdrawn(&editor, &request));
    editor.choose(&request, "allow_once");
    chat.tool_result("t1", "made");
    chat.complete(&id);
    editor.response(prompt).await;
    assert!(chat.commands("tool_decisions").is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_answer_to_an_old_pause_does_not_approve_the_new_one() {
    let (mut editor, _, chat, _, _) = paused(&[("t1", "shell", "make", "ask")]).await;
    let request = editor.asked(PERMISSION).await;
    // The engine asks about the same call again before the answer reaches it.
    let released = editor.engine.backend.hold(Method::Post, COMMANDS);
    editor.choose(&request, "allow_once");
    editor.command(&chat, "tool_decisions", 0).await;
    chat.pause("p2", &[("t1", "shell", "make clean", "ask")]);
    released.cancel();
    let again = editor.asked(PERMISSION).await;
    editor.quiet().await;
    assert_eq!(chat.commands("tool_decisions").len(), 1);
    editor.choose(&again, "reject_once");
    let decision = editor.command(&chat, "tool_decisions", 1).await;
    assert_eq!(decision["expected_pause_id"], "p2");
    assert_eq!(decision["decisions"][0]["accepted"], false);
}

#[tokio::test(start_paused = true)]
async fn a_closed_dialog_decides_nothing() {
    for answer in [
        json!({"result": {"outcome": {"outcome": "cancelled"}}}),
        json!({"error": {"code": -32603, "message": "no dialog"}}),
        json!({"result": {"outcome": {"outcome": "selected", "optionId": "something else"}}}),
    ] {
        let (mut editor, _, chat, prompt, id) = paused(&[("t1", "shell", "make", "ask")]).await;
        let request = editor.asked(PERMISSION).await;
        let mut message = answer.clone();
        message["jsonrpc"] = json!("2.0");
        message["id"] = request["id"].clone();
        editor.send(message);
        editor.quiet().await;
        assert!(chat.commands("tool_decisions").is_empty(), "{answer}");
        assert!(editor.log.iter().all(|message| message["id"] != prompt));
        // Somebody rejects it in Refact, and the turn stops there.
        chat.unpause();
        chat.finish(&id, json!({"kind": "declined"}));
        assert_eq!(
            editor.response(prompt).await["result"]["stopReason"],
            "end_turn"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn cancelling_during_an_approval_decides_nothing() {
    let (mut editor, session, chat, prompt, id) = paused(&[("t1", "shell", "make", "ask")]).await;
    let request = editor.asked(PERMISSION).await;
    editor.notify("session/cancel", json!({"sessionId": session}));
    editor.answer(&request, json!({"outcome": {"outcome": "cancelled"}}));
    assert_eq!(
        editor.response(prompt).await["result"]["stopReason"],
        "cancelled"
    );
    editor.quiet().await;
    editor.choose(&request, "allow_once");
    editor.quiet().await;
    assert!(chat.commands("tool_decisions").is_empty());
    assert!(!chat.is_open(&id));
}

#[tokio::test(start_paused = true)]
async fn the_cache_guard_is_shown_as_a_call_of_its_own() {
    let (mut editor, session, chat) = Editor::with_session().await;
    editor.prompt(&session, "Hi");
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    let from = editor.log.len();
    let guard = "cacheguard_force_1";
    chat.pause(
        "p1",
        &[(guard, "cache_guard", "The prefix changed", "cache_guard")],
    );
    let request = editor.asked(PERMISSION).await;
    assert_eq!(options(&request), ["allow_once", "reject_once"]);
    let call = |editor: &Editor, kind: &str| {
        let updates = editor.updates(from);
        let updates = updates.into_iter().filter(|(k, _)| k == kind);
        let mut updates = updates.filter(|(_, update)| update["toolCallId"] == guard);
        updates.next_back()
    };
    assert!(call(&editor, "tool_call").is_some());
    editor.choose(&request, "allow_once");
    let decision = editor.command(&chat, "tool_decisions", 0).await;
    assert_eq!(
        decision["decisions"],
        json!([{"tool_call_id": guard, "accepted": true}])
    );
    editor.quiet().await;
    assert_eq!(
        call(&editor, "tool_call_update").unwrap().1["status"],
        "completed"
    );
}

/// Other clients than Air have no place for what is said beside a call. They show the texts of the
/// call while they ask about it, and keep them until an update brings others.
#[tokio::test(start_paused = true)]
async fn what_a_question_says_leaves_the_call_with_it() {
    let folder = files();
    let path = folder.join("old.md");
    let arguments = json!({"path": path, "content": "new\n", "overwrite": true});
    for settled_here in [true, false] {
        let (mut editor, session, chat) = Editor::with_session().await;
        editor.prompt(&session, "Do it");
        let id = editor.sent(&chat, 0).await;
        chat.save(&id);
        chat.call_tools("a1", &[("t1", "create_textdoc", arguments.clone())]);
        chat.pause(
            "p1",
            &[("t1", "create_textdoc", "create_textdoc", "ask: *.md")],
        );
        let request = editor.asked(PERMISSION).await;
        let shown = &request["params"]["toolCall"]["content"];
        assert_eq!(shown[0]["oldText"], "old\n");
        assert_eq!(
            shown[1]["content"]["text"],
            "```\nReplaces the existing file\nask: *.md\noverwrite: true\n```"
        );
        assert_eq!(shown.as_array().unwrap().len(), 2);
        match settled_here {
            true => editor.choose(&request, "allow_once"),
            false => chat.unpause(),
        }
        let update = editor.update("tool_call_update").await;
        assert_eq!(update["toolCallId"], "t1");
        assert_eq!(update["content"], json!([shown[0]]));
    }
    std::fs::remove_dir_all(&folder).unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_question_that_replaces_another_keeps_its_words() {
    let (mut editor, _, chat, _, _) = paused(&[("t1", "shell", "make", "ask: make*")]).await;
    let request = editor.asked(PERMISSION).await;
    chat.pause("p2", &[("t1", "shell", "make", "ask: *")]);
    let again = editor.asked(PERMISSION).await;
    let from = editor.log.len();
    editor.quiet().await;
    assert!(withdrawn(&editor, &request));
    let words = &again["params"]["toolCall"]["content"][0]["content"]["text"];
    assert_eq!(words, "```\nask: *\n```");
    let taken_back = |editor: &Editor| {
        let mut updates = editor.updates(from).into_iter();
        updates.any(|(_, update)| update["content"] == json!([]))
    };
    assert!(!taken_back(&editor));
    editor.choose(&again, "allow_once");
    editor.quiet().await;
    assert!(taken_back(&editor));
}

#[tokio::test(start_paused = true)]
async fn air_shows_what_a_question_says_only_beside_the_call() {
    let (mut editor, session, chat) = Editor::with_session_and(air()).await;
    editor.prompt(&session, "Do it");
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    let arguments = json!({"command": "make", "workdir": "/srv"});
    chat.call_tools("a1", &[("t1", "shell", arguments)]);
    chat.pause("p1", &[("t1", "shell", "make", "ask: make*")]);
    let request = editor.asked(PERMISSION).await;
    let asked = &request["params"];
    let said = "ask: make*\nworkdir: \"/srv\"";
    assert_eq!(of(asked)["permission"]["description"], said);
    let terminal = json!([{"type": "terminal", "terminalId": "t1"}]);
    assert_eq!(asked["toolCall"]["content"], terminal);
    let from = editor.log.len();
    editor.choose(&request, "allow_once");
    editor.quiet().await;
    assert_eq!(editor.updates(from), []);
}

/// Some files that an edit could replace.
fn files() -> PathBuf {
    let folder = std::env::temp_dir().join(format!("refact-acp-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&folder).unwrap();
    for (name, bytes) in [
        ("old.md", b"old\n".to_vec()),
        ("picture.md", vec![0xff, 0xfe]),
        ("large.md", vec![b'x'; 256 * 1024 + 1]),
    ] {
        std::fs::write(folder.join(name), bytes).unwrap();
    }
    folder
}

/// What Air is asked about a call, which it refuses then.
async fn question(
    editor: &mut Editor,
    chat: &FakeChat,
    index: usize,
    tool: &str,
    arguments: Value,
) -> Value {
    let call = format!("t{index}");
    chat.call_tools(&format!("a{index}"), &[(&call, tool, arguments)]);
    chat.pause(&format!("p{index}"), &[(&call, tool, tool, "default")]);
    let request = editor.asked(PERMISSION).await;
    editor.choose(&request, "reject_once");
    editor.command(chat, "tool_decisions", index).await;
    chat.tool_result(&call, "Tool call denied by user.");
    request["params"].clone()
}

/// The tool that writes new files also overwrites those that exist.
#[tokio::test(start_paused = true)]
async fn whoever_allows_a_new_file_sees_what_it_would_replace() {
    let folder = files();
    let (mut editor, session, chat) = Editor::with_session_and(air()).await;
    editor.prompt(&session, "Do it");
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    for (index, (name, old, replaced)) in [
        ("new.md", None, None),
        ("old.md", Some("old\n"), Some("the existing file")),
        (
            "picture.md",
            Some(""),
            Some("the existing file, which is not text"),
        ),
        (
            "large.md",
            Some(""),
            Some("the existing file, which is too large to show"),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let path = folder.join(name);
        let arguments = json!({"path": path, "content": "new\n"});
        let asked = question(&mut editor, &chat, index, "create_textdoc", arguments).await;
        let change = &asked["toolCall"]["content"][0];
        assert_eq!(change["oldText"], json!(old), "{name}");
        assert_eq!(change["newText"], "new\n");
        let written = format!("Write {}", path.display());
        let title = match replaced {
            Some(replaced) => format!("{written} (replaces {replaced})"),
            None => written,
        };
        assert_eq!(asked["toolCall"]["title"], title);
        let told = replaced.map(|replaced| format!("Replaces {replaced}"));
        assert_eq!(of(&asked)["permission"]["description"], json!(told));
    }
    std::fs::remove_dir_all(&folder).unwrap();
}

/// The patch itself says nothing about its text.
#[tokio::test(start_paused = true)]
async fn whoever_allows_a_patch_sees_what_it_would_delete() {
    let folder = files();
    let (mut editor, session, chat) = Editor::with_session_and(air()).await;
    editor.prompt(&session, "Do it");
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    for (index, (name, old)) in [("old.md", Some("old\n")), ("large.md", None)]
        .into_iter()
        .enumerate()
    {
        let path = folder.join(name);
        let patch = format!(
            "*** Begin Patch\n*** Delete File: {}\n*** End Patch",
            path.display()
        );
        let arguments = json!({"patch": patch});
        let asked = question(&mut editor, &chat, index, "apply_patch", arguments).await;
        assert_eq!(
            asked["toolCall"]["title"],
            format!("Delete {}", path.display())
        );
        let content = asked["toolCall"]["content"].as_array().unwrap();
        let said = format!("Delete `{}`", path.display());
        assert_eq!(content[0]["content"]["text"], said);
        let change = content.get(1);
        assert_eq!(
            change.map(|change| &change["oldText"]),
            old.map(Value::from).as_ref()
        );
        // Folded for Air when the path is long.
        let told = of(&asked)["permission"]["description"].as_str().unwrap();
        assert_eq!(told.replace('\n', " "), said);
    }
    std::fs::remove_dir_all(&folder).unwrap();
}

#[tokio::test(start_paused = true)]
async fn whoever_allows_a_deletion_sees_what_is_lost() {
    let folder = files();
    let path = |name: &str| folder.join(name).display().to_string();
    std::fs::create_dir_all(folder.join("many/more")).unwrap();
    for name in ["many/a", "many/b", "many/more/c"] {
        std::fs::write(folder.join(name), "text").unwrap();
    }
    let (mut editor, session, chat) = Editor::with_session_and(air()).await;
    editor.prompt(&session, "Do it");
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    let gone = |name: &str| json!({"path": path(name)});
    let whole = json!({"path": path("many"), "recursive": true});
    let mut trial = whole.clone();
    trial["dry_run"] = json!(true);
    let nowhere =
        "There is no such path. Refact may find one of this name elsewhere in the project";
    for (index, (arguments, old, said)) in [
        (gone("old.md"), Some("old\n"), None),
        (
            gone("picture.md"),
            None,
            Some(format!("Deletes {}, which is not text", path("picture.md"))),
        ),
        (
            whole,
            None,
            Some(format!(
                "Deletes the directory {} with 3 files",
                path("many")
            )),
        ),
        // The engine refuses this, and only looks for that.
        (gone("many"), None, None),
        (trial, None, None),
        (gone("missing.md"), None, Some(nowhere.into())),
    ]
    .into_iter()
    .enumerate()
    {
        let asked = question(&mut editor, &chat, index, "rm", arguments.clone()).await;
        let lost = &asked["toolCall"]["content"][0];
        assert_eq!(lost["oldText"], json!(old), "{arguments}");
        assert_eq!(lost["newText"], json!(old.map(|_| "")), "{arguments}");
        let told = of(&asked)["permission"]["description"].as_str().unwrap();
        let told = told.replace('\n', " ");
        match said {
            Some(said) => assert!(told.contains(&said), "{told}"),
            None => assert!(!told.contains("elete"), "{told}"),
        }
    }
    std::fs::remove_dir_all(&folder).unwrap();
}

#[tokio::test(start_paused = true)]
async fn whoever_allows_a_move_sees_what_it_would_replace() {
    let folder = files();
    let path = |name: &str| folder.join(name).display().to_string();
    std::fs::write(folder.join("moved.md"), "moved\n").unwrap();
    let (mut editor, session, chat) = Editor::with_session_and(air()).await;
    editor.prompt(&session, "Do it");
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    for (index, (to, overwrite, change, said)) in [
        (
            "old.md",
            true,
            Some(("old\n", "moved\n")),
            Some("Replaces the existing file"),
        ),
        (
            "picture.md",
            true,
            None,
            Some("Replaces the existing file, which is not text"),
        ),
        ("new.md", true, None, None),
        // The engine refuses to replace it.
        ("old.md", false, None, None),
    ]
    .into_iter()
    .enumerate()
    {
        let arguments =
            json!({"source": path("moved.md"), "destination": path(to), "overwrite": overwrite});
        let asked = question(&mut editor, &chat, index, "mv", arguments).await;
        let shown = &asked["toolCall"]["content"][0];
        assert_eq!(shown["oldText"], json!(change.map(|(old, _)| old)), "{to}");
        assert_eq!(shown["newText"], json!(change.map(|(_, new)| new)), "{to}");
        let told = of(&asked)["permission"]["description"].as_str().unwrap();
        let first = told.lines().next().filter(|line| line.contains("eplace"));
        assert_eq!(first, said, "{to}");
    }
    std::fs::remove_dir_all(&folder).unwrap();
}

fn script_approval(editing: bool, needs_person: bool) -> Value {
    json!({"request_id": "r1", "tool_call_id": "py", "run_id": "run", "call_id": "c1",
        "tool_name": "apply_patch", "args_preview": "{\"patch\":\"x\"}", "command": null,
        "rule": "ask", "editing_tool": editing, "created_at_ms": 1, "needs_person": needs_person})
}

#[tokio::test(start_paused = true)]
async fn calls_of_a_script_are_approved_one_by_one() {
    for (editing, needs_person, lasting) in [
        (true, false, true),
        (true, true, false),
        (false, false, false),
    ] {
        let (mut editor, session, chat) = Editor::with_session().await;
        editor.prompt(&session, "Script it");
        let id = editor.sent(&chat, 0).await;
        chat.save(&id);
        chat.call_tools("a1", &[("py", "python", json!({"code": "patch()"}))]);
        editor.engine.backend.route(Method::Post, COMMANDS, |_| {
            reply(200, json!({"status": "accepted"}))
        });
        chat.event(json!({"type": "python_approval_requested",
            "request": script_approval(editing, needs_person)}));
        let request = editor.asked(PERMISSION).await;
        assert_eq!(request["params"]["toolCall"]["toolCallId"], "py/c1");
        assert_eq!(options(&request).contains(&"allow_edits"), lasting);
        let (option, decision) = if lasting {
            ("allow_edits", "allow_for_chat")
        } else {
            ("reject_once", "deny")
        };
        editor.choose(&request, option);
        let body = editor.command(&chat, "python_approval_decision", 0).await;
        assert_eq!(body["request_id"], "r1");
        assert_eq!(body["decision"], decision);
    }
}

/// A script that waits for a minute goes to the background, and then its prompt ends. Air closes the
/// dialogs of a prompt with it, and every new one at that moment, but the script still waits.
#[tokio::test(start_paused = true)]
async fn a_dialog_that_was_closed_with_its_prompt_opens_once_more() {
    for (then, dialogs) in [("allowed", 2), ("closed by the user", 2), ("stopped", 1)] {
        let (mut editor, session, chat) = Editor::with_session_and(air()).await;
        let prompt = editor.prompt(&session, "Script it");
        let id = editor.sent(&chat, 0).await;
        chat.save(&id);
        chat.call_tools("a1", &[("py", "python", json!({"code": "patch()"}))]);
        chat.ask_for_script(script_approval(false, false));
        let request = editor.asked(PERMISSION).await;
        chat.tool_result("py", "It goes on in the background");
        chat.complete(&id);
        editor.response(prompt).await;
        let accepted = |_: &_| reply(200, json!({"status": "accepted"}));
        editor
            .engine
            .backend
            .route(Method::Post, COMMANDS, accepted);

        let end = tokio::time::Instant::now();
        let closed = json!({"outcome": {"outcome": "cancelled"}});
        editor.answer(&request, closed.clone());
        if then == "stopped" {
            tokio::time::sleep(Duration::from_millis(100)).await;
            editor.notify("session/cancel", json!({"sessionId": session}));
        } else {
            let again = editor.asked(PERMISSION).await;
            assert!(end.elapsed() > Duration::from_millis(500));
            assert_eq!(again["params"]["toolCall"]["toolCallId"], "py/c1");
            assert!(chat.commands("python_approval_decision").is_empty());
            match then {
                "allowed" => editor.choose(&again, "allow_once"),
                _ => editor.answer(&again, closed),
            }
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
        editor.quiet().await;
        let is_decided = !chat.commands("python_approval_decision").is_empty();
        assert_eq!(is_decided, then == "allowed", "{then}");
        let log = editor.log.iter();
        let asked = log.filter(|message| message["method"] == PERMISSION);
        assert_eq!(asked.count(), dialogs, "{then}");
    }
}

/// A command that is refused at once ends like any other prompt. And what opens directly after an end is
/// closed just the same.
#[tokio::test(start_paused = true)]
async fn a_dialog_around_the_end_of_a_command_opens_once_more_too() {
    let mut lost = Vec::new();
    for asked in ["before", "after"] {
        let (mut editor, session, chat) = Editor::with_session_and(air()).await;
        if asked == "before" {
            chat.ask_for_script(script_approval(false, false));
            editor.quiet().await;
        }
        let prompt = editor.prompt(&session, "/compact keep the notes");
        editor.response(prompt).await;
        if asked == "after" {
            chat.ask_for_script(script_approval(false, false));
            editor.quiet().await;
        }
        let dialogs = |editor: &Editor| {
            let log = editor.log.iter();
            let asked = log.filter(|message| message["method"] == PERMISSION);
            asked.cloned().collect::<Vec<_>>()
        };
        let request = dialogs(&editor).pop().unwrap();
        editor.answer(&request, json!({"outcome": {"outcome": "cancelled"}}));
        tokio::time::sleep(Duration::from_secs(5)).await;
        editor.quiet().await;
        if dialogs(&editor).len() != 2 {
            lost.push(asked);
        }
    }
    assert!(lost.is_empty(), "nobody sees the question asked {lost:?}");
}

fn questions() -> Value {
    json!([
        {"id": "q1", "type": "yes_no", "text": "Ship it?"},
        {"id": "q2", "type": "single_select", "text": "Where?", "options": ["here", "there"]},
    ])
}

/// A turn that waits for answers.
async fn asking(capabilities: Value) -> (Editor, String, FakeChat, u64, String) {
    let (mut editor, session, chat) = Editor::with_session_and(capabilities).await;
    let prompt = editor.prompt(&session, "Do it");
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    chat.call_tools("a1", &[("q", "ask_questions", json!({}))]);
    chat.wait_on(&id, Some("question"));
    chat.ask("q", 42, questions());
    (editor, session, chat, prompt, id)
}

#[tokio::test(start_paused = true)]
async fn questions_are_a_form() {
    let forms = json!({"elicitation": {"form": {}}});
    let (mut editor, session, chat, prompt, id) = asking(forms.clone()).await;
    let request = editor.asked(FORM).await;
    assert_eq!(request["params"]["sessionId"], session);
    assert_eq!(request["params"]["toolCallId"], "q");
    let content = json!({"question_0": "yes", "question_1_custom": "nowhere"});
    editor.answer(&request, json!({"action": "accept", "content": content}));
    let body = editor.command(&chat, "submit_question_response", 0).await;
    assert_eq!(body["tool_call_id"], "q");
    assert_eq!(body["asked_at_ms"], 42);
    assert_eq!(
        body["response"]["answers"],
        json!([
            {"id": "q1", "disposition": "answered", "answer": true},
            {"id": "q2", "disposition": "custom", "answer": "nowhere"},
        ])
    );
    editor.quiet().await;
    assert!(editor.log.iter().all(|message| message["id"] != prompt));
    chat.complete(&id);
    assert_eq!(
        editor.response(prompt).await["result"]["stopReason"],
        "end_turn"
    );

    let (mut editor, _, chat, _, _) = asking(forms).await;
    let request = editor.asked(FORM).await;
    editor.answer(&request, json!({"action": "decline"}));
    let body = editor.command(&chat, "submit_question_response", 0).await;
    let answers = body["response"]["answers"].as_array().unwrap();
    assert!(answers
        .iter()
        .all(|answer| answer["disposition"] == "skipped"));
}

#[tokio::test(start_paused = true)]
async fn a_form_closed_by_a_cancel_leaves_the_question_open() {
    let forms = json!({"elicitation": {"form": {}}});
    let (mut editor, session, chat, prompt, _) = asking(forms).await;
    let request = editor.asked(FORM).await;
    let from = editor.log.len();
    editor.answer(&request, json!({"action": "cancel"}));
    editor.notify("session/cancel", json!({"sessionId": session}));
    assert_eq!(
        editor.response(prompt).await["result"]["stopReason"],
        "cancelled"
    );
    tokio::time::sleep(Duration::from_secs(5)).await;
    editor.quiet().await;
    assert_eq!(editor.text(from), "");
    assert!(chat.commands("submit_question_response").is_empty());
}

#[tokio::test(start_paused = true)]
async fn without_forms_the_next_prompt_answers() {
    let (mut editor, session, chat, prompt, id) = asking(json!({})).await;
    let from = editor.log.len();
    assert_eq!(
        editor.response(prompt).await["result"]["stopReason"],
        "end_turn"
    );
    let text = editor.text(from);
    assert!(
        text.contains("Ship it?") && text.contains("there"),
        "{text}"
    );

    let answer = editor.prompt(&session, "Yes, over there");
    let body = editor.command(&chat, "submit_question_response", 0).await;
    assert_eq!(body["response"]["overall_comments"], "Yes, over there");
    let answers = body["response"]["answers"].as_array().unwrap();
    assert!(answers
        .iter()
        .all(|answer| answer["disposition"] == "skipped"));
    editor.quiet().await;
    assert!(editor.log.iter().all(|message| message["id"] != answer));
    chat.wait_on(&id, None);
    chat.answer("a2", "Shipped");
    chat.complete(&id);
    assert_eq!(
        editor.response(answer).await["result"]["stopReason"],
        "end_turn"
    );
    assert_eq!(chat.commands("user_message").len(), 1);
}

/// A turn that asked whether to ship, in text. Its prompt has ended.
async fn asked_in_text() -> (Editor, String, FakeChat, String) {
    let (mut editor, session, chat) = Editor::with_session().await;
    let prompt = editor.prompt(&session, "Do it");
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    chat.call_tools("a1", &[("q", "ask_questions", json!({}))]);
    chat.wait_on(&id, Some("question"));
    let question = json!([{"id": "q1", "type": "yes_no", "text": "Ship it?"}]);
    chat.ask("q", 42, question);
    editor.response(prompt).await;
    (editor, session, chat, id)
}

const ANSWER: &str = "submit_question_response";

/// The user typed an answer, and must not find it in the chat as a new task.
#[tokio::test(start_paused = true)]
async fn an_answer_to_a_question_that_is_gone_is_said_to_be_lost() {
    for deleted in [false, true] {
        let (mut editor, session, chat, _) = asked_in_text().await;
        let backend = editor.engine.backend.clone();
        backend.take_down(Outage::NotRunning);
        tokio::time::sleep(Duration::from_secs(60)).await;
        let answer = editor.prompt(&session, "Yes");
        a_moment().await;
        backend.bring_back();
        match deleted {
            true => backend.remove_chat(&chat.id),
            false => assert!(chat.withdraw_question("q")),
        }
        let answer = editor.response(answer).await;
        let (code, message) = error(&answer);
        assert_eq!(code, -32603, "{answer}");
        assert_eq!(message.contains("not open any more"), !deleted, "{message}");
        editor.quiet().await;
        assert!(chat.commands(ANSWER).is_empty());
        assert_eq!(chat.commands("user_message").len(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn an_answer_that_was_not_sent_can_be_given_again() {
    let (mut editor, session, chat, id) = asked_in_text().await;
    let backend = editor.engine.backend.clone();
    backend.take_down(Outage::NotRunning);
    tokio::time::sleep(Duration::from_secs(60)).await;
    let first = editor.prompt(&session, "No");
    a_moment().await;
    editor.notify("$/cancel_request", json!({"requestId": first}));
    let answer = editor.response(first).await;
    assert_eq!(answer["result"]["stopReason"], "cancelled");
    let second = editor.prompt(&session, "Yes");
    backend.bring_back();
    let body = editor.command(&chat, ANSWER, 0).await;
    assert_eq!(body["response"]["answers"][0]["answer"], true);
    chat.complete(&id);
    let answer = editor.response(second).await;
    assert_eq!(answer["result"]["stopReason"], "end_turn");
    assert_eq!(chat.commands(ANSWER).len(), 1);
}

/// Nobody can take an answer any more.
#[tokio::test(start_paused = true)]
async fn the_dialogs_of_a_chat_that_was_deleted_elsewhere_are_closed() {
    let (mut editor, _, chat, prompt, _) = paused(&[("t1", "shell", "make", "ask")]).await;
    let request = editor.asked(PERMISSION).await;
    editor.engine.backend.remove_chat(&chat.id);
    chat.close(crate::backend::Closed::NotFound);
    editor.response(prompt).await;
    tokio::time::sleep(Duration::from_secs(60)).await;
    editor.quiet().await;
    assert!(withdrawn(&editor, &request), "the dialog stays open");
}

/// The next message finds it out before the chat's stream says so.
#[tokio::test(start_paused = true)]
async fn nothing_is_asked_for_a_chat_that_was_deleted_elsewhere() {
    let mut editor = Editor::start_with(FakeEngine::new(ROOT), air()).await;
    let answer = editor.call("session/new", new_session()).await;
    let session = answer["result"]["sessionId"].as_str().unwrap().to_owned();
    let chat = editor.engine.chat(0);
    ask_for_a_child(&chat);
    let form = editor.asked(FORM).await;
    let backend = editor.engine.backend.clone();
    backend.remove_chat(&chat.id);
    backend.route(Method::Post, "/chats/*/commands", |_| {
        Err(BackendError::NotSent("Refact is not running".into()))
    });
    let prompt = editor.prompt(&session, "Go on");
    assert!(editor.response(prompt).await["error"].is_object());
    tokio::time::sleep(Duration::from_secs(60)).await;
    editor.quiet().await;
    assert!(withdrawn(&editor, &form));
    let log = editor.log.iter();
    let forms = log.filter(|message| message["method"] == FORM).count();
    assert_eq!(forms, 1, "it is asked again");
}

/// The client builds its picture anew, and nobody else tells it what the chat waits for.
#[tokio::test(start_paused = true)]
async fn who_loads_an_open_session_again_sees_the_open_question() {
    let mut unseen = Vec::new();
    for child in [false, true] {
        let (mut editor, session, chat) = Editor::with_session().await;
        let prompt = editor.prompt(&session, "Do it");
        let id = editor.sent(&chat, 0).await;
        chat.save(&id);
        chat.call_tools(
            "a1",
            &[("q", if child { "wait" } else { "ask_questions" }, json!({}))],
        );
        if child {
            let question = json!([{"id": "make", "type": "single_select", "text": "Run make?",
                "options": ["approve", "reject"]}]);
            chat.ask("agent-approval:make", 42, question);
        } else {
            chat.wait_on(&id, Some("question"));
            let question = json!([{"id": "q1", "type": "yes_no", "text": "Ship it?"}]);
            chat.ask("q", 42, question);
        }
        editor.response(prompt).await;
        editor.quiet().await;
        let words = if child { "Run make?" } else { "Ship it?" };
        assert!(editor.text(0).contains(words));
        let from = editor.log.len();
        editor.call("session/load", existing(&session)).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
        editor.quiet().await;
        if !editor.text(from).contains(words) {
            unseen.push(words);
        }
    }
    assert!(unseen.is_empty(), "nobody says {unseen:?} again");
}

/// One word must not decide two of them, and none of them by accident.
#[tokio::test(start_paused = true)]
async fn approvals_for_two_children_are_asked_for_in_text_one_by_one() {
    let (mut editor, session, chat) = Editor::with_session().await;
    let prompt = editor.prompt(&session, "Do it");
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    chat.call_tools("a1", &[("w", "wait", json!({}))]);
    let ask = |child: &str| {
        let question = json!([{"id": child, "type": "single_select",
            "text": format!("Run {child}?"), "options": ["approve", "reject"]}]);
        chat.ask(&format!("agent-approval:{child}"), 42, question);
    };
    ask("make");
    ask("deploy");
    let from = editor.log.len();
    let answer = editor.response(prompt).await;
    assert_eq!(answer["result"]["stopReason"], "end_turn");
    let text = editor.text(from);
    assert!(
        text.contains("Run make?") && !text.contains("deploy"),
        "{text}"
    );

    let from = editor.log.len();
    let prompt = editor.prompt(&session, " Approve ");
    let body = editor.command(&chat, ANSWER, 0).await;
    assert_eq!(body["tool_call_id"], "agent-approval:make");
    assert_eq!(body["response"]["answers"][0]["answer"], "approve");
    // The turn still waits, now for the other.
    let answer = editor.response(prompt).await;
    assert_eq!(answer["result"]["stopReason"], "end_turn");
    assert!(editor.text(from).contains("Run deploy?"));

    editor.prompt(&session, "better not");
    let message = editor.sent(&chat, 1).await;
    chat.save(&message);
    editor.quiet().await;
    assert_eq!(chat.commands(ANSWER).len(), 1);
    let prompt = editor.prompt(&session, "Reject.");
    let body = editor.command(&chat, ANSWER, 1).await;
    assert_eq!(body["tool_call_id"], "agent-approval:deploy");
    assert_eq!(body["response"]["answers"][0]["answer"], "reject");
    chat.tool_result("w", "done");
    chat.complete(&id);
    let answer = editor.response(prompt).await;
    assert_eq!(answer["result"]["stopReason"], "end_turn");
}

/// The question outlives its turn, and so may the call that waited.
#[tokio::test(start_paused = true)]
async fn a_question_of_an_earlier_turn_does_not_end_the_next_prompt() {
    let (mut editor, session, chat) = Editor::with_session().await;
    let first = editor.prompt(&session, "Do it");
    let first_id = editor.sent(&chat, 0).await;
    chat.save(&first_id);
    let next = editor.prompt(&session, "And that");
    let next_id = editor.sent(&chat, 1).await;
    chat.call_tools("a1", &[("w", "wait", json!({}))]);
    let question = json!([{"id": "make", "type": "single_select", "text": "Run make?",
        "options": ["approve", "reject"]}]);
    chat.ask("agent-approval:make", 42, question);
    let answer = editor.response(first).await;
    assert_eq!(answer["result"]["stopReason"], "end_turn");
    chat.complete(&first_id);
    chat.save(&next_id);
    editor.quiet().await;
    assert!(editor.log.iter().all(|message| message["id"] != next));
    chat.complete(&next_id);
    let answer = editor.response(next).await;
    assert_eq!(answer["result"]["stopReason"], "end_turn");
}

/// The parent goes on while its child waits, and its prompt with it.
#[tokio::test(start_paused = true)]
async fn an_approval_for_a_child_does_not_end_a_turn_that_works() {
    let (mut editor, session, chat) = Editor::with_session().await;
    let prompt = editor.prompt(&session, "Do it");
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    let question = json!([{"id": "make", "type": "single_select", "text": "Run make?",
        "options": ["approve", "reject"]}]);
    chat.ask("agent-approval:make", 42, question);
    chat.run("generating");
    chat.call_tools("a1", &[("t1", "shell", json!({"command": "make"}))]);
    editor.quiet().await;
    assert!(editor.text(0).contains("Run make?"));
    assert!(editor.log.iter().all(|message| message["id"] != prompt));
    chat.tool_result("t1", "made");
    chat.complete(&id);
    let answer = editor.response(prompt).await;
    assert_eq!(answer["result"]["stopReason"], "end_turn");
    // The answer follows no turn, and is not given twice.
    let answered = editor.engine.backend.hold(Method::Post, COMMANDS);
    let prompt = editor.prompt(&session, "approve");
    editor.command(&chat, ANSWER, 0).await;
    editor.notify("$/cancel_request", json!({"requestId": prompt}));
    let answer = editor.response(prompt).await;
    assert_eq!(answer["result"]["stopReason"], "cancelled");
    answered.cancel();
    editor.quiet().await;
    assert_eq!(chat.commands(ANSWER).len(), 1);
}

/// Loses what the engine says to every command of this type. It gets them, and does as told only if
/// `obeys`.
fn lose_answers(editor: &Editor, kind: &'static str, obeys: impl Fn() + Send + Sync + 'static) {
    let backend = &editor.engine.backend;
    backend.route(Method::Post, COMMANDS, move |call| {
        if call.body.as_ref().unwrap()["type"] == kind {
            obeys();
            return Err(BackendError::OutcomeUnknown("the connection broke".into()));
        }
        reply(202, json!({"status": "accepted"}))
    });
}

#[tokio::test(start_paused = true)]
async fn an_answer_that_may_be_lost_waits_for_the_chat_to_tell() {
    let (mut editor, session, chat, _) = asked_in_text().await;
    lose_answers(&editor, ANSWER, || {});
    // The chat still asks: the answer decided nothing, and another one can.
    let from = editor.log.len();
    let prompt = editor.prompt(&session, "Yes");
    let answer = editor.response(prompt).await;
    assert!(error(&answer).1.contains("did not arrive"), "{answer}");
    editor.quiet().await;
    assert!(editor.text(from).contains("Ship it?"));

    // Refact is gone, and nobody can tell.
    let prompt = editor.prompt(&session, "Yes");
    editor.command(&chat, ANSWER, 1).await;
    editor.engine.backend.take_down(Outage::NotRunning);
    let answer = editor.response(prompt).await;
    let unsure = "did not confirm that it received this message";
    assert!(error(&answer).1.contains(unsure), "{answer}");
}

/// Two dialogs for one question would send two decisions about it.
#[tokio::test(start_paused = true)]
async fn a_decision_that_may_have_arrived_is_not_asked_for_again() {
    for arrived in [true, false] {
        let (mut editor, _, chat, _, _) = paused(&[("t1", "shell", "make", "ask")]).await;
        let request = editor.asked(PERMISSION).await;
        let decided = chat.clone();
        lose_answers(&editor, "tool_decisions", move || {
            // The client does not hear of it.
            decided.stale();
            if arrived {
                decided.unpause();
            }
        });
        editor.choose(&request, "allow_once");
        editor.command(&chat, "tool_decisions", 0).await;
        let from = editor.log.len();
        tokio::time::sleep(Duration::from_secs(25)).await;
        editor.quiet().await;
        let asks = |editor: &Editor| {
            let mut later = editor.log[from..].iter();
            later.any(|message| message["method"] == PERMISSION)
        };
        assert!(!asks(&editor), "nobody knows yet");
        chat.snapshot();
        editor.quiet().await;
        assert_eq!(asks(&editor), !arrived);
        assert_eq!(chat.commands("tool_decisions").len(), 1);
    }
}
