#[cfg(test)]
use crate::buddy::slot::BuddySlotExt;
use axum::extract::{Path, State};
use hyper::StatusCode;
use refact_chat_api::{PendingQuestionSet, PendingQuestionStatus};
use serde::{Deserialize, Serialize};
use std::pin::Pin;
use tokio::sync::futures::OwnedNotified;

use crate::{app_state::AppState, custom_error::ScratchError};

// moved to crate::chat::native_decisions
#[doc(hidden)]
pub(crate) use crate::chat::native_decisions::{decision_root, same_native_project_root};

pub(crate) enum NativeRow<'a> {
    Take(tokio::sync::MutexGuard<'a, crate::chat::types::ChatSession>),
    Skip,
    More,
}

pub(crate) async fn next_native_row<'a>(
    app: &AppState,
    filter: &crate::buddy::attribution::BuddyRootFilter,
    chat_id: &str,
    session: &'a std::sync::Arc<tokio::sync::Mutex<crate::chat::types::ChatSession>>,
    taken: usize,
    cap: usize,
    wait: std::time::Duration,
) -> Result<NativeRow<'a>, ()> {
    use crate::buddy::attribution::SessionClaim;
    let wait = if taken >= cap {
        std::time::Duration::ZERO
    } else {
        wait
    };
    match filter
        .claim(&app.chat.sessions, chat_id, session, wait)
        .await
    {
        SessionClaim::NotOwn => Ok(NativeRow::Skip),
        SessionClaim::Own(_) | SessionClaim::Busy if taken >= cap => Ok(NativeRow::More),
        SessionClaim::Own(guard) => Ok(NativeRow::Take(guard)),
        SessionClaim::Busy => Err(()),
    }
}

#[derive(Serialize)]
pub struct NativeQuestionView {
    project_root: String,
    chat_id: String,
    question: PendingQuestionSet,
}

#[derive(Serialize)]
pub struct NativeDecisionSnapshot {
    status: &'static str,
    project_root: String,
    coverage: &'static str,
    truncated: bool,
    questions: Vec<NativeQuestionView>,
    recent: Vec<RecentQuestionView>,
    #[serde(skip)]
    pub(crate) commit_notices: Vec<Pin<Box<OwnedNotified>>>,
}

#[derive(Serialize)]
struct RecentQuestionView {
    project_root: String,
    chat_id: String,
    tool_call_id: String,
    asked_at_ms: u64,
    durable: bool,
    resolution_id: Option<String>,
    status: Option<PendingQuestionStatus>,
}

pub(crate) async fn loaded_sessions(
    app: &AppState,
) -> Vec<(
    String,
    std::sync::Arc<tokio::sync::Mutex<crate::chat::types::ChatSession>>,
)> {
    let mut rows: Vec<_> = app
        .chat
        .sessions
        .read()
        .await
        .iter()
        .map(|(id, session)| (id.clone(), session.clone()))
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    rows
}

pub(crate) fn fits_budget(row: &impl Serialize, used: &mut usize) -> bool {
    const MAX_ROWS_BYTES: usize = 192 * 1024;
    let Ok(encoded) = serde_json::to_vec(row) else {
        return false;
    };
    let next = *used + encoded.len() + 1;
    if next > MAX_ROWS_BYTES {
        return false;
    }
    *used = next;
    true
}

