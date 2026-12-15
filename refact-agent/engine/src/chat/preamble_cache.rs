use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use refact_worktrees::service::RegistryRevision;

use super::system_context::WorkspaceInstructionDiscovery;
use crate::call_validation::ChatMessage;
use crate::global_context::GlobalContext;
use crate::memories::MemoRecord;
use crate::yaml_configs::mode_scope::ModeScope;

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Revision {
    workspace: Vec<PathBuf>,
    discovery_roots: Vec<PathBuf>,
    registry: RegistryRevision,
    files: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct DiscoveryKey {
    scope: ModeScope,
    roots: Vec<PathBuf>,
}

impl DiscoveryKey {
    fn for_scope(scope: &ModeScope) -> Self {
        Self {
            scope: scope.clone(),
            roots: scope.root().map(PathBuf::from).into_iter().collect(),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct DiscoveryRevision {
    registry: RegistryRevision,
    files: u64,
}

#[cfg(test)]
thread_local! {
    static PIN_WAITING_FOR_FOLDERS: std::cell::RefCell<Option<std::sync::mpsc::Sender<()>>> = const {
        std::cell::RefCell::new(None)
    };
}

impl Revision {
    pub(super) fn read(gcx: &GlobalContext) -> Self {
        let workspace = Self::workspace(gcx);
        let registry = refact_worktrees::service::registry_revision(&gcx.cache_dir);
        let files = gcx.preamble_cache.files.load(Ordering::Acquire);
        let discovery_roots =
            crate::files_correction::project_dirs_for_unscoped_paths(&gcx.cache_dir, &workspace);
        Self {
            workspace,
            discovery_roots,
            registry,
            files,
        }
    }

    fn workspace(gcx: &GlobalContext) -> Vec<PathBuf> {
        gcx.documents_state
            .workspace_folders
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    #[cfg(test)]
    pub(super) fn same_workspace(&self, gcx: &GlobalContext) -> bool {
        self.workspace == Self::workspace(gcx)
    }

    pub(super) fn discovery_roots(&self) -> &[PathBuf] {
        &self.discovery_roots
    }

    pub(super) fn try_pin_workspace<'a>(
        &'a self,
        gcx: &'a GlobalContext,
    ) -> Option<(
        std::sync::MutexGuard<'a, Vec<PathBuf>>,
        tokio::sync::RwLockReadGuard<'a, ()>,
    )> {
        let folders = &gcx.documents_state.workspace_folders;
        let roots = match folders.try_lock() {
            Ok(roots) => roots,
            Err(std::sync::TryLockError::Poisoned(_)) => return None,
            Err(std::sync::TryLockError::WouldBlock) => {
                // A short-lived folder reader is not a scope change. Recheck the
                // exact roots once acquired; never wait on the registry latch.
                #[cfg(test)]
                PIN_WAITING_FOR_FOLDERS.with(|signal| {
                    if let Some(signal) = signal.take() {
                        let _ = signal.send(());
                    }
                });
                folders.lock().ok()?
            }
        };
        if *roots != self.workspace {
            return None;
        }
        let registry = self.registry.try_read_current()?;
        Some((roots, registry))
    }

    pub(super) fn same_registry(&self, other: &Self) -> bool {
        self.registry == other.registry
    }
}

/// Validate the selected model rather than the catalog's notification epoch. A
/// neighboring provider/model refresh need not replace this request's caps.
pub(super) fn model_is_current(
    requested: &str,
    selected: &crate::caps::ChatModelRecord,
    source: &crate::global_context::PublishedChatCaps,
    current: &crate::global_context::PublishedChatCaps,
    providers: &refact_providers::ProviderDispatchSnapshot,
) -> bool {
    let Ok(model) = crate::caps::resolve_chat_model(current.caps.clone(), requested) else {
        return false;
    };
    let id = &selected.base.id;
    let pin = source.model_authority(id);
    if model.base.id != *id || current.model_authority(id) != pin {
        return false;
    }
    // Preamble uses the resolved model identity to select tools and mode
    // overlays. Compare the selected model's capabilities, not another model's.
    if !std::ptr::eq(source, current)
        && serde_json::to_value(selected)
            .ok()
            .zip(serde_json::to_value(&*model).ok())
            .is_none_or(|(selected, current)| selected != current)
    {
        return false;
    }
    let Some((provider, _)) = id.split_once('/') else {
        return pin.is_none();
    };
    match pin {
        Some(pin) => {
            providers.model_authority(provider, crate::caps::provider_model_id(&selected.base))
                == Some(pin)
        }
        None => {
            providers.instance(provider).caps_revision
                == source.provider_revisions.get(provider).copied()
        }
    }
}

impl DiscoveryRevision {
    fn read(gcx: &GlobalContext) -> Self {
        Self {
            registry: refact_worktrees::service::registry_revision(&gcx.cache_dir),
            files: gcx.preamble_cache.files.load(Ordering::Acquire),
        }
    }
}

fn workspace_folders(gcx: &GlobalContext) -> Vec<PathBuf> {
    gcx.documents_state
        .workspace_folders
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

const MAX_SCOPES: usize = 8;
const REFRESH_DEADLINE: Duration = Duration::from_secs(60);

struct Discovery {
    /// Collections start in sequence order; an older one never replaces a newer result.
    sequence: u64,
    revision: DiscoveryRevision,
    value: Arc<WorkspaceInstructionDiscovery>,
    refresh: Option<(Instant, tokio::task::JoinHandle<()>)>,
    used: Instant,
}

struct CommittedMemories {
    scope: Vec<PathBuf>,
    generation: u64,
    records: Vec<MemoRecord>,
}

/// Completed inputs for governing instructions. Freshness work runs in the background: a turn
/// uses the last completed result for its exact scope and never waits for a replacement or for
/// an index or Buddy writer.
#[derive(Default)]
pub struct PreambleCache {
    files: AtomicU64,
    sequence: AtomicU64,
    discovery: Mutex<HashMap<DiscoveryKey, Discovery>>,
    /// Per scope, the newest sequence published before its eviction: an older collection never
    /// re-enters it, however many scopes are evicted since. Taken after `discovery`.
    evicted: Mutex<HashMap<DiscoveryKey, u64>>,
    memories: Mutex<Option<CommittedMemories>>,
    pulse: Mutex<Option<(Vec<PathBuf>, ChatMessage)>>,
    /// The Buddy persona last rendered per project.
    personas: Mutex<HashMap<Option<PathBuf>, Arc<str>>>,
    #[cfg(test)]
    collect_gate: Mutex<Option<Arc<CollectGate>>>,
}

impl PreambleCache {
    pub(crate) fn invalidate_files(&self) {
        self.files.fetch_add(1, Ordering::Release);
    }

    /// Instruction discovery for one chat scope. Only a scope without any completed discovery
    /// waits for a collection.
    pub(crate) async fn discovery(
        &self,
        gcx: &Arc<GlobalContext>,
        scope: &ModeScope,
    ) -> Result<Arc<WorkspaceInstructionDiscovery>, String> {
        let roots = DiscoveryKey::for_scope(scope).roots;
        self.discovery_at(gcx, scope, roots, None).await
    }

    pub(super) async fn discovery_at(
        &self,
        gcx: &Arc<GlobalContext>,
        scope: &ModeScope,
        roots: Vec<PathBuf>,
        captured: Option<&Revision>,
    ) -> Result<Arc<WorkspaceInstructionDiscovery>, String> {
        let key = DiscoveryKey {
            scope: scope.clone(),
            roots,
        };
        let current = captured.map_or_else(
            || DiscoveryRevision::read(gcx),
            |revision| DiscoveryRevision {
                registry: revision.registry.clone(),
                files: revision.files,
            },
        );
        if let Some(value) = self.serve(gcx, &key, &current) {
            return Ok(value);
        }
        let sequence = self.sequence.fetch_add(1, Ordering::AcqRel);
        let value = Arc::new(self.collect(&key).await?);
        Ok(self.publish(&key, sequence, current, value))
    }

    fn serve(
        &self,
        gcx: &Arc<GlobalContext>,
        scope: &DiscoveryKey,
        current: &DiscoveryRevision,
    ) -> Option<Arc<WorkspaceInstructionDiscovery>> {
        let mut entries = self.discovery.lock().unwrap_or_else(|e| e.into_inner());
        let entry = entries.get_mut(scope)?;
        entry.used = Instant::now();
        let refreshing = entry.refresh.as_ref().is_some_and(|(started, task)| {
            !task.is_finished() && started.elapsed() < REFRESH_DEADLINE
        });
        if entry.revision != *current && !refreshing {
            if let Some((_, task)) = entry.refresh.take() {
                task.abort();
            }
            let sequence = self.sequence.fetch_add(1, Ordering::AcqRel);
            let (gcx, scope, revision) = (gcx.clone(), scope.clone(), current.clone());
            let task = tokio::spawn(async move {
                let cache = &gcx.preamble_cache;
                tokio::select! {
                    _ = gcx.shutdown.cancelled() => {}
                    collected = cache.collect(&scope) => {
                        if let Ok(value) = collected {
                            cache.refresh_existing(&scope, sequence, revision, Arc::new(value));
                        }
                    }
                }
            });
            entry.refresh = Some((Instant::now(), task));
        }
        Some(entry.value.clone())
    }

    async fn collect(&self, key: &DiscoveryKey) -> Result<WorkspaceInstructionDiscovery, String> {
        #[cfg(test)]
        self.pass_collect_gate().await;
        WorkspaceInstructionDiscovery::collect(key.roots.clone())
            .await
            .inspect_err(|error| {
                tracing::warn!("instruction discovery for {key:?} failed: {error}")
            })
    }

    /// Publishes a cold collection unless a newer result is published, or was published and
    /// evicted since; returns the result that won, which the caller uses.
    fn publish(
        &self,
        scope: &DiscoveryKey,
        sequence: u64,
        revision: DiscoveryRevision,
        value: Arc<WorkspaceInstructionDiscovery>,
    ) -> Arc<WorkspaceInstructionDiscovery> {
        let mut entries = self.discovery.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = entries.get_mut(scope) {
            if entry.sequence <= sequence {
                entry.sequence = sequence;
                entry.revision = revision;
                entry.value = value;
            }
            return entry.value.clone();
        }
        let mut evicted = self.evicted.lock().unwrap_or_else(|e| e.into_inner());
        if evicted.get(scope).is_some_and(|newer| *newer > sequence) {
            return value;
        }
        if entries.len() >= MAX_SCOPES {
            let oldest = entries
                .iter()
                .min_by_key(|(_, entry)| entry.used)
                .map(|(scope, _)| scope.clone());
            if let Some((oldest, entry)) = oldest.and_then(|oldest| entries.remove_entry(&oldest)) {
                if let Some((_, task)) = entry.refresh {
                    task.abort();
                }
                let floor = evicted.entry(oldest).or_default();
                *floor = (*floor).max(entry.sequence);
            }
        }
        entries.insert(
            scope.clone(),
            Discovery {
                sequence,
                revision,
                value: value.clone(),
                refresh: None,
                used: Instant::now(),
            },
        );
        value
    }

    /// A background refresh only replaces a scope that is still published.
    fn refresh_existing(
        &self,
        scope: &DiscoveryKey,
        sequence: u64,
        revision: DiscoveryRevision,
        value: Arc<WorkspaceInstructionDiscovery>,
    ) {
        let mut entries = self.discovery.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = entries
            .get_mut(scope)
            .filter(|entry| entry.sequence <= sequence)
        {
            entry.sequence = sequence;
            entry.revision = revision;
            entry.value = value;
        }
    }

    /// Optional memories never wait for an index writer. A fresh `read` replaces the committed
    /// one unless that is newer, which its reader then gets instead; without it, only the
    /// committed read of the same knowledge generation and workspace is served, else `None`.
    pub(crate) fn memories(
        &self,
        scope: &[PathBuf],
        generation: u64,
        read: Option<Vec<MemoRecord>>,
    ) -> Option<Vec<MemoRecord>> {
        let scope = scope.to_vec();
        let mut committed = self.memories.lock().unwrap_or_else(|e| e.into_inner());
        match read {
            Some(records) => {
                if let Some(newer) = committed
                    .as_ref()
                    .filter(|c| c.scope == scope && c.generation > generation)
                {
                    return Some(newer.records.clone());
                }
                *committed = Some(CommittedMemories {
                    scope,
                    generation,
                    records: records.clone(),
                });
                Some(records)
            }
            None => committed
                .as_ref()
                .filter(|c| c.scope == scope && c.generation == generation)
                .map(|c| c.records.clone()),
        }
    }

    /// The workspace a Buddy pulse is built for; taken before the pulse's reads.
    pub fn pulse_key(&self, gcx: &GlobalContext) -> Vec<PathBuf> {
        workspace_folders(gcx)
    }

    /// The last Buddy pulse built for `key`.
    pub fn last_pulse(&self, key: &[PathBuf]) -> Option<ChatMessage> {
        self.pulse
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .filter(|(scope, _)| scope.as_slice() == key)
            .map(|(_, pulse)| pulse.clone())
    }

    pub fn commit_pulse(&self, key: Vec<PathBuf>, pulse: Option<ChatMessage>) {
        *self.pulse.lock().unwrap_or_else(|e| e.into_inner()) = pulse.map(|pulse| (key, pulse));
    }

    /// The Buddy persona is mode-independent, but never shared across projects.
    pub(crate) fn last_persona(&self, project: &Option<PathBuf>) -> Option<Arc<str>> {
        let personas = self.personas.lock().unwrap_or_else(|e| e.into_inner());
        personas.get(project).cloned()
    }

    pub(crate) fn commit_persona(&self, project: Option<PathBuf>, persona: Arc<str>) {
        self.personas
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(project, persona);
    }
}

/// Holds discovery collections started after `hold_collections` until released.
#[cfg(test)]
pub(crate) struct CollectGate {
    entered: tokio::sync::Notify,
    release: tokio::sync::Semaphore,
}

#[cfg(test)]
impl CollectGate {
    pub(crate) async fn entered(&self) {
        self.entered.notified().await;
    }

    pub(crate) fn release(&self) {
        self.release.close();
    }
}

#[cfg(test)]
impl PreambleCache {
    pub(crate) fn hold_collections(&self) -> Arc<CollectGate> {
        let gate = Arc::new(CollectGate {
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Semaphore::new(0),
        });
        *self.collect_gate.lock().unwrap() = Some(gate.clone());
        gate
    }

    async fn pass_collect_gate(&self) {
        let gate = self.collect_gate.lock().unwrap().clone();
        if let Some(gate) = gate {
            gate.entered.notify_one();
            let _ = gate.release.acquire().await;
        }
    }

    /// Waits for background discovery work started so far.
    pub(crate) async fn settle(&self) {
        let tasks = self
            .discovery
            .lock()
            .unwrap()
            .values_mut()
            .filter_map(|entry| entry.refresh.take().map(|(_, task)| task))
            .collect::<Vec<_>>();
        for task in tasks {
            task.await.unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn pin_after_contention(replacement: Option<PathBuf>) -> bool {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let revision = Revision::read(&gcx);
        let mut held = gcx.documents_state.workspace_folders.lock().unwrap();
        let (waiting_tx, waiting_rx) = std::sync::mpsc::channel();
        let (pinned_tx, pinned_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn({
            let gcx = gcx.clone();
            move || {
                PIN_WAITING_FOR_FOLDERS.with(|signal| signal.replace(Some(waiting_tx)));
                pinned_tx
                    .send(revision.try_pin_workspace(&gcx).is_some())
                    .unwrap();
            }
        });

        // The waiter signals only once it has observed WouldBlock. Release the
        // holder before asserting, even if the waiter panics or never signals.
        let waiting = waiting_rx.recv_timeout(Duration::from_secs(5));
        if let Some(root) = replacement {
            *held = vec![root];
        }
        drop(held);
        assert_eq!(waiting, Ok(()), "pin never observed folder contention");
        let pinned = pinned_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        worker.join().unwrap();
        pinned
    }

    #[tokio::test]
    async fn workspace_pin_accepts_unchanged_folders_under_contention() {
        assert!(pin_after_contention(None).await);
    }

    #[tokio::test]
    async fn workspace_pin_rejects_folders_changed_while_waiting() {
        let other = tempfile::tempdir().unwrap();
        assert!(!pin_after_contention(Some(other.path().to_owned())).await);
    }

    #[tokio::test]
    async fn workspace_pin_rejects_different_folders() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let revision = Revision::read(&gcx);
        let other = tempfile::tempdir().unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![other.path().to_owned()];

        assert!(revision.try_pin_workspace(&gcx).is_none());
    }

    #[tokio::test]
    async fn workspace_pin_rejects_busy_registry_without_waiting() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let revision = Revision::read(&gcx);
        let registry = revision.registry.clone();
        let publishing = registry.hold_publication_for_test();
        let (pinned_tx, pinned_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            pinned_tx
                .send(revision.try_pin_workspace(&gcx).is_some())
                .unwrap();
        });

        let pinned = pinned_rx.recv_timeout(Duration::from_secs(5));
        drop(publishing);
        assert_eq!(
            pinned,
            Ok(false),
            "pin did not reject active registry publication"
        );
        worker.join().unwrap();
    }

    #[tokio::test]
    async fn discovery_reuses_completed_result_per_scope_and_refreshes_files_in_background() {
        let temp = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let gcx = &crate::global_context::tests::make_test_gcx().await;
        let scope = ModeScope::Project(temp.path().canonicalize().unwrap());
        let first = gcx.preamble_cache.discovery(gcx, &scope).await.unwrap();
        let hit = gcx.preamble_cache.discovery(gcx, &scope).await.unwrap();
        assert!(Arc::ptr_eq(&first, &hit));
        for advance in [
            crate::global_context::ToolCatalogGenerations::advance_customization,
            crate::global_context::ToolCatalogGenerations::advance_integrations,
            crate::global_context::ToolCatalogGenerations::advance_mcp,
            crate::global_context::ToolCatalogGenerations::advance_privacy,
            crate::global_context::ToolCatalogGenerations::advance_capabilities,
        ] {
            advance(&gcx.tool_catalog_generations);
            let reused = gcx.preamble_cache.discovery(gcx, &scope).await.unwrap();
            assert!(Arc::ptr_eq(&first, &reused));
        }
        // Another scope keeps its own result, so switching back never rescans the first.
        let other_scope = ModeScope::Project(other.path().canonicalize().unwrap());
        let in_other = gcx
            .preamble_cache
            .discovery(gcx, &other_scope)
            .await
            .unwrap();
        assert!(!Arc::ptr_eq(&first, &in_other));
        let gate = gcx.preamble_cache.hold_collections();
        let back = gcx.preamble_cache.discovery(gcx, &scope).await.unwrap();
        assert!(Arc::ptr_eq(&first, &back));
        gcx.preamble_cache.invalidate_files();
        let served = gcx.preamble_cache.discovery(gcx, &scope).await.unwrap();
        assert!(
            Arc::ptr_eq(&first, &served),
            "a file change held the caller"
        );
        gate.entered().await;
        gate.release();
        gcx.preamble_cache.settle().await;
        let rescanned = gcx.preamble_cache.discovery(gcx, &scope).await.unwrap();
        assert!(!Arc::ptr_eq(&first, &rescanned));
        let hit = gcx.preamble_cache.discovery(gcx, &scope).await.unwrap();
        assert!(Arc::ptr_eq(&rescanned, &hit));
        // A collection that started earlier never replaces a newer result.
        let revision = DiscoveryRevision::read(gcx);
        let older = Arc::new(
            WorkspaceInstructionDiscovery::collect(vec![])
                .await
                .unwrap(),
        );
        gcx.preamble_cache
            .publish(&DiscoveryKey::for_scope(&scope), 0, revision, older.clone());
        let kept = gcx.preamble_cache.discovery(gcx, &scope).await.unwrap();
        assert!(Arc::ptr_eq(&rescanned, &kept));
    }
    #[tokio::test]
    async fn an_older_cold_scan_never_reinserts_an_evicted_scope() {
        let gcx = &crate::global_context::tests::make_test_gcx().await;
        let temps = (0..=MAX_SCOPES)
            .map(|_| tempfile::tempdir().unwrap())
            .collect::<Vec<_>>();
        let scopes = temps
            .iter()
            .map(|temp| ModeScope::Project(temp.path().canonicalize().unwrap()))
            .collect::<Vec<_>>();
        let gate = gcx.preamble_cache.hold_collections();
        let cold = {
            let (gcx, scope) = (gcx.clone(), scopes[0].clone());
            tokio::spawn(async move { gcx.preamble_cache.discovery(&gcx, &scope).await.unwrap() })
        };
        tokio::time::timeout(Duration::from_secs(5), gate.entered())
            .await
            .expect("the cold scan never started");
        // A newer result for the scope is published, then evicted by other scopes.
        let value = Arc::new(
            WorkspaceInstructionDiscovery::collect(vec![])
                .await
                .unwrap(),
        );
        let revision = DiscoveryRevision::read(gcx);
        for scope in &scopes {
            let sequence = gcx.preamble_cache.sequence.fetch_add(1, Ordering::AcqRel);
            gcx.preamble_cache.publish(
                &DiscoveryKey::for_scope(scope),
                sequence,
                revision.clone(),
                value.clone(),
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        let evicted = |gcx: &GlobalContext| {
            !gcx.preamble_cache
                .discovery
                .lock()
                .unwrap()
                .contains_key(&DiscoveryKey::for_scope(&scopes[0]))
        };
        assert!(evicted(gcx), "the fixture must evict the first scope");
        gate.release();
        cold.await.unwrap();
        assert!(
            evicted(gcx),
            "an older cold scan reinserted an evicted scope"
        );
    }

    #[tokio::test]
    async fn an_older_cold_scan_returns_the_result_that_won() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = &crate::global_context::tests::make_test_gcx().await;
        let scope = ModeScope::Project(temp.path().canonicalize().unwrap());
        let gate = gcx.preamble_cache.hold_collections();
        let cold = {
            let (gcx, scope) = (gcx.clone(), scope.clone());
            tokio::spawn(async move { gcx.preamble_cache.discovery(&gcx, &scope).await.unwrap() })
        };
        tokio::time::timeout(Duration::from_secs(5), gate.entered())
            .await
            .expect("the cold scan never started");
        let newer = Arc::new(
            WorkspaceInstructionDiscovery::collect(vec![])
                .await
                .unwrap(),
        );
        let sequence = gcx.preamble_cache.sequence.fetch_add(1, Ordering::AcqRel);
        gcx.preamble_cache.publish(
            &DiscoveryKey::for_scope(&scope),
            sequence,
            DiscoveryRevision::read(gcx),
            newer.clone(),
        );
        gate.release();
        let returned = cold.await.unwrap();
        assert!(
            Arc::ptr_eq(&returned, &newer),
            "an older cold scan returned a result that lost to a newer one"
        );
    }

    #[tokio::test]
    async fn a_background_refresh_stops_at_shutdown() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = &crate::global_context::tests::make_test_gcx().await;
        let scope = ModeScope::Project(temp.path().canonicalize().unwrap());
        gcx.preamble_cache.discovery(gcx, &scope).await.unwrap();
        let gate = gcx.preamble_cache.hold_collections();
        gcx.preamble_cache.invalidate_files();
        gcx.preamble_cache.discovery(gcx, &scope).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), gate.entered())
            .await
            .expect("the refresh never started");
        gcx.shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(5), gcx.preamble_cache.settle())
            .await
            .expect("a background refresh outlived shutdown");
    }

    #[tokio::test]
    async fn committed_memories_follow_the_knowledge_generation() {
        let gcx = &crate::global_context::tests::make_test_gcx().await;
        let cache = &gcx.preamble_cache;
        let memo = |content: &str| MemoRecord {
            memid: content.into(),
            content: content.into(),
            ..Default::default()
        };
        let workspace = workspace_folders(gcx);
        assert_eq!(
            cache.memories(&workspace, 1, None),
            None,
            "nothing committed yet"
        );
        assert_eq!(
            cache.memories(&workspace, 1, Some(vec![memo("one")])),
            Some(vec![memo("one")])
        );
        assert_eq!(cache.memories(&workspace, 1, None), Some(vec![memo("one")]));
        assert_eq!(
            cache.memories(&workspace, 2, None),
            None,
            "a read of an older generation was served"
        );
        cache.memories(&workspace, 3, Some(vec![memo("three")]));
        assert_eq!(
            cache.memories(&workspace, 2, Some(vec![memo("two")])),
            Some(vec![memo("three")]),
            "a discarded older read was returned instead of the committed winner"
        );
        assert_eq!(
            cache.memories(&workspace, 3, None),
            Some(vec![memo("three")]),
            "an older read replaced a newer one"
        );
        let another_project = vec![PathBuf::from("/elsewhere/knowledge")];
        assert_eq!(
            cache.memories(&another_project, 3, None),
            None,
            "a read was served across project memory scopes"
        );
    }

    #[tokio::test]
    async fn committed_memories_are_separate_for_same_workspace_root_sets() {
        let gcx = &crate::global_context::tests::make_test_gcx().await;
        let cache = &gcx.preamble_cache;
        let a = vec![
            PathBuf::from("/project-a/knowledge"),
            PathBuf::from("/global/knowledge"),
        ];
        let b = vec![
            PathBuf::from("/project-b/knowledge"),
            PathBuf::from("/global/knowledge"),
        ];
        let memory = |content: &str| MemoRecord {
            memid: content.into(),
            content: content.into(),
            ..Default::default()
        };
        cache.memories(&a, 7, Some(vec![memory("A")])).unwrap();
        assert_eq!(
            cache.memories(&b, 7, None),
            None,
            "A's committed memories were served to B"
        );
        assert_eq!(cache.memories(&a, 7, None), Some(vec![memory("A")]));
    }
    #[tokio::test]
    async fn shared_discovery_never_shares_tool_or_authority_instructions() {
        use crate::app_state::AppState;
        use crate::call_validation::{ChatMessage, ChatMeta};
        use crate::scratchpads::scratchpad_utils::HasRagResults;
        use std::collections::HashSet;

        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().to_path_buf();
        std::fs::write(workspace.join("AGENTS.md"), "shared-discovery-v1").unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![workspace.clone()];
        let app = AppState::from_gcx(gcx.clone()).await;
        let mut registry =
            crate::yaml_configs::customization_registry::get_project_registry(gcx.clone())
                .await
                .unwrap();
        for (id, prompt) in [
            ("cache_writer", "writer-authority-v1"),
            ("cache_reader", "reader-authority"),
        ] {
            let mut mode = registry.modes["agent"].clone();
            mode.id = id.to_owned();
            mode.prompt =
                format!("{prompt}\n%TRAJECTORY_LABEL_INSTRUCTIONS%\n%CODEGRAPH_INSTRUCTIONS%");
            registry.modes.insert(mode.id.clone(), mode);
        }
        gcx.project_registry_cache
            .write()
            .unwrap()
            .insert(workspace.clone(), registry.clone());

        async fn assemble(
            app: &AppState,
            discovery: &WorkspaceInstructionDiscovery,
            chat_id: &str,
            mode: &str,
            tool: &str,
        ) -> (String, String) {
            let meta = ChatMeta {
                chat_id: chat_id.to_owned(),
                chat_mode: mode.to_owned(),
                include_project_info: true,
                ..Default::default()
            };
            let messages = super::super::prompts::prepend_with_workspace_discovery(
                app.clone(),
                vec![ChatMessage::new("user".into(), "test".into())],
                &meta,
                &None,
                &mut HasRagResults::new(),
                HashSet::from([tool.to_owned()]),
                mode,
                "fixture",
                Some(discovery),
                None,
                None,
            )
            .await
            .unwrap()
            .messages;
            let shared = messages
                .iter()
                .find(|msg| {
                    msg.tool_call_id == super::super::system_context::PROJECT_CONTEXT_MARKER
                })
                .unwrap();
            let crate::call_validation::ChatContent::ContextFiles(files) = &shared.content else {
                panic!("expected workspace instruction files")
            };
            assert_eq!(messages[0].role, "system");
            assert_eq!(
                messages[0].content.content_text_only(),
                super::super::prompts::BASE_SYSTEM_PROMPT
            );
            let runtime = messages
                .iter()
                .find(|msg| {
                    msg.tool_call_id == "refact_runtime_context" && msg.role == "cd_instruction"
                })
                .expect("separate runtime mode instructions");
            (
                runtime.content.content_text_only(),
                files
                    .iter()
                    .map(|file| file.file_content.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        }

        let scope = ModeScope::Project(workspace.canonicalize().unwrap());
        let warm = gcx.preamble_cache.discovery(&gcx, &scope).await.unwrap();
        let hit = gcx.preamble_cache.discovery(&gcx, &scope).await.unwrap();
        assert!(Arc::ptr_eq(&warm, &hit));
        let (writer, shared) = assemble(
            &app,
            &hit,
            "writer-chat",
            "cache_writer",
            "set_trajectory_label",
        )
        .await;
        assert!(writer.contains("writer-authority-v1") && writer.contains("set_trajectory_label"));
        assert!(!writer.contains("reader-authority") && !writer.contains("codegraph_overview"));
        assert!(shared.contains("shared-discovery-v1"));
        let (reader, shared) = assemble(
            &app,
            &hit,
            "reader-chat",
            "cache_reader",
            "codegraph_overview",
        )
        .await;
        assert!(reader.contains("reader-authority") && reader.contains("codegraph_overview"));
        assert!(!reader.contains("writer-authority") && !reader.contains("set_trajectory_label"));
        assert!(shared.contains("shared-discovery-v1"));

        registry.modes.get_mut("cache_writer").unwrap().prompt = "writer-authority-v2".to_owned();
        gcx.project_registry_cache
            .write()
            .unwrap()
            .insert(workspace.clone(), registry);
        gcx.tool_catalog_generations.advance_customization();
        let (writer, _) = assemble(
            &app,
            &hit,
            "writer-chat",
            "cache_writer",
            "set_trajectory_label",
        )
        .await;
        assert!(writer.contains("writer-authority-v2") && !writer.contains("writer-authority-v1"));
        std::fs::remove_file(workspace.join("AGENTS.md")).unwrap();
        std::fs::write(workspace.join("CLAUDE.md"), "shared-discovery-v2").unwrap();
        gcx.preamble_cache.invalidate_files();
        let served = gcx.preamble_cache.discovery(&gcx, &scope).await.unwrap();
        assert!(Arc::ptr_eq(&served, &hit));
        gcx.preamble_cache.settle().await;
        let fresh = gcx.preamble_cache.discovery(&gcx, &scope).await.unwrap();
        assert!(!Arc::ptr_eq(&fresh, &hit));
        let (reader, shared) = assemble(
            &app,
            &fresh,
            "reader-chat",
            "cache_reader",
            "codegraph_overview",
        )
        .await;
        assert!(reader.contains("reader-authority") && reader.contains("codegraph_overview"));
        assert!(!reader.contains("writer-authority") && !reader.contains("set_trajectory_label"));
        assert!(shared.contains("shared-discovery-v2"));
        assert!(!shared.contains("shared-discovery-v1"));
        let current = gcx.preamble_cache.discovery(&gcx, &scope).await.unwrap();
        assert!(Arc::ptr_eq(&fresh, &current));
    }
}
