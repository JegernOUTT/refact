use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{TimeZone, Utc};
use chrono_tz::Tz;
use serde_json::{json, Value};
use tokio::sync::{Mutex as AMutex, Notify};

use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::{ChatContent, ChatMessage, ContextEnum};
use crate::chat::internal_roles::{event, EventSubkind};
use crate::files_correction::get_active_project_path;
use crate::scheduler::exec_action::cwd_to_save;
use crate::scheduler::schedule::parse_schedule;
use crate::scheduler::{
    delivery_kind, human_schedule_for_trigger as scheduler_human_schedule_for_trigger, next_run_ms,
    open_durable_cron_store, push_from_value, push_schema, scheduler_timezone, session_cron_store,
    Action, AgentTarget, CronStore, Delivery, Job, Trigger, delivery_from_value,
};
use refact_core::chat_types::PushMode;
use crate::tools::tools_description::{ToolDesc, ToolSource, ToolSourceType};
use crate::worktrees::types::WorktreeMeta;

const ONE_YEAR_MS: u64 = 365 * 24 * 60 * 60 * 1000;

#[derive(Clone, Debug)]
pub(crate) struct CronCreateInput {
    pub(crate) cron: Option<String>,
    pub(crate) every: Option<String>,
    pub(crate) at: Option<String>,
    pub(crate) tz: Option<String>,
    pub(crate) trigger: Option<Trigger>,
    pub(crate) prompt: Option<String>,
    pub(crate) command: Option<String>,
    pub(crate) command_argv: Option<Vec<String>>,
    pub(crate) cwd: Option<String>,
    pub(crate) timeout_secs: Option<u64>,
    pub(crate) delivery: Delivery,
    pub(crate) push: PushMode,
    pub(crate) recurring: Option<bool>,
    pub(crate) durable: Option<bool>,
    pub(crate) isolated: bool,
    pub(crate) description: String,
}

#[derive(Clone)]
pub(crate) struct CronCreateRuntime {
    pub(crate) session_store: Arc<dyn CronStore>,
    pub(crate) durable_store: Option<Arc<dyn CronStore>>,
    pub(crate) change_notify: Arc<Notify>,
    pub(crate) now_ms: u64,
    pub(crate) timezone: Tz,
    pub(crate) chat_id: Option<String>,
    pub(crate) mode: Option<String>,
    pub(crate) model: Option<String>,
}

#[derive(Debug)]
pub(crate) struct CronCreateOutcome {
    pub(crate) task: Job,
    pub(crate) human_schedule: String,
    pub(crate) summary: String,
}

pub(crate) fn create_description(config_path: String) -> ToolDesc {
    ToolDesc {
            name: "schedule".to_string(),
            display_name: "Create Scheduled Prompt".to_string(),
            source: ToolSource {
                source_type: ToolSourceType::Builtin,
                config_path,
            },
            experimental: false,
            allow_parallel: false,
            description: "Schedule a prompt to be enqueued later. Use a standard 5-field cron expression (`minute hour day-of-month month day-of-week`) evaluated in the local timezone. Set `recurring` to true for repeated prompts or false for a one-shot prompt that is removed after it fires. Omit `durable` to persist in the current project when a project store exists; set it false for a session-only in-memory schedule. Scheduler jitter is applied automatically so jobs may run shortly after the exact cron instant. Recurring jobs continue until paused or deleted; there is no automatic lifetime expiry.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "cron": { "type": "string", "description": "Standard 5-field cron expression in local time. Required unless every or at is set." },
                    "every": { "type": "string", "description": "Interval such as 30m, 2h, or 1d. Mutually exclusive with cron and at." },
                    "at": { "type": "string", "description": "One-shot time as RFC3339 or relative duration such as in 30m. Mutually exclusive with cron and every." },
                    "trigger": {
                        "type": "object",
                        "properties": {
                            "kind": { "type": "string", "enum": ["webhook"] },
                            "hook_id": { "type": "string", "description": "Inbound daemon hook id that fires this job." }
                        },
                        "required": ["kind", "hook_id"],
                        "description": "Webhook trigger. Mutually exclusive with cron, every, and at. Webhook jobs never time-fire."
                    },
                    "hook_id": { "type": "string", "description": "Shortcut for trigger {kind:'webhook', hook_id}." },
                    "tz": { "type": "string", "description": "IANA timezone for cron schedules, such as UTC or Asia/Kolkata." },
                    "prompt": { "type": "string", "description": "Prompt enqueued at each fire time. Mutually exclusive with command and command_argv." },
                    "command": { "type": "string", "description": "Command line to shell-split and run without an agent turn. Mutually exclusive with prompt and command_argv." },
                    "command_argv": { "type": "array", "items": { "type": "string" }, "description": "Command argv to run without an agent turn. Mutually exclusive with prompt and command." },
                    "cwd": { "type": "string", "description": "Optional command working directory, resolved under the active project." },
                    "timeout_secs": { "type": "integer", "description": "Optional command timeout in seconds." },
                    "delivery": {
                        "oneOf": [
                            { "type": "string", "enum": ["chat", "none"] },
                            {
                                "type": "object",
                                "properties": {
                                    "kind": { "type": "string", "enum": ["webhook"] },
                                    "url": { "type": "string" },
                                    "token": { "type": "string" }
                                },
                                "required": ["url"]
                            },
                            {
                                "type": "object",
                                "properties": {
                                    "kind": { "type": "string", "enum": ["notifier"] },
                                    "integration_id": { "type": "string" },
                                    "target": { "type": "string" }
                                },
                                "required": ["integration_id"]
                            }
                        ],
                        "description": "Delivery target: chat (default), none, webhook {url, token?}, or notifier {integration_id, target?}."
                    },
                    "push": push_schema(),
                    "recurring": { "type": "boolean", "default": true },
                    "durable": { "type": "boolean", "description": "Persist in the current project when true; stay session-only when false. Omitted defaults to durable when a project store exists." },
                    "isolated": { "type": "boolean", "default": false, "description": "Create a fresh isolated chat session for each fire instead of enqueueing into the current chat." },
                    "description": { "type": "string", "description": "Short description (≤80 chars) shown in the scheduler UI." }
                },
                "required": ["description"]
            }),
            output_schema: None,
            annotations: None,
        }
}

