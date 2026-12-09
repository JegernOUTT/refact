//! Scoped privacy refusals: unverified checkout roots, broken project files and the registry
//! observer must refuse only what they govern.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::filename_filter::{self, PathCheckError};
use super::*;

#[cfg(any(unix, windows))]
pub fn link_workspace_dir(target: &Path, link: &Path) {
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    // cmd's built-ins read a `/` anywhere in an argument as a switch, so a path joined from
    // `worktrees/0123456789abcdef/linked` fails with `Invalid switch - "0123456789abcdef"`.
    // Rebuilding the paths from their components spells them with `\` only.
    #[cfg(windows)]
    assert!(std::process::Command::new("cmd")
        .args(["/D", "/C", "mklink", "/J"])
        .arg(native_separators(link)).arg(native_separators(target))
        .status().unwrap().success(), "junction setup must succeed");
}

/// `path` with every separator spelled as the platform's own (`\` on Windows).
pub fn native_separators(path: &Path) -> PathBuf {
    path.components().collect()
}

#[cfg(windows)]
#[test]
fn junction_arguments_carry_no_forward_slash() {
    let joined = Path::new(r"C:\Temp\.tmp1\cache").join("worktrees/0123456789abcdef/linked");
    let native = native_separators(&joined);
    assert_eq!(native, Path::new(r"C:\Temp\.tmp1\cache\worktrees\0123456789abcdef\linked"));
    assert!(!native.to_str().unwrap().contains('/'));
}

fn destination() -> refact_privacy::Destination {
    records::provider_destination("test/model")
}

fn audit(gcx: &Arc<GlobalContext>, path: &Path) -> Result<(), PathCheckError> {
    filename_filter::check_paths(gcx, &destination(), [path])
}

/// Withheld without a policy decision: refused by scope, or unavailable.
fn unavailable(result: Result<(), PathCheckError>) -> bool {
    matches!(result, Err(ref error) if !matches!(error, PathCheckError::Denied(_)))
}

fn denied(result: Result<(), PathCheckError>) -> bool {
    matches!(result, Err(PathCheckError::Denied(_)))
}

fn git_source(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    for args in [
        &["init", "-b", "main"][..],
        &["-c", "user.name=Test", "-c", "user.email=test@example.com", "commit", "--allow-empty",
            "-m", "initial"],
    ] {
        assert!(std::process::Command::new("git").args(args).current_dir(path).status().unwrap()
            .success());
    }
}

async fn registry_fixture(
    gcx: &Arc<GlobalContext>,
) -> (refact_worktrees::service::WorktreeService, PathBuf) {
    let source = gcx.cache_dir.join("source");
    git_source(&source);
    let service = refact_worktrees::service::WorktreeService::new_async(
        gcx.cache_dir.clone(), source.clone(),
    ).await.unwrap();
    (service, source)
}

async fn create_worktree(
    service: &refact_worktrees::service::WorktreeService,
) -> refact_worktrees::types::WorktreeMeta {
    service.create_worktree(refact_worktrees::types::CreateWorktreeRequest {
        kind: Some("chat".into()),
        ..Default::default()
    }).await.unwrap().worktree.meta
}

async fn enable_rules(gcx: &Arc<GlobalContext>, enabled: bool) {
    save_privacy_policy(gcx.clone(), PrivacyPolicy {
        enabled: Some(enabled),
        blocked: vec!["blocked-by-rules.txt".into()],
        ..Default::default()
    }).await.unwrap();
}

fn context_turn(path: &Path) -> Vec<refact_core::chat_types::ChatMessage> {
    use refact_core::chat_types::{ChatContent, ChatMessage, ContextFile};
    vec![ChatMessage {
        role: "context_file".into(),
        content: ChatContent::ContextFiles(vec![ContextFile {
            file_name: path.to_string_lossy().into_owned(),
            file_content: "content".into(),
            line1: 1,
            line2: 1,
            file_rev: None,
            symbols: Vec::new(),
            gradient_type: 0,
            usefulness: 0.0,
            skip_pp: false,
        }]),
        ..Default::default()
    }]
}

