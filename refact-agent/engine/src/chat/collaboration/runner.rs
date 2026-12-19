//! Thread runs: tool-enabled forks that answer a question asked in a
//! discussion thread, without waking, prompting or escalating to the main chat.
//!
//! * The store calls [`freeze`] under its history guard just before it commits
//!   an Ask, then [`start`] after the commit (locks released). A run sees the
//!   main conversation as committed at submission plus the thread through the
//!   question; nothing later.
//! * Every participant turn is a stateless subchat (`crate::subchat::run_subchat`)
//!   in the same checkout, with the main chat's mode, model settings, tool
//!   ceiling and approval flags, no parent, no goal and no background agent
//!   identity — so no parent route, wake, completion report or replay exists.
//! * Only the exact final assistant message without tool calls is published, as
//!   one reply per contribution, through `update_run` (which refuses terminal
//!   runs: a cancelled run can never receive a stale answer).
//! * Required tool approvals are routed to the run record (thread + the
//!   requester's inbox), answered by the owner or an eligible member after an
//!   atomic takeover in the store ([`control`]).
//! * Every run holds a durable OS lease file while it may have effects;
//!   [`recover`] only marks runs interrupted whose lease nobody holds.

mod approval;
mod context;
mod drive;
mod exec;
mod lease;
pub mod protocol;
mod registry;
#[cfg(test)]
mod tests;

use std::sync::Arc;
use std::time::Duration;

use crate::app_state::AppState;
use crate::call_validation::ChatMessage;
use crate::chat::collaboration as collab;
use crate::chat::collaboration::types::{
    run_status_terminal, Actor, Agent, Run, Thread, DEFAULT_TURN_CAP, MAX_TURN_CAP, RUN_COMPLETED,
    RUN_FAILED, RUN_LIMITED, RUN_RUNNING,
};
use crate::chat::types::ThreadParams;

pub use approval::thread_approval;
pub use context::{freeze, Frozen};

use registry::{ApprovalChange, RunChange, RunControl};

const WATCH_INTERVAL: Duration = Duration::from_secs(5);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);
const SHUTDOWN_COMMIT: Duration = Duration::from_secs(3);
/// A run younger than this may still be between its commit and `start` in
/// another engine; recovery checks it again after the grace period.
const RECOVER_GRACE_MS: u64 = 30_000;
const INBOX_LIMIT: usize = 64;
const INTERRUPTED_RESTART: &str = "Interrupted: the engine running this thread run stopped. Tool side effects made before the interruption are not undone and may be partial; review the checkout before asking again.";
const INTERRUPTED_SHUTDOWN: &str = "Interrupted by engine shutdown. Tool side effects made before the interruption are not undone and may be partial; review the checkout before asking again.";

pub(crate) fn now_ms() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}

