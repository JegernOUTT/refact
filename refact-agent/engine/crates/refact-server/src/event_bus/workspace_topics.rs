use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use notify::event::{EventKind, ModifyKind};
use notify::{Config, Event, RecommendedWatcher, RecursiveMode, Watcher};
use refact_lsp::http::resource_guard::workspace::safe_relative;
use refact_runtime_api::event_bus::{ErrorCode, Scope, Topic, TopicKey};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use super::keyed::{self, Producer, Projection};
use crate::custom_error::ScratchError;
use crate::files_correction::{get_unscoped_project_dirs, registered_worktree_path_mappings_uncached};
use crate::global_context::GlobalContext;
use crate::http::routers::v1::{files, files_search, git_read, worktrees};

// moved to crate::event_bus_core::signals::workspace
#[doc(hidden)]
#[allow(unused_imports)]
pub(crate) use crate::event_bus_core::signals::workspace::{
    file_inventory_changed, git_changed, paths_changed, worktrees_changed, GitMutation,
    WorktreeMutation, GIT_CHANGED, WORKTREE_REGISTRY_CHANGED,
};
use crate::event_bus_core::signals::workspace::{
    writes, FILES_CHANGED, SYNC_CHANGED, WATCH_PLAN_CHANGED, WORKTREES_CHANGED,
};

