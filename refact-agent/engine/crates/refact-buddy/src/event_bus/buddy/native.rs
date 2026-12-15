use crate::buddy::slot::BuddySlotExt;
use std::future::pending;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use futures::{stream::FuturesUnordered, StreamExt};
use refact_runtime_api::event_bus::{GapReason, Topic};
use tokio::sync::{broadcast::error::RecvError, futures::OwnedNotified, mpsc, watch};
use tokio_util::sync::CancellationToken;
use tokio::time::Instant;

use super::common::{shutdown, weak, TopicWriter, COALESCE};
use crate::app_state::AppState;
use crate::global_context::GlobalContext;
use crate::http::routers::v1::{
    buddy_attention, buddy_decisions, buddy_native_approvals, buddy_native_work,
};

const TOPICS: [Topic; 4] = [
    Topic::BuddyWork,
    Topic::BuddyAttention,
    Topic::BuddyDecisions,
    Topic::BuddyApprovals,
];

async fn wait_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => pending().await,
    }
}

type CommitNotices = Vec<Pin<Box<OwnedNotified>>>;

async fn watch_commits(
    mut batches: mpsc::Receiver<CommitNotices>,
    changed: watch::Sender<()>,
    stop: CancellationToken,
) {
    let mut waiting = FuturesUnordered::new();
    loop {
        tokio::select! {
            _ = stop.cancelled() => return,
            _ = waiting.next(), if !waiting.is_empty() => { changed.send_replace(()); }
            batch = batches.recv() => match batch {
                Some(batch) => waiting = batch.into_iter().collect(),
                None => return,
            },
        }
    }
}

pub(super) fn start(gcx: &Arc<GlobalContext>) {
    let stopped = gcx.client_state.cancellation();
    let weak = weak(gcx);
    let mut changes = gcx.chat_sessions.1.activity.subscribe_native();
    let mut agents = gcx.agents.subscribe_revisions();
    let mut approvals = gcx.agent_approvals.subscribe_revisions();
    let mut trajectory = gcx.trajectory_events_tx.as_ref().map(|tx| tx.subscribe());
    let mut workspace = gcx.workspace_changed_tx.as_ref().map(|tx| tx.subscribe());
    let mut buddy = gcx.buddy_events_tx.as_ref().map(|tx| tx.subscribe());
    let (commit_tx, mut commit_rx) = watch::channel(());
    let (notices_tx, notices_rx) = mpsc::channel(1);
    let tasks = crate::buddy::slot::bus_tasks(&gcx.buddy);
    tasks.spawn(watch_commits(notices_rx, commit_tx, stopped.clone()));
    tasks.spawn(async move {
        let writers = TOPICS.map(TopicWriter::new);
        let mut previous_root: Option<String> = None;
        let mut seen_buddy_root = None;
        let mut dirty_at = Some(Instant::now());
        let mut expiry = None;
        loop {
            tokio::select! {
                biased;
                _ = stopped.cancelled() => return,
                result = async { match &mut workspace { Some(rx) => rx.recv().await, None => pending().await } } => {
                    if matches!(result, Err(RecvError::Closed)) { workspace = None; continue; }
                    // Fence any old root data before the debounce window begins.
                    if let Some(gcx) = weak.upgrade() {
                        for writer in &writers { writer.reset(&gcx, GapReason::EpochChanged); }
                    }
                    previous_root = None;
                }
                result = async { match &mut buddy { Some(rx) => rx.recv().await, None => pending().await } } => {
                    if matches!(result, Err(RecvError::Closed)) { buddy = None; continue; }
                    let Some(gcx) = weak.upgrade() else { return };
                    let current = tokio::select! {
                        _ = stopped.cancelled() => return,
                        buddy = gcx.buddy.service().lock() => buddy.as_ref().map(|service| service.project_root.clone()),
                    };
                    if matches!(result, Err(RecvError::Lagged(_))) {
                        for writer in &writers { writer.reset(&gcx, GapReason::SourceLag); }
                    } else if seen_buddy_root == current {
                        continue;
                    } else if previous_root.take().is_some() {
                        for writer in &writers { writer.reset(&gcx, GapReason::EpochChanged); }
                    }
                    seen_buddy_root = current;
                }
                result = async { match &mut trajectory { Some(rx) => rx.recv().await, None => pending().await } } => {
                    match result {
                        Err(RecvError::Closed) => { trajectory = None; continue; }
                        Err(RecvError::Lagged(_)) => {
                            let Some(gcx) = weak.upgrade() else { return };
                            for writer in &writers { writer.reset(&gcx, GapReason::SourceLag); }
                        }
                        Ok(event) if event.event_type != "updated" || event.updated_at.is_none() || event.total_tokens.is_none() => continue,
                        _ => {},
                    }
                }
                _ = commit_rx.changed() => {},
                result = changes.changed() => if result.is_err() { return; },
                result = agents.changed() => if result.is_err() { return; },
                result = approvals.changed() => if result.is_err() { return; },
                _ = wait_until(expiry) => expiry = None,
                _ = wait_until(dirty_at) => {
                    let Some(gcx) = weak.upgrade() else { return };
                    if shutdown(&gcx) { return; }
                    dirty_at = None;
                    let result = tokio::select! {
                        _ = stopped.cancelled() => return,
                        result = async {
                            seen_buddy_root = gcx.buddy.service().lock().await.as_ref().map(|service| service.project_root.clone());
                            rebuild(&gcx, &writers, &mut previous_root).await
                        } => result,
                    };
                    if notices_tx.send(result.commit_notices).await.is_err() { return; }
                    expiry = result.expiry.map(|at| {
                        let now = crate::agents::approval::now_ms();
                        Instant::now() + Duration::from_millis(at.saturating_sub(now))
                    });
                    continue;
                }
            }
            dirty_at.get_or_insert_with(|| Instant::now() + COALESCE);
        }
    });
}

