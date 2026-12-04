use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use serde_yaml::{Mapping, Value};
use tokio::io::AsyncWriteExt;
use tokio::time::Duration;
use tracing::error;
use uuid::Uuid;

use crate::files_correction::{canonical_path, get_project_dirs, project_dirs_for_unscoped_paths};
use crate::global_context::GlobalContext;

pub mod classification_cache;
pub mod destinations;
pub(crate) mod filename_filter;
pub mod records;

pub use refact_core::privacy_types::{FilePrivacyLevel, FilePrivacySettings, PrivacySettings};
pub use refact_privacy::{PolicyLoad, PrivacyPolicy};

const PRIVACY_TOO_OLD: Duration = Duration::from_secs(3);

#[cfg(test)]
tokio::task_local! {
    /// Runs after a policy change is committed and before its catalog generation advances.
    pub(crate) static POLICY_COMMITTED: Arc<dyn Fn() + Send + Sync>;
}

/// X2 interim; slice F carries this into its committed snapshot. The committed load's state for
/// lock-free readers: bit 0 is set while a load error stands, the higher bits count commits that
/// changed the policy or its error. It is published inside every commit's write section, so a
/// reader that never takes the policy lock still sees each committed denial and replacement.
#[derive(Default)]
pub(crate) struct PrivacyCommit(std::sync::atomic::AtomicU64);

impl PrivacyCommit {
    /// The committed state, or `None` while a committed load error stands. Never waits.
    pub(crate) fn current(&self) -> Option<u64> {
        let state = self.0.load(std::sync::atomic::Ordering::SeqCst);
        (state & 1 == 0).then_some(state)
    }

    /// Only inside the write section that replaces `current` with `next`.
    fn publish(&self, current: &PolicyLoad, next: &PolicyLoad) {
        if current.policy == next.policy && current.error == next.error {
            return;
        }
        let error = u64::from(next.error.is_some());
        let advance = |state: u64| Some(((state >> 1).wrapping_add(1) << 1) | error);
        let ordering = std::sync::atomic::Ordering::SeqCst;
        let _ = self.0.fetch_update(ordering, ordering, advance);
    }
}

#[derive(Default)]
pub struct PrivacyMatchCounts {
    pub counts: std::collections::BTreeMap<String, usize>,
    pub fingerprint: u64,
    pub computed_at: Option<std::time::Instant>,
    pub computing: bool,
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
    if force {
        return reload_policy_for_projection(&gcx, current_time).await;
    }
    let previous = gcx.privacy_settings.read().unwrap().clone();
    if previous.loaded_ts + PRIVACY_TOO_OLD.as_secs() > current_time {
        return previous;
    }
    let mut policy_io = gcx.privacy_policy_io.lock().await;
    #[cfg(test)]
    crate::python_tool::workspace::pause_point(&gcx.config_dir, "privacy_reload_locked").await;
    let previous_settings = gcx.privacy_settings.read().unwrap().clone();
    if previous_settings.loaded_ts + PRIVACY_TOO_OLD.as_secs() > current_time {
        return previous_settings;
    }
    let previous_load = gcx.privacy_policy_load.read().unwrap().clone();
    *policy_io = policy_io.wrapping_add(1);
    let global_path = global_privacy_path(&gcx);
    let project_paths = project_privacy_paths(get_project_dirs(gcx.clone()).await);
    let loaded =
        refact_privacy::load_policy(&global_path, &project_paths, Some(&previous_load)).await;
    if let Some(error_message) = &loaded.error {
        error!("{error_message}");
    }
    install_policy_load(&gcx, loaded, current_time)
}

