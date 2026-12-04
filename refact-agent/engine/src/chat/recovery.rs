use futures::FutureExt;
use std::sync::{Arc, atomic::Ordering};
use tokio::sync::Mutex;
use refact_core::recovery::*;
use super::types::{ChatSession, SessionState};

pub fn now_ms() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}

pub(crate) fn automatic_retry_delay_ms(
    policy: &RecoveryPolicy,
    retries_used: u32,
    error: &super::stream_core::LlmStreamError,
) -> u64 {
    use refact_core::retry_policy::{classify_user_error, UserErrorCategory};
    match classify_user_error(&error.message) {
        UserErrorCategory::ProviderRateLimit => policy.delay_ms,
        UserErrorCategory::NetworkFailure => 250_u64
            .saturating_mul(1_u64 << retries_used.min(62))
            .min(policy.delay_ms),
        _ => policy.delay_ms.max(error.retry_after_ms()),
    }
}

pub fn validate_policy_patch(patch: &serde_json::Value) -> Result<(), String> {
    if let Some(value) = patch.get("recovery_policy") {
        if !value.is_null() {
            let overrides: RecoveryPolicyOverrides = serde_json::from_value(value.clone())
                .map_err(|e| format!("Invalid recovery policy: {e}"))?;
            overrides.resolve(RecoveryPolicy::default())?;
        }
    }
    Ok(())
}

pub fn apply_model_patch(session: &mut ChatSession, model: &str) -> bool {
    let old = session.thread.model.clone();
    let (changed, patch) = super::queue::apply_setparams_patch(
        &mut session.thread,
        &serde_json::json!({"model": model}),
    );
    if session.thread.model != old {
        super::trajectory_ops::sanitize_messages_for_model_switch(&mut session.messages);
        session.release_turn_only_state();
        session.emit(super::types::ChatEvent::ThreadUpdated {
            params: patch,
        });
        session.mark_persisted_runtime_changed();
    }
    changed
}

pub async fn install_budget(session_arc: &Arc<Mutex<ChatSession>>) -> Result<(), String> {
    let (root, overrides, existing, owner) = {
        let s = session_arc.lock().await;
        (
            s.work_project_root.clone(),
            s.thread.recovery_policy.clone().filter(|p| !p.is_empty()),
            s.recovery_budget.clone(),
            SettingsNoticeOwner::capture(&s),
        )
    };
    if existing.is_some() {
        return Ok(());
    }
    let ((policy, mut source), notice) =
        crate::runtime_settings::turn_recovery_policy(root.as_deref()).await?;
    // A per-thread override that sets every field uses no project or global value.
    let notice = notice.filter(|_| !overrides.as_ref().is_some_and(sets_every_field));
    let policy = if let Some(overrides) = overrides {
        source = RecoveryPolicySource::Thread;
        overrides.resolve(policy)?
    } else {
        policy
    };
    let mut session = session_arc.lock().await;
    if let Some(notice) = notice {
        queue_settings_notice(&mut session, &owner, None, notice);
    }
    session.recovery_policy_source = source;
    session.recovery_budget = Some(Arc::new(RecoveryBudget::new(policy)));
    Ok(())
}

pub(crate) fn sets_every_field(overrides: &RecoveryPolicyOverrides) -> bool {
    overrides.mode.is_some()
        && overrides.max_retries.is_some()
        && overrides.delay_ms.is_some()
        && overrides.total_timeout_ms.is_some()
}

const SETTINGS_NOTICE_SOURCE: &str = "chat.recovery_settings";
const SETTINGS_NOTICE_OWNER: &str = "settings_notice_owner";
const SETTINGS_NOTICE_ATTEMPT: &str = "settings_notice_attempt";

/// The turn a settings notice belongs to, captured from the live session before the operation
/// awaits its settings: the session incarnation, its enrichment epoch (which a stop, restore
/// or truncation advances) and its prompt. The notice is shown only while all three hold.
#[derive(Clone)]
pub(crate) struct SettingsNoticeOwner {
    chat: String,
    attempt: Option<std::sync::Arc<super::goal_execution::GoalExecution>>,
    session: uuid::Uuid,
    epoch: u64,
    prompt: Option<String>,
}

impl SettingsNoticeOwner {
    pub(crate) fn capture(session: &ChatSession) -> Self {
        Self {
            chat: session.chat_id.clone(),
            attempt: None,
            session: session.delivery_save_id,
            epoch: session.instant_enrichment_epoch(),
            prompt: super::instant_enrichment::current_prompt_id(session).map(str::to_owned),
        }
    }

    /// The owner of the current turn of `chat_id`, when that chat is open.
    pub(crate) async fn of_chat(app: &crate::app_state::AppState, chat_id: &str) -> Option<Self> {
        let session = app.chat.sessions.read().await.get(chat_id).cloned()?;
        let session = session.lock().await;
        Some(Self::capture(&session))
    }

    /// Nested and detached calls inherit the outer invocation's admission identity, not the
    /// goal execution (if any) that happens to occupy the chat when the fallback is reported.
    pub(crate) fn in_attempt(
        mut self,
        attempt: Option<std::sync::Arc<super::goal_execution::GoalExecution>>,
    ) -> Self {
        self.attempt = attempt;
        self
    }

    /// A workspace can belong to another chat; its fallback still belongs to the caller.
    pub(crate) async fn notify(&self, app: &crate::app_state::AppState, notice: String) {
        notify_settings_fallback(app, &self.chat, Some(self.clone()), notice).await;
    }

    fn marker(&self) -> serde_json::Value {
        serde_json::json!({
            "session": self.session.to_string(),
            "epoch": self.epoch,
            "prompt": self.prompt,
        })
    }
}

/// Shows a settings fallback notice in the turn that owns it. The fallback was logged where it
/// happened, so a notice without a live owner (none could be captured, the chat closed, or its
/// turn passed, stopped or was restored) is dropped.
pub(crate) async fn notify_settings_fallback(
    app: &crate::app_state::AppState,
    chat_id: &str,
    owner: Option<SettingsNoticeOwner>,
    notice: String,
) {
    let Some(owner) = owner else {
        tracing::info!("settings notice dropped: no owning turn in chat {chat_id}");
        return;
    };
    if let Some(attempt) = owner.attempt.clone() {
        notify_settings_fallback_in(app, &attempt, Some(owner), notice).await;
        return;
    }
    let Some(session) = app.chat.sessions.read().await.get(chat_id).cloned() else {
        return;
    };
    land_settings_notice(&mut *session.lock().await, &owner, None, notice);
}

