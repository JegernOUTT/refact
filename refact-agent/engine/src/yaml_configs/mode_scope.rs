//! Committed, scope-correct resolution of a chat's mode and customization registry for prompts
//! and tool policy. Nothing here waits for a session lock or for a registry rebuild.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use refact_chat_api::{AdmissionScope, ThreadParams, WorktreeMeta};

use crate::chat::types::ChatSession;
use crate::global_context::GlobalContext;
use crate::client_state::refresh::FreshChatModes;
use crate::yaml_configs::customization_registry::{
    get_project_registry_for_root, map_legacy_mode_to_id, resolve_mode_for_model,
    resolve_subagent_for_model,
};
use crate::yaml_configs::customization_types::{ModeConfig, ProjectRegistry, SubagentConfig};

/// Why a step is refused when its chat's scope cannot be known without waiting.
pub const CHAT_SCOPE_UNAVAILABLE: &str =
    "This chat's project scope is unavailable while the chat is being updated; try again.";

/// The trusted scope a chat's modes resolve in.
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", content = "root", rename_all = "snake_case")]
pub enum ModeScope {
    /// No workspace: global modes only.
    Global,
    /// Global modes merged with one project's modes. The root is canonical.
    Project(PathBuf),
}

impl ModeScope {
    /// A worktree chat resolves in the project its worktree is registered to and any other chat
    /// in its own project root; a chat bound to no project resolves as a new chat is admitted.
    pub(crate) fn for_chat(
        gcx: &GlobalContext,
        project_root: Option<&Path>,
        worktree: Option<&WorktreeMeta>,
        admission_scope: Option<&ModeScope>,
    ) -> Self {
        match (worktree, project_root, admission_scope) {
            (Some(worktree), _, _) => Self::Project(canonical(&registered_project(gcx, worktree))),
            (None, Some(root), _) => Self::Project(canonical(root)),
            (None, None, Some(scope)) => scope.clone(),
            (None, None, None) => Self::for_new_chat(gcx),
        }
    }

    /// Detached subchats have no live owner to consult again after invocation capture.
    pub fn for_detached_chat(gcx: &GlobalContext, worktree: Option<&WorktreeMeta>) -> Self {
        Self::for_chat(gcx, None, worktree, None)
    }

    /// The scope a new chat is admitted in: the root of the committed fresh-chat modes of the
    /// current workspace, or that workspace's project before any are committed.
    pub fn for_new_chat(gcx: &GlobalContext) -> Self {
        let (root, committed) = committed_fresh_modes(gcx);
        Self::from_fresh_chat_modes(root, committed)
    }

    /// Resolves the admission scope from workspace folders already captured by the caller.
    pub(crate) fn for_new_chat_with_folders(gcx: &GlobalContext, folders: &[PathBuf]) -> Self {
        let (root, committed) = fresh_modes_for_folders(gcx, folders);
        Self::from_fresh_chat_modes(root, committed)
    }

    fn from_fresh_chat_modes(
        root: Option<PathBuf>,
        committed: Option<Result<Arc<FreshChatModes>, String>>,
    ) -> Self {
        match committed {
            Some(Ok(modes)) if modes.has_workspace => Self::Project(modes.storage_root.clone()),
            Some(Ok(_)) => Self::Global,
            _ => root.map_or(Self::Global, |root| Self::Project(canonical(&root))),
        }
    }

    /// The scope of a tool catalog: a worktree execution scope resolves in its registered
    /// project; a catalog without one in a new chat's scope.
    pub(crate) fn for_catalog(gcx: &GlobalContext, execution_scope: Option<&str>) -> Self {
        match execution_scope {
            Some(root) => {
                let root = canonical(Path::new(root));
                Self::Project(canonical(&registered_source(gcx, &root).unwrap_or(root)))
            }
            None => Self::for_new_chat(gcx),
        }
    }

    /// The scope a restored chat bound to no project root or worktree was admitted in. A
    /// trajectory stored in a project's `.refact` belongs to that project, whatever it records,
    /// because a repository can write there; one in global storage keeps the scope it recorded.
    /// `None` without provenance (also global storage that recorded none): the caller admits it
    /// as base did, in the new-chat scope, and pins that.
    pub(crate) fn for_restored(
        gcx: &GlobalContext,
        source_path: &Path,
        recorded: Option<&AdmissionScope>,
    ) -> Option<Self> {
        // Containment is decided on one spelling, the plain canonical one: on Windows `dunce`
        // keeps the verbatim `\\?\` prefix of a path it cannot simplify (one longer than
        // MAX_PATH), so a simplified config dir would never contain a long trajectory path.
        let resolved =
            |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        restored_provenance(&resolved(source_path), &resolved(&gcx.config_dir), recorded)
    }

    pub fn root(&self) -> Option<&Path> {
        match self {
            Self::Global => None,
            Self::Project(root) => Some(root),
        }
    }

    pub fn to_admission(&self) -> AdmissionScope {
        match self {
            Self::Global => AdmissionScope::Global,
            Self::Project(root) => AdmissionScope::Project {
                root: root.clone(),
            },
        }
    }

    /// A recorded scope, spelled as scope roots are now. Chats admitted on Windows before roots
    /// were simplified recorded the verbatim `\\?\` spelling, which never equals the same
    /// project's root today; only that spelling changes, the root is not resolved again.
    pub(crate) fn from_admission(scope: &AdmissionScope) -> Self {
        match scope {
            AdmissionScope::Global => Self::Global,
            AdmissionScope::Project {
                root,
            } => Self::Project(dunce::simplified(root).to_path_buf()),
        }
    }

    pub fn to_catalog(&self) -> refact_runtime_api::CatalogModeScope {
        match self {
            Self::Global => refact_runtime_api::CatalogModeScope::Global,
            Self::Project(root) => refact_runtime_api::CatalogModeScope::Project(root.clone()),
        }
    }

    pub fn from_catalog(scope: &refact_runtime_api::CatalogModeScope) -> Self {
        match scope {
            refact_runtime_api::CatalogModeScope::Global => Self::Global,
            refact_runtime_api::CatalogModeScope::Project(root) => Self::Project(root.clone()),
        }
    }
}

