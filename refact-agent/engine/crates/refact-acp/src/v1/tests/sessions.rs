use super::*;
use crate::backend::{Closed, Topic, Worktree};
use crate::testing::engine::{caps, MODEL, OTHER_MODEL};
use crate::testing::{reply, workspace, PROJECT};

const LEASES: &str = "/chats/*/mcp-leases";
const RELEASES: &str = "/chats/*/mcp-leases/*/release";

fn history() -> Vec<Value> {
    vec![
        json!({"message_id": "u1", "role": "user", "content": "Hi"}),
        json!({"message_id": "a1", "role": "assistant", "content": "Hello", "finish_reason": "stop"}),
    ]
}

fn server(name: &str) -> Value {
    json!({"name": name, "command": "/bin/true", "args": [], "env": [{"name": "K", "value": "secret"}]})
}

#[tokio::test(start_paused = true)]
async fn an_editor_learns_what_works() {
    let mut editor = Editor::connect(FakeEngine::new(ROOT));
    let answer = editor.call("session/new", new_session()).await;
    assert_eq!(error(&answer).0, -32600);

    // The way JetBrains Air writes its messages, with a key of its own.
    editor.send(json!({
        "type": "com.agentclientprotocol.rpc.JsonRpcRequest", "id": 7, "method": "initialize",
        "params": {
            "protocolVersion": 1,
            "clientCapabilities": {
                "fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false,
                "elicitation": {"form": {}, "url": {}}, "plan": {}, "subagents": {},
                "_meta": {"terminal_output_delta": true, "jetbrains": {"air": {"version": 1, "capabilities": ["diffPatch"]}}},
            },
            "clientInfo": {"name": "air-plugin:pycharm", "version": "263", "title": "PyCharm 2026.3"},
        },
        "jsonrpc": "2.0",
    }));
    let result = editor.response(7).await["result"].clone();
    assert_eq!(result["protocolVersion"], 1);
    assert_eq!(result["agentInfo"]["name"], "refact");
    assert_eq!(result["authMethods"][0]["id"], "refact-setup");
    let capabilities = &result["agentCapabilities"];
    assert_eq!(capabilities["loadSession"], true);
    assert_eq!(capabilities["promptCapabilities"]["image"], true);
    assert_eq!(capabilities["promptCapabilities"]["embeddedContext"], true);
    assert_eq!(capabilities["promptCapabilities"]["audio"], false);
    assert_eq!(capabilities["mcpCapabilities"]["http"], true);
    assert_eq!(capabilities["mcpCapabilities"]["sse"], false);
    let sessions = capabilities["sessionCapabilities"].as_object().unwrap();
    let mut names: Vec<_> = sessions.keys().map(String::as_str).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        ["close", "delete", "fork", "list", "resume", "title"]
    );

    let answer = editor
        .call("session/archive", json!({"sessionId": "a.b"}))
        .await;
    assert_eq!(error(&answer).0, -32601);
    editor.notify("_unknown", json!({}));
    editor.quiet().await;
    assert_eq!(editor.log.last(), Some(&answer));
}

