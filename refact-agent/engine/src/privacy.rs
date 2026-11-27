use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use serde_yaml::{Mapping, Value};
use tokio::io::AsyncWriteExt;
use tokio::time::Duration;
use tracing::error;
use uuid::Uuid;

use crate::files_correction::{canonical_path, get_project_dirs};
use crate::global_context::GlobalContext;

pub mod classification_cache;
pub mod destinations;
pub(crate) mod filename_filter;
pub mod heuristic;
pub mod records;

pub use refact_core::privacy_types::{FilePrivacyLevel, FilePrivacySettings, PrivacySettings};
pub use refact_privacy::{PolicyLoad, PrivacyPolicy};

const PRIVACY_TOO_OLD: Duration = Duration::from_secs(3);

#[derive(Default)]
pub struct PrivacyMatchCounts {
    pub counts: std::collections::BTreeMap<String, usize>,
    pub fingerprint: u64,
    pub computed_at: Option<std::time::Instant>,
    pub computing: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrivacyObservationRuntimeState {
    pub runtime_available: bool,
    pub last_error: Option<String>,
}

pub fn record_observation_status(gcx: &GlobalContext, status: &refact_exec::ObservationStatus) {
    let state = match status {
        refact_exec::ObservationStatus::Unavailable(reason) => PrivacyObservationRuntimeState {
            runtime_available: false,
            last_error: Some(reason.clone()),
        },
        refact_exec::ObservationStatus::Observed(_)
        | refact_exec::ObservationStatus::Pending(_)
        | refact_exec::ObservationStatus::Incomplete(_) => PrivacyObservationRuntimeState {
            runtime_available: true,
            last_error: None,
        },
    };
    {
        let mut current = gcx.privacy_observation_runtime.write().unwrap();
        if *current == state {
            return;
        }
        *current = state;
    }
    crate::event_bus::metadata::changed(gcx);
}

pub async fn warn_observation_degraded_once(gcx: Arc<GlobalContext>, reason: &str) {
    crate::buddy::observers::privacy_degraded::warn_once(gcx, reason).await;
}

fn legacy_settings(policy: &PrivacyPolicy, loaded_ts: u64) -> PrivacySettings {
    let mut blocked = policy.blocked.clone();
    let mut only_send_to_servers_i_control = Vec::new();
    for zone in &policy.zones {
        if zone.send_to.is_empty() {
            blocked.extend(zone.patterns.iter().cloned());
        } else if zone.send_to.as_slice() != ["*"] {
            only_send_to_servers_i_control.extend(zone.patterns.iter().cloned());
        }
    }
    PrivacySettings {
        privacy_rules: FilePrivacySettings {
            blocked,
            only_send_to_servers_I_control: only_send_to_servers_i_control,
        },
        loaded_ts,
    }
}

fn project_privacy_paths(project_dirs: Vec<PathBuf>) -> Vec<PathBuf> {
    project_dirs
        .into_iter()
        .map(|project_dir| project_dir.join(".refact").join("privacy.yaml"))
        .collect()
}

fn global_privacy_path(gcx: &GlobalContext) -> PathBuf {
    if gcx.cmdline.privacy_yaml.is_empty() {
        gcx.config_dir.join("privacy.yaml")
    } else {
        canonical_path(gcx.cmdline.privacy_yaml.clone())
    }
}
pub async fn global_only_policy(gcx: Arc<GlobalContext>) -> Option<refact_privacy::PrivacyPolicy> {
    let path = global_privacy_path(&gcx);
    let content = tokio::fs::read_to_string(&path).await.ok()?;
    refact_privacy::parse_policy_yaml(&content).ok()
}

pub async fn load_privacy_if_needed(gcx: Arc<GlobalContext>) -> Arc<PrivacySettings> {
    reload_privacy(gcx, false).await
}

pub(crate) async fn reload_privacy(gcx: Arc<GlobalContext>, force: bool) -> Arc<PrivacySettings> {
    let current_time = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let previous = gcx.privacy_settings.read().unwrap().clone();
    if !force && previous.loaded_ts + PRIVACY_TOO_OLD.as_secs() > current_time {
        return previous;
    }
    let _policy_io = gcx.privacy_policy_io.lock().await;
    #[cfg(test)]
    crate::python_tool::workspace::pause_point(&gcx.config_dir, "privacy_reload_locked").await;
    let (config_dir, privacy_yaml, previous_load) = {
        let previous_settings = gcx.privacy_settings.read().unwrap().clone();
        let should_reload = previous_settings.loaded_ts + PRIVACY_TOO_OLD.as_secs() <= current_time;
        if !force && !should_reload {
            return previous_settings;
        }
        (
            gcx.config_dir.clone(),
            gcx.cmdline.privacy_yaml.clone(),
            gcx.privacy_policy_load.read().unwrap().clone(),
        )
    };

    let global_path = if privacy_yaml.is_empty() {
        config_dir.join("privacy.yaml")
    } else {
        canonical_path(privacy_yaml)
    };
    let project_paths = project_privacy_paths(get_project_dirs(gcx.clone()).await);
    let loaded =
        refact_privacy::load_policy(&global_path, &project_paths, Some(&previous_load)).await;

    if let Some(error_message) = &loaded.error {
        error!("{error_message}");
    }
    install_policy_load(&gcx, loaded, current_time)
}

fn install_policy_load(
    gcx: &GlobalContext,
    mut loaded: PolicyLoad,
    current_time: u64,
) -> Arc<PrivacySettings> {
    let mut current = gcx.privacy_policy_load.write().unwrap();
    if current.error != loaded.error || (loaded.error.is_none() && current.policy != loaded.policy)
    {
        for run in gcx.python_write_revocations.lock().unwrap().drain(..) {
            if let Some(run) = run.upgrade() {
                if let Err(error) = run.revoke() {
                    run.request_worker_termination();
                    tracing::error!(%error, "Could not deliver Python write privacy revocation");
                }
            }
        }
    }
    if loaded.error.is_some() {
        loaded.policy = current.policy.clone();
        *current = loaded;
        return gcx.privacy_settings.read().unwrap().clone();
    }
    let policy_changed = current.policy != loaded.policy;
    let recovered = current.error.is_some();
    if !policy_changed {
        loaded.policy = current.policy.clone();
    }
    let new_privacy_settings = Arc::new(legacy_settings(&loaded.policy, current_time));
    *current = loaded;
    *gcx.privacy_settings.write().unwrap() = new_privacy_settings.clone();
    drop(current);
    if policy_changed {
        gcx.tool_catalog_generations.advance_privacy();
    }
    if policy_changed || recovered {
        classification_cache::request_warm(gcx);
    }
    new_privacy_settings
}

type WriteRevocation = refact_python_kernel::write_revocation::WriteRevocation;

pub(crate) async fn watch_python_write_privacy(
    gcx: &Arc<GlobalContext>,
) -> Result<tokio_util::task::AbortOnDropHandle<()>, String> {
    let mut paths = project_privacy_paths(get_project_dirs(gcx.clone()).await);
    paths.push(global_privacy_path(gcx));
    let (mut watcher, changed) = tokio::task::spawn_blocking(move || {
        use notify::{Event, EventKind, RecursiveMode, Watcher};
        let mut sources: Vec<_> = paths.into_iter().flat_map(|path| {
            let canonical = canonical_path(path.to_string_lossy().into_owned());
            [path, canonical]
        }).collect();
        sources.sort_unstable();
        sources.dedup();
        let watched_paths = sources.clone();
        let changed = Arc::new(tokio::sync::Notify::new());
        let wake = changed.clone();
        let mut watcher = notify::recommended_watcher(move |event: notify::Result<Event>| {
            if event.map_or(true, |event| {
                event.need_rescan() || (!matches!(event.kind, EventKind::Access(_))
                    && event.paths.iter().any(|path| {
                        watched_paths.iter().any(|source| source.starts_with(path))
                    }))
            }) {
                wake.notify_one();
            }
        }).map_err(|error| error.to_string())?;
        let mut dirs: Vec<_> = sources.iter().flat_map(|path| {
            path.ancestors().skip(1).filter(|parent| parent.is_dir()).take(2)
        }).collect();
        dirs.sort_unstable();
        dirs.dedup();
        for dir in dirs {
            watcher.watch(dir, RecursiveMode::NonRecursive).map_err(|error| error.to_string())?;
        }
        Ok::<_, String>(((watcher, sources), changed))
    }).await.map_err(|error| error.to_string())??;
    reload_privacy(gcx.clone(), true).await;
    let gcx = gcx.clone();
    Ok(tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = gcx.shutdown.cancelled() => break,
                _ = changed.notified() => {
                    use notify::{RecursiveMode, Watcher};
                    for source in &watcher.1 {
                        if let Some(dir) = source.parent().filter(|dir| dir.is_dir()) {
                            if let Err(error) = watcher.0.watch(dir, RecursiveMode::NonRecursive) {
                                tracing::warn!(%error, "Could not reattach the Python privacy watcher");
                            }
                        }
                    }
                    reload_privacy(gcx.clone(), true).await;
                }
            }
        }
    })))
}

