use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};

use crate::app_state::AppState;
use super::catalog::WorkCatalog;
use super::error::WorkError;
use super::scope::WorkCaller;

#[derive(Default)]
struct Publications {
    epoch: u64,
    seq: u64,
    sessions: VecDeque<(u64, String)>,
}

#[derive(Default)]
pub struct SessionPublications {
    publications: Mutex<Publications>,
    source_roots: Mutex<HashMap<String, Option<std::path::PathBuf>>>,
    pub activity: crate::chat::activity_sessions::ActivitySessions,
}

impl SessionPublications {
    pub(crate) fn record_source_root(&self, id: &str, root: Option<std::path::PathBuf>) {
        self.source_roots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.into(), root);
    }

    pub(crate) fn retain_source_roots(&self, keep: impl Fn(&str) -> bool) {
        self.source_roots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|id, _| keep(id));
    }

    pub fn source_root_hint(&self, id: &str) -> Option<Option<std::path::PathBuf>> {
        self.source_roots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
    }

    pub fn publish(&self, id: &str) {
        let mut state = self.publications.lock().unwrap_or_else(|e| e.into_inner());
        state.seq = state.seq.wrapping_add(1);
        let seq = state.seq;
        state.sessions.push_back((seq, id.into()));
        while state.sessions.len() > 4096 {
            state.sessions.pop_front();
        }
        crate::event_bus_core::signals::work::session_changed();
    }
    pub(crate) fn invalidate(&self) {
        let mut state = self.publications.lock().unwrap_or_else(|e| e.into_inner());
        state.epoch = state.epoch.wrapping_add(1);
        crate::event_bus_core::signals::work::session_changed();
    }
}

fn publications() -> &'static Mutex<Publications> {
    static STATE: OnceLock<Mutex<Publications>> = OnceLock::new();
    STATE.get_or_init(Default::default)
}

pub fn invalidate_sources() {
    let mut state = publications().lock().unwrap_or_else(|e| e.into_inner());
    state.epoch = state.epoch.wrapping_add(1);
    notify_source_change();
}

pub(super) fn notify_source_change() {
    crate::event_bus_core::signals::work::WORK_CHANGED.bump();
    crate::event_bus_core::signals::work::ORGANIZATION_CHANGED.bump();
}

pub(crate) fn publish_session(id: &str) {
    let mut state = publications().lock().unwrap_or_else(|e| e.into_inner());
    state.seq = state.seq.wrapping_add(1);
    let seq = state.seq;
    state.sessions.push_back((seq, id.into()));
    while state.sessions.len() > 4096 {
        state.sessions.pop_front();
    }
    crate::event_bus_core::signals::work::session_changed();
}

struct Entry {
    epoch: u64,
    session_epoch: u64,
    global_seq: u64,
    seq: u64,
    sources: (u64, u64, u64, refact_worktrees::service::RegistryRevision),
    board_revision: (u64, u64),
    catalog: Arc<WorkCatalog>,
    bytes: usize,
}

#[derive(Default)]
pub(super) struct CatalogCache(
    tokio::sync::Mutex<HashMap<String, Entry>>,
    Mutex<Option<Visible>>,
);

struct Visible {
    base: Arc<WorkCatalog>,
    disclosure: String,
    privacy: crate::privacy::classification_cache::PrivacyKey,
    catalog: Arc<WorkCatalog>,
}

pub(super) fn visible(
    app: &AppState,
    base: &Arc<WorkCatalog>,
    disclosure: &str,
) -> Option<Arc<WorkCatalog>> {
    let privacy = crate::privacy::classification_cache::privacy_key(&app.gcx).ok()?;
    let slot = app
        .work_views
        .2
         .1
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    slot.as_ref()
        .filter(|saved| {
            Arc::ptr_eq(&saved.base, base)
                && saved.disclosure == disclosure
                && saved.privacy == privacy
        })
        .map(|saved| saved.catalog.clone())
}

