//! Outside test mode missing review, apps and the scheduler are a wiring bug, not "no review, no
//! app, no schedule": every query that reaches the seam without them panics with
//! `FEATURES_NOT_INSTALLED` instead of answering as if they were absent, while functions that act
//! keep returning that error. This binary installs what the binary installs at or below this crate
//! except refact-features itself, never calls `refact_lsp::test_mode::activate()` and builds no
//! test context (which would), so it sees what an engine that skipped `refact_features::install()`
//! would see past the startup check.

use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use futures::FutureExt;
use refact_lsp::agents::spawn_request::{NotifyParent, SpawnRequest, SpawnWorktreeMode};
use refact_lsp::agents::types::{BackgroundAgent, BgAgentKind};
use refact_lsp::app_state::AppState;
use refact_lsp::at_commands::at_commands::AtCommandsContext;
use refact_lsp::call_validation::ChatToolCall;
use refact_lsp::chat::types::ChatSession;
use refact_lsp::global_context::{create_global_context, CommandLine};
use refact_lsp::tool_jobs::{JobBinding, JobReceipt, JobStatus};
use refact_lsp::wiring::features::{self, FEATURES_NOT_INSTALLED};
use refact_runtime_api::event_bus::{Scope, Topic, TopicKey};
use serde_json::json;
use tokio::sync::Mutex as AMutex;

fn message(panic: Box<dyn std::any::Any + Send>) -> String {
    panic
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| panic.downcast_ref::<&str>().map(|text| text.to_string()))
        .unwrap_or_default()
}

/// `query` must panic with the seam's refusal instead of answering.
async fn assert_refused<T>(name: &str, query: impl std::future::Future<Output = T>) {
    let refusal = match AssertUnwindSafe(query).catch_unwind().await {
        Ok(_) => panic!("{name} answered without refact-features outside test mode"),
        Err(panic) => message(panic),
    };
    assert!(
        refusal.contains(FEATURES_NOT_INSTALLED),
        "{name}: {refusal}"
    );
    assert!(refusal.contains("only in test mode"), "{name}: {refusal}");
}

fn launch() -> SpawnRequest {
    SpawnRequest {
        parent_inherited_launch: None,
        native_supervision_guard: None,
        kind: BgAgentKind::Subagent,
        parent_chat_id: "chat".to_string(),
        parent_root_chat_id: Some("chat".to_string()),
        parent_tool_call_id: None,
        config_name: "explore".to_string(),
        title: "Launch".to_string(),
        prompt: "Report the launch".to_string(),
        initial_context_messages: Vec::new(),
        history_source_model: None,
        custom_instructions: None,
        tools: None,
        target_files: Vec::new(),
        max_steps: 10,
        model: "model".to_string(),
        model_type: None,
        context_tokens_cap: None,
        goal: None,
        plan: None,
        deliverable: None,
        profile: None,
        worktree_mode: SpawnWorktreeMode::Inherit,
        parent_subchat_tx: None,
        parent_worktree: None,
        parent_task_meta: None,
        subchat_depth: 0,
        notify_parent: NotifyParent::Silent,
        completion_push: Default::default(),
    }
}

