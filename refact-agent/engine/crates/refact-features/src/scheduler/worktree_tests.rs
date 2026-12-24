//! Jobs of a chat that works in a worktree: they run there, or say why not, and never in the project.
use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::State;
use axum::Json;
use serde_json::{json, Value};
use tokio::sync::Mutex as AMutex;

use super::automation_approval::check_chat_folder;
use super::exec_action::run_chat_command;
use super::{active_durable_cron_store, Action, AgentTarget, CronRunner, Delivery, Job};
use crate::app_state::AppState;
use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::ContextEnum;
use crate::chat::types::ChatSession;
use crate::http::routers::v1::scheduler::handle_v1_scheduler_cron_post;
use crate::tools::tool_cron_create::execute_create;
use crate::worktrees::git::run_git;
use crate::worktrees::service::WorktreeService;
use crate::worktrees::types::WorktreeMeta;

struct Fixture {
    _temp: tempfile::TempDir,
    app: AppState,
    project: PathBuf,
    /// The worktree of an editor, which Refact has adopted.
    tree: PathBuf,
    meta: WorktreeMeta,
}

impl Fixture {
    async fn new() -> Self {
        Self::with_tree("tree").await
    }

    /// The chat "chat" is saved, and not open.
    async fn with_tree(tree: &str) -> Self {
        let temp = crate::test_paths::tempdir();
        let [project, tree, cache, config] =
            ["project", tree, "cache", "config"].map(|it| temp.path().join(it));
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::write(project.join("src/file.txt"), "hello\n").unwrap();
        let commit = "-c user.name=Test -c user.email=test@example.com commit -m initial";
        for args in ["init -b main", "add .", commit] {
            run_git(&project, &args.split(' ').collect::<Vec<_>>()).unwrap();
        }
        let add = ["worktree", "add", "-b", "editor", tree.to_str().unwrap()];
        run_git(&project, &add).unwrap();

        let gcx =
            crate::global_context::tests::make_test_gcx_with_dirs(cache.clone(), config).await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![project.clone()];
        let service = WorktreeService::new_async(cache, project.clone()).await;
        let meta = service.unwrap().adopt_worktree(&tree).await.unwrap();
        let saved = json!({
            "id": "chat", "title": "In a worktree", "model": "m", "mode": "agent",
            "tool_use": "agent", "messages": [{"role": "user", "content": "hello"}],
            "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
            "include_project_info": true, "checkpoints_enabled": true, "worktree": meta,
        });
        let chats = project.join(".refact/trajectories");
        std::fs::create_dir_all(&chats).unwrap();
        std::fs::write(chats.join("chat.json"), saved.to_string()).unwrap();
        Self {
            _temp: temp,
            app: AppState::from_gcx(gcx).await,
            project,
            tree,
            meta,
        }
    }

    async fn open(&self) -> Arc<AMutex<ChatSession>> {
        let mut session = ChatSession::new("chat".into());
        session.thread.worktree = Some(self.meta.clone());
        let session = Arc::new(AMutex::new(session));
        let mut sessions = self.app.chat.sessions.write().await;
        sessions.insert("chat".into(), session.clone());
        session
    }

    async fn create_by_tool(&self, job: Value) -> Result<Job, String> {
        let context = AtCommandsContext::new_with_abort(
            self.app.clone(),
            4096,
            10,
            false,
            vec![],
            "chat".into(),
            None,
            "m".into(),
            None,
            Some(self.meta.clone()),
            None,
        );
        let context = Arc::new(AMutex::new(context.await));
        let args = serde_json::from_value(job).unwrap();
        let (_, output) = execute_create(context, &"call".into(), &args).await?;
        let [ContextEnum::ChatMessage(answer)] = output.as_slice() else {
            panic!("{output:?}");
        };
        let answer: Value = serde_json::from_str(&answer.content.content_text_only()).unwrap();
        Ok(self.created(answer["id"].as_str().unwrap()).await)
    }

    async fn create_by_http(&self, mut job: Value, chat: &str) -> Result<Job, String> {
        job["chat_id"] = json!(chat);
        let request = Json(serde_json::from_value(job).unwrap());
        match handle_v1_scheduler_cron_post(State(self.app.clone()), request).await {
            Ok(answer) => Ok(self.created(&answer.0.id).await),
            Err(error) => Err(error.message),
        }
    }

    async fn created(&self, id: &str) -> Job {
        let store = active_durable_cron_store(self.app.gcx.clone()).await;
        store.unwrap().unwrap().get(id).await.unwrap()
    }