/// The same for a durable goal attempt. Enqueueing is where the notice is admitted: the
/// attempt's authority is validated against the durable store before the chat is locked, so no
/// store I/O ever holds the chat, and under the lock the attempt is checked in memory. A notice
/// that waits for a boundary names its attempt; the drain rechecks in memory only that the
/// attempt still holds the chat, so a revocation only the durable store has recorded by then
/// can still let this UI-only notice land.
pub(crate) async fn notify_settings_fallback_in(
    app: &crate::app_state::AppState,
    attempt: &super::goal_execution::GoalExecution,
    owner: Option<SettingsNoticeOwner>,
    notice: String,
) {
    let Some(owner) = owner else {
        tracing::info!("settings notice dropped: no owning turn in a durable goal attempt");
        return;
    };
    if let Err(error) = attempt.authority.validate().await {
        tracing::info!(%error, "settings notice dropped: its durable goal attempt lost its authority");
        return;
    }
    let id = attempt.id();
    let landed = attempt
        .with_live_in_memory(app, |session| {
            land_settings_notice(session, &owner, Some(id), notice)
        })
        .await;
    if landed.is_none() {
        tracing::info!(
            "settings notice dropped: its durable goal attempt no longer holds the chat"
        );
    }
}

fn land_settings_notice(
    session: &mut ChatSession,
    owner: &SettingsNoticeOwner,
    attempt: Option<u64>,
    notice: String,
) {
    // At rest no later boundary of this turn would deliver it: it lands now, under the lock
    // its attempt was checked under. In a running turn it waits for a boundary of that turn,
    // naming its attempt.
    let at_rest = session.turn_finished();
    queue_settings_notice(session, owner, attempt.filter(|_| !at_rest), notice);
    if at_rest {
        session.settle_settings_notices();
    }
}

pub(crate) fn has_queued_settings_notice(session: &ChatSession) -> bool {
    session
        .post_tool_side_effects
        .iter()
        .any(is_settings_notice)
}

/// The marker of the current turn's owner; the post-tool drain reads it once per batch.
pub(crate) fn current_owner_marker(session: &ChatSession) -> serde_json::Value {
    SettingsNoticeOwner::capture(session).marker()
}

/// The durable goal attempt that holds this chat now, as far as memory shows (the durable
/// store is not asked here): notices it queued may land.
pub(crate) fn current_settings_attempt(session: &ChatSession) -> Option<u64> {
    session
        .project_goal_execution
        .as_ref()
        .filter(|attempt| attempt.matches(session))
        .map(|attempt| attempt.id())
}

/// Whether a drained side effect may land now. A settings notice must still be owned by the
/// current turn, and one a durable attempt queued by an attempt that still holds the chat; its
/// markers never reach the history.
pub(crate) fn claim_side_effect(
    current: Option<&serde_json::Value>,
    attempt: Option<u64>,
    message: &mut crate::call_validation::ChatMessage,
) -> bool {
    if !is_settings_notice(message) {
        return true;
    }
    let owned = message.extra.remove(SETTINGS_NOTICE_OWNER).as_ref() == current;
    let held = message
        .extra
        .remove(SETTINGS_NOTICE_ATTEMPT)
        .is_none_or(|queued| attempt.is_some_and(|attempt| queued == serde_json::json!(attempt)));
    if !owned {
        tracing::info!("settings notice dropped: its turn has passed");
    } else if !held {
        tracing::info!(
            "settings notice dropped: its durable goal attempt no longer holds the chat"
        );
    }
    owned && held
}

pub(crate) fn is_settings_notice(message: &crate::call_validation::ChatMessage) -> bool {
    message
        .extra
        .get("event")
        .and_then(|event| event.get("source"))
        == Some(&serde_json::json!(SETTINGS_NOTICE_SOURCE))
}

/// One UI-only notice per prompt, queued for its own turn. It lands at the next delivery
/// boundary, after the prepared enrichment was matched against the history it was captured
/// from; notices from passed turns never stand in for it.
fn queue_settings_notice(
    session: &mut ChatSession,
    owner: &SettingsNoticeOwner,
    attempt: Option<u64>,
    text: String,
) {
    let current = current_owner_marker(session);
    if owner.marker() != current {
        tracing::info!("settings notice dropped: its turn has passed");
        return;
    }
    let queued = session.post_tool_side_effects.len();
    session.post_tool_side_effects.retain(|message| {
        !is_settings_notice(message) || message.extra.get(SETTINGS_NOTICE_OWNER) == Some(&current)
    });
    if session.post_tool_side_effects.len() < queued {
        tracing::info!("settings notice dropped: its turn has passed");
    }
    let same = |message: &crate::call_validation::ChatMessage| {
        message.content.content_text_only() == text && is_settings_notice(message)
    };
    let shown = session.post_tool_side_effects.iter().any(same)
        || session
            .messages
            .iter()
            .rev()
            .take_while(|message| message.role != "user")
            .any(same);
    if !shown {
        let mut notice = super::internal_roles::event(
            super::internal_roles::EventSubkind::SystemNotice,
            SETTINGS_NOTICE_SOURCE,
            serde_json::json!({}),
            text,
        );
        notice
            .extra
            .insert("_ui_only".into(), serde_json::json!(true));
        notice.extra.insert(SETTINGS_NOTICE_OWNER.into(), current);
        if let Some(attempt) = attempt {
            notice
                .extra
                .insert(SETTINGS_NOTICE_ATTEMPT.into(), serde_json::json!(attempt));
        }
        session.queue_post_tool_side_effect(notice);
    }
}

