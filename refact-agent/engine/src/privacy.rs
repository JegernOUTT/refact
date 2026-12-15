use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use serde_yaml::{Mapping, Value};
use tokio::io::AsyncWriteExt;
use tokio::time::Duration;
use tracing::error;
use uuid::Uuid;

use crate::files_correction::{canonical_path, privacy_worktree_path_mappings, WorktreePathMappings};
use filename_filter::FilenameSnapshot;
use crate::global_context::GlobalContext;

pub mod classification_cache;
pub mod destinations;
pub mod filename_filter;
pub mod records;
#[cfg(any(test, feature = "test-support"))]
pub mod scope_refusal_tests;
pub mod status;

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
pub struct PrivacyCommit(std::sync::atomic::AtomicU64);

impl PrivacyCommit {
    /// The committed state, or `None` while a committed load error stands. Never waits.
    pub fn current(&self) -> Option<u64> {
        let state = self.0.load(std::sync::atomic::Ordering::SeqCst);
        (state & 1 == 0).then_some(state)
    }

    /// Only inside the write section that replaces `current` with `next`.
    fn publish(&self, current: &PolicyLoad, next: &PolicyLoad) {
        if current.policy == next.policy && current.error == next.error {
            return;
        }
        let error = u64::from(next.error.is_some());
        let advance = |state: u64| ((state >> 1).wrapping_add(1) << 1) | error;
        let ordering = std::sync::atomic::Ordering::SeqCst;
        self.0.update(ordering, ordering, advance);
    }
}

#[derive(Default)]
pub struct PrivacyMatchCounts {
    pub counts: std::collections::BTreeMap<String, usize>,
    pub fingerprint: u64,
    pub computed_at: Option<std::time::Instant>,
    pub computing: bool,
}

pub(crate) fn legacy_settings(policy: &PrivacyPolicy, loaded_ts: u64) -> PrivacySettings {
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
    committed_legacy_settings(&gcx).unwrap_or_else(|error| {
        tracing::warn!(%error, "Refusing legacy file access without committed privacy rules");
        Arc::new(legacy_settings(
            &PrivacyPolicy {
                blocked: vec!["**".into()],
                ..Default::default()
            },
            0,
        ))
    })
}

/// Committed legacy rules, refusing an unavailable or failed policy publication.
pub(crate) fn committed_legacy_settings(
    gcx: &GlobalContext,
) -> Result<Arc<PrivacySettings>, String> {
    let snapshot = filename_filter::committed(gcx)?;
    Ok(snapshot.legacy_settings().clone())
}

pub(super) struct PrivacyRegistrySubscription {
    _observer: Arc<dyn refact_worktrees::service::RegistryPublicationObserver>,
    _revision: refact_worktrees::service::RegistryRevision,
}

#[derive(Debug)]
struct WorktreePrivacyObserver(std::sync::Weak<GlobalContext>);

impl WorktreePrivacyObserver {
    /// Mappings this registry's records add. Records the privacy identity checks reject only
    /// lose their mapping; sources known to be missing stay withheld as the refresh left them.
    fn observed(
        gcx: &GlobalContext,
        project: &Path,
        registry: &refact_worktrees::types::WorktreeRegistry,
    ) -> Vec<crate::files_correction::RegisteredWorktreePathMapping> {
        let (mappings, rejected) = crate::files_correction::accepted_privacy_mappings(
            project,
            &registry.project_hash,
            registry,
        );
        if let Some(error) = rejected {
            let mut logged = gcx.filename_privacy.registry_errors.lock().unwrap();
            if logged.insert(project.to_path_buf()) {
                tracing::warn!(project = %project.display(), %error,
                    "Worktree records without a verified privacy mapping");
            }
        }
        let Some(snapshot) = filename_filter::published(gcx) else {
            return mappings;
        };
        mappings
            .into_iter()
            .filter(|mapping| !snapshot.orphaned().contains(mapping))
            .collect()
    }
}

impl refact_worktrees::service::RegistryPublicationObserver for WorktreePrivacyObserver {
    fn needs_publication(
        &self,
        project: &Path,
        registry: &refact_worktrees::types::WorktreeRegistry,
    ) -> Result<bool, String> {
        let Some(gcx) = self.0.upgrade() else {
            return Ok(false);
        };
        let current = filename_filter::committed_mappings(&gcx);
        let observed = Self::observed(&gcx, project, registry);
        Ok(observed.iter().any(|mapping| !current.contains(mapping)))
    }

    fn before_publish(
        &self,
        project: &Path,
        registry: &refact_worktrees::types::WorktreeRegistry,
    ) -> Result<Option<Box<dyn FnOnce()>>, String> {
        let Some(gcx) = self.0.upgrade() else {
            return Ok(None);
        };
        let mappings = Self::observed(&gcx, project, registry);
        Ok(FilenameSnapshot::add_mappings(&gcx, mappings).map(|prior| {
            Box::new(move || FilenameSnapshot::restore(&gcx, prior)) as Box<dyn FnOnce()>
        }))
    }
}

pub async fn initialize_privacy(gcx: Arc<GlobalContext>) -> Result<(), String> {
    gcx.filename_privacy.registry_observer.get_or_init(|| {
        let observer: Arc<dyn refact_worktrees::service::RegistryPublicationObserver> =
            Arc::new(WorktreePrivacyObserver(Arc::downgrade(&gcx)));
        let revision =
            refact_worktrees::service::observe_registry_publications(&gcx.cache_dir, &observer);
        PrivacyRegistrySubscription {
            _observer: observer,
            _revision: revision,
        }
    });
    reload_policy_for_projection(&gcx, None).await.map(|_| ())
}

pub async fn reload_privacy(gcx: Arc<GlobalContext>) -> Result<Arc<PrivacySettings>, String> {
    reload_policy_for_projection(&gcx, Some(Duration::from_secs(10))).await
}

async fn reload_policy_for_projection(
    gcx: &Arc<GlobalContext>,
    timeout: Option<Duration>,
) -> Result<Arc<PrivacySettings>, String> {
    let refresh = async {
        loop {
            let (observation, previous) = {
                let transaction = gcx.privacy_policy_io.lock().await;
                (
                    *transaction,
                    gcx.privacy_policy_load.read().unwrap().clone(),
                )
            };
            let (scope, path, project_paths) = capture_policy_inputs(gcx).await?;
            let loaded = scope.load(&path, &project_paths, &previous).await;
            #[cfg(test)]
            crate::python_tool::workspace::pause_point(
                &gcx.config_dir,
                "privacy_foreground_loaded",
            )
            .await;
            loop {
                let result = {
                    let mut transaction = gcx.privacy_policy_io.lock().await;
                    if *transaction != observation {
                        break;
                    }
                    let result =
                        try_install_policy_load(gcx, loaded.clone(), privacy_timestamp()?, &scope);
                    if result.is_ok() {
                        *transaction = transaction.wrapping_add(1);
                    }
                    result
                };
                match result {
                    Ok((settings, changed, load_changed)) => {
                        if changed {
                            #[cfg(test)]
                            let _ = POLICY_COMMITTED.try_with(|hook| hook());
                            gcx.tool_catalog_generations.advance_privacy();
                        } else if load_changed {
                            gcx.tool_catalog_generations
                                .notify_result_authority_changed();
                        }
                        return Ok(settings);
                    }
                    Err(error) if scope.wait_for_publication(gcx, error).await => continue,
                    Err(_) => break,
                }
            }
            tokio::task::yield_now().await;
        }
    };
    tokio::select! {
        _ = gcx.shutdown.cancelled() => Err("Privacy publication stopped".into()),
        result = async {
            match timeout {
                Some(limit) => tokio::time::timeout(limit, refresh).await
                    .map_err(|_| "Privacy publication timed out")?,
                None => refresh.await,
            }
        } => result,
    }
}

