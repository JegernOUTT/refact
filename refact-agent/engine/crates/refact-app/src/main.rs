fn main() {
    refact_lsp::self_exec::run_if_requested();
    refact_python_tool::install();
    refact_tools::install();
    refact_integrations_rt::install();
    refact_agents_rt::install();
    refact_buddy::install();
    let cmdline = refact_lsp::global_context::CommandLine::from_args();
    let runtime = refact_lsp::runtime_config::build_tokio_runtime();
    runtime.block_on(refact_lsp::run_with_cmdline(cmdline));
}
