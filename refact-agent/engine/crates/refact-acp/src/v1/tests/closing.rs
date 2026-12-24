//! Sessions that end while something still happens in them.

use tokio::time::Instant;

use super::*;
use crate::backend::Closed;
use crate::testing::TempFolder;

const LEASES: &str = "/chats/*/mcp-leases";
const RELEASES: &str = "/chats/*/mcp-leases/*/release";

/// What an engine that does not answer may cost: it is asked to stop the turn, then to take back what
/// was lent.
const DEAD_ENGINE: Duration = Duration::from_secs(11);

fn with_server(mut request: Value) -> Value {
    request["mcpServers"] =
        json!([{"name": "docs", "command": "/bin/true", "args": [], "env": []}]);
    request
}

/// A turn that stops when the test says so, in a session that was lent a server.
async fn at_work(engine: FakeEngine) -> (Editor, String, FakeChat, String) {
    let mut editor = Editor::start_with(engine, json!({})).await;
    let answer = editor.call("session/new", with_server(new_session())).await;
    let session = answer["result"]["sessionId"].as_str().unwrap().to_owned();
    let chat = editor.engine.chat(0);
    chat.stop_slowly();
    let id = prompted(&mut editor, &session, &chat, 0).await;
    (editor, session, chat, id)
}

async fn prompted(editor: &mut Editor, session: &str, chat: &FakeChat, index: usize) -> String {
    editor.prompt(session, "Work");
    let id = editor.sent(chat, index).await;
    chat.save(&id);
    chat.write(&format!("a{index}"), "One ");
    editor.quiet().await;
    id
}

fn close(editor: &mut Editor, session: &str) -> u64 {
    editor.request("session/close", json!({"sessionId": session}))
}

fn answer_to(log: &[Value], request: u64) -> Option<Value> {
    let mut answers = log.iter().filter(|line| line.get("method").is_none());
    answers.find(|line| line["id"] == request).cloned()
}

/// The answers, in whatever order they come.
async fn answers<const N: usize>(editor: &mut Editor, requests: [u64; N]) -> [Value; N] {
    let is_open = |log: &[Value]| requests.iter().any(|id| answer_to(log, *id).is_none());
    while is_open(&editor.log) {
        editor.next().await;
    }
    requests.map(|id| answer_to(&editor.log, id).unwrap())
}