/// Whether `chat_id` has the reserved shape of a fork chat id
/// (`collab-<run>-p<i>-t<n>`), live or stale. Identity is only conferred by
/// [`participant`] / [`bound_chat`] for live forks.
pub fn is_fork(chat_id: &str) -> bool {
    let Some(rest) = chat_id.strip_prefix(protocol::FORK_CHAT_PREFIX) else {
        return false;
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let Some((head, turn)) = rest.rsplit_once("-t") else {
        return false;
    };
    let Some((run, participant)) = head.rsplit_once("-p") else {
        return false;
    };
    !run.is_empty() && digits(participant) && digits(turn)
}

/// Whether a run of this process is live (started and not yet ended).
pub fn is_active(run_id: &str) -> bool {
    registry::with(|r| r.runs.contains_key(run_id))
}

fn is_named(run: &Run) -> bool {
    run.models
        .iter()
        .any(|model| model.starts_with(protocol::NAMED_MODEL_PREFIX))
}

/// Origin chat and participant actor of a live fork chat of this app.
pub async fn bound_chat(app: &AppState, chat_id: &str) -> Option<(String, Actor)> {
    let key = registry::app_key(app);
    registry::with(|r| {
        r.fork(key, chat_id)
            .map(|(entry, p)| (entry.chat_id.clone(), entry.slots[p].actor.clone()))
    })
}

/// `(origin chat id, run id, actor)` of a live participant, by its current
/// fork chat id or by its stable actor id (`collab:<run>:p<i>`).
pub async fn participant(app: &AppState, id: &str) -> Option<(String, String, Actor)> {
    let key = registry::app_key(app);
    registry::with(|r| {
        r.participant(key, id).map(|(entry, p)| {
            (
                entry.chat_id.clone(),
                entry.run_id.clone(),
                entry.slots[p].actor.clone(),
            )
        })
    })
}

/// Live participants of runs asked in `chat_id`: status, current tool and
/// files touched; never thread text.
pub async fn live_agents(app: &AppState, chat_id: &str) -> Vec<Agent> {
    let key = registry::app_key(app);
    registry::with(|r| {
        r.runs
            .values()
            .filter(|entry| {
                entry.app_key == key && entry.chat_id == chat_id && !entry.control.aborted()
            })
            .flat_map(registry::agents_of)
            .collect()
    })
}

/// Queue addressed mail for a live participant; it reaches the model at the
/// participant's next closed tool window (across its discussion turns).
pub async fn deliver_mail(
    app: &AppState,
    participant_id: &str,
    message: ChatMessage,
) -> Result<(), String> {
    let key = registry::app_key(app);
    registry::with(|r| {
        let (entry, p) = r
            .participant(key, participant_id)
            .ok_or_else(|| format!("{participant_id} is not a live thread participant"))?;
        if entry.control.aborted() {
            return Err(format!("{participant_id} has stopped"));
        }
        let slot = &mut entry.slots[p];
        if !matches!(
            slot.status.as_str(),
            "running" | "waiting" | "idle" | "pending"
        ) {
            return Err(format!("{participant_id} has finished"));
        }
        if slot.inbox.len() >= INBOX_LIMIT {
            return Err(format!("{participant_id} has too much undelivered mail"));
        }
        slot.inbox.push_back(message);
        Ok(())
    })
}

/// Mail queued for the participant whose live fork is `chat_id`.
pub fn boundary_inbox(app: &AppState, chat_id: &str) -> Vec<ChatMessage> {
    if !is_fork(chat_id) {
        return Vec::new();
    }
    let key = registry::app_key(app);
    registry::with(|r| {
        r.fork(key, chat_id)
            .map(|(entry, p)| entry.slots[p].inbox.drain(..).collect())
            .unwrap_or_default()
    })
}

/// Narrow a fork's provider/tool thread to the main chat's frozen tool-family
/// authority; never widens. Stale fork ids get no MCP or skill tools.
pub fn constrain_fork_thread(app: &AppState, chat_id: &str, thread: &mut ThreadParams) {
    if !is_fork(chat_id) {
        return;
    }
    let key = registry::app_key(app);
    let main = registry::with(|r| {
        r.fork(key, chat_id)
            .and_then(|(entry, _)| entry.main_thread.clone())
    });
    match main {
        Some(main) => {
            thread.allow_mcp_tools &= main.allow_mcp_tools;
            thread.allow_skills_tools &= main.allow_skills_tools;
            thread.code_mode_enabled = main.code_mode_enabled;
            thread.include_project_info = main.include_project_info;
            thread.autonomous_no_confirm &= main.autonomous_no_confirm;
            thread.auto_approve_editing_tools &= main.auto_approve_editing_tools;
            thread.auto_approve_dangerous_commands &= main.auto_approve_dangerous_commands;
        }
        None => {
            thread.allow_mcp_tools = false;
            thread.allow_skills_tools = false;
            thread.autonomous_no_confirm = false;
            thread.auto_approve_editing_tools = false;
            thread.auto_approve_dangerous_commands = false;
        }
    }
}

/// The Python workspace of a live fork turn (where its artifacts are).
pub async fn fork_workspace(
    app: &AppState,
    fork_chat_id: &str,
) -> Result<crate::python_tool::workspace::PythonWorkspace, String> {
    let key = registry::app_key(app);
    let config = registry::with(|r| {
        r.fork(key, fork_chat_id)?;
        r.fork_configs.get(fork_chat_id).cloned()
    })
    .ok_or_else(|| format!("{fork_chat_id} is not a live thread fork"))?;
    crate::subchat::stateless_python_workspace(app, &config).await
}

fn failed(detail: impl Into<String>) -> RunChange {
    RunChange {
        status: Some(RUN_FAILED.into()),
        detail: Some(Some(detail.into())),
        approval: ApprovalChange::Clear,
        ..Default::default()
    }
}

fn track(app: &AppState, task: tokio::task::JoinHandle<()>) {
    let key = registry::app_key(app);
    registry::with(|r| {
        r.tasks.retain(|(_, handle)| !handle.is_finished());
        r.tasks.push((key, task));
    });
}

/// Start an Ask that the store has persisted (question reply with `run_id`,
/// run `running`). `frozen` is the snapshot taken by [`freeze`] inside the
/// ask transaction; `None` only for a request to an existing agent
/// (`cmd.agent_id`). An error means nothing was started; the store records it
/// on the run ("Could not start: …").
pub async fn start(
    app: &AppState,
    chat_id: &str,
    actor: &Actor,
    run: Run,
    thread: Thread,
    cmd: serde_json::Value,
    frozen: Option<Frozen>,
) -> Result<(), String> {
    start_inner(app, chat_id, actor, run, thread, &cmd, frozen).await
}

async fn start_inner(
    app: &AppState,
    chat_id: &str,
    actor: &Actor,
    run: Run,
    mut thread: Thread,
    cmd: &serde_json::Value,
    frozen: Option<Frozen>,
) -> Result<(), String> {
    if run.id.is_empty() {
        return Err("the run has no id".into());
    }
    if run_status_terminal(&run.status) {
        return Err(format!("the run is already {}", run.status));
    }
    if run.thread_id != thread.id {
        return Err("the run does not belong to this thread".into());
    }
    if run.requester_id != actor.id {
        return Err("only the person who asked can start this run".into());
    }
    let question_at = thread
        .replies
        .iter()
        .position(|reply| reply.id == run.question_id)
        .ok_or("the question of this run is not in its thread")?;
    if thread.replies[question_at].run_id.as_deref() != Some(run.id.as_str()) {
        return Err("the question is not linked to this run".into());
    }
    // The thread through the question; later replies never reach the run.
    thread.replies.truncate(question_at + 1);
    let named = cmd
        .get("agent_id")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty());
    if let Some(agent_id) = named {
        return start_named(app, chat_id, actor, run, thread, agent_id).await;
    }
    let frozen =
        frozen.ok_or("the main conversation was not frozen when the question was submitted")?;
    if frozen.chat_id != chat_id {
        return Err("the frozen conversation belongs to another chat".into());
    }
    if !frozen.has_message(&thread.message_id) {
        return Err("the anchored message is not part of the committed conversation".into());
    }
    let mut models: Vec<String> = run
        .models
        .iter()
        .map(|model| model.trim().to_string())
        .filter(|model| !model.is_empty())
        .collect();
    if models
        .iter()
        .any(|model| model.starts_with(protocol::NAMED_MODEL_PREFIX))
    {
        return Err(
            "`agent:` entries are not models; ask an existing agent through agent_id".into(),
        );
    }
    if models.is_empty() {
        models.push(frozen.model().to_string());
    }
    if models.len() > protocol::MAX_PARTICIPANTS {
        return Err(format!(
            "at most {} participants can answer one question",
            protocol::MAX_PARTICIPANTS
        ));
    }
    let mode = protocol::normalize_mode(&run.mode)
        .ok_or_else(|| format!("unknown run mode `{}`", run.mode))?
        .to_string();
    let turn_cap = match run.turn_cap {
        0 => DEFAULT_TURN_CAP,
        cap => cap.min(MAX_TURN_CAP),
    };
    let caps = crate::global_context::try_load_caps_quickly_if_not_present(app.gcx.clone(), 0)
        .await
        .map_err(|error| format!("models are unavailable: {:?}", error))?;
    let specs = models
        .iter()
        .map(|model| exec::ModelSpec::resolve(caps.clone(), &frozen, model))
        .collect::<Result<Vec<_>, _>>()?;
    let question = thread.replies[question_at].clone();
    let actors: Vec<Actor> = specs
        .iter()
        .enumerate()
        .map(|(i, spec)| drive::participant_actor(&run.id, i, spec.id()))
        .collect();
    let mut seats = Vec::new();
    let mut notes = Vec::new();
    for (i, spec) in specs.iter().enumerate() {
        let (mut base, model_notes) = context::fork_history(app, &frozen, &spec.record.base)?;
        let brief = context::brief(
            &base,
            &thread,
            &question,
            &actors[i].name,
            specs.len(),
            &mode,
        );
        base.push(brief);
        let estimate = context::estimate_tokens(app, spec.id(), &base);
        if estimate > spec.input_budget() {
            return Err(format!(
                "The question's context (about {estimate} tokens: the main conversation through submission plus the thread) does not fit {} (input budget {} tokens). Compact the main chat or ask a model with a larger context window.",
                spec.id(),
                spec.input_budget()
            ));
        }
        for note in model_notes {
            if !notes.contains(&note) {
                notes.push(note);
            }
        }
        seats.push(drive::Seat {
            actor: actors[i].clone(),
            model: spec.id().to_string(),
            base,
        });
    }
    // The durable lease exists before any effect of the run; the first effect
    // (the commit below) re-reads the record and refuses a terminal run.
    let lease =
        lease::try_acquire(app, &run.id)?.ok_or("this run is already owned by a live engine")?;
    let control = RunControl::default();
    let key = registry::app_key(app);
    let backend: Arc<dyn registry::Backend> =
        Arc::new(exec::SharedForkBackend(Arc::new(exec::ForkBackend {
            app: app.clone(),
            app_key: key,
            chat_id: chat_id.to_string(),
            run_id: run.id.clone(),
            requester: actor.clone(),
            frozen: frozen.clone(),
            models: specs.clone(),
            actors: actors.clone(),
            control: control.clone(),
        })));
    let detail = (!notes.is_empty()).then(|| format!("Context: {}.", notes.join("; ")));
    backend
        .commit(RunChange {
            status: Some(RUN_RUNNING.into()),
            models: Some(specs.iter().map(|spec| spec.id().to_string()).collect()),
            mode: Some(mode.clone()),
            turn_cap: Some(turn_cap),
            detail: Some(detail),
            ..Default::default()
        })
        .await?;
    let registered = registry::with(|r| {
        if r.runs.contains_key(&run.id) {
            return false;
        }
        r.runs.insert(
            run.id.clone(),
            registry::Entry {
                app_key: key,
                chat_id: chat_id.to_string(),
                run_id: run.id.clone(),
                requester_id: actor.id.clone(),
                control: control.clone(),
                backend: backend.clone(),
                main_thread: Some(frozen.thread.clone()),
                slots: actors
                    .iter()
                    .map(|actor| registry::Slot {
                        actor: actor.clone(),
                        status: "pending".into(),
                        ..Default::default()
                    })
                    .collect(),
                approval_gate: Default::default(),
                pending: None,
                handle: None,
                cleanups: Vec::new(),
                _lease: Some(lease),
                shutdown: false,
                warnings: Vec::new(),
            },
        );
        true
    });
    if !registered {
        return Err("this run is already running".into());
    }
    crate::coordination::catalog_cache::invalidate_sources();
    let plan = Arc::new(drive::Plan {
        app_key: key,
        run_id: run.id.clone(),
        mode,
        turn_cap,
        seats,
    });
    let task = tokio::spawn(run_task(
        app.clone(),
        chat_id.to_string(),
        plan,
        backend,
        control,
    ));
    let orphan = registry::with(|r| match r.entry(key, &run.id) {
        Some(entry) => {
            entry.handle = Some(task);
            None
        }
        None => Some(task),
    });
    // Only possible when the run already finished and unregistered itself.
    drop(orphan);
    Ok(())
}

