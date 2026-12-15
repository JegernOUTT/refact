use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use serial_test::serial;
use tempfile::TempDir;
use tokio::sync::{Mutex, Notify};

use crate::agents::spawn::{NotifyParent, SpawnGoal, SpawnHandle, SpawnRequest, SpawnWorktreeMode};
use crate::agents::types::{BackgroundAgent, BgAgentKind, BgAgentStatus};
use crate::app_state::AppState;
use crate::call_validation::ChatMessage;
use crate::chat::trajectories::{load_trajectory_for_chat, save_trajectory_as};
use crate::chat::types::{SessionState, ThreadParams};
use crate::subchat::{
    finish_stateful_subchat_session, mirror_subchat_messages_into_session, SubchatConfig,
    SubchatProgress, SubchatResult,
};
use crate::worktrees::service::WorktreeService;
use crate::worktrees::types::WorktreeMeta;

pub(crate) struct RepoFixture {
    pub(crate) _temp: TempDir,
    pub(crate) source: PathBuf,
    pub(crate) cache: PathBuf,
    pub(crate) app: AppState,
    pub(crate) parent_worktree: WorktreeMeta,
}

impl RepoFixture {
    async fn install_parent(&self, request: &SpawnRequest) {
        let mut parent = crate::chat::types::ChatSession::new(request.parent_chat_id.clone());
        parent.work_project_root = Some(self.source.clone());
        parent.thread.model = request.model.clone();
        parent.thread.mode = "agent".into();
        parent.thread.worktree = request.parent_worktree.clone();
        parent.set_runtime_state(SessionState::Generating, None);
        assert!(self
            .app
            .chat
            .sessions
            .write()
            .await
            .insert(request.parent_chat_id.clone(), Arc::new(Mutex::new(parent)),)
            .is_none());
    }
}

fn run_git(cwd: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap_or_else(|error| panic!("failed to run git {args:?}: {error}"));
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).to_string()
}

fn init_repo(root: &Path) {
    run_git(root, &["init"]);
    std::fs::write(root.join(".git/info/exclude"), ".refact/\n").expect("exclude engine state");
    run_git(root, &["checkout", "-b", "main"]);
    run_git(root, &["config", "core.autocrlf", "false"]);
    run_git(root, &["config", "user.email", "test@example.com"]);
    run_git(root, &["config", "user.name", "Test User"]);
    std::fs::write(root.join("base.txt"), "main\n").expect("write initial file");
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-m", "initial"]);
    run_git(root, &["checkout", "-b", "work"]);
    std::fs::write(root.join("work-only.txt"), "work branch\n").expect("write work branch file");
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-m", "work branch"]);
}