/// The process ends with the connection, and nobody stops the turn after that.
#[tokio::test(start_paused = true)]
async fn an_editor_that_quits_while_a_session_closes_leaves_nothing_running() {
    let (mut editor, session, chat, id) = at_work(FakeEngine::new(ROOT)).await;
    close(&mut editor, &session);
    let stops = async {
        a_moment().await;
        chat.finish(&id, json!({"kind": "cancelled"}));
    };
    let (engine, ()) = tokio::join!(editor.leave(), stops);
    assert!(!chat.is_open(&id), "the turn goes on");
    assert_eq!(engine.backend.calls_to(Method::Delete, STOPS).len(), 1);
    assert_eq!(engine.backend.calls_to(Method::Post, RELEASES).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn closing_twice_waits_for_the_same_end() {
    let (mut editor, session, chat, id) = at_work(FakeEngine::new(ROOT)).await;
    let closes = [close(&mut editor, &session), close(&mut editor, &session)];
    let prompt = editor.prompt(&session, "More");
    let answer = editor.response(prompt).await;
    assert_eq!(error(&answer).0, -32002, "{answer}");
    editor.quiet().await;
    let early = closes.map(|close| answer_to(&editor.log, close));
    assert_eq!(early, [None, None], "the turn has not stopped yet");

    chat.finish(&id, json!({"kind": "cancelled"}));
    for answer in answers(&mut editor, closes).await {
        assert_eq!(answer["result"], json!({}), "{answer}");
    }
    let backend = &editor.engine.backend;
    assert_eq!(backend.calls_to(Method::Delete, STOPS).len(), 1);
    assert_eq!(backend.calls_to(Method::Post, RELEASES).len(), 1);
    // Nothing is left to wait for.
    let again = close(&mut editor, &session);
    assert_eq!(editor.response(again).await["result"], json!({}));
}

#[tokio::test(start_paused = true)]
async fn a_session_that_is_closed_while_it_opens_does_not_stay_open() {
    for (moment, server_starts, chat_comes) in [
        // In one breath.
        (false, true, true),
        (true, false, true),
        (true, true, false),
    ] {
        let case = format!("{moment} {server_starts} {chat_comes}");
        let folder = TempFolder::new();
        let engine = FakeEngine::new(ROOT);
        engine.backend.keep_state_in(&folder.0);
        let question = json!({"message_id": "u1", "role": "user", "content": "Hi"});
        let chat = engine.add_chat("old", vec![question]);
        let session = chat.session().to_string();
        let mut editor = Editor::start_with(engine, json!({})).await;
        let backend = editor.engine.backend.clone();
        let started = (!server_starts).then(|| backend.hold(Method::Post, LEASES));
        if !chat_comes {
            chat.close(Closed::NotFound);
        }
        let opening = editor.request("session/resume", with_server(existing(&session)));
        if moment {
            a_moment().await;
        }
        let closing = close(&mut editor, &session);
        let [opened, closed] = answers(&mut editor, [opening, closing]).await;
        assert_eq!(error(&opened).0, -32800, "{case}: {opened}");
        assert_eq!(closed["result"], json!({}), "{case}: {closed}");
        editor.quiet().await;
        assert_eq!(backend.subscribers(&chat.topic()), 0, "{case}");
        let prompt = editor.prompt(&session, "Hi");
        let answer = editor.response(prompt).await;
        assert_eq!(error(&answer).0, -32002, "{case}: {answer}");

        if let Some(started) = started {
            started.cancel();
        }
        chat.snapshot();
        let answer = editor.call("session/resume", existing(&session)).await;
        assert!(answer["result"].is_object(), "{case}: {answer}");
        editor.quiet().await;
        assert_eq!(backend.subscribers(&chat.topic()), 1, "{case}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_dead_engine_does_not_hold_up_an_editor_for_long() {
    let (mut editor, session, chat, _) = at_work(FakeEngine::new(ROOT)).await;
    editor.engine.backend.hold(Method::Delete, STOPS);
    editor.engine.backend.hold(Method::Post, RELEASES);
    let before = Instant::now();
    let closing = close(&mut editor, &session);
    let opening = editor.request("session/resume", with_server(existing(&session)));
    let [closed, opened] = answers(&mut editor, [closing, opening]).await;
    assert!(before.elapsed() < DEAD_ENGINE, "{:?}", before.elapsed());
    assert_eq!(closed["result"], json!({}), "{closed}");
    assert!(opened["result"].is_object(), "{opened}");

    prompted(&mut editor, &session, &chat, 1).await;
    let before = Instant::now();
    close(&mut editor, &session);
    editor.leave().await;
    assert!(before.elapsed() < DEAD_ENGINE, "{:?}", before.elapsed());
}

/// The editor does not wait until the first session has taken back what it was lent.
#[tokio::test(start_paused = true)]
async fn an_opening_that_failed_can_be_tried_again_at_once() {
    let engine = FakeEngine::new(ROOT);
    let question = json!({"message_id": "u1", "role": "user", "content": "Hi"});
    let chat = engine.add_chat("old", vec![question]);
    let session = chat.session().to_string();
    let mut editor = Editor::start_with(engine, json!({})).await;
    editor.engine.backend.hold(Method::Post, RELEASES);
    chat.close(Closed::NotFound);
    let answer = editor
        .call("session/load", with_server(existing(&session)))
        .await;
    let (code, message) = error(&answer);
    assert_eq!(code, -32603, "{answer}");
    assert!(message.contains("did not send the chat"), "{message}");
    chat.snapshot();
    let answer = editor.call("session/load", existing(&session)).await;
    assert!(answer["result"].is_object(), "{answer}");
    assert_eq!(editor.engine.backend.subscribers(&chat.topic()), 1);
}

/// Nobody waits for the clean-up then.
#[tokio::test(start_paused = true)]
async fn the_sessions_of_an_agent_that_is_dropped_end_too() {
    let (editor, _, chat, _) = at_work(FakeEngine::new(ROOT)).await;
    editor.served.abort();
    tokio::time::sleep(DEAD_ENGINE).await;
    let backend = &editor.engine.backend;
    assert_eq!(backend.calls_to(Method::Delete, STOPS).len(), 1);
    assert_eq!(backend.calls_to(Method::Post, RELEASES).len(), 1);
    assert_eq!(backend.subscribers(&chat.topic()), 0);
}

/// It was told to a connection that nobody reads any more.
#[tokio::test(start_paused = true)]
async fn what_a_closing_session_says_after_the_editor_left_is_missed() {
    let folder = TempFolder::new();
    let engine = FakeEngine::new(ROOT);
    engine.backend.keep_state_in(&folder.0);
    let (mut editor, session, chat, id) = at_work(engine).await;
    assert_eq!(editor.text(0), "One ");
    close(&mut editor, &session);
    let goes_on = async {
        a_moment().await;
        chat.write("a0", "two");
        a_moment().await;
        chat.answer("a0", "One two");
        chat.finish(&id, json!({"kind": "cancelled"}));
    };
    let (engine, ()) = tokio::join!(editor.leave(), goes_on);
    let mut editor = Editor::start_with(engine, json!({})).await;
    editor.call("session/resume", existing(&session)).await;
    editor.quiet().await;
    assert_eq!(editor.text(0), "two");
}