async fn reload_policy_for_projection(
    gcx: &GlobalContext,
    mut current_time: u64,
) -> Arc<PrivacySettings> {
    let scope = PolicyWorkspace::capture(gcx);
    let global_path = global_privacy_path(gcx);
    let project_paths = scope.project_paths(gcx);
    'load: loop {
        let (observation, previous_load) = {
            let transaction = tokio::select! {
                biased;
                _ = gcx.shutdown.cancelled() => break,
                guard = gcx.privacy_policy_io.lock() => guard,
            };
            (
                *transaction,
                gcx.privacy_policy_load.read().unwrap().clone(),
            )
        };
        let loaded = tokio::select! {
            biased;
            _ = gcx.shutdown.cancelled() => break,
            loaded = refact_privacy::load_policy(&global_path, &project_paths, Some(&previous_load)) => loaded,
        };
        #[cfg(test)]
        crate::python_tool::workspace::pause_point(&gcx.config_dir, "privacy_foreground_loaded")
            .await;

        loop {
            let result = {
                let mut transaction = tokio::select! {
                    biased;
                    _ = gcx.shutdown.cancelled() => break 'load,
                    guard = gcx.privacy_policy_io.lock() => guard,
                };
                if *transaction != observation {
                    // Publication order does not tell us which read observed newer bytes.
                    current_time = SystemTime::now()
                        .duration_since(SystemTime::UNIX_EPOCH)
                        .unwrap()
                        .as_secs();
                    continue 'load;
                }
                let result =
                    try_install_policy_load(gcx, loaded.clone(), current_time, Some(&scope));
                if result.is_ok() {
                    *transaction = transaction.wrapping_add(1);
                }
                result
            };
            match result {
                Ok(settings) => {
                    if let Some(error_message) = &loaded.error {
                        error!("{error_message}");
                    }
                    return settings;
                }
                Err(error) => {
                    let ready = tokio::select! {
                        biased;
                        _ = gcx.shutdown.cancelled() => false,
                        ready = scope.wait_for_publication(gcx, error) => ready,
                    };
                    if !ready {
                        break 'load;
                    }
                }
            }
        }
    }
    gcx.privacy_settings.read().unwrap().clone()
}

struct PolicyWorkspace {
    roots: Vec<PathBuf>,
    generation: u64,
    registry: refact_worktrees::service::RegistryRevision,
}

#[derive(Clone, Copy, Debug)]
enum PolicyScopeError {
    Changed,
    WorkspaceBusy,
    RegistryUnavailable,
}

impl PolicyWorkspace {
    fn capture(gcx: &GlobalContext) -> Self {
        let registry = refact_worktrees::service::registry_revision(&gcx.cache_dir);
        let roots = gcx.documents_state.workspace_folders.lock().unwrap();
        Self {
            roots: roots.clone(),
            generation: gcx.client_state.workspace_generation(),
            registry,
        }
    }

    fn commit<T>(
        &self,
        gcx: &GlobalContext,
        apply: impl FnOnce() -> T,
    ) -> Result<T, PolicyScopeError> {
        let roots =
            gcx.documents_state
                .workspace_folders
                .try_lock()
                .map_err(|error| match error {
                    std::sync::TryLockError::WouldBlock => PolicyScopeError::WorkspaceBusy,
                    std::sync::TryLockError::Poisoned(_) => PolicyScopeError::Changed,
                })?;
        if *roots != self.roots || gcx.client_state.workspace_generation() != self.generation {
            return Err(PolicyScopeError::Changed);
        }
        let _registry = self
            .registry
            .try_read_current()
            .ok_or(PolicyScopeError::RegistryUnavailable)?;
        Ok(apply())
    }

    async fn wait_for_publication(&self, gcx: &GlobalContext, error: PolicyScopeError) -> bool {
        match error {
            PolicyScopeError::Changed => false,
            PolicyScopeError::WorkspaceBusy => {
                let roots = gcx.documents_state.workspace_folders.clone();
                tokio::task::spawn_blocking(move || roots.lock().is_ok())
                    .await
                    .unwrap_or(false)
            }
            PolicyScopeError::RegistryUnavailable => self.registry.read_current().await.is_some(),
        }
    }

    fn project_paths(&self, gcx: &GlobalContext) -> Vec<PathBuf> {
        project_privacy_paths(project_dirs_for_unscoped_paths(&gcx.cache_dir, &self.roots))
    }
}

