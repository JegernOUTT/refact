use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};

use refact_core::chat_types::{ChatContent, ChatMessage};
use refact_privacy::{CompiledPolicy, Destination, DestinationId, PolicyLoad, PrivacyPolicy};

use crate::files_correction::WorktreePathMappings;
use crate::global_context::{GlobalContext, SharedGlobalContext};

#[cfg(test)]
std::thread_local! {
    pub(crate) static DURING_FILENAME_AUDIT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

const MAX_DECISIONS: usize = 8192;
const MAX_CACHED_PATH_BYTES: usize = 4096;
const POLICY_UNAVAILABLE: &str =
    "Filename privacy rules could not be loaded. Check Privacy settings.";

#[derive(Default)]
pub(crate) struct FilenameCache {
    published: arc_swap::ArcSwapOption<FilenameSnapshot>,
    decisions: Mutex<Option<Decisions>>,
    pub(super) registry_errors: Mutex<std::collections::HashSet<PathBuf>>,
    pub(super) registry_scan: Mutex<Option<super::RegistryScan>>,
    pub(super) registry_observer: std::sync::OnceLock<super::PrivacyRegistrySubscription>,
}

struct Decisions {
    policy: Arc<PrivacyPolicy>,
    compiled: Arc<CompiledPolicy>,
    inputs: MatchingInputs,
    paths: HashMap<DecisionKey, bool>,
}

impl FilenameCache {
    fn try_access(&self) -> Result<Option<MutexGuard<'_, Option<Decisions>>>, PathCheckError> {
        match self.decisions.try_lock() {
            Ok(cache) => Ok(Some(cache)),
            Err(TryLockError::WouldBlock) if !self.decisions.is_poisoned() => Ok(None),
            Err(_) => Err(PathCheckError::Unavailable(POLICY_UNAVAILABLE.into())),
        }
    }
}

#[derive(PartialEq, Eq, Hash)]
struct DecisionKey {
    destination: DestinationId,
    candidates: Vec<OsString>,
}

/// The start of a refusal for a project whose privacy rules could not be read.
pub(crate) const UNREADABLE_RULES_REFUSAL: &str =
    "Withheld: its project's privacy rules could not be read";
/// The start of a refusal for a managed checkout that is not verified.
pub(crate) const UNVERIFIED_CHECKOUT_REFUSAL: &str =
    "Withheld: it is in a worktree checkout that is not verified";

/// A scoped refusal message: a privacy decision, never a transient failure to retry.
pub(crate) fn is_refusal(message: &str) -> bool {
    [UNREADABLE_RULES_REFUSAL, UNVERIFIED_CHECKOUT_REFUSAL]
        .iter()
        .any(|refusal| message.starts_with(refusal))
}

/// Paths refused instead of being judged by the committed rules.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Refusal {
    pub(crate) roots: Vec<PathBuf>,
    pub(crate) reason: String,
    /// The governing rules are unknown, so refuse even while filename rules are disabled.
    pub(crate) always: bool,
    /// A managed checkout root without a verified mapping; verified checkouts below it are not
    /// refused, and publishing a mapping for it withdraws the refusal.
    pub(crate) unverified: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct MatchingInputs {
    mappings: WorktreePathMappings,
    workspaces: Vec<PathBuf>,
    roots: Vec<PathBuf>,
    /// The folders of which a managed checkout of a project may be a copy.
    projects_by_hash: std::collections::BTreeMap<String, Vec<PathBuf>>,
    registry_roots: [PathBuf; 3],
    refusals: Vec<Refusal>,
}

impl MatchingInputs {
    fn new(
        mappings: WorktreePathMappings,
        workspaces: &[PathBuf],
        registry_roots: [PathBuf; 3],
        mut refusals: Vec<Refusal>,
        considered: &[PathBuf],
    ) -> Self {
        // A mapping verifies a checkout only once its source project's rules are committed.
        refusals.retain(|refusal| {
            !refusal.unverified
                || !refusal.roots.iter().any(|root| {
                    mappings.iter().any(|mapping| {
                        mapping.in_main_checkout(root).is_some_and(|project| {
                            considered.contains(&project.join(".refact").join("privacy.yaml"))
                        })
                    })
                })
        });
        let mut workspaces = workspaces.to_vec();
        workspaces.sort();
        workspaces.dedup();
        let roots = super::records::privacy_roots_with_workspaces(&workspaces, &mappings);
        let mut projects_by_hash = std::collections::BTreeMap::<_, Vec<_>>::new();
        for root in &roots {
            if !mappings
                .iter()
                .any(|mapping| root.starts_with(&mapping.root))
            {
                let folders = projects_by_hash
                    .entry(refact_worktrees::service::project_hash_for_path(root))
                    .or_default();
                folders.push(root.clone());
                // A worktree has the whole repository, and the project may be in a subfolder of it.
                let repository = refact_worktrees::git::discover_repo(root);
                let top = repository.and_then(|it| refact_worktrees::git::repo_root(&it));
                folders.extend(top.ok().filter(|top| top != root));
            }
        }
        Self {
            mappings,
            workspaces,
            roots,
            projects_by_hash,
            registry_roots,
            refusals,
        }
    }
}

