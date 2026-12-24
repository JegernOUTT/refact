use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;
use std::path::{Path, PathBuf};
use tracing::info;
use refact_codegraph::QueuedPath;

use crate::global_context::GlobalContext;
use crate::files_in_workspace::{detect_vcs_for_a_file_path, CacheCorrection};
use crate::fuzzy_search::fuzzy_search;
use crate::worktrees::scope::ExecutionScope;
use refact_core::worktree_meta::moved;

pub use refact_files::path_utils::{
    preprocess_path_for_normalization, canonical_path, canonicalize_normalized_path,
    any_glob_matches_path, serialize_path, deserialize_path, CommandSimplifiedDirExt,
    shortify_paths_from_indexed,
};

pub async fn paths_from_anywhere(global_context: Arc<GlobalContext>) -> Vec<PathBuf> {
    let (file_paths_from_memory, paths_from_workspace, paths_from_jsonl) = {
        let documents_state = &global_context.documents_state; // somehow keeps lock until out of scope
        let file_paths_from_memory = documents_state
            .memory_document_map
            .lock()
            .await
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        let paths_from_workspace = documents_state.workspace_files.lock().unwrap().clone();
        let paths_from_jsonl = documents_state.jsonl_files.lock().unwrap().clone();
        (
            file_paths_from_memory,
            paths_from_workspace,
            paths_from_jsonl,
        )
    };

    let worktree_mappings = registered_worktree_path_mappings(global_context.cache_dir.as_path());
    let paths_from_anywhere = file_paths_from_memory.into_iter().chain(
        paths_from_workspace
            .into_iter()
            .chain(paths_from_jsonl.into_iter()),
    );

    dedupe_paths(
        paths_from_anywhere
            .filter_map(|path| normalize_path_for_unscoped_paths(&path, &worktree_mappings)),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredWorktreePathMapping {
    pub root: PathBuf,
    /// The project that serves the worktree.
    pub source_root: PathBuf,
    /// The folder of the main checkout that has the files of `root`: the project's, or the top of its
    /// repository if Refact made the worktree.
    pub copy_of: PathBuf,
    /// Refact did not create the worktree, so the user may also open it as a project of its own.
    pub adopted: bool,
}

impl RegisteredWorktreePathMapping {
    /// The place in the main checkout of a path in the worktree. The worktree stands for its project.
    pub(crate) fn in_main_checkout(&self, path: &Path) -> Option<PathBuf> {
        let place = moved(path, &self.root, &self.copy_of)?;
        match self.source_root.starts_with(&place) {
            true => Some(self.source_root.clone()),
            false => Some(place),
        }
    }

    /// The place in the worktree of a path in the main checkout.
    pub(crate) fn in_worktree(&self, path: &Path) -> Option<PathBuf> {
        match path == self.source_root {
            true => Some(self.root.clone()),
            false => moved(path, &self.copy_of, &self.root),
        }
    }

    /// Whether an engine with these project folders serves the worktree itself, not its project.
    pub(crate) fn is_served_itself(&self, folders: &[PathBuf]) -> bool {
        let overlaps = |it: &PathBuf| it.starts_with(&self.root) || self.root.starts_with(it);
        self.adopted
            && folders.iter().any(overlaps)
            && !folders.iter().any(|it| self.source_root.starts_with(it))
    }
}

const WORKTREE_MAPPINGS_TTL: std::time::Duration = std::time::Duration::from_secs(5);

pub type WorktreePathMappings = Arc<Vec<RegisteredWorktreePathMapping>>;

type CachedWorktreeMappings = (
    Instant,
    refact_worktrees::service::RegistryRevision,
    WorktreePathMappings,
);

static WORKTREE_MAPPINGS_CACHE: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, CachedWorktreeMappings>>,
> = std::sync::OnceLock::new();

pub fn registered_worktree_path_mappings(cache_dir: &Path) -> WorktreePathMappings {
    let mappings = registered_worktree_path_mappings_with_reader(cache_dir, || {
        registered_worktree_path_mappings_uncached(cache_dir)
    });
    let served = crate::host::lock::held_workspace_roots();
    let is_foreign = |it: &RegisteredWorktreePathMapping| it.is_served_itself(&served);
    if !mappings.iter().any(is_foreign) {
        return mappings;
    }
    let applicable = mappings.iter().filter(|it| !is_foreign(it));
    Arc::new(applicable.cloned().collect())
}

fn registered_worktree_path_mappings_with_reader(
    cache_dir: &Path,
    mut read: impl FnMut() -> Vec<RegisteredWorktreePathMapping>,
) -> WorktreePathMappings {
    let cache = WORKTREE_MAPPINGS_CACHE
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    for _ in 0..3 {
        let revision = refact_worktrees::service::registry_revision(cache_dir);
        let is_fresh = |entry: &&CachedWorktreeMappings| {
            entry.1 == revision && entry.0.elapsed() < WORKTREE_MAPPINGS_TTL
        };
        {
            let Some(_publication) = revision.try_read_current() else {
                continue;
            };
            let guard = cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some((_, _, mappings)) = guard.get(cache_dir).filter(is_fresh) {
                return Arc::clone(mappings);
            }
        }
        let fresh = read();
        let Some(_publication) = revision.try_read_current() else {
            continue;
        };
        let mut guard = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let cached = guard.get(cache_dir);
        if let Some((_, _, mappings)) = cached.filter(is_fresh) {
            return Arc::clone(mappings);
        }
        let mappings = cached
            .filter(|(_, _, mappings)| mappings.as_ref() == &fresh)
            .map(|(_, _, mappings)| Arc::clone(mappings))
            .unwrap_or_else(|| Arc::new(fresh));
        guard.insert(
            cache_dir.to_path_buf(),
            (Instant::now(), revision.clone(), Arc::clone(&mappings)),
        );
        return mappings;
    }
    Arc::new(read())
}

#[cfg(test)]
std::thread_local! {
    pub(crate) static BEFORE_COLD_MAPPING_READ: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
}

pub fn registered_worktree_path_mappings_uncached(
    cache_dir: &Path,
) -> Vec<RegisteredWorktreePathMapping> {
    read_worktree_path_mappings(cache_dir)
}

/// Verified checkout mappings, plus those withheld because their source root is missing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PrivacyMappingScan {
    pub mappings: WorktreePathMappings,
    pub orphaned: WorktreePathMappings,
}

pub(crate) fn privacy_worktree_path_mappings(
    cache_dir: &Path,
    previous: &[RegisteredWorktreePathMapping],
    report: impl Fn(&Path, &str),
) -> PrivacyMappingScan {
    let retained = || PrivacyMappingScan {
        mappings: Arc::new(previous.to_vec()),
        orphaned: Arc::default(),
    };
    let root = canonicalize_normalized_path(cache_dir.join("worktrees"));
    let entries = match std::fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if is_missing_path(&error) => return PrivacyMappingScan::default(),
        Err(error) => {
            report(&root, &error.to_string());
            return retained();
        }
    };
    let entries = match entries.collect::<Result<Vec<_>, _>>() {
        Ok(entries) => entries,
        Err(error) => {
            report(&root, &error.to_string());
            return retained();
        }
    };
    let mut mappings = Vec::new();
    let mut orphaned = Vec::new();
    for entry in entries {
        let path = entry.path();
        let hash = entry.file_name();
        let Some(hash) = hash
            .to_str()
            .filter(|hash| hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
        else {
            continue;
        };
        let result = (|| {
            if !entry
                .file_type()
                .map_err(|error| error.to_string())?
                .is_dir()
            {
                return Ok((Vec::new(), false));
            }
            read_privacy_project_mappings(&path, hash)
        })();
        match result {
            Ok((project, false)) => mappings.extend(project),
            Ok((project, true)) => orphaned.extend(project),
            Err(error) => {
                report(&path, &error);
                let is_of_project = |mapping: &&RegisteredWorktreePathMapping| {
                    refact_worktrees::service::project_hash_for_path(&mapping.source_root) == hash
                };
                mappings.extend(previous.iter().filter(is_of_project).cloned());
            }
        }
    }
    sort_worktree_path_mappings(&mut mappings);
    sort_worktree_path_mappings(&mut orphaned);
    PrivacyMappingScan {
        mappings: Arc::new(mappings),
        orphaned: Arc::new(orphaned),
    }
}

pub(crate) type PrivacyMappingStamp = Vec<(PathBuf, Option<(std::time::SystemTime, u64)>)>;

/// Metadata that changes whenever a scan could: every registry file and every known source.
/// `None` when it cannot be taken, so the caller scans.
pub(crate) fn privacy_mapping_stamp(
    cache_dir: &Path,
    sources: &[PathBuf],
) -> Option<PrivacyMappingStamp> {
    let stamp = |path: PathBuf| -> Option<_> {
        let metadata = match std::fs::metadata(&path) {
            Ok(metadata) => Some((metadata.modified().ok()?, metadata.len())),
            Err(error) if is_missing_path(&error) => None,
            Err(_) => return None,
        };
        Some((path, metadata))
    };
    let root = canonicalize_normalized_path(cache_dir.join("worktrees"));
    let mut stamps = vec![stamp(root.clone())?];
    match std::fs::read_dir(&root) {
        Ok(entries) => {
            for entry in entries {
                stamps.push(stamp(entry.ok()?.path().join("index.json"))?);
            }
        }
        Err(error) if is_missing_path(&error) => {}
        Err(_) => return None,
    }
    for source in sources {
        stamps.push(stamp(source.clone())?);
    }
    stamps.sort();
    Some(stamps)
}

/// A project's verified mappings; `true` when they are withheld because the source is missing.
pub(crate) fn read_privacy_project_mappings(
    project: &Path,
    hash: &str,
) -> Result<(Vec<RegisteredWorktreePathMapping>, bool), String> {
    let bytes = match std::fs::read(project.join("index.json")) {
        Ok(bytes) => bytes,
        Err(error) if is_missing_path(&error) => return Ok((Vec::new(), false)),
        Err(error) => return Err(error.to_string()),
    };
    let registry: refact_worktrees::types::WorktreeRegistry =
        serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    let mappings = privacy_mappings_from_registry(project, hash, &registry)?;
    if !mappings.is_empty() {
        match std::fs::metadata(&registry.source_workspace_root) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Err("Registry source is not a directory".into()),
            Err(error) if is_missing_path(&error) => return Ok((mappings, true)),
            Err(error) => return Err(error.to_string()),
        }
    }
    Ok((mappings, false))
}

