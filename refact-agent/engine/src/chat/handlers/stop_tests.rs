use super::*;
use axum::http::Request;
use serde_json::{json, Value};
use std::time::Duration;
use tower::ServiceExt;

use crate::agents::types::{BgAgentKind, CreateAgentRequest};
use crate::chat::session_runtime::{reserve_for_delete, restore_init_hook};

const DEADLOCK_BOUND: Duration = Duration::from_secs(10);

async fn app() -> AppState {
    AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await
}

async fn app_with_workspace() -> (AppState, tempfile::TempDir) {
    let workspace = tempfile::tempdir().unwrap();
    let app = app().await;
    *app.workspace
        .documents_state
        .workspace_folders
        .lock()
        .unwrap() = vec![workspace.path().to_path_buf()];
    (app, workspace)
}

async fn read_trajectory(path: &std::path::Path) -> Value {
    let bytes = tokio::fs::read(path).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn live_chat(app: &AppState, chat_id: &str) -> Arc<Mutex<ChatSession>> {
    let session = Arc::new(Mutex::new(ChatSession::new(chat_id.into())));
    app.chat
        .sessions
        .write()
        .await
        .insert(chat_id.into(), session.clone());
    session
}

fn stop(chat_id: &str, request: Value) -> Request<Body> {
    Request::post(format!("/v1/chats/{chat_id}/commands"))
        .header("content-type", "application/json")
        .body(Body::from(request.to_string()))
        .unwrap()
}

fn abort(request_id: &str) -> Value {
    json!({"type":"abort", "client_request_id":request_id})
}

async fn response_json(response: axum::response::Response) -> (StatusCode, Value) {
    let status = response.status();
    let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

fn drain(events: &mut broadcast::Receiver<Arc<String>>) -> Vec<ChatEvent> {
    let mut result = Vec::new();
    loop {
        match events.try_recv() {
            Ok(event) => result.push(serde_json::from_str::<EventEnvelope>(&event).unwrap().event),
            Err(broadcast::error::TryRecvError::Empty) => return result,
            Err(error) => panic!("unexpected SSE receive error: {error}"),
        }
    }
}

fn assert_ack(events: &[ChatEvent], id: &str, accepted: bool, payload: Value) {
    let acks: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            ChatEvent::Ack {
                client_request_id,
                accepted,
                result,
            } if client_request_id == id => Some((*accepted, result.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(acks, [(accepted, Some(payload))]);
}

#[tokio::test]
async fn live_stop_revokes_while_native_job_poll_is_held() {
    use crate::supervision::authority::{chat_is_supervised, test_native_job_owner};

    let (app, _workspace) = app_with_workspace().await;
    let chat_id = "required-stop-held-native-poll";
    let request_id = "stop-during-poll";
    let session = live_chat(&app, chat_id).await;
    let (cancel, mut events) = {
        let mut live = session.clone().lock_owned().await;
        let (_, cancel) = live.start_stream().unwrap();
        (cancel, live.event_tx.subscribe())
    };
    let (fence, _owner) = test_native_job_owner(chat_id);
    let router = crate::http::routers::make_refact_http_server(app.clone());

    let mut refused = abort("refused-stop");
    refused["native_approval_guard"] =
        json!({"project_root":"/project", "engine_identity":"engine", "source_version":"1"});
    let refused = router.clone().oneshot(stop(chat_id, refused));
    let response = tokio::time::timeout(DEADLOCK_BOUND, refused)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        response_json(response).await,
        (
            StatusCode::CONFLICT,
            json!({"detail":"native approval guard is not valid for this command"}),
        ),
    );
    assert!(chat_is_supervised(chat_id).unwrap());
    assert!(!cancel.load(Ordering::SeqCst));
    assert_ack(
        &drain(&mut events),
        "refused-stop",
        false,
        json!({"error":"native approval guard is not valid for this command"}),
    );

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let worker = tokio::task::spawn_blocking(move || {
        let clear = AtomicBool::new(false);
        let mut released = false;
        let saw_release = &mut released;
        let held_poll = async move {
            let _ = entered_tx.send(());
            *saw_release = release_rx.recv_timeout(DEADLOCK_BOUND).is_ok();
            Ok(())
        };
        let result =
            tokio::runtime::Handle::current().block_on(fence.run(&clear, &clear, held_poll));
        (released, result)
    });
    let observed = tokio::time::timeout(DEADLOCK_BOUND, async {
        entered_rx.await.ok()?;
        let response = router
            .oneshot(stop(chat_id, abort(request_id)))
            .await
            .unwrap();
        Some((
            response_json(response).await,
            drain(&mut events),
            cancel.load(Ordering::SeqCst),
            chat_is_supervised(chat_id),
        ))
    })
    .await;
    let _ = release_tx.send(());
    let (released, result) = worker.await.unwrap();
    let (response, emitted, cancelled, supervised) = observed
        .expect("live Stop must not wait for the held poll")
        .expect("the fenced invocation must enter after the refused Stop");
    assert!(
        released,
        "Stop did not finish until the synchronous poll timed out"
    );
    assert_eq!(response, (StatusCode::OK, json!({"status":"aborted"})));
    assert_ack(&emitted, request_id, true, json!({"aborted":true}));
    assert!(cancelled);
    assert!(!supervised.unwrap());
    let error = result.expect_err("a revoked invocation must not publish its late Ready");
    assert!(
        error.starts_with("Aborted:"),
        "unexpected fence error: {error}"
    );
}

#[tokio::test]
async fn live_stop_cancels_and_acks_with_real_runner_recovery_and_required_save_blocked() {
    let (app, _workspace) = app_with_workspace().await;
    let chat_id = "http-live-stop-held-runner";
    let request_id = "live-stop";
    let session = live_chat(&app, chat_id).await;
    let (agent, _, _) = app
        .agents
        .create(CreateAgentRequest {
            parent_chat_id: "parent".into(),
            parent_root_chat_id: None,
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
    app.agents
        .mark_running(&agent.agent_id, chat_id.into())
        .await
        .unwrap();
    app.agents
        .enqueue_delivery(
            &agent.agent_id,
            PendingDelivery::with_id(
                "held-delivery",
                vec![ChatMessage::new("user".into(), "runner delivery".into())],
                PushMode::Append,
                "test",
                true,
            ),
        )
        .await
        .unwrap();

    {
        let mut state = session.lock().await;
        state.thread.title = "Held runner Stop regression".into();
        state.thread.is_title_generated = true;
        state.add_message(ChatMessage::new("user".into(), "stop this turn".into()));
        state.restore_pending_deliveries(vec![PendingDelivery::with_id(
            "chat-delivery",
            vec![ChatMessage::new("user".into(), "chat delivery".into())],
            PushMode::WhenIdle,
            "test",
            true,
        )]);
    }
    crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;
    let committed_before = session.lock().await.trajectory_committed_version;
    let canonical_path = crate::chat::trajectories::find_trajectory_path(app.gcx.clone(), chat_id)
        .await
        .expect("seeded canonical trajectory");
    assert_eq!(
        read_trajectory(&canonical_path).await["pending_deliveries"][0]["wake"],
        true,
    );

    let (save_guard, _) = crate::chat::trajectories::hold_live_writer_for_test(&app, chat_id).await;
    let (draft_id, cancel, mut events) = {
        let mut state = session.lock().await;
        let (draft_id, cancel) = state.start_stream().unwrap();
        (draft_id, cancel, state.event_tx.subscribe())
    };
    let router = crate::http::routers::make_refact_http_server(app.clone());
    let registry_guard = app.agents.records_write_guard_for_test().await;

    let request = tokio::spawn(router.clone().oneshot(stop(chat_id, abort(request_id))));
    let emitted = tokio::time::timeout(DEADLOCK_BOUND, async {
        let mut emitted = Vec::new();
        loop {
            let wire = events.recv().await.unwrap();
            let event = serde_json::from_str::<EventEnvelope>(&wire).unwrap().event;
            let ack = matches!(
                &event,
                ChatEvent::Ack { client_request_id, .. } if client_request_id == request_id
            );
            emitted.push(event);
            if ack {
                return emitted;
            }
        }
    })
    .await
    .expect("Stop must ACK without runner recovery or saving");
    assert!(
        cancel.load(Ordering::SeqCst),
        "runner recovery must not delay stream cancellation"
    );
    let cancelled_version = {
        let state = session
            .try_lock()
            .expect("Stop must not hold the chat mutex while saving");
        assert!(state.user_interrupt_flag.load(Ordering::SeqCst));
        assert_eq!(state.runtime.state, SessionState::Idle);
        assert!(state.draft_message.is_none());
        assert_eq!(state.trajectory_committed_version, committed_before);
        assert!(state.trajectory_version > committed_before);
        state.trajectory_version
    };
    assert!(emitted.iter().any(|event| matches!(event,
        ChatEvent::StreamFinished { message_id, finish_reason }
            if message_id == &draft_id && finish_reason.as_deref() == Some("abort")
    )));
    assert_ack(&emitted, request_id, true, json!({"aborted":true}));

    let response = tokio::time::timeout(DEADLOCK_BOUND, request)
        .await
        .expect("Stop response must not wait for runner recovery")
        .unwrap()
        .unwrap();
    assert_eq!(
        response_json(response).await,
        (StatusCode::OK, json!({"status":"aborted"})),
    );
    assert_eq!(
        read_trajectory(&canonical_path).await["pending_deliveries"][0]["wake"],
        true
    );
    drop(save_guard);
    crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;
    assert!(
        session
            .lock()
            .await
            .persistence_source
            .as_ref()
            .unwrap()
            .status()
            .saved_version
            .unwrap()
            >= cancelled_version
    );
    let saved = read_trajectory(&canonical_path).await;
    assert_eq!(saved["pending_deliveries"][0]["id"], "chat-delivery");
    assert_eq!(saved["pending_deliveries"][0]["wake"], false);

    let (next_draft, next_cancel) = session.lock().await.start_stream().unwrap();
    let _ = drain(&mut events);
    let response = tokio::time::timeout(
        DEADLOCK_BOUND,
        router.oneshot(stop(chat_id, abort(request_id))),
    )
    .await
    .expect("duplicate Stop must not wait for runner recovery")
    .unwrap();
    assert_eq!(
        response_json(response).await,
        (StatusCode::OK, json!({"status":"duplicate"})),
    );
    assert!(!next_cancel.load(Ordering::SeqCst));
    assert_eq!(
        session
            .lock()
            .await
            .draft_message
            .as_ref()
            .unwrap()
            .message_id,
        next_draft,
    );
    assert_ack(
        &drain(&mut events),
        request_id,
        true,
        json!({"duplicate":true}),
    );

    drop(registry_guard);
    assert_eq!(
        app.agents.pending_deliveries(&agent.agent_id).await[0].id,
        "held-delivery",
    );
}

#[tokio::test]
async fn stop_keeps_live_child_and_does_not_overwrite_an_external_snapshot() {
    let (app, workspace) = app_with_workspace().await;
    let chat_id = "http-stop-passive-child-refresh";
    let path = workspace
        .path()
        .join(".refact")
        .join("trajectories")
        .join(format!("{chat_id}.json"));
    tokio::fs::create_dir_all(path.parent().unwrap())
        .await
        .unwrap();
    let mut trajectory = json!({
        "id": chat_id,
        "title": "Child Chat",
        "model": "model",
        "mode": "agent",
        "tool_use": "agent",
        "parent_id": "parent-chat",
        "link_type": "subagent",
        "messages": [{ "role": "user", "content": "seed prompt" }],
        "created_at": "2024-01-01T00:00:00Z",
        "updated_at": "2024-01-01T00:00:01Z",
        "isTitleGenerated": true,
        "include_project_info": true
    });
    tokio::fs::write(&path, trajectory.to_string())
        .await
        .unwrap();
    let session = get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, chat_id)
        .await
        .unwrap();
    assert_eq!(session.lock().await.messages.len(), 1);

    trajectory["messages"] = json!([
        { "role": "user", "content": "seed prompt" },
        { "role": "assistant", "content": "final answer" }
    ]);
    trajectory["pending_deliveries"] = json!([PendingDelivery::with_id(
        "restored-delivery",
        vec![ChatMessage::new("user".into(), "queued on disk".into())],
        PushMode::WhenIdle,
        "test",
        true,
    )]);
    tokio::fs::write(&path, trajectory.to_string())
        .await
        .unwrap();

    let response = crate::http::routers::make_refact_http_server(app)
        .oneshot(stop(chat_id, abort("passive-stop")))
        .await
        .unwrap();
    assert_eq!(
        response_json(response).await,
        (StatusCode::OK, json!({"status":"aborted"})),
    );
    {
        let state = session.lock().await;
        assert_eq!(state.messages.len(), 1);
        assert!(state.has_seen_request("passive-stop"));
    }
    let saved = read_trajectory(&path).await;
    assert_eq!(saved["messages"].as_array().unwrap().len(), 2);
    assert_eq!(saved["messages"][0]["content"], "seed prompt");
    assert_eq!(saved["messages"][1]["content"], "final answer");
    assert_eq!(saved["pending_deliveries"][0]["id"], "restored-delivery");
    assert_eq!(saved["pending_deliveries"][0]["wake"], true);
}

#[tokio::test]
async fn live_stop_keeps_guard_refusals_and_leaves_the_runner_untouched() {
    let app = app().await;
    let chat_id = "http-stop-guard-refusals";
    let session = live_chat(&app, chat_id).await;
    let (cancel, mut events) = {
        let mut state = session.lock().await;
        let (_, cancel) = state.start_stream().unwrap();
        (cancel, state.event_tx.subscribe())
    };
    let router = crate::http::routers::make_refact_http_server(app.clone());

    for (id, guard, value, error) in [
        (
            "native",
            "native_approval_guard",
            json!({"project_root":"/project", "engine_identity":"engine", "source_version":"1"}),
            "native approval guard is not valid for this command",
        ),
        (
            "supervised",
            "supervision_guard",
            json!({
                "mandate_id":"mandate", "project_id":"project", "worker_id":"worker",
                "engine_instance_id":"engine", "worker_epoch":1, "owner_epoch":1
            }),
            "command is not supported by supervision",
        ),
    ] {
        let mut body = abort(id);
        body[guard] = value;
        let response = router.clone().oneshot(stop(chat_id, body)).await.unwrap();
        assert_eq!(
            response_json(response).await,
            (StatusCode::CONFLICT, json!({"detail":error})),
        );
        assert_ack(&drain(&mut events), id, false, json!({"error":error}));
        assert!(!session.lock().await.has_seen_request(id));
    }

    let runner_cancel = Arc::new(AtomicBool::new(false));
    session.lock().await.runner_lease = Some(("runner".into(), runner_cancel.clone()));
    let response = router
        .oneshot(stop(chat_id, abort("runner")))
        .await
        .unwrap();
    assert_eq!(
        response_json(response).await,
        (
            StatusCode::CONFLICT,
            json!({
                "detail":"Background runner owns this conversation; use the parent conversation or agent lifecycle controls"
            })
        ),
    );
    assert!(
        drain(&mut events).is_empty(),
        "the runner lease rejects before command ACK",
    );
    assert!(!cancel.load(Ordering::SeqCst));
    assert!(!runner_cancel.load(Ordering::SeqCst));
    assert_eq!(session.lock().await.runtime.state, SessionState::Generating);
}

#[tokio::test]
async fn stop_in_a_companion_does_not_release_a_planner_pause() {
    let app = app().await;
    let chat_id = "http-stop-companion-planner-hold";
    let session = live_chat(&app, chat_id).await;
    let (cancel, pause_revision) = {
        let mut state = session.lock().await;
        state.thread.buddy_meta = Some(BuddyThreadMeta {
            is_buddy_chat: true,
            buddy_chat_kind: "companion".into(),
            workflow_id: None,
            source_chat_id: Some("source".into()),
            source_project: None,
            source_created_at: None,
        });
        let (_, cancel) = state.start_stream().unwrap();
        state.set_planner_pause("paused".into(), Some("planner".into()));
        (cancel, state.planner_pause_revision)
    };
    let response = crate::http::routers::make_refact_http_server(app)
        .oneshot(stop(chat_id, abort("companion")))
        .await
        .unwrap();
    assert_eq!(
        response_json(response).await,
        (StatusCode::OK, json!({"status":"aborted"})),
    );
    assert!(cancel.load(Ordering::SeqCst));
    let mut state = session.lock().await;
    assert!(state.planner_paused());
    assert_eq!(state.planner_pause_revision, pause_revision);
    assert!(
        state.start_stream().is_none(),
        "planner hold still controls execution"
    );
}

#[tokio::test]
async fn stop_refuses_delete_reserved_session_without_mutating_it() {
    let app = app().await;
    let chat_id = "http-stop-deleting";
    let session = live_chat(&app, chat_id).await;
    let (_, cancel) = session.lock().await.start_stream().unwrap();
    let _deletion = reserve_for_delete(&app.chat.sessions, chat_id).unwrap();
    let response = crate::http::routers::make_refact_http_server(app)
        .oneshot(stop(chat_id, abort("deleting")))
        .await
        .unwrap();
    assert_eq!(
        response_json(response).await,
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"detail":"chat lifecycle change in progress; retry"}),
        ),
    );
    assert!(!cancel.load(Ordering::SeqCst));
    assert!(!session.lock().await.has_seen_request("deleting"));
}

#[tokio::test]
async fn cold_stop_reopens_without_runner_recovery() {
    let app = app().await;
    let chat_id = "http-stop-cold-reopen";
    let closed = live_chat(&app, chat_id).await;
    closed.lock().await.close_event_channel();
    let hook = restore_init_hook::install(chat_id);
    let router = crate::http::routers::make_refact_http_server(app.clone());
    let mut request = Box::pin(router.clone().oneshot(stop(chat_id, abort("cold"))));
    tokio::time::timeout(DEADLOCK_BOUND, async {
        tokio::select! {
            _ = hook.inserted.notified() => {},
            _ = request.as_mut() => panic!("Stop completed before reopening"),
        }
    })
    .await
    .expect("cold Stop must reopen the chat");
    let opened = app.chat.sessions.read().await[chat_id].clone();
    assert!(!Arc::ptr_eq(&opened, &closed));

    let mut racing_stop = Box::pin(router.oneshot(stop(chat_id, abort("still-restoring"))));
    assert!(futures::poll!(racing_stop.as_mut()).is_pending());
    assert!(!opened.lock().await.has_seen_request("still-restoring"));
    drop(racing_stop);

    let registry_guard = app.agents.records_write_guard_for_test().await;
    hook.release.notify_one();
    assert!(!closed.lock().await.has_seen_request("cold"));
    let response = tokio::time::timeout(DEADLOCK_BOUND, request)
        .await
        .expect("cold Stop should complete after recovery is released")
        .unwrap();
    assert_eq!(
        response_json(response).await,
        (StatusCode::OK, json!({"status":"aborted"})),
    );
    assert!(opened.lock().await.has_seen_request("cold"));
    drop(registry_guard);
}
