use std::{
    collections::HashMap,
    sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}},
    time::Duration,
};
use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::Mutex as AMutex;
use refact_chat_api::{PythonCallRecord, PythonRunUpdate, PythonRunSnapshot, PythonRunLiveStatus};
use refact_python_kernel::{client::ClientEvent, protocol::*};
use crate::{
    app_state::AppState,
    at_commands::at_commands::AtCommandsContext,
    call_validation::{ChatMessage, ChatContent, ContextEnum},
    python_tool::{CallSink, NestedDispatcher, NestedDispatchConfig, workspace::PythonWorkspace},
    tools::tools_description::{Tool, ToolDesc},
};

#[derive(Default)]
pub struct ToolPython {
    pub description: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RecoveryAction {
    HardRestart,
    RecoverWorkspace,
}

impl RecoveryAction {
    fn from_args(args: &HashMap<String, Value>) -> Option<Self> {
        match args.get("action").and_then(Value::as_str) {
            Some("hard_restart") => Some(Self::HardRestart),
            Some("recover_workspace") => Some(Self::RecoverWorkspace),
            _ => None,
        }
    }
}

pub(crate) fn is_recovery_call(call: &crate::call_validation::ChatToolCall) -> bool {
    call.function.name == "python" && has_recovery_action(call)
}

pub(crate) fn has_recovery_action(call: &crate::call_validation::ChatToolCall) -> bool {
    call.function.parse_args().ok().and_then(|args| RecoveryAction::from_args(&args)).is_some()
}

async fn restore_python_privacy(
    app: &AppState,
    chat: &str,
    workspace: &PythonWorkspace,
    derived: &crate::privacy::records::DerivedPrivacyZones,
) -> Result<Option<std::path::PathBuf>, String> {
    crate::python_tool::run_output::restore_ledger(workspace.dir(), &app.gcx, derived)
        .await
        .map_err(|reason| format!("Cannot restore Python privacy ledger: {reason}"))?;
    let parent = crate::python_tool::workspace::parent_artifacts_dir(app, chat).await;
    if let Some(parent) = &parent {
        crate::python_tool::run_output::import_parent_ledger(parent, &app.gcx, derived)
            .await
            .map_err(|reason| format!("Cannot verify parent Python artifacts: {reason}"))?;
    }
    Ok(parent)
}

async fn recover_python(
    app: &AppState,
    chat: &str,
    id: &str,
    action: RecoveryAction,
    root: std::path::PathBuf,
    derived: &crate::privacy::records::DerivedPrivacyZones,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(), String> {
    if engine_shutting_down(app) || cancel.is_cancelled() {
        return Err("Python recovery cancelled before restart".into());
    }
    let (ticket, active_call) = app.python_tool.registry.reserve_recovery(chat, id);
    if let Some(active_call) = active_call {
        let _ = app.python_tool.stop_run(chat, &active_call);
    }
    #[cfg(test)]
    crate::python_tool::workspace::pause_point(&root, "recovery_after_stop").await;
    let mut lease = tokio::select! {
        biased;
        _ = app.gcx.shutdown.cancelled() => return Err("Python recovery cancelled during shutdown".into()),
        _ = cancel.cancelled() => return Err("Python recovery cancelled while queued".into()),
        result = tokio::time::timeout(Duration::from_secs(10), ticket.acquire()) => {
            result.map_err(|_| "Python run did not stop in time; recovery did not run")?
                .map_err(|error| error.to_string())?
        }
    };
    let workspace = PythonWorkspace::for_chat(app, chat).await?;
    let mut changes = app.python_tool.registry.workspace_changes().0.subscribe();
    let drained = tokio::time::timeout(Duration::from_secs(10), async {
        while workspace.has_active_run_output() {
            match changes.recv().await {
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => (),
                Err(_) => return Err("Python output publication closed"),
            }
        }
        Ok(())
    });
    tokio::select! {
        biased;
        _ = app.gcx.shutdown.cancelled() => return Err("Python recovery cancelled during shutdown".into()),
        _ = cancel.cancelled() => return Err("Python recovery cancelled before restart".into()),
        result = drained => result.map_err(|_| "Python output publication is still active; recovery did not run")??,
    }
    workspace.ensure_dirs().await?;
    if action == RecoveryAction::RecoverWorkspace {
        crate::python_tool::run_output::repair_ledger(workspace.dir(), workspace.signing_key_path())
            .await?;
    }
    lease.stop_worker_for_recovery().await?;
    lease.ensure_ready_at(app, true, root).await?;
    lease.remember_reset_reason(Some("hard restart requested".into()));
    lease.remember_restored(false);
    restore_python_privacy(app, chat, &workspace, derived).await.map_err(|reason| {
        format!("Python worker restarted, but script execution remains blocked: {reason}")
    })?;
    Ok(())
}
#[derive(Clone)]
pub(crate) struct Invocation {
    pub app: AppState,
    pub catalog: Arc<refact_runtime_api::ToolCatalogSnapshot>,
    pub pool: Option<refact_runtime_api::TurnToolPool>,
    pub mode: String,
    pub foreground: bool,
}
tokio::task_local! {
    pub(crate) static INVOCATION: Invocation;
    pub(crate) static DETACH: tokio_util::sync::CancellationToken;
}

struct Progress {
    app: AppState,
    chat: String,
    call: String,
    run: String,
    calls: Mutex<Vec<PythonCallRecord>>,
    changed_files: Mutex<indexmap::IndexSet<refact_chat_api::PythonChangedFile>>,
    updates: tokio::sync::mpsc::UnboundedSender<PythonRunUpdate>,
}
impl Progress {
    async fn update(&self, update: PythonRunUpdate) {
        if let Some(session) = self.app.chat.sessions.read().await.get(&self.chat).cloned() {
            let mut session = session.lock().await;
            if let Some(snapshot) = session
                .runtime
                .python_runs
                .iter_mut()
                .find(|r| r.run_id == self.run)
            {
                match &update {
                    PythonRunUpdate::CallStarted {
                        record,
                    }
                    | PythonRunUpdate::CallFinished {
                        record,
                    } => {
                        if let Some(old) = snapshot.calls.iter_mut().find(|c| c.seq == record.seq) {
                            *old = record.clone();
                        } else {
                            snapshot.calls.push(record.clone());
                            if snapshot.calls.len() > 200 {
                                snapshot.calls.remove(0);
                            }
                        }
                    }
                    PythonRunUpdate::Stdout {
                        text,
                    } => {
                        snapshot.stdout_tail.push_str(text);
                        let offset = snapshot
                            .stdout_tail
                            .char_indices()
                            .map(|(i, _)| i)
                            .find(|i| snapshot.stdout_tail.len() - i <= 4096)
                            .unwrap_or(0);
                        snapshot.stdout_tail.drain(..offset);
                    }
                    PythonRunUpdate::Detached {} => {
                        snapshot.status = PythonRunLiveStatus::Background
                    }
                    PythonRunUpdate::Display {
                        display,
                    } => snapshot.displays.push(display.clone()),
                    _ => {}
                }
            }
            session.emit(crate::chat::types::ChatEvent::PythonRunUpdate {
                tool_call_id: self.call.clone(),
                run_id: self.run.clone(),
                update,
            });
        }
    }
}
impl CallSink for Progress {
    fn call_started(&self, record: &PythonCallRecord) {
        let mut calls = self.calls.lock().unwrap();
        calls.push(record.clone());
        if calls.len() > 200 {
            calls.remove(0);
        }
        drop(calls);
        self.send(PythonRunUpdate::CallStarted {
            record: record.clone(),
        });
    }
    fn note_changed_files(&self, files: &[refact_chat_api::PythonChangedFile]) {
        if files.is_empty() {
            return;
        }
        let mut changed_files = self.changed_files.lock().unwrap();
        for file in files {
            if changed_files.len() == crate::python_tool::envelope::CHANGED_FILES_PER_RUN {
                break;
            }
            changed_files.insert(file.clone());
        }
    }
    fn call_finished(&self, record: &PythonCallRecord) {
        let mut calls = self.calls.lock().unwrap();
        if let Some(old) = calls.iter_mut().find(|call| call.seq == record.seq) {
            *old = record.clone();
        }
        drop(calls);
        self.send(PythonRunUpdate::CallFinished {
            record: record.clone(),
        });
    }
}
impl Progress {
    fn send(&self, update: PythonRunUpdate) {
        let _ = self.updates.send(update);
    }
}
struct RunCleanup {
    app: AppState,
    chat: String,
    call: String,
    run: String,
}
impl Drop for RunCleanup {
    fn drop(&mut self) {
        self.app
            .python_tool
            .detached
            .lock()
            .unwrap()
            .remove(&(self.chat.clone(), self.call.clone()));
        if let Ok(sessions) = self.app.chat.sessions.try_read() {
            if let Some(session) = sessions.get(&self.chat) {
                if let Ok(mut session) = session.try_lock() {
                    session.runtime.python_runs.retain(|r| r.run_id != self.run);
                    return;
                }
            }
        }
        let app = self.app.clone();
        let chat = self.chat.clone();
        let run = self.run.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if let Some(session) = app.chat.sessions.read().await.get(&chat).cloned() {
                    session
                        .lock()
                        .await
                        .runtime
                        .python_runs
                        .retain(|r| r.run_id != run);
                }
            });
        }
    }
}
#[async_trait]
impl Tool for ToolPython {
    async fn tool_execute(
        &mut self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        id: &String,
        args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        if let Ok(invocation) = INVOCATION.try_with(Clone::clone) {
            ccx.lock().await.app = invocation.app;
        }
        let reserved_ticket = {
            let context = ccx.lock().await;
            let ticket = context
                .app
                .python_tool
                .tickets
                .lock()
                .unwrap()
                .remove(&(context.chat_id.clone(), id.clone()));
            ticket
        };
        refact_tool_api::schema_validate::validate(
            &self.tool_description().input_schema,
            &json!(args),
        )
        .map_err(|e| format!("Invalid Python arguments: {e:?}"))?;
        let recovery = RecoveryAction::from_args(args);
        if recovery.is_some() && args.len() != 1 {
            return Err("Python recovery accepts only the action argument".into());
        }
        let (mut app, chat, scope, model, execution_cancellation) = {
            let c = ccx.lock().await;
            (
                c.app.clone(),
                c.chat_id.clone(),
                c.execution_scope.clone(),
                c.current_model.clone(),
                c.execution_cancellation.clone(),
            )
        };
        if let Ok(invocation) = INVOCATION.try_with(Clone::clone) {
            app = invocation.app;
            ccx.lock().await.app = app.clone();
        }
        let (root, workspace_folders) = match scope.as_ref() {
            Some(scope) => {
                scope.ensure_active_root()?;
                (
                    scope.effective_root().to_path_buf(),
                    scope.effective_project_dirs(),
                )
            }
            None => (
                crate::files_correction::get_active_project_path(app.gcx.clone())
                    .await
                    .ok_or("Python requires an active project")?,
                crate::files_correction::get_project_dirs(app.gcx.clone()).await,
            ),
        };
        let settings = crate::runtime_settings::coordination_for_project(&root).await?;
        if !settings.python_tool_enabled {
            return Err(
                "Python tool is disabled for this project (python_tool_enabled=false)".into(),
            );
        }
        if let Some(action) = recovery {
            let derived = ccx.lock().await.derived_privacy_zones.clone();
            recover_python(&app, &chat, id, action, root, &derived, &execution_cancellation).await?;
            let text = match action {
                RecoveryAction::HardRestart => "Python worker restarted. Variables were cleared; artifacts and privacy records were kept.",
                RecoveryAction::RecoverWorkspace => "Python workspace privacy ledger verified and worker restarted. Variables were cleared; artifacts were kept.",
            };
            return Ok((false, vec![ContextEnum::ChatMessage(ChatMessage {
                role: "tool".into(),
                tool_call_id: id.clone(),
                tool_failed: Some(false),
                content: ChatContent::SimpleText(text.into()),
                ..Default::default()
            })]));
        }
        let run = format!("{:08x}", rand::random::<u32>());
        let guard = app.python_tool.register_run_with_token(&chat, id, &run, execution_cancellation.child_token());
        let cancel = guard.cancellation_token();
        let detached_event = DETACH.try_with(Clone::clone).unwrap_or_default();
        let ticket =
            reserved_ticket.unwrap_or_else(|| app.python_tool.registry.reserve_turn(&chat, id));
        let mut lease = tokio::select! {
            biased;
            _ = app.gcx.shutdown.cancelled() => return Err("Python turn cancelled while queued".into()),
            _ = app.runtime.tool_jobs.scopes.shutdown_requested() => return Err("Python turn cancelled while queued".into()),
            _ = cancel.cancelled() => return Err("Python turn cancelled while queued".into()),
            result = ticket.acquire() => result.map_err(|e| e.to_string())?,
        };
        if lease.recovery_waiting() {
            return Err("Python turn cancelled for workspace recovery".into());
        }
        let workspace = PythonWorkspace::for_chat(&app, &chat).await?;
        workspace.ensure_dirs().await?;
        let derived = ccx.lock().await.derived_privacy_zones.clone();
        let parent_artifacts = restore_python_privacy(&app, &chat, &workspace, &derived).await?;
        let permit = app
            .python_tool
            .registry
            .run_publication_permit()
            .ok_or("Python run storage is busy; try again after current runs publish")?;
        let mut start = lease
            .ensure_ready_at(
                &app,
                args.get("restart") == Some(&Value::Bool(true)),
                root.clone(),
            )
            .await?;
        if args.get("restart") == Some(&Value::Bool(true)) {
            start.reset_reason = Some("requested restart".into());
        }
        let run_dir = workspace.run_dir(&run);
        let active_path = crate::python_tool::workspace::ActiveRunPath::new(run_dir.clone());
        tokio::fs::create_dir_all(&run_dir)
            .await
            .map_err(|e| e.to_string())?;
        let privacy_marker = run_dir.join(crate::python_tool::workspace::RUN_PRIVACY_PENDING);
        crate::python_tool::workspace::atomic_write(&privacy_marker, b"pending\n").await?;
        let started = crate::agents::approval::now_ms();
        let requested_background = args.get("run_in_background") == Some(&Value::Bool(true));
        let foreground_only = INVOCATION.try_with(|i| i.foreground).unwrap_or(false);
        let background = requested_background && !foreground_only;
        let code = args["code"].as_str().unwrap().to_owned();
        let labels = crate::python_tool::render::run_labels(
            args.get("description").and_then(Value::as_str),
            &code,
        );
        let mut failed_run = crate::python_tool::workspace::FailedRunGuard::new(
            run_dir.clone(),
            run.clone(),
            started,
            background,
        )
        .with_labels(labels.clone());
        crate::python_tool::workspace::write_running_run_json(
            &run_dir, &run, started, background, &labels,
        )
        .await?;
        tokio::fs::write(run_dir.join("code.py"), &code)
            .await
            .map_err(|e| e.to_string())?;
        let invocation = INVOCATION.try_with(Clone::clone).ok();
        let session = app.chat.sessions.read().await.get(&chat).cloned();
        let (mut thread, allowed_tools) = if let Some(session) = session {
            let session = session.lock().await;
            (
                session.thread.clone(),
                session.active_command.allowed_tools.clone(),
            )
        } else {
            (refact_chat_api::ThreadParams::default(), Vec::new())
        };
        if let Some(invocation) = &invocation {
            thread.mode = invocation.mode.clone();
        }
        thread.model = model.clone();
        let mode = thread.mode.clone();
        let tool_catalog = match &invocation {
            Some(i) => i.catalog.clone(),
            None => {
                app.tool_registry
                    .acquire_tool_catalog(&mode, Some(&model), None)
                    .await
            }
        };
        let llm_enabled = settings.python_max_llm_calls > 0;
        let restricted_child = !allowed_tools.is_empty()
            || ccx
                .lock()
                .await
                .child_tool_ceiling
                .as_ref()
                .is_some_and(|ceiling| !matches!(ceiling, crate::subchat::ToolsPolicy::All))
            || crate::tools::tools_list::python_engine_hidden(&app, &chat).await;
        let mut options =
            crate::python_tool::catalog_binding::BindOptions::for_run(app.gcx.clone(), &settings)
                .await;
        options.engine &= !restricted_child;
        let catalog = Arc::new(crate::python_tool::catalog_binding::catalog_with_options(
            &tool_catalog.index.tools,
            tool_catalog.index.mcp_lazy_mode,
            options,
        ));
        let engine_state = options
            .engine
            .then(|| Arc::new(crate::python_tool::engine_fns::EngineRunState::new()));
        let llm_budget = llm_enabled.then(|| {
            Arc::new(crate::python_tool::llm::LlmBudget::new(
                settings.python_max_llm_calls,
                settings.python_max_llm_tokens,
            ))
        });
        let run_privacy = Arc::new(Mutex::new(crate::python_tool::llm::RunPrivacy::default()));
        let write_policy = script_writes(&app, &ccx, &tool_catalog, &allowed_tools, &thread).await;
        let read_only = script_read_only(&write_policy);
        let (mut deny_write, mut deny_read) = protected_paths(&app, &root, &workspace).await;
        let (_privacy_watch, write_privacy, write_revocation) = if read_only {
            crate::privacy::load_privacy_if_needed(app.gcx.clone()).await;
            (None, None, None)
        } else {
            match crate::privacy::watch_python_write_privacy(&app.gcx).await {
                Ok(watcher) => {
                    let (policy, revocation) = crate::privacy::python_write_privacy(
                        &app.gcx, &run_dir, lease.client().kill_handle(),
                    );
                    (Some(watcher), policy, revocation)
                }
                Err(error) => {
                    tracing::warn!(%error, "Direct Python writes disabled: cannot watch privacy policy");
                    (None, None, None)
                }
            }
        };
        let filename_policy = python_filename_policy(&app.gcx)?;
        let filename_filter =
            python_filename_filter(&app.gcx, &filename_policy, &model, scope.as_ref());
        let grep_filter = filename_filter
            .as_ref()
            .map(refact_python_kernel::hostfs::FilenameFilter::new)
            .transpose()
            .map_err(|error| format!("filename privacy policy failed to compile: {error}"))?
            .map(Arc::new);
        configure_script_writes(
            &mut deny_write,
            write_policy,
            ScriptWriteScope {
                workspace_folders: workspace_folders.clone(),
                worktree: scope.as_ref().map(|scope| scope.worktree().clone()),
                privacy: write_privacy,
                privacy_revocation: write_revocation
                    .as_ref()
                    .map(|capability| capability.path().to_path_buf()),
            },
        );
        if let Some(capability) = &write_revocation {
            deny_read.files.push(capability.path().to_path_buf());
        }
        deny_read.allow_prefixes = vec![workspace.dir().to_path_buf()];
        deny_read
            .allow_prefixes
            .extend(parent_artifacts.iter().cloned());

        if let Some(session) = app.chat.sessions.read().await.get(&chat).cloned() {
            session
                .lock()
                .await
                .runtime
                .python_runs
                .push(PythonRunSnapshot {
                    tool_call_id: id.clone(),
                    run_id: run.clone(),
                    status: PythonRunLiveStatus::Running,
                    started_at_ms: started,
                    calls: vec![],
                    stdout_tail: String::new(),
                    displays: vec![],
                });
        }
        let _cleanup = RunCleanup {
            app: app.clone(),
            chat: chat.clone(),
            call: id.clone(),
            run: run.clone(),
        };
        let (updates, mut updates_rx) = tokio::sync::mpsc::unbounded_channel();
        let progress = Arc::new(Progress {
            app: app.clone(),
            chat: chat.clone(),
            call: id.clone(),
            run: run.clone(),
            calls: Mutex::new(vec![]),
            changed_files: Mutex::new(indexmap::IndexSet::new()),
            updates,
        });
        progress
            .update(PythonRunUpdate::Started {
                background,
            })
            .await;
        let dispatcher = Arc::new(NestedDispatcher::new(NestedDispatchConfig {
            app: app.clone(),
            ccx: ccx.clone(),
            chat_id: chat.clone(),
            outer_tool_call_id: id.clone(),
            run_id: run.clone(),
            catalog: catalog.clone(),
            thread,
            mode_id: mode,
            model_id: Some(model),
            allowed_tools,
            tool_catalog: Some(tool_catalog),
            turn_tool_pool: invocation.and_then(|i| i.pool),
            max_nested_calls: settings.python_max_nested_calls,
            max_parallel_calls: settings.python_max_parallel_calls,
            max_nested_result_bytes: settings.python_max_nested_result_bytes,
            run_dir: run_dir.clone(),
            cancel: cancel.clone(),
            sink: progress.clone(),
            llm: llm_budget.clone(),
            run_privacy: run_privacy.clone(),
            engine: engine_state.clone(),
            project_root: root.clone(),
            workspace_folders,
            deny_read: deny_read.clone(),
            workspace_dir: workspace.dir().to_path_buf(),
        }));
        let mut globals: Vec<GlobalBinding> = catalog
            .functions
            .iter()
            .chain(&catalog.helpers)
            .map(|f| GlobalBinding {
                name: f.py_name.clone(),
                kind: if f.py_name == refact_python_catalog::LLM_HELPER && f.is_async {
                    GlobalKind::AsyncFnPositional(
                        refact_python_catalog::LLM_POSITIONAL
                            .iter()
                            .map(|name| name.to_string())
                            .collect(),
                    )
                } else if f.py_name == refact_python_catalog::GIT_HELPER
                    && f.tool_name == refact_python_catalog::GIT_HELPER
                {
                    GlobalKind::AsyncFnPositional(
                        refact_python_catalog::GIT_POSITIONAL
                            .iter()
                            .map(|name| name.to_string())
                            .collect(),
                    )
                } else if f.py_name == refact_python_catalog::RUN_HELPER
                    && f.tool_name == refact_python_catalog::RUN_HELPER
                {
                    GlobalKind::AsyncFnPositional(
                        refact_python_catalog::RUN_POSITIONAL
                            .iter()
                            .map(|name| name.to_string())
                            .collect(),
                    )
                } else if f.py_name == refact_python_catalog::ENGINE_HELPER
                    && f.tool_name == refact_python_catalog::ENGINE_HELPER
                {
                    GlobalKind::AsyncFnPositional(vec![
                        crate::python_tool::engine_fns::FUNCTION_KEY.to_string(),
                    ])
                } else if f.is_async {
                    GlobalKind::AsyncFn
                } else if f.py_name == f.tool_name
                    && refact_python_catalog::FILE_HELPERS.contains(&f.tool_name.as_str())
                {
                    GlobalKind::HostHelper
                } else {
                    GlobalKind::SyncFn
                },
            })
            .collect();
        for (name, value) in [
            ("PROJECT_ROOT", json!(python_path(&root, native_platform()))),
            ("CHAT_ID", json!(chat)),
            (
                "WORKSPACE_DIR",
                json!(python_path(workspace.dir(), native_platform())),
            ),
            (
                "ARTIFACTS_DIR",
                json!(python_path(&workspace.artifacts_dir(), native_platform())),
            ),
            (
                "RUNS_DIR",
                json!(python_path(&workspace.runs_dir(), native_platform())),
            ),
            ("RUN_ID", json!(run)),
            ("RUN_DIR", json!(python_path(&run_dir, native_platform()))),
            (
                "PARENT_ARTIFACTS_DIR",
                json!(parent_artifacts
                    .as_ref()
                    .map(|path| python_path(path, native_platform()))),
            ),
        ] {
            globals.push(GlobalBinding {
                name: name.into(),
                kind: GlobalKind::Json(value),
            });
        }
        let mut errors = vec![];
        let replacements =
            crate::integrations::setting_up_integrations::get_public_vars_for_replacements(
                app.gcx.clone(),
                &mut errors,
            )
            .await;
        let env = refact_exec::build_child_env(
            &refact_exec::ExecEnvPolicy::Scrubbed {
                passthrough: app.gcx.terminal_security_config.env_passthrough.clone(),
            },
            &replacements,
        )
        .into_iter()
        .collect();
        let mut privacy = ChatMessage::default();
        lease.remember_reset_reason(start.reset_reason.clone());
        lease.remember_restored(start.restored);
        let session_taint: Vec<Value> = lease.taint();
        run_privacy.lock().unwrap().unobserved_output =
            crate::python_tool::llm::has_unobserved_output_mark(&session_taint);
        let session_taint: Vec<Value> = session_taint
            .into_iter()
            .filter(|value| value.get("files").is_some())
            .collect();
        crate::python_tool::run_output::merge_taint(&mut privacy, &session_taint)?;
        run_privacy
            .lock()
            .unwrap()
            .taint
            .extend(session_taint.iter().cloned());
        let configure = lease
            .client()
            .send(KernelCommand::Configure {
                project_root: root.clone(),
                env,
                capture_dir: Some(run_dir.join("captures")),
                deny_write,
                deny_read,
                filename_filter,
            })
            .await
            .map_err(|e| e.to_string());
        let limits = RunLimits {
            max_memory_bytes: settings.python_max_memory_bytes,
            max_compute_ms: settings.python_max_compute_ms,
            max_arg_bytes: RunLimits::default()
                .max_arg_bytes
                .min(settings.python_max_nested_result_bytes as u64),
            max_result_nodes: refact_python_kernel::convert::result_nodes_for(
                settings.python_max_nested_result_bytes as u64,
            ),
            max_result_bytes: settings.python_max_nested_result_bytes as u64,
            ..Default::default()
        };
        let value_limits = (limits.max_value_nodes, limits.max_value_bytes);
        let revocation_failed = || {
            write_revocation
                .as_ref()
                .is_some_and(|capability| capability.delivery_failed())
        };
        let finish_revocable_feed = || {
            if let Some(capability) = &write_revocation {
                capability.finish_feed();
            }
        };
        #[cfg(test)]
        crate::python_tool::workspace::pause_point(&root, "before_privacy_feed").await;
        let feed_attempted = configure.is_ok()
            && !cancel.is_cancelled()
            && write_revocation
                .as_ref()
                .is_none_or(|capability| capability.begin_feed());
        let feed = if feed_attempted {
            lease.set_feed_active(true);
            lease
                .client()
                .send(KernelCommand::Feed {
                    run_id: run.clone(),
                    code,
                    globals,
                    limits,
                })
                .await
                .map_err(|e| e.to_string())
        } else {
            configure
        };
        #[cfg(test)]
        if FAIL_AFTER_FEED.try_with(|fail| *fail).unwrap_or(false) {
            return Err("injected failure after Feed".into());
        }
        let mut pending: HashMap<u32, tokio::task::JoinHandle<crate::python_tool::NestedOutcome>> =
            HashMap::new();
        let mut seq = 0u32;
        let mut stdout = String::new();
        let mut stdout_bytes = 0usize;
        let mut stdout_update = String::new();
        let mut last_stdout = tokio::time::Instant::now();
        let mut result = Value::Null;
        let mut result_text = String::new();
        let mut result_truncated = false;
        let mut error = Value::Null;
        let mut images = std::collections::BTreeMap::new();
        let mut captures = std::collections::BTreeMap::new();
        let mut renames = std::collections::BTreeMap::new();
        let mut reads = std::collections::BTreeSet::new();
        let mut writes = std::collections::BTreeMap::new();
        let mut usable = true;
        let mut suspended: Option<Vec<u32>> = None;
        let mut detached = false;
        let mut limit_reason: Option<String> = None;
        let mut displays = crate::python_tool::display::DisplayLog::default();
        let deadline =
            tokio::time::Instant::now() + Duration::from_millis(settings.python_max_run_ms);
        app.python_tool.set_run_deadline(&chat, id, deadline);
        let stop = || {
            revocation_failed()
                || cancel.is_cancelled()
                || app.gcx.shutdown.is_cancelled()
                || tokio::time::Instant::now() >= deadline
        };
        let mut privacy_merge_failed = false;
        let run_outcome: Result<&str, String> = async {
            let mut grep_admission = None;
            let (nested_done, mut completed) = tokio::sync::mpsc::unbounded_channel();
            let mut ready = std::collections::HashSet::new();
            Ok(loop {
            if feed.is_ok() && !feed_attempted && revocation_failed() {
                error = privacy_revocation_error("No Python script ran. Run the script again.");
                break "cancelled";
            }
            if let Err(message) = &feed {
                usable = false;
                lease
                    .discard_worker("worker connection lost; session lost")
                    .await;
                if revocation_failed() {
                    error = privacy_revocation_error("The Python worker did not accept the script. Run the script again.");
                    break "cancelled";
                }
                error = json!({"type":"WorkerExited","message":message,"traceback":""});
                break "failed";
            }
            while let Ok(update) = updates_rx.try_recv() {
                progress.update(update).await;
            }
            if !detached {
                let job = {
                    app.python_tool
                        .detached
                        .lock()
                        .unwrap()
                        .get(&(chat.clone(), id.clone()))
                        .cloned()
                };
                if let Some(job) = job {
                    lease.mark_background(&job);
                    detached = true;
                    progress.update(PythonRunUpdate::Detached {}).await;
                }
            }
            let undelivered = revocation_failed();
            let stopped = cancel.is_cancelled() || app.gcx.shutdown.is_cancelled();
            let timed_out = tokio::time::Instant::now() >= deadline;
            if undelivered || stopped || timed_out {
                cancel.cancel();
                app.python_tool.approvals.cancel_run_requests(&chat, &run);
                if !feed_attempted {
                    usable = feed.is_ok();
                } else if !undelivered && suspended.is_some() {
                    let _ = lease
                        .client()
                        .send(KernelCommand::Abort {
                            run_id: run.clone(),
                        })
                        .await;
                    usable = tokio::time::timeout(Duration::from_secs(2), async {
                        loop {
                            match lease.client().next_event().await {
                                ClientEvent::Kernel(KernelEvent::Cancelled {
                                    run_id,
                                }) if run_id == run => {
                                    finish_revocable_feed();
                                    break true;
                                }
                                ClientEvent::Kernel(event)
                                    if event_run_id(&event).is_some_and(|id| id != run) =>
                                {
                                    continue
                                }
                                _ => break false,
                            }
                        }
                    })
                    .await
                    .unwrap_or(false);
                } else {
                    usable = false;
                }
                #[cfg(test)]
                crate::python_tool::workspace::pause_point(&root, "privacy_abort_settled").await;
                let undelivered_after_abort = revocation_failed();
                if !usable {
                    lease
                        .discard_worker(if undelivered_after_abort {
                            "privacy revocation could not be delivered; session lost"
                        } else if timed_out {
                            "run timed out; session lost"
                        } else {
                            "run cancelled; session lost"
                        })
                        .await;
                }
                if undelivered_after_abort && !usable {
                    error = privacy_revocation_error("The Python run was stopped. Direct writes after the policy change were not blocked and may be missing from the run's file list. Run the script again.");
                    break if timed_out { "timed_out" } else { "cancelled" };
                }
                error = json!({"type":if timed_out {"TimeoutError"}else{"CancelledError"},"message":if timed_out {"Python run timed out"}else{"Python run cancelled"},"traceback":""});
                break if timed_out { "timed_out" } else { "cancelled" };
            }
            if let Some(ids) = suspended.as_ref() {
                if ids
                    .iter()
                    .all(|id| ready.contains(id) || pending.get(id).is_none_or(|h| h.is_finished()))
                {
                    let mut answers = vec![];
                    let mut stop = false;
                    for id in suspended.take().unwrap() {
                        ready.remove(&id);
                        let Some(handle) = pending.remove(&id) else {
                            answers.push((id, unknown_call_result(id)));
                            continue;
                        };
                        match handle.await {
                            Ok(o) => {
                                stop |= o.stop_run;
                                crate::python_tool::run_output::merge_taint(
                                    &mut privacy,
                                    &o.privacy,
                                )
                                .inspect_err(|_| privacy_merge_failed = true)?;
                                if let HostResult::Ok(envelope) = &o.result {
                                    if let Some(refs) = envelope["images"].as_array() {
                                        for (reference, image) in refs.iter().zip(o.images) {
                                            if let Some(index) = reference["index"].as_u64() {
                                                images.insert(index, image);
                                            }
                                        }
                                    }
                                }
                                answers.push((id, o.result));
                            }
                            Err(e) => answers.push((
                                id,
                                HostResult::Err {
                                    exc_type: "RuntimeError".into(),
                                    message: e.to_string(),
                                },
                            )),
                        }
                    }
                    if revocation_failed() {
                        suspended = Some(vec![]);
                        continue;
                    }
                    if stop {
                        cancel.cancel();
                        suspended = Some(vec![]);
                        continue;
                    }
                    lease
                        .client()
                        .send(KernelCommand::Results {
                            run_id: run.clone(),
                            results: answers,
                        })
                        .await
                        .map_err(|e| e.to_string())?;
                }
            }
            let event = tokio::select! {
                biased;
                _ = cancel.cancelled() => continue,
                _ = tokio::time::sleep_until(deadline) => continue,
                _ = app.gcx.shutdown.cancelled() => continue,
                _ = async { write_revocation.as_ref().unwrap().wait_for_delivery_failure().await }, if write_revocation.is_some() => continue,
                _ = detached_event.cancelled(), if !detached => continue,
                Some(call_id) = completed.recv() => {
                    ready.insert(call_id);
                    continue;
                }
                Some(update) = updates_rx.recv() => {
                    progress.update(update).await;
                    continue;
                }
                e = lease.client().next_event() => e,
            };
            if let ClientEvent::Kernel(ref event) = event {
                if event_run_id(event).is_some_and(|id| id != run) {
                    continue;
                }
            }
            if matches!(event, ClientEvent::Kernel(
                KernelEvent::Completed { .. } | KernelEvent::Raised { .. }
                | KernelEvent::LimitExceeded { .. } | KernelEvent::Cancelled { .. }
            )) {
                finish_revocable_feed();
                #[cfg(test)]
                crate::python_tool::workspace::pause_point(&root, "privacy_terminal_observed").await;
                if revocation_failed() {
                    error = privacy_revocation_error("The Python script finished. Direct writes after the policy change were not blocked and may be missing from the run's file list.");
                    if matches!(event, ClientEvent::Kernel(KernelEvent::LimitExceeded { .. })) {
                        usable = false;
                        limit_reason = Some(limit_rollback_reason(&workspace).await);
                        lease.discard_worker_for_rollback(limit_reason.as_deref().unwrap()).await;
                    }
                    break "failed";
                }
            }
            match event {
                ClientEvent::Kernel(KernelEvent::CallStarted {
                    call_id,
                    function,
                    kwargs,
                    truncated,
                    line,
                    col,
                    exceeded,
                    ..
                }) => {
                    let too_large = too_large(truncated, exceeded);
                    seq += 1;
                    let d = dispatcher.clone();
                    let n = seq;
                    let llm = function == refact_python_catalog::LLM_HELPER
                        && catalog.resolve(&function).is_some_and(|f| f.tool_name == refact_python_catalog::LLM_HELPER);
                    let engine = function == refact_python_catalog::ENGINE_HELPER
                        && catalog.resolve(&function).is_some_and(|f| f.tool_name == refact_python_catalog::ENGINE_HELPER);
                    let git = function == refact_python_catalog::GIT_HELPER
                        && catalog.resolve(&function).is_some_and(|f| f.tool_name == refact_python_catalog::GIT_HELPER);
                    let run_helper = function == refact_python_catalog::RUN_HELPER
                        && catalog.resolve(&function).is_some_and(|f| f.tool_name == refact_python_catalog::RUN_HELPER);
                    let nested_done = nested_done.clone();
                    pending.insert(
                        call_id,
                        tokio::spawn(async move {
                            struct Completed(tokio::sync::mpsc::UnboundedSender<u32>, u32);
                            impl Drop for Completed {
                                fn drop(&mut self) { let _ = self.0.send(self.1); }
                            }
                            let _completed = Completed(nested_done, call_id);
                            if engine {
                                return d.dispatch_engine(n, kwargs, too_large, (line, col)).await;
                            }
                            let _call = d.enter_call().await;
                            if llm {
                                d.dispatch_llm(n, kwargs, too_large, (line, col)).await
                            } else if git {
                                d.dispatch_git(n, kwargs, too_large, (line, col)).await
                            } else if run_helper {
                                d.dispatch_run(n, kwargs, too_large, (line, col)).await
                            } else {
                                d.dispatch_at(n, &function, kwargs, too_large, (line, col)).await
                            }
                        }),
                    );
                }
                ClientEvent::Kernel(KernelEvent::NeedResults {
                    pending, ..
                }) => suspended = Some(pending),
                ClientEvent::Kernel(KernelEvent::SyncCall {
                    call_id,
                    function,
                    args,
                    kwargs,
                    truncated,
                    exceeded,
                    ..
                }) => {
                    let too_large = too_large(truncated, exceeded);
                    let answer = if function == GREP_FILES {
                        grep_admission = None;
                        let stopped = async {
                            tokio::select! {
                                _ = cancel.cancelled() => {},
                                _ = tokio::time::sleep_until(deadline) => {},
                                _ = app.gcx.shutdown.cancelled() => {},
                            }
                        };
                        let listing_abort = Arc::new(AtomicBool::new(false));
                        let listing = tokio::task::spawn_blocking({
                            let (gcx, args, abort) = (app.gcx.clone(), args.clone(), listing_abort.clone());
                            let filter = grep_filter.clone();
                            move || {
                                tokio::runtime::Handle::current()
                                    .block_on(grep_files(gcx, &args, &abort, filter.as_deref()))
                            }
                        });
                        let answer = tokio::select! {
                            answer = listing => Some(answer),
                            _ = stopped => {
                                listing_abort.store(true, Ordering::Release);
                                None
                            },
                        };
                        match answer {
                            Some(answer) if !stop() => match answer {
                                Ok(Ok(list)) => {
                                    grep_admission = Some(call_id);
                                    HostResult::Ok(list)
                                }
                                Ok(Err(message)) => grep_listing_error(message),
                                Err(e) => grep_listing_error(e.to_string()),
                            },
                            _ => {
                                // The kernel waits for this answer: abort it at the top of the loop and keep the session.
                                suspended = Some(vec![]);
                                continue;
                            }
                        }
                    } else if function == refact_python_catalog::SHOW_HELPER {
                        if let Some(size) = too_large {
                            HostResult::Err {
                                exc_type: "TypeError".into(),
                                message: format!("show(): the value is too large to display ({size}); aggregate it first or write it to a file"),
                            }
                        } else {
                            match displays
                                .show(&run_dir, &args, &kwargs, settings.python_max_nested_result_bytes)
                                .await
                            {
                                Ok(inline) => {
                                    if let Some(display) = inline {
                                        progress.update(PythonRunUpdate::Display { display }).await;
                                    }
                                    HostResult::Ok(Value::Null)
                                }
                                Err(crate::python_tool::display::ShowError::Type(message)) => HostResult::Err {
                                    exc_type: "TypeError".into(),
                                    message,
                                },
                                Err(crate::python_tool::display::ShowError::Limit(message)) => HostResult::Err {
                                    exc_type: "RuntimeError".into(),
                                    message,
                                },
                            }
                        }
                    } else {
                        sync_helper(&catalog, &function, &args, too_large.as_deref(), settings.python_max_result_chars)
                    };
                    if stop() {
                        suspended = Some(vec![]);
                        continue;
                    }
                    lease
                        .client()
                        .send(KernelCommand::SyncResult {
                            call_id,
                            result: answer,
                        })
                        .await
                        .map_err(|e| e.to_string())?;
                }
                ClientEvent::Kernel(KernelEvent::AwaitRunOutput { run_id, path }) => {
                    #[cfg(test)]
                    crate::python_tool::workspace::pause_point(workspace.dir(), "prior_run_output_read").await;
                    let error = tokio::select! {
                        result = async {
                            crate::python_tool::workspace::await_run_output(&app.python_tool.registry, &path).await?;
                            if path.starts_with(workspace.runs_dir()) {
                                crate::python_tool::run_output::restore_ledger(workspace.dir(), &app.gcx, &derived).await?;
                            }
                            Ok::<(), String>(())
                        } => result.err(),
                        _ = cancel.cancelled() => Some("Python output read cancelled".to_string()),
                    };
                    lease.client().send(KernelCommand::RunOutputReady { run_id, error }).await.map_err(|error| error.to_string())?;
                }
                ClientEvent::Kernel(KernelEvent::GrepRevalidate {
                    run_id,
                    call_id,
                }) => {
                    #[cfg(test)]
                    crate::python_tool::workspace::pause_point(&root, "grep_scanned").await;
                    let allowed = grep_admission.take() == Some(call_id)
                        && run_id == run
                        && python_filename_policy(&app.gcx).is_ok_and(|current| {
                            current.filename_filter_enabled() == filename_policy.filename_filter_enabled()
                                && (!current.filename_filter_enabled()
                                    || (current.blocked == filename_policy.blocked
                                        && current.zones == filename_policy.zones))
                        });
                    if stop() {
                        suspended = Some(vec![]);
                        continue;
                    }
                    lease
                        .client()
                        .send(KernelCommand::GrepRevalidated { run_id, call_id, allowed })
                        .await
                        .map_err(|e| e.to_string())?;
                }
                ClientEvent::Kernel(KernelEvent::Stdout {
                    text, ..
                }) => {
                    if stdout.len() < MAX_STDOUT_BYTES {
                        stdout.push_str(&crate::python_tool::render::cut(
                            &text,
                            MAX_STDOUT_BYTES - stdout.len(),
                        ));
                    }
                    stdout_bytes = stdout.len();
                    stdout_update.push_str(&text);
                    if last_stdout.elapsed() >= Duration::from_millis(250) {
                        progress
                            .update(PythonRunUpdate::Stdout {
                                text: std::mem::take(&mut stdout_update),
                            })
                            .await;
                        last_stdout = tokio::time::Instant::now();
                    }
                }
                ClientEvent::Kernel(KernelEvent::Renamed {
                    src,
                    dst,
                    ..
                }) => {
                    renames.insert(src, dst);
                }
                ClientEvent::Kernel(KernelEvent::WriteCapture {
                    path,
                    original,
                    ..
                }) => {
                    captures.entry(path).or_insert(original);
                }
                ClientEvent::Kernel(KernelEvent::Fs {
                    op,
                    path,
                    bytes,
                    ..
                }) => {
                    #[cfg(test)]
                    crate::python_tool::workspace::pause_point(&root, "privacy_fs_event").await;
                    if is_write(&op) {
                        writes.insert(path, bytes);
                    } else {
                        run_privacy.lock().unwrap().reads.insert(path.clone());
                        reads.insert(path);
                    }
                }
                ClientEvent::Kernel(KernelEvent::Completed {
                    value,
                    repr,
                    truncated,
                    ..
                }) => {
                    result_text = if value.get("__repr__").is_some() {
                        repr
                    } else {
                        serde_json::to_string_pretty(&value).unwrap_or(repr)
                    };
                    result_truncated = truncated;
                    result = value;
                    break "completed";
                }
                ClientEvent::Kernel(KernelEvent::Raised {
                    exc_type,
                    message,
                    traceback,
                    line,
                    ..
                }) => {
                    let hint = crate::python_tool::hints::hint(&exc_type, &message);
                    error = json!({"type":exc_type,"message":message,"traceback":traceback});
                    if let Some(line) = line {
                        error["line"] = json!(line);
                    }
                    if let Some(hint) = hint {
                        error["hint"] = json!(hint);
                    }
                    break "failed";
                }
                ClientEvent::Kernel(KernelEvent::LimitExceeded {
                    kind,
                    message,
                    ..
                }) => {
                    error =
                        json!({"type":format!("{kind:?}Limit"),"message":message,"traceback":""});
                    usable = false;
                    limit_reason = Some(limit_rollback_reason(&workspace).await);
                    lease.discard_worker_for_rollback(limit_reason.as_deref().unwrap()).await;
                    break "limit_exceeded";
                }
                ClientEvent::Kernel(KernelEvent::Cancelled {
                    ..
                }) => break "cancelled",
                ClientEvent::MemoryExceeded {
                    rss_bytes,
                } => {
                    usable = false;
                    limit_reason = Some(limit_rollback_reason(&workspace).await);
                    lease.discard_worker_for_rollback(limit_reason.as_deref().unwrap()).await;
                    error = if revocation_failed() {
                        privacy_revocation_error(&format!("The Python worker exceeded its memory limit ({rss_bytes} bytes) and was stopped. Direct writes after the policy change were not blocked and may be missing from the run's file list."))
                    } else {
                        json!({"type":"MemoryError","message":format!("Worker memory limit exceeded ({rss_bytes} bytes)"),"traceback":""})
                    };
                    break "limit_exceeded";
                }
                ClientEvent::ProtocolError {
                    message,
                }
                | ClientEvent::Kernel(KernelEvent::ProtocolError {
                    message,
                }) => {
                    usable = false;
                    lease.discard_worker(&message).await;
                    if revocation_failed() {
                        error = privacy_revocation_error("The worker connection was lost. Direct writes after the policy change were not blocked and may be missing from the run's file list.");
                        break "cancelled";
                    }
                    error = json!({"type":"ProtocolError","message":message,"traceback":""});
                    break "failed";
                }
                ClientEvent::Exited {
                    code,
                    stderr_tail,
                } => {
                    usable = false;
                    lease.discard_worker("worker exited; session lost").await;
                    if revocation_failed() {
                        error = privacy_revocation_error("The Python worker exited. Direct writes after the policy change were not blocked and may be missing from the run's file list.");
                        break "cancelled";
                    }
                    error = json!({"type":"WorkerExited","message":format!("Worker exited {code:?}: {stderr_tail}"),"traceback":""});
                    break "failed";
                }
                _ => {}
            }
            })
        }.await;
        finish_revocable_feed();
        cancel.cancel();
        app.python_tool.approvals.cancel_run_requests(&chat, &run);
        let warning = tokio::time::sleep(Duration::from_secs(5));
        tokio::pin!(warning);
        let mut warned = false;
        for (_, mut handle) in pending {
            loop {
                tokio::select! {
                    _ = &mut handle => break,
                    _ = app.gcx.shutdown.cancelled() => break,
                    _ = app.runtime.tool_jobs.scopes.shutdown_requested() => break,
                    _ = &mut warning, if !warned => {
                        warned = true;
                        tracing::warn!(run_id = %run, "Waiting for cancelled Python nested tasks to finish");
                        announce_stopping(&progress).await;
                    }
                }
            }
        }
        {
            let mut calls = progress.calls.lock().unwrap();
            for call in calls.iter_mut().filter(|call| call.duration_ms.is_none()) {
                call.status = refact_chat_api::PythonCallStatus::Cancelled;
                call.summary = "Python run ended before the nested call completed".into();
                call.duration_ms =
                    Some(crate::agents::approval::now_ms().saturating_sub(call.started_at_ms));
            }
        }
        let status = match run_outcome {
            Err(_) if revocation_failed() && !privacy_merge_failed => {
                usable = false;
                lease
                    .discard_worker("worker connection lost; session lost")
                    .await;
                error = privacy_revocation_error("The Python run was interrupted. Direct writes after the policy change were not blocked and may be missing from the run's file list.");
                "cancelled"
            }
            outcome => outcome?,
        };
        if let Some(reason) = limit_reason {
            start.reset_reason = Some(reason);
        }
        let direct = crate::privacy::records::observed_file_records_with_derived(
            &app.gcx,
            reads.iter().map(std::path::PathBuf::from),
            &derived,
        )?;
        crate::privacy::records::merge_records(&mut privacy, direct);
        let carried: refact_privacy::PrivacyRecord = privacy
            .extra
            .get("privacy")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|e| e.to_string())?
            .unwrap_or_default();
        for path in captures.keys() {
            writes.entry(path.clone()).or_insert(0);
        }
        let policy = app.gcx.privacy_policy_load.read().unwrap().policy.clone();
        crate::privacy::records::inherit_observed_write_zones(
            &app.gcx, &policy, &carried.files, writes.keys().map(std::path::PathBuf::from), &derived,
        )?;
        // Observation markers belong to this run's message only, never to the session.
        let taint: Vec<Value> = privacy
            .extra
            .get("privacy")
            .cloned()
            .into_iter()
            .chain(
                run_privacy
                    .lock()
                    .unwrap()
                    .unobserved_output
                    .then(crate::python_tool::llm::unobserved_output_mark),
            )
            .collect();
        let mut not_saved = None;
        let persisted = if usable {
            match lease.capture_state(&run, taint).await {
                Ok(outcome) => {
                    not_saved = outcome.not_saved.clone();
                    outcome
                }
                Err(reason) => {
                    let fallback = if matches!(workspace.pin_state(false).await, Ok(Some(_))) {
                        "variables come from the last successful save"
                    } else {
                        "the session was reset and has no variables"
                    };
                    not_saved = Some(format!("not saved ({reason}); {fallback}"));
                    Default::default()
                }
            }
        } else {
            Default::default()
        };
        lease.set_feed_active(false);
        drop(lease);
        while let Ok(update) = updates_rx.try_recv() {
            progress.update(update).await;
        }
        let mut calls = progress.calls.lock().unwrap().clone();
        calls.sort_by_key(|call| call.seq);
        let restricted_writes: std::collections::HashSet<_> =
            crate::privacy::records::observed_file_records_with_derived(
                &app.gcx, writes.keys().map(std::path::PathBuf::from), &derived,
            )?.into_iter().filter(|record| record.zone != "normal").map(|record| record.path).collect();
        let (files, spilled_diffs) = crate::python_tool::run_output::collect_written_files(
            &writes,
            &captures,
            &renames,
            (256usize * 1024).saturating_sub(
                calls
                    .iter()
                    .map(|call| serde_json::to_vec(&call.diffs).map_or(0, |bytes| bytes.len()))
                    .sum(),
            ),
            |path| !restricted_writes.contains(&refact_core::chat_types::normalize_file_name(path.clone())),
        )
        .await?;
        let mut artifacts = vec![];
        for (path, _) in &writes {
            if std::path::Path::new(path).starts_with(workspace.artifacts_dir()) {
                if let Ok(m) = tokio::fs::metadata(path).await {
                    if m.is_file() {
                        artifacts.push(json!({"path":path,"bytes":m.len()}));
                    }
                }
            }
        }
        let extra = json!({"schema":1,"run_id":run,"status":status,"background":background||detached,"started_at_ms":started,"finished_at_ms":crate::agents::approval::now_ms(),"workspace_dir":workspace.dir(),"run_dir":run_dir,"calls":calls,"calls_total":seq,"calls_truncated":seq>200,"stdout_preview":crate::python_tool::render::cut(&stdout,4096),"stdout_bytes":stdout_bytes,"result_preview":crate::python_tool::render::cut(&result_text,4096),"result_bytes":result_text.len(),"error":error,"files_read":reads,"files_written":files,"artifacts":artifacts,"state":{"restored":start.restored,"reset_reason":start.reset_reason,"persisted":persisted.persisted,"pending":persisted.pending,"bytes":persisted.bytes}});
        let mut extra = extra;
        let changed_files: Vec<_> = progress
            .changed_files
            .lock()
            .unwrap()
            .iter()
            .cloned()
            .collect();
        if !changed_files.is_empty() {
            extra["changed_files"] = json!(changed_files);
        }
        if result_truncated {
            extra["result_truncated"] = json!(true);
        }
        if let Some(not_saved) = not_saved {
            extra["state"]["not_saved"] = json!(not_saved);
        }
        if let Some(note) = &persisted.note {
            extra["state"]["note"] = json!(note);
        }
        if !start.notes.is_empty() {
            extra["state"]["notes"] = json!(start.notes);
        }
        if read_only {
            extra["read_only"] = json!(true);
        }
        if let (Some(extra), Some(labels)) = (extra.as_object_mut(), labels.as_object()) {
            extra.extend(labels.clone());
        }
        if let Some(totals) = llm_budget.as_ref().and_then(|budget| budget.totals()) {
            extra["llm"] = totals;
        }
        let shutdown_dropped = status != "completed"
            && engine_state
                .as_ref()
                .is_some_and(|engine| engine.drop_requested_shutdown());
        if shutdown_dropped {
            for call in extra["calls"].as_array_mut().into_iter().flatten() {
                if call["tool"] == "engine.system.shutdown" && call["status"] == "ok" {
                    call["status"] = json!("cancelled");
                    call["summary"] = json!(format!("shutdown dropped: the run ended {status}"));
                    let file = run_dir
                        .join("calls")
                        .join(format!("{}_engine.json", call["seq"]));
                    let rewritten = async {
                        let mut log: Value = serde_json::from_slice(
                            &tokio::fs::read(&file).await.map_err(|e| e.to_string())?,
                        )
                        .map_err(|e| e.to_string())?;
                        log["record"] = call.clone();
                        tokio::fs::write(
                            &file,
                            serde_json::to_vec(&log).map_err(|e| e.to_string())?,
                        )
                        .await
                        .map_err(|e| e.to_string())
                    }
                    .await;
                    if let Err(error) = rewritten {
                        tracing::warn!(%error, run_id = %run, "cannot mark the dropped shutdown in its call file");
                    }
                    match serde_json::from_value::<PythonCallRecord>(call.clone()) {
                        Ok(record) => {
                            progress
                                .update(PythonRunUpdate::CallFinished {
                                    record,
                                })
                                .await
                        }
                        Err(error) => {
                            tracing::warn!(%error, run_id = %run, "cannot send the dropped shutdown's call record")
                        }
                    }
                }
            }
        }
        if let Some(engine) = &engine_state {
            engine.extend_extra(&mut extra);
        }
        displays.extend_extra(&mut extra);
        let mut run_meta = extra.clone();
        if let Some(meta) = run_meta.as_object_mut() {
            meta.remove("displays");
            meta.remove("displays_truncated");
            meta.remove("engine_changes");
            meta.remove("changed_files");
        }
        for call in run_meta["calls"].as_array_mut().into_iter().flatten() {
            PythonCallRecord::strip_gui_only_fields(call);
        }
        let output_app = app.clone();
        let output_run_dir = run_dir.clone();
        let output_workspace = workspace.clone();
        let output_chat = chat.clone();
        let output_run = run.clone();
        let output_stdout = stdout.clone();
        let paths: Vec<_> = writes.keys().map(std::path::PathBuf::from).collect();
        let read_paths: Vec<_> = reads.iter().map(std::path::PathBuf::from).collect();
        let quota = settings.python_disk_quota_bytes;
        tokio::spawn(async move {
            let _permit = permit;
            let _active_path = active_path;
            let _privacy_watch = _privacy_watch;
            #[cfg(test)]
            crate::python_tool::workspace::pause_point(
                output_workspace.dir(),
                "run_privacy_publication",
            )
            .await;
            let mut sidecars_saved = false;
            let mut delays = [10, 50, 200].into_iter();
            let publish = loop {
                let attempt = async {
                    if _privacy_watch.is_some() {
                        crate::privacy::reload_privacy(output_app.gcx.clone(), true).await;
                    }
                    if write_revocation.as_ref().is_some_and(|capability| capability.delivery_failed()) {
                        return Err("Python write privacy revocation was not delivered".into());
                    }
                    let clearance = crate::privacy::classification_cache::ClearanceStamp::capture(&output_app.gcx)?;
                    let mut publication_privacy = ChatMessage::default();
                    crate::privacy::records::merge_records(&mut publication_privacy, carried.files.iter().cloned());
                    crate::privacy::records::merge_records(
                        &mut publication_privacy,
                        crate::privacy::records::observed_file_records_with_derived(
                            &output_app.gcx, read_paths.iter().chain(&paths).cloned(), &derived,
                        )?,
                    );
                    let publication_privacy: refact_privacy::PrivacyRecord = publication_privacy.extra
                        .remove("privacy").map(serde_json::from_value).transpose()
                        .map_err(|error| error.to_string())?.unwrap_or_default();
                    if !sidecars_saved {
                        for (name, bytes) in &spilled_diffs {
                            crate::python_tool::workspace::atomic_write(&output_run_dir.join(name), bytes).await?;
                        }
                        let data = serde_json::to_vec_pretty(&result).map_err(|error| error.to_string())?;
                        crate::python_tool::workspace::atomic_write(&output_run_dir.join("stdout.txt"), output_stdout.as_bytes()).await?;
                        crate::python_tool::workspace::atomic_write(&output_run_dir.join("result.json"), &data).await?;
                        crate::python_tool::workspace::atomic_write(
                            &output_run_dir.join("run.json"), &serde_json::to_vec_pretty(&run_meta).map_err(|error| error.to_string())?,
                        ).await?;
                        failed_run.disarm();
                        let summary = serde_json::to_vec(&crate::python_tool::workspace::run_summary(&run_meta));
                        let written = match summary {
                            Ok(bytes) => crate::python_tool::workspace::atomic_write(
                                &output_run_dir.join(crate::python_tool::workspace::RUN_SUMMARY_FILE), &bytes,
                            ).await,
                            Err(error) => Err(error.to_string()),
                        };
                        if let Err(error) = written {
                            tracing::warn!(%error, run_id = %output_run, "Python run summary was not saved");
                        }
                        sidecars_saved = true;
                    }
                    crate::python_tool::run_output::persist_run_privacy(
                        &output_app.gcx, output_workspace.dir(), &output_run_dir, &publication_privacy.files, paths.clone(), &derived,
                    ).await?;
                    #[cfg(test)]
                    crate::python_tool::workspace::pause_point(output_workspace.dir(), "run_privacy_before_commit").await;
                    let _policy_io = output_app.gcx.privacy_policy_io.lock().await;
                    let gcx = output_app.gcx.clone();
                    let write_revocation = write_revocation.clone();
                    let privacy_marker = privacy_marker.clone();
                    tokio::task::spawn_blocking(move || {
                        let _scope = clearance.try_commit_scope(&gcx).ok_or(refact_privacy::gate::PRIVACY_CONTEXT_CHANGED)?;
                        if write_revocation.as_ref().is_some_and(|capability| capability.delivery_failed()) {
                            return Err("Python write privacy revocation was not delivered".to_string());
                        }
                        std::fs::remove_file(privacy_marker).map_err(|error| error.to_string())
                    }).await.map_err(|error| error.to_string())?
                }.await;
                match (attempt, delays.next()) {
                    (Err(error), Some(delay)) if error == refact_privacy::gate::PRIVACY_CONTEXT_CHANGED => {
                        tokio::select! {
                            _ = output_app.gcx.shutdown.cancelled() => break Err(error),
                            _ = tokio::time::sleep(Duration::from_millis(delay)) => {},
                        }
                    }
                    (result, _) => break result,
                }
            };
            if let Err(error) = publish {
                tracing::warn!(%error, run_id = %output_run, "Python run files were not published; artifact access remains blocked");
            }
            let _ = output_workspace.enforce_quota(quota).await;
            drop(_active_path);
            output_app
                .python_tool
                .registry
                .workspace_changed(&output_chat);
        });
        if !stdout_update.is_empty() {
            progress
                .update(PythonRunUpdate::Stdout {
                    text: stdout_update,
                })
                .await;
        }
        progress
            .update(PythonRunUpdate::Finished {
                status: status.into(),
            })
            .await;
        if let Some(session) = app.chat.sessions.read().await.get(&chat).cloned() {
            session
                .lock()
                .await
                .runtime
                .python_runs
                .retain(|r| r.run_id != run);
        }
        app.python_tool
            .detached
            .lock()
            .unwrap()
            .remove(&(chat.clone(), id.clone()));
        let mut notices = String::new();
        if shutdown_dropped {
            notices.push_str(&format!(
                "The approved engine shutdown was not performed because the run ended {status}.\n"
            ));
        }
        if requested_background && foreground_only {
            notices.push_str("Background runs are not available in this chat.\n");
        }
        if result_truncated {
            notices.push_str(&format!(
                "[the value is over the result limit ({} values, {} bytes); parts of it are shown as their repr. Return a smaller summary or write the data to a file]\n",
                value_limits.0, value_limits.1
            ));
        }
        let display_text = displays.model_text();
        let text = crate::python_tool::render::render(
            &result_text,
            &stdout,
            &extra,
            &notices,
            &display_text,
            crate::python_tool::render::model_text_cap(
                &extra,
                !display_text.is_empty() || !images.is_empty(),
                settings.python_max_result_chars,
            ),
        );
        let mut message = ChatMessage {
            role: "tool".into(),
            tool_call_id: id.clone(),
            content: ChatContent::SimpleText(text),
            tool_failed: Some(status != "completed"),
            ..Default::default()
        };
        message.extra.extend(privacy.extra);
        if !images.is_empty() {
            let mut parts = vec![crate::call_validation::MultimodalElement {
                m_type: "text".into(),
                m_content: message.content.content_text_only(),
            }];
            parts.extend(images.into_values());
            message.content = ChatContent::Multimodal(parts);
        }
        message.extra.insert("python".into(), extra);
        if let Some(engine) = &engine_state {
            engine.send_requested_shutdown_when_stored(&app, &chat, &run);
        }
        Ok((false, vec![ContextEnum::ChatMessage(message)]))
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
            input_schema: json!({"type":"object","additionalProperties":false,"oneOf":[{"required":["code"]},{"required":["action"]}],"properties":{"action":{"type":"string","enum":["hard_restart","recover_workspace"],"description":"Use without code, description, restart, or run_in_background. Both replace the current chat worker and clear variables. recover_workspace repairs the privacy ledger only from a verified copy. Neither action deletes artifacts."},"code":{"type":"string","minLength":1,"description":"Python 3 (Monty subset). Top-level await allowed. The last expression's value is returned."},"description":{"type":"string","description":"What this script does, in one short sentence. The user sees it as the title of the run."},"restart":{"type":"boolean","default":false,"description":"Discard this chat's Python variables first. Files are kept."},"run_in_background":{"type":"boolean","default":false,"description":"Return a job receipt now; the result arrives later in this chat."}}}),
            output_schema: None,
            annotations: None,
        }
    }
}
pub(crate) fn engine_shutting_down(app: &AppState) -> bool {
    app.gcx.shutdown_flag.load(Ordering::Acquire) || app.runtime.tool_jobs.scopes.is_shutdown()
}

