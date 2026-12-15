//! `python_tool::approvals` tests that run real Python, relocated from `refact-lsp`.
use std::sync::Arc;

use crate::app_state::AppState;
use crate::python_tool::PythonToolRuntime;

async fn approved_child_diagnostics(app: &AppState) -> String {
    let mut diagnostics = Vec::new();
    let inspection = tokio::time::timeout(std::time::Duration::from_secs(1), async {
        let session = app
            .chat
            .sessions
            .read()
            .await
            .get("subchat-approval-test")
            .cloned();
        if let Some(session) = session {
            let session = session.lock().await;
            diagnostics.push(format!(
                "session={:?} pending_python_approvals={} python_runs={}",
                session.runtime.state,
                session.runtime.python_approvals.len(),
                session.runtime.python_runs.len()
            ));
            for run in session.runtime.python_runs.iter().take(4) {
                diagnostics.push(format!(
                    "run={} status={:?} calls={}",
                    run.run_id,
                    run.status,
                    run.calls.len()
                ));
                for call in run.calls.iter().take(4) {
                    diagnostics.push(format!(
                        "call={} status={:?} approval={:?} duration_ms={:?}",
                        call.call_id, call.status, call.approval, call.duration_ms
                    ));
                }
            }
        } else {
            diagnostics.push("session=missing".into());
        }
        diagnostics.push(format!(
            "pending_parent_approvals={}",
            app.agent_approvals
                .list_for_parent("parent", crate::agents::approval::now_ms())
                .len()
        ));
        let registry = &app.runtime.exec_registry;
        let snapshots = registry
            .list(crate::exec::ExecProcessFilter {
                chat_id: Some("subchat-approval-test".into()),
                ..Default::default()
            })
            .await;
        diagnostics.push(format!("owned_processes={}", snapshots.len()));
        for snapshot in snapshots.iter().take(4) {
            let id = &snapshot.meta.process_id;
            let exit = match &snapshot.status {
                crate::exec::ExecStatus::Exited {
                    exit_code,
                } => *exit_code,
                _ => None,
            };
            diagnostics.push(format!(
                "process={id} status={:?} exit={exit:?}",
                snapshot.status.kind()
            ));
            let raw = registry.read_raw_capture(id).await;
            diagnostics.push(format!(
                "raw_bytes={:?} eof=unavailable",
                raw.map(|raw| (raw.stdout_captured_bytes, raw.stderr_captured_bytes))
            ));
        }
    })
    .await;
    format!(
        "diagnostics_complete={} {diagnostics:?}",
        inspection.is_ok()
    )
}

#[tokio::test]
async fn foreground_child_script_with_nested_approval_completes() {
    use crate::tools::tools_description::Tool;
    // Core's approval fixture: install the runtime the child's Python runs on and the builtin
    // tools its catalog needs.
    crate::install_for_tests();
    let mut fixture = crate::agents::approval::tests::fixture().await;
    fixture.app.python_tool = Arc::new(PythonToolRuntime {
        registry: crate::python_tool::registry::KernelRegistry::new(
            crate::python_tool::registry::WorkerBackend::InThread,
        ),
        ..Default::default()
    });
    fixture.ccx.lock().await.app = fixture.app.clone();
    #[cfg(windows)]
    refact_lsp::tools::tool_shell::configure_ci_powershell_cache(
        &fixture.app.paths.cache_dir,
        &fixture.app.paths.config_dir,
    )
    .await;
    let diagnostic_app = fixture.app.clone();
    let code="await shell(command='echo approved', description='Nested child approval', needs_confirmation=True)";
    let mut future = Box::pin(async {
        let result = crate::tools::tool_python::ToolPython::default()
            .tool_execute(
                fixture.ccx.clone(),
                &"python-child".into(),
                &std::collections::HashMap::from([("code".into(), serde_json::json!(code))]),
            )
            .await?;
        Ok::<bool,String>(result.1.iter().all(|m| !matches!(m,crate::call_validation::ContextEnum::ChatMessage(m) if m.tool_failed == Some(true))))
    });
    let pending = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        fixture.waiting(future.as_mut()),
    )
    .await
    .unwrap();
    fixture
        .app
        .agent_approvals
        .decide(
            "parent",
            fixture.generation,
            &pending.id,
            true,
            crate::agents::approval::now_ms(),
        )
        .unwrap();
    let result = match tokio::time::timeout(std::time::Duration::from_secs(20), future).await {
        Ok(result) => result,
        Err(error) => {
            let diagnostics = approved_child_diagnostics(&diagnostic_app).await;
            panic!("approved nested call timed out: {error}; {diagnostics}");
        }
    };
    assert!(result.unwrap());
}

