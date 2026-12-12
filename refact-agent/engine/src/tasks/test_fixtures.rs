//! Task-board fixtures shared by core tests and the tests of crates above `refact-lsp`
//! (`refact-tools`): a git repository with one task and one planned card, and a
//! `ChatSessionFacade` that records the sessions an agent launch creates.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use refact_chat_api::ChatCommand;
use refact_runtime_api::CreateSessionRequest;

use crate::global_context::GlobalContext;
use crate::tasks::types::{BoardCard, TaskBoard, TaskMeta, TaskStatus};

pub fn run_git(cwd: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap_or_else(|e| panic!("failed to run git {:?}: {}", args, e));
    if !output.status.success() {
        panic!(
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }
    String::from_utf8_lossy(&output.stdout).to_string()
}

pub fn init_repo(root: &Path) {
    run_git(root, &["init"]);
    run_git(root, &["checkout", "-b", "main"]);
    run_git(root, &["config", "user.email", "test@example.com"]);
    run_git(root, &["config", "user.name", "Test User"]);
    std::fs::write(root.join("file.txt"), "hello\n").unwrap();
    run_git(root, &["add", "file.txt"]);
    run_git(root, &["commit", "-m", "initial"]);
}

pub async fn set_workspace(gcx: Arc<GlobalContext>, root: &Path) {
    let root = dunce::canonicalize(root).unwrap();
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root];
}

pub fn task_meta(task_id: &str) -> TaskMeta {
    let now = Utc::now().to_rfc3339();
    TaskMeta {
        schema_version: 1,
        id: task_id.to_string(),
        name: "Task".to_string(),
        status: TaskStatus::Active,
        created_at: now.clone(),
        updated_at: now,
        cards_total: 1,
        cards_done: 0,
        cards_failed: 0,
        agents_active: 0,
        base_branch: None,
        base_commit: None,
        default_agent_model: None,
        is_name_generated: false,
        last_agents_summary_at: None,
        planner_session_state: None,
        created_by: None,
    }
}

pub fn test_card() -> BoardCard {
    BoardCard {
        id: "T-1".to_string(),
        title: "Card T-1".to_string(),
        column: "planned".to_string(),
        priority: "P1".to_string(),
        depends_on: vec![],
        instructions: "Do the thing".to_string(),
        assignee: None,
        agent_chat_id: None,
        status_updates: vec![],
        comments: vec![],
        final_report: None,
        final_report_structured: None,
        verifier_report: None,
        created_at: Utc::now().to_rfc3339(),
        started_at: None,
        last_heartbeat_at: None,
        paused_at: None,
        paused_by: None,
        completed_at: None,
        agent_branch: None,
        agent_worktree: None,
        agent_worktree_name: None,
        base_branch: None,
        base_commit: None,
        ab_variants: None,
        team_members: vec![],
        target_files: vec![],
        scope_guard_mode: Default::default(),
        attention: None,
        deliverable: None,
        verification: Vec::new(),
    }
}

pub async fn setup_repo_task(
) -> (Arc<GlobalContext>, tempfile::TempDir, std::path::PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("repo");
    std::fs::create_dir_all(&source).unwrap();
    let source = dunce::canonicalize(&source).unwrap();
    init_repo(&source);
    let gcx = crate::global_context::tests::make_test_gcx().await;
    set_workspace(gcx.clone(), &source).await;
    let task_dir = source.join(".refact").join("tasks").join("task-1");
    tokio::fs::create_dir_all(&task_dir).await.unwrap();
    tokio::fs::write(
        task_dir.join("meta.yaml"),
        serde_yaml::to_string(&task_meta("task-1")).unwrap(),
    )
    .await
    .unwrap();
    let mut board = TaskBoard::default();
    board.cards.push(test_card());
    tokio::fs::write(
        task_dir.join("board.yaml"),
        serde_yaml::to_string(&board).unwrap(),
    )
    .await
    .unwrap();
    (gcx, temp, source)
}

#[derive(Default)]
pub struct RecordingFacade {
    pub created: std::sync::Mutex<Vec<String>>,
    pub confirmation_flags: std::sync::Mutex<Vec<bool>>,
    pub threads: std::sync::Mutex<Vec<crate::chat::types::ThreadParams>>,
    pub started: std::sync::Mutex<Vec<String>>,
    pub sessions: Option<crate::chat::SessionsMap>,
    notify: tokio::sync::Notify,
}

impl RecordingFacade {
    pub fn with_sessions(sessions: crate::chat::SessionsMap) -> Self {
        Self {
            sessions: Some(sessions),
            ..Default::default()
        }
    }
}

#[async_trait]
impl refact_runtime_api::ChatSessionFacade for RecordingFacade {
    async fn session_snapshot(
        &self,
        _: &str,
    ) -> Result<refact_runtime_api::ChatSessionSnapshot, String> {
        Err("unused".into())
    }
    async fn update_session(
        &self,
        _: &str,
        _: refact_runtime_api::ChatSessionUpdate,
    ) -> Result<(), String> {
        Err("unused".into())
    }
    async fn create_session(&self, request: CreateSessionRequest) -> Result<(), String> {
        assert!(request.thread.worktree.as_ref().unwrap().root.is_dir());
        self.confirmation_flags
            .lock()
            .unwrap()
            .push(request.thread.auto_approve_dangerous_commands);
        if let Some(sessions) = &self.sessions {
            let mut session = crate::chat::types::ChatSession::new(request.chat_id.clone());
            session.work_project_root = request
                .thread
                .worktree
                .as_ref()
                .map(|wt| wt.source_workspace_root.clone());
            session.thread = request.thread.clone();
            for message in request.messages.iter().cloned() {
                session.add_message(message);
            }
            sessions.write().await.insert(
                request.chat_id.clone(),
                Arc::new(tokio::sync::Mutex::new(session)),
            );
        }
        self.threads.lock().unwrap().push(request.thread);
        self.created.lock().unwrap().push(request.chat_id);
        Ok(())
    }
    async fn push_command(&self, id: &str, _: ChatCommand) -> Result<(), String> {
        self.started.lock().unwrap().push(id.into());
        self.notify.notify_one();
        Ok(())
    }
    async fn session_state(
        &self,
        _: &str,
    ) -> Result<Option<refact_runtime_api::SessionState>, String> {
        Ok(None)
    }
    async fn maybe_save_session(&self, _: &str) -> Result<(), String> {
        Ok(())
    }
    async fn save_trajectory_snapshot(
        &self,
        _: refact_runtime_api::RuntimeTrajectorySnapshot,
    ) -> Result<(), String> {
        Ok(())
    }
}

pub async fn await_started(facade: &RecordingFacade, count: usize) {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let notified = facade.notify.notified();
            if facade.started.lock().unwrap().len() >= count {
                break;
            }
            notified.await;
        }
    })
    .await
    .expect("A/B setup starts after admission");
}
