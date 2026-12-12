use std::collections::HashSet;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::fs;
use tracing::{info, warn};
use chrono::Utc;
use serde::{Deserialize, Serialize};

use super::kg_structs::KnowledgeGraph;

const CLEANUP_INTERVAL_SECS: u64 = 7 * 24 * 60 * 60;
const TRAJECTORY_MAX_AGE_DAYS: i64 = 90;
const STALE_DOC_AGE_DAYS: i64 = 180;

pub type KgFileDeleter =
    Arc<dyn Fn(PathBuf) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> + Send + Sync>;
pub type KgGraphBuilder =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = KnowledgeGraph> + Send>> + Send + Sync>;

#[derive(Debug, Serialize, Deserialize, Default)]
struct CleanupState {
    last_run: i64,
}

async fn load_cleanup_state(cache_dir: &PathBuf) -> CleanupState {
    let state_file = cache_dir.join("knowledge_cleanup_state.json");
    match fs::read_to_string(&state_file).await {
        Ok(content) => serde_json::from_str(&content).unwrap_or_default(),
        Err(_) => CleanupState::default(),
    }
}

async fn save_cleanup_state(cache_dir: &PathBuf, state: &CleanupState) {
    let state_file = cache_dir.join("knowledge_cleanup_state.json");
    if let Ok(content) = serde_json::to_string(state) {
        let _ = fs::write(&state_file, content).await;
    }
}

pub async fn knowledge_cleanup_background_task(
    shutdown_flag: Arc<AtomicBool>,
    cache_dir: PathBuf,
    build_graph: KgGraphBuilder,
    delete_file: KgFileDeleter,
) {
    loop {
        let state = load_cleanup_state(&cache_dir).await;
        let now = Utc::now().timestamp();

        if now - state.last_run >= CLEANUP_INTERVAL_SECS as i64 {
            info!("knowledge_cleanup: running weekly cleanup");

            match run_cleanup(&build_graph, &delete_file).await {
                Ok(report) => {
                    info!("knowledge_cleanup: completed - deleted {} inactive docs, {} due for review, {} orphan warnings",
                        report.deleted_inactive,
                        report.review_due,
                        report.orphan_warnings,
                    );
                }
                Err(e) => {
                    warn!("knowledge_cleanup: failed - {}", e);
                }
            }

            let new_state = CleanupState {
                last_run: now,
            };
            save_cleanup_state(&cache_dir, &new_state).await;
        }

        tokio::select! {
            _ = tokio::time::sleep(tokio::time::Duration::from_secs(24 * 60 * 60)) => {}
            _ = async {
                while !shutdown_flag.load(Ordering::SeqCst) {
                    tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
                }
            } => {
                tracing::info!("Knowledge cleanup: shutdown detected, stopping");
                return;
            }
        }
    }
}

#[derive(Debug, Default)]
struct CleanupReport {
    deleted_inactive: usize,
    review_due: usize,
    orphan_warnings: usize,
}

