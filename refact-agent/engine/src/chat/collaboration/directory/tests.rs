//! Directory and mail behavior: who is listed and what a viewer sees, how references resolve,
//! and how discussion mail (against runs committed in the real store) is sent once and never
//! after a stop, answered only by its recipient, refused when stale, and published exactly once
//! even after a failed publication.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use refact_work_core::identity::WorkKey;
use serde_json::{json, Value};
use tokio::sync::Mutex as AMutex;

use super::listing::{project_transient, rows_from_catalog, Listed};
use super::*;
use crate::chat::collaboration::store::{apply_run_update, execute, Ctx, Db, Post, Roster};
use crate::chat::collaboration::types::{
    ACTOR_AGENT, RUN_CANCELLED, RUN_COMPLETED, RUN_FAILED, RUN_RUNNING,
};
use crate::chat::collaboration::{run_status_terminal, Assignment, Run, Thread};
use crate::chat::mail::{MailDestination, MailKind, MailStatus};
use crate::chat::types::ChatSession;
use crate::coordination::types::{
    Disclosure, Freshness, WorkKindTag, WorkMetadata, WorkRow, WorkStateTag,
};

const HOUR_MS: u64 = 60 * 60 * 1000;

fn row(id: &str, kind: WorkKindTag, state: WorkStateTag, updated_at_ms: u64) -> WorkRow {
    let worker = kind == WorkKindTag::Subagent;
    WorkRow {
        key: if worker {
            WorkKey::background_agent(format!("agent-{id}"))
        } else {
            WorkKey::trajectory(id)
        },
        metadata: WorkMetadata {
            freshness: Freshness::Live,
            ..Default::default()
        },
        kind,
        state,
        attention: false,
        title: Some(format!("{id} secret title")),
        summary: Some(format!("{id} summary")),
        root: crate::coordination::roots::project_root_ref(Path::new("/tmp/project")),
        parent_chat_id: None,
        root_chat_id: None,
        chat_id: Some(id.to_owned()),
        model: None,
        current_tool: None,
        declared_files: vec![format!("src/{id}.rs")],
        observed_files: vec![format!("src/{id}.rs"), format!("tests/{id}.rs")],
        queue_size: 0,
        step_count: 0,
        open_questions: 0,
        updated_at_ms,
        stale: false,
        disclosure: Disclosure::Full,
        provenance_complete: false,
    }
}

fn ids(rows: &[Listed]) -> Vec<&str> {
    rows.iter().map(|row| row.id.as_str()).collect()
}

#[test]
fn every_eligible_agent_is_listed_however_old_and_live_work_comes_first() {
    let now = 100 * HOUR_MS;
    let mut rows: Vec<WorkRow> = (0..260)
        .map(|index| {
            row(
                &format!("old-{index}"),
                WorkKindTag::Chat,
                WorkStateTag::Unknown,
                index,
            )
        })
        .collect();
    rows.push(row("busy", WorkKindTag::Chat, WorkStateTag::Running, 5));
    rows.push(row(
        "board-worker",
        WorkKindTag::BoardAgent,
        WorkStateTag::Idle,
        now,
    ));
    rows.push(row(
        "planner",
        WorkKindTag::TaskPlanner,
        WorkStateTag::Idle,
        now,
    ));
    rows.push(row(
        "closed",
        WorkKindTag::Chat,
        WorkStateTag::Completed,
        now,
    ));
    rows.push(row("cron_tick", WorkKindTag::Chat, WorkStateTag::Idle, now));
    rows.push(row("subchat-1", WorkKindTag::Chat, WorkStateTag::Idle, now));
    rows.push(row(
        "collab-run-p0-t1",
        WorkKindTag::Chat,
        WorkStateTag::Idle,
        now,
    ));
    rows.push(row(
        "buddy-chat",
        WorkKindTag::Chat,
        WorkStateTag::Idle,
        now,
    ));
    rows.push(row(
        "fresh-worker",
        WorkKindTag::Subagent,
        WorkStateTag::Completed,
        now - 10,
    ));
    rows.push(row(
        "stale-worker",
        WorkKindTag::Subagent,
        WorkStateTag::Completed,
        now - 2 * HOUR_MS,
    ));
    let mut queued = row(
        "queued-worker",
        WorkKindTag::Subagent,
        WorkStateTag::Queued,
        1,
    );
    queued.chat_id = None;
    rows.push(queued);
    let worker_chats = HashMap::from([(
        "agent-queued-worker".to_owned(),
        "queued-worker-chat".to_owned(),
    )]);
    let excluded = HashSet::from(["buddy-chat".to_owned()]);

    let listed = rows_from_catalog(rows, &worker_chats, &excluded, now);
    let listed_ids = ids(&listed);
    assert_eq!(
        listed.len(),
        260 + 4,
        "old chats stay listed and addressable: {listed_ids:?}"
    );
    assert_eq!(
        &listed_ids[..2],
        ["busy", "queued-worker-chat"],
        "live work comes first, most recent first"
    );
    assert!(
        listed_ids.contains(&"queued-worker-chat"),
        "a queued worker is listed by its chat"
    );
    assert!(
        listed_ids.contains(&"board-worker"),
        "task-board workers are addressable"
    );
    assert!(listed_ids.contains(&"fresh-worker"));
    for hidden in [
        "planner",
        "closed",
        "cron_tick",
        "subchat-1",
        "collab-run-p0-t1",
        "buddy-chat",
        "stale-worker",
    ] {
        assert!(!listed_ids.contains(&hidden), "{hidden} must not be listed");
    }
    let worker = listed.iter().find(|row| row.id == "fresh-worker").unwrap();
    assert_eq!(worker.agent_id.as_deref(), Some("agent-fresh-worker"));
}