async fn announce_stopping(progress: &Progress) {
    let running: Vec<PythonCallRecord> = {
        let mut calls = progress.calls.lock().unwrap();
        calls
            .iter_mut()
            .filter(|call| call.duration_ms.is_none())
            .map(|call| {
                call.summary = "stopping…".into();
                call.clone()
            })
            .collect()
    };
    let Some(first) = running.first() else {
        return;
    };
    let tool = first.tool.clone();
    for record in running {
        progress
            .update(PythonRunUpdate::CallStarted {
                record,
            })
            .await;
    }
    progress
        .update(PythonRunUpdate::Stdout {
            text: format!("Waiting for {tool} to stop\n"),
        })
        .await;
}

async fn limit_rollback_reason(workspace: &PythonWorkspace) -> String {
    if workspace.verify_state().await.is_ok() {
        "run limit exceeded: the session was restored to the state saved before this run; variables set in this run are lost".into()
    } else {
        "run limit exceeded: the session was reset and has no variables".into()
    }
}

fn event_run_id(event: &KernelEvent) -> Option<&str> {
    match event {
        KernelEvent::Completed {
            run_id, ..
        }
        | KernelEvent::Raised {
            run_id, ..
        }
        | KernelEvent::Cancelled {
            run_id,
        }
        | KernelEvent::LimitExceeded {
            run_id, ..
        }
        | KernelEvent::NeedResults {
            run_id, ..
        }
        | KernelEvent::CallStarted {
            run_id, ..
        }
        | KernelEvent::SyncCall {
            run_id, ..
        }
        | KernelEvent::Stdout {
            run_id, ..
        }
        | KernelEvent::Fs {
            run_id, ..
        }
        | KernelEvent::Renamed {
            run_id, ..
        }
        | KernelEvent::WriteCapture {
            run_id, ..
        }
        | KernelEvent::AwaitRunOutput {
            run_id, ..
        } => Some(run_id),
        _ => None,
    }
}
fn privacy_revocation_error(detail: &str) -> Value {
    json!({"type":"PermissionError", "message":format!("The privacy policy changed during this run and revocation could not be delivered. {detail}"), "traceback":""})
}
fn unknown_call_result(id: u32) -> HostResult {
    HostResult::Err {
        exc_type: "RuntimeError".into(),
        message: format!("Unknown host call id {id}"),
    }
}
#[cfg(test)]
tokio::task_local! { static FAIL_AFTER_FEED: bool; }
fn is_write(op: &str) -> bool {
    let op = op.to_ascii_lowercase();
    [
        "write", "append", "mkdir", "unlink", "rmdir", "rename", "create",
    ]
    .iter()
    .any(|s| op.contains(s))
}
/// The measured size of arguments a limit cut, for the refusal text.
fn too_large(
    truncated: bool,
    exceeded: Option<refact_python_kernel::protocol::Exceeded>,
) -> Option<String> {
    truncated.then(|| exceeded.map_or_else(|| "over the size limit".into(), |e| e.describe()))
}
fn sync_helper(
    catalog: &refact_python_catalog::PythonCatalog,
    function: &str,
    args: &Value,
    too_large: Option<&str>,
    max_result_chars: usize,
) -> HostResult {
    if let Some(size) = too_large {
        return HostResult::Err {
            exc_type: "TypeError".into(),
            message: format!(
                "{function}() arguments are too large to send: {size}; pass a file path or a smaller value"
            ),
        };
    }
    let a = args.as_array();
    let arg = a.and_then(|a| a.first()).and_then(Value::as_str);
    let value = match function {
        "tools" if a.is_some_and(|a| a.is_empty()) => Some(json!(catalog
            .functions
            .iter()
            .chain(&catalog.helpers)
            .map(|f| f.py_name.clone())
            .collect::<Vec<_>>())),
        "help" if a.is_some_and(|a| a.is_empty() || (a.len() == 1 && a[0].is_null())) => {
            Some(Value::String(catalog.help_index(max_result_chars / 2)))
        }
        "help" => arg
            .and_then(|name| catalog.help_text(name))
            .map(Value::String),
        "host_path" => arg.map(|p| {
            json!(refact_python_kernel::hostfs::host_path(
                p,
                if cfg!(windows) {
                    refact_python_kernel::hostfs::Platform::Windows
                } else {
                    refact_python_kernel::hostfs::Platform::Unix
                }
            ))
        }),
        "virtual_path" => arg.map(|p| {
            json!(refact_python_kernel::hostfs::virtual_path(
                std::path::Path::new(p),
                if cfg!(windows) {
                    refact_python_kernel::hostfs::Platform::Windows
                } else {
                    refact_python_kernel::hostfs::Platform::Unix
                }
            ))
        }),
        _ => None,
    };
    if value.is_none() && catalog.resolve(function).is_none() {
        return HostResult::Err {
            exc_type: "NameError".into(),
            message: format!("name '{function}' is not defined"),
        };
    }
    value
        .map(HostResult::Ok)
        .unwrap_or_else(|| HostResult::Err {
            exc_type: "TypeError".into(),
            message: format!("Invalid arguments or unknown function: {function}"),
        })
}
fn python_filename_policy(
    gcx: &crate::global_context::GlobalContext,
) -> Result<Arc<refact_privacy::PrivacyPolicy>, String> {
    let load = gcx
        .privacy_policy_load
        .read()
        .map_err(|_| "privacy policy unavailable")?;
    if load.error.is_some() {
        return Err("privacy policy unavailable".into());
    }
    Ok(load.policy.clone())
}

