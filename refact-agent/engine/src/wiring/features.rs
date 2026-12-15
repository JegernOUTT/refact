//! The review, apps and scheduler seam.
//!
//! Review (the review workspace, its readiness preflight and launch rules), supervised apps and
//! the cron/automation scheduler live in `refact-features`, a crate above this one. Core keeps the
//! state those subsystems hang off (chat sessions, `GlobalContext`, the tool catalog) and calls
//! them here: chat preparation and generation, agent launches, the approval paths, background
//! tasks, the event bus and shutdown. `refact_features::install()` installs the hooks before the
//! engine starts; every binary calls it and `run_engine` refuses to start without it.
//!
//! Without installed hooks the subsystems do not exist: no chat is bound to a review, no app
//! runtime or schedule exists and their topics are unsupported. The forwarders below answer that
//! way only in test mode (core's own unit tests, fixtures that switched test mode on); anywhere
//! else they panic, since the startup check should have stopped the engine (see
//! [`super::uninstalled_fallback`]). Calls that need the subsystem to act fail with
//! [`FEATURES_NOT_INSTALLED`] in any mode.

use std::any::TypeId;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use refact_runtime_api::event_bus::{ErrorCode, TopicKey};
use serde_json::Value;
use tokio::sync::Mutex as AMutex;
use tokio::task::JoinHandle;

use crate::agents::spawn_request::SpawnRequest;
use crate::agents::types::BackgroundAgent;
use crate::app_state::AppState;
use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::{ChatMessage, ChatToolCall};
use crate::chat::types::ChatSession;
use crate::global_context::GlobalContext;
use crate::tool_jobs::JobReceipt;
use crate::worktrees::types::WorktreeMeta;

/// The error of a call that needs review, apps or the scheduler in an engine without them.
pub const FEATURES_NOT_INSTALLED: &str = "review, apps and the scheduler are not installed in \
    this engine (refact_features::install() was not called)";

/// What `refact-features` provides to core.
#[async_trait]
pub trait FeatureHooks: Send + Sync + 'static {
    /// Starts the Review preflight of a turn; `None` when there is nothing to wait for.
    async fn prepare_review_readiness(
        &self,
        app: &AppState,
        chat_id: &str,
        turn_nonce: &str,
    ) -> Result<Option<JobReceipt>, String>;

    /// Waits until the preflight behind `receipt` settles.
    async fn wait_for_review_readiness(
        &self,
        app: &AppState,
        chat_id: &str,
        receipt: &JobReceipt,
        turn_nonce: &str,
    ) -> Result<(), String>;

    /// Closes Review readiness admission and joins its owners.
    async fn shutdown_review_readiness(&self, gcx: Arc<GlobalContext>) -> Result<(), String>;

    /// Checks that a review child chat still runs in its accepted checkout.
    async fn verify_review_child_binding(
        &self,
        app: &AppState,
        chat_id: &str,
    ) -> Result<(), String>;

    /// Whether `chat_id` owns a review of `root` with a current candidate.
    async fn review_has_candidate(&self, root: PathBuf, chat_id: &str) -> Result<bool, String>;

    /// The Review context message of a review chat.
    async fn review_context_for_chat(
        &self,
        app: &AppState,
        chat_id: &str,
    ) -> Result<Option<ChatMessage>, String>;

    /// Whether a launch into `worktree` is pinned to a review run.
    async fn is_pinned_review_launch(
        &self,
        app: &AppState,
        root: &Path,
        owner: &str,
        worktree: Option<&WorktreeMeta>,
    ) -> Result<bool, String>;

    /// Records an accepted launch from a review checkout as a review run.
    async fn record_accepted_review_launch(
        &self,
        app: &AppState,
        req: &SpawnRequest,
        record: &BackgroundAgent,
    ) -> Result<(), String>;

    /// A chat's app workspace bindings changed.
    fn app_binding_workspace_changed(&self, chat_id: &str);

    /// Stops the app runtimes of this engine and settles the scheduler owner starts it asked for
    /// (engine shutdown, after the shutdown flag is raised).
    async fn shutdown_apps(&self, gcx: Arc<GlobalContext>);

    /// Records the user's decision on an exact automation approval call.
    fn accept_automation_approval(&self, session: &mut ChatSession, id: &str)
        -> Result<(), String>;

    /// Whether `call` is an exact automation approval that needs a human decision.
    async fn inspect_automation_approval(
        &self,
        ccx: &Arc<AMutex<AtCommandsContext>>,
        call: &ChatToolCall,
        args: &HashMap<String, Value>,
    ) -> Result<bool, String>;

    /// Whether a `schedule` call creates or changes a shell command schedule.
    async fn is_shell_schedule(
        &self,
        ccx: &Arc<AMutex<AtCommandsContext>>,
        args: &serde_json::Map<String, Value>,
    ) -> Result<bool, String>;

    /// Pauses or resumes a schedule.
    async fn set_schedule_enabled(
        &self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        id: &str,
        enabled: bool,
    ) -> Result<Value, String>;

    /// The scheduler runners of an engine: the session store and the active project's.
    async fn spawn_scheduler(&self, gcx: Arc<GlobalContext>) -> Vec<JoinHandle<()>>;

    /// The session-store runner alone, for engines without a project.
    fn spawn_session_scheduler(&self, gcx: Arc<GlobalContext>) -> JoinHandle<()>;

    /// Validates a key of a topic these subsystems publish.
    fn validate_topic(&self, key: &TopicKey) -> Result<(), ErrorCode>;

    /// Starts the producers of these subsystems' topics.
    fn start_topics(&self, gcx: &Arc<GlobalContext>);
}

