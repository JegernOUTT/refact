//! The task-board watcher: refreshes a task's execution board when its board file changes, a
//! reconcile is requested or a retry falls due. refact-server's work topics start it with the
//! event bus ([`start_board_changes`]); tests drive it directly.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::event_bus_core::keyed;
use crate::event_bus_core::signals::work::{board_events, BoardEvent};
use crate::global_context::GlobalContext;

/// Starts the board watcher of a running engine (refact-server's work topics do, with the bus).
pub fn start_board_changes(gcx: &Arc<GlobalContext>) {
    watch_board_changes(
        gcx,
        board_events().subscribe(),
        true,
        Duration::from_secs(30),
    );
}

#[cfg(any(test, feature = "test-support"))]
tokio::task_local! {
    pub static BOARD_REFRESH_ATTEMPTED: Arc<tokio::sync::Notify>;
    pub static BOARD_RETRY_DISCARDED: Arc<tokio::sync::Notify>;
}

#[cfg(any(test, feature = "test-support"))]
pub fn listen_for_board_changes(
    gcx: &Arc<GlobalContext>,
    events: tokio::sync::broadcast::Receiver<BoardEvent>,
) {
    watch_board_changes(gcx, events, false, Duration::from_secs(30));
}

pub fn watch_board_changes(
    gcx: &Arc<GlobalContext>,
    mut events: tokio::sync::broadcast::Receiver<BoardEvent>,
    mut startup: bool,
    global_interval: Duration,
) {
    let weak = Arc::downgrade(gcx);
    let closed = gcx.client_state.cancellation();
    let mut membership = gcx.client_state.watch_indexing_workspace();
    #[cfg(any(test, feature = "test-support"))]
    let attempted = BOARD_REFRESH_ATTEMPTED.try_with(Clone::clone).ok();
    #[cfg(any(test, feature = "test-support"))]
    let discarded = BOARD_RETRY_DISCARDED.try_with(Clone::clone).ok();
    #[cfg(any(test, feature = "test-support"))]
    let contended = crate::tasks::board_lock::BOARD_LOCK_CONTENDED
        .try_with(Clone::clone)
        .ok();
    let shutdown = gcx.shutdown.clone();
    let listener = async move {
        let mut pending: HashMap<BoardKey, RetryBoard> = HashMap::new();
        let mut ready = ReadyBoards::new();
        let mut known_local = HashSet::new();
        let mut prefer_retry = false;
        let mut global_check = tokio::time::Instant::now() + global_interval;
        loop {
            let Some(gcx) = weak.upgrade() else { return };
            let reconcile = gcx.task_card_states.reconcile_changed.clone();
            drop(gcx);
            let next_check = pending
                .values()
                .map(|retry| retry.due)
                .min()
                .map_or(global_check, |due| due.min(global_check));
            let received = if std::mem::take(&mut startup) {
                Some(Err(tokio::sync::broadcast::error::RecvError::Lagged(0)))
            } else {
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => return,
                    _ = closed.cancelled() => return,
                    changed = membership.changed() => {
                        if changed.is_err() { return; }
                        None
                    }
                    received = events.recv() => Some(received),
                    _ = reconcile.notified() => None,
                    _ = std::future::ready(()), if !ready.is_empty() => None,
                    _ = tokio::time::sleep_until(next_check) => None,
                }
            };
            let Some(gcx) = weak.upgrade() else { return };
            if gcx.shutdown_flag.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
            let roots = crate::files_correction::get_unscoped_project_dirs(gcx.clone())
                .await
                .into_iter()
                .map(crate::files_correction::canonicalize_normalized_path)
                .collect::<Vec<_>>();
            let global = global_tasks_root(&gcx);
            let local = roots
                .iter()
                .map(|root| root.join(".refact/tasks"))
                .collect::<HashSet<_>>();
            let mut scan = local
                .difference(&known_local)
                .cloned()
                .collect::<HashSet<_>>();
            known_local = local;
            let allowed = known_local
                .iter()
                .cloned()
                .chain(std::iter::once(global.clone()))
                .collect::<HashSet<_>>();
            for dir in gcx.task_card_states.take_reconcile_requests() {
                if let Some(root) = dir.parent().filter(|root| allowed.contains(*root)) {
                    if let Some(id) = task_for_board_event(&dir, root) {
                        ready.insert((root.to_path_buf(), id.to_owned()));
                        if let Some(project) = crate::coordination::board_index::project_root(&dir)
                        {
                            gcx.work_boards.mark_for_reload(project, Some(&dir));
                        }
                    }
                }
            }
            let now = tokio::time::Instant::now();
            match received {
                Some(Ok(BoardEvent {
                    path,
                    removed,
                })) => {
                    for tasks in &allowed {
                        if path == *tasks || path == tasks.join("index.json") {
                            scan.insert(tasks.clone());
                        } else if let Some(task) = task_for_board_event(&path, tasks) {
                            ready.insert((tasks.clone(), task.to_owned()));
                        }
                    }
                    for root in &roots {
                        let tasks = root.join(".refact/tasks");
                        if path == tasks && removed {
                            gcx.work_boards.mark_for_reload(root, None);
                        } else if path == tasks || path == tasks.join("index.json") {
                            gcx.work_boards.mark_membership_for_reload(root);
                        } else if let Some(task) = task_for_board_event(&path, &tasks) {
                            gcx.work_boards
                                .mark_for_reload(root, Some(&tasks.join(task)));
                        }
                    }
                }
                Some(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {
                    scan.extend(allowed.iter().cloned());
                    for root in &roots {
                        gcx.work_boards.mark_for_reload(root, None);
                    }
                }
                Some(Err(tokio::sync::broadcast::error::RecvError::Closed)) => return,
                None => {}
            }
            if now >= global_check {
                scan.insert(global);
                global_check = now + global_interval;
            }
            for tasks in scan {
                let ids = tokio::select! {
                    _ = shutdown.cancelled() => return,
                    _ = closed.cancelled() => return,
                    ids = crate::tasks::storage::execution_refresh_candidates(&gcx, &tasks) => ids,
                };
                ready.extend(ids.into_iter().map(|id| (tasks.clone(), id)));
            }
            #[cfg(any(test, feature = "test-support"))]
            let before = pending.len();
            pending.retain(|(root, _), _: &mut RetryBoard| allowed.contains(root));
            #[cfg(any(test, feature = "test-support"))]
            if pending.len() < before {
                if let Some(discarded) = &discarded {
                    discarded.notify_one();
                }
            }
            ready.retain(|(root, _)| allowed.contains(root));
            if let Some(task) = next_board_refresh(&mut ready, &pending, now, &mut prefer_retry) {
                reconcile_execution_board(
                    &gcx,
                    &closed,
                    &shutdown,
                    task,
                    &mut pending,
                    #[cfg(any(test, feature = "test-support"))]
                    attempted.as_deref(),
                )
                .await;
            } else {
                ready.retain(|task| !pending.contains_key(task));
            }
        }
    };
    #[cfg(any(test, feature = "test-support"))]
    if let Some(contended) = contended {
        keyed::spawn(
            gcx,
            crate::tasks::board_lock::BOARD_LOCK_CONTENDED.scope(contended, listener),
        );
        return;
    }
    keyed::spawn(gcx, listener);
}

