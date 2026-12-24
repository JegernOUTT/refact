//! Archiving and deleting chats, through the routes.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use hyper::{Body, Request, StatusCode};
use refact_chat_history::trajectory_event::TrajectoryEvent;
use serde_json::{json, Value};
use tokio::sync::{broadcast, Mutex as AMutex};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use uuid::Uuid;

use crate::app_state::AppState;
use crate::call_validation::ChatMessage;
use crate::chat::archived::archived_in;
use crate::chat::internal_roles::{event, mode_switch_event_with_diff, EventSubkind};
use crate::chat::prompt_run::cancelled;
use crate::chat::trajectories::{
    check_external_reload_pending, list_all_trajectories_meta, list_trajectories_page,
    process_trajectory_change, snapshot_target_path,
};
use crate::chat::types::{ChatSession, SessionState};
use crate::tool_jobs::ExecutionLease;

const LIMIT: Duration = Duration::from_secs(30);

struct Project {
    app: AppState,
    _workspace: tempfile::TempDir,
    changes: broadcast::Receiver<TrajectoryEvent>,
}

fn worktree_note() -> ChatMessage {
    ChatMessage {
        role: "cd_instruction".into(),
        tool_call_id: "worktree_enabled".into(),
        ..ChatMessage::new("cd_instruction".into(), "The worktree is on".into())
    }
}

fn mode_note() -> ChatMessage {
    mode_switch_event_with_diff("chat.session", "agent", "explore", None, json!({}))
}

impl Project {
    async fn open() -> Self {
        let workspace = tempfile::tempdir().unwrap();
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        *app.workspace
            .documents_state
            .workspace_folders
            .lock()
            .unwrap() = vec![workspace.path().to_path_buf()];
        let changes = app.chat.trajectory_events_tx.subscribe();
        Self {
            app,
            _workspace: workspace,
            changes,
        }
    }

    async fn request(&self, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(format!("/v1/{path}"))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let router = crate::http::routers::make_refact_http_server(self.app.clone());
        let response = tokio::time::timeout(LIMIT, router.oneshot(request))
            .await
            .unwrap_or_else(|_| panic!("no answer to {method} {path}"))
            .unwrap();
        let status = response.status();
        let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap_or_default())
    }

    /// A chat that exists only in memory.
    async fn live(&self, id: &str) -> Arc<AMutex<ChatSession>> {
        let mut session = ChatSession::new(id.into());
        session.work_project_root = Some(self._workspace.path().to_path_buf());
        let session = Arc::new(AMutex::new(session));
        let mut sessions = self.app.chat.sessions.write().await;
        sessions.insert(id.into(), session.clone());
        session
    }

    async fn save(&self, id: &str, messages: Value) {
        let saved = json!({"id":id,"title":"New Chat","model":"m","mode":"agent","tool_use":"agent",
            "messages":messages,"created_at":"2025-01-01T00:00:00Z",
            "updated_at":"2025-01-01T00:00:00Z","isTitleGenerated":true});
        let (status, body) = self
            .request("PUT", &format!("trajectories/{id}"), saved)
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    /// A saved chat that is open.
    async fn opened(&self, id: &str) -> Arc<AMutex<ChatSession>> {
        let user = json!([{"role":"user","content":"hi","message_id":"m1"}]);
        self.save(id, user).await;
        let open = json!({"type":"open_chat", "client_request_id":"open",
            "resume_worker":self.app.gcx.event_bus_instance_id});
        let path = format!("chats/{id}/commands");
        let (status, body) = self.request("POST", &path, open).await;
        assert_eq!(status, StatusCode::OK, "{id}: {body}");
        let sessions = self.app.chat.sessions.read().await;
        sessions[id].clone()
    }

    /// Something that the chat runs in the background, for as long as the test keeps it.
    fn job_of(&self, id: &str) -> (ExecutionLease, CancellationToken) {
        let jobs = &self.app.runtime.tool_jobs;
        let stopped = CancellationToken::new();
        let lease = jobs.scopes.acquire_with_cancellation(
            &[jobs.chat_scope_key(id)],
            Arc::new(AtomicBool::new(false)),
            Some(stopped.clone()),
        );
        (lease.unwrap(), stopped)
    }

    /// Its question is [`OF_CHILD`].
    fn let_a_child_wait(&self) {
        let now = crate::agents::approval::now_ms();
        let request = json!({"id":"alive", "child_work_id":"child", "parent_chat_id":"parent",
            "run_generation":1, "tool_call_id":"call", "tool_name":"shell", "args":{},
            "requires_human":true, "created_at":now, "expires_at":now + 600_000});
        let request = serde_json::from_value(request).unwrap();
        self.app.agent_approvals.register(request, now).unwrap();
    }

    async fn delete(&self, id: &str) -> (StatusCode, Value) {
        let path = format!("trajectories/{id}?mode=keep_work");
        self.request("DELETE", &path, Value::Null).await
    }

    async fn delete_unused(&self, id: &str) -> (StatusCode, Value) {
        let path = format!("trajectories/{id}?mode=keep_work&if_empty=true");
        self.request("DELETE", &path, Value::Null).await
    }

    async fn archive(&self, id: &str) {
        let path = format!("trajectories/{id}/archive");
        let (status, body) = self.request("POST", &path, json!({"archived":true})).await;
        assert_eq!(status, StatusCode::OK, "{id}: {body}");
    }

    fn changes_of(&mut self, id: &str) -> Vec<TrajectoryEvent> {
        std::iter::from_fn(|| self.changes.try_recv().ok())
            .filter(|event| event.id == id)
            .collect()
    }

    async fn row(&self, id: &str) -> Value {
        let page = list_trajectories_page(self.app.clone(), 50, None, true)
            .await
            .unwrap();
        let row = page.items.into_iter().find(|row| row.id == id).unwrap();
        serde_json::to_value(row).unwrap()
    }
}