pub(crate) async fn execute_create(
    ccx: Arc<AMutex<AtCommandsContext>>,
    tool_call_id: &String,
    args: &HashMap<String, Value>,
) -> Result<(bool, Vec<ContextEnum>), String> {
    let mut input = input_from_args(args)?;
    let scope = ccx.lock().await.execution_scope.clone();
    let worktree = scope.as_ref().map(|scope| scope.worktree());
    if input.isolated {
        check_isolated(worktree)?;
    }
    input.cwd = cwd_to_save(worktree, &input.delivery, input.cwd)?;
    let (app, chat_id, project_root, mode, model) = cron_tool_context(ccx).await;
    let runtime = runtime_for_project(
        project_root,
        Some(chat_id.clone()),
        mode,
        model,
        unix_now_ms(),
        scheduler_timezone(),
    )?;
    let outcome = create_cron_job(input, runtime).await?;

    emit_created_notice(app, &chat_id, &outcome.task, &outcome.summary).await;

    let output = json!({
        "id": outcome.task.id,
        "human_schedule": outcome.human_schedule,
        "recurring": outcome.task.recurring,
        "durable": outcome.task.durable,
        "action_kind": outcome.task.action_kind(),
        "delivery_kind": delivery_kind(&outcome.task.delivery),
        "delivery": delivery_output(&outcome.task.delivery),
        "push": outcome.task.push,
        "isolated": outcome.task.is_isolated(),
    });

    Ok((
        false,
        vec![ContextEnum::ChatMessage(ChatMessage {
            role: "tool".to_string(),
            content: ChatContent::SimpleText(output.to_string()),
            tool_calls: None,
            tool_call_id: tool_call_id.clone(),
            ..Default::default()
        })],
    ))
}

/// An isolated job has no chat that would know a worktree: each run opens a new one, in the project.
pub(crate) fn check_isolated(worktree: Option<&WorktreeMeta>) -> Result<(), String> {
    let Some(worktree) = worktree else {
        return Ok(());
    };
    Err(format!(
        "An isolated job runs in the project {}, but this chat works in the worktree {}. Schedule it without `isolated`, so that it runs in this chat and its worktree, or from a chat that works in the project.",
        worktree.source_workspace_root.display(),
        worktree.root.display()
    ))
}

fn delivery_output(delivery: &Delivery) -> Value {
    match delivery {
        Delivery::Chat => json!({"kind": "chat"}),
        Delivery::Webhook {
            url,
            token,
        } => json!({
            "kind": "webhook",
            "url": url,
            "has_token": token.as_ref().is_some_and(|token| !token.trim().is_empty()),
        }),
        Delivery::Notifier {
            integration_id,
            target,
        } => json!({
            "kind": "notifier",
            "integration_id": integration_id,
            "target": target,
        }),
        Delivery::None => json!({"kind": "none"}),
    }
}

