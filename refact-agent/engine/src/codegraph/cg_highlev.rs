use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::stream::{self, StreamExt};
use tracing::{error, info, warn};

use refact_codegraph::{
    lang_from_path, CodeGraphService, Counts, DatabaseRecovery, QueuedPath, WalCheckpointMode,
};

use super::cg_projection::{progress_bucket, publish_before_store_ready, IndexingProjection, Phase};
use crate::global_context::GlobalContext;

const CODEGRAPH_DB_FILE: &str = "codegraph.sqlite";
const DRAIN_BATCH: usize = 512;
const DRAIN_CONCURRENCY: usize = 8;
const BATCH_TX_SIZE: usize = 64;
const CONNECT_EVERY_BATCHES: u32 = 8;
const CONNECT_EVERY_SECS: u64 = 30;
const WAL_TRUNCATE_MIN_INTERVAL_SECS: u64 = 60;

fn should_report_unprocessed(remaining: usize, reported_unprocessed: &mut usize) -> bool {
    if remaining == 0 || progress_bucket(remaining) == progress_bucket(*reported_unprocessed) {
        return false;
    }
    *reported_unprocessed = remaining;
    true
}

fn should_connect_usages(batches_since: u32, elapsed: Duration) -> bool {
    batches_since >= CONNECT_EVERY_BATCHES || elapsed >= Duration::from_secs(CONNECT_EVERY_SECS)
}

fn should_truncate_wal(last_truncate: Option<Instant>, now: Instant) -> bool {
    last_truncate.map_or(true, |last| {
        now.saturating_duration_since(last) >= Duration::from_secs(WAL_TRUNCATE_MIN_INTERVAL_SECS)
    })
}

fn completion_message(counts: &Counts, parse_failures: usize) -> String {
    let base = format!(
        "codegraph: index complete — {} nodes, {} edges, {} files",
        counts.nodes, counts.edges, counts.files
    );
    if parse_failures == 0 {
        base
    } else {
        format!("{base}, {parse_failures} files failed to parse (symbols may be missing)")
    }
}

const PARSE_FAILURE_SAMPLE: usize = 10;

async fn report_parse_failures(service: &Arc<CodeGraphService>) {
    let count = service.run_parse_failures();
    if count == 0 {
        return;
    }
    match service
        .parse_failures(refact_codegraph::PARSE_FAILURE_REPORT_LIMIT)
        .await
    {
        Ok(failures) => {
            let sample = failures
                .iter()
                .take(PARSE_FAILURE_SAMPLE)
                .map(|failure| format!("{} ({})", failure.path, failure.reason))
                .collect::<Vec<_>>()
                .join(", ");
            warn!("codegraph: {count} files failed to parse during this run; sample: {sample}");
        }
        Err(err) => warn!("codegraph: {count} files failed to parse; listing them failed: {err}"),
    }
}

fn path_is_genuinely_absent(path: &Path) -> bool {
    matches!(std::fs::metadata(path), Err(err) if err.kind() == std::io::ErrorKind::NotFound)
}

async fn remove_missing_path(
    service: Arc<CodeGraphService>,
    store_path: &str,
    err: String,
) -> Result<(), String> {
    service
        .remove_path(store_path)
        .await
        .map_err(|remove_err| format!("codegraph: remove {store_path} failed: {remove_err}"))
        .map(|_| {
            warn!("codegraph: removed missing path after read failure: {store_path}: {err}");
        })
}

fn stale_stored_paths(stored_paths: Vec<String>) -> Vec<String> {
    stored_paths
        .into_iter()
        .filter(|path| path_is_genuinely_absent(Path::new(path)))
        .collect()
}

async fn reconcile_deleted_paths(service: Arc<CodeGraphService>) -> Result<usize, String> {
    let stale_paths = stale_stored_paths(service.all_paths().await?);
    let removed = stale_paths.len();
    for path in stale_paths {
        service.remove_path(&path).await?;
    }
    Ok(removed)
}

async fn prepare_index_entry_or_remove_path(
    gcx: Arc<GlobalContext>,
    service: Arc<CodeGraphService>,
    path: QueuedPath,
) -> Result<Option<(QueuedPath, String, String)>, String> {
    let store_path_buf = PathBuf::from(&path.store_path);
    let read_path_buf = PathBuf::from(&path.read_path);
    if let Err(err) =
        crate::files_in_workspace::check_file_privacy_for_send(gcx.clone(), &store_path_buf).await
    {
        if path_is_genuinely_absent(&store_path_buf) {
            return remove_missing_path(service, &path.store_path, err)
                .await
                .map(|_| None);
        }
        warn!(
            "codegraph: read {} failed for {}, keeping existing index: {err}",
            path.read_path, path.store_path
        );
        return Ok(None);
    }
    match crate::files_in_workspace::get_file_text_from_memory_or_disk(gcx, &read_path_buf).await {
        Ok(text) => {
            let lang = lang_from_path(&path.store_path).to_string();
            Ok(Some((path, text, lang)))
        }
        Err(err) if path_is_genuinely_absent(&store_path_buf) => {
            remove_missing_path(service, &path.store_path, err)
                .await
                .map(|_| None)
        }
        Err(err) => {
            warn!(
                "codegraph: read {} failed for {}, keeping existing index: {err}",
                path.read_path, path.store_path
            );
            Ok(None)
        }
    }
}

fn database_is_gone(err: &str) -> bool {
    err.contains(refact_codegraph::DB_UNAVAILABLE_ERROR)
        || err.contains(refact_codegraph::DB_CORRUPT_ERROR)
        || err.contains(refact_codegraph::store::DB_IN_USE_ERROR)
}

