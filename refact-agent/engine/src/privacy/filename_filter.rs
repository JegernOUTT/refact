use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLockReadGuard};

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
    compiled: CompiledPolicy,
    inputs: MatchingInputs,
    paths: HashMap<DecisionKey, bool>,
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
    let mut paths = paths.into_iter().peekable();
    if paths.peek().is_none() {
        return Ok(());
    }
    {
        let installed = installed_policy(gcx).map_err(PathCheckError::Unavailable)?;
        if !installed.policy.filename_filter_enabled() {
            return paths.try_for_each(|path| check_builtin_path(gcx, path));
        }
    }
    let stamp = super::classification_cache::ClearanceStamp::capture(gcx)
        .map_err(PathCheckError::Unavailable)?;
    let policy = stamp.policy();
    let inputs = policy
        .filename_filter_enabled()
        .then(|| MatchingInputs::new(stamp.mappings().clone(), stamp.workspaces()));
    let result = paths.try_for_each(|path| {
        check_builtin_path(gcx, path)?;
        if let Some(inputs) = &inputs {
            check(gcx, policy, inputs, destination, path)?;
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
    let mut cache = gcx
        .filename_privacy
        .0
        .lock()
        .map_err(|_| PathCheckError::Unavailable(POLICY_UNAVAILABLE.into()))?;
    if cache
        .as_ref()
        .is_none_or(|cache| !Arc::ptr_eq(&cache.policy, policy))
    {
        *cache = Some(Decisions {
            policy: policy.clone(),
            compiled: policy
                .compile()
                .map_err(|_| PathCheckError::Unavailable(POLICY_UNAVAILABLE.into()))?,
            inputs: inputs.clone(),
            paths: HashMap::new(),
        });
    }
    let cache = cache.as_mut().unwrap();
    if cache.inputs != *inputs {
        cache.inputs = inputs.clone();
        cache.paths.clear();
    }
    let allowed = if let Some(&allowed) = cache.paths.get(&key) {
        allowed
    } else {
        let zone = cache.compiled.strictest_zone_for_paths_with_roots(
            key.candidates.iter().map(Path::new),
            &inputs.roots,
        );
        let allowed = destination.matches_send_to(&zone.send_to);
        let key_bytes =
            key.destination.0.len() + key.candidates.iter().map(|path| path.len()).sum::<usize>();
        if key_bytes <= MAX_CACHED_PATH_BYTES {
            if cache.paths.len() >= MAX_DECISIONS {
                cache.paths.clear();
            }
            cache.paths.insert(key, allowed);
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