pub(crate) fn privacy_mappings_from_registry(
    project: &Path,
    hash: &str,
    registry: &refact_worktrees::types::WorktreeRegistry,
) -> Result<Vec<RegisteredWorktreePathMapping>, String> {
    let (mappings, rejected) = accepted_privacy_mappings(project, hash, registry);
    match rejected {
        Some(error) => Err(error),
        None => Ok(mappings),
    }
}

/// The mappings of the records that pass the privacy identity checks, and the first rejection.
pub(crate) fn accepted_privacy_mappings(
    project: &Path,
    hash: &str,
    registry: &refact_worktrees::types::WorktreeRegistry,
) -> (Vec<RegisteredWorktreePathMapping>, Option<String>) {
    use refact_worktrees::service::{is_registered_place, project_hash_for_path, validate_worktree_id};
    let source = &registry.source_workspace_root;
    if registry.schema_version != 1
        || registry.project_hash != hash
        || !source.is_absolute()
        || project_hash_for_path(source) != hash
    {
        return (
            Vec::new(),
            Some("Registry project identity does not match its directory".into()),
        );
    }
    let mut seen = HashSet::new();
    let mut rejected = None;
    let mut mappings = Vec::new();
    for record in &registry.records {
        let meta = &record.meta;
        if let Err(error) = validate_worktree_id(&meta.id) {
            rejected.get_or_insert(error);
            continue;
        }
        if !is_registered_place(project, meta)
            || meta.source_workspace_root != *source
            || !seen.insert(&meta.id)
        {
            let error = "Registry record identity does not match its project";
            rejected.get_or_insert_with(|| error.into());
            continue;
        }
        mappings.push(RegisteredWorktreePathMapping {
            root: meta.root.clone(),
            source_root: source.clone(),
            copy_of: meta.copied_folder(),
            adopted: meta.is_adopted(),
        });
    }
    (mappings, rejected)
}

