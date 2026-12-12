use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::sync::Mutex as AMutex;

use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::{ChatContent, ChatMessage, ContextEnum};
use crate::chat::internal_roles::{self, EventSubkind};
use crate::chat::types::{ChatSession, GoalStatus, PendingDelivery, PushMode};

const GOAL_CONTROL_SOURCE: &str = "tool.goal_pursuit";
const MIN_SNOOZE_MINUTES: u64 = 1;
const MAX_SNOOZE_MINUTES: u64 = 24 * 60;

#[derive(Clone, Default)]
pub struct GoalPauseReceipt(Arc<Mutex<Option<(u32, Option<u64>)>>>);

impl GoalPauseReceipt {
    pub(crate) fn matches(&self, session: &ChatSession) -> bool {
        let Some((version, until_ms)) = *self.0.lock().unwrap() else {
            return false;
        };
        session.goal.as_ref().is_some_and(|goal| {
            goal.active
                && goal.version == version
                && match until_ms {
                    Some(until) => {
                        goal.status == GoalStatus::Active
                            && goal.snoozed_until_ms == Some(until)
                            && until > epoch_ms_now()
                    }
                    None => goal.status == GoalStatus::Paused,
                }
        })
    }
}

fn epoch_ms_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn tool_message(tool_call_id: &str, content: String) -> Result<(bool, Vec<ContextEnum>), String> {
    Ok((
        false,
        vec![ContextEnum::ChatMessage(ChatMessage {
            role: "tool".to_string(),
            content: ChatContent::SimpleText(content),
            tool_call_id: tool_call_id.to_string(),
            ..Default::default()
        })],
    ))
}

fn require_pursuable_goal(session: &ChatSession, resume: bool) -> Result<(), String> {
    let Some(goal) = session.goal.as_ref() else {
        return Err("no goal installed; call set_goal first".to_string());
    };
    if !goal.active {
        let action = if resume { "resume" } else { "pause" };
        return Err(crate::chat::queue::unowned_goal_error(session, action));
    }
    if goal.status != GoalStatus::Active {
        return Err(format!(
            "goal is not actively pursued (status: {})",
            serde_json::to_value(goal.status)
                .ok()
                .and_then(|value| value.as_str().map(str::to_string))
                .unwrap_or_default()
        ));
    }
    Ok(())
}

async fn session_for_chat(
    ccx: Arc<AMutex<AtCommandsContext>>,
) -> Result<Arc<AMutex<ChatSession>>, String> {
    let (gcx, chat_id) = {
        let ccx = ccx.lock().await;
        (ccx.app.gcx.clone(), ccx.chat_id.clone())
    };
    let sessions = gcx.chat_sessions.read().await;
    sessions
        .get(&chat_id)
        .cloned()
        .ok_or_else(|| format!("chat session `{chat_id}` not found"))
}