/// What a chat's mode scope resolves from: its worktree, else its project root, else the scope
/// it was admitted in. Copied under the chat's lock and resolved outside it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScopeBinding {
    pub worktree: Option<WorktreeMeta>,
    pub project_root: Option<PathBuf>,
    pub admitted: Option<ModeScope>,
}

/// A chat's scope binding as the session store's readers see it without the chat's lock. Each
/// chat owns its own; the store publishes it with that chat as the chat's owner.
pub(crate) type SharedScopeBinding = Arc<parking_lot::RwLock<PublishedScopeBinding>>;

#[derive(Default)]
pub(crate) struct PublishedScopeBinding {
    pub(crate) scope: ScopeBinding,
    pub(crate) tools: Option<Arc<ToolRecoveryBinding>>,
    pub(crate) access: Option<crate::chat::SessionAccessBinding>,
    pub(crate) access_revision: std::sync::Weak<std::sync::atomic::AtomicU64>,
}

/// Minimal execution authority published with the owner, not provider requests or history.
#[derive(Clone)]
pub struct ToolRecoveryBinding {
    pub scope: ScopeBinding,
    pub thread: ThreadParams,
    pub allowed_tools: Vec<String>,
    pub settings_only: bool,
    pub closed: bool,
}

impl ToolRecoveryBinding {
    pub(crate) fn of(session: &ChatSession, scope: ScopeBinding) -> Self {
        let live = &session.thread;
        let allowed_tools = session.active_command.allowed_tools.clone();
        let settings_only = !session.closed
            && session.messages.is_empty()
            && session.last_prompt_messages.is_empty()
            && live.sent_provider_history.is_none()
            && session.draft_message.is_none()
            && session.last_tool_started_at.is_none()
            && session.runtime.state == refact_chat_api::SessionState::Idle
            && session.runtime.python_runs.is_empty()
            && session.runtime.pause_reasons.is_empty()
            && session.runner_lease.is_none()
            && session.project_goal_run.is_none()
            && session.project_goal_execution.is_none()
            && live.task_meta.is_none()
            && live.worktree.is_none()
            && live.parent_id.is_none()
            && live.root_chat_id.is_none()
            && live.link_type.is_none()
            && live.buddy_meta.is_none()
            && !live.autonomous_no_confirm
            && session.active_command.name.is_empty()
            && allowed_tools.is_empty();
        let thread = ThreadParams {
            id: session.chat_id.clone(),
            mode: live.mode.clone(),
            model: crate::chat::effective_generation_model(
                &live.model,
                session.active_command.model_override.as_deref(),
            )
            .to_owned(),
            context_tokens_cap: live.context_tokens_cap,
            worktree: live.worktree.clone(),
            task_meta: live.task_meta.clone(),
            parent_id: live.parent_id.clone(),
            root_chat_id: live.root_chat_id.clone(),
            link_type: live.link_type.clone(),
            autonomous_no_confirm: live.autonomous_no_confirm,
            ..Default::default()
        };
        Self {
            scope,
            thread,
            allowed_tools,
            settings_only,
            closed: session.closed,
        }
    }
}

impl ScopeBinding {
    pub fn of(session: &ChatSession) -> Self {
        Self {
            worktree: session.thread.worktree.clone(),
            project_root: session.work_project_root.clone(),
            admitted: session.admission_scope.clone(),
        }
    }

    pub(crate) fn is_bound(&self) -> bool {
        self.worktree.is_some() || self.project_root.is_some() || self.admitted.is_some()
    }

    /// Filesystem work: call outside locks. A chat not yet admitted resolves as a new chat.
    pub fn resolve(&self, gcx: &GlobalContext) -> ModeScope {
        ModeScope::for_chat(
            gcx,
            self.project_root.as_deref(),
            self.worktree.as_ref(),
            self.admitted.as_ref(),
        )
    }
}

/// Admits a chat bound to no project root, worktree or admission scope in the scope a new chat
/// is admitted in now, once: every later lookup resolves there, whatever the workspace becomes.
pub(crate) async fn pin_admission_scope(
    gcx: &GlobalContext,
    session_arc: &Arc<tokio::sync::Mutex<ChatSession>>,
) {
    if ScopeBinding::of(&*session_arc.lock().await).is_bound() {
        return;
    }
    let scope = ModeScope::for_new_chat(gcx);
    let mut session = session_arc.lock().await;
    if ScopeBinding::of(&session).is_bound() {
        return;
    }
    // Saved with the chat's next snapshot; a restore without it derives the same provenance.
    session.admission_scope = Some(scope);
    session.publish_scope_binding();
    let (chat_id, binding) = (session.chat_id.clone(), session.scope_binding.clone());
    drop(session);
    gcx.chat_sessions
        .refresh_scope(&chat_id, session_arc, binding);
}

/// The current workspace's effective project root and the fresh-chat modes committed for it, also
/// while a republish is pending.
fn committed_fresh_modes(
    gcx: &GlobalContext,
) -> (Option<PathBuf>, Option<Result<Arc<FreshChatModes>, String>>) {
    let folders = gcx
        .documents_state
        .workspace_folders
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    fresh_modes_for_folders(gcx, &folders)
}

fn fresh_modes_for_folders(
    gcx: &GlobalContext,
    folders: &[PathBuf],
) -> (Option<PathBuf>, Option<Result<Arc<FreshChatModes>, String>>) {
    let root = crate::client_state::refresh::effective_fresh_chat_root(gcx, folders);
    let committed = gcx
        .client_state_refresh
        .fresh_chat_modes_for_root(root.as_ref());
    (root, committed)
}

/// The current fresh-chat publication when it governs `scope`, also while a republish is pending.
pub fn captured_fresh_modes(
    gcx: &Arc<GlobalContext>,
    scope: &ModeScope,
) -> Option<Arc<FreshChatModes>> {
    super::customization_registry::committed_modes_in_scope(gcx)
        .filter(|modes| modes_govern_scope(modes, scope))
}

