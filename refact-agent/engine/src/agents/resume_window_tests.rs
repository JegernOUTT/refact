//! Regressions for the window between accepting a resume or continued turn and
//! its runner starting on the child's session. The run is validated against the
//! child's live session when it is accepted and starts on that session only
//! after admission, so nothing the engine does on its own may change or close
//! that session in between, while edits by another actor must still refuse it.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serial_test::serial;
use tokio::sync::{oneshot, Mutex};

use crate::agents::spawn::{SpawnGoal, TestRunnerGuard};
use crate::agents::spawn_lifecycle_tests::{await_completion, repo_fixture, spawn_request, RepoFixture};
use crate::agents::types::{BackgroundAgent, BgAgentKind, BgAgentStatus};
use crate::app_state::AppState;
use crate::call_validation::ChatMessage;
use crate::chat::goal_monitor::{
    dispatch_goal_nudge, GoalNudgeOutcome, GoalNudgeSkip, GoalNudgeTrigger,
};
use crate::chat::trajectories::save_trajectory_as;
use crate::chat::types::{
    ChatSession, GoalLedgerOp, GoalStatus, PendingDelivery, PushMode, SessionState,
};
use crate::subchat::{
    finish_stateful_subchat_session, mirror_subchat_messages_into_session, SubchatResult,
};

/// How the first run of the fake child ends.
#[derive(Clone, Copy, PartialEq)]
enum FirstRun {
    /// A normal final answer: the agent completes.
    Answers,
    /// The runner dies after dispatching a tool (as when a progress save was
    /// refused mid-rebase): the agent fails with an incomplete tool call.
    DiesMidTool,
}

struct FakeChild {
    _runner: TestRunnerGuard,
    attempts: Arc<AtomicUsize>,
    resumed_with: Arc<Mutex<Vec<ChatMessage>>>,
    /// A resumed run waits for this before it finishes.
    finish_resumed: Arc<tokio::sync::Semaphore>,
}

fn install_fake_child(first: FirstRun) -> FakeChild {
    let child = install_gated_fake_child(first);
    child.finish_resumed.add_permits(1024);
    child
}

/// Like `install_fake_child`, but a resumed run holds until the test adds a
/// permit to `finish_resumed`.
fn install_gated_fake_child(first: FirstRun) -> FakeChild {
    let attempts = Arc::new(AtomicUsize::new(0));
    let resumed_with = Arc::new(Mutex::new(Vec::new()));
    let finish_resumed = Arc::new(tokio::sync::Semaphore::new(0));
    let runner = crate::agents::spawn::install_test_runner({
        let attempts = attempts.clone();
        let resumed_with = resumed_with.clone();
        let finish_resumed = finish_resumed.clone();
        Arc::new(move |gcx, mut messages, config| {
            let attempts = attempts.clone();
            let resumed_with = resumed_with.clone();
            let finish_resumed = finish_resumed.clone();
            Box::pin(async move {
                let app = AppState::from_gcx(gcx.clone()).await;
                let id = config.chat_id.clone().unwrap();
                let session = app.chat.sessions.read().await.get(&id).cloned().unwrap();
                let thread = session.lock().await.thread.clone();
                let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                let dies = attempt == 0 && first == FirstRun::DiesMidTool;
                if dies {
                    let mut call = ChatMessage::new("assistant".into(), "rebasing".into());
                    call.tool_calls = Some(
                        serde_json::from_value(serde_json::json!([{
                            "id": "interrupted-call", "type": "function", "index": 0,
                            "function": {"name": "shell", "arguments": "{\"command\":\"git rebase main\"}"}
                        }]))
                        .unwrap(),
                    );
                    messages.push(call);
                } else {
                    if attempt > 0 {
                        *resumed_with.lock().await = messages.clone();
                        finish_resumed.acquire().await.unwrap().forget();
                    }
                    messages.push(ChatMessage::new(
                        "assistant".into(),
                        format!("answer {attempt}"),
                    ));
                }
                save_trajectory_as(gcx, &thread, &messages).await;
                mirror_subchat_messages_into_session(&app, &id, &messages).await;
                finish_stateful_subchat_session(&app, &id, &config).await;
                if dies {
                    return Err("child runner stopped after dispatching a tool".into());
                }
                Ok(SubchatResult {
                    messages,
                    metering: serde_json::Map::new(),
                    chat_id: Some(id),
                    aborted: false,
                })
            })
        })
    });
    FakeChild {
        _runner: runner,
        attempts,
        resumed_with,
        finish_resumed,
    }
}