pub(crate) async fn refresh_policy_in_background(gcx: Arc<GlobalContext>) {
    let mut workspace = gcx.client_state.watch_indexing_workspace();
    let registry = refact_worktrees::service::registry_revision(&gcx.cache_dir);
    let mut registry_changes = registry.changes();
    let mut poll = tokio::time::interval(PRIVACY_TOO_OLD);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = gcx.shutdown.cancelled() => return,
            change = workspace.changed() => if change.is_err() { return },
            change = registry_changes.changed() => if change.is_err() { return },
            _ = poll.tick() => {},
        }
        tokio::select! {
            biased;
            _ = gcx.shutdown.cancelled() => return,
            _ = refresh_committed_policy(gcx.clone()) => {},
        }
    }
}

async fn refresh_committed_policy(gcx: Arc<GlobalContext>) {
    let (observation, previous) = {
        let Ok(policy_io) = gcx.privacy_policy_io.try_lock() else {
            return;
        };
        let Ok(previous) = gcx.privacy_policy_load.try_read() else {
            return;
        };
        (*policy_io, previous.clone())
    };
    let paths = tokio::task::spawn_blocking({
        let gcx = gcx.clone();
        move || {
            let scope = PolicyWorkspace::capture(&gcx);
            let global = global_privacy_path(&gcx);
            let projects = scope.project_paths(&gcx);
            (scope, global, projects)
        }
    })
    .await;
    let Ok((scope, global_path, project_paths)) = paths else {
        return;
    };
    let loaded = refact_privacy::load_policy(&global_path, &project_paths, Some(&previous)).await;
    #[cfg(test)]
    crate::python_tool::workspace::pause_point(&gcx.config_dir, "privacy_background_loaded").await;
    if previous.policy == loaded.policy
        && previous.error == loaded.error
        && previous.source_paths == loaded.source_paths
    {
        return;
    }
    let load_error = loaded.error.clone();
    let legacy = loaded.error.is_none().then(|| legacy_settings(&loaded.policy, 0));
    {
        let Ok(mut policy_io) = gcx.privacy_policy_io.try_lock() else {
            return;
        };
        if *policy_io != observation {
            return;
        }
        let Ok(mut current) = gcx.privacy_policy_load.try_write() else {
            return;
        };
        let Ok(Some((changed, load_changed))) = scope.commit(&gcx, || {
            let mut live = gcx.privacy_settings.try_write().ok()?;
            let settings = legacy.map(|mut settings| {
                settings.loaded_ts = live.loaded_ts;
                Arc::new(settings)
            });
            let load_changed = current.error != loaded.error || current.source_paths != loaded.source_paths;
            let changed = publish_policy_load(
                &gcx.privacy_commit,
                &mut current,
                &mut live,
                loaded,
                settings,
            );
            *policy_io = policy_io.wrapping_add(1);
            Some((changed, load_changed))
        }) else {
            return;
        };
        drop(current);
        if changed {
            gcx.tool_catalog_generations.advance_privacy();
        } else if load_changed {
            gcx.tool_catalog_generations.notify_result_authority_changed();
        }
    }
    if let Some(error_message) = load_error {
        error!("{error_message}");
    }
    // The settings projection reads committed state; it need not reload policy files.
    crate::event_bus::metadata::privacy_matches_changed(&gcx);
}

fn publish_policy_load(
    commit: &PrivacyCommit,
    current: &mut PolicyLoad,
    live: &mut Arc<PrivacySettings>,
    mut loaded: PolicyLoad,
    settings: Option<Arc<PrivacySettings>>,
) -> bool {
    let policy_changed = settings.is_some() && current.policy != loaded.policy;
    if !policy_changed {
        loaded.policy = current.policy.clone();
    }
    commit.publish(current, &loaded);
    *current = loaded;
    if let Some(settings) = settings {
        *live = settings;
    }
    policy_changed
}

fn install_policy_load(
    gcx: &GlobalContext,
    loaded: PolicyLoad,
    current_time: u64,
) -> Arc<PrivacySettings> {
    try_install_policy_load(gcx, loaded, current_time, None)
        .expect("unscoped policy installation always commits")
}

