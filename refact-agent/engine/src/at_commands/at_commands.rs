use indexmap::IndexMap;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::sync::mpsc;

use async_trait::async_trait;
use tokio::sync::Mutex as AMutex;

use crate::call_validation::{
    ChatMessage, ContextFile, ContextEnum, SubchatParameters, PostprocessSettings,
};
use crate::app_state::AppState;
use crate::chat::types::TaskMeta;
use crate::global_context::GlobalContext;
use crate::worktrees::scope::ExecutionScope;
use crate::worktrees::types::WorktreeMeta;

use crate::at_commands::at_file::AtFile;
use crate::at_commands::at_ast_definition::AtAstDefinition;
use crate::at_commands::at_tree::AtTree;
use crate::at_commands::at_web::AtWeb;
use crate::at_commands::execute_at::AtCommandMember;

pub const MAX_SUBCHAT_DEPTH: usize = 5;

pub struct AtCommandsContext {
    pub global_context: Arc<GlobalContext>,
    pub app: AppState,
    pub n_ctx: usize,
    pub top_n: usize,
    pub tokens_for_rag: usize,
    pub messages: Vec<ChatMessage>,
    pub is_preview: bool,
    pub pp_skeleton: bool,
    pub correction_only_up_to_step: usize,
    pub chat_id: String,
    pub root_chat_id: String,
    pub current_model: String,
    pub task_meta: Option<TaskMeta>,
    pub execution_scope: Option<ExecutionScope>,
    /// Scope captured when a detached subchat was admitted, independent of active workspace.
    pub subchat_scope: Option<crate::yaml_configs::mode_scope::ModeScope>,
    native_edit_scope: Option<crate::supervision::authority::NativeEditScope>,
    native_edit_required: bool,
    pub(crate) native_job_fence: Option<crate::supervision::authority::NativeJobFence>,
    pub(crate) goal_execution: Option<Arc<crate::chat::goal_execution::GoalExecution>>,
    pub subchat_depth: usize,
    pub tool_access_bypass: bool,
    pub background_agent_id: Option<String>,
    pub child_tool_ceiling: Option<crate::subchat::ToolsPolicy>,
    // An unregistered history owner for a continuing, in-memory subchat.
    pub(crate) local_subchat_history: Option<Arc<AMutex<crate::chat::types::ChatSession>>>,
    pub(crate) runner_delivery_lease: Option<String>,
    pub approved_executions: HashMap<String, crate::agents::command_approval::ApprovedExecution>,

    pub at_commands: HashMap<String, Arc<dyn AtCommand + Send>>,
    pub subchat_tool_parameters: IndexMap<String, SubchatParameters>,
    pub postprocess_parameters: PostprocessSettings,

    pub subchat_tx: Arc<AMutex<mpsc::UnboundedSender<serde_json::Value>>>,
    pub subchat_rx: Arc<AMutex<mpsc::UnboundedReceiver<serde_json::Value>>>,
    pub abort_flag: Arc<AtomicBool>,
    /// Latched originating-turn cancellation, independent of a tool job's abort.
    pub execution_abort: Arc<AtomicBool>,
    pub execution_cancellation: tokio_util::sync::CancellationToken,
    pub activity_stamp: Option<Arc<AtomicU64>>,
    pub(crate) goal_pause_receipt:
        Option<crate::tools::tool_goal_pursuit_controls::GoalPauseReceipt>,
    /// The Hooks-panel owner of hook events this execution raises, set only by the engine from
    /// the chat owner that started it. A context built for a request (the stateless
    /// `/v1/tools-execute` path) has none, so its hook events stay in the global hook log.
    hook_activity_owner: Option<crate::ext::hooks_runner::HookActivityOwner>,
}

impl AtCommandsContext {
    pub fn hook_activity_owner(&self) -> Option<crate::ext::hooks_runner::HookActivityOwner> {
        self.hook_activity_owner.clone()
    }

