//! Runs in its own process, so nothing has installed the builtin tools when it starts.

use futures::FutureExt;

/// Without `refact_tools::install()` the engine refuses to start and the tool catalog fails
/// loudly instead of coming back empty; `install()` fixes both and is idempotent.
#[tokio::test]
async fn the_catalog_needs_install_and_fails_loudly_without_it() {
    let error = refact_lsp::wiring::tools::require_installed().unwrap_err();
    assert!(error.contains("refact_tools::install()"), "{error}");
    assert!(refact_lsp::wiring::tools::provider().is_none());

    let gcx = refact_lsp::global_context::tests::make_test_gcx().await;
    let without = std::panic::AssertUnwindSafe(
        refact_lsp::tools::tools_list::get_available_tool_groups(gcx.clone()),
    )
    .catch_unwind()
    .await;
    let panic = match without {
        Ok(_) => panic!("building the catalog without the builtin tools must fail"),
        Err(panic) => panic,
    };
    let message = panic
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| panic.downcast_ref::<&str>().map(|text| text.to_string()))
        .unwrap_or_default();
    assert!(message.contains("refact_tools::install()"), "{message}");

    refact_tools::install();
    refact_tools::install();
    assert!(refact_lsp::wiring::tools::require_installed().is_ok());
    let groups = refact_lsp::tools::tools_list::get_available_tool_groups(gcx).await;
    let names: Vec<String> = groups
        .iter()
        .flat_map(|group| group.tools.iter().map(|tool| tool.tool_description().name))
        .collect();
    for name in [
        "cat",
        "tree",
        "shell",
        "python",
        "spawn_agent",
        "agent_finish",
    ] {
        assert!(
            names.iter().any(|candidate| candidate == name),
            "{name} missing: {names:?}"
        );
    }
}