#[test]
fn details_need_access_to_the_agents_own_chat_not_an_ancestor() {
    let mut branch = row("branch", WorkKindTag::Chat, WorkStateTag::Idle, 1);
    branch.root_chat_id = Some("root".into());
    branch.parent_chat_id = Some("root".into());
    let mut listed = rows_from_catalog(vec![branch], &HashMap::new(), &HashSet::new(), 1);
    listed[0].alias = "fern-27".into();
    let row = &listed[0];

    let open = row.project(None);
    assert_eq!(open.id, "branch");
    assert_eq!(
        open.name, "fern-27",
        "the name is the alias, never the title"
    );
    assert_eq!(open.kind, "agent");
    assert_eq!(open.status, "idle");
    assert!(open
        .summary
        .as_deref()
        .unwrap()
        .contains("branch secret title"));
    assert_eq!(
        open.files.as_deref(),
        Some(&["src/branch.rs".to_owned(), "tests/branch.rs".to_owned()][..])
    );

    let ancestor_only = HashSet::from(["root".to_owned()]);
    let closed = row.project(Some(&ancestor_only));
    assert_eq!(closed.id, "branch");
    assert_eq!(closed.name, "fern-27");
    assert_eq!(closed.status, "idle");
    assert_eq!(closed.summary, None, "an ancestor's access opens nothing");
    assert_eq!(closed.files, None);

    let own = HashSet::from(["branch".to_owned()]);
    assert!(row.project(Some(&own)).summary.is_some());

    let transient = Agent {
        id: "collab:run-1:p0".into(),
        name: "claude · thread".into(),
        kind: "agent".into(),
        status: "running".into(),
        summary: Some("reading eval.py".into()),
        files: Some(vec!["eval.py".into()]),
    };
    let redacted = project_transient(transient.clone(), "chat-x", Some(&own));
    assert_eq!(redacted.summary, None);
    assert_eq!(redacted.files, None);
    assert_eq!(redacted.id, transient.id);
    assert_eq!(
        project_transient(transient.clone(), "chat-x", None),
        transient
    );
}

#[test]
fn thread_agent_ids_name_their_run() {
    assert_eq!(participant_run("collab:run-1:p0"), Some("run-1"));
    assert_eq!(participant_run("collab:a:b:p12"), Some("a:b"));
    for invalid in [
        "collab:run-1",
        "collab::p0",
        "collab:run-1:p",
        "collab:run-1:px",
        "run:1:0",
    ] {
        assert_eq!(participant_run(invalid), None, "{invalid}");
    }
}

#[test]
fn labels_choose_the_record_and_outcomes_follow_it() {
    assert_eq!(kind_of("note").unwrap(), None);
    for label in ["request", "challenge", "blocker"] {
        assert_eq!(kind_of(label).unwrap(), Some(MailKind::Request), "{label}");
    }
    for label in ["assignment", "review", "handoff"] {
        assert_eq!(
            kind_of(label).unwrap(),
            Some(MailKind::Assignment),
            "{label}"
        );
    }
    assert!(kind_of("order").is_err());
    let mut record = crate::chat::mail::MailRecord {
        id: "req-1".into(),
        kind: MailKind::Request,
        from_chat: "a".into(),
        to_chat: "b".into(),
        text: "t".into(),
        status: MailStatus::Open,
        created_at_ms: 0,
        updated_at_ms: 0,
        reply: None,
        from_work: None,
        to_work: None,
        label: None,
        from_agent: None,
        to_agent: None,
        from_alias: None,
        to_alias: None,
        from_actor: None,
        from_participant: None,
        to_participant: None,
        destination: None,
        conversation: None,
        in_reply_to: None,
        hops: 0,
        key: None,
        answered_by: None,
    };
    assert_eq!(status_of(&record, None).unwrap(), MailStatus::Replied);
    assert_eq!(
        status_of(&record, Some("declined")).unwrap(),
        MailStatus::Declined
    );
    assert!(status_of(&record, Some("done")).is_err());
    record.kind = MailKind::Assignment;
    assert_eq!(status_of(&record, None).unwrap(), MailStatus::Done);
    assert_eq!(
        status_of(&record, Some("accepted")).unwrap(),
        MailStatus::Accepted
    );
    assert_eq!(
        status_of(&record, Some("replied")).unwrap(),
        MailStatus::Replied
    );
}

#[test]
fn only_ordinary_chats_branches_and_task_workers_are_eligible() {
    let thread = crate::chat::types::ThreadParams::default();
    assert!(chat_eligible("chat", &thread));
    for id in ["cron_daily", "subchat-1", "collab-run-p0-t1"] {
        assert!(!chat_eligible(id, &thread), "{id}");
    }
    let mut buddy = thread.clone();
    buddy.mode = "buddy".into();
    assert!(!chat_eligible("chat", &buddy));
    let mut internal = thread.clone();
    internal.link_type = Some(crate::chat::trajectories::internal_trace_link_type(
        "verifier",
    ));
    assert!(!chat_eligible("chat", &internal));
    let mut branch = thread.clone();
    branch.parent_id = Some("root".into());
    branch.root_chat_id = Some("root".into());
    assert!(
        chat_eligible("chat", &branch),
        "branches and followers are addressable"
    );
    for (role, eligible) in [("planner", false), ("agent", true), ("linked", true)] {
        let mut task = thread.clone();
        task.task_meta = Some(refact_chat_api::TaskMeta {
            role: role.into(),
            ..Default::default()
        });
        assert_eq!(chat_eligible("chat", &task), eligible, "{role}");
    }
}

async fn app_with_project() -> (AppState, tempfile::TempDir, PathBuf) {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let app = AppState::from_gcx(gcx).await;
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    *app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
    (app, dir, root)
}

async fn project_chat(
    app: &AppState,
    chat_id: &str,
    root: &Path,
    f: impl FnOnce(&mut ChatSession),
) -> Arc<AMutex<ChatSession>> {
    let mut session = ChatSession::new(chat_id.to_owned());
    session.work_project_root = Some(root.to_path_buf());
    session.thread.title = format!("{chat_id} private title");
    session
        .queue_processor_running
        .store(true, Ordering::SeqCst);
    f(&mut session);
    let session = Arc::new(AMutex::new(session));
    app.chat
        .sessions
        .write()
        .await
        .insert(chat_id.to_owned(), session.clone());
    session
}

/// Mail that reached an idle chat, oldest first. An idle chat lands a delivery in its history at
/// once (nothing waits in its queue), so this reads the history.
async fn mail_in(session: &Arc<AMutex<ChatSession>>) -> Vec<String> {
    let session = session.lock().await;
    assert!(
        session.pending_deliveries.is_empty(),
        "an idle chat queues nothing"
    );
    session
        .messages
        .iter()
        .filter(|message| {
            message
                .extra
                .get("event")
                .is_some_and(|event| event["source"] == MAIL_SOURCE)
        })
        .map(|message| message.content.content_text_only())
        .collect()
}