fn modes_govern_scope(modes: &FreshChatModes, scope: &ModeScope) -> bool {
    match scope {
        ModeScope::Project(root) => modes.has_workspace && modes.storage_root == *root,
        ModeScope::Global => !modes.has_workspace,
    }
}

pub(crate) fn governing_fresh_modes(
    gcx: &Arc<GlobalContext>,
    scope: &ModeScope,
) -> Option<Arc<FreshChatModes>> {
    captured_fresh_modes(gcx, scope).or_else(|| {
        let (_, Some(Ok(modes))) = committed_fresh_modes(gcx) else {
            return None;
        };
        modes_govern_scope(&modes, scope).then_some(modes)
    })
}

/// `ModeScope::for_restored` on a trajectory path and config dir resolved to the same spelling:
/// a trajectory in a project's `.refact` belongs to that project, one in global storage keeps the
/// scope it recorded, any other has no provenance. Only the root that is returned is simplified,
/// as every scope root is: on Windows a long trajectory path keeps the verbatim `\\?\` prefix
/// that its project root loses.
fn restored_provenance(
    storage: &Path,
    config_dir: &Path,
    recorded: Option<&AdmissionScope>,
) -> Option<ModeScope> {
    let project = storage
        .ancestors()
        .find(|dir| dir.file_name().is_some_and(|name| name == ".refact"))
        .and_then(Path::parent);
    if let Some(project) = project {
        return Some(ModeScope::Project(dunce::simplified(project).to_path_buf()));
    }
    if !storage.starts_with(config_dir) {
        return None;
    }
    recorded.map(ModeScope::from_admission)
}

/// The canonical spelling of a project root: resolved like every other project root, without
/// Windows' verbatim `\\?\` prefix (a no-op elsewhere), so scopes compare equal to the roots of
/// sessions, workspace folders and registered worktrees.
fn canonical(path: &Path) -> PathBuf {
    dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The project a registered worktree root belongs to.
fn registered_source(gcx: &GlobalContext, root: &Path) -> Option<PathBuf> {
    crate::files_correction::registered_worktree_path_mappings(&gcx.cache_dir)
        .iter()
        .find(|mapping| root == mapping.root)
        .map(|mapping| mapping.source_root.clone())
}

fn registered_project(gcx: &GlobalContext, worktree: &WorktreeMeta) -> PathBuf {
    registered_source(gcx, &canonical(&worktree.root))
        .unwrap_or_else(|| worktree.source_workspace_root.clone())
}

/// Resolve an existing binding without waiting for the owner's mutable session.
/// New-chat callers may choose a fresh scope only when no owner exists.
pub fn chat_mode_scope(gcx: &GlobalContext, thread: &ThreadParams) -> Option<ModeScope> {
    if let Some(scope) = thread.admission_scope.as_ref() {
        return Some(ModeScope::from_admission(scope));
    }
    let chats = std::iter::once(thread.id.as_str()).chain(thread.root_chat_id.as_deref());
    mode_scope_of_chats(gcx, chats, thread.worktree.as_ref())
}

/// Missing owner is distinct from a live, unreadable or unbound owner. Neither can govern a send.
/// Only admission or a committed owner can supply a provider binding, not copied thread metadata.
pub(crate) fn provider_scope_binding(
    gcx: &GlobalContext,
    thread: &ThreadParams,
) -> Result<Option<ScopeBinding>, ()> {
    if let Some(scope) = thread.admission_scope.as_ref() {
        return Ok(Some(ScopeBinding {
            admitted: Some(ModeScope::from_admission(scope)),
            ..Default::default()
        }));
    }
    let chats = std::iter::once(thread.id.as_str()).chain(thread.root_chat_id.as_deref());
    match scope_binding_of_chats(gcx, chats)? {
        Some(binding) if binding.is_bound() => Ok(Some(binding)),
        Some(_) => Err(()),
        None => Ok(None),
    }
}

/// `chat_mode_scope` for a step on behalf of the first of `chats` that is live, such as a
/// subagent its caller launches.
pub fn mode_scope_of_chats<'a>(
    gcx: &GlobalContext,
    chats: impl IntoIterator<Item = &'a str>,
    worktree: Option<&WorktreeMeta>,
) -> Option<ModeScope> {
    if let Some(worktree) = worktree {
        return Some(ModeScope::for_chat(gcx, None, Some(worktree), None));
    }
    scope_binding_of_chats(gcx, chats).ok().map(|binding| {
        binding.map_or_else(
            || ModeScope::for_new_chat(gcx),
            |binding| binding.resolve(gcx),
        )
    })
}

/// `Ok(None)` means no owner; `Err(())` means the owner could not be read without waiting.
fn scope_binding_of_chats<'a>(
    gcx: &GlobalContext,
    chats: impl IntoIterator<Item = &'a str>,
) -> Result<Option<ScopeBinding>, ()> {
    use crate::chat::CommittedScope;
    for id in chats {
        let binding = match gcx.chat_sessions.committed_scope(id) {
            None => continue,
            Some(CommittedScope::Bound(binding)) => binding,
            Some(CommittedScope::Unrecorded(session)) => {
                ScopeBinding::of(&*session.try_lock().map_err(|_| ())?)
            }
        };
        return Ok(Some(binding));
    }
    Ok(None)
}

/// The committed definition of a chat's mode in its scope. The published fresh-chat modes
/// govern their own root, also while a republish is pending; any other scope uses its committed
/// modes. `None` refuses the turn: another mode or scope is never substituted.
pub async fn committed_mode_config(
    gcx: &Arc<GlobalContext>,
    scope: &ModeScope,
    mode_id: &str,
    model_id: Option<&str>,
) -> Option<ModeConfig> {
    let mode_id = map_legacy_mode_to_id(mode_id);
    if let Some(modes) = governing_fresh_modes(gcx, scope) {
        return resolve_mode_for_model(&modes.registry, mode_id, model_id);
    }
    let modes = gcx.committed_registries.modes(gcx, scope).await?;
    resolve_mode_for_model(modes.registry(), mode_id, model_id)
}

