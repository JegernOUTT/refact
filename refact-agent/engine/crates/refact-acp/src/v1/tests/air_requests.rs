//! The requests that JetBrains Air sends in its own words.

use super::air::{air, another, of};
use super::*;
use crate::backend::BackendError;
use crate::testing::reply;

fn goal(session: &str, action: &str) -> Value {
    json!({"sessionId": session, "action": action})
}

fn steering(session: &str, text: &str) -> Value {
    json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]})
}

/// The goal snapshots since `from` in the log.
fn goals(editor: &Editor, from: usize) -> Vec<Value> {
    let updates = editor.updates(from).into_iter();
    updates
        .filter_map(|(_, update)| of(&update).get("goal").cloned())
        .collect()
}

#[tokio::test(start_paused = true)]
async fn a_goal_is_set_paused_resumed_and_cleared() {
    let (mut editor, session, chat) = Editor::with_session_and(air()).await;
    let offered = of(&editor.log[0]["result"])["goal"].clone();
    assert_eq!(
        offered,
        json!({"version": 1, "controlMethod": "_session/goal",
            "actions": ["set", "pause", "resume", "clear"]})
    );
    let mut set = goal(&session, "set");
    set["objective"] = json!("Ship it");
    for (request, expected) in [
        (set, json!("active")),
        (goal(&session, "pause"), json!("paused")),
        (goal(&session, "resume"), json!("active")),
        (goal(&session, "clear"), Value::Null),
    ] {
        let from = editor.log.len();
        let answer = editor.call("_session/goal", request).await;
        assert_eq!(answer["result"], json!({}));
        // The client knows the new state by then.
        let told = goals(&editor, from);
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(told[0]["status"], expected);
        assert_eq!(told[0]["timeUsedSeconds"].is_u64(), expected == "paused");
        if !told[0].is_null() {
            assert_eq!(told[0]["objective"], "Ship it");
            assert_eq!(told[0]["createdAt"], 1_767_225_600_000_u64);
            assert_eq!(told[0]["controlMethod"], "_session/goal");
        }
    }
    let set = &chat.commands("set_goal")[0];
    assert_eq!(set["content"], "Ship it");
    let actions: Vec<_> = chat.commands("goal_control").into_iter().collect();
    let actions: Vec<_> = actions.iter().map(|command| &command["action"]).collect();
    assert_eq!(actions, ["pause", "resume", "clear"]);
}

#[tokio::test(start_paused = true)]
async fn a_goal_that_did_not_change_is_an_error() {
    let (mut editor, session, chat) = Editor::with_session_and(air()).await;
    let mut blank = goal(&session, "set");
    blank["objective"] = json!("  ");
    for (request, code) in [
        (blank, -32602),
        (goal(&session, "set"), -32602),
        (goal(&session, "forget"), -32602),
        (json!({"action": "pause"}), -32602),
        (goal("nobody.a5ef23b532caf0f6", "pause"), -32002),
    ] {
        let answer = editor.call("_session/goal", request).await;
        assert_eq!(error(&answer).0, code, "{answer}");
    }
    assert!(chat.commands("goal_control").is_empty());

    // Refused at once.
    let answer = editor.call("_session/goal", goal(&session, "resume")).await;
    assert_eq!(error(&answer), (-32603, "This chat has no goal"));

    // Refused, although the chat shows what was asked for.
    let mut set = goal(&session, "set");
    set["objective"] = json!("Ship it");
    editor.call("_session/goal", set).await;
    let answer = editor.call("_session/goal", goal(&session, "resume")).await;
    assert_eq!(error(&answer), (-32603, "The goal is not paused"));

    // Refused after it was accepted, or never confirmed.
    let backend = editor.engine.backend.clone();
    backend.route(Method::Post, COMMANDS, |_| {
        reply(202, json!({"status": "queued"}))
    });
    let request = editor.request("_session/goal", goal(&session, "pause"));
    let command = editor.command(&chat, "goal_control", 2).await;
    editor.quiet().await;
    chat.event(
        json!({"type": "ack", "client_request_id": command["client_request_id"],
        "accepted": false, "result": {"error": "Planners own this goal"}}),
    );
    let answer = editor.response(request).await;
    assert_eq!(error(&answer), (-32603, "Planners own this goal"));
    let answer = editor.call("_session/goal", goal(&session, "pause")).await;
    let (code, message) = error(&answer);
    assert_eq!(code, -32603);
    assert!(message.contains("did not confirm"), "{message}");
}

