//! Chats in a worktree that somebody else created, and may take away and bring back at any time.
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::Mutex as AMutex;

use super::service::WorktreeService;
use super::types::{CreateWorktreeRequest, WorktreeMeta};
use crate::app_state::AppState;
use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::ChatMessage;
use crate::chat::types::{ChatSession, SessionState};
use crate::files_correction as paths;
use crate::global_context::tests::make_test_gcx_with_dirs;
use crate::yaml_configs::customization_registry::tests::commit_project_registry;
use crate::yaml_configs::mode_scope::ModeScope;

type Session = Arc<AMutex<ChatSession>>;
type Context = Arc<AMutex<AtCommandsContext>>;

fn git(cwd: &Path, args: &[&str]) -> String {
    super::git::run_git(cwd, args).unwrap_or_else(|error| panic!("git {args:?}: {error}"))
}

struct Fixture {
    _temp: tempfile::TempDir,
    app: AppState,
    service: WorktreeService,
    source: PathBuf,
    /// The worktree of an editor, which Refact has adopted.
    tree: PathBuf,
    meta: WorktreeMeta,
}

impl Fixture {
    async fn new() -> Self {
        Self::with_worktree("editor/robin").await
    }

    async fn with_worktree(at: &str) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let top = dunce::canonicalize(temp.path()).unwrap();
        let (source, tree) = (top.join("repo"), top.join(at));
        std::fs::create_dir(&source).unwrap();
        git(&source, &["init", "-b", "main"]);
        git(&source, &["config", "core.autocrlf", "false"]);
        git(&source, &["config", "user.name", "Test"]);
        git(&source, &["config", "user.email", "test@example.com"]);
        std::fs::write(source.join("file.txt"), "hello\n").unwrap();
        git(&source, &["add", "."]);
        git(&source, &["commit", "-m", "initial"]);
        let path = tree.to_str().unwrap();
        git(&source, &["worktree", "add", "-b", "air/robin", path]);

        let cache = top.join("cache");
        let gcx = make_test_gcx_with_dirs(cache.clone(), top.join("config")).await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![source.clone()];
        commit_project_registry(&gcx, &source).await;
        let service = WorktreeService::new(cache, source.clone()).unwrap();
        let meta = service.adopt_worktree(&tree).await.unwrap();
        Self {
            _temp: temp,
            app: AppState::from_gcx(gcx).await,
            service,
            source,
            tree,
            meta,
        }
    }

    fn take_away(&self) {
        let path = self.tree.to_str().unwrap();
        git(&self.source, &["worktree", "remove", "--force", path]);
        assert!(!self.tree.exists());
    }

    fn bring_back(&self, branch: &str) {
        let path = self.tree.to_str().unwrap();
        git(&self.source, &["worktree", "add", path, branch]);
    }

    /// What is not Refact's to change.
    fn state(&self) -> [String; 3] {
        [
            git(&self.tree, &["status", "--porcelain", "--ignored"]),
            git(&self.source, &["worktree", "list", "--porcelain"]),
            git(&self.source, &["for-each-ref"]),
        ]
    }

    async fn chat(&self, id: &str, worktree: Option<&WorktreeMeta>) -> (Session, Context) {
        let mut session = ChatSession::new(id.into());
        session.work_project_root = Some(self.source.clone());
        session.thread.worktree = worktree.cloned();
        session.set_runtime_state(SessionState::ExecutingTools, None);
        let abort = session.abort_flag.clone();
        let session = Arc::new(AMutex::new(session));
        let mut sessions = self.app.chat.sessions.write().await;
        sessions.insert(id.into(), session.clone());
        drop(sessions);
        let context = AtCommandsContext::new_with_abort(
            self.app.clone(),
            4096,
            10,
            false,
            vec![],
            id.into(),
            None,
            String::new(),
            None,
            worktree.cloned(),
            Some(abort),
        )
        .await;
        (session, Arc::new(AMutex::new(context)))
    }

    /// A chat as it lies in the project while Refact is not running.
    fn save(&self, id: &str, worktree: &WorktreeMeta) {
        let saved = json!({
            "id": id, "title": "In a worktree", "model": "m", "mode": "agent",
            "tool_use": "agent", "messages": [{"role": "user", "content": "hello"}],
            "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
            "include_project_info": true, "checkpoints_enabled": true, "worktree": worktree,
        });
        let dir = self.source.join(".refact/trajectories");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{id}.json")), saved.to_string()).unwrap();
    }

    async fn run(&self, context: &Context, tool: &str, args: Value) -> Result<String, String> {
        let registry = &self.app.tool_registry;
        let scope = ModeScope::Project(self.source.clone()).to_catalog();
        let model = Some("test/model");
        let catalog = registry
            .acquire_tool_catalog_for_mode_scope("agent", model, &scope)
            .await;
        let args = args.as_object().unwrap().clone();
        let result = registry
            .execute_tool_with_catalog(context, &catalog, "agent", model, tool, tool, args)
            .await?
            .unwrap_or_else(|| panic!("there is no tool {tool}"));
        let texts = result.messages.iter();
        Ok(texts.map(|it| it.content.content_text_only()).collect())
    }
}

