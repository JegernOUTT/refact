//! Host-native resources a supervised App view may read: bounded, typed projections of its own
//! chat's work state (`refact.<resource>`), each behind an explicit, revocable source grant.
//!
//! # Wire
//!
//! A registered, chat-bound host view asks with `params` (unknown fields are refused):
//!
//! ```json
//! {"resource": "goal", "limit": 20}
//! ```
//!
//! `resource` is one of `status`, `goal`, `tasks`, `questions`, `verification`, `agents`,
//! `worktree`, `usage` (the `refact.` prefix is accepted too); `limit` (1..=50, default 20) caps
//! list items. The answer is
//!
//! ```json
//! {"schema_version": 1, "resource": "goal", "source_id": "goal_feed", "revision": "<published>",
//!  "generated_at_ms": 0, "truncated": false, "data": {}}
//! ```
//!
//! # Authority
//!
//! Every query needs all of the following, and the grant and the published revision are checked
//! again after the projection is read, so a revocation or a publication meanwhile withholds it:
//!
//! - the view is bound to a chat and a binding (standalone views get nothing);
//! - the view's revision is the app's published revision;
//! - that published manifest declares a source whose driver is `{"type":"internal","topic":
//!   "refact.<resource>"}` and whose own permissions include `{"type":"internal","topic":
//!   "refact.<resource>"}`: a declaration confers nothing by itself;
//! - the project's source service holds exactly that definition for the app at that revision and
//!   the source is granted. In addition the operator must approve this resource for this live
//!   view and this grant generation. Neither a tool nor the frame can supply that approval;
//! - the binding still targets the app in the view's chat, in this project;
//! - the app's files and binding state may reach the chat's model provider under the effective
//!   privacy policy: what a view reads can flow back to that model through app events, staged
//!   context and binding state, so an app the provider may not receive is not a permitted conduit
//!   (an unavailable policy refuses too).
//!
//! # What is never projected
//!
//! Other chats' data (child agents appear only as records of the view's chat), child chat ids,
//! file paths or contents, commands (verification commands, their hints and evidence commands),
//! prompts, results and diffs of child agents, verifier replies and notes, tool output, answers to
//! questions or raw errors. Free text (including goal content, titles, verifier gaps and question
//! prompts) is bounded but may itself contain private details. Only approve a trusted App.
//!
//! Grants follow the source service: a grant holds for the source's exact configuration digest,
//! so a later publication that keeps that source byte-identical keeps its grant (a view of the
//! older revision is still refused). Pausing a source does not withhold resources; revoking does.
//!
//! The caller holds the runtime's activation lock: nothing here takes it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use refact_apps_core::{Permission, SourceDefinition, SourceDriver};
use refact_scheduler_core::sources::SourceViewStamp;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::agents::types::{AgentListFilter, BackgroundAgent};
use crate::app_state::AppState;
use crate::chat::types::ChatSession;

const SCHEMA_VERSION: u32 = 1;
const TOPIC_PREFIX: &str = "refact.";
const DEFAULT_LIMIT: usize = 20;
const MAX_LIMIT: usize = 50;
/// The serialized answer; list items are dropped from the end (and `truncated` set) beyond it.
const MAX_RESPONSE_BYTES: usize = 256 * 1024;
/// How long a query waits for its chat's session before it gives up (it never holds the session
/// while waiting for anything else).
const SESSION_WAIT: Duration = Duration::from_secs(2);
/// How often a grant read retries a busy source service before it gives up.
const GRANT_READ_ATTEMPTS: usize = 16;

const LABEL_CHARS: usize = 80;
const TITLE_CHARS: usize = 200;
const ITEM_CHARS: usize = 500;
const QUESTION_CHARS: usize = 1000;
const GOAL_CHARS: usize = 4000;
const OPTION_CHARS: usize = 200;
const GAP_CHARS: usize = 300;
const MAX_OPTIONS: usize = 20;
const MAX_QUESTIONS_PER_SET: usize = 10;
const MAX_GAPS: usize = 10;
const MAX_CRITERIA: usize = 50;

const REVISION_CHANGED: &str = "view published revision changed";
const NOT_DECLARED: &str = "resource not declared by app revision";
const NOT_GRANTED: &str = "resource not granted";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Resource {
    Status,
    Goal,
    Tasks,
    Questions,
    Verification,
    Agents,
    Worktree,
    Usage,
}

impl Resource {
    const ALL: [Resource; 8] = [
        Resource::Status,
        Resource::Goal,
        Resource::Tasks,
        Resource::Questions,
        Resource::Verification,
        Resource::Agents,
        Resource::Worktree,
        Resource::Usage,
    ];

    fn name(self) -> &'static str {
        match self {
            Resource::Status => "status",
            Resource::Goal => "goal",
            Resource::Tasks => "tasks",
            Resource::Questions => "questions",
            Resource::Verification => "verification",
            Resource::Agents => "agents",
            Resource::Worktree => "worktree",
            Resource::Usage => "usage",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        let name = name.strip_prefix(TOPIC_PREFIX).unwrap_or(name);
        Self::ALL
            .into_iter()
            .find(|resource| resource.name() == name)
    }