fn python_filename_filter(
    gcx: &crate::global_context::SharedGlobalContext,
    policy: &refact_privacy::PrivacyPolicy,
    model_id: &str,
    scope: Option<&refact_worktrees::scope::ExecutionScope>,
) -> Option<FilenameFilterSnapshot> {
    if !policy.filename_filter_enabled() {
        return None;
    }
    let mappings = crate::files_correction::registered_worktree_path_mappings(&gcx.cache_dir);
    let mut roots = crate::privacy::records::privacy_roots(gcx, &mappings);
    let worktree = scope.map(|scope| {
        let effective = scope.effective_root().to_path_buf();
        let source = scope.source_workspace_root().to_path_buf();
        roots.extend([effective.clone(), source.clone()]);
        (effective, source)
    });
    roots.sort();
    roots.dedup();
    Some(FilenameFilterSnapshot {
        policy: policy.clone(),
        destination: crate::privacy::records::provider_destination(model_id),
        roots,
        worktree,
    })
}

/// Answers `grep.files`: the files under a directory with `search_pattern`'s ignore rules, or a
/// named file, without the files the privacy policy blocks for model context. Only the requested
/// directory is walked, and the call's glob is applied before the privacy partition, so the
/// counts cover only files the search would read; names that are not UTF-8 are left out.
async fn grep_files(
    gcx: crate::global_context::SharedGlobalContext,
    args: &Value,
    abort: &std::sync::atomic::AtomicBool,
    filter: Option<&refact_python_kernel::hostfs::FilenameFilter>,
) -> Result<Value, String> {
    let request: FileListRequest = match args
        .get(0)
        .cloned()
        .map(serde_json::from_value::<FileListRequest>)
    {
        Some(Ok(request)) => request,
        _ => return Err("malformed file list request".into()),
    };
    let glob = request
        .glob
        .as_deref()
        .map(glob::Pattern::new)
        .transpose()
        .map_err(|e| format!("invalid glob: {e}"))?;
    let nested = request
        .glob
        .as_deref()
        .is_some_and(|glob| glob.contains('/'));
    let aborted = || format!("the listing of '{}' was aborted", request.path.display());
    crate::python_tool::workspace::blocking_pause_point(&request.path, "grep_listing");
    let (candidates, truncated) = if request.path.is_dir() {
        if filter.is_some_and(|filter| !filter.allows(&request.path)) {
            return Err("path is blocked by filename privacy policy for this model".into());
        }
        let indexing =
            crate::files_blocklist::reload_indexing_everywhere_if_needed(gcx.clone()).await;
        match crate::files_in_workspace::ls_dir_files_limited(
            &indexing,
            &request.path,
            request.max_entries.min(GREP_MAX_FILES) as usize,
            Some(abort),
        ) {
            Ok(listing) if listing.aborted => return Err(aborted()),
            Ok(listing) => (listing.files, listing.truncated),
            Err(message) => return Err(message),
        }
    } else {
        (vec![request.path.clone()], false)
    };
    let (named, unnamed): (Vec<_>, Vec<_>) = candidates
        .into_iter()
        .filter(|path| {
            path.starts_with(&request.path)
                && glob.as_ref().is_none_or(|pattern| {
                    refact_python_kernel::hostfs::glob_matches(pattern, nested, &request.path, path)
                })
        })
        .partition(|path| path.to_str().is_some());
    let mut files = Vec::new();
    let mut blocked = 0;
    for path in named {
        if abort.load(Ordering::Acquire) {
            return Err(aborted());
        }
        if filter.is_some_and(|filter| !filter.allows(&path)) {
            blocked += 1;
        } else {
            files.push(path);
        }
    }
    serde_json::to_value(FileList {
        files,
        blocked,
        truncated,
        unlisted: unnamed.len(),
    })
    .map_err(|e| e.to_string())
}
fn grep_listing_error(message: String) -> HostResult {
    HostResult::Err {
        exc_type: "RuntimeError".into(),
        message: format!("grep(): {message}"),
    }
}
/// The most files one `grep()` listing returns, whatever the request asks for.
const GREP_MAX_FILES: u64 = 20_000;
#[cfg(test)]
#[path = "tool_python_planner_tests.rs"]
mod planner_tests;
#[cfg(test)]
#[path = "tool_python_privacy_tests.rs"]
mod privacy_tests;
#[cfg(test)]
#[path = "tool_python_run_tests.rs"]
mod run_tests;
#[cfg(test)]
#[path = "tool_python_tests.rs"]
pub(crate) mod tests;