/// The committed rules for decisions that are not about one path, such as MCP access. A project
/// whose rules could not be loaded leaves them unknown, so they are refused.
pub fn policy(gcx: &GlobalContext) -> Result<Arc<PrivacyPolicy>, String> {
    committed(gcx)?.access_policy().cloned()
}

pub fn is_enabled(gcx: &GlobalContext) -> bool {
    committed(gcx).map_or(true, |snapshot| {
        snapshot.policy.filename_filter_enabled()
            || snapshot
                .inputs
                .refusals
                .iter()
                .any(|refusal| refusal.always)
    })
}

#[derive(Debug)]
pub enum PathCheckError {
    Denied(String),
    Unavailable(String),
    /// Under a root whose governing rules are unknown or unverified: withheld like a denial,
    /// while every other path keeps its decision.
    Refused(String),
}

impl std::fmt::Display for PathCheckError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Denied(message) | Self::Unavailable(message) | Self::Refused(message) => {
                formatter.write_str(message)
            }
        }
    }
}

impl From<PathCheckError> for String {
    fn from(error: PathCheckError) -> Self {
        match error {
            PathCheckError::Denied(message)
            | PathCheckError::Unavailable(message)
            | PathCheckError::Refused(message) => message,
        }
    }
}

impl From<PathCheckError> for crate::chat::stream_core::LlmStreamError {
    fn from(error: PathCheckError) -> Self {
        match error {
            PathCheckError::Refused(reason) => Self::scoped_refusal(reason),
            other => String::from(other).into(),
        }
    }
}

pub fn check_paths<'a>(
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
    let snapshot = snapshot(gcx)?;
    if snapshot.error {
        return Err(PathCheckError::Unavailable(POLICY_UNAVAILABLE.into()));
    }
    // Unknown source paths are judged by the rules only; the caller's owning item (such as a
    // retained goal's store) is among `paths`, so its project's refusal still applies.
    if !known_provenance && snapshot.policy.filename_filter_enabled() {
        return Err(PathCheckError::Denied(
            "Source-path provenance is unavailable".into(),
        ));
    }
    #[cfg(test)]
    if let Some(hook) = DURING_FILENAME_AUDIT.with(|slot| slot.borrow_mut().take()) {
        hook();
    }
    snapshot.audit(gcx, destination, paths)
}

fn snapshot(gcx: &GlobalContext) -> Result<Arc<FilenameSnapshot>, PathCheckError> {
    gcx.filename_privacy
        .published
        .load_full()
        .ok_or_else(policy_unavailable)
}

pub(super) fn published(gcx: &GlobalContext) -> Option<Arc<FilenameSnapshot>> {
    gcx.filename_privacy.published.load_full()
}

pub(super) fn committed_mappings(gcx: &GlobalContext) -> WorktreePathMappings {
    gcx.filename_privacy
        .published
        .load()
        .as_ref()
        .map_or_else(Arc::default, |snapshot| snapshot.mappings().clone())
}

pub(crate) fn catalog_revision(gcx: &GlobalContext) -> u64 {
    gcx.filename_privacy
        .published
        .load()
        .as_ref()
        .map_or(0, |snapshot| snapshot.catalog_revision)
}

pub fn committed(gcx: &GlobalContext) -> Result<Arc<FilenameSnapshot>, String> {
    let snapshot = snapshot(gcx).map_err(String::from)?;
    if snapshot.error {
        return Err(POLICY_UNAVAILABLE.into());
    }
    Ok(snapshot)
}

fn policy_unavailable() -> PathCheckError {
    PathCheckError::Unavailable(POLICY_UNAVAILABLE.into())
}

#[derive(Clone, Debug)]
pub struct FilenameSnapshot {
    pub policy: Arc<PrivacyPolicy>,
    legacy: Arc<super::PrivacySettings>,
    error: bool,
    pathless_error: Option<String>,
    catalog_revision: u64,
    inputs: MatchingInputs,
    orphaned: WorktreePathMappings,
    /// The project policy files the committed rules were loaded from, present or not.
    considered: Arc<Vec<PathBuf>>,
}

/// Legacy rules with the active refusals as blocked literal roots.
fn legacy_with_refusals(policy: &PrivacyPolicy, refusals: &[Refusal]) -> super::PrivacySettings {
    let mut legacy = super::legacy_settings(policy, 0);
    let enabled = policy.filename_filter_enabled();
    let roots = refusals
        .iter()
        .filter(|refusal| refusal.always || enabled)
        .flat_map(|refusal| &refusal.roots);
    for root in roots {
        let text = root.to_string_lossy();
        legacy
            .privacy_rules
            .blocked
            .push(if text.contains(['*', '?', '[', ']']) {
                format!("{}/**", glob::Pattern::escape(&text))
            } else {
                text.into_owned()
            });
    }
    legacy
}

