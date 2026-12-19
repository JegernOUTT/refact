//! Production backend: real tool-enabled subchat turns and store commits.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex as StdMutex};

use futures::future::BoxFuture;
use futures::FutureExt;

use crate::app_state::AppState;
use crate::call_validation::ChatMessage;
use crate::chat::collaboration as collab;
use crate::chat::collaboration::types::{run_status_terminal, Actor};
use crate::subchat::{SubchatConfig, SubchatProgress, ToolsPolicy, TraceParent};

use super::context::Frozen;
use super::protocol;
use super::registry::{
    self, Backend, RunChange, RunControl, TurnOutcome, TurnRequest, TERMINAL_CONFLICT,
};

/// A resolved participant model.
#[derive(Clone)]
pub(super) struct ModelSpec {
    pub record: Arc<crate::caps::ChatModelRecord>,
    pub n_ctx: usize,
    pub max_new_tokens: usize,
}

impl ModelSpec {
    pub fn resolve(
        app_caps: Arc<crate::caps::CodeAssistantCaps>,
        frozen: &Frozen,
        model: &str,
    ) -> Result<Self, String> {
        let record = crate::caps::resolve_chat_model(app_caps, model)
            .map_err(|error| format!("model {model} is not available: {error}"))?;
        let model_n_ctx = record.base.n_ctx;
        if model_n_ctx == 0 {
            return Err(format!(
                "model {} has no known context window",
                record.base.id
            ));
        }
        let main = record.base.id == frozen.thread.model || model == frozen.thread.model;
        let n_ctx = frozen
            .thread
            .context_tokens_cap
            .filter(|cap| main && *cap > 0)
            .map_or(model_n_ctx, |cap| cap.min(model_n_ctx));
        let max_new_tokens = frozen
            .thread
            .max_tokens
            .filter(|tokens| main && *tokens > 0)
            .or(record.max_output_tokens.filter(|tokens| *tokens > 0))
            .unwrap_or(protocol::DEFAULT_MAX_NEW_TOKENS)
            .min(n_ctx.saturating_sub(1))
            .max(1);
        Ok(Self {
            record,
            n_ctx,
            max_new_tokens,
        })
    }

    pub fn id(&self) -> &str {
        &self.record.base.id
    }

    /// Prompt tokens a request may use.
    pub fn input_budget(&self) -> usize {
        self.n_ctx.saturating_sub(self.max_new_tokens)
    }
}

pub(super) fn fork_config(
    frozen: &Frozen,
    spec: &ModelSpec,
    fork_chat_id: &str,
    actor: &Actor,
    control: &RunControl,
    progress: Option<Arc<dyn Fn(SubchatProgress) + Send + Sync>>,
) -> SubchatConfig {
    let main = &frozen.thread;
    let same_model = spec.id() == main.model;
    SubchatConfig {
        parent_inherited_launch: None,
        runner_lease_token: None,
        native_job_fence: None,
        unlimited_configured_steps: false,
        history_source_model: Some(main.model.clone()),
        tool_name: protocol::FORK_TOOL_NAME.to_string(),
        stateful: false,
        autonomous_no_confirm: main.autonomous_no_confirm,
        auto_approve_editing_tools: main.auto_approve_editing_tools,
        auto_approve_dangerous_commands: main.auto_approve_dangerous_commands,
        chat_id: Some(fork_chat_id.to_string()),
        title: Some(format!("Thread run · {}", actor.name)),
        // No parent: nothing a fork does can address, wake or escalate to the main chat.
        parent_id: None,
        link_type: None,
        root_chat_id: None,
        tools: frozen.child_ceiling.clone().unwrap_or(ToolsPolicy::All),
        max_steps: protocol::FORK_MAX_STEPS,
        prepend_system_prompt: true,
        wrap_up: None,
        task_meta: None,
        worktree: main.worktree.clone(),
        model: spec.id().to_string(),
        mode: main.mode.clone(),
        n_ctx: spec.n_ctx,
        implicit_context_window: false,
        max_new_tokens: spec.max_new_tokens,
        temperature: main.temperature.filter(|_| same_model),
        reasoning_effort: main
            .reasoning_effort
            .as_ref()
            .filter(|_| same_model)
            .and_then(|effort| {
                serde_json::from_value(serde_json::Value::String(effort.clone())).ok()
            }),
        cache_control: crate::llm::params::CacheControl::Ephemeral,
        parent_tool_call_id: None,
        parent_subchat_tx: None,
        abort_flag: Some(control.abort.clone()),
        abort_token: Some(control.token.clone()),
        soft_abort: true,
        activity_stamp: None,
        background_agent_id: None,
        subchat_depth: 1,
        final_step_force_answer: true,
        buddy_meta: None,
        step_progress: progress,
        trace_parent: TraceParent::chat(&frozen.chat_id),
        bound_scope: frozen.scope.clone(),
    }
}

