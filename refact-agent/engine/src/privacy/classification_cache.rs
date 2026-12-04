use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard};

use crate::files_correction::{registered_worktree_path_mappings, WorktreePathMappings};
use crate::global_context::GlobalContext;

#[derive(Clone, Debug)]
pub struct PrivacyKey {
    policy: Arc<refact_privacy::PrivacyPolicy>,
    workspaces: Vec<PathBuf>,
    base: PathBuf,
    epoch: u64,
    mappings: WorktreePathMappings,
    filename_workspace_generation: Option<u64>,
}

impl PartialEq for PrivacyKey {
    fn eq(&self, other: &Self) -> bool {
        self.same_filename_inputs(other) && self.epoch == other.epoch
    }
}
impl Eq for PrivacyKey {}

impl PrivacyKey {
    fn same_filename_inputs(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.policy, &other.policy)
            && self.workspaces == other.workspaces
            && self.base == other.base
            && Arc::ptr_eq(&self.mappings, &other.mappings)
            && self.filename_workspace_generation == other.filename_workspace_generation
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }
}

pub fn privacy_key(gcx: &GlobalContext) -> Result<PrivacyKey, String> {
    capture_key(gcx, false)
}

fn capture_key(gcx: &GlobalContext, filename_only: bool) -> Result<PrivacyKey, String> {
    let load = gcx
        .privacy_policy_load
        .read()
        .map_err(|_| "privacy policy unavailable")?;
    if load.error.is_some() {
        return Err("privacy policy unavailable".into());
    }
    let policy = load.policy.clone();
    let roots = gcx
        .documents_state
        .workspace_folders
        .lock()
        .map_err(|_| "privacy workspace unavailable")?;
    let workspaces = roots.clone();
    let filename_workspace_generation = filename_only.then(|| gcx.client_state.workspace_generation());
    let base = std::env::current_dir().map_err(|_| "privacy base unavailable")?;
    let epoch = gcx.privacy_classification.epoch.load(Ordering::SeqCst);
    if filename_only {
        drop(roots);
        drop(load);
    }
    Ok(PrivacyKey {
        policy,
        workspaces,
        base,
        epoch,
        mappings: registered_worktree_path_mappings(&gcx.cache_dir),
        filename_workspace_generation,
    })
}

pub fn invalidate(gcx: &GlobalContext) {
    let _write = gcx
        .privacy_classification
        .publication
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    gcx.privacy_classification
        .epoch
        .fetch_add(1, Ordering::SeqCst);
    gcx.tool_catalog_generations.notify_result_authority_changed();
}

#[derive(Default)]
pub struct ClassificationCache {
    epoch: AtomicU64,
    publication: RwLock<()>,
    compiled: Mutex<Option<CompiledPolicyEntry>>,
}

#[cfg(test)]
impl ClassificationCache {
    pub(crate) fn hold_publication_for_test(&self) -> std::sync::RwLockWriteGuard<'_, ()> {
        self.publication.try_write().expect("privacy publication is unheld")
    }
}

type CompiledPolicyEntry = (
    Arc<refact_privacy::PrivacyPolicy>,
    Arc<refact_privacy::CompiledPolicy>,
    String,
);

/// Capture before doing the blocking audit, then fence its synchronous consumer.
pub(crate) struct ClearanceStamp {
    key: PrivacyKey,
    registry: refact_worktrees::service::RegistryRevision,
}

pub(crate) struct ClearanceScope<'a> {
    _inputs: FilenameInputsGuard<'a>,
    _epoch: RwLockReadGuard<'a, ()>,
}

struct FilenameInputsGuard<'a> {
    _policy: RwLockReadGuard<'a, refact_privacy::PolicyLoad>,
    _workspaces: MutexGuard<'a, Vec<PathBuf>>,
    _registry: tokio::sync::RwLockReadGuard<'a, ()>,
}

impl ClearanceStamp {
    pub(crate) fn capture(gcx: &GlobalContext) -> Result<Self, String> {
        Self::capture_for(gcx, false)
    }