#[tokio::test]
async fn deleted_workspace_checkout_refuses_only_its_own_paths() {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let (service, _) = registry_fixture(&gcx).await;
    initialize_privacy(gcx.clone()).await.unwrap();
    let checkout = create_worktree(&service).await;
    let ordinary = gcx.cache_dir.join("ordinary-project");
    std::fs::create_dir_all(&ordinary).unwrap();
    let ordinary_file = ordinary.join("notes.txt");
    std::fs::write(&ordinary_file, "notes").unwrap();
    enable_rules(&gcx, true).await;
    assert!(change_workspace_roots(&gcx, |roots| {
        roots.extend([checkout.root.clone(), ordinary.clone()]);
        true
    }).await.unwrap());
    let checkout_file = checkout.root.join("file.txt");
    audit(&gcx, &checkout_file).unwrap();

    // Delete it as the service's registry writer does, leaving the workspace entry in place.
    let expected = service.load_registry().await.unwrap();
    let mut registry = expected.clone();
    registry.records.retain(|record| record.meta.id != checkout.id);
    service.compare_and_save_registry(&expected, &registry).await.unwrap();
    std::fs::remove_dir_all(&checkout.root).unwrap();
    assert!(gcx.documents_state.workspace_folders.lock().unwrap().contains(&checkout.root));
    refresh_committed_policy(gcx.clone()).await;

    audit(&gcx, &ordinary_file).expect("an unrelated path must keep its ordinary decision");
    filename_filter::check_messages(&gcx, &context_turn(&ordinary_file), "test/model")
        .expect("a turn carrying an unrelated path must dispatch");
    assert!(unavailable(audit(&gcx, &checkout_file)), "the deleted checkout is unverifiable");
    assert!(filename_filter::committed(&gcx).is_ok());

    enable_rules(&gcx, false).await;
    audit(&gcx, &ordinary_file).unwrap();
    audit(&gcx, &checkout_file).expect("nothing is refused while filename rules are disabled");
}

#[tokio::test]
async fn malformed_managed_workspace_roots_have_no_ordinary_authority() {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    enable_rules(&gcx, true).await;
    let project = gcx.cache_dir.join("worktrees").join("0123456789abcdef");
    let bad_id = project.join("not.a.checkout");
    let file_under_id = bad_id.join("notes.txt");
    let file_under_project = project.join("nested/notes.txt");
    let ordinary = gcx.cache_dir.join("ordinary-project");
    std::fs::create_dir_all(file_under_project.parent().unwrap()).unwrap();
    std::fs::create_dir_all(&bad_id).unwrap();
    std::fs::create_dir_all(&ordinary).unwrap();
    std::fs::write(&file_under_id, "notes").unwrap();
    std::fs::write(&file_under_project, "notes").unwrap();
    std::fs::write(ordinary.join("notes.txt"), "notes").unwrap();
    for root in [&bad_id, &project] {
        assert!(change_workspace_roots(&gcx, |roots| {
            roots.push(root.clone());
            true
        }).await.unwrap());
    }
    assert!(change_workspace_roots(&gcx, |roots| {
        roots.push(ordinary.clone());
        true
    }).await.unwrap());
    assert!(unavailable(audit(&gcx, &file_under_id)));
    assert!(unavailable(audit(&gcx, &file_under_project)));
    audit(&gcx, &ordinary.join("notes.txt")).unwrap();
    for file in [&file_under_id, &file_under_project] {
        assert!(crate::files_correction::check_if_its_inside_a_workspace_worktree_or_config(
            gcx.clone(), file,
        ).await.is_err(), "{} gained workspace read authority", file.display());
    }
    crate::files_correction::check_if_its_inside_a_workspace_worktree_or_config(
        gcx.clone(), &ordinary.join("notes.txt"),
    ).await.unwrap();

    enable_rules(&gcx, false).await;
    audit(&gcx, &file_under_id).unwrap();
    assert!(crate::files_correction::check_if_its_inside_a_workspace_worktree_or_config(
        gcx.clone(), &file_under_id,
    ).await.is_err());
}