fn privacy_timestamp() -> Result<u64, String> {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .map_err(|error| format!("system clock error: {error}"))
}

async fn capture_policy_inputs(
    gcx: &Arc<GlobalContext>,
) -> Result<(PolicyWorkspace, PathBuf, Vec<PathBuf>), String> {
    let gcx = gcx.clone();
    tokio::task::spawn_blocking(move || {
        let scope = PolicyWorkspace::capture(&gcx)?;
        let global = global_privacy_path(&gcx);
        let projects = scope.project_paths();
        Ok((scope, global, projects))
    })
    .await
    .map_err(|error| format!("Privacy input capture failed: {error}"))?
}

/// Parse the on-disk managed checkout shape without consulting its registry.
fn managed_checkout_suffix<'a>(path: &'a Path, roots: &[PathBuf]) -> Option<(&'a str, &'a Path)> {
    use std::path::Component::Normal;
    let relative = roots.iter().find_map(|root| path.strip_prefix(root).ok())?;
    let mut parts = relative.components();
    let Normal(hash) = parts.next()? else {
        return None;
    };
    let hash = hash.to_str()?;
    if hash.len() != 16 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let Normal(id) = parts.next()? else {
        return None;
    };
    refact_worktrees::service::validate_worktree_id(id.to_str()?).ok()?;
    let suffix = parts.as_path();
    suffix
        .components()
        .all(|part| matches!(part, Normal(_)))
        .then_some((hash, suffix))
}

const REGISTRY_SCAN_REUSE: Duration = Duration::from_secs(30);

fn managed_worktree_roots(cache_dir: &Path) -> [PathBuf; 3] {
    use crate::files_correction::canonicalize_normalized_path;

    let configured = cache_dir.join("worktrees");
    let canonical_cache = canonicalize_normalized_path(cache_dir.to_path_buf());
    let resolved = canonicalize_normalized_path(configured.clone());
    [configured, canonical_cache.join("worktrees"), resolved]
}

/// Resolve a submitted workspace root without letting a managed spelling enroll an ordinary
/// project. Do this before storing only the canonical path in the workspace root set.
pub fn resolve_submitted_workspace_root(
    cache_dir: &Path,
    submitted: &Path,
) -> Result<PathBuf, String> {
    let resolved = canonical_path(submitted.to_string_lossy().into_owned());
    check_submitted_workspace_root(cache_dir, submitted, &resolved)?;
    Ok(resolved)
}

/// For callers that already require strict filesystem resolution. Validate the very same
/// resolved path the caller will use, rather than resolving an admitted spelling again.
pub fn check_submitted_workspace_root(
    cache_dir: &Path,
    submitted: &Path,
    resolved: &Path,
) -> Result<(), String> {
    let submitted_absolute = std::path::absolute(submitted).map_err(|error| {
        format!(
            "Could not resolve workspace root '{}': {error}",
            submitted.display()
        )
    })?;
    let managed = managed_worktree_roots(cache_dir);
    let is_managed = |path: &Path| managed.iter().any(|root| path.starts_with(root));
    if !is_managed(resolved)
        && (is_managed(dunce::simplified(&submitted_absolute))
            // Existing ancestors also expose aliases into the managed directory (including
            // a different spelling of that directory on a case-insensitive filesystem).
            || submitted_absolute.ancestors().skip(1).any(|ancestor| {
                ancestor.canonicalize().is_ok_and(|path| is_managed(dunce::simplified(&path)))
            }))
    {
        return Err(format!(
            "Workspace root '{}' is a managed worktree path that resolves outside the managed worktrees directory",
            submitted.display(),
        ));
    }
    Ok(())
}

pub(crate) struct RegistryScan {
    stamp: Option<crate::files_correction::PrivacyMappingStamp>,
    registry: refact_worktrees::service::RegistryRevision,
    previous: WorktreePathMappings,
    scan: crate::files_correction::PrivacyMappingScan,
    at: std::time::Instant,
}

struct PolicyWorkspace {
    roots: Vec<PathBuf>,
    generation: u64,
    mappings: WorktreePathMappings,
    orphaned: WorktreePathMappings,
    registry: refact_worktrees::service::RegistryRevision,
    /// The managed worktrees directory as configured, under the resolved cache, and resolved.
    registry_roots: [PathBuf; 3],
    canonical_roots: Vec<(PathBuf, PathBuf)>,
}

#[derive(Clone, Copy, Debug)]
enum PolicyScopeError {
    Changed,
    WorkspaceBusy,
    RegistryUnavailable,
}

impl PolicyWorkspace {
    fn capture(gcx: &GlobalContext) -> Result<Self, String> {
        let registry = refact_worktrees::service::registry_revision(&gcx.cache_dir);
        let (roots, generation) = {
            let roots = gcx
                .documents_state
                .workspace_folders
                .lock()
                .map_err(|_| "Privacy workspace unavailable")?;
            (roots.clone(), gcx.client_state.workspace_generation())
        };
        let scan = Self::scan_registries(gcx, &registry);
        let mut scope = Self {
            roots,
            generation,
            mappings: scan.mappings,
            orphaned: scan.orphaned,
            registry,
            registry_roots: managed_worktree_roots(&gcx.cache_dir),
            canonical_roots: Vec::new(),
        };
        scope.resolve_roots();
        Ok(scope)
    }

    /// Registry mappings, reusing the last scan while no registry file or source changed.
    fn scan_registries(
        gcx: &GlobalContext,
        registry: &refact_worktrees::service::RegistryRevision,
    ) -> crate::files_correction::PrivacyMappingScan {
        let (previous, sources) =
            filename_filter::published(gcx).map_or_else(Default::default, |snapshot| {
                let mappings = snapshot.mappings().clone();
                let mut sources = mappings
                    .iter()
                    .chain(snapshot.orphaned().iter())
                    .map(|mapping| mapping.source_root.clone())
                    .collect::<Vec<_>>();
                sources.sort();
                sources.dedup();
                (mappings, sources)
            });
        let stamp = crate::files_correction::privacy_mapping_stamp(&gcx.cache_dir, &sources);
        let mut cache = gcx
            .filename_privacy
            .registry_scan
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = cache.as_ref().filter(|cached| {
            stamp.is_some()
                && cached.stamp == stamp
                && cached.registry == *registry
                && cached.previous == previous
                && cached.at.elapsed() < REGISTRY_SCAN_REUSE
        }) {
            return cached.scan.clone();
        }
        let scan = privacy_worktree_path_mappings(&gcx.cache_dir, &previous, |project, error| {
            let mut logged = gcx.filename_privacy.registry_errors.lock().unwrap();
            if logged.insert(project.to_path_buf()) {
                tracing::warn!(project = %project.display(), %error, "Worktree privacy registry unavailable");
            }
        });
        *cache = Some(RegistryScan {
            stamp,
            registry: registry.clone(),
            previous,
            scan: scan.clone(),
            at: std::time::Instant::now(),
        });
        scan
    }