/// Whether mail that landed since the last look asked the idle chat to start a turn. The request
/// is forgotten, as the turn it starts would, so the next look sees only later mail.
async fn woken(session: &Arc<AMutex<ChatSession>>) -> bool {
    let mut session = session.lock().await;
    let woken = session.delivery_wake_sources.contains("external");
    session.clear_delivery_wake_sources();
    woken
}

const MESSAGE: &str = "msg-1638";
const QUESTION: &str = "Which checkpoint are we evaluating?";

fn anchor() -> Value {
    json!({
        "kind": "code",
        "resource": format!("message:{MESSAGE}/code-0:abc123"),
        "revision": "r3",
        "selection": "L10-L20",
    })
}

fn no_workflow(
    _: &mut crate::chat::collaboration::types::Snapshot,
    _: &Actor,
    _: &Value,
) -> Result<Vec<(String, crate::chat::collaboration::types::InboxItem)>, String> {
    Err("no workflow in these tests".into())
}

/// The collaboration store of `app`'s project, where the store itself keeps it.
async fn store_file(app: &AppState) -> PathBuf {
    crate::chat::trajectories::get_trajectories_dir(app.gcx.clone())
        .await
        .unwrap()
        .parent()
        .unwrap()
        .join("collaboration")
        .join("collaboration.sqlite")
}

async fn with_store<T: Send + 'static>(
    app: &AppState,
    f: impl FnOnce(&Db) -> Result<T, String> + Send + 'static,
) -> T {
    let path = store_file(app).await;
    tokio::task::spawn_blocking(move || f(&Db::open(&path)?))
        .await
        .unwrap()
        .unwrap()
}

/// A thread Ask on `MESSAGE` of `chat_id` to the existing agent `agent`, committed exactly as the
/// store commits it (no runner is started), after a reply that was not previewed with it.
async fn stored_ask(
    app: &AppState,
    chat_id: &str,
    requester: &Actor,
    agent: &str,
) -> (Run, Thread) {
    let (chat, requester, agent) = (chat_id.to_owned(), requester.clone(), agent.to_owned());
    with_store(app, move |db| {
        let bob = Actor::user("acct-bob", "Bob");
        let roster = Roster {
            members: vec![requester.clone(), bob.clone()],
            agents: vec![Agent {
                id: agent.clone(),
                name: agent.clone(),
                kind: ACTOR_AGENT.into(),
                status: "idle".into(),
                ..Default::default()
            }],
        };
        let command = |actor: &Actor, cmd: Value| {
            let ctx = Ctx {
                chat_id: chat.clone(),
                actor: actor.clone(),
                cmd,
                roster: roster.clone(),
                validated: Some(MESSAGE.into()),
                frozen: None,
                reaction_digest: None,
                now: crate::chat::collaboration::runner::now_ms(),
                workflow: no_workflow,
            };
            db.with(|conn| execute(conn, &ctx))
        };
        command(
            &bob,
            json!({"type": "reply", "request_id": "aside", "message_id": MESSAGE,
                   "body": "private aside that was not previewed", "anchor": anchor()}),
        )?;
        let asked = command(
            &requester,
            json!({"type": "ask", "request_id": "ask", "message_id": MESSAGE,
                   "body": QUESTION, "agent_id": agent, "anchor": anchor()}),
        )?;
        asked
            .post
            .into_iter()
            .find_map(|post| match post {
                Post::Start {
                    run,
                    thread,
                    ..
                } => Some((run, thread)),
                _ => None,
            })
            .ok_or_else(|| "the ask started no run".to_owned())
    })
    .await
}

/// Ends `run` as a committed stop does (the runner's own withdrawal is a separate step).
async fn stop(app: &AppState, chat_id: &str, run: &Run) {
    let (chat, mut stopped) = (chat_id.to_owned(), run.clone());
    stopped.status = RUN_CANCELLED.into();
    with_store(app, move |db| {
        db.with(|conn| {
            apply_run_update(
                conn,
                &chat,
                &stopped,
                None,
                crate::chat::collaboration::runner::now_ms(),
            )
        })
        .map(|_| ())
    })
    .await
}

async fn stored(app: &AppState, chat_id: &str, run_id: &str) -> (Run, Thread) {
    crate::chat::collaboration::run(app, chat_id, run_id)
        .await
        .unwrap()
        .expect("the run is stored")
}

/// Bodies of the answers published for `record_id` in its discussion.
fn published(thread: &Thread, record_id: &str) -> Vec<String> {
    thread
        .replies
        .iter()
        .filter(|reply| reply.id == format!("mail-{record_id}"))
        .map(|reply| reply.body.clone())
        .collect()
}

struct Asked {
    app: AppState,
    _dir: tempfile::TempDir,
    root: PathBuf,
    expert: Arc<AMutex<ChatSession>>,
    owner: Actor,
    run: Run,
    thread: Thread,
}

/// The local owner asks chat-b (an idle New Chat) from a thread of chat-a; nothing is sent yet.
async fn asked(expert_setup: impl FnOnce(&mut ChatSession)) -> Asked {
    let (app, dir, root) = app_with_project().await;
    project_chat(&app, "chat-a", &root, |_| {}).await;
    let expert = project_chat(&app, "chat-b", &root, expert_setup).await;
    let owner = crate::chat::collaboration::http::local_owner();
    let (run, thread) = stored_ask(&app, "chat-a", &owner, "chat-b").await;
    Asked {
        app,
        _dir: dir,
        root,
        expert,
        owner,
        run,
        thread,
    }
}

impl Asked {
    async fn send(&self) -> Result<(), String> {
        request_agent(
            &self.app,
            "chat-a",
            &self.owner,
            self.run.clone(),
            self.thread.clone(),
            "chat-b",
        )
        .await
    }

    async fn records(&self) -> Vec<crate::chat::mail::MailRecord> {
        crate::chat::mail::for_run(&self.root, "chat-a", &self.run.id)
            .await
            .unwrap()
    }

    async fn answer(&self, text: &str) -> Result<AnswerReceipt, String> {
        let id = self.records().await[0].id.clone();
        answer(&self.app, &MailSender::chat("chat-b"), &id, None, text).await
    }
}

