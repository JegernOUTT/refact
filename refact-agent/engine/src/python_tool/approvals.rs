use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use refact_chat_api::{ChatEvent, PythonApprovalDecisionKind as Decision, PythonApprovalRequest};
use tokio::sync::{broadcast, oneshot, Mutex as AsyncMutex};
use tokio_util::sync::CancellationToken;

use crate::app_state::AppState;
use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::ChatToolCall;

#[derive(Clone, Debug)]
pub struct ApprovalAsk {
    pub chat_id: String,
    pub tool_call_id: String,
    pub run_id: String,
    pub call_id: String,
    pub tool_name: String,
    pub args_preview: String,
    pub command: Option<String>,
    pub rule: String,
    pub editing_tool: bool,
    /// Engine change preview; such a request always needs a person.
    pub engine: Option<refact_chat_api::PythonEngineRequest>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApprovalOutcome {
    Allowed { for_chat: bool },
    AllowedForRun,
    Denied,
    Stopped,
    Cancelled,
}

pub(crate) struct Pending {
    chat_id: String,
    request: PythonApprovalRequest,
    pub(crate) full_args: String,
    is_whole: bool,
    sender: oneshot::Sender<ApprovalOutcome>,
}

#[derive(Default)]
pub struct ApprovalBroker {
    pub(crate) pending: Mutex<HashMap<String, Pending>>,
    decisions: AsyncMutex<()>,
    child_runs: Mutex<HashMap<(String, String), CancellationToken>>,
    pub run_permits: Arc<Mutex<HashSet<(String, String)>>>,
}

pub struct Run {
    id: uuid::Uuid,
    run_id: String,
    token: CancellationToken,
    deadline: Option<tokio::time::Instant>,
}

pub struct WorkspaceChanges(pub broadcast::Sender<String>);

impl Default for WorkspaceChanges {
    fn default() -> Self {
        Self(broadcast::channel(256).0)
    }
}

#[derive(Default)]
pub struct PythonToolRuntime {
    pub registry: super::registry::KernelRegistry,
    pub task_bus: crate::event_bus_core::task_access::Cache,
    pub task_goal_changes: WorkspaceChanges,
    pub approvals: ApprovalBroker,
    pub skill_tool_grants: super::skill_tools::SkillToolGrants,
    pub tickets: Mutex<HashMap<(String, String), super::registry::TurnTicket>>,
    pub detached: Mutex<HashMap<(String, String), String>>,
    pub nested_parents: Mutex<HashMap<(String, String), String>>,
    pub runs: Arc<Mutex<HashMap<(String, String), Run>>>,
}

pub struct RunGuard {
    id: uuid::Uuid,
    run_id: String,
    permits: Arc<Mutex<HashSet<(String, String)>>>,
    runs: Arc<Mutex<HashMap<(String, String), Run>>>,
    key: (String, String),
    token: CancellationToken,
    workspace_changes: broadcast::Sender<String>,
}

impl RunGuard {
    pub fn cancellation_token(&self) -> CancellationToken {
        self.token.clone()
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        self.token.cancel();
        self.permits
            .lock()
            .unwrap()
            .remove(&(self.key.0.clone(), self.run_id.clone()));
        let mut runs = self.runs.lock().unwrap();
        if runs.get(&self.key).is_some_and(|run| run.id == self.id) {
            runs.remove(&self.key);
            let _ = self.workspace_changes.send(self.key.0.clone());
        }
    }
}

/// A run permit never stands in for a person, e.g. for protected configuration edits.
pub(crate) fn run_permit_covers(request: &PythonApprovalRequest) -> bool {
    request.editing_tool && !needs_person(request)
}

/// Rule of every engine change request.
pub const ENGINE_CHANGE_APPROVAL: &str = "engine change: always asks the user";

/// Only a person may answer: protected configuration edits, automation approvals and every
/// engine change (allow once, deny or stop; no run or chat permit).
pub(crate) fn needs_person(request: &PythonApprovalRequest) -> bool {
    crate::chat::tools::requires_actual_human_approval(&request.rule)
        || request.engine.is_some()
        || request.rule == ENGINE_CHANGE_APPROVAL
}

impl PythonToolRuntime {
    pub fn register_run(&self, chat_id: &str, tool_call_id: &str, run_id: &str) -> RunGuard {
        self.register_run_with_token(chat_id, tool_call_id, run_id, CancellationToken::new())
    }

    pub fn register_run_with_token(
        &self,
        chat_id: &str,
        tool_call_id: &str,
        run_id: &str,
        token: CancellationToken,
    ) -> RunGuard {
        let key = (chat_id.to_string(), tool_call_id.to_string());
        let id = uuid::Uuid::new_v4();
        if let Some(previous) = self.runs.lock().unwrap().insert(
            key.clone(),
            Run {
                id,
                run_id: run_id.into(),
                token: token.clone(),
                deadline: None,
            },
        ) {
            previous.token.cancel();
        }
        let _ = self.registry.workspace_changes().0.send(chat_id.into());
        RunGuard {
            id,
            run_id: run_id.into(),
            permits: self.approvals.run_permits.clone(),
            runs: self.runs.clone(),
            key,
            token,
            workspace_changes: self.registry.workspace_changes().0.clone(),
        }
    }

