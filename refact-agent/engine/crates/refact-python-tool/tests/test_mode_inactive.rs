//! With core's `test-support` compiled in but test mode never switched on, production code keeps
//! its production behaviour: hooks come from the user's `~/.claude` and `gh` is started. This
//! binary never calls `refact_lsp::test_mode::activate()` and builds no test context (which
//! would), so it sees what an engine started by an end-to-end test sees.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;

use refact_lsp::app_state::AppState;
use refact_lsp::ext::hooks_runner::hook_surface;
use refact_lsp::global_context::{create_global_context, CommandLine};
use refact_features::review::remote::{Forge, Gh};

// The only test in this binary, so nothing else reads the environment while it changes it.
#[tokio::test(flavor = "multi_thread")]
async fn without_activation_hooks_read_home_claude_and_gh_starts() {
    // An engine like the binary's: everything it installs, and no test mode.
    refact_python_tool::install();
    refact_tools::install();
    refact_integrations_rt::install();
    refact_agents_rt::install();
    refact_features::install();
    refact_buddy::install();
    refact_server::install();
    let home = tempfile::tempdir().unwrap();
    let claude = home.path().join(".claude");
    std::fs::create_dir_all(&claude).unwrap();
    std::fs::write(
        claude.join("settings.json"),
        r#"{"hooks":{"PreToolUse":[{"matcher":"cat","hooks":[{"type":"command","command":"echo from-home-claude"}]}]}}"#,
    )
    .unwrap();
    let bin = tempfile::tempdir().unwrap();
    let gh = bin.path().join("gh");
    std::fs::write(&gh, "#!/bin/sh\necho '{\"stand_in\": true}'\n").unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var("PATH").unwrap_or_default();
    std::env::set_var("HOME", home.path());
    std::env::set_var("PATH", format!("{}:{path}", bin.path().display()));

    assert!(!refact_lsp::test_mode::active());

    // `gh` runs: the adapter reaches the stand-in instead of refusing.
    let answer = Gh {
        host: "github.com".into(),
    }
    .get("repos/acme/demo")
    .await;
    assert_eq!(answer, Ok(serde_json::json!({"stand_in": true})));

    // Hooks: discovery and the prompt-hook metadata include `$HOME/.claude`.
    let work = tempfile::tempdir().unwrap();
    let cmdline = CommandLine::from_iter_safe(["test-mode-inactive", "--no-scheduler"]).unwrap();
    let (gcx, _shutdown) = create_global_context(
        work.path().join("cache"),
        work.path().join("config"),
        cmdline,
    )
    .await
    .unwrap();
    assert_eq!(
        gcx.prompt_hook_metadata.global_claude(),
        Some(claude.clone())
    );
    let surface = hook_surface(AppState::from_gcx(gcx).await, 10).await;
    assert!(
        surface
            .registrations
            .iter()
            .any(|hook| hook.command == "echo from-home-claude"),
        "{:?}",
        surface
            .registrations
            .iter()
            .map(|hook| &hook.command)
            .collect::<Vec<_>>()
    );
    assert!(!refact_lsp::test_mode::active());
}
