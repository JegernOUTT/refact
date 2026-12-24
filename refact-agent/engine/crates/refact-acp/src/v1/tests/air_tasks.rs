//! Work that JetBrains Air shows beside the conversation.

use std::collections::{HashMap, HashSet};

use super::air::{air, air_sessions, another, of};
use super::catch_up::first_session;
use super::review_prompts::ask_for_a_child;
use super::*;
use crate::backend::Closed;
use crate::testing::engine::assignment;
use crate::testing::{reply, TempFolder};

const STOP: &str = "_session/async_task/stop";
const FORM: &str = "elicitation/create";
const ANSWER: &str = "submit_question_response";

fn stop(session: &str, task: &str) -> Value {
    json!({"sessionId": session, "asyncTaskId": task})
}

/// What Air calls this task.
fn name_of(editor: &Editor, task: &str) -> String {
    let updates = editor.updates(0).into_iter();
    let names = updates.filter_map(|(_, update)| Some(update["asyncTaskId"].as_str()?.to_owned()));
    let mut names = names.filter(|name| name.starts_with(&format!("{task}~")));
    names.next().expect("Air knows the task")
}

/// What Air heard about tasks since `from`, as `(session, id, state)`.
fn tasks(editor: &Editor, from: usize) -> Vec<(String, String, String)> {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let task = |value: &Value| text(value).split('~').next().unwrap().to_owned();
    let mut told = Vec::new();
    for message in &editor.log[from..] {
        let update = &message["params"]["update"];
        let state = match update["sessionUpdate"].as_str() {
            Some("async_task_spawned") => "running".to_owned(),
            Some("async_task_state_update") => text(&update["state"]),
            _ => continue,
        };
        let session = text(&message["params"]["sessionId"]);
        told.push((session, task(&update["asyncTaskId"]), state));
    }
    told
}

fn states(editor: &Editor, from: usize) -> Vec<String> {
    let told = tasks(editor, from).into_iter();
    told.map(|(_, _, state)| state).collect()
}

async fn a_second(editor: &mut Editor) {
    tokio::time::sleep(Duration::from_secs(1)).await;
    editor.quiet().await;
}

#[tokio::test(start_paused = true)]
async fn a_command_in_the_background_is_a_task_that_air_can_stop() {
    let (mut editor, session, chat) = Editor::with_session_and(air()).await;
    let capabilities = of(&editor.log[0]["result"])["capabilities"].to_string();
    assert!(capabilities.contains("asyncTasks"), "{capabilities}");
    let prompt = editor.prompt(&session, "Serve it");
    let sent = editor.sent(&chat, 0).await;
    chat.save(&sent);
    chat.run_in_background("p1", "t1", "Start the server", "npm run dev");
    chat.complete(&sent);
    editor.response(prompt).await;
    let updates = editor.updates(0);
    let marked = updates
        .iter()
        .position(|(_, update)| of(update)["asyncTasks"] == json!({"backgrounded": true}));
    let spawned = updates
        .iter()
        .position(|(kind, _)| kind == "async_task_spawned");
    // The card of the call has to stay open.
    assert!(marked.is_some() && marked < spawned, "{updates:?}");
    assert_eq!(
        updates[spawned.unwrap()].1,
        json!({"sessionUpdate": "async_task_spawned", "asyncTaskId": name_of(&editor, "p1"),
            "name": "Start the server", "taskType": "shell", "description": "npm run dev",
            "showInTranscript": false, "canStop": true, "toolCallId": "t1"})
    );

    let from = editor.log.len();
    let answer = editor.call(STOP, stop(&session, "p1")).await;
    assert_eq!(answer["result"], json!({"stopped": true}));
    editor.quiet().await;
    assert_eq!(states(&editor, from), ["stopped"]);
    for task in ["p1", "never-heard-of"] {
        let answer = editor.call(STOP, stop(&session, task)).await;
        assert_eq!(answer["result"], json!({"stopped": false}));
    }
    let backend = &editor.engine.backend;
    let kills = backend.calls_to(Method::Post, "/exec/*/kill");
    assert_eq!(kills.len(), 1);
    assert_eq!(kills[0].query, [("chat_id".to_owned(), chat.id.clone())]);
}