    pub(crate) fn set_hook_activity_owner(
        &mut self,
        owner: Option<crate::ext::hooks_runner::HookActivityOwner>,
    ) {
        self.hook_activity_owner = owner;
    }

    pub async fn new(
        global_context: Arc<GlobalContext>,
        n_ctx: usize,
        top_n: usize,
        is_preview: bool,
        messages: Vec<ChatMessage>,
        chat_id: String,
        root_chat_id: Option<String>,
        current_model: String,
        task_meta: Option<TaskMeta>,
        worktree: Option<WorktreeMeta>,
    ) -> Self {
        let app = AppState::from_gcx(global_context).await;
        Self::new_from_app(
            app,
            n_ctx,
            top_n,
            is_preview,
            messages,
            chat_id,
            root_chat_id,
            current_model,
            task_meta,
            worktree,
        )
        .await
    }

    pub async fn new_from_app(
        app: AppState,
        n_ctx: usize,
        top_n: usize,
        is_preview: bool,
        messages: Vec<ChatMessage>,
        chat_id: String,
        root_chat_id: Option<String>,
        current_model: String,
        task_meta: Option<TaskMeta>,
        worktree: Option<WorktreeMeta>,
    ) -> Self {
        Self::new_with_abort(
            app,
            n_ctx,
            top_n,
            is_preview,
            messages,
            chat_id,
            root_chat_id,
            current_model,
            task_meta,
            worktree,
            None,
        )
        .await
    }

    pub async fn new_with_abort(
        app: AppState,
        n_ctx: usize,
        top_n: usize,
        is_preview: bool,
        messages: Vec<ChatMessage>,
        chat_id: String,
        root_chat_id: Option<String>,
        current_model: String,
        task_meta: Option<TaskMeta>,
        worktree: Option<WorktreeMeta>,
        abort_flag: Option<Arc<AtomicBool>>,
    ) -> Self {
        let execution_scope = worktree.map(|worktree| ExecutionScope::from_worktree(&worktree));
        Self::new_with_abort_and_execution_scope(
            app,
            n_ctx,
            top_n,
            is_preview,
            messages,
            chat_id,
            root_chat_id,
            current_model,
            task_meta,
            execution_scope,
            abort_flag,
        )
        .await
    }