/// The committed customization registry of a scope (modes, overrides, subagents, ...). It never
/// waits for a rebuild: the published registry, else the last committed one while a single
/// background load replaces it. A cold scope starts one load and returns `None`.
pub async fn committed_registry(
    gcx: &Arc<GlobalContext>,
    scope: &ModeScope,
) -> Option<Arc<ProjectRegistry>> {
    gcx.committed_registries.registry(gcx, scope).await
}

/// `committed_registry` for a tool catalog, which never waits on a scope its fresh-chat
/// publication activated: until that scope's single background load commits its full registry,
/// `None`, and the catalog built then is replaced once the load's commit advances the key.
pub(crate) async fn committed_registry_for_catalog(
    gcx: &Arc<GlobalContext>,
    scope: &ModeScope,
) -> Option<Arc<ProjectRegistry>> {
    gcx.committed_registries
        .registry_unless_loading(gcx, scope)
        .await
}

/// A subagent's committed definition in a scope, see `committed_registry`.
pub async fn committed_subagent_config(
    gcx: &Arc<GlobalContext>,
    scope: &ModeScope,
    subagent_id: &str,
    model_id: Option<&str>,
) -> Option<SubagentConfig> {
    let registry = committed_registry(gcx, scope).await?;
    resolve_subagent_for_model(&registry, subagent_id, model_id)
}

const MAX_SCOPES: usize = 16;
const REFRESH_DEADLINE: Duration = Duration::from_secs(60);

/// A registry with the sequence its read or load started at: an older one never replaces a newer
/// one.
#[derive(Clone)]
struct Full {
    sequence: u64,
    registry: Arc<ProjectRegistry>,
    /// The customization cache publication it was copied from.
    published: Option<SystemTime>,
    send_snapshot: std::sync::OnceLock<Arc<FreshChatModes>>,
}

struct Committed {
    full: Option<Full>,
    /// The scope's modes as the fresh-chat publication committed them, with its sequence.
    fresh: Option<(u64, Arc<FreshChatModes>)>,
    refresh: Option<(Instant, tokio::task::JoinHandle<()>)>,
    used: Instant,
}

impl Committed {
    fn new() -> Self {
        Self {
            full: None,
            fresh: None,
            refresh: None,
            used: Instant::now(),
        }
    }

    fn sequence(&self) -> u64 {
        let full = self.full.as_ref().map_or(0, |full| full.sequence);
        full.max(self.fresh.as_ref().map_or(0, |(sequence, _)| *sequence))
    }

    /// The newer of the scope's committed registry and fresh-chat publication.
    fn modes(&self) -> Option<CommittedModes> {
        match (&self.full, &self.fresh) {
            (Some(full), Some((sequence, _))) if full.sequence > *sequence => {
                Some(CommittedModes::Registry(full.registry.clone()))
            }
            (_, Some((_, fresh))) => Some(CommittedModes::Fresh(fresh.clone())),
            (Some(full), None) => Some(CommittedModes::Registry(full.registry.clone())),
            (None, None) => None,
        }
    }
}

/// A scope's committed modes: its customization registry or its fresh-chat publication.
pub(crate) enum CommittedModes {
    Registry(Arc<ProjectRegistry>),
    Fresh(Arc<FreshChatModes>),
}

impl CommittedModes {
    pub(crate) fn registry(&self) -> &ProjectRegistry {
        match self {
            Self::Registry(registry) => registry,
            Self::Fresh(modes) => &modes.registry,
        }
    }
}

/// The last committed customization registry and fresh-chat modes per scope. A published
/// registry is read without waiting; after an invalidation the last committed copy is served
/// while one background load, which stops at shutdown and after a deadline, replaces it. A cold
/// scope starts that load and returns no policy. A read or load older than a commit evicted
/// since never re-enters, and every newly committed registry advances the tool-catalog key.
#[derive(Default)]
pub struct CommittedRegistries {
    sequence: AtomicU64,
    scopes: Mutex<HashMap<ModeScope, Committed>>,
    /// Per scope, the newest sequence committed before its eviction. Taken after `scopes`.
    floors: Mutex<HashMap<ModeScope, u64>>,
}

impl CommittedRegistries {
    /// The committed policy publication for this scope, without starting loads.
    pub fn publication(&self, scope: &ModeScope) -> Option<u64> {
        self.scopes()
            .get(scope)
            .map(Committed::sequence)
            .filter(|sequence| *sequence != 0)
    }