#[cfg(unix)]
#[tokio::test]
async fn mapping_publication_keeps_the_lexical_source_spelling() {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let (service, source) = registry_fixture(&gcx).await;
    std::fs::write(source.join("ordinary.txt"), "ordinary").unwrap();
    std::os::unix::fs::symlink(source.join("ordinary.txt"), source.join("link.txt")).unwrap();
    assert!(change_workspace_roots(&gcx, |roots| {
        roots.push(source.clone());
        true
    }).await.unwrap());
    save_privacy_policy(gcx.clone(), PrivacyPolicy {
        blocked: vec![format!("{}/link.t?t", source.display())],
        ..Default::default()
    }).await.unwrap();
    // No observer: the registry is written, but the mapping is not yet published.
    let checkout = create_worktree(&service).await.root;
    std::fs::write(checkout.join("link.txt"), "regular").unwrap();
    std::fs::write(checkout.join("ordinary.txt"), "ordinary").unwrap();
    assert!(!filename_filter::committed_mappings(&gcx).iter().any(|m| m.root == checkout));
    assert!(denied(audit(&gcx, &checkout.join("link.txt"))), "denied before publication");
    audit(&gcx, &checkout.join("ordinary.txt")).unwrap();

    refresh_committed_policy(gcx.clone()).await;
    assert!(filename_filter::committed_mappings(&gcx).iter().any(|m| m.root == checkout));
    assert!(denied(audit(&gcx, &checkout.join("link.txt"))), "denied after publication");
    audit(&gcx, &checkout.join("ordinary.txt")).unwrap();
}

#[tokio::test]
async fn corrupt_project_policy_is_admitted_and_refuses_only_that_project() {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let broken = gcx.cache_dir.join("broken-project");
    let healthy = gcx.cache_dir.join("healthy-project");
    write_privacy_file(&broken.join(".refact/privacy.yaml"), "privacy_rules: [").await.unwrap();
    write_privacy_file(&healthy.join(".refact/privacy.yaml"), "blocked: [secret.txt]\n")
        .await.unwrap();
    let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
    let roots = [&broken, &healthy].map(|root| url::Url::from_directory_path(root).unwrap());
    let response = crate::http::routers::v1::lsp_like_handlers::handle_v1_lsp_initialize(
        axum::extract::State(app.clone()),
        serde_json::to_vec(&serde_json::json!({"project_roots": roots})).unwrap().into(),
    ).await.expect("LSP initialize must admit a project with a broken policy file");
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let admitted = gcx.documents_state.workspace_folders.lock().unwrap().clone();
    assert!(admitted.contains(&broken) && admitted.contains(&healthy), "{admitted:?}");
    assert!(unavailable(audit(&gcx, &broken.join("notes.txt"))));
    audit(&gcx, &healthy.join("notes.txt")).unwrap();
    assert!(denied(audit(&gcx, &healthy.join("secret.txt"))));
    let status = crate::privacy::status::privacy_status_projection(&app);
    assert!(status.config_error.as_deref().is_some_and(|error| error.contains("broken-project")),
        "{:?}", status.config_error);

    write_privacy_file(&broken.join(".refact/privacy.yaml"), "blocked: [other.txt]\n")
        .await.unwrap();
    reload_privacy(gcx.clone()).await.unwrap();
    audit(&gcx, &broken.join("notes.txt")).unwrap();
    let status = crate::privacy::status::privacy_status_projection(&app);
    assert!(status.config_error.is_none(), "{:?}", status.config_error);
}