    pub async fn new_with_abort_and_execution_scope(
        app: AppState,
        n_ctx: usize,
        top_n: usize,
        is_preview: bool,
        messages: Vec<ChatMessage>,
        chat_id: String,
        root_chat_id: Option<String>,
        current_model: String,
        task_meta: Option<TaskMeta>,
        execution_scope: Option<ExecutionScope>,
        abort_flag: Option<Arc<AtomicBool>>,
    ) -> Self {
        let (tx, rx) = mpsc::unbounded_channel::<serde_json::Value>();
        let effective_root = root_chat_id.unwrap_or_else(|| chat_id.clone());
        let global_context = app.gcx.clone();
        let session = app.chat.sessions.committed_session(&chat_id);
        let abort_flag = abort_flag.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        let (execution_abort, session_cancellation) = match session {
            Some(session) => {
                let session = session.lock().await;
                if Arc::ptr_eq(&abort_flag, &session.abort_flag) {
                    (
                        session.execution_abort.clone(),
                        Some(session.execution_cancellation.clone()),
                    )
                } else {
                    (abort_flag.clone(), None)
                }
            }
            None => (abort_flag.clone(), None),
        };
        let background_agent_id = if !chat_id.starts_with("subchat-") {
            None
        } else {
            app.agents.find_agent_id_by_child_chat_id(&chat_id).await
        };
        let execution_cancellation = match (session_cancellation, background_agent_id.as_ref()) {
            (Some(token), _) => token,
            (None, Some(agent_id)) => app
                .agents
                .abort_token_for(agent_id, &abort_flag)
                .await
                .unwrap_or_default(),
            (None, None) => tokio_util::sync::CancellationToken::new(),
        };
        if execution_abort.load(Ordering::Acquire) {
            execution_cancellation.cancel();
        }
        let child_tool_ceiling = background_agent_id.as_ref().map(|id| {
            app.agent_executions
                .saved_config(id)
                .map(|config| config.tools)
                .unwrap_or(crate::subchat::ToolsPolicy::None)
        });
        let native_edit_scope =
            crate::supervision::authority::native_edit_scope_for_chat(&chat_id);
        let native_edit_required = chat_id.starts_with("subchat-supervised-")
            || native_edit_scope.is_some()
            || execution_scope.as_ref().is_some_and(|scope| {
                scope.worktree().kind
                    == crate::supervision::authority::SUPERVISED_WORKTREE_KIND
            });
        AtCommandsContext {
            native_edit_scope,
            native_edit_required,
            local_subchat_history: None,
            goal_execution: None,
            runner_delivery_lease: None,
            native_job_fence: background_agent_id.as_ref().and_then(|id| {
                app.agent_executions
                    .saved_config(id)
                    .and_then(|config| config.native_job_fence)
            }),
            global_context,
            app: app.clone(),
            n_ctx,
            top_n,
            tokens_for_rag: (n_ctx / 4).max(64).min(n_ctx),
            messages,
            is_preview,
            pp_skeleton: true,
            correction_only_up_to_step: 0,
            chat_id,
            root_chat_id: effective_root,
            current_model,
            task_meta,
            execution_scope,
            subchat_scope: None,
            subchat_depth: 0,
            tool_access_bypass: false,
            background_agent_id,
            child_tool_ceiling,
            approved_executions: HashMap::new(),
            at_commands: at_commands_dict(app).await,
            subchat_tool_parameters: IndexMap::new(),
            postprocess_parameters: PostprocessSettings::new(),
            subchat_tx: Arc::new(AMutex::new(tx)),
            subchat_rx: Arc::new(AMutex::new(rx)),
            abort_flag,
            execution_abort,
            execution_cancellation,
            activity_stamp: None,
            goal_pause_receipt: None,
            hook_activity_owner: None,
        }
    }

    /// Transfer one invocation into an independent context without consulting live
    /// ambient defaults. Approval capabilities move, never clone. The caller must
    /// hold the lifecycle execution lease while freezing and throughout execution.
    pub fn freeze_tool_job(
        &mut self,
        tool_call_id: &str,
        abort_flag: Arc<AtomicBool>,
    ) -> Result<Self, String> {
        if self.tool_access_bypass {
            return Err("application-only tool authority cannot be backgrounded".into());
        }
        let (tx, rx) = mpsc::unbounded_channel();
        let mut approved_executions = HashMap::new();
        if let Some(approval) = self.approved_executions.remove(tool_call_id) {
            approved_executions.insert(tool_call_id.to_string(), approval);
        }
        Ok(Self {
            global_context: self.global_context.clone(),
            app: self.app.clone(),
            n_ctx: self.n_ctx,
            top_n: self.top_n,
            tokens_for_rag: self.tokens_for_rag,
            messages: self.messages.clone(),
            is_preview: self.is_preview,
            pp_skeleton: self.pp_skeleton,
            correction_only_up_to_step: self.correction_only_up_to_step,
            chat_id: self.chat_id.clone(),
            root_chat_id: self.root_chat_id.clone(),
            current_model: self.current_model.clone(),
            task_meta: self.task_meta.clone(),
            execution_scope: self.execution_scope.clone(),
            subchat_scope: self.subchat_scope.clone(),
            native_edit_scope: self.native_edit_scope.clone(),
            native_edit_required: self.native_edit_required,
            native_job_fence: self.native_job_fence.clone(),
            goal_execution: self.goal_execution.clone(),
            local_subchat_history: None,
            runner_delivery_lease: None,
            subchat_depth: self.subchat_depth,
            tool_access_bypass: false,
            background_agent_id: self.background_agent_id.clone(),
            child_tool_ceiling: self.child_tool_ceiling.clone(),
            approved_executions,
            at_commands: self.at_commands.clone(),
            subchat_tool_parameters: self.subchat_tool_parameters.clone(),
            postprocess_parameters: self.postprocess_parameters.clone(),
            // The job owns its channels. Never steal foreground subchat events.
            subchat_tx: Arc::new(AMutex::new(tx)),
            subchat_rx: Arc::new(AMutex::new(rx)),
            abort_flag,
            execution_abort: self.execution_abort.clone(),
            execution_cancellation: self.execution_cancellation.clone(),
            activity_stamp: self.activity_stamp.clone(),
            goal_pause_receipt: self.goal_pause_receipt.clone(),
            hook_activity_owner: self.hook_activity_owner.clone(),
        })
    }