async fn start_named(
    app: &AppState,
    chat_id: &str,
    actor: &Actor,
    mut run: Run,
    thread: Thread,
    agent_id: &str,
) -> Result<(), String> {
    let marker = format!("{}{agent_id}", protocol::NAMED_MODEL_PREFIX);
    exec::commit_once(
        app,
        chat_id,
        &run.id,
        RunChange {
            models: Some(vec![marker.clone()]),
            ..Default::default()
        },
    )
    .await?;
    run.models = vec![marker];
    let (app_owned, chat, actor, agent) = (
        app.clone(),
        chat_id.to_string(),
        actor.clone(),
        agent_id.to_string(),
    );
    let task = tokio::spawn(async move {
        let run_id = run.id.clone();
        if let Err(error) =
            collab::directory::request_agent(&app_owned, &chat, &actor, run, thread, &agent).await
        {
            let detail = format!("The request could not be delivered to {agent}: {error}");
            if let Err(commit) = exec::commit_once(&app_owned, &chat, &run_id, failed(detail)).await
            {
                if !registry::is_terminal_conflict(&commit) {
                    tracing::warn!(
                        "thread run {run_id} could not record its delivery failure: {commit}"
                    );
                }
            }
        }
    });
    track(app, task);
    Ok(())
}

async fn run_task(
    app: AppState,
    chat_id: String,
    plan: Arc<drive::Plan>,
    backend: Arc<dyn registry::Backend>,
    control: RunControl,
) {
    let key = plan.app_key;
    let run_id = plan.run_id.clone();
    let drive = drive::drive(plan.clone(), backend.clone(), control.clone());
    tokio::pin!(drive);
    let mut shutting = false;
    let end = loop {
        tokio::select! {
            biased;
            end = &mut drive => break end,
            _ = app.gcx.shutdown.cancelled(), if !shutting => {
                shutting = true;
                control.abort();
            }
            _ = tokio::time::sleep(WATCH_INTERVAL), if !control.aborted() => {
                // A cancel committed by another engine (or a deleted run) stops this one.
                match backend.status().await {
                    Ok(Some(status)) if !run_status_terminal(&status) => {}
                    Ok(_) => control.abort(),
                    Err(error) => tracing::warn!("thread run {run_id} status check failed: {error}"),
                }
            }
        }
    };
    let (cleanups, warnings, shutdown) = registry::with(|r| match r.entry(key, &run_id) {
        Some(entry) => (
            std::mem::take(&mut entry.cleanups),
            std::mem::take(&mut entry.warnings),
            entry.shutdown,
        ),
        None => (Vec::new(), Vec::new(), false),
    });
    for cleanup in cleanups {
        let _ = cleanup.await;
    }
    let shutting = shutting || shutdown || app.gcx.shutdown.is_cancelled();
    let with_warnings = |detail: String| {
        if warnings.is_empty() {
            detail
        } else {
            format!("{detail} {}", warnings.join(" "))
        }
    };
    let terminal = match end {
        drive::End::Completed(detail) => Some((RUN_COMPLETED, with_warnings(detail))),
        drive::End::Limited(detail) => Some((RUN_LIMITED, with_warnings(detail))),
        drive::End::Failed(detail) => Some((RUN_FAILED, with_warnings(detail))),
        drive::End::Stopped if shutting => Some((RUN_FAILED, INTERRUPTED_SHUTDOWN.to_string())),
        drive::End::Stopped => None,
    };
    if let Some((status, detail)) = terminal {
        let commit = backend.commit(RunChange {
            status: Some(status.into()),
            detail: Some(Some(detail)),
            approval: ApprovalChange::Clear,
            ..Default::default()
        });
        let committed = if shutting {
            tokio::time::timeout(SHUTDOWN_COMMIT, commit)
                .await
                .unwrap_or_else(|_| Err("timed out during shutdown".into()))
        } else {
            commit.await
        };
        if let Err(error) = committed {
            if !registry::is_terminal_conflict(&error) {
                tracing::warn!("thread run {run_id} could not record its outcome: {error}");
            }
        }
    }
    if !shutting {
        if let Err(error) = collab::directory::close_run_mail(&app, &chat_id, &run_id).await {
            tracing::warn!("thread run {run_id} mail cleanup failed: {error}");
        }
    }
    // Dropping the entry releases the lease only after the outcome is recorded.
    let finished = registry::with(|r| {
        r.entry(key, &run_id)?;
        r.remove(&run_id)
    });
    drop(finished);
    crate::coordination::catalog_cache::invalidate_sources();
}

