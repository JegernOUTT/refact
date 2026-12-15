//! Hand-back of a runner's chat and settlement of what the runner took: the
//! interleavings a release, an import or a commit can cross, each forced with a
//! gate (`crate::chat::test_gates`) at the point the race needs.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex as AMutex;

use crate::app_state::AppState;
use crate::call_validation::ChatMessage;
use crate::chat::test_gates;
use crate::chat::types::ChatSession;
use refact_chat_api::{PendingDelivery, PushMode};

use super::{RunnerLeaseGuard, SubchatConfig, ToolsPolicy};

const WAIT: Duration = Duration::from_secs(20);

/// `future`, under the tool-job tests' wall-clock watchdog: a diagnostic bound
/// that registers no tokio timer, not a budget the step must meet.
async fn bounded<T>(what: &str, future: impl std::future::Future<Output = T>) -> T {
    crate::chat::tool_job_delivery::tests::watch(future)
        .await
        .unwrap_or_else(|_| panic!("timed out: {what}"))
}

fn note(text: &str) -> PendingDelivery {
    PendingDelivery::new(
        vec![ChatMessage::new("user".into(), text.into())],
        PushMode::Append,
        "test",
        true,
    )
}

fn has_text(messages: &[ChatMessage], text: &str) -> bool {
    messages
        .iter()
        .any(|message| message.content.content_text_only() == text)
}

struct OwnedChild {
    _temp: tempfile::TempDir,
    app: AppState,
    session: Arc<AMutex<ChatSession>>,
    agent_id: String,
    config: SubchatConfig,
    guard: RunnerLeaseGuard,
}

