use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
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
    python_tool::{
        CallSink, NestedDispatcher, NestedDispatchConfig, ProjectSettingsRead,
        workspace::PythonWorkspace,
    },
    tools::tools_description::Tool,
};

pub(crate) use refact_lsp::tools::tool_python::{
    mode_confirm_rules, prompt_tool_names_in_scope, script_mode_confirm_rules, RecoveryAction,
    ToolPython, DETACH, INVOCATION,
};
#[cfg(test)]
use refact_lsp::tools::tool_python::{prompt_thread, Invocation};
#[cfg(test)]
use crate::tools::tools_description::ToolDesc;

async fn recover_python(
    app: &AppState,
    chat: &str,
    id: &str,
    root: std::path::PathBuf,
    policy: ProjectSettingsRead<'_>,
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
    let workspace = PythonWorkspace::for_chat_with_policy(app, chat, policy).await?;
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
    lease.stop_worker_for_recovery().await?;
    lease
        .ensure_ready_with_policy(app, true, root, policy)
        .await?;
    lease.remember_reset_reason(Some("hard restart requested".into()));
    lease.remember_restored(false);
    Ok(())
}

// Count completions independently of preview eviction. A missing finish notification
// is not evidence that the call was cancelled.
#[derive(Default)]
struct CallCounts {
    ok: u32,
    failed: u32,
    denied: u32,
    cancelled: u32,
    shutdown_ok: u32,
}

impl CallCounts {
    fn finish(&mut self, status: refact_chat_api::PythonCallStatus, tool: &str) {
        use refact_chat_api::PythonCallStatus::*;
        match status {
            Ok => {
                self.ok += 1;
                self.shutdown_ok += u32::from(tool == "engine.system.shutdown");
            }
            Failed => self.failed += 1,
            Denied => self.denied += 1,
            Cancelled => self.cancelled += 1,
            Running => {}
        }
    }

    fn totals(&self, total: u32, shutdown_dropped: bool) -> Value {
        let dropped = if shutdown_dropped {
            self.shutdown_ok
        } else {
            0
        };
        json!({
            "ok": self.ok - dropped, "failed": self.failed, "denied": self.denied,
            "cancelled": self.cancelled + dropped,
            "incomplete": total.saturating_sub(self.ok + self.failed + self.denied + self.cancelled),
        })
    }
}

#[derive(Default)]
struct CallLog {
    preview: Vec<PythonCallRecord>,
    counts: CallCounts,
}

impl CallLog {
    fn finish(&mut self, record: &PythonCallRecord) {
        self.counts.finish(record.status, &record.tool);
        if let Some(old) = self.preview.iter_mut().find(|call| call.seq == record.seq) {
            *old = record.clone();
        }
    }

    fn take_final(&mut self) -> Self {
        let mut snapshot = std::mem::take(self);
        for call in &mut snapshot.preview {
            if call.duration_ms.is_none() {
                call.status = refact_chat_api::PythonCallStatus::Cancelled;
                snapshot.counts.finish(call.status, &call.tool);
                call.summary = "Python run ended before the nested call completed".into();
                call.duration_ms =
                    Some(crate::agents::approval::now_ms().saturating_sub(call.started_at_ms));
            }
        }
        snapshot
    }
}