fn try_install_policy_load(
    gcx: &GlobalContext,
    loaded: PolicyLoad,
    current_time: u64,
    scope: Option<&PolicyWorkspace>,
) -> Result<Arc<PrivacySettings>, PolicyScopeError> {
    fn commit<T>(
        gcx: &GlobalContext,
        scope: Option<&PolicyWorkspace>,
        apply: impl FnOnce() -> T,
    ) -> Result<T, PolicyScopeError> {
        match scope {
            Some(scope) => scope.commit(gcx, apply),
            None => Ok(apply()),
        }
    }

    let settings = loaded
        .error
        .is_none()
        .then(|| Arc::new(legacy_settings(&loaded.policy, current_time)));
    if let Some(settings) = &settings {
        let current = gcx.privacy_policy_load.read().unwrap();
        if current.error.is_none()
            && current.source_paths == loaded.source_paths
            && current.policy == loaded.policy
        {
            let mut live = gcx.privacy_settings.write().unwrap();
            return commit(gcx, scope, || {
                *live = settings.clone();
                settings.clone()
            });
        }
    }
    let (settings, policy_changed, load_changed) = {
        let mut current = gcx.privacy_policy_load.write().unwrap();
        let mut live = gcx.privacy_settings.write().unwrap();
        commit(gcx, scope, || {
            let load_changed = current.error != loaded.error || current.source_paths != loaded.source_paths;
            let changed = publish_policy_load(
                &gcx.privacy_commit,
                &mut current,
                &mut live,
                loaded,
                settings,
            );
            (live.clone(), changed, load_changed)
        })?
    };
    if policy_changed {
        #[cfg(test)]
        let _ = POLICY_COMMITTED.try_with(|hook| hook());
        gcx.tool_catalog_generations.advance_privacy();
    } else if load_changed {
        gcx.tool_catalog_generations.notify_result_authority_changed();
    }
    Ok(settings)
}

