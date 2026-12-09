//! `agents::approval` tests that run real Python, relocated from `refact-lsp`.
use std::sync::Arc;

use tokio::sync::Mutex;

use crate::agents::approval::now_ms;
use crate::agents::approval::tests::board_fixture;
use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::ChatMessage;

#[tokio::test]
async fn board_tool_loop_relays_exact_command_and_executes_only_after_parent_decision() {
    // `board_fixture` is core's: install the runtime this test runs Python with and the builtin
    // tools its catalog needs.
    crate::install_for_tests();
    let mut fixture = board_fixture().await;
    fixture.app.python_tool = Arc::new(crate::python_tool::PythonToolRuntime {
        registry: crate::python_tool::registry::KernelRegistry::new(
            crate::python_tool::registry::WorkerBackend::InThread,
        ),
        ..Default::default()
    });
    let child_id = fixture.ccx.lock().await.chat_id.clone();
    let session = fixture
        .app
        .chat
        .sessions
        .read()
        .await
        .get(&child_id)
        .cloned()
        .unwrap();
    let call = fixture.call("shell");
    let parent = fixture
        .app
        .chat
        .sessions
        .read()
        .await
        .get("parent")
        .cloned()
        .unwrap();
    parent.lock().await.thread.auto_approve_dangerous_commands = true;
    {
        let mut child = session.lock().await;
        child.thread.parent_id = Some("parent".into());
        child.thread.auto_approve_dangerous_commands = true;
    }
    let thread = session.lock().await.thread.clone();
    let (asks, denials) = crate::chat::tools::check_tools_confirmation(
        fixture.app.clone(),
        &[call.clone()],
        &[],
        &thread,
        None,
        "task_agent",
        Some("test/model"),
        &[],
        "test",
    )
    .await;
    assert!(asks.is_empty(), "{asks:?}");
    assert!(denials.is_empty(), "{denials:?}");
    parent.lock().await.thread.auto_approve_dangerous_commands = false;
    let (asks, denials) = crate::chat::tools::check_tools_confirmation(
        fixture.app.clone(),
        &[call.clone()],
        &[],
        &thread,
        None,
        "task_agent",
        Some("test/model"),
        &[],
        "test",
    )
    .await;
    assert_eq!(asks.len(), 1);
    assert!(denials.is_empty(), "{denials:?}");
    let command = call.function.parse_args().unwrap()["command"].clone();
    let python = crate::tools::tool_python::tests::call(
        "board-python-approval",
        &format!("await shell(command={command}, description='Record approval', tty=False, needs_confirmation=True)"),
        false,
    );
    session.lock().await.add_message(ChatMessage {
        role: "assistant".into(),
        tool_calls: Some(vec![python.clone()]),
        ..Default::default()
    });
    let mut step = Box::pin(crate::chat::tools::process_tool_calls_once(
        fixture.app.clone(),
        session.clone(),
        "task_agent",
        Some("test/model"),
    ));
    // Keep the step polled while checking it: it can hold the session lock (or a queued claim on
    // it) across an await, and waiting for that lock without polling the step would hang. Stop
    // polling only once its approval request waits for nothing but the decision. The watchdog,
    // far above what a loaded machine needs, turns a step that never gets there into a failure
    // (dropping the step as the test unwinds) instead of a hang.
    const WATCHDOG: std::time::Duration = std::time::Duration::from_secs(120);
    let approval = async {
        loop {
            let waiting_user = tokio::select! {
                _ = &mut step => panic!(
                    "child tool step ended before approval: {:?}",
                    session.lock().await.messages
                ),
                child = session.lock() => {
                    child.runtime.state == crate::chat::types::SessionState::WaitingUserInput
                }
            };
            if waiting_user {
                if let Some(pending) = fixture
                    .app
                    .agent_approvals
                    .list_for_parent("parent", now_ms())
                    .first()
                    .cloned()
                    .filter(|pending| crate::agents::approval::awaiting_decision(&pending.id))
                {
                    break pending;
                }
            }
            tokio::select! {
                _ = &mut step => panic!(
                    "child tool step ended before approval: {:?}",
                    session.lock().await.messages
                ),
                _ = tokio::task::yield_now() => {}
            }
        }
    };
    let pending = tokio::time::timeout(WATCHDOG, approval)
        .await
        .unwrap_or_else(|_| {
            panic!("watchdog: the child tool step did not reach its approval decision wait within {WATCHDOG:?}")
        });
    assert_eq!(pending.child_work_id, fixture.agent_id);
    assert_eq!(pending.run_generation, fixture.generation);
    assert_eq!(pending.tool_name, "shell");
    assert_eq!(pending.args["command"], command);
    let execution = pending.execution.as_ref().unwrap();
    assert_eq!(execution.command, command.as_str().unwrap());
    assert_eq!(
        execution.cwd,
        dunce::canonicalize(fixture.dir.path())
            .unwrap()
            .to_string_lossy()
    );
    assert!(!fixture.dir.path().join("approval.txt").exists());
    fixture
        .app
        .agent_approvals
        .grant_user_once(
            "parent",
            &pending.id,
            pending.run_generation,
            "approve-board",
            now_ms(),
        )
        .unwrap();
    let parent_ccx = Arc::new(Mutex::new(
        AtCommandsContext::new_from_app(
            fixture.app.clone(),
            4096,
            10,
            false,
            vec![],
            "parent".into(),
            None,
            "test/model".into(),
            None,
            None,
        )
        .await,
    ));
    let output = fixture
        .app
        .tool_registry
        .execute_tool(
            &parent_ccx,
            "task_planner",
            Some("test/model"),
            "approve-board",
            "agent_approval",
            serde_json::json!({"action":"approve", "request_id":pending.id})
                .as_object()
                .unwrap()
                .clone(),
        )
        .await
        .unwrap()
        .expect("public approval tool unavailable");
    assert!(output
        .messages
        .iter()
        .all(|message| message.tool_failed != Some(true)));
    let outcome = match tokio::time::timeout(std::time::Duration::from_secs(30), step.as_mut())
        .await
    {
        Ok(outcome) => outcome,
        Err(error) => {
            let mut diagnostics = Vec::new();
            let inspection = tokio::time::timeout(std::time::Duration::from_secs(1), async {
                let registry = &fixture.app.runtime.exec_registry;
                let snapshots = registry.list(Default::default()).await;
                diagnostics.push(format!("exec_total={}", snapshots.len()));
                for snapshot in snapshots.iter().take(4) {
                    let id = &snapshot.meta.process_id;
                    diagnostics.push(format!("id={id} status={:?}", snapshot.status.kind()));
                    let read = registry.read(id, 0, Some(4)).await;
                    let byte_lengths = read
                        .chunks
                        .iter()
                        .map(|chunk| chunk.text.len())
                        .collect::<Vec<_>>();
                    diagnostics.push(format!(
                        "chunks={} byte_lengths={byte_lengths:?}",
                        read.chunks.len()
                    ));
                }
            })
            .await;
            panic!(
                "child tool step timed out: {error}; execution={:?}; approval_file_exists={}; diagnostics_complete={}; diagnostics={diagnostics:?}",
                fixture.execution.state(),
                fixture.dir.path().join("approval.txt").exists(),
                inspection.is_ok(),
            );
        }
    };
    assert!(matches!(
        outcome,
        crate::chat::tools::ToolStepOutcome::Continue
    ));
    let child_tool_results = session
        .lock()
        .await
        .messages
        .iter()
        .filter(|message| message.role == "tool" && message.tool_call_id == python.id)
        .map(|message| (message.tool_failed, message.extra["python"].clone()))
        .collect::<Vec<_>>();
    let [(Some(false), result)] = child_tool_results.as_slice() else {
        panic!("expected one successful Python result: {child_tool_results:?}");
    };
    assert_eq!(result["status"], "completed");
    let [nested] = result["calls"].as_array().unwrap().as_slice() else {
        panic!("expected one approved tool execution: {result}");
    };
    assert_eq!(nested["status"], "ok");
    assert_eq!(nested["approval"], "allowed");
    assert_eq!(
        std::fs::read_to_string(fixture.dir.path().join("approval.txt"))
            .unwrap_or_else(|error| {
                panic!(
                    "reading approval.txt after child tool step failed: {error}; child tool results: {child_tool_results:?}"
                )
            })
            .lines()
            .count(),
        1
    );
    assert_eq!(
        fixture.app.agent_approvals.consume(
            &pending.id,
            &pending.tool_call_id,
            &pending.args,
            now_ms()
        ),
        Err(refact_work_core::ApprovalError::Consumed)
    );
    assert!(fixture.execution.holds_permit());
    crate::tasks::admission::end(&child_id).await;
    fixture.app.python_tool.registry.shutdown_all().await;
}
