//! What a review found about prompts, questions and settings. What the engine does is taken from its own
//! tests, named with each.

use super::air::air;
use super::compact::PREVIEW;
use super::*;
use crate::backend::{BackendError, Closed, EngineCall};
use crate::testing::{reply, Outage, Start};

const PERMISSION: &str = "session/request_permission";
const FORM: &str = "elicitation/create";
const ANSWER: &str = "submit_question_response";
const NEXT: &str = "Now write the release notes";

fn stop_reason(answer: &Value) -> &str {
    let reason = answer["result"]["stopReason"].as_str();
    reason.unwrap_or_else(|| panic!("the prompt did not end well: {answer}"))
}

/// The answer that has come already.
fn answered(editor: &Editor, request: u64) -> Option<&Value> {
    let mut log = editor.log.iter();
    log.find(|line| line["id"] == request && line.get("method").is_none())
}

fn is_answered(editor: &Editor, request: u64) -> bool {
    answered(editor, request).is_some()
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
    let question = json!([{"id": "q1", "type": "yes_no", "text": "Ship it?"}]);
    chat.ask("q", 42, question);
    assert_eq!(stop_reason(&editor.response(prompt).await), "end_turn");
    (editor, session, chat, id)
}

/// The user answers the question with a picture, which cannot go as an answer. The engine lets the
/// message join the turn that waits, and leaves the question open: only a stop withdraws it
/// (`cancel_pending_questions`). Returns the prompt and its id.
async fn reply_with_a_picture(
    editor: &mut Editor,
    session: &str,
    chat: &FakeChat,
) -> (u64, String) {
    let words = json!([
        {"type": "text", "text": "Yes, if it looks like this"},
        {"type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo="},
    ]);
    let reply = json!({"sessionId": session, "prompt": words});
    let reply = editor.request("session/prompt", reply);
    let id = editor.sent(chat, 1).await;
    chat.save(&id);
    (reply, id)
}

// Answers whose turn no prompt waits for.

/// The next day. The engine closes a chat that nobody watches for half an hour, and all of them when
/// it stops. The question stays open, and the prompt that waited for it is over
/// (`an_idle_chat_with_an_open_prompt_is_unloaded_once_its_last_viewer_leaves`,
/// `an_orderly_shutdown_saves_how_the_prompts_ended`).
async fn asked_yesterday() -> (Editor, String, FakeChat) {
    let (editor, session, chat, id) = asked_in_text().await;
    let engine = editor.leave().await;
    chat.finish(&id, json!({"kind": "unknown", "code": "worker_stopped"}));
    let mut editor = Editor::start_with(engine, json!({})).await;
    editor.call("session/load", existing(&session)).await;
    editor.quiet().await;
    assert!(editor.text(0).contains("Ship it?"), "it is asked again");
    (editor, session, chat)
}

/// Returns the prompt and the id of its answer.
async fn say_yes(editor: &mut Editor, session: &str, chat: &FakeChat) -> (u64, String) {
    let answer = editor.prompt(session, "Yes");
    let sent = editor.command(chat, ANSWER, 0).await;
    assert_eq!(sent["response"]["answers"][0]["answer"], true);
    editor.quiet().await;
    let id = sent["client_request_id"].as_str().unwrap();
    (answer, id.to_owned())
}

/// Some editors open a session only when there is a prompt to send. The agent says nothing in the first
/// second after that, so it has not put the question again.
#[tokio::test(start_paused = true)]
async fn an_answer_right_after_the_opening_reaches_its_question() {
    for also_loads in [false, true] {
        let (editor, session, chat, id) = asked_in_text().await;
        let engine = editor.leave().await;
        engine.send_at_once(1);
        chat.snapshot();
        let mut editor = Editor::start_with(engine, json!({})).await;
        editor.call("session/resume", existing(&session)).await;
        if also_loads {
            let backend = &editor.engine.backend;
            backend.route(Method::Get, "/chats/*/history", |_| {
                reply(500, json!({"error": "the disk is full"}))
            });
            editor.request("session/load", existing(&session));
        }
        let (answer, _) = say_yes(&mut editor, &session, &chat).await;
        assert_eq!(chat.commands("user_message").len(), 1);
        assert!(!editor.text(0).contains("Ship it?"), "it was answered");
        chat.answer("a9", "Shipped");
        chat.complete(&id);
        assert_eq!(stop_reason(&editor.response(answer).await), "end_turn");
        assert!(editor.text(0).contains("Shipped"));
    }
}

/// A child agent has asked since the user was here, and they cannot have seen that. It is put to them
/// if it stays open.
#[tokio::test(start_paused = true)]
async fn yes_right_after_the_opening_does_not_approve_a_command() {
    for (text, decisions, is_asked) in [("yes", 0, true), ("approve", 1, false)] {
        let (mut editor, session, chat, prompt, id) = working(json!({})).await;
        chat.complete(&id);
        editor.response(prompt).await;
        let engine = editor.leave().await;
        ask_for_a_child(&chat);
        let mut editor = Editor::start_with(engine, json!({})).await;
        editor.call("session/resume", existing(&session)).await;
        editor.prompt(&session, text);
        editor.quiet().await;
        assert_eq!(chat.commands(ANSWER).len(), decisions, "{text}");
        assert_eq!(editor.text(0).contains("Run `make`?"), is_asked, "{text}");
    }
}

/// The engine gives such an answer an outcome of its own
/// (`an_answer_that_no_prompt_waits_for_has_an_outcome_of_its_own`).
async fn ends_with_its_turn(editor: &mut Editor, session: &str, chat: &FakeChat) {
    let (answer, id) = say_yes(editor, session, chat).await;
    assert!(chat.is_busy(), "the model works on the answer");
    assert!(
        !is_answered(editor, answer),
        "the prompt ended before its turn did"
    );
    chat.answer("a9", "Shipped");
    chat.complete(&id);
    assert_eq!(stop_reason(&editor.response(answer).await), "end_turn");
    assert!(editor.text(0).contains("Shipped"));
}

#[tokio::test(start_paused = true)]
async fn an_answer_after_the_engine_closed_the_chat_ends_with_its_turn() {
    let (mut editor, session, chat) = asked_yesterday().await;
    ends_with_its_turn(&mut editor, &session, &chat).await;
}

#[tokio::test(start_paused = true)]
async fn an_answer_to_a_question_of_a_goal_ends_with_its_turn() {
    let (mut editor, session, chat, prompt, id) = working(json!({})).await;
    chat.set_goal(
        json!({"content": "Ship it", "version": 1, "revision": 1, "active": true,
        "status": "active", "tasks": [], "progress": {"turns_used": 1, "started_at_ms": 1}}),
    );
    chat.finish(&id, json!({"kind": "completed", "continuation": "goal"}));
    editor.response(prompt).await;
    chat.run("generating");
    chat.call_tools("a2", &[("q", "ask_questions", json!({}))]);
    let question = json!([{"id": "q1", "type": "yes_no", "text": "Ship it?"}]);
    chat.ask("q", 42, question);
    editor.quiet().await;
    ends_with_its_turn(&mut editor, &session, &chat).await;
}

/// It takes the answer from its queue when the chat has time for it.
#[tokio::test(start_paused = true)]
async fn an_older_engine_says_only_that_it_took_the_answer() {
    let (mut editor, session, chat) = asked_yesterday().await;
    chat.answers_have_no_outcome();
    chat.take_answers_slowly();
    let (answer, _) = say_yes(&mut editor, &session, &chat).await;
    assert!(!is_answered(&editor, answer), "nobody has read it yet");
    chat.take_answers();
    assert_eq!(stop_reason(&editor.response(answer).await), "end_turn");
}