pub type BoardKey = (PathBuf, String);
pub type ReadyBoards = indexmap::IndexSet<BoardKey>;

pub fn next_board_refresh(
    ready: &mut ReadyBoards,
    pending: &HashMap<BoardKey, RetryBoard>,
    now: tokio::time::Instant,
    prefer_retry: &mut bool,
) -> Option<BoardKey> {
    let fresh = || ready.iter().find(|task| !pending.contains_key(*task));
    let retry = || {
        pending
            .iter()
            .filter(|(_, retry)| retry.due <= now)
            .min_by_key(|(_, retry)| retry.due)
            .map(|(task, _)| task)
    };
    let selected = if *prefer_retry {
        retry().or_else(fresh)
    } else {
        fresh().or_else(retry)
    }?;
    let selected = selected.clone();
    *prefer_retry = !pending.contains_key(&selected);
    ready.shift_remove(&selected);
    Some(selected)
}

pub struct RetryBoard {
    pub due: tokio::time::Instant,
    pub delay: Duration,
    pub warned: tokio::time::Instant,
}

pub fn global_tasks_root(gcx: &GlobalContext) -> PathBuf {
    crate::files_correction::canonicalize_normalized_path(gcx.config_dir.clone()).join("tasks")
}

fn task_for_board_event<'a>(path: &'a std::path::Path, root: &std::path::Path) -> Option<&'a str> {
    let task = if path.file_name().is_some_and(|name| name == "board.yaml") {
        path.parent()?
    } else {
        path
    };
    if task.parent()? != root {
        return None;
    }
    let id = task.file_name()?.to_str()?;
    crate::tasks::storage::validate_task_id(id).ok()?;
    Some(id)
}

async fn reconcile_execution_board(
    gcx: &GlobalContext,
    closed: &tokio_util::sync::CancellationToken,
    shutdown: &tokio_util::sync::CancellationToken,
    task: (PathBuf, String),
    pending: &mut HashMap<(PathBuf, String), RetryBoard>,
    #[cfg(any(test, feature = "test-support"))] attempted: Option<&tokio::sync::Notify>,
) {
    use crate::tasks::storage::{refresh_execution_board, ExecutionRefreshError};
    let result = tokio::select! {
        biased;
        _ = shutdown.cancelled() => return,
        _ = closed.cancelled() => return,
        result = refresh_execution_board(
            gcx, &task.0, &task.1, Some(Duration::from_millis(250)), Some(closed),
        ) => result,
    };
    match result {
        Ok(()) => {
            pending.remove(&task);
        }
        Err(ExecutionRefreshError::Invalid(error)) => {
            tracing::warn!(
                task_id = %task.1, %error, "Task board refresh skipped: the board is invalid"
            );
            pending.remove(&task);
        }
        Err(ExecutionRefreshError::Retry(error)) => {
            let now = tokio::time::Instant::now();
            let previous = pending.get(&task);
            let delay = previous.map_or(Duration::from_millis(500), |retry| {
                (retry.delay * 2).min(Duration::from_secs(10))
            });
            let warned = match previous {
                Some(retry) if now.duration_since(retry.warned) < Duration::from_secs(60) => {
                    retry.warned
                }
                _ => {
                    tracing::warn!(task_id = %task.1, %error, "Task board refresh deferred");
                    now
                }
            };
            pending.insert(
                task,
                RetryBoard {
                    due: now + delay,
                    delay,
                    warned,
                },
            );
        }
    }
    #[cfg(any(test, feature = "test-support"))]
    if let Some(attempted) = attempted {
        attempted.notify_one();
    }
}
