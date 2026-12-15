use std::path::Path;

use chrono::Utc;
use refact_core::retry_policy::{classify_user_error, UserErrorCategory};
use serde::{Deserialize, Serialize};
use tracing::warn;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowFailureCategory {
    ModelUnavailable,
    ContextTooLarge,
    ToolUnavailable,
    ToolFailed,
    WorkspaceRootUnavailable,
    InvalidRequest,
    ProviderTransient,
    ProviderRateLimit,
    AuthenticationFailed,
    BillingQuota,
    ContentPolicy,
    Privacy,
    Cancelled,
    Unknown,
}

impl WorkflowFailureCategory {
    pub fn classify(error: &str) -> Self {
        let lower = error.to_lowercase();
        if lower.trim() == "aborted"
            || lower.contains("original error: aborted")
            || lower.contains("cancelled")
            || lower.contains("canceled")
            || lower.contains("request aborted")
            || lower.contains("operation aborted")
            || lower.contains("aborterror")
            || lower.contains("context canceled")
        {
            return Self::Cancelled;
        }
        // Local admission marks these as invalid requests to prevent retries. The
        // provider has not received a request, even when a workflow wraps the error.
        if lower.contains("background housekeeping budget refused: no trusted workspace root for automatic producer ")
            || lower.contains("background housekeeping budget refused: workspace root is not canonical:")
        {
            return Self::WorkspaceRootUnavailable;
        }
        if lower.contains("tool '") && lower.contains("not found")
            || lower.contains("unknown tool")
            || lower.contains("tool not found")
        {
            return Self::ToolUnavailable;
        }
        if lower.contains("tool failed")
            || lower.contains("tool execution failed")
            || lower.contains("tool call failed")
        {
            return Self::ToolFailed;
        }
        match classify_user_error(error) {
            UserErrorCategory::ModelUnavailable => Self::ModelUnavailable,
            UserErrorCategory::ContextTooLarge => Self::ContextTooLarge,
            UserErrorCategory::InvalidRequest | UserErrorCategory::ToolSchemaInvalid => {
                Self::InvalidRequest
            }
            UserErrorCategory::ProviderTransient
            | UserErrorCategory::NetworkFailure
            | UserErrorCategory::StreamCorrupted => Self::ProviderTransient,
            UserErrorCategory::ProviderRateLimit
                if lower.contains("weekly/monthly limit exhausted") =>
            {
                Self::BillingQuota
            }
            UserErrorCategory::ProviderRateLimit => Self::ProviderRateLimit,
            UserErrorCategory::AuthenticationFailed => Self::AuthenticationFailed,
            UserErrorCategory::BillingQuota => Self::BillingQuota,
            UserErrorCategory::ContentPolicy => Self::ContentPolicy,
            UserErrorCategory::Privacy => Self::Privacy,
            UserErrorCategory::Unknown if lower.contains("invalid_request_error") => {
                Self::InvalidRequest
            }
            UserErrorCategory::Unknown => Self::Unknown,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ModelUnavailable => "model_unavailable",
            Self::ContextTooLarge => "context_too_large",
            Self::ToolUnavailable => "tool_unavailable",
            Self::ToolFailed => "tool_failed",
            Self::WorkspaceRootUnavailable => "workspace_root_unavailable",
            Self::InvalidRequest => "invalid_request",
            Self::ProviderTransient => "provider_transient",
            Self::ProviderRateLimit => "provider_rate_limit",
            Self::AuthenticationFailed => "authentication_failed",
            Self::BillingQuota => "billing_quota",
            Self::ContentPolicy => "content_policy",
            Self::Privacy => "privacy",
            Self::Cancelled => "cancelled",
            Self::Unknown => "unknown",
        }
    }