    /// The internal topic a granting source declares.
    fn topic(self) -> String {
        format!("{TOPIC_PREFIX}{}", self.name())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    resource: String,
    #[serde(default)]
    limit: Option<usize>,
}

fn parse_request(params: Value) -> Result<(Resource, usize), String> {
    let request: Request =
        serde_json::from_value(params).map_err(|e| format!("invalid resource query: {e}"))?;
    let resource = Resource::parse(&request.resource).ok_or("unsupported resource")?;
    let limit = match request.limit {
        None => DEFAULT_LIMIT,
        Some(limit) if (1..=MAX_LIMIT).contains(&limit) => limit,
        Some(_) => {
            return Err(format!(
                "invalid resource query: limit must be 1..={MAX_LIMIT}"
            ))
        }
    };
    Ok((resource, limit))
}

/// Answers a registered host view's query for one of its chat's resources (see the module docs).
pub(super) async fn query(
    app: &AppState,
    runtime: &super::AppRuntime,
    view: &super::views::View,
    params: Value,
) -> Result<Value, String> {
    let (resource, limit) = parse_request(params)?;
    let (Some(chat_id), Some(binding_id)) = (view.chat_id.as_deref(), view.binding_id) else {
        return Err("resource query requires a chat-bound view".into());
    };
    let (grant, stamp) = granted_source(runtime, view, resource).await?;
    if !view
        .resource_grants
        .get(resource.name())
        .is_some_and(|allowed| allowed.same_grant(stamp))
    {
        return Err(NOT_GRANTED.into());
    }
    super::validate_binding(app, runtime, view.app_id, Some(chat_id), Some(binding_id)).await?;
    let source_root = privacy_clearance(app, runtime, view.app_id, chat_id, binding_id).await?;
    let mut bound = Bound::default();
    let data = {
        let chat = BoundChat {
            chat_id,
            app_id: view.app_id,
            binding_id,
            source_root: source_root.as_path(),
        };
        match resource {
            Resource::Agents => {
                chat.read(app, |_| ()).await?;
                let records = agent_records(app, chat_id).await;
                agents(&records, limit, &mut bound)
            }
            Resource::Usage => {
                let mut usage = chat.read(app, usage_session).await?;
                let records = agent_records(app, chat_id).await;
                usage["agents"] = agent_usage(&records);
                usage
            }
            resource => {
                chat.read(app, |session| {
                    project_session(session, resource, limit, &mut bound)
                })
                .await?
            }
        }
    };
    // What was read is released only if the grant and the published revision still hold.
    confirm_grant(runtime, view, resource, &grant, stamp).await?;
    fit(json!({
        "schema_version": SCHEMA_VERSION,
        "resource": resource.name(),
        "source_id": grant.source_id,
        "revision": view.revision,
        "generated_at_ms": chrono::Utc::now().timestamp_millis().max(0),
        "truncated": bound.truncated,
        "data": data,
    }))
}

/// Whether `source` asks for `topic`: an internal driver on that topic carrying its own internal
/// permission for the same topic.
fn declares(source: &SourceDefinition, topic: &str) -> bool {
    matches!(&source.driver, SourceDriver::Internal { topic: declared, .. } if declared == topic)
        && source.permissions.iter().any(
            |permission| matches!(permission, Permission::Internal { topic: permitted, .. } if permitted == topic),
        )
}

fn same_definition(left: &SourceDefinition, right: &SourceDefinition) -> bool {
    match (serde_json::to_value(left), serde_json::to_value(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

/// The view's published revision's declarations of `resource`, read in one store transaction that
/// also checks that revision is still the published one.
async fn published_declarations(
    runtime: &super::AppRuntime,
    view: &super::views::View,
    resource: Resource,
) -> Result<Vec<SourceDefinition>, String> {
    let bundle = runtime
        .store
        .published_by_id(view.app_id, &view.revision)
        .await
        .map_err(|error| format!("{REVISION_CHANGED}: {error}"))?;
    let topic = resource.topic();
    Ok(bundle
        .manifest
        .sources
        .into_iter()
        .filter(|source| declares(source, &topic))
        .collect())
}

pub(super) async fn review_stamp(
    runtime: &super::AppRuntime,
    view: &super::views::View,
    name: &str,
) -> Result<SourceViewStamp, String> {
    let resource = Resource::parse(name)
        .filter(|r| r.name() == name)
        .ok_or(NOT_DECLARED)?;
    granted_source(runtime, view, resource)
        .await
        .map(|(_, stamp)| stamp)
}

/// The first granted source at the view's revision.
async fn granted_source(
    runtime: &super::AppRuntime,
    view: &super::views::View,
    resource: Resource,
) -> Result<(SourceDefinition, SourceViewStamp), String> {
    let declared = published_declarations(runtime, view, resource).await?;
    if declared.is_empty() {
        return Err(NOT_DECLARED.into());
    }
    for definition in declared {
        if let Some(stamp) = source_stamp(runtime, view, &definition).await? {
            return Ok((definition, stamp));
        }
    }
    Err(NOT_GRANTED.into())
}

/// Whether the source service holds exactly `definition` for the view's app at the view's revision
/// and the source is granted there.
async fn source_stamp(
    runtime: &super::AppRuntime,
    view: &super::views::View,
    definition: &SourceDefinition,
) -> Result<Option<SourceViewStamp>, String> {
    let app_id = view.app_id.to_string();
    let Ok(configured) = runtime
        .automation
        .source_snapshot(&app_id, &definition.source_id)
        .await
    else {
        return Ok(None);
    };
    if configured.app_revision.as_deref() != Some(view.revision.as_str())
        || !same_definition(&configured.definition, definition)
    {
        return Ok(None);
    }
    let ids = [definition.source_id.clone()];
    for _ in 0..GRANT_READ_ATTEMPTS {
        // A row exists only for a granted source of the app configured at this revision.
        if let Some(rows) = runtime
            .automation
            .try_view_snapshot(&app_id, &view.revision, &ids)
        {
            return Ok(rows
                .iter()
                .find(|row| row.source_id == definition.source_id)
                .and_then(|row| row.view_stamp()));
        }
        runtime.automation.wait_for_view_snapshot_access().await;
    }
    Err("resource grant state busy".into())
}

async fn confirm_grant(
    runtime: &super::AppRuntime,
    view: &super::views::View,
    resource: Resource,
    grant: &SourceDefinition,
    stamp: SourceViewStamp,
) -> Result<(), String> {
    let declared = published_declarations(runtime, view, resource).await?;
    if !declared
        .iter()
        .any(|definition| same_definition(definition, grant))
        || !source_stamp(runtime, view, grant)
            .await?
            .is_some_and(|current| current.same_grant(stamp))
    {
        return Err(NOT_GRANTED.into());
    }
    Ok(())
}

async fn lock_session(
    app: &AppState,
    chat_id: &str,
) -> Result<tokio::sync::OwnedMutexGuard<ChatSession>, String> {
    let session = app
        .chat
        .sessions
        .read()
        .await
        .get(chat_id)
        .cloned()
        .ok_or("binding chat unavailable")?;
    tokio::time::timeout(SESSION_WAIT, session.lock_owned())
        .await
        .map_err(|_| "binding chat busy".to_string())
}

/// Whether the app's files and the binding's state may reach the view chat's model provider; the
/// chat's recorded source root, which reads are checked against later.
async fn privacy_clearance(
    app: &AppState,
    runtime: &super::AppRuntime,
    app_id: Uuid,
    chat_id: &str,
    binding_id: Uuid,
) -> Result<PathBuf, String> {
    let (model, source_root) = {
        let session = lock_session(app, chat_id).await?;
        (
            session.thread.model.clone(),
            crate::coordination::scope::session_source_root(&*session)
                .ok_or("binding root unavailable")?,
        )
    };
    let caller = crate::coordination::scope::model_caller(app, chat_id, &model)
        .await
        .map_err(|e| e.message)?;
    let model = caller
        .model
        .map(|model| model.id)
        .filter(|id| !id.is_empty())
        .ok_or("resource query requires the chat's model")?;
    let paths = super::context::known_privacy_paths(runtime, app_id, Some(binding_id)).await?;
    let destination = crate::privacy::records::provider_destination(&model);
    crate::privacy::filename_filter::check_paths(
        &app.gcx,
        &destination,
        paths.iter().map(|path| path.as_path()),
    )
    .map_err(|error| format!("resource query withheld by privacy policy: {error}"))?;
    Ok(source_root)
}

/// The view's chat, read only while it is open, in the same project, and its binding still
/// targets the app.
struct BoundChat<'a> {
    chat_id: &'a str,
    app_id: Uuid,
    binding_id: Uuid,
    source_root: &'a Path,
}

impl BoundChat<'_> {
    async fn read<T>(
        &self,
        app: &AppState,
        read: impl FnOnce(&ChatSession) -> T,
    ) -> Result<T, String> {
        let session = lock_session(app, self.chat_id).await?;
        if session.closed {
            return Err("binding chat unavailable".into());
        }
        let bound = session
            .thread
            .app_workspace
            .as_ref()
            .and_then(|stored| stored.supported())
            .filter(|workspace| workspace.validate().is_ok())
            .is_some_and(|workspace| {
                workspace
                    .bindings
                    .iter()
                    .any(|b| b.binding_id == self.binding_id && b.app_id == self.app_id)
            });
        if !bound {
            return Err("binding does not target app".into());
        }
        if crate::coordination::scope::session_source_root(&*session).as_deref()
            != Some(self.source_root)
        {
            return Err("binding belongs to another project".into());
        }
        Ok(read(&*session))
    }
}

/// The view chat's own child agents: running ones and those finished within the registry's
/// default window.
async fn agent_records(app: &AppState, chat_id: &str) -> Vec<BackgroundAgent> {
    app.agents
        .list_for_parent(chat_id, AgentListFilter::default())
        .await
}

/// Bounds text and lists and remembers whether anything was cut.
#[derive(Default)]
struct Bound {
    truncated: bool,
}

impl Bound {
    fn text(&mut self, value: &str, max_chars: usize) -> String {
        let mut chars = value.chars();
        let kept: String = chars.by_ref().take(max_chars).collect();
        if chars.next().is_some() {
            self.truncated = true;
        }
        kept
    }

    fn optional(&mut self, value: Option<&str>, max_chars: usize) -> Option<String> {
        value.map(|value| self.text(value, max_chars))
    }

    fn take<'a, T>(&mut self, items: &'a [T], max: usize) -> &'a [T] {
        if items.len() > max {
            self.truncated = true;
            &items[..max]
        } else {
            items
        }
    }
}

