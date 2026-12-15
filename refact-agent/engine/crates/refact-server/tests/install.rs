//! Runs in its own process, so nothing has installed the HTTP server when it starts.

use futures::FutureExt;

fn panic_message(panic: Box<dyn std::any::Any + Send>) -> String {
    panic
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| panic.downcast_ref::<&str>().map(|text| text.to_string()))
        .unwrap_or_default()
}

/// Without `refact_server::install()` the engine refuses to start before it touches anything, and
/// an embedder that builds core's router or starts its event bus itself fails loudly instead of
/// serving a router without the engine's routes. `install()` fixes both and is idempotent.
#[tokio::test(flavor = "multi_thread")]
async fn the_engine_needs_the_server_installed_and_fails_loudly_without_it() {
    let home = tempfile::tempdir().unwrap();
    std::env::set_var("HOME", home.path());
    let missing = refact_lsp::wiring::server::require_installed().unwrap_err();
    assert!(missing.contains("refact_server::install()"), "{missing}");

    // Nothing is installed in this process: the startup check names every missing install, the
    // server last, and both entry points refuse with it before reading the environment.
    let all = refact_lsp::wiring::require_installed().unwrap_err();
    assert_eq!(all.lines().count(), 7, "{all}");
    assert!(
        all.lines()
            .last()
            .unwrap()
            .contains("refact_server::install()"),
        "{all}"
    );
    // The entry points moved here from core, so this also covers the startup tests of the Python
    // tool, the builtin tools, the integrations runtime, the background-agent runtime, review/apps/
    // scheduler and Buddy: the check names each of them, the Python tool first.
    assert!(
        all.lines()
            .next()
            .unwrap()
            .contains("refact_python_tool::install()"),
        "{all}"
    );
    assert!(all.contains("refact_tools::install()"), "{all}");
    assert!(all.contains("refact_integrations_rt::install()"), "{all}");
    assert!(all.contains("refact_agents_rt::install()"), "{all}");
    assert!(all.contains("refact_features::install()"), "{all}");
    assert!(all.contains("refact_buddy::install()"), "{all}");
    let cmdline = refact_lsp::global_context::CommandLine::from_iter_safe(["refact-lsp"]).unwrap();
    assert_eq!(
        refact_server::run_engine(cmdline, false).await.unwrap_err(),
        all
    );
    let foreground = refact_server::run_foreground_workspace().await.unwrap_err();
    assert_eq!(foreground, all);
    assert!(
        foreground.contains("refact_integrations_rt::install()"),
        "{foreground}"
    );

    // An embedder that skips refact-server: building the router or starting the bus panics.
    let cmdline = refact_lsp::global_context::CommandLine::from_iter_safe(["refact-lsp"]).unwrap();
    let (gcx, _shutdown) = refact_lsp::global_context::create_global_context(
        home.path().join("cache"),
        home.path().join("config"),
        cmdline,
    )
    .await
    .unwrap();
    assert!(!refact_lsp::test_mode::active());
    let app = refact_lsp::app_state::AppState::from_gcx(gcx.clone()).await;
    let router = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        refact_lsp::http::routers::make_refact_http_server(app.clone())
    }));
    let message = panic_message(
        router
            .err()
            .expect("a router without the server must not build"),
    );
    assert!(message.contains("refact_server::install()"), "{message}");
    let bus = std::panic::AssertUnwindSafe(refact_lsp::event_bus::start(&gcx))
        .catch_unwind()
        .await;
    let message = panic_message(
        bus.err()
            .expect("the bus must not start without the server"),
    );
    assert!(message.contains("refact_server::install()"), "{message}");

    refact_server::install();
    refact_server::install();
    assert_eq!(refact_lsp::wiring::server::require_installed(), Ok(()));
    let remaining = refact_lsp::wiring::require_installed().unwrap_err();
    assert_eq!(remaining.lines().count(), 6, "{remaining}");
    assert!(
        !remaining.contains("refact_server::install()"),
        "{remaining}"
    );
    let _router = refact_lsp::http::routers::make_refact_http_server(app);
}
