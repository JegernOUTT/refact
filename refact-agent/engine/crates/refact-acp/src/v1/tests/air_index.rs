//! JetBrains Air's index of sessions.

use super::air::{air, another, of};
use super::*;
use crate::backend::{Backend, EngineCall};
use crate::testing::engine::MODEL;
use crate::testing::{reply, PROJECT};

const RENAME: &str = "_session/rename";
const ARCHIVE: &str = "_session/archive";
const UNARCHIVE: &str = "_session/unarchive";
const BATCH_GET: &str = "_session/batch_get";
const SUBSCRIBE: &str = "_session/list/subscribe";
const UNSUBSCRIBE: &str = "_session/list/unsubscribe";

fn question(id: &str) -> Vec<Value> {
    vec![json!({"message_id": format!("{id}-u1"), "role": "user", "content": "Hi"})]
}

/// Chats `a` to `c`, the last of them in a worktree of its own.
fn some_chats() -> FakeEngine {
    let engine = FakeEngine::new(ROOT);
    for id in ["a", "b", "c"] {
        engine.add_chat(id, question(id));
    }
    let last = engine.chat(2);
    last.patch(&json!({"worktree_id": "one"}));
    last.patch(&json!({"title": "In a worktree"}));
    engine
}

fn id(chat: &str) -> String {
    format!("{chat}.a5ef23b532caf0f6")
}

fn listed(filter: Value) -> Value {
    json!({"cwd": ROOT, "_meta": {"jetbrains": {"air": {"list": filter}}}})
}

fn ids(answer: &Value) -> Vec<&str> {
    let rows = answer["result"]["sessions"].as_array();
    let rows = rows.unwrap_or_else(|| panic!("no rows: {answer}"));
    rows.iter()
        .map(|row| {
            row["sessionId"]
                .as_str()
                .unwrap()
                .split('.')
                .next()
                .unwrap()
        })
        .collect()
}

fn changes(editor: &Editor, from: usize) -> Vec<&Value> {
    let log = editor.log[from..].iter();
    log.filter(|message| message["method"] == "_session/list/changes")
        .map(|message| &message["params"])
        .collect()
}

#[tokio::test(start_paused = true)]
async fn rows_say_more_and_can_be_chosen() {
    let mut editor = Editor::start_with(some_chats(), air()).await;
    let capabilities = of(&editor.log[0]["result"])["capabilities"].to_string();
    for capability in [
        "sessionIndex",
        "sessionBatchGet",
        "sessionArchive",
        "sessionTranscriptText",
    ] {
        assert!(capabilities.contains(capability), "{capabilities}");
    }
    editor.engine.chat(1).run("generating");
    let answer = editor.call("session/list", listed(json!({}))).await;
    let mut found = ids(&answer);
    found.sort_unstable();
    assert_eq!(found, ["a", "b"]);
    let rows = answer["result"]["sessions"].as_array().unwrap();
    let b = rows.iter().find(|row| row["sessionId"] == id("b")).unwrap();
    assert_eq!(
        *of(b),
        json!({"version": 1, "archived": false, "state": "running", "model": MODEL})
    );

    let all = json!({"limit": 50, "includeWorktrees": true, "archived": "unarchived"});
    let answer = editor.call("session/list", listed(all)).await;
    let rows = answer["result"]["sessions"].as_array().unwrap();
    let c = rows.iter().find(|row| row["sessionId"] == id("c")).unwrap();
    assert_eq!(of(c)["agentWorktree"], true);
    assert_eq!(c["cwd"], format!("{ROOT}/.worktrees/one"));

    let page = json!({"limit": 1, "includeWorktrees": true});
    let answer = editor.call("session/list", listed(page)).await;
    assert_eq!(ids(&answer).len(), 1);
    assert!(answer["result"]["nextCursor"].is_string());

    for wrong in [
        json!({"limit": 0}),
        json!({"limit": 1.5}),
        json!({"limit": "9"}),
        json!({"archived": true}),
        json!({"archived": "some"}),
        json!({"includeWorktrees": 1}),
        json!([]),
    ] {
        let answer = editor.call("session/list", listed(wrong.clone())).await;
        assert_eq!(error(&answer).0, -32602, "{wrong}: {answer}");
    }
}

