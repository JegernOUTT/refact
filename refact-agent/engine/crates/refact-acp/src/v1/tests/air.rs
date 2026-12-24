//! What JetBrains Air gets, and that nobody else gets it.

use super::*;
use crate::backend::{Frame, Topic};
use crate::testing::engine::{assignment, MODEL, OTHER_MODEL};
use crate::testing::Outage;

/// The way Air 2026.3 declares itself.
pub(super) fn air() -> Value {
    let mut capabilities = another();
    capabilities["_meta"]["jetbrains"] = json!({"air": {"version": 1, "capabilities": [
        "sessionFailure", "recommendedValue", "nativeSubagentSessions", "asyncTasks",
        "asyncTaskSessions", "backgroundSubagents", "agentFileChangeReport", "planFile",
        "diffPatch", "rawInputRendering", "planContentDelta", "modelProviderGroups",
        "loadReplayEnd", "sessionIndex", "sessionTranscriptText",
    ]}});
    capabilities
}

/// A client that can do the same and is not Air.
pub(super) fn another() -> Value {
    json!({
        "elicitation": {"form": {}, "url": {}}, "plan": {}, "subagents": {},
        "_meta": {"terminal_output_delta": true},
    })
}

/// Air's part of a `_meta`.
pub(super) fn of(holder: &Value) -> &Value {
    &holder["_meta"]["jetbrains"]["air"]
}

async fn prompted(editor: &mut Editor, session: &str, chat: &FakeChat) -> (u64, String) {
    let sent = chat.commands("user_message").len();
    let prompt = editor.prompt(session, "Do it");
    let id = editor.sent(chat, sent).await;
    chat.save(&id);
    editor.quiet().await;
    (prompt, id)
}

fn result(call: &str, extra: Value) -> Value {
    let mut row = json!({"message_id": format!("{call}-result"), "role": "tool",
        "tool_call_id": call, "content": "done"});
    row.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    row
}

fn agent(status: &str, seq: u64) -> Value {
    json!({"agentId": "bg-1", "parentChatId": "new-1", "childChatId": "child", "kind": "subagent",
        "status": status, "title": "Subagent: Look around", "changeSeq": seq,
        "parentToolCallId": "t5"})
}

/// Everything that Air has a word of its own for.
async fn a_busy_session(capabilities: Value) -> (Editor, Value) {
    let engine = FakeEngine::new(ROOT);
    engine.backend.publish(
        Topic::project("catalog.commands"),
        Frame::Snapshot(json!({"commands": [], "skills": [{"name": "pdf",
            "description": "Read PDFs", "user_invocable": true, "path": "/skills/pdf/SKILL.md"}]})),
    );
    let mut editor = Editor::connect(engine);
    let greeting = editor
        .call(
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": capabilities}),
        )
        .await;
    let answer = editor.call("session/new", new_session()).await;
    let session = answer["result"]["sessionId"].as_str().unwrap().to_owned();
    let chat = editor.engine.chat(0);
    editor.quiet().await;

    let (prompt, id) = prompted(&mut editor, &session, &chat).await;
    chat.call_tools(
        "a1",
        &[
            (
                "t1",
                "shell",
                json!({"command": "make", "description": "Build it"}),
            ),
            ("t2", "mcp_stdio_docs_search", json!({"query": "acp"})),
            ("t3", "activate_skill", json!({"name": "pdf"})),
            (
                "t4",
                "create_textdoc",
                json!({"path": "new.rs", "content": "x\n"}),
            ),
        ],
    );
    chat.run("executing_tools");
    chat.add(result(
        "t1",
        json!({"exec": {"status": "exited", "exit_code": 0, "command": "make"}}),
    ));
    chat.add(result(
        "t2",
        json!({"mcp": {"server": "mcp_stdio_docs", "tool": "search"}}),
    ));
    chat.add(result("t3", json!({})));
    let chunk = json!([{"file_name": "/work/demo/new.rs", "file_action": "edit", "line1": 1,
        "line2": 1, "lines_remove": "", "lines_add": "x\n\n"}]);
    let mut created = result(
        "t4",
        json!({"tool_output": {"files": [{"path": "/work/demo/new.rs", "action": "created"}]}}),
    );
    created["role"] = json!("diff");
    created["content"] = json!(chunk.to_string());
    chat.add(created);
    for phase in ["running", "applied"] {
        chat.event(json!({"type": "runtime_updated", "state": "generating",
            "compression_phase": phase}));
    }
    chat.set_goal(
        json!({"content": "Ship it", "version": 1, "revision": 1, "active": true,
        "status": "active", "progress": {"turns_used": 2, "started_at_ms": 5}, "tasks": []}),
    );
    editor.quiet().await;

    chat.call_tools("a2", &[("t6", "shell", json!({"command": "rm -rf /"}))]);
    let forced = "Protected configuration changes require confirmation";
    chat.pause("p1", &[("t6", "shell", "rm -rf /", forced)]);
    let request = editor.asked("session/request_permission").await;
    editor.choose(&request, "reject_once");
    editor.command(&chat, "tool_decisions", 0).await;
    chat.tool_result("t6", "Tool call denied by user.");
    chat.call_tools("a3", &[("t7", "ask_questions", json!({}))]);
    chat.ask(
        "t7",
        1,
        json!([{"id": "sure", "type": "yes_no", "text": "Sure?"}]),
    );
    let form = editor.asked("elicitation/create").await;
    editor.answer(
        &form,
        json!({"action": "accept", "content": {"question_0": "maybe later"}}),
    );
    editor.command(&chat, "submit_question_response", 0).await;
    editor.quiet().await;

    chat.add(
        json!({"message_id": "e1", "role": "error", "content": "The provider is overloaded",
        "error_info": {"category": "ProviderTransient", "title": "Overloaded"}}),
    );
    chat.finish(&id, json!({"kind": "failed", "message": "The turn failed"}));
    editor.response(prompt).await;
    editor.quiet().await;
    (editor, greeting["result"].clone())
}

