//! A second implementation of the review/apps/scheduler hooks must not replace or silently join
//! the installed one. The hooks live in a process-wide `OnceLock`, so this check has a process of
//! its own.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use refact_lsp::agents::spawn_request::SpawnRequest;
use refact_lsp::agents::types::BackgroundAgent;
use refact_lsp::app_state::AppState;
use refact_lsp::at_commands::at_commands::AtCommandsContext;
use refact_lsp::call_validation::{ChatMessage, ChatToolCall};
use refact_lsp::chat::types::ChatSession;
use refact_lsp::global_context::GlobalContext;
use refact_lsp::tool_jobs::JobReceipt;
use refact_lsp::wiring::features::{hooks, install, FeatureHooks};
use refact_lsp::worktrees::types::WorktreeMeta;
use refact_runtime_api::event_bus::{ErrorCode, Scope, Topic, TopicKey};
use serde_json::Value;
use tokio::sync::Mutex as AMutex;
use tokio::task::JoinHandle;

/// A zero-sized implementation, like the real one: an address comparison could not tell them
/// apart. It refuses every topic, so the test can tell which one answers.
struct Other;

#[async_trait::async_trait]
impl FeatureHooks for Other {
    async fn prepare_review_readiness(
        &self,
        _app: &AppState,
        _chat_id: &str,
        _turn_nonce: &str,
    ) -> Result<Option<JobReceipt>, String> {
        Err("other hooks".into())
    }

    async fn wait_for_review_readiness(
        &self,
        _app: &AppState,
        _chat_id: &str,
        _receipt: &JobReceipt,
        _turn_nonce: &str,
    ) -> Result<(), String> {
        Err("other hooks".into())
    }

    async fn shutdown_review_readiness(&self, _gcx: Arc<GlobalContext>) -> Result<(), String> {
        Err("other hooks".into())
    }

    async fn verify_review_child_binding(
        &self,
        _app: &AppState,
        _chat_id: &str,
    ) -> Result<(), String> {
        Err("other hooks".into())
    }

    async fn review_has_candidate(&self, _root: PathBuf, _chat_id: &str) -> Result<bool, String> {
        Err("other hooks".into())
    }

    async fn review_context_for_chat(
        &self,
        _app: &AppState,
        _chat_id: &str,
    ) -> Result<Option<ChatMessage>, String> {
        Err("other hooks".into())
    }

    async fn is_pinned_review_launch(
        &self,
        _app: &AppState,
        _root: &Path,
        _owner: &str,
        _worktree: Option<&WorktreeMeta>,
    ) -> Result<bool, String> {
        Err("other hooks".into())
    }

    async fn record_accepted_review_launch(
        &self,
        _app: &AppState,
        _req: &SpawnRequest,
        _record: &BackgroundAgent,
    ) -> Result<(), String> {
        Err("other hooks".into())
    }

    fn app_binding_workspace_changed(&self, _chat_id: &str) {}

    async fn shutdown_apps(&self, _gcx: Arc<GlobalContext>) {}

    fn accept_automation_approval(
        &self,
        _session: &mut ChatSession,
        _id: &str,
    ) -> Result<(), String> {
        Err("other hooks".into())
    }

    async fn inspect_automation_approval(
        &self,
        _ccx: &Arc<AMutex<AtCommandsContext>>,
        _call: &ChatToolCall,
        _args: &HashMap<String, Value>,
    ) -> Result<bool, String> {
        Err("other hooks".into())
    }

    async fn is_shell_schedule(
        &self,
        _ccx: &Arc<AMutex<AtCommandsContext>>,
        _args: &serde_json::Map<String, Value>,
    ) -> Result<bool, String> {
        Err("other hooks".into())
    }

    async fn set_schedule_enabled(
        &self,
        _ccx: Arc<AMutex<AtCommandsContext>>,
        _id: &str,
        _enabled: bool,
    ) -> Result<Value, String> {
        Err("other hooks".into())
    }

    async fn spawn_scheduler(&self, _gcx: Arc<GlobalContext>) -> Vec<JoinHandle<()>> {
        Vec::new()
    }

    fn spawn_session_scheduler(&self, _gcx: Arc<GlobalContext>) -> JoinHandle<()> {
        unreachable!("never started in this test")
    }

    fn validate_topic(&self, _key: &TopicKey) -> Result<(), ErrorCode> {
        Err(ErrorCode::UnsupportedTopic)
    }

    fn start_topics(&self, _gcx: &Arc<GlobalContext>) {}
}

static OTHER: Other = Other;

#[test]
fn installing_hooks_of_another_type_panics_and_keeps_the_first() {
    refact_features::install();
    refact_features::install();
    let refused = std::panic::catch_unwind(|| install(&OTHER));
    let message = refused.expect_err("a second hooks type must be refused");
    let message = message
        .downcast_ref::<String>()
        .cloned()
        .unwrap_or_default();
    assert!(
        message.contains("different review/apps/scheduler hooks"),
        "{message}"
    );
    assert!(message.contains("Other"), "{message}");
    // The first hooks stay: they accept a scheduler topic key, `Other` refuses every topic.
    let key = TopicKey {
        topic: Topic::SchedulerCron,
        scope: Scope::project("project"),
    };
    assert_eq!(hooks().unwrap().validate_topic(&key), Ok(()));
    assert_eq!(refact_lsp::wiring::features::require_installed(), Ok(()));
    // The routes moved out of `make_v1_router` are registered once.
    let registered = refact_lsp::wiring::http::registered();
    assert_eq!(
        registered
            .iter()
            .filter(|name| **name == "refact-features")
            .count(),
        1,
        "{registered:?}"
    );
}
