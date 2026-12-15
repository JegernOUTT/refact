//! One bounded read projection for model tools, HTTP and the Work panel.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use refact_work_core::{CoordinationStore, ProjectKey, WorkKey};
use refact_work_core::store::goals::GoalWorkCustody;

use crate::app_state::AppState;
use super::catalog::{build_catalog_for_destination, WorkCatalog};
use super::error::{WorkError, WorkFailureCause};
use super::paging::ViewBinding;
use super::privacy_guard;
use super::scope::{canonical_candidate, resolve_path, WorkCaller};
use super::types::{OverviewScope, WorkOverview, WorkOverviewRequest, WorkRootRef, WorkRow};

static WORK_PROJECTION_PERMITS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

pub(super) async fn projection_blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, WorkError> + Send + 'static,
) -> Result<T, WorkError> {
    use crate::chat::perf_diagnostics::{self, PerfComponent, PerfOutcome};
    let wait = perf_diagnostics::span(PerfComponent::WorkContextCapacityWait, None, None);
    let acquired = WORK_PROJECTION_PERMITS.acquire().await;
    wait.finish(
        if acquired.is_ok() {
            PerfOutcome::Success
        } else {
            PerfOutcome::Failure
        },
        None,
        None,
        None,
        None,
    );
    let permit = acquired.map_err(|_| WorkError::unavailable())?;
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
    .await
    .map_err(|_| WorkError::unavailable())?;
    #[cfg(test)]
    if let Ok(Some((entered, release))) =
        PROJECTION_POST_WORK_GATE.try_with(|gate| gate.borrow_mut().take())
    {
        let _ = entered.send(());
        let _ = release.await;
    }
    result
}

#[cfg(test)]
tokio::task_local! {
    pub(super) static PROJECTION_POST_WORK_GATE: std::cell::RefCell<Option<(
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    )>>;
}