#[tokio::test]
async fn an_ask_to_an_existing_agent_sends_only_the_question_once_and_its_answer_completes_the_run()
{
    let asked = asked(|_| {}).await;
    asked.send().await.unwrap();
    // A retry or a restart reconciliation sends nothing new.
    asked.send().await.unwrap();
    reconcile_run(&asked.app, "chat-a", &asked.run, &asked.thread)
        .await
        .unwrap();
    let landed = mail_in(&asked.expert).await;
    assert_eq!(landed.len(), 1, "{landed:?}");
    let text = &landed[0];
    assert!(
        woken(&asked.expert).await,
        "a request wakes the idle expert"
    );
    assert!(
        text.starts_with(&format!(
            "[request from {} via thread on ",
            asked.owner.name
        )),
        "{text}"
    );
    assert!(text.contains(QUESTION));
    assert!(
        text.contains(MESSAGE) && text.contains("code-0:abc123"),
        "{text}"
    );
    assert!(text.contains("published in that discussion"), "{text}");
    assert!(
        !text.contains("private aside"),
        "only the previewed question is sent: {text}"
    );
    assert!(!text.contains("chat-a private title"), "{text}");
    let records = asked.records().await;
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.to_chat, "chat-b");
    assert_eq!(
        record.from_actor.as_ref().map(|a| a.id.as_str()),
        Some(asked.owner.id.as_str())
    );
    assert!(matches!(
        &record.destination,
        Some(MailDestination::Run { run_id, question_id, .. })
            if *run_id == asked.run.id && *question_id == asked.run.question_id
    ));

    let answered = asked.answer("checkpoint 27").await.unwrap();
    assert_eq!(
        answered.returned_to.as_deref(),
        Some("discussion"),
        "{}",
        answered.text()
    );
    let (done, thread) = stored(&asked.app, "chat-a", &asked.run.id).await;
    assert_eq!(done.status, RUN_COMPLETED);
    assert_eq!(published(&thread, &record.id), ["checkpoint 27"]);
    let reply = thread
        .replies
        .iter()
        .find(|reply| reply.id == format!("mail-{}", record.id))
        .unwrap();
    assert_eq!(
        reply.author,
        Actor::agent("chat-b", reply.author.name.clone())
    );
    let again = asked.answer("checkpoint 28").await.unwrap_err();
    assert!(again.contains("already replied"), "{again}");
    let (_, thread) = stored(&asked.app, "chat-a", &asked.run.id).await;
    assert_eq!(published(&thread, &record.id), ["checkpoint 27"]);
}

#[tokio::test]
async fn an_answer_after_its_run_stopped_is_refused_and_publishes_nothing() {
    let asked = asked(|_| {}).await;
    asked.send().await.unwrap();
    let id = asked.records().await[0].id.clone();
    // Stopped by another engine: this one never withdrew the request.
    stop(&asked.app, "chat-a", &asked.run).await;
    let stale = asked.answer("checkpoint 27").await.unwrap_err();
    assert!(stale.contains("no longer needs an answer"), "{stale}");
    let closed = crate::chat::mail::get(&asked.root, &id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(closed.status, MailStatus::Withdrawn);
    assert_eq!(closed.reply, None);
    let (run, thread) = stored(&asked.app, "chat-a", &asked.run.id).await;
    assert_eq!(run.status, RUN_CANCELLED);
    assert!(published(&thread, &id).is_empty());
}

#[tokio::test]
async fn a_request_whose_run_stopped_before_it_was_sent_is_never_sent() {
    let asked = asked(|_| {}).await;
    stop(&asked.app, "chat-a", &asked.run).await;
    // The runner's stop finds nothing to withdraw yet.
    assert!(!withdraw_run(&asked.app, "chat-a", &asked.run.id)
        .await
        .unwrap());
    // The delayed send still carries the run as it was when the Ask started.
    assert_eq!(asked.run.status, RUN_RUNNING);
    asked.send().await.unwrap();
    assert!(mail_in(&asked.expert).await.is_empty());
    assert!(!woken(&asked.expert).await, "nothing wakes the expert");
    assert!(asked.records().await.is_empty(), "nothing was recorded");
}

#[tokio::test]
async fn a_stop_while_the_request_is_being_recorded_sends_nothing() {
    let asked = asked(|_| {}).await;
    let hook = Arc::new((tokio::sync::Notify::new(), tokio::sync::Notify::new()));
    let sending = {
        let (app, owner, run, thread) = (
            asked.app.clone(),
            asked.owner.clone(),
            asked.run.clone(),
            asked.thread.clone(),
        );
        tokio::spawn(super::post::AFTER_RECORD.scope(hook.clone(), async move {
            request_agent(&app, "chat-a", &owner, run, thread, "chat-b").await
        }))
    };
    hook.0.notified().await;
    assert_eq!(asked.records().await.len(), 1, "the request is recorded");
    stop(&asked.app, "chat-a", &asked.run).await;
    // The runner's stop waits for the send in flight.
    let stopping = {
        let (app, run_id) = (asked.app.clone(), asked.run.id.clone());
        tokio::spawn(async move { withdraw_run(&app, "chat-a", &run_id).await })
    };
    hook.1.notify_one();
    sending.await.unwrap().unwrap();
    assert!(
        !stopping.await.unwrap().unwrap(),
        "the send closed its own record"
    );
    assert!(mail_in(&asked.expert).await.is_empty());
    assert!(!woken(&asked.expert).await, "nothing wakes the expert");
    let records = asked.records().await;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].status, MailStatus::Withdrawn);
}

#[tokio::test]
async fn a_queued_request_is_taken_back_when_its_run_stops() {
    // The expert is mid-turn: mail waits in its queue.
    let asked = asked(|session| session.turn_depth = 1).await;
    asked.send().await.unwrap();
    {
        let session = asked.expert.lock().await;
        assert_eq!(session.pending_deliveries.len(), 1);
        assert!(session.pending_deliveries[0].wake);
    }
    stop(&asked.app, "chat-a", &asked.run).await;
    assert!(withdraw_run(&asked.app, "chat-a", &asked.run.id)
        .await
        .unwrap());
    // Taken back before it landed: it never lands or wakes the expert, and nothing else is sent.
    assert!(mail_in(&asked.expert).await.is_empty());
    assert!(!woken(&asked.expert).await);
    assert_eq!(asked.records().await[0].status, MailStatus::Withdrawn);
}

