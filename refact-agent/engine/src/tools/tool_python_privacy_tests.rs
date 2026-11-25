use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use refact_chat_api::{
    ChatEvent, EventEnvelope, PythonApprovalDecisionKind as Decision, PythonApprovalRequest,
    PythonRunUpdate,
};
use serde_json::{json, Value};
use tokio::sync::{broadcast, Mutex};
use tokio::task::JoinHandle;

use super::tests::fixture;
use super::{native_platform, python_path, ToolPython};
use crate::app_state::AppState;
use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::{ChatMessage, ContextEnum};
use crate::chat::types::ChatSession;
use crate::python_tool::workspace::PythonWorkspace;
use crate::tools::file_edit::tool_update_textdoc::ToolUpdateTextDoc;
use crate::tools::tools_description::Tool;
use crate::worktrees::{scope::ExecutionScope, types::WorktreeMeta};

const CHAT: &str = "python-test";
const BUDGET: Duration = Duration::from_secs(30);
const TIGHTEN: &str = "await engine('privacy.tighten', block=['guarded.txt'])";
const BARRIER: &str = r#"try:
    await engine('tools.set_enabled', tool='cat', enabled=False)
    assert False, 'the barrier request should be denied'
except PermissionError as e:
    assert 'rejected by the user' in str(e), str(e)"#;

type Context = Arc<Mutex<AtCommandsContext>>;
type Events = broadcast::Receiver<Arc<String>>;

#[tokio::test]
async fn failed_revocation_stops_the_script_without_resuming_its_next_write() {
    use refact_python_kernel::write_revocation::WriteRevocation;
    let (dir, app, ccx) = fixture().await;
    let mut events = writable_session(&app, CHAT).await;
    let path = dir.path().join("project/guarded.txt");
    let code = format!(
        "Path('guarded.txt').write_text('before')\n{TIGHTEN}\nPath('guarded.txt').write_text('after')"
    );
    let mut task = tokio::spawn(
        crate::privacy::PYTHON_REVOCATION_MARKER_FACTORY
            .scope(WriteRevocation::new_read_only_for_test, async move {
                run(ccx, "failed-revocation", &code).await
            }),
    );
    let request = approval(
        &mut events,
        &mut task,
        "failed-revocation",
        "privacy.tighten",
    )
    .await;
    assert_eq!(fs::read_to_string(&path).unwrap(), "before");
    decide(&app, CHAT, &request, Decision::AllowOnce).await;
    let message = task.await.unwrap();
    assert_denied(
        &message,
        "privacy policy changed during this run and revocation could not be delivered",
    );
    assert_eq!(message.extra["python"]["status"], "cancelled");
    assert_eq!(fs::read_to_string(path).unwrap(), "before");
}

#[tokio::test]
async fn marker_preparation_failure_reports_authorization_and_keeps_artifacts_writable() {
    let (dir, app, ccx) = fixture().await;
    writable_session(&app, CHAT).await;
    let path = dir.path().join("project/guarded.txt");
    fs::write(&path, "before").unwrap();
    let message = crate::privacy::PYTHON_REVOCATION_MARKER_FACTORY.scope(
        |_| Err(std::io::Error::other("injected marker preparation error")),
        run(ccx, "missing-authorization", "Path(ARTIFACTS_DIR + '/ok.txt').write_text('ok')\nPath('guarded.txt').write_text('after')"),
    ).await;
    assert_denied(
        &message,
        "could not prepare the direct-write privacy authorization",
    );
    assert_eq!(fs::read_to_string(path).unwrap(), "before");
    let ws = PythonWorkspace::for_chat(&app, CHAT).await.unwrap();
    assert_eq!(
        fs::read_to_string(ws.artifacts_dir().join("ok.txt")).unwrap(),
        "ok"
    );
}

