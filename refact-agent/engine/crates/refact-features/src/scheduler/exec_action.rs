use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio::sync::Mutex as AMutex;

use crate::app_state::AppState;
use crate::call_validation::{ChatContent, ChatMessage};
use crate::chat::internal_roles::{event, EventSubkind};
use crate::chat::session_runtime::{restore_session_if_trajectory_exists, SessionRestore};
use crate::chat::types::ChatSession;
use crate::chat::worktree_lifecycle::check_attachment;
use crate::exec::command_policy::{
    bind_to_worktree, build_exec_request, CommandKind, CommandPolicyInput, ExecSource,
};
use crate::exec::{
    sanitize_short_description, ExecOutputStream, ExecOwnerMeta, ExecReadResult, ExecStatus,
};
use crate::files_correction::get_active_project_path;
use crate::scheduler::types::{CommandSpec, Delivery, Job};
use crate::worktrees::scope::ExecutionScope;
use crate::worktrees::types::WorktreeMeta;

const COMMAND_TRANSCRIPT_MAX_BYTES: usize = 2 * 1024 * 1024;

pub struct CommandRunResult {
    pub status: String,
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<i32>,
}

/// Runs a command in the project.
pub async fn run_command(app: &AppState, job: &Job, cmd: &CommandSpec) -> CommandRunResult {
    run_command_inner(app, job, cmd, None)
        .await
        .unwrap_or_else(not_started)
}

/// Runs a command where its chat works, as a scheduled prompt would.
pub async fn run_chat_command(app: &AppState, job: &Job, cmd: &CommandSpec) -> CommandRunResult {
    let run = async {
        let scope = scope_of_chat(app, job).await?;
        run_command_inner(app, job, cmd, scope.as_ref()).await
    };
    run.await.unwrap_or_else(not_started)
}

fn not_started(reason: String) -> CommandRunResult {
    CommandRunResult {
        status: "error".to_string(),
        stdout: String::new(),
        stderr: reason,
        exit_code: None,
    }
}

/// The chat, loaded if it was not. `None` if there is no such chat any more.
pub(crate) async fn open_chat(
    app: &AppState,
    chat_id: &str,
) -> Result<Option<Arc<AMutex<ChatSession>>>, String> {
    let sessions = &app.chat.sessions;
    match restore_session_if_trajectory_exists(app.clone(), sessions, chat_id).await {
        SessionRestore::Open => Ok(sessions.read().await.get(chat_id).cloned()),
        SessionRestore::NoTrajectory => Ok(None),
        SessionRestore::Refused(error) => Err(format!("chat temporarily unavailable: {error}")),
    }
}

async fn scope_of_chat(app: &AppState, job: &Job) -> Result<Option<ExecutionScope>, String> {
    let Some(chat_id) = job.chat_id() else {
        return Ok(None);
    };
    let Some(session) = open_chat(app, chat_id).await? else {
        return Ok(None);
    };
    let thread = session.lock().await.thread.clone();
    check_attachment(app, &session, chat_id, &thread).await?;
    Ok(ExecutionScope::from_thread(&thread).filter(ExecutionScope::is_enforced))
}

