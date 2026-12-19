//! Focused behavioral tests of thread runs: protocol, frozen context, run
//! orchestration over a scripted backend, approvals, identity and leases.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use futures::future::BoxFuture;
use futures::FutureExt;

use crate::app_state::AppState;
use crate::call_validation::{ChatMessage, ChatToolCall, ChatToolFunction};
use crate::chat::collaboration::store::{execute, Ctx, Db, FrozenFacts, Post, Roster};
use crate::chat::collaboration::types::{
    Actor, Anchor, Approval, InboxItem, Reply, Run, Snapshot, Thread, MODE_CONSENSUS,
    MODE_DISCUSSION, MODE_INDEPENDENT, RUN_RUNNING, RUN_WAITING,
};
use crate::chat::types::ThreadParams;

use super::drive::{self, End, Plan, Seat};
use super::protocol::{self, Contribution, Stance};
use super::registry::{self, ApprovalChange, Backend, RunChange, RunControl, TurnOutcome, TurnRequest};

// ---------------------------------------------------------------- helpers

#[derive(Default)]
struct Script {
    turns: StdMutex<HashMap<usize, VecDeque<(u64, TurnOutcome)>>>,
    blocking: StdMutex<Vec<usize>>,
    requests: StdMutex<Vec<TurnRequest>>,
    outcomes: StdMutex<Vec<(usize, TurnOutcome)>>,
    commits: StdMutex<Vec<RunChange>>,
    terminal: AtomicBool,
    revoked: AtomicBool,
    status: StdMutex<Option<String>>,
    control: RunControl,
}

#[derive(Clone)]
struct Fake(Arc<Script>);

impl Fake {
    fn new(control: &RunControl) -> Self {
        Fake(Arc::new(Script {
            control: control.clone(),
            status: StdMutex::new(Some(RUN_RUNNING.into())),
            ..Default::default()
        }))
    }

    fn turn(&self, participant: usize, delay_ms: u64, outcome: TurnOutcome) -> &Self {
        self.0
            .turns
            .lock()
            .unwrap()
            .entry(participant)
            .or_default()
            .push_back((delay_ms, outcome));
        self
    }

    fn answer(&self, participant: usize, delay_ms: u64, text: &str) -> &Self {
        self.turn(participant, delay_ms, TurnOutcome::Answer(text.to_string()))
    }

    fn block(&self, participant: usize) {
        self.0.blocking.lock().unwrap().push(participant);
    }

    fn commits(&self) -> Vec<RunChange> {
        self.0.commits.lock().unwrap().clone()
    }

    fn replies(&self) -> Vec<Reply> {
        self.commits()
            .into_iter()
            .filter_map(|change| change.reply)
            .collect()
    }

    fn requests(&self) -> Vec<TurnRequest> {
        self.0.requests.lock().unwrap().clone()
    }
}

impl Backend for Fake {
    fn contribute(&self, request: TurnRequest) -> BoxFuture<'static, TurnOutcome> {
        let script = self.0.clone();
        async move {
            let participant = request.participant;
            script.requests.lock().unwrap().push(request);
            let blocking = script.blocking.lock().unwrap().contains(&participant);
            let outcome = if blocking {
                script.control.token.cancelled().await;
                TurnOutcome::Aborted
            } else {
                let next = script
                    .turns
                    .lock()
                    .unwrap()
                    .get_mut(&participant)
                    .and_then(VecDeque::pop_front);
                match next {
                    Some((delay, outcome)) => {
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                        if script.control.aborted() {
                            TurnOutcome::Aborted
                        } else {
                            outcome
                        }
                    }
                    None => TurnOutcome::Failed(format!("script exhausted for p{participant}")),
                }
            };
            script
                .outcomes
                .lock()
                .unwrap()
                .push((participant, outcome.clone()));
            outcome
        }
        .boxed()
    }

    fn commit(&self, change: RunChange) -> BoxFuture<'static, Result<(), String>> {
        let script = self.0.clone();
        async move {
            if script.terminal.load(Ordering::SeqCst) {
                return Err(registry::TERMINAL_CONFLICT.to_string());
            }
            script.commits.lock().unwrap().push(change);
            Ok(())
        }
        .boxed()
    }

    fn requester_allowed(&self) -> BoxFuture<'static, Result<bool, String>> {
        let revoked = self.0.revoked.load(Ordering::SeqCst);
        async move { Ok(!revoked) }.boxed()
    }

    fn status(&self) -> BoxFuture<'static, Result<Option<String>, String>> {
        let status = self.0.status.lock().unwrap().clone();
        async move { Ok(status) }.boxed()
    }
}

fn plan(run_id: &str, mode: &str, cap: u32, participants: usize) -> Arc<Plan> {
    Arc::new(Plan {
        app_key: 0,
        run_id: run_id.to_string(),
        mode: mode.to_string(),
        turn_cap: cap,
        seats: (0..participants)
            .map(|i| Seat {
                actor: drive::participant_actor(run_id, i, &format!("vendor/model-{i}")),
                model: format!("vendor/model-{i}"),
                base: vec![ChatMessage::new("user".into(), "question".into())],
            })
            .collect(),
    })
}

async fn drive_with(plan: Arc<Plan>, fake: &Fake, control: &RunControl) -> End {
    let run = drive::drive(plan, Arc::new(fake.clone()), control.clone());
    tokio::time::timeout(Duration::from_secs(20), run)
        .await
        .expect("the run must finish")
}

fn unique(prefix: &str) -> String {
    format!("{prefix}{}", uuid::Uuid::new_v4().simple())
}

async fn test_app() -> (tempfile::TempDir, AppState) {
    let dir = tempfile::tempdir().unwrap();
    let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
        dir.path().join("cache"),
        dir.path().join("config"),
    )
    .await;
    let app = AppState::from_gcx(gcx).await;
    (dir, app)
}

fn slots(run_id: &str, models: &[&str]) -> Vec<registry::Slot> {
    models
        .iter()
        .enumerate()
        .map(|(i, model)| registry::Slot {
            actor: drive::participant_actor(run_id, i, model),
            status: "running".into(),
            ..Default::default()
        })
        .collect()
}

fn register(
    app: &AppState,
    run_id: &str,
    chat_id: &str,
    backend: Arc<dyn Backend>,
    control: &RunControl,
    models: &[&str],
    main: ThreadParams,
) {
    let entry = registry::Entry {
        app_key: registry::app_key(app),
        chat_id: chat_id.to_string(),
        run_id: run_id.to_string(),
        requester_id: "alice".into(),
        control: control.clone(),
        backend,
        main_thread: Some(Arc::new(main)),
        slots: slots(run_id, models),
        approval_gate: Default::default(),
        pending: None,
        handle: None,
        cleanups: Vec::new(),
        _lease: None,
        shutdown: false,
        warnings: Vec::new(),
    };
    registry::with(|r| {
        r.runs.insert(run_id.to_string(), entry);
    });
}

fn map_fork(fork: &str, run_id: &str, participant: usize) {
    registry::with(|r| {
        r.forks
            .insert(fork.to_string(), (run_id.to_string(), participant));
    });
}

fn unregister(run_id: &str) {
    let removed = registry::with(|r| r.remove(run_id));
    drop(removed);
}

fn call(name: &str, args: &str) -> ChatToolCall {
    ChatToolCall {
        id: unique("call_"),
        index: None,
        function: ChatToolFunction {
            arguments: args.to_string(),
            name: name.to_string(),
        },
        tool_type: "function".into(),
        extra_content: None,
        started_at_ms: None,
        completed_at_ms: None,
    }
}

async fn until<F: Fn() -> bool>(what: &str, f: F) {
    for _ in 0..500 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {what}");
}

fn approval_set(fake: &Fake) -> Option<Approval> {
    fake.commits()
        .into_iter()
        .find_map(|change| match change.approval {
            ApprovalChange::Set(approval) => Some(approval),
            _ => None,
        })
}

fn run_with(run_id: &str, approval: Option<Approval>) -> Run {
    Run {
        id: run_id.to_string(),
        status: RUN_WAITING.into(),
        requester_id: "alice".into(),
        approval,
        ..Default::default()
    }
}

