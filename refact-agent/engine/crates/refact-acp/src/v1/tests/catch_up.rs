//! An editor that comes back, to another run of the agent.

use std::fs;

use tokio::time::Instant;

use super::air::{air, another, of};
use super::*;
use crate::testing::engine::assignment;
use crate::testing::{reply, TempFolder, PROJECT};

const SAME: [&str; 0] = [];
const FENCE: &str = "_session/delivery_fence";

/// An engine for agents that keep their notes in the folder.
fn engine_with(folder: &TempFolder) -> FakeEngine {
    let engine = FakeEngine::new(ROOT);
    engine.backend.keep_state_in(&folder.0);
    engine
}

pub(super) async fn first_session(
    folder: &TempFolder,
    capabilities: Value,
) -> (Editor, String, FakeChat) {
    let mut editor = Editor::start_with(engine_with(folder), capabilities).await;
    let answer = editor.call("session/new", new_session()).await;
    let session = answer["result"]["sessionId"].as_str().unwrap().to_owned();
    let chat = editor.engine.chat(0);
    (editor, session, chat)
}

/// A prompt and its answer.
async fn turn(editor: &mut Editor, session: &str, chat: &FakeChat, text: &str) {
    let sent = chat.commands("user_message").len();
    let prompt = editor.prompt(session, text);
    let id = editor.sent(chat, sent).await;
    chat.save(&id);
    chat.answer(&format!("answer-{id}"), &format!("{text}!"));
    chat.complete(&id);
    let answer = editor.response(prompt).await;
    assert_eq!(answer["result"]["stopReason"], "end_turn");
    editor.quiet().await;
}

/// The engine can refuse, and then the chat goes on where the client left it.
#[tokio::test(start_paused = true)]
async fn who_could_not_delete_a_chat_hears_what_it_missed() {
    let folder = TempFolder::new();
    let (mut editor, session, chat) = first_session(&folder, air()).await;
    turn(&mut editor, &session, &chat, "One").await;
    let backend = editor.engine.backend.clone();
    backend.route(Method::Delete, "/trajectories/*", |_| {
        reply(409, json!({"error": "A child agent still asks"}))
    });
    let params = json!({"sessionId": session});
    let answer = editor.call("session/delete", params).await;
    assert!(answer["error"].is_object(), "{answer}");
    from_the_phone(&chat, "Two");
    let from = editor.log.len();
    let answer = editor.call("session/resume", existing(&session)).await;
    assert!(answer["result"].is_object(), "{answer}");
    editor.quiet().await;
    assert_eq!(told(&editor, from), ["user: Two", "agent: Two!"]);
}

/// Something that happens in Refact.
fn from_the_phone(chat: &FakeChat, text: &str) {
    let id = format!("phone-{text}");
    chat.add(json!({"message_id": id, "role": "user", "content": text}));
    chat.answer(&format!("{id}-answer"), &format!("{text}!"));
}

/// The conversation since `from` in the log.
fn told(editor: &Editor, from: usize) -> Vec<String> {
    let updates = editor.updates(from).into_iter();
    let shown = updates.filter_map(|(kind, update)| {
        let text = update["content"]["text"].as_str().unwrap_or_default();
        let text = text.trim();
        Some(match kind.as_str() {
            "user_message_chunk" => format!("user: {text}"),
            "agent_message_chunk" => format!("agent: {text}"),
            "tool_call" | "tool_call_update" => {
                let call = update["toolCallId"].as_str()?;
                format!("{kind}: {call} {}", update["status"].as_str()?)
            }
            _ => return None,
        })
    });
    shown.collect()
}

/// Resumes the session in a new connection, and returns what follows the response.
async fn back(engine: FakeEngine, capabilities: Value, session: &str) -> (Editor, Vec<String>) {
    let mut editor = Editor::start_with(engine, capabilities).await;
    let from = editor.log.len();
    let answer = editor.call("session/resume", existing(session)).await;
    assert!(answer["result"].is_object(), "{answer}");
    assert_eq!(
        editor.updates(from),
        [],
        "nothing comes before the response"
    );
    editor.quiet().await;
    let told = told(&editor, from);
    (editor, told)
}

/// The output and the end of the only command.
fn shown_by_terminal<'a>(updates: impl Iterator<Item = &'a Value>) -> Vec<String> {
    let shown = updates.filter_map(|update| {
        let meta = &update["_meta"];
        let output = meta["terminal_output_delta"]["data"].as_str();
        let exit = meta["terminal_exit"]["exit_code"].as_i64();
        output
            .map(str::to_owned)
            .or(exit.map(|code| format!("exit {code}")))
    });
    shown.collect()
}

fn notes(folder: &TempFolder) -> Vec<(PathBuf, String)> {
    let clients = fs::read_dir(folder.0.join("acp-seen"))
        .into_iter()
        .flatten();
    let files = clients.flat_map(|client| fs::read_dir(client.unwrap().path()).unwrap());
    files
        .map(|file| file.unwrap().path())
        .filter(|file| {
            file.extension()
                .is_some_and(|extension| extension == "json")
        })
        .map(|file| (file.clone(), fs::read_to_string(file).unwrap()))
        .collect()
}