async fn submit_index_entries(
    gcx: &Arc<GlobalContext>,
    service: &Arc<CodeGraphService>,
    entries: Vec<(QueuedPath, String, String)>,
) -> bool {
    let mut all_indexed = true;
    for (chunk_index, chunk) in entries.chunks(BATCH_TX_SIZE).enumerate() {
        let index_entries = chunk
            .iter()
            .map(|(path, text, lang)| (path.store_path.clone(), text.clone(), lang.clone()))
            .collect::<Vec<_>>();
        if let Err(err) = service.index_files_batch(&index_entries).await {
            // Splitting the batch only helps when one file is at fault. A replaced or unavailable
            // database fails every single-file retry too, so re-queue the chunk and give up now.
            if database_is_gone(&err) || service.database_replaced() {
                error!("codegraph: index batch abandoned, database unavailable: {err}");
                *gcx.codegraph_error.lock().unwrap() = err;
                let paths = entries[chunk_index * BATCH_TX_SIZE..]
                    .iter()
                    .map(|(path, _, _)| path.clone())
                    .collect::<Vec<_>>();
                service.enqueue_paths_if_absent(&paths);
                return false;
            }
            error!("codegraph: index batch failed: {err}");
            for (queued_path, text, lang) in chunk {
                let single = vec![(queued_path.store_path.clone(), text.clone(), lang.clone())];
                if let Err(err) = service.index_files_batch(&single).await {
                    let entry = &single[0];
                    let path = &entry.0;
                    let err = format!("codegraph: index {path} failed: {err}");
                    error!("{err}");
                    *gcx.codegraph_error.lock().unwrap() = err;
                    all_indexed = false;
                }
            }
        }
    }
    all_indexed
}

pub(crate) async fn process_index_batch(
    gcx: Arc<GlobalContext>,
    service: Arc<CodeGraphService>,
    batch: Vec<QueuedPath>,
) {
    let batch_len = batch.len();
    let mut results = stream::iter(batch)
        .map(|path| {
            let gcx = gcx.clone();
            let service = service.clone();
            async move { prepare_index_entry_or_remove_path(gcx, service, path).await }
        })
        .buffer_unordered(DRAIN_CONCURRENCY);

    let mut entries = Vec::with_capacity(batch_len);
    let mut all_prepared = true;
    while let Some(result) = results.next().await {
        match result {
            Ok(Some(entry)) => entries.push(entry),
            Ok(None) => {}
            Err(err) => {
                error!("{err}");
                *gcx.codegraph_error.lock().unwrap() = err;
                all_prepared = false;
            }
        }
    }
    let all_indexed = submit_index_entries(&gcx, &service, entries).await;
    if all_prepared && all_indexed {
        gcx.codegraph_error.lock().unwrap().clear();
    }
    service.record_index_completions(batch_len);
}

async fn connect_usages(gcx: &Arc<GlobalContext>, service: &Arc<CodeGraphService>) -> bool {
    if let Err(err) = service.connect_usages().await {
        error!("codegraph: connect_usages failed: {err}");
        *gcx.codegraph_error.lock().unwrap() = err;
        false
    } else {
        *gcx.codegraph_error.lock().unwrap() = String::new();
        true
    }
}

async fn maybe_periodic_connect_usages(
    gcx: &Arc<GlobalContext>,
    service: &Arc<CodeGraphService>,
    batches_since_connect: u32,
    elapsed: Duration,
) -> bool {
    if !should_connect_usages(batches_since_connect, elapsed) {
        return false;
    }
    let dirty_count = match service.dirty_usage_path_count().await {
        Ok(dirty_count) => dirty_count,
        Err(err) => {
            error!("codegraph: dirty usage check failed: {err}");
            return false;
        }
    };
    if dirty_count == 0 && batches_since_connect < CONNECT_EVERY_BATCHES {
        return false;
    }
    connect_usages(gcx, service).await;
    info!("codegraph: periodic connect_usages ({dirty_count} dirty)");
    true
}

pub async fn codegraph_db_path(gcx: Arc<GlobalContext>) -> PathBuf {
    let project_dirs = crate::files_correction::get_project_dirs(gcx.clone()).await;
    if let Some(root) = project_dirs.first() {
        let project_hash = refact_worktrees::service::project_hash_for_path(root);
        gcx.cache_dir
            .join("codegraph")
            .join(project_hash)
            .join(CODEGRAPH_DB_FILE)
    } else {
        gcx.cache_dir.join("codegraph").join(CODEGRAPH_DB_FILE)
    }
}

const STALE_STORE_MAX_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

fn newest_mtime_in_dir(dir: &Path) -> Option<std::time::SystemTime> {
    let entries = std::fs::read_dir(dir).ok()?;
    entries
        .flatten()
        .filter_map(|entry| entry.metadata().ok())
        .filter(|metadata| metadata.is_file())
        .filter_map(|metadata| metadata.modified().ok())
        .max()
}

pub fn sweep_stale_codegraph_stores(
    active_db_path: &Path,
    now: std::time::SystemTime,
) -> Vec<PathBuf> {
    let Some(active_dir) = active_db_path.parent() else {
        return Vec::new();
    };
    let Some(stores_root) = active_dir.parent() else {
        return Vec::new();
    };
    if stores_root.file_name().and_then(|name| name.to_str()) != Some("codegraph") {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(stores_root) else {
        return Vec::new();
    };
    let mut removed = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path == active_dir || !path.is_dir() {
            continue;
        }
        if !path.join(CODEGRAPH_DB_FILE).is_file() {
            continue;
        }
        let stale = newest_mtime_in_dir(&path)
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age > STALE_STORE_MAX_AGE);
        if !stale {
            continue;
        }
        // Another engine holding the shared lease is still writing into this store, and unlinking
        // its files would leave it indexing a deleted inode.
        let db_file = path.join(CODEGRAPH_DB_FILE);
        match refact_codegraph::store::try_acquire_exclusive_lease(&db_file) {
            Ok(Some(lease)) => {
                // The lease stays alive across the removal: dropping it first would let another
                // engine open the store between the probe and the unlink.
                let deleted = std::fs::remove_dir_all(&path).is_ok();
                drop(lease);
                if deleted {
                    removed.push(path);
                }
            }
            Ok(None) => {
                info!("codegraph: stale store {path:?} is in use by another engine, keeping it");
            }
            Err(err) => {
                warn!("codegraph: stale store {path:?} lease probe failed: {err}");
            }
        }
    }
    removed
}

