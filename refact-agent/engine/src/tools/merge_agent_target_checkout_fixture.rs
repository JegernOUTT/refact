//! The git fixture of `tools::merge_agent_target_checkout_tests`: a repository whose `TARGET`
//! branch can be checked out in a planner worktree, and a task agent's worktree with one commit.
//! Shared with the crates above whose tests merge that agent. `Fixture::new` builds core's test
//! context: a test that runs Python installs its runtime first.
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::global_context::GlobalContext;
use crate::worktrees::git::run_git;
use crate::worktrees::service::WorktreeService;
use crate::worktrees::types::CreateWorktreeRequest;

pub const TARGET: &str = "refact/chat/planner";

pub fn git(root: &Path, args: &[&str]) -> String {
    run_git(root, args).unwrap_or_else(|error| panic!("git {args:?}: {error}"))
}

pub struct Fixture {
    _temp: tempfile::TempDir,
    pub gcx: Arc<GlobalContext>,
    pub service: WorktreeService,
    pub source: PathBuf,
    pub planner: PathBuf,
    pub agent: PathBuf,
    pub id: String,
}

impl Fixture {
    pub async fn new(planner_checkout: bool) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("repo");
        std::fs::create_dir(&source).unwrap();
        let source = dunce::canonicalize(&source).unwrap();
        git(&source, &["init"]);
        git(&source, &["config", "core.autocrlf", "false"]);
        git(&source, &["checkout", "-b", "main"]);
        git(&source, &["config", "user.name", "Test User"]);
        git(&source, &["config", "user.email", "test@example.com"]);
        std::fs::write(source.join("file.txt"), "base\n").unwrap();
        std::fs::write(source.join(".gitignore"), ".refact/\n").unwrap();
        git(&source, &["add", "file.txt", ".gitignore"]);
        git(&source, &["commit", "-m", "initial"]);
        git(&source, &["branch", TARGET]);
        let planner = temp.path().join("planner checkout");
        if planner_checkout {
            git(
                &source,
                &["worktree", "add", planner.to_str().unwrap(), TARGET],
            );
        }
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            temp.path().join("cache"),
            temp.path().join("config"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![source.clone()];
        let service = WorktreeService::new(gcx.cache_dir.clone(), source.clone()).unwrap();
        let created = service
            .create_worktree(CreateWorktreeRequest {
                branch: Some("refact/task/task-1/card/T-1/agent".to_string()),
                base_branch: Some(TARGET.to_string()),
                kind: Some("task_agent".to_string()),
                task_id: Some("task-1".to_string()),
                card_id: Some("T-1".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        let agent = created.worktree.meta.root;
        std::fs::write(agent.join("file.txt"), "merged\n").unwrap();
        git(&agent, &["add", "file.txt"]);
        git(&agent, &["commit", "-m", "agent change"]);
        Self {
            _temp: temp,
            gcx,
            service,
            source,
            planner,
            agent,
            id: created.worktree.meta.id,
        }
    }

    pub fn write_board(&self, legacy: bool) {
        let branch = git(&self.agent, &["branch", "--show-current"]);
        let card: crate::tasks::types::BoardCard = serde_json::from_value(serde_json::json!({
            "id": "T-1",
            "title": "Target checkout regression",
            "column": "done",
            "instructions": "## Acceptance Criteria\n- Verify: `cargo test --lib`",
            "created_at": chrono::Utc::now().to_rfc3339(),
            "final_report": "done",
            "verifier_report": {
                "passed": true, "classification": "passed", "recommendation": "merge",
                "command_results": [{
                    "command": "fixture verification", "exit_code": 0,
                    "passed": true, "outcome": "passed"
                }]
            },
            "agent_branch": branch.trim(),
            "agent_worktree": self.agent,
            "agent_worktree_name": if legacy { None } else { Some(&self.id) },
            "base_branch": TARGET
        }))
        .unwrap();
        let meta: crate::tasks::types::TaskMeta = serde_json::from_value(serde_json::json!({
            "id": "task-1", "name": "Target checkout", "status": "active",
            "created_at": chrono::Utc::now().to_rfc3339(),
            "updated_at": chrono::Utc::now().to_rfc3339(),
            "base_branch": TARGET
        }))
        .unwrap();
        let mut board = crate::tasks::types::TaskBoard::default();
        board.cards.push(card);
        let task = self.source.join(".refact/tasks/task-1");
        std::fs::create_dir_all(&task).unwrap();
        std::fs::write(
            task.join("meta.yaml"),
            serde_yaml::to_string(&meta).unwrap(),
        )
        .unwrap();
        std::fs::write(
            task.join("board.yaml"),
            serde_yaml::to_string(&board).unwrap(),
        )
        .unwrap();
    }
}
