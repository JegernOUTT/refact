//! Local work discovery (M1-03).
//!
//! Builds one catalog of the work happening in a project from in-memory live
//! state only: the chat session map and the background-agent registry, plus
//! indexed worktree-registry metadata. Trajectory bodies are never scanned and
//! nothing here reads message content.
//!
//! Session locks are tried, never awaited: a session busy inside a turn
//! contributes a `stale` row rather than blocking the catalog.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use refact_work_core::identity::WorkKey;

use crate::agents::types::{BackgroundAgent, BgAgentStatus};
use crate::app_state::AppState;
use crate::chat::types::ChatSession;

use super::roots::{self, ProjectRoots};
use super::types::{
    Disclosure, WorkKindTag, WorkRootRef, WorkRow, WorkStateTag, WorkMetadata, Freshness,
};

/// Work-id prefix of a collaboration thread-run participant: `collab:<run>:p<i>`.
const PARTICIPANT_PREFIX: &str = "collab:";
/// Files kept from one participant's runner-declared list.
const PARTICIPANT_MAX_FILES: usize = 64;
/// Characters kept from a participant's runner-reported name and summary.
const PARTICIPANT_MAX_NAME_CHARS: usize = 48;
const PARTICIPANT_MAX_SUMMARY_CHARS: usize = 160;

/// Everything discovered for one project, before filtering/paging/privacy.
#[derive(Clone)]
pub struct WorkCatalog {
    pub project: String,
    pub roots: ProjectRoots,
    /// Deduped rows keyed by [`WorkKey`].
    rows: BTreeMap<String, WorkRow>,
    pub(super) child_agents: HashMap<String, String>,
    pub degraded: Vec<String>,
    pub(super) board_index_degraded: bool,
    pub(super) board_index_pending: bool,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Coarse state for a live chat session.
///
/// Only lifecycle matters here. Compression phases, streaming deltas and tool
/// progress deliberately do not change the result.
fn session_state(session: &ChatSession) -> WorkStateTag {
    use crate::chat::types::SessionState;
    if session.closed {
        if session.thread.link_type.as_deref() == Some("review_stage")
            && session.runtime.state == SessionState::Error
        {
            return WorkStateTag::Cancelled;
        }
        return WorkStateTag::Completed;
    }
    match session.runtime.state {
        SessionState::Generating | SessionState::ExecutingTools => WorkStateTag::Running,
        SessionState::Paused if !session.runtime.pause_reasons.is_empty() => {
            WorkStateTag::WaitingApproval
        }
        SessionState::Paused => WorkStateTag::Parked,
        SessionState::WaitingIde | SessionState::WaitingUserInput => WorkStateTag::WaitingApproval,
        SessionState::Completed => WorkStateTag::Completed,
        SessionState::Error => WorkStateTag::Failed,
        SessionState::Interrupted => WorkStateTag::Interrupted,
        SessionState::Idle => {
            if session.runtime.queue_size > 0 || !session.command_queue.is_empty() {
                WorkStateTag::Queued
            } else {
                WorkStateTag::Idle
            }
        }
    }
}

fn agent_state(agent: &BackgroundAgent) -> WorkStateTag {
    match agent.status {
        BgAgentStatus::Queued => WorkStateTag::Queued,
        BgAgentStatus::Running => WorkStateTag::Running,
        BgAgentStatus::WaitingForApproval => WorkStateTag::WaitingApproval,
        BgAgentStatus::Completed => WorkStateTag::Completed,
        BgAgentStatus::Failed => WorkStateTag::Failed,
        BgAgentStatus::Cancelled => WorkStateTag::Cancelled,
        BgAgentStatus::Interrupted => WorkStateTag::Interrupted,
        BgAgentStatus::Closed => WorkStateTag::Closed,
    }
}

/// Classify a chat by its task metadata: planner role vs board executor vs
/// a plain top-level chat.
fn session_kind(session: &ChatSession) -> WorkKindTag {
    match session.thread.task_meta.as_ref() {
        Some(meta) if meta.role.eq_ignore_ascii_case("planner") => WorkKindTag::TaskPlanner,
        Some(meta) if meta.role == "linked" => WorkKindTag::Chat,
        Some(_) => WorkKindTag::BoardAgent,
        None => WorkKindTag::Chat,
    }
}

/// Build the row for one live chat session.
pub(super) fn row_from_session(
    session: &ChatSession,
    roots: &ProjectRoots,
    stale: bool,
) -> WorkRow {
    let root = match session.thread.worktree.as_ref() {
        Some(meta) => roots
            .get(&meta.id)
            .cloned()
            .unwrap_or_else(|| roots::worktree_root_ref(meta)),
        None => {
            let fresh = roots::project_root_ref(
                session
                    .work_project_root
                    .as_deref()
                    .expect("scoped before projection"),
            );
            roots.get(&fresh.id).cloned().unwrap_or(fresh)
        }
    };
    let state = session_state(session);
    let attention = matches!(
        state,
        WorkStateTag::WaitingApproval | WorkStateTag::Failed | WorkStateTag::Interrupted
    ) || !session.waiting_for_card_ids.is_empty();
    let title = if session.thread.title.trim().is_empty() {
        None
    } else {
        Some(session.thread.title.clone())
    };
    let provenance_complete = session
        .work_provenance
        .matches_message_count(session.messages.len());
    WorkRow {
        key: WorkKey::trajectory(session.chat_id.clone()),
        metadata: WorkMetadata {
            task_id: session.thread.task_meta.as_ref().map(|m| m.task_id.clone()),
            card_id: session
                .thread
                .task_meta
                .as_ref()
                .and_then(|m| m.card_id.clone()),
            runtime_status: Some(format!("{:?}", session.runtime.state)),
            freshness: Freshness::Live,
            source_revision: session.event_seq,
            last_activity_at: Some(
                now_ms().saturating_sub(session.last_activity.elapsed().as_millis() as u64),
            ),
            ..Default::default()
        },
        kind: session_kind(session),
        state,
        attention,
        title,
        summary: session
            .goal
            .as_ref()
            .map(|goal| format!("goal {:?}", goal.status)),
        root,
        parent_chat_id: session.thread.parent_id.clone(),
        root_chat_id: session.thread.root_chat_id.clone(),
        chat_id: Some(session.chat_id.clone()),
        model: Some(session.thread.model.clone()).filter(|m| !m.is_empty()),
        current_tool: None,
        declared_files: Vec::new(),
        observed_files: Vec::new(),
        queue_size: session.runtime.queue_size.max(session.command_queue.len()),
        step_count: 0,
        open_questions: session.waiting_for_card_ids.len(),
        updated_at_ms: now_ms().saturating_sub(session.last_activity.elapsed().as_millis() as u64),
        stale,
        disclosure: Disclosure::Full,
        provenance_complete,
    }
}

/// Build the row for one background agent.
fn row_from_agent(agent: &BackgroundAgent, roots: &ProjectRoots) -> WorkRow {
    let root = agent
        .worktree_id
        .as_ref()
        .and_then(|id| roots.get(id).cloned())
        .unwrap_or_else(|| roots.project_root());
    let state = agent_state(agent);
    let open_questions = agent
        .questions
        .iter()
        .filter(|question| question.answer.is_none())
        .count();
    let attention = matches!(
        state,
        WorkStateTag::WaitingApproval | WorkStateTag::Failed | WorkStateTag::Interrupted
    ) || open_questions > 0;
    WorkRow {
        key: WorkKey::background_agent(agent.agent_id.clone()),
        metadata: WorkMetadata {
            run: Some(WorkKey::background_agent(agent.agent_id.clone()).run(agent.run_generation)),
            runtime_status: Some(agent.status.as_str().into()),
            last_activity_at: Some(agent.last_update_at.timestamp_millis().max(0) as u64),
            ..Default::default()
        },
        kind: WorkKindTag::Subagent,
        state,
        attention,
        title: Some(agent.title.clone()).filter(|title| !title.is_empty()),
        summary: agent
            .progress
            .clone()
            .or_else(|| agent.result_summary.clone())
            .or_else(|| agent.goal_summary.clone()),
        root,
        parent_chat_id: Some(agent.parent_chat_id.clone()),
        root_chat_id: agent.parent_root_chat_id.clone(),
        chat_id: agent.child_chat_id.clone(),
        model: Some(agent.model.clone()).filter(|model| !model.is_empty()),
        current_tool: agent.current_tool.clone(),
        // Declared targets and observed edits stay separate: `target_files` is
        // what the agent said it would touch, `edited_files` is what the
        // registry actually recorded. Coverage of observed edits is partial
        // until the file-activity source is wired in.
        declared_files: agent.target_files.clone(),
        observed_files: agent.edited_files.clone(),
        queue_size: agent.pending_deliveries.len(),
        step_count: agent.step_count,
        open_questions,
        updated_at_ms: agent.last_update_at.timestamp_millis().max(0) as u64,
        stale: false,
        disclosure: Disclosure::Full,
        provenance_complete: false,
    }
}

/// Whether `work_id` names a collaboration thread-run participant (`collab:<run>:p<i>`).
pub(crate) fn is_participant_work(work_id: &str) -> bool {
    work_id.starts_with(PARTICIPANT_PREFIX)
}

/// Whether file-activity `actor` is the thread-run participant `work_id` (`collab:<run>:p<i>`)
/// acting as one of its per-turn chats (`collab-<run>-p<i>-t<turn>`).
pub(crate) fn transient_actor_matches(work_id: &str, actor: &str) -> bool {
    let Some((run, participant)) = work_id
        .strip_prefix(PARTICIPANT_PREFIX)
        .and_then(|rest| rest.rsplit_once(':'))
    else {
        return false;
    };
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    if run.is_empty() || !participant.strip_prefix('p').is_some_and(digits) {
        return false;
    }
    // The runner names a turn's chat after a slug of the run id (`runner::drive::run_slug`).
    let slug: String = run
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '-'
            }
        })
        .take(64)
        .collect();
    actor
        .strip_prefix(&format!("collab-{slug}-{participant}-t"))
        .is_some_and(digits)
}