#[tokio::test(start_paused = true)]
async fn known_sessions_are_looked_up_by_id() {
    let mut editor = Editor::start_with(some_chats(), air()).await;
    let asked = |ids: Vec<String>| json!({"sessionIds": ids});
    let ids_asked = asked(vec![id("c"), id("nobody"), "not-ours".into(), id("a")]);
    let answer = editor.call(BATCH_GET, ids_asked).await;
    assert_eq!(ids(&answer), ["c", "a"]);
    let row = &answer["result"]["sessions"][0];
    assert_eq!(row["title"], "In a worktree");
    assert_eq!(of(row)["agentWorktree"], true);
    let answer = editor.call(BATCH_GET, asked(Vec::new())).await;
    assert_eq!(answer["result"], json!({"sessions": []}));
    for wrong in [
        asked(vec![id("a"), id("a")]),
        asked(vec![" ".into()]),
        json!({}),
        json!({"sessionIds": [], "limit": 5}),
    ] {
        let answer = editor.call(BATCH_GET, wrong.clone()).await;
        assert_eq!(error(&answer).0, -32602, "{wrong}: {answer}");
    }
}

fn read(session: &str, cwd: &str, include: &str) -> Value {
    json!({"sessionIds": [session],
        "_meta": {"jetbrains": {"air": {"include": include, "cwd": cwd}}}})
}

#[tokio::test(start_paused = true)]
async fn what_was_said_is_read_without_opening_the_session() {
    let mut editor = Editor::start_with(some_chats(), air()).await;
    editor.engine.chat(0).answer("a1", "Hello");
    let before = editor.engine.backend.calls().len();
    let (revision, text) = ("transcriptRevision", "transcriptTextSnapshot");
    let said = json!([{"role": "user", "text": "Hi"}, {"role": "assistant", "text": "Hello"}]);
    for (include, expected) in [
        (revision, json!({"revision": "v2"})),
        (
            text,
            json!({"revision": "v2", "messages": said, "truncated": false}),
        ),
    ] {
        let answer = editor.call(BATCH_GET, read(&id("a"), ROOT, include)).await;
        assert_eq!(ids(&answer), ["a"]);
        let row = &answer["result"]["sessions"][0];
        assert_eq!(row["cwd"], ROOT);
        assert_eq!(of(row)["archived"], false);
        assert_eq!(of(row)["transcriptTextSnapshot"], expected, "{include}");
    }
    let tree = format!("{ROOT}/.worktrees/one");
    let child = editor.engine.add_chat("child", question("child"));
    child.patch(&json!({"parent_id": "a", "link_type": "subagent"}));
    for (session, cwd, expected) in [
        (id("c"), tree.as_str(), 1),
        (id("c"), ROOT, 0),
        (id("child"), ROOT, 0),
        (id("a"), "/nowhere", 0),
        (id("nobody"), ROOT, 0),
        ("not-ours".into(), ROOT, 0),
    ] {
        for include in [revision, text] {
            let answer = editor.call(BATCH_GET, read(&session, cwd, include)).await;
            assert_eq!(ids(&answer).len(), expected, "{session} in {cwd}: {answer}");
        }
    }
    let calls = editor.engine.backend.calls().split_off(before);
    assert!(calls.iter().all(|call| call.method == Method::Get));

    // Whoever does not ask gets nothing of it.
    let asked = json!({"sessionIds": [id("a")], "_meta": {"jetbrains": {"air": {"version": 1}}}});
    for answer in [
        editor.call(BATCH_GET, asked).await,
        editor.call("session/list", listed(json!({}))).await,
    ] {
        assert!(!answer.to_string().contains("transcript"), "{answer}");
    }
}