fn read_worktree_path_mappings(cache_dir: &Path) -> Vec<RegisteredWorktreePathMapping> {
    #[cfg(test)]
    if let Some(before_read) = BEFORE_COLD_MAPPING_READ.with(|slot| slot.borrow_mut().take()) {
        before_read();
    }
    let worktrees_root = canonicalize_normalized_path(cache_dir.join("worktrees"));
    let project_dirs = match std::fs::read_dir(&worktrees_root) {
        Ok(entries) => entries,
        Err(_) => return Vec::new(),
    };

    let mut mappings = Vec::new();
    let mut seen = HashSet::new();
    for project_dir in project_dirs.filter_map(Result::ok) {
        let Ok(ProjectRegistry::Mappings(project)) =
            registered_worktree_project_mappings(&project_dir.path())
        else {
            continue;
        };
        for mapping in project {
            if seen.insert((mapping.root.clone(), mapping.source_root.clone())) {
                mappings.push(mapping);
            }
        }
    }
    sort_worktree_path_mappings(&mut mappings);
    mappings
}

pub(crate) fn sort_worktree_path_mappings(mappings: &mut [RegisteredWorktreePathMapping]) {
    mappings.sort_by(|a, b| {
        b.root
            .components()
            .count()
            .cmp(&a.root.components().count())
            .then_with(|| a.root.cmp(&b.root))
            .then_with(|| a.source_root.cmp(&b.source_root))
    });
}

/// One project's registry, as read from its directory.
pub(crate) enum ProjectRegistry {
    /// There is no registry file, or the source project it serves is gone.
    Absent,
    /// The mappings its valid records declare.
    Mappings(Vec<RegisteredWorktreePathMapping>),
}