    pub(crate) fn capture_filename(gcx: &GlobalContext) -> Result<Self, String> {
        Self::capture_for(gcx, true)
    }

    fn capture_for(gcx: &GlobalContext, filename_only: bool) -> Result<Self, String> {
        let registry = refact_worktrees::service::registry_revision(&gcx.cache_dir);
        let key = capture_key(gcx, filename_only)?;
        if registry.try_read_current().is_none() {
            return Err(refact_privacy::gate::PRIVACY_CONTEXT_CHANGED.into());
        }
        Ok(Self {
            key,
            registry,
        })
    }

    pub(crate) fn policy(&self) -> &Arc<refact_privacy::PrivacyPolicy> {
        &self.key.policy
    }

    pub(crate) fn mappings(&self) -> &WorktreePathMappings {
        &self.key.mappings
    }

    pub(crate) fn workspaces(&self) -> &[PathBuf] {
        &self.key.workspaces
    }

    pub(crate) fn finish_audit(&self, gcx: &GlobalContext) -> Result<(), String> {
        if privacy_key(gcx)? != self.key || self.try_commit_scope(gcx).is_none() {
            return Err(refact_privacy::gate::PRIVACY_CONTEXT_CHANGED.into());
        }
        Ok(())
    }

    pub(crate) fn finish_filename_audit(&self, gcx: &GlobalContext) -> Result<(), String> {
        if !self.key.same_filename_inputs(&capture_key(gcx, true)?)
            || self.try_lock_filename_inputs(gcx).is_none()
        {
            return Err(refact_privacy::gate::PRIVACY_CONTEXT_CHANGED.into());
        }
        Ok(())
    }

    fn try_lock_filename_inputs<'a>(
        &'a self,
        gcx: &'a GlobalContext,
    ) -> Option<FilenameInputsGuard<'a>> {
        let policy = gcx.privacy_policy_load.try_read().ok()?;
        let workspaces = gcx.documents_state.workspace_folders.try_lock().ok()?;
        let registry = self.registry.try_read_current()?;
        if policy.error.is_some()
            || !Arc::ptr_eq(&policy.policy, &self.key.policy)
            || *workspaces != self.key.workspaces
            || self.key.filename_workspace_generation
                .is_some_and(|generation| gcx.client_state.workspace_generation() != generation)
        {
            return None;
        }
        Some(FilenameInputsGuard {
            _policy: policy,
            _workspaces: workspaces,
            _registry: registry,
        })
    }

    /// Whether a writer currently holds one of this stamp's commit fences.
    pub(crate) fn scope_busy(&self, gcx: &GlobalContext) -> bool {
        use std::sync::TryLockError::WouldBlock;
        matches!(gcx.privacy_policy_load.try_read(), Err(WouldBlock))
            || matches!(
                gcx.documents_state.workspace_folders.try_lock(),
                Err(WouldBlock)
            )
            || self.registry.try_read_current().is_none()
            || matches!(
                gcx.privacy_classification.publication.try_read(),
                Err(WouldBlock)
            )
    }

    pub(crate) fn try_commit_scope<'a>(
        &'a self,
        gcx: &'a GlobalContext,
    ) -> Option<ClearanceScope<'a>> {
        let inputs = self.try_lock_filename_inputs(gcx)?;
        let epoch = gcx.privacy_classification.publication.try_read().ok()?;
        if gcx.privacy_classification.epoch.load(Ordering::SeqCst) != self.key.epoch {
            return None;
        }
        Some(ClearanceScope {
            _inputs: inputs,
            _epoch: epoch,
        })
    }
}

pub(crate) struct Snapshot {
    key: PrivacyKey,
    pub(crate) compiled: Arc<refact_privacy::CompiledPolicy>,
    fingerprint: String,
    pub(crate) mappings: WorktreePathMappings,
}