pub fn exhaust_deadline(session: &mut ChatSession, budget: &Arc<RecoveryBudget>) {
    if !session
        .recovery_budget
        .as_ref()
        .is_some_and(|current| Arc::ptr_eq(current, budget))
        || session.abort_flag.load(Ordering::SeqCst)
        || session.runtime.recovery.as_ref().is_some_and(|record| {
            matches!(
                record.state,
                RecoveryState::NeedsAction | RecoveryState::Exhausted | RecoveryState::Cancelled
            )
        })
    {
        return;
    }
    budget.cancel();
    session.preserve_interrupted_recovery_output();
    let mut record = session
        .runtime
        .recovery
        .clone()
        .filter(|record| {
            matches!(
                record.state,
                RecoveryState::Waiting | RecoveryState::Attempting
            )
        })
        .unwrap_or_else(|| RecoveryRecord {
            operation_id: uuid::Uuid::new_v4().to_string(),
            run_id: uuid::Uuid::new_v4().to_string(),
            revision: 0,
            state: RecoveryState::Attempting,
            policy: budget.policy().clone(),
            policy_source: session.recovery_policy_source,
            manual: false,
            retries_used: budget.retries_used(),
            latest_error: RecoveryError {
                category: "Timeout".into(),
                title: "Recovery deadline exhausted".into(),
                explanation: "Task execution admission exceeded the recovery time budget".into(),
                suggested_action: "Retry when execution is available".into(),
                is_retryable: true,
                raw_error: "Recovery deadline exhausted".into(),
            },
            next_retry_at_ms: None,
            deadline_at_ms: Some(now_ms()),
            terminal_reason: None,
            attempts: Vec::new(),
        });
    record.state = RecoveryState::Exhausted;
    record.revision = record.revision.saturating_add(1);
    record.next_retry_at_ms = None;
    record.terminal_reason = Some("deadline_exhausted".into());
    session.update_recovery(Some(record));
    session.set_runtime_state(
        SessionState::Error,
        Some("Recovery deadline exhausted".into()),
    );
}

pub async fn within_budget<T>(
    session_arc: &Arc<Mutex<ChatSession>>,
    future: impl std::future::Future<Output = T>,
) -> Option<T> {
    let (budget, cancellation) = {
        let session = session_arc.lock().await;
        (session.recovery_budget.clone(), session.execution_cancellation.clone())
    };
    let Some(budget) = budget else {
        return Some(future.await);
    };
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => None,
        _ = budget.stopped() => {
            if budget.deadline_remaining().is_zero() {
                exhaust_deadline(&mut *session_arc.lock().await, &budget);
            }
            None
        },
        output = future => Some(output),
    }
}

pub async fn handle_failure(
    app: &crate::app_state::AppState,
    session_arc: &Arc<Mutex<ChatSession>>,
    error: &super::stream_core::LlmStreamError,
) -> bool {
    if let Some(budget) = session_arc.lock().await.recovery_budget.as_ref() {
        budget.start_recovery();
    }
    let Some(Ok(operation)) = within_budget(
        session_arc,
        super::session_runtime::begin_board_operation(app, session_arc),
    )
    .await
    else {
        return false;
    };
    let (policy, source) = {
        let s = session_arc.lock().await;
        let Some(budget) = &s.recovery_budget else {
            return false;
        };
        (budget.policy().clone(), s.recovery_policy_source)
    };
    let info = refact_core::retry_policy::user_error_info(
        refact_core::retry_policy::classify_user_error(&error.message),
    );
    let mut diagnostic = RecoveryError {
        category: format!("{:?}", info.category),
        title: info.title.into(),
        explanation: info.explanation.into(),
        suggested_action: info.suggested_action.into(),
        is_retryable: info.is_retryable,
        raw_error: super::diagnostics::safe_provider_error_diagnostic(&error.message),
    };
    if error.partial_output_emitted {
        diagnostic.suggested_action = "The provider already returned partial output. Review it, then retry or continue manually.".into();
    }
    let (budget, notify, retry_notify, next_at, run_id) = {
        let mut s = session_arc.lock().await;
        if s.abort_flag.load(Ordering::SeqCst) || error.retry_decision().is_user_cancelled() {
            return false;
        }
        let budget = s
            .recovery_budget
            .clone()
            .unwrap_or_else(|| Arc::new(RecoveryBudget::new(policy.clone())));
        budget.start_recovery();
        s.recovery_budget = Some(budget.clone());
        let now = now_ms();
        let mut record = s
            .runtime
            .recovery
            .clone()
            .filter(|r| matches!(r.state, RecoveryState::Attempting | RecoveryState::Waiting))
            .unwrap_or_else(|| RecoveryRecord {
                operation_id: uuid::Uuid::new_v4().to_string(),
                run_id: uuid::Uuid::new_v4().to_string(),
                revision: 0,
                state: RecoveryState::Attempting,
                policy,
                policy_source: source,
                manual: false,
                retries_used: 0,
                latest_error: diagnostic.clone(),
                next_retry_at_ms: None,
                deadline_at_ms: Some(
                    now.saturating_add(
                        budget
                            .deadline_remaining()
                            .as_millis()
                            .min(u64::MAX as u128) as u64,
                    ),
                ),
                terminal_reason: None,
                attempts: Vec::new(),
            });
        record.revision = record.revision.saturating_add(1);
        record.retries_used = budget.retries_used();
        record.latest_error = diagnostic.clone();
        let no_new_send = record
            .attempts
            .last()
            .is_some_and(|attempt| attempt.retry_number == record.retries_used);
        record.attempts.push(RecoveryAttempt {
            at_ms: now,
            retry_number: record.retries_used,
            error: Some(diagnostic),
            outcome: "failed".into(),
        });
        if record.attempts.len() > 101 {
            record.attempts.remove(0);
        }
        let eligible = error.permits_automatic_retry()
            && !no_new_send
            && budget.sends_used() > 0
            && (record.manual
                || (record.policy.mode == RecoveryMode::Transient
                    && error.retry_decision().is_retryable_transient()));
        let exhausted = budget.check().is_err() || budget.sends_used() > record.policy.max_retries;
        record.state = if exhausted {
            RecoveryState::Exhausted
        } else if eligible {
            RecoveryState::Waiting
        } else {
            RecoveryState::NeedsAction
        };
        let next = now.saturating_add(automatic_retry_delay_ms(
            &record.policy,
            record.retries_used,
            error,
        ));
        record.next_retry_at_ms = (record.state == RecoveryState::Waiting).then_some(next);
        if exhausted {
            record.terminal_reason = Some(
                if budget.deadline_remaining().is_zero() {
                    "deadline_exhausted"
                } else {
                    "retry_limit_exhausted"
                }
                .into(),
            );
        }
        let run_id = record.run_id.clone();
        let waiting = record.state == RecoveryState::Waiting;
        s.preserve_interrupted_recovery_output();
        let mut message =
            super::diagnostics::make_ui_only_error_message(&record.latest_error.raw_error);
        message.extra.insert(
            "error_info".into(),
            serde_json::to_value(&record.latest_error).expect("recovery error is serializable"),
        );
        message.extra.insert(
            "recovery_operation_id".into(),
            serde_json::json!(record.operation_id),
        );
        message
            .extra
            .insert("recovery_run_id".into(), serde_json::json!(record.run_id));
        s.append_error_message(message);
        s.update_recovery(Some(record));
        s.set_runtime_state(
            if waiting {
                SessionState::Generating
            } else {
                SessionState::Error
            },
            if waiting {
                None
            } else {
                Some(info.title.into())
            },
        );
        if !waiting {
            return false;
        }
        (
            budget,
            s.execution_cancellation.clone(),
            s.recovery_notify.clone(),
            next,
            run_id,
        )
    };
    super::trajectories::maybe_save_trajectory_background(
        app.clone(),
        session_arc.clone(),
    );
    drop(operation);
    wait_for_retry(session_arc, budget, notify, retry_notify, next_at, run_id).await
}