/// One project's registered worktree mappings. `Err` only when the registry or its source
/// exists but cannot be read, checked or parsed; a missing one is `Absent`.
pub(crate) fn registered_worktree_project_mappings(
    project_dir: &Path,
) -> std::io::Result<ProjectRegistry> {
    let registry_cache_root = canonicalize_normalized_path(project_dir.to_path_buf());
    let Some(project_hash) = registry_cache_root
        .file_name()
        .and_then(|name| name.to_str())
    else {
        return Ok(ProjectRegistry::Absent);
    };
    let content = match std::fs::read_to_string(project_dir.join("index.json")) {
        Ok(content) => content,
        Err(error) if is_missing_path(&error) => return Ok(ProjectRegistry::Absent),
        Err(error) => return Err(error),
    };
    let registry = serde_json::from_str::<refact_worktrees::types::WorktreeRegistry>(&content)
        .map_err(std::io::Error::other)?;
    if registry.project_hash != project_hash {
        return Ok(ProjectRegistry::Mappings(Vec::new()));
    }
    let registry_source = canonicalize_normalized_path(registry.source_workspace_root.clone());
    match std::fs::metadata(&registry_source) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Ok(ProjectRegistry::Absent),
        Err(error) if is_missing_path(&error) => return Ok(ProjectRegistry::Absent),
        Err(error) => return Err(error),
    }
    let source_hash_matches = [&registry_source, &registry.source_workspace_root]
        .into_iter()
        .any(|candidate| {
            refact_worktrees::service::project_hash_for_path(candidate) == registry.project_hash
        });
    if !source_hash_matches {
        return Ok(ProjectRegistry::Mappings(Vec::new()));
    }
    let mut mappings = Vec::new();
    for record in registry.records {
        let adopted = record.meta.is_adopted()
            && refact_worktrees::service::is_registered_place(&registry_cache_root, &record.meta);
        let copy_of = canonicalize_normalized_path(record.meta.copied_folder());
        let root = canonicalize_normalized_path(record.meta.root);
        let expected_root = canonicalize_normalized_path(registry_cache_root.join(&record.meta.id));
        if root != expected_root && !adopted {
            continue;
        }
        // Every kept record shares the registry's source, whose directory was checked above.
        let source_root = canonicalize_normalized_path(record.meta.source_workspace_root);
        if source_root != registry_source {
            continue;
        }
        mappings.push(RegisteredWorktreePathMapping {
            root,
            source_root,
            copy_of,
            adopted,
        });
    }
    Ok(ProjectRegistry::Mappings(mappings))
}

/// The path does not exist, including when an ancestor of it is no longer a directory.
fn is_missing_path(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

fn map_registered_worktree_path<'a>(
    path: &Path,
    mappings: impl IntoIterator<Item = &'a RegisteredWorktreePathMapping>,
) -> Option<PathBuf> {
    let path = canonicalize_normalized_path(path.to_path_buf());
    mappings
        .into_iter()
        .find_map(|mapping| mapping.in_main_checkout(&path))
        .map(canonicalize_normalized_path)
}

pub fn normalize_path_for_unscoped_paths(
    path: &Path,
    mappings: &[RegisteredWorktreePathMapping],
) -> Option<PathBuf> {
    normalize_existing_path(path, mappings)
}

fn normalize_existing_path<'a>(
    path: &Path,
    mappings: impl IntoIterator<Item = &'a RegisteredWorktreePathMapping>,
) -> Option<PathBuf> {
    if let Some(mapped) = map_registered_worktree_path(path, mappings) {
        return mapped.exists().then_some(mapped);
    }
    Some(canonicalize_normalized_path(path.to_path_buf()))
}

pub fn normalize_path_for_unscoped_root_selection(
    path: &Path,
    mappings: &[RegisteredWorktreePathMapping],
) -> Option<PathBuf> {
    map_registered_worktree_path(path, mappings)
        .or_else(|| Some(canonicalize_normalized_path(path.to_path_buf())))
}

pub fn resolve_codegraph_queue_path(
    path: &Path,
    mappings: &[RegisteredWorktreePathMapping],
) -> QueuedPath {
    let read_path = canonicalize_normalized_path(path.to_path_buf());
    let store_path =
        map_registered_worktree_path(&read_path, mappings).unwrap_or_else(|| read_path.clone());
    QueuedPath::new(
        store_path.to_string_lossy().to_string(),
        read_path.to_string_lossy().to_string(),
    )
}

fn dedupe_paths(paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for path in paths {
        if seen.insert(path.clone()) {
            result.push(path);
        }
    }
    result
}

pub fn project_dirs_for_unscoped_paths(cache_dir: &Path, project_dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mappings = registered_worktree_path_mappings(cache_dir);
    project_dirs_with_mappings(project_dirs, &mappings)
}

pub fn project_dirs_with_mappings(
    project_dirs: &[PathBuf],
    mappings: &[RegisteredWorktreePathMapping],
) -> Vec<PathBuf> {
    // An adopted worktree that is open as a project is a project of its own.
    let own = mappings.iter().filter(|mapping| !mapping.adopted);
    dedupe_paths(
        project_dirs
            .iter()
            .filter_map(|path| normalize_existing_path(path, own.clone()))
            .filter(|path| path.is_dir()),
    )
}

pub const FILES_CACHE_DEBOUNCE_SECONDS: f64 = 5.0;

pub async fn mark_files_cache_dirty(cache_dirty: &Arc<tokio::sync::Mutex<f64>>) {
    let deadline = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
        + FILES_CACHE_DEBOUNCE_SECONDS;
    let mut dirty = cache_dirty.lock().await;
    if *dirty <= 0.0 || deadline < *dirty {
        *dirty = deadline;
    }
}

