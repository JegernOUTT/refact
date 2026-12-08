//! The subagent tool refuses a goal whose verify command it cannot accept before it spawns
//! anything. Moved from `refact_lsp::chat::verify_command_boundary_tests` with the subagent tool;
//! the helpers below are that module's.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::json;
use tokio::sync::Mutex;

use crate::app_state::AppState;
use crate::at_commands::at_commands::AtCommandsContext;
use crate::chat::types::{ChatSession, GoalCriterion};
use crate::tools::tools_description::Tool;

async fn tool(app: &AppState, name: &str) -> Box<dyn Tool + Send> {
    crate::tools::tools_list::get_available_tools(app.gcx.clone())
        .await
        .into_iter()
        .find(|tool| tool.tool_description().name == name)
        .unwrap()
}

fn criterion(command: &str) -> GoalCriterion {
    GoalCriterion {
        id: "C1".into(),
        text: "Verify the result".into(),
        verify_command: Some(command.into()),
        ..Default::default()
    }
}

async fn context() -> (
    tempfile::TempDir,
    AppState,
    Arc<Mutex<AtCommandsContext>>,
    Arc<Mutex<ChatSession>>,
) {
    let dir = tempfile::tempdir().unwrap();
    let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
        dir.path().join("cache"),
        dir.path().join("config"),
    )
    .await;
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().to_path_buf()];
    let app = AppState::from_gcx(gcx).await;
    let mut session = ChatSession::new("verify-boundary".into());
    session.thread.mode = "agent".into();
    let session = Arc::new(Mutex::new(session));
    app.chat
        .sessions
        .write()
        .await
        .insert("verify-boundary".into(), session.clone());
    let ccx = Arc::new(Mutex::new(
        AtCommandsContext::new_from_app(
            app.clone(),
            4096,
            20,
            false,
            vec![],
            "verify-boundary".into(),
            None,
            "model".into(),
            None,
            None,
        )
        .await,
    ));
    (dir, app, ccx, session)
}

#[tokio::test]
async fn subagent_goal_with_unacceptable_verify_command_is_refused_before_spawn() {
    let (_dir, app, ccx, session) = context().await;
    let args = HashMap::from([
        ("task".into(), json!("Ship")),
        ("expected_result".into(), json!("Done")),
        ("worktree".into(), json!("isolated")),
        (
            "goal".into(),
            json!({"content":"Ship", "criteria":[criterion("git log -1 --name-only --format= | grep -qx tmp/smoke/s2.txt")]}),
        ),
    ]);
    let error = tool(&app, "subagent")
        .await
        .tool_execute(ccx, &"call".into(), &args)
        .await
        .unwrap_err();
    assert!(error.contains("shell operators"), "{error}");
    assert!(app.agents.list_all().await.is_empty());
    assert_eq!(app.work_scheduler.snapshot().outstanding, 0);
    assert_eq!(app.chat.sessions.read().await.len(), 1);
    assert!(session.lock().await.messages.is_empty());
}