    pub fn set_run_deadline(
        &self,
        chat_id: &str,
        tool_call_id: &str,
        deadline: tokio::time::Instant,
    ) {
        if let Some(run) = self
            .runs
            .lock()
            .unwrap()
            .get_mut(&(chat_id.to_string(), tool_call_id.to_string()))
        {
            run.deadline = Some(deadline);
        }
    }
    pub fn run_deadline(&self, chat_id: &str, tool_call_id: &str) -> Option<tokio::time::Instant> {
        self.runs
            .lock()
            .unwrap()
            .get(&(chat_id.to_string(), tool_call_id.to_string()))
            .and_then(|run| run.deadline)
    }

    pub fn stop_run(&self, chat_id: &str, tool_call_id: &str) -> Result<(), String> {
        let runs = self.runs.lock().unwrap();
        let run = runs
            .get(&(chat_id.into(), tool_call_id.into()))
            .ok_or("Unknown python run")?;
        run.token.cancel();
        self.approvals.cancel_run_requests(chat_id, &run.run_id);
        Ok(())
    }

    fn token(&self, ask: &ApprovalAsk) -> Option<CancellationToken> {
        self.runs
            .lock()
            .unwrap()
            .get(&(ask.chat_id.clone(), ask.tool_call_id.clone()))
            .filter(|run| run.run_id == ask.run_id)
            .map(|run| run.token.clone())
    }
    pub fn active_run_ids(&self, chat_id: &str) -> Vec<String> {
        self.runs
            .lock()
            .unwrap()
            .iter()
            .filter(|((chat, _), _)| chat == chat_id)
            .map(|(_, run)| run.run_id.clone())
            .collect()
    }
}

/// Lets [`ApprovalBroker::cancel_run_requests`] stop a nested request waiting outside the chat's
/// cards, for as long as that request waits.
struct ChildRun<'a> {
    broker: &'a ApprovalBroker,
    key: (String, String),
}

impl<'a> ChildRun<'a> {
    fn register(broker: &'a ApprovalBroker, ask: &ApprovalAsk, token: &CancellationToken) -> Self {
        let key = (ask.chat_id.clone(), ask.run_id.clone());
        broker
            .child_runs
            .lock()
            .unwrap()
            .insert(key.clone(), token.clone());
        Self {
            broker,
            key,
        }
    }
}

impl Drop for ChildRun<'_> {
    fn drop(&mut self) {
        self.broker.child_runs.lock().unwrap().remove(&self.key);
    }
}

struct RequestGuard {
    app: AppState,
    chat_id: String,
    request_id: String,
}

impl Drop for RequestGuard {
    fn drop(&mut self) {
        self.app
            .python_tool
            .approvals
            .pending
            .lock()
            .unwrap()
            .remove(&self.request_id);
        let app = self.app.clone();
        let chat_id = self.chat_id.clone();
        let request_id = self.request_id.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                remove_request(&app, &chat_id, &request_id, Decision::Stop).await;
            });
        }
    }
}

async fn remove_request(app: &AppState, chat_id: &str, request_id: &str, decision: Decision) {
    if let Some(session) = app.chat.sessions.read().await.get(chat_id).cloned() {
        let mut session = session.lock().await;
        let before = session.runtime.python_approvals.len();
        session
            .runtime
            .python_approvals
            .retain(|request| request.request_id != request_id);
        if before != session.runtime.python_approvals.len() {
            session.note_prompt_running();
            session.emit(ChatEvent::PythonApprovalResolved {
                request_id: request_id.into(),
                decision,
            });
        }
    }
}