#[tokio::test]
async fn archiving_flags_the_row_and_changes_nothing_else() {
    let mut project = Project::open().await;
    let user = json!([{"role":"user","content":"hi","message_id":"m1"}]);
    project.save("archive-saved", user.clone()).await;
    project.save("archive-newer", user).await;
    let before = project.row("archive-saved").await;
    assert!(before.get("archived").is_none());
    project.changes_of("archive-saved");

    let path = "trajectories/archive-saved/archive";
    for archived in [true, false] {
        let answer = (
            StatusCode::OK,
            json!({"id":"archive-saved","archived":archived}),
        );
        for _ in 0..2 {
            assert_eq!(
                project
                    .request("POST", path, json!({"archived":archived}))
                    .await,
                answer
            );
        }
        let changes = project.changes_of("archive-saved");
        assert_eq!(changes.len(), 1, "a repeated request changes nothing");
        let change = serde_json::to_value(&changes[0]).unwrap();
        assert_eq!(change["type"], "updated");
        assert_eq!(change["archived"], archived);
        assert!(change.get("updated_at").is_none());
        for (field, value) in before.as_object().unwrap() {
            if !["created_at", "updated_at", "alias"].contains(&field.as_str()) {
                assert_eq!(&change[field], value, "{field} of the whole row");
            }
        }
        let mut row = project.row("archive-saved").await;
        let flag = row.as_object_mut().unwrap().remove("archived");
        assert_eq!(flag, archived.then_some(json!(true)));
        assert_eq!(row, before);
    }

    let missing = "trajectories/archive-missing/archive";
    assert_eq!(
        project
            .request("POST", missing, json!({"archived":true}))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
}

/// Clients that hear of a chat for the first time list it with what the change tells.
#[tokio::test]
async fn archiving_a_chat_without_a_file_announces_its_whole_row() {
    let mut project = Project::open().await;
    let root = project._workspace.path().to_path_buf();
    let live = project.live("archive-live").await;
    {
        let mut live = live.lock().await;
        live.thread.title = "Named".into();
        live.thread.worktree = serde_json::from_value(json!({"id":"w1","kind":"chat",
            "root":root.join("w1"),"source_workspace_root":root,"repo_root":root}))
        .unwrap();
    }
    project.archive("archive-live").await;
    let changes = project.changes_of("archive-live");
    let [change] = &changes[..] else {
        panic!("{changes:?}");
    };
    assert_eq!(change.archived, Some(true));
    assert_eq!(change.title.as_deref(), Some("Named"));
    assert_eq!(change.updated_at, None);
    assert_eq!(change.mode, Some(live.lock().await.thread.mode.clone()));
    assert_eq!(change.session_state.as_deref(), Some("idle"));
    assert_eq!((change.message_count, change.unused), (Some(0), Some(true)));
    let worktree = change.worktree.as_ref();
    assert_eq!(worktree.map(|worktree| worktree.id.as_str()), Some("w1"));
}

#[tokio::test]
async fn a_deleted_chat_leaves_no_archive_flag() {
    let project = Project::open().await;
    let user = json!([{"role":"user","content":"hi","message_id":"m1"}]);
    for id in ["kept", "deleted", "removed"] {
        project.save(id, user.clone()).await;
    }
    project.save("empty-saved", json!([])).await;
    project.live("empty-live").await;
    for id in ["kept", "deleted", "removed", "empty-saved", "empty-live"] {
        project.archive(id).await;
    }
    for path in [
        "trajectories/deleted",
        "trajectories/removed?mode=keep_work",
        "trajectories/empty-saved?mode=keep_work&if_empty=true",
        "trajectories/empty-live?mode=keep_work&if_empty=true",
    ] {
        let (status, body) = project.request("DELETE", path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
    }
    let archived = archived_in(project._workspace.path()).await.unwrap();
    assert_eq!(archived.into_iter().collect::<Vec<_>>(), ["kept"]);
}

fn question(call: &str, status: &str) -> Value {
    json!({"tool_call_id":call,"asked_at_ms":1,"status":status,
        "questions":[{"id":"q","type":"yes_no","text":"Go on?"}]})
}

const OF_CHILD: &str = "agent-approval:alive";

/// What the chat itself asks goes with it. A child agent goes on, and needs its answer, unless it is
/// gone with the engine that it ran in.
#[tokio::test]
async fn only_the_question_of_a_child_keeps_a_chat_from_being_deleted() {
    let project = Project::open().await;
    project.let_a_child_wait();
    let (own, of_gone_child) = ("c1", "agent-approval:gone");
    for (name, call, status, expected) in [
        ("own", own, "answered", StatusCode::OK),
        ("own", own, "cancelled", StatusCode::OK),
        ("own", own, "pending", StatusCode::OK),
        ("own", own, "unknown", StatusCode::CONFLICT),
        ("child", OF_CHILD, "answered", StatusCode::OK),
        ("child", OF_CHILD, "pending", StatusCode::CONFLICT),
        ("gone-child", of_gone_child, "pending", StatusCode::OK),
    ] {
        let id = format!("asked-by-{name}-{status}");
        let user = json!([{"role":"user","content":"hi","message_id":"m1"}]);
        project.save(&id, user).await;
        let file = snapshot_target_path(project.app.gcx.clone(), &id, None, false, None, None);
        let file = file.await.unwrap();
        let mut saved: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        saved["pending_questions"] = json!([question(call, status)]);
        std::fs::write(&file, saved.to_string()).unwrap();

        let (answer, body) = project.delete(&id).await;
        assert_eq!(answer, expected, "{id}: {body}");
        assert_eq!(file.exists(), expected != StatusCode::OK, "{id}");
    }
}

/// Whoever deletes a chat answers nothing in it any more.
#[tokio::test]
async fn an_open_chat_is_deleted_unless_it_works() {
    let project = Project::open().await;
    project.let_a_child_wait();
    let cases: [(&str, bool, fn(&mut ChatSession)); 10] = [
        ("idle", true, |_| {}),
        ("done", true, |chat| {
            chat.set_runtime_state(SessionState::Completed, None)
        }),
        ("failed", true, |chat| {
            chat.set_runtime_state(SessionState::Error, Some("no model".into()))
        }),
        ("asks", true, |chat| {
            chat.begin_prompt_for_test("p1");
            let call = json!({"role":"assistant","content":"","message_id":"a1","tool_calls":[
                {"id":"c1","type":"function","function":{"name":"ask_questions","arguments":"{}"}}]});
            chat.add_message(serde_json::from_value(call).unwrap());
            let asked = serde_json::from_value(question("c1", "pending")).unwrap();
            chat.pending_questions.push(asked);
            chat.set_runtime_state(SessionState::WaitingUserInput, None);
        }),
        ("needs-approval", true, |chat| {
            let reason = json!({"type":"confirmation","tool_name":"shell","command":"make",
                "rule":"*","tool_call_id":"c1","integr_config_path":null});
            let reason = serde_json::from_value(reason).unwrap();
            chat.set_paused_with_reasons_and_auto_approved(vec![reason], vec![], None);
        }),
        ("replies", false, |chat| {
            chat.set_runtime_state(SessionState::Generating, None)
        }),
        ("runs-tools", false, |chat| {
            chat.set_runtime_state(SessionState::ExecutingTools, None)
        }),
        ("waits-for-timer", false, |chat| {
            chat.wake_up_at = Some(chrono::Utc::now() + chrono::Duration::hours(1));
            chat.set_runtime_state(SessionState::WaitingUserInput, None);
        }),
        ("has-to-answer-a-child", false, |chat| {
            let asked = serde_json::from_value(question(OF_CHILD, "pending")).unwrap();
            chat.pending_questions.push(asked);
        }),
        ("is-run-by-agent", false, |chat| {
            chat.claim_runner("run".into(), Default::default()).unwrap();
        }),
    ];
    for (id, goes, change) in cases {
        let chat = project.opened(id).await;
        {
            let mut chat = chat.lock().await;
            change(&mut chat);
            chat.increment_version();
        }
        crate::chat::trajectories::wait_live_writer_for_test(&project.app, &chat).await;
        let file = chat.lock().await.persistence_binding.clone().unwrap().0;
        // A job that changes the chat once more when it is told to end.
        let (lease, stopped) = project.job_of(id);
        let (ended, own) = (stopped.clone(), chat.clone());
        let job = tokio::spawn(async move {
            ended.cancelled().await;
            own.lock().await.increment_version();
            drop(lease);
        });

        let (status, body) = project.delete(id).await;
        let expected = match goes {
            true => StatusCode::OK,
            false => StatusCode::CONFLICT,
        };
        assert_eq!(status, expected, "{id}: {body}");
        assert_eq!(chat.lock().await.closed, goes, "{id}");
        assert_eq!(file.exists(), !goes, "{id}");
        let sessions = &project.app.chat.sessions;
        assert_eq!(sessions.read().await.contains_key(id), !goes, "{id}");
        assert_eq!(
            stopped.is_cancelled(),
            goes,
            "{id}: a chat that stays keeps its jobs"
        );
        job.abort();
    }
}

/// Somebody has to lead the task.
#[tokio::test]
async fn the_planner_of_a_task_stays_and_keeps_its_jobs() {
    let project = Project::open().await;
    let gcx = &project.app.gcx;
    let task = crate::tasks::storage::create_task(gcx.clone(), "Ship it").await;
    let task = task.unwrap().id;
    let planner = crate::tasks::storage::create_task_chat(gcx.clone(), &task, "task_planner").await;
    let (planner, _) = planner.ok().unwrap();
    let (_lease, stopped) = project.job_of(&planner);
    let (status, body) = project.delete(&planner).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(body.to_string().contains("board owner"), "{body}");
    assert!(!stopped.is_cancelled());
}

/// The turn is over a moment after its last message, and saved a moment after that.
#[tokio::test]
async fn a_deletion_waits_for_the_end_of_the_last_turn() {
    let project = Project::open().await;
    let cases: [(&str, fn(&mut ChatSession, bool)); 6] = [
        ("turn", |chat, busy| chat.turn_depth = busy.into()),
        ("command", |chat, busy| chat.commands_taken = busy.into()),
        ("queue", |chat, busy| {
            let command = json!({"type":"regenerate", "client_request_id":"r1"});
            let command = serde_json::from_value(command).unwrap();
            chat.command_queue = busy.then_some(command).into_iter().collect();
        }),
        ("native-command", |chat, busy| {
            let running = &chat.native_commands_in_flight;
            running.store(busy.into(), Ordering::SeqCst);
        }),
        ("prompt", |chat, busy| match busy {
            true => chat.begin_prompt_for_test("p1"),
            false => chat.finish_prompt("p1", cancelled("stopped")),
        }),
        ("save", |chat, busy| chat.trajectory_dirty = busy),
    ];
    for (id, set) in cases {
        let chat = project.opened(id).await;
        crate::chat::trajectories::wait_live_writer_for_test(&project.app, &chat).await;
        set(&mut *chat.lock().await, true);
        let ends = async {
            // Deletions that need not wait overtake it.
            for other in ["first", "second"] {
                let other = format!("{other}-after-{id}");
                project.opened(&other).await;
                let (status, body) = project.delete(&other).await;
                assert_eq!(status, StatusCode::OK, "{other}: {body}");
            }
            let mut chat = chat.lock().await;
            assert!(!chat.closed, "{id}");
            set(&mut chat, false);
            chat.state_changed.notify_waiters();
        };
        let ((status, body), ()) = tokio::join!(project.delete(id), ends);
        assert_eq!(status, StatusCode::OK, "{id}: {body}");
        assert!(chat.lock().await.closed, "{id}");
    }
}

/// A chat that this engine still works on goes once that is over.
#[tokio::test]
async fn a_chat_that_another_engine_deleted_leaves_no_archive_flag() {
    let project = Project::open().await;
    let user = json!([{"role":"user","content":"hi","message_id":"m1"}]);
    for id in ["gone-closed", "gone-open", "gone-busy"] {
        project.save(id, user.clone()).await;
        project.archive(id).await;
    }
    project.live("gone-open").await;
    let busy = project.live("gone-busy").await;
    busy.lock().await.runtime.state = SessionState::Generating;
    let gcx = &project.app.gcx;
    for id in ["gone-closed", "gone-open", "gone-busy"] {
        let file = snapshot_target_path(gcx.clone(), id, None, false, None, None).await;
        std::fs::remove_file(file.unwrap()).unwrap();
        process_trajectory_change(gcx.clone(), id, true).await;
    }
    let archived = || archived_in(project._workspace.path());
    assert_eq!(
        archived().await.unwrap().into_iter().collect::<Vec<_>>(),
        ["gone-busy"]
    );
    busy.lock().await.runtime.state = SessionState::Idle;
    check_external_reload_pending(gcx.clone(), busy).await;
    assert!(archived().await.unwrap().is_empty());
}

/// An editor deletes a worktree together with the chats in it, and later asks for one of them. The
/// engine may still have it in memory.
#[tokio::test]
async fn an_open_chat_whose_file_is_gone_does_not_exist() {
    let project = Project::open().await;
    let gcx = &project.app.gcx;
    let user = json!([{"role":"user","content":"hi","message_id":"m1"}]);
    let open = json!({"type":"open_chat", "client_request_id":"open",
        "resume_worker":gcx.event_bus_instance_id});
    for (id, noticed, unsaved) in [
        ("gone-unnoticed", false, false),
        ("gone-noticed", true, false),
        ("gone-unsaved", false, true),
    ] {
        project.save(id, user.clone()).await;
        let commands = format!("chats/{id}/commands");
        let (status, body) = project.request("POST", &commands, open.clone()).await;
        assert_eq!(status, StatusCode::OK, "{id}: {body}");
        let file = snapshot_target_path(gcx.clone(), id, None, false, None, None).await;
        std::fs::remove_file(file.unwrap()).unwrap();
        if noticed {
            process_trajectory_change(gcx.clone(), id, true).await;
        }
        let left = project.app.chat.sessions.read().await[id].clone();
        assert_eq!(left.lock().await.messages.is_empty(), noticed, "{id}");
        left.lock().await.trajectory_dirty = unsaved;

        let archive = format!("trajectories/{id}/archive");
        let delete = format!("trajectories/{id}?mode=keep_work");
        for (method, path, body) in [
            ("POST", &archive, json!({"archived":true})),
            ("POST", &archive, json!({"archived":false})),
            ("POST", &commands, open.clone()),
            ("DELETE", &delete, Value::Null),
        ] {
            let (status, answer) = project.request(method, path, body).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}: {answer}");
        }
    }
    let archived = archived_in(project._workspace.path()).await.unwrap();
    assert!(archived.is_empty());

    // Whoever writes in the emptied chat begins a new one.
    let begun = project.app.chat.sessions.read().await["gone-noticed"].clone();
    begun
        .lock()
        .await
        .add_message(ChatMessage::new("user".into(), "Again".into()));
    crate::chat::trajectories::wait_live_writer_for_test(&project.app, &begun).await;
    project.archive("gone-noticed").await;
}

/// The writer of a new chat is ready before its first message.
#[tokio::test]
async fn a_chat_that_was_never_saved_exists() {
    let project = Project::open().await;
    let live = project.live("never-saved").await;
    crate::chat::trajectories::bind_live_writer(&project.app, &live)
        .await
        .unwrap();
    project.archive("never-saved").await;
    let open = json!({"type":"open_chat", "client_request_id":"open",
        "resume_worker":project.app.gcx.event_bus_instance_id});
    let (status, body) = project
        .request("POST", "chats/never-saved/commands", open)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// `refact acp` builds an editor's session list from the full list, not from the pages.
#[tokio::test]
async fn the_full_list_tells_which_chats_are_archived() {
    let project = Project::open().await;
    let user = json!([{"role":"user","content":"hi","message_id":"m1"}]);
    project.save("archive-all", user.clone()).await;
    project.save("archive-not", user).await;
    project.archive("archive-all").await;
    assert_eq!(project.row("archive-all").await["archived"], true);

    let (status, all) = project
        .request("GET", "trajectories/all", Value::Null)
        .await;
    assert_eq!(status, StatusCode::OK, "{all}");
    let flag = |id: &str| {
        let row = all.as_array().unwrap().iter().find(|row| row["id"] == id);
        row.unwrap().get("archived").cloned()
    };
    assert_eq!(flag("archive-all"), Some(json!(true)));
    assert_eq!(flag("archive-not"), None);

    let only = |id: &str| format!("trajectories/all?id={id}");
    let (_, rows) = project
        .request("GET", &only("archive-all"), Value::Null)
        .await;
    assert_eq!(rows.as_array().unwrap().len(), 1, "{rows}");
    assert_eq!(rows[0]["id"], "archive-all");
    assert_eq!(rows[0]["archived"], true);
    let (_, rows) = project.request("GET", &only("missing"), Value::Null).await;
    assert_eq!(rows, json!([]));
}

#[tokio::test]
async fn a_chat_nobody_used_is_deleted_wherever_it_is() {
    let mut project = Project::open().await;
    let open = project.live("unused-live").await;
    open.lock().await.add_message(worktree_note());
    open.lock().await.add_message(mode_note());
    project.save("unused-saved", json!([mode_note()])).await;
    project.save("unused-both", json!([])).await;
    project.live("unused-both").await;
    for id in ["unused-live", "unused-saved", "unused-both"] {
        let (status, body) = project.delete_unused(id).await;
        assert_eq!(status, StatusCode::OK, "{id}: {body}");
        assert!(!project.app.chat.sessions.read().await.contains_key(id));
        let deleted = project.changes_of(id).pop().unwrap();
        assert_eq!(deleted.event_type, "deleted", "{id}");
        assert_eq!(
            project.delete_unused(id).await.0,
            StatusCode::NOT_FOUND,
            "{id}"
        );
    }
    // Whoever still holds the chat finds it closed, so nothing is accepted into it.
    assert!(open.lock().await.closed);
}

/// Editors do all this before their user writes anything.
#[tokio::test]
async fn setting_up_a_chat_does_not_use_it() {
    let project = Project::open().await;
    crate::client_state::refresh::publish_current_modes_for_test(&project.app.gcx).await;
    let live = project.live("set-up").await;
    let send = |mut command: Value| {
        command["client_request_id"] = json!(Uuid::new_v4());
        let project = &project;
        async move {
            let (status, body) = project
                .request("POST", "chats/set-up/commands", command)
                .await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
    };
    for patch in [
        json!({"mode":"explore"}),
        json!({"reasoning_effort":"high"}),
    ] {
        let revision = live.lock().await.settings_revision();
        send(json!({"type":"set_params_versioned", "mutation":
            {"expected_revision":revision, "mutation_id":Uuid::new_v4(), "patch":patch}}))
        .await;
    }
    send(json!({"type":"set_params", "patch":
        {"title":"Named", "is_title_generated":false, "auto_approve_editing_tools":true}}))
    .await;
    {
        let mut live = live.lock().await;
        live.add_message(worktree_note());
        assert_eq!(live.thread.mode, "explore");
        assert_eq!(live.thread.title, "Named");
        let notes: Vec<_> = live
            .messages
            .iter()
            .map(|note| note.role.as_str())
            .collect();
        assert_eq!(notes, ["event", "cd_instruction"]);
    }
    crate::chat::trajectories::wait_live_writer_for_test(&project.app, &live).await;
    assert_eq!(project.row("set-up").await["unused"], true);
    let (status, body) = project.delete_unused("set-up").await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn a_used_chat_is_not_deleted_as_an_unused_one() {
    let project = Project::open().await;
    project
        .save(
            "used-saved",
            json!([mode_note(), {"role":"user","content":"hi","message_id":"m1"}]),
        )
        .await;
    project
        .live("used-message")
        .await
        .lock()
        .await
        .add_message(ChatMessage::new("user".into(), "hi".into()));
    project.live("used-goal").await.lock().await.install_goal(
        "agent",
        "ship it",
        true,
        Default::default(),
    );
    project
        .live("used-queue")
        .await
        .lock()
        .await
        .command_queue
        .push_back(crate::chat::test_command_request(
            "queued",
            json!({"type":"regenerate"}),
        ));
    for id in ["used-message", "used-goal", "used-queue"] {
        let open = project.app.chat.sessions.read().await[id].clone();
        open.lock().await.add_message(mode_note());
    }
    for id in ["used-saved", "used-message", "used-goal", "used-queue"] {
        let (status, body) = project.delete_unused(id).await;
        assert_eq!(
            (status, &body["code"]),
            (StatusCode::CONFLICT, &json!("chat_not_empty")),
            "{id}"
        );
    }
    for id in ["used-message", "used-goal", "used-queue"] {
        let session = project
            .app
            .chat
            .sessions
            .read()
            .await
            .get(id)
            .cloned()
            .unwrap();
        assert!(!session.lock().await.closed, "{id}");
    }
    let (status, _) = project
        .request(
            "DELETE",
            "trajectories/used-saved?if_empty=true",
            Value::Null,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(project.row("used-saved").await["message_count"], 2);
}

#[tokio::test]
async fn rows_tell_unused_chats_from_used_ones() {
    let mut project = Project::open().await;
    let note = json!({"role":"cd_instruction","content":"on","tool_call_id":"worktree_enabled"});
    let user = json!({"role":"user","content":"hi","message_id":"m1"});
    let notice = event(EventSubkind::SystemNotice, "test", json!({}), "A notice");
    for (id, messages, unused) in [
        ("row-empty", json!([]), true),
        ("row-note", json!([note]), true),
        ("row-mode", json!([mode_note()]), true),
        ("row-event", json!([notice]), false),
        ("row-used", json!([note, user]), false),
    ] {
        project.save(id, messages.clone()).await;
        let row = project.row(id).await;
        assert_eq!(
            row["message_count"],
            messages.as_array().unwrap().len(),
            "{id}"
        );
        assert_eq!(row["unused"], unused, "{id}");
        let all = list_all_trajectories_meta(project.app.clone(), false)
            .await
            .unwrap();
        assert_eq!(
            all.iter().find(|row| row.id == id).unwrap().unused,
            unused,
            "{id}"
        );
        let change = project.changes_of(id).pop().unwrap();
        assert_eq!(change.unused, Some(unused), "{id}");
    }

    let live = project.live("row-live").await;
    let mut live = live.lock().await;
    live.trajectory_events_tx = Some(project.app.chat.trajectory_events_tx.clone());
    live.add_message(worktree_note());
    live.set_title("Named".into(), true);
    live.add_message(ChatMessage::new("user".into(), "hi".into()));
    live.set_runtime_state(crate::chat::types::SessionState::Generating, None);
    drop(live);
    let counted: Vec<_> = project
        .changes_of("row-live")
        .into_iter()
        .filter(|event| event.message_count.is_some())
        .map(|event| {
            event
                .unused
                .expect("every counted change tells whether the chat is used")
        })
        .collect();
    assert_eq!(
        (counted.first(), counted.last()),
        (Some(&true), Some(&false))
    );
}