pub(super) fn save_visible(
    app: &AppState,
    base: Arc<WorkCatalog>,
    disclosure: String,
    privacy: crate::privacy::classification_cache::PrivacyKey,
    catalog: Arc<WorkCatalog>,
) {
    if !base.board_index_degraded
        && crate::privacy::classification_cache::privacy_key(&app.gcx)
            .ok()
            .as_ref()
            == Some(&privacy)
        && size(&catalog) <= crate::file_activity::settings().max_work_history_bytes
    {
        *app.work_views
            .2
             .1
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Visible {
            base,
            disclosure,
            privacy,
            catalog,
        });
    }
}

fn size(catalog: &WorkCatalog) -> usize {
    let roots = serde_json::to_vec(&(
        catalog.roots.all(),
        &catalog.degraded,
        &catalog.child_agents,
    ))
    .map_or(usize::MAX, |v| v.len());
    catalog.all_rows().iter().fold(roots, |bytes, row| {
        bytes.saturating_add(serde_json::to_vec(row).map_or(usize::MAX, |v| v.len()))
    })
}

pub(super) async fn neutral(
    app: &AppState,
    caller: &WorkCaller,
) -> Result<Arc<WorkCatalog>, WorkError> {
    let key = caller.source_root.to_string_lossy().into_owned();
    let mut entries = app.work_views.2 .0.lock().await;
    let session_epoch = app
        .chat
        .sessions
        .1
        .publications
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .epoch;
    let sources = (
        app.agents.revision(),
        app.work_scheduler.revision(),
        crate::file_activity::observations_revision(),
        refact_worktrees::service::registry_revision(&app.gcx.cache_dir),
    );
    let board_revision = app.work_boards.revision(&caller.source_root);
    let (epoch, global_seq, seq, mut dirty) = {
        let state = publications().lock().unwrap_or_else(|e| e.into_inner());
        let local = app
            .chat
            .sessions
            .1
            .publications
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let entry = entries.get(&key);
        let valid = entry.is_some_and(|entry| {
            entry.epoch == state.epoch
                && entry.session_epoch == session_epoch
                && entry.sources == sources
                && entry.board_revision == board_revision
                && state
                    .sessions
                    .front()
                    .is_none_or(|(first, _)| entry.global_seq.saturating_add(1) >= *first)
                && local
                    .sessions
                    .front()
                    .is_none_or(|(first, _)| entry.seq.saturating_add(1) >= *first)
        });
        if valid && entry.unwrap().seq == local.seq && entry.unwrap().global_seq == state.seq {
            return Ok(entry.unwrap().catalog.clone());
        }
        let dirty = valid.then(|| {
            state
                .sessions
                .iter()
                .filter(|(seq, _)| *seq > entry.unwrap().global_seq)
                .chain(
                    local
                        .sessions
                        .iter()
                        .filter(|(seq, _)| *seq > entry.unwrap().seq),
                )
                .map(|(_, id)| id.clone())
                .collect::<std::collections::HashSet<_>>()
        });
        (state.epoch, state.seq, local.seq, dirty)
    };
    if dirty.as_ref().is_some_and(|dirty| dirty.is_empty()) {
        return Ok(entries[&key].catalog.clone());
    }
    if let Some(ids) = &dirty {
        let sessions = app.chat.sessions.read().await;
        let scope_changed = ids.iter().any(|id| {
            sessions.get(id).is_some_and(|session| {
                session.try_lock().is_ok_and(|session| {
                    super::scope::session_source_root(&session).is_none_or(|root| {
                        super::roots::project_identity(&root) != entries[&key].catalog.project
                    })
                })
            })
        });
        if scope_changed || ids.iter().any(|id| !sessions.contains_key(id)) {
            dirty = None;
        }
    }
    let mut catalog = match dirty {
        Some(ref dirty) => {
            let mut catalog = (*entries[&key].catalog).clone();
            let tickets = app.work_scheduler.snapshot().tickets;
            for id in dirty {
                let session = app.chat.sessions.read().await.get(id).cloned();
                let row = if let Some(session) = session {
                    let session = session.try_lock().map_err(|_| WorkError::unavailable())?;
                    super::scope::session_source_root(&session)
                        .filter(|root| super::roots::project_identity(root) == catalog.project)
                        .map(|_| super::catalog::row_from_session(&session, &catalog.roots, false))
                } else {
                    None
                };
                catalog.refresh_session(app, id, row, &tickets).await?;
            }
            catalog
        }
        None => {
            #[cfg(test)]
            let _ = CATALOG_BUILDS.try_with(|count| count.set(count.get() + 1));
            super::catalog::build_catalog_for_destination(app, Some(&key), true)
                .await
                .map_err(|_| WorkError::unavailable())?
        }
    };
    let board_changed = app.work_boards.revision(&caller.source_root) != board_revision;
    if board_changed {
        catalog.board_index_pending = true;
        if !catalog.board_index_degraded {
            catalog.board_index_degraded = true;
            catalog.degraded.push("board index changed during catalog read".into());
        }
    }
    let bytes = size(&catalog);
    let state = publications().lock().unwrap_or_else(|e| e.into_inner());
    let local = app
        .chat
        .sessions
        .1
        .publications
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if state.epoch != epoch
        || state.seq != global_seq
        || local.seq != seq
        || local.epoch != session_epoch
        || sources
            != (
                app.agents.revision(),
                app.work_scheduler.revision(),
                crate::file_activity::observations_revision(),
                refact_worktrees::service::registry_revision(&app.gcx.cache_dir),
            )
    {
        return Err(WorkError::unavailable());
    }
    let catalog = Arc::new(catalog);
    let settings = crate::file_activity::settings();
    if catalog.degraded.is_empty()
        && bytes <= settings.max_work_history_bytes
        && catalog.len() <= settings.max_work_history_rows
    {
        entries.remove(&key);
        while entries.len() >= settings.max_work_views.max(1)
            || entries
                .values()
                .map(|entry| entry.bytes)
                .sum::<usize>()
                .saturating_add(bytes)
                > settings.max_work_history_bytes
        {
            let Some(oldest) = entries.keys().next().cloned() else {
                break;
            };
            entries.remove(&oldest);
        }
        entries.insert(
            key,
            Entry {
                epoch,
                session_epoch,
                global_seq,
                seq,
                sources,
                board_revision,
                catalog: catalog.clone(),
                bytes,
            },
        );
    }
    Ok(catalog)
}