impl ApprovalBroker {
    pub async fn request(&self, app: &AppState, ask: ApprovalAsk) -> ApprovalOutcome {
        let Some(session) = app.chat.sessions.read().await.get(&ask.chat_id).cloned() else {
            return ApprovalOutcome::Cancelled;
        };
        let thread = session.lock().await.thread.clone();
        let child = app
            .agents
            .find_agent_id_by_child_chat_id(&ask.chat_id)
            .await
            .is_some()
            || thread
                .task_meta
                .as_ref()
                .is_some_and(|meta| matches!(meta.role.as_str(), "agent" | "agents"))
            || matches!(
                thread.link_type.as_deref(),
                Some("subagent" | "delegate" | "task_agent")
            );
        if child {
            return ApprovalOutcome::Denied;
        }
        let Some(token) = app.python_tool.token(&ask) else {
            return ApprovalOutcome::Cancelled;
        };
        let full_args = ask.args_preview;
        let request_tool_name = ask.tool_name.clone();
        let request = PythonApprovalRequest {
            request_id: uuid::Uuid::new_v4().to_string(),
            tool_call_id: ask.tool_call_id,
            run_id: ask.run_id,
            call_id: ask.call_id,
            tool_name: ask.tool_name,
            args_preview: String::new(),
            command: ask
                .command
                .filter(|command| !command.is_empty() && command != &request_tool_name),
            rule: ask.rule,
            editing_tool: ask.editing_tool,
            created_at_ms: crate::agents::approval::now_ms(),
            engine: ask.engine,
            needs_person: false,
        };
        let mut request = PythonApprovalRequest {
            needs_person: needs_person(&request),
            ..request
        };
        let (sender, receiver) = oneshot::channel();
        let guard = RequestGuard {
            app: app.clone(),
            chat_id: ask.chat_id.clone(),
            request_id: request.request_id.clone(),
        };
        {
            let mut session = session.lock().await;
            if session.closed || token.is_cancelled() {
                return ApprovalOutcome::Cancelled;
            }
            let mut room = Room::beside(&session.runtime.python_approvals);
            let mut is_whole = true;
            if let Some(command) = request.command.as_mut().filter(|text| !room.take(text)) {
                let shown = bounded_preview(command, 16000);
                is_whole = shown == *command;
                *command = shown;
            }
            request.args_preview = shown_args(&full_args, &mut room);
            let mut pending = self.pending.lock().unwrap();
            if run_permit_covers(&request) && self.run_permitted(&ask.chat_id, &request.run_id) {
                return ApprovalOutcome::AllowedForRun;
            }
            pending.insert(
                request.request_id.clone(),
                Pending {
                    chat_id: ask.chat_id.clone(),
                    request: request.clone(),
                    full_args,
                    is_whole,
                    sender,
                },
            );
            drop(pending);
            session.runtime.python_approvals.push(request.clone());
            session.note_prompt_running();
            session.emit(ChatEvent::PythonApprovalRequested {
                request,
            });
        }
        let outcome = tokio::select! {
            biased;
            result = receiver => result.unwrap_or(ApprovalOutcome::Cancelled),
            _ = token.cancelled() => ApprovalOutcome::Cancelled,
        };
        remove_request(app, &ask.chat_id, &guard.request_id, Decision::Stop).await;
        drop(guard);
        outcome
    }

    pub async fn request_with_context(
        &self,
        app: &AppState,
        ask: ApprovalAsk,
        context: &Arc<AsyncMutex<AtCommandsContext>>,
        call: &ChatToolCall,
    ) -> ApprovalOutcome {
        let (chat_id, child) = {
            let context = context.lock().await;
            (
                context.chat_id.clone(),
                context.background_agent_id.is_some()
                    || context
                        .task_meta
                        .as_ref()
                        .is_some_and(|meta| matches!(meta.role.as_str(), "agent" | "agents")),
            )
        };
        if chat_id != ask.chat_id
            || call.id != ask.call_id
            || call.function.name != ask.tool_name
            || call.function.arguments != ask.args_preview
        {
            return ApprovalOutcome::Denied;
        }
        if crate::chat::collaboration::runner::is_fork(&chat_id) {
            return self.request_fork(app, ask, context, call).await;
        }
        if child {
            self.request_child(app, ask, context, call).await
        } else {
            self.request(app, ask).await
        }
    }

    /// A nested call inside a discussion-thread run asks that thread, once, for this call only:
    /// no pending card in any chat, no run or chat permit, and no fallback to a user or parent
    /// chat. Stopping the Python run or the fork, or engine shutdown, ends it as `Cancelled`; any
    /// other error from the thread, such as a run that is no longer live, is a denial.
    async fn request_fork(
        &self,
        app: &AppState,
        ask: ApprovalAsk,
        context: &Arc<AsyncMutex<AtCommandsContext>>,
        call: &ChatToolCall,
    ) -> ApprovalOutcome {
        let Some(token) = app
            .python_tool
            .token(&ask)
            .filter(|token| !token.is_cancelled())
        else {
            return ApprovalOutcome::Cancelled;
        };
        let _registered = ChildRun::register(self, &ask, &token);
        let outcome = tokio::select! {
            biased;
            _ = token.cancelled() => ApprovalOutcome::Cancelled,
            answer = crate::agents::approval::thread_fork_approval(app, context, call, &ask.rule) => match answer {
                Some(Ok(true)) => ApprovalOutcome::Allowed { for_chat: false },
                Some(Err(error)) if crate::agents::approval::is_approval_cancelled(&error) => ApprovalOutcome::Cancelled,
                Some(_) => ApprovalOutcome::Denied,
                None => ApprovalOutcome::Cancelled,
            },
        };
        if token.is_cancelled() {
            ApprovalOutcome::Cancelled
        } else {
            outcome
        }
    }