/// The updates of one kind, in order.
fn updates(editor: &Editor, kind: &str) -> Vec<Value> {
    let updates = editor.updates(0).into_iter();
    updates
        .filter(|(found, _)| found == kind)
        .map(|(_, update)| update)
        .collect()
}

fn call(editor: &Editor, id: &str) -> Value {
    let calls = updates(editor, "tool_call");
    let found = calls.into_iter().find(|call| call["toolCallId"] == id);
    found.unwrap_or_else(|| panic!("no call {id}"))
}

/// What Air is told in updates that carry nothing else.
fn told(editor: &Editor, key: &str) -> Vec<Value> {
    let updates = updates(editor, "session_info_update").into_iter();
    updates
        .filter_map(|update| of(&update).get(key).cloned())
        .collect()
}

#[tokio::test(start_paused = true)]
async fn air_hears_its_own_words() {
    let (editor, greeting) = a_busy_session(air()).await;
    assert_eq!(of(&greeting)["version"], 1);
    let capabilities = of(&greeting)["capabilities"].as_array().unwrap();
    assert!(capabilities.contains(&json!("sessionFailure")));

    let shell = call(&editor, "t1");
    assert_eq!(of(&shell)["commandTitle"], "Build it");
    assert_eq!(of(&shell)["version"], 1);
    // Next to what every client with a terminal gets.
    assert_eq!(shell["_meta"]["terminal_info"]["terminal_id"], "t1");
    let mcp = call(&editor, "t2");
    assert_eq!(of(&mcp)["mcp"], json!({"server": "docs", "tool": "search"}));
    assert_eq!(mcp["_meta"]["is_mcp_tool_call"], true);
    assert_eq!(of(&call(&editor, "t3"))["skill"]["name"], "pdf");
    let created = updates(&editor, "tool_call_update");
    let created = created
        .iter()
        .find(|update| update["content"][0]["type"] == "diff")
        .unwrap();
    let diff = &created["content"][0];
    assert_eq!(diff["path"], "/work/demo/new.rs");
    assert_eq!(diff["newText"], "");
    let patch = of(diff)["diffPatch"]["text"].as_str().unwrap();
    assert!(patch.ends_with("\n+++ b/work/demo/new.rs\n@@ -0,0 +1,1 @@\n+x\n"));

    let calls = updates(&editor, "tool_call");
    let compactions: Vec<_> = calls
        .iter()
        .filter_map(|call| of(call).get("contextCompaction"))
        .collect();
    assert_eq!(
        compactions,
        [
            &json!({"version": 1}),
            &json!({"version": 1, "trigger": "automatic"})
        ]
    );
    assert_eq!(
        told(&editor, "goal").last().unwrap(),
        &json!({"objective": "Ship it", "status": "active", "iterations": 2, "createdAt": 5,
            "controlMethod": "_session/goal"})
    );

    let commands = &updates(&editor, "available_commands_update")[0]["availableCommands"];
    assert_eq!(of(&commands[0])["kind"], "skill");
    assert_eq!(of(&commands[0])["skillPath"], "/skills/pdf/SKILL.md");

    let request = |method: &str| {
        let mut log = editor.log.iter();
        log.find(|message| message["method"] == method).unwrap()["params"].clone()
    };
    let permission = request("session/request_permission");
    assert_eq!(
        of(&permission)["permission"],
        json!({"version": 1, "title": "rm -rf /", "defaultToNo": true,
            "description": "Protected configuration changes require confirmation"})
    );
    assert_eq!(permission["options"][0]["optionId"], "reject_once");
    let form = request("elicitation/create");
    assert_eq!(
        of(&form)["customAnswerFields"],
        json!(["question_0_custom"])
    );
    let other = &form["requestedSchema"]["properties"]["question_0_custom"];
    let mark = json!({"questionId": "question_0", "isCustomAnswer": true});
    assert_eq!(of(other)["customAnswer"], mark);
    assert_eq!(other["_meta"]["_askUserQuestionCustomAnswer"], mark);
}

