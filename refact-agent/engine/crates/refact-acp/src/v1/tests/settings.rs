//! Settings, and the prompts that they were chosen for.

use super::*;
use crate::backend::EngineCall;
use crate::testing::engine::OTHER_MODEL;
use crate::testing::reply;

const LEASES: &str = "/chats/*/mcp-leases";

fn set(editor: &mut Editor, session: &str, option: &str, value: &str) -> u64 {
    let change = json!({"sessionId": session, "configId": option, "value": value});
    editor.request("session/set_config_option", change)
}

pub(super) fn set_mode(editor: &mut Editor, session: &str, mode: &str) -> u64 {
    let mode = json!({"sessionId": session, "modeId": mode});
    editor.request("session/set_mode", mode)
}

pub(super) fn is_setting(call: &EngineCall) -> bool {
    let body = call.body.as_ref();
    body.is_some_and(|body| body["type"] != "user_message")
}

/// The settings and messages that reached the chat, in order.
fn arrived(editor: &Editor) -> Vec<Value> {
    let calls = editor.engine.backend.calls_to(Method::Post, COMMANDS);
    let bodies = calls.into_iter().filter_map(|call| call.body);
    bodies
        .map(|body| match body["type"].as_str().unwrap() {
            "user_message" => body["content"].clone(),
            "set_params_versioned" => body["mutation"]["patch"].clone(),
            _ => json!({"approvals": body["patch"]["auto_approve_editing_tools"]}),
        })
        .collect()
}

/// In the mode that the user has just left it might change files.
#[tokio::test(start_paused = true)]
async fn a_prompt_comes_after_the_settings_that_were_chosen_for_it() {
    let (mut editor, session, _) = Editor::with_session().await;
    let settings = [
        set(&mut editor, &session, "model", OTHER_MODEL),
        set(&mut editor, &session, "thought_level", "high"),
        set(&mut editor, &session, "approvals", "edits"),
        set_mode(&mut editor, &session, "plan"),
    ];
    editor.prompt(&session, "Look, but change nothing");
    let back = set_mode(&mut editor, &session, "agent");
    editor.prompt(&session, "Now change it");
    editor.quiet().await;
    for setting in settings.into_iter().chain([back]) {
        let answer = editor.log.iter().find(|line| line["id"] == setting);
        let answer = answer.unwrap_or_else(|| panic!("no answer to {setting}"));
        assert!(answer["result"].is_object(), "{answer}");
    }
    let mut arrived = arrived(&editor);
    assert_eq!(arrived.remove(1)["reasoning_effort"], "high");
    assert_eq!(
        arrived,
        [
            json!({"model": OTHER_MODEL}),
            json!({"approvals": true}),
            json!({"mode": "plan"}),
            json!("Look, but change nothing"),
            json!({"mode": "agent"}),
            json!("Now change it"),
        ]
    );
    // Each change is based on the one before, so none of them is out of date.
    let calls = editor.engine.backend.calls_to(Method::Post, COMMANDS);
    let revisions = calls.iter().filter_map(|call| {
        let mutation = call.body.as_ref()?.get("mutation")?;
        mutation["expected_revision"].as_str()
    });
    assert_eq!(revisions.collect::<Vec<_>>(), ["r1", "r2", "r4", "r5"]);
}