impl FilenameSnapshot {
    fn new(load: &PolicyLoad, scope: &super::PolicyWorkspace) -> Self {
        let refusals = scope.refusals(load);
        let pathless_error = load.unavailable_projects().next().map(|(path, _)| {
            format!(
                "Project privacy rules in {} could not be loaded. Check Privacy settings.",
                path.display()
            )
        });
        Self {
            policy: load.policy.clone(),
            legacy: Arc::new(legacy_with_refusals(&load.policy, &refusals)),
            error: load.error.is_some(),
            pathless_error,
            catalog_revision: 1,
            inputs: MatchingInputs::new(
                scope.mappings.clone(),
                &scope.roots,
                scope.registry_roots.clone(),
                refusals,
                &load.project_paths,
            ),
            considered: Arc::new(load.project_paths.clone()),
            orphaned: scope.orphaned.clone(),
        }
    }

    pub(super) fn publish(gcx: &GlobalContext, load: &PolicyLoad, scope: &super::PolicyWorkspace) {
        let mut next = Self::new(load, scope);
        let live = gcx.filename_privacy.published.load();
        if live.as_ref().is_none_or(|live| {
            !Arc::ptr_eq(&live.policy, &next.policy)
                || live.error != next.error
                || live.pathless_error != next.pathless_error
                || live.inputs != next.inputs
                || live.orphaned != next.orphaned
                || live.considered != next.considered
        }) {
            if let Some(live) = live.as_ref() {
                let same_authority = live.policy == next.policy
                    && live.error == next.error
                    && live.pathless_error == next.pathless_error;
                next.catalog_revision = live
                    .catalog_revision
                    .wrapping_add(u64::from(!same_authority));
            }
            gcx.filename_privacy.published.store(Some(Arc::new(next)));
        }
    }

    pub(super) fn add_mappings(
        gcx: &GlobalContext,
        mappings: Vec<crate::files_correction::RegisteredWorktreePathMapping>,
    ) -> Option<Arc<Self>> {
        let live = gcx.filename_privacy.published.load_full()?;
        let mut merged = live.inputs.mappings.as_ref().clone();
        for mapping in mappings {
            if !merged.contains(&mapping) {
                merged.push(mapping);
            }
        }
        crate::files_correction::sort_worktree_path_mappings(&mut merged);
        let mut next = (*live).clone();
        next.inputs = MatchingInputs::new(
            Arc::new(merged),
            &live.inputs.workspaces,
            live.inputs.registry_roots.clone(),
            live.inputs.refusals.clone(),
            &live.considered,
        );
        if next.inputs == live.inputs {
            return None;
        }
        if next.inputs.refusals != live.inputs.refusals {
            next.legacy = Arc::new(legacy_with_refusals(&next.policy, &next.inputs.refusals));
        }
        gcx.filename_privacy.published.store(Some(Arc::new(next)));
        Some(live)
    }

    pub(super) fn restore(gcx: &GlobalContext, previous: Arc<Self>) {
        gcx.filename_privacy.published.store(Some(previous));
    }

    pub fn same_matching_inputs(&self, other: &Self) -> bool {
        self.inputs == other.inputs && self.considered == other.considered
    }

    pub(crate) fn legacy_settings(&self) -> &Arc<super::PrivacySettings> {
        &self.legacy
    }

    pub fn roots(&self) -> &[PathBuf] {
        &self.inputs.roots
    }

    pub fn workspaces(&self) -> &[PathBuf] {
        &self.inputs.workspaces
    }

    pub fn mappings(&self) -> &WorktreePathMappings {
        &self.inputs.mappings
    }

    /// The rules for decisions that are not about one path; see [`policy`].
    pub fn access_policy(&self) -> Result<&Arc<PrivacyPolicy>, String> {
        match &self.pathless_error {
            Some(error) => Err(error.clone()),
            None => Ok(&self.policy),
        }
    }

    /// Mappings withheld because their source root is missing.
    pub(super) fn orphaned(&self) -> &WorktreePathMappings {
        &self.orphaned
    }

    /// The lexical and canonical managed worktree directories.
    pub fn registry_roots(&self) -> &[PathBuf] {
        &self.inputs.registry_roots
    }

    /// Whether the committed rules include the source project of a mapped checkout.
    fn governed(&self, mapping: &crate::files_correction::RegisteredWorktreePathMapping) -> bool {
        let policy = mapping.source_root.join(".refact").join("privacy.yaml");
        self.considered.contains(&policy)
    }