#[cfg(test)]
#[tokio::test]
#[serial_test::serial(runtime_settings)]
async fn cli_startup_with_a_corrupt_policy_starts_and_refuses_its_scope() {
    use crate::global_context::{create_global_context, CommandLine};
    for global_broken in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let (cache, config, root) =
            (temp.path().join("cache"), temp.path().join("config"), temp.path().join("workspace"));
        let other = temp.path().join("other/notes.txt");
        tokio::fs::create_dir_all(&cache).await.unwrap();
        tokio::fs::create_dir_all(root.join(".refact")).await.unwrap();
        tokio::fs::create_dir_all(&config).await.unwrap();
        let (global, project) = if global_broken {
            ("privacy_rules: [", "{}\n")
        } else {
            ("{}\n", "privacy_rules: [")
        };
        tokio::fs::write(config.join("privacy.yaml"), global).await.unwrap();
        tokio::fs::write(root.join(".refact/privacy.yaml"), project).await.unwrap();
        let cmdline = CommandLine::from_iter_safe([
            "cli-privacy-test", "--no-scheduler", "--workspace-folder", root.to_str().unwrap(),
        ]).unwrap();
        let (gcx, _) = create_global_context(cache, config, cmdline).await
            .expect("a broken privacy file must not stop startup");
        initialize_privacy(gcx.clone()).await.unwrap();
        assert_eq!(*gcx.documents_state.workspace_folders.lock().unwrap(), vec![root.clone()]);
        assert!(unavailable(audit(&gcx, &root.join("notes.txt"))));
        let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
        let status = crate::privacy::status::privacy_status_projection(&app);
        assert!(status.config_error.is_some(), "the broken file must be visible");
        if global_broken {
            assert!(unavailable(audit(&gcx, &other)), "a broken global policy refuses everything");
        } else {
            audit(&gcx, &other).expect("another project's path keeps its decision");
        }
        gcx.shutdown.cancel();
    }
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn http_workspace_admission_rejects_managed_alias_without_loading_ordinary_policy() {
    use crate::http::routers::v1::lsp_like_handlers::{
        handle_v1_lsp_add_folder, handle_v1_lsp_initialize,
    };

    let gcx = crate::global_context::tests::make_test_gcx().await;
    enable_rules(&gcx, true).await;
    let ordinary = gcx.cache_dir.join("ordinary-project");
    let canonical_ordinary = canonical_path(ordinary.to_string_lossy().into_owned());
    let project_policy = canonical_ordinary.join(".refact/privacy.yaml");
    write_privacy_file(&project_policy, "blocked: [ordinary-secret.txt]\n").await.unwrap();
    let secret = ordinary.join("ordinary-secret.txt");
    std::fs::write(&secret, "test").unwrap();
    let managed_alias = gcx.cache_dir.join("worktrees/0123456789abcdef/linked");
    link_workspace_dir(&ordinary, &managed_alias);
    let alias_uri = url::Url::from_directory_path(&managed_alias).unwrap();
    let app = axum::extract::State(crate::app_state::AppState::from_gcx(gcx.clone()).await);

    let response = handle_v1_lsp_initialize(
        app.clone(),
        serde_json::to_vec(&serde_json::json!({"project_roots": [&alias_uri]})).unwrap().into(),
    ).await;
    assert!(gcx.documents_state.workspace_folders.lock().unwrap().is_empty());
    assert!(!gcx.privacy_policy_load.read().unwrap().project_paths.contains(&project_policy));
    audit(&gcx, &secret).expect("the destination project must not become a policy source");
    assert_eq!(response.unwrap_err().status_code, axum::http::StatusCode::BAD_REQUEST);

    let response = handle_v1_lsp_add_folder(
        app.clone(),
        serde_json::to_vec(&serde_json::json!({"uri": alias_uri})).unwrap().into(),
    ).await;
    assert!(gcx.documents_state.workspace_folders.lock().unwrap().is_empty());
    assert_eq!(response.unwrap_err().status_code, axum::http::StatusCode::BAD_REQUEST);

    let ordinary_alias = gcx.cache_dir.join("ordinary-alias");
    link_workspace_dir(&ordinary, &ordinary_alias);
    let ordinary_uri = url::Url::from_directory_path(&ordinary_alias).unwrap();
    let response = handle_v1_lsp_initialize(
        app,
        serde_json::to_vec(&serde_json::json!({"project_roots": [ordinary_uri]})).unwrap().into(),
    ).await.unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    assert_eq!(*gcx.documents_state.workspace_folders.lock().unwrap(), vec![canonical_ordinary]);
    assert!(denied(audit(&gcx, &secret)));
}