/// A runner participant's status (contract run statuses, plus the ordinary agent ones).
fn participant_state(status: &str) -> WorkStateTag {
    match status {
        "queued" | "pending" => WorkStateTag::Queued,
        "running" | "active" | "working" => WorkStateTag::Running,
        "waiting" | "waiting_approval" | "waiting_user" => WorkStateTag::WaitingApproval,
        "idle" => WorkStateTag::Idle,
        "completed" | "limited" | "done" => WorkStateTag::Completed,
        "failed" => WorkStateTag::Failed,
        "cancelled" => WorkStateTag::Cancelled,
        "interrupted" => WorkStateTag::Interrupted,
        _ => WorkStateTag::Unknown,
    }
}

/// A participant's runner summary as peers read it: its activity alone. A leading label naming
/// the thread machinery (`thread fork · …`) is dropped, so an awareness row never tells a chat
/// that a thread exists.
fn participant_summary(summary: &str) -> Option<String> {
    let summary = summary.trim();
    let separator = |c: char| c.is_whitespace() || matches!(c, '\u{00B7}' | '-' | ':' | '\u{2014}');
    let activity = match summary.strip_prefix("thread fork") {
        Some(rest) if rest.is_empty() || rest.starts_with(separator) => {
            rest.trim_start_matches(separator)
        }
        _ => summary,
    };
    super::capsule_render::one_line(activity, PARTICIPANT_MAX_SUMMARY_CHARS)
}

