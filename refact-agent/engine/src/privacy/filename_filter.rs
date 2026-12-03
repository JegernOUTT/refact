use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, RwLockReadGuard, TryLockError};

use refact_core::chat_types::{ChatContent, ChatMessage};
use refact_privacy::{CompiledPolicy, Destination, DestinationId, PolicyLoad, PrivacyPolicy};

use crate::chat::types::ChatSession;
use crate::files_correction::WorktreePathMappings;
use crate::global_context::{GlobalContext, SharedGlobalContext};

const MAX_DECISIONS: usize = 8192;
const MAX_CACHED_PATH_BYTES: usize = 4096;
const POLICY_UNAVAILABLE: &str =
    "Filename privacy rules could not be loaded. Check Privacy settings.";

#[derive(Default)]
pub(crate) struct FilenameCache(Mutex<Option<Decisions>>);

struct Decisions {
    policy: Arc<PrivacyPolicy>,
    compiled: Arc<CompiledPolicy>,
    inputs: MatchingInputs,
    paths: HashMap<DecisionKey, bool>,
}

impl FilenameCache {
    fn try_access(&self) -> Result<Option<MutexGuard<'_, Option<Decisions>>>, PathCheckError> {
        match self.0.try_lock() {
            Ok(cache) => Ok(Some(cache)),
            Err(TryLockError::WouldBlock) if !self.0.is_poisoned() => Ok(None),
            Err(_) => {
                Err(PathCheckError::Unavailable(POLICY_UNAVAILABLE.into()))
            }
        }
    }
}

#[derive(PartialEq, Eq, Hash)]
struct DecisionKey {
    destination: DestinationId,
    candidates: Vec<OsString>,
}

#[derive(Clone, PartialEq, Eq)]
struct MatchingInputs {
    mappings: WorktreePathMappings,
    workspaces: Vec<PathBuf>,
    roots: Vec<PathBuf>,
}

impl MatchingInputs {
    fn new(mappings: WorktreePathMappings, workspaces: &[PathBuf]) -> Self {
        let mut workspaces = workspaces.to_vec();
        workspaces.sort();
        workspaces.dedup();
        let roots = super::records::privacy_roots_with_workspaces(&workspaces, &mappings);
        Self {
            mappings,
            workspaces,
            roots,
        }
    }
}

fn installed_policy(gcx: &GlobalContext) -> Result<RwLockReadGuard<'_, PolicyLoad>, String> {
    let load = gcx
        .privacy_policy_load
        .read()
        .map_err(|_| POLICY_UNAVAILABLE)?;
    if load.error.is_some() {
        return Err(POLICY_UNAVAILABLE.into());
    }
    Ok(load)
}

pub(crate) fn policy(gcx: &GlobalContext) -> Result<Arc<PrivacyPolicy>, String> {
    Ok(installed_policy(gcx)?.policy.clone())
}

pub(crate) fn is_enabled(gcx: &GlobalContext) -> bool {
    policy(gcx).map_or(true, |policy| policy.filename_filter_enabled())
}

#[derive(Debug)]
pub(crate) enum PathCheckError {
    Denied(String),
    Unavailable(String),
}

impl std::fmt::Display for PathCheckError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Denied(message) | Self::Unavailable(message) => formatter.write_str(message),
        }
    }
}

pub(crate) fn check_paths<'a>(
    gcx: &SharedGlobalContext,
    destination: &Destination,
    paths: impl IntoIterator<Item = &'a Path>,
) -> Result<(), PathCheckError> {
    check_paths_with_provenance(gcx, destination, paths, true)
}

pub(crate) fn check_paths_with_provenance<'a>(
    gcx: &SharedGlobalContext,
    destination: &Destination,
    paths: impl IntoIterator<Item = &'a Path>,
    known_provenance: bool,
) -> Result<(), PathCheckError> {
    let mut paths = paths.into_iter().peekable();
    if known_provenance && paths.peek().is_none() {
        return Ok(());
    }
    {
        let installed = installed_policy(gcx).map_err(PathCheckError::Unavailable)?;
        if !installed.policy.filename_filter_enabled() {
            return paths.try_for_each(|path| check_builtin_path(gcx, path));
        }
    }
    let stamp = super::classification_cache::ClearanceStamp::capture_filename(gcx)
        .map_err(PathCheckError::Unavailable)?;
    let policy = stamp.policy();
    if !known_provenance && policy.filename_filter_enabled() {
        return Err(PathCheckError::Denied("Source-path provenance is unavailable".into()));
    }
    let inputs = policy
        .filename_filter_enabled()
        .then(|| MatchingInputs::new(stamp.mappings().clone(), stamp.workspaces()));
    let mut compiled = None;
    let result = paths.try_for_each(|path| {
        check_builtin_path(gcx, path)?;
        if let Some(inputs) = &inputs {
            check(gcx, policy, inputs, &mut compiled, destination, path)?;
        }
        Ok(())
    });
    stamp
        .finish_filename_audit(gcx)
        .map_err(PathCheckError::Unavailable)?;
    result
}