pub async fn files_cache_rebuild_as_needed(
    global_context: Arc<GlobalContext>,
) -> Arc<CacheCorrection> {
    let cache_dirty_arc = global_context.documents_state.cache_dirty.clone();
    let mut cache_correction_arc = global_context
        .documents_state
        .cache_correction
        .lock()
        .unwrap()
        .clone();

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let mut cache_dirty_ref = cache_dirty_arc.lock().await;
    if *cache_dirty_ref > 0.0 && now > *cache_dirty_ref {
        info!("rebuilding files cache...");
        // NOTE: we build cache on each add/delete file inside the workspace.
        // There should be a way to build cache once and then update it.
        let start_time = Instant::now();
        let paths_from_anywhere = paths_from_anywhere(global_context.clone()).await;
        let workspace_folders = get_unscoped_project_dirs(global_context.clone()).await;
        let cache_correction = CacheCorrection::build(&paths_from_anywhere, &workspace_folders);

        info!(
            "rebuild completed in {:.3}s, over {}",
            start_time.elapsed().as_secs_f64(),
            paths_from_anywhere.len()
        );
        cache_correction_arc = Arc::new(cache_correction);
        {
            let cx = global_context.clone();
            *cx.documents_state.cache_correction.lock().unwrap() = cache_correction_arc.clone();
        }
        *cache_dirty_ref = 0.0;
    }

    cache_correction_arc
}

async fn complete_path_with_project_dir(
    gcx: Arc<GlobalContext>,
    correction_candidate: &String,
    is_dir: bool,
) -> Option<PathBuf> {
    fn path_exists(path: &PathBuf, is_dir: bool) -> bool {
        (is_dir && path.is_dir()) || (!is_dir && path.is_file())
    }
    let candidate_path = canonical_path(correction_candidate);
    let project_dirs = get_unscoped_project_dirs(gcx.clone()).await;
    for p in project_dirs {
        if path_exists(&candidate_path, is_dir) && candidate_path.starts_with(&p) {
            return Some(candidate_path);
        }

        // This might save a roundtrip:
        // .../project1/project1/1.cpp
        // model likes to output only one "project1" of the two needed
        if candidate_path.starts_with(&p) {
            let last_component = p
                .components()
                .last()
                .map(|x| x.as_os_str().to_string_lossy().to_string())
                .unwrap_or("".to_string());
            let last_component_duplicated = p.join(&last_component).join(
                &candidate_path
                    .strip_prefix(&p)
                    .unwrap_or(candidate_path.as_path()),
            );
            if path_exists(&last_component_duplicated, is_dir) {
                info!(
                    "autocorrected by duplicating the project last component: {} -> {}",
                    p.to_string_lossy().to_string(),
                    last_component_duplicated.to_string_lossy().to_string()
                );
                return Some(last_component_duplicated);
            }
        }
    }
    None
}

async fn _correct_to_nearest(
    gcx: Arc<GlobalContext>,
    correction_candidate: &String,
    is_dir: bool,
    fuzzy: bool,
    top_n: usize,
) -> Vec<String> {
    if let Some(fixed) =
        complete_path_with_project_dir(gcx.clone(), correction_candidate, is_dir).await
    {
        return vec![fixed.to_string_lossy().to_string()];
    }

    let cache_correction_arc = files_cache_rebuild_as_needed(gcx.clone()).await;
    // it's dangerous to use cache_correction_arc without a mutex, but should be fine as long as it's read-only
    // (another thread never writes to the map itself, it can only replace the arc with a different map)

    // NOTE: do we need top_n here?
    let correction_cache = if is_dir {
        &cache_correction_arc.directories
    } else {
        &cache_correction_arc.filenames
    };
    let matches = correction_cache.find_matches(&PathBuf::from(correction_candidate));
    if matches.is_empty() {
        info!(
            "not found {:?} in cache_correction, is_dir={}",
            correction_candidate, is_dir
        );
    } else {
        return matches
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect::<Vec<String>>();
    }

    if fuzzy {
        info!(
            "fuzzy search {:?} is_dir={}, cache_fuzzy_arc.len={}",
            correction_candidate,
            is_dir,
            correction_cache.len()
        );
        return fuzzy_search(
            correction_candidate,
            correction_cache.short_paths_iter(),
            top_n,
            &['/', '\\'],
        );
    }

    vec![]
}

pub async fn correct_to_nearest_filename(
    gcx: Arc<GlobalContext>,
    correction_candidate: &String,
    fuzzy: bool,
    top_n: usize,
) -> Vec<String> {
    _correct_to_nearest(gcx, correction_candidate, false, fuzzy, top_n).await
}

pub async fn correct_to_nearest_dir_path(
    gcx: Arc<GlobalContext>,
    correction_candidate: &String,
    fuzzy: bool,
    top_n: usize,
) -> Vec<String> {
    _correct_to_nearest(gcx, correction_candidate, true, fuzzy, top_n).await
}

pub async fn get_raw_project_dirs(gcx: Arc<GlobalContext>) -> Vec<PathBuf> {
    let workspace_folders = gcx.documents_state.workspace_folders.clone();
    let workspace_folders_locked = workspace_folders.lock().unwrap();
    workspace_folders_locked.iter().cloned().collect::<Vec<_>>()
}

pub async fn get_project_dirs(gcx: Arc<GlobalContext>) -> Vec<PathBuf> {
    project_dirs_for_unscoped_paths(
        gcx.cache_dir.as_path(),
        get_raw_project_dirs(gcx.clone()).await.as_slice(),
    )
}

pub async fn get_unscoped_project_dirs(gcx: Arc<GlobalContext>) -> Vec<PathBuf> {
    get_project_dirs(gcx).await
}