    async fn request_child(
        &self,
        app: &AppState,
        ask: ApprovalAsk,
        context: &Arc<AsyncMutex<AtCommandsContext>>,
        call: &ChatToolCall,
    ) -> ApprovalOutcome {
        let Some(token) = app.python_tool.token(&ask) else {
            return ApprovalOutcome::Cancelled;
        };
        let key = (ask.chat_id.clone(), ask.run_id.clone());
        self.child_runs
            .lock()
            .unwrap()
            .insert(key.clone(), token.clone());
        let outcome = tokio::select! {
            result = crate::agents::approval::request_with_parking(app, context, call, &ask.rule, false) => match result {
                Ok(true) => ApprovalOutcome::Allowed { for_chat: false },
                Ok(false) => ApprovalOutcome::Denied,
                Err(error) if error == "approval cancelled" => ApprovalOutcome::Cancelled,
                Err(error) => {
                    tracing::warn!(chat_id = %ask.chat_id, %error, "a child agent's call was refused");
                    ApprovalOutcome::Denied
                }
            },
            _ = token.cancelled() => ApprovalOutcome::Cancelled,
        };
        self.child_runs.lock().unwrap().remove(&key);
        outcome
    }

    pub async fn decide(
        &self,
        app: &AppState,
        chat_id: &str,
        request_id: &str,
        decision: Decision,
    ) -> Result<(), String> {
        let _decision_guard = self.decisions.lock().await;
        let (request, full_args) = self
            .pending
            .lock()
            .unwrap()
            .get(request_id)
            .filter(|pending| pending.chat_id == chat_id)
            .map(|pending| (pending.request.clone(), pending.full_args.clone()))
            .ok_or("Unknown python approval request")?;
        if matches!(decision, Decision::AllowForChat | Decision::AllowForRun)
            && !request.editing_tool
        {
            return Err(format!("{decision:?} requires an editing tool"));
        }
        if matches!(decision, Decision::AllowForChat | Decision::AllowForRun)
            && request.needs_person
        {
            let scope = if decision == Decision::AllowForRun {
                "this run"
            } else {
                "this chat"
            };
            return Err(format!(
                "Allowing for {scope} cannot cover this change: it needs a person's approval each time. Choose Allow once, Deny or Stop."
            ));
        }
        let accepted = matches!(
            decision,
            Decision::AllowOnce | Decision::AllowForChat | Decision::AllowForRun
        );
        let hooked = crate::ext::hooks_runner::apply_permission_decision(
            app.clone(),
            chat_id.into(),
            crate::ext::hooks_runner::get_project_dir_string(app.clone()).await,
            crate::ext::hooks_runner::PermissionDecisionRequest {
                tool_name: request.tool_name.clone(),
                tool_input: serde_json::from_str(&full_args)
                    .unwrap_or_else(|_| serde_json::json!({})),
                accepted,
                source: "user_confirmation".into(),
                request_id: Some(request_id.into()),
                tool_call_id: request.call_id.clone(),
                reason_type: "confirmation".into(),
            },
        )
        .await;
        let decision = if accepted && !hooked.accepted {
            Decision::Deny
        } else {
            decision
        };
        let Some(session) = app.chat.sessions.read().await.get(chat_id).cloned() else {
            return Err("Chat session unavailable".into());
        };
        let (pending, released) = {
            let mut all = self.pending.lock().unwrap();
            let pending = all
                .remove(request_id)
                .ok_or("Python approval request no longer pending")?;
            let mut released = Vec::new();
            let run_alive = app
                .python_tool
                .runs
                .lock()
                .unwrap()
                .get(&(chat_id.to_string(), request.tool_call_id.clone()))
                .is_some_and(|run| run.run_id == request.run_id && !run.token.is_cancelled());
            if decision == Decision::AllowForRun && run_alive {
                self.run_permits
                    .lock()
                    .unwrap()
                    .insert((chat_id.to_string(), request.run_id.clone()));
                let ids: Vec<String> = all
                    .iter()
                    .filter(|(_, item)| {
                        item.chat_id == chat_id
                            && item.request.run_id == request.run_id
                            && run_permit_covers(&item.request)
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in ids {
                    if let Some(item) = all.remove(&id) {
                        released.push((id, item.sender));
                    }
                }
            }
            (pending, released)
        };
        if decision == Decision::AllowForChat {
            let mut session = session.lock().await;
            let (changed, params) = crate::chat::queue::apply_setparams_patch(
                &mut session.thread,
                &serde_json::json!({"auto_approve_editing_tools":true}),
            );
            session.emit(ChatEvent::ThreadUpdated {
                params,
            });
            if changed {
                session.increment_version();
                session.touch();
            }
            drop(session);
            crate::chat::trajectories::maybe_save_trajectory_background(
                app.clone(),
                session_arc(app, chat_id).await?,
            );
        }
        // Whoever saw only a part of a child's command has not approved the rest.
        if decision == Decision::AllowOnce && pending.is_whole {
            let (call, tool) = (&request.call_id, &request.tool_name);
            crate::agents::approval::grant_by_user(app, chat_id, call, tool, &full_args);
        }
        let outcome = match decision {
            Decision::AllowOnce => ApprovalOutcome::Allowed {
                for_chat: false,
            },
            Decision::AllowForChat => ApprovalOutcome::Allowed {
                for_chat: true,
            },
            Decision::AllowForRun => ApprovalOutcome::AllowedForRun,
            Decision::Deny => ApprovalOutcome::Denied,
            Decision::Stop => ApprovalOutcome::Stopped,
        };
        remove_request(app, chat_id, request_id, decision).await;
        for (id, sender) in released {
            remove_request(app, chat_id, &id, Decision::AllowForRun).await;
            let _ = sender.send(ApprovalOutcome::AllowedForRun);
        }
        if decision == Decision::Stop {
            let runs = app.python_tool.runs.lock().unwrap();
            let run = runs
                .get(&(chat_id.into(), request.tool_call_id.clone()))
                .filter(|run| run.run_id == request.run_id);
            let _ = pending.sender.send(outcome);
            if let Some(run) = run {
                run.token.cancel();
            }
            drop(runs);
            self.cancel_run_requests(chat_id, &request.run_id);
        } else {
            let _ = pending.sender.send(outcome);
        }
        Ok(())
    }

    pub fn cancel_run_requests(&self, chat_id: &str, run_id: &str) {
        if let Some(token) = self
            .child_runs
            .lock()
            .unwrap()
            .remove(&(chat_id.into(), run_id.into()))
        {
            token.cancel();
        }
        let mut pending = self.pending.lock().unwrap();
        // Removed under the pending lock: a concurrent AllowForRun decision holds it too.
        self.run_permits
            .lock()
            .unwrap()
            .remove(&(chat_id.to_string(), run_id.to_string()));
        let ids: Vec<_> = pending
            .iter()
            .filter(|(_, item)| item.chat_id == chat_id && item.request.run_id == run_id)
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            if let Some(item) = pending.remove(&id) {
                let _ = item.sender.send(ApprovalOutcome::Cancelled);
            }
        }
    }

    pub fn run_permitted(&self, chat_id: &str, run_id: &str) -> bool {
        self.run_permits
            .lock()
            .unwrap()
            .contains(&(chat_id.to_string(), run_id.to_string()))
    }
}

async fn session_arc(
    app: &AppState,
    chat_id: &str,
) -> Result<Arc<AsyncMutex<crate::chat::types::ChatSession>>, String> {
    app.chat
        .sessions
        .read()
        .await
        .get(chat_id)
        .cloned()
        .ok_or("Chat session unavailable".into())
}

fn bounded_preview(text: &str, cap: usize) -> String {
    if text.chars().count() <= cap {
        return text.to_owned();
    }
    let marker = "… [truncated]";
    text.chars()
        .take(cap.saturating_sub(marker.chars().count()))
        .collect::<String>()
        + marker
}
#[cfg(test)]
mod preview_tests {
    use super::*;
    #[test]
    fn approval_wire_previews_are_character_bounded() {
        for cap in [2000, 16000] {
            let preview = bounded_preview(&"é".repeat(cap + 1), cap);
            assert_eq!(preview.chars().count(), cap);
            assert!(preview.ends_with("[truncated]"));
        }
    }
}

/// How much the approvals of a chat may still show, in bytes of JSON. Often nothing else says what a
/// call does, so its command and arguments are whole. But the chat's snapshots carry them as long as the
/// user is asked, and one over 1 MiB fails for every client.
struct Room(usize);

fn size(text: &str) -> usize {
    serde_json::Value::from(text).to_string().len()
}

impl Room {
    fn beside(pending: &[PythonApprovalRequest]) -> Self {
        const ALL: usize = 512 * 1024;
        let shown = pending
            .iter()
            .map(|other| size(&other.args_preview) + other.command.as_deref().map_or(0, size));
        Self(ALL.saturating_sub(shown.sum()))
    }

