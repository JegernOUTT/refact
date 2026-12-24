use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use futures::StreamExt;
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use serde::{Deserialize, Serialize};
use refact_runtime_api::event_bus::{Interest, Scope, Topic};
use serde_json::{json, Value};
use unicode_width::UnicodeWidthStr;

use crate::daemon::client::{self, DaemonClientError, DaemonPingStatus};
use crate::daemon::events::DaemonEvent;
use crate::daemon::projects::ProjectEntry;
use crate::daemon::state::{DaemonInfo, WorkerRow};
use crate::daemon::supervisor::WorkerState;
use crate::daemon::update_preview::{self, UpdateSource, UpdateTarget};
use refact_self_update::runtime_selection::{RuntimeSelection, SelectionSpec};
use crate::daemon::runtime_coordinator::{RevisionRequest, SelectRequest, StageKey};

mod accounts;
pub use accounts::AccountCommand;
mod https;
pub use https::HttpsCommand;
#[cfg(target_os = "linux")]
mod uninstall;

const UNINSTALL_MANUAL: &str = "Use the package manager or IDE extension manager that installed Refact. For a manual installation, stop its daemon and remove only its executable and PATH entries yourself.";

#[cfg(not(test))]
const EVENT_FOLLOW_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(test)]
const EVENT_FOLLOW_CONNECT_TIMEOUT: Duration = Duration::from_millis(200);
const API_PATH_SEGMENT: &AsciiSet = &CONTROLS
    .add(b'/')
    .add(b'?')
    .add(b'#')
    .add(b'[')
    .add(b']')
    .add(b'@')
    .add(b':');

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliCommand {
    Accounts {
        command: AccountCommand,
        json: bool,
    },
    Https {
        command: HttpsCommand,
        json: bool,
    },
    Runtime {
        command: RuntimeCommand,
        json: bool,
    },
    UpdateCheck {
        target: UpdateTarget,
        source: UpdateSource,
        json: bool,
    },
    UpdateEngine {
        source: UpdateSource,
    },
    Background {
        json: bool,
    },
    SetHost {
        host: std::net::IpAddr,
        json: bool,
    },
    Ps {
        json: bool,
    },
    Cron {
        command: CronCommand,
        json: bool,
    },
    Projects {
        command: ProjectsCommand,
        json: bool,
    },
    Restart {
        target: Option<String>,
        daemon: bool,
        json: bool,
    },
    Stop {
        target: Option<String>,
        daemon: bool,
        json: bool,
    },
    Uninstall {
        apply: bool,
        json: bool,
    },
    Logs {
        target: Option<String>,
        daemon: bool,
        follow: bool,
        json: bool,
    },
    Events {
        kind: Option<String>,
        follow: bool,
        json: bool,
    },
    Status {
        json: bool,
    },
    Doctor {
        json: bool,
    },
    Version {
        json: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectsCommand {
    List,
    Open { path: PathBuf },
    Pin { target: String },
    Unpin { target: String },
    Forget { target: String },
    Prune { apply: bool },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeCommand {
    Status {
        key: Option<(String, u64)>,
    },
    Plan {
        key: Option<(String, u64)>,
    },
    Select {
        revision: u64,
        selection: RuntimeSelection,
    },
    Resolve {
        revision: u64,
    },
    Stage {
        revision: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CronCommand {
    List { project: Option<String> },
    Add(CronAddOptions),
    Run { project: Option<String>, id: String },
    Remove { project: Option<String>, id: String },
    Pause { project: Option<String>, id: String },
    Resume { project: Option<String>, id: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronAddOptions {
    pub project: Option<String>,
    pub cron: Option<String>,
    pub every: Option<String>,
    pub at: Option<String>,
    pub tz: Option<String>,
    pub hook_id: Option<String>,
    pub prompt: Option<String>,
    pub command: Option<String>,
    pub command_argv: Option<Vec<String>>,
    pub cwd: Option<String>,
    pub timeout_secs: Option<u64>,
    pub delivery: CronDeliveryArg,
    pub recurring: Option<bool>,
    pub durable: bool,
    pub isolated: bool,
    pub description: String,
    pub chat_id: Option<String>,
    pub mode: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CronDeliveryArg {
    Chat,
    Webhook {
        url: String,
        token: Option<String>,
    },
    Notifier {
        integration_id: String,
        target: Option<String>,
    },
    None,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliOptions {
    pub command: CliCommand,
}

impl CliOptions {
    fn json_output(&self) -> bool {
        match &self.command {
            CliCommand::UpdateEngine {
                ..
            } => false,
            CliCommand::Runtime {
                json, ..
            }
            | CliCommand::Accounts {
                json, ..
            }
            | CliCommand::Https {
                json, ..
            }
            | CliCommand::UpdateCheck {
                json, ..
            } => *json,
            CliCommand::Background {
                json,
            }
            | CliCommand::SetHost {
                json, ..
            }
            | CliCommand::Ps {
                json,
            }
            | CliCommand::Cron {
                json, ..
            }
            | CliCommand::Projects {
                json, ..
            }
            | CliCommand::Restart {
                json, ..
            }
            | CliCommand::Stop {
                json, ..
            }
            | CliCommand::Uninstall {
                json, ..
            }
            | CliCommand::Logs {
                json, ..
            }
            | CliCommand::Events {
                json, ..
            }
            | CliCommand::Status {
                json,
            }
            | CliCommand::Doctor {
                json,
            }
            | CliCommand::Version {
                json,
            } => *json,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub pid: u32,
    pub version: String,
    pub port: u16,
    pub started_at_ms: u64,
    #[serde(default)]
    pub uptime_secs: u64,
    #[serde(default)]
    pub workers: u64,
    #[serde(default)]
    pub cron_pending: std::collections::HashMap<String, u64>,
}

#[derive(Debug, Serialize)]
struct PsOutput {
    daemon: DaemonStatus,
    workers: Vec<WorkerRow>,
}

#[derive(Debug, Serialize)]
struct ProjectsOutput {
    projects: Vec<ProjectEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DoctorCheck {
    pub name: String,
    pub ok: bool,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DoctorReport {
    pub checks: Vec<DoctorCheck>,
}

impl DoctorReport {
    pub fn exit_code(&self) -> i32 {
        if self.checks.iter().all(|check| check.ok) {
            0
        } else {
            1
        }
    }
}

#[derive(Debug)]
pub struct CliError {
    pub message: String,
    pub exit_code: i32,
}

impl CliError {
    fn usage(message: impl Into<String>) -> Self {
        Self {
            message: format!("error: {}\n\n{}", message.into(), usage_text()),
            exit_code: 2,
        }
    }

    fn runtime(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            exit_code: 1,
        }
    }
}

pub fn parse_cli_args(args: &[std::ffi::OsString]) -> Result<CliOptions, String> {
    let mut args = args
        .iter()
        .map(|arg| arg.to_string_lossy().to_string())
        .collect::<Vec<_>>();
    if args.is_empty() {
        return Err(usage_text().to_string());
    }
    let subcommand = args.remove(0);
    let options = match subcommand.as_str() {
        "--background" => CliOptions {
            command: CliCommand::Background {
                json: take_flag(&mut args, "--json")?,
            },
        },
        "--set-host" => {
            let json = take_flag(&mut args, "--json")?;
            let host = take_one(&mut args, "HTTPS bind address")?
                .parse()
                .map_err(|_| "--set-host requires an IPv4 or IPv6 address")?;
            CliOptions {
                command: CliCommand::SetHost {
                    host,
                    json,
                },
            }
        }
        "ps" => CliOptions {
            command: CliCommand::Ps {
                json: take_flag(&mut args, "--json")?,
            },
        },
        "users" | "multi-user" => return accounts::parse(&subcommand, &args),
        "https" => return https::parse(&args),
        "cron" => parse_cron(&mut args)?,
        "runtime" => parse_runtime(&mut args)?,
        "update" => parse_update_check(&mut args)?,
        "projects" => parse_projects(&mut args)?,
        "restart" => parse_restart_stop(&mut args, true)?,
        "stop" => parse_restart_stop(&mut args, false)?,
        "uninstall" => CliOptions {
            command: CliCommand::Uninstall {
                apply: take_flag(&mut args, "--apply")?,
                json: take_flag(&mut args, "--json")?,
            },
        },
        "logs" => parse_logs(&mut args)?,
        "events" => parse_events(&mut args)?,
        "status" | "--status" => CliOptions {
            command: CliCommand::Status {
                json: take_flag(&mut args, "--json")?,
            },
        },
        "doctor" => CliOptions {
            command: CliCommand::Doctor {
                json: take_flag(&mut args, "--json")?,
            },
        },
        "version" => CliOptions {
            command: CliCommand::Version {
                json: take_flag(&mut args, "--json")?,
            },
        },
        _ => {
            return Err(format!(
                "unknown subcommand `{subcommand}`\n\n{}",
                usage_text()
            ))
        }
    };
    if !args.is_empty() {
        return Err(format!(
            "unexpected argument `{}`\n\n{}",
            args[0],
            usage_text()
        ));
    }
    Ok(options)
}

fn parse_update_check(args: &mut Vec<String>) -> Result<CliOptions, String> {
    let json = take_flag(args, "--json")?;
    let check = take_flag(args, "--check")?;
    let target = UpdateTarget::try_from(take_one(args, "update target")?.as_str())?;
    let source = UpdateSource::try_from(take_one(args, "version or local build path")?)?;
    if !check {
        if target != UpdateTarget::Engine {
            return Err(
                "daemon and all currently require --check; component installation is not available"
                    .into(),
            );
        }
        if json {
            return Err(
                "engine installation requires interactive approval; use --check for JSON output"
                    .into(),
            );
        }
        return Ok(CliOptions {
            command: CliCommand::UpdateEngine {
                source,
            },
        });
    }
    Ok(CliOptions {
        command: CliCommand::UpdateCheck {
            target,
            source,
            json,
        },
    })
}

fn parse_runtime(args: &mut Vec<String>) -> Result<CliOptions, String> {
    use refact_self_update::runtime_manifest::Channel;
    let action = take_one(args, "runtime command")?;
    let mut values = std::collections::HashMap::new();
    let mut json = false;
    while !args.is_empty() {
        let flag = args.remove(0);
        if flag == "--json" && !json {
            json = true;
            continue;
        }
        let allowed = match action.as_str() {
            "status" | "plan" => matches!(flag.as_str(), "--revision" | "--manifest-digest"),
            "select" => matches!(
                flag.as_str(),
                "--revision" | "--source" | "--channel" | "--local"
            ),
            "resolve" | "stage" => flag == "--revision",
            _ => return Err(format!("unknown runtime command `{action}`")),
        };
        if !allowed || values.contains_key(&flag) {
            return Err(format!("unexpected or duplicate runtime option `{flag}`"));
        }
        let value = take_one(args, &format!("value for {flag}"))?;
        if value.starts_with('-') {
            return Err(format!("missing value for {flag}"));
        }
        values.insert(flag, value);
    }
    let revision = values
        .remove("--revision")
        .map(|v| {
            if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
                return Err("--revision requires an unsigned integer".to_string());
            }
            v.parse::<u64>()
                .map_err(|_| "invalid --revision".to_string())
        })
        .transpose()?;
    let command = match action.as_str() {
        "status" | "plan" => {
            let key = match (values.remove("--manifest-digest"), revision) {
                (None, None) => None,
                (Some(digest), Some(revision)) if revision > 0 && digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) => Some((digest, revision)),
                _ => return Err("provide --manifest-digest (64 lowercase hex characters) and positive --revision together".into()),
            };
            if action == "plan" {
                RuntimeCommand::Plan {
                    key,
                }
            } else {
                RuntimeCommand::Status {
                    key,
                }
            }
        }
        "select" => {
            let revision =
                revision.ok_or("select requires --revision (0 for initial selection)")?;
            let selection = match (values.remove("--local"), values.remove("--source"), values.remove("--channel")) {
                (Some(absolute_path), None, None) => RuntimeSelection::try_from(SelectionSpec::Local { absolute_path })?,
                (None, Some(source), Some(channel)) => {
                    let channel = match channel.as_str() {
                        "stable" => Channel::Stable, "preview" => Channel::Preview, "nightly" => Channel::Nightly,
                        _ => return Err("--channel must be stable, preview, or nightly".into()),
                    };
                    refact_self_update::public_release::parse_source_url(&source, channel).map_err(|e| format!("invalid runtime source: {e:?}"))?
                }
                _ => return Err("select requires --source URL --channel stable|preview|nightly, or --local <absolute-path> alone".into()),
            };
            RuntimeCommand::Select {
                revision,
                selection,
            }
        }
        "resolve" | "stage" => {
            let revision = revision
                .filter(|v| *v > 0)
                .ok_or("resolve/stage requires positive --revision")?;
            if action == "resolve" {
                RuntimeCommand::Resolve {
                    revision,
                }
            } else {
                RuntimeCommand::Stage {
                    revision,
                }
            }
        }
        _ => return Err(format!("unknown runtime command `{action}`")),
    };
    Ok(CliOptions {
        command: CliCommand::Runtime {
            command,
            json,
        },
    })
}

fn parse_cron(args: &mut Vec<String>) -> Result<CliOptions, String> {
    let json = take_flag(args, "--json")?;
    let command_name = take_one(args, "cron command")?;
    let command = match command_name.as_str() {
        "list" => CronCommand::List {
            project: take_option(args, "--project")?,
        },
        "add" => CronCommand::Add(parse_cron_add(args)?),
        "run" => CronCommand::Run {
            project: take_option(args, "--project")?,
            id: take_one(args, "id")?,
        },
        "rm" | "remove" => CronCommand::Remove {
            project: take_option(args, "--project")?,
            id: take_one(args, "id")?,
        },
        "pause" => CronCommand::Pause {
            project: take_option(args, "--project")?,
            id: take_one(args, "id")?,
        },
        "resume" => CronCommand::Resume {
            project: take_option(args, "--project")?,
            id: take_one(args, "id")?,
        },
        other => {
            return Err(format!(
                "unknown cron command `{other}`\n\n{}",
                usage_text()
            ))
        }
    };
    Ok(CliOptions {
        command: CliCommand::Cron {
            command,
            json,
        },
    })
}

fn parse_cron_add(args: &mut Vec<String>) -> Result<CronAddOptions, String> {
    let project = take_option(args, "--project")?;
    let cron = take_option(args, "--cron")?;
    let every = take_option(args, "--every")?;
    let at = take_option(args, "--at")?;
    let tz = take_option(args, "--tz")?;
    let hook_id = take_option(args, "--hook-id")?;
    let prompt = take_option(args, "--prompt")?;
    let command = take_option(args, "--command")?;
    let command_argv = take_option(args, "--command-argv")?
        .map(|value| {
            serde_json::from_str::<Vec<String>>(&value)
                .map_err(|error| format!("--command-argv requires a JSON string array: {error}"))
        })
        .transpose()?;
    let cwd = take_option(args, "--cwd")?;
    let timeout_secs = take_option(args, "--timeout-secs")?
        .map(|value| parse_positive_u64(&value, "--timeout-secs"))
        .transpose()?;
    let delivery = parse_cron_delivery(args)?;
    let recurring = take_optional_bool(args, "--recurring")?;
    let durable = take_flag(args, "--durable")?;
    let isolated = take_flag(args, "--isolated")?;
    let chat_id = take_option(args, "--chat-id")?;
    let mode = take_option(args, "--mode")?;
    let description = match take_option(args, "--description")? {
        Some(description) => description,
        None => take_one(args, "--description")?,
    };
    if description.trim().is_empty() {
        return Err("--description must not be empty".to_string());
    }
    if description.chars().count() > 80 {
        return Err("--description must be at most 80 characters".to_string());
    }
    if cron.is_none() && every.is_none() && at.is_none() && hook_id.is_none() {
        return Err("one of --cron, --every, --at, or --hook-id is required".to_string());
    }
    let action_count = usize::from(prompt.is_some())
        + usize::from(command.is_some())
        + usize::from(command_argv.is_some());
    if action_count != 1 {
        return Err(
            "exactly one of --prompt, --command, or --command-argv is required".to_string(),
        );
    }
    Ok(CronAddOptions {
        project,
        cron,
        every,
        at,
        tz,
        hook_id,
        prompt,
        command,
        command_argv,
        cwd,
        timeout_secs,
        delivery,
        recurring,
        durable,
        isolated,
        description: description.trim().to_string(),
        chat_id,
        mode,
    })
}

fn parse_cron_delivery(args: &mut Vec<String>) -> Result<CronDeliveryArg, String> {
    let delivery = take_option(args, "--delivery")?.unwrap_or_else(|| "chat".to_string());
    match delivery.as_str() {
        "chat" => Ok(CronDeliveryArg::Chat),
        "none" => Ok(CronDeliveryArg::None),
        "webhook" => Ok(CronDeliveryArg::Webhook {
            url: take_option(args, "--webhook-url")?
                .ok_or_else(|| "--delivery webhook requires --webhook-url".to_string())?,
            token: take_option(args, "--webhook-token")?,
        }),
        "notifier" => Ok(CronDeliveryArg::Notifier {
            integration_id: take_option(args, "--notifier")?
                .ok_or_else(|| "--delivery notifier requires --notifier".to_string())?,
            target: take_option(args, "--notifier-target")?,
        }),
        other => Err(format!(
            "--delivery must be chat, webhook, notifier, or none; got `{other}`"
        )),
    }
}

fn take_optional_bool(args: &mut Vec<String>, flag: &str) -> Result<Option<bool>, String> {
    take_option(args, flag)?
        .map(|value| parse_bool(&value, flag))
        .transpose()
}

fn parse_bool(value: &str, flag: &str) -> Result<bool, String> {
    match value {
        "true" | "1" | "yes" => Ok(true),
        "false" | "0" | "no" => Ok(false),
        _ => Err(format!("{flag} requires true or false")),
    }
}

fn parse_positive_u64(value: &str, flag: &str) -> Result<u64, String> {
    let parsed = value
        .parse::<u64>()
        .map_err(|_| format!("{flag} requires a positive integer"))?;
    if parsed == 0 {
        return Err(format!("{flag} requires a positive integer"));
    }
    Ok(parsed)
}

fn parse_projects(args: &mut Vec<String>) -> Result<CliOptions, String> {
    let json = take_flag(args, "--json")?;
    let command = if args.is_empty() {
        ProjectsCommand::List
    } else {
        match args.remove(0).as_str() {
            "open" => ProjectsCommand::Open {
                path: PathBuf::from(take_one(args, "path")?),
            },
            "pin" => ProjectsCommand::Pin {
                target: take_one(args, "id|path")?,
            },
            "unpin" => ProjectsCommand::Unpin {
                target: take_one(args, "id|path")?,
            },
            "forget" => ProjectsCommand::Forget {
                target: take_one(args, "id|path")?,
            },
            "prune" => ProjectsCommand::Prune {
                apply: take_flag(args, "--apply")?,
            },
            other => {
                return Err(format!(
                    "unknown projects command `{other}`\n\n{}",
                    usage_text()
                ))
            }
        }
    };
    Ok(CliOptions {
        command: CliCommand::Projects {
            command,
            json,
        },
    })
}

fn parse_restart_stop(args: &mut Vec<String>, restart: bool) -> Result<CliOptions, String> {
    let json = take_flag(args, "--json")?;
    let daemon = take_flag(args, "--daemon")?;
    let target = if daemon {
        None
    } else {
        Some(take_one(args, "id|path")?)
    };
    let command = if restart {
        CliCommand::Restart {
            target,
            daemon,
            json,
        }
    } else {
        CliCommand::Stop {
            target,
            daemon,
            json,
        }
    };
    Ok(CliOptions {
        command,
    })
}

fn parse_logs(args: &mut Vec<String>) -> Result<CliOptions, String> {
    let json = take_flag(args, "--json")?;
    let follow_short = take_flag(args, "-f")?;
    let follow_long = take_flag(args, "--follow")?;
    let follow = follow_short || follow_long;
    let daemon = take_flag(args, "--daemon")?;
    let target = if args.is_empty() {
        None
    } else {
        Some(args.remove(0))
    };
    if json && follow {
        return Err("logs --json is incompatible with -f/--follow".to_string());
    }
    if daemon && target.is_some() {
        return Err("logs --daemon does not accept a project target".to_string());
    }
    Ok(CliOptions {
        command: CliCommand::Logs {
            target,
            daemon,
            follow,
            json,
        },
    })
}

fn parse_events(args: &mut Vec<String>) -> Result<CliOptions, String> {
    let json = take_flag(args, "--json")?;
    let follow_short = take_flag(args, "-f")?;
    let follow_long = take_flag(args, "--follow")?;
    let follow = follow_short || follow_long;
    let kind = take_option(args, "--kind")?;
    if json && follow {
        return Err("events --json is incompatible with -f/--follow".to_string());
    }
    Ok(CliOptions {
        command: CliCommand::Events {
            kind,
            follow,
            json,
        },
    })
}

fn take_flag(args: &mut Vec<String>, flag: &str) -> Result<bool, String> {
    let mut found = false;
    args.retain(|arg| {
        if arg == flag {
            found = true;
            false
        } else {
            true
        }
    });
    Ok(found)
}

fn take_option(args: &mut Vec<String>, flag: &str) -> Result<Option<String>, String> {
    if let Some(index) = args.iter().position(|arg| arg == flag) {
        args.remove(index);
        if index >= args.len() {
            return Err(format!("missing value for {flag}"));
        }
        return Ok(Some(args.remove(index)));
    }
    Ok(None)
}

fn take_one(args: &mut Vec<String>, name: &str) -> Result<String, String> {
    if args.is_empty() {
        Err(format!("missing {name}"))
    } else {
        Ok(args.remove(0))
    }
}

pub async fn run(options: CliOptions) -> i32 {
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    run_with_io(options, &mut stdout, &mut stderr).await
}

pub async fn run_with_io(
    options: CliOptions,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let json_output = options.json_output();
    match run_inner(options, stdout).await {
        Ok(code) => code,
        Err(error) => {
            if json_output {
                let _ = print_json(
                    stdout,
                    &json!({"ok": false, "error": error.message, "exit_code": error.exit_code}),
                );
            } else {
                let _ = writeln!(stderr, "{}", error.message);
            }
            error.exit_code
        }
    }
}

async fn run_inner(options: CliOptions, out: &mut dyn Write) -> Result<i32, CliError> {
    match options.command {
        CliCommand::Accounts {
            command,
            json,
        } => accounts::run(command, json, out).await,
        CliCommand::Https {
            command,
            json,
        } => https::run(command, json, out).await,
        CliCommand::UpdateEngine {
            source,
        } => run_engine_update(source, out).await,
        CliCommand::UpdateCheck {
            target,
            source,
            json: json_output,
        } => {
            let candidate = update_preview::inspect(source)
                .await
                .map_err(CliError::runtime)?;
            let available = candidate.host_available();
            if !json_output {
                writeln!(
                    out,
                    "Update preflight only; no download, installation, or restart."
                )
                .map_err(write_error)?;
            }
            print_json(
                out,
                &json!({"target": target, "host_available": available, "candidate": candidate}),
            )?;
            Ok(if available { 0 } else { 1 })
        }
        CliCommand::Runtime {
            command,
            json,
        } => {
            let daemon = existing_daemon().await?;
            run_runtime(&daemon, command, json, out).await
        }
        CliCommand::Background {
            json,
        } => run_background(json, out).await,
        CliCommand::SetHost {
            host,
            json,
        } => run_set_host(host, json, out).await,
        CliCommand::Doctor {
            json,
        } => {
            let report = doctor_report().await;
            if json {
                print_json(out, &report)?;
            } else {
                write_doctor(out, &report)?;
            }
            Ok(report.exit_code())
        }
        CliCommand::Version {
            json,
        } => run_version(json, out).await,
        CliCommand::Restart {
            daemon: true,
            json,
            ..
        } => restart_daemon(json, out).await,
        CliCommand::Stop {
            daemon: true,
            json,
            ..
        } => stop_daemon(json, out).await,
        CliCommand::Uninstall {
            apply,
            json,
        } => {
            #[cfg(target_os = "linux")]
            return uninstall::run(apply, json, out).await;
            #[cfg(not(target_os = "linux"))]
            {
                let _ = (apply, json, out);
                Err(CliError::runtime(format!(
                    "Built-in uninstall supports only Linux standalone installations. {UNINSTALL_MANUAL}"
                )))
            }
        }
        CliCommand::Ps {
            json,
        } => {
            let daemon = ensure_daemon().await?;
            let mut snapshots =
                daemon_snapshots(&daemon, &[Topic::DaemonIdentity, Topic::DaemonWorkers]).await?;
            let (status, workers) = take_daemon_status(&mut snapshots)?;
            if json {
                print_json(
                    out,
                    &PsOutput {
                        daemon: status,
                        workers,
                    },
                )?;
            } else {
                write_ps(out, &status, &workers)?;
            }
            Ok(0)
        }
        CliCommand::Projects {
            command,
            json,
        } => run_projects(command, json, out).await,
        CliCommand::Cron {
            command,
            json,
        } => run_cron(command, json, out).await,
        CliCommand::Restart {
            target,
            json,
            ..
        } => {
            let daemon = existing_daemon().await?;
            let projects = list_projects(&daemon).await?;
            let id = resolve_target(&projects, target.as_deref().unwrap_or_default())?;
            let worker: Value =
                client_post_empty(&daemon, &format!("/daemon/v1/projects/{id}/restart")).await?;
            print_value(out, json, &worker, "restarted")?;
            Ok(0)
        }
        CliCommand::Stop {
            target,
            json,
            ..
        } => {
            let daemon = existing_daemon().await?;
            let projects = list_projects(&daemon).await?;
            let id = resolve_target(&projects, target.as_deref().unwrap_or_default())?;
            let worker: Value =
                client_post_empty(&daemon, &format!("/daemon/v1/projects/{id}/stop")).await?;
            print_value(out, json, &worker, "stopped")?;
            Ok(0)
        }
        CliCommand::Logs {
            target,
            daemon: daemon_logs,
            follow,
            json,
        } => run_logs(target, daemon_logs, follow, json, out).await,
        CliCommand::Events {
            kind,
            follow,
            json,
        } => run_events(kind, follow, json, out).await,
        CliCommand::Status {
            json,
        } => run_status(json, out).await,
    }
}

fn runtime_status_path(key: Option<(String, u64)>) -> String {
    let mut path = "/daemon/v1/runtime/staged-receipt".to_string();
    if let Some((manifest_digest, selection_revision)) = key {
        let key = StageKey {
            manifest_digest,
            selection_revision,
        };
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("manifest_digest", &key.manifest_digest)
            .append_pair("selection_revision", &key.selection_revision.to_string())
            .finish();
        path.push('?');
        path.push_str(&query);
    }
    path
}

async fn run_runtime(
    daemon: &DaemonInfo,
    command: RuntimeCommand,
    json_output: bool,
    out: &mut dyn Write,
) -> Result<i32, CliError> {
    let value: Value = match command {
        RuntimeCommand::Status {
            key,
        }
        | RuntimeCommand::Plan {
            key,
        } => match key {
            Some(key) => client_get(daemon, &runtime_status_path(Some(key))).await?,
            None => daemon_snapshot(daemon, Topic::DaemonRuntime).await?,
        },
        command => {
            // Validate the destination before reading configured native-user credentials.
            let base = runtime_loopback_url(daemon)?;
            let config = crate::daemon::config::load().await.map_err(|_| {
                CliError::runtime("cannot load daemon native-user authentication configuration")
            })?;
            let (username, password) = runtime_credentials(&config.auth)?;
            let (path, body) = runtime_mutation(command)?;
            runtime_post(&base, path, &body, username, password).await?
        }
    };
    if !json_output {
        writeln!(out, "Runtime observation/preparation only: no installation, activation, or restart. IDE plugins remain IDE-owned.").map_err(write_error)?;
    }
    print_json(out, &value)?;
    Ok(0)
}

async fn run_engine_update(source: UpdateSource, out: &mut dyn Write) -> Result<i32, CliError> {
    use std::io::IsTerminal;
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(CliError::runtime(
            "engine installation requires an interactive terminal; use --check for preflight",
        ));
    }
    let source = match source {
        UpdateSource::Version(version) => version,
        UpdateSource::Local(path) => std::path::absolute(path)
            .map_err(|e| CliError::runtime(e.to_string()))?
            .into_os_string()
            .into_string()
            .map_err(|_| CliError::runtime("local build path is not UTF-8"))?,
    };
    let daemon = existing_daemon().await?;
    let base = runtime_loopback_url(&daemon)?;
    let config = crate::daemon::config::load()
        .await
        .map_err(|_| CliError::runtime("cannot load daemon authentication configuration"))?;
    let credentials = runtime_credentials(&config.auth).map_err(|_| CliError::runtime("engine installation requires configured daemon username and password; use --check for offline preflight"))?;
    let report = engine_post(&base, "prepare", &json!({"source": source}), credentials).await?;
    print_json(out, &report.get("candidate"))?;
    let approval = report
        .get("approval")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            CliError::runtime(
                report
                    .get("blocked")
                    .and_then(Value::as_str)
                    .unwrap_or("engine installation could not be approved"),
            )
        })?;
    writeln!(
        out,
        "The daemon binary will not change. Managed workers must be stopped first."
    )
    .map_err(write_error)?;
    write!(out, "Download if needed and install this engine? [y/N] ").map_err(write_error)?;
    out.flush().map_err(write_error)?;
    let mut answer = String::new();
    io::stdin()
        .read_line(&mut answer)
        .map_err(|e| CliError::runtime(e.to_string()))?;
    if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        writeln!(out, "Cancelled; no engine was installed.").map_err(write_error)?;
        return Ok(0);
    }
    let response = engine_post(
        &base,
        "confirm",
        &json!({"approval": approval}),
        credentials,
    )
    .await?;
    print_json(out, &response)?;
    Ok(0)
}

async fn engine_post(
    base: &str,
    action: &str,
    body: &Value,
    credentials: (&str, &str),
) -> Result<Value, CliError> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(180))
        .build()
        .map_err(|_| CliError::runtime("could not build engine update HTTP client"))?;
    let request = client
        .post(format!("{base}/daemon/v1/update/engine/{action}"))
        .basic_auth(credentials.0, Some(credentials.1))
        .json(body);
    let mut response = request.send().await.map_err(|_| {
        CliError::runtime("engine update response unavailable; inspect the daemon before retry")
    })?;
    let status = response.status();
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| CliError::runtime("engine update response interrupted"))?
    {
        if chunk.len() > (64 * 1024usize).saturating_sub(bytes.len()) {
            return Err(CliError::runtime("engine update response too large"));
        }
        bytes.extend_from_slice(&chunk);
    }
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| {
        CliError::runtime(format!("engine update returned HTTP {status} without JSON"))
    })?;
    if !status.is_success() {
        let detail = value
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("engine update failed");
        let safe: String = detail
            .chars()
            .filter(|c| !c.is_control())
            .take(400)
            .collect();
        return Err(CliError::runtime(format!("HTTP {status}: {safe}")));
    }
    Ok(value)
}

fn runtime_credentials(auth: &crate::daemon::config::AuthConfig) -> Result<(&str, &str), CliError> {
    match (auth.enabled, auth.username.as_deref(), auth.password.as_deref()) {
        (true, Some(user), Some(password)) if !user.is_empty() && !password.is_empty() => Ok((user, password)),
        _ => Err(CliError::runtime("runtime mutation requires configured native-user Basic authentication; daemon/worker bearer tokens do not authorize it")),
    }
}

fn runtime_loopback_url(daemon: &DaemonInfo) -> Result<String, CliError> {
    let ip: std::net::IpAddr = daemon.bind.parse().map_err(|_| {
        CliError::runtime("runtime mutation requires a literal loopback daemon address")
    })?;
    let ip = if ip.is_unspecified() {
        if ip.is_ipv4() {
            std::net::IpAddr::from([127, 0, 0, 1])
        } else {
            std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)
        }
    } else {
        ip
    };
    if !ip.is_loopback() || daemon.port == 0 {
        return Err(CliError::runtime(
            "runtime mutation requires a loopback daemon address and nonzero port",
        ));
    }
    Ok(format!(
        "http://{}",
        std::net::SocketAddr::new(ip, daemon.port)
    ))
}

fn runtime_mutation(command: RuntimeCommand) -> Result<(&'static str, Value), CliError> {
    let encode_revision = |revision| {
        serde_json::to_value(RevisionRequest {
            expected_revision: revision,
        })
        .map_err(|e| CliError::runtime(e.to_string()))
    };
    match command {
        RuntimeCommand::Select {
            revision,
            selection,
        } => Ok((
            "/daemon/v1/runtime/select",
            serde_json::to_value(SelectRequest {
                expected_revision: revision,
                selection,
            })
            .map_err(|e| CliError::runtime(e.to_string()))?,
        )),
        RuntimeCommand::Resolve {
            revision,
        } => Ok(("/daemon/v1/runtime/resolve", encode_revision(revision)?)),
        RuntimeCommand::Stage {
            revision,
        } => Ok(("/daemon/v1/runtime/stage", encode_revision(revision)?)),
        _ => Err(CliError::runtime("runtime read is not a mutation")),
    }
}

async fn runtime_post(
    base: &str,
    path: &str,
    body: &Value,
    username: &str,
    password: &str,
) -> Result<Value, CliError> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(180))
        .build()
        .map_err(|_| CliError::runtime("cannot build runtime HTTP client"))?;
    let mut response = client
        .post(format!("{base}{path}"))
        .basic_auth(username, Some(password))
        .json(body)
        .send()
        .await
        .map_err(|_| runtime_outcome_error("runtime request failed"))?;
    let status = response.status();
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| runtime_outcome_error("runtime response interrupted"))?
    {
        if chunk.len() > (1024 * 1024usize).saturating_sub(bytes.len()) {
            return Err(runtime_outcome_error("runtime response exceeds 1 MiB"));
        }
        bytes.extend_from_slice(&chunk);
    }
    let parsed = serde_json::from_slice::<Value>(&bytes);
    if !status.is_success() {
        let detail = parsed
            .as_ref()
            .map(runtime_backend_error)
            .unwrap_or("backend error details withheld");
        return Err(runtime_outcome_error(&format!(
            "runtime request failed with status {status}: {detail}"
        )));
    }
    parsed.map_err(|_| runtime_outcome_error("invalid runtime response JSON"))
}