#[tokio::test]
async fn grep_completes_while_the_event_driven_privacy_reload_owns_the_lock() {
    use crate::python_tool::workspace::{arm_blocking_pause, arm_pause};
    use tokio_util::task::AbortOnDropHandle;

    let (dir, app, ccx) = fixture().await;
    let mut events = writable_session(&app, CHAT).await;
    let root = dunce::canonicalize(dir.path().join("project")).unwrap();
    let file = root.join("notes.txt");
    let ws = PythonWorkspace::for_chat(&app, CHAT).await.unwrap();
    fs::write(&file, "needle in notes\n").unwrap();
    fs::write(
        root.join(".refact/coordination.yaml"),
        "python_max_run_ms: 60000\n",
    )
    .unwrap();
    let mut writer = AbortOnDropHandle::new(tokio::spawn(run(
        ccx,
        "grep-during-privacy-reload",
        "show('waiting')\nwhile not Path(ARTIFACTS_DIR + '/continue').exists(): pass\ngrep('needle', 'notes.txt')",
    )));
    tokio::time::timeout(Duration::from_secs(12), async {
        let ready = next_event(&mut events, |event| match event {
            ChatEvent::PythonRunUpdate {
                update: PythonRunUpdate::Display {
                    display,
                },
                ..
            } => display.text,
            _ => None,
        })
        .await;
        assert_eq!(ready, "waiting");
        let reload = arm_pause(&app.gcx.config_dir, "privacy_reload_locked");
        fs::write(app.gcx.config_dir.join("privacy.yaml"), "privacy_rules: {}\n").unwrap();
        reload.reached().await;
        assert!(app.gcx.privacy_policy_io.try_lock().is_err());

        let listing = arm_blocking_pause(&file, "grep_listing");
        fs::write(ws.artifacts_dir().join("continue"), "go").unwrap();
        let listing = tokio::task::spawn_blocking(move || {
            listing.reached();
            listing
        })
        .await
        .unwrap();
        assert!(app.gcx.privacy_policy_io.try_lock().is_err());
        reload.release();
        listing.release();
        let message = (&mut writer).await.unwrap();
        assert!(result(&app, &message).await
            .as_str()
            .unwrap()
            .contains("needle in notes"));
    })
    .await
    .expect("grep did not complete after releasing the privacy reload and listing barriers");
}

