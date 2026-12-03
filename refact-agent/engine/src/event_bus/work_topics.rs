use std::{collections::{HashMap, HashSet}, path::PathBuf, sync::Arc};
use std::time::Duration;

use refact_runtime_api::event_bus::{ErrorCode, Scope, Topic, TopicKey};
use serde::{Deserialize, Serialize};

use crate::app_state::AppState;
use crate::coordination::{
    board_index::BoardIndexHealth, causal_view, error::WorkError, metrics, metrics_view, scope,
    service, types,
};
use crate::global_context::GlobalContext;
use crate::organization::{service as organization, types as org};

use super::keyed::{self, ChangeSignal, Producer, Projection};

pub(crate) static WORK_CHANGED: ChangeSignal = ChangeSignal::new();
pub(crate) static CAUSAL_CHANGED: ChangeSignal = ChangeSignal::new();
pub(crate) static ATTENTION_CHANGED: ChangeSignal = ChangeSignal::new();
pub(crate) static METRICS_CHANGED: ChangeSignal = ChangeSignal::new();
pub(crate) static ORGANIZATION_CHANGED: ChangeSignal = ChangeSignal::new();
pub(crate) static CALLER_CHANGED: ChangeSignal = ChangeSignal::new();

pub(crate) fn session_changed() {
    CALLER_CHANGED.bump();
    ORGANIZATION_CHANGED.bump();
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ListSelector {
    #[serde(skip_serializing_if = "Option::is_none")]
    states: Option<Vec<types::WorkStateTag>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    limit: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cursor: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct DetailSelector {
    id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    limit: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cursor: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct WaitSelector {
    #[serde(skip_serializing_if = "Option::is_none")]
    limit: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cursor: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TraceSelector {
    root: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    limit: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cursor: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TaxonomySelector {
    kind: org::TaxonomyKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    limit: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cursor: Option<String>,
}

enum Selector {
    List(ListSelector),
    Inspect(service::InspectRequest),
    Trace(TraceSelector),
    Attention,
    Metrics,
    Taxonomy(TaxonomySelector),
    Items,
}

fn valid_id(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value.trim() == value
        && !value.chars().any(char::is_control)
}

fn work_page(limit: Option<usize>, cursor: Option<&str>, prefix: &str) -> bool {
    limit.is_none_or(|n| (1..=500).contains(&n))
        && cursor.is_none_or(|s| {
            s.strip_prefix(prefix)
                .is_some_and(|uuid| uuid.len() == 36 && uuid::Uuid::parse_str(uuid).is_ok())
        })
}

fn selector(key: &TopicKey) -> Option<Selector> {
    if !matches!(key.scope, Scope::Project { .. }) || keyed::resource_id(key).is_some() {
        return None;
    }
    let variant = keyed::variant(key);
    let chat = keyed::chat_id(key);
    match key.topic {
        Topic::WorkOverview => {
            let Some(variant) = variant else {
                return Some(Selector::List(ListSelector::default()));
            };
            if let Some(params) = keyed::decode_variant::<ListSelector>(variant, "work-list") {
                let states_ok = params.states.as_ref().is_none_or(|states| {
                    !states.is_empty()
                        && states.len() <= types::WorkStateTag::ALL.len()
                        && states
                            .iter()
                            .collect::<std::collections::BTreeSet<_>>()
                            .len()
                            == states.len()
                });
                return (states_ok
                    && work_page(params.limit, params.cursor.as_deref(), "w1.")
                    && (params.states.is_some()
                        || params.limit.is_some()
                        || params.cursor.is_some()))
                .then_some(Selector::List(params));
            }
            if let Some(params) = keyed::decode_variant::<DetailSelector>(variant, "work-detail") {
                return (valid_id(&params.id, 256)
                    && work_page(params.limit, params.cursor.as_deref(), "w1."))
                .then_some(Selector::Inspect(service::InspectRequest {
                    selector: service::InspectSelector::Work {
                        work_id: params.id,
                    },
                    cursor: params.cursor,
                    limit: params.limit,
                }));
            }
            let params = keyed::decode_variant::<WaitSelector>(variant, "work-wait")?;
            work_page(params.limit, params.cursor.as_deref(), "w1.").then_some(Selector::Inspect(
                service::InspectRequest {
                    selector: service::InspectSelector::WaitGraph {},
                    cursor: params.cursor,
                    limit: params.limit,
                },
            ))
        }
        Topic::WorkCausal => {
            let params = keyed::decode_variant::<TraceSelector>(variant?, "work-trace")?;
            (valid_id(&params.root, 256)
                && work_page(params.limit, params.cursor.as_deref(), "w1."))
            .then_some(Selector::Trace(params))
        }
        Topic::Attention if chat.is_none() && variant.is_none() => Some(Selector::Attention),
        Topic::MetricsOverview if variant.is_none() => Some(Selector::Metrics),
        Topic::WorkspaceOrganization if chat.is_none() => {
            let variant = variant?;
            if let Some(params) = keyed::decode_variant::<TaxonomySelector>(variant, "org-taxonomy")
            {
                return (params.limit.is_none_or(|n| (1..=200).contains(&n))
                    && params.cursor.as_ref().is_none_or(|s| valid_id(s, 320)))
                .then_some(Selector::Taxonomy(params));
            }
            (variant == "org-assignments").then_some(Selector::Items)
        }
        _ => None,
    }
}

pub(crate) fn validate(key: &TopicKey) -> Result<(), ErrorCode> {
    selector(key).map(|_| ()).ok_or(ErrorCode::InvalidScope)
}

#[derive(Serialize)]
struct WorkListResponse {
    #[serde(flatten)]
    overview: types::WorkOverview,
    #[serde(skip_serializing_if = "Option::is_none")]
    board_index_health: Option<BoardIndexHealth>,
}

async fn live_model(app: &AppState, id: &str) -> Result<String, WorkError> {
    let dirs = crate::files_correction::get_unscoped_project_dirs(app.gcx.clone()).await;
    let session = app
        .chat
        .sessions
        .read()
        .await
        .get(id)
        .cloned()
        .ok_or_else(WorkError::not_visible)?;
    let session = session.lock().await;
    if session.closed
        || match &session.work_project_root {
            Some(root) => !dirs.iter().any(|dir| dir == root),
            None => !dirs.is_empty() || session.thread.task_meta.is_some(),
        }
    {
        return Err(WorkError::not_visible());
    }
    Ok(session.thread.model.clone())
}

fn work_status(error: WorkError) -> Projection {
    match error.code {
        "scope_denied" | "not_found_or_not_visible" => Projection::Revoked,
        _ => Projection::Unavailable,
    }
}

fn org_status(error: org::Error) -> Projection {
    match error.code {
        "scope_denied" => Projection::Revoked,
        _ => Projection::Unavailable,
    }
}

async fn compute(gcx: Arc<GlobalContext>, key: TopicKey) -> Projection {
    let app = AppState::from_gcx(gcx).await;
    let Some(selector) = selector(&key) else {
        return Projection::Unavailable;
    };
    if matches!(selector, Selector::Attention) {
        return Projection::of(&app.attention().queue(chrono::Utc::now()));
    }
    let chat = keyed::chat_id(&key);
    let (caller, model) = match chat {
        Some(id) => {
            let model = match live_model(&app, id).await {
                Ok(model) => model,
                Err(error) => return work_status(error),
            };
            (scope::model_caller(&app, id, &model).await, Some(model))
        }
        None => (scope::operator_caller(&app).await, None),
    };
    let caller = match caller {
        Ok(caller) => caller,
        Err(error) => return work_status(error),
    };
    let projection = match selector {
        Selector::List(params) => {
            match service::overview(
                &app,
                &caller,
                types::WorkOverviewRequest {
                    states: params.states,
                    rows: params.limit,
                    cursor: params.cursor,
                    ..Default::default()
                },
            )
            .await
            {
                Ok(overview) => {
                    let board_index_health = if caller.model.is_none() {
                        Some(app.work_boards.snapshot(&caller.source_root).await.health)
                    } else {
                        None
                    };
                    Projection::of(&WorkListResponse {
                        overview,
                        board_index_health,
                    })
                }
                Err(error) => work_status(error),
            }
        }
        Selector::Inspect(params) => match service::inspect(&app, &caller, params).await {
            Ok(page) => Projection::of(&page),
            Err(error) => work_status(error),
        },
        Selector::Trace(params) => match causal_view::page(
            &app,
            &caller,
            causal_view::CausalRequest {
                root: params.root,
                rows: params.limit,
                cursor: params.cursor,
            },
        )
        .await
        {
            Ok(page) => Projection::of(&page),
            Err(error) => work_status(error),
        },
        Selector::Metrics => match metrics_view::page(
            &app,
            &caller,
            metrics_view::MetricsRequest::default(),
            metrics::recorder().snapshot(),
        ) {
            Ok(page) => Projection::of(&page),
            Err(error) => work_status(error),
        },
        Selector::Taxonomy(params) => match organization::taxonomy(
            &app,
            &caller,
            params.kind,
            params.limit.unwrap_or(200),
            params.cursor.as_deref(),
        )
        .await
        {
            Ok(page) => Projection::of(&page),
            Err(error) => org_status(error),
        },
        Selector::Items => match organization::project_items(&app, &caller).await {
            Ok(page) => Projection::of(&page),
            Err(error) => org_status(error),
        },
        Selector::Attention => Projection::Unavailable,
    };
    if let (Some(id), Some(model)) = (chat, model) {
        match live_model(&app, id).await {
            Ok(live) if live != model => return Projection::Unavailable,
            Err(error) => return work_status(error),
            _ => {}
        }
    }
    projection
}

fn eager_work(gcx: &GlobalContext) -> Vec<TopicKey> {
    vec![super::project_key(gcx, Topic::WorkOverview)]
}

fn eager_attention(gcx: &GlobalContext) -> Vec<TopicKey> {
    vec![super::project_key(gcx, Topic::Attention)]
}

fn eager_metrics(gcx: &GlobalContext) -> Vec<TopicKey> {
    vec![super::project_key(gcx, Topic::MetricsOverview)]
}

fn eager_organization(gcx: &GlobalContext) -> Vec<TopicKey> {
    let keys = [org::TaxonomyKind::Topics, org::TaxonomyKind::Tags]
        .iter()
        .filter_map(|kind| {
            let variant = keyed::encode_variant(
                "org-taxonomy",
                &TaxonomySelector {
                    kind: *kind,
                    limit: None,
                    cursor: None,
                },
            )?;
            Some(keyed::scoped_key(
                gcx,
                Topic::WorkspaceOrganization,
                None,
                None,
                Some(&variant),
            ))
        });
    keys.chain(std::iter::once(keyed::scoped_key(
        gcx,
        Topic::WorkspaceOrganization,
        None,
        None,
        Some("org-assignments"),
    )))
    .collect()
}

fn no_eager(_: &GlobalContext) -> Vec<TopicKey> {
    Vec::new()
}

fn producer(
    gcx: &Arc<GlobalContext>,
    owns: fn(&TopicKey) -> bool,
    eager: fn(&GlobalContext) -> Vec<TopicKey>,
    changes: &'static ChangeSignal,
    millis: u64,
) {
    keyed::spawn_producer(
        gcx,
        Producer {
            owns,
            eager,
            coalesce: Duration::from_millis(millis),
            changes: changes.subscribe(),
            compute: Arc::new(|gcx, key| Box::pin(compute(gcx, key))),
        },
    );
}

pub(crate) fn start(gcx: &Arc<GlobalContext>) {
    keyed::forward_watch(gcx, gcx.agents.subscribe_revisions(), &WORK_CHANGED);
    keyed::forward_watch(gcx, gcx.work_scheduler.subscribe_revisions(), &WORK_CHANGED);
    keyed::forward_watch(
        gcx,
        super::workspace_topics::WORKTREE_REGISTRY_CHANGED.subscribe(),
        &WORK_CHANGED,
    );
    keyed::forward_watch(
        gcx,
        super::state_topics::PRIVACY_CHANGED.subscribe(),
        &WORK_CHANGED,
    );
    keyed::forward_watch(
        gcx,
        super::state_topics::PRIVACY_CHANGED.subscribe(),
        &CAUSAL_CHANGED,
    );
    keyed::forward_watch(
        gcx,
        super::state_topics::PRIVACY_CHANGED.subscribe(),
        &METRICS_CHANGED,
    );
    keyed::forward_watch(
        gcx,
        super::state_topics::PRIVACY_CHANGED.subscribe(),
        &ORGANIZATION_CHANGED,
    );
    keyed::forward_watch(gcx, CALLER_CHANGED.subscribe(), &WORK_CHANGED);
    keyed::forward_watch(gcx, CALLER_CHANGED.subscribe(), &CAUSAL_CHANGED);
    keyed::forward_watch(gcx, CALLER_CHANGED.subscribe(), &METRICS_CHANGED);
    if let Some(tx) = &gcx.trajectory_events_tx {
        keyed::forward_broadcast(gcx, tx.subscribe(), &CALLER_CHANGED, |_| true);
        keyed::forward_broadcast(gcx, tx.subscribe(), &ORGANIZATION_CHANGED, |_| true);
    }
    if let Some(tx) = &gcx.task_events_tx {
        keyed::forward_broadcast(gcx, tx.subscribe(), &WORK_CHANGED, |_| true);
        keyed::forward_broadcast(gcx, tx.subscribe(), &ORGANIZATION_CHANGED, |_| true);
    }
    producer(
        gcx,
        |key| key.topic == Topic::WorkOverview,
        eager_work,
        &WORK_CHANGED,
        50,
    );
    producer(
        gcx,
        |key| key.topic == Topic::WorkCausal,
        no_eager,
        &CAUSAL_CHANGED,
        50,
    );
    producer(
        gcx,
        |key| key.topic == Topic::Attention,
        eager_attention,
        &ATTENTION_CHANGED,
        15,
    );
    producer(
        gcx,
        |key| key.topic == Topic::MetricsOverview && keyed::variant(key).is_none(),
        eager_metrics,
        &METRICS_CHANGED,
        200,
    );
    producer(
        gcx,
        |key| key.topic == Topic::WorkspaceOrganization,
        eager_organization,
        &ORGANIZATION_CHANGED,
        75,
    );
    start_attention_deadline(gcx);
    start_board_changes(gcx);
}

#[derive(Clone, Debug)]
pub(crate) struct BoardEvent {
    path: PathBuf,
    removed: bool,
}

#[cfg(test)]
impl From<PathBuf> for BoardEvent {
    fn from(path: PathBuf) -> Self {
        Self { path, removed: false }
    }
}

type BoardEvents = tokio::sync::broadcast::Sender<BoardEvent>;

fn board_events() -> &'static BoardEvents {
    static EVENTS: std::sync::OnceLock<BoardEvents> = std::sync::OnceLock::new();
    EVENTS.get_or_init(|| tokio::sync::broadcast::channel(256).0)
}

pub(crate) fn paths_changed(event: &notify::Event) {
    use notify::event::{ModifyKind, RenameMode};
    use notify::EventKind;

    let change = matches!(
        event.kind,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
    );
    let ambiguous = matches!(event.kind, EventKind::Any | EventKind::Other);
    for (position, path) in event.paths.iter().enumerate() {
        let tasks_root = path.ends_with(".refact/tasks");
        if !(change || (tasks_root && ambiguous)) {
            continue;
        }
        if path.file_name().is_some_and(|file| file == "board.yaml")
            || tasks_root
            || path.parent().is_some_and(|parent| parent.ends_with(".refact/tasks"))
        {
            let removed = match event.kind {
                EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(RenameMode::From)) => true,
                EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => position == 0,
                EventKind::Modify(ModifyKind::Name(RenameMode::Any | RenameMode::Other)) => {
                    tasks_root
                }
                _ => false,
            };
            let _ = board_events().send(BoardEvent { path: path.clone(), removed });
        } else if path.ends_with(".refact/organization.sqlite") {
            ORGANIZATION_CHANGED.bump();
        }
    }
}

pub(crate) fn start_board_changes(gcx: &Arc<GlobalContext>) {
    watch_board_changes(gcx, board_events().subscribe(), true, Duration::from_secs(30));
}

#[cfg(test)]
tokio::task_local! {
    pub(crate) static BOARD_REFRESH_ATTEMPTED: Arc<tokio::sync::Notify>;
    static BOARD_RETRY_DISCARDED: Arc<tokio::sync::Notify>;
}

#[cfg(test)]
pub(crate) fn listen_for_board_changes(
    gcx: &Arc<GlobalContext>,
    events: tokio::sync::broadcast::Receiver<BoardEvent>,
) {
    watch_board_changes(gcx, events, false, Duration::from_secs(30));
}

fn watch_board_changes(
    gcx: &Arc<GlobalContext>,
    mut events: tokio::sync::broadcast::Receiver<BoardEvent>,
    mut startup: bool,
    global_interval: Duration,
) {
    let weak = Arc::downgrade(gcx);
    let closed = gcx.client_state.cancellation();
    let mut membership = gcx.client_state.watch_indexing_workspace();
    #[cfg(test)]
    let attempted = BOARD_REFRESH_ATTEMPTED.try_with(Clone::clone).ok();
    #[cfg(test)]
    let discarded = BOARD_RETRY_DISCARDED.try_with(Clone::clone).ok();
    #[cfg(test)]
    let contended = crate::tasks::board_lock::BOARD_LOCK_CONTENDED.try_with(Clone::clone).ok();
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
            let next_check = pending.values().map(|retry| retry.due)
                .min().map_or(global_check, |due| due.min(global_check));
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
                .await.into_iter()
                .map(crate::files_correction::canonicalize_normalized_path)
                .collect::<Vec<_>>();
            let global = global_tasks_root(&gcx);
            let local = roots.iter().map(|root| root.join(".refact/tasks")).collect::<HashSet<_>>();
            let mut scan = local.difference(&known_local).cloned().collect::<HashSet<_>>();
            known_local = local;
            let allowed = known_local.iter().cloned()
                .chain(std::iter::once(global.clone())).collect::<HashSet<_>>();
            for dir in gcx.task_card_states.take_reconcile_requests() {
                if let Some(root) = dir.parent().filter(|root| allowed.contains(*root)) {
                    if let Some(id) = task_for_board_event(&dir, root) {
                        ready.insert((root.to_path_buf(), id.to_owned()));
                        if let Some(project) = crate::coordination::board_index::project_root(&dir) {
                            gcx.work_boards.mark_for_reload(project, Some(&dir));
                        }
                    }
                }
            }
            let now = tokio::time::Instant::now();
            match received {
                Some(Ok(BoardEvent { path, removed })) => {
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
                            gcx.work_boards.mark_for_reload(root, Some(&tasks.join(task)));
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
            #[cfg(test)]
            let before = pending.len();
            pending.retain(|(root, _), _: &mut RetryBoard| allowed.contains(root));
            #[cfg(test)]
            if pending.len() < before {
                if let Some(discarded) = &discarded {
                    discarded.notify_one();
                }
            }
            ready.retain(|(root, _)| allowed.contains(root));
            if let Some(task) = next_board_refresh(&mut ready, &pending, now, &mut prefer_retry) {
                reconcile_execution_board(
                    &gcx, &closed, &shutdown, task, &mut pending,
                    #[cfg(test)] attempted.as_deref(),
                ).await;
            } else {
                ready.retain(|task| !pending.contains_key(task));
            }
        }
    };
    #[cfg(test)]
    if let Some(contended) = contended {
        keyed::spawn(gcx, crate::tasks::board_lock::BOARD_LOCK_CONTENDED.scope(contended, listener));
        return;
    }
    keyed::spawn(gcx, listener);
}

type BoardKey = (PathBuf, String);
type ReadyBoards = indexmap::IndexSet<BoardKey>;

fn next_board_refresh(
    ready: &mut ReadyBoards,
    pending: &HashMap<BoardKey, RetryBoard>,
    now: tokio::time::Instant,
    prefer_retry: &mut bool,
) -> Option<BoardKey> {
    let fresh = || ready.iter().find(|task| !pending.contains_key(*task));
    let retry = || pending.iter().filter(|(_, retry)| retry.due <= now)
        .min_by_key(|(_, retry)| retry.due).map(|(task, _)| task);
    let selected = if *prefer_retry { retry().or_else(fresh) } else { fresh().or_else(retry) }?;
    let selected = selected.clone();
    *prefer_retry = !pending.contains_key(&selected);
    ready.shift_remove(&selected);
    Some(selected)
}

struct RetryBoard {
    due: tokio::time::Instant,
    delay: Duration,
    warned: tokio::time::Instant,
}

fn global_tasks_root(gcx: &GlobalContext) -> PathBuf {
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
    #[cfg(test)] attempted: Option<&tokio::sync::Notify>,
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
        Ok(()) | Err(ExecutionRefreshError::Invalid(_)) => { pending.remove(&task); }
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
            pending.insert(task, RetryBoard { due: now + delay, delay, warned });
        }
    }
    #[cfg(test)]
    if let Some(attempted) = attempted {
        attempted.notify_one();
    }
}

fn start_attention_deadline(gcx: &Arc<GlobalContext>) {
    let weak = Arc::downgrade(gcx);
    let closed = gcx.client_state.cancellation();
    let mut changes = ATTENTION_CHANGED.subscribe();
    let questions = gcx.attention.questions().change_notifier();
    keyed::spawn(gcx, async move {
        loop {
            let changed = questions.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            changes.borrow_and_update();
            let Some(gcx) = weak.upgrade() else { return };
            if gcx.shutdown_flag.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
            let app = AppState::from_gcx(gcx).await;
            let deadline = app.attention().next_expiry();
            drop(app);
            let delay = async {
                match deadline {
                    Some(deadline) => {
                        tokio::time::sleep(
                            (deadline - chrono::Utc::now()).to_std().unwrap_or_default(),
                        )
                        .await
                    }
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                _ = closed.cancelled() => return,
                result = changes.changed() => if result.is_err() { return },
                _ = &mut changed => {
                    if let Some(gcx) = weak.upgrade() {
                        gcx.attention.settle_due(chrono::Utc::now());
                    }
                }
                _ = delay => {
                    let Some(gcx) = weak.upgrade() else { return };
                    let app = AppState::from_gcx(gcx).await;
                    if let Some(deadline) = deadline {
                        app.attention().settle_due(deadline.max(chrono::Utc::now()));
                    }
                },
            }
        }
    });
}

#[cfg(test)]
#[path = "work_topics_tests.rs"]
mod tests;
