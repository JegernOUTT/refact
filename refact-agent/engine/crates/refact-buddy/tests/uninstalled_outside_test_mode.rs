//! Outside test mode a missing Buddy is a wiring bug, not an engine without a Buddy service: a
//! query that reaches the Buddy seam without Buddy panics with `BUDDY_NOT_INSTALLED` instead of
//! answering as if no service ran, while the calls that act keep returning that error. This binary
//! never installs Buddy, never switches test mode on and builds no test context (which would), so
//! it sees what an engine that skipped `refact_buddy::install()` would see past the startup check.

use std::panic::AssertUnwindSafe;

use futures::FutureExt;
use refact_lsp::app_state::AppState;
use refact_lsp::global_context::{create_global_context, CommandLine};
use refact_lsp::wiring::buddy::{self, BUDDY_NOT_INSTALLED};

fn message(panic: Box<dyn std::any::Any + Send>) -> String {
    panic
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| panic.downcast_ref::<&str>().map(|text| text.to_string()))
        .unwrap_or_default()
}

async fn refused<T>(query: impl std::future::Future<Output = T>) -> String {
    match AssertUnwindSafe(query).catch_unwind().await {
        Ok(_) => panic!("a Buddy query without Buddy must not answer outside test mode"),
        Err(panic) => message(panic),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn queries_without_buddy_panic_outside_test_mode() {
    assert!(buddy::hooks().is_none());
    assert!(!refact_lsp::test_mode::active());

    let work = tempfile::tempdir().unwrap();
    let cmdline =
        CommandLine::from_iter_safe(["buddy-uninstalled-outside-test-mode", "--no-scheduler"])
            .unwrap();
    let (gcx, _shutdown) = create_global_context(
        work.path().join("cache"),
        work.path().join("config"),
        cmdline,
    )
    .await
    .unwrap();
    // Building an engine's state is not an answer; using Buddy's sink is.
    let app = AppState::from_gcx(gcx.clone()).await;

    for refusal in [
        refused(buddy::service_project_root(&gcx)).await,
        refused(buddy::draft(&gcx, "draft")).await,
        refused(app.buddy_event_sink.snapshot()).await,
        refused(app.buddy_event_sink.enqueue_event_unattributed(
            refact_buddy_core::types::make_runtime_event("t", "t", "test", "t", "done", None),
        ))
        .await,
        refused(buddy::wrap_workflow(
            app.clone(),
            "commit_message",
            "x",
            0,
            |_: &()| String::new(),
            || async { Ok::<(), String>(()) },
        ))
        .await,
    ] {
        assert!(refusal.contains(BUDDY_NOT_INSTALLED), "{refusal}");
    }
    let snapshot =
        std::panic::catch_unwind(AssertUnwindSafe(|| app.buddy_event_sink.snapshot_nowait()));
    assert!(message(snapshot.unwrap_err()).contains(BUDDY_NOT_INSTALLED));

    // The calls that act report the missing install as their error.
    assert_eq!(
        buddy::supervision_daemon_projection(&app)
            .await
            .unwrap_err(),
        BUDDY_NOT_INSTALLED
    );
    assert_eq!(
        buddy::companion_context(
            gcx.clone(),
            "chat",
            &Default::default(),
            vec![],
            "model",
            false
        )
        .await
        .unwrap_err(),
        BUDDY_NOT_INSTALLED
    );
}
