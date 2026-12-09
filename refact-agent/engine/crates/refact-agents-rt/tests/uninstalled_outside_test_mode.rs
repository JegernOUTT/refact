//! Outside test mode a missing background-agent runtime is a wiring bug, not an engine without
//! agents: the monitor, which has nothing to answer, panics with `AGENTS_RUNTIME_NOT_INSTALLED`
//! instead of returning at once, while the calls that act keep failing with that error. This
//! binary never installs the runtime, never calls `refact_lsp::test_mode::activate()` and builds no
//! test context (which would), so it sees what an engine that skipped `refact_agents_rt::install()`
//! would see past the startup check.

use std::panic::AssertUnwindSafe;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use futures::FutureExt;
use refact_lsp::app_state::AppState;
use refact_lsp::global_context::{create_global_context, CommandLine};
use refact_lsp::wiring::agents::{self, AGENTS_RUNTIME_NOT_INSTALLED};

fn message(panic: Box<dyn std::any::Any + Send>) -> String {
    panic
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| panic.downcast_ref::<&str>().map(|text| text.to_string()))
        .unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_monitor_panics_without_the_runtime_outside_test_mode() {
    assert!(agents::runtime().is_none());
    assert!(!refact_lsp::test_mode::active());

    let work = tempfile::tempdir().unwrap();
    let cmdline =
        CommandLine::from_iter_safe(["agents-uninstalled-outside-test-mode", "--no-scheduler"])
            .unwrap();
    let (gcx, _shutdown) = create_global_context(
        work.path().join("cache"),
        work.path().join("config"),
        cmdline,
    )
    .await
    .unwrap();
    let app = AppState::from_gcx(gcx).await;

    let monitor =
        agents::run_background_agent_monitor(app.clone(), Arc::new(AtomicBool::new(false)));
    let refusal = match AssertUnwindSafe(monitor).catch_unwind().await {
        Ok(()) => panic!("the monitor must not return without the runtime outside test mode"),
        Err(panic) => message(panic),
    };
    assert!(refusal.contains(AGENTS_RUNTIME_NOT_INSTALLED), "{refusal}");

    // A launch acts, so it keeps failing with the error instead of panicking.
    let (_guard, request) = refact_lsp::supervision::authority::test_fixtures::spawn_fixture();
    let error = agents::spawn_background_agent(app, request).await.err();
    assert_eq!(error.as_deref(), Some(AGENTS_RUNTIME_NOT_INSTALLED));
    assert!(!refact_lsp::test_mode::active());
}