    pub fn requires_native_edit_scope(&self) -> bool {
        self.native_edit_required
    }

    pub(crate) fn check_native_edit_scope(&self, path: &std::path::Path) -> Result<(), String> {
        if !self.native_edit_required {
            return Ok(());
        }
        self.native_edit_scope
            .as_ref()
            .ok_or_else(|| {
                "supervised edit authority is unavailable; explicit renewed supervision required"
                    .to_string()
            })?
            .check_edit(&self.chat_id, path)
    }

    #[cfg(test)]
    pub fn execution_scope_root(&self) -> Option<std::path::PathBuf> {
        self.execution_scope
            .as_ref()
            .map(|scope| scope.effective_root().to_path_buf())
    }

    #[cfg(test)]
    pub fn effective_project_dirs(&self) -> Vec<std::path::PathBuf> {
        self.execution_scope
            .as_ref()
            .map(|scope| scope.effective_project_dirs())
            .unwrap_or_default()
    }

    pub fn execution_scope_worktree(&self) -> Option<WorktreeMeta> {
        self.execution_scope
            .as_ref()
            .map(|scope| scope.worktree().clone())
    }
}

#[async_trait]
pub trait AtCommand: Send + Sync {
    fn params(&self) -> &Vec<Box<dyn AtParam>>;
    // returns (messages_for_postprocessing, text_on_clip)
    async fn at_execute(
        &self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        cmd: &mut AtCommandMember,
        args: &mut Vec<AtCommandMember>,
    ) -> Result<(Vec<ContextEnum>, String), String>;
    fn depends_on(&self) -> Vec<String> {
        vec![]
    }
}

#[async_trait]
pub trait AtParam: Send + Sync {
    async fn is_value_valid(&self, ccx: Arc<AMutex<AtCommandsContext>>, value: &String) -> bool;
    async fn param_completion(
        &self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        value: &String,
    ) -> Vec<String>;
    fn param_completion_valid(&self) -> bool {
        false
    }
}

pub async fn at_commands_dict(app: AppState) -> HashMap<String, Arc<dyn AtCommand + Send>> {
    let at_commands_dict = HashMap::from([
        (
            "@file".to_string(),
            Arc::new(AtFile::new()) as Arc<dyn AtCommand + Send>,
        ),
        // ("@file-search".to_string(), Arc::new(AtFileSearch::new()) as Arc<dyn AtCommand + Send>),
        (
            "@definition".to_string(),
            Arc::new(AtAstDefinition::new()) as Arc<dyn AtCommand + Send>,
        ),
        // ("@local-notes-to-self".to_string(), Arc::new(AtLocalNotesToSelf::new()) as Arc<dyn AtCommand + Send>),
        (
            "@tree".to_string(),
            Arc::new(AtTree::new()) as Arc<dyn AtCommand + Send>,
        ),
        // ("@diff".to_string(), Arc::new(AtDiff::new()) as Arc<dyn AtCommand + Send>),
        // ("@diff-rev".to_string(), Arc::new(AtDiffRev::new()) as Arc<dyn AtCommand + Send>),
        (
            "@web".to_string(),
            Arc::new(AtWeb::new()) as Arc<dyn AtCommand + Send>,
        ),
        (
            "@knowledge-load".to_string(),
            Arc::new(crate::at_commands::at_knowledge::AtLoadKnowledge::new())
                as Arc<dyn AtCommand + Send>,
        ),
    ]);

    let codegraph_on = app.gcx.codegraph.lock().await.is_some();
    let mut result = HashMap::new();
    for (key, value) in at_commands_dict {
        let depends_on = value.depends_on();
        if depends_on.contains(&"codegraph".to_string()) && !codegraph_on {
            continue;
        }
        result.insert(key, value);
    }

    result
}