async fn run_command_inner(
    app: &AppState,
    job: &Job,
    cmd: &CommandSpec,
    scope: Option<&ExecutionScope>,
) -> Result<CommandRunResult, String> {
    validate_argv(&cmd.argv)?;
    let (project_root, cwd) = match scope {
        Some(scope) => (
            Some(scope.effective_root().to_path_buf()),
            Some(resolve_cwd_in_worktree(scope, cmd.cwd.as_deref())?),
        ),
        None => {
            let project_root = get_active_project_path(app.gcx.clone()).await;
            let cwd = resolve_cwd(project_root.as_deref(), cmd.cwd.as_deref())?;
            (project_root, cwd)
        }
    };
    let owner = ExecOwnerMeta {
        chat_id: job.chat_id().map(str::to_string),
        tool_call_id: Some(format!("cron:{}", job.id)),
        service_name: None,
        workspace: project_root.clone(),
    };
    let timeout_secs = cmd.timeout_secs;
    let request = build_exec_request(
        app.gcx.clone(),
        CommandPolicyInput {
            source: ExecSource::SchedulerJob,
            command: CommandKind::Argv(&cmd.argv),
            cwd,
            env: command_env(cmd),
        },
    )
    .await
    .map_err(|error| error.message)?
    .request
    .with_owner(owner)
    .with_transcript_limit(COMMAND_TRANSCRIPT_MAX_BYTES)
    .with_short_description(sanitize_short_description(&job.description))
    .with_tty(false);
    let request = bind_to_worktree(request, scope);
    let request = if let Some(seconds) = timeout_secs {
        request.with_timeout(Duration::from_secs(seconds))
    } else {
        request
    };
    let result = app.runtime.exec_registry.spawn(request).await?;
    let process_id = result.snapshot.meta.process_id.clone();
    let completed = app.runtime.exec_registry.wait(&process_id).await?;
    let read = app
        .runtime
        .exec_registry
        .read_complete(&process_id, 0, None)
        .await?;
    let (stdout, mut stderr) = collect_exec_output(&read);
    let exit_code = exec_exit_code(&completed.status);
    let status = if command_status_is_success(&completed.status) {
        "fired"
    } else {
        append_status_summary(&mut stderr, &completed.status, timeout_secs.unwrap_or(0));
        "error"
    };
    Ok(CommandRunResult {
        status: status.to_string(),
        stdout,
        stderr,
        exit_code,
    })
}

pub fn command_output_message(task: &Job, result: &CommandRunResult) -> ChatMessage {
    let mut extra = serde_json::Map::new();
    extra.insert(
        "scheduler_command".to_string(),
        json!({
            "task_id": task.id,
            "status": result.status,
            "exit_code": result.exit_code,
        }),
    );
    ChatMessage {
        role: "plain_text".to_string(),
        content: ChatContent::SimpleText(result.stdout.clone()),
        extra,
        ..Default::default()
    }
}

pub fn command_error_notice_message(task: &Job, result: &CommandRunResult) -> ChatMessage {
    event(
        EventSubkind::SystemNotice,
        "scheduler.cron",
        json!({
            "task_id": task.id,
            "action_kind": "command",
            "status": result.status,
            "exit_code": result.exit_code,
        }),
        command_error_summary(result),
    )
}

pub fn command_error_summary(result: &CommandRunResult) -> String {
    let stderr = result.stderr.trim();
    if stderr.is_empty() {
        return "Scheduled command failed".to_string();
    }
    format!("Scheduled command failed: {}", first_line(stderr))
}

fn validate_argv(argv: &[String]) -> Result<(), String> {
    if argv.is_empty() {
        return Err("command argv is empty".to_string());
    }
    if argv.iter().any(|part| part.trim().is_empty()) {
        return Err("command argv contains an empty argument".to_string());
    }
    Ok(())
}

fn command_env(cmd: &CommandSpec) -> HashMap<String, String> {
    cmd.env
        .clone()
        .unwrap_or_default()
        .into_iter()
        .collect::<HashMap<_, _>>()
}

fn resolve_cwd(project_root: Option<&Path>, cwd: Option<&str>) -> Result<Option<PathBuf>, String> {
    let Some(cwd) = cwd.map(str::trim).filter(|cwd| !cwd.is_empty()) else {
        return Ok(project_root.map(Path::to_path_buf));
    };
    let root =
        project_root.ok_or_else(|| "No active project root available for cwd".to_string())?;
    let candidate = PathBuf::from(cwd);
    let joined = if candidate.is_absolute() {
        candidate
    } else {
        root.join(candidate)
    };
    let normalized_root = normalize_existing_or_lexical(root);
    let normalized_joined = normalize_existing_or_lexical(&joined);
    if !normalized_joined.starts_with(&normalized_root) {
        return Err(outside_project(&normalized_joined));
    }
    if !normalized_joined.is_dir() {
        return Err(format!(
            "cwd is not a folder: {}",
            normalized_joined.display()
        ));
    }
    Ok(Some(normalized_joined))
}

fn outside_project(cwd: &Path) -> String {
    format!("cwd must stay within the active project: {}", cwd.display())
}

