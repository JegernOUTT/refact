//! What starts Refact while it does not run, and what does not.

use tokio::time::{sleep, Instant};
use tokio_util::sync::CancellationToken;

use super::air::{air, of};
use super::*;
use crate::testing::{Outage, Start};

const LEASES: &str = "/chats/*/mcp-leases";

/// The turn of the prompt that the chat got as its message number `index`.
async fn finish(editor: &mut Editor, chat: &FakeChat, prompt: u64, index: usize) {
    let id = editor.sent(chat, index).await;
    chat.save(&id);
    chat.complete(&id);
    let answer = editor.response(prompt).await;
    assert_eq!(answer["result"]["stopReason"], "end_turn", "{answer}");
}

/// A session with one turn. Then somebody stops Refact.
async fn stopped() -> (Editor, String, FakeChat) {
    let (mut editor, session, chat) = Editor::with_session().await;
    let prompt = editor.prompt(&session, "One");
    finish(&mut editor, &chat, prompt, 0).await;
    editor.quiet().await;
    editor.engine.backend.allow_start(Start::AtOnce);
    editor.engine.backend.take_down(Outage::NotRunning);
    (editor, session, chat)
}

fn texts(chat: &FakeChat) -> Vec<Value> {
    let messages = chat.commands("user_message").into_iter();
    messages.map(|body| body["content"].clone()).collect()
}

fn with_server(session: &str, name: &str) -> Value {
    let mut request = existing(session);
    request["mcpServers"] = json!([{"name": name, "command": "/bin/true", "args": [], "env": []}]);
    request
}