fn message(role: &str, id: &str, text: &str) -> ChatMessage {
    let mut message = ChatMessage::new(role.into(), text.into());
    message.message_id = id.to_string();
    message
}

// ---------------------------------------------------------------- protocol

#[test]
fn stance_parsing_reads_only_the_final_line() {
    assert_eq!(
        protocol::parse_stance("x\nSTANCE: PROPOSE"),
        Stance::Propose
    );
    assert_eq!(
        protocol::parse_stance("x\n**STANCE: AGREE C12**\n"),
        Stance::Agree(12)
    );
    assert_eq!(
        protocol::parse_stance("x\nstance: agree [C3]"),
        Stance::Agree(3)
    );
    assert_eq!(
        protocol::parse_stance("x\nSTANCE: OBJECT C2: the test is flaky"),
        Stance::Object(Some(2), "the test is flaky".into())
    );
    assert_eq!(protocol::parse_stance("x\nSTANCE: DONE"), Stance::Done);
    // A stance that is not the last line, a malformed label or no stance is CONTINUE.
    assert_eq!(
        protocol::parse_stance("STANCE: PROPOSE\nmore text"),
        Stance::Continue
    );
    assert_eq!(
        protocol::parse_stance("x\nSTANCE: AGREE with everyone"),
        Stance::Continue
    );
    assert_eq!(protocol::parse_stance(""), Stance::Continue);
}

fn c(label: usize, participant: usize, stance: Stance) -> Contribution {
    Contribution {
        label,
        participant,
        stance,
    }
}

#[test]
fn agreement_requires_every_latest_stance_on_the_same_seen_proposal() {
    let earlier = vec![c(1, 0, Stance::Propose)];
    // Blind (nothing seen yet) or future labels are not agreement.
    assert_eq!(
        protocol::admit(Stance::Agree(1), 0, &earlier),
        Stance::Continue
    );
    assert_eq!(
        protocol::admit(Stance::Agree(2), 1, &earlier),
        Stance::Continue
    );
    // Agreeing with a contribution that was not a proposal is not agreement.
    let comment = vec![c(1, 0, Stance::Continue)];
    assert_eq!(
        protocol::admit(Stance::Agree(1), 1, &comment),
        Stance::Continue
    );
    assert_eq!(
        protocol::admit(Stance::Agree(1), 1, &earlier),
        Stance::Agree(1)
    );

    let agreed = vec![c(1, 0, Stance::Propose), c(2, 1, Stance::Agree(1))];
    assert_eq!(protocol::agreement(&agreed, 2), Some(1));
    // The proposer moving on withdraws the proposal.
    let mut moved = agreed.clone();
    moved.push(c(3, 0, Stance::Continue));
    assert_eq!(protocol::agreement(&moved, 2), None);
    // Contradictory agreements are not agreement.

    let crossed = vec![
        c(1, 0, Stance::Propose),
        c(2, 1, Stance::Propose),
        c(3, 0, Stance::Agree(2)),
        c(4, 1, Stance::Agree(1)),
    ];
    assert_eq!(protocol::agreement(&crossed, 2), None);
    // Someone who has not contributed has not agreed; one participant never agrees.
    assert_eq!(protocol::agreement(&agreed, 3), None);
    assert_eq!(protocol::agreement(&[c(1, 0, Stance::Propose)], 1), None);
    assert!(protocol::all_done(
        &[c(1, 0, Stance::Done), c(2, 1, Stance::Done)],
        2
    ));
    assert!(!protocol::all_done(&[c(1, 0, Stance::Done)], 2));
}

#[test]
fn fork_ids_have_a_reserved_shape() {
    assert!(super::is_fork("collab-run1-p0-t1"));
    assert!(super::is_fork("collab-a-b-p12-t3"));
    assert!(!super::is_fork("collab-run1-p0"));
    assert!(!super::is_fork("collab--p0-t1"));
    assert!(!super::is_fork("collab-run1-px-t1"));
    assert!(!super::is_fork("chat-1"));
    assert_eq!(drive::fork_chat_id("r/1", 2, 3), "collab-r-1-p2-t3");
    assert!(super::is_fork(&drive::fork_chat_id("4f3c-uuid", 0, 1)));
}

#[test]
fn run_changes_resume_only_from_waiting_and_clear_only_their_approval() {
    let approval = Approval {
        id: "a1".into(),
        owner_id: "bob".into(),
        ..Default::default()
    };
    let mut run = run_with("r", Some(approval));
    let other = RunChange {
        resume: true,
        approval: ApprovalChange::ClearIf("other".into()),
        ..Default::default()
    };
    other.apply(&mut run);
    // A stale cleanup neither clears nor resumes past an approval still pending.
    assert_eq!(run.status, RUN_WAITING);
    assert_eq!(run.approval.as_ref().unwrap().owner_id, "bob");
    let mine = RunChange {
        resume: true,
        approval: ApprovalChange::ClearIf("a1".into()),
        ..Default::default()
    };
    mine.apply(&mut run);
    assert!(run.approval.is_none());
    assert_eq!(run.status, RUN_RUNNING);
    for (turns, expected) in [(3, 3), (2, 3), (4, 4)] {
        let late = RunChange {
            turns: Some(turns),
            ..Default::default()
        };
        late.apply(&mut run);
        assert_eq!(run.turns, expected, "the turn count never goes back");
    }
    run.status = "cancelled".into();
    let resume = RunChange {
        resume: true,
        ..Default::default()
    };
    resume.apply(&mut run);
    assert_eq!(run.status, "cancelled");
}

// ---------------------------------------------------------------- context

fn tool_call_message(id: &str, call_id: &str) -> ChatMessage {
    let mut message = message("assistant", id, "");
    let mut tool = call("cat", "{}");
    tool.id = call_id.to_string();
    message.tool_calls = Some(vec![tool]);
    message
}

fn tool_result(id: &str, call_id: &str) -> ChatMessage {
    let mut message = message("tool", id, "file contents");
    message.tool_call_id = call_id.to_string();
    message
}

#[test]
fn projected_history_cuts_an_unfinished_batch_and_never_hands_over_control_state() {
    let messages = vec![
        message("system", "s", "MAIN SYSTEM PROMPT"),
        message("user", "u1", "first question"),
        tool_call_message("a1", "call_1"),
        tool_result("t1", "call_1"),
        message("plan", "p1", "step one; step two"),
        message("user", "u2", "second question"),
        tool_call_message("a2", "call_2"),
    ];
    let frozen = super::Frozen::for_test("main", messages, ThreadParams::default());
    let (history, notes) = super::context::project_history(&frozen, "vendor/model").unwrap();
    let ids: Vec<&str> = history.iter().map(|m| m.message_id.as_str()).collect();
    assert_eq!(ids, ["u1", "a1", "t1", "p1", "u2"]);
    assert!(history
        .iter()
        .all(|m| m.role != "system" && m.role != "plan"));
    let plan = history.iter().find(|m| m.message_id == "p1").unwrap();
    assert_eq!(plan.role, "context_file");
    let text = plan.content.content_text_only();
    assert!(
        text.contains("not this thread run's control state"),
        "{text}"
    );
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains("unfinished tool batch"), "{notes:?}");
}

/// A Buddy pulse attachment exactly as the engine stores it.
fn pulse_attachment() -> ChatMessage {
    ChatMessage {
        message_id: "pulse".into(),
        role: "context_file".into(),
        content: crate::call_validation::ChatContent::ContextFiles(Vec::new()),
        tool_call_id: "buddy_project_memory_pulse".into(),
        ..Default::default()
    }
}

/// A persisted main chat: system, runtime context, memory pulse, user, event,
/// skill update, assistant. Engine control rows carry marker ids in
/// `tool_call_id` without being tool results.
fn persisted_main_chat() -> Vec<ChatMessage> {
    let mut runtime = message(
        "cd_instruction",
        "rc",
        "MAIN RUNTIME CONTEXT: save artifacts under /main/artifacts",
    );
    runtime.tool_call_id = "refact_runtime_context".into();
    let mut skills = message("cd_instruction", "sk", "MAIN SKILL UPDATE");
    skills.tool_call_id = refact_chat_api::skill_notice::MARKER.into();
    vec![
        message("system", "s", "MAIN SYSTEM PROMPT"),
        runtime,
        pulse_attachment(),
        message("user", "u1", "Which checkpoint?"),
        message("event", "e1", "Training restarted."),
        skills,
        message("assistant", "a1", "fern-27 from 16:50."),
    ]
}

