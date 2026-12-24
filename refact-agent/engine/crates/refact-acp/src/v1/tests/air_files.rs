//! The report of changed files that JetBrains Air asks for with a prompt.

use super::air::{air, another, of};
use super::*;
use crate::backend::Worktree;
use crate::testing::engine::assignment;
use crate::testing::{workspace, PROJECT};

fn asking(session: &str, id: &str) -> Value {
    json!({"sessionId": session, "prompt": [{"type": "text", "text": "Do it"}],
        "_meta": {"jetbrains": {"air": {"agentFileChangeReportRequest":
            {"version": 1, "requestId": id}}}}})
}

fn edit(chat: &FakeChat, call: &str, path: &str) {
    let arguments = json!({"path": path, "old_str": "a", "replacement": "b"});
    let message = format!("{call}-message");
    chat.call_tools(&message, &[(call, "update_textdoc", arguments)]);
    let chunk = json!([{"file_name": path, "file_action": "edit", "line1": 1, "line2": 2,
        "lines_remove": "a\n", "lines_add": "b\n"}]);
    chat.add(
        json!({"message_id": format!("{call}-result"), "role": "diff",
        "tool_call_id": call, "content": chunk.to_string()}),
    );
}

/// The reports since `from`, with whether the answer to `prompt` came after each.
fn reports(editor: &Editor, from: usize, prompt: u64) -> Vec<(Value, bool)> {
    let answered = |message: &Value| message["id"] == prompt && message.get("method").is_none();
    let log = &editor.log[from..];
    let answer = log.iter().position(answered);
    log.iter()
        .enumerate()
        .filter_map(|(at, message)| {
            let report = of(&message["params"]["update"]).get("agentFileChangeReport")?;
            Some((report.clone(), answer.is_none_or(|answer| at < answer)))
        })
        .collect()
}

/// Its list of changes and **Undo** take in all that Git sees.
#[tokio::test(start_paused = true)]
async fn only_in_air_refact_hides_its_records_from_git() {
    for (capabilities, hidden) in [(air(), vec![PathBuf::from(ROOT)]), (another(), vec![])] {
        let (editor, _, _) = Editor::with_session_and(capabilities).await;
        assert_eq!(editor.engine.backend.hidden_records(), hidden);
    }
}

/// A chat keeps its records in the project, wherever it works.
#[tokio::test(start_paused = true)]
async fn nothing_is_written_into_a_worktree() {
    let engine = FakeEngine::new(ROOT);
    let tree = PathBuf::from(format!("{ROOT}/.worktrees/w1"));
    let mut place = workspace(PROJECT, ROOT);
    place.cwd = tree.join("src");
    place.worktree = Some(Worktree {
        id: "w1".into(),
        root: tree,
    });
    let request = json!({"cwd": place.cwd, "mcpServers": []});
    engine.backend.add_workspace(place);
    let mut editor = Editor::start_with(engine, air()).await;
    let answer = editor.call("session/new", request).await;
    assert!(answer["result"]["sessionId"].is_string(), "{answer}");
    let hidden = editor.engine.backend.hidden_records();
    assert_eq!(hidden, [PathBuf::from(ROOT)]);
}

#[tokio::test(start_paused = true)]
async fn a_prompt_reports_the_files_it_changed_before_it_ends() {
    let (mut editor, session, chat) = Editor::with_session_and(air()).await;
    let capabilities = of(&editor.log[0]["result"])["capabilities"].to_string();
    assert!(capabilities.contains("agentFileChangeReport"));
    // Work from before the prompt is not its own.
    edit(&chat, "t0", "/work/demo/earlier.rs");
    let prompt = editor.request("session/prompt", asking(&session, "r-1"));
    let sent = editor.sent(&chat, 0).await;
    chat.save(&sent);
    edit(&chat, "t1", "/work/demo/src/../b.rs");
    edit(&chat, "t2", "/work/demo/a.rs");
    edit(&chat, "t3", "/etc/hosts");
    chat.answer("a1", "Done");
    chat.complete(&sent);
    editor.response(prompt).await;
    editor.quiet().await;
    let told = reports(&editor, 0, prompt);
    assert_eq!(told.len(), 1, "{told:?}");
    let (mut report, before_the_answer) = told[0].clone();
    assert!(before_the_answer);
    let doubt = report.as_object_mut().unwrap().remove("uncertainty");
    assert!(doubt.unwrap().as_str().unwrap().contains("Shell"));
    // The file outside of the directory is why something is missing.
    assert_eq!(
        report,
        json!({"version": 1, "requestId": "r-1", "status": "reported",
            "paths": ["/work/demo/a.rs", "/work/demo/b.rs"], "declaredComplete": false,
            "truncated": true})
    );
}

#[tokio::test(start_paused = true)]
async fn refacts_records_are_not_among_the_files_that_a_script_wrote() {
    let (mut editor, session, chat) = Editor::with_session_and(air()).await;
    let prompt = editor.request("session/prompt", asking(&session, "r-1"));
    let sent = editor.sent(&chat, 0).await;
    chat.save(&sent);
    chat.call_tools("a1", &[("t1", "python", json!({"code": "main()"}))]);
    let artifact = "/work/demo/.refact/trajectories/c1/python/artifacts/plan.md";
    let written = ["/work/demo/a.rs", artifact]
        .map(|path| json!({"path": path, "bytes": 1, "diffs": [], "note": null}));
    chat.add(
        json!({"message_id": "r1", "role": "tool", "tool_call_id": "t1", "content": "null",
        "python": {"schema": 1, "run_id": "r", "status": "completed", "calls": [],
            "files_written": written}}),
    );
    chat.complete(&sent);
    editor.response(prompt).await;
    let told = reports(&editor, 0, prompt);
    assert_eq!(told[0].0["paths"], json!(["/work/demo/a.rs"]));
    assert_eq!(told[0].0["truncated"], false);
}