/// A folder of the project stands for the same one in the worktree.
fn resolve_cwd_in_worktree(scope: &ExecutionScope, cwd: Option<&str>) -> Result<PathBuf, String> {
    let cwd = cwd.map(str::trim).filter(|cwd| !cwd.is_empty());
    let resolved = scope.resolve_command_folder(cwd)?;
    if resolved.outside_absolute_path {
        return Err(outside_project(&resolved.path));
    }
    Ok(resolved.path)
}

/// The `cwd` that a new command saves. One that does not report to its chat can outlive it, and
/// then nothing else tells that it belongs in the worktree.
pub(crate) fn cwd_to_save(
    worktree: Option<&WorktreeMeta>,
    delivery: &Delivery,
    cwd: Option<String>,
) -> Result<Option<String>, String> {
    let Some(worktree) = worktree.filter(|_| !matches!(delivery, Delivery::Chat)) else {
        return Ok(cwd);
    };
    let scope = ExecutionScope::from_worktree(worktree);
    let folder = resolve_cwd_in_worktree(&scope, cwd.as_deref())?;
    Ok(Some(folder.to_string_lossy().into_owned()))
}

fn normalize_existing_or_lexical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path)
        .map(|path| dunce::simplified(&path).to_path_buf())
        .unwrap_or_else(|_| dunce::simplified(&lexical_normalize(path)).to_path_buf())
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                let last = normalized.components().next_back().map(|component| {
                    (
                        matches!(component, std::path::Component::Normal(_)),
                        matches!(component, std::path::Component::ParentDir),
                    )
                });
                match last {
                    Some((true, _)) => {
                        normalized.pop();
                    }
                    Some((_, true)) | None => normalized.push(".."),
                    Some((false, false)) => {}
                }
            }
            std::path::Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            std::path::Component::RootDir => normalized.push(component.as_os_str()),
            std::path::Component::Normal(part) => normalized.push(part),
        }
    }
    if normalized.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        normalized
    }
}

fn collect_exec_output(read: &ExecReadResult) -> (String, String) {
    let mut stdout = String::new();
    let mut stderr = String::new();
    for chunk in &read.chunks {
        match chunk.stream {
            ExecOutputStream::Stdout | ExecOutputStream::Combined => stdout.push_str(&chunk.text),
            ExecOutputStream::Stderr => stderr.push_str(&chunk.text),
        }
    }
    (stdout, stderr)
}

fn exec_exit_code(status: &ExecStatus) -> Option<i32> {
    match status {
        ExecStatus::Exited {
            exit_code,
        } => *exit_code,
        ExecStatus::Starting
        | ExecStatus::Running
        | ExecStatus::Failed {
            ..
        }
        | ExecStatus::Killed
        | ExecStatus::TimedOut => None,
    }
}

fn command_status_is_success(status: &ExecStatus) -> bool {
    match status {
        ExecStatus::Exited {
            exit_code,
        } => exit_code.unwrap_or_default() == 0,
        ExecStatus::Starting | ExecStatus::Running => true,
        ExecStatus::Failed {
            ..
        }
        | ExecStatus::Killed
        | ExecStatus::TimedOut => false,
    }
}

fn append_status_summary(stderr: &mut String, status: &ExecStatus, timeout_secs: u64) {
    let summary = match status {
        ExecStatus::Exited {
            exit_code,
        } => {
            format!("command exited with code {}", exit_code.unwrap_or_default())
        }
        ExecStatus::Failed {
            message,
        } => format!("command failed: {message}"),
        ExecStatus::Killed => "command was killed".to_string(),
        ExecStatus::TimedOut => format!("command timed out after {timeout_secs} seconds"),
        ExecStatus::Starting | ExecStatus::Running => {
            format!("command ended with status {status:?}")
        }
    };
    if !stderr.is_empty() && !stderr.ends_with('\n') {
        stderr.push('\n');
    }
    stderr.push_str(&summary);
    stderr.push('\n');
}

fn first_line(value: &str) -> &str {
    value
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or(value)
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn resolve_cwd_rejects_parent_escape() {
        let root = PathBuf::from("/tmp/project");

        let error = resolve_cwd(Some(&root), Some("../outside")).unwrap_err();

        assert_eq!(
            error,
            "cwd must stay within the active project: /tmp/outside"
        );
    }
}
