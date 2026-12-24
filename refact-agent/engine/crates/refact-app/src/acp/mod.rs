//! `refact acp`: Refact as an Agent Client Protocol agent of the user's daemon.

mod backend;
mod jsonc;
mod log;
mod records;
mod setup;
mod stdio;
mod workspace;

use std::ffi::OsString;
use std::fs::File;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol::ByteStreams;
use refact_acp::features::OpenFiles;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
use tokio_util::sync::CancellationToken;

pub use backend::DaemonBackend;
pub use setup::{Client, SetupAction, SetupOptions};
pub use stdio::take_stdout;

/// How long the agent may take to withdraw what it lent to chats after the client is gone.
const FAREWELL: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcpCommand {
    Serve(ServeOptions),
    Setup(SetupOptions),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServeOptions {
    /// Fail instead of starting a daemon.
    pub no_start: bool,
    pub log_file: Option<PathBuf>,
    pub open_files: OpenFiles,
}

pub fn help_text() -> &'static str {
    "refact acp [OPTIONS]\nrefact acp setup --client jetbrains|zed [OPTIONS]\n\nRun Refact as an Agent Client Protocol (ACP) agent on stdin and stdout, for JetBrains Air,\nZed and other ACP editors. The editor starts this command. Its sessions are ordinary Refact\nchats in the daemon, which is started when it does not run.\n\nOPTIONS:\n    --no-start                  Fail instead of starting the daemon\n    --log-file <path>           Write the log here instead of logs/acp.log in Refact's\n                                daemon directory. RUST_LOG sets its detail\n    --open-files auto|on|off    Read and edit files through the editor, with your unsaved changes:\n                                in editors that are known to do it well (auto, the default), in\n                                every editor that offers it (on), or in none (off)\n    -h, --help                  Print this help text\n\nSETUP OPTIONS:\n    --client jetbrains|zed      Add Refact to ~/.jetbrains/acp.json or to Zed's settings.json\n    --command <path>            Absolute path of the refact binary the editor should start\n                                (default: this one)\n    --file <path>               Edit this file instead\n    --check                     Report what adding would find, and change nothing\n    --remove                    Remove the entry that this command added\n    --replace                   Overwrite an entry named Refact that it did not add\n    --json                      Emit JSON output"
}

pub fn parse_args(args: &[OsString]) -> Result<AcpCommand, String> {
    if args.first().is_some_and(|first| first == "setup") {
        return setup::parse_args(&args[1..]).map(AcpCommand::Setup);
    }
    let mut options = ServeOptions::default();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.to_string_lossy().as_ref() {
            "--no-start" => options.no_start = true,
            "--log-file" => options.log_file = Some(path_value("--log-file", args.next())?),
            "--open-files" => {
                options.open_files = match args.next().and_then(|value| value.to_str()) {
                    Some("auto") => OpenFiles::Auto,
                    Some("on") => OpenFiles::On,
                    Some("off") => OpenFiles::Off,
                    _ => return Err("--open-files requires auto, on or off".into()),
                }
            }
            other => return Err(format!("unexpected acp argument `{other}`")),
        }
    }
    Ok(AcpCommand::Serve(options))
}

fn path_value(name: &str, value: Option<&OsString>) -> Result<PathBuf, String> {
    value
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| format!("{name} requires a path"))
}

/// Edits an editor's configuration and returns the exit code.
pub fn run_setup(options: SetupOptions) -> i32 {
    setup::run(options)
}

/// Serves the editor on stdin and `stdout`, and returns the exit code.
pub async fn serve(options: ServeOptions, stdout: File) -> i32 {
    let log_file = options
        .log_file
        .unwrap_or_else(|| crate::daemon::paths::logs_dir().join("acp.log"));
    let _log = log::start(&log_file);
    tracing::info!(version = refact_lsp::version::VERSION, "refact acp started");

    let backend = Arc::new(backend::DaemonBackend::new(!options.no_start));
    let (stop, ended) = (CancellationToken::new(), CancellationToken::new());
    let input = stdio::Input::new(tokio::io::stdin(), stop.clone(), ended.clone());
    let transport = ByteStreams::new(
        tokio::fs::File::from_std(stdout).compat_write(),
        input.compat(),
    );
    let serving = refact_acp::serve(backend, options.open_files, transport);
    let overdue = async {
        tokio::select! {
            () = stdio::parent_exit() => tracing::info!("the editor is gone"),
            () = stdio::stop_signal() => tracing::info!("asked to stop"),
            () = ended.cancelled() => {}
        }
        stop.cancel();
        tokio::time::sleep(FAREWELL).await;
    };
    let code = tokio::select! {
        served = serving => match served {
            Ok(()) => 0,
            Err(error) => {
                tracing::warn!(code = i32::from(error.code), "refact acp failed");
                1
            }
        },
        () = overdue => {
            tracing::warn!("refact acp did not finish in time after the editor left");
            0
        }
    };
    tracing::info!("refact acp ended");
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<AcpCommand, String> {
        parse_args(&args.iter().map(OsString::from).collect::<Vec<_>>())
    }

    #[test]
    fn serve_options_are_parsed_and_others_refused() {
        assert_eq!(
            parse(&[]).unwrap(),
            AcpCommand::Serve(ServeOptions::default())
        );
        assert_eq!(
            parse(&["--no-start", "--log-file", "/tmp/acp.log"]).unwrap(),
            AcpCommand::Serve(ServeOptions {
                no_start: true,
                log_file: Some("/tmp/acp.log".into()),
                ..Default::default()
            })
        );
        for (value, open_files) in [
            ("auto", OpenFiles::Auto),
            ("on", OpenFiles::On),
            ("off", OpenFiles::Off),
        ] {
            let expected = ServeOptions {
                open_files,
                ..Default::default()
            };
            let parsed = parse(&["--open-files", value]).unwrap();
            assert_eq!(parsed, AcpCommand::Serve(expected));
        }
        for args in [
            &["--log-file"][..],
            &["--log-file", ""],
            &["--open-files"],
            &["--open-files", "yes"],
            &["--open-files", "--no-start"],
            &["--start"],
            &["x"],
        ] {
            assert!(parse(args).is_err(), "{args:?}");
        }
    }
}