    /// Verified checkouts strictly inside an unverified root, with their source rules committed.
    fn verified_within<'a>(
        &'a self,
        refusal: &'a Refusal,
    ) -> impl Iterator<Item = &'a crate::files_correction::RegisteredWorktreePathMapping> {
        self.inputs.mappings.iter().filter(move |mapping| {
            refusal.unverified
                && refusal
                    .roots
                    .iter()
                    .any(|root| mapping.root.starts_with(root))
                && !refusal
                    .roots
                    .iter()
                    .any(|root| root.starts_with(&mapping.root))
                && self.governed(mapping)
        })
    }

    /// The active refusals, each with the verified checkouts inside it that keep their own
    /// decision, as the audit evaluates them.
    pub fn active_refusals(&self) -> Vec<refact_python_kernel::protocol::RefusedRoots> {
        let enabled = self.policy.filename_filter_enabled();
        self.inputs
            .refusals
            .iter()
            .filter(|refusal| refusal.always || enabled)
            .map(|refusal| refact_python_kernel::protocol::RefusedRoots {
                roots: refusal.roots.clone(),
                exceptions: self
                    .verified_within(refusal)
                    .map(|m| m.root.clone())
                    .collect(),
            })
            .collect()
    }

    /// Refuse a path whose governing rules are unknown or whose checkout is unverified.
    pub fn check_refusals(&self, path: &Path) -> Result<(), PathCheckError> {
        let enabled = self.policy.filename_filter_enabled();
        let mut active = self
            .inputs
            .refusals
            .iter()
            .filter(|refusal| refusal.always || enabled)
            .peekable();
        if active.peek().is_none() {
            return Ok(());
        }
        use refact_files::path_utils::{registered_projections, RefusalPath};
        let actual = RefusalPath::new(path);
        let projections: Vec<_> = registered_projections(
            &actual.location,
            self.inputs
                .mappings
                .iter()
                .map(|m| (m.root.as_path(), m.copy_of.as_path())),
        )
        .iter()
        .map(|alias| RefusalPath::new(alias))
        .collect();
        for refusal in active {
            let exceptions = self
                .verified_within(refusal)
                .map(|m| m.root.clone())
                .collect::<Vec<_>>();
            if actual.refused(&projections, &refusal.roots, &exceptions) {
                return Err(PathCheckError::Refused(refusal.reason.clone()));
            }
        }
        Ok(())
    }

    pub fn audit<'a>(
        &self,
        gcx: &SharedGlobalContext,
        destination: &Destination,
        paths: impl IntoIterator<Item = &'a Path>,
    ) -> Result<(), PathCheckError> {
        let mut compiled = None;
        for path in paths {
            self.audit_path(gcx, destination, path, &mut compiled)?;
        }
        Ok(())
    }

    fn audit_path(
        &self,
        gcx: &SharedGlobalContext,
        destination: &Destination,
        path: &Path,
        compiled: &mut Option<Arc<CompiledPolicy>>,
    ) -> Result<(), PathCheckError> {
        check_builtin_path(gcx, path)?;
        self.check_refusals(path)?;
        if self.policy.filename_filter_enabled() {
            check(gcx, &self.policy, &self.inputs, compiled, destination, path)?;
        }
        Ok(())
    }
}

/// Infer additional privacy candidates from the registry layout, never authority to open a checkout.
/// Unknown projects and deleted checkouts still get the ordinary filename checks.
fn inferred_source_candidates(inputs: &MatchingInputs, path: &Path) -> Vec<PathBuf> {
    let Some((hash, suffix)) = super::managed_checkout_suffix(path, &inputs.registry_roots) else {
        return Vec::new();
    };
    if inputs
        .mappings
        .iter()
        .any(|mapping| path.starts_with(&mapping.root))
    {
        return Vec::new();
    }
    inputs
        .projects_by_hash
        .get(hash)
        .into_iter()
        .flatten()
        .flat_map(|source| {
            let lexical = source.join(suffix);
            let canonical = crate::files_correction::canonicalize_normalized_path(lexical.clone());
            [lexical, canonical]
        })
        .collect()
}

fn check_builtin_path(gcx: &GlobalContext, path: &Path) -> Result<(), PathCheckError> {
    if path.as_os_str().is_empty() || path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(PathCheckError::Denied(
            "An explicit filename is invalid.".into(),
        ));
    }
    super::check_builtin_read_privacy(gcx, path).map_err(PathCheckError::Denied)
}

pub(crate) fn diff_paths<'a>(messages: impl IntoIterator<Item = &'a ChatMessage>) -> Vec<PathBuf> {
    messages
        .into_iter()
        .filter(|message| message.role == "diff")
        .filter_map(|message| match &message.content {
            ChatContent::SimpleText(text) => {
                serde_json::from_str::<Vec<crate::call_validation::DiffChunk>>(text).ok()
            }
            _ => None,
        })
        .flatten()
        .flat_map(|diff| {
            std::iter::once(PathBuf::from(diff.file_name)).chain(
                diff.file_name_rename
                    .filter(|path| !path.is_empty())
                    .map(PathBuf::from),
            )
        })
        .collect()
}

