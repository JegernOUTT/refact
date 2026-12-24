#[cfg(test)]
use std::sync::Arc;
use std::time::Duration;

use futures::stream::{FuturesUnordered, StreamExt};
use serde_json::json;
#[cfg(test)]
use tokio::sync::Mutex as AMutex;
use tokio::task::JoinHandle;

use refact_core::chat_types::{DeliveryOutcome, PendingDelivery, PushMode};

use crate::call_validation::ChatMessage;
use crate::chat::internal_roles::{event, EventSubkind};
use crate::chat::session_runtime::{delete_is_over, reserved_for_delete};
use crate::chat::types::ChatEvent;
use crate::ext::hooks::HookEvent;
use crate::ext::hooks_runner::{get_project_dir_string, HookPayload};
#[cfg(test)]
use crate::chat::types::ChatSession;
use crate::exec::{
    ExecMode, ExecProcessSnapshot, ExecStatus, ProcessCompletionEvent, ProcessSpawnEvent,
};
use crate::global_context::SharedGlobalContext;

const SEALED_PROCESS_KILL_TIMEOUT: Duration = Duration::from_secs(2);

/// Stable, restart-safe dedupe key for a process completion notice. The exec
/// process id is unique per process, so one completion can only land once even
/// if the broadcast is replayed or the engine restarts mid-delivery.
/// A recovery notice describes one action, not a terminal chat state. Keep codes and
/// instructions engine-owned; provider responses may contain credentials or untrusted text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryCode {
    PreambleUnavailable,
    ModeUnavailable,
    CatalogUnavailable,
    ProviderUnavailable,
    AuthorityChanged,
    ContextRebuildRequired,
    PrivacyRestricted,
    ActionDenied,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryState {
    NoWork,
    KnownUnsent,
    PossiblyDelivered,
    Delivered,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ChatRecoveryStatus {
    pub(crate) revision: u64,
    pub(crate) settings_revision: String,
    pub(crate) notice_id: Option<String>,
    pub code: Option<RecoveryCode>,
    pub delivery_state: DeliveryState,
    pub(crate) safe_retry: bool,
    pub(crate) action_message_id: Option<String>,
    pub(crate) project_root: Option<std::path::PathBuf>,
    pub(crate) modes_policy_id: Option<u64>,
    pub(crate) provider_discovery_sequence: Option<u64>,
}

pub(crate) fn recovery_notice(
    code: RecoveryCode,
    delivery: DeliveryState,
    message: &str,
    action_message_id: Option<&str>,
    request_id: Option<&str>,
) -> ChatMessage {
    let (recovery_instructions, safe_retry_conditions) = match (code, delivery) {
        (_, DeliveryState::PossiblyDelivered | DeliveryState::Delivered) => (
            "The chat is available. Inspect the provider or downstream effects and any partial response before deciding how to proceed.",
            "Do not automatically replay this action. A new independent request is safe; replay requires an explicit decision after reconciliation.",
        ),
        (RecoveryCode::ContextRebuildRequired, _) => (
            "Rebuild the active context or start a new chat if you need to change its governing instructions. The existing user message has been retained.",
            "Retry only after rebuilding the context under the intended instructions.",
        ),
        _ => (
            "The chat is available. Restore the intended configuration or authority, then use Retry on the retained request or send a new message.",
            "Retry only if this action was not sent and is still the latest request, using the current committed configuration.",
        ),
    };
    event(
        EventSubkind::SystemNotice,
        "chat.recovery",
        json!({
            "code": code,
            "affected_action": {
                "kind": "generate_reply",
                "user_message_id": action_message_id,
                "request_id": request_id,
            },
            "delivery_state": delivery,
            "recovery_instructions": recovery_instructions,
            "safe_retry_conditions": safe_retry_conditions,
        }),
        format!("{message} {recovery_instructions} {safe_retry_conditions}"),
    )
}

pub(crate) fn process_completion_delivery_id(event: &ProcessCompletionEvent) -> String {
    format!("process-completed-{}", event.process_id)
}

pub fn spawn_notification_subscriber(gcx: SharedGlobalContext) -> JoinHandle<()> {
    let mut completion_rx = gcx.exec_registry.subscribe_completion();
    let mut spawn_rx = gcx.exec_registry.subscribe_spawn();
    let mut agents = gcx.agents.subscribe_revisions();
    let mut tasks = gcx.task_events_tx.as_ref().map(|tx| tx.subscribe());
    tokio::spawn(async move {
        let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
        stop_sealed_chat_processes(&app).await;
        // A delete ends what `shell` left in the background. The news would wake the chat, and so
        // keep it.
        let mut held_back = FuturesUnordered::new();
        loop {
            tokio::select! {
                _ = gcx.shutdown.cancelled() => break,
                revision = agents.changed() => {
                    if revision.is_err() { break; }
                    stop_sealed_chat_processes(&app).await;
                }
                event = async {
                    match tasks.as_mut() {
                        Some(tasks) => tasks.recv().await,
                        None => std::future::pending().await,
                    }
                } => match event {
                    Ok(event) if matches!(event.event, crate::tasks::events::TaskEvent::BoardChanged { .. } | crate::tasks::events::TaskEvent::TaskDeleted { .. }) => {
                        stop_sealed_chat_processes(&app).await;
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => stop_sealed_chat_processes(&app).await,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => tasks = None,
                },
                Some(event) = held_back.next() => {
                    handle_process_completion(gcx.clone(), event).await;
                }
                event = completion_rx.recv() => match event {
                    Ok(event) if reserved_for_delete(&app.chat.sessions, &event.chat_id) => {
                        let sessions = app.chat.sessions.clone();
                        held_back.push(async move {
                            delete_is_over(&sessions, &event.chat_id).await;
                            event
                        });
                    }
                    Ok(event) => handle_process_completion(gcx.clone(), event).await,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(count)) => {
                        tracing::warn!("process completion notification subscriber lagged by {count} event(s)");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                },
                event = spawn_rx.recv() => match event {
                    Ok(event) => handle_process_spawn(gcx.clone(), event).await,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(count)) => {
                        tracing::warn!("process spawn notification subscriber lagged by {count} event(s)");
                        stop_sealed_chat_processes(&app).await;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                },
            }
        }
    })
}

pub async fn stop_sealed_chat_processes(app: &crate::app_state::AppState) {
    let mut processes = Vec::new();
    for status in [
        crate::exec::ExecStatusKind::Running,
        crate::exec::ExecStatusKind::Starting,
    ] {
        processes.extend(
            app.gcx
                .exec_registry
                .list(crate::exec::ExecProcessFilter {
                    status: Some(status),
                    ..Default::default()
                })
                .await,
        );
    }
    let mut owners = std::collections::HashSet::new();
    for process in processes
        .into_iter()
        .filter(|process| process.meta.mode != crate::exec::ExecMode::Foreground)
    {
        let Some(chat_id) = process.meta.owner.chat_id.as_deref() else {
            continue;
        };
        if owners.insert(chat_id.to_string()) {
            if let Some(cleanup) =
                prepare_sealed_chat_process_cleanup(app, chat_id, ProcessCleanupOwner::Sealed).await
            {
                stop_chat_processes(&app.gcx, cleanup).await;
            }
        }
    }
}

pub enum ProcessCleanupOwner<'a> {
    Sealed,
    AgentTerminal {
        agent_id: &'a str,
        run_generation: u64,
    },
    TaskCard {
        task_id: &'a str,
        card_id: &'a str,
    },
}

pub struct ChatProcessCleanup {
    chat_id: String,
    reason: crate::agents::seal::SealReason,
    targets: Vec<crate::exec::ExecProcessCleanupTarget>,
}

#[cfg(any(test, feature = "test-support"))]
impl ChatProcessCleanup {
    pub fn process_ids(&self) -> Vec<crate::exec::ExecProcessId> {
        self.targets
            .iter()
            .map(|target| target.process_id().clone())
            .collect()
    }
}

pub async fn prepare_sealed_chat_process_cleanup(
    app: &crate::app_state::AppState,
    chat_id: &str,
    owner: ProcessCleanupOwner<'_>,
) -> Option<ChatProcessCleanup> {
    let capture = app
        .gcx
        .exec_registry
        .capture_chat_cleanup_targets(chat_id)
        .await;
    let reason = match &owner {
        ProcessCleanupOwner::TaskCard {
            task_id,
            card_id,
        } => crate::agents::seal::task_card_seal_reason(app, chat_id, task_id, card_id).await?,
        _ => crate::agents::seal::seal_reason(app, chat_id).await?,
    };
    let matches = match (&owner, &reason) {
        (ProcessCleanupOwner::Sealed, _) => true,
        (
            ProcessCleanupOwner::AgentTerminal {
                agent_id,
                run_generation,
            },
            crate::agents::seal::SealReason::AgentTerminal {
                agent_id: current_agent,
                run_generation: current_generation,
                ..
            },
        ) => *agent_id == current_agent && run_generation == current_generation,
        (
            ProcessCleanupOwner::TaskCard {
                task_id,
                card_id,
            },
            crate::agents::seal::SealReason::TaskCardLeftDoing {
                task_id: current_task,
                card_id: current_card,
                ..
            },
        ) => *task_id == current_task && *card_id == current_card,
        _ => false,
    };
    if !matches {
        return None;
    }
    if capture.unavailable != 0 || capture.omitted != 0 || capture.pending != 0 {
        tracing::warn!(%chat_id, unavailable = capture.unavailable, omitted = capture.omitted,
            pending = capture.pending,
            "Sealed process cleanup capture incomplete; unconfirmed processes remain registered");
    }
    Some(ChatProcessCleanup {
        chat_id: chat_id.to_string(),
        reason,
        targets: capture.targets,
    })
}

pub(crate) async fn stop_task_chat_processes(
    gcx: &SharedGlobalContext,
    chat_id: &str,
    task_id: &str,
    card_id: &str,
) {
    let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
    if let Some(cleanup) = prepare_sealed_chat_process_cleanup(
        &app,
        chat_id,
        ProcessCleanupOwner::TaskCard {
            task_id,
            card_id,
        },
    )
    .await
    {
        stop_chat_processes(gcx, cleanup).await;
    }
}

pub async fn stop_chat_processes(gcx: &SharedGlobalContext, cleanup: ChatProcessCleanup) {
    for target in cleanup.targets {
        match tokio::time::timeout(
            SEALED_PROCESS_KILL_TIMEOUT,
            gcx.exec_registry.kill_cleanup_target(&target),
        )
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                tracing::warn!(chat_id = %cleanup.chat_id, reason = ?cleanup.reason,
                    process_id = %target.process_id(), %error, "Sealed process cleanup not confirmed")
            }
            Err(_) => {
                tracing::warn!(chat_id = %cleanup.chat_id, reason = ?cleanup.reason,
                    process_id = %target.process_id(), "Sealed process cleanup timed out; outcome unknown")
            }
        }
    }
}

