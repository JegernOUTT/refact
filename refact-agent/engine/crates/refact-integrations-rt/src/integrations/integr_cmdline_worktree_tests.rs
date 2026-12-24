//! Where the configured commands of a chat run: one rule for `cmdline_*` and `service_*`.
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::json;
use tokio::sync::Mutex as AMutex;

use super::integr_cmdline::{CmdlineToolConfig, ToolCmdline};
use super::integr_cmdline_service::ToolService;
use crate::app_state::AppState;
use crate::at_commands::at_commands::AtCommandsContext;
use crate::exec::{ExecProcessFilter, ExecProcessSnapshot, ExecStatus};
use crate::tools::tools_description::Tool;
use crate::worktrees::types::WorktreeMeta;

type Context = Arc<AMutex<AtCommandsContext>>;

struct Fixture {
    _temp: tempfile::TempDir,
    app: AppState,
    project: PathBuf,
    /// A worktree of the project that an editor made.
    tree: PathBuf,
    elsewhere: PathBuf,
}

impl Fixture {
    async fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let top = dunce::canonicalize(temp.path()).unwrap();
        let [project, tree, elsewhere] = ["project", "tree", "elsewhere"].map(|it| top.join(it));
        for folder in [&project, &tree, &elsewhere] {
            std::fs::create_dir_all(folder.join("src")).unwrap();
        }
        std::fs::create_dir(project.join("build")).unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![project.clone()];
        Self {
            _temp: temp,
            app: AppState::from_gcx(gcx).await,
            project,
            tree,
            elsewhere,
        }
    }

    async fn chat(&self, is_in_worktree: bool) -> Context {
        let worktree = WorktreeMeta {
            id: "adopted-1".into(),
            kind: "adopted".into(),
            root: self.tree.clone(),
            source_workspace_root: self.project.clone(),
            repo_root: self.project.clone(),
            branch: None,
            base_branch: None,
            base_commit: None,
            task_id: None,
            card_id: None,
            agent_id: None,
            enforce: true,
        };
        let context = AtCommandsContext::new_with_abort(
            self.app.clone(),
            4096,
            20,
            false,
            vec![],
            "chat".into(),
            None,
            "model".into(),
            None,
            is_in_worktree.then_some(worktree),
            None,
        )
        .await;
        Arc::new(AMutex::new(context))
    }

    /// The process that the call started, or why it did not.
    async fn run(
        &self,
        chat: &Context,
        mut tool: Box<dyn Tool + Send>,
        call: &str,
        action: Option<&str>,
    ) -> Result<ExecProcessSnapshot, String> {
        let args = action.map(|action| ("action".to_string(), json!(action)));
        let args = HashMap::from_iter(args);
        tool.tool_execute(chat.clone(), &call.to_string(), &args)
            .await?;
        let filter = ExecProcessFilter {
            tool_call_id: Some(call.into()),
            ..Default::default()
        };
        let started = self.app.runtime.exec_registry.list(filter).await;
        started.into_iter().next().ok_or("nothing started".into())
    }
}

fn tool(kind: &str, name: &str, command: &str, workdir: &str) -> Box<dyn Tool + Send> {
    let name = name.to_string();
    let cfg = CmdlineToolConfig {
        command: command.into(),
        command_workdir: workdir.into(),
        timeout: "60".into(),
        ..Default::default()
    };
    match kind {
        "cmdline" => Box::new(ToolCmdline {
            name,
            cfg,
            ..Default::default()
        }),
        _ => Box::new(ToolService {
            name,
            cfg,
            ..Default::default()
        }),
    }
}