fn runtime_outcome_error(message: &str) -> CliError {
    CliError::runtime(format!(
        "{message}; completion may be unknown, inspect runtime status before retry"
    ))
}

/// Backend errors can contain filesystem paths, URLs and transport diagnostics. Extract only
/// the structured error field and translate recognized facts to fixed, bounded public text.
/// Never echo arbitrary server text (including apparent credentials) into terminal/JSON output.
fn runtime_backend_error(value: &Value) -> &'static str {
    let Some(error) = value
        .get("error")
        .and_then(Value::as_str)
        .filter(|s| s.len() <= 4096)
    else {
        return "backend error details withheld";
    };
    if error.contains("stage outcome may already be cached") {
        "stage outcome may already be cached"
    } else if error.contains("selection revision conflict") {
        "selection revision conflict"
    } else if error.contains("daemon update/shutdown active") {
        "daemon update/shutdown active"
    } else if error.contains("AuthenticationRequired") {
        "source authentication required"
    } else if error.contains("local runtime is unmanaged") {
        "local runtime is unmanaged; overwrite forbidden"
    } else if error.contains("selection absent") {
        "runtime selection absent"
    } else {
        "backend error details withheld"
    }
}

async fn run_projects(
    command: ProjectsCommand,
    json_output: bool,
    out: &mut dyn Write,
) -> Result<i32, CliError> {
    let daemon = ensure_daemon().await?;
    match command {
        ProjectsCommand::List => {
            let projects = list_projects(&daemon).await?;
            if json_output {
                print_json(
                    out,
                    &ProjectsOutput {
                        projects,
                    },
                )?;
            } else {
                write_projects(out, &projects)?;
            }
        }
        ProjectsCommand::Open {
            path,
        } => {
            let value = open_project(&daemon, &path).await?;
            print_value(out, json_output, &value, "opened")?;
        }
        ProjectsCommand::Pin {
            target,
        } => {
            set_project_pin(&daemon, &target, true, json_output, out).await?;
        }
        ProjectsCommand::Unpin {
            target,
        } => {
            set_project_pin(&daemon, &target, false, json_output, out).await?;
        }
        ProjectsCommand::Forget {
            target,
        } => {
            let projects = list_projects(&daemon).await?;
            let id = resolve_target(&projects, &target)?;
            let value: Value = client::delete_json(&daemon, &format!("/daemon/v1/projects/{id}"))
                .await
                .map_err(client_error)?;
            print_value(out, json_output, &value, "forgotten")?;
        }
        ProjectsCommand::Prune {
            apply,
        } => {
            let missing = list_projects(&daemon)
                .await?
                .into_iter()
                .filter(|project| matches!(project.root.try_exists(), Ok(false)))
                .collect::<Vec<_>>();
            let mut forgotten = Vec::new();
            if apply {
                for project in &missing {
                    let _: Value = client::delete_json(
                        &daemon,
                        &format!("/daemon/v1/projects/{}", project.id),
                    )
                    .await
                    .map_err(client_error)?;
                    forgotten.push(project.id.clone());
                }
            }
            if json_output {
                print_json(
                    out,
                    &json!({"apply": apply, "missing": missing, "forgotten": forgotten}),
                )?;
            } else if missing.is_empty() {
                writeln!(out, "no registered projects have missing roots").map_err(write_error)?;
            } else {
                write_projects(out, &missing)?;
                if apply {
                    writeln!(out, "forgot {} projects with missing roots", forgotten.len())
                } else {
                    writeln!(
                        out,
                        "{} projects have missing roots; run `refact projects prune --apply` to forget them",
                        missing.len()
                    )
                }
                .map_err(write_error)?;
            }
        }
    }
    Ok(0)
}