#[cfg(any(unix, windows))]
#[cfg(test)]
#[tokio::test]
#[serial_test::serial(runtime_settings)]
async fn cli_workspace_startup_rejects_managed_alias_before_publishing_ordinary_policy() {
    use crate::global_context::{create_global_context, CommandLine};

    let temp = tempfile::tempdir().unwrap();
    let cache = temp.path().join("cache");
    let config = temp.path().join("config");
    let ordinary = temp.path().join("ordinary-project");
    write_privacy_file(&ordinary.join(".refact/privacy.yaml"), "blocked: [secret.txt]\n")
        .await.unwrap();
    write_privacy_file(&config.join("privacy.yaml"), "{}\n").await.unwrap();
    let alias = cache.join("worktrees/0123456789abcdef/linked");
    link_workspace_dir(&ordinary, &alias);
    let cmdline = CommandLine::from_iter_safe([
        "cli-privacy-test", "--no-scheduler", "--workspace-folder", alias.to_str().unwrap(),
    ]).unwrap();
    let error = match create_global_context(cache, config, cmdline).await {
        Ok((gcx, _)) => {
            gcx.shutdown.cancel();
            panic!("the alias enrolled its ordinary destination as a workspace project");
        }
        Err(error) => error,
    };
    assert!(error.contains("resolves outside the managed worktrees directory"), "{error}");
}

#[tokio::test]
async fn retained_project_error_is_visible_before_a_restart() {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let project = gcx.cache_dir.join("project");
    let policy = project.join(".refact/privacy.yaml");
    write_privacy_file(&policy, "blocked: [secret.txt]\n").await.unwrap();
    assert!(change_workspace_roots(&gcx, |roots| {
        roots.push(project.clone());
        true
    }).await.unwrap());
    let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
    let status = crate::privacy::status::privacy_status_projection(&app);
    assert!(status.config_error.is_none(), "{:?}", status.config_error);
    std::fs::write(&policy, "privacy_rules: [").unwrap();
    reload_privacy(gcx.clone()).await.unwrap();
    assert!(denied(audit(&gcx, &project.join("secret.txt"))), "last valid rules still apply");
    audit(&gcx, &project.join("notes.txt")).unwrap();
    let status = crate::privacy::status::privacy_status_projection(&app);
    assert!(status.config_error.as_deref().is_some_and(|error| error.contains("privacy.yaml")),
        "{:?}", status.config_error);
}

#[tokio::test]
async fn observer_identity_rejection_never_vetoes_the_worktree_service() {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let (service, _) = registry_fixture(&gcx).await;
    // Written before this engine observes the registry, as by another process.
    let rejected = create_worktree(&service).await;
    let index = rejected.root.parent().unwrap().join("index.json");
    let mut registry: refact_worktrees::types::WorktreeRegistry =
        serde_json::from_slice(&std::fs::read(&index).unwrap()).unwrap();
    registry.records[0].meta.source_workspace_root = gcx.cache_dir.join("elsewhere");
    std::fs::write(&index, serde_json::to_vec(&registry).unwrap()).unwrap();
    initialize_privacy(gcx.clone()).await.unwrap();
    enable_rules(&gcx, true).await;

    service.load_registry().await.expect("the privacy observer must not veto a registry read");
    let accepted = create_worktree(&service).await;
    service.load_registry().await.unwrap();
    let mappings = filename_filter::committed_mappings(&gcx);
    assert!(mappings.iter().any(|mapping| mapping.root == accepted.root));
    assert!(!mappings.iter().any(|mapping| mapping.root == rejected.root));
    assert!(change_workspace_roots(&gcx, |roots| {
        roots.extend([accepted.root.clone(), rejected.root.clone()]);
        true
    }).await.unwrap());
    audit(&gcx, &accepted.root.join("file.txt")).unwrap();
    assert!(unavailable(audit(&gcx, &rejected.root.join("file.txt"))));
}