pub(crate) fn snapshot(gcx: &GlobalContext) -> Result<Snapshot, String> {
    let key = privacy_key(gcx)?;
    let (compiled, fingerprint) = {
        let mut cached = gcx
            .privacy_classification
            .compiled
            .lock()
            .map_err(|_| "privacy policy cache unavailable")?;
        if let Some((_, compiled, fingerprint)) = cached
            .as_ref()
            .filter(|(policy, _, _)| Arc::ptr_eq(policy, &key.policy))
        {
            (compiled.clone(), fingerprint.clone())
        } else {
            let compiled = Arc::new(
                key.policy
                    .compile()
                    .map_err(|error| format!("privacy policy failed to compile: {error}"))?,
            );
            let policy = serde_json::to_string(key.policy.as_ref())
                .map_err(|_| "privacy policy unavailable")?;
            let fingerprint = crate::file_activity::digest_of(&policy);
            *cached = Some((key.policy.clone(), compiled.clone(), fingerprint.clone()));
            (compiled, fingerprint)
        }
    };
    let snapshot = Snapshot {
        mappings: key.mappings.clone(),
        key,
        compiled,
        fingerprint,
    };
    snapshot.finish(gcx)?;
    Ok(snapshot)
}

pub fn policy_fingerprint(gcx: &GlobalContext) -> Result<String, String> {
    Ok(snapshot(gcx)?.fingerprint.clone())
}

impl Snapshot {
    pub(crate) fn finish(&self, gcx: &GlobalContext) -> Result<(), String> {
        if privacy_key(gcx)? != self.key {
            return Err(refact_privacy::gate::PRIVACY_CONTEXT_CHANGED.into());
        }
        Ok(())
    }

    pub(crate) fn classify_for_read_admission(
        &self,
        gcx: &GlobalContext,
        path: &Path,
    ) -> refact_privacy::Zone {
        let workspaces = &self.key.workspaces;
        let candidates = super::records::record_path_candidates_with_workspaces(
            gcx,
            path,
            &self.mappings,
            workspaces,
        );
        self.compiled.strictest_zone_for_paths_with_roots(
            candidates,
            super::records::privacy_roots_with_workspaces(workspaces, &self.mappings),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::privacy::filename_filter::{check_paths, PathCheckError};

    #[tokio::test]
    async fn filename_filter_is_independent_of_classification_publication() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let destination = crate::privacy::records::provider_destination("test/model");
        let path = gcx.cache_dir.join("not-for-provider.txt");
        let credentials = gcx.config_dir.join("secrets.yaml");
        let set_enabled = |enabled| {
            gcx.privacy_policy_load.write().unwrap().policy =
                Arc::new(refact_privacy::PrivacyPolicy {
                    enabled: Some(enabled),
                    blocked: vec!["**/not-for-provider.txt".into()],
                    ..Default::default()
                });
        };
        set_enabled(false);
        {
            let _publication = gcx.privacy_classification.publication.write().unwrap();
            check_paths(&gcx, &destination, [path.as_path()]).unwrap();
            assert!(matches!(
                check_paths(&gcx, &destination, [credentials.as_path()]),
                Err(PathCheckError::Denied(message)) if message == "privacy level Blocked",
            ));
            assert!(matches!(
                check_paths(&gcx, &destination, [Path::new("")]),
                Err(PathCheckError::Denied(message)) if message == "An explicit filename is invalid.",
            ));
        }
        gcx.privacy_policy_load.write().unwrap().error = Some("invalid policy".into());
        assert!(matches!(
            check_paths(&gcx, &destination, [path.as_path()]),
            Err(PathCheckError::Unavailable(_)),
        ));
        gcx.privacy_policy_load.write().unwrap().error = None;
        set_enabled(true);
        let stamp = ClearanceStamp::capture(&gcx).unwrap();
        let publication = gcx.privacy_classification.publication.write().unwrap();
        assert!(stamp.try_commit_scope(&gcx).is_none());
        let ordinary = gcx.cache_dir.join("allowed.txt");
        check_paths(&gcx, &destination, [ordinary.as_path()]).unwrap();
        assert!(matches!(
            check_paths(&gcx, &destination, [path.as_path()]),
            Err(PathCheckError::Denied(message)) if message.starts_with("Filename privacy rules do not allow"),
        ));
        drop(publication);
        assert!(stamp.try_commit_scope(&gcx).is_some());
    }
}