/// Run commands after the store's own validation and persistence:
/// `cancel_run` (run as persisted, already cancelled), `approve`/`deny` (run
/// as before the store cleared the approval), `takeover` (run after the store
/// moved ownership).
pub async fn control(
    app: &AppState,
    chat_id: &str,
    actor: &Actor,
    run: Run,
    cmd: serde_json::Value,
) -> Result<(), String> {
    if let Some(id) = cmd.get("run_id").and_then(serde_json::Value::as_str) {
        if id != run.id {
            return Err("run_id does not match the run".into());
        }
    }
    use crate::chat::collaboration::types::commands;
    match cmd
        .get("type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
    {
        commands::CANCEL_RUN => cancel(app, chat_id, &run).await,
        commands::APPROVE => approval::decide(app, chat_id, actor, &run, &cmd, true),
        commands::DENY => approval::decide(app, chat_id, actor, &run, &cmd, false),
        commands::TAKEOVER => approval::takeover(app, chat_id, actor, &run, &cmd),
        other => Err(format!("unsupported run command `{other}`")),
    }
}

async fn cancel(app: &AppState, chat_id: &str, run: &Run) -> Result<(), String> {
    let key = registry::app_key(app);
    let local = registry::with(|r| {
        match r
            .entry(key, &run.id)
            .filter(|entry| entry.chat_id == chat_id)
        {
            Some(entry) => {
                entry.control.abort();
                if let Some(pending) = entry.pending.as_mut() {
                    pending.tx.take();
                }
                true
            }
            None => false,
        }
    });
    if local {
        crate::coordination::catalog_cache::invalidate_sources();
        return Ok(());
    }
    if is_named(run) {
        return collab::directory::withdraw_run(app, chat_id, &run.id)
            .await
            .map(|_| ());
    }
    // A fork owned by another engine sees the cancelled record at its next status check.
    Ok(())
}

/// Reconcile open runs no live engine owns: named runs are re-driven by the
/// directory (idempotent); forks whose lease is free are marked interrupted
/// (never replayed). Idempotent; safe to call again (e.g. late IDE startup).
pub async fn recover(app: &AppState) -> Result<usize, String> {
    let open = collab::open_runs(app).await?;
    let mut young = Vec::new();
    let mut count = 0;
    for (chat_id, run) in open {
        match recover_one(app, &chat_id, &run, true).await {
            Recovered::Interrupted => count += 1,
            Recovered::Young => young.push((chat_id, run)),
            Recovered::Skipped => {}
        }
    }
    if !young.is_empty() {
        let app_owned = app.clone();
        let task = tokio::spawn(async move {
            tokio::select! {
                _ = app_owned.gcx.shutdown.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_millis(RECOVER_GRACE_MS)) => {}
            }
            for (chat_id, run) in young {
                recover_one(&app_owned, &chat_id, &run, false).await;
            }
        });
        track(app, task);
    }
    Ok(count)
}

