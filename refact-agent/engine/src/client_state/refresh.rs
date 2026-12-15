use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::{Mutex, RwLock};
use refact_core::provider_types::ProviderDefaults;
use tokio::sync::Notify;

use super::{CapsMetadata, ModesMetadata, Section, SectionUpdate};
use crate::caps::CodeAssistantCaps;
use crate::global_context::{
    CAPS_BACKGROUND_RELOAD, CAPS_RELOAD_BACKOFF, GlobalContext, PublishedChatCaps,
};
use crate::yaml_configs::customization_types::ProjectRegistry;

pub struct FreshChatModes {
    pub registry: Arc<ProjectRegistry>,
    pub policy_id: u64,
    pub(crate) storage_root: PathBuf,
    pub(crate) has_workspace: bool,
    pub(crate) effective_project_root: Option<PathBuf>,
}

#[derive(Default)]
pub struct MetadataRefresh {
    caps: RefreshSection,
    full_discovery_generation: AtomicU64,
    legacy_caps: RefreshSection,
    requested_caps_age: Mutex<Option<u64>>,
    caps_revisions: tokio::sync::watch::Sender<()>,
    pub explicit_caps_refresh: tokio::sync::Mutex<()>,
    provider_files: RefreshSection,
    modes: RefreshSection,
    fresh_chat_modes: RwLock<Option<Arc<CommittedModes>>>,
    fresh_modes_activation: tokio::sync::Mutex<()>,
    shipped_chat_modes: RwLock<Option<Arc<FreshChatModes>>>,
    next_modes_policy: AtomicU64,
    modes_refresh_failure: RwLock<Option<(Option<PathBuf>, u64, String)>>,
    modes_publication: Mutex<()>,
    pub privacy_matches_changed: Notify,
    pub project_projections: tokio::sync::Notify,
    pub project_projection_generation: parking_lot::Mutex<u64>,
    pub quota_refresh: crate::event_bus_core::provider_quota::RefreshQueue,
    discovered: Mutex<(u64, Option<Arc<crate::global_context::Discovery>>)>,
    #[cfg(test)]
    observed_provider_files: RefreshSection,
    #[cfg(test)]
    legacy_modes_loads: AtomicU64,
}

pub(crate) struct ScopePublications {
    modes: Option<Arc<CommittedModes>>,
    caps: Option<Arc<PublishedChatCaps>>,
}

impl ScopePublications {
    pub(crate) fn capture(gcx: &GlobalContext) -> Self {
        Self {
            modes: gcx.client_state_refresh.fresh_chat_modes.read().clone(),
            caps: gcx.published_chat_caps.load_full(),
        }
    }

    pub(crate) fn scope_is_current(
        &self,
        gcx: &GlobalContext,
        root: Option<&std::path::Path>,
        probed_folders: &[PathBuf],
        live_folders: &[PathBuf],
    ) -> bool {
        // This check orders the in-memory commit before later publications; it does not pin them.
        let caps = gcx.published_chat_caps.load();
        if caps.as_ref().is_some_and(|current| {
            self.caps
                .as_ref()
                .is_none_or(|prior| !Arc::ptr_eq(prior, current))
                && current.effective_project_root() != root
        }) {
            return false;
        }
        let modes = gcx.client_state_refresh.fresh_chat_modes.read();
        let newer_modes = modes.as_ref().filter(|current| {
            self.modes
                .as_ref()
                .is_none_or(|prior| !Arc::ptr_eq(prior, current))
        });
        if newer_modes.is_some_and(|current| current.effective_project_root.as_deref() != root) {
            return false;
        }
        probed_folders == live_folders
            || newer_modes.is_some_and(|current| current.folders == live_folders)
    }
}

struct CommittedModes {
    generation: u64,
    effective_project_root: Option<PathBuf>,
    folders: Vec<PathBuf>,
    modes: Result<Arc<FreshChatModes>, String>,
}

#[derive(Default)]
struct RefreshSection {
    generation: RwLock<u64>,
    changed: Notify,
}

impl RefreshSection {
    fn update(&self) {
        let mut generation = self.generation.write();
        *generation = generation.wrapping_add(1);
        self.changed.notify_one();
    }

    fn current(&self) -> u64 {
        *self.generation.read()
    }

    fn with_current(&self, generation: u64, publish: impl FnOnce()) -> bool {
        let current = self.generation.read();
        if *current != generation {
            return false;
        }
        publish();
        true
    }

    async fn next(&self, seen: Option<u64>) -> u64 {
        loop {
            let current = self.current();
            if seen != Some(current) {
                return current;
            }
            self.changed.notified().await;
        }
    }
}

impl MetadataRefresh {
    pub fn provider_files_changed(&self) {
        self.provider_files.update();
    }