async fn protected_paths(
    app: &AppState,
    root: &std::path::Path,
    workspace: &PythonWorkspace,
) -> (PathDenyRules, PathDenyRules) {
    let gcx = &app.gcx;
    let ext = crate::ext::config_dirs::get_ext_dirs(app.clone()).await;
    let mut paths = crate::tools::file_edit::auxiliary::protected_config_locations(gcx, root);
    let mut roots = gcx
        .documents_state
        .workspace_folders
        .lock()
        .unwrap()
        .clone();
    roots.push(root.to_path_buf());
    for root in &roots {
        paths.push(root.join(".refact/hooks.yaml"));
    }
    let mut deny_write = PathDenyRules {
        prefixes: ext
            .global_dirs
            .into_iter()
            .chain(ext.installed_dirs)
            .chain(ext.project_dirs)
            .chain([
                root.join(".claude"),
                root.join(".refact"),
                workspace.dir().to_owned(),
            ])
            .collect(),
        allow_prefixes: vec![workspace.artifacts_dir()],
        files: vec![],
        ..Default::default()
    };
    for path in paths {
        if path.file_name().is_some_and(|n| n == "integrations.d") {
            deny_write.prefixes.push(path);
        } else {
            deny_write.files.push(path);
        }
    }
    let mut secrets = vec![
        gcx.config_dir.join("python_state.key"),
        gcx.config_dir.join("secrets.yaml"),
    ];
    if let Some(home) = home::home_dir() {
        secrets.push(home.join(".claude/.credentials.json"));
    }
    let mut read_allow = vec![workspace.dir().to_path_buf()];
    if let Some(parent) =
        crate::python_tool::workspace::parent_artifacts_dir(app, &workspace.chat_id()).await
    {
        read_allow.push(parent);
    }
    let mut read_prefixes = vec![gcx.config_dir.clone(), gcx.cache_dir.join("bug-reports")];
    read_prefixes.extend(
        deny_write
            .prefixes
            .iter()
            .filter(|p| p.file_name().is_some_and(|n| n == "integrations.d"))
            .cloned(),
    );
    protect_custom_configuration(
        &mut deny_write,
        &mut secrets,
        &gcx.cmdline.secrets_yaml,
        &gcx.cmdline.integrations_yaml,
    );
    (
        deny_write,
        PathDenyRules {
            prefixes: read_prefixes,
            allow_prefixes: read_allow,
            files: secrets,
            ..Default::default()
        },
    )
}

