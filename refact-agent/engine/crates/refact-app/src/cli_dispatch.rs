use std::ffi::OsString;
use std::io::Write;

use clap::error::ErrorKind;

use refact_lsp::global_context::CommandLine;

#[derive(Debug, Clone)]
pub enum RefactCliCommand {
    Foreground,
    Worker(CommandLine),
    Daemon { foreground: bool, port: Option<u16> },
    Run(crate::daemon::run_cmd::RunOptions),
    Control(crate::daemon::cli::CliOptions),
    SelfUpdate(refact_lsp::self_update::SelfUpdateOptions),
    Acp(crate::acp::AcpCommand),
    Help(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliDispatchError {
    pub message: String,
    pub exit_code: i32,
    pub use_stderr: bool,
    pub kind: Option<&'static str>,
    pub json: bool,
}

#[derive(Debug, Clone)]
pub enum DispatchResult {
    Foreground,
    Worker(CommandLine),
    Daemon { foreground: bool, port: Option<u16> },
    Run(crate::daemon::run_cmd::RunOptions),
    Control(crate::daemon::cli::CliOptions),
    SelfUpdate(refact_lsp::self_update::SelfUpdateOptions),
    Acp(crate::acp::AcpCommand),
    Exit(i32),
}

impl CliDispatchError {
    pub fn exit(self) -> ! {
        if self.json {
            let _ = writeln!(
                std::io::stdout(),
                "{}",
                match self.kind {
                    Some(kind) =>
                        serde_json::json!({"ok": false, "error": self.message, "kind": kind, "exit_code": self.exit_code}),
                    None =>
                        serde_json::json!({"ok": false, "error": self.message, "exit_code": self.exit_code}),
                }
            );
        } else if self.use_stderr {
            let _ = writeln!(std::io::stderr(), "{}", self.message);
        } else {
            let _ = writeln!(std::io::stdout(), "{}", self.message);
        }
        std::process::exit(self.exit_code);
    }
}

pub fn parse_from_env() -> Result<RefactCliCommand, CliDispatchError> {
    parse_from(std::env::args_os())
}

pub fn parse_from<I>(iter: I) -> Result<RefactCliCommand, CliDispatchError>
where
    I: IntoIterator,
    I::Item: Into<OsString>,
{
    let args: Vec<OsString> = iter.into_iter().map(Into::into).collect();
    let Some(subcommand) = args.get(1) else {
        return Ok(RefactCliCommand::Foreground);
    };
    match subcommand.to_string_lossy().as_ref() {
        "--build-info" if args.len() == 2 => Ok(RefactCliCommand::Help(
            refact_lsp::version::build_info_json(),
        )),
        "worker" => parse_worker(args),
        "daemon" => parse_daemon(&args),
        "run" => parse_run(&args),
        "acp" => parse_acp(&args),
        "self-update" => parse_self_update(&args),
        "--background" | "--status" | "--set-host" => parse_control(&args),
        flag if flag.starts_with("--set-host=") => {
            let mut normalized = vec![args[0].clone(), "--set-host".into(), flag[11..].into()];
            normalized.extend(args.iter().skip(2).cloned());
            parse_control(&normalized)
        }
        "https" | "users" | "multi-user" => parse_control(&args),
        "ps" | "projects" | "cron" | "restart" | "stop" | "logs" | "events" | "status"
        | "doctor" | "version" | "runtime" | "uninstall" | "update" => parse_control(&args),
        "--version" | "-V" => parse_control(&[OsString::from("refact"), OsString::from("version")]),
        "help" | "--help" | "-h" => Ok(RefactCliCommand::Help(help_text())),
        other => Err(if contains_json(args.iter().skip(1)) {
            json_usage_error(format!("unknown subcommand `{}`", other))
        } else {
            usage_error(format!("unknown subcommand `{}`", other))
        }),
    }
}

pub fn dispatch(command: RefactCliCommand) -> DispatchResult {
    match command {
        RefactCliCommand::Foreground => DispatchResult::Foreground,
        RefactCliCommand::Worker(cmdline) => DispatchResult::Worker(cmdline),
        RefactCliCommand::Daemon {
            foreground,
            port,
        } => DispatchResult::Daemon {
            foreground,
            port,
        },
        RefactCliCommand::Run(options) => DispatchResult::Run(options),
        RefactCliCommand::Control(options) => DispatchResult::Control(options),
        RefactCliCommand::SelfUpdate(options) => DispatchResult::SelfUpdate(options),
        RefactCliCommand::Acp(command) => DispatchResult::Acp(command),
        RefactCliCommand::Help(text) => {
            println!("{}", text);
            DispatchResult::Exit(0)
        }
    }
}

pub fn help_text() -> &'static str {
    "refact <SUBCOMMAND> [OPTIONS]\n\nUSAGE:\n    refact                       Serve the current folder until stopped\n    refact --background          Start a daemon-managed engine for the current folder\n    refact --status [--json]     Report daemon and worker status\n    refact --set-host=<IP>       Change the daemon HTTPS bind and restart active workers\n    refact <SUBCOMMAND> [OPTIONS]\n\nSUBCOMMANDS:\n    worker [engine flags...]    Run the refact worker engine\n    daemon [--foreground] [--port <N>]\n                                Run the refact daemon\n    run [OPTIONS] <prompt>      Run one headless chat turn through the daemon\n    acp [OPTIONS]               Serve an ACP editor (JetBrains Air, Zed) on stdin and stdout\n    acp setup --client <NAME>   Add Refact to an editor's ACP agents\n    ps                          List daemon workers\n    projects                    Manage daemon project registry\n    https <COMMAND>             Manage HTTPS, LAN access and paired devices\n    users <COMMAND>             List, reset passwords or remove local accounts\n    multi-user <on|off|status>  Manage local multi-user mode\n    cron                        Manage scheduler jobs\n    restart                     Restart a project worker or daemon\n    stop                        Stop a project worker or daemon\n    uninstall [--apply]         Preview or remove a Linux standalone installation\n    logs                        Print daemon or worker logs\n    events                      Print daemon events\n    status                      Print daemon health\n    doctor                      Diagnose daemon setup\n    version                     Print version and build information\n    runtime <COMMAND>           Observe/select/resolve/stage runtime (never activate)\n    update engine <version|local-build-path>\n                                Preview, approve, and install a worker build\n    update <daemon|engine|all> <version|local-build-path> --check\n                                Preview an exact release or local build\n    self-update [OPTIONS]       Update this refact binary from GitHub Releases\n\nRUN OPTIONS:\n    --project <path>            Project root (default: cwd)\n    --read-only                 Use the read-only workspace policy\n    --model <model>             Model id\n    --approve deny|ask|auto     Tool approval policy (default: deny)\n    --json                      Emit final JSON instead of streaming text\n    --timeout-secs <N>          Timeout in seconds (default: 600)\n\nAll management commands support --json. Run `refact worker --help` for engine flags."
}

pub fn daemon_help_text() -> &'static str {
    "refact daemon [--foreground] [--port <N>]\n\nRun the refact daemon control process.\n\nOPTIONS:\n    --foreground                Run in the foreground instead of detaching\n    --port <N>                  Bind the control API to port N (0 picks a free port).\n                                Takes precedence over the REFACT_DAEMON_PORT environment\n                                variable and the `port` setting in daemon.yaml\n    -h, --help                  Print this help text"
}