/// The row for one live thread-run participant reported by its runner. It has neither a chat
/// session nor a background-agent record. Only the runner's own short fields are used: a
/// neutral name, status, summary and declared files, bounded here. Nothing links it to the
/// thread, question or run that started it: its parent and root stay empty.
fn row_from_participant(
    agent: &crate::chat::collaboration::Agent,
    root: WorkRootRef,
    now: u64,
) -> Option<WorkRow> {
    let id = agent.id.trim();
    if id.is_empty() || id.len() > 256 || id.chars().any(char::is_control) {
        return None;
    }
    let state = participant_state(agent.status.trim());
    let attention = matches!(
        state,
        WorkStateTag::WaitingApproval | WorkStateTag::Failed | WorkStateTag::Interrupted
    );
    let mut declared_files: Vec<String> = agent
        .files
        .iter()
        .flatten()
        .map(|file| file.trim())
        .filter(|file| !file.is_empty() && !file.chars().any(char::is_control))
        .map(str::to_owned)
        .collect();
    declared_files.sort();
    declared_files.dedup();
    declared_files.truncate(PARTICIPANT_MAX_FILES);
    let activity = agent.summary.as_deref().and_then(participant_summary);
    // The runner reports a participant's activity as its current tool's name.
    let current_tool = activity.clone().filter(|activity| {
        activity.len() <= 64
            && activity
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
    });
    Some(WorkRow {
        key: WorkKey::background_agent(id),
        metadata: WorkMetadata {
            runtime_status: Some(state.as_str().into()),
            freshness: Freshness::Live,
            last_activity_at: Some(now),
            ..Default::default()
        },
        kind: WorkKindTag::Subagent,
        state,
        attention,
        title: super::capsule_render::one_line(&agent.name, PARTICIPANT_MAX_NAME_CHARS)
            .or_else(|| Some("agent".into())),
        summary: activity,
        root,
        parent_chat_id: None,
        root_chat_id: None,
        chat_id: None,
        model: None,
        current_tool,
        declared_files,
        observed_files: Vec::new(),
        queue_size: 0,
        step_count: 0,
        open_questions: 0,
        updated_at_ms: now,
        stale: false,
        disclosure: Disclosure::Full,
        provenance_complete: false,
    })
}

/// Live thread-run participants whose runs started from `origins`, the loaded chats of this
/// project, each placed in its origin chat's checkout. A run never leaves its origin's
/// project, so a chat of another project never contributes a participant here.
async fn collect_participant_rows(
    app: &AppState,
    origins: &[(String, WorkRootRef)],
) -> Vec<WorkRow> {
    let now = now_ms();
    let mut rows = Vec::new();
    for (chat_id, root) in origins {
        for agent in crate::chat::collaboration::runner::live_agents(app, chat_id).await {
            rows.extend(row_from_participant(&agent, root.clone(), now));
        }
    }
    rows
}

/// A fingerprint of the live thread-run participants of every loaded chat: their ids, statuses
/// and declared files. A cached catalog built before one started, changed status or ended is
/// stale; summaries are left out so their wording never forces a rebuild.
pub(super) async fn participants_fingerprint(app: &AppState) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut chat_ids: Vec<String> = app.chat.sessions.read().await.keys().cloned().collect();
    chat_ids.sort();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for chat_id in chat_ids {
        let mut agents = crate::chat::collaboration::runner::live_agents(app, &chat_id).await;
        if agents.is_empty() {
            continue;
        }
        agents.sort_by(|a, b| a.id.cmp(&b.id));
        chat_id.hash(&mut hasher);
        for agent in agents {
            agent.id.hash(&mut hasher);
            agent.status.hash(&mut hasher);
            agent.files.hash(&mut hasher);
        }
    }
    hasher.finish()
}

/// Observations a participant made as its per-turn chats; ones made as the participant id
/// itself were already applied by [`apply_observations`].
fn apply_participant_observations(
    rows: &mut BTreeMap<String, WorkRow>,
    observations: &crate::file_activity::Observations,
) {
    for row in rows
        .values_mut()
        .filter(|row| row.chat_id.is_none() && row.key.id.starts_with(PARTICIPANT_PREFIX))
    {
        let id = row.key.id.clone();
        row.metadata.observed_reads.extend(
            observations
                .reads
                .iter()
                .filter(|read| transient_actor_matches(&id, &read.actor))
                .map(|read| read.path.clone()),
        );
        row.observed_files.extend(
            observations
                .writes
                .iter()
                .filter(|write| {
                    write
                        .actor
                        .as_deref()
                        .is_some_and(|actor| transient_actor_matches(&id, actor))
                })
                .map(|write| write.path.clone()),
        );
        row.observed_files.sort();
        row.observed_files.dedup();
        row.metadata.observed_reads.sort();
        row.metadata.observed_reads.dedup();
    }
}

/// Collect live chat rows without ever awaiting a session lock.
///
/// The outer sessions map is read under its async lock (cheap, never held
/// across work). Each per-session mutex is only `try_lock`ed; a contended
/// session yields a minimal `stale` row so a busy chat cannot stall discovery.
async fn collect_session_rows(
    app: &AppState,
    roots: &ProjectRoots,
    degraded: &mut Vec<String>,
) -> Vec<WorkRow> {
    let sessions: Vec<(String, Arc<tokio::sync::Mutex<ChatSession>>)> = {
        let guard = app.chat.sessions.read().await;
        guard
            .iter()
            .map(|(id, session)| (id.clone(), session.clone()))
            .collect()
    };

    let mut rows = Vec::new();
    let mut contended = 0usize;
    for (_chat_id, session_arc) in sessions {
        match session_arc.try_lock() {
            Ok(mut session) => {
                session.work_catalog_publisher = Arc::downgrade(&app.chat.sessions.1);
                let Some(source) = super::scope::session_source_root(&session) else {
                    continue;
                };
                if roots::project_identity(&source) != roots.project {
                    continue;
                }
                let mut row = row_from_session(&session, roots, false);
                row.updated_at_ms = app.work_views.observation_time(session.last_activity);
                row.metadata.last_activity_at = Some(row.updated_at_ms);
                rows.push(row);
            }
            Err(_) => contended += 1,
        }
    }
    if contended > 0 {
        degraded.push("live source temporarily unavailable".into());
    }
    rows
}

/// Discover all work for the project owning `source_workspace_root`.
///
/// `source_workspace_root: None` resolves the active project (the source
/// checkout behind the active worktree when the engine runs inside one).
pub async fn build_catalog(
    app: &AppState,
    source_workspace_root: Option<&str>,
) -> Result<WorkCatalog, String> {
    build_catalog_for_destination(app, source_workspace_root, false).await
}