    #[cfg(test)]
    pub(crate) fn record_legacy_modes_load(&self) {
        self.legacy_modes_loads.fetch_add(1, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn legacy_modes_load_count(&self) -> u64 {
        self.legacy_modes_loads.load(Ordering::Relaxed)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn fresh_chat_modes(&self) -> Option<Result<Arc<FreshChatModes>, String>> {
        self.fresh_chat_modes
            .read()
            .as_ref()
            .map(|entry| entry.modes.clone())
    }

    pub(crate) fn fresh_chat_modes_for_root(
        &self,
        root: Option<&PathBuf>,
    ) -> Option<Result<Arc<FreshChatModes>, String>> {
        let generation = self.modes.generation.read();
        self.fresh_chat_modes
            .read()
            .as_ref()
            .filter(|entry| {
                entry.effective_project_root.as_ref() == root
                    && (entry.modes.is_ok() || entry.generation == *generation)
            })
            .map(|entry| entry.modes.clone())
    }

    pub fn committed_chat_modes(&self, root: Option<&PathBuf>) -> Option<Arc<FreshChatModes>> {
        self.committed_project_modes(root).or_else(|| {
            self.shipped_chat_modes
                .read()
                .as_ref()
                .filter(|entry| entry.effective_project_root.as_ref() == root)
                .cloned()
        })
    }

    pub(crate) fn committed_project_modes(
        &self,
        root: Option<&PathBuf>,
    ) -> Option<Arc<FreshChatModes>> {
        self.fresh_chat_modes
            .read()
            .as_ref()
            .filter(|entry| entry.effective_project_root.as_ref() == root)
            .and_then(|entry| entry.modes.as_ref().ok().cloned())
    }

    // The caller holds the workspace folders lock, after verifying the probed scope.
    pub(crate) fn commit_shipped_chat_modes(
        &self,
        root: Option<PathBuf>,
        storage_root: PathBuf,
    ) -> Arc<FreshChatModes> {
        let _publication = self.modes_publication.lock();
        if let Some(modes) = self.committed_chat_modes(root.as_ref()) {
            return modes;
        }
        let modes = self.shipped_snapshot(root, storage_root);
        *self.shipped_chat_modes.write() = Some(modes.clone());
        modes
    }

    pub(crate) fn shipped_snapshot(
        &self,
        root: Option<PathBuf>,
        storage_root: PathBuf,
    ) -> Arc<FreshChatModes> {
        self.modes_snapshot(
            root,
            storage_root,
            crate::yaml_configs::customization_registry::shipped_modes(),
        )
    }

    pub(crate) fn modes_snapshot(
        &self,
        root: Option<PathBuf>,
        storage_root: PathBuf,
        registry: Arc<ProjectRegistry>,
    ) -> Arc<FreshChatModes> {
        Arc::new(FreshChatModes {
            registry,
            policy_id: self.next_modes_policy.fetch_add(1, Ordering::Relaxed),
            has_workspace: root.is_some(),
            effective_project_root: root,
            storage_root,
        })
    }

    #[cfg(test)]
    pub(crate) fn modes_refresh_error(&self, root: Option<&PathBuf>) -> Option<String> {
        let generation = self.modes.current();
        self.modes_refresh_failure
            .read()
            .as_ref()
            .filter(|(scope, attempted, _)| scope.as_ref() == root && *attempted == generation)
            .map(|(_, _, error)| error.clone())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn modes_publication_pending(&self) -> bool {
        let current = self.modes.current();
        self.fresh_chat_modes
            .read()
            .as_ref()
            .is_none_or(|entry| entry.generation != current)
    }

    pub(crate) fn request_caps_refresh(&self, max_age_seconds: u64) {
        let mut requested = self.requested_caps_age.lock();
        let max_age_seconds = if max_age_seconds == 0 {
            CAPS_BACKGROUND_RELOAD
        } else {
            max_age_seconds
        };
        *requested =
            Some(requested.map_or(max_age_seconds, |previous| previous.min(max_age_seconds)));
        self.legacy_caps.update();
    }

    pub fn caps_changed(&self) {
        self.invalidate_caps(true);
    }

    pub(crate) fn provider_caps_changed(&self) {
        self.invalidate_caps(false);
    }

    fn invalidate_caps(&self, full_discovery: bool) {
        let mut generation = self.caps.generation.write();
        *generation = generation.wrapping_add(1);
        if full_discovery {
            self.full_discovery_generation
                .store(*generation, Ordering::Relaxed);
        }
        self.legacy_caps.update();
        self.caps_revisions.send_replace(());
    }

    pub(crate) fn caps_generations(&self) -> (u64, u64) {
        let generation = self.caps.generation.read();
        (
            *generation,
            self.full_discovery_generation.load(Ordering::Relaxed),
        )
    }

    pub fn modes_changed(&self) {
        self.modes.update();
    }

    pub fn workspace_changed(&self, gcx: &GlobalContext) {
        gcx.prompt_hook_metadata.changed();
        gcx.preamble_cache.invalidate_files();
        crate::event_bus_core::notifications::workspace_membership_changed(gcx);
        let mut modes = self.modes.generation.write();
        let mut caps = self.caps.generation.write();
        *modes = modes.wrapping_add(1);
        *caps = caps.wrapping_add(1);
        self.full_discovery_generation
            .store(*caps, Ordering::Relaxed);
        self.caps_revisions.send_replace(());
        gcx.client_state.reset_workspace_with(|| {
            use crate::event_bus_core::hub::Partition;
            use refact_runtime_api::event_bus::{GapReason, Topic};

            for topic in [
                Topic::CatalogCaps,
                Topic::CatalogModes,
                Topic::WorkspaceIndexing,
            ] {
                gcx.event_bus.invalidate(
                    Partition::Project,
                    crate::event_bus_core::project_key(gcx, topic),
                    GapReason::EpochChanged,
                );
            }
        });
        crate::event_bus_core::metadata::invalidate_workspace(gcx);
        self.modes.changed.notify_one();
        self.legacy_caps.update();
        self.project_projections.notify_one();
    }

    pub(crate) fn subscribe_caps_revisions(&self) -> tokio::sync::watch::Receiver<()> {
        self.caps_revisions.subscribe()
    }

    pub fn caps_generation(&self) -> u64 {
        self.caps.current()
    }

    pub(crate) fn with_current_caps(&self, generation: u64, publish: impl FnOnce()) -> bool {
        self.caps.with_current(generation, publish)
    }

    /// Remembers what a full rebuild discovered and returns its publication sequence.
    pub(crate) fn remember_discovery(
        &self,
        caps: Arc<CodeAssistantCaps>,
        providers: HashMap<String, ([u8; 32], Option<u64>)>,
    ) -> u64 {
        let mut discovered = self.discovered.lock();
        let sequence = discovered.0 + 1;
        let discovery = crate::global_context::Discovery {
            caps,
            providers,
            sequence,
        };
        *discovered = (sequence, Some(Arc::new(discovery)));
        sequence
    }

    pub(crate) fn discovery(&self) -> Option<Arc<crate::global_context::Discovery>> {
        self.discovered.lock().1.clone()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn discovery_sequence(&self) -> u64 {
        self.discovered.lock().0
    }
}

pub(crate) async fn run(gcx: Arc<GlobalContext>) {
    tokio::join!(refresh_caps(&gcx), refresh_modes(&gcx));
}

async fn refresh_caps(gcx: &Arc<GlobalContext>) {
    let refresh = &gcx.client_state_refresh;
    let mut seen_legacy = refresh.legacy_caps.current();
    let mut seen_files = refresh.provider_files.current();
    let mut defaults = Some(ProviderDefaults::default());
    let mut projection_dirty = false;
    let _ = refresh_local_caps(gcx, seen_files, &mut defaults, &mut projection_dirty).await;
    // Full rebuilds wait on network discovery; local publication must never wait behind them.
    let local = async {
        loop {
            tokio::select! {
                biased;
                _ = gcx.shutdown.cancelled() => return,
                generation = refresh.provider_files.next(Some(seen_files)) => {
                    seen_files = generation;
                    for _ in 0..3 {
                        if matches!(refresh_local_caps(gcx, generation, &mut defaults, &mut projection_dirty).await, LocalRefresh::Applied) || refresh.provider_files.current() != generation {
                            break;
                        }
                    }
                    #[cfg(test)]
                    refresh.observed_provider_files.update();
                }
            }
        }
    };
    let full = async {
        let _ = crate::global_context::refresh_caps_if_needed(gcx, 0).await;
        let interval = Duration::from_secs(CAPS_RELOAD_BACKOFF);
        let mut retry = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
        retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = gcx.shutdown.cancelled() => return,
                generation = refresh.legacy_caps.next(Some(seen_legacy)) => {
                    seen_legacy = generation;
                    let age = refresh.requested_caps_age.lock().take().unwrap_or(0);
                    let _ = crate::global_context::refresh_caps_if_needed(gcx, age).await;
                }
                _ = retry.tick() => {
                    let _ = crate::global_context::refresh_caps_if_needed(gcx, 0).await;
                }
            }
        }
    };
    tokio::join!(local, full);
}

async fn read_provider_config(
    gcx: &GlobalContext,
    ids: Vec<String>,
) -> std::io::Result<refact_providers::LocalProviderConfig> {
    let root = gcx.config_dir.clone();
    tokio::task::spawn_blocking(move || {
        let files =
            crate::files_in_workspace::read_config_yaml_dir(&root, "providers.d", |name| {
                name == "defaults.yaml"
                    || std::path::Path::new(name)
                        .file_stem()
                        .and_then(|stem| stem.to_str())
                        .is_some_and(|id| {
                            refact_providers::identity::validate_provider_instance_id(id).is_ok()
                        })
            })?;
        Ok(refact_providers::local_provider_config(files, &ids))
    })
    .await
    .map_err(std::io::Error::other)?
}

fn normalized_defaults(
    observed: &refact_providers::LocalProviderConfig,
) -> Result<ProviderDefaults, ()> {
    let content = observed.defaults.as_ref().map_err(|_| ())?.as_deref();
    ProviderDefaults::from_yaml_read_only(content).map_err(|_| ())
}

enum LocalRefresh {
    Applied,
    Retry,
}

fn commit_local_refresh(
    refresh: &MetadataRefresh,
    file_generation: u64,
    generation: u64,
    defaults_changed: bool,
    reconcile: impl FnOnce() -> Option<bool>,
) -> Option<(u64, bool)> {
    let mut committed = None;
    refresh.provider_files.with_current(file_generation, || {
        let mut current = refresh.caps.generation.write();
        if *current != generation {
            return;
        }
        let Some(provider_changed) = reconcile() else {
            return;
        };
        let changed = provider_changed || defaults_changed;
        if changed {
            *current = current.wrapping_add(1);
            refresh.legacy_caps.update();
            refresh.caps_revisions.send_replace(());
        }
        committed = Some((*current, changed));
    });
    committed
}

async fn refresh_local_caps(
    gcx: &Arc<GlobalContext>,
    file_generation: u64,
    previous_defaults: &mut Option<ProviderDefaults>,
    projection_dirty: &mut bool,
) -> LocalRefresh {
    let refresh = &gcx.client_state_refresh;
    let generation = refresh.caps_generation();
    let (observed_revision, revisions, ids) = {
        let registry = gcx.providers.read().await;
        (
            registry.revision(),
            registry.instance_revisions().clone(),
            registry.disk_instance_ids().cloned().collect(),
        )
    };
    let observed = match read_provider_config(gcx, ids).await {
        Ok(observed) => observed,
        Err(_) => {
            *projection_dirty = true;
            let mut published = false;
            refresh.provider_files.with_current(file_generation, || {
                published = refresh.with_current_caps(generation, || {
                    gcx.client_state.publish_caps_unavailable_if_absent()
                });
            });
            return if published {
                LocalRefresh::Applied
            } else {
                LocalRefresh::Retry
            };
        }
    };
    let defaults = normalized_defaults(&observed);
    let defaults_changed = defaults
        .as_ref()
        .is_ok_and(|defaults| previous_defaults.as_ref() != Some(defaults));
    let reader = gcx.providers.read().await;
    let (registry, committed) = if reader.disk_reconcile_needs_write(&observed) {
        drop(reader);
        let mut writer = gcx.providers.write().await;
        let committed = commit_local_refresh(
            refresh,
            file_generation,
            generation,
            defaults_changed,
            || writer.reconcile_disk(observed, observed_revision, &revisions),
        );
        (tokio::sync::RwLockWriteGuard::downgrade(writer), committed)
    } else {
        let committed = commit_local_refresh(
            refresh,
            file_generation,
            generation,
            defaults_changed,
            || Some(false),
        );
        (reader, committed)
    };
    let Some((committed_generation, changed)) = committed else {
        return LocalRefresh::Retry;
    };
    *projection_dirty |= changed || gcx.published_chat_caps_stale(&registry);
    if !*projection_dirty {
        return LocalRefresh::Applied;
    }
    let registry_revision = registry.revision();
    let providers = crate::global_context::provider_copies(&registry);
    drop(registry);
    if let (true, Ok(defaults)) = (changed, &defaults) {
        *previous_defaults = Some(defaults.clone());
    }
    let discovery = refresh.discovery();
    let discovery_sequence = discovery.as_ref().map_or(0, |discovery| discovery.sequence);
    let raw_project_root = crate::files_correction::get_raw_project_dirs(gcx.clone())
        .await
        .into_iter()
        .next();
    let result = crate::caps::project_local_caps(
        gcx.clone(),
        providers,
        discovery,
        previous_defaults.clone().unwrap_or_default(),
    )
    .await;
    let projected = result.map(|(caps, pending, global_defaults, project_defaults)| {
        let metadata = CapsMetadata::from_caps(&caps).with_pending_model_discovery(pending);
        (
            caps,
            global_defaults,
            project_defaults,
            SectionUpdate::Caps(metadata),
        )
    });
    #[cfg(test)]
    if let Ok((entered, release)) = tests::LOCAL_PROJECTION_GATE.try_with(Clone::clone) {
        let _ = entered.send(());
        release.cancelled().await;
    }
    let registry = gcx.providers.read().await;
    if registry.revision() != registry_revision {
        return LocalRefresh::Retry;
    }
    let mut published = false;
    let mut superseded = false;
    refresh.provider_files.with_current(file_generation, || {
        published = refresh.with_current_caps(committed_generation, || match projected {
            Ok((caps, global_defaults, project_defaults, update)) => {
                // Dispatch must not wait for the next full rebuild to see committed
                // providers, but a projection from older discovery never replaces a
                // publication built from newer discovery.
                let publication = crate::global_context::LocalPublication {
                    caps,
                    global_defaults,
                    project_defaults,
                    raw_project_root,
                    discovery_sequence,
                };
                if gcx.publish_local_chat_caps(publication, &registry) {
                    gcx.client_state.publish(update)
                } else {
                    superseded = true;
                }
            }
            Err(_) => gcx.client_state.publish_caps_unavailable_if_absent(),
        });
    });
    if published && !superseded {
        *projection_dirty = false;
        LocalRefresh::Applied
    } else {
        LocalRefresh::Retry
    }
}

async fn refresh_modes(gcx: &Arc<GlobalContext>) {
    let mut seen = None;
    loop {
        let generation = tokio::select! {
            biased;
            _ = gcx.shutdown.cancelled() => return,
            generation = gcx.client_state_refresh.modes.next(seen) => generation,
        };
        seen = Some(generation);
        tokio::select! {
            biased;
            _ = gcx.shutdown.cancelled() => return,
            () = publish_modes(gcx, generation) => {},
        }
    }
}

pub async fn publish_startup_modes(gcx: &Arc<GlobalContext>) {
    publish_modes(gcx, gcx.client_state_refresh.modes.current()).await;
}

#[cfg(any(test, feature = "test-support"))]
pub use publish_startup_modes as publish_current_modes_for_test;

/// Changes after this probe are observed by the next operation or publication.
pub(crate) fn effective_fresh_chat_root(
    gcx: &GlobalContext,
    folders: &[PathBuf],
) -> Option<PathBuf> {
    crate::files_correction::project_dirs_for_unscoped_paths(&gcx.cache_dir, folders)
        .into_iter()
        .next()
}

pub(crate) struct FreshChatModesError {
    pub(crate) effective_project_root: Option<PathBuf>,
    pub(crate) detail: String,
}

pub(crate) async fn activate_fresh_chat_modes(
    gcx: &Arc<GlobalContext>,
    raw_folders: &[PathBuf],
) -> Option<Result<Arc<FreshChatModes>, FreshChatModesError>> {
    let tag = |root, modes: Result<_, _>| {
        modes.map_err(|detail| FreshChatModesError {
            effective_project_root: root,
            detail,
        })
    };
    let refresh = &gcx.client_state_refresh;
    let root = effective_fresh_chat_root(gcx, raw_folders);
    if let Some(modes) = refresh.fresh_chat_modes_for_root(root.as_ref()) {
        return Some(tag(root, modes));
    }
    let _activation = refresh.fresh_modes_activation.lock().await;
    let root = effective_fresh_chat_root(gcx, raw_folders);
    if let Some(modes) = refresh.fresh_chat_modes_for_root(root.as_ref()) {
        return Some(tag(root, modes));
    }
    let generation = refresh.modes.current();
    let loaded = load_fresh_chat_modes(gcx, raw_folders).await;
    #[cfg(test)]
    let _ = AFTER_COLD_MODE_LOAD.try_with(|hook| hook(gcx));
    commit_modes(gcx, raw_folders, root.as_ref(), generation, loaded, true)
        .map(|modes| tag(root, modes))
}

#[cfg(test)]
tokio::task_local! {
    pub(crate) static MODE_LOAD_COUNT: std::cell::Cell<usize>;
    pub(crate) static AFTER_COLD_MODE_LOAD: Box<dyn Fn(&GlobalContext) + Send>;
    pub(crate) static BEFORE_SCOPE_COMMIT: Box<
        dyn Fn(&'static str) -> futures::future::BoxFuture<'static, ()> + Send + Sync,
    >;
    pub(crate) static MODE_PUBLICATION_GATE: (
        tokio::sync::mpsc::UnboundedSender<()>,
        tokio_util::sync::CancellationToken,
    );
}

#[cfg(test)]
pub(crate) async fn before_scope_commit(boundary: &'static str) {
    if let Ok(future) = BEFORE_SCOPE_COMMIT.try_with(|hook| hook(boundary)) {
        future.await;
    }
}

async fn load_fresh_chat_modes(
    gcx: &Arc<GlobalContext>,
    raw_folders: &[PathBuf],
) -> std::io::Result<FreshChatModes> {
    #[cfg(test)]
    let _ = MODE_LOAD_COUNT.try_with(|count| {
        count.set(count.get() + 1);
        gcx.client_state_refresh.modes_changed();
    });
    let (registry, workspace) =
        crate::yaml_configs::customization_registry::load_unscoped_modes(gcx, raw_folders).await?;
    // Without Windows' verbatim `\\?\` prefix, as every project root is spelled.
    let storage_root = tokio::fs::canonicalize(workspace.as_ref().unwrap_or(&gcx.config_dir))
        .await
        .map(|root| dunce::simplified(&root).to_path_buf())?;
    Ok(FreshChatModes {
        registry: Arc::new(registry),
        policy_id: gcx
            .client_state_refresh
            .next_modes_policy
            .fetch_add(1, Ordering::Relaxed),
        storage_root,
        has_workspace: workspace.is_some(),
        effective_project_root: workspace,
    })
}

async fn publish_modes(gcx: &Arc<GlobalContext>, generation: u64) {
    let folders = gcx
        .documents_state
        .workspace_folders
        .lock()
        .unwrap()
        .clone();
    let root = effective_fresh_chat_root(gcx, &folders);
    let loaded = load_fresh_chat_modes(gcx, &folders).await;
    #[cfg(test)]
    if let Ok((entered, release)) =
        MODE_PUBLICATION_GATE.try_with(|gate| (gate.0.clone(), gate.1.clone()))
    {
        entered.send(()).unwrap();
        release.cancelled().await;
    }
    commit_modes(gcx, &folders, root.as_ref(), generation, loaded, false);
}

fn commit_modes(
    gcx: &Arc<GlobalContext>,
    captured_folders: &[PathBuf],
    root: Option<&PathBuf>,
    generation: u64,
    loaded: std::io::Result<FreshChatModes>,
    activation: bool,
) -> Option<Result<Arc<FreshChatModes>, String>> {
    if effective_fresh_chat_root(gcx, captured_folders).as_ref() != root
        || loaded
            .as_ref()
            .is_ok_and(|modes| modes.effective_project_root.as_ref() != root)
    {
        return None;
    }
    let folders = gcx.documents_state.workspace_folders.lock().unwrap();
    if folders.as_slice() != captured_folders
        || gcx.shutdown_flag.load(std::sync::atomic::Ordering::Acquire)
    {
        return None;
    }
    let refresh = &gcx.client_state_refresh;
    let current = refresh.modes.generation.read();
    let _publication = refresh.modes_publication.lock();
    let previous = refresh
        .fresh_chat_modes
        .read()
        .as_ref()
        .filter(|entry| entry.effective_project_root.as_ref() == root)
        .and_then(|entry| entry.modes.as_ref().ok().cloned());
    if (activation || *current != generation) && previous.is_some() {
        return previous.map(Ok);
    }
    let modes = match loaded {
        Ok(modes) => {
            if *current == generation {
                *refresh.modes_refresh_failure.write() = None;
            }
            Ok(Arc::new(modes))
        }
        Err(error) if *current != generation => {
            return activation.then(|| Err(error.to_string()));
        }
        Err(error) => {
            tracing::warn!("Could not refresh project chat modes for {root:?}: {error}");
            let detail = error.to_string();
            *refresh.modes_refresh_failure.write() =
                Some((root.cloned(), generation, detail.clone()));
            if let Some(previous) = previous {
                // Restore the retained projection after a workspace reset without advancing its policy.
                let metadata = ModesMetadata::from_modes(previous.registry.modes.values());
                gcx.client_state.publish(SectionUpdate::Modes(metadata));
                return Some(Ok(previous));
            }
            Err(detail)
        }
    };
    let metadata = modes
        .as_ref()
        .ok()
        .map(|modes| ModesMetadata::from_modes(modes.registry.modes.values()));
    *refresh.fresh_chat_modes.write() = Some(Arc::new(CommittedModes {
        generation,
        effective_project_root: root.cloned(),
        folders: captured_folders.to_vec(),
        modes: modes.clone(),
    }));
    if let Ok(modes) = &modes {
        // Chats bound to this root keep resolving these modes after another root takes over.
        gcx.committed_registries.fresh_modes_published(gcx, modes);
    }
    match metadata {
        Some(metadata) => gcx.client_state.publish(SectionUpdate::Modes(metadata)),
        None => gcx.client_state.invalidate(Section::Modes),
    }
    Some(modes)
}

#[cfg(any(test, feature = "test-support"))]
/// Server-sent-event frames as tests read them off an HTTP response body.
pub mod sse_test_support {
    use std::time::Duration;

    use axum::body::BoxBody;
    use hyper::body::HttpBody;

    pub struct SseFrame {
        pub event: String,
        pub id: Option<String>,
        pub data: String,
    }

    impl SseFrame {
        pub fn parse(frame: &str) -> Option<Self> {
            let mut lines = frame.lines();
            assert_eq!(
                lines.next_back(),
                Some(""),
                "incomplete SSE frame: {frame:?}"
            );
            let mut event = None;
            let mut id = None;
            let mut data = Vec::new();
            let mut comment_only = true;
            for line in lines {
                assert!(
                    !line.is_empty(),
                    "multiple SSE frames in one chunk: {frame:?}"
                );
                if line.starts_with(':') {
                    continue;
                }
                comment_only = false;
                let (field, value) = line.split_once(':').unwrap_or((line, ""));
                let value = value.strip_prefix(' ').unwrap_or(value);
                match field {
                    "event" => event = Some(value),
                    "id" => id = Some(value),
                    "data" => data.push(value),
                    _ => {}
                }
            }
            if comment_only {
                return None;
            }
            assert!(!data.is_empty(), "missing data in SSE frame: {frame:?}");
            Some(Self {
                event: event.expect("missing event name in SSE frame").into(),
                id: id.map(str::to_owned),
                data: data.join("\n"),
            })
        }
    }

    pub async fn next_axum_sse_frame(body: &mut BoxBody, wait: Duration) -> SseFrame {
        tokio::time::timeout(wait, async {
            loop {
                let bytes = body
                    .data()
                    .await
                    .expect("SSE stream closed")
                    .expect("SSE body failed");
                if let Some(frame) = SseFrame::parse(std::str::from_utf8(&bytes).unwrap()) {
                    return frame;
                }
            }
        })
        .await
        .expect("SSE event did not arrive before the deadline")
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::Path;
    use std::time::Duration;

    use axum::body::BoxBody;
    use axum::extract::State;
    use axum::response::{IntoResponse, Sse};
    use hyper::body::HttpBody;
    use serde_json::{json, Value};
    use tokio_util::task::AbortOnDropHandle;

    use super::*;
    use crate::global_context::tests::make_test_gcx_with_dirs;
    use crate::yaml_configs::customization_registry::{
        get_project_registry_for_root, invalidate_all_registry_caches,
    };

    tokio::task_local! {
        /// Holds a local caps refresh after it projected and before it publishes.
        pub(crate) static LOCAL_PROJECTION_GATE: (
            tokio::sync::mpsc::UnboundedSender<()>,
            tokio_util::sync::CancellationToken,
        );
    }

    /// Runs one local caps refresh that republishes the projection.
    pub(crate) async fn republish_local_caps(gcx: &Arc<GlobalContext>) -> bool {
        let mut defaults = Some(ProviderDefaults::default());
        let mut dirty = true;
        let generation = gcx.client_state_refresh.provider_files.current();
        matches!(
            refresh_local_caps(gcx, generation, &mut defaults, &mut dirty).await,
            LocalRefresh::Applied
        )
    }

    /// Caps as a full rebuild would discover `models` for `provider_id` under the committed
    /// provider.
    pub(crate) async fn discovered_caps(
        gcx: &Arc<GlobalContext>,
        provider_id: &str,
        models: Vec<refact_core::provider_types::AvailableModel>,
    ) -> CodeAssistantCaps {
        let registry = gcx.providers.read().await;
        let provider = registry
            .get(provider_id)
            .expect("discovered provider is registered");
        let epoch = crate::global_context::dispatch_auth_epoch(&registry, provider_id);
        let mut caps = CodeAssistantCaps::default();
        for model in &models {
            let id = format!("{provider_id}/{}", model.id);
            let record = crate::caps::project_committed_model(
                provider,
                epoch,
                &caps.model_caps,
                &id,
                &model.id,
                Some(model),
            )
            .expect("a discovered model projects under its provider");
            caps.chat_models.insert(id, record);
        }
        let discovered = crate::caps::discovered_model_metadata(provider, epoch, models);
        caps.discovered_models
            .insert(provider_id.to_owned(), Arc::new(discovered));
        caps
    }

    /// Remembers `caps` as discovered by a full rebuild against the committed providers.
    pub(crate) async fn remember_test_discovery(
        gcx: &Arc<GlobalContext>,
        caps: CodeAssistantCaps,
    ) -> u64 {
        let registry = gcx.providers.read().await;
        let stamps = crate::global_context::discovery_stamps(&registry);
        gcx.client_state_refresh
            .remember_discovery(Arc::new(caps), stamps)
    }

    pub(crate) fn discovered_model(id: &str) -> refact_core::provider_types::AvailableModel {
        let config = refact_core::provider_types::CustomModelConfig {
            n_ctx: Some(8192),
            ..Default::default()
        };
        refact_core::provider_types::AvailableModel::from_custom(id, &config, true)
    }

    #[tokio::test]
    async fn x1d_scope_accepts_same_root_modes_during_folder_aba() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let third = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(first.path()).unwrap();
        let probed = vec![first.path().to_owned(), second.path().to_owned()];
        let changed = vec![first.path().to_owned(), third.path().to_owned()];
        let set_folders = |folders: &[PathBuf]| {
            *gcx.documents_state.workspace_folders.lock().unwrap() = folders.to_vec();
        };
        set_folders(&probed);
        publish_current_modes_for_test(&gcx).await;
        let publication = ScopePublications::capture(&gcx);

        set_folders(&changed);
        assert!(
            !publication.scope_is_current(&gcx, Some(&root), &probed, &changed),
            "a raw folder change without a newer matching publication must be refused"
        );
        publish_current_modes_for_test(&gcx).await;
        assert!(
            publication.scope_is_current(&gcx, Some(&root), &probed, &changed),
            "a newer same-root publication can confirm changed folders"
        );
        set_folders(&probed);
        assert!(
            publication.scope_is_current(&gcx, Some(&root), &probed, &probed),
            "a newer same-root publication must not invalidate a restored folder list"
        );
    }

    #[tokio::test]
    async fn x1d_scope_refuses_different_root_publications_even_when_folders_match() {
        use crate::global_context::tests::install_stamped_caps;

        let gcx = crate::global_context::tests::make_test_gcx().await;
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(first.path()).unwrap();
        let probed = vec![first.path().to_owned(), second.path().to_owned()];
        let set_folders = |folders: &[PathBuf]| {
            *gcx.documents_state.workspace_folders.lock().unwrap() = folders.to_vec();
        };
        let caps = Arc::new(CodeAssistantCaps::default());
        set_folders(&probed);
        publish_current_modes_for_test(&gcx).await;
        install_stamped_caps(&gcx, caps.clone(), 0).await;
        let publication = ScopePublications::capture(&gcx);

        let changed = &probed[1..];
        set_folders(changed);
        publish_current_modes_for_test(&gcx).await;
        assert!(
            !publication.scope_is_current(&gcx, Some(&root), &probed, changed),
            "matching publication folders cannot override a different modes root"
        );
        set_folders(&probed);
        assert!(
            !publication.scope_is_current(&gcx, Some(&root), &probed, &probed),
            "a different modes root must override matching probe folders"
        );

        publish_current_modes_for_test(&gcx).await;
        assert!(publication.scope_is_current(&gcx, Some(&root), &probed, &probed));
        set_folders(changed);
        install_stamped_caps(&gcx, caps, 0).await;
        set_folders(&probed);
        assert!(
            !publication.scope_is_current(&gcx, Some(&root), &probed, &probed),
            "a different caps root must override matching probe and modes folders"
        );
    }

    #[tokio::test]
    async fn x1b_stale_activation_error_is_not_committed() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let refresh = &gcx.client_state_refresh;
        let generation = refresh.modes.current();
        refresh.modes_changed();
        let result = commit_modes(
            &gcx,
            &[],
            None,
            generation,
            Err(std::io::Error::other("cold load")),
            true,
        );
        assert_eq!(result.unwrap().err().as_deref(), Some("cold load"));
        assert!(refresh.fresh_chat_modes().is_none());
    }

    #[tokio::test]
    async fn x1b_cached_error_is_visible_only_in_its_generation() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let refresh = &gcx.client_state_refresh;
        let generation = refresh.modes.current();
        commit_modes(
            &gcx,
            &[],
            None,
            generation,
            Err(std::io::Error::other("cold load")),
            true,
        );
        assert_eq!(
            refresh
                .fresh_chat_modes_for_root(None)
                .unwrap()
                .err()
                .as_deref(),
            Some("cold load")
        );
        refresh.modes_changed();
        assert!(refresh.fresh_chat_modes().is_some());
        assert!(refresh.fresh_chat_modes_for_root(None).is_none());
    }

    #[tokio::test]
    async fn x1_r2_stale_background_modes_error_does_not_beat_cold_activation() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let refresh = &gcx.client_state_refresh;
        let generation = refresh.modes.current();
        let loaded = load_fresh_chat_modes(&gcx, &[]).await;
        assert!(loaded.is_ok());
        refresh.modes_changed();
        commit_modes(
            &gcx,
            &[],
            None,
            generation,
            Err(std::io::Error::other("stale load")),
            false,
        );
        assert!(refresh.fresh_chat_modes_for_root(None).is_none());
        commit_modes(&gcx, &[], None, generation, loaded, true);
        assert!(refresh.fresh_chat_modes_for_root(None).unwrap().is_ok());
    }

    #[tokio::test]
    async fn first_mode_publication_commits_even_if_a_newer_generation_is_pending() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let refresh = &gcx.client_state_refresh;
        let stale = refresh.modes.current();
        refresh.modes_changed();
        publish_modes(&gcx, stale).await;
        let committed = refresh.fresh_chat_modes().unwrap().unwrap();
        assert!(refresh.modes_publication_pending());
        publish_modes(&gcx, stale).await;
        assert!(Arc::ptr_eq(
            &committed,
            &refresh.fresh_chat_modes().unwrap().unwrap()
        ));
        publish_modes(&gcx, refresh.modes.current()).await;
        assert!(!refresh.modes_publication_pending());
    }