pub fn run_help_text() -> &'static str {
    "refact run [OPTIONS] <prompt>\n\nRun one headless chat turn through the daemon.\n\nOPTIONS:\n    --project <path>            Project root (default: cwd)\n    --read-only                 Use the read-only workspace policy\n    --model <model>             Model id\n    --approve deny|ask|auto     Tool approval policy (default: deny)\n    --json                      Emit final JSON instead of streaming text\n    --timeout-secs <N>          Timeout in seconds (default: 600)\n    -h, --help                  Print this help text"
}

pub fn self_update_help_text() -> &'static str {
    "refact self-update [OPTIONS]\n\nUpdate this refact binary from GitHub Releases.\n\nOPTIONS:\n    --check                     Print current/latest versions without downloading\n    --version <v>               Install an explicit engine release version\n    --force                     Reinstall latest even when it is not newer\n    --quiet                     Suppress successful text output\n    --json                      Emit JSON output\n    -h, --help                  Print this help text"
}

pub fn version_text() -> String {
    let mut lines = vec![format!("refact {}", refact_lsp::version::VERSION)];
    lines.extend(
        refact_lsp::http::routers::info::get_build_info()
            .into_iter()
            .map(|(key, value)| format!("{:>20} {}", key, value)),
    );
    lines.join("\n")
}