pub(crate) async fn repo_fixture() -> RepoFixture {
    let temp = tempfile::tempdir().expect("tempdir");
    let source = temp.path().join("repo");
    let cache = temp.path().join("cache");
    let config = temp.path().join("config");
    std::fs::create_dir_all(&source).expect("create source repo");
    init_repo(&source);
    let source = dunce::canonicalize(source).expect("canonical source");
    let gcx = crate::global_context::tests::make_test_gcx_with_dirs(cache.clone(), config).await;
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![source.clone()];
    {
        let mut caps = crate::caps::CodeAssistantCaps::default();
        caps.chat_models.insert(
            "openai/gpt-4o".into(),
            Arc::new(crate::caps::ChatModelRecord {
                base: crate::caps::BaseModelRecord {
                    id: "openai/gpt-4o".into(),
                    ..Default::default()
                },
                supports_tools: true,
                supports_agent: true,
                ..Default::default()
            }),
        );
        crate::global_context::tests::install_stamped_caps(
            &gcx,
            Arc::new(caps),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .await;
    }
    let app = AppState::from_gcx(gcx).await;
    let parent_worktree = WorktreeMeta {
        id: "parent-work".to_string(),
        kind: "chat".to_string(),
        root: source.clone(),
        source_workspace_root: source.clone(),
        repo_root: source.clone(),
        branch: Some("work".to_string()),
        base_branch: Some("work".to_string()),
        base_commit: Some(run_git(&source, &["rev-parse", "HEAD"]).trim().to_string()),
        task_id: None,
        card_id: None,
        agent_id: None,
        enforce: false,
    };
    RepoFixture {
        _temp: temp,
        source,
        cache,
        app,
        parent_worktree,
    }
}

pub(crate) fn spawn_request(parent_chat_id: &str, kind: BgAgentKind) -> SpawnRequest {
    SpawnRequest {
        parent_inherited_launch: None,
        native_supervision_guard: None,
        kind,
        parent_chat_id: parent_chat_id.to_string(),
        parent_root_chat_id: Some(parent_chat_id.to_string()),
        parent_tool_call_id: None,
        config_name: "test_spawn".to_string(),
        title: "Lifecycle test".to_string(),
        prompt: "Run the lifecycle test".to_string(),
        initial_context_messages: Vec::new(),
        history_source_model: None,
        custom_instructions: None,
        tools: None,
        target_files: Vec::new(),
        max_steps: 10,
        model: "openai/gpt-4o".to_string(),
        model_type: None,
        context_tokens_cap: None,
        goal: None,
        plan: None,
        deliverable: None,

        profile: None,
        worktree_mode: SpawnWorktreeMode::Inherit,
        parent_subchat_tx: None,
        parent_worktree: None,
        parent_task_meta: None,
        subchat_depth: 0,
        notify_parent: NotifyParent::Silent,
        completion_push: Default::default(),
    }
}

fn completed_result(mut messages: Vec<ChatMessage>, config: SubchatConfig) -> SubchatResult {
    messages.push(ChatMessage::new(
        "assistant".to_string(),
        "done".to_string(),
    ));
    SubchatResult {
        messages,
        metering: serde_json::Map::new(),
        chat_id: config.chat_id,
        aborted: false,
    }
}

#[serial(test_runner)]
#[tokio::test]
async fn queued_spawn_is_discoverable_before_child_session_creation() {
    use refact_work_core::{AdmissionRequest, WorkKey, WorkScope, CoordinationSettings};
    use crate::coordination::{scope::WorkCaller, service, types::WorkOverviewRequest};
    let fixture = repo_fixture().await;
    fixture
        .app
        .work_scheduler
        .configure(CoordinationSettings {
            max_active_engine: 1,
            max_active_project: 1,
            max_active_root: 1,
            ..Default::default()
        })
        .unwrap();
    let project = crate::coordination::roots::project_identity(&fixture.source);
    let permit = fixture
        .app
        .work_scheduler
        .reserve(AdmissionRequest::new(
            WorkKey::trajectory("blocker").run(1),
            WorkScope::new(
                refact_work_core::ProjectKey::new(project),
                refact_work_core::CheckoutKey::new("blocker"),
            ),
        ))
        .unwrap()
        .acquire()
        .await
        .unwrap();
    let mut parent = crate::chat::types::ChatSession::new("launch-parent".into());
    parent.work_project_root = Some(fixture.source.clone());
    fixture
        .app
        .chat
        .sessions
        .write()
        .await
        .insert("launch-parent".into(), Arc::new(Mutex::new(parent)));
    let handle = crate::agents::spawn::spawn_background_agent(
        fixture.app.clone(),
        spawn_request("launch-parent", BgAgentKind::Subagent),
    )
    .await
    .unwrap();
    let caller = WorkCaller {
        source_root: fixture.source.clone(),
        checkout_root: fixture.source.clone(),
        root_chat_id: Some("observer".into()),
        principal: "observer".into(),
        model: Some(crate::caps::BaseModelRecord {
            id: "trusted/model".into(),
            ..Default::default()
        }),
    };
    let page = service::overview(&fixture.app, &caller, WorkOverviewRequest::default())
        .await
        .unwrap();
    let row = page
        .rows
        .iter()
        .find(|row| row.key.id == handle.agent_id)
        .unwrap();
    assert_eq!(row.state, crate::coordination::types::WorkStateTag::Queued);
    assert_eq!(row.title.as_deref(), Some("Lifecycle test"));
    assert!(!fixture
        .app
        .chat
        .sessions
        .read()
        .await
        .contains_key(&handle.child_chat_id));
    fixture
        .app
        .work_scheduler
        .cancel(&WorkKey::background_agent(&handle.agent_id).run(1));
    await_completion(handle).await;
    drop(permit);
}

pub(crate) async fn await_completion(handle: SpawnHandle) -> BackgroundAgent {
    tokio::time::timeout(Duration::from_secs(60), handle.completion_rx)
        .await
        .expect("agent completion timed out")
        .expect("agent completion channel")
}

async fn wait_for_record<F>(
    app: &AppState,
    parent_chat_id: &str,
    agent_id: &str,
    predicate: F,
) -> BackgroundAgent
where
    F: Fn(&BackgroundAgent) -> bool,
{
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let record = app
                .agents
                .get(parent_chat_id, agent_id)
                .await
                .expect("agent record");
            if predicate(&record) {
                return record;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("agent record did not reach expected state")
}

#[serial(test_runner)]
#[tokio::test]
async fn spawned_subchat_approval_defaults_never_exceed_parent_authority() {
    let observed = Arc::new(Mutex::new(None));
    let _runner = {
        let observed = observed.clone();
        crate::agents::spawn::install_test_runner(Arc::new(move |gcx, messages, config| {
            let observed = observed.clone();
            Box::pin(async move {
                let app = AppState::from_gcx(gcx).await;
                let chat_id = config.chat_id.as_deref().expect("stateful child chat id");
                let thread = app
                    .chat
                    .sessions
                    .read()
                    .await
                    .get(chat_id)
                    .cloned()
                    .expect("spawned child session")
                    .lock()
                    .await
                    .thread
                    .clone();
                if config.parent_id.as_deref() == Some("dangerous-parent") {
                    assert!(
                        crate::agents::approval::dangerous_confirmation_enabled(&app, chat_id)
                            .await
                    );
                    let mut grandchild = spawn_request(chat_id, BgAgentKind::Subagent);
                    grandchild.parent_root_chat_id = Some("dangerous-parent".into());
                    grandchild.subchat_depth = config.subchat_depth;
                    let completed = await_completion(
                        crate::agents::spawn::spawn_background_agent(app.clone(), grandchild)
                            .await
                            .unwrap(),
                    )
                    .await;
                    assert_eq!(completed.status, BgAgentStatus::Completed);
                } else if config.root_chat_id.as_deref() == Some("dangerous-parent") {
                    assert!(thread.auto_approve_dangerous_commands);
                    assert!(
                        crate::agents::approval::dangerous_confirmation_enabled(&app, chat_id)
                            .await
                    );
                    let root = app
                        .chat
                        .sessions
                        .read()
                        .await
                        .get("dangerous-parent")
                        .cloned()
                        .unwrap();
                    root.lock().await.thread.auto_approve_dangerous_commands = false;
                    assert!(
                        !crate::agents::approval::dangerous_confirmation_enabled(&app, chat_id)
                            .await
                    );
                    root.lock().await.thread.auto_approve_dangerous_commands = true;
                }
                *observed.lock().await = Some((
                    thread.autonomous_no_confirm,
                    thread.auto_approve_editing_tools,
                    thread.auto_approve_dangerous_commands,
                ));
                Ok(completed_result(messages, config))
            })
        }))
    };
    let fixture = repo_fixture().await;
    for (parent_id, authority, expected) in [
        ("missing-parent", None, (false, false, false)),
        (
            "unprivileged-parent",
            Some((false, false, false)),
            (false, false, false),
        ),
        (
            "editing-parent",
            Some((false, true, false)),
            (false, true, false),
        ),
        (
            "autonomous-parent",
            Some((true, false, false)),
            (true, false, false),
        ),
        (
            "dangerous-parent",
            Some((false, false, true)),
            (false, false, true),
        ),
    ] {
        if let Some((autonomous, editing, dangerous)) = authority {
            let mut parent = crate::chat::types::ChatSession::new(parent_id.into());
            parent.work_project_root = Some(fixture.source.clone());
            parent.thread.autonomous_no_confirm = autonomous;
            parent.thread.auto_approve_editing_tools = editing;
            parent.thread.auto_approve_dangerous_commands = dangerous;
            fixture
                .app
                .chat
                .sessions
                .write()
                .await
                .insert(parent_id.into(), Arc::new(Mutex::new(parent)));
        }
        let mut request = spawn_request(parent_id, BgAgentKind::Subagent);
        if parent_id == "autonomous-parent" {
            let session = fixture
                .app
                .chat
                .sessions
                .read()
                .await
                .get(parent_id)
                .cloned()
                .unwrap();
            let thread = session.lock().await.thread.clone();
            request.parent_inherited_launch = Some(crate::agents::spawn::ParentInheritedLaunch {
                thread,
                context_messages: Vec::new(),
                parent_instructions: None,
            });
        }
        let launched =
            crate::agents::spawn::spawn_background_agent(fixture.app.clone(), request).await;
        if authority.is_none() {
            assert!(launched
                .err()
                .unwrap()
                .contains("parent session unavailable"));
            assert!(observed.lock().await.is_none());
            continue;
        }
        let completed = await_completion(launched.expect("spawn test subagent")).await;
        assert_eq!(completed.status, BgAgentStatus::Completed);
        assert_eq!(*observed.lock().await, Some(expected), "{parent_id}");
    }
}

#[serial(test_runner)]
#[tokio::test]
async fn isolated_auto_merge_merges_changes_and_cleans_worktree() {
    let _runner =
        crate::agents::spawn::install_test_runner(Arc::new(move |_gcx, messages, config| {
            Box::pin(async move {
                let worktree = config.worktree.as_ref().expect("isolated worktree");
                std::fs::write(worktree.root.join("agent-change.txt"), "merged\n")
                    .expect("write isolated change");
                Ok(completed_result(messages, config))
            })
        }));
    let fixture = repo_fixture().await;
    let mut request = spawn_request("parent-auto-merge", BgAgentKind::Subagent);
    request.parent_worktree = Some(fixture.parent_worktree.clone());
    request.worktree_mode = SpawnWorktreeMode::Isolated {
        auto_merge: true,
    };
    fixture.install_parent(&request).await;

    let completed = await_completion(
        crate::agents::spawn::spawn_background_agent(fixture.app.clone(), request)
            .await
            .expect("spawn auto-merge agent"),
    )
    .await;
    let worktree_id = completed.worktree_id.as_deref().expect("worktree id");
    let service =
        WorktreeService::new(fixture.cache.clone(), fixture.source.clone()).expect("service");

    assert_eq!(completed.merge_status.as_deref(), Some("merged"));
    assert_eq!(
        std::fs::read_to_string(fixture.source.join("agent-change.txt")).unwrap(),
        "merged\n"
    );
    assert!(!service.worktree_path_for_id(worktree_id).unwrap().exists());
}

#[serial(test_runner)]
#[tokio::test]
async fn nested_isolated_auto_merge_runs_inside_parent_worktree() {
    let fixture = repo_fixture().await;
    let service =
        WorktreeService::new(fixture.cache.clone(), fixture.source.clone()).expect("service");
    let parent = service
        .create_worktree(crate::worktrees::types::CreateWorktreeRequest {
            branch: Some("refact/subagent/parent".to_string()),
            base_branch: Some("work".to_string()),
            chat_id: Some("parent-worktree".to_string()),
            kind: Some("subagent".to_string()),
            ..Default::default()
        })
        .await
        .expect("create parent worktree");
    let parent_worktree = parent.worktree.meta;
    let _runner =
        crate::agents::spawn::install_test_runner(Arc::new(move |_gcx, messages, config| {
            Box::pin(async move {
                let worktree = config.worktree.as_ref().expect("isolated worktree");
                std::fs::write(worktree.root.join("nested-agent-change.txt"), "merged\n")
                    .expect("write nested isolated change");
                Ok(completed_result(messages, config))
            })
        }));
    let mut request = spawn_request("parent-nested-auto-merge", BgAgentKind::Subagent);
    request.parent_worktree = Some(parent_worktree.clone());
    request.worktree_mode = SpawnWorktreeMode::Isolated {
        auto_merge: true,
    };
    fixture.install_parent(&request).await;

    std::fs::write(parent_worktree.root.join("base.txt"), "staged parent\n").unwrap();
    run_git(&parent_worktree.root, &["add", "base.txt"]);
    std::fs::write(parent_worktree.root.join("base.txt"), "unstaged parent\n").unwrap();
    std::fs::write(parent_worktree.root.join("notes.txt"), "untracked parent\n").unwrap();
    let parent_head = run_git(&parent_worktree.root, &["rev-parse", "HEAD"]);
    let parent_index = run_git(&parent_worktree.root, &["diff", "--cached", "--binary"]);
    let parent_status = run_git(&parent_worktree.root, &["status", "--porcelain"]);
    let refused = await_completion(
        crate::agents::spawn::spawn_background_agent(fixture.app.clone(), request.clone())
            .await
            .expect("spawn nested agent against dirty parent"),
    )
    .await;
    assert_eq!(refused.merge_status.as_deref(), Some("failed"));
    assert!(refused.error.as_deref().unwrap().contains("dirty_baseline"));
    assert_eq!(
        run_git(&parent_worktree.root, &["rev-parse", "HEAD"]),
        parent_head
    );
    assert_eq!(
        run_git(&parent_worktree.root, &["diff", "--cached", "--binary"]),
        parent_index
    );
    assert_eq!(
        run_git(&parent_worktree.root, &["status", "--porcelain"]),
        parent_status
    );
    assert_eq!(
        std::fs::read_to_string(parent_worktree.root.join("base.txt")).unwrap(),
        "unstaged parent\n"
    );
    assert_eq!(
        std::fs::read_to_string(parent_worktree.root.join("notes.txt")).unwrap(),
        "untracked parent\n"
    );
    let child = service
        .get_worktree(refused.worktree_id.as_deref().unwrap())
        .await
        .unwrap();
    assert_eq!(
        run_git(&child.meta.root, &["rev-parse", "HEAD"]),
        parent_head
    );
    assert!(
        run_git(&child.meta.root, &["status", "--porcelain"]).contains("nested-agent-change.txt")
    );
    run_git(&parent_worktree.root, &["add", "-A"]);
    run_git(
        &parent_worktree.root,
        &["commit", "-m", "preserve parent edits"],
    );

    let completed = await_completion(
        crate::agents::spawn::spawn_background_agent(fixture.app.clone(), request)
            .await
            .expect("spawn nested agent"),
    )
    .await;

    assert_eq!(completed.merge_status.as_deref(), Some("merged"));
    assert_eq!(
        std::fs::read_to_string(parent_worktree.root.join("nested-agent-change.txt")).unwrap(),
        "merged\n"
    );
    assert!(!fixture.source.join("nested-agent-change.txt").exists());
    assert_eq!(
        run_git(&parent_worktree.root, &["branch", "--show-current"]).trim(),
        "refact/subagent/parent"
    );
    assert_eq!(
        std::fs::read_to_string(parent_worktree.root.join("base.txt")).unwrap(),
        "unstaged parent\n"
    );
    assert!(run_git(&parent_worktree.root, &["status", "--porcelain"]).is_empty());
    assert!(service
        .get_worktree(completed.worktree_id.as_deref().unwrap())
        .await
        .is_err());
}

#[serial(test_runner)]
#[tokio::test]
async fn nested_isolated_auto_merge_refuses_changed_parent_checkout() {
    let fixture = repo_fixture().await;
    let parent_root = fixture.source.clone();
    let changed_root = parent_root.clone();
    let _runner =
        crate::agents::spawn::install_test_runner(Arc::new(move |_gcx, messages, config| {
            let parent = changed_root.clone();
            Box::pin(async move {
                let child = config.worktree.as_ref().unwrap();
                std::fs::write(child.root.join("child.txt"), "uncommitted child\n").unwrap();
                run_git(&parent, &["checkout", "-b", "changed-parent"]);
                std::fs::write(parent.join("base.txt"), "staged parent\n").unwrap();
                run_git(&parent, &["add", "base.txt"]);
                std::fs::write(parent.join("base.txt"), "unstaged parent\n").unwrap();
                Ok(completed_result(messages, config))
            })
        }));
    let mut request = spawn_request("parent-checkout-changed", BgAgentKind::Subagent);
    request.parent_worktree = Some(fixture.parent_worktree.clone());
    request.worktree_mode = SpawnWorktreeMode::Isolated {
        auto_merge: true,
    };
    fixture.install_parent(&request).await;
    let head = run_git(&parent_root, &["rev-parse", "HEAD"]);

    let completed = await_completion(
        crate::agents::spawn::spawn_background_agent(fixture.app.clone(), request)
            .await
            .unwrap(),
    )
    .await;

    assert_eq!(completed.merge_status.as_deref(), Some("failed"));
    assert!(completed
        .error
        .as_deref()
        .unwrap()
        .contains("identity changed"));
    assert_eq!(run_git(&parent_root, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        run_git(&parent_root, &["branch", "--show-current"]).trim(),
        "changed-parent"
    );
    assert_eq!(
        run_git(&parent_root, &["show", ":base.txt"]),
        "staged parent\n"
    );
    assert_eq!(
        std::fs::read_to_string(parent_root.join("base.txt")).unwrap(),
        "unstaged parent\n"
    );
    let service = WorktreeService::new(fixture.cache.clone(), fixture.source.clone()).unwrap();
    let child = service
        .get_worktree(completed.worktree_id.as_deref().unwrap())
        .await
        .unwrap();
    assert_eq!(run_git(&child.meta.root, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        std::fs::read_to_string(child.meta.root.join("child.txt")).unwrap(),
        "uncommitted child\n"
    );

    run_git(&parent_root, &["add", "base.txt"]);
    run_git(&parent_root, &["commit", "-m", "preserve parent edits"]);
    let retained = crate::worktrees::git::list_git_worktrees(&parent_root)
        .into_iter()
        .find(|entry| entry.branch.as_deref() == Some("work"))
        .unwrap();
    assert_ne!(retained.root, parent_root);
    assert_eq!(run_git(&retained.root, &["rev-parse", "HEAD"]), head);
    assert!(run_git(&retained.root, &["status", "--porcelain"]).is_empty());
    run_git(
        &parent_root,
        &["worktree", "remove", retained.root.to_str().unwrap()],
    );
    run_git(&parent_root, &["checkout", "work"]);
    assert!(run_git(&parent_root, &["status", "--porcelain"]).is_empty());
    let merge_service = crate::agents::spawn::prepare_spawn_merge_service(
        &fixture.app,
        &completed.agent_id,
        fixture.source.clone(),
        child.meta.clone(),
        Some(fixture.parent_worktree.clone()),
        None,
    )
    .await
    .unwrap();
    let parent_session = fixture
        .app
        .chat
        .sessions
        .read()
        .await
        .get("parent-checkout-changed")
        .cloned()
        .unwrap();
    let parent_refs = run_git(&parent_root, &["show-ref"]);
    let parent_index = run_git(&parent_root, &["diff", "--cached", "--binary"]);
    let child_status = run_git(&child.meta.root, &["status", "--porcelain"]);
    let child_index = run_git(&child.meta.root, &["diff", "--cached", "--binary"]);
    assert!(child_status.contains("child.txt"));
    let merge_gate = crate::worktrees::service::merge_lock_for(&parent_root);
    let held = merge_gate.lock().await;
    let mut merging = Box::pin(
        crate::tools::tool_task_merge_agent::merge_under_available_lease(
            &fixture.app,
            &merge_service,
            &child.meta.id,
            crate::worktrees::types::MergeWorktreeRequest {
                strategy: crate::worktrees::types::WorktreeMergeStrategy::Squash,
                delete_after_merge: true,
                include_uncommitted: true,
                target_branch: Some("work".into()),
                commit_message: Some("nested merge must be refused".into()),
                ..Default::default()
            },
            None,
            |_gcx, _request| async { Err("No post-merge check requested".into()) },
        ),
    );
    assert!(futures::poll!(merging.as_mut()).is_pending());
    {
        let _transition = crate::chat::worktree_lifecycle::try_transition_lock(&parent_session)
            .expect("merge coordination must not own the parent attachment transition");
        let mut parent = parent_session
            .try_lock()
            .expect("parent session mutex must remain available while the merge gate is pending");
        assert_eq!(
            parent.thread.worktree,
            Some(fixture.parent_worktree.clone())
        );
        parent.thread.worktree = None;
    }
    drop(held);
    let error = tokio::time::timeout(Duration::from_secs(30), merging)
        .await
        .unwrap()
        .unwrap_err();
    assert!(error.contains("Worktree attachment canceled"), "{error}");
    assert_eq!(run_git(&parent_root, &["show-ref"]), parent_refs);
    assert_eq!(run_git(&parent_root, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        run_git(&parent_root, &["branch", "--show-current"]).trim(),
        "work"
    );
    assert_eq!(
        run_git(&parent_root, &["diff", "--cached", "--binary"]),
        parent_index
    );
    assert!(run_git(&parent_root, &["status", "--porcelain"]).is_empty());
    assert!(!parent_root.join("child.txt").exists());
    assert_eq!(run_git(&child.meta.root, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        run_git(&child.meta.root, &["status", "--porcelain"]),
        child_status
    );
    assert_eq!(
        run_git(&child.meta.root, &["diff", "--cached", "--binary"]),
        child_index
    );
    assert_eq!(
        std::fs::read_to_string(child.meta.root.join("child.txt")).unwrap(),
        "uncommitted child\n"
    );
    assert_eq!(
        service.get_worktree(&child.meta.id).await.unwrap().meta,
        child.meta
    );
}

#[cfg(unix)]
#[serial(test_runner)]
#[tokio::test]
async fn nested_isolated_auto_merge_child_commit_failure_preserves_parent_edits() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = repo_fixture().await;
    let parent_root = fixture.source.clone();
    let hooks = fixture._temp.path().join("hooks");
    std::fs::create_dir(&hooks).unwrap();
    std::fs::write(hooks.join("pre-commit"), format!("#!/bin/sh\nunset GIT_INDEX_FILE GIT_DIR GIT_WORK_TREE\nprintf 'staged parent\\n' > '{0}/base.txt'\ngit -C '{0}' add base.txt || exit 2\nprintf 'unstaged parent\\n' > '{0}/base.txt'\nprintf 'untracked parent\\n' > '{0}/notes.txt'\nexit 1\n", parent_root.display())).unwrap();
    std::fs::set_permissions(
        hooks.join("pre-commit"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    run_git(
        &parent_root,
        &["config", "core.hooksPath", hooks.to_str().unwrap()],
    );
    let _runner =
        crate::agents::spawn::install_test_runner(Arc::new(move |_gcx, messages, config| {
            Box::pin(async move {
                let child = config.worktree.as_ref().unwrap();
                std::fs::write(child.root.join("child.txt"), "uncommitted child\n").unwrap();
                Ok(completed_result(messages, config))
            })
        }));
    let mut request = spawn_request("parent-child-commit-failure", BgAgentKind::Subagent);
    request.parent_worktree = Some(fixture.parent_worktree.clone());
    request.worktree_mode = SpawnWorktreeMode::Isolated {
        auto_merge: true,
    };
    fixture.install_parent(&request).await;
    let head = run_git(&parent_root, &["rev-parse", "HEAD"]);

    let completed = await_completion(
        crate::agents::spawn::spawn_background_agent(fixture.app.clone(), request)
            .await
            .unwrap(),
    )
    .await;

    assert_eq!(completed.merge_status.as_deref(), Some("failed"));
    assert!(completed
        .error
        .as_deref()
        .unwrap()
        .contains("Failed to auto-commit source"));
    assert_eq!(run_git(&parent_root, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        run_git(&parent_root, &["show", ":base.txt"]),
        "staged parent\n"
    );
    assert_eq!(
        std::fs::read_to_string(parent_root.join("base.txt")).unwrap(),
        "unstaged parent\n"
    );
    assert_eq!(
        std::fs::read_to_string(parent_root.join("notes.txt")).unwrap(),
        "untracked parent\n"
    );
    let service = WorktreeService::new(fixture.cache.clone(), fixture.source.clone()).unwrap();
    let child = service
        .get_worktree(completed.worktree_id.as_deref().unwrap())
        .await
        .unwrap();
    assert_eq!(run_git(&child.meta.root, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        std::fs::read_to_string(child.meta.root.join("child.txt")).unwrap(),
        "uncommitted child\n"
    );
    assert!(run_git(&child.meta.root, &["diff", "--cached"]).is_empty());
}

#[serial(test_runner)]
#[tokio::test]
async fn isolated_auto_merge_conflict_preserves_worktree_and_summary() {
    let fixture = repo_fixture().await;
    let source = fixture.source.clone();
    let _runner =
        crate::agents::spawn::install_test_runner(Arc::new(move |_gcx, messages, config| {
            let source = source.clone();
            Box::pin(async move {
                let worktree = config.worktree.as_ref().expect("isolated worktree");
                std::fs::write(worktree.root.join("conflict.txt"), "agent side\n")
                    .expect("write agent conflict");
                std::fs::write(source.join("conflict.txt"), "base side\n")
                    .expect("write base conflict");
                run_git(&source, &["add", "conflict.txt"]);
                run_git(&source, &["commit", "-m", "base conflict"]);
                Ok(completed_result(messages, config))
            })
        }));
    let mut request = spawn_request("parent-auto-conflict", BgAgentKind::Subagent);
    request.parent_worktree = Some(fixture.parent_worktree.clone());
    request.worktree_mode = SpawnWorktreeMode::Isolated {
        auto_merge: true,
    };
    fixture.install_parent(&request).await;

    let completed = await_completion(
        crate::agents::spawn::spawn_background_agent(fixture.app.clone(), request)
            .await
            .expect("spawn conflicting agent"),
    )
    .await;
    let worktree_id = completed.worktree_id.as_deref().expect("worktree id");
    let service =
        WorktreeService::new(fixture.cache.clone(), fixture.source.clone()).expect("service");

    assert_eq!(completed.merge_status.as_deref(), Some("conflict"));
    assert!(completed
        .conflict_summary
        .as_deref()
        .is_some_and(|summary| !summary.is_empty()));
    assert!(service.worktree_path_for_id(worktree_id).unwrap().exists());
}

#[serial(test_runner)]
#[tokio::test]
async fn capped_child_resumes_once_with_full_history_and_remaining_lifetime_budget() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use refact_agents_core::types::CapStop;

    const PARENT: &str = "parent-cap-resume";
    const PLAN: &str = "Preserve the first edit, then finish the second edit.";
    let attempts = Arc::new(AtomicUsize::new(0));
    let stopped_context = Arc::new(Mutex::new(None));
    let resumed_started = Arc::new(Notify::new());
    let release_resumed = Arc::new(Notify::new());
    let fixture = repo_fixture().await;
    assert!(
        crate::runtime_settings::current()
            .coordination
            .subagent_max_steps
            >= 20
    );
    let mut parent = crate::chat::types::ChatSession::new(PARENT.to_string());
    parent.thread.worktree = Some(fixture.parent_worktree.clone());
    // Queue completion pushes without starting a real parent provider turn.
    parent.set_runtime_state(SessionState::Generating, None);
    fixture
        .app
        .chat
        .sessions
        .write()
        .await
        .insert(PARENT.to_string(), Arc::new(Mutex::new(parent)));
    let _runner = {
        let attempts = attempts.clone();
        let stopped_context = stopped_context.clone();
        let resumed_started = resumed_started.clone();
        let release_resumed = release_resumed.clone();
        crate::agents::spawn::install_test_runner(Arc::new(move |gcx, mut messages, config| {
            let attempts = attempts.clone();
            let stopped_context = stopped_context.clone();
            let resumed_started = resumed_started.clone();
            let release_resumed = release_resumed.clone();
            Box::pin(async move {
                let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                let app = AppState::from_gcx(gcx.clone()).await;
                let chat_id = config.chat_id.clone().expect("same stateful child id");
                let agent_id = config.background_agent_id.as_deref().expect("agent id");
                let worktree = config.worktree.as_ref().expect("original project scope");
                let progress = config.step_progress.as_ref().expect("progress callback");
                assert_eq!(
                    config.max_steps, 10,
                    "only the remaining steps reach the runner"
                );
                assert_eq!(config.parent_id.as_deref(), Some(PARENT));
                assert_eq!(
                    refact_chat_api::goal_role::current_goal_plan(
                        &messages,
                        crate::runtime_settings::plan_projection_limits(),
                        false,
                    )
                    .unwrap()
                    .content,
                    PLAN,
                );
                let session = app
                    .chat
                    .sessions
                    .read()
                    .await
                    .get(&chat_id)
                    .cloned()
                    .expect("registered child session");
                let thread = session.lock().await.thread.clone();
                if attempt == 0 {
                    // Real runner output has stable IDs/indexes before saving.
                    // Seed them here too so the assertion checks exact history
                    // preservation, not the loader's legacy-record migration.
                    for (index, message) in messages.iter_mut().enumerate() {
                        if message.message_id.is_empty() {
                            message.message_id = format!("cap-seed-{index}");
                        }
                    }
                    std::fs::write(worktree.root.join("before-cap.txt"), "first edit\n")
                        .expect("write pre-cap edit");
                    for step in 1..=10 {
                        let call_id = format!("cap-tool-{step}");
                        let mut call = ChatMessage::new("assistant".into(), format!("step {step}"));
                        call.message_id = format!("cap-call-message-{step}");
                        call.tool_calls = Some(serde_json::from_value(serde_json::json!([{
                            "id": call_id,
                            "index": 0,
                            "type": "function",
                            "function": {"name": "cat", "arguments": "{\"paths\":\"before-cap.txt\"}"}
                        }])).expect("fake tool call"));
                        let mut result = ChatMessage::new("tool".into(), "first edit\n".into());
                        result.message_id = format!("cap-result-message-{step}");
                        result.tool_call_id = call_id;
                        messages.extend([call, result]);
                    }
                    progress(SubchatProgress::Step(10));
                    wait_for_record(&app, PARENT, agent_id, |record| record.step_count == 10).await;
                    let stop = CapStop {
                        key: refact_work_core::CapKind::Steps,
                        scope: refact_work_core::CapScope::Child,
                        limit: 10,
                        used: 10,
                        resumable: true,
                        run_generation: 1,
                    };
                    messages.push(crate::chat::internal_roles::event(
                        crate::chat::internal_roles::EventSubkind::SystemNotice,
                        "agents.cap_stop",
                        serde_json::json!({"agent_id": agent_id, "cap_stop": stop}),
                        "Child reached its step cap.",
                    ));
                    *stopped_context.lock().await = Some((
                        chat_id.clone(),
                        worktree.clone(),
                        serde_json::to_value(&messages).unwrap(),
                    ));
                    save_trajectory_as(gcx, &thread, &messages).await;
                    mirror_subchat_messages_into_session(&app, &chat_id, &messages).await;
                    finish_stateful_subchat_session(&app, &chat_id, &config).await;
                    return Err(stop.as_error().expect("typed cap error"));
                }
                assert_eq!(
                    attempt, 1,
                    "a capped logical run has exactly one continuation"
                );
                let (original_chat, original_worktree, original_messages) = stopped_context
                    .lock()
                    .await
                    .clone()
                    .expect("stopped context");
                assert_eq!(chat_id, original_chat);
                assert_eq!(*worktree, original_worktree);
                let original_len = original_messages.as_array().unwrap().len();
                assert_eq!(
                    serde_json::to_value(&messages[..original_len]).unwrap(),
                    original_messages
                );
                assert_eq!(
                    messages[original_len].extra["event"]["source"],
                    "agents.resume"
                );
                assert!(!config.prepend_system_prompt);
                assert_eq!(
                    std::fs::read_to_string(worktree.root.join("before-cap.txt")).unwrap(),
                    "first edit\n"
                );
                assert_eq!(
                    app.agent_executions
                        .saved_config(agent_id)
                        .expect("lifetime config")
                        .max_steps,
                    20
                );
                progress(SubchatProgress::Step(1));
                wait_for_record(&app, PARENT, agent_id, |record| record.step_count == 11).await;
                resumed_started.notify_one();
                release_resumed.notified().await;
                std::fs::write(worktree.root.join("after-cap.txt"), "second edit\n")
                    .expect("write continuation edit");
                messages.push(ChatMessage::new(
                    "assistant".into(),
                    "Both edits are complete.".into(),
                ));
                save_trajectory_as(gcx, &thread, &messages).await;
                mirror_subchat_messages_into_session(&app, &chat_id, &messages).await;
                finish_stateful_subchat_session(&app, &chat_id, &config).await;
                Ok(SubchatResult {
                    messages,
                    metering: serde_json::Map::new(),
                    chat_id: Some(chat_id),
                    aborted: false,
                })
            })
        }))
    };
    let mut request = spawn_request(PARENT, BgAgentKind::Subagent);
    request.parent_worktree = Some(fixture.parent_worktree.clone());
    request.plan = Some(PLAN.into());
    request.goal = Some(SpawnGoal {
        content: "Preserve the first edit and complete the second edit".into(),
        criteria: Vec::new(),
        budget: None,
    });
    request.target_files = vec!["before-cap.txt".into(), "after-cap.txt".into()];
    request.worktree_mode = SpawnWorktreeMode::Isolated {
        auto_merge: false,
    };
    request.notify_parent = NotifyParent::Auto;
    let stopped = await_completion(
        crate::agents::spawn::spawn_background_agent(fixture.app.clone(), request)
            .await
            .expect("spawn capped child"),
    )
    .await;
    assert_eq!(stopped.status, BgAgentStatus::Failed);
    assert_eq!(stopped.step_count, 10);
    assert_eq!(
        CapStop::from_error(stopped.error.as_deref().expect("cap stop"))
            .expect("typed stop")
            .used,
        10
    );
    let child_chat_id = stopped.child_chat_id.as_deref().expect("original child id");
    assert!(fixture.app.agent_executions.get(child_chat_id).is_none());
    let latest = fixture
        .app
        .agents
        .get(PARENT, &stopped.agent_id)
        .await
        .expect("post-push revision");
    assert!(latest.change_seq > stopped.change_seq);
    assert!(latest.completion_message_id.is_some());
    let saved = load_trajectory_for_chat(fixture.app.gcx.clone(), child_chat_id)
        .await
        .expect("durable stopped trajectory");
    assert_eq!(
        saved
            .messages
            .iter()
            .filter(|message| message.role == "tool")
            .count(),
        10
    );
    let live = fixture
        .app
        .chat
        .sessions
        .read()
        .await
        .get(child_chat_id)
        .cloned()
        .unwrap();
    let recovered =
        crate::agents::spawn::recover_run_config(&fixture.app, PARENT, &stopped.agent_id)
            .await
            .unwrap();
    let before = serde_json::to_value(&live.lock().await.thread).unwrap();
    assert!(!before["worktree"]["id"].as_str().unwrap().is_empty());
    let bytes = std::fs::read(saved.source_path.clone()).unwrap();
    // Acceptance takes the child under its worktree transition lock: while a
    // transition holds it, the resume is refused up front and changes nothing.
    let transition = crate::chat::worktree_lifecycle::try_transition_lock(&live).unwrap();
    let error = crate::agents::spawn::resume_capped_agent(
        fixture.app.clone(),
        PARENT,
        &stopped.agent_id,
        20,
        latest.change_seq,
    )
    .await
    .unwrap_err();
    assert!(error.contains("transition in progress"), "{error}");
    assert_eq!(
        serde_json::to_value(&live.lock().await.thread).unwrap(),
        before
    );
    assert!(!live.lock().await.has_runner_lease());
    assert_eq!(
        fixture
            .app
            .agents
            .get(PARENT, &stopped.agent_id)
            .await
            .unwrap()
            .change_seq,
        latest.change_seq,
        "a refused acceptance leaves the record as inspected"
    );
    assert_eq!(std::fs::read(&saved.source_path).unwrap(), bytes);
    assert_eq!(
        std::fs::read_to_string(
            recovered
                .config
                .worktree
                .as_ref()
                .unwrap()
                .root
                .join("before-cap.txt")
        )
        .unwrap(),
        "first edit\n"
    );
    drop(transition);
    let resumed = crate::agents::spawn::resume_capped_agent(
        fixture.app.clone(),
        PARENT,
        &stopped.agent_id,
        20,
        latest.change_seq,
    )
    .await
    .expect("resume same capped child");
    assert_eq!(resumed.agent_id, stopped.agent_id);
    assert_eq!(resumed.child_chat_id, stopped.child_chat_id);
    tokio::time::timeout(Duration::from_secs(30), resumed_started.notified())
        .await
        .expect("continuation started");
    let duplicate = crate::agents::spawn::resume_capped_agent(
        fixture.app.clone(),
        PARENT,
        &stopped.agent_id,
        20,
        latest.change_seq,
    )
    .await
    .expect_err("stale duplicate must not launch another continuation");
    assert!(duplicate.contains("revision does not match"));
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    release_resumed.notify_one();
    let completed = wait_for_record(&fixture.app, PARENT, &stopped.agent_id, |record| {
        record.status.is_terminal() && record.completion_message_id.is_some()
    })
    .await;
    tokio::time::timeout(Duration::from_secs(30), async {
        while fixture.app.agent_executions.get(child_chat_id).is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("continuation released admission");
    assert_eq!(completed.status, BgAgentStatus::Completed);
    assert_eq!(completed.step_count, 11);
    assert_eq!(completed.created_at, stopped.created_at);
    assert_eq!(
        completed.result_summary.as_deref(),
        Some("Both edits are complete.")
    );
    assert!(completed.error.is_none());
    assert!(completed
        .edited_files
        .contains(&"before-cap.txt".to_string()));
    assert!(completed
        .edited_files
        .contains(&"after-cap.txt".to_string()));
    let (_, child_worktree, _) = stopped_context.lock().await.clone().unwrap();
    assert_eq!(
        std::fs::read_to_string(child_worktree.root.join("before-cap.txt")).unwrap(),
        "first edit\n"
    );
    assert_eq!(
        std::fs::read_to_string(child_worktree.root.join("after-cap.txt")).unwrap(),
        "second edit\n"
    );
    assert!(!fixture.source.join("before-cap.txt").exists());
    assert!(!fixture.source.join("after-cap.txt").exists());
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    let saved_config = fixture
        .app
        .agent_executions
        .saved_config(&stopped.agent_id)
        .expect("completed stateful children retain their continuation configuration");
    assert_eq!(saved_config.max_steps, 20);
    assert_eq!(saved_config.chat_id.as_deref(), Some(child_chat_id));
    assert_eq!(completed.run_generation, 2);
    assert_eq!(
        fixture
            .app
            .agents
            .list_for_parent(PARENT, Default::default())
            .await
            .len(),
        1
    );
}

#[serial(test_runner)]
#[tokio::test]
async fn interrupted_child_resumes_same_history_without_replaying_unknown_tools() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let fixture = repo_fixture().await;
    let parent_id = "resume-interruption-parent";
    let mut parent = crate::chat::types::ChatSession::new(parent_id.into());
    parent.work_project_root = Some(fixture.source.clone());
    parent.set_runtime_state(SessionState::Generating, None);
    fixture
        .app
        .chat
        .sessions
        .write()
        .await
        .insert(parent_id.into(), Arc::new(Mutex::new(parent)));
    let attempts = Arc::new(AtomicUsize::new(0));
    let finished = Arc::new(Notify::new());
    let _runner =
        {
            let attempts = attempts.clone();
            let finished = finished.clone();
            crate::agents::spawn::install_test_runner(Arc::new(move |gcx, mut messages, config| {
                let attempts = attempts.clone();
                let finished = finished.clone();
                Box::pin(async move {
                    let app = AppState::from_gcx(gcx.clone()).await;
                    let id = config.chat_id.as_ref().unwrap();
                    let session = app.chat.sessions.read().await.get(id).cloned().unwrap();
                    let thread = session.lock().await.thread.clone();
                    if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                        let mut call =
                            ChatMessage::new("assistant".into(), "in-flight command".into());
                        call.tool_calls = Some(serde_json::from_value(serde_json::json!([{
                        "id":"unknown-command","type":"function","index":0,
                        "function":{"name":"shell","arguments":"{\"command\":\"write once\"}"}
                    }])).unwrap());
                        messages.push(call);
                        save_trajectory_as(gcx, &thread, &messages).await;
                        mirror_subchat_messages_into_session(&app, id, &messages).await;
                        finish_stateful_subchat_session(&app, id, &config).await;
                        return Err("transport interrupted after command dispatch".into());
                    }
                    assert_eq!(
                        messages
                            .iter()
                            .filter(|message| message.extra.contains_key("agent_recovery"))
                            .count(),
                        1
                    );
                    assert!(messages
                        .iter()
                        .any(|message| message.content.content_text_only()
                            == "Inspect the unknown command, do not replay it."));
                    let result = completed_result(messages, config);
                    finished.notify_one();
                    Ok(result)
                })
            }))
        };
    let stopped = await_completion(
        crate::agents::spawn::spawn_background_agent(
            fixture.app.clone(),
            spawn_request(parent_id, BgAgentKind::Subagent),
        )
        .await
        .unwrap(),
    )
    .await;
    let record = fixture.app.agents.get_any(&stopped.agent_id).await.unwrap();
    assert!(crate::agents::spawn::resume_agent(
        fixture.app.clone(),
        parent_id,
        &record.agent_id,
        None,
        record.change_seq,
        None,
        false
    )
    .await
    .unwrap_err()
    .contains("incomplete tool results"));
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    let resumed = crate::agents::spawn::resume_agent(
        fixture.app.clone(),
        parent_id,
        &record.agent_id,
        None,
        record.change_seq,
        Some("Inspect the unknown command, do not replay it.".into()),
        true,
    )
    .await
    .unwrap();
    assert_eq!(resumed.child_chat_id, stopped.child_chat_id);
    assert_eq!(resumed.run_generation, stopped.run_generation + 1);
    tokio::time::timeout(Duration::from_secs(30), finished.notified())
        .await
        .unwrap();
    wait_for_record(&fixture.app, parent_id, &record.agent_id, |record| {
        record.status.is_terminal()
    })
    .await;
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
}

#[serial(test_runner)]
#[tokio::test]
async fn twelve_runs_across_both_runtimes_admit_four_queue_eight_and_rotate_roots() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use crate::tasks::test_fixtures::{await_started, task_meta, test_card, RecordingFacade};
    use crate::tools::tool_spawn_ab::{dispatch_ab_variants, AbVariantSpec, QueuedAbVariant};
    let mut fixture = repo_fixture().await;
    fixture
        .app
        .work_scheduler
        .configure(refact_work_core::CoordinationSettings {
            max_active_engine: 4,
            max_active_project: 4,
            max_active_root: 4,
            ..Default::default()
        })
        .unwrap();
    let facade = Arc::new(RecordingFacade::default());
    fixture.app.chat.facade = facade.clone();
    let task_dir = fixture.source.join(".refact/tasks/task-1");
    std::fs::create_dir_all(&task_dir).unwrap();
    std::fs::write(
        task_dir.join("meta.yaml"),
        serde_yaml::to_string(&task_meta("task-1")).unwrap(),
    )
    .unwrap();
    let mut board = crate::tasks::types::TaskBoard::default();
    for id in ["T-1", "T-2", "T-3"] {
        let mut card = test_card();
        card.id = id.into();
        card.title = format!("Card {id}");
        board.cards.push(card);
    }
    std::fs::write(
        task_dir.join("board.yaml"),
        serde_yaml::to_string(&board).unwrap(),
    )
    .unwrap();
    let parent_id = "acceptance-parent";
    let mut parent = crate::chat::types::ChatSession::new(parent_id.into());
    parent.work_project_root = Some(fixture.source.clone());
    parent.set_runtime_state(SessionState::Generating, None);
    fixture
        .app
        .chat
        .sessions
        .write()
        .await
        .insert(parent_id.into(), Arc::new(Mutex::new(parent)));
    let chat_started = Arc::new(AtomicUsize::new(0));
    let holds: Arc<std::sync::Mutex<Vec<tokio::sync::oneshot::Sender<()>>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let _runner = {
        let chat_started = chat_started.clone();
        let holds = holds.clone();
        crate::agents::spawn::install_test_runner(Arc::new(move |_gcx, messages, config| {
            let chat_started = chat_started.clone();
            let holds = holds.clone();
            Box::pin(async move {
                let (release, held) = tokio::sync::oneshot::channel::<()>();
                holds.lock().unwrap().push(release);
                chat_started.fetch_add(1, Ordering::SeqCst);
                let _ = held.await;
                Ok(completed_result(messages, config))
            })
        }))
    };
    let mut chat_handles = Vec::new();
    for _ in 0..6 {
        chat_handles.push(
            crate::agents::spawn::spawn_background_agent(
                fixture.app.clone(),
                spawn_request(parent_id, BgAgentKind::Subagent),
            )
            .await
            .unwrap(),
        );
    }
    let wait_chat_started = |count: usize| {
        let chat_started = chat_started.clone();
        async move {
            tokio::time::timeout(Duration::from_secs(30), async {
                while chat_started.load(Ordering::SeqCst) < count {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("chat runs admitted");
        }
    };
    wait_chat_started(4).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(chat_started.load(Ordering::SeqCst), 4);
    let accepted_source = crate::tools::tool_task_spawn_agent::AcceptedAgentSource::capture(
        fixture.app.gcx.clone(),
        &fixture.source,
        None,
    )
    .await
    .unwrap()
    .bind_task(fixture.app.gcx.clone(), "task-1")
    .await
    .unwrap();
    let mut variants = Vec::new();
    for id in ["T-1", "T-2", "T-3"] {
        let mut card = test_card();
        card.id = id.into();
        let spec = AbVariantSpec {
            model: None,
            extra_instructions: None,
            suggested_steps: 30,
        };
        let launched = tokio::time::timeout(
            Duration::from_secs(5),
            dispatch_ab_variants(
                fixture.app.clone(),
                task_meta("task-1"),
                "planner".into(),
                "planner",
                accepted_source.clone(),
                card,
                String::new(),
                QueuedAbVariant::new(id, "a", "model-a".into(), spec.clone()),
                QueuedAbVariant::new(id, "b", "model-b".into(), spec),
                0,
            ),
        )
        .await
        .expect("board spawn never waits for execution capacity")
        .unwrap();
        assert!(launched.a.worktree.is_empty() && launched.b.worktree.is_empty());
        variants.push(launched);
    }
    let snapshot = fixture.app.work_scheduler.snapshot();
    assert_eq!(snapshot.active, 4, "{snapshot:?}");
    assert_eq!(snapshot.pending, 8, "{snapshot:?}");
    assert!(facade.created.lock().unwrap().is_empty());
    assert!(facade.started.lock().unwrap().is_empty());
    assert!(!fixture.cache.join("worktrees").exists());
    let mut queued_chat = 0;
    for handle in &chat_handles {
        let record = fixture
            .app
            .agents
            .get(parent_id, &handle.agent_id)
            .await
            .unwrap();
        match record.status {
            BgAgentStatus::Queued => {
                queued_chat += 1;
                assert!(record.started_at.is_none());
            }
            BgAgentStatus::Running => {}
            other => panic!("unexpected status {other:?}"),
        }
    }
    assert_eq!(queued_chat, 2);
    assert_eq!(fixture.app.chat.sessions.read().await.len(), 5);
    let board = crate::tasks::storage::load_board(fixture.app.gcx.clone(), "task-1")
        .await
        .unwrap();
    for id in ["T-1", "T-2", "T-3"] {
        let card = board.get_card(id).unwrap();
        assert!(card.ab_variants.is_some());
        assert!(card.started_at.is_none());
    }
    let release_one_chat_run = || {
        let release = holds.lock().unwrap().remove(0);
        release.send(()).unwrap();
    };
    release_one_chat_run();
    wait_chat_started(5).await;
    assert!(facade.started.lock().unwrap().is_empty());
    release_one_chat_run();
    await_started(&facade, 1).await;
    assert_eq!(chat_started.load(Ordering::SeqCst), 5);
    release_one_chat_run();
    wait_chat_started(6).await;
    assert_eq!(facade.started.lock().unwrap().len(), 1);
    release_one_chat_run();
    await_started(&facade, 2).await;
    release_one_chat_run();
    await_started(&facade, 3).await;
    release_one_chat_run();
    await_started(&facade, 4).await;
    for handle in chat_handles {
        let done = await_completion(handle).await;
        assert_eq!(done.status, BgAgentStatus::Completed, "{:?}", done.error);
    }
    assert_eq!(fixture.app.work_scheduler.snapshot().active, 4);
    let started: Vec<String> = facade.started.lock().unwrap().clone();
    for chat_id in &started {
        crate::tasks::admission::end(chat_id).await;
    }
    await_started(&facade, 6).await;
    let started: Vec<String> = facade.started.lock().unwrap().clone();
    for chat_id in &started[4..] {
        crate::tasks::admission::end(chat_id).await;
    }
    let board = crate::tasks::storage::load_board(fixture.app.gcx.clone(), "task-1")
        .await
        .unwrap();
    for id in ["T-1", "T-2", "T-3"] {
        let stored = board.get_card(id).unwrap().ab_variants.clone().unwrap();
        assert!(!stored.a.worktree.is_empty() && !stored.b.worktree.is_empty());
        crate::tools::tool_spawn_ab::cleanup_ab_variant_with_app(&fixture.app, &stored.a)
            .await
            .unwrap();
        crate::tools::tool_spawn_ab::cleanup_ab_variant_with_app(&fixture.app, &stored.b)
            .await
            .unwrap();
    }
    let snapshot = fixture.app.work_scheduler.snapshot();
    assert_eq!(snapshot.active, 0, "{snapshot:?}");
    assert_eq!(snapshot.outstanding, 0, "{snapshot:?}");
}

#[serial(test_runner)]
#[tokio::test]
async fn parent_parks_its_only_permit_during_agent_wait_and_reacquires_before_continuing() {
    use crate::agents::execution::ExecutionState;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let fixture = repo_fixture().await;
    fixture
        .app
        .work_scheduler
        .configure(refact_work_core::CoordinationSettings {
            max_active_engine: 1,
            max_active_project: 1,
            max_active_root: 1,
            ..Default::default()
        })
        .unwrap();
    let parent_id = "parking-parent";
    let mut parent = crate::chat::types::ChatSession::new(parent_id.into());
    parent.work_project_root = Some(fixture.source.clone());
    parent.thread.mode = "agent".into();
    parent.thread.model = "openai/gpt-4o".into();
    parent.set_runtime_state(SessionState::Generating, None);
    let parent = Arc::new(Mutex::new(parent));
    fixture
        .app
        .chat
        .sessions
        .write()
        .await
        .insert(parent_id.into(), parent.clone());
    let project = crate::coordination::roots::project_identity(&fixture.source);
    let permit = fixture
        .app
        .work_scheduler
        .reserve(refact_work_core::AdmissionRequest::new(
            refact_work_core::WorkKey::trajectory(parent_id).run(1),
            refact_work_core::WorkScope::new(
                refact_work_core::ProjectKey::new(project),
                refact_work_core::CheckoutKey::new(parent_id),
            ),
        ))
        .unwrap()
        .acquire()
        .await
        .unwrap();
    let execution = fixture
        .app
        .agent_executions
        .install(parent_id, permit)
        .unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let observed = Arc::new(std::sync::Mutex::new(
        None::<(ExecutionState, refact_work_core::SchedulerSnapshot)>,
    ));
    let _runner = {
        let attempts = attempts.clone();
        let observed = observed.clone();
        let execution = execution.clone();
        crate::agents::spawn::install_test_runner(Arc::new(move |gcx, messages, config| {
            let attempts = attempts.clone();
            let observed = observed.clone();
            let execution = execution.clone();
            Box::pin(async move {
                attempts.fetch_add(1, Ordering::SeqCst);
                *observed.lock().unwrap() =
                    Some((execution.state(), gcx.work_scheduler.snapshot()));
                Ok(completed_result(messages, config))
            })
        }))
    };
    let handle = crate::agents::spawn::spawn_background_agent(
        fixture.app.clone(),
        spawn_request(parent_id, BgAgentKind::Subagent),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(attempts.load(Ordering::SeqCst), 0);
    assert_eq!(
        fixture
            .app
            .agents
            .get(parent_id, &handle.agent_id)
            .await
            .unwrap()
            .status,
        BgAgentStatus::Queued
    );
    let before = fixture.app.work_scheduler.snapshot();
    assert_eq!((before.active, before.pending, before.parked), (1, 1, 0));
    let ccx = Arc::new(Mutex::new(
        crate::at_commands::at_commands::AtCommandsContext::new_from_app(
            fixture.app.clone(),
            4096,
            20,
            false,
            Vec::new(),
            parent_id.into(),
            None,
            "openai/gpt-4o".into(),
            None,
            None,
        )
        .await,
    ));
    let thread = parent.lock().await.thread.clone();
    let call =
        |id: &str, name: &str, arguments: serde_json::Value| crate::call_validation::ChatToolCall {
            id: id.into(),
            function: crate::call_validation::ChatToolFunction {
                name: name.into(),
                arguments: arguments.to_string(),
            },
            index: Some(0),
            tool_type: "function".into(),
            extra_content: None,
            started_at_ms: None,
            completed_at_ms: None,
        };
    let (messages, _) = tokio::time::timeout(
        Duration::from_secs(60),
        crate::chat::tools::execute_tools(
            fixture.app.clone(),
            &[call(
                "wait-child",
                "wait",
                serde_json::json!({"target": {"kind": "agents", "agent_ids": [handle.agent_id]}, "timeout_ms": 30000}),
            )],
            &[],
            &thread,
            "agent",
            Some("openai/gpt-4o"),
            crate::chat::tools::ExecuteToolsOptions {
                execution_context: Some(ccx.clone()),
                ..Default::default()
            },
        ),
    )
    .await
    .expect("parent wait must not deadlock on its own permit");
    assert_eq!(messages[0].tool_call_id, "wait-child");
    assert_ne!(
        messages[0].tool_failed,
        Some(true),
        "{:?}",
        messages[0].content
    );
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    let (parent_state, snapshot) = observed.lock().unwrap().clone().expect("child ran");
    assert_eq!(parent_state, ExecutionState::Parked);
    assert_eq!((snapshot.active, snapshot.parked), (1, 1), "{snapshot:?}");
    let done = await_completion(handle).await;
    assert_eq!(done.status, BgAgentStatus::Completed, "{:?}", done.error);
    assert_eq!(execution.state(), ExecutionState::Running);
    assert!(execution.holds_permit());
    let after = fixture.app.work_scheduler.snapshot();
    assert_eq!((after.active, after.pending, after.parked), (1, 0, 0));
    fixture.app.agent_executions.shutdown().await;
}

async fn crash_fixture_app(root: &Path) -> (AppState, PathBuf) {
    let source = std::fs::canonicalize(root.join("repo")).unwrap();
    let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
        root.join("cache"),
        root.join("config"),
    )
    .await;
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![source.clone()];
    {
        let mut caps = crate::caps::CodeAssistantCaps::default();
        caps.chat_models.insert(
            "openai/gpt-4o".into(),
            Arc::new(crate::caps::ChatModelRecord {
                base: crate::caps::BaseModelRecord {
                    id: "openai/gpt-4o".into(),
                    ..Default::default()
                },
                supports_tools: true,
                supports_agent: true,
                ..Default::default()
            }),
        );
        crate::global_context::tests::install_stamped_caps(
            &gcx,
            Arc::new(caps),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .await;
    }
    let app = AppState::from_gcx(gcx).await;
    let mut parent = crate::chat::types::ChatSession::new("crash-parent".into());
    parent.work_project_root = Some(source.clone());
    parent.set_runtime_state(SessionState::Generating, None);
    app.chat
        .sessions
        .write()
        .await
        .insert("crash-parent".into(), Arc::new(Mutex::new(parent)));
    (app, source)
}

#[test]
fn subprocess_crash_launch() {
    let Ok(root) = std::env::var("REFACT_TEST_CRASH_ROOT") else {
        return;
    };
    let root = PathBuf::from(root);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let (app, _source) = crash_fixture_app(&root).await;
        let marker = root.join("running");
        let _runner = crate::agents::spawn::install_test_runner(Arc::new(
            move |gcx, mut messages, config| {
                let marker = marker.clone();
                Box::pin(async move {
                    let app = AppState::from_gcx(gcx.clone()).await;
                    let id = config.chat_id.as_ref().unwrap();
                    let session = app.chat.sessions.read().await.get(id).cloned().unwrap();
                    let thread = session.lock().await.thread.clone();
                    messages.push(ChatMessage::new(
                        "assistant".into(),
                        "first boundary".into(),
                    ));
                    save_trajectory_as(gcx, &thread, &messages).await;
                    mirror_subchat_messages_into_session(&app, id, &messages).await;
                    app.agents
                        .update_progress(
                            config.background_agent_id.as_ref().unwrap(),
                            "first boundary saved".into(),
                            1,
                        )
                        .await
                        .unwrap();
                    app.agents
                        .add_usage(config.background_agent_id.as_ref().unwrap(), 23, Some(0.07))
                        .await
                        .unwrap();
                    std::fs::write(&marker, "running").unwrap();
                    std::future::pending().await
                })
            },
        ));
        crate::agents::spawn::spawn_background_agent(
            app.clone(),
            spawn_request("crash-parent", BgAgentKind::Subagent),
        )
        .await
        .unwrap();
        std::future::pending::<()>().await;
    });
}

#[serial(test_runner)]
#[tokio::test]
async fn killed_engine_process_leaves_a_recoverable_child_without_replay() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("repo");
    std::fs::create_dir_all(&source).unwrap();
    init_repo(&source);
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "agents::spawn_lifecycle_tests::subprocess_crash_launch",
            "--nocapture",
        ])
        .env("REFACT_TEST_CRASH_ROOT", temp.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let marker = temp.path().join("running");
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while !marker.exists() {
        if std::time::Instant::now() >= deadline || child.try_wait().unwrap().is_some() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("crash subprocess never reached its first saved boundary");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    let (app, _source) = crash_fixture_app(temp.path()).await;
    let records = app.agents.list_all().await;
    assert_eq!(records.len(), 1);
    let record = records.into_iter().next().unwrap();
    assert_eq!(record.status, BgAgentStatus::Interrupted);
    assert_eq!(record.tokens_used, 23);
    assert_eq!(record.cost_usd, Some(0.07));
    assert!(record.step_count <= 1);
    let child_chat_id = record.child_chat_id.clone().expect("child chat id");
    assert!(app.agent_executions.get(&child_chat_id).is_none());
    let recovered =
        crate::agents::spawn::recover_run_config(&app, "crash-parent", &record.agent_id)
            .await
            .unwrap();
    assert_eq!(
        recovered.config.chat_id.as_deref(),
        Some(child_chat_id.as_str())
    );
    assert!(!recovered.authority_migrated);
    let saved = load_trajectory_for_chat(app.gcx.clone(), &child_chat_id)
        .await
        .expect("child trajectory persisted before the crash");
    assert!(saved
        .messages
        .iter()
        .any(|message| message.content.content_text_only() == "first boundary"));
    let attempts = Arc::new(AtomicUsize::new(0));
    let _runner = {
        let attempts = attempts.clone();
        crate::agents::spawn::install_test_runner(Arc::new(move |_gcx, messages, config| {
            let attempts = attempts.clone();
            Box::pin(async move {
                attempts.fetch_add(1, Ordering::SeqCst);
                assert!(messages
                    .iter()
                    .any(|message| message.content.content_text_only() == "first boundary"));
                assert_eq!(
                    messages
                        .iter()
                        .filter(|message| message.extra.contains_key("agent_recovery"))
                        .count(),
                    0,
                    "no incomplete tool outcome existed, so nothing needed reconciling"
                );
                assert!(messages.iter().any(|message| {
                    message
                        .extra
                        .get("event")
                        .is_some_and(|event| event["source"] == "agents.resume")
                }));
                Ok(completed_result(messages, config))
            })
        }))
    };
    let resumed = crate::agents::spawn::resume_agent(
        app.clone(),
        "crash-parent",
        &record.agent_id,
        None,
        record.change_seq,
        None,
        true,
    )
    .await
    .unwrap();
    assert_eq!(resumed.run_generation, record.run_generation + 1);
    let done = wait_for_record(&app, "crash-parent", &record.agent_id, |record| {
        record.status.is_terminal()
    })
    .await;
    assert_eq!(done.status, BgAgentStatus::Completed, "{:?}", done.error);
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    assert_eq!(done.run_generation, record.run_generation + 1);
    assert_eq!(done.tokens_used, 23);
    assert_eq!(done.cost_usd, Some(0.07));
    app.agent_executions.shutdown().await;
}

#[serial(test_runner)]
#[tokio::test]
async fn panicking_child_runner_releases_capacity_and_terminalizes_honestly() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let fixture = repo_fixture().await;
    fixture
        .app
        .work_scheduler
        .configure(refact_work_core::CoordinationSettings {
            max_active_engine: 1,
            max_active_project: 1,
            max_active_root: 1,
            ..Default::default()
        })
        .unwrap();
    let parent_id = "panic-parent";
    let mut parent = crate::chat::types::ChatSession::new(parent_id.into());
    parent.work_project_root = Some(fixture.source.clone());
    parent.set_runtime_state(SessionState::Generating, None);
    fixture
        .app
        .chat
        .sessions
        .write()
        .await
        .insert(parent_id.into(), Arc::new(Mutex::new(parent)));
    let attempts = Arc::new(AtomicUsize::new(0));
    let _runner = {
        let attempts = attempts.clone();
        crate::agents::spawn::install_test_runner(Arc::new(move |_gcx, messages, config| {
            let attempts = attempts.clone();
            Box::pin(async move {
                if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    panic!("runner exploded while holding the only permit");
                }
                Ok(completed_result(messages, config))
            })
        }))
    };
    let crashed = await_completion(
        crate::agents::spawn::spawn_background_agent(
            fixture.app.clone(),
            spawn_request(parent_id, BgAgentKind::Subagent),
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(crashed.status, BgAgentStatus::Failed);
    assert!(crashed
        .error
        .as_deref()
        .is_some_and(|error| error.contains("panicked")));
    let child = crashed.child_chat_id.clone().expect("child chat");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let snapshot = fixture.app.work_scheduler.snapshot();
        let released = fixture.app.agent_executions.get(&child).is_none()
            && !fixture.app.agent_executions.task_active(&child)
            && snapshot.active == 0
            && snapshot.outstanding == 0;
        if released {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "panicking child left execution state behind: {snapshot:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let next = tokio::time::timeout(
        Duration::from_secs(30),
        await_completion(
            crate::agents::spawn::spawn_background_agent(
                fixture.app.clone(),
                spawn_request(parent_id, BgAgentKind::Subagent),
            )
            .await
            .unwrap(),
        ),
    )
    .await
    .expect("capacity returns after the panicking child");
    assert_eq!(next.status, BgAgentStatus::Completed, "{:?}", next.error);
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert_eq!(fixture.app.work_scheduler.snapshot().active, 0);
}

#[serial(test_runner)]
#[tokio::test]
async fn legacy_open_tool_authority_migrates_to_the_concrete_parent_ceiling_on_resume() {
    use sha2::Digest;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let fixture = repo_fixture().await;
    crate::client_state::refresh::publish_startup_modes(&fixture.app.gcx).await;
    let parent_id = "legacy-authority-parent";
    let mut parent = crate::chat::types::ChatSession::new(parent_id.into());
    parent.work_project_root = Some(fixture.source.clone());
    parent.thread.mode = "agent".into();
    parent.set_runtime_state(SessionState::Generating, None);
    let parent = Arc::new(Mutex::new(parent));
    fixture
        .app
        .chat
        .sessions
        .write()
        .await
        .insert(parent_id.into(), parent.clone());
    let attempts = Arc::new(AtomicUsize::new(0));
    let finished = Arc::new(Notify::new());
    let resumed_run = Arc::new(std::sync::Mutex::new(
        None::<(crate::subchat::ToolsPolicy, Vec<ChatMessage>)>,
    ));
    let _runner = {
        let attempts = attempts.clone();
        let finished = finished.clone();
        let resumed_run = resumed_run.clone();
        crate::agents::spawn::install_test_runner(Arc::new(move |gcx, mut messages, config| {
            let attempts = attempts.clone();
            let finished = finished.clone();
            let resumed_run = resumed_run.clone();
            Box::pin(async move {
                let app = AppState::from_gcx(gcx.clone()).await;
                let id = config.chat_id.as_ref().unwrap();
                let session = app.chat.sessions.read().await.get(id).cloned().unwrap();
                let thread = session.lock().await.thread.clone();
                if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    messages.push(ChatMessage::new("assistant".into(), "stopped early".into()));
                    save_trajectory_as(gcx, &thread, &messages).await;
                    mirror_subchat_messages_into_session(&app, id, &messages).await;
                    finish_stateful_subchat_session(&app, id, &config).await;
                    return Err("transport interrupted".into());
                }
                *resumed_run.lock().unwrap() = Some((config.tools.clone(), messages.clone()));
                let result = completed_result(messages, config);
                finished.notify_one();
                Ok(result)
            })
        }))
    };
    let stopped = await_completion(
        crate::agents::spawn::spawn_background_agent(
            fixture.app.clone(),
            spawn_request(parent_id, BgAgentKind::Subagent),
        )
        .await
        .unwrap(),
    )
    .await;
    let record = fixture.app.agents.get_any(&stopped.agent_id).await.unwrap();
    assert_eq!(record.status, BgAgentStatus::Failed);
    let storage = fixture.cache.join(".refact/background_agents");
    let launch_path = storage
        .join("launches")
        .join(format!("{}.json", record.agent_id));
    let run_path = storage.join("runs").join(format!(
        "{}.{}.json",
        record.agent_id, record.run_generation
    ));
    let mut launch: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&launch_path).unwrap()).unwrap();
    assert!(launch["config"]["tools"]["Only"].is_array());
    launch["config"]["tools"] = serde_json::json!("All");
    let launch_bytes = serde_json::to_vec(&launch).unwrap();
    std::fs::write(&launch_path, &launch_bytes).unwrap();
    let mut run: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&run_path).unwrap()).unwrap();
    run["config"]["tools"] = serde_json::json!("All");
    run["launch_digest"] = serde_json::json!(hex::encode(sha2::Sha256::digest(&launch_bytes)));
    std::fs::write(&run_path, serde_json::to_vec(&run).unwrap()).unwrap();
    parent.lock().await.active_command.allowed_tools = vec!["cat".into()];
    let concrete = serde_json::json!({"Only": ["cat"]});
    let recovered =
        crate::agents::spawn::recover_run_config(&fixture.app, parent_id, &record.agent_id)
            .await
            .unwrap();
    assert!(recovered.authority_migrated);
    assert_eq!(
        serde_json::to_value(&recovered.config.tools).unwrap(),
        concrete
    );
    let ccx = Arc::new(Mutex::new(
        crate::at_commands::at_commands::AtCommandsContext::new_from_app(
            fixture.app.clone(),
            4096,
            20,
            false,
            Vec::new(),
            parent_id.into(),
            None,
            "openai/gpt-4o".into(),
            None,
            None,
        )
        .await,
    ));
    let mut inspect = crate::tools::tool_background_agents::ToolAgentLifecycle {
        config_path: String::new(),
    };
    let (_, output) = crate::tools::tools_description::Tool::tool_execute(
        &mut inspect,
        ccx,
        &"inspect-legacy".into(),
        &std::collections::HashMap::from([
            ("agent_id".into(), serde_json::json!(record.agent_id)),
            ("action".into(), serde_json::json!("inspect")),
        ]),
    )
    .await
    .unwrap();
    let crate::call_validation::ContextEnum::ChatMessage(receipt) = &output[0] else {
        panic!("missing receipt")
    };
    let receipt: serde_json::Value =
        serde_json::from_str(&receipt.content.content_text_only()).unwrap();
    assert_eq!(receipt["tool_authority"]["migrated_from_legacy_all"], true);
    assert_eq!(receipt["tool_authority"]["tools"], concrete);
    assert_eq!(std::fs::read(&launch_path).unwrap(), launch_bytes);
    let resumed = crate::agents::spawn::resume_agent(
        fixture.app.clone(),
        parent_id,
        &record.agent_id,
        None,
        record.change_seq,
        None,
        true,
    )
    .await
    .unwrap();
    assert_eq!(resumed.run_generation, record.run_generation + 1);
    tokio::time::timeout(Duration::from_secs(30), finished.notified())
        .await
        .unwrap();
    let done = wait_for_record(&fixture.app, parent_id, &record.agent_id, |record| {
        record.status.is_terminal()
    })
    .await;
    assert_eq!(done.status, BgAgentStatus::Completed, "{:?}", done.error);
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    let (tools, messages) = resumed_run.lock().unwrap().clone().unwrap();
    assert_eq!(serde_json::to_value(&tools).unwrap(), concrete);
    let notice = messages
        .iter()
        .find(|message| {
            message
                .extra
                .get("event")
                .is_some_and(|event| event["source"] == "agents.authority_migrated")
        })
        .expect("migration notice");
    assert_eq!(notice.extra["event"]["payload"]["tools"], concrete);
    assert_eq!(
        notice.extra["event"]["payload"]["run_generation"],
        resumed.run_generation
    );
    assert_eq!(std::fs::read(&launch_path).unwrap(), launch_bytes);
    let migrated_run: serde_json::Value = serde_json::from_slice(
        &std::fs::read(storage.join("runs").join(format!(
            "{}.{}.json",
            record.agent_id, resumed.run_generation
        )))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(migrated_run["config"]["tools"], concrete);
    let settled =
        crate::agents::spawn::recover_run_config(&fixture.app, parent_id, &record.agent_id)
            .await
            .unwrap();
    assert!(!settled.authority_migrated);
    assert_eq!(
        serde_json::to_value(&settled.config.tools).unwrap(),
        concrete
    );
}

#[serial(test_runner)]
#[tokio::test]
async fn cold_restart_resumes_authoritative_child_without_replaying_unknown_effects() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let fixture = repo_fixture().await;
    let parent_id = "cold-parent";
    let mut parent = crate::chat::types::ChatSession::new(parent_id.into());
    parent.work_project_root = Some(fixture.source.clone());
    parent.set_runtime_state(SessionState::Generating, None);
    fixture
        .app
        .chat
        .sessions
        .write()
        .await
        .insert(parent_id.into(), Arc::new(Mutex::new(parent)));
    let entered = Arc::new(Notify::new());
    let attempts = Arc::new(AtomicUsize::new(0));
    let effect = fixture.source.join("once.txt");
    let _runner = crate::agents::spawn::install_test_runner({
        let entered = entered.clone();
        let attempts = attempts.clone();
        let effect = effect.clone();
        Arc::new(move |gcx, mut messages, config| {
            let entered = entered.clone();
            let attempts = attempts.clone();
            let effect = effect.clone();
            Box::pin(async move {
                let app = AppState::from_gcx(gcx.clone()).await;
                let id = config.chat_id.as_ref().unwrap();
                let session = app.chat.sessions.read().await.get(id).cloned().unwrap();
                if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    std::fs::write(&effect, "executed once").unwrap();
                    let mut call = ChatMessage::new("assistant".into(), "pending result".into());
                    call.message_id = "cold-call".into();
                    call.tool_calls = Some(
                        serde_json::from_value(serde_json::json!([{
                            "id":"cold-effect","type":"function","index":0,
                            "function":{"name":"shell","arguments":"{}"}
                        }]))
                        .unwrap(),
                    );
                    messages.push(call);
                    for (index, message) in messages.iter_mut().enumerate() {
                        if message.message_id.is_empty() {
                            message.message_id = format!("cold-{index}");
                        }
                    }
                    {
                        let mut session = session.lock().await;
                        session.replace_messages(messages);
                        session.goal_record_progress_with_cost(23, true, 7);
                    }
                    crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;
                    app.agents
                        .update_progress(
                            config.background_agent_id.as_ref().unwrap(),
                            "saved".into(),
                            1,
                        )
                        .await
                        .unwrap();
                    app.agents
                        .add_usage(config.background_agent_id.as_ref().unwrap(), 23, Some(0.07))
                        .await
                        .unwrap();
                    entered.notify_one();
                    return std::future::pending().await;
                }
                assert_eq!(std::fs::read_to_string(&effect).unwrap(), "executed once");
                assert_eq!(
                    messages
                        .iter()
                        .filter(|m| m.extra.contains_key("agent_recovery"))
                        .count(),
                    1
                );
                assert_eq!(
                    messages
                        .iter()
                        .filter(|m| m.message_id == "cold-call")
                        .count(),
                    1
                );
                let session = session.lock().await;
                let goal = session.goal.as_ref().unwrap();
                assert_eq!(goal.progress.tokens_used, 23);
                assert!(!session.goal_ledger.is_empty());
                assert_eq!(
                    refact_chat_api::goal_role::current_goal_plan(
                        &messages,
                        crate::runtime_settings::plan_projection_limits(),
                        false,
                    )
                    .unwrap()
                    .content,
                    "Preserve this plan",
                );
                drop(session);
                Ok(completed_result(messages, config))
            })
        })
    });
    let mut request = spawn_request(parent_id, BgAgentKind::Subagent);
    request.plan = Some("Preserve this plan".into());
    request.goal = Some(SpawnGoal {
        content: "Continue safely".into(),
        criteria: Vec::new(),
        budget: None,
    });
    let handle = crate::agents::spawn::spawn_background_agent(fixture.app.clone(), request)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), entered.notified())
        .await
        .unwrap();
    fixture
        .app
        .agents
        .flush_pending_writes_for_test()
        .await
        .unwrap();
    fixture
        .app
        .agent_executions
        .interrupt_tasks_for_test()
        .await;
    let new_gcx = crate::global_context::tests::make_test_gcx_with_dirs(
        fixture.cache.clone(),
        fixture._temp.path().join("config"),
    )
    .await;
    *new_gcx.documents_state.workspace_folders.lock().unwrap() = vec![fixture.source.clone()];
    let caps = fixture
        .app
        .gcx
        .caps_state
        .read()
        .await
        .caps
        .clone()
        .unwrap();
    crate::global_context::tests::install_stamped_caps(
        &new_gcx,
        caps,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .await;
    let restarted = AppState::from_gcx(new_gcx).await;
    let mut parent = crate::chat::types::ChatSession::new(parent_id.into());
    parent.work_project_root = Some(fixture.source.clone());
    parent.set_runtime_state(SessionState::Generating, None);
    restarted
        .chat
        .sessions
        .write()
        .await
        .insert(parent_id.into(), Arc::new(Mutex::new(parent)));
    let record = restarted.agents.get_any(&handle.agent_id).await.unwrap();
    assert_eq!(record.status, BgAgentStatus::Interrupted);
    assert!(restarted
        .agent_executions
        .saved_config(&record.agent_id)
        .is_none());
    assert!(!restarted
        .chat
        .sessions
        .read()
        .await
        .contains_key(&handle.child_chat_id));
    let run_path = fixture
        .cache
        .join(".refact/background_agents/runs")
        .join(format!("{}.1.json", record.agent_id));
    let run_bytes = std::fs::read(&run_path).unwrap();
    for invalid in [b"{".as_slice(), b"{}".as_slice()] {
        std::fs::write(&run_path, invalid).unwrap();
        assert!(
            crate::agents::spawn::recover_run_config(&restarted, parent_id, &record.agent_id)
                .await
                .is_err()
        );
        assert_eq!(
            restarted
                .agents
                .get_any(&record.agent_id)
                .await
                .unwrap()
                .change_seq,
            record.change_seq
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }
    std::fs::remove_file(&run_path).unwrap();
    assert!(
        crate::agents::spawn::recover_run_config(&restarted, parent_id, &record.agent_id)
            .await
            .is_err()
    );
    std::fs::write(&run_path, &run_bytes).unwrap();
    let mut altered: serde_json::Value = serde_json::from_slice(&run_bytes).unwrap();
    altered["run_generation"] = serde_json::json!(2);
    std::fs::write(&run_path, serde_json::to_vec(&altered).unwrap()).unwrap();
    assert!(
        crate::agents::spawn::recover_run_config(&restarted, parent_id, &record.agent_id)
            .await
            .is_err()
    );
    std::fs::write(&run_path, &run_bytes).unwrap();
    let config = crate::agents::spawn::recover_run_config(&restarted, parent_id, &record.agent_id)
        .await
        .unwrap()
        .config;
    assert_eq!(
        config.chat_id.as_deref(),
        Some(handle.child_chat_id.as_str())
    );
    assert!(!restarted
        .chat
        .sessions
        .read()
        .await
        .contains_key(&handle.child_chat_id));
    assert!(crate::agents::spawn::resume_agent(
        restarted.clone(),
        parent_id,
        &record.agent_id,
        None,
        record.change_seq,
        None,
        false
    )
    .await
    .unwrap_err()
    .contains("incomplete tool results"));
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    let ccx = Arc::new(Mutex::new(
        crate::at_commands::at_commands::AtCommandsContext::new_from_app(
            restarted.clone(),
            4096,
            20,
            false,
            Vec::new(),
            parent_id.into(),
            None,
            "openai/gpt-4o".into(),
            None,
            None,
        )
        .await,
    ));
    let mut inspect = crate::tools::tool_background_agents::ToolAgentLifecycle {
        config_path: String::new(),
    };
    let (_, output) = crate::tools::tools_description::Tool::tool_execute(
        &mut inspect,
        ccx,
        &"inspect-cold".into(),
        &std::collections::HashMap::from([
            ("agent_id".into(), serde_json::json!(record.agent_id)),
            ("action".into(), serde_json::json!("inspect")),
        ]),
    )
    .await
    .unwrap();
    let crate::call_validation::ContextEnum::ChatMessage(receipt) = &output[0] else {
        panic!("missing receipt")
    };
    let receipt: serde_json::Value =
        serde_json::from_str(&receipt.content.content_text_only()).unwrap();
    assert_eq!(receipt["resume_configuration_available"], true);
    assert_eq!(receipt["original_scope_available"], true);
    assert_eq!(receipt["run_generation"], 1);
    assert!(restarted
        .agent_executions
        .saved_config(&record.agent_id)
        .is_none());
    assert_eq!(
        restarted
            .agents
            .get_any(&record.agent_id)
            .await
            .unwrap()
            .change_seq,
        record.change_seq
    );
    let queued = crate::agents::spawn::resume_agent(
        restarted.clone(),
        parent_id,
        &record.agent_id,
        None,
        record.change_seq,
        None,
        true,
    )
    .await
    .unwrap();
    assert_eq!(queued.run_generation, 2);
    let done = wait_for_record(&restarted, parent_id, &record.agent_id, |r| {
        r.status.is_terminal()
    })
    .await;
    assert_eq!(done.status, BgAgentStatus::Completed, "{:?}", done.error);
    assert_eq!(done.tokens_used, 23);
    assert_eq!(done.step_count, 1);
    assert_eq!(done.cost_usd, Some(0.07));
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    restarted.agent_executions.shutdown().await;
}

#[serial(test_runner)]
#[tokio::test]
async fn unacknowledged_resume_cancellation_never_dispatches_or_changes_history() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    for shutdown in [false, true] {
        let fixture = repo_fixture().await;
        let parent_id = "resume-ack-parent";
        let mut parent = crate::chat::types::ChatSession::new(parent_id.into());
        parent.work_project_root = Some(fixture.source.clone());
        parent.set_runtime_state(SessionState::Generating, None);
        fixture
            .app
            .chat
            .sessions
            .write()
            .await
            .insert(parent_id.into(), Arc::new(Mutex::new(parent)));
        let attempts = Arc::new(AtomicUsize::new(0));
        let seen = attempts.clone();
        let _runner =
            crate::agents::spawn::install_test_runner(Arc::new(move |gcx, messages, config| {
                let seen = seen.clone();
                Box::pin(async move {
                    seen.fetch_add(1, Ordering::SeqCst);
                    let app = AppState::from_gcx(gcx.clone()).await;
                    let id = config.chat_id.as_ref().unwrap();
                    let session = app.chat.sessions.read().await.get(id).cloned().unwrap();
                    let thread = session.lock().await.thread.clone();
                    save_trajectory_as(gcx, &thread, &messages).await;
                    mirror_subchat_messages_into_session(&app, id, &messages).await;
                    finish_stateful_subchat_session(&app, id, &config).await;
                    Err("recoverable test interruption".into())
                })
            }));
        let stopped = await_completion(
            crate::agents::spawn::spawn_background_agent(
                fixture.app.clone(),
                spawn_request(parent_id, BgAgentKind::Subagent),
            )
            .await
            .unwrap(),
        )
        .await;
        let child = stopped.child_chat_id.as_deref().unwrap();
        let saved = load_trajectory_for_chat(fixture.app.gcx.clone(), child)
            .await
            .expect("fake runner persisted the authoritative trajectory before mirroring it");
        let saved_messages = serde_json::to_value(&saved.messages).unwrap();
        let session = fixture
            .app
            .chat
            .sessions
            .read()
            .await
            .get(child)
            .cloned()
            .unwrap();
        let original = serde_json::to_value(&session.lock().await.messages).unwrap();
        let record = fixture.app.agents.get_any(&stopped.agent_id).await.unwrap();
        let (send, receive) = tokio::sync::oneshot::channel();
        let queued = crate::agents::spawn::resume_agent_inner(
            fixture.app.clone(),
            parent_id,
            &record.agent_id,
            None,
            record.change_seq,
            Some("not authorized until acknowledgement".into()),
            false,
            receive,
        )
        .await
        .unwrap();
        assert_eq!(queued.run_generation, record.run_generation + 1);
        if shutdown {
            tokio::time::timeout(
                Duration::from_secs(10),
                fixture.app.agent_executions.shutdown(),
            )
            .await
            .unwrap();
            assert!(send.send(()).is_err());
        } else {
            drop(send);
        }
        let cancelled = wait_for_record(&fixture.app, parent_id, &record.agent_id, |record| {
            record.status.is_terminal()
        })
        .await;
        assert_eq!(cancelled.status, BgAgentStatus::Cancelled);
        tokio::time::timeout(
            Duration::from_secs(10),
            fixture.app.agent_executions.shutdown(),
        )
        .await
        .unwrap();
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert_eq!(
            serde_json::to_value(&session.lock().await.messages).unwrap(),
            original
        );
        let after = load_trajectory_for_chat(fixture.app.gcx.clone(), child)
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(after.messages).unwrap(),
            saved_messages
        );
        assert_eq!(fixture.app.work_scheduler.snapshot().outstanding, 0);
    }
}

