//! `wait_ast` through the client-state stream and the guarded HTTP routes of refact-server,
//! relocated from `refact-lsp` (`indexing_utils.rs`).

use std::sync::Arc;
use axum::body::{Body, HttpBody};
use axum::http::{header, Request};
use futures::poll;
use serde_json::Value;
use tower::ServiceExt;
use hyper::StatusCode;
use refact_lsp::indexing_utils::test_fixture::{stop_worker, TEST_TIMEOUT, TOKEN};

use crate::global_context::GlobalContext;
use crate::indexing_utils::*;
use crate::app_state::AppState;
use crate::codegraph::cg_highlev::{codegraph_background_task, codegraph_init};
use crate::client_state::refresh::sse_test_support::next_axum_sse_frame;
use crate::http::routers::v1::client_state;

/// Core's `wait_ast` fixture, with this crate's server installed, as the guarded routes need.
async fn context(wait_ast: bool) -> (Arc<GlobalContext>, tempfile::TempDir) {
    crate::install_for_tests();
    refact_lsp::indexing_utils::test_fixture::context(wait_ast).await
}

#[tokio::test]
async fn wait_ast_blocks_on_enqueued_and_drained_but_in_flight_work() {
    let (gcx, dir) = context(true).await;
    codegraph_init(gcx.clone()).await;
    let worker = tokio::spawn(codegraph_background_task(gcx.clone()));
    tokio::time::timeout(TEST_TIMEOUT, wait_for_indexing_if_needed(&gcx))
        .await
        .unwrap()
        .unwrap();

    let request = Request::builder()
        .uri("/client-state/subscribe")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .body(Body::empty())
        .unwrap();
    let response = client_state::router()
        .with_state(AppState::from_gcx(gcx.clone()).await)
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut events = response.into_body();
    assert_eq!(
        next_axum_sse_frame(&mut events, TEST_TIMEOUT).await.event,
        "snapshot"
    );

    let held = gcx.documents_state.memory_document_map.lock().await;
    let service = gcx.codegraph.lock().await.clone().unwrap();
    let file = dir.path().join("in_flight.rs");
    std::fs::write(&file, "pub fn indexed() {}\n").unwrap();
    service.enqueue_files(&[file.to_string_lossy().into_owned()]);
    assert_eq!(service.queue_len(), 1);
    let wait = wait_for_indexing_if_needed(&gcx);
    tokio::pin!(wait);
    assert!(poll!(&mut wait).is_pending());

    tokio::time::timeout(TEST_TIMEOUT, async {
        loop {
            let frame = next_axum_sse_frame(&mut events, TEST_TIMEOUT).await;
            let payload: Value = serde_json::from_str(&frame.data).unwrap();
            if payload["section"] == "indexing" && payload["value"]["state"] == "indexing" {
                return;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(service.queue_len(), 0);
    assert!(poll!(&mut wait).is_pending());

    gcx.client_state_refresh.workspace_changed(&gcx);
    assert!(poll!(&mut wait).is_pending());
    let fresh_wait = wait_for_indexing_if_needed(&gcx);
    tokio::pin!(fresh_wait);
    assert!(poll!(&mut fresh_wait).is_pending());

    drop(held);
    tokio::time::timeout(TEST_TIMEOUT, async { tokio::try_join!(wait, fresh_wait) })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(service.counts().await.unwrap().files, 1);
    stop_worker(&gcx, worker).await;
}

#[tokio::test]
async fn wait_ast_propagates_unavailability_through_all_guarded_routes() {
    let (gcx, _dir) = context(true).await;
    let router = crate::http::routers::make_refact_http_server(AppState::from_gcx(gcx).await);

    let prompt = crate::http::routers::v1::system_prompt::PrependSystemPromptPost {
        messages: vec![],
        chat_meta: crate::call_validation::ChatMeta {
            chat_mode: "agent".into(),
            ..Default::default()
        },
    };
    for (path, body) in [
        ("/v1/at-command-execute", Body::empty()),
        ("/v1/tools-execute", Body::empty()),
        (
            "/v1/prepend-system-prompt-and-maybe-more-initial-messages",
            Body::from(serde_json::to_vec(&prompt).unwrap()),
        ),
    ] {
        let request = Request::post(path).body(body).unwrap();
        let response = tokio::time::timeout(TEST_TIMEOUT, router.clone().oneshot(request))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
        let body = response.into_body().data().await.unwrap().unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["detail"], "CodeGraph is not running");
    }
}