pub async fn wait_for_retry(
    session_arc: &Arc<Mutex<ChatSession>>,
    budget: Arc<RecoveryBudget>,
    cancellation: tokio_util::sync::CancellationToken,
    retry_notify: Arc<tokio::sync::Notify>,
    next_at: u64,
    run_id: String,
) -> bool {
    {
        let s = session_arc.lock().await;
        if s.abort_flag.load(Ordering::SeqCst) || budget.check().is_err() {
            return false;
        }
    }
    let wait = std::time::Duration::from_millis(next_at.saturating_sub(now_ms()));
    let elapsed = tokio::select! {
        biased;
        _ = cancellation.cancelled() => false,
        _ = budget.stopped() => false,
        _ = tokio::time::sleep(wait) => true,
        _ = retry_notify.notified() => true,
    };
    let mut s = session_arc.lock().await;
    while retry_notify.notified().now_or_never().is_some() {}
    if s.abort_flag.load(Ordering::SeqCst) {
        return false;
    }
    let Some(mut record) = s
        .runtime
        .recovery
        .clone()
        .filter(|r| r.run_id == run_id && r.state == RecoveryState::Waiting)
    else {
        return false;
    };
    record.revision = record.revision.saturating_add(1);
    record.next_retry_at_ms = None;
    let ready = elapsed && budget.check().is_ok();
    record.state = if ready {
        RecoveryState::Attempting
    } else {
        RecoveryState::Exhausted
    };
    if !ready {
        record.terminal_reason = Some("deadline_exhausted".into());
    }
    s.update_recovery(Some(record));
    s.set_runtime_state(
        if ready {
            SessionState::Idle
        } else {
            SessionState::Error
        },
        None,
    );
    ready
}

/// A failed operation the conversation has already moved past: a user turn or an accepted
/// assistant reply follows its latest error. Restored chats drop such records so a stale
/// failure does not keep holding the goal and deliveries.
pub(crate) fn superseded_by_later_turn(
    record: &RecoveryRecord,
    messages: &[crate::call_validation::ChatMessage],
) -> bool {
    if !matches!(
        record.state,
        RecoveryState::NeedsAction | RecoveryState::Exhausted | RecoveryState::Cancelled
    ) {
        return false;
    }
    let Some(host) = messages.iter().rposition(|message| {
        message.role == refact_chat_api::internal_roles::ERROR_ROLE
            && message
                .extra
                .get("recovery_operation_id")
                .and_then(|id| id.as_str())
                == Some(record.operation_id.as_str())
    }) else {
        return false;
    };
    messages[host + 1..].iter().any(|message| {
        message.role == "user"
            || (message.role == "assistant"
                && !super::diagnostics::is_ui_only_message(message)
                && message.finish_reason.as_deref() != Some("interrupted"))
    })
}