#[cfg(test)]
tokio::task_local! { pub(crate) static PYTHON_REVOCATION_MARKER_FACTORY: fn(&Path) -> std::io::Result<WriteRevocation>; }

pub(crate) fn python_write_privacy(
    gcx: &GlobalContext,
    run_dir: &Path,
    worker_kill: Option<tokio::sync::mpsc::UnboundedSender<()>>,
) -> (Option<PrivacyPolicy>, Option<Arc<WriteRevocation>>) {
    let create_marker = WriteRevocation::new;
    #[cfg(test)]
    let create_marker = PYTHON_REVOCATION_MARKER_FACTORY
        .try_with(|factory| *factory)
        .unwrap_or(create_marker);
    let marker = create_marker(run_dir);
    let installed = gcx.privacy_policy_load.read().unwrap();
    if installed.error.is_some() {
        return (None, None);
    }
    let settings = gcx.privacy_settings.read().unwrap().clone();
    let policy = Some(refact_privacy::legacy_path_policy(&settings));
    let capability = match marker {
        Ok(capability) => Arc::new(capability.with_worker_kill(worker_kill)),
        Err(error) => {
            tracing::warn!(%error, "Could not prepare Python direct-write privacy revocation");
            return (policy, None);
        }
    };
    let mut runs = gcx.python_write_revocations.lock().unwrap();
    runs.retain(|run| run.strong_count() != 0);
    runs.push(Arc::downgrade(&capability));
    (policy, Some(capability))
}

