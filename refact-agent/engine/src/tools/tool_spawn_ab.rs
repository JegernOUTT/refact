use std::collections::HashMap;
#[cfg(test)]
use std::process::Command;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use serde_json::{json, Value};
use tokio::sync::Mutex as AMutex;
use uuid::Uuid;

use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::{ChatContent, ChatMessage, ContextEnum};
use crate::chat::internal_roles::{event, EventSubkind};
use crate::chat::verifier::{schedule_card_verifier_after_finish, ExpectedCardState};
use crate::global_context::GlobalContext;
use crate::tasks::storage;
use crate::tasks::types::{AbVariantInfo, AbVariants, BoardCard, StatusUpdate};
use crate::tools::task_tool_helpers::{wait_for_agent_abort, AGENT_ABORT_TIMEOUT};
use crate::tasks::assignment::{self, Assignment};
use crate::tools::tool_task_spawn_agent::{
    build_agent_thread_params, scoped_worktree_gate, prepare_agent_worktree_with_suffix,
    resolve_agent_model, resolve_invoking_planner_chat_id, AcceptedAgentSource,
    FirstLaunchWorkerSettings, PreparedWorktree,
};
use crate::tools::tools_description::{Tool, ToolDesc, ToolSource, ToolSourceType};
use crate::worktrees::service::WorktreeService;
use crate::worktrees::types::WorktreeMeta;
use refact_chat_api::ChatCommand;
use refact_runtime_api::CreateSessionRequest;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AbVariantSpec {
    pub(crate) model: Option<String>,
    pub(crate) extra_instructions: Option<String>,
    pub(crate) suggested_steps: usize,
}

#[derive(Debug)]
struct PreparedAbVariant {
    agent_id: String,
    chat_id: String,
    model: String,
    prepared: PreparedWorktree,
}

#[cfg(test)]
#[derive(Debug)]
struct PreparedAbVariants {
    a: PreparedAbVariant,
    b: PreparedAbVariant,
}

#[derive(Clone)]
pub(crate) struct QueuedAbVariant {
    agent_id: String,
    pub(crate) chat_id: String,
    model: String,
    spec: AbVariantSpec,
}

impl QueuedAbVariant {
    pub(crate) fn new(card_id: &str, key: &str, model: String, spec: AbVariantSpec) -> Self {
        let agent_id = Uuid::new_v4().to_string();
        Self {
            chat_id: format!("agent-{card_id}-{}-{key}", &agent_id[..8]),
            agent_id,
            model,
            spec,
        }
    }

    fn info(&self) -> AbVariantInfo {
        AbVariantInfo {
            agent_id: self.agent_id.clone(),
            chat_id: self.chat_id.clone(),
            // Legacy shape uses a string. Empty means not created, never a
            // guessed path that callers could mistake for an active checkout.
            worktree: String::new(),
            worktree_name: None,
            branch: None,
            model: Some(self.model.clone()),
            finish: None,
        }
    }
}

pub struct ToolSpawnAb;
pub struct ToolPickAbWinner;

const STALE_PICK_AB_WINNER: &str = "stale A/B winner selection";

impl ToolSpawnAb {
    pub fn new() -> Self {
        Self
    }
}

impl ToolPickAbWinner {
    pub fn new() -> Self {
        Self
    }
}

fn make_source() -> ToolSource {
    ToolSource {
        source_type: ToolSourceType::Builtin,
        config_path: String::new(),
    }
}

fn validate_id(id: &str, name: &str) -> Result<(), String> {
    if id
        .chars()
        .all(|c| c.is_alphanumeric() || c == '-' || c == '_')
    {
        Ok(())
    } else {
        Err(format!(
            "{} '{}' contains invalid characters (only alphanumeric, '-', '_' allowed)",
            name, id
        ))
    }
}

fn parse_suggested_steps(value: Option<&Value>) -> Result<usize, String> {
    let steps = match value {
        Some(Value::String(s)) => s
            .parse::<usize>()
            .map_err(|_| "suggested_steps must be a non-negative integer".to_string())?,
        Some(Value::Number(n)) => n
            .as_u64()
            .ok_or_else(|| "suggested_steps must be a non-negative integer".to_string())?
            as usize,
        Some(Value::Null) | None => 30,
        Some(_) => return Err("suggested_steps must be a non-negative integer".to_string()),
    };
    Ok(steps.min(50).max(1))
}

fn parse_optional_string(value: Option<&Value>, key: &str) -> Result<Option<String>, String> {
    match value {
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(Some(s.clone())),
        Some(Value::String(_)) | Some(Value::Null) | None => Ok(None),
        Some(_) => Err(format!("{} must be a string", key)),
    }
}

fn parse_variant(args: &HashMap<String, Value>, key: &str) -> Result<AbVariantSpec, String> {
    let value = args.get(key).ok_or_else(|| format!("Missing '{}'", key))?;
    let object = value
        .as_object()
        .ok_or_else(|| format!("{} must be an object", key))?;
    Ok(AbVariantSpec {
        model: parse_optional_string(object.get("model"), "model")?,
        extra_instructions: parse_optional_string(
            object.get("extra_instructions"),
            "extra_instructions",
        )?,
        suggested_steps: parse_suggested_steps(object.get("suggested_steps"))?,
    })
}