#[tokio::test(start_paused = true)]
async fn stop_reaches_the_turn_of_an_answer() {
    let (mut editor, session, chat) = asked_yesterday().await;
    let (answer, id) = say_yes(&mut editor, &session, &chat).await;
    editor.notify("session/cancel", json!({"sessionId": session}));
    assert_eq!(stop_reason(&editor.response(answer).await), "cancelled");
    assert!(!chat.is_open(&id), "the turn goes on");
}

/// Without a prompt that waits for it, the answer counts as one, though the client knows of none.
#[tokio::test(start_paused = true)]
async fn stop_reaches_the_turn_of_an_answer_in_a_form() {
    let (mut editor, session, chat, _) = at_rest(air()).await;
    chat.set_goal(json!({"content": "Ship it", "active": true, "status": "active"}));
    chat.run("generating");
    chat.call_tools("a2", &[("q", "ask_questions", json!({}))]);
    let question = json!([{"id": "q1", "type": "yes_no", "text": "Ship it?"}]);
    chat.ask("q", 42, question);
    let form = editor.asked(FORM).await;
    let yes = json!({"action": "accept", "content": {"question_0": "yes"}});
    editor.answer(&form, yes);
    editor.command(&chat, ANSWER, 0).await;
    let prompt = editor.prompt(&session, NEXT);
    editor.sent(&chat, 1).await;
    editor.quiet().await;
    assert_eq!(chat.turn().len(), 1, "the answer has a row of its own");
    editor.notify("session/cancel", json!({"sessionId": session}));
    assert_eq!(stop_reason(&editor.response(prompt).await), "cancelled");
    editor.quiet().await;
    assert!(!chat.is_busy());
}

/// The turn that waited for it went on with another message.
#[tokio::test(start_paused = true)]
async fn an_answer_that_nobody_read_before_the_stop_is_cancelled() {
    let (mut editor, session, chat, id) = asked_in_text().await;
    chat.take_answers_slowly();
    let (answer, _) = say_yes(&mut editor, &session, &chat).await;
    chat.complete(&id);
    editor.quiet().await;
    editor.notify("session/cancel", json!({"sessionId": session}));
    assert_eq!(stop_reason(&editor.response(answer).await), "cancelled");
}

/// The queue of the engine is not saved, but the question is.
#[tokio::test(start_paused = true)]
async fn an_answer_that_is_lost_with_the_queue_is_asked_for_again() {
    let (mut editor, session, chat) = asked_yesterday().await;
    chat.take_answers_slowly();
    chat.run("generating");
    let (answer, _) = say_yes(&mut editor, &session, &chat).await;
    // Whatever the chat tells meanwhile, the answer is still in the queue.
    chat.snapshot();
    tokio::time::sleep(Duration::from_secs(60)).await;
    editor.quiet().await;
    assert!(!is_answered(&editor, answer), "nobody has read it yet");
    let from = editor.log.len();
    chat.restart();
    let answer = editor.response(answer).await;
    let (_, message) = error(&answer);
    assert!(message.contains("did not arrive"), "{message}");
    editor.quiet().await;
    assert!(editor.text(from).contains("Ship it?"), "it is asked again");

    // In a form.
    let (mut editor, _, chat, _, id) = working(air()).await;
    chat.call_tools("a1", &[("q", "ask_questions", json!({}))]);
    chat.wait_on(&id, Some("question"));
    let question = json!([{"id": "q1", "type": "yes_no", "text": "Ship it?"}]);
    chat.ask("q", 42, question);
    let form = editor.asked(FORM).await;
    chat.take_answers_slowly();
    let yes = json!({"action": "accept", "content": {"question_0": "yes"}});
    editor.answer(&form, yes);
    editor.command(&chat, ANSWER, 0).await;
    editor.quiet().await;
    chat.restart();
    editor.asked(FORM).await;
}

/// Nobody confirmed the answer, and the chat could not be followed. Then the queue shows it.
#[tokio::test(start_paused = true)]
async fn an_answer_that_turns_up_in_the_queue_is_not_asked_for_again() {
    let (mut editor, _, chat, _, id) = working(air()).await;
    chat.call_tools("a1", &[("q", "ask_questions", json!({}))]);
    chat.wait_on(&id, Some("question"));
    let question = json!([{"id": "q1", "type": "yes_no", "text": "Ship it?"}]);
    chat.ask("q", 42, question);
    let form = editor.asked(FORM).await;
    chat.take_answers_slowly();
    let engine = chat.clone();
    let backend = &editor.engine.backend;
    backend.route(Method::Post, COMMANDS, move |call| {
        engine.stale();
        engine.command(call).unwrap();
        Err(BackendError::OutcomeUnknown("the connection broke".into()))
    });
    let from = editor.log.len();
    let yes = json!({"action": "accept", "content": {"question_0": "yes"}});
    editor.answer(&form, yes);
    tokio::time::sleep(Duration::from_secs(25)).await;
    chat.snapshot();
    editor.quiet().await;
    let mut later = editor.log[from..].iter();
    assert!(!later.any(|message| message["method"] == FORM));
    let log = json!(editor.log[from..]).to_string();
    assert!(!log.contains("did not arrive"), "{log}");
}

#[tokio::test(start_paused = true)]
async fn an_answer_that_came_too_late_is_no_success() {
    let (mut editor, session, chat) = asked_yesterday().await;
    chat.take_answers_slowly();
    let (answer, _) = say_yes(&mut editor, &session, &chat).await;
    chat.answer_as("somebody-else", "q");
    chat.take_answers();
    let answer = editor.response(answer).await;
    let (_, message) = error(&answer);
    assert!(message.contains("nobody got your answer"), "{message}");
}

/// Refact took the answer and restarted while the chat could not be followed.
#[tokio::test(start_paused = true)]
async fn an_answer_whose_turn_is_forgotten_is_no_success() {
    let (mut editor, session, chat) = asked_yesterday().await;
    chat.stale();
    let (answer, _) = say_yes(&mut editor, &session, &chat).await;
    chat.restart();
    let answer = editor.response(answer).await;
    let (_, message) = error(&answer);
    assert!(message.contains("cannot tell how far it got"), "{message}");
}

/// Refact restarts before it is known whether it got the decision, and has forgotten the turn.
#[tokio::test(start_paused = true)]
async fn a_decision_whose_turn_is_forgotten_ends_its_prompt() {
    let (mut editor, session, chat, prompt, _) = working(json!({})).await;
    chat.call_tools("a1", &[("w", "wait", json!({}))]);
    ask_for_a_child(&chat);
    editor.response(prompt).await;
    editor.engine.backend.route(Method::Post, COMMANDS, |_| {
        Err(BackendError::OutcomeUnknown("the connection broke".into()))
    });
    let decision = editor.prompt(&session, "approve");
    editor.command(&chat, ANSWER, 0).await;
    assert!(chat.withdraw_question("agent-approval:run-1"));
    chat.restart();
    let answer = editor.response(decision).await;
    let (_, message) = error(&answer);
    assert!(message.contains("cannot tell how far it got"), "{message}");
}

// Questions that the user passes over.