    pub fn title(&self) -> &'static str {
        match self {
            Self::ModelUnavailable => "Model unavailable",
            Self::ContextTooLarge => "Context too large",
            Self::ToolUnavailable => "Tool unavailable",
            Self::ToolFailed => "Tool failed",
            Self::InvalidRequest => "Invalid request",
            Self::WorkspaceRootUnavailable => "Workspace root unavailable",
            Self::ProviderTransient => "Provider temporarily unavailable",
            Self::ProviderRateLimit => "Rate limit reached",
            Self::AuthenticationFailed => "Authentication failed",
            Self::BillingQuota => "Billing or quota limit reached",
            Self::ContentPolicy => "Content policy blocked request",
            Self::Privacy => "Privacy check blocked",
            Self::Cancelled => "Workflow cancelled",
            Self::Unknown => "Workflow failed",
        }
    }

    pub fn priority(&self) -> &'static str {
        match self {
            Self::AuthenticationFailed | Self::BillingQuota | Self::ContentPolicy => "critical",
            Self::ModelUnavailable
            | Self::ContextTooLarge
            | Self::ToolUnavailable
            | Self::ToolFailed
            | Self::Privacy
            | Self::WorkspaceRootUnavailable
            | Self::InvalidRequest => "high",
            Self::ProviderTransient | Self::ProviderRateLimit => "normal",
            Self::Cancelled | Self::Unknown => "normal",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowFailureReport {
    pub workflow_id: String,
    pub category: WorkflowFailureCategory,
    pub summary: String,
    pub detail: String,
    pub chat_id: Option<String>,
}

pub fn workflow_label(workflow_id: &str) -> &str {
    match workflow_id {
        "commit_msg" => "commit message generation",
        "follow_up" => "follow-up suggestions",
        "compression" => "chat compression",
        "memory_extract" => "memo extraction",
        "knowledge_update" => "knowledge graph update",
        "title_generating" => "title generation",
        "commit_message" => "commit message generation",
        "compress_trajectory" => "chat compression",
        "memo_extraction" => "memo extraction",
        "kg_enrich" => "knowledge graph enrichment",
        "kg_deprecate" => "knowledge cleanup",
        _ => workflow_id,
    }
}

/// How a workflow's runs are allowed to reach the user's Desk.
///
/// `UserFacing` is the default for every workflow: each run publishes a work
/// item the user can read. `Housekeeping` is for continuous background
/// maintenance whose individual runs are not news to anybody — those publish
/// no work item at all and become visible only when they are durably blocked,
/// as exactly one item.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowVisibility {
    #[default]
    UserFacing,
    Housekeeping,
}

impl WorkflowVisibility {
    pub fn is_housekeeping(self) -> bool {
        matches!(self, Self::Housekeeping)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::UserFacing => "user_facing",
            Self::Housekeeping => "housekeeping",
        }
    }
}

/// Classification is declared per workflow id and defaults to `UserFacing`, so
/// a workflow is never silently hidden by being forgotten here.
///
/// `memo_extraction` is housekeeping: it sweeps abandoned trajectories on a
/// five-minute timer, so its per-run result is maintenance noise rather than a
/// reading the user asked for. Publishing it per run collapsed 7,867 distinct
/// trajectories onto one constant-fingerprint row carrying 1,698 artifact
/// revisions; giving each run a real fingerprint would have produced ~1,698
/// separate Desk rows instead. Neither is a report anybody wants, so it
/// publishes nothing until it is blocked.
pub fn workflow_visibility(workflow_id: &str) -> WorkflowVisibility {
    if HOUSEKEEPING_WORKFLOWS.contains(&workflow_id) {
        WorkflowVisibility::Housekeeping
    } else {
        WorkflowVisibility::UserFacing
    }
}

/// Every workflow id classified as `Housekeeping`, enumerable so an upgrade can
/// retire the per-run rows these ids published before the classification existed.
/// `memory_extract` is the legacy alias of `memo_extraction` and is listed for
/// the same reason, not because a second sweep exists.
pub const HOUSEKEEPING_WORKFLOWS: &[&str] = &["memo_extraction", "memory_extract"];

/// Consecutive failed housekeeping runs before background maintenance counts as
/// durably blocked rather than transiently unlucky. Deliberately the same 3 as
/// `trajectory_memos`' rate-limit breaker threshold and its per-trajectory
/// abandonment threshold, so the Desk becomes visible at the same moment the
/// loop actually stops doing work.
pub const HOUSEKEEPING_BLOCK_THRESHOLD: u32 = 3;