pub async fn save_privacy_policy(
    gcx: Arc<GlobalContext>,
    policy: PrivacyPolicy,
) -> Result<(), String> {
    policy
        .compile()
        .map_err(|error| format!("invalid privacy policy: {error}"))?;
    let mut policy_io = gcx.privacy_policy_io.lock().await;
    *policy_io = policy_io.wrapping_add(1);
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

    async fn wait_for_blocked_rules(gcx: &GlobalContext, expected: &[&str]) {
        let mut changed = crate::event_bus::state_topics::PRIVACY_CHANGED.subscribe();
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                {
                    let installed = gcx.privacy_policy_load.read().unwrap();
                    if installed.error.is_none()
                        && installed.policy.blocked.iter().map(String::as_str).eq(expected.iter().copied())
                    {
                        return;
                    }
                }
                changed.changed().await.unwrap();
            }
        })
        .await
        .expect("background worker did not publish the expected rules");
    }

    #[tokio::test]
    async fn background_privacy_publishes_external_override_and_workspace_policy() {
        let temp = tempfile::tempdir().unwrap();
        let mut gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            temp.path().join("cache"),
            temp.path().join("config"),
        )
        .await;
        let override_path = temp.path().join("external/policy.yml");
        Arc::get_mut(&mut gcx).unwrap().cmdline.privacy_yaml =
            override_path.to_str().unwrap().into();
        let project = temp.path().join("project");
        write_privacy_file(&override_path, "blocked: [startup.txt]\n")
            .await
            .unwrap();
        write_privacy_file(&project.join(".refact/privacy.yaml"), "blocked: [project.txt]\n")
            .await
            .unwrap();

        let worker = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(
            refresh_policy_in_background(gcx.clone()),
        ));
        wait_for_blocked_rules(&gcx, &["startup.txt"]).await;
        write_privacy_file(&override_path, "blocked: [edited.txt]\n")
            .await
            .unwrap();
        wait_for_blocked_rules(&gcx, &["edited.txt"]).await;

        {
            let mut roots = gcx.documents_state.workspace_folders.lock().unwrap();
            *roots = vec![project];
            gcx.client_state_refresh.workspace_changed(&gcx);
        }
        wait_for_blocked_rules(&gcx, &["edited.txt", "project.txt"]).await;
        let legacy = gcx.privacy_settings.read().unwrap().clone();
        assert_eq!(legacy.loaded_ts, 0, "the worker must not extend foreground freshness");
        assert_eq!(legacy.privacy_rules.blocked, ["edited.txt", "project.txt"]);
        gcx.request_shutdown();
        tokio::time::timeout(Duration::from_secs(5), worker)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn foreground_privacy_does_not_install_a_load_for_the_previous_workspace() {
        use crate::python_tool::workspace::arm_pause;
        use std::sync::atomic::Ordering;

        let temp = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            temp.path().join("cache"),
            temp.path().join("config"),
        )
        .await;
        let set_root = |root: &Path| {
            let mut roots = gcx.documents_state.workspace_folders.lock().unwrap();
            *roots = vec![root.to_path_buf()];
            gcx.client_state_refresh.workspace_changed(&gcx);
        };
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        for (path, content) in [
            (
                gcx.config_dir.join("privacy.yaml"),
                "blocked: [global.txt]\n",
            ),
            (first.join(".refact/privacy.yaml"), "blocked: [first.txt]\n"),
            (
                second.join(".refact/privacy.yaml"),
                "blocked: [second.txt]\n",
            ),
        ] {
            write_privacy_file(&path, content).await.unwrap();
        }
        let before = reload_privacy(gcx.clone(), true).await;
        assert_eq!(before.privacy_rules.blocked, ["global.txt"]);
        let committed = gcx.privacy_policy_load.read().unwrap().clone();
        let generation = gcx.tool_catalog_generations.privacy.load(Ordering::Acquire);

        set_root(&first);
        let pause = arm_pause(&gcx.config_dir, "privacy_foreground_loaded");
        let load = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(reload_privacy(
            gcx.clone(),
            true,
        )));
        pause.reached().await;
        set_root(&second);
        pause.release();

        let result = tokio::time::timeout(Duration::from_secs(5), load)
            .await
            .expect("reload must not wait for another refresh")
            .unwrap();
        let installed = gcx.privacy_policy_load.read().unwrap().clone();
        assert_eq!(installed.policy.blocked, ["global.txt"]);
        assert!(Arc::ptr_eq(&installed.policy, &committed.policy));
        assert_eq!(installed.source_paths, committed.source_paths);
        assert_eq!(installed.error, committed.error);
        assert!(Arc::ptr_eq(&result, &before));
        assert_eq!(
            gcx.tool_catalog_generations.privacy.load(Ordering::Acquire),
            generation
        );

        let current = reload_privacy(gcx.clone(), true).await;
        assert_eq!(current.privacy_rules.blocked, ["global.txt", "second.txt"]);
    }

    #[tokio::test]
    async fn forced_privacy_reload_keeps_tightening_when_workspace_reader_overlaps() {
        check_forced_reload_with_workspace_reader(false).await;
    }

    #[tokio::test]
    async fn newer_privacy_save_supersedes_a_forced_reload_waiting_to_publish() {
        check_forced_reload_with_workspace_reader(true).await;
    }

    async fn check_forced_reload_with_workspace_reader(save_while_waiting: bool) {
        use crate::python_tool::workspace::arm_pause;

        let temp = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            temp.path().join("cache"),
            temp.path().join("config"),
        )
        .await;
        let project = temp.path().join("project");
        let policy = project.join(".refact/privacy.yaml");
        let global = gcx.config_dir.join("privacy.yaml");
        write_privacy_file(&global, "blocked: [global.txt]\n")
            .await
            .unwrap();
        write_privacy_file(&policy, "blocked: [initial.txt]\n")
            .await
            .unwrap();
        {
            let mut roots = gcx.documents_state.workspace_folders.lock().unwrap();
            *roots = vec![project];
            gcx.client_state_refresh.workspace_changed(&gcx);
        }
        let initial = reload_privacy(gcx.clone(), true).await;
        assert_eq!(initial.privacy_rules.blocked, ["global.txt", "initial.txt"]);
        write_privacy_file(&policy, "blocked: [initial.txt, restricted.txt]\n")
            .await
            .unwrap();

        let pause = arm_pause(&gcx.config_dir, "privacy_foreground_loaded");
        let mut reload = std::pin::pin!(reload_privacy(gcx.clone(), true));
        tokio::select! {
            _ = pause.reached() => {},
            _ = &mut reload => panic!("reload must reach its publication barrier"),
        }
        let sampled = {
            let _reader = gcx.documents_state.workspace_folders.lock().unwrap();
            pause.release();
            let sampled = futures::poll!(&mut reload);
            assert!(gcx.privacy_policy_io.try_lock().is_ok());
            sampled
        };
        assert!(
            sampled.is_pending(),
            "the reload must retain its candidate until publication is possible"
        );
        let expected = if save_while_waiting {
            write_privacy_file(&policy, "blocked: [current.txt]\n")
                .await
                .unwrap();
            let saved = refact_privacy::parse_policy_yaml("blocked: [saved.txt]\n").unwrap();
            tokio::time::timeout(
                Duration::from_secs(5),
                save_privacy_policy(gcx.clone(), saved),
            )
            .await
            .expect("saving must not wait for a pending reload")
            .unwrap();
            vec!["saved.txt", "current.txt"]
        } else {
            vec!["global.txt", "initial.txt", "restricted.txt"]
        };
        let applied = tokio::time::timeout(Duration::from_secs(5), reload)
            .await
            .expect("reload must complete after the overlapping reader leaves");
        assert_eq!(applied.privacy_rules.blocked, expected);
        assert_eq!(
            gcx.privacy_policy_load.read().unwrap().policy.blocked,
            expected
        );
    }

    #[tokio::test]
    async fn explicit_privacy_reload_keeps_tightening_after_older_background_publication() {
        use crate::python_tool::workspace::arm_pause;
        use tokio_util::task::AbortOnDropHandle;

        let temp = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            temp.path().join("cache"),
            temp.path().join("config"),
        )
        .await;
        let policy = gcx.config_dir.join("privacy.yaml");
        write_privacy_file(&policy, "blocked: [initial.txt]\n")
            .await
            .unwrap();
        let older = arm_pause(&gcx.config_dir, "privacy_background_loaded");
        let background =
            AbortOnDropHandle::new(tokio::spawn(refresh_committed_policy(gcx.clone())));
        older.reached().await;

        write_privacy_file(&policy, "blocked: [initial.txt, restricted.txt]\n")
            .await
            .unwrap();
        let newer = arm_pause(&gcx.config_dir, "privacy_foreground_loaded");
        let explicit = AbortOnDropHandle::new(tokio::spawn(reload_privacy(gcx.clone(), true)));
        newer.reached().await;
        older.release();
        background.await.unwrap();
        assert_eq!(
            gcx.privacy_policy_load.read().unwrap().policy.blocked,
            ["initial.txt"]
        );

        newer.release();
        let applied = tokio::time::timeout(Duration::from_secs(5), explicit)
            .await
            .expect("explicit reload must finish after the older publication")
            .unwrap();
        let expected = ["initial.txt", "restricted.txt"];
        assert_eq!(applied.privacy_rules.blocked, expected);
        assert_eq!(
            gcx.privacy_policy_load.read().unwrap().policy.blocked,
            expected
        );
    }

    #[tokio::test]
    async fn background_privacy_discards_load_when_workspace_returns_to_same_roots() {
        use crate::python_tool::workspace::arm_pause;

        let temp = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            temp.path().join("cache"),
            temp.path().join("config"),
        )
        .await;
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        let set_root = |root: &Path| {
            let mut roots = gcx.documents_state.workspace_folders.lock().unwrap();
            *roots = vec![root.to_path_buf()];
            gcx.client_state_refresh.workspace_changed(&gcx);
        };
        let first_policy = first.join(".refact/privacy.yaml");
        write_privacy_file(&gcx.config_dir.join("privacy.yaml"), "blocked: [global.txt]\n")
            .await
            .unwrap();
        write_privacy_file(&first_policy, "blocked: [old.txt]\n")
            .await
            .unwrap();
        std::fs::create_dir(&second).unwrap();
        set_root(&first);
        let pause = arm_pause(&gcx.config_dir, "privacy_background_loaded");
        let load = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(
            refresh_committed_policy(gcx.clone()),
        ));
        pause.reached().await;
        set_root(&second);
        set_root(&first);
        write_privacy_file(&first_policy, "blocked: [current.txt]\n")
            .await
            .unwrap();
        pause.release();
        load.await.unwrap();
        assert!(gcx.privacy_policy_load.read().unwrap().source_paths.is_empty());

        refresh_committed_policy(gcx.clone()).await;
        assert_eq!(
            gcx.privacy_policy_load.read().unwrap().policy.blocked,
            ["global.txt", "current.txt"],
        );
    }

    #[tokio::test]
    async fn background_privacy_file_read_does_not_block_or_reverse_save() {
        use crate::python_tool::workspace::arm_pause;

        let temp = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            temp.path().join("cache"),
            temp.path().join("config"),
        )
        .await;
        write_privacy_file(&gcx.config_dir.join("privacy.yaml"), "blocked: [old.txt]\n")
            .await
            .unwrap();
        let pause = arm_pause(&gcx.config_dir, "privacy_background_loaded");
        let load = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(
            refresh_committed_policy(gcx.clone()),
        ));
        pause.reached().await;
        let saved = refact_privacy::parse_policy_yaml("blocked: [new.txt]\n").unwrap();
        tokio::time::timeout(Duration::from_secs(5), save_privacy_policy(gcx.clone(), saved.clone()))
            .await
            .expect("background file read must not hold the foreground transaction")
            .unwrap();
        let installed = gcx.privacy_policy_load.read().unwrap().policy.clone();
        assert_eq!(*installed, saved);
        pause.release();
        load.await.unwrap();
        assert!(Arc::ptr_eq(
            &gcx.privacy_policy_load.read().unwrap().policy,
            &installed,
        ));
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
    async fn unchanged_policy_refresh_does_not_require_exclusive_access() {
        use crate::privacy::filename_filter::{check_paths, PathCheckError};

        let gcx = crate::global_context::tests::make_test_gcx().await;
        let loaded = PolicyLoad {
            policy: Arc::new(PrivacyPolicy {
                enabled: Some(true),
                blocked: vec!["**/private.txt".into()],
                ..Default::default()
            }),
            error: None,
            source_paths: vec![PathBuf::from("privacy.yaml")],
        };
        install_policy_load(&gcx, loaded.clone(), 10);
        let generation = &gcx.tool_catalog_generations.privacy;
        let before = generation.load(std::sync::atomic::Ordering::SeqCst);
        let installed = gcx.privacy_policy_load.read().unwrap();
        let identical = PolicyLoad {
            policy: Arc::new(loaded.policy.as_ref().clone()),
            ..loaded.clone()
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let refreshed = std::thread::scope(|threads| {
            threads.spawn(|| {
                let _ = tx.send(install_policy_load(&gcx, identical, 11));
            });
            let refreshed = rx.recv_timeout(std::time::Duration::from_secs(5));
            assert!(Arc::ptr_eq(&installed.policy, &loaded.policy));
            drop(installed);
            refreshed
        })
        .expect("an unchanged reload must complete while a policy reader is held");
        assert_eq!(refreshed.loaded_ts, 11);
        assert_eq!(generation.load(std::sync::atomic::Ordering::SeqCst), before);
        assert!(Arc::ptr_eq(
            &gcx.privacy_policy_load.read().unwrap().policy,
            &loaded.policy,
        ));

        let destination = records::provider_destination("test/model");
        let allowed = gcx.cache_dir.join("allowed.txt");
        let private = gcx.cache_dir.join("private.txt");
        check_paths(&gcx, &destination, [allowed.as_path()]).unwrap();
        assert!(matches!(
            check_paths(&gcx, &destination, [private.as_path()]),
            Err(PathCheckError::Denied(_)),
        ));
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
