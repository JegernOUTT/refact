fn main() {
    refact_lsp::self_exec::run_if_requested();
    refact_python_tool::install();
    refact_tools::install();
    refact_integrations_rt::install();
    refact_agents_rt::install();
    refact_buddy::install();
    refact_server::install();
    let command = refact_app::cli_dispatch::parse_from_env().unwrap_or_else(|error| error.exit());
    match refact_app::cli_dispatch::dispatch(command) {
        refact_app::cli_dispatch::DispatchResult::Foreground => {
            let runtime = refact_lsp::runtime_config::build_tokio_runtime();
            if let Err(error) = runtime.block_on(refact_server::run_foreground_workspace()) {
                eprintln!("{error}");
                std::process::exit(1);
            }
        }
        refact_app::cli_dispatch::DispatchResult::Worker(cmdline) => {
            let runtime = refact_lsp::runtime_config::build_tokio_runtime();
            runtime.block_on(refact_server::run_with_cmdline(cmdline));
        }
        refact_app::cli_dispatch::DispatchResult::Daemon {
            foreground,
            port,
        } => {
            let runtime = refact_lsp::runtime_config::build_tokio_runtime();
            runtime.block_on(refact_app::daemon::run_daemon(foreground, port));
        }
        refact_app::cli_dispatch::DispatchResult::Run(options) => {
            let runtime = refact_lsp::runtime_config::build_tokio_runtime();
            let mut io = refact_app::daemon::run_cmd::StdRunIo;
            let code = runtime.block_on(refact_app::daemon::run_cmd::run(options, &mut io));
            std::process::exit(code);
        }
        refact_app::cli_dispatch::DispatchResult::Control(options) => {
            let runtime = refact_lsp::runtime_config::build_tokio_runtime();
            let code = runtime.block_on(refact_app::daemon::cli::run(options));
            std::process::exit(code);
        }
        refact_app::cli_dispatch::DispatchResult::SelfUpdate(options) => {
            let runtime = refact_lsp::runtime_config::build_tokio_runtime();
            let code = runtime.block_on(refact_lsp::self_update::run(options));
            std::process::exit(code);
        }
        refact_app::cli_dispatch::DispatchResult::Exit(code) => std::process::exit(code),
    }
}
