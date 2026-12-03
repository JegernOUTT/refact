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
    let (root, overrides, existing) = {
        let s = session_arc.lock().await;
        (
            s.work_project_root.clone(),
            s.thread.recovery_policy.clone().filter(|p| !p.is_empty()),
            s.recovery_budget.clone(),
        )
    };
    if existing.is_some() {
        return Ok(());
    }
    let (policy, mut source) =
        crate::runtime_settings::effective_recovery_policy(root.as_deref()).await?;
    let policy = if let Some(overrides) = overrides {
        source = RecoveryPolicySource::Thread;
        overrides.resolve(policy)?
    } else {
        policy
    };
    let mut session = session_arc.lock().await;
    session.recovery_policy_source = source;
    session.recovery_budget = Some(Arc::new(RecoveryBudget::new(policy)));
    Ok(())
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
        super::super::stream_core::LlmStreamError {
            message: message.into(),
            partial_output_emitted: true,
        }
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
