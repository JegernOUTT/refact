use hyper::StatusCode;

use crate::custom_error::ScratchError;
use crate::global_context::GlobalContext;

pub async fn wait_for_indexing_if_needed(gcx: &GlobalContext) -> Result<(), ScratchError> {
    if !gcx.cmdline.wait_ast {
        return Ok(());
    }
    gcx.client_state
        .wait_for_indexing_ready(&gcx.codegraph, &gcx.shutdown_flag)
        .await
        .map_err(|reason| ScratchError::new(StatusCode::SERVICE_UNAVAILABLE, reason.to_owned()))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;
    use std::sync::Arc;
    use std::time::Duration;

    use axum::body::{Body, HttpBody};
    use axum::http::{header, Request};
    use futures::poll;
    use serde_json::Value;
    use tower::ServiceExt;

    use super::*;
    use crate::app_state::AppState;
    use crate::codegraph::cg_highlev::{codegraph_background_task, codegraph_init};
    use crate::client_state::refresh::tests::next_axum_sse_frame;
    use crate::http::routers::v1::client_state;
    use crate::privacy::{FilePrivacySettings, PrivacySettings};

    const TEST_TIMEOUT: Duration = Duration::from_secs(5);
    const TOKEN: &str = "wait-ast-test";

    async fn context(wait_ast: bool) -> (Arc<GlobalContext>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        let cmdline = &mut Arc::get_mut(&mut gcx).unwrap().cmdline;
        cmdline.wait_ast = wait_ast;
        cmdline.daemon_auth_token = Some(TOKEN.into());
        *gcx.privacy_settings.write().unwrap() = Arc::new(PrivacySettings {
            privacy_rules: FilePrivacySettings {
                only_send_to_servers_I_control: Vec::new(),
                blocked: Vec::new(),
            },
            loaded_ts: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        });
        (gcx, dir)
    }

    #[tokio::test]
    async fn wait_ast_stays_pending_before_store_open_and_until_initial_linking() {
        let (gcx, dir) = context(true).await;
        let hold_store_slot = gcx.codegraph.lock().await;
        let init = codegraph_init(gcx.clone());
        tokio::pin!(init);
        assert!(poll!(&mut init).is_pending());
        assert!(hold_store_slot.is_none());

        let wait = wait_for_indexing_if_needed(&gcx);
        tokio::pin!(wait);
        assert!(poll!(&mut wait).is_pending());

        drop(hold_store_slot);
        init.await;
        assert!(poll!(&mut wait).is_pending());

        let definition = dir.path().join("definition.rs");
        std::fs::write(&definition, "pub fn helper() {}\n").unwrap();
        let usage = dir.path().join("usage.rs");
        std::fs::write(&usage, "fn run() { helper(); }\n").unwrap();
        let service = gcx.codegraph.lock().await.clone().unwrap();
        service.enqueue_files(&[
            definition.to_string_lossy().into_owned(),
            usage.to_string_lossy().into_owned(),
        ]);
        let worker = tokio::spawn(codegraph_background_task(gcx.clone()));

        tokio::time::timeout(TEST_TIMEOUT, wait)
            .await
            .unwrap()
            .unwrap();
        let readiness = service.index_readiness().await.unwrap();
        assert!(readiness.cross_file_ready);
        assert!(readiness.cross_file_edges > 0);
        assert_eq!(readiness.queued, 0);
        stop_worker(&gcx, worker).await;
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
    async fn wait_ast_fails_for_dormant_or_failed_store() {
        let (gcx, _dir) = context(true).await;
        let err = tokio::time::timeout(TEST_TIMEOUT, wait_for_indexing_if_needed(&gcx))
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(err.status_code, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(err.message, "CodeGraph is not running");

        std::fs::write(gcx.cache_dir.join("codegraph"), "not a directory").unwrap();
        codegraph_init(gcx.clone()).await;
        let err = tokio::time::timeout(TEST_TIMEOUT, wait_for_indexing_if_needed(&gcx))
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(err.status_code, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(err.message, "CodeGraph indexing failed");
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

    #[tokio::test]
    async fn wait_ast_fails_when_shutdown_interrupts_a_pending_wait() {
        let (gcx, _dir) = context(true).await;
        codegraph_init(gcx.clone()).await;
        let wait = wait_for_indexing_if_needed(&gcx);
        tokio::pin!(wait);
        assert!(poll!(&mut wait).is_pending());

        gcx.client_state.close();
        let err = tokio::time::timeout(TEST_TIMEOUT, wait)
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(err.status_code, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(err.message, "engine is shutting down");
    }

    #[tokio::test]
    async fn disabled_wait_ast_is_a_noop_even_during_shutdown() {
        let (gcx, _dir) = context(false).await;
        gcx.client_state.close();
        let wait = wait_for_indexing_if_needed(&gcx);
        tokio::pin!(wait);
        assert!(matches!(poll!(&mut wait), std::task::Poll::Ready(Ok(()))));
    }

    async fn stop_worker(gcx: &GlobalContext, worker: tokio::task::JoinHandle<()>) {
        gcx.shutdown_flag.store(true, Ordering::Release);
        tokio::time::timeout(TEST_TIMEOUT, worker)
            .await
            .unwrap()
            .unwrap();
    }
}