#[tokio::test(start_paused = true)]
async fn a_prompt_is_not_sent_if_a_setting_that_was_chosen_for_it_fails() {
    let mut editor = Editor::start(json!({})).await;
    let backend = editor.engine.backend.clone();
    let mut request = new_session();
    request["mcpServers"] =
        json!([{"name": "docs", "command": "/bin/true", "args": [], "env": []}]);
    request["_meta"] = json!({"mcpStartupAwaitTimeoutMs": 0});
    let lent = backend.hold(Method::Post, LEASES);
    let answer = editor.call("session/new", request).await;
    let session = answer["result"]["sessionId"].as_str().unwrap().to_owned();
    // This one waits for the server, and was written before.
    editor.prompt(&session, "Before");

    let decided = backend.hold_if(Method::Post, COMMANDS, is_setting);
    let refusal = json!({"code": "no", "error": "This mode is locked"});
    backend.route(Method::Post, COMMANDS, move |_| reply(403, refusal.clone()));
    let mode = set_mode(&mut editor, &session, "plan");
    let after = editor.prompt(&session, "After");
    editor.quiet().await;
    assert!(
        arrived(&editor).is_empty(),
        "the mode is not for that prompt"
    );
    lent.cancel();
    editor.quiet().await;
    let sent = [json!("Before"), json!({"mode": "plan"})];
    assert_eq!(arrived(&editor), sent);

    decided.cancel();
    let answer = editor.response(after).await;
    let (code, message) = error(&answer);
    assert_eq!(code, -32603);
    assert!(message.contains("was not sent"), "{message}");
    assert!(message.contains("This mode is locked"), "{message}");
    editor.quiet().await;
    let answer = editor.log.iter().find(|line| line["id"] == mode).unwrap();
    assert!(error(answer).1.contains("This mode is locked"), "{answer}");
    editor.prompt(&session, "Again");
    editor.quiet().await;
    assert_eq!(arrived(&editor)[2..], [json!("Again")]);
}

#[tokio::test(start_paused = true)]
async fn a_prompt_that_waits_for_a_setting_can_be_cancelled() {
    for method in ["session/cancel", "session/close"] {
        let (mut editor, session, _) = Editor::with_session().await;
        let decided = editor
            .engine
            .backend
            .hold_if(Method::Post, COMMANDS, is_setting);
        set_mode(&mut editor, &session, "plan");
        let prompt = editor.prompt(&session, "Look");
        a_moment().await;
        editor.notify(method, json!({"sessionId": session}));
        if method == "session/close" {
            let close = editor.request(method, json!({"sessionId": session}));
            assert_eq!(editor.response(close).await["result"], json!({}));
        }
        editor.quiet().await;
        let answer = editor.log.iter().find(|line| line["id"] == prompt).unwrap();
        assert_eq!(answer["result"]["stopReason"], "cancelled", "{method}");
        decided.cancel();
        editor.quiet().await;
        let sent = arrived(&editor);
        assert!(!sent.contains(&json!("Look")), "{method}: {sent:?}");
    }
}

/// It would change files, although the user wrote it for a mode that does not.
#[tokio::test(start_paused = true)]
async fn a_later_setting_does_not_overtake_a_prompt_that_waits() {
    let (mut editor, session, _) = Editor::with_session().await;
    let lent = editor.engine.backend.hold(Method::Post, LEASES);
    set_mode(&mut editor, &session, "plan");
    let with_skills = json!({"sessionId": session, "prompt": [{"type": "text", "text": "Look"}],
        "_meta": {"additionalRoots": ["/skills/a"]}});
    editor.request("session/prompt", with_skills);
    let back = set_mode(&mut editor, &session, "agent");
    editor.prompt(&session, "Now change it");
    editor.quiet().await;
    lent.cancel();
    editor.quiet().await;
    assert_eq!(
        arrived(&editor),
        [
            json!({"mode": "plan"}),
            json!("Look"),
            json!({"mode": "agent"}),
            json!("Now change it"),
        ]
    );
    let answer = editor.log.iter().find(|line| line["id"] == back).unwrap();
    assert!(answer["result"].is_object(), "{answer}");
}

/// There are two things to wait for, and only one of them has a limit of its own here.
#[tokio::test(start_paused = true)]
async fn waiting_for_a_setting_does_not_extend_the_wait_for_skills() {
    let (mut editor, session, chat) = Editor::with_session().await;
    let backend = editor.engine.backend.clone();
    backend.hold(Method::Post, LEASES);
    let decided = backend.hold_if(Method::Post, COMMANDS, is_setting);
    set_mode(&mut editor, &session, "plan");
    editor.prompt(&session, "One");
    let with_skills = json!({"sessionId": session, "prompt": [{"type": "text", "text": "Two"}],
        "_meta": {"additionalRoots": ["/skills/a"]}});
    editor.request("session/prompt", with_skills);
    a_moment().await;
    decided.cancel();
    for (seconds, sent) in [(25, 0), (6, 2)] {
        tokio::time::sleep(Duration::from_secs(seconds)).await;
        assert_eq!(chat.commands("user_message").len(), sent);
    }
}