/// The wire name of a serialized enum.
fn wire(value: &impl serde::Serialize) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

fn project_session(
    session: &ChatSession,
    resource: Resource,
    limit: usize,
    bound: &mut Bound,
) -> Value {
    match resource {
        Resource::Status => status(session, bound),
        Resource::Goal => goal(session, bound),
        Resource::Tasks => tasks(session, limit, bound),
        Resource::Questions => questions(session, limit, bound),
        Resource::Verification => verification(session, limit, bound),
        Resource::Worktree => worktree(session, bound),
        Resource::Usage => usage_session(session),
        Resource::Agents => Value::Null,
    }
}

fn pending_question_sets(
    session: &ChatSession,
) -> impl Iterator<Item = &refact_chat_api::PendingQuestionSet> {
    session
        .pending_questions
        .iter()
        .filter(|set| set.status == refact_chat_api::PendingQuestionStatus::Pending)
}

fn status(session: &ChatSession, bound: &mut Bound) -> Value {
    json!({
        "title": bound.text(&session.thread.title, TITLE_CHARS),
        "state": session.runtime.state.to_string(),
        "paused": session.runtime.paused,
        "queue_size": session.command_queue.len(),
        "goal_active": session.goal_active,
        "goal_status": session.goal_status.as_ref().map(wire),
        "pending_question_sets": pending_question_sets(session).count(),
        "pause_reason_count": session.runtime.pause_reasons.len(),
        "has_error": session.runtime.error.is_some(),
        "is_compressing": session.is_compressing,
    })
}

fn task_counts(tasks: &[refact_chat_api::GoalTask]) -> Value {
    use refact_chat_api::GoalTaskStatus;
    let count = |status: GoalTaskStatus| tasks.iter().filter(|t| t.status == status).count();
    json!({
        "pending": count(GoalTaskStatus::Pending),
        "in_progress": count(GoalTaskStatus::InProgress),
        "completed": count(GoalTaskStatus::Completed),
        "failed": count(GoalTaskStatus::Failed),
    })
}

fn goal_tasks(session: &ChatSession) -> &[refact_chat_api::GoalTask] {
    session
        .goal
        .as_ref()
        .and_then(|goal| goal.tasks.as_deref())
        .unwrap_or_default()
}

fn goal(session: &ChatSession, bound: &mut Bound) -> Value {
    use refact_chat_api::GoalWaitSubject;
    let Some(goal) = session.goal.as_ref() else {
        return json!({"present": false});
    };
    let wait = goal.wait.as_ref().map(|wait| {
        let kind = match &wait.subject {
            GoalWaitSubject::Process {
                ..
            } => "process",
            GoalWaitSubject::Child {
                ..
            } => "child",
            GoalWaitSubject::Event {
                ..
            } => "event",
            GoalWaitSubject::Deadline {
                ..
            } => "deadline",
        };
        json!({"kind": kind, "since_ms": wait.since_ms, "deadline_ms": wait.deadline_ms})
    });
    json!({
        "present": true,
        "status": wire(&goal.status),
        "active": goal.active,
        "revision": goal.revision,
        "version": goal.version,
        "content": bound.text(&goal.content, GOAL_CHARS),
        "plan_present": goal.plan.is_some(),
        "criteria_count": goal.criteria.len(),
        "task_counts": task_counts(goal_tasks(session)),
        "wait": wait,
        "stop_reason": bound.optional(goal.stop_reason.as_deref(), ITEM_CHARS),
        "budget": {
            "max_turns": goal.budget.max_turns,
            "max_minutes": goal.budget.max_minutes,
            "max_tokens": goal.budget.max_tokens,
            "max_cost_cents": goal.budget.max_cost_cents,
        },
        "progress": {
            "turns_used": goal.progress.turns_used,
            "tokens_used": goal.progress.tokens_used,
            "cost_used_cents": goal.progress.cost_used_cents,
            "started_at_ms": goal.progress.started_at_ms,
        },
    })
}

fn tasks(session: &ChatSession, limit: usize, bound: &mut Bound) -> Value {
    let tasks = goal_tasks(session);
    let mut items = Vec::new();
    for task in bound.take(tasks, limit) {
        items.push(json!({
            "id": bound.text(&task.id, LABEL_CHARS),
            "content": bound.text(&task.content, ITEM_CHARS),
            "status": wire(&task.status),
        }));
    }
    json!({
        "goal_present": session.goal.is_some(),
        "total": tasks.len(),
        "counts": task_counts(tasks),
        "items": items,
    })
}