    /// Resolve the current roots on a blocking thread before classifying them.
    fn resolve_roots(&mut self) {
        self.canonical_roots = self
            .roots
            .iter()
            .map(|root| {
                (
                    root.clone(),
                    crate::files_correction::canonicalize_normalized_path(root.clone()),
                )
            })
            .collect();
    }

    fn root_forms(&self, root: &Path) -> Vec<PathBuf> {
        let mut forms = vec![root.to_path_buf()];
        forms.extend(
            self.canonical_roots
                .iter()
                .filter(|(lexical, canonical)| lexical == root && canonical != root)
                .map(|(_, canonical)| canonical.clone()),
        );
        forms
    }

    /// Under the managed worktrees directory, by path alone.
    fn is_managed(&self, root: &Path) -> bool {
        self.root_forms(root).iter().any(|form| {
            self.registry_roots
                .iter()
                .any(|managed| form.starts_with(managed))
        })
    }

    /// Managed, without a verified mapping.
    fn is_unverified(&self, root: &Path) -> bool {
        self.is_managed(root)
            && !self.root_forms(root).iter().any(|form| {
                self.mappings
                    .iter()
                    .any(|mapping| form.starts_with(&mapping.root))
            })
    }

    fn project_dir(&self, root: &Path) -> PathBuf {
        self.mappings
            .iter()
            .find_map(|mapping| {
                root.strip_prefix(&mapping.root)
                    .ok()
                    .map(|suffix| mapping.source_root.join(suffix))
            })
            .unwrap_or_else(|| root.to_path_buf())
    }

    fn refusals(&self, load: &PolicyLoad) -> Vec<filename_filter::Refusal> {
        let mut refusals = Vec::new();
        for (path, error) in load.unavailable_projects() {
            let Some(project) = path.parent().and_then(Path::parent) else {
                continue;
            };
            let mut roots = vec![project.to_path_buf()];
            for root in self
                .roots
                .iter()
                .filter(|root| self.project_dir(root) == project)
            {
                roots.extend(self.root_forms(root));
            }
            roots.extend(self.mappings.iter().filter_map(|mapping| {
                let suffix = project.strip_prefix(&mapping.source_root).ok()?;
                Some(mapping.root.join(suffix))
            }));
            roots.sort();
            roots.dedup();
            refusals.push(filename_filter::Refusal {
                roots,
                reason: format!(
                    "{} ({}: {error}). Fix the file in Privacy settings.",
                    filename_filter::UNREADABLE_RULES_REFUSAL,
                    project.display(),
                ),
                always: true,
                unverified: false,
            });
        }
        // A mapped checkout stays refused until its source project's rules are in `load`.
        let governed = |root: &Path| {
            let policy = self.project_dir(root).join(".refact").join("privacy.yaml");
            load.project_paths.contains(&policy)
        };
        let unverified = self
            .roots
            .iter()
            .filter(|root| self.is_unverified(root) || (self.is_managed(root) && !governed(root)));
        for root in unverified {
            refusals.push(filename_filter::Refusal {
                roots: self.root_forms(root),
                reason: format!(
                    "{} ({}) while filename privacy rules are enabled.",
                    filename_filter::UNVERIFIED_CHECKOUT_REFUSAL,
                    root.display(),
                ),
                always: false,
                unverified: true,
            });
        }
        refusals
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

    /// Policy files of the roots; an unverified checkout has no policy authority, but the
    /// verified checkouts inside it are governed by their source projects.
    fn project_paths(&self) -> Vec<PathBuf> {
        let mut seen = std::collections::HashSet::new();
        let nested = self
            .roots
            .iter()
            .filter(|root| self.is_unverified(root))
            .flat_map(|root| {
                let forms = self.root_forms(root);
                self.mappings
                    .iter()
                    .filter(move |mapping| forms.iter().any(|form| mapping.root.starts_with(form)))
                    .map(|mapping| mapping.source_root.clone())
            });
        project_privacy_paths(
            self.roots
                .iter()
                .filter(|root| !self.is_unverified(root))
                .map(|root| self.project_dir(root))
                .chain(nested)
                .filter(|root| seen.insert(root.clone()))
                .collect(),
        )
    }

    async fn load(&self, global: &Path, projects: &[PathBuf], previous: &PolicyLoad) -> PolicyLoad {
        refact_privacy::load_policy(global, projects, Some(previous)).await
    }
}

pub async fn change_workspace_roots(
    gcx: &Arc<GlobalContext>,
    change: impl Fn(&mut Vec<PathBuf>) -> bool,
) -> Result<bool, String> {
    let publish = async {
        loop {
            let (observation, previous) = {
                let transaction = gcx.privacy_policy_io.lock().await;
                (
                    *transaction,
                    gcx.privacy_policy_load.read().unwrap().clone(),
                )
            };
            let (mut scope, global, _) = capture_policy_inputs(gcx).await?;
            let before = scope.roots.clone();
            if !change(&mut scope.roots) {
                return Ok(None);
            }
            let cache_dir = gcx.cache_dir.clone();
            let (scope, task_roots) = tokio::task::spawn_blocking(move || {
                scope.resolve_roots();
                let task_roots = crate::files_correction::project_dirs_for_unscoped_paths(
                    &cache_dir,
                    &scope.roots,
                );
                (scope, task_roots)
            })
            .await
            .map_err(|error| format!("Privacy input capture failed: {error}"))?;
            let project_paths = scope.project_paths();
            let loaded = scope.load(&global, &project_paths, &previous).await;
            #[cfg(test)]
            crate::python_tool::workspace::pause_point(
                &gcx.config_dir,
                "before_workspace_privacy_publish",
            )
            .await;
            let mut transaction = gcx.privacy_policy_io.lock().await;
            if *transaction != observation {
                continue;
            }
            let committed = {
                let Some(_registry) = scope.registry.try_read_current() else {
                    drop(transaction);
                    let _ = scope.registry.read_current().await;
                    continue;
                };
                let mut current = gcx.privacy_policy_load.write().unwrap();
                let mut live = gcx.privacy_settings.write().unwrap();
                match gcx.documents_state.workspace_folders.try_lock() {
                    Ok(mut roots) => {
                        let generation = gcx.client_state.workspace_generation();
                        if *roots != before || generation != scope.generation {
                            continue;
                        }
                        let settings = loaded
                            .error
                            .is_none()
                            .then(|| Arc::new(legacy_settings(&loaded.policy, 0)));
                        log_new_load_errors(&current, &loaded);
                        let changed = publish_policy_load(
                            &gcx.privacy_commit,
                            &mut current,
                            &mut live,
                            loaded,
                            settings,
                        );
                        FilenameSnapshot::publish(gcx, &current, &scope);
                        crate::event_bus_core::task_access::workspace_roots_committed(
                            gcx,
                            &roots,
                            &scope.roots,
                            &task_roots,
                        );
                        *roots = scope.roots;
                        *transaction = transaction.wrapping_add(1);
                        Some(changed)
                    }
                    Err(std::sync::TryLockError::WouldBlock) => None,
                    Err(std::sync::TryLockError::Poisoned(_)) => {
                        return Err("Privacy workspace unavailable".to_string());
                    }
                }
            };
            drop(transaction);
            match committed {
                Some(changed) => return Ok(Some(changed)),
                None => {
                    let roots = gcx.documents_state.workspace_folders.clone();
                    tokio::task::spawn_blocking(move || drop(roots.lock()))
                        .await
                        .map_err(|error| format!("Privacy workspace unavailable: {error}"))?;
                }
            }
        }
    };
    let committed = tokio::time::timeout(Duration::from_secs(10), publish)
        .await
        .map_err(|_| "Workspace privacy publication timed out")??;
    let Some(policy_changed) = committed else {
        return Ok(false);
    };
    if policy_changed {
        gcx.tool_catalog_generations.advance_privacy();
    }
    // Discovery takes the preamble cache before reading workspace roots.
    gcx.client_state_refresh.workspace_changed(gcx);
    Ok(true)
}

/// Project policy files that failed to load, for the user to repair.
pub fn project_error_summary(load: &PolicyLoad) -> Option<String> {
    let errors = load
        .project_errors
        .iter()
        .map(|(path, message)| {
            if load.project_policies.contains_key(path) {
                format!("{message} (its last valid rules still apply)")
            } else {
                format!("{message} (its files are unavailable until it is fixed)")
            }
        })
        .collect::<Vec<_>>();
    (!errors.is_empty()).then(|| {
        format!(
            "Project privacy policy is invalid or unreadable: {}",
            errors.join("; ")
        )
    })
}

/// Log a policy error or a project error that the previous publication did not have.
fn log_new_load_errors(previous: &PolicyLoad, loaded: &PolicyLoad) {
    if let Some(message) = &loaded.error {
        if previous.error.as_ref() != Some(message) {
            error!("{message}");
        }
    }
    for (path, message) in &loaded.project_errors {
        if previous.project_errors.get(path) == Some(message) {
            continue;
        }
        if loaded.project_policies.contains_key(path) {
            tracing::warn!(%message, "Invalid project privacy rules; keeping the last valid ones");
        } else {
            error!("{message}; refusing files in that project until it is fixed");
        }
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
    let (scope, global_path, project_paths) = match capture_policy_inputs(&gcx).await {
        Ok(inputs) => inputs,
        Err(error) => {
            tracing::warn!(%error, "Could not capture privacy inputs");
            return;
        }
    };
    let loaded = scope.load(&global_path, &project_paths, &previous).await;
    #[cfg(test)]
    crate::python_tool::workspace::pause_point(&gcx.config_dir, "privacy_background_loaded").await;
    if previous.policy == loaded.policy
        && previous.error == loaded.error
        && previous.source_paths == loaded.source_paths
        && previous.project_policies == loaded.project_policies
        && previous.project_errors == loaded.project_errors
        && previous.project_paths == loaded.project_paths
    {
        let Ok(policy_io) = gcx.privacy_policy_io.try_lock() else {
            return;
        };
        if *policy_io == observation {
            let _ = scope.commit(&gcx, || FilenameSnapshot::publish(&gcx, &previous, &scope));
        }
        return;
    }
    let legacy = loaded
        .error
        .is_none()
        .then(|| legacy_settings(&loaded.policy, 0));
    let policy_changed;
    let result_authority_changed;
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
            let load_changed = result_load_changed(&current, &loaded);
            log_new_load_errors(&current, &loaded);
            let changed = publish_policy_load(
                &gcx.privacy_commit,
                &mut current,
                &mut live,
                loaded,
                settings,
            );
            FilenameSnapshot::publish(&gcx, &current, &scope);
            *policy_io = policy_io.wrapping_add(1);
            Some((changed, load_changed))
        }) else {
            return;
        };
        policy_changed = changed;
        result_authority_changed = load_changed;
    }
    if policy_changed {
        gcx.tool_catalog_generations.advance_privacy();
    }
    if !policy_changed && result_authority_changed {
        gcx.tool_catalog_generations
            .notify_result_authority_changed();
    }
    // The settings projection reads committed state; it need not reload policy files.
    crate::event_bus_core::metadata::privacy_matches_changed(&gcx);
}