#[tokio::test]
async fn a_requester_who_lost_access_gets_nothing_sent() {
    let (app, _dir, root) = app_with_project().await;
    project_chat(&app, "chat-a", &root, |_| {}).await;
    let expert = project_chat(&app, "chat-b", &root, |_| {}).await;
    // An account without access to chat-a (here: not the owner of a single-user engine).
    let revoked = Actor::user("acct-revoked", "Revoked");
    let (run, thread) = stored_ask(&app, "chat-a", &revoked, "chat-b").await;
    let refused = request_agent(&app, "chat-a", &revoked, run.clone(), thread, "chat-b")
        .await
        .unwrap_err();
    assert!(
        refused.contains("can no longer open this chat"),
        "{refused}"
    );
    assert!(mail_in(&expert).await.is_empty());
    assert!(!woken(&expert).await);
    assert!(crate::chat::mail::for_run(&root, "chat-a", &run.id)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn only_the_recipient_answers_and_a_stopped_run_takes_no_answer() {
    let asked = asked(|_| {}).await;
    project_chat(&asked.app, "chat-c", &asked.root, |_| {}).await;
    asked.send().await.unwrap();
    assert!(
        woken(&asked.expert).await,
        "the request wakes the idle expert"
    );
    let id = asked.records().await[0].id.clone();
    let spoof = answer(&asked.app, &MailSender::chat("chat-c"), &id, None, "forged")
        .await
        .unwrap_err();
    assert!(spoof.contains("only the recipient"), "{spoof}");
    let not_yours = withdraw(&asked.app, &MailSender::chat("chat-a"), &id)
        .await
        .unwrap_err();
    assert!(not_yours.contains("belongs to a discussion"), "{not_yours}");

    stop(&asked.app, "chat-a", &asked.run).await;
    assert!(withdraw_run(&asked.app, "chat-a", &asked.run.id)
        .await
        .unwrap());
    assert!(
        !withdraw_run(&asked.app, "chat-a", &asked.run.id)
            .await
            .unwrap(),
        "withdrawing twice is a no-op"
    );
    let landed = mail_in(&asked.expert).await;
    assert_eq!(landed.len(), 2, "{landed:?}");
    assert!(landed[1].starts_with("[withdrawn by "), "{}", landed[1]);
    assert!(!woken(&asked.expert).await, "a withdrawal starts no turn");
    let late = asked.answer("too late").await.unwrap_err();
    assert!(late.contains("no longer needs an answer"), "{late}");
    let (_, thread) = stored(&asked.app, "chat-a", &asked.run.id).await;
    assert!(published(&thread, &id).is_empty());
}

/// An answer recorded while the store could not take it: the run still waits.
async fn unpublished_answer() -> (Asked, String) {
    let asked = asked(|_| {}).await;
    asked.send().await.unwrap();
    let id = asked.records().await[0].id.clone();
    let kept = super::post::FAIL_PUBLISH
        .scope(std::cell::Cell::new(true), asked.answer("checkpoint 27"))
        .await
        .unwrap();
    assert!(
        kept.not_delivered
            .as_deref()
            .is_some_and(|why| why.contains("stays recorded")),
        "{}",
        kept.text()
    );
    assert_eq!(kept.record.status, MailStatus::Replied);
    assert_eq!(kept.record.reply.as_deref(), Some("checkpoint 27"));
    let (run, thread) = stored(&asked.app, "chat-a", &asked.run.id).await;
    assert_eq!(run.status, RUN_RUNNING, "nothing was published");
    assert!(published(&thread, &id).is_empty());
    (asked, id)
}

#[tokio::test]
async fn a_failed_publication_is_published_on_the_next_look_at_the_discussion_once() {
    let (asked, id) = unpublished_answer().await;
    // Reading the discussion builds its roster, which publishes the recorded answer before it
    // returns; no one answers again and nothing restarts.
    agents(&asked.app, "chat-a", &asked.owner).await;
    let (done, thread) = stored(&asked.app, "chat-a", &asked.run.id).await;
    assert_eq!(done.status, RUN_COMPLETED);
    assert!(run_status_terminal(&done.status));
    assert_eq!(published(&thread, &id), ["checkpoint 27"]);
    // Later looks and a restart reconciliation publish nothing more.
    agents(&asked.app, "chat-a", &asked.owner).await;
    reconcile_run(&asked.app, "chat-a", &done, &thread)
        .await
        .unwrap();
    let (_, thread) = stored(&asked.app, "chat-a", &asked.run.id).await;
    assert_eq!(published(&thread, &id), ["checkpoint 27"]);
}

#[tokio::test]
async fn answering_again_after_a_failed_publication_publishes_the_recorded_answer() {
    let (asked, id) = unpublished_answer().await;
    let again = asked.answer("a different answer").await.unwrap();
    assert_eq!(
        again.returned_to.as_deref(),
        Some("discussion"),
        "{}",
        again.text()
    );
    let (done, thread) = stored(&asked.app, "chat-a", &asked.run.id).await;
    assert_eq!(done.status, RUN_COMPLETED);
    assert_eq!(
        published(&thread, &id),
        ["checkpoint 27"],
        "the recorded answer, never another"
    );
}

#[tokio::test]
async fn restart_reconciliation_publishes_a_recorded_answer() {
    let (asked, id) = unpublished_answer().await;
    let (run, thread) = stored(&asked.app, "chat-a", &asked.run.id).await;
    reconcile_run(&asked.app, "chat-a", &run, &thread)
        .await
        .unwrap();
    let (done, thread) = stored(&asked.app, "chat-a", &asked.run.id).await;
    assert_eq!(done.status, RUN_COMPLETED);
    assert_eq!(published(&thread, &id), ["checkpoint 27"]);
    assert_eq!(
        mail_in(&asked.expert).await.len(),
        1,
        "reconciliation sent no second request"
    );
}

/// The request as `request_agent` records it when it is sent, answering `question_id` of `run`.
async fn recorded_request(root: &Path, run: &Run, asker: &Actor, question_id: &str) -> String {
    let mut new = crate::chat::mail::NewMail::new(MailKind::Request, "chat-a", "chat-b", QUESTION);
    new.label = Some("request".into());
    new.from_actor = Some(asker.clone());
    new.destination = Some(MailDestination::Run {
        chat_id: "chat-a".into(),
        run_id: run.id.clone(),
        thread_id: run.thread_id.clone(),
        question_id: question_id.to_owned(),
    });
    new.key = Some(format!("run:{}", run.id));
    crate::chat::mail::submit(root, new)
        .await
        .unwrap()
        .record
        .id
}

/// A request sent while its asker could open chat-a; the asker has lost access since (here: an
/// account that is not the owner of a single-user engine).
async fn sent_before_revocation() -> (AppState, tempfile::TempDir, PathBuf, Run, String) {
    let (app, dir, root) = app_with_project().await;
    project_chat(&app, "chat-a", &root, |_| {}).await;
    project_chat(&app, "chat-b", &root, |_| {}).await;
    let revoked = Actor::user("acct-revoked", "Revoked");
    let (run, _) = stored_ask(&app, "chat-a", &revoked, "chat-b").await;
    let id = recorded_request(&root, &run, &revoked, &run.question_id).await;
    (app, dir, root, run, id)
}

fn assert_failed_unanswered(run: &Run, thread: &Thread, id: &str) {
    assert_eq!(run.status, RUN_FAILED);
    assert!(
        run.detail
            .as_deref()
            .is_some_and(|detail| detail.contains("no longer has access")),
        "{run:?}"
    );
    assert!(
        published(thread, id).is_empty(),
        "the answer was not published"
    );
}

#[tokio::test]
async fn an_answer_for_an_asker_who_lost_access_is_not_published_and_the_run_fails() {
    let (app, _dir, root, run, id) = sent_before_revocation().await;
    let kept = answer(
        &app,
        &MailSender::chat("chat-b"),
        &id,
        None,
        "checkpoint 27",
    )
    .await
    .unwrap();
    assert_eq!(kept.returned_to, None);
    assert!(
        kept.not_delivered
            .as_deref()
            .is_some_and(|why| why.contains("no longer has access")),
        "{}",
        kept.text()
    );
    let (stored_run, thread) = stored(&app, "chat-a", &run.id).await;
    assert_failed_unanswered(&stored_run, &thread, &id);
    let record = crate::chat::mail::get(&root, &id).await.unwrap().unwrap();
    assert_eq!(
        record.status,
        MailStatus::Replied,
        "the answer stays recorded"
    );
    let again = answer(
        &app,
        &MailSender::chat("chat-b"),
        &id,
        None,
        "checkpoint 27",
    )
    .await
    .unwrap_err();
    assert!(again.contains("already replied"), "{again}");
    let (_, thread) = stored(&app, "chat-a", &run.id).await;
    assert!(published(&thread, &id).is_empty());
}

#[tokio::test]
async fn an_unreadable_access_check_publishes_nothing_and_keeps_the_answer_for_later() {
    let asked = asked(|_| {}).await;
    asked.send().await.unwrap();
    let id = asked.records().await[0].id.clone();
    let kept = super::post::ACCESS_UNREADABLE
        .scope(std::cell::Cell::new(true), asked.answer("checkpoint 27"))
        .await
        .unwrap();
    assert!(
        kept.not_delivered
            .as_deref()
            .is_some_and(|why| why.contains("stays recorded")),
        "{}",
        kept.text()
    );
    let (run, thread) = stored(&asked.app, "chat-a", &asked.run.id).await;
    assert_eq!(
        run.status, RUN_RUNNING,
        "fails closed: nothing was published"
    );
    assert!(published(&thread, &id).is_empty());
    // Once access reads again (the asker still has it), the next look publishes it.
    agents(&asked.app, "chat-a", &asked.owner).await;
    let (done, thread) = stored(&asked.app, "chat-a", &asked.run.id).await;
    assert_eq!(done.status, RUN_COMPLETED);
    assert_eq!(published(&thread, &id), ["checkpoint 27"]);
}

#[tokio::test]
async fn recovering_an_answer_after_its_asker_lost_access_fails_the_run_without_it() {
    let (app, _dir, _root, run, id) = sent_before_revocation().await;
    // Answered while access could not be read: kept for a later look.
    let kept = super::post::ACCESS_UNREADABLE
        .scope(
            std::cell::Cell::new(true),
            answer(
                &app,
                &MailSender::chat("chat-b"),
                &id,
                None,
                "checkpoint 27",
            ),
        )
        .await
        .unwrap();
    assert!(
        kept.not_delivered
            .as_deref()
            .is_some_and(|why| why.contains("stays recorded")),
        "{}",
        kept.text()
    );
    assert_eq!(stored(&app, "chat-a", &run.id).await.0.status, RUN_RUNNING);
    // The next look reads access again: the asker lost it, so the run fails unanswered.
    agents(
        &app,
        "chat-a",
        &crate::chat::collaboration::http::local_owner(),
    )
    .await;
    let (stored_run, thread) = stored(&app, "chat-a", &run.id).await;
    assert_failed_unanswered(&stored_run, &thread, &id);
}

#[tokio::test]
async fn restart_reconciliation_after_its_asker_lost_access_fails_the_run_without_the_answer() {
    let (app, _dir, root, run, id) = sent_before_revocation().await;
    // Answered, then the engine stopped before publishing.
    crate::chat::mail::answer(
        &root,
        &id,
        MailStatus::Replied,
        Some("checkpoint 27".into()),
        Some("chat-b".into()),
        |_| Ok(()),
    )
    .await
    .unwrap();
    let (open, thread) = stored(&app, "chat-a", &run.id).await;
    reconcile_run(&app, "chat-a", &open, &thread).await.unwrap();
    let (stored_run, thread) = stored(&app, "chat-a", &run.id).await;
    assert_failed_unanswered(&stored_run, &thread, &id);
}

#[tokio::test]
async fn mail_that_does_not_match_its_runs_question_is_never_published() {
    let asked = asked(|_| {}).await;
    let id = recorded_request(
        &asked.root,
        &asked.run,
        &asked.owner,
        "rep-another-question",
    )
    .await;
    let refused = answer(
        &asked.app,
        &MailSender::chat("chat-b"),
        &id,
        None,
        "checkpoint 27",
    )
    .await
    .unwrap();
    assert!(
        refused
            .not_delivered
            .as_deref()
            .is_some_and(|why| why.contains("does not match")),
        "{}",
        refused.text()
    );
    let (run, thread) = stored(&asked.app, "chat-a", &asked.run.id).await;
    assert_eq!(run.status, RUN_RUNNING, "the run is untouched");
    assert!(published(&thread, &id).is_empty());
}

#[tokio::test]
async fn an_assignment_to_an_agent_is_sent_once_and_attributed_to_its_author() {
    let (app, _dir, root) = app_with_project().await;
    project_chat(&app, "chat-a", &root, |_| {}).await;
    let reviewer = project_chat(&app, "chat-b", &root, |_| {}).await;
    let assignment = Assignment {
        id: "asg-collab-1".into(),
        message_id: "msg-1".into(),
        anchor: None,
        body: "Review the loader change".into(),
        author: Actor::user("acct-alice", "Alice"),
        assignee: Actor::agent("chat-b", "wren-04"),
        kind: "review".into(),
        status: "open".into(),
        created_at_ms: 1,
        reply: None,
    };
    dispatch_assignment(&app, "chat-a", assignment.clone())
        .await
        .unwrap();
    dispatch_assignment(&app, "chat-a", assignment)
        .await
        .unwrap();
    let landed = mail_in(&reviewer).await;
    assert_eq!(
        landed.len(),
        1,
        "an outbox retry sends nothing new: {landed:?}"
    );
    assert!(
        landed[0].starts_with("[review from Alice via "),
        "{}",
        landed[0]
    );
    assert!(landed[0].contains("outcome=\"accepted\""), "{}", landed[0]);
    assert!(
        woken(&reviewer).await,
        "an assignment wakes the idle reviewer"
    );
    let records = crate::chat::mail::all(&root).await.unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].label(), "review");
    assert!(matches!(
        &records[0].destination,
        Some(MailDestination::Assignment { assignment_id, .. }) if assignment_id == "asg-collab-1"
    ));
}

