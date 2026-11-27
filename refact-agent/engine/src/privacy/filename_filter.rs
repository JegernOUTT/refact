use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use refact_core::active_context::{is_boundary_candidate, parse_reconstruction_report};
use refact_core::chat_types::{ChatContent, ChatMessage};
use refact_privacy::{CompiledPolicy, Destination, DestinationId, PrivacyPolicy};

use crate::chat::types::ChatSession;
use crate::files_correction::{registered_worktree_path_mappings, WorktreePathMappings};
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
    provider: DestinationId,
    candidates: Vec<OsString>,
}

#[derive(Clone, PartialEq, Eq)]
struct MatchingInputs {
    mappings: WorktreePathMappings,
    workspaces: Vec<PathBuf>,
    roots: Vec<PathBuf>,
}

impl MatchingInputs {
    fn snapshot(gcx: &GlobalContext) -> Result<Self, String> {
        let mappings = registered_worktree_path_mappings(&gcx.cache_dir);
        let mut workspaces = gcx
            .documents_state
            .workspace_folders
            .lock()
            .map_err(|_| POLICY_UNAVAILABLE)?
            .clone();
        workspaces.sort();
        workspaces.dedup();
        let roots = super::records::privacy_roots_with_workspaces(&workspaces, &mappings);
        Ok(Self {
            mappings,
            workspaces,
            roots,
        })
    }
}

#[derive(Default)]
pub(crate) struct HistoryCheck {
    policy: Option<Arc<PrivacyPolicy>>,
    inputs: Option<MatchingInputs>,
    model: String,
    checked: usize,
    denial: Option<String>,
}

impl HistoryCheck {
    pub(crate) fn invalidate_from(&mut self, index: usize) {
        if index < self.checked {
            *self = Self::default();
        }
    }
}

pub(crate) fn policy(gcx: &GlobalContext) -> Result<Arc<PrivacyPolicy>, String> {
    let load = gcx
        .privacy_policy_load
        .read()
        .map_err(|_| POLICY_UNAVAILABLE)?;
    if load.error.is_some() {
        return Err(POLICY_UNAVAILABLE.into());
    }
    Ok(load.policy.clone())
}

pub(crate) fn is_enabled(gcx: &GlobalContext) -> bool {
    policy(gcx).map_or(true, |policy| policy.filename_filter_enabled())
}

pub(crate) fn check_path(
    gcx: &SharedGlobalContext,
    model: &str,
    path: &Path,
) -> Result<(), String> {
    let policy = policy(gcx)?;
    if !policy.filename_filter_enabled() {
        return super::check_builtin_read_privacy(gcx, path);
    }
    check(
        gcx,
        &policy,
        &MatchingInputs::snapshot(gcx)?,
        &super::records::provider_destination(model),
        path,
    )
}

