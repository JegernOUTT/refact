fn main() {
    refact_lsp::self_exec::run_if_requested();
    refact_app::install_runtimes();
    let cmdline = refact_lsp::global_context::CommandLine::from_args();
    let runtime = refact_lsp::runtime_config::build_tokio_runtime();
    runtime.block_on(refact_server::run_with_cmdline(cmdline));
}