async fn planner_context(
    ccx: &Arc<AMutex<AtCommandsContext>>,
    args: &HashMap<String, Value>,
    tool_name: &str,
) -> Result<(Arc<GlobalContext>, String, String, String), String> {
    let (gcx, current_model, chat_id, root_chat_id, task_meta, requested_task_id) = {
        let ccx_lock = ccx.lock().await;
        let is_planner = ccx_lock
            .task_meta
            .as_ref()
            .map(|m| m.role == "planner")
            .unwrap_or(false);
        if !is_planner {
            return Err(format!(
                "{} can only be called by the task planner.",
                tool_name
            ));
        }
        (
            ccx_lock.app.gcx.clone(),
            ccx_lock.current_model.clone(),
            ccx_lock.chat_id.clone(),
            ccx_lock.root_chat_id.clone(),
            ccx_lock.task_meta.clone(),
            args.get("task_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string),
        )
    };
    let task_id = task_meta
        .as_ref()
        .map(|m| m.task_id.clone())
        .or(requested_task_id)
        .or_else(|| storage::infer_task_id_from_chat_id(&chat_id))
        .ok_or_else(|| "Missing 'task_id' (and chat is not bound to a task)".to_string())?;
    let planner_chat_id =
        resolve_invoking_planner_chat_id(gcx.clone(), &chat_id, &root_chat_id, task_meta.as_ref())
            .await;
    Ok((gcx, task_id, planner_chat_id, current_model))
}

fn ab_prompt_instructions(card_instructions: &str, variant: &AbVariantSpec) -> String {
    match variant.extra_instructions.as_deref() {
        Some(extra) => format!(
            "{}\n\n## Variant Instructions\n{}",
            card_instructions, extra
        ),
        None => card_instructions.to_string(),
    }
}

fn variant_info(variant: &PreparedAbVariant) -> AbVariantInfo {
    AbVariantInfo {
        agent_id: variant.agent_id.clone(),
        chat_id: variant.chat_id.clone(),
        worktree: variant
            .prepared
            .worktree_path()
            .to_string_lossy()
            .to_string(),
        worktree_name: Some(variant.prepared.worktree_name()),
        branch: variant.prepared.branch_name(),
        model: Some(variant.model.clone()),
        finish: None,
    }
}

#[cfg(test)]
async fn prepare_ab_worktrees(
    gcx: Arc<GlobalContext>,
    task_meta: &crate::tasks::types::TaskMeta,
    task_id: &str,
    card_id: &str,
    model_a: String,
    model_b: String,
) -> Result<PreparedAbVariants, String> {
    let root = crate::files_correction::get_active_project_path(gcx.clone())
        .await
        .ok_or("No active project for A/B agents")?;
    let source = AcceptedAgentSource::capture(gcx.clone(), &root, None).await?;
    let agent_id_a = Uuid::new_v4().to_string();
    let agent_id_b = Uuid::new_v4().to_string();
    let chat_id_a = format!("agent-{}-{}-a", card_id, &agent_id_a[..8]);
    let chat_id_b = format!("agent-{}-{}-b", card_id, &agent_id_b[..8]);

    let prepared_a = prepare_agent_worktree_with_suffix(
        gcx.clone(),
        &source,
        task_meta,
        task_id,
        &agent_id_a,
        card_id,
        &chat_id_a,
        Some("-a"),
    )
    .await?;

    let prepared_b = match prepare_agent_worktree_with_suffix(
        gcx.clone(),
        &source,
        task_meta,
        task_id,
        &agent_id_b,
        card_id,
        &chat_id_b,
        Some("-b"),
    )
    .await
    {
        Ok(prepared) => prepared,
        Err(error) => {
            prepared_a.cleanup_unlinked(gcx).await;
            return Err(error);
        }
    };

    Ok(PreparedAbVariants {
        a: PreparedAbVariant {
            agent_id: agent_id_a,
            chat_id: chat_id_a,
            model: model_a,
            prepared: prepared_a,
        },
        b: PreparedAbVariant {
            agent_id: agent_id_b,
            chat_id: chat_id_b,
            model: model_b,
            prepared: prepared_b,
        },
    })
}

async fn create_variant_session(
    app: crate::app_state::AppState,
    task_id: &str,
    planner_chat_id: &str,
    card_id: &str,
    card_title: &str,
    card_instructions: &str,
    dependency_context: &str,
    spec: &AbVariantSpec,
    variant: &PreparedAbVariant,
    worktree: WorktreeMeta,
    initial_settings: FirstLaunchWorkerSettings,
) -> Result<(), String> {
    let mut thread = build_agent_thread_params(
        &variant.chat_id,
        card_title,
        &variant.model,
        task_id,
        &variant.agent_id,
        card_id,
        planner_chat_id,
        worktree,
    );
    initial_settings.apply(&mut thread);
    thread.auto_approve_dangerous_commands =
        crate::agents::approval::dangerous_confirmation_enabled(&app, planner_chat_id).await;
    let prompt_instructions = ab_prompt_instructions(card_instructions, spec);
    assignment::clear_assignment(app.gcx.clone(), task_id, card_id).await;
    let user_prompt = Assignment::new(card_id, card_title, &prompt_instructions)
        .with_dependency_context(dependency_context)
        .with_suggested_steps(spec.suggested_steps)
        .render_prompt();
    let initial_message = event(
        EventSubkind::SystemNotice,
        "tool.spawn_ab",
        json!({
            "task_id": task_id,
            "planner_chat_id": planner_chat_id,
            "card_id": card_id,
            "card_title": card_title,
            "agent_id": &variant.agent_id,
            "agent_chat_id": &variant.chat_id,
            "model": &variant.model,
            "suggested_steps": spec.suggested_steps,
            "has_extra_instructions": spec.extra_instructions.is_some(),
            "worktree": variant.prepared.worktree_path().to_string_lossy().to_string(),
            "worktree_name": variant.prepared.worktree_name(),
            "branch": variant.prepared.branch_name(),
        }),
        user_prompt,
    );
    app.chat
        .facade
        .create_session(CreateSessionRequest {
            chat_id: variant.chat_id.clone(),
            thread,
            messages: vec![initial_message],
        })
        .await?;
    app.chat.facade.maybe_save_session(&variant.chat_id).await
}

async fn start_variant_session(
    app: crate::app_state::AppState,
    chat_id: &str,
) -> Result<(), String> {
    app.chat
        .facade
        .push_priority_command(chat_id, ChatCommand::Regenerate {})
        .await
}

fn queued_variant_is_current(card: &BoardCard, key: &str, chat_id: &str) -> bool {
    card.column == "doing"
        && card.ab_variants.as_ref().is_some_and(|variants| {
            variants.winner.is_none()
                && variants
                    .variant(key)
                    .is_some_and(|variant| variant.chat_id == chat_id && variant.finish.is_none())
        })
}

#[allow(clippy::too_many_arguments)]
async fn run_queued_ab_variant(
    app: crate::app_state::AppState,
    source: AcceptedAgentSource,
    task_meta: crate::tasks::types::TaskMeta,
    planner_chat_id: String,
    card: BoardCard,
    dependency_context: String,
    key: &'static str,
    queued: QueuedAbVariant,
    initial_settings: FirstLaunchWorkerSettings,
) -> Result<(), String> {
    use futures::FutureExt;
    run_queued_ab_variant_body(
        app,
        source,
        task_meta,
        planner_chat_id,
        card,
        dependency_context,
        key,
        queued,
        initial_settings,
    )
    .boxed()
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_queued_ab_variant_body(
    app: crate::app_state::AppState,
    source: AcceptedAgentSource,
    task_meta: crate::tasks::types::TaskMeta,
    planner_chat_id: String,
    card: BoardCard,
    dependency_context: String,
    key: &'static str,
    queued: QueuedAbVariant,
    initial_settings: FirstLaunchWorkerSettings,
) -> Result<(), String> {
    use crate::tasks::admission;
    admission::wait_for_permit(&queued.chat_id)
        .await
        .map_err(|e| e.to_string())?;
    let execution = app
        .agent_executions
        .get(&queued.chat_id)
        .ok_or("A/B admission lost")?;
    let _operation = execution
        .begin_operation()
        .await
        .map_err(|e| e.to_string())?;
    source.validate(app.gcx.clone()).await?;
    source.validate_task(app.gcx.clone(), &task_meta.id).await?;
    let board = storage::load_board(app.gcx.clone(), &task_meta.id).await?;
    if !board.get_card(&card.id).is_some_and(|current| {
        !execution.is_cancelled() && queued_variant_is_current(current, key, &queued.chat_id)
    }) {
        return Err("queued A/B claim was cancelled or replaced".into());
    }
    let prepared = prepare_agent_worktree_with_suffix(
        app.gcx.clone(),
        &source,
        &task_meta,
        &task_meta.id,
        &queued.agent_id,
        &card.id,
        &queued.chat_id,
        Some(if key == "a" { "-a" } else { "-b" }),
    )
    .await?;
    let variant = PreparedAbVariant {
        agent_id: queued.agent_id,
        chat_id: queued.chat_id.clone(),
        model: queued.model,
        prepared,
    };
    let info = variant_info(&variant);
    let id = card.id.clone();
    let chat_id = queued.chat_id.clone();
    let link_execution = execution.clone();
    if let Err(error) = source.validate_task(app.gcx.clone(), &task_meta.id).await {
        variant.prepared.cleanup_unlinked(app.gcx.clone()).await;
        return Err(error);
    }
    let linked = storage::update_board_atomic(app.gcx.clone(), &task_meta.id, move |board| {
        let current = board.get_card_mut(&id).ok_or("A/B card removed")?;
        if link_execution.is_cancelled() || !queued_variant_is_current(current, key, &chat_id) {
            return Err("queued A/B claim was cancelled or replaced".into());
        }
        *current
            .ab_variants
            .as_mut()
            .unwrap()
            .variant_mut(key)
            .unwrap() = info;
        current
            .started_at
            .get_or_insert_with(|| Utc::now().to_rfc3339());
        current.status_updates.push(StatusUpdate {
            timestamp: Utc::now().to_rfc3339(),
            message: format!("A/B variant {key} admitted; preparing session"),
        });
        Ok(())
    })
    .await;
    if let Err(error) = linked {
        variant.prepared.cleanup_unlinked(app.gcx.clone()).await;
        return Err(error);
    }
    // Once linked, failures retain the checkout for inspection. Never delete a
    // checkout after a session may have started executing in it.
    if execution.is_cancelled() {
        return Err("A/B setup cancelled".into());
    }
    source.validate(app.gcx.clone()).await?;
    source.validate_task(app.gcx.clone(), &task_meta.id).await?;
    create_variant_session(
        app.clone(),
        &task_meta.id,
        &planner_chat_id,
        &card.id,
        &card.title,
        &card.instructions,
        &dependency_context,
        &queued.spec,
        &variant,
        variant.prepared.worktree_meta(),
        initial_settings,
    )
    .await?;
    if execution.is_cancelled() {
        return Err("A/B setup cancelled".into());
    }
    start_variant_session(app, &queued.chat_id).await
}

async fn mark_ab_setup_failed(
    gcx: Arc<GlobalContext>,
    source: &AcceptedAgentSource,
    task_id: &str,
    card_id: String,
    key: &'static str,
    chat_id: String,
    error: String,
) {
    if let Err(reconcile) = source.reconcile(gcx, false, &error).await {
        tracing::warn!(%reconcile, %task_id, %card_id, variant = key, %chat_id,
            "A/B claim retained for owning-planner attention");
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn dispatch_ab_variants(
    app: crate::app_state::AppState,
    task_meta: crate::tasks::types::TaskMeta,
    planner_chat_id: String,
    root_chat_id: &str,
    source: AcceptedAgentSource,
    card: BoardCard,
    dependency_context: String,
    a: QueuedAbVariant,
    b: QueuedAbVariant,
    depth: usize,
) -> Result<AbVariants, String> {
    use futures::FutureExt;
    dispatch_ab_variants_body(
        app,
        task_meta,
        planner_chat_id,
        root_chat_id,
        source,
        card,
        dependency_context,
        a,
        b,
        depth,
    )
    .boxed()
    .await
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_ab_variants_body(
    app: crate::app_state::AppState,
    task_meta: crate::tasks::types::TaskMeta,
    planner_chat_id: String,
    root_chat_id: &str,
    source: AcceptedAgentSource,
    card: BoardCard,
    dependency_context: String,
    a: QueuedAbVariant,
    b: QueuedAbVariant,
    depth: usize,
) -> Result<AbVariants, String> {
    use crate::tasks::admission;
    let initial_settings =
        FirstLaunchWorkerSettings::capture(&app, &planner_chat_id, &task_meta.id).await;
    admission::reserve(&app, &a.chat_id, source.project(), root_chat_id, depth)
        .await
        .map_err(|e| e.to_string())?;
    if let Err(error) =
        admission::reserve(&app, &b.chat_id, source.project(), root_chat_id, depth).await
    {
        admission::end(&a.chat_id).await;
        return Err(error.to_string());
    }
    let source_b =
        source
            .clone()
            .with_attempt(&task_meta.id, &card, &b.agent_id, &b.chat_id, Some("b"))?;
    let source = source.with_attempt(&task_meta.id, &card, &a.agent_id, &a.chat_id, Some("a"))?;
    let binding = source.task_binding(&task_meta.id)?.clone();
    let variants = AbVariants {
        a: a.info(),
        b: b.info(),
        winner: None,
    };
    let claim = variants.clone();
    let tracked = a.chat_id.clone();
    let cleanup_b = b.chat_id.clone();
    let (accepted, acceptance) = tokio::sync::oneshot::channel();
    let registered = admission::spawn_tracked(&tracked, async move {
        binding
            .scope(async move {
                use futures::FutureExt;
                let mut accepted = Some(accepted);
                let mut b_dispatched = false;
                let setup = async {
                    if accepted.as_ref().is_none_or(|tx| tx.is_closed()) {
                        return Err("A/B caller cancelled before claim".to_string());
                    }
                    let card_id = card.id.clone();
                    let dependency_card_id = card_id.clone();
                    source.validate(app.gcx.clone()).await?;
                    source.validate_task(app.gcx.clone(), &task_meta.id).await?;
                    storage::update_board_atomic(app.gcx.clone(), &task_meta.id, move |board| {
                        board
                            .dependency_gate(&dependency_card_id)
                            .map_err(storage::violation_error)?;
                        let card = board
                            .get_card_mut(&card_id)
                            .ok_or("A/B card removed before claim")?;
                        if card.column != "planned"
                            || card.ab_variants.is_some()
                            || card.agent_chat_id.is_some()
                        {
                            return Err("A/B card already claimed or no longer planned".into());
                        }
                        card.column = "doing".into();
                        card.assignee = Some("ab".into());
                        card.agent_branch = None;
                        card.agent_worktree = None;
                        card.agent_worktree_name = None;
                        card.started_at = None;
                        card.ab_variants = Some(claim);
                        card.status_updates.push(StatusUpdate {
                            timestamp: Utc::now().to_rfc3339(),
                            message: "A/B variants queued for execution capacity".into(),
                        });
                        Ok(())
                    })
                    .await?;
                    if accepted
                        .take()
                        .ok_or("A/B acceptance lost")?
                        .send(Ok(()))
                        .is_err()
                    {
                        return Err("A/B caller cancelled during claim".into());
                    }
                    // Registration contains no suspension. Both launchers are owned
                    // before this task waits for either permit (including at cap=1).
                    let child_app = app.clone();
                    let meta = task_meta.clone();
                    let planner = planner_chat_id.clone();
                    let child_card = card.clone();
                    let context = dependency_context.clone();
                    let child = b.clone();
                    let child_source = source_b.clone();
                    let child_binding = child_source.task_binding(&meta.id)?.clone();
                    admission::spawn_tracked(&b.chat_id, async move {
                        child_binding
                            .scope(async move {
                                let result = std::panic::AssertUnwindSafe(run_queued_ab_variant(
                                    child_app.clone(),
                                    child_source.clone(),
                                    meta.clone(),
                                    planner,
                                    child_card.clone(),
                                    context,
                                    "b",
                                    child.clone(),
                                    initial_settings,
                                ))
                                .catch_unwind()
                                .await
                                .unwrap_or_else(|_| Err("A/B setup panicked".into()));
                                if let Err(error) = result {
                                    mark_ab_setup_failed(
                                        child_app.gcx.clone(),
                                        &child_source,
                                        &meta.id,
                                        child_card.id,
                                        "b",
                                        child.chat_id.clone(),
                                        error,
                                    )
                                    .await;
                                    admission::end(&child.chat_id).await;
                                }
                                if child_source
                                    .validate_task(child_app.gcx.clone(), &meta.id)
                                    .await
                                    .is_ok()
                                {
                                    let _ =
                                        storage::update_task_stats(child_app.gcx, &meta.id).await;
                                }
                            })
                            .await
                    })
                    .await
                    .map_err(|e| e.to_string())?;
                    b_dispatched = true;
                    run_queued_ab_variant(
                        app.clone(),
                        source.clone(),
                        task_meta.clone(),
                        planner_chat_id,
                        card.clone(),
                        dependency_context,
                        "a",
                        a.clone(),
                        initial_settings,
                    )
                    .await
                };
                let result = std::panic::AssertUnwindSafe(setup)
                    .catch_unwind()
                    .await
                    .unwrap_or_else(|_| Err("A/B setup panicked".into()));
                if let Err(error) = result {
                    if let Some(accepted) = accepted.take() {
                        let _ = accepted.send(Err(error.clone()));
                    }
                    mark_ab_setup_failed(
                        app.gcx.clone(),
                        &source,
                        &task_meta.id,
                        card.id.clone(),
                        "a",
                        a.chat_id.clone(),
                        error.clone(),
                    )
                    .await;
                    admission::end(&a.chat_id).await;
                    // B is independent once registered; a failure in A must not stop it.
                    if !b_dispatched {
                        mark_ab_setup_failed(
                            app.gcx.clone(),
                            &source_b,
                            &task_meta.id,
                            card.id,
                            "b",
                            b.chat_id.clone(),
                            error,
                        )
                        .await;
                        admission::end(&b.chat_id).await;
                    }
                }
                if source
                    .validate_task(app.gcx.clone(), &task_meta.id)
                    .await
                    .is_ok()
                {
                    let _ = storage::update_task_stats(app.gcx, &task_meta.id).await;
                }
            })
            .await
    })
    .await;
    if let Err(error) = registered {
        admission::end(&tracked).await;
        admission::end(&cleanup_b).await;
        return Err(error.to_string());
    }
    acceptance
        .await
        .map_err(|_| "A/B setup ended before acceptance".to_string())??;
    Ok(variants)
}

fn winner_parts<'a>(
    variants: &'a AbVariants,
    winner: &str,
) -> Result<(&'a AbVariantInfo, &'a AbVariantInfo), String> {
    match winner {
        "a" => Ok((&variants.a, &variants.b)),
        "b" => Ok((&variants.b, &variants.a)),
        _ => Err(format!("Invalid winner '{}', must be 'a' or 'b'", winner)),
    }
}

#[cfg(test)]
pub(crate) async fn cleanup_ab_variant(
    gcx: Arc<GlobalContext>,
    variant: &AbVariantInfo,
) -> Result<(), String> {
    let app = crate::app_state::AppState::from_gcx(gcx).await;
    cleanup_ab_variant_with_app(&app, variant).await
}

pub(crate) async fn cleanup_ab_variant_with_app(
    app: &crate::app_state::AppState,
    variant: &AbVariantInfo,
) -> Result<(), String> {
    cleanup_ab_variant_with_scopes(
        app.gcx.clone(),
        app.runtime.tool_jobs.scopes.clone(),
        variant,
        AGENT_ABORT_TIMEOUT,
    )
    .await
}

#[cfg(test)]
async fn cleanup_ab_variant_with_timeout(
    gcx: Arc<GlobalContext>,
    variant: &AbVariantInfo,
    abort_timeout: std::time::Duration,
) -> Result<(), String> {
    let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
    cleanup_ab_variant_with_scopes(
        gcx,
        app.runtime.tool_jobs.scopes.clone(),
        variant,
        abort_timeout,
    )
    .await
}

async fn cleanup_ab_variant_with_scopes(
    gcx: Arc<GlobalContext>,
    scopes: Arc<crate::tool_jobs::scope::ScopeCoordinator>,
    variant: &AbVariantInfo,
    abort_timeout: std::time::Duration,
) -> Result<(), String> {
    wait_for_agent_abort(gcx.clone(), &variant.chat_id, abort_timeout)
        .await
        .map_err(|e| {
            format!(
                "Failed to abort A/B variant {} before cleanup: {}",
                variant.chat_id, e
            )
        })?;

    if variant.worktree.is_empty() && variant.worktree_name.is_none() {
        return Ok(());
    }

    let name = variant
        .worktree_name
        .as_deref()
        .ok_or("A/B checkout registration is missing; checkout retained for reconciliation")?;
    let expected_root = dunce::canonicalize(&variant.worktree)
        .map_err(|e| format!("A/B checkout cannot be verified; retained: {e}"))?;
    let mut selected = None;
    for root in crate::files_correction::get_project_dirs(gcx.clone()).await {
        let service = WorktreeService::new_async(gcx.cache_dir.clone(), root).await?;
        let service = crate::worktrees::service::fenced_service(service, scopes.clone());
        let Ok(view) = service.get_worktree(name).await else {
            continue;
        };
        if view.meta.root != expected_root
            || view.meta.branch != variant.branch
            || view.meta.agent_id.as_deref() != Some(variant.agent_id.as_str())
        {
            continue;
        }
        if selected.is_some() {
            return Err("A/B checkout registration is ambiguous; checkout retained".into());
        }
        selected = Some(service);
    }
    let service = selected.ok_or(
        "A/B checkout is not registered to an authorized source; checkout retained for reconciliation",
    )?;
    service.delete_worktree(name, true, true).await.map(|_| ())
}

async fn promote_ab_winner_if_current(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    card_id: &str,
    winner: &str,
    expected_state: ExpectedCardState,
    winner_variant: AbVariantInfo,
    winner_finish: crate::tasks::types::AbVariantFinish,
) -> Result<Option<ExpectedCardState>, String> {
    let card_id_owned = card_id.to_string();
    let task_id_owned = task_id.to_string();
    let winner_owned = winner.to_string();
    let winner_for_board = winner_variant;
    let winner_finish_for_board = winner_finish;
    let verifier_fence = if winner_finish_for_board.success {
        let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
        let session = app
            .chat
            .sessions
            .read()
            .await
            .get(&winner_for_board.chat_id)
            .cloned();
        let worktree = if let Some(session) = session {
            session.lock().await.thread.worktree.clone()
        } else {
            None
        };
        let board = storage::load_board(gcx.clone(), task_id).await?;
        if let (Some(owner), Some(worktree)) = (board.owner_chat_id.as_deref(), worktree.as_ref()) {
            match crate::chat::verifier::capture_finish_verification(
                gcx.clone(),
                task_id,
                card_id,
                owner,
                &winner_for_board.chat_id,
                worktree,
            )
            .await
            {
                Ok(fence) => Some(fence),
                Err(_) => {
                    tracing::warn!(
                        "winner verification fence unavailable; completion remains unverified"
                    );
                    None
                }
            }
        } else {
            None
        }
    } else {
        None
    };
    let verifier_gcx = gcx.clone();
    let result = storage::update_board_atomic(gcx, task_id, move |board| {
        let board_rev = board.rev;
        let next_board_rev = board.rev + 1;
        let owner = board.owner_chat_id.clone();
        let verifier_fence = verifier_fence.filter(|fence| fence.is_current(&verifier_gcx, board));
        let card = board
            .get_card_mut(&card_id_owned)
            .ok_or(format!("Card {} not found", card_id_owned))?;
        if !expected_state.matches_board_card(board_rev, card) {
            return Err(format!(
                "{} for task {} card {}: current card state no longer matches winner request",
                STALE_PICK_AB_WINNER, task_id_owned, card_id_owned
            ));
        }
        let variants = card
            .ab_variants
            .as_mut()
            .ok_or_else(|| format!("Card {} has no A/B variants", card_id_owned))?;
        if let Some(existing_winner) = variants.winner.as_deref() {
            return Err(format!(
                "Card {} already picked A/B winner {}",
                card_id_owned, existing_winner
            ));
        }
        let current_winner = variants
            .variant(&winner_owned)
            .ok_or_else(|| format!("Invalid winner '{}', must be 'a' or 'b'", winner_owned))?;
        if current_winner.chat_id != winner_for_board.chat_id {
            return Err(format!(
                "{} for task {} card {}: A/B winner variant changed",
                STALE_PICK_AB_WINNER, task_id_owned, card_id_owned
            ));
        }
        if current_winner.finish.as_ref() != Some(&winner_finish_for_board) {
            return Err(format!(
                "{} for task {} card {}: A/B winner finish changed",
                STALE_PICK_AB_WINNER, task_id_owned, card_id_owned
            ));
        }
        card.agent_worktree = Some(winner_for_board.worktree.clone());
        card.agent_worktree_name = winner_for_board.worktree_name.clone();
        card.agent_branch = winner_for_board.branch.clone();
        card.agent_chat_id = Some(winner_for_board.chat_id.clone());
        card.assignee = Some(winner_for_board.agent_id.clone());
        card.final_report = Some(if winner_finish_for_board.success {
            winner_finish_for_board.final_report.clone()
        } else {
            format!("FAILED: {}", winner_finish_for_board.final_report)
        });
        card.final_report_structured = winner_finish_for_board.final_report_structured.clone();
        card.column = if winner_finish_for_board.success {
            "done".to_string()
        } else {
            "failed".to_string()
        };
        card.completed_at = Some(Utc::now().to_rfc3339());
        if let Some(variants) = card.ab_variants.as_mut() {
            variants.winner = Some(winner_owned.clone());
        }
        card.status_updates.push(StatusUpdate {
            timestamp: Utc::now().to_rfc3339(),
            message: format!("A/B winner: {}; loser cleanup pending", winner_owned),
        });
        Ok(ExpectedCardState::from_finished_card(
            &verifier_gcx,
            next_board_rev,
            card,
            owner.as_deref(),
            verifier_fence,
        ))
    })
    .await;
    match result {
        Ok((_, expected)) => Ok(Some(expected)),
        Err(error) if error.starts_with(STALE_PICK_AB_WINNER) => {
            tracing::info!("{}", error);
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

async fn mark_ab_loser_cleaned_if_current(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    card_id: &str,
    expected_state: ExpectedCardState,
    winner: &str,
    loser_key: &str,
) {
    let card_id_owned = card_id.to_string();
    let winner_owned = winner.to_string();
    let loser_key_owned = loser_key.to_string();
    let _ = storage::update_board_atomic(gcx, task_id, move |board| {
        let board_rev = board.rev;
        if let Some(card) = board.get_card_mut(&card_id_owned) {
            if expected_state.matches_board_card(board_rev, card) {
                card.status_updates.push(StatusUpdate {
                    timestamp: Utc::now().to_rfc3339(),
                    message: format!(
                        "A/B winner: {}, loser {} cleaned up",
                        winner_owned, loser_key_owned
                    ),
                });
            }
        }
        Ok(())
    })
    .await;
}

async fn ab_card_state_matches(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    card_id: &str,
    expected_state: &ExpectedCardState,
) -> Result<bool, String> {
    let board = storage::load_board(gcx, task_id).await?;
    Ok(board
        .get_card(card_id)
        .is_some_and(|card| expected_state.matches_board_card(board.rev, card)))
}

#[cfg(test)]
async fn pick_ab_winner_impl(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    card_id: &str,
    winner: &str,
) -> Result<(String, String), String> {
    let app = crate::app_state::AppState::from_gcx(gcx).await;
    pick_ab_winner_with_app(&app, task_id, card_id, winner).await
}

async fn pick_ab_winner_with_app(
    app: &crate::app_state::AppState,
    task_id: &str,
    card_id: &str,
    winner: &str,
) -> Result<(String, String), String> {
    let gcx = app.gcx.clone();
    if winner != "a" && winner != "b" {
        return Err(format!("Invalid winner '{}', must be 'a' or 'b'", winner));
    }

    let board = storage::load_board(gcx.clone(), task_id).await?;
    let card = board
        .get_card(card_id)
        .ok_or_else(|| format!("Card {} not found", card_id))?;
    let variants = card
        .ab_variants
        .clone()
        .ok_or_else(|| format!("Card {} has no A/B variants", card_id))?;
    if let Some(existing_winner) = variants.winner.as_deref() {
        return Err(format!(
            "Card {} already picked A/B winner {}",
            card_id, existing_winner
        ));
    }
    let (winner_variant, loser_variant) = winner_parts(&variants, winner)?;
    let winner_finish = winner_variant.finish.clone().ok_or_else(|| {
        format!(
            "A/B winner {} for card {} has not finished yet",
            winner, card_id
        )
    })?;
    let expected_state = ExpectedCardState::from_card(board.rev, card);
    let winner_variant = winner_variant.clone();
    let loser_variant = loser_variant.clone();
    let loser_key = if winner == "a" { "b" } else { "a" }.to_string();
    let success_for_board = winner_finish.success;
    let verifier_expected_state = promote_ab_winner_if_current(
        gcx.clone(),
        task_id,
        card_id,
        winner,
        expected_state,
        winner_variant.clone(),
        winner_finish,
    )
    .await?
    .ok_or_else(|| format!("{} for card {}", STALE_PICK_AB_WINNER, card_id))?;
    storage::update_task_stats(gcx.clone(), task_id).await?;
    if !ab_card_state_matches(gcx.clone(), task_id, card_id, &verifier_expected_state).await? {
        return Err(format!("{} for card {}", STALE_PICK_AB_WINNER, card_id));
    }
    let cleanup = cleanup_ab_variant_with_app(app, &loser_variant).await;
    if cleanup.is_ok() {
        mark_ab_loser_cleaned_if_current(
            gcx.clone(),
            task_id,
            card_id,
            verifier_expected_state.clone(),
            winner,
            &loser_key,
        )
        .await;
    }
    if success_for_board {
        schedule_card_verifier_after_finish(
            gcx,
            task_id.to_string(),
            card_id.to_string(),
            verifier_expected_state,
        )
        .await;
    }
    cleanup?;
    Ok((winner_variant.chat_id, loser_key))
}

#[async_trait]
impl Tool for ToolSpawnAb {
    fn tool_description(&self) -> ToolDesc {
        ToolDesc {
            name: "spawn_ab".to_string(),
            display_name: "Spawn A/B Agents".to_string(),
            source: make_source(),
            experimental: false,
            allow_parallel: false,
            description: "Spawn two task agents for the same planned card in separate worktrees so the planner can pick a winner.".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "task_id": { "type": "string", "description": "Task UUID (optional in planner context)" },
                    "card_id": { "type": "string", "description": "Planned card ID to race" },
                    "variant_a": {
                        "type": "object",
                        "properties": {
                            "model": { "type": "string" },
                            "extra_instructions": { "type": "string" },
                            "suggested_steps": { "type": "integer" }
                        }
                    },
                    "variant_b": {
                        "type": "object",
                        "properties": {
                            "model": { "type": "string" },
                            "extra_instructions": { "type": "string" },
                            "suggested_steps": { "type": "integer" }
                        }
                    }
                },
                "required": ["card_id", "variant_a", "variant_b"]
            }),
            output_schema: None,
            annotations: None,
        }
    }

    async fn tool_execute(
        &mut self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        tool_call_id: &String,
        args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        let (gcx, task_id, planner_chat_id, current_model) =
            planner_context(&ccx, args, "spawn_ab").await?;
        let card_id = args
            .get("card_id")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'card_id'")?;
        validate_id(&task_id, "task_id")?;
        validate_id(card_id, "card_id")?;
        let variant_a = parse_variant(args, "variant_a")?;
        let variant_b = parse_variant(args, "variant_b")?;
        let (app, root_chat_id, depth, planner_worktree) = {
            let context = ccx.lock().await;
            (
                context.app.clone(),
                context.root_chat_id.clone(),
                context.subchat_depth,
                context.execution_scope_worktree(),
            )
        };
        let source_root = planner_worktree
            .as_ref()
            .map(|worktree| worktree.source_workspace_root.clone())
            .or(crate::files_correction::get_active_project_path(gcx.clone()).await)
            .ok_or("No active project for A/B agents")?;
        let source =
            AcceptedAgentSource::capture(gcx.clone(), &source_root, planner_worktree.as_ref())
                .await?
                .bind_task(gcx.clone(), &task_id)
                .await?;
        let binding = source.task_binding(&task_id)?.clone();
        binding.scope(async {
        let task_meta = storage::load_task_meta(gcx.clone(), &task_id).await?;
        let model_a = match variant_a.model.as_deref() {
            Some(model) => model.to_string(),
            None => resolve_agent_model(gcx.clone(), &current_model).await?,
        };
        let model_b = match variant_b.model.as_deref() {
            Some(model) => model.to_string(),
            None => resolve_agent_model(gcx.clone(), &current_model).await?,
        };

        let board = storage::load_board(gcx.clone(), &task_id).await?;
        let card = board
            .get_card(card_id)
            .ok_or_else(|| format!("Card {} not found", card_id))?;
        if card.column != "planned" {
            return Err(format!(
                "Card {} is in column '{}', expected 'planned'",
                card_id, card.column
            ));
        }
        if card.ab_variants.is_some() {
            return Err(format!("Card {} already has A/B variants", card_id));
        }
        board
            .dependency_gate(card_id)
            .map_err(storage::violation_error)?;
        let original_card = card.clone();
        let card_title = card.title.clone();
        let dependency_context = board
            .get_dependency_reports(card_id)
            .into_iter()
            .map(|(title, report)| format!("### {}\n{}", title, report))
            .collect::<Vec<_>>()
            .join("\n\n");

        crate::tools::task_tool_helpers::preflight_agent_model(gcx.clone(), &model_a).await?;
        crate::tools::task_tool_helpers::preflight_agent_model(gcx.clone(), &model_b).await?;
        let worktree_warning = scoped_worktree_gate(
            &board,
            card_id,
            &source_root,
            task_meta.base_branch.as_deref(),
            task_meta.base_commit.as_deref(),
            "spawn A/B agents",
        )
        .await?;
        let root_chat_id = if root_chat_id.is_empty() {
            &planner_chat_id
        } else {
            &root_chat_id
        };
        let variants = dispatch_ab_variants(
            app,
            task_meta,
            planner_chat_id.clone(),
            root_chat_id,
            source,
            original_card,
            dependency_context,
            QueuedAbVariant::new(card_id, "a", model_a, variant_a),
            QueuedAbVariant::new(card_id, "b", model_b, variant_b),
            depth,
        )
        .await?;
        let mut result_message = json!({
            "summary": format!("A/B agents queued: {card_title}"),
            "card_id": card_id,
            "execution_state": "queued",
            "variant_a": { "agent_id": variants.a.agent_id, "agent_chat_id": variants.a.chat_id, "model": variants.a.model, "worktree": null },
            "variant_b": { "agent_id": variants.b.agent_id, "agent_chat_id": variants.b.chat_id, "model": variants.b.model, "worktree": null },
        });
        if let Some(warning) = worktree_warning {
            result_message["warning"] = json!(warning);
        }
        Ok((
            false,
            vec![ContextEnum::ChatMessage(ChatMessage {
                role: "tool".to_string(),
                content: ChatContent::SimpleText(result_message.to_string()),
                tool_calls: None,
                tool_call_id: tool_call_id.clone(),
                ..Default::default()
            })],
        ))
        }).await
    }

    fn tool_depends_on(&self) -> Vec<String> {
        vec![]
    }
}

#[async_trait]
impl Tool for ToolPickAbWinner {
    fn tool_description(&self) -> ToolDesc {
        ToolDesc {
            name: "pick_ab_winner".to_string(),
            display_name: "Pick A/B Winner".to_string(),
            source: make_source(),
            experimental: false,
            allow_parallel: false,
            description: "Pick the winning A/B task-agent variant, promote its worktree to the primary card worktree, and delete the loser.".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "task_id": { "type": "string", "description": "Task UUID (optional in planner context)" },
                    "card_id": { "type": "string", "description": "A/B card ID" },
                    "winner": { "type": "string", "enum": ["a", "b"], "description": "Winning variant" }
                },
                "required": ["card_id", "winner"]
            }),
            output_schema: None,
            annotations: None,
        }
    }

    async fn tool_execute(
        &mut self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        tool_call_id: &String,
        args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        let (_, task_id, _, _) = planner_context(&ccx, args, "pick_ab_winner").await?;
        let card_id = args
            .get("card_id")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'card_id'")?;
        let winner = args
            .get("winner")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'winner'")?;
        validate_id(&task_id, "task_id")?;
        validate_id(card_id, "card_id")?;
        let app = ccx.lock().await.app.clone();
        let (winner_chat_id, loser_key) =
            pick_ab_winner_with_app(&app, &task_id, card_id, winner).await?;
        let result_message = format!(
            "# A/B Winner Picked\n\n**Card:** {}\n**Winner:** {} ({})\n**Loser:** {} cleaned up",
            card_id, winner, winner_chat_id, loser_key
        );
        Ok((
            false,
            vec![ContextEnum::ChatMessage(ChatMessage {
                role: "tool".to_string(),
                content: ChatContent::SimpleText(result_message),
                tool_calls: None,
                tool_call_id: tool_call_id.clone(),
                ..Default::default()
            })],
        ))
    }

    fn tool_depends_on(&self) -> Vec<String> {
        vec![]
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::tasks::types::{AbVariantFinish, TaskBoard, TaskMeta, TaskStatus};
    use std::path::Path;

    fn run_git(cwd: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap_or_else(|e| panic!("failed to run git {:?}: {}", args, e));
        if !output.status.success() {
            panic!(
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&output.stderr)
            );
        }
        String::from_utf8_lossy(&output.stdout).to_string()
    }

    fn init_repo(root: &Path) {
        run_git(root, &["init"]);
        run_git(root, &["checkout", "-b", "main"]);
        run_git(root, &["config", "user.email", "test@example.com"]);
        run_git(root, &["config", "user.name", "Test User"]);
        std::fs::write(root.join("file.txt"), "hello\n").unwrap();
        run_git(root, &["add", "file.txt"]);
        run_git(root, &["commit", "-m", "initial"]);
    }

    async fn set_workspace(gcx: Arc<GlobalContext>, root: &Path) {
        let root = dunce::canonicalize(root).unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root];
    }

    pub(crate) fn task_meta(task_id: &str) -> TaskMeta {
        let now = Utc::now().to_rfc3339();
        TaskMeta {
            schema_version: 1,
            id: task_id.to_string(),
            name: "Task".to_string(),
            status: TaskStatus::Active,
            created_at: now.clone(),
            updated_at: now,
            cards_total: 1,
            cards_done: 0,
            cards_failed: 0,
            agents_active: 0,
            base_branch: None,
            base_commit: None,
            default_agent_model: None,
            is_name_generated: false,
            last_agents_summary_at: None,
            planner_session_state: None,
        }
    }

    pub(crate) fn test_card() -> BoardCard {
        BoardCard {
            id: "T-1".to_string(),
            title: "Card T-1".to_string(),
            column: "planned".to_string(),
            priority: "P1".to_string(),
            depends_on: vec![],
            instructions: "Do the thing".to_string(),
            assignee: None,
            agent_chat_id: None,
            status_updates: vec![],
            comments: vec![],
            final_report: None,
            final_report_structured: None,
            verifier_report: None,
            created_at: Utc::now().to_rfc3339(),
            started_at: None,
            last_heartbeat_at: None,
            paused_at: None,
            paused_by: None,
            completed_at: None,
            agent_branch: None,
            agent_worktree: None,
            agent_worktree_name: None,
            base_branch: None,
            base_commit: None,
            ab_variants: None,
            team_members: vec![],
            target_files: vec![],
            scope_guard_mode: Default::default(),
            attention: None,
            deliverable: None,
            verification: Vec::new(),
        }
    }

    pub(crate) async fn setup_repo_task(
    ) -> (Arc<GlobalContext>, tempfile::TempDir, std::path::PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("repo");
        std::fs::create_dir_all(&source).unwrap();
        let source = dunce::canonicalize(&source).unwrap();
        init_repo(&source);
        let gcx = crate::global_context::tests::make_test_gcx().await;
        set_workspace(gcx.clone(), &source).await;
        let task_dir = source.join(".refact").join("tasks").join("task-1");
        tokio::fs::create_dir_all(&task_dir).await.unwrap();
        tokio::fs::write(
            task_dir.join("meta.yaml"),
            serde_yaml::to_string(&task_meta("task-1")).unwrap(),
        )
        .await
        .unwrap();
        let mut board = TaskBoard::default();
        board.cards.push(test_card());
        tokio::fs::write(
            task_dir.join("board.yaml"),
            serde_yaml::to_string(&board).unwrap(),
        )
        .await
        .unwrap();
        (gcx, temp, source)
    }

    #[derive(Default)]
    pub(crate) struct RecordingFacade {
        pub(crate) created: std::sync::Mutex<Vec<String>>,
        pub(crate) confirmation_flags: std::sync::Mutex<Vec<bool>>,
        pub(crate) threads: std::sync::Mutex<Vec<crate::chat::types::ThreadParams>>,
        pub(crate) started: std::sync::Mutex<Vec<String>>,
        pub(crate) sessions: Option<crate::chat::SessionsMap>,
        notify: tokio::sync::Notify,
    }

    impl RecordingFacade {
        pub(crate) fn with_sessions(sessions: crate::chat::SessionsMap) -> Self {
            Self {
                sessions: Some(sessions),
                ..Default::default()
            }
        }
    }

    #[async_trait]
    impl refact_runtime_api::ChatSessionFacade for RecordingFacade {
        async fn session_snapshot(
            &self,
            _: &str,
        ) -> Result<refact_runtime_api::ChatSessionSnapshot, String> {
            Err("unused".into())
        }
        async fn update_session(
            &self,
            _: &str,
            _: refact_runtime_api::ChatSessionUpdate,
        ) -> Result<(), String> {
            Err("unused".into())
        }
        async fn create_session(&self, request: CreateSessionRequest) -> Result<(), String> {
            assert!(request.thread.worktree.as_ref().unwrap().root.is_dir());
            self.confirmation_flags
                .lock()
                .unwrap()
                .push(request.thread.auto_approve_dangerous_commands);
            if let Some(sessions) = &self.sessions {
                let mut session = crate::chat::types::ChatSession::new(request.chat_id.clone());
                session.work_project_root = request
                    .thread
                    .worktree
                    .as_ref()
                    .map(|wt| wt.source_workspace_root.clone());
                session.thread = request.thread.clone();
                for message in request.messages.iter().cloned() {
                    session.add_message(message);
                }
                sessions.write().await.insert(
                    request.chat_id.clone(),
                    Arc::new(tokio::sync::Mutex::new(session)),
                );
            }
            self.threads.lock().unwrap().push(request.thread);
            self.created.lock().unwrap().push(request.chat_id);
            Ok(())
        }
        async fn push_command(&self, id: &str, _: ChatCommand) -> Result<(), String> {
            self.started.lock().unwrap().push(id.into());
            self.notify.notify_one();
            Ok(())
        }
        async fn session_state(
            &self,
            _: &str,
        ) -> Result<Option<refact_runtime_api::SessionState>, String> {
            Ok(None)
        }
        async fn maybe_save_session(&self, _: &str) -> Result<(), String> {
            Ok(())
        }
        async fn save_trajectory_snapshot(
            &self,
            _: refact_runtime_api::RuntimeTrajectorySnapshot,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    fn queued_variant(key: &str) -> QueuedAbVariant {
        QueuedAbVariant::new(
            "T-1",
            key,
            format!("model-{key}"),
            AbVariantSpec {
                model: None,
                extra_instructions: None,
                suggested_steps: 30,
            },
        )
    }

    pub(crate) async fn await_started(facade: &RecordingFacade, count: usize) {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                let notified = facade.notify.notified();
                if facade.started.lock().unwrap().len() >= count {
                    break;
                }
                notified.await;
            }
        })
        .await
        .expect("A/B setup starts after admission");
    }

    #[tokio::test]
    async fn dropped_ab_claim_caller_cannot_strand_reservations_or_launch_workers() {
        use std::future::Future;
        let (gcx, _temp, source) = setup_repo_task().await;
        let mut app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
        let facade = Arc::new(RecordingFacade::default());
        app.chat.facade = facade.clone();
        let accepted_source = AcceptedAgentSource::capture(gcx.clone(), &source, None)
            .await
            .unwrap()
            .bind_task(gcx.clone(), "task-1")
            .await
            .unwrap();
        let lock = crate::tasks::board_lock::acquire_board(&source.join(".refact/tasks/task-1"))
            .await
            .unwrap();
        let mut caller = Box::pin(dispatch_ab_variants(
            app.clone(),
            task_meta("task-1"),
            "planner".into(),
            "planner",
            accepted_source,
            test_card(),
            String::new(),
            queued_variant("a"),
            queued_variant("b"),
            0,
        ));
        std::future::poll_fn(|cx| {
            assert!(caller.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        assert_eq!(app.work_scheduler.snapshot().reserved, 2);
        drop(caller);
        drop(lock);
        crate::tasks::admission::shutdown(&app).await;
        assert_eq!(app.work_scheduler.snapshot().outstanding, 0);
        assert!(facade.created.lock().unwrap().is_empty());
        assert!(!gcx.cache_dir.join("worktrees").exists());
        let board = storage::load_board(gcx, "task-1").await.unwrap();
        assert_ne!(board.get_card("T-1").unwrap().column, "doing");
    }

    #[tokio::test]
    async fn ab_full_capacity_returns_queued_and_variants_start_independently() {
        let (gcx, _temp, source) = setup_repo_task().await;
        let mut app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
        app.work_scheduler = Arc::new(refact_work_core::AdmissionScheduler::new(
            refact_work_core::CoordinationSettings {
                max_active_engine: 1,
                max_active_project: 1,
                max_active_root: 1,
                ..Default::default()
            },
        ));
        let facade = Arc::new(RecordingFacade::default());
        app.chat.facade = facade.clone();
        let parent = Arc::new(AMutex::new(crate::chat::types::ChatSession::new(
            "planner".into(),
        )));
        {
            let mut session = parent.lock().await;
            session.work_project_root = Some(source.clone());
            session.thread.model = "test/model".into();
            session.thread.task_meta = Some(refact_chat_api::TaskMeta {
                task_id: "task-1".into(),
                role: "planner".into(),
                planner_chat_id: Some("planner".into()),
                agent_id: None,
                card_id: None,
            });
            session.thread.auto_approve_dangerous_commands = true;
        }
        app.chat
            .sessions
            .write()
            .await
            .insert("planner".into(), parent.clone());
        let accepted_source = AcceptedAgentSource::capture(gcx.clone(), &source, None)
            .await
            .unwrap()
            .bind_task(gcx.clone(), "task-1")
            .await
            .unwrap();
        let project = accepted_source.project();
        let holder = app
            .work_scheduler
            .reserve(refact_work_core::AdmissionRequest::new(
                refact_work_core::WorkKey::background_agent("blocking-parent").run(1),
                crate::tasks::admission::board_scope(&project, "planner"),
            ))
            .unwrap()
            .acquire()
            .await
            .unwrap();
        let meta = task_meta("task-1");
        let variants = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            dispatch_ab_variants(
                app.clone(),
                meta,
                "planner".into(),
                "planner",
                accepted_source,
                test_card(),
                String::new(),
                queued_variant("a"),
                queued_variant("b"),
                0,
            ),
        )
        .await
        .expect("spawn never waits for execution capacity")
        .unwrap();
        assert!(variants.a.worktree.is_empty() && variants.b.worktree.is_empty());
        assert!(facade.created.lock().unwrap().is_empty());
        assert!(!gcx.cache_dir.join("worktrees").exists());
        let board = storage::load_board(gcx.clone(), "task-1").await.unwrap();
        assert!(board.get_card("T-1").unwrap().started_at.is_none());
        let (foreign_gcx, _foreign_temp, foreign_source) = setup_repo_task().await;
        storage::update_board_atomic(foreign_gcx, "task-1", |board| {
            board.cards[0].instructions = "foreign sentinel never dispatched".into();
            Ok(())
        })
        .await
        .unwrap();
        let foreign_path = foreign_source.join(".refact/tasks/task-1/board.yaml");
        let foreign_before = std::fs::read(&foreign_path).unwrap();
        assert!(!foreign_before.is_empty());
        *gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![foreign_source, source.clone()];
        holder.release();
        await_started(&facade, 1).await;
        let first = facade.started.lock().unwrap()[0].clone();
        let other = if first == variants.a.chat_id {
            &variants.b.chat_id
        } else {
            &variants.a.chat_id
        };
        assert!(crate::tasks::admission::is_queued(other).await);
        assert_eq!(app.work_scheduler.snapshot().active, 1);
        assert_eq!(*facade.confirmation_flags.lock().unwrap(), vec![true]);
        parent.lock().await.thread.auto_approve_dangerous_commands = false;
        crate::tasks::admission::end(&first).await;
        await_started(&facade, 2).await;
        assert_eq!(
            *facade.confirmation_flags.lock().unwrap(),
            vec![true, false]
        );
        assert_eq!(app.work_scheduler.snapshot().active, 1);
        crate::tasks::admission::end(other).await;
        assert_eq!(std::fs::read(&foreign_path).unwrap(), foreign_before);
        let board: TaskBoard = serde_yaml::from_slice(
            &std::fs::read(source.join(".refact/tasks/task-1/board.yaml")).unwrap(),
        )
        .unwrap();
        let stored = board.get_card("T-1").unwrap().ab_variants.as_ref().unwrap();
        assert!(!stored.a.worktree.is_empty() && !stored.b.worktree.is_empty());
        cleanup_ab_variant(gcx.clone(), &stored.a).await.unwrap();
        cleanup_ab_variant(gcx, &stored.b).await.unwrap();
        assert_eq!(app.work_scheduler.snapshot().outstanding, 0);
    }

    #[tokio::test]
    async fn ab_second_reservation_failure_does_not_claim_card_or_create_worktrees() {
        let (gcx, _temp, source) = setup_repo_task().await;
        let mut app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
        app.work_scheduler = Arc::new(refact_work_core::AdmissionScheduler::new(
            refact_work_core::CoordinationSettings {
                max_pending: 1,
                ..Default::default()
            },
        ));
        let accepted_source = AcceptedAgentSource::capture(gcx.clone(), &source, None)
            .await
            .unwrap()
            .bind_task(gcx.clone(), "task-1")
            .await
            .unwrap();
        let error = dispatch_ab_variants(
            app.clone(),
            task_meta("task-1"),
            "planner".into(),
            "planner",
            accepted_source,
            test_card(),
            String::new(),
            queued_variant("a"),
            queued_variant("b"),
            0,
        )
        .await
        .unwrap_err();
        assert!(error.contains("queue is full"));
        assert_eq!(app.work_scheduler.snapshot().outstanding, 0);
        let board = storage::load_board(gcx.clone(), "task-1").await.unwrap();
        assert_eq!(board.get_card("T-1").unwrap().column, "planned");
        assert!(board.get_card("T-1").unwrap().ab_variants.is_none());
        assert!(!gcx.cache_dir.join("worktrees").exists());
    }

    #[tokio::test]
    async fn ab_cancel_queued_setup_creates_no_worktree_and_records_failed_outcome() {
        let (gcx, _temp, source) = setup_repo_task().await;
        let mut app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
        app.work_scheduler = Arc::new(refact_work_core::AdmissionScheduler::new(
            refact_work_core::CoordinationSettings {
                max_active_engine: 1,
                max_active_project: 1,
                max_active_root: 1,
                ..Default::default()
            },
        ));
        let accepted_source = AcceptedAgentSource::capture(gcx.clone(), &source, None)
            .await
            .unwrap()
            .bind_task(gcx.clone(), "task-1")
            .await
            .unwrap();
        let project = accepted_source.project();
        let holder = app
            .work_scheduler
            .reserve(refact_work_core::AdmissionRequest::new(
                refact_work_core::WorkKey::background_agent("holder").run(1),
                crate::tasks::admission::board_scope(&project, "planner"),
            ))
            .unwrap()
            .acquire()
            .await
            .unwrap();
        let variants = dispatch_ab_variants(
            app.clone(),
            task_meta("task-1"),
            "planner".into(),
            "planner",
            accepted_source,
            test_card(),
            String::new(),
            queued_variant("a"),
            queued_variant("b"),
            0,
        )
        .await
        .unwrap();
        let ccx = Arc::new(AMutex::new(
            AtCommandsContext::new_from_app(
                app.clone(),
                4096,
                20,
                false,
                vec![],
                "planner".into(),
                Some("planner".into()),
                "model-a".into(),
                Some(refact_chat_api::TaskMeta {
                    task_id: "task-1".into(),
                    role: "planner".into(),
                    agent_id: None,
                    card_id: None,
                    planner_chat_id: Some("planner".into()),
                }),
                None,
            )
            .await,
        ));
        let (_, output) = crate::tools::tool_agent_lifecycle::ToolCancelAgent::new()
            .tool_execute(
                ccx,
                &"cancel-ab".into(),
                &HashMap::from([
                    ("card_id".into(), json!("T-1")),
                    ("reason".into(), json!("stop both")),
                ]),
            )
            .await
            .unwrap();
        let ContextEnum::ChatMessage(message) = &output[0] else {
            panic!("tool result");
        };
        let result: Value = serde_json::from_str(&message.content.content_text_only()).unwrap();
        assert_eq!(result["stopped"], true);
        assert!(!crate::tasks::admission::is_tracked(&variants.a.chat_id).await);
        assert!(!crate::tasks::admission::is_tracked(&variants.b.chat_id).await);
        holder.release();
        assert_eq!(app.work_scheduler.snapshot().outstanding, 0);
        assert!(!gcx.cache_dir.join("worktrees").exists());
        let board = storage::load_board(gcx, "task-1").await.unwrap();
        assert_eq!(board.get_card("T-1").unwrap().column, "failed");
        let variants = board.get_card("T-1").unwrap().ab_variants.as_ref().unwrap();
        assert!(variants.all_finished());
        assert!(!variants.a.finish.as_ref().unwrap().success);
        assert!(!variants.b.finish.as_ref().unwrap().success);
    }

    #[tokio::test]
    async fn pick_ab_winner_cleans_up_loser() {
        let (gcx, _temp, _source) = setup_repo_task().await;
        let meta = storage::load_task_meta(gcx.clone(), "task-1")
            .await
            .unwrap();
        let prepared = prepare_ab_worktrees(
            gcx.clone(),
            &meta,
            "task-1",
            "T-1",
            "model-a".to_string(),
            "model-b".to_string(),
        )
        .await
        .unwrap();
        let winner_root = prepared.a.prepared.worktree_path();
        let loser_root = prepared.b.prepared.worktree_path();
        let loser_branch = prepared.b.prepared.branch_name().unwrap();
        let variants = AbVariants {
            a: variant_info(&prepared.a),
            b: variant_info(&prepared.b),
            winner: None,
        };
        let mut variants = variants;
        variants.a.finish = Some(AbVariantFinish {
            success: true,
            final_report: "winner report".to_string(),
            final_report_structured: None,
            completed_at: Utc::now().to_rfc3339(),
            commit_hash: Some("abc123".to_string()),
        });
        storage::update_board_atomic(gcx.clone(), "task-1", move |board| {
            let card = board.get_card_mut("T-1").unwrap();
            card.column = "doing".to_string();
            card.assignee = Some("ab".to_string());
            card.ab_variants = Some(variants.clone());
            Ok(())
        })
        .await
        .unwrap();

        let (winner_chat_id, loser_key) = pick_ab_winner_impl(gcx.clone(), "task-1", "T-1", "a")
            .await
            .unwrap();
        let board = storage::load_board(gcx.clone(), "task-1").await.unwrap();
        let card = board.get_card("T-1").unwrap();

        assert_eq!(loser_key, "b");
        assert_eq!(winner_chat_id, prepared.a.chat_id);
        assert_eq!(
            card.agent_worktree.as_deref(),
            Some(winner_root.to_str().unwrap())
        );
        assert_eq!(card.column, "done");
        assert_eq!(card.final_report.as_deref(), Some("winner report"));
        assert_eq!(
            card.ab_variants
                .as_ref()
                .and_then(|variants| variants.winner.as_deref()),
            Some("a")
        );
        assert!(winner_root.is_dir());
        assert!(!loser_root.exists());
        let branches = run_git(
            &prepared.a.prepared.source_workspace_root(),
            &["branch", "--list", &loser_branch],
        );
        assert!(branches.trim().is_empty());

        let err = pick_ab_winner_impl(gcx.clone(), "task-1", "T-1", "a")
            .await
            .unwrap_err();
        assert!(err.contains("already picked A/B winner"), "{err}");

        cleanup_ab_variant(gcx, &variant_info(&prepared.a))
            .await
            .unwrap();
    }

    #[tokio::test]
    #[serial_test::serial(runtime_settings)]
    async fn pick_ab_winner_verifies_success_even_if_loser_cleanup_fails() {
        let (gcx, _temp, source) = setup_repo_task().await;
        crate::chat::verifier::tests::register_candidate(gcx.clone(), "task-1", "T-1", "model")
            .await;
        let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
        let worker = app
            .chat
            .sessions
            .read()
            .await
            .get("worker-chat")
            .cloned()
            .unwrap();
        worker.lock().await.runtime.state = refact_runtime_api::SessionState::Completed;

        let meta = storage::load_task_meta(gcx.clone(), "task-1")
            .await
            .unwrap();
        let prepared = prepare_ab_worktrees(
            gcx.clone(),
            &meta,
            "task-1",
            "T-1",
            "unused".into(),
            "loser".into(),
        )
        .await
        .unwrap();
        cleanup_ab_variant(gcx.clone(), &variant_info(&prepared.a))
            .await
            .unwrap();
        let mut loser = variant_info(&prepared.b);
        let loser_root = prepared.b.prepared.worktree_path();
        let loser_name = loser.worktree_name.clone().unwrap();
        // Keep the real checkout, but make its board registration incomplete so cleanup
        // deterministically refuses to delete it.
        loser.worktree_name = None;

        let board = storage::load_board(gcx.clone(), "task-1").await.unwrap();
        let card = board.get_card("T-1").unwrap();
        let winner = AbVariantInfo {
            agent_id: card.assignee.clone().unwrap(),
            chat_id: card.agent_chat_id.clone().unwrap(),
            worktree: card.agent_worktree.clone().unwrap(),
            worktree_name: card.agent_worktree_name.clone(),
            branch: card.agent_branch.clone(),
            model: Some("model".into()),
            finish: Some(AbVariantFinish {
                success: true,
                final_report: "winner report".into(),
                completed_at: Utc::now().to_rfc3339(),
                ..Default::default()
            }),
        };
        let winner_root = std::path::PathBuf::from(&winner.worktree);
        storage::update_board_atomic(gcx.clone(), "task-1", move |board| {
            let card = board.get_card_mut("T-1").unwrap();
            card.column = "doing".into();
            card.assignee = Some("ab".into());
            card.agent_chat_id = None;
            card.agent_branch = None;
            card.agent_worktree = None;
            card.agent_worktree_name = None;
            // grep exits 1: real execution is observable without invoking the LLM reviewer.
            card.instructions =
                "## Acceptance Criteria\n- Verify: `grep missing-sentinel file.txt`".into();
            card.ab_variants = Some(AbVariants {
                a: winner,
                b: loser,
                winner: None,
            });
            Ok(())
        })
        .await
        .unwrap();

        let error = pick_ab_winner_with_app(&app, "task-1", "T-1", "a")
            .await
            .unwrap_err();
        assert_eq!(
            error,
            "A/B checkout registration is missing; checkout retained for reconciliation"
        );

        let mut tasks = gcx.card_verifier_tasks.lock().await;
        tokio::time::timeout(std::time::Duration::from_secs(30), tasks.join_next())
            .await
            .expect("verifier did not complete")
            .expect("successful winner was not scheduled for verification")
            .expect("verifier task panicked");
        drop(tasks);

        let board = storage::load_board(gcx.clone(), "task-1").await.unwrap();
        let card = board.get_card("T-1").unwrap();
        assert_eq!(
            card.ab_variants.as_ref().unwrap().winner.as_deref(),
            Some("a")
        );
        assert_eq!(card.assignee.as_deref(), Some("worker"));
        assert_eq!(card.agent_chat_id.as_deref(), Some("worker-chat"));
        let report = card
            .verifier_report
            .as_ref()
            .expect("verifier did not record its result");
        assert_eq!(report.command_results.len(), 1, "{report:?}");
        let result = &report.command_results[0];
        assert_eq!(result.command, "grep missing-sentinel file.txt");
        assert_eq!(result.exit_code, Some(1), "{result:?}");
        assert!(!result.passed);
        assert!(!result.from_cache, "verification must actually execute");
        assert!(winner_root.is_dir());
        assert!(loser_root.is_dir());
        let service = WorktreeService::new_async(gcx.cache_dir.clone(), source)
            .await
            .unwrap();
        assert!(
            service.get_worktree(&loser_name).await.is_ok(),
            "loser registration must remain"
        );
    }

    #[tokio::test]
    async fn pick_ab_winner_stale_state_noops_before_loser_cleanup() {
        let (gcx, _temp, _source) = setup_repo_task().await;
        let meta = storage::load_task_meta(gcx.clone(), "task-1")
            .await
            .unwrap();
        let prepared = prepare_ab_worktrees(
            gcx.clone(),
            &meta,
            "task-1",
            "T-1",
            "model-a".to_string(),
            "model-b".to_string(),
        )
        .await
        .unwrap();
        let loser_root = prepared.b.prepared.worktree_path();
        let variants = AbVariants {
            a: variant_info(&prepared.a),
            b: variant_info(&prepared.b),
            winner: None,
        };
        let mut variants = variants;
        variants.a.finish = Some(AbVariantFinish {
            success: true,
            final_report: "winner report".to_string(),
            final_report_structured: None,
            completed_at: Utc::now().to_rfc3339(),
            commit_hash: Some("abc123".to_string()),
        });
        storage::update_board_atomic(gcx.clone(), "task-1", {
            let variants = variants.clone();
            move |board| {
                let card = board.get_card_mut("T-1").unwrap();
                card.column = "doing".to_string();
                card.assignee = Some("ab".to_string());
                card.ab_variants = Some(variants.clone());
                Ok(())
            }
        })
        .await
        .unwrap();
        let board = storage::load_board(gcx.clone(), "task-1").await.unwrap();
        let card = board.get_card("T-1").unwrap();
        let expected_state = ExpectedCardState::from_card(board.rev, card);
        let winner_variant = variants.a.clone();
        let winner_finish = variants.a.finish.clone().unwrap();
        storage::update_board_atomic(gcx.clone(), "task-1", |board| {
            board.get_card_mut("T-1").unwrap().title = "newer title".to_string();
            Ok(())
        })
        .await
        .unwrap();

        let promoted = promote_ab_winner_if_current(
            gcx.clone(),
            "task-1",
            "T-1",
            "a",
            expected_state,
            winner_variant,
            winner_finish,
        )
        .await
        .unwrap();

        assert!(promoted.is_none());
        let board = storage::load_board(gcx.clone(), "task-1").await.unwrap();
        let card = board.get_card("T-1").unwrap();
        assert_eq!(card.title, "newer title");
        assert_eq!(card.column, "doing");
        assert_eq!(
            card.ab_variants
                .as_ref()
                .and_then(|variants| variants.winner.as_deref()),
            None
        );
        assert!(loser_root.exists());

        prepared.a.prepared.cleanup_unlinked(gcx.clone()).await;
        prepared.b.prepared.cleanup_unlinked(gcx).await;
    }

    #[tokio::test]
    async fn spawn_ab_loser_cleanup_aborts_before_delete() {
        use crate::chat::types::ChatSession;
        use refact_runtime_api::SessionState;
        use std::sync::atomic::Ordering;
        use tokio::sync::Mutex as AMutex;

        let (gcx, _temp, _source) = setup_repo_task().await;
        let meta = storage::load_task_meta(gcx.clone(), "task-1")
            .await
            .unwrap();
        let prepared = prepare_ab_worktrees(
            gcx.clone(),
            &meta,
            "task-1",
            "T-1",
            "model-a".to_string(),
            "model-b".to_string(),
        )
        .await
        .unwrap();
        let loser = variant_info(&prepared.b);
        let loser_root = prepared.b.prepared.worktree_path();
        let session_arc = Arc::new(AMutex::new(ChatSession::new(loser.chat_id.clone())));
        let stopped_origin = {
            let mut session = session_arc.lock().await;
            assert!(session.start_stream().is_some());
            session
                .queue_processor_running
                .store(true, Ordering::SeqCst);
            session.execution_abort.clone()
        };
        gcx.chat_sessions
            .write()
            .await
            .insert(loser.chat_id.clone(), session_arc.clone());

        let error = cleanup_ab_variant_with_timeout(
            gcx.clone(),
            &loser,
            std::time::Duration::from_millis(1),
        )
        .await
        .unwrap_err();

        assert!(error.contains("Failed to abort A/B variant"), "{error}");
        assert!(loser_root.exists());
        {
            let session = session_arc.lock().await;
            assert!(stopped_origin.load(Ordering::SeqCst));
            assert_eq!(session.runtime.state, SessionState::Idle);
            session
                .queue_processor_running
                .store(false, Ordering::SeqCst);
        }
        cleanup_ab_variant(gcx.clone(), &loser).await.unwrap();
        assert!(!loser_root.exists());

        prepared.a.prepared.cleanup_unlinked(gcx).await;
    }

    #[tokio::test]
    async fn pick_ab_winner_requires_finished_variant() {
        let (gcx, _temp, _source) = setup_repo_task().await;
        let meta = storage::load_task_meta(gcx.clone(), "task-1")
            .await
            .unwrap();
        let prepared = prepare_ab_worktrees(
            gcx.clone(),
            &meta,
            "task-1",
            "T-1",
            "model-a".to_string(),
            "model-b".to_string(),
        )
        .await
        .unwrap();
        let variants = AbVariants {
            a: variant_info(&prepared.a),
            b: variant_info(&prepared.b),
            winner: None,
        };
        storage::update_board_atomic(gcx.clone(), "task-1", move |board| {
            let card = board.get_card_mut("T-1").unwrap();
            card.column = "doing".to_string();
            card.assignee = Some("ab".to_string());
            card.ab_variants = Some(variants.clone());
            Ok(())
        })
        .await
        .unwrap();

        let error = pick_ab_winner_impl(gcx.clone(), "task-1", "T-1", "a")
            .await
            .unwrap_err();

        assert!(error.contains("has not finished yet"), "{error}");
        prepared.a.prepared.cleanup_unlinked(gcx.clone()).await;
        prepared.b.prepared.cleanup_unlinked(gcx).await;
    }
}