async fn run_background(json_output: bool, out: &mut dyn Write) -> Result<i32, CliError> {
    let root = std::env::current_dir()
        .map_err(|e| CliError::runtime(format!("read current directory: {e}")))?;
    let daemon = ensure_daemon().await?;
    let project = open_project(&daemon, &root).await?;
    let project_id = project
        .get("project_id")
        .and_then(Value::as_str)
        .ok_or_else(|| CliError::runtime("daemon project open response missing project_id"))?;
    let url = match daemon.https_url() {
        Some(base) => project_ui_url(base, project_id, None),
        None => project_ui_url(
            &super::chat_client::daemon_base_url(&daemon),
            project_id,
            daemon.auth_token.as_deref(),
        ),
    };
    if json_output {
        print_json(
            out,
            &json!({"background": true, "project_id": project_id, "url": url}),
        )?;
    } else {
        writeln!(
            out,
            "Refact is running in the background (managed by the daemon).\nUI: {url}"
        )
        .map_err(write_error)?;
    }
    out.flush().map_err(write_error)?;
    Ok(0)
}

async fn open_project(daemon: &DaemonInfo, path: &Path) -> Result<Value, CliError> {
    // This path is relative to the CLI process, not the daemon. Validate its spelling before
    // passing the canonical path across that process boundary.
    let root =
        refact_lsp::privacy::resolve_submitted_workspace_root(&super::paths::cache_root(), path)
            .map_err(CliError::runtime)?;
    let root = require_existing_dir(path, root)?;
    client::post_json(daemon, "/daemon/v1/projects/open", &json!({"root": root}))
        .await
        .map_err(client_error)
}

fn project_ui_url(base: &str, project_id: &str, auth_token: Option<&str>) -> String {
    let mut url = format!("{base}/p/{}/", path_segment(project_id));
    if let Some(token) = auth_token {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair(crate::daemon::auth::DAEMON_AUTH_QUERY, token)
            .finish();
        url.push('?');
        url.push_str(&query);
    }
    url
}

async fn run_cron(
    command: CronCommand,
    json_output: bool,
    out: &mut dyn Write,
) -> Result<i32, CliError> {
    let daemon = ensure_daemon().await?;
    match command {
        CronCommand::List {
            project,
        } => {
            let project_id = resolve_or_open_project(&daemon, project.as_deref()).await?;
            let tasks = project_bus_snapshot(&daemon, &project_id, Topic::SchedulerCron).await?;
            if json_output {
                print_json(out, &tasks)?;
            } else {
                write_cron_list(out, tasks.as_array().map(Vec::as_slice).unwrap_or(&[]))?;
            }
        }
        CronCommand::Add(options) => {
            let project_id = resolve_or_open_project(&daemon, options.project.as_deref()).await?;
            let request = cron_add_request(options);
            let value: Value = client::post_json(
                &daemon,
                &cron_project_path(&project_id, "/v1/scheduler/cron"),
                &request,
            )
            .await
            .map_err(client_error)?;
            print_value(out, json_output, &value, "created")?;
        }
        CronCommand::Run {
            project,
            id,
        } => {
            let project_id = resolve_or_open_project(&daemon, project.as_deref()).await?;
            let value: Value = client_post_empty(
                &daemon,
                &cron_project_path(
                    &project_id,
                    &format!("/v1/scheduler/cron/{}/run", path_segment(&id)),
                ),
            )
            .await?;
            print_value(out, json_output, &value, "triggered")?;
        }
        CronCommand::Remove {
            project,
            id,
        } => {
            let project_id = resolve_or_open_project(&daemon, project.as_deref()).await?;
            let value: Value = client::delete_json(
                &daemon,
                &cron_project_path(
                    &project_id,
                    &format!("/v1/scheduler/cron/{}", path_segment(&id)),
                ),
            )
            .await
            .map_err(client_error)?;
            print_value(out, json_output, &value, "removed")?;
        }
        CronCommand::Pause {
            project,
            id,
        } => {
            patch_cron_enabled(&daemon, project.as_deref(), &id, false, json_output, out).await?;
        }
        CronCommand::Resume {
            project,
            id,
        } => {
            patch_cron_enabled(&daemon, project.as_deref(), &id, true, json_output, out).await?;
        }
    }
    Ok(0)
}

async fn patch_cron_enabled(
    daemon: &DaemonInfo,
    project: Option<&str>,
    id: &str,
    enabled: bool,
    json_output: bool,
    out: &mut dyn Write,
) -> Result<(), CliError> {
    let project_id = resolve_or_open_project(daemon, project).await?;
    let value: Value = client::patch_json(
        daemon,
        &cron_project_path(
            &project_id,
            &format!("/v1/scheduler/cron/{}", path_segment(id)),
        ),
        &json!({"enabled": enabled}),
    )
    .await
    .map_err(client_error)?;
    print_value(
        out,
        json_output,
        &value,
        if enabled { "resumed" } else { "paused" },
    )
}

async fn resolve_or_open_project(
    daemon: &DaemonInfo,
    project: Option<&str>,
) -> Result<String, CliError> {
    match project {
        Some(target) => resolve_target(&list_projects(daemon).await?, target),
        None => {
            let value = open_project(daemon, Path::new(".")).await?;
            value
                .get("project_id")
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| CliError::runtime("daemon project open response missing project_id"))
        }
    }
}

fn cron_project_path(project_id: &str, suffix: &str) -> String {
    format!("/p/{}{}", path_segment(project_id), suffix)
}

fn path_segment(value: &str) -> String {
    utf8_percent_encode(value, API_PATH_SEGMENT).to_string()
}

fn cron_add_request(options: CronAddOptions) -> Value {
    let mut request = serde_json::Map::new();
    insert_string(&mut request, "cron", options.cron);
    insert_string(&mut request, "every", options.every);
    insert_string(&mut request, "at", options.at);
    insert_string(&mut request, "tz", options.tz);
    insert_string(&mut request, "hook_id", options.hook_id);
    insert_string(&mut request, "prompt", options.prompt);
    insert_string(&mut request, "command", options.command);
    if let Some(argv) = options.command_argv {
        request.insert("command_argv".to_string(), json!(argv));
    }
    insert_string(&mut request, "cwd", options.cwd);
    if let Some(timeout_secs) = options.timeout_secs {
        request.insert("timeout_secs".to_string(), json!(timeout_secs));
    }
    request.insert(
        "delivery".to_string(),
        cron_delivery_value(options.delivery),
    );
    if let Some(recurring) = options.recurring {
        request.insert("recurring".to_string(), json!(recurring));
    }
    if options.durable {
        request.insert("durable".to_string(), json!(true));
    }
    request.insert("isolated".to_string(), json!(options.isolated));
    request.insert("description".to_string(), json!(options.description));
    insert_string(&mut request, "chat_id", options.chat_id);
    insert_string(&mut request, "mode", options.mode);
    Value::Object(request)
}

fn insert_string(map: &mut serde_json::Map<String, Value>, key: &str, value: Option<String>) {
    if let Some(value) = value {
        map.insert(key.to_string(), json!(value));
    }
}

fn cron_delivery_value(delivery: CronDeliveryArg) -> Value {
    match delivery {
        CronDeliveryArg::Chat => json!("chat"),
        CronDeliveryArg::None => json!("none"),
        CronDeliveryArg::Webhook {
            url,
            token,
        } => {
            let mut value = json!({"kind": "webhook", "url": url});
            if let Some(token) = token {
                value["token"] = json!(token);
            }
            value
        }
        CronDeliveryArg::Notifier {
            integration_id,
            target,
        } => {
            let mut value = json!({"kind": "notifier", "integration_id": integration_id});
            if let Some(target) = target {
                value["target"] = json!(target);
            }
            value
        }
    }
}

fn write_cron_list(out: &mut dyn Write, tasks: &[Value]) -> Result<(), CliError> {
    if tasks.is_empty() {
        writeln!(out, "No scheduled jobs").map_err(write_error)?;
        return Ok(());
    }
    writeln!(out, "ID\tENABLED\tSCHEDULE\tNEXT\tDESCRIPTION").map_err(write_error)?;
    for task in tasks {
        let id = task.get("id").and_then(Value::as_str).unwrap_or("");
        let enabled = task
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let schedule = task
            .get("human_schedule")
            .or_else(|| task.get("cron"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let next = task
            .get("next_fire_at_ms")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let description = task
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("");
        writeln!(out, "{id}\t{enabled}\t{schedule}\t{next}\t{description}").map_err(write_error)?;
    }
    Ok(())
}

async fn set_project_pin(
    daemon: &DaemonInfo,
    target: &str,
    pinned: bool,
    json_output: bool,
    out: &mut dyn Write,
) -> Result<(), CliError> {
    let projects = list_projects(daemon).await?;
    let id = resolve_target(&projects, target)?;
    let value: Value = client::post_json(
        daemon,
        &format!("/daemon/v1/projects/{id}/pin"),
        &json!({"pinned": pinned}),
    )
    .await
    .map_err(client_error)?;
    print_value(
        out,
        json_output,
        &value,
        if pinned { "pinned" } else { "unpinned" },
    )?;
    Ok(())
}

async fn run_logs(
    target: Option<String>,
    daemon_logs: bool,
    follow: bool,
    json_output: bool,
    out: &mut dyn Write,
) -> Result<i32, CliError> {
    let daemon = ensure_daemon().await?;
    if follow && !json_output {
        let (topic, scope) = if let Some(target) = target.as_deref().filter(|_| !daemon_logs) {
            let projects = list_projects(&daemon).await?;
            let id = resolve_target(&projects, target)?;
            (Topic::ProjectLogs, Scope::project(id))
        } else {
            (Topic::DaemonLogs, Scope::Daemon)
        };
        let url = format!(
            "{}/daemon/v1/event-bus",
            crate::daemon::chat_client::daemon_base_url(&daemon)
        );
        let mut feed = crate::daemon::chat_client::subscribe_bus(
            event_follow_client(),
            &url,
            daemon.auth_token.as_deref(),
            vec![Interest {
                topic,
                scope,
                cursor: None,
                credits: None,
            }],
        )
        .await
        .map_err(bus_error)?;
        let mut chunk = None;
        let mut previous = Vec::<String>::new();
        loop {
            let record = tokio::select! {
                _ = tokio::signal::ctrl_c() => return Ok(0),
                next = feed.next() => next,
            };
            let record = record
                .ok_or_else(|| CliError::runtime("log feed closed"))?
                .map_err(bus_error)?;
            let Some(payload) =
                crate::daemon::chat_client::unpack(&mut chunk, record).map_err(bus_error)?
            else {
                continue;
            };
            let rows: Vec<String> = serde_json::from_value(payload["lines"].clone())
                .map_err(|e| CliError::runtime(format!("invalid daemon log payload: {e}")))?;
            let overlap = (0..=previous.len().min(rows.len()))
                .rev()
                .find(|&n| previous.ends_with(&rows[..n]))
                .unwrap_or(0);
            if overlap == 0 && !previous.is_empty() {
                writeln!(out, "[log retention boundary]").map_err(write_error)?;
            }
            for line in &rows[overlap..] {
                writeln!(out, "{line}").map_err(write_error)?;
            }
            out.flush().map_err(write_error)?;
            previous = rows;
        }
    }
    let path = if daemon_logs || target.is_none() {
        "/daemon/v1/logs?tail=200".to_string()
    } else {
        let projects = list_projects(&daemon).await?;
        let id = resolve_target(&projects, target.as_deref().unwrap_or_default())?;
        format!("/daemon/v1/logs?project_id={id}&tail=200")
    };
    let text = client::get_text(&daemon, &path)
        .await
        .map_err(client_error)?;
    if json_output {
        print_json(out, &json!({"log": text}))?;
    } else {
        write!(out, "{text}").map_err(write_error)?;
    }
    Ok(0)
}

async fn run_events(
    kind: Option<String>,
    follow: bool,
    json_output: bool,
    out: &mut dyn Write,
) -> Result<i32, CliError> {
    let daemon = ensure_daemon().await?;
    let mut feed = daemon_feed(&daemon, &[Topic::DaemonEvents]).await?;
    let mut chunk = None;
    let mut last = None;
    loop {
        let record = tokio::select! {
            _ = tokio::signal::ctrl_c(), if follow => return Ok(0),
            next = feed.next() => next,
        };
        let record = record
            .ok_or_else(|| CliError::runtime("daemon event feed closed"))?
            .map_err(bus_error)?;
        let Some(payload) =
            crate::daemon::chat_client::unpack(&mut chunk, record).map_err(bus_error)?
        else {
            continue;
        };
        let objects = payload
            .as_array()
            .ok_or_else(|| CliError::runtime("invalid daemon events payload"))?;
        let mut events = Vec::new();
        for mut row in objects.iter().cloned() {
            if let Some(seq) = row["seq"]
                .as_str()
                .and_then(|value| value.parse::<u64>().ok())
            {
                row["seq"] = json!(seq);
            }
            let event: DaemonEvent = serde_json::from_value(row)
                .map_err(|e| CliError::runtime(format!("invalid daemon event: {e}")))?;
            if last.is_some_and(|seq| seq >= event.seq) {
                continue;
            }
            last = Some(event.seq);
            if kind.as_ref().is_none_or(|kind| *kind == event.kind) {
                events.push(event);
            }
        }
        if json_output && !follow {
            print_json(out, &events)?;
        } else {
            for event in &events {
                write_event(out, event, json_output)?;
            }
        }
        if !follow {
            return Ok(0);
        }
        out.flush().map_err(write_error)?;
    }
}

fn bus_error(error: crate::daemon::chat_client::ChatClientError) -> CliError {
    CliError::runtime(format!("daemon event bus: {error}"))
}

async fn daemon_feed(
    daemon: &DaemonInfo,
    topics: &[Topic],
) -> Result<
    futures::stream::BoxStream<
        'static,
        Result<
            refact_runtime_api::event_bus::DataEnvelope,
            crate::daemon::chat_client::ChatClientError,
        >,
    >,
    CliError,
> {
    let url = format!(
        "{}/daemon/v1/event-bus",
        crate::daemon::chat_client::daemon_base_url(daemon)
    );
    let interests = topics
        .iter()
        .map(|&topic| Interest {
            topic,
            scope: Scope::Daemon,
            cursor: None,
            credits: None,
        })
        .collect();
    crate::daemon::chat_client::subscribe_bus(
        event_follow_client(),
        &url,
        daemon.auth_token.as_deref(),
        interests,
    )
    .await
    .map_err(bus_error)
}

async fn project_bus_snapshot(
    daemon: &DaemonInfo,
    project_id: &str,
    topic: Topic,
) -> Result<Value, CliError> {
    let url = format!(
        "{}/daemon/v1/event-bus",
        crate::daemon::chat_client::daemon_base_url(daemon)
    );
    let interests = vec![Interest {
        topic,
        scope: Scope::Project {
            project_id: project_id.into(),
            chat_id: None,
            resource_id: None,
            variant: None,
        },
        cursor: None,
        credits: None,
    }];
    let mut feed = crate::daemon::chat_client::subscribe_bus(
        event_follow_client(),
        &url,
        daemon.auth_token.as_deref(),
        interests,
    )
    .await
    .map_err(bus_error)?;
    let mut chunks = Default::default();
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(record) = feed.next().await {
            if let Some(value) =
                crate::daemon::chat_client::unpack(&mut chunks, record.map_err(bus_error)?)
                    .map_err(bus_error)?
            {
                return Ok(value);
            }
        }
        Err(CliError::runtime(
            "project event bus closed before initial state",
        ))
    })
    .await
    .map_err(|_| CliError::runtime("project event bus snapshot timed out"))?
}