#[tokio::test]
async fn its_paths_stand_for_those_of_the_project() {
    let f = Fixture::new().await;
    let gcx = f.app.gcx.clone();
    let mappings = paths::registered_worktree_path_mappings(&gcx.cache_dir);
    assert_eq!(mappings.len(), 1);
    let (here, main) = (f.tree.join("file.txt"), f.source.join("file.txt"));
    let mapped = paths::normalize_path_for_unscoped_paths(&here, &mappings);
    assert_eq!(mapped, Some(main));
    let is_inside = paths::check_if_its_inside_a_workspace_worktree_or_config;
    is_inside(gcx.clone(), &here).await.unwrap();
    let stranger = f.tree.with_file_name("wren").join("file.txt");
    assert!(is_inside(gcx.clone(), &stranger).await.is_err());

    // The user opened the worktree in Refact.
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![f.tree.clone()];
    assert_eq!(paths::get_project_dirs(gcx).await, [f.tree.clone()]);
    let mapping = &mappings[0];
    for (folders, itself) in [
        (vec![f.tree.clone()], true),
        (vec![f.tree.join("src")], true),
        (vec![f.source.clone()], false),
        (vec![f.source.clone(), f.tree.clone()], false),
    ] {
        assert_eq!(mapping.is_served_itself(&folders), itself, "{folders:?}");
    }
}

#[tokio::test]
async fn an_unreadable_registry_does_not_uncover_it() {
    let f = Fixture::new().await;
    let known = |previous: &[_]| {
        paths::privacy_worktree_path_mappings(&f.app.gcx.cache_dir, previous, |_, _| ()).mappings
    };
    let mappings = known(&[]);
    assert_eq!(mappings[0].root, f.tree);
    std::fs::write(f.service.registry_path(), "{").unwrap();
    assert_eq!(known(&mappings), mappings);
}

#[tokio::test]
async fn a_chat_stays_in_its_worktree_while_the_folder_is_gone() {
    let f = Fixture::new().await;
    f.save("chat", &f.meta);
    // The registry is in the user's cache folder, which people empty.
    for (exists, registered) in [(true, true), (false, true), (false, false), (true, false)] {
        match (exists, f.tree.exists()) {
            (false, true) => f.take_away(),
            (true, false) => f.bring_back("air/robin"),
            _ => {}
        }
        if !registered && f.service.registry_path().exists() {
            std::fs::remove_file(f.service.registry_path()).unwrap();
        }
        let gcx = f.app.gcx.clone();
        let chat = crate::chat::trajectories::load_trajectory_for_chat(gcx, "chat").await;
        let chat = chat.unwrap();
        assert_eq!(chat.thread.worktree.as_ref(), Some(&f.meta));
        assert_eq!(chat.messages.len(), 1);
        let rows = crate::chat::trajectories::list_all_trajectories_meta(f.app.clone(), true);
        let rows = rows.await.unwrap();
        let row = rows.iter().find(|row| row.id == "chat").unwrap();
        assert_eq!(row.worktree.as_ref(), Some(&f.meta));
        assert_eq!(f.tree.exists(), exists);
    }
}