pub async fn save_privacy_policy(
    gcx: Arc<GlobalContext>,
    policy: PrivacyPolicy,
) -> Result<(), String> {
    policy
        .compile()
        .map_err(|error| format!("invalid privacy policy: {error}"))?;
    let _policy_io = gcx.privacy_policy_io.lock().await;
    let path = global_privacy_path(&gcx);
    let mut document = match tokio::fs::read_to_string(&path).await {
        Ok(content) => match serde_yaml::from_str::<Value>(&content) {
            Ok(Value::Mapping(document)) => document,
            Ok(_) | Err(_) => {
                backup_corrupt_privacy_file(&path, &content).await?;
                Mapping::new()
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Mapping::new(),
        Err(error) => return Err(format!("failed to read {}: {error}", path.display())),
    };
    document.insert(
        Value::String("privacy_rules".to_string()),
        serde_yaml::to_value(&policy)
            .map_err(|error| format!("failed to serialize privacy policy: {error}"))?,
    );
    let content = serde_yaml::to_string(&Value::Mapping(document))
        .map_err(|error| format!("failed to serialize {}: {error}", path.display()))?;
    write_privacy_file(&path, &content).await?;

    let previous_load = gcx.privacy_policy_load.read().unwrap().clone();
    let project_paths = project_privacy_paths(get_project_dirs(gcx.clone()).await);
    let loaded = refact_privacy::load_policy(&path, &project_paths, Some(&previous_load)).await;
    if loaded.error.is_some() {
        install_policy_load(&gcx, loaded, 0);
        crate::event_bus::metadata::changed(&gcx);
        return Ok(());
    }
    let current_time = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(|error| format!("system clock error: {error}"))?
        .as_secs();
    install_policy_load(&gcx, loaded, current_time);
    crate::event_bus::metadata::changed(&gcx);
    Ok(())
}

async fn backup_corrupt_privacy_file(path: &Path, content: &str) -> Result<PathBuf, String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", path.display()))?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("privacy.yaml");
    let timestamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(|error| format!("system clock error: {error}"))?
        .as_millis();
    let backup = parent.join(format!(
        "{file_name}.corrupt-{timestamp}-{}",
        Uuid::new_v4()
    ));
    write_privacy_file(&backup, content).await?;
    Ok(backup)
}

async fn write_privacy_file(path: &Path, content: &str) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", path.display()))?;
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|error| format!("failed to create {}: {error}", parent.display()))?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("privacy.yaml");
    let temporary = parent.join(format!(".{file_name}.{}.tmp", Uuid::new_v4()));
    let result = async {
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .await
            .map_err(|error| format!("failed to create {}: {error}", temporary.display()))?;
        file.write_all(content.as_bytes())
            .await
            .map_err(|error| format!("failed to write {}: {error}", temporary.display()))?;
        file.sync_all()
            .await
            .map_err(|error| format!("failed to sync {}: {error}", temporary.display()))?;
        drop(file);
        #[cfg(target_os = "windows")]
        if path.exists() {
            tokio::fs::remove_file(path)
                .await
                .map_err(|error| format!("failed to replace {}: {error}", path.display()))?;
        }
        tokio::fs::rename(&temporary, path)
            .await
            .map_err(|error| format!("failed to replace {}: {error}", path.display()))
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&temporary).await;
    }
    result
}