    #[tokio::test]
    async fn failed_mode_reload_republishes_the_kept_modes_after_a_workspace_reset() {
        let dir = tempfile::tempdir().unwrap();
        let gcx =
            make_test_gcx_with_dirs(dir.path().join("cache"), dir.path().join("config")).await;
        let project = dir.path().join("project");
        write_mode(&project, "kept_project_mode", "Kept");
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![project.clone()];
        publish_modes(&gcx, gcx.client_state_refresh.modes.current()).await;
        gcx.client_state.reset_workspace();
        let mut body = Sse::new(gcx.client_state.subscribe(None).unwrap())
            .into_response()
            .into_body();
        assert!(frame(&mut body).await["sections"]["modes"].is_null());
        for index in 0..1025 {
            let filler = project
                .join(".refact/modes")
                .join(format!("filler-{index:04}.yaml"));
            std::fs::write(filler, "schema_version: 1\n").unwrap();
        }
        gcx.client_state_refresh.modes_changed();
        publish_modes(&gcx, gcx.client_state_refresh.modes.current()).await;
        let metadata = frame(&mut body).await["value"].clone();
        assert_eq!(mode_title(&metadata, "kept_project_mode"), Some("Kept"));
    }

    #[tokio::test]
    async fn burst_coalesces_and_superseded_generation_cannot_publish() {
        let section = RefreshSection::default();
        let startup = section.next(None).await;
        for _ in 0..10_000 {
            section.update();
        }
        let latest = section.next(Some(startup)).await;
        assert_eq!(latest, startup + 10_000);
        assert!(!section.with_current(startup, || panic!("stale publication")));
        assert!(section.with_current(latest, || {}));
        let next = section.next(Some(latest));
        tokio::pin!(next);
        assert!(futures::poll!(&mut next).is_pending());
        section.update();
        assert_eq!(next.await, latest + 1);
    }

