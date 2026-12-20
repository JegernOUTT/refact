fn main() {
    refact_lsp::self_exec::run_if_requested();
    refact_app::desktop_worker::run_if_requested();
    #[cfg(all(feature = "desktop-spike", target_os = "linux", target_env = "gnu"))]
    refact_app::desktop_spike::dispatch();
    refact_app::install_runtimes();
    let cmdline = refact_lsp::global_context::CommandLine::from_args();
    let runtime = refact_lsp::runtime_config::build_tokio_runtime();
    runtime.block_on(refact_server::run_with_cmdline(cmdline));
}