fn check_builtin_path(gcx: &GlobalContext, path: &Path) -> Result<(), PathCheckError> {
    if path.as_os_str().is_empty() || path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(PathCheckError::Denied(
            "An explicit filename is invalid.".into(),
        ));
    }
    super::check_builtin_read_privacy(gcx, path).map_err(PathCheckError::Denied)
}

pub(crate) fn context_file_paths(messages: &[ChatMessage]) -> impl Iterator<Item = &Path> {
    messages
        .iter()
        .filter_map(|message| match &message.content {
            ChatContent::ContextFiles(files) => Some(files),
            _ => None,
        })
        .flatten()
        .map(|file| Path::new(&file.file_name))
}

pub(crate) fn check_path(
    gcx: &SharedGlobalContext,
    model: &str,
    path: &Path,
) -> Result<(), String> {
    check_paths(gcx, &super::records::provider_destination(model), [path])
        .map_err(|error| error.to_string())
}

fn check(
    gcx: &SharedGlobalContext,
    policy: &Arc<PrivacyPolicy>,
    inputs: &MatchingInputs,
    compiled: &mut Option<Arc<CompiledPolicy>>,
    destination: &Destination,
    path: &Path,
) -> Result<(), PathCheckError> {
    let candidates = super::records::record_path_candidates_with_workspaces(
        gcx,
        path,
        &inputs.mappings,
        &inputs.workspaces,
    );
    let key = DecisionKey {
        destination: destination.id.clone(),
        candidates: candidates
            .into_iter()
            .map(PathBuf::into_os_string)
            .collect(),
    };
    let memo = &gcx.filename_privacy;
    let cached = memo.try_access()?.and_then(|cache| {
        let cache = cache.as_ref().filter(|cache| Arc::ptr_eq(&cache.policy, policy))?;
        compiled.get_or_insert_with(|| cache.compiled.clone());
        (cache.inputs == *inputs).then(|| cache.paths.get(&key).copied()).flatten()
    });
    let allowed = if let Some(allowed) = cached {
        allowed
    } else {
        if compiled.is_none() {
            *compiled = Some(Arc::new(policy.compile()
                .map_err(|_| PathCheckError::Unavailable(POLICY_UNAVAILABLE.into()))?));
        }
        let compiled = compiled.as_ref().expect("compiled policy for this audit");
        let zone = compiled.strictest_zone_for_paths_with_roots(
            key.candidates.iter().map(Path::new),
            &inputs.roots,
        );
        let allowed = destination.matches_send_to(&zone.send_to);
        let key_bytes =
            key.destination.0.len() + key.candidates.iter().map(|path| path.len()).sum::<usize>();
        if let Some(mut slot) = memo.try_access()? {
            if slot.as_ref().is_none_or(|cache| {
                !Arc::ptr_eq(&cache.policy, policy) || cache.inputs != *inputs
            }) {
                *slot = Some(Decisions {
                    policy: policy.clone(),
                    compiled: compiled.clone(),
                    inputs: inputs.clone(),
                    paths: HashMap::new(),
                });
            }
            if key_bytes <= MAX_CACHED_PATH_BYTES {
                let paths = &mut slot.as_mut().expect("decision cache for this audit").paths;
                if paths.len() >= MAX_DECISIONS {
                    paths.clear();
                }
                paths.insert(key, allowed);
            }
        }
        allowed
    };
    if allowed {
        Ok(())
    } else {
        Err(PathCheckError::Denied(format!(
            "Filename privacy rules do not allow {} to receive '{}'.",
            destination.display_name,
            path.display()
        )))
    }
}