struct Progress {
    app: AppState,
    chat: String,
    call: String,
    run: String,
    goal_execution: Option<Arc<crate::chat::goal_execution::GoalExecution>>,
    calls: Mutex<CallLog>,
    changed_files: Mutex<indexmap::IndexSet<refact_chat_api::PythonChangedFile>>,
    updates: tokio::sync::mpsc::UnboundedSender<PythonRunUpdate>,
}
impl Progress {
    async fn update(&self, update: PythonRunUpdate) {
        let apply = |session: &mut crate::chat::types::ChatSession| {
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
        };
        if let Some(pin) = self.goal_execution.as_ref() {
            let _ = pin.with_live(&self.app, apply).await;
        } else if let Some(session) = self.app.chat.sessions.read().await.get(&self.chat).cloned() {
            apply(&mut *session.lock().await);
        }
    }
}
impl CallSink for Progress {
    fn call_started(&self, record: &PythonCallRecord) {
        let mut calls = self.calls.lock().unwrap();
        calls.preview.push(record.clone());
        if calls.preview.len() > 200 {
            calls.preview.remove(0);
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
        self.calls.lock().unwrap().finish(record);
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
    goal_execution: Option<Arc<crate::chat::goal_execution::GoalExecution>>,
    armed: bool,
}
/// Releases what the built-in namespaces hold for a run once its calls are over: held desktop
/// input first, then the run's feeds and workflow progress, telling the chat when progress
/// ended.
async fn release_run_resources(app: &AppState, chat: &str, run: &str, abandoned: bool) {
    refact_lsp::desktop::semantic::release_held(&app.runtime.desktop, chat).await;
    if abandoned {
        app.runtime.feeds.abandon_run(chat, run);
    } else {
        app.runtime.feeds.end_run(chat, run);
    }
    if app.runtime.automation.end_run(chat, run) {
        refact_lsp::automation::notify(app, chat).await;
    }
}
/// [`release_run_resources`] once: after the run's nested calls finished or were cancelled, at
/// the latest when the run is dropped.
struct RunResources {
    app: AppState,
    chat: String,
    run: String,
    open: bool,
    lease: Option<crate::python_tool::registry::SessionLease>,
    pending: HashMap<u32, tokio::task::JoinHandle<crate::python_tool::NestedOutcome>>,
}
impl RunResources {
    async fn release(&mut self) {
        if self.open {
            release_run_resources(&self.app, &self.chat, &self.run, false).await;
            self.open = false;
        }
    }
}
impl Drop for RunResources {
    fn drop(&mut self) {
        if !std::mem::take(&mut self.open) {
            return;
        }
        let (app, chat, run) = (self.app.clone(), self.chat.clone(), self.run.clone());
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let lease = self.lease.take();
            let pending = std::mem::take(&mut self.pending);
            self.app
                .runtime
                .automation
                .track_cleanup(handle.spawn(async move {
                    for task in pending.into_values() {
                        tokio::select! {
                            _ = task => {},
                            _ = app.gcx.shutdown.cancelled() => break,
                            _ = app.runtime.tool_jobs.scopes.shutdown_requested() => break,
                        }
                    }
                    release_run_resources(&app, &chat, &run, true).await;
                    drop(lease);
                }));
        }
    }
}
impl RunCleanup {
    async fn finish(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        if self.goal_execution.is_none() {
            self.app
                .python_tool
                .detached
                .lock()
                .unwrap()
                .remove(&(self.chat.clone(), self.call.clone()));
        }
        let run = self.run.clone();
        let cleanup = |session: &mut crate::chat::types::ChatSession| {
            session
                .runtime
                .python_runs
                .retain(|item| item.run_id != run);
        };
        if let Some(pin) = self.goal_execution.as_ref() {
            let _ = pin.with_owner_cleanup(&self.app, cleanup).await;
        } else if let Some(session) = self.app.chat.sessions.read().await.get(&self.chat).cloned() {
            cleanup(&mut *session.lock().await);
        }
    }
}
impl Drop for RunCleanup {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        if self.goal_execution.is_none() {
            self.app
                .python_tool
                .detached
                .lock()
                .unwrap()
                .remove(&(self.chat.clone(), self.call.clone()));
        }
        let app = self.app.clone();
        let chat = self.chat.clone();
        let run = self.run.clone();
        let goal_execution = self.goal_execution.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            self.app
                .runtime
                .automation
                .track_cleanup(handle.spawn(async move {
                    let cleanup = |session: &mut crate::chat::types::ChatSession| {
                        session
                            .runtime
                            .python_runs
                            .retain(|item| item.run_id != run);
                    };
                    if let Some(pin) = goal_execution {
                        let _ = pin.with_owner_cleanup(&app, cleanup).await;
                    } else if let Some(session) = app.chat.sessions.read().await.get(&chat).cloned()
                    {
                        cleanup(&mut *session.lock().await);
                    }
                }));
        }
    }
}
/// Running a call of core's [`ToolPython`]: [`crate::install`] makes core forward
/// `Tool::tool_execute` here.
#[async_trait]
pub(crate) trait ExecutePython {
    async fn execute_python(
        &mut self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        id: &String,
        args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String>;
}

#[async_trait]
impl ExecutePython for ToolPython {
    async fn execute_python(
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
        let code = if RecoveryAction::from_args(args).is_some() {
            if args.len() != 1 {
                return Err("Python recovery accepts only the action argument".into());
            }
            None
        } else {
            Some(
                args.get("code")
                    .and_then(Value::as_str)
                    .ok_or("Invalid Python arguments: provide code or action")?,
            )
        };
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
        // The turn this call runs in owns its settings notices, including a detached run's.
        let invocation = INVOCATION.try_with(Clone::clone).ok();
        let goal_execution = invocation
            .as_ref()
            .and_then(|value| value.goal_execution.clone());
        let notice_owner = crate::chat::recovery::SettingsNoticeOwner::of_chat(&app, &chat)
            .await
            .map(|owner| owner.in_attempt(goal_execution.clone()));
        let binding = {
            let context = ccx.lock().await;
            refact_chat_api::ThreadParams {
                id: chat.clone(),
                root_chat_id: Some(context.root_chat_id.clone()),
                admission_scope: context
                    .subchat_scope
                    .as_ref()
                    .map(|scope| scope.to_admission()),
                ..Default::default()
            }
        };
        let (root, workspace_folders) =
            crate::python_tool::python_execution_project(&app, &binding, scope.clone()).await?;
        let policy = ProjectSettingsRead::for_python_turn(notice_owner.as_ref());
        let settings = policy.resolve(&app, &root).await?;
        let Some(code) = code else {
            recover_python(&app, &chat, id, root, policy, &execution_cancellation).await?;
            let text = "Python worker restarted. Variables were cleared; artifacts were kept.";
            return Ok((
                false,
                vec![ContextEnum::ChatMessage(ChatMessage {
                    role: "tool".into(),
                    tool_call_id: id.clone(),
                    tool_failed: Some(false),
                    content: ChatContent::SimpleText(text.into()),
                    ..Default::default()
                })],
            ));
        };
        let run = format!("{:08x}", rand::random::<u32>());
        let guard = app.python_tool.register_run_with_token(
            &chat,
            id,
            &run,
            execution_cancellation.child_token(),
        );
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
        let workspace = PythonWorkspace::for_chat_with_policy(&app, &chat, policy).await?;
        workspace.ensure_dirs().await?;
        let parent_artifacts =
            crate::python_tool::workspace::parent_artifacts_with_policy(&app, &chat, policy).await;
        let permit = app
            .python_tool
            .registry
            .run_publication_permit()
            .ok_or("Python run storage is busy; try again after current runs publish")?;
        let mut start = lease
            .ensure_ready_with_policy(
                &app,
                args.get("restart") == Some(&Value::Bool(true)),
                root.clone(),
                policy,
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
        let started = crate::agents::approval::now_ms();
        let requested_background = args.get("run_in_background") == Some(&Value::Bool(true));
        let foreground_only = INVOCATION.try_with(|i| i.foreground).unwrap_or(false);
        let background = requested_background && !foreground_only;
        let code = code.to_owned();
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
        let child_ceiling = ccx.lock().await.child_tool_ceiling.clone();
        let pure =
            crate::python_tool::catalog_binding::python_only(&thread, child_ceiling.as_ref());
        let llm_allowed =
            crate::python_tool::catalog_binding::llm_allowed(&thread, child_ceiling.as_ref());
        let llm_enabled = llm_allowed && settings.python_max_llm_calls > 0;
        let mut options =
            crate::python_tool::catalog_binding::BindOptions::for_run(app.gcx.clone(), &settings)
                .await;
        options.llm &= llm_allowed;
        let tools_restricted =
            crate::tools::tools_list::python_engine_hidden_with(&app, &chat, &allowed_tools).await;
        options.engine &= child_ceiling
            .as_ref()
            .is_none_or(|policy| matches!(policy, crate::subchat::ToolsPolicy::All))
            && !tools_restricted;
        // `desktop` and `feeds` need an unrestricted chat, as `engine()` does.
        let facades_allowed = !tools_restricted
            && crate::python_tool::catalog_binding::facades_allowed(
                &thread,
                &allowed_tools,
                child_ceiling.as_ref(),
            );
        let skill_tools = if pure {
            crate::python_tool::skill_tools::RunSkillTools::default()
        } else {
            crate::python_tool::skill_tools::RunSkillTools::bind(
                crate::python_tool::skill_tools::Authority {
                    app: &app,
                    ccx: &ccx,
                    chat: &chat,
                    catalog: Some(&tool_catalog),
                    allowed_tools: &allowed_tools,
                    project: &root,
                    run_model: &model,
                },
            )
            .await
        };
        let descriptions = &tool_catalog.index.tools;
        let catalog_scope = tool_catalog
            .mode_scope
            .as_ref()
            .map(crate::yaml_configs::mode_scope::ModeScope::from_catalog);
        let names = descriptions.iter().map(|tool| tool.name.clone()).collect();
        let mut names =
            prompt_tool_names_in_scope(&app, &names, &thread, catalog_scope.as_ref()).await;
        // Python is the fixed native entry point, even if the host-tool mode denies everything.
        names.insert(refact_python_catalog::PYTHON_TOOL_NAME.to_owned());
        if !crate::tools::tools_list::chat_has_parent_agent(&app, &chat).await {
            names.remove("progress_report");
        }
        if let Some(session) = app.chat.sessions.committed_session(&chat) {
            let session = session.lock().await;
            names.retain(|name| {
                name == refact_python_catalog::PYTHON_TOOL_NAME || session.skill_allows_tool(name)
            });
        }
        let mut effective = crate::python_tool::catalog_binding::effective_tools(
            &thread,
            descriptions,
            tool_catalog.index.mcp_lazy_mode,
            &(allowed_tools.clone(), child_ceiling),
            options,
        );
        // Keep known restricted calls on the normal audited denial path without advertising them.
        effective.native.retain(|name| names.contains(name));
        effective
            .python
            .functions
            .retain(|function| names.contains(&function.tool_name));
        effective
            .python
            .helpers
            .retain(|function| match function.tool_name.as_str() {
                "mcp_search" => names.contains("mcp_tool_search"),
                "mcp_call" => names.contains("mcp_call"),
                refact_python_catalog::RUN_HELPER => {
                    names.contains(refact_python_catalog::RUN_TOOL)
                }
                _ => true,
            });
        // Built-in namespaces follow the final offer: `browser` the visible `chrome` function,
        // `desktop` and `feeds` an unrestricted chat.
        effective.python.bind_facade_helpers(facades_allowed);
        let catalog = if pure {
            effective.python.clone()
        } else {
            let mut catalog = crate::python_tool::catalog_binding::catalog_with_options(
                descriptions,
                tool_catalog.index.mcp_lazy_mode && thread.allow_mcp_tools,
                options,
            );
            catalog.functions.retain(|function| {
                descriptions.iter().any(|tool| {
                    tool.name == function.tool_name
                        && crate::python_tool::catalog_binding::family_allows(&thread, tool)
                })
            });
            skill_tools.project_catalog(&mut effective.python);
            skill_tools.project_catalog(&mut catalog);
            crate::ext::lent_skills::bind_short_names(&mut catalog, descriptions);
            // Bind exactly the namespace host calls discovery offers; dispatch checks them here.
            catalog
                .helpers
                .retain(|function| !refact_python_catalog::is_facade_helper(&function.py_name));
            catalog.helpers.extend(
                effective
                    .python
                    .helpers
                    .iter()
                    .filter(|function| refact_python_catalog::is_facade_helper(&function.py_name))
                    .cloned(),
            );
            catalog
        };
        let inventory = effective.inventory();
        let discovery_catalog = effective.python;
        let facade_roots = discovery_catalog.facade_roots();
        let catalog = Arc::new(catalog);
        let engine_state = catalog
            .resolve(refact_python_catalog::ENGINE_HELPER)
            .is_some()
            .then(|| Arc::new(crate::python_tool::engine_fns::EngineRunState::new()));
        let llm_budget = llm_enabled.then(|| {
            Arc::new(crate::python_tool::llm::LlmBudget::new(
                settings.python_max_llm_calls,
                settings.python_max_llm_tokens,
            ))
        });
        let write_policy = if pure {
            ScriptWritePolicy::default()
        } else {
            script_writes(&app, &ccx, &tool_catalog, &allowed_tools, &thread).await
        };
        let read_only = script_read_only(&write_policy);
        let (mut deny_write, mut deny_read) =
            protected_paths(&app, &root, scope.as_ref(), &workspace, policy).await;
        #[cfg(test)]
        crate::python_tool::workspace::pause_point(&root, "before_run_privacy").await;
        let privacy = crate::privacy::filename_filter::committed(&app.gcx)?;
        let filename_policy = &privacy.policy;
        #[cfg(test)]
        crate::python_tool::workspace::pause_point(&root, "after_run_privacy").await;
        let managed_worktrees = Some(privacy.registry_roots());
        let filename_filter =
            python_filename_filter(&privacy, &model, scope.as_ref(), managed_worktrees);
        let grep_model = model.clone();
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
                privacy: Some((**filename_policy).clone()),
            },
        );
        let parent_artifacts = if pure {
            deny_read.read_only =
                Some("Python host filesystem access is disabled for this chat".into());
            deny_read.allow_prefixes.clear();
            deny_write.allow_prefixes.clear();
            None
        } else {
            deny_read.allow_prefixes = vec![workspace.dir().to_path_buf()];
            deny_read
                .allow_prefixes
                .extend(parent_artifacts.iter().cloned());
            parent_artifacts
        };