fn questions(session: &ChatSession, limit: usize, bound: &mut Bound) -> Value {
    let pending: Vec<_> = pending_question_sets(session).collect();
    let mut items = Vec::new();
    for set in bound.take(&pending, limit) {
        let mut questions = Vec::new();
        for question in bound.take(&set.questions, MAX_QUESTIONS_PER_SET) {
            let options = match question.options.as_deref() {
                Some(options) => {
                    let mut kept = Vec::new();
                    for option in bound.take(options, MAX_OPTIONS) {
                        kept.push(bound.text(option, OPTION_CHARS));
                    }
                    Some(kept)
                }
                None => None,
            };
            questions.push(json!({
                "id": bound.text(&question.id, LABEL_CHARS),
                "type": bound.text(&question.question_type, LABEL_CHARS),
                "text": bound.text(&question.text, QUESTION_CHARS),
                "options": options,
            }));
        }
        items.push(json!({
            "set_id": bound.text(&set.tool_call_id, LABEL_CHARS),
            "asked_at_ms": set.asked_at_ms,
            "question_count": set.questions.len(),
            "questions": questions,
        }));
    }
    json!({"pending_sets": pending.len(), "items": items})
}

fn verification(session: &ChatSession, limit: usize, bound: &mut Bound) -> Value {
    let Some(goal) = session.goal.as_ref() else {
        return json!({"goal_present": false});
    };
    let latest = goal.attempts.last();
    let verdicts = latest
        .map(|attempt| attempt.criteria_verdicts.as_slice())
        .unwrap_or_default();
    let verdict_of = |id: &str| verdicts.iter().find(|verdict| verdict.id == id);
    let (mut met, mut unmet, mut unknown) = (0usize, 0usize, 0usize);
    for criterion in &goal.criteria {
        match verdict_of(criterion.id.as_str()) {
            Some(verdict) if verdict.met => met += 1,
            Some(_) => unmet += 1,
            None => unknown += 1,
        }
    }
    let mut criteria = Vec::new();
    for criterion in bound.take(&goal.criteria, limit.min(MAX_CRITERIA)) {
        let verdict = verdict_of(criterion.id.as_str());
        criteria.push(json!({
            "id": bound.text(&criterion.id, LABEL_CHARS),
            "text": bound.text(&criterion.text, ITEM_CHARS),
            "met": verdict.map(|verdict| verdict.met),
            "source": verdict.map(|verdict| verdict.source.label()),
            "exit_code": verdict
                .and_then(|verdict| verdict.evidence.as_ref())
                .and_then(|evidence| evidence.exit_code),
        }));
    }
    let latest = match latest {
        Some(attempt) => {
            let mut gaps = Vec::new();
            for gap in bound.take(&attempt.gaps, MAX_GAPS) {
                gaps.push(bound.text(gap, GAP_CHARS));
            }
            json!({
                "at_ms": attempt.at_ms,
                "trigger": bound.text(&attempt.trigger, LABEL_CHARS),
                "verdict": bound.text(&attempt.verdict, LABEL_CHARS),
                "gap_count": attempt.gaps.len(),
                "gaps": gaps,
            })
        }
        None => Value::Null,
    };
    json!({
        "goal_present": true,
        "goal_status": wire(&goal.status),
        "summary": {
            "total": goal.criteria.len(),
            "met": met,
            "unmet": unmet,
            "unknown": unknown,
        },
        "criteria": criteria,
        "attempt_count": goal.attempts.len(),
        "latest_attempt": latest,
    })
}

fn worktree(session: &ChatSession, bound: &mut Bound) -> Value {
    let Some(worktree) = session.thread.worktree.as_ref() else {
        return json!({"attached": false});
    };
    json!({
        "attached": true,
        "id": bound.text(&worktree.id, LABEL_CHARS),
        "kind": bound.text(&worktree.kind, LABEL_CHARS),
        "branch": bound.optional(worktree.branch.as_deref(), TITLE_CHARS),
        "base_branch": bound.optional(worktree.base_branch.as_deref(), TITLE_CHARS),
        "base_commit": worktree
            .base_commit
            .as_deref()
            .map(|commit| commit.chars().take(12).collect::<String>()),
        "enforce": worktree.enforce,
    })
}

fn usage_session(session: &ChatSession) -> Value {
    let (mut prompt, mut completion, mut total, mut cache_read, mut cache_creation) =
        (0u64, 0u64, 0u64, 0u64, 0u64);
    let (mut metered_usd, mut metered_messages) = (0f64, 0usize);
    for usage in session.messages.iter().filter_map(|m| m.usage.as_ref()) {
        prompt = prompt.saturating_add(usage.prompt_tokens as u64);
        completion = completion.saturating_add(usage.completion_tokens as u64);
        total = total.saturating_add(usage.total_tokens as u64);
        cache_read = cache_read.saturating_add(usage.cache_read_tokens.unwrap_or(0) as u64);
        cache_creation =
            cache_creation.saturating_add(usage.cache_creation_tokens.unwrap_or(0) as u64);
        if let Some(metering) = usage.metering_usd.as_ref() {
            metered_usd += metering.total_usd;
            metered_messages += 1;
        }
    }
    json!({
        "messages": {
            "prompt_tokens": prompt,
            "completion_tokens": completion,
            "total_tokens": total,
            "cache_read_tokens": cache_read,
            "cache_creation_tokens": cache_creation,
            "metered_usd": (metered_messages > 0).then_some(metered_usd),
        },
        "context": {
            "tokens": session.provider_context_tokens,
            "cap": session.thread.context_tokens_cap,
            "stale": session.provider_usage_stale,
        },
        "goal": session.goal.as_ref().map(|goal| json!({
            "turns_used": goal.progress.turns_used,
            "tokens_used": goal.progress.tokens_used,
            "cost_used_cents": goal.progress.cost_used_cents,
        })),
    })
}

fn agents(records: &[BackgroundAgent], limit: usize, bound: &mut Bound) -> Value {
    let mut counts = Map::new();
    for record in records {
        let count = counts
            .entry(record.status.as_str())
            .or_insert_with(|| json!(0));
        *count = json!(count.as_u64().unwrap_or(0) + 1);
    }
    let mut items = Vec::new();
    for record in bound.take(records, limit) {
        items.push(json!({
            "agent_id": bound.text(&record.agent_id, LABEL_CHARS),
            "kind": record.kind.as_str(),
            "status": record.status.as_str(),
            "paused": record.is_paused(),
            "title": bound.text(&record.title, TITLE_CHARS),
            "step_count": record.step_count,
            "current_tool": bound.optional(record.current_tool.as_deref(), LABEL_CHARS),
            "plan_present": record.plan_present,
            "pending_questions": record
                .questions
                .iter()
                .filter(|question| question.state == refact_chat_api::QuestionState::Pending)
                .count(),
            "tokens_used": record.tokens_used,
            "cost_usd": record.cost_usd,
            "merge_status": bound.optional(record.merge_status.as_deref(), LABEL_CHARS),
            "worktree_branch": bound.optional(record.worktree_branch.as_deref(), TITLE_CHARS),
            "has_error": record.error.is_some(),
            "edited_file_count": record.edited_files.len(),
            "target_file_count": record.target_files.len(),
            "created_at": record.created_at.to_rfc3339(),
            "started_at": record.started_at.map(|at| at.to_rfc3339()),
            "finished_at": record.finished_at.map(|at| at.to_rfc3339()),
            "last_update_at": record.last_update_at.to_rfc3339(),
        }));
    }
    json!({"total": records.len(), "counts": counts, "items": items})
}