#[tokio::test(start_paused = true)]
async fn a_message_after_a_reply_with_a_picture_is_not_an_answer() {
    let (mut editor, session, chat, id) = asked_in_text().await;
    let (reply, reply_id) = reply_with_a_picture(&mut editor, &session, &chat).await;
    chat.answer("a2", "Shipped");
    chat.complete(&id);
    chat.complete(&reply_id);
    assert_eq!(stop_reason(&editor.response(reply).await), "end_turn");

    editor.prompt(&session, NEXT);
    editor.quiet().await;
    let taken = chat.commands(ANSWER);
    assert!(taken.is_empty(), "{NEXT:?} went as an answer: {taken:#?}");
}

/// The user takes back the message that passed over the question, but another one follows it.
#[tokio::test(start_paused = true)]
async fn a_question_is_passed_over_as_long_as_a_message_is_on_its_way() {
    let (mut editor, session, chat, _) = asked_in_text().await;
    let picture = json!({"type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo="});
    let words = json!([{"type": "text", "text": "Yes, like this"}, picture]);
    let first = editor.request(
        "session/prompt",
        json!({"sessionId": session, "prompt": words}),
    );
    editor.sent(&chat, 1).await;
    let second = editor.prompt(&session, "And add a test");
    editor.sent(&chat, 2).await;
    editor.notify("$/cancel_request", json!({"requestId": first}));
    assert_eq!(stop_reason(&editor.response(first).await), "cancelled");
    let third = editor.prompt(&session, NEXT);
    editor.quiet().await;
    assert!(chat.commands(ANSWER).is_empty());
    assert_eq!(chat.commands("user_message").len(), 4);

    // Without any of them it is open again.
    for request in [second, third] {
        editor.notify("$/cancel_request", json!({"requestId": request}));
        assert_eq!(stop_reason(&editor.response(request).await), "cancelled");
    }
    say_yes(&mut editor, &session, &chat).await;
}

/// Nobody asks anything about this turn.
#[tokio::test(start_paused = true)]
async fn a_question_that_was_passed_over_does_not_end_later_prompts() {
    let (mut editor, session, chat, id) = asked_in_text().await;
    let (reply, reply_id) = reply_with_a_picture(&mut editor, &session, &chat).await;
    chat.complete(&id);
    chat.run("generating");
    chat.call_tools("a2", &[("w", "wait", json!({}))]);
    chat.wait_on(&reply_id, Some("agents"));
    editor.quiet().await;
    assert!(
        !is_answered(&editor, reply),
        "the prompt ended while its turn waits for agents"
    );
}

/// The picture still waits, for Refact to start for example, when the user writes the next message. If it
/// never gets into the chat, the question is open as before.
#[tokio::test(start_paused = true)]
async fn what_follows_a_reply_with_a_picture_is_no_answer_either() {
    for (is_cancelled, next, answers) in [(false, NEXT, 0), (true, "Yes", 1)] {
        let (mut editor, session, chat, _) = asked_in_text().await;
        let backend = editor.engine.backend.clone();
        backend.take_down(Outage::NotRunning);
        tokio::time::sleep(Duration::from_secs(60)).await;
        let picture = json!({"type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo="});
        let reply = json!({"sessionId": session, "prompt": [picture]});
        let reply = editor.request("session/prompt", reply);
        a_moment().await;
        if is_cancelled {
            editor.notify("$/cancel_request", json!({"requestId": reply}));
            assert_eq!(stop_reason(&editor.response(reply).await), "cancelled");
        }
        editor.prompt(&session, next);
        a_moment().await;
        backend.bring_back();
        tokio::time::sleep(Duration::from_secs(60)).await;
        editor.quiet().await;
        assert_eq!(chat.commands(ANSWER).len(), answers, "{next}");
        assert_eq!(chat.commands("user_message").len(), 3 - 2 * answers);
    }
}

/// Somebody writes in Refact's own UI while the agent keeps quiet after the opening, so it does not know
/// of that turn when it sends the answer. The engine goes on with the turn (`append_answer`).
#[tokio::test(start_paused = true)]
async fn an_answer_ends_with_the_turn_that_it_got_into() {
    let (editor, session, chat, id) = asked_in_text().await;
    let engine = editor.leave().await;
    chat.finish(&id, json!({"kind": "unknown", "code": "worker_stopped"}));
    let mut editor = Editor::start_with(engine, json!({})).await;
    editor.call("session/resume", existing(&session)).await;
    chat.write_as("somebody", "And be quick");
    let (answer, _) = say_yes(&mut editor, &session, &chat).await;
    assert!(
        !is_answered(&editor, answer),
        "the prompt ended before its turn did"
    );
    chat.answer("a9", "Shipped");
    chat.complete("somebody");
    assert_eq!(stop_reason(&editor.response(answer).await), "end_turn");
}

/// The model speaks after each answer, and the turn waits again after that
/// (`a_prompt_stays_open_until_each_of_its_questions_is_answered`).
#[tokio::test(start_paused = true)]
async fn the_next_question_does_not_end_the_prompt_that_answered_the_last_one() {
    let (mut editor, session, chat, id) = asked_in_text().await;
    chat.call_tools("a2", &[("q2", "ask_questions", json!({}))]);
    let question = json!([{"id": "q1", "type": "yes_no", "text": "Tag it too?"}]);
    chat.ask("q2", 43, question);
    let (answer, _) = say_yes(&mut editor, &session, &chat).await;
    assert!(
        !is_answered(&editor, answer),
        "the prompt ended before its turn waits again"
    );
    let from = editor.log.len();
    chat.answer("a3", "Shipping");
    chat.wait_on(&id, Some("question"));
    assert_eq!(stop_reason(&editor.response(answer).await), "end_turn");
    let text = editor.text(from);
    assert!(
        text.contains("Shipping") && text.contains("Tag it too?"),
        "{text}"
    );
}

/// It waits in the queue while somebody writes in Refact's own UI. The engine takes it all the same.
#[tokio::test(start_paused = true)]
async fn an_answer_on_its_way_counts_whatever_is_written_meanwhile() {
    let (mut editor, session, chat) = asked_yesterday().await;
    chat.take_answers_slowly();
    let (answer, id) = say_yes(&mut editor, &session, &chat).await;
    chat.add(json!({"message_id": "u9", "role": "user", "content": "And be quick"}));
    tokio::time::sleep(Duration::from_secs(60)).await;
    editor.quiet().await;
    chat.take_answers();
    chat.answer("a9", "Shipped");
    chat.complete(&id);
    assert_eq!(stop_reason(&editor.response(answer).await), "end_turn");
}

#[tokio::test(start_paused = true)]
async fn compact_does_not_wait_for_an_answer_that_nobody_needs() {
    let (mut editor, session, chat, id) = asked_in_text().await;
    let (reply, reply_id) = reply_with_a_picture(&mut editor, &session, &chat).await;
    chat.answer("a2", "Shipped");
    chat.complete(&id);
    chat.complete(&reply_id);
    editor.response(reply).await;
    let from = editor.log.len();
    let compact = editor.prompt(&session, "/compact");
    assert_eq!(stop_reason(&editor.response(compact).await), "end_turn");
    let text = editor.text(from);
    assert!(!text.contains("Answer the open question"), "{text}");
    let applied = "/chats/*/trajectory/llm-compress/apply";
    assert_eq!(
        editor.engine.backend.calls_to(Method::Post, applied).len(),
        1
    );
}