/// An assignment on `MESSAGE` from `owner` of chat-a to agent chat-b about the previewed
/// `anchor()`, committed by the real workflow exactly as the store commits it.
async fn stored_assignment(app: &AppState, owner: &Actor) -> Assignment {
    let owner = owner.clone();
    with_store(app, move |db| {
        let ctx = Ctx {
            chat_id: "chat-a".into(),
            actor: owner.clone(),
            cmd: json!({"type": "assign", "request_id": "assign", "message_id": MESSAGE,
                        "body": "Review the loader change", "assignee_id": "chat-b",
                        "kind": "review", "anchor": anchor()}),
            roster: Roster {
                members: vec![owner],
                agents: vec![Agent {
                    id: "chat-b".into(),
                    name: "chat-b".into(),
                    kind: ACTOR_AGENT.into(),
                    status: "idle".into(),
                    ..Default::default()
                }],
            },
            validated: Some(MESSAGE.into()),
            frozen: None,
            reaction_digest: None,
            now: crate::chat::collaboration::runner::now_ms(),
            workflow: crate::chat::collaboration::workflow::apply,
        };
        db.with(|conn| execute(conn, &ctx))?
            .post
            .into_iter()
            .find_map(|post| match post {
                Post::Dispatch {
                    assignment, ..
                } => Some(assignment),
                _ => None,
            })
            .ok_or_else(|| "the assignment was not dispatched".to_owned())
    })
    .await
}