pub(super) async fn build_catalog_for_destination(
    app: &AppState,
    source_workspace_root: Option<&str>,
    resolve_history: bool,
) -> Result<WorkCatalog, String> {
    use crate::chat::perf_diagnostics::{self, PerfComponent, PerfOutcome};
    let roots_span = perf_diagnostics::span(PerfComponent::WorkCatalogRoots, None, None);
    let source_root =
        roots::resolve_source_workspace_root(app.gcx.clone(), source_workspace_root).await?;
    let roots = roots::load_project_roots(app.gcx.clone(), source_root).await;
    roots_span.finish(PerfOutcome::Success, None, None, None, None);
    let mut degraded = roots.degraded.clone();

    let mut rows: BTreeMap<String, WorkRow> = BTreeMap::new();

    let history_span = perf_diagnostics::span(PerfComponent::WorkCatalogHistory, None, None);
    for row in super::history::indexed_rows(app, &roots, &mut degraded, resolve_history).await {
        if !resolve_history || row.provenance_complete {
            rows.insert(row.key.to_string(), row);
        }
    }
    history_span.finish(PerfOutcome::Success, None, None, None, None);
    let sources_span = perf_diagnostics::span(PerfComponent::WorkCatalogSources, None, None);
    let board = app.work_boards.snapshot(&roots.source_workspace_root).await;
    if board.health.unavailable {
        degraded.push("board index unavailable".into());
    } else if board.health.degraded() {
        degraded.push("board index reload pending".into());
    }
    for mut row in board.rows {
        if let Some(location) = roots.get(&row.root.id) {
            row.root = location.clone();
        } else {
            row.root.path = None;
        }
        rows.insert(row.key.to_string(), row);
    }
    let session_rows = collect_session_rows(app, &roots, &mut degraded).await;
    let origins: Vec<(String, WorkRootRef)> = session_rows
        .iter()
        .filter_map(|row| Some((row.chat_id.clone()?, row.root.clone())))
        .collect();
    for row in session_rows {
        rows.insert(row.key.to_string(), row);
    }
    for row in collect_participant_rows(app, &origins).await {
        rows.entry(row.key.to_string()).or_insert(row);
    }

    // Background agents come second so they win the dedup for their own key
    // space; a subagent's child chat is folded into the agent row below.
    let agents = app.agents.list_all().await;
    let tickets = app.work_scheduler.snapshot().tickets;
    let mut child_chat_ids: HashSet<String> = HashSet::new();
    for agent in &agents {
        let child_row = agent
            .child_chat_id
            .as_ref()
            .and_then(|id| rows.get(&WorkKey::trajectory(id).to_string()));
        let Some(row) = project_agent(app, agent, &roots, child_row).await else {
            continue;
        };
        if let Some(child) = &agent.child_chat_id {
            child_chat_ids.insert(child.clone());
        }
        rows.insert(row.key.to_string(), row);
    }

    // Dedup: a background agent's child chat is the same unit of work as the
    // agent record, so drop the duplicate trajectory row and keep the agent's
    // richer view. Carry over anything only the live session knew.
    let mut folded: Vec<(String, WorkRow)> = Vec::new();
    for (key, row) in rows.iter() {
        if let Some(chat_id) = &row.chat_id {
            if row.key.runtime == refact_work_core::identity::RuntimeKind::Trajectory
                && child_chat_ids.contains(chat_id)
            {
                folded.push((key.clone(), row.clone()));
            }
        }
    }
    let by_child: HashMap<String, String> = agents
        .iter()
        .filter_map(|agent| {
            agent.child_chat_id.clone().map(|child| {
                (
                    child,
                    WorkKey::background_agent(agent.agent_id.clone()).to_string(),
                )
            })
        })
        .collect();
    for (key, session_row) in folded {
        rows.remove(&key);
        let Some(chat_id) = session_row.chat_id.as_ref() else {
            continue;
        };
        let Some(agent_key) = by_child.get(chat_id) else {
            continue;
        };
        if let Some(agent_row) = rows.get_mut(agent_key) {
            fold_child(agent_row, session_row);
        }
    }

    // Keep only work belonging to this project. Rows whose root resolved to a
    // foreign project (e.g. a chat scoped to another checkout) are excluded.
    let project = roots.project.clone();
    rows.retain(|_, row| row.root.project == project);
    // A thread-run participant is known by its live participant row alone. The per-turn chats
    // its runner acts as (and any trace they leave) are not separate work, and their titles
    // would tell other chats that a thread exists.
    rows.retain(|_, row| {
        !row.chat_id
            .as_deref()
            .is_some_and(crate::chat::collaboration::runner::is_fork)
            && !(row.key.runtime == refact_work_core::identity::RuntimeKind::Trajectory
                && crate::chat::collaboration::runner::is_fork(&row.key.id))
    });

    for ticket in tickets
        .iter()
        .filter(|ticket| ticket.scope.project.as_str() == project)
    {
        rows.entry(ticket.run.work.to_string())
            .or_insert_with(|| WorkRow {
                key: ticket.run.work.clone(),
                metadata: WorkMetadata {
                    run: Some(ticket.run.clone()),
                    freshness: Freshness::Live,
                    ..Default::default()
                },
                kind: if ticket.run.work.runtime == refact_work_core::RuntimeKind::Trajectory {
                    WorkKindTag::BoardAgent
                } else {
                    WorkKindTag::Subagent
                },
                state: WorkStateTag::Queued,
                attention: false,
                title: None,
                summary: None,
                root: roots.project_root(),
                parent_chat_id: None,
                root_chat_id: Some(ticket.scope.root.to_string()),
                chat_id: (ticket.run.work.runtime == refact_work_core::RuntimeKind::Trajectory)
                    .then(|| ticket.run.work.id.clone()),
                model: None,
                current_tool: None,
                declared_files: Vec::new(),
                observed_files: Vec::new(),
                queue_size: 0,
                step_count: 0,
                open_questions: 0,
                updated_at_ms: 0,
                stale: false,
                disclosure: Disclosure::Full,
                provenance_complete: false,
            });
    }
    sources_span.finish(PerfOutcome::Success, None, None, None, None);
    let observations_span =
        perf_diagnostics::span(PerfComponent::WorkCatalogObservations, None, None);
    let observations = crate::file_activity::observations(None);
    apply_observations(&mut rows, &observations);
    apply_participant_observations(&mut rows, &observations);
    observations_span.finish(PerfOutcome::Success, None, None, None, None);

    // Both adapters use the same admission source. A parked runner can still
    // have ExecutingTools as its raw session state; never call that running.
    for row in rows.values_mut() {
        let stale_board =
            row.kind == WorkKindTag::BoardAgent && row.metadata.freshness == Freshness::Stale;
        apply_ticket(row, &tickets);
        if stale_board {
            row.metadata.freshness = Freshness::Stale;
            row.stale = true;
        }
    }

    // Work this engine does not own is only as live as the engine that could be
    // running it. Without presence data nothing is claimed either way.
    if let Some(liveness) = super::presence::project_liveness(&project) {
        for row in rows.values_mut() {
            if row.metadata.freshness != Freshness::Live {
                row.metadata.freshness =
                    super::presence::apply_to_freshness(row.metadata.freshness.clone(), liveness);
            }
        }
    }

    Ok(WorkCatalog {
        project,
        roots,
        rows,
        child_agents: agents
            .iter()
            .filter_map(|agent| {
                agent
                    .child_chat_id
                    .clone()
                    .map(|id| (id, agent.agent_id.clone()))
            })
            .collect(),
        degraded,
        board_index_degraded: board.health.degraded(),
        board_index_pending: board.health.reload_pending(),
    })
}