#[serial(test_runner)]
#[tokio::test]
async fn queued_resume_revalidates_scope_history_and_pause_without_dispatch() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    for mutation in ["scope", "disk", "session", "pause"] {
        let fixture = repo_fixture().await;
        let parent_id = "resume-race-parent";
        let mut parent = crate::chat::types::ChatSession::new(parent_id.into());
        parent.work_project_root = Some(fixture.source.clone());
        parent.set_runtime_state(SessionState::Generating, None);
        let parent = Arc::new(Mutex::new(parent));
        fixture
            .app
            .chat
            .sessions
            .write()
            .await
            .insert(parent_id.into(), parent.clone());
        let attempts = Arc::new(AtomicUsize::new(0));
        let dispatched_with = Arc::new(std::sync::Mutex::new(Vec::<ChatMessage>::new()));
        let _runner = crate::agents::spawn::install_test_runner({
            let (attempts, dispatched_with) = (attempts.clone(), dispatched_with.clone());
            Arc::new(move |gcx, messages, config| {
                let (attempts, dispatched_with) = (attempts.clone(), dispatched_with.clone());
                Box::pin(async move {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    *dispatched_with.lock().unwrap() = messages.clone();
                    let app = AppState::from_gcx(gcx.clone()).await;
                    let id = config.chat_id.as_ref().unwrap();
                    let session = app.chat.sessions.read().await.get(id).cloned().unwrap();
                    let thread = session.lock().await.thread.clone();
                    save_trajectory_as(gcx, &thread, &messages).await;
                    finish_stateful_subchat_session(&app, id, &config).await;
                    Err("recoverable interruption".into())
                })
            })
        });
        let mut request = spawn_request(parent_id, BgAgentKind::Subagent);
        request.goal = Some(SpawnGoal {
            content: "Preserve pause".into(),
            criteria: Vec::new(),
            budget: None,
        });
        let stopped = await_completion(
            crate::agents::spawn::spawn_background_agent(fixture.app.clone(), request)
                .await
                .unwrap(),
        )
        .await;
        let child = stopped.child_chat_id.clone().unwrap();
        let session = fixture
            .app
            .chat
            .sessions
            .read()
            .await
            .get(&child)
            .cloned()
            .unwrap();
        let mut limits = crate::file_activity::settings();
        limits.max_active_engine = 1;
        limits.max_active_project = 1;
        limits.max_active_root = 1;
        fixture.app.work_scheduler.configure(limits).unwrap();
        let blocker = fixture
            .app
            .work_scheduler
            .reserve(refact_work_core::AdmissionRequest::new(
                refact_work_core::WorkKey::background_agent("blocker").run(1),
                refact_work_core::WorkScope::new(
                    refact_work_core::ProjectKey::new("blocker"),
                    refact_work_core::CheckoutKey::new("blocker"),
                ),
            ))
            .unwrap()
            .acquire()
            .await
            .unwrap();
        let queued = crate::agents::spawn::resume_agent(
            fixture.app.clone(),
            parent_id,
            &stopped.agent_id,
            None,
            stopped.change_seq,
            None,
            false,
        )
        .await
        .unwrap();
        assert_eq!(queued.status, BgAgentStatus::Queued);
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        let foreign = tempfile::tempdir().unwrap();
        match mutation {
            "scope" => parent.lock().await.work_project_root = Some(foreign.path().to_path_buf()),
            "disk" => {
                crate::chat::trajectories::wait_live_writer_for_test(&fixture.app, &session).await;
                let removed = fixture
                    .app
                    .chat
                    .sessions
                    .write()
                    .await
                    .remove(&child)
                    .unwrap();
                assert!(Arc::ptr_eq(&removed, &session));
                let mut trajectory = load_trajectory_for_chat(fixture.app.gcx.clone(), &child)
                    .await
                    .unwrap();
                trajectory
                    .messages
                    .push(ChatMessage::new("user".into(), "new user edit".into()));
                save_trajectory_as(
                    fixture.app.gcx.clone(),
                    &trajectory.thread,
                    &trajectory.messages,
                )
                .await;
            }
            "session" => {
                session
                    .lock()
                    .await
                    .add_message(ChatMessage::new("user".into(), "new user edit".into()));
            }
            "pause" => {
                session
                    .lock()
                    .await
                    .goal_set_status(crate::chat::types::GoalStatus::Paused);
            }
            _ => unreachable!(),
        }
        drop(blocker);
        let terminal = wait_for_record(&fixture.app, parent_id, &stopped.agent_id, |r| {
            r.status.is_terminal()
        })
        .await;
        assert_eq!(
            terminal.status,
            BgAgentStatus::Failed,
            "{mutation}: {:?}",
            terminal.error
        );
        // The accepted run owns the child: what lands in its history while the
        // run waits is the run's input, not a reason to refuse it. A changed
        // scope, a lost registration and a paused goal still refuse it.
        let dispatched = if mutation == "session" { 2 } else { 1 };
        assert_eq!(attempts.load(Ordering::SeqCst), dispatched, "{mutation}");
        if mutation == "session" {
            assert!(dispatched_with
                .lock()
                .unwrap()
                .iter()
                .any(|m| m.content.content_text_only() == "new user edit"));
            assert!(session
                .lock()
                .await
                .messages
                .iter()
                .any(|m| m.content.content_text_only() == "new user edit"));
        }
        if mutation == "pause" {
            assert_eq!(
                session.lock().await.goal.as_ref().unwrap().status,
                crate::chat::types::GoalStatus::Paused
            );
        }
        fixture.app.agent_executions.shutdown().await;
        assert_eq!(fixture.app.work_scheduler.snapshot().active, 0);
    }
}