/// `(author kind, body)` of every reply in the only discussion of chat-a.
async fn discussion(app: &AppState, owner: &Actor) -> (Thread, Vec<(String, String)>) {
    let snapshot = crate::chat::collaboration::snapshot(app, "chat-a", owner)
        .await
        .unwrap();
    assert_eq!(snapshot.threads.len(), 1, "{:?}", snapshot.threads);
    let thread = snapshot.threads[0].clone();
    let replies = thread
        .replies
        .iter()
        .map(|reply| (reply.author.kind.clone(), reply.body.clone()))
        .collect();
    (thread, replies)
}

#[tokio::test]
async fn an_agent_answer_to_an_assignment_is_published_once_in_its_typed_discussion() {
    let (app, _dir, root) = app_with_project().await;
    let source = project_chat(&app, "chat-a", &root, |_| {}).await;
    let reviewer = project_chat(&app, "chat-b", &root, |_| {}).await;
    let owner = crate::chat::collaboration::http::local_owner();
    let assignment = stored_assignment(&app, &owner).await;
    dispatch_assignment(&app, "chat-a", assignment.clone())
        .await
        .unwrap();
    let landed = mail_in(&reviewer).await;
    assert_eq!(landed.len(), 1, "{landed:?}");
    assert!(
        landed[0].contains(&format!(
            "about code message:{MESSAGE}/code-0:abc123 at revision r3 (selection: L10-L20)"
        )),
        "the previewed anchor is sent: {}",
        landed[0]
    );
    let mail_id = crate::chat::mail::all(&root).await.unwrap()[0].id.clone();

    // Mail's default answer completes the assignment and is its reply in the typed thread.
    let answered = answer(
        &app,
        &MailSender::chat("chat-b"),
        &mail_id,
        None,
        "Looks right",
    )
    .await
    .unwrap();
    assert_eq!(
        answered.returned_to.as_deref(),
        Some("assignment"),
        "{}",
        answered.text()
    );
    let snapshot = crate::chat::collaboration::snapshot(&app, "chat-a", &owner)
        .await
        .unwrap();
    assert_eq!(snapshot.assignments[0].status, "done");
    assert_eq!(
        snapshot.assignments[0].reply.as_deref(),
        Some("Looks right")
    );
    let (thread, replies) = discussion(&app, &owner).await;
    assert_eq!(thread.anchor, assignment.anchor);
    assert_eq!(replies, [("agent".to_owned(), "Looks right".to_owned())]);
    assert_eq!(thread.replies[0].author.id, "chat-b");

    // Answering again publishes nothing more, and the source chat is never woken.
    let again = answer(
        &app,
        &MailSender::chat("chat-b"),
        &mail_id,
        None,
        "Looks right",
    )
    .await
    .unwrap_err();
    assert!(again.contains("already done"), "{again}");
    assert_eq!(discussion(&app, &owner).await.1.len(), 1);
    assert!(mail_in(&source).await.is_empty());
    assert!(!woken(&source).await, "the source chat is not woken");
}

#[tokio::test]
async fn an_oversized_assignment_answer_does_not_close_mail_or_prevent_a_shorter_answer() {
    use crate::chat::collaboration::workflow::MAX_BODY_CHARS;

    let (app, _dir, root) = app_with_project().await;
    project_chat(&app, "chat-a", &root, |_| {}).await;
    project_chat(&app, "chat-b", &root, |_| {}).await;
    let owner = crate::chat::collaboration::http::local_owner();
    let assignment = stored_assignment(&app, &owner).await;
    dispatch_assignment(&app, "chat-a", assignment)
        .await
        .unwrap();
    let id = crate::chat::mail::all(&root).await.unwrap()[0].id.clone();
    let sender = MailSender::chat("chat-b");
    let body = "ä".repeat(MAX_BODY_CHARS);
    let refused = answer(&app, &sender, &id, None, &format!("{body}!"))
        .await
        .unwrap_err();
    assert!(refused.contains(&MAX_BODY_CHARS.to_string()), "{refused}");
    let record = crate::chat::mail::get(&root, &id).await.unwrap().unwrap();
    assert_eq!(record.status, MailStatus::Open);
    assert!(record.reply.is_none());
    assert!(discussion(&app, &owner).await.1.is_empty());

    let sent = answer(&app, &sender, &id, None, &body).await.unwrap();
    assert_eq!(sent.returned_to.as_deref(), Some("assignment"));
    assert_eq!(discussion(&app, &owner).await.1, [("agent".into(), body)]);
}