#[tokio::test(start_paused = true)]
async fn a_task_that_could_not_be_stopped_goes_on() {
    let (mut editor, session, chat) = Editor::with_session_and(air()).await;
    chat.run_in_background("p1", "t1", "Start the server", "npm run dev");
    editor.quiet().await;
    let backend = editor.engine.backend.clone();
    backend.route(Method::Post, "/exec/*/kill", |_| {
        reply(403, json!({"error": "Not yours"}))
    });
    let answer = editor.call(STOP, stop(&session, "p1")).await;
    assert_eq!(error(&answer), (-32603, "Not yours"));
    // It ended before the request arrived.
    backend.route(Method::Post, "/exec/*/kill", |_| {
        reply(404, json!({"error": "process not found"}))
    });
    let answer = editor.call(STOP, stop(&session, "p1")).await;
    assert_eq!(answer["result"], json!({"stopped": false}));
    let answer = editor.call(STOP, json!({"sessionId": session})).await;
    assert_eq!(error(&answer).0, -32602);
    editor.quiet().await;
    assert_eq!(states(&editor, 0), ["running"]);
    chat.end_process("p1", "exited", Some(0));
    editor.quiet().await;
    assert_eq!(states(&editor, 0), ["running", "completed"]);
}

#[tokio::test(start_paused = true)]
async fn a_command_that_runs_on_is_a_task_of_the_next_connection() {
    let (mut editor, session, chat) = Editor::with_session_and(air()).await;
    for (process, call) in [("p1", "t1"), ("p2", "t2"), ("p3", "t3")] {
        chat.run_in_background(process, call, "Start a server", "npm run dev");
    }
    editor.quiet().await;
    assert_eq!(states(&editor, 0), ["running"; 3]);
    chat.end_process("p2", "exited", Some(0));
    let running = |task: &str| (session.clone(), task.to_owned(), "running".to_owned());

    let mut names = HashSet::from([name_of(&editor, "p1")]);
    // In the end the latest rows are not all that the chat has.
    for (method, rows) in [
        ("session/load", 256),
        ("session/resume", 256),
        ("session/load", 2),
    ] {
        editor = Editor::start_with(editor.leave().await, air()).await;
        editor.engine.send_at_once(rows);
        chat.snapshot();
        let answer = editor.call(method, existing(&session)).await;
        assert!(answer["result"].is_object(), "{answer}");
        editor.quiet().await;
        let mut told = tasks(&editor, 0);
        told.sort();
        assert_eq!(told, [running("p1"), running("p3")], "{method}, {rows}");
        // Air has ended the task of the former connection, and forgets nothing.
        assert!(names.insert(name_of(&editor, "p1")), "{names:?}");
    }

    let from = editor.log.len();
    let name = name_of(&editor, "p1");
    let answer = editor.call(STOP, stop(&session, &name)).await;
    assert_eq!(answer["result"], json!({"stopped": true}));
    editor.quiet().await;
    chat.end_process("p3", "exited", Some(0));
    editor.quiet().await;
    assert_eq!(states(&editor, from), ["stopped", "completed"]);
}

