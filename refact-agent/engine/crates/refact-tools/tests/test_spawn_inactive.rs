//! With core's `test-support` compiled in but test mode never switched on, the synthetic
//! `test_spawn` subagent does not exist: a launch that names it is refused like any unknown config,
//! as in a release build. This binary never calls `refact_lsp::test_mode::activate()` and builds no
//! test context (which would), so it sees what an engine started by an end-to-end test sees.

use std::sync::Arc;

use refact_agents_rt::agents::spawn::{
    spawn_background_agent, NotifyParent, SpawnRequest, SpawnWorktreeMode,
};
use refact_lsp::agents::types::BgAgentKind;
use refact_lsp::app_state::AppState;
use refact_lsp::chat::types::ChatSession;
use refact_lsp::global_context::{create_global_context, CommandLine};
use refact_lsp::yaml_configs::mode_scope::{
    committed_subagent_config, ModeScope, CHAT_SCOPE_UNAVAILABLE,
};

const PARENT: &str = "test-spawn-inactive-parent";

fn request(config_name: &str) -> SpawnRequest {
    SpawnRequest {
        parent_inherited_launch: None,
        native_supervision_guard: None,
        kind: BgAgentKind::Subagent,
        parent_chat_id: PARENT.to_string(),
        parent_root_chat_id: Some(PARENT.to_string()),
        parent_tool_call_id: None,
        config_name: config_name.to_string(),
        title: "Inactive test mode".to_string(),
        prompt: "Report the launch".to_string(),
        initial_context_messages: Vec::new(),
        history_source_model: None,
        custom_instructions: None,
        tools: None,
        target_files: Vec::new(),
        max_steps: 10,
        model: "openai/gpt-4o".to_string(),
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

#[tokio::test(flavor = "multi_thread")]
async fn without_activation_test_spawn_is_an_unknown_config() {
    // A production-mode context (test mode stays inactive) with the builtin tools, the
    // background-agent runtime, the integrations runtime and Buddy installed (this crate depends on
    // neither the Python tool runtime nor the HTTP server) and a parent chat that may launch
    // subagents.
    refact_tools::install();
    refact_agents_rt::install();
    refact_integrations_rt::install();
    refact_features::install();
    refact_buddy::install();
    let work = tempfile::tempdir().unwrap();
    let cmdline = CommandLine::from_iter_safe(["test-spawn-inactive", "--no-scheduler"]).unwrap();
    let (gcx, _shutdown) = create_global_context(
        work.path().join("cache"),
        work.path().join("config"),
        cmdline,
    )
    .await
    .unwrap();
    let mut app = AppState::from_gcx(gcx).await;
    // Keep the synthetic parent out of the session map read by production background tasks.
    // Its admission explicitly binds it to the global registry this fixture starts with.
    app.chat.sessions = refact_lsp::chat::create_sessions_map();
    let mut parent = ChatSession::new(PARENT.to_string());
    parent.thread.mode = "agent".into();
    parent.thread.model = "openai/gpt-4o".into();
    parent.thread.admission_scope = Some(refact_chat_api::AdmissionScope::Global);
    let parent = Arc::new(tokio::sync::Mutex::new(parent));
    app.chat
        .sessions
        .write()
        .await
        .insert(PARENT.to_string(), parent.clone());
    assert!(!refact_lsp::test_mode::active());
    // Join the full registry load started by the startup modes publication.
    app.gcx.committed_registries.settle().await;
    assert!(
        committed_subagent_config(&app.gcx, &ModeScope::Global, "code_edit", None)
            .await
            .and_then(|config| config.messages.system_prompt)
            .is_some(),
        "the real global registry must resolve a shipped config before testing unknown names"
    );

    // Queue the launch's initial owner read first, then a competing reader. Tokio's
    // FIFO mutex hands the lock to the competitor when the initial read releases it,
    // before guarded scope resolution can try to acquire it again.
    let guard = parent.lock().await;
    let mut launch = std::pin::pin!(spawn_background_agent(app.clone(), request("test_spawn")));
    assert!(futures::poll!(launch.as_mut()).is_pending());
    let mut competitor = std::pin::pin!(parent.lock());
    assert!(futures::poll!(competitor.as_mut()).is_pending());
    drop(guard);
    let std::task::Poll::Ready(Err(error)) = futures::poll!(launch.as_mut()) else {
        panic!("launch must refuse a busy parent scope without waiting");
    };
    assert_eq!(error, CHAT_SCOPE_UNAVAILABLE);
    drop(competitor.await);

    // `test_spawn` is refused exactly like a config that does not exist.
    for config_name in ["test_spawn", "no_such_subagent"] {
        let error = spawn_background_agent(app.clone(), request(config_name))
            .await
            .err()
            .unwrap_or_else(|| panic!("launching {config_name} must be refused"));
        assert_eq!(error, format!("subagent config '{config_name}' not found"));
    }
    assert!(app.agents.list_all().await.is_empty());
}