fn input_from_args(args: &HashMap<String, Value>) -> Result<CronCreateInput, String> {
    let cron = optional_string_arg(args, "cron")?;
    let every = optional_string_arg(args, "every")?;
    let at = optional_string_arg(args, "at")?;
    let tz = optional_string_arg(args, "tz")?;
    let trigger = trigger_arg(args)?;
    if cron.is_none() && every.is_none() && at.is_none() && trigger.is_none() {
        return Err("argument `cron` is required".to_string());
    }
    let prompt = optional_string_arg(args, "prompt")?;
    let command = optional_string_arg(args, "command")?;
    let command_argv = optional_string_array_arg(args, "command_argv")?;
    validate_action_args(prompt.as_ref(), command.as_ref(), command_argv.as_ref())?;
    let description = required_string_arg(args, "description")?;
    if description.chars().count() > 80 {
        return Err("description must be at most 80 characters".to_string());
    }
    Ok(CronCreateInput {
        cron,
        every,
        at,
        tz,
        trigger,
        prompt,
        command,
        command_argv,
        cwd: optional_string_arg(args, "cwd")?,
        timeout_secs: optional_u64_arg(args, "timeout_secs")?,
        delivery: delivery_arg(args)?,
        push: push_from_value(args.get("push"))?.unwrap_or_default(),
        recurring: optional_bool_arg(args, "recurring")?,
        durable: optional_bool_arg(args, "durable")?,
        isolated: optional_bool_arg(args, "isolated")?.unwrap_or(false),
        description,
    })
}

fn delivery_arg(args: &HashMap<String, Value>) -> Result<Delivery, String> {
    args.get("delivery")
        .map(delivery_from_value)
        .transpose()
        .map(|delivery| delivery.unwrap_or(Delivery::Chat))
}

fn trigger_arg(args: &HashMap<String, Value>) -> Result<Option<Trigger>, String> {
    let shortcut = optional_string_arg(args, "hook_id")?;
    let trigger = match args.get("trigger") {
        Some(Value::Object(map)) => {
            let kind = map.get("kind").and_then(Value::as_str).unwrap_or("webhook");
            if kind != "webhook" {
                return Err(format!("unsupported trigger `{kind}`"));
            }
            let hook_id = map
                .get("hook_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|hook_id| !hook_id.is_empty())
                .ok_or_else(|| "trigger webhook requires `hook_id`".to_string())?;
            Some(Trigger::Webhook {
                hook_id: hook_id.to_string(),
            })
        }
        Some(Value::String(kind)) if kind == "webhook" => {
            let hook_id = shortcut
                .clone()
                .ok_or_else(|| "trigger webhook requires `hook_id`".to_string())?;
            Some(Trigger::Webhook {
                hook_id,
            })
        }
        Some(Value::Null) | None => shortcut.map(|hook_id| Trigger::Webhook {
            hook_id,
        }),
        Some(other) => return Err(format!("argument `trigger` is invalid: {other:?}")),
    };
    Ok(trigger)
}

fn required_string_arg(args: &HashMap<String, Value>, name: &str) -> Result<String, String> {
    match args.get(name) {
        Some(Value::String(value)) if !value.trim().is_empty() => Ok(value.trim().to_string()),
        Some(Value::String(_)) | Some(Value::Null) | None => {
            Err(format!("argument `{name}` is required"))
        }
        Some(value) => Err(format!("argument `{name}` is not a string: {value:?}")),
    }
}

fn optional_string_arg(
    args: &HashMap<String, Value>,
    name: &str,
) -> Result<Option<String>, String> {
    match args.get(name) {
        Some(Value::String(value)) if !value.trim().is_empty() => {
            Ok(Some(value.trim().to_string()))
        }
        Some(Value::String(_)) | Some(Value::Null) | None => Ok(None),
        Some(value) => Err(format!("argument `{name}` is not a string: {value:?}")),
    }
}

fn optional_bool_arg(args: &HashMap<String, Value>, name: &str) -> Result<Option<bool>, String> {
    match args.get(name) {
        Some(Value::Null) | None => Ok(None),
        Some(value) => refact_tool_api::coerce_bool(value)
            .map(Some)
            .ok_or_else(|| format!("argument `{name}` is not a boolean: {value:?}")),
    }
}

fn optional_u64_arg(args: &HashMap<String, Value>, name: &str) -> Result<Option<u64>, String> {
    match args.get(name) {
        Some(Value::Number(value)) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("argument `{name}` is not an unsigned integer: {value:?}")),
        Some(Value::Null) | None => Ok(None),
        Some(value) => Err(format!("argument `{name}` is not an integer: {value:?}")),
    }
}