/// Kills the agent as soon as a note says this: nothing it would still do counts. What is left is
/// the engine, and the notes as they were.
async fn killed(editor: &mut Editor, folder: &TempFolder, says: &str) -> (FakeEngine, TempFolder) {
    let left = TempFolder::new();
    let noted = async {
        loop {
            let notes = notes(folder);
            if notes.iter().any(|(_, note)| note.contains(says)) {
                return notes;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    let notes = tokio::time::timeout(PATIENCE, noted).await.expect("a note");
    for (file, note) in notes {
        let copy = left.0.join(file.strip_prefix(&folder.0).unwrap());
        fs::create_dir_all(copy.parent().unwrap()).unwrap();
        fs::write(copy, note).unwrap();
    }
    let engine = std::mem::replace(&mut editor.engine, FakeEngine::new(ROOT));
    engine.backend.keep_state_in(&left.0);
    (engine, left)
}

#[tokio::test(start_paused = true)]
async fn who_comes_back_hears_what_it_missed() {
    let folder = TempFolder::new();
    let (mut editor, session, chat) = first_session(&folder, json!({})).await;
    turn(&mut editor, &session, &chat, "One").await;
    let (editor, missed) = back(editor.leave().await, json!({}), &session).await;
    assert_eq!(missed, SAME);

    let engine = editor.leave().await;
    from_the_phone(&chat, "Two");
    let (mut editor, missed) = back(engine, json!({}), &session).await;
    assert_eq!(missed, ["user: Two", "agent: Two!"]);
    turn(&mut editor, &session, &chat, "Three").await;

    // The user writes at once: the missed part still comes before the answer.
    let engine = editor.leave().await;
    from_the_phone(&chat, "Four");
    let mut editor = Editor::start_with(engine, json!({})).await;
    let from = editor.log.len();
    editor.call("session/resume", existing(&session)).await;
    turn(&mut editor, &session, &chat, "Five").await;
    assert_eq!(
        told(&editor, from),
        ["user: Four", "agent: Four!", "agent: Five!"]
    );

    // The same within one connection.
    editor
        .call("session/close", json!({"sessionId": session}))
        .await;
    from_the_phone(&chat, "Six");
    let from = editor.log.len();
    let answer = editor.call("session/resume", existing(&session)).await;
    assert!(answer["result"].is_object(), "{answer}");
    editor.quiet().await;
    assert_eq!(told(&editor, from), ["user: Six", "agent: Six!"]);

    // Who asks for the whole conversation gets it.
    let engine = editor.leave().await;
    let mut editor = Editor::start_with(engine, json!({})).await;
    let from = editor.log.len();
    editor.call("session/load", existing(&session)).await;
    let all = told(&editor, from);
    assert_eq!(all.len(), 12, "{all:?}");
    assert_eq!(all[..3], ["user: One", "agent: One!", "user: Two"]);
}

/// A session with one turn, and with another one that the editor missed.
async fn behind(folder: &TempFolder) -> (Editor, String, FakeChat) {
    let (mut editor, session, chat) = first_session(folder, json!({})).await;
    turn(&mut editor, &session, &chat, "One").await;
    let engine = editor.leave().await;
    from_the_phone(&chat, "Two");
    (Editor::start_with(engine, json!({})).await, session, chat)
}

/// The chat counts it as told, but the editor waits for the whole conversation and never gets it.
#[tokio::test(start_paused = true)]
async fn what_happens_during_a_load_that_never_ends_is_missed() {
    let folder = TempFolder::new();
    let (mut editor, session, chat) = first_session(&folder, json!({})).await;
    turn(&mut editor, &session, &chat, "One").await;
    let leases = "/chats/*/mcp-leases";
    editor.engine.backend.hold(Method::Post, leases);
    let mut request = existing(&session);
    request["mcpServers"] =
        json!([{"name": "slow", "command": "/bin/true", "args": [], "env": []}]);
    editor.request("session/load", request);
    editor
        .engine
        .backend
        .wait_for_call(Method::Post, leases, 0)
        .await;
    from_the_phone(&chat, "Two");
    editor.quiet().await;
    let (_editor, missed) = back(editor.leave().await, json!({}), &session).await;
    assert_eq!(missed, ["user: Two", "agent: Two!"]);
}

/// JetBrains Air loses what comes right after the response.
#[tokio::test(start_paused = true)]
async fn nothing_follows_the_response_until_the_editor_listens() {
    let folder = TempFolder::new();
    let (mut editor, session, chat) = behind(&folder).await;
    for (method, request) in [
        ("session/resume", existing(&session)),
        ("session/load", existing(&session)),
        ("session/fork", existing(&session)),
        ("session/new", new_session()),
    ] {
        let from = editor.log.len();
        let answer = editor.call(method, request).await;
        assert!(answer["result"].is_object(), "{answer}");
        let answered = Instant::now();
        let update = editor.next().await;
        assert_eq!(update["method"], "session/update", "{method}: {update}");
        assert!(answered.elapsed() >= Duration::from_secs(1), "{method}");
        editor.quiet().await;
        if method == "session/resume" {
            assert_eq!(told(&editor, from), ["user: Two", "agent: Two!"]);
        }
    }

    // What happens in the meantime comes after what was missed.
    editor
        .call("session/close", json!({"sessionId": session}))
        .await;
    from_the_phone(&chat, "Three");
    editor.call("session/resume", existing(&session)).await;
    let from = editor.log.len();
    from_the_phone(&chat, "Four");
    a_moment().await;
    from_the_phone(&chat, "Five");
    editor.quiet().await;
    let expected = ["Three", "Four", "Five"];
    let expected = expected.map(|text| [format!("user: {text}"), format!("agent: {text}!")]);
    assert_eq!(told(&editor, from), expected.concat());
}

#[tokio::test(start_paused = true)]
async fn who_writes_is_listening() {
    let folder = TempFolder::new();
    let (mut editor, session, chat) = behind(&folder).await;
    let from = editor.log.len();
    editor.call("session/resume", existing(&session)).await;
    let answered = Instant::now();
    editor.prompt(&session, "Three");
    editor.sent(&chat, 1).await;
    assert!(answered.elapsed() < Duration::from_millis(100));
    editor.quiet().await;
    assert_eq!(told(&editor, from), ["user: Two", "agent: Two!"]);
}

#[tokio::test(start_paused = true)]
async fn who_does_not_stay_to_listen_has_still_missed_it() {
    let folder = TempFolder::new();
    let (mut editor, session, chat) = behind(&folder).await;
    // The connection ends.
    editor.call("session/resume", existing(&session)).await;
    let mut editor = Editor::start_with(editor.leave().await, json!({})).await;
    // The session is closed, perhaps while the editor waits for all of it.
    let from = editor.log.len();
    editor
        .engine
        .backend
        .hold(Method::Post, "/chats/*/mcp-leases");
    let mut slow = existing(&session);
    slow["mcpServers"] = json!([{"name": "slow", "command": "/bin/true", "args": [], "env": []}]);
    for load in [None, Some(slow)] {
        editor.call("session/resume", existing(&session)).await;
        if let Some(load) = load {
            editor.request("session/load", load);
            a_moment().await;
        }
        editor
            .call("session/close", json!({"sessionId": session}))
            .await;
        assert_eq!(told(&editor, from), SAME);
    }
    editor.call("session/resume", existing(&session)).await;
    editor.quiet().await;
    assert_eq!(told(&editor, from), ["user: Two", "agent: Two!"]);

    // The editor wants to hear everything instead, and hears it once.
    let engine = editor.leave().await;
    from_the_phone(&chat, "Three");
    let mut editor = Editor::start_with(engine, json!({})).await;
    let from = editor.log.len();
    editor.call("session/resume", existing(&session)).await;
    editor.call("session/load", existing(&session)).await;
    editor.quiet().await;
    let all = ["One", "Two", "Three"];
    let all = all.map(|text| [format!("user: {text}"), format!("agent: {text}!")]);
    assert_eq!(told(&editor, from), all.concat());
}

/// Of a long chat the engine sends only the end, and the rest has to be read.
#[tokio::test(start_paused = true)]
async fn a_load_that_fails_does_not_silence_a_session_that_was_resumed() {
    let folder = TempFolder::new();
    for client in ["test-editor", "another"] {
        let (mut editor, session, chat) = first_session(&folder, json!({})).await;
        editor.engine.send_at_once(4);
        turn(&mut editor, &session, &chat, "Zero").await;
        turn(&mut editor, &session, &chat, "One").await;
        let engine = editor.leave().await;
        from_the_phone(&chat, "Two");
        let mut editor = Editor::start_as(client, engine, json!({})).await;
        let backend = editor.engine.backend.clone();
        let from = editor.log.len();
        editor.call("session/resume", existing(&session)).await;
        backend.route(Method::Get, "/chats/*/history", |_| {
            reply(500, json!({"error": "the disk is full"}))
        });
        let reading = backend.hold(Method::Get, "/chats/*/history");
        let load = editor.request("session/load", existing(&session));
        a_moment().await;
        from_the_phone(&chat, "Three");
        a_moment().await;
        reading.cancel();
        let answer = editor.response(load).await;
        assert!(error(&answer).1.contains("the disk is full"), "{answer}");
        turn(&mut editor, &session, &chat, "Four").await;
        let missed = ["user: Two", "agent: Two!"];
        let missed = missed.iter().filter(|_| client == "test-editor");
        let later = ["user: Three", "agent: Three!", "agent: Four!"];
        let expected: Vec<_> = missed.chain(&later).copied().collect();
        assert_eq!(told(&editor, from), expected, "{client}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_agent_that_was_killed_left_its_notes() {
    // Right after the prompt was sent.
    let folder = TempFolder::new();
    let (mut editor, session, chat) = first_session(&folder, json!({})).await;
    let start = tokio::time::Instant::now();
    editor.prompt(&session, "Write");
    let id = editor.sent(&chat, 0).await;
    let (engine, _left) = killed(&mut editor, &folder, &format!("\"prompts\":[\"{id}\"]")).await;
    assert!(start.elapsed() < Duration::from_millis(500), "at once");
    chat.save(&id);
    chat.answer("a1", "Once upon a time");
    let (_editor, missed) = back(engine, json!({}), &session).await;
    assert_eq!(missed, ["agent: Once upon a time"], "the prompt is its own");

    // In the middle of an answer.
    let folder = TempFolder::new();
    let (mut editor, session, chat) = first_session(&folder, json!({})).await;
    editor.prompt(&session, "Write");
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    chat.write("a1", "Once ");
    let (engine, _left) = killed(&mut editor, &folder, "\"bytes\":5").await;
    chat.answer("a1", "Once upon a time");
    chat.complete(&id);
    let (_editor, missed) = back(engine, json!({}), &session).await;
    assert_eq!(missed, ["agent: upon a time"]);
}

#[tokio::test(start_paused = true)]
async fn what_happens_after_the_editor_left_is_missed() {
    let folder = TempFolder::new();
    let (mut editor, session, chat) = first_session(&folder, json!({})).await;
    chat.stop_slowly();
    editor.prompt(&session, "Write");
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    chat.write("a1", "Once ");
    editor.quiet().await;
    // The agent stops the turn, and is still there when the last words arrive.
    let backend = editor.engine.backend.clone();
    let leaving = tokio::spawn(editor.leave());
    backend.wait_for_call(Method::Delete, STOPS, 0).await;
    chat.answer("a1", "Once upon a time");
    tokio::time::sleep(Duration::from_millis(100)).await;
    chat.finish(&id, json!({"kind": "cancelled"}));
    let (_editor, missed) = back(leaving.await.unwrap(), json!({}), &session).await;
    assert_eq!(missed, ["agent: upon a time"]);
}

#[tokio::test(start_paused = true)]
async fn what_cannot_be_told_is_said() {
    let folder = TempFolder::new();
    let (mut editor, session, chat) = first_session(&folder, json!({})).await;
    turn(&mut editor, &session, &chat, "One").await;
    turn(&mut editor, &session, &chat, "Two").await;
    let engine = editor.leave().await;
    chat.cut(2);
    from_the_phone(&chat, "Three");
    let (editor, missed) = back(engine, json!({}), &session).await;
    let notice = format!(
        "agent: _Some of what happened in this chat cannot be shown here_ \
         [Open the chat in Refact](http://127.0.0.1:1/p/{PROJECT}/?chat={})",
        chat.id
    );
    assert_eq!(missed, [&notice, "user: Three", "agent: Three!"]);

    // A message that cannot be read keeps nobody from the chat, and the rest is told.
    let engine = editor.leave().await;
    chat.add(
        json!({"message_id": "big", "role": "plain_text", "content": "",
        "deferred_history_row": true}),
    );
    from_the_phone(&chat, "Four");
    let rows = "/chats/*/history/message";
    let broken = |_: &_| reply(500, json!({"detail": "broken"}));
    engine.backend.route(Method::Get, rows, broken);
    let (editor, missed) = back(engine, json!({}), &session).await;
    assert_eq!(editor.engine.backend.calls_to(Method::Get, rows).len(), 1);
    assert_eq!(missed, [&notice, "user: Four", "agent: Four!"]);
    let (_editor, missed) = back(editor.leave().await, json!({}), &session).await;
    assert_eq!(missed, SAME, "it is said once");
}

#[tokio::test(start_paused = true)]
async fn only_used_sessions_leave_a_note() {
    let folder = TempFolder::new();
    let (mut editor, session, chat) = first_session(&folder, json!({})).await;
    let unused = editor.call("session/new", new_session()).await;
    assert!(unused["result"]["sessionId"].is_string(), "{unused}");
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(notes(&folder), []);
    turn(&mut editor, &session, &chat, "One").await;
    let engine = editor.leave().await;
    let left = notes(&folder);
    assert_eq!(left.len(), 1, "{left:?}");
    assert!(left[0].1.contains(&session));
    assert!(!left[0].1.contains("One"), "no content: {left:?}");

    let (mut editor, _) = back(engine, json!({}), &session).await;
    editor
        .call("session/delete", json!({"sessionId": session}))
        .await;
    assert_eq!(notes(&folder), []);
    editor.leave().await;
    assert_eq!(notes(&folder), []);
}

#[tokio::test(start_paused = true)]
async fn an_approval_is_asked_for_again() {
    let folder = TempFolder::new();
    let (mut editor, session, chat) = first_session(&folder, json!({})).await;
    turn(&mut editor, &session, &chat, "One").await;
    chat.call_tools("a2", &[("t1", "shell", json!({"command": "make"}))]);
    chat.pause("p1", &[("t1", "shell", "make", "ask")]);
    let permission = "session/request_permission";
    editor.asked(permission).await;
    let (mut editor, missed) = back(editor.leave().await, json!({}), &session).await;
    assert_eq!(missed, ["tool_call_update: t1 pending"]);
    let asked = |message: &&Value| message["method"] == permission;
    let request = editor.log.iter().find(asked).cloned().unwrap();
    assert_eq!(request["params"]["toolCall"]["title"], "make");
    editor.choose(&request, "allow_once");
    let decision = editor.command(&chat, "tool_decisions", 0).await;
    assert_eq!(decision["expected_pause_id"], "p1");
    // What the question said leaves the call.
    let update = editor.update("tool_call_update").await;
    assert_eq!(update["content"], json!([]));
    chat.tool_result("t1", "done");
    let ended = editor.update("tool_call_update").await;
    assert_eq!(ended["status"], "completed");
}

#[tokio::test(start_paused = true)]
async fn a_child_that_ended_meanwhile_says_its_last_words_first() {
    let agent = |id: &str, parent: &str, status: &str, seq: u64| {
        json!({"agentId": format!("bg-{id}"), "parentChatId": parent, "childChatId": id,
            "kind": "subagent", "status": status, "title": "Look", "changeSeq": seq})
    };
    let task = || vec![assignment("c1", "Look")];
    for (capabilities, expected) in [
        (
            air(),
            // In sessions of their own, which begin at the beginning.
            vec![
                "chat: spawned",
                "child: Done",
                "chat: completed",
                "child: spawned",
                "inner: Looking",
                "inner: Found",
                "child: completed",
            ],
        ),
        (
            another(),
            vec![
                "chat: running",
                "child: Done",
                "child: running",
                "chat: idle",
                "inner: Found",
                "child: idle",
            ],
        ),
    ] {
        let folder = TempFolder::new();
        let (mut editor, session, chat) = first_session(&folder, capabilities.clone()).await;
        turn(&mut editor, &session, &chat, "One").await;
        // A child agent with a child of its own.
        let child = editor.engine.add_chat("child", task());
        let inner = editor.engine.add_chat("inner", task());
        child.run("generating");
        inner.run("generating");
        inner.answer("i2", "Looking");
        chat.set_agents(vec![agent("child", &chat.id, "running", 1)]);
        child.set_agents(vec![agent("inner", "child", "running", 1)]);
        editor.quiet().await;
        // The editor leaves before it hears that the outer one has ended, because the agent waits
        // for the last words.
        chat.set_agents(vec![agent("child", &chat.id, "completed", 2)]);
        editor.quiet().await;
        let engine = editor.leave().await;
        inner.answer("i3", "Found");
        inner.run("completed");
        child.set_agents(vec![agent("inner", "child", "completed", 2)]);
        child.answer("c2", "Done");
        child.run("completed");

        let (editor, _) = back(engine, capabilities, &session).await;
        let shown = editor.log.iter().filter_map(|message| {
            let params = &message["params"];
            let owner = match params["sessionId"].as_str()?.split(['~', '.']).next()? {
                "child" => "child",
                "inner" => "inner",
                _ => "chat",
            };
            let update = &params["update"];
            let shown = match update["sessionUpdate"].as_str()? {
                "subagent_spawned" => "spawned",
                "subagent_state_update" => update["state"].as_str()?,
                "subagent_update" => update["state"]["state"].as_str()?,
                "agent_message_chunk" => update["content"]["text"].as_str()?,
                _ => return None,
            };
            Some(format!("{owner}: {shown}"))
        });
        assert_eq!(shown.collect::<Vec<_>>(), expected);
        // From now on their end is known.
        let (editor, _) = back(editor.leave().await, air(), &session).await;
        let log = json!(editor.log).to_string();
        assert!(!log.contains("child") && !log.contains("inner"), "{log}");
    }
}

/// The client left before it heard a word of the child.
#[tokio::test(start_paused = true)]
async fn a_child_that_was_only_announced_says_everything_to_who_comes_back() {
    for (capabilities, expected) in [
        (air(), ["spawned", "Found", "completed"]),
        (another(), ["running", "Found", "idle"]),
    ] {
        let folder = TempFolder::new();
        let (mut editor, session, chat) = first_session(&folder, capabilities).await;
        turn(&mut editor, &session, &chat, "One").await;
        let agent = |status: &str, seq: u64| {
            json!({"agentId": "bg-1", "parentChatId": chat.id, "childChatId": "child",
                "kind": "subagent", "status": status, "title": "Look", "changeSeq": seq})
        };
        chat.set_agents(vec![agent("running", 1)]);
        editor.quiet().await;
        editor
            .call("session/close", json!({"sessionId": session}))
            .await;
        let child = editor
            .engine
            .add_chat("child", vec![assignment("c1", "Look")]);
        child.answer("c2", "Found");
        child.run("completed");
        chat.set_agents(vec![agent("completed", 2)]);
        let from = editor.log.len();
        editor.call("session/resume", existing(&session)).await;
        editor.quiet().await;
        let told = editor.log[from..].iter().filter_map(|message| {
            let update = &message["params"]["update"];
            match update["sessionUpdate"].as_str()? {
                "subagent_spawned" => Some("spawned"),
                "subagent_state_update" => update["state"].as_str(),
                "subagent_update" => update["state"]["state"].as_str(),
                "agent_message_chunk" => update["content"]["text"].as_str(),
                _ => None,
            }
        });
        assert_eq!(told.collect::<Vec<_>>(), expected);
    }
}

async fn ide(engine: FakeEngine, product: &str, version: &str) -> Editor {
    let mut editor = Editor::connect(engine);
    let info = json!({"name": format!("air-plugin:{product}"), "version": version,
        "title": format!("JetBrains {version}")});
    let hello = json!({"protocolVersion": 1, "clientCapabilities": {}, "clientInfo": info});
    editor.call("initialize", hello).await;
    editor
}

/// The title of a JetBrains IDE names its version, and its name the product.
#[tokio::test(start_paused = true)]
async fn an_updated_editor_is_the_same_client() {
    let folder = TempFolder::new();
    let mut editor = ide(engine_with(&folder), "pycharm", "2026.3").await;
    let answer = editor.call("session/new", new_session()).await;
    let session = answer["result"]["sessionId"].as_str().unwrap().to_owned();
    let chat = editor.engine.chat(0);
    turn(&mut editor, &session, &chat, "One").await;
    let mut engine = editor.leave().await;
    from_the_phone(&chat, "Two");
    for (product, version, missed) in [
        // It was never here.
        ("idea", "2026.3", vec![]),
        ("pycharm", "2026.3.1", vec!["user: Two", "agent: Two!"]),
    ] {
        let mut editor = ide(engine, product, version).await;
        let from = editor.log.len();
        editor.call("session/resume", existing(&session)).await;
        editor.quiet().await;
        assert_eq!(told(&editor, from), missed, "{product} {version}");
        engine = editor.leave().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_goal_that_was_cleared_meanwhile_does_not_stay() {
    let folder = TempFolder::new();
    let (mut editor, session, chat) = first_session(&folder, air()).await;
    turn(&mut editor, &session, &chat, "One").await;
    chat.set_goal(
        json!({"content": "Ship it", "active": true, "status": "active",
        "tasks": [{"id": "1", "content": "Build", "status": "in_progress"}]}),
    );
    editor.quiet().await;
    let engine = editor.leave().await;
    chat.set_goal(Value::Null);
    let (editor, _) = back(engine, air(), &session).await;
    let updates = editor.updates(0);
    let goals = updates
        .iter()
        .filter_map(|(_, update)| of(update).get("goal"));
    assert_eq!(goals.collect::<Vec<_>>(), [&Value::Null]);
    let plans = updates.iter().filter(|(kind, _)| kind == "plan_update");
    let plans: Vec<_> = plans
        .map(|(_, update)| &update["plan"]["entries"])
        .collect();
    assert_eq!(plans, [&json!([])]);
}

/// It is kept back, because the end of the prompt will tell it.
#[tokio::test(start_paused = true)]
async fn a_failure_that_was_not_told_yet_is_not_noted_as_seen() {
    let folder = TempFolder::new();
    let (mut editor, session, chat) = first_session(&folder, json!({})).await;
    turn(&mut editor, &session, &chat, "One").await;
    editor.prompt(&session, "Two");
    let id = editor.sent(&chat, 1).await;
    chat.save(&id);
    chat.add(
        json!({"message_id": "e1", "role": "error", "content": "The model is gone",
        "error_info": {"category": "ProviderServerError", "title": "No answer"}}),
    );
    editor.quiet().await;
    assert_eq!(editor.text(0), "One!", "nothing of it was told");
    let (engine, _left) = killed(&mut editor, &folder, &id).await;
    chat.finish(&id, json!({"kind": "failed", "message": "No answer"}));
    let (_, missed) = back(engine, json!({}), &session).await;
    assert!(
        json!(missed).to_string().contains("No answer"),
        "{missed:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_failure_that_ended_a_prompt_was_not_missed() {
    for capabilities in [json!({}), air()] {
        let folder = TempFolder::new();
        let (mut editor, session, chat) = first_session(&folder, capabilities.clone()).await;
        turn(&mut editor, &session, &chat, "One").await;
        let prompt = editor.prompt(&session, "Two");
        let id = editor.sent(&chat, 1).await;
        chat.save(&id);
        tokio::time::sleep(Duration::from_secs(20)).await;
        chat.add(
            json!({"message_id": "e1", "role": "error", "content": "The model is gone",
            "error_info": {"category": "ProviderTransient", "title": "No answer"}}),
        );
        chat.finish(&id, json!({"kind": "failed", "message": "No answer"}));
        editor.response(prompt).await;
        tokio::time::sleep(PATIENCE).await;
        let (engine, _left) = killed(&mut editor, &folder, &id).await;
        let (_, missed) = back(engine, capabilities, &session).await;
        assert_eq!(missed, SAME);
    }
}

/// The user closes a tab while a turn runs, and opens it again before the turn has stopped.
#[tokio::test(start_paused = true)]
async fn a_session_that_still_closes_is_not_opened_beside_it() {
    let folder = TempFolder::new();
    let (mut editor, session, chat) = first_session(&folder, json!({})).await;
    chat.stop_slowly();
    editor.prompt(&session, "Write");
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    chat.write("a1", "One ");
    editor.quiet().await;
    editor.request("session/close", json!({"sessionId": session}));
    a_moment().await;
    editor.request("session/resume", existing(&session));
    tokio::time::sleep(Duration::from_millis(1500)).await;
    chat.write("a1", "two");
    a_moment().await;
    chat.finish(&id, json!({"kind": "cancelled"}));
    editor.quiet().await;
    assert_eq!(editor.text(0), "One two");
}

/// The child goes on when the user closes the tab of its parent, and so does its session.
#[tokio::test(start_paused = true)]
async fn a_child_repeats_nothing_when_its_parent_is_opened_again() {
    for (capabilities, expected) in [
        (
            air(),
            vec!["spawned", "Looking", "Found", "Done", "completed"],
        ),
        (
            another(),
            vec![
                "running", "Looking", "running", "Found", "running", "Done", "idle",
            ],
        ),
    ] {
        let folder = TempFolder::new();
        let (mut editor, session, chat) = first_session(&folder, capabilities).await;
        turn(&mut editor, &session, &chat, "One").await;
        let named = json!({"sessionId": session});
        let agent = |status: &str, seq: u64| {
            json!({"agentId": "bg-1", "parentChatId": chat.id, "childChatId": "child",
                "kind": "subagent", "status": status, "title": "Look", "changeSeq": seq})
        };
        let task = json!({"message_id": "c1", "role": "user", "content": "Look"});
        let child = editor.engine.add_chat("child", vec![task]);
        child.run("generating");
        child.answer("c2", "Looking");
        chat.set_agents(vec![agent("running", 1)]);
        editor.quiet().await;

        editor.call("session/close", named.clone()).await;
        child.answer("c3", "Found");
        editor.call("session/resume", existing(&session)).await;
        editor.quiet().await;
        let mut sessions: Vec<_> = editor
            .log
            .iter()
            .filter_map(|message| message["params"]["sessionId"].as_str())
            .filter(|session| session.starts_with("child"))
            .map(str::to_owned)
            .collect();
        sessions.dedup();
        assert_eq!(sessions.len(), 1, "{sessions:?}");
        editor.notify("session/cancel", json!({"sessionId": sessions[0]}));
        let backend = editor.engine.backend.clone();
        let cancel = "/background-agents/*/cancel";
        backend.wait_for_call(Method::Post, cancel, 0).await;

        editor.call("session/close", named).await;
        child.answer("c4", "Done");
        child.run("completed");
        chat.set_agents(vec![agent("completed", 2)]);
        editor.call("session/resume", existing(&session)).await;
        editor.quiet().await;
        let told = editor.log.iter().filter_map(|message| {
            let params = &message["params"];
            let update = &params["update"];
            match update["sessionUpdate"].as_str()? {
                "subagent_spawned" => Some("spawned"),
                "subagent_state_update" => update["state"].as_str(),
                "subagent_update" => update["state"]["state"].as_str(),
                "agent_message_chunk" if params["sessionId"] == *sessions[0] => {
                    update["content"]["text"].as_str()
                }
                _ => None,
            }
        });
        assert_eq!(told.collect::<Vec<_>>(), expected);
    }
}

/// A child that works for long writes more than the engine sends at once. Its chat is not read page by
/// page, so the client has to hear at least that something is missing.
#[tokio::test(start_paused = true)]
async fn who_misses_words_of_a_long_child_is_told_so() {
    let mut silent = Vec::new();
    for (client, capabilities) in [("Air", air()), ("another", another())] {
        let folder = TempFolder::new();
        let (mut editor, session, chat) = first_session(&folder, capabilities.clone()).await;
        turn(&mut editor, &session, &chat, "One").await;
        let task = vec![assignment("c1", "Look")];
        let child = editor.engine.add_chat("child", task);
        child.run("generating");
        chat.set_agents(vec![
            json!({"agentId": "bg-1", "parentChatId": chat.id, "childChatId": "child",
            "kind": "subagent", "status": "running", "title": "Look", "changeSeq": 1}),
        ]);
        child.answer("c2", "Looking");
        editor.quiet().await;
        let engine = editor.leave().await;
        engine.send_at_once(4);
        for step in 0..9 {
            child.answer(&format!("s{step}"), &format!("Step {step}."));
        }
        let (mut editor, _) = back(engine, capabilities, &session).await;
        child.answer("c3", "Found");
        editor.quiet().await;
        let log = json!(editor.log).to_string();
        assert!(log.contains("Found"), "{log}");
        let missed: Vec<_> = (0..9)
            .map(|step| format!("Step {step}."))
            .filter(|step| !log.contains(step))
            .collect();
        if !missed.is_empty() && !log.contains("cannot be shown here") {
            silent.push((client, missed));
            continue;
        }
        let notices = |editor: &Editor| {
            let told = editor.log.iter().map(|line| &line["params"]);
            let told = told.filter(|told| told.to_string().contains("cannot be shown here"));
            let sessions = told.map(|told| told["sessionId"].as_str().unwrap_or_default());
            let sessions: Vec<_> = sessions.collect();
            assert!(sessions.iter().all(|session| session.starts_with("child")));
            sessions.len()
        };
        assert_eq!(notices(&editor), 1);
        // The same for as long as the client stays.
        child.stale();
        for step in 9..18 {
            child.answer(&format!("s{step}"), &format!("Step {step}."));
        }
        for _ in 0..2 {
            child.snapshot();
            editor.quiet().await;
            assert_eq!(notices(&editor), 2);
        }
    }
    assert!(
        silent.is_empty(),
        "nobody says what is missing: {silent:#?}"
    );
}

#[tokio::test(start_paused = true)]
async fn the_fence_comes_after_what_was_missed() {
    let folder = TempFolder::new();
    let (mut editor, session, chat) = first_session(&folder, air()).await;
    turn(&mut editor, &session, &chat, "One").await;
    let engine = editor.leave().await;
    from_the_phone(&chat, "Two");
    let mut editor = Editor::start_with(engine, air()).await;
    editor.call("session/resume", existing(&session)).await;
    let (from, before) = (editor.log.len(), Instant::now());
    let fence = json!({"sessionId": session});
    let answer = editor.call(FENCE, fence).await;
    assert_eq!(answer["result"], json!({}));
    assert_eq!(told(&editor, from), ["user: Two", "agent: Two!"]);
    assert!(before.elapsed() < Duration::from_millis(100));
}

/// Closing the session leaves the agents alone. Of a command that has not ended, only the note says
/// which process it has.
#[tokio::test(start_paused = true)]
async fn a_command_of_a_child_agent_goes_on_for_who_comes_back() {
    let folder = TempFolder::new();
    let (mut editor, session, chat) = first_session(&folder, another()).await;
    turn(&mut editor, &session, &chat, "One").await;
    let child = editor
        .engine
        .add_chat("child", vec![assignment("c1", "Look")]);
    chat.set_agents(vec![
        json!({"agentId": "bg-1", "parentChatId": chat.id, "childChatId": "child",
        "kind": "subagent", "status": "running", "title": "Look", "changeSeq": 1}),
    ]);
    editor.quiet().await;
    child.call_tools("c2", &[("t1", "shell", json!({"command": "make"}))]);
    child.run("executing_tools");
    child.start_process("p1", "t1", "Build", "foreground");
    child.print("p1", "one\n");
    editor.quiet().await;
    let engine = editor.leave().await;
    child.print("p1", "two\n");
    let (mut editor, _) = back(engine, another(), &session).await;
    child.print("p1", "three\n");
    child.end_process("p1", "exited", Some(3));
    editor.quiet().await;
    let own = editor
        .log
        .iter()
        .map(|message| &message["params"]["update"]);
    let own = own.filter(|update| update["toolCallId"] == "t1");
    assert_eq!(shown_by_terminal(own), ["two\n", "three\n", "exit 3"]);
}

/// Its process is named only in a page of the older history.
#[tokio::test(start_paused = true)]
async fn an_old_command_ends_for_who_loads_the_session() {
    let engine = FakeEngine::new(ROOT);
    engine.send_at_once(2);
    let chat = engine.add_chat("long", vec![]);
    chat.run_in_background("p1", "t1", "Serve", "npm run dev");
    chat.print("p1", "ready\n");
    from_the_phone(&chat, "Thanks");
    let mut editor = Editor::start_with(engine, another()).await;
    let session = chat.session().to_string();
    editor.call("session/load", existing(&session)).await;
    chat.end_process("p1", "exited", Some(3));
    editor.quiet().await;
    let updates = editor
        .log
        .iter()
        .map(|message| &message["params"]["update"]);
    assert_eq!(shown_by_terminal(updates), ["ready\n", "exit 3"]);
}

/// A goal goes on when the editor quits. The engine announces an answer before it asks the model,
/// so there is often one without a word yet.
#[tokio::test(start_paused = true)]
async fn an_answer_that_had_only_begun_is_missed() {
    let folder = TempFolder::new();
    let (mut editor, session, chat) = first_session(&folder, json!({})).await;
    turn(&mut editor, &session, &chat, "One").await;
    chat.set_goal(json!({"content": "Ship it", "active": true, "status": "active"}));
    chat.run("generating");
    chat.event(json!({"type": "stream_started", "message_id": "a2"}));
    editor.quiet().await;
    let engine = editor.leave().await;
    chat.answer("a2", "Shipped");
    chat.run("idle");
    let (_editor, missed) = back(engine, json!({}), &session).await;
    assert_eq!(missed, ["agent: Shipped"]);
}

/// Closing stops the turn, so there is no answer.
#[tokio::test(start_paused = true)]
async fn who_leaves_before_the_first_word_has_missed_nothing() {
    let folder = TempFolder::new();
    let (mut editor, session, chat) = first_session(&folder, json!({})).await;
    turn(&mut editor, &session, &chat, "One").await;
    editor.prompt(&session, "Two");
    let id = editor.sent(&chat, 1).await;
    chat.save(&id);
    chat.event(json!({"type": "stream_started", "message_id": "a2"}));
    editor.quiet().await;
    let (_editor, missed) = back(editor.leave().await, json!({}), &session).await;
    assert_eq!(missed, SAME);
}