#[tokio::test(start_paused = true)]
async fn what_cannot_be_read_of_a_session_is_an_error() {
    let mut editor = Editor::start_with(some_chats(), air()).await;
    let text = "transcriptTextSnapshot";
    let valid = read(&id("a"), ROOT, text);
    let mut wrong = vec![
        read(&id("a"), "relative", text),
        read(&id("a"), ROOT, "transcript"),
    ];
    for (path, value) in [
        ("/sessionIds", json!([])),
        ("/sessionIds", json!([id("a"), id("b")])),
        ("/_meta/jetbrains/air/include", json!([text])),
        ("/_meta/jetbrains/air/include", json!(null)),
        ("/_meta/jetbrains/air/cwd", json!(null)),
    ] {
        let mut request = valid.clone();
        *request.pointer_mut(path).unwrap() = value;
        wrong.push(request);
    }
    for request in wrong {
        let answer = editor.call(BATCH_GET, request.clone()).await;
        assert_eq!(error(&answer).0, -32602, "{request}: {answer}");
    }

    let chat = "/trajectories/a";
    let backend = editor.engine.backend.clone();
    for (status, body, code, reason) in [
        (
            409,
            json!({"code": "transcript_changed"}),
            -32603,
            json!("transcriptChanged"),
        ),
        (500, json!({"error": "disk full"}), -32603, json!(null)),
        // Refact is older than this agent, and sends the whole chat.
        (200, json!({"id": "a", "messages": []}), -32603, json!(null)),
    ] {
        backend.route(Method::Get, chat, move |_| reply(status, body.clone()));
        let answer = editor.call(BATCH_GET, valid.clone()).await;
        assert_eq!(error(&answer).0, code, "{status}: {answer}");
        assert_eq!(
            answer["error"]["data"]["reason"], reason,
            "{status}: {answer}"
        );
    }
    // Deleted between the look at its row and this one.
    backend.route(Method::Get, chat, |_| {
        reply(404, json!({"detail": "not found"}))
    });
    let answer = editor.call(BATCH_GET, valid.clone()).await;
    assert_eq!(answer["result"], json!({"sessions": []}));

    let mut undeclared = air();
    let declared = &mut undeclared["_meta"]["jetbrains"]["air"]["capabilities"];
    declared
        .as_array_mut()
        .unwrap()
        .retain(|name| name != "sessionTranscriptText");
    let mut editor = Editor::start_with(some_chats(), undeclared).await;
    assert!(!editor.log[0].to_string().contains("sessionTranscriptText"));
    let answer = editor.call(BATCH_GET, valid).await;
    let expected = "Declare sessionTranscriptText in initialize first";
    assert_eq!(error(&answer), (-32602, expected), "{answer}");
}

#[tokio::test(start_paused = true)]
async fn archiving_an_open_session_closes_it_first() {
    let (mut editor, session, chat) = Editor::with_session_and(air()).await;
    let prompt = editor.prompt(&session, "Do it");
    let sent = editor.sent(&chat, 0).await;
    chat.save(&sent);
    editor.quiet().await;
    let from = editor.log.len();
    let named = json!({"sessionId": session});
    let answer = editor.call(ARCHIVE, named.clone()).await;
    assert_eq!(answer["result"], json!({}));
    let ended = editor.log[from..].iter().find(|m| m["id"] == prompt);
    assert_eq!(ended.unwrap()["result"]["stopReason"], "cancelled");
    editor.quiet().await;
    // The last that Air hears of the session.
    let updates = editor.updates(from);
    assert_eq!(of(&updates.last().unwrap().1)["archived"], true);

    let again = editor.prompt(&session, "Go on");
    let answer = editor.response(again).await;
    assert_eq!(error(&answer).0, -32002);
    let answer = editor.call("session/list", listed(json!({}))).await;
    assert!(ids(&answer).is_empty());
    let archived = listed(json!({"archived": "archived"}));
    let answer = editor.call("session/list", archived).await;
    assert_eq!(ids(&answer).len(), 1);
    assert_eq!(of(&answer["result"]["sessions"][0])["archived"], true);
    let answer = editor
        .call("session/list", listed(json!({"archived": "all"})))
        .await;
    assert_eq!(ids(&answer).len(), 1);

    // Refact still opens it, and Air hears that it is archived until somebody changes that.
    let from = editor.log.len();
    editor.call("session/load", existing(&session)).await;
    let answer = editor.call(UNARCHIVE, named.clone()).await;
    assert_eq!(answer["result"], json!({}));
    editor.quiet().await;
    let updates = editor.updates(from).into_iter();
    let told = updates.filter_map(|(_, update)| of(&update).get("archived").cloned());
    assert_eq!(told.last(), Some(json!(false)));
    let answer = editor.call(UNARCHIVE, named).await;
    assert_eq!(answer["result"], json!({}));
}