#[tokio::test(start_paused = true)]
async fn files_that_a_child_agent_changed_belong_to_the_prompt() {
    let engine = FakeEngine::new(ROOT);
    let task = assignment("u1", "Edit");
    let child = engine.add_chat("child", vec![task.clone()]);
    let earlier = engine.add_chat("earlier", vec![task]);
    child.run("generating");
    earlier.run("generating");
    let mut editor = Editor::start_with(engine, air()).await;
    let answer = editor.call("session/new", new_session()).await;
    let session = answer["result"]["sessionId"].as_str().unwrap().to_owned();
    let chat = editor.engine.chat(2);
    let agent = |id: &str, call: &str, status: &str, seq: u64| {
        json!({"agentId": format!("bg-{id}"), "parentChatId": chat.id, "childChatId": id,
            "kind": "subagent", "status": status, "title": "Edit", "changeSeq": seq,
            // What Git calls dirty in the end can be the work of anybody.
            "editedFiles": ["by-somebody.rs"], "parentToolCallId": call})
    };
    chat.call_tools("a0", &[("t0", "subagent", json!({"task": "Edit"}))]);
    chat.set_agents(vec![agent("earlier", "t0", "running", 1)]);
    editor.quiet().await;
    edit(&earlier, "e1", "/work/demo/earlier.rs");

    let prompt = editor.request("session/prompt", asking(&session, "r-1"));
    let sent = editor.sent(&chat, 0).await;
    chat.save(&sent);
    chat.call_tools("a1", &[("t1", "subagent", json!({"task": "Edit"}))]);
    let both = |status: &str, seq| {
        vec![
            agent("earlier", "t0", "running", 1),
            agent("child", "t1", status, seq),
        ]
    };
    chat.set_agents(both("running", 2));
    editor.quiet().await;
    edit(&child, "c1", "/work/demo/by-child.rs");
    child.run("completed");
    chat.set_agents(both("completed", 3));
    chat.complete(&sent);
    editor.response(prompt).await;
    let told = reports(&editor, 0, prompt);
    assert_eq!(told[0].0["paths"], json!(["/work/demo/by-child.rs"]));
    assert_eq!(told[0].0["truncated"], false);
}

#[tokio::test(start_paused = true)]
async fn a_prompt_that_did_not_end_well_has_no_report() {
    let (mut editor, session, chat) = Editor::with_session_and(air()).await;
    for (outcome, reason) in [
        (
            json!({"kind": "failed", "message": "Out of credits"}),
            "providerError",
        ),
        (json!({"kind": "cancelled"}), "cancelled"),
    ] {
        let from = editor.log.len();
        let prompts = chat.commands("user_message").len();
        let prompt = editor.request("session/prompt", asking(&session, reason));
        let sent = editor.sent(&chat, prompts).await;
        chat.save(&sent);
        edit(&chat, reason, "/work/demo/a.rs");
        chat.finish(&sent, outcome);
        editor.response(prompt).await;
        let told = reports(&editor, from, prompt);
        let expected = json!({"version": 1, "requestId": reason, "status": "unavailable",
            "reason": reason});
        assert_eq!(told, [(expected, true)]);
    }
    editor.engine.backend.route(Method::Post, COMMANDS, |_| {
        Err(crate::backend::BackendError::NotSent(
            "Not reachable".into(),
        ))
    });
    let from = editor.log.len();
    let prompt = editor.request("session/prompt", asking(&session, "r"));
    editor.response(prompt).await;
    let told = reports(&editor, from, prompt);
    assert_eq!(told[0].0["reason"], "notReported");
}

#[tokio::test(start_paused = true)]
async fn nobody_gets_a_report_without_asking() {
    let mut older = air();
    older["_meta"]["jetbrains"]["air"]["capabilities"] = json!(["diffPatch"]);
    let plain = |session: &str| {
        let mut request = asking(session, "r");
        request["_meta"] = Value::Null;
        request
    };
    let odd = |session: &str| asking(session, "not an id");
    let good = |session: &str| asking(session, "r");
    let cases: [(Value, &dyn Fn(&str) -> Value); 4] = [
        (air(), &plain),
        (air(), &odd),
        (another(), &good),
        (older, &good),
    ];
    for (capabilities, request) in cases {
        let (mut editor, session, chat) = Editor::with_session_and(capabilities).await;
        let prompt = editor.request("session/prompt", request(&session));
        let sent = editor.sent(&chat, 0).await;
        chat.save(&sent);
        edit(&chat, "t1", "/work/demo/a.rs");
        chat.complete(&sent);
        let answer = editor.response(prompt).await;
        assert_eq!(answer["result"]["stopReason"], "end_turn");
        assert_eq!(reports(&editor, 0, prompt), []);
    }
}