// Independent trajectory saves and file observations invalidate an in-flight catalog process-wide.
#[cfg(test)]
pub(crate) async fn run_with_isolated_catalog() -> bool {
    use std::time::Duration;
    const CHILD: &str = "REFACT_TEST_ISOLATED_CATALOG";
    let thread = std::thread::current();
    let name = thread.name().expect("named libtest thread");
    assert!(name.contains("::"), "expected a libtest case name: {name}");
    if let Some(expected) = std::env::var_os(CHILD) {
        assert_eq!(expected, name);
        return false;
    }

    let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", name, "--test-threads=1", "--color=never"])
        .env(CHILD, name)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(300), command.output())
        .await
        .unwrap_or_else(|_| panic!("isolated catalog test timed out: {name}"))
        .expect("run isolated catalog test");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success()
            && stdout.contains(name)
            && stdout.contains("test result: ok. 1 passed; 0 failed; 0 ignored;"),
        "isolated catalog test {name} exited with {}:\n{stdout}{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    true
}

#[cfg(test)]
pub(super) async fn has_cached_catalog(app: &AppState, caller: &WorkCaller) -> bool {
    app.work_views.2 .0.lock().await.contains_key(caller.source_root.to_string_lossy().as_ref())
}

#[cfg(test)]
tokio::task_local! {
    pub(super) static CATALOG_BUILDS: std::cell::Cell<usize>;
}