async fn install_parent(fixture: &RepoFixture, parent_id: &str) {
    let mut parent = ChatSession::new(parent_id.into());
    parent.work_project_root = Some(fixture.source.clone());
    parent.set_runtime_state(SessionState::Generating, None);
    fixture
        .app
        .chat
        .sessions
        .write()
        .await
        .insert(parent_id.into(), Arc::new(Mutex::new(parent)));
}

/// Spawns the child, lets its first run end and its execution slot go, and
/// returns the stopped record with the child's live session.
async fn stopped_child(
    fixture: &RepoFixture,
    parent_id: &str,
    with_goal: bool,
) -> (BackgroundAgent, Arc<Mutex<ChatSession>>) {
    let mut request = spawn_request(parent_id, BgAgentKind::Subagent);
    if with_goal {
        request.goal = Some(SpawnGoal {
            content: "Keep the branch history clean".into(),
            criteria: Vec::new(),
            budget: None,
        });
    }
    let handle = crate::agents::spawn::spawn_background_agent(fixture.app.clone(), request)
        .await
        .unwrap();
    let child = handle.child_chat_id.clone();
    let stopped = await_completion(handle).await;
    tokio::time::timeout(Duration::from_secs(30), async {
        while fixture.app.agent_executions.get(&child).is_some()
            || fixture.app.agent_executions.task_active(&child)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("child released its execution slot");
    let session = fixture
        .app
        .chat
        .sessions
        .read()
        .await
        .get(&child)
        .cloned()
        .expect("the stopped child's session stays loaded");
    let stopped = fixture.app.agents.get_any(&stopped.agent_id).await.unwrap();
    (stopped, session)
}

/// Accepts a resume (or, for a completed child, a continued turn) and keeps it
/// queued until the returned sender is used: the admission wait.
async fn accept_queued_run(
    app: &AppState,
    parent_id: &str,
    stopped: &BackgroundAgent,
    instruction: &str,
    reconcile_incomplete: bool,
) -> (BackgroundAgent, oneshot::Sender<()>) {
    let (start, accepted) = oneshot::channel();
    let queued = crate::agents::spawn::resume_agent_inner(
        app.clone(),
        parent_id,
        &stopped.agent_id,
        None,
        stopped.change_seq,
        Some(instruction.into()),
        reconcile_incomplete,
        accepted,
    )
    .await
    .unwrap();
    assert_eq!(queued.status, BgAgentStatus::Queued);
    assert_eq!(queued.run_generation, stopped.run_generation + 1);
    (queued, start)
}

async fn wait_for_generation_end(
    app: &AppState,
    agent_id: &str,
    generation: u64,
) -> BackgroundAgent {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let record = app.agents.get_any(agent_id).await.unwrap();
            if record.run_generation == generation && record.status.is_terminal() {
                return record;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("queued run did not finish")
}

/// Makes the idle child look stalled to the goal monitor. No real queue
/// processor runs in these tests, so a nudge cannot start a provider turn.
fn stall_for_goal_monitor(session: &mut ChatSession) {
    session.last_activity = Instant::now() - Duration::from_secs(600);
    session
        .queue_processor_running
        .store(true, Ordering::SeqCst);
}

/// Everything a goal nudge would touch.
fn goal_surface(session: &ChatSession) -> serde_json::Value {
    serde_json::json!({
        "goal": session.goal,
        "ledger": session.goal_ledger,
        "deliveries": session.pending_deliveries,
        "messages": session.messages.len(),
        "version": session.trajectory_version,
    })
}

fn event_source(message: &ChatMessage) -> Option<&str> {
    message.extra.get("event")?.get("source")?.as_str()
}

#[serial(test_runner)]
#[tokio::test]
async fn continued_turn_of_a_completed_child_with_an_active_goal_is_not_nudged_while_queued() {
    let fixture = repo_fixture().await;
    let app = fixture.app.clone();
    let parent_id = "queued-turn-goal-parent";
    install_parent(&fixture, parent_id).await;
    let child = install_fake_child(FirstRun::Answers);
    let (completed, session) = stopped_child(&fixture, parent_id, true).await;
    assert_eq!(completed.status, BgAgentStatus::Completed);
    {
        let mut live = session.lock().await;
        assert!(
            live.goal
                .as_ref()
                .is_some_and(|goal| goal.active && goal.status == GoalStatus::Active),
            "a child that completes normally keeps its active goal"
        );
        stall_for_goal_monitor(&mut live);
    }
    assert_eq!(
        dispatch_goal_nudge(app.clone(), session.clone(), GoalNudgeTrigger::Monitor).await,
        GoalNudgeOutcome::Skipped(GoalNudgeSkip::Sealed),
        "a finished child is sealed against goal nudges"
    );

    let (queued, start) = accept_queued_run(
        &app,
        parent_id,
        &completed,
        "Now do the second half.",
        false,
    )
    .await;
    // Accepting the turn lifts the seal and publishes a registry revision,
    // which is exactly when the goal monitor re-examines this idle child.
    let before = goal_surface(&*session.lock().await);
    let outcome =
        dispatch_goal_nudge(app.clone(), session.clone(), GoalNudgeTrigger::Monitor).await;
    let after = goal_surface(&*session.lock().await);
    start.send(()).unwrap();

    let done = wait_for_generation_end(&app, &completed.agent_id, queued.run_generation).await;
    assert_eq!(
        done.status,
        BgAgentStatus::Completed,
        "the accepted continuation must run, not fail: {:?}",
        done.error
    );
    assert_eq!(
        outcome,
        GoalNudgeOutcome::Skipped(GoalNudgeSkip::IntentionallyWaiting)
    );
    assert_eq!(
        after, before,
        "the queued turn's history was left untouched"
    );
    assert_eq!(done.result_summary.as_deref(), Some("answer 1"));
    assert_eq!(child.attempts.load(Ordering::SeqCst), 2);
    let resumed = child.resumed_with.lock().await;
    assert!(resumed
        .iter()
        .any(|message| message.content.content_text_only() == "Now do the second half."));
    assert!(resumed
        .iter()
        .all(|message| event_source(message) != Some("chat.goal_monitor")));
}

#[serial(test_runner)]
#[tokio::test]
async fn idle_cleanup_leaves_a_continued_child_session_to_its_queued_turn() {
    let fixture = repo_fixture().await;
    let app = fixture.app.clone();
    let parent_id = "queued-turn-idle-parent";
    install_parent(&fixture, parent_id).await;
    let child = install_fake_child(FirstRun::Answers);
    let (completed, session) = stopped_child(&fixture, parent_id, false).await;
    assert_eq!(completed.status, BgAgentStatus::Completed);
    let child_chat_id = completed.child_chat_id.clone().unwrap();
    crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;

    let (queued, start) = accept_queued_run(
        &app,
        parent_id,
        &completed,
        "Now do the second half.",
        false,
    )
    .await;
    {
        // The continuation waits for admission while the child's idle timeout runs out.
        let mut live = session.lock().await;
        assert!(!live.trajectory_dirty, "the stopped child is saved");
        live.last_activity =
            Instant::now() - crate::chat::types::session_idle_timeout() - Duration::from_secs(1);
    }
    // The idle scheduler passes the cleanup its own reference, so give up ours.
    let evicted = crate::chat::session_runtime::cleanup_idle_session_for_test(
        app.clone(),
        &child_chat_id,
        session,
    )
    .await;
    start.send(()).unwrap();

    let done = wait_for_generation_end(&app, &completed.agent_id, queued.run_generation).await;
    assert_eq!(
        done.status,
        BgAgentStatus::Completed,
        "the accepted continuation must run, not fail: {:?}",
        done.error
    );
    assert!(!evicted, "a session held by a queued turn is not idle");
    assert_eq!(child.attempts.load(Ordering::SeqCst), 2);
    assert!(child
        .resumed_with
        .lock()
        .await
        .iter()
        .any(|message| message.content.content_text_only() == "Now do the second half."));
}

#[serial(test_runner)]
#[tokio::test]
async fn reconciled_recovery_is_not_failed_by_a_goal_nudge_while_queued() {
    let fixture = repo_fixture().await;
    let app = fixture.app.clone();
    let parent_id = "queued-recovery-goal-parent";
    install_parent(&fixture, parent_id).await;
    let child = install_fake_child(FirstRun::DiesMidTool);
    let (failed, session) = stopped_child(&fixture, parent_id, true).await;
    assert_eq!(failed.status, BgAgentStatus::Failed);
    stall_for_goal_monitor(&mut *session.lock().await);

    let (queued, start) = accept_queued_run(
        &app,
        parent_id,
        &failed,
        "Inspect the interrupted rebase before continuing.",
        true,
    )
    .await;
    let before = goal_surface(&*session.lock().await);
    let outcome =
        dispatch_goal_nudge(app.clone(), session.clone(), GoalNudgeTrigger::Monitor).await;
    let after = goal_surface(&*session.lock().await);
    start.send(()).unwrap();

    let done = wait_for_generation_end(&app, &failed.agent_id, queued.run_generation).await;
    assert_eq!(
        done.status,
        BgAgentStatus::Completed,
        "the accepted recovery must run, not fail: {:?}",
        done.error
    );
    assert_eq!(
        outcome,
        GoalNudgeOutcome::Skipped(GoalNudgeSkip::IntentionallyWaiting)
    );
    assert_eq!(after, before);
    let resumed = child.resumed_with.lock().await;
    assert_eq!(
        resumed
            .iter()
            .filter(|message| message.extra.contains_key("agent_recovery"))
            .count(),
        1,
        "the interrupted call is reconciled as unknown, not replayed"
    );
    assert!(resumed
        .iter()
        .all(|message| event_source(message) != Some("chat.goal_monitor")));
}

#[serial(test_runner)]
#[tokio::test]
async fn queued_recovery_still_refuses_another_actors_goal_ledger_or_queue_edit() {
    for edit in ["goal", "ledger", "chat_queue", "parent_mail"] {
        let fixture = repo_fixture().await;
        let app = fixture.app.clone();
        let parent_id = "queued-recovery-edit-parent";
        install_parent(&fixture, parent_id).await;
        let child = install_fake_child(FirstRun::DiesMidTool);
        let (failed, session) = stopped_child(&fixture, parent_id, true).await;

        let (queued, start) = accept_queued_run(
            &app,
            parent_id,
            &failed,
            "Inspect the interrupted rebase before continuing.",
            true,
        )
        .await;
        if edit == "parent_mail" {
            // Routed to the agent registry and mirrored into the child session.
            crate::agents::delivery::deliver_to_agent(
                app.clone(),
                &failed.agent_id,
                PendingDelivery::new(
                    vec![ChatMessage::new("user".into(), "Parent note.".into())],
                    PushMode::Append,
                    "test",
                    true,
                ),
            )
            .await
            .unwrap();
        } else {
            let mut live = session.lock().await;
            match edit {
                "goal" => assert!(live.goal_set_status(GoalStatus::Paused)),
                "ledger" => {
                    live.goal_ledger_append(GoalLedgerOp::NoProgressNoted);
                }
                "chat_queue" => {
                    live.enqueue_delivery(PendingDelivery::new(
                        vec![ChatMessage::new(
                            "user".into(),
                            "typed into the child".into(),
                        )],
                        PushMode::Append,
                        "user",
                        false,
                    ))
                    .unwrap();
                }
                _ => unreachable!(),
            }
        }
        start.send(()).unwrap();

        let done = wait_for_generation_end(&app, &failed.agent_id, queued.run_generation).await;
        assert_eq!(
            done.status,
            BgAgentStatus::Failed,
            "{edit}: {:?}",
            done.error
        );
        let error = done.error.clone().unwrap_or_default();
        assert!(
            error.contains("child trajectory changed while resume was queued"),
            "{edit}: {error}"
        );
        assert_eq!(
            child.attempts.load(Ordering::SeqCst),
            1,
            "{edit}: nothing was dispatched"
        );
        fixture.app.agent_executions.shutdown().await;
    }
}

async fn wait_for_generation(
    app: &AppState,
    agent_id: &str,
    generation: u64,
    reached: impl Fn(&BackgroundAgent) -> bool,
) -> BackgroundAgent {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let record = app.agents.get_any(agent_id).await.unwrap();
            if record.run_generation == generation
                && (reached(&record) || record.status.is_terminal())
            {
                return record;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("queued run did not move")
}

#[serial(test_runner)]
#[tokio::test]
async fn delayed_process_completion_waits_for_the_queued_run_to_lease_the_child() {
    use crate::exec::{ExecMode, ExecProcessId, ExecStatus, ProcessCompletionEvent};
    use crate::chat::types::{GoalWait, GoalWaitSubject};
    let fixture = repo_fixture().await;
    let app = fixture.app.clone();
    let parent_id = "queued-recovery-process-parent";
    install_parent(&fixture, parent_id).await;
    let child = install_gated_fake_child(FirstRun::DiesMidTool);
    let (failed, session) = stopped_child(&fixture, parent_id, true).await;
    assert_eq!(failed.status, BgAgentStatus::Failed);
    let child_chat_id = failed.child_chat_id.clone().unwrap();
    let process = GoalWaitSubject::Process {
        process_id: "late-build".into(),
    };
    // The child left a background build running and its goal waiting on it.
    assert!(session
        .lock()
        .await
        .goal_begin_wait(GoalWait::new(process.clone(), None), 1));
    let failed = app.agents.get_any(&failed.agent_id).await.unwrap();

    let (queued, start) = accept_queued_run(
        &app,
        parent_id,
        &failed,
        "Inspect the interrupted rebase before continuing.",
        true,
    )
    .await;
    let mut destinations = app.runtime.tool_jobs.delivery_destinations.subscribe();
    let before = goal_surface(&*session.lock().await);
    let record_before = app.agents.get_any(&failed.agent_id).await.unwrap();
    // The build finishes while the accepted run waits for admission.
    let outcome = crate::chat::notifications::deliver_process_completion(
        app.clone(),
        &ProcessCompletionEvent {
            process_id: ExecProcessId("late-build".into()),
            chat_id: child_chat_id.clone(),
            status: ExecStatus::Exited {
                exit_code: Some(0),
            },
            exit_code: Some(0),
            duration_ms: Some(5),
            short_description: "late build".into(),
            mode: ExecMode::Background,
            push: PushMode::Append,
        },
    )
    .await;
    assert_eq!(outcome, Ok(crate::chat::types::DeliveryOutcome::Queued));
    assert_eq!(
        goal_surface(&*session.lock().await),
        before,
        "nothing edits the child the run was accepted on"
    );
    let record_now = app.agents.get_any(&failed.agent_id).await.unwrap();
    assert_eq!(record_now.change_seq, record_before.change_seq);
    assert!(record_now.pending_deliveries.is_empty());
    start.send(()).unwrap();

    let running = wait_for_generation(&app, &failed.agent_id, queued.run_generation, |record| {
        record.status == BgAgentStatus::Running
    })
    .await;
    assert_eq!(
        running.status,
        BgAgentStatus::Running,
        "the accepted recovery must start, not fail: {:?}",
        running.error
    );
    // Once the run owns the child, the held completion and settlement land.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let settled = session.lock().await.goal_wait().is_none();
            let delivered = app
                .agents
                .pending_deliveries(&failed.agent_id)
                .await
                .iter()
                .any(|delivery| delivery.source == "exec.registry");
            if settled && delivered {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the held completion reaches the running child");
    let woke = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if destinations.recv().await.unwrap() == child_chat_id {
                break;
            }
        }
    })
    .await;
    assert!(woke.is_ok(), "the job bridge is woken for the leased child");
    child.finish_resumed.add_permits(1);
    let done = wait_for_generation_end(&app, &failed.agent_id, queued.run_generation).await;
    assert_eq!(done.status, BgAgentStatus::Completed, "{:?}", done.error);
}

#[serial(test_runner)]
#[tokio::test]
async fn goal_nudge_that_crosses_a_resume_acceptance_does_not_apply() {
    use crate::chat::goal_monitor::BEFORE_GOAL_NUDGE_APPLY;
    use crate::chat::types::GoalBudget;
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let workspace = tempfile::tempdir().unwrap();
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![workspace.path().to_path_buf()];
    let app = AppState::from_gcx(gcx).await;
    let chat_id = format!("crossing-nudge-{}", uuid::Uuid::new_v4());
    let mut session = ChatSession::new(chat_id.clone());
    session.add_message(ChatMessage::new("user".into(), "ship the fix".into()));
    session.add_message(ChatMessage::new("assistant".into(), "done".into()));
    session.install_goal("agent", "ship the fix", true, GoalBudget::default());
    stall_for_goal_monitor(&mut session);
    let session = Arc::new(Mutex::new(session));
    app.chat
        .sessions
        .write()
        .await
        .insert(chat_id.clone(), session.clone());
    let (agent, _, _) = app
        .agents
        .create(crate::agents::types::CreateAgentRequest {
            parent_chat_id: "crossing-nudge-parent".into(),
            parent_root_chat_id: Some("crossing-nudge-parent".into()),
            parent_tool_call_id: None,
            kind: BgAgentKind::Subagent,
            config_name: "test".into(),
            title: "crossing nudge".into(),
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
    // The previous run has let go of the session but not yet reported its end:
    // the nudge's unlocked checks see a live, unleased, unsealed child.
    app.agents
        .mark_running(&agent.agent_id, chat_id.clone())
        .await
        .unwrap();

    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let nudge = tokio::spawn(BEFORE_GOAL_NUDGE_APPLY.scope(
        (entered.clone(), release.clone()),
        dispatch_goal_nudge(app.clone(), session.clone(), GoalNudgeTrigger::Monitor),
    ));
    entered.notified().await;
    // Meanwhile the run ends and the parent continues the child: the accepted
    // run holds the chat before it reads the session.
    let completed = app
        .agents
        .mark_completed(
            &agent.agent_id,
            crate::agents::types::AgentCompletion {
                result_summary: "done".into(),
                edited_files: vec![],
                diff_summary: None,
                conflict_summary: None,
                child_chat_id: Some(chat_id.clone()),
                deliverable_status: None,
                handoff: None,
            },
        )
        .await
        .unwrap();
    let hold = app.agent_executions.hold_chat(&chat_id);
    app.agents
        .reopen_for_parent_run(
            &agent.agent_id,
            "crossing-nudge-parent",
            completed.change_seq,
            false,
            None,
        )
        .await
        .unwrap();
    let before = goal_surface(&*session.lock().await);
    release.notify_one();
    let outcome = nudge.await.unwrap();

    assert_eq!(
        outcome,
        GoalNudgeOutcome::Skipped(GoalNudgeSkip::IntentionallyWaiting)
    );
    assert_eq!(goal_surface(&*session.lock().await), before);
    drop(hold);
}

#[serial(test_runner)]
#[tokio::test]
async fn abandoned_queued_run_hands_its_child_back_to_idle_cleanup() {
    let fixture = repo_fixture().await;
    let app = fixture.app.clone();
    let parent_id = "abandoned-turn-idle-parent";
    install_parent(&fixture, parent_id).await;
    let child = install_fake_child(FirstRun::Answers);
    let (completed, session) = stopped_child(&fixture, parent_id, false).await;
    let child_chat_id = completed.child_chat_id.clone().unwrap();
    crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;
    let (_queued, start) = accept_queued_run(
        &app,
        parent_id,
        &completed,
        "Now do the second half.",
        false,
    )
    .await;
    let changed = session.lock().await.state_changed.clone();
    session.lock().await.last_activity =
        Instant::now() - crate::chat::types::session_idle_timeout() - Duration::from_secs(1);
    drop(session);
    let notified = changed.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();

    // The parent's call never acknowledges: the accepted run ends unstarted.
    drop(start);
    // An idle cleanup refused while the run held the chat waits for a state
    // change; the released hold must be one, or it waits forever.
    tokio::time::timeout(Duration::from_secs(10), notified)
        .await
        .expect("releasing the hold wakes the child's idle cleanup");
    tokio::time::timeout(Duration::from_secs(10), async {
        while app.agent_executions.chat_held(&child_chat_id)
            || app.agent_executions.task_active(&child_chat_id)
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let session = app
        .chat
        .sessions
        .read()
        .await
        .get(&child_chat_id)
        .cloned()
        .unwrap();
    assert!(
        crate::chat::session_runtime::cleanup_idle_session_for_test(
            app.clone(),
            &child_chat_id,
            session,
        )
        .await
    );
    assert!(!app.chat.sessions.read().await.contains_key(&child_chat_id));
    assert_eq!(child.attempts.load(Ordering::SeqCst), 1);
}

#[serial(test_runner)]
#[tokio::test]
async fn idle_cleanup_never_fences_the_jobs_of_a_held_child() {
    let fixture = repo_fixture().await;
    let app = fixture.app.clone();
    let parent_id = "held-turn-jobs-parent";
    install_parent(&fixture, parent_id).await;
    let _child = install_fake_child(FirstRun::Answers);
    let (completed, session) = stopped_child(&fixture, parent_id, false).await;
    let child_chat_id = completed.child_chat_id.clone().unwrap();
    crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;
    let (_queued, start) = accept_queued_run(
        &app,
        parent_id,
        &completed,
        "Now do the second half.",
        false,
    )
    .await;
    // A job the child started is still running in its scope.
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let job = app
        .runtime
        .tool_jobs
        .scopes
        .acquire(
            &[app.runtime.tool_jobs.chat_scope_key(&child_chat_id)],
            cancel.clone(),
        )
        .unwrap();
    session.lock().await.last_activity =
        Instant::now() - crate::chat::types::session_idle_timeout() - Duration::from_secs(1);
    let cleaned = tokio::time::timeout(
        Duration::from_secs(5),
        crate::chat::session_runtime::cleanup_idle_session_for_test(
            app.clone(),
            &child_chat_id,
            session,
        ),
    )
    .await;
    assert_eq!(
        cleaned,
        Ok(false),
        "a held child is left alone, without fencing"
    );
    assert!(
        !cancel.load(Ordering::SeqCst),
        "the held child's job was not asked to stop"
    );
    drop(job);
    drop(start);
}