pub async fn handle_process_spawn(gcx: SharedGlobalContext, event: ProcessSpawnEvent) {
    let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
    if let Some(cleanup) =
        prepare_sealed_chat_process_cleanup(&app, &event.chat_id, ProcessCleanupOwner::Sealed).await
    {
        stop_chat_processes(&gcx, cleanup).await;
    }
    let session_arc = {
        let sessions = gcx.chat_sessions.read().await;
        sessions.get(&event.chat_id).cloned()
    };
    let Some(session_arc) = session_arc else {
        return;
    };
    let mut session = session_arc.lock().await;
    if session.closed {
        return;
    }
    session.emit(ChatEvent::ExecProcessSpawned {
        process: refact_chat_api::ExecProcessSpawn {
            process_id: event.process_id.to_string(),
            command_preview: event.command_preview,
            mode: event.mode.to_string(),
            tty: event.tty,
            status: status_label(&event.status).to_string(),
            started_at: event.started_at_ms,
            tool_call_id: event.tool_call_id,
        },
    });
}

pub(crate) async fn emit_attached_foreground_completion_sse(
    gcx: &SharedGlobalContext,
    snapshot: &ExecProcessSnapshot,
    exit_code: Option<i32>,
) {
    if snapshot.meta.mode != ExecMode::Foreground || !snapshot.status.is_terminal() {
        return;
    }
    let Some(chat_id) = snapshot.meta.owner.chat_id.as_deref() else {
        return;
    };
    let session = gcx.chat_sessions.read().await.get(chat_id).cloned();
    let Some(session) = session else {
        return;
    };
    let mut session = session.lock().await;
    if !session.closed {
        session.emit(ChatEvent::ProcessCompleted {
            process_id: snapshot.meta.process_id.to_string(),
            status: status_label(&snapshot.status).to_string(),
            exit_code,
            short_description: snapshot.meta.short_description.clone(),
            mode: snapshot.meta.mode.to_string(),
        });
    }
}