/// Somebody archives the chat in Refact while it is open here.
#[tokio::test(start_paused = true)]
async fn an_open_session_hears_that_it_was_archived() {
    let (mut editor, session, chat) = Editor::with_session_and(air()).await;
    chat.add(question("x").remove(0));
    editor.quiet().await;
    let from = editor.log.len();
    let path = format!("/trajectories/{}/archive", chat.id);
    let archive = EngineCall::post(path, json!({"archived": true}));
    let backend = editor.engine.backend.clone();
    backend.call(PROJECT, archive).await.unwrap();
    editor.quiet().await;
    let updates = editor.updates(from);
    assert_eq!(updates.len(), 1, "{updates:?}");
    assert_eq!(of(&updates[0].1)["archived"], true);
    // It stays open.
    let prompt = editor.prompt(&session, "Go on");
    let sent = editor.sent(&chat, 0).await;
    chat.save(&sent);
    chat.complete(&sent);
    let answer = editor.response(prompt).await;
    assert_eq!(answer["result"]["stopReason"], "end_turn");
}

#[tokio::test(start_paused = true)]
async fn unknown_sessions_and_blank_titles_are_errors() {
    let mut editor = Editor::start_with(some_chats(), air()).await;
    let named = |id: &str, title: &str| json!({"sessionId": id, "title": title});
    let answer = editor.call(RENAME, named(&id("a"), "Better")).await;
    assert_eq!(answer["result"], json!({}));
    let answer = editor
        .call(BATCH_GET, json!({"sessionIds": [id("a")]}))
        .await;
    assert_eq!(answer["result"]["sessions"][0]["title"], "Better");
    let answer = editor.call(RENAME, named(&id("a"), " ")).await;
    assert_eq!(error(&answer).0, -32602);
    for method in [RENAME, ARCHIVE, UNARCHIVE] {
        for unknown in [id("nobody"), "not-ours".into()] {
            let answer = editor.call(method, named(&unknown, "x")).await;
            assert_eq!(error(&answer).0, -32002, "{method} {unknown}: {answer}");
            assert_eq!(answer["error"]["data"]["sessionId"], unknown);
        }
        let answer = editor.call(method, json!({})).await;
        assert_eq!(error(&answer).0, -32602, "{method}: {answer}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_followed_list_tells_what_changes() {
    let mut editor = Editor::start_with(some_chats(), air()).await;
    let answer = editor.call(SUBSCRIBE, json!({"cwd": ROOT})).await;
    let subscription = answer["result"]["subscriptionId"].clone();
    assert!(subscription.is_string(), "{answer}");
    // What is known already is no change.
    let from = editor.log.len();
    editor.quiet().await;
    assert_eq!(changes(&editor, from), [&json!({}); 0]);

    let chat = editor.engine.chat(0);
    chat.run("generating");
    editor.quiet().await;
    let told = changes(&editor, from);
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0]["subscriptionId"], subscription);
    assert_eq!(told[0]["removed"], json!([]));
    let row = &told[0]["sessions"][0];
    assert_eq!(row["sessionId"], id("a"));
    assert_eq!(row["cwd"], ROOT);
    assert_eq!(of(row)["state"], "running");

    let from = editor.log.len();
    editor
        .call("session/delete", json!({"sessionId": id("b")}))
        .await;
    editor.quiet().await;
    let told = changes(&editor, from);
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0]["removed"], json!([id("b")]));
    assert_eq!(told[0]["sessions"], json!([]));

    let from = editor.log.len();
    let end = json!({"subscriptionId": subscription});
    for _ in 0..2 {
        let answer = editor.call(UNSUBSCRIBE, end.clone()).await;
        assert_eq!(answer["result"], json!({}));
    }
    chat.run("idle");
    editor.quiet().await;
    assert!(changes(&editor, from).is_empty());

    for wrong in [json!({}), json!({"cwd": "demo"}), json!({"cwd": 5})] {
        let answer = editor.call(SUBSCRIBE, wrong.clone()).await;
        assert_eq!(error(&answer).0, -32602, "{wrong}: {answer}");
    }
    for _ in 0..128 {
        let answer = editor.call(SUBSCRIBE, json!({"cwd": ROOT})).await;
        assert!(answer["result"].is_object(), "{answer}");
    }
    let answer = editor.call(SUBSCRIBE, json!({"cwd": ROOT})).await;
    let (code, reason) = (error(&answer).0, &answer["error"]["data"]["reason"]);
    assert_eq!((code, reason), (-32602, &json!("too_many_subscriptions")));
}