/// The exact final answer of a turn: the last row, an assistant message
/// without tool calls, produced by this turn and not empty.
pub(super) fn final_answer(input: &[ChatMessage], output: &[ChatMessage]) -> Option<String> {
    let last = output.last()?;
    if last.role != "assistant"
        || last
            .tool_calls
            .as_ref()
            .is_some_and(|calls| !calls.is_empty())
    {
        return None;
    }
    let input_ids: HashSet<&str> = input
        .iter()
        .map(|message| message.message_id.as_str())
        .filter(|id| !id.is_empty())
        .collect();
    let fresh = if last.message_id.is_empty() {
        output.len() > input.len()
    } else {
        !input_ids.contains(last.message_id.as_str())
    };
    if !fresh {
        return None;
    }
    let text = last.content.content_text_only();
    (!text.trim().is_empty()).then_some(text)
}

/// Whether `body` links an artifact of the fork itself (`refact://artifact/<fork>/…`).
pub(super) fn links_own_artifacts(body: &str, fork_chat_id: &str) -> bool {
    body.contains(&format!("refact://artifact/{fork_chat_id}/"))
}

fn tracked_file(name: &str, preview: Option<&str>) -> Option<String> {
    let writes = matches!(
        name,
        "create_textdoc"
            | "update_textdoc"
            | "update_textdoc_regex"
            | "update_textdoc_by_lines"
            | "update_textdoc_anchored"
            | "apply_patch"
            | "rm"
            | "mv"
    );
    let preview = preview?.trim().trim_matches('"');
    (writes && !preview.is_empty() && !preview.contains(char::is_whitespace))
        .then(|| preview.chars().take(240).collect())
}

/// Commit locks of runs with a commit in flight, by `(chat id, run id)`.
static COMMIT_LOCKS: LazyLock<StdMutex<HashMap<(String, String), Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(Default::default);

/// A claim on the commit lock of one run. Every runner commit is a read of
/// the stored run, a change and a whole-record write; without this a peer's
/// commit read before an approval request and written after it would retire
/// that approval. The lock spans one read and one write, never a turn or an
/// approval wait. The last claim drops the idle lock.
struct CommitSlot {
    key: (String, String),
    lock: Arc<tokio::sync::Mutex<()>>,
}

impl CommitSlot {
    fn claim(chat_id: &str, run_id: &str) -> Self {
        let key = (chat_id.to_string(), run_id.to_string());
        let lock = COMMIT_LOCKS
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .entry(key.clone())
            .or_default()
            .clone();
        Self {
            key,
            lock,
        }
    }
}

impl Drop for CommitSlot {
    fn drop(&mut self) {
        let mut locks = COMMIT_LOCKS
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        // Claims are cloned under this lock: two references are the map's and ours.
        let idle = locks
            .get(&self.key)
            .is_some_and(|lock| Arc::ptr_eq(lock, &self.lock) && Arc::strong_count(lock) == 2);
        if idle {
            locks.remove(&self.key);
        }
    }
}

/// Claims on the commit lock of a run: its holder and its waiters.
#[cfg(test)]
pub(super) fn commit_claims(chat_id: &str, run_id: &str) -> usize {
    COMMIT_LOCKS
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .get(&(chat_id.to_string(), run_id.to_string()))
        .map_or(0, |lock| Arc::strong_count(lock) - 1)
}

/// `(reached, resume)` of a paused commit.
#[cfg(test)]
pub(super) type CommitGate = (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);

#[cfg(test)]
static COMMIT_GATES: LazyLock<StdMutex<HashMap<String, CommitGate>>> =
    LazyLock::new(Default::default);

/// The next commit of `run_id` signals `reached` after its read and waits for
/// `resume` before its write, holding the run's commit lock.
#[cfg(test)]
pub(super) fn pause_next_commit(run_id: &str) -> CommitGate {
    let gate: CommitGate = Default::default();
    COMMIT_GATES
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .insert(run_id.to_string(), gate.clone());
    gate
}

#[cfg(test)]
async fn commit_gate(run_id: &str) {
    let gate = COMMIT_GATES
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .remove(run_id);
    if let Some((reached, resume)) = gate {
        reached.notify_one();
        resume.notified().await;
    }
}

pub(super) struct ForkBackend {
    pub app: AppState,
    pub app_key: usize,
    pub chat_id: String,
    pub run_id: String,
    pub requester: Actor,
    pub frozen: Frozen,
    pub models: Vec<ModelSpec>,
    pub actors: Vec<Actor>,
    pub control: RunControl,
}