fn agent_usage(records: &[BackgroundAgent]) -> Value {
    let tokens = records
        .iter()
        .fold(0u64, |sum, record| sum.saturating_add(record.tokens_used));
    let costs: Vec<f64> = records
        .iter()
        .filter_map(|record| record.cost_usd)
        .collect();
    json!({
        "count": records.len(),
        "tokens_used": tokens,
        "cost_usd": (!costs.is_empty()).then(|| costs.iter().sum::<f64>()),
    })
}

/// Keeps the serialized answer within its byte limit by dropping list items from the end.
fn fit(mut response: Value) -> Result<Value, String> {
    loop {
        let size = serde_json::to_vec(&response)
            .map_err(|error| error.to_string())?
            .len();
        if size <= MAX_RESPONSE_BYTES {
            return Ok(response);
        }
        let items = response
            .get_mut("data")
            .and_then(|data| data.get_mut("items"))
            .and_then(Value::as_array_mut);
        match items {
            Some(items) if !items.is_empty() => {
                items.pop();
                response["truncated"] = json!(true);
            }
            _ => return Err("resource projection exceeds its size limit".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call_validation::{ChatMessage, ChatUsage};
    use refact_chat_api::{
        CriterionEvidence, CriterionVerdict, GoalAttempt, GoalCriterion, GoalSnapshot, GoalStatus,
        VerdictSource,
    };

    fn internal(source_id: &str, topic: &str, permission: Option<&str>) -> SourceDefinition {
        let permissions = match permission {
            Some(topic) => json!([{"type": "internal", "topic": topic}]),
            None => json!([]),
        };
        serde_json::from_value(json!({
            "source_id": source_id,
            "channel": "work",
            "driver": {"type": "internal", "topic": topic},
            "permissions": permissions,
        }))
        .unwrap()
    }

    #[test]
    fn a_query_names_one_supported_resource_with_a_bounded_limit() {
        assert_eq!(
            parse_request(json!({"resource": "goal"})).unwrap(),
            (Resource::Goal, DEFAULT_LIMIT)
        );
        assert_eq!(
            parse_request(json!({"resource": "refact.agents", "limit": MAX_LIMIT})).unwrap(),
            (Resource::Agents, MAX_LIMIT)
        );
        for resource in Resource::ALL {
            assert_eq!(
                parse_request(json!({"resource": resource.topic()}))
                    .unwrap()
                    .0,
                resource
            );
        }
        for unknown in ["secrets", "refact.files", "refact.", "GOAL"] {
            assert_eq!(
                parse_request(json!({"resource": unknown})).unwrap_err(),
                "unsupported resource",
                "{unknown}"
            );
        }
        for invalid in [
            json!({"resource": "goal", "path": "/etc/passwd"}),
            json!({"resource": "goal", "limit": 0}),
            json!({"resource": "goal", "limit": MAX_LIMIT + 1}),
            json!({"resource": "goal", "limit": -1}),
            json!({"limit": 5}),
            json!("goal"),
        ] {
            assert!(
                parse_request(invalid.clone())
                    .unwrap_err()
                    .starts_with("invalid resource query"),
                "{invalid}"
            );
        }
    }

    #[test]
    fn only_an_internal_driver_with_its_own_matching_permission_declares_a_resource() {
        let topic = Resource::Goal.topic();
        assert!(declares(&internal("feed", &topic, Some(&topic)), &topic));
        assert!(!declares(&internal("feed", &topic, None), &topic));
        assert!(!declares(
            &internal("feed", &topic, Some("refact.agents")),
            &topic
        ));
        assert!(!declares(
            &internal("feed", "refact.agents", Some(&topic)),
            &topic
        ));
        let manual: SourceDefinition = serde_json::from_value(json!({
            "source_id": "feed",
            "channel": "work",
            "driver": {"type": "manual"},
            "permissions": [{"type": "internal", "topic": topic}],
        }))
        .unwrap();
        assert!(!declares(&manual, &topic));
    }

    fn usage_message(prompt: usize, completion: usize, usd: Option<f64>) -> ChatMessage {
        let mut usage = json!({
            "prompt_tokens": prompt,
            "completion_tokens": completion,
            "total_tokens": prompt + completion,
            "cache_read_input_tokens": 10,
        });
        if let Some(usd) = usd {
            usage["metering_usd"] =
                json!({"prompt_usd": 0.0, "generated_usd": 0.0, "total_usd": usd});
        }
        ChatMessage {
            role: "assistant".into(),
            usage: Some(serde_json::from_value::<ChatUsage>(usage).unwrap()),
            ..Default::default()
        }
    }

    fn work_session() -> ChatSession {
        let mut session = ChatSession::new("projection-chat".into());
        session.thread.title = "Dashboard work".into();
        let tasks = (0..30)
            .map(|i| {
                serde_json::from_value(json!({
                    "id": format!("t{i}"),
                    "content": format!("task {i}"),
                    "status": if i < 3 { "completed" } else { "pending" },
                }))
                .unwrap()
            })
            .collect();
        session.goal = Some(GoalSnapshot {
            content: "g".repeat(GOAL_CHARS + 10),
            active: true,
            status: GoalStatus::Verifying,
            tasks: Some(tasks),
            criteria: vec![
                GoalCriterion {
                    id: "C1".into(),
                    text: "Tests pass".into(),
                    verify_hint: Some("HINT-PROSE".into()),
                    verify_command: Some("cat /home/someone/.ssh/id_rsa".into()),
                    ..Default::default()
                },
                GoalCriterion {
                    id: "C2".into(),
                    text: "Docs updated".into(),
                    ..Default::default()
                },
                GoalCriterion {
                    id: "C3".into(),
                    text: "Reviewed".into(),
                    ..Default::default()
                },
            ],
            attempts: vec![GoalAttempt {
                at_ms: 7,
                trigger: "completion".into(),
                verdict: "not_met".into(),
                gaps: (0..MAX_GAPS + 2).map(|i| format!("gap {i}")).collect(),
                verifier_reply: "VERIFIER-PROSE".into(),
                criteria_verdicts: vec![
                    CriterionVerdict {
                        id: "C1".into(),
                        met: true,
                        note: "NOTE-PROSE".into(),
                        source: VerdictSource::Measured,
                        evidence: Some(CriterionEvidence {
                            spec_id: "spec".into(),
                            command: "cargo test --secret-cmd".into(),
                            exit_code: Some(0),
                            verdict: "met".into(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    CriterionVerdict {
                        id: "C2".into(),
                        met: false,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }],
            ..Default::default()
        });
        session.goal_active = true;
        session.pending_questions = serde_json::from_value(json!([
            {"tool_call_id": "call-pending", "asked_at_ms": 5, "status": "pending",
             "questions": [{"id": "q1", "type": "single_select", "text": "Pick a layout",
                            "options": ["grid", "list"]}]},
            {"tool_call_id": "call-answered", "asked_at_ms": 3, "status": "answered",
             "questions": [{"id": "q2", "type": "free_text", "text": "ALREADY-ANSWERED"}],
             "answers": [{"id": "q2", "answer": "ANSWER-SECRET"}]},
        ]))
        .unwrap();
        session.thread.worktree = Some(
            serde_json::from_value(json!({
                "id": "wt-1", "kind": "chat",
                "root": "/home/someone/private-checkout",
                "source_workspace_root": "/home/someone/project",
                "repo_root": "/home/someone/project",
                "branch": "refact/chat/1", "base_branch": "main",
                "base_commit": "0123456789abcdef0123", "enforce": true,
            }))
            .unwrap(),
        );
        session.messages = vec![
            ChatMessage {
                role: "user".into(),
                ..Default::default()
            },
            usage_message(100, 20, Some(0.25)),
            usage_message(50, 5, None),
        ];
        session.provider_context_tokens = Some(4000);
        session
    }

    #[tokio::test]
    async fn session_projections_are_bounded_and_carry_no_commands_prose_answers_or_paths() {
        let session = work_session();
        let project = |resource: Resource, limit: usize| {
            let mut bound = Bound::default();
            let value = project_session(&session, resource, limit, &mut bound);
            (value, bound.truncated)
        };

        let (goal, truncated) = project(Resource::Goal, DEFAULT_LIMIT);
        assert!(truncated, "an over-long goal must be reported as cut");
        assert_eq!(
            goal["content"].as_str().unwrap().chars().count(),
            GOAL_CHARS
        );
        assert_eq!(goal["status"], "verifying");
        assert_eq!(
            goal["task_counts"],
            json!({"pending": 27, "in_progress": 0, "completed": 3, "failed": 0})
        );
        assert_eq!(goal["criteria_count"], 3);

        let (tasks, truncated) = project(Resource::Tasks, 5);
        assert!(truncated);
        assert_eq!(tasks["total"], 30);
        assert_eq!(tasks["items"].as_array().unwrap().len(), 5);
        assert_eq!(
            tasks["items"][0],
            json!({"id": "t0", "content": "task 0", "status": "completed"})
        );

        let (questions, _) = project(Resource::Questions, DEFAULT_LIMIT);
        assert_eq!(
            questions,
            json!({"pending_sets": 1, "items": [{
                "set_id": "call-pending", "asked_at_ms": 5, "question_count": 1,
                "questions": [{"id": "q1", "type": "single_select", "text": "Pick a layout",
                               "options": ["grid", "list"]}],
            }]})
        );

        let (verification, truncated) = project(Resource::Verification, DEFAULT_LIMIT);
        assert!(truncated, "gaps beyond the cap must be reported as cut");
        assert_eq!(
            verification["summary"],
            json!({"total": 3, "met": 1, "unmet": 1, "unknown": 1})
        );
        assert_eq!(
            verification["criteria"][0],
            json!({"id": "C1", "text": "Tests pass", "met": true, "source": "measured",
                   "exit_code": 0})
        );
        assert_eq!(verification["criteria"][2]["met"], Value::Null);
        assert_eq!(verification["latest_attempt"]["gap_count"], MAX_GAPS + 2);
        assert_eq!(
            verification["latest_attempt"]["gaps"]
                .as_array()
                .unwrap()
                .len(),
            MAX_GAPS
        );

        let (worktree, _) = project(Resource::Worktree, DEFAULT_LIMIT);
        assert_eq!(
            worktree,
            json!({"attached": true, "id": "wt-1", "kind": "chat", "branch": "refact/chat/1",
                   "base_branch": "main", "base_commit": "0123456789ab", "enforce": true})
        );

        let (usage, _) = project(Resource::Usage, DEFAULT_LIMIT);
        assert_eq!(
            usage["messages"],
            json!({"prompt_tokens": 150, "completion_tokens": 25, "total_tokens": 175,
                   "cache_read_tokens": 20, "cache_creation_tokens": 0, "metered_usd": 0.25})
        );
        assert_eq!(usage["context"]["tokens"], 4000);

        let (status, _) = project(Resource::Status, DEFAULT_LIMIT);
        assert_eq!(status["title"], "Dashboard work");
        assert_eq!(status["pending_question_sets"], 1);
        assert_eq!(status["goal_active"], true);
        assert!(status["state"].is_string());

        let everything = json!([
            goal,
            tasks,
            questions,
            verification,
            worktree,
            usage,
            status
        ])
        .to_string();
        for withheld in [
            "id_rsa",
            "HINT-PROSE",
            "VERIFIER-PROSE",
            "NOTE-PROSE",
            "secret-cmd",
            "ALREADY-ANSWERED",
            "ANSWER-SECRET",
            "/home/someone",
        ] {
            assert!(
                !everything.contains(withheld),
                "{withheld} reached a projection"
            );
        }
    }

    #[test]
    fn an_oversized_answer_drops_items_and_says_so() {
        let item = json!({"text": "x".repeat(4096)});
        let answer = fit(json!({
            "truncated": false,
            "data": {"items": vec![item; 2 * MAX_RESPONSE_BYTES / 4096]},
        }))
        .unwrap();
        assert_eq!(answer["truncated"], true);
        assert!(serde_json::to_vec(&answer).unwrap().len() <= MAX_RESPONSE_BYTES);
        assert!(!answer["data"]["items"].as_array().unwrap().is_empty());
        assert!(fit(json!({"data": {"text": "x".repeat(MAX_RESPONSE_BYTES)}})).is_err());
    }

    #[cfg(unix)]
    mod granted {
        use std::sync::Arc;

        use tokio::sync::Mutex;

        use super::*;
        use crate::agents::types::{BgAgentKind, CreateAgentRequest};
        use crate::apps::{execute, execute_tool_source_control, Caller, Command};

        const CHAT: &str = "resource-chat";
        const OTHER_CHAT: &str = "resource-other-chat";
        const MODEL: &str = "test/model";

        fn workspace(app_id: Uuid, bindings: &[Uuid]) -> Value {
            let bindings: Vec<_> = bindings
                .iter()
                .map(|binding| json!({"binding_id": binding, "app_id": app_id}))
                .collect();
            let mut tabs = vec![json!({"kind": "chat", "ref": "self"})];
            tabs.extend(
                bindings
                    .iter()
                    .map(|b| json!({"kind": "app", "binding_id": b["binding_id"]})),
            );
            json!({"schema_version": 1, "revision": 1, "bindings": bindings,
                   "layout": {"kind": "leaf", "tabs": tabs, "active": 0}})
        }

        /// A published app declaring resource sources, its chat-bound view, the chat with a goal
        /// and a child agent, and another chat of the same project with its own.
        struct Fixture {
            _dir: tempfile::TempDir,
            _stream: crate::event_bus_core::hub::Connection,
            app: AppState,
            runtime: Arc<crate::apps::AppRuntime>,
            id: Uuid,
            revision: String,
            session: Arc<Mutex<ChatSession>>,
            view: crate::apps::views::View,
            view_id: Uuid,
            token: String,
        }

        impl Fixture {
            async fn new() -> Self {
                let dir = tempfile::tempdir().unwrap();
                let project = dir.path().join("project");
                std::fs::create_dir(&project).unwrap();
                let project = project.canonicalize().unwrap();
                let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
                    dir.path().join("cache"),
                    dir.path().join("config"),
                )
                .await;
                *gcx.documents_state.workspace_folders.lock().unwrap() = vec![project.clone()];
                let (_root, _) = crate::caps::project_model_defaults_state(gcx.clone()).await;
                let mut caps = crate::caps::CodeAssistantCaps::default();
                caps.chat_models.insert(
                    MODEL.into(),
                    Arc::new(crate::caps::ChatModelRecord {
                        base: crate::caps::BaseModelRecord {
                            id: MODEL.into(),
                            ..Default::default()
                        },
                        ..Default::default()
                    }),
                );
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs();
                crate::global_context::tests::install_stamped_caps(&gcx, Arc::new(caps), now).await;
                let app = AppState::from_gcx(gcx).await;
                let runtime = crate::apps::runtime(&app, &Caller::Host).await.unwrap();

                let mut created = runtime
                    .store
                    .create("resource-board", "Resource board")
                    .await
                    .unwrap();
                created.manifest.sources = vec![
                    internal("goal_feed", "refact.goal", Some("refact.goal")),
                    internal("agents_feed", "refact.agents", Some("refact.agents")),
                    internal("worktree_feed", "refact.worktree", Some("refact.worktree")),
                    // Declarations that ask for nothing: a permission for another topic, none.
                    internal("tasks_feed", "refact.tasks", Some("refact.status")),
                    internal("questions_feed", "refact.questions", None),
                ];
                let draft = runtime
                    .store
                    .write_file(
                        "resource-board",
                        "app.json",
                        serde_json::to_vec(&created.manifest).unwrap(),
                        &created.revision,
                    )
                    .await
                    .unwrap();
                let id = draft.manifest.app_id;
                execute(
                    &app,
                    Caller::Host,
                    Command::Publish {
                        app_id: id,
                        expected_revision: draft.revision,
                    },
                )
                .await
                .unwrap();
                let revision = runtime
                    .store
                    .published("resource-board")
                    .await
                    .unwrap()
                    .revision;

                let binding = Uuid::new_v4();
                let mut session = ChatSession::new(CHAT.into());
                session.thread.model = MODEL.into();
                session.work_project_root = Some(project.clone());
                session.thread.app_workspace =
                    Some(serde_json::from_value(workspace(id, &[binding])).unwrap());
                session.goal = Some(GoalSnapshot {
                    content: "Ship the work dashboard".into(),
                    active: true,
                    tasks: Some(
                        serde_json::from_value(json!([
                            {"id": "t1", "content": "Wire the view", "status": "in_progress"}
                        ]))
                        .unwrap(),
                    ),
                    criteria: vec![GoalCriterion {
                        id: "C1".into(),
                        text: "Dashboard renders".into(),
                        verify_command: Some("cat /srv/secret-token".into()),
                        ..Default::default()
                    }],
                    ..Default::default()
                });
                let session = Arc::new(Mutex::new(session));
                app.chat
                    .sessions
                    .write()
                    .await
                    .insert(CHAT.into(), session.clone());
                let mut other = ChatSession::new(OTHER_CHAT.into());
                other.thread.model = MODEL.into();
                other.work_project_root = Some(project.clone());
                other.goal = Some(GoalSnapshot {
                    content: "OTHER CHAT GOAL".into(),
                    ..Default::default()
                });
                app.chat
                    .sessions
                    .write()
                    .await
                    .insert(OTHER_CHAT.into(), Arc::new(Mutex::new(other)));
                for (parent, title, prompt) in [
                    (CHAT, "Index worker", "CHILD PROMPT TEXT"),
                    (OTHER_CHAT, "Foreign worker", "FOREIGN PROMPT TEXT"),
                ] {
                    app.agents
                        .create(CreateAgentRequest {
                            parent_chat_id: parent.into(),
                            parent_root_chat_id: Some(parent.into()),
                            parent_tool_call_id: None,
                            kind: BgAgentKind::Subagent,
                            config_name: "subagent".into(),
                            title: title.into(),
                            prompt: prompt.into(),
                            target_files: vec!["src/private_module.rs".into()],
                            model: MODEL.into(),
                            model_type: None,
                            goal_summary: None,
                            plan_present: false,
                            worktree_id: None,
                            worktree_branch: None,
                        })
                        .await
                        .unwrap();
                }

                let (stream, view_id, _) =
                    crate::apps::subscribe_view(&app, Some(CHAT), id, Some(binding)).await;
                let registered = execute(
                    &app,
                    Caller::HostChat {
                        chat_id: CHAT.into(),
                    },
                    Command::ViewRegister {
                        view_id,
                        app_id: id,
                        chat_id: Some(CHAT.into()),
                        binding_id: Some(binding),
                    },
                )
                .await
                .unwrap();
                let view = runtime
                    .views
                    .lock()
                    .await
                    .check(view_id, registered["view_token"].as_str())
                    .unwrap();
                Self {
                    _dir: dir,
                    _stream: stream,
                    app,
                    runtime,
                    id,
                    revision,
                    session,
                    view,
                    view_id,
                    token: registered["view_token"].as_str().unwrap().into(),
                }
            }

            /// Grants or revokes `source` through the app tool's human-approved control path.
            async fn control(&self, source: &str, operation: &str) {
                execute_tool_source_control(
                    &self.app,
                    Caller::Tool {
                        chat_id: CHAT.into(),
                        model: Some(MODEL.into()),
                    },
                    self.id,
                    source.into(),
                    operation.into(),
                    &self.revision,
                )
                .await
                .unwrap();
            }

            async fn review(
                &self,
                resource: &str,
                allow: bool,
                caller: Caller,
            ) -> Result<Value, String> {
                execute(
                    &self.app,
                    caller,
                    Command::ViewResource {
                        view_id: self.view_id,
                        view_token: self.token.clone(),
                        expected_revision: self.revision.clone(),
                        resource: resource.into(),
                        allow,
                    },
                )
                .await
            }

            async fn allow(&self, resource: &str) {
                self.review(
                    resource,
                    true,
                    Caller::HostChat {
                        chat_id: CHAT.into(),
                    },
                )
                .await
                .unwrap();
            }

            async fn ask(&self, resource: &str) -> Result<Value, String> {
                let current = self
                    .runtime
                    .views
                    .lock()
                    .await
                    .check(self.view_id, Some(&self.token))?;
                query(
                    &self.app,
                    &self.runtime,
                    &current,
                    json!({"resource": resource}),
                )
                .await
            }
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn only_declared_granted_sources_answer_and_only_for_the_views_own_chat() {
            let fx = Fixture::new().await;
            assert_eq!(fx.ask("goal").await.unwrap_err(), NOT_GRANTED);
            assert_eq!(fx.ask("tasks").await.unwrap_err(), NOT_DECLARED);
            assert_eq!(fx.ask("questions").await.unwrap_err(), NOT_DECLARED);
            assert_eq!(fx.ask("status").await.unwrap_err(), NOT_DECLARED);

            fx.control("goal_feed", "grant").await;
            assert_eq!(fx.ask("goal").await.unwrap_err(), NOT_GRANTED);
            for caller in [
                Caller::Host,
                Caller::Tool {
                    chat_id: CHAT.into(),
                    model: Some(MODEL.into()),
                },
                Caller::HostChat {
                    chat_id: OTHER_CHAT.into(),
                },
            ] {
                assert!(fx.review("goal", true, caller).await.is_err());
            }
            fx.allow("goal").await;
            let goal = fx.ask("goal").await.unwrap();
            assert_eq!(goal["schema_version"], SCHEMA_VERSION);
            assert_eq!(goal["resource"], "goal");
            assert_eq!(goal["source_id"], "goal_feed");
            assert_eq!(goal["revision"], json!(fx.revision));
            assert_eq!(goal["data"]["content"], "Ship the work dashboard");
            assert_eq!(goal["data"]["task_counts"]["in_progress"], 1);
            let text = goal.to_string();
            for withheld in ["secret-token", "OTHER CHAT GOAL"] {
                assert!(!text.contains(withheld), "{withheld} reached the view");
            }
            // A grant is per source: the goal's does not answer for agents.
            assert_eq!(fx.ask("agents").await.unwrap_err(), NOT_GRANTED);

            fx.control("agents_feed", "grant").await;
            fx.allow("agents").await;
            let agents = fx.ask("agents").await.unwrap();
            assert_eq!(agents["data"]["total"], 1);
            assert_eq!(agents["data"]["items"][0]["title"], "Index worker");
            assert_eq!(agents["data"]["items"][0]["target_file_count"], 1);
            let text = agents.to_string();
            for withheld in [
                "Foreign worker",
                "FOREIGN PROMPT TEXT",
                "CHILD PROMPT TEXT",
                "src/private_module.rs",
            ] {
                assert!(!text.contains(withheld), "{withheld} reached the view");
            }

            // Revocation denies at once; the other source's grant stands.
            fx.control("goal_feed", "revoke").await;
            assert_eq!(fx.ask("goal").await.unwrap_err(), NOT_GRANTED);
            assert_eq!(fx.ask("agents").await.unwrap()["data"]["total"], 1);
            fx.control("goal_feed", "grant").await;
            assert_eq!(fx.ask("goal").await.unwrap_err(), NOT_GRANTED);
            fx.allow("goal").await;
            fx.ask("goal").await.unwrap();
            fx.review(
                "goal",
                false,
                Caller::HostChat {
                    chat_id: CHAT.into(),
                },
            )
            .await
            .unwrap();
            assert_eq!(fx.ask("goal").await.unwrap_err(), NOT_GRANTED);

            // A standalone view of the same app gets nothing, the grants notwithstanding.
            let (_standalone_stream, view_id, _) =
                crate::apps::subscribe_view(&fx.app, None, fx.id, None).await;
            let registered = execute(
                &fx.app,
                Caller::Host,
                Command::ViewRegister {
                    view_id,
                    app_id: fx.id,
                    chat_id: None,
                    binding_id: None,
                },
            )
            .await
            .unwrap();
            let standalone = fx
                .runtime
                .views
                .lock()
                .await
                .check(view_id, registered["view_token"].as_str())
                .unwrap();
            assert_eq!(
                query(
                    &fx.app,
                    &fx.runtime,
                    &standalone,
                    json!({"resource": "agents"})
                )
                .await
                .unwrap_err(),
                "resource query requires a chat-bound view"
            );
            crate::apps::runtimes(&fx.app.gcx).shutdown().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_granted_resource_is_withheld_once_its_binding_or_published_revision_changes() {
            let fx = Fixture::new().await;
            fx.control("worktree_feed", "grant").await;
            fx.allow("worktree").await;
            assert_eq!(
                fx.ask("worktree").await.unwrap()["data"],
                json!({"attached": false})
            );

            let bound = fx.session.lock().await.thread.app_workspace.clone();
            fx.session.lock().await.thread.app_workspace =
                Some(serde_json::from_value(workspace(fx.id, &[])).unwrap());
            assert!(
                fx.ask("worktree").await.is_err(),
                "detached binding answered"
            );
            fx.session.lock().await.thread.app_workspace = bound;
            fx.session.lock().await.closed = true;
            assert!(fx.ask("worktree").await.is_err(), "closed chat answered");
            fx.session.lock().await.closed = false;
            fx.ask("worktree").await.unwrap();

            // A newer publication retires the view's revision, although the unchanged source
            // keeps its grant in the source service.
            let record = fx.runtime.store.get_by_id(fx.id).await.unwrap();
            let draft = fx
                .runtime
                .store
                .write_file(
                    &record.slug,
                    "ui/index.html",
                    b"<p>next</p>".to_vec(),
                    &record.revision,
                )
                .await
                .unwrap();
            execute(
                &fx.app,
                Caller::Host,
                Command::Publish {
                    app_id: fx.id,
                    expected_revision: draft.revision,
                },
            )
            .await
            .unwrap();
            assert!(fx.ask("worktree").await.is_err());
            let error = query(
                &fx.app,
                &fx.runtime,
                &fx.view,
                json!({"resource":"worktree"}),
            )
            .await
            .unwrap_err();
            assert!(error.starts_with(REVISION_CHANGED), "{error}");
            crate::apps::runtimes(&fx.app.gcx).shutdown().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_granted_resource_is_withheld_when_privacy_keeps_the_app_from_the_chats_provider()
        {
            let fx = Fixture::new().await;
            fx.control("worktree_feed", "grant").await;
            fx.allow("worktree").await;
            fx.ask("worktree").await.unwrap();
            crate::privacy::save_privacy_policy(
                fx.app.gcx.clone(),
                refact_privacy::PrivacyPolicy {
                    zones: vec![refact_privacy::Zone {
                        name: "private-apps".into(),
                        patterns: vec![format!(
                            "{}/**",
                            fx.runtime.root.join(".refact/apps").display()
                        )],
                        send_to: vec!["other".into()],
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            let error = fx.ask("worktree").await.unwrap_err();
            assert!(
                error.starts_with("resource query withheld by privacy policy"),
                "{error}"
            );
            crate::apps::runtimes(&fx.app.gcx).shutdown().await;
        }
    }
}