async fn daemon_snapshots(
    daemon: &DaemonInfo,
    topics: &[Topic],
) -> Result<std::collections::BTreeMap<Topic, Value>, CliError> {
    let mut feed = daemon_feed(daemon, topics).await?;
    let mut chunks = std::collections::BTreeMap::new();
    let mut values = std::collections::BTreeMap::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(record) = feed.next().await {
            let record = record.map_err(bus_error)?;
            let topic = record.topic;
            if let Some(payload) =
                crate::daemon::chat_client::unpack(chunks.entry(topic).or_default(), record)
                    .map_err(bus_error)?
            {
                values.insert(topic, payload);
            }
            if topics.iter().all(|topic| values.contains_key(topic)) {
                return Ok(values);
            }
        }
        Err(CliError::runtime(
            "daemon event bus closed before initial state",
        ))
    })
    .await
    .map_err(|_| CliError::runtime("daemon event bus snapshot timed out"))?
}

async fn daemon_snapshot<T: serde::de::DeserializeOwned>(
    daemon: &DaemonInfo,
    topic: Topic,
) -> Result<T, CliError> {
    let mut snapshots = daemon_snapshots(daemon, &[topic]).await?;
    serde_json::from_value(snapshots.remove(&topic).expect("required daemon snapshot"))
        .map_err(|e| CliError::runtime(format!("invalid {} snapshot: {e}", topic.name())))
}

async fn daemon_status(info: &DaemonInfo) -> Result<(DaemonStatus, Vec<WorkerRow>), CliError> {
    let mut states = daemon_snapshots(info, &[Topic::DaemonIdentity, Topic::DaemonWorkers]).await?;
    take_daemon_status(&mut states)
}

fn take_daemon_status(
    states: &mut std::collections::BTreeMap<Topic, Value>,
) -> Result<(DaemonStatus, Vec<WorkerRow>), CliError> {
    let mut status: DaemonStatus = serde_json::from_value(
        states
            .remove(&Topic::DaemonIdentity)
            .expect("required identity"),
    )
    .map_err(|e| CliError::runtime(e.to_string()))?;
    let workers: Vec<WorkerRow> = serde_json::from_value(
        states
            .remove(&Topic::DaemonWorkers)
            .expect("required workers"),
    )
    .map_err(|e| CliError::runtime(e.to_string()))?;
    status.workers = workers
        .iter()
        .filter(|w| !matches!(w.state, WorkerState::Stopped))
        .count() as u64;
    status.uptime_secs =
        crate::daemon::state::now_ms().saturating_sub(status.started_at_ms) / 1_000;
    Ok((status, workers))
}

fn event_follow_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(EVENT_FOLLOW_CONNECT_TIMEOUT)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("failed to build daemon event follow client")
    })
}