#[serial(test_runner)]
#[tokio::test]
async fn dirty_non_runner_owned_session_is_not_overwritten_by_the_mirror() {
    let fixture = repo_fixture().await;
    let chat_id = "mirror-dirty-guard";
    let session = Arc::new(Mutex::new(crate::chat::types::ChatSession::new(
        chat_id.to_string(),
    )));
    {
        let mut guarded = session.lock().await;
        guarded.add_message(ChatMessage::new("user".to_string(), "mine".to_string()));
        assert!(guarded.trajectory_dirty);
    }
    fixture
        .app
        .chat
        .sessions
        .write()
        .await
        .insert(chat_id.to_string(), session.clone());

    mirror_subchat_messages_into_session(
        &fixture.app,
        chat_id,
        &[ChatMessage::new(
            "assistant".to_string(),
            "runner".to_string(),
        )],
    )
    .await;

    let session = session.lock().await;
    assert_eq!(session.messages.len(), 1);
    assert_eq!(
        session.messages[0].content.content_text_only(),
        "mine".to_string()
    );
}

async fn wait_until_slot_released(app: &AppState, child_chat_id: &str) {
    tokio::time::timeout(Duration::from_secs(30), async {
        while app.agent_executions.get(child_chat_id).is_some()
            || app.agent_executions.task_active(child_chat_id)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("child released its execution slot");
}

fn notice_source(message: &ChatMessage) -> Option<&str> {
    message.extra.get("event")?.get("source")?.as_str()
}

#[serial(test_runner)]
#[tokio::test]
async fn closed_child_releases_its_slot_and_resumes_the_same_trajectory_next_generation() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let fixture = repo_fixture().await;
    let parent_id = "close-resume-parent";
    let mut parent = crate::chat::types::ChatSession::new(parent_id.into());
    parent.work_project_root = Some(fixture.source.clone());
    parent.set_runtime_state(SessionState::Generating, None);
    fixture
        .app
        .chat
        .sessions
        .write()
        .await
        .insert(parent_id.into(), Arc::new(Mutex::new(parent)));
    let attempts = Arc::new(AtomicUsize::new(0));
    let running = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let finished = Arc::new(Notify::new());
    let _runner = {
        let attempts = attempts.clone();
        let running = running.clone();
        let release = release.clone();
        let finished = finished.clone();
        crate::agents::spawn::install_test_runner(Arc::new(move |gcx, mut messages, config| {
            let attempts = attempts.clone();
            let running = running.clone();
            let release = release.clone();
            let finished = finished.clone();
            Box::pin(async move {
                let app = AppState::from_gcx(gcx.clone()).await;
                let id = config.chat_id.as_ref().unwrap().clone();
                let session = app.chat.sessions.read().await.get(&id).cloned().unwrap();
                let thread = session.lock().await.thread.clone();
                if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    messages.push(ChatMessage::new(
                        "assistant".into(),
                        "first pass before the close".into(),
                    ));
                    save_trajectory_as(gcx, &thread, &messages).await;
                    mirror_subchat_messages_into_session(&app, &id, &messages).await;
                    finish_stateful_subchat_session(&app, &id, &config).await;
                    running.notify_one();
                    release.notified().await;
                    return Err("Aborted after the parent closed this child".into());
                }
                assert!(messages
                    .iter()
                    .any(|message| message.content.content_text_only()
                        == "first pass before the close"));
                let notice = messages
                    .iter()
                    .rev()
                    .find(|message| notice_source(message) == Some("agents.resume"))
                    .expect("closed children carry an explicit resume notice");
                assert_eq!(
                    notice.extra["event"]["payload"]["previous_status"],
                    "closed"
                );
                assert!(messages.iter().any(
                    |message| message.content.content_text_only() == "Finish what you started."
                ));
                let mut messages = messages;
                messages.push(ChatMessage::new(
                    "assistant".into(),
                    "closed work done".into(),
                ));
                save_trajectory_as(gcx, &thread, &messages).await;
                mirror_subchat_messages_into_session(&app, &id, &messages).await;
                finish_stateful_subchat_session(&app, &id, &config).await;
                finished.notify_one();
                Ok(SubchatResult {
                    messages,
                    metering: serde_json::Map::new(),
                    chat_id: Some(id),
                    aborted: false,
                })
            })
        }))
    };
    let handle = crate::agents::spawn::spawn_background_agent(
        fixture.app.clone(),
        spawn_request(parent_id, BgAgentKind::Subagent),
    )
    .await
    .unwrap();
    let agent_id = handle.agent_id.clone();
    let child_chat_id = handle.child_chat_id.clone();
    tokio::time::timeout(Duration::from_secs(30), running.notified())
        .await
        .expect("first attempt started");
    let live = fixture.app.agents.get_any(&agent_id).await.unwrap();
    assert!(!live.status.is_terminal());

    let (closed, already) = crate::agents::lifecycle::close_agent(
        fixture.app.clone(),
        parent_id,
        &agent_id,
        Some(live.run_generation),
        Some("paused by the parent".into()),
    )
    .await
    .unwrap();
    assert!(!already);
    assert_eq!(closed.status, BgAgentStatus::Closed);
    assert!(closed.status.is_terminal());
    assert!(fixture.app.agent_executions.get(&child_chat_id).is_none());

    release.notify_one();
    let late = await_completion(handle).await;
    assert_eq!(
        late.status,
        BgAgentStatus::Closed,
        "a late runner exit must not rewrite the close"
    );
    wait_until_slot_released(&fixture.app, &child_chat_id).await;
    assert_eq!(attempts.load(Ordering::SeqCst), 1);

    let stopped = fixture.app.agents.get_any(&agent_id).await.unwrap();
    assert_eq!(stopped.status, BgAgentStatus::Closed);
    assert_eq!(
        stopped.close_reason.as_deref(),
        Some("paused by the parent")
    );
    let resumed = crate::agents::spawn::resume_agent(
        fixture.app.clone(),
        parent_id,
        &agent_id,
        None,
        stopped.change_seq,
        Some("Finish what you started.".into()),
        false,
    )
    .await
    .unwrap();
    assert_eq!(resumed.status, BgAgentStatus::Queued);
    assert_eq!(
        resumed.child_chat_id.as_deref(),
        Some(child_chat_id.as_str())
    );
    assert_eq!(resumed.run_generation, stopped.run_generation + 1);
    assert_eq!(resumed.created_at, stopped.created_at);
    assert!(resumed.close_reason.is_none());
    assert_eq!(resumed.previous_runs.len(), 1);
    assert_eq!(resumed.previous_runs[0].status, BgAgentStatus::Closed);
    assert_eq!(resumed.previous_runs[0].run_generation, 1);

    tokio::time::timeout(Duration::from_secs(30), finished.notified())
        .await
        .expect("resumed attempt finished");
    let done = wait_for_record(&fixture.app, parent_id, &agent_id, |record| {
        record.status.is_terminal()
    })
    .await;
    assert_eq!(done.status, BgAgentStatus::Completed);
    assert_eq!(done.run_generation, 2);
    assert_eq!(done.result_summary.as_deref(), Some("closed work done"));
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
}

