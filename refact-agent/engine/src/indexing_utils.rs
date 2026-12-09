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

/// The `wait_ast` fixture: a context with no privacy rules and a daemon token. Shared by these tests
/// and refact-server's `wait_ast` tests through its guarded routes.
#[cfg(any(test, feature = "test-support"))]
pub mod test_fixture {
    use std::sync::atomic::Ordering;
    use std::sync::Arc;
    use std::time::Duration;

    use crate::global_context::GlobalContext;
    use crate::privacy::{FilePrivacySettings, PrivacySettings};

    pub const TEST_TIMEOUT: Duration = Duration::from_secs(5);
    pub const TOKEN: &str = "wait-ast-test";

    pub async fn context(wait_ast: bool) -> (Arc<GlobalContext>, tempfile::TempDir) {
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

    pub async fn stop_worker(gcx: &GlobalContext, worker: tokio::task::JoinHandle<()>) {
        gcx.shutdown_flag.store(true, Ordering::Release);
        tokio::time::timeout(TEST_TIMEOUT, worker)
            .await
            .unwrap()
            .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use futures::poll;

    use super::test_fixture::{context, stop_worker, TEST_TIMEOUT};
    use super::*;
    use crate::codegraph::cg_highlev::{codegraph_background_task, codegraph_init};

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
}
