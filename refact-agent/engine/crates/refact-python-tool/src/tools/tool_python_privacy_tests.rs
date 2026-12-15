use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::Mutex;

use super::tests::fixture;
use super::{native_platform, python_path, ToolPython};
use crate::app_state::AppState;
use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::{ChatMessage, ContextEnum};
use crate::python_tool::workspace::PythonWorkspace;
use crate::tools::tools_description::Tool;
use crate::worktrees::{scope::ExecutionScope, types::WorktreeMeta};

const CHAT: &str = "python-test";
const BUDGET: Duration = Duration::from_secs(30);

type Context = Arc<Mutex<AtCommandsContext>>;

async fn writable_session(app: &AppState, chat: &str) {
    let session = app.chat.sessions.read().await[chat].clone();
    let mut session = session.lock().await;
    session.thread.mode = "agent".into();
    session.thread.auto_approve_editing_tools = true;
    let command = crate::chat::queued_user_message("typed", json!({"content": "test fixture"}));
    crate::chat::queue::latch_turn_origin(&mut session, &command);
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

async fn result(message: &ChatMessage) -> Value {
    assert_eq!(message.tool_failed, Some(false), "{message:?}");
    let python = &message.extra["python"];
    assert_eq!(python["status"], "completed", "{python}");
    let result_path = Path::new(python["run_dir"].as_str().unwrap()).join("result.json");
    tokio::time::timeout(Duration::from_secs(10), async {
        while !result_path.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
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
    assert_eq!(
        result(&message).await,
        json!(["before\n", "after\n", "after\n"])
    );
    let artifact_path = workspace.artifacts_dir().join("notes.txt");
    assert_eq!(fs::read_to_string(&source).unwrap(), "after\n");
    assert_eq!(fs::read_to_string(&artifact_path).unwrap(), "after\n");
    let python = &message.extra["python"];
    assert_eq!(python["calls_total"], 0, "{python}");
    let reads = python["files_read"].as_array().unwrap();
    assert_eq!(reads.len(), 2, "{python}");
    for expected in [source, artifact_path] {
        let expected = dunce::canonicalize(expected).unwrap();
        assert!(
            reads
                .iter()
                .any(|read| read.as_str().map(Path::new) == Some(expected.as_path())),
            "missing reported read {}: {python}",
            expected.display()
        );
    }
    assert_eq!(
        python["files_written"].as_array().unwrap().len(),
        2,
        "{python}"
    );
    assert_eq!(python["artifacts"].as_array().unwrap().len(), 1, "{python}");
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
    assert_eq!(result(&message).await, "entry operations completed");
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
        result(&message).await,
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
        assert_eq!(result(&message).await, json!([body, true, body.len()]));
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
        result(&message).await,
        json!(["source bytes", true, "source bytes".len()])
    );
}