/// A background child running in this engine whose run holds its chat (`guard`),
/// with nothing queued yet.
async fn owned_child(chat: &'static str) -> OwnedChild {
    let (temp, app, session, _receipt) =
        crate::chat::tool_job_delivery::tests::policy_race_fixture(chat).await;
    session.lock().await.pending_deliveries.clear();
    let (agent, _, _) = app
        .agents
        .create(crate::agents::types::CreateAgentRequest {
            parent_chat_id: format!("{chat}-parent"),
            parent_root_chat_id: None,
            parent_tool_call_id: None,
            kind: crate::agents::types::BgAgentKind::Subagent,
            config_name: "subagent".into(),
            title: chat.into(),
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
    app.agents
        .mark_running(&agent.agent_id, chat.into())
        .await
        .unwrap();
    let mut config = super::test_support::minimal_config(chat, &format!("{chat}-parent"));
    config.parent_id = None;
    config.root_chat_id = None;
    config.link_type = None;
    config.model = "model".into();
    config.tools = ToolsPolicy::Only(vec!["cat".into()]);
    config.background_agent_id = Some(agent.agent_id.clone());
    config.abort_flag = Some(Arc::new(AtomicBool::new(false)));
    config.runner_lease_token = Some(format!("{chat}-runner"));
    app.agent_executions
        .remember_config(&agent.agent_id, config.clone());
    let mut guard = {
        let mut live = session.lock().await;
        RunnerLeaseGuard::claim(&session, &mut live, &config).unwrap()
    };
    let generation = app
        .agents
        .get_any(&agent.agent_id)
        .await
        .unwrap()
        .run_generation;
    guard.hand_off_on_drop(&app, chat, Some((agent.agent_id.as_str(), generation)));
    OwnedChild {
        _temp: temp,
        app,
        session,
        agent_id: agent.agent_id,
        config,
        guard,
    }
}

/// Whether the agent's durable queue (its pending deliveries or its follow-up
/// input for the next run) holds `id`.
async fn durably_queued(app: &AppState, agent_id: &str, id: &str) -> bool {
    let record = app.agents.get_any(agent_id).await.unwrap();
    record
        .pending_deliveries
        .iter()
        .chain(&record.followups)
        .any(|pending| pending.id == id)
}

fn queued_here(session: &ChatSession, id: &str) -> bool {
    session
        .pending_deliveries
        .iter()
        .any(|pending| pending.id == id)
}

/// Lets a spawned edit of the chat's queue run inside a held move: it either
/// finishes there, or waits for the move to end (`delivery_update_waits`).
async fn edit_reached_the_move<T>(
    edit: &tokio::task::JoinHandle<T>,
    waiting: &Arc<tokio::sync::Notify>,
) {
    bounded("the edit ran, or waits for the move", async {
        loop {
            if edit.is_finished() {
                return;
            }
            if tokio::time::timeout(Duration::from_millis(5), waiting.notified())
                .await
                .is_ok()
            {
                return;
            }
        }
    })
    .await;
}

#[test]
fn restored_runner_does_not_repeat_deliveries_or_drop_distinct_same_text_notices() {
    use crate::chat::internal_roles::{event, EventSubkind};

    let notice = |source: &str| {
        PendingDelivery::new(
            vec![event(
                EventSubkind::SystemNotice,
                source,
                serde_json::json!({}),
                "ready",
            )],
            PushMode::Append,
            source,
            true,
        )
    };
    let spawn = notice(crate::agents::push::NOTICE_SPAWN);
    let sibling = notice(crate::agents::push::NOTICE_SIBLING);
    let mut history = Vec::new();
    assert!(super::append_runner_deliveries(
        &mut history,
        vec![spawn.clone(), sibling.clone()],
    ));
    let saved = serde_json::to_value(&history).unwrap();
    let mut restored = serde_json::from_value(saved.clone()).unwrap();
    assert!(!super::append_runner_deliveries(
        &mut restored,
        vec![spawn, sibling],
    ));
    assert_eq!(serde_json::to_value(&restored).unwrap(), saved);
    let later = notice(crate::agents::push::NOTICE_SIBLING);
    let id = later.id.clone();
    assert!(super::append_runner_deliveries(&mut restored, vec![later]));
    let active = refact_core::active_context::active_context(&restored).unwrap();
    assert_eq!(active.messages.len(), 3);
    assert_eq!(active.messages[2].extra["delivery"]["id"], id);
}

#[tokio::test]
async fn a_sealed_agents_chat_hands_its_local_queue_back_as_follow_up_input() {
    let chat = "sealed-hand-back";
    let child = owned_child(chat).await;
    let OwnedChild {
        app,
        session,
        agent_id,
        config,
        guard,
        _temp,
    } = child;
    // The run's final drain seals the agent's delivery turn.
    let mut history = session.lock().await.messages.clone();
    {
        let live = session.lock().await;
        super::append_authorized_runner_batch(
            &app,
            &agent_id,
            chat,
            config.runner_lease_token.as_deref(),
            Some((&session, &*live)),
            true,
            true,
            &mut history,
        )
        .await
        .unwrap();
    }
    // An ordinary delivery reaches the chat's own queue after that drain.
    let late = note("After the last import.");
    let late_id = late.id.clone();
    session.lock().await.enqueue_delivery(late).unwrap();

    super::release_runner_chat(&app, chat, &config, &mut Some(guard)).await;

    // It is the agent's follow-up input for its next run, and no longer the chat's.
    let record = app.agents.get_any(&agent_id).await.unwrap();
    assert!(
        record.followups.iter().any(|pending| pending.id == late_id),
        "the delivery became follow-up input: {:?}",
        record.followups
    );
    assert!(!queued_here(&*session.lock().await, &late_id));
    assert!(!session.lock().await.has_runner_lease());
}

#[tokio::test]
async fn cancelling_a_delivery_while_the_runner_imports_it_never_resurrects_it() {
    let chat = "cancel-during-import";
    let OwnedChild {
        app,
        session,
        agent_id,
        config,
        guard,
        _temp,
    } = owned_child(chat).await;
    let lease = config.runner_lease_token.clone();
    let moving = note("Cancel me while I move.");
    let id = moving.id.clone();
    session.lock().await.enqueue_delivery(moving).unwrap();
    let history = session.lock().await.messages.clone();

    // The runner's import is held after it picked the delivery to move.
    let (entered, release) = test_gates::arm("runner_import", chat);
    let import = tokio::spawn({
        let (app, agent_id) = (app.clone(), agent_id.clone());
        async move {
            super::import_runner_local_deliveries(
                &app,
                &agent_id,
                chat,
                lease.as_deref(),
                &history,
            )
            .await;
        }
    });
    bounded("the import picked the delivery", entered.notified()).await;
    let (waiting, _) = test_gates::arm("delivery_update_waits", chat);
    let cancel = tokio::spawn({
        let (app, id) = (app.clone(), id.clone());
        async move {
            crate::chat::delivery::update_pending_delivery_in_chat(app, chat, &id, None, true).await
        }
    });
    edit_reached_the_move(&cancel, &waiting).await;
    release.notify_one();
    bounded("the import ended", import).await.unwrap();
    let cancelled = bounded("the cancellation ended", cancel).await.unwrap();

    // The cancellation succeeded, so the delivery is nowhere: not in the chat,
    // and not in the agent's durable queue, where the run would take it.
    assert!(cancelled.is_ok(), "{cancelled:?}");
    assert!(!queued_here(&*session.lock().await, &id));
    assert!(
        !durably_queued(&app, &agent_id, &id).await,
        "a cancelled delivery was moved into the agent's queue"
    );
    drop(guard);
}

#[tokio::test]
async fn cancelling_a_delivery_while_the_chat_is_handed_back_never_resurrects_it() {
    let chat = "cancel-during-hand-back";
    let OwnedChild {
        app,
        session,
        agent_id,
        config,
        guard,
        _temp,
    } = owned_child(chat).await;
    let moving = note("Cancel me while I am handed back.");
    let id = moving.id.clone();
    session.lock().await.enqueue_delivery(moving).unwrap();

    // The run lets the chat go; its hand-back is held after it picked the delivery.
    let (entered, release) = test_gates::arm("hand_back", chat);
    let releasing = tokio::spawn({
        let app = app.clone();
        async move {
            super::release_runner_chat(&app, chat, &config, &mut Some(guard)).await;
        }
    });
    bounded("the hand-back picked the delivery", entered.notified()).await;
    let (waiting, _) = test_gates::arm("delivery_update_waits", chat);
    let cancel = tokio::spawn({
        let (app, id) = (app.clone(), id.clone());
        async move {
            crate::chat::delivery::update_pending_delivery_in_chat(app, chat, &id, None, true).await
        }
    });
    edit_reached_the_move(&cancel, &waiting).await;
    release.notify_one();
    bounded("the release ended", releasing).await.unwrap();
    let cancelled = bounded("the cancellation ended", cancel).await.unwrap();

    assert!(cancelled.is_ok(), "{cancelled:?}");
    assert!(!queued_here(&*session.lock().await, &id));
    assert!(
        !durably_queued(&app, &agent_id, &id).await,
        "a cancelled delivery was handed to the agent's queue"
    );
}

#[tokio::test]
async fn a_hand_back_crossing_a_new_acceptance_leaves_the_new_owner_its_queue() {
    let chat = "hand-back-vs-acceptance";
    let OwnedChild {
        app,
        session,
        agent_id,
        config,
        guard,
        _temp,
    } = owned_child(chat).await;
    let waiting = note("Queued for whoever owns the chat.");
    let id = waiting.id.clone();
    session.lock().await.enqueue_delivery(waiting).unwrap();

    let (entered, release) = test_gates::arm("hand_back_start", chat);
    let releasing = tokio::spawn({
        let app = app.clone();
        async move {
            super::release_runner_chat(&app, chat, &config, &mut Some(guard)).await;
        }
    });
    bounded("the old run's hand-back started", entered.notified()).await;
    // A new acceptance takes the chat before that hand-back moves anything.
    let new_owner = session
        .lock()
        .await
        .claim_runner("new-acceptance".into(), Arc::new(AtomicBool::new(false)))
        .unwrap();
    release.notify_one();
    bounded("the old release ended", releasing).await.unwrap();

    // The old hand-back moved nothing out from under the new owner.
    assert!(
        queued_here(&*session.lock().await, &id),
        "the new owner's queue was emptied by the old run's hand-back"
    );
    assert!(!durably_queued(&app, &agent_id, &id).await);
    assert!(session.lock().await.runner_owned_by(Some(&new_owner)));
    session.lock().await.release_runner(&new_owner);
}

#[tokio::test]
async fn runner_mail_is_consumed_only_once_a_committed_snapshot_holds_it() {
    let chat = "mail-committed-proof";
    let OwnedChild {
        app,
        session,
        agent_id,
        config,
        guard,
        _temp,
    } = owned_child(chat).await;
    let mail = note("Mail the run took.");
    let mail_id = mail.id.clone();
    crate::agents::delivery::deliver_to_agent(app.clone(), &agent_id, mail)
        .await
        .unwrap();
    let ccx = Arc::new(AMutex::new(
        crate::at_commands::at_commands::AtCommandsContext::new_from_app(
            app.clone(),
            4096,
            1,
            false,
            vec![],
            chat.into(),
            None,
            "model".into(),
            None,
            None,
        )
        .await,
    ));
    {
        let mut ccx = ccx.lock().await;
        ccx.background_agent_id = Some(agent_id.clone());
        ccx.runner_delivery_lease = config.runner_lease_token.clone();
    }
    let before = session.lock().await.messages.clone();
    let mut taken = before.clone();
    super::drain_background_agent_inbox(&ccx, &mut taken).await;
    assert!(has_text(&taken, "Mail the run took."));

    // The chat's committed snapshot is a newer one that does not hold the mail
    // (what the run took never reached it).
    super::mirror_subchat_messages_into_session(&app, chat, &before).await;
    session.lock().await.increment_version();
    crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;
    super::acknowledge_saved_runner_deliveries(&app, &agent_id, chat, &taken).await;
    assert!(
        app.agents
            .pending_deliveries(&agent_id)
            .await
            .iter()
            .any(|pending| pending.id == mail_id),
        "mail was consumed by a snapshot that does not hold it"
    );

    // Committed with the mail, it is consumed, once.
    super::mirror_subchat_messages_into_session(&app, chat, &taken).await;
    session.lock().await.increment_version();
    crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;
    super::acknowledge_saved_runner_deliveries(&app, &agent_id, chat, &taken).await;
    super::acknowledge_saved_runner_deliveries(&app, &agent_id, chat, &taken).await;
    assert!(!app
        .agents
        .pending_deliveries(&agent_id)
        .await
        .iter()
        .any(|pending| pending.id == mail_id));
    assert_eq!(
        app.agents.delivery_status(&agent_id, &mail_id).await,
        refact_chat_api::DeliveryStatus::Consumed
    );
    drop(guard);
}

/// A stateful runner of no background agent holding a chat with a user's
/// message queued for after its run.
async fn runner_with_a_queued_message(
    chat: &'static str,
) -> (
    tempfile::TempDir,
    AppState,
    Arc<AMutex<ChatSession>>,
    SubchatConfig,
    RunnerLeaseGuard,
) {
    let (temp, app, session, _receipt) =
        crate::chat::tool_job_delivery::tests::policy_race_fixture(chat).await;
    session.lock().await.pending_deliveries.clear();
    let mut config = super::test_support::minimal_config(chat, &format!("{chat}-parent"));
    config.runner_lease_token = Some(format!("{chat}-runner"));
    config.abort_flag = Some(Arc::new(AtomicBool::new(false)));
    let mut guard = {
        let mut live = session.lock().await;
        RunnerLeaseGuard::claim(&session, &mut live, &config).unwrap()
    };
    guard.hand_off_on_drop(&app, chat, None);
    session
        .lock()
        .await
        .enqueue_delivery(PendingDelivery::new(
            vec![ChatMessage::new(
                "user".into(),
                "Answer after the run.".into(),
            )],
            PushMode::Append,
            "user",
            true,
        ))
        .unwrap();
    (temp, app, session, config, guard)
}

#[tokio::test]
async fn a_release_cancelled_while_it_waits_for_the_chat_still_hands_the_chat_back() {
    let chat = "release-cancelled";
    let (_temp, app, session, config, guard) = runner_with_a_queued_message(chat).await;
    let token = config.runner_lease_token.clone().unwrap();
    // The run's release is cancelled at its first wait.
    let (entered, _release) = test_gates::arm("lease_release", &token);
    let releasing = tokio::spawn({
        let app = app.clone();
        async move {
            super::release_runner_chat(&app, chat, &config, &mut Some(guard)).await;
        }
    });
    bounded("the release reached its wait", entered.notified()).await;
    releasing.abort();
    let _ = releasing.await;

    // The lease is let go all the same, and the chat takes its queue as an idle
    // chat does.
    bounded("the cancelled release handed the chat back", async {
        loop {
            {
                let live = session.lock().await;
                if !live.has_runner_lease() && has_text(&live.messages, "Answer after the run.") {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
}

#[test]
fn a_lease_dropped_outside_a_runtime_on_a_busy_chat_is_released_without_a_panic() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let session = Arc::new(AMutex::new(ChatSession::new(
        "dropped-outside-a-runtime".into(),
    )));
    let mut config = super::test_support::minimal_config("dropped-outside-a-runtime", "parent");
    config.runner_lease_token = Some("outside-runtime-runner".into());
    config.abort_flag = Some(Arc::new(AtomicBool::new(false)));
    let guard = runtime.block_on(async {
        let mut live = session.lock().await;
        RunnerLeaseGuard::claim(&session, &mut live, &config).unwrap()
    });
    // Something holds the chat when the guard goes.
    let held = runtime.block_on(session.clone().lock_owned());
    let dropped = std::thread::spawn(move || drop(guard)).join();
    assert!(
        dropped.is_ok(),
        "dropping a lease outside a runtime panicked"
    );
    drop(held);
    // The lease is let go once the chat is free.
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        if !session.blocking_lock().has_runner_lease() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the dropped lease was never released"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    drop(runtime);
}

#[tokio::test]
async fn a_hand_back_aborted_after_its_durable_enqueue_never_lets_a_cancelled_delivery_through() {
    let chat = "abort-after-durable-enqueue";
    let OwnedChild {
        app,
        session,
        agent_id,
        config,
        guard,
        _temp,
    } = owned_child(chat).await;
    let moving = note("Cancel me after I was queued for the agent.");
    let id = moving.id.clone();
    session.lock().await.enqueue_delivery(moving).unwrap();

    // The run lets the chat go; its hand-back is held right after it queued the
    // delivery in the agent's durable queue.
    let (entered, _release) = test_gates::arm("hand_back", chat);
    let releasing = tokio::spawn({
        let (app, config) = (app.clone(), config.clone());
        async move {
            super::test_support::release_run_lease(&app, chat, &config, guard).await;
        }
    });
    bounded("the hand-back queued the delivery", entered.notified()).await;
    // A cancellation of the delivery waits for the move.
    let (waiting, _) = test_gates::arm("delivery_update_waits", chat);
    let cancel = tokio::spawn({
        let (app, id) = (app.clone(), id.clone());
        async move {
            crate::chat::delivery::update_pending_delivery_in_chat(app, chat, &id, None, true).await
        }
    });
    edit_reached_the_move(&cancel, &waiting).await;
    // The mover is aborted there: after its durable enqueue, before anything else.
    let (replayed, _) = test_gates::arm("hand_back_done", chat);
    releasing.abort();
    let _ = releasing.await;
    let cancelled = bounded("the cancellation ended", cancel).await.unwrap();
    assert!(cancelled.is_ok(), "{cancelled:?}");

    // The lease's drop replays the hand-back; once it ended, the cancelled
    // delivery is in no queue, so no run ever takes it.
    bounded("the hand-back's replay ended", replayed.notified()).await;
    assert!(!queued_here(&*session.lock().await, &id));
    assert!(
        !durably_queued(&app, &agent_id, &id).await,
        "the agent's queue kept a delivery whose cancellation succeeded"
    );
}

#[tokio::test]
async fn a_cancelled_delivery_resent_after_the_child_stopped_is_never_admitted() {
    let chat = "cancelled-native-replay";
    let OwnedChild {
        app,
        session,
        agent_id,
        config,
        guard,
        _temp,
    } = owned_child(chat).await;
    // A non-waking append reaches the running child through its registry queue.
    let append = PendingDelivery::new(
        vec![ChatMessage::new(
            "user".into(),
            "Cancelled before it ran.".into(),
        )],
        PushMode::Append,
        "test",
        false,
    );
    crate::agents::delivery::deliver_to_agent(app.clone(), &agent_id, append.clone())
        .await
        .unwrap();
    // It is cancelled while the chat holds no copy of it.
    assert!(!queued_here(&*session.lock().await, &append.id));
    crate::chat::delivery::update_pending_delivery_in_chat(
        app.clone(),
        chat,
        &append.id,
        None,
        true,
    )
    .await
    .unwrap();
    // The child stops: its run lets the chat go, and the agent finishes.
    super::test_support::release_run_lease(&app, chat, &config, guard).await;
    app.agents
        .mark_failed(&agent_id, "stopped for the test".into())
        .await
        .unwrap();

    // The same delivery reaches the chat again: no live runner takes it now.
    let resent = crate::chat::delivery::deliver_to_chat(app.clone(), chat, append.clone()).await;
    assert!(
        matches!(
            resent,
            Ok(refact_chat_api::DeliveryOutcome::Duplicate) | Err(_)
        ),
        "a cancelled delivery was admitted again: {resent:?}"
    );
    let live = session.lock().await;
    assert!(!has_text(&live.messages, "Cancelled before it ran."));
    assert!(!queued_here(&live, &append.id));
}

/// A follow-up note sent without a wake, as follow-up input for an agent is.
fn quiet_note(text: &str) -> PendingDelivery {
    PendingDelivery::new(
        vec![ChatMessage::new("user".into(), text.into())],
        PushMode::Append,
        "test",
        false,
    )
}

/// A child whose run is over and whose agent stopped, with `followup` waiting
/// in the agent's queue as input for a next run, and its chat saved and no
/// longer loaded. Returns the agent's id.
async fn unloaded_stopped_child(
    chat: &'static str,
    followup: &PendingDelivery,
) -> (tempfile::TempDir, AppState, String) {
    let OwnedChild {
        app,
        session,
        agent_id,
        config,
        guard,
        _temp,
    } = owned_child(chat).await;
    super::test_support::release_run_lease(&app, chat, &config, guard).await;
    app.agents
        .mark_failed(&agent_id, "stopped for the test".into())
        .await
        .unwrap();
    app.agents
        .enqueue_agent_message(&agent_id, followup.clone())
        .await
        .unwrap();
    assert!(durably_queued(&app, &agent_id, &followup.id).await);
    let snapshot = {
        let live = session.lock().await;
        crate::chat::trajectories::trajectory_snapshot_from_session(&live)
    };
    crate::chat::trajectories::save_trajectory_snapshot(app.gcx.clone(), snapshot)
        .await
        .unwrap();
    app.chat.sessions.write().await.remove(chat);
    drop(session);
    (_temp, app, agent_id)
}

/// `future`, bounded by a wall-clock watchdog on its own thread: a runtime
/// whose every thread is stuck still ends the test.
async fn within<T>(limit: Duration, future: impl std::future::Future<Output = T>) -> Option<T> {
    let (expired, alarm) = tokio::sync::oneshot::channel::<()>();
    let (finished, done) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = done.recv_timeout(limit) {
            let _ = expired.send(());
        }
    });
    tokio::pin!(future);
    let outcome = tokio::select! {
        biased;
        value = &mut future => Some(value),
        _ = alarm => None,
    };
    drop(finished);
    outcome
}

#[test]
fn an_unloaded_stopped_childs_cancellation_is_refused_without_reading_the_saved_chat() {
    // The engine may run with one blocking thread (REFACT_TOKIO_MAX_BLOCKING_THREADS=1);
    // here other work holds it for the whole cancellation.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let chat = "unloaded-cancel-reads-nothing";
    let (cancelled, untombstoned, still_queued) = runtime.block_on(async {
        let followup = quiet_note("Kept by the stopped agent.");
        let (_temp, app, agent_id) = unloaded_stopped_child(chat, &followup).await;
        // What the chat saved no longer parses: the answer must not depend on it.
        let path = crate::chat::trajectories::find_trajectory_path(app.gcx.clone(), chat)
            .await
            .expect("the chat was saved");
        std::fs::write(&path, "{\"id\": \"unreadable").unwrap();
        let (occupied, held) = tokio::sync::oneshot::channel::<()>();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let blocker = tokio::task::spawn_blocking(move || {
            let _ = occupied.send(());
            let _ = released.recv();
        });
        held.await.unwrap();
        let cancelled = within(
            Duration::from_secs(30),
            crate::chat::delivery::update_pending_delivery_in_chat(
                app.clone(),
                chat,
                &followup.id,
                None,
                true,
            ),
        )
        .await;
        let _ = release.send(());
        blocker.await.unwrap();
        (
            cancelled,
            !app.agents
                .is_delivery_cancelled(&agent_id, &followup.id)
                .await,
            durably_queued(&app, &agent_id, &followup.id).await,
        )
    });
    runtime.shutdown_timeout(Duration::from_secs(5));
    let cancelled = cancelled.expect("the cancellation waited on the filesystem");
    // Refused as on main: nothing tombstoned, the follow-up still the agent's.
    assert_eq!(cancelled, Err(format!("chat '{chat}' is not active")));
    assert!(untombstoned);
    assert!(still_queued);
}

/// What an admitted delivery's caller checks under the chat's lock: here, nothing.
fn admit_any(_: &ChatSession) -> Result<(), String> {
    Ok(())
}

#[tokio::test]
async fn a_live_runners_cancellation_is_not_outrun_by_a_copy_in_its_reopened_chat() {
    let chat = "live-runner-cancel-vs-reopen";
    let OwnedChild {
        app,
        session,
        agent_id,
        config,
        guard,
        _temp,
    } = owned_child(chat).await;
    // The run lets its chat go, which is saved and unloaded; the agent's run stays live.
    super::test_support::release_run_lease(&app, chat, &config, guard).await;
    let snapshot = {
        let live = session.lock().await;
        crate::chat::trajectories::trajectory_snapshot_from_session(&live)
    };
    crate::chat::trajectories::save_trajectory_snapshot(app.gcx.clone(), snapshot)
        .await
        .unwrap();
    app.chat.sessions.write().await.remove(chat);
    drop(session);
    assert!(app.agents.has_runtime(&agent_id).await);
    // A delivery then waits in the live run's queue.
    let queued = quiet_note("Cancelled while the run is live.");
    crate::agents::delivery::deliver_to_agent(app.clone(), &agent_id, queued.clone())
        .await
        .unwrap();
    assert!(durably_queued(&app, &agent_id, &queued.id).await);

    // The cancellation, which the live run's registry decides alone, is held
    // before its registry transaction.
    let (entered, release) = refact_agents_core::registry::cancel_gate::arm(&queued.id);
    let cancel = tokio::spawn({
        let (app, id) = (app.clone(), queued.id.clone());
        async move {
            crate::chat::delivery::update_pending_delivery_in_chat(app, chat, &id, None, true).await
        }
    });
    bounded(
        "the cancellation reached its transaction",
        entered.notified(),
    )
    .await;

    // The chat is reopened, and a copy of the delivery reaches it past the
    // runner (an admitted delivery is not routed) while a draft keeps its
    // append boundary closed.
    assert_eq!(
        crate::chat::session_runtime::restore_session_if_trajectory_exists(
            app.clone(),
            &app.chat.sessions,
            chat,
        )
        .await,
        crate::chat::session_runtime::SessionRestore::Open
    );
    let reopened = app.chat.sessions.read().await.get(chat).cloned().unwrap();
    reopened.lock().await.draft_message =
        Some(ChatMessage::new("assistant".into(), "Drafting.".into()));
    let (waits, _) = test_gates::arm("admission_waits_for_cancellation", chat);
    let resend = tokio::spawn({
        let (app, copy) = (app.clone(), queued.clone());
        async move { crate::chat::delivery::deliver_to_chat_admitted(app, chat, copy, &admit_any).await }
    });
    // The copy was admitted, or waits for the cancellation it would outrun.
    edit_reached_the_move(&resend, &waits).await;
    release.notify_one();
    let cancelled = bounded("the cancellation ended", cancel).await.unwrap();
    let resent = bounded("the copy's delivery ended", resend).await.unwrap();

    // The turn ends and the chat's queue drains.
    let mut live = reopened.lock().await;
    live.draft_message = None;
    live.drain_pending_deliveries();
    let held = has_text(&live.messages, "Cancelled while the run is live.")
        || queued_here(&live, &queued.id);
    assert!(
        cancelled.is_err() || !held,
        "the cancellation succeeded, yet the reopened chat holds the delivery"
    );
    // The cancellation looked first, and decided: the copy was refused.
    assert!(cancelled.is_ok(), "{cancelled:?}");
    let resent = resent.map(|receipt| receipt.outcome);
    assert!(
        matches!(resent, Ok(refact_chat_api::DeliveryOutcome::Duplicate)),
        "{resent:?}"
    );
    assert!(!durably_queued(&app, &agent_id, &queued.id).await);
}

#[tokio::test]
async fn a_cancellation_sees_the_chat_reopened_between_its_looks() {
    let chat = "reopened-between-looks";
    let followup = quiet_note("Follow-up input.");
    let (_temp, app, agent_id) = unloaded_stopped_child(chat, &followup).await;
    let queued = quiet_note("Queued in the reopened chat.");
    // A cancellation of a delivery to the chat has made its first look (no run
    // of the agent is live, or no session holds the chat) and is held before
    // the other.
    let (entered, release) = test_gates::arm("delivery_cancel_between_looks", chat);
    let cancel = tokio::spawn({
        let (app, id) = (app.clone(), queued.id.clone());
        async move {
            crate::chat::delivery::update_pending_delivery_in_chat(app, chat, &id, None, true).await
        }
    });
    bounded("the cancellation made its first look", entered.notified()).await;
    // Meanwhile the chat reopens, and the delivery waits in its queue behind a
    // turn's draft.
    assert_eq!(
        crate::chat::session_runtime::restore_session_if_trajectory_exists(
            app.clone(),
            &app.chat.sessions,
            chat,
        )
        .await,
        crate::chat::session_runtime::SessionRestore::Open
    );
    let reopened = app.chat.sessions.read().await.get(chat).cloned().unwrap();
    reopened.lock().await.draft_message =
        Some(ChatMessage::new("assistant".into(), "Drafting.".into()));
    let outcome = bounded(
        "the delivery",
        crate::chat::delivery::deliver_to_chat(app.clone(), chat, queued.clone()),
    )
    .await;
    assert!(
        matches!(outcome, Ok(refact_chat_api::DeliveryOutcome::Queued)),
        "{outcome:?}"
    );
    release.notify_one();

    // As on main, which looks at the run before the chat, the cancellation
    // finds the reopened chat and cancels its copy there.
    let cancelled = bounded("the cancellation ended", cancel).await.unwrap();
    assert_eq!(cancelled, Ok(()));
    let mut live = reopened.lock().await;
    assert!(!queued_here(&live, &queued.id));
    live.draft_message = None;
    live.drain_pending_deliveries();
    assert!(!has_text(&live.messages, "Queued in the reopened chat."));
    drop(live);
    assert!(
        app.agents
            .is_delivery_cancelled(&agent_id, &queued.id)
            .await
    );
}