/// Air compares the directory of a row with its own name of the project.
#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn rows_name_the_directory_as_air_does() {
    let project = super::shown::LinkedProject::new();
    let engine = FakeEngine::new(&project.real);
    engine.add_chat("a", question("a"));
    let mut editor = Editor::start_with(engine, air()).await;
    let given = json!({"cwd": project.given});
    let answer = editor.call("session/list", given.clone()).await;
    assert_eq!(answer["result"]["sessions"][0]["cwd"], given["cwd"]);
    editor.call(SUBSCRIBE, given.clone()).await;
    editor.quiet().await;
    editor.engine.chat(0).run("generating");
    editor.quiet().await;
    let told = changes(&editor, 0);
    assert_eq!(told[0]["sessions"][0]["cwd"], given["cwd"]);
}

/// Air follows the list as soon as it starts, before Refact has ever seen the project.
#[tokio::test(start_paused = true)]
async fn a_new_project_is_followed_from_its_first_session_on() {
    let place = std::env::temp_dir();
    let engine = FakeEngine::new(ROOT);
    engine.backend.open_any_directory();
    let mut editor = Editor::start_with(engine, air()).await;
    let answer = editor.call(SUBSCRIBE, json!({"cwd": place})).await;
    assert!(answer["result"].is_object(), "{answer}");
    editor.quiet().await;
    let answer = editor
        .call("session/new", json!({"cwd": place, "mcpServers": []}))
        .await;
    let session = answer["result"]["sessionId"].as_str().unwrap().to_owned();
    editor.quiet().await;
    assert!(changes(&editor, 0).is_empty());

    editor.prompt(&session, "Hi");
    let chat = editor.engine.chat(0);
    let sent = editor.sent(&chat, 0).await;
    chat.save(&sent);
    editor.quiet().await;
    let told = changes(&editor, 0);
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0]["sessions"][0]["sessionId"], session);
}

/// An Air from before the index.
fn older_air() -> Value {
    let mut older = air();
    older["_meta"]["jetbrains"]["air"]["capabilities"] = json!(["diffPatch"]);
    older
}

