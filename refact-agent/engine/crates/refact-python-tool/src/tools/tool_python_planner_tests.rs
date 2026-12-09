use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;

use super::tests::call;
use crate::app_state::AppState;
use crate::chat::tools::{execute_tools_with_session, ExecuteToolsOptions};
use crate::chat::types::{ChatSession, TaskMeta};
use crate::python_tool::registry::{KernelRegistry, WorkerBackend};
use crate::python_tool::PythonToolRuntime;
use crate::tasks::storage;
use crate::tools::merge_agent_target_checkout_fixture::{git, Fixture, TARGET};
use crate::worktrees::types::CreateWorktreeRequest;

#[tokio::test]
#[serial_test::serial(runtime_settings, coordination_metrics)]
async fn python_merges_a_completed_task_agent_in_the_bound_planner_checkout() {
    const CHAT: &str = "planner-task-1-1";
    const TASK: &str = "task-1";
    const CARD: &str = "T-1";
    const CALL: &str = "python-merge";

    // `Fixture` is core's: install the Python runtime and the builtin tools this test runs.
    crate::install_for_tests();
    let fixture = Fixture::new(false).await;
    crate::yaml_configs::customization_registry::tests::commit_project_registry(
        &fixture.gcx,
        &fixture.source,
    )
    .await;
    fixture.write_board(false);
    storage::update_board_atomic(fixture.gcx.clone(), TASK, |board| {
        board.authorize_owner(CHAT)
    })
    .await
    .unwrap();

    git(&fixture.source, &["branch", "-d", TARGET]);
    let planner = fixture
        .service
        .create_worktree(CreateWorktreeRequest {
            branch: Some(TARGET.into()),
            base_branch: Some("main".into()),
            kind: Some("chat".into()),
            chat_id: Some(CHAT.into()),
            ..Default::default()
        })
        .await
        .unwrap()
        .worktree
        .meta;
    let planner_root = planner.root.clone();
    let planner_before = git(&planner_root, &["rev-parse", "HEAD"]);
    let source_before = git(&fixture.source, &["rev-parse", "HEAD"]);

    let mut app = AppState::from_gcx(fixture.gcx.clone()).await;
    app.python_tool = Arc::new(PythonToolRuntime {
        registry: KernelRegistry::new(WorkerBackend::InThread),
        ..Default::default()
    });
    let mut session = ChatSession::new(CHAT.into());
    session.thread.mode = "task_planner".into();
    session.thread.model = "model".into();
    session.thread.code_mode_enabled = Some(true);
    session.thread.task_meta = Some(TaskMeta {
        task_id: TASK.into(),
        role: "planner".into(),
        planner_chat_id: Some(CHAT.into()),
        ..Default::default()
    });
    session.thread.worktree = Some(planner);
    let thread = session.thread.clone();
    let session = Arc::new(Mutex::new(session));
    app.chat
        .sessions
        .write()
        .await
        .insert(CHAT.into(), session.clone());

    let code = r#"assert "merge_agent" in tools()
result = await merge_agent(card_id="T-1", strategy="squash")
assert result["ok"], result["text"]
result["text"]"#;
    let outcome = tokio::time::timeout(
        Duration::from_secs(30),
        execute_tools_with_session(
            app.clone(),
            session,
            &[call(CALL, code, false)],
            &[],
            &thread,
            &thread.mode,
            Some(&thread.model),
            ExecuteToolsOptions {
                structured_output: true,
                wait_until_terminal: true,
                ..Default::default()
            },
        ),
    )
    .await;
    app.python_tool.registry.shutdown_all().await;
    let (messages, corrections) =
        outcome.expect("nested merge_agent did not finish in the bound task planner");

    assert!(!corrections, "{messages:?}");
    assert_eq!(messages.len(), 1, "{messages:?}");
    let message = &messages[0];
    assert_eq!(message.tool_call_id, CALL);
    assert_eq!(message.tool_failed, Some(false), "{messages:?}");
    let python = &message.extra["python"];
    assert_eq!(python["status"], "completed", "{python}");
    assert_eq!(python["calls_total"], 1, "{python}");
    assert_eq!(python["calls"][0]["tool"], "merge_agent", "{python}");
    assert_eq!(python["calls"][0]["status"], "ok", "{python}");
    assert!(
        python["result_preview"]
            .as_str()
            .is_some_and(|text| text.contains("# Agent Work Merged")),
        "{python}"
    );

    assert_eq!(git(&planner_root, &["rev-parse", "HEAD^"]), planner_before);
    assert_eq!(
        std::fs::read_to_string(planner_root.join("file.txt")).unwrap(),
        "merged\n"
    );
    assert_eq!(git(&fixture.source, &["rev-parse", "HEAD"]), source_before);
    assert_eq!(
        std::fs::read_to_string(fixture.source.join("file.txt")).unwrap(),
        "base\n"
    );
    assert!(!fixture.agent.exists());
    let board = storage::load_board(fixture.gcx.clone(), TASK)
        .await
        .unwrap();
    let card = board.get_card(CARD).unwrap();
    assert_eq!(board.owner_chat_id.as_deref(), Some(CHAT));
    assert_eq!(card.column, "done");
    assert!(card.agent_worktree_name.is_none());
}