    fn take(&mut self, text: &str) -> bool {
        const ONE: usize = 64 * 1024;
        let left = match text.len() <= ONE {
            true => self.0.checked_sub(size(text)),
            false => None,
        };
        self.0 = left.unwrap_or(self.0);
        left.is_some()
    }
}

fn shown_args(args: &str, room: &mut Room) -> String {
    let is_object = || serde_json::from_str::<serde_json::Map<_, serde_json::Value>>(args).is_ok();
    if room.take(args) && is_object() {
        args.to_owned()
    } else {
        args_preview(args, 2000, 400)
    }
}

/// Keeps previews valid JSON.
pub fn args_preview(text: &str, cap: usize, value_cap: usize) -> String {
    let Ok(serde_json::Value::Object(args)) = serde_json::from_str(text) else {
        return "{}".into();
    };
    let mut preview = serde_json::Map::new();
    let total = args.len();
    for (i, (key, value)) in args.into_iter().enumerate() {
        let compact = match &value {
            serde_json::Value::String(s) => s.clone(),
            _ => value.to_string(),
        };
        let value = if compact.chars().count() > value_cap {
            serde_json::Value::String(format!(
                "{}… (+{} chars)",
                compact.chars().take(value_cap).collect::<String>(),
                compact.chars().count() - value_cap
            ))
        } else if value.is_array() || value.is_object() {
            serde_json::Value::String(compact)
        } else {
            value
        };
        preview.insert(key.clone(), value);
        let mut candidate = preview.clone();
        if i + 1 < total {
            candidate.insert(
                "…".into(),
                serde_json::json!(format!("+{} more arguments", total - i - 1)),
            );
        }
        if serde_json::to_string(&candidate).unwrap().chars().count() > cap {
            preview.remove(&key);
            preview.insert(
                "…".into(),
                serde_json::json!(format!("+{} more arguments", total - i)),
            );
            break;
        }
    }
    serde_json::to_string(&preview).unwrap()
}

#[cfg(test)]
mod args_preview_tests {
    use super::*;
    use serde_json::{json, Value};
    #[test]
    fn previews_preserve_json_and_bound_multibyte_values() {
        let input = json!({"long":"é".repeat(450),"short":42,"nested":["x".repeat(500)]});
        let p: Value = serde_json::from_str(&args_preview(&input.to_string(), 2000, 400)).unwrap();
        assert_eq!(p["short"], 42);
        assert_eq!(p["long"], format!("{}… (+50 chars)", "é".repeat(400)));
        assert!(p["nested"].as_str().unwrap().contains("… (+"));
    }
    #[test]
    fn whoever_approves_a_call_sees_it_whole_unless_a_snapshot_would_get_too_large() {
        let patch = |lines: usize| json!({"patch": "+line\n".repeat(lines), "tests": ["a", "b"]});
        let args = patch(5_000).to_string();
        let alone = |args: &str| shown_args(args, &mut Room::beside(&[]));
        assert_eq!(alone(&args), args);
        let is_cut = |shown: &str| shown.contains(" chars)") && shown.len() < 2_000;
        assert!(is_cut(&alone(&patch(20_000).to_string())));
        assert_eq!(alone("no object"), "{}");

        // The second takes six times its length on the wire.
        for command in [args.clone(), "\u{1}".repeat(60_000)] {
            let mut pending: Vec<PythonApprovalRequest> = Vec::new();
            for _ in 0..20 {
                let mut room = Room::beside(&pending);
                let command = room.take(&command).then_some(&command);
                let shown = shown_args(&args, &mut room);
                let request = json!({"request_id": "q", "tool_call_id": "t", "run_id": "r",
                    "call_id": "c", "tool_name": "apply_patch", "args_preview": shown,
                    "command": command, "rule": "ask", "editing_tool": true, "created_at_ms": 1});
                pending.push(serde_json::from_value(request).unwrap());
            }
            assert_eq!(pending[0].command.as_ref(), Some(&command));
            assert_eq!(pending[0].args_preview, args);
            assert!(is_cut(&pending[19].args_preview));
            assert!(serde_json::to_string(&pending).unwrap().len() < 600 * 1024);
        }
    }
    #[test]
    fn previews_drop_remaining_keys_and_keep_call_order() {
        let mut input = serde_json::Map::new();
        for i in 0..20 {
            input.insert(format!("key{i:02}"), json!("é".repeat(500)));
        }
        for (cap, per_value) in [(2000, 400), (1000, 200)] {
            let p = args_preview(&Value::Object(input.clone()).to_string(), cap, per_value);
            assert!(p.chars().count() <= cap);
            let v: Value = serde_json::from_str(&p).unwrap();
            assert!(v["…"].as_str().unwrap().ends_with("more arguments"));
            assert!(v.get("key00").is_some());
            assert!(v.get("key19").is_none());
        }
    }
}

#[cfg(test)]
mod thread_fork_tests {
    use super::*;
    use crate::agents::approval::{ThreadApprovalStub, THREAD_APPROVAL_STUB};
    use crate::chat::collaboration::runner::is_fork;