/// Deliver a background/service process completion into its owning chat using
/// the unified delivery hub, with the `push` mode selected when the process was
/// started (default `append`).
///
/// The hub owns restoring an unloaded session, runner-owned routing, dedupe and
/// waking the queue, so this function only builds the delivery and reports
/// failures honestly instead of dropping them.
pub(crate) async fn handle_process_completion(
    gcx: SharedGlobalContext,
    event: ProcessCompletionEvent,
) {
    let app = crate::app_state::AppState::from_gcx(gcx).await;
    if let Err(error) = deliver_process_completion(app, &event).await {
        tracing::warn!(
            process_id = %event.process_id,
            chat_id = %event.chat_id,
            "process completion notification was not delivered: {error}"
        );
    }
}

pub async fn deliver_process_completion(
    app: crate::app_state::AppState,
    event: &ProcessCompletionEvent,
) -> Result<DeliveryOutcome, String> {
    let chat_id = event.chat_id.clone();
    let sealed = crate::agents::seal::is_sealed(&app, &chat_id).await;
    let mut delivery = process_completion_delivery(event);
    if sealed {
        delivery.wake = false;
        delivery.push = PushMode::WhenIdle;
    }
    let outcome = crate::chat::delivery::deliver_to_chat(app.clone(), &chat_id, delivery).await;
    if !sealed
        && matches!(
            &outcome,
            Ok(DeliveryOutcome::Delivered | DeliveryOutcome::Queued)
        )
    {
        let summary = process_completion_message(event)
            .content
            .content_text_only();
        emit_notification_hook(
            app.clone(),
            &chat_id,
            "process_completion",
            "exec.registry",
            &summary,
        )
        .await;
    }
    if !sealed {
        crate::chat::goal_wait::settle_goal_wait(
            app,
            &chat_id,
            &refact_chat_api::GoalWaitSubject::Process {
                process_id: event.process_id.to_string(),
            },
            refact_chat_api::GoalWaitResume::Settled,
        )
        .await;
    }
    outcome
}

