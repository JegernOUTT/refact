use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use crate::matching::CompiledPolicy;
use crate::policy::PrivacyPolicy;

pub(crate) const PROFILES_DIR: &str = "project_browser_profiles";
const PROBE_TTL: Duration = Duration::from_secs(1);
const LIST_LIMIT: usize = 4096;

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

pub fn user_files_present(cache_dir: &Path) -> bool {
    global_probe().present(cache_dir, PROBE_TTL)
}

pub fn user_files_changed() {
    global_probe().changed();
}

#[derive(Default)]
struct UserFileProbe {
    generation: AtomicU64,
    answers: Mutex<HashMap<PathBuf, (Instant, u64, bool)>>,
}

fn global_probe() -> &'static UserFileProbe {
    static PROBE: OnceLock<UserFileProbe> = OnceLock::new();
    PROBE.get_or_init(UserFileProbe::default)
}

impl UserFileProbe {
    fn answers(&self) -> MutexGuard<'_, HashMap<PathBuf, (Instant, u64, bool)>> {
        self.answers
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn changed(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    fn present(&self, cache_dir: &Path, ttl: Duration) -> bool {
        let generation = self.generation.load(Ordering::Acquire);
        let now = Instant::now();
        if let Some((checked, seen, present)) = self.answers().get(cache_dir).copied() {
            if seen == generation && now.duration_since(checked) < ttl {
                return present;
            }
        }
        let present = scan(cache_dir, LIST_LIMIT);
        self.answers()
            .insert(cache_dir.to_path_buf(), (now, generation, present));
        present
    }
}

enum Listing {
    Absent,
    Unknown,
    Entries(Vec<PathBuf>),
}

fn list(dir: &Path, limit: usize) -> Listing {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Listing::Absent
        }
        Err(_) => return Listing::Unknown,
    };
    let mut paths = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) if paths.len() < limit => paths.push(entry.path()),
            _ => return Listing::Unknown,
        }
    }
    Listing::Entries(paths)
}

fn is_directory(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir())
}

fn is_marker_or_meta(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with('.') || name.ends_with(".json"))
}

fn is_never_ignored(_: &Path) -> bool {
    false
}

fn holds_entry(dir: &Path, ignored: fn(&Path) -> bool, limit: usize) -> bool {
    match list(dir, limit) {
        Listing::Absent => false,
        Listing::Unknown => true,
        Listing::Entries(entries) => entries.iter().any(|entry| !ignored(entry)),
    }
}

fn holds_entry_below(dir: &Path, ignored: fn(&Path) -> bool, limit: usize) -> bool {
    match list(dir, limit) {
        Listing::Absent => false,
        Listing::Unknown => true,
        Listing::Entries(children) => children.iter().any(|child| {
            if is_directory(child) {
                holds_entry(child, ignored, limit)
            } else {
                !ignored(child)
            }
        }),
    }
}

fn holds_uploads(artifacts: &Path, limit: usize) -> bool {
    match list(artifacts, limit) {
        Listing::Absent => false,
        Listing::Unknown => true,
        Listing::Entries(runtimes) => runtimes
            .iter()
            .any(|runtime| holds_entry(&runtime.join("uploads"), is_never_ignored, limit)),
    }
}

fn profile_holds_user_files(profile: &Path, limit: usize) -> bool {
    let shell = profile.join("refact-shell");
    holds_entry_below(&shell.join("downloads"), is_marker_or_meta, limit)
        || holds_entry_below(&shell.join("incoming"), is_never_ignored, limit)
        || holds_uploads(&profile.join("artifacts"), limit)
}