async fn publish_caps_with(app: &AppState, edit: impl FnOnce(&mut crate::caps::CodeAssistantCaps)) {
    let current = app.gcx.caps_state.read().await.caps.clone().unwrap();
    let mut caps = (*current).clone();
    edit(&mut caps);
    crate::global_context::tests::install_stamped_caps(
        &app.gcx,
        Arc::new(caps),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .await;
}

#[serial(test_runner)]
#[tokio::test]
async fn inherited_continuation_accepts_live_model_mode_and_cap_but_legacy_recovery_does_not() {
    for field in ["model", "mode", "cap", "model_replacement"] {
        let fixture = repo_fixture().await;
        let parent_id = "live-config-parent";
        let mut request = spawn_request(parent_id, BgAgentKind::Subagent);
        if field == "model_replacement" {
            std::fs::write(fixture.source.join(".git/info/exclude"), ".refact/\n").unwrap();
            request.worktree_mode = SpawnWorktreeMode::Isolated {
                auto_merge: true,
            };
        }
        fixture.install_parent(&request).await;
        publish_caps_with(&fixture.app, |caps| {
            let mut alternate = (**caps.chat_models.get("openai/gpt-4o").unwrap()).clone();
            alternate.base.id = "test/live-model".into();
            caps.chat_models
                .insert("test/live-model".into(), Arc::new(alternate));
        })
        .await;
        request.parent_inherited_launch = Some(crate::agents::spawn::ParentInheritedLaunch {
            thread: ThreadParams {
                mode: "agent".into(),
                allow_mcp_tools: false,
                ..Default::default()
            },
            context_messages: Vec::new(),
            parent_instructions: None,
        });
        let observed = Arc::new(Mutex::new(Vec::new()));
        let _runner = {
            let observed = observed.clone();
            crate::agents::spawn::install_test_runner(Arc::new(move |gcx, mut messages, config| {
                let observed = observed.clone();
                Box::pin(async move {
                    let app = AppState::from_gcx(gcx.clone()).await;
                    let id = config.chat_id.as_ref().unwrap().clone();
                    let session = app.chat.sessions.read().await.get(&id).cloned().unwrap();
                    let thread = session.lock().await.thread.clone();
                    if let Some(worktree) = &config.worktree {
                        let generation = app
                            .agents
                            .get_any(config.background_agent_id.as_ref().unwrap())
                            .await
                            .unwrap()
                            .run_generation;
                        std::fs::write(
                            worktree.root.join(format!("generation-{generation}.txt")),
                            "done\n",
                        )
                        .unwrap();
                    }
                    observed.lock().await.push((
                        config.model.clone(),
                        config.mode.clone(),
                        config.context_tokens_cap(),
                        thread.clone(),
                    ));
                    messages.push(ChatMessage::new("assistant".into(), "done".into()));
                    save_trajectory_as(gcx, &thread, &messages).await;
                    mirror_subchat_messages_into_session(&app, &id, &messages).await;
                    finish_stateful_subchat_session(&app, &id, &config).await;
                    Ok(SubchatResult {
                        messages,
                        metering: serde_json::Map::new(),
                        chat_id: Some(id),
                        aborted: false,
                    })
                })
            }))
        };
        let handle = crate::agents::spawn::spawn_background_agent(fixture.app.clone(), request)
            .await
            .unwrap();
        let agent_id = handle.agent_id.clone();
        let child_id = handle.child_chat_id.clone();
        assert_eq!(
            await_completion(handle).await.status,
            BgAgentStatus::Completed
        );
        wait_until_slot_released(&fixture.app, &child_id).await;
        let child = fixture
            .app
            .chat
            .sessions
            .read()
            .await
            .get(&child_id)
            .cloned()
            .unwrap();
        let expected = {
            let mut session = child.lock().await;
            match field {
                "model" | "model_replacement" => session.thread.model = "test/live-model".into(),
                "mode" => session.thread.mode = "ask".into(),
                "cap" => session.thread.context_tokens_cap = Some(8192),
                _ => unreachable!(),
            }
            session.thread.allow_mcp_tools = true;
            session.thread.allow_skills_tools = false;
            session.increment_version();
            session.thread.clone()
        };
        let before = fixture.app.agents.get_any(&agent_id).await.unwrap();
        if field == "model_replacement" {
            assert_eq!(before.merge_status.as_deref(), Some("merged"));
        }
        crate::agents::spawn::resume_agent(
            fixture.app.clone(),
            parent_id,
            &agent_id,
            None,
            before.change_seq,
            Some("Continue".into()),
            false,
        )
        .await
        .unwrap();
        let done = wait_for_record(&fixture.app, parent_id, &agent_id, |record| {
            record.run_generation == 2 && record.status.is_terminal()
        })
        .await;
        assert_eq!(
            done.status,
            BgAgentStatus::Completed,
            "{field}: {:?}",
            done.error
        );
        assert_eq!(
            done.model, "openai/gpt-4o",
            "registry model remains launch metadata"
        );
        wait_until_slot_released(&fixture.app, &child_id).await;
        let observed = observed.lock().await;
        assert_eq!(observed.len(), 2, "{field}");
        let (model, mode, cap, thread) = &observed[1];
        assert_eq!(model, &expected.model);
        assert_eq!(mode, &expected.mode);
        assert_eq!(*cap, expected.context_tokens_cap);
        assert_eq!(thread.model, expected.model);
        assert_eq!(thread.mode, expected.mode);
        assert_eq!(thread.context_tokens_cap, expected.context_tokens_cap);
        assert!(!thread.allow_mcp_tools, "must not widen accepted grant");
        assert!(
            !thread.allow_skills_tools,
            "child restriction must survive resume"
        );
        drop(observed);
        fixture.app.chat.sessions.write().await.remove(&child_id);
        let recovered =
            crate::agents::spawn::recover_run_config(&fixture.app, parent_id, &agent_id)
                .await
                .unwrap()
                .config;
        assert_eq!(recovered.model, expected.model);
        assert_eq!(recovered.mode, expected.mode);
        assert_eq!(recovered.context_tokens_cap(), expected.context_tokens_cap);
        fixture
            .app
            .agents
            .flush_pending_writes_for_test()
            .await
            .unwrap();
        let run_path = fixture
            .cache
            .join(".refact/background_agents/runs")
            .join(format!("{agent_id}.2.json"));
        let bytes = std::fs::read(&run_path).unwrap();
        for (key, value) in [
            ("mode", serde_json::json!("")),
            ("model", serde_json::json!("missing/model")),
            ("cap", serde_json::json!(0)),
        ] {
            let mut invalid: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            let thread_key = if key == "cap" {
                "context_tokens_cap"
            } else {
                key
            };
            invalid["config"]["parent_inherited_launch"][thread_key] = value.clone();
            if key != "cap" {
                invalid["config"][key] = value;
            }
            std::fs::write(&run_path, serde_json::to_vec(&invalid).unwrap()).unwrap();
            assert!(
                crate::agents::spawn::recover_run_config(&fixture.app, parent_id, &agent_id)
                    .await
                    .is_err(),
                "invalid {key}"
            );
        }
        std::fs::write(&run_path, bytes).unwrap();
    }

    for field in ["model", "mode", "cap"] {
        let fixture = repo_fixture().await;
        let parent_id = "legacy-live-config-parent";
        let request = spawn_request(parent_id, BgAgentKind::Subagent);
        fixture.install_parent(&request).await;
        publish_caps_with(&fixture.app, |caps| {
            let alternate = caps.chat_models.get("openai/gpt-4o").unwrap().clone();
            caps.chat_models.insert("test/live-model".into(), alternate);
        })
        .await;
        let _runner = crate::agents::spawn::install_test_runner(Arc::new(|_, messages, config| {
            Box::pin(async move { Ok(completed_result(messages, config)) })
        }));
        let handle = crate::agents::spawn::spawn_background_agent(fixture.app.clone(), request)
            .await
            .unwrap();
        let agent_id = handle.agent_id.clone();
        let child_id = handle.child_chat_id.clone();
        assert_eq!(
            await_completion(handle).await.status,
            BgAgentStatus::Completed
        );
        wait_until_slot_released(&fixture.app, &child_id).await;
        fixture
            .app
            .agents
            .flush_pending_writes_for_test()
            .await
            .unwrap();
        let run_path = fixture
            .cache
            .join(".refact/background_agents/runs")
            .join(format!("{agent_id}.1.json"));
        let mut invalid: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&run_path).unwrap()).unwrap();
        match field {
            "model" => invalid["config"]["model"] = serde_json::json!("test/live-model"),
            "mode" => invalid["config"]["mode"] = serde_json::json!("ask"),
            "cap" => {
                invalid["config"]["n_ctx"] = serde_json::json!(8192);
                invalid["config"]["implicit_context_window"] = serde_json::json!(false);
            }
            _ => unreachable!(),
        }
        std::fs::write(&run_path, serde_json::to_vec(&invalid).unwrap()).unwrap();
        assert!(
            crate::agents::spawn::recover_run_config(&fixture.app, parent_id, &agent_id)
                .await
                .is_err(),
            "legacy {field}"
        );
    }
}