#[tokio::test(start_paused = true)]
async fn settings_say_what_refact_recommends() {
    let (editor, _) = a_busy_session(air()).await;
    let opened = editor
        .log
        .iter()
        .find(|message| message["result"]["sessionId"].is_string())
        .unwrap();
    let result = &opened["result"];
    let options = result["configOptions"].as_array().unwrap();
    let option = |id: &str| options.iter().find(|option| option["id"] == id).unwrap();
    let model = option("model");
    assert_eq!(of(model)["recommendedValue"], MODEL);
    let group = &model["options"][0];
    assert_eq!(group["name"], "Demo");
    let values: Vec<_> = group["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|choice| (choice["value"].as_str().unwrap(), of(choice)))
        .collect();
    let efforts = json!({"version": 1, "reasoningEfforts": {"values": ["low", "high"]}});
    assert_eq!(values, [(MODEL, &efforts), (OTHER_MODEL, &efforts)]);
    let modes = option("mode")["options"].as_array().unwrap();
    let kinds: Vec<_> = modes.iter().map(|mode| &of(mode)["kind"]).collect();
    assert_eq!(kinds, ["standard", "plan"]);
    let modes = result["modes"]["availableModes"].as_array().unwrap();
    assert_eq!(of(&modes[1])["kind"], "plan");
}

#[tokio::test(start_paused = true)]
async fn nobody_else_hears_airs_words() {
    let (editor, greeting) = a_busy_session(another()).await;
    assert_eq!(greeting.get("_meta"), None);
    for message in &editor.log {
        let text = message.to_string();
        for word in [
            "jetbrains",
            "_askUserQuestion",
            "is_mcp_tool_call",
            "subagent_spawned",
        ] {
            assert!(!text.contains(word), "{word}: {message:#}");
        }
    }
    // The same facts are there in the standard's words.
    let mut log = editor.log.iter();
    let permission = log.find(|message| message["method"] == "session/request_permission");
    let options = &permission.unwrap()["params"]["options"];
    assert_eq!(options[0]["optionId"], "allow_once");
}

#[tokio::test(start_paused = true)]
async fn a_free_answer_reaches_the_engine() {
    let (editor, _) = a_busy_session(air()).await;
    let chat = editor.engine.chat(0);
    let answer = &chat.commands("submit_question_response")[0]["response"]["answers"][0];
    assert_eq!(
        *answer,
        json!({"id": "sure", "disposition": "custom", "answer": "maybe later"})
    );
}

/// To an error Air adds "Failed", and before any answer also an offer to send the message again.
#[tokio::test(start_paused = true)]
async fn a_failed_prompt_ends_with_a_record() {
    let (mut editor, session, chat) = Editor::with_session_and(air()).await;
    let (prompt, id) = prompted(&mut editor, &session, &chat).await;
    chat.add(
        json!({"message_id": "e1", "role": "error", "content": "The provider is overloaded",
        "error_info": {"category": "ProviderTransient", "title": "Overloaded"}}),
    );
    editor.quiet().await;
    chat.finish(&id, json!({"kind": "failed", "message": "The turn failed"}));
    let answer = editor.response(prompt).await;
    assert_eq!(answer["result"]["stopReason"], "end_turn", "{answer}");
    assert_eq!(
        of(&answer["result"])["sessionFailure"],
        json!({"id": "e1", "revision": 1, "category": "service", "severity": "error",
            "title": "Overloaded", "details": "The provider is overloaded", "actions": ["retry"]})
    );

    // Without a trace in the conversation the end of the prompt says it all.
    let (first, first_id) = prompted(&mut editor, &session, &chat).await;
    let (second, second_id) = prompted(&mut editor, &session, &chat).await;
    let lost = json!({"kind": "failed", "message": "Out of credits"});
    chat.finish(&first_id, lost.clone());
    chat.finish(&second_id, lost);
    let first = editor.response(first).await;
    let second = editor.response(second).await;
    let record = &of(&first["result"])["sessionFailure"];
    assert_eq!(record["title"], "Out of credits");
    assert_eq!(record["actions"], json!([]));
    assert_eq!(&of(&second["result"])["sessionFailure"], record);
    editor.quiet().await;
    assert_eq!(told(&editor, "sessionFailure"), [Value::Null; 0]);
    assert_eq!(editor.text(0), "");
}

/// Then the offer to send it again is what the user needs.
#[tokio::test(start_paused = true)]
async fn a_message_that_never_arrived_ends_with_an_error() {
    let (mut editor, session, _) = Editor::with_session_and(air()).await;
    editor.engine.backend.take_down(Outage::NotRunning);
    let from = editor.log.len();
    let prompt = editor.prompt(&session, "Do it");
    let answer = editor.response(prompt).await;
    let (code, message) = error(&answer);
    assert_eq!(code, -32603);
    let records = told(&editor, "sessionFailure");
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0]["title"], message);
    assert_eq!(records[0]["category"], "connection");
    let place = |found: &dyn Fn(&Value) -> bool| editor.log[from..].iter().position(found);
    let record = place(&|told| told.to_string().contains("sessionFailure"));
    assert!(record < place(&|told| told["id"] == prompt));
}

