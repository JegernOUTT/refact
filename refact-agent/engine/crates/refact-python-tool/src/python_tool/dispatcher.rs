use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc,
};
use std::time::Instant;

use refact_chat_api::{
    PythonCallApproval, PythonCallRecord, PythonCallStatus, PythonChangedFile, ThreadParams,
};
use refact_python_catalog::PythonCatalog;
use refact_python_kernel::protocol::HostResult;
use refact_runtime_api::{ToolCatalogSnapshot, TurnToolPool};
use serde_json::{json, Value};
use tokio::sync::{Mutex as AMutex, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::app_state::AppState;
use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::{ChatMessage, ChatToolCall, MultimodalElement};
use crate::chat::tools::{
    check_tools_confirmation_reporting_auto, execute_tools, is_editing_tool, ExecuteToolsOptions,
    GuiDirectResult, ToolCallApprovals,
};
use crate::ext::hooks::HookEvent;
use crate::ext::hooks_runner::{
    get_project_dir_string, revalidate_rewritten_tool_call, run_control_hooks, ControlVerdict,
    HookPayload,
};
use super::approvals::{ApprovalAsk, ApprovalOutcome};
use super::workspace::PythonWorkspace;
use super::envelope::{
    build_envelope, can_capture_gui_native_result, gui_native_result, preview, retain_changed_files,
};

pub trait CallSink: Send + Sync {
    fn call_started(&self, record: &PythonCallRecord);
    fn call_finished(&self, record: &PythonCallRecord);
    fn note_changed_files(&self, _files: &[PythonChangedFile]) {}
}

/// Supply the outer tool's trusted context and the session's thread/catalog snapshot.
/// Approvals use `ccx`; execution freezes its call-specific approval into an abort-isolated context.
pub struct NestedDispatchConfig {
    pub app: AppState,
    pub ccx: Arc<AMutex<AtCommandsContext>>,
    pub chat_id: String,
    pub outer_tool_call_id: String,
    pub run_id: String,
    pub catalog: Arc<PythonCatalog>,
    pub thread: ThreadParams,
    pub mode_id: String,
    pub model_id: Option<String>,
    /// The model the turn's catalog and pool are for: the tool calls a script makes are checked
    /// and run with it. `model_id` stays the chat's, for the script's own helpers.
    pub tool_model_id: Option<String>,
    pub allowed_tools: Vec<String>,
    pub tool_catalog: Option<Arc<ToolCatalogSnapshot>>,
    pub turn_tool_pool: Option<TurnToolPool>,
    pub max_nested_calls: usize,
    pub max_parallel_calls: usize,
    pub max_nested_result_bytes: usize,
    pub run_dir: PathBuf,
    pub cancel: CancellationToken,
    pub sink: Arc<dyn CallSink>,
    /// `llm()` budget of this run; `None` when the helper is disabled.
    pub llm: Option<Arc<super::llm::LlmBudget>>,
    /// `engine()` state of this run; `None` when engine reads are switched off.
    pub engine: Option<Arc<super::engine_fns::EngineRunState>>,
    pub(crate) skill_tools: super::skill_tools::RunSkillTools,
    /// PROJECT_ROOT of the run; `git()` reads the repository that holds it.
    pub project_root: PathBuf,
    /// The chat's workspace folders; `git()` lists and reads nothing outside them.
    pub workspace_folders: Vec<PathBuf>,
    /// The read rules of the run's file access, which `git()` applies to every file it shows.
    pub deny_read: refact_python_kernel::protocol::PathDenyRules,
    pub filename_filter: Option<refact_python_kernel::protocol::FilenameFilterSnapshot>,
    /// The turn that started the run, which owns its settings notices even after it detaches.
    pub settings_notice_owner: Option<crate::chat::recovery::SettingsNoticeOwner>,
}

pub struct NestedDispatcher {
    pub(crate) config: NestedDispatchConfig,
    pub(super) workspace: Option<PythonWorkspace>,
    charged: AtomicUsize,
    pub(super) images: AtomicUsize,
    diff_bytes: AtomicUsize,
    native_bytes: AtomicUsize,
    #[cfg(test)]
    native_capture_passes: Arc<AtomicUsize>,
    changed_files: AtomicUsize,
    pub(crate) parallel: Arc<Semaphore>,
    /// Every nested call of the run holds a read guard while it runs; an engine change holds
    /// the write guard from before its preview until its handler ended (C15, "nothing in flight").
    pub(crate) gate: Arc<tokio::sync::RwLock<()>>,
}

pub struct NestedOutcome {
    pub(crate) pending_reads: Vec<crate::file_activity::ReadObservation>,
    pub(crate) browser_project: Option<Value>,
    pub result: HostResult,
    pub record: PythonCallRecord,
    pub images: Vec<MultimodalElement>,
    pub stop_run: bool,
}

impl NestedDispatcher {
    pub fn new(config: NestedDispatchConfig) -> Self {
        Self {
            parallel: Arc::new(Semaphore::new(config.max_parallel_calls.max(1))),
            config,
            workspace: None,
            charged: AtomicUsize::new(0),
            images: AtomicUsize::new(0),
            diff_bytes: AtomicUsize::new(0),
            native_bytes: AtomicUsize::new(0),
            #[cfg(test)]
            native_capture_passes: Arc::default(),
            changed_files: AtomicUsize::new(0),
            gate: Arc::new(tokio::sync::RwLock::new(())),
        }
    }

    pub fn with_workspace(mut self, workspace: PythonWorkspace) -> Self {
        self.workspace = Some(workspace);
        self
    }

    /// Waits while an engine change of this run is pending; `None` when the run was cancelled first.
    pub(crate) async fn enter_call(&self) -> Option<tokio::sync::OwnedRwLockReadGuard<()>> {
        tokio::select! {
            biased;
            _ = self.config.cancel.cancelled() => None,
            guard = self.gate.clone().read_owned() => Some(guard),
        }
    }

    pub(crate) fn charged_calls(&self) -> usize {
        self.charged.load(Ordering::Relaxed)
    }

    /// Charges one call against `python_max_nested_calls`; false when exhausted.
    pub(crate) fn charge_nested_call(&self) -> bool {
        self.charged
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < self.config.max_nested_calls).then(|| n + 1)
            })
            .is_ok()
    }

    pub fn help_text(&self, name: &str) -> Option<String> {
        self.config.catalog.help_text(name)
    }
    pub fn tool_names(&self) -> Vec<String> {
        self.config.catalog.discoverable_names()
    }

    pub async fn dispatch(
        &self,
        seq: u32,
        function: &str,
        kwargs: Value,
        too_large: Option<String>,
    ) -> NestedOutcome {
        self.dispatch_at(seq, function, kwargs, too_large, (None, None))
            .await
    }

    pub async fn dispatch_at(
        &self,
        seq: u32,
        function: &str,
        kwargs: Value,
        too_large: Option<String>,
        site: (Option<u32>, Option<u32>),
    ) -> NestedOutcome {
        use refact_python_catalog::{DESKTOP_HOST, FEEDS_HOST, SHOW_HOST};
        if matches!(function, DESKTOP_HOST | FEEDS_HOST | SHOW_HOST) {
            return self
                .dispatch_automation(seq, function, kwargs, too_large, site)
                .await;
        }
        self.dispatch_with(seq, function, kwargs, too_large, site, None)
            .await
    }

    /// `run()`: one nested `shell` call under the shell's whole policy, projected into a
    /// `RunResult` with the full ordered output as a log under RUN_DIR/logs.
    pub async fn dispatch_run(
        &self,
        seq: u32,
        kwargs: Value,
        too_large: Option<String>,
        site: (Option<u32>, Option<u32>),
    ) -> NestedOutcome {
        let shell = self
            .config
            .catalog
            .functions
            .iter()
            .find(|f| f.tool_name == refact_python_catalog::RUN_TOOL)
            .map(|f| f.py_name.clone());
        let parsed = match (too_large, shell) {
            (Some(size), _) => Err(format!(
                "run() arguments are too large to send: {size}; pass a shorter command"
            )),
            (None, None) => Err("run() is not available: this chat has no shell tool".to_string()),
            (None, Some(shell)) => {
                refact_postprocessing::run_helper::parse_args(&kwargs).map(|args| (shell, args))
            }
        };
        match parsed {
            Ok((shell, args)) => {
                let shell_kwargs = refact_postprocessing::run_helper::shell_kwargs(&args);
                let projection = RunProjection {
                    tail: args.tail,
                    kwargs,
                };
                self.dispatch_with(seq, &shell, shell_kwargs, None, site, Some(&projection))
                    .await
            }
            Err(message) => {
                let mut record =
                    self.new_record(seq, refact_python_catalog::RUN_HELPER, &kwargs, site);
                self.config.sink.call_started(&record);
                record.status = PythonCallStatus::Failed;
                record.summary = preview(&message);
                self.finish_call(
                    seq,
                    record,
                    Instant::now(),
                    &kwargs,
                    None,
                    HostResult::Err {
                        exc_type: "TypeError".into(),
                        message,
                    },
                    Vec::new(),
                    false,
                )
                .await
            }
        }
    }

    pub(super) fn new_record(
        &self,
        seq: u32,
        tool: &str,
        kwargs: &Value,
        site: (Option<u32>, Option<u32>),
    ) -> PythonCallRecord {
        PythonCallRecord {
            seq,
            call_id: format!("py_{}_{}", self.config.run_id, seq),
            tool: tool.into(),
            args_preview: super::approvals::args_preview(&kwargs.to_string(), 1000, 200),
            status: PythonCallStatus::Running,
            summary: String::new(),
            started_at_ms: crate::agents::approval::now_ms(),
            duration_ms: None,
            approval: PythonCallApproval::NotNeeded,
            diffs: Vec::new(),
            native: None,
            changed_files: Vec::new(),
            line: site.0,
            col: site.1,
            model: None,
            tokens_in: None,
            tokens_out: None,
        }
    }

    /// `PreToolUse` for a call of this run's script, with the ids that tie it to the run.
    pub(crate) async fn pre_tool_use(
        &self,
        tool: &str,
        args: Value,
        call_id: &str,
    ) -> ControlVerdict {
        let c = &self.config;
        // Credited to the chat whose run this is, from its engine-set execution context.
        let owner = c.ccx.lock().await.hook_activity_owner();
        let mut payload = HookPayload::new(
            &HookEvent::PreToolUse,
            c.chat_id.clone(),
            get_project_dir_string(c.app.clone()).await,
        )
        .with_tool(tool, Some(args))
        .credited_to(owner);
        payload
            .extra
            .insert("python_run_id".into(), json!(c.run_id));
        payload.extra.insert(
            "python_parent_tool_call_id".into(),
            json!(c.outer_tool_call_id),
        );
        payload.extra.insert("tool_call_id".into(), json!(call_id));
        run_control_hooks(c.app.clone(), HookEvent::PreToolUse, payload).await
    }

    async fn dispatch_with(
        &self,
        seq: u32,
        function: &str,
        kwargs: Value,
        too_large: Option<String>,
        site: (Option<u32>, Option<u32>),
        projection: Option<&RunProjection>,
    ) -> NestedOutcome {
        let mut kwargs = kwargs;
        let capture = function == "chrome" && kwargs["_rf_capture"] == true;
        if capture {
            kwargs
                .as_object_mut()
                .expect("capture keyword")
                .remove("_rf_capture");
        }
        let start = Instant::now();
        let mut record = self.new_record(seq, function, &kwargs, site);
        self.config.sink.call_started(&record);
        let awaiting_approval = AtomicBool::new(false);
        let preflight = tokio::select! {
            biased;
            _ = self.config.cancel.cancelled() => Err(("RuntimeError", "python run cancelled".into(), true)),
            result = self.dispatch_inner(function, &kwargs, too_large.as_deref(), &mut record, &awaiting_approval, projection.is_some()) => result,
        };
        if awaiting_approval.load(Ordering::Acquire) && preflight.is_err() {
            record.approval = PythonCallApproval::Cancelled;
        }
        let outcome = match preflight {
            Ok((call, messages, thread, approvals)) => {
                let direct_result =
                    can_capture_gui_native_result(&call, &self.native_bytes).then(|| {
                        Arc::new({
                            // Only this crate's tests attach a capture counter; without one,
                            // capturing counts nothing.
                            let result = GuiDirectResult::default();
                            #[cfg(test)]
                            let result =
                                result.with_capture_counter(self.native_capture_passes.clone());
                            result
                        })
                    });
                let mut outcome = self
                    .execute(&call, messages, thread, direct_result.clone(), approvals)
                    .await;
                if call.function.name == "agents_overview" {
                    if let Ok((messages, _)) = &mut outcome {
                        if let Some(message) = messages.iter_mut().find(|message| {
                            message.role == "tool" && message.tool_call_id == call.id
                        }) {
                            record.summary = message
                                .extra
                                .remove("python_agents_overview_summary")
                                .and_then(|value| value.as_str().map(str::to_string))
                                .unwrap_or_default();
                        }
                    }
                }
                if matches!(&outcome, Ok((_, false))) {
                    record.native = direct_result
                        .as_ref()
                        .and_then(|result| result.message.get())
                        .and_then(|message| {
                            gui_native_result(&call, message, seq, &self.native_bytes)
                        });
                }
                outcome
            }
            Err(error) => Err(error),
        };
        let mut pending_reads = Vec::new();
        let mut browser_project = None;
        let outcome = match (outcome, projection) {
            (Ok((messages, false)), Some(projection)) => {
                match self
                    .project_run(seq, &record.call_id, &messages, projection.tail)
                    .await
                {
                    Ok((value, summary)) => {
                        record.status = if value["ok"] == true {
                            PythonCallStatus::Ok
                        } else {
                            PythonCallStatus::Failed
                        };
                        record.summary = summary;
                        Ok((HostResult::Ok(value), Vec::new(), false))
                    }
                    Err(error) => Err(error),
                }
            }
            (Ok((mut messages, stopped)), _) => {
                let built = if capture {
                    super::envelope::capture_envelope(&messages)
                } else {
                    build_envelope(&messages, &self.images)
                };
                if record.tool == "chrome"
                    && !stopped
                    && built.envelope["ok"] == true
                    && self.config.tool_catalog.as_ref().is_some_and(|catalog| {
                        catalog.index.tools.iter().any(|tool| {
                            tool.name == "chrome"
                                && matches!(
                                    tool.source.source_type,
                                    refact_tool_api::ToolSourceType::Builtin
                                )
                        })
                    })
                {
                    browser_project = messages
                        .iter_mut()
                        .find(|m| {
                            m.role == "tool"
                                && m.tool_call_id == record.call_id
                                && m.tool_failed == Some(false)
                                && m.extra.get("_ui_only") != Some(&Value::Bool(true))
                        })
                        .and_then(|m| m.extra.remove("browser_project"));
                }
                for message in &mut messages {
                    pending_reads.append(&mut message.pending_reads);
                }
                record.status = if built.envelope["ok"] == true {
                    PythonCallStatus::Ok
                } else {
                    PythonCallStatus::Failed
                };
                record.summary = if record.tool == "agents_overview" && !record.summary.is_empty() {
                    record.summary.clone()
                } else if record.status == PythonCallStatus::Failed
                    && super::render::is_scope_banner(&built.summary)
                {
                    let text = built.envelope["text"].as_str().unwrap_or("");
                    let detail = text
                        .split_once("\nSTDERR\n")
                        .map_or(text, |(_, err)| err)
                        .lines()
                        .map(str::trim)
                        .find(|line| {
                            !line.is_empty()
                                && !line.starts_with("```")
                                && !matches!(*line, "STDERR" | "STDOUT")
                                && !super::render::is_scope_banner(line)
                        });
                    match detail {
                        Some(line) => format!("{}\n{}", preview(line), built.summary),
                        None => built.summary,
                    }
                } else {
                    built.summary
                };
                self.config.sink.note_changed_files(&built.changed_files);
                record.changed_files =
                    retain_changed_files(built.changed_files, &self.changed_files);
                let bytes = serde_json::to_vec(&built.diffs).map_or(usize::MAX, |b| b.len());
                if self
                    .diff_bytes
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                        used.checked_add(bytes).filter(|n| *n <= 256 * 1024)
                    })
                    .is_ok()
                {
                    record.diffs = built.diffs;
                } else {
                    record.summary.push_str(" [diffs in tool result]");
                }
                Ok((HostResult::Ok(built.envelope), built.images, stopped))
            }
            (Err(error), _) => Err(error),
        };
        let (result, images, stop_run) = match outcome {
            Ok(done) => done,
            Err((exc_type, message, stopped)) => {
                record.status = if stopped {
                    PythonCallStatus::Cancelled
                } else if exc_type == "PermissionError" {
                    PythonCallStatus::Denied
                } else {
                    PythonCallStatus::Failed
                };
                record.summary = preview(&message);
                (
                    HostResult::Err {
                        exc_type: exc_type.into(),
                        message,
                    },
                    Vec::new(),
                    stopped,
                )
            }
        };
        let mut outcome = self
            .finish_call(
                seq,
                record,
                start,
                &kwargs,
                projection.map(|projection| &projection.kwargs),
                result,
                images,
                stop_run,
            )
            .await;
        outcome.pending_reads = pending_reads;
        if outcome.record.status == PythonCallStatus::Ok {
            outcome.browser_project = browser_project;
        }
        outcome
    }

    fn fits_worker(&self, value: &Value) -> bool {
        use refact_python_kernel::convert::{fits_result, json_size, result_nodes_for};
        let max = self.config.max_nested_result_bytes as u64;
        fits_result(&json_size(value), result_nodes_for(max), max)
    }

    pub(super) async fn script_result(&self, value: Value) -> Result<Value, String> {
        if self.fits_worker(&value) {
            return Ok(value);
        }
        self.artifact_result(value).await
    }

    pub(crate) async fn artifact_result(&self, mut value: Value) -> Result<Value, String> {
        let resolved;
        let workspace = match &self.workspace {
            Some(workspace) => workspace,
            None => {
                resolved =
                    PythonWorkspace::for_chat(&self.config.app, &self.config.chat_id).await?;
                &resolved
            }
        };
        let artifact = super::result_artifact::store_json(workspace, "nested", &value).await?;
        // Bound duplicate error text even if it would fit one worker result on its own.
        const INLINE_ERROR_BYTES: usize = 4096;
        let mut handle =
            json!({"ok":value["ok"], "artifact":artifact, "error":null, "truncated":false});
        if let Some(error) = value.get_mut("error") {
            handle["error"] = error.take();
        }
        if !handle["error"].is_null()
            && (refact_python_kernel::convert::json_size(&handle["error"]).bytes
                > INLINE_ERROR_BYTES
                || !self.fits_worker(&handle))
        {
            handle["error"] = json!("The tool failed; see the artifact for the complete error.");
        }
        if !self.fits_worker(&handle) {
            return Err(
                "the nested tool result artifact handle exceeds the worker transport limit".into(),
            );
        }
        Ok(handle)
    }

    /// Writes `calls/<seq>_<tool>.json` and reports it finished.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn finish_call(
        &self,
        seq: u32,
        mut record: PythonCallRecord,
        start: Instant,
        kwargs: &Value,
        run_kwargs: Option<&Value>,
        result: HostResult,
        images: Vec<MultimodalElement>,
        stop_run: bool,
    ) -> NestedOutcome {
        let result = match result {
            HostResult::Ok(value) => {
                match self.script_result(value).await {
                    Ok(value) => HostResult::Ok(value),
                    Err(error) => {
                        let message = format!("the nested call finished but its result could not be delivered: {error}");
                        record.status = PythonCallStatus::Failed;
                        record.summary = preview(&message);
                        HostResult::Err {
                            exc_type: "RuntimeError".into(),
                            message,
                        }
                    }
                }
            }
            error => error,
        };
        record.duration_ms = Some(start.elapsed().as_millis().min(u64::MAX as u128) as u64);
        let envelope = match &result {
            HostResult::Ok(value) => value.clone(),
            HostResult::Err {
                exc_type,
                message,
            } => json!({"exception":exc_type,"message":message}),
        };
        let mut artifact = json!({"seq":seq,"call_id":record.call_id,"tool":record.tool,"kwargs":kwargs,"envelope":envelope,"record":record});
        PythonCallRecord::strip_gui_only_fields(&mut artifact["record"]);
        if let Some(run_kwargs) = run_kwargs {
            artifact["run_kwargs"] = run_kwargs.clone();
        }
        let name: String = record
            .tool
            .chars()
            // A qualified skill ID can exceed a filesystem component's limit.
            // The sequence is unique; the full name stays in the JSON record.
            .take(220)
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let dir = self.config.run_dir.join("calls");
        if let Err(error) = async {
            tokio::fs::create_dir_all(&dir).await?;
            tokio::fs::write(
                dir.join(format!("{seq}_{name}.json")),
                serde_json::to_vec(&artifact)?,
            )
            .await
        }
        .await
        {
            tracing::warn!(%error, "cannot persist nested tool call");
        }
        self.config.sink.call_finished(&record);
        NestedOutcome {
            pending_reads: Vec::new(),
            browser_project: None,
            result,
            record,
            images,
            stop_run,
        }
    }

    async fn project_run(
        &self,
        seq: u32,
        call_id: &str,
        messages: &[ChatMessage],
        tail: usize,
    ) -> Result<(Value, String), (&'static str, String, bool)> {
        use refact_postprocessing::run_helper::{result, withheld, RunEnd};
        let c = &self.config;
        let cancelled = || ("RuntimeError", "python run cancelled".to_string(), true);
        let Some(message) = messages
            .iter()
            .find(|m| m.role == "tool" && m.tool_call_id == call_id)
        else {
            return Ok(withheld(
                None,
                0,
                "the shell returned no result, so there is no output and no log",
            ));
        };
        let exec = message.extra.get("exec").cloned().unwrap_or(Value::Null);
        let exit_code = exec["exit_code"].as_i64();
        let duration_ms = exec["duration_ms"].as_u64().unwrap_or(0);
        let Some(process_id) = exec["process_id"].as_str() else {
            let started = !c
                .app
                .runtime
                .exec_registry
                .list(crate::exec::ExecProcessFilter {
                    chat_id: Some(c.chat_id.clone()),
                    tool_call_id: Some(call_id.to_string()),
                    ..Default::default()
                })
                .await
                .is_empty();
            if started {
                return Ok(withheld(
                    None,
                    duration_ms,
                    "output withheld: the shell gave no result for the command it started",
                ));
            }
            let text = message.content.content_text_only();
            return Ok(result(
                &RunEnd {
                    status: "failed",
                    exit_code: None,
                    duration_ms: 0,
                    output: "",
                    log: None,
                    truncated: false,
                    failure: Some(text.trim()),
                },
                tail,
            ));
        };
        if exec["detached"] == true {
            return Ok(withheld(
                None,
                duration_ms,
                "the shell detached the command before it ended, so there is no output and no log",
            ));
        }
        let registry = &c.app.runtime.exec_registry;
        let process_id = crate::exec::ExecProcessId(process_id.to_string());
        let Some(snapshot) = registry.get(&process_id).await.filter(|snapshot| {
            snapshot.status.is_terminal()
                && snapshot.meta.owner.chat_id.as_deref() == Some(c.chat_id.as_str())
                && snapshot.meta.owner.tool_call_id.as_deref() == Some(call_id)
        }) else {
            return Ok(withheld(
                exit_code,
                duration_ms,
                "output withheld: the exec layer holds no ended process of this call",
            ));
        };
        let (status, exit_code, failure) = match &snapshot.status {
            crate::exec::ExecStatus::Exited {
                exit_code,
            } => ("exited", exit_code.map(i64::from), None),
            crate::exec::ExecStatus::TimedOut => ("timed_out", None, None),
            crate::exec::ExecStatus::Killed => ("killed", None, None),
            crate::exec::ExecStatus::Failed {
                message,
            } => ("failed", None, Some(message.clone())),
            crate::exec::ExecStatus::Starting | crate::exec::ExecStatus::Running => {
                ("failed", None, None)
            }
        };
        let read = tokio::select! {
            biased;
            _ = c.cancel.cancelled() => return Err(cancelled()),
            read = registry.read_complete(&process_id, 0, None) => read,
        }
        .map_err(|error| {
            (
                "RuntimeError",
                format!(
                    "run(): the command ended ({status}) but its output could not be read: {error}"
                ),
                false,
            )
        })?;
        if !read.found {
            return Ok(withheld(
                exit_code,
                duration_ms,
                "output withheld: the exec layer holds no output of this call",
            ));
        }
        let output: String = read
            .chunks
            .iter()
            .map(|chunk| chunk.text.as_str())
            .collect();
        let path = run_log_path(&c.run_dir, seq);
        let log = refact_python_kernel::hostfs::virtual_path(
            &path,
            if cfg!(windows) {
                refact_python_kernel::hostfs::Platform::Windows
            } else {
                refact_python_kernel::hostfs::Platform::Unix
            },
        );
        let projected = result(
            &RunEnd {
                status,
                exit_code,
                duration_ms,
                output: &output,
                log: Some(log),
                truncated: false,
                failure: failure.as_deref(),
            },
            tail,
        );
        let staged = self.stage_run_log(&path, &output).await;
        let published = match staged {
            Ok(staging) if !c.cancel.is_cancelled() => {
                let renamed = tokio::fs::rename(&staging, &path)
                    .await
                    .map_err(|error| error.to_string());
                if renamed.is_err() {
                    let _ = tokio::fs::remove_file(&staging).await;
                    let _ = tokio::fs::remove_file(&path).await;
                }
                renamed
            }
            Ok(staging) => {
                let _ = tokio::fs::remove_file(&staging).await;
                let _ = tokio::fs::remove_file(&path).await;
                return Err(cancelled());
            }
            Err(error) => Err(error),
        };
        if c.cancel.is_cancelled() {
            let _ = tokio::fs::remove_file(&path).await;
            return Err(cancelled());
        }
        published.map_err(|error| {
            (
                "RuntimeError",
                format!(
                    "run(): the command ended ({status}) but its log could not be written: {error}"
                ),
                false,
            )
        })?;
        Ok(projected)
    }

    async fn stage_run_log(&self, path: &std::path::Path, output: &str) -> Result<PathBuf, String> {
        let folder = path.parent().ok_or("log path has no folder")?;
        tokio::fs::create_dir_all(folder)
            .await
            .map_err(|error| error.to_string())?;
        let staging = folder.join(format!(
            ".{}.{}",
            path.file_name().unwrap_or_default().to_string_lossy(),
            uuid::Uuid::new_v4().simple()
        ));
        match tokio::fs::write(&staging, output.as_bytes()).await {
            Ok(()) => Ok(staging),
            Err(error) => {
                let _ = tokio::fs::remove_file(&staging).await;
                let _ = tokio::fs::remove_file(path).await;
                Err(error.to_string())
            }
        }
    }

    async fn dispatch_inner(
        &self,
        function: &str,
        kwargs: &Value,
        too_large: Option<&str>,
        record: &mut PythonCallRecord,
        awaiting_approval: &AtomicBool,
        run: bool,
    ) -> Result<
        (
            ChatToolCall,
            Vec<ChatMessage>,
            ThreadParams,
            Option<ToolCallApprovals>,
        ),
        (&'static str, String, bool),
    > {
        let c = &self.config;
        if super::skill_tools::is_skill_only_name(function) {
            return Err((
                "PermissionError",
                "skill tools are only available through Code Mode helpers".into(),
                false,
            ));
        }
        let entry = c
            .catalog
            .resolve(function)
            .filter(|f| f.is_async)
            .ok_or_else(|| {
                (
                    "RuntimeError",
                    format!("unknown function: {function}"),
                    false,
                )
            })?;
        let tool = if function == "mcp_search" {
            "mcp_tool_search"
        } else {
            &entry.tool_name
        };
        if super::skill_tools::is_skill_only_name(tool) {
            return Err((
                "PermissionError",
                "skill tools cannot be dispatched as native tools".into(),
                false,
            ));
        }
        record.tool = tool.into();
        if !c.thread.allow_mcp_tools
            && (super::catalog_binding::is_mcp_proxy(tool)
                || c.tool_catalog.as_ref().is_some_and(|catalog| {
                    catalog.index.tools.iter().any(|entry| {
                        entry.name == tool && crate::tools::tools_list::is_mcp_tool(entry)
                    })
                }))
        {
            return Err((
                "PermissionError",
                "MCP tools are disabled for this chat".into(),
                false,
            ));
        }
        if c.tool_catalog
            .as_ref()
            .is_some_and(|catalog| !catalog.index.tools.iter().any(|entry| entry.name == tool))
        {
            return Err((
                "PermissionError",
                "tool is outside chat tool set".into(),
                false,
            ));
        }
        if let Some(size) = too_large {
            return Err((
                "ValueError",
                format!("{function}() arguments are too large to send: {size}; pass a file path or a smaller value"),
                false,
            ));
        }
        let normalized = normalize_optional_nulls(&entry.input_schema, kwargs);
        let kwargs = &normalized;
        validate(&entry.input_schema, kwargs)?;
        if !self.charge_nested_call() {
            return Err(("RuntimeError", "nested call budget exhausted".into(), false));
        }
        authorize_tool(&c.ccx, c.tool_catalog.as_deref(), &c.allowed_tools, tool)
            .await
            .map_err(|error| ("PermissionError", error, false))?;
        let mut args = kwargs.clone();
        match self.pre_tool_use(tool, args.clone(), &record.call_id).await {
            ControlVerdict::Allow => {}
            ControlVerdict::Deny(reason) => return Err(("PermissionError", reason, false)),
            ControlVerdict::Rewrite(value) => {
                let authority = (!c.allowed_tools.is_empty()).then(|| {
                    crate::subchat::ToolsPolicy::Only(
                        c.allowed_tools
                            .iter()
                            .map(|s| crate::agents::tool_authority::canonical(s))
                            .collect(),
                    )
                });
                args = Value::Object(
                    revalidate_rewritten_tool_call(tool, &value, authority.as_ref())
                        .map_err(|e| ("PermissionError", e.to_string(), false))?,
                );
                validate(&entry.input_schema, &args)?;
                record.args_preview = super::approvals::args_preview(&args.to_string(), 1000, 200);
            }
        }
        if run && args["run_in_background"] == true {
            return Err((
                "RuntimeError",
                "run(): a PreToolUse hook turned the command into a background one; run() waits for a command in the foreground, so nothing was started".to_string(),
                false,
            ));
        }
        let call: ChatToolCall = serde_json::from_value(json!({"id":record.call_id,"type":"function","function":{"name":tool,"arguments":args.to_string()}})).map_err(|e| ("RuntimeError", e.to_string(), false))?;
        let messages = c.ccx.lock().await.messages.clone();
        // The chat's binding is copied under its lock and resolved outside it and the map's.
        let session = c.app.chat.sessions.read().await.get(&c.chat_id).cloned();
        let (thread, binding) = match session {
            Some(session) => {
                let session = session.lock().await;
                (
                    session.thread.clone(),
                    Some(crate::yaml_configs::mode_scope::ScopeBinding::of(&session)),
                )
            }
            None => (c.thread.clone(), None),
        };
        let scope = binding.map(|binding| binding.resolve(&c.app.gcx));
        let (asks, denials, auto_suppressed) = check_tools_confirmation_reporting_auto(
            c.app.clone(),
            std::slice::from_ref(&call),
            &messages,
            &thread,
            c.tool_catalog.as_deref(),
            &c.mode_id,
            c.tool_model_id.as_deref(),
            &c.allowed_tools,
            "python",
            c.turn_tool_pool.as_ref(),
            scope.as_ref(),
        )
        .await;
        if let Some(denial) = denials.first() {
            return Err(("PermissionError", denial.rule.clone(), false));
        }
        if asks.is_empty() && auto_suppressed.contains(&call.id) {
            record.approval = PythonCallApproval::Auto;
        }
        let mut approved = Vec::new();
        for ask in asks {
            awaiting_approval.store(true, Ordering::Release);
            let outcome = c
                .app
                .python_tool
                .approvals
                .request_with_context(
                    &c.app,
                    ApprovalAsk {
                        chat_id: c.chat_id.clone(),
                        tool_call_id: c.outer_tool_call_id.clone(),
                        run_id: c.run_id.clone(),
                        call_id: call.id.clone(),
                        tool_name: tool.into(),
                        args_preview: call.function.arguments.clone(),
                        command: (!ask.command.is_empty() && ask.command != tool)
                            .then_some(ask.command),
                        rule: ask.rule,
                        editing_tool: is_editing_tool(tool),
                        engine: None,
                    },
                    &c.ccx,
                    &call,
                )
                .await;
            awaiting_approval.store(false, Ordering::Release);
            match outcome {
                ApprovalOutcome::Allowed {
                    for_chat,
                } => {
                    record.approval = if for_chat {
                        PythonCallApproval::AllowedForChat
                    } else {
                        PythonCallApproval::Allowed
                    };
                    approved.push(call.id.clone());
                }
                ApprovalOutcome::AllowedForRun => {
                    record.approval = PythonCallApproval::AllowedForRun;
                    approved.push(call.id.clone());
                }
                ApprovalOutcome::Denied => {
                    record.approval = PythonCallApproval::Denied;
                    return Err(("PermissionError", "rejected by the user".into(), false));
                }
                ApprovalOutcome::Stopped | ApprovalOutcome::Cancelled => {
                    record.approval = PythonCallApproval::Cancelled;
                    return Err(("RuntimeError", "python run stopped".into(), true));
                }
            }
        }
        // The person's approval, bound to the binding this check ran under: it answers the
        // call's ask if the call is checked again under that very binding, and under no other.
        let approvals = match c.tool_catalog.clone() {
            Some(catalog) if !approved.is_empty() => Some(ToolCallApprovals::given_under(
                catalog,
                &c.mode_id,
                c.tool_model_id.as_deref(),
                &thread,
                scope.as_ref(),
                approved,
            )),
            _ => None,
        };
        Ok((call, messages, thread, approvals))
    }

    async fn execute(
        &self,
        call: &ChatToolCall,
        messages: Vec<ChatMessage>,
        thread: ThreadParams,
        direct_result: Option<Arc<GuiDirectResult>>,
        approvals: Option<ToolCallApprovals>,
    ) -> Result<(Vec<ChatMessage>, bool), (&'static str, String, bool)> {
        let c = &self.config;
        let _permit = tokio::select! {
            biased;
            _ = c.cancel.cancelled() => return Err(("RuntimeError", "python run cancelled".into(), true)),
            permit = self.parallel.acquire() => permit.map_err(|_| ("RuntimeError", "dispatcher closed".into(), true))?,
        };
        let (subchat_tool_parameters, postprocess_settings) = {
            let context = c.ccx.lock().await;
            (
                context.subchat_tool_parameters.clone(),
                context.postprocess_parameters.clone(),
            )
        };
        let native_abort = Arc::new(AtomicBool::new(false));
        let nested_context = {
            let mut context = c.ccx.lock().await;
            let mut nested = context
                .freeze_tool_job(&call.id, native_abort.clone())
                .map_err(|e| ("RuntimeError", e, false))?;
            nested.execution_abort = native_abort.clone();
            nested.execution_cancellation = c.cancel.clone();
            Arc::new(AMutex::new(nested))
        };
        let calls = [call.clone()];
        let app = c.app.clone();
        let mode_id = c.mode_id.clone();
        let model_id = c.tool_model_id.clone();
        let options = ExecuteToolsOptions {
            structured_output: true,
            wait_until_terminal: true,
            native_abort: Some(native_abort.clone()),
            execution_context: Some(nested_context),
            allowed_tools: c.allowed_tools.clone(),
            catalog: c.tool_catalog.clone(),
            turn_tool_pool: c.turn_tool_pool.clone(),
            subchat_tool_parameters: Some(subchat_tool_parameters),
            postprocess_settings: Some(postprocess_settings),
            results_for_script: true,
            direct_result,
            approvals,
            ..Default::default()
        };
        // The drainer owns the foreground claim until nested execution is terminal.
        struct ParentRegistration {
            app: AppState,
            key: (String, String),
        }
        impl Drop for ParentRegistration {
            fn drop(&mut self) {
                self.app
                    .python_tool
                    .nested_parents
                    .lock()
                    .unwrap()
                    .remove(&self.key);
            }
        }
        let key = (c.chat_id.clone(), calls[0].id.clone());
        c.app
            .python_tool
            .nested_parents
            .lock()
            .unwrap()
            .insert(key.clone(), c.outer_tool_call_id.clone());
        let registration = ParentRegistration {
            app: c.app.clone(),
            key,
        };
        let mut execution = tokio::spawn(async move {
            let _registration = registration;
            execute_tools(
                app,
                &calls,
                &messages,
                &thread,
                &mode_id,
                model_id.as_deref(),
                options,
            )
            .await
        });
        tokio::select! {
            result = &mut execution => result.map(|r| (r.0, false)).map_err(|e| ("RuntimeError", e.to_string(), true)),
            _ = c.cancel.cancelled() => {
                native_abort.store(true, Ordering::Release);
                // Cancellation is a request, not proof of terminal execution. Keep the
                // outer owner (and semaphore permit) alive until the drainer settles;
                // otherwise a scope mutation could pass a still-running nested tool.
                let warning = tokio::time::sleep(std::time::Duration::from_secs(5));
                tokio::pin!(warning);
                let mut warned = false;
                loop {
                    tokio::select! {
                        _ = &mut execution => break,
                        _ = &mut warning, if !warned => {
                            warned = true;
                            tracing::warn!(chat_id = %c.chat_id, run_id = %c.run_id,
                                "cancelled Python run waiting for nested execution to settle");
                        }
                        _ = c.app.gcx.shutdown.cancelled() => break,
                        _ = c.app.runtime.tool_jobs.scopes.shutdown_requested() => break,
                    }
                }
                Err(("RuntimeError", "python run cancelled".into(), true))
            }
        }
    }
}