#[tokio::test]
async fn active_writable_run_reloads_on_disk_privacy_before_its_next_edit() {
    let (dir, app, ccx) = fixture().await;
    let mut events = writable_session(&app, CHAT).await;
    fs::write(app.gcx.config_dir.join("builtin_tools.yaml"), "tools: {}\n").unwrap();
    let path = dir.path().join("project/guarded.txt");
    let code = format!(
        "Path('guarded.txt').write_text('before')\n{BARRIER}\nPath('guarded.txt').write_text('after')"
    );
    let writer = ccx.clone();
    let mut task = tokio::spawn(async move { run(writer, "disk-privacy", &code).await });
    let request = approval(&mut events, &mut task, "disk-privacy", "tools.set_enabled").await;
    assert_eq!(fs::read_to_string(&path).unwrap(), "before");
    fs::write(
        app.gcx.config_dir.join("privacy.yaml"),
        "privacy_rules:\n  blocked: [guarded.txt]\n",
    )
    .unwrap();
    tokio::time::timeout(BUDGET, async {
        while !app
            .gcx
            .privacy_policy_load
            .read()
            .unwrap()
            .policy
            .blocked
            .iter()
            .any(|pattern| pattern == "guarded.txt")
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the active run did not reload privacy from disk");
    decide(&app, CHAT, &request, Decision::Deny).await;
    let message = task.await.unwrap();
    assert_denied(&message, "privacy policy changed during this run");
    let native_error = ToolUpdateTextDoc {
        config_path: String::new(),
    }
    .tool_execute(
        ccx,
        &"native-after-disk-privacy".into(),
        &HashMap::from([
            ("path".into(), json!(path)),
            ("old_str".into(), json!("before")),
            ("replacement".into(), json!("native edit")),
        ]),
    )
    .await
    .unwrap_err();
    assert!(
        native_error.contains("blocked by privacy"),
        "{native_error}"
    );
    assert_eq!(fs::read_to_string(path).unwrap(), "before");
}

async fn writable_session(app: &AppState, chat: &str) -> Events {
    let session = app.chat.sessions.read().await[chat].clone();
    let mut session = session.lock().await;
    session.thread.mode = "agent".into();
    session.thread.auto_approve_editing_tools = true;
    let command = crate::chat::queued_user_message("typed", json!({"content": "test fixture"}));
    crate::chat::queue::latch_turn_origin(&mut session, &command);
    session.event_tx.subscribe()
}

async fn run_raw(ccx: Context, id: &str, code: &str) -> Result<ChatMessage, String> {
    let (_, messages) = tokio::time::timeout(
        BUDGET,
        ToolPython::default().tool_execute(
            ccx,
            &id.to_string(),
            &HashMap::from([("code".into(), json!(code))]),
        ),
    )
    .await
    .expect("Python run timed out")?;
    match messages.into_iter().next().unwrap() {
        ContextEnum::ChatMessage(message) => Ok(message),
        _ => panic!("expected Python's tool message"),
    }
}

async fn run(ccx: Context, id: &str, code: &str) -> ChatMessage {
    run_raw(ccx, id, code).await.unwrap()
}

async fn next_event<T>(events: &mut Events, filter: impl Fn(ChatEvent) -> Option<T>) -> T {
    tokio::time::timeout(BUDGET, async {
        loop {
            let event: EventEnvelope =
                serde_json::from_str(events.recv().await.unwrap().as_str()).unwrap();
            if let Some(wanted) = filter(event.event) {
                return wanted;
            }
        }
    })
    .await
    .expect("expected Python event was not delivered")
}

async fn approval(
    events: &mut Events,
    task: &mut JoinHandle<impl std::fmt::Debug>,
    id: &str,
    function: &str,
) -> PythonApprovalRequest {
    let request = tokio::select! {
        event = next_event(events, |event| match event {
            ChatEvent::PythonApprovalRequested { request } => Some(request),
            _ => None,
        }) => event,
        ended = task => panic!("Python run ended before {function} asked: {ended:?}"),
    };
    assert_eq!(request.tool_call_id, id);
    assert!(request.needs_person, "{request:?}");
    assert_eq!(request.engine.as_ref().unwrap().function, function);
    request
}

async fn decide(app: &AppState, chat: &str, request: &PythonApprovalRequest, decision: Decision) {
    app.python_tool
        .approvals
        .decide(app, chat, &request.request_id, decision)
        .await
        .unwrap();
}

async fn result(app: &AppState, message: &ChatMessage) -> Value {
    assert_eq!(message.tool_failed, Some(false), "{message:?}");
    let python = &message.extra["python"];
    assert_eq!(python["status"], "completed", "{python}");
    let result_path = Path::new(python["run_dir"].as_str().unwrap()).join("result.json");
    crate::python_tool::workspace::await_run_output(&app.python_tool.registry, &result_path)
        .await
        .unwrap();
    serde_json::from_slice(&fs::read(result_path).unwrap()).unwrap()
}

fn assert_denied(message: &ChatMessage, reason: &str) {
    let python = &message.extra["python"];
    assert_eq!(message.tool_failed, Some(true), "{python}");
    assert_eq!(python["error"]["type"], "PermissionError", "{python}");
    assert!(
        python["error"]["message"]
            .as_str()
            .unwrap()
            .contains(reason),
        "{python}"
    );
}

#[tokio::test]
async fn approved_privacy_tightening_denies_the_next_direct_write_and_native_update() {
    let (dir, app, ccx) = fixture().await;
    let mut events = writable_session(&app, CHAT).await;
    let path = dir.path().join("project/guarded.txt");
    fs::write(&path, "original\n").unwrap();
    let code = format!(
        "Path('guarded.txt').write_text('before tightening')\n\
         change = {TIGHTEN}\nassert change['ok'] and change['data']['effective_reloaded'], change\n\
         Path('guarded.txt').write_text('direct edit')"
    );
    let context = ccx.clone();
    let mut task = tokio::spawn(async move { run(context, "same-run", &code).await });
    let request = approval(&mut events, &mut task, "same-run", "privacy.tighten").await;
    assert_eq!(fs::read_to_string(&path).unwrap(), "before tightening");
    decide(&app, CHAT, &request, Decision::AllowOnce).await;
    let message = task.await.unwrap();
    assert_denied(&message, "privacy policy changed during this run");
    let python = &message.extra["python"];
    assert_eq!(python["run_id"], request.run_id);
    assert_eq!(python["calls"][0]["status"], "ok", "{python}");
    assert_eq!(
        python["files_written"][0]["bytes"],
        "before tightening".len(),
        "{python}"
    );

    let native_error = ToolUpdateTextDoc {
        config_path: String::new(),
    }
    .tool_execute(
        ccx,
        &"native-update".into(),
        &HashMap::from([
            ("path".into(), json!(path)),
            ("old_str".into(), json!("before tightening")),
            ("replacement".into(), json!("native edit")),
        ]),
    )
    .await
    .unwrap_err();
    assert!(
        native_error.contains("blocked by privacy"),
        "{native_error}"
    );
    assert_eq!(fs::read_to_string(path).unwrap(), "before tightening");
}

#[tokio::test]
async fn tightening_revokes_a_direct_write_in_another_active_chat_worker() {
    const OTHER: &str = "python-tightener";
    let (dir, app, writer) = fixture().await;
    let mut writer_events = writable_session(&app, CHAT).await;
    app.chat.sessions.write().await.insert(
        OTHER.into(),
        Arc::new(Mutex::new(ChatSession::new(OTHER.into()))),
    );
    let mut tightener_events = writable_session(&app, OTHER).await;
    let tightener = Arc::new(Mutex::new(
        AtCommandsContext::new_from_app(
            app.clone(),
            16384,
            20,
            false,
            vec![],
            OTHER.into(),
            None,
            "model".into(),
            None,
            None,
        )
        .await,
    ));
    fs::write(app.gcx.config_dir.join("builtin_tools.yaml"), "tools: {}\n").unwrap();
    let path = dir.path().join("project/guarded.txt");
    let code = format!(
        "Path('guarded.txt').write_text('first write')\n{BARRIER}\n\
         Path('guarded.txt').write_text('second write')"
    );
    let mut writer = tokio::spawn(async move { run(writer, "waiting-writer", &code).await });
    let barrier = approval(
        &mut writer_events,
        &mut writer,
        "waiting-writer",
        "tools.set_enabled",
    )
    .await;
    assert_eq!(fs::read_to_string(&path).unwrap(), "first write");

    let mut tighten = tokio::spawn(async move {
        run(
            tightener,
            "concurrent-tighten",
            &format!("({TIGHTEN})['data']"),
        )
        .await
    });
    let request = approval(
        &mut tightener_events,
        &mut tighten,
        "concurrent-tighten",
        "privacy.tighten",
    )
    .await;
    assert_ne!(barrier.run_id, request.run_id);
    decide(&app, OTHER, &request, Decision::AllowOnce).await;
    assert_eq!(result(&app, &tighten.await.unwrap()).await["effective_reloaded"], true);
    assert!(!writer.is_finished(), "writer escaped its approval barrier");
    decide(&app, CHAT, &barrier, Decision::Deny).await;

    let message = writer.await.unwrap();
    assert_denied(&message, "privacy policy changed during this run");
    assert_eq!(message.extra["python"]["run_id"], barrier.run_id);
    assert_eq!(fs::read_to_string(path).unwrap(), "first write");
}

#[tokio::test]
async fn unchanged_policy_keeps_direct_project_and_artifact_writes_and_reads() {
    let (dir, app, ccx) = fixture().await;
    writable_session(&app, CHAT).await;
    let source = dir.path().join("project/notes.txt");
    let workspace = PythonWorkspace::for_chat(&app, CHAT).await.unwrap();
    fs::write(&source, "before\n").unwrap();
    let message = run(
        ccx,
        "unchanged-policy",
        r#"before = read('notes.txt', numbered=False)
replace('notes.txt', 'before', 'after')
after = Path('notes.txt').read_text()
artifact = Path(ARTIFACTS_DIR + '/notes.txt')
artifact.write_text(after)
[before, after, artifact.read_text()]"#,
    )
    .await;
    assert_eq!(result(&app, &message).await, json!(["before\n", "after\n", "after\n"]));
    assert_eq!(fs::read_to_string(source).unwrap(), "after\n");
    assert_eq!(
        fs::read_to_string(workspace.artifacts_dir().join("notes.txt")).unwrap(),
        "after\n"
    );
    let python = &message.extra["python"];
    assert_eq!(python["calls_total"], 0, "{python}");
    assert_eq!(
        python["files_read"].as_array().unwrap().len(),
        2,
        "{python}"
    );
    assert_eq!(
        python["files_written"].as_array().unwrap().len(),
        2,
        "{python}"
    );
    assert_eq!(python["artifacts"].as_array().unwrap().len(), 1, "{python}");
}

#[tokio::test]
async fn failed_privacy_reload_denies_direct_write_despite_an_unchanged_fallback_policy() {
    let (dir, app, ccx) = fixture().await;
    let mut events = writable_session(&app, CHAT).await;
    let root = dir.path().join("project");
    let path = root.join("guarded.txt");
    fs::write(&path, "original").unwrap();
    fs::write(app.gcx.config_dir.join("builtin_tools.yaml"), "tools: {}\n").unwrap();
    let code = format!(
        "{BARRIER}\n\
         try:\n    Path('guarded.txt').write_text('unexpected edit')\n\
         except PermissionError as e:\n    show('write denied: ' + str(e))"
    );
    let mut task = tokio::spawn(async move { run_raw(ccx, "policy-error", &code).await });
    let barrier = approval(&mut events, &mut task, "policy-error", "tools.set_enabled").await;
    let previous = app.gcx.privacy_policy_load.read().unwrap().policy.clone();
    fs::write(
        root.join(".refact/privacy.yaml"),
        "privacy_rules: [unclosed\n",
    )
    .unwrap();
    crate::privacy::save_privacy_policy(app.gcx.clone(), (*previous).clone())
        .await
        .unwrap();
    {
        let load = app.gcx.privacy_policy_load.read().unwrap();
        assert!(load.error.is_some());
        assert!(Arc::ptr_eq(&previous, &load.policy));
    }
    decide(&app, CHAT, &barrier, Decision::Deny).await;
    let display = tokio::select! {
        biased;
        event = next_event(&mut events, |event| match event {
            ChatEvent::PythonRunUpdate {
                run_id,
                update: PythonRunUpdate::Display { display },
                ..
            } if run_id == barrier.run_id => Some(display),
            _ => None,
        }) => event,
        ended = &mut task => panic!("run did not catch a direct-write denial: {ended:?}"),
    };
    assert!(display.text.unwrap().starts_with("write denied: "));
    let error = task.await.unwrap().unwrap_err();
    assert!(error.contains("privacy policy unavailable"), "{error}");
    assert_eq!(fs::read_to_string(path).unwrap(), "original");
}

#[tokio::test]
async fn direct_path_traversal_cannot_write_outside_the_workspace() {
    let (dir, app, ccx) = fixture().await;
    writable_session(&app, CHAT).await;
    let outside = dir.path().join("outside.txt");
    fs::write(&outside, "outside").unwrap();
    let message = run(
        ccx,
        "traversal",
        "Path('../outside.txt').write_text('unexpected edit')",
    )
    .await;
    assert_denied(&message, "outside the chat's workspace");
    assert_eq!(fs::read_to_string(outside).unwrap(), "outside");
}

#[cfg(unix)]
#[tokio::test]
async fn direct_mutations_cannot_traverse_a_symlink_directory_outside_the_workspace() {
    let (dir, app, ccx) = fixture().await;
    writable_session(&app, CHAT).await;
    let project = dir.path().join("project");
    let outside = dir.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("target.txt"), "outside").unwrap();
    fs::write(project.join("inside.txt"), "inside").unwrap();
    std::os::unix::fs::symlink(&outside, project.join("escape")).unwrap();
    for (id, code) in [
        ("write", "Path('escape/target.txt').write_text('changed')"),
        ("create", "Path('escape/created.txt').write_text('created')"),
        ("unlink", "Path('escape/target.txt').unlink()"),
        ("rename", "Path('inside.txt').rename('escape/renamed.txt')"),
    ] {
        let message = run(ccx.clone(), id, code).await;
        assert_denied(&message, "outside the chat's workspace");
        assert_eq!(
            fs::read_to_string(outside.join("target.txt")).unwrap(),
            "outside"
        );
        assert_eq!(
            fs::read_to_string(project.join("inside.txt")).unwrap(),
            "inside"
        );
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 1, "{id}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn direct_unlink_and_rename_mutate_the_symlink_entry_not_its_target() {
    let (dir, app, ccx) = fixture().await;
    writable_session(&app, CHAT).await;
    app.chat.sessions.read().await[CHAT]
        .clone()
        .lock()
        .await
        .thread
        .auto_approve_dangerous_commands = true;
    let root = dir.path().join("project");
    let target = dir.path().join("target.txt");
    let untouched = "unmodified target body\n";
    fs::write(&target, untouched).unwrap();
    for entry in ["remove-link", "move-link"] {
        std::os::unix::fs::symlink("../target.txt", root.join(entry)).unwrap();
    }
    let message = run(
        ccx,
        "mutate-link-entries",
        "Path('remove-link').unlink()\nPath('move-link').rename('moved-link')\n'entry operations completed'",
    )
    .await;
    assert_eq!(result(&app, &message).await, "entry operations completed");
    for removed in ["remove-link", "move-link"] {
        assert_eq!(
            fs::symlink_metadata(root.join(removed)).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
    }
    assert_eq!(
        fs::read_link(root.join("moved-link")).unwrap(),
        Path::new("../target.txt")
    );
    assert_eq!(fs::read_to_string(target).unwrap(), untouched);
    let writes = &message.extra["python"]["files_written"];
    assert_eq!(writes.as_array().unwrap().len(), 2, "{writes}");
    assert!(!writes.to_string().contains(untouched.trim()), "{writes}");
}

#[tokio::test]
async fn enforced_worktree_remaps_an_absolute_source_path_for_write_and_read_after_write() {
    let (dir, app, ccx) = fixture().await;
    writable_session(&app, CHAT).await;
    let source = dunce::canonicalize(dir.path().join("project")).unwrap();
    let worktree = dir.path().join("worktree");
    fs::create_dir(&worktree).unwrap();
    let worktree = dunce::canonicalize(worktree).unwrap();
    let source_file = source.join("notes.txt");
    let worktree_file = worktree.join("notes.txt");
    fs::write(&source_file, "source bytes").unwrap();
    fs::write(&worktree_file, "old worktree bytes").unwrap();
    let meta = WorktreeMeta {
        id: "privacy-worktree".into(),
        kind: "chat".into(),
        root: worktree,
        source_workspace_root: source.clone(),
        repo_root: source,
        branch: Some("feature".into()),
        base_branch: Some("main".into()),
        base_commit: Some("base".into()),
        task_id: None,
        card_id: None,
        agent_id: None,
        enforce: true,
    };
    ccx.lock().await.execution_scope = Some(ExecutionScope::from_worktree(&meta));
    let message = run(
        ccx,
        "worktree-remap",
        &format!(
            "p = Path({})\np.write_text('new worktree bytes')\n\
             [p.read_text(), Path('notes.txt').read_text()]",
            json!(python_path(&source_file, native_platform()))
        ),
    )
    .await;
    assert_eq!(fs::read_to_string(source_file).unwrap(), "source bytes");
    assert_eq!(
        fs::read_to_string(worktree_file).unwrap(),
        "new worktree bytes"
    );
    assert_eq!(
        result(&app, &message).await,
        json!(["new worktree bytes", "new worktree bytes"])
    );
    assert_eq!(
        message.extra["python"]["files_read"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[cfg(unix)]
#[tokio::test]
async fn enforced_worktree_accesses_the_same_leaf_as_its_writes() {
    let (dir, app, ccx) = fixture().await;
    writable_session(&app, CHAT).await;
    let source = dunce::canonicalize(dir.path().join("project")).unwrap();
    let worktree = dir.path().join("worktree");
    fs::create_dir(&worktree).unwrap();
    let worktree = dunce::canonicalize(worktree).unwrap();
    fs::write(source.join("a"), "source bytes").unwrap();
    fs::write(worktree.join("a"), "not the worktree entry").unwrap();
    for name in ["regular-entry", "linked-entry"] {
        std::os::unix::fs::symlink("a", source.join(name)).unwrap();
    }
    fs::write(worktree.join("regular-entry"), "old regular entry").unwrap();
    fs::write(worktree.join("b"), "old linked entry").unwrap();
    std::os::unix::fs::symlink("b", worktree.join("linked-entry")).unwrap();
    let mut meta = WorktreeMeta {
        id: "privacy-leaf-worktree".into(),
        kind: "chat".into(),
        root: worktree.clone(),
        source_workspace_root: source.clone(),
        repo_root: source.clone(),
        branch: None,
        base_branch: None,
        base_commit: None,
        task_id: None,
        card_id: None,
        agent_id: None,
        enforce: true,
    };
    ccx.lock().await.execution_scope = Some(ExecutionScope::from_worktree(&meta));
    for (entry, target, body) in [
        ("regular-entry", "regular-entry", "regular modified"),
        ("linked-entry", "b", "linked modified"),
    ] {
        let path = json!(python_path(&source.join(entry), native_platform()));
        let body_json = json!(body);
        let message = run(ccx.clone(), entry, &format!(
            "p = Path({path})\np.write_text({body_json})\n[p.read_text(), p.exists(), p.stat().st_size]"
        )).await;
        assert_eq!(result(&app, &message).await, json!([body, true, body.len()]));
        assert_eq!(fs::read_to_string(worktree.join(target)).unwrap(), body);
        assert_eq!(fs::read_link(source.join(entry)).unwrap(), Path::new("a"));
        assert_eq!(
            fs::read_to_string(source.join("a")).unwrap(),
            "source bytes"
        );
    }
    assert_eq!(
        fs::read_to_string(worktree.join("a")).unwrap(),
        "not the worktree entry"
    );
    meta.enforce = false;
    ccx.lock().await.execution_scope = Some(ExecutionScope::from_worktree(&meta));
    let path = json!(python_path(&source.join("linked-entry"), native_platform()));
    let message = run(
        ccx,
        "unenforced-entry",
        &format!("p = Path({path})\n[p.read_text(), p.exists(), p.stat().st_size]"),
    )
    .await;
    assert_eq!(
        result(&app, &message).await,
        json!(["source bytes", true, "source bytes".len()])
    );
}

async fn install_tightened_test_policy(app: &AppState) {
    crate::privacy::save_privacy_policy(
        app.gcx.clone(),
        crate::privacy::PrivacyPolicy {
            blocked: vec!["guarded.txt".into()],
            ..Default::default()
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn privacy_revocation_failure_keeps_an_offloaded_run_unpublished() {
    use crate::python_tool::workspace::{RUN_PRIVACY_PENDING, arm_pause};
    use refact_python_kernel::write_revocation::WriteRevocation;

    let (dir, app, ccx) = fixture().await;
    writable_session(&app, CHAT).await;
    let ws = PythonWorkspace::for_chat(&app, CHAT).await.unwrap();
    let pause = arm_pause(ws.dir(), "run_privacy_publication");
    let message = crate::privacy::PYTHON_REVOCATION_MARKER_FACTORY
        .scope(WriteRevocation::new_read_only_for_test, run(ccx, "publish-revocation", "Path('guarded.txt').write_text('private')"))
        .await;
    assert_eq!(message.extra["python"]["status"], "completed");
    pause.reached().await;
    let run_id = message.extra["python"]["run_id"].as_str().unwrap();
    let run_dir = ws.run_dir(run_id);
    assert!(!run_dir.join("result.json").exists());
    install_tightened_test_policy(&app).await;
    pause.release();
    let result = crate::python_tool::workspace::await_run_output(
        &app.python_tool.registry, &run_dir.join("result.json"),
    ).await;
    assert!(result.is_err());
    assert!(run_dir.join(RUN_PRIVACY_PENDING).is_file());
    assert!(!run_dir.join("result.json").exists());
    assert_eq!(fs::read_to_string(dir.path().join("project/guarded.txt")).unwrap(), "private");
}

#[tokio::test]
async fn failed_revocation_after_a_cancelled_suspended_run_keeps_the_cancel_outcome() {
    use refact_python_kernel::write_revocation::WriteRevocation;
    use crate::python_tool::workspace::arm_pause;

    let (dir, app, ccx) = fixture().await;
    let mut events = writable_session(&app, CHAT).await;
    let root = dunce::canonicalize(dir.path().join("project")).unwrap();
    let settled = arm_pause(&root, "privacy_abort_settled");
    let run_ccx = ccx.clone();
    let code = format!("kept_value = 41\n{TIGHTEN}");
    let mut task = tokio::spawn(
        crate::privacy::PYTHON_REVOCATION_MARKER_FACTORY
            .scope(WriteRevocation::new_read_only_for_test, async move {
                run(run_ccx, "cancel-revocation", &code).await
            }),
    );
    approval(
        &mut events,
        &mut task,
        "cancel-revocation",
        "privacy.tighten",
    )
    .await;
    app.python_tool.stop_run(CHAT, "cancel-revocation").unwrap();
    settled.reached().await;
    install_tightened_test_policy(&app).await;
    settled.release();
    let message = task.await.unwrap();
    let python = &message.extra["python"];
    assert_eq!(python["status"], "cancelled", "{python}");
    assert_eq!(python["error"]["type"], "CancelledError", "{python}");
    let next = run(ccx, "after-cancel", "kept_value + 1").await;
    assert_eq!(result(&app, &next).await, 42);
    assert_eq!(next.extra["python"]["state"]["restored"], false);
}

#[tokio::test]
async fn failed_revocation_requests_termination_while_python_is_unsuspended() {
    use refact_python_kernel::write_revocation::WriteRevocation;
    use crate::python_tool::workspace::arm_pause;
    use tokio_util::task::AbortOnDropHandle;

    let (dir, app, ccx) = fixture().await;
    writable_session(&app, CHAT).await;
    let root = dunce::canonicalize(dir.path().join("project")).unwrap();
    let ws = PythonWorkspace::for_chat(&app, CHAT).await.unwrap();
    let host_pause = arm_pause(&root, "privacy_fs_event");
    let script = r#"Path('guarded.txt').write_text('before')
while not Path(ARTIFACTS_DIR + '/done').exists():
    Path(ARTIFACTS_DIR + '/progress').write_text('running')"#;
    let task = AbortOnDropHandle::new(tokio::spawn(
        crate::privacy::PYTHON_REVOCATION_MARKER_FACTORY
            .scope(WriteRevocation::new_read_only_for_test, async move {
                run(ccx, "busy-revocation", script).await
            }),
    ));
    host_pause.reached().await;
    assert!(app.python_tool.registry.session_status(CHAT).live);
    install_tightened_test_policy(&app).await;
    let termination_requested = tokio::time::timeout(Duration::from_secs(2), async {
        while app.python_tool.registry.session_status(CHAT).live {
            tokio::task::yield_now().await;
        }
    })
    .await;
    let still_running = app.python_tool.registry.session_status(CHAT).running;
    let gate = fs::write(ws.artifacts_dir().join("done"), "done");
    host_pause.release();
    gate.unwrap();
    let message = task.await.unwrap();
    assert!(
        still_running,
        "the run loop must still be stalled while install requests termination"
    );
    termination_requested.expect("the worker kill receiver did not consume a termination request while the run loop was stalled");
    assert_denied(
        &message,
        "privacy policy changed during this run and revocation could not be delivered",
    );
    assert_denied(&message, "may be missing from the run's file list");
    assert_eq!(message.extra["python"]["status"], "cancelled");
}

#[tokio::test]
async fn failed_revocation_after_observing_a_terminal_event_reports_privacy_error_and_keeps_session(
) {
    use refact_python_kernel::write_revocation::WriteRevocation;
    use crate::python_tool::workspace::arm_pause;
    use tokio_util::task::AbortOnDropHandle;

    for script in [
        "terminal_value = 37\nterminal_value",
        "terminal_value = 37\nraise ValueError('done')",
    ] {
        let (dir, app, ccx) = fixture().await;
        writable_session(&app, CHAT).await;
        let root = dunce::canonicalize(dir.path().join("project")).unwrap();
        let terminal = arm_pause(&root, "privacy_terminal_observed");
        let run_ccx = ccx.clone();
        let task = AbortOnDropHandle::new(tokio::spawn(
            crate::privacy::PYTHON_REVOCATION_MARKER_FACTORY
                .scope(WriteRevocation::new_read_only_for_test, async move {
                    run(run_ccx, "terminal-revocation", script).await
                }),
        ));
        terminal.reached().await;
        install_tightened_test_policy(&app).await;
        terminal.release();
        let message = task.await.unwrap();
        assert_denied(&message, "The Python script finished.");
        assert_denied(&message, "Direct writes after the policy change were not blocked and may be missing from the run's file list.");
        assert_eq!(message.extra["python"]["status"], "failed");
        assert!(app.python_tool.registry.session_status(CHAT).live);
        let next = run(ccx, "after-terminal", "terminal_value").await;
        assert_eq!(result(&app, &next).await, 37);
        assert_eq!(next.extra["python"]["state"]["restored"], false);
    }
}

#[tokio::test]
async fn failed_revocation_before_feed_does_not_start_script_or_discard_session() {
    use refact_python_kernel::write_revocation::WriteRevocation;
    use crate::python_tool::workspace::arm_pause;
    use tokio_util::task::AbortOnDropHandle;

    let (dir, app, ccx) = fixture().await;
    writable_session(&app, CHAT).await;
    let first = run(
        ccx.clone(),
        "save-idle-state",
        "idle_value = 19\nidle_value",
    )
    .await;
    assert_eq!(result(&app, &first).await, 19);
    let root = dunce::canonicalize(dir.path().join("project")).unwrap();
    let pre_feed = arm_pause(&root, "before_privacy_feed");
    let run_ccx = ccx.clone();
    let task = AbortOnDropHandle::new(tokio::spawn(
        crate::privacy::PYTHON_REVOCATION_MARKER_FACTORY.scope(
            WriteRevocation::new_read_only_for_test,
            async move {
                run(
                    run_ccx,
                    "pre-feed-revocation",
                    "Path('guarded.txt').write_text('did run')",
                )
                .await
            },
        ),
    ));
    pre_feed.reached().await;
    install_tightened_test_policy(&app).await;
    pre_feed.release();
    let message = task.await.unwrap();
    assert_denied(&message, "No Python script ran.");
    assert_eq!(message.extra["python"]["status"], "cancelled");
    assert!(!root.join("guarded.txt").exists());
    assert!(app.python_tool.registry.session_status(CHAT).live);
    let next = run(ccx, "after-pre-feed", "idle_value").await;
    assert_eq!(result(&app, &next).await, 19);
    assert_eq!(next.extra["python"]["state"]["restored"], false);
}