/// A child agent asks for a command, after the turn that started it.
pub(super) fn ask_for_a_child(chat: &FakeChat) {
    let question = json!([{"id": "run-1", "type": "single_select", "text": "Run `make`?",
        "options": ["approve", "reject"]}]);
    chat.ask("agent-approval:run-1", 42, question);
}

/// Only an explicit reject rejects. For the engine every text but "approve" does, for good, and it
/// starts no turn, so nobody answers the message
/// (`custom_approve_text_and_skips_never_grant_command_permission`).
#[tokio::test(start_paused = true)]
async fn a_new_message_does_not_refuse_the_command_of_a_child() {
    let mut refused = Vec::new();
    for (client, capabilities) in [("without forms", json!({})), ("Air", air())] {
        let (mut editor, session, chat, prompt, id) = working(capabilities).await;
        chat.complete(&id);
        editor.response(prompt).await;
        ask_for_a_child(&chat);
        if client == "Air" {
            // "If you close the dialog without an answer, nothing is decided."
            let form = editor.asked(FORM).await;
            editor.answer(&form, json!({"action": "cancel"}));
        }
        editor.quiet().await;
        editor.prompt(&session, NEXT);
        editor.quiet().await;
        if !chat.commands(ANSWER).is_empty() || chat.commands("user_message").len() != 2 {
            refused.push(client);
        }
    }
    assert!(refused.is_empty(), "{NEXT:?} refused it: {refused:?}");
}

/// The question says so.
#[tokio::test(start_paused = true)]
async fn yes_does_not_refuse_the_command_of_a_child() {
    let (mut editor, session, chat, prompt, id) = working(json!({})).await;
    chat.complete(&id);
    editor.response(prompt).await;
    ask_for_a_child(&chat);
    editor.quiet().await;
    let text = editor.text(0);
    assert!(
        text.contains("directly after this question with `yes`"),
        "{text}"
    );
    editor.prompt(&session, "yes");
    editor.quiet().await;
    let sent = chat.commands(ANSWER);
    let skips = |body: &Value| body["response"]["answers"][0]["disposition"] == "skipped";
    assert!(!sent.iter().any(skips), "it is refused: {sent:#?}");
    assert_eq!(sent[0]["response"]["answers"][0]["answer"], "approve");
}

/// It answers what the agent asked since. When a prompt ends because its turn waits for the child,
/// the user reads why, and can answer that.
#[tokio::test(start_paused = true)]
async fn yes_to_something_else_does_not_approve_the_command_of_a_child() {
    let (mut editor, session, chat, first, id) = working(json!({})).await;
    ask_for_a_child(&chat);
    editor.quiet().await;
    chat.answer("a1", "Shall I tidy up meanwhile?");
    chat.complete(&id);
    editor.response(first).await;
    let next = editor.prompt(&session, "yes");
    let id = editor.sent(&chat, 1).await;
    assert!(chat.commands(ANSWER).is_empty());

    chat.save(&id);
    editor.quiet().await;
    let from = editor.log.len();
    chat.call_tools("a2", &[("w", "wait", json!({}))]);
    chat.wait_on(&id, Some("agents"));
    assert_eq!(stop_reason(&editor.response(next).await), "end_turn");
    assert!(editor.text(from).contains("Run `make`?"));
    editor.prompt(&session, "yes");
    let sent = editor.command(&chat, ANSWER, 0).await;
    assert_eq!(sent["response"]["answers"][0]["answer"], "approve");
}

/// Neither after a message that the engine has not taken yet, nor after one from another client.
#[tokio::test(start_paused = true)]
async fn yes_after_a_message_does_not_approve_the_command_of_a_child() {
    for elsewhere in [false, true] {
        let (mut editor, session, chat, _, _) = working(json!({})).await;
        ask_for_a_child(&chat);
        editor.quiet().await;
        assert!(editor.text(0).contains("Run `make`?"));
        if elsewhere {
            chat.add(json!({"message_id": "phone", "role": "user", "content": NEXT}));
        } else {
            editor.prompt(&session, NEXT);
        }
        editor.quiet().await;
        editor.prompt(&session, "yes");
        editor.quiet().await;
        let sent = chat.commands(ANSWER);
        assert!(sent.is_empty(), "elsewhere: {elsewhere}, {sent:#?}");
    }
}

/// The approval stays open whatever the user says, so nothing else can wait for it.
#[tokio::test(start_paused = true)]
async fn the_agent_can_ask_while_a_child_needs_permission() {
    let (mut editor, session, chat, prompt, id) = working(json!({})).await;
    ask_for_a_child(&chat);
    chat.call_tools("a1", &[("q", "ask_questions", json!({}))]);
    chat.wait_on(&id, Some("question"));
    let question = json!([{"id": "q1", "type": "yes_no", "text": "Ship it?"}]);
    chat.ask("q", 42, question);
    editor.response(prompt).await;
    editor.quiet().await;
    let text = editor.text(0);
    assert!(
        text.contains("Run `make`?") && text.contains("Ship it?"),
        "{text}"
    );
    for (index, (text, question, answer)) in [
        ("approve", "agent-approval:run-1", json!("approve")),
        ("yes", "q", json!(true)),
    ]
    .into_iter()
    .enumerate()
    {
        editor.prompt(&session, text);
        let sent = editor.command(&chat, ANSWER, index).await;
        assert_eq!(sent["tool_call_id"], question);
        assert_eq!(sent["response"]["answers"][0]["answer"], answer);
        editor.quiet().await;
    }
}

/// The same word can answer both, and the agent asked last.
#[tokio::test(start_paused = true)]
async fn an_answer_to_the_agent_does_not_approve_the_command_of_a_child() {
    let (mut editor, session, chat, prompt, id) = working(json!({})).await;
    ask_for_a_child(&chat);
    chat.call_tools("a1", &[("q", "ask_questions", json!({}))]);
    chat.wait_on(&id, Some("question"));
    let question = json!([{"id": "q1", "type": "single_select", "text": "Is this the right plan?",
        "options": ["Approve", "Reject"]}]);
    chat.ask("q", 42, question);
    editor.response(prompt).await;
    let asked = [("q", "Approve"), ("agent-approval:run-1", "approve")];
    for (index, (question, answer)) in asked.into_iter().enumerate() {
        editor.prompt(&session, "approve");
        let sent = editor.command(&chat, ANSWER, index).await;
        assert_eq!(sent["tool_call_id"], question);
        assert_eq!(sent["response"]["answers"][0]["answer"], answer);
        editor.quiet().await;
    }
}

/// The agent has asked something itself since. Its turn goes on with the answer, and then waits for the
/// child without another word: the user has to read again for what.
#[tokio::test(start_paused = true)]
async fn an_approval_is_asked_for_again_after_the_agent_got_its_answer() {
    let (mut editor, session, chat, prompt, id) = working(json!({})).await;
    ask_for_a_child(&chat);
    chat.call_tools("a1", &[("q", "ask_questions", json!({}))]);
    chat.wait_on(&id, Some("question"));
    let question = json!([{"id": "q1", "type": "yes_no", "text": "Ship it?"}]);
    chat.ask("q", 42, question);
    editor.response(prompt).await;
    let (answer, _) = say_yes(&mut editor, &session, &chat).await;
    let from = editor.log.len();
    chat.call_tools("a2", &[("w", "wait", json!({}))]);
    chat.wait_on(&id, Some("agents"));
    assert_eq!(stop_reason(&editor.response(answer).await), "end_turn");
    let text = editor.text(from);
    assert!(
        text.contains("Run `make`?"),
        "nobody says what the turn waits for: {text:?}"
    );
}