fn parse_worker(args: Vec<OsString>) -> Result<RefactCliCommand, CliDispatchError> {
    let mut worker_args = Vec::with_capacity(args.len().saturating_sub(1));
    worker_args.push(OsString::from("refact worker"));
    worker_args.extend(args.into_iter().skip(2));
    CommandLine::from_iter_safe(worker_args)
        .map(RefactCliCommand::Worker)
        .map_err(clap_error)
}

fn parse_daemon(args: &[OsString]) -> Result<RefactCliCommand, CliDispatchError> {
    let mut foreground = false;
    let mut port = None;
    let mut i = 2usize;
    while i < args.len() {
        let value = args[i].to_string_lossy();
        match value.as_ref() {
            "--foreground" => foreground = true,
            "--port" => {
                i += 1;
                let Some(raw) = args.get(i) else {
                    return Err(usage_error("--port requires a port number".to_string()));
                };
                let raw = raw.to_string_lossy();
                match raw.parse::<u16>() {
                    Ok(value) => port = Some(value),
                    Err(_) => {
                        return Err(usage_error(format!(
                            "invalid daemon port `{}`: expected an integer between 0 and 65535",
                            raw
                        )))
                    }
                }
            }
            "--help" | "-h" => return Ok(RefactCliCommand::Help(daemon_help_text())),
            other => {
                return Err(usage_error(format!(
                    "unexpected daemon argument `{}`",
                    other
                )))
            }
        }
        i += 1;
    }
    Ok(RefactCliCommand::Daemon {
        foreground,
        port,
    })
}

fn parse_run(args: &[OsString]) -> Result<RefactCliCommand, CliDispatchError> {
    if contains_help(args.iter().skip(2)) {
        return Ok(RefactCliCommand::Help(run_help_text()));
    }
    crate::daemon::run_cmd::parse_run_args(&args.iter().skip(2).cloned().collect::<Vec<_>>())
        .map(RefactCliCommand::Run)
        .map_err(|message| {
            if contains_json(args.iter().skip(2)) {
                json_usage_error(message)
            } else {
                usage_error(message)
            }
        })
}

fn parse_acp(args: &[OsString]) -> Result<RefactCliCommand, CliDispatchError> {
    let args = args.get(2..).unwrap_or_default();
    if contains_help(args.iter()) {
        return Ok(RefactCliCommand::Help(crate::acp::help_text()));
    }
    crate::acp::parse_args(args)
        .map(RefactCliCommand::Acp)
        .map_err(|message| {
            // Without `setup`, stdout belongs to the protocol.
            if args.first().is_some_and(|arg| arg == "setup") && contains_json(args.iter()) {
                json_usage_error(message)
            } else {
                usage_error(message)
            }
        })
}

fn parse_self_update(args: &[OsString]) -> Result<RefactCliCommand, CliDispatchError> {
    if contains_help(args.iter().skip(2)) {
        return Ok(RefactCliCommand::Help(self_update_help_text()));
    }
    refact_lsp::self_update::parse_self_update_args(
        &args.iter().skip(2).cloned().collect::<Vec<_>>(),
    )
    .map(RefactCliCommand::SelfUpdate)
    .map_err(usage_error)
}

fn parse_control(args: &[OsString]) -> Result<RefactCliCommand, CliDispatchError> {
    if contains_help(args.iter().skip(2)) {
        let subcommand = args
            .get(1)
            .and_then(|arg| arg.to_str())
            .and_then(crate::daemon::cli::subcommand_usage_text)
            .unwrap_or_else(help_text);
        return Ok(RefactCliCommand::Help(subcommand));
    }
    crate::daemon::cli::parse_cli_args(&args.iter().skip(1).cloned().collect::<Vec<_>>())
        .map(RefactCliCommand::Control)
        .map_err(|message| {
            if contains_json(args.iter().skip(2)) {
                json_usage_error(message)
            } else {
                usage_error(message)
            }
        })
}

fn contains_help<'a>(args: impl Iterator<Item = &'a OsString>) -> bool {
    args.filter_map(|arg| arg.to_str())
        .any(|arg| arg == "--help" || arg == "-h")
}

fn contains_json<'a>(args: impl Iterator<Item = &'a OsString>) -> bool {
    args.filter_map(|arg| arg.to_str())
        .any(|arg| arg == "--json")
}