/// Air would lock the input until a sign-in worked, although another model might do.
#[tokio::test(start_paused = true)]
async fn a_refused_login_leaves_the_choice_of_another_model() {
    let refused = json!({"kind": "failed", "code": "authentication_failed",
        "message": "Authentication failed: 401"});
    let row = json!({"message_id": "e1", "role": "error", "content": "401",
        "error_info": {"category": "AuthenticationFailed", "title": "Authentication failed"}});

    let (mut editor, session, chat) = Editor::with_session_and(air()).await;
    let (prompt, id) = prompted(&mut editor, &session, &chat).await;
    chat.add(row.clone());
    chat.finish(&id, refused.clone());
    let answer = editor.response(prompt).await;
    assert_eq!(answer["result"]["stopReason"], "end_turn", "{answer}");
    let record = &of(&answer["result"])["sessionFailure"];
    // Air shows nothing of the category "access", and offers "Sign in" only there.
    assert_eq!(record["category"], "service");
    assert_eq!(record["actions"], json!(["retry"]));
    let title = record["title"].as_str().unwrap();
    assert!(title.starts_with("Authentication failed"), "{title}");
    assert!(title.contains("another model"), "{title}");

    let (mut editor, session, chat) = Editor::with_session_and(another()).await;
    let (prompt, id) = prompted(&mut editor, &session, &chat).await;
    chat.add(row);
    chat.finish(&id, refused);
    let answer = editor.response(prompt).await;
    let (code, message) = error(&answer);
    assert_eq!(code, -32000, "other clients offer to sign in");
    assert!(message.contains("401"), "{message}");
}

/// Its own request was answered long ago, so only the conversation is left to tell it.
#[tokio::test(start_paused = true)]
async fn the_failure_of_a_message_for_the_running_turn_is_told_in_the_conversation() {
    let (mut editor, session, chat) = Editor::with_session_and(air()).await;
    chat.run("generating");
    editor.quiet().await;
    let steering = json!({"sessionId": session, "prompt": [{"type": "text", "text": "Also this"}]});
    let steered = editor.request("_session/steering", steering);
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    let answer = editor.response(steered).await;
    assert_eq!(answer["result"]["outcome"], "injected", "{answer}");
    chat.finish(&id, json!({"kind": "failed", "message": "Out of credits"}));
    editor.quiet().await;
    let records = told(&editor, "sessionFailure");
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0]["title"], "Out of credits");
}