enum Recovered {
    Interrupted,
    Young,
    Skipped,
}

async fn recover_one(app: &AppState, chat_id: &str, run: &Run, allow_young: bool) -> Recovered {
    if run_status_terminal(&run.status) || is_active(&run.id) {
        return Recovered::Skipped;
    }
    let current = match collab::run(app, chat_id, &run.id).await {
        Ok(Some(current)) => current,
        Ok(None) => return Recovered::Skipped,
        Err(error) => {
            tracing::warn!(
                "recovery of thread run {} failed to load it: {error}",
                run.id
            );
            return Recovered::Skipped;
        }
    };
    let (run, thread) = current;
    if run_status_terminal(&run.status) {
        return Recovered::Skipped;
    }
    if is_named(&run) {
        if let Err(error) = collab::directory::reconcile_run(app, chat_id, &run, &thread).await {
            tracing::warn!("recovery of named thread run {} failed: {error}", run.id);
        }
        return Recovered::Skipped;
    }
    let asked = thread
        .replies
        .iter()
        .find(|reply| reply.id == run.question_id)
        .map(|reply| reply.created_at_ms);
    if allow_young && asked.is_some_and(|at| now_ms().saturating_sub(at) < RECOVER_GRACE_MS) {
        return Recovered::Young;
    }
    // Hold the run's lease through the terminal write: a live owner keeps it,
    // and no second recoverer can interleave.
    let _lease = match lease::try_acquire(app, &run.id) {
        Ok(Some(lease)) => lease,
        Ok(None) => return Recovered::Skipped,
        Err(error) => {
            tracing::warn!(
                "recovery of thread run {} cannot take its lease: {error}",
                run.id
            );
            return Recovered::Skipped;
        }
    };
    if is_active(&run.id) {
        return Recovered::Skipped;
    }
    match exec::commit_once(app, chat_id, &run.id, failed(INTERRUPTED_RESTART)).await {
        Ok(()) => {
            if let Err(error) = collab::directory::close_run_mail(app, chat_id, &run.id).await {
                tracing::warn!(
                    "recovery of thread run {} mail cleanup failed: {error}",
                    run.id
                );
            }
            Recovered::Interrupted
        }
        Err(error) => {
            if !registry::is_terminal_conflict(&error) {
                tracing::warn!("recovery of thread run {} failed: {error}", run.id);
            }
            Recovered::Skipped
        }
    }
}