pub fn vec_context_file_to_context_tools(x: Vec<ContextFile>) -> Vec<ContextEnum> {
    x.into_iter()
        .map(|i| ContextEnum::ContextFile(i))
        .collect::<Vec<ContextEnum>>()
}

pub fn filter_only_context_file_from_context_tool(tools: &Vec<ContextEnum>) -> Vec<ContextFile> {
    tools
        .iter()
        .filter_map(|x| {
            if let ContextEnum::ContextFile(data) = x {
                Some(data.clone())
            } else {
                None
            }
        })
        .collect::<Vec<ContextFile>>()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn sample_worktree() -> (tempfile::TempDir, WorktreeMeta) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("worktree");
        let source = temp.path().join("source");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&source).unwrap();
        let root = dunce::simplified(&fs::canonicalize(root).unwrap()).to_path_buf();
        let source = dunce::simplified(&fs::canonicalize(source).unwrap()).to_path_buf();
        (
            temp,
            WorktreeMeta {
                id: "wt-context".to_string(),
                kind: "chat".to_string(),
                root,
                source_workspace_root: source.clone(),
                repo_root: source,
                branch: Some("feature".to_string()),
                base_branch: Some("main".to_string()),
                base_commit: Some("base".to_string()),
                task_id: None,
                card_id: None,
                agent_id: None,
                enforce: true,
            },
        )
    }

    #[tokio::test]
    async fn execution_origin_context_and_frozen_job_keep_latched_stop() {
        use std::sync::atomic::Ordering;
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let session = Arc::new(AMutex::new(crate::chat::types::ChatSession::new(
            "origin".into(),
        )));
        app.chat
            .sessions
            .write()
            .await
            .insert("origin".into(), session.clone());
        session.lock().await.begin_execution_origin();
        let abort = session.lock().await.abort_flag.clone();
        let mut ccx = AtCommandsContext::new_with_abort(
            app,
            4096,
            20,
            false,
            vec![],
            "origin".into(),
            None,
            "model".into(),
            None,
            None,
            Some(abort.clone()),
        )
        .await;
        let job_abort = Arc::new(AtomicBool::new(false));
        let frozen = ccx.freeze_tool_job("shell", job_abort.clone()).unwrap();
        assert!(Arc::ptr_eq(&ccx.execution_abort, &frozen.execution_abort));
        assert!(Arc::ptr_eq(&frozen.abort_flag, &job_abort));
        session.lock().await.abort_stream();
        abort.store(false, Ordering::SeqCst);
        session.lock().await.begin_execution_origin();
        assert!(frozen.execution_abort.load(Ordering::SeqCst));
        assert!(!job_abort.load(Ordering::SeqCst));
        assert!(!session.lock().await.execution_abort.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn subchat_worktree_at_commands_context_has_execution_scope() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let (_temp, worktree) = sample_worktree();
        let ccx = AtCommandsContext::new_from_app(
            AppState::from_gcx(gcx).await,
            4096,
            20,
            false,
            vec![],
            "chat-1".to_string(),
            None,
            "model".to_string(),
            None,
            Some(worktree.clone()),
        )
        .await;

        assert!(ccx.execution_scope.is_some());
        assert_eq!(ccx.execution_scope_root(), Some(worktree.root.clone()));
        assert_eq!(ccx.effective_project_dirs(), vec![worktree.root.clone()]);
        assert_eq!(ccx.execution_scope_worktree(), Some(worktree));
    }
}
