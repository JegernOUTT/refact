pub mod acp;
pub mod cli_dispatch;
pub mod daemon;
#[cfg(all(feature = "desktop-spike", target_os = "linux", target_env = "gnu"))]
pub mod desktop_spike;
pub mod desktop_worker;

/// Installs every runtime into core: the Python tool runtime, the builtin tools, the integrations
/// runtime, the background-agent runtime, review/apps/scheduler, Buddy and the HTTP server. The
/// engine binaries (`refact-lsp`, `refact`, `concurrent_chat_bench`) call it before they start an
/// engine or the daemon, and so does every test fixture here that starts a daemon or an engine
/// context: tests then run with exactly what the binaries install, whatever else ran earlier in
/// the process. Calling it again does nothing. A build that links the Cua desktop worker also
/// tells core that Computer Use can start.
pub fn install_runtimes() {
    #[cfg(any(
        all(feature = "desktop", target_os = "linux", target_env = "gnu"),
        all(
            feature = "desktop-native-preview",
            any(
                target_os = "macos",
                all(target_os = "windows", target_pointer_width = "64")
            )
        )
    ))]
    refact_lsp::desktop::install();
    refact_python_tool::install();
    refact_tools::install();
    refact_integrations_rt::install();
    refact_agents_rt::install();
    refact_features::install();
    refact_buddy::install();
    refact_server::install();
}