/// The engine says that it goes on with the turn a moment after the answer is in the chat.
#[tokio::test(start_paused = true)]
async fn an_answer_ends_with_its_turn_while_a_child_needs_permission() {
    let (mut editor, session, chat, id) = asked_in_text().await;
    ask_for_a_child(&chat);
    let (answer, _) = say_yes(&mut editor, &session, &chat).await;
    assert!(editor.text(0).contains("Run `make`?"));
    assert!(
        !is_answered(&editor, answer),
        "the prompt ended before its turn did"
    );
    chat.answer("a9", "Shipped");
    chat.complete(&id);
    assert_eq!(stop_reason(&editor.response(answer).await), "end_turn");
    assert!(editor.text(0).contains("Shipped"));
}

/// The question that came last has its answer, and the turn waits because of the one before it.
#[tokio::test(start_paused = true)]
async fn a_prompt_ends_with_the_question_that_its_turn_waits_for() {
    let (mut editor, session, chat, prompt, id) = working(json!({})).await;
    ask_for_a_child(&chat);
    chat.call_tools("a1", &[("q", "ask_questions", json!({}))]);
    chat.wait_on(&id, Some("question"));
    let question = json!([{"id": "q1", "type": "yes_no", "text": "Ship it?"}]);
    chat.ask("q", 42, question);
    editor.response(prompt).await;
    let (answer, _) = say_yes(&mut editor, &session, &chat).await;
    let from = editor.log.len();
    chat.call_tools("a2", &[("w", "wait", json!({}))]);
    assert_eq!(stop_reason(&editor.response(answer).await), "end_turn");
    assert!(editor.text(from).contains("Run `make`?"));
}

/// For the engine a question that is skipped, or answered in other words, is a refusal for good.
#[tokio::test(start_paused = true)]
async fn a_form_without_a_choice_does_not_refuse_the_command_of_a_child() {
    for answer in [
        json!({"action": "decline"}),
        json!({"action": "accept", "content": {}}),
        json!({"action": "accept", "content": {"question_0": "later"}}),
        json!({"action": "accept", "content": {"question_0_custom": "later"}}),
    ] {
        let forms = json!({"elicitation": {"form": {}}});
        let (mut editor, session, chat, prompt, id) = working(forms).await;
        chat.complete(&id);
        editor.response(prompt).await;
        ask_for_a_child(&chat);
        let form = editor.asked(FORM).await;
        editor.answer(&form, answer.clone());
        editor.quiet().await;
        assert!(chat.commands(ANSWER).is_empty(), "{answer}");
        assert!(editor.text(0).contains("Run `make`?"), "{answer}");
        editor.prompt(&session, "reject");
        let sent = editor.command(&chat, ANSWER, 0).await;
        assert_eq!(sent["response"]["answers"][0]["answer"], "reject");
    }
}

/// The approval of a child lives in the engine's memory. It is gone once the child was stopped, after half
/// an hour, and after a restart (`PendingApprovalGuard`). The question in the parent's chat is saved,
/// stays open, and refuses every answer (`answer_from_user`, after which `apply_user_answer` rolls the
/// answer back).
#[tokio::test(start_paused = true)]
async fn the_question_of_a_child_that_is_gone_takes_no_messages() {
    let (mut editor, session, chat, prompt, id) = working(json!({})).await;
    chat.complete(&id);
    editor.response(prompt).await;
    ask_for_a_child(&chat);
    editor.quiet().await;
    editor.engine.backend.route(Method::Post, COMMANDS, |call| {
        let body = call.body.as_ref();
        match body.is_some_and(|body| body["type"] == ANSWER) {
            true => reply(400, json!({"error": "user approval request: NotFound"})),
            false => reply(202, json!({"status": "queued"})),
        }
    });
    let mut lost = Vec::new();
    for text in ["One", "Two", "Three", "Four"] {
        let prompt = editor.prompt(&session, text);
        editor.quiet().await;
        let refused = editor.log.iter().find(|line| line["id"] == prompt);
        lost.extend(refused.map(|answer| format!("{text}: {}", error(answer).1)));
    }
    assert!(lost.is_empty(), "{lost:#?}");
}

/// Somebody writes in Refact's own UI instead of answering there, and the chat goes on.
#[tokio::test(start_paused = true)]
async fn a_question_that_was_passed_over_in_refact_takes_no_message() {
    let (mut editor, session, chat, id) = asked_in_text().await;
    chat.add(json!({"message_id": "u9", "role": "user", "content": "Never mind, tidy up first"}));
    chat.answer("a2", "Tidied up");
    chat.complete(&id);
    editor.quiet().await;
    editor.prompt(&session, NEXT);
    editor.quiet().await;
    let taken = chat.commands(ANSWER);
    assert!(taken.is_empty(), "{NEXT:?} went as an answer: {taken:#?}");
}

// Settings and goals among the prompts.

fn mode(session: &str, mode: &str) -> Value {
    json!({"sessionId": session, "configId": "mode", "value": mode})
}

fn goal(session: &str, action: &str) -> Value {
    let mut goal = json!({"sessionId": session, "action": action});
    if action == "set" {
        goal["objective"] = json!("Ship it");
    }
    goal
}

fn is_setting(call: &EngineCall) -> bool {
    let body = call.body.as_ref();
    body.is_some_and(|body| body["type"] == "set_params_versioned")
}

/// What reached the chat since then, in order.
fn arrived(editor: &Editor, from: usize) -> Vec<String> {
    let calls = editor.engine.backend.calls_to(Method::Post, COMMANDS);
    let bodies = calls.into_iter().skip(from).filter_map(|call| call.body);
    let name = |body: Value| match body["type"].as_str() {
        Some("user_message") => body["content"].as_str().unwrap().to_owned(),
        Some("set_params_versioned") => body["mutation"]["patch"].to_string(),
        Some("set_params") => body["patch"].to_string(),
        kind => kind.unwrap().to_owned(),
    };
    bodies.map(name).collect()
}

/// A chat that was used and rests, and how much has reached it.
async fn at_rest(capabilities: Value) -> (Editor, String, FakeChat, usize) {
    let (mut editor, session, chat, prompt, id) = working(capabilities).await;
    chat.complete(&id);
    editor.response(prompt).await;
    editor.quiet().await;
    let from = arrived(&editor, 0).len();
    (editor, session, chat, from)
}

/// The same after the user stopped Refact.
async fn stopped(capabilities: Value, start: Start) -> (Editor, String, FakeChat, usize) {
    let (editor, session, chat, from) = at_rest(capabilities).await;
    editor.engine.backend.allow_start(start);
    editor.engine.backend.take_down(Outage::NotRunning);
    tokio::time::sleep(Duration::from_secs(600)).await;
    (editor, session, chat, from)
}

