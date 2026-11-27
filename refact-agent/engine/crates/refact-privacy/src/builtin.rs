use std::path::Path;
use std::sync::OnceLock;

use crate::matching::CompiledPolicy;
use crate::policy::PrivacyPolicy;

pub(crate) const PROFILES_DIR: &str = "project_browser_profiles";

pub fn deny_patterns() -> Vec<String> {
    [
        "refact-shell",
        "refact-shell/**",
        "artifacts/*/uploads",
        "artifacts/*/uploads/**",
    ]
    .iter()
    .map(|tail| format!("**/{PROFILES_DIR}/*/{tail}"))
    .collect()
}

pub fn is_private_path(path: &Path) -> bool {
    static POLICY: OnceLock<CompiledPolicy> = OnceLock::new();
    POLICY
        .get_or_init(|| {
            PrivacyPolicy::default()
                .compile()
                .expect("the built-in deny patterns are valid globs")
        })
        .zone_for_path(path)
        .name
        == "blocked"
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use refact_core::privacy_types::FilePrivacyLevel;

    use super::is_private_path;
    use crate::policy::{PrivacyPolicy, ShellBehavior, Zone};
    use crate::{allows_native_file_write, file_privacy_level_with_policy, CompiledPolicy};

    const CACHE_ROOTS: [&str; 5] = [
        "/home/dev/.cache/refact",
        "/Users/dev/Library/Caches/refact",
        "C:\\Users\\Dev\\AppData\\Local\\refact\\cache",
        "\\\\?\\C:\\Users\\Dev\\AppData\\Local\\refact",
        "/srv/ci cache/refact",
    ];

    const PRIVATE: [&str; 13] = [
        "artifacts/rt-1/uploads",
        "artifacts/rt-1/uploads/up_8f3a/0/report.pdf",
        "artifacts/rt-1/uploads/up_8f3a/1/report.pdf",
        "artifacts/rt-1/uploads/up_8f3a/tree/photos/2024/a.jpg",
        "artifacts/9f2c1e7a-0b64-4f0e-9b2e-5a7d3c1f8e00/uploads/up_8f3a/0/a.bin",
        "refact-shell",
        "refact-shell/downloads",
        "refact-shell/downloads/rt-1",
        "refact-shell/downloads/rt-1/dl_77aa",
        "refact-shell/downloads/rt-1/dl_77aa.json",
        "refact-shell/downloads/rt-1/.stopped",
        "refact-shell/history.sqlite",
        "refact-shell/downloads/rt-1/nested/dir/file.txt",
    ];

    const NEIGHBOURS: [&str; 11] = [
        "artifacts/rt-1/screenshots/home.png",
        "artifacts/rt-1/page.pdf",
        "artifacts/rt-1/uploads-archive/a.zip",
        "artifacts/rt-1/uploadsx",
        "artifacts/uploads",
        "downloads/rt-1/0a1b2c3d-0000-4000-8000-000000000000",
        "downloads/uploads/a.bin",
        "refact-shell-notes.txt",
        "refact-shellx/downloads/a",
        "Default/Preferences",
        "SingletonLock",
    ];

    fn compiled(policy: &PrivacyPolicy) -> CompiledPolicy {
        policy.compile().expect("policy should compile")
    }

    fn separator(root: &str) -> char {
        if root.contains('\\') {
            '\\'
        } else {
            '/'
        }
    }

    fn under_profile(root: &str, relative: &str) -> String {
        let separator = separator(root);
        let relative = relative.replace('/', &separator.to_string());
        format!("{root}{separator}project_browser_profiles{separator}1a2b3c4d5e6f7a8b{separator}{relative}")
    }

    fn assert_denied(compiled: &CompiledPolicy, path: &str) {
        let zone = compiled.zone_for_path(Path::new(path));
        assert_eq!(zone.name, "blocked", "{path}");
        assert!(zone.send_to.is_empty(), "{path}");
        assert_eq!(zone.on_shell_read, ShellBehavior::Deny, "{path}");
        assert_eq!(
            file_privacy_level_with_policy(compiled, Path::new(path)),
            FilePrivacyLevel::Blocked,
            "{path}"
        );
        assert!(
            !allows_native_file_write(compiled, Path::new(path)),
            "{path}"
        );
    }

    fn assert_allowed(compiled: &CompiledPolicy, path: &str) {
        let zone = compiled.zone_for_path(Path::new(path));
        assert_eq!(zone.name, "normal", "{path}");
        assert_eq!(
            file_privacy_level_with_policy(compiled, Path::new(path)),
            FilePrivacyLevel::AllowToSendAnywhere,
            "{path}"
        );
    }

    #[test]
    fn staged_uploads_and_retained_downloads_are_denied_under_every_cache_layout() {
        let compiled = compiled(&PrivacyPolicy::default());

        for root in CACHE_ROOTS {
            for relative in PRIVATE {
                assert_denied(&compiled, &under_profile(root, relative));
            }
        }
    }

    #[test]
    fn the_profiles_directory_name_matches_whatever_its_case_and_position() {
        let compiled = compiled(&PrivacyPolicy::default());

        for path in [
            "project_browser_profiles/p1/refact-shell/downloads/rt-1/dl_1",
            "PROJECT_BROWSER_PROFILES/P1/Refact-Shell/Downloads/RT-1/DL_1",
            "/Cache/Project_Browser_Profiles/p1/Artifacts/RT-1/Uploads/up_1/0/a.bin",
            "C:\\Cache\\Project_Browser_Profiles\\p1\\refact-shell",
        ] {
            assert_denied(&compiled, path);
        }
        for path in [
            "browser_profiles/p1/refact-shell/downloads/rt-1/dl_1",
            "/Cache/Project_Browser_Profiles/p1/Artifacts/RT-1/Screenshots/a.png",
        ] {
            assert_allowed(&compiled, path);
        }
    }

    #[test]
    fn neighbouring_profile_files_and_workspace_look_alikes_stay_allowed() {
        let compiled = compiled(&PrivacyPolicy::default());

        for root in CACHE_ROOTS {
            for relative in NEIGHBOURS {
                assert_allowed(&compiled, &under_profile(root, relative));
            }
        }
        for path in [
            "/work/proj/uploads/photo.png",
            "/work/proj/artifacts/build/uploads/a.png",
            "/work/proj/artifacts/rt-1/uploads/a.png",
            "/work/proj/refact-shell/downloads/a",
            "/work/proj/downloads/a.pdf",
            "/work/proj/project_browser_profiles/readme.md",
            "/work/proj/project_browser_profiles/p1/downloads/a",
            "/work/proj/src/uploads.rs",
            "/work/proj/src/refact-shell.rs",
            "C:\\work\\proj\\uploads\\photo.png",
        ] {
            assert_allowed(&compiled, path);
        }
    }

    #[test]
    fn no_user_policy_can_open_the_zone() {
        let permissive = PrivacyPolicy {
            zones: vec![
                Zone {
                    name: "open".to_string(),
                    patterns: vec!["**".to_string(), "*".to_string()],
                    send_to: vec!["*".to_string()],
                    on_shell_read: ShellBehavior::Withhold,
                },
                Zone {
                    name: "normal".to_string(),
                    patterns: vec!["**".to_string()],
                    send_to: vec!["*".to_string()],
                    on_shell_read: ShellBehavior::Withhold,
                },
            ],
            ..PrivacyPolicy::default()
        };
        let impostor = PrivacyPolicy {
            zones: vec![Zone {
                name: "blocked".to_string(),
                patterns: vec!["**".to_string()],
                send_to: vec!["*".to_string()],
                on_shell_read: ShellBehavior::Withhold,
            }],
            ..PrivacyPolicy::default()
        };

        for policy in [&permissive, &impostor] {
            let compiled = compiled(policy);
            for root in CACHE_ROOTS {
                for relative in PRIVATE {
                    assert_denied(&compiled, &under_profile(root, relative));
                }
            }
        }
    }

    #[test]
    fn the_zone_is_present_before_any_user_pattern_and_user_patterns_still_apply() {
        let default = compiled(&PrivacyPolicy::default());
        assert!(default.zone_named("blocked").is_some());

        let policy = PrivacyPolicy {
            blocked: vec!["secret.key".to_string()],
            ..PrivacyPolicy::default()
        };
        let compiled = compiled(&policy);
        assert_denied(&compiled, "/work/proj/secret.key");
        assert_denied(&compiled, &under_profile(CACHE_ROOTS[0], PRIVATE[1]));
        assert_allowed(&compiled, "/work/proj/other.key");
    }

    #[test]
    fn a_broken_user_pattern_is_still_reported_as_the_users_pattern() {
        let policy = PrivacyPolicy {
            blocked: vec!["[".to_string()],
            ..PrivacyPolicy::default()
        };

        assert!(matches!(
            policy.compile(),
            Err(crate::PolicyError::InvalidGlob { pattern, .. }) if pattern == "["
        ));
    }

    #[test]
    fn a_batch_of_paths_with_one_private_file_is_denied_as_a_whole() {
        let compiled = compiled(&PrivacyPolicy::default());
        let private = under_profile(CACHE_ROOTS[0], PRIVATE[8]);

        let zone = compiled
            .strictest_zone_for_paths([Path::new("/work/proj/src/lib.rs"), Path::new(&private)]);
        assert!(zone.send_to.is_empty());
        assert_eq!(zone.on_shell_read, ShellBehavior::Deny);

        let mut batch =
            crate::ClassificationBatch::new(crate::PrivacyPolicy::default().compile().unwrap());
        let zone = batch.strictest_zone_for_paths_with_roots(
            [Path::new("/work/proj/src/lib.rs"), Path::new(&private)],
            [Path::new("/work/proj")],
        );
        assert!(zone.send_to.is_empty());
        assert_eq!(zone.on_shell_read, ShellBehavior::Deny);

        let allowed = compiled.strictest_zone_for_paths([Path::new("/work/proj/src/lib.rs")]);
        assert_eq!(allowed.send_to, vec!["*"]);
    }

    #[test]
    fn a_workspace_that_contains_the_cache_sees_the_same_verdict_through_relative_candidates() {
        let compiled = compiled(&PrivacyPolicy::default());
        let cache = "/work/proj/.cache/refact";
        let private = under_profile(cache, PRIVATE[8]);
        let neighbour = under_profile(cache, NEIGHBOURS[0]);

        let zone = compiled
            .zone_for_path_with_roots(Path::new(&private), [Path::new("/work/proj/.cache/refact")]);
        assert_eq!(zone.name, "blocked");
        let zone = compiled.zone_for_path_with_roots(
            Path::new(&neighbour),
            [Path::new("/work/proj/.cache/refact")],
        );
        assert_eq!(zone.name, "normal");

        let profile_root = under_profile(cache, "").trim_end_matches('/').to_string();
        let zone =
            compiled.zone_for_path_with_roots(Path::new(&private), [Path::new(&profile_root)]);
        assert_eq!(zone.name, "blocked");
    }

    #[cfg(unix)]
    #[test]
    fn links_cannot_launder_a_private_file_into_the_workspace() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("cache/project_browser_profiles/p1");
        let downloads = profile.join("refact-shell/downloads/rt-1");
        let uploads = profile.join("artifacts/rt-1/uploads/up_1/0");
        std::fs::create_dir_all(&downloads).unwrap();
        std::fs::create_dir_all(&uploads).unwrap();
        let download = downloads.join("dl_1");
        let upload = uploads.join("report.pdf");
        std::fs::write(&download, "x").unwrap();
        std::fs::write(&upload, "y").unwrap();
        let workspace = temp.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        std::os::unix::fs::symlink(&download, workspace.join("innocent.txt")).unwrap();
        std::os::unix::fs::symlink(&upload, workspace.join("report.pdf")).unwrap();
        std::os::unix::fs::symlink(profile.join("refact-shell"), workspace.join("shell")).unwrap();
        let plain = workspace.join("plain.txt");
        std::fs::write(&plain, "z").unwrap();
        let compiled = compiled(&PrivacyPolicy::default());

        for path in [
            workspace.join("innocent.txt"),
            workspace.join("report.pdf"),
            workspace.join("shell/downloads/rt-1/dl_1"),
        ] {
            assert_denied(&compiled, &path.to_string_lossy());
        }
        assert_allowed(&compiled, &plain.to_string_lossy());
    }

    fn profile(cache: &Path) -> PathBuf {
        cache.join("project_browser_profiles").join("p1")
    }

    #[test]
    fn the_default_deny_patterns_cover_user_file_locations() {
        let cache = Path::new("/home/dev/.cache/refact");
        let profile = profile(cache);
        for private in [
            profile.join("artifacts/rt-1/uploads/up_1/0/a.bin"),
            profile.join("refact-shell/downloads/rt-1/dl_1"),
            profile.join("refact-shell/incoming/rt-1/guid"),
        ] {
            assert!(is_private_path(&private), "{}", private.display());
        }
        for other in [
            profile.join("artifacts/rt-1/screenshots/a.png"),
            profile.join("downloads/rt-1/guid"),
            Path::new("/work/proj/uploads/a.bin").to_path_buf(),
        ] {
            assert!(!is_private_path(&other), "{}", other.display());
        }
    }
}