#[tokio::test]
async fn missing_source_mapping_is_not_republished_on_every_registry_read() {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let (service, source) = registry_fixture(&gcx).await;
    initialize_privacy(gcx.clone()).await.unwrap();
    let checkout = create_worktree(&service).await.root;
    assert!(filename_filter::committed_mappings(&gcx).iter().any(|m| m.root == checkout));
    std::fs::rename(&source, gcx.cache_dir.join("moved-source")).unwrap();
    refresh_committed_policy(gcx.clone()).await;
    assert!(!filename_filter::committed_mappings(&gcx).iter().any(|m| m.root == checkout));
    let revision = refact_worktrees::service::registry_revision(&gcx.cache_dir);
    service.load_registry().await.unwrap();
    service.load_registry().await.unwrap();
    assert!(refact_worktrees::service::registry_revision(&gcx.cache_dir) == revision,
        "an unchanged mapping set must not bump the registry generation");
    assert!(!filename_filter::committed_mappings(&gcx).iter().any(|m| m.root == checkout));
}

#[tokio::test]
async fn classification_key_survives_a_cold_broken_root_and_tracks_refusals() {
    use crate::privacy::classification_cache::{policy_fingerprint, privacy_key, ClearanceStamp};
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let healthy = gcx.cache_dir.join("healthy-project");
    let broken = gcx.cache_dir.join("broken-project");
    let another = gcx.cache_dir.join("another-broken-project");
    std::fs::create_dir_all(&healthy).unwrap();
    for root in [&broken, &another] {
        write_privacy_file(&root.join(".refact/privacy.yaml"), "privacy_rules: [").await.unwrap();
    }
    assert!(change_workspace_roots(&gcx, |roots| {
        roots.extend([healthy.clone(), broken.clone()]);
        true
    }).await.unwrap());
    let key = privacy_key(&gcx).expect("a healthy project keeps its classification");
    let snapshot = crate::privacy::classification_cache::snapshot(&gcx).unwrap();
    let healthy_file = healthy.join("notes.txt");
    let broken_file = broken.join("notes.txt");
    assert_ne!(snapshot.classify_for_read_admission(&gcx, &healthy_file).name, "blocked");
    assert_eq!(snapshot.classify_for_read_admission(&gcx, &broken_file).name, "blocked");
    // The gate a deferred tool-job result passes before delivery.
    let stamp = ClearanceStamp::capture(&gcx).expect("a healthy result is not withheld");
    audit(&gcx, &healthy_file).unwrap();
    stamp.finish_audit(&gcx).unwrap();
    assert!(unavailable(audit(&gcx, &broken_file)));

    let fingerprint = policy_fingerprint(&gcx).unwrap();
    let policy = filename_filter::committed(&gcx).unwrap().policy.clone();
    assert!(change_workspace_roots(&gcx, |roots| {
        roots.push(another.clone());
        true
    }).await.unwrap());
    assert_eq!(filename_filter::committed(&gcx).unwrap().policy, policy);
    assert!(privacy_key(&gcx).unwrap() != key, "a refusal change must change the key");
    assert_ne!(policy_fingerprint(&gcx).unwrap(), fingerprint);
}