#[cfg(test)]
thread_local! {
    pub(crate) static LEGACY_PRIVACY_COMPILE_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) struct LegacyPrivacyMatcher {
    policy: Result<refact_privacy::CompiledPolicy, String>,
    read_credentials_path: Option<PathBuf>,
    user_read_rules_disabled: bool,
}

const READ_BLOCKED: &str = "privacy level Blocked";

fn check_builtin_read_path(credentials_path: &Path, path: &Path) -> Result<(), String> {
    use crate::files_correction::canonicalize_normalized_path;

    if path == credentials_path
        || canonicalize_normalized_path(path.to_path_buf())
            == canonicalize_normalized_path(credentials_path.to_path_buf())
        || refact_privacy::builtin::is_private_path(path)
    {
        return Err(READ_BLOCKED.into());
    }
    Ok(())
}

pub(crate) fn check_builtin_read_privacy(gcx: &GlobalContext, path: &Path) -> Result<(), String> {
    check_builtin_read_path(&gcx.config_dir.join("secrets.yaml"), path)
}

impl LegacyPrivacyMatcher {
    pub(crate) fn new(privacy_settings: &PrivacySettings) -> Self {
        #[cfg(test)]
        LEGACY_PRIVACY_COMPILE_COUNT.with(|count| count.set(count.get() + 1));
        Self {
            policy: refact_privacy::legacy_path_policy(privacy_settings)
                .compile()
                .map_err(|error| error.to_string()),
            read_credentials_path: None,
            user_read_rules_disabled: false,
        }
    }

    pub(crate) fn for_read_context(
        privacy_settings: &PrivacySettings,
        config_dir: &Path,
        user_read_rules_disabled: bool,
    ) -> Self {
        let mut matcher = Self::new(privacy_settings);
        matcher.read_credentials_path = Some(config_dir.join("secrets.yaml"));
        matcher.user_read_rules_disabled = user_read_rules_disabled;
        matcher
    }

    pub(crate) fn same_read_configuration(&self, other: &Self) -> bool {
        self.user_read_rules_disabled == other.user_read_rules_disabled
            && self.read_credentials_path == other.read_credentials_path
    }