async fn run_set_host(
    host: std::net::IpAddr,
    json_output: bool,
    out: &mut dyn Write,
) -> Result<i32, CliError> {
    let daemon = ensure_daemon().await?;
    let (_, workers) = daemon_status(&daemon).await?;
    let response: Value = client::post_json(&daemon, "/daemon/v1/host", &json!({"host": host}))
        .await
        .map_err(client_error)?;
    let restarting = response
        .get("restarting")
        .and_then(Value::as_bool)
        .ok_or_else(|| CliError::runtime("daemon did not report whether it is restarting"))?;
    let current = if restarting {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(35);
        loop {
            if let Some(info) = client::read_daemon_json()
                .await
                .map_err(|e| CliError::runtime(e.to_string()))?
            {
                if (info.pid != daemon.pid || info.started_at_ms != daemon.started_at_ms)
                    && info.public_ip().ok() == Some(host)
                    && client::ping_daemon(&info).await.is_alive()
                {
                    break info;
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(CliError::runtime("daemon did not become healthy on the requested host; inspect refact --status and daemon logs"));
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    } else {
        daemon
    };
    let mut failures = Vec::new();
    if restarting {
        for worker in workers
            .iter()
            .filter(|row| matches!(row.state, WorkerState::Starting | WorkerState::Ready))
        {
            if let Err(error) = open_project(&current, &worker.root).await {
                failures.push(format!("{}: {}", worker.slug, error.message));
            }
        }
    }
    let (status, rows) = daemon_status(&current).await?;
    write_status_report(out, &current, &status, &rows, json_output, &failures)?;
    Ok(if failures.is_empty() { 0 } else { 1 })
}

fn write_status_report(
    out: &mut dyn Write,
    info: &DaemonInfo,
    status: &DaemonStatus,
    rows: &[WorkerRow],
    json_output: bool,
    failures: &[String],
) -> Result<(), CliError> {
    let base = info
        .https_url()
        .map(str::to_owned)
        .unwrap_or_else(|| super::chat_client::daemon_base_url(info));
    let mdns = (!info.urls.mdns.is_empty()).then_some(info.urls.mdns.as_str());
    let selected =
        super::engine_update::selected(&super::paths::daemon_dir()).map_err(CliError::runtime)?;
    let selected_version = selected
        .as_ref()
        .map(|(_, selection)| selection.version.as_str());
    let engine_urls = rows.iter().filter(|row| row.http_port.is_some()).map(|row| {
        json!({"project_id": row.project_id, "bind": "127.0.0.1", "port": row.http_port,
            "ui": project_ui_url(&base, &row.project_id, None),
            "mdns_ui": mdns.map(|url| project_ui_url(url.trim_end_matches('/'), &row.project_id, None))})
    }).collect::<Vec<_>>();
    if json_output {
        return print_json(
            out,
            &json!({"reachable":true,"status":status,"bind":info.bind,"ui":format!("{base}/"),
            "mdns":mdns,"engine_version":selected_version.unwrap_or(&info.version),"workers":rows,"engine_hosts":engine_urls,"restart_errors":failures}),
        );
    }
    write_ps(out, status, rows)?;
    writeln!(
        out,
        "HTTP bind: {}\nUI: {base}/\nEngine selection: {}",
        info.bind,
        selected_version.unwrap_or(&info.version)
    )
    .map_err(write_error)?;
    if let Some(mdns) = mdns {
        writeln!(out, "mDNS: {mdns}").map_err(write_error)?;
    } else {
        writeln!(out, "mDNS: unavailable").map_err(write_error)?;
    }
    for row in rows.iter().filter(|row| row.http_port.is_some()) {
        writeln!(
            out,
            "{}: worker 127.0.0.1:{}; UI {}",
            row.slug,
            row.http_port.unwrap_or_default(),
            project_ui_url(&base, &row.project_id, None)
        )
        .map_err(write_error)?;
    }
    for failure in failures {
        writeln!(out, "Restart failed: {failure}").map_err(write_error)?;
    }
    Ok(())
}

async fn run_status(json_output: bool, out: &mut dyn Write) -> Result<i32, CliError> {
    match client::read_daemon_json().await {
        Ok(None) => {
            if json_output {
                print_json(
                    out,
                    &json!({"reachable": false, "reason": "daemon.json not found"}),
                )?;
            } else {
                writeln!(out, "daemon not running: daemon.json not found").map_err(write_error)?;
            }
            Ok(1)
        }
        Ok(Some(info)) => match daemon_status(&info).await {
            Ok((status, workers)) => {
                write_status_report(out, &info, &status, &workers, json_output, &[])?;
                Ok(0)
            }
            Err(error) => {
                if json_output {
                    print_json(out, &json!({"reachable": false, "reason": error.message}))?;
                } else {
                    writeln!(out, "daemon not reachable: {}", error.message)
                        .map_err(write_error)?;
                }
                Ok(1)
            }
        },
        Err(error) => Err(CliError::runtime(format!(
            "failed to read daemon.json: {error}"
        ))),
    }
}

async fn run_version(json_output: bool, out: &mut dyn Write) -> Result<i32, CliError> {
    let daemon = match client::read_daemon_json().await {
        Ok(Some(info)) if client::ping_daemon(&info).await.is_alive() => Some(info.version),
        Ok(_) => None,
        Err(error) => return Err(CliError::runtime(error.to_string())),
    };
    if json_output {
        print_json(
            out,
            &json!({"client": refact_lsp::version::VERSION, "daemon": daemon}),
        )?;
    } else {
        writeln!(out, "{}", crate::cli_dispatch::version_text()).map_err(write_error)?;
        match daemon {
            Some(version) => {
                writeln!(out, "{:>20} {}", "daemon_version", version).map_err(write_error)?
            }
            None => writeln!(out, "{:>20} unreachable", "daemon_version").map_err(write_error)?,
        }
    }
    Ok(0)
}

async fn restart_daemon(json_output: bool, out: &mut dyn Write) -> Result<i32, CliError> {
    if let Some(info) = client::read_daemon_json()
        .await
        .map_err(|error| CliError::runtime(error.to_string()))?
    {
        match client::upgrade_target_status(&info).await {
            DaemonPingStatus::Alive => {
                client::shutdown_daemon(&info, "restart")
                    .await
                    .map_err(CliError::runtime)?;
                client::wait_for_daemon_stop(&info, Duration::from_secs(15))
                    .await
                    .map_err(CliError::runtime)?;
            }
            DaemonPingStatus::NotRunning {
                ..
            } => {}
            DaemonPingStatus::Error {
                message,
            } => {
                return Err(CliError::runtime(format!(
                    "daemon reachable but unhealthy: {message}"
                )));
            }
        }
    }
    let daemon = ensure_daemon().await?;
    if json_output {
        print_json(out, &daemon)?;
    } else {
        writeln!(
            out,
            "daemon restarted: pid {}, port {}",
            daemon.pid, daemon.port
        )
        .map_err(write_error)?;
    }
    Ok(0)
}

async fn stop_daemon(json_output: bool, out: &mut dyn Write) -> Result<i32, CliError> {
    let Some(info) = client::read_daemon_json()
        .await
        .map_err(|error| CliError::runtime(error.to_string()))?
    else {
        return print_daemon_not_running(json_output, out, "missing");
    };
    match client::upgrade_target_status(&info).await {
        DaemonPingStatus::Alive => {}
        DaemonPingStatus::NotRunning {
            ..
        } => {
            return print_daemon_not_running(json_output, out, "stale");
        }
        DaemonPingStatus::Error {
            message,
        } => {
            return Err(CliError::runtime(format!(
                "daemon reachable but unhealthy: {message}"
            )));
        }
    }
    client::shutdown_daemon(&info, "stop")
        .await
        .map_err(CliError::runtime)?;
    client::wait_for_daemon_stop(&info, Duration::from_secs(15))
        .await
        .map_err(CliError::runtime)?;
    if json_output {
        print_json(out, &json!({"stopped": true}))?;
    } else {
        writeln!(out, "daemon stopped").map_err(write_error)?;
    }
    Ok(0)
}

fn print_daemon_not_running(
    json_output: bool,
    out: &mut dyn Write,
    reason: &str,
) -> Result<i32, CliError> {
    if json_output {
        print_json(out, &json!({"stopped": false, "reason": reason}))?;
    } else {
        writeln!(out, "no daemon running ({reason})").map_err(write_error)?;
    }
    Ok(0)
}

async fn doctor_report() -> DoctorReport {
    let daemon_json_path = crate::daemon::paths::daemon_json_path();
    let mut checks = Vec::new();
    checks.push(binary_path_check());
    let info = match crate::daemon::state::read_daemon_info(&daemon_json_path).await {
        Ok(Some(info)) => {
            checks.push(check(
                "daemon.json",
                true,
                format!("valid: {}", daemon_json_path.display()),
            ));
            Some(info)
        }
        Ok(None) => {
            checks.push(check(
                "daemon.json",
                false,
                format!("missing: {}", daemon_json_path.display()),
            ));
            None
        }
        Err(error) => {
            checks.push(check("daemon.json", false, error));
            None
        }
    };
    if let Some(info) = &info {
        let status = daemon_status(info).await;
        let reachable = status.is_ok();
        checks.push(check(
            "daemon reachable",
            reachable,
            if reachable {
                format!("port {}", info.port)
            } else {
                format!("unreachable at port {}", info.port)
            },
        ));
        let version_ok = info.version == refact_lsp::version::VERSION;
        checks.push(check(
            "version match",
            version_ok,
            format!(
                "client {}, daemon {}",
                refact_lsp::version::VERSION,
                info.version
            ),
        ));
        let port_ok = std::net::TcpStream::connect(("127.0.0.1", info.port)).is_ok();
        checks.push(check(
            "loopback port",
            port_ok,
            format!("127.0.0.1:{}", info.port),
        ));
        checks.push(check(
            "advertised urls",
            !info.urls.loopback.is_empty(),
            info.urls.loopback.clone(),
        ));
        if reachable {
            match status {
                Ok((status, workers)) => {
                    let status_workers = status.workers;
                    let active_workers = workers
                        .iter()
                        .filter(|row| !matches!(row.state, WorkerState::Stopped))
                        .count() as u64;
                    let responsive = workers_responsive(&workers);
                    let missing = workers
                        .iter()
                        .filter(|row| !row.root.exists())
                        .map(|row| row.slug.clone())
                        .collect::<Vec<_>>();
                    checks.push(check(
                        "workers responsive",
                        responsive,
                        format!("{} active workers", active_workers),
                    ));
                    checks.push(check(
                        "worker count",
                        status_workers == active_workers,
                        format!("status {status_workers}, active listed {active_workers}"),
                    ));
                    checks.push(check(
                        "project roots",
                        missing.is_empty(),
                        if missing.is_empty() {
                            "all present".to_string()
                        } else {
                            format!(
                                "missing: {}; run `refact projects prune` to review and forget them",
                                missing.join(", ")
                            )
                        },
                    ));
                }
                Err(error) => {
                    checks.push(check("workers responsive", false, error.message.clone()));
                    checks.push(check("worker count", false, error.message));
                }
            }
        } else {
            checks.push(check("workers responsive", false, "daemon unreachable"));
            checks.push(check("worker count", false, "daemon unreachable"));
        }
    } else {
        checks.push(check("daemon reachable", false, "daemon.json unavailable"));
        checks.push(check("version match", false, "daemon.json unavailable"));
        checks.push(check("loopback port", false, "daemon.json unavailable"));
        checks.push(check("advertised urls", false, "daemon.json unavailable"));
        checks.push(check(
            "workers responsive",
            false,
            "daemon.json unavailable",
        ));
        checks.push(check("worker count", false, "daemon.json unavailable"));
    }
    checks.push(check(
        "lock file",
        crate::daemon::paths::lock_path().exists(),
        crate::daemon::paths::lock_path().display().to_string(),
    ));
    DoctorReport {
        checks,
    }
}

fn binary_path_check() -> DoctorCheck {
    match std::env::current_exe() {
        Ok(path) => check(
            "binary path",
            path.is_file(),
            if path.is_file() {
                path.display().to_string()
            } else {
                format!("not a file: {}", path.display())
            },
        ),
        Err(error) => check("binary path", false, error.to_string()),
    }
}

fn workers_responsive(workers: &[WorkerRow]) -> bool {
    workers
        .iter()
        .all(|worker| !matches!(worker.state, WorkerState::Ready) || worker.http_port.is_some())
}

fn check(name: impl Into<String>, ok: bool, message: impl Into<String>) -> DoctorCheck {
    DoctorCheck {
        name: name.into(),
        ok,
        message: message.into(),
    }
}

async fn ensure_daemon() -> Result<DaemonInfo, CliError> {
    client::ensure_daemon_running()
        .await
        .map_err(|error| CliError::runtime(format!("daemon unavailable after auto-start: {error}")))
}

async fn existing_daemon() -> Result<DaemonInfo, CliError> {
    let Some(info) = client::read_daemon_json()
        .await
        .map_err(|error| CliError::runtime(error.to_string()))?
    else {
        return Err(CliError::runtime(
            "daemon not running: daemon.json not found",
        ));
    };
    match client::ping_daemon(&info).await {
        DaemonPingStatus::Alive => Ok(info),
        DaemonPingStatus::NotRunning {
            ..
        } => Err(CliError::runtime("daemon not running: stale daemon.json")),
        DaemonPingStatus::Error {
            message,
        } => Err(CliError::runtime(format!(
            "daemon reachable but unhealthy: {message}"
        ))),
    }
}

async fn client_get<T: for<'de> Deserialize<'de>>(
    daemon: &DaemonInfo,
    path: &str,
) -> Result<T, CliError> {
    client::get_json(daemon, path).await.map_err(client_error)
}

async fn client_post_empty<T: for<'de> Deserialize<'de>>(
    daemon: &DaemonInfo,
    path: &str,
) -> Result<T, CliError> {
    client::post_empty_json(daemon, path)
        .await
        .map_err(client_error)
}

fn client_error(error: DaemonClientError) -> CliError {
    CliError::runtime(format!("daemon request failed: {error}"))
}

async fn list_projects(daemon: &DaemonInfo) -> Result<Vec<ProjectEntry>, CliError> {
    daemon_snapshot(daemon, Topic::DaemonProjects).await
}

fn resolve_target(projects: &[ProjectEntry], target: &str) -> Result<String, CliError> {
    if target.is_empty() {
        return Err(CliError::usage("missing project id or path"));
    }
    let matches = projects
        .iter()
        .filter(|project| project.id.starts_with(target))
        .collect::<Vec<_>>();
    if matches.len() == 1 {
        return Ok(matches[0].id.clone());
    }
    if matches.len() > 1 {
        return Err(CliError::runtime(format!(
            "ambiguous project id prefix `{target}`"
        )));
    }
    let root = canonicalize_existing_dir(Path::new(target))?;
    if let Some(project) = projects.iter().find(|project| project.root == root) {
        Ok(project.id.clone())
    } else {
        Err(CliError::runtime(format!(
            "project not registered: {}",
            root.display()
        )))
    }
}

fn canonicalize_existing_dir(path: &Path) -> Result<PathBuf, CliError> {
    let root = refact_lsp::files_correction::canonical_path(path.to_string_lossy().to_string());
    require_existing_dir(path, root)
}

fn require_existing_dir(path: &Path, root: PathBuf) -> Result<PathBuf, CliError> {
    if !root.exists() {
        return Err(CliError::runtime(format!(
            "path does not exist: {}",
            path.display()
        )));
    }
    if !root.is_dir() {
        return Err(CliError::runtime(format!(
            "path is not a directory: {}",
            root.display()
        )));
    }
    Ok(root)
}

pub fn format_worker_table(rows: &[WorkerRow]) -> String {
    let headers = [
        "PROJECT",
        "STATE",
        "PID",
        "CLIENTS",
        "BUSY",
        "HTTP",
        "LSP",
        "CRON-NEXT",
        "IDLE-IN",
        "PIN",
    ];
    let mut table = vec![headers.iter().map(|s| s.to_string()).collect::<Vec<_>>()];
    for row in rows {
        table.push(vec![
            format!(
                "{}+{}",
                row.slug,
                row.project_id.chars().take(8).collect::<String>()
            ),
            format!("{:?}", row.state).to_lowercase(),
            row.pid
                .map(|pid| pid.to_string())
                .unwrap_or_else(|| "-".to_string()),
            row.lsp_clients.to_string(),
            row.busy_chats.to_string(),
            row.http_port
                .map(|port| port.to_string())
                .unwrap_or_else(|| "-".to_string()),
            row.lsp_port
                .map(|port| port.to_string())
                .unwrap_or_else(|| "-".to_string()),
            row.cron_next_fire_ms
                .map(|ms| ms.to_string())
                .unwrap_or_else(|| "-".to_string()),
            row.idle_deadline_ms
                .map(|ms| ms.to_string())
                .unwrap_or_else(|| "-".to_string()),
            if row.pinned {
                "yes".to_string()
            } else {
                "no".to_string()
            },
        ]);
    }
    format_table(&table)
}

fn format_projects_table(projects: &[ProjectEntry]) -> String {
    let mut table = vec![vec![
        "ID".to_string(),
        "SLUG".to_string(),
        "PIN".to_string(),
        "ROOT".to_string(),
    ]];
    for project in projects {
        table.push(vec![
            project.id.clone(),
            project.slug.clone(),
            if project.pinned {
                "yes".to_string()
            } else {
                "no".to_string()
            },
            project.root.display().to_string(),
        ]);
    }
    format_table(&table)
}

fn format_table(rows: &[Vec<String>]) -> String {
    let mut widths = Vec::new();
    for row in rows {
        for (index, cell) in row.iter().enumerate() {
            if widths.len() <= index {
                widths.push(0);
            }
            widths[index] = widths[index].max(display_width(cell));
        }
    }
    let mut out = String::new();
    for row in rows {
        for (index, cell) in row.iter().enumerate() {
            if index > 0 {
                out.push_str("  ");
            }
            out.push_str(cell);
            if index + 1 < row.len() {
                out.push_str(&" ".repeat(widths[index].saturating_sub(display_width(cell))));
            }
        }
        out.push('\n');
    }
    out
}

fn display_width(value: &str) -> usize {
    UnicodeWidthStr::width(value)
}

fn write_ps(
    out: &mut dyn Write,
    status: &DaemonStatus,
    rows: &[WorkerRow],
) -> Result<(), CliError> {
    writeln!(
        out,
        "daemon pid={} port={} version={} uptime={}s",
        status.pid, status.port, status.version, status.uptime_secs
    )
    .map_err(write_error)?;
    write!(out, "{}", format_worker_table(rows)).map_err(write_error)
}

fn write_projects(out: &mut dyn Write, projects: &[ProjectEntry]) -> Result<(), CliError> {
    write!(out, "{}", format_projects_table(projects)).map_err(write_error)
}

fn write_doctor(out: &mut dyn Write, report: &DoctorReport) -> Result<(), CliError> {
    for check in &report.checks {
        writeln!(
            out,
            "{} {} — {}",
            if check.ok { "✓" } else { "✗" },
            check.name,
            check.message
        )
        .map_err(write_error)?;
    }
    Ok(())
}

fn write_event(
    out: &mut dyn Write,
    event: &DaemonEvent,
    json_output: bool,
) -> Result<(), CliError> {
    if json_output {
        print_json(out, event)
    } else {
        writeln!(
            out,
            "{} {} {} {}",
            event.ts_ms,
            event.kind,
            event.project_id.clone().unwrap_or_default(),
            event.payload
        )
        .map_err(write_error)
    }
}

fn print_value(
    out: &mut dyn Write,
    json_output: bool,
    value: &Value,
    human: &str,
) -> Result<(), CliError> {
    if json_output {
        print_json(out, value)
    } else {
        writeln!(out, "{human}").map_err(write_error)
    }
}

fn print_json<T: Serialize + ?Sized>(out: &mut dyn Write, value: &T) -> Result<(), CliError> {
    serde_json::to_writer_pretty(&mut *out, value)
        .map_err(|error| CliError::runtime(format!("failed to encode JSON: {error}")))?;
    writeln!(out).map_err(write_error)
}

fn write_error(error: io::Error) -> CliError {
    CliError::runtime(format!("failed to write output: {error}"))
}

#[cfg(test)]
fn drain_complete_sse_frames(buffer: &mut Vec<u8>) -> Result<Vec<String>, CliError> {
    let mut frames = Vec::new();
    loop {
        let Some(index) = buffer.windows(2).position(|window| window == b"\n\n") else {
            break;
        };
        let frame_bytes: Vec<u8> = buffer.drain(..index + 2).collect();
        let frame = std::str::from_utf8(&frame_bytes[..frame_bytes.len() - 2])
            .map_err(|error| CliError::runtime(format!("invalid UTF-8 in event stream: {error}")))?
            .to_string();
        frames.push(frame);
    }
    Ok(frames)
}

#[cfg(test)]
fn parse_sse_events(text: &str) -> Vec<DaemonEvent> {
    text.split("\n\n")
        .filter_map(|block| {
            let data = block
                .lines()
                .filter_map(|line| line.strip_prefix("data:"))
                .map(str::trim_start)
                .collect::<Vec<_>>()
                .join("\n");
            if data.is_empty() {
                None
            } else {
                serde_json::from_str(&data).ok()
            }
        })
        .collect()
}

pub fn runtime_help_text() -> &'static str {
    "refact runtime <status|select|resolve|stage|plan> [--json]\n\n    status|plan [--manifest-digest <sha256> --revision <N>]\n    select --revision <N> --source <URL> --channel stable|preview|nightly\n    select --revision <N> --local <absolute-path>\n    resolve|stage --revision <N>\n\nUses an existing daemon only; never starts or replaces one. Select accepts revision 0 for the initial selection; resolve/stage require a positive revision. Status and plan only observe local state (plan is not a resolved update plan; use resolve for that). Stage prepares a cache, it does not install, activate, or restart. CLI, daemon, workers and embedded GUI belong together; VS Code and JetBrains plugins remain IDE-owned. Local paths are explicitly unmanaged and cannot be overwritten. Mutations require configured native-user Basic authentication. Actions URLs can be selected but resolution requires authentication and is unsupported by this public-only resolver. Pinned release/run URLs derive their channel from the manifest; --channel applies to repository/release-list URLs."
}

pub fn usage_text() -> &'static str {
    "refact <SUBCOMMAND> [OPTIONS]\n\nSUBCOMMANDS:\n    --background [--json]\n    --status [--json]\n    --set-host=<IP> [--json]\n    ps [--json]\n    https <status|enable|disable|pair|approve|reject|revoke> [--daemon|--port <N>] [--json]\n    users <list|reset-password <name> --password-stdin|remove <name>> [--json]\n    multi-user <on|off|status> [--json]\n    projects [--json] [open <path>|pin <id|path>|unpin <id|path>|forget <id|path>|prune [--apply]]\n    cron [--json] <list|add|run|rm|pause|resume> [--project <id|path>]\n    restart [--json] (--daemon|<id|path>)\n    stop [--json] (--daemon|<id|path>)\n    logs [--json] [-f] [--daemon|<id|path>]\n    events [--json] [-f] [--kind <kind>]\n    status [--json]\n    doctor [--json]\n    version [--json]\n    runtime <status|select|resolve|stage|plan> [--json]"
}

pub fn subcommand_usage_text(subcommand: &str) -> Option<&'static str> {
    match subcommand {
        "--background" => Some("refact --background [--json]\n\nStart the current folder under the daemon and print its project UI URL."),
        "--set-host" => Some("refact --set-host=<IP> [--json]\n\nChange the daemon HTTPS bind and reopen its active project workers. For live access and pairing use `refact https enable`."),
        "users" => Some(accounts::USERS_HELP),
        "multi-user" => Some(accounts::MODE_HELP),
        "https" => Some(https::HELP),
        "runtime" => Some(runtime_help_text()),
        "update" => Some("refact update engine <version|local-build-path>\nrefact update <daemon|engine|all> <version|local-build-path> --check [--json]\n\nEngine installation uses the running local daemon and requires interactive approval and stopped project workers. With --check, only report candidate metadata; no executable is downloaded or installed."),
        "ps" => Some("refact ps [--json]\n\nList daemon workers."),
        "projects" => Some("refact projects [--json] [open <path>|pin <id|path>|unpin <id|path>|forget <id|path>|prune [--apply]]\n\nManage daemon project registry."),
        "cron" => Some("refact cron [--json] <list|add|run|rm|pause|resume> [--project <id|path>]\n\nManage worker scheduler jobs through the daemon proxy."),
        "restart" => Some("refact restart [--json] (--daemon|<id|path>)\n\nRestart a project worker or the daemon."),
        "stop" => Some("refact stop [--json] (--daemon|<id|path>)\n\nStop a project worker or the daemon."),
        "uninstall" => Some("refact uninstall [--apply] [--json]\n\nPreview removal of the Linux standalone installation in ~/.refact/bin.\n\nOPTIONS:\n    --apply                     Stop the matching local daemon, then remove the binary\n                                and recognized installer PATH entries\n    --json                      Emit JSON output\n\nWithout --apply, no daemon is contacted and no files are changed. Configuration,\ncache, credentials and project data are kept. Package and IDE installs are managed separately."),
        "logs" => Some("refact logs [--json] [-f] [--daemon|<id|path>]\n\nPrint daemon or worker logs.\n\nOPTIONS:\n    --daemon                    Print daemon logs\n    -f, --follow                Follow log output\n    --json                      Emit the current log as JSON; incompatible with follow"),
        "events" => Some("refact events [--json] [-f] [--kind <kind>]\n\nPrint daemon events.\n\nOPTIONS:\n    --kind <kind>               Filter by event kind\n    -f, --follow                Follow event output\n    --json                      Emit events as JSON; incompatible with follow"),
        "status" | "--status" => Some("refact status [--json]\n\nPrint daemon health."),
        "doctor" => Some("refact doctor [--json]\n\nDiagnose daemon setup."),
        "version" => Some("refact version [--json]\n\nPrint version and build information."),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runtime_args(args: &[&str]) -> Result<CliOptions, String> {
        parse_cli_args(
            &args
                .iter()
                .map(|arg| std::ffi::OsString::from(*arg))
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn runtime_parser_and_wire_contract() {
        for action in ["status", "plan"] {
            assert!(runtime_args(&["runtime", action, "--json"])
                .unwrap()
                .json_output());
            assert!(runtime_args(&[
                "runtime",
                action,
                "--revision",
                "1",
                "--manifest-digest",
                &"a".repeat(64)
            ])
            .is_ok());
        }
        for action in ["resolve", "stage"] {
            let options = runtime_args(&["runtime", action, "--revision", "2"]).unwrap();
            let CliCommand::Runtime {
                command, ..
            } = options.command
            else {
                panic!()
            };
            let (path, body) = runtime_mutation(command).unwrap();
            assert_eq!(path, format!("/daemon/v1/runtime/{action}"));
            assert_eq!(body, json!({"expected_revision": 2}));
        }
        for channel in ["stable", "preview", "nightly"] {
            for source in [
                "https://github.com/JegernOUTT/refact",
                "https://github.com/JegernOUTT/refact/releases/tag/engine/v1.0.0",
                "https://github.com/JegernOUTT/refact/actions/runs/123",
            ] {
                let options = runtime_args(&[
                    "runtime",
                    "select",
                    "--source",
                    source,
                    "--channel",
                    channel,
                    "--revision",
                    "0",
                ])
                .unwrap();
                let CliCommand::Runtime {
                    command, ..
                } = options.command
                else {
                    panic!()
                };
                let (path, body) = runtime_mutation(command).unwrap();
                assert_eq!(path, "/daemon/v1/runtime/select");
                assert_eq!(body["expected_revision"], 0);
                assert!(body["selection"].is_object());
            }
        }
        let local = tempfile::tempdir().unwrap();
        let options = runtime_args(&[
            "runtime",
            "select",
            "--local",
            local.path().to_str().unwrap(),
            "--revision",
            "0",
        ])
        .unwrap();
        let CliCommand::Runtime {
            command: RuntimeCommand::Select {
                selection, ..
            },
            ..
        } = options.command
        else {
            panic!()
        };
        assert!(!selection.is_managed());
        assert!(selection.require_managed_overwrite().is_err());
    }

    #[test]
    fn runtime_parser_rejects_invalid_arguments() {
        for tail in [
            vec![],
            vec!["install"],
            vec!["stage"],
            vec!["resolve", "--revision", "0"],
            vec!["stage", "--revision", "-1"],
            vec!["stage", "--revision", "18446744073709551616"],
            vec!["stage", "--revision", "1", "--revision", "2"],
            vec!["status", "target"],
            vec!["status", "--revision", "1"],
            vec!["status", "--manifest-digest", "abc", "--revision", "1"],
            vec!["plan", "--activate"],
            vec!["status", "--json", "--json"],
            vec!["select", "--revision", "0", "--local", "relative"],
            vec![
                "select",
                "--revision",
                "0",
                "--source",
                "https://github.com/foreign/refact",
                "--channel",
                "stable",
            ],
            vec![
                "select",
                "--revision",
                "0",
                "--source",
                "https://github.com/JegernOUTT/refact",
            ],
            vec![
                "select",
                "--revision",
                "0",
                "--local",
                "/tmp/runtime",
                "--channel",
                "stable",
            ],
            vec![
                "select",
                "--revision",
                "0",
                "--source",
                "https://github.com/JegernOUTT/refact",
                "--channel",
                "beta",
            ],
        ] {
            let args = [vec!["runtime"], tail].concat();
            assert!(runtime_args(&args).is_err(), "accepted {args:?}");
        }
    }

    #[test]
    fn runtime_native_auth_and_destination_fail_closed() {
        let mut auth = crate::daemon::config::AuthConfig::default();
        auth.token = Some("worker-token".into());
        assert!(runtime_credentials(&auth).is_err());
        auth.enabled = true;
        auth.username = Some("fixture-user".into());
        auth.password = Some("fixture-password".into());
        assert_eq!(
            runtime_credentials(&auth).unwrap(),
            ("fixture-user", "fixture-password")
        );
        let mut info = daemon_info(1234);
        assert_eq!(
            runtime_loopback_url(&info).unwrap(),
            "http://127.0.0.1:1234"
        );
        for bind in [
            "example.com",
            "192.0.2.1",
            "127.0.0.1@evil",
            "http://127.0.0.1",
        ] {
            info.bind = bind.into();
            assert!(runtime_loopback_url(&info).is_err());
        }
        info.bind = "::1".into();
        assert_eq!(runtime_loopback_url(&info).unwrap(), "http://[::1]:1234");
    }

    #[tokio::test]
    #[serial_test::serial(daemon)]
    async fn runtime_all_commands_missing_daemon_are_passive_json_errors() {
        let cache = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let _guard = EnvGuard::set_basic(cache.path(), config.path());
        for command in [
            RuntimeCommand::Status {
                key: None,
            },
            RuntimeCommand::Plan {
                key: None,
            },
            RuntimeCommand::Resolve {
                revision: 1,
            },
            RuntimeCommand::Stage {
                revision: 1,
            },
            RuntimeCommand::Select {
                revision: 0,
                selection: RuntimeSelection::try_from(SelectionSpec::Local {
                    absolute_path: cache.path().to_string_lossy().into_owned(),
                })
                .unwrap(),
            },
        ] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            assert_eq!(
                run_with_io(
                    CliOptions {
                        command: CliCommand::Runtime {
                            command,
                            json: true
                        }
                    },
                    &mut stdout,
                    &mut stderr
                )
                .await,
                1
            );
            assert!(stderr.is_empty());
            assert_eq!(
                serde_json::from_slice::<Value>(&stdout).unwrap()["ok"],
                false
            );
            assert!(!crate::daemon::paths::daemon_json_path().exists());
            assert_eq!(std::fs::read_dir(config.path()).unwrap().count(), 0);
        }
    }

    #[tokio::test]
    async fn runtime_mutation_failures_are_sanitized_unknown_and_never_retried() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let conflict = serde_json::to_vec(&json!({"error": "daemon update/shutdown active; stage outcome may already be cached; inspect runtime status before retry https://fixture-user:fixture-password@example.invalid/private"})).unwrap();
        let arbitrary = serde_json::to_vec(
            &json!({"error": "<html>fixture-password https://example.invalid/private</html>"}),
        )
        .unwrap();
        let cases = [
            (0, Vec::new(), None, "runtime request failed"),
            (409, conflict, None, "stage outcome may already be cached"),
            (409, arbitrary, None, "backend error details withheld"),
            (
                503,
                b"<html>fixture-password</html>".to_vec(),
                None,
                "backend error details withheld",
            ),
            (
                200,
                b"not JSON fixture-password".to_vec(),
                None,
                "invalid runtime response JSON",
            ),
            (
                200,
                vec![b'x'; 1024 * 1024 + 1],
                None,
                "runtime response exceeds 1 MiB",
            ),
            (
                200,
                b"{\"partial\":".to_vec(),
                Some(1000usize),
                "runtime response interrupted",
            ),
        ];
        for (status, bytes, advertised_size, expected) in cases {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(socket.read_u8().await.unwrap());
                    assert!(request.len() <= 16 * 1024);
                }
                let headers = String::from_utf8(request).unwrap();
                let length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap();
                let mut body = vec![0; length];
                socket.read_exact(&mut body).await.unwrap();
                assert_eq!(
                    serde_json::from_slice::<Value>(&body).unwrap(),
                    json!({"expected_revision": 3})
                );
                let header = format!("HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", advertised_size.unwrap_or(bytes.len()));
                if status != 0 {
                    socket.write_all(header.as_bytes()).await.unwrap();
                    // Oversize responses can be rejected while the fixture is still writing.
                    let _ = socket.write_all(&bytes).await;
                }
                drop(socket);
                assert!(
                    tokio::time::timeout(Duration::from_millis(150), listener.accept())
                        .await
                        .is_err(),
                    "mutation was retried"
                );
            });
            let error = runtime_post(
                &format!("http://127.0.0.1:{port}"),
                "/daemon/v1/runtime/stage",
                &json!({"expected_revision": 3}),
                "fixture-user",
                "fixture-password",
            )
            .await
            .unwrap_err();
            assert!(error.message.contains(expected), "{}", error.message);
            assert!(error.message.contains("completion may be unknown"));
            assert!(error
                .message
                .contains("inspect runtime status before retry"));
            assert!(!error.message.contains("fixture-password"));
            assert!(!error.message.contains("example.invalid"));
            assert!(!error.message.contains("<html>"));
            assert!(error.message.len() < 512);
            if status != 200 && status != 0 {
                assert!(error.message.contains(&status.to_string()));
            }
            server.await.unwrap();
        }
    }

    #[test]
    fn runtime_backend_error_only_preserves_bounded_recognized_facts() {
        assert_eq!(
            runtime_backend_error(&json!({"error": "selection revision conflict; secret"})),
            "selection revision conflict"
        );
        assert_eq!(
            runtime_backend_error(
                &json!({"error": format!("stage outcome may already be cached{}", "x".repeat(4096))})
            ),
            "backend error details withheld"
        );
        assert_eq!(
            runtime_backend_error(&json!({"error": {"password": "secret"}})),
            "backend error details withheld"
        );
    }

    #[tokio::test]
    async fn runtime_fake_http_basic_request_and_passive_plan_json() {
        use axum::http::{header, HeaderMap, Uri};
        use axum::response::sse::{Event, Sse};
        use refact_runtime_api::event_bus::{
            ControlEnvelope, ControlRecord, DataEnvelope, DataType, Hello, Identity, Seq,
            SubscriptionAck, WireRecord, HEARTBEAT_DEADLINE_MS, HEARTBEAT_INTERVAL_MS, VERSION,
        };
        use std::sync::{Arc, Mutex};
        use tokio::sync::oneshot;

        fn assert_bearer(headers: &HeaderMap) {
            assert_eq!(headers.get_all(header::AUTHORIZATION).iter().count(), 1);
            assert_eq!(headers[header::AUTHORIZATION], "Bearer secret");
        }

        #[derive(Default)]
        struct Feeds {
            opened: u64,
            pending: Option<oneshot::Sender<SubscriptionAck>>,
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let expected = json!({"activation_supported": false, "restart_dispatched": false, "diagnostics": ["fixture"]});
        let response = expected.clone();
        let feeds = Arc::new(Mutex::new(Feeds::default()));
        let opened_feeds = feeds.clone();
        let controlled_feeds = feeds.clone();
        let receipt = json!({"selection_revision": 3, "staged": true});
        let receipt_response = receipt.clone();
        let app = axum::Router::new()
            .route("/daemon/v1/runtime/stage", axum::routing::post(|headers: axum::http::HeaderMap, axum::Json(body): axum::Json<Value>| async move {
                use base64::Engine;
                assert_eq!(headers.get_all("authorization").iter().count(), 1);
                assert_eq!(headers["authorization"].to_str().unwrap(), format!("Basic {}", base64::prelude::BASE64_STANDARD.encode("fixture-user:fixture-password")));
                assert_eq!(body, json!({"expected_revision": 3}));
                assert!(!headers.contains_key("x-refact-approval"));
                axum::Json(json!({"staged": true}))
            }))
            .route(
                "/daemon/v1/event-bus",
                axum::routing::get(move |headers: HeaderMap| {
                    assert_bearer(&headers);
                    assert_eq!(headers[header::ACCEPT], "text/event-stream");
                    let (ack_tx, ack_rx) = oneshot::channel();
                    let connection_id = {
                        let mut feeds = opened_feeds.lock().unwrap();
                        feeds.opened += 1;
                        assert!(feeds.pending.replace(ack_tx).is_none());
                        format!("runtime-fixture-{}", feeds.opened)
                    };
                    let payload = response.clone();
                    async move {
                        let sse = |record: WireRecord| {
                            Ok::<_, std::convert::Infallible>(
                                Event::default().data(serde_json::to_string(&record).unwrap()),
                            )
                        };
                        Sse::new(async_stream::stream! {
                            yield sse(WireRecord::Control(ControlEnvelope::new(ControlRecord::Hello(Hello {
                                connection_id,
                                identity: Identity::Daemon {
                                    instance_id: "fixture-daemon".into(),
                                    launch_nonce: None,
                                    project_id: None,
                                },
                                heartbeat_interval_ms: HEARTBEAT_INTERVAL_MS,
                                heartbeat_deadline_ms: HEARTBEAT_DEADLINE_MS,
                            }))));
                            let ack = ack_rx.await.unwrap();
                            yield sse(WireRecord::Control(ControlEnvelope::new(ControlRecord::SubscriptionAck(ack))));
                            yield sse(WireRecord::Data(DataEnvelope {
                                v: VERSION,
                                topic: Topic::DaemonRuntime,
                                scope: Scope::Daemon,
                                epoch: "runtime-epoch".into(),
                                seq: Seq(1),
                                subscription_revision: ack.subscription_revision,
                                data_type: DataType::Snapshot,
                                payload,
                            }));
                        })
                    }
                }),
            )
            .route(
                "/daemon/v1/event-bus/control",
                axum::routing::post(
                    move |headers: HeaderMap, axum::Json(body): axum::Json<Value>| {
                        let controlled_feeds = controlled_feeds.clone();
                        async move {
                            assert_bearer(&headers);
                            let mut feeds = controlled_feeds.lock().unwrap();
                            assert_eq!(body, json!({
                                "connection_id": format!("runtime-fixture-{}", feeds.opened),
                                "request_id": 1,
                                "replace": [{"topic": "daemon.runtime", "scope": {"kind": "daemon"}}],
                            }));
                            let ack = SubscriptionAck {
                                request_id: 1,
                                subscription_revision: feeds.opened,
                            };
                            feeds.pending.take().unwrap().send(ack).unwrap();
                            axum::Json(ack)
                        }
                    },
                ),
            )
            .route(
                "/daemon/v1/runtime/staged-receipt",
                axum::routing::get(move |headers: HeaderMap, uri: Uri| {
                    let response = receipt_response.clone();
                    async move {
                        assert_bearer(&headers);
                        assert_eq!(
                            uri.query().unwrap(),
                            format!("manifest_digest={}&selection_revision=3", "a".repeat(64))
                        );
                        axum::Json(response)
                    }
                }),
            );
        let task = tokio::spawn(
            axum::Server::from_tcp(listener.into_std().unwrap())
                .unwrap()
                .serve(app.into_make_service()),
        );
        let info = daemon_info(port);
        let (path, body) = runtime_mutation(RuntimeCommand::Stage {
            revision: 3,
        })
        .unwrap();
        assert_eq!(
            runtime_post(
                &runtime_loopback_url(&info).unwrap(),
                path,
                &body,
                "fixture-user",
                "fixture-password"
            )
            .await
            .unwrap(),
            json!({"staged": true})
        );
        for (opened, command) in [
            (
                1,
                RuntimeCommand::Status {
                    key: None,
                },
            ),
            (
                2,
                RuntimeCommand::Plan {
                    key: None,
                },
            ),
        ] {
            let mut out = Vec::new();
            assert_eq!(
                run_runtime(&info, command, true, &mut out).await.unwrap(),
                0
            );
            assert_eq!(serde_json::from_slice::<Value>(&out).unwrap(), expected);
            assert_eq!(feeds.lock().unwrap().opened, opened);
        }
        assert_eq!(
            runtime_status_path(Some(("a".repeat(64), 3))),
            format!(
                "/daemon/v1/runtime/staged-receipt?manifest_digest={}&selection_revision=3",
                "a".repeat(64)
            )
        );
        let key = Some(("a".repeat(64), 3));
        for command in [
            RuntimeCommand::Status {
                key: key.clone(),
            },
            RuntimeCommand::Plan {
                key,
            },
        ] {
            let mut out = Vec::new();
            assert_eq!(
                run_runtime(&info, command, true, &mut out).await.unwrap(),
                0
            );
            assert_eq!(serde_json::from_slice::<Value>(&out).unwrap(), receipt);
        }
        assert_eq!(feeds.lock().unwrap().opened, 2);
        task.abort();
        let _ = task.await;
    }

    #[test]
    fn ui_url_with_auth_encodes_bootstrap_token() {
        assert_eq!(
            project_ui_url(
                "http://127.0.0.1:8488",
                "project-id",
                Some("secret token&more")
            ),
            "http://127.0.0.1:8488/p/project-id/?daemon_token=secret+token%26more"
        );
    }

    #[test]
    fn parse_projects_prune_previews_unless_applied() {
        for (args, apply) in [
            (vec!["projects", "prune"], false),
            (vec!["projects", "--json", "prune", "--apply"], true),
        ] {
            let args = args.into_iter().map(Into::into).collect::<Vec<_>>();
            assert_eq!(
                parse_cli_args(&args).unwrap().command,
                CliCommand::Projects {
                    command: ProjectsCommand::Prune {
                        apply,
                    },
                    json: apply,
                }
            );
        }
    }

    #[test]
    fn parse_cron_add_mirrors_create_request_inputs() {
        let options = parse_cli_args(&[
            "cron".into(),
            "add".into(),
            "--project".into(),
            "abc".into(),
            "--every".into(),
            "5m".into(),
            "--command-argv".into(),
            "[\"echo\",\"hi\"]".into(),
            "--delivery".into(),
            "webhook".into(),
            "--webhook-url".into(),
            "https://example.test/hook".into(),
            "--recurring".into(),
            "true".into(),
            "--durable".into(),
            "Say hi".into(),
        ])
        .unwrap();
        let CliCommand::Cron {
            command: CronCommand::Add(add),
            json: false,
        } = options.command
        else {
            panic!("expected cron add");
        };
        assert_eq!(add.project.as_deref(), Some("abc"));
        assert_eq!(add.every.as_deref(), Some("5m"));
        assert_eq!(
            add.command_argv,
            Some(vec!["echo".to_string(), "hi".to_string()])
        );
        assert!(matches!(add.delivery, CronDeliveryArg::Webhook { .. }));
        assert_eq!(add.recurring, Some(true));
        assert!(add.durable);
        assert_eq!(add.description, "Say hi");
    }

    #[test]
    fn cron_add_request_omits_durable_unless_flagged() {
        let add = CronAddOptions {
            project: None,
            cron: Some("0 * * * *".to_string()),
            every: None,
            at: None,
            tz: None,
            hook_id: None,
            prompt: Some("hello".to_string()),
            command: None,
            command_argv: None,
            cwd: None,
            timeout_secs: None,
            delivery: CronDeliveryArg::Chat,
            recurring: None,
            durable: false,
            isolated: false,
            description: "hello".to_string(),
            chat_id: Some("chat".to_string()),
            mode: None,
        };
        let value = cron_add_request(add.clone());
        assert!(value.get("durable").is_none());
        let mut durable = add;
        durable.durable = true;
        assert_eq!(cron_add_request(durable)["durable"], json!(true));
    }

    #[test]
    fn path_resolution_uses_registered_root() {
        let dir = tempfile::tempdir().unwrap();
        let root =
            refact_lsp::files_correction::canonical_path(dir.path().to_string_lossy().to_string());
        let id = "persisted-project-id".to_string();
        let projects = vec![ProjectEntry {
            id: id.clone(),
            slug: "demo".to_string(),
            root,
            pinned: false,
            automation_suspended: false,
            last_active_ms: 0,
            settings: Default::default(),
        }];
        assert_eq!(
            resolve_target(&projects, &dir.path().to_string_lossy()).unwrap(),
            id
        );
    }

    #[test]
    fn sse_frame_drain_preserves_split_multibyte() {
        let text = "data: {\"ts_ms\":1,\"kind\":\"worker_ready\",\"project_id\":\"p\",\"payload\":{\"name\":\"项目💡\"}}\n\n";
        let bytes = text.as_bytes();
        let glyph_index = bytes
            .windows("💡".len())
            .position(|window| window == "💡".as_bytes())
            .unwrap();
        let split_index = glyph_index + 2;
        let mut buffer = Vec::new();

        buffer.extend_from_slice(&bytes[..split_index]);
        assert!(drain_complete_sse_frames(&mut buffer).unwrap().is_empty());
        assert_eq!(buffer, bytes[..split_index]);

        buffer.extend_from_slice(&bytes[split_index..]);
        let frames = drain_complete_sse_frames(&mut buffer).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0], text.trim_end_matches("\n\n"));
        assert!(!frames[0].contains('�'));

        let events = parse_sse_events(&(frames[0].clone() + "\n\n"));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].payload["name"], json!("项目💡"));
        assert!(buffer.is_empty());
    }

    #[test]
    fn sse_frame_drain_errors_on_invalid_utf8() {
        let mut buffer = b"data: ".to_vec();
        buffer.push(0xff);
        buffer.extend_from_slice(b"\n\n");

        let error = drain_complete_sse_frames(&mut buffer).unwrap_err();
        assert!(error.message.contains("invalid UTF-8 in event stream"));
    }

    #[test]
    fn sse_frame_drain_keeps_incomplete_trailing_data() {
        let mut buffer = b"data: {\"ts_ms\":1,\"kind\":\"one\",\"project_id\":null,\"payload\":{}}\n\ndata: partial".to_vec();

        let frames = drain_complete_sse_frames(&mut buffer).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(
            frames[0],
            "data: {\"ts_ms\":1,\"kind\":\"one\",\"project_id\":null,\"payload\":{}}"
        );
        assert_eq!(buffer, b"data: partial");
    }

    #[test]
    fn sse_frame_drain_extracts_multiple_frames() {
        let mut buffer = b"data: {\"ts_ms\":1,\"kind\":\"one\",\"project_id\":null,\"payload\":{}}\n\ndata: {\"ts_ms\":2,\"kind\":\"two\",\"project_id\":null,\"payload\":{}}\n\n".to_vec();

        let frames = drain_complete_sse_frames(&mut buffer).unwrap();
        assert_eq!(frames.len(), 2);
        assert!(buffer.is_empty());

        let events = parse_sse_events(&(frames.join("\n\n") + "\n\n"));
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].kind, "one");
        assert_eq!(events[1].kind, "two");
    }

    #[tokio::test]
    async fn events_follow_half_dead_listener_fails_bounded() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (accepted_tx, mut accepted_rx) = tokio::sync::oneshot::channel();
        let accept_task = tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            accepted_tx.send(()).unwrap();
            std::future::pending::<()>().await;
        });

        let mut info = daemon_info(port);
        info.auth_token = None;
        let result = tokio::time::timeout(
            Duration::from_secs(32),
            daemon_feed(&info, &[Topic::DaemonEvents]),
        )
        .await
        .unwrap();
        let error = result
            .err()
            .expect("half-dead listener must not return a feed");
        assert!(error.message.contains("failed to open event bus"));
        accepted_rx
            .try_recv()
            .expect("fixture must accept the peer");
        accept_task.abort();
    }

    fn daemon_info(port: u16) -> DaemonInfo {
        DaemonInfo {
            pid: 1,
            port,
            bind: "127.0.0.1".to_string(),
            https_bind: None,
            version: refact_lsp::version::VERSION.to_string(),
            executable_sha256: None,
            launch_nonce: None,
            auth_token: Some("secret".to_string()),
            started_at_ms: 0,
            hostname_local: "test.local".to_string(),
            urls: crate::daemon::state::DaemonUrls {
                loopback: format!("http://127.0.0.1:{port}"),
                mdns: String::new(),
                https: None,
            },
        }
    }

    struct EnvGuard {
        daemon_dir: Option<std::ffi::OsString>,
        cache: Option<String>,
        config: Option<String>,
        worker_cmd: Option<String>,
        backoff: Option<String>,
        crash: Option<String>,
    }

    impl EnvGuard {
        fn set_basic(cache: &Path, config: &Path) -> Self {
            // Core honours the daemon root overrides only in test mode.
            refact_lsp::test_mode::activate();
            let guard = Self {
                daemon_dir: std::env::var_os(crate::daemon::paths::DAEMON_DIR_ENV),
                cache: std::env::var("REFACT_DAEMON_CACHE_DIR").ok(),
                config: std::env::var("REFACT_DAEMON_CONFIG_DIR").ok(),
                worker_cmd: std::env::var("REFACT_DAEMON_WORKER_CMD").ok(),
                backoff: std::env::var("REFACT_DAEMON_SUPERVISOR_BACKOFF_MS").ok(),
                crash: std::env::var("FAKE_WORKER_CRASH").ok(),
            };
            std::env::set_var(crate::daemon::paths::DAEMON_DIR_ENV, cache.join("daemon"));
            std::env::set_var("REFACT_DAEMON_CACHE_DIR", cache);
            std::env::set_var("REFACT_DAEMON_CONFIG_DIR", config);
            std::env::remove_var("REFACT_DAEMON_WORKER_CMD");
            std::env::remove_var("REFACT_DAEMON_SUPERVISOR_BACKOFF_MS");
            std::env::remove_var("FAKE_WORKER_CRASH");
            guard
        }

        fn set(cache: &Path, config: &Path) -> Option<Self> {
            if std::process::Command::new("python3")
                .arg("--version")
                .output()
                .is_err()
            {
                return None;
            }
            // Core honours the daemon root overrides only in test mode.
            refact_lsp::test_mode::activate();
            let guard = Self {
                daemon_dir: std::env::var_os(crate::daemon::paths::DAEMON_DIR_ENV),
                cache: std::env::var("REFACT_DAEMON_CACHE_DIR").ok(),
                config: std::env::var("REFACT_DAEMON_CONFIG_DIR").ok(),
                worker_cmd: std::env::var("REFACT_DAEMON_WORKER_CMD").ok(),
                backoff: std::env::var("REFACT_DAEMON_SUPERVISOR_BACKOFF_MS").ok(),
                crash: std::env::var("FAKE_WORKER_CRASH").ok(),
            };
            let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../..")
                .join("tests")
                .join("fake_worker.py");
            std::env::set_var(crate::daemon::paths::DAEMON_DIR_ENV, cache.join("daemon"));
            std::env::set_var("REFACT_DAEMON_CACHE_DIR", cache);
            std::env::set_var("REFACT_DAEMON_CONFIG_DIR", config);
            std::env::set_var(
                "REFACT_DAEMON_WORKER_CMD",
                shell_words::join(["python3", script.to_string_lossy().as_ref()]),
            );
            std::env::set_var("REFACT_DAEMON_SUPERVISOR_BACKOFF_MS", "1");
            std::env::remove_var("FAKE_WORKER_CRASH");
            Some(guard)
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            let key = crate::daemon::paths::DAEMON_DIR_ENV;
            match self.daemon_dir.take() {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
            restore("REFACT_DAEMON_CACHE_DIR", self.cache.take());
            restore("REFACT_DAEMON_CONFIG_DIR", self.config.take());
            restore("REFACT_DAEMON_WORKER_CMD", self.worker_cmd.take());
            restore("REFACT_DAEMON_SUPERVISOR_BACKOFF_MS", self.backoff.take());
            restore("FAKE_WORKER_CRASH", self.crash.take());
        }
    }

    fn restore(key: &str, value: Option<String>) {
        match value {
            Some(value) => std::env::set_var(key, value),
            None => std::env::remove_var(key),
        }
    }

    async fn wait_for_daemon_info(path: &Path) -> crate::daemon::state::DaemonInfo {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
        loop {
            if let Ok(Some(info)) = crate::daemon::state::read_daemon_info(path).await {
                return info;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "daemon did not start"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn wait_for_daemon_ready(info: &crate::daemon::state::DaemonInfo) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
        loop {
            if client::ping_daemon(info).await.is_alive() {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "daemon did not become responsive"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn start_test_daemon(
        cache_dir: &tempfile::TempDir,
    ) -> (
        crate::daemon::state::DaemonInfo,
        tokio::task::JoinHandle<i32>,
    ) {
        let paths = crate::daemon::RuntimePaths::in_dir(&crate::daemon::paths::daemon_dir());
        let config = crate::daemon::config::DaemonConfig {
            bind: "127.0.0.1".to_string(),
            port: 0,
            ..crate::daemon::config::DaemonConfig::default()
        };
        let task = tokio::spawn(async move { crate::daemon::run_test_daemon(config, paths).await });
        let daemon_json = cache_dir.path().join("daemon").join("daemon.json");
        let info = wait_for_daemon_info(&daemon_json).await;
        wait_for_daemon_ready(&info).await;
        (info, task)
    }

    #[tokio::test]
    #[serial_test::serial(daemon)]
    async fn https_host_changes_reject_uncovered_addresses_and_preserve_dynamic_port() {
        use crate::daemon::{config, paths, run_test_daemon, RuntimePaths};
        let cache = tempfile::tempdir().unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let _guard = EnvGuard::set_basic(cache.path(), config_dir.path());
        let path = paths::daemon_config_path();
        assert_eq!(path, cache.path().join("daemon/daemon.yaml"));
        let mut config = config::DaemonConfig::default();
        config.port = 0;
        config.https.enabled = true;
        config.https.port = 0;
        config.auth.enabled = true;
        config.auth.token = Some("test-only".into());
        config::save_to_path(&config, &path).await.unwrap();
        let before = std::fs::read(&path).unwrap();
        let task = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(run_test_daemon(
            config.clone(),
            RuntimePaths::in_dir(&paths::daemon_dir()),
        )));
        let info = wait_for_daemon_info(&paths::daemon_json_path()).await;
        assert_ne!(info.https_bind.unwrap().port(), 0);
        for host in ["127.0.0.2", "::ffff:127.0.0.1", "::ffff:127.0.0.2"] {
            let result =
                client::post_json::<_, Value>(&info, "/daemon/v1/host", &json!({"host":host}))
                    .await;
            assert!(
                matches!(result, Err(DaemonClientError::Status {status:400, ref body}) if body.contains("HTTPS")),
                "{host}: {result:?}"
            );
            assert_eq!(std::fs::read(&path).unwrap(), before);
            assert!(client::ping_daemon(&info).await.is_alive());
        }
        let saved: Value = client::post_json(
            &info,
            "/daemon/v1/settings",
            &json!({"lan_enabled":false,"mdns_enabled":false,"auth_enabled":true}),
        )
        .await
        .unwrap();
        assert_eq!(saved["restarting"], true);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(10), task)
                .await
                .unwrap()
                .unwrap(),
            0
        );
        config.mdns.enabled = Some(false);
        assert_eq!(config::load_from_path(&path).await.unwrap(), config);
    }

    async fn shutdown_test_daemon(
        info: &crate::daemon::state::DaemonInfo,
        task: tokio::task::JoinHandle<i32>,
    ) {
        client::shutdown_daemon(info, "test").await.unwrap();
        assert_eq!(task.await.unwrap(), 0);
    }

    async fn retry_open_project(info: &crate::daemon::state::DaemonInfo, root: &Path) -> Value {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
        loop {
            match client::post_json::<_, Value>(
                info,
                "/daemon/v1/projects/open",
                &json!({"root": root}),
            )
            .await
            {
                Ok(value) => return value,
                Err(error) => {
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "daemon project open failed: {error}"
                    );
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial(daemon)]
    async fn stop_daemon_missing_file_does_not_spawn() {
        let cache_dir = tempfile::tempdir().unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let Some(_guard) = EnvGuard::set(cache_dir.path(), config_dir.path()) else {
            return;
        };
        let mut out = Vec::new();
        assert_eq!(stop_daemon(false, &mut out).await.unwrap(), 0);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "no daemon running (missing)\n"
        );
        assert!(!crate::daemon::paths::daemon_json_path().exists());
    }

    #[tokio::test]
    #[serial_test::serial(daemon)]
    async fn stop_daemon_stale_file_does_not_spawn() {
        let cache_dir = tempfile::tempdir().unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let _guard = EnvGuard::set_basic(cache_dir.path(), config_dir.path());
        let discovery_path = crate::daemon::paths::daemon_json_path();
        assert_eq!(
            discovery_path,
            cache_dir.path().join("daemon").join("daemon.json")
        );
        let (port, reservation) = crate::daemon::test_support::refused_loopback_port();
        let mut stale = daemon_info(port);
        stale.pid = std::process::id();
        crate::daemon::state::write_daemon_info_atomic(&discovery_path, &stale)
            .await
            .unwrap();
        let mut out = Vec::new();
        assert_eq!(stop_daemon(true, &mut out).await.unwrap(), 0);
        assert_eq!(
            serde_json::from_slice::<Value>(&out).unwrap(),
            json!({"stopped": false, "reason": "stale"})
        );
        let info = crate::daemon::state::read_daemon_info(&discovery_path)
            .await
            .unwrap();
        assert_eq!(info, Some(stale));
        drop(reservation);
    }

    #[tokio::test]
    #[serial_test::serial(daemon)]
    async fn project_stop_and_restart_missing_daemon_do_not_spawn() {
        let cache_dir = tempfile::tempdir().unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let _guard = EnvGuard::set_basic(cache_dir.path(), config_dir.path());

        for command in [
            CliCommand::Stop {
                target: Some("project".to_string()),
                daemon: false,
                json: true,
            },
            CliCommand::Restart {
                target: Some("project".to_string()),
                daemon: false,
                json: true,
            },
        ] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let code = run_with_io(
                CliOptions {
                    command,
                },
                &mut stdout,
                &mut stderr,
            )
            .await;

            assert_eq!(code, 1);
            assert!(stderr.is_empty());
            let value = serde_json::from_slice::<Value>(&stdout).unwrap();
            assert_eq!(value["ok"], false);
            assert!(value["error"]
                .as_str()
                .unwrap()
                .contains("daemon not running"));
            assert!(!crate::daemon::paths::daemon_json_path().exists());
        }
    }

    #[tokio::test]
    #[serial_test::serial(daemon)]
    async fn account_commands_use_local_files_and_do_not_trust_a_generated_daemon_token() {
        use crate::daemon::paths;
        use refact_auth_core::{AccountStore, MultiUserMode};

        let cache = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let _guard = EnvGuard::set_basic(cache.path(), config.path());
        let dir = cache.path().join("daemon");
        assert_eq!(
            paths::multiuser_config_path().unwrap(),
            dir.join("multiuser.json")
        );
        assert_eq!(paths::daemon_config_path(), dir.join("daemon.yaml"));
        assert_eq!(paths::daemon_json_path(), dir.join("daemon.json"));
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let status = runtime_args(&["multi-user", "status"]).unwrap();
        assert_eq!(run_with_io(status, &mut stdout, &mut stderr).await, 0);
        assert_eq!(
            stdout.as_slice(),
            b"Multi-user mode: off (not initialized)\n"
        );
        assert!(stderr.is_empty());
        assert!(!dir.exists());

        std::fs::create_dir(&dir).unwrap();
        let store = AccountStore::new(paths::multiuser_config_path().unwrap()).unwrap();
        store
            .bootstrap_first_admin("Alice", "fixture passphrase")
            .unwrap();
        stdout.clear();
        let list = runtime_args(&["users", "list"]).unwrap();
        assert_eq!(run_with_io(list, &mut stdout, &mut stderr).await, 0);
        assert_eq!(stdout.as_slice(), b"USERNAME\tROLE\nAlice\tadmin (owner)\n");
        assert!(stderr.is_empty());
        assert!(!paths::daemon_json_path().exists());

        let mut info = daemon_info(8488);
        info.bind = "0.0.0.0".into();
        let off = runtime_args(&["multi-user", "off", "--json"]).unwrap();
        let changed_basic =
            "bind: 0.0.0.0\nauth: {enabled: true, username: alice, password: fixture}";
        let explicit_token = "bind: 0.0.0.0\nauth: {enabled: true, token: different-token}";
        for (yaml, started_at) in [
            ("bind: 127.0.0.1", u64::MAX),
            ("bind: 0.0.0.0\nauth: {enabled: true}", u64::MAX),
            (changed_basic, 0),
            (explicit_token, u64::MAX),
        ] {
            info.started_at_ms = started_at;
            std::fs::write(paths::daemon_config_path(), yaml).unwrap();
            std::fs::write(
                paths::daemon_json_path(),
                serde_json::to_vec(&info).unwrap(),
            )
            .unwrap();
            stdout.clear();
            assert_eq!(run_with_io(off.clone(), &mut stdout, &mut stderr).await, 1);
            assert!(stderr.is_empty());
            let error: Value = serde_json::from_slice(&stdout).unwrap();
            assert_eq!(error["ok"], false);
            assert_eq!(error["exit_code"], 1);
            assert!(!error.to_string().contains("different-token"));
            assert_eq!(store.state().unwrap().mode(), MultiUserMode::On);
        }
        info.auth_token = Some("different-token".into());
        std::fs::write(
            paths::daemon_json_path(),
            serde_json::to_vec(&info).unwrap(),
        )
        .unwrap();
        stdout.clear();
        assert_eq!(run_with_io(off, &mut stdout, &mut stderr).await, 0);
        assert_eq!(
            serde_json::from_slice::<Value>(&stdout).unwrap(),
            json!({"mode": "off"})
        );
        assert!(stderr.is_empty());
        assert_eq!(store.state().unwrap().mode(), MultiUserMode::Off);
    }

    #[tokio::test]
    #[serial_test::serial(daemon)]
    async fn run_with_io_json_error_uses_stdout_and_silent_stderr() {
        let cache_dir = tempfile::tempdir().unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let _guard = EnvGuard::set_basic(cache_dir.path(), config_dir.path());
        tokio::fs::create_dir_all(crate::daemon::paths::daemon_dir())
            .await
            .unwrap();
        tokio::fs::write(crate::daemon::paths::daemon_json_path(), b"not json")
            .await
            .unwrap();

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = run_with_io(
            CliOptions {
                command: CliCommand::Status {
                    json: true,
                },
            },
            &mut stdout,
            &mut stderr,
        )
        .await;
        assert_eq!(code, 1);
        assert!(stderr.is_empty());
        let value = serde_json::from_slice::<Value>(&stdout).unwrap();
        assert_eq!(value["ok"], false);
        assert_eq!(value["exit_code"], 1);
        assert!(value["error"]
            .as_str()
            .unwrap()
            .contains("failed to read daemon.json"));
    }

    #[tokio::test]
    #[serial_test::serial(daemon)]
    async fn https_daemon_status_is_passive_and_wrong_runtime_is_not_modified() {
        use axum::http::HeaderMap;
        use std::sync::{Arc, Mutex};

        async fn invoke(action: &str, code: i32) -> Value {
            let args = ["https", action, "--daemon", "--json"].map(std::ffi::OsString::from);
            let mut out = Vec::new();
            let mut err = Vec::new();
            let options = parse_cli_args(&args).unwrap();
            assert_eq!(run_with_io(options, &mut out, &mut err).await, code);
            assert!(err.is_empty());
            serde_json::from_slice(&out).unwrap()
        }

        let cache = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let _guard = EnvGuard::set_basic(cache.path(), config.path());
        let discovery = crate::daemon::paths::daemon_json_path();
        assert_eq!(
            invoke("status", 1).await["error"],
            "daemon not running: daemon.json not found"
        );
        assert!(!discovery.exists());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        crate::daemon::state::write_daemon_info_atomic(&discovery, &daemon_info(port))
            .await
            .unwrap();
        let status = json!({
            "kind": "daemon", "enabled": false, "remote": false, "mdns": false,
            "local_url": format!("http://127.0.0.1:{port}"), "url": null, "ca_url": null,
            "fingerprint": null, "expires_at_ms": null, "devices": [], "pending": []
        });
        let reply = Arc::new(Mutex::new(status.clone()));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let observed = requests.clone();
        let data = reply.clone();
        let app = axum::Router::new().route(
            "/_refact/network",
            axum::routing::any(move |method: axum::http::Method, headers: HeaderMap| {
                observed.lock().unwrap().push((method, headers));
                let body = data.lock().unwrap().clone();
                async move { axum::Json(body) }
            }),
        );
        let _server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(
            axum::Server::from_tcp(listener.into_std().unwrap())
                .unwrap()
                .serve(app.into_make_service()),
        ));
        assert_eq!(invoke("status", 0).await, status);
        assert!(invoke("pair", 1).await["error"]
            .as_str()
            .unwrap()
            .contains("LAN HTTPS"));
        reply.lock().unwrap()["kind"] = json!("standalone");
        assert_eq!(
            invoke("enable", 1).await["error"],
            "unexpected Refact runtime or local control URL"
        );
        reply.lock().unwrap()["kind"] = json!("daemon");
        reply.lock().unwrap()["local_url"] = json!("http://example.invalid:80");
        assert_eq!(
            invoke("disable", 1).await["error"],
            "unexpected Refact runtime or local control URL"
        );
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 4);
        for (method, headers) in requests.iter() {
            assert_eq!(method, &axum::http::Method::GET);
            assert_eq!(
                headers["host"].to_str().unwrap(),
                format!("127.0.0.1:{port}")
            );
            assert!(!headers.contains_key("authorization"));
            assert!(!headers.contains_key("cookie"));
        }
    }

    #[tokio::test]
    #[serial_test::serial(daemon)]
    async fn status_json_missing_daemon_json_is_passive_unreachable() {
        let cache_dir = tempfile::tempdir().unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let _guard = EnvGuard::set_basic(cache_dir.path(), config_dir.path());

        let mut out = Vec::new();
        assert_eq!(run_status(true, &mut out).await.unwrap(), 1);
        assert_eq!(
            serde_json::from_slice::<Value>(&out).unwrap(),
            json!({"reachable": false, "reason": "daemon.json not found"})
        );
        assert!(!crate::daemon::paths::daemon_json_path().exists());
    }

    #[tokio::test]
    #[serial_test::serial(daemon)]
    async fn stop_daemon_auth_enabled_live_daemon_shuts_down() {
        let cache_dir = tempfile::tempdir().unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let Some(_guard) = EnvGuard::set(cache_dir.path(), config_dir.path()) else {
            return;
        };
        let paths = crate::daemon::RuntimePaths::in_dir(&crate::daemon::paths::daemon_dir());
        let config = crate::daemon::config::DaemonConfig {
            bind: "127.0.0.1".to_string(),
            port: 0,
            auth: crate::daemon::config::AuthConfig {
                enabled: true,
                token: Some("secret".to_string()),
                ..Default::default()
            },
            ..crate::daemon::config::DaemonConfig::default()
        };
        let task = tokio::spawn(async move { crate::daemon::run_test_daemon(config, paths).await });
        let daemon_json = cache_dir.path().join("daemon").join("daemon.json");
        let info = wait_for_daemon_info(&daemon_json).await;
        assert_eq!(info.auth_token.as_deref(), Some("secret"));

        let mut out = Vec::new();
        assert_eq!(stop_daemon(false, &mut out).await.unwrap(), 0);
        assert_eq!(String::from_utf8(out).unwrap(), "daemon stopped\n");
        assert_eq!(task.await.unwrap(), 0);
    }

    /// A daemon from before the event bus is running. Once it is told to stop, `next` is there in
    /// its place.
    async fn publish_pre_bus_daemon(
        next: Option<DaemonInfo>,
    ) -> tokio_util::task::AbortOnDropHandle<()> {
        use axum::routing::{get, post};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let old = DaemonInfo {
            pid: 4242,
            version: "8.6.4".into(),
            ..daemon_info(listener.local_addr().unwrap().port())
        };
        let status = json!({"pid": old.pid, "version": old.version});
        let path = crate::daemon::paths::daemon_json_path();
        crate::daemon::state::write_daemon_info_atomic(&path, &old)
            .await
            .unwrap();
        let app = axum::Router::new()
            .route(
                "/daemon/v1/status",
                get(move || async move { axum::Json(status) }),
            )
            .route(
                "/daemon/v1/shutdown",
                post(move || async move {
                    match next {
                        Some(next) => crate::daemon::state::write_daemon_info_atomic(&path, &next)
                            .await
                            .unwrap(),
                        None => tokio::fs::remove_file(&path).await.unwrap(),
                    }
                    axum::Json(json!({"success": true}))
                }),
            );
        let server = axum::Server::from_tcp(listener)
            .unwrap()
            .serve(app.into_make_service());
        tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            let _ = server.await;
        }))
    }

    #[tokio::test]
    #[serial_test::serial(daemon)]
    async fn a_daemon_from_before_the_event_bus_can_be_stopped_and_restarted() {
        let cache_dir = tempfile::tempdir().unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let Some(_guard) = EnvGuard::set(cache_dir.path(), config_dir.path()) else {
            return;
        };
        let _old = publish_pre_bus_daemon(None).await;
        let mut out = Vec::new();
        assert_eq!(stop_daemon(false, &mut out).await.unwrap(), 0);
        assert_eq!(String::from_utf8(out).unwrap(), "daemon stopped\n");

        let (info, task) = start_test_daemon(&cache_dir).await;
        let _old = publish_pre_bus_daemon(Some(info.clone())).await;
        let mut out = Vec::new();
        assert_eq!(restart_daemon(false, &mut out).await.unwrap(), 0);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!("daemon restarted: pid {}, port {}\n", info.pid, info.port)
        );
        client::shutdown_daemon(&info, "test").await.unwrap();
        assert_eq!(task.await.unwrap(), 0);
    }

    #[tokio::test]
    #[serial_test::serial(daemon)]
    async fn projects_prune_previews_then_forgets_only_missing_roots() {
        let cache_dir = tempfile::tempdir().unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let Some(_guard) = EnvGuard::set(cache_dir.path(), config_dir.path()) else {
            return;
        };
        let kept_dir = tempfile::tempdir().unwrap();
        let gone_dir = tempfile::tempdir().unwrap();
        let (info, task) = start_test_daemon(&cache_dir).await;
        wait_for_daemon_ready(&info).await;

        async fn projects(command: ProjectsCommand) -> Value {
            let mut out = Vec::new();
            let code = run_inner(
                CliOptions {
                    command: CliCommand::Projects {
                        command,
                        json: true,
                    },
                },
                &mut out,
            )
            .await
            .unwrap();
            assert_eq!(code, 0);
            serde_json::from_slice(&out).unwrap()
        }
        let ids = |value: &Value, field: &str| {
            value[field]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item.get("id").unwrap_or(item).as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        let kept = projects(ProjectsCommand::Open {
            path: kept_dir.path().to_path_buf(),
        })
        .await["project_id"]
            .as_str()
            .unwrap()
            .to_string();
        let gone = projects(ProjectsCommand::Open {
            path: gone_dir.path().to_path_buf(),
        })
        .await["project_id"]
            .as_str()
            .unwrap()
            .to_string();
        drop(gone_dir);

        let preview = projects(ProjectsCommand::Prune {
            apply: false,
        })
        .await;
        assert_eq!(ids(&preview, "missing"), vec![gone.clone()]);
        assert!(ids(&preview, "forgotten").is_empty());
        let listed = ids(&projects(ProjectsCommand::List).await, "projects");
        assert!(listed.contains(&gone) && listed.contains(&kept));

        let applied = projects(ProjectsCommand::Prune {
            apply: true,
        })
        .await;
        assert_eq!(ids(&applied, "forgotten"), vec![gone.clone()]);
        let listed = ids(&projects(ProjectsCommand::List).await, "projects");
        assert!(
            !listed.contains(&gone),
            "the next listing must not serve the pre-prune registry"
        );
        assert!(listed.contains(&kept));

        shutdown_test_daemon(&info, task).await;
    }

    #[tokio::test]
    #[serial_test::serial(daemon)]
    async fn ps_projects_logs_events_status_roundtrip_live_daemon() {
        let cache_dir = tempfile::tempdir().unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let Some(_guard) = EnvGuard::set(cache_dir.path(), config_dir.path()) else {
            return;
        };
        let project_dir = tempfile::tempdir().unwrap();
        let (info, task) = start_test_daemon(&cache_dir).await;
        wait_for_daemon_ready(&info).await;

        let mut out = Vec::new();
        assert_eq!(
            run_inner(
                CliOptions {
                    command: CliCommand::Projects {
                        command: ProjectsCommand::Open {
                            path: project_dir.path().to_path_buf()
                        },
                        json: true
                    }
                },
                &mut out
            )
            .await
            .unwrap(),
            0
        );
        let opened: Value = serde_json::from_slice(&out).unwrap();
        let project_id = opened["project_id"].as_str().unwrap().to_string();
        let root = Path::new(opened["root"].as_str().unwrap());

        out.clear();
        assert_eq!(
            run_inner(
                CliOptions {
                    command: CliCommand::Projects {
                        command: ProjectsCommand::List,
                        json: true
                    }
                },
                &mut out
            )
            .await
            .unwrap(),
            0
        );
        let projects = serde_json::from_slice::<Value>(&out).unwrap();
        assert!(projects["projects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|project| { project["id"].as_str() == Some(project_id.as_str()) }));
        assert!(projects.as_array().is_none());

        out.clear();
        let daemon_marker = "daemon-log-marker-B2\n";
        let worker_marker = "worker-log-marker-B2\n";
        tokio::fs::create_dir_all(crate::daemon::paths::logs_dir())
            .await
            .unwrap();
        tokio::fs::write(crate::daemon::paths::daemon_log_path(), daemon_marker)
            .await
            .unwrap();
        tokio::fs::write(
            crate::daemon::paths::project_worker_log_path(
                &crate::daemon::paths::daemon_dir(),
                &project_id,
                root,
            ),
            worker_marker,
        )
        .await
        .unwrap();
        assert_eq!(
            run_inner(
                CliOptions {
                    command: CliCommand::Ps {
                        json: false
                    }
                },
                &mut out
            )
            .await
            .unwrap(),
            0
        );
        let ps = String::from_utf8(out.clone()).unwrap();
        assert!(ps.contains("daemon pid="));
        assert!(ps.contains("PROJECT"));

        out.clear();
        assert_eq!(
            run_inner(
                CliOptions {
                    command: CliCommand::Projects {
                        command: ProjectsCommand::Pin {
                            target: project_id[..6].to_string()
                        },
                        json: true
                    }
                },
                &mut out
            )
            .await
            .unwrap(),
            0
        );
        assert!(serde_json::from_slice::<Value>(&out).unwrap()["pinned"]
            .as_bool()
            .unwrap());

        out.clear();
        assert_eq!(
            run_inner(
                CliOptions {
                    command: CliCommand::Logs {
                        target: Some(project_id.clone()),
                        daemon: false,
                        follow: false,
                        json: true
                    }
                },
                &mut out
            )
            .await
            .unwrap(),
            0
        );
        let log = serde_json::from_slice::<Value>(&out).unwrap()["log"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(log.contains(worker_marker));
        assert!(!log.contains(daemon_marker));

        out.clear();
        assert_eq!(
            run_inner(
                CliOptions {
                    command: CliCommand::Events {
                        kind: Some("project_opened".to_string()),
                        follow: false,
                        json: true
                    }
                },
                &mut out
            )
            .await
            .unwrap(),
            0
        );
        let events = serde_json::from_slice::<Vec<DaemonEvent>>(&out).unwrap();
        assert!(events.iter().any(|event| event.kind == "project_opened"));

        out.clear();
        assert_eq!(
            run_inner(
                CliOptions {
                    command: CliCommand::Status {
                        json: false
                    }
                },
                &mut out
            )
            .await
            .unwrap(),
            0
        );
        let status = String::from_utf8(out).unwrap();
        assert!(
            status.starts_with(&format!("daemon pid={} port={} ", info.pid, info.port)),
            "{status}"
        );
        assert!(
            status.contains(&format!("HTTP bind: {}\n", info.bind)),
            "{status}"
        );

        shutdown_test_daemon(&info, task).await;
    }

    #[tokio::test]
    #[serial_test::serial(daemon)]
    #[cfg_attr(
        windows,
        ignore = "Windows artifact runners can leave proxy worker unavailable"
    )]
    async fn cron_cli_dispatches_through_daemon_proxy() {
        let cache_dir = tempfile::tempdir().unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let Some(_guard) = EnvGuard::set(cache_dir.path(), config_dir.path()) else {
            return;
        };
        let project_dir = tempfile::tempdir().unwrap();
        let (info, task) = start_test_daemon(&cache_dir).await;
        let opened: Value = retry_open_project(&info, project_dir.path()).await;
        let project_id = opened["project_id"].as_str().unwrap().to_string();

        let mut out = Vec::new();
        run_inner(
            CliOptions {
                command: CliCommand::Cron {
                    command: CronCommand::List {
                        project: Some(project_id.clone()),
                    },
                    json: true,
                },
            },
            &mut out,
        )
        .await
        .unwrap();
        let listed = serde_json::from_slice::<Value>(&out).unwrap();
        assert_eq!(listed[0]["id"], "job-1");

        out.clear();
        run_inner(
            CliOptions {
                command: CliCommand::Cron {
                    command: CronCommand::Pause {
                        project: Some(project_id.clone()),
                        id: "job-1".to_string(),
                    },
                    json: true,
                },
            },
            &mut out,
        )
        .await
        .unwrap();
        let paused = serde_json::from_slice::<Value>(&out).unwrap();
        assert_eq!(paused["method"], "PATCH");
        assert_eq!(paused["path"], "/v1/scheduler/cron/job-1");
        assert!(paused["body_text"]
            .as_str()
            .unwrap()
            .contains("\"enabled\":false"));

        shutdown_test_daemon(&info, task).await;
    }
}