pub async fn get_project_dirs_with_execution_scope(
    gcx: Arc<GlobalContext>,
    execution_scope: Option<&ExecutionScope>,
) -> Vec<PathBuf> {
    if let Some(scope) = execution_scope {
        if scope.is_enforced() {
            return scope.effective_project_dirs();
        }
    }
    get_unscoped_project_dirs(gcx).await
}

pub async fn get_active_project_path(gcx: Arc<GlobalContext>) -> Option<PathBuf> {
    let workspace_folders = get_unscoped_project_dirs(gcx.clone()).await;
    if workspace_folders.is_empty() {
        return None;
    }

    let worktree_mappings = registered_worktree_path_mappings(gcx.cache_dir.as_path());
    let active_file = gcx
        .documents_state
        .active_file_path
        .lock()
        .await
        .clone()
        .and_then(|path| normalize_path_for_unscoped_root_selection(&path, &worktree_mappings));
    // tracing::info!("get_active_project_path(), active_file={:?} workspace_folders={:?}", active_file, workspace_folders);

    let active_file_path = if let Some(active_file) = active_file {
        active_file
    } else {
        // tracing::info!("returning the first workspace folder: {:?}", workspace_folders[0]);
        return Some(workspace_folders[0].clone());
    };

    if !workspace_folders
        .iter()
        .any(|folder| active_file_path.starts_with(folder))
    {
        return Some(workspace_folders[0].clone());
    }

    if let Some((path, _)) = detect_vcs_for_a_file_path(&active_file_path).await {
        // tracing::info!("found VCS path: {:?}", path);
        if workspace_folders
            .iter()
            .any(|folder| path.starts_with(folder))
        {
            return Some(path);
        }
    }

    // Without VCS, return one of workspace_folders that is a parent for active_file_path
    for f in workspace_folders {
        if active_file_path.starts_with(&f) {
            // tracing::info!("found that {:?} is the workspace folder", f);
            return Some(f);
        }
    }

    tracing::info!("no project is active");
    None
}

pub async fn get_active_workspace_folder(gcx: Arc<GlobalContext>) -> Option<PathBuf> {
    let workspace_folders = get_unscoped_project_dirs(gcx.clone()).await;

    let worktree_mappings = registered_worktree_path_mappings(gcx.cache_dir.as_path());
    let active_file = gcx
        .documents_state
        .active_file_path
        .lock()
        .await
        .clone()
        .and_then(|path| normalize_path_for_unscoped_root_selection(&path, &worktree_mappings));
    if let Some(active_file) = active_file {
        for f in &workspace_folders {
            if active_file.starts_with(f) {
                tracing::info!("found that {:?} is the workspace folder", f);
                return Some(f.clone());
            }
        }
    }

    if let Some(first_workspace_folder) = workspace_folders.first() {
        tracing::info!(
            "found that {:?} is the workspace folder",
            first_workspace_folder
        );
        Some(first_workspace_folder.clone())
    } else {
        None
    }
}

pub async fn shortify_paths(gcx: Arc<GlobalContext>, paths: &Vec<String>) -> Vec<String> {
    let cache_correction_arc = files_cache_rebuild_as_needed(gcx.clone()).await;
    shortify_paths_from_indexed(&cache_correction_arc, paths)
}

pub async fn check_if_its_inside_a_workspace_or_config(
    gcx: Arc<GlobalContext>,
    path: &Path,
) -> Result<(), String> {
    let workspace_folders = get_unscoped_project_dirs(gcx.clone()).await;
    let config_dir = gcx.config_dir.clone();
    let lexical = lexically_normalized(path);
    let path = canonicalize_normalized_path(path.to_path_buf());
    let workspace_folders_normalized = workspace_folders
        .iter()
        .map(|path| canonicalize_normalized_path(path.clone()))
        .collect::<Vec<_>>();
    let config_dir = canonicalize_normalized_path(config_dir);
    let managed = [
        gcx.cache_dir.join("worktrees"),
        canonicalize_normalized_path(gcx.cache_dir.clone()).join("worktrees"),
        canonicalize_normalized_path(gcx.cache_dir.join("worktrees")),
    ];
    // A path spelled or resolved under the managed worktrees directory gets nothing from a
    // workspace root: only a verified checkout grants access.
    let managed_path = [&lexical, &path]
        .iter()
        .any(|spelling| managed.iter().any(|root| spelling.starts_with(root)));
    let in_workspace = workspace_folders_normalized
        .iter()
        .any(|dir| path.starts_with(dir))
        && (!managed_path
            || registered_worktree_roots(gcx.cache_dir.as_path())
                .into_iter()
                .map(canonicalize_normalized_path)
                .any(|root| path.starts_with(&root)));

    if in_workspace || path.starts_with(&config_dir) {
        Ok(())
    } else {
        Err(format!(
            "Path '{path:?}' is outside of project directories:\n{workspace_folders_normalized:?}"
        ))
    }
}

/// Absolute, with `.` and `..` removed, without resolving symlinks.
fn lexically_normalized(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            component => normalized.push(component),
        }
    }
    normalized
}