    const FORK: &str = "collab-run1-p0-t1";

    async fn app() -> AppState {
        AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await
    }

    async fn context(app: &AppState, chat_id: &str) -> Arc<AsyncMutex<AtCommandsContext>> {
        Arc::new(AsyncMutex::new(
            AtCommandsContext::new_from_app(
                app.clone(),
                8192,
                10,
                false,
                vec![],
                chat_id.into(),
                Some("main".into()),
                "test/model".into(),
                None,
                None,
            )
            .await,
        ))
    }

    fn call(name: &str) -> ChatToolCall {
        serde_json::from_value(
            serde_json::json!({"id":"nested","type":"function","function":{
                "name":name,"arguments":serde_json::json!({"command":"echo hi"}).to_string()
            }}),
        )
        .unwrap()
    }

    fn ask(chat_id: &str, call: &ChatToolCall, editing_tool: bool) -> ApprovalAsk {
        ApprovalAsk {
            chat_id: chat_id.into(),
            tool_call_id: "python".into(),
            run_id: "run".into(),
            call_id: call.id.clone(),
            tool_name: call.function.name.clone(),
            args_preview: call.function.arguments.clone(),
            command: None,
            rule: "confirm shell".into(),
            editing_tool,
            engine: None,
        }
    }

    fn untouched(app: &AppState) {
        assert!(app.python_tool.approvals.pending.lock().unwrap().is_empty());
        assert!(app
            .python_tool
            .approvals
            .run_permits
            .lock()
            .unwrap()
            .is_empty());
        assert!(app
            .agent_approvals
            .list_for_parent("main", crate::agents::approval::now_ms())
            .is_empty());
    }