pub(crate) fn artifact_sources(message: &ChatMessage) -> impl Iterator<Item = &Path> {
    message
        .extra
        .get("result_sources")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|path| path.as_str().map(Path::new))
}

fn skill_sources(message: &ChatMessage) -> impl Iterator<Item = &Path> {
    message
        .extra
        .get(refact_chat_api::skill_notice::NOTICE_FACTS)
        .and_then(|facts| facts.get("sources"))
        .and_then(|sources| sources.as_array())
        .into_iter()
        .flatten()
        .filter_map(|path| path.as_str().map(Path::new))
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
        .chain(messages.iter().flat_map(artifact_sources))
        .chain(messages.iter().flat_map(skill_sources))
}

pub fn check_path(gcx: &SharedGlobalContext, model: &str, path: &Path) -> Result<(), String> {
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
    let mut candidates = super::records::record_path_candidates_with_workspaces(
        gcx,
        path,
        &inputs.mappings,
        &inputs.workspaces,
    );
    let inferred: Vec<_> = candidates
        .iter()
        .flat_map(|candidate| inferred_source_candidates(inputs, candidate))
        .collect();
    if !inferred.is_empty() {
        candidates.extend(inferred);
        candidates.sort();
        candidates.dedup();
    }
    let key = DecisionKey {
        destination: destination.id.clone(),
        candidates: candidates
            .into_iter()
            .map(PathBuf::into_os_string)
            .collect(),
    };
    let memo = &gcx.filename_privacy;
    let cached = memo.try_access()?.and_then(|cache| {
        let cache = cache
            .as_ref()
            .filter(|cache| Arc::ptr_eq(&cache.policy, policy))?;
        compiled.get_or_insert_with(|| cache.compiled.clone());
        (cache.inputs == *inputs)
            .then(|| cache.paths.get(&key).copied())
            .flatten()
    });
    let allowed = if let Some(allowed) = cached {
        allowed
    } else {
        if compiled.is_none() {
            *compiled =
                Some(Arc::new(policy.compile().map_err(|_| {
                    PathCheckError::Unavailable(POLICY_UNAVAILABLE.into())
                })?));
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
            if slot
                .as_ref()
                .is_none_or(|cache| !Arc::ptr_eq(&cache.policy, policy) || cache.inputs != *inputs)
            {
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

pub(crate) fn mcp_skill_servers(messages: &[ChatMessage]) -> std::collections::BTreeSet<String> {
    messages
        .iter()
        .filter_map(|message| {
            message
                .extra
                .get(crate::wiring::integrations::mcp_skills::PROVENANCE_KEY)?
                .as_array()
        })
        .flatten()
        .filter_map(|entry| entry.as_str().map(str::to_owned))
        .collect()
}

pub(crate) fn check_mcp_skill_servers(
    gcx: &SharedGlobalContext,
    servers: &std::collections::BTreeSet<String>,
    model: &str,
) -> Result<(), PathCheckError> {
    if servers.is_empty() {
        return Ok(());
    }
    let snapshot = committed(gcx).map_err(PathCheckError::Unavailable)?;
    let policy = snapshot
        .access_policy()
        .map_err(PathCheckError::Unavailable)?;
    let provider = crate::tools::tools_list::provider_of_model(model);
    if !policy.tool_access.providers.is_empty()
        && (provider.is_empty()
            || servers
                .iter()
                .any(|server| !policy.tool_access.mcp_allowed(provider, server)))
    {
        return Err(PathCheckError::Denied("This conversation contains MCP skill content that privacy settings do not permit sending to this provider. Use a permitted model or start a new chat.".into()));
    }
    Ok(())
}

pub fn check_messages(
    gcx: &SharedGlobalContext,
    messages: &[ChatMessage],
    model: &str,
) -> Result<(), PathCheckError> {
    check_mcp_skill_servers(gcx, &mcp_skill_servers(messages), model)?;
    check_paths(
        gcx,
        &super::records::provider_destination(model),
        context_file_paths(messages),
    )
}

/// Redact only the model-facing copy. Explicit transfers still use the strict audit.
pub(crate) fn redact_chat_context(
    gcx: &SharedGlobalContext,
    messages: &mut Vec<ChatMessage>,
    model: &str,
) -> Result<(), PathCheckError> {
    if context_file_paths(messages).next().is_none() {
        return Ok(());
    }
    let snapshot = snapshot(gcx)?;
    if snapshot.error {
        return Err(policy_unavailable());
    }
    #[cfg(test)]
    if let Some(hook) = DURING_FILENAME_AUDIT.with(|slot| slot.borrow_mut().take()) {
        hook();
    }
    let destination = super::records::provider_destination(model);
    let mut compiled = None;
    for message in messages.iter_mut() {
        let mut denied = false;
        for path in artifact_sources(message).chain(skill_sources(message)) {
            match snapshot.audit_path(gcx, &destination, path, &mut compiled) {
                Ok(()) => (),
                Err(PathCheckError::Denied(_) | PathCheckError::Refused(_)) => {
                    denied = true;
                    break;
                }
                Err(error) => return Err(error),
            }
        }
        if denied {
            use refact_chat_api::skill_notice;
            let notice = if message.extra.remove(skill_notice::NOTICE_FACTS).is_some() {
                message.extra.remove(skill_notice::SNAPSHOT);
                "Privacy rules withheld this skill update."
            } else {
                "Privacy rules withheld this result artifact."
            };
            message.content = ChatContent::SimpleText(notice.into());
            message.extra.remove("result_artifact");
            message.extra.remove("result_references");
            message.extra.remove("result_sources");
            message.extra.remove("edit_result");
        }
    }
    let mut redactions = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        let ChatContent::ContextFiles(files) = &message.content else {
            continue;
        };
        let mut withheld = Vec::new();
        for (file_index, file) in files.iter().enumerate() {
            let reason = match snapshot.audit_path(
                gcx,
                &destination,
                Path::new(&file.file_name),
                &mut compiled,
            ) {
                Ok(()) => continue,
                Err(PathCheckError::Denied(_)) => "filename_denied",
                Err(PathCheckError::Refused(_)) => "source_rules_unverified",
                Err(error @ PathCheckError::Unavailable(_)) => return Err(error),
            };
            // Report attachment positions, not protected filenames, contents, or rule text.
            withheld.push((file_index, reason));
        }
        if !withheld.is_empty() {
            redactions.push((index, withheld));
        }
    }

    for (index, withheld) in redactions.into_iter().rev() {
        let message = &mut messages[index];
        let ChatContent::ContextFiles(files) = &mut message.content else {
            unreachable!("redactions refer only to context files");
        };
        let total = files.len();
        for (file_index, _) in withheld.iter().rev() {
            files.remove(*file_index);
        }
        let payload = serde_json::json!({
            "code": "privacy_restricted",
            "reason_code": "privacy_context_withheld",
            "affected_content": {
                "kind": "file_context",
                "original_count": total,
                "withheld": withheld.iter().map(|(file_index, reason)| serde_json::json!({
                    "position": file_index + 1,
                    "reason": reason,
                })).collect::<Vec<_>>(),
            },
            "recovery": "Continue with the available context. If essential, ask the user for an allowed excerpt or to check the Privacy settings. Do not try another tool to bypass the restriction.",
        });
        if message.role == "context_file"
            && matches!(
                message.tool_call_id.as_str(),
                "" | "manual_memory_enrichment"
            )
        {
            let notice = crate::chat::internal_roles::event(
                crate::chat::internal_roles::EventSubkind::SystemNotice,
                "chat.recovery",
                payload,
                "Privacy rules withheld part or all of the adjacent file context.",
            );
            if files.is_empty() {
                *message = notice;
            } else {
                messages.insert(index + 1, notice);
            }
        } else {
            // Keep the role and tool_call_id on a fully redacted result. For mixed
            // context, keep the notice with the original tool result on the wire.
            let notice = format!("Privacy notice: {payload}");
            if files.is_empty() {
                message.content = ChatContent::SimpleText(notice);
            } else {
                let mut adjacent = ChatMessage::new("plain_text".into(), notice);
                adjacent.tool_call_id = message.tool_call_id.clone();
                messages.insert(index + 1, adjacent);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn provider_copy_redacts_only_denied_context_and_keeps_tool_pairing() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        gcx.privacy_policy_load.write().unwrap().policy = Arc::new(PrivacyPolicy {
            enabled: Some(true),
            blocked: vec!["**/denied-name.txt".into()],
            ..Default::default()
        });
        super::super::publish_test_filename_inputs(&gcx);
        let allowed = gcx.cache_dir.join("allowed.txt");
        let denied = gcx.cache_dir.join("denied-name.txt");
        let context: ChatMessage = serde_json::from_value(serde_json::json!({
            "role": "context_file", "tool_call_id": "manual_memory_enrichment", "content": [
                {"file_name": allowed, "file_content": "allowed excerpt"},
                {"file_name": denied, "file_content": "deny sentinel"}
            ]
        }))
        .unwrap();
        let tool_result = serde_json::from_value(serde_json::json!({
            "role": "tool", "tool_call_id": "provider-call", "content": [
                {"file_name": denied, "file_content": "another deny sentinel"}
            ]
        }))
        .unwrap();
        let prompt = ChatMessage::new("user".into(), "original prompt".into());
        let original = vec![context, tool_result, prompt.clone()];
        let mut provider_copy = original.clone();
        assert!(matches!(
            check_messages(&gcx, &original, "test/model"),
            Err(PathCheckError::Denied(_))
        ));
        redact_chat_context(&gcx, &mut provider_copy, "test/model").unwrap();
        assert!(check_messages(&gcx, &provider_copy, "test/model").is_ok());
        assert_eq!(
            provider_copy[1].extra["event"]["payload"]["code"],
            "privacy_restricted"
        );
        assert_eq!(
            provider_copy[1].extra["event"]["payload"]["affected_content"]["withheld"][0]
                ["position"],
            2
        );
        assert_eq!(provider_copy[2].role, "tool");
        assert_eq!(provider_copy[2].tool_call_id, "provider-call");
        assert!(provider_copy[2]
            .content
            .content_text_only()
            .contains("privacy_restricted"));
        assert_eq!(provider_copy[3].content, prompt.content);
        let wire = serde_json::to_string(&provider_copy).unwrap();
        assert!(wire.contains("allowed excerpt"));
        assert!(!wire.contains("deny sentinel"));
        assert!(!wire.contains("denied-name.txt"));
        assert!(original[0]
            .content
            .content_text_only()
            .contains("deny sentinel"));
        let before = serde_json::to_value(&provider_copy).unwrap();
        redact_chat_context(&gcx, &mut provider_copy, "test/model").unwrap();
        assert_eq!(serde_json::to_value(provider_copy).unwrap(), before);
    }

    #[tokio::test]
    async fn committed_filename_audit_ignores_same_root_workspace_publication() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let root = gcx.cache_dir.join("workspace");
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
        gcx.privacy_policy_load.write().unwrap().policy = Arc::new(PrivacyPolicy {
            enabled: Some(true),
            blocked: vec!["**/blocked.txt".into()],
            ..Default::default()
        });
        let before = gcx.client_state.workspace_generation();
        super::super::publish_test_filename_inputs(&gcx);
        DURING_FILENAME_AUDIT.with(|slot| {
            let gcx = gcx.clone();
            *slot.borrow_mut() = Some(Box::new(move || {
                gcx.client_state_refresh.workspace_changed(&gcx);
            }));
        });
        let destination = super::super::records::provider_destination("test/model");
        let ordinary = root.join("ordinary.txt");
        let result = check_paths(&gcx, &destination, [ordinary.as_path()]);
        assert_ne!(gcx.client_state.workspace_generation(), before);
        assert!(
            result.is_ok(),
            "same roots must not invalidate the audit: {result:?}"
        );
        let blocked = root.join("blocked.txt");
        assert!(matches!(
            check_paths(&gcx, &destination, [blocked.as_path()]),
            Err(PathCheckError::Denied(reason)) if reason.contains("blocked.txt")
        ));
    }

    #[tokio::test]
    async fn cold_filename_mapping_read_does_not_block_policy_publication() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        gcx.privacy_policy_load.write().unwrap().policy = Arc::new(PrivacyPolicy {
            enabled: Some(true),
            ..Default::default()
        });
        let visited = Arc::new(std::sync::atomic::AtomicBool::new(false));
        super::super::publish_test_filename_inputs(&gcx);
        DURING_FILENAME_AUDIT.with(|slot| {
            let gcx = gcx.clone();
            let visited = visited.clone();
            *slot.borrow_mut() = Some(Box::new(move || {
                let mut installed = gcx
                    .privacy_policy_load
                    .try_write()
                    .expect("cold mapping read must not hold the policy lock");
                installed.policy = Arc::new(PrivacyPolicy {
                    enabled: Some(true),
                    blocked: vec!["**/tightened.txt".into()],
                    ..Default::default()
                });
                drop(installed);
                super::super::publish_test_filename_inputs(&gcx);
                visited.store(true, std::sync::atomic::Ordering::Relaxed);
            }));
        });
        let path = gcx.cache_dir.join("tightened.txt");
        let destination = super::super::records::provider_destination("test/model");
        let result = check_paths(&gcx, &destination, [path.as_path()]);
        assert!(
            visited.load(std::sync::atomic::Ordering::Relaxed),
            "expected an audit publication"
        );
        assert!(
            result.is_ok(),
            "the current audit uses its previously committed policy"
        );
        assert!(matches!(check_paths(&gcx, &destination, [path.as_path()]),
            Err(PathCheckError::Denied(reason)) if reason.contains("tightened.txt")));
    }

    #[tokio::test]
    async fn cold_filename_audit_accepts_workspace_that_returns_to_same_roots() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let first = gcx.cache_dir.join("first");
        let second = gcx.cache_dir.join("second");
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![first.clone()];
        gcx.privacy_policy_load.write().unwrap().policy = Arc::new(PrivacyPolicy {
            enabled: Some(true),
            ..Default::default()
        });
        super::super::publish_test_filename_inputs(&gcx);
        DURING_FILENAME_AUDIT.with(|slot| {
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
        check_paths(&gcx, &destination, [path.as_path()]).unwrap();
        assert_eq!(
            *gcx.documents_state.workspace_folders.lock().unwrap(),
            vec![first]
        );
        check_paths(&gcx, &destination, [path.as_path()]).unwrap();
    }

    #[tokio::test]
    async fn committed_filename_audit_does_not_wait_for_policy_or_workspace_writers() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        gcx.privacy_policy_load.write().unwrap().policy = Arc::new(PrivacyPolicy {
            enabled: Some(true),
            blocked: vec!["**/blocked.txt".into()],
            ..Default::default()
        });
        super::super::publish_test_filename_inputs(&gcx);
        let policy = gcx.privacy_policy_load.write().unwrap();
        let workspaces = gcx.documents_state.workspace_folders.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let audit_gcx = gcx.clone();
        let audit = std::thread::spawn(move || {
            let gcx = audit_gcx;
            let destination = super::super::records::provider_destination("test/model");
            let ordinary = gcx.cache_dir.join("ordinary.txt");
            let blocked = gcx.cache_dir.join("blocked.txt");
            let result = (
                check_paths(&gcx, &destination, [ordinary.as_path()]),
                check_paths(&gcx, &destination, [blocked.as_path()]),
            );
            let _ = tx.send(result);
        });
        let result = rx.recv_timeout(std::time::Duration::from_secs(5));
        drop(workspaces);
        drop(policy);
        audit.join().unwrap();
        let (ordinary, blocked) = result.expect("audit waited for policy or workspace publication");
        ordinary.unwrap();
        assert!(matches!(blocked, Err(PathCheckError::Denied(_))));
    }

    #[tokio::test]
    async fn committed_filename_audit_does_not_mix_old_policy_with_new_mappings() {
        use crate::files_correction::RegisteredWorktreePathMapping;

        let gcx = crate::global_context::tests::make_test_gcx().await;
        let source = gcx.cache_dir.join("source");
        std::fs::create_dir(&source).unwrap();
        let source = dunce::canonicalize(source).unwrap();
        let alias = source.with_file_name("worktree");
        let source_path = source.join("private.txt");
        let alias_path = alias.join("private.txt");
        let old_policy = Arc::new(PrivacyPolicy {
            enabled: Some(true),
            blocked: vec![alias_path.to_string_lossy().into_owned()],
            ..Default::default()
        });
        let mut scope = super::super::PolicyWorkspace::capture(&gcx).unwrap();
        scope.mappings = Arc::new(vec![RegisteredWorktreePathMapping {
            root: alias,
            source_root: source.clone(),
            copy_of: source,
            adopted: false,
        }]);
        let old = PolicyLoad {
            policy: old_policy.clone(),
            ..Default::default()
        };
        FilenameSnapshot::publish(&gcx, &old, &scope);
        let destination = super::super::records::provider_destination("test/model");
        let denied = || {
            matches!(
                check_paths(&gcx, &destination, [source_path.as_path()]),
                Err(PathCheckError::Denied(_))
            )
        };
        assert!(denied());

        // The mapping removal and tightened rules are not committed separately.
        scope.mappings = Arc::default();
        let mut policy = (*old_policy).clone();
        policy
            .blocked
            .push(source_path.to_string_lossy().into_owned());
        let new = PolicyLoad {
            policy: Arc::new(policy),
            ..Default::default()
        };
        assert!(
            denied(),
            "audit must retain the committed alias before publication"
        );
        FilenameSnapshot::publish(&gcx, &new, &scope);
        assert!(
            denied(),
            "audit must enforce the new policy after publication"
        );
    }

    #[tokio::test]
    async fn held_poisoned_filename_memo_still_refuses_audit() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        gcx.privacy_policy_load.write().unwrap().policy = Arc::new(PrivacyPolicy {
            enabled: Some(true),
            ..Default::default()
        });
        super::super::publish_test_filename_inputs(&gcx);
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _held = gcx.filename_privacy.decisions.lock().unwrap();
            panic!("fixture poisons the filename memo");
        }));
        assert!(poisoned.is_err());
        let _held = match gcx.filename_privacy.decisions.lock() {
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
        super::super::publish_test_filename_inputs(&gcx);

        let held = gcx.filename_privacy.decisions.lock().unwrap();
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
        })
        .await;
        drop(held);
        let (allowed, denied) = match result {
            Ok(result) => result.unwrap(),
            Err(_) => {
                drop(audit.await.unwrap());
                panic!("enabled filename audit waited for an unrelated decision-cache holder");
            }
        };
        allowed.unwrap();
        assert!(
            matches!(denied, Err(PathCheckError::Denied(reason)) if reason.contains("blocked.txt"))
        );
    }
}