fn project(messages: Vec<ChatMessage>) -> Result<(Vec<ChatMessage>, Vec<String>), String> {
    let frozen = super::Frozen::for_test("main", messages, ThreadParams::default());
    super::context::project_history(&frozen, "vendor/model")
}

fn ids(history: &[ChatMessage]) -> Vec<&str> {
    history.iter().map(|m| m.message_id.as_str()).collect()
}

#[test]
fn a_persisted_main_chat_projects_without_its_engine_control_rows() {
    let (history, notes) = project(persisted_main_chat()).unwrap();
    assert_eq!(ids(&history), ["pulse", "u1", "e1", "a1"]);
    assert!(notes.is_empty(), "{notes:?}");
    assert!(history
        .iter()
        .all(|m| m.role != "cd_instruction" && m.role != "system"));
    let sent = serde_json::to_string(&history).unwrap();
    for main_only in [
        "MAIN RUNTIME CONTEXT",
        "/main/artifacts",
        "MAIN SKILL UPDATE",
        "MAIN SYSTEM PROMPT",
    ] {
        assert!(!sent.contains(main_only), "{main_only} reached the fork");
    }
}

#[test]
fn genuine_orphan_results_are_refused_even_under_a_marker_id() {
    for call_id in [
        "refact_runtime_context",
        refact_chat_api::skill_notice::MARKER,
        "buddy_project_memory_pulse",
        "call_missing",
    ] {
        let mut messages = persisted_main_chat();
        messages.insert(4, tool_result("orphan", call_id));
        let error = project(messages).unwrap_err();
        assert!(
            error.contains("unmatched tool result"),
            "{call_id}: {error}"
        );
    }
    // A marker-named context row that is not the engine's attachment is a result.
    let mut fake = message("context_file", "fake", "not an attachment");
    fake.tool_call_id = "buddy_project_memory_pulse".into();
    let mut messages = persisted_main_chat();
    messages.insert(4, fake);
    assert!(project(messages).is_err());
}

#[test]
fn complete_tool_groups_survive_engine_notices_and_an_unfinished_batch_is_cut_visibly() {
    let mut messages = persisted_main_chat();
    messages.extend([
        tool_call_message("a2", "call_2"),
        message("cd_instruction", "n1", "deferred notice"),
        tool_result("t2", "call_2"),
        message("user", "u2", "next"),
    ]);
    let (history, notes) = project(messages.clone()).unwrap();
    assert_eq!(ids(&history), ["pulse", "u1", "e1", "a1", "a2", "t2", "u2"]);
    assert!(notes.is_empty(), "{notes:?}");
    messages.push(tool_call_message("a3", "call_3"));
    let (history, notes) = project(messages).unwrap();
    assert_eq!(ids(&history).last(), Some(&"u2"));
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains("unfinished tool batch"), "{notes:?}");
}

fn reply(id: &str, name: &str, body: &str) -> Reply {
    Reply {
        id: id.into(),
        author: Actor::user(name, name),
        body: body.into(),
        created_at_ms: 1_700_000_000_000,
        ..Default::default()
    }
}

#[test]
fn brief_carries_the_whole_thread_through_the_question_and_only_an_anchor_reference() {
    let history = vec![
        message("user", "m1", "SECRET-ANCHOR-TEXT that must not be copied"),
        message("assistant", "m2", "answer"),
    ];
    let long = "x".repeat(70_000);
    let anchor = Anchor {
        kind: "code_range".into(),
        resource: "src/eval.py".into(),
        revision: "abc123".into(),
        selection: "10-20".into(),
    };
    let thread = Thread {
        id: "th".into(),
        message_id: "m1".into(),
        anchor: Some(anchor),
        replies: vec![
            reply("r1", "alice", "EARLY-REPLY"),
            reply("r2", "bob", &long),
            reply("q", "alice", "Which checkpoint are we evaluating?"),
            reply("r3", "carol", "LATER-COMMENT"),
        ],
        ..Default::default()
    };
    let question = thread.replies[2].clone();
    let brief = super::context::brief(&history, &thread, &question, "model #1", 2, MODE_DISCUSSION);
    let text = brief.content.content_text_only();
    assert!(text.contains("EARLY-REPLY"));
    assert!(text.contains(&long), "earlier replies are never truncated");
    assert!(text.contains("Which checkpoint are we evaluating?"));
    assert!(!text.contains("LATER-COMMENT"));
    assert!(!text.contains("SECRET-ANCHOR-TEXT"));
    assert!(text.contains("main message `m1` (user message #1"));
    assert!(text.contains("resource `src/eval.py`, revision `abc123`"));
    assert!(text.contains("STANCE: PROPOSE"));
    assert!(text.contains("cannot agree with any proposal yet"));
    assert_eq!(brief.role, "user");
}

#[test]
fn only_a_fresh_final_message_without_tool_calls_is_an_answer() {
    let input = vec![
        message("user", "u", "q"),
        message("assistant", "old", "earlier answer"),
    ];
    let mut output = input.clone();
    assert_eq!(
        super::exec::final_answer(&input, &output),
        None,
        "an input row is never republished"
    );
    output.push(tool_call_message("a", "call_x"));
    assert_eq!(super::exec::final_answer(&input, &output), None);
    output.push(tool_result("t", "call_x"));
    output.push(message("assistant", "empty", "   "));
    assert_eq!(super::exec::final_answer(&input, &output), None);
    let rich = "## Answer\n```mermaid\ngraph TD; A-->B\n```";
    output.push(message("assistant", "final", rich));
    assert_eq!(
        super::exec::final_answer(&input, &output).as_deref(),
        Some(rich)
    );
}

#[tokio::test]
async fn freeze_is_the_linearization_point_of_an_ask() {
    let (_dir, app) = test_app().await;
    let chat_id = unique("main-");
    let mut session = crate::chat::types::ChatSession::new(chat_id.clone());
    session.thread.model = "vendor/main-model".into();
    session.messages = vec![
        message("user", "u1", "first"),
        message("assistant", "a1", "reply"),
    ];
    session.draft_message = Some(message("assistant", "draft", "streaming"));
    let session = Arc::new(tokio::sync::Mutex::new(session));
    app.chat
        .sessions
        .write()
        .await
        .insert(chat_id.clone(), session.clone());

    let frozen = super::freeze(&app, &chat_id).await.unwrap();
    // Activity after the freeze never reaches the run's initial context.
    session
        .lock()
        .await
        .messages
        .push(message("user", "u2", "later"));

    assert_eq!(frozen.model(), "vendor/main-model");
    assert_eq!(frozen.message_count(), 2);
    assert!(frozen.has_message("a1"));
    assert!(!frozen.has_message("u2"));
    assert!(!frozen.has_message("draft"));
    assert!(!frozen.has_message(""));
}

// ---------------------------------------------------------------- orchestration

#[tokio::test]
async fn independent_participants_each_publish_exactly_one_answer() {
    let control = RunControl::default();
    let fake = Fake::new(&control);
    fake.answer(0, 0, "answer zero").answer(1, 40, "answer one");
    let end = drive_with(plan("run-ind", MODE_INDEPENDENT, 100, 2), &fake, &control).await;
    assert!(matches!(end, End::Completed(_)), "{end:?}");
    let replies = fake.replies();
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0].id, "run-ind-c1");
    assert_eq!(replies[0].body, "answer zero");
    assert_eq!(replies[0].author.id, "collab:run-ind:p0");
    assert_eq!(replies[0].author.kind, "agent");
    assert_eq!(replies[0].run_id.as_deref(), Some("run-ind"));
    assert_eq!(replies[1].body, "answer one");
    let turns: Vec<Option<u32>> = fake.commits().iter().map(|change| change.turns).collect();
    assert_eq!(turns, [Some(1), Some(2)]);
    // Both started from the same snapshot, on distinct fork ids.
    let requests = fake.requests();
    assert_eq!(requests.len(), 2);
    assert_ne!(requests[0].fork_chat_id, requests[1].fork_chat_id);
    assert!(requests.iter().all(|r| r.messages.len() == 1));
}