/// What `run()` adds to its one nested shell call: the tail length and its own arguments.
pub(crate) struct RunProjection {
    tail: usize,
    kwargs: Value,
}

fn run_log_path(run_dir: &std::path::Path, seq: u32) -> PathBuf {
    run_dir.join("logs").join(format!("{seq}_run.log"))
}

pub(crate) use crate::agents::tool_authority::authorize_tool;

fn validate(schema: &Value, args: &Value) -> Result<(), (&'static str, String, bool)> {
    refact_tool_api::schema_validate::validate(schema, args).map_err(|errors| {
        (
            "TypeError",
            errors
                .iter()
                .map(|e| e.message.clone())
                .collect::<Vec<_>>()
                .join("; "),
            false,
        )
    })
}

#[cfg(test)]
#[path = "dispatcher_tests.rs"]
mod tests;

#[cfg(test)]
mod optional_null_tests {
    use super::*;
    #[test]
    fn optional_nonnullable_null_is_omitted_but_required_and_nullable_survive() {
        let schema = json!({"type":"object","required":["required"],"properties":{"optional":{"type":"integer"},"required":{"type":"integer"},"nullable":{"type":["integer","null"]}}});
        let normalized = normalize_optional_nulls(
            &schema,
            &json!({"optional":null,"required":null,"nullable":null}),
        );
        assert!(normalized.get("optional").is_none());
        assert!(normalized.get("required").is_some());
        assert!(normalized.get("nullable").is_some());
        assert!(validate(&schema, &normalized).is_err());
    }
}

pub(crate) fn normalize_optional_nulls(schema: &Value, kwargs: &Value) -> Value {
    let mut kwargs = kwargs.clone();
    if let Some(object) = kwargs.as_object_mut() {
        object.retain(|name, value| {
            if !value.is_null() {
                return true;
            }
            let required = schema["required"]
                .as_array()
                .is_some_and(|keys| keys.iter().any(|key| key.as_str() == Some(name.as_str())));
            required || validate(&property_schema(schema, name), &Value::Null).is_ok()
        });
    }
    kwargs
}

fn property_schema(root: &Value, name: &str) -> Value {
    let mut property = root["properties"][name].clone();
    if let Some(object) = property.as_object_mut() {
        for key in ["$defs", "definitions"] {
            if let Some(defs) = root.get(key) {
                object.entry(key).or_insert_with(|| defs.clone());
            }
        }
    }
    property
}