/// The installed hooks and the type that implements them.
static HOOKS: OnceLock<(TypeId, &'static dyn FeatureHooks)> = OnceLock::new();

/// Installs review, apps and the scheduler. Installing hooks of the same type again does
/// nothing; hooks of a different type are a wiring bug and panic.
pub fn install<H: FeatureHooks>(hooks: &'static H) {
    let hooks: &'static dyn FeatureHooks = hooks;
    let (installed, _) = *HOOKS.get_or_init(|| (TypeId::of::<H>(), hooks));
    assert!(
        installed == TypeId::of::<H>(),
        "different review/apps/scheduler hooks are already installed; refusing {}",
        std::any::type_name::<H>()
    );
}

/// The installed hooks, if any.
pub fn hooks() -> Option<&'static dyn FeatureHooks> {
    HOOKS.get().map(|(_, hooks)| *hooks)
}

/// Fails unless review, apps and the scheduler are installed.
pub fn require_installed() -> Result<(), String> {
    match hooks() {
        Some(_) => Ok(()),
        None => Err(
            "refusing to start: review, apps and the scheduler are not installed; call \
            refact_features::install() before starting the engine"
                .into(),
        ),
    }
}

/// The answer of a forwarder for subsystems that are not installed: allowed only in test mode,
/// see [`super::uninstalled_fallback`].
#[track_caller]
fn uninstalled_fallback() {
    super::uninstalled_fallback("features", FEATURES_NOT_INSTALLED);
}

pub async fn prepare_review_readiness(
    app: &AppState,
    chat_id: &str,
    turn_nonce: &str,
) -> Result<Option<JobReceipt>, String> {
    match hooks() {
        Some(hooks) => {
            hooks
                .prepare_review_readiness(app, chat_id, turn_nonce)
                .await
        }
        None => {
            uninstalled_fallback();
            Ok(None)
        }
    }
}

pub async fn wait_for_review_readiness(
    app: &AppState,
    chat_id: &str,
    receipt: &JobReceipt,
    turn_nonce: &str,
) -> Result<(), String> {
    match hooks() {
        Some(hooks) => {
            hooks
                .wait_for_review_readiness(app, chat_id, receipt, turn_nonce)
                .await
        }
        None => Err(FEATURES_NOT_INSTALLED.into()),
    }
}

pub async fn shutdown_review_readiness(gcx: Arc<GlobalContext>) -> Result<(), String> {
    match hooks() {
        Some(hooks) => hooks.shutdown_review_readiness(gcx).await,
        None => {
            uninstalled_fallback();
            Ok(())
        }
    }
}

pub async fn verify_review_child_binding(app: &AppState, chat_id: &str) -> Result<(), String> {
    match hooks() {
        Some(hooks) => hooks.verify_review_child_binding(app, chat_id).await,
        None => {
            uninstalled_fallback();
            Ok(())
        }
    }
}

pub async fn review_has_candidate(root: PathBuf, chat_id: &str) -> Result<bool, String> {
    match hooks() {
        Some(hooks) => hooks.review_has_candidate(root, chat_id).await,
        None => {
            uninstalled_fallback();
            Ok(false)
        }
    }
}