#[tokio::test]
async fn a_configured_command_runs_in_the_worktree_of_its_chat() {
    let f = Fixture::new().await;
    let (main, tree) = (&f.project, &f.tree);
    let absolute = |path: PathBuf| path.to_str().unwrap().to_owned();
    // The configured folder, where a chat of the project runs it, and one in the worktree.
    let cases = [
        (String::new(), Some(main.clone()), Ok(tree.clone())),
        ("src".into(), None, Ok(tree.join("src"))),
        (
            absolute(main.join("src")),
            Some(main.join("src")),
            Ok(tree.join("src")),
        ),
        (
            absolute(f.elsewhere.clone()),
            Some(f.elsewhere.clone()),
            Ok(f.elsewhere.clone()),
        ),
        (
            absolute(main.join("build")),
            Some(main.join("build")),
            Err("does not exist"),
        ),
        ("../elsewhere".into(), None, Err("escapes active worktree")),
    ];
    for kind in ["cmdline", "service"] {
        for (case, (workdir, in_project, in_worktree)) in cases.iter().enumerate() {
            for (is_in_worktree, expected) in [
                (false, in_project.clone().map(Ok)),
                (true, Some(in_worktree.clone())),
            ] {
                let Some(expected) = expected else { continue };
                let chat = f.chat(is_in_worktree).await;
                let call = format!("{kind}_{case}_{is_in_worktree}");
                let tool = tool(kind, &call, "exit 0", workdir);
                let process = f.run(&chat, tool, &call, None).await;
                match expected {
                    Ok(folder) => {
                        let ran_in = process.unwrap().meta.cwd;
                        assert_eq!(ran_in, Some(folder), "{call}: {workdir}");
                    }
                    Err(reason) => {
                        let refused = process.unwrap_err();
                        assert!(refused.contains(reason), "{call}: {refused}");
                    }
                }
            }
        }
    }
}

// On Windows nobody can remove the folder in which a process runs.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_configured_command_ends_with_the_worktree() {
    use std::time::Duration;

    for kind in ["cmdline", "service"] {
        let f = Fixture::new().await;
        let chat = f.chat(true).await;
        let removal = async {
            while !f.tree.join("started").exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            std::fs::remove_dir_all(&f.tree).unwrap();
        };
        let tool = tool(kind, "test", "touch started; sleep 60", "");
        let both = async { tokio::join!(f.run(&chat, tool, "call", None), removal) };
        let both = tokio::time::timeout(Duration::from_secs(30), both).await;
        let (process, ()) = both.expect("it runs elsewhere, or goes on without its folder");
        let id = process.unwrap().meta.process_id;
        let ended = f.app.runtime.exec_registry.wait(&id);
        let ended = tokio::time::timeout(Duration::from_secs(30), ended).await;
        let ended = ended.expect("it goes on without its folder").unwrap();
        assert_eq!(ended.status, ExecStatus::Killed, "{kind}");
    }
}

#[tokio::test]
async fn a_chat_keeps_its_service_on_the_way_into_a_worktree_and_out_of_it() {
    let f = Fixture::new().await;
    let waits = if cfg!(windows) {
        "Start-Sleep 60"
    } else {
        "sleep 60"
    };
    let service = || tool("service", "service_dev", waits, "");
    let (before, after) = (f.chat(false).await, f.chat(true).await);
    let first = f.run(&before, service(), "first", None).await.unwrap();
    assert_eq!(first.meta.cwd.as_ref(), Some(&f.project));

    let refused = f.run(&after, service(), "again", Some("start")).await;
    let refused = refused.unwrap_err();
    assert!(refused.contains("already running"), "{refused}");
    let second = f.run(&after, service(), "second", Some("restart")).await;
    let second = second.unwrap();
    assert_eq!(second.meta.cwd.as_ref(), Some(&f.tree));
    assert_eq!(second.meta.owner.workspace.as_ref(), Some(&f.tree));
    let registry = &f.app.runtime.exec_registry;
    let first = registry.get(&first.meta.process_id).await.unwrap();
    assert_eq!(first.status, ExecStatus::Killed);

    // Its worktree is merged, and the chat goes on in the project.
    let refused = f.run(&before, service(), "third", Some("start")).await;
    let refused = refused.unwrap_err();
    assert!(refused.contains("already running"), "{refused}");
    // Stopping starts nothing.
    let stopped = f.run(&before, service(), "stop", Some("stop")).await;
    assert_eq!(stopped.unwrap_err(), "nothing started");
    let second = registry.get(&second.meta.process_id).await.unwrap();
    assert_eq!(second.status, ExecStatus::Killed);
}