pub async fn codegraph_init(gcx: Arc<GlobalContext>) {
    publish_before_store_ready(&gcx, Phase::Indexing);
    let db_path = codegraph_db_path(gcx.clone()).await;
    let sweep_path = db_path.clone();
    let sweep = tokio::task::spawn_blocking(move || {
        sweep_stale_codegraph_stores(&sweep_path, std::time::SystemTime::now())
    })
    .await;
    match sweep {
        Ok(removed) if !removed.is_empty() => {
            info!(
                "codegraph: removed {} stale store(s): {removed:?}",
                removed.len()
            );
        }
        Ok(_) => {}
        Err(err) => warn!("codegraph: stale store sweep failed: {err}"),
    }
    match CodeGraphService::open(db_path.clone()) {
        Ok(service) => {
            *gcx.codegraph.lock().await = Some(Arc::new(service));
            *gcx.codegraph_error.lock().unwrap() = String::new();
            info!("codegraph: store ready at {db_path:?}");
        }
        Err(err) => {
            error!("codegraph: failed to open store at {db_path:?}: {err}");
            *gcx.codegraph_error.lock().unwrap() = err;
            publish_before_store_ready(&gcx, Phase::Error);
        }
    }
}

/// Another engine bumping the schema deletes and recreates the sqlite files, which would leave
/// this process writing into an unlinked inode forever. Reopen both connections on the file that
/// now exists and replay the workspace into it; the pending queue is kept as-is.
async fn recover_database_if_needed(
    gcx: &Arc<GlobalContext>,
    service: &Arc<CodeGraphService>,
    projection: &mut IndexingProjection,
    workspace: u64,
) {
    match service.recover_database().await {
        DatabaseRecovery::NotNeeded | DatabaseRecovery::Deferred => {}
        DatabaseRecovery::Recovered => {
            info!("codegraph: database was replaced on disk, reopened both connections");
            gcx.codegraph_error.lock().unwrap().clear();
            projection.observe(
                gcx,
                workspace,
                service,
                service.queue_len(),
                Phase::Indexing,
            );
            crate::files_in_workspace::enqueue_all_files_from_workspace_folders(gcx.clone(), false)
                .await;
            match reconcile_deleted_paths(service.clone()).await {
                Ok(removed) if removed > 0 => {
                    info!("codegraph: removed {removed} stale stored files after recovery");
                }
                Ok(_) => {}
                Err(err) => {
                    error!("codegraph: deletion reconciliation after recovery failed: {err}");
                    *gcx.codegraph_error.lock().unwrap() = err;
                }
            }
        }
        DatabaseRecovery::Failed(err) => {
            error!("codegraph: reopen after replacement failed: {err}");
            *gcx.codegraph_error.lock().unwrap() = err;
            projection.observe(gcx, workspace, service, service.queue_len(), Phase::Error);
        }
    }
}