async fn script_writes(
    app: &AppState,
    ccx: &Arc<AMutex<AtCommandsContext>>,
    tool_catalog: &refact_runtime_api::ToolCatalogSnapshot,
    allowed_tools: &[String],
    thread: &refact_chat_api::ThreadParams,
) -> ScriptWritePolicy {
    let mut authorized = std::collections::HashSet::new();
    let (supervised, task_meta) = {
        let context = ccx.lock().await;
        (
            context.requires_native_edit_scope(),
            context.task_meta.clone(),
        )
    };
    for tool in tool_catalog.index.tools.iter().filter(|tool| {
        matches!(
            tool.source.source_type,
            crate::tools::tools_description::ToolSourceType::Builtin
        ) && crate::chat::tools::is_file_mutation_tool(&tool.name)
    }) {
        if crate::python_tool::dispatcher::authorize_tool(
            ccx,
            Some(tool_catalog),
            allowed_tools,
            &tool.name,
        )
        .await
        .is_ok()
        {
            authorized.insert(tool.name.clone());
        }
    }
    let rules = script_mode_confirm_rules(app, thread).await;
    if supervised
        || has_task_edit_scope(app, task_meta.as_ref().or(thread.task_meta.as_ref())).await
    {
        return ScriptWritePolicy {
            editing_tools: authorized_editing_alternatives(&authorized, &rules),
            ..Default::default()
        };
    }
    let mut thread = thread.clone();
    thread.auto_approve_dangerous_commands &=
        crate::agents::approval::dangerous_confirmation_enabled(app, &thread.id).await;
    script_write_policy(&authorized, &rules, &thread, allowed_tools)
}