pub(crate) fn check_messages(
    gcx: &SharedGlobalContext,
    messages: &[ChatMessage],
    model: &str,
) -> Result<(), String> {
    check_paths(
        gcx,
        &super::records::provider_destination(model),
        context_file_paths(messages),
    )
    .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cold_filename_mapping_read_does_not_block_policy_publication() {
        use crate::files_correction::BEFORE_COLD_MAPPING_READ;

        let gcx = crate::global_context::tests::make_test_gcx().await;
        gcx.privacy_policy_load.write().unwrap().policy = Arc::new(PrivacyPolicy {
            enabled: Some(true),
            ..Default::default()
        });
        let visited = Arc::new(std::sync::atomic::AtomicBool::new(false));
        BEFORE_COLD_MAPPING_READ.with(|slot| {
            let gcx = gcx.clone();
            let visited = visited.clone();
            *slot.borrow_mut() = Some(Box::new(move || {
                let mut installed = gcx.privacy_policy_load.try_write()
                    .expect("cold mapping read must not hold the policy lock");
                installed.policy = Arc::new(PrivacyPolicy {
                    enabled: Some(true),
                    blocked: vec!["**/tightened.txt".into()],
                    ..Default::default()
                });
                visited.store(true, std::sync::atomic::Ordering::Relaxed);
            }));
        });
        let path = gcx.cache_dir.join("tightened.txt");
        let destination = super::super::records::provider_destination("test/model");
        let result = check_paths(&gcx, &destination, [path.as_path()]);
        assert!(visited.load(std::sync::atomic::Ordering::Relaxed), "expected a cold mapping read");
        assert!(matches!(result, Err(PathCheckError::Unavailable(reason))
            if reason == refact_privacy::gate::PRIVACY_CONTEXT_CHANGED));
        assert!(matches!(check_paths(&gcx, &destination, [path.as_path()]),
            Err(PathCheckError::Denied(reason)) if reason.contains("tightened.txt")));
    }

    #[tokio::test]
    async fn cold_filename_audit_rejects_workspace_change_even_after_returning() {
        use crate::files_correction::BEFORE_COLD_MAPPING_READ;

        let gcx = crate::global_context::tests::make_test_gcx().await;
        let first = gcx.cache_dir.join("first");
        let second = gcx.cache_dir.join("second");
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![first.clone()];
        gcx.privacy_policy_load.write().unwrap().policy = Arc::new(PrivacyPolicy {
            enabled: Some(true),
            ..Default::default()
        });
        BEFORE_COLD_MAPPING_READ.with(|slot| {
            let gcx = gcx.clone();
            let first = first.clone();
            *slot.borrow_mut() = Some(Box::new(move || {
                for root in [second, first] {
                    let mut roots = gcx.documents_state.workspace_folders.try_lock().unwrap();
                    *roots = vec![root];
                    gcx.client_state_refresh.workspace_changed(&gcx);
                }
            }));
        });
        let path = first.join("ordinary.txt");
        let destination = super::super::records::provider_destination("test/model");
        assert!(matches!(check_paths(&gcx, &destination, [path.as_path()]),
            Err(PathCheckError::Unavailable(reason))
                if reason == refact_privacy::gate::PRIVACY_CONTEXT_CHANGED));
        assert_eq!(*gcx.documents_state.workspace_folders.lock().unwrap(), vec![first]);
        check_paths(&gcx, &destination, [path.as_path()]).unwrap();
    }

    #[tokio::test]
    async fn held_poisoned_filename_memo_still_refuses_audit() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        gcx.privacy_policy_load.write().unwrap().policy = Arc::new(PrivacyPolicy {
            enabled: Some(true),
            ..Default::default()
        });
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _held = gcx.filename_privacy.0.lock().unwrap();
            panic!("fixture poisons the filename memo");
        }));
        assert!(poisoned.is_err());
        let _held = match gcx.filename_privacy.0.lock() {
            Err(poisoned) => poisoned.into_inner(),
            Ok(_) => panic!("filename memo should be poisoned"),
        };
        let path = gcx.cache_dir.join("ordinary.txt");
        let destination = super::super::records::provider_destination("test/model");
        assert!(matches!(
            check_paths(&gcx, &destination, [path.as_path()]),
            Err(PathCheckError::Unavailable(reason)) if reason == POLICY_UNAVAILABLE
        ));
    }

    #[tokio::test]
    async fn filename_audit_does_not_wait_for_the_decision_cache() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let destination = super::super::records::provider_destination("test/model");
        let blocked = gcx.cache_dir.join("blocked.txt");
        let ordinary = gcx.cache_dir.join("ordinary.txt");
        let install = |blocked| {
            gcx.privacy_policy_load.write().unwrap().policy = Arc::new(PrivacyPolicy {
                enabled: Some(true),
                blocked,
                ..Default::default()
            });
        };
        install(vec![]);
        check_paths(&gcx, &destination, [blocked.as_path()]).unwrap();
        install(vec!["**/blocked.txt".into()]);

        let held = gcx.filename_privacy.0.lock().unwrap();
        let (started, start) = tokio::sync::oneshot::channel();
        let mut audit = tokio::task::spawn_blocking({
            let gcx = gcx.clone();
            move || {
                started.send(()).unwrap();
                let allowed = check_paths(&gcx, &destination, [ordinary.as_path()]);
                let denied = check_paths(&gcx, &destination, [blocked.as_path()]);
                (allowed, denied)
            }
        });
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            start.await.unwrap();
            (&mut audit).await
        }).await;
        drop(held);
        let (allowed, denied) = match result {
            Ok(result) => result.unwrap(),
            Err(_) => {
                drop(audit.await.unwrap());
                panic!("enabled filename audit waited for an unrelated decision-cache holder");
            }
        };
        allowed.unwrap();
        assert!(matches!(denied, Err(PathCheckError::Denied(reason)) if reason.contains("blocked.txt")));
    }
}