#[tokio::test]
async fn discussion_ends_on_explicit_agreement_with_the_same_seen_proposal() {
    let control = RunControl::default();
    let fake = Fake::new(&control);
    fake.answer(0, 0, "Plan A\nSTANCE: PROPOSE");
    fake.answer(1, 50, "Blind guess\nSTANCE: AGREE C1");
    fake.answer(0, 0, "Still A\nSTANCE: AGREE C1");
    fake.answer(1, 0, "A works\nSTANCE: AGREE C1");
    let end = drive_with(plan("run-agree", MODE_DISCUSSION, 100, 2), &fake, &control).await;
    let expected = "Agreement: all 2 participants endorse C1 after 4 contribution(s).";
    assert_eq!(end, End::Completed(expected.into()));
    assert_eq!(fake.replies().len(), 4);
    // Later turns see every contribution so far, labelled.
    let third = &fake.requests()[2];
    let transcript = third.messages.last().unwrap().content.content_text_only();
    assert!(transcript.contains("### C1 — model-0 #1"), "{transcript}");
    assert!(transcript.contains("Blind guess"), "{transcript}");
}

#[tokio::test]
async fn a_blind_agreement_is_never_reported_as_consensus() {
    let control = RunControl::default();
    let fake = Fake::new(&control);
    fake.answer(0, 50, "Sure\nSTANCE: AGREE C1");
    fake.answer(1, 0, "My plan\nSTANCE: PROPOSE");
    let end = drive_with(plan("run-blind", MODE_CONSENSUS, 2, 2), &fake, &control).await;
    let End::Limited(detail) = end else {
        panic!("expected limited, got {end:?}");
    };
    assert!(
        detail.starts_with("Turn cap of 2 reached without agreement"),
        "{detail}"
    );
    assert!(detail.contains("model-1 #2 proposes C1"), "{detail}");
    assert!(
        detail.contains("model-0 #1 continues without a position"),
        "{detail}"
    );
}

#[tokio::test]
async fn contradictory_agreements_run_to_the_cap_and_report_positions() {
    let control = RunControl::default();
    let fake = Fake::new(&control);
    fake.answer(0, 0, "A\nSTANCE: PROPOSE");
    fake.answer(1, 50, "B\nSTANCE: PROPOSE");
    fake.answer(0, 0, "No\nSTANCE: OBJECT C2: misses the restart");
    fake.answer(1, 0, "Take A\nSTANCE: AGREE C1");
    fake.answer(0, 0, "Take B\nSTANCE: AGREE C2");
    let end = drive_with(plan("run-cross", MODE_CONSENSUS, 5, 2), &fake, &control).await;
    let End::Limited(detail) = end else {
        panic!("expected limited, got {end:?}");
    };
    assert!(
        detail.contains("model-0 #1 agrees with C2 (C5)"),
        "{detail}"
    );
    assert!(
        detail.contains("model-1 #2 agrees with C1 (C4)"),
        "{detail}"
    );
    assert_eq!(fake.replies().len(), 5);
}

#[tokio::test]
async fn done_ends_a_discussion_but_not_a_consensus() {
    for (mode, cap) in [(MODE_DISCUSSION, 100), (MODE_CONSENSUS, 2)] {
        let control = RunControl::default();
        let fake = Fake::new(&control);
        fake.answer(0, 0, "x\nSTANCE: DONE");
        fake.answer(1, 30, "y\nSTANCE: DONE");
        let end = drive_with(plan(&unique("run-done-"), mode, cap, 2), &fake, &control).await;
        match end {
            End::Completed(detail) if mode == MODE_DISCUSSION => {
                assert!(
                    detail.starts_with("Discussion ended without agreement"),
                    "{detail}"
                );
            }
            End::Limited(_) if mode == MODE_CONSENSUS => {}
            other => panic!("{mode}: unexpected {other:?}"),
        }
    }
}

#[tokio::test]
async fn a_participant_failure_aborts_and_drains_its_peers_without_publishing() {
    let control = RunControl::default();
    let fake = Fake::new(&control);
    fake.turn(0, 20, TurnOutcome::Failed("provider exploded".into()));
    fake.block(1);
    let end = drive_with(plan("run-fail", MODE_INDEPENDENT, 100, 2), &fake, &control).await;
    let End::Failed(detail) = end else {
        panic!("expected failed, got {end:?}");
    };
    assert!(detail.contains("provider exploded"), "{detail}");
    assert!(control.aborted());
    assert!(fake.replies().is_empty());
    let outcomes = fake.0.outcomes.lock().unwrap().clone();
    assert!(
        outcomes.contains(&(1, TurnOutcome::Aborted)),
        "{outcomes:?}"
    );
}

#[tokio::test]
async fn context_limits_are_reported_as_limited() {
    let control = RunControl::default();
    let fake = Fake::new(&control);
    fake.turn(0, 0, TurnOutcome::ContextLimit("prompt is too long".into()));
    let end = drive_with(plan("run-ctx", MODE_INDEPENDENT, 100, 1), &fake, &control).await;
    let End::Limited(detail) = end else {
        panic!("expected limited, got {end:?}");
    };
    assert!(detail.contains("context limit"), "{detail}");
}

#[tokio::test]
async fn cancellation_never_publishes_a_late_answer() {
    let control = RunControl::default();
    let fake = Fake::new(&control);
    fake.answer(0, 300, "too late");
    let backend: Arc<dyn Backend> = Arc::new(fake.clone());
    let run = tokio::spawn(drive::drive(
        plan("run-cancel", MODE_INDEPENDENT, 100, 1),
        backend,
        control.clone(),
    ));
    until("the turn to start", || fake.requests().len() == 1).await;
    control.abort();
    assert_eq!(run.await.unwrap(), End::Stopped);
    assert!(fake.commits().is_empty());
}

#[tokio::test]
async fn a_terminal_run_refuses_publication_and_the_run_stops_quietly() {
    let control = RunControl::default();
    let fake = Fake::new(&control);
    fake.0.terminal.store(true, Ordering::SeqCst);
    fake.answer(0, 0, "answer");
    let end = drive_with(plan("run-term", MODE_INDEPENDENT, 100, 1), &fake, &control).await;
    assert_eq!(end, End::Stopped);
    assert!(fake.commits().is_empty());
}

#[tokio::test]
async fn a_revoked_asker_blocks_publication() {
    let control = RunControl::default();
    let fake = Fake::new(&control);
    fake.0.revoked.store(true, Ordering::SeqCst);
    fake.answer(0, 0, "answer");
    let end = drive_with(
        plan("run-revoked", MODE_INDEPENDENT, 100, 1),
        &fake,
        &control,
    )
    .await;
    let End::Failed(detail) = end else {
        panic!("expected failed, got {end:?}");
    };
    assert!(detail.contains("no longer has access"), "{detail}");
    assert!(fake.replies().is_empty());
}

// ---------------------------------------------------------------- approvals

async fn approval_fixture(run_id: &str) -> (tempfile::TempDir, AppState, Fake, RunControl) {
    let (dir, app) = test_app().await;
    let control = RunControl::default();
    let fake = Fake::new(&control);
    let backend: Arc<dyn Backend> = Arc::new(fake.clone());
    register(
        &app,
        run_id,
        "main",
        backend,
        &control,
        &["vendor/model"],
        ThreadParams::default(),
    );
    (dir, app, fake, control)
}

fn decision(kind: &str, run_id: &str, approval_id: &str) -> serde_json::Value {
    serde_json::json!({"type": kind, "run_id": run_id, "approval_id": approval_id})
}

fn request_in_task(
    app: &AppState,
    run_id: &str,
    tool: ChatToolCall,
) -> tokio::task::JoinHandle<Result<bool, String>> {
    let (app, run_id) = (app.clone(), run_id.to_string());
    tokio::spawn(async move {
        super::approval::request(&app, &run_id, 0, &tool, "dangerous command").await
    })
}