#[derive(Default)]
struct Rebuild {
    expiry: Option<u64>,
    commit_notices: CommitNotices,
}

async fn rebuild(
    gcx: &Arc<GlobalContext>,
    writers: &[TopicWriter; 4],
    previous_root: &mut Option<String>,
) -> Rebuild {
    let app = AppState::from_gcx(gcx.clone()).await;
    let root = buddy_decisions::decision_root(&app)
        .await
        .unwrap_or_default();
    if previous_root
        .as_ref()
        .is_some_and(|previous| *previous != root)
    {
        for writer in writers {
            writer.reset(gcx, GapReason::EpochChanged);
        }
    }
    let work = buddy_native_work::build_native_work(&app, &root).await;
    let attention = buddy_attention::build_attention(&app, &root).await;
    let mut decisions = buddy_decisions::build_decisions(&app, &root).await;
    let approvals = buddy_native_approvals::build_approvals(&app, &root).await;
    if buddy_decisions::decision_root(&app)
        .await
        .unwrap_or_default()
        != root
    {
        for writer in writers {
            writer.reset(gcx, GapReason::EpochChanged);
        }
        return Rebuild::default();
    }
    *previous_root = Some(root);
    for (writer, result) in writers.iter().zip([
        writers[0].replace(gcx, &work),
        writers[1].replace(gcx, &attention),
        writers[2].replace(gcx, &decisions),
        writers[3].replace(gcx, &approvals),
    ]) {
        if result.is_err() {
            writer.fail(gcx);
        }
    }
    Rebuild {
        expiry: [work.verification_deadline(), attention.expires_at()]
            .into_iter()
            .flatten()
            .min(),
        commit_notices: std::mem::take(&mut decisions.commit_notices),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::common::test_support::Probe;
    use crate::chat::types::{ChatSession, SessionState};
    use refact_runtime_api::event_bus::{DataType, ErrorCode};
    use serde_json::Value;
    use tokio::sync::Mutex;

    async fn fixture() -> (tempfile::TempDir, Arc<GlobalContext>) {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().to_path_buf()];
        (dir, gcx)
    }

    async fn next(probe: &mut Probe) -> Value {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let data = probe.next_data().await;
                if data.data_type == DataType::Snapshot {
                    break data.payload;
                }
            }
        })
        .await
        .expect("native producer published a snapshot")
    }

    #[tokio::test]
    async fn native_wire_fixtures_and_foreign_scope() {
        let (_dir, gcx) = fixture().await;
        start(&gcx);
        let fixtures = [
            include_str!("fixtures/buddy.work.json"),
            include_str!("fixtures/buddy.attention.json"),
            include_str!("fixtures/buddy.decisions.json"),
            include_str!("fixtures/buddy.approvals.json"),
        ];
        for (topic, fixture) in TOPICS.into_iter().zip(fixtures) {
            let mut probe = Probe::open(&gcx, "native-fixture").await;
            assert_eq!(
                probe.subscribe_scoped(&gcx, &[topic], "foreign").await,
                Err(ErrorCode::Unauthorized)
            );
            probe.subscribe(&gcx, &[topic]).await.unwrap();
            let mut payload = next(&mut probe).await;
            payload["project_root"] = "/fixture".into();
            if payload.get("engine_identity").is_some() {
                payload["engine_identity"] = "fixture-engine".into();
            }
            assert_eq!(
                payload,
                serde_json::from_str::<Value>(fixture).unwrap(),
                "{topic:?}"
            );
        }
    }

    #[tokio::test]
    async fn native_cache_is_not_rebuilt_on_subscribe_and_changes_are_coalesced() {
        let (dir, gcx) = fixture().await;
        let mut session = ChatSession::new("live".into());
        session.work_project_root = Some(dir.path().to_path_buf());
        let session = Arc::new(Mutex::new(session));
        gcx.chat_sessions
            .write()
            .await
            .insert("live".into(), session.clone());
        start(&gcx);
        let mut probe = Probe::open(&gcx, "first").await;
        probe
            .subscribe(&gcx, &[Topic::BuddyAttention])
            .await
            .unwrap();
        let first = next(&mut probe).await;
        {
            let mut row = session.lock().await;
            row.runtime.state = SessionState::Error;
            row.runtime.error = Some("unpublished-error".into());
        }
        let mut newcomer = Probe::open(&gcx, "newcomer").await;
        newcomer
            .subscribe(&gcx, &[Topic::BuddyAttention])
            .await
            .unwrap();
        assert_eq!(next(&mut newcomer).await, first);
        {
            let mut row = session.lock().await;
            row.set_runtime_state(SessionState::Error, Some("visible-error-1".into()));
            row.set_runtime_state(SessionState::Error, Some("visible-error-2".into()));
        }
        let changed = next(&mut probe).await;
        assert_eq!(changed["revision"], first["revision"].as_u64().unwrap() + 1);
        assert_eq!(changed["rows"][0]["reason"], "Chat encountered an error");
        assert!(!changed.to_string().contains("visible-error"));
        gcx.chat_sessions.1.activity.native_inputs_changed();
        assert!(probe.next_data_within(COALESCE * 2).await.is_none());
    }

    #[tokio::test]
    async fn native_busy_sources_do_not_starve_publication() {
        let (dir, gcx) = fixture().await;
        let mut session = ChatSession::new("chat".into());
        session.work_project_root = Some(dir.path().to_path_buf());
        let session = Arc::new(Mutex::new(session));
        gcx.chat_sessions
            .write()
            .await
            .insert("chat".into(), session.clone());
        start(&gcx);
        let mut probe = Probe::open(&gcx, "native-traffic").await;
        probe.subscribe(&gcx, &[Topic::BuddyWork]).await.unwrap();
        let first = next(&mut probe).await;
        let parent = async {
            for i in 0..20 {
                session
                    .lock()
                    .await
                    .set_runtime_state(SessionState::Error, Some(format!("error-{i}")));
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        let subscriber = async {
            for revision in 2..=4 {
                let snapshot = next(&mut probe).await;
                assert_eq!(
                    snapshot["revision"],
                    first["revision"].as_u64().unwrap() + revision - 1
                );
            }
        };
        tokio::time::timeout(Duration::from_millis(970), async {
            tokio::select! { _ = parent => panic!("live updates starved"), _ = subscriber => {} }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn native_projects_tool_browser_goal_agent_and_runtime_changes() {
        use refact_chat_api::{BackgroundAgentSummary, GoalSnapshot, GoalStatus, PauseReason};
        let (dir, gcx) = fixture().await;
        let mut session = ChatSession::new("source".into());
        session.work_project_root = Some(dir.path().to_path_buf());
        session.goal = Some(GoalSnapshot {
            status: GoalStatus::Active,
            active: true,
            content: "Investigate fixture".into(),
            ..Default::default()
        });
        let session = Arc::new(Mutex::new(session));
        gcx.chat_sessions
            .write()
            .await
            .insert("source".into(), session.clone());
        start(&gcx);
        let mut work = Probe::open(&gcx, "work-sources").await;
        work.subscribe(&gcx, &[Topic::BuddyWork]).await.unwrap();
        let mut approvals = Probe::open(&gcx, "approval-sources").await;
        approvals
            .subscribe(&gcx, &[Topic::BuddyApprovals])
            .await
            .unwrap();
        let initial = next(&mut approvals).await;
        let _ = next(&mut work).await;
        session
            .lock()
            .await
            .set_paused_with_reasons_and_auto_approved(
                vec![PauseReason {
                    reason_type: "confirmation".into(),
                    tool_name: "shell".into(),
                    command: "echo fixture".into(),
                    rule: "confirmation required".into(),
                    tool_call_id: "tool".into(),
                    integr_config_path: None,
                }],
                Vec::new(),
                None,
            );
        let paused = next(&mut approvals).await;
        assert_eq!(
            paused["revision"],
            initial["revision"].as_u64().unwrap() + 1
        );
        assert_eq!(paused["sessions"][0]["tools"][0]["tool_call_id"], "tool");
        assert_eq!(next(&mut work).await["sessions"][0]["approval_count"], 1);
        {
            let mut row = session.lock().await;
            row.runtime.accepted_tool_ids.push("tool".into());
            row.increment_version();
        }
        let accepted = next(&mut approvals).await;
        assert_eq!(accepted["sessions"][0]["tools"], serde_json::json!([]));
        assert_ne!(
            accepted["sessions"][0]["source_version"],
            paused["sessions"][0]["source_version"]
        );
        session
            .lock()
            .await
            .set_runtime_state(SessionState::Idle, None);
        loop {
            if next(&mut work).await["sessions"][0]["state"] == "idle" {
                break;
            }
        }
        let _ = next(&mut approvals).await;
        {
            let mut row = session.lock().await;
            row.pending_browser_message = Some(crate::chat::types::PendingBrowserMessage {
                pending_message_id: "browser".into(),
                content: serde_json::json!("browser-body-sentinel"),
                attachments: Vec::new(),
                client_message_id: None,
                context_files: Vec::new(),
                suppress_auto_enrichment: false,
                skill_activation: None,
            });
            row.increment_version();
        }
        let browser = next(&mut approvals).await;
        assert_eq!(browser["sessions"][0]["browser_request_id"], "browser");
        assert!(!browser.to_string().contains("browser-body-sentinel"));
        assert_eq!(
            next(&mut work).await["sessions"][0]["browser_decision_pending"],
            true
        );
        {
            let mut row = session.lock().await;
            row.pending_browser_message = None;
            row.increment_version();
        }
        assert!(next(&mut approvals).await["sessions"][0]["browser_request_id"].is_null());
        assert_eq!(
            next(&mut work).await["sessions"][0]["browser_decision_pending"],
            false
        );
        assert!(session.lock().await.goal_record_progress(19, true));
        assert_eq!(
            next(&mut work).await["sessions"][0]["goal"]["tokens_used"],
            19
        );
        {
            let mut row = session.lock().await;
            let agent = BackgroundAgentSummary {
                agent_id: "agent".into(),
                title: "Fixture agent".into(),
                status: "running".into(),
                progress: Some("working".into()),
                ..Default::default()
            };
            row.upsert_background_agent(agent.clone());
            row.emit(refact_chat_api::ChatEvent::BackgroundAgentUpdated {
                agent,
            });
        }
        assert_eq!(
            next(&mut work).await["sessions"][0]["agents"][0]["progress"],
            "working"
        );
    }

    #[tokio::test]
    async fn native_workspace_event_fences_old_rows_before_new_subscriber() {
        let (dir, gcx) = fixture().await;
        let mut session = ChatSession::new("private-old-root".into());
        session.work_project_root = Some(dir.path().to_path_buf());
        gcx.chat_sessions
            .write()
            .await
            .insert("private-old-root".into(), Arc::new(Mutex::new(session)));
        start(&gcx);
        let mut probe = Probe::open(&gcx, "before").await;
        probe.subscribe(&gcx, &[Topic::BuddyWork]).await.unwrap();
        assert_eq!(
            next(&mut probe).await["sessions"][0]["chat_id"],
            "private-old-root"
        );
        let replacement = dir.path().join("another");
        std::fs::create_dir(&replacement).unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![replacement];
        gcx.workspace_changed_tx.as_ref().unwrap().send(()).unwrap();
        let gap = probe
            .next_data_within(COALESCE)
            .await
            .expect("workspace change fences current subscribers immediately");
        assert_eq!(gap.data_type, DataType::Gap);
        let mut late = Probe::open(&gcx, "late").await;
        late.subscribe(&gcx, &[Topic::BuddyWork]).await.unwrap();
        assert_eq!(next(&mut late).await["sessions"], serde_json::json!([]));
    }
}