pub async fn review_context_for_chat(
    app: &AppState,
    chat_id: &str,
) -> Result<Option<ChatMessage>, String> {
    match hooks() {
        Some(hooks) => hooks.review_context_for_chat(app, chat_id).await,
        None => {
            uninstalled_fallback();
            Ok(None)
        }
    }
}

pub async fn is_pinned_review_launch(
    app: &AppState,
    root: &Path,
    owner: &str,
    worktree: Option<&WorktreeMeta>,
) -> Result<bool, String> {
    match hooks() {
        Some(hooks) => {
            hooks
                .is_pinned_review_launch(app, root, owner, worktree)
                .await
        }
        None => {
            uninstalled_fallback();
            Ok(false)
        }
    }
}

pub async fn record_accepted_review_launch(
    app: &AppState,
    req: &SpawnRequest,
    record: &BackgroundAgent,
) -> Result<(), String> {
    match hooks() {
        Some(hooks) => hooks.record_accepted_review_launch(app, req, record).await,
        None => {
            uninstalled_fallback();
            Ok(())
        }
    }
}

pub fn app_binding_workspace_changed(chat_id: &str) {
    match hooks() {
        Some(hooks) => hooks.app_binding_workspace_changed(chat_id),
        None => uninstalled_fallback(),
    }
}

pub async fn shutdown_apps(gcx: Arc<GlobalContext>) {
    match hooks() {
        Some(hooks) => hooks.shutdown_apps(gcx).await,
        None => uninstalled_fallback(),
    }
}

pub fn accept_automation_approval(session: &mut ChatSession, id: &str) -> Result<(), String> {
    match hooks() {
        Some(hooks) => hooks.accept_automation_approval(session, id),
        None => {
            uninstalled_fallback();
            Ok(())
        }
    }
}

pub async fn inspect_automation_approval(
    ccx: &Arc<AMutex<AtCommandsContext>>,
    call: &ChatToolCall,
    args: &HashMap<String, Value>,
) -> Result<bool, String> {
    match hooks() {
        Some(hooks) => hooks.inspect_automation_approval(ccx, call, args).await,
        None => {
            uninstalled_fallback();
            Ok(false)
        }
    }
}

pub async fn is_shell_schedule(
    ccx: &Arc<AMutex<AtCommandsContext>>,
    args: &serde_json::Map<String, Value>,
) -> Result<bool, String> {
    match hooks() {
        Some(hooks) => hooks.is_shell_schedule(ccx, args).await,
        None => Err(FEATURES_NOT_INSTALLED.into()),
    }
}

pub async fn set_schedule_enabled(
    ccx: Arc<AMutex<AtCommandsContext>>,
    id: &str,
    enabled: bool,
) -> Result<Value, String> {
    match hooks() {
        Some(hooks) => hooks.set_schedule_enabled(ccx, id, enabled).await,
        None => Err(FEATURES_NOT_INSTALLED.into()),
    }
}

pub async fn spawn_scheduler(gcx: Arc<GlobalContext>) -> Vec<JoinHandle<()>> {
    match hooks() {
        Some(hooks) => hooks.spawn_scheduler(gcx).await,
        None => {
            uninstalled_fallback();
            Vec::new()
        }
    }
}

pub fn spawn_session_scheduler(gcx: Arc<GlobalContext>) -> Option<JoinHandle<()>> {
    match hooks() {
        Some(hooks) => Some(hooks.spawn_session_scheduler(gcx)),
        None => {
            uninstalled_fallback();
            None
        }
    }
}

pub fn validate_topic(key: &TopicKey) -> Result<(), ErrorCode> {
    match hooks() {
        Some(hooks) => hooks.validate_topic(key),
        None => {
            uninstalled_fallback();
            Err(ErrorCode::UnsupportedTopic)
        }
    }
}

pub fn start_topics(gcx: &Arc<GlobalContext>) {
    match hooks() {
        Some(hooks) => hooks.start_topics(gcx),
        None => uninstalled_fallback(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Core's tests never install the hooks: they live in a crate above this one.

    #[test]
    fn startup_check_names_the_missing_install() {
        let error = require_installed().unwrap_err();
        assert!(error.contains("refact_features::install()"), "{error}");
    }

    #[test]
    fn topics_of_missing_features_are_unsupported() {
        let key = TopicKey {
            topic: refact_runtime_api::event_bus::Topic::SchedulerCron,
            scope: refact_runtime_api::event_bus::Scope::project("project"),
        };
        assert_eq!(validate_topic(&key), Err(ErrorCode::UnsupportedTopic));
    }
}