/// Inspect up to 200 loaded sessions, retaining up to 100 pending and 64 recent
/// question sets with a shared 192 KiB encoded row budget.
pub(crate) async fn build_decisions(app: &AppState, root: &str) -> NativeDecisionSnapshot {
    let mut snapshot = NativeDecisionSnapshot {
        status: if root.is_empty() {
            "unavailable"
        } else {
            "ready"
        },
        project_root: root.into(),
        coverage: "loaded_native_sessions",
        truncated: false,
        questions: Vec::new(),
        recent: Vec::new(),
        commit_notices: Vec::new(),
    };
    if root.is_empty() {
        return snapshot;
    }
    let filter = crate::buddy::attribution::BuddyRootFilter::new(
        app.gcx.clone(),
        std::path::Path::new(root),
    )
    .await;
    let mut scanned = 0;
    let mut bytes = 0;
    let mut recent = std::collections::BTreeMap::new();
    for (chat_id, session) in loaded_sessions(app).await {
        let session = match next_native_row(
            app,
            &filter,
            &chat_id,
            &session,
            scanned,
            200,
            std::time::Duration::from_millis(100),
        )
        .await
        {
            Ok(NativeRow::Take(session)) => session,
            Ok(NativeRow::Skip) => continue,
            Ok(NativeRow::More) => {
                snapshot.truncated = true;
                break;
            }
            Err(()) => {
                snapshot.status = "busy";
                snapshot.questions.clear();
                return snapshot;
            }
        };
        scanned += 1;
        if session.trajectory_dirty
            && snapshot.commit_notices.len() < 100
            && (session
                .pending_questions
                .iter()
                .any(|q| q.status != PendingQuestionStatus::Pending)
                || !session.native_decision_receipts.is_empty())
        {
            let mut notice = Box::pin(session.trajectory_commit_notify.clone().notified_owned());
            notice.as_mut().enable();
            snapshot.commit_notices.push(notice);
        }
        for question in &session.pending_questions {
            if question.status == PendingQuestionStatus::Pending {
                let row = NativeQuestionView {
                    project_root: root.into(),
                    chat_id: chat_id.clone(),
                    question: question.clone(),
                };
                if snapshot.questions.len() == 100 || !fits_budget(&row, &mut bytes) {
                    snapshot.truncated = true;
                } else {
                    snapshot.questions.push(row);
                }
                continue;
            }
            let key = (
                question.asked_at_ms,
                chat_id.clone(),
                question.tool_call_id.clone(),
            );
            if recent.len() == 64 {
                snapshot.truncated = true;
                if recent
                    .first_key_value()
                    .is_some_and(|(oldest, _)| *oldest >= key)
                {
                    continue;
                }
                recent.pop_first();
            }
            let durable = !session.trajectory_dirty;
            recent.insert(
                key,
                RecentQuestionView {
                    project_root: root.into(),
                    chat_id: chat_id.clone(),
                    tool_call_id: question.tool_call_id.clone(),
                    asked_at_ms: question.asked_at_ms,
                    durable,
                    resolution_id: if durable {
                        question.resolution_id.clone()
                    } else {
                        None
                    },
                    status: durable.then(|| question.status.clone()),
                },
            );
        }
    }
    for (_, row) in recent.into_iter().rev() {
        if !fits_budget(&row, &mut bytes) {
            snapshot.truncated = true;
            break;
        }
        snapshot.recent.push(row);
    }
    snapshot
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionAnswerRequest {
    project_root: String,
    asked_at_ms: u64,
    client_request_id: String,
    #[serde(default)]
    answers: Vec<refact_chat_api::QuestionAnswer>,
    #[serde(default)]
    response: Option<refact_chat_api::QuestionResponse>,
}

pub async fn handle_question_answer(
    State(app): State<AppState>,
    Path((chat_id, tool_call_id)): Path<(String, String)>,
    axum::Json(request): axum::Json<DecisionAnswerRequest>,
) -> Result<hyper::Response<hyper::Body>, ScratchError> {
    if request.response.is_some() && !request.answers.is_empty() {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            "provide either answers or a structured response, not both".into(),
        ));
    }
    if decision_root(&app).await? != request.project_root {
        return Err(ScratchError::new(
            StatusCode::CONFLICT,
            "native decision project changed".into(),
        ));
    }
    if request.client_request_id.is_empty() || request.client_request_id.len() > 256 {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            "invalid answer request identity".into(),
        ));
    }
    let session = app
        .chat
        .sessions
        .read()
        .await
        .get(&chat_id)
        .cloned()
        .ok_or_else(|| {
            ScratchError::new(StatusCode::NOT_FOUND, "native session is not loaded".into())
        })?;
    let payload_hash = crate::buddy::decision_receipts::digest(
        &serde_json::to_value(&request)
            .map_err(|e| ScratchError::new(StatusCode::BAD_REQUEST, e.to_string()))?,
    );
    {
        let mut session = session.lock().await;
        if crate::coordination::scope::session_source_root(&session).is_none_or(|source| {
            !same_native_project_root(&source, std::path::Path::new(&request.project_root))
        }) {
            return Err(ScratchError::new(
                StatusCode::CONFLICT,
                "Question source belongs to another project".into(),
            ));
        }
        if let Some(old) =
            crate::buddy::decision_receipts::find(&session, &request.client_request_id)
                .map_err(|e| ScratchError::new(StatusCode::CONFLICT, e))?
        {
            if old.payload_hash != payload_hash {
                return Err(ScratchError::new(
                    StatusCode::CONFLICT,
                    "Answer identity payload conflict".into(),
                ));
            }
            let old = crate::buddy::decision_receipts::visible(
                &session,
                old,
                super::buddy_native_approvals::native_engine_identity(),
            );
            return Ok(hyper::Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json")
                .body(hyper::Body::from(
                    serde_json::to_string(&old).unwrap_or_default(),
                ))
                .unwrap());
        }
        if !session.pending_questions.iter().any(|question| {
            question.tool_call_id == tool_call_id
                && question.asked_at_ms == request.asked_at_ms
                && question.status == PendingQuestionStatus::Pending
        }) {
            return Err(ScratchError::new(
                StatusCode::CONFLICT,
                "native question is no longer pending".into(),
            ));
        }
        let request_identity = crate::buddy::decision_receipts::digest(&serde_json::json!([
            session.chat_id,
            session.created_at,
            tool_call_id,
            request.asked_at_ms
        ]));
        crate::buddy::decision_receipts::reserve(
            &mut session,
            crate::buddy::decision_receipts::DecisionReceipt {
                source_user_id: None,
                schema_version: 1,
                project_root: request.project_root.clone(),
                engine_identity: super::buddy_native_approvals::native_engine_identity().into(),
                chat_id: chat_id.clone(),
                client_request_id: request.client_request_id.clone(),
                target_id: tool_call_id.clone(),
                accepted: None,
                request_identity,
                source_version: request.asked_at_ms.to_string(),
                payload_hash,
                status: "queued".into(),
                followup: "not_requested".into(),
                reason: None,
                message_id: None,
                decision_version: 0,
                version: 0,
            },
        )
        .map_err(|e| ScratchError::new(StatusCode::CONFLICT, e))?;
    }
    let command = if let Some(response) = request.response {
        serde_json::json!({
            "type": "submit_question_response", "tool_call_id": tool_call_id,
            "response": response, "client_request_id": request.client_request_id,
            "asked_at_ms": request.asked_at_ms,
        })
    } else {
        serde_json::json!({
            "type": "answer_questions", "tool_call_id": tool_call_id,
            "answers": request.answers, "client_request_id": request.client_request_id,
            "asked_at_ms": request.asked_at_ms,
        })
    };
    let receipt_request_id = request.client_request_id.clone();
    let result = crate::chat::handle_v1_chat_command(
        State(app.clone()),
        Path(chat_id),
        hyper::body::Bytes::from(command.to_string()),
    )
    .await;
    if result
        .as_ref()
        .map_or(true, |response| !response.status().is_success())
    {
        crate::buddy::decision_receipts::transition(
            &mut *session.lock().await,
            &receipt_request_id,
            "unknown",
            Some(
                "Native command admission was not acknowledged; not automatically replayed".into(),
            ),
        );
    }
    result
}