async fn emit_notification_hook(
    app: crate::app_state::AppState,
    chat_id: &str,
    kind: &str,
    source: &str,
    summary: &str,
) {
    if !app.gcx.hooks_config.enabled {
        return;
    }
    let project_dir = get_project_dir_string(app.clone()).await;
    let mut payload = HookPayload::new(&HookEvent::Notification, chat_id.to_string(), project_dir);
    payload
        .extra
        .insert("kind".into(), serde_json::Value::String(kind.to_string()));
    payload.extra.insert(
        "source".into(),
        serde_json::Value::String(source.to_string()),
    );
    payload.extra.insert(
        "chat_id".into(),
        serde_json::Value::String(chat_id.to_string()),
    );
    payload.extra.insert(
        "summary".into(),
        serde_json::Value::String(summary.to_string()),
    );
    crate::ext::hooks_runner::run_observation_hooks(app, HookEvent::Notification, payload).await;
}

pub(crate) fn process_completion_delivery(event: &ProcessCompletionEvent) -> PendingDelivery {
    PendingDelivery::with_id(
        process_completion_delivery_id(event),
        vec![process_completion_message(event)],
        event.push,
        "exec.registry".to_string(),
        true,
    )
}

fn process_completion_message(completion: &ProcessCompletionEvent) -> ChatMessage {
    let status = status_label(&completion.status);
    let mode = completion.mode.to_string();
    let exit_code = completion.exit_code;
    let process_id = completion.process_id.to_string();
    let duration_ms = completion.duration_ms;
    let short_description = completion.short_description.clone();
    let exit_text = exit_code
        .map(|code| code.to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let content = format!(
        "Background process '{}' {} (exit {})",
        short_description, status, exit_text
    );
    event(
        EventSubkind::ProcessCompleted,
        "exec.registry",
        json!({
            "process_id": process_id,
            "status": status,
            "exit_code": exit_code,
            "duration_ms": duration_ms,
            "short_description": short_description,
            "mode": mode,
            "push": PushMode::as_str(completion.push),
        }),
        content,
    )
}

fn status_label(status: &ExecStatus) -> &'static str {
    match status {
        ExecStatus::Starting => "starting",
        ExecStatus::Running => "running",
        ExecStatus::Exited {
            ..
        } => "exited",
        ExecStatus::Failed {
            ..
        } => "failed",
        ExecStatus::Killed => "killed",
        ExecStatus::TimedOut => "timed_out",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::{ExecMode, ExecOwnerMeta, ExecProcessId, ExecSpawnRequest};
    use crate::chat::trajectories::{save_trajectory_snapshot, TrajectorySnapshot};

    async fn test_gcx_with_workspace() -> (SharedGlobalContext, tempfile::TempDir) {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let workspace = tempfile::tempdir().unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![workspace.path().to_path_buf()];
        (gcx, workspace)
    }

    async fn test_session(gcx: &SharedGlobalContext, chat_id: &str) -> Arc<AMutex<ChatSession>> {
        let session = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        gcx.chat_sessions
            .write()
            .await
            .insert(chat_id.to_string(), session.clone());
        session
    }

    fn sleep_command(duration: &str) -> String {
        if cfg!(windows) {
            format!("Start-Sleep -Seconds {duration}")
        } else {
            format!("sleep {duration}")
        }
    }

    fn owner(chat_id: &str) -> ExecOwnerMeta {
        ExecOwnerMeta {
            chat_id: Some(chat_id.to_string()),
            tool_call_id: Some("tool-call".to_string()),
            service_name: Some("notify-service".to_string()),
            workspace: None,
        }
    }

    const PROCESS_COMPLETION_DEADLINE: Duration = Duration::from_secs(10);
    const SUBSCRIBER_JOIN_TIMEOUT: Duration = Duration::from_secs(5);

    struct SubscriberGuard {
        gcx: SharedGlobalContext,
        handle: Option<JoinHandle<()>>,
    }

    impl SubscriberGuard {
        fn spawn(gcx: &SharedGlobalContext) -> Self {
            Self {
                gcx: gcx.clone(),
                handle: Some(spawn_notification_subscriber(gcx.clone())),
            }
        }

        async fn shutdown(mut self) {
            self.gcx.request_shutdown();
            let mut handle = self.handle.take().expect("subscriber already stopped");
            match tokio::time::timeout(SUBSCRIBER_JOIN_TIMEOUT, &mut handle).await {
                Ok(joined) => joined.expect("notification subscriber task failed"),
                Err(_) => {
                    handle.abort();
                    let _ = handle.await;
                    panic!("notification subscriber did not stop after shutdown");
                }
            }
        }
    }

    impl Drop for SubscriberGuard {
        fn drop(&mut self) {
            if let Some(handle) = self.handle.take() {
                self.gcx.request_shutdown();
                handle.abort();
            }
        }
    }

    fn completion_event(process_id: &str, chat_id: &str, push: PushMode) -> ProcessCompletionEvent {
        ProcessCompletionEvent {
            process_id: ExecProcessId(process_id.to_string()),
            chat_id: chat_id.to_string(),
            status: ExecStatus::Exited {
                exit_code: Some(0),
            },
            exit_code: Some(0),
            duration_ms: Some(5),
            short_description: "test process".to_string(),
            mode: ExecMode::Background,
            push,
        }
    }

    async fn find_process_completed(session: &Arc<AMutex<ChatSession>>) -> Option<ChatMessage> {
        let session = session.lock().await;
        session
            .messages
            .iter()
            .find(|message| is_process_completed_message(message))
            .cloned()
    }

    fn is_process_completed_message(message: &ChatMessage) -> bool {
        message.role == crate::chat::internal_roles::EVENT_ROLE
            && message
                .extra
                .get("event")
                .and_then(|event| event.get("subkind"))
                .and_then(serde_json::Value::as_str)
                == Some("process_completed")
    }

    fn process_payload(message: &ChatMessage) -> serde_json::Value {
        message.extra["event"]["payload"].clone()
    }

    fn notification_test_snapshot(chat_id: &str) -> TrajectorySnapshot {
        TrajectorySnapshot {
            model_contract_version: refact_chat_api::CURRENT_MODEL_CONTRACT_VERSION,
            allow_mcp_tools: true,
            allow_skills_tools: true,
            generation_baseline: None,
            persistence: None,
            recovery: None,
            recovery_policy: None,
            pending_browser_decision: None,
            goal: None,
            goal_ledger: Vec::new(),
            goal_verification_blocked_until_ms: None,
            chat_id: chat_id.to_string(),
            title: "Notification test".to_string(),
            model: "model".to_string(),
            mode: "agent".to_string(),
            tool_use: "agent".to_string(),
            messages: vec![ChatMessage::new("user".to_string(), "hello".to_string())],
            created_at: "2024-01-01T00:00:00Z".to_string(),
            boost_reasoning: Some(false),
            context_tokens_cap: None,
            auto_compression_cap: None,
            auto_compression_cap_pending: true,
            include_project_info: true,
            is_title_generated: true,
            auto_approve_editing_tools: false,
            auto_approve_dangerous_commands: false,
            autonomous_no_confirm: false,
            version: 1,
            task_meta: None,
            worktree: None,
            parent_id: None,
            link_type: None,
            root_chat_id: None,
            created_by: None,
            reasoning_effort: None,
            thinking_budget: None,
            temperature: None,
            frequency_penalty: None,
            max_tokens: None,
            parallel_tool_calls: None,
            previous_response_id: None,
            sent_provider_history: None,
            codex_developer_instructions: true,
            active_skill: None,
            active_skills: None,
            auto_enrichment_enabled: None,
            code_mode_enabled: None,
            buddy_meta: None,
            auto_compact_enabled: None,
            frozen_request_prefix: None,
            claude_code_identity: None,
            reactive_compact_attempts: None,
            wake_up_at: None,
            waiting_for_card_ids: Vec::new(),
            pending_questions: Vec::new(),
            native_decision_receipts: Vec::new(),
            pending_deliveries: Default::default(),
            dropped_deliveries: Default::default(),
            app_workspace: None,
            admission_scope: None,
            empty_prompt_governance: None,
        }
    }

    #[tokio::test]
    async fn runner_completion_is_queued_in_actual_inbox_not_only_sse() {
        use crate::agents::types::{BgAgentKind, CreateAgentRequest};
        let (gcx, _workspace) = test_gcx_with_workspace().await;
        let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
        let session = test_session(&gcx, "runner-completion").await;
        let (record, _, _) = app
            .agents
            .create(CreateAgentRequest {
                parent_chat_id: "parent".into(),
                parent_root_chat_id: None,
                parent_tool_call_id: None,
                kind: BgAgentKind::Subagent,
                config_name: "test".into(),
                title: "test".into(),
                prompt: "test".into(),
                target_files: vec![],
                model: "test".into(),
                model_type: None,
                goal_summary: None,
                plan_present: false,
                worktree_id: None,
                worktree_branch: None,
            })
            .await
            .unwrap();
        app.agents
            .mark_running(&record.agent_id, "runner-completion".into())
            .await
            .unwrap();
        let event = completion_event("exec_runner_notice", "runner-completion", PushMode::Append);
        assert_eq!(
            deliver_process_completion(app.clone(), &event)
                .await
                .unwrap(),
            DeliveryOutcome::Queued
        );
        assert_eq!(
            deliver_process_completion(app.clone(), &event)
                .await
                .unwrap(),
            DeliveryOutcome::Duplicate
        );
        assert!(find_process_completed(&session).await.is_none());
        let inbox = app
            .agents
            .drain_deliveries(&record.agent_id, false)
            .await
            .unwrap();
        assert_eq!(inbox.len(), 1);
        assert_eq!(
            inbox[0].messages[0].extra["event"]["payload"]["process_id"],
            "exec_runner_notice"
        );
        assert_eq!(inbox[0].id, process_completion_delivery_id(&event));
    }

    #[tokio::test]
    async fn process_completion_restores_unloaded_session_before_injection() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, _workspace) = test_gcx_with_workspace().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().to_path_buf()];
        let subscriber = SubscriberGuard::spawn(&gcx);
        let chat_id = "process-completion-restores-unloaded-session";
        save_trajectory_snapshot(gcx.clone(), notification_test_snapshot(chat_id))
            .await
            .unwrap();
        assert!(
            !gcx.chat_sessions.read().await.contains_key(chat_id),
            "session must start unloaded so the completion has to restore it"
        );

        let request = if cfg!(windows) {
            let cmd = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap())
                .join("System32")
                .join("cmd.exe");
            assert!(cmd.is_absolute());
            ExecSpawnRequest::background("exit 0").with_argv(vec![
                cmd.to_str().unwrap().to_string(),
                "/D".to_string(),
                "/C".to_string(),
                "exit 0".to_string(),
            ])
        } else {
            ExecSpawnRequest::background(sleep_command("0.1"))
        }
        .with_owner(owner(chat_id))
        .with_short_description("test process");
        let process_id = gcx
            .exec_registry
            .spawn(request)
            .await
            .unwrap()
            .snapshot
            .meta
            .process_id;
        let deadline = tokio::time::Instant::now() + PROCESS_COMPLETION_DEADLINE;
        let finished = tokio::time::timeout_at(deadline, gcx.exec_registry.wait(&process_id))
            .await
            .expect("test process did not finish before the completion deadline")
            .unwrap();
        assert!(
            matches!(
                finished.status,
                ExecStatus::Exited {
                    exit_code: Some(0)
                }
            ),
            "unexpected test process status: {}",
            status_label(&finished.status)
        );

        let (session, message) = tokio::time::timeout_at(deadline, async {
            loop {
                let session = gcx.chat_sessions.read().await.get(chat_id).cloned();
                if let Some(session) = session {
                    if let Some(message) = find_process_completed(&session).await {
                        return (session, message);
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("unloaded session was not restored with the process completion event");
        let payload = process_payload(&message);
        assert_eq!(payload["process_id"], json!(process_id));
        assert_eq!(payload["status"], json!("exited"));
        assert_eq!(payload["exit_code"], json!(0));
        subscriber.shutdown().await;
        {
            let session = session.lock().await;
            let completions = session
                .messages
                .iter()
                .filter(|message| is_process_completed_message(message))
                .count();
            assert_eq!(completions, 1, "completion must be injected exactly once");
            let user_history: Vec<String> = session
                .messages
                .iter()
                .filter(|message| message.role == "user")
                .map(|message| message.content.content_text_only())
                .collect();
            assert_eq!(user_history, vec!["hello".to_string()]);
        }
    }

    /// A delete ends the chat's processes. If the chat stays after all, it hears of them then, and so
    /// does its goal.
    #[tokio::test]
    async fn a_delete_holds_back_the_end_of_its_processes() {
        use refact_chat_api::{GoalBudget, GoalWait, GoalWaitSubject};
        let (gcx, _workspace) = test_gcx_with_workspace().await;
        let (deleted, other) = ("process-during-delete", "process-next-to-delete");
        let mut chats = Vec::new();
        for id in [deleted, other] {
            let chat = test_session(&gcx, id).await;
            let mut live = chat.lock().await;
            // Nobody works on what wakes the chat.
            live.queue_processor_running
                .store(true, std::sync::atomic::Ordering::SeqCst);
            live.install_goal("agent", "ship it", true, GoalBudget::default());
            let subject = GoalWaitSubject::Process {
                process_id: format!("exec-{id}"),
            };
            assert!(live.goal_begin_wait(GoalWait::new(subject, None), 1));
            drop(live);
            chats.push(chat);
        }
        let subscriber = SubscriberGuard::spawn(&gcx);
        let sessions = gcx.chat_sessions.clone();
        let held = crate::chat::session_runtime::reserve_for_delete(&sessions, deleted).unwrap();
        let registry = &gcx.exec_registry;
        for id in [deleted, other] {
            let process = ExecProcessId(format!("exec-{id}"));
            let meta = crate::exec::ExecProcessMeta::new(ExecMode::Background, "make".into())
                .with_process_id(process.clone())
                .with_chat_id(id);
            registry.register(meta, 4096).await;
            registry.mark_started(&process).await.unwrap();
            registry.mark_exited(&process, Some(0)).await.unwrap();
        }
        let hears = |chat: Arc<AMutex<ChatSession>>| async move {
            let heard = async {
                while find_process_completed(&chat).await.is_none()
                    || chat.lock().await.goal_wait().is_some()
                {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            tokio::time::timeout(PROCESS_COMPLETION_DEADLINE, heard)
                .await
                .expect("the end of the process")
        };
        hears(chats[1].clone()).await;
        assert!(find_process_completed(&chats[0]).await.is_none());
        assert!(chats[0].lock().await.goal_wait().is_some());

        drop(held);
        hears(chats[0].clone()).await;
        subscriber.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn agent_seal_revision_cleans_up_owned_process_without_a_sweep() {
        use crate::agents::types::{AgentCompletion, BgAgentKind, CreateAgentRequest};
        let (gcx, _workspace) = test_gcx_with_workspace().await;
        let chat_id = "seal-notification-fixture";
        let (agent, _, _) = gcx
            .agents
            .create(CreateAgentRequest {
                parent_chat_id: "parent".into(),
                parent_root_chat_id: None,
                parent_tool_call_id: None,
                kind: BgAgentKind::Subagent,
                config_name: "test".into(),
                title: "seal".into(),
                prompt: "test".into(),
                target_files: vec![],
                model: "test".into(),
                model_type: None,
                goal_summary: None,
                plan_present: false,
                worktree_id: None,
                worktree_branch: None,
            })
            .await
            .unwrap();
        gcx.agents
            .mark_running(&agent.agent_id, chat_id.into())
            .await
            .unwrap();
        let mut process = gcx
            .exec_registry
            .register_test_process(
                crate::exec::ExecProcessMeta::new(ExecMode::Background, "fake".into())
                    .with_owner(owner(chat_id)),
            )
            .await;
        let subscriber = SubscriberGuard::spawn(&gcx);
        gcx.agents
            .mark_completed(
                &agent.agent_id,
                AgentCompletion {
                    result_summary: "done".into(),
                    edited_files: vec![],
                    diff_summary: None,
                    conflict_summary: None,
                    child_chat_id: Some(chat_id.into()),
                    deliverable_status: None,
                    handoff: None,
                },
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), process.acknowledge_kill())
            .await
            .unwrap();
        subscriber.shutdown().await;
    }

    #[tokio::test]
    async fn chat_owned_process_spawn_emits_sse_event() {
        let (gcx, _workspace) = test_gcx_with_workspace().await;
        let subscriber = spawn_notification_subscriber(gcx.clone());
        let chat_id = "chat-owned-process-spawn";
        let session = test_session(&gcx, chat_id).await;
        let mut events = session.lock().await.subscribe();
        tokio::task::yield_now().await;

        let result = gcx
            .exec_registry
            .spawn(
                ExecSpawnRequest::background(sleep_command("30"))
                    .with_owner(owner(chat_id))
                    .with_short_description("Live terminal".to_string())
                    .with_tty(true)
                    .with_chat_spawn_notification(),
            )
            .await
            .unwrap();

        let raw = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let raw = events.recv().await.unwrap();
                let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
                if value["type"] == "exec_process_spawned" {
                    let envelope: refact_chat_api::EventEnvelope =
                        serde_json::from_str(&raw).unwrap();
                    return (value, envelope);
                }
            }
        })
        .await
        .expect("process spawn event was not emitted");
        let (raw, envelope) = raw;
        assert_eq!(envelope.chat_id, chat_id);
        assert_eq!(raw["seq"], envelope.seq.to_string());
        assert_eq!(raw, serde_json::to_value(&envelope).unwrap());
        assert_eq!(
            raw["process"]["processId"],
            result.snapshot.meta.process_id.to_string()
        );
        assert_eq!(raw["process"]["commandPreview"], "Live terminal");
        assert_eq!(raw["process"]["mode"], "background");
        assert_eq!(raw["process"]["tty"], true);
        assert_eq!(raw["process"]["status"], "running");
        assert!(raw["process"]["startedAt"].as_u64().is_some());
        gcx.exec_registry
            .kill(&result.snapshot.meta.process_id)
            .await
            .unwrap();
        subscriber.abort();
    }

    #[tokio::test]
    async fn chatless_process_spawn_does_not_emit_sse_event() {
        let (gcx, _workspace) = test_gcx_with_workspace().await;
        let subscriber = spawn_notification_subscriber(gcx.clone());
        let session = test_session(&gcx, "chatless-process-spawn").await;
        let mut events = session.lock().await.subscribe();
        tokio::task::yield_now().await;

        let result = gcx
            .exec_registry
            .spawn(ExecSpawnRequest::background(sleep_command("30")).with_chat_spawn_notification())
            .await
            .unwrap();

        assert!(
            tokio::time::timeout(Duration::from_millis(200), events.recv())
                .await
                .is_err()
        );
        gcx.exec_registry
            .kill(&result.snapshot.meta.process_id)
            .await
            .unwrap();
        subscriber.abort();
    }
}