pub fn succeeded(session: &mut ChatSession) {
    if let Some(mut record) = session.runtime.recovery.clone() {
        if matches!(
            record.state,
            RecoveryState::Waiting | RecoveryState::Attempting
        ) {
            record.retries_used = session
                .recovery_budget
                .as_ref()
                .map(|b| b.retries_used())
                .unwrap_or(record.retries_used);
            record.attempts.push(RecoveryAttempt {
                at_ms: now_ms(),
                retry_number: record.retries_used,
                error: None,
                outcome: "succeeded".into(),
            });
            if record.attempts.len() > 101 {
                record.attempts.remove(0);
            }
            record.state = RecoveryState::Succeeded;
            record.revision = record.revision.saturating_add(1);
            record.next_retry_at_ms = None;
            record.terminal_reason = Some("succeeded".into());
            session.update_recovery(Some(record));
        } else if record.state != RecoveryState::Succeeded {
            // A request that was not a retry of this failed operation succeeded, so the
            // conversation has moved past it: keep the failure where it happened and stop
            // treating it as live (it would otherwise keep holding the goal and deliveries).
            session.archive_recovery();
            session.update_recovery(None);
        }
    }
    session.recovery_budget = None;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(policy: RecoveryPolicy) -> RecoveryRecord {
        RecoveryRecord {
            operation_id: "operation".into(),
            run_id: "run".into(),
            revision: 7,
            state: RecoveryState::Waiting,
            policy,
            policy_source: RecoveryPolicySource::Thread,
            manual: true,
            retries_used: 0,
            latest_error: RecoveryError {
                category: "AuthenticationFailed".into(),
                title: "Authentication failed".into(),
                explanation: "Expired token".into(),
                suggested_action: "Sign in".into(),
                is_retryable: false,
                raw_error: "redacted".into(),
            },
            next_retry_at_ms: Some(now_ms() + 60_000),
            deadline_at_ms: Some(now_ms() + 120_000),
            terminal_reason: None,
            attempts: Vec::new(),
        }
    }

    fn stamped_value(record: &RecoveryRecord) -> serde_json::Value {
        let mut value = serde_json::to_value(record).unwrap();
        for attempt in value["attempts"].as_array_mut().unwrap() {
            attempt["error"] = serde_json::Value::Null;
        }
        value
    }

    #[tokio::test(start_paused = true)]
    async fn abort_waiting_recovery_preserves_partial_as_inert_artifact() {
        let policy = RecoveryPolicy::default();
        let mut session = ChatSession::new("recovery-stop".into());
        let budget = Arc::new(RecoveryBudget::new_manual(policy.clone()));
        session.recovery_budget = Some(budget.clone());
        session.runtime.recovery = Some(record(policy));
        session
            .start_stream()
            .expect("draft stream must exist before Stop");
        session.draft_message.as_mut().unwrap().content =
            crate::call_validation::ChatContent::SimpleText("accepted partial".into());
        let notify = session.execution_cancellation.clone();
        let retry = session.recovery_notify.clone();
        let session = Arc::new(Mutex::new(session));
        let mut waiter = Box::pin(wait_for_retry(
            &session,
            budget.clone(),
            notify,
            retry,
            now_ms() + 60_000,
            "run".into(),
        ));
        assert!(matches!(
            futures::poll!(&mut waiter),
            std::task::Poll::Pending
        ));
        session.lock().await.apply_priority_abort();
        assert!(!waiter.await);
        let session = session.lock().await;
        let archived = session
            .messages
            .iter()
            .find(|m| m.content.content_text_only() == "accepted partial")
            .expect("Stop must preserve partial output");
        assert!(super::super::diagnostics::is_ui_only_message(archived));
        assert!(
            super::super::diagnostics::filter_ui_only_messages(vec![archived.clone()]).is_empty()
        );
        assert_eq!(
            session.runtime.recovery.as_ref().unwrap().state,
            RecoveryState::Cancelled
        );
        assert_eq!(budget.reserve_send(), Err("Recovery cancelled".into()));
    }

    #[tokio::test(start_paused = true)]
    async fn retry_wait_refuses_stale_run_identity() {
        let policy = RecoveryPolicy::default();
        let budget = Arc::new(RecoveryBudget::new_manual(policy.clone()));
        let mut session = ChatSession::new("recovery-stale".into());
        session.runtime.recovery = Some(record(policy));
        session.runtime.recovery.as_mut().unwrap().run_id = "replacement".into();
        let notify = session.execution_cancellation.clone();
        let retry = session.recovery_notify.clone();
        let session = Arc::new(Mutex::new(session));
        assert!(!wait_for_retry(&session, budget, notify, retry, now_ms(), "run".into()).await);
        let session = session.lock().await;
        assert_eq!(
            session.runtime.recovery.as_ref().unwrap().run_id,
            "replacement"
        );
        assert_eq!(
            session.runtime.recovery.as_ref().unwrap().state,
            RecoveryState::Waiting
        );
        assert_eq!(session.runtime.recovery.as_ref().unwrap().revision, 7);
    }
    async fn failure_test_app() -> crate::app_state::AppState {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        crate::app_state::AppState::from_gcx(gcx).await
    }

    fn stream_error(message: &str) -> super::super::stream_core::LlmStreamError {
        super::super::stream_core::LlmStreamError::new(message, true)
    }

    #[tokio::test]
    async fn generation_scope_refusal_stops_manual_recovery() {
        use crate::privacy::filename_filter::{PathCheckError, UNVERIFIED_CHECKOUT_REFUSAL};
        let app = failure_test_app().await;
        let mut session = ChatSession::new("scope-refusal".into());
        session.runtime.recovery = Some(record(RecoveryPolicy::default()));
        // A manual budget starts with the original send already counted.
        let budget = Arc::new(RecoveryBudget::new_manual(RecoveryPolicy::default()));
        session.recovery_budget = Some(budget.clone());
        let session = Arc::new(Mutex::new(session));
        let error = super::super::generation::stream_privacy_error(PathCheckError::Refused(
            format!("{UNVERIFIED_CHECKOUT_REFUSAL} (fixture)"),
        ));
        assert!(!error.permits_automatic_retry(), "generation lost the scoped refusal: {error}");
        assert!(!handle_failure(&app, &session, &error).await);
        let session = session.lock().await;
        let record = session.runtime.recovery.as_ref().unwrap();
        assert!(record.manual);
        assert_eq!(record.state, RecoveryState::NeedsAction);
        assert!(record.next_retry_at_ms.is_none());
        assert_eq!(budget.sends_used(), 1);
    }

    #[tokio::test]
    async fn handle_failure_after_visible_output_requires_manual_retry() {
        let app = failure_test_app().await;
        let mut session = ChatSession::new("failure-partial".into());
        let budget = Arc::new(RecoveryBudget::new(RecoveryPolicy::default()));
        budget.reserve_send().unwrap();
        session.recovery_budget = Some(budget.clone());
        session.start_stream().unwrap();
        session.draft_message.as_mut().unwrap().content =
            crate::call_validation::ChatContent::SimpleText("accepted partial".into());
        let session = Arc::new(Mutex::new(session));
        let error = stream_error("LLM error (503 Service Unavailable): overloaded");
        assert!(error.retry_decision().is_retryable_transient());
        assert!(!handle_failure(&app, &session, &error).await);
        let session = session.lock().await;
        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.messages[0].role, "assistant");
        assert_eq!(
            session.messages[0].content.content_text_only(),
            "accepted partial"
        );
        assert!(super::super::diagnostics::is_ui_only_message(
            &session.messages[0]
        ));
        let record = session.runtime.recovery.as_ref().unwrap();
        assert_eq!(record.state, RecoveryState::NeedsAction);
        assert_eq!(record.attempts.len(), 1);
        assert!(record.next_retry_at_ms.is_none());
        assert_eq!(budget.sends_used(), 1);
        let message = &session.messages[1];
        assert_eq!(message.role, "error");
        assert_eq!(message.extra["recovery_operation_id"], record.operation_id);
        assert_eq!(message.extra["recovery_run_id"], record.run_id);
        assert_eq!(
            message.extra["error_info"],
            serde_json::to_value(&record.latest_error).unwrap()
        );
        assert_eq!(message.extra["recovery_record"], stamped_value(record));
        assert!(session.draft_message.is_none());
    }

    #[tokio::test]
    async fn handle_failure_collapses_only_same_operation_and_refreshes_run() {
        let app = failure_test_app().await;
        let policy = RecoveryPolicy {
            mode: RecoveryMode::Off,
            ..RecoveryPolicy::default()
        };
        let mut session = ChatSession::new("failure-repeat".into());
        session.recovery_budget = Some(Arc::new(RecoveryBudget::new(policy.clone())));
        let mut recovery = record(policy);
        recovery.state = RecoveryState::Attempting;
        recovery.manual = false;
        session.runtime.recovery = Some(recovery);
        let session = Arc::new(Mutex::new(session));
        let error = stream_error("LLM error (401 Unauthorized): expired token");
        assert!(!handle_failure(&app, &session, &error).await);
        let first_id = {
            let mut session = session.lock().await;
            assert_eq!(session.messages.len(), 1);
            let id = session.messages[0].message_id.clone();
            let recovery = session.runtime.recovery.as_mut().unwrap();
            recovery.state = RecoveryState::Attempting;
            recovery.run_id = "manual-retry-run".into();
            id
        };
        assert!(!handle_failure(&app, &session, &error).await);
        {
            let mut session = session.lock().await;
            assert_eq!(session.messages.len(), 1);
            assert_eq!(session.messages[0].message_id, first_id);
            assert_eq!(session.messages[0].extra["repeat_count"], 2);
            assert_eq!(
                session.messages[0].extra["recovery_run_id"],
                "manual-retry-run"
            );
            assert_eq!(
                session.messages[0].extra["recovery_record"]["run_id"],
                "manual-retry-run"
            );
            assert_eq!(session.runtime.recovery.as_ref().unwrap().attempts.len(), 2);
            session.runtime.recovery = None;
        }
        assert!(!handle_failure(&app, &session, &error).await);
        let session = session.lock().await;
        assert_eq!(session.messages.len(), 2);
        assert_ne!(session.messages[1].message_id, first_id);
        assert_ne!(
            session.messages[1].extra["recovery_operation_id"],
            "operation"
        );
        assert_eq!(session.messages[0].extra["repeat_count"], 2);
        assert_eq!(
            session.messages[1].extra["recovery_record"],
            stamped_value(session.runtime.recovery.as_ref().unwrap())
        );
    }

    async fn settings_notice_session(project: &std::path::Path) -> Arc<Mutex<ChatSession>> {
        let path = crate::runtime_settings::project_coordination_path(project);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "recovery_max_retries: 101\n").unwrap();
        let mut session = ChatSession::new(format!("settings-notice-{}", uuid::Uuid::new_v4()));
        session.work_project_root = Some(project.to_path_buf());
        let prompt = crate::call_validation::ChatMessage::new("user".into(), "hello".into());
        session.add_message(prompt);
        Arc::new(Mutex::new(session))
    }

    fn settings_notices(session: &ChatSession) -> usize {
        let source = serde_json::json!("chat.recovery_settings");
        session
            .messages
            .iter()
            .chain(session.post_tool_side_effects.iter())
            .filter(|m| m.extra.get("event").and_then(|e| e.get("source")) == Some(&source))
            .count()
    }

    #[tokio::test]
    #[serial_test::serial(runtime_settings)]
    async fn settings_notice_settles_when_the_turn_ends_before_its_boundary() {
        crate::runtime_settings::reset_for_test();
        let project = tempfile::tempdir().unwrap();
        let session_arc = settings_notice_session(project.path()).await;
        install_budget(&session_arc).await.unwrap();
        let mut session = session_arc.lock().await;
        let turn_only = crate::call_validation::ChatMessage::new("user".into(), "turn".into());
        session.last_prompt_messages = vec![turn_only];
        session.set_runtime_state(
            SessionState::Error,
            Some("failed before the boundary".into()),
        );
        assert!(
            session.post_tool_side_effects.is_empty(),
            "the notice stayed queued"
        );
        assert_eq!(settings_notices(&session), 1);
        assert!(
            session.last_prompt_messages.is_empty(),
            "turn-only state was kept"
        );
        drop(session);
        crate::runtime_settings::reset_for_test();
    }

    #[tokio::test]
    #[serial_test::serial(runtime_settings)]
    async fn complete_thread_recovery_override_shows_no_settings_notice() {
        crate::runtime_settings::reset_for_test();
        let project = tempfile::tempdir().unwrap();
        let session_arc = settings_notice_session(project.path()).await;
        session_arc.lock().await.thread.recovery_policy = Some(RecoveryPolicyOverrides {
            mode: Some(RecoveryMode::Transient),
            max_retries: Some(1),
            delay_ms: Some(0),
            total_timeout_ms: Some(1_000),
        });
        install_budget(&session_arc).await.unwrap();
        let session = session_arc.lock().await;
        assert_eq!(session.recovery_policy_source, RecoveryPolicySource::Thread);
        assert_eq!(settings_notices(&session), 0);
        drop(session);
        crate::runtime_settings::reset_for_test();
    }

    fn assistant_calling(id: &str) -> crate::call_validation::ChatMessage {
        use crate::call_validation::{ChatMessage, ChatToolCall, ChatToolFunction};
        ChatMessage {
            role: "assistant".into(),
            tool_calls: Some(vec![ChatToolCall {
                id: id.into(),
                index: None,
                function: ChatToolFunction {
                    name: "python".into(),
                    arguments: "{}".into(),
                },
                tool_type: "function".into(),
                extra_content: None,
                started_at_ms: None,
                completed_at_ms: None,
            }]),
            ..Default::default()
        }
    }

    fn tool_result(id: &str, text: &str) -> crate::call_validation::ChatMessage {
        crate::call_validation::ChatMessage {
            role: "tool".into(),
            tool_call_id: id.into(),
            content: crate::call_validation::ChatContent::SimpleText(text.into()),
            ..Default::default()
        }
    }

    fn roles(session: &ChatSession) -> Vec<String> {
        session
            .messages
            .iter()
            .map(|m| {
                if is_settings_notice(m) {
                    "notice".to_string()
                } else {
                    m.role.clone()
                }
            })
            .collect()
    }

    #[test]
    fn board_interruption_keeps_settings_notices_out_of_an_open_tool_window() {
        let mut session = ChatSession::new("settings-notice-window".into());
        session.add_message(crate::call_validation::ChatMessage::new(
            "user".into(),
            "run it".into(),
        ));
        session.add_message(assistant_calling("call-1"));
        session.set_runtime_state(SessionState::ExecutingTools, None);
        queue_notice(&mut session, "Coordination settings were not applied.");
        crate::chat::session_runtime::interrupt_board_execution(
            &mut session,
            crate::tasks::admission::ExecutionUnavailable::Missing,
        );
        assert_eq!(session.runtime.state, SessionState::Interrupted);
        assert_eq!(
            roles(&session),
            ["user", "assistant"],
            "a settings notice landed inside the open tool window"
        );
        assert!(
            has_queued_settings_notice(&session) && session.pending_deliveries.is_empty(),
            "the notice left its place in the post-tool queue"
        );
        session.clear_pending_tool_calls_for_interruption();
        assert_eq!(
            roles(&session),
            ["user", "assistant", "tool"],
            "the dangling tool call was not closed"
        );
        assert_eq!(session.messages[2].tool_call_id, "call-1");
        session.drain_post_tool_side_effects();
        assert_eq!(roles(&session), ["user", "assistant", "tool", "notice"]);
        assert!(session.post_tool_side_effects.is_empty());
    }

    #[test]
    fn same_state_terminal_update_delivers_a_queued_settings_notice() {
        let mut session = ChatSession::new("settings-notice-same-state".into());
        session.add_message(crate::call_validation::ChatMessage::new(
            "user".into(),
            "run it".into(),
        ));
        session.add_message(assistant_calling("call-1"));
        session.set_runtime_state(SessionState::WaitingUserInput, None);
        session.last_prompt_messages = vec![crate::call_validation::ChatMessage::new(
            "user".into(),
            "turn".into(),
        )];
        queue_notice(&mut session, "Coordination settings were not applied.");
        // The tool window closes without a drain; the state is already terminal.
        session.add_message(tool_result("call-1", "done"));
        session.set_runtime_state(SessionState::WaitingUserInput, None);
        assert_eq!(
            roles(&session),
            ["user", "assistant", "tool", "notice"],
            "the same-state update stranded the notice"
        );
        assert!(session.post_tool_side_effects.is_empty());
        assert!(
            session.last_prompt_messages.is_empty(),
            "turn-only state was kept"
        );
    }

    #[tokio::test]
    async fn settings_notices_show_only_in_the_turn_that_owns_them() {
        let app = crate::app_state::AppState::from_gcx(
            crate::global_context::tests::make_test_gcx().await,
        )
        .await;
        let chat_id = format!("settings-notice-owner-{}", uuid::Uuid::new_v4());
        let mut session = ChatSession::new(chat_id.clone());
        session.add_message(crate::call_validation::ChatMessage::new(
            "user".into(),
            "first".into(),
        ));
        session.add_message(assistant_calling("call-1"));
        session.add_message(tool_result("call-1", "running in the background"));
        session.add_message(crate::call_validation::ChatMessage::new(
            "assistant".into(),
            "done".into(),
        ));
        session.set_runtime_state(SessionState::Completed, None);
        let session = Arc::new(Mutex::new(session));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.clone(), session.clone());
        let first = SettingsNoticeOwner::of_chat(&app, &chat_id).await;
        assert!(first.is_some());
        let shown = |live: &ChatSession, text: &str| {
            live.messages
                .iter()
                .chain(live.post_tool_side_effects.iter())
                .any(|m| m.content.content_text_only() == text)
        };

        // At rest, in its own prompt: shown now, not held for a later turn.
        notify_settings_fallback(&app, &chat_id, first.clone(), "first notice".into()).await;
        {
            let live = session.lock().await;
            assert_eq!(
                roles(&live).last().map(String::as_str),
                Some("notice"),
                "a notice at rest waited for a later turn"
            );
            assert!(live.post_tool_side_effects.is_empty());
        }

        // No owner could be established: dropped.
        notify_settings_fallback(&app, &chat_id, None, "ownerless notice".into()).await;
        // The next prompt is running: a late notice from the first turn is not shown in it.
        {
            let mut live = session.lock().await;
            live.add_message(crate::call_validation::ChatMessage::new(
                "user".into(),
                "second".into(),
            ));
            live.set_runtime_state(SessionState::Generating, None);
            live.turn_depth = 1;
        }
        notify_settings_fallback(&app, &chat_id, first, "late notice".into()).await;
        // A turn that was stopped no longer owns its notices, even in the same prompt.
        let second = SettingsNoticeOwner::of_chat(&app, &chat_id).await;
        {
            let mut live = session.lock().await;
            live.abort_stream();
            live.abort_flag.store(false, Ordering::SeqCst);
            live.turn_depth = 0;
        }
        notify_settings_fallback(&app, &chat_id, second, "stopped notice".into()).await;
        let mut live = session.lock().await;
        live.set_runtime_state(SessionState::Completed, None);
        live.drain_post_tool_side_effects();
        for dropped in ["ownerless notice", "late notice", "stopped notice"] {
            assert!(!shown(&*live, dropped), "{dropped} was shown");
        }
        assert!(live
            .messages
            .iter()
            .all(|m| !m.extra.contains_key(SETTINGS_NOTICE_OWNER)));
    }

    /// Queues a settings notice for the session's current turn.
    fn queue_notice(session: &mut ChatSession, text: &str) {
        let owner = SettingsNoticeOwner::capture(session);
        queue_settings_notice(session, &owner, None, text.into());
    }

    #[test]
    fn a_notice_from_an_aborted_turn_never_shows_in_the_next_prompt() {
        let mut session = ChatSession::new("settings-notice-aborted".into());
        let first = crate::call_validation::ChatMessage::new("user".into(), "first".into());
        session.add_message(first);
        session.set_runtime_state(SessionState::Generating, None);
        session.turn_depth = 1;
        queue_notice(&mut session, "Coordination settings were not applied.");
        session.abort_stream();
        session.turn_depth = 0;
        let second = crate::call_validation::ChatMessage::new("user".into(), "second".into());
        session.add_message(second);
        session.drain_post_tool_side_effects();
        session.set_runtime_state(SessionState::Completed, None);
        assert!(
            !roles(&session).iter().any(|role| role == "notice"),
            "a notice from the aborted turn showed in the next prompt"
        );
        assert!(!has_queued_settings_notice(&session));
    }

    #[test]
    fn the_side_effect_drain_drops_a_notice_whose_prompt_passed() {
        let mut session = ChatSession::new("settings-notice-passed".into());
        let first = crate::call_validation::ChatMessage::new("user".into(), "first".into());
        session.add_message(first);
        session.add_message(assistant_calling("call-1"));
        queue_notice(&mut session, "Coordination settings were not applied.");
        session.add_message(tool_result("call-1", "done"));
        let second = crate::call_validation::ChatMessage::new("user".into(), "second".into());
        session.add_message(second);
        session.drain_post_tool_side_effects();
        assert_eq!(roles(&session), ["user", "assistant", "tool", "user"]);
        assert!(session.post_tool_side_effects.is_empty());
    }

    #[test]
    fn recovery_updates_stamp_latest_error_and_archive_without_duplicates() {
        let mut session = ChatSession::new("recovery-stamping".into());
        let mut recovery = record(RecoveryPolicy::default());
        assert!(session.messages.is_empty());
        session.update_recovery(Some(recovery.clone()));
        assert_eq!(session.messages.len(), 1);
        assert_eq!(session.messages[0].content.content_text_only(), "redacted");
        assert_eq!(
            session.messages[0].extra["recovery_operation_id"],
            serde_json::json!(recovery.operation_id)
        );
        recovery.state = RecoveryState::Exhausted;
        recovery.revision += 1;
        session.update_recovery(Some(recovery.clone()));
        assert_eq!(session.messages.len(), 1);
        assert_eq!(
            session.messages[0].extra["recovery_record"]["state"],
            "exhausted"
        );
        recovery.state = RecoveryState::Succeeded;
        recovery.revision += 1;
        session.update_recovery(Some(recovery.clone()));
        assert_eq!(
            session.messages[0].extra["recovery_record"]["state"],
            "succeeded"
        );
        session.archive_recovery();
        assert_eq!(session.messages.len(), 1);
        let mut empty = ChatSession::new("successful".into());
        empty.update_recovery(Some(recovery));
        empty.archive_recovery();
        assert!(empty.messages.is_empty());
    }

    #[test]
    fn stamped_record_drops_attempt_diagnostics_but_runtime_record_keeps_them() {
        let mut session = ChatSession::new("recovery-stamp-size".into());
        let mut recovery = record(RecoveryPolicy::default());
        recovery.retries_used = 2;
        recovery.attempts = (0..2)
            .map(|retry_number| RecoveryAttempt {
                at_ms: 10 + retry_number as u64,
                retry_number,
                error: Some(RecoveryError {
                    raw_error: "x".repeat(2_000),
                    ..recovery.latest_error.clone()
                }),
                outcome: "failed".into(),
            })
            .collect();
        session.update_recovery(Some(recovery.clone()));
        recovery.revision += 1;
        recovery.state = RecoveryState::Exhausted;
        session.update_recovery(Some(recovery.clone()));

        assert_eq!(session.messages.len(), 1);
        let stamped = &session.messages[0].extra["recovery_record"];
        assert_eq!(stamped, &stamped_value(&recovery));
        assert_eq!(stamped["latest_error"]["raw_error"], "redacted");
        let runtime = session.runtime.recovery.as_ref().unwrap();
        assert_eq!(
            serde_json::to_value(runtime).unwrap(),
            serde_json::to_value(&recovery).unwrap()
        );
        assert!(runtime.attempts.iter().all(|attempt| attempt
            .error
            .as_ref()
            .is_some_and(|error| error.raw_error.len() == 2_000)));
    }

    #[test]
    fn recovery_archive_fallback_precedes_new_user_and_interrupts_waiting() {
        let mut session = ChatSession::new("recovery-archive".into());
        session.runtime.recovery = Some(record(RecoveryPolicy::default()));
        assert!(session.messages.is_empty());
        session.archive_recovery();
        session.add_message(crate::call_validation::ChatMessage::new(
            "user".into(),
            "next".into(),
        ));
        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.messages[0].role, "error");
        assert_eq!(
            session.messages[0].extra["recovery_record"]["state"],
            "cancelled"
        );
        assert_eq!(
            session.messages[0].extra["recovery_record"]["terminal_reason"],
            "superseded"
        );
        assert_eq!(session.messages[1].role, "user");
    }

    #[test]
    fn later_success_releases_a_failed_recovery_and_keeps_its_error_in_place() {
        use super::super::types::{ChatEvent, EventEnvelope};
        for state in [
            RecoveryState::NeedsAction,
            RecoveryState::Exhausted,
            RecoveryState::Cancelled,
        ] {
            let mut session = ChatSession::new("recovery-moved-on".into());
            let mut recovery = record(RecoveryPolicy::default());
            recovery.state = state;
            recovery.next_retry_at_ms = None;
            session.update_recovery(Some(recovery.clone()));
            session.add_message(crate::call_validation::ChatMessage::new(
                "assistant".into(),
                "continued without retrying".into(),
            ));
            session.recovery_budget =
                Some(Arc::new(RecoveryBudget::new(RecoveryPolicy::default())));
            let mut events = session.subscribe();

            succeeded(&mut session);

            assert!(session.runtime.recovery.is_none(), "{state:?}");
            assert!(session.recovery_budget.is_none());
            assert_eq!(session.messages.len(), 2);
            assert_eq!(session.messages[0].role, "error");
            assert_eq!(
                session.messages[0].extra["recovery_record"],
                stamped_value(&recovery)
            );
            let mut released = false;
            while let Ok(json) = events.try_recv() {
                let envelope: EventEnvelope = serde_json::from_str(&json).unwrap();
                released |= matches!(
                    envelope.event,
                    ChatEvent::RecoveryUpdated {
                        recovery: None
                    }
                );
            }
            assert!(released, "{state:?} must be released to clients");
        }

        let mut retried = ChatSession::new("recovery-retried".into());
        retried.update_recovery(Some(record(RecoveryPolicy::default())));
        succeeded(&mut retried);
        assert_eq!(
            retried.runtime.recovery.as_ref().unwrap().state,
            RecoveryState::Succeeded
        );
    }

    #[test]
    fn only_a_later_accepted_turn_supersedes_a_failed_recovery() {
        use crate::call_validation::ChatMessage;
        let mut session = ChatSession::new("recovery-superseded".into());
        let mut recovery = record(RecoveryPolicy::default());
        recovery.state = RecoveryState::NeedsAction;
        session.update_recovery(Some(recovery.clone()));
        let host = session.messages[0].clone();
        assert_eq!(host.role, "error");

        let mut interrupted = ChatMessage::new("assistant".into(), "partial".into());
        interrupted.finish_reason = Some("interrupted".into());
        let mut notice = ChatMessage::new("assistant".into(), "notice".into());
        notice
            .extra
            .insert("_ui_only".into(), serde_json::Value::Bool(true));
        let quiet = vec![
            host.clone(),
            interrupted,
            notice,
            ChatMessage::new("event".into(), "background agent finished".into()),
        ];
        assert!(!superseded_by_later_turn(&recovery, &quiet));

        for role in ["assistant", "user"] {
            let mut moved = quiet.clone();
            moved.push(ChatMessage::new(role.into(), "next".into()));
            assert!(superseded_by_later_turn(&recovery, &moved), "{role}");
            for state in [RecoveryState::Waiting, RecoveryState::Attempting] {
                let in_flight = RecoveryRecord {
                    state,
                    ..recovery.clone()
                };
                assert!(!superseded_by_later_turn(&in_flight, &moved));
            }
            let other = RecoveryRecord {
                operation_id: "other-operation".into(),
                ..recovery.clone()
            };
            assert!(!superseded_by_later_turn(&other, &moved));

            moved.push(host.clone());
            assert!(!superseded_by_later_turn(&recovery, &moved), "{role}");
        }
    }
}