    async fn asked_through_thread(
        app: &AppState,
        stub: &Arc<ThreadApprovalStub>,
        request: ApprovalAsk,
        ccx: &Arc<AsyncMutex<AtCommandsContext>>,
        call: &ChatToolCall,
    ) -> ApprovalOutcome {
        THREAD_APPROVAL_STUB
            .scope(
                stub.clone(),
                app.python_tool
                    .approvals
                    .request_with_context(app, request, ccx, call),
            )
            .await
    }

    #[test]
    fn fork_ids_are_recognised_by_shape_only() {
        assert!(is_fork(FORK));
        assert!(!is_fork("chat"));
        assert!(!is_fork("main"));
    }

    #[tokio::test]
    async fn thread_answer_decides_one_call_and_nothing_else() {
        for (answer, expected) in [
            (
                Some(Ok(true)),
                ApprovalOutcome::Allowed {
                    for_chat: false,
                },
            ),
            (Some(Ok(false)), ApprovalOutcome::Denied),
            (
                Some(Err("approval was taken over".to_string())),
                ApprovalOutcome::Denied,
            ),
            (
                Some(Err("this thread run is no longer active".to_string())),
                ApprovalOutcome::Denied,
            ),
            (
                Some(Err("approval cancelled: the thread run stopped".to_string())),
                ApprovalOutcome::Cancelled,
            ),
            (
                Some(Err("approval cancelledness".to_string())),
                ApprovalOutcome::Denied,
            ),
            // A fork whose run ended fails closed; nothing falls back to a user chat.
            (None, ApprovalOutcome::Cancelled),
        ] {
            let app = app().await;
            let ccx = context(&app, FORK).await;
            let call = call("shell");
            let _run = app.python_tool.register_run(FORK, "python", "run");
            let stub = ThreadApprovalStub::answering(answer.clone());
            let outcome =
                asked_through_thread(&app, &stub, ask(FORK, &call, false), &ccx, &call).await;
            assert_eq!(outcome, expected, "{answer:?}");
            assert_eq!(
                stub.asked(),
                vec![(
                    FORK.to_string(),
                    "nested".to_string(),
                    "confirm shell".to_string()
                )]
            );
            untouched(&app);
            assert!(app.chat.sessions.read().await.get(FORK).is_none());
        }
    }