pub fn registered_worktree_roots(cache_dir: &Path) -> Vec<PathBuf> {
    registered_worktree_path_mappings(cache_dir)
        .iter()
        .map(|mapping| mapping.root.clone())
        .collect()
}

pub async fn check_if_its_inside_a_workspace_worktree_or_config(
    gcx: Arc<GlobalContext>,
    path: &Path,
) -> Result<(), String> {
    let outside_error = match check_if_its_inside_a_workspace_or_config(gcx.clone(), path).await {
        Ok(()) => return Ok(()),
        Err(error) => error,
    };
    let path = canonicalize_normalized_path(path.to_path_buf());
    let worktrees_root = canonicalize_normalized_path(gcx.cache_dir.join("worktrees"));
    let is_inside = |mapping: &RegisteredWorktreePathMapping| {
        let root = canonicalize_normalized_path(mapping.root.clone());
        (mapping.adopted || root.starts_with(&worktrees_root)) && path.starts_with(&root)
    };
    if registered_worktree_path_mappings(gcx.cache_dir.as_path())
        .iter()
        .any(is_inside)
    {
        return Ok(());
    }
    Err(outside_error)
}

#[cfg(test)]
mod tests {
    use super::{
        canonicalize_normalized_path, correct_to_nearest_filename, get_unscoped_project_dirs,
        paths_from_anywhere,
    };
    use refact_worktrees::types::{WorktreeMeta, WorktreeRegistry, WorktreeRegistryRecord};
    #[cfg(all(
        not(all(target_arch = "aarch64", target_os = "linux")),
        not(debug_assertions)
    ))]
    use crate::fuzzy_search::fuzzy_search;
    use std::fs;
    use std::path::{Path, PathBuf};

    fn normalized_path(path: &Path) -> PathBuf {
        canonicalize_normalized_path(path.to_path_buf())
    }

    fn assert_single_normalized_candidate(candidates: Vec<String>, expected: &Path) {
        assert_eq!(candidates.len(), 1);
        assert_eq!(
            normalized_path(Path::new(&candidates[0])),
            normalized_path(expected)
        );
    }

    fn worktree_root(cache_dir: &Path, source: &Path, id: &str) -> PathBuf {
        let source = normalized_path(source);
        cache_dir
            .join("worktrees")
            .join(refact_worktrees::service::project_hash_for_path(&source))
            .join(id)
    }

    fn write_worktree_registry(cache_dir: &Path, source: &Path, worktree: &Path) {
        let source = normalized_path(source);
        let worktree = normalized_path(worktree);
        let hash = refact_worktrees::service::project_hash_for_path(&source);
        let registry_dir = cache_dir.join("worktrees").join(&hash);
        fs::create_dir_all(&registry_dir).unwrap();
        let registry = WorktreeRegistry {
            schema_version: 1,
            source_workspace_root: source.clone(),
            project_hash: hash,
            records: vec![WorktreeRegistryRecord {
                creator_chat_id: None,
                meta: WorktreeMeta {
                    id: "wt".to_string(),
                    kind: "chat".to_string(),
                    root: worktree,
                    source_workspace_root: source.clone(),
                    repo_root: source.clone(),
                    branch: Some("refact/chat/test".to_string()),
                    base_branch: Some("main".to_string()),
                    base_commit: None,
                    task_id: None,
                    card_id: None,
                    agent_id: None,
                    enforce: true,
                },
                created_at: "2026-01-01T00:00:00Z".to_string(),
                updated_at: "2026-01-01T00:00:00Z".to_string(),
                last_seen_at: None,
                references: Vec::new(),
                last_known_status: None,
            }],
        };
        fs::write(
            registry_dir.join("index.json"),
            serde_json::to_string_pretty(&registry).unwrap(),
        )
        .unwrap();
    }

    /// Refact's worktree is a copy of the whole repository, of which the project is a subfolder.
    #[test]
    fn a_worktree_stands_for_its_project_and_its_files_for_those_of_the_repository() {
        let mapping = super::RegisteredWorktreePathMapping {
            root: "/cache/own".into(),
            source_root: "/repo/apps/shop".into(),
            copy_of: "/repo".into(),
            adopted: false,
        };
        for (there, here) in [
            ("", "/repo/apps/shop"),
            ("apps", "/repo/apps/shop"),
            ("apps/shop", "/repo/apps/shop"),
            ("apps/shop/src/a.py", "/repo/apps/shop/src/a.py"),
            ("libs/b.py", "/repo/libs/b.py"),
        ] {
            let place = mapping.in_main_checkout(&mapping.root.join(there));
            assert_eq!(place.as_deref(), Some(Path::new(here)), "{there}");
        }
        for (here, there) in [
            ("/repo/apps/shop", Some("/cache/own")),
            ("/repo/apps/shop/admin", Some("/cache/own/apps/shop/admin")),
            ("/repo/libs", Some("/cache/own/libs")),
            ("/repository", None),
        ] {
            let place = mapping.in_worktree(Path::new(here));
            assert_eq!(place.as_deref(), there.map(Path::new), "{here}");
        }
    }

    #[test]
    fn mapping_refresh_fences_publication_and_preserves_equal_values_after_ttl() {
        use super::{registered_worktree_path_mappings_with_reader, RegisteredWorktreePathMapping};
        use refact_worktrees::service::WorktreeService;
        use std::sync::Arc;

        let cache = tempfile::tempdir().unwrap();
        let source = tempfile::tempdir().unwrap();
        let service =
            WorktreeService::new(cache.path().to_path_buf(), source.path().to_path_buf()).unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let expected = runtime.block_on(service.load_registry()).unwrap();
        let mapping = RegisteredWorktreePathMapping {
            root: cache.path().join("mapping"),
            source_root: source.path().to_path_buf(),
            copy_of: source.path().to_path_buf(),
            adopted: false,
        };
        let mut reads = 0;
        let mappings = registered_worktree_path_mappings_with_reader(cache.path(), || {
            reads += 1;
            if reads == 1 {
                runtime
                    .block_on(service.compare_and_save_registry(&expected, &expected))
                    .unwrap();
                Vec::new()
            } else {
                vec![mapping.clone()]
            }
        });
        assert_eq!(reads, 2);
        assert_eq!(mappings.as_ref(), &vec![mapping.clone()]);

        super::WORKTREE_MAPPINGS_CACHE
            .get()
            .unwrap()
            .lock()
            .unwrap()
            .get_mut(cache.path())
            .unwrap()
            .0 = std::time::Instant::now() - super::WORKTREE_MAPPINGS_TTL;
        let refreshed =
            registered_worktree_path_mappings_with_reader(cache.path(), || vec![mapping.clone()]);
        assert!(Arc::ptr_eq(&mappings, &refreshed));

        super::WORKTREE_MAPPINGS_CACHE
            .get()
            .unwrap()
            .lock()
            .unwrap()
            .get_mut(cache.path())
            .unwrap()
            .0 = std::time::Instant::now() - super::WORKTREE_MAPPINGS_TTL;
        let unstable = registered_worktree_path_mappings_with_reader(cache.path(), || {
            runtime
                .block_on(service.compare_and_save_registry(&expected, &expected))
                .unwrap();
            vec![mapping.clone()]
        });
        let coherent =
            registered_worktree_path_mappings_with_reader(cache.path(), || vec![mapping.clone()]);
        assert!(!Arc::ptr_eq(&unstable, &coherent));
    }

    #[test]
    fn slow_mapping_refresh_does_not_block_or_overwrite_another_refresh() {
        use super::{registered_worktree_path_mappings_with_reader, RegisteredWorktreePathMapping};
        use std::{
            sync::{mpsc, Arc},
            thread,
            time::Duration,
        };

        let cache = tempfile::tempdir().unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let slow_path = cache.path().to_path_buf();
        let slow = thread::spawn(move || {
            registered_worktree_path_mappings_with_reader(&slow_path, || {
                started_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Vec::new()
            })
        });
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let (finished_tx, finished_rx) = mpsc::channel();
        let fast_path = cache.path().to_path_buf();
        let fast = thread::spawn(move || {
            let mappings = registered_worktree_path_mappings_with_reader(&fast_path, || {
                vec![RegisteredWorktreePathMapping {
                    root: fast_path.join("worktree"),
                    source_root: fast_path.join("source"),
                    copy_of: fast_path.join("source"),
                    adopted: false,
                }]
            });
            let _ = finished_tx.send(mappings);
        });
        let fast_result = finished_rx.recv_timeout(Duration::from_secs(5));
        release_tx.send(()).unwrap();
        fast.join().unwrap();
        let slow_result = slow.join().unwrap();
        let published = fast_result.expect("blocked reader held the mapping cache mutex");
        assert!(Arc::ptr_eq(&slow_result, &published));
    }

    #[tokio::test]
    async fn unscoped_project_dirs_map_registered_worktree_to_source_when_source_absent() {
        let source_temp = tempfile::tempdir().unwrap();
        let source = source_temp.path().join("source");
        fs::create_dir_all(source.join("src")).unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let worktree = worktree_root(&gcx.cache_dir, &source, "wt");
        fs::create_dir_all(worktree.join("src")).unwrap();
        let source_file = source.join("src").join("lib.rs");
        let worktree_file = worktree.join("src").join("lib.rs");
        fs::write(&source_file, "fn source() {}\n").unwrap();
        fs::write(&worktree_file, "fn worktree() {}\n").unwrap();
        write_worktree_registry(&gcx.cache_dir, &source, &worktree);

        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![worktree.clone()];
        *gcx.documents_state.workspace_files.lock().unwrap() = vec![worktree_file.clone()];
        *gcx.documents_state.cache_dirty.lock().await = 1.0;

        let project_dirs = get_unscoped_project_dirs(gcx.clone()).await;
        assert_eq!(project_dirs, vec![normalized_path(&source)]);

        let visible_paths = paths_from_anywhere(gcx.clone()).await;
        assert_eq!(visible_paths, vec![normalized_path(&source_file)]);

        let candidates =
            correct_to_nearest_filename(gcx.clone(), &"src/lib.rs".to_string(), false, 10).await;
        assert_single_normalized_candidate(candidates, &source_file);
    }
}