#[serial(test_runner)]
#[tokio::test]
async fn completed_child_takes_a_continued_turn_without_rewriting_its_completion() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let fixture = repo_fixture().await;
    let parent_id = "continued-turn-parent";
    let mut parent = crate::chat::types::ChatSession::new(parent_id.into());
    parent.work_project_root = Some(fixture.source.clone());
    parent.set_runtime_state(SessionState::Generating, None);
    fixture
        .app
        .chat
        .sessions
        .write()
        .await
        .insert(parent_id.into(), Arc::new(Mutex::new(parent)));
    let attempts = Arc::new(AtomicUsize::new(0));
    let finished = Arc::new(Notify::new());
    let _runner = {
        let attempts = attempts.clone();
        let finished = finished.clone();
        crate::agents::spawn::install_test_runner(Arc::new(move |gcx, mut messages, config| {
            let attempts = attempts.clone();
            let finished = finished.clone();
            Box::pin(async move {
                let app = AppState::from_gcx(gcx.clone()).await;
                let id = config.chat_id.as_ref().unwrap().clone();
                let session = app.chat.sessions.read().await.get(&id).cloned().unwrap();
                let thread = session.lock().await.thread.clone();
                let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                if attempt == 1 {
                    assert_eq!(thread.temperature, Some(0.83));
                    assert_eq!(
                        config.parent_inherited_launch.as_ref().unwrap().temperature,
                        Some(0.83)
                    );
                    assert!(messages
                        .iter()
                        .any(|message| message.content.content_text_only() == "first answer"));
                    let notice = messages
                        .iter()
                        .rev()
                        .find(|message| notice_source(message) == Some("agents.continued_turn"))
                        .expect("a continued turn is announced as such, not as a recovery");
                    assert_eq!(
                        notice.extra["event"]["payload"]["previous_status"],
                        "completed"
                    );
                    assert!(notice.content.content_text_only().contains("preserved"));
                    assert!(messages
                        .iter()
                        .all(|message| { notice_source(message) != Some("agents.resume") }));
                }
                messages.push(ChatMessage::new(
                    "assistant".into(),
                    if attempt == 0 {
                        "first answer"
                    } else {
                        "second answer"
                    }
                    .into(),
                ));
                save_trajectory_as(gcx, &thread, &messages).await;
                mirror_subchat_messages_into_session(&app, &id, &messages).await;
                finish_stateful_subchat_session(&app, &id, &config).await;
                if attempt == 1 {
                    finished.notify_one();
                }
                Ok(SubchatResult {
                    messages,
                    metering: serde_json::Map::new(),
                    chat_id: Some(id),
                    aborted: false,
                })
            })
        }))
    };
    let mut request = spawn_request(parent_id, BgAgentKind::Subagent);
    request.parent_inherited_launch = Some(crate::agents::spawn::ParentInheritedLaunch {
        thread: ThreadParams {
            temperature: Some(0.12),
            ..Default::default()
        },
        context_messages: Vec::new(),
        parent_instructions: None,
    });
    let handle = crate::agents::spawn::spawn_background_agent(fixture.app.clone(), request)
        .await
        .unwrap();
    let agent_id = handle.agent_id.clone();
    let child_chat_id = handle.child_chat_id.clone();
    let completed = await_completion(handle).await;
    assert_eq!(completed.status, BgAgentStatus::Completed);
    assert_eq!(completed.result_summary.as_deref(), Some("first answer"));
    wait_until_slot_released(&fixture.app, &child_chat_id).await;

    let child_session = fixture
        .app
        .chat
        .sessions
        .read()
        .await
        .get(&child_chat_id)
        .cloned()
        .unwrap();
    {
        let mut session = child_session.lock().await;
        session.thread.temperature = Some(0.83);
        session.increment_version();
    }
    let before = fixture.app.agents.get_any(&agent_id).await.unwrap();
    let queued = crate::agents::spawn::resume_agent(
        fixture.app.clone(),
        parent_id,
        &agent_id,
        None,
        before.change_seq,
        Some("Now do the second half.".into()),
        false,
    )
    .await
    .unwrap();
    assert_eq!(
        queued.status,
        BgAgentStatus::Queued,
        "a continuation request is queued, never reported as the earlier completion"
    );
    assert_eq!(queued.run_generation, before.run_generation + 1);
    assert_eq!(
        queued.child_chat_id.as_deref(),
        Some(child_chat_id.as_str())
    );
    assert_eq!(queued.previous_runs.len(), 1);
    assert_eq!(queued.previous_runs[0].status, BgAgentStatus::Completed);
    assert_eq!(
        queued.previous_runs[0].result_summary.as_deref(),
        Some("first answer"),
        "the prior completion is preserved, not rewritten"
    );
    assert_eq!(queued.previous_runs[0].run_generation, 1);

    tokio::time::timeout(Duration::from_secs(30), finished.notified())
        .await
        .expect("continued turn finished");
    let done = wait_for_record(&fixture.app, parent_id, &agent_id, |record| {
        record.status.is_terminal()
    })
    .await;
    assert_eq!(done.status, BgAgentStatus::Completed);
    assert_eq!(done.run_generation, 2);
    assert_eq!(done.result_summary.as_deref(), Some("second answer"));
    assert_eq!(
        done.previous_runs[0].result_summary.as_deref(),
        Some("first answer")
    );
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
}