/// Stop every run of this app: abort, resolve approvals as cancelled, let each
/// run record itself as interrupted, and await their tasks (bounded; a task
/// that does not finish in time is aborted). Never publishes afterwards.
pub async fn shutdown_all(app: &AppState) {
    let key = registry::app_key(app);
    let handles = registry::with(|r| {
        let mut handles = Vec::new();
        for entry in r.runs.values_mut().filter(|entry| entry.app_key == key) {
            entry.shutdown = true;
            entry.control.abort();
            if let Some(pending) = entry.pending.as_mut() {
                pending.tx.take();
            }
            if let Some(handle) = entry.handle.take() {
                handles.push(handle);
            }
        }
        let (mine, others): (Vec<_>, Vec<_>) = std::mem::take(&mut r.tasks)
            .into_iter()
            .partition(|(owner, _)| *owner == key);
        r.tasks = others;
        handles.extend(mine.into_iter().map(|(_, handle)| handle));
        handles
    });
    let deadline = tokio::time::Instant::now() + SHUTDOWN_GRACE;
    for mut handle in handles {
        if tokio::time::timeout_at(deadline, &mut handle)
            .await
            .is_err()
        {
            handle.abort();
            let _ = handle.await;
        }
    }
    let leftovers = registry::with(|r| {
        let ids: Vec<String> = r
            .runs
            .iter()
            .filter(|(_, entry)| entry.app_key == key)
            .map(|(id, _)| id.clone())
            .collect();
        ids.into_iter()
            .filter_map(|id| r.remove(&id))
            .collect::<Vec<_>>()
    });
    drop(leftovers);
    crate::coordination::catalog_cache::invalidate_sources();
}