async fn has_task_edit_scope(app: &AppState, task: Option<&refact_chat_api::TaskMeta>) -> bool {
    let Some(task) = task.filter(|task| task.role == "agents") else {
        return false;
    };
    let Some(card_id) = &task.card_id else {
        return false;
    };
    let Ok(board) = crate::tasks::storage::load_board(app.gcx.clone(), &task.task_id).await else {
        return true;
    };
    let Some(card) = board.get_card(card_id) else {
        return false;
    };
    use crate::agents::path_scope::{narrow, scope_for_mode};
    use crate::tasks::types::ScopeGuardMode;
    if matches!(card.scope_guard_mode, ScopeGuardMode::Off) {
        return false;
    }
    let declared = scope_for_mode(
        card.scope_guard_mode,
        &card.target_files,
        &crate::file_activity::settings(),
    );
    let is_restricted = |scope: &crate::agents::path_scope::PathScope| {
        scope.is_enforced()
            || (matches!(card.scope_guard_mode, ScopeGuardMode::Reject) && scope.entries.is_some())
    };
    app.agent_executions
        .accepted_path_scope(&format!("{}/{card_id}", task.task_id))
        .map_or_else(
            || is_restricted(&declared),
            |accepted| is_restricted(&narrow(&accepted, &declared)),
        )
}

