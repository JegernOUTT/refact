//! MCP servers and skills that the editor lends.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::air::{air, another, of};
use super::*;
use crate::backend::{BackendError, Closed};
use crate::components::mcp::AirCli;
use crate::testing::{reply, FakeBackend, Outage, Start};

const LEASES: &str = "/chats/*/mcp-leases";
const RENEWALS: &str = "/chats/*/mcp-leases/*/renew";
const RELEASES: &str = "/chats/*/mcp-leases/*/release";
const PERMISSION: &str = "session/request_permission";

fn server(name: &str) -> Value {
    json!({"name": name, "command": "/bin/true", "args": [], "env": []})
}

/// Opens a session with these servers and folders.
async fn lending(
    capabilities: Value,
    servers: &[&str],
    skills: Option<&[&str]>,
) -> (Editor, String, FakeChat) {
    let mut editor = Editor::start(capabilities).await;
    let (session, chat) = open(&mut editor, servers, skills).await;
    (editor, session, chat)
}

async fn open(
    editor: &mut Editor,
    servers: &[&str],
    skills: Option<&[&str]>,
) -> (String, FakeChat) {
    let mut request = new_session();
    request["mcpServers"] = servers.iter().map(|name| server(name)).collect();
    request["_meta"] = json!({"mcpStartupAwaitTimeoutMs": 3000});
    if let Some(skills) = skills {
        request["_meta"]["additionalRoots"] = json!(skills);
    }
    let answer = editor.call("session/new", request).await;
    let session = answer["result"]["sessionId"].as_str().unwrap().to_owned();
    (session, editor.engine.chat(0))
}

/// The next words of the agent.
async fn said(editor: &mut Editor) -> String {
    let update = editor.update("agent_message_chunk").await;
    let text = update["content"]["text"].as_str().unwrap();
    text.trim().trim_matches('_').to_owned()
}

fn prompt_with(editor: &mut Editor, session: &str, skills: Value) -> u64 {
    let prompt = json!({"sessionId": session, "prompt": [{"type": "text", "text": "Hi"}],
        "_meta": {"additionalRoots": skills}});
    editor.request("session/prompt", prompt)
}

fn sent(backend: &FakeBackend, pattern: &str) -> Vec<Value> {
    let calls = backend.calls_to(Method::Post, pattern);
    calls.into_iter().filter_map(|call| call.body).collect()
}

#[tokio::test(start_paused = true)]
async fn a_slow_server_delays_the_first_prompt_only_and_for_a_limited_time() {
    let mut editor = Editor::start(json!({})).await;
    let backend = editor.engine.backend.clone();
    let slow = |call: &crate::backend::EngineCall| {
        let body = call.body.as_ref().unwrap();
        body["servers"][0]["name"] == "slow"
    };
    let answered = backend.hold_if(Method::Post, LEASES, slow);
    let (session, chat) = open(&mut editor, &["slow", "quick"], None).await;
    let before = Instant::now();
    editor.prompt(&session, "Hi");
    assert_eq!(said(&mut editor).await, "Waiting for the MCP server slow");
    assert_eq!(before.elapsed().as_secs(), 3);
    assert!(chat.commands("user_message").is_empty());
    // One that follows waits with it, and not longer.
    editor.prompt(&session, "And this");
    assert_eq!(
        said(&mut editor).await,
        "Refact goes on without the MCP server slow: no answer within 30 seconds"
    );
    assert_eq!(before.elapsed().as_secs(), 30);
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    editor.sent(&chat, 1).await;

    // Nobody waits for it again, and its arrival is told.
    editor.prompt(&session, "More");
    editor.sent(&chat, 2).await;
    assert_eq!(before.elapsed().as_secs(), 30);
    answered.cancel();
    assert_eq!(
        said(&mut editor).await,
        "The MCP server slow is available now"
    );
    // The other one was not started again.
    assert_eq!(sent(&backend, LEASES).len(), 2);
    let engine = editor.leave().await;
    let mut released: Vec<_> = engine
        .backend
        .calls_to(Method::Post, RELEASES)
        .into_iter()
        .map(|call| call.path.split('/').nth(4).unwrap().to_owned())
        .collect();
    released.sort();
    assert_eq!(released, ["lease-of-quick", "lease-of-slow"]);
}

