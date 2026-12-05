use std::sync::Arc;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::task::JoinSet;

use crate::call_validation::{ChatMessage, ChatToolCall};
use crate::chat::types::ChatSession;
use crate::global_context::GlobalContext;
use crate::http::routers::v1::sidebar::NotificationEvent;
use crate::memories::{memories_add_enriched, EnrichmentParams};

pub(crate) const REQUEST_KEY: &str = "goal_completion_request";
pub(crate) const TRIGGER: &str = "update_goal.completion";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Report {
    summary: String,
    report: String,
    #[serde(default)]
    files_changed: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Request {
    pub goal_id: String,
    pub revision: u64,
    pub report: Report,
}

pub(crate) fn schema() -> Value {
    json!({"type":"object", "additionalProperties":false, "required":["summary","report"],
    "properties": {
        "summary":{"type":"string", "minLength":1},
        "report":{"type":"string", "minLength":1},
        "files_changed":{"type":"array", "items":{"type":"string", "minLength":1}}
    }})
}

pub(crate) fn parse(value: Option<&Value>) -> Result<Option<Report>, String> {
    let Some(value) = value else { return Ok(None) };
    let report: Report = serde_json::from_value(value.clone())
        .map_err(|error| format!("argument `completion` is malformed: {error}"))?;
    if report.summary.trim().is_empty()
        || report.report.trim().is_empty()
        || report
            .files_changed
            .iter()
            .any(|path| path.trim().is_empty())
    {
        return Err("completion summary, report, and any file paths must be nonblank".into());
    }
    Ok(Some(report))
}

pub(crate) fn request_id(calls: &[ChatToolCall], results: &[ChatMessage]) -> Option<String> {
    calls
        .iter()
        .rev()
        .find(|call| {
            crate::llm::adapters::claude_code_compat::cc_normalize_internal_tool_name(
                &call.function.name,
            ) == "update_goal"
                && results
                    .iter()
                    .any(|result| tool_request_id(result) == Some(call.id.as_str()))
        })
        .map(|call| call.id.clone())
}

fn tool_request_id(result: &ChatMessage) -> Option<&str> {
    (result.role == "tool"
        && result.tool_failed != Some(true)
        && result.extra.contains_key(REQUEST_KEY))
    .then_some(result.tool_call_id.as_str())
}

pub(crate) fn current_request(session: &ChatSession, id: &str) -> Option<Request> {
    if session
        .pending_deliveries
        .iter()
        .any(|delivery| delivery.after_tool_call_id.as_deref() == Some(id))
    {
        return None;
    }
    let message = session
        .messages
        .iter()
        .rev()
        .find(|result| tool_request_id(result) == Some(id))?;
    let request: Request = serde_json::from_value(message.extra.get(REQUEST_KEY)?.clone()).ok()?;
    let projection = session.try_accepted_control_projection().ok()?;
    let base = super::goal_role::current_base_goal(&projection)?;
    (base.message_id == request.goal_id
        && super::goal_role::goal_revision_from_messages(&projection.messages) == request.revision)
        .then_some(request)
}

pub(crate) struct ReportArchives(Mutex<Option<JoinSet<()>>>);

impl Default for ReportArchives {
    fn default() -> Self {
        Self(Mutex::new(Some(JoinSet::new())))
    }
}

impl ReportArchives {
    fn spawn(&self, task: impl std::future::Future<Output = ()> + Send + 'static) {
        let mut guard = self.0.lock();
        let Some(tasks) = guard.as_mut() else {
            tracing::warn!("Verified goal report archival skipped during shutdown");
            return;
        };
        while let Some(result) = tasks.try_join_next() {
            if let Err(error) = result {
                tracing::error!(%error, "Verified goal report archival task failed");
            }
        }
        tasks.spawn(task);
    }

    #[cfg(test)]
    pub(super) async fn wait_for_archive(&self) {
        let mut tasks = self.0.lock().take().unwrap();
        tasks.join_next().await.expect("archive scheduled").unwrap();
        assert!(tasks.is_empty());
    }

    pub(crate) async fn shutdown(&self) {
        let tasks = self.0.lock().take();
        if let Some(mut tasks) = tasks {
            tasks.abort_all();
            while let Some(result) = tasks.join_next().await {
                if let Err(error) = result {
                    if error.is_cancelled() {
                        tracing::warn!("Verified goal report archival interrupted by shutdown");
                    } else {
                        tracing::error!(%error, "Verified goal report archival task failed");
                    }
                }
            }
        }
    }
}

impl Report {
    pub(crate) fn message(&self) -> ChatMessage {
        let mut markdown = format!("**{}**\n\n{}", self.summary, self.report);
        if !self.files_changed.is_empty() {
            markdown.push_str("\n\n**Files changed:**\n");
            for file in &self.files_changed {
                markdown.push_str(&format!("- `{file}`\n"));
            }
        }
        let mut message = ChatMessage::new("plain_text".into(), markdown);
        message.extra.insert("_ui_only".into(), json!(true));
        message.extra.insert("goal_completion".into(), json!(true));
        message
    }

    pub(crate) fn publish(
        self,
        gcx: Arc<GlobalContext>,
        chat_id: String,
        root_id: Option<String>,
        call_id: String,
    ) {
        let event = NotificationEvent::TaskDone {
            chat_id,
            tool_call_id: call_id,
            summary: self.summary.clone(),
            knowledge_path: None,
        };
        crate::event_bus::projections::publish_notification(&gcx, &event);
        if let Some(tx) = &gcx.notification_events_tx {
            let _ = tx.send(event);
        }
        let owner = gcx.clone();
        owner.goal_report_archives.spawn(async move {
            tokio::select! {
                biased;
                _ = crate::background_tasks::wait_for_shutdown(gcx.clone()) => {
                    tracing::warn!("Verified goal report archival interrupted by shutdown");
                }
                _ = self.archive(gcx, root_id) => {},
            }
        });
    }

    async fn archive(self, gcx: Arc<GlobalContext>, root_id: Option<String>) {
        let params = EnrichmentParams {
            base_tags: vec!["task-report".into(), "completed".into()],
            base_filenames: self.files_changed,
            base_kind: "task-report".into(),
            base_title: Some(self.summary),
            source_chat_id: root_id,
        };
        if let Err(error) = memories_add_enriched(
            gcx,
            &refact_core::string_utils::redact_sensitive(&self.report),
            params,
        )
        .await
        {
            tracing::error!(%error, "Failed to save verified goal report to knowledge");
        }
    }
}