fn optional_string_array_arg(
    args: &HashMap<String, Value>,
    name: &str,
) -> Result<Option<Vec<String>>, String> {
    match args.get(name) {
        Some(Value::Array(values)) => {
            let mut out = Vec::with_capacity(values.len());
            for value in values {
                match value {
                    Value::String(item) if !item.trim().is_empty() => out.push(item.clone()),
                    Value::String(_) => {
                        return Err(format!("argument `{name}` contains an empty string"));
                    }
                    other => {
                        return Err(format!(
                            "argument `{name}` contains a non-string value: {other:?}"
                        ));
                    }
                }
            }
            if out.is_empty() {
                Err(format!("argument `{name}` must not be empty"))
            } else {
                Ok(Some(out))
            }
        }
        Some(Value::Null) | None => Ok(None),
        Some(value) => Err(format!("argument `{name}` is not an array: {value:?}")),
    }
}

fn validate_action_args(
    prompt: Option<&String>,
    command: Option<&String>,
    command_argv: Option<&Vec<String>>,
) -> Result<(), String> {
    let agent_turn = prompt.is_some();
    let command_count = usize::from(command.is_some()) + usize::from(command_argv.is_some());
    match (agent_turn, command_count) {
        (true, 0) | (false, 1) => Ok(()),
        (false, 0) => Err("one of `prompt`, `command`, or `command_argv` is required".to_string()),
        (true, _) => Err("exactly one action is allowed: prompt XOR command".to_string()),
        (false, _) => Err("exactly one of `command` or `command_argv` is allowed".to_string()),
    }
}

fn validate_delivery(input: &CronCreateInput) -> Result<(), String> {
    if input.prompt.is_some() && !matches!(input.delivery, Delivery::Chat) {
        return Err("non-chat delivery is only supported for command jobs".to_string());
    }
    if input.isolated && !matches!(input.delivery, Delivery::Chat) {
        return Err("isolated jobs only support chat delivery".to_string());
    }
    Ok(())
}

fn runtime_for_project(
    project_root: Option<PathBuf>,
    chat_id: Option<String>,
    mode: Option<String>,
    model: Option<String>,
    now_ms: u64,
    timezone: Tz,
) -> Result<CronCreateRuntime, String> {
    let durable_store = project_root
        .map(|project_root| {
            open_durable_cron_store(project_root).map(|store| Arc::new(store) as Arc<dyn CronStore>)
        })
        .transpose()?;
    Ok(CronCreateRuntime {
        session_store: session_cron_store(),
        durable_store,
        change_notify: crate::scheduler::runner_change_notify(),
        now_ms,
        timezone,
        chat_id,
        mode,
        model,
    })
}

async fn cron_tool_context(
    ccx: Arc<AMutex<AtCommandsContext>>,
) -> (
    crate::app_state::AppState,
    String,
    Option<PathBuf>,
    Option<String>,
    Option<String>,
) {
    let (app, gcx, chat_id) = {
        let locked = ccx.lock().await;
        (
            locked.app.clone(),
            locked.global_context.clone(),
            locked.chat_id.clone(),
        )
    };
    let project_root = get_active_project_path(gcx.clone()).await;
    let session_arc = {
        let sessions = gcx.chat_sessions.read().await;
        sessions.get(&chat_id).cloned()
    };
    let (mode, model) = if let Some(session_arc) = session_arc {
        let session = session_arc.lock().await;
        let mode = session.thread.mode.clone();
        let mode = if mode.is_empty() { None } else { Some(mode) };
        let model = session.thread.model.clone();
        let model = if model.is_empty() { None } else { Some(model) };
        (mode, model)
    } else {
        (None, None)
    };
    (app, chat_id, project_root, mode, model)
}

pub(crate) async fn create_cron_job(
    input: CronCreateInput,
    runtime: CronCreateRuntime,
) -> Result<CronCreateOutcome, String> {
    validate_delivery(&input)?;
    let trigger = parse_create_schedule(&input, runtime.now_ms)?;
    let recurring = if matches!(trigger, Trigger::Once { .. }) {
        false
    } else {
        input.recurring.unwrap_or(true)
    };

    let durable = input
        .durable
        .unwrap_or_else(|| runtime.durable_store.is_some());
    if durable && runtime.durable_store.is_none() {
        return Err("No project root available for durable scheduled jobs".to_string());
    }

    let mut task = Job::new_cron_agent_chat(
        input.cron.clone().unwrap_or_default(),
        input.prompt.clone().unwrap_or_default(),
        input.description.clone(),
        recurring,
        durable,
        runtime.now_ms,
    );
    task.set_trigger(trigger);
    task.delivery = input.delivery.clone();
    task.push = input.push;
    apply_cron_create_action(&mut task, &input, runtime.chat_id, runtime.model)?;
    task.set_mode(runtime.mode);
    validate_next_run(&task, runtime.now_ms, runtime.timezone)?;
    let human = human_schedule_for_trigger(&task.trigger);
    let store = if task.durable {
        runtime.durable_store.as_ref().unwrap().clone()
    } else {
        runtime.session_store.clone()
    };
    store.add(task.clone()).await?;
    runtime.change_notify.notify_waiters();
    let summary = format!("Scheduled {}: {} ({})", task.id, task.description, human);
    Ok(CronCreateOutcome {
        task,
        human_schedule: human,
        summary,
    })
}