    /// Holds the publication stable across a synchronous result commit.
    pub(crate) fn pin_publication(
        &self,
        scope: &ModeScope,
        publication: u64,
    ) -> Option<impl Drop + '_> {
        let guard = self.scopes();
        (guard.get(scope).map(Committed::sequence) == Some(publication)).then_some(guard)
    }

    fn next(&self) -> u64 {
        self.sequence.fetch_add(1, Ordering::AcqRel) + 1
    }

    fn scopes(&self) -> std::sync::MutexGuard<'_, HashMap<ModeScope, Committed>> {
        self.scopes.lock().unwrap_or_else(|e| e.into_inner())
    }

    async fn registry(
        &self,
        gcx: &Arc<GlobalContext>,
        scope: &ModeScope,
    ) -> Option<Arc<ProjectRegistry>> {
        if let Some(registry) = self.from_published(gcx, scope) {
            return Some(registry);
        }
        self.serve(gcx, scope, |entry| {
            entry.full.as_ref().map(|full| full.registry.clone())
        })
    }

    async fn registry_unless_loading(
        &self,
        gcx: &Arc<GlobalContext>,
        scope: &ModeScope,
    ) -> Option<Arc<ProjectRegistry>> {
        if let Some(registry) = self.from_published(gcx, scope) {
            return Some(registry);
        }
        let loading = match self.scopes().get_mut(scope) {
            Some(entry) if entry.full.is_none() && entry.fresh.is_some() => {
                Self::refresh(gcx, scope, entry);
                true
            }
            _ => false,
        };
        if loading {
            return None;
        }
        self.registry(gcx, scope).await
    }

    /// Pins a previously committed scope for Send without starting a load or reading disk.
    pub(crate) fn send_modes_snapshot(
        &self,
        gcx: &GlobalContext,
        scope: &ModeScope,
    ) -> Option<Arc<FreshChatModes>> {
        let mut scopes = self.scopes();
        let entry = scopes.get_mut(scope)?;
        entry.used = Instant::now();
        let full = match (&entry.full, &entry.fresh) {
            (Some(full), fresh)
                if fresh
                    .as_ref()
                    .is_none_or(|(sequence, _)| full.sequence > *sequence) =>
            {
                full
            }
            (_, Some((_, modes))) => return Some(modes.clone()),
            _ => return None,
        };
        Some(
            full.send_snapshot
                .get_or_init(|| {
                    let root = scope.root().map(Path::to_path_buf);
                    let storage_root = root.clone().unwrap_or_else(|| gcx.config_dir.clone());
                    gcx.client_state_refresh.modes_snapshot(
                        root,
                        storage_root,
                        full.registry.clone(),
                    )
                })
                .clone(),
        )
    }

    async fn modes(&self, gcx: &Arc<GlobalContext>, scope: &ModeScope) -> Option<CommittedModes> {
        if let Some(registry) = self.from_published(gcx, scope) {
            return Some(CommittedModes::Registry(registry));
        }
        self.serve(gcx, scope, Committed::modes)
    }

    /// The scope's registry in the customization cache, committed: shared as long as it is the
    /// same publication, copied once per new one.
    fn from_published(
        &self,
        gcx: &GlobalContext,
        scope: &ModeScope,
    ) -> Option<Arc<ProjectRegistry>> {
        let sequence = self.next();
        let key = scope
            .root()
            .map_or_else(|| gcx.config_dir.clone(), Path::to_path_buf);
        let cache = gcx.project_registry_cache.try_read().ok()?;
        let cached = cache.get(&key)?;
        {
            let mut scopes = self.scopes();
            if let Some(entry) = scopes.get_mut(scope) {
                if let Some(full) = entry
                    .full
                    .as_ref()
                    .filter(|full| full.published == Some(cached.last_scan))
                {
                    entry.used = Instant::now();
                    return Some(full.registry.clone());
                }
            }
        }
        let full = Full {
            sequence,
            registry: Arc::new(cached.registry.clone()),
            published: Some(cached.last_scan),
            send_snapshot: Default::default(),
        };
        drop(cache);
        Some(self.commit(gcx, scope, full))
    }

    /// Serves what `pick` finds for a committed scope and starts one background load to replace
    /// it; `None` for a scope with nothing committed.
    fn serve<T>(
        &self,
        gcx: &Arc<GlobalContext>,
        scope: &ModeScope,
        pick: impl FnOnce(&Committed) -> Option<T>,
    ) -> Option<T> {
        let mut scopes = self.scopes();
        if !scopes.contains_key(scope) {
            let mut floors = self.floors.lock().unwrap_or_else(|e| e.into_inner());
            Self::make_room(&mut scopes, &mut floors);
            scopes.insert(scope.clone(), Committed::new());
        }
        let entry = scopes.get_mut(scope).expect("inserted above");
        let served = pick(entry);
        entry.used = Instant::now();
        Self::refresh(gcx, scope, entry);
        served
    }

    /// Starts the scope's single background load unless one is running.
    fn refresh(gcx: &Arc<GlobalContext>, scope: &ModeScope, entry: &mut Committed) {
        let running = entry.refresh.as_ref().is_some_and(|(started, task)| {
            !task.is_finished() && started.elapsed() < REFRESH_DEADLINE
        });
        if running {
            return;
        }
        if let Some((_, task)) = entry.refresh.take() {
            task.abort();
        }
        let (gcx, scope) = (gcx.clone(), scope.clone());
        let task = tokio::spawn(async move {
            let committed = &gcx.committed_registries;
            tokio::select! {
                _ = gcx.shutdown.cancelled() => {}
                loaded = tokio::time::timeout(REFRESH_DEADLINE, committed.load(&gcx, &scope)) => {
                    if let Ok(Some(full)) = loaded {
                        committed.refresh_existing(&gcx, &scope, full);
                    }
                }
            }
        });
        entry.refresh = Some((Instant::now(), task));
    }

    /// One disk load of the scope's registry, with the sequence it started at.
    async fn load(&self, gcx: &Arc<GlobalContext>, scope: &ModeScope) -> Option<Full> {
        let sequence = self.next();
        let loaded =
            get_project_registry_for_root(gcx.clone(), scope.root().map(Path::to_path_buf), false)
                .await
                .inspect_err(|error| {
                    tracing::warn!("customization for {scope:?} is unavailable: {error}")
                })
                .ok()?;
        Some(Full {
            sequence,
            registry: Arc::new(loaded),
            published: None,
            send_snapshot: Default::default(),
        })
    }

    /// Commits a registry read or loaded for `scope` unless a newer one is committed, or was
    /// committed before the scope's eviction; returns the registry the caller should use.
    fn commit(&self, gcx: &GlobalContext, scope: &ModeScope, full: Full) -> Arc<ProjectRegistry> {
        let mut scopes = self.scopes();
        if !scopes.contains_key(scope) {
            let mut floors = self.floors.lock().unwrap_or_else(|e| e.into_inner());
            if floors
                .get(scope)
                .is_some_and(|floor| *floor > full.sequence)
            {
                return full.registry;
            }
            Self::make_room(&mut scopes, &mut floors);
            scopes.insert(scope.clone(), Committed::new());
        }
        let entry = scopes.get_mut(scope).expect("inserted above");
        entry.used = Instant::now();
        if let Some(current) = entry
            .full
            .as_ref()
            .filter(|current| current.sequence > full.sequence)
        {
            return current.registry.clone();
        }
        let registry = full.registry.clone();
        entry.full = Some(full);
        drop(scopes);
        advance_publication(gcx);
        registry
    }

    /// A background load only replaces a scope that is still committed.
    fn refresh_existing(&self, gcx: &GlobalContext, scope: &ModeScope, full: Full) {
        let mut scopes = self.scopes();
        let Some(entry) = scopes.get_mut(scope) else {
            return;
        };
        if entry
            .full
            .as_ref()
            .is_some_and(|current| current.sequence > full.sequence)
        {
            return;
        }
        entry.full = Some(full);
        drop(scopes);
        advance_publication(gcx);
    }

    /// Evicts the least recently used scope when full, remembering its newest commit.
    fn make_room(scopes: &mut HashMap<ModeScope, Committed>, floors: &mut HashMap<ModeScope, u64>) {
        if scopes.len() < MAX_SCOPES {
            return;
        }
        let oldest = scopes
            .iter()
            .min_by_key(|(_, entry)| entry.used)
            .map(|(scope, _)| scope.clone());
        if let Some((oldest, entry)) = oldest.and_then(|oldest| scopes.remove_entry(&oldest)) {
            let sequence = entry.sequence();
            if let Some((_, task)) = entry.refresh {
                task.abort();
            }
            let floor = floors.entry(oldest).or_default();
            *floor = (*floor).max(sequence);
        }
    }

    /// Retains a fresh-chat publication of modes for its scope, so chats bound there keep
    /// resolving its committed modes after another root becomes effective. A scope with no
    /// committed registry starts its single load in the background.
    pub(crate) fn fresh_modes_published(
        &self,
        gcx: &Arc<GlobalContext>,
        modes: &Arc<FreshChatModes>,
    ) {
        let scope = if modes.has_workspace {
            ModeScope::Project(modes.storage_root.clone())
        } else {
            ModeScope::Global
        };
        let sequence = self.next();
        let mut scopes = self.scopes();
        if !scopes.contains_key(&scope) {
            let mut floors = self.floors.lock().unwrap_or_else(|e| e.into_inner());
            Self::make_room(&mut scopes, &mut floors);
            scopes.insert(scope.clone(), Committed::new());
        }
        let entry = scopes.get_mut(&scope).expect("inserted above");
        entry.used = Instant::now();
        entry.fresh = Some((sequence, modes.clone()));
        if entry.full.is_none() {
            Self::refresh(gcx, &scope, entry);
        }
        drop(scopes);
        advance_publication(gcx);
    }

    /// Waits for background loads started so far.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn settle(&self) {
        let tasks = self
            .scopes()
            .values_mut()
            .filter_map(|entry| entry.refresh.take().map(|(_, task)| task))
            .collect::<Vec<_>>();
        for task in tasks {
            let _ = task.await;
        }
    }
}