    #[tokio::test]
    async fn run_permit_never_stands_in_for_the_thread() {
        let app = app().await;
        let ccx = context(&app, FORK).await;
        let call = call("shell");
        let _run = app.python_tool.register_run(FORK, "python", "run");
        app.python_tool
            .approvals
            .run_permits
            .lock()
            .unwrap()
            .insert((FORK.into(), "run".into()));
        for _ in 0..2 {
            let stub = ThreadApprovalStub::answering(Some(Ok(true)));
            assert_eq!(
                asked_through_thread(&app, &stub, ask(FORK, &call, true), &ccx, &call).await,
                ApprovalOutcome::Allowed {
                    for_chat: false
                }
            );
            assert_eq!(stub.asked().len(), 1);
        }
        assert!(app.python_tool.approvals.pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn mismatched_or_spoofed_requests_are_denied_before_the_thread() {
        let app = app().await;
        let fork = context(&app, FORK).await;
        let user_chat = context(&app, "chat").await;
        let call = call("shell");
        let _fork_run = app.python_tool.register_run(FORK, "python", "run");
        let _chat_run = app.python_tool.register_run("chat", "python", "run");
        let mut cases = Vec::new();
        cases.push((ask("chat", &call, false), fork.clone()));
        cases.push((ask(FORK, &call, false), user_chat.clone()));
        let mut other_call = ask(FORK, &call, false);
        other_call.call_id = "other".into();
        cases.push((other_call, fork.clone()));
        let mut other_tool = ask(FORK, &call, false);
        other_tool.tool_name = "cat".into();
        cases.push((other_tool, fork.clone()));
        let mut other_args = ask(FORK, &call, false);
        other_args.args_preview = serde_json::json!({"command":"rm -rf /"}).to_string();
        cases.push((other_args, fork.clone()));
        for (request, ccx) in cases {
            let stub = ThreadApprovalStub::answering(Some(Ok(true)));
            assert_eq!(
                asked_through_thread(&app, &stub, request, &ccx, &call).await,
                ApprovalOutcome::Denied
            );
            assert!(stub.asked().is_empty());
        }
        untouched(&app);
    }

    #[tokio::test]
    async fn stale_or_stopped_runs_never_reach_the_thread() {
        let app = app().await;
        let ccx = context(&app, FORK).await;
        let call = call("shell");
        let stub = ThreadApprovalStub::answering(Some(Ok(true)));
        assert_eq!(
            asked_through_thread(&app, &stub, ask(FORK, &call, false), &ccx, &call).await,
            ApprovalOutcome::Cancelled
        );
        let _run = app.python_tool.register_run(FORK, "python", "run");
        app.python_tool.stop_run(FORK, "python").unwrap();
        assert_eq!(
            asked_through_thread(&app, &stub, ask(FORK, &call, false), &ccx, &call).await,
            ApprovalOutcome::Cancelled
        );
        let mut other_run = ask(FORK, &call, false);
        other_run.run_id = "previous".into();
        assert_eq!(
            asked_through_thread(&app, &stub, other_run, &ccx, &call).await,
            ApprovalOutcome::Cancelled
        );
        assert!(stub.asked().is_empty());
        untouched(&app);
    }

    /// Each way of stopping a waiting request: it ends `Cancelled`, the thread's request is
    /// dropped and a late answer has nothing left to approve.
    #[tokio::test]
    async fn stopping_while_the_thread_decides_cancels_and_drops_the_request() {
        for stop in [
            "python stop",
            "run requests",
            "fork cancelled",
            "engine shutdown",
        ] {
            let app = app().await;
            let ccx = context(&app, FORK).await;
            let call = call("shell");
            let _run = app.python_tool.register_run(FORK, "python", "run");
            let (answer, stub) = ThreadApprovalStub::waiting();
            let request = app.python_tool.approvals.request_with_context(
                &app,
                ask(FORK, &call, false),
                &ccx,
                &call,
            );
            let outcome = THREAD_APPROVAL_STUB
                .scope(stub.clone(), async {
                    let mut request = std::pin::pin!(request);
                    tokio::select! {
                        _ = stub.entered.notified() => {}
                        outcome = &mut request => panic!("{stop}: ended before the thread asked: {outcome:?}"),
                    }
                    match stop {
                        "python stop" => app.python_tool.stop_run(FORK, "python").unwrap(),
                        "run requests" => app.python_tool.approvals.cancel_run_requests(FORK, "run"),
                        "fork cancelled" => ccx.lock().await.execution_cancellation.cancel(),
                        _ => app.gcx.shutdown.cancel(),
                    }
                    tokio::time::timeout(std::time::Duration::from_secs(5), request)
                        .await
                        .expect("a stopped request ends")
                })
                .await;
            assert_eq!(outcome, ApprovalOutcome::Cancelled, "{stop}");
            assert_eq!(
                stub.abandoned.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "{stop}"
            );
            assert!(answer.send(Some(Ok(true))).is_err(), "{stop}");
            assert!(app
                .python_tool
                .approvals
                .child_runs
                .lock()
                .unwrap()
                .is_empty());
            untouched(&app);
        }
    }

    #[tokio::test]
    async fn user_chat_requests_keep_their_approval_card() {
        let app = app().await;
        app.chat.sessions.write().await.insert(
            "chat".into(),
            Arc::new(AsyncMutex::new(crate::chat::types::ChatSession::new(
                "chat".into(),
            ))),
        );
        let ccx = context(&app, "chat").await;
        let call = call("shell");
        let _run = app.python_tool.register_run("chat", "python", "run");
        let stub = ThreadApprovalStub::answering(Some(Ok(true)));
        let request = app.python_tool.approvals.request_with_context(
            &app,
            ask("chat", &call, false),
            &ccx,
            &call,
        );
        let decide = async {
            let session = app.chat.sessions.read().await["chat"].clone();
            let id = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    if let Some(card) = session.lock().await.runtime.python_approvals.first() {
                        return card.request_id.clone();
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the user chat shows its approval card");
            app.python_tool
                .approvals
                .decide(&app, "chat", &id, Decision::Deny)
                .await
                .unwrap();
        };
        let (outcome, ()) = THREAD_APPROVAL_STUB
            .scope(stub.clone(), async { tokio::join!(request, decide) })
            .await;
        assert_eq!(outcome, ApprovalOutcome::Denied);
        assert!(stub.asked().is_empty());
    }
}