pub(crate) async fn control_goal(
    ccx: Arc<AMutex<AtCommandsContext>>,
    tool_call_id: &String,
    args: &HashMap<String, Value>,
    resume: bool,
) -> Result<(bool, Vec<ContextEnum>), String> {
    let push = PushMode::from_args(args)?;
    let now = epoch_ms_now();
    let until_ms = args
        .get("until_ms")
        .map(|value| {
            let until = value.as_u64().ok_or("until_ms must be an integer")?;
            if until < now.saturating_add(MIN_SNOOZE_MINUTES * 60_000)
                || until > now.saturating_add(MAX_SNOOZE_MINUTES * 60_000)
            {
                return Err("until_ms must be now + 1 through 1440 minutes");
            }
            Ok(until)
        })
        .transpose()?;
    let (gcx, pause_receipt) = {
        let context = ccx.lock().await;
        (context.app.gcx.clone(), context.goal_pause_receipt.clone())
    };
    let session_arc = session_for_chat(ccx).await?;
    crate::tasks::goal::hydrate_session_task_goal_for_mutation(gcx.clone(), &session_arc).await?;
    let mut session = session_arc.lock().await;
    require_pursuable_goal(&session, resume)?;
    let version = session.goal.as_ref().unwrap().version;
    if resume
        && !session
            .goal
            .as_ref()
            .and_then(|goal| goal.snoozed_until_ms)
            .is_some_and(|until| until > now)
    {
        return Err("only an active timed goal snooze can be resumed; manual and safety pauses require the user".into());
    }
    let reason = args
        .get(if resume { "note" } else { "reason" })
        .and_then(Value::as_str)
        .unwrap_or("");
    let kind = if resume {
        "resumed"
    } else if until_ms.is_some() {
        "snoozed"
    } else {
        "paused"
    };
    let message = internal_roles::event(
        EventSubkind::GoalPursuit,
        GOAL_CONTROL_SOURCE,
        json!({"kind":kind,"trigger":if resume {"resume"} else {"pause"},"at_ms":now,"until_ms":until_ms}),
        format!("Goal pursuit {kind}. {reason}"),
    );
    let mut delivery = PendingDelivery::new(vec![message], push, GOAL_CONTROL_SOURCE, false);
    delivery.after_tool_call_id = Some(tool_call_id.clone());
    session.enqueue_delivery(delivery)?;
    session.purge_goal_generated_wakes();
    if resume {
        session.goal_set_snooze(None);
    } else if let Some(until) = until_ms {
        session.goal_set_snooze(Some(until));
    } else {
        session.goal_set_status_reason(GoalStatus::Paused, &format!("pause: {reason}"));
    }
    drop(session);
    crate::tasks::goal::commit_session_task_goal(gcx, &session_arc).await?;
    if let Some(receipt) = pause_receipt {
        *receipt.0.lock().unwrap() = (!resume).then_some((version, until_ms));
    }
    tool_message(
        tool_call_id,
        json!({"target":"goal","status":kind,"until_ms":until_ms,
        "user_resume_required": !resume && until_ms.is_none()})
        .to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use refact_chat_api::GoalBudget;

    fn session_with_goal() -> ChatSession {
        let mut session = ChatSession::new("goal-controls-test".to_string());
        session.install_goal("agent", "ship it", true, GoalBudget::default());
        session
    }

    #[test]
    fn purge_cancels_only_goal_wake_deliveries() {
        let mut session = session_with_goal();
        session.turn_depth = 1;
        for (id, source) in [
            ("goal", "chat.goal_monitor"),
            ("other", "process.subscribe"),
        ] {
            session
                .enqueue_delivery(PendingDelivery::with_id(
                    id,
                    vec![internal_roles::event(
                        EventSubkind::GoalPursuit,
                        source,
                        json!({}),
                        "pending",
                    )],
                    PushMode::WhenIdle,
                    source,
                    true,
                ))
                .unwrap();
        }
        session.purge_goal_generated_wakes();
        assert_eq!(session.pending_deliveries.len(), 2);
        assert_eq!(session.pending_deliveries[0].id, "goal");
        assert!(!session.pending_deliveries[0].wake);
        assert_eq!(session.pending_deliveries[1].id, "other");
        assert!(session.pending_deliveries[1].wake);
        session.turn_depth = 0;
        let (delivered, wake) = session.drain_pending_deliveries();
        assert_eq!(delivered, vec!["goal", "other"]);
        assert!(wake);
        assert!(!session.delivery_wake_sources.contains("goal"));
        assert!(session.delivery_wake_sources.contains("external"));
    }

    #[test]
    fn unowned_goal_controls_point_to_set_goal() {
        let mut session = session_with_goal();
        session.thread.parent_id = Some("source-chat".to_string());
        session.thread.link_type = Some("branch".to_string());
        session.goal.as_mut().unwrap().active = false;

        for (resume, action) in [(false, "pause"), (true, "resume")] {
            let error = require_pursuable_goal(&session, resume).unwrap_err();
            assert!(
                error.starts_with("this chat does not own the goal"),
                "{error}"
            );
            assert!(error.contains("source-chat"), "{error}");
            assert!(error.contains(&format!("{action} it there")), "{error}");
            assert!(error.contains("call set_goal"), "{error}");
        }

        session.thread.link_type = None;
        let error = require_pursuable_goal(&session, false).unwrap_err();
        assert_eq!(
            error,
            "this chat does not own the goal; call set_goal to start a new goal in this chat"
        );
    }

    fn met_reply() -> crate::chat::goal_verifier::GoalVerifierReply {
        crate::chat::goal_verifier::GoalVerifierReply {
            verdict: crate::chat::goal_verifier::GoalVerdict::Met,
            verifier_reply: "GOAL: MET".to_string(),
            tokens: 7,
            criteria_verdicts: Vec::new(),
        }
    }

    /// Pause, snooze and cancellation purge queued nudges *and* supersede a
    /// verification job that forked before they landed. A snooze changes no goal
    /// status, so without the generation guard its in-flight verdict would still
    /// complete a goal the user just held.
    #[test]
    fn a_control_supersedes_a_verification_job_that_forked_before_it() {
        for control in ["pause", "snooze", "cancel"] {
            let mut session = session_with_goal();
            session.goal_set_status(GoalStatus::Verifying);
            let fork = crate::chat::goal_verifier::GoalVerificationFork::capture(&session);

            session.purge_goal_generated_wakes();
            match control {
                "pause" => {
                    session.goal_set_status_reason(GoalStatus::Paused, "pause_goal");
                }
                "snooze" => {
                    session.goal_set_snooze(Some(99_000));
                }
                _ => {
                    session.goal_set_status_reason(GoalStatus::Stopped, "goal_control");
                }
            }

            let outcome = crate::chat::goal_verifier::apply_goal_verdict_guarded(
                &mut session,
                "finish",
                met_reply(),
                fork,
            );

            assert_eq!(
                outcome,
                crate::chat::goal_verifier::GoalVerificationApplyOutcome::Superseded,
                "{control} left an in-flight verification job live"
            );
            assert_ne!(
                session.goal_status,
                Some(GoalStatus::Completed),
                "{control}"
            );
            assert!(
                session.goal.as_ref().unwrap().attempts.is_empty(),
                "{control}"
            );
        }
    }

    /// Negative control: with no control in between, the same fork still applies.
    #[test]
    fn an_untouched_verification_job_still_applies_its_verdict() {
        let mut session = session_with_goal();
        session.goal_set_status(GoalStatus::Verifying);
        let fork = crate::chat::goal_verifier::GoalVerificationFork::capture(&session);

        let outcome = crate::chat::goal_verifier::apply_goal_verdict_guarded(
            &mut session,
            "finish",
            met_reply(),
            fork,
        );

        assert_eq!(
            outcome,
            crate::chat::goal_verifier::GoalVerificationApplyOutcome::Finalized
        );
        assert_eq!(session.goal_status, Some(GoalStatus::Completed));
    }

    #[test]
    fn purge_removes_goal_generated_regenerates_only() {
        let mut session = session_with_goal();
        session
            .command_queue
            .push_back(crate::chat::types::CommandRequest {
                author: None,
                native_approval_guard: None,
                supervision_guard: None,
                client_request_id: "goal-nudge-x".to_string(),
                priority: true,
                command: crate::chat::types::ChatCommand::Regenerate {},
            });
        session
            .command_queue
            .push_back(crate::chat::types::CommandRequest {
                author: None,
                native_approval_guard: None,
                supervision_guard: None,
                client_request_id: "user-x".to_string(),
                priority: false,
                command: crate::chat::types::ChatCommand::Regenerate {},
            });

        let now = std::time::Instant::now();
        session
            .command_enqueued_at
            .insert("goal-nudge-x".to_string(), now);
        session
            .command_enqueued_at
            .insert("user-x".to_string(), now);

        session.purge_goal_generated_wakes();
        assert_eq!(session.command_queue.len(), 1);
        assert!(!session.command_enqueued_at.contains_key("goal-nudge-x"));
        assert!(session.command_enqueued_at.contains_key("user-x"));
        assert_eq!(
            session.command_queue.front().unwrap().client_request_id,
            "user-x"
        );
    }
}
