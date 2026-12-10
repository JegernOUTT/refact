pub mod cli_dispatch;
pub mod daemon;

/// Installs every runtime into core: the Python tool runtime, the builtin tools, the integrations
/// runtime, the background-agent runtime, review/apps/scheduler, Buddy and the HTTP server. The
/// engine binaries (`refact-lsp`, `refact`, `concurrent_chat_bench`) call it before they start an
/// engine or the daemon, and so does every test fixture here that starts a daemon or an engine
/// context: tests then run with exactly what the binaries install, whatever else ran earlier in
/// the process. Calling it again does nothing.
pub fn install_runtimes() {
    refact_python_tool::install();
    refact_tools::install();
    refact_integrations_rt::install();
    refact_agents_rt::install();
    refact_features::install();
    refact_buddy::install();
    refact_server::install();
}