pub(crate) async fn mode_confirm_rules(
    app: &AppState,
    mode: &str,
    model: Option<&str>,
) -> Vec<crate::yaml_configs::customization_types::ToolConfirmRule> {
    use crate::yaml_configs::customization_registry::{get_mode_config, map_legacy_mode_to_id};
    get_mode_config(app.gcx.clone(), map_legacy_mode_to_id(mode), model)
        .await
        .map(|config| config.tool_confirm.rules)
        .unwrap_or_default()
}

async fn script_mode_confirm_rules(
    app: &AppState,
    thread: &refact_chat_api::ThreadParams,
) -> Vec<crate::yaml_configs::customization_types::ToolConfirmRule> {
    mode_confirm_rules(
        app,
        &thread.mode,
        (!thread.model.is_empty()).then_some(thread.model.as_str()),
    )
    .await
}

fn script_write_policy(
    names: &std::collections::HashSet<String>,
    rules: &[crate::yaml_configs::customization_types::ToolConfirmRule],
    thread: &refact_chat_api::ThreadParams,
    allowed_tools: &[String],
) -> ScriptWritePolicy {
    use crate::chat::tools::{
        authorized_by_command_allowlist, compute_final_action, is_file_mutation_tool,
        should_auto_approve_confirmation,
    };
    use crate::yaml_configs::customization_registry::match_tool_confirm_action;
    use refact_tool_api::tool_desc::MatchConfirmDenyResult;

    let editors = names.iter().filter(|name| is_file_mutation_tool(name));
    let is_auto = |name: &str| {
        let mode_action = match_tool_confirm_action(rules, name);
        // A valid call that changes a file starts with CONFIRMATION in the native built-ins.
        // PASS on malformed edit arguments is not authority to authorize unparsed script IO.
        compute_final_action(
            &MatchConfirmDenyResult::CONFIRMATION,
            mode_action.as_deref(),
            should_auto_approve_confirmation(thread, name)
                || authorized_by_command_allowlist(allowed_tools, name, name),
            name,
        ) == "auto"
    };
    let fallback = editors.clone().next().is_some() && editors.clone().all(|name| is_auto(name));
    let by_tool = |name| {
        if names.contains(name) {
            is_auto(name)
        } else {
            fallback
        }
    };
    ScriptWritePolicy {
        create: by_tool("create_textdoc"),
        update: by_tool("update_textdoc"),
        delete: by_tool("rm"),
        rename: by_tool("mv"),
        editing_tools: authorized_editing_alternatives(names, rules),
    }
}

