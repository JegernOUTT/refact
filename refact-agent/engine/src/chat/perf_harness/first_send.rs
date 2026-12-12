use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use axum::{
    body::Body,
    http::{Request, StatusCode},
    routing::post,
    Router,
};
use refact_chat_api::{SendRequest, SubmissionState, TypedCommand};
use serde_json::json;
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::chat::handlers::handle_v1_chat_command;

const TASK_SUBDIRS: usize = 48;
const MEASURED_PAIRS: usize = 9;
const TIMEOUT: Duration = Duration::from_secs(30);

async fn measure_admission(task_count: usize) -> u128 {
    let root = tempfile::tempdir().unwrap();
    let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
        root.path().join("cache"),
        root.path().join("config"),
    )
    .await;
    let app = AppState::from_gcx(gcx.clone()).await;
    let chat_id = "first-send-benchmark";
    let workspace = root.path().join("workspace");
    let tasks = workspace.join(".refact/tasks");
    std::fs::create_dir_all(&workspace).unwrap();
    for task in 0..task_count {
        let agents = tasks
            .join(format!("task-{task}"))
            .join("trajectories/agents");
        for child in 0..TASK_SUBDIRS {
            std::fs::create_dir_all(agents.join(format!("agent-{child}"))).unwrap();
        }
    }
    *app.workspace
        .documents_state
        .workspace_folders
        .lock()
        .unwrap() = vec![workspace];
    assert!(!app.chat.sessions.read().await.contains_key(chat_id));

    let router = Router::new()
        .route("/v1/chats/:chat_id/commands", post(handle_v1_chat_command))
        .with_state(app.clone());
    let body = serde_json::to_vec(&TypedCommand::UserMessage(SendRequest {
        ignored_author: (),
        client_request_id: "first-send".into(),
        priority: false,
        content: json!("benchmark prompt"),
        attachments: vec![],
        context_files: vec![],
        suppress_auto_enrichment: true,
        client_message_id: Some("client-first-send".into()),
        app_context_ids: vec![],
        draft_settings_token: None,
    }))
    .unwrap();
    let request = Request::post(format!("/v1/chats/{chat_id}/commands"))
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();

    let start = Instant::now();
    let response = tokio::time::timeout(TIMEOUT, router.oneshot(request))
        .await
        .unwrap()
        .unwrap();
    let elapsed_us = start.elapsed().as_micros();
    // This test runs on one executor thread: the spawned processor cannot poll
    // between the response and this shutdown flag, so no provider runs.
    app.runtime.shutdown_flag.store(true, Ordering::Release);
    let session = app
        .chat
        .sessions
        .read()
        .await
        .get(chat_id)
        .cloned()
        .unwrap();
    {
        let session = session.lock().await;
        assert!(session.messages.is_empty());
        assert!(session.submission_projections().iter().any(|entry| {
            entry.request_id == "first-send" && entry.state == SubmissionState::Queued
        }));
    }
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let bytes = hyper::body::to_bytes(response.into_body()).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
        json!({"status":"queued", "client_request_id":"first-send"})
    );
    tokio::time::timeout(
        TIMEOUT,
        crate::chat::session_runtime::close_all_chat_sessions(app),
    )
    .await
    .unwrap()
    .unwrap();
    elapsed_us
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "first-Send admission benchmark; run explicitly with --features perf-tests"]
async fn first_send_latency() {
    let histories = [4, 80];
    let mut samples = [Vec::new(), Vec::new()];
    for pair in 0..=MEASURED_PAIRS {
        for offset in 0..histories.len() {
            let case = (offset + pair) % histories.len();
            let elapsed = measure_admission(histories[case]).await;
            if pair != 0 {
                samples[case].push(elapsed);
            }
        }
    }
    for (task_count, mut samples_us) in histories.into_iter().zip(samples) {
        samples_us.sort_unstable();
        println!(
            "{}",
            json!({
                "schema": "refact.first_send_latency.v1",
                "scope": "in_process_http_router_to_202_for_new_chat",
                "task_count": task_count,
                "task_agent_subdirs": task_count * TASK_SUBDIRS,
                "median_us": samples_us[samples_us.len() / 2],
                "samples_us_sorted": samples_us,
            })
        );
    }
}