#[tokio::test]
async fn mapping_publication_never_withdraws_a_refusal_before_the_source_rules() {
    for corrupt in [false, true] {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let (service, source) = registry_fixture(&gcx).await;
        let source_rules = if corrupt { "privacy_rules: [" } else { "blocked: [secret.txt]\n" };
        write_privacy_file(&source.join(".refact/privacy.yaml"), source_rules).await.unwrap();
        let checkout = create_worktree(&service).await.root;
        // Unknown to this engine when the checkout is admitted.
        let index = checkout.parent().unwrap().join("index.json");
        let hidden = index.with_extension("hidden");
        std::fs::rename(&index, &hidden).unwrap();
        enable_rules(&gcx, true).await;
        initialize_privacy(gcx.clone()).await.unwrap();
        assert!(change_workspace_roots(&gcx, |roots| {
            roots.push(checkout.clone());
            true
        }).await.unwrap());
        let secret = checkout.join("secret.txt");
        assert!(unavailable(audit(&gcx, &secret)));

        std::fs::rename(&hidden, &index).unwrap();
        service.load_registry().await.unwrap();
        assert!(filename_filter::committed_mappings(&gcx).iter().any(|m| m.root == checkout));
        let gap = audit(&gcx, &secret);
        assert!(gap.is_err(), "allowed before the source rules were committed: {gap:?}");

        refresh_committed_policy(gcx.clone()).await;
        if corrupt {
            assert!(unavailable(audit(&gcx, &secret)), "a cold-corrupt source refuses");
        } else {
            assert!(denied(audit(&gcx, &secret)), "the source rule decides");
            audit(&gcx, &checkout.join("notes.txt")).unwrap();
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn managed_spelling_symlinked_into_a_workspace_gets_no_ordinary_authority() {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let workspace = gcx.cache_dir.join("ordinary-project");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("notes.txt"), "notes").unwrap();
    assert!(change_workspace_roots(&gcx, |roots| {
        roots.push(workspace.clone());
        true
    }).await.unwrap());
    let link = gcx.cache_dir.join("worktrees/0123456789abcdef/linked");
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&workspace, &link).unwrap();
    let check = |path: PathBuf| {
        let gcx = gcx.clone();
        async move {
            crate::files_correction::check_if_its_inside_a_workspace_worktree_or_config(gcx, &path)
                .await
        }
    };
    check(workspace.join("notes.txt")).await.unwrap();
    assert!(check(link.join("notes.txt")).await.is_err(),
        "a managed spelling resolved into a workspace gained its authority");
}

#[test]
fn scoped_refusals_are_never_retried_as_transient() {
    for reason in [
        format!("{} (/p: parse error). Fix it.", filename_filter::UNREADABLE_RULES_REFUSAL),
        format!("{} (/p) while rules are enabled.", filename_filter::UNVERIFIED_CHECKOUT_REFUSAL),
    ] {
        let error = crate::chat::stream_core::LlmStreamError::from(reason.clone());
        assert!(!error.permits_automatic_retry(), "{reason}");
        assert!(!error.should_retry(0, &std::sync::atomic::AtomicBool::new(false)));
    }
}

#[tokio::test]
async fn considered_project_files_are_matching_inputs() {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let source = gcx.cache_dir.join("source");
    let mapping = crate::files_correction::RegisteredWorktreePathMapping {
        root: gcx.cache_dir.join("worktrees/0123456789abcdef/checkout-id"),
        source_root: source.clone(),
    };
    publish_test_scope(&gcx, Vec::new(), vec![mapping.clone()], Vec::new());
    let before = filename_filter::committed(&gcx).unwrap();
    let stamp = classification_cache::ClearanceStamp::capture(&gcx).unwrap();
    assert!(stamp.try_commit_scope(&gcx).is_some());
    publish_test_scope(&gcx, Vec::new(), vec![mapping], vec![source.join(".refact/privacy.yaml")]);
    let after = filename_filter::committed(&gcx).unwrap();
    assert!(stamp.try_commit_scope(&gcx).is_none(), "native delivery retained stale clearance");
    assert!(!before.same_matching_inputs(&after), "a considered-only change was missed");
}