impl ForkBackend {
    async fn run_turn(self: Arc<Self>, request: TurnRequest) -> TurnOutcome {
        let Some(spec) = self.models.get(request.participant) else {
            return TurnOutcome::Failed("unknown participant".into());
        };
        let actor = self.actors[request.participant].clone();
        let (key, run_id, participant) = (self.app_key, self.run_id.clone(), request.participant);
        let progress: Arc<dyn Fn(SubchatProgress) + Send + Sync> = Arc::new(move |event| {
            if let SubchatProgress::ToolStarted {
                name,
                arg_preview,
            } = event
            {
                registry::with(|r| {
                    if let Some(slot) = r
                        .entry(key, &run_id)
                        .and_then(|e| e.slots.get_mut(participant))
                    {
                        slot.activity = Some(name.clone());
                        if let Some(file) = tracked_file(&name, arg_preview.as_deref()) {
                            if !slot.files.contains(&file) && slot.files.len() < 50 {
                                slot.files.push(file);
                            }
                        }
                    }
                });
                crate::coordination::catalog_cache::invalidate_sources();
            }
        });
        let config = fork_config(
            &self.frozen,
            spec,
            &request.fork_chat_id,
            &actor,
            &self.control,
            Some(progress),
        );
        registry::with(|r| {
            if super::is_fork(&request.fork_chat_id)
                && r.entry(self.app_key, &self.run_id).is_some()
            {
                r.fork_configs
                    .insert(request.fork_chat_id.clone(), config.clone());
            }
        });
        let input = request.messages.clone();
        let run = crate::subchat::run_subchat(self.app.gcx.clone(), request.messages, config);
        // One stable file-activity actor per participant across its turns.
        let result = crate::file_activity::TOOL_ACTOR
            .scope(actor.id.clone(), run)
            .await;
        if self.control.aborted() {
            return TurnOutcome::Aborted;
        }
        match result {
            Ok(result) if result.aborted => TurnOutcome::Aborted,
            Ok(result) => match final_answer(&input, &result.messages) {
                Some(text) => {
                    if links_own_artifacts(&text, &request.fork_chat_id) {
                        // Preserve linked fork artifacts durably before the answer is published.
                        if let Err(error) = collab::published::capture(
                            &self.app,
                            &self.chat_id,
                            &request.fork_chat_id,
                            &text,
                        )
                        .await
                        {
                            registry::with(|r| {
                                if let Some(entry) = r.entry(self.app_key, &self.run_id) {
                                    entry.warnings.push(format!(
                                        "Artifact capture failed for {}: {error}",
                                        actor.name
                                    ));
                                }
                            });
                        }
                    }
                    TurnOutcome::Answer(text)
                }
                None => TurnOutcome::NoAnswer(format!(
                    "no final message without tool calls within {} step(s)",
                    protocol::FORK_MAX_STEPS
                )),
            },
            Err(error)
                if crate::chat::retry_policy::classify_llm_error_for_retry(&error)
                    .is_context_limit() =>
            {
                TurnOutcome::ContextLimit(error)
            }
            Err(error) => TurnOutcome::Failed(error),
        }
    }

    async fn apply(
        app: AppState,
        chat_id: String,
        run_id: String,
        change: RunChange,
    ) -> Result<(), String> {
        // One read-modify-write per run at a time (see `CommitSlot`).
        let slot = CommitSlot::claim(&chat_id, &run_id);
        let _commit = slot.lock.lock().await;
        let (mut run, _) = collab::run(&app, &chat_id, &run_id)
            .await?
            .ok_or_else(|| format!("run {run_id} no longer exists"))?;
        if run_status_terminal(&run.status) {
            return Err(TERMINAL_CONFLICT.to_string());
        }
        #[cfg(test)]
        commit_gate(&run_id).await;
        change.apply(&mut run);
        collab::update_run(&app, &chat_id, &run, change.reply.clone()).await
    }
}

/// `Backend` needs `'static` futures; the backend is shared behind an `Arc`.
pub(super) struct SharedForkBackend(pub Arc<ForkBackend>);

impl Backend for SharedForkBackend {
    fn contribute(&self, request: TurnRequest) -> BoxFuture<'static, TurnOutcome> {
        self.0.clone().run_turn(request).boxed()
    }

    fn commit(&self, change: RunChange) -> BoxFuture<'static, Result<(), String>> {
        ForkBackend::apply(
            self.0.app.clone(),
            self.0.chat_id.clone(),
            self.0.run_id.clone(),
            change,
        )
        .boxed()
    }

    fn requester_allowed(&self) -> BoxFuture<'static, Result<bool, String>> {
        let inner = self.0.clone();
        async move {
            let members =
                collab::http::members(&inner.app, &inner.chat_id, &inner.requester).await?;
            Ok(members.iter().any(|member| member.id == inner.requester.id))
        }
        .boxed()
    }

    fn status(&self) -> BoxFuture<'static, Result<Option<String>, String>> {
        let inner = self.0.clone();
        async move {
            Ok(collab::run(&inner.app, &inner.chat_id, &inner.run_id)
                .await?
                .map(|(run, _)| run.status))
        }
        .boxed()
    }
}

/// Commits for a run that has no live fork backend (start failures, named runs, recovery).
pub(super) async fn commit_once(
    app: &AppState,
    chat_id: &str,
    run_id: &str,
    change: RunChange,
) -> Result<(), String> {
    ForkBackend::apply(app.clone(), chat_id.to_string(), run_id.to_string(), change).await
}
