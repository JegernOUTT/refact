//! The `python` tool as core sees it: its catalog entry (name, description, input schema), how
//! chat execution classifies its calls, the per-call context chat execution passes to it, and
//! the prompt-time view of the tools a script may call. Running a call is the Python tool
//! runtime's job (`refact-python-tool`), reached through [`crate::wiring::python`].
use std::{collections::HashMap, sync::Arc};

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::Mutex as AMutex;

use crate::{
    app_state::AppState,
    at_commands::at_commands::AtCommandsContext,
    call_validation::ContextEnum,
    tools::tools_description::{Tool, ToolDesc},
};

#[derive(Default)]
pub struct ToolPython {
    pub description: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RecoveryAction {
    HardRestart,
}

impl RecoveryAction {
    pub fn from_args(args: &HashMap<String, Value>) -> Option<Self> {
        match args.get("action").and_then(Value::as_str) {
            Some("hard_restart") => Some(Self::HardRestart),
            _ => None,
        }
    }
}

pub fn is_recovery_call(call: &crate::call_validation::ChatToolCall) -> bool {
    call.function.name == "python" && has_recovery_action(call)
}

pub fn has_recovery_action(call: &crate::call_validation::ChatToolCall) -> bool {
    call.function
        .parse_args()
        .ok()
        .and_then(|args| RecoveryAction::from_args(&args))
        .is_some()
}

#[derive(Clone)]
pub struct Invocation {
    pub app: AppState,
    pub catalog: Arc<refact_runtime_api::ToolCatalogSnapshot>,
    pub pool: Option<refact_runtime_api::TurnToolPool>,
    pub mode: String,
    /// The model the turn's catalog and pool are for, which the calls a script makes run with.
    pub model: Option<String>,
    pub foreground: bool,
    pub goal_execution: Option<Arc<crate::chat::goal_execution::GoalExecution>>,
}
tokio::task_local! {
    pub static INVOCATION: Invocation;
    pub static DETACH: tokio_util::sync::CancellationToken;
}

#[async_trait]
impl Tool for ToolPython {
    /// Runs the call in the installed Python tool runtime; without one the call fails with
    /// [`crate::wiring::python::PYTHON_TOOL_NOT_INSTALLED`].
    async fn tool_execute(
        &mut self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        id: &String,
        args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        match crate::wiring::python::hooks() {
            Some(runtime) => runtime.execute(self, ccx, id, args).await,
            None => Err(crate::wiring::python::PYTHON_TOOL_NOT_INSTALLED.into()),
        }
    }

    fn tool_description(&self) -> ToolDesc {
        ToolDesc {
            name: "python".into(),
            display_name: "Python".into(),
            description: if self.description.is_empty() {
                crate::python_tool::catalog_binding::INTRO.into()
            } else {
                self.description.clone()
            },
            allow_parallel: true,
            experimental: false,
            source: refact_tool_api::ToolSource {
                source_type: refact_tool_api::ToolSourceType::Builtin,
                config_path: String::new(),
            },
            input_schema: json!({"type":"object","additionalProperties":false,"properties":{"action":{"type":"string","enum":["hard_restart"],"description":"Use without code, description, restart, or run_in_background. Replaces the current chat worker and clears variables. Artifacts are kept."},"code":{"type":"string","minLength":1,"description":"Required unless action is set. Python 3 (Monty subset). Top-level await allowed. The last expression's value is returned."},"description":{"type":"string","description":"What this script does, in one short sentence. The user sees it as the title of the run."},"restart":{"type":"boolean","default":false,"description":"Discard this chat's Python variables first. Files are kept."},"run_in_background":{"type":"boolean","default":false,"description":"Return a job receipt now; the result arrives later in this chat."}}}),
            output_schema: None,
            annotations: None,
        }
    }
}

/// The committed rules of the chat's mode in its scope, resolved without waiting. `None` when the
/// mode or the chat's scope is unavailable: callers fail closed.
pub async fn mode_confirm_rules(
    app: &AppState,
    thread: &refact_chat_api::ThreadParams,
    mode: &str,
    model: Option<&str>,
) -> Option<Vec<crate::yaml_configs::customization_types::ToolConfirmRule>> {
    use crate::yaml_configs::mode_scope::{chat_mode_scope, committed_mode_config};
    let scope = chat_mode_scope(&app.gcx, thread)?;
    committed_mode_config(&app.gcx, &scope, mode, model)
        .await
        .map(|config| config.tool_confirm.rules)
}

pub async fn script_mode_confirm_rules(
    app: &AppState,
    thread: &refact_chat_api::ThreadParams,
) -> Option<Vec<crate::yaml_configs::customization_types::ToolConfirmRule>> {
    mode_confirm_rules(
        app,
        thread,
        &thread.mode,
        (!thread.model.is_empty()).then_some(thread.model.as_str()),
    )
    .await
}

/// The chat's thread for prompt text, read without waiting: a chat whose lock is busy gets its
/// mode's defaults. Turn preparation passes its own thread instead.
pub async fn prompt_thread(
    app: &AppState,
    chat_id: &str,
    mode: &str,
) -> refact_chat_api::ThreadParams {
    let live = match app.chat.sessions.committed_session(chat_id) {
        Some(session) => {
            let thread = session
                .try_lock()
                .ok()
                .map(|session| session.thread.clone());
            thread
        }
        None => None,
    };
    if let Some(mut thread) = live {
        thread.mode = mode.into();
        return thread;
    }
    let mut thread = refact_chat_api::ThreadParams {
        id: chat_id.into(),
        mode: mode.into(),
        ..Default::default()
    };
    crate::chat::trajectories::apply_mode_defaults_to_thread(
        app.gcx.clone(),
        &mut thread,
        false,
        false,
    )
    .await;
    thread
}

pub async fn prompt_tool_names(
    app: &AppState,
    names: &std::collections::HashSet<String>,
    thread: &refact_chat_api::ThreadParams,
) -> std::collections::HashSet<String> {
    prompt_tool_names_in_scope(app, names, thread, None).await
}

pub async fn prompt_tool_names_in_scope(
    app: &AppState,
    names: &std::collections::HashSet<String>,
    thread: &refact_chat_api::ThreadParams,
    scope: Option<&crate::yaml_configs::mode_scope::ModeScope>,
) -> std::collections::HashSet<String> {
    let rules = match scope {
        Some(scope) => {
            let model = (!thread.model.is_empty()).then_some(thread.model.as_str());
            crate::yaml_configs::mode_scope::committed_mode_config(
                &app.gcx,
                scope,
                &thread.mode,
                model,
            )
            .await
            .map(|config| config.tool_confirm.rules)
        }
        None => script_mode_confirm_rules(app, thread).await,
    };
    let Some(rules) = rules else {
        return Default::default();
    };
    names
        .iter()
        .filter(|name| {
            crate::yaml_configs::customization_registry::match_tool_confirm_action(&rules, name)
                .as_deref()
                != Some("deny")
        })
        .cloned()
        .collect()
}

#[cfg(any(test, feature = "test-support"))]
pub mod tests;
