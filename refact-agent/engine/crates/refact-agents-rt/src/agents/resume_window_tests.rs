//! Regressions for the window between accepting a resume or continued turn and
//! its run starting. Acceptance takes ownership of the child (the runner lease,
//! together with the `expected_change_seq` CAS), so from acceptance the child
//! is an owned session: what lands in it, or in the agent's runner queue, is
//! input to the accepted run, and nothing refuses that run except what it
//! cannot start from (a paused goal, a lost owner, cancellation).

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serial_test::serial;
use tokio::sync::{oneshot, Mutex, Notify, Semaphore};

use crate::agents::spawn::{SpawnGoal, TestRunnerGuard};
use crate::agents::spawn_lifecycle_tests::{await_completion, repo_fixture, spawn_request, RepoFixture};
use crate::agents::types::{BackgroundAgent, BgAgentKind, BgAgentStatus};
use crate::app_state::AppState;
use crate::call_validation::ChatMessage;
use crate::chat::goal_monitor::{
    dispatch_goal_nudge, GoalNudgeOutcome, GoalNudgeSkip, GoalNudgeTrigger,
};
use crate::chat::trajectories::save_trajectory_as;
use crate::chat::types::{ChatSession, GoalStatus, PendingDelivery, PushMode, SessionState};
use crate::subchat::{
    finish_stateful_subchat_session, mirror_subchat_messages_into_session, SubchatResult,
};

const WAIT: Duration = Duration::from_secs(30);

async fn bounded<T>(what: &str, future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(WAIT, future)
        .await
        .unwrap_or_else(|_| panic!("timed out: {what}"))
}

/// How the first run of the fake child ends.
#[derive(Clone, Copy, PartialEq)]
enum FirstRun {
    /// A normal final answer: the agent completes.
    Answers,
    /// The runner dies after dispatching a tool (as when a progress save was
    /// refused mid-rebase): the agent fails with an incomplete tool call.
    DiesMidTool,
    /// Starts a background tool job that outlives the run, then answers.
    LeavesAJobRunning,
}

struct FakeChild {
    _runner: TestRunnerGuard,
    attempts: Arc<AtomicUsize>,
    resumed_with: Arc<Mutex<Vec<ChatMessage>>>,
    /// Notified once a resumed run has recorded what it was resumed with.
    resumed: Arc<Notify>,
    /// The first run, once its lease is released, waits for a permit here.
    finish_first: Arc<Semaphore>,
    /// A resumed run waits for a permit here before it finishes.
    finish_resumed: Arc<Semaphore>,
    /// Released to let the job a `LeavesAJobRunning` child started finish.
    job_release: Arc<Notify>,
}

fn install_fake_child(first: FirstRun) -> FakeChild {
    let child = install_gated_fake_child(first);
    child.finish_first.add_permits(1024);
    child.finish_resumed.add_permits(1024);
    child
}