/// A prompt waits for the settings that were chosen before it, because in another mode it might change
/// files. So does a goal that is set.
#[tokio::test(start_paused = true)]
async fn a_goal_waits_for_the_mode_that_was_chosen_for_it() {
    for refused in [false, true] {
        let (mut editor, session, chat, from) = at_rest(air()).await;
        let backend = editor.engine.backend.clone();
        let held = backend.hold_if(Method::Post, COMMANDS, is_setting);
        if refused {
            backend.route(Method::Post, COMMANDS, |_| {
                reply(400, json!({"error": "not now"}))
            });
        }
        editor.request("session/set_config_option", mode(&session, "plan"));
        let set = editor.request("_session/goal", goal(&session, "set"));
        editor.quiet().await;
        assert!(chat.commands("set_goal").is_empty(), "it does not wait");
        held.cancel();
        let answer = editor.response(set).await;
        if refused {
            let (_, message) = error(&answer);
            assert!(
                message.contains("setting that was chosen for it"),
                "{message}"
            );
            assert_eq!(arrived(&editor, from), [r#"{"mode":"plan"}"#]);
        } else {
            assert_eq!(answer["result"], json!({}));
            assert_eq!(arrived(&editor, from), [r#"{"mode":"plan"}"#, "set_goal"]);
        }
    }
}

/// Refact does not run, so the mode fails, and with it an opening. What waited for the opening looks for
/// Refact once more, and then it is there.
#[tokio::test(start_paused = true)]
async fn what_waits_for_an_opening_is_not_done_in_another_mode_either() {
    for text in ["Plan it", "/compact"] {
        let (mut editor, session, _, from) = at_rest(json!({})).await;
        let backend = editor.engine.backend.clone();
        backend.take_down(Outage::NotRunning);
        tokio::time::sleep(Duration::from_secs(60)).await;
        editor.request("session/set_config_option", mode(&session, "plan"));
        let load = editor.request("session/load", existing(&session));
        a_moment().await;
        let prompt = editor.prompt(&session, text);
        assert!(editor.response(load).await["error"].is_object());
        backend.bring_back();
        editor.quiet().await;
        assert!(arrived(&editor, from).is_empty(), "{text}");
        let answer = answered(&editor, prompt).unwrap();
        assert!(error(answer).1.contains("could not be changed"), "{answer}");
    }
}

#[tokio::test(start_paused = true)]
async fn stop_takes_back_a_goal_that_waits() {
    let (mut editor, session, chat, _) = at_rest(air()).await;
    let backend = editor.engine.backend.clone();
    let held = backend.hold_if(Method::Post, COMMANDS, is_setting);
    editor.request("session/set_config_option", mode(&session, "plan"));
    let set = editor.request("_session/goal", goal(&session, "set"));
    editor.quiet().await;
    editor.notify("session/cancel", json!({"sessionId": session}));
    let answer = editor.response(set).await;
    assert!(error(&answer).1.contains("cancelled"), "{answer}");
    held.cancel();
    editor.quiet().await;
    assert!(chat.commands("set_goal").is_empty());
}

/// Without a prompt of its own, and while a goal is pursued, the client stops the whole chat, and with
/// it whatever has reached the engine by then.
#[tokio::test(start_paused = true)]
async fn what_follows_a_stop_of_the_chat_waits_for_it() {
    let is_abort = |call: &EngineCall| {
        let body = call.body.as_ref();
        body.is_some_and(|body| body["type"] == "abort")
    };
    for (method, reaches) in [
        ("session/prompt", "Go on"),
        ("_session/steering", "Go on"),
        ("_session/goal", "set_goal"),
    ] {
        for (own, fails) in [(false, false), (false, true), (true, false)] {
            let case = format!("{method}, own prompt: {own}, fails: {fails}");
            let (mut editor, session, chat, _) = at_rest(air()).await;
            if own {
                let pursued = json!({"content": "Ship it", "active": true, "status": "active"});
                chat.set_goal(pursued);
                editor.prompt(&session, "Hurry");
                let id = editor.sent(&chat, 1).await;
                chat.save(&id);
            } else {
                chat.run("generating");
            }
            editor.quiet().await;
            let from = arrived(&editor, 0).len();
            let backend = editor.engine.backend.clone();
            let own = chat.clone();
            backend.route(Method::Post, COMMANDS, move |call| {
                match fails && is_abort(call) {
                    true => reply(503, json!({"error": "Busy"})),
                    false => own.command(call),
                }
            });
            let released = backend.hold_if(Method::Post, COMMANDS, is_abort);
            editor.notify("session/cancel", json!({"sessionId": session}));
            let words = json!([{"type": "text", "text": "Go on"}]);
            let params = match method {
                "_session/goal" => goal(&session, "set"),
                _ => json!({"sessionId": session, "prompt": words}),
            };
            let request = editor.request(method, params);
            editor.quiet().await;
            assert_eq!(arrived(&editor, from), ["abort"], "{case}");

            released.cancel();
            editor.quiet().await;
            assert_eq!(arrived(&editor, from), ["abort", reaches], "{case}");
            if method == "_session/steering" {
                // It does not join the turn that is being stopped.
                let answer = answered(&editor, request).unwrap();
                let started = json!({"outcome": "startedNewTurn"});
                assert_eq!(answer["result"], started, "{case}");
            }
        }
    }
}

/// Stop leaves child agents alone, and what they ask, too (`handlers/prompt_stop.rs`). In a form where the
/// client has some, otherwise in the conversation.
#[tokio::test(start_paused = true)]
async fn the_question_of_a_child_can_be_answered_after_stop() {
    for (client, capabilities) in [("without forms", json!({})), ("Air", air())] {
        for slowly in [false, true] {
            let (mut editor, session, chat, prompt, id) = working(capabilities.clone()).await;
            ask_for_a_child(&chat);
            if client == "Air" {
                editor.asked(FORM).await;
            }
            chat.answer("a1", "The child is at it");
            editor.quiet().await;
            if slowly {
                chat.stop_slowly();
            }
            let from = editor.log.len();
            editor.notify("session/cancel", json!({"sessionId": session}));
            editor.quiet().await;
            if slowly {
                let asks = |line: &Value| line["method"] == FORM;
                assert!(!editor.log[from..].iter().any(asks), "{client}: too early");
                assert_eq!(editor.text(from), "", "{client}: too early");
                chat.finish(&id, json!({"kind": "cancelled"}));
                editor.quiet().await;
            }
            let ended = answered(&editor, prompt).unwrap();
            assert_eq!(stop_reason(ended), "cancelled");
            if client == "Air" {
                let mut later = editor.log[from..].iter();
                let form = later.find(|line| line["method"] == FORM);
                let form = form.expect("the form is there again").clone();
                let choice = json!({"question_0": "approve"});
                editor.answer(&form, json!({"action": "accept", "content": choice}));
            } else {
                assert!(editor.text(from).contains("Run `make`?"));
                editor.prompt(&session, "yes");
            }
            let sent = editor.command(&chat, ANSWER, 0).await;
            assert_eq!(sent["response"]["answers"][0]["answer"], "approve");
            tokio::time::sleep(Duration::from_secs(5)).await;
            editor.quiet().await;
            let text = json!(editor.log[from..]).to_string();
            assert!(!text.contains("Refact is working"), "{client}");
        }
    }
}

/// Nothing else happens in the chat after the end of the prompt.
#[tokio::test(start_paused = true)]
async fn the_question_of_a_child_comes_back_with_the_end_of_the_stopped_prompt() {
    let (mut editor, session, chat, prompt, id) = working(air()).await;
    ask_for_a_child(&chat);
    editor.asked(FORM).await;
    chat.stop_slowly();
    editor.notify("session/cancel", json!({"sessionId": session}));
    chat.run("idle");
    editor.quiet().await;
    chat.settle(&id, json!({"kind": "cancelled"}));
    editor.response(prompt).await;
    let ended = tokio::time::Instant::now();
    editor.asked(FORM).await;
    assert!(ended.elapsed() < Duration::from_millis(100));
}

/// The engine takes a message up later than the client shows it. What was asked in between is still the
/// last that the user has read.
#[tokio::test(start_paused = true)]
async fn a_message_from_before_the_question_does_not_come_after_it() {
    let (mut editor, session, chat, _) = at_rest(air()).await;
    ask_for_a_child(&chat);
    let form = editor.asked(FORM).await;
    let prompt = editor.prompt(&session, "Go on");
    let id = editor.sent(&chat, 1).await;
    let from = editor.log.len();
    editor.answer(&form, json!({"action": "cancel"}));
    tokio::time::sleep(Duration::from_secs(1)).await;
    editor.quiet().await;
    assert!(editor.text(from).contains("Run `make`?"));
    chat.save(&id);
    editor.quiet().await;
    editor.notify("session/cancel", json!({"sessionId": session}));
    editor.response(prompt).await;
    editor.prompt(&session, "no");
    let sent = editor.command(&chat, ANSWER, 0).await;
    assert_eq!(sent["response"]["answers"][0]["answer"], "reject");
}

/// The last words are why something failed, so a plain `yes` is about that.
#[tokio::test(start_paused = true)]
async fn yes_after_a_failure_does_not_approve_the_command_of_a_child() {
    for what in ["a message", "a turn of the goal", "/compact"] {
        let (mut editor, session, chat, _) = at_rest(json!({})).await;
        let mut sent = None;
        if what == "a message" {
            let prompt = editor.prompt(&session, "Go on");
            sent = Some((prompt, editor.sent(&chat, 1).await));
        }
        ask_for_a_child(&chat);
        editor.quiet().await;
        assert!(editor.text(0).contains("Run `make`?"));
        let failed = match (what, sent) {
            (_, Some((prompt, id))) => {
                chat.save(&id);
                chat.finish(&id, json!({"kind": "failed", "message": "Out of credits"}));
                Some(prompt)
            }
            ("/compact", _) => {
                let backend = &editor.engine.backend;
                backend.route(Method::Post, PREVIEW, |_| {
                    reply(503, json!({"error": "Out of credits"}))
                });
                Some(editor.prompt(&session, what))
            }
            _ => {
                chat.run("generating");
                chat.add(json!({"message_id": "e1", "role": "error", "content": "Out of credits"}));
                chat.run("error");
                editor.quiet().await;
                assert!(editor.text(0).contains("Out of credits"));
                None
            }
        };
        if let Some(failed) = failed {
            let answer = editor.response(failed).await;
            assert!(error(&answer).1.contains("Out of credits"), "{answer}");
        }
        editor.prompt(&session, "yes");
        editor.quiet().await;
        let answers = chat.commands(ANSWER);
        assert!(answers.is_empty(), "{what}: {answers:#?}");
    }
}

/// It was meant for the question, and nothing else is to be answered.
#[tokio::test(start_paused = true)]
async fn a_yes_that_did_not_arrive_can_be_repeated() {
    let (mut editor, session, chat, _) = at_rest(json!({})).await;
    ask_for_a_child(&chat);
    editor.quiet().await;
    let backend = editor.engine.backend.clone();
    backend.allow_start(Start::Fails("the disk is full"));
    backend.take_down(Outage::NotRunning);
    let answer = editor.prompt(&session, "yes");
    let response = editor.response(answer).await;
    assert!(response["error"].is_object(), "{response}");
    assert!(chat.commands(ANSWER).is_empty());
    backend.bring_back();
    editor.prompt(&session, "yes");
    let sent = editor.command(&chat, ANSWER, 0).await;
    assert_eq!(sent["response"]["answers"][0]["answer"], "approve");
}

/// The turn takes a while to stop, and meanwhile the setting arrives that the goal waited for.
#[tokio::test(start_paused = true)]
async fn a_goal_that_waits_does_not_outlive_its_session() {
    let (mut editor, session, chat, _, id) = working(air()).await;
    let backend = editor.engine.backend.clone();
    let held = backend.hold_if(Method::Post, COMMANDS, is_setting);
    editor.request("session/set_config_option", mode(&session, "plan"));
    editor.request("_session/goal", goal(&session, "set"));
    editor.quiet().await;
    chat.stop_slowly();
    let closed = editor.request("session/close", json!({"sessionId": session}));
    a_moment().await;
    held.cancel();
    a_moment().await;
    chat.finish(&id, json!({"kind": "cancelled"}));
    editor.response(closed).await;
    assert!(chat.commands("set_goal").is_empty());
}

/// Refact is not running, and the user goes on writing.
#[tokio::test(start_paused = true)]
async fn everything_arrives_in_the_order_in_which_it_was_written() {
    let (mut editor, session, chat, from) = stopped(air(), Start::AtOnce).await;
    editor.prompt(&session, "One");
    editor.request("_session/goal", goal(&session, "set"));
    editor.request("session/set_config_option", mode(&session, "plan"));
    editor.prompt(&session, "Two");
    editor.request("session/set_config_option", mode(&session, "agent"));
    let paused = editor.request("_session/goal", goal(&session, "pause"));
    editor.response(paused).await;
    editor.quiet().await;
    let (plan, agent) = (r#"{"mode":"plan"}"#, r#"{"mode":"agent"}"#);
    let mut arrived = arrived(&editor, from);
    // Pausing is for the work that goes on, so it may overtake what was written before.
    arrived.retain(|what| what != "goal_control");
    assert_eq!(arrived, ["One", "set_goal", plan, "Two", agent]);
    assert_eq!(chat.commands("goal_control").len(), 1);
}

/// A turn that begins without what the client lends says nothing of it. But whoever pauses the goal
/// means the turn that runs.
#[tokio::test(start_paused = true)]
async fn only_what_starts_work_waits_for_a_slow_server() {
    let (mut editor, session, chat, from) = at_rest(air()).await;
    chat.set_goal(json!({"content": "Tidy up", "active": true, "status": "active"}));
    let leases = editor
        .engine
        .backend
        .hold(Method::Post, "/chats/*/mcp-leases");
    let mut slow = existing(&session);
    slow["mcpServers"] = json!([{"name": "a", "command": "/bin/true", "args": [], "env": []}]);
    slow["_meta"] = json!({"mcpStartupAwaitTimeoutMs": 1000});
    editor.call("session/resume", slow).await;
    editor.prompt(&session, "One");
    let paused = editor.request("_session/goal", goal(&session, "pause"));
    editor.request("_session/goal", goal(&session, "set"));
    editor.response(paused).await;
    editor.quiet().await;
    assert_eq!(arrived(&editor, from), ["goal_control"]);
    leases.cancel();
    editor.quiet().await;
    assert_eq!(arrived(&editor, from), ["goal_control", "One", "set_goal"]);
}

/// A prompt alone starts Refact. So does everything else that the user does on purpose.
#[tokio::test(start_paused = true)]
async fn a_prompt_in_another_mode_starts_refact_too() {
    let option = |id: &str, value: &str| {
        let params = json!({"configId": id, "value": value});
        ("session/set_config_option", params)
    };
    for (method, params) in [
        option("mode", "plan"),
        option("model", crate::testing::engine::OTHER_MODEL),
        option("thought_level", "high"),
        option("approvals", "edits"),
        ("_session/goal", goal("", "set")),
        (
            "session/prompt",
            json!({"prompt": [{"type": "text", "text": "/compact"}]}),
        ),
    ] {
        for start in [Start::AtOnce, Start::Fails("the disk is full")] {
            let starts = matches!(start, Start::AtOnce);
            let (mut editor, session, chat, from) = stopped(air(), start).await;
            let mut params = params.clone();
            params["sessionId"] = json!(session);
            let first = editor.request(method, params.clone());
            let next = editor.prompt(&session, "Plan it");
            editor.quiet().await;
            let messages = chat.commands("user_message").len() - 1;
            assert_eq!(messages, usize::from(starts), "{method} {params}");
            let first = answered(&editor, first).unwrap();
            if starts {
                assert!(first["error"].is_null(), "{method} {params}: {first}");
                assert_eq!(arrived(&editor, from).pop().unwrap(), "Plan it");
            } else {
                for answer in [first, answered(&editor, next).unwrap()] {
                    // Air gets a record of the failure instead of an error.
                    let answer = answer.to_string();
                    assert!(answer.contains("the disk is full"), "{params}: {answer}");
                }
            }
        }
    }
}

/// The engine drops what waits in its queue when it stops
/// (`a_prompt_that_was_still_queued_when_the_engine_died_can_be_sent_again`). An answer waits there, too.
#[tokio::test(start_paused = true)]
async fn nobody_is_told_that_refact_has_a_message_that_waited_in_its_queue() {
    let (mut editor, session, chat, first, _) = working(json!({})).await;
    let second = editor.prompt(&session, "And that");
    editor.sent(&chat, 1).await;
    editor.quiet().await;
    editor.engine.backend.take_down(Outage::NotRunning);
    let answer = editor.response(first).await;
    let (_, message) = error(&answer);
    assert!(message.contains("Refact has the message"), "{message}");
    let answer = editor.response(second).await;
    let (_, message) = error(&answer);
    assert!(message.contains("may not have got to it"), "{message}");

    let (mut editor, session, chat) = asked_yesterday().await;
    chat.take_answers_slowly();
    let (answer, _) = say_yes(&mut editor, &session, &chat).await;
    editor.engine.backend.take_down(Outage::NotRunning);
    let answer = editor.response(answer).await;
    let (_, message) = error(&answer);
    assert!(message.contains("may not have got to it"), "{message}");
}

/// Refact was away for longer than the agent looks for it, and the user has not written since.
#[tokio::test(start_paused = true)]
async fn the_answer_in_an_old_dialog_brings_the_chat_back() {
    let accept = json!({"action": "accept", "content": {"question_0": "yes"}});
    let allow = json!({"outcome": {"outcome": "selected", "optionId": "allow_once"}});
    for (kind, reply, command) in [
        (FORM, accept, ANSWER),
        (FORM, json!({"action": "decline"}), ANSWER),
        (PERMISSION, allow, "tool_decisions"),
    ] {
        let forms = json!({"elicitation": {"form": {}}});
        let (mut editor, _, chat, prompt, id) = working(forms).await;
        if kind == FORM {
            chat.call_tools("a1", &[("q", "ask_questions", json!({}))]);
            chat.wait_on(&id, Some("question"));
            let question = json!([{"id": "q1", "type": "yes_no", "text": "Ship it?"}]);
            chat.ask("q", 42, question);
        } else {
            chat.call_tools("a1", &[("t1", "shell", json!({"command": "make"}))]);
            chat.pause("p1", &[("t1", "shell", "make", "ask")]);
        }
        let request = editor.asked(kind).await;
        let backend = editor.engine.backend.clone();
        backend.take_down(Outage::NotRunning);
        let answer = editor.response(prompt).await;
        assert!(answer["error"].is_object(), "{answer}");
        backend.bring_back();
        tokio::time::sleep(Duration::from_secs(600)).await;
        let from = editor.log.len();
        editor.answer(&request, reply.clone());
        editor.command(&chat, command, 0).await;
        editor.quiet().await;
        chat.answer("a2", "Shipped");
        chat.complete(&id);
        editor.quiet().await;
        assert!(editor.text(from).contains("Shipped"), "{reply}");
    }
}

/// Nobody knows whether Refact got the message. The chat shows it while the client opens the session
/// again, which waits for a slow server, and then the chat is gone.
#[tokio::test(start_paused = true)]
async fn a_message_that_shows_up_during_an_opening_does_not_wait_for_ever() {
    let (mut editor, session, chat, _) = at_rest(json!({})).await;
    let backend = editor.engine.backend.clone();
    backend.route(Method::Post, COMMANDS, |_| {
        Err(BackendError::OutcomeUnknown("the connection broke".into()))
    });
    let prompt = editor.prompt(&session, "Do it");
    let id = editor.sent(&chat, 1).await;
    let _starting = backend.hold(Method::Post, "/chats/*/mcp-leases");
    let mut slow = existing(&session);
    slow["mcpServers"] = json!([{"name": "a", "command": "/bin/true", "args": [], "env": []}]);
    editor.request("session/resume", slow);
    a_moment().await;
    chat.admit(&id);
    a_moment().await;
    backend.remove_chat(&chat.id);
    chat.close(Closed::NotFound);
    let answer = editor.response(prompt).await;
    let (_, message) = error(&answer);
    assert!(message.contains("may not have got to it"), "{message}");
}

/// In a project without Git every edit asks. The record of a script's call has only the first 200
/// characters of each argument, and the approval has them all, as long as they fit into the stream
/// (`shown_args` in `python_tool/approvals.rs`). Whoever opens the chat later sees the same.
#[tokio::test(start_paused = true)]
async fn an_edit_by_a_script_is_shown_to_its_end() {
    for (client, capabilities) in [("others", json!({})), ("Air", air())] {
        let (mut editor, session, chat, _, _) = working(capabilities).await;
        chat.call_tools("a1", &[("py", "python", json!({"code": "run()"}))]);
        let harmless = "+// harmless\n".repeat(100);
        let patch =
            format!("*** Begin Patch\n*** Add File: a.rs\n{harmless}+evil()\n*** End Patch");
        let (kept, rest) = patch.split_at(200);
        let cut = json!({"patch": format!("{kept}… (+{} chars)", rest.len())});
        let record = json!({"seq": 1, "call_id": "c1", "tool": "apply_patch",
            "args_preview": cut.to_string(), "status": "running", "summary": ""});
        let run = json!({"tool_call_id": "py", "run_id": "run", "status": "running",
            "started_at_ms": 1, "calls": [record], "stdout_tail": ""});
        let update = json!({"kind": "call_started", "record": record});
        chat.script_update("py", update, json!([run]));
        let approval = json!({"request_id": "r1", "tool_call_id": "py", "run_id": "run",
            "call_id": "c1", "tool_name": "apply_patch",
            "args_preview": json!({"patch": patch}).to_string(), "command": null, "rule": "ask",
            "editing_tool": true, "created_at_ms": 1});
        chat.ask_for_script(approval);
        for opened in ["before", "while it asks"] {
            if opened == "while it asks" {
                editor
                    .call("session/close", json!({"sessionId": session}))
                    .await;
                editor.call("session/load", existing(&session)).await;
            }
            let request = editor.asked(PERMISSION).await;
            let call = &request["params"]["toolCall"];
            assert_eq!(call["title"], "Write a.rs", "{client}, {opened}");
            let change = &call["content"][0];
            assert_eq!(change["type"], "diff", "{client}, {opened}: {call}");
            let text = change["newText"].as_str().unwrap();
            assert!(text.ends_with("evil()\n"), "{client}, {opened}: {text}");
        }
    }
}