#[tokio::test(start_paused = true)]
async fn a_retry_is_a_warning_that_turns_into_the_outcome() {
    let (mut editor, session, chat) = Editor::with_session_and(air()).await;
    let (prompt, id) = prompted(&mut editor, &session, &chat).await;
    let failure = |state: &str| {
        json!({"message_id": "e1", "role": "error", "content": "429",
            "error_info": {"category": "ProviderRateLimit", "title": "Rate limit reached"},
            "recovery_operation_id": "op", "recovery_record": {"state": state}})
    };
    let update = |state: &str| {
        chat.event(
            json!({"type": "message_updated", "message_id": "e1", "message": failure(state)}),
        )
    };
    chat.add(failure("waiting"));
    update("succeeded");
    chat.answer("a1", "Here it is");
    chat.complete(&id);
    let answer = editor.response(prompt).await;
    assert_eq!(answer["result"]["stopReason"], "end_turn");
    let told: Vec<_> = told(&editor, "sessionFailure")
        .into_iter()
        .map(|failure| (failure["revision"].clone(), failure["severity"].clone()))
        .collect();
    assert_eq!(
        told,
        [(json!(1), json!("warning")), (json!(2), json!("warning"))]
    );
}

/// The sessions that Air got for this child, one for each announcement.
pub(super) fn air_sessions(editor: &Editor, child: &FakeChat) -> Vec<String> {
    let updates = editor.updates(0).into_iter();
    let spawned = updates.filter(|(kind, _)| kind == "subagent_spawned");
    let sessions = spawned.map(|(_, update)| update["subagentSessionId"].as_str().unwrap().into());
    let of_child = |id: &String| id.starts_with(&format!("{}~", child.id));
    sessions.filter(of_child).collect()
}

/// Air ends a child's session for good.
#[tokio::test(start_paused = true)]
async fn every_task_of_a_child_has_a_session_of_its_own() {
    let engine = FakeEngine::new(ROOT);
    let child = engine.add_chat("child", vec![]);
    let mut editor = Editor::start_with(engine, air()).await;
    editor.call("session/new", new_session()).await;
    let chat = editor.engine.chat(1);
    editor.quiet().await;
    for (round, task) in [(0, "One"), (1, "Two")] {
        child.run("generating");
        chat.set_agents(vec![agent("running", 2 * round + 1)]);
        editor.quiet().await;
        child.add(json!({"message_id": format!("u{round}"), "role": "user", "content": task}));
        child.answer(&format!("a{round}"), &format!("{task}!"));
        editor.quiet().await;
        if round == 0 {
            child.run("completed");
            chat.set_agents(vec![agent("completed", 2)]);
            editor.quiet().await;
        }
    }
    let sessions = air_sessions(&editor, &child);
    assert_eq!(sessions.len(), 2);
    assert_ne!(sessions[0], sessions[1]);
    let told: Vec<_> = editor
        .log
        .iter()
        .filter_map(|message| {
            let params = &message["params"];
            let update = &params["update"];
            let is = |id: &Value| sessions.iter().position(|session| id == session);
            let session = is(&params["sessionId"]).or(is(&update["subagentSessionId"]))?;
            let shown = [
                &update["prompt"],
                &update["content"]["text"],
                &update["state"],
            ];
            Some((session, shown.into_iter().find_map(Value::as_str)?))
        })
        .collect();
    let expected = [
        (0, "One"),
        (0, "One!"),
        (0, "completed"),
        (1, "Two"),
        (1, "Two!"),
    ];
    assert_eq!(told, expected);

    // The user stops it with the id that Air knows.
    editor.notify("session/cancel", json!({"sessionId": sessions[1]}));
    let backend = editor.engine.backend.clone();
    let cancel = "/background-agents/*/cancel";
    let stopped = backend.wait_for_call(Method::Post, cancel, 0).await;
    assert!(stopped.path.contains("bg-1"), "{stopped:?}");
}