fn recorded_small_name(project: &Path, chat_id: &str) -> String {
    let registry: serde_json::Value = serde_json::from_slice(
        &std::fs::read(project.join(".refact").join("chat-aliases.json"))
            .expect("small-name registry"),
    )
    .expect("small-name registry json");
    let names = registry["aliases"]
        .as_object()
        .expect("small-name registry entries")
        .iter()
        .filter(|(_, owner)| owner.as_str() == Some(chat_id))
        .map(|(name, _)| name.clone())
        .collect::<Vec<_>>();
    assert_eq!(names.len(), 1, "{chat_id} has small names {names:?}");
    names.into_iter().next().unwrap()
}

#[serial(test_runner)]
#[tokio::test]
async fn accepted_children_have_distinct_project_small_names_before_they_start() {
    use refact_work_core::{AdmissionRequest, CoordinationSettings, WorkKey, WorkScope};
    let started = Arc::new(Mutex::new(Vec::new()));
    let _runner = {
        let started = started.clone();
        crate::agents::spawn::install_test_runner(Arc::new(move |_gcx, messages, config| {
            let started = started.clone();
            Box::pin(async move {
                started
                    .lock()
                    .await
                    .push(config.chat_id.clone().expect("child chat id"));
                Ok(completed_result(messages, config))
            })
        }))
    };
    let fixture = repo_fixture().await;
    fixture
        .app
        .work_scheduler
        .configure(CoordinationSettings {
            max_active_engine: 1,
            max_active_project: 1,
            max_active_root: 1,
            ..Default::default()
        })
        .unwrap();
    let project = crate::coordination::roots::project_identity(&fixture.source);
    let blocker = fixture
        .app
        .work_scheduler
        .reserve(AdmissionRequest::new(
            WorkKey::trajectory("small-name-blocker").run(1),
            WorkScope::new(
                refact_work_core::ProjectKey::new(project),
                refact_work_core::CheckoutKey::new("small-name-blocker"),
            ),
        ))
        .unwrap()
        .acquire()
        .await
        .unwrap();
    let parent_worktree = WorktreeService::new(fixture.cache.clone(), fixture.source.clone())
        .expect("service")
        .create_worktree(crate::worktrees::types::CreateWorktreeRequest {
            branch: Some("refact/subagent/small-name-parent".to_string()),
            base_branch: Some("work".to_string()),
            chat_id: Some("small-name-parent".to_string()),
            kind: Some("subagent".to_string()),
            ..Default::default()
        })
        .await
        .expect("create parent worktree")
        .worktree
        .meta;
    let mut request = spawn_request("small-name-parent", BgAgentKind::Subagent);
    request.parent_worktree = Some(parent_worktree.clone());
    fixture.install_parent(&request).await;

    let first = crate::agents::spawn::spawn_background_agent(fixture.app.clone(), request.clone())
        .await
        .expect("first child accepted");
    let second = crate::agents::spawn::spawn_background_agent(fixture.app.clone(), request)
        .await
        .expect("second child accepted");

    let first_name = recorded_small_name(&fixture.source, &first.child_chat_id);
    let second_name = recorded_small_name(&fixture.source, &second.child_chat_id);
    assert_ne!(first_name, second_name);
    assert_eq!(first.route.from.chat_id, "small-name-parent");
    assert_eq!(first.route.to.alias, first_name);
    let queued = fixture.app.agents.pending_deliveries(&first.agent_id).await;
    let notice = queued
        .iter()
        .find(|d| d.source == crate::agents::push::NOTICE_SIBLING)
        .unwrap();
    let route = notice.route.as_ref().unwrap();
    assert_eq!(route.kind, "sibling_notice");
    assert_eq!(route.from, second.route.to);
    assert_eq!(route.to, first.route.to);
    assert_eq!(
        notice.stamp_messages()[0].extra["route"],
        serde_json::json!(route)
    );
    for (name, child) in [
        (&first_name, &first.child_chat_id),
        (&second_name, &second.child_chat_id),
    ] {
        assert!(crate::chat::alias::looks_like_alias(name), "{name}");
        assert_eq!(
            crate::chat::alias::resolve(&fixture.source, name)
                .await
                .as_deref(),
            Some(child.as_str())
        );
        assert!(!fixture.app.chat.sessions.read().await.contains_key(child));
    }
    assert!(!parent_worktree
        .root
        .join(".refact")
        .join("chat-aliases.json")
        .exists());
    assert!(started.lock().await.is_empty());

    drop(blocker);
    let children = vec![first.child_chat_id.clone(), second.child_chat_id.clone()];
    assert_eq!(
        await_completion(first).await.status,
        BgAgentStatus::Completed
    );
    assert_eq!(
        await_completion(second).await.status,
        BgAgentStatus::Completed
    );
    let mut ran = started.lock().await.clone();
    ran.sort();
    let mut expected = children.clone();
    expected.sort();
    assert_eq!(ran, expected);
    assert_eq!(
        recorded_small_name(&fixture.source, &children[0]),
        first_name
    );
    let registry = fixture.source.join(".refact").join("chat-aliases.json");
    let settled = std::fs::read_to_string(&registry).unwrap();
    assert_eq!(
        crate::chat::alias::alias_for(&fixture.source, &children[1])
            .await
            .unwrap(),
        second_name
    );
    assert_eq!(std::fs::read_to_string(&registry).unwrap(), settled);
}

