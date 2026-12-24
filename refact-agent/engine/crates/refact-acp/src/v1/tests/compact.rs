//! `/compact`: Refact shortens the conversation when the user asks for it.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use tokio::time::{sleep, Instant};
use tokio_util::sync::CancellationToken;

use super::air::{air, of};
use super::review_prompts::ask_for_a_child;
use super::settings::{is_setting, set_mode};
use super::*;
use crate::backend::{BackendError, Closed, EngineCall, Frame, Topic};
use crate::testing::engine::OTHER_MODEL;
use crate::testing::{reply, Outage, Start};

pub(super) const PREVIEW: &str = "/chats/*/trajectory/llm-compress/preview";
pub(super) const APPLY: &str = "/chats/*/trajectory/llm-compress/apply";
const CHANGED: &str = "Chat changed since preview; preview again";

pub(super) fn refused(reason: &str) -> Value {
    json!({"applied": false, "reason": reason, "stats": {}})
}

fn previews(editor: &Editor) -> usize {
    editor.engine.backend.calls_to(Method::Post, PREVIEW).len()
}

fn applies(editor: &Editor) -> Vec<EngineCall> {
    editor.engine.backend.calls_to(Method::Post, APPLY)
}

/// The messages that reached the chat.
fn sent(chat: &FakeChat) -> Vec<Value> {
    let sent = chat.commands("user_message").into_iter();
    sent.map(|body| body["content"].clone()).collect()
}

/// What reached the engine, in order: messages, changed settings and requests to compact.
fn arrived(editor: &Editor) -> Vec<Value> {
    let calls = editor.engine.backend.calls().into_iter();
    let body = |call: EngineCall| Some((call.path, call.body?));
    calls
        .filter_map(body)
        .filter_map(|(path, body)| match body["type"].as_str() {
            Some("user_message") => Some(body["content"].clone()),
            Some("set_params_versioned") => Some(body["mutation"]["patch"].clone()),
            _ => path
                .ends_with("/llm-compress/apply")
                .then(|| json!("/compact")),
        })
        .collect()
}

/// A chat with one finished turn.
async fn used_with(capabilities: Value) -> (Editor, String, FakeChat) {
    let (mut editor, session, chat) = Editor::with_session_and(capabilities).await;
    let (prompt, id) = working(&mut editor, &session, &chat, 0).await;
    chat.answer("a0", "Hi");
    chat.complete(&id);
    editor.response(prompt).await;
    editor.quiet().await;
    (editor, session, chat)
}

async fn used() -> (Editor, String, FakeChat) {
    used_with(json!({})).await
}

/// Starts the turn with this position: the request and the engine's name for it.
async fn working(
    editor: &mut Editor,
    session: &str,
    chat: &FakeChat,
    index: usize,
) -> (u64, String) {
    let prompt = editor.prompt(session, "Work");
    let id = editor.sent(chat, index).await;
    chat.save(&id);
    (prompt, id)
}

/// A compaction that the engine is at work on, for as long as the test wants.
async fn compacting(editor: &mut Editor, session: &str, chat: &FakeChat) -> u64 {
    editor.engine.backend.hold(Method::Post, APPLY);
    let prompt = editor.prompt(session, "/compact");
    let backend = &editor.engine.backend;
    backend.wait_for_call(Method::Post, APPLY, 0).await;
    chat.compaction_phase("running");
    editor.quiet().await;
    prompt
}

fn stop_reason(answer: &Value) -> &str {
    answer["result"]["stopReason"].as_str().unwrap_or_default()
}

fn answered(editor: &Editor, prompt: u64) -> usize {
    let lines = editor.log.iter();
    lines
        .filter(|line| line["id"] == prompt && line.get("method").is_none())
        .count()
}

/// The only answer to the prompt, now and later.
async fn end(editor: &mut Editor, prompt: u64) -> Value {
    let answer = editor.response(prompt).await;
    editor.quiet().await;
    sleep(Duration::from_secs(120)).await;
    editor.quiet().await;
    assert_eq!(answered(editor, prompt), 1);
    answer
}

/// Runs the command to its end and returns what the agent said.
async fn said(editor: &mut Editor, session: &str, text: &str) -> String {
    let from = editor.log.len();
    let prompt = editor.prompt(session, text);
    let answer = editor.response(prompt).await;
    assert_eq!(stop_reason(&answer), "end_turn", "{answer}");
    editor.text(from)
}

/// The states of compactions that were shown since `from` in the log.
fn shown(editor: &Editor, from: usize) -> Vec<Value> {
    let calls = editor.updates(from).into_iter();
    calls
        .filter(|(kind, _)| kind == "tool_call")
        .map(|(_, call)| call["status"].clone())
        .collect()
}