    /// Leaves the file "ran" where it runs.
    async fn run_command(&self, cwd: Option<&str>, delivery: Delivery) -> Result<bool, String> {
        let (cron, prompt, description) = ("* * * * *".into(), String::new(), "test".into());
        let mut job = Job::new_cron_agent_chat(cron, prompt, description, true, false, 1);
        job.delivery = delivery;
        job.action = Action::Command {
            argv: vec!["touch".into(), "ran".into()],
            target: AgentTarget::ExistingChat {
                chat_id: "chat".into(),
            },
            cwd: cwd.map(str::to_owned),
            env: None,
            timeout_secs: Some(30),
        };
        CronRunner::fire_manual_job(self.app.gcx.clone(), job, 1).await
    }
}

#[tokio::test]
async fn a_command_runs_in_the_worktree_of_its_chat_or_not_at_all() {
    let f = Fixture::new().await;
    // Only a delivery to the chat opens it.
    assert_eq!(f.run_command(None, Delivery::None).await, Ok(true));
    std::fs::remove_file(f.tree.join("ran")).unwrap();

    let chat = f.open().await;
    let in_project = f.project.join("src");
    for (cwd, folder) in [
        (None, f.tree.clone()),
        (Some("src"), f.tree.join("src")),
        (in_project.to_str(), f.tree.join("src")),
    ] {
        assert_eq!(f.run_command(cwd, Delivery::Chat).await, Ok(true));
        std::fs::remove_file(folder.join("ran")).unwrap();
    }

    std::fs::remove_dir_all(&f.tree).unwrap();
    assert_eq!(f.run_command(None, Delivery::Chat).await, Ok(false));
    let told = format!("{:?}", chat.lock().await.messages);
    assert!(told.contains("worktree is gone"), "{told}");
    for folder in [&f.project, &in_project] {
        assert!(!folder.join("ran").exists());
    }
}

/// A command that does not report to its chat goes on without it.
#[tokio::test]
async fn a_command_that_outlives_its_chat_does_not_move_to_the_project() {
    let command = json!({
        "every": "1h", "command": "touch ran", "cwd": "src", "delivery": {"kind": "none"},
        "description": "test",
    });
    for (tree, is_in_project) in [("tree", false), ("project/tree", true)] {
        let f = Fixture::with_tree(tree).await;
        let by_tool = f.create_by_tool(command.clone()).await.unwrap();
        let by_http = f.create_by_http(command.clone(), "chat").await.unwrap();
        f.app.chat.sessions.write().await.remove("chat");
        std::fs::remove_file(f.project.join(".refact/trajectories/chat.json")).unwrap();

        for job in [&by_tool, &by_http] {
            let result = run_chat_command(&f.app, job, &job.command_spec().unwrap()).await;
            let ran = std::fs::remove_file(f.tree.join("src/ran")).is_ok();
            assert_eq!(ran, is_in_project, "{tree}: {}", result.stderr);
        }
        std::fs::remove_dir_all(&f.tree).unwrap();
        let folder = f.tree.join("src");
        for job in [&by_tool, &by_http] {
            let result = run_chat_command(&f.app, job, &job.command_spec().unwrap()).await;
            let reason = result.stderr;
            assert!(
                reason.contains(folder.to_str().unwrap()),
                "{tree}: {reason}"
            );
        }
        assert!(!f.project.join("src/ran").exists());
    }
}

#[tokio::test]
async fn a_chat_in_a_worktree_cannot_schedule_isolated_jobs() {
    let f = Fixture::new().await;
    let tree = f.tree.to_str().unwrap();
    let mut job = json!({"every": "1h", "prompt": "Look around", "description": "test"});
    f.create_by_tool(job.clone()).await.unwrap();
    job["isolated"] = json!(true);
    // The web UI sends the chat that is shown, and the dashboard none.
    for refused in [
        f.create_by_tool(job.clone()).await,
        f.create_by_http(job.clone(), "chat").await,
    ] {
        let refused = refused.map(|job| job.id).unwrap_err();
        assert!(refused.contains(tree), "{refused}");
    }
    f.create_by_http(job, "").await.unwrap();
}

#[tokio::test]
async fn automations_name_the_project_in_which_they_run() {
    let f = Fixture::new().await;
    for folder in [None, Some(f.project.as_path())] {
        check_chat_folder(folder, &f.project).await.unwrap();
    }
    let refused = check_chat_folder(Some(&f.tree), &f.project).await;
    let refused = refused.unwrap_err();
    for folder in [&f.project, &f.tree] {
        assert!(refused.contains(folder.to_str().unwrap()), "{refused}");
    }
}