#[tokio::test(start_paused = true)]
async fn nobody_else_has_the_index() {
    for capabilities in [another(), older_air()] {
        let mut editor = Editor::start_with(some_chats(), capabilities).await;
        assert!(!editor.log[0].to_string().contains("sessionIndex"));
        let answer = editor
            .call("session/list", listed(json!({"limit": 0})))
            .await;
        assert_eq!(ids(&answer).len(), 2);
        assert!(!answer.to_string().contains("_meta"), "{answer}");
        for method in [
            RENAME,
            ARCHIVE,
            UNARCHIVE,
            BATCH_GET,
            SUBSCRIBE,
            UNSUBSCRIBE,
        ] {
            let params = json!({"sessionId": id("a"), "title": "x", "sessionIds": [], "cwd": ROOT,
                "subscriptionId": "x"});
            let answer = editor.call(method, params).await;
            assert_eq!(error(&answer).0, -32601, "{method}: {answer}");
        }
    }
}

/// It sends this for "Done" and can open the session again. The contract has it archived.
#[tokio::test(start_paused = true)]
async fn an_air_without_the_index_archives_what_it_deletes() {
    let named = |session: &str| json!({"sessionId": session});
    let mut editor = Editor::start_with(some_chats(), older_air()).await;
    editor.call("session/load", existing(&id("a"))).await;
    let from = editor.log.len();
    // The second time it is archived already. The others do not exist.
    for session in [id("a"), id("a"), id("nobody"), "not-ours".into()] {
        let answer = editor.call("session/delete", named(&session)).await;
        assert_eq!(answer["result"], json!({}), "{session}: {answer}");
    }
    assert_eq!(editor.deleted(), 0, "the chat is gone for good");
    let told = json!(editor.log[from..]).to_string();
    assert!(!told.contains("archived"), "it knows no archive: {told}");
    let answer = editor.call("session/list", json!({"cwd": ROOT})).await;
    assert_eq!(ids(&answer), ["b"]);
    let answer = editor.call("session/load", existing(&id("a"))).await;
    assert!(answer["result"].is_object(), "{answer}");

    // Nobody used it, so there is nothing to open again.
    let answer = editor.call("session/new", new_session()).await;
    let unused = answer["result"]["sessionId"].as_str().unwrap();
    let answer = editor.call("session/delete", named(unused)).await;
    assert_eq!(answer["result"], json!({}));
    assert_eq!(editor.deleted(), 1);

    let refused = |_: &EngineCall| reply(500, json!({"error": "disk full"}));
    let backend = editor.engine.backend.clone();
    backend.route(Method::Post, "/trajectories/*/archive", refused);
    let answer = editor.call("session/delete", named(&id("b"))).await;
    assert_eq!(error(&answer).0, -32603, "{answer}");
}

#[tokio::test(start_paused = true)]
async fn an_air_with_the_index_deletes_for_good() {
    let named = |session: &str| json!({"sessionId": session});
    let mut editor = Editor::start_with(some_chats(), air()).await;
    let answer = editor.call("session/delete", named(&id("a"))).await;
    assert_eq!(answer["result"], json!({}), "{answer}");
    // Deleted already, it is as unknown as the others.
    for unknown in [id("a"), id("nobody"), "not-ours".into()] {
        let answer = editor.call("session/delete", named(&unknown)).await;
        assert_eq!(error(&answer).0, -32002, "{unknown}: {answer}");
        assert_eq!(answer["error"]["data"]["sessionId"], unknown);
    }
    // Nobody used it, so it goes when it closes.
    let answer = editor.call("session/new", new_session()).await;
    let unused = answer["result"]["sessionId"].as_str().unwrap();
    let answer = editor.call("session/delete", named(unused)).await;
    assert_eq!(answer["result"], json!({}), "{answer}");
    let archive = "/trajectories/*/archive";
    let archived = editor.engine.backend.calls_to(Method::Post, archive);
    assert_eq!(archived, []);
    let all = listed(json!({"archived": "all"}));
    let answer = editor.call("session/list", all).await;
    assert_eq!(ids(&answer), ["b"]);
}