async fn recorded_assignment(app: &AppState, root: &Path, owner: &Actor) -> String {
    project_chat(app, "chat-a", root, |_| {}).await;
    project_chat(app, "chat-b", root, |_| {}).await;
    let assignment = stored_assignment(app, owner).await;
    dispatch_assignment(app, "chat-a", assignment)
        .await
        .unwrap();
    let mail_id = crate::chat::mail::all(root).await.unwrap()[0].id.clone();
    assert!(discussion(app, owner).await.1.is_empty());
    // The answer reached the mail, but recording it on the assignment did not happen.
    crate::chat::mail::answer(
        root,
        &mail_id,
        MailStatus::Done,
        Some("Recorded answer".into()),
        Some("chat-b".into()),
        |_| Ok(()),
    )
    .await
    .unwrap();
    mail_id
}

#[tokio::test]
async fn opening_the_discussion_recovers_its_stored_assignment_answer_once_without_another_turn() {
    let (app, _dir, root) = app_with_project().await;
    let owner = crate::chat::collaboration::http::local_owner();
    recorded_assignment(&app, &root, &owner).await;
    let snapshot = crate::chat::collaboration::snapshot(&app, "chat-a", &owner)
        .await
        .unwrap();
    assert_eq!(snapshot.assignments[0].status, "done");
    assert_eq!(
        snapshot.assignments[0].reply.as_deref(),
        Some("Recorded answer")
    );
    let thread = &snapshot.threads[0];
    assert_eq!(thread.replies.len(), 1);
    assert_eq!(thread.replies[0].author.id, "chat-b");
    assert_eq!(thread.replies[0].body, "Recorded answer");
    assert_eq!(discussion(&app, &owner).await.0, *thread);
}

#[tokio::test]
async fn an_assignment_answer_kept_only_on_its_mail_is_recorded_when_answered_again() {
    let (app, _dir, root) = app_with_project().await;
    let owner = crate::chat::collaboration::http::local_owner();
    let mail_id = recorded_assignment(&app, &root, &owner).await;

    let recovered = answer(
        &app,
        &MailSender::chat("chat-b"),
        &mail_id,
        Some("done"),
        "Another text",
    )
    .await
    .unwrap();
    assert_eq!(
        recovered.returned_to.as_deref(),
        Some("assignment"),
        "{}",
        recovered.text()
    );
    assert!(recovered.text().contains("earlier recorded answer"));
    assert_eq!(
        discussion(&app, &owner).await.1,
        [("agent".to_owned(), "Recorded answer".to_owned())],
        "the recorded answer is the answer"
    );
    let again = answer(
        &app,
        &MailSender::chat("chat-b"),
        &mail_id,
        Some("done"),
        "Recorded answer",
    )
    .await
    .unwrap_err();
    assert!(again.contains("already done"), "{again}");
    assert_eq!(discussion(&app, &owner).await.1.len(), 1);
}

#[tokio::test]
async fn a_new_chat_and_a_replaced_session_are_visible_without_expiring_the_directory() {
    let (app, _dir, root) = app_with_project().await;
    let viewer = Actor::agent("chat-a", "self");
    project_chat(&app, "chat-a", &root, |_| {}).await;
    assert!(agents(&app, "chat-a", &viewer).await.is_empty());
    project_chat(&app, "chat-b", &root, |_| {}).await;
    let listed = agents(&app, "chat-a", &viewer).await;
    assert!(
        listed.iter().any(|agent| agent.id == "chat-b"),
        "{listed:?}"
    );
    project_chat(&app, "chat-b", &root, |s| s.thread.mode = "buddy".into()).await;
    assert!(!agents(&app, "chat-a", &viewer)
        .await
        .iter()
        .any(|agent| agent.id == "chat-b"));
}

#[tokio::test]
async fn the_directory_lists_project_agents_and_shows_details_only_with_access() {
    let (app, _dir, root) = app_with_project().await;
    let (_other_dir, other_root) = {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        (dir, root)
    };
    project_chat(&app, "chat-a", &root, |_| {}).await;
    project_chat(&app, "chat-b", &root, |_| {}).await;
    project_chat(&app, "chat-buddy", &root, |s| {
        s.thread.mode = "buddy".into()
    })
    .await;
    project_chat(&app, "chat-foreign", &other_root, |_| {}).await;

    let as_agent = agents(&app, "chat-a", &Actor::agent("chat-a", "self")).await;
    let ids: Vec<&str> = as_agent.iter().map(|agent| agent.id.as_str()).collect();
    assert!(ids.contains(&"chat-b"), "{ids:?}");
    assert!(
        !ids.contains(&"chat-a"),
        "the viewing chat's own agent is not listed"
    );
    assert!(!ids.contains(&"chat-buddy"), "buddy chats are not agents");
    assert!(
        !ids.contains(&"chat-foreign"),
        "another project's chats are not listed"
    );
    let peer = as_agent.iter().find(|agent| agent.id == "chat-b").unwrap();
    let alias = crate::chat::alias::alias_for(&root, "chat-b")
        .await
        .unwrap();
    assert_eq!(peer.name, alias);
    assert!(
        peer.summary
            .as_deref()
            .is_some_and(|s| s.contains("chat-b private title")),
        "agents see work summaries: {peer:?}"
    );

    let stranger = agents(&app, "chat-a", &Actor::user("acct-stranger", "stranger")).await;
    let peer = stranger.iter().find(|agent| agent.id == "chat-b").unwrap();
    assert_eq!(peer.name, alias, "every member discovers the identity");
    assert_eq!(
        peer.summary, None,
        "a member without access sees no title or summary"
    );
    assert_eq!(peer.files, None);

    let listed = list(&app, &MailSender::chat("chat-b")).await.unwrap();
    assert!(listed.iter().any(|agent| agent.id == "chat-a"));
    assert!(!listed.iter().any(|agent| agent.id == "chat-b"));
}