    fn write_mode(root: &Path, id: &str, title: &str) {
        let dir = root.join(".refact/modes");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("{id}.yaml")),
            format!("schema_version: 1\nid: {id}\ntitle: {title}\nprompt: private prompt\n"),
        )
        .unwrap();
    }

    pub(crate) use super::sse_test_support::{next_axum_sse_frame, SseFrame};

    #[test]
    fn sse_frame_accepts_optional_space_and_ignores_comment_only_frames() {
        for separator in ["", " "] {
            assert!(SseFrame::parse(&format!(":{separator}keepalive\n\n")).is_none());
            let frame = SseFrame::parse(&format!(
                "event:{separator}change\r\nid:{separator}epoch:12\r\ndata:{separator}{{}}\r\n\r\n"
            ))
            .unwrap();
            assert_eq!(frame.event, "change");
            assert_eq!(frame.id.as_deref(), Some("epoch:12"));
            assert_eq!(frame.data, "{}");
        }
        let frame = SseFrame::parse("event: snapshot\ndata:  {\ndata: }\n\n").unwrap();
        assert_eq!(frame.data, " {\n}");
    }

    async fn frame(body: &mut BoxBody) -> Value {
        let frame = next_axum_sse_frame(body, Duration::from_secs(5)).await;
        serde_json::from_str(&frame.data).unwrap()
    }

    fn mode_title<'a>(metadata: &'a Value, id: &str) -> Option<&'a str> {
        metadata["modes"]
            .as_array()?
            .iter()
            .find(|mode| mode["id"] == id)?["title"]
            .as_str()
    }

    async fn until_section(
        body: &mut BoxBody,
        section: &str,
        matches: impl Fn(&Value) -> bool,
    ) -> Value {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let update = frame(body).await;
                let value = if update["section"] == section {
                    &update["value"]
                } else {
                    &update["sections"][section]
                };
                if !value.is_null() && matches(value) {
                    return value.clone();
                }
            }
        })
        .await
        .expect("expected config projection did not arrive")
    }

    fn replace_yaml(path: &Path, content: &str) {
        use std::io::Write;
        let mut temp = tempfile::NamedTempFile::new_in(path.parent().unwrap()).unwrap();
        temp.write_all(content.as_bytes()).unwrap();
        temp.persist(path).unwrap();
    }

    #[tokio::test]
    async fn defaults_only_refresh_does_not_take_a_provider_write_lock() {
        let dir = tempfile::tempdir().unwrap();
        let gcx =
            make_test_gcx_with_dirs(dir.path().join("cache"), dir.path().join("config")).await;
        let provider_dir = gcx.config_dir.join("providers.d");
        std::fs::create_dir_all(&provider_dir).unwrap();
        replace_yaml(
            &provider_dir.join("local.yaml"),
            "base_provider: vllm\nendpoint: http://127.0.0.1:1\n",
        );
        let refresh = &gcx.client_state_refresh;
        let mut defaults = Some(ProviderDefaults::default());
        let mut dirty = false;
        let timeout = Duration::from_secs(5);
        assert!(matches!(
            tokio::time::timeout(
                timeout,
                refresh_local_caps(
                    &gcx,
                    refresh.provider_files.current(),
                    &mut defaults,
                    &mut dirty,
                )
            )
            .await
            .unwrap(),
            LocalRefresh::Applied
        ));
        let live_provider = gcx.providers.read().await;
        let revision = live_provider.instance_revisions()["local"];
        let before = refresh.caps_generation();

        for change_defaults in [false, true] {
            if change_defaults {
                replace_yaml(
                    &provider_dir.join("defaults.yaml"),
                    "chat:\n  model: local/example\n",
                );
            }
            refresh.provider_files_changed();
            let result = tokio::time::timeout(
                timeout,
                refresh_local_caps(
                    &gcx,
                    refresh.provider_files.current(),
                    &mut defaults,
                    &mut dirty,
                ),
            )
            .await
            .expect("a read-only provider scan must not require the registry writer");
            assert!(matches!(result, LocalRefresh::Applied));
            assert_eq!(
                refresh.caps_generation(),
                before + u64::from(change_defaults)
            );
            assert_eq!(live_provider.instance_revisions()["local"], revision);
        }
        assert_eq!(
            defaults.unwrap().chat.model.as_deref(),
            Some("local/example")
        );
    }

    #[tokio::test]
    async fn local_refresh_republishes_chat_caps_for_a_rewritten_provider() {
        let dir = tempfile::tempdir().unwrap();
        let gcx =
            make_test_gcx_with_dirs(dir.path().join("cache"), dir.path().join("config")).await;
        let provider_dir = gcx.config_dir.join("providers.d");
        std::fs::create_dir_all(&provider_dir).unwrap();
        let provider = |key: &str| {
            format!(
                "enabled: true\nchat_endpoint: https://provider.invalid/v1/chat/completions\n\
                 api_key: {key}\nenabled_models: [model]\n\
                 custom_models:\n  model: {{n_ctx: 8192}}\n"
            )
        };
        replace_yaml(&provider_dir.join("custom.yaml"), &provider("first-key"));
        let refresh = &gcx.client_state_refresh;
        let mut defaults = Some(ProviderDefaults::default());
        let mut dirty = false;
        async fn local(
            gcx: &Arc<GlobalContext>,
            defaults: &mut Option<ProviderDefaults>,
            dirty: &mut bool,
        ) -> LocalRefresh {
            let generation = gcx.client_state_refresh.provider_files.current();
            refresh_local_caps(gcx, generation, defaults, dirty).await
        }
        assert!(matches!(
            local(&gcx, &mut defaults, &mut dirty).await,
            LocalRefresh::Applied
        ));
        crate::global_context::publish_startup_local_chat_caps(&gcx).await;
        let published = || {
            gcx.published_chat_caps
                .load_full()
                .expect("published chat caps")
        };
        let committed = || {
            gcx.provider_dispatch_authority
                .snapshot()
                .instance("custom")
                .caps_revision
        };
        assert!(committed().is_some());
        assert_eq!(
            published().provider_revisions.get("custom").copied(),
            committed()
        );

        // No full caps rebuild runs here, as when discovery is blocked or failing.
        replace_yaml(&provider_dir.join("custom.yaml"), &provider("second-key"));
        refresh.provider_files_changed();
        assert!(matches!(
            local(&gcx, &mut defaults, &mut dirty).await,
            LocalRefresh::Applied
        ));
        let current = published();
        assert_eq!(
            current.provider_revisions.get("custom").copied(),
            committed(),
            "a committed local refresh must republish dispatchable chat caps"
        );
        let record = &current.caps.chat_models["custom/model"].base;
        assert_eq!(record.provider_caps_revision, committed());
        assert_eq!(record.api_key, "second-key");

        // Settings edits through the API commit the registry before any file event.
        drop(gcx.providers.write().await.get_mut("custom").unwrap());
        assert_ne!(
            current.provider_revisions.get("custom").copied(),
            committed()
        );
        refresh.provider_files_changed();
        assert!(matches!(
            local(&gcx, &mut defaults, &mut dirty).await,
            LocalRefresh::Applied
        ));
        assert_eq!(
            published().provider_revisions.get("custom").copied(),
            committed()
        );
    }

    #[tokio::test]
    async fn local_publication_does_not_wait_for_discovery() {
        let dir = tempfile::tempdir().unwrap();
        let gcx =
            make_test_gcx_with_dirs(dir.path().join("cache"), dir.path().join("config")).await;
        let provider_dir = gcx.config_dir.join("providers.d");
        std::fs::create_dir_all(&provider_dir).unwrap();
        replace_yaml(
            &provider_dir.join("custom.yaml"),
            "enabled: true\nchat_endpoint: https://provider.invalid/v1/chat/completions\n\
             api_key: fixture-key\nenabled_models: [model]\ncustom_models:\n  model: {n_ctx: 8192}\n",
        );
        // A full rebuild holds this lock through network discovery.
        let reader = gcx.caps_state.read().await.reading_lock.clone();
        let _discovery = reader.lock().await;
        let mut defaults = Some(ProviderDefaults::default());
        let mut dirty = false;
        let generation = gcx.client_state_refresh.provider_files.current();
        let local = refresh_local_caps(&gcx, generation, &mut defaults, &mut dirty);
        let applied = tokio::time::timeout(Duration::from_secs(5), local)
            .await
            .expect("local publication must not wait for discovery");
        assert!(matches!(applied, LocalRefresh::Applied));
        let published = gcx
            .published_chat_caps
            .load_full()
            .expect("published chat caps");
        assert!(published.caps.chat_models.contains_key("custom/model"));
    }

    #[tokio::test]
    async fn an_older_local_projection_never_replaces_a_newer_full_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        let gcx =
            make_test_gcx_with_dirs(dir.path().join("cache"), dir.path().join("config")).await;
        let mut provider = refact_providers::create_provider("openai").unwrap();
        let yaml = "api_key: fixture-key\nenabled: true\nenabled_models: [discovered]\n";
        provider
            .provider_settings_apply(serde_yaml::from_str(yaml).unwrap())
            .unwrap();
        gcx.providers.write().await.add(provider);
        // The local projection is taken before discovery found the model, then held.
        let (entered, mut entry) = tokio::sync::mpsc::unbounded_channel();
        let release = tokio_util::sync::CancellationToken::new();
        let _release_on_failure = release.clone().drop_guard();
        let local = tokio::spawn({
            let gcx = gcx.clone();
            LOCAL_PROJECTION_GATE.scope((entered, release.clone()), async move {
                republish_local_caps(&gcx).await
            })
        });
        entry
            .recv()
            .await
            .expect("the local projection must be held");
        // A full rebuild for the same generation completes meanwhile.
        let discovered =
            discovered_caps(&gcx, "openai", vec![discovered_model("discovered")]).await;
        crate::global_context::tests::publish_test_rebuild(&gcx, discovered)
            .await
            .unwrap();
        let rebuilt = gcx.published_chat_caps.load_full().unwrap();
        assert!(rebuilt.caps.chat_models.contains_key("openai/discovered"));
        release.cancel();
        local.await.unwrap();
        let published = gcx.published_chat_caps.load_full().unwrap();
        assert!(
            published.caps.chat_models.contains_key("openai/discovered"),
            "an older local projection replaced the full rebuild",
        );
        assert!(Arc::ptr_eq(
            &published.caps,
            gcx.caps_state.read().await.caps.as_ref().unwrap()
        ));
        // The next local projection starts from the newer discovery and keeps its models.
        assert!(republish_local_caps(&gcx).await);
        let published = gcx.published_chat_caps.load_full().unwrap();
        assert!(published.caps.chat_models.contains_key("openai/discovered"));
    }

    #[tokio::test]
    async fn unrelated_selection_keeps_discovery_only_models_published() {
        let dir = tempfile::tempdir().unwrap();
        let gcx =
            make_test_gcx_with_dirs(dir.path().join("cache"), dir.path().join("config")).await;
        let mut provider = refact_providers::create_provider("openai").unwrap();
        let yaml = "api_key: fixture-key\nenabled: true\nenabled_models: [discovered, other]\n";
        provider
            .provider_settings_apply(serde_yaml::from_str(yaml).unwrap())
            .unwrap();
        gcx.providers.write().await.add(provider);
        let models = ["discovered", "other"].map(discovered_model).to_vec();
        let discovered = discovered_caps(&gcx, "openai", models).await;
        remember_test_discovery(&gcx, discovered).await;
        let mut defaults = Some(ProviderDefaults::default());
        let mut dirty = true;
        async fn local(
            gcx: &Arc<GlobalContext>,
            defaults: &mut Option<ProviderDefaults>,
            dirty: &mut bool,
        ) -> LocalRefresh {
            let generation = gcx.client_state_refresh.provider_files.current();
            refresh_local_caps(gcx, generation, defaults, dirty).await
        }
        let published = || {
            gcx.published_chat_caps
                .load_full()
                .expect("published chat caps")
        };
        assert!(matches!(
            local(&gcx, &mut defaults, &mut dirty).await,
            LocalRefresh::Applied
        ));
        assert!(published()
            .caps
            .chat_models
            .contains_key("openai/discovered"));

        let select = |model: &'static str, enabled: bool| {
            let gcx = gcx.clone();
            async move {
                let mut registry = gcx.providers.write().await;
                let mut edit = registry.get_mut_for_model_selection("openai").unwrap();
                edit.set_model_enabled(model, enabled);
            }
        };
        select("other", false).await;
        assert!(matches!(
            local(&gcx, &mut defaults, &mut dirty).await,
            LocalRefresh::Applied
        ));
        let current = published();
        assert!(current.caps.chat_models.contains_key("openai/discovered"));
        assert!(!current.caps.chat_models.contains_key("openai/other"));
        assert!(crate::chat::stream_core::committed_model_available(
            &gcx,
            &current,
            &current.caps.chat_models["openai/discovered"].base,
        ));

        select("discovered", false).await;
        assert!(matches!(
            local(&gcx, &mut defaults, &mut dirty).await,
            LocalRefresh::Applied
        ));
        assert!(!published()
            .caps
            .chat_models
            .contains_key("openai/discovered"));
    }

    #[tokio::test]
    async fn global_watcher_pushes_external_edits_and_deletes_without_caps_requests() {
        let dir = tempfile::tempdir().unwrap();
        let gcx =
            make_test_gcx_with_dirs(dir.path().join("cache"), dir.path().join("config")).await;
        let mode_dir = gcx.config_dir.join("modes");
        std::fs::create_dir(&mode_dir).unwrap();
        let mode = mode_dir.join("watcher-mode.yml");
        let marker = |title| {
            format!("schema_version: 1\nid: watcher-mode\ntitle: {title}\nprompt: private mode prompt\n")
        };
        replace_yaml(&mode, &marker("Original"));
        crate::files_in_workspace::watcher_init(gcx.clone()).await;
        let mut body = Sse::new(gcx.client_state.subscribe(None).unwrap())
            .into_response()
            .into_body();
        let startup = frame(&mut body).await;
        assert!(startup["sections"]["caps"].is_null());
        assert!(startup["sections"]["modes"].is_null());
        let _worker = AbortOnDropHandle::new(tokio::spawn(run(gcx.clone())));
        let (startup_modes, startup_caps) = tokio::time::timeout(Duration::from_secs(5), async {
            let (mut modes, mut caps) = (None, None);
            loop {
                let update = frame(&mut body).await;
                if update["section"] == "modes" {
                    modes = Some(update["value"].clone());
                } else if update["section"] == "caps" {
                    caps = Some(update["value"].clone());
                }
                if modes.is_some() && caps.is_some() {
                    return (modes.unwrap(), caps.unwrap());
                }
            }
        })
        .await
        .expect("startup caps and modes must be independently ready");
        assert_eq!(mode_title(&startup_modes, "watcher-mode"), Some("Original"));
        assert!(startup_caps["chat_models"].is_object());
        assert!(startup_caps["metadata"]
            .get("pending_model_discovery")
            .is_none());
        {
            let next = body.data();
            tokio::pin!(next);
            assert!(futures::poll!(&mut next).is_pending());
        }
        assert_eq!(gcx.client_state_refresh.provider_files.current(), 0);

        replace_yaml(&mode, &marker("Edited"));
        let modes = until_section(&mut body, "modes", |value| {
            mode_title(value, "watcher-mode") == Some("Edited")
        })
        .await;
        assert!(!modes.to_string().contains("private mode prompt"));
        std::fs::remove_file(&mode).unwrap();
        until_section(&mut body, "modes", |value| {
            mode_title(value, "watcher-mode").is_none()
        })
        .await;

        let provider_dir = gcx.config_dir.join("providers.d");
        std::fs::create_dir(&provider_dir).unwrap();
        let provider = provider_dir.join("local-custom.yaml");
        let config = |id| {
            format!("base_provider: custom\nenabled: true\napi_key: private-provider-key\nchat_endpoint: http://127.0.0.1:1/private-route\nenabled_models: [{id}]\ncustom_models:\n  {id}:\n    n_ctx: 4096\n")
        };
        replace_yaml(&provider, &config("original"));
        until_section(&mut body, "caps", |value| {
            value["chat_models"]["local-custom/original"].is_object()
        })
        .await;
        replace_yaml(&provider, &config("edited"));
        let edited = until_section(&mut body, "caps", |value| {
            value["chat_models"]["local-custom/edited"].is_object()
        })
        .await;
        assert!(edited["chat_models"]["local-custom/original"].is_null());
        assert!(!edited.to_string().contains("private-provider-key"));
        assert!(!edited.to_string().contains("private-route"));
        assert_eq!(
            gcx.providers
                .read()
                .await
                .get("local-custom")
                .unwrap()
                .enabled_models(),
            &["edited"]
        );
        let caps_guard = gcx.caps_state.read().await;
        let runtime = caps_guard.caps.as_ref().unwrap();
        assert!(
            !runtime.chat_models.contains_key("local-custom/edited")
                || gcx
                    .client_state_refresh
                    .discovery()
                    .is_some_and(|discovery| Arc::ptr_eq(&discovery.caps, runtime)),
            "display caps must not become runtime authority"
        );
        drop(caps_guard);

        let unchanged_authority = gcx.client_state_refresh.caps_generation();
        let processed = &gcx.client_state_refresh.observed_provider_files;
        let previous = processed.current();
        replace_yaml(&provider, &config("edited"));
        tokio::time::timeout(Duration::from_secs(5), processed.next(Some(previous)))
            .await
            .expect("same-byte provider write did not reach the producer");
        assert_eq!(
            gcx.client_state_refresh.caps_generation(),
            unchanged_authority
        );

        let previous = processed.current();
        replace_yaml(&provider, "[malformed");
        tokio::time::timeout(Duration::from_secs(5), processed.next(Some(previous)))
            .await
            .expect("malformed provider write did not reach the producer");
        assert_eq!(
            gcx.providers
                .read()
                .await
                .get("local-custom")
                .unwrap()
                .enabled_models(),
            &["edited"]
        );

        let defaults = provider_dir.join("defaults.yaml");
        replace_yaml(&defaults, "chat:\n  model: local-custom/edited\n");
        until_section(&mut body, "caps", |value| {
            value["chat_default_model"] == "local-custom/edited"
        })
        .await;
        std::fs::remove_file(&defaults).unwrap();
        until_section(&mut body, "caps", |value| value["chat_default_model"] == "").await;
        std::fs::remove_file(&provider).unwrap();
        until_section(&mut body, "caps", |value| {
            value["chat_models"]["local-custom/edited"].is_null()
        })
        .await;
        assert!(gcx.providers.read().await.get("local-custom").is_none());

        replace_yaml(&provider_dir.join("gateway.yaml"), "base_provider: litellm\nenabled: true\nendpoint: http://127.0.0.1:1/private-gateway\napi_key: private-gateway-key\ndisplay_name: Private Account Label\nenabled_models: [not-in-local-catalog]\n");
        let partial = until_section(&mut body, "caps", |value| {
            value["metadata"]["pending_model_discovery"] == json!(["gateway"])
        })
        .await;
        assert!(!partial.to_string().contains("Private Account Label"));
        assert!(!partial.to_string().contains("private-gateway"));
        assert!(partial["chat_models"]["gateway/not-in-local-catalog"].is_null());
    }

    #[test]
    fn partial_projection_omits_empty_and_rejects_private_nonidentifiers() {
        let caps = CodeAssistantCaps::default();
        let empty = serde_json::to_value(
            CapsMetadata::from_caps(&caps).with_pending_model_discovery(vec![]),
        )
        .unwrap();
        assert!(empty["metadata"].get("pending_model_discovery").is_none());
        let partial = serde_json::to_value(
            CapsMetadata::from_caps(&caps).with_pending_model_discovery(vec![
                "valid-name".into(),
                "valid-name".into(),
                "private account".into(),
                "/private/file".into(),
            ]),
        )
        .unwrap();
        assert_eq!(
            partial["metadata"]["pending_model_discovery"],
            json!(["valid-name"])
        );
    }

    #[test]
    fn external_observation_cannot_overwrite_a_newer_runtime_commit() {
        use std::collections::BTreeMap;
        use refact_providers::{local_provider_config, ProviderRegistry};
        let observe = |id: &str| {
            local_provider_config(
                BTreeMap::from([(
                    "custom.yaml".to_owned(),
                    Ok(format!(
            "enabled: true\nchat_endpoint: https://example.invalid/chat\nenabled_models: [{id}]\n"
        )),
                )]),
                &[],
            )
        };
        let mut registry = ProviderRegistry::new();
        assert_eq!(
            registry.reconcile_disk(observe("initial"), 0, &HashMap::new()),
            Some(true)
        );
        let revisions = registry.instance_revisions().clone();
        let revision = registry.revision();
        let stale = observe("stale");
        let mut provider = registry.get_mut("custom").unwrap();
        provider.set_model_enabled("initial", false);
        provider.set_model_enabled("committed", true);
        drop(provider);
        assert_eq!(registry.reconcile_disk(stale, revision, &revisions), None);
        assert_eq!(
            registry.get("custom").unwrap().enabled_models(),
            &["committed"]
        );

        let revisions = registry.instance_revisions().clone();
        let revision = registry.revision();
        registry.add(refact_providers::create_provider("openai").unwrap());
        assert_eq!(
            registry.reconcile_disk(observe("external"), revision, &revisions),
            Some(true)
        );
        assert_eq!(
            registry.get("custom").unwrap().enabled_models(),
            &["external"]
        );

        registry.remove("custom");
        let revisions = registry.instance_revisions().clone();
        let revision = registry.revision();
        registry.add(refact_providers::create_provider("custom").unwrap());
        registry.remove("custom");
        assert_eq!(
            registry.reconcile_disk(observe("stale"), revision, &revisions),
            None
        );
        assert!(registry.get("custom").is_none());
    }

    #[tokio::test]
    async fn caps_worker_publishes_startup_and_settings_without_a_caps_query() {
        let dir = tempfile::tempdir().unwrap();
        let gcx =
            make_test_gcx_with_dirs(dir.path().join("cache"), dir.path().join("config")).await;
        let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
        let context = gcx.clone();
        let _worker = AbortOnDropHandle::new(tokio::spawn(async move {
            refresh_caps(&context).await;
        }));
        tokio::time::timeout(Duration::from_secs(5), async {
            while gcx.caps_state.read().await.caps.is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("startup must load caps without a subscriber");
        let mut body = Sse::new(gcx.client_state.subscribe(None).unwrap())
            .into_response()
            .into_body();
        let startup = frame(&mut body).await;
        assert_eq!(startup["sections"]["caps"]["chat_default_model"], "");

        crate::providers::http::handle_v1_defaults_update(
            State(app),
            json!({"chat":{"model":"offline-test/chat-default"}})
                .to_string()
                .into(),
        )
        .await
        .unwrap();
        let changed = frame(&mut body).await;
        assert_eq!(changed["section"], "caps");
        assert_eq!(
            changed["value"]["chat_default_model"],
            "offline-test/chat-default"
        );
    }

    #[tokio::test]
    async fn mode_worker_uses_unscoped_workspace_and_reacts_to_its_sources() {
        let dir = tempfile::tempdir().unwrap();
        let gcx =
            make_test_gcx_with_dirs(dir.path().join("cache"), dir.path().join("config")).await;
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        write_mode(&first, "first_project_mode", "Original");
        write_mode(&second, "second_project_mode", "Second");
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![first.clone()];

        let scoped = get_project_registry_for_root(gcx.clone(), Some(second.clone()), false)
            .await
            .unwrap();
        assert!(scoped.modes.contains_key("second_project_mode"));
        let mut body = Sse::new(gcx.client_state.subscribe(None).unwrap())
            .into_response()
            .into_body();
        assert!(frame(&mut body).await["sections"]["modes"].is_null());

        let context = gcx.clone();
        let _worker = AbortOnDropHandle::new(tokio::spawn(async move {
            refresh_modes(&context).await;
        }));
        let metadata = frame(&mut body).await["value"].clone();
        assert_eq!(
            mode_title(&metadata, "first_project_mode"),
            Some("Original")
        );
        assert_eq!(mode_title(&metadata, "second_project_mode"), None);
        assert!(!metadata.to_string().contains("private prompt"));

        write_mode(&first, "first_project_mode", "Edited");
        invalidate_all_registry_caches(gcx.clone()).await;
        let metadata = frame(&mut body).await["value"].clone();
        assert_eq!(mode_title(&metadata, "first_project_mode"), Some("Edited"));

        get_project_registry_for_root(gcx.clone(), Some(second.clone()), false)
            .await
            .unwrap();
        write_mode(&second, "second_project_mode", "Edited while closed");
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![second];
        gcx.client_state_refresh.workspace_changed(&gcx);
        let boundary = frame(&mut body).await;
        assert!(boundary.get("sections").is_some());
        let metadata = &boundary["sections"]["modes"];
        assert_eq!(mode_title(metadata, "first_project_mode"), None);
        let metadata = if metadata.is_null() {
            frame(&mut body).await["value"].clone()
        } else {
            metadata.clone()
        };
        assert_eq!(
            mode_title(&metadata, "second_project_mode"),
            Some("Edited while closed")
        );
        assert_eq!(mode_title(&metadata, "first_project_mode"), None);
    }
}