fn apply_cron_create_action(
    task: &mut Job,
    input: &CronCreateInput,
    chat_id: Option<String>,
    model: Option<String>,
) -> Result<(), String> {
    if let Some(prompt) = input.prompt.clone() {
        task.action = Action::AgentTurn {
            prompt,
            target: AgentTarget::ExistingChat {
                chat_id: String::new(),
            },
            mode: None,
            model: input.isolated.then_some(model).flatten(),
            tools: None,
        };
        if input.isolated {
            task.set_isolated();
        } else {
            task.set_existing_chat(chat_id);
        }
        return Ok(());
    }
    task.action = Action::Command {
        argv: command_argv_from_input(input)?,
        target: AgentTarget::ExistingChat {
            chat_id: String::new(),
        },
        cwd: input.cwd.clone(),
        env: None,
        timeout_secs: input.timeout_secs,
    };
    if input.isolated {
        task.set_isolated();
    } else {
        task.set_existing_chat(chat_id);
    }
    Ok(())
}

fn command_argv_from_input(input: &CronCreateInput) -> Result<Vec<String>, String> {
    if let Some(argv) = input.command_argv.clone() {
        return Ok(argv);
    }
    let command = input
        .command
        .as_deref()
        .ok_or_else(|| "command action requires `command` or `command_argv`".to_string())?;
    shell_words::split(command).map_err(|error| format!("failed to parse command: {error}"))
}

fn parse_create_schedule(input: &CronCreateInput, now_ms: u64) -> Result<Trigger, String> {
    if let Some(trigger) = input.trigger.clone() {
        if input.cron.is_some() || input.every.is_some() || input.at.is_some() || input.tz.is_some()
        {
            return Err(
                "webhook trigger is mutually exclusive with cron, every, at, and tz".to_string(),
            );
        }
        return Ok(trigger);
    }
    parse_schedule(
        input.cron.as_deref(),
        input.every.as_deref(),
        input.at.as_deref(),
        input.tz.as_deref(),
        now_ms,
    )
    .map_err(|error| {
        if input.every.is_none() && input.at.is_none() {
            format!(
                "Invalid cron expression: {}",
                error.trim_start_matches("Invalid cron expression: ")
            )
        } else {
            format!("Invalid schedule: {error}")
        }
    })
}

pub(crate) fn validate_next_run(task: &Job, now_ms: u64, timezone: Tz) -> Result<(), String> {
    if matches!(
        task.trigger,
        Trigger::Webhook { .. } | Trigger::Manual | Trigger::OnProcessExit { .. }
    ) {
        return Ok(());
    }
    let next = next_run_ms(task, now_ms, timezone).ok_or_else(no_match_in_year_error)?;
    if matches!(task.trigger, Trigger::Cron { .. }) && next.saturating_sub(now_ms) > ONE_YEAR_MS {
        return Err(no_match_in_year_error());
    }
    Ok(())
}

fn no_match_in_year_error() -> String {
    "matches no calendar date in the next year".to_string()
}

pub(crate) fn human_schedule_for_trigger(trigger: &Trigger) -> String {
    match trigger {
        Trigger::Cron {
            expr, ..
        } => scheduler_human_schedule_for_trigger(&Trigger::Cron {
            expr: expr.clone(),
            tz: None,
        }),
        Trigger::Interval {
            every_ms,
        } => format!("every {}", tool_human_duration(*every_ms)),
        Trigger::Once {
            at_ms,
        } => Utc
            .timestamp_millis_opt(*at_ms as i64)
            .single()
            .map(|datetime| format!("once at {}", datetime.to_rfc3339()))
            .unwrap_or_else(|| format!("once at {at_ms}")),
        Trigger::Manual => "manual".to_string(),
        Trigger::Webhook {
            hook_id,
        } => format!("webhook {hook_id}"),
        Trigger::OnProcessExit {
            match_kind,
        } => format!("on process exit {match_kind}"),
    }
}

fn tool_human_duration(ms: u64) -> String {
    for (unit_ms, singular, plural) in [
        (24 * 60 * 60 * 1000, "day", "days"),
        (60 * 60 * 1000, "hour", "hours"),
        (60 * 1000, "minute", "minutes"),
        (1000, "second", "seconds"),
    ] {
        if ms >= unit_ms && ms % unit_ms == 0 {
            let amount = ms / unit_ms;
            let unit = if amount == 1 { singular } else { plural };
            return format!("{amount} {unit}");
        }
    }
    format!("{ms}ms")
}

