use super::air::air;
use super::*;
use crate::backend::BackendError;
use crate::testing::{reply, Outage, PROJECT};
use tokio::time::Instant;

fn stop_reason(answer: &Value) -> &str {
    answer["result"]["stopReason"]
        .as_str()
        .unwrap_or_else(|| panic!("no stop reason: {answer}"))
}

/// The prompts that the client's cancels named, in order.
fn stopped(editor: &Editor) -> Vec<String> {
    let calls = editor.engine.backend.calls_to(Method::Delete, STOPS);
    calls
        .into_iter()
        .map(|call| {
            assert_eq!(call.query, [("scope".to_owned(), "prompt".to_owned())]);
            call.path.rsplit('/').next().unwrap().to_owned()
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn a_prompt_is_sent_once_and_ends_after_its_updates() {
    let (mut editor, session, chat) = Editor::with_session().await;
    let from = editor.log.len();
    let prompt = json!({"sessionId": session, "prompt": [
        {"type": "text", "text": "Hi"},
        {"type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo="},
    ]});
    let prompt = editor.request("session/prompt", prompt);
    let id = editor.sent(&chat, 0).await;
    let body = &chat.commands("user_message")[0];
    assert_eq!(body["client_message_id"], id);
    assert_eq!(body["priority"], false);
    assert_eq!(body["content"][0], json!({"type": "text", "text": "Hi"}));
    assert_eq!(
        body["content"][1]["image_url"]["url"],
        "data:image/png;base64,iVBORw0KGgo="
    );

    chat.save(&id);
    chat.write("a1", "Hel");
    chat.write("a1", "lo");
    chat.answer("a1", "Hello!");
    chat.complete(&id);
    let answer = editor.response(prompt).await;
    assert_eq!(stop_reason(&answer), "end_turn");
    // The editor shows its own prompt already.
    let kinds: Vec<_> = editor
        .updates(from)
        .into_iter()
        .map(|(kind, _)| kind)
        .collect();
    assert!(
        !kinds.contains(&"user_message_chunk".to_owned()),
        "{kinds:?}"
    );
    assert_eq!(editor.text(from), "Hello!");

    let from = editor.log.len();
    editor.quiet().await;
    assert_eq!(editor.text(from), "");
    assert_eq!(chat.commands("user_message").len(), 1);
}

#[tokio::test(start_paused = true)]
async fn idle_between_tools_and_the_next_answer_is_not_the_end() {
    let (mut editor, session, chat) = Editor::with_session().await;
    let prompt = editor.prompt(&session, "Look");
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    let from = editor.log.len();
    for step in ["1", "2"] {
        let call = format!("t{step}");
        chat.call_tools(&format!("a{step}"), &[(&call, "tree", json!({}))]);
        chat.run("executing_tools");
        chat.tool_result(&call, "src");
        chat.run("idle");
        editor.quiet().await;
        chat.run("generating");
    }
    chat.answer("a3", "Done");
    chat.run("completed");
    editor.quiet().await;
    assert!(editor.log.iter().all(|message| message["id"] != prompt));
    chat.complete(&id);
    assert_eq!(stop_reason(&editor.response(prompt).await), "end_turn");
    let kinds: Vec<_> = editor
        .updates(from)
        .into_iter()
        .filter(|(kind, _)| kind.starts_with("tool_call") || kind == "agent_message_chunk")
        .map(|(kind, update)| (kind, update["status"].as_str().unwrap_or("").to_owned()))
        .collect();
    let first = kinds.iter().filter(|(kind, _)| kind == "tool_call").count();
    let completed = kinds
        .iter()
        .filter(|(_, status)| status == "completed")
        .count();
    assert_eq!((first, completed), (2, 2), "{kinds:?}");
    assert_eq!(kinds.last().unwrap().0, "agent_message_chunk");
}

#[tokio::test(start_paused = true)]
async fn every_outcome_is_told_as_it_is() {
    let (mut editor, session, chat) = Editor::with_session().await;
    let outcomes = [
        (
            json!({"kind": "completed", "continuation": "goal"}),
            Ok("end_turn"),
        ),
        (json!({"kind": "declined"}), Ok("end_turn")),
        (json!({"kind": "max_tokens"}), Ok("max_tokens")),
        (json!({"kind": "refused"}), Ok("refusal")),
        // Somebody pressed Stop in the web UI.
        (json!({"kind": "cancelled"}), Ok("cancelled")),
        (
            json!({"kind": "failed", "message": "Out of credits"}),
            Err("Out of credits"),
        ),
        (
            json!({"kind": "not_started"}),
            Err("nothing reached the model"),
        ),
        (json!({"kind": "unknown"}), Err("cannot tell")),
        (json!({"kind": "something new"}), Err("cannot tell")),
    ];
    for (index, (outcome, expected)) in outcomes.into_iter().enumerate() {
        let prompt = editor.prompt(&session, "Go");
        let id = editor.sent(&chat, index).await;
        chat.save(&id);
        chat.finish(&id, outcome.clone());
        let answer = editor.response(prompt).await;
        match expected {
            Ok(reason) => assert_eq!(stop_reason(&answer), reason, "{outcome}"),
            Err(text) => {
                let (code, message) = error(&answer);
                assert_eq!(code, -32603, "{outcome}");
                assert!(message.contains(text), "{outcome}: {message}");
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_refused_prompt_is_an_error() {
    let (mut editor, session, chat) = Editor::with_session().await;
    editor.engine.backend.route(Method::Post, COMMANDS, |_| {
        reply(429, json!({"error": "The queue is full"}))
    });
    let prompt = editor.prompt(&session, "Hi");
    let answer = editor.response(prompt).await;
    assert_eq!(error(&answer), (-32603, "The queue is full"));
    assert_eq!(chat.commands("user_message").len(), 1);

    let empty = json!({"sessionId": session, "prompt": [{"type": "text", "text": "  "}]});
    let answer = editor.call("session/prompt", empty).await;
    assert_eq!(error(&answer).0, -32602);
    let audio = json!({"sessionId": session, "prompt": [{"type": "audio", "mimeType": "audio/wav", "data": ""}]});
    let answer = editor.call("session/prompt", audio).await;
    assert_eq!(error(&answer).0, -32602);
}

/// The engine gets the message, and its answer is lost.
fn lose_the_answer(editor: &Editor) {
    editor.engine.backend.route(Method::Post, COMMANDS, |_| {
        Err(BackendError::OutcomeUnknown("the connection broke".into()))
    });
}

#[tokio::test(start_paused = true)]
async fn a_prompt_without_an_answer_is_looked_for_and_never_repeated() {
    let (mut editor, session, chat) = Editor::with_session().await;
    lose_the_answer(&editor);
    let found = editor.prompt(&session, "Hi");
    let id = editor.sent(&chat, 0).await;
    editor.quiet().await;
    // It had arrived.
    chat.event(json!({"type": "send_event", "topic": "chat.submission", "incarnation": "1",
        "send_seq": 1, "event": {"kind": "submission_saved", "request_id": id, "message_id": "u1"}}));
    tokio::time::sleep(Duration::from_secs(60)).await;
    chat.event(
        json!({"type": "send_event", "topic": "chat.submission", "incarnation": "1",
        "send_seq": 2, "event": {"kind": "submission_finished", "request_id": id,
        "outcome": {"kind": "completed"}}}),
    );
    assert_eq!(stop_reason(&editor.response(found).await), "end_turn");

    let lost = editor.prompt(&session, "Hi again");
    let answer = editor.response(lost).await;
    let (code, message) = error(&answer);
    assert_eq!(code, -32603);
    assert!(
        message.contains("Look at the chat before you send it again"),
        "{message}"
    );
    assert_eq!(chat.commands("user_message").len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_message_sent_meanwhile_ends_with_the_turn_it_joins() {
    let (mut editor, session, chat) = Editor::with_session().await;
    let first = editor.prompt(&session, "Do it");
    let first_id = editor.sent(&chat, 0).await;
    chat.save(&first_id);
    let second = editor.prompt(&session, "But carefully");
    let second_id = editor.sent(&chat, 1).await;
    chat.save(&second_id);
    editor.quiet().await;
    assert!(editor
        .log
        .iter()
        .all(|m| m["id"] != first && m["id"] != second));
    chat.complete(&second_id);
    chat.complete(&first_id);
    editor.quiet().await;
    for prompt in [first, second] {
        let answer = editor.log.iter().find(|message| message["id"] == prompt);
        assert_eq!(stop_reason(answer.unwrap()), "end_turn");
    }
}

#[tokio::test(start_paused = true)]
async fn cancelling_ends_a_prompt_when_the_engine_stopped() {
    let (mut editor, session, chat) = Editor::with_session().await;
    chat.stop_slowly();
    let prompt = editor.prompt(&session, "Write");
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    chat.write("a1", "Once");
    editor.notify("session/cancel", json!({"sessionId": session}));
    editor.quiet().await;
    assert_eq!(stopped(&editor), [id.as_str()]);
    assert!(editor.log.iter().all(|message| message["id"] != prompt));
    let from = editor.log.len();
    chat.write("a1", " upon");
    chat.finish(&id, json!({"kind": "cancelled"}));
    assert_eq!(stop_reason(&editor.response(prompt).await), "cancelled");
    assert_eq!(editor.text(from), " upon");
    editor.quiet().await;
    assert_eq!(editor.text(from), " upon");
}

#[tokio::test(start_paused = true)]
async fn cancelling_takes_a_queued_prompt_back() {
    let (mut editor, session, chat) = Editor::with_session().await;
    let first = editor.prompt(&session, "One");
    let first_id = editor.sent(&chat, 0).await;
    chat.save(&first_id);
    let second = editor.prompt(&session, "Two");
    let second_id = editor.sent(&chat, 1).await;
    editor.quiet().await;
    editor.notify("session/cancel", json!({"sessionId": session}));
    editor.quiet().await;
    for prompt in [first, second] {
        let answer = editor.log.iter().find(|message| message["id"] == prompt);
        assert_eq!(stop_reason(answer.unwrap()), "cancelled");
    }
    // The later one first, so that it does not start when the other ends.
    assert_eq!(stopped(&editor), [second_id, first_id]);
}

#[tokio::test(start_paused = true)]
async fn cancelling_right_after_sending_is_not_lost() {
    let (mut editor, session, chat) = Editor::with_session().await;
    let released = editor.engine.backend.hold(Method::Post, COMMANDS);
    let prompt = editor.prompt(&session, "Hi");
    editor.notify("session/cancel", json!({"sessionId": session}));
    editor.quiet().await;
    assert!(stopped(&editor).is_empty());
    released.cancel();
    assert_eq!(stop_reason(&editor.response(prompt).await), "cancelled");
    let id = chat.prompt(0).request_id;
    assert_eq!(stopped(&editor), [id.as_str()]);
    assert!(!chat.is_open(&id));
}

#[tokio::test(start_paused = true)]
async fn a_cancel_that_comes_too_late_changes_nothing() {
    let (mut editor, session, chat) = Editor::with_session().await;
    let prompt = editor.prompt(&session, "Hi");
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    // The engine finishes while the cancel is on its way.
    let released = editor.engine.backend.hold(Method::Delete, STOPS);
    editor.notify("session/cancel", json!({"sessionId": session}));
    editor
        .engine
        .backend
        .wait_for_call(Method::Delete, STOPS, 0)
        .await;
    chat.answer("a1", "Done");
    chat.complete(&id);
    released.cancel();
    let from = editor.log.len();
    assert_eq!(stop_reason(&editor.response(prompt).await), "end_turn");
    assert_eq!(editor.text(from), "Done");

    // It does not reach the next prompt either.
    let next = editor.prompt(&session, "More");
    let id = editor.sent(&chat, 1).await;
    chat.save(&id);
    editor.quiet().await;
    chat.complete(&id);
    assert_eq!(stop_reason(&editor.response(next).await), "end_turn");
    assert_eq!(stopped(&editor).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn cancelling_a_request_spares_the_other_prompt() {
    let (mut editor, session, chat) = Editor::with_session().await;
    let first = editor.prompt(&session, "One");
    let first_id = editor.sent(&chat, 0).await;
    chat.save(&first_id);
    let second = editor.prompt(&session, "Two");
    let second_id = editor.sent(&chat, 1).await;
    editor.notify("$/cancel_request", json!({"requestId": second}));
    assert_eq!(stop_reason(&editor.response(second).await), "cancelled");
    editor.quiet().await;
    assert_eq!(stopped(&editor), [second_id]);
    assert!(chat.is_open(&first_id));
    chat.complete(&first_id);
    assert_eq!(stop_reason(&editor.response(first).await), "end_turn");
}

#[tokio::test(start_paused = true)]
async fn an_unconfirmed_stop_is_an_error() {
    let (mut editor, session, chat) = Editor::with_session().await;
    chat.stop_slowly();
    let prompt = editor.prompt(&session, "Hi");
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    editor.notify("session/cancel", json!({"sessionId": session}));
    let answer = editor.response(prompt).await;
    assert!(
        error(&answer).1.contains("did not confirm that it stopped"),
        "{answer}"
    );
}

const LEASES: &str = "/chats/*/mcp-leases";

fn slow_server() -> Value {
    json!({"name": "slow", "command": "/bin/true", "args": [], "env": []})
}

/// While an open session is opened again its commands wait, and all of them get their answer.
#[tokio::test(start_paused = true)]
async fn a_cancel_ends_only_what_waits_for_it() {
    for by_request in [false, true] {
        let (mut editor, session, chat) = Editor::with_session_and(air()).await;
        let opened = editor.engine.backend.hold(Method::Post, LEASES);
        let mut again = existing(&session);
        again["mcpServers"] = json!([slow_server()]);
        let again = editor.request("session/resume", again);
        a_moment().await;
        let first = editor.prompt(&session, "First");
        let second = editor.prompt(&session, "Second");
        let words = json!([{"type": "text", "text": "Steer"}]);
        let steering = json!({"sessionId": session, "prompt": words});
        let steering = editor.request("_session/steering", steering);
        let option = json!({"sessionId": session, "configId": "model", "value": "demo/small"});
        let option = editor.request("session/set_config_option", option);
        let goal = json!({"sessionId": session, "action": "set", "objective": "Ship it"});
        let goal = editor.request("_session/goal", goal);
        a_moment().await;
        match by_request {
            true => editor.notify("$/cancel_request", json!({"requestId": second})),
            false => editor.notify("session/cancel", json!({"sessionId": session})),
        }
        a_moment().await;
        let is_answered = |editor: &Editor, request: u64| {
            let mut log = editor.log.iter();
            log.any(|line| line["id"] == request && line.get("method").is_none())
        };
        assert_eq!(stop_reason(&editor.response(second).await), "cancelled");
        assert!(!is_answered(&editor, again));
        opened.cancel();
        editor.response(again).await;
        editor.quiet().await;
        let sent = chat.commands("user_message");
        let sent: Vec<_> = sent.iter().map(|body| body["content"].clone()).collect();
        assert!(is_answered(&editor, option));
        for (request, text) in [(first, "First"), (steering, "Steer")] {
            assert_eq!(sent.contains(&json!(text)), by_request, "{text}");
            // The first prompt works, unless it was cancelled.
            let ends = !by_request || request == steering;
            assert_eq!(is_answered(&editor, request), ends, "{text}");
        }
        assert!(is_answered(&editor, goal));
        assert_eq!(chat.commands("set_goal").len(), usize::from(by_request));
    }
}

/// Without a prompt of its own a cancel would stop what others do.
#[tokio::test(start_paused = true)]
async fn a_prompt_cancelled_before_its_session_is_open_leaves_the_others_alone() {
    let engine = FakeEngine::new(ROOT);
    let chat = engine.add_chat(
        "old",
        vec![json!({"message_id": "u1", "role": "user", "content": "Hi"})],
    );
    chat.run("generating");
    let mut editor = Editor::start_with(engine, json!({})).await;
    let session = chat.session().to_string();
    let opened = editor.engine.backend.hold(Method::Post, LEASES);
    let mut load = existing(&session);
    load["mcpServers"] = json!([slow_server()]);
    let load = editor.request("session/load", load);
    a_moment().await;
    let prompt = editor.prompt(&session, "Hello");
    editor.notify("session/cancel", json!({"sessionId": session}));
    assert_eq!(stop_reason(&editor.response(prompt).await), "cancelled");
    opened.cancel();
    editor.response(load).await;
    editor.quiet().await;
    assert!(chat.commands("user_message").is_empty());
    assert!(chat.commands("abort").is_empty());
}

/// The one that waits first, or the engine starts it. And a request to stop is not taken back.
#[tokio::test(start_paused = true)]
async fn an_engine_that_does_not_answer_delays_a_stop_for_a_limited_time() {
    for goal in [false, true] {
        let (mut editor, session, chat) = Editor::with_session().await;
        if goal {
            chat.set_goal(json!({"content": "Ship it", "active": true, "status": "active"}));
        }
        let first = editor.prompt(&session, "One");
        let first_id = editor.sent(&chat, 0).await;
        chat.save(&first_id);
        let second = editor.prompt(&session, "Two");
        let second_id = editor.sent(&chat, 1).await;
        editor.quiet().await;
        let backend = editor.engine.backend.clone();
        let late = second_id.clone();
        let silent = backend.hold_if(Method::Delete, STOPS, move |call| {
            call.path.ends_with(&late)
        });
        let since = Instant::now();
        editor.notify("session/cancel", json!({"sessionId": session}));
        assert_eq!(stop_reason(&editor.response(first).await), "cancelled");
        assert_eq!(since.elapsed().as_secs(), 5);
        assert_eq!(stopped(&editor), [second_id.clone(), first_id]);
        a_moment().await;
        assert_eq!(chat.commands("abort").len(), usize::from(goal));
        // A stop of the whole chat takes what waits, too.
        assert_eq!(chat.is_open(&second_id), !goal);
        silent.cancel();
        assert_eq!(stop_reason(&editor.response(second).await), "cancelled");
        assert!(!chat.is_open(&second_id));
    }
}

#[tokio::test(start_paused = true)]
async fn closing_stops_a_goal_only_with_an_own_prompt() {
    for own in [false, true] {
        let (mut editor, session, chat) = Editor::with_session().await;
        chat.set_goal(json!({"content": "Ship it", "active": true, "status": "active"}));
        chat.run("generating");
        if own {
            editor.prompt(&session, "Hurry");
            let id = editor.sent(&chat, 0).await;
            chat.save(&id);
        }
        editor.quiet().await;
        let close = json!({"sessionId": session});
        assert_eq!(
            editor.call("session/close", close).await["result"],
            json!({})
        );
        assert_eq!(chat.commands("abort").len(), usize::from(own));
        assert_eq!(chat.is_busy(), !own);
    }
}

/// A stop of the whole chat would give it up.
#[tokio::test(start_paused = true)]
async fn what_another_client_has_in_the_queue_survives_the_stop_of_a_prompt() {
    let cases = ["session/cancel", "session/close"].map(|method| [(method, true), (method, false)]);
    for (method, is_saved) in cases.into_iter().flatten() {
        let (mut editor, session, chat) = Editor::with_session().await;
        chat.set_goal(json!({"content": "Ship it", "active": true, "status": "active"}));
        // For agents, which goes on until the message is saved.
        chat.run("waiting_user_input");
        let prompt = editor.prompt(&session, "Hi");
        let id = editor.sent(&chat, 0).await;
        match is_saved {
            true => chat.save(&id),
            false => chat.take(&id),
        }
        chat.admit("other");
        editor.quiet().await;
        let params = json!({"sessionId": session});
        match method {
            "session/cancel" => editor.notify(method, params),
            _ => _ = editor.request(method, params),
        }
        let case = format!("{method}, saved: {is_saved}");
        let response = editor.response(prompt).await;
        assert_eq!(stop_reason(&response), "cancelled", "{case}");
        editor.quiet().await;
        assert_eq!(stopped(&editor), [id], "{case}");
        assert!(chat.commands("abort").is_empty(), "{case}");
        assert!(chat.is_open("other"), "{case}");
    }
}

/// No prompt ends a turn of the goal's own. Stop has to end it whoever waits for its end, and closing
/// the session must not.
#[tokio::test(start_paused = true)]
async fn a_turn_of_the_goal_ends_with_stop_and_not_with_the_session() {
    let cases = (0..16).map(|bits| [1, 2, 4, 8].map(|bit| bits & bit != 0));
    for [is_stop, compacts, own, others] in cases {
        let case = format!("stop: {is_stop}, compacts: {compacts}, own: {own}, others: {others}");
        let (mut editor, session, chat) = Editor::with_session().await;
        chat.set_goal(json!({"content": "Ship it", "active": true, "status": "active"}));
        match compacts {
            // The chat is idle meanwhile (`context_rebuild.rs`).
            true => chat.compaction_phase("running"),
            false => chat.run("executing_tools"),
        }
        if others {
            chat.admit("other");
        }
        let prompt = own.then(|| editor.prompt(&session, "Hi"));
        if own {
            editor.sent(&chat, 0).await;
        }
        editor.quiet().await;
        let params = json!({"sessionId": session});
        match is_stop {
            true => editor.notify("session/cancel", params),
            false => _ = editor.request("session/close", params),
        }
        if let Some(prompt) = prompt {
            let response = editor.response(prompt).await;
            assert_eq!(stop_reason(&response), "cancelled", "{case}");
        }
        editor.quiet().await;
        assert_eq!(chat.commands("abort").len(), usize::from(is_stop), "{case}");
        assert_eq!(chat.is_open("other"), others && !is_stop, "{case}");
    }
}

#[tokio::test(start_paused = true)]
async fn cancel_stops_what_others_started_only_without_an_own_prompt() {
    let (mut editor, session, chat) = Editor::with_session().await;
    editor.notify("session/cancel", json!({"sessionId": session}));
    editor.quiet().await;
    assert!(chat.commands("abort").is_empty());
    chat.run("generating");
    editor.quiet().await;
    editor.notify("session/cancel", json!({"sessionId": session}));
    editor.quiet().await;
    assert_eq!(chat.commands("abort").len(), 1);
    assert!(stopped(&editor).is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_restarted_engine_does_not_count_as_success() {
    let (mut editor, session, chat) = Editor::with_session().await;
    let prompt = editor.prompt(&session, "Hi");
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    chat.write("a1", "Half an ans");
    chat.restart();
    let answer = editor.response(prompt).await;
    let (code, message) = error(&answer);
    assert_eq!(code, -32603);
    assert!(
        message.contains("cannot tell how far it got with this message"),
        "{message}"
    );

    let next = editor.prompt(&session, "Go on");
    let id = editor.sent(&chat, 1).await;
    chat.save(&id);
    chat.complete(&id);
    assert_eq!(stop_reason(&editor.response(next).await), "end_turn");
    assert_eq!(chat.commands("user_message").len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_gap_in_the_stream_ends_nothing() {
    let (mut editor, session, chat) = Editor::with_session().await;
    let prompt = editor.prompt(&session, "Hi");
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    chat.write("a1", "One, ");
    editor.quiet().await;
    chat.stale();
    tokio::time::sleep(Duration::from_secs(600)).await;
    editor.quiet().await;
    assert!(editor.log.iter().all(|message| message["id"] != prompt));

    // The end came in the gap, and the snapshot tells.
    let from = editor.log.len();
    chat.answer("a1", "One, two");
    chat.complete(&id);
    chat.snapshot();
    assert_eq!(stop_reason(&editor.response(prompt).await), "end_turn");
    assert_eq!(editor.text(from), "two");
}

/// The engine made the snapshot first, but its answer to the request was faster.
#[tokio::test(start_paused = true)]
async fn a_message_that_is_newer_than_the_snapshot_is_not_lost() {
    let (mut editor, session, chat) = Editor::with_session().await;
    let backend = editor.engine.backend.clone();
    let mut frames = crate::backend::Backend::subscribe(&*backend, PROJECT, chat.topic());
    let older = frames.next().await.unwrap();
    chat.stale();
    let prompt = editor.prompt(&session, "Hi");
    let id = editor.sent(&chat, 0).await;
    editor.quiet().await;
    backend.publish(chat.topic(), older);
    editor.quiet().await;
    // As long as the stream is broken nobody can tell.
    chat.stale();
    chat.save(&id);
    tokio::time::sleep(Duration::from_secs(60)).await;
    chat.snapshot();
    chat.complete(&id);
    assert_eq!(stop_reason(&editor.response(prompt).await), "end_turn");
}

#[tokio::test(start_paused = true)]
async fn when_refact_is_gone_prompts_fail_and_say_so() {
    let (mut editor, session, chat) = Editor::with_session().await;
    let prompt = editor.prompt(&session, "Hi");
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    editor.quiet().await;
    editor.engine.backend.take_down(Outage::NotRunning);
    let gone = Instant::now();
    let answer = editor.response(prompt).await;
    assert!(gone.elapsed() < Duration::from_secs(40), "{answer}");
    let (code, message) = error(&answer);
    assert_eq!(code, -32603);
    assert!(message.starts_with("Refact is not running. "), "{message}");

    // It is back, and the next prompt finds it.
    editor.engine.backend.bring_back();
    let next = editor.prompt(&session, "Again");
    let id = editor.sent(&chat, 1).await;
    chat.save(&id);
    chat.complete(&id);
    assert_eq!(stop_reason(&editor.response(next).await), "end_turn");
}

#[tokio::test(start_paused = true)]
async fn a_stopped_project_ends_the_prompt_at_once_and_refuses_others_until_it_is_back() {
    let (mut editor, session, chat) = Editor::with_session().await;
    let prompt = editor.prompt(&session, "Hi");
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    editor.quiet().await;
    editor.engine.backend.take_down(Outage::ProjectStopped);
    let since = Instant::now();
    let answer = editor.response(prompt).await;
    assert!(since.elapsed() < Duration::from_secs(1), "{answer}");
    assert_eq!(
        error(&answer),
        (
            -32603,
            "You stopped the project. Open it again. Refact has the message: \
             look at the chat for what became of it"
        )
    );

    for _ in 0..6 {
        let refused = editor.prompt(&session, "More");
        let answer = editor.response(refused).await;
        assert_eq!(error(&answer).1, "You stopped the project. Open it again");
    }
    editor.engine.backend.bring_back();
    let next = editor.prompt(&session, "Again");
    let id = editor.sent(&chat, 1).await;
    chat.save(&id);
    chat.complete(&id);
    assert_eq!(stop_reason(&editor.response(next).await), "end_turn");
}

#[tokio::test(start_paused = true)]
async fn after_a_restart_the_engine_is_woken_and_tells_how_the_prompt_ended() {
    let (mut editor, session, chat) = Editor::with_session().await;
    let prompt = editor.prompt(&session, "Hi");
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    editor.quiet().await;
    editor.engine.backend.take_down(Outage::NotRunning);
    chat.finish(
        &id,
        json!({"kind": "unknown", "code": "engine_restarted", "message": "Refact restarted"}),
    );
    editor.engine.backend.bring_back();
    let answer = editor.response(prompt).await;
    assert_eq!(error(&answer), (-32603, "Refact restarted"));
}

#[tokio::test(start_paused = true)]
async fn an_editor_that_leaves_stops_its_prompts_and_not_a_goal() {
    let (mut editor, session, chat) = Editor::with_session().await;
    editor.prompt(&session, "Hi");
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    editor.quiet().await;
    editor.leave().await;
    assert!(!chat.is_open(&id));

    let (mut editor, session, chat) = Editor::with_session().await;
    editor.prompt(&session, "Hi");
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    chat.set_goal(
        json!({"content": "Ship it", "version": 1, "revision": 1, "active": true,
        "status": "active", "progress": {"turns_used": 1, "started_at_ms": 5}}),
    );
    editor.quiet().await;
    let engine = editor.leave().await;
    assert!(chat.is_open(&id));
    assert!(chat.commands("abort").is_empty());
    assert_eq!(deletions(&engine), 0);
}

#[tokio::test(start_paused = true)]
async fn cancelling_pauses_the_goal_and_closing_ends_the_prompt() {
    let goal = json!({"content": "Ship it", "version": 1, "revision": 1, "active": true,
        "status": "active", "progress": {"turns_used": 1, "started_at_ms": 5}});
    let (mut editor, session, chat) = Editor::with_session().await;
    chat.set_goal(goal);
    let prompt = editor.prompt(&session, "Hi");
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    editor.quiet().await;
    editor.notify("session/cancel", json!({"sessionId": session}));
    assert_eq!(stop_reason(&editor.response(prompt).await), "cancelled");
    editor.quiet().await;
    // `abort` is what pauses the pursuit.
    assert_eq!(chat.commands("abort").len(), 1);

    let (mut editor, session, chat) = Editor::with_session().await;
    let prompt = editor.prompt(&session, "Hi");
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    editor.quiet().await;
    let close = editor.request("session/close", json!({"sessionId": session}));
    assert_eq!(stop_reason(&editor.response(prompt).await), "cancelled");
    assert_eq!(editor.response(close).await["result"], json!({}));
    assert_eq!(editor.engine.backend.subscribers(&chat.topic()), 0);
    let answer = editor
        .call(
            "session/prompt",
            json!({"sessionId": session, "prompt": []}),
        )
        .await;
    assert_eq!(error(&answer).0, -32002);
}