pub async fn codegraph_background_task(gcx: Arc<GlobalContext>) {
    let service = match gcx.codegraph.lock().await.clone() {
        Some(service) => service,
        None => return,
    };

    let store_workspace = gcx
        .client_state
        .indexing_origin()
        .unwrap_or_else(|| gcx.client_state.workspace_generation());
    let queue_len_before_enqueue = service.queue_len();
    crate::files_in_workspace::enqueue_all_files_from_workspace_folders(gcx.clone(), false).await;
    let initial_enqueued = service.queue_len().saturating_sub(queue_len_before_enqueue);
    info!("codegraph: start_background_tasks, enqueued {initial_enqueued} initial files");

    match reconcile_deleted_paths(service.clone()).await {
        Ok(removed) if removed > 0 => info!("codegraph: removed {removed} stale stored files"),
        Ok(_) => {}
        Err(err) => {
            error!("codegraph: startup deletion reconciliation failed: {err}");
            *gcx.codegraph_error.lock().unwrap() = err;
        }
    }

    let mut reported_unprocessed = 0;
    let mut batches_since_connect: u32 = 0;
    let mut last_connect = Instant::now();
    let mut idle_wal_checkpoint_pending = true;
    let mut last_wal_truncate: Option<Instant> = None;
    let mut projection = IndexingProjection::new(store_workspace);
    let mut force_measurement = false;
    loop {
        if gcx.shutdown_flag.load(Ordering::Relaxed) {
            break;
        }

        let workspace = gcx.client_state.workspace_generation();
        recover_database_if_needed(&gcx, &service, &mut projection, workspace).await;
        if !service.is_available() {
            projection.observe(&gcx, workspace, &service, service.queue_len(), Phase::Error);
            // A failed reopen must not turn into a busy loop: wait out the idle cadence and let
            // the next pass retry, keeping the queue intact meanwhile.
            let shutdown_flag = gcx.shutdown_flag.clone();
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(3)) => {}
                _ = gcx.client_state.wait_for_indexing_workspace_change(workspace) => {}
                _ = async move {
                    while !shutdown_flag.load(Ordering::Relaxed) {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                } => break,
            }
            continue;
        }

        let remaining = service.queue_len();
        if should_report_unprocessed(remaining, &mut reported_unprocessed) {
            info!("codegraph: {remaining} unprocessed files in queue");
        }

        if remaining == 0 {
            reported_unprocessed = 0;
            let idle_phase = match service.has_dirty_usage_paths().await {
                Ok(true) => {
                    projection.observe(
                        &gcx,
                        workspace,
                        &service,
                        service.queue_len(),
                        Phase::Indexing,
                    );
                    let linked = connect_usages(&gcx, &service).await;
                    batches_since_connect = 0;
                    last_connect = Instant::now();
                    idle_wal_checkpoint_pending = true;
                    if linked {
                        Phase::Working
                    } else {
                        Phase::Error
                    }
                }
                Ok(false) => {
                    if idle_wal_checkpoint_pending
                        && should_truncate_wal(last_wal_truncate, Instant::now())
                    {
                        service.checkpoint_wal(WalCheckpointMode::Truncate).await;
                        idle_wal_checkpoint_pending = false;
                        last_wal_truncate = Some(Instant::now());
                    }
                    Phase::Working
                }
                Err(err) => {
                    error!("codegraph: dirty usage check failed: {err}");
                    Phase::Error
                }
            };
            let initial_completion = !service.is_initial_index_done();
            if initial_completion {
                service.mark_initial_index_done();
            }
            if initial_completion {
                projection.observe(&gcx, workspace, &service, service.queue_len(), idle_phase);
                report_parse_failures(&service).await;
            }
            if idle_phase == Phase::Working && gcx.client_state.workspace_generation() == workspace
            {
                projection
                    .measure(workspace, &service, force_measurement)
                    .await;
                force_measurement = false;
                if initial_completion {
                    if let Some(stats) = projection.measured_stats() {
                        info!(
                            "{}",
                            completion_message(&stats.counts, service.run_parse_failures())
                        );
                    }
                }
            }
            projection.observe(&gcx, workspace, &service, service.queue_len(), idle_phase);
            let shutdown_flag = gcx.shutdown_flag.clone();
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(3)) => {}
                _ = service.wait_for_index_work() => {}
                _ = gcx.client_state.wait_for_indexing_refresh() => force_measurement = true,
                _ = gcx.client_state.wait_for_indexing_workspace_change(workspace) => {}
                _ = async move {
                    while !shutdown_flag.load(Ordering::Relaxed) {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                } => break,
            }
            continue;
        }

        projection.observe(&gcx, workspace, &service, remaining, Phase::Indexing);
        if gcx.client_state.workspace_generation() != workspace {
            continue;
        }
        let batch = service.drain_batch_entries(DRAIN_BATCH);
        process_index_batch(gcx.clone(), service.clone(), batch).await;
        projection.observe(
            &gcx,
            workspace,
            &service,
            service.queue_len(),
            Phase::Indexing,
        );
        batches_since_connect = batches_since_connect.saturating_add(1);
        idle_wal_checkpoint_pending = true;
        if gcx.shutdown_flag.load(Ordering::Relaxed) {
            break;
        }
        if maybe_periodic_connect_usages(
            &gcx,
            &service,
            batches_since_connect,
            last_connect.elapsed(),
        )
        .await
        {
            batches_since_connect = 0;
            last_connect = Instant::now();
            projection.observe(
                &gcx,
                workspace,
                &service,
                service.queue_len(),
                Phase::Indexing,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::BoxBody;
    use axum::response::{IntoResponse, Sse};
    use serde_json::Value;

    use crate::client_state::refresh::tests::next_axum_sse_frame;

    async fn indexing_fixture() -> (Arc<GlobalContext>, tempfile::TempDir) {
        let dir = crate::test_paths::tempdir();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        set_privacy(&gcx, Vec::new()).await;
        (gcx, dir)
    }

    async fn subscribe_indexing(gcx: Arc<GlobalContext>) -> BoxBody {
        subscribe_indexing_from(gcx, None).await
    }

    /// The client-state hub's snapshot and change feed from `cursor`, in the server-sent-event
    /// framing the frame helpers read.
    async fn subscribe_indexing_from(gcx: Arc<GlobalContext>, cursor: Option<&str>) -> BoxBody {
        let resume = cursor.and_then(crate::client_state::Cursor::parse);
        let stream = gcx.client_state.subscribe(resume).expect("metadata stream");
        Sse::new(stream).into_response().into_body()
    }

    async fn next_indexing(body: &mut BoxBody, event: &str) -> Value {
        let frame = next_axum_sse_frame(body, Duration::from_secs(5)).await;
        assert_eq!(frame.event, event);
        let payload: Value = serde_json::from_str(&frame.data).unwrap();
        if event == "snapshot" {
            payload["sections"]["indexing"].clone()
        } else {
            assert_eq!(payload["section"], "indexing");
            payload["value"].clone()
        }
    }

    async fn record_indexing(
        body: &mut BoxBody,
        frames: &mut Vec<(Option<String>, Value)>,
    ) -> Value {
        let frame = next_axum_sse_frame(body, Duration::from_secs(5)).await;
        assert_eq!(frame.event, "change");
        let payload: Value = serde_json::from_str(&frame.data).unwrap();
        assert_eq!(payload["section"], "indexing");
        let value = payload["value"].clone();
        frames.push((frame.id, payload));
        value
    }

    async fn next_working(body: &mut BoxBody) -> Value {
        loop {
            let frame = next_indexing(body, "change").await;
            assert_eq!(frame["queued"], 0);
            if frame["cross_file_ready"] == true {
                assert_eq!(frame["state"], "working");
                return frame;
            }
            assert!(frame["counts"].is_null());
            assert!(frame["state"] == "indexing" || frame["state"] == "working");
        }
    }

    #[tokio::test]
    async fn indexing_stream_follows_worker_batches_and_keeps_legacy_details() {
        let (gcx, dir) = indexing_fixture().await;
        codegraph_init(gcx.clone()).await;
        let mut events = subscribe_indexing(gcx.clone()).await;
        let initial = next_axum_sse_frame(&mut events, Duration::from_secs(5)).await;
        assert_eq!(initial.event, "snapshot");
        let initial_id = initial.id.unwrap();
        let (initial_epoch, initial_seq) = initial_id.split_once(':').unwrap();
        uuid::Uuid::parse_str(initial_epoch).unwrap();
        let initial_seq: u64 = initial_seq.parse().unwrap();
        let loading: Value = serde_json::from_str(&initial.data).unwrap();
        let loading = &loading["sections"]["indexing"];
        assert_eq!(loading["state"], "indexing");
        assert_eq!(loading["cross_file_ready"], false);
        assert_eq!(loading["counts"], Value::Null);

        let service = gcx.codegraph.lock().await.clone().unwrap();
        assert!(!service.is_initial_index_done());
        let file = dir.path().join("first.rs");
        std::fs::write(&file, "pub fn helper() {}\n").unwrap();
        service.enqueue_files(&[file.to_string_lossy().into_owned()]);
        let worker = tokio::spawn(codegraph_background_task(gcx.clone()));

        let mut live_frames = Vec::new();
        let indexing = record_indexing(&mut events, &mut live_frames).await;
        assert_eq!(indexing["state"], "indexing");
        assert_eq!(indexing["queued"], 1);
        assert_eq!(indexing["cross_file_ready"], false);

        let mut ready = record_indexing(&mut events, &mut live_frames).await;
        if ready["state"] == "indexing" {
            assert_eq!(ready["queued"], 0);
            ready = record_indexing(&mut events, &mut live_frames).await;
        }
        assert_eq!(ready["state"], "working");
        assert_eq!(ready["queued"], 0);
        assert_eq!(ready["cross_file_ready"], false);
        assert_eq!(ready["counts"], Value::Null);
        let measured = record_indexing(&mut events, &mut live_frames).await;
        assert_eq!(measured["state"], "working");
        assert_eq!(measured["counts"]["files"], 1);
        assert_eq!(measured["cross_file_edges"], 0);
        assert_eq!(measured["cross_file_ready"], true);
        assert_eq!(measured["parse_failures"], 0);

        assert_ne!(measured, *loading);
        assert_eq!(service.queue_len(), 0);

        let mut fresh = subscribe_indexing(gcx.clone()).await;
        let snapshot = next_axum_sse_frame(&mut fresh, Duration::from_secs(5)).await;
        assert_eq!(snapshot.event, "snapshot");
        let before_caps = snapshot.id.unwrap();
        let snapshot_value: Value = serde_json::from_str(&snapshot.data).unwrap();
        assert_eq!(snapshot_value["sections"]["indexing"], measured);
        assert_eq!(
            live_frames.last().unwrap().0.as_deref(),
            Some(before_caps.as_str())
        );
        drop(fresh);

        let mut replay = subscribe_indexing_from(gcx.clone(), Some(&initial_id)).await;
        for (offset, (id, payload)) in live_frames.iter().enumerate() {
            assert_eq!(
                id.as_deref(),
                Some(format!("{initial_epoch}:{}", initial_seq + offset as u64 + 1).as_str())
            );
            let replayed = next_axum_sse_frame(&mut replay, Duration::from_secs(5)).await;
            assert_eq!(replayed.event, "change");
            assert_eq!(&replayed.id, id);
            assert_eq!(
                &serde_json::from_str::<Value>(&replayed.data).unwrap(),
                payload
            );
        }
        drop(replay);

        let (before_epoch, before_seq) = before_caps.split_once(':').unwrap();
        let before_seq: u64 = before_seq.parse().unwrap();
        assert_eq!(before_epoch, initial_epoch);
        for caps_version in 0..65 {
            let caps = crate::caps::CodeAssistantCaps {
                caps_version,
                ..Default::default()
            };
            let projection = crate::client_state::CapsMetadata::from_caps(&caps);
            let expected = serde_json::to_value(&projection).unwrap();
            gcx.client_state
                .publish(crate::client_state::SectionUpdate::Caps(projection));
            let frame = next_axum_sse_frame(&mut events, Duration::from_secs(5)).await;
            assert_eq!(frame.event, "change");
            assert_eq!(
                frame.id.as_deref(),
                Some(format!("{initial_epoch}:{}", before_seq + caps_version as u64 + 1).as_str())
            );
            let payload: Value = serde_json::from_str(&frame.data).unwrap();
            assert_eq!(
                payload,
                serde_json::json!({"schema_version": 1, "section": "caps", "value": expected})
            );
        }
        let mut current_body = subscribe_indexing(gcx.clone()).await;
        let current = next_axum_sse_frame(&mut current_body, Duration::from_secs(5)).await;
        drop(current_body);
        assert_eq!(current.event, "snapshot");
        let current_id = current.id.unwrap();
        let (current_epoch, current_seq) = current_id.split_once(':').unwrap();
        let current_seq: u64 = current_seq.parse().unwrap();
        assert_eq!(current_epoch, initial_epoch);
        assert_eq!(current_seq, before_seq + 65);
        assert!(current_seq - initial_seq > 64);
        let current_value: Value = serde_json::from_str(&current.data).unwrap();
        assert_eq!(current_value["sections"]["indexing"], measured);

        let mut expired = subscribe_indexing_from(gcx.clone(), Some(&initial_id)).await;
        let recovered = next_axum_sse_frame(&mut expired, Duration::from_secs(5)).await;
        assert_eq!(recovered.event, "snapshot");
        assert_eq!(recovered.id.as_deref(), Some(current_id.as_str()));
        let recovered_value: Value = serde_json::from_str(&recovered.data).unwrap();
        assert_eq!(recovered_value["sections"]["indexing"], measured);
        drop(expired);

        let second_file = dir.path().join("second.rs");
        std::fs::write(&second_file, "fn run() { helper(); }\n").unwrap();
        service.enqueue_files(&[second_file.to_string_lossy().into_owned()]);
        let indexing = next_indexing(&mut events, "change").await;
        assert_eq!(indexing["state"], "indexing");
        assert_eq!(indexing["queued"], 1);
        assert_eq!(indexing["cross_file_ready"], false);

        let ready = next_working(&mut events).await;
        gcx.shutdown_flag.store(true, Ordering::Relaxed);
        tokio::time::timeout(Duration::from_secs(5), worker)
            .await
            .expect("indexing worker ignored shutdown")
            .unwrap();

        assert_eq!(ready["counts"]["files"], 2);
        let status = crate::codegraph::cg_status::get_codegraph_status(gcx.clone()).await;
        assert_eq!(status.state, "working");
        assert_eq!(status.counts.files, 2);
        assert!(status.cross_file_ready);
        assert!(status.cross_file_edges > 0);
        assert_eq!(ready["cross_file_edges"], status.cross_file_edges);

        let mut warm = subscribe_indexing(gcx).await;
        assert_eq!(next_indexing(&mut warm, "snapshot").await, ready);
    }

    #[tokio::test]
    async fn idle_workspace_reset_seeds_working_without_queueing_any_files() {
        let (gcx, dir) = indexing_fixture().await;
        let service = Arc::new(CodeGraphService::open_in_memory().unwrap());
        *gcx.codegraph.lock().await = Some(service.clone());
        service.mark_initial_index_done();
        let workspace = gcx.client_state.workspace_generation();
        let mut projection = IndexingProjection::new(workspace);
        service.record_index_completions(20);
        projection.measure(workspace, &service, false).await;
        projection.observe(&gcx, workspace, &service, 0, Phase::Working);
        let mut events = subscribe_indexing(gcx.clone()).await;
        let ready = next_indexing(&mut events, "snapshot").await;
        assert_eq!(ready["counts"]["files"], 0);
        assert_eq!(ready["parse_failures"], 0);
        assert!(ready["throughput_files_per_min"].as_f64().unwrap() > 0.0);

        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().join("empty")];
        gcx.client_state_refresh.workspace_changed(&gcx);
        let boundary = next_indexing(&mut events, "snapshot").await;
        assert_eq!(boundary["state"], "working");
        assert_eq!(boundary["queued"], 0);
        assert_eq!(boundary["cross_file_ready"], false);
        assert!(boundary["counts"].is_null());
        assert!(boundary["parse_failures"].is_null());

        let new_workspace = gcx.client_state.workspace_generation();
        // Simulate a last old-generation batch committing after the epoch was reset.
        service
            .index_file("old/malformed.rs", "fn broken( { ; ) } !!!\n", "rust")
            .await
            .unwrap();
        projection.observe(&gcx, workspace, &service, 0, Phase::Error);
        assert_eq!(service.parse_failure_count().await.unwrap(), 1);
        projection.measure(new_workspace, &service, true).await;
        projection.observe(&gcx, new_workspace, &service, 0, Phase::Working);
        let current = next_indexing(&mut subscribe_indexing(gcx).await, "snapshot").await;
        assert_eq!(current, boundary);
        assert_eq!(service.queue_len(), 0);
    }

    #[tokio::test]
    async fn indexing_reports_distinct_persisted_failures_then_clears_after_repair() {
        let (gcx, dir) = indexing_fixture().await;
        let file = dir.path().join("broken.rs");
        let path = file.to_string_lossy().into_owned();
        let malformed = "fn broken( { ; ) } !!!\n";
        std::fs::write(&file, malformed).unwrap();
        let db_path = dir.path().join("persisted.sqlite");
        let persisted = CodeGraphService::open(db_path.clone()).unwrap();
        assert!(persisted
            .index_file(&path, malformed, "rust")
            .await
            .unwrap()
            .parse_failure
            .is_some());
        drop(persisted);
        let service = Arc::new(CodeGraphService::open(db_path).unwrap());
        *gcx.codegraph.lock().await = Some(service.clone());
        let workspace = gcx.client_state.workspace_generation();
        let mut projection = IndexingProjection::new(workspace);
        projection.measure(workspace, &service, false).await;
        service.mark_initial_index_done();
        projection.observe(&gcx, workspace, &service, 0, Phase::Working);
        let mut events = subscribe_indexing(gcx.clone()).await;
        assert_eq!(service.run_parse_failures(), 0);
        let failure = next_indexing(&mut events, "snapshot").await;
        assert_eq!(failure["parse_failures"], 1);
        assert!(failure["parse_failure_note"]
            .as_str()
            .unwrap()
            .contains("symbols may be missing"));
        assert!(failure.get("parse_failure_paths").is_none());
        assert!(!failure.to_string().contains(&path));

        let changed_malformed = format!("{malformed}\n");
        for text in [malformed, changed_malformed.as_str()] {
            assert!(service
                .index_file(&path, text, "rust")
                .await
                .unwrap()
                .parse_failure
                .is_some());
        }
        assert_eq!(service.run_parse_failures(), 2);
        projection.measure(workspace, &service, false).await;
        projection.observe(&gcx, workspace, &service, 0, Phase::Working);
        assert_eq!(
            next_indexing(&mut subscribe_indexing(gcx.clone()).await, "snapshot").await
                ["parse_failures"],
            1
        );

        service
            .index_file(&path, "fn fixed() {}\n", "rust")
            .await
            .unwrap();
        projection.measure(workspace, &service, false).await;
        projection.observe(&gcx, workspace, &service, 0, Phase::Working);
        assert_eq!(service.run_parse_failures(), 2);
        let repaired = next_indexing(&mut events, "change").await;
        assert_eq!(repaired["parse_failures"], 0);
        assert!(repaired["parse_failure_note"].is_null());
    }

    #[tokio::test]
    async fn file_inventory_projects_without_a_graph_and_never_crosses_a_workspace_reset() {
        let (gcx, dir) = indexing_fixture().await;
        let old_root = dir.path().join("previous");
        std::fs::create_dir(&old_root).unwrap();
        let file = old_root.join("old-private-name.rs");
        std::fs::write(&file, "fn before() {}\n").unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![old_root.clone()];
        crate::file_index::start_status_projection(&gcx);
        crate::file_index::build_blocking(&gcx.file_index, &[old_root], &gcx.shutdown_flag);
        let mut events = subscribe_indexing(gcx.clone()).await;
        let mut sample = next_indexing(&mut events, "snapshot").await;
        while sample["file_index"]["state"] != "ready" {
            sample = next_indexing(&mut events, "change").await;
        }
        assert_eq!(sample["state"], "turned_off");
        assert!(sample["counts"].is_null());
        assert_eq!(sample["file_index"]["entries"], 1);
        assert_eq!(sample["file_index"]["complete"], true);
        assert!(!sample.to_string().contains("old-private-name"));

        gcx.file_index.remove(&file);
        let removed = next_indexing(&mut events, "change").await;
        assert_eq!(removed["file_index"]["entries"], 0);

        let new_root = dir.path().join("next");
        std::fs::create_dir(&new_root).unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![new_root.clone()];
        gcx.client_state_refresh.workspace_changed(&gcx);
        let boundary = next_indexing(&mut events, "snapshot").await;
        assert!(boundary["file_index"].is_null());
        gcx.file_index
            .upsert(&file, crate::file_index::facts_for(&file).unwrap());
        assert!(gcx.file_index.status().entries > 0);
        std::fs::remove_file(file).unwrap();
        crate::file_index::build_blocking(&gcx.file_index, &[new_root], &gcx.shutdown_flag);
        let replacement = next_indexing(&mut events, "change").await;
        assert_eq!(replacement["file_index"]["entries"], 0);
        assert_eq!(replacement["file_index"]["complete"], true);
    }

    #[tokio::test]
    async fn indexing_open_failure_is_projected_without_raw_diagnostics() {
        let (gcx, dir) = indexing_fixture().await;
        std::fs::write(gcx.cache_dir.join("codegraph"), "not a directory").unwrap();
        codegraph_init(gcx.clone()).await;
        assert!(gcx.codegraph.lock().await.is_none());
        assert!(!gcx.codegraph_error.lock().unwrap().is_empty());

        let mut events = subscribe_indexing(gcx.clone()).await;
        let snapshot = next_indexing(&mut events, "snapshot").await;
        assert_eq!(snapshot["state"], "error");
        assert_eq!(snapshot["counts"], Value::Null);
        assert_eq!(snapshot["cross_file_ready"], false);
        assert!(snapshot.get("error").is_none());
        assert!(snapshot["parse_failures"].is_null());

        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().join("empty")];
        gcx.client_state_refresh.workspace_changed(&gcx);
        assert_eq!(next_indexing(&mut events, "snapshot").await, snapshot);

        let status = crate::codegraph::cg_status::get_codegraph_status(gcx).await;
        assert_eq!(status.state, "error");
        assert!(!status.error.is_empty());
    }

    async fn set_privacy(gcx: &Arc<GlobalContext>, blocked: Vec<String>) {
        crate::privacy::save_privacy_policy(
            gcx.clone(),
            crate::privacy::PrivacyPolicy {
                blocked,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn reconcile_deleted_paths_preserves_live_jsonl_only_entries() {
        let service = Arc::new(CodeGraphService::open_in_memory().unwrap());
        let temp = tempfile::tempdir().unwrap();
        let kept = temp.path().join("src").join("kept.rs");
        let jsonl_only = temp.path().join("jsonl_only.rs");
        let gone = temp.path().join("src").join("gone.rs");
        std::fs::create_dir_all(kept.parent().unwrap()).unwrap();
        std::fs::write(&kept, "fn kept() {}\n").unwrap();
        std::fs::write(&jsonl_only, "fn jsonl_only() {}\n").unwrap();
        let kept = kept.to_string_lossy().to_string();
        let jsonl_only = jsonl_only.to_string_lossy().to_string();
        let gone = gone.to_string_lossy().to_string();

        service
            .index_file(&kept, "fn kept() {}\n", "rust")
            .await
            .unwrap();
        service
            .index_file(&jsonl_only, "fn jsonl_only() {}\n", "rust")
            .await
            .unwrap();
        service
            .index_file(&gone, "fn gone() {}\n", "rust")
            .await
            .unwrap();

        let removed = reconcile_deleted_paths(service.clone()).await.unwrap();

        assert_eq!(removed, 1);
        let mut paths = service.all_paths().await.unwrap();
        paths.sort();
        assert_eq!(paths, vec![jsonl_only, kept]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn corrupt_database_requeues_all_remaining_entries() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("codegraph.sqlite");
        let service = Arc::new(CodeGraphService::open(db_path.clone()).unwrap());
        let entries = (0..BATCH_TX_SIZE + 3)
            .map(|index| {
                (
                    QueuedPath::new(
                        format!("src/file_{index}.rs"),
                        format!("worktree/src/file_{index}.rs"),
                    ),
                    format!("fn file_{index}() {{}}\n"),
                    "rust".to_string(),
                )
            })
            .collect::<Vec<_>>();
        let conn = rusqlite::Connection::open(db_path).unwrap();
        let schema_version: i64 = conn
            .pragma_query_value(None, "schema_version", |row| row.get(0))
            .unwrap();
        conn.pragma_update(None, "writable_schema", true).unwrap();
        conn.execute(
            "UPDATE sqlite_schema SET rootpage=2147483647 WHERE name='file_hashes'",
            [],
        )
        .unwrap();
        conn.pragma_update(None, "schema_version", schema_version + 1)
            .unwrap();

        assert!(!submit_index_entries(&gcx, &service, entries.clone()).await);
        assert_eq!(service.queue_len(), entries.len());
        assert_eq!(
            service.drain_batch_entries(entries.len()),
            entries
                .iter()
                .map(|(path, _, _)| path.clone())
                .collect::<Vec<_>>()
        );
        assert!(gcx
            .codegraph_error
            .lock()
            .unwrap()
            .contains(refact_codegraph::DB_CORRUPT_ERROR));
    }

    #[tokio::test]
    async fn shutdown_set_during_drained_batch_still_indexes_paths() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        set_privacy(&gcx, Vec::new()).await;
        gcx.shutdown_flag.store(true, Ordering::Relaxed);
        let service = Arc::new(CodeGraphService::open_in_memory().unwrap());
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first.rs");
        let second = temp.path().join("second.rs");
        std::fs::write(&first, "fn first() {}\n").unwrap();
        std::fs::write(&second, "fn second() {}\n").unwrap();
        let first = first.to_string_lossy().to_string();
        let second = second.to_string_lossy().to_string();

        process_index_batch(
            gcx,
            service.clone(),
            vec![
                QueuedPath::new(first.clone(), first.clone()),
                QueuedPath::new(second.clone(), second.clone()),
            ],
        )
        .await;

        let mut paths = service.all_paths().await.unwrap();
        paths.sort();
        assert_eq!(paths, vec![first, second]);
    }

    #[tokio::test]
    async fn read_error_for_existing_path_keeps_existing_index() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let service = Arc::new(CodeGraphService::open_in_memory().unwrap());
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("blocked.rs");
        std::fs::write(&file, "fn newer() {}\n").unwrap();
        let file = file.to_string_lossy().to_string();
        service
            .index_file(&file, "fn indexed() {}\n", "rust")
            .await
            .unwrap();
        set_privacy(&gcx, vec![file.clone()]).await;

        prepare_index_entry_or_remove_path(
            gcx,
            service.clone(),
            QueuedPath::new(file.clone(), file.clone()),
        )
        .await
        .unwrap();

        assert_eq!(service.all_paths().await.unwrap(), vec![file.clone()]);
        assert_eq!(
            service.all_files_with_text().await.unwrap(),
            vec![(file, "fn indexed() {}\n".to_string())]
        );
    }

    #[tokio::test]
    async fn missing_read_path_preserves_live_store_path_index() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        set_privacy(&gcx, Vec::new()).await;
        let service = Arc::new(CodeGraphService::open_in_memory().unwrap());
        let temp = tempfile::tempdir().unwrap();
        let store_path = temp.path().join("source").join("src").join("lib.rs");
        let read_path = temp.path().join("worktree").join("src").join("lib.rs");
        std::fs::create_dir_all(store_path.parent().unwrap()).unwrap();
        std::fs::create_dir_all(read_path.parent().unwrap()).unwrap();
        std::fs::write(&store_path, "fn source_live() {}\n").unwrap();
        let store_path = store_path.to_string_lossy().to_string();
        let read_path = read_path.to_string_lossy().to_string();
        service
            .index_file(&store_path, "fn indexed_old() {}\n", "rust")
            .await
            .unwrap();

        prepare_index_entry_or_remove_path(
            gcx,
            service.clone(),
            QueuedPath::new(store_path.clone(), read_path),
        )
        .await
        .unwrap();

        assert_eq!(service.all_paths().await.unwrap(), vec![store_path.clone()]);
        assert_eq!(
            service.all_files_with_text().await.unwrap(),
            vec![(store_path, "fn indexed_old() {}\n".to_string())]
        );
    }

    #[tokio::test]
    async fn worktree_read_path_indexes_under_store_path_key() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        set_privacy(&gcx, Vec::new()).await;
        let service = Arc::new(CodeGraphService::open_in_memory().unwrap());
        let temp = tempfile::tempdir().unwrap();
        let store_path = temp.path().join("source").join("src").join("lib.rs");
        let read_path = temp.path().join("worktree").join("src").join("lib.rs");
        std::fs::create_dir_all(store_path.parent().unwrap()).unwrap();
        std::fs::create_dir_all(read_path.parent().unwrap()).unwrap();
        std::fs::write(&store_path, "fn source() {}\n").unwrap();
        std::fs::write(&read_path, "fn worktree() {}\n").unwrap();
        let store_path = store_path.to_string_lossy().to_string();
        let read_path = read_path.to_string_lossy().to_string();

        let entry = prepare_index_entry_or_remove_path(
            gcx,
            service.clone(),
            QueuedPath::new(store_path.clone(), read_path),
        )
        .await
        .unwrap()
        .unwrap();
        service
            .index_files_batch(&[(entry.0.store_path, entry.1, entry.2)])
            .await
            .unwrap();

        assert_eq!(
            service.all_files_with_text().await.unwrap(),
            vec![(store_path, "fn worktree() {}\n".to_string())]
        );
    }

    #[tokio::test]
    async fn missing_store_path_removes_existing_index() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        set_privacy(&gcx, Vec::new()).await;
        let service = Arc::new(CodeGraphService::open_in_memory().unwrap());
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("src").join("gone.rs");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "fn gone() {}\n").unwrap();
        let path = path.to_string_lossy().to_string();
        service
            .index_file(&path, "fn indexed() {}\n", "rust")
            .await
            .unwrap();
        std::fs::remove_file(&path).unwrap();

        prepare_index_entry_or_remove_path(
            gcx,
            service.clone(),
            QueuedPath::new(path.clone(), path.clone()),
        )
        .await
        .unwrap();

        assert!(service.all_paths().await.unwrap().is_empty());
        assert!(service.all_files_with_text().await.unwrap().is_empty());
    }

    #[test]
    fn stale_store_sweep_removes_only_old_unopened_stores() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("codegraph");
        let active = root.join("active-hash");
        let old = root.join("old-hash");
        let fresh = root.join("fresh-hash");
        let no_db = root.join("no-db-hash");
        for dir in [&active, &old, &fresh, &no_db] {
            std::fs::create_dir_all(dir).unwrap();
        }
        for dir in [&active, &old, &fresh] {
            std::fs::write(dir.join(CODEGRAPH_DB_FILE), b"db").unwrap();
        }
        std::fs::write(no_db.join("stray.txt"), b"x").unwrap();
        let now = std::time::SystemTime::now();
        let ancient = now - STALE_STORE_MAX_AGE - Duration::from_secs(60 * 60);
        for dir in [&active, &old, &no_db] {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                filetime::set_file_mtime(
                    entry.path(),
                    filetime::FileTime::from_system_time(ancient),
                )
                .unwrap();
            }
        }

        let removed = sweep_stale_codegraph_stores(&active.join(CODEGRAPH_DB_FILE), now);

        assert_eq!(removed, vec![old.clone()]);
        assert!(active.exists());
        assert!(fresh.exists());
        assert!(no_db.exists());
        assert!(!old.exists());
    }

    #[test]
    fn stale_store_sweep_skips_a_directory_whose_lease_is_held() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("codegraph");
        let active = root.join("active-hash");
        let held = root.join("held-hash");
        let unheld = root.join("unheld-hash");
        for dir in [&active, &held, &unheld] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join(CODEGRAPH_DB_FILE), b"db").unwrap();
        }
        let lease =
            refact_codegraph::store::try_acquire_shared_lease(&held.join(CODEGRAPH_DB_FILE))
                .unwrap()
                .expect("the shared lease must be grantable");
        let now = std::time::SystemTime::now();
        let ancient = now - STALE_STORE_MAX_AGE - Duration::from_secs(60 * 60);
        for dir in [&active, &held, &unheld] {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                filetime::set_file_mtime(
                    entry.path(),
                    filetime::FileTime::from_system_time(ancient),
                )
                .unwrap();
            }
        }

        let removed = sweep_stale_codegraph_stores(&active.join(CODEGRAPH_DB_FILE), now);

        assert_eq!(removed, vec![unheld.clone()]);
        assert!(
            held.exists(),
            "a store another engine still holds must never be swept"
        );
        assert!(!unheld.exists());
        drop(lease);
    }
}