    pub(crate) fn check_read_builtins(&self, path: &Path) -> Result<(), String> {
        if let Some(credentials_path) = &self.read_credentials_path {
            check_builtin_read_path(credentials_path, path)?;
        }
        Ok(())
    }

    fn level(&self, path: &Path) -> FilePrivacyLevel {
        match &self.policy {
            Ok(policy) => refact_privacy::file_privacy_level_with_policy(policy, path),
            Err(_) => FilePrivacyLevel::Blocked,
        }
    }

    pub(crate) fn check(
        &self,
        path: &Path,
        min_allowed_privacy_level: &FilePrivacyLevel,
    ) -> Result<(), String> {
        self.check_read_builtins(path)?;
        let file_privacy_level = self.level(path);
        if file_privacy_level < *min_allowed_privacy_level {
            return Err(format!("privacy level {:?}", file_privacy_level));
        }
        Ok(())
    }

    pub(crate) fn check_for_read(
        &self,
        path: &Path,
        minimum: FilePrivacyLevel,
    ) -> Result<(), String> {
        if self.user_read_rules_disabled {
            return self.check_read_builtins(path);
        }
        self.check(path, &minimum)
    }

    pub(crate) fn check_for_read_preparation(&self, path: &Path) -> Result<(), String> {
        self.check_for_read(path, FilePrivacyLevel::OnlySendToServersIControl)
    }
}

pub fn get_file_privacy_level(
    privacy_settings: Arc<PrivacySettings>,
    path: &Path,
) -> FilePrivacyLevel {
    LegacyPrivacyMatcher::new(&privacy_settings).level(path)
}

pub fn check_file_privacy(
    privacy_settings: Arc<PrivacySettings>,
    path: &Path,
    min_allowed_privacy_level: &FilePrivacyLevel,
) -> Result<(), String> {
    LegacyPrivacyMatcher::new(&privacy_settings).check(path, min_allowed_privacy_level)
}