fn check(
    gcx: &SharedGlobalContext,
    policy: &Arc<PrivacyPolicy>,
    inputs: &MatchingInputs,
    destination: &Destination,
    path: &Path,
) -> Result<(), String> {
    super::check_builtin_read_privacy(gcx, path)?;
    let candidates = super::records::record_path_candidates_with_workspaces(
        gcx,
        path,
        &inputs.mappings,
        &inputs.workspaces,
    );
    let key = DecisionKey {
        provider: destination.id.clone(),
        candidates: candidates
            .into_iter()
            .map(PathBuf::into_os_string)
            .collect(),
    };
    let mut cache = gcx
        .filename_privacy
        .0
        .lock()
        .map_err(|_| POLICY_UNAVAILABLE)?;
    if cache
        .as_ref()
        .is_none_or(|cache| !Arc::ptr_eq(&cache.policy, policy))
    {
        *cache = Some(Decisions {
            policy: policy.clone(),
            compiled: policy.compile().map_err(|_| POLICY_UNAVAILABLE)?,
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
            key.provider.0.len() + key.candidates.iter().map(|path| path.len()).sum::<usize>();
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
        Err(format!(
            "Filename privacy rules do not allow {} to receive '{}'.",
            destination.display_name,
            path.display()
        ))
    }
}

pub(crate) fn check_messages_with_policy(
    gcx: &SharedGlobalContext,
    policy: &Arc<PrivacyPolicy>,
    messages: &[ChatMessage],
    model: &str,
) -> Result<(), String> {
    if !policy.filename_filter_enabled() {
        return Ok(());
    }
    check_messages_with_inputs(
        gcx,
        policy,
        &MatchingInputs::snapshot(gcx)?,
        messages,
        model,
    )
}

fn check_messages_with_inputs(
    gcx: &SharedGlobalContext,
    policy: &Arc<PrivacyPolicy>,
    inputs: &MatchingInputs,
    messages: &[ChatMessage],
    model: &str,
) -> Result<(), String> {
    let destination = super::records::provider_destination(model);
    let records = refact_privacy::records_from_messages(messages)
        .map_err(|_| "Recorded filenames could not be read. No context was sent.".to_owned())?;
    for (_, record) in records {
        if record.path.is_empty() || record.path.contains('\0') {
            return Err("A recorded filename is invalid. No context was sent.".into());
        }
        check(gcx, policy, inputs, &destination, Path::new(&record.path))?;
    }
    for message in messages {
        if let ChatContent::ContextFiles(files) = &message.content {
            for file in files {
                check(
                    gcx,
                    policy,
                    inputs,
                    &destination,
                    Path::new(&file.file_name),
                )?;
            }
        }
    }
    Ok(())
}

pub(crate) fn check_messages(
    gcx: &SharedGlobalContext,
    messages: &[ChatMessage],
    model: &str,
) -> Result<(), String> {
    let policy = policy(gcx)?;
    if !policy.filename_filter_enabled() {
        return Ok(());
    }
    check_messages_with_policy(gcx, &policy, messages, model)
}

pub(crate) fn check_history(
    gcx: &SharedGlobalContext,
    session: &mut ChatSession,
    model: &str,
) -> Result<Arc<PrivacyPolicy>, String> {
    let policy = policy(gcx)?;
    check_history_with_policy(gcx, session, model, policy)
}

pub(crate) fn check_history_with_policy(
    gcx: &SharedGlobalContext,
    session: &mut ChatSession,
    model: &str,
    policy: Arc<PrivacyPolicy>,
) -> Result<Arc<PrivacyPolicy>, String> {
    let history = &mut session.filename_history;
    if !policy.filename_filter_enabled() {
        *history = HistoryCheck::default();
        return Ok(policy);
    }
    let inputs = MatchingInputs::snapshot(gcx)?;
    let messages = &session.messages;
    // An unchanged prefix is recorded provenance, not a set of live files to rescan.
    let append_from = if history.model == model
        && history.inputs.as_ref() == Some(&inputs)
        && history
            .policy
            .as_ref()
            .is_some_and(|old| Arc::ptr_eq(old, &policy) || **old == *policy)
        && history.checked <= messages.len()
        && !messages[history.checked..]
            .iter()
            .any(is_boundary_candidate)
    {
        if let Some(denial) = &history.denial {
            return Err(denial.clone());
        }
        history.checked
    } else {
        *history = HistoryCheck {
            policy: Some(policy.clone()),
            inputs: Some(inputs.clone()),
            model: model.to_owned(),
            ..Default::default()
        };
        0
    };
    let result = (|| {
        let mut start = append_from;
        if start == 0 {
            if let Some(index) = messages.iter().rposition(is_boundary_candidate) {
                let report = parse_reconstruction_report(&messages[index]).map_err(|_| {
                    "Could not read reconstructed filenames. No context was sent.".to_owned()
                })?;
                check_messages_with_inputs(gcx, &policy, &inputs, &report.payload.messages, model)?;
                start = index + 1;
            }
        }
        check_messages_with_inputs(gcx, &policy, &inputs, &messages[start..], model)
    })();
    history.checked = messages.len();
    history.denial = result.as_ref().err().cloned();
    result.map(|()| policy)
}