#[tokio::test(start_paused = true)]
async fn a_child_is_announced_once_with_its_task_and_ends_after_its_last_words() {
    let engine = FakeEngine::new(ROOT);
    let task = assignment("u1", "Look around and report");
    let child = engine.add_chat("child", vec![task]);
    child.run("generating");
    // Before anyone listens.
    child.write("a1", "I ");
    let mut editor = Editor::start_with(engine, air()).await;
    let answer = editor.call("session/new", new_session()).await;
    let session = answer["result"]["sessionId"].as_str().unwrap().to_owned();
    let chat = editor.engine.chat(1);
    editor.quiet().await;
    let from = editor.log.len();
    chat.call_tools("a1", &[("t5", "subagent", json!({"task": "Look around"}))]);
    chat.set_agents(vec![agent("running", 1)]);
    editor.quiet().await;
    child.write("a1", "found");
    // The parent hears of the end first, and then of the result.
    chat.set_agents(vec![agent("completed", 2)]);
    editor.quiet().await;
    let mut report = agent("completed", 3);
    report["resultSummary"] = json!("Found it");
    chat.set_agents(vec![report]);
    editor.quiet().await;
    child.write("a1", " it");
    child.run("completed");
    editor.quiet().await;

    let id = air_sessions(&editor, &child).pop().unwrap();
    let seen: Vec<_> = editor.log[from..]
        .iter()
        .filter_map(|message| {
            let params = &message["params"];
            let update = &params["update"];
            let owner = if params["sessionId"] == *id {
                "child"
            } else {
                assert_eq!(params["sessionId"], *session);
                "parent"
            };
            let kind = update["sessionUpdate"].as_str()?;
            let shown = match kind {
                "subagent_spawned" => {
                    assert_eq!(
                        *update,
                        json!({"sessionUpdate": kind, "subagentSessionId": id,
                            "name": "Look around", "task": "Look around",
                            "prompt": "Look around and report\n\n# Expected Result\nA short report.",
                            "capabilities": {"cancel": true}})
                    );
                    "spawned"
                }
                // Air hides a call with this mark, and with it the reason why no child came.
                "tool_call" => {
                    assert_eq!(of(update)["subagent"], Value::Null);
                    "called"
                }
                "subagent_state_update" => update["state"].as_str()?,
                "agent_message_chunk" => update["content"]["text"].as_str()?,
                "user_message_chunk" => "asked",
                _ => return None,
            };
            Some((owner, shown.to_owned()))
        })
        .collect();
    let expected = [
        ("parent", "called"),
        ("parent", "spawned"),
        ("child", "I "),
        ("child", "found"),
        ("child", " it"),
        ("parent", "completed"),
    ];
    assert_eq!(
        seen,
        expected.map(|(owner, shown)| (owner, shown.to_owned()))
    );
}

/// Its report is in the call that started it, and Air would show an empty conversation.
/// Its own stream may be slower, and the prompt may be all that the user waits for.
#[tokio::test(start_paused = true)]
async fn a_child_ends_before_the_prompt_that_it_worked_for() {
    let engine = FakeEngine::new(ROOT);
    let child = engine.add_chat("child", vec![]);
    child.run("generating");
    let mut editor = Editor::start_with(engine, air()).await;
    let answer = editor.call("session/new", new_session()).await;
    let session = answer["result"]["sessionId"].as_str().unwrap().to_owned();
    let chat = editor.engine.chat(1);
    let (prompt, id) = prompted(&mut editor, &session, &chat).await;
    chat.set_agents(vec![agent("running", 1)]);
    editor.quiet().await;
    chat.set_agents(vec![agent("completed", 2)]);
    chat.complete(&id);
    editor.response(prompt).await;
    let updates = editor.updates(0).into_iter();
    let ends = updates.filter(|(kind, _)| kind == "subagent_state_update");
    let ends: Vec<_> = ends.map(|(_, update)| update["state"].clone()).collect();
    assert_eq!(ends, ["completed"]);
}

#[tokio::test(start_paused = true)]
async fn a_child_that_ended_long_ago_is_not_announced() {
    let engine = FakeEngine::new(ROOT);
    let chat = engine.add_chat(
        "old",
        vec![json!({"message_id": "u1", "role": "user", "content": "Hi"})],
    );
    chat.set_agents(vec![agent("completed", 1)]);
    let mut editor = Editor::start_with(engine, air()).await;
    let answer = editor
        .call("session/load", existing(&chat.session().to_string()))
        .await;
    assert!(answer["result"].is_object(), "{answer}");
    editor.quiet().await;
    let text = json!(editor.log).to_string();
    assert!(!text.contains("subagent_"), "{text}");
    // Air learns when it has the whole conversation, before the answer.
    let position = |found: &dyn Fn(&Value) -> bool| editor.log.iter().position(found).unwrap();
    let end = position(&|message| of(&message["params"]["update"])["loadReplayEnd"] == true);
    let last = position(&|message| message["params"]["update"]["messageId"] == "u1");
    let response = position(&|message| *message == answer);
    assert!(last < end && end < response);
}