#[tokio::test(start_paused = true)]
async fn the_command_is_listed_unless_the_user_has_one_of_that_name() {
    let listed = |editor: &Editor| {
        let updates = editor.updates(0).into_iter().rev();
        let mut lists = updates.filter(|(kind, _)| kind == "available_commands_update");
        let commands = lists.next().unwrap().1["availableCommands"].clone();
        let commands = commands.as_array().unwrap().clone().into_iter();
        let named = commands.filter(|command| command["name"] == "compact");
        named
            .map(|command| command["description"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let (editor, ..) = Editor::with_session().await;
    assert_eq!(listed(&editor).len(), 1);
    assert!(!listed(&editor)[0].is_empty());

    let own = json!({"name": "compact", "description": "Mine", "user_invocable": true});
    for (commands, skills) in [(json!([own]), json!([])), (json!([]), json!([own]))] {
        let (mut editor, session, chat) = used().await;
        editor.engine.backend.publish(
            Topic::project("catalog.commands"),
            Frame::Snapshot(json!({"commands": commands, "skills": skills})),
        );
        editor.quiet().await;
        assert_eq!(listed(&editor), ["Mine"]);
        editor.prompt(&session, "/compact");
        editor.sent(&chat, 1).await;
        assert_eq!(sent(&chat)[1], "/compact");
        assert_eq!(previews(&editor), 0);
    }
}

#[tokio::test(start_paused = true)]
async fn refact_compacts_without_asking_the_model() {
    let (mut editor, session, chat) = used().await;
    let from = editor.log.len();
    let prompt = editor.prompt(&session, " \n/compact\n ");
    let answer = end(&mut editor, prompt).await;
    assert_eq!(stop_reason(&answer), "end_turn", "{answer}");
    let calls = applies(&editor);
    assert_eq!(calls.len(), 1);
    let expected = json!({"options": {"expected_trajectory_version": 2}});
    assert_eq!(calls[0].body, Some(expected));
    // Longer than the daemon waits for its engine.
    assert!(calls[0].timeout.unwrap() > Duration::from_secs(300));
    assert_eq!(sent(&chat).len(), 1);
    // The conversation shows it, once.
    assert_eq!(shown(&editor, from), ["in_progress", "completed"]);
    assert_eq!(editor.text(from), "");
}

/// The answer to the request can overtake the stream.
#[tokio::test(start_paused = true)]
async fn the_end_is_shown_before_the_prompt_ends() {
    let (mut editor, session, chat) = used().await;
    let overloaded = "The provider is overloaded";
    for (answer, phase, words) in [
        (
            json!({"applied": true, "reason": null, "stats": {}}),
            None,
            "",
        ),
        (refused(overloaded), Some("failed"), overloaded),
    ] {
        let backend = &editor.engine.backend;
        backend.route(Method::Post, APPLY, move |_| reply(200, answer.clone()));
        let from = editor.log.len();
        let prompt = editor.prompt(&session, "/compact");
        editor.quiet().await;
        chat.compaction_phase("running");
        editor.quiet().await;
        assert_eq!(answered(&editor, prompt), 0);
        match phase {
            Some(phase) => chat.compaction_phase(phase),
            None => chat.finish_compaction(),
        }
        let answer = editor.response(prompt).await;
        assert_eq!(stop_reason(&answer), "end_turn");
        assert_eq!(shown(&editor, from).len(), 2, "the end came too soon");
        assert!(editor.text(from).contains(words));
    }

    // Refact has confirmed it, so a stream that never shows it changes nothing.
    let backend = &editor.engine.backend;
    backend.route(Method::Post, APPLY, |_| {
        reply(200, json!({"applied": true, "reason": null, "stats": {}}))
    });
    assert_eq!(said(&mut editor, &session, "/compact").await, "");
}

#[tokio::test(start_paused = true)]
async fn a_refusal_is_said_in_words_that_fit_an_editor() {
    let (mut editor, session, chat) = used().await;
    for (reason, words) in [
        (
            "There is no completed context to rebuild before the pending turn.",
            "nothing to compact",
        ),
        (
            "A tool call in the current context has no result yet. Resolve the pending tool call before rebuilding.",
            "no result yet",
        ),
        (
            "Another context operation is pending. Try again after it finishes.",
            "already",
        ),
        ("The model demo/large is gone", "The model demo/large is gone"),
    ] {
        let backend = &editor.engine.backend;
        backend.route(Method::Post, PREVIEW, move |_| {
            reply(200, json!({"eligible": false, "trajectory_version": null, "reason": reason}))
        });
        let text = said(&mut editor, &session, "/compact").await;
        assert!(text.contains(words), "{text}");
        assert!(!text.contains("rebuil"), "{text}");
    }
    assert!(applies(&editor).is_empty());

    let eligible = json!({"eligible": true, "trajectory_version": 2, "reason": null});
    let backend = &editor.engine.backend;
    backend.route(Method::Post, PREVIEW, move |_| reply(200, eligible.clone()));
    for (phase, reason, words) in [
        (
            "failed",
            "Reconstruction produced no useful completed context",
            "no useful summary",
        ),
        (
            "failed",
            "Reconstruction requires a nonempty summary and next-action handoff",
            "no useful summary",
        ),
        (
            "failed",
            "Invalid reconstruction reference: MSG_ID:99",
            "no useful summary",
        ),
        (
            "skipped",
            "blocked by PreCompact hook: not on Fridays",
            "a hook refused it: not on Fridays",
        ),
        (
            "failed",
            "Context rebuild canceled: session changed",
            "changed meanwhile",
        ),
        (
            "failed",
            "Chat changed while PreCompact hook was running",
            "changed meanwhile",
        ),
        (
            "failed",
            "The provider is overloaded",
            "not compacted: The provider is overloaded",
        ),
    ] {
        let (own, before) = (chat.clone(), applies(&editor).len());
        editor.engine.backend.route(Method::Post, APPLY, move |_| {
            own.compaction_phase("checking");
            own.compaction_phase(phase);
            reply(200, refused(reason))
        });
        let text = said(&mut editor, &session, "/compact").await;
        assert!(text.contains(words), "{text}");
        editor.quiet().await;
        // The model may have been asked already, so it is not begun again.
        assert_eq!(applies(&editor).len(), before + 1);
    }
    assert_eq!(sent(&chat).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn an_engine_that_refuses_the_request_is_an_error() {
    let (mut editor, session, _) = used().await;
    for path in [PREVIEW, APPLY] {
        let backend = &editor.engine.backend;
        backend.route(Method::Post, path, |_| {
            reply(503, json!({"error": "Shutting down"}))
        });
        let prompt = editor.prompt(&session, "/compact");
        let answer = end(&mut editor, prompt).await;
        let (code, message) = error(&answer);
        assert_eq!(code, -32603, "{answer}");
        assert!(
            message.contains("not compacted: Shutting down"),
            "{message}"
        );
        let eligible = json!({"eligible": true, "trajectory_version": 2, "reason": null});
        let backend = &editor.engine.backend;
        backend.route(Method::Post, PREVIEW, move |_| reply(200, eligible.clone()));
    }
    assert_eq!(applies(&editor).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn more_than_the_command_is_refused_and_other_words_are_messages() {
    let (mut editor, session, chat) = used().await;
    let text = said(&mut editor, &session, "/compact keep the API notes").await;
    assert!(text.contains("/compact"), "{text}");
    for more in [
        json!({"type": "image", "mimeType": "image/png", "data": "AAAA"}),
        json!({"type": "resource_link", "name": "a.rs", "uri": "file:///work/demo/a.rs"}),
    ] {
        let blocks = json!([{"type": "text", "text": "/compact"}, more]);
        let from = editor.log.len();
        let request = json!({"sessionId": session, "prompt": blocks});
        let answer = editor.call("session/prompt", request).await;
        assert_eq!(stop_reason(&answer), "end_turn");
        assert!(editor.text(from).contains("/compact"));
    }
    assert_eq!(previews(&editor), 0);
    assert_eq!(sent(&chat).len(), 1);

    for (index, text) in ["/compactor", "What does /compact do?"].iter().enumerate() {
        editor.prompt(&session, text);
        editor.sent(&chat, index + 1).await;
        assert_eq!(sent(&chat)[index + 1], *text);
    }
    assert_eq!(previews(&editor), 0);
}

#[tokio::test(start_paused = true)]
async fn it_waits_for_the_running_turn_whoever_started_it() {
    let (mut editor, session, chat) = used().await;
    let (first, id) = working(&mut editor, &session, &chat, 1).await;
    let prompt = editor.prompt(&session, "/compact");
    editor.quiet().await;
    assert_eq!(previews(&editor), 0);
    chat.complete(&id);
    assert_eq!(stop_reason(&editor.response(first).await), "end_turn");
    assert_eq!(stop_reason(&editor.response(prompt).await), "end_turn");
    assert_eq!(applies(&editor).len(), 1);

    chat.run("generating");
    editor.quiet().await;
    let prompt = editor.prompt(&session, "/compact");
    editor.quiet().await;
    assert_eq!(previews(&editor), 1);
    chat.run("idle");
    assert_eq!(stop_reason(&editor.response(prompt).await), "end_turn");
    assert_eq!(applies(&editor).len(), 2);
    assert_eq!(sent(&chat).len(), 2);
}

fn steering(session: &str, text: &str) -> Value {
    json!({"sessionId": session, "prompt": [{"type": "text", "text": text}],
        "_meta": {"steering": {"idleBehavior": "promptRequired"}}})
}

#[tokio::test(start_paused = true)]
async fn nothing_joins_a_compaction_and_it_joins_no_turn() {
    let air = json!({"_meta": {"jetbrains": {"air": {"version": 1}}}});
    let (mut editor, session, chat) = used_with(air).await;
    let (first, id) = working(&mut editor, &session, &chat, 1).await;
    let answer = editor
        .call("_session/steering", steering(&session, "/compact"))
        .await;
    assert_eq!(answer["result"]["outcome"], "promptRequired", "{answer}");
    let prompt = editor.prompt(&session, "/compact");
    let next = editor.prompt(&session, "Later");
    editor.quiet().await;
    assert_eq!((sent(&chat).len(), previews(&editor)), (2, 0));

    // The turn goes on, so what is meant for it still gets there, past the prompt that has to wait.
    let answer = editor
        .call("_session/steering", steering(&session, "And the docs"))
        .await;
    assert_eq!(answer["result"]["outcome"], "injected", "{answer}");
    let joined = editor.sent(&chat, 2).await;
    assert_eq!(sent(&chat)[2], "And the docs");
    editor.engine.backend.hold(Method::Post, APPLY);
    chat.save(&joined);
    chat.complete(&id);
    chat.complete(&joined);
    editor.response(first).await;
    editor
        .engine
        .backend
        .wait_for_call(Method::Post, APPLY, 0)
        .await;
    chat.compaction_phase("running");
    editor.quiet().await;
    let answer = editor
        .call("_session/steering", steering(&session, "Go on"))
        .await;
    assert_eq!(answer["result"]["outcome"], "promptRequired", "{answer}");
    assert_eq!(sent(&chat).len(), 3);
    assert_eq!((answered(&editor, prompt), answered(&editor, next)), (0, 0));
}

#[tokio::test(start_paused = true)]
async fn a_later_prompt_waits_for_the_end() {
    let (mut editor, session, chat) = used().await;
    let release = editor.engine.backend.hold(Method::Post, APPLY);
    let compaction = editor.prompt(&session, "/compact");
    let next = editor.prompt(&session, "Go on");
    editor.quiet().await;
    assert_eq!(sent(&chat).len(), 1);
    release.cancel();
    assert_eq!(stop_reason(&editor.response(compaction).await), "end_turn");
    let id = editor.sent(&chat, 1).await;
    chat.save(&id);
    chat.complete(&id);
    assert_eq!(stop_reason(&end(&mut editor, next).await), "end_turn");
    assert_eq!(sent(&chat).len(), 2);
    assert_eq!(sent(&chat)[1], "Go on");
}

/// A chat like [`used`] that is lent a server which never starts.
async fn waiting_for_a_server() -> (Editor, String, FakeChat) {
    let (mut editor, session, chat) = used().await;
    let backend = &editor.engine.backend;
    backend.hold(Method::Post, "/chats/*/mcp-leases");
    let mut resume = existing(&session);
    resume["mcpServers"] = json!([{"name": "docs", "command": "/bin/true", "args": [], "env": []}]);
    resume["_meta"] = json!({"mcpStartupAwaitTimeoutMs": 1});
    editor.call("session/resume", resume).await;
    editor.quiet().await;
    (editor, session, chat)
}

#[tokio::test(start_paused = true)]
async fn it_does_not_overtake_a_prompt_that_is_held_back() {
    let (mut editor, session, chat) = waiting_for_a_server().await;
    let first = editor.prompt(&session, "Work");
    let prompt = editor.prompt(&session, "/compact");
    editor.quiet().await;
    assert_eq!((sent(&chat).len(), previews(&editor)), (1, 0));
    // The prompt goes without the server in the end.
    sleep(Duration::from_secs(31)).await;
    let id = editor.sent(&chat, 1).await;
    chat.save(&id);
    editor.quiet().await;
    assert_eq!(previews(&editor), 0);
    chat.complete(&id);
    assert_eq!(stop_reason(&editor.response(first).await), "end_turn");
    assert_eq!(stop_reason(&editor.response(prompt).await), "end_turn");
    assert_eq!(applies(&editor).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn it_waits_for_the_chosen_model_but_not_for_servers() {
    let (mut editor, session, chat) = waiting_for_a_server().await;
    let choose = json!({"sessionId": session, "configId": "model", "value": OTHER_MODEL});
    let setting = editor.engine.backend.hold(Method::Post, COMMANDS);
    editor.request("session/set_config_option", choose.clone());
    let prompt = editor.prompt(&session, "/compact");
    editor.quiet().await;
    assert_eq!(previews(&editor), 0);
    setting.cancel();
    assert_eq!(stop_reason(&editor.response(prompt).await), "end_turn");
    assert_eq!(applies(&editor).len(), 1);

    // With another model than the chosen one, it might not be what the user wants.
    let backend = &editor.engine.backend;
    backend.route(Method::Post, COMMANDS, |_| {
        reply(400, json!({"error": "No such model"}))
    });
    let mut other = choose;
    other["value"] = json!(crate::testing::engine::MODEL);
    editor.request("session/set_config_option", other);
    let prompt = editor.prompt(&session, "/compact");
    let answer = end(&mut editor, prompt).await;
    assert!(error(&answer).1.contains("No such model"), "{answer}");
    assert_eq!(applies(&editor).len(), 1);
    assert_eq!(sent(&chat).len(), 1);
}

/// Refact throws the summary away when a setting changes before it is done.
#[tokio::test(start_paused = true)]
async fn a_setting_that_is_chosen_meanwhile_waits_for_the_end() {
    for stopped in [false, true] {
        let (mut editor, session, _) = used().await;
        let release = editor.engine.backend.hold(Method::Post, APPLY);
        let compaction = editor.prompt(&session, "/compact");
        editor.quiet().await;
        let setting = set_mode(&mut editor, &session, "plan");
        editor.quiet().await;
        assert_eq!(arrived(&editor)[1..], [json!("/compact")]);
        assert_eq!(answered(&editor, setting), 0);
        match stopped {
            true => editor.notify("session/cancel", json!({"sessionId": session})),
            false => release.cancel(),
        }
        let next = editor.prompt(&session, "Go on");
        let expected = if stopped { "cancelled" } else { "end_turn" };
        assert_eq!(stop_reason(&editor.response(compaction).await), expected);
        assert!(editor.response(setting).await["result"].is_object());
        editor.quiet().await;
        let sent = [json!("/compact"), json!({"mode": "plan"}), json!("Go on")];
        assert_eq!(arrived(&editor)[1..], sent, "{stopped}");
        assert_eq!(answered(&editor, next), 0);
    }
}

#[tokio::test(start_paused = true)]
async fn a_setting_that_is_chosen_before_refact_runs_waits_for_its_turn() {
    let runs = CancellationToken::new();
    let (mut editor, session, _) = stopped(Start::When(runs.clone())).await;
    editor.prompt(&session, "/compact");
    let setting = set_mode(&mut editor, &session, "plan");
    editor.quiet().await;
    runs.cancel();
    let answer = editor.response(setting).await;
    assert!(answer["result"].is_object(), "{answer}");
    let sent = [json!("Work"), json!("/compact"), json!({"mode": "plan"})];
    assert_eq!(arrived(&editor), sent);
}

/// The user may choose it because of what Refact does right now.
#[tokio::test(start_paused = true)]
async fn a_running_turn_gets_a_setting_at_once() {
    let (mut editor, session, chat) = used().await;
    let (first, id) = working(&mut editor, &session, &chat, 1).await;
    editor.prompt(&session, "/compact");
    editor.prompt(&session, "Go on");
    let setting = set_mode(&mut editor, &session, "plan");
    assert!(editor.response(setting).await["result"].is_object());
    let mut sent = vec![json!("Work"), json!("Work"), json!({"mode": "plan"})];
    assert_eq!(arrived(&editor), sent);

    // One that is on its way when the turn ends could still arrive too late for the summary.
    let backend = &editor.engine.backend;
    let decided = backend.hold_if(Method::Post, COMMANDS, is_setting);
    set_mode(&mut editor, &session, "agent");
    editor.quiet().await;
    chat.complete(&id);
    assert_eq!(stop_reason(&editor.response(first).await), "end_turn");
    editor.quiet().await;
    sent.push(json!({"mode": "agent"}));
    assert_eq!((arrived(&editor), previews(&editor)), (sent.clone(), 0));
    decided.cancel();
    editor.sent(&chat, 2).await;
    sent.extend([json!("/compact"), json!("Go on")]);
    assert_eq!(arrived(&editor), sent);
}

#[tokio::test(start_paused = true)]
async fn a_chat_that_changed_is_looked_at_again_but_not_forever() {
    let (mut editor, session, chat) = used().await;
    let (tries, own) = (Arc::new(AtomicUsize::new(0)), chat.clone());
    let backend = editor.engine.backend.clone();
    backend.route(Method::Post, APPLY, move |_| {
        if tries.fetch_add(1, Ordering::SeqCst) == 0 {
            return reply(200, refused(CHANGED));
        }
        own.compaction_phase("running");
        own.finish_compaction();
        reply(200, json!({"applied": true, "reason": null, "stats": {}}))
    });
    let prompt = editor.prompt(&session, "/compact");
    backend.wait_for_call(Method::Post, APPLY, 0).await;
    // What changed it was the next turn, of which the stream tells a moment later.
    a_moment().await;
    chat.run("generating");
    editor.quiet().await;
    assert_eq!((previews(&editor), answered(&editor, prompt)), (1, 0));
    chat.run("idle");
    assert_eq!(stop_reason(&editor.response(prompt).await), "end_turn");
    assert_eq!((previews(&editor), applies(&editor).len()), (2, 2));

    backend.route(Method::Post, APPLY, |_| reply(200, refused(CHANGED)));
    let text = said(&mut editor, &session, "/compact").await;
    assert!(text.contains("kept changing"), "{text}");
    assert_eq!(applies(&editor).len(), 5);
}

#[tokio::test(start_paused = true)]
async fn stop_reaches_the_engine() {
    let (mut editor, session, chat) = used().await;
    let from = editor.log.len();
    let prompt = compacting(&mut editor, &session, &chat).await;
    let next = editor.prompt(&session, "Go on");
    editor.quiet().await;
    editor.notify("session/cancel", json!({"sessionId": session}));
    let answer = editor.response(prompt).await;
    assert_eq!(stop_reason(&answer), "cancelled", "{answer}");
    // It is over in the conversation, too.
    assert_eq!(shown(&editor, from), ["in_progress", "failed"]);
    assert_eq!(answered(&editor, next), 1);
    editor.quiet().await;
    assert_eq!(answered(&editor, prompt), 1);
    assert_eq!(chat.commands("abort").len(), 1);
    assert_eq!((sent(&chat).len(), applies(&editor).len()), (1, 1));
}

#[tokio::test(start_paused = true)]
async fn a_stop_that_failed_can_be_repeated() {
    let (mut editor, session, chat) = used().await;
    let prompt = compacting(&mut editor, &session, &chat).await;
    let (tries, own) = (Arc::new(AtomicUsize::new(0)), chat.clone());
    editor
        .engine
        .backend
        .route(Method::Post, COMMANDS, move |_| {
            if tries.fetch_add(1, Ordering::SeqCst) == 0 {
                return reply(503, json!({"error": "Busy"}));
            }
            own.run("idle");
            reply(200, json!({"status": "aborted"}))
        });
    editor.notify("session/cancel", json!({"sessionId": session}));
    editor.quiet().await;
    assert_eq!(answered(&editor, prompt), 0);
    editor.notify("session/cancel", json!({"sessionId": session}));
    assert_eq!(stop_reason(&end(&mut editor, prompt).await), "cancelled");
    assert_eq!(chat.commands("abort").len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_stop_that_is_never_confirmed_is_an_error() {
    let (mut editor, session, chat) = used().await;
    let prompt = compacting(&mut editor, &session, &chat).await;
    editor.engine.backend.hold(Method::Post, COMMANDS);
    editor.send(json!({"jsonrpc": "2.0", "method": "$/cancel_request",
        "params": {"requestId": prompt}}));
    let answer = end(&mut editor, prompt).await;
    assert!(
        error(&answer).1.contains("did not confirm that it stopped"),
        "{answer}"
    );
    assert_eq!(chat.commands("abort").len(), 1);
}

#[tokio::test(start_paused = true)]
async fn stop_before_it_began_starts_nothing() {
    let (mut editor, session, chat) = used().await;
    let (first, _) = working(&mut editor, &session, &chat, 1).await;
    let prompt = editor.prompt(&session, "/compact");
    let next = editor.prompt(&session, "Go on");
    editor.quiet().await;
    editor.notify("session/cancel", json!({"sessionId": session}));
    for request in [first, prompt, next] {
        while answered(&editor, request) == 0 {
            editor.next().await;
        }
    }
    editor.quiet().await;
    let answers = editor
        .log
        .iter()
        .filter(|line| line.get("result").is_some());
    let cancelled = answers.filter(|line| stop_reason(line) == "cancelled");
    assert_eq!(cancelled.count(), 3);
    assert_eq!((sent(&chat).len(), previews(&editor)), (2, 0));
    assert!(chat.commands("abort").is_empty());
}

/// Only without anything of its own it stops what others do.
#[tokio::test(start_paused = true)]
async fn stop_takes_it_back_and_spares_the_turn_of_another_client() {
    let (mut editor, session, chat) = used().await;
    chat.run("generating");
    let prompt = editor.prompt(&session, "/compact");
    editor.quiet().await;
    editor.notify("session/cancel", json!({"sessionId": session}));
    assert_eq!(stop_reason(&editor.response(prompt).await), "cancelled");
    chat.run("idle");
    editor.quiet().await;
    assert!(chat.commands("abort").is_empty());
    assert_eq!(previews(&editor), 0);
}

/// The turn is over by then, but the stop would take the command as well.
#[tokio::test(start_paused = true)]
async fn it_waits_for_a_stop_of_the_chat() {
    let (mut editor, session, chat) = used().await;
    chat.run("generating");
    editor.quiet().await;
    let released = editor.engine.backend.hold(Method::Post, COMMANDS);
    editor.notify("session/cancel", json!({"sessionId": session}));
    let prompt = editor.prompt(&session, "/compact");
    editor.quiet().await;
    assert_eq!(chat.commands("abort").len(), 1);
    chat.run("idle");
    editor.quiet().await;
    assert_eq!(previews(&editor), 0);
    released.cancel();
    assert_eq!(stop_reason(&editor.response(prompt).await), "end_turn");
    assert_eq!(applies(&editor).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn cancelling_only_the_command_lets_the_next_prompt_go() {
    for is_at_work in [false, true] {
        let (mut editor, session, chat) = used().await;
        if !is_at_work {
            chat.run("generating");
        }
        let release = editor.engine.backend.hold(Method::Post, APPLY);
        let prompt = editor.prompt(&session, "/compact");
        let next = editor.prompt(&session, "Go on");
        editor.quiet().await;
        assert_eq!(applies(&editor).len(), usize::from(is_at_work));
        assert_eq!(sent(&chat), ["Work"]);
        editor.notify("$/cancel_request", json!({"requestId": prompt}));
        assert_eq!(stop_reason(&editor.response(prompt).await), "cancelled");
        editor.sent(&chat, 1).await;
        release.cancel();
        editor.quiet().await;
        assert_eq!(sent(&chat), ["Work", "Go on"], "{is_at_work}");
        assert_eq!(answered(&editor, next), 0);
        assert_eq!(applies(&editor).len(), usize::from(is_at_work));
    }
}

/// Whoever stopped it does not want it to begin again.
#[tokio::test(start_paused = true)]
async fn a_stop_of_another_client_ends_it() {
    let (mut editor, session, chat) = used().await;
    let own = chat.clone();
    editor.engine.backend.route(Method::Post, APPLY, move |_| {
        own.compaction_phase("running");
        own.run("idle");
        reply(200, refused("Context reconstruction cancelled"))
    });
    let from = editor.log.len();
    let prompt = editor.prompt(&session, "/compact");
    assert_eq!(stop_reason(&end(&mut editor, prompt).await), "cancelled");
    assert_eq!(editor.text(from), "");
    assert_eq!(applies(&editor).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn it_ends_with_the_session_and_with_the_client() {
    let (mut editor, session, chat) = used().await;
    let prompt = compacting(&mut editor, &session, &chat).await;
    let close = editor.request("session/close", json!({"sessionId": session}));
    assert_eq!(stop_reason(&editor.response(prompt).await), "cancelled");
    editor.response(close).await;
    assert_eq!(answered(&editor, prompt), 1);
    assert_eq!(chat.commands("abort").len(), 1);

    let (mut editor, session, chat) = used().await;
    compacting(&mut editor, &session, &chat).await;
    editor.leave().await;
    assert_eq!(chat.commands("abort").len(), 1);

    // A goal goes on without the client, and stopping the chat would pause it.
    for closes in [true, false] {
        let (mut editor, session, chat) = used().await;
        chat.set_goal(goal());
        let prompt = compacting(&mut editor, &session, &chat).await;
        let left = Instant::now();
        if closes {
            editor.request("session/close", json!({"sessionId": session}));
            assert_eq!(stop_reason(&editor.response(prompt).await), "cancelled");
        }
        editor.leave().await;
        assert!(left.elapsed() < Duration::from_secs(1), "{closes}");
        assert!(chat.commands("abort").is_empty(), "{closes}");
    }
}

#[tokio::test(start_paused = true)]
async fn after_a_lost_answer_only_the_chat_can_tell() {
    for (phases, expected) in [
        (vec![], "did not confirm whether"),
        (vec!["running"], "did not confirm whether"),
        (
            vec!["running", "failed"],
            "was not compacted: the summary took too long",
        ),
        (vec!["running", "applied"], ""),
    ] {
        let (mut editor, session, chat) = used().await;
        editor.engine.backend.route(Method::Post, APPLY, move |_| {
            for phase in &phases {
                match *phase {
                    "applied" => chat.finish_compaction(),
                    phase => chat.compaction_phase(phase),
                }
            }
            Err(BackendError::OutcomeUnknown("The connection broke".into()))
        });
        let prompt = editor.prompt(&session, "/compact");
        let answer = end(&mut editor, prompt).await;
        if expected.is_empty() {
            assert_eq!(stop_reason(&answer), "end_turn", "{answer}");
        } else {
            let (code, message) = error(&answer);
            assert_eq!(code, -32603, "{answer}");
            assert!(message.contains(expected), "{message}");
        }
        // Nobody asks for it a second time.
        assert_eq!(applies(&editor).len(), 1);
    }
}

/// An engine that died takes a while to come back, and the chat with it.
#[tokio::test(start_paused = true)]
async fn after_an_outage_the_chat_tells_when_it_is_back() {
    for (how, expected) in [
        ("it worked", "end_turn"),
        ("it did not", "was not compacted: the summary took too long"),
        ("stopped", "cancelled"),
        ("gone", "did not confirm whether"),
    ] {
        let (mut editor, session, chat) = used().await;
        let backend = editor.engine.backend.clone();
        let release = backend.hold(Method::Post, APPLY);
        backend.route(Method::Post, APPLY, |_| {
            Err(BackendError::OutcomeUnknown("The connection broke".into()))
        });
        let prompt = editor.prompt(&session, "/compact");
        backend.wait_for_call(Method::Post, APPLY, 0).await;
        chat.compaction_phase("running");
        a_moment().await;
        chat.stale();
        release.cancel();
        sleep(Duration::from_secs(20)).await;
        editor.quiet().await;
        assert_eq!(answered(&editor, prompt), 0, "{how}");
        match how {
            "it worked" => chat.finish_compaction(),
            "it did not" => {
                chat.run("idle");
                chat.snapshot();
            }
            _ => backend.take_down(Outage::NotRunning),
        }
        if how == "stopped" {
            editor.notify("session/cancel", json!({"sessionId": session}));
        }
        let before = Instant::now();
        let answer = editor.response(prompt).await;
        let took = before.elapsed().as_secs();
        // Nobody can confirm a stop then, but it does not wait for long.
        let limit = match how {
            "stopped" => 10,
            "gone" => 20,
            _ => 0,
        };
        assert!(took <= limit, "{how}: {took}");
        let told = format!("{} {}", stop_reason(&answer), error(&answer).1);
        assert!(told.contains(expected), "{how}: {answer}");
        assert_eq!(applies(&editor).len(), 1);
    }
}

/// The daemon ends the request then, and that ends the work of the engine.
#[tokio::test(start_paused = true)]
async fn after_five_minutes_the_user_reads_that_nothing_was_changed() {
    let (mut editor, session, chat) = used().await;
    let release = editor.engine.backend.hold(Method::Post, APPLY);
    let own = chat.clone();
    editor.engine.backend.route(Method::Post, APPLY, move |_| {
        own.compaction_phase("failed");
        Err(BackendError::OutcomeUnknown("The connection broke".into()))
    });
    let from = editor.log.len();
    let prompt = editor.prompt(&session, "/compact");
    editor.quiet().await;
    chat.compaction_phase("running");
    sleep(Duration::from_secs(299)).await;
    editor.quiet().await;
    assert_eq!(answered(&editor, prompt), 0);
    release.cancel();
    let answer = end(&mut editor, prompt).await;
    let (_, message) = error(&answer);
    for words in ["was not compacted", "took too long", "Nothing was changed"] {
        assert!(message.contains(words), "{message}");
    }
    assert_eq!(shown(&editor, from), ["in_progress", "failed"]);
    assert_eq!(applies(&editor).len(), 1);
}

/// To an error Air would add "Failed" and "Unconfirmed by agent".
#[tokio::test(start_paused = true)]
async fn air_shows_one_sentence_when_it_fails() {
    for (how, words, can_retry) in [
        ("refused", "not compacted: Shutting down", true),
        ("too slow", "not compacted: the summary took too long", true),
        ("lost", "did not confirm whether", false),
        ("not running", "not compacted: Refact is not running", true),
        ("deleted", "not compacted: Refact has no chat", false),
    ] {
        let (mut editor, session, chat) = used_with(air()).await;
        let (backend, own) = (editor.engine.backend.clone(), chat.clone());
        match how {
            "refused" => backend.route(Method::Post, PREVIEW, |_| {
                reply(503, json!({"error": "Shutting down"}))
            }),
            "not running" => backend.take_down(Outage::NotRunning),
            "deleted" => {
                backend.remove_chat(&chat.id);
                chat.close(Closed::NotFound);
            }
            _ => backend.route(Method::Post, APPLY, move |_| {
                if how == "too slow" {
                    own.compaction_phase("running");
                    own.compaction_phase("failed");
                }
                Err(BackendError::OutcomeUnknown("The connection broke".into()))
            }),
        }
        let from = editor.log.len();
        let prompt = editor.prompt(&session, "/compact");
        let answer = end(&mut editor, prompt).await;
        assert_eq!(stop_reason(&answer), "end_turn", "{how}: {answer}");
        let record = &of(&answer["result"])["sessionFailure"];
        assert!(
            record["title"].as_str().unwrap().contains(words),
            "{record}"
        );
        let expected = if can_retry {
            json!(["retry"])
        } else {
            json!([])
        };
        assert_eq!(record["actions"], expected, "{how}");
        let lines = editor.log[from..].iter().map(Value::to_string);
        assert_eq!(
            lines.filter(|line| line.contains(words)).count(),
            1,
            "{how}"
        );
    }

    // Whoever only waits for its start reads it in the conversation.
    let (mut editor, session, _) = used_with(air()).await;
    let backend = &editor.engine.backend;
    backend.route(Method::Post, PREVIEW, |_| {
        reply(503, json!({"error": "Shutting down"}))
    });
    let from = editor.log.len();
    let mut request = steering(&session, "/compact");
    request.as_object_mut().unwrap().remove("_meta");
    let answer = editor.call("_session/steering", request).await;
    assert_eq!(answer["result"]["outcome"], "startedNewTurn", "{answer}");
    editor.quiet().await;
    let lines = editor.log[from..].iter().map(Value::to_string);
    let told: Vec<_> = lines
        .filter(|line| line.contains("Shutting down"))
        .collect();
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].contains("sessionFailure"), "{told:?}");
}

#[tokio::test(start_paused = true)]
async fn an_engine_that_is_gone_ends_it_once() {
    for outage in [Outage::NotRunning, Outage::ProjectStopped] {
        let (mut editor, session, _) = used().await;
        let backend = editor.engine.backend.clone();
        let release = backend.hold(Method::Post, APPLY);
        let prompt = editor.prompt(&session, "/compact");
        backend.wait_for_call(Method::Post, APPLY, 0).await;
        backend.take_down(outage);
        release.cancel();
        assert_eq!(error(&end(&mut editor, prompt).await).0, -32603);

        let prompt = editor.prompt(&session, "/compact");
        let answer = end(&mut editor, prompt).await;
        assert!(error(&answer).1.contains("was not compacted"), "{answer}");
        assert_eq!((previews(&editor), applies(&editor).len()), (1, 1));
    }
}

/// Refact stops, and may be started again.
async fn stopped(start: Start) -> (Editor, String, FakeChat) {
    let (editor, session, chat) = used().await;
    editor.engine.backend.allow_start(start);
    editor.engine.backend.take_down(Outage::NotRunning);
    (editor, session, chat)
}

#[tokio::test(start_paused = true)]
async fn it_starts_refact_and_is_asked_for_once() {
    // At once, while the session looks for Refact, and when it has given up.
    for waited in [0, 1, 30, 32, 40, 600] {
        let (mut editor, session, chat) = stopped(Start::AtOnce).await;
        sleep(Duration::from_secs(waited)).await;
        let (from, before) = (editor.log.len(), Instant::now());
        let prompt = editor.prompt(&session, "/compact");
        editor.prompt(&session, "Go on");
        let answer = editor.response(prompt).await;
        assert_eq!(stop_reason(&answer), "end_turn", "{waited}: {answer}");
        assert!(before.elapsed() < Duration::from_secs(5), "{waited}");
        editor.sent(&chat, 1).await;
        let sent = ["Work", "/compact", "Go on"];
        assert_eq!(arrived(&editor), sent, "{waited}");
        assert_eq!(editor.engine.backend.starts(), 1, "{waited}");
        assert_eq!(editor.text(from), "", "{waited}");
    }
}

#[tokio::test(start_paused = true)]
async fn it_says_that_it_waits_for_the_start_and_why_that_failed() {
    let runs = CancellationToken::new();
    let (mut editor, session, _) = stopped(Start::When(runs.clone())).await;
    let from = editor.log.len();
    let prompt = editor.prompt(&session, "/compact");
    sleep(Duration::from_secs(20)).await;
    editor.quiet().await;
    let waits = "_Waiting for Refact to start_";
    assert_eq!(editor.text(from).trim(), waits);
    runs.cancel();
    assert_eq!(stop_reason(&editor.response(prompt).await), "end_turn");
    assert_eq!(applies(&editor).len(), 1);

    let full = Start::Fails("Refact could not be started: the disk is full");
    let (mut editor, session, _) = stopped(full).await;
    let prompt = editor.prompt(&session, "/compact");
    let answer = end(&mut editor, prompt).await;
    let reason = "was not compacted: Refact could not be started: the disk is full";
    assert!(error(&answer).1.contains(reason), "{answer}");
    assert_eq!(editor.engine.backend.starts(), 1);
}

/// A request that nobody received did nothing.
#[tokio::test(start_paused = true)]
async fn it_waits_again_when_refact_turns_out_not_to_run() {
    for path in [PREVIEW, APPLY] {
        let (mut editor, session, _) = used().await;
        let backend = editor.engine.backend.clone();
        backend.allow_start(Start::AtOnce);
        let release = backend.hold(Method::Post, path);
        let from = editor.log.len();
        let prompt = editor.prompt(&session, "/compact");
        backend.wait_for_call(Method::Post, path, 0).await;
        backend.take_down(Outage::NotRunning);
        release.cancel();
        let answer = end(&mut editor, prompt).await;
        assert_eq!(stop_reason(&answer), "end_turn", "{path}: {answer}");
        assert_eq!(backend.starts(), 1, "{path}");
        let expected = ["in_progress", "completed"];
        assert_eq!(shown(&editor, from), expected, "{path}");
    }

    // But not when the user stopped it, and not forever.
    let (mut editor, session, _) = used().await;
    let backend = editor.engine.backend.clone();
    backend.allow_start(Start::AtOnce);
    let release = backend.hold(Method::Post, APPLY);
    backend.hold(Method::Post, COMMANDS);
    let prompt = editor.prompt(&session, "/compact");
    backend.wait_for_call(Method::Post, APPLY, 0).await;
    editor.notify("session/cancel", json!({"sessionId": session}));
    editor.quiet().await;
    backend.take_down(Outage::NotRunning);
    release.cancel();
    assert_eq!(stop_reason(&end(&mut editor, prompt).await), "cancelled");
    assert_eq!((backend.starts(), previews(&editor)), (0, 1));

    let (mut editor, session, _) = used().await;
    let gone = "Refact is not running";
    let backend = &editor.engine.backend;
    backend.route(Method::Post, PREVIEW, move |_| {
        Err(BackendError::NotSent(gone.into()))
    });
    let prompt = editor.prompt(&session, "/compact");
    let answer = end(&mut editor, prompt).await;
    assert!(error(&answer).1.contains(gone), "{answer}");
    assert_eq!(previews(&editor), 3);
}

#[tokio::test(start_paused = true)]
async fn an_unused_chat_stays_unused() {
    let (mut editor, session, chat) = Editor::with_session().await;
    let text = said(&mut editor, &session, "/compact").await;
    assert!(text.contains("nothing to compact"), "{text}");
    assert_eq!(previews(&editor), 0);
    assert!(sent(&chat).is_empty());
    let engine = editor.leave().await;
    assert_eq!(deletions(&engine), 1);
}

#[tokio::test(start_paused = true)]
async fn one_that_runs_already_is_named() {
    let (mut editor, session, chat) = used().await;
    chat.compaction_phase("running");
    editor.quiet().await;
    let text = said(&mut editor, &session, "/compact").await;
    assert!(text.contains("already"), "{text}");
    assert_eq!(previews(&editor), 0);
    chat.finish_compaction();
    editor.quiet().await;

    let first = compacting(&mut editor, &session, &chat).await;
    let text = said(&mut editor, &session, "/compact").await;
    assert!(text.contains("already"), "{text}");
    assert_eq!((answered(&editor, first), applies(&editor).len()), (0, 1));
}

fn goal() -> Value {
    json!({"content": "Ship", "version": 1, "revision": 1, "active": true, "status": "active",
        "tasks": [], "progress": {"turns_used": 1}})
}

/// Where questions are text, the next prompt answers them.
#[tokio::test(start_paused = true)]
async fn it_is_never_the_answer_to_a_question() {
    let (mut editor, session, chat) = used().await;
    let (first, id) = working(&mut editor, &session, &chat, 1).await;
    let waiting = editor.prompt(&session, "/compact");
    editor.quiet().await;
    let from = editor.log.len();
    chat.call_tools("a1", &[("q", "ask_questions", json!({}))]);
    chat.wait_on(&id, Some("question"));
    let questions = json!([{"id": "q1", "type": "free_text", "text": "Which one?"}]);
    chat.ask("q", 1, questions);
    for prompt in [first, waiting] {
        assert_eq!(stop_reason(&editor.response(prompt).await), "end_turn");
    }
    let question = "Answer the open question first";
    let text = editor.text(from);
    let asked = text.find("Which one?").unwrap();
    assert!(text.find(question).unwrap() > asked, "{text}");

    let text = said(&mut editor, &session, "/compact").await;
    assert!(text.contains(question), "{text}");
    let text = said(&mut editor, &session, "/compact the first").await;
    assert!(text.contains("Send /compact alone"), "{text}");
    assert!(chat.commands("submit_question_response").is_empty());
    assert!(chat.is_asking());

    editor.prompt(&session, "The first");
    let answer = editor.command(&chat, "submit_question_response", 0).await;
    assert!(
        answer["response"].to_string().contains("The first"),
        "{answer}"
    );
    assert_eq!((sent(&chat).len(), previews(&editor)), (2, 0));
}

/// The question holds up the child, and this chat only while it waits for the child.
#[tokio::test(start_paused = true)]
async fn the_question_of_a_child_is_in_nobodys_way_but_that_of_a_turn() {
    let (mut editor, session, chat) = used().await;
    ask_for_a_child(&chat);
    editor.quiet().await;
    assert_eq!(said(&mut editor, &session, "/compact").await, "");
    assert_eq!(applies(&editor).len(), 1);

    let (first, _) = working(&mut editor, &session, &chat, 1).await;
    let waiting = editor.prompt(&session, "/compact");
    editor.quiet().await;
    assert_eq!(answered(&editor, waiting), 0, "the turn goes on");
    let from = editor.log.len();
    chat.call_tools("a1", &[("w", "wait", json!({}))]);
    for prompt in [first, waiting] {
        assert_eq!(stop_reason(&editor.response(prompt).await), "end_turn");
    }
    let text = editor.text(from);
    assert!(text.contains("Answer the open question first"), "{text}");
    assert_eq!(applies(&editor).len(), 1);
}

/// The turns of a goal follow each other without an end that could be waited for.
#[tokio::test(start_paused = true)]
async fn a_goal_comes_first() {
    let (mut editor, session, chat) = used().await;
    chat.set_goal(goal());
    chat.run("generating");
    editor.quiet().await;
    let text = said(&mut editor, &session, "/compact").await;
    assert!(text.contains("goal"), "{text}");
    assert_eq!(previews(&editor), 0);
    chat.run("idle");
    editor.quiet().await;
    assert_eq!(said(&mut editor, &session, "/compact").await, "");
    assert_eq!(applies(&editor).len(), 1);
}