fn install_gated_fake_child(first: FirstRun) -> FakeChild {
    let attempts = Arc::new(AtomicUsize::new(0));
    let resumed_with = Arc::new(Mutex::new(Vec::new()));
    let finish_first = Arc::new(Semaphore::new(0));
    let finish_resumed = Arc::new(Semaphore::new(0));
    let job_release = Arc::new(Notify::new());
    let resumed = Arc::new(Notify::new());
    let runner = crate::agents::spawn::install_test_runner({
        let (attempts, resumed_with) = (attempts.clone(), resumed_with.clone());
        let (finish_first, finish_resumed) = (finish_first.clone(), finish_resumed.clone());
        let job_release = job_release.clone();
        let resumed = resumed.clone();
        Arc::new(move |gcx, mut messages, config| {
            let (attempts, resumed_with) = (attempts.clone(), resumed_with.clone());
            let (finish_first, finish_resumed) = (finish_first.clone(), finish_resumed.clone());
            let job_release = job_release.clone();
            let resumed = resumed.clone();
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
                    if attempt == 0 && first == FirstRun::LeavesAJobRunning {
                        messages.extend(start_background_job(&app, &id, job_release.clone()).await);
                    }
                    if attempt > 0 {
                        *resumed_with.lock().await = messages.clone();
                        resumed.notify_one();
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
                if attempt == 0 {
                    // The run's lease is released but its end is not reported
                    // yet: the gap a nudge's unlocked checks can see.
                    session
                        .lock()
                        .await
                        .release_runner(config.runner_lease_token.as_deref().unwrap());
                    finish_first.acquire().await.unwrap().forget();
                }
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
        resumed,
        finish_first,
        finish_resumed,
        job_release,
    }
}

/// A background tool job bound to the child's call, accepted without
/// finishing; it completes when `release` is notified.
async fn start_background_job(
    app: &AppState,
    chat_id: &str,
    release: Arc<Notify>,
) -> Vec<ChatMessage> {
    crate::chat::tool_job_test_support::start_background_job(
        app,
        chat_id,
        "unpublished_fixture_tool",
        "job-call",
        "turn-job-call",
        "late job result",
        release,
    )
    .await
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

fn goal_request(fixture_parent: &str, with_goal: bool) -> crate::agents::spawn::SpawnRequest {
    let mut request = spawn_request(fixture_parent, BgAgentKind::Subagent);
    if with_goal {
        request.goal = Some(SpawnGoal {
            content: "Keep the branch history clean".into(),
            criteria: Vec::new(),
            budget: None,
        });
    }
    request
}

async fn session_of(app: &AppState, chat_id: &str) -> Arc<Mutex<ChatSession>> {
    app.chat
        .sessions
        .read()
        .await
        .get(chat_id)
        .cloned()
        .expect("the child's session stays loaded")
}

async fn slot_released(app: &AppState, chat_id: &str) {
    bounded("child released its execution slot", async {
        while app.agent_executions.get(chat_id).is_some()
            || app.agent_executions.task_active(chat_id)
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
}

/// Spawns the child, lets its first run end and its execution slot go, and
/// returns the stopped record with the child's live session.
async fn stopped_child(
    fixture: &RepoFixture,
    parent_id: &str,
    with_goal: bool,
) -> (BackgroundAgent, Arc<Mutex<ChatSession>>) {
    let handle = crate::agents::spawn::spawn_background_agent(
        fixture.app.clone(),
        goal_request(parent_id, with_goal),
    )
    .await
    .unwrap();
    let child = handle.child_chat_id.clone();
    let stopped = await_completion(handle).await;
    slot_released(&fixture.app, &child).await;
    let session = session_of(&fixture.app, &child).await;
    let stopped = fixture.app.agents.get_any(&stopped.agent_id).await.unwrap();
    (stopped, session)
}

/// Accepts a resume (for a completed child, a continued turn) and keeps the
/// accepted run waiting until the returned sender is used: the admission wait.
async fn accept_queued_run(
    app: &AppState,
    parent_id: &str,
    stopped: &BackgroundAgent,
    instruction: &str,
    reconcile_incomplete: bool,
) -> Result<(BackgroundAgent, oneshot::Sender<()>), String> {
    let (start, accepted) = oneshot::channel();
    let queued = bounded(
        "the resume was accepted or refused",
        crate::agents::spawn::resume_agent_inner(
            app.clone(),
            parent_id,
            &stopped.agent_id,
            None,
            stopped.change_seq,
            Some(instruction.into()),
            reconcile_incomplete,
            accepted,
        ),
    )
    .await?;
    assert_eq!(queued.status, BgAgentStatus::Queued);
    assert_eq!(queued.run_generation, stopped.run_generation + 1);
    Ok((queued, start))
}

async fn generation_reaches(
    app: &AppState,
    agent_id: &str,
    generation: u64,
    reached: impl Fn(&BackgroundAgent) -> bool,
) -> BackgroundAgent {
    bounded("the accepted run moved", async {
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
}

async fn generation_ends(app: &AppState, agent_id: &str, generation: u64) -> BackgroundAgent {
    generation_reaches(app, agent_id, generation, |_| false).await
}

/// Makes the idle child look stalled to the goal monitor. No real queue
/// processor runs in these tests, so a nudge cannot start a provider turn.
fn stall_for_goal_monitor(session: &mut ChatSession) {
    session.last_activity = Instant::now() - Duration::from_secs(600);
    session
        .queue_processor_running
        .store(true, Ordering::SeqCst);
}

fn idle_for_cleanup(session: &mut ChatSession) {
    session.last_activity =
        Instant::now() - crate::chat::types::session_idle_timeout() - Duration::from_secs(1);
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

fn has_text(messages: &[ChatMessage], text: &str) -> bool {
    messages
        .iter()
        .any(|message| message.content.content_text_only().contains(text))
}

#[serial(test_runner)]
#[tokio::test]
async fn continued_turn_owns_its_completed_child_from_acceptance() {
    let fixture = repo_fixture().await;
    let app = fixture.app.clone();
    let parent_id = "owned-turn-goal-parent";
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

    let (queued, start) = accept_queued_run(
        &app,
        parent_id,
        &completed,
        "Now do the second half.",
        false,
    )
    .await
    .unwrap();
    assert!(
        session.lock().await.has_runner_lease(),
        "acceptance owns the child"
    );
    // Accepting lifts the seal and publishes a registry revision, which is when
    // the goal monitor re-examines this idle-looking child.
    let before = goal_surface(&*session.lock().await);
    let outcome =
        dispatch_goal_nudge(app.clone(), session.clone(), GoalNudgeTrigger::Monitor).await;
    assert_eq!(outcome, GoalNudgeOutcome::Skipped(GoalNudgeSkip::Busy));
    assert_eq!(goal_surface(&*session.lock().await), before);
    start.send(()).unwrap();

    let done = generation_ends(&app, &completed.agent_id, queued.run_generation).await;
    assert_eq!(done.status, BgAgentStatus::Completed, "{:?}", done.error);
    assert_eq!(done.result_summary.as_deref(), Some("answer 1"));
    assert_eq!(child.attempts.load(Ordering::SeqCst), 2);
    let resumed = child.resumed_with.lock().await;
    assert!(has_text(&resumed, "Now do the second half."));
    assert!(resumed
        .iter()
        .all(|message| event_source(message) != Some("chat.goal_monitor")));
}

#[serial(test_runner)]
#[tokio::test]
async fn goal_nudge_that_crosses_the_acceptance_does_not_apply() {
    use crate::chat::goal_monitor::BEFORE_GOAL_NUDGE_APPLY;
    let fixture = repo_fixture().await;
    let app = fixture.app.clone();
    let parent_id = "crossing-nudge-parent";
    install_parent(&fixture, parent_id).await;
    let child = install_gated_fake_child(FirstRun::Answers);
    child.finish_resumed.add_permits(1);
    let handle =
        crate::agents::spawn::spawn_background_agent(app.clone(), goal_request(parent_id, true))
            .await
            .unwrap();
    let agent_id = handle.agent_id.clone();
    let chat_id = handle.child_chat_id.clone();
    // The first run has released its lease but not reported its end yet.
    let session = bounded("first run released its lease", async {
        loop {
            if let Some(session) = app.chat.sessions.read().await.get(&chat_id).cloned() {
                if child.attempts.load(Ordering::SeqCst) == 1
                    && !session.lock().await.has_runner_lease()
                {
                    return session;
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    stall_for_goal_monitor(&mut *session.lock().await);
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let nudge = tokio::spawn(BEFORE_GOAL_NUDGE_APPLY.scope(
        (entered.clone(), release.clone()),
        dispatch_goal_nudge(app.clone(), session.clone(), GoalNudgeTrigger::Monitor),
    ));
    bounded("nudge passed its unlocked checks", entered.notified()).await;

    // The run reports its end and the parent continues the child.
    child.finish_first.add_permits(1);
    let completed = bounded("first run completed", await_completion(handle)).await;
    slot_released(&app, &chat_id).await;
    let completed = app.agents.get_any(&completed.agent_id).await.unwrap();
    let (queued, start) = accept_queued_run(&app, parent_id, &completed, "Carry on.", false)
        .await
        .unwrap();
    let before = goal_surface(&*session.lock().await);
    release.notify_one();
    let outcome = bounded("nudge finished", nudge).await.unwrap();
    assert_eq!(outcome, GoalNudgeOutcome::Skipped(GoalNudgeSkip::Busy));
    assert_eq!(goal_surface(&*session.lock().await), before);

    start.send(()).unwrap();
    let done = generation_ends(&app, &agent_id, queued.run_generation).await;
    assert_eq!(done.status, BgAgentStatus::Completed, "{:?}", done.error);
}

#[serial(test_runner)]
#[tokio::test]
async fn idle_cleanup_leaves_an_owned_child_session_alone() {
    let fixture = repo_fixture().await;
    let app = fixture.app.clone();
    let parent_id = "owned-turn-idle-parent";
    install_parent(&fixture, parent_id).await;
    let child = install_fake_child(FirstRun::Answers);
    let (completed, session) = stopped_child(&fixture, parent_id, false).await;
    let child_chat_id = completed.child_chat_id.clone().unwrap();
    crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;

    let (queued, start) = accept_queued_run(
        &app,
        parent_id,
        &completed,
        "Now do the second half.",
        false,
    )
    .await
    .unwrap();
    // The run waits for admission while the child's idle timeout runs out.
    idle_for_cleanup(&mut *session.lock().await);
    // The idle scheduler hands the cleanup its own reference.
    let evicted = crate::chat::session_runtime::cleanup_idle_session_for_test(
        app.clone(),
        &child_chat_id,
        session,
    )
    .await;
    assert!(!evicted, "an owned child is not idle");
    start.send(()).unwrap();

    let done = generation_ends(&app, &completed.agent_id, queued.run_generation).await;
    assert_eq!(done.status, BgAgentStatus::Completed, "{:?}", done.error);
    assert_eq!(child.attempts.load(Ordering::SeqCst), 2);
}

#[serial(test_runner)]
#[tokio::test]
async fn reconciled_recovery_runs_on_the_child_it_owns() {
    let fixture = repo_fixture().await;
    let app = fixture.app.clone();
    let parent_id = "owned-recovery-goal-parent";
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
    .await
    .unwrap();
    let before = goal_surface(&*session.lock().await);
    let outcome =
        dispatch_goal_nudge(app.clone(), session.clone(), GoalNudgeTrigger::Monitor).await;
    assert_eq!(outcome, GoalNudgeOutcome::Skipped(GoalNudgeSkip::Busy));
    assert_eq!(goal_surface(&*session.lock().await), before);
    start.send(()).unwrap();

    let done = generation_ends(&app, &failed.agent_id, queued.run_generation).await;
    assert_eq!(done.status, BgAgentStatus::Completed, "{:?}", done.error);
    let resumed = child.resumed_with.lock().await;
    assert_eq!(
        resumed
            .iter()
            .filter(|message| message.extra.contains_key("agent_recovery"))
            .count(),
        1,
        "the interrupted call is reconciled as unknown, not replayed"
    );
}

#[serial(test_runner)]
#[tokio::test]
async fn tool_job_result_in_flight_across_acceptance_is_kept_for_the_run() {
    let fixture = repo_fixture().await;
    let app = fixture.app.clone();
    let parent_id = "owned-turn-job-parent";
    install_parent(&fixture, parent_id).await;
    let child = install_gated_fake_child(FirstRun::LeavesAJobRunning);
    child.finish_first.add_permits(1024);
    let (completed, session) = stopped_child(&fixture, parent_id, false).await;
    let child_chat_id = completed.child_chat_id.clone().unwrap();
    assert!(has_text(
        &session.lock().await.messages,
        "Accepted background tool job"
    ));

    // The job the previous run left behind finishes, and the bridge sets out to
    // deliver its result to the idle child: it has chosen the open chat and is
    // stopped right before the lock that accepts the result.
    let (entered, release) = crate::chat::delivery::arm_accept_gate(&child_chat_id);
    crate::chat::tool_job_test_support::ensure_bridge(&app);
    child.job_release.notify_one();
    bounded(
        "the result is on its way to the idle child",
        entered.notified(),
    )
    .await;
    assert!(!session.lock().await.has_runner_lease());

    // The parent continues the child while the result is in flight.
    let (queued, start) =
        accept_queued_run(&app, parent_id, &completed, "Use the job result.", false)
            .await
            .unwrap();
    assert!(
        session.lock().await.has_runner_lease(),
        "acceptance owns the child"
    );
    release.notify_one();
    // The result's envelope is taken by the owned child. The fixture publishes
    // no catalog with the job's tool, so its landing stays withheld and the
    // envelope waits in the chat for a publication that can clear it.
    let envelope = bounded("the result reached the owned child", async {
        loop {
            let pending = session
                .lock()
                .await
                .pending_deliveries
                .iter()
                .find(|delivery| delivery.deferred_job.is_some())
                .cloned();
            if let Some(pending) = pending {
                return pending;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    let job_id = envelope.deferred_job.as_ref().unwrap().job_id.clone();
    start.send(()).unwrap();

    // The run starts from the child as it is: the crossing result refuses
    // nothing, and the start voids nothing (its call stays in the history).
    bounded("the resumed run started", async {
        while child.resumed_with.lock().await.is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    {
        let resumed = child.resumed_with.lock().await;
        assert!(has_text(&resumed, "Use the job result."));
        assert!(resumed
            .iter()
            .any(|message| message.message_id == "turn-job-call"));
    }
    {
        let live = session.lock().await;
        assert!(live.has_runner_lease());
        assert!(live
            .pending_deliveries
            .iter()
            .any(|pending| pending.id == envelope.id));
        assert!(!live
            .dropped_deliveries
            .iter()
            .any(|dropped| dropped.id == envelope.id));
    }
    assert!(
        crate::chat::tool_job_test_support::holds_terminal_result(&app, &child_chat_id, &job_id),
        "the job still holds the result for the envelope"
    );
    child.finish_resumed.add_permits(1);
    let done = generation_ends(&app, &completed.agent_id, queued.run_generation).await;
    assert_eq!(done.status, BgAgentStatus::Completed, "{:?}", done.error);
}

#[serial(test_runner)]
#[tokio::test]
async fn nested_child_completion_is_input_to_its_queued_parent() {
    // After the acceptance, and crossing it: the completion notice set out to
    // the idle child before the acceptance and is accepted after it.
    for crossing in [false, true] {
        let fixture = repo_fixture().await;
        let app = fixture.app.clone();
        let parent_id = "owned-turn-nested-parent";
        install_parent(&fixture, parent_id).await;
        let child = install_gated_fake_child(FirstRun::Answers);
        child.finish_resumed.add_permits(1024);
        let handle = crate::agents::spawn::spawn_background_agent(
            app.clone(),
            goal_request(parent_id, true),
        )
        .await
        .unwrap();
        let child_chat_id = handle.child_chat_id.clone();
        // The first run has saved its history and released its lease, but has not
        // reported its end yet.
        bounded("the child's first run reached its end", async {
            loop {
                let session = app.chat.sessions.read().await.get(&child_chat_id).cloned();
                if let Some(session) = session {
                    if child.attempts.load(Ordering::SeqCst) == 1
                        && !session.lock().await.has_runner_lease()
                    {
                        return;
                    }
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        // During that run the child launched an agent of its own, with a lane on
        // its goal, which outlives the run.
        let (grandchild, _, _) = app
            .agents
            .create(crate::agents::types::CreateAgentRequest {
                parent_chat_id: child_chat_id.clone(),
                parent_root_chat_id: Some(parent_id.into()),
                parent_tool_call_id: None,
                kind: BgAgentKind::Subagent,
                config_name: "test".into(),
                title: "grandchild".into(),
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
        let grandchild = app
            .agents
            .mark_running(&grandchild.agent_id, "grandchild-chat".into())
            .await
            .unwrap();
        crate::agents::push::mark_sub_goal_dispatched(&app, &grandchild).await;
        child.finish_first.add_permits(1);
        let completed = bounded("the child's first run completed", await_completion(handle)).await;
        assert_eq!(completed.status, BgAgentStatus::Completed);
        slot_released(&app, &child_chat_id).await;
        let completed = app.agents.get_any(&completed.agent_id).await.unwrap();
        let session = session_of(&app, &child_chat_id).await;
        let ledger_before = session.lock().await.goal_ledger.len();

        let finish_grandchild = || async {
            app.agents
                .mark_completed(
                    &grandchild.agent_id,
                    crate::agents::types::AgentCompletion {
                        result_summary: "grandchild done".into(),
                        edited_files: vec![],
                        diff_summary: None,
                        conflict_summary: None,
                        child_chat_id: Some("grandchild-chat".into()),
                        deliverable_status: None,
                        handoff: None,
                    },
                )
                .await
                .unwrap()
        };
        let (queued, start) = if crossing {
            // The grandchild finishes first: its report edits the idle parent's
            // goal lane, and its notice, which no runner queue takes yet, stops
            // right before the lock that accepts it.
            let finished = finish_grandchild().await;
            let (entered, release) = crate::chat::delivery::arm_accept_gate(&child_chat_id);
            let push = {
                let app = app.clone();
                tokio::spawn(async move {
                    crate::agents::push::push_completion_to_parent(app, &finished).await
                })
            };
            bounded("the completion notice is on its way", entered.notified()).await;
            let completed = app.agents.get_any(&completed.agent_id).await.unwrap();
            let accepted = accept_queued_run(
                &app,
                parent_id,
                &completed,
                "Collect the grandchild.",
                false,
            )
            .await
            .unwrap();
            release.notify_one();
            bounded("the completion was pushed", push)
                .await
                .unwrap()
                .unwrap();
            accepted
        } else {
            let accepted = accept_queued_run(
                &app,
                parent_id,
                &completed,
                "Collect the grandchild.",
                false,
            )
            .await
            .unwrap();
            // The grandchild finishes while its parent's run waits for admission:
            // its report edits the parent's goal lane and its notice goes to the
            // parent.
            let finished = finish_grandchild().await;
            bounded(
                "the grandchild's completion was pushed",
                crate::agents::push::push_completion_to_parent(app.clone(), &finished),
            )
            .await
            .unwrap();
            accepted
        };
        assert!(session.lock().await.goal_ledger.len() > ledger_before);
        // Either way the notice waits in the accepted run's durable queue.
        {
            let live = session.lock().await;
            assert!(
                !has_text(&live.messages, "grandchild done"),
                "crossing={crossing}"
            );
            assert!(live.pending_deliveries.is_empty(), "crossing={crossing}");
        }
        assert!(
            app.agents
                .pending_deliveries(&completed.agent_id)
                .await
                .iter()
                .any(|delivery| delivery.source == crate::agents::push::NOTICE_COMPLETION),
            "crossing={crossing}"
        );
        start.send(()).unwrap();

        let done = generation_ends(&app, &completed.agent_id, queued.run_generation).await;
        assert_eq!(done.status, BgAgentStatus::Completed, "{:?}", done.error);
        assert!(
            has_text(&child.resumed_with.lock().await, "grandchild done"),
            "the grandchild's completion reaches the parent's accepted run; crossing={crossing}"
        );
        app.agent_executions.shutdown().await;
    }
}

#[serial(test_runner)]
#[tokio::test]
async fn mail_and_chat_deliveries_after_acceptance_are_input_to_the_run() {
    for delayed_publication in [false, true] {
        let fixture = repo_fixture().await;
        let app = fixture.app.clone();
        let parent_id = "owned-turn-mail-parent";
        install_parent(&fixture, parent_id).await;
        let child = install_fake_child(FirstRun::DiesMidTool);
        let (failed, session) = stopped_child(&fixture, parent_id, false).await;
        let child_chat_id = failed.child_chat_id.clone().unwrap();
        let (queued, start) = accept_queued_run(
            &app,
            parent_id,
            &failed,
            "Inspect the interrupted rebase before continuing.",
            true,
        )
        .await
        .unwrap();
        let note = |text: &str| {
            PendingDelivery::new(
                vec![ChatMessage::new("user".into(), text.into())],
                PushMode::Append,
                "test",
                true,
            )
        };
        // Addressed to the chat: the delivery hub, which notices use, and the
        // command facade route it to the agent's durable queue.
        bounded(
            "hub delivery",
            crate::chat::delivery::deliver_to_chat(app.clone(), &child_chat_id, note("Hub note.")),
        )
        .await
        .unwrap();
        bounded(
            "facade delivery",
            app.chat.facade.push_command(
                &child_chat_id,
                refact_chat_api::ChatCommand::DeliverMessages {
                    delivery: note("Facade note."),
                },
            ),
        )
        .await
        .unwrap();
        // Queued there, it can be cancelled as usual before the run starts.
        let withdrawn = note("Withdrawn note.");
        let withdrawn_id = withdrawn.id.clone();
        bounded(
            "withdrawn delivery",
            crate::chat::delivery::deliver_to_chat(app.clone(), &child_chat_id, withdrawn),
        )
        .await
        .unwrap();
        bounded(
            "cancel the queued delivery",
            crate::chat::delivery::update_pending_delivery_in_chat(
                app.clone(),
                &child_chat_id,
                &withdrawn_id,
                None,
                true,
            ),
        )
        .await
        .unwrap();
        let queued_ids: Vec<_> = app
            .agents
            .pending_deliveries(&failed.agent_id)
            .await
            .into_iter()
            .map(|delivery| delivery.id)
            .collect();
        assert_eq!(
            queued_ids.len(),
            2,
            "durable in the agent's queue: {queued_ids:?}"
        );
        assert!(session.lock().await.pending_deliveries.is_empty());
        // Straight into the agent's queue, as the parent's agent_message does,
        // optionally with its mirror publication held back past the run start.
        let mail = {
            let (app, agent_id, delivery) =
                (app.clone(), failed.agent_id.clone(), note("Parent note."));
            async move { crate::agents::delivery::deliver_to_agent(app, &agent_id, delivery).await }
        };
        if delayed_publication {
            let entered = Arc::new(Notify::new());
            let release = Arc::new(Notify::new());
            let mail = tokio::spawn(
                crate::agents::delivery::BEFORE_RUNNER_QUEUE_PUBLICATION
                    .scope((entered.clone(), release.clone()), mail),
            );
            bounded("mail accepted before its publication", entered.notified()).await;
            start.send(()).unwrap();
            generation_reaches(&app, &failed.agent_id, queued.run_generation, |record| {
                record.status == BgAgentStatus::Running
            })
            .await;
            release.notify_one();
            bounded("mail published", mail).await.unwrap().unwrap();
        } else {
            bounded("mail delivery", mail).await.unwrap();
            start.send(()).unwrap();
        }

        let done = generation_ends(&app, &failed.agent_id, queued.run_generation).await;
        assert_eq!(
            done.status,
            BgAgentStatus::Completed,
            "delayed_publication={delayed_publication}: {:?}",
            done.error
        );
        let resumed = child.resumed_with.lock().await;
        for text in ["Hub note.", "Facade note.", "Parent note."] {
            assert_eq!(
                resumed
                    .iter()
                    .filter(|message| message.content.content_text_only() == text)
                    .count(),
                1,
                "{text} reaches the run once; delayed_publication={delayed_publication}"
            );
        }
        assert!(
            !has_text(&resumed, "Withdrawn note."),
            "delayed_publication={delayed_publication}"
        );
        drop(resumed);
        assert!(app
            .agents
            .pending_deliveries(&failed.agent_id)
            .await
            .is_empty());
        fixture.app.agent_executions.shutdown().await;
    }
}

#[serial(test_runner)]
#[tokio::test]
async fn http_deliver_messages_to_an_owned_child_is_refused_like_a_running_one() {
    let fixture = repo_fixture().await;
    let app = fixture.app.clone();
    let parent_id = "owned-turn-http-parent";
    install_parent(&fixture, parent_id).await;
    let child = install_fake_child(FirstRun::Answers);
    let (completed, session) = stopped_child(&fixture, parent_id, false).await;
    let child_chat_id = completed.child_chat_id.clone().unwrap();
    let (queued, start) = accept_queued_run(
        &app,
        parent_id,
        &completed,
        "Now do the second half.",
        false,
    )
    .await
    .unwrap();
    let body = serde_json::json!({
        "client_request_id": "http-note-1",
        "type": "deliver_messages",
        "delivery": PendingDelivery::new(
            vec![ChatMessage::new("user".into(), "HTTP note.".into())],
            PushMode::Append,
            "user",
            true,
        ),
    });
    let refused = bounded(
        "the chat command was answered",
        crate::chat::handle_v1_chat_command(
            axum::extract::State(app.clone()),
            axum::extract::Path(child_chat_id.clone()),
            axum::body::Bytes::from(serde_json::to_vec(&body).unwrap()),
        ),
    )
    .await
    .expect_err("the chat's command surface refuses an owned child");
    assert_eq!(refused.status_code, axum::http::StatusCode::CONFLICT);
    assert!(
        refused
            .message
            .contains("Background runner owns this conversation"),
        "{}",
        refused.message
    );
    // Refused outright: nothing was kept anywhere, in memory or on disk.
    assert!(app
        .agents
        .pending_deliveries(&completed.agent_id)
        .await
        .is_empty());
    {
        let live = session.lock().await;
        assert!(live.pending_deliveries.is_empty());
        assert!(!has_text(&live.messages, "HTTP note."));
    }
    start.send(()).unwrap();

    let done = generation_ends(&app, &completed.agent_id, queued.run_generation).await;
    assert_eq!(done.status, BgAgentStatus::Completed, "{:?}", done.error);
    assert!(!has_text(&child.resumed_with.lock().await, "HTTP note."));
}

#[serial(test_runner)]
#[tokio::test]
async fn idle_cleanup_fence_never_cancels_an_accepted_runs_jobs() {
    use crate::chat::session_runtime::IDLE_CLEANUP_BEFORE_FENCE;
    let fixture = repo_fixture().await;
    let app = fixture.app.clone();
    let parent_id = "owned-turn-fence-parent";
    install_parent(&fixture, parent_id).await;
    let child = install_fake_child(FirstRun::Answers);
    let (completed, session) = stopped_child(&fixture, parent_id, false).await;
    let child_chat_id = completed.child_chat_id.clone().unwrap();
    crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;
    idle_for_cleanup(&mut *session.lock().await);
    // A job the child started is still running in its scope.
    let cancel = Arc::new(AtomicBool::new(false));
    let job = app
        .runtime
        .tool_jobs
        .scopes
        .acquire(
            &[app.runtime.tool_jobs.chat_scope_key(&child_chat_id)],
            cancel.clone(),
        )
        .unwrap();

    // The idle cleanup decided the child is idle and is about to fence it.
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let cleanup = {
        let (app, chat_id) = (app.clone(), child_chat_id.clone());
        tokio::spawn(IDLE_CLEANUP_BEFORE_FENCE.scope(
            (entered.clone(), release.clone()),
            async move {
                crate::chat::session_runtime::cleanup_idle_session_for_test(app, &chat_id, session)
                    .await
            },
        ))
    };
    bounded("cleanup reached its fence", entered.notified()).await;
    // A continue issued now is refused up front: nothing is accepted that the
    // fence could then take its jobs from.
    let refused = accept_queued_run(&app, parent_id, &completed, "Too early.", false)
        .await
        .expect_err("a chat being fenced cannot be taken");
    assert!(refused.contains("busy"), "{refused}");
    assert_eq!(
        app.agents
            .get_any(&completed.agent_id)
            .await
            .unwrap()
            .change_seq,
        completed.change_seq,
        "a refused acceptance leaves the record as inspected"
    );
    release.notify_one();
    bounded("fence asked the idle chat's job to stop", async {
        while !cancel.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    drop(job);
    assert!(bounded("cleanup finished", cleanup).await.unwrap());

    // The retried continue takes the unloaded child from its saved trajectory,
    // and a cleanup now finds it owned and leaves it, and its jobs, alone.
    let (queued, start) = accept_queued_run(
        &app,
        parent_id,
        &completed,
        "Now do the second half.",
        false,
    )
    .await
    .unwrap();
    let session = session_of(&app, &child_chat_id).await;
    assert!(session.lock().await.has_runner_lease());
    let cancel = Arc::new(AtomicBool::new(false));
    let job = app
        .runtime
        .tool_jobs
        .scopes
        .acquire(
            &[app.runtime.tool_jobs.chat_scope_key(&child_chat_id)],
            cancel.clone(),
        )
        .unwrap();
    idle_for_cleanup(&mut *session.lock().await);
    let cleaned = bounded(
        "cleanup of an owned child",
        crate::chat::session_runtime::cleanup_idle_session_for_test(
            app.clone(),
            &child_chat_id,
            session,
        ),
    )
    .await;
    assert!(!cleaned);
    assert!(
        !cancel.load(Ordering::SeqCst),
        "an owned child's job is not fenced"
    );
    drop(job);
    start.send(()).unwrap();
    let done = generation_ends(&app, &completed.agent_id, queued.run_generation).await;
    assert_eq!(done.status, BgAgentStatus::Completed, "{:?}", done.error);
    assert_eq!(child.attempts.load(Ordering::SeqCst), 2);
}

#[serial(test_runner)]
#[tokio::test]
async fn a_goal_paused_after_acceptance_still_refuses_the_run() {
    let fixture = repo_fixture().await;
    let app = fixture.app.clone();
    let parent_id = "owned-turn-pause-parent";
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
    .await
    .unwrap();
    assert!(session.lock().await.goal_set_status(GoalStatus::Paused));
    start.send(()).unwrap();

    let done = generation_ends(&app, &failed.agent_id, queued.run_generation).await;
    assert_eq!(done.status, BgAgentStatus::Failed);
    let error = done.error.unwrap_or_default();
    assert!(error.contains("paused or stopped"), "{error}");
    assert_eq!(
        child.attempts.load(Ordering::SeqCst),
        1,
        "nothing was dispatched"
    );
    assert!(
        !session.lock().await.has_runner_lease(),
        "a refused run releases the child"
    );
}

#[serial(test_runner)]
#[tokio::test]
async fn a_second_continue_from_the_same_inspect_is_refused() {
    let fixture = repo_fixture().await;
    let app = fixture.app.clone();
    let parent_id = "owned-turn-cas-parent";
    install_parent(&fixture, parent_id).await;
    let child = install_fake_child(FirstRun::Answers);
    let (completed, session) = stopped_child(&fixture, parent_id, false).await;
    let (queued, start) = accept_queued_run(&app, parent_id, &completed, "First follow-up.", false)
        .await
        .unwrap();
    let moved = app.agents.get_any(&completed.agent_id).await.unwrap();
    let refused = accept_queued_run(&app, parent_id, &completed, "Second follow-up.", false)
        .await
        .expect_err("the record moved since that inspect");
    assert!(refused.contains("does not match"), "{refused}");
    let after = app.agents.get_any(&completed.agent_id).await.unwrap();
    assert_eq!(
        after.change_seq, moved.change_seq,
        "a refusal changes nothing"
    );
    assert_eq!(after.run_generation, queued.run_generation);
    assert!(
        session.lock().await.has_runner_lease(),
        "the accepted run keeps the child"
    );
    start.send(()).unwrap();

    let done = generation_ends(&app, &completed.agent_id, queued.run_generation).await;
    assert_eq!(done.status, BgAgentStatus::Completed, "{:?}", done.error);
    let resumed = child.resumed_with.lock().await;
    assert!(has_text(&resumed, "First follow-up."));
    assert!(!has_text(&resumed, "Second follow-up."));
}

#[serial(test_runner)]
#[tokio::test]
async fn cancelling_a_queued_run_frees_its_child_and_keeps_its_mail() {
    let fixture = repo_fixture().await;
    let app = fixture.app.clone();
    let parent_id = "owned-turn-cancel-parent";
    install_parent(&fixture, parent_id).await;
    let child = install_fake_child(FirstRun::Answers);
    let (completed, session) = stopped_child(&fixture, parent_id, false).await;
    let child_chat_id = completed.child_chat_id.clone().unwrap();
    let (queued, start) = accept_queued_run(&app, parent_id, &completed, "Cancelled turn.", false)
        .await
        .unwrap();
    let mail = PendingDelivery::new(
        vec![ChatMessage::new("user".into(), "Kept note.".into())],
        PushMode::Append,
        "test",
        true,
    );
    bounded(
        "mail to the queued run",
        crate::agents::delivery::deliver_to_agent(app.clone(), &completed.agent_id, mail),
    )
    .await
    .unwrap();
    bounded(
        "cancel the queued run",
        app.agents.cancel(
            parent_id,
            &completed.agent_id,
            Some("changed course".into()),
        ),
    )
    .await
    .unwrap();
    let cancelled = generation_ends(&app, &completed.agent_id, queued.run_generation).await;
    assert_eq!(cancelled.status, BgAgentStatus::Cancelled);
    slot_released(&app, &child_chat_id).await;
    drop(start);
    {
        let live = session.lock().await;
        assert!(
            !live.has_runner_lease(),
            "the cancelled run released the child"
        );
        assert!(
            !has_text(&live.messages, "Cancelled turn."),
            "it never started"
        );
    }

    let cancelled = app.agents.get_any(&completed.agent_id).await.unwrap();
    let (again, start) = accept_queued_run(&app, parent_id, &cancelled, "Second try.", false)
        .await
        .unwrap();
    start.send(()).unwrap();
    let done = generation_ends(&app, &completed.agent_id, again.run_generation).await;
    assert_eq!(done.status, BgAgentStatus::Completed, "{:?}", done.error);
    assert_eq!(
        child.attempts.load(Ordering::SeqCst),
        2,
        "the cancelled run never dispatched"
    );
    let resumed = child.resumed_with.lock().await;
    assert!(
        has_text(&resumed, "Kept note."),
        "mail to the cancelled run is kept for the next"
    );
    assert!(has_text(&resumed, "Second try."));
    assert!(!has_text(&resumed, "Cancelled turn."));
}

#[serial(test_runner)]
#[tokio::test]
async fn a_panic_before_the_run_starts_frees_the_child_and_settles_the_record() {
    let fixture = repo_fixture().await;
    let app = fixture.app.clone();
    let parent_id = "owned-turn-panic-parent";
    install_parent(&fixture, parent_id).await;
    let child = install_fake_child(FirstRun::Answers);
    let (completed, session) = stopped_child(&fixture, parent_id, false).await;
    let child_chat_id = completed.child_chat_id.clone().unwrap();
    let (queued, start) = accept_queued_run(&app, parent_id, &completed, "Never runs.", false)
        .await
        .unwrap();
    crate::agents::spawn::panic_before_resumed_start(&completed.agent_id);
    start.send(()).unwrap();

    let done = generation_ends(&app, &completed.agent_id, queued.run_generation).await;
    assert_eq!(done.status, BgAgentStatus::Failed);
    let error = done.error.unwrap_or_default();
    assert!(error.contains("panicked"), "{error}");
    slot_released(&app, &child_chat_id).await;
    bounded("the panicked run released the child", async {
        while session.lock().await.has_runner_lease() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert_eq!(
        child.attempts.load(Ordering::SeqCst),
        1,
        "nothing was dispatched"
    );
}

fn note(text: &str) -> PendingDelivery {
    PendingDelivery::new(
        vec![ChatMessage::new("user".into(), text.into())],
        PushMode::Append,
        "test",
        true,
    )
}

fn count_text(messages: &[ChatMessage], text: &str) -> usize {
    messages
        .iter()
        .filter(|message| message.content.content_text_only() == text)
        .count()
}

#[serial(test_runner)]
#[tokio::test]
async fn mail_between_acceptance_and_checkout_setup_is_input_to_the_run() {
    use crate::agents::spawn::AFTER_RESUME_ACCEPTANCE;
    let fixture = repo_fixture().await;
    let app = fixture.app.clone();
    let parent_id = "owned-turn-setup-parent";
    install_parent(&fixture, parent_id).await;
    let child = install_fake_child(FirstRun::Answers);
    let (completed, _session) = stopped_child(&fixture, parent_id, false).await;
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (start, accepted) = oneshot::channel();
    let resume = {
        let (app, agent_id) = (app.clone(), completed.agent_id.clone());
        let change_seq = completed.change_seq;
        tokio::spawn(AFTER_RESUME_ACCEPTANCE.scope(
            (entered.clone(), release.clone()),
            async move {
                crate::agents::spawn::resume_agent_inner(
                    app,
                    parent_id,
                    &agent_id,
                    None,
                    change_seq,
                    Some("Read the mail.".into()),
                    false,
                    accepted,
                )
                .await
            },
        ))
    };
    // The record is reopened and the child owned; the run has not begun its
    // checkout setup yet when the parent's mail changes the record.
    bounded("the resume was accepted", entered.notified()).await;
    let reopened = app.agents.get_any(&completed.agent_id).await.unwrap();
    bounded(
        "mail to the accepted run",
        crate::agents::delivery::deliver_to_agent(
            app.clone(),
            &completed.agent_id,
            note("Mail before the setup."),
        ),
    )
    .await
    .unwrap();
    assert_ne!(
        app.agents
            .get_any(&completed.agent_id)
            .await
            .unwrap()
            .change_seq,
        reopened.change_seq
    );
    release.notify_one();
    let queued = bounded("the resume returned", resume)
        .await
        .unwrap()
        .expect("mail recorded for the accepted run does not refuse its setup");
    start.send(()).unwrap();

    let done = generation_ends(&app, &completed.agent_id, queued.run_generation).await;
    assert_eq!(done.status, BgAgentStatus::Completed, "{:?}", done.error);
    let resumed = child.resumed_with.lock().await;
    assert_eq!(count_text(&resumed, "Mail before the setup."), 1);
    assert!(has_text(&resumed, "Read the mail."));
}

#[serial(test_runner)]
#[tokio::test]
async fn a_delivery_that_missed_the_runner_route_goes_to_the_accepted_runs_queue() {
    let fixture = repo_fixture().await;
    let app = fixture.app.clone();
    let parent_id = "owned-turn-route-parent";
    install_parent(&fixture, parent_id).await;
    let child = install_fake_child(FirstRun::Answers);
    let (completed, session) = stopped_child(&fixture, parent_id, false).await;
    let child_chat_id = completed.child_chat_id.clone().unwrap();
    // A notice to the idle child: no runner queue takes it, so it is on its way
    // to the chat itself, stopped right before the lock that accepts it.
    let (entered, release) = crate::chat::delivery::arm_accept_gate(&child_chat_id);
    let notice = note("Crossing notice.");
    let notice_id = notice.id.clone();
    let delivery = {
        let (app, chat_id) = (app.clone(), child_chat_id.clone());
        tokio::spawn(
            async move { crate::chat::delivery::deliver_to_chat(app, &chat_id, notice).await },
        )
    };
    bounded("the notice is on its way", entered.notified()).await;
    let (queued, start) = accept_queued_run(&app, parent_id, &completed, "Carry on.", false)
        .await
        .unwrap();
    release.notify_one();
    bounded("the notice was accepted", delivery)
        .await
        .unwrap()
        .unwrap();
    // It was handed to the accepted run's durable queue, not the owned history.
    assert!(app
        .agents
        .pending_deliveries(&completed.agent_id)
        .await
        .iter()
        .any(|pending| pending.id == notice_id));
    {
        let live = session.lock().await;
        assert!(!has_text(&live.messages, "Crossing notice."));
        assert!(live
            .pending_deliveries
            .iter()
            .all(|pending| pending.id != notice_id));
    }
    start.send(()).unwrap();

    let done = generation_ends(&app, &completed.agent_id, queued.run_generation).await;
    assert_eq!(done.status, BgAgentStatus::Completed, "{:?}", done.error);
    assert_eq!(
        count_text(&child.resumed_with.lock().await, "Crossing notice."),
        1
    );
}

#[serial(test_runner)]
#[tokio::test]
async fn an_external_trajectory_change_waits_while_the_child_is_owned() {
    let fixture = repo_fixture().await;
    let app = fixture.app.clone();
    let parent_id = "owned-turn-reload-parent";
    install_parent(&fixture, parent_id).await;
    let child = install_fake_child(FirstRun::Answers);
    let (completed, session) = stopped_child(&fixture, parent_id, false).await;
    let child_chat_id = completed.child_chat_id.clone().unwrap();
    crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;
    let (queued, start) = accept_queued_run(&app, parent_id, &completed, "Carry on.", false)
        .await
        .unwrap();
    let model = session.lock().await.thread.model.clone();
    // Another writer rewrites the child's saved trajectory: same chat, another
    // model and an extra message.
    let path = crate::chat::trajectories::find_trajectory_path(app.gcx.clone(), &child_chat_id)
        .await
        .expect("the child's trajectory is saved");
    let mut saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    saved["model"] = serde_json::json!("openai/gpt-4o-external");
    saved["messages"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({
            "message_id": "external-edit", "role": "user", "content": "External edit."
        }));
    std::fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
    bounded(
        "the watcher processed the change",
        crate::chat::trajectories::process_external_trajectory_update_for_test(
            app.gcx.clone(),
            &child_chat_id,
        ),
    )
    .await;
    {
        let live = session.lock().await;
        assert!(!has_text(&live.messages, "External edit."));
        assert_eq!(live.thread.model, model);
        assert!(
            live.external_reload_pending.is_some(),
            "the backing change is reported, not applied under the owner"
        );
    }
    start.send(()).unwrap();

    let done = generation_ends(&app, &completed.agent_id, queued.run_generation).await;
    assert_eq!(done.status, BgAgentStatus::Completed, "{:?}", done.error);
    assert!(!has_text(
        &child.resumed_with.lock().await,
        "External edit."
    ));
}

#[serial(test_runner)]
#[tokio::test]
async fn drained_mail_is_acknowledged_only_after_a_durable_save() {
    let fixture = repo_fixture().await;
    let app = fixture.app.clone();
    let parent_id = "owned-turn-ack-parent";
    install_parent(&fixture, parent_id).await;
    let child = install_gated_fake_child(FirstRun::Answers);
    child.finish_first.add_permits(1024);
    let (completed, _session) = stopped_child(&fixture, parent_id, false).await;
    let (queued, start) = accept_queued_run(&app, parent_id, &completed, "Second turn.", false)
        .await
        .unwrap();
    let mail = note("Kept until saved.");
    let mail_id = mail.id.clone();
    bounded(
        "mail to the accepted run",
        crate::agents::delivery::deliver_to_agent(app.clone(), &completed.agent_id, mail),
    )
    .await
    .unwrap();
    start.send(()).unwrap();
    // The run has started with the mail, and has saved nothing yet.
    bounded("the resumed run started", async {
        while child.resumed_with.lock().await.is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert_eq!(
        count_text(&child.resumed_with.lock().await, "Kept until saved."),
        1
    );
    assert!(
        app.agents
            .pending_deliveries(&completed.agent_id)
            .await
            .iter()
            .any(|pending| pending.id == mail_id),
        "not acknowledged before a durable save"
    );
    assert!(
        app.agents
            .update_pending_delivery(&completed.agent_id, &mail_id, None, true)
            .await
            .is_err(),
        "taken by the run, it can no longer be cancelled"
    );
    child.finish_resumed.add_permits(1);
    let done = generation_ends(&app, &completed.agent_id, queued.run_generation).await;
    assert_eq!(done.status, BgAgentStatus::Completed, "{:?}", done.error);

    // The next turn starts from the saved history: the mail is in it once.
    slot_released(&app, &completed.child_chat_id.clone().unwrap()).await;
    let done = app.agents.get_any(&completed.agent_id).await.unwrap();
    child.resumed_with.lock().await.clear();
    let (again, start) = accept_queued_run(&app, parent_id, &done, "Third turn.", false)
        .await
        .unwrap();
    start.send(()).unwrap();
    child.finish_resumed.add_permits(1);
    let done = generation_ends(&app, &completed.agent_id, again.run_generation).await;
    assert_eq!(done.status, BgAgentStatus::Completed, "{:?}", done.error);
    assert_eq!(
        count_text(&child.resumed_with.lock().await, "Kept until saved."),
        1
    );
}

#[serial(test_runner)]
#[tokio::test]
async fn a_delivery_queued_in_an_owned_child_can_be_cancelled_before_the_run_takes_it() {
    let fixture = repo_fixture().await;
    let app = fixture.app.clone();
    let parent_id = "owned-turn-cancel-local-parent";
    install_parent(&fixture, parent_id).await;
    let child = install_fake_child(FirstRun::Answers);
    let (completed, session) = stopped_child(&fixture, parent_id, false).await;
    let child_chat_id = completed.child_chat_id.clone().unwrap();
    let (queued, start) = accept_queued_run(&app, parent_id, &completed, "Carry on.", false)
        .await
        .unwrap();
    // An engine update to the owned chat itself waits in the chat's queue.
    let local = note("Local note.");
    let local_id = local.id.clone();
    assert_eq!(
        session.lock().await.enqueue_delivery(local).unwrap(),
        crate::chat::types::DeliveryOutcome::Queued
    );
    // It is cancelled where it waits, as any queued delivery is.
    bounded(
        "cancel the chat's queued delivery",
        crate::chat::delivery::update_pending_delivery_in_chat(
            app.clone(),
            &child_chat_id,
            &local_id,
            None,
            true,
        ),
    )
    .await
    .unwrap();
    assert!(session
        .lock()
        .await
        .pending_deliveries
        .iter()
        .all(|pending| pending.id != local_id));
    start.send(()).unwrap();

    let done = generation_ends(&app, &completed.agent_id, queued.run_generation).await;
    assert_eq!(done.status, BgAgentStatus::Completed, "{:?}", done.error);
    assert!(!has_text(&child.resumed_with.lock().await, "Local note."));
}

#[serial(test_runner)]
#[tokio::test]
async fn a_child_resumed_unloaded_after_a_restart_reports_the_jobs_the_restart_orphaned() {
    let fixture = repo_fixture().await;
    let app = fixture.app.clone();
    let parent_id = "orphan-reconcile-parent";
    install_parent(&fixture, parent_id).await;
    let child = install_fake_child(FirstRun::Answers);
    let (completed, session) = stopped_child(&fixture, parent_id, false).await;
    let child_chat_id = completed.child_chat_id.clone().unwrap();
    // The child's saved history ends with the receipt of a background job that
    // the engine before a restart accepted: this engine does not know the job.
    let (thread, mut messages) = {
        let live = session.lock().await;
        (live.thread.clone(), live.messages.clone())
    };
    messages.extend(crate::chat::tool_job_test_support::orphaned_job_messages(
        &child_chat_id,
        "shell",
        "orphaned-call",
        "orphaned-turn",
        "orphaned-job",
    ));
    // After the restart the child is not loaded.
    app.chat.sessions.write().await.remove(&child_chat_id);
    drop(session);
    save_trajectory_as(app.gcx.clone(), &thread, &messages).await;

    let (queued, start) = accept_queued_run(&app, parent_id, &completed, "Go on.", false)
        .await
        .unwrap();
    // Taking the unloaded child opened it from its saved trajectory, reconciled
    // as any open is: the orphaned job is reported to the run that owns it.
    let reopened = session_of(&app, &child_chat_id).await;
    assert!(reopened.lock().await.has_runner_lease());
    let reported = |pending: &PendingDelivery| {
        pending.source == crate::chat::tool_job_test_support::ORPHAN_NOTICE_SOURCE
    };
    let in_chat = reopened
        .lock()
        .await
        .pending_deliveries
        .iter()
        .any(reported);
    let in_queue = app
        .agents
        .pending_deliveries(&completed.agent_id)
        .await
        .iter()
        .any(reported);
    assert!(
        in_chat || in_queue,
        "the orphaned job was never reported to the resumed run"
    );
    start.send(()).unwrap();
    let done = generation_ends(&app, &completed.agent_id, queued.run_generation).await;
    assert_eq!(done.status, BgAgentStatus::Completed, "{:?}", done.error);
    assert_eq!(child.attempts.load(Ordering::SeqCst), 2);
}

/// The run that holds `chat` for `agent_id` (its lease, armed to hand the chat
/// back on release as a run's own is).
fn old_run_config(chat: &str, parent_id: &str, agent_id: &str) -> crate::subchat::SubchatConfig {
    let mut config = crate::subchat::test_support::minimal_config(chat, parent_id);
    config.background_agent_id = Some(agent_id.into());
    config.runner_lease_token = Some(format!("{chat}-old-run"));
    config.abort_flag = Some(Arc::new(AtomicBool::new(false)));
    config
}

#[serial(test_runner)]
#[tokio::test]
async fn a_continue_draining_the_queue_during_an_old_hand_back_leaves_the_chat_no_copy() {
    let fixture = repo_fixture().await;
    let app = fixture.app.clone();
    let parent_id = "old-hand-back-parent";
    install_parent(&fixture, parent_id).await;
    let child = install_fake_child(FirstRun::Answers);
    let (completed, session) = stopped_child(&fixture, parent_id, false).await;
    let chat = completed.child_chat_id.clone().unwrap();
    // The run that ended still holds its chat, and a message reached the chat's
    // own queue after the run's last import.
    let config = old_run_config(&chat, parent_id, &completed.agent_id);
    let guard = crate::subchat::test_support::claim_run_lease(&app, &session, &chat, &config)
        .await
        .unwrap();
    let late = note("Late for the old run.");
    let late_id = late.id.clone();
    session.lock().await.enqueue_delivery(late).unwrap();

    // The old run lets the chat go; its hand-back is held right after it put the
    // message in the agent's queue.
    let (entered, release) = crate::chat::test_gates::arm("hand_back", &chat);
    let releasing = tokio::spawn({
        let (app, chat, config) = (app.clone(), chat.clone(), config.clone());
        async move {
            crate::subchat::test_support::release_run_lease(&app, &chat, &config, guard).await;
        }
    });
    bounded("the old hand-back queued the message", entered.notified()).await;

    // A continue is accepted from a fresh inspect, and its run drains the queue.
    let inspected = app.agents.get_any(&completed.agent_id).await.unwrap();
    let (reads_chat, _) = crate::chat::test_gates::arm("resume_reads_chat", &chat);
    let continued = tokio::spawn({
        let app = app.clone();
        async move {
            let (queued, start) =
                accept_queued_run(&app, parent_id, &inspected, "Go on.", false).await?;
            start
                .send(())
                .map_err(|_| "the accepted run is gone".to_string())?;
            Ok::<_, String>(queued)
        }
    });
    // It gets as far as the old hand-back lets it: to the chat, which the
    // hand-back holds, or (were it not held) through a run draining the message.
    bounded("the continue reached the chat", async {
        tokio::select! {
            _ = reads_chat.notified() => {}
            _ = child.resumed.notified() => {}
        }
    })
    .await;
    release.notify_one();
    bounded("the old release ended", releasing).await.unwrap();
    let queued = bounded("the continue was accepted", continued)
        .await
        .unwrap()
        .unwrap();
    let done = generation_ends(&app, &completed.agent_id, queued.run_generation).await;
    assert_eq!(done.status, BgAgentStatus::Completed, "{:?}", done.error);

    // The run took the message exactly once, and the chat keeps no copy of it
    // that a cancellation could remove and report as cancelled.
    assert_eq!(
        count_text(&*child.resumed_with.lock().await, "Late for the old run."),
        1
    );
    assert!(
        !session_of(&app, &chat)
            .await
            .lock()
            .await
            .pending_deliveries
            .iter()
            .any(|pending| pending.id == late_id),
        "the chat kept a copy of a message the continued run took"
    );
}

#[serial(test_runner)]
#[tokio::test]
async fn a_refused_then_retried_unloaded_resume_still_reports_the_orphaned_jobs() {
    let fixture = repo_fixture().await;
    let app = fixture.app.clone();
    let parent_id = "orphan-retry-parent";
    install_parent(&fixture, parent_id).await;
    let child = install_fake_child(FirstRun::Answers);
    let (completed, session) = stopped_child(&fixture, parent_id, false).await;
    let chat = completed.child_chat_id.clone().unwrap();
    // Saved with the receipt of a job a restart orphaned, and not loaded.
    let (thread, mut messages) = {
        let live = session.lock().await;
        (live.thread.clone(), live.messages.clone())
    };
    messages.extend(crate::chat::tool_job_test_support::orphaned_job_messages(
        &chat,
        "shell",
        "orphaned-call",
        "orphaned-turn",
        "orphaned-job",
    ));
    app.chat.sessions.write().await.remove(&chat);
    drop(session);
    save_trajectory_as(app.gcx.clone(), &thread, &messages).await;

    // The first resume loads the chat, then the record changes before its CAS:
    // it is refused, and the chat stays loaded.
    let (entered, release) = crate::chat::test_gates::arm("resume_acceptance_loaded", &chat);
    let first = tokio::spawn({
        let (app, completed) = (app.clone(), completed.clone());
        async move { accept_queued_run(&app, parent_id, &completed, "Go on.", false).await }
    });
    bounded("the first resume loaded the chat", entered.notified()).await;
    app.agents
        .enqueue_agent_message(&completed.agent_id, note("A note that changes the record."))
        .await
        .unwrap();
    release.notify_one();
    assert!(bounded("the first resume ended", first)
        .await
        .unwrap()
        .is_err());
    assert!(app.chat.sessions.read().await.get(&chat).is_some());

    // Retried from a fresh inspect, the resume takes the loaded chat and reports
    // the orphaned job to its run all the same.
    let inspected = app.agents.get_any(&completed.agent_id).await.unwrap();
    let (queued, start) = accept_queued_run(&app, parent_id, &inspected, "Go on.", false)
        .await
        .unwrap();
    let reopened = session_of(&app, &chat).await;
    let reported = |pending: &PendingDelivery| {
        pending.source == crate::chat::tool_job_test_support::ORPHAN_NOTICE_SOURCE
    };
    let in_chat = reopened
        .lock()
        .await
        .pending_deliveries
        .iter()
        .any(reported);
    let in_queue = app
        .agents
        .pending_deliveries(&completed.agent_id)
        .await
        .iter()
        .any(reported);
    assert!(
        in_chat || in_queue,
        "the retried resume never reported the orphaned job"
    );
    start.send(()).unwrap();
    let done = generation_ends(&app, &completed.agent_id, queued.run_generation).await;
    assert_eq!(done.status, BgAgentStatus::Completed, "{:?}", done.error);
    assert_eq!(child.attempts.load(Ordering::SeqCst), 2);
}

#[serial(test_runner)]
#[tokio::test]
async fn a_cancellation_crossing_the_continue_of_an_unloaded_child_never_succeeds_for_what_its_run_took(
) {
    let fixture = repo_fixture().await;
    let app = fixture.app.clone();
    let parent_id = "cancel-vs-continue-parent";
    install_parent(&fixture, parent_id).await;
    let child = install_gated_fake_child(FirstRun::Answers);
    child.finish_first.add_permits(1024);
    let (completed, session) = stopped_child(&fixture, parent_id, false).await;
    let chat = completed.child_chat_id.clone().unwrap();
    // Follow-up input waits in the stopped agent's queue, and its chat is not loaded.
    let followup = note("Follow-up for the next run.");
    app.agents
        .enqueue_agent_message(&completed.agent_id, followup.clone())
        .await
        .unwrap();
    app.chat.sessions.write().await.remove(&chat);
    drop(session);

    // A cancellation from the chat looked at the agent (no run) and is held
    // before its storage transaction.
    let (entered, release) = refact_agents_core::registry::cancel_gate::arm(&followup.id);
    let cancel = tokio::spawn({
        let (app, chat, id) = (app.clone(), chat.clone(), followup.id.clone());
        async move {
            crate::chat::delivery::update_pending_delivery_in_chat(app, &chat, &id, None, true)
                .await
        }
    });
    bounded(
        "the cancellation reached its transaction",
        entered.notified(),
    )
    .await;
    // A continue loads the chat and reopens the record, and its run takes the follow-up.
    let inspected = app.agents.get_any(&completed.agent_id).await.unwrap();
    let (queued, start) = accept_queued_run(&app, parent_id, &inspected, "Go on.", false)
        .await
        .unwrap();
    start.send(()).unwrap();
    bounded("the continued run took its input", child.resumed.notified()).await;
    assert!(has_text(
        &*child.resumed_with.lock().await,
        "Follow-up for the next run."
    ));
    release.notify_one();
    let cancelled = bounded("the cancellation ended", cancel).await.unwrap();
    assert!(
        cancelled.is_err(),
        "the cancellation succeeded for a follow-up the continued run had taken"
    );
    child.finish_resumed.add_permits(1);
    let done = generation_ends(&app, &completed.agent_id, queued.run_generation).await;
    assert_eq!(done.status, BgAgentStatus::Completed, "{:?}", done.error);
}


/// A copy of follow-up input sent again without a wake, as a replay of it is.
fn quiet(text: &str) -> PendingDelivery {
    PendingDelivery::new(
        vec![ChatMessage::new("user".into(), text.into())],
        PushMode::Append,
        "test",
        false,
    )
}

/// Unloads the stopped child's chat as the idle cleanup does, once what it
/// holds is saved.
async fn unload(app: &AppState, chat: &str, session: Arc<Mutex<ChatSession>>) {
    crate::chat::trajectories::wait_live_writer_for_test(app, &session).await;
    idle_for_cleanup(&mut *session.lock().await);
    assert!(
        crate::chat::session_runtime::cleanup_idle_session_for_test(app.clone(), chat, session)
            .await,
        "the stopped child's chat was unloaded"
    );
}

#[serial(test_runner)]
#[tokio::test]
async fn a_cancellation_that_found_the_chat_unloaded_is_not_outrun_by_a_copy_in_its_reopened_chat(
) {
    let fixture = repo_fixture().await;
    let app = fixture.app.clone();
    let parent_id = "cancel-vs-reopen-parent";
    install_parent(&fixture, parent_id).await;
    let _child = install_fake_child(FirstRun::Answers);
    let (completed, session) = stopped_child(&fixture, parent_id, false).await;
    let chat = completed.child_chat_id.clone().unwrap();
    // Follow-up input waits in the stopped agent's queue, and its chat is not loaded.
    let followup = quiet("Cancelled follow-up.");
    app.agents
        .enqueue_agent_message(&completed.agent_id, followup.clone())
        .await
        .unwrap();
    unload(&app, &chat, session).await;

    // A cancellation from the chat found no session there and is held before
    // its registry transaction.
    let (entered, release) = refact_agents_core::registry::cancel_gate::arm(&followup.id);
    let cancel = tokio::spawn({
        let (app, chat, id) = (app.clone(), chat.clone(), followup.id.clone());
        async move {
            crate::chat::delivery::update_pending_delivery_in_chat(app, &chat, &id, None, true)
                .await
        }
    });
    bounded(
        "the cancellation reached its transaction",
        entered.notified(),
    )
    .await;

    // The chat is opened without continuing the run. While a turn's draft keeps
    // its append boundary closed, a quiet copy of the follow-up reaches it.
    assert_eq!(
        crate::chat::session_runtime::restore_session_if_trajectory_exists(
            app.clone(),
            &app.chat.sessions,
            &chat,
        )
        .await,
        crate::chat::session_runtime::SessionRestore::Open
    );
    let reopened = session_of(&app, &chat).await;
    reopened.lock().await.draft_message =
        Some(ChatMessage::new("assistant".into(), "Drafting.".into()));
    let (waits, _) = crate::chat::test_gates::arm("admission_waits_for_cancellation", &chat);
    let resend = tokio::spawn({
        let (app, chat, copy) = (app.clone(), chat.clone(), followup.clone());
        async move { crate::chat::delivery::deliver_to_chat(app, &chat, copy).await }
    });
    // The copy was admitted, or waits for the cancellation it would outrun.
    bounded("the copy was admitted or waits", async {
        while !resend.is_finished() {
            if tokio::time::timeout(Duration::from_millis(5), waits.notified())
                .await
                .is_ok()
            {
                break;
            }
        }
    })
    .await;
    release.notify_one();
    let cancelled = bounded("the cancellation ended", cancel).await.unwrap();
    let resent = bounded("the copy's delivery ended", resend).await.unwrap();

    // The turn ends: the chat's boundary opens and its queue drains.
    {
        let mut live = reopened.lock().await;
        live.draft_message = None;
        live.drain_pending_deliveries();
    }
    let live = reopened.lock().await;
    let held = has_text(&live.messages, "Cancelled follow-up.")
        || live
            .pending_deliveries
            .iter()
            .any(|pending| pending.id == followup.id);
    assert!(
        cancelled.is_err() || !held,
        "the cancellation succeeded, yet the reopened chat holds the follow-up (copy: {resent:?})"
    );
    // The cancellation looked first, and decided: the copy was refused.
    assert!(cancelled.is_ok(), "{cancelled:?}");
    assert!(
        matches!(resent, Ok(refact_chat_api::DeliveryOutcome::Duplicate)),
        "{resent:?}"
    );
    assert!(
        !app.agents
            .holds_delivery(&completed.agent_id, &followup.id)
            .await
    );
}

/// The stopped child's follow-up also reached its chat as a quiet copy, which
/// landed there; the chat is then left loaded, or unloaded once saved.
async fn a_follow_up_that_landed_in_the_chat_is_not_cancelled(unloaded: bool) {
    let fixture = repo_fixture().await;
    let app = fixture.app.clone();
    let parent_id = if unloaded {
        "landed-unloaded-cancel-parent"
    } else {
        "landed-loaded-cancel-parent"
    };
    install_parent(&fixture, parent_id).await;
    let _child = install_fake_child(FirstRun::Answers);
    let (completed, session) = stopped_child(&fixture, parent_id, false).await;
    let chat = completed.child_chat_id.clone().unwrap();
    let followup = quiet("Landed follow-up.");
    app.agents
        .enqueue_agent_message(&completed.agent_id, followup.clone())
        .await
        .unwrap();
    let landed = bounded(
        "the copy's delivery",
        crate::chat::delivery::deliver_to_chat(app.clone(), &chat, followup.clone()),
    )
    .await;
    assert!(
        matches!(landed, Ok(refact_chat_api::DeliveryOutcome::Delivered)),
        "{landed:?}"
    );
    assert!(has_text(&session.lock().await.messages, "Landed follow-up."));
    if unloaded {
        // The chat is saved as it stands, then unloaded.
        let (thread, messages) = {
            let live = session.lock().await;
            (live.thread.clone(), live.messages.clone())
        };
        app.chat.sessions.write().await.remove(&chat);
        drop(session);
        crate::chat::trajectories::save_trajectory_as_checked(app.gcx.clone(), &thread, &messages)
            .await
            .unwrap();
        let saved = crate::chat::trajectories::load_trajectory_for_chat(app.gcx.clone(), &chat)
            .await
            .expect("the chat was saved");
        assert!(has_text(&saved.messages, "Landed follow-up."));
    } else {
        drop(session);
    }

    let cancelled = bounded(
        "the cancellation",
        crate::chat::delivery::update_pending_delivery_in_chat(
            app.clone(),
            &chat,
            &followup.id,
            None,
            true,
        ),
    )
    .await;
    assert!(
        cancelled.is_err(),
        "a cancellation succeeded for a delivery that already landed in the chat (unloaded: {unloaded})"
    );
    // The refusal changed nothing.
    assert!(
        !app.agents
            .is_delivery_cancelled(&completed.agent_id, &followup.id)
            .await
    );
    assert!(
        app.agents
            .holds_delivery(&completed.agent_id, &followup.id)
            .await
    );
}

#[serial(test_runner)]
#[tokio::test]
async fn a_cancellation_refuses_a_follow_up_that_already_landed_in_the_loaded_chat() {
    a_follow_up_that_landed_in_the_chat_is_not_cancelled(false).await;
}

#[serial(test_runner)]
#[tokio::test]
async fn a_cancellation_refuses_a_follow_up_that_already_landed_in_the_saved_chat() {
    a_follow_up_that_landed_in_the_chat_is_not_cancelled(true).await;
}


#[serial(test_runner)]
#[tokio::test]
async fn a_cancellation_whose_chat_was_replaced_before_it_took_the_lock_looks_again() {
    let fixture = repo_fixture().await;
    let app = fixture.app.clone();
    let parent_id = "cancel-vs-replaced-parent";
    install_parent(&fixture, parent_id).await;
    let _child = install_fake_child(FirstRun::Answers);
    let (completed, session) = stopped_child(&fixture, parent_id, false).await;
    let chat = completed.child_chat_id.clone().unwrap();
    let followup = quiet("Replaced follow-up.");
    app.agents
        .enqueue_agent_message(&completed.agent_id, followup.clone())
        .await
        .unwrap();

    // A cancellation found the chat's session and waits for its lock.
    let mut found = session.lock().await;
    let (waiting, _) = crate::chat::test_gates::arm("delivery_update_waits", &chat);
    let cancel = tokio::spawn({
        let (app, chat, id) = (app.clone(), chat.clone(), followup.id.clone());
        async move {
            crate::chat::delivery::update_pending_delivery_in_chat(app, &chat, &id, None, true)
                .await
        }
    });
    bounded("the cancellation waits for the chat", waiting.notified()).await;
    // Meanwhile that session closes, and the chat reopens as one that still
    // queues a copy of the follow-up (as a restore of a saved queue would).
    found.close_event_channel();
    let mut replacement = ChatSession::new(chat.clone());
    replacement.draft_message = Some(ChatMessage::new("assistant".into(), "Drafting.".into()));
    assert_eq!(
        replacement.enqueue_delivery(followup.clone()).unwrap(),
        crate::chat::types::DeliveryOutcome::Queued
    );
    let replacement = Arc::new(Mutex::new(replacement));
    app.chat
        .sessions
        .write()
        .await
        .insert(chat.clone(), replacement.clone());
    drop(found);
    let cancelled = bounded("the cancellation ended", cancel).await.unwrap();

    // The reopened chat's turn ends and its queue drains.
    {
        let mut live = replacement.lock().await;
        live.draft_message = None;
        live.drain_pending_deliveries();
    }
    let live = replacement.lock().await;
    let held = has_text(&live.messages, "Replaced follow-up.")
        || live
            .pending_deliveries
            .iter()
            .any(|pending| pending.id == followup.id);
    assert!(
        cancelled.is_err() || !held,
        "the cancellation succeeded, yet the chat's current session holds the follow-up"
    );
    assert!(cancelled.is_ok(), "{cancelled:?}");
}


#[serial(test_runner)]
#[tokio::test]
async fn a_delivery_only_the_saved_chat_still_lists_is_cancelled_and_never_delivered_on_reopen() {
    let fixture = repo_fixture().await;
    let app = fixture.app.clone();
    let parent_id = "saved-queue-cancel-parent";
    install_parent(&fixture, parent_id).await;
    let _child = install_fake_child(FirstRun::Answers);
    let (completed, session) = stopped_child(&fixture, parent_id, false).await;
    let chat = completed.child_chat_id.clone().unwrap();
    // A quiet delivery waits in the chat's own queue behind a turn's draft; the
    // agent holds no copy of it.
    let queued = quiet("Saved-queue delivery.");
    session.lock().await.draft_message =
        Some(ChatMessage::new("assistant".into(), "Drafting.".into()));
    let outcome = bounded(
        "the delivery",
        crate::chat::delivery::deliver_to_chat(app.clone(), &chat, queued.clone()),
    )
    .await;
    assert!(
        matches!(outcome, Ok(refact_chat_api::DeliveryOutcome::Queued)),
        "{outcome:?}"
    );
    assert!(!app.agents.holds_delivery(&completed.agent_id, &queued.id).await);
    // The chat is saved with it queued, then unloaded: the saved queue is its only copy.
    let snapshot = {
        let live = session.lock().await;
        crate::chat::trajectories::trajectory_snapshot_from_session(&live)
    };
    crate::chat::trajectories::save_trajectory_snapshot(app.gcx.clone(), snapshot)
        .await
        .unwrap();
    app.chat.sessions.write().await.remove(&chat);
    drop(session);
    let saved = crate::chat::trajectories::load_trajectory_for_chat(app.gcx.clone(), &chat)
        .await
        .expect("the chat was saved");
    assert!(saved
        .pending_deliveries
        .iter()
        .any(|pending| pending.id == queued.id));

    // No open delivers what the saved queue lists, so the cancellation stands,
    // and tombstones it.
    let cancelled = bounded(
        "the cancellation",
        crate::chat::delivery::update_pending_delivery_in_chat(
            app.clone(),
            &chat,
            &queued.id,
            None,
            true,
        ),
    )
    .await;
    assert!(cancelled.is_ok(), "{cancelled:?}");
    assert!(
        app.agents
            .is_delivery_cancelled(&completed.agent_id, &queued.id)
            .await
    );

    // Reopened, the chat neither queues nor lands it, and a replay of it is refused.
    assert_eq!(
        crate::chat::session_runtime::restore_session_if_trajectory_exists(
            app.clone(),
            &app.chat.sessions,
            &chat,
        )
        .await,
        crate::chat::session_runtime::SessionRestore::Open
    );
    let reopened = session_of(&app, &chat).await;
    let replayed = bounded(
        "the replay",
        crate::chat::delivery::deliver_to_chat(app.clone(), &chat, queued.clone()),
    )
    .await;
    assert!(
        matches!(replayed, Ok(refact_chat_api::DeliveryOutcome::Duplicate) | Err(_)),
        "{replayed:?}"
    );
    let mut live = reopened.lock().await;
    live.drain_pending_deliveries();
    assert!(!has_text(&live.messages, "Saved-queue delivery."));
    assert!(!live
        .pending_deliveries
        .iter()
        .any(|pending| pending.id == queued.id));
}