/// The one reading a blocked housekeeping loop owes the user: what stopped, and
/// what they can do about it. Deliberately free of counters and timestamps so
/// repeated publication folds into the existing revision instead of growing a
/// revision per retry.
pub fn housekeeping_blocked_report(
    workflow_id: &str,
    category: Option<&WorkflowFailureCategory>,
) -> (String, String) {
    let label = workflow_label(workflow_id);
    let title = format!("Background {label} is blocked");
    if category == Some(&WorkflowFailureCategory::WorkspaceRootUnavailable) {
        return (
            title,
            format!(
                "Background {label} stopped retrying because Buddy could not verify a local workspace root. Open the project folder or restore access to it."
            ),
        );
    }
    let cause = match category {
        Some(WorkflowFailureCategory::ProviderRateLimit) => {
            "the configured provider refused the requests with a rate limit"
        }
        Some(WorkflowFailureCategory::BillingQuota) => "a billing or quota limit was reached",
        Some(WorkflowFailureCategory::AuthenticationFailed) => {
            "the provider rejected the credentials"
        }
        Some(WorkflowFailureCategory::ModelUnavailable) => "the model it runs on is not available",
        Some(WorkflowFailureCategory::ContextTooLarge) => {
            "the inputs it was given exceeded the model's context"
        }
        Some(WorkflowFailureCategory::ToolUnavailable)
        | Some(WorkflowFailureCategory::ToolFailed) => "a tool it depends on failed",
        Some(WorkflowFailureCategory::ContentPolicy) => "a content policy blocked the requests",
        Some(WorkflowFailureCategory::Privacy) => "the local privacy check blocked the requests",
        _ => "its runs kept failing",
    };
    let body = format!(
        "Background {label} stopped retrying because {cause}. \
         This is maintenance Buddy normally does silently, so nothing you were working on has been lost \
         and no earlier result has been discarded.\n\n\
         What you can do: wait for the provider to recover, switch the Buddy model slot to a provider that is answering, \
         or turn the background sweep off. Buddy retries on its own and this item clears as soon as a run succeeds again."
    );
    (title, body)
}

#[derive(Debug, Serialize, Deserialize)]
pub struct WorkflowEntry {
    timestamp: String,
    input_summary: String,
    output_summary: String,
    success: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failure_category: Option<WorkflowFailureCategory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failure_summary: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct WorkflowTranscript {
    entries: Vec<WorkflowEntry>,
}

const MAX_ENTRIES: usize = 100;

pub async fn append_workflow_entry(path: &Path, output_summary: &str, success: bool) -> bool {
    append_workflow_entry_with_failure(path, output_summary, success, None).await
}

pub async fn append_workflow_entry_with_failure(
    path: &Path,
    output_summary: &str,
    success: bool,
    failure: Option<(&WorkflowFailureCategory, &str)>,
) -> bool {
    let entry = WorkflowEntry {
        timestamp: Utc::now().to_rfc3339(),
        input_summary: String::new(),
        output_summary: output_summary.to_string(),
        success,
        failure_category: failure.map(|(category, _)| category.clone()),
        failure_summary: failure
            .map(|(_, summary)| summary.trim().to_string())
            .filter(|summary| !summary.is_empty()),
    };

    let mut transcript = match tokio::fs::read_to_string(path).await {
        Ok(content) => {
            serde_json::from_str::<WorkflowTranscript>(&content).unwrap_or(WorkflowTranscript {
                entries: vec![],
            })
        }
        Err(_) => WorkflowTranscript {
            entries: vec![],
        },
    };

    transcript.entries.push(entry);
    if transcript.entries.len() > MAX_ENTRIES {
        let drain = transcript.entries.len() - MAX_ENTRIES;
        transcript.entries.drain(0..drain);
    }

    if let Err(e) = crate::storage::atomic_write_json(path, &transcript).await {
        warn!(
            "buddy: failed to write workflow transcript {:?}: {}",
            path, e
        );
        return false;
    }
    true
}

/// Whether `id` can name a Buddy workflow (moved from `buddy::actor`).
pub fn validate_workflow_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// How a Buddy-wrapped workflow run ended (moved from `buddy::outcome_runtime`).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum WorkflowTerminal {
    NoChange,
    Partial { failure_class: Option<String> },
    Blocked { failure_class: Option<String> },
    Cancelled { failure_class: Option<String> },
    Failed { failure_class: Option<String> },
    Completed,
    Inconclusive,
}

pub fn terminal_from_workflow_result(result: &Result<(), String>) -> WorkflowTerminal {
    match result {
        Ok(()) => WorkflowTerminal::Inconclusive,
        Err(error) => {
            let category = WorkflowFailureCategory::classify(error);
            let failure_class = Some(category.as_str().to_string());
            if category == WorkflowFailureCategory::Cancelled {
                WorkflowTerminal::Cancelled {
                    failure_class,
                }
            } else {
                WorkflowTerminal::Failed {
                    failure_class,
                }
            }
        }
    }
}