// The deferred bridge must wake even when a new source or load error does not
// change the merged policy or its tool-catalog revision.
fn result_load_changed(current: &PolicyLoad, next: &PolicyLoad) -> bool {
    current.error != next.error
        || current.source_paths != next.source_paths
        || current.project_errors != next.project_errors
        || current.project_paths != next.project_paths
}

fn publish_policy_load(
    commit: &PrivacyCommit,
    current: &mut PolicyLoad,
    live: &mut Arc<PrivacySettings>,
    mut loaded: PolicyLoad,
    settings: Option<Arc<PrivacySettings>>,
) -> bool {
    let policy_changed = settings.is_some() && current.policy != loaded.policy;
    let pathless = |load: &PolicyLoad| load.unavailable_projects().next().is_some();
    let authority_changed = policy_changed
        || current.error.is_some() != loaded.error.is_some()
        || pathless(current) != pathless(&loaded);
    if !policy_changed {
        loaded.policy = current.policy.clone();
    }
    commit.publish(current, &loaded);
    *current = loaded;
    if let Some(settings) = settings {
        *live = settings;
    }
    authority_changed
}

/// Publish the committed load with these roots and mappings, as if its project files were
/// `project_paths`, for tests of states between publications.
#[cfg(any(test, feature = "test-support"))]
pub fn publish_test_scope(
    gcx: &GlobalContext,
    roots: Vec<PathBuf>,
    mappings: Vec<crate::files_correction::RegisteredWorktreePathMapping>,
    project_paths: Vec<PathBuf>,
) {
    let mut scope = PolicyWorkspace::capture(gcx).unwrap();
    scope.roots = roots;
    scope.mappings = Arc::new(mappings);
    scope.resolve_roots();
    let mut load = gcx.privacy_policy_load.read().unwrap().clone();
    load.project_paths = project_paths;
    FilenameSnapshot::publish(gcx, &load, &scope);
}

#[cfg(any(test, feature = "test-support"))]
pub fn publish_test_filename_inputs(gcx: &GlobalContext) {
    let scope = PolicyWorkspace::capture(gcx).unwrap();
    let load = gcx.privacy_policy_load.read().unwrap();
    if scope
        .commit(gcx, || FilenameSnapshot::publish(gcx, &load, &scope))
        .is_err()
    {
        let scope = PolicyWorkspace::capture(gcx).unwrap();
        scope
            .commit(gcx, || FilenameSnapshot::publish(gcx, &load, &scope))
            .unwrap();
    }
}