fn launched() -> BackgroundAgent {
    serde_json::from_value(json!({
        "schema_version": 1,
        "agent_id": "agent",
        "parent_chat_id": "chat",
        "kind": "subagent",
        "config_name": "explore",
        "title": "Launch",
        "prompt": "Report the launch",
        "target_files": [],
        "status": "running",
        "step_count": 0,
        "edited_files": [],
        "model": "model",
        "created_at": "2026-01-01T00:00:00Z",
        "last_update_at": "2026-01-01T00:00:00Z",
        "change_seq": 0,
    }))
    .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn queries_without_the_features_panic_outside_test_mode() {
    // Everything the binary installs that this crate's tests can reach, except refact-features (the
    // Python tool runtime and the builtin tools sit above it).
    refact_integrations_rt::install();
    assert!(features::hooks().is_none());
    assert!(!refact_lsp::test_mode::active());

    let work = tempfile::tempdir().unwrap();
    let cmdline =
        CommandLine::from_iter_safe(["features-uninstalled-outside-test-mode", "--no-scheduler"])
            .unwrap();
    let (gcx, _shutdown) = create_global_context(
        work.path().join("cache"),
        work.path().join("config"),
        cmdline,
    )
    .await
    .unwrap();
    let app = AppState::from_gcx(gcx.clone()).await;
    let ccx = Arc::new(AMutex::new(
        AtCommandsContext::new(
            gcx.clone(),
            4096,
            1,
            false,
            Vec::new(),
            "chat".to_string(),
            None,
            "model".to_string(),
            None,
            None,
        )
        .await,
    ));
    let call: ChatToolCall = serde_json::from_value(json!({
        "id": "call",
        "type": "function",
        "function": {"name": "schedule", "arguments": "{}"},
    }))
    .unwrap();
    let args = HashMap::new();
    let key = TopicKey {
        topic: Topic::SchedulerCron,
        scope: Scope::project("project"),
    };
    let mut session = ChatSession::new("chat".to_string());

    // Every query of the seam.
    assert_refused(
        "prepare_review_readiness",
        features::prepare_review_readiness(&app, "chat", "nonce"),
    )
    .await;
    assert_refused(
        "shutdown_review_readiness",
        features::shutdown_review_readiness(gcx.clone()),
    )
    .await;
    assert_refused(
        "verify_review_child_binding",
        features::verify_review_child_binding(&app, "chat"),
    )
    .await;
    assert_refused(
        "review_has_candidate",
        features::review_has_candidate(work.path().into(), "chat"),
    )
    .await;
    assert_refused(
        "review_context_for_chat",
        features::review_context_for_chat(&app, "chat"),
    )
    .await;
    assert_refused(
        "is_pinned_review_launch",
        features::is_pinned_review_launch(&app, work.path(), "chat", None),
    )
    .await;
    let (request, record) = (launch(), launched());
    assert_refused(
        "record_accepted_review_launch",
        features::record_accepted_review_launch(&app, &request, &record),
    )
    .await;
    assert_refused("app_binding_workspace_changed", async {
        features::app_binding_workspace_changed("chat")
    })
    .await;
    assert_refused("shutdown_apps", features::shutdown_apps(gcx.clone())).await;
    assert_refused("accept_automation_approval", async {
        features::accept_automation_approval(&mut session, "call")
    })
    .await;
    assert_refused(
        "inspect_automation_approval",
        features::inspect_automation_approval(&ccx, &call, &args),
    )
    .await;
    assert_refused("spawn_scheduler", features::spawn_scheduler(gcx.clone())).await;
    assert_refused("spawn_session_scheduler", async {
        features::spawn_session_scheduler(gcx.clone())
    })
    .await;
    assert_refused("validate_topic", async { features::validate_topic(&key) }).await;
    assert_refused("start_topics", async { features::start_topics(&gcx) }).await;

    // Functions that act keep failing with their error.
    let receipt = JobReceipt {
        job_id: "readiness".into(),
        binding: JobBinding {
            scoped_authorization: None,
            scope_keys: Vec::new(),
            chat_id: "chat".into(),
            tool_call_id: String::new(),
            tool_name: "review_readiness".into(),
            model: String::new(),
            turn_id: "nonce".into(),
        },
        status: JobStatus::Running,
        result_url: String::new(),
        cancel_url: String::new(),
    };
    assert_eq!(
        features::wait_for_review_readiness(&app, "chat", &receipt, "nonce").await,
        Err(FEATURES_NOT_INSTALLED.to_string())
    );
    assert_eq!(
        features::is_shell_schedule(&ccx, &serde_json::Map::new()).await,
        Err(FEATURES_NOT_INSTALLED.to_string())
    );
    assert_eq!(
        features::set_schedule_enabled(ccx.clone(), "schedule", false).await,
        Err(FEATURES_NOT_INSTALLED.to_string())
    );
    assert!(!refact_lsp::test_mode::active());
}