/// Air shows them as running until it is told how they ended, also when it has closed the session.
#[tokio::test(start_paused = true)]
async fn tasks_that_ended_while_the_session_was_closed_end_in_air() {
    for (method, rows) in [
        ("session/load", 256),
        ("session/resume", 256),
        ("session/load", 2),
        ("session/resume", 2),
    ] {
        let folder = TempFolder::new();
        let (mut editor, session, chat) = match rows {
            // Without a note nobody looks further back than that.
            2 => first_session(&folder, air()).await,
            _ => Editor::with_session_and(air()).await,
        };
        editor.engine.send_at_once(rows);
        for (process, call) in [("p1", "t1"), ("p2", "t2"), ("p3", "t3"), ("p4", "t4")] {
            chat.run_in_background(process, call, "Start a server", "npm run dev");
        }
        chat.run_script("t5", "Build");
        for process in ["p5", "p6"] {
            chat.run_from_script("t5", process, "Watch the files", "npm run watch");
        }
        chat.run("generating");
        a_second(&mut editor).await;
        let shown = tasks(&editor, 0);
        assert_eq!(states(&editor, 0), ["running"; 8], "{shown:?}");
        let turn = shown[7].1.as_str();
        let closed = editor.call("session/close", json!({"sessionId": session}));
        assert!(closed.await["result"].is_object());

        let from = editor.log.len();
        chat.run("idle");
        chat.end_process("p1", "exited", Some(0));
        chat.end_process("p2", "exited", Some(1));
        chat.forget_process("p3");
        chat.end_script("t5", "completed");
        chat.end_process("p6", "exited", Some(0));
        let opened = editor.call(method, existing(&session)).await;
        assert!(opened["result"].is_object(), "{opened}");
        editor.quiet().await;
        let told: HashMap<_, _> = tasks(&editor, from)
            .into_iter()
            .map(|(owner, task, state)| {
                assert_eq!(owner, session);
                (task, state)
            })
            .collect();
        let expected = [
            ("p1", "completed"),
            ("p2", "failed"),
            ("p3", "stopped"),
            ("p4", "running"),
            ("p5", "running"),
            ("p6", "completed"),
            ("t5", "completed"),
            (turn, "stopped"),
        ];
        let expected = expected.map(|(task, state)| (task.to_owned(), state.to_owned()));
        assert_eq!(told, HashMap::from(expected), "{method}, {rows}");

        let from = editor.log.len();
        chat.end_process("p4", "exited", Some(0));
        chat.end_process("p5", "exited", Some(1));
        editor.quiet().await;
        assert_eq!(states(&editor, from), ["completed", "failed"]);
    }
}

/// A goal, a finished child agent or the web UI started it.
#[tokio::test(start_paused = true)]
async fn a_turn_without_a_prompt_is_a_task() {
    let (mut editor, session, chat) = Editor::with_session_and(air()).await;
    // Too short to be worth a word.
    chat.run("generating");
    a_moment().await;
    chat.run("idle");
    a_second(&mut editor).await;
    assert!(tasks(&editor, 0).is_empty());

    chat.run("generating");
    a_second(&mut editor).await;
    let spawned = editor.updates(0).pop().unwrap().1;
    assert_eq!(spawned["sessionUpdate"], "async_task_spawned");
    assert_eq!(spawned["taskType"], "turn");
    assert_eq!(spawned["name"], "Refact is working");
    assert_eq!(spawned["canStop"], true);
    chat.run("idle");
    editor.quiet().await;
    assert_eq!(states(&editor, 0), ["running", "completed"]);

    // Stopping it is what Stop does in Refact.
    let from = editor.log.len();
    chat.run("generating");
    a_second(&mut editor).await;
    let task = tasks(&editor, from)[0].1.clone();
    let answer = editor.call(STOP, stop(&session, &task)).await;
    assert_eq!(answer["result"], json!({"stopped": true}));
    editor.command(&chat, "abort", 0).await;
    editor.quiet().await;
    assert_eq!(states(&editor, from), ["running", "stopped"]);

    let from = editor.log.len();
    chat.run("generating");
    a_second(&mut editor).await;
    chat.event(json!({"type": "runtime_updated", "state": "error", "error": "No credits"}));
    editor.quiet().await;
    assert_eq!(states(&editor, from), ["running", "failed"]);
}