const COALESCE: Duration = Duration::from_millis(80);

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StatusQuery {
    roots: Vec<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct BranchesQuery {
    #[serde(skip_serializing_if = "Option::is_none")]
    root: Option<String>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    #[serde(skip_serializing_if = "Option::is_none")]
    source_workspace_root: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    include_branches: Option<bool>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct DetailQuery {
    id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_workspace_root: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct WorktreeDiffQuery {
    id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_workspace_root: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_patch_bytes: Option<usize>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SyncQuery {
    id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_workspace_root: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    target_branch: Option<String>,
}

enum Selection {
    Tree(files::TreeQuery),
    Search(files_search::SearchQuery),
    Status(Vec<String>),
    Branches(BranchesQuery),
    Diff(git_read::DiffQuery),
    WorktreeList(ListQuery),
    WorktreeDetail(DetailQuery),
    WorktreeDiff(WorktreeDiffQuery),
    WorktreeSync(SyncQuery),
}

fn absolute_path(raw: &str) -> bool {
    let path = Path::new(raw);
    !raw.contains('\0')
        && path.is_absolute()
        && !path
            .components()
            .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
}

fn optional_absolute(raw: &Option<String>) -> bool {
    raw.as_deref().is_none_or(absolute_path)
}

fn worktree_id(raw: &str) -> bool {
    refact_worktrees::service::validate_worktree_id(raw).is_ok()
}

fn decode<T: serde::de::DeserializeOwned + Serialize>(
    variant: &str,
    kind: &str,
    validate: impl FnOnce(&T) -> bool,
) -> Option<T> {
    let parsed = keyed::decode_variant(variant, kind)?;
    validate(&parsed).then_some(parsed)
}

fn selection(key: &TopicKey) -> Option<Selection> {
    let Scope::Project {
        chat_id: None,
        resource_id,
        variant,
        ..
    } = &key.scope
    else {
        return None;
    };
    if let Some(id) = resource_id {
        if !matches!(key.topic, Topic::WorkspaceFiles | Topic::WorkspaceGit)
            || crate::chat::types::ChatOwnerId::parse(id).is_none()
        {
            return None;
        }
    }
    let member = resource_id.is_some();
    let allowed_root = |raw: &str| {
        absolute_path(raw)
            && (!member
                || Path::new(raw).components().all(|part| match part {
                    Component::Normal(name) => safe_relative(Path::new(name)),
                    _ => true,
                }))
    };
    let bounded = |variant: &str| variant.len() <= keyed::MAX_VARIANT_BYTES;
    let variant = variant.as_deref();
    if variant.is_some_and(|variant| !bounded(variant)) {
        return None;
    }
    match (key.topic, variant) {
        (Topic::WorkspaceFiles, None) => Some(Selection::Tree(Default::default())),
        (Topic::WorkspaceFiles, Some(variant)) => {
            decode(variant, "tree", |q: &files::TreeQuery| {
                q.path.as_deref().is_none_or(allowed_root)
                    && q.max_entries
                        .is_none_or(|limit| (1..=5_000).contains(&limit))
            })
            .map(Selection::Tree)
            .or_else(|| {
                decode(variant, "search", |q: &files_search::SearchQuery| {
                    q.q.chars().count() <= 256
                        && q.root.as_deref().is_none_or(allowed_root)
                        && q.limit.is_none_or(|limit| (1..=1000).contains(&limit))
                })
                .map(Selection::Search)
            })
        }
        (Topic::WorkspaceGit, None) => Some(Selection::Status(Vec::new())),
        (Topic::WorkspaceGit, Some(variant)) => decode(variant, "status", |q: &StatusQuery| {
            !q.roots.is_empty()
                && q.roots.len() <= 16
                && q.roots.iter().all(|root| allowed_root(root))
        })
        .map(|q| Selection::Status(q.roots))
        .or_else(|| {
            decode(variant, "diff", |q: &git_read::DiffQuery| {
                q.root.as_deref().is_none_or(allowed_root)
                    && q.paths.len() <= 32
                    && (!q.staged || !q.against_head)
                    && q.paths.iter().all(|raw| {
                        (!member || safe_relative(Path::new(raw)))
                            && !raw.contains('\0')
                            && Path::new(raw)
                                .components()
                                .all(|part| matches!(part, Component::Normal(_)))
                    })
                    && refact_git::read::validate_diff_paths(&q.paths).is_ok()
            })
            .map(Selection::Diff)
        })
        .or_else(|| {
            decode(variant, "branches", |q: &BranchesQuery| {
                q.root.as_deref().is_none_or(allowed_root)
            })
            .map(Selection::Branches)
        }),
        (Topic::WorkspaceWorktrees, None) => Some(Selection::WorktreeList(Default::default())),
        (Topic::WorkspaceWorktrees, Some(variant)) => decode(variant, "list", |q: &ListQuery| {
            optional_absolute(&q.source_workspace_root)
                && (q.source_workspace_root.is_some() || q.include_branches == Some(false))
        })
        .map(Selection::WorktreeList)
        .or_else(|| {
            decode(variant, "detail", |q: &DetailQuery| {
                worktree_id(&q.id) && optional_absolute(&q.source_workspace_root)
            })
            .map(Selection::WorktreeDetail)
        })
        .or_else(|| {
            decode(variant, "diff", |q: &WorktreeDiffQuery| {
                worktree_id(&q.id)
                    && optional_absolute(&q.source_workspace_root)
                    && q.max_patch_bytes
                        .is_none_or(|limit| (1..=1_000_000).contains(&limit))
            })
            .map(Selection::WorktreeDiff)
        })
        .or_else(|| {
            decode(variant, "sync", |q: &SyncQuery| {
                worktree_id(&q.id)
                    && optional_absolute(&q.source_workspace_root)
                    && q.target_branch.as_deref().is_none_or(|branch| {
                        refact_worktrees::service::validate_branch_name(branch).is_ok()
                    })
            })
            .map(Selection::WorktreeSync)
        }),
        _ => None,
    }
}

pub(crate) fn validate(key: &TopicKey) -> Result<(), ErrorCode> {
    selection(key).map(|_| ()).ok_or(ErrorCode::InvalidScope)
}

fn clean_path(path: &Path) -> PathBuf {
    crate::files_correction::canonicalize_normalized_path(path.to_path_buf())
}

fn linked_roots(cache: &Path, allowed: &[PathBuf]) -> Vec<PathBuf> {
    let cache_root = clean_path(&cache.join("worktrees"));
    registered_worktree_path_mappings_uncached(cache)
        .iter()
        .filter_map(|mapping| {
            let source = clean_path(&mapping.source_root);
            let root = clean_path(&mapping.root);
            let is_own = root.starts_with(&cache_root) && root != cache_root;
            (allowed
                .iter()
                .any(|allowed| source.starts_with(allowed) || allowed.starts_with(&source))
                && (is_own || mapping.adopted)
                && git_read::linked_checkout(&root, &source).is_some())
            .then_some(root)
        })
        .collect()
}

pub(crate) async fn listing_path(
    gcx: &Arc<GlobalContext>,
    path: &Path,
) -> Result<PathBuf, ScratchError> {
    let roots = get_unscoped_project_dirs(gcx.clone()).await;
    let cache = gcx.cache_dir.clone();
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let roots: Vec<_> = roots.iter().map(|root| clean_path(root)).collect();
        let requested = clean_path(&path);
        let permitted = |path: &Path| roots.iter().any(|root| path.starts_with(root));
        if !permitted(&requested)
            && !linked_roots(&cache, &roots)
                .iter()
                .any(|root| requested.starts_with(root))
        {
            return Err(ScratchError::new(
                StatusCode::FORBIDDEN,
                "Path is outside the current workspace".into(),
            ));
        }
        let canonical = dunce::canonicalize(&path)
            .map_err(|_| ScratchError::new(StatusCode::NOT_FOUND, "Directory not found".into()))?;
        if canonical != requested
            || canonical
                .components()
                .any(|part| part.as_os_str() == ".git")
        {
            return Err(ScratchError::new(
                StatusCode::FORBIDDEN,
                "Path is outside the current workspace".into(),
            ));
        }
        Ok(canonical)
    })
    .await
    .map_err(|_| {
        ScratchError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "Workspace path unavailable".into(),
        )
    })?
}

fn response<T: Serialize>(result: Result<T, StatusCode>, revoke_not_found: bool) -> Projection {
    match result {
        Ok(value) => Projection::of(&value),
        Err(StatusCode::FORBIDDEN) => Projection::Revoked,
        Err(StatusCode::NOT_FOUND | StatusCode::BAD_REQUEST) if revoke_not_found => {
            Projection::Revoked
        }
        Err(_) => Projection::Unavailable,
    }
}

async fn compute(gcx: Arc<GlobalContext>, key: TopicKey) -> Projection {
    let Some(selection) = selection(&key) else {
        return Projection::Revoked;
    };
    let member = keyed::resource_id(&key).is_some();
    let worktree_root = match selection {
        Selection::Tree(q) => {
            return response(
                files::project_files_tree(gcx, q, member)
                    .await
                    .map_err(|err| err.status_code),
                false,
            )
        }
        Selection::Search(q) => {
            return response(
                files_search::project_files_search(gcx, q, member)
                    .await
                    .map_err(|err| err.status_code),
                false,
            )
        }
        Selection::Status(roots) => {
            return response(git_read::project_git_status(gcx, roots, member).await, true)
        }
        Selection::Branches(q) => {
            return response(
                git_read::project_git_branches(gcx, q.root, member).await,
                true,
            )
        }
        Selection::Diff(q) => {
            let result = if member {
                git_read::project_member_git_diff(gcx, q).await
            } else {
                git_read::project_git_diff(gcx, q).await
            };
            return response(result, true);
        }
        Selection::WorktreeList(ref q) => &q.source_workspace_root,
        Selection::WorktreeDetail(ref q) => &q.source_workspace_root,
        Selection::WorktreeDiff(ref q) => &q.source_workspace_root,
        Selection::WorktreeSync(ref q) => &q.source_workspace_root,
    };
    let service = match worktrees::projection_service(gcx.clone(), worktree_root.clone()).await {
        Ok(service) => service,
        Err(StatusCode::BAD_REQUEST) if worktree_root.is_some() => return Projection::Revoked,
        Err(_) => return Projection::Unavailable,
    };
    fn worktree_response<T: Serialize>(result: Result<T, String>) -> Projection {
        result.map_or(Projection::Unavailable, |value| Projection::of(&value))
    }
    match selection {
        Selection::WorktreeList(q) => worktree_response(
            worktrees::project_worktrees_list(&service, q.include_branches.unwrap_or(true)).await,
        ),
        Selection::WorktreeDetail(q) => worktree_response(service.get_worktree(&q.id).await),
        Selection::WorktreeDiff(q) => worktree_response(
            worktrees::project_worktree_diff(&service, &q.id, q.max_patch_bytes).await,
        ),
        Selection::WorktreeSync(q) => worktree_response(
            worktrees::project_worktree_sync(gcx, &service, &q.id, q.target_branch).await,
        ),
        _ => unreachable!(),
    }
}

const METADATA: u8 = 1;
const FILES: u8 = 2;
const REGISTRY: u8 = 4;
const REFRESH_PLAN: u8 = 8;
const LINKED_FILES: u8 = 16;

#[derive(Default)]
struct WatchPlan {
    registrations: BTreeMap<PathBuf, RecursiveMode>,
    git_dirs: Vec<PathBuf>,
    linked: Vec<PathBuf>,
    config: Vec<PathBuf>,
    cache_root: PathBuf,
    registry_dirs: Vec<PathBuf>,
}

impl WatchPlan {
    fn add(&mut self, path: &Path, mode: RecursiveMode) {
        if path.is_dir() {
            self.registrations.insert(path.to_path_buf(), mode);
        }
    }

    fn flags(&self, event: &Event) -> u8 {
        if event.need_rescan() {
            return METADATA | REGISTRY | FILES | REFRESH_PLAN;
        }
        if !writes(event) {
            return 0;
        }
        let structural = matches!(
            event.kind,
            EventKind::Create(_) | EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
        );
        event.paths.iter().fold(0, |flags, path| {
            if path == &self.cache_root
                || self
                    .registry_dirs
                    .iter()
                    .any(|dir| path == dir || path == &dir.join("index.json"))
            {
                return flags | REGISTRY | FILES | METADATA | REFRESH_PLAN;
            }
            if self.config.iter().any(|config| path == config) {
                return flags | FILES;
            }
            if let Some(relative) = self
                .git_dirs
                .iter()
                .filter_map(|dir| path.strip_prefix(dir).ok())
                .min_by_key(|path| path.components().count())
            {
                let head = relative
                    .components()
                    .next()
                    .and_then(|part| part.as_os_str().to_str());
                return flags
                    | match head {
                        None => METADATA | REGISTRY | FILES | REFRESH_PLAN,
                        Some("worktrees") => {
                            METADATA | REGISTRY | if structural { REFRESH_PLAN } else { 0 }
                        }
                        Some(
                            "refs" | "index" | "HEAD" | "packed-refs" | "MERGE_HEAD"
                            | "CHERRY_PICK_HEAD" | "REVERT_HEAD" | "rebase-merge" | "rebase-apply"
                            | "ORIG_HEAD",
                        ) => {
                            METADATA
                                | if relative.components().count() == 1 && structural {
                                    REFRESH_PLAN
                                } else {
                                    0
                                }
                        }
                        Some("info" | "config" | "config.worktree") => {
                            METADATA
                                | FILES
                                | if relative.components().count() == 1 && structural {
                                    REFRESH_PLAN
                                } else {
                                    0
                                }
                        }
                        _ => 0,
                    };
            }
            if path
                .file_name()
                .is_some_and(|name| name == ".git" || name == ".refact")
            {
                return flags | METADATA | FILES | REFRESH_PLAN;
            }
            if self.linked.iter().any(|root| path.starts_with(root)) {
                return flags | LINKED_FILES | FILES;
            }
            flags
        })
    }
}

async fn watch_plan(gcx: &Arc<GlobalContext>) -> WatchPlan {
    let mut roots = get_unscoped_project_dirs(gcx.clone()).await;
    if let Ok(git) = git_read::selected_roots(gcx.clone(), None).await {
        roots.extend(git);
    }
    let cache = gcx.cache_dir.clone();
    let overrides = [
        ("indexing.yaml", gcx.cmdline.indexing_yaml.clone()),
        ("privacy.yaml", gcx.cmdline.privacy_yaml.clone()),
    ];
    let config_dir = gcx.config_dir.clone();
    tokio::task::spawn_blocking(move || {
        let mut plan = WatchPlan::default();
        let mut roots: Vec<_> = roots.iter().map(|path| clean_path(path)).collect();
        roots.sort();
        roots.dedup();
        let cache = clean_path(&cache);
        plan.cache_root = cache.join("worktrees");
        plan.add(&cache, RecursiveMode::NonRecursive);
        plan.add(&plan.cache_root.clone(), RecursiveMode::NonRecursive);
        for root in &roots {
            let project = refact_worktrees::service::project_hash_for_path(root);
            let dir = plan.cache_root.join(project);
            plan.add(&dir, RecursiveMode::NonRecursive);
            plan.registry_dirs.push(dir);
        }
        plan.linked = linked_roots(&cache, &roots);
        for path in plan.linked.clone() {
            plan.add(&path, RecursiveMode::Recursive);
        }
        for (name, configured) in overrides {
            let file = if configured.is_empty() {
                config_dir.join(name)
            } else {
                crate::files_correction::canonical_path(configured)
            };
            if let Some(dir) = file.parent() {
                let dir = clean_path(dir);
                plan.add(&dir, RecursiveMode::NonRecursive);
                if let Some(name) = file.file_name() {
                    plan.config.push(dir.join(name));
                }
            }
        }
        for root in &roots {
            plan.add(root, RecursiveMode::NonRecursive);
        }
        for root in roots.iter().chain(plan.linked.clone().iter()) {
            let refact = root.join(".refact");
            plan.add(&refact, RecursiveMode::NonRecursive);
            plan.config
                .extend([refact.join("privacy.yaml"), refact.join("indexing.yaml")]);
            if let Ok(repo) = git2::Repository::discover(root) {
                plan.git_dirs.push(clean_path(repo.path()));
                plan.git_dirs.push(clean_path(repo.commondir()));
            }
        }
        plan.git_dirs.sort();
        plan.git_dirs.dedup();
        for dir in plan.git_dirs.clone() {
            plan.add(&dir, RecursiveMode::NonRecursive);
            for name in ["refs", "worktrees", "info"] {
                let subdir = dir.join(name);
                if std::fs::symlink_metadata(&subdir).is_ok_and(|metadata| metadata.is_dir()) {
                    plan.add(&subdir, RecursiveMode::Recursive);
                }
            }
        }
        plan
    })
    .await
    .unwrap_or_default()
}

fn start_native_watcher(
    gcx: &Arc<GlobalContext>,
    mut ready: Option<tokio::sync::oneshot::Sender<()>>,
) {
    let weak = Arc::downgrade(gcx);
    let closed = gcx.client_state.cancellation();
    let mut workspace = gcx.workspace_changed_tx.as_ref().map(|tx| tx.subscribe());
    let revision = refact_worktrees::service::registry_revision(&gcx.cache_dir);
    let mut registry = revision.changes();
    let mut refresh = WATCH_PLAN_CHANGED.subscribe();
    keyed::spawn(gcx, async move {
        let _revision_owner = revision;
        let pending = Arc::new(AtomicU8::new(0));
        let notification = Arc::new(Notify::new());
        let plan = Arc::new(parking_lot::RwLock::new(WatchPlan::default()));
        let callback_plan = plan.clone();
        let callback_pending = pending.clone();
        let callback_notification = notification.clone();
        let mut watcher = match RecommendedWatcher::new(
            move |event: notify::Result<Event>| {
                let flags = match event {
                    Ok(event) => callback_plan.read().flags(&event),
                    Err(_) => METADATA | REGISTRY | FILES | REFRESH_PLAN,
                };
                if flags != 0 && callback_pending.fetch_or(flags, Ordering::AcqRel) == 0 {
                    callback_notification.notify_one();
                }
            },
            Config::default().with_follow_symlinks(false),
        ) {
            Ok(watcher) => Some(watcher),
            Err(error) => {
                tracing::warn!(%error, "Workspace metadata watcher unavailable");
                None
            }
        };
        let mut applied = BTreeMap::<PathBuf, RecursiveMode>::new();
        let mut rebuild = true;
        loop {
            let Some(gcx) = weak.upgrade() else {
                return;
            };
            if gcx.shutdown_flag.load(Ordering::Acquire) {
                return;
            }
            if rebuild {
                if let Some(watcher) = &mut watcher {
                    let next = tokio::select! {
                        _ = closed.cancelled() => return,
                        next = watch_plan(&gcx) => next,
                    };
                    let desired = next.registrations.clone();
                    *plan.write() = next;
                    applied.retain(|path, mode| {
                        let keep = desired.get(path) == Some(mode) && path.is_dir();
                        if !keep {
                            let _ = watcher.unwatch(path);
                        }
                        keep
                    });
                    for (path, mode) in desired {
                        if !applied.contains_key(&path) {
                            match watcher.watch(&path, mode) {
                                Ok(()) => {
                                    applied.insert(path, mode);
                                }
                                Err(error) => {
                                    tracing::debug!(%error, "Could not watch a workspace metadata path")
                                }
                            }
                        }
                    }
                    FILES_CHANGED.bump();
                    git_changed();
                }
            }
            if let Some(ready) = ready.take() {
                let _ = ready.send(());
            }
            drop(gcx);
            tokio::select! {
                _ = closed.cancelled() => return,
                change = refresh.changed() => {
                    if change.is_err() { return; }
                    rebuild = true;
                }
                change = registry.changed() => {
                    if change.is_err() { return; }
                    WORKTREE_REGISTRY_CHANGED.bump();
                    git_changed();
                    FILES_CHANGED.bump();
                    rebuild = true;
                }
                signal = async {
                    match &mut workspace {
                        Some(receiver) => receiver.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    if matches!(signal, Err(tokio::sync::broadcast::error::RecvError::Closed)) { return; }
                    rebuild = true;
                }
                _ = notification.notified() => {
                    let flags = pending.swap(0, Ordering::AcqRel);
                    if flags & (METADATA | LINKED_FILES) != 0 { git_changed(); }
                    if flags & FILES != 0 { FILES_CHANGED.bump(); }
                    if flags & REGISTRY != 0 { WORKTREE_REGISTRY_CHANGED.bump(); }
                    rebuild = flags & REFRESH_PLAN != 0;
                }
            }
        }
    });
}

pub(crate) fn start(gcx: &Arc<GlobalContext>) {
    start_native_watcher(gcx, None);
    keyed::forward_watch(
        gcx,
        super::state_topics::PRIVACY_CHANGED.subscribe(),
        &FILES_CHANGED,
    );
    keyed::forward_watch(gcx, gcx.agents.subscribe_revisions(), &SYNC_CHANGED);
    if let Some(tx) = &gcx.trajectory_events_tx {
        keyed::forward_broadcast(gcx, tx.subscribe(), &SYNC_CHANGED, |_| true);
    }
    if let Some(tx) = &gcx.task_events_tx {
        keyed::forward_broadcast(gcx, tx.subscribe(), &SYNC_CHANGED, |_| true);
    }
    keyed::forward_broadcast(gcx, gcx.tool_jobs.subscribe(), &SYNC_CHANGED, |event| {
        event
            .binding
            .scope_keys
            .iter()
            .any(|scope| matches!(scope, crate::tool_jobs::ScopeKey::Worktree { .. }))
    });
    start_producers(gcx);
}

fn start_producers(gcx: &Arc<GlobalContext>) {
    let compute: keyed::Compute = Arc::new(|gcx, key| Box::pin(compute(gcx, key)));
    let files = Producer {
        owns: |key| key.topic == Topic::WorkspaceFiles,
        eager: |gcx| vec![super::project_key(gcx, Topic::WorkspaceFiles)],
        changes: FILES_CHANGED.subscribe(),
        coalesce: COALESCE,
        compute: compute.clone(),
    };
    let git = Producer {
        owns: |key| key.topic == Topic::WorkspaceGit,
        eager: |gcx| vec![super::project_key(gcx, Topic::WorkspaceGit)],
        changes: GIT_CHANGED.subscribe(),
        coalesce: COALESCE,
        compute: compute.clone(),
    };
    let worktrees = Producer {
        owns: |key| {
            key.topic == Topic::WorkspaceWorktrees
                && !keyed::variant(key).is_some_and(|variant| variant.starts_with("sync-"))
        },
        eager: |gcx| vec![super::project_key(gcx, Topic::WorkspaceWorktrees)],
        changes: WORKTREES_CHANGED.subscribe(),
        coalesce: COALESCE,
        compute: compute.clone(),
    };
    let sync = Producer {
        owns: |key| {
            key.topic == Topic::WorkspaceWorktrees
                && keyed::variant(key).is_some_and(|variant| variant.starts_with("sync-"))
        },
        eager: |_| Vec::new(),
        changes: SYNC_CHANGED.subscribe(),
        coalesce: COALESCE,
        compute,
    };
    for producer in [files, git, worktrees, sync] {
        keyed::spawn_producer(gcx, producer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, extract::ConnectInfo, http::Request, Router};
    use hyper::body::HttpBody;
    use refact_runtime_api::event_bus::{
        ControlEnvelope, ControlRecord, ControlRequest, DataType, Interest, WireRecord,
    };
    use serde_json::{json, Value};
    use tower::ServiceExt;

    use crate::app_state::AppState;
    use crate::event_bus::hub::{Connection, Partition, Principal};

    async fn setup() -> (tempfile::TempDir, PathBuf, Arc<GlobalContext>) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        let root = dunce::canonicalize(root).unwrap();
        {
            let repo = git2::Repository::init(&root).unwrap();
            let tree = repo.treebuilder(None).unwrap().write().unwrap();
            let tree = repo.find_tree(tree).unwrap();
            let sig = git2::Signature::now("Workspace Tester", "workspace@example.test").unwrap();
            repo.commit(Some("HEAD"), &sig, &sig, "initial", &tree, &[])
                .unwrap();
        }
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            tmp.path().join("cache"),
            tmp.path().join("config"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
        *gcx.documents_state.workspace_vcs_roots.lock().unwrap() = vec![root.clone()];
        std::fs::write(gcx.config_dir.join("privacy.yaml"), "privacy_rules: {}\n").unwrap();
        (tmp, root, gcx)
    }

    fn key(gcx: &GlobalContext, topic: Topic, kind: &str, query: &impl Serialize) -> TopicKey {
        let variant = keyed::encode_variant(kind, query).expect("bounded fixture variant");
        keyed::scoped_key(gcx, topic, None, None, Some(&variant))
    }

    const ACCOUNT: &str = "0123456789abcdef0123456789abcdef";

    fn scoped(gcx: &GlobalContext, key: &TopicKey) -> TopicKey {
        keyed::scoped_key(gcx, key.topic, None, Some(ACCOUNT), keyed::variant(key))
    }

    async fn projected(gcx: &Arc<GlobalContext>, key: &TopicKey) -> Value {
        crate::event_bus::validate_project_key(key, crate::event_bus::project_id(gcx)).unwrap();
        let Projection::Snapshot(payload) = compute(gcx.clone(), key.clone()).await else {
            panic!("no workspace snapshot for {key:?}");
        };
        payload
    }

    #[tokio::test]
    async fn member_projection_files_and_git_are_independent_of_privileged_snapshots() {
        let (_tmp, root, gcx) = setup().await;
        let root_name = root.to_string_lossy().into_owned();
        std::fs::create_dir_all(root.join("src/.refact")).unwrap();
        for (path, data) in [
            ("src/.refact/private.txt", "withheld staged"),
            ("src/.refact/untracked.txt", "withheld untracked"),
            ("src/public.txt", "public staged"),
            ("src/next.txt", "public untracked"),
        ] {
            std::fs::write(root.join(path), data).unwrap();
        }
        {
            let repo = git2::Repository::open(&root).unwrap();
            let mut index = repo.index().unwrap();
            index
                .add_path(Path::new("src/.refact/private.txt"))
                .unwrap();
            index.add_path(Path::new("src/public.txt")).unwrap();
            index.write().unwrap();
        }
        crate::file_index::build_blocking(
            &gcx.file_index,
            std::slice::from_ref(&root),
            &std::sync::atomic::AtomicBool::new(false),
        );
        let files = super::super::project_key(&gcx, Topic::WorkspaceFiles);
        let roots = projected(&gcx, &scoped(&gcx, &files)).await;
        assert_eq!(roots["entries"][0]["path"], root_name);
        let tree = key(
            &gcx,
            Topic::WorkspaceFiles,
            "tree",
            &files::TreeQuery {
                path: Some(root.join("src").to_string_lossy().into_owned()),
                max_entries: Some(2),
            },
        );
        let search = key(
            &gcx,
            Topic::WorkspaceFiles,
            "search",
            &files_search::SearchQuery {
                q: ".txt".into(),
                root: Some(root_name.clone()),
                show_ignored: true,
                ..Default::default()
            },
        );
        for query in [tree, search] {
            let data = projected(&gcx, &scoped(&gcx, &query)).await;
            let names: Vec<_> = data["entries"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row["name"].as_str().unwrap())
                .collect();
            assert_eq!(names, ["next.txt", "public.txt"]);
            assert_eq!(data["truncated"], false);
        }
        let status = super::super::project_key(&gcx, Topic::WorkspaceGit);
        let explicit = key(
            &gcx,
            Topic::WorkspaceGit,
            "status",
            &StatusQuery {
                roots: vec![root_name.clone()],
            },
        );
        start_producers(&gcx);
        let mut privileged = listener(&gcx, std::slice::from_ref(&status)).await;
        let raw = snapshot(&mut privileged, &status, |_| true).await;
        assert!(raw.to_string().contains(".refact"));
        for query in [status, explicit] {
            let scoped = scoped(&gcx, &query);
            let mut member = listener(&gcx, std::slice::from_ref(&scoped)).await;
            let data = snapshot(&mut member, &scoped, |_| true).await;
            let repo = &data["roots"][0];
            assert_eq!(repo["root"], root_name);
            assert_eq!(repo["staged"][0]["relative_path"], "src/public.txt");
            assert_eq!(repo["untracked"][0]["relative_path"], "src/next.txt");
            assert!(!data.to_string().contains(".refact"));
        }
        for (staged, against_head, expected) in [
            (true, false, "+public staged"),
            (false, false, "+public untracked"),
            (false, true, "+public staged"),
        ] {
            let diff = key(
                &gcx,
                Topic::WorkspaceGit,
                "diff",
                &git_read::DiffQuery {
                    root: Some(root_name.clone()),
                    paths: vec![],
                    staged,
                    against_head,
                },
            );
            let raw = projected(&gcx, &diff).await;
            assert!(raw["roots"][0]["patch"]
                .as_str()
                .unwrap()
                .contains("withheld"));
            let data = projected(&gcx, &scoped(&gcx, &diff)).await;
            let patch = data["roots"][0]["patch"].as_str().unwrap();
            assert!(patch.contains(expected), "{patch}");
            assert!(
                !patch.contains("withheld") && !patch.contains(".refact"),
                "{patch}"
            );
        }
        let diff = key(
            &gcx,
            Topic::WorkspaceGit,
            "diff",
            &git_read::DiffQuery {
                paths: vec!["src/next.txt".into()],
                ..Default::default()
            },
        );
        let data = projected(&gcx, &scoped(&gcx, &diff)).await;
        assert!(data["roots"][0]["file_identities"]["src/next.txt"]["worktree"].is_string());
        let branches = key(
            &gcx,
            Topic::WorkspaceGit,
            "branches",
            &BranchesQuery {
                root: Some(root_name.clone()),
            },
        );
        assert_eq!(
            projected(&gcx, &scoped(&gcx, &branches)).await["roots"][0]["root"],
            root_name
        );
        gcx.client_state.cancellation().cancel();
    }

    #[tokio::test]
    async fn member_projection_refuses_hidden_escaped_and_unverified_selectors() {
        let (tmp, root, gcx) = setup().await;
        let outside = tmp.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        let hidden = root.join(".refact");
        std::fs::create_dir(&hidden).unwrap();
        for topic in [Topic::WorkspaceFiles, Topic::WorkspaceGit] {
            for id in ["bad", "0123456789ABCDEF0123456789ABCDEF"] {
                let malformed = keyed::scoped_key(&gcx, topic, None, Some(id), None);
                assert_eq!(validate(&malformed), Err(ErrorCode::InvalidScope));
                assert!(matches!(
                    compute(gcx.clone(), malformed).await,
                    Projection::Revoked
                ));
            }
        }
        let worktrees =
            keyed::scoped_key(&gcx, Topic::WorkspaceWorktrees, None, Some(ACCOUNT), None);
        assert_eq!(validate(&worktrees), Err(ErrorCode::InvalidScope));
        let tree = |path: &Path| {
            key(
                &gcx,
                Topic::WorkspaceFiles,
                "tree",
                &files::TreeQuery {
                    path: Some(path.to_string_lossy().into_owned()),
                    max_entries: None,
                },
            )
        };
        assert!(validate(&tree(&hidden)).is_ok());
        assert_eq!(
            validate(&scoped(&gcx, &tree(&hidden))),
            Err(ErrorCode::InvalidScope)
        );
        let diff = |path: &str| {
            key(
                &gcx,
                Topic::WorkspaceGit,
                "diff",
                &git_read::DiffQuery {
                    paths: vec![path.into()],
                    ..Default::default()
                },
            )
        };
        for name in [
            ".refact/private",
            "nested/.REFACT/private",
            ".git/config",
            "../outside",
            "nested\\.refact\\private",
        ] {
            assert_eq!(
                validate(&scoped(&gcx, &diff(name))),
                Err(ErrorCode::InvalidScope)
            );
        }
        let outside_root = outside.to_string_lossy().into_owned();
        for query in [
            tree(&outside),
            key(
                &gcx,
                Topic::WorkspaceFiles,
                "search",
                &files_search::SearchQuery {
                    root: Some(outside_root.clone()),
                    ..Default::default()
                },
            ),
            key(
                &gcx,
                Topic::WorkspaceGit,
                "branches",
                &BranchesQuery {
                    root: Some(outside_root.clone()),
                },
            ),
            key(
                &gcx,
                Topic::WorkspaceGit,
                "status",
                &StatusQuery {
                    roots: vec![root.to_string_lossy().into_owned(), outside_root.clone()],
                },
            ),
            key(
                &gcx,
                Topic::WorkspaceGit,
                "diff",
                &git_read::DiffQuery {
                    root: Some(outside_root),
                    ..Default::default()
                },
            ),
        ] {
            assert!(matches!(
                compute(gcx.clone(), scoped(&gcx, &query)).await,
                Projection::Revoked
            ));
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
            std::os::unix::fs::symlink(&hidden, root.join("alias")).unwrap();
            for query in [
                tree(&root.join("link")),
                tree(&root.join("alias")),
                diff("link/doc"),
                diff("alias"),
            ] {
                assert!(matches!(
                    compute(gcx.clone(), scoped(&gcx, &query)).await,
                    Projection::Revoked
                ));
            }
        }
    }

    async fn listener(gcx: &GlobalContext, keys: &[TopicKey]) -> Connection {
        let principal = Principal::new("workspace-test".into());
        let mut conn = gcx
            .event_bus
            .open(principal.clone(), crate::event_bus::identity(gcx))
            .unwrap();
        let Some(WireRecord::Control(ControlEnvelope {
            record: ControlRecord::Hello(hello),
            ..
        })) = conn.next().await
        else {
            panic!("missing hello")
        };
        gcx.event_bus
            .commit_with_fresh_snapshots(
                &principal,
                ControlRequest {
                    connection_id: hello.connection_id,
                    request_id: 1,
                    replace: Some(
                        keys.iter()
                            .map(|key| Interest {
                                topic: key.topic,
                                scope: key.scope.clone(),
                                cursor: None,
                                credits: None,
                            })
                            .collect(),
                    ),
                    reset: None,
                },
                |key| {
                    crate::event_bus::validate_project_key(key, crate::event_bus::project_id(gcx))?;
                    Ok(Partition::Project)
                },
                |key| keyed::variant(key).is_some(),
            )
            .unwrap();
        conn
    }

    async fn snapshot(
        conn: &mut Connection,
        key: &TopicKey,
        accept: impl Fn(&Value) -> bool,
    ) -> Value {
        tokio::time::timeout(Duration::from_secs(12), async {
            while let Some(record) = conn.next().await {
                if let WireRecord::Data(data) = record {
                    if data.topic == key.topic
                        && data.scope == key.scope
                        && data.data_type == DataType::Snapshot
                        && accept(&data.payload)
                    {
                        return data.payload;
                    }
                }
            }
            panic!("bus closed before {key:?} snapshot");
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {key:?} snapshot"))
    }

    #[tokio::test]
    async fn external_file_and_git_index_write_publish_without_polling() {
        let (_tmp, root, gcx) = setup().await;
        crate::files_in_workspace::watcher_init(gcx.clone()).await;
        let (ready, watching) = tokio::sync::oneshot::channel();
        start_native_watcher(&gcx, Some(ready));
        start_producers(&gcx);
        tokio::time::timeout(Duration::from_secs(8), watching)
            .await
            .unwrap()
            .unwrap();
        let tree = key(
            &gcx,
            Topic::WorkspaceFiles,
            "tree",
            &files::TreeQuery {
                path: Some(root.to_string_lossy().into_owned()),
                max_entries: None,
            },
        );
        let search = key(
            &gcx,
            Topic::WorkspaceFiles,
            "search",
            &files_search::SearchQuery {
                q: "external".into(),
                ..Default::default()
            },
        );
        let status = super::super::project_key(&gcx, Topic::WorkspaceGit);
        let diff = key(
            &gcx,
            Topic::WorkspaceGit,
            "diff",
            &git_read::DiffQuery {
                root: Some(root.to_string_lossy().into_owned()),
                paths: vec!["external.txt".into()],
                ..Default::default()
            },
        );
        let (mut trees, mut searches, mut statuses, mut diffs) = tokio::join!(
            listener(&gcx, std::slice::from_ref(&tree)),
            listener(&gcx, std::slice::from_ref(&search)),
            listener(&gcx, std::slice::from_ref(&status)),
            listener(&gcx, std::slice::from_ref(&diff))
        );
        snapshot(&mut trees, &tree, |data| {
            data["entries"].as_array().is_some_and(Vec::is_empty)
        })
        .await;
        snapshot(&mut searches, &search, |data| {
            data["entries"].as_array().is_some_and(Vec::is_empty)
        })
        .await;
        snapshot(&mut statuses, &status, |data| {
            data["roots"][0]["untracked"]
                .as_array()
                .is_some_and(Vec::is_empty)
        })
        .await;
        snapshot(&mut diffs, &diff, |data| {
            data["roots"][0]["file_identities"]["external.txt"]["worktree"].is_null()
        })
        .await;

        std::fs::write(root.join("external.txt"), "edited outside the engine\n").unwrap();
        snapshot(&mut trees, &tree, |data| {
            data["entries"][0]["name"] == "external.txt"
        })
        .await;
        snapshot(&mut searches, &search, |data| {
            data["entries"][0]["name"] == "external.txt"
        })
        .await;
        snapshot(&mut statuses, &status, |data| {
            data["roots"][0]["untracked"][0]["relative_path"] == "external.txt"
        })
        .await;
        let edited = snapshot(&mut diffs, &diff, |data| {
            data["roots"][0]["file_identities"]["external.txt"]["worktree"].is_string()
        })
        .await;
        assert!(edited["roots"][0]["file_identities"]["external.txt"]["index"].is_null());
        let result = tokio::process::Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(["add", "--", "external.txt"])
            .output()
            .await
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        snapshot(&mut statuses, &status, |data| {
            data["roots"][0]["staged"][0]["relative_path"] == "external.txt"
        })
        .await;
        snapshot(&mut diffs, &diff, |data| {
            data["roots"][0]["file_identities"]["external.txt"]["index"].is_string()
        })
        .await;
        gcx.client_state.cancellation().cancel();
    }

    #[tokio::test]
    async fn git_stage_command_publishes_without_any_native_watcher() {
        let (_tmp, root, gcx) = setup().await;
        std::fs::write(root.join("stage.txt"), "stage from the API\n").unwrap();
        start_producers(&gcx);
        let status = super::super::project_key(&gcx, Topic::WorkspaceGit);
        let mut conn = listener(&gcx, std::slice::from_ref(&status)).await;
        snapshot(&mut conn, &status, |data| {
            data["roots"][0]["untracked"][0]["relative_path"] == "stage.txt"
        })
        .await;
        let app = AppState::from_gcx(gcx.clone()).await;
        let staged = git_read::handle_v1_git_stage(
            axum::extract::State(app),
            axum::Json(git_read::PathsRequest {
                root: root.to_string_lossy().into_owned(),
                paths: vec!["stage.txt".into()],
            }),
        )
        .await
        .unwrap();
        assert_eq!(staged.staged, 1);
        snapshot(&mut conn, &status, |data| {
            data["roots"][0]["staged"][0]["relative_path"] == "stage.txt"
        })
        .await;
        gcx.client_state.cancellation().cancel();
    }

    #[tokio::test]
    async fn registry_revision_publishes_worktree_snapshot() {
        let (_tmp, root, gcx) = setup().await;
        start_native_watcher(&gcx, None);
        start_producers(&gcx);
        let list = super::super::project_key(&gcx, Topic::WorkspaceWorktrees);
        let mut conn = listener(&gcx, std::slice::from_ref(&list)).await;
        snapshot(&mut conn, &list, |data| {
            data["list"]["worktrees"]
                .as_array()
                .is_some_and(Vec::is_empty)
        })
        .await;
        let mut change = WORKTREE_REGISTRY_CHANGED.subscribe();
        let service =
            refact_worktrees::service::WorktreeService::new_async(gcx.cache_dir.clone(), root)
                .await
                .unwrap();
        let result = service
            .create_worktree(refact_worktrees::types::CreateWorktreeRequest {
                branch: Some("workspace-bus-test".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(8), change.changed())
            .await
            .unwrap()
            .unwrap();
        let id = result.worktree.meta.id;
        let next = snapshot(&mut conn, &list, |data| {
            data["list"]["worktrees"][0]["meta"]["id"] == id
        })
        .await;
        assert_eq!(next["summary"]["summary"]["total_registered"], 1);
        gcx.client_state.cancellation().cancel();
    }

    fn request(uri: &str) -> axum::http::request::Builder {
        Request::builder()
            .uri(uri)
            .extension(ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                33000,
            ))))
    }

    async fn response_code(
        router: &Router,
        connection_id: &Value,
        key: &TopicKey,
        observe: bool,
    ) -> (StatusCode, Value) {
        let mut builder = request("/event-bus/control")
            .method("POST")
            .header("content-type", "application/json");
        if observe {
            builder = builder.header("x-refact-observation", "1");
        }
        let response = router
            .clone()
            .oneshot(
                builder
                    .body(Body::from(
                        json!({"connection_id":connection_id,"request_id":1,"replace":[key]})
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    async fn connection(router: &Router, observe: bool) -> (axum::body::BoxBody, Value) {
        let mut builder = request("/event-bus");
        if observe {
            builder = builder.header("x-refact-observation", "1");
        }
        let response = router
            .clone()
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body();
        let hello = body.data().await.unwrap().unwrap();
        let hello: Value = serde_json::from_slice(hello.strip_prefix(b"data:").unwrap()).unwrap();
        (body, hello["payload"]["connection_id"].clone())
    }

    #[tokio::test]
    async fn workspace_topics_require_matching_project_canonical_key_and_operator() {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
        let (_tmp, _root, gcx) = setup().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        let router = crate::http::routers::v1::make_v1_router(app.clone()).with_state(app);
        let (_body, operator) = connection(&router, false).await;
        let (_body, observer) = connection(&router, true).await;
        for (topic, kind, spaced) in [
            (Topic::WorkspaceFiles, "tree", "{ }"),
            (Topic::WorkspaceGit, "branches", "{ }"),
            (
                Topic::WorkspaceWorktrees,
                "detail",
                "{ \"id\": \"worktree-1\" }",
            ),
        ] {
            let valid = super::super::project_key(&gcx, topic);
            assert_eq!(
                response_code(&router, &observer, &valid, true).await,
                (StatusCode::FORBIDDEN, json!({"code":"unauthorized"}))
            );
            let foreign = TopicKey {
                topic,
                scope: Scope::project("foreign-project"),
            };
            assert_eq!(
                response_code(&router, &operator, &foreign, false).await,
                (StatusCode::FORBIDDEN, json!({"code":"unauthorized"}))
            );
            let noncanonical = format!("{kind}-{}", URL_SAFE_NO_PAD.encode(spaced));
            let invalid = keyed::scoped_key(&gcx, topic, None, None, Some(&noncanonical));
            assert_eq!(
                response_code(&router, &operator, &invalid, false).await,
                (StatusCode::BAD_REQUEST, json!({"code":"invalid_scope"}))
            );
        }
        let invalid_diff = key(
            &gcx,
            Topic::WorkspaceGit,
            "diff",
            &git_read::DiffQuery {
                paths: vec!["../escape.txt".into()],
                ..Default::default()
            },
        );
        assert_eq!(
            response_code(&router, &operator, &invalid_diff, false).await,
            (StatusCode::BAD_REQUEST, json!({"code":"invalid_scope"}))
        );
        let outside = tempfile::tempdir().unwrap();
        let path = outside.path().to_string_lossy().into_owned();
        for key in [
            key(
                &gcx,
                Topic::WorkspaceFiles,
                "tree",
                &files::TreeQuery {
                    path: Some(path.clone()),
                    max_entries: None,
                },
            ),
            key(
                &gcx,
                Topic::WorkspaceGit,
                "status",
                &StatusQuery {
                    roots: vec![path.clone()],
                },
            ),
            key(
                &gcx,
                Topic::WorkspaceWorktrees,
                "detail",
                &DetailQuery {
                    id: "worktree-1".into(),
                    source_workspace_root: Some(path),
                },
            ),
        ] {
            assert!(matches!(
                compute(gcx.clone(), key).await,
                Projection::Revoked
            ));
        }
    }

    #[tokio::test]
    async fn retired_workspace_gets_return_404() {
        let (_tmp, _root, gcx) = setup().await;
        let app = AppState::from_gcx(gcx).await;
        let router = crate::http::routers::v1::make_v1_router(app.clone()).with_state(app);
        for route in [
            "/files/tree",
            "/files/search",
            "/git/diff",
            "/worktrees",
            "/worktrees/summary",
            "/worktrees/example",
            "/worktrees/example/diff",
        ] {
            let response = router
                .clone()
                .oneshot(request(route).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "GET {route}");
        }
    }
}