async fn run_cleanup(
    build_graph: &KgGraphBuilder,
    delete_file: &KgFileDeleter,
) -> Result<CleanupReport, String> {
    let kg = build_graph().await;
    let staleness = kg.check_staleness(STALE_DOC_AGE_DAYS, TRAJECTORY_MAX_AGE_DAYS);
    let mut report = CleanupReport::default();

    for path in staleness.inactive_docs {
        match delete_file(path.clone()).await {
            Ok(_) => report.deleted_inactive += 1,
            Err(e) => warn!("Failed to delete inactive doc {}: {}", path.display(), e),
        }
    }

    let review_due: HashSet<_> = staleness
        .stale_by_age
        .into_iter()
        .map(|(path, _)| path)
        .chain(staleness.stale_trajectories)
        .chain(staleness.past_review)
        .collect();
    report.review_due = review_due.len();
    for path in review_due {
        info!("knowledge_cleanup: review due for {}", path.display());
    }

    report.orphan_warnings = staleness.orphan_file_refs.len();
    for (path, missing_files) in &staleness.orphan_file_refs {
        info!(
            "knowledge_cleanup: {} references missing files: {:?}",
            path.display(),
            missing_files
        );
    }

    Ok(report)
}
/// Startup purge of explicitly inactive documents only.
///
/// Intended to run on engine startup so deprecated/archived memories don't linger
/// until the next weekly cleanup pass. Returns the number of memories removed.
pub async fn remove_inactive_memories(
    build_graph: &KgGraphBuilder,
    delete_file: &KgFileDeleter,
) -> Result<usize, String> {
    let kg = build_graph().await;
    let staleness = kg.check_staleness(STALE_DOC_AGE_DAYS, TRAJECTORY_MAX_AGE_DAYS);
    let mut deleted = 0;
    for path in staleness.inactive_docs {
        match delete_file(path.clone()).await {
            Ok(_) => deleted += 1,
            Err(e) => warn!("Failed to delete inactive memory {}: {}", path.display(), e),
        }
    }
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::super::kg_structs::{KnowledgeDoc, KnowledgeFrontmatter, KnowledgeGraph};
    use super::*;

    fn doc(path: &str, status: &str) -> KnowledgeDoc {
        KnowledgeDoc {
            path: PathBuf::from(path),
            frontmatter: KnowledgeFrontmatter {
                id: Some(path.to_string()),
                status: Some(status.to_string()),
                ..Default::default()
            },
            content: String::new(),
            entities: Vec::new(),
        }
    }

    #[tokio::test]
    async fn old_and_overdue_documents_are_flagged_not_deleted() {
        let build_graph: KgGraphBuilder = Arc::new(|| {
            Box::pin(async {
                let mut graph = KnowledgeGraph::new();
                let mut old = doc("old.md", "active");
                old.frontmatter.created = Some("2000-01-01".into());
                let mut trajectory = doc("chat.md", "active");
                trajectory.frontmatter.created = old.frontmatter.created.clone();
                trajectory.frontmatter.kind = Some("trajectory".into());
                let mut due = doc("due.md", "active");
                due.frontmatter.review_after = old.frontmatter.created.clone();
                let mut replaced = doc("replaced.md", "deprecated");
                replaced.frontmatter.superseded_by = Some("old.md".into());
                graph.add_doc(replaced);
                graph.add_doc(old);
                graph.add_doc(trajectory);
                graph.add_doc(due);
                graph
            })
        });
        let delete_file: KgFileDeleter = Arc::new(|path| panic!("unexpected deletion: {path:?}"));
        let report = run_cleanup(&build_graph, &delete_file).await.unwrap();
        assert_eq!(report.review_due, 3);
        assert_eq!(
            remove_inactive_memories(&build_graph, &delete_file)
                .await
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn remove_inactive_memories_deletes_only_non_active() {
        let docs = vec![
            doc("/tmp/active.md", "active"),
            doc("/tmp/deprecated.md", "deprecated"),
            doc("/tmp/archived.md", "archived"),
        ];
        let build_graph: KgGraphBuilder = Arc::new(move || {
            let docs = docs.clone();
            Box::pin(async move {
                let mut graph = KnowledgeGraph::new();
                for d in docs {
                    graph.add_doc(d);
                }
                graph
            })
        });

        let deleted_paths = Arc::new(Mutex::new(Vec::<PathBuf>::new()));
        let delete_file: KgFileDeleter = {
            let deleted_paths = deleted_paths.clone();
            Arc::new(move |path: PathBuf| {
                let deleted_paths = deleted_paths.clone();
                Box::pin(async move {
                    deleted_paths.lock().unwrap().push(path);
                    Ok(())
                })
            })
        };

        let deleted = remove_inactive_memories(&build_graph, &delete_file)
            .await
            .unwrap();

        assert_eq!(deleted, 2);
        let paths = deleted_paths.lock().unwrap();
        assert!(paths.contains(&PathBuf::from("/tmp/deprecated.md")));
        assert!(paths.contains(&PathBuf::from("/tmp/archived.md")));
        assert!(!paths.contains(&PathBuf::from("/tmp/active.md")));
    }
}