async fn emit_created_notice(
    app: crate::app_state::AppState,
    chat_id: &str,
    task: &Job,
    summary: &str,
) {
    let session_arc = match crate::chat::get_or_create_session_with_trajectory(
        app.clone(),
        &app.chat.sessions,
        chat_id,
    )
    .await
    {
        Ok(session_arc) => session_arc,
        Err(error) => {
            tracing::warn!(%chat_id, %error, "schedule created notice not delivered");
            return;
        }
    };
    let mut session = session_arc.lock().await;
    session.add_message(event(
        EventSubkind::SystemNotice,
        "scheduler.cron",
        json!({
            "id": task.id,
            "cron": task.cron_expr().unwrap_or_default(),
            "recurring": task.recurring,
            "durable": task.durable,
            "action_kind": task.action_kind(),
            "isolated": task.is_isolated(),
        }),
        summary.to_string(),
    ));
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};
    use serde_json::json;

    use super::*;
    use crate::scheduler::InMemoryCronStore;
    #[cfg(unix)]
    use crate::scheduler::JsonFileCronStore;

    fn fixed_now_ms() -> u64 {
        Utc.with_ymd_and_hms(2026, 3, 1, 0, 0, 0)
            .single()
            .unwrap()
            .timestamp_millis() as u64
    }

    fn args(items: &[(&str, Value)]) -> HashMap<String, Value> {
        items
            .iter()
            .map(|(key, value)| ((*key).to_string(), value.clone()))
            .collect()
    }

    fn input(items: &[(&str, Value)]) -> CronCreateInput {
        input_from_args(&args(items)).unwrap()
    }

    fn default_input() -> CronCreateInput {
        input(&[
            ("cron", json!("*/5 * * * *")),
            ("prompt", json!("Check the build")),
            ("description", json!("Check build")),
        ])
    }

    fn tool_output_text(result: (bool, Vec<ContextEnum>)) -> String {
        match result.1.into_iter().next().unwrap() {
            ContextEnum::ChatMessage(message) => match message.content {
                ChatContent::SimpleText(text) => text,
                _ => panic!("expected simple text"),
            },
            _ => panic!("expected chat message"),
        }
    }

    fn runtime(
        session_store: Arc<dyn CronStore>,
        durable_store: Option<Arc<dyn CronStore>>,
        change_notify: Arc<Notify>,
    ) -> CronCreateRuntime {
        CronCreateRuntime {
            session_store,
            durable_store,
            change_notify,
            now_ms: fixed_now_ms(),
            timezone: chrono_tz::UTC,
            chat_id: Some("chat-1".to_string()),
            mode: Some("agent".to_string()),
            model: Some("model-1".to_string()),
        }
    }

    fn test_task(id: &str) -> Job {
        let mut task = Job::new_cron_agent_chat(
            "*/5 * * * *".to_string(),
            "Check".to_string(),
            "Check".to_string(),
            true,
            false,
            fixed_now_ms(),
        );
        task.id = id.to_string();
        task
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn valid_recurring_creates() {
        let temp = crate::test_paths::tempdir();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![temp.path().to_path_buf()];
        let app = crate::app_state::AppState::from_gcx(gcx).await;
        let ccx = Arc::new(AMutex::new(
            AtCommandsContext::new_from_app(
                app.clone(),
                4096,
                20,
                false,
                vec![],
                "cron-chat".to_string(),
                None,
                "model".to_string(),
                None,
                None,
            )
            .await,
        ));
        let before = session_cron_store().list().await.len();
        let change_notify = crate::scheduler::runner_change_notify();
        let notified = change_notify.notified();
        let output = tool_output_text(
            execute_create(
                ccx,
                &"call".to_string(),
                &args(&[
                    ("cron", json!("*/5 * * * *")),
                    ("prompt", json!("Check the build")),
                    ("description", json!("Check build")),
                    ("durable", json!(false)),
                ]),
            )
            .await
            .unwrap(),
        );
        let output: Value = serde_json::from_str(&output).unwrap();
        let after = session_cron_store().list().await;
        let created = after
            .iter()
            .find(|task| task.id == output["id"].as_str().unwrap())
            .unwrap();

        assert_eq!(after.len(), before + 1);
        assert!(created.id.starts_with("cron_"));
        assert_eq!(output["human_schedule"], json!("every 5 minutes"));
        assert!(created.recurring);
        assert!(!created.durable);
        assert_eq!(created.chat_id(), Some("cron-chat"));
        tokio::time::timeout(std::time::Duration::from_secs(1), notified)
            .await
            .unwrap();
    }

    /// The scheduler reads no other store, and a worktree may go away with its folder.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_worktree_chat_keeps_its_reminders_in_the_project() {
        let project = crate::test_paths::tempdir();
        let worktree = crate::test_paths::tempdir();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![project.path().to_path_buf()];
        let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
        let meta = serde_json::from_value(json!({
            "id": "wt-1", "kind": "chat", "root": worktree.path(), "enforce": true,
            "source_workspace_root": project.path(), "repo_root": project.path(),
        }))
        .unwrap();
        let ccx = Arc::new(AMutex::new(
            AtCommandsContext::new_from_app(
                app,
                4096,
                20,
                false,
                vec![],
                "worktree-chat".to_string(),
                None,
                "model".to_string(),
                None,
                Some(meta),
            )
            .await,
        ));
        let created = execute_create(
            ccx,
            &"call".to_string(),
            &args(&[
                ("cron", json!("0 9 * * *")),
                ("prompt", json!("Check the build")),
                ("description", json!("Check build")),
            ]),
        )
        .await
        .unwrap();
        let output: Value = serde_json::from_str(&tool_output_text(created)).unwrap();
        assert_eq!(output["durable"], json!(true));

        let store = crate::scheduler::active_durable_cron_store(gcx).await;
        let kept = store.unwrap().unwrap().list().await;
        let kept: Vec<_> = kept.into_iter().map(|job| json!(job.id)).collect();
        assert_eq!(kept, [output["id"].clone()]);
        assert!(!worktree.path().join(".refact").exists());
    }

    #[tokio::test]
    async fn webhook_delivery_creates_command_job() {
        let session_store: Arc<dyn CronStore> = Arc::new(InMemoryCronStore::new());
        let outcome = create_cron_job(
            input(&[
                ("cron", json!("*/5 * * * *")),
                ("command", json!("printf hi")),
                ("description", json!("Print frog")),
                (
                    "delivery",
                    json!({"kind": "webhook", "url": "http://127.0.0.1/hook", "token": "secret"}),
                ),
            ]),
            runtime(session_store, None, Arc::new(Notify::new())),
        )
        .await
        .unwrap();

        assert_eq!(outcome.task.action_kind(), "command");
        assert_eq!(
            outcome.task.delivery,
            Delivery::Webhook {
                url: "http://127.0.0.1/hook".to_string(),
                token: Some("secret".to_string()),
            }
        );
        let output = delivery_output(&outcome.task.delivery);
        assert_eq!(output["has_token"], json!(true));
        assert_eq!(output.get("token"), None);
    }

    #[tokio::test]
    async fn webhook_delivery_rejects_prompt_job() {
        let session_store: Arc<dyn CronStore> = Arc::new(InMemoryCronStore::new());
        let err = create_cron_job(
            input(&[
                ("cron", json!("*/5 * * * *")),
                ("prompt", json!("Check")),
                ("description", json!("Check")),
                (
                    "delivery",
                    json!({"kind": "webhook", "url": "http://127.0.0.1/hook"}),
                ),
            ]),
            runtime(session_store, None, Arc::new(Notify::new())),
        )
        .await
        .unwrap_err();

        assert_eq!(err, "non-chat delivery is only supported for command jobs");
    }

    #[tokio::test]
    async fn notifier_delivery_rejects_prompt_job() {
        let session_store: Arc<dyn CronStore> = Arc::new(InMemoryCronStore::new());
        let err = create_cron_job(
            input(&[
                ("cron", json!("*/5 * * * *")),
                ("prompt", json!("Check")),
                ("description", json!("Check")),
                (
                    "delivery",
                    json!({"kind": "notifier", "integration_id": "notifier_telegram"}),
                ),
            ]),
            runtime(session_store, None, Arc::new(Notify::new())),
        )
        .await
        .unwrap_err();

        assert_eq!(err, "non-chat delivery is only supported for command jobs");
    }

    #[test]
    fn prompt_and_command_are_rejected() {
        let err = input_from_args(&args(&[
            ("cron", json!("*/5 * * * *")),
            ("prompt", json!("Check")),
            ("command", json!("printf hi")),
            ("description", json!("Check")),
        ]))
        .unwrap_err();

        assert_eq!(err, "exactly one action is allowed: prompt XOR command");
    }

    #[test]
    fn command_and_command_argv_are_rejected() {
        let err = input_from_args(&args(&[
            ("cron", json!("*/5 * * * *")),
            ("command", json!("printf hi")),
            ("command_argv", json!(["printf", "hi"])),
            ("description", json!("Check")),
        ]))
        .unwrap_err();

        assert_eq!(err, "exactly one of `command` or `command_argv` is allowed");
    }

    #[tokio::test]
    async fn no_match_in_year_rejected() {
        let session_store: Arc<dyn CronStore> = Arc::new(InMemoryCronStore::new());
        let err = create_cron_job(
            input(&[
                ("cron", json!("0 0 29 2 *")),
                ("prompt", json!("Leap check")),
                ("description", json!("Leap check")),
            ]),
            runtime(session_store, None, Arc::new(Notify::new())),
        )
        .await
        .unwrap_err();

        assert_eq!(err, "matches no calendar date in the next year");
    }

    #[tokio::test]
    async fn more_than_fifty_scheduled_jobs_are_accepted() {
        let session_store: Arc<dyn CronStore> = Arc::new(InMemoryCronStore::new());
        for idx in 0..60 {
            session_store
                .add(test_task(&format!("cron_{idx}")))
                .await
                .unwrap();
        }
        let created = create_cron_job(
            default_input(),
            runtime(session_store.clone(), None, Arc::new(Notify::new())),
        )
        .await
        .unwrap();
        assert!(session_store.get(&created.task.id).await.is_some());
        assert_eq!(session_store.list().await.len(), 61);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn durable_writes_to_disk() {
        // No test context opens this store: keep its private runtime state out of the user's cache.
        crate::test_mode::activate();
        let temp = crate::test_paths::tempdir();
        let session_store: Arc<dyn CronStore> = Arc::new(InMemoryCronStore::new());
        let durable_store: Arc<dyn CronStore> =
            Arc::new(JsonFileCronStore::new(temp.path()).unwrap());
        let outcome = create_cron_job(
            input(&[
                ("cron", json!("0 9 * * 1-5")),
                ("prompt", json!("Standup prep")),
                ("description", json!("Standup prep")),
                ("durable", json!(true)),
            ]),
            runtime(
                session_store.clone(),
                Some(durable_store),
                Arc::new(Notify::new()),
            ),
        )
        .await
        .unwrap();

        assert!(outcome.task.durable);
        assert!(session_store.list().await.is_empty());
        let catalog = refact_scheduler_core::automation::AutomationCatalog::open(temp.path())
            .unwrap()
            .read()
            .unwrap();
        assert_eq!(catalog.legacy_jobs, vec![outcome.task.clone()]);
        assert!(refact_scheduler_core::automation::journal_path(temp.path())
            .unwrap()
            .is_file());
        assert_eq!(
            refact_scheduler_core::automation::AutomationJournal::open_observer(temp.path())
                .unwrap()
                .load_legacy_jobs()
                .unwrap(),
            vec![outcome.task.clone()]
        );
        let reloaded = JsonFileCronStore::new(temp.path()).unwrap();
        assert_eq!(reloaded.list().await, vec![outcome.task]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn omitted_durable_defaults_to_project_store() {
        // No test context opens this store: keep its private runtime state out of the user's cache.
        crate::test_mode::activate();
        let temp = crate::test_paths::tempdir();
        let session_store: Arc<dyn CronStore> = Arc::new(InMemoryCronStore::new());
        let durable_store: Arc<dyn CronStore> =
            Arc::new(JsonFileCronStore::new(temp.path()).unwrap());
        let outcome = create_cron_job(
            input(&[
                ("cron", json!("0 10 * * *")),
                ("prompt", json!("Daily check")),
                ("description", json!("Daily check")),
            ]),
            runtime(
                session_store.clone(),
                Some(durable_store),
                Arc::new(Notify::new()),
            ),
        )
        .await
        .unwrap();

        assert!(outcome.task.durable);
        assert!(session_store.list().await.is_empty());
        let reloaded = JsonFileCronStore::new(temp.path()).unwrap();
        assert_eq!(reloaded.list().await, vec![outcome.task]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn explicit_session_only_overrides_project_store_default() {
        // No test context opens this store: keep its private runtime state out of the user's cache.
        crate::test_mode::activate();
        let temp = crate::test_paths::tempdir();
        let session_store: Arc<dyn CronStore> = Arc::new(InMemoryCronStore::new());
        let durable_store: Arc<dyn CronStore> =
            Arc::new(JsonFileCronStore::new(temp.path()).unwrap());
        let outcome = create_cron_job(
            input(&[
                ("cron", json!("0 11 * * *")),
                ("prompt", json!("Session check")),
                ("description", json!("Session check")),
                ("durable", json!(false)),
            ]),
            runtime(
                session_store.clone(),
                Some(durable_store),
                Arc::new(Notify::new()),
            ),
        )
        .await
        .unwrap();

        assert!(!outcome.task.durable);
        assert_eq!(session_store.list().await, vec![outcome.task]);
        assert!(JsonFileCronStore::new(temp.path())
            .unwrap()
            .list()
            .await
            .is_empty());
    }
}