#[tokio::test(start_paused = true)]
async fn an_unknown_protocol_version_gets_ours() {
    for version in [2, 65535] {
        let mut editor = Editor::connect(FakeEngine::new(ROOT));
        let hello = json!({"protocolVersion": version, "clientCapabilities": {}});
        let answer = editor.call("initialize", hello).await;
        assert_eq!(answer["result"]["protocolVersion"], 1);
        let answer = editor.call("session/new", new_session()).await;
        assert!(answer["result"]["sessionId"].is_string(), "{answer}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_new_session_is_a_new_chat() {
    let mut editor = Editor::start(json!({})).await;
    let answer = editor.call("session/new", new_session()).await;
    let result = &answer["result"];
    let chat = editor.engine.chat(0);
    assert_eq!(result["sessionId"], chat.session().to_string());
    assert_eq!(
        result["_meta"]["refact"],
        json!({"chatId": chat.id, "projectId": PROJECT,
            "url": format!("http://127.0.0.1:1/p/{PROJECT}/?chat={}", chat.id)})
    );
    assert_eq!(result["modes"]["currentModeId"], "agent");
    assert_eq!(result["modes"]["availableModes"][1]["id"], "plan");
    let options = result["configOptions"].as_array().unwrap();
    let model = options
        .iter()
        .find(|option| option["id"] == "model")
        .unwrap();
    assert_eq!(model["currentValue"], MODEL);
    assert_eq!(model["category"], "model");

    let after = editor.log.len();
    editor.quiet().await;
    let updates = editor.updates(after);
    assert_eq!(updates[0].1["availableCommands"][0]["name"], "ship");
    assert_eq!(
        updates[0].1["availableCommands"][0]["input"]["hint"],
        "[branch]"
    );
    let created = editor.engine.backend.calls_to(Method::Post, "/chats");
    assert_eq!(created.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_session_in_a_worktree_works_there_or_not_at_all() {
    let open = |root: &str| {
        let engine = FakeEngine::new(ROOT);
        let mut place = workspace(PROJECT, ROOT);
        place.cwd = root.into();
        place.worktree = Some(Worktree {
            id: "w1".into(),
            root: root.into(),
        });
        engine.backend.add_workspace(place);
        engine
    };
    let tree = format!("{ROOT}/.worktrees/w1");
    let mut editor = Editor::start_with(open(&tree), json!({})).await;
    let request = json!({"cwd": tree, "mcpServers": []});
    let answer = editor.call("session/new", request.clone()).await;
    assert!(answer["result"]["sessionId"].is_string(), "{answer}");
    let chat = editor.engine.chat(0);
    let patch = &chat.commands("set_params")[0]["patch"];
    assert_eq!(*patch, json!({"worktree_id": "w1"}));

    // The engine says yes, but the chat works somewhere else.
    let engine = open(&tree);
    engine
        .backend
        .route(Method::Post, COMMANDS, |_| reply(200, json!({})));
    let mut editor = Editor::start_with(engine, json!({})).await;
    let answer = editor.call("session/new", request.clone()).await;
    let (code, message) = error(&answer);
    assert_eq!(code, -32603);
    assert!(message.contains(&tree), "{message}");
    editor.quiet().await;
    assert_eq!(editor.deleted(), 1);

    let engine = open(&tree);
    engine.backend.route(Method::Post, COMMANDS, |_| {
        reply(409, json!({"error": "the worktree is busy"}))
    });
    let mut editor = Editor::start_with(engine, json!({})).await;
    let answer = editor.call("session/new", request).await;
    assert!(
        error(&answer).1.contains("the worktree is busy"),
        "{answer}"
    );
    editor.quiet().await;
    assert_eq!(editor.deleted(), 1);
}

/// The user, or an IDE for them, may open the worktree of an editor's session in Refact.
#[tokio::test(start_paused = true)]
async fn a_session_goes_on_after_its_worktree_became_another_project() {
    let engine = FakeEngine::new(ROOT);
    let tree = "/editor/robin";
    for (project, root) in [("robin", tree), ("other", "/work/other")] {
        engine.backend.add_workspace(workspace(project, root));
    }
    let chat = engine.add_chat("old", history());
    chat.patch(&json!({"worktree": {"id": "adopted-1", "kind": "adopted", "root": tree}}));
    let session = chat.session().to_string();
    let mut editor = Editor::start_with(engine, json!({})).await;
    let at = |cwd: &str| json!({"sessionId": session, "cwd": cwd, "mcpServers": []});
    let answer = editor.call("session/load", at("/work/other")).await;
    let message = error(&answer).1;
    assert!(message.contains("belongs to"), "{message}");
    for method in ["session/load", "session/fork"] {
        let answer = editor.call(method, at(tree)).await;
        assert!(answer["result"].is_object(), "{method}: {answer}");
    }
}

#[tokio::test(start_paused = true)]
async fn without_a_model_the_user_sets_one_up_first() {
    let engine = FakeEngine::new(ROOT);
    let models = Topic::project("catalog.caps");
    let publish = |enabled| crate::backend::Frame::Snapshot(caps(enabled));
    engine.backend.publish(models.clone(), publish(false));
    let mut editor = Editor::start_with(engine, json!({})).await;
    let answer = editor.call("session/new", new_session()).await;
    assert_eq!(error(&answer).0, -32000);
    assert!(editor
        .engine
        .backend
        .calls_to(Method::Post, "/chats")
        .is_empty());

    let setup = json!({"methodId": "refact-setup"});
    let cancelled = editor.request("authenticate", setup.clone());
    editor.quiet().await;
    editor.notify("$/cancel_request", json!({"requestId": cancelled}));
    assert_eq!(error(&editor.response(cancelled).await).0, -32800);

    let waiting = editor.request("authenticate", setup);
    editor.quiet().await;
    assert_eq!(editor.engine.backend.setups_shown(), 2);
    assert!(editor.log.iter().all(|message| message["id"] != waiting));
    editor.engine.backend.publish(models, publish(true));
    assert_eq!(editor.response(waiting).await["result"], json!({}));
    let answer = editor.call("session/new", new_session()).await;
    assert!(answer["result"].is_object(), "{answer}");

    let answer = editor
        .call("authenticate", json!({"methodId": "other"}))
        .await;
    assert_eq!(error(&answer).0, -32602);
}

#[tokio::test(start_paused = true)]
async fn loading_replays_the_chat_before_the_response() {
    let engine = FakeEngine::new(ROOT);
    let chat = engine.add_chat("old", history());
    let mut editor = Editor::start_with(engine, json!({})).await;
    let session = chat.session().to_string();
    let from = editor.log.len();
    let answer = editor.call("session/load", existing(&session)).await;
    assert_eq!(answer["result"]["modes"]["currentModeId"], "agent");
    let before = editor.updates(from);
    let texts: Vec<_> = before
        .iter()
        .map(|(kind, update)| (kind.as_str(), update["content"]["text"].as_str()))
        .take(2)
        .collect();
    assert_eq!(
        texts,
        [
            ("user_message_chunk", Some("Hi")),
            ("agent_message_chunk", Some("Hello")),
        ]
    );

    // Somebody goes on in the web UI.
    let from = editor.log.len();
    chat.add(json!({"message_id": "u2", "role": "user", "content": "And?"}));
    chat.answer("a2", "Well");
    editor.quiet().await;
    assert_eq!(editor.text(from), "Well");

    // Loading it again, with a server this time, repeats the history on the same subscription.
    let from = editor.log.len();
    let mut request = existing(&session);
    request["mcpServers"] = json!([server("docs")]);
    for _ in 0..2 {
        let answer = editor.call("session/load", request.clone()).await;
        assert!(answer["result"].is_object());
    }
    assert_eq!(editor.text(from), "HelloWellHelloWell");
    let backend = &editor.engine.backend;
    assert_eq!(backend.subscribers(&chat.topic()), 1);
    assert_eq!(backend.calls_to(Method::Post, LEASES).len(), 1);
    assert!(backend.calls_to(Method::Post, "/chats").is_empty());
    let engine = editor.leave().await;
    assert_eq!(engine.backend.calls_to(Method::Post, RELEASES).len(), 1);
    assert_eq!(deletions(&engine), 0);
}

#[tokio::test(start_paused = true)]
async fn a_chat_that_works_is_loaded_and_goes_on() {
    let engine = FakeEngine::new(ROOT);
    let chat = engine.add_chat("busy", history());
    chat.run("generating");
    chat.write("a2", "Wor");
    let mut editor = Editor::start_with(engine, json!({})).await;
    editor
        .call("session/load", existing(&chat.session().to_string()))
        .await;
    let from = editor.log.len();
    chat.write("a2", "king");
    editor.quiet().await;
    assert_eq!(editor.text(from), "king");
}

#[tokio::test(start_paused = true)]
async fn resuming_sends_no_history() {
    let engine = FakeEngine::new(ROOT);
    let chat = engine.add_chat("old", history());
    let mut editor = Editor::start_with(engine, json!({})).await;
    let from = editor.log.len();
    let answer = editor
        .call("session/resume", existing(&chat.session().to_string()))
        .await;
    assert!(answer["result"].is_object(), "{answer}");
    editor.quiet().await;
    let kinds: Vec<_> = editor
        .updates(from)
        .into_iter()
        .map(|(kind, _)| kind)
        .collect();
    assert!(
        !kinds.iter().any(|kind| kind.contains("message")),
        "{kinds:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn opening_an_open_session_again_neither_loses_text_nor_blocks_a_cancel() {
    let (mut editor, session, chat) = Editor::with_session().await;
    let prompt = editor.prompt(&session, "Write");
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    let from = editor.log.len();
    chat.write("a1", "Once ");
    editor.quiet().await;

    let released = editor.engine.backend.hold(Method::Post, LEASES);
    let mut request = existing(&session);
    request["mcpServers"] = json!([server("slow")]);
    let resumed = editor.request("session/resume", request);
    editor.quiet().await;
    chat.write("a1", "upon ");
    editor.quiet().await;
    editor.notify("session/cancel", json!({"sessionId": session}));
    editor.quiet().await;
    assert!(!chat.is_open(&id));
    assert!(editor.log.iter().all(|message| message["id"] != resumed));
    released.cancel();
    assert!(editor.response(resumed).await["result"].is_object());
    assert_eq!(
        editor.response(prompt).await["result"]["stopReason"],
        "cancelled"
    );
    assert_eq!(editor.text(from), "Once upon ");
}

/// It keeps the picture of the chat that it had, so it needs what happened meanwhile, and only that.
#[tokio::test(start_paused = true)]
async fn who_does_not_get_an_open_session_again_hears_what_it_missed() {
    for gives_up in [true, false] {
        let (mut editor, session, chat) = Editor::with_session().await;
        let prompt = editor.prompt(&session, "Write");
        let id = editor.sent(&chat, 0).await;
        chat.save(&id);
        chat.write("a1", "Once ");
        editor.quiet().await;

        let released = editor.engine.backend.hold(Method::Post, LEASES);
        let mut request = existing(&session);
        request["mcpServers"] = json!([server("slow")]);
        let loading = editor.request("session/load", request);
        a_moment().await;
        chat.write("a1", "upon ");
        a_moment().await;
        if gives_up {
            editor.notify("$/cancel_request", json!({"requestId": loading}));
        } else {
            chat.close(Closed::Ended("Refact is gone".into()));
        }
        let answer = editor.response(loading).await;
        assert!(answer["error"].is_object(), "{gives_up}: {answer}");
        if gives_up {
            chat.write("a1", "a time");
            chat.answer("a1", "Once upon a time");
            chat.complete(&id);
        }
        released.cancel();
        let ended = editor.response(prompt).await;
        assert_eq!(ended["result"].is_object(), gives_up, "{ended}");
        let whole = if gives_up {
            "Once upon a time"
        } else {
            "Once upon "
        };
        assert_eq!(editor.text(0), whole, "{gives_up}");
        editor.quiet().await;
        assert_eq!(editor.text(0), whole, "{gives_up}: told twice");
    }
}

#[tokio::test(start_paused = true)]
async fn a_server_that_failed_is_told_although_nobody_waits_for_the_session() {
    let (mut editor, session, _) = Editor::with_session().await;
    editor.engine.backend.hold(Method::Post, LEASES);
    let mut request = existing(&session);
    let mut broken = server("broken");
    broken["command"] = json!("/nowhere/to/be/found");
    request["mcpServers"] = json!([server("slow"), broken]);
    let loading = editor.request("session/load", request);
    a_moment().await;
    editor.notify("$/cancel_request", json!({"requestId": loading}));
    assert_eq!(error(&editor.response(loading).await).0, -32800);
    editor.quiet().await;
    let text = editor.text(0);
    assert_eq!(text.matches("MCP server broken").count(), 1, "{text}");
}

#[tokio::test(start_paused = true)]
async fn unknown_sessions_are_errors_and_never_created() {
    let mut editor = Editor::start(json!({})).await;
    let missing = format!("missing.{}", &PROJECT[..16]);
    for id in [missing.as_str(), "not a Refact id"] {
        for (method, more) in [
            ("session/load", existing(id)),
            ("session/resume", existing(id)),
            ("session/fork", existing(id)),
            ("session/set_title", json!({"title": "New"})),
            ("session/set_mode", json!({"modeId": "plan"})),
            (
                "session/set_config_option",
                json!({"configId": "mode", "value": "plan"}),
            ),
            (
                "session/prompt",
                json!({"prompt": [{"type": "text", "text": "Hi"}]}),
            ),
        ] {
            let mut params = more;
            params["sessionId"] = json!(id);
            let answer = editor.call(method, params).await;
            assert_eq!(error(&answer).0, -32002, "{method}: {answer}");
            assert_eq!(answer["error"]["data"]["sessionId"], id, "{method}");
        }
        for method in ["session/close", "session/delete"] {
            let answer = editor.call(method, json!({"sessionId": id})).await;
            assert_eq!(answer["result"], json!({}), "{method}");
        }
        editor.notify("session/cancel", json!({"sessionId": id}));
    }
    let backend = &editor.engine.backend;
    assert!(backend.calls_to(Method::Post, "/chats").is_empty());
    assert!(backend.calls_to(Method::Post, COMMANDS).is_empty());
}

#[tokio::test(start_paused = true)]
async fn what_refact_cannot_do_is_refused() {
    let mut editor = Editor::start(json!({})).await;
    let refused = [
        json!({"cwd": ROOT, "mcpServers": [], "additionalDirectories": ["/other"]}),
        json!({"cwd": ROOT, "mcpServers": [{"type": "sse", "name": "s", "url": "http://127.0.0.1:1", "headers": []}]}),
        json!({"cwd": "relative", "mcpServers": []}),
        json!({"cwd": "/nowhere", "mcpServers": []}),
    ];
    for params in refused {
        let answer = editor.call("session/new", params.clone()).await;
        assert_eq!(error(&answer).0, -32602, "{params}: {answer}");
    }
    assert!(editor
        .engine
        .backend
        .calls_to(Method::Post, "/chats")
        .is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_chat_that_nobody_used_is_deleted() {
    // On close.
    let (mut editor, session, _) = Editor::with_session().await;
    let answer = editor
        .call("session/close", json!({"sessionId": session}))
        .await;
    assert_eq!(answer["result"], json!({}));
    assert_eq!(editor.deleted(), 1);
    let answer = editor.call("session/load", existing(&session)).await;
    assert_eq!(error(&answer).0, -32002);

    // When the editor leaves.
    let (editor, _, _) = Editor::with_session().await;
    assert_eq!(deletions(&editor.leave().await), 1);

    // Not after a message, whether from here or from the web UI.
    let (mut editor, session, chat) = Editor::with_session().await;
    let prompt = editor.prompt(&session, "Hi");
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    chat.complete(&id);
    editor.response(prompt).await;
    assert_eq!(deletions(&editor.leave().await), 0);
    let (editor, session, chat) = Editor::with_session().await;
    chat.add(json!({"message_id": "u1", "role": "user", "content": "From the web"}));
    let engine = editor.leave().await;
    assert_eq!(engine.chat(0).session().to_string(), session);
}

#[tokio::test(start_paused = true)]
async fn a_session_nobody_waits_for_leaves_no_chat() {
    let mut editor = Editor::start(json!({})).await;
    let released = editor.engine.backend.hold(Method::Post, LEASES);
    let mut request = new_session();
    request["mcpServers"] = json!([server("slow")]);
    let id = editor.request("session/new", request);
    editor
        .engine
        .backend
        .wait_for_call(Method::Post, LEASES, 0)
        .await;
    editor.notify("$/cancel_request", json!({"requestId": id}));
    assert_eq!(error(&editor.response(id).await).0, -32800);
    released.cancel();
    editor.quiet().await;
    assert_eq!(editor.deleted(), 1);
}

#[tokio::test(start_paused = true)]
async fn slow_servers_delay_the_first_prompt_and_not_the_session() {
    let mut editor = Editor::start(json!({})).await;
    let backend = editor.engine.backend.clone();
    let started = backend.hold(Method::Post, LEASES);
    let mut request = new_session();
    request["mcpServers"] = json!([server("slow")]);
    request["_meta"] = json!({"mcpStartupAwaitTimeoutMs": 3000});
    let before = tokio::time::Instant::now();
    let answer = editor.call("session/new", request).await;
    let waited = before.elapsed();
    assert!(
        waited >= Duration::from_secs(3) && waited < Duration::from_secs(4),
        "{waited:?}"
    );
    let session = answer["result"]["sessionId"].as_str().unwrap().to_owned();
    let chat = editor.engine.chat(0);

    let prompt = editor.prompt(&session, "Hi");
    editor.quiet().await;
    assert!(chat.commands("user_message").is_empty());
    backend.route(Method::Post, LEASES, |_| {
        reply(201, json!({"lease_id": "l", "token": "t", "expires_in_ms": 45_000, "servers": [
            {"name": "slow", "status": "failed", "code": "connect_timeout", "message": "no answer"}]}))
    });
    let from = editor.log.len();
    started.cancel();
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    chat.complete(&id);
    let answer = editor.response(prompt).await;
    assert_eq!(answer["result"]["stopReason"], "end_turn");
    let text = editor.text(from);
    assert!(
        text.contains("slow") && text.contains("no answer"),
        "{text}"
    );
    assert!(!format!("{:?}", editor.log).contains("secret"));
}

#[tokio::test(start_paused = true)]
async fn sessions_are_listed_named_copied_and_deleted() {
    let engine = FakeEngine::new(ROOT);
    let chat = engine.add_chat("old", history());
    let mut editor = Editor::start_with(engine, json!({})).await;
    let session = chat.session().to_string();
    let answer = editor.call("session/list", json!({"cwd": ROOT})).await;
    let rows = answer["result"]["sessions"].as_array().unwrap().clone();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["sessionId"], session);
    assert_eq!(rows[0]["cwd"], ROOT);
    let answer = editor
        .call("session/list", json!({"cursor": "nonsense"}))
        .await;
    assert_eq!(error(&answer).0, -32602);

    editor.call("session/load", existing(&session)).await;
    let rename = |title: &str| json!({"sessionId": session, "title": title});
    let answer = editor.call("session/set_title", rename("  ")).await;
    assert_eq!(error(&answer).0, -32602);
    let answer = editor.call("session/set_title", rename("A new name")).await;
    assert_eq!(answer["result"]["title"], "A new name");
    let named = |message: &Value| message["params"]["update"]["title"] == "A new name";
    if !editor.log.iter().any(named) {
        editor.until(named).await;
    }

    let answer = editor.call("session/fork", existing(&session)).await;
    let copy = answer["result"]["sessionId"].as_str().unwrap().to_owned();
    assert_ne!(copy, session);
    let copied = editor.engine.chat(1);
    assert_eq!(copied.commands("branch_from_chat").len(), 1);
    editor
        .call("session/close", json!({"sessionId": copy}))
        .await;
    assert_eq!(editor.deleted(), 0);

    let answer = editor
        .call("session/delete", json!({"sessionId": session}))
        .await;
    assert_eq!(answer["result"], json!({}));
    assert_eq!(editor.deleted(), 1);
    let answer = editor.call("session/load", existing(&session)).await;
    assert_eq!(error(&answer).0, -32002);
}

#[tokio::test(start_paused = true)]
async fn options_change_once_the_engine_confirms() {
    let (mut editor, session, chat) = Editor::with_session().await;
    let set = |option: &str, value: &str| json!({"sessionId": session, "configId": option, "value": value});
    let answer = editor
        .call("session/set_config_option", set("model", OTHER_MODEL))
        .await;
    let options = answer["result"]["configOptions"].as_array().unwrap();
    let model = options
        .iter()
        .find(|option| option["id"] == "model")
        .unwrap();
    assert_eq!(model["currentValue"], OTHER_MODEL);
    let answer = editor
        .call("session/set_config_option", set("model", "unknown"))
        .await;
    assert_eq!(error(&answer).0, -32602);

    let from = editor.log.len();
    let mode = json!({"sessionId": session, "modeId": "plan"});
    assert_eq!(
        editor.call("session/set_mode", mode).await["result"],
        json!({})
    );
    editor.quiet().await;
    let updates = editor.updates(from);
    let current = updates
        .iter()
        .find(|(kind, _)| kind == "current_mode_update");
    assert_eq!(current.unwrap().1["currentModeId"], "plan");

    // The user changes it in the web UI.
    let from = editor.log.len();
    chat.event(json!({"type": "thread_updated", "mode": "agent"}));
    editor.quiet().await;
    let updates = editor.updates(from);
    assert!(updates
        .iter()
        .any(|(kind, _)| kind == "config_option_update"));
}

/// Without the check the whole chat would be copied, against what the client asked for.
#[tokio::test(start_paused = true)]
async fn a_copy_up_to_a_cursor_is_refused() {
    let (mut editor, session, _chat) = Editor::with_session().await;
    let mut request = existing(&session);
    request["cursorId"] = json!("c1");
    let answer = editor.call("session/fork", request).await;
    let (code, message) = error(&answer);
    assert_eq!(code, -32602);
    assert!(message.contains("cursorId"), "{message}");
}

fn tree(id: &str) -> String {
    format!("{ROOT}/.worktrees/{id}")
}

/// An editor and the chat "old", which works in the worktree that the patch names, if any.
async fn with_worktrees(patch: &Value) -> Editor {
    let engine = FakeEngine::new(ROOT);
    // The engine attaches a chat for the last one to another folder.
    for (id, root) in [
        ("w1", tree("w1")),
        ("w2", tree("w2")),
        ("elsewhere", "/editor/elsewhere".into()),
    ] {
        let mut place = workspace(PROJECT, ROOT);
        place.cwd = root.clone().into();
        place.worktree = Some(Worktree {
            id: id.into(),
            root: root.into(),
        });
        engine.backend.add_workspace(place);
    }
    let nested = workspace("nested", format!("{ROOT}/nested"));
    engine.backend.add_workspace(nested);
    engine.add_chat("old", history()).patch(patch);
    Editor::start_with(engine, json!({})).await
}

fn old_chat_at(editor: &Editor, cwd: &str) -> Value {
    let session = editor.engine.chat(0).session().to_string();
    json!({"sessionId": session, "cwd": cwd, "mcpServers": []})
}

#[tokio::test(start_paused = true)]
async fn a_chat_that_works_elsewhere_says_so() {
    let (main, w1) = (json!({"worktree": null}), json!({"worktree_id": "w1"}));
    for (works_in, cwd, told) in [
        (&main, ROOT.to_owned(), None),
        (&main, tree("w1"), Some(ROOT.to_owned())),
        (&w1, ROOT.to_owned(), Some(tree("w1"))),
        (&w1, tree("w1"), None),
    ] {
        let mut editor = with_worktrees(works_in).await;
        let request = old_chat_at(&editor, &cwd);
        editor.call("session/resume", request).await;
        editor.quiet().await;
        let text = editor.text(0);
        let is_right = match told {
            Some(root) => text.contains(&format!("This chat works in {root}")),
            None => text.is_empty(),
        };
        assert!(is_right, "{works_in} from {cwd}: {text:?}");
    }
}

/// Like a new session, see `a_session_in_a_worktree_works_there_or_not_at_all`.
#[tokio::test(start_paused = true)]
async fn a_copy_works_where_the_client_does_or_not_at_all() {
    let (main, w1, w2) = (
        json!({"worktree": null}),
        json!({"worktree_id": "w1"}),
        json!({"worktree_id": "w2"}),
    );
    for (source, cwd, moves) in [
        (&main, tree("w1"), vec![w1.clone()]),
        (&w2, tree("w1"), vec![w1.clone()]),
        (&w1, tree("w1"), vec![]),
        (&w1, ROOT.to_owned(), vec![main.clone()]),
        (&main, ROOT.to_owned(), vec![]),
    ] {
        let mut editor = with_worktrees(source).await;
        let request = old_chat_at(&editor, &cwd);
        let answer = editor.call("session/fork", request).await;
        assert!(answer["result"].is_object(), "{answer}");
        editor.quiet().await;
        let commands = editor.engine.chat(1).commands("set_params");
        let patches: Vec<_> = commands.iter().map(|it| it["patch"].clone()).collect();
        assert_eq!(patches, moves, "from {source} to {cwd}");
        assert_eq!(editor.text(0), "", "from {source} to {cwd}");
        let copy = json!({"sessionId": answer["result"]["sessionId"]});
        editor.call("session/close", copy).await;
        editor.quiet().await;
        assert_eq!(editor.deleted(), 0);
    }

    for cwd in ["/editor/elsewhere", &format!("{ROOT}/nested")] {
        let mut editor = with_worktrees(&main).await;
        let request = old_chat_at(&editor, cwd);
        let answer = editor.call("session/fork", request).await;
        assert!(error(&answer).1.contains(cwd), "{answer}");
        editor.quiet().await;
        let sessions = editor.call("session/list", json!({"cwd": ROOT})).await;
        let left = sessions["result"]["sessions"].as_array().map(Vec::len);
        assert_eq!(left, Some(1), "{sessions}");
    }
}
