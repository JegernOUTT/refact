use crate::buddy::slot::BuddySlotExt;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::buddy::conversation_ledger::list_recent_buddy_conversations;
use crate::buddy::actor::redact_sensitive;
use crate::buddy::types::BuddyConversationEntry;
use crate::buddy::user_activity::time_of_day_pattern;
use refact_buddy_core::user_action::UserAction;
use crate::call_validation::{ChatContent, ChatMessage, ContextFile};
use crate::app_state::AppState;

pub const BUDDY_PULSE_MARKER: &str = "buddy_project_memory_pulse";
const MAX_PULSE_MARKDOWN_CHARS: usize = 2000;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BuddyPulsePayload {
    pub preferences: Vec<PulsePreference>,
    pub lessons: Vec<PulseLesson>,
    pub friction: PulseFriction,
    pub recent_reports: Vec<PulseReport>,
    pub user_activity: PulseActivitySection,
    pub generated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PulsePreference {
    pub statement: String,
    pub confidence: f32,
    pub last_updated: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PulseLesson {
    pub title: String,
    pub preview: String,
    pub tags: Vec<String>,
    pub updated: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PulseFriction {
    pub top_error_types: Vec<(String, u32)>,
    pub stuck_tasks: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PulseReport {
    pub workflow_id: String,
    pub title: String,
    pub preview: String,
    pub chat_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PulseActivitySection {
    pub grouped: Vec<PulseActivityGroup>,
    pub time_of_day_pattern: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PulseActivityGroup {
    pub action_type: String,
    pub count: u32,
    pub details: Vec<String>,
}

#[derive(Clone)]
struct UserPreferenceRecord {
    statement: String,
    confidence: f32,
    last_updated: String,
}

pub async fn build_buddy_pulse_payload(gcx: AppState) -> Option<BuddyPulsePayload> {
    let buddy_arc = gcx.buddy.buddy.service().clone();
    let project_root = {
        let lock = buddy_arc.lock().await;
        let service = lock.as_ref()?;
        service.project_root.clone()
    };

    let preferences = read_preferences(&project_root).await;
    let lessons = read_lessons(&gcx).await;
    let friction = build_friction(gcx.clone()).await;
    let recent_reports = build_recent_reports(&project_root).await;
    let user_activity = build_activity_section(gcx).await;

    let payload = BuddyPulsePayload {
        preferences,
        lessons,
        friction,
        recent_reports,
        user_activity,
        generated_at: redact(Utc::now().to_rfc3339()),
    };

    if payload_is_empty(&payload) {
        None
    } else {
        Some(payload)
    }
}

/// Turn preparation never waits for Buddy, activity or knowledge index writers: when one is busy
/// the last pulse built for this workspace is reused, or none.
pub async fn build_buddy_pulse_message(gcx: AppState) -> Option<ChatMessage> {
    // Labelled with the workspace it is built for, taken before any of its reads.
    let key = gcx.gcx.preamble_cache.pulse_key(&gcx.gcx);
    let Some(payload) = try_build_buddy_pulse_payload(&gcx).await else {
        return gcx.gcx.preamble_cache.last_pulse(&key);
    };
    let message = payload
        .as_ref()
        .map(|(project, payload)| pulse_message(project, payload));
    gcx.gcx.preamble_cache.commit_pulse(key, message.clone());
    message
}

// moved to crate::chat::prompts
pub use crate::chat::prompts::pulse_project;
use crate::chat::prompts::PULSE_PROJECT_KEY;

/// `None` while Buddy, activity or the knowledge index is busy.
async fn try_build_buddy_pulse_payload(
    gcx: &AppState,
) -> Option<Option<(std::path::PathBuf, BuddyPulsePayload)>> {
    let (project_root, diagnostics) = {
        let lock = gcx.buddy.buddy.service().try_lock().ok()?;
        let Some(service) = lock.as_ref() else {
            return Some(None);
        };
        (service.project_root.clone(), friction_inputs(service))
    };
    let lessons = lessons_for_pulse(&*gcx.gcx.knowledge_index.try_lock().ok()?);
    let actions = gcx.buddy.user_activity.try_lock().ok()?.last_hours(24);
    let payload = BuddyPulsePayload {
        preferences: read_preferences(&project_root).await,
        lessons,
        friction: friction_from(diagnostics),
        recent_reports: build_recent_reports(&project_root).await,
        user_activity: activity_section(&actions),
        generated_at: redact(Utc::now().to_rfc3339()),
    };
    Some((!payload_is_empty(&payload)).then_some((project_root, payload)))
}

fn pulse_message(project: &Path, payload: &BuddyPulsePayload) -> ChatMessage {
    let file_content = render_pulse_as_markdown(payload);
    let mut extra = serde_json::Map::new();
    extra.insert(
        "buddy_pulse_payload".to_string(),
        serde_json::to_value(payload).unwrap_or(serde_json::Value::Null),
    );
    extra.insert(
        PULSE_PROJECT_KEY.to_string(),
        serde_json::Value::String(project.to_string_lossy().into_owned()),
    );
    ChatMessage {
        role: "context_file".to_string(),
        content: ChatContent::ContextFiles(vec![ContextFile {
            file_name: "buddy_project_memory_pulse.md".to_string(),
            file_content,
            line1: 0,
            line2: 0,
            ..Default::default()
        }]),
        tool_call_id: BUDDY_PULSE_MARKER.to_string(),
        extra,
        ..Default::default()
    }
}

pub fn render_pulse_as_markdown(payload: &BuddyPulsePayload) -> String {
    let mut sections = Vec::new();

    if !payload.preferences.is_empty() {
        let mut lines = vec!["## USER PREFERENCES".to_string()];
        for pref in payload.preferences.iter().take(3) {
            lines.push(format!(
                "- {:.2}: {} (updated {})",
                pref.confidence,
                truncate_inline(&redact(&pref.statement), 72),
                redact(&pref.last_updated)
            ));
        }
        sections.push(lines.join("\n"));
    }

    if !payload.lessons.is_empty() {
        let mut lines = vec!["## PROJECT LESSONS".to_string()];
        for lesson in payload.lessons.iter().take(3) {
            let tags = lesson
                .tags
                .iter()
                .take(4)
                .map(redact)
                .collect::<Vec<_>>()
                .join(", ");
            lines.push(format!(
                "- {}: {} [{}]",
                truncate_inline(&redact(&lesson.title), 56),
                truncate_inline(&redact(&lesson.preview), 88),
                tags
            ));
        }
        sections.push(lines.join("\n"));
    }

    if !payload.friction.top_error_types.is_empty() || payload.friction.stuck_tasks > 0 {
        let mut lines = vec!["## RECENT FRICTION".to_string()];
        if !payload.friction.top_error_types.is_empty() {
            lines.push(format!(
                "- top errors: {}",
                payload
                    .friction
                    .top_error_types
                    .iter()
                    .take(3)
                    .map(|(kind, count)| format!("{} ({})", redact(kind), count))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if payload.friction.stuck_tasks > 0 {
            lines.push(format!(
                "- recent stuck task alerts (1h): {}",
                payload.friction.stuck_tasks
            ));
        }
        sections.push(lines.join("\n"));
    }

    if !payload.recent_reports.is_empty() {
        let mut lines = vec!["## RECENT BUDDY REPORTS".to_string()];
        for report in payload.recent_reports.iter().take(2) {
            lines.push(format!(
                "- {}: {} ({})",
                redact(&report.title),
                truncate_inline(&redact(&report.preview), 96),
                redact(&report.chat_id)
            ));
        }
        sections.push(lines.join("\n"));
    }

    if !payload.user_activity.grouped.is_empty() {
        let mut lines = vec!["## USER ACTIVITY (last 24h)".to_string()];
        lines.push(format!(
            "- pattern: {}",
            redact(&payload.user_activity.time_of_day_pattern)
        ));
        for group in payload.user_activity.grouped.iter().take(5) {
            let details = group
                .details
                .iter()
                .take(3)
                .map(redact)
                .collect::<Vec<_>>()
                .join("; ");
            if details.is_empty() {
                lines.push(format!("- {}: {}", redact(&group.action_type), group.count));
            } else {
                lines.push(format!(
                    "- {}: {} ({})",
                    redact(&group.action_type),
                    group.count,
                    truncate_inline(&details, 120)
                ));
            }
        }
        sections.push(lines.join("\n"));
    }
    let footer = format!("_Generated {}_", redact(&payload.generated_at));
    let mut out = sections;
    out.push(footer);
    cap_markdown_chars(out.join("\n\n"), MAX_PULSE_MARKDOWN_CHARS)
}

fn cap_markdown_chars(markdown: String, max_chars: usize) -> String {
    if markdown.chars().count() <= max_chars {
        return markdown;
    }
    let marker = "\n...[truncated]";
    let keep_chars = max_chars.saturating_sub(marker.chars().count());
    let mut truncated = markdown.chars().take(keep_chars).collect::<String>();
    truncated.push_str(marker);
    truncated
}

fn truncate_inline(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let marker = "...";
    let keep_chars = max_chars.saturating_sub(marker.chars().count());
    let mut truncated = text.chars().take(keep_chars).collect::<String>();
    truncated.push_str(marker);
    truncated
}

async fn read_preferences(project_root: &Path) -> Vec<PulsePreference> {
    let path = project_root.join(".refact/buddy/user_profile.md");
    let Ok(text) = tokio::fs::read_to_string(path).await else {
        return Vec::new();
    };
    let mut prefs = parse_user_profile(&text)
        .into_iter()
        .filter(|pref| pref.confidence >= 0.5)
        .map(|pref| PulsePreference {
            statement: redact(pref.statement),
            confidence: pref.confidence,
            last_updated: redact(pref.last_updated),
        })
        .collect::<Vec<_>>();
    prefs.sort_by(|a, b| {
        b.confidence
            .partial_cmp(&a.confidence)
            .unwrap_or(Ordering::Equal)
            .then_with(|| b.last_updated.cmp(&a.last_updated))
            .then_with(|| a.statement.cmp(&b.statement))
    });
    prefs.truncate(5);
    prefs
}

fn parse_user_profile(text: &str) -> Vec<UserPreferenceRecord> {
    let mut prefs = Vec::new();
    let mut current: Option<UserPreferenceRecord> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.strip_prefix("## ").is_some() {
            if let Some(pref) = current.take() {
                if !pref.statement.is_empty() {
                    prefs.push(pref);
                }
            }
            current = Some(UserPreferenceRecord {
                statement: String::new(),
                confidence: 0.0,
                last_updated: String::new(),
            });
            continue;
        }
        let Some(pref) = current.as_mut() else {
            continue;
        };
        if let Some(value) = line.strip_prefix("- statement:") {
            pref.statement = parse_profile_value(value);
        } else if let Some(value) = line.strip_prefix("- confidence:") {
            pref.confidence = value.trim().parse::<f32>().unwrap_or(0.0);
        } else if let Some(value) = line.strip_prefix("- last_updated:") {
            pref.last_updated = parse_profile_value(value);
        }
    }
    if let Some(pref) = current {
        if !pref.statement.is_empty() {
            prefs.push(pref);
        }
    }
    prefs
}

fn parse_profile_value(value: &str) -> String {
    let value = value.trim();
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        value[1..value.len() - 1].replace("\\\"", "\"")
    } else {
        value.to_string()
    }
}

async fn read_lessons(app: &AppState) -> Vec<PulseLesson> {
    lessons_for_pulse(&*app.gcx.knowledge_index.lock().await)
}

fn lessons_for_pulse(index: &crate::knowledge_index::KnowledgeIndex) -> Vec<PulseLesson> {
    index
        .lessons_for_pulse(5)
        .into_iter()
        .map(|card| {
            let updated = card
                .updated
                .clone()
                .or_else(|| card.created_at.clone())
                .or_else(|| card.created.clone())
                .unwrap_or_default();
            let preview = card
                .description
                .clone()
                .or_else(|| card.summary.clone())
                .unwrap_or_default();
            PulseLesson {
                title: redact(card.title),
                preview: redact(preview),
                tags: card.tags.iter().map(redact).collect::<Vec<_>>(),
                updated: redact(updated),
            }
        })
        .collect()
}

type FrictionInputs = (
    Vec<crate::buddy::diagnostics::DiagnosticContext>,
    Vec<String>,
    u32,
);

fn friction_inputs(service: &crate::buddy::actor::BuddyService) -> FrictionInputs {
    (
        service.recent_diagnostics.clone(),
        service.pulse.diagnostics.top_error_types.clone(),
        service.pulse.tasks.recent_stuck_alert_count_1h(),
    )
}

async fn build_friction(gcx: AppState) -> PulseFriction {
    let buddy_arc = gcx.buddy.buddy.service().clone();
    let inputs = {
        let lock = buddy_arc.lock().await;
        let Some(service) = lock.as_ref() else {
            return PulseFriction::default();
        };
        friction_inputs(service)
    };
    friction_from(inputs)
}

fn friction_from(
    (diagnostics, pulse_diagnostic_types, stuck_tasks): FrictionInputs,
) -> PulseFriction {
    let cutoff = Utc::now() - Duration::hours(1);
    let mut counts: HashMap<String, u32> = HashMap::new();
    for diag in &diagnostics {
        let recent = DateTime::parse_from_rfc3339(&diag.collected_at)
            .map(|dt| dt.with_timezone(&Utc) >= cutoff)
            .unwrap_or(true);
        if recent {
            *counts.entry(redact(&diag.error_type)).or_insert(0) += 1;
        }
    }
    for error_type in pulse_diagnostic_types {
        counts.entry(redact(error_type)).or_insert(1);
    }
    let mut top_error_types = counts.into_iter().collect::<Vec<_>>();
    top_error_types.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    top_error_types.truncate(3);
    PulseFriction {
        top_error_types,
        stuck_tasks,
    }
}

async fn build_recent_reports(project_root: &Path) -> Vec<PulseReport> {
    list_recent_buddy_conversations(project_root, 2)
        .await
        .into_iter()
        .map(report_from_entry)
        .collect()
}

/// A Buddy conversation or workflow as the project-wide pulse names it: by its static badge or
/// its kind, never by its free-form title, which for a conversation can carry the user's own
/// words from that chat.
fn report_from_entry(entry: BuddyConversationEntry) -> PulseReport {
    let label = entry
        .badge
        .as_deref()
        .map(str::trim)
        .filter(|badge| !badge.is_empty())
        .unwrap_or(&entry.kind)
        .to_string();
    PulseReport {
        workflow_id: redact(&entry.kind),
        title: redact(truncate_inline(&label, 32)),
        preview: redact(format!(
            "{}; {} messages; updated {}",
            entry.status, entry.message_count, entry.updated_at
        )),
        chat_id: redact(entry.id),
    }
}

async fn build_activity_section(gcx: AppState) -> PulseActivitySection {
    let user_activity = gcx.buddy.user_activity.clone();
    let actions = user_activity.lock().await.last_hours(24);
    activity_section(&actions)
}

fn activity_section(actions: &[UserAction]) -> PulseActivitySection {
    if actions.is_empty() {
        return PulseActivitySection {
            grouped: Vec::new(),
            time_of_day_pattern: redact(time_of_day_pattern(actions)),
        };
    }
    PulseActivitySection {
        grouped: group_activity(actions),
        time_of_day_pattern: redact(time_of_day_pattern(actions)),
    }
}

fn group_activity(actions: &[UserAction]) -> Vec<PulseActivityGroup> {
    let mut grouped: BTreeMap<String, PulseActivityGroup> = BTreeMap::new();
    for action in actions {
        let (action_type, detail) = action_summary(action);
        let group = grouped
            .entry(action_type.clone())
            .or_insert_with(|| PulseActivityGroup {
                action_type,
                count: 0,
                details: Vec::new(),
            });
        group.count = group.count.saturating_add(1);
        if let Some(detail) = detail {
            if group.details.len() < 3 && !group.details.contains(&detail) {
                group.details.push(detail);
            }
        }
    }
    let mut groups = grouped.into_values().collect::<Vec<_>>();
    groups.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| a.action_type.cmp(&b.action_type))
    });
    groups
}

/// What the project-wide pulse may say about one action. The pulse reaches every chat of the
/// project, so it never repeats one chat's content in another: a chat start is only counted
/// (its preview is that chat's raw first prompt), a command contributes its program name alone
/// and a task failure is counted without its card text. Historic activity records that still
/// carry such text are projected the same way, since this is the only path that reads them.
fn action_summary(action: &UserAction) -> (String, Option<String>) {
    match action {
        UserAction::FileOpened {
            path, ..
        } => ("file_opened".to_string(), Some(redact(path))),
        UserAction::SnippetSelected {
            path,
            lines,
            ..
        } => (
            "snippet_selected".to_string(),
            Some(redact(format!("{}:{}-{}", path, lines.0, lines.1))),
        ),
        UserAction::ToolApproved {
            tool_name, ..
        } => ("tool_approved".to_string(), Some(redact(tool_name))),
        UserAction::ToolRejected {
            tool_name, ..
        } => ("tool_rejected".to_string(), Some(redact(tool_name))),
        UserAction::CommandRun {
            command_preview, ..
        } => (
            "command_run".to_string(),
            command_program(command_preview).map(redact),
        ),
        UserAction::WorkspaceChanged {
            folders_added,
            folders_removed,
            ..
        } => (
            "workspace_changed".to_string(),
            Some(redact(format!(
                "+{} -{}",
                folders_added.join(","),
                folders_removed.join(",")
            ))),
        ),
        UserAction::CommitMade {
            sha,
            message_first_line,
            files,
            ..
        } => (
            "commit_made".to_string(),
            Some(redact(format!(
                "{} {} files {}",
                sha, files, message_first_line
            ))),
        ),
        UserAction::TaskFailed {
            ..
        } => ("task_failed".to_string(), None),
        UserAction::ChatStarted {
            ..
        } => ("chat_started".to_string(), None),
    }
}

/// The program a command ran, without its arguments or environment: a short plain name, or
/// nothing when the command does not start with one.
fn command_program(command: &str) -> Option<String> {
    let token = command
        .split_whitespace()
        .find(|token| !token.contains('='))?;
    let name = token.rsplit(['/', '\\']).next()?;
    let plain = (1..=32).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+'));
    plain.then(|| name.to_string())
}

fn payload_is_empty(payload: &BuddyPulsePayload) -> bool {
    payload.preferences.is_empty()
        && payload.lessons.is_empty()
        && payload.recent_reports.is_empty()
        && payload.user_activity.grouped.is_empty()
        && payload.friction.top_error_types.is_empty()
        && payload.friction.stuck_tasks == 0
}

fn redact(text: impl AsRef<str>) -> String {
    redact_sensitive(text.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SENTINEL: &str = "PULSE-SENTINEL-7f3a";

    fn leaky_activity() -> Vec<UserAction> {
        let ts = Utc::now();
        vec![
            UserAction::ChatStarted {
                chat_id: "chat-a".into(),
                first_user_text_preview: format!("please look at {SENTINEL} before the demo"),
                ts,
            },
            UserAction::ChatStarted {
                chat_id: "chat-c".into(),
                first_user_text_preview: format!("{SENTINEL} again"),
                ts,
            },
            UserAction::CommandRun {
                command_preview: format!("RUST_LOG=debug /usr/bin/cargo test -- {SENTINEL}"),
                chat_id: "chat-a".into(),
                ts,
            },
            UserAction::CommandRun {
                command_preview: format!("\"{SENTINEL}\" --verbose"),
                chat_id: "chat-a".into(),
                ts,
            },
            UserAction::TaskFailed {
                task_id: format!("task-{SENTINEL}"),
                reason_short: format!("the user asked: {SENTINEL}"),
                ts,
            },
            UserAction::ToolApproved {
                tool_name: "shell".into(),
                chat_id: "chat-a".into(),
                ts,
            },
        ]
    }

    fn markdown_of(message: &ChatMessage) -> String {
        match &message.content {
            ChatContent::ContextFiles(files) => files[0].file_content.clone(),
            other => panic!("unexpected pulse content {other:?}"),
        }
    }

    #[test]
    fn another_chats_raw_prompt_never_reaches_the_project_pulse() {
        let section = activity_section(&leaky_activity());
        let group = |kind: &str| {
            section
                .grouped
                .iter()
                .find(|group| group.action_type == kind)
                .unwrap_or_else(|| panic!("no {kind} group"))
                .clone()
        };
        assert_eq!(group("chat_started").count, 2);
        assert!(group("chat_started").details.is_empty());
        assert_eq!(group("command_run").count, 2);
        assert_eq!(group("command_run").details, vec!["cargo".to_string()]);
        assert_eq!(group("task_failed").count, 1);
        assert!(group("task_failed").details.is_empty());
        assert_eq!(group("tool_approved").details, vec!["shell".to_string()]);

        let payload = BuddyPulsePayload {
            user_activity: section,
            generated_at: "2026-01-01T00:00:00Z".into(),
            ..Default::default()
        };
        let message = pulse_message(Path::new("/project"), &payload);
        let markdown = markdown_of(&message);
        assert!(markdown.contains("- chat_started: 2\n"), "{markdown}");
        assert!(markdown.contains("- command_run: 2 (cargo)"), "{markdown}");
        assert!(markdown.contains("- task_failed: 1"), "{markdown}");
        // Neither the model-visible file nor the payload kept beside it carries the prompt.
        let whole = serde_json::to_string(&message).unwrap();
        assert!(!whole.contains(SENTINEL), "{whole}");
        assert!(!whole.contains("before the demo"));
    }

    #[test]
    fn buddy_reports_are_named_by_badge_or_kind_never_by_their_free_title() {
        let entry = BuddyConversationEntry {
            id: "conversation-1".into(),
            kind: "companion".into(),
            flow: None,
            title: format!("{SENTINEL}: what I asked Buddy"),
            created_at: "2026-01-01T00:00:00Z".into(),
            updated_at: "2026-01-01T00:00:00Z".into(),
            status: "completed".into(),
            message_count: 3,
            icon: "x".into(),
            badge: None,
        };
        let report = report_from_entry(entry.clone());
        assert_eq!(report.title, "companion");
        assert_eq!(
            report.preview,
            "completed; 3 messages; updated 2026-01-01T00:00:00Z"
        );
        let badged = report_from_entry(BuddyConversationEntry {
            badge: Some(" Refactor ".into()),
            ..entry
        });
        assert_eq!(badged.title, "Refactor");
        let rendered = render_pulse_as_markdown(&BuddyPulsePayload {
            recent_reports: vec![report, badged],
            generated_at: "2026-01-01T00:00:00Z".into(),
            ..Default::default()
        });
        assert!(!rendered.contains(SENTINEL), "{rendered}");
        assert!(rendered.contains("- Refactor: completed"), "{rendered}");
    }

    #[test]
    fn a_command_contributes_only_a_plain_program_name() {
        assert_eq!(
            command_program("cargo test --all").as_deref(),
            Some("cargo")
        );
        assert_eq!(
            command_program("  /usr/local/bin/python3.12 x.py").as_deref(),
            Some("python3.12")
        );
        assert_eq!(
            command_program("FOO=1 BAR=2 g++ main.cpp").as_deref(),
            Some("g++")
        );
        assert_eq!(
            command_program(r"C:\tools\rg.exe pattern").as_deref(),
            Some("rg.exe")
        );
        assert_eq!(command_program("\"quoted text\" arg"), None);
        assert_eq!(command_program("echo$(whoami)"), None);
        assert_eq!(command_program(&"x".repeat(33)), None);
        assert_eq!(command_program(""), None);
        assert_eq!(command_program("A=1"), None);
    }
}
