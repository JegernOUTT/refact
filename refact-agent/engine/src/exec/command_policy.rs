use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use crate::exec::{ExecAuditMeta, ExecEnvPolicy, ExecMode, ExecSpawnRequest};
use crate::global_context::GlobalContext;

#[path = "managed_cache_policy.rs"]
mod managed_cache_policy;
pub(crate) use managed_cache_policy::{prepare_managed_cache, ManagedCacheDecision};
pub(crate) use managed_cache_policy::{ensure_managed_task_execution, validate_pending_managed_cache};
#[cfg(test)]
pub(crate) use managed_cache_policy::BEFORE_SPAWN as MANAGED_CACHE_BEFORE_SPAWN;

pub type ChatMode = String;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecSource {
    ShellTool,
    ProcessTool,
    CmdlineIntegration,
    SchedulerJob,
    Verifier,
}

impl ExecSource {
    pub fn audit_source(self) -> &'static str {
        match self {
            Self::ShellTool => "shell_tool",
            Self::ProcessTool => "process_tool",
            Self::CmdlineIntegration => "cmdline_integration",
            Self::SchedulerJob => "scheduler_job",
            Self::Verifier => "verifier",
        }
    }
}

pub struct ExecRequestPolicy {
    pub request: ExecSpawnRequest,
}

#[derive(Debug)]
pub struct ExecPolicyError {
    pub message: String,
}

impl std::fmt::Display for ExecPolicyError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

pub enum CommandKind<'a> {
    Shell(&'a str),
    Argv(&'a [String]),
}

pub struct CommandPolicyInput<'a> {
    pub source: ExecSource,
    pub command: CommandKind<'a>,
    pub cwd: Option<PathBuf>,
    pub env: HashMap<String, String>,
}

pub(crate) async fn build_verifier_exec_request(
    gcx: Arc<GlobalContext>,
    input: CommandPolicyInput<'_>,
    candidate: &crate::tools::command_checkout::ValidatedCommandCheckout,
) -> Result<ExecRequestPolicy, ExecPolicyError> {
    if input.source != ExecSource::Verifier
        || input
            .cwd
            .as_deref()
            .is_none_or(|cwd| !cwd.starts_with(candidate.root()))
    {
        return Err(policy_input_error("invalid verifier candidate command"));
    }
    build_exec_request(gcx, input).await
}

pub async fn build_exec_request(
    gcx: Arc<GlobalContext>,
    input: CommandPolicyInput<'_>,
) -> Result<ExecRequestPolicy, ExecPolicyError> {
    let command = match input.command {
        CommandKind::Shell(command) => {
            if command.trim().is_empty() {
                return Err(policy_input_error("Command is empty"));
            }
            ExecSpawnRequest::new(ExecMode::Foreground, command)
        }
        CommandKind::Argv(argv) => {
            if argv.first().is_none_or(|program| program.trim().is_empty()) {
                return Err(policy_input_error("Command argv is empty"));
            }
            ExecSpawnRequest::argv(ExecMode::Foreground, argv.to_vec())
        }
    };
    let request = command
        .with_env_map(input.env)
        .with_env_policy(ExecEnvPolicy::Scrubbed {
            passthrough: gcx.terminal_security_config.env_passthrough.clone(),
        })
        .with_audit(ExecAuditMeta {
            source: input.source.audit_source().to_string(),
            justification: None,
        });
    let request = if let Some(cwd) = input.cwd {
        request.with_cwd(cwd)
    } else {
        request
    };
    Ok(ExecRequestPolicy {
        request,
    })
}

/// Ends a command with the worktree in which it runs, if somebody else created that one: they may
/// remove it at any time, and the command would create it again.
pub fn bind_to_worktree(
    request: ExecSpawnRequest,
    scope: Option<&crate::worktrees::scope::ExecutionScope>,
) -> ExecSpawnRequest {
    let root = scope
        .filter(|scope| scope.worktree().is_adopted())
        .map(|scope| scope.checkout_root())
        .filter(|root| {
            request
                .cwd
                .as_ref()
                .is_some_and(|cwd| cwd.starts_with(root))
        });
    match root {
        Some(root) => request.bound_to(root),
        None => request,
    }
}

fn policy_input_error(message: &str) -> ExecPolicyError {
    ExecPolicyError {
        message: message.to_string(),
    }
}

pub async fn chat_mode_for_exec(gcx: Arc<GlobalContext>, chat_id: &str) -> Option<ChatMode> {
    let session = {
        let sessions = gcx.chat_sessions.read().await;
        sessions.get(chat_id).cloned()
    }?;
    let mode = session.lock().await.thread.mode.clone();
    if mode.is_empty() {
        None
    } else {
        Some(mode)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn policy_sets_scrubbed_environment_and_each_audit_source() {
        let mut gcx = crate::global_context::tests::make_test_gcx().await;
        Arc::get_mut(&mut gcx)
            .unwrap()
            .terminal_security_config
            .env_passthrough = vec!["HTTP_PROXY".to_string()];
        let sources = [
            (ExecSource::ShellTool, "shell_tool"),
            (ExecSource::ProcessTool, "process_tool"),
            (ExecSource::CmdlineIntegration, "cmdline_integration"),
            (ExecSource::SchedulerJob, "scheduler_job"),
            (ExecSource::Verifier, "verifier"),
        ];

        for (source, expected) in sources {
            let argv = vec!["printf".to_string(), "ok".to_string()];
            let request = build_exec_request(
                gcx.clone(),
                CommandPolicyInput {
                    source,
                    command: CommandKind::Argv(&argv),
                    cwd: None,
                    env: HashMap::new(),
                },
            )
            .await
            .unwrap();

            assert_eq!(
                request.request.env_policy,
                ExecEnvPolicy::Scrubbed {
                    passthrough: vec!["HTTP_PROXY".to_string()]
                }
            );
            assert_eq!(request.request.audit.as_ref().unwrap().source, expected);
        }
        let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
        let ccx = Arc::new(tokio::sync::Mutex::new(
            crate::at_commands::at_commands::AtCommandsContext::new_from_app(
                app,
                4096,
                1,
                false,
                vec![],
                "unmanaged".into(),
                None,
                "model".into(),
                None,
                None,
            )
            .await,
        ));
        let mut unmanaged = ExecSpawnRequest::foreground("printf ok");
        let original = format!("{unmanaged:?}");
        assert!(prepare_managed_cache(&ccx, None, &mut unmanaged)
            .await
            .unwrap()
            .is_none());
        assert_eq!(format!("{unmanaged:?}"), original);
    }
}
