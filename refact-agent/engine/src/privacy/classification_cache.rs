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
}

impl PartialEq for PrivacyKey {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.policy, &other.policy)
            && self.workspaces == other.workspaces
            && self.base == other.base
            && self.epoch == other.epoch
            && Arc::ptr_eq(&self.mappings, &other.mappings)
    }
}
impl Eq for PrivacyKey {}

impl PrivacyKey {
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
}

pub fn privacy_key(gcx: &GlobalContext) -> Result<PrivacyKey, String> {
    let load = gcx
        .privacy_policy_load
        .read()
        .map_err(|_| "privacy policy unavailable")?;
    if load.error.is_some() {
        return Err("privacy policy unavailable".into());
    }
    Ok(PrivacyKey {
        policy: load.policy.clone(),
        workspaces: gcx
            .documents_state
            .workspace_folders
            .lock()
            .map_err(|_| "privacy workspace unavailable")?
            .clone(),
        base: std::env::current_dir().map_err(|_| "privacy base unavailable")?,
        epoch: gcx.privacy_classification.epoch.load(Ordering::SeqCst),
        mappings: registered_worktree_path_mappings(&gcx.cache_dir),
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
}

#[derive(Default)]
pub struct ClassificationCache {
    epoch: AtomicU64,
    publication: RwLock<()>,
    compiled: Mutex<Option<CompiledPolicyEntry>>,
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
    _policy: RwLockReadGuard<'a, refact_privacy::PolicyLoad>,
    _workspaces: MutexGuard<'a, Vec<PathBuf>>,
    _epoch: RwLockReadGuard<'a, ()>,
    _registry: tokio::sync::RwLockReadGuard<'a, ()>,
}

impl ClearanceStamp {
    pub(crate) fn capture(gcx: &GlobalContext) -> Result<Self, String> {
        let registry = refact_worktrees::service::registry_revision(&gcx.cache_dir);
        let key = privacy_key(gcx)?;
        if registry.try_read_current().is_none() {
            return Err(refact_privacy::gate::PRIVACY_CONTEXT_CHANGED.into());
        }
        Ok(Self {
            key,
            registry,
        })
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

    pub(crate) fn try_commit_scope<'a>(
        &'a self,
        gcx: &'a GlobalContext,
    ) -> Option<ClearanceScope<'a>> {
        let policy = gcx.privacy_policy_load.try_read().ok()?;
        let workspaces = gcx.documents_state.workspace_folders.try_lock().ok()?;
        let epoch = gcx.privacy_classification.publication.try_read().ok()?;
        let registry = self.registry.try_read_current()?;
        if policy.error.is_some()
            || !Arc::ptr_eq(&policy.policy, &self.key.policy)
            || *workspaces != self.key.workspaces
            || gcx.privacy_classification.epoch.load(Ordering::SeqCst) != self.key.epoch
        {
            return None;
        }
        Some(ClearanceScope {
            _policy: policy,
            _workspaces: workspaces,
            _epoch: epoch,
            _registry: registry,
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