#[cfg(test)]
fn install_policy_load(
    gcx: &GlobalContext,
    loaded: PolicyLoad,
    current_time: u64,
) -> Arc<PrivacySettings> {
    let scope = PolicyWorkspace::capture(gcx).unwrap();
    let (settings, changed, load_changed) =
        try_install_policy_load(gcx, loaded, current_time, &scope).unwrap();
    if changed {
        gcx.tool_catalog_generations.advance_privacy();
    } else if load_changed {
        gcx.tool_catalog_generations
            .notify_result_authority_changed();
    }
    settings
}

fn try_install_policy_load(
    gcx: &GlobalContext,
    loaded: PolicyLoad,
    current_time: u64,
    scope: &PolicyWorkspace,
) -> Result<(Arc<PrivacySettings>, bool, bool), PolicyScopeError> {
    let settings = loaded
        .error
        .is_none()
        .then(|| Arc::new(legacy_settings(&loaded.policy, current_time)));
    if let Some(settings) = &settings {
        let current = gcx.privacy_policy_load.read().unwrap();
        if current.error.is_none()
            && current.source_paths == loaded.source_paths
            && current.project_policies == loaded.project_policies
            && current.project_errors == loaded.project_errors
            && current.project_paths == loaded.project_paths
            && current.policy == loaded.policy
        {
            let mut live = gcx.privacy_settings.write().unwrap();
            return scope.commit(gcx, || {
                FilenameSnapshot::publish(gcx, &current, scope);
                *live = settings.clone();
                (settings.clone(), false, false)
            });
        }
    }
    let mut current = gcx.privacy_policy_load.write().unwrap();
    let mut live = gcx.privacy_settings.write().unwrap();
    scope.commit(gcx, || {
        let load_changed = result_load_changed(&current, &loaded);
        log_new_load_errors(&current, &loaded);
        let changed = publish_policy_load(
            &gcx.privacy_commit,
            &mut current,
            &mut live,
            loaded,
            settings,
        );
        FilenameSnapshot::publish(gcx, &current, scope);
        (live.clone(), changed, load_changed)
    })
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

    drop(policy_io);
    reload_privacy(gcx.clone()).await?;
    crate::event_bus_core::metadata::changed(&gcx);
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

pub async fn write_privacy_file(path: &Path, content: &str) -> Result<(), String> {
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

pub struct LegacyPrivacyMatcher {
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

pub fn check_builtin_read_privacy(gcx: &GlobalContext, path: &Path) -> Result<(), String> {
    check_builtin_read_path(&gcx.config_dir.join("secrets.yaml"), path)
}

impl LegacyPrivacyMatcher {
    pub fn new(privacy_settings: &PrivacySettings) -> Self {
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

    pub fn check_for_read_preparation(&self, path: &Path) -> Result<(), String> {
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

#[cfg(test)]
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
    async fn committed_privacy_file_reads_do_not_wait_for_policy_io() {
        use crate::files_in_workspace::get_file_text_from_memory_or_disk_for_model_context;

        let gcx = crate::global_context::tests::make_test_gcx().await;
        let policy = refact_privacy::parse_policy_yaml("blocked: ['**/blocked.txt']\n").unwrap();
        save_privacy_policy(gcx.clone(), policy.clone())
            .await
            .unwrap();
        *gcx.privacy_settings.write().unwrap() = Arc::new(legacy_settings(&policy, 0));
        let ordinary = gcx.cache_dir.join("ordinary.txt");
        let blocked = gcx.cache_dir.join("blocked.txt");
        tokio::fs::write(&ordinary, "ordinary content")
            .await
            .unwrap();
        tokio::fs::write(&blocked, "blocked content").await.unwrap();
        let _held = gcx.privacy_policy_io.lock().await;
        let (ordinary, blocked) = tokio::time::timeout(Duration::from_millis(100), async {
            tokio::join!(
                get_file_text_from_memory_or_disk_for_model_context(gcx.clone(), &ordinary),
                get_file_text_from_memory_or_disk_for_model_context(gcx.clone(), &blocked),
            )
        })
        .await
        .expect("file reads must not wait for privacy policy I/O");
        assert_eq!(ordinary.unwrap(), "ordinary content");
        assert!(blocked.unwrap_err().contains("privacy"));
    }

    #[tokio::test]
    async fn committed_privacy_mcp_catalog_does_not_wait_for_policy_io() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let policy = refact_privacy::parse_policy_yaml("blocked: ['**/blocked.txt']\n").unwrap();
        save_privacy_policy(gcx.clone(), policy.clone())
            .await
            .unwrap();
        *gcx.privacy_settings.write().unwrap() = Arc::new(legacy_settings(&policy, 0));
        let _held = gcx.privacy_policy_io.lock().await;
        let installed = tokio::time::timeout(
            Duration::from_millis(100),
            crate::tools::tools_list::tool_access_policy(gcx.clone()),
        )
        .await
        .expect("MCP catalog must not wait for privacy policy I/O");
        assert_eq!(*installed.unwrap(), policy);
    }

    async fn privacy_registry_fixture() -> (
        Arc<GlobalContext>,
        refact_worktrees::service::WorktreeService,
        PathBuf,
    ) {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let source = gcx.cache_dir.join("source");
        std::fs::create_dir(&source).unwrap();
        for args in [
            &["init", "-b", "main"][..],
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "--allow-empty",
                "-m",
                "initial",
            ],
        ] {
            assert!(std::process::Command::new("git")
                .args(args)
                .current_dir(&source)
                .status()
                .unwrap()
                .success());
        }
        let service = refact_worktrees::service::WorktreeService::new_async(
            gcx.cache_dir.clone(),
            source.clone(),
        )
        .await
        .unwrap();
        (gcx, service, source)
    }

    async fn create_privacy_fixture_worktree(
        service: &refact_worktrees::service::WorktreeService,
    ) -> PathBuf {
        use refact_worktrees::types::CreateWorktreeRequest;
        service
            .create_worktree(CreateWorktreeRequest {
                kind: Some("chat".into()),
                ..Default::default()
            })
            .await
            .unwrap()
            .worktree
            .meta
            .root
    }

    #[tokio::test]
    async fn privacy_startup_ignores_stray_worktree_entries() {
        let (gcx, service, _) = privacy_registry_fixture().await;
        let root = create_privacy_fixture_worktree(&service).await;
        std::fs::write(gcx.cache_dir.join("worktrees/.DS_Store"), "stray").unwrap();
        initialize_privacy(gcx.clone())
            .await
            .expect("stray files must not stop startup");
        let snapshot = filename_filter::committed(&gcx).unwrap();
        assert!(snapshot
            .mappings()
            .iter()
            .any(|mapping| mapping.root == root));
    }

    #[tokio::test]
    async fn privacy_startup_isolates_a_corrupt_worktree_project() {
        let (gcx, service, _) = privacy_registry_fixture().await;
        let good = create_privacy_fixture_worktree(&service).await;
        let bad = gcx.cache_dir.join("worktrees").join("a".repeat(16));
        std::fs::create_dir(&bad).unwrap();
        std::fs::write(bad.join("index.json"), "{").unwrap();
        initialize_privacy(gcx.clone())
            .await
            .expect("one corrupt project must not stop startup");
        assert!(filename_filter::committed(&gcx)
            .unwrap()
            .mappings()
            .iter()
            .any(|m| m.root == good));
        // A corrupt registry cannot authorize checkout use, but must not make an
        // ordinary historical filename unauditable. Ordinary rules still apply.
        let destination = records::provider_destination("test/model");
        let history = bad.join("checkout/config/secret.txt");
        filename_filter::check_paths(&gcx, &destination, [history.as_path()]).unwrap();
        save_privacy_policy(
            gcx.clone(),
            PrivacyPolicy {
                blocked: vec!["secret.txt".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            filename_filter::check_paths(&gcx, &destination, [history.as_path()]),
            Err(filename_filter::PathCheckError::Denied(_))
        ));
    }

    #[tokio::test]
    async fn invalid_registry_identity_keeps_committed_alias_denial() {
        let (gcx, service, source) = privacy_registry_fixture().await;
        let root = create_privacy_fixture_worktree(&service).await;
        let source_path = source.join("config/secret.txt");
        save_privacy_policy(
            gcx.clone(),
            PrivacyPolicy {
                blocked: vec![source_path.to_string_lossy().into_owned()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let index = root.parent().unwrap().join("index.json");
        let mut registry: refact_worktrees::types::WorktreeRegistry =
            serde_json::from_slice(&std::fs::read(&index).unwrap()).unwrap();
        registry.records[0].meta.root = source.clone();
        std::fs::write(index, serde_json::to_vec(&registry).unwrap()).unwrap();
        refresh_committed_policy(gcx.clone()).await;
        assert!(matches!(
            filename_filter::check_paths(
                &gcx,
                &records::provider_destination("test/model"),
                [&*root.join("config/secret.txt")]
            ),
            Err(filename_filter::PathCheckError::Denied(_))
        ));
    }

    #[tokio::test]
    async fn privacy_signal_observers_see_the_committed_policy() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let (tx, rx) = std::sync::mpsc::channel();
        crate::event_bus_core::signals::state::ON_PRIVACY_CHANGED.with(|slot| {
            let gcx = gcx.clone();
            *slot.borrow_mut() = Some(Box::new(move || {
                tx.send(filename_filter::policy(&gcx).unwrap().blocked.clone())
                    .unwrap();
            }));
        });
        save_privacy_policy(
            gcx,
            PrivacyPolicy {
                blocked: vec!["secret.txt".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(rx.try_recv().unwrap(), ["secret.txt"]);
    }

    #[tokio::test]
    async fn worktree_publication_does_not_wait_for_policy_io() {
        let (gcx, service, source) = privacy_registry_fixture().await;
        initialize_privacy(gcx.clone()).await.unwrap();
        let _held = gcx.privacy_policy_io.lock().await;
        let root = tokio::time::timeout(
            Duration::from_secs(5),
            create_privacy_fixture_worktree(&service),
        )
        .await
        .unwrap();
        assert!(filename_filter::committed(&gcx)
            .unwrap()
            .mappings()
            .iter()
            .any(|mapping| mapping.root == root && mapping.source_root == source));
    }

    #[tokio::test]
    async fn unreadable_project_retains_global_privacy_contribution() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let root = gcx.cache_dir.join("project");
        let other = gcx.cache_dir.join("other");
        let secret = other.join("secret.txt");
        std::fs::create_dir_all(root.join(".refact")).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let policy = root.join(".refact/privacy.yaml");
        std::fs::write(
            &policy,
            format!(
                "blocked: [{}]\ntool_access:\n  providers:\n    test:\n      mcp: []\n",
                secret.display()
            ),
        )
        .unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root, other];
        reload_privacy(gcx.clone()).await.unwrap();
        std::fs::write(&policy, "privacy_rules: [").unwrap();
        reload_privacy(gcx.clone()).await.unwrap();
        assert!(
            !crate::tools::tools_list::mcp_config_allowed_for_model(
                gcx.clone(),
                "test/model",
                "mcp_http_test.yaml",
            )
            .await
        );
        assert!(matches!(
            filename_filter::check_paths(
                &gcx,
                &records::provider_destination("test/model"),
                [secret.as_path()]
            ),
            Err(filename_filter::PathCheckError::Denied(_))
        ));
    }

    #[tokio::test]
    async fn corrupted_project_retains_legacy_rm_and_create_denials() {
        use crate::tools::tools_description::Tool;
        use serde_json::json;
        use std::collections::HashMap;

        let gcx = crate::global_context::tests::make_test_gcx().await;
        let root = gcx.cache_dir.join("project");
        let existing = root.join("private.txt");
        let missing = root.join("private-new.txt");
        let policy = root.join(".refact/privacy.yaml");
        write_privacy_file(&policy, "blocked: [private.txt, private-new.txt]\n")
            .await
            .unwrap();
        std::fs::write(&existing, "private fixture").unwrap();
        assert!(change_workspace_roots(&gcx, |roots| {
            roots.push(root.clone());
            true
        })
        .await
        .unwrap());
        std::fs::write(&policy, "privacy_rules: [").unwrap();
        reload_privacy(gcx.clone()).await.unwrap();
        let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
        let ccx = Arc::new(tokio::sync::Mutex::new(
            crate::at_commands::at_commands::AtCommandsContext::new_from_app(
                app,
                8192,
                10,
                false,
                vec![],
                "legacy-corrupt-project".into(),
                None,
                "test/model".into(),
                None,
                None,
            )
            .await,
        ));
        let rm_args = HashMap::from([
            ("path".into(), json!(existing)),
            ("dry_run".into(), json!(true)),
        ]);
        let rm = crate::tools::tool_rm::ToolRm {
            config_path: String::new(),
        }
        .tool_execute(ccx, &"rm".into(), &rm_args)
        .await;
        assert!(
            matches!(rm, Err(error) if error.contains("Blocked")),
            "expected rm privacy denial"
        );
        let args = HashMap::from([
            ("path".into(), json!(missing)),
            ("content".into(), json!("fixture")),
        ]);
        let create = crate::tools::file_edit::tool_create_textdoc::tool_create_text_doc_exec(
            gcx, &args, true, None, None,
        )
        .await;
        assert!(
            matches!(create, Err(error) if error.to_lowercase().contains("privacy")),
            "expected create privacy denial"
        );
        assert_eq!(
            std::fs::read_to_string(existing).unwrap(),
            "private fixture"
        );
        assert!(!missing.exists());
    }

    #[tokio::test]
    async fn cold_corrupt_project_refuses_pathless_authority() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let root = gcx.cache_dir.join("project");
        std::fs::create_dir_all(root.join(".refact")).unwrap();
        std::fs::write(root.join(".refact/privacy.yaml"), "privacy_rules: [").unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
        reload_privacy(gcx.clone()).await.unwrap();
        let destination = records::provider_destination("test/model");
        assert!(matches!(
            filename_filter::check_paths(&gcx, &destination, [&*root.join("notes.txt")]),
            Err(filename_filter::PathCheckError::Refused(_))
        ));
        assert!(
            !crate::tools::tools_list::mcp_config_allowed_for_model(
                gcx.clone(),
                "test/model",
                "mcp_http_test.yaml",
            )
            .await
        );
    }

    #[tokio::test]
    async fn workspace_add_publishes_privacy_before_the_root() {
        use crate::python_tool::workspace::arm_pause;
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let root = gcx.cache_dir.join("private-workspace");
        let policy_path = root.join(".refact/privacy.yaml");
        write_privacy_file(&policy_path, "blocked: [secret.txt]\n")
            .await
            .unwrap();
        let paused = arm_pause(&gcx.config_dir, "before_workspace_privacy_publish");
        let mut add = tokio_util::task::AbortOnDropHandle::new(tokio::spawn({
            let gcx = gcx.clone();
            let root = root.clone();
            async move { crate::files_in_workspace::add_folder(gcx, &root).await }
        }));
        tokio::select! {
            _ = paused.reached() => {},
            result = &mut add => {
                result.unwrap();
                assert!(!gcx.documents_state.workspace_folders.lock().unwrap().contains(&root),
                    "workspace add completed with a visible root before publishing its privacy");
                panic!("workspace add returned without reaching privacy publication");
            }
        }
        assert!(!gcx
            .documents_state
            .workspace_folders
            .lock()
            .unwrap()
            .contains(&root));
        paused.release();
        add.await.unwrap();
        assert!(gcx
            .documents_state
            .workspace_folders
            .lock()
            .unwrap()
            .contains(&root));
        assert!(matches!(
            filename_filter::check_paths(
                &gcx,
                &records::provider_destination("test/model"),
                [&*root.join("secret.txt")]
            ),
            Err(filename_filter::PathCheckError::Denied(_))
        ));
    }

    #[tokio::test]
    async fn newly_registered_worktree_has_source_filename_rules_before_return() {
        let (gcx, service, source) = privacy_registry_fixture().await;
        initialize_privacy(gcx.clone()).await.unwrap();
        let policy = refact_privacy::parse_policy_yaml(&format!(
            "blocked: [{}]\n",
            source.join("config/secret.txt").display()
        ))
        .unwrap();
        save_privacy_policy(gcx.clone(), policy).await.unwrap();
        let root = create_privacy_fixture_worktree(&service).await;
        assert!(matches!(
            filename_filter::check_paths(
                &gcx,
                &records::provider_destination("test/model"),
                [&*root.join("config/secret.txt")]
            ),
            Err(filename_filter::PathCheckError::Denied(_))
        ));
    }

    #[tokio::test]
    async fn corrupt_registry_keeps_committed_alias_and_source_project_policy() {
        let (gcx, service, source) = privacy_registry_fixture().await;
        let root = create_privacy_fixture_worktree(&service).await;
        std::fs::create_dir_all(source.join(".refact")).unwrap();
        std::fs::write(
            source.join(".refact/privacy.yaml"),
            "blocked: [project-secret.txt]\n",
        )
        .unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
        let policy = refact_privacy::parse_policy_yaml(&format!(
            "blocked: [{}]\n",
            root.join("alias-secret.txt").display()
        ))
        .unwrap();
        save_privacy_policy(gcx.clone(), policy).await.unwrap();
        let destination = records::provider_destination("test/model");
        let denied = |path: &Path| {
            matches!(
                filename_filter::check_paths(&gcx, &destination, [path]),
                Err(filename_filter::PathCheckError::Denied(_))
            )
        };
        let alias = source.join("alias-secret.txt");
        let project = source.join("project-secret.txt");
        assert!(denied(&alias) && denied(&project));
        std::fs::write(root.parent().unwrap().join("index.json"), "{").unwrap();
        refresh_committed_policy(gcx.clone()).await;
        assert!(denied(&alias), "corrupt registry lost the committed alias");
        assert!(
            denied(&project),
            "corrupt registry lost the source project policy"
        );
    }

    #[tokio::test]
    async fn foreign_worktree_audit_uses_committed_source_without_registry_io() {
        let (gcx, service, source) = privacy_registry_fixture().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![source.clone()];
        let path = source.join("config/secret.txt");
        save_privacy_policy(
            gcx.clone(),
            PrivacyPolicy {
                blocked: vec![
                    path.to_string_lossy().into_owned(),
                    "nested/*.private".into(),
                ],
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let prior = filename_filter::committed(&gcx).unwrap();
        let root = create_privacy_fixture_worktree(&service).await;
        let alias = root.join("config/secret.txt");
        let destination = records::provider_destination("test/model");
        let allowed = root.join("ordinary.txt");
        assert!(filename_filter::check_paths(&gcx, &destination, [allowed.as_path()]).is_ok());
        assert!(matches!(
            filename_filter::check_paths(&gcx, &destination, [alias.as_path()]),
            Err(filename_filter::PathCheckError::Denied(_))
        ));
        let relative = root.join("nested/secret.private");
        assert!(matches!(
            filename_filter::check_paths(&gcx, &destination, [relative.as_path()]),
            Err(filename_filter::PathCheckError::Denied(_))
        ));
        assert_eq!(
            filename_filter::committed(&gcx).unwrap().mappings(),
            prior.mappings()
        );
        refresh_committed_policy(gcx.clone()).await;
        let current = filename_filter::committed(&gcx).unwrap();
        assert!(Arc::ptr_eq(&prior.policy, &current.policy));
        assert!(matches!(
            filename_filter::check_paths(&gcx, &destination, [alias.as_path()]),
            Err(filename_filter::PathCheckError::Denied(_))
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn foreign_checkout_alias_tracks_source_symlink_under_a_symlinked_cache() {
        // Only `linked-cache` is a symlink here; the rest is spelled canonically, like the
        // workspace roots production stores.
        let temp = crate::test_paths::tempdir();
        let physical = temp.path().join("cache");
        let lexical = temp.path().join("linked-cache");
        std::fs::create_dir(&physical).unwrap();
        std::os::unix::fs::symlink(&physical, &lexical).unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            lexical,
            temp.path().join("config"),
        )
        .await;
        let source = temp.path().join("source");
        std::fs::create_dir(&source).unwrap();
        let allowed = source.join("ordinary.txt");
        let blocked = source.join("secret.txt");
        std::fs::write(&allowed, "ordinary").unwrap();
        std::fs::write(&blocked, "secret").unwrap();
        let link = source.join("link.txt");
        std::os::unix::fs::symlink(&allowed, &link).unwrap();
        change_workspace_roots(&gcx, |roots| {
            roots.push(source.clone());
            true
        })
        .await
        .unwrap();
        save_privacy_policy(
            gcx.clone(),
            PrivacyPolicy {
                blocked: vec![
                    blocked.to_string_lossy().into_owned(),
                    "nested/*.private".into(),
                ],
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let hash = refact_worktrees::service::project_hash_for_path(&source);
        let project = physical.join("worktrees").join(hash);
        let historical = project.join("deleted/link.txt");
        let invalid_id = project.join("not.a.checkout/nested/test.private");
        let valid_id = project.join("deleted/nested/test.private");
        let destination = records::provider_destination("test/model");
        let audit = |file: &Path| filename_filter::check_paths(&gcx, &destination, [file]);
        audit(&historical).unwrap();
        audit(&invalid_id).unwrap();
        assert!(matches!(
            audit(&valid_id),
            Err(filename_filter::PathCheckError::Denied(_))
        ));
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&blocked, &link).unwrap();
        assert!(matches!(
            audit(&historical),
            Err(filename_filter::PathCheckError::Denied(_))
        ));
    }

    #[tokio::test]
    async fn a_live_workspace_checkout_requires_verified_source_policy() {
        let (gcx, service, source) = privacy_registry_fixture().await;
        let root = create_privacy_fixture_worktree(&service).await;
        let index = root.parent().unwrap().join("index.json");
        let saved = std::fs::read(&index).unwrap();
        write_privacy_file(
            &source.join(".refact/privacy.yaml"),
            "blocked: [private.txt]\n",
        )
        .await
        .unwrap();
        std::fs::write(&index, "{").unwrap();
        save_privacy_policy(
            gcx.clone(),
            PrivacyPolicy {
                enabled: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        // Admitted, but an unverifiable checkout is never judged as an ordinary workspace.
        assert!(change_workspace_roots(&gcx, |roots| {
            roots.push(root.clone());
            true
        })
        .await
        .unwrap());
        let destination = records::provider_destination("test/model");
        let audit =
            || filename_filter::check_paths(&gcx, &destination, [&*root.join("private.txt")]);
        assert!(matches!(
            audit(),
            Err(filename_filter::PathCheckError::Refused(_))
        ));
        std::fs::write(&index, saved).unwrap();
        refresh_committed_policy(gcx.clone()).await;
        assert!(matches!(
            audit(),
            Err(filename_filter::PathCheckError::Denied(_))
        ));
    }

    #[tokio::test]
    async fn foreign_checkout_is_published_when_registry_reader_returns_it() {
        let (gcx, service, source) = privacy_registry_fixture().await;
        // Simulate a second process: write before installing the local observer.
        let root = create_privacy_fixture_worktree(&service).await;
        let index = root.parent().unwrap().join("index.json");
        let hidden = index.with_extension("foreign-fixture");
        std::fs::rename(&index, &hidden).unwrap();
        initialize_privacy(gcx.clone()).await.unwrap();
        assert!(filename_filter::committed(&gcx)
            .unwrap()
            .mappings()
            .is_empty());
        std::fs::rename(&hidden, &index).unwrap();

        let registry = service.load_registry().await.unwrap();
        assert_eq!(registry.records[0].meta.root, root);
        assert!(filename_filter::committed(&gcx)
            .unwrap()
            .mappings()
            .iter()
            .any(|mapping| mapping.root == root && mapping.source_root == source));
    }

    #[tokio::test]
    async fn committed_policy_load_error_refuses_file_reads_and_mcp() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let path = gcx.cache_dir.join("ordinary.txt");
        tokio::fs::write(&path, "not available for this turn")
            .await
            .unwrap();
        write_privacy_file(&gcx.config_dir.join("privacy.yaml"), "privacy_rules: [")
            .await
            .unwrap();
        reload_privacy(gcx.clone()).await.unwrap();
        assert!(
            crate::files_in_workspace::get_file_text_from_memory_or_disk_for_model_context(
                gcx.clone(),
                &path,
            )
            .await
            .unwrap_err()
            .contains("privacy")
        );
        assert!(
            !crate::tools::tools_list::mcp_config_allowed_for_model(
                gcx.clone(),
                "test/model",
                "mcp_http_test.yaml",
            )
            .await
        );
    }

    async fn wait_for_blocked_rules(gcx: &GlobalContext, expected: &[&str]) {
        let mut changed = crate::event_bus_core::signals::state::PRIVACY_CHANGED.subscribe();
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                {
                    let installed = gcx.privacy_policy_load.read().unwrap();
                    if installed.error.is_none()
                        && installed
                            .policy
                            .blocked
                            .iter()
                            .map(String::as_str)
                            .eq(expected.iter().copied())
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
        write_privacy_file(
            &project.join(".refact/privacy.yaml"),
            "blocked: [project.txt]\n",
        )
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
        assert_eq!(
            legacy.loaded_ts, 0,
            "the worker must not extend foreground freshness"
        );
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
        let before = reload_privacy(gcx.clone()).await.unwrap();
        assert_eq!(before.privacy_rules.blocked, ["global.txt"]);
        let generation = gcx.tool_catalog_generations.privacy.load(Ordering::Acquire);
        let destination = records::provider_destination("test/model");
        let audit =
            |path: &str| filename_filter::check_paths(&gcx, &destination, [Path::new(path)]);

        set_root(&first);
        let pause = arm_pause(&gcx.config_dir, "privacy_foreground_loaded");
        let load =
            tokio_util::task::AbortOnDropHandle::new(tokio::spawn(reload_privacy(gcx.clone())));
        pause.reached().await;
        set_root(&second);
        assert!(audit("first.txt").is_ok());
        assert!(audit("second.txt").is_ok());
        pause.release();

        let result = tokio::time::timeout(Duration::from_secs(5), load)
            .await
            .expect("reload must not wait for another refresh")
            .unwrap()
            .unwrap();
        assert_eq!(result.privacy_rules.blocked, ["global.txt", "second.txt"]);
        assert!(audit("first.txt").is_ok());
        assert!(matches!(
            audit("second.txt"),
            Err(filename_filter::PathCheckError::Denied(_))
        ));
        assert_eq!(
            gcx.tool_catalog_generations.privacy.load(Ordering::Acquire),
            generation + 1
        );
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
        let initial = reload_privacy(gcx.clone()).await.unwrap();
        assert_eq!(initial.privacy_rules.blocked, ["global.txt", "initial.txt"]);
        write_privacy_file(&policy, "blocked: [initial.txt, restricted.txt]\n")
            .await
            .unwrap();

        let pause = arm_pause(&gcx.config_dir, "privacy_foreground_loaded");
        let mut reload = std::pin::pin!(reload_privacy(gcx.clone()));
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
            .expect("reload must complete after the overlapping reader leaves")
            .unwrap();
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
        let explicit = AbortOnDropHandle::new(tokio::spawn(reload_privacy(gcx.clone())));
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
            .unwrap()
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
        write_privacy_file(
            &gcx.config_dir.join("privacy.yaml"),
            "blocked: [global.txt]\n",
        )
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
        assert!(gcx
            .privacy_policy_load
            .read()
            .unwrap()
            .source_paths
            .is_empty());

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
        tokio::time::timeout(
            Duration::from_secs(5),
            save_privacy_policy(gcx.clone(), saved.clone()),
        )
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
        reload_privacy(gcx.clone()).await.unwrap();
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
            ..Default::default()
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
            ..Default::default()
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
            generation + 3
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