async fn child_python_waiting_for_parent(
    fixture: &crate::agents::approval::tests::Fixture,
) -> (
    tokio::task::JoinHandle<Result<Vec<crate::call_validation::ContextEnum>, String>>,
    crate::agents::execution::OperationGuard,
    refact_work_core::PendingApproval,
) {
    use crate::tools::tools_description::Tool;
    // The runner admits the outer python call as an operation on the child's execution.
    let operation = fixture.execution.register_operation().unwrap();
    let ccx = fixture.ccx.clone();
    let code = "await shell(command='echo approved', description='Nested child approval', needs_confirmation=True)";
    let task = tokio::spawn(async move {
        crate::tools::tool_python::ToolPython::default()
            .tool_execute(
                ccx,
                &"python-child".into(),
                &std::collections::HashMap::from([("code".into(), serde_json::json!(code))]),
            )
            .await
            .map(|result| result.1)
    });
    let pending = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if let Some(pending) = fixture
                .app
                .agent_approvals
                .list_for_parent("parent", crate::agents::approval::now_ms())
                .first()
                .cloned()
            {
                break pending;
            }
            assert!(!task.is_finished(), "child call ended before asking");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("no parent approval request");
    (task, operation, pending)
}

fn python_extra(messages: &[crate::call_validation::ContextEnum]) -> serde_json::Value {
    messages
        .iter()
        .find_map(|m| match m {
            crate::call_validation::ContextEnum::ChatMessage(m) => m.extra.get("python").cloned(),
            _ => None,
        })
        .unwrap()
}

async fn python_fixture() -> crate::agents::approval::tests::Fixture {
    // Core's approval fixture: install the runtime the child's Python runs on and the builtin
    // tools its catalog needs.
    crate::install_for_tests();
    let mut fixture = crate::agents::approval::tests::fixture().await;
    fixture.app.python_tool = Arc::new(PythonToolRuntime {
        registry: crate::python_tool::registry::KernelRegistry::new(
            crate::python_tool::registry::WorkerBackend::InThread,
        ),
        ..Default::default()
    });
    fixture.ccx.lock().await.app = fixture.app.clone();
    fixture
}

#[tokio::test]
async fn running_child_python_call_proceeds_after_parent_approval() {
    let fixture = python_fixture().await;
    #[cfg(windows)]
    refact_lsp::tools::tool_shell::configure_ci_powershell_cache(
        &fixture.app.paths.cache_dir,
        &fixture.app.paths.config_dir,
    )
    .await;
    let (task, operation, pending) = child_python_waiting_for_parent(&fixture).await;
    fixture
        .app
        .agent_approvals
        .decide_with_reason(
            "parent",
            fixture.generation,
            &pending.id,
            true,
            None,
            crate::agents::approval::now_ms(),
        )
        .unwrap();
    let mut task = task;
    let messages = match tokio::time::timeout(std::time::Duration::from_secs(20), &mut task).await {
        Ok(result) => result.unwrap().unwrap(),
        Err(error) => {
            let diagnostics = approved_child_diagnostics(&fixture.app).await;
            fixture.execution.cancel();
            task.abort();
            let _ = task.await;
            panic!("approved nested call never ran: {error}; {diagnostics}");
        }
    };
    drop(operation);
    let extra = python_extra(&messages);
    assert_eq!(extra["status"], "completed", "{extra}");
    assert_eq!(extra["calls"][0]["status"], "ok", "{extra}");
    assert_eq!(extra["calls"][0]["approval"], "allowed", "{extra}");
    assert!(!fixture.execution.is_cancelled());
}

#[tokio::test]
async fn child_python_waiting_for_parent_ends_on_stop_and_on_agent_cancel() {
    for cancel_agent in [false, true] {
        let fixture = python_fixture().await;
        let (task, operation, pending) = child_python_waiting_for_parent(&fixture).await;
        if cancel_agent {
            fixture.execution.cancel();
        } else {
            fixture
                .app
                .python_tool
                .stop_run("subchat-approval-test", "python-child")
                .unwrap();
        }
        let messages = tokio::time::timeout(std::time::Duration::from_secs(10), task)
            .await
            .expect("waiting nested call did not end")
            .unwrap()
            .unwrap();
        drop(operation);
        let extra = python_extra(&messages);
        assert_eq!(extra["status"], "cancelled", "{extra}");
        assert_eq!(extra["calls"][0]["approval"], "cancelled", "{extra}");
        assert!(matches!(
            fixture
                .app
                .agent_approvals
                .wait_now(&pending.id, crate::agents::approval::now_ms()),
            Ok(refact_work_core::ApprovalDecision::Cancelled)
        ));
    }
}