fn check_disclosure(
    app: &AppState,
    caller: &WorkCaller,
    disclosure: &str,
) -> Result<(), WorkError> {
    if let Some(model) = &caller.model {
        if privacy_guard::policy_key(&app.gcx, model)? != disclosure {
            return Err(WorkError::policy_unavailable());
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum InspectSelector {
    Work {
        work_id: String,
    },
    Files {
        paths: Vec<String>,
    },
    Worktree {
        worktree_id: String,
    },
    ProjectWorktrees {},
    /// Read-only view of who is waiting on whom, restricted to the runs this
    /// caller may already see.
    WaitGraph {},
    /// Work that may collide with these paths, symbols, or behaviour and configuration terms,
    /// with why each matched. A match is evidence to investigate, never authority to cancel
    /// the other work.
    Collisions {
        #[serde(default)]
        paths: Vec<String>,
        #[serde(default)]
        symbols: Vec<String>,
        #[serde(default)]
        terms: Vec<String>,
    },
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InspectRequest {
    pub selector: InspectSelector,
    pub cursor: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Debug, Serialize)]
pub struct Inspection {
    pub selector: InspectSelector,
    pub row: Option<WorkRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub goal_work: Option<GoalWorkCustody>,
    /// Visible rows that touch the same repository-relative path from a
    /// separate checkout of this project. That is an integration conflict
    /// candidate, not a physical file conflict, and never a lock.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub integration_overlaps: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_graph: Option<super::deadlock::WaitGraphView>,
    /// Persisted last reader and last writer of each selected file, after
    /// destination-model filtering. Absent means nothing was recorded, not
    /// that the file is free.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub file_provenance: Vec<super::file_provenance::ProvenanceEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub collisions: Vec<CollisionMatch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collision_coverage: Option<CollisionCoverage>,
    #[serde(flatten)]
    pub page: WorkOverview,
}

/// One reason another piece of work may collide with the selection.
#[derive(Debug, Clone, Serialize)]
pub struct CollisionMatch {
    pub work: String,
    /// `live_work`, `goal_work` or `mail`.
    pub source: &'static str,
    /// `path`, `symbol` or `term`.
    pub kind: &'static str,
    pub matched: String,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

/// How completely each source was searched: `complete`, `partial`, `unavailable` or
/// `not_requested`. `withheld` counts matches hidden by the caller's privacy rules.
#[derive(Debug, Clone, Default, Serialize)]
pub struct CollisionCoverage {
    pub live_work: &'static str,
    pub symbols: &'static str,
    pub goal_work: &'static str,
    pub mail: &'static str,
    pub withheld: usize,
}

pub fn now_ms() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}

fn digest(value: &impl Serialize) -> Result<String, WorkError> {
    serde_json::to_string(value)
        .map(|v| crate::file_activity::digest_of(&v))
        .map_err(|_| WorkError::unavailable())
}

fn encoding_failure(cause: serde_json::Error) -> WorkError {
    let error = WorkError::projection_failure(WorkFailureCause::SnapshotEncodingUnavailable);
    tracing::debug!(request_id = %error.request_id, internal_cause = %cause, "work encoding failure");
    error
}

pub async fn visible_projection(
    app: &AppState,
    caller: &WorkCaller,
) -> Result<(Arc<WorkCatalog>, String), WorkError> {
    projection(app, caller, false).await
}

pub(super) async fn context_projection(
    app: &AppState,
    caller: &WorkCaller,
) -> Result<(Arc<WorkCatalog>, String), WorkError> {
    projection(app, caller, true).await
}

async fn projection(
    app: &AppState,
    caller: &WorkCaller,
    shared: bool,
) -> Result<(Arc<WorkCatalog>, String), WorkError> {
    #[cfg(test)]
    let _ = PROJECTION_BUILDS.try_with(|count| count.set(count.get() + 1));
    let before = match &caller.model {
        Some(model) => privacy_guard::policy_key(&app.gcx, model)?,
        None => "operator".into(),
    };
    let source = caller
        .source_root
        .to_str()
        .ok_or_else(WorkError::scope_denied)?;
    let base = if shared {
        Some(super::catalog_cache::neutral(app, caller).await?)
    } else {
        None
    };
    let privacy = if shared {
        Some(
            crate::privacy::classification_cache::privacy_key(&app.gcx)
                .map_err(|_| WorkError::policy_unavailable())?,
        )
    } else {
        None
    };
    if let Some(base) = &base {
        if let Some(visible) = super::catalog_cache::visible(app, base, &before) {
            check_disclosure(app, caller, &before)?;
            return Ok((visible, before));
        }
    }
    let mut catalog = if let Some(base) = &base {
        (**base).clone()
    } else {
        build_catalog_for_destination(app, Some(source), caller.model.is_some())
            .await
            .map_err(|_| {
                if caller.model.is_some() {
                    WorkError::unavailable()
                } else {
                    WorkError::projection_failure(WorkFailureCause::ScopedSourceUnavailable)
                }
            })?
    };
    let app_owned = app.clone();
    let caller_owned = caller.clone();
    let expected_disclosure = before.clone();
    let catalog = projection_blocking(move || {
        if let Some(model) = &caller_owned.model {
            if catalog
                .degraded
                .iter()
                .any(|reason| reason == "historical index unavailable")
            {
                return Err(WorkError::unavailable());
            }
            privacy_guard::with_clearance(&app_owned.gcx, model, |clearance| {
                catalog.retain_visible(clearance.clear_rows(catalog.all_rows())?);
                let roots = clearance.clear_roots(catalog.roots.all())?;
                catalog.roots.by_id = roots.into_iter().map(|r| (r.id.clone(), r)).collect();
                catalog.degraded.clear();
                if catalog.board_index_pending {
                    catalog.degraded.push("inventory incomplete".into());
                }
                Ok(())
            })?;
            check_disclosure(&app_owned, &caller_owned, &expected_disclosure)?;
        }
        Ok(Arc::new(catalog))
    })
    .await?;
    check_disclosure(app, caller, &before)?;
    if let (Some(base), Some(privacy)) = (base, privacy) {
        if crate::privacy::classification_cache::privacy_key(&app.gcx)
            .map_err(|_| WorkError::policy_unavailable())?
            != privacy
        {
            return Err(WorkError::policy_unavailable());
        }
        super::catalog_cache::save_visible(app, base, before.clone(), privacy, catalog.clone());
    }
    Ok((catalog, before))
}

#[cfg(test)]
tokio::task_local! {
    pub(super) static PROJECTION_BUILDS: std::cell::Cell<usize>;
}

fn row_path(row: &WorkRow, raw: &str) -> Option<PathBuf> {
    let path = Path::new(raw);
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        Path::new(row.root.path.as_deref()?).join(path)
    };
    canonical_candidate(&path).ok()
}

fn path_matches(row: &WorkRow, selected: &[PathBuf]) -> bool {
    row.declared_files
        .iter()
        .chain(row.observed_files.iter())
        .chain(row.metadata.observed_reads.iter())
        .filter_map(|path| row_path(row, path))
        .any(|path| {
            selected
                .iter()
                .any(|selected| path == *selected || path.starts_with(selected))
        })
}

/// Repository-relative form of one row path: relative declarations are taken
/// as-is, absolute observations are stripped of the row's own checkout root.
fn row_relative_path(row: &WorkRow, raw: &str) -> Option<PathBuf> {
    let path = Path::new(raw);
    if path
        .components()
        .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return None;
    }
    if !path.is_absolute() {
        return Some(path.to_path_buf());
    }
    let root = canonical_candidate(Path::new(row.root.path.as_deref()?)).ok()?;
    canonical_candidate(path)
        .ok()?
        .strip_prefix(&root)
        .ok()
        .map(Path::to_path_buf)
}

/// Same repository-relative path from a different checkout of the project.
fn logical_path_matches(row: &WorkRow, caller: &WorkCaller, selected_relative: &[PathBuf]) -> bool {
    let Some(root) = row.root.path.as_deref() else {
        return false;
    };
    let same_checkout = canonical_candidate(Path::new(root))
        .ok()
        .zip(canonical_candidate(&caller.checkout_root).ok())
        .is_some_and(|(row_root, caller_root)| row_root == caller_root);
    if same_checkout {
        return false;
    }
    row.declared_files
        .iter()
        .chain(row.observed_files.iter())
        .chain(row.metadata.observed_reads.iter())
        .filter_map(|path| row_relative_path(row, path))
        .any(|path| {
            selected_relative
                .iter()
                .any(|selected| path == *selected || path.starts_with(selected))
        })
}

fn caller_relative_paths(caller: &WorkCaller, selected: &[PathBuf]) -> Vec<PathBuf> {
    let roots: Vec<PathBuf> = [&caller.checkout_root, &caller.source_root]
        .into_iter()
        .filter_map(|root| canonical_candidate(root).ok())
        .collect();
    selected
        .iter()
        .filter_map(|path| {
            roots
                .iter()
                .find_map(|root| path.strip_prefix(root).ok().map(Path::to_path_buf))
        })
        .collect()
}

#[derive(Clone, Debug, Default, Serialize)]
pub(super) struct WorkSnapshot {
    pub rows: Vec<WorkRow>,
    pub roots: Vec<WorkRootRef>,
    pub detail: Option<WorkRow>,
    pub degraded: Vec<String>,
    pub advisory: BTreeSet<String>,
    pub file_provenance: Vec<super::file_provenance::ProvenanceEntry>,
    pub wait_graph: Option<super::deadlock::WaitGraphView>,
    pub selected_paths: Vec<PathBuf>,
    pub guard_rows: Vec<WorkRow>,
}

impl WorkSnapshot {
    pub fn total(&self) -> usize {
        if self.rows.is_empty() {
            self.roots.len()
        } else {
            self.rows.len()
        }
    }

    pub fn units(&self) -> usize {
        self.rows
            .len()
            .saturating_add(self.roots.len())
            .saturating_add(usize::from(self.detail.is_some()))
            .saturating_add(self.advisory.len())
            .saturating_add(self.selected_paths.len())
            .saturating_add(self.file_provenance.len())
            .saturating_add(self.guard_rows.len())
            .saturating_add(
                self.wait_graph
                    .as_ref()
                    .map_or(0, |g| g.nodes.len().saturating_add(g.edges.len())),
            )
    }

    pub fn signature(&self, binding: &ViewBinding) -> Result<(String, usize), WorkError> {
        use sha2::{Digest, Sha256};
        struct Counter {
            bytes: usize,
            hash: Sha256,
        }
        impl std::io::Write for Counter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.bytes = self
                    .bytes
                    .checked_add(bytes.len())
                    .ok_or_else(|| std::io::Error::other("snapshot size overflow"))?;
                self.hash.update(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut output = Counter {
            bytes: 0,
            hash: Sha256::new(),
        };
        serde_json::to_writer(&mut output, &(binding, self)).map_err(encoding_failure)?;
        for row in self
            .rows
            .iter()
            .chain(self.detail.iter())
            .chain(self.guard_rows.iter())
        {
            serde_json::to_writer(
                &mut output,
                &(row.provenance_complete, row.metadata.source_revision),
            )
            .map_err(encoding_failure)?;
        }
        Ok((hex::encode(output.hash.finalize()), output.bytes))
    }

    pub fn slice(&self, offset: usize, end: usize) -> Self {
        let rows = self
            .rows
            .iter()
            .skip(offset)
            .take(end - offset)
            .cloned()
            .collect::<Vec<_>>();
        let used: HashSet<_> = rows.iter().map(|r| &r.root.id).collect();
        let roots = if self.rows.is_empty() {
            self.roots
                .iter()
                .skip(offset)
                .take(end - offset)
                .cloned()
                .collect()
        } else {
            self.roots
                .iter()
                .filter(|r| used.contains(&r.id))
                .cloned()
                .collect()
        };
        Self {
            advisory: self
                .advisory
                .iter()
                .filter(|key| rows.iter().any(|r| r.key.to_string() == **key))
                .cloned()
                .collect(),
            rows,
            roots,
            detail: self.detail.clone(),
            degraded: self.degraded.clone(),
            file_provenance: self.file_provenance.clone(),
            wait_graph: self.wait_graph.clone(),
            selected_paths: self.selected_paths.clone(),
            guard_rows: self.guard_rows.clone(),
        }
    }
}

fn row_scope(row: &WorkRow) -> Result<String, WorkError> {
    digest(&(
        &row.key,
        row.kind,
        &row.chat_id,
        &row.parent_chat_id,
        &row.root_chat_id,
        &row.metadata.run,
        &row.metadata.task_id,
        &row.metadata.card_id,
        &row.root.id,
        &row.root.project,
        &row.root.path,
        &row.root.source_path,
    ))
}

fn revalidate_snapshot(
    app: &AppState,
    caller: &WorkCaller,
    disclosure: &str,
    catalog: &WorkCatalog,
    provenance: &[super::file_provenance::ProvenanceEntry],
    snapshot: &WorkSnapshot,
) -> Result<(), WorkError> {
    for row in snapshot
        .rows
        .iter()
        .chain(snapshot.detail.iter())
        .chain(snapshot.guard_rows.iter())
    {
        let current = catalog
            .get(&row.key.to_string())
            .ok_or_else(WorkError::cursor_expired)?;
        if row_scope(row)? != row_scope(current)?
            || current.metadata.source_revision < row.metadata.source_revision
        {
            return Err(WorkError::cursor_expired());
        }
    }
    for root in &snapshot.roots {
        let current = catalog
            .roots
            .by_id
            .get(&root.id)
            .ok_or_else(WorkError::cursor_expired)?;
        if root.project != current.project
            || root.path != current.path
            || root.source_path != current.source_path
        {
            return Err(WorkError::cursor_expired());
        }
    }
    if !snapshot
        .file_provenance
        .iter()
        .all(|entry| provenance.contains(entry))
    {
        return Err(WorkError::cursor_expired());
    }
    for path in &snapshot.selected_paths {
        if resolve_path(path.to_str().ok_or_else(WorkError::scope_denied)?, caller)? != *path {
            return Err(WorkError::scope_denied());
        }
    }
    if let Some(model) = &caller.model {
        if privacy_guard::policy_key(&app.gcx, model)? != disclosure {
            return Err(WorkError::policy_unavailable());
        }
        let audit = snapshot
            .rows
            .iter()
            .chain(snapshot.detail.iter())
            .chain(snapshot.guard_rows.iter())
            .cloned()
            .collect::<Vec<_>>();
        let expected = audit.len();
        privacy_guard::with_clearance(&app.gcx, model, |clearance| {
            if clearance.clear_rows(audit)?.len() != expected
                || clearance.clear_roots(snapshot.roots.clone())?.len() != snapshot.roots.len()
            {
                return Err(WorkError::cursor_expired());
            }
            Ok(())
        })?;
        if super::file_provenance::clear_for_model(
            &app.gcx,
            Some(model),
            snapshot.file_provenance.clone(),
        )?
        .len()
            != snapshot.file_provenance.len()
        {
            return Err(WorkError::cursor_expired());
        }
        if !privacy_guard::check_model_paths(&app.gcx, model, &snapshot.selected_paths)? {
            return Err(WorkError::not_visible());
        }
        if privacy_guard::policy_key(&app.gcx, model)? != disclosure {
            return Err(WorkError::policy_unavailable());
        }
    }
    Ok(())
}

fn prepare_snapshot(
    caller: &WorkCaller,
    disclosure: &str,
    filter: String,
    snapshot: &mut WorkSnapshot,
) -> ViewBinding {
    snapshot
        .rows
        .sort_by_key(|row| (std::cmp::Reverse(row.updated_at_ms), row.key.to_string()));
    snapshot.roots.sort_by(|a, b| a.id.cmp(&b.id));
    ViewBinding {
        project: super::roots::project_identity(&caller.source_root),
        principal: caller.principal.clone(),
        disclosure: disclosure.to_owned(),
        filter,
    }
}

fn page(
    app: &AppState,
    caller: &WorkCaller,
    disclosure: String,
    request: &WorkOverviewRequest,
    mut snapshot: WorkSnapshot,
    filter: String,
    catalog: &WorkCatalog,
) -> Result<(WorkOverview, WorkSnapshot), WorkError> {
    let settings = crate::file_activity::settings();
    let binding = prepare_snapshot(caller, &disclosure, filter, &mut snapshot);
    let provenance = snapshot.file_provenance.clone();
    let frozen = app.work_views.frozen_page_select(
        binding,
        snapshot,
        request.rows.unwrap_or(settings.overview_default_rows),
        request.cursor.as_deref(),
        &settings,
        now_ms(),
        |saved| revalidate_snapshot(app, caller, &disclosure, catalog, &provenance, saved),
        |_, _, end| Ok(end),
    )?;
    check_disclosure(app, caller, &disclosure)?;
    let window = frozen.window;
    let snapshot = frozen.snapshot;
    let page_unit = if snapshot.rows.is_empty() && !snapshot.roots.is_empty() {
        "worktrees"
    } else {
        "work"
    };
    if caller.model.is_some() {
        if privacy_guard::policy_key(
            &app.gcx,
            caller
                .model
                .as_ref()
                .ok_or_else(WorkError::policy_unavailable)?,
        )? != disclosure
        {
            return Err(WorkError::policy_unavailable());
        }
    }
    Ok((
        WorkOverview {
            snapshot_id: window.snapshot_id,
            seq: window.seq,
            project: super::roots::project_identity(&caller.source_root),
            coverage: "partial".into(),
            page_unit: page_unit.into(),
            scope: request.scope,
            root: request.root.clone(),
            generated_at_ms: now_ms(),
            snapshot_observed_at_ms: frozen.observed_at,
            snapshot_stale: frozen.stale,
            rows: snapshot.rows.clone(),
            total: frozen.total,
            returned: window.end - window.offset,
            truncated: window.next_cursor.is_some(),
            next_cursor: window.next_cursor,
            roots: snapshot.roots.clone(),
            withheld_rows: 0,
            degraded: snapshot.degraded.clone(),
        },
        snapshot,
    ))
}

pub async fn overview(
    app: &AppState,
    caller: &WorkCaller,
    mut request: WorkOverviewRequest,
) -> Result<WorkOverview, WorkError> {
    let selected = overview_selection(caller, &mut request)?;
    let (catalog, disclosure) = visible_projection(app, caller).await?;
    overview_offloaded(app, caller, request, selected, catalog, disclosure).await
}

fn overview_selection(
    caller: &WorkCaller,
    request: &mut WorkOverviewRequest,
) -> Result<Option<PathBuf>, WorkError> {
    if request.scope == OverviewScope::Root {
        request.root =
            Some(caller.root_chat_id.clone().ok_or_else(|| {
                WorkError::invalid("root scope requires an existing caller chat")
            })?);
    } else if request.root.is_some() {
        return Err(WorkError::invalid("root is not a project-scope filter"));
    }
    request
        .path
        .as_ref()
        .map(|path| resolve_path(path, caller))
        .transpose()
}

pub(super) async fn inventory_cursor_from_projection(
    app: &AppState,
    caller: &WorkCaller,
    catalog: Arc<WorkCatalog>,
    disclosure: &str,
    privacy: &crate::privacy::classification_cache::PrivacyKey,
) -> Result<String, WorkError> {
    let check = || {
        check_disclosure(app, caller, disclosure)?;
        if crate::privacy::classification_cache::privacy_key(&app.gcx)
            .map_err(|_| WorkError::policy_unavailable())?
            != *privacy
        {
            return Err(WorkError::policy_unavailable());
        }
        Ok(())
    };
    check()?;
    let app_owned = app.clone();
    let caller_owned = caller.clone();
    let disclosure_owned = disclosure.to_owned();
    let privacy_owned = privacy.clone();
    let cursor = projection_blocking(move || {
        let mut request = WorkOverviewRequest::default();
        let selected = overview_selection(&caller_owned, &mut request)?;
        let (mut snapshot, filter) =
            overview_snapshot(&caller_owned, &request, selected, &catalog)?;
        check_disclosure(&app_owned, &caller_owned, &disclosure_owned)?;
        if crate::privacy::classification_cache::privacy_key(&app_owned.gcx)
            .map_err(|_| WorkError::policy_unavailable())?
            != privacy_owned
        {
            return Err(WorkError::policy_unavailable());
        }
        let binding = prepare_snapshot(&caller_owned, &disclosure_owned, filter, &mut snapshot);
        app_owned.work_views.fresh_cursor(
            binding,
            snapshot,
            &crate::file_activity::settings(),
            now_ms(),
        )
    })
    .await?;
    check()?;
    Ok(cursor)
}

async fn overview_offloaded(
    app: &AppState,
    caller: &WorkCaller,
    request: WorkOverviewRequest,
    selected: Option<PathBuf>,
    catalog: Arc<WorkCatalog>,
    disclosure: String,
) -> Result<WorkOverview, WorkError> {
    let app_owned = app.clone();
    let caller_owned = caller.clone();
    let expected_disclosure = disclosure.clone();
    let result = projection_blocking(move || {
        overview_selected(
            &app_owned,
            &caller_owned,
            request,
            selected,
            &catalog,
            &disclosure,
        )
    })
    .await?;
    check_disclosure(app, caller, &expected_disclosure)?;
    Ok(result)
}

fn overview_selected(
    app: &AppState,
    caller: &WorkCaller,
    request: WorkOverviewRequest,
    selected: Option<PathBuf>,
    catalog: &WorkCatalog,
    disclosure: &str,
) -> Result<WorkOverview, WorkError> {
    if let (Some(model), Some(path)) = (&caller.model, selected.as_deref()) {
        if !privacy_guard::check_model_paths(&app.gcx, model, [path])? {
            return Err(WorkError::not_visible());
        }
    }
    let (snapshot, filter) = overview_snapshot(caller, &request, selected, catalog)?;
    page(
        app,
        caller,
        disclosure.to_owned(),
        &request,
        snapshot,
        filter,
        catalog,
    )
    .map(|(page, _)| page)
}

fn overview_snapshot(
    caller: &WorkCaller,
    request: &WorkOverviewRequest,
    selected: Option<PathBuf>,
    catalog: &WorkCatalog,
) -> Result<(WorkSnapshot, String), WorkError> {
    let settings = crate::file_activity::settings();
    let recent = now_ms().saturating_sub(settings.recent_window_secs.saturating_mul(1000));
    let rows: Vec<_> = catalog
        .all_rows()
        .into_iter()
        .filter(|row| {
            request.root.as_ref().is_none_or(|root| {
                row.root_chat_id.as_ref() == Some(root) || row.chat_id.as_ref() == Some(root)
            })
        })
        .filter(|row| match request.states.as_ref() {
            Some(states) => states.contains(&row.state),
            None => !row.state.is_terminal() || row.updated_at_ms >= recent,
        })
        .filter(|row| {
            selected
                .as_ref()
                .is_none_or(|path| path_matches(row, std::slice::from_ref(path)))
        })
        .collect();
    let used: HashSet<_> = rows.iter().map(|r| &r.root.id).collect();
    let roots = catalog
        .roots
        .by_id
        .values()
        .filter(|r| used.contains(&r.id))
        .cloned()
        .collect();
    let mut filter = request.clone();
    filter.cursor = None;
    Ok((
        WorkSnapshot {
            rows,
            roots,
            selected_paths: selected.into_iter().collect(),
            degraded: catalog.degraded.clone(),
            ..Default::default()
        },
        digest(&(&filter, &request.root, &caller.checkout_root))?,
    ))
}

async fn inspect_goal_work(
    app: &AppState,
    caller: &WorkCaller,
    request: InspectRequest,
    key: WorkKey,
) -> Result<Inspection, WorkError> {
    if request.cursor.is_some() {
        return Err(WorkError::invalid_cursor());
    }
    let disclosure = caller
        .model
        .as_ref()
        .map(|model| privacy_guard::policy_key(&app.gcx, model))
        .transpose()?;
    let root = tokio::fs::canonicalize(&caller.source_root)
        .await
        .map_err(|_| WorkError::scope_denied())?;
    let settings = crate::runtime_settings::coordination_for_project(&root)
        .await
        .map_err(|_| WorkError::projection_failure(WorkFailureCause::SettingsUnavailable))?;
    let path =
        crate::chat::goal_retention::store_path(&root).map_err(|_| WorkError::unavailable())?;
    if let Some(model) = &caller.model {
        if !privacy_guard::check_model_paths(&app.gcx, model, [&path])? {
            return Err(WorkError::not_visible());
        }
    }
    match tokio::fs::symlink_metadata(&path).await {
        Ok(meta) if meta.is_file() => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(WorkError::not_visible())
        }
        _ => return Err(WorkError::unavailable()),
    }
    let project = ProjectKey::new(super::roots::project_identity(&root));
    let goal =
        CoordinationStore::read_goal_custody(&path, &project, &key, settings.store_busy_timeout_ms)
            .await
            .map_err(|_| WorkError::unavailable())?
            .ok_or_else(WorkError::not_visible)?;
    if let Some(disclosure) = disclosure {
        check_disclosure(app, caller, &disclosure)?;
    }
    let now = now_ms();
    Ok(Inspection {
        selector: request.selector,
        row: None,
        goal_work: Some(goal),
        integration_overlaps: Vec::new(),
        wait_graph: None,
        file_provenance: Vec::new(),
        collisions: Vec::new(),
        collision_coverage: None,
        page: WorkOverview {
            snapshot_id: uuid::Uuid::new_v4().to_string(),
            seq: 0,
            project: project.0,
            coverage: "exact_key".into(),
            page_unit: "work".into(),
            scope: OverviewScope::Project,
            root: None,
            generated_at_ms: now,
            snapshot_observed_at_ms: now,
            snapshot_stale: false,
            rows: Vec::new(),
            total: 0,
            returned: 0,
            truncated: false,
            next_cursor: None,
            roots: Vec::new(),
            withheld_rows: 0,
            degraded: Vec::new(),
        },
    })
}

const MAX_COLLISION_QUERIES: usize = 50;
const MAX_GOAL_WORK_SCANNED: usize = 500;

fn mentions(haystack: &str, term: &str) -> bool {
    haystack.to_lowercase().contains(&term.to_lowercase())
}

async fn inspect_collisions(
    app: &AppState,
    caller: &WorkCaller,
    request: InspectRequest,
) -> Result<Inspection, WorkError> {
    let InspectSelector::Collisions {
        paths,
        symbols,
        terms,
    } = &request.selector
    else {
        return Err(WorkError::invalid("expected a collisions selector"));
    };
    if request.cursor.is_some() {
        return Err(WorkError::invalid_cursor());
    }
    let queries = paths.len() + symbols.len() + terms.len();
    if queries == 0 || queries > MAX_COLLISION_QUERIES {
        return Err(WorkError::invalid("give 1 to 50 paths, symbols or terms"));
    }
    if symbols.iter().chain(terms.iter()).any(|value| {
        value.trim().is_empty() || value.len() > 200 || value.chars().any(char::is_control)
    }) {
        return Err(WorkError::invalid(
            "symbols and terms must be short non-empty text",
        ));
    }
    let mut coverage = CollisionCoverage {
        live_work: "complete",
        symbols: "not_requested",
        goal_work: "not_requested",
        mail: "not_requested",
        withheld: 0,
    };
    let mut queried: Vec<(&'static str, String, PathBuf)> = Vec::new();
    for path in paths {
        queried.push(("path", path.clone(), resolve_path(path, caller)?));
    }
    if !symbols.is_empty() {
        let service = app.gcx.codegraph.lock().await.clone();
        coverage.symbols = match service {
            Some(service) => {
                let mut complete = true;
                for symbol in symbols {
                    match service.definitions(symbol).await {
                        Ok(definitions) => {
                            for definition in definitions {
                                if let Ok(path) = resolve_path(&definition.cpath, caller) {
                                    queried.push(("symbol", symbol.clone(), path));
                                }
                            }
                        }
                        Err(_) => complete = false,
                    }
                }
                if complete {
                    "complete"
                } else {
                    "partial"
                }
            }
            None => "unavailable",
        };
    }
    let resolved: Vec<PathBuf> = queried.iter().map(|(_, _, path)| path.clone()).collect();
    if let Some(model) = &caller.model {
        if !privacy_guard::check_model_paths(&app.gcx, model, &resolved)? {
            return Err(WorkError::not_visible());
        }
    }
    let (catalog, disclosure) = visible_projection(app, caller).await?;
    let mut matches = Vec::new();
    for row in catalog.all_rows() {
        let status = serde_json::to_value(row.state)
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned));
        for (kind, matched, path) in &queried {
            let single = std::slice::from_ref(path);
            let physical = path_matches(&row, single);
            if physical
                || logical_path_matches(&row, caller, &caller_relative_paths(caller, single))
            {
                matches.push(CollisionMatch {
                    work: row.key.to_string(),
                    source: "live_work",
                    kind,
                    matched: matched.clone(),
                    reason: if physical {
                        format!("declares or edited {}", path.display())
                    } else {
                        format!("touches {} from another checkout", path.display())
                    },
                    revision: None,
                    status: status.clone(),
                });
            }
        }
        for term in terms {
            let text = [row.title.as_deref(), row.summary.as_deref()]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join("\n");
            if mentions(&text, term) {
                matches.push(CollisionMatch {
                    work: row.key.to_string(),
                    source: "live_work",
                    kind: "term",
                    matched: term.clone(),
                    reason: "its title or summary mentions it".into(),
                    revision: None,
                    status: status.clone(),
                });
            }
        }
    }
    let root = tokio::fs::canonicalize(&caller.source_root)
        .await
        .map_err(|_| WorkError::scope_denied())?;
    if !terms.is_empty() || !queried.is_empty() {
        coverage.goal_work = "complete";
        let settings = crate::runtime_settings::coordination_for_project(&root)
            .await
            .map_err(|_| WorkError::projection_failure(WorkFailureCause::SettingsUnavailable))?;
        let store =
            crate::chat::goal_retention::store_path(&root).map_err(|_| WorkError::unavailable())?;
        if tokio::fs::symlink_metadata(&store)
            .await
            .is_ok_and(|meta| meta.is_file())
        {
            let project = ProjectKey::new(super::roots::project_identity(&root));
            match CoordinationStore::list_goal_work(
                &store,
                &project,
                MAX_GOAL_WORK_SCANNED,
                settings.store_busy_timeout_ms,
            )
            .await
            {
                Ok(goals) => {
                    if goals.len() >= MAX_GOAL_WORK_SCANNED {
                        coverage.goal_work = "partial";
                    }
                    for goal in goals {
                        let sources =
                            crate::chat::goal_retention::recorded_source_paths(goal.state.clone());
                        if let Some(model) = &caller.model {
                            // Unknown sources are withheld from a model, as adoption refuses them.
                            if sources.is_empty()
                                || !privacy_guard::check_model_paths(&app.gcx, model, &sources)?
                            {
                                coverage.withheld += 1;
                                continue;
                            }
                        }
                        let status = goal.state["goal"]["status"].as_str().map(str::to_owned);
                        let revision = Some(format!(
                            "custody {} state {}",
                            goal.revision.custody, goal.revision.state
                        ));
                        let text = format!(
                            "{}\n{}",
                            goal.state["goal"]["content"].as_str().unwrap_or_default(),
                            goal.state["goal"]["criteria"]
                        );
                        for term in terms {
                            if mentions(&text, term) {
                                matches.push(CollisionMatch {
                                    work: format!("goal:{}", goal.key.id),
                                    source: "goal_work",
                                    kind: "term",
                                    matched: term.clone(),
                                    reason: "its goal or criteria mention it".into(),
                                    revision: revision.clone(),
                                    status: status.clone(),
                                });
                            }
                        }
                        for (kind, matched, path) in &queried {
                            if sources
                                .iter()
                                .any(|source| path.starts_with(source) || source.starts_with(path))
                            {
                                matches.push(CollisionMatch {
                                    work: format!("goal:{}", goal.key.id),
                                    source: "goal_work",
                                    kind,
                                    matched: matched.clone(),
                                    reason: "its recorded sources include it".into(),
                                    revision: revision.clone(),
                                    status: status.clone(),
                                });
                            }
                        }
                    }
                }
                Err(_) => coverage.goal_work = "unavailable",
            }
        }
    }
    if !terms.is_empty() {
        // A chat sees only mail it sent or received, or mail to or for the work it directs now;
        // the local operator sees the project's mail.
        let reader = match caller.principal.as_str() {
            "local_operator" => None,
            principal => Some(principal.strip_prefix("chat:").unwrap_or(principal)),
        };
        // Without the caller's directed work, mail for that work cannot be judged: it is withheld
        // and coverage says so.
        let directed = match reader {
            Some(chat) => crate::chat::goal_retention::directed_work(app, &root, chat).await,
            None => Ok(None),
        };
        let custody_known = directed.is_ok();
        let directed = directed.unwrap_or(None);
        let visible = |record: &crate::chat::mail::MailRecord| match reader {
            None => true,
            Some(chat) => {
                record.from_chat == chat
                    || record.to_chat == chat
                    || (directed.is_some()
                        && (record.from_work == directed || record.to_work == directed))
            }
        };
        coverage.mail = match crate::chat::mail::all(&root).await {
            Ok(records) => {
                for record in records {
                    if !visible(&record) {
                        coverage.withheld += 1;
                        continue;
                    }
                    for term in terms {
                        if mentions(&record.text, term) {
                            matches.push(CollisionMatch {
                                work: record.id.clone(),
                                source: "mail",
                                kind: "term",
                                matched: term.clone(),
                                reason: format!(
                                    "a request from {} to {} mentions it",
                                    record.from_chat, record.to_chat
                                ),
                                revision: None,
                                status: serde_json::to_value(record.status)
                                    .ok()
                                    .and_then(|value| value.as_str().map(str::to_owned)),
                            });
                        }
                    }
                }
                if custody_known {
                    "complete"
                } else {
                    "partial"
                }
            }
            Err(_) => "unavailable",
        };
    }
    check_disclosure(app, caller, &disclosure)?;
    let now = now_ms();
    let total = matches.len();
    Ok(Inspection {
        selector: request.selector,
        row: None,
        goal_work: None,
        integration_overlaps: Vec::new(),
        wait_graph: None,
        file_provenance: Vec::new(),
        collisions: matches,
        collision_coverage: Some(coverage),
        page: WorkOverview {
            snapshot_id: uuid::Uuid::new_v4().to_string(),
            seq: 0,
            project: super::roots::project_identity(&root),
            coverage: "collisions".into(),
            page_unit: "work".into(),
            scope: OverviewScope::Project,
            root: None,
            generated_at_ms: now,
            snapshot_observed_at_ms: now,
            snapshot_stale: false,
            rows: Vec::new(),
            total,
            returned: total,
            truncated: false,
            next_cursor: None,
            roots: Vec::new(),
            withheld_rows: 0,
            degraded: Vec::new(),
        },
    })
}