/// Without its worktree the chat would go on in the main checkout.
#[tokio::test]
async fn a_chat_keeps_a_worktree_that_cannot_be_checked_and_waits() {
    use crate::chat::trajectories::load_trajectory_for_chat;
    use crate::chat::worktree_lifecycle::check_attachment;

    let f = Fixture::new().await;
    let created = f.service.create_worktree(CreateWorktreeRequest::default());
    let own = created.await.unwrap().worktree.meta;
    let of_another_project = WorktreeMeta {
        source_workspace_root: f.source.parent().unwrap().to_path_buf(),
        ..f.meta.clone()
    };
    std::fs::write(f.service.registry_path(), "{").unwrap();
    for (id, saved, reason) in [
        ("adopted", &f.meta, "Failed to parse worktree registry"),
        ("own", &own, "Failed to parse worktree registry"),
        ("moved", &of_another_project, "not a current workspace"),
    ] {
        f.save(id, saved);
        let chat = load_trajectory_for_chat(f.app.gcx.clone(), id).await;
        let thread = chat.unwrap().thread;
        assert_eq!(thread.worktree.as_ref(), Some(saved), "{id}");
        let (session, _) = f.chat(id, Some(saved)).await;
        let refused = check_attachment(&f.app, &session, id, &thread).await;
        let refused = refused.unwrap_err();
        assert!(refused.contains(reason), "{id}: {refused}");
    }
}

#[tokio::test]
async fn a_turn_needs_the_folder_and_follows_its_branch() {
    let f = Fixture::new().await;
    let (session, _) = f.chat("chat", Some(&f.meta)).await;
    let check = || async {
        let thread = session.lock().await.thread.clone();
        crate::chat::worktree_lifecycle::check_attachment(&f.app, &session, "chat", &thread).await
    };
    check().await.unwrap();
    f.take_away();
    let refused = check().await.unwrap_err();
    assert!(refused.contains("is gone"), "{refused}");
    assert!(refused.contains(f.tree.to_str().unwrap()), "{refused}");
    assert!(!f.tree.exists());
    std::fs::create_dir(&f.tree).unwrap();
    let refused = check().await.unwrap_err();
    assert!(
        refused.contains("not in a linked Git worktree"),
        "{refused}"
    );
    std::fs::remove_dir(&f.tree).unwrap();

    f.bring_back("air/robin");
    check().await.unwrap();
    assert_eq!(session.lock().await.thread.worktree.as_ref(), Some(&f.meta));
    git(&f.tree, &["checkout", "-b", "renamed"]);
    let mut events = session.lock().await.subscribe();
    check().await.unwrap();
    let event: Value = serde_json::from_str(&events.try_recv().unwrap()).unwrap();
    assert_eq!(event["worktree"]["branch"], "renamed");
    let now = session.lock().await.thread.worktree.clone().unwrap();
    assert_eq!(now.branch.as_deref(), Some("renamed"));
    assert_eq!(f.service.get_worktree(&f.meta.id).await.unwrap().meta, now);
}