async fn send(
    app: &AppState,
    chat: &str,
    actor: Actor,
    run: &Run,
    cmd: &serde_json::Value,
) -> Result<(), String> {
    super::control(app, chat, &actor, run.clone(), cmd.clone()).await
}

#[tokio::test]
async fn approvals_go_to_the_run_and_only_the_owner_decides() {
    let run_id = unique("run-appr-");
    let (_dir, app, fake, _control) = approval_fixture(&run_id).await;
    let task = request_in_task(
        &app,
        &run_id,
        call("shell", r#"{"command":"rm -rf build"}"#),
    );
    until("the approval to be recorded", || {
        approval_set(&fake).is_some()
    })
    .await;
    let approval = approval_set(&fake).unwrap();
    assert_eq!(
        approval.owner_id, "alice",
        "the requester owns it, not a parent chat"
    );
    assert!(approval.text.contains("rm -rf build"), "{}", approval.text);
    assert!(
        approval.text.contains("dangerous command"),
        "{}",
        approval.text
    );
    assert_eq!(fake.commits()[0].status.as_deref(), Some(RUN_WAITING));
    let before = run_with(&run_id, Some(approval.clone()));
    let cmd = decision("approve", &run_id, &approval.id);
    assert!(send(
        &app,
        "main",
        Actor::user("mallory", "Mallory"),
        &before,
        &cmd
    )
    .await
    .is_err());
    assert!(
        send(&app, "main", Actor::agent("alice", "Alice"), &before, &cmd)
            .await
            .is_err()
    );
    assert!(send(
        &app,
        "other-chat",
        Actor::user("alice", "Alice"),
        &before,
        &cmd
    )
    .await
    .is_err());
    send(&app, "main", Actor::user("alice", "Alice"), &before, &cmd)
        .await
        .unwrap();
    assert_eq!(task.await.unwrap(), Ok(true));
    let cleared = ApprovalChange::ClearIf(approval.id.clone());
    assert!(fake
        .commits()
        .iter()
        .any(|change| change.resume && change.approval == cleared));
    // A second answer to the same approval finds nothing waiting.
    assert!(
        send(&app, "main", Actor::user("alice", "Alice"), &before, &cmd)
            .await
            .is_err()
    );
    unregister(&run_id);
}

#[tokio::test]
async fn takeover_moves_the_decision_and_rejects_the_former_owner() {
    let run_id = unique("run-take-");
    let (_dir, app, fake, _control) = approval_fixture(&run_id).await;
    let task = request_in_task(&app, &run_id, call("shell", r#"{"command":"make deploy"}"#));
    until("the approval to be recorded", || {
        approval_set(&fake).is_some()
    })
    .await;
    let mut approval = approval_set(&fake).unwrap();
    // The store moved ownership atomically and passes the run as it is after.
    approval.owner_id = "bob".into();
    let after = run_with(&run_id, Some(approval.clone()));
    let bob = Actor::user("bob", "Bob");
    send(
        &app,
        "main",
        bob.clone(),
        &after,
        &decision("takeover", &run_id, &approval.id),
    )
    .await
    .unwrap();
    let stale = decision("approve", &run_id, &approval.id);
    assert!(
        send(&app, "main", Actor::user("alice", "Alice"), &after, &stale)
            .await
            .is_err()
    );
    send(
        &app,
        "main",
        bob,
        &after,
        &decision("deny", &run_id, &approval.id),
    )
    .await
    .unwrap();
    assert_eq!(task.await.unwrap(), Ok(false));
    unregister(&run_id);
}

#[tokio::test]
async fn a_dropped_approval_request_clears_its_record() {
    let run_id = unique("run-drop-");
    let (_dir, app, fake, _control) = approval_fixture(&run_id).await;
    let task = request_in_task(&app, &run_id, call("shell", r#"{"command":"ls"}"#));
    until("the approval to be recorded", || {
        approval_set(&fake).is_some()
    })
    .await;
    let approval = approval_set(&fake).unwrap();
    task.abort();
    let _ = task.await;
    let key = registry::app_key(&app);
    let (pending, cleanups) = registry::with(|r| {
        let entry = r.entry(key, &run_id).unwrap();
        (entry.pending.is_some(), std::mem::take(&mut entry.cleanups))
    });
    assert!(
        !pending,
        "the outer cancellation removed the pending approval"
    );
    assert_eq!(cleanups.len(), 1);
    for cleanup in cleanups {
        cleanup.await.unwrap();
    }
    let cleared = ApprovalChange::ClearIf(approval.id.clone());
    assert!(fake
        .commits()
        .iter()
        .any(|change| change.approval == cleared));
    unregister(&run_id);
}

#[tokio::test]
async fn cancelling_the_run_resolves_a_waiting_approval_as_cancelled() {
    let run_id = unique("run-capp-");
    let (_dir, app, fake, control) = approval_fixture(&run_id).await;
    let task = request_in_task(&app, &run_id, call("shell", r#"{"command":"ls"}"#));
    until("the approval to be recorded", || {
        approval_set(&fake).is_some()
    })
    .await;
    let cancel = serde_json::json!({"type": "cancel_run", "run_id": run_id});
    send(
        &app,
        "main",
        Actor::user("alice", "Alice"),
        &run_with(&run_id, None),
        &cancel,
    )
    .await
    .unwrap();
    assert!(control.aborted());
    assert_eq!(
        task.await.unwrap(),
        Err(super::approval::CANCELLED.to_string())
    );
    unregister(&run_id);
}

async fn context_for(
    app: &AppState,
    chat: &str,
) -> Arc<tokio::sync::Mutex<crate::at_commands::at_commands::AtCommandsContext>> {
    let context = crate::at_commands::at_commands::AtCommandsContext::new_from_app(
        app.clone(),
        4096,
        1,
        false,
        vec![],
        chat.to_string(),
        None,
        "vendor/model".into(),
        None,
        None,
    )
    .await;
    Arc::new(tokio::sync::Mutex::new(context))
}

#[tokio::test]
async fn only_live_forks_route_approvals_and_stale_forks_fail_closed() {
    let run_id = unique("run-route-");
    let (_dir, app, fake, control) = approval_fixture(&run_id).await;
    let tool = call("shell", r#"{"command":"ls"}"#);
    let ordinary = context_for(&app, "ordinary-chat").await;
    assert!(super::thread_approval(&app, &ordinary, &tool, "rule")
        .await
        .is_none());
    let stale = context_for(&app, "collab-gone-p0-t1").await;
    assert!(matches!(
        super::thread_approval(&app, &stale, &tool, "rule").await,
        Some(Err(_))
    ));
    let fork = drive::fork_chat_id(&run_id, 0, 1);
    map_fork(&fork, &run_id, 0);
    let live = context_for(&app, &fork).await;
    let routed = {
        let (app, tool) = (app.clone(), tool.clone());
        tokio::spawn(async move { super::thread_approval(&app, &live, &tool, "rule").await })
    };
    until("the approval to be recorded", || {
        approval_set(&fake).is_some()
    })
    .await;
    control.abort();
    assert!(matches!(routed.await.unwrap(), Some(Err(_))));
    unregister(&run_id);
}

#[tokio::test]
async fn an_unreviewable_approval_is_refused_never_truncated() {
    let run_id = unique("run-big-");
    let (_dir, app, fake, _control) = approval_fixture(&run_id).await;
    let command = "x".repeat(super::approval::APPROVAL_TEXT_LIMIT);
    let args = serde_json::json!({ "command": command }).to_string();
    let refused = super::approval::request(&app, &run_id, 0, &call("shell", &args), "rule").await;
    let error = refused.unwrap_err();
    assert!(error.starts_with("Refused without asking"), "{error}");
    assert!(fake.commits().is_empty(), "nothing was routed for approval");
    let small = serde_json::json!({"command": "ls"});
    let text = super::approval::approval_text("p", &call("shell", "{}"), &small, "rule").unwrap();
    assert!(text.contains("\"command\": \"ls\""), "{text}");
    unregister(&run_id);
}

// ---------------------------------------------------------------- real subchat path

async fn install_model(app: &AppState, id: &str) {
    *app.gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
    let mut caps = crate::caps::CodeAssistantCaps::default();
    let base = crate::caps::BaseModelRecord {
        id: id.into(),
        tokenizer: "fake".into(),
        n_ctx: 32_000,
        ..Default::default()
    };
    let record = crate::caps::ChatModelRecord {
        base,
        ..Default::default()
    };
    caps.chat_models.insert(id.into(), Arc::new(record));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    crate::global_context::tests::install_stamped_caps(&app.gcx, Arc::new(caps), now).await;
}

/// A persisted main chat with one model and its mode scopes warm, as in a
/// running engine, ready for real fork turns.
struct RealMain {
    dir: tempfile::TempDir,
    app: AppState,
    chat_id: String,
    frozen: super::Frozen,
    spec: super::exec::ModelSpec,
    main_rows: usize,
}

async fn real_main() -> RealMain {
    let (dir, app) = test_app().await;
    let project = dir.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    *app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![project.clone()];
    install_model(&app, "vendor/model").await;
    let chat_id = unique("main-");
    let mut session = crate::chat::types::ChatSession::new(chat_id.clone());
    session.work_project_root = Some(project.clone());
    session.thread.model = "vendor/model".into();
    // The rows a persisted main chat has: engine control rows carry marker ids.
    let mut runtime = message(
        "cd_instruction",
        "rc",
        "MAIN-ONLY RUNTIME CONTEXT: save artifacts under /main-only/artifacts",
    );
    runtime.tool_call_id = "refact_runtime_context".into();
    let mut skills = message("cd_instruction", "sk", "MAIN-ONLY SKILL UPDATE");
    skills.tool_call_id = refact_chat_api::skill_notice::MARKER.into();
    session.messages = vec![
        message("system", "s", "MAIN-ONLY SYSTEM PROMPT"),
        runtime,
        pulse_attachment(),
        message("user", "m1", "We restarted training at 16:50."),
        message("event", "e1", "Training restarted."),
        skills,
        message("assistant", "m2", "Noted: fern-27 restarted."),
    ];
    let main_rows = session.messages.len();
    let session = Arc::new(tokio::sync::Mutex::new(session));
    app.chat
        .sessions
        .write()
        .await
        .insert(chat_id.clone(), session);
    let frozen = super::freeze(&app, &chat_id).await.unwrap();
    // A cold customization scope refuses any turn, main or fork ("mode unavailable"), until its
    // registry is loaded; a running engine has it loaded. Warm the scopes as the engine would.
    use crate::yaml_configs::mode_scope::{committed_mode_config, ModeScope};
    let mut scopes = vec![
        ModeScope::Global,
        ModeScope::for_new_chat(&app.gcx),
        ModeScope::Project(std::fs::canonicalize(&project).unwrap()),
    ];
    scopes.extend(frozen.scope.clone());
    for scope in &scopes {
        let _ = committed_mode_config(&app.gcx, scope, "agent", None).await;
    }
    app.gcx.committed_registries.settle().await;
    let fork_scope = frozen
        .scope
        .clone()
        .expect("the main chat's mode scope was frozen");
    let warm = committed_mode_config(&app.gcx, &fork_scope, "agent", None).await;
    assert!(
        warm.is_some(),
        "the fork's mode scope is loaded: {fork_scope:?}"
    );
    let caps = crate::global_context::try_load_caps_quickly_if_not_present(app.gcx.clone(), 0)
        .await
        .unwrap();
    let spec = super::exec::ModelSpec::resolve(caps, &frozen, "vendor/model").unwrap();
    RealMain {
        dir,
        app,
        chat_id,
        frozen,
        spec,
        main_rows,
    }
}

impl RealMain {
    /// The first turn of participant 0 of a new run: its fork id and the
    /// (not yet started) turn.
    fn fork_turn(
        &self,
        run_id: &str,
        control: &RunControl,
    ) -> (String, BoxFuture<'static, TurnOutcome>) {
        let actor = drive::participant_actor(run_id, 0, self.spec.id());
        let thread = Thread {
            id: "th".into(),
            message_id: "m2".into(),
            replies: vec![reply("q", "alice", "Which checkpoint are we evaluating?")],
            ..Default::default()
        };
        let base = &self.spec.record.base;
        let (mut messages, _) =
            super::context::fork_history(&self.app, &self.frozen, base).unwrap();
        let brief = super::context::brief(
            &messages,
            &thread,
            &thread.replies[0],
            &actor.name,
            1,
            MODE_INDEPENDENT,
        );
        messages.push(brief);
        let backend = Arc::new(super::exec::ForkBackend {
            app: self.app.clone(),
            app_key: registry::app_key(&self.app),
            chat_id: self.chat_id.clone(),
            run_id: run_id.to_string(),
            requester: Actor::user("alice", "Alice"),
            frozen: self.frozen.clone(),
            models: vec![self.spec.clone()],
            actors: vec![actor],
            control: control.clone(),
        });
        let fork = drive::fork_chat_id(run_id, 0, 1);
        let request = TurnRequest {
            participant: 0,
            fork_chat_id: fork.clone(),
            messages,
        };
        (
            fork,
            super::exec::SharedForkBackend(backend).contribute(request),
        )
    }
}

/// Trajectory or trace files of `fork` anywhere under `root`.
fn fork_traces(root: &Path, fork: &str) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for path in entries.flatten().map(|entry| entry.path()) {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default();
            if path.is_dir() {
                dirs.push(path.clone());
            } else if name.starts_with(fork) && name.ends_with(".json") {
                found.push(path.clone());
            }
        }
    }
    found
}

/// A fork writes no trace: none appears, including from a trace writer that
/// would still be running after the turn returned.
async fn assert_no_trace(root: &Path, fork: &str) {
    for _ in 0..20 {
        let traces = fork_traces(root, fork);
        assert!(
            traces.is_empty(),
            "a collaboration fork wrote a trace: {traces:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test]
async fn a_fork_turn_runs_the_real_subchat_path_and_returns_only_its_exact_final_answer() {
    let main = real_main().await;
    let (fork, turn) = main.fork_turn(&unique("run-real-"), &RunControl::default());
    let answer = crate::chat::stream_core::ChoiceFinal {
        content: "We evaluate fern-27 from the 16:50 restart.".into(),
        ..Default::default()
    };
    crate::subchat::install_model_fixture(&fork, vec![answer], None);
    let outcome = turn.await;
    let requests = crate::subchat::model_fixture_requests(&fork);
    crate::subchat::remove_model_fixture(&fork);
    let expected = "We evaluate fern-27 from the 16:50 restart.".to_string();
    assert_eq!(outcome, TurnOutcome::Answer(expected));
    assert_eq!(requests.len(), 1, "one provider call, no parent or retry");
    let sent = serde_json::to_string(&requests[0].messages).unwrap();
    assert!(
        sent.contains("We restarted training at 16:50."),
        "frozen main history was sent"
    );
    assert!(
        sent.contains("Which checkpoint are we evaluating?"),
        "the question was sent"
    );
    assert!(
        !sent.contains("MAIN-ONLY SYSTEM PROMPT"),
        "the main chat's system policy stays out"
    );
    assert!(
        !sent.contains("MAIN-ONLY RUNTIME CONTEXT") && !sent.contains("MAIN-ONLY SKILL UPDATE"),
        "the main chat's runtime context and skill state stay out"
    );
    let runtime: Vec<&ChatMessage> = requests[0]
        .messages
        .iter()
        .filter(|m| m.role == "cd_instruction" && m.tool_call_id == "refact_runtime_context")
        .collect();
    assert_eq!(
        runtime.len(),
        1,
        "the fork renders exactly its own runtime context"
    );
    // Neither a trace of the turn nor anything in the main chat.
    assert_no_trace(main.dir.path(), &fork).await;
    let session = main
        .app
        .chat
        .sessions
        .committed_session(&main.chat_id)
        .unwrap();
    assert_eq!(session.lock().await.messages.len(), main.main_rows);
}

#[tokio::test]
async fn failed_and_cancelled_fork_turns_write_no_trace_either() {
    let main = real_main().await;
    // The provider fails the turn.
    let (fork, turn) = main.fork_turn(&unique("run-fail-"), &RunControl::default());
    crate::subchat::install_model_fixture_replies(
        &fork,
        vec![Err("fixture provider failure".into())],
        None,
        None,
    );
    let outcome = turn.await;
    crate::subchat::remove_model_fixture(&fork);
    assert!(!matches!(outcome, TurnOutcome::Answer(_)), "{outcome:?}");
    assert_no_trace(main.dir.path(), &fork).await;

    // The run is stopped while the provider call is in flight.
    let control = RunControl::default();
    let (fork, turn) = main.fork_turn(&unique("run-stop-"), &control);
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let late = crate::chat::stream_core::ChoiceFinal {
        content: "late answer".into(),
        ..Default::default()
    };
    crate::subchat::install_model_fixture_replies(&fork, vec![Ok(late)], None, Some(gate.clone()));
    let task = tokio::spawn(turn);
    until("the provider call to start", || {
        !crate::subchat::model_fixture_requests(&fork).is_empty()
    })
    .await;
    control.abort();
    let outcome = tokio::time::timeout(Duration::from_secs(20), task)
        .await
        .expect("the stopped turn ends")
        .unwrap();
    gate.add_permits(1);
    crate::subchat::remove_model_fixture(&fork);
    assert_eq!(outcome, TurnOutcome::Aborted);
    assert_no_trace(main.dir.path(), &fork).await;
}

// ---------------------------------------------------------------- identity, mail, policy

#[tokio::test]
async fn a_participant_keeps_one_identity_and_one_stale_write_view_across_turns() {
    let run_id = unique("run-id-");
    let (dir, app, _fake, _control) = approval_fixture(&run_id).await;
    let t1 = drive::fork_chat_id(&run_id, 0, 1);
    let t2 = drive::fork_chat_id(&run_id, 0, 2);
    map_fork(&t1, &run_id, 0);
    map_fork(&t2, &run_id, 0);
    let first = super::participant(&app, &t1).await.unwrap();
    let second = super::participant(&app, &t2).await.unwrap();
    assert_eq!(first.2.id, second.2.id);
    assert_eq!(first.2.id, format!("collab:{run_id}:p0"));
    assert_eq!(first.0, "main");
    assert_eq!(first.1, run_id);
    let bound = super::bound_chat(&app, &t2).await.unwrap();
    assert_eq!(bound, ("main".to_string(), first.2.clone()));
    assert_eq!(
        super::participant(&app, &first.2.id).await.unwrap().2,
        first.2
    );
    // A non-fork id never confers an identity, even if it reached the map.
    map_fork("main", &run_id, 0);
    assert!(super::bound_chat(&app, "main").await.is_none());
    assert!(super::participant(&app, "main").await.is_none());

    let path = dir.path().join("shared.txt");
    std::fs::write(&path, "v1").unwrap();
    let read = async {
        let actor = crate::file_activity::current_actor();
        crate::file_activity::record_read(actor.as_deref(), &path, "v1", 1, 1, 1, None);
    };
    crate::file_activity::TOOL_ACTOR
        .scope(first.2.id.clone(), read)
        .await;
    std::fs::write(&path, "v2 from someone else").unwrap();
    let write = async {
        let actor = crate::file_activity::current_actor();
        let intent = crate::file_activity::WriteIntent::Contextual;
        crate::file_activity::begin_write(actor.as_deref(), &path, intent, "update_textdoc").await
    };
    let refused = crate::file_activity::TOOL_ACTOR
        .scope(second.2.id.clone(), write)
        .await;
    assert!(
        refused.is_err(),
        "the second turn must reread before overwriting"
    );
    unregister(&run_id);
}

#[tokio::test]
async fn mail_reaches_a_live_participant_at_its_next_boundary_only() {
    let run_id = unique("run-mail-");
    let (_dir, app, _fake, _control) = approval_fixture(&run_id).await;
    let fork = drive::fork_chat_id(&run_id, 0, 1);
    map_fork(&fork, &run_id, 0);
    let note = message("user", "mail-1", "peer note");
    let participant = format!("collab:{run_id}:p0");
    super::deliver_mail(&app, &participant, note.clone())
        .await
        .unwrap();
    assert!(super::boundary_inbox(&app, "main").is_empty());
    let delivered = super::boundary_inbox(&app, &fork);
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].content.content_text_only(), "peer note");
    assert!(
        super::boundary_inbox(&app, &fork).is_empty(),
        "delivered once"
    );
    assert!(super::deliver_mail(&app, "collab:missing:p0", note)
        .await
        .is_err());
    unregister(&run_id);
}

#[tokio::test]
async fn forks_never_exceed_the_main_chats_tool_family_authority() {
    let run_id = unique("run-pol-");
    let (_dir, app) = test_app().await;
    let control = RunControl::default();
    let backend: Arc<dyn Backend> = Arc::new(Fake::new(&control));
    let main = ThreadParams {
        allow_mcp_tools: false,
        allow_skills_tools: true,
        auto_approve_dangerous_commands: false,
        ..Default::default()
    };
    register(
        &app,
        &run_id,
        "main",
        backend,
        &control,
        &["vendor/model"],
        main,
    );
    let fork = drive::fork_chat_id(&run_id, 0, 1);
    map_fork(&fork, &run_id, 0);
    let mut thread = ThreadParams {
        auto_approve_dangerous_commands: true,
        ..Default::default()
    };
    super::constrain_fork_thread(&app, &fork, &mut thread);
    assert!(!thread.allow_mcp_tools && thread.allow_skills_tools);
    assert!(!thread.auto_approve_dangerous_commands);
    let mut stale = ThreadParams::default();
    super::constrain_fork_thread(&app, "collab-gone-p0-t9", &mut stale);
    assert!(!stale.allow_mcp_tools && !stale.allow_skills_tools);
    let mut ordinary = ThreadParams::default();
    super::constrain_fork_thread(&app, "ordinary", &mut ordinary);
    assert!(ordinary.allow_mcp_tools && ordinary.allow_skills_tools);
    let agents = super::live_agents(&app, "main").await;
    assert_eq!(agents.len(), 1);
    assert!(agents[0]
        .summary
        .as_deref()
        .unwrap()
        .starts_with("thread fork"));
    assert!(super::live_agents(&app, "another-chat").await.is_empty());
    unregister(&run_id);
}

// ---------------------------------------------------------------- store commits

fn no_workflow(
    _: &mut Snapshot,
    _: &Actor,
    _: &serde_json::Value,
) -> Result<Vec<(String, InboxItem)>, String> {
    Err("no workflow expected".into())
}

/// A second connection to the project store that `update_run` writes.
async fn project_store(app: &AppState) -> Db {
    let base = match crate::chat::trajectories::get_trajectories_dir(app.gcx.clone()).await {
        Ok(trajectories) => trajectories
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or(trajectories),
        Err(_) => app.paths.config_dir.clone(),
    };
    Db::open(&base.join("collaboration").join("collaboration.sqlite")).unwrap()
}

/// A person's command, committed exactly as the store commits it.
fn store_command(db: &Db, chat_id: &str, actor: &Actor, cmd: serde_json::Value) -> Vec<Post> {
    let ctx = Ctx {
        chat_id: chat_id.to_string(),
        actor: actor.clone(),
        validated: cmd["message_id"].as_str().map(str::to_string),
        cmd,
        roster: Roster {
            members: vec![actor.clone()],
            agents: Vec::new(),
        },
        frozen: Some(FrozenFacts {
            model: "vendor/model-a".into(),
            has_anchor: true,
        }),
        reaction_digest: None,
        now: super::now_ms(),
        workflow: no_workflow,
    };
    db.with(|conn| execute(conn, &ctx)).unwrap().post
}

fn answer_change(run_id: &str, turn: u32) -> RunChange {
    RunChange {
        turns: Some(turn),
        reply: Some(Reply {
            id: format!("{run_id}-c{turn}"),
            author: drive::participant_actor(run_id, turn as usize % 2, "vendor/model-a"),
            body: format!("answer {turn}"),
            created_at_ms: super::now_ms(),
            mentions: Vec::new(),
            ask: None,
            run_id: Some(run_id.to_string()),
        }),
        ..Default::default()
    }
}

fn request_change(id: &str) -> RunChange {
    RunChange {
        status: Some(RUN_WAITING.into()),
        approval: ApprovalChange::Set(Approval {
            id: id.to_string(),
            text: format!("run `{id}`"),
            owner_id: "acc-alice".into(),
            can_take_over: false,
        }),
        ..Default::default()
    }
}

fn cleanup_change(id: &str) -> RunChange {
    RunChange {
        resume: true,
        approval: ApprovalChange::ClearIf(id.to_string()),
        ..Default::default()
    }
}

async fn stored(app: &AppState, chat_id: &str, run_id: &str) -> (Run, Thread) {
    crate::chat::collaboration::run(app, chat_id, run_id)
        .await
        .unwrap()
        .expect("the stored run")
}

fn commit_in_task(
    app: &AppState,
    chat_id: &str,
    run_id: &str,
    change: RunChange,
) -> tokio::task::JoinHandle<Result<(), String>> {
    let (app, chat_id, run_id) = (app.clone(), chat_id.to_string(), run_id.to_string());
    tokio::spawn(async move { super::exec::commit_once(&app, &chat_id, &run_id, change).await })
}

/// `first` reads the run and pauses before its write; `second` starts then and
/// must wait for `first` to write: nothing reaches the store in between.
async fn race(app: &AppState, chat_id: &str, run_id: &str, first: RunChange, second: RunChange) {
    let (reached, resume) = super::exec::pause_next_commit(run_id);
    let first = commit_in_task(app, chat_id, run_id, first);
    reached.notified().await;
    let (before, _) = stored(app, chat_id, run_id).await;
    let second = commit_in_task(app, chat_id, run_id, second);
    until("the second commit to queue behind the first", || {
        super::exec::commit_claims(chat_id, run_id) == 2
    })
    .await;
    let (between, _) = stored(app, chat_id, run_id).await;
    assert_eq!(
        between, before,
        "a commit wrote inside another commit's read-modify-write"
    );
    assert!(!second.is_finished());
    resume.notify_one();
    first.await.unwrap().unwrap();
    second.await.unwrap().unwrap();
    assert_eq!(
        super::exec::commit_claims(chat_id, run_id),
        0,
        "the idle commit lock is dropped"
    );
}

#[tokio::test]
async fn racing_run_commits_keep_a_pending_approval_and_a_monotone_turn_count_in_the_store() {
    let (_dir, app) = test_app().await;
    let db = project_store(&app).await;
    let chat_id = unique("chat-race-");
    let alice = Actor::user("acc-alice", "alice");
    let ask = serde_json::json!({"type": "ask", "request_id": unique("ask-"), "message_id": "m1", "body": "Which checkpoint?"});
    let run_id = store_command(&db, &chat_id, &alice, ask)
        .into_iter()
        .find_map(|post| match post {
            Post::Start {
                run, ..
            } => Some(run.id),
            _ => None,
        })
        .expect("the ask started a run");

    // Participant 1 read the run before participant 0 asked for an approval and
    // writes after the request: the approval stays pending with its owner.
    race(
        &app,
        &chat_id,
        &run_id,
        answer_change(&run_id, 1),
        request_change("ap1"),
    )
    .await;
    let (run, thread) = stored(&app, &chat_id, &run_id).await;
    let pending = run
        .approval
        .clone()
        .expect("the approval survived the concurrent publish");
    assert_eq!(
        (pending.id.as_str(), pending.owner_id.as_str()),
        ("ap1", "acc-alice")
    );
    assert_eq!((run.status.as_str(), run.turns), (RUN_WAITING, 1));
    assert!(thread
        .replies
        .iter()
        .any(|reply| reply.id == format!("{run_id}-c1")));

    // A late, lower turn count and a stale cleanup of another approval change
    // neither the count nor the pending approval.
    race(
        &app,
        &chat_id,
        &run_id,
        answer_change(&run_id, 2),
        answer_change(&run_id, 1),
    )
    .await;
    race(
        &app,
        &chat_id,
        &run_id,
        cleanup_change("ap0"),
        answer_change(&run_id, 3),
    )
    .await;
    let (run, _) = stored(&app, &chat_id, &run_id).await;
    assert_eq!(run.approval.as_ref(), Some(&pending));
    assert_eq!((run.status.as_str(), run.turns), (RUN_WAITING, 3));

    // Alice approves while participant 1 is between its read and its write.
    // The stale write cannot bring the approval back, and participant 0's
    // cleanup, queued behind it, resumes the run.
    let (reached, resume) = super::exec::pause_next_commit(&run_id);
    let publish = commit_in_task(&app, &chat_id, &run_id, answer_change(&run_id, 4));
    reached.notified().await;
    let approve = serde_json::json!({"type": "approve", "request_id": unique("approve-"), "run_id": run_id, "approval_id": "ap1"});
    let control = store_command(&db, &chat_id, &alice, approve);
    assert!(matches!(control.as_slice(), [Post::Control { .. }]));
    let cleanup = commit_in_task(&app, &chat_id, &run_id, cleanup_change("ap1"));
    until("the cleanup to queue behind the publish", || {
        super::exec::commit_claims(&chat_id, &run_id) == 2
    })
    .await;
    resume.notify_one();
    publish.await.unwrap().unwrap();
    cleanup.await.unwrap().unwrap();
    let (run, _) = stored(&app, &chat_id, &run_id).await;
    assert_eq!(run.approval, None, "an answered approval never comes back");
    assert_eq!((run.status.as_str(), run.turns), (RUN_RUNNING, 4));

    // A new approval survives a stale cleanup of the answered one; Alice denies it.
    super::exec::commit_once(&app, &chat_id, &run_id, request_change("ap2"))
        .await
        .unwrap();
    race(
        &app,
        &chat_id,
        &run_id,
        answer_change(&run_id, 5),
        cleanup_change("ap1"),
    )
    .await;
    let (run, _) = stored(&app, &chat_id, &run_id).await;
    assert_eq!(
        run.approval.as_ref().map(|approval| approval.id.as_str()),
        Some("ap2")
    );
    assert_eq!((run.status.as_str(), run.turns), (RUN_WAITING, 5));
    let deny = serde_json::json!({"type": "deny", "request_id": unique("deny-"), "run_id": run_id, "approval_id": "ap2"});
    let control = store_command(&db, &chat_id, &alice, deny);
    assert!(matches!(control.as_slice(), [Post::Control { .. }]));
    super::exec::commit_once(&app, &chat_id, &run_id, cleanup_change("ap2"))
        .await
        .unwrap();
    super::exec::commit_once(&app, &chat_id, &run_id, answer_change(&run_id, 6))
        .await
        .unwrap();
    let (run, thread) = stored(&app, &chat_id, &run_id).await;
    assert_eq!(run.approval, None, "a denied approval never comes back");
    assert_eq!((run.status.as_str(), run.turns), (RUN_RUNNING, 6));
    let answers = thread
        .replies
        .iter()
        .filter(|reply| reply.ask.is_none())
        .count();
    assert_eq!(answers, 6, "each answer is published once");
}

// ---------------------------------------------------------------- leases

#[test]
fn a_run_lease_is_exclusive_until_its_owner_releases_it() {
    let dir = tempfile::tempdir().unwrap();
    let held = super::lease::try_acquire_in(dir.path(), "run-1")
        .unwrap()
        .expect("free lease");
    let again = super::lease::try_acquire_in(dir.path(), "run-1").unwrap();
    assert!(again.is_none(), "a live owner keeps it");
    assert!(super::lease::try_acquire_in(dir.path(), "run-2")
        .unwrap()
        .is_some());
    drop(held);
    assert!(
        !dir.path().join("run-1.lock").exists(),
        "the owner removes its file"
    );
    assert!(super::lease::try_acquire_in(dir.path(), "run-1")
        .unwrap()
        .is_some());
    let escape = super::lease::try_acquire_in(dir.path(), "../escape").unwrap();
    assert!(escape.is_some());
    assert!(!dir.path().parent().unwrap().join("escape.lock").exists());
}