#[cfg(test)]
pub(crate) async fn native_snapshot(
    app: &AppState,
    topic: refact_runtime_api::event_bus::Topic,
) -> serde_json::Value {
    use crate::event_bus::buddy::common::test_support::Probe;
    // A diagnostic bound far above what a loaded machine needs: a live connection that never
    // sends the snapshot fails here (closing the probe) instead of hanging the test.
    const WATCHDOG: std::time::Duration = std::time::Duration::from_secs(120);
    let snapshot = async {
        crate::event_bus::start(&app.gcx).await;
        let mut probe = Probe::open(&app.gcx, "native-test").await;
        probe.subscribe(&app.gcx, &[topic]).await.unwrap();
        // A subscription starts with the topic's snapshot; wait for it however long a loaded
        // machine takes (a closed connection fails the probe at once).
        loop {
            let record = probe.next_data().await;
            if record.data_type == refact_runtime_api::event_bus::DataType::Snapshot {
                return record.payload;
            }
        }
    };
    tokio::time::timeout(WATCHDOG, snapshot)
        .await
        .unwrap_or_else(|_| panic!("watchdog: no {topic:?} snapshot within {WATCHDOG:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::types::ChatSession;
    use refact_chat_api::{PendingQuestion, QuestionAnswer};
    use std::sync::Arc;
    use tokio::sync::Mutex;

    fn pending_question(tool_call_id: &str) -> PendingQuestionSet {
        PendingQuestionSet {
            tool_call_id: tool_call_id.into(),
            asked_at_ms: 1,
            questions: vec![PendingQuestion {
                id: "ok".into(),
                question_type: "yes_no".into(),
                text: "Continue?".into(),
                options: None,
            }],
            status: PendingQuestionStatus::Pending,
            answers: vec![],
            resolution_id: None,
            response_protocol_version: refact_chat_api::QUESTION_RESPONSE_PROTOCOL_VERSION,
            response: None,
            turn_client: None,
        }
    }

    async fn install_buddy(app: &AppState, root: std::path::PathBuf) {
        let (tx, _) = tokio::sync::broadcast::channel(16);
        *app.buddy.buddy.service().lock().await = Some(crate::buddy::actor::BuddyService::new(
            root,
            crate::buddy::state::default_buddy_state(),
            crate::buddy::settings::BuddySettings::default(),
            vec![],
            crate::buddy::runtime_queue::RuntimeQueue::new(),
            tx,
            None,
        ));
    }

    async fn insert_question_session(app: &AppState, chat_id: &str, source: &std::path::Path) {
        let mut session = ChatSession::new(chat_id.into());
        session.work_project_root = Some(source.to_path_buf());
        session
            .register_pending_questions(pending_question(&format!("{chat_id}-question")))
            .unwrap();
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.into(), Arc::new(Mutex::new(session)));
    }

    #[tokio::test]
    async fn multi_root_workspace_projects_only_the_buddy_root() {
        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        let buddy_root = base.join("project");
        let extra = base.join("module");
        std::fs::create_dir_all(&buddy_root).unwrap();
        std::fs::create_dir_all(&extra).unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            base.join("cache"),
            base.join("config"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![extra.clone(), buddy_root.clone()];
        let app = AppState::from_gcx(gcx.clone()).await;
        install_buddy(&app, buddy_root.clone()).await;
        insert_question_session(&app, "buddy-chat", &buddy_root).await;
        insert_question_session(&app, "extra-chat", &extra).await;

        use refact_runtime_api::event_bus::Topic;
        let projection = native_snapshot(&app, Topic::BuddyDecisions).await;
        assert_eq!(
            projection["project_root"],
            buddy_root.to_string_lossy().as_ref()
        );
        assert_eq!(projection["questions"].as_array().unwrap().len(), 1);
        assert_eq!(projection["questions"][0]["chat_id"], "buddy-chat");
        assert_eq!(
            projection["questions"][0]["project_root"],
            projection["project_root"]
        );
        let work = native_snapshot(&app, Topic::BuddyWork).await;
        assert_eq!(work["project_root"], projection["project_root"]);
        assert_eq!(work["sessions"].as_array().unwrap().len(), 1);
        assert_eq!(work["sessions"][0]["chat_id"], "buddy-chat");
        for project_root in [extra.as_path(), buddy_root.as_path()] {
            let err = handle_question_answer(
                State(app.clone()),
                Path(("extra-chat".into(), "extra-chat-question".into())),
                axum::Json(DecisionAnswerRequest {
                    project_root: project_root.to_string_lossy().into_owned(),
                    asked_at_ms: 1,
                    client_request_id: "test".into(),
                    answers: Vec::new(),
                    response: None,
                }),
            )
            .await
            .unwrap_err();
            assert_eq!(err.status_code, StatusCode::CONFLICT);
        }
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![extra.clone()];
        assert_eq!(
            decision_root(&app).await.unwrap_err().status_code,
            StatusCode::SERVICE_UNAVAILABLE
        );
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![];
        assert_eq!(
            decision_root(&app).await.unwrap_err().status_code,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn recent_decisions_only_report_truncation_on_overflow() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            temp.path().join("cache"),
            temp.path().join("config"),
        )
        .await;
        let app = AppState::from_gcx(gcx).await;
        let root = dunce::canonicalize(temp.path()).unwrap();
        let root = root.to_str().unwrap();
        let resolved = |asked_at_ms| PendingQuestionSet {
            asked_at_ms,
            status: PendingQuestionStatus::Cancelled,
            ..pending_question(&format!("question-{asked_at_ms}"))
        };
        let mut base = ChatSession::new("base".into());
        base.work_project_root = Some(root.into());
        base.pending_questions.push(pending_question("pending"));
        base.pending_questions.extend((1..=64).map(resolved));
        app.chat
            .sessions
            .write()
            .await
            .insert("base".into(), Arc::new(Mutex::new(base)));

        for (extra, expected) in [(None, 1_u64..=64), (Some(0), 1..=64), (Some(65), 2..=65)] {
            if let Some(asked_at_ms) = extra {
                let mut overflow = ChatSession::new("overflow".into());
                overflow.work_project_root = Some(root.into());
                overflow.pending_questions.push(resolved(asked_at_ms));
                app.chat
                    .sessions
                    .write()
                    .await
                    .insert("overflow".into(), Arc::new(Mutex::new(overflow)));
            }

            let snapshot = build_decisions(&app, root).await;
            assert_eq!(snapshot.status, "ready");
            assert_eq!(snapshot.truncated, extra.is_some(), "extra: {extra:?}");
            assert_eq!(snapshot.questions.len(), 1);
            let times: Vec<_> = snapshot.recent.iter().map(|row| row.asked_at_ms).collect();
            assert_eq!(times, expected.rev().collect::<Vec<_>>());
        }
    }

    #[tokio::test]
    async fn native_buddy_cancelled_question_wakes_after_a_real_save_without_a_normal_event() {
        use crate::event_bus::buddy::common::test_support::Probe;
        use refact_runtime_api::event_bus::Topic;
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().to_path_buf()];
        let app = AppState::from_gcx(gcx.clone()).await;
        let mut chat = ChatSession::new("buddy-decision".into());
        chat.work_project_root = Some(dir.path().to_path_buf());
        chat.thread.mode = "buddy".into();
        chat.thread.buddy_meta = Some(refact_chat_api::BuddyThreadMeta {
            is_buddy_chat: true,
            buddy_chat_kind: "investigation".into(),
            workflow_id: None,
            source_chat_id: None,
            source_project: None,
            source_created_at: None,
        });
        let chat = Arc::new(Mutex::new(chat));
        app.chat
            .sessions
            .write()
            .await
            .insert("buddy-decision".into(), chat.clone());
        let initial = native_snapshot(&app, Topic::BuddyDecisions).await;
        assert_eq!(initial["questions"], serde_json::json!([]));
        let mut probe = Probe::open(&gcx, "buddy-save").await;
        probe
            .subscribe(&gcx, &[Topic::BuddyDecisions])
            .await
            .unwrap();
        assert_eq!(probe.next_data().await.payload, initial);
        chat.lock()
            .await
            .register_pending_questions(pending_question("new-question"))
            .unwrap();
        let next = std::time::Duration::from_secs(5);
        let pending = probe.next_data_within(next).await.unwrap().payload;
        assert_eq!(pending["questions"][0]["question"]["status"], "pending");
        assert!(chat.lock().await.cancel_pending_questions());
        let before = probe.next_data_within(next).await.unwrap().payload;
        assert_eq!(before["recent"][0]["durable"], false);
        assert_eq!(before["recent"][0]["status"], serde_json::Value::Null);
        let mut trajectory = app.chat.trajectory_events_tx.subscribe();
        crate::chat::trajectories::wait_live_writer_for_test(&app, &chat).await;
        let after = probe
            .next_data_within(next)
            .await
            .expect("Buddy commit must wake the native producer")
            .payload;
        assert_eq!(after["recent"][0]["durable"], true);
        assert_eq!(after["recent"][0]["status"], "cancelled");
        assert!(trajectory.try_recv().is_err());
    }

    #[tokio::test]
    async fn native_projection_preserves_identity_and_waits_for_durable_resolution() {
        let root = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            root.path().join("cache"),
            root.path().join("config"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.path().to_path_buf()];
        let app = AppState::from_gcx(gcx).await;
        let mut session = ChatSession::new("native-chat".into());
        let canonical_root = dunce::canonicalize(root.path()).unwrap();
        let mut alias = canonical_root.as_os_str().to_os_string();
        alias.push(format!("{}.", std::path::MAIN_SEPARATOR));
        let alias = std::path::PathBuf::from(alias);
        assert_ne!(alias.as_os_str(), canonical_root.as_os_str());
        assert_eq!(dunce::canonicalize(&alias).unwrap(), canonical_root);
        session.work_project_root = Some(alias);
        session
            .register_pending_questions(PendingQuestionSet {
                tool_call_id: "native-question".into(),
                asked_at_ms: 7,
                questions: vec![PendingQuestion {
                    id: "ok".into(),
                    question_type: "yes_no".into(),
                    text: "Continue?".into(),
                    options: None,
                }],
                status: PendingQuestionStatus::Pending,
                answers: vec![],
                resolution_id: None,
                response_protocol_version: refact_chat_api::QUESTION_RESPONSE_PROTOCOL_VERSION,
                response: None,
                turn_client: None,
            })
            .unwrap();
        let session = Arc::new(Mutex::new(session));
        app.chat
            .sessions
            .write()
            .await
            .insert("native-chat".into(), session.clone());
        use refact_runtime_api::event_bus::Topic;
        use crate::event_bus::buddy::common::test_support::Probe;
        let mut probe = Probe::open(&app.gcx, "durable-test").await;
        probe
            .subscribe(&app.gcx, &[Topic::BuddyDecisions])
            .await
            .unwrap();
        let projection = native_snapshot(&app, Topic::BuddyDecisions).await;
        let next = |record: refact_runtime_api::event_bus::DataEnvelope| {
            record.payload["status"] == "ready"
        };
        let first = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let frame = probe.next_data().await;
                if next(frame.clone()) {
                    break frame.payload;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(first, projection);
        let project_root = projection["project_root"].as_str().unwrap().to_owned();
        assert_eq!(projection["coverage"], "loaded_native_sessions");
        assert_eq!(projection["questions"].as_array().unwrap().len(), 1);
        assert_eq!(projection["questions"][0]["chat_id"], "native-chat");
        assert_eq!(
            projection["questions"][0]["question"]["tool_call_id"],
            "native-question"
        );
        let invalid = handle_question_answer(
            State(app.clone()),
            Path(("native-chat".into(), "native-question".into())),
            axum::Json(DecisionAnswerRequest {
                project_root: "foreign".into(),
                asked_at_ms: 7,
                client_request_id: "request".into(),
                answers: vec![],
                response: None,
            }),
        )
        .await;
        assert!(invalid.is_err());
        assert!(session.lock().await.command_queue.is_empty());
        let source = session.lock().await.work_project_root.clone();
        let foreign = tempfile::tempdir().unwrap();
        let deleted = tempfile::tempdir().unwrap();
        let unavailable = deleted.path().to_path_buf();
        deleted.close().unwrap();
        let file = tempfile::NamedTempFile::new().unwrap();
        for source in [
            Some(foreign.path().to_path_buf()),
            Some(unavailable),
            Some(file.path().to_path_buf()),
            None,
        ] {
            session.lock().await.work_project_root = source;
            let error = handle_question_answer(
                State(app.clone()),
                Path(("native-chat".into(), "native-question".into())),
                axum::Json(DecisionAnswerRequest {
                    project_root: project_root.clone(),
                    asked_at_ms: 7,
                    client_request_id: "unavailable-source".into(),
                    answers: vec![QuestionAnswer {
                        id: "ok".into(),
                        answer: serde_json::json!(true),
                    }],
                    response: None,
                }),
            )
            .await
            .unwrap_err();
            assert_eq!(error.status_code, StatusCode::CONFLICT);
            assert_eq!(error.message, "Question source belongs to another project");
            let locked = session.lock().await;
            assert!(locked.command_queue.is_empty());
            assert!(locked.native_decision_receipts.is_empty());
            assert_eq!(locked.pending_questions.len(), 1);
            assert_eq!(
                locked.pending_questions[0].status,
                PendingQuestionStatus::Pending
            );
        }
        session.lock().await.work_project_root = source;
        session
            .lock()
            .await
            .queue_processor_running
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let queued = handle_question_answer(
            State(app.clone()),
            Path(("native-chat".into(), "native-question".into())),
            axum::Json(DecisionAnswerRequest {
                project_root: project_root.clone(),
                asked_at_ms: 7,
                client_request_id: "native-forwarded".into(),
                answers: vec![QuestionAnswer {
                    id: "ok".into(),
                    answer: serde_json::json!(true),
                }],
                response: None,
            }),
        )
        .await
        .unwrap();
        assert_eq!(queued.status(), StatusCode::ACCEPTED);
        {
            let mut locked = session.lock().await;
            let command = locked.command_queue.pop_front().unwrap();
            assert_eq!(command.client_request_id, "native-forwarded");
            assert!(
                matches!(command.command, refact_chat_api::ChatCommand::AnswerQuestions { tool_call_id, answers, asked_at_ms }
                if tool_call_id == "native-question" && answers.len() == 1 && answers[0].answer == serde_json::json!(true) && asked_at_ms == Some(7))
            );
            assert_eq!(
                locked.pending_questions[0].status,
                PendingQuestionStatus::Pending
            );
            locked
                .queue_processor_running
                .store(false, std::sync::atomic::Ordering::SeqCst);
        }
        assert!(first["recent"].as_array().unwrap().is_empty());
        session
            .lock()
            .await
            .answer_pending_questions(
                "native-question",
                vec![QuestionAnswer {
                    id: "ok".into(),
                    answer: serde_json::json!(true),
                }],
                "request".into(),
            )
            .unwrap();
        let before = probe
            .next_data_within(std::time::Duration::from_secs(5))
            .await
            .expect("question answer emits a projection")
            .payload;
        assert!(before["questions"].as_array().unwrap().is_empty());
        assert_eq!(before["recent"][0]["durable"], false);
        assert!(before["recent"][0]["status"].is_null());
        assert_eq!(
            before["recent"][0].get("resolution_id"),
            Some(&serde_json::Value::Null)
        );
        crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;
        let after = probe
            .next_data_within(std::time::Duration::from_secs(5))
            .await
            .expect("the real durable save must wake the snapshot producer")
            .payload;
        assert!(after["questions"].as_array().unwrap().is_empty());
        assert_eq!(after["recent"][0]["durable"], true);
        assert_eq!(after["recent"][0]["status"], "answered");
        assert_eq!(
            after["recent"][0]["resolution_id"].as_str(),
            Some("request")
        );
    }
}