#[tokio::test]
async fn a_copied_chat_works_there_too_until_it_is_moved() {
    let f = Fixture::new().await;
    let (source, _) = f.chat("source", Some(&f.meta)).await;
    let message = |id: &str, role: &str| ChatMessage {
        message_id: id.into(),
        ..ChatMessage::new(role.into(), "hello".into())
    };
    let call = crate::tools::tool_python::tests::call("call", "print(1)", false);
    let calls = ChatMessage {
        tool_calls: Some(vec![call]),
        ..message("calls", "assistant")
    };
    source.lock().await.messages = vec![message("first", "user"), calls];
    // The chat does not know yet that the user has switched the branch.
    git(&f.tree, &["checkout", "-b", "renamed"]);
    f.service.adopt_worktree(&f.tree).await.unwrap();
    for id in ["copy", "orphan"] {
        if id == "orphan" {
            f.take_away();
        }
        let (copy, _) = f.chat(id, None).await;
        copy.lock()
            .await
            .set_runtime_state(SessionState::Idle, None);
        let request = json!({
            "client_request_id": id, "type": "branch_from_chat",
            "source_chat_id": "source", "up_to_message_id": "calls",
        });
        let request = serde_json::from_value(request).unwrap();
        crate::chat::queue::run_command_for_test(f.app.clone(), copy.clone(), request).await;
        {
            let copy = copy.lock().await;
            let root = copy.thread.worktree.as_ref().map(|it| &it.root);
            assert_eq!(root, Some(&f.tree), "{id}");
            // Nobody else answers the call here.
            let roles: Vec<_> = copy.messages.iter().map(|it| it.role.as_str()).collect();
            assert_eq!(roles, ["user", "assistant", "tool"], "{id}");
        }
        let request = json!({
            "client_request_id": "move", "type": "set_params", "patch": {"worktree": null},
        });
        let moved = crate::chat::handle_v1_chat_command(
            axum::extract::State(f.app.clone()),
            axum::extract::Path(id.to_string()),
            request.to_string().into(),
        );
        assert_eq!(moved.await.unwrap().status(), hyper::StatusCode::OK, "{id}");
        assert_eq!(copy.lock().await.thread.worktree, None, "{id}");
    }
}

#[tokio::test]
async fn a_chat_hears_whose_worktree_it_is() {
    let f = Fixture::new().await;
    let created = f.service.create_worktree(CreateWorktreeRequest::default());
    let own = created.await.unwrap().worktree.meta;
    let told = |meta| {
        let message = crate::chat::queue::worktree_activation_message(meta);
        message.content.content_text_only()
    };
    assert!(told(&own).contains("call `worktree_merge`"));
    let adopted = told(&f.meta);
    assert!(adopted.contains("Refact did not create this worktree"));
    assert!(!adopted.contains("worktree_merge"), "{adopted}");
}