pub fn workflow_failure_summary(category: &WorkflowFailureCategory, error: &str) -> String {
    let detail = redact_and_cap_text(error, 240);
    match category {
        WorkflowFailureCategory::ModelUnavailable => format!(
            "Model unavailable — check Buddy/default model settings. {}",
            detail
        ),
        WorkflowFailureCategory::ContextTooLarge => {
            "Context too large — Buddy needs a smaller prompt or compaction before retrying."
                .to_string()
        }
        WorkflowFailureCategory::ToolUnavailable => format!(
            "Tool unavailable — the workflow referenced a tool that is not registered. {}",
            detail
        ),
        WorkflowFailureCategory::ToolFailed => format!("Tool failed during workflow. {}", detail),
        WorkflowFailureCategory::WorkspaceRootUnavailable => {
            "Buddy could not verify a local workspace root. Open the project folder or restore access to it."
                .to_string()
        }
        WorkflowFailureCategory::InvalidRequest => format!("Invalid provider request. {}", detail),
        WorkflowFailureCategory::ProviderTransient => {
            format!("Provider temporarily unavailable. {}", detail)
        }
        WorkflowFailureCategory::ProviderRateLimit => {
            format!("Provider rate limit reached. {}", detail)
        }
        WorkflowFailureCategory::AuthenticationFailed => {
            format!("Authentication failed. {}", detail)
        }
        WorkflowFailureCategory::BillingQuota => {
            format!("Billing or quota limit reached. {}", detail)
        }
        WorkflowFailureCategory::ContentPolicy => {
            format!("Content policy blocked the request. {}", detail)
        }
        WorkflowFailureCategory::Privacy => {
            format!("Local privacy check blocked the request. {}", detail)
        }
        WorkflowFailureCategory::Cancelled => "Workflow cancelled before completion.".to_string(),
        WorkflowFailureCategory::Unknown => format!("Workflow failed. {}", detail),
    }
}

pub fn workflow_failure_report(
    workflow_id: &str,
    error: &str,
    chat_id: Option<String>,
) -> WorkflowFailureReport {
    let category = WorkflowFailureCategory::classify(error);
    WorkflowFailureReport {
        workflow_id: workflow_id.to_string(),
        summary: workflow_failure_summary(&category, error),
        detail: redact_and_cap_text(error, 1_000),
        category,
        chat_id,
    }
}

const REDACTION_SCAN_MULTIPLIER: usize = 4;
const REDACTION_SCAN_EXTRA_CHARS: usize = 4_096;
const TRUNCATED_MARKER: &str = "\n...[truncated]";

/// Redacts secrets from `text` and caps it at `max_chars` bytes with a truncation marker
/// (moved from `buddy::jobs::autonomous_chats`).
pub fn redact_and_cap_text(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let scan_cap = redaction_scan_cap(max_chars);
    let (scan_text, truncated) = bounded_redaction_window(text, scan_cap);
    let mut redacted = refact_core::string_utils::redact_sensitive(scan_text);
    if truncated {
        redacted.push_str(TRUNCATED_MARKER);
    }
    cap_text(&redacted, max_chars)
}

fn redaction_scan_cap(max_chars: usize) -> usize {
    max_chars
        .saturating_mul(REDACTION_SCAN_MULTIPLIER)
        .max(max_chars.saturating_add(REDACTION_SCAN_EXTRA_CHARS))
}

fn bounded_redaction_window(text: &str, scan_cap: usize) -> (&str, bool) {
    if text.len() <= scan_cap {
        return (text, false);
    }

    let prefix = refact_core::string_utils::safe_truncate(text, scan_cap);
    if prefix
        .chars()
        .last()
        .map(is_redaction_boundary)
        .unwrap_or(true)
        || text[prefix.len()..]
            .chars()
            .next()
            .map(is_redaction_boundary)
            .unwrap_or(false)
    {
        return (prefix, true);
    }

    let end = prefix
        .char_indices()
        .rev()
        .find(|(_, ch)| is_redaction_boundary(*ch))
        .map(|(idx, ch)| idx + ch.len_utf8())
        .unwrap_or(0);

    (&prefix[..end], true)
}

fn is_redaction_boundary(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            ',' | ';' | ')' | ']' | '}' | '"' | '\'' | '`' | '<' | '>'
        )
}