/// A newly committed registry or fresh-chat publication: tool catalogs built before it are
/// never served after it.
fn advance_publication(gcx: &GlobalContext) {
    gcx.tool_catalog_generations.advance_registry_publication();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::yaml_configs::customization_registry::invalidate_customization_caches;
    use crate::yaml_configs::customization_registry::tests::hold_registry_loads;

    fn project_with_mode(temp: &tempfile::TempDir, name: &str) -> PathBuf {
        let root = dunce::canonicalize(temp.path()).unwrap().join(name);
        let modes = root.join(".refact/modes");
        std::fs::create_dir_all(&modes).unwrap();
        std::fs::write(
            modes.join("scoped_fixture.yaml"),
            "schema_version: 1\nid: scoped_fixture\nprompt: SCOPED\n",
        )
        .unwrap();
        root
    }

    fn full(committed: &CommittedRegistries, sequence: Option<u64>) -> Full {
        Full {
            sequence: sequence.unwrap_or_else(|| committed.next()),
            registry: Arc::new(ProjectRegistry::default()),
            published: None,
            send_snapshot: Default::default(),
        }
    }

    #[tokio::test]
    async fn committed_registry_never_waits_for_a_reload_and_a_cold_scope_loads_once() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let root = project_with_mode(&temp, "warm");
        let scope = ModeScope::Project(root.clone());
        let full = gcx.committed_registries.load(&gcx, &scope).await.unwrap();
        let first = gcx.committed_registries.commit(&gcx, &scope, full);
        assert!(first.modes.contains_key("scoped_fixture"));

        let held = hold_registry_loads(&gcx, &root);
        invalidate_customization_caches(&gcx, false);
        let served = tokio::time::timeout(Duration::from_secs(5), committed_registry(&gcx, &scope))
            .await
            .expect("a committed scope waited for its held reload")
            .unwrap();
        assert!(Arc::ptr_eq(&first, &served));
        let mode = tokio::time::timeout(
            Duration::from_secs(5),
            committed_mode_config(&gcx, &scope, "scoped_fixture", None),
        )
        .await
        .expect("mode resolution waited for the held reload");
        assert_eq!(mode.unwrap().prompt, "SCOPED");

        let cold_root = project_with_mode(&temp, "cold");
        let cold = ModeScope::Project(cold_root.clone());
        let cold_gate = hold_registry_loads(&gcx, &cold_root);
        assert!(committed_registry(&gcx, &cold).await.is_none());
        assert!(committed_mode_config(&gcx, &cold, "scoped_fixture", None)
            .await
            .is_none());
        let task_id = gcx.committed_registries.scopes()[&cold]
            .refresh
            .as_ref()
            .unwrap()
            .1
            .id();
        assert!(committed_registry(&gcx, &cold).await.is_none());
        assert_eq!(
            task_id,
            gcx.committed_registries.scopes()[&cold]
                .refresh
                .as_ref()
                .unwrap()
                .1
                .id()
        );
        cold_gate.close();
        held.close();
        gcx.committed_registries.settle().await;
        assert!(committed_registry(&gcx, &cold)
            .await
            .unwrap()
            .modes
            .contains_key("scoped_fixture"));

        gcx.committed_registries.settle().await;
        let reloaded = committed_registry(&gcx, &scope).await.unwrap();
        assert!(reloaded.modes.contains_key("scoped_fixture"));
    }

    #[tokio::test]
    async fn a_published_registry_is_shared_and_its_publication_advances_the_catalog_key() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let root = project_with_mode(&temp, "shared");
        let scope = ModeScope::Project(root.clone());
        let publication = || {
            gcx.tool_catalog_generations
                .registry_publication
                .load(Ordering::Acquire)
        };
        // The cold load publishes the registry; the next read commits that publication once.
        assert!(committed_registry(&gcx, &scope).await.is_none());
        gcx.committed_registries.settle().await;
        let first = committed_registry(&gcx, &scope).await.unwrap();
        let committed = publication();
        let again = committed_registry(&gcx, &scope).await.unwrap();
        assert!(
            Arc::ptr_eq(&first, &again),
            "the same publication was copied again"
        );
        assert_eq!(
            publication(),
            committed,
            "an unchanged registry advanced the key"
        );
        invalidate_customization_caches(&gcx, false);
        let _ = committed_registry(&gcx, &scope).await.unwrap();
        gcx.committed_registries.settle().await;
        let reloaded = committed_registry(&gcx, &scope).await.unwrap();
        assert!(!Arc::ptr_eq(&first, &reloaded));
        assert!(
            publication() > committed,
            "a new publication left the key unchanged"
        );
    }

    #[tokio::test]
    async fn a_read_older_than_an_evicted_commit_never_reenters_however_many_scopes_follow() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let committed = &gcx.committed_registries;
        let first = ModeScope::Project(PathBuf::from("/r4-floor/first"));
        let older = full(committed, None);
        committed.commit(&gcx, &first, full(committed, None));
        // Far more scopes than any bounded tombstone set would remember.
        for index in 0..(MAX_SCOPES * 8) {
            let scope = ModeScope::Project(PathBuf::from(format!("/r4-floor/{index}")));
            committed.commit(&gcx, &scope, full(committed, None));
            std::thread::sleep(Duration::from_micros(50));
        }
        let present = || committed.scopes().contains_key(&first);
        assert!(!present(), "the fixture must evict the first scope");
        committed.commit(&gcx, &first, older);
        assert!(
            !present(),
            "a read older than the evicted commit reinserted its scope"
        );
        committed.commit(&gcx, &first, full(committed, None));
        assert!(present(), "a newer read must commit again");
    }

    #[tokio::test]
    async fn a_fresh_publication_serves_its_scope_without_waiting_after_another_root_takes_over() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let root = project_with_mode(&temp, "published");
        let scope = ModeScope::Project(root.clone());
        let mut registry = ProjectRegistry::default();
        let mut mode: ModeConfig =
            serde_yaml::from_str("schema_version: 1\nid: scoped_fixture\nprompt: PUBLISHED\n")
                .unwrap();
        mode.id = "scoped_fixture".into();
        registry.modes.insert("scoped_fixture".into(), mode);
        let held = hold_registry_loads(&gcx, &root);
        gcx.committed_registries.fresh_modes_published(
            &gcx,
            &Arc::new(FreshChatModes {
                registry: Arc::new(registry),
                policy_id: 1,
                storage_root: root.clone(),
                has_workspace: true,
                effective_project_root: Some(root.clone()),
            }),
        );
        let mode = tokio::time::timeout(
            Duration::from_secs(5),
            committed_mode_config(&gcx, &scope, "scoped_fixture", None),
        )
        .await
        .expect("a scope with a fresh-chat publication waited for its held registry load")
        .unwrap();
        assert_eq!(mode.prompt, "PUBLISHED");
        held.close();
        gcx.committed_registries.settle().await;
        let mode = committed_mode_config(&gcx, &scope, "scoped_fixture", None)
            .await
            .unwrap();
        assert_eq!(
            mode.prompt, "SCOPED",
            "the scope's own load never replaced the publication"
        );
    }

    #[tokio::test]
    async fn a_background_load_stops_at_shutdown() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let root = project_with_mode(&temp, "shutdown");
        let scope = ModeScope::Project(root.clone());
        let _held = hold_registry_loads(&gcx, &root);
        assert!(committed_registry(&gcx, &scope).await.is_none());
        assert!(gcx.committed_registries.scopes()[&scope].refresh.is_some());
        gcx.shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(5), gcx.committed_registries.settle())
            .await
            .expect("a background load outlived shutdown");
    }

    #[test]
    fn a_restored_chat_belongs_to_the_project_its_trajectory_is_stored_in() {
        let temp = tempfile::tempdir().unwrap();
        let project = dunce::canonicalize(temp.path()).unwrap().join("stored");
        let path = project.join(".refact/trajectories/chat.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{}").unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let gcx = runtime.block_on(crate::global_context::tests::make_test_gcx());
        let foreign = AdmissionScope::Project {
            root: PathBuf::from("/elsewhere"),
        };
        assert_eq!(
            ModeScope::for_restored(&gcx, &path, Some(&foreign)),
            Some(ModeScope::Project(project)),
            "a recorded scope overrode the project the trajectory is stored in"
        );
        let global = gcx.config_dir.join("trajectories/chat.json");
        std::fs::create_dir_all(global.parent().unwrap()).unwrap();
        std::fs::write(&global, "{}").unwrap();
        assert_eq!(
            ModeScope::for_restored(&gcx, &global, None),
            None,
            "global storage without a recorded scope has no provenance"
        );
        assert_eq!(
            ModeScope::for_restored(&gcx, &global, Some(&AdmissionScope::Global)),
            Some(ModeScope::Global)
        );
        assert_eq!(
            ModeScope::for_restored(&gcx, &global, Some(&foreign)),
            Some(ModeScope::Project(PathBuf::from("/elsewhere")))
        );
        let elsewhere = temp.path().join("loose.json");
        std::fs::write(&elsewhere, "{}").unwrap();
        assert_eq!(ModeScope::for_restored(&gcx, &elsewhere, None), None);
    }

    #[test]
    fn restore_provenance_is_decided_on_the_paths_as_given() {
        let config = Path::new("/home/dev/.config/refact");
        let recorded = AdmissionScope::Project {
            root: PathBuf::from("/home/dev/recorded"),
        };
        let stored = Path::new("/home/dev/repo/.refact/trajectories/chat.json");
        assert_eq!(
            restored_provenance(stored, config, Some(&recorded)),
            Some(ModeScope::Project(PathBuf::from("/home/dev/repo"))),
            "a recorded scope overrode the project the trajectory is stored in"
        );
        let global = config.join("trajectories").join("chat.json");
        assert_eq!(
            restored_provenance(&global, config, Some(&recorded)),
            Some(ModeScope::Project(PathBuf::from("/home/dev/recorded")))
        );
        assert_eq!(
            restored_provenance(&global, config, Some(&AdmissionScope::Global)),
            Some(ModeScope::Global)
        );
        assert_eq!(restored_provenance(&global, config, None), None);
        let loose = Path::new("/home/dev/loose.json");
        assert_eq!(restored_provenance(loose, config, Some(&recorded)), None);
    }

    /// A recorded root is trusted as recorded: reading it back resolves nothing on disk.
    #[cfg(unix)]
    #[test]
    fn a_recorded_admission_root_is_not_resolved_again() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target");
        std::fs::create_dir(&target).unwrap();
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let recorded = AdmissionScope::Project {
            root: link.clone(),
        };
        assert_eq!(
            ModeScope::from_admission(&recorded),
            ModeScope::Project(link)
        );
        assert_eq!(
            ModeScope::from_admission(&AdmissionScope::Global),
            ModeScope::Global
        );
    }

    /// A chat admitted on Windows before scope roots were simplified recorded its root with the
    /// verbatim prefix. Restored, it is governed by its project's fresh-chat publication, like a
    /// chat admitted today, instead of missing it and loading a registry of its own.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_legacy_verbatim_admission_root_is_governed_by_its_project_publication() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let root = project_with_mode(&temp, "legacy");
        let legacy = std::fs::canonicalize(&root).unwrap();
        assert!(legacy.to_string_lossy().starts_with(r"\\?\"), "{legacy:?}");
        let restored = ModeScope::from_admission(&AdmissionScope::Project {
            root: legacy,
        });
        assert_eq!(restored, ModeScope::Project(root.clone()));
        let mut registry = ProjectRegistry::default();
        let mut mode: ModeConfig =
            serde_yaml::from_str("schema_version: 1\nid: scoped_fixture\nprompt: PUBLISHED\n")
                .unwrap();
        mode.id = "scoped_fixture".into();
        registry.modes.insert("scoped_fixture".into(), mode);
        let modes = Arc::new(FreshChatModes {
            registry: Arc::new(registry),
            policy_id: 1,
            storage_root: root.clone(),
            has_workspace: true,
            effective_project_root: Some(root.clone()),
        });
        assert!(modes_govern_scope(&modes, &restored));
        let held = hold_registry_loads(&gcx, &root);
        gcx.committed_registries.fresh_modes_published(&gcx, &modes);
        let mode = tokio::time::timeout(
            Duration::from_secs(5),
            committed_mode_config(&gcx, &restored, "scoped_fixture", None),
        )
        .await
        .expect("the restored chat's scope waited for a registry load of its own")
        .unwrap();
        assert_eq!(mode.prompt, "PUBLISHED");
        held.close();
        gcx.committed_registries.settle().await;
        // A root too long to simplify keeps its spelling, as `canonical` spells it today.
        let long = PathBuf::from(r"\\?\C:\").join("l".repeat(255)).join("repo");
        let recorded = AdmissionScope::Project {
            root: long.clone(),
        };
        assert_eq!(
            ModeScope::from_admission(&recorded),
            ModeScope::Project(long)
        );
    }

    /// On Windows a trajectory path longer than MAX_PATH keeps the verbatim prefix that its
    /// config dir and its project root lose: containment never depends on which of them `dunce`
    /// could simplify, and a project root is spelled as scope roots are.
    #[cfg(windows)]
    #[test]
    fn restore_provenance_survives_a_trajectory_path_too_long_to_simplify() {
        let long = "l".repeat(250);
        let config = PathBuf::from(r"\\?\C:\Users\dev\.config\refact");
        let global = config.join("trajectories").join(&long).join("chat.json");
        assert_eq!(
            dunce::simplified(&global),
            global.as_path(),
            "the path must stay verbatim"
        );
        let recorded = AdmissionScope::Project {
            root: PathBuf::from(r"\\?\C:\Users\dev\recorded"),
        };
        let recorded_scope = ModeScope::Project(PathBuf::from(r"C:\Users\dev\recorded"));
        assert_eq!(
            restored_provenance(&global, &config, Some(&recorded)),
            Some(recorded_scope.clone())
        );
        let stored = PathBuf::from(r"\\?\C:\Users\dev\repo")
            .join(".refact")
            .join("trajectories")
            .join(&long)
            .join("chat.json");
        assert_eq!(
            restored_provenance(&stored, &config, None),
            Some(ModeScope::Project(PathBuf::from(r"C:\Users\dev\repo")))
        );

        // The same through the filesystem: global storage, then a project's own storage.
        let temp = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let gcx = runtime.block_on(crate::global_context::tests::make_test_gcx());
        let global = gcx
            .config_dir
            .join("trajectories")
            .join(&long)
            .join("chat.json");
        std::fs::create_dir_all(global.parent().unwrap()).unwrap();
        std::fs::write(&global, "{}").unwrap();
        let resolved = std::fs::canonicalize(&global).unwrap();
        assert_eq!(
            dunce::simplified(&resolved),
            resolved.as_path(),
            "the path must stay verbatim"
        );
        assert_eq!(
            ModeScope::for_restored(&gcx, &global, Some(&recorded)),
            Some(recorded_scope)
        );
        let project = dunce::canonicalize(temp.path()).unwrap().join("repo");
        let stored = project
            .join(".refact")
            .join("trajectories")
            .join(&long)
            .join("chat.json");
        std::fs::create_dir_all(stored.parent().unwrap()).unwrap();
        std::fs::write(&stored, "{}").unwrap();
        assert_eq!(
            ModeScope::for_restored(&gcx, &stored, None),
            Some(ModeScope::Project(project))
        );
    }
}
