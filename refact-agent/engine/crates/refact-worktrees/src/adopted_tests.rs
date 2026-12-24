use super::super::worktree_registry_tests::test_service;
use super::*;
use crate::types::WorktreeSyncRequest;

fn git(cwd: &Path, args: &[&str]) -> String {
    git::run_git(cwd, args).unwrap_or_else(|error| panic!("git {args:?}: {error}"))
}

fn fixture() -> (tempfile::TempDir, WorktreeService) {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("repo");
    std::fs::create_dir(&source).unwrap();
    git(&source, &["init", "-b", "main"]);
    git(&source, &["config", "core.autocrlf", "false"]);
    git(&source, &["config", "user.name", "Test"]);
    git(&source, &["config", "user.email", "test@example.com"]);
    std::fs::write(source.join(".gitignore"), "*.log\n").unwrap();
    std::fs::write(source.join("file.txt"), "hello\n").unwrap();
    git(&source, &["add", "."]);
    git(&source, &["commit", "-m", "initial"]);
    let service = test_service(temp.path().join("cache"), source).unwrap();
    (temp, service)
}

/// What an editor does for one of its sessions.
fn editor_worktree(service: &WorktreeService, name: &str) -> PathBuf {
    let source = service.source_workspace_root();
    let root = source.with_file_name("editor").join(name);
    git(
        source,
        &[
            "worktree",
            "add",
            "-b",
            &format!("air/{name}"),
            root.to_str().unwrap(),
        ],
    );
    root
}

fn files(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(path) = pending.pop() {
        if path.is_dir() {
            pending.extend(
                std::fs::read_dir(&path)
                    .unwrap()
                    .map(|it| it.unwrap().path()),
            );
        } else {
            found.push((path.clone(), std::fs::read(&path).unwrap()));
        }
    }
    found.sort();
    found
}

/// Everything about a worktree that is not Refact's to change.
fn state(service: &WorktreeService, root: &Path) -> impl PartialEq + std::fmt::Debug {
    let source = service.source_workspace_root();
    (
        files(root),
        git(root, &["status", "--porcelain", "--ignored"]),
        git(source, &["worktree", "list", "--porcelain"]),
        git(source, &["for-each-ref"]),
    )
}