/// While Air shows a turn, it keeps back what the user writes, and here that is the answer. It closes
/// the form itself when the prompt ends.
#[tokio::test(start_paused = true)]
async fn the_question_of_a_child_keeps_no_turn_open() {
    let (mut editor, session, chat) = Editor::with_session_and(air()).await;
    let prompt = editor.prompt(&session, "Clean up");
    let sent = editor.sent(&chat, 0).await;
    chat.save(&sent);
    ask_for_a_child(&chat);
    let form = editor.asked(FORM).await;
    chat.complete(&sent);
    editor.response(prompt).await;
    editor.answer(&form, json!({"action": "cancel"}));
    a_second(&mut editor).await;
    assert!(editor.text(0).contains("Run `make`?"));
    assert!(states(&editor, 0).is_empty(), "nothing works here");

    // A notice wakes the parent.
    chat.run("generating");
    a_second(&mut editor).await;
    chat.answer("a2", "The child still waits");
    chat.run("idle");
    a_second(&mut editor).await;
    assert_eq!(states(&editor, 0), ["running", "completed"]);
    editor.prompt(&session, "reject");
    let body = editor.command(&chat, ANSWER, 0).await;
    assert_eq!(body["response"]["answers"][0]["answer"], "reject");
}

#[tokio::test(start_paused = true)]
async fn a_turn_that_waits_for_words_is_over() {
    for author in ["a goal", "another client", "this client"] {
        let (mut editor, session, chat) = Editor::with_session_and(air()).await;
        match author {
            "a goal" => chat.run("generating"),
            "another client" => chat.write_as("other", "Ship it"),
            _ => {
                editor.prompt(&session, "Ship it");
                let sent = editor.sent(&chat, 0).await;
                chat.save(&sent);
            }
        }
        a_second(&mut editor).await;
        chat.call_tools("a1", &[("q", "ask_questions", json!({}))]);
        for prompt in chat.turn() {
            chat.wait_on(&prompt, Some("question"));
        }
        let question = json!([{"id": "q1", "type": "yes_no", "text": "Really?"}]);
        chat.ask("q", 42, question);
        // This can be answered as long as it is there.
        let form = editor.asked(FORM).await;
        a_second(&mut editor).await;
        let tasks = usize::from(author != "this client");
        assert_eq!(states(&editor, 0), ["running"][..tasks], "{author}");
        editor.answer(&form, json!({"action": "cancel"}));
        a_second(&mut editor).await;
        assert!(editor.text(0).contains("Really?"), "{author}");
        let told = ["running", "completed"];
        assert_eq!(states(&editor, 0), told[..2 * tasks], "{author}");
        editor.prompt(&session, "Yes");
        let body = editor.command(&chat, ANSWER, 0).await;
        assert_eq!(body["response"]["answers"][0]["answer"], true, "{author}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_turn_that_waits_for_a_child_goes_on_after_the_answer() {
    let (mut editor, session, chat) = Editor::with_session_and(air()).await;
    chat.run("generating");
    a_second(&mut editor).await;
    ask_for_a_child(&chat);
    let form = editor.asked(FORM).await;
    editor.answer(&form, json!({"action": "cancel"}));
    a_second(&mut editor).await;
    assert_eq!(states(&editor, 0), ["running"], "it still works");
    chat.answer("a1", "Let us see what it finds");
    chat.call_tools("a2", &[("w", "wait", json!({}))]);
    chat.run("executing_tools");
    let from = editor.log.len();
    a_second(&mut editor).await;
    assert_eq!(states(&editor, 0), ["running", "completed"]);
    assert!(editor.text(from).contains("Run `make`?"), "the last words");

    let message = json!({"sessionId": session, "prompt": [{"type": "text", "text": "Approve"}]});
    let answer = editor.call("_session/steering", message).await;
    assert_eq!(answer["result"], json!({"outcome": "startedNewTurn"}));
    editor.command(&chat, ANSWER, 0).await;
    a_second(&mut editor).await;
    assert_eq!(states(&editor, 0), ["running", "completed", "running"]);
    chat.tool_result("w", "It is done");
    chat.run("idle");
    editor.quiet().await;
    let told = ["running", "completed", "running", "completed"];
    assert_eq!(states(&editor, 0), told);
}

#[tokio::test(start_paused = true)]
async fn opening_a_session_that_is_open_ends_nothing() {
    let (mut editor, session, chat) = Editor::with_session_and(air()).await;
    chat.run_in_background("p1", "t1", "Start the server", "npm run dev");
    chat.run("generating");
    a_second(&mut editor).await;
    assert_eq!(states(&editor, 0), ["running"; 2]);
    for method in ["session/load", "session/resume"] {
        let opened = editor.call(method, existing(&session)).await;
        assert!(opened["result"].is_object(), "{opened}");
        a_second(&mut editor).await;
        assert!(states(&editor, 0).iter().all(|state| state == "running"));
    }
    let from = editor.log.len();
    chat.run("idle");
    chat.end_process("p1", "exited", Some(0));
    editor.quiet().await;
    assert_eq!(states(&editor, from), ["completed"; 2]);
}

#[tokio::test(start_paused = true)]
async fn a_prompt_takes_over_the_turn() {
    let (mut editor, session, chat) = Editor::with_session_and(air()).await;
    chat.run("generating");
    a_second(&mut editor).await;
    assert_eq!(states(&editor, 0), ["running"]);
    let prompt = editor.prompt(&session, "And the docs");
    let sent = editor.sent(&chat, 0).await;
    chat.save(&sent);
    a_second(&mut editor).await;
    assert_eq!(states(&editor, 0), ["running", "completed"]);
    chat.complete(&sent);
    editor.response(prompt).await;
    a_second(&mut editor).await;
    assert_eq!(states(&editor, 0).len(), 2);

    // Air hears nothing else of the end of a turn that a steering message started.
    let from = editor.log.len();
    let message = json!({"sessionId": session, "prompt": [{"type": "text", "text": "Go on"}]});
    let answer = editor.call("_session/steering", message).await;
    assert_eq!(answer["result"], json!({"outcome": "startedNewTurn"}));
    let sent = editor.sent(&chat, 1).await;
    chat.save(&sent);
    a_second(&mut editor).await;
    chat.complete(&sent);
    editor.quiet().await;
    assert_eq!(states(&editor, from), ["running", "completed"]);
}

#[tokio::test(start_paused = true)]
async fn a_turn_that_cannot_be_followed_any_more_did_not_succeed() {
    let (mut editor, _, chat) = Editor::with_session_and(air()).await;
    chat.run("generating");
    a_second(&mut editor).await;
    chat.close(Closed::Ended("The daemon is gone".into()));
    editor.quiet().await;
    assert_eq!(states(&editor, 0), ["running", "stopped"]);
}

#[tokio::test(start_paused = true)]
async fn a_task_of_a_child_agent_belongs_to_its_session() {
    let engine = FakeEngine::new(ROOT);
    let task = assignment("u1", "Look around");
    let child = engine.add_chat("child", vec![task]);
    child.run("generating");
    let mut editor = Editor::start_with(engine, air()).await;
    let answer = editor.call("session/new", new_session()).await;
    let session = answer["result"]["sessionId"].as_str().unwrap().to_owned();
    let chat = editor.engine.chat(1);
    chat.set_agents(vec![json!({"agentId": "bg-1", "parentChatId": chat.id,
        "childChatId": "child", "kind": "subagent", "status": "running", "title": "Look",
        "changeSeq": 1})]);
    editor.quiet().await;
    child.run_in_background("p1", "t1", "Start the server", "npm run dev");
    child.run_in_background("p2", "t2", "Start the other one", "npm run other");
    editor.quiet().await;
    let of_child = air_sessions(&editor, &child).pop().unwrap();
    let told: Vec<_> = tasks(&editor, 0)
        .into_iter()
        .filter(|(owner, ..)| *owner == of_child)
        .collect();
    assert_eq!(told.len(), 2, "{told:?}");
    // Air may name the session of the child or the one it belongs to.
    for (owner, task) in [(&of_child, "p1"), (&session, "p2")] {
        let answer = editor.call(STOP, stop(owner, task)).await;
        assert_eq!(answer["result"], json!({"stopped": true}), "{owner}");
    }
    let backend = &editor.engine.backend;
    let kills = backend.calls_to(Method::Post, "/exec/*/kill");
    let named = kills.iter().map(|call| call.query[0].1.as_str());
    assert_eq!(named.collect::<Vec<_>>(), ["child", "child"]);
}

#[tokio::test(start_paused = true)]
async fn tasks_of_a_child_agent_end_after_a_break_too() {
    for method in ["session/load", "session/resume"] {
        let engine = FakeEngine::new(ROOT);
        let child = engine.add_chat("child", vec![assignment("u1", "Look around")]);
        child.run("generating");
        let mut editor = Editor::start_with(engine, air()).await;
        let answer = editor.call("session/new", new_session()).await;
        let session = answer["result"]["sessionId"].as_str().unwrap().to_owned();
        let chat = editor.engine.chat(1);
        chat.add(json!({"message_id": "u0", "role": "user", "content": "Ask a helper"}));
        chat.set_agents(vec![json!({"agentId": "bg-1", "parentChatId": chat.id,
            "childChatId": "child", "kind": "subagent", "status": "running", "title": "Look",
            "changeSeq": 1})]);
        editor.quiet().await;
        child.run_in_background("p1", "t1", "Start the server", "npm run dev");
        child.run_in_background("p2", "t2", "Start the other one", "npm run other");
        child.run_script("t3", "Build");
        child.run_from_script("t3", "p3", "Watch the files", "npm run watch");
        editor.quiet().await;
        let of_child = air_sessions(&editor, &child).pop().unwrap();
        let closed = editor.call("session/close", json!({"sessionId": session}));
        assert!(closed.await["result"].is_object());

        let from = editor.log.len();
        child.end_process("p1", "exited", Some(0));
        child.end_process("p3", "exited", Some(1));
        let opened = editor.call(method, existing(&session)).await;
        assert!(opened["result"].is_object(), "{opened}");
        editor.quiet().await;
        let mut told = tasks(&editor, from);
        told.sort();
        let expected = [
            ("p1", "completed"),
            ("p2", "running"),
            ("p3", "failed"),
            ("t3", "running"),
        ];
        let expected =
            expected.map(|(task, state)| (of_child.clone(), task.to_owned(), state.to_owned()));
        assert_eq!(told, expected, "{method}");
    }
}

#[tokio::test(start_paused = true)]
async fn nobody_else_hears_of_tasks() {
    let mut older = air();
    older["_meta"]["jetbrains"]["air"]["capabilities"] = json!(["diffPatch"]);
    for capabilities in [another(), older] {
        let (mut editor, _, chat) = Editor::with_session_and(capabilities).await;
        chat.run_in_background("p1", "t1", "Start the server", "npm run dev");
        chat.run("generating");
        a_second(&mut editor).await;
        let text = json!(editor.log[1..]).to_string();
        assert!(!text.contains("async_task") && !text.contains("asyncTasks"));
    }
    let (mut editor, session, _) = Editor::with_session_and(another()).await;
    let answer = editor.call(STOP, stop(&session, "p1")).await;
    assert_eq!(error(&answer).0, -32601);
}

/// Refact's agents work with scripts, so this is how nearly every server starts.
#[tokio::test(start_paused = true)]
async fn the_card_of_a_command_that_a_script_leaves_running_stays_open() {
    let (mut editor, _session, chat) = Editor::with_session_and(air()).await;
    chat.run_script("t1", "Serve");
    chat.run_from_script("t1", "p1", "Start the server", "npm run dev");
    editor.quiet().await;
    let updates = editor.updates(0);
    let task = updates.iter().find(|(kind, update)| {
        kind == "async_task_spawned" && update["name"] == "Start the server"
    });
    let call = &task.expect("a task").1["toolCallId"];
    assert_eq!(*call, "t1/py_r1_1");
    let marked = updates.iter().any(|(_, update)| {
        update["toolCallId"] == *call && of(update)["asyncTasks"] == json!({"backgrounded": true})
    });
    assert!(marked, "it looks finished");
}