#[tokio::test(start_paused = true)]
async fn a_prompt_starts_refact() {
    // At once, while the session looks for Refact, and when it has given up.
    for waited in [0, 1, 30, 32, 40, 600] {
        let (mut editor, session, chat) = stopped().await;
        let backend = editor.engine.backend.clone();
        sleep(Duration::from_secs(waited)).await;
        assert_eq!(backend.starts(), 0, "{waited}");
        let prompt = editor.prompt(&session, "Two");
        finish(&mut editor, &chat, prompt, 1).await;
        assert_eq!(texts(&chat), ["One", "Two"], "{waited}");
        assert_eq!(backend.starts(), 1, "{waited}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_answer_in_text_starts_refact() {
    for waited in [0, 32, 600] {
        let (mut editor, session, chat) = Editor::with_session().await;
        let backend = editor.engine.backend.clone();
        let prompt = editor.prompt(&session, "Ask me");
        let id = editor.sent(&chat, 0).await;
        chat.save(&id);
        chat.call_tools("a1", &[("q", "ask_questions", json!({}))]);
        chat.wait_on(&id, Some("question"));
        let question = json!([{"id": "q1", "type": "yes_no", "text": "Ship it?"}]);
        chat.ask("q", 42, question);
        editor.response(prompt).await;
        backend.allow_start(Start::AtOnce);
        backend.take_down(Outage::NotRunning);
        sleep(Duration::from_secs(waited)).await;

        let answer = editor.prompt(&session, "Yes");
        let sent = editor.command(&chat, "submit_question_response", 0).await;
        assert_eq!(sent["tool_call_id"], "q", "{waited}: {sent}");
        chat.wait_on(&id, None);
        chat.complete(&id);
        let answer = editor.response(answer).await;
        assert_eq!(
            answer["result"]["stopReason"], "end_turn",
            "{waited}: {answer}"
        );
        assert_eq!(backend.starts(), 1, "{waited}");
        assert_eq!(texts(&chat), ["Ask me"], "{waited}");
    }
}

#[tokio::test(start_paused = true)]
async fn whoever_opens_a_session_starts_refact() {
    for method in [
        "session/new",
        "session/resume",
        "session/load",
        "session/fork",
    ] {
        for (is_open, waited) in [(false, 0), (true, 0), (true, 32), (true, 600)] {
            let case = format!("{method}, open: {is_open}, after {waited} s");
            let (mut editor, session, _) = stopped().await;
            let backend = editor.engine.backend.clone();
            if !is_open {
                let close = json!({"sessionId": session});
                editor.call("session/close", close).await;
            }
            sleep(Duration::from_secs(waited)).await;
            assert_eq!(backend.starts(), 0, "{case}");
            let request = match method {
                "session/new" => new_session(),
                _ => existing(&session),
            };
            let before = Instant::now();
            let answer = editor.call(method, request).await;
            assert!(answer["result"].is_object(), "{case}: {answer}");
            assert!(before.elapsed() < Duration::from_secs(4), "{case}");
            assert_eq!(backend.starts(), 1, "{case}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn whoever_sets_up_a_provider_starts_refact() {
    let mut editor = Editor::start(json!({})).await;
    editor.engine.backend.allow_start(Start::AtOnce);
    editor.engine.backend.take_down(Outage::NotRunning);
    let setup = json!({"methodId": "refact-setup"});
    let answer = editor.call("authenticate", setup).await;
    assert_eq!(answer["result"], json!({}), "{answer}");
    assert_eq!(editor.engine.backend.starts(), 1);
}

/// Some clients do this after every start. Later the user asks for it, maybe because a login has
/// expired, which nobody sees from the list of models.
#[tokio::test(start_paused = true)]
async fn the_setup_opens_for_users_and_not_for_a_routine() {
    let setup = json!({"methodId": "refact-setup"});
    let mut editor = Editor::start(json!({})).await;
    for shown in [0, 1, 2] {
        let answer = editor.call("authenticate", setup.clone()).await;
        assert_eq!(answer["result"], json!({}), "{answer}");
        assert_eq!(editor.engine.backend.setups_shown(), shown);
    }

    let mut editor = Editor::start(json!({})).await;
    editor.call("session/list", json!({})).await;
    editor.call("authenticate", setup).await;
    assert_eq!(editor.engine.backend.setups_shown(), 1);
}

/// Otherwise nobody could stop Refact while an editor runs.
#[tokio::test(start_paused = true)]
async fn nothing_starts_refact_by_itself() {
    let (mut editor, session, chat) = Editor::with_session_and(air()).await;
    let answer = editor
        .call("session/resume", with_server(&session, "lent"))
        .await;
    assert!(answer["result"].is_object(), "{answer}");
    let subscribed = editor
        .call("_session/list/subscribe", json!({"cwd": ROOT}))
        .await;
    assert!(subscribed["result"].is_object(), "{subscribed}");
    let prompt = editor.prompt(&session, "Work");
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    editor.quiet().await;

    let backend = editor.engine.backend.clone();
    backend.allow_start(Start::AtOnce);
    backend.take_down(Outage::NotRunning);
    let answer = editor.response(prompt).await;
    let gone = "Refact is not running";
    let record = &of(&answer["result"])["sessionFailure"];
    let title = record["title"].as_str().unwrap_or_default();
    assert!(title.starts_with(gone), "{answer}");
    assert_eq!(record["actions"], json!([]), "Refact has the message");
    for request in [json!({}), json!({"cwd": ROOT})] {
        let answer = editor.call("session/list", request).await;
        assert!(error(&answer).1.contains(gone), "{answer}");
    }
    sleep(Duration::from_secs(600)).await;
    let close = json!({"sessionId": session});
    editor.call("session/close", close).await;
    editor.leave().await;
    assert_eq!(backend.starts(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_prompt_that_waits_for_the_start_says_so() {
    for waited in [0, 32, 600] {
        let (mut editor, session, chat) = stopped().await;
        let runs = CancellationToken::new();
        let backend = editor.engine.backend.clone();
        backend.allow_start(Start::When(runs.clone()));
        sleep(Duration::from_secs(waited)).await;
        let from = editor.log.len();
        let prompt = editor.prompt(&session, "Two");
        let before = Instant::now();
        editor.update("agent_message_chunk").await;
        let said_after = before.elapsed().as_secs();
        assert!((3..6).contains(&said_after), "{waited}: {said_after}");
        sleep(Duration::from_secs(20)).await;
        assert_eq!(texts(&chat), ["One"], "{waited}");
        runs.cancel();
        finish(&mut editor, &chat, prompt, 1).await;
        let said = editor.text(from);
        assert_eq!(said.trim(), "_Waiting for Refact to start_", "{waited}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_start_that_fails_ends_the_prompt_with_the_reason() {
    let (mut editor, session, chat) = stopped().await;
    let backend = editor.engine.backend.clone();
    let reason = "Refact could not be started: the disk is full";
    backend.allow_start(Start::Fails(reason));
    for (starts, waited) in [(1, 0), (2, 600)] {
        sleep(Duration::from_secs(waited)).await;
        let prompt = editor.prompt(&session, "Two");
        let answer = editor.response(prompt).await;
        assert_eq!(error(&answer), (-32603, reason), "{waited}");
        assert_eq!(backend.starts(), starts, "one attempt for each prompt");
    }
    let answer = editor.call("session/resume", existing(&session)).await;
    assert!(error(&answer).1.contains(reason), "{answer}");
    assert_eq!(texts(&chat), ["One"]);
}

/// Only the user takes back what the user decided.
#[tokio::test(start_paused = true)]
async fn a_project_that_the_user_stopped_stays_stopped() {
    let (mut editor, session, chat) = stopped().await;
    let backend = editor.engine.backend.clone();
    backend.take_down(Outage::ProjectStopped);
    let prompt = editor.prompt(&session, "Two");
    let answer = editor.response(prompt).await;
    assert!(
        error(&answer).1.contains("You stopped the project"),
        "{answer}"
    );
    for method in ["session/new", "session/resume", "session/fork"] {
        let request = match method {
            "session/new" => new_session(),
            _ => existing(&session),
        };
        let answer = editor.call(method, request).await;
        assert!(error(&answer).1.contains("stopped"), "{method}: {answer}");
    }
    assert_eq!(texts(&chat), ["One"]);
    assert_eq!(backend.starts(), 0);
}

/// Refact cannot take it before it runs.
#[tokio::test(start_paused = true)]
async fn what_is_lent_while_refact_starts_reaches_it() {
    for waited in [0, 600] {
        let (mut editor, session, chat) = stopped().await;
        let backend = editor.engine.backend.clone();
        let from = editor.log.len();
        let lent = |name: &str| {
            let calls = backend.calls_to(Method::Post, LEASES).into_iter();
            let mut lent = calls.filter_map(|call| call.body);
            lent.any(|body| body.to_string().contains(name))
        };
        for (round, name) in ["/skills/a", "docs"].into_iter().enumerate() {
            let runs = CancellationToken::new();
            backend.allow_start(Start::When(runs.clone()));
            backend.take_down(Outage::NotRunning);
            sleep(Duration::from_secs(waited)).await;
            if round == 0 {
                let prompt = json!({"sessionId": session, "prompt": [{"type": "text", "text": "Two"}],
                    "_meta": {"additionalRoots": [name]}});
                let prompt = editor.request("session/prompt", prompt);
                sleep(Duration::from_secs(1)).await;
                runs.cancel();
                editor.sent(&chat, 1).await;
                assert!(lent(name), "{waited}: the prompt came first");
                finish(&mut editor, &chat, prompt, 1).await;
            } else {
                let resumed = editor.request("session/resume", with_server(&session, name));
                sleep(Duration::from_secs(1)).await;
                runs.cancel();
                let answer = editor.response(resumed).await;
                assert!(answer["result"].is_object(), "{waited}: {answer}");
                editor.quiet().await;
                assert!(lent(name), "{waited}");
            }
        }
        assert_eq!(editor.text(from), "", "{waited}: nothing failed");
    }
}