fn names(list: &WorktreeListResponse) -> Vec<&str> {
    list.worktrees
        .iter()
        .map(|view| view.meta.id.as_str())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adopting_registers_a_worktree_once_and_changes_nothing_in_it() {
    let (temp, service) = fixture();
    let root = editor_worktree(&service, "robin");
    std::fs::write(root.join("notes.md"), "draft\n").unwrap();
    let before = state(&service, &root);
    let source = service.source_workspace_root().to_path_buf();
    let other = test_service(temp.path().join("cache"), source.clone()).unwrap();

    let (first, second) = tokio::join!(service.adopt_worktree(&root), other.adopt_worktree(&root));
    let meta = first.unwrap();
    assert_eq!(second.unwrap(), meta);
    assert_eq!(service.adopt_worktree(&root).await.unwrap(), meta);

    assert!(meta.is_adopted() && meta.enforce);
    assert_eq!((&meta.root, &meta.repo_root), (&root, &source));
    assert_eq!(meta.branch.as_deref(), Some("air/robin"));
    assert_eq!(meta.base_branch.as_deref(), Some("main"));
    let registry = service.load_registry().await.unwrap();
    assert_eq!(registry.records.len(), 1);
    assert_eq!(service.get_worktree(&meta.id).await.unwrap().meta, meta);
    assert_eq!(names(&service.list_worktrees().await.unwrap()), [&meta.id]);
    assert_eq!(state(&service, &root), before);
}

#[tokio::test]
async fn only_a_linked_worktree_of_the_project_is_adopted() {
    let (temp, service) = fixture();
    let source = service.source_workspace_root().to_path_buf();
    let (_other_dir, other) = fixture();
    let own = service
        .create_worktree(CreateWorktreeRequest::default())
        .await
        .unwrap();
    let clone = temp.path().join("clone");
    git(&source, &["clone", ".", clone.to_str().unwrap()]);
    let root = editor_worktree(&service, "robin");
    git(&root, &["init", "nested"]);
    let cases = [
        (source.clone(), "not in a linked"),
        (root.join("nested"), "not in a linked"),
        (clone, "not in a linked"),
        (editor_worktree(&other, "stranger"), "different repository"),
        (own.worktree.meta.root, "Refact's own"),
        (temp.path().join("gone"), "does not exist"),
    ];
    for (path, reason) in cases {
        let error = service.adopt_worktree(&path).await.unwrap_err();
        assert!(error.contains(reason), "{path:?}: {error}");
    }
    let opened = WorktreeService::new(temp.path().join("cache"), root.clone()).unwrap();
    let error = opened.adopt_worktree(&root).await.unwrap_err();
    assert!(error.contains("the project itself"), "{error}");
    let request = CreateWorktreeRequest {
        kind: Some("adopted".into()),
        ..Default::default()
    };
    let branches = git(&source, &["for-each-ref"]);
    assert!(service.create_worktree(request).await.is_err());
    assert_eq!(git(&source, &["for-each-ref"]), branches);
}

/// Editors open a session in the project's folder of the worktree.
#[tokio::test]
async fn a_project_in_a_subfolder_works_in_the_same_folder_of_the_worktree() {
    let (temp, repository) = fixture();
    let source = repository.source_workspace_root().to_path_buf();
    let project = source.join("apps/shop");
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::write(project.join("src/main.py"), "1\n").unwrap();
    git(&source, &["add", "."]);
    git(&source, &["commit", "-m", "shop"]);
    let service = test_service(temp.path().join("cache"), project.clone()).unwrap();
    let top = editor_worktree(&repository, "robin");
    let root = top.join("apps/shop");

    let meta = service.adopt_worktree(&root).await.unwrap();
    assert_eq!((meta.root.as_path(), meta.checkout_root()), (&*root, &*top));
    for path in [&top, &root.join("src")] {
        assert_eq!(service.adopt_worktree(path).await.unwrap(), meta);
    }
    assert_eq!(names(&service.list_worktrees().await.unwrap()), [&meta.id]);
    let scope = crate::scope::ExecutionScope::from_worktree(&meta);
    let main = scope.resolve_existing_path(&project.join("src/main.py"));
    assert_eq!(main.unwrap().path, root.join("src/main.py"));

    let child = service
        .create_worktree(CreateWorktreeRequest {
            base_branch: meta.branch.clone(),
            ..Default::default()
        })
        .await
        .unwrap()
        .worktree
        .meta;
    std::fs::write(child.root.join("apps/shop/src/main.py"), "2\n").unwrap();
    let merged = service
        .with_nested_merge_identity(child.clone(), meta.clone())
        .merge_worktree(&child.id, MergeWorktreeRequest::default())
        .await
        .unwrap();
    assert!(merged.merged, "{merged:?}");
    std::fs::write(root.join("notes.md"), "draft\n").unwrap();
    let diff = service.diff_worktree(&meta.id).await.unwrap();
    let changed = diff.files.iter().map(|file| file.path.as_str());
    assert_eq!(
        changed.collect::<Vec<_>>(),
        ["apps/shop/src/main.py", "apps/shop/notes.md"]
    );
    assert!(diff.patch.contains("+draft"), "{}", diff.patch);

    std::fs::remove_dir_all(top.join("apps")).unwrap();
    let error = service.adopt_worktree(&top).await.unwrap_err();
    assert!(error.contains("has no folder apps/shop"), "{error}");
}

/// Configured commands, services and scheduled commands start where the scope says.
#[tokio::test]
async fn commands_of_a_project_in_a_subfolder_start_in_the_same_folder_of_any_worktree() {
    let (temp, repository) = fixture();
    let source = repository.source_workspace_root().to_path_buf();
    let project = source.join("apps/shop");
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::write(project.join("src/main.py"), "1\n").unwrap();
    git(&source, &["add", "."]);
    git(&source, &["commit", "-m", "shop"]);
    let service = test_service(temp.path().join("cache"), project.clone()).unwrap();
    let created = service.create_worktree(CreateWorktreeRequest::default());
    let own = created.await.unwrap().worktree.meta;
    let top = editor_worktree(&repository, "robin");
    let adopted = service.adopt_worktree(&top).await.unwrap();
    assert_eq!(own.copied_folder(), source);
    assert_eq!(adopted.copied_folder(), project);

    let configured = project.join("src");
    let state = project.join(".refact/hooks");
    std::fs::create_dir_all(&state).unwrap();
    let elsewhere = dunce::canonicalize(temp.path()).unwrap();
    for worktree in [&own, &adopted] {
        let scope = crate::scope::ExecutionScope::from_worktree(worktree);
        let top = worktree.checkout_root().to_path_buf();
        let shop = top.join("apps/shop");
        for (folder, expected) in [
            (None, &shop),
            (Some("src"), &shop.join("src")),
            (configured.to_str(), &shop.join("src")),
            (source.to_str(), &top),
            (top.to_str(), &top),
            // These have no place in it.
            (state.to_str(), &state),
            (elsewhere.to_str(), &elsewhere),
        ] {
            let started_in = scope.resolve_command_folder(folder).unwrap().path;
            assert_eq!(&started_in, expected, "{}: {folder:?}", worktree.kind);
        }
        // `shell` starts at the root, but knows the project's folder, too.
        let started_in = [None, configured.to_str()].map(|it| scope.resolve_workdir(it).unwrap());
        assert_eq!(
            started_in.map(|it| it.path),
            [worktree.root.clone(), shop.join("src")]
        );
    }
}

#[tokio::test]
async fn versions_that_know_no_adopted_worktrees_can_read_the_registry() {
    let (_temp, service) = fixture();
    let own = service
        .create_worktree(CreateWorktreeRequest::default())
        .await
        .unwrap();
    let meta = service
        .adopt_worktree(&editor_worktree(&service, "robin"))
        .await
        .unwrap();
    let stored: serde_json::Value =
        serde_json::from_slice(&std::fs::read(service.registry_path()).unwrap()).unwrap();
    let ids = |list: &str| {
        let records = stored[list].as_array().unwrap();
        let ids = records.iter().map(|record| record["meta"]["id"].clone());
        ids.collect::<Vec<_>>()
    };
    assert_eq!(ids("records"), [own.worktree.meta.id]);
    assert_eq!(ids("adopted"), [meta.id]);
}

#[tokio::test]
async fn a_worktree_keeps_its_record_while_its_folder_is_gone() {
    let (_temp, service) = fixture();
    let source = service.source_workspace_root().to_path_buf();
    let root = editor_worktree(&service, "robin");
    let meta = service.adopt_worktree(&root).await.unwrap();
    let own = service
        .create_worktree(CreateWorktreeRequest::default())
        .await
        .unwrap()
        .worktree
        .meta;
    git(
        &source,
        &["worktree", "remove", "--force", root.to_str().unwrap()],
    );

    // Nothing else in the project stumbles over it.
    assert_eq!(names(&service.list_worktrees().await.unwrap()), [&own.id]);
    let fresh = service.list_worktrees_fresh(false).await.unwrap();
    assert_eq!(names(&fresh), [&own.id]);
    let inventory = service.inspect_worktrees().await.unwrap();
    assert_eq!(inventory.worktrees.len(), 1);
    std::fs::write(own.root.join("file.txt"), "changed\n").unwrap();
    let merged = service
        .merge_worktree(&own.id, MergeWorktreeRequest::default())
        .await
        .unwrap();
    assert!(merged.merged, "{merged:?}");

    assert_eq!(service.find_adopted(&meta).await.unwrap(), meta);
    let forged = WorktreeMeta {
        root: source.with_file_name("elsewhere"),
        ..meta.clone()
    };
    assert!(service.find_adopted(&forged).await.is_err());
    assert!(!root.exists());

    git(
        &source,
        &["worktree", "add", root.to_str().unwrap(), "air/robin"],
    );
    assert_eq!(service.adopt_worktree(&root).await.unwrap(), meta);
    assert_eq!(names(&service.list_worktrees().await.unwrap()), [&meta.id]);
}

/// The registry is in the user's cache folder, which people empty.
#[tokio::test]
async fn a_chat_finds_its_worktree_again_without_the_registry() {
    let (_temp, service) = fixture();
    let root = editor_worktree(&service, "robin");
    let meta = service.adopt_worktree(&root).await.unwrap();
    std::fs::remove_file(service.registry_path()).unwrap();
    assert_eq!(service.find_adopted(&meta).await.unwrap(), meta);
    assert_eq!(service.load_registry().await.unwrap().records.len(), 1);
    // Without the folder as well, it must not go on in the main checkout.
    std::fs::remove_file(service.registry_path()).unwrap();
    std::fs::remove_dir_all(&root).unwrap();
    assert_eq!(service.find_adopted(&meta).await.unwrap(), meta);
    let mut forged = meta;
    forged.root = root.with_file_name("wren");
    let error = service.find_adopted(&forged).await.unwrap_err();
    assert!(error.contains("does not exist"), "{error}");
    assert!(service.load_registry().await.unwrap().records.is_empty());
    assert!(!root.exists());
}

#[tokio::test]
async fn a_switched_branch_is_no_reason_to_refuse_a_worktree() {
    let (_temp, service) = fixture();
    let root = editor_worktree(&service, "robin");
    let meta = service.adopt_worktree(&root).await.unwrap();
    for (args, branch) in [
        (&["checkout", "-b", "renamed"][..], Some("renamed")),
        (&["checkout", "--detach"], None),
    ] {
        git(&root, args);
        assert!(service.get_worktree(&meta.id).await.is_ok(), "{args:?}");
        let list = service.list_worktrees_fresh(false).await.unwrap();
        assert_eq!(names(&list), [&meta.id]);
        let adopted = service.adopt_worktree(&root).await.unwrap();
        assert_eq!(adopted.branch.as_deref(), branch);
        assert_eq!(
            (adopted.id, adopted.base_branch),
            (meta.id.clone(), meta.base_branch.clone())
        );
    }
}

#[tokio::test]
async fn refact_removes_and_merges_no_worktree_that_it_did_not_create() {
    #[derive(Debug, Default)]
    struct StopsCommands(AtomicBool);
    impl WorktreeEffectFence for StopsCommands {
        fn begin(
            &self,
            _project: PathBuf,
            _roots: Vec<PathBuf>,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<EffectGuard, String>> + Send + '_>,
        > {
            self.0.store(true, Ordering::Relaxed);
            Box::pin(async { Ok(Arc::new(()) as EffectGuard) })
        }
    }
    let (_temp, service) = fixture();
    let commands = Arc::new(StopsCommands::default());
    let service = service.with_effect_fence(commands.clone());
    let root = editor_worktree(&service, "robin");
    let meta = service.adopt_worktree(&root).await.unwrap();
    let head = |branch: &str| git(&root, &["rev-parse", branch]).trim().to_owned();
    let steps: [(&str, &dyn Fn()); 3] = [
        ("nothing to merge", &|| {}),
        ("a commit", &|| {
            std::fs::write(root.join("file.txt"), "committed\n").unwrap();
            git(&root, &["commit", "-am", "work"]);
        }),
        ("uncommitted files", &|| {
            std::fs::write(root.join("file.txt"), "edited\n").unwrap();
            std::fs::write(root.join("notes.md"), "draft\n").unwrap();
            std::fs::write(root.join("build.log"), "ignored\n").unwrap();
        }),
    ];
    for (step, change) in steps {
        change();
        let before = state(&service, &root);
        let sync = WorktreeSyncRequest::Start {
            target_branch: Some("main".into()),
            expected_source_head: head("HEAD"),
            expected_target_head: head("main"),
            checkpoint: true,
        };
        let refusals = [
            service.delete_worktree(&meta.id, true, true).await.err(),
            service
                .merge_worktree(&meta.id, MergeWorktreeRequest::default())
                .await
                .err(),
            service.preview_worktree_archive(&meta.id).await.err(),
            service.sync_worktree(&meta.id, sync).await.err(),
            service.ensure_owned(&meta.id).await.err(),
        ];
        let ways = ["delete", "merge", "archive", "sync", "ask"];
        for (way, refusal) in ways.iter().zip(refusals) {
            let refusal = refusal.unwrap_or_else(|| panic!("{way} with {step}"));
            assert!(
                refusal.contains("did not create"),
                "{way}, {step}: {refusal}"
            );
        }
        let cleaned = service
            .cleanup_worktrees(WorktreeCleanupRequest {
                ids: vec![meta.id.clone()],
                min_age_hours: 0,
                clean_only: false,
                allow_shared: true,
                delete_branches: true,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(cleaned.deleted.is_empty(), "{step}: {cleaned:?}");
        assert_eq!(cleaned.skipped[0].reason, "not_created_by_refact");
        assert_eq!(state(&service, &root), before, "{step}");
    }
    let inventory = service.inspect_worktrees_with_min_age(0).await.unwrap();
    assert!(inventory.cleanup_candidates.is_empty());
    assert!(
        !commands.0.load(Ordering::Relaxed),
        "no command was stopped"
    );
}

#[tokio::test]
async fn git_forgets_only_worktrees_of_refact() {
    let (temp, service) = fixture();
    let source = service.source_workspace_root().to_path_buf();
    // On a disk that is not mounted at the moment, for example.
    let away = editor_worktree(&service, "away");
    let own = service
        .create_worktree(CreateWorktreeRequest::default())
        .await
        .unwrap()
        .worktree
        .meta
        .root;
    // Of a merge and a check that did not end.
    let left_over = ["refact-merge-target-x/worktree", "refact-integrated-x"];
    let left_over = left_over.map(|name| temp.path().join(name));
    for root in &left_over {
        let path = root.to_str().unwrap();
        git(&source, &["worktree", "add", "--detach", path]);
    }
    for root in left_over.iter().chain([&away, &own]) {
        std::fs::remove_dir_all(root).unwrap();
    }
    service.list_worktrees().await.unwrap();
    let known = git(&source, &["worktree", "list", "--porcelain"]);
    assert!(known.contains(away.to_str().unwrap()), "{known}");
    for root in left_over.iter().chain([&own]) {
        assert!(!known.contains(root.to_str().unwrap()), "{known}");
    }
    assert!(service.load_registry().await.unwrap().records.is_empty());
}

/// How the results of isolated subagents reach a chat.
#[tokio::test]
async fn work_can_be_merged_into_the_branch_of_an_adopted_worktree() {
    let (_temp, service) = fixture();
    let root = editor_worktree(&service, "robin");
    let parent = service.adopt_worktree(&root).await.unwrap();
    let child = service
        .create_worktree(CreateWorktreeRequest {
            base_branch: parent.branch.clone(),
            ..Default::default()
        })
        .await
        .unwrap()
        .worktree
        .meta;
    std::fs::write(child.root.join("file.txt"), "from the child\n").unwrap();
    let merged = service
        .with_nested_merge_identity(child.clone(), parent.clone())
        .merge_worktree(&child.id, MergeWorktreeRequest::default())
        .await
        .unwrap();
    assert!(merged.merged, "{merged:?}");
    let content = std::fs::read_to_string(root.join("file.txt")).unwrap();
    assert_eq!(content, "from the child\n");
    assert!(!child.root.exists());
    assert_eq!(service.adopt_worktree(&root).await.unwrap(), parent);
}

/// A rebase, `git worktree add --detach` and some editors leave a worktree without a branch.
#[tokio::test]
async fn the_work_of_a_child_does_not_land_in_the_main_checkout() {
    let (_temp, service) = fixture();
    let root = editor_worktree(&service, "robin");
    git(&root, &["checkout", "--detach"]);
    let parent = service.adopt_worktree(&root).await.unwrap();
    assert_eq!(parent.branch, None);
    // What an isolated subagent of a chat in this worktree gets.
    let head = git(&root, &["rev-parse", "HEAD"]).trim().to_owned();
    let child = service
        .create_worktree(CreateWorktreeRequest {
            base_branch: parent.branch.clone(),
            base_commit: Some(head),
            ..Default::default()
        })
        .await
        .unwrap()
        .worktree
        .meta;
    assert_eq!(child.base_branch, None);
    std::fs::write(child.root.join("file.txt"), "from the child\n").unwrap();
    let text = |checkout: &Path| std::fs::read_to_string(checkout.join("file.txt")).unwrap();
    let main = service.source_workspace_root();
    // What `worktree_merge` does when it is not told a target.
    let untold = MergeWorktreeRequest::default();
    let refused = service.merge_worktree(&child.id, untold).await.unwrap_err();
    assert!(refused.contains("`git switch -c <name>`"), "{refused}");
    assert_eq!(
        (text(main).as_str(), text(&root).as_str()),
        ("hello\n", "hello\n")
    );

    git(&root, &["switch", "-c", "fix"]);
    let told = MergeWorktreeRequest {
        target_branch: Some("fix".into()),
        ..Default::default()
    };
    let merged = service.merge_worktree(&child.id, told).await.unwrap();
    assert!(merged.merged, "{merged:?}");
    assert_eq!(
        (text(main).as_str(), text(&root).as_str()),
        ("hello\n", "from the child\n")
    );
}

/// Without its worktree the chat goes on in the main checkout, and is saved like that.
#[tokio::test]
async fn a_chat_keeps_its_worktree_while_the_registry_cannot_be_read() {
    let (_temp, service) = fixture();
    let root = editor_worktree(&service, "robin");
    let meta = service.adopt_worktree(&root).await.unwrap();
    std::fs::write(service.registry_path(), "{").unwrap();
    assert_eq!(service.find_adopted(&meta).await, Ok(meta.clone()));
    let refused = service.confirm_adopted(&meta).await.unwrap_err();
    assert!(refused.contains("Failed to parse"), "{refused}");
}

#[tokio::test]
async fn a_chat_loses_a_worktree_of_refact_only_when_that_is_gone() {
    let (_temp, service) = fixture();
    let created = service.create_worktree(CreateWorktreeRequest::default());
    let own = created.await.unwrap().worktree.meta;
    let forged = WorktreeMeta {
        root: service.source_workspace_root().to_path_buf(),
        ..own.clone()
    };
    let registry = std::fs::read(service.registry_path()).unwrap();
    // As a rebase leaves it that stopped half-way.
    git(&own.root, &["checkout", "--detach"]);
    assert_eq!(service.find_saved(&own).await, Ok(own.clone()));
    std::fs::write(service.registry_path(), "{").unwrap();
    assert_eq!(service.find_saved(&own).await, Ok(own.clone()));
    assert!(service.find_saved(&forged).await.is_err());

    std::fs::write(service.registry_path(), registry).unwrap();
    assert!(service.find_saved(&forged).await.is_err());
    git(&own.root, &["checkout", own.branch.as_deref().unwrap()]);
    service.delete_worktree(&own.id, true, true).await.unwrap();
    assert!(service.find_saved(&own).await.is_err());
}

/// For example when a build server writes its cache after the worktree was removed.
#[tokio::test]
async fn what_is_left_of_a_worktree_is_not_the_worktree_around_it() {
    let (_temp, service) = fixture();
    let outer = editor_worktree(&service, "robin");
    let root = outer.join(".worktrees").join("wren");
    let path = root.to_str().unwrap();
    git(&outer, &["worktree", "add", "-b", "air/wren", path]);
    let meta = service.adopt_worktree(&root).await.unwrap();
    assert_eq!(meta.root, root);
    git(&outer, &["worktree", "remove", "--force", path]);
    std::fs::create_dir_all(root.join("cache")).unwrap();
    let refused = service.confirm_adopted(&meta).await.unwrap_err();
    assert!(refused.contains("not a worktree any more"), "{refused}");
    assert_eq!(service.find_adopted(&meta).await, Ok(meta.clone()));
    let known = service.load_registry().await.unwrap().records;
    assert_eq!(known.len(), 1, "nobody asked for the worktree around it");
}