        let snapshot = PythonRunSnapshot {
            tool_call_id: id.clone(),
            run_id: run.clone(),
            status: PythonRunLiveStatus::Running,
            started_at_ms: started,
            calls: vec![],
            stdout_tail: String::new(),
            displays: vec![],
        };
        if let Some(pin) = goal_execution.as_ref() {
            if pin
                .with_live(&app, |session| session.runtime.python_runs.push(snapshot))
                .await
                .is_none()
            {
                return Err("Durable goal attempt lost authority before Python start".into());
            }
        } else if let Some(session) = app.chat.sessions.read().await.get(&chat).cloned() {
            session.lock().await.runtime.python_runs.push(snapshot);
        }
        let mut cleanup = RunCleanup {
            app: app.clone(),
            chat: chat.clone(),
            call: id.clone(),
            run: run.clone(),
            goal_execution: goal_execution.clone(),
            armed: true,
        };
        let mut resources = RunResources {
            app: app.clone(),
            chat: chat.clone(),
            run: run.clone(),
            open: true,
            lease: Some(lease),
            pending: HashMap::new(),
        };
        let lease = resources.lease.as_mut().expect("run owns its lease");
        let (updates, mut updates_rx) = tokio::sync::mpsc::unbounded_channel();
        let progress = Arc::new(Progress {
            app: app.clone(),
            chat: chat.clone(),
            call: id.clone(),
            run: run.clone(),
            goal_execution: goal_execution.clone(),
            calls: Mutex::default(),
            changed_files: Mutex::new(indexmap::IndexSet::new()),
            updates,
        });
        progress
            .update(PythonRunUpdate::Started {
                background,
            })
            .await;
        let dispatcher = Arc::new(
            NestedDispatcher::new(NestedDispatchConfig {
                app: app.clone(),
                ccx: ccx.clone(),
                chat_id: chat.clone(),
                outer_tool_call_id: id.clone(),
                run_id: run.clone(),
                catalog: catalog.clone(),
                thread,
                mode_id: mode,
                // The tool calls a script makes run with the model the turn's catalog and pool are for.
                tool_model_id: match &invocation {
                    Some(invocation) => invocation.model.clone(),
                    None => Some(model.clone()),
                },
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
                engine: engine_state.clone(),
                skill_tools,
                project_root: root.clone(),
                workspace_folders,
                deny_read: deny_read.clone(),
                filename_filter: filename_filter.clone(),
                settings_notice_owner: notice_owner,
            })
            .with_workspace(workspace.clone()),
        );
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
        if !facade_roots.is_empty() {
            globals.push(GlobalBinding {
                name: refact_python_kernel::kernel::FACADES_GLOBAL.into(),
                kind: GlobalKind::Json(json!(facade_roots)),
            });
        }
        let env = if pure {
            Default::default()
        } else {
            let mut errors = vec![];
            let replacements =
                crate::integrations::setting_up_integrations::get_public_vars_for_replacements(
                    app.gcx.clone(),
                    &mut errors,
                )
                .await;
            refact_exec::build_child_env(
                &refact_exec::ExecEnvPolicy::Scrubbed {
                    passthrough: app.gcx.terminal_security_config.env_passthrough.clone(),
                },
                &replacements,
            )
            .into_iter()
            .collect()
        };
        lease.remember_reset_reason(start.reset_reason.clone());
        lease.remember_restored(start.restored);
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
        #[cfg(test)]
        crate::python_tool::workspace::pause_point(&root, "before_feed").await;
        let feed_attempted = configure.is_ok() && !cancel.is_cancelled();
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
        let pending = &mut resources.pending;
        let mut seq = 0u32;
        let mut stdout = String::new();
        let mut stdout_update = String::new();
        let mut last_stdout = tokio::time::Instant::now();
        let mut result_json = Some(String::from("null"));
        let mut result_text = String::new();
        let mut error = Value::Null;
        let mut images = std::collections::BTreeMap::new();
        // Reads that count only if the model finds them in the output.
        let mut for_model = Vec::new();
        let mut last_chrome = (0, None);
        let mut changes = crate::python_tool::run_output::FileRecord::default();
        let mut reads = std::collections::BTreeSet::new();
        let mut usable = true;
        let mut suspended: Option<Vec<u32>> = None;
        let mut detached = false;
        let mut limit_reason: Option<String> = None;
        let mut displays = crate::python_tool::display::DisplayLog::default();
        let deadline =
            tokio::time::Instant::now() + Duration::from_millis(settings.python_max_run_ms);
        app.python_tool.set_run_deadline(&chat, id, deadline);
        let stop = || {
            cancel.is_cancelled()
                || app.gcx.shutdown.is_cancelled()
                || tokio::time::Instant::now() >= deadline
        };
        let run_outcome: Result<&str, String> = async {
            let mut grep_admission = None;
            let (nested_done, mut completed) = tokio::sync::mpsc::unbounded_channel();
            let mut ready = std::collections::HashSet::new();
            Ok(loop {
            if let Err(message) = &feed {
                usable = false;
                lease
                    .discard_worker("worker connection lost; session lost")
                    .await;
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
            let stopped = cancel.is_cancelled() || app.gcx.shutdown.is_cancelled();
            let timed_out = tokio::time::Instant::now() >= deadline;
            if stopped || timed_out {
                cancel.cancel();
                app.python_tool.approvals.cancel_run_requests(&chat, &run);
                if !feed_attempted {
                    usable = feed.is_ok();
                } else if suspended.is_some() {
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
                if !usable {
                    lease
                        .discard_worker(if timed_out {
                            "run timed out; session lost"
                        } else {
                            "run cancelled; session lost"
                        })
                        .await;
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
                    let mut chrome_answer = None;
                    let mut stop = false;
                    let mut reads = Vec::new();
                    for id in suspended.take().unwrap() {
                        ready.remove(&id);
                        let Some(handle) = pending.remove(&id) else {
                            answers.push((id, unknown_call_result(id)));
                            continue;
                        };
                        match handle.await {
                            Ok(o) => {
                                stop |= o.stop_run;
                                if o.record.tool == "chrome" && o.record.seq > last_chrome.0 {
                                    last_chrome = (o.record.seq, None);
                                    chrome_answer = Some((answers.len(), o.browser_project));
                                }
                                if let HostResult::Ok(envelope) = &o.result {
                                    images.extend(image_indexes(envelope).zip(o.images));
                                }
                                if !o.pending_reads.is_empty() {
                                    reads.push((answers.len(), o.pending_reads));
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
                    if stop {
                        cancel.cancel();
                        suspended = Some(vec![]);
                        continue;
                    }
                    while let Some((_, i)) = refact_python_kernel::client::over_frame_result(&answers)
                        .map_err(|e| e.to_string())?
                    {
                        let result = &mut answers[i].1;
                        if let HostResult::Ok(value) = result {
                            *result = match dispatcher.artifact_result(value.take()).await {
                                Ok(handle) => HostResult::Ok(handle),
                                Err(message) => HostResult::Err {
                                    exc_type: "RuntimeError".into(),
                                    message,
                                },
                            };
                        }
                    }
                    if let Some((index, hint)) = chrome_answer {
                        last_chrome.1 = delivered_chrome_hint(&answers[index].1, hint);
                    }
                    reads.retain(|(index, _)| {
                        matches!(&answers[*index].1, HostResult::Ok(value) if value.get("artifact").is_none())
                    });
                    lease
                        .client()
                        .send(KernelCommand::Results {
                            run_id: run.clone(),
                            results: answers,
                        })
                        .await
                        .map_err(|e| e.to_string())?;
                    for (_, observations) in reads {
                        for_model.extend(crate::file_activity::publish_script_reads(observations));
                    }
                }
            }
            let event = tokio::select! {
                biased;
                _ = cancel.cancelled() => continue,
                _ = tokio::time::sleep_until(deadline) => continue,
                _ = app.gcx.shutdown.cancelled() => continue,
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
                            if crate::python_tool::skill_tools::is_skill_helper(&function) {
                                return d.dispatch_skill_tool(n, &function, kwargs, too_large, (line, col)).await;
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
                        sync_helper(&discovery_catalog, &catalog, &inventory, &function, &args, too_large.as_deref())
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
                ClientEvent::Kernel(KernelEvent::GrepRevalidate {
                    run_id,
                    call_id,
                    files,
                }) => {
                    #[cfg(test)]
                    crate::python_tool::workspace::pause_point(&root, "grep_scanned").await;
                    let denied = (grep_admission.take() == Some(call_id) && run_id == run)
                        .then(|| {
                            let scope = scope.as_ref();
                            grep_denied_files(&privacy, &app.gcx, &grep_model, scope, &files)
                        })
                        .flatten();
                    if stop() {
                        suspended = Some(vec![]);
                        continue;
                    }
                    let allowed = denied.is_some();
                    let denied = denied.unwrap_or_default();
                    lease
                        .client()
                        .send(KernelCommand::GrepRevalidated { run_id, call_id, allowed, denied })
                        .await
                        .map_err(|e| e.to_string())?;
                }
                ClientEvent::Kernel(KernelEvent::Stdout {
                    text, ..
                }) => {
                    stdout.push_str(&text);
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
                    changes.renamed(src, dst);
                }
                ClientEvent::Kernel(KernelEvent::WriteCapture {
                    path,
                    original,
                    ..
                }) => {
                    changes.captured(path, original);
                }
                ClientEvent::Kernel(KernelEvent::Fs {
                    op,
                    path,
                    bytes,
                    ..
                }) => {
                    if is_write(&op) {
                        changes.wrote(&op, path, bytes);
                    } else {
                        reads.insert(crate::python_tool::run_output::reported_read_path(path));
                    }
                }
                ClientEvent::Kernel(KernelEvent::CompletedJson { json, .. }) => {
                    result_text = json;
                    result_json = None;
                    break "completed";
                }
                ClientEvent::Kernel(KernelEvent::Completed {
                    value,
                    repr,
                    truncated,
                    ..
                }) => {
                    if truncated {
                        error = json!({"type":"OutputError","message":"Worker returned an incomplete result","traceback":""});
                        break "failed";
                    }
                    let json = serde_json::to_string_pretty(&value).map_err(|e| e.to_string())?;
                    if value.get("__repr__").is_some() && !repr.is_empty() {
                        result_json = Some(json);
                        result_text = repr;
                    } else {
                        result_json = None;
                        result_text = json;
                    }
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
                    error = json!({"type":"MemoryError","message":format!("Worker memory limit exceeded ({rss_bytes} bytes)"),"traceback":""});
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
                    error = json!({"type":"ProtocolError","message":message,"traceback":""});
                    break "failed";
                }
                ClientEvent::Exited {
                    code,
                    stderr_tail,
                } => {
                    usable = false;
                    lease.discard_worker("worker exited; session lost").await;
                    error = json!({"type":"WorkerExited","message":format!("Worker exited {code:?}: {stderr_tail}"),"traceback":""});
                    break "failed";
                }
                _ => {}
            }
            })
        }.await;
        cancel.cancel();
        app.python_tool.approvals.cancel_run_requests(&chat, &run);
        let warning = tokio::time::sleep(Duration::from_secs(5));
        tokio::pin!(warning);
        let mut warned = false;
        while let Some((&call_id, handle)) = pending.iter_mut().next() {
            loop {
                tokio::select! {
                    _ = &mut *handle => break,
                    _ = app.gcx.shutdown.cancelled() => break,
                    _ = app.runtime.tool_jobs.scopes.shutdown_requested() => break,
                    _ = &mut warning, if !warned => {
                        warned = true;
                        tracing::warn!(run_id = %run, "Waiting for cancelled Python nested tasks to finish");
                        announce_stopping(&progress).await;
                    }
                }
            }
            pending.remove(&call_id);
        }
        resources.release().await;
        let mut lease = resources.lease.take().expect("run owns its lease");
        let CallLog {
            preview: mut calls,
            counts,
        } = progress.calls.lock().unwrap().take_final();
        let status = run_outcome?;
        if let Some(reason) = limit_reason {
            start.reset_reason = Some(reason);
        }
        let mut not_saved = None;
        let persisted = if usable {
            match lease.capture_state(&run).await {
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
        calls.sort_by_key(|call| call.seq);
        let budget = (256usize * 1024).saturating_sub(
            calls
                .iter()
                .map(|call| serde_json::to_vec(&call.diffs).map_or(0, |bytes| bytes.len()))
                .sum(),
        );
        let (files, spilled_diffs) = changes.files(&run_dir, budget, |_| true).await?;
        let mut artifacts = vec![];
        for path in changes.paths() {
            if std::path::Path::new(path).starts_with(workspace.artifacts_dir()) {
                if let Ok(m) = tokio::fs::metadata(path).await {
                    if m.is_file() {
                        artifacts.push(json!({"path":path,"bytes":m.len()}));
                    }
                }
            }
        }
        let extra = json!({"schema":1,"run_id":run,"status":status,"background":background||detached,"started_at_ms":started,"finished_at_ms":crate::agents::approval::now_ms(),"workspace_dir":workspace.dir(),"run_dir":run_dir,"calls":calls,"calls_total":seq,"calls_truncated":seq>200,"stdout_preview":crate::python_tool::render::cut(&stdout,4096),"stdout_bytes":stdout.len(),"result_preview":crate::python_tool::render::cut(&result_text,4096),"result_bytes":result_text.len(),"error":error,"files_read":reads,"files_written":files,"artifacts":artifacts,"state":{"restored":start.restored,"reset_reason":start.reset_reason,"persisted":persisted.persisted,"pending":persisted.pending,"bytes":persisted.bytes}});
        let mut extra = extra;
        // Keep the run's limit through post-tool hooks and deferred delivery.
        extra["result_chars_max"] = json!(settings.python_inline_chars());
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
        extra["call_counts"] = counts.totals(seq, shutdown_dropped);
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
        #[cfg(test)]
        let mut summary_error = None;
        let publish: Result<(), String> = async {
            spilled_diffs.map_err(|error| format!("diff sidecar: {error}"))?;
            let data = result_json.as_deref().unwrap_or(&result_text).as_bytes();
            crate::python_tool::workspace::atomic_write(
                &run_dir.join("stdout.txt"),
                stdout.as_bytes(),
            )
            .await
            .map_err(|error| format!("stdout.txt: {error}"))?;
            crate::python_tool::workspace::atomic_write(&run_dir.join("result.json"), data)
                .await
                .map_err(|error| format!("result.json: {error}"))?;
            crate::python_tool::workspace::write_terminal_run_json(
                &run_dir,
                &serde_json::to_vec_pretty(&run_meta).map_err(|error| error.to_string())?,
            )
            .await
            .map_err(|error| format!("run.json: {error}"))?;
            failed_run.disarm();
            let summary =
                serde_json::to_vec(&crate::python_tool::workspace::run_summary(&run_meta));
            let written = match summary {
                Ok(bytes) => {
                    crate::python_tool::workspace::atomic_write(
                        &run_dir.join(crate::python_tool::workspace::RUN_SUMMARY_FILE),
                        &bytes,
                    )
                    .await
                }
                Err(error) => Err(error.to_string()),
            };
            if let Err(error) = written {
                tracing::warn!(%error, run_id = %run, "Python run summary was not saved");
                #[cfg(test)]
                {
                    summary_error = Some(format!("summary.json: {error}"));
                }
            }
            Ok(())
        }
        .await;
        if let Err(error) = &publish {
            tracing::warn!(%error, run_id = %run, "Python run files were not saved");
        }
        let output_app = app.clone();
        let output_workspace = workspace.clone();
        let output_chat = chat.clone();
        let quota = settings.python_disk_quota_bytes;
        tokio::spawn(async move {
            let _permit = permit;
            let _ = output_workspace.enforce_quota(quota).await;
            drop(active_path);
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
        cleanup.finish().await;
        let mut notices = String::new();
        if shutdown_dropped {
            notices.push_str(&format!(
                "The approved engine shutdown was not performed because the run ended {status}.\n"
            ));
        }
        if requested_background && foreground_only {
            notices.push_str("Background runs are not available in this chat.\n");
        }
        let display_text = displays.model_text();
        let text = crate::python_tool::render::render(
            &result_text,
            &stdout,
            &extra,
            &notices,
            &display_text,
        );
        let mut message = ChatMessage {
            role: "tool".into(),
            tool_call_id: id.clone(),
            content: ChatContent::SimpleText(text),
            tool_failed: Some(status != "completed"),
            pending_reads: for_model,
            ..Default::default()
        };
        if !images.is_empty() {
            let mut parts = vec![crate::call_validation::MultimodalElement {
                m_type: "text".into(),
                m_content: message.content.content_text_only(),
            }];
            parts.extend(images.into_values());
            message.content = ChatContent::Multimodal(parts);
        }
        message.extra.insert("python".into(), extra);
        if let ("completed", (_, Some(hint))) = (status, last_chrome) {
            if live_project_tab(&hint) {
                message.extra.insert("browser_project".into(), hint);
            }
        }
        #[cfg(test)]
        if let Some(error) = publish.err().or(summary_error) {
            message
                .extra
                .insert("sidecar_publication_error".into(), json!(error));
        }
        if let Some(engine) = &engine_state {
            engine.attach_mail_receipts(&mut message.extra);
            engine.send_requested_shutdown_when_stored(&app, &chat, &run);
        }
        Ok((false, vec![ContextEnum::ChatMessage(message)]))
    }
}
pub(crate) fn engine_shutting_down(app: &AppState) -> bool {
    app.gcx.shutdown_flag.load(Ordering::Acquire) || app.runtime.tool_jobs.scopes.is_shutdown()
}

async fn announce_stopping(progress: &Progress) {
    let running: Vec<PythonCallRecord> = {
        let mut calls = progress.calls.lock().unwrap();
        calls
            .preview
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
        KernelEvent::CompletedJson {
            run_id, ..
        }
        | KernelEvent::Completed {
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
        } => Some(run_id),
        _ => None,
    }
}
// Rejected images have null indexes in the envelope and no corresponding attachment.
fn image_indexes(envelope: &Value) -> impl Iterator<Item = u64> + '_ {
    envelope["images"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|reference| reference["index"].as_u64())
}

fn delivered_chrome_hint(result: &HostResult, hint: Option<Value>) -> Option<Value> {
    hint.filter(|_| matches!(result, HostResult::Ok(value) if value["ok"] == true))
}

fn live_project_tab(hint: &Value) -> bool {
    use crate::integrations::browser_runtime::{project_browser, runtime_owner_record};
    let (Some(runtime), Some(tab)) = (hint["runtime_id"].as_str(), hint["tab_id"].as_str()) else {
        return false;
    };
    if hint["open_browser_tab"] != true {
        return false;
    }
    #[cfg(test)]
    if let Ok(live) = LIVE_BROWSER_TAB.try_with(|live| live.load(Ordering::Acquire)) {
        return runtime == "runtime" && live;
    }
    runtime_owner_record(runtime).is_some_and(|owner| {
        owner
            .attached_chat_id()
            .as_deref()
            .is_some_and(project_browser::is_project_owner_id)
            && owner.has_tab(tab)
            && owner.is_current_generation()
    })
}

fn unknown_call_result(id: u32) -> HostResult {
    HostResult::Err {
        exc_type: "RuntimeError".into(),
        message: format!("Unknown host call id {id}"),
    }
}
#[cfg(test)]
tokio::task_local! {
    static FAIL_AFTER_FEED: bool;
    static LIVE_BROWSER_TAB: Arc<AtomicBool>;
}
pub(crate) fn is_write(op: &str) -> bool {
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
    calls: &refact_python_catalog::PythonCatalog,
    inventory: &crate::python_tool::catalog_binding::ToolInventory,
    function: &str,
    args: &Value,
    too_large: Option<&str>,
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
        "tools" if a.is_some_and(|a| a.is_empty()) => Some(json!(inventory.python)),
        refact_python_catalog::AVAILABLE_TOOLS_HELPER if a.is_some_and(|a| a.is_empty()) => {
            Some(json!(inventory))
        }
        "help" if a.is_some_and(|a| a.is_empty() || (a.len() == 1 && a[0].is_null())) => {
            Some(Value::String(catalog.help_index(usize::MAX)))
        }
        "help" => arg
            .map(|name| {
                // The namespaces' docs live in their embedded files; only offered ones answer.
                refact_python_kernel::kernel::facade_help(&catalog.facade_roots(), name)
                    .or_else(|| catalog.help_text(name))
                    .or_else(|| catalog.help_text(&listed_name(catalog, calls, name)?))
                    .unwrap_or_else(|| {
                        format!(
                            "No help entry for {name:?}; help() lists the names and topics this \
                             session offers."
                        )
                    })
            })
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

/// The name in `catalog` of a function that `calls` also knows by a shorter one.
fn listed_name(
    catalog: &refact_python_catalog::PythonCatalog,
    calls: &refact_python_catalog::PythonCatalog,
    short: &str,
) -> Option<String> {
    let name = short.trim_end_matches('?');
    let tool = &calls.resolve(name)?.tool_name;
    let mut functions = catalog.functions.iter();
    let listed = functions.find(|function| function.tool_name == *tool)?;
    Some(format!("{}{}", listed.py_name, &short[name.len()..]))
}

fn python_filename_filter(
    privacy: &crate::privacy::filename_filter::FilenameSnapshot,
    model_id: &str,
    scope: Option<&refact_worktrees::scope::ExecutionScope>,
    managed_worktrees: Option<&[std::path::PathBuf]>,
) -> Option<FilenameFilterSnapshot> {
    let enabled = privacy.policy.filename_filter_enabled();
    // The same refusals as the provider audit, each evaluated on its own.
    let refused = privacy.active_refusals();
    if !enabled && managed_worktrees.is_none() && refused.is_empty() {
        return None;
    }
    let mut roots = privacy.roots().to_vec();
    let worktree = scope.map(|scope| {
        let effective = scope.effective_root().to_path_buf();
        let source = scope.source_workspace_root().to_path_buf();
        let copied = scope.in_main_checkout(&effective);
        let copied = copied.unwrap_or_else(|| source.clone());
        roots.extend([effective.clone(), source]);
        (effective, copied)
    });
    roots.sort();
    roots.dedup();
    // Ship the same verified roots the provider maps from. Other spellings of the cache
    // identify managed paths but do not establish a registered checkout.
    let aliases = privacy
        .mappings()
        .iter()
        .map(|m| (m.root.clone(), m.copy_of.clone()))
        .collect();
    Some(FilenameFilterSnapshot {
        policy: if enabled {
            (*privacy.policy).clone()
        } else {
            Default::default()
        },
        destination: crate::privacy::records::provider_destination(model_id),
        roots,
        worktree,
        aliases,
        unavailable_projects: Vec::new(),
        refused,
        managed_worktrees: managed_worktrees
            .map(|roots| roots.to_vec())
            .unwrap_or_default(),
    })
}

/// The scanned grep files that the current committed rules no longer allow, or `None` when
/// the current rules are unavailable. Unchanged rules and inputs need no second look.
fn grep_denied_files(
    captured: &crate::privacy::filename_filter::FilenameSnapshot,
    gcx: &crate::global_context::GlobalContext,
    model_id: &str,
    scope: Option<&refact_worktrees::scope::ExecutionScope>,
    files: &[std::path::PathBuf],
) -> Option<Vec<std::path::PathBuf>> {
    let live = crate::privacy::filename_filter::committed(gcx).ok()?;
    let (current, previous) = (&live.policy, &captured.policy);
    if live.same_matching_inputs(captured)
        && current.filename_filter_enabled() == previous.filename_filter_enabled()
        && (!current.filename_filter_enabled()
            || (current.blocked == previous.blocked && current.zones == previous.zones))
    {
        return Some(Vec::new());
    }
    let Some(snapshot) =
        python_filename_filter(&live, model_id, scope, Some(live.registry_roots()))
    else {
        return Some(Vec::new());
    };
    let filter = refact_python_kernel::hostfs::FilenameFilter::new(&snapshot).ok()?;
    Some(
        files
            .iter()
            .filter(|file| !filter.allows(file))
            .cloned()
            .collect(),
    )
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
    scope: Option<&refact_worktrees::scope::ExecutionScope>,
    workspace: &PythonWorkspace,
    policy: ProjectSettingsRead<'_>,
) -> (PathDenyRules, PathDenyRules) {
    let gcx = &app.gcx;
    let ext = crate::ext::config_dirs::get_ext_dirs(app.clone()).await;
    // The project may be in a subfolder of its worktree.
    let mut own = vec![root.to_path_buf()];
    own.extend(scope.map(|scope| scope.project_dir()));
    own.dedup();
    let mut paths = Vec::new();
    for root in &own {
        paths.extend(crate::tools::file_edit::auxiliary::protected_config_locations(gcx, root));
    }
    let mut roots = gcx
        .documents_state
        .workspace_folders
        .lock()
        .unwrap()
        .clone();
    roots.extend(own.iter().cloned());
    for root in &roots {
        paths.push(root.join(".refact/hooks.yaml"));
    }
    let mut deny_write = PathDenyRules {
        prefixes: ext
            .global_dirs
            .into_iter()
            .chain(ext.installed_dirs)
            .chain(ext.project_dirs)
            .chain(
                own.iter()
                    .flat_map(|root| [root.join(".claude"), root.join(".refact")]),
            )
            .chain([workspace.dir().to_owned()])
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
    if let Some(parent) = crate::python_tool::workspace::parent_artifacts_with_policy(
        app,
        &workspace.chat_id(),
        policy,
    )
    .await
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
    let Some(rules) = script_mode_confirm_rules(app, thread).await else {
        // A mode removed or out of reach after its tools were authorized: scripts stay read-only.
        return ScriptWritePolicy::default();
    };
    if supervised
        || has_task_edit_scope(app, task_meta.as_ref().or(thread.task_meta.as_ref())).await
    {
        return ScriptWritePolicy {
            editing_tools: authorized_editing_alternatives(&authorized, &rules),
            ..Default::default()
        };
    }
    let mut thread = thread.clone();
    if thread.auto_approve_dangerous_commands {
        thread.auto_approve_dangerous_commands =
            crate::agents::approval::dangerous_confirmation_enabled(app, &thread.id).await;
    }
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