fn script_read_only(policy: &ScriptWritePolicy) -> bool {
    !(policy.create || policy.update || policy.delete || policy.rename)
}

fn authorized_editing_alternatives(
    names: &std::collections::HashSet<String>,
    rules: &[crate::yaml_configs::customization_types::ToolConfirmRule],
) -> Vec<String> {
    let mut tools = names
        .iter()
        .filter(|name| {
            crate::chat::tools::is_file_mutation_tool(name)
                && crate::yaml_configs::customization_registry::match_tool_confirm_action(
                    rules, name,
                )
                .as_deref()
                    != Some("deny")
        })
        .cloned()
        .collect::<Vec<_>>();
    tools.sort_unstable();
    tools
}

fn configure_script_writes(
    rules: &mut PathDenyRules,
    policy: ScriptWritePolicy,
    scope: ScriptWriteScope,
) {
    rules.read_only = script_read_only(&policy).then(|| {
        let remedy = if policy.editing_tools.is_empty() {
            "this chat has no editing tools; ask the user or switch to a mode with editing tools"
                .into()
        } else {
            format!(
                "use an authorized editing tool ({}) for approval",
                policy.editing_tools.join(", ")
            )
        };
        format!(
            "direct Python write did not auto-approve; {remedy}; ARTIFACTS_DIR remains writable"
        )
    });
    rules.write_policy = Some(policy);
    rules.write_scope = Some(scope);
}

pub(crate) async fn prompt_thread(
    app: &AppState,
    chat_id: &str,
    mode: &str,
) -> refact_chat_api::ThreadParams {
    let session = app.chat.sessions.read().await.get(chat_id).cloned();
    if let Some(session) = session {
        let mut thread = session.lock().await.thread.clone();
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

pub(crate) async fn prompt_tool_names(
    app: &AppState,
    names: &std::collections::HashSet<String>,
    thread: &refact_chat_api::ThreadParams,
) -> std::collections::HashSet<String> {
    let rules = script_mode_confirm_rules(app, thread).await;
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

fn native_platform() -> refact_python_kernel::hostfs::Platform {
    if cfg!(windows) {
        refact_python_kernel::hostfs::Platform::Windows
    } else {
        refact_python_kernel::hostfs::Platform::Unix
    }
}
fn python_path(path: &std::path::Path, platform: refact_python_kernel::hostfs::Platform) -> String {
    refact_python_kernel::hostfs::virtual_path(path, platform)
}

fn protect_custom_configuration(
    write: &mut PathDenyRules,
    read: &mut Vec<std::path::PathBuf>,
    secrets: &str,
    integrations: &str,
) {
    for name in [secrets, integrations]
        .into_iter()
        .filter(|name| !name.is_empty())
    {
        let path = crate::files_correction::canonical_path(name);
        write.files.push(path.clone());
        read.push(path);
    }
}