#[serial(test_runner)]
#[tokio::test]
async fn previews_and_launches_refused_before_creation_leave_small_names_untouched() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let runs = Arc::new(AtomicUsize::new(0));
    let _runner = {
        let runs = runs.clone();
        crate::agents::spawn::install_test_runner(Arc::new(move |_gcx, messages, config| {
            let runs = runs.clone();
            Box::pin(async move {
                runs.fetch_add(1, Ordering::SeqCst);
                Ok(completed_result(messages, config))
            })
        }))
    };
    let fixture = repo_fixture().await;
    let parent_id = "small-name-refusals";
    let request = spawn_request(parent_id, BgAgentKind::Subagent);
    fixture.install_parent(&request).await;
    let registry = fixture.source.join(".refact").join("chat-aliases.json");

    crate::agents::spawn::preview_launch(&fixture.app, &request)
        .await
        .expect("preview before any launch");
    assert!(!registry.exists());

    let accepted =
        crate::agents::spawn::spawn_background_agent(fixture.app.clone(), request.clone())
            .await
            .expect("accepted child");
    let accepted_child = accepted.child_chat_id.clone();
    assert_eq!(
        await_completion(accepted).await.status,
        BgAgentStatus::Completed
    );
    recorded_small_name(&fixture.source, &accepted_child);
    let named = std::fs::read_to_string(&registry).unwrap();

    crate::agents::spawn::preview_launch(&fixture.app, &request)
        .await
        .expect("preview after a launch");
    let mut unbounded = request.clone();
    unbounded.max_steps = 0;
    assert_eq!(
        crate::agents::spawn::spawn_background_agent(fixture.app.clone(), unbounded)
            .await
            .err()
            .as_deref(),
        Some("launch step bound exceeds Settings ceiling")
    );
    fixture.app.gcx.shutdown_flag.store(true, Ordering::Release);
    assert_eq!(
        crate::agents::spawn::spawn_background_agent(fixture.app.clone(), request)
            .await
            .err()
            .as_deref(),
        Some("launch cancelled before acceptance")
    );

    assert_eq!(std::fs::read_to_string(&registry).unwrap(), named);
    assert_eq!(
        fixture
            .app
            .agents
            .list_for_parent(parent_id, Default::default())
            .await
            .len(),
        1
    );
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}

#[serial(test_runner)]
#[tokio::test]
async fn unusable_small_name_registry_fails_the_launch_and_keeps_the_failed_record() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let runs = Arc::new(AtomicUsize::new(0));
    let _runner = {
        let runs = runs.clone();
        crate::agents::spawn::install_test_runner(Arc::new(move |_gcx, messages, config| {
            let runs = runs.clone();
            Box::pin(async move {
                runs.fetch_add(1, Ordering::SeqCst);
                Ok(completed_result(messages, config))
            })
        }))
    };
    let fixture = repo_fixture().await;
    let parent_id = "small-name-broken-registry";
    let request = spawn_request(parent_id, BgAgentKind::Subagent);
    fixture.install_parent(&request).await;
    let registry = fixture.source.join(".refact").join("chat-aliases.json");
    std::fs::create_dir_all(registry.parent().unwrap()).unwrap();
    std::fs::write(&registry, "{not json").unwrap();

    let error = crate::agents::spawn::spawn_background_agent(fixture.app.clone(), request)
        .await
        .err()
        .expect("a launch without a small name is refused");
    assert!(
        error.starts_with("chat alias registry is unreadable"),
        "{error}"
    );
    let records = fixture
        .app
        .agents
        .list_for_parent(parent_id, Default::default())
        .await;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].status, BgAgentStatus::Failed);
    assert_eq!(records[0].error.as_deref(), Some(error.as_str()));
    assert!(records[0].child_chat_id.is_none());
    let scheduler = fixture.app.work_scheduler.snapshot();
    assert_eq!((scheduler.active, scheduler.outstanding), (0, 0));
    assert_eq!(fixture.app.chat.sessions.read().await.len(), 1);
    assert_eq!(runs.load(Ordering::SeqCst), 0);
    assert_eq!(std::fs::read_to_string(&registry).unwrap(), "{not json");
}