fn cap_text(text: &str, max_chars: usize) -> String {
    if text.len() <= max_chars {
        return text.to_string();
    }
    if max_chars <= TRUNCATED_MARKER.len() {
        return refact_core::string_utils::safe_truncate(TRUNCATED_MARKER, max_chars).to_string();
    }
    let keep = max_chars - TRUNCATED_MARKER.len();
    let prefix = refact_core::string_utils::safe_truncate(text, keep)
        .trim_end()
        .to_string();
    format!("{}{}", prefix, TRUNCATED_MARKER)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_redaction_window_does_not_split_secret_tokens() {
        let raw = format!("{} sk-{}", "x".repeat(32), "a".repeat(128));
        let (window, truncated) = bounded_redaction_window(&raw, 48);

        assert!(truncated);
        assert!(!window.contains("sk-"));
    }

    #[test]
    fn workflow_failure_category_classifies_model_tool_and_cancellation_errors() {
        assert_eq!(
            WorkflowFailureCategory::classify("OpenAI 404: model refact/gpt-4.1-nano not found"),
            WorkflowFailureCategory::ModelUnavailable
        );
        assert_eq!(
            WorkflowFailureCategory::classify("Error: tool 'buddy_log_activity' not found"),
            WorkflowFailureCategory::ToolUnavailable
        );

        for error in [
            "cancelled by user",
            "canceled by user",
            "request aborted by client",
            "operation aborted",
            "AbortError: stopped",
            "context canceled",
        ] {
            assert_eq!(
                WorkflowFailureCategory::classify(error),
                WorkflowFailureCategory::Cancelled,
                "{error}"
            );
        }
    }

    #[test]
    fn housekeeping_root_refusals_are_local_but_invalid_provider_requests_are_not() {
        for error in [
            "background housekeeping budget refused: no trusted workspace root for automatic producer buddy_system (invalid request, not retried)",
            "Workflow failed: background housekeeping budget refused: workspace root is not canonical: not found (invalid request, not retried)",
        ] {
            let report = workflow_failure_report("memo_extraction", error, None);
            assert_eq!(report.category, WorkflowFailureCategory::WorkspaceRootUnavailable);
            assert_eq!(report.category.as_str(), "workspace_root_unavailable");
            assert!(report.summary.contains("local workspace root"));
            let (_, body) = housekeeping_blocked_report("memo_extraction", Some(&report.category));
            assert!(body.contains("Open the project folder"));
            assert!(!body.contains("provider"));
        }
        let remote = workflow_failure_report(
            "memo_extraction",
            "OpenAI invalid_request_error: no trusted workspace root",
            None,
        );
        assert_eq!(remote.category, WorkflowFailureCategory::InvalidRequest);
        assert!(remote.summary.starts_with("Invalid provider request."));
        assert_eq!(
            WorkflowFailureCategory::classify("Anthropic invalid_request_error: prompt is too long: 201000 tokens > 200000 maximum context window"),
            WorkflowFailureCategory::ContextTooLarge
        );
    }

    #[test]
    fn local_privacy_failure_keeps_its_category_in_workflow_reports() {
        let category = WorkflowFailureCategory::classify(
            "Output withheld by user privacy policy — privacy metadata or policy could not be verified.",
        );
        assert_eq!(category, WorkflowFailureCategory::Privacy);
        assert_eq!(category.as_str(), "privacy");
        assert_eq!(category.title(), "Privacy check blocked");
        assert_eq!(category.priority(), "high");
        let encoded = serde_json::to_value(&category).unwrap();
        assert_eq!(encoded, "privacy");
        assert_eq!(
            serde_json::from_value::<WorkflowFailureCategory>(encoded).unwrap(),
            category
        );
    }

    #[tokio::test]
    async fn workflow_transcript_records_failure_category() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workflow.json");

        assert!(
            append_workflow_entry_with_failure(
                &path,
                "model unavailable: refact/gpt-4.1-nano",
                false,
                Some((
                    &WorkflowFailureCategory::ModelUnavailable,
                    "Model unavailable",
                )),
            )
            .await
        );

        let value: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(path).await.unwrap()).unwrap();
        let entry = &value["entries"][0];
        assert_eq!(entry["success"], false);
        assert_eq!(entry["failure_category"], "model_unavailable");
        assert_eq!(entry["failure_summary"], "Model unavailable");
    }
}