async fn project_agent(
    app: &AppState,
    agent: &BackgroundAgent,
    roots: &ProjectRoots,
    child: Option<&WorkRow>,
) -> Option<WorkRow> {
    let owned_scope = app.agent_executions.saved_scope(&agent.agent_id);
    let in_scope = owned_scope
        .as_ref()
        .is_some_and(|source| roots::project_identity(source) == roots.project)
        || child.is_some()
        || agent
            .worktree_id
            .as_ref()
            .is_some_and(|id| roots.get(id).is_some());
    if !in_scope {
        return None;
    }
    let mut row = row_from_agent(agent, roots);
    if let Some(child) = child {
        row.root = child.root.clone();
    }
    let live = app.agents.has_runtime(&agent.agent_id).await;
    if !live && !row.state.is_terminal() {
        row.state = WorkStateTag::Interrupted;
        row.stale = true;
    }
    row.metadata.freshness = if live {
        Freshness::Live
    } else if now_ms().saturating_sub(row.updated_at_ms)
        <= crate::file_activity::settings()
            .recent_window_secs
            .saturating_mul(1000)
    {
        Freshness::Recent
    } else {
        Freshness::Stale
    };
    Some(row)
}

fn fold_child(agent: &mut WorkRow, child: WorkRow) {
    if agent.queue_size == 0 {
        agent.queue_size = child.queue_size;
    }
    if agent.title.is_none() {
        agent.title = child.title;
    }
    agent.stale |= child.stale;
    agent.provenance_complete = child.provenance_complete;
}

pub(super) fn apply_ticket(
    row: &mut WorkRow,
    tickets: &[refact_work_core::scheduler::TicketSnapshot],
) {
    if let Some(ticket) = tickets.iter().find(|t| t.run.work == row.key) {
        row.metadata.run = Some(ticket.run.clone());
        row.metadata.priority = Some(ticket.priority);
        row.metadata.freshness = Freshness::Live;
        row.stale = false;
        row.root_chat_id = Some(ticket.scope.root.to_string());
        if !matches!(
            row.state,
            WorkStateTag::WaitingApproval | WorkStateTag::Interrupted
        ) {
            row.state = match ticket.state {
                refact_work_core::TicketState::Reserved
                | refact_work_core::TicketState::Pending => WorkStateTag::Queued,
                refact_work_core::TicketState::Parked | refact_work_core::TicketState::Evicted => {
                    WorkStateTag::Parked
                }
                refact_work_core::TicketState::Active => WorkStateTag::Running,
            };
        }
    }
}

fn apply_observations(
    rows: &mut BTreeMap<String, WorkRow>,
    observations: &crate::file_activity::Observations,
) {
    let mut reads: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut writes: HashMap<&str, Vec<&str>> = HashMap::new();
    for read in &observations.reads {
        reads
            .entry(read.actor.as_str())
            .or_default()
            .push(&read.path);
    }
    for write in &observations.writes {
        if let Some(actor) = write.actor.as_deref() {
            writes.entry(actor).or_default().push(&write.path);
        }
    }
    for row in rows.values_mut() {
        let actor = row.chat_id.as_deref().unwrap_or(&row.key.id);
        row.metadata.observed_reads = reads
            .get(actor)
            .into_iter()
            .flatten()
            .map(|path| (*path).to_owned())
            .collect();
        row.observed_files.extend(
            writes
                .get(actor)
                .into_iter()
                .flatten()
                .map(|path| (*path).to_owned()),
        );
        row.observed_files.sort();
        row.observed_files.dedup();
        row.metadata.observed_reads.sort();
        row.metadata.observed_reads.dedup();
    }
}

impl WorkCatalog {
    pub(super) async fn refresh_session(
        &mut self,
        app: &AppState,
        id: &str,
        row: Option<WorkRow>,
        tickets: &[refact_work_core::scheduler::TicketSnapshot],
    ) -> Result<(), super::error::WorkError> {
        let key = WorkKey::trajectory(id).to_string();
        if let Some(agent_id) = self.child_agents.get(id) {
            let agent = app
                .agents
                .get_any(agent_id)
                .await
                .map_err(|_| super::error::WorkError::unavailable())?;
            let agent_key = WorkKey::background_agent(agent_id).to_string();
            if let Some(mut agent_row) = project_agent(app, &agent, &self.roots, row.as_ref()).await
            {
                if let Some(child) = row {
                    fold_child(&mut agent_row, child);
                }
                if let Some(previous) = self.rows.get(&agent_key) {
                    agent_row.observed_files = previous.observed_files.clone();
                    agent_row.metadata.observed_reads = previous.metadata.observed_reads.clone();
                }
                apply_ticket(&mut agent_row, tickets);
                if let Some(liveness) = super::presence::project_liveness(&self.project) {
                    if agent_row.metadata.freshness != Freshness::Live {
                        agent_row.metadata.freshness = super::presence::apply_to_freshness(
                            agent_row.metadata.freshness.clone(),
                            liveness,
                        );
                    }
                }
                if agent_row.root.project == self.project {
                    self.rows.insert(agent_key, agent_row);
                } else {
                    self.rows.remove(&agent_key);
                }
            } else {
                self.rows.remove(&agent_key);
            }
        } else if let Some(mut row) = row {
            if let Some(previous) = self.rows.get(&key) {
                row.observed_files = previous.observed_files.clone();
                row.metadata.observed_reads = previous.metadata.observed_reads.clone();
            }
            apply_ticket(&mut row, tickets);
            self.rows.insert(key, row);
        } else {
            self.rows.remove(&key);
        }
        Ok(())
    }