pub async fn inspect(
    app: &AppState,
    caller: &WorkCaller,
    request: InspectRequest,
) -> Result<Inspection, WorkError> {
    if let InspectSelector::Collisions {
        ..
    } = &request.selector
    {
        return inspect_collisions(app, caller, request).await;
    }
    if let InspectSelector::Work {
        work_id,
    } = &request.selector
    {
        if let Some(id) = work_id.strip_prefix("goal:") {
            if id.trim().is_empty() || id.len() > 512 || id.chars().any(char::is_control) {
                return Err(WorkError::invalid("invalid goal work ID"));
            }
            let key = WorkKey::goal(id);
            return inspect_goal_work(app, caller, request, key).await;
        }
    }
    let paths = match &request.selector {
        InspectSelector::Files {
            paths,
        } => {
            if paths.is_empty() || paths.len() > crate::file_activity::settings().inspect_max_paths
            {
                return Err(WorkError::invalid(
                    "paths must be a nonempty list within the configured limit",
                ));
            }
            paths
                .iter()
                .map(|path| resolve_path(path, caller))
                .collect::<Result<Vec<_>, _>>()?
        }
        _ => Vec::new(),
    };
    if let Some(model) = &caller.model {
        if !privacy_guard::check_model_paths(&app.gcx, model, &paths)? {
            return Err(WorkError::not_visible());
        }
    }
    let (catalog, disclosure) = visible_projection(app, caller).await?;
    let mut row = None;
    let mut roots = Vec::new();
    let mut advisory = HashSet::new();
    let rows = match &request.selector {
        InspectSelector::Work {
            work_id,
        } => {
            let found = catalog
                .find(work_id)
                .cloned()
                .ok_or_else(WorkError::not_visible)?;
            let children = catalog
                .all_rows()
                .into_iter()
                .filter(|r| r.parent_chat_id.is_some() && r.parent_chat_id == found.chat_id)
                .collect();
            row = Some(found);
            children
        }
        InspectSelector::Files {
            ..
        } => {
            let relative = caller_relative_paths(caller, &paths);
            catalog
                .all_rows()
                .into_iter()
                .filter(|r| {
                    if path_matches(r, &paths) {
                        return true;
                    }
                    if logical_path_matches(r, caller, &relative) {
                        advisory.insert(r.key.to_string());
                        return true;
                    }
                    false
                })
                .collect()
        }
        InspectSelector::Worktree {
            worktree_id,
        } => {
            let root = catalog
                .roots
                .by_id
                .get(worktree_id)
                .cloned()
                .ok_or_else(WorkError::not_visible)?;
            roots.push(root);
            catalog
                .all_rows()
                .into_iter()
                .filter(|r| r.root.id == *worktree_id)
                .collect()
        }
        InspectSelector::ProjectWorktrees {} => {
            roots = catalog.roots.by_id.values().cloned().collect();
            Vec::new()
        }
        InspectSelector::WaitGraph {}
        | InspectSelector::Collisions {
            ..
        } => Vec::new(),
    };
    let mut wait_graph = match &request.selector {
        InspectSelector::WaitGraph {} => Some(super::deadlock::visible_view(
            app,
            &catalog
                .all_rows()
                .iter()
                .map(|row| row.key.to_string())
                .collect(),
        )),
        _ => None,
    };
    let guard_rows = if let Some(graph) = &mut wait_graph {
        if caller.model.is_some() {
            graph.withheld_nodes = 0;
        }
        graph.nodes.sort_by_key(|node| node.run.to_string());
        catalog
            .all_rows()
            .into_iter()
            .filter(|row| graph.nodes.iter().any(|node| node.run.work == row.key))
            .collect()
    } else {
        Vec::new()
    };
    let overview_request = WorkOverviewRequest {
        cursor: request.cursor.clone(),
        rows: request.limit,
        ..Default::default()
    };
    let filter = digest(&(&request.selector, request.limit, &caller.checkout_root))?;
    let file_keys: Vec<String> = paths
        .iter()
        .map(|path| crate::file_activity::resolve_key(path).0)
        .collect();
    let file_provenance = super::file_provenance::clear_for_model(
        &app.gcx,
        caller.model.as_ref(),
        super::file_provenance::entries_for_files(&file_keys).await,
    )?;
    let snapshot = WorkSnapshot {
        rows,
        roots,
        detail: row,
        degraded: catalog.degraded.clone(),
        advisory: advisory.into_iter().collect(),
        wait_graph,
        file_provenance,
        selected_paths: paths,
        guard_rows,
    };
    let app_owned = app.clone();
    let caller_owned = caller.clone();
    let expected_disclosure = disclosure.clone();
    let (page, snapshot) = projection_blocking(move || {
        page(
            &app_owned,
            &caller_owned,
            disclosure,
            &overview_request,
            snapshot,
            filter,
            &catalog,
        )
    })
    .await?;
    check_disclosure(app, caller, &expected_disclosure)?;
    Ok(Inspection {
        selector: request.selector,
        row: snapshot.detail,
        goal_work: None,
        integration_overlaps: snapshot.advisory.into_iter().collect(),
        wait_graph: snapshot.wait_graph,
        file_provenance: snapshot.file_provenance,
        collisions: Vec::new(),
        collision_coverage: None,
        page,
    })
}