#[tokio::test]
async fn no_tool_creates_its_folder_again() {
    // Here a chat of the project may write too. One in the worktree is refused before.
    let f = Fixture::with_worktree("repo/.worktrees/robin").await;
    let (_, context) = f.chat("chat", None).await;
    let write_all = |round: &'static str| {
        let (f, context) = (&f, &context);
        async move {
            let at = |tool: &str| f.tree.join(round).join(tool).join("new.txt");
            let patch = format!(
                "*** Begin Patch\n*** Add File: {}\n+x\n*** End Patch",
                at("apply_patch").display()
            );
            let mut done = Vec::new();
            for (tool, args) in [
                (
                    "create_textdoc",
                    json!({"path": at("create_textdoc"), "content": "x\n"}),
                ),
                ("apply_patch", json!({"patch": patch})),
            ] {
                let result = f.run(context, tool, args).await;
                done.push((tool, result, at(tool).exists()));
            }
            done
        }
    };
    for (tool, result, written) in write_all("before").await {
        assert!(result.is_ok() && written, "{tool}: {result:?}");
    }
    f.take_away();
    for (tool, result, _) in write_all("after").await {
        assert!(!f.tree.exists(), "{tool}");
        let refused = result.unwrap_err();
        assert!(refused.contains("no longer exists"), "{tool}: {refused}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn its_commands_end_when_it_goes() {
    let f = Fixture::new().await;
    let (_, context) = f.chat("chat", Some(&f.meta)).await;
    let waits = |name: &str| {
        let (started, late) = (f.tree.join(name), f.tree.join("late"));
        if cfg!(windows) {
            let [started, late] = [started, late].map(|it| it.display().to_string());
            format!("New-Item {started}; Start-Sleep 60; New-Item -Force {late}")
        } else {
            let [started, late] = [started, late].map(|it| it.display().to_string());
            format!("touch '{started}'; sleep 60; mkdir -p '{late}'")
        }
    };
    let background = json!({"command": waits("background"), "description": "Wait"});
    f.run(&context, "process_start", background).await.unwrap();
    let foreground = json!({"command": waits("foreground"), "description": "Wait"});
    let removal = async {
        while !["background", "foreground"]
            .iter()
            .all(|it| f.tree.join(it).exists())
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        f.take_away();
    };
    let both = async { tokio::join!(f.run(&context, "shell", foreground), removal) };
    let ended = tokio::time::timeout(Duration::from_secs(40), both).await;
    assert!(ended.is_ok(), "the command goes on without its folder");
    let processes = f.app.gcx.exec_registry.list(Default::default()).await;
    assert_eq!(processes.len(), 2);
    for process in processes {
        let id = process.meta.process_id;
        let ended = f.app.gcx.exec_registry.wait(&id);
        let ended = tokio::time::timeout(Duration::from_secs(20), ended).await;
        let ended = ended.unwrap().unwrap();
        assert_eq!(ended.status, crate::exec::ExecStatus::Killed);
    }
    assert!(!f.tree.exists());
}

#[tokio::test]
async fn commands_in_a_worktree_of_refact_are_not_bound_to_it() {
    use crate::exec::{command_policy::bind_to_worktree, ExecSpawnRequest};

    let f = Fixture::new().await;
    let created = f.service.create_worktree(CreateWorktreeRequest::default());
    let own = created.await.unwrap().worktree.meta;
    for (meta, is_bound) in [(&f.meta, true), (&own, false)] {
        let scope = super::scope::ExecutionScope::from_worktree(meta);
        let request = ExecSpawnRequest::background("true").with_cwd(&meta.root);
        let bound_to = bind_to_worktree(request, Some(&scope)).bound_to;
        assert_eq!(bound_to.as_ref(), is_bound.then_some(&meta.root));
    }
}

#[tokio::test]
async fn the_worktree_tools_leave_it_to_whoever_created_it() {
    let f = Fixture::new().await;
    std::fs::write(f.tree.join("file.txt"), "edited\n").unwrap();
    let (session, context) = f.chat("chat", Some(&f.meta)).await;
    let before = f.state();
    let refused = f.run(&context, "worktree_merge", json!({})).await;
    let refused = refused.unwrap_err();
    assert!(refused.contains("did not create"), "{refused}");
    let kept = f.run(&context, "worktree_create", json!({})).await.unwrap();
    assert!(kept.contains(&f.meta.id), "{kept}");
    assert_eq!(session.lock().await.thread.worktree.as_ref(), Some(&f.meta));
    let recovered = f.service.recover_chat_worktree("chat").await;
    assert_eq!(recovered, Ok(None));
    assert_eq!(f.state(), before);
}

#[tokio::test]
async fn a_cancelled_task_agent_does_not_take_it_along() {
    use crate::tools::tool_agent_lifecycle::tests as lifecycle;
    use crate::tools::tools_description::Tool;

    let f = Fixture::new().await;
    let before = f.state();
    for (name, reason) in [
        (Some(f.meta.id.clone()), "does not match task"),
        (None, "outside Refact worktree cache"),
    ] {
        let folder = f.tree.to_string_lossy().into_owned();
        let mut card = lifecycle::test_card("doing", Some("agent-chat-1".into()), Some(folder));
        card.agent_worktree_name = name;
        let gcx = lifecycle::write_task(&f.source, card).await;
        let service = WorktreeService::new(gcx.cache_dir.clone(), f.source.clone()).unwrap();
        assert_eq!(service.adopt_worktree(&f.tree).await.unwrap(), f.meta);
        let facade = lifecycle::MockChatFacade::new(Some(SessionState::ExecutingTools));
        let context = lifecycle::planner_ccx(gcx, Arc::new(facade), "planner").await;
        let args = lifecycle::args(&[
            ("card_id", json!("T-39")),
            ("reason", json!("superseded")),
            ("retain_worktree", json!(false)),
        ]);
        let refused = crate::tools::tool_agent_lifecycle::ToolCancelAgent::new()
            .tool_execute(context, &"call".to_string(), &args)
            .await
            .unwrap_err();
        assert!(refused.contains(reason), "{refused}");
        assert_eq!(f.state(), before);
    }
}

/// The project `apps/shop` of a repository, in two worktrees: one of an editor, and one of Refact.
async fn shop(blocked: &[&str]) -> (tempfile::TempDir, AppState, PathBuf, [WorktreeMeta; 2]) {
    let temp = tempfile::tempdir().unwrap();
    let top = dunce::canonicalize(temp.path()).unwrap();
    let (repository, tree) = (top.join("repo"), top.join("editor/robin"));
    let project = repository.join("apps/shop");
    std::fs::create_dir_all(project.join("private")).unwrap();
    for file in ["private/key.txt", "notes.txt"] {
        std::fs::write(project.join(file), "of the shop\n").unwrap();
    }
    std::fs::write(repository.join("notes.txt"), "of the repository\n").unwrap();
    git(&repository, &["init", "-b", "main"]);
    git(&repository, &["config", "user.name", "Test"]);
    git(&repository, &["config", "user.email", "test@example.com"]);
    git(&repository, &["add", "."]);
    git(&repository, &["commit", "-m", "initial"]);
    let path = tree.to_str().unwrap();
    git(&repository, &["worktree", "add", "-b", "air/robin", path]);

    let cache = top.join("cache");
    let gcx = make_test_gcx_with_dirs(cache.clone(), top.join("config")).await;
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![project.clone()];
    let service = WorktreeService::new(cache, project.clone()).unwrap();
    let adopted = service.adopt_worktree(&tree).await.unwrap();
    let created = service.create_worktree(CreateWorktreeRequest::default());
    let own = created.await.unwrap().worktree.meta;
    let policy = refact_privacy::PrivacyPolicy {
        blocked: blocked.iter().map(|rule| rule.to_string()).collect(),
        ..Default::default()
    };
    let saved = crate::privacy::save_privacy_policy(gcx.clone(), policy).await;
    saved.unwrap();
    let app = AppState::from_gcx(gcx).await;
    (temp, app, project, [adopted, own])
}

/// A rule names files by their place in the project, which is the same in each of its worktrees.
#[tokio::test]
async fn privacy_rules_of_a_project_in_a_subfolder_hold_in_its_worktrees() {
    use crate::call_validation::ContextEnum;
    use crate::tools::tool_cat::ToolCat;
    use crate::tools::tools_description::Tool;

    let (_temp, app, project, [adopted, own]) = shop(&["private/**"]).await;
    let mut leaked = Vec::new();
    for (name, worktree) in [("adopted", adopted), ("own", own)] {
        let there = worktree.checkout_root().join("apps/shop");
        for (written, folder) in [("worktree", &there), ("project", &project)] {
            for file in ["notes.txt", "private/key.txt"] {
                let context = AtCommandsContext::new_with_abort(
                    app.clone(),
                    4096,
                    10,
                    false,
                    vec![],
                    "chat".into(),
                    None,
                    "test/model".into(),
                    None,
                    Some(worktree.clone()),
                    None,
                )
                .await;
                let context = Arc::new(AMutex::new(context));
                let args = [("paths".to_string(), json!(folder.join(file)))];
                let args = std::collections::HashMap::from(args);
                let mut cat = ToolCat {
                    config_path: String::new(),
                };
                let output = cat.tool_execute(context, &"call".to_string(), &args).await;
                let is_shown = output.is_ok_and(|(_, parts)| {
                    let mut parts = parts.iter();
                    parts.any(|part| matches!(part, ContextEnum::ContextFile(_)))
                });
                let case = format!("{name}: {file}, by its path in the {written}");
                match file {
                    "notes.txt" => assert!(is_shown, "{case}"),
                    _ if is_shown => leaked.push(case),
                    _ => {}
                }
            }
        }
    }
    assert_eq!(leaked, Vec::<String>::new());
}

/// The index knows the files of the main checkout. A chat gets the same ones of its worktree.
#[tokio::test]
async fn what_the_index_finds_in_a_subfolder_is_shown_from_the_worktree() {
    use crate::call_validation::ContextFile;
    use crate::tools::scope_utils::remap_context_file_for_execution_scope;

    let (_temp, app, project, worktrees) = shop(&[]).await;
    for worktree in worktrees {
        let found = ContextFile {
            file_name: project.join("notes.txt").to_string_lossy().into_owned(),
            file_content: String::new(),
            line1: 1,
            line2: 1,
            file_rev: None,
            symbols: vec![],
            gradient_type: -1,
            usefulness: 0.0,
            skip_pp: false,
        };
        let scope = super::scope::ExecutionScope::from_worktree(&worktree);
        let shown = remap_context_file_for_execution_scope(app.gcx.clone(), Some(&scope), found);
        let shown = shown.await.unwrap().map(|(file, _)| file.file_name);
        let expected = worktree.checkout_root().join("apps/shop/notes.txt");
        assert_eq!(shown.as_deref(), expected.to_str(), "{}", worktree.kind);
    }
}

/// What a chat has read in a worktree stays in the chat when the worktree is gone, and so do the rules.
#[tokio::test]
async fn privacy_rules_of_a_project_in_a_subfolder_hold_after_its_worktree_is_gone() {
    use crate::privacy::{filename_filter::check_path, reload_privacy};

    let (_temp, app, project, [_, own]) = shop(&["private/**"]).await;
    let place = own.root.join("apps/shop");
    let is_sent = |file: &str| check_path(&app.gcx, "test/model", &place.join(file)).is_ok();
    assert!(is_sent("notes.txt") && !is_sent("private/key.txt"));

    let service = WorktreeService::new(app.gcx.cache_dir.clone(), project).unwrap();
    let service = super::service::fenced_service(service, Default::default());
    let deleted = service.delete_worktree(&own.id, true, true).await;
    assert!(deleted.unwrap().deleted);
    reload_privacy(app.gcx.clone()).await.unwrap();
    assert!(is_sent("notes.txt"));
    assert!(!is_sent("private/key.txt"), "its content goes to the model");
}

/// The skills of a chat are those in its worktree.
#[tokio::test]
async fn skills_of_a_project_in_a_subfolder_are_looked_for_in_its_worktrees() {
    use crate::ext::{config_dirs::skill_project_dirs, temporary_skills::scope_project};

    let (_temp, app, _, worktrees) = shop(&[]).await;
    for worktree in worktrees {
        let scope = super::scope::ExecutionScope::from_worktree(&worktree);
        let place = worktree.checkout_root().join("apps/shop");
        let searched = skill_project_dirs(&app, Some(&scope)).await;
        assert_eq!(searched, [place.clone()], "{}", worktree.kind);
        // New ones are saved there, too.
        assert_eq!(scope_project(Some(&scope), None), Ok(place));
    }
}

/// A command of the whole repository starts above the project. It would bring the folder back, too.
#[tokio::test]
async fn a_command_above_the_project_is_bound_to_the_worktree_of_an_editor() {
    use crate::exec::{command_policy::bind_to_worktree, ExecSpawnRequest};

    let (_temp, _app, project, [adopted, _]) = shop(&[]).await;
    let scope = super::scope::ExecutionScope::from_worktree(&adopted);
    for configured in [&*project, project.ancestors().nth(2).unwrap()] {
        let folder = scope.resolve_command_folder(configured.to_str()).unwrap();
        assert!(folder.path.starts_with(adopted.checkout_root()));
        let request = ExecSpawnRequest::background("true").with_cwd(&folder.path);
        let bound_to = bind_to_worktree(request, Some(&scope)).bound_to;
        assert_eq!(bound_to.as_deref(), Some(adopted.checkout_root()));
    }
}

/// An editor may keep its worktrees in the project's folder.
#[tokio::test]
async fn a_command_above_the_project_runs_in_a_worktree_inside_the_project() {
    let (_temp, app, project, _) = shop(&[]).await;
    let repository = project.ancestors().nth(2).unwrap();
    let tree = project.join(".worktrees/wren");
    let path = tree.to_str().unwrap();
    git(repository, &["worktree", "add", "-b", "air/wren", path]);
    let service = WorktreeService::new(app.gcx.cache_dir.clone(), project.clone()).unwrap();
    let adopted = service.adopt_worktree(&tree).await.unwrap();
    let scope = super::scope::ExecutionScope::from_worktree(&adopted);
    let folder = scope.resolve_command_folder(repository.to_str());
    assert_eq!(folder.map(|it| it.path), Ok(tree));
}

/// The user goes on in the main checkout while an agent works in the worktree.
#[tokio::test]
async fn a_file_open_in_one_checkout_is_not_the_one_in_the_other() {
    use crate::files_in_workspace::{
        get_file_text_from_memory_or_disk, on_did_change, remove_memory_document_for_path,
        remove_memory_documents_under_path, reported_buffer_text,
    };

    let (_temp, app, project, worktrees) = shop(&[]).await;
    let gcx = &app.gcx;
    let read = |file: &Path| {
        let (gcx, file) = (gcx.clone(), file.to_path_buf());
        async move { get_file_text_from_memory_or_disk(gcx, &file).await.unwrap() }
    };
    let open = project.join("notes.txt");
    on_did_change(gcx.clone(), &open, &"typed in the main checkout".into()).await;
    for worktree in &worktrees {
        let folder = worktree.checkout_root().join("apps/shop");
        let file = folder.join("notes.txt");
        assert_eq!(read(&file).await.trim_end(), "of the shop");
        assert_eq!(reported_buffer_text(gcx, &file).await, None);
        // So the engine forgets the text of a file that an agent has changed.
        remove_memory_document_for_path(gcx.clone(), &file).await;
        remove_memory_documents_under_path(gcx.clone(), &folder).await;
        let still_open = reported_buffer_text(gcx, &open).await;
        assert_eq!(still_open.as_deref(), Some("typed in the main checkout"));
    }
    // The user looks at the agent's file, too, and changes it.
    for worktree in &worktrees {
        let file = worktree.checkout_root().join("apps/shop/notes.txt");
        on_did_change(gcx.clone(), &file, &"typed in the worktree".into()).await;
        assert_eq!(read(&file).await, "typed in the worktree");
        let typed = reported_buffer_text(gcx, &file).await;
        assert_eq!(typed.as_deref(), Some("typed in the worktree"));
        if worktree.is_adopted() {
            assert_eq!(read(&open).await, "typed in the main checkout");
        }
        assert!(remove_memory_document_for_path(gcx.clone(), &file).await);
        assert_eq!(read(&file).await.trim_end(), "of the shop");
    }
    // Nobody says that a file was closed when its worktree is merged and gone.
    let own = &worktrees[1].root;
    let file = own.join("apps/shop/notes.txt");
    on_did_change(gcx.clone(), &file, &"typed in the worktree".into()).await;
    std::fs::remove_dir_all(own).unwrap();
    assert_eq!(read(&open).await.trim_end(), "of the shop");
}

/// The repository protects its branch, whichever of its folders is the project.
#[tokio::test]
async fn a_protected_branch_is_protected_from_a_project_in_a_subfolder() {
    use crate::coordination::merge_gate::{refuse_unchecked_on_protected, LANDING_POLICY_PATH};

    let (_temp, app, project, _) = shop(&[]).await;
    let repository = project.ancestors().nth(2).unwrap();
    let policy = "protected_targets:\n  main:\n    required_checks: [make test]\n";
    std::fs::create_dir_all(repository.join(".refact")).unwrap();
    std::fs::write(repository.join(LANDING_POLICY_PATH), policy).unwrap();
    git(repository, &["add", "--force", LANDING_POLICY_PATH]);
    git(repository, &["commit", "-m", "policy"]);
    let land_from = |folder: &Path| {
        let service = WorktreeService::new(app.gcx.cache_dir.clone(), folder.into()).unwrap();
        async move { refuse_unchecked_on_protected(&service, "main").await }
    };
    for folder in [repository, &*project] {
        let refused = land_from(folder).await.unwrap_err().to_string();
        assert!(refused.contains("requires `make test`"), "{refused}");
    }

    // One that nobody reads must not look like a protection.
    std::fs::create_dir_all(project.join(".refact")).unwrap();
    let moved = project.join(LANDING_POLICY_PATH);
    git(
        repository,
        &["mv", LANDING_POLICY_PATH, moved.to_str().unwrap()],
    );
    git(repository, &["commit", "-m", "policy of the shop"]);
    let refused = land_from(&project).await.unwrap_err().to_string();
    assert!(
        refused.contains("apps/shop/.refact/landing.yaml"),
        "{refused}"
    );
    land_from(repository).await.unwrap();
}
