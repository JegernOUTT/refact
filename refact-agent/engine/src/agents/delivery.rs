use std::sync::Arc;

use refact_core::chat_types::{DeliveryOutcome, PendingDelivery, PushMode};

use crate::app_state::AppState;
use crate::chat::types::ChatSession;
use refact_agents_core::registry::ParentRun;
use tokio::sync::Mutex;
use crate::coordination::peer_authority::PeerAuthority;

#[cfg(test)]
tokio::task_local! {
    pub(crate) static BEFORE_BOUND_RUNNER_ENQUEUE: (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
}

#[cfg(any(test, feature = "test-support"))]
tokio::task_local! {
    /// Parks an accepted runner delivery before its queue is published to the chat.
    pub static BEFORE_RUNNER_QUEUE_PUBLICATION: (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
}

/// Consent is re-checked here, not only when the message was prepared: a grant
/// revoked or expired while the delivery sat in the queue stops it before it
/// can land. Deliveries without a peer stamp never needed peer authority.
pub fn peer_delivery_authorized(app: &AppState, delivery: &PendingDelivery) -> bool {
    let Some(stamp) = &delivery.peer_mail else {
        return true;
    };
    app.peer_grants.allows(
        &stamp.project,
        &stamp.sender_root,
        &stamp.recipient_root,
        PeerAuthority::Mail,
        chrono::Utc::now().timestamp_millis().max(0) as u64,
    )
}

/// Drop every drained delivery whose peer consent no longer holds, recording
/// it as a terminal `Failed` so its status never reads as delivered.
async fn retain_authorized(
    app: &AppState,
    agent_id: &str,
    deliveries: Vec<PendingDelivery>,
) -> Vec<PendingDelivery> {
    let (authorized, rejected) = partition_authorized(app, agent_id, deliveries);
    record_rejected_deliveries(app, agent_id, rejected).await;
    authorized
}

fn partition_authorized(
    app: &AppState,
    agent_id: &str,
    deliveries: Vec<PendingDelivery>,
) -> (Vec<PendingDelivery>, Vec<PendingDelivery>) {
    deliveries.into_iter().partition(|delivery| {
        let planner_reply = crate::tools::tool_agent_planner_qna::is_planner_reply_delivery(delivery);
        if planner_reply {
            tracing::warn!(%agent_id, delivery_id = %delivery.id, "Rejected runner planner reply: authenticated board acceptance required; not consumed");
        }
        // A feed wake whose feed was stopped, replaced or left model="wake" after the wake was
        // queued never lands; like mail whose consent was revoked it is recorded as failed.
        let stale_wake = crate::feeds::delivery::is_stale_wake(app, delivery);
        if stale_wake {
            tracing::info!(%agent_id, delivery_id = %delivery.id, "Dropped a stale feed wake from the runner queue");
        }
        !planner_reply && !stale_wake && peer_delivery_authorized(app, delivery)
    })
}

async fn record_rejected_deliveries(
    app: &AppState,
    agent_id: &str,
    rejected: Vec<PendingDelivery>,
) {
    for delivery in rejected {
        if let Err(error) = app
            .agents
            .record_delivery_status(
                agent_id,
                &delivery.id,
                refact_chat_api::DeliveryStatus::Failed,
            )
            .await
        {
            tracing::warn!(%agent_id, %error, "Failed to reject an unauthorized runner delivery");
        }
    }
}

/// The only drain a runner may use: identical to the registry drain except a
/// revoked peer grant stops the delivery at the boundary.
pub async fn drain_authorized(
    app: &AppState,
    agent_id: &str,
    idle: bool,
) -> Result<Vec<PendingDelivery>, String> {
    let deliveries = app.agents.drain_deliveries(agent_id, idle).await?;
    Ok(retain_authorized(app, agent_id, deliveries).await)
}

pub(crate) async fn apply_authorized_for_session<R>(
    app: &AppState,
    agent_id: &str,
    idle: bool,
    finish: bool,
    incarnation: Option<uuid::Uuid>,
    apply: impl FnOnce(Vec<PendingDelivery>) -> Result<R, String>,
) -> Result<R, String> {
    if let Some(id) = incarnation {
        let (result, rejected) = app
            .agents
            .apply_session_deliveries(agent_id, idle, finish, id, |deliveries| {
                let (authorized, rejected) = partition_authorized(app, agent_id, deliveries);
                Ok((apply(authorized)?, rejected))
            })
            .await?;
        record_rejected_deliveries(app, agent_id, rejected).await;
        Ok(result)
    } else {
        let deliveries = if finish {
            app.agents.finish_delivery_turn(agent_id).await?
        } else {
            app.agents.drain_deliveries(agent_id, idle).await?
        };
        apply(retain_authorized(app, agent_id, deliveries).await)
    }
}

async fn live_runner(app: &AppState, chat_id: &str) -> Option<String> {
    let agent_id = app.agents.find_agent_id_by_child_chat_id(chat_id).await?;
    app.agents.has_runtime(&agent_id).await.then_some(agent_id)
}

pub async fn route_to_runner(
    app: &AppState,
    chat_id: &str,
    delivery: PendingDelivery,
) -> Option<Result<DeliveryOutcome, String>> {
    let agent_id = live_runner(app, chat_id).await?;
    Some(deliver_to_agent(app.clone(), &agent_id, delivery).await)
}

/// Hands `delivery` to the queue of the runner `runner` of `chat_id`, while `session` is still the
/// chat's. The producer's `authority`, if any, is checked inside the runner queue's accepting
/// transaction, once the chat is confirmed and before anything about the delivery is recorded:
/// a refusal leaves no trace in the queue, and the runner keeps owning it.
pub(crate) async fn route_to_expected_runner(
    app: &AppState,
    chat_id: &str,
    session: &Arc<Mutex<ChatSession>>,
    runner: Option<&ParentRun>,
    delivery: PendingDelivery,
    authority: Option<&crate::chat::delivery::DeliveryAuthority>,
) -> Option<Result<DeliveryOutcome, String>> {
    let Some(runner) = runner else {
        return live_runner(app, chat_id)
            .await
            .map(|_| Err("parent runner changed before delivery acceptance".into()));
    };
    Some(
        async {
            validate_runner_delivery(&delivery)?;
            let (incarnation, closed) = {
                let state = session.lock().await;
                if state.closed || !app.chat.sessions.is_committed_owner(chat_id, session) {
                    return Err("chat lifecycle changed".into());
                }
                (state.delivery_save_id, state.closed_flag.clone())
            };
            #[cfg(test)]
            if let Ok((entered, release)) = BEFORE_BOUND_RUNNER_ENQUEUE.try_with(Clone::clone) {
                entered.notify_one();
                release.notified().await;
            }
            let (agent_id, outcome) = app
                .agents
                .enqueue_delivery_for_parent(chat_id, runner, incarnation, delivery, || {
                    let owner = app
                        .chat
                        .sessions
                        .owner_guard(chat_id)
                        .filter(|owner| {
                            owner.is_owner(session)
                                && !closed.load(std::sync::atomic::Ordering::Relaxed)
                        })
                        .ok_or_else(|| "chat lifecycle changed".to_string())?;
                    if let Some(authority) = authority {
                        authority(None)?;
                    }
                    Ok(owner)
                })
                .await?;
            publish_accepted_runner_delivery(app, &agent_id).await;
            Ok(outcome)
        }
        .await,
    )
}

pub async fn deliver_to_agent(
    app: AppState,
    agent_id: &str,
    delivery: PendingDelivery,
) -> Result<DeliveryOutcome, String> {
    validate_runner_delivery(&delivery)?;
    let outcome = app.agents.enqueue_delivery(agent_id, delivery).await?;
    publish_accepted_runner_delivery(&app, agent_id).await;
    Ok(outcome)
}

fn validate_runner_delivery(delivery: &PendingDelivery) -> Result<(), String> {
    if crate::tools::tool_agent_planner_qna::is_planner_reply_delivery(delivery) {
        return Err(
            "Planner replies require authenticated board session acceptance, not a runner".into(),
        );
    }
    if delivery.thread_patch.is_some() {
        return Err(
            "thread parameter overrides are not supported by a live background runner".to_string(),
        );
    }
    Ok(())
}

async fn publish_accepted_runner_delivery(app: &AppState, agent_id: &str) {
    #[cfg(any(test, feature = "test-support"))]
    if let Ok((entered, release)) = BEFORE_RUNNER_QUEUE_PUBLICATION.try_with(Clone::clone) {
        entered.notify_one();
        release.notified().await;
    }
    publish_runner_queue(app, agent_id).await;
}

pub async fn update_runner_delivery(
    app: &AppState,
    chat_id: &str,
    id: &str,
    push: Option<PushMode>,
    cancel: bool,
) -> Option<Result<(), String>> {
    let agent_id = live_runner(app, chat_id).await?;
    let result = app
        .agents
        .update_pending_delivery(&agent_id, id, push, cancel)
        .await;
    if result.is_ok() {
        publish_runner_queue(app, &agent_id).await;
    }
    Some(result)
}

/// Edits a delivery the agent owning `chat_id` holds in its durable queue (its
/// pending deliveries, or follow-up input for its next run) while no run of it
/// is live in this engine. `None` when the chat is no agent's, or its agent
/// holds no such delivery.
pub async fn update_agent_held_delivery(
    app: &AppState,
    chat_id: &str,
    id: &str,
    push: Option<PushMode>,
    cancel: bool,
) -> Option<Result<(), String>> {
    let agent_id = app.agents.find_agent_id_by_child_chat_id(chat_id).await?;
    if !app.agents.holds_delivery(&agent_id, id).await {
        return None;
    }
    let result = app
        .agents
        .update_pending_delivery(&agent_id, id, push, cancel)
        .await;
    if result.is_ok() {
        publish_runner_queue(app, &agent_id).await;
    }
    Some(result)
}

pub async fn publish_runner_queue(app: &AppState, agent_id: &str) {
    loop {
        let revision = app.agents.revision();
        let Ok(record) = app.agents.get_any(agent_id).await else {
            return;
        };
        let Some(chat_id) = record.child_chat_id else {
            return;
        };
        let session = app.chat.sessions.read().await.get(&chat_id).cloned();
        let Some(session) = session else {
            return;
        };
        let mut state = session.lock().await;
        let Ok(sessions) = app.chat.sessions.try_read() else {
            drop(state);
            drop(app.chat.sessions.read().await);
            continue;
        };
        if !sessions
            .get(&chat_id)
            .is_some_and(|current| Arc::ptr_eq(current, &session))
        {
            continue;
        }
        if state.closed {
            return;
        }
        if app.agents.revision() == revision {
            let incarnation = state.delivery_save_id;
            let generation = record.run_generation;
            let deliveries = record
                .pending_deliveries
                .into_iter()
                .filter(|delivery| {
                    delivery.runner_recipient.is_none_or(|recipient| {
                        recipient.incarnation == incarnation
                            && recipient.run_generation == generation
                    })
                })
                .collect();
            state.set_runner_pending_deliveries(deliveries);
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::types::{BgAgentKind, CreateAgentRequest};
    use crate::call_validation::ChatMessage;

    #[tokio::test(flavor = "current_thread")]
    async fn runner_publication_does_not_mirror_a_cancelled_snapshot() {
        let chat_id = "runner-mirror-order";
        let (_gcx, app, session, _workspace) =
            crate::agents::test_fixtures::app_with_parent_session(chat_id).await;
        let (record, _, _) = app
            .agents
            .create(CreateAgentRequest {
                parent_chat_id: "parent".into(),
                parent_root_chat_id: Some("parent".into()),
                parent_tool_call_id: None,
                kind: BgAgentKind::Subagent,
                config_name: "test".into(),
                title: "runner".into(),
                prompt: "test".into(),
                target_files: vec![],
                model: "model".into(),
                model_type: None,
                goal_summary: None,
                plan_present: false,
                worktree_id: None,
                worktree_branch: None,
            })
            .await
            .unwrap();
        let id = &record.agent_id;
        app.agents.mark_running(id, chat_id.into()).await.unwrap();
        app.agents
            .enqueue_delivery(
                id,
                PendingDelivery::with_id(
                    "staged-then-cancelled",
                    vec![ChatMessage::new("user".into(), "queued text".into())],
                    PushMode::Append,
                    "test",
                    false,
                ),
            )
            .await
            .unwrap();

        publish_runner_queue(&app, id).await;
        let locked = session.lock().await;
        assert_eq!(locked.runner_pending_deliveries.len(), 1);
        let mut publish = Box::pin(publish_runner_queue(&app, id));
        assert!(futures::poll!(publish.as_mut()).is_pending());
        app.agents
            .update_pending_delivery(id, "staged-then-cancelled", None, true)
            .await
            .unwrap();
        drop(locked);
        publish.await;

        assert!(session.lock().await.runner_pending_deliveries.is_empty());
    }

    #[tokio::test]
    async fn runner_drain_drops_feed_wakes_that_went_stale_in_its_queue() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let chat_id = format!("runner-feed-{}", uuid::Uuid::new_v4());
        // The feed was stopped, replaced or left model="wake" while generation 1 sat queued.
        crate::feeds::delivery::set_wake_generation(&app, &chat_id, "f1", 2);
        let stale = crate::feeds::delivery::test_wake_delivery(&chat_id, "f1", 1);
        let fresh = crate::feeds::delivery::test_wake_delivery(&chat_id, "f1", 2);
        let mail = PendingDelivery::with_id(
            "mail",
            vec![ChatMessage::new("user".into(), "queued text".into())],
            PushMode::Append,
            "test",
            false,
        );
        let (authorized, rejected) = partition_authorized(&app, "agent", vec![stale, fresh, mail]);
        let generation = |delivery: &PendingDelivery| {
            delivery.messages[0].extra[crate::feeds::delivery::FEED_MESSAGE_KEY]["wake"]
                ["generation"]
                .as_u64()
        };
        assert_eq!(rejected.len(), 1);
        assert_eq!(generation(&rejected[0]), Some(1));
        assert_eq!(authorized.len(), 2);
        assert_eq!(generation(&authorized[0]), Some(2));
        assert_eq!(authorized[1].id, "mail");
    }
}