    pub fn retain_visible(&mut self, rows: Vec<WorkRow>) {
        self.rows = rows
            .into_iter()
            .map(|row| (row.key.to_string(), row))
            .collect();
    }
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn get(&self, key: &str) -> Option<&WorkRow> {
        self.rows.get(key)
    }

    /// Look a row up by a caller-supplied id, accepting either a fully
    /// qualified `runtime:id` key or a bare chat/agent id.
    pub fn find(&self, id: &str) -> Option<&WorkRow> {
        if let Some(row) = self.rows.get(id) {
            return Some(row);
        }
        self.rows
            .values()
            .find(|row| row.key.id == id || row.chat_id.as_deref() == Some(id))
    }

    pub fn all_rows(&self) -> Vec<WorkRow> {
        self.rows.values().cloned().collect()
    }

    /// Rows sorted into presentation order.
    pub fn sorted_rows(&self) -> Vec<WorkRow> {
        let mut rows = self.all_rows();
        rows.sort_by_key(|row| row.sort_key());
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::types::ChatSession;

    fn apply_observations_reference(
        rows: &mut BTreeMap<String, WorkRow>,
        observations: &crate::file_activity::Observations,
    ) {
        for row in rows.values_mut() {
            let actor = row.chat_id.as_deref().unwrap_or(&row.key.id);
            row.metadata.observed_reads = observations
                .reads
                .iter()
                .filter(|read| read.actor == actor)
                .map(|read| read.path.clone())
                .collect();
            row.observed_files.extend(
                observations
                    .writes
                    .iter()
                    .filter(|write| write.actor.as_deref() == Some(actor))
                    .map(|write| write.path.clone()),
            );
            row.observed_files.sort();
            row.observed_files.dedup();
            row.metadata.observed_reads.sort();
            row.metadata.observed_reads.dedup();
        }
    }

    fn observation_row(id: &str, chat_id: Option<&str>) -> WorkRow {
        WorkRow {
            key: WorkKey::background_agent(id),
            metadata: WorkMetadata {
                observed_reads: vec!["/old/read".into()],
                source_revision: 37,
                ..Default::default()
            },
            kind: WorkKindTag::Subagent,
            state: WorkStateTag::Completed,
            attention: false,
            title: Some("unchanged title".into()),
            summary: None,
            root: roots::project_root_ref(std::path::Path::new("/project")),
            parent_chat_id: None,
            root_chat_id: None,
            chat_id: chat_id.map(str::to_owned),
            model: None,
            current_tool: None,
            declared_files: vec!["/declared".into()],
            observed_files: vec!["/old/write".into(), "/old/write".into()],
            queue_size: 2,
            step_count: 3,
            open_questions: 0,
            updated_at_ms: 123,
            stale: true,
            disclosure: Disclosure::Full,
            provenance_complete: true,
        }
    }

    fn read_observation(actor: &str, path: &str) -> crate::file_activity::ReadObservation {
        crate::file_activity::ReadObservation {
            actor: actor.into(),
            key: path.into(),
            path: path.into(),
            alias: None,
            line1: 1,
            line2: 1,
            total_lines: 1,
            whole: true,
            partial_reason: None,
            bytes: 1,
            digest: "digest".into(),
            at_ms: 1,
            required_text: None,
        }
    }

    fn write_observation(
        actor: Option<&str>,
        path: &str,
    ) -> crate::file_activity::WriteObservation {
        crate::file_activity::WriteObservation {
            actor: actor.map(str::to_owned),
            key: path.into(),
            path: path.into(),
            alias: None,
            kind: crate::file_activity::WriteKind::Modified,
            tool: "test".into(),
            attributed: actor.is_some(),
            bytes_after: None,
            digest_after: None,
            at_ms: 1,
        }
    }

    #[test]
    fn indexed_observations_match_nested_reference_exactly() {
        let mut rows: BTreeMap<_, _> = [
            observation_row("override", Some("shared")),
            observation_row("repeated", Some("shared")),
            observation_row("fallback", None),
            observation_row("unmatched", None),
            observation_row("empty", Some("")),
        ]
        .into_iter()
        .map(|row| (row.key.to_string(), row))
        .collect();
        let observations = crate::file_activity::Observations {
            reads: [
                ("shared", "/outside/project/z"),
                ("shared", "/a"),
                ("shared", "/a"),
                ("fallback", "/fallback/read"),
                ("override", "/must/not/match"),
                ("foreign", "/foreign/read"),
                ("", "/empty/read"),
            ]
            .into_iter()
            .map(|(actor, path)| read_observation(actor, path))
            .collect(),
            writes: [
                (Some("shared"), "/outside/project/write"),
                (Some("shared"), "/a"),
                (Some("shared"), "/a"),
                (Some("shared"), "/old/write"),
                (Some("fallback"), "/fallback/write"),
                (Some("override"), "/must/not/match"),
                (Some("foreign"), "/foreign/write"),
                (None, "/actorless/write"),
                (Some(""), "/empty/write"),
            ]
            .into_iter()
            .map(|(actor, path)| write_observation(actor, path))
            .collect(),
            ..Default::default()
        };
        let mut expected = rows.clone();
        apply_observations_reference(&mut expected, &observations);
        apply_observations(&mut rows, &observations);
        assert_eq!(rows, expected);
        let shared = &rows[&WorkKey::background_agent("override").to_string()];
        assert_eq!(shared.metadata.observed_reads, ["/a", "/outside/project/z"]);
        assert_eq!(
            shared.observed_files,
            ["/a", "/old/write", "/outside/project/write"]
        );
        let unmatched = &rows[&WorkKey::background_agent("unmatched").to_string()];
        assert!(unmatched.metadata.observed_reads.is_empty());
        assert_eq!(unmatched.observed_files, ["/old/write"]);
        apply_observations(&mut rows, &crate::file_activity::Observations::default());
        apply_observations_reference(
            &mut expected,
            &crate::file_activity::Observations::default(),
        );
        assert_eq!(rows, expected);
    }

    #[cfg(feature = "perf-tests")]
    #[test]
    #[ignore]
    fn observation_join_scale_benchmark() {
        fn cpu_ticks() -> Option<u64> {
            let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
            let fields: Vec<_> = stat.rsplit_once(')')?.1.split_whitespace().collect();
            Some(fields.get(11)?.parse::<u64>().ok()? + fields.get(12)?.parse::<u64>().ok()?)
        }
        let rows: BTreeMap<_, _> = (0..12_000)
            .map(|i| {
                let row = observation_row(&format!("row-{i}"), None);
                (row.key.to_string(), row)
            })
            .collect();
        let actor = |i: usize| {
            if i % 1024 == 0 {
                format!("row-{}", i % 12_000)
            } else {
                format!("foreign-{}", i % 256)
            }
        };
        let observations = crate::file_activity::Observations {
            reads: (0..16_384)
                .map(|i| read_observation(&actor(i), &format!("/outside/read-{i}")))
                .collect(),
            writes: (0..65_536)
                .map(|i| write_observation(Some(&actor(i)), &format!("/outside/write-{i}")))
                .collect(),
            ..Default::default()
        };
        let mut indexed = rows.clone();
        let mut reference = rows;
        let cpu_start = cpu_ticks();
        let start = std::time::Instant::now();
        apply_observations(&mut indexed, &observations);
        let indexed_wall = start.elapsed();
        let indexed_cpu = cpu_ticks().zip(cpu_start).map(|(end, start)| end - start);
        let cpu_start = cpu_ticks();
        let start = std::time::Instant::now();
        apply_observations_reference(&mut reference, &observations);
        let reference_wall = start.elapsed();
        let reference_cpu = cpu_ticks().zip(cpu_start).map(|(end, start)| end - start);
        eprintln!(
            "observation join rows=12000 reads=16384 writes=65536 reference_actor_comparisons={} indexed_wall={indexed_wall:?} indexed_cpu_ticks={indexed_cpu:?} reference_wall={reference_wall:?} reference_cpu_ticks={reference_cpu:?}",
            12_000u64 * (16_384 + 65_536)
        );
        assert_eq!(indexed, reference);
    }

    #[tokio::test]
    async fn interrupted_session_is_recoverable_and_requires_attention() {
        let project =
            tempfile::tempdir_in(dunce::canonicalize(std::env::temp_dir()).unwrap()).unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![project.path().into()];
        let roots = roots::load_project_roots(gcx.clone(), project.path().into()).await;
        let app = AppState::from_gcx(gcx).await;
        let mut session = ChatSession::new("interrupted".into());
        session.work_project_root = Some(project.path().into());
        session.runtime.state = crate::chat::types::SessionState::Interrupted;
        let row = row_from_session(&session, &roots, false);
        assert_eq!(row.state, WorkStateTag::Interrupted);
        assert!(row.attention);
        app.chat.sessions.write().await.insert(
            "interrupted".into(),
            Arc::new(tokio::sync::Mutex::new(session)),
        );
        let ticket = app
            .work_scheduler
            .reserve(refact_work_core::AdmissionRequest::new(
                WorkKey::trajectory("interrupted").run(1),
                refact_work_core::WorkScope::single(roots.project.clone()),
            ))
            .unwrap();
        let permit = ticket.acquire().await.unwrap();
        let catalog = build_catalog(&app, None).await.unwrap();
        let row = catalog.find("interrupted").unwrap();
        assert_eq!(row.state, WorkStateTag::Interrupted);
        assert!(row.attention);
        assert!(row.metadata.run.is_some());
        let _parked = permit.park().unwrap();
        let catalog = build_catalog(&app, None).await.unwrap();
        let row = catalog.find("interrupted").unwrap();
        assert_eq!(row.state, WorkStateTag::Interrupted);
        assert!(row.attention);
    }

    #[tokio::test]
    async fn unbound_and_foreign_sessions_are_not_adopted_by_selected_project() {
        let project =
            tempfile::tempdir_in(dunce::canonicalize(std::env::temp_dir()).unwrap()).unwrap();
        let foreign = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![project.path().into()];
        let app = AppState::from_gcx(gcx).await;
        for (id, source) in [
            ("local", Some(project.path().to_path_buf())),
            ("foreign", Some(foreign.path().to_path_buf())),
            ("unknown", None),
        ] {
            let mut session = ChatSession::new(id.into());
            session.work_project_root = source;
            app.chat
                .sessions
                .write()
                .await
                .insert(id.into(), Arc::new(tokio::sync::Mutex::new(session)));
        }
        let catalog = build_catalog(&app, None).await.unwrap();
        assert_eq!(catalog.len(), 1);
        assert!(catalog.find("local").is_some());
        assert!(catalog.find("foreign").is_none());
        assert!(catalog.find("unknown").is_none());
    }

    #[tokio::test]
    async fn thread_run_turn_chats_are_not_separate_work() {
        let project =
            tempfile::tempdir_in(dunce::canonicalize(std::env::temp_dir()).unwrap()).unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![project.path().into()];
        let app = AppState::from_gcx(gcx).await;
        for id in ["ordinary", "collab-run-1-p0-t1"] {
            let mut session = ChatSession::new(id.into());
            session.work_project_root = Some(project.path().into());
            session.thread.title = "Thread run · model #1".into();
            app.chat
                .sessions
                .write()
                .await
                .insert(id.into(), Arc::new(tokio::sync::Mutex::new(session)));
        }
        let catalog = build_catalog(&app, None).await.unwrap();
        assert!(catalog.find("ordinary").is_some());
        assert!(catalog.find("collab-run-1-p0-t1").is_none());
        assert_eq!(catalog.len(), 1);
    }

    fn participant(id: &str, status: &str) -> crate::chat::collaboration::Agent {
        crate::chat::collaboration::Agent {
            id: id.into(),
            name: "fern-27\n".into(),
            kind: "agent".into(),
            status: status.into(),
            summary: Some(format!("inspecting\teval.py {}", "x".repeat(400))),
            files: Some(vec!["src/eval.py".into(), " ".into(), "src/eval.py".into()]),
        }
    }

    #[test]
    fn participant_rows_carry_only_bounded_runner_fields_and_no_thread_linkage() {
        let root = roots::project_root_ref(std::path::Path::new("/project"));
        let row = row_from_participant(&participant("collab:run-1:p0", "waiting"), root.clone(), 5)
            .unwrap();
        assert_eq!(row.key, WorkKey::background_agent("collab:run-1:p0"));
        assert_eq!(row.kind, WorkKindTag::Subagent);
        assert_eq!(row.state, WorkStateTag::WaitingApproval);
        assert!(row.attention);
        assert_eq!(row.title.as_deref(), Some("fern-27"));
        let summary = row.summary.as_deref().unwrap();
        assert!(summary.starts_with("inspecting eval.py x"));
        assert_eq!(summary.chars().count(), PARTICIPANT_MAX_SUMMARY_CHARS);
        assert_eq!(row.declared_files, vec!["src/eval.py".to_owned()]);
        assert_eq!(row.root, root);
        assert!(row.parent_chat_id.is_none());
        assert!(row.root_chat_id.is_none());
        assert!(row.chat_id.is_none());
        assert_eq!(row.metadata.freshness, Freshness::Live);
        for (status, state) in [
            ("running", WorkStateTag::Running),
            ("completed", WorkStateTag::Completed),
            ("limited", WorkStateTag::Completed),
            ("cancelled", WorkStateTag::Cancelled),
            ("failed", WorkStateTag::Failed),
            ("mystery", WorkStateTag::Unknown),
        ] {
            assert_eq!(
                row_from_participant(&participant("collab:r:p1", status), root.clone(), 5)
                    .unwrap()
                    .state,
                state
            );
        }
        let mut tooling = participant("collab:r:p4", "running");
        tooling.summary = Some("thread fork \u{00B7} update_textdoc".into());
        let tooling = row_from_participant(&tooling, root.clone(), 5).unwrap();
        assert_eq!(tooling.current_tool.as_deref(), Some("update_textdoc"));
        assert_eq!(tooling.summary.as_deref(), Some("update_textdoc"));
        assert!(row.current_tool.is_none(), "free text is never a tool name");
        for (summary, expected) in [
            (
                "thread fork \u{00B7} cat src/eval.py",
                Some("cat src/eval.py"),
            ),
            ("thread fork", None),
            (
                "thread forking is not a label",
                Some("thread forking is not a label"),
            ),
        ] {
            let mut labelled = participant("collab:r:p3", "running");
            labelled.summary = Some(summary.into());
            assert_eq!(
                row_from_participant(&labelled, root.clone(), 5)
                    .unwrap()
                    .summary
                    .as_deref(),
                expected
            );
        }
        let mut unnamed = participant("collab:r:p2", "running");
        unnamed.name = " ".into();
        unnamed.summary = None;
        let row = row_from_participant(&unnamed, root.clone(), 5).unwrap();
        assert_eq!(row.title.as_deref(), Some("agent"));
        assert!(row.summary.is_none());
        assert!(row_from_participant(&participant("", "running"), root.clone(), 5).is_none());
        assert!(row_from_participant(&participant("a\nb", "running"), root, 5).is_none());
    }

    #[test]
    fn participants_match_only_their_own_turn_chats() {
        assert!(transient_actor_matches(
            "collab:run-1:p0",
            "collab-run-1-p0-t0"
        ));
        assert!(transient_actor_matches(
            "collab:run-1:p0",
            "collab-run-1-p0-t42"
        ));
        assert!(!transient_actor_matches(
            "collab:run-1:p0",
            "collab-run-1-p0-t"
        ));
        assert!(!transient_actor_matches(
            "collab:run-1:p0",
            "collab-run-1-p01-t1"
        ));
        assert!(!transient_actor_matches(
            "collab:run-1:p0",
            "collab-run-2-p0-t1"
        ));
        assert!(!transient_actor_matches(
            "collab:run-1:p0",
            "collab:run-1:p0"
        ));
        assert!(!transient_actor_matches(
            "collab:run-1:px",
            "collab-run-1-px-t1"
        ));
        assert!(!transient_actor_matches("chat-1", "collab-chat-1-t1"));
        assert!(!transient_actor_matches("collab::p0", "collab--p0-t1"));
    }

    #[test]
    fn participant_observations_join_its_turn_chats_without_touching_other_rows() {
        let mut row = observation_row("collab:run-1:p0", None);
        row.metadata.observed_reads.clear();
        row.observed_files.clear();
        let mut rows: BTreeMap<_, _> = [row, observation_row("unrelated", Some("chat"))]
            .into_iter()
            .map(|row| (row.key.to_string(), row))
            .collect();
        let before_unrelated = rows[&WorkKey::background_agent("unrelated").to_string()].clone();
        let observations = crate::file_activity::Observations {
            reads: vec![
                read_observation("collab-run-1-p0-t2", "/a"),
                read_observation("collab-run-1-p1-t2", "/other"),
            ],
            writes: vec![
                write_observation(Some("collab-run-1-p0-t3"), "/b"),
                write_observation(Some("collab-run-1-p0-t4"), "/b"),
                write_observation(Some("collab-run-1-p1-t3"), "/c"),
            ],
            ..Default::default()
        };
        apply_participant_observations(&mut rows, &observations);
        let joined = &rows[&WorkKey::background_agent("collab:run-1:p0").to_string()];
        assert_eq!(joined.metadata.observed_reads, ["/a"]);
        assert_eq!(joined.observed_files, ["/b"]);
        assert_eq!(
            rows[&WorkKey::background_agent("unrelated").to_string()],
            before_unrelated
        );
    }
}
