//! Relocated from `refact-lsp`'s `src/privacy/builtin_deny_tests.rs`: the browser shell's real
//! profile layout comes from the project browser scope, which lives in this crate.

#[tokio::test]
async fn the_browser_shells_real_profile_layout_is_private() {
    use crate::integrations::browser_runtime::project_browser::ProjectBrowserScope;
    use refact_browser::shell::downloads::{downloads_root, incoming_root, staging_root};
    use refact_privacy::builtin::is_private_path;

    let gcx = crate::global_context::tests::make_test_gcx().await;
    let cache = dunce::canonicalize(&gcx.cache_dir).unwrap();
    let project = tempfile::tempdir().unwrap();
    let profile = ProjectBrowserScope::from_source_root(project.path())
        .unwrap()
        .profile_dir(&cache);
    let staged_dir = staging_root(&profile, "rt-real");
    let retained_dir = downloads_root(&profile).join("rt-real");
    let incoming_dir = incoming_root(&profile, "rt-real");
    let staged = staged_dir.join("up_1").join("0").join("a.txt");
    let retained = retained_dir.join("dl_1");
    let incoming = incoming_dir.join("guid.crdownload");

    for path in [&staged, &retained, &incoming] {
        assert!(is_private_path(path), "{}", path.display());
    }
    let agent_download = profile.join("downloads").join("rt-real").join("guid");
    let agent_artifact = profile
        .join("artifacts")
        .join("rt-real")
        .join("screenshots")
        .join("a.png");
    for path in [&agent_download, &agent_artifact] {
        assert!(!is_private_path(path), "{}", path.display());
    }
}