/// The engine may have taken the change, which only the chat tells.
#[tokio::test(start_paused = true)]
async fn a_goal_whose_answer_was_lost_is_looked_up() {
    let (mut editor, session, chat) = Editor::with_session_and(air()).await;
    let changed = chat.clone();
    editor
        .engine
        .backend
        .route(Method::Post, COMMANDS, move |call| {
            let content = &call.body.as_ref().unwrap()["content"];
            changed.set_goal(json!({"content": content, "active": true, "status": "active"}));
            Err(BackendError::OutcomeUnknown("The connection broke".into()))
        });
    let mut set = goal(&session, "set");
    set["objective"] = json!("Ship it");
    let answer = editor.call("_session/goal", set).await;
    assert_eq!(answer["result"], json!({}));
    assert_eq!(chat.commands("set_goal").len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_message_joins_the_running_turn() {
    let (mut editor, session, chat) = Editor::with_session_and(air()).await;
    let steering_offer = &editor.log[0]["result"]["_meta"]["steering"];
    assert_eq!(*steering_offer, json!({"supported": true}));
    let prompt = editor.prompt(&session, "Do it");
    let first = editor.sent(&chat, 0).await;
    chat.save(&first);
    let answer = editor
        .call("_session/steering", steering(&session, "And the docs"))
        .await;
    assert_eq!(answer["result"], json!({"outcome": "injected"}));
    let second = editor.sent(&chat, 1).await;
    assert_eq!(chat.commands("user_message")[1]["content"], "And the docs");
    chat.save(&second);
    editor.quiet().await;
    // Only the prompt tells how the turn ends.
    let from = editor.log.len();
    chat.complete(&first);
    chat.complete(&second);
    let answer = editor.response(prompt).await;
    assert_eq!(answer["result"]["stopReason"], "end_turn");
    editor.quiet().await;
    let answers = editor.log[from..]
        .iter()
        .filter(|message| message.get("result").is_some());
    assert_eq!(answers.count(), 1);
    assert_eq!(chat.commands("user_message").len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_message_without_a_turn_starts_one_or_goes_back() {
    let (mut editor, session, chat) = Editor::with_session_and(air()).await;
    let mut request = steering(&session, "Go on");
    request["_meta"] = json!({"steering": {"idleBehavior": "promptRequired"}});
    let answer = editor.call("_session/steering", request.clone()).await;
    let refused = json!({"outcome": "promptRequired", "reason": "noRunningTurn"});
    assert_eq!(answer["result"], refused);
    assert!(chat.commands("user_message").is_empty());

    request["_meta"]["steering"]["idleBehavior"] = json!("whatever");
    let answer = editor.call("_session/steering", request.clone()).await;
    assert_eq!(error(&answer).0, -32602);
    request["_meta"] = Value::Null;
    request["prompt"] = json!([]);
    let answer = editor.call("_session/steering", request.clone()).await;
    assert_eq!(error(&answer).0, -32602);
    assert!(chat.commands("user_message").is_empty());

    request["prompt"] = steering("", "Go on")["prompt"].clone();
    let answer = editor.call("_session/steering", request).await;
    assert_eq!(answer["result"], json!({"outcome": "startedNewTurn"}));
    assert_eq!(chat.commands("user_message").len(), 1);

    // A turn that is being stopped takes nothing in.
    let sent = editor.sent(&chat, 0).await;
    chat.stop_slowly();
    chat.save(&sent);
    editor.quiet().await;
    editor.notify("session/cancel", json!({"sessionId": session}));
    let mut request = steering(&session, "Wait");
    request["_meta"] = json!({"steering": {"idleBehavior": "promptRequired"}});
    let answer = editor.call("_session/steering", request).await;
    assert_eq!(answer["result"], refused);
}

#[tokio::test(start_paused = true)]
async fn a_message_that_may_have_arrived_is_not_sent_again() {
    let (mut editor, session, chat) = Editor::with_session_and(air()).await;
    let backend = editor.engine.backend.clone();
    backend.route(Method::Post, COMMANDS, |_| {
        Err(BackendError::OutcomeUnknown("The connection broke".into()))
    });
    let answer = editor
        .call("_session/steering", steering(&session, "Go on"))
        .await;
    let (code, message) = error(&answer);
    assert_eq!(code, -32603);
    assert!(!message.is_empty());
    assert_eq!(chat.commands("user_message").len(), 1);

    backend.route(Method::Post, COMMANDS, |_| {
        Err(BackendError::NotSent("Refact is not reachable".into()))
    });
    let answer = editor
        .call("_session/steering", steering(&session, "Go on"))
        .await;
    assert_eq!(error(&answer), (-32603, "Refact is not reachable"));
}

#[tokio::test(start_paused = true)]
async fn a_fork_ends_with_the_chosen_message() {
    let engine = FakeEngine::new(ROOT);
    let row = |id: &str, role: &str| json!({"message_id": id, "role": role, "content": id});
    let messages = vec![
        row("u1", "user"),
        row("a1", "assistant"),
        row("u2", "user"),
        row("a2", "assistant"),
    ];
    let source = engine.add_chat("source", messages);
    let mut editor = Editor::start_with(engine, air()).await;
    let fork = |message: &str| {
        let mut request = existing(&source.session().to_string());
        request["_meta"] = json!({"jetbrains": {"air": {"fork": {"version": 1,
            "messageId": message, "messageFingerprint": "sha256:0", "messageOccurrence": 1}}}});
        request
    };
    let answer = editor.call("session/fork", fork("a1:segment:2")).await;
    let copy = answer["result"]["sessionId"].as_str().unwrap().to_owned();
    let request = &editor.engine.chat(1).commands("branch_from_chat")[0];
    assert_eq!(request["up_to_message_id"], "a1");

    let from = editor.log.len();
    editor.call("session/load", existing(&copy)).await;
    let shown: Vec<_> = editor
        .updates(from)
        .into_iter()
        .filter_map(|(_, update)| update["messageId"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(shown, ["u1", "a1"]);

    let answer = editor.call("session/fork", fork("gone")).await;
    assert_eq!(error(&answer).0, -32602);
}

#[tokio::test(start_paused = true)]
async fn everything_told_arrives_before_the_fence() {
    let (mut editor, session, chat) = Editor::with_session_and(air()).await;
    for number in 0..50 {
        chat.write("a1", &format!("{number} "));
    }
    editor.quiet().await;
    let answer = editor
        .call("_session/delivery_fence", json!({"sessionId": session}))
        .await;
    assert_eq!(answer["result"], json!({}));
    assert!(editor.text(0).ends_with("49 "));

    // Nothing is on its way there.
    let unknown = json!({"sessionId": "nobody.a5ef23b532caf0f6"});
    for other in [unknown, json!({"sessionId": "not-ours"}), json!({})] {
        let answer = editor.call("_session/delivery_fence", other).await;
        assert_eq!(answer["result"], json!({}));
    }
}

#[tokio::test(start_paused = true)]
async fn nobody_else_has_airs_methods() {
    let (mut editor, session, chat) = Editor::with_session_and(another()).await;
    for (method, params) in [
        ("_session/goal", goal(&session, "pause")),
        ("_session/steering", steering(&session, "Go on")),
        ("_session/delivery_fence", json!({"sessionId": session})),
    ] {
        let answer = editor.call(method, params).await;
        assert_eq!(error(&answer).0, -32601, "{method}: {answer}");
    }
    // The fork point is Air's too, so the whole chat is copied.
    chat.add(json!({"message_id": "u1", "role": "user", "content": "Hi"}));
    chat.answer("a1", "Hello");
    let mut request = existing(&session);
    request["_meta"] = json!({"jetbrains": {"air": {"fork": {"version": 1, "messageId": "u1"}}}});
    editor.call("session/fork", request).await;
    let request = &editor.engine.chat(1).commands("branch_from_chat")[0];
    assert_eq!(request["up_to_message_id"], "a1");
    assert!(chat.commands("goal_control").is_empty());
    assert!(chat.commands("user_message").is_empty());

    let mut editor = Editor::connect(FakeEngine::new(ROOT));
    let answer = editor.call("_session/goal", goal("a.b", "pause")).await;
    assert_eq!(error(&answer).0, -32600);
}