pub(crate) fn check_file_privacy_for_read_preparation(
    privacy_settings: Arc<PrivacySettings>,
    path: &Path,
) -> Result<(), String> {
    LegacyPrivacyMatcher::new(&privacy_settings).check_for_read_preparation(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{path::PathBuf, sync::Arc};

    #[tokio::test]
    async fn policy_install_requests_worker_termination_before_returning() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let dir = tempfile::tempdir().unwrap();
        let (kill, mut requests) = tokio::sync::mpsc::unbounded_channel();
        let (_, run) = PYTHON_REVOCATION_MARKER_FACTORY
            .scope(WriteRevocation::new_read_only_for_test, async {
                python_write_privacy(&gcx, dir.path(), Some(kill))
            })
            .await;
        let run = run.unwrap();
        assert!(run.begin_feed());
        install_policy_load(
            &gcx,
            PolicyLoad {
                policy: Arc::new(PrivacyPolicy {
                    blocked: vec!["private.txt".into()],
                    ..Default::default()
                }),
                ..Default::default()
            },
            10,
        );
        assert!(run.delivery_failed());
        assert_eq!(requests.try_recv(), Ok(()));
    }

    #[tokio::test]
    async fn equal_refresh_and_save_preserve_installed_policy_identity() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        save_privacy_policy(gcx.clone(), PrivacyPolicy::default())
            .await
            .unwrap();
        let installed = gcx.privacy_policy_load.read().unwrap().policy.clone();
        let generation = gcx
            .tool_catalog_generations
            .privacy
            .load(std::sync::atomic::Ordering::SeqCst);
        *gcx.privacy_settings.write().unwrap() = Arc::new(legacy_settings(&installed, 0));
        load_privacy_if_needed(gcx.clone()).await;
        assert!(Arc::ptr_eq(
            &installed,
            &gcx.privacy_policy_load.read().unwrap().policy
        ));
        save_privacy_policy(gcx.clone(), installed.as_ref().clone())
            .await
            .unwrap();
        assert!(Arc::ptr_eq(
            &installed,
            &gcx.privacy_policy_load.read().unwrap().policy
        ));
        assert_eq!(
            gcx.tool_catalog_generations
                .privacy
                .load(std::sync::atomic::Ordering::SeqCst),
            generation
        );
    }

    #[tokio::test]
    async fn policy_install_compares_current_state_and_preserves_failed_load_diagnostics() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let first = gcx.privacy_policy_load.read().unwrap().clone();
        let generation = gcx
            .tool_catalog_generations
            .privacy
            .load(std::sync::atomic::Ordering::SeqCst);
        let changed = PolicyLoad {
            policy: Arc::new(PrivacyPolicy {
                blocked: vec!["private.txt".into()],
                ..Default::default()
            }),
            error: None,
            source_paths: vec!["current.yaml".into()],
        };
        install_policy_load(&gcx, changed.clone(), 10);
        let same_content = PolicyLoad {
            policy: Arc::new(changed.policy.as_ref().clone()),
            source_paths: vec!["refreshed.yaml".into()],
            ..changed.clone()
        };
        let settings = install_policy_load(&gcx, same_content, 11);
        {
            let current = gcx.privacy_policy_load.read().unwrap();
            assert!(Arc::ptr_eq(&changed.policy, &current.policy));
            assert_eq!(current.source_paths, vec![PathBuf::from("refreshed.yaml")]);
        }
        let failed = PolicyLoad {
            error: Some("failed to read stale.yaml".into()),
            source_paths: vec!["stale.yaml".into()],
            ..first.clone()
        };
        assert!(Arc::ptr_eq(
            &settings,
            &install_policy_load(&gcx, failed, 12)
        ));
        {
            let current = gcx.privacy_policy_load.read().unwrap();
            assert!(Arc::ptr_eq(&changed.policy, &current.policy));
            assert_eq!(current.error.as_deref(), Some("failed to read stale.yaml"));
            assert_eq!(current.source_paths, vec![PathBuf::from("stale.yaml")]);
        }
        install_policy_load(
            &gcx,
            PolicyLoad {
                policy: Arc::new(first.policy.as_ref().clone()),
                ..first.clone()
            },
            13,
        );
        let returned = gcx.privacy_policy_load.read().unwrap();
        assert_eq!(returned.policy, first.policy);
        assert!(!Arc::ptr_eq(&returned.policy, &first.policy));
        assert!(!Arc::ptr_eq(&returned.policy, &changed.policy));
        assert!(returned.error.is_none());
        assert_eq!(returned.source_paths, first.source_paths);
        assert_eq!(
            gcx.tool_catalog_generations
                .privacy
                .load(std::sync::atomic::Ordering::SeqCst),
            generation + 2
        );
    }

    #[test]
    fn test_privacy_patterns() {
        // Arrange
        let privacy_settings = Arc::new(PrivacySettings {
            privacy_rules: FilePrivacySettings {
                only_send_to_servers_I_control: vec![
                    "*.pem".to_string(),
                    "*/semi_private_dir/*.md".to_string(),
                ],
                blocked: vec![
                    "*.pem".to_string(),
                    "*/secret_dir/*".to_string(),
                    "secret_passwords.txt".to_string(),
                ],
            },
            loaded_ts: 0,
        });

        let current_dir = std::env::current_dir().unwrap();

        let cases: Vec<(PathBuf, FilePrivacyLevel)> = vec![
            (current_dir.join("secret.pem"), FilePrivacyLevel::Blocked), // matches both
            (
                current_dir.join("somedir/secret.pem"),
                FilePrivacyLevel::Blocked,
            ), // matches both
            (
                current_dir.join("secret.pub"),
                FilePrivacyLevel::AllowToSendAnywhere,
            ),
            (
                current_dir.join("secret_passwords.txt"),
                FilePrivacyLevel::Blocked,
            ),
            (
                current_dir.join("3/2/1/secret_passwords.txt"),
                FilePrivacyLevel::Blocked,
            ),
            (
                current_dir.join("secret_passwords.jpeg"),
                FilePrivacyLevel::AllowToSendAnywhere,
            ),
            (
                current_dir.join("secret_dir/anything.jpg"),
                FilePrivacyLevel::Blocked,
            ),
            (
                current_dir.join("semi_private_dir/wow1.md"),
                FilePrivacyLevel::OnlySendToServersIControl,
            ),
            (
                current_dir.join("semi_private_dir/wow1.jpeg"),
                FilePrivacyLevel::AllowToSendAnywhere,
            ),
            (
                current_dir.join("1/2/3/semi_private_dir/wow1.md"),
                FilePrivacyLevel::OnlySendToServersIControl,
            ),
            (
                current_dir.join("1/2/3/semi_private_dir/4/5/6/wow1.md"),
                FilePrivacyLevel::OnlySendToServersIControl,
            ),
            (
                current_dir.join("wow1.md"),
                FilePrivacyLevel::AllowToSendAnywhere,
            ),
        ];

        for (path, expected_privacy_level) in cases {
            let actual_privacy_level = get_file_privacy_level(privacy_settings.clone(), &path);
            assert_eq!(
                actual_privacy_level,
                expected_privacy_level,
                "Testing get_file_privacy_level with path {} and expected privacy level {:?}, got {:?}",
                path.display(),
                expected_privacy_level,
                actual_privacy_level,
            );
        }
    }

    #[test]
    fn test_privacy_minimum() {
        let privacy_settings = Arc::new(PrivacySettings {
            privacy_rules: FilePrivacySettings {
                only_send_to_servers_I_control: vec![
                    "*.cat.txt".to_string(),
                    "*.md".to_string(),
                    "*/.venv/*".to_string(),
                    "**/tests_dir/**/*".to_string(),
                ],
                blocked: vec!["*/make.png".to_string(), "*.txt".to_string()],
            },
            loaded_ts: 0,
        });

        let current_dir = std::env::current_dir().unwrap();

        let cases: Vec<(PathBuf, FilePrivacyLevel, bool)> = vec![
            (
                current_dir.join("test.zip"),
                FilePrivacyLevel::AllowToSendAnywhere,
                true,
            ),
            (
                current_dir.join("test.md"),
                FilePrivacyLevel::AllowToSendAnywhere,
                false,
            ),
            (
                current_dir.join("test.md"),
                FilePrivacyLevel::OnlySendToServersIControl,
                true,
            ),
            (
                current_dir.join("test.cat.txt"),
                FilePrivacyLevel::OnlySendToServersIControl,
                false,
            ),
        ];

        for (path, expected_privacy_level, expected_result) in &cases {
            let result = check_file_privacy(privacy_settings.clone(), path, expected_privacy_level);
            if *expected_result {
                assert!(
                    result.is_ok(),
                    "Testing check_file_privacy with path {} and expected privacy level {:?}, got {:?} and it should have been ok",
                    path.display(),
                    expected_privacy_level,
                    result.unwrap_err(),
                );
            } else {
                assert!(
                    result.is_err(),
                    "Testing check_file_privacy with path {} and expected privacy level {:?}, got {:?} and it should have been err",
                    path.display(),
                    expected_privacy_level,
                    result.unwrap(),
                );
            }
        }
    }

    #[test]
    fn read_preparation_allows_controlled_but_legacy_check_stays_all_or_nothing() {
        let privacy_settings = Arc::new(PrivacySettings {
            privacy_rules: FilePrivacySettings {
                only_send_to_servers_I_control: vec!["*.controlled".to_string()],
                blocked: vec!["*.blocked".to_string()],
            },
            loaded_ts: 0,
        });
        let controlled = PathBuf::from("context.controlled");
        let blocked = PathBuf::from("context.blocked");

        assert!(
            check_file_privacy_for_read_preparation(privacy_settings.clone(), &controlled,).is_ok()
        );
        assert!(
            check_file_privacy_for_read_preparation(privacy_settings.clone(), &blocked,).is_err()
        );

        assert!(check_file_privacy(
            privacy_settings.clone(),
            &controlled,
            &FilePrivacyLevel::AllowToSendAnywhere,
        )
        .is_err());
        assert!(check_file_privacy(
            privacy_settings,
            &controlled,
            &FilePrivacyLevel::OnlySendToServersIControl,
        )
        .is_ok());
    }
}