fn clap_error(error: clap::Error) -> CliDispatchError {
    let exit_code = match error.kind() {
        ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => 0,
        _ => 1,
    };
    let use_stderr = error.use_stderr();
    CliDispatchError {
        message: error.to_string(),
        exit_code,
        use_stderr,
        kind: None,
        json: false,
    }
}

fn usage_error(message: String) -> CliDispatchError {
    CliDispatchError {
        message: format!("error: {}\n\n{}", message, help_text()),
        exit_code: 2,
        use_stderr: true,
        kind: None,
        json: false,
    }
}

fn json_usage_error(message: String) -> CliDispatchError {
    CliDispatchError {
        message: format!("error: {}\n\n{}", message, help_text()),
        exit_code: 2,
        use_stderr: false,
        kind: Some("usage"),
        json: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_preflight_distinguishes_exact_versions_from_paths_and_refuses_implicit_install() {
        use crate::daemon::cli::CliCommand;
        use crate::daemon::update_preview::{UpdateSource, UpdateTarget};

        let result = parse_from([
            "refact",
            "update",
            "all",
            "v8.7.1-main-298-86d0dde2",
            "--check",
            "--json",
        ])
        .unwrap();
        let RefactCliCommand::Control(options) = result else {
            panic!("expected control command")
        };
        assert_eq!(
            options.command,
            CliCommand::UpdateCheck {
                target: UpdateTarget::All,
                source: UpdateSource::Version("8.7.1-main-298-86d0dde2".to_string()),
                json: true,
            }
        );

        let result = parse_from([
            "refact",
            "update",
            "engine",
            "./target/refact-lsp",
            "--check",
        ])
        .unwrap();
        let RefactCliCommand::Control(options) = result else {
            panic!("expected control command")
        };
        assert_eq!(
            options.command,
            CliCommand::UpdateCheck {
                target: UpdateTarget::Engine,
                source: UpdateSource::Local("./target/refact-lsp".into()),
                json: false,
            }
        );

        for args in [
            vec!["refact", "update", "daemon", "8.9.0", "--json"],
            vec!["refact", "update", "worker", "8.9.0", "--check", "--json"],
            vec!["refact", "update", "daemon", "latest", "--check", "--json"],
        ] {
            let error = parse_from(args).unwrap_err();
            assert_eq!(error.exit_code, 2);
            assert!(error.json);
        }
    }

    #[test]
    fn https_dispatch_help_and_json_usage() {
        assert!(matches!(
            parse_from(["refact", "https", "status", "--json"]).unwrap(),
            RefactCliCommand::Control(_)
        ));
        let RefactCliCommand::Help(help) = parse_from(["refact", "https", "--help"]).unwrap()
        else {
            panic!("expected HTTPS help")
        };
        assert!(help_text().contains("https <COMMAND>"));
        assert!(help.contains("enable [--local-only]"));
        assert!(help.contains("approve <id> <code>"));
        assert!(help.contains("mDNS"));
        let error = parse_from(["refact", "https", "approve", "request", "--json"]).unwrap_err();
        assert_eq!(error.exit_code, 2);
        assert_eq!(error.kind, Some("usage"));
        assert!(error.json);
    }

    #[test]
    fn runtime_dispatch_help_and_json_usage() {
        assert!(matches!(
            parse_from(["refact", "runtime", "status", "--json"]).unwrap(),
            RefactCliCommand::Control(_)
        ));
        let RefactCliCommand::Help(help) =
            parse_from(["refact", "runtime", "stage", "--help"]).unwrap()
        else {
            panic!("expected runtime help")
        };
        assert!(help.contains("it does not install"));
        assert!(help.contains("IDE-owned"));
        assert!(help.contains("Actions URLs"));
        assert!(help_text().contains("runtime <COMMAND>"));
        for args in [
            vec!["refact", "runtime", "install", "--json"],
            vec!["refact", "runtime", "stage", "--json"],
        ] {
            let error = parse_from(args).unwrap_err();
            assert_eq!(error.exit_code, 2);
            assert!(error.json);
            assert_eq!(error.kind, Some("usage"));
        }
        assert!(matches!(
            parse_from(["refact", "self-update", "--check"]).unwrap(),
            RefactCliCommand::SelfUpdate(_)
        ));
    }

    #[test]
    fn parse_worker_tail_flags() {
        let command = parse_from([
            "refact",
            "worker",
            "--http-port",
            "1234",
            "-w",
            "/tmp",
            "--daemon-endpoint",
            "http://127.0.0.1:8488",
            "--project-id",
            "abc123",
        ])
        .unwrap();
        match command {
            RefactCliCommand::Worker(cmdline) => {
                assert_eq!(cmdline.http_port, 1234);
                assert_eq!(cmdline.workspace_folder, "/tmp");
                assert_eq!(cmdline.daemon_endpoint, "http://127.0.0.1:8488");
                assert_eq!(cmdline.project_id, "abc123");
            }
            _ => panic!("expected worker command"),
        }
    }

    #[test]
    fn parse_daemon_port() {
        assert!(matches!(
            parse_from(["refact", "daemon", "--port", "9000"]).unwrap(),
            RefactCliCommand::Daemon {
                foreground: false,
                port: Some(9000)
            }
        ));
        assert!(matches!(
            parse_from(["refact", "daemon", "--foreground", "--port", "0"]).unwrap(),
            RefactCliCommand::Daemon {
                foreground: true,
                port: Some(0)
            }
        ));
    }

    #[test]
    fn parse_vscode_daemon_spawn_argv() {
        assert!(matches!(
            parse_from(["refact", "daemon"]).unwrap(),
            RefactCliCommand::Daemon {
                foreground: false,
                port: None
            }
        ));
        assert!(matches!(
            parse_from(["refact", "daemon", "--port", "9000"]).unwrap(),
            RefactCliCommand::Daemon {
                foreground: false,
                port: Some(9000)
            }
        ));
    }

    #[test]
    fn parse_daemon_port_rejects_invalid_values() {
        let missing = parse_from(["refact", "daemon", "--port"]).unwrap_err();
        assert_eq!(missing.exit_code, 2);
        assert!(missing.message.contains("--port requires a port number"));

        let invalid = parse_from(["refact", "daemon", "--port", "banana"]).unwrap_err();
        assert_eq!(invalid.exit_code, 2);
        assert!(invalid.message.contains("invalid daemon port `banana`"));

        let too_big = parse_from(["refact", "daemon", "--port", "70000"]).unwrap_err();
        assert_eq!(too_big.exit_code, 2);
        assert!(too_big.message.contains("invalid daemon port `70000`"));
    }

    #[test]
    fn parse_run_defaults() {
        let command = parse_from(["refact", "run", "say hi"]).unwrap();
        match command {
            RefactCliCommand::Run(options) => {
                assert_eq!(options.prompt, "say hi");
                assert_eq!(
                    options.approve,
                    crate::daemon::run_cmd::ApprovalPolicy::Deny
                );
                assert_eq!(options.mode, crate::daemon::run_cmd::RunMode::Agent);
            }
            _ => panic!("expected run command"),
        }
    }

    #[test]
    fn acp_usage_errors_reach_stdout_only_from_setup() {
        assert!(matches!(
            parse_from(["refact", "acp", "--no-start"]).unwrap(),
            RefactCliCommand::Acp(crate::acp::AcpCommand::Serve(_))
        ));
        assert!(matches!(
            parse_from(["refact", "acp", "setup", "--client", "zed", "--check"]).unwrap(),
            RefactCliCommand::Acp(crate::acp::AcpCommand::Setup(_))
        ));
        let RefactCliCommand::Help(help) = parse_from(["refact", "acp", "--help"]).unwrap() else {
            panic!("expected ACP help")
        };
        // `refact acp setup --command` recognizes a binary with an acp command by this.
        assert!(help.starts_with("refact acp"));

        let serve = parse_from(["refact", "acp", "--json"]).unwrap_err();
        assert_eq!(
            (serve.exit_code, serve.use_stderr, serve.json),
            (2, true, false)
        );
        let setup = parse_from(["refact", "acp", "setup", "--json"]).unwrap_err();
        assert_eq!(
            (setup.exit_code, setup.kind, setup.json),
            (2, Some("usage"), true)
        );
    }

    #[test]
    fn json_usage_errors_are_marked_for_machine_output() {
        let run = parse_from(["refact", "run", "--json"]).unwrap_err();
        assert_eq!(run.exit_code, 2);
        assert!(run.json);
        assert_eq!(run.kind, Some("usage"));

        let control = parse_from(["refact", "logs", "--json", "-f"]).unwrap_err();
        assert_eq!(control.exit_code, 2);
        assert!(control.json);
        assert_eq!(control.kind, Some("usage"));
    }
}