#[tokio::test(start_paused = true)]
async fn a_prompt_goes_as_soon_as_every_server_is_there() {
    let mut editor = Editor::start(json!({})).await;
    let backend = editor.engine.backend.clone();
    let answered = backend.hold(Method::Post, LEASES);
    let (session, chat) = open(&mut editor, &["one", "two"], None).await;
    let from = editor.log.len();
    // Nobody waits any more for the prompt that was withdrawn, so nothing is said about it.
    let withdrawn = editor.prompt(&session, "Hi");
    editor.notify("session/cancel", json!({"sessionId": session}));
    let answer = editor.response(withdrawn).await;
    assert_eq!(answer["result"]["stopReason"], "cancelled");
    tokio::time::sleep(Duration::from_secs(20)).await;
    editor.quiet().await;
    assert_eq!(editor.text(from), "");

    // Another opening keeps the same servers, and loses no prompt that waits for them.
    let before = Instant::now();
    editor.prompt(&session, "Hi");
    a_moment().await;
    let mut again = existing(&session);
    again["mcpServers"] = json!([server("one"), server("two")]);
    let opened = editor.request("session/resume", again);
    a_moment().await;
    assert!(chat.commands("user_message").is_empty());
    answered.cancel();
    editor.response(opened).await;
    editor.sent(&chat, 0).await;
    assert!(before.elapsed() < Duration::from_secs(1));
    editor.quiet().await;
    assert_eq!(editor.text(from), "");
    assert_eq!(sent(&backend, LEASES).len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_change_of_servers_concerns_only_those() {
    let (mut editor, session, _) = lending(json!({}), &["one", "two"], None).await;
    let backend = editor.engine.backend.clone();
    let mut other = existing(&session);
    other["mcpServers"] = json!([server("three"), server("two")]);
    editor.call("session/resume", other).await;
    editor.quiet().await;
    let lent: Vec<_> = sent(&backend, LEASES)
        .iter()
        .map(|body| body["servers"][0]["name"].clone())
        .collect();
    assert_eq!(lent, ["one", "two", "three"]);
    let released = backend.calls_to(Method::Post, RELEASES);
    assert_eq!(released.len(), 1);
    assert!(released[0].path.contains("lease-of-one"));
}

/// Lends another server, which does not start before the token is cancelled.
async fn lend_slowly(editor: &mut Editor, session: &str, name: &str) -> CancellationToken {
    let backend = editor.engine.backend.clone();
    let started = backend.hold_if(Method::Post, LEASES, |call| {
        let body = call.body.as_ref();
        body.is_some_and(|body| body["servers"][0].is_object())
    });
    let mut resume = existing(session);
    resume["mcpServers"] = json!([server(name)]);
    resume["_meta"] = json!({"mcpStartupAwaitTimeoutMs": 0});
    editor.call("session/resume", resume).await;
    editor.quiet().await;
    started
}

/// After each of them everything is asked for again.
#[tokio::test(start_paused = true)]
async fn interruptions_do_not_extend_the_wait_for_a_server() {
    for how in ["a gap", "a restart", "a crash"] {
        let (mut editor, session, chat) = lending(json!({}), &[], Some(&["/skills/a"])).await;
        let mut started = lend_slowly(&mut editor, &session, "docs").await;
        let backend = editor.engine.backend.clone();
        let from = editor.log.len();
        editor.prompt(&session, "Hi");
        let mut waited = 0;
        while chat.commands("user_message").is_empty() && waited < 100 {
            tokio::time::sleep(Duration::from_secs(1)).await;
            waited += 1;
            match how {
                _ if waited % 8 != 0 => {}
                "a gap" => {
                    chat.stale();
                    chat.snapshot();
                }
                "a restart" => chat.restart(),
                // It takes the request for the server along.
                _ => {
                    backend.take_down(Outage::NotRunning);
                    let next = backend.hold(Method::Post, LEASES);
                    std::mem::replace(&mut started, next).cancel();
                    a_moment().await;
                    backend.bring_back();
                    chat.snapshot();
                }
            }
        }
        // The time without Refact comes on top.
        assert!((30..40).contains(&waited), "{how}: {waited}");
        editor.quiet().await;
        let text = editor.text(from);
        for words in ["Waiting for", "Refact goes on without"] {
            assert_eq!(text.matches(words).count(), 1, "{how}: {text}");
        }
    }
}

/// Refact is gone for this long.
async fn stay_away(backend: &FakeBackend, chat: &FakeChat, away: u64) {
    let runs = CancellationToken::new();
    backend.allow_start(Start::When(runs.clone()));
    backend.take_down(Outage::NotRunning);
    tokio::time::sleep(Duration::from_secs(away)).await;
    runs.cancel();
    backend.bring_back();
    chat.snapshot();
}

/// Neither does the time count in which Refact cannot start anything, nor that of another prompt.
#[tokio::test(start_paused = true)]
async fn the_wait_for_a_server_counts_only_while_refact_can_start_it() {
    let (mut editor, session, chat) = lending(json!({}), &[], Some(&["/skills/a"])).await;
    let backend = editor.engine.backend.clone();
    let from = editor.log.len();
    for (index, away) in [0, 20, 50].into_iter().enumerate() {
        let started = lend_slowly(&mut editor, &session, &format!("server-{away}")).await;
        editor.prompt(&session, "Hi");
        tokio::time::sleep(Duration::from_secs(20)).await;
        if away > 0 {
            stay_away(&backend, &chat, away).await;
        }
        tokio::time::sleep(Duration::from_secs(9)).await;
        assert_eq!(chat.commands("user_message").len(), index, "{away}");
        started.cancel();
        editor.sent(&chat, index).await;
    }
    editor.quiet().await;
    assert!(!editor.text(from).contains("goes on without"));
}

#[tokio::test(start_paused = true)]
async fn the_wait_for_a_server_ends_although_its_limit_passed_without_refact() {
    let (mut editor, session, chat) = lending(json!({}), &[], Some(&["/skills/a"])).await;
    lend_slowly(&mut editor, &session, "docs").await;
    let backend = editor.engine.backend.clone();
    editor.prompt(&session, "Hi");
    tokio::time::sleep(Duration::from_secs(20)).await;
    chat.close(Closed::NotFound);
    stay_away(&backend, &chat, 25).await;
    for (seconds, sent) in [(9, 0), (3, 1)] {
        tokio::time::sleep(Duration::from_secs(seconds)).await;
        assert_eq!(chat.commands("user_message").len(), sent, "{seconds}");
    }
}

/// The skills were there, and it takes the engine a second to have them again.
#[tokio::test(start_paused = true)]
async fn a_prompt_that_has_waited_long_enough_still_gets_what_was_there() {
    let (mut editor, session, chat) = lending(json!({}), &[], Some(&["/skills/a"])).await;
    lend_slowly(&mut editor, &session, "docs").await;
    let backend = editor.engine.backend.clone();
    editor.prompt(&session, "Hi");
    tokio::time::sleep(Duration::from_secs(29)).await;
    let confirmed = backend.hold(Method::Post, RENEWALS);
    chat.stale();
    chat.snapshot();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(chat.commands("user_message").is_empty());
    confirmed.cancel();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(chat.commands("user_message").len(), 1);
}

/// The chat can be opened all the time, so looking for Refact again and again would not help.
#[tokio::test(start_paused = true)]
async fn refact_is_looked_for_once_when_a_loan_does_not_reach_it() {
    let (mut editor, session, chat) = Editor::with_session().await;
    let backend = editor.engine.backend.clone();
    let failures = Arc::new(AtomicUsize::new(50));
    for path in [LEASES, RENEWALS] {
        let left = failures.clone();
        backend.route(Method::Post, path, move |_| {
            let failing = left.load(Ordering::SeqCst);
            if failing > 0 {
                left.store(failing - 1, Ordering::SeqCst);
                return Err(BackendError::NotSent("Refact is not running".into()));
            }
            let docs = json!({"name": "docs", "status": "connected", "tool_count": 1});
            reply(
                201,
                json!({"lease_id": "l", "token": "t", "expires_in_ms": 45_000, "servers": [docs]}),
            )
        });
    }
    prompt_with(&mut editor, &session, json!(["/skills/a"]));
    let reason = "are not available: Refact is not running";
    let expected = format!("The editor's skills {reason}");
    assert_eq!(said(&mut editor).await, expected);
    editor.sent(&chat, 0).await;
    assert_eq!(sent(&backend, LEASES).len(), 2);

    let mut resume = existing(&session);
    resume["mcpServers"] = json!([server("docs")]);
    let answer = editor.call("session/resume", resume).await;
    assert!(answer["result"].is_object(), "{answer}");
    let expected = format!("The editor's MCP servers {reason}");
    assert_eq!(said(&mut editor).await, expected);
    assert_eq!(sent(&backend, LEASES).len(), 5, "the skills once more, too");
    editor.quiet().await;

    // For another prompt it is looked for again.
    for (index, (failing, skills)) in [(0, "/skills/b"), (1, "/skills/c")].into_iter().enumerate() {
        failures.store(failing, Ordering::SeqCst);
        prompt_with(&mut editor, &session, json!([skills]));
        editor.sent(&chat, index + 1).await;
        let requests = [LEASES, RENEWALS].map(|path| sent(&backend, path));
        let requests = requests.iter().flatten();
        let asked = requests.filter(|body| body["skill_roots"] == json!([skills]));
        assert_eq!(asked.count(), failing + 1, "{skills}");
    }
}

#[tokio::test(start_paused = true)]
async fn what_fails_for_every_server_is_told_once() {
    let mut editor = Editor::start(json!({})).await;
    let backend = editor.engine.backend.clone();
    backend.route(Method::Post, LEASES, |_| reply(503, Value::Null));
    let from = editor.log.len();
    let (session, chat) = open(&mut editor, &["one", "two"], None).await;
    editor.quiet().await;
    let text = editor.text(from);
    let told = "The editor's MCP servers are not available: Refact refused it (status 503)";
    assert_eq!(text.matches(told).count(), 1, "{text}");
    editor.prompt(&session, "Hi");
    editor.sent(&chat, 0).await;
}

#[tokio::test(start_paused = true)]
async fn a_prompt_finds_the_skills_it_was_sent_with() {
    let (mut editor, session, chat) = lending(air(), &["ide"], Some(&["/skills/a"])).await;
    let backend = editor.engine.backend.clone();
    editor.quiet().await;
    let leases = sent(&backend, LEASES);
    assert_eq!(leases.len(), 2, "one for the server, one for the skills");
    assert_eq!(leases[0]["skill_roots"], json!([]));
    assert_eq!(leases[1]["skill_roots"], json!(["/skills/a"]));
    assert_eq!(leases[1]["servers"], json!([]));

    prompt_with(&mut editor, &session, json!(["/skills/a"]));
    editor.sent(&chat, 0).await;
    editor.prompt(&session, "Without a word about skills");
    editor.sent(&chat, 1).await;
    assert_eq!(
        sent(&backend, RENEWALS),
        [Value::Null; 0],
        "nothing changed"
    );

    let renewed = backend.hold(Method::Post, RENEWALS);
    prompt_with(&mut editor, &session, json!(["/skills/b"]));
    backend.wait_for_call(Method::Post, RENEWALS, 0).await;
    editor.quiet().await;
    assert_eq!(chat.commands("user_message").len(), 2, "it waits");
    let renewals = sent(&backend, RENEWALS);
    assert_eq!(renewals[0]["skill_roots"], json!(["/skills/b"]));
    renewed.cancel();
    editor.sent(&chat, 2).await;

    // A failure is told once, keeps no prompt, and the next prompt tries it again.
    backend.route(Method::Post, RENEWALS, |_| reply(400, Value::Null));
    for sent in 3..5 {
        prompt_with(&mut editor, &session, json!(["/skills/c"]));
        editor.sent(&chat, sent).await;
    }
    editor.quiet().await;
    let told = json!(editor.log).to_string();
    let failure = "The editor's skills are not available: Refact refused it (status 400)";
    assert_eq!(told.matches(failure).count(), 1, "{told}");
    let renewals = sent(&backend, RENEWALS);
    assert_eq!(renewals.len(), 3);
    assert_eq!(renewals[2]["skill_roots"], json!(["/skills/c"]));
}

#[tokio::test(start_paused = true)]
async fn skills_that_do_not_arrive_delay_one_prompt() {
    let mut editor = Editor::start(json!({})).await;
    let backend = editor.engine.backend.clone();
    let answered = backend.hold(Method::Post, LEASES);
    let (session, chat) = open(&mut editor, &[], Some(&["/skills/a"])).await;
    prompt_with(&mut editor, &session, json!(["/skills/a"]));
    assert_eq!(said(&mut editor).await, "Waiting for the editor's skills");
    assert_eq!(
        said(&mut editor).await,
        "Refact goes on without the editor's skills: no answer within 30 seconds"
    );
    editor.sent(&chat, 0).await;

    // Others are another matter, and a lease with the former ones is of no use any more.
    let before = Instant::now();
    prompt_with(&mut editor, &session, json!(["/skills/b"]));
    a_moment().await;
    assert_eq!(chat.commands("user_message").len(), 1);
    answered.cancel();
    editor.sent(&chat, 1).await;
    assert!(before.elapsed() < Duration::from_secs(1));
    let released = backend.wait_for_call(Method::Post, RELEASES, 0).await;
    assert!(released.path.contains("lease-of-a"), "{released:?}");
    let leases = sent(&backend, LEASES);
    assert_eq!(leases[1]["skill_roots"], json!(["/skills/b"]));
    assert_eq!(leases.len(), 2);
}

/// The engine keeps no lease when it stops. A prompt that comes too soon would not have the tools.
#[tokio::test(start_paused = true)]
async fn after_a_restart_prompts_wait_until_the_engine_has_everything_again() {
    for (answers, how) in [
        (true, "closes the chat"),
        (false, "closes the chat"),
        (false, "is down"),
        (true, "is back before the stream"),
        (false, "is back before the stream"),
    ] {
        let (mut editor, session, chat) = lending(json!({}), &["one"], Some(&["/skills/a"])).await;
        editor.quiet().await;
        let backend = editor.engine.backend.clone();
        backend.route(Method::Post, RENEWALS, |_| {
            reply(404, json!({"code": "lease_unknown"}))
        });
        let started = backend.hold(Method::Post, LEASES);
        match how {
            "is down" => {
                backend.take_down(Outage::NotRunning);
                tokio::time::sleep(Duration::from_secs(60)).await;
                editor.prompt(&session, "Hi");
                a_moment().await;
                backend.bring_back();
                backend.wait_for_call(Method::Post, LEASES, 2).await;
            }
            "is back before the stream" => {
                backend.take_down(Outage::NotRunning);
                a_moment().await;
                backend.bring_back();
                editor.prompt(&session, "Hi");
            }
            _ => {
                chat.restart();
                editor.prompt(&session, "Hi");
            }
        }
        let before = Instant::now();
        let missing = "the MCP server one and the editor's skills";
        let waits = format!("Waiting for {missing}");
        assert_eq!(said(&mut editor).await, waits, "{how}");
        assert_eq!(before.elapsed().as_secs(), 3, "{how}");
        assert!(chat.commands("user_message").is_empty(), "{how}");
        if answers {
            started.cancel();
        } else {
            let gone_on = format!("Refact goes on without {missing}: no answer within 30 seconds");
            assert_eq!(said(&mut editor).await, gone_on);
        }
        editor.sent(&chat, 0).await;
        assert_eq!(before.elapsed().as_secs(), if answers { 3 } else { 30 });
        assert_eq!(sent(&backend, LEASES).len(), 4);
        started.cancel();
        // The folder may hold other skills now.
        let listed = backend.wait_for_call(Method::Post, "/at-command-completion", 1);
        assert!(listed.await.body.is_some(), "{how}");
        let engine = editor.leave().await;
        assert_eq!(engine.backend.calls_to(Method::Post, RELEASES).len(), 2);
    }
}

#[tokio::test(start_paused = true)]
async fn a_lease_that_survived_an_interruption_delays_nobody() {
    let (mut editor, session, chat) = lending(json!({}), &["one"], None).await;
    editor.quiet().await;
    let backend = editor.engine.backend.clone();
    let from = editor.log.len();
    for (index, is_over) in [true, false].into_iter().enumerate() {
        chat.stale();
        if is_over {
            chat.snapshot();
        }
        let before = Instant::now();
        editor.prompt(&session, "Hi");
        editor.sent(&chat, index).await;
        assert!(before.elapsed() < Duration::from_secs(1), "{is_over}");
        editor.quiet().await;
        assert_eq!(editor.text(from), "", "{is_over}");
        assert_eq!(sent(&backend, RENEWALS).len(), index + 1, "{is_over}");
        assert_eq!(sent(&backend, LEASES).len(), 1, "{is_over}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_server_that_does_not_start_again_is_told() {
    let (mut editor, session, chat) = lending(json!({}), &["one"], None).await;
    editor.quiet().await;
    let backend = editor.engine.backend.clone();
    backend.route(Method::Post, RENEWALS, |_| reply(410, Value::Null));
    backend.route(Method::Post, LEASES, |_| {
        let failed = json!({"name": "one", "status": "failed", "code": "start_failed"});
        let lease = json!({"lease_id": "l2", "token": "t2", "servers": [failed]});
        reply(201, lease)
    });
    chat.restart();
    editor.prompt(&session, "Hi");
    assert_eq!(said(&mut editor).await, "MCP server one: start_failed");
    editor.sent(&chat, 0).await;
    let released = backend.wait_for_call(Method::Post, RELEASES, 0).await;
    assert!(released.path.contains("l2"), "{released:?}");
}

#[tokio::test(start_paused = true)]
async fn skills_can_come_with_a_later_prompt() {
    let (mut editor, session, chat) = lending(json!({}), &[], None).await;
    let backend = editor.engine.backend.clone();
    prompt_with(&mut editor, &session, json!([]));
    editor.sent(&chat, 0).await;
    assert_eq!(sent(&backend, LEASES).len(), 0);
    prompt_with(&mut editor, &session, json!(["/skills/a"]));
    editor.sent(&chat, 1).await;
    let leases = sent(&backend, LEASES);
    assert_eq!(leases.len(), 1);
    assert_eq!(leases[0]["skill_roots"], json!(["/skills/a"]));
    let engine = editor.leave().await;
    assert_eq!(engine.backend.calls_to(Method::Post, RELEASES).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn what_air_gives_to_commands_goes_with_the_skills_and_to_nobody_else() {
    AirCli::give();
    let given = json!({"AIR_CLI_ACCESS": "air-secret"});
    // Air lends nothing else at first. A prompt waits for it as for the skills.
    let mut editor = Editor::start(air()).await;
    let backend = editor.engine.backend.clone();
    let answered = backend.hold(Method::Post, LEASES);
    let (session, chat) = open(&mut editor, &[], None).await;
    editor.prompt(&session, "Hi");
    assert_eq!(said(&mut editor).await, "Waiting for the editor's commands");
    assert!(chat.commands("user_message").is_empty());
    answered.cancel();
    editor.sent(&chat, 0).await;
    // Neither a second opening nor skills need another lease.
    editor.call("session/resume", existing(&session)).await;
    prompt_with(&mut editor, &session, json!(["/skills/a"]));
    editor.sent(&chat, 1).await;
    let leases = sent(&backend, LEASES);
    assert_eq!(leases.len(), 1);
    assert_eq!(leases[0]["command_env"], given);
    assert_eq!(leases[0]["command_path"], json!(["/air/bin"]));
    assert_eq!(
        sent(&backend, RENEWALS)[0]["skill_roots"],
        json!(["/skills/a"])
    );
    let engine = editor.leave().await;
    assert_eq!(engine.backend.calls_to(Method::Post, RELEASES).len(), 1);

    let (mut editor, ..) = lending(air(), &["ide"], Some(&["/skills/a"])).await;
    editor.quiet().await;
    let leases = sent(&editor.engine.backend, LEASES);
    let env: Vec<_> = leases.iter().map(|body| &body["command_env"]).collect();
    assert_eq!(env, [&Value::Null, &given], "one lease has it");

    let (mut editor, ..) = lending(another(), &["ide"], Some(&["/skills/a"])).await;
    editor.quiet().await;
    let leases = json!(sent(&editor.engine.backend, LEASES)).to_string();
    assert!(
        !leases.contains("air-secret") && !leases.contains("command_"),
        "{leases}"
    );
}

/// There is no folder that would come again with the next prompt.
#[tokio::test(start_paused = true)]
async fn after_a_restart_the_engine_gets_again_what_air_gives_to_commands() {
    AirCli::give();
    for first in ["granted", "refused", "not sent"] {
        let mut editor = Editor::start(air()).await;
        let backend = editor.engine.backend.clone();
        if first == "refused" {
            backend.route(Method::Post, LEASES, |_| reply(503, Value::Null));
        }
        let answered = backend.hold(Method::Post, LEASES);
        let (session, chat) = open(&mut editor, &[], None).await;
        if first == "not sent" {
            backend.take_down(Outage::NotRunning);
        }
        answered.cancel();
        editor.quiet().await;

        backend.route(Method::Post, RENEWALS, |_| reply(404, Value::Null));
        backend.route(Method::Post, LEASES, |_| {
            reply(
                201,
                json!({"lease_id": "again", "token": "t", "servers": []}),
            )
        });
        let answered = backend.hold(Method::Post, LEASES);
        match first {
            "not sent" => backend.bring_back(),
            _ => chat.restart(),
        }
        editor.prompt(&session, "Hi");
        let waits = "Waiting for the editor's commands";
        assert_eq!(said(&mut editor).await, waits, "{first}");
        assert!(chat.commands("user_message").is_empty(), "{first}");
        answered.cancel();
        editor.sent(&chat, 0).await;

        let leases = sent(&backend, LEASES);
        assert_eq!(leases.len(), 2, "{first}");
        let given = json!({"AIR_CLI_ACCESS": "air-secret"});
        assert_eq!(leases[1]["command_env"], given, "{first}");
        assert_eq!(leases[1]["command_path"], json!(["/air/bin"]), "{first}");
        assert_eq!(leases[1]["skill_roots"], json!([]), "{first}");
        let engine = editor.leave().await;
        let released = engine.backend.calls_to(Method::Post, RELEASES);
        assert_eq!(released.len(), 1, "{first}");
        assert!(released[0].path.contains("again"), "{first}: {released:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_engine_that_refuses_airs_commands_is_told_once() {
    AirCli::give();
    let mut editor = Editor::start(air()).await;
    let backend = editor.engine.backend.clone();
    backend.route(Method::Post, LEASES, |_| reply(404, Value::Null));
    let from = editor.log.len();
    let (session, chat) = open(&mut editor, &[], None).await;
    for index in 0..2 {
        editor.prompt(&session, "Hi");
        editor.sent(&chat, index).await;
    }
    editor.quiet().await;
    let told = "The editor's commands are not available: Refact is too old for this";
    let log = json!(editor.log[from..]).to_string();
    assert_eq!(log.matches(told).count(), 1, "{log}");
}

/// The names of the commands that the client can offer now.
fn commands(editor: &Editor) -> Vec<String> {
    let updates = editor.updates(0).into_iter().rev();
    let mut lists = updates.filter(|(kind, _)| kind == "available_commands_update");
    let (_, latest) = lists.next().expect("a list of commands");
    let commands = latest["availableCommands"].as_array().unwrap().iter();
    commands
        .map(|command| command["name"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test(start_paused = true)]
async fn lent_skills_are_commands_for_as_long_as_they_are_lent() {
    let folders = ["/skills/a"];
    let (mut editor, session, chat) = lending(json!({}), &["ide"], Some(&folders)).await;
    editor.quiet().await;
    assert_eq!(commands(&editor), ["ship", "compact", "ide:a"]);

    prompt_with(&mut editor, &session, json!(["/skills/b", "/skills/c"]));
    editor.sent(&chat, 0).await;
    editor.quiet().await;
    assert_eq!(commands(&editor), ["ship", "compact", "ide:b", "ide:c"]);

    // They stay when the project's own commands change.
    editor.engine.backend.publish(
        crate::backend::Topic::project("catalog.commands"),
        crate::backend::Frame::Snapshot(json!({
            "commands": [{"name": "test", "description": "Run them"}], "skills": []})),
    );
    editor.quiet().await;
    assert_eq!(commands(&editor), ["test", "compact", "ide:b", "ide:c"]);

    prompt_with(&mut editor, &session, json!([]));
    editor.sent(&chat, 1).await;
    editor.quiet().await;
    assert_eq!(commands(&editor), ["test", "compact"]);
}

#[tokio::test(start_paused = true)]
async fn the_latest_answer_about_lent_skills_counts_and_no_name_is_listed_twice() {
    const QUESTIONS: &str = "/at-command-completion";
    let mut editor = Editor::start(json!({})).await;
    let backend = editor.engine.backend.clone();
    let (session, chat) = open(&mut editor, &[], None).await;
    editor.quiet().await;
    assert!(backend.calls_to(Method::Post, QUESTIONS).is_empty());

    // The first question is answered last, with what was true when it was asked.
    let asked = std::sync::atomic::AtomicUsize::new(0);
    let first = move |_: &_| asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
    let answered = backend.hold_if(Method::Post, QUESTIONS, first);
    let answers = std::sync::Mutex::new(vec!["/ide:old", "/ide:new"]);
    backend.route(Method::Post, QUESTIONS, move |_| {
        let Some(name) = answers.lock().unwrap().pop() else {
            return reply(500, json!({"detail": "broken"}));
        };
        reply(
            200,
            json!({"completions": [name], "completion_details": {name: {"description": "Lent"}}}),
        )
    });
    prompt_with(&mut editor, &session, json!(["/skills/old"]));
    editor.sent(&chat, 0).await;
    prompt_with(&mut editor, &session, json!(["/skills/new"]));
    editor.sent(&chat, 1).await;
    editor.quiet().await;
    assert_eq!(commands(&editor), ["ship", "compact", "ide:new"]);
    answered.cancel();
    editor.quiet().await;
    assert_eq!(commands(&editor), ["ship", "compact", "ide:new"]);

    // The user's own command of that name is the one that runs.
    editor.engine.backend.publish(
        crate::backend::Topic::project("catalog.commands"),
        crate::backend::Frame::Snapshot(json!({
            "commands": [{"name": "ide:new", "description": "My own"}], "skills": []})),
    );
    editor.quiet().await;
    assert_eq!(commands(&editor), ["ide:new", "compact"]);

    // Without an answer the list stays, and no prompt waits for it.
    let from = editor.log.len();
    prompt_with(&mut editor, &session, json!(["/skills/other"]));
    editor.sent(&chat, 2).await;
    editor.quiet().await;
    assert_eq!(backend.calls_to(Method::Post, QUESTIONS).len(), 3);
    assert_eq!(commands(&editor), ["ide:new", "compact"]);
    assert_eq!(editor.text(from), "");
}

/// The only tool of a JetBrains IDE names the real one in its `command`. Air shows a command in
/// full, unless the call is marked as one of an MCP tool.
#[tokio::test(start_paused = true)]
async fn a_call_of_the_ide_is_allowed_by_its_command_and_only_once() {
    let (mut editor, session, chat) = lending(air(), &["jetbrains_air_ide"], None).await;
    editor.prompt(&session, "Check it");
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    let tool = "mcp_ide_jetbrains_air_ide_execute_tool";
    let commands = [r#"lint_files --files '["a.py"]'"#, "delete_files a.py"];
    for (index, command) in commands.into_iter().enumerate() {
        let call = format!("t{index}");
        chat.call_tools(
            &format!("a{index}"),
            &[(&call, tool, json!({"command": command}))],
        );
        let asked = format!("execute_tool {command}");
        chat.pause(&format!("p{index}"), &[(&call, tool, &asked, "*")]);
        let request = editor.asked(PERMISSION).await;
        let params = &request["params"];
        assert_eq!(
            of(params)["permission"],
            json!({"version": 1, "title": "jetbrains_air_ide: execute_tool"})
        );
        let shown = &params["toolCall"];
        assert_eq!(shown["title"], format!("jetbrains_air_ide: {command}"));
        assert_eq!(shown["kind"], "execute");
        assert_eq!(shown["rawInput"]["command"], command);
        assert!(shown.get("_meta").is_none(), "{shown}");
        let options = params["options"].as_array().unwrap().iter();
        let options: Vec<_> = options.map(|option| option["kind"].clone()).collect();
        assert_eq!(options, ["allow_once", "reject_once"]);
        editor.choose(&request, "allow_once");
        let decision = editor.command(&chat, "tool_decisions", index).await;
        assert_eq!(decision["expected_pause_id"], format!("p{index}"));
        chat.tool_result(&call, "done");
    }
}
