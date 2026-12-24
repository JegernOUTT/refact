fn main() {
    refact_lsp::self_exec::run_if_requested();
    refact_app::desktop_worker::run_if_requested();
    #[cfg(all(feature = "desktop-spike", target_os = "linux", target_env = "gnu"))]
    refact_app::desktop_spike::dispatch();
    refact_app::install_runtimes();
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
            log_after_engine("worker: run_with_cmdline returned; dropping the tokio runtime, which waits for its blocking tasks");
            drop(runtime);
            log_after_engine("worker: tokio runtime dropped; exiting");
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
        refact_app::cli_dispatch::DispatchResult::Acp(refact_app::acp::AcpCommand::Serve(
            options,
        )) => {
            let stdout = refact_app::acp::take_stdout().unwrap_or_else(|error| {
                eprintln!("refact acp: cannot use stdout: {error}");
                std::process::exit(1);
            });
            let runtime = refact_lsp::runtime_config::build_tokio_runtime();
            let code = runtime.block_on(refact_app::acp::serve(options, stdout));
            std::process::exit(code);
        }
        refact_app::cli_dispatch::DispatchResult::Acp(refact_app::acp::AcpCommand::Setup(
            options,
        )) => std::process::exit(refact_app::acp::run_setup(options)),
        refact_app::cli_dispatch::DispatchResult::Exit(code) => std::process::exit(code),
    }
}

/// The engine's log writer is gone once `run_with_cmdline` returns, so these lines go to stderr,
/// which the daemon appends to the worker's log, in the engine's log line format.
fn log_after_engine(message: &str) {
    eprintln!(
        "{} INFO {message}",
        chrono::Local::now().format("%H%M%S%.3f")
    );
}
