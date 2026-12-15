use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use refact_chat_api::PythonApprovalDecisionKind as Decision;
use serde_json::{json, Value};

use crate::app_state::AppState;
use crate::call_validation::{ChatMessage, ContextEnum};
use crate::tools::tools_description::Tool;

const BUDGET: Duration = Duration::from_secs(60);

/// The test chat as a person left it: its current turn started with a typed message (A2).
pub(super) async fn fixture() -> (
    tempfile::TempDir,
    AppState,
    Arc<tokio::sync::Mutex<crate::at_commands::at_commands::AtCommandsContext>>,
) {
    let fixture = crate::tools::tool_python::tests::fixture().await;
    commit_agent_policy(&fixture.1, &fixture.0.path().join("project")).await;
    latch(
        &fixture.1,
        "typed",
        json!({"type":"user_message","content":"hi"}),
    )
    .await;
    fixture
}

/// Give configuration tests the same committed Agent policy a project chat uses.
pub(super) async fn commit_agent_policy(app: &AppState, root: &std::path::Path) {
    use crate::yaml_configs::customization_registry::tests::commit_project_registry;
    use crate::yaml_configs::mode_scope::{chat_mode_scope, ModeScope};

    let root = dunce::canonicalize(root).unwrap();
    commit_project_registry(&app.gcx, &root).await;
    let scope = ModeScope::Project(root);
    let thread = session(app).await.lock().await.thread.clone();
    assert_eq!(chat_mode_scope(&app.gcx, &thread), Some(scope));
    assert!(
        crate::tools::tool_python::mode_confirm_rules(app, &thread, "agent", Some("model"))
            .await
            .is_some()
    );
}

/// Latches the origin `command` (with request id `request_id`) gives the test chat's turn, the
/// way the queue does when it takes the command.
pub(super) async fn latch(app: &AppState, request_id: &str, command: Value) {
    let request = crate::chat::test_command_request(request_id, command);
    crate::chat::queue::latch_turn_origin(&mut *session(app).await.lock().await, &request);
}

pub(super) fn coordination(dir: &tempfile::TempDir, yaml: &str) {
    std::fs::write(dir.path().join("project/.refact/coordination.yaml"), yaml).unwrap();
}

pub(super) async fn run(app: &AppState, code: &str) -> ChatMessage {
    let ccx = Arc::new(tokio::sync::Mutex::new(
        crate::at_commands::at_commands::AtCommandsContext::new_from_app(
            app.clone(),
            16384,
            20,
            false,
            vec![],
            "python-test".into(),
            None,
            "model".into(),
            None,
            None,
        )
        .await,
    ));
    run_ccx(ccx, code).await
}

pub(super) async fn run_ccx(
    ccx: Arc<tokio::sync::Mutex<crate::at_commands::at_commands::AtCommandsContext>>,
    code: &str,
) -> ChatMessage {
    let mut changes = ccx
        .lock()
        .await
        .app
        .python_tool
        .registry
        .workspace_changes()
        .0
        .subscribe();
    let (_, messages) = tokio::time::timeout(
        BUDGET,
        crate::tools::tool_python::ToolPython::default().tool_execute(
            ccx,
            &uuid::Uuid::new_v4().to_string(),
            &HashMap::from([("code".into(), json!(code))]),
        ),
    )
    .await
    .expect("python run exceeded its budget")
    .unwrap();
    let message = match messages.into_iter().next().unwrap() {
        ContextEnum::ChatMessage(m) => m,
        _ => panic!("expected a message"),
    };
    let run_dir = std::path::Path::new(message.extra["python"]["run_dir"].as_str().unwrap());
    let result = run_dir.join("result.json");
    tokio::time::timeout(BUDGET, async {
        while !result.exists() {
            match changes.recv().await {
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => (),
                Err(error) => panic!("workspace publication closed: {error}"),
            }
        }
    })
    .await
    .expect("run output publication exceeded its budget");
    message
}

pub(super) fn result(m: &ChatMessage) -> Value {
    let text = std::fs::read_to_string(
        std::path::Path::new(m.extra["python"]["run_dir"].as_str().unwrap()).join("result.json"),
    )
    .unwrap();
    serde_json::from_str(&text).unwrap()
}

pub(super) async fn session(
    app: &AppState,
) -> Arc<tokio::sync::Mutex<crate::chat::types::ChatSession>> {
    app.chat.sessions.read().await["python-test"].clone()
}

/// Spawns a run and returns its handle; the caller decides approvals.
pub(super) fn spawn(app: &AppState, code: &str) -> tokio::task::JoinHandle<ChatMessage> {
    let app = app.clone();
    let code = code.to_string();
    tokio::spawn(async move { run(&app, &code).await })
}

pub(super) async fn next_request(
    app: &AppState,
    task: &tokio::task::JoinHandle<ChatMessage>,
) -> refact_chat_api::PythonApprovalRequest {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(request) = session(app)
                .await
                .lock()
                .await
                .runtime
                .python_approvals
                .first()
            {
                break request.clone();
            }
            assert!(!task.is_finished(), "run ended without asking");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("no approval request")
}

pub(super) async fn decide(app: &AppState, id: &str, decision: Decision) -> Result<(), String> {
    app.python_tool
        .approvals
        .decide(app, "python-test", id, decision)
        .await
}

pub(super) async fn finish(task: tokio::task::JoinHandle<ChatMessage>) -> ChatMessage {
    tokio::time::timeout(BUDGET, task)
        .await
        .expect("run did not finish")
        .unwrap()
}

pub(super) fn preview_gate(
    app: &AppState,
) -> (
    tokio::sync::oneshot::Receiver<refact_chat_api::PythonEngineRequest>,
    tokio::sync::oneshot::Sender<()>,
) {
    let (preview_tx, preview_rx) = tokio::sync::oneshot::channel();
    let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
    let replaced = super::dispatch::PREVIEW_GATES.lock().unwrap().insert(
        Arc::as_ptr(&app.python_tool) as usize,
        (preview_tx, resume_rx),
    );
    assert!(replaced.is_none());
    (preview_rx, resume_tx)
}

pub(super) async fn planned(
    app: &AppState,
    code: &str,
    apply: bool,
) -> (refact_chat_api::PythonEngineRequest, ChatMessage) {
    let (preview, resume) = preview_gate(app);
    let task = spawn(app, code);
    let preview = tokio::time::timeout(BUDGET, preview)
        .await
        .expect("no change preview")
        .unwrap();
    if apply {
        resume.send(()).unwrap();
    } else {
        drop(resume);
    }
    let result = finish(task).await;
    assert_eq!(
        result.extra["python"]["calls"][0]["approval"],
        if apply { "not_needed" } else { "cancelled" }
    );
    (preview, result)
}

mod agents_fns;
mod chat;
mod chat_changes;
mod chat_patch;
mod chats;
mod chats_changes;
mod chats_create;
mod chats_delete;
mod chats_lifecycle;
mod chats_params;
mod chats_patch;
mod chats_risky;
mod chats_turns;
mod config_changes;
mod config_fns;
mod config_risky;
mod group_b;
mod group_b_agents;
mod misc_fns;
mod models_providers;
mod pipeline;
mod project_fns;
mod safety;
mod settings_fns;
mod system_fns;