fn scan(cache_dir: &Path, limit: usize) -> bool {
    match list(&cache_dir.join(PROFILES_DIR), limit) {
        Listing::Absent => false,
        Listing::Unknown => true,
        Listing::Entries(profiles) => profiles
            .iter()
            .any(|profile| profile_holds_user_files(profile, limit)),
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use refact_core::privacy_types::FilePrivacyLevel;

    use super::{is_private_path, scan, user_files_changed, user_files_present, UserFileProbe};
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

    fn touch(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "x").unwrap();
    }

    fn fresh(cache: &Path) -> bool {
        UserFileProbe::default().present(cache, Duration::ZERO)
    }

    #[test]
    fn the_default_deny_patterns_cover_exactly_the_probed_locations() {
        let cache = Path::new("/home/dev/.cache/refact");
        let profile = profile(cache);
        for probed in [
            profile.join("artifacts/rt-1/uploads/up_1/0/a.bin"),
            profile.join("refact-shell/downloads/rt-1/dl_1"),
            profile.join("refact-shell/incoming/rt-1/guid"),
        ] {
            assert!(is_private_path(&probed), "{}", probed.display());
        }
        for other in [
            profile.join("artifacts/rt-1/screenshots/a.png"),
            profile.join("downloads/rt-1/guid"),
            Path::new("/work/proj/uploads/a.bin").to_path_buf(),
        ] {
            assert!(!is_private_path(&other), "{}", other.display());
        }
    }

    #[test]
    fn without_browser_profiles_no_user_files_are_present() {
        let cache = tempfile::tempdir().unwrap();
        assert!(!fresh(cache.path()));
        std::fs::create_dir_all(profile(cache.path())).unwrap();
        assert!(!fresh(cache.path()));
    }

    #[test]
    fn a_staged_upload_turns_the_probe_on_until_it_is_removed() {
        let cache = tempfile::tempdir().unwrap();
        let uploads = profile(cache.path()).join("artifacts/rt-1/uploads");
        std::fs::create_dir_all(&uploads).unwrap();
        assert!(!fresh(cache.path()));

        touch(&uploads.join("up_1/0/report.pdf"));
        assert!(fresh(cache.path()));

        std::fs::remove_dir_all(uploads.join("up_1")).unwrap();
        assert!(!fresh(cache.path()));
    }

    #[test]
    fn retained_downloads_count_but_markers_and_metas_do_not() {
        let cache = tempfile::tempdir().unwrap();
        let runtime = profile(cache.path()).join("refact-shell/downloads/rt-1");
        touch(&runtime.join(".stopped"));
        touch(&runtime.join("dl_1.json"));
        assert!(!fresh(cache.path()));

        touch(&runtime.join("dl_1"));
        assert!(fresh(cache.path()));

        std::fs::remove_file(runtime.join("dl_1")).unwrap();
        assert!(!fresh(cache.path()));
    }

    #[test]
    fn in_progress_downloads_count_whatever_they_are_called() {
        for name in [".com.google.Chrome.x1y2", "guid.crdownload", "guid"] {
            let cache = tempfile::tempdir().unwrap();
            touch(
                &profile(cache.path())
                    .join("refact-shell/incoming/rt-1")
                    .join(name),
            );
            assert!(fresh(cache.path()), "{name}");
        }
    }

    #[test]
    fn history_agent_files_and_foreign_profiles_do_not_count() {
        let cache = tempfile::tempdir().unwrap();
        let profile = profile(cache.path());
        touch(&profile.join("refact-shell/history.sqlite"));
        touch(&profile.join("artifacts/rt-1/screenshots/home.png"));
        touch(&profile.join("downloads/rt-1/0a1b2c3d-0000-4000-8000-000000000000"));
        touch(&profile.join("Default/Preferences"));
        touch(
            &cache
                .path()
                .join("browser_profiles/chat-1/artifacts/rt-1/uploads/up_1/a"),
        );
        touch(
            &cache
                .path()
                .join("named_browser_profiles/work/refact-shell/downloads/rt-1/dl_1"),
        );
        assert!(!fresh(cache.path()));
    }

    #[test]
    fn answers_are_cached_until_the_change_hint() {
        let cache = tempfile::tempdir().unwrap();
        let probe = UserFileProbe::default();
        let hour = Duration::from_secs(3600);
        let upload = profile(cache.path()).join("artifacts/rt-1/uploads/up_1");
        assert!(!probe.present(cache.path(), hour));

        touch(&upload.join("0/a.bin"));
        assert!(!probe.present(cache.path(), hour));
        probe.changed();
        assert!(probe.present(cache.path(), hour));

        std::fs::remove_dir_all(&upload).unwrap();
        assert!(probe.present(cache.path(), hour));
        probe.changed();
        assert!(!probe.present(cache.path(), hour));
    }

    #[test]
    fn the_public_probe_follows_the_disk_after_the_change_hint() {
        let cache = tempfile::tempdir().unwrap();
        assert!(!user_files_present(cache.path()));

        touch(&profile(cache.path()).join("refact-shell/downloads/rt-1/dl_1"));
        user_files_changed();
        assert!(user_files_present(cache.path()));
    }

    #[test]
    fn a_listing_over_the_limit_fails_closed() {
        let cache = tempfile::tempdir().unwrap();
        for index in 0..3 {
            std::fs::create_dir_all(profile(cache.path()).join(format!("artifacts/rt-{index}")))
                .unwrap();
        }
        assert!(!scan(cache.path(), 8));
        assert!(scan(cache.path(), 2));
    }
}
