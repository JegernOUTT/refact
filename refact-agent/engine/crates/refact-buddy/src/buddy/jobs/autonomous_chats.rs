use crate::buddy::slot::BuddySlotExt;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::Utc;
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::buddy::actor::{make_runtime_event, render_buddy_runtime_event, validate_workflow_id};
use crate::buddy::autonomous_workflows::{
    autonomous_workflow_meta, is_autonomous_workflow_id, AutonomousWorkflowMeta,
    ARCHITECTURE_DRIFT_WORKFLOW_ID, BEHAVIOR_LEARNER_WORKFLOW_ID, DEPENDENCY_RADAR_WORKFLOW_ID,
    DOCS_GARDENER_WORKFLOW_ID, ERROR_DETECTIVE_WORKFLOW_ID, KNOWLEDGE_CONFLICT_WORKFLOW_ID,
    MEMORY_GARDENER_WORKFLOW_ID, MODEL_COST_OPTIMIZER_WORKFLOW_ID, SECURITY_WHISPERER_WORKFLOW_ID,
    SETUP_COACH_WORKFLOW_ID, USER_HABIT_COACH_WORKFLOW_ID,
};
use crate::buddy::diagnostics::{DiagnosticContext, DiagnosticSeverity};
use crate::buddy::memory_lifecycle::{MemoryCandidate, MemoryCandidateStatus, MemorySource};
use crate::buddy::scheduler::{BuddyJob, BuddyJobContext, BuddyJobResult};
use crate::buddy::settings::load_settings;
use crate::buddy::types::{BuddyActivity, BuddyFact, BuddyFactKind, BuddyRuntimeEvent, BuddyThreadMeta};
use crate::buddy::workflows::{WorkflowFailureCategory, WorkflowFailureReport};
use crate::call_validation::{ChatMessage, ChatMeta};
use crate::app_state::AppState;
use crate::stats::event::LlmCallEvent;

pub const AUTONOMOUS_PROMPT_CAP_CHARS: usize = 8_000;
pub const AUTONOMOUS_EVIDENCE_CAP_CHARS: usize = 24_000;

const MAX_DIAGNOSTIC_EVIDENCE: usize = 20;
const MAX_SECURITY_FINDINGS: usize = 20;
const MAX_PATH_EVIDENCE: usize = 40;
const MAX_MANIFEST_WALK_FILES: usize = 5_000;
const MAX_UNTRACKED_CONTENT_BYTES: u64 = 64 * 1024;
const MAX_BEHAVIOR_TRAJECTORY_BYTES: u64 = 1_024 * 1_024;
const MAX_BEHAVIOR_TRAJECTORY_META_BYTES: u64 = 32 * 1024;
const MAX_BEHAVIOR_TRAJECTORY_SCAN_FILES: usize = 5_000;
const MAX_BEHAVIOR_TRAJECTORY_SCAN_ENTRIES: usize = 5_000;
const MAX_BEHAVIOR_TASK_DIR_SCAN_ENTRIES: usize = 1_000;
const MODEL_COST_RECENT_EVENT_LIMIT: usize = 500;
const AUTONOMOUS_RUN_TIME_LIMIT: std::time::Duration = std::time::Duration::from_secs(20 * 60);
const AUTONOMOUS_RUN_STOP_GRACE: std::time::Duration = std::time::Duration::from_secs(60);
const MEMORY_KEY_SAVE_INSTRUCTION: &str = concat!(
    "When saving findings with buddy_memory_create, ",
    "set source_id exactly to this key."
);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutonomousBuddyChatSpec {
    pub workflow_id: String,
    pub title: String,
    pub prompt: String,
    pub evidence: String,
    pub project_root: String,
    pub signal_hash: String,
    pub icon: String,
    pub badge: String,
    pub priority: String,
    /// The engine's own typed observation of the source that produced `evidence`, when the
    /// workflow has one. Its scope, fingerprint, and evidence refs are what the durable outcome
    /// records; the model's prose never replaces them.
    pub(crate) source_check: Option<crate::buddy::workflow_deliverables::SourceCheck>,
    pub(crate) memory_operation_evidence: Vec<refact_buddy_core::operator_types::EvidenceRef>,
    memory_operation_remaining: usize,
    memory_operation_invalid: usize,
    pub(crate) candidate_binding:
        Option<crate::buddy::workflow_deliverables::NativeCandidateBinding>,
}

impl AutonomousBuddyChatSpec {
    pub fn new(
        workflow_id: impl Into<String>,
        title: impl Into<String>,
        prompt: impl Into<String>,
        evidence: impl Into<String>,
    ) -> Self {
        let workflow_id = workflow_id.into();
        let title = title.into();
        let prompt = prompt.into();
        let evidence = evidence.into();
        let signal_hash = default_signal_hash(&workflow_id, &title, &prompt, &evidence);
        Self {
            workflow_id,
            title,
            prompt,
            evidence,
            project_root: String::new(),
            signal_hash,
            icon: String::new(),
            badge: String::new(),
            priority: "normal".to_string(),
            source_check: None,
            memory_operation_evidence: Vec::new(),
            memory_operation_remaining: 0,
            memory_operation_invalid: 0,
            candidate_binding: None,
        }
    }

    /// Attach an engine-minted candidate binding. Only `supervision::assess_candidate` calls
    /// this after re-validating the user's explicit engineering grant.
    pub(crate) fn with_candidate_binding(
        mut self,
        bound: crate::buddy::workflow_deliverables::NativeCandidateBinding,
    ) -> Self {
        self.signal_hash = signal_hash([
            self.workflow_id.as_str(),
            bound.run_id.as_str(),
            bound.candidate_version.as_str(),
        ]);
        self.candidate_binding = Some(bound);
        self
    }

    /// Attach the typed source observation behind this spec. The signal hash becomes the
    /// observation's input fingerprint so identical observed inputs dedupe as one signal.
    pub(crate) fn with_source_check(
        mut self,
        check: crate::buddy::workflow_deliverables::SourceCheck,
    ) -> Self {
        self.signal_hash =
            signal_hash([self.workflow_id.as_str(), check.input_fingerprint.as_str()]);
        self.source_check = Some(check);
        self
    }

    pub fn with_project_root(mut self, project_root: impl Into<String>) -> Self {
        self.project_root = project_root.into();
        self
    }

    /// Override the auto-derived signal hash with a stable one (used for diagnostic clusters
    /// so volatile timestamp/count churn does not re-trigger the same investigation).
    pub fn with_signal_hash(mut self, signal_hash: impl Into<String>) -> Self {
        self.signal_hash = signal_hash.into();
        self
    }

    pub fn diagnostic_memory_key(&self) -> Option<String> {
        if self.workflow_id == ERROR_DETECTIVE_WORKFLOW_ID && self.signal_hash.len() >= 16 {
            Some(format!("diag:signal:{}", &self.signal_hash[..16]))
        } else {
            None
        }
    }

    pub fn with_display(
        mut self,
        icon: impl Into<String>,
        badge: impl Into<String>,
        priority: impl Into<String>,
    ) -> Self {
        self.icon = icon.into();
        self.badge = badge.into();
        self.priority = priority.into();
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutonomousLastResult {
    pub signal_hash: String,
    pub chat_id: String,
    pub completed_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_category: Option<WorkflowFailureCategory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consecutive_failures: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preflight_fingerprint: Option<String>,
}

impl AutonomousLastResult {
    pub fn new(signal_hash: impl Into<String>, chat_id: impl Into<String>) -> Self {
        Self {
            signal_hash: signal_hash.into(),
            chat_id: chat_id.into(),
            completed_at: Utc::now().to_rfc3339(),
            status: None,
            failure_category: None,
            consecutive_failures: None,
            preflight_fingerprint: None,
        }
    }
}

pub fn signal_hash<I, S>(parts: I) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut hasher = Sha256::new();
    for part in parts {
        let text = part.as_ref();
        hasher.update(text.len().to_string().as_bytes());
        hasher.update(b"\0");
        hasher.update(text.as_bytes());
        hasher.update(b"\0");
    }
    hex::encode(hasher.finalize())
}

fn memory_key_instruction(memory_key: &str) -> String {
    format!(
        "Memory idempotency key: {}\n{}",
        memory_key, MEMORY_KEY_SAVE_INSTRUCTION
    )
}

fn default_signal_hash(workflow_id: &str, title: &str, prompt: &str, evidence: &str) -> String {
    let prompt = redact_and_cap_prompt(prompt);
    let evidence = redact_and_cap_evidence(evidence);
    signal_hash([workflow_id, title, prompt.as_str(), evidence.as_str()])
}

pub fn parse_last_autonomous_result(raw: Option<&str>) -> Option<AutonomousLastResult> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    let parsed = serde_json::from_str::<AutonomousLastResult>(raw).ok()?;
    if parsed.signal_hash.is_empty() || parsed.chat_id.is_empty() || parsed.completed_at.is_empty()
    {
        return None;
    }
    Some(parsed)
}

pub fn serialize_last_autonomous_result(result: &AutonomousLastResult) -> String {
    serde_json::json!({
        "signal_hash": result.signal_hash,
        "chat_id": result.chat_id,
        "completed_at": result.completed_at,
        "status": result.status,
        "failure_category": result.failure_category,
        "consecutive_failures": result.consecutive_failures,
        "preflight_fingerprint": result.preflight_fingerprint,
    })
    .to_string()
}

fn autonomous_failure_backoff_secs(cooldown_seconds: u64, consecutive_failures: u32) -> u64 {
    let exponent = consecutive_failures.saturating_sub(1).min(6);
    let multiplier = 1u64.checked_shl(exponent).unwrap_or(64).max(1);
    cooldown_seconds
        .saturating_mul(multiplier)
        .min(24 * 60 * 60)
}

fn failure_backoff_active(last: &AutonomousLastResult, cooldown_seconds: u64) -> bool {
    if last.status.as_deref() != Some("failed") {
        return false;
    }
    let consecutive = last.consecutive_failures.unwrap_or(1).max(1);
    let backoff = autonomous_failure_backoff_secs(cooldown_seconds, consecutive);
    chrono::DateTime::parse_from_rfc3339(&last.completed_at)
        .map(|t| {
            Utc::now()
                .signed_duration_since(t.with_timezone(&Utc))
                .num_seconds()
                .max(0) as u64
                <= backoff
        })
        .unwrap_or(false)
}

pub fn same_signal(ctx: &BuddyJobContext, hash: &str) -> bool {
    parse_last_autonomous_result(ctx.job_state.last_result.as_deref())
        .map(|last| {
            last.signal_hash == hash
                && !matches!(last.status.as_deref(), Some("failed" | "blocked"))
        })
        .unwrap_or(false)
}

pub(super) fn same_signal_or_failed_backoff(
    ctx: &BuddyJobContext,
    hash: &str,
    cooldown_seconds: u64,
) -> bool {
    parse_last_autonomous_result(ctx.job_state.last_result.as_deref())
        .map(|last| {
            if matches!(last.status.as_deref(), Some("blocked" | "superseded")) {
                return false;
            }
            if last.status.as_deref() == Some("failed") {
                return failure_backoff_active(&last, cooldown_seconds);
            }
            last.signal_hash == hash
        })
        .unwrap_or(false)
}

pub(super) async fn autonomous_should_run(
    gcx: &AppState,
    ctx: &BuddyJobContext,
    workflow_id: &str,
    hash: &str,
    cooldown_seconds: u64,
) -> bool {
    if same_signal_or_failed_backoff(ctx, hash, cooldown_seconds) {
        return false;
    }
    if let Some(last) = parse_last_autonomous_result(ctx.job_state.last_result.as_deref()) {
        if last.status.as_deref() == Some("blocked") && last.signal_hash == hash {
            return last.preflight_fingerprint.as_deref()
                != Some(
                    autonomous_preflight_fingerprint(gcx, workflow_id)
                        .await
                        .as_str(),
                );
        }
    }
    true
}

fn preserve_last_result(ctx: &BuddyJobContext) -> BuddyJobResult {
    BuddyJobResult {
        last_result: ctx.job_state.last_result.clone(),
        ..Default::default()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AutonomousEvidence {
    prompt: String,
    evidence: String,
}

pub struct BuddyMemoryGardenerJob;
pub struct BuddyKnowledgeConflictResolverJob;
pub struct BuddyBehaviorLearnerJob;
pub struct BuddyUserHabitCoachJob;
pub struct BuddyModelCostOptimizerJob;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MemoryRouting {
    MemoryGardener,
    KnowledgeConflictResolver,
}

const MEMORY_COOLDOWN_SECS: u64 = 6 * 60 * 60;
const BEHAVIOR_COOLDOWN_SECS: u64 = 4 * 60 * 60;
const AUTONOMOUS_SUCCESS_XP: u64 = 0;
const MAX_FACT_EVIDENCE_ITEMS: usize = 12;
const MAX_TRAJECTORY_SNIPPETS: usize = 12;
const MAX_BEHAVIOR_PREFERENCE_WRITES: usize = 2;

fn fact_kind_name(kind: BuddyFactKind) -> &'static str {
    match kind {
        BuddyFactKind::TaskStuck => "task_stuck",
        BuddyFactKind::TaskAbandoned => "task_abandoned",
        BuddyFactKind::TaskClusterDuplicate => "task_cluster_duplicate",
        BuddyFactKind::TrajectoryClutter => "trajectory_clutter",
        BuddyFactKind::ChatRetryStreak => "chat_retry_streak",
        BuddyFactKind::MemoryOrphan => "memory_orphan",
        BuddyFactKind::MemoryStaleConflict => "memory_stale_conflict",
        BuddyFactKind::MemoryRecurringLesson => "memory_recurring_lesson",
        BuddyFactKind::ModePromptOverlap => "mode_prompt_overlap",
        BuddyFactKind::SkillTriggerWeak => "skill_trigger_weak",
        BuddyFactKind::AgentsMdGapDetected => "agents_md_gap_detected",
        BuddyFactKind::DefaultModelMissing => "default_model_missing",
        BuddyFactKind::BrokenModelReference => "broken_model_reference",
        BuddyFactKind::ProviderRateLimited => "provider_rate_limited",
        BuddyFactKind::McpAuthExpired => "mcp_auth_expired",
        BuddyFactKind::IntegrationFailing => "integration_failing",
        BuddyFactKind::DiagnosticCluster => "diagnostic_cluster",
        BuddyFactKind::FrontendErrorBurst => "frontend_error_burst",
        BuddyFactKind::GitDiffWidening => "git_diff_widening",
        BuddyFactKind::UncommittedPressure => "uncommitted_pressure",
        BuddyFactKind::WorktreeHygiene => "worktree_hygiene",
    }
}

fn push_payload_string(lines: &mut Vec<String>, label: &str, value: &serde_json::Value) {
    if let Some(text) = value.as_str() {
        let text = redact_and_cap_text(text, 240);
        if !text.is_empty() {
            lines.push(format!("{}: {}", label, text));
        }
    }
}

fn payload_string_array(value: &serde_json::Value, key: &str, max: usize) -> Vec<String> {
    let mut items: Vec<String> = value
        .get(key)
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str())
                .map(|item| redact_and_cap_text(item, 120))
                .filter(|item| !item.is_empty())
                .collect()
        })
        .unwrap_or_default();
    items.sort();
    items.dedup();
    items.truncate(max);
    items
}

fn memory_fact_to_evidence_line(fact: &BuddyFact) -> String {
    let mut parts = vec![format!(
        "{} key={} source={} confidence={:.2}",
        fact_kind_name(fact.kind),
        redact_and_cap_text(&fact.key, 180),
        fact.source,
        fact.confidence
    )];
    if let Some(count) = fact.payload.get("count").and_then(|v| v.as_u64()) {
        parts.push(format!("count={}", count));
    }
    let memory_ids = payload_string_array(&fact.payload, "memory_ids", 8);
    if !memory_ids.is_empty() {
        parts.push(format!("memory_ids={}", memory_ids.join(", ")));
    }
    let doc_ids = payload_string_array(&fact.payload, "doc_ids", 8);
    if !doc_ids.is_empty() {
        parts.push(format!("doc_ids={}", doc_ids.join(", ")));
    }
    let tags = payload_string_array(&fact.payload, "tags", 8);
    if !tags.is_empty() {
        parts.push(format!("tags={}", tags.join(", ")));
    }
    if let Some(title) = fact.payload.get("title").and_then(|v| v.as_str()) {
        parts.push(format!("title={}", redact_and_cap_text(title, 160)));
    }
    if let Some(summary) = fact
        .payload
        .get("conflict_summary")
        .or_else(|| fact.payload.get("summary"))
        .and_then(|v| v.as_str())
    {
        parts.push(format!("summary={}", redact_and_cap_text(summary, 240)));
    }
    if let Some(tag_hash) = fact.payload.get("tag_hash").and_then(|v| v.as_str()) {
        parts.push(format!("tag_hash={}", redact_and_cap_text(tag_hash, 120)));
    }
    parts.join("; ")
}

fn stable_facts<'a>(facts: impl Iterator<Item = &'a BuddyFact>) -> Vec<&'a BuddyFact> {
    let mut facts = facts.collect::<Vec<_>>();
    facts.sort_by(|a, b| {
        fact_kind_name(a.kind)
            .cmp(fact_kind_name(b.kind))
            .then_with(|| a.key.cmp(&b.key))
            .then_with(|| a.source.cmp(b.source))
            .then_with(|| a.seen_at.cmp(&b.seen_at))
    });
    facts
}

fn memory_route_for_fact_kind(kind: BuddyFactKind) -> Option<MemoryRouting> {
    match kind {
        BuddyFactKind::MemoryOrphan | BuddyFactKind::MemoryRecurringLesson => {
            Some(MemoryRouting::MemoryGardener)
        }
        BuddyFactKind::MemoryStaleConflict => Some(MemoryRouting::KnowledgeConflictResolver),
        _ => None,
    }
}

fn memory_gardener_evidence(ctx: &BuddyJobContext) -> Option<AutonomousEvidence> {
    let mut lines = Vec::new();
    if ctx.pulse.memory.total > 0 || ctx.pulse.memory.orphan > 0 {
        lines.push(format!(
            "memory_pulse total={} orphan={}",
            ctx.pulse.memory.total, ctx.pulse.memory.orphan
        ));
    }
    for fact in stable_facts(ctx.facts.iter().filter(|fact| {
        matches!(
            memory_route_for_fact_kind(fact.kind),
            Some(MemoryRouting::MemoryGardener)
        )
    }))
    .into_iter()
    .take(MAX_FACT_EVIDENCE_ITEMS)
    {
        lines.push(memory_fact_to_evidence_line(fact));
    }
    if ctx.pulse.memory.orphan == 0
        && !lines
            .iter()
            .any(|line| line.contains("memory_orphan") || line.contains("memory_recurring_lesson"))
    {
        return None;
    }
    Some(AutonomousEvidence {
        prompt: "Review memory garden signals and recommend safe cleanup, consolidation, or follow-up. Use only the metadata in evidence; do not assume full memory contents.".to_string(),
        evidence: lines.join("\n"),
    })
}

fn stale_conflict_fact_actionable(fact: &BuddyFact) -> bool {
    if fact.kind != BuddyFactKind::MemoryStaleConflict {
        return false;
    }
    !payload_string_array(&fact.payload, "doc_ids", 1).is_empty()
        || !payload_string_array(&fact.payload, "memory_ids", 1).is_empty()
        || fact
            .payload
            .get("conflict_summary")
            .or_else(|| fact.payload.get("summary"))
            .and_then(|v| v.as_str())
            .map(|text| !text.trim().is_empty())
            .unwrap_or(false)
}

fn knowledge_conflict_evidence(ctx: &BuddyJobContext) -> Option<AutonomousEvidence> {
    let facts = stable_facts(ctx.facts.iter().filter(|fact| {
        matches!(
            memory_route_for_fact_kind(fact.kind),
            Some(MemoryRouting::KnowledgeConflictResolver)
        ) && stale_conflict_fact_actionable(fact)
    }))
    .into_iter()
    .take(MAX_FACT_EVIDENCE_ITEMS)
    .collect::<Vec<_>>();
    if facts.is_empty() {
        return None;
    }

    let mut lines = Vec::new();
    if ctx.pulse.memory.stale_conflicts > 0 {
        lines.push(format!(
            "memory_pulse stale_conflicts={}",
            ctx.pulse.memory.stale_conflicts
        ));
    }
    for fact in facts {
        lines.push(memory_fact_to_evidence_line(fact));
    }
    Some(AutonomousEvidence {
        prompt: "Review stale/conflicting knowledge signals and propose a safe resolution plan. Use only doc ids and conflict summaries from evidence; never infer full document bodies.".to_string(),
        evidence: lines.join("\n"),
    })
}

fn build_spec(workflow_id: &str, evidence: AutonomousEvidence) -> AutonomousBuddyChatSpec {
    let meta = autonomous_workflow_meta(workflow_id);
    AutonomousBuddyChatSpec::new(
        workflow_id,
        meta.map(|meta| meta.title)
            .unwrap_or("Companion Autonomous Report"),
        evidence.prompt,
        evidence.evidence,
    )
    .with_display(
        meta.map(|meta| meta.icon).unwrap_or("🤖"),
        meta.map(|meta| meta.badge).unwrap_or("Companion"),
        meta.map(|meta| meta.priority).unwrap_or("normal"),
    )
}

struct WorkflowRunStop {
    abort: std::sync::Arc<std::sync::atomic::AtomicBool>,
    cancel: tokio_util::sync::CancellationToken,
}

fn bind_workflow_subchat(
    config: &mut crate::subchat::SubchatConfig,
    spec: &AutonomousBuddyChatSpec,
) -> WorkflowRunStop {
    config.autonomous_no_confirm = true;
    config.final_step_force_answer = true;
    config.mode = "buddy".to_string();
    config.buddy_meta = Some(BuddyThreadMeta {
        is_buddy_chat: true,
        buddy_chat_kind: "system".to_string(),
        workflow_id: Some(spec.workflow_id.clone()),
        source_chat_id: None,
        source_project: (!spec.project_root.is_empty()).then(|| spec.project_root.clone()),
        source_created_at: None,
    });
    let stop = WorkflowRunStop {
        abort: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        cancel: tokio_util::sync::CancellationToken::new(),
    };
    config.abort_flag = Some(stop.abort.clone());
    config.abort_token = Some(stop.cancel.clone());
    config.soft_abort = true;
    stop
}

async fn within_run_time_limit<T>(
    run: impl std::future::Future<Output = Result<T, String>>,
    limit: std::time::Duration,
    stop: &WorkflowRunStop,
) -> (Result<T, String>, bool) {
    tokio::pin!(run);
    tokio::select! {
        result = &mut run => (result, false),
        _ = tokio::time::sleep(limit) => {
            stop.abort.store(true, std::sync::atomic::Ordering::SeqCst);
            stop.cancel.cancel();
            let result = tokio::time::timeout(AUTONOMOUS_RUN_STOP_GRACE, run)
                .await
                .unwrap_or_else(|_| Err("autonomous buddy run did not stop after its time limit".into()));
            (result, true)
        }
    }
}

fn autonomous_activity(
    spec: &AutonomousBuddyChatSpec,
    chat_id: &str,
    identity_name: &str,
) -> BuddyActivity {
    BuddyActivity {
        icon: spec.icon.clone(),
        title: format!("{} report saved", spec.title),
        description: format!(
            "{} saved an autonomous {} report in chat {}.",
            identity_name, spec.badge, chat_id
        ),
        timestamp: Utc::now().to_rfc3339(),
        activity_type: spec.workflow_id.clone(),
        chat_id: Some(chat_id.to_string()),
        failure_category: None,
        failure_summary: None,
    }
}

async fn autonomous_runtime_event(
    gcx: AppState,
    spec: &AutonomousBuddyChatSpec,
    chat_id: &str,
    identity_name: &str,
) -> BuddyRuntimeEvent {
    let fallback_title = format!("{} report ready", spec.title);
    let fallback_description = format!(
        "{}'s {} assessment is ready in Buddy Desk; the saved chat is supporting evidence.",
        identity_name, spec.title
    );
    let (title, description) = match crate::buddy::actor::buddy_snapshot(gcx.clone()).await {
        Some(snapshot) => {
            render_buddy_runtime_event(
                gcx,
                snapshot.state.personality,
                snapshot.state.identity.name,
                snapshot.pulse,
                Some(spec.workflow_id.clone()),
                fallback_description.clone(),
                "completed",
                fallback_title,
                Some(fallback_description.clone()),
            )
            .await
        }
        None => (fallback_title, Some(fallback_description.clone())),
    };
    let mut event = make_runtime_event(
        &spec.workflow_id,
        &title,
        "buddy",
        &format!("{}:{}", spec.workflow_id, spec.signal_hash),
        "completed",
        Some(&spec.priority),
    );
    let description = description.or(Some(fallback_description));
    event.description = description.clone();
    event.ttl_ms = Some(30_000);
    if spec.workflow_id != refact_buddy_core::autonomous_workflows::BUDDY_DAILY_DIGEST_WORKFLOW_ID {
        event.speech_text = Some(description.as_deref().unwrap_or(title.as_str()).to_string());
    }
    event.scene = Some("insight".to_string());
    event.duration_hint = Some(12);
    event.chat_id = Some(chat_id.to_string());
    event.failure_category = None;
    event.failure_summary = None;
    event
}

fn apply_autonomous_runtime_chat_notification(event: &mut BuddyRuntimeEvent, description: String) {
    event.description = Some(description.clone());
    event.ttl_ms = Some(30_000);
    event.speech_text = Some(description);
    event.scene = Some("insight".to_string());
    event.duration_hint = Some(12);
}

fn last_assistant_text(messages: &[ChatMessage]) -> String {
    messages
        .iter()
        .rev()
        .find(|message| {
            matches!(
                message.role.as_str(),
                "assistant" | "user" | "tool" | "diff"
            )
        })
        .filter(|message| {
            message.role == "assistant" && message.tool_calls.as_ref().is_none_or(Vec::is_empty)
        })
        .map(|message| message.content.content_text_only())
        .unwrap_or_default()
}

fn final_reply_truncated(messages: &[ChatMessage]) -> bool {
    messages
        .iter()
        .rev()
        .find(|message| {
            matches!(
                message.role.as_str(),
                "assistant" | "user" | "tool" | "diff"
            )
        })
        .is_some_and(|message| {
            message.role == "assistant"
                && message
                    .finish_reason
                    .as_deref()
                    .and_then(crate::chat::normalize_stop_reason)
                    == Some(crate::chat::NormalizedStopReason::ProviderLengthStop)
        })
}

fn autonomous_subchat_successful(messages: &[ChatMessage]) -> bool {
    !last_assistant_text(messages).trim().is_empty() && !final_reply_truncated(messages)
}

fn runner_superseded(error: &str) -> bool {
    matches!(
        error,
        "Runner no longer owns the current session"
            | "Runner no longer owns the current session; retain its history and checkout"
    )
}

fn autonomous_failure_result(
    ctx: &BuddyJobContext,
    spec: &AutonomousBuddyChatSpec,
    error: String,
) -> BuddyJobResult {
    let superseded = runner_superseded(&error);
    let category = if superseded {
        WorkflowFailureCategory::Cancelled
    } else {
        WorkflowFailureCategory::classify(&error)
    };
    let detail = redact_and_cap_text(&error, 1_000);
    let summary = super::super::workflows::workflow_failure_summary(&category, &error);
    let previous = parse_last_autonomous_result(ctx.job_state.last_result.as_deref());
    let consecutive_failures = previous
        .as_ref()
        .filter(|last| {
            last.status.as_deref() == Some("failed")
                && last.failure_category.as_ref() == Some(&category)
        })
        .and_then(|last| last.consecutive_failures)
        .unwrap_or(0)
        .saturating_add(1);
    let last = AutonomousLastResult {
        signal_hash: spec.signal_hash.clone(),
        chat_id: format!(
            "failed:{}:{}",
            spec.workflow_id,
            fact_kind_name(BuddyFactKind::BrokenModelReference)
        ),
        completed_at: Utc::now().to_rfc3339(),
        status: Some(
            if superseded {
                "superseded"
            } else if error.starts_with("Assessment could not be saved to Buddy Desk:") {
                "deferred"
            } else {
                "failed"
            }
            .to_string(),
        ),
        failure_category: Some(category.clone()),
        consecutive_failures: Some(consecutive_failures),
        preflight_fingerprint: None,
    };
    BuddyJobResult {
        workflow_failure: Some(WorkflowFailureReport {
            workflow_id: spec.workflow_id.clone(),
            category,
            summary,
            detail,
            chat_id: None,
        }),
        last_result: Some(serialize_last_autonomous_result(&last)),
        ..Default::default()
    }
}

pub(crate) async fn execute_autonomous_spec(
    gcx: AppState,
    ctx: &BuddyJobContext,
    spec: AutonomousBuddyChatSpec,
    cooldown_seconds: u64,
) -> BuddyJobResult {
    use futures::FutureExt;
    execute_autonomous_spec_body(gcx, ctx, spec, cooldown_seconds)
        .boxed()
        .await
}

async fn execute_autonomous_spec_body(
    gcx: AppState,
    ctx: &BuddyJobContext,
    mut spec: AutonomousBuddyChatSpec,
    cooldown_seconds: u64,
) -> BuddyJobResult {
    if spec.project_root.trim().is_empty() {
        spec.project_root = ctx.project_root.to_string_lossy().into_owned();
    }
    if same_signal_or_failed_backoff(ctx, &spec.signal_hash, cooldown_seconds) {
        return preserve_last_result(ctx);
    }
    if let Err(error) = autonomous_model_preflight(&gcx, &spec.workflow_id).await {
        let fingerprint = autonomous_preflight_fingerprint(&gcx, &spec.workflow_id).await;
        return preflight_blocked_result(ctx, &spec, fingerprint, error);
    }
    if crate::buddy::actor::buddy_llm_budget_exhausted(&gcx).await {
        tracing::info!(
            "buddy: autonomous job {} skipped, daily LLM token budget exhausted",
            spec.workflow_id
        );
        return preserve_last_result(ctx);
    }
    let chat_id = match run_autonomous_buddy_chat(gcx.clone(), spec.clone()).await {
        Ok(chat_id) => chat_id,
        Err(err) => {
            tracing::warn!("autonomous buddy job {} failed: {}", spec.workflow_id, err);
            return autonomous_failure_result(ctx, &spec, err);
        }
    };
    autonomous_success_result(gcx, ctx, spec, chat_id).await
}

async fn autonomous_success_result(
    gcx: AppState,
    ctx: &BuddyJobContext,
    spec: AutonomousBuddyChatSpec,
    chat_id: String,
) -> BuddyJobResult {
    let operator_storage = gcx
        .buddy
        .buddy
        .service()
        .lock()
        .await
        .as_ref()
        .is_some_and(|svc| svc.operator_features.storage);
    let last = AutonomousLastResult::new(spec.signal_hash.clone(), chat_id.clone());
    let activity = autonomous_activity(&spec, &chat_id, &ctx.identity_name);
    let runtime_event = autonomous_runtime_event(gcx, &spec, &chat_id, &ctx.identity_name).await;
    BuddyJobResult {
        activity: Some(activity),
        runtime_event: Some(runtime_event),
        last_result: Some(serialize_last_autonomous_result(&last)),
        xp: AUTONOMOUS_SUCCESS_XP,
        opportunities: if operator_storage {
            Vec::new()
        } else {
            job_finding_opportunities(&spec, &chat_id)
        },
        ..Default::default()
    }
}

pub(crate) fn job_finding_opportunities(
    spec: &AutonomousBuddyChatSpec,
    chat_id: &str,
) -> Vec<(crate::buddy::types::BuddyOpportunity, u64)> {
    if !refact_buddy_core::autonomous_workflows::workflow_proposes_findings(&spec.workflow_id) {
        return Vec::new();
    }
    let now = Utc::now();
    let hash_prefix: String = spec.signal_hash.chars().take(16).collect();
    let mut opp = crate::buddy::types::BuddyOpportunity {
        id: uuid::Uuid::new_v4().to_string(),
        kind: crate::buddy::types::BuddyOpportunityKind::JobFinding,
        summary: format!("{} finished — review findings", spec.title),
        priority: crate::buddy::types::BuddyPriority::Normal,
        confidence: 0.7,
        fact_keys: vec![],
        cooldown_key: format!("job_finding:{}:{}", spec.workflow_id, hash_prefix),
        cooldown_secs: 24 * 60 * 60,
        status: crate::buddy::types::OpportunityStatus::New,
        proposed_actions: vec![
            crate::buddy::types::BuddyAction::OpenBuddyConversation {
                chat_id: chat_id.to_string(),
            },
            crate::buddy::types::BuddyAction::Dismiss,
        ],
        humor: None,
        humor_allowed: false,
        related: crate::buddy::types::BuddyOpportunityLinks::default(),
        created_at: now,
        expires_at: now + chrono::Duration::hours(48),
        resolved_at: None,
    };
    opp.related.chat_ids = vec![chat_id.to_string()];
    vec![(opp, 24 * 60 * 60)]
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TrajectoryUserSnippet {
    trajectory_id: String,
    title: String,
    mode: String,
    updated_at: String,
    text: String,
}

#[derive(Debug, Clone, PartialEq)]
struct PreferenceCandidate {
    statement: String,
    evidence: String,
    confidence: f32,
}

fn first_sentence(text: &str) -> String {
    let trimmed = text.trim();
    let mut end = trimmed.len();
    for marker in ['.', '!', '?', '\n'] {
        if let Some(idx) = trimmed.find(marker) {
            end = end.min(idx + marker.len_utf8());
        }
    }
    crate::llm::safe_truncate(trimmed[..end].trim(), 240).to_string()
}

fn explicit_preference_confidence(text: &str) -> Option<f32> {
    let lower = text.to_lowercase();
    let strong = [
        "i prefer",
        "i'd prefer",
        "i would prefer",
        "always ",
        "never ",
        "please always",
    ];
    if strong.iter().any(|cue| lower.contains(cue)) {
        return Some(0.90);
    }
    let medium = [
        "please use",
        "please keep",
        "please avoid",
        "do not ",
        "don't ",
    ];
    if medium.iter().any(|cue| lower.contains(cue)) {
        return Some(0.86);
    }
    None
}

fn preference_like(text: &str) -> bool {
    explicit_preference_confidence(text).is_some()
}

fn behavior_candidate_status(confidence: f32) -> MemoryCandidateStatus {
    if confidence >= 0.95 {
        MemoryCandidateStatus::Approved
    } else {
        MemoryCandidateStatus::Proposed
    }
}

fn behavior_preference_candidates(snippets: &[TrajectoryUserSnippet]) -> Vec<PreferenceCandidate> {
    let mut seen = HashSet::new();
    let mut candidates = Vec::new();
    for snippet in snippets {
        let Some(confidence) = explicit_preference_confidence(&snippet.text) else {
            continue;
        };
        let statement = redact_and_cap_text(&first_sentence(&snippet.text), 240);
        if !crate::memories::preference_statement_is_safe(&statement, confidence) {
            continue;
        }
        let normalized = crate::memories::normalize_preference_text_for_dedupe(&statement);
        if !seen.insert(normalized) {
            continue;
        }
        let evidence = redact_and_cap_text(
            &format!(
                "User-authored snippet in {} ({})",
                snippet.trajectory_id, snippet.title
            ),
            240,
        );
        candidates.push(PreferenceCandidate {
            statement,
            evidence,
            confidence,
        });
    }
    candidates
}

async fn enqueue_behavior_preferences(gcx: AppState, candidates: &[PreferenceCandidate]) -> usize {
    let Some(project_root) = crate::files_correction::get_project_dirs(gcx.gcx.clone())
        .await
        .into_iter()
        .next()
    else {
        return 0;
    };
    let mut queued = 0;
    for candidate in candidates {
        if queued >= MAX_BEHAVIOR_PREFERENCE_WRITES {
            break;
        }
        let content = if candidate.evidence.trim().is_empty() {
            format!(
                "# {}\n\nConfidence: {:.2}",
                candidate.statement, candidate.confidence
            )
        } else {
            format!(
                "# {}\n\nEvidence: {}\n\nConfidence: {:.2}",
                candidate.statement, candidate.evidence, candidate.confidence
            )
        };
        let memory_candidate = MemoryCandidate {
            candidate_id: format!(
                "memcand_behavior_{}",
                signal_hash([candidate.statement.as_str(), candidate.evidence.as_str()])
            ),
            source: MemorySource::BehaviorLearner,
            title: candidate.statement.clone(),
            content,
            tags: vec![
                "preference".to_string(),
                "buddy".to_string(),
                "behavior_learner".to_string(),
            ],
            kind: "preference".to_string(),
            source_id: Some(format!(
                "behavior_learner:{}",
                crate::memories::normalize_preference_text_for_dedupe(&candidate.statement)
            )),
            confidence: candidate.confidence,
            status: behavior_candidate_status(candidate.confidence),
            ..Default::default()
        };
        let op = memory_candidate.into_create_memory_op(
            format!(
                "memop_behavior_{}",
                signal_hash([candidate.statement.as_str()])
            ),
            candidate.evidence.clone(),
            Utc::now().to_rfc3339(),
        );
        match crate::buddy::storage::enqueue_memory_op(&project_root, op).await {
            Ok(_) => queued += 1,
            Err(err) => tracing::warn!("buddy behavior learner preference enqueue failed: {}", err),
        }
    }
    queued
}

fn extract_text_from_trajectory_content(content: &serde_json::Value) -> Option<String> {
    if let Some(text) = content.as_str() {
        return Some(text.to_string());
    }
    if let Some(items) = content.as_array() {
        let parts = items
            .iter()
            .filter_map(|item| {
                if item.get("type").and_then(|v| v.as_str()) == Some("image_url")
                    || item
                        .get("m_type")
                        .and_then(|v| v.as_str())
                        .map(|kind| kind.starts_with("image/"))
                        .unwrap_or(false)
                {
                    return Some("[image]".to_string());
                }
                item.get("text")
                    .and_then(|v| v.as_str())
                    .or_else(|| item.get("m_content").and_then(|v| v.as_str()))
                    .map(ToString::to_string)
            })
            .collect::<Vec<_>>();
        if !parts.is_empty() {
            return Some(parts.join("\n\n"));
        }
    }
    None
}

async fn read_bounded_trajectory_json(path: &Path, max_bytes: u64) -> Option<serde_json::Value> {
    let metadata = tokio::fs::metadata(path).await.ok()?;
    if metadata.len() > max_bytes {
        return None;
    }
    let content = tokio::fs::read_to_string(path).await.ok()?;
    serde_json::from_str::<serde_json::Value>(&content).ok()
}

#[derive(Debug, Clone)]
struct BehaviorTrajectoryMeta {
    id: String,
    title: String,
    mode: String,
    updated_at: String,
    path: PathBuf,
}

#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd)]
struct BehaviorTrajectoryCandidate {
    modified_key: u64,
    path: PathBuf,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct BehaviorTrajectoryScanStats {
    visited_entries: usize,
    matching_files_considered: usize,
    raw_entries_examined: usize,
}

fn parse_json_string_at(content: &str, start: usize) -> Option<(String, usize)> {
    if content.as_bytes().get(start) != Some(&b'"') {
        return None;
    }
    let mut escaped = false;
    for (offset, ch) in content[start + 1..].char_indices() {
        let idx = start + 1 + offset;
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '"' {
            let raw = &content[start..=idx];
            let parsed = serde_json::from_str::<String>(raw).ok()?;
            return Some((parsed, idx + 1));
        }
    }
    None
}

fn skip_json_ws(content: &str, mut idx: usize) -> usize {
    let bytes = content.as_bytes();
    while bytes
        .get(idx)
        .map(|byte| byte.is_ascii_whitespace())
        .unwrap_or(false)
    {
        idx += 1;
    }
    idx
}

fn skip_json_value(content: &str, idx: usize) -> Option<usize> {
    let mut idx = skip_json_ws(content, idx);
    let bytes = content.as_bytes();
    match bytes.get(idx).copied()? {
        b'"' => parse_json_string_at(content, idx).map(|(_, next)| next),
        b'{' | b'[' => {
            let mut depth = 0usize;
            while idx < bytes.len() {
                match bytes[idx] {
                    b'"' => idx = parse_json_string_at(content, idx)?.1,
                    b'{' | b'[' => {
                        depth += 1;
                        idx += 1;
                    }
                    b'}' | b']' => {
                        depth = depth.checked_sub(1)?;
                        idx += 1;
                        if depth == 0 {
                            return Some(idx);
                        }
                    }
                    _ => idx += 1,
                }
            }
            None
        }
        _ => {
            while idx < bytes.len() && !matches!(bytes[idx], b',' | b'}') {
                idx += 1;
            }
            Some(idx)
        }
    }
}

fn top_level_json_strings(content: &str, fields: &[&str]) -> HashMap<String, String> {
    let bytes = content.as_bytes();
    let mut idx = skip_json_ws(content, 0);
    let mut values = HashMap::new();
    if bytes.get(idx) != Some(&b'{') {
        return values;
    }
    idx += 1;
    while idx < bytes.len() {
        idx = skip_json_ws(content, idx);
        match bytes.get(idx).copied() {
            Some(b'}') | None => break,
            Some(b',') => {
                idx += 1;
                continue;
            }
            Some(b'"') => {}
            _ => break,
        }
        let Some((key, next)) = parse_json_string_at(content, idx) else {
            break;
        };
        idx = skip_json_ws(content, next);
        if bytes.get(idx) != Some(&b':') {
            break;
        }
        idx = skip_json_ws(content, idx + 1);
        if fields.contains(&key.as_str()) && bytes.get(idx) == Some(&b'"') {
            let Some((value, next)) = parse_json_string_at(content, idx) else {
                break;
            };
            values.entry(key).or_insert(value);
            idx = next;
        } else {
            let Some(next) = skip_json_value(content, idx) else {
                break;
            };
            idx = next;
        }
    }
    values
}

fn top_level_json_string(content: &str, fields: &[&str]) -> Option<String> {
    let values = top_level_json_strings(content, fields);
    fields.iter().find_map(|field| values.get(*field).cloned())
}

fn parse_behavior_trajectory_meta(content: &str, path: PathBuf) -> Option<BehaviorTrajectoryMeta> {
    let fields = top_level_json_strings(
        content,
        &[
            "id",
            "chat_id",
            "title",
            "mode",
            "updated_at",
            "last_message_at",
            "created_at",
            "link_type",
        ],
    );
    if fields
        .get("link_type")
        .is_some_and(|link_type| link_type.starts_with("internal:"))
    {
        return None;
    }
    let id = ["id", "chat_id"]
        .iter()
        .find_map(|field| fields.get(*field).cloned())?;
    let updated_at = ["updated_at", "last_message_at", "created_at"]
        .iter()
        .find_map(|field| fields.get(*field).cloned())?;
    Some(BehaviorTrajectoryMeta {
        id,
        title: fields.get("title").cloned().unwrap_or_default(),
        mode: fields.get("mode").cloned().unwrap_or_default(),
        updated_at,
        path,
    })
}

fn behavior_trajectory_is_internal(path: &Path) -> bool {
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let file_len = file.metadata().map(|metadata| metadata.len()).unwrap_or(0);
    let mut prefix = String::new();
    if (&mut file)
        .take(MAX_BEHAVIOR_TRAJECTORY_META_BYTES)
        .read_to_string(&mut prefix)
        .is_err()
    {
        return false;
    }
    let tail_start = file_len.saturating_sub(MAX_BEHAVIOR_TRAJECTORY_META_BYTES);
    if file.seek(SeekFrom::Start(tail_start)).is_err() {
        return false;
    }
    let mut tail = String::new();
    if file.read_to_string(&mut tail).is_err() {
        return false;
    }
    [prefix.as_str(), tail.as_str()]
        .iter()
        .find_map(|content| top_level_json_string(content, &["link_type"]))
        .is_some_and(|link_type| link_type.starts_with("internal:"))
}

fn system_time_key(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn push_behavior_trajectory_candidate(
    heap: &mut BinaryHeap<Reverse<BehaviorTrajectoryCandidate>>,
    candidate: BehaviorTrajectoryCandidate,
    max_files: usize,
) {
    if max_files == 0 {
        return;
    }
    if heap.len() < max_files {
        heap.push(Reverse(candidate));
        return;
    }
    let should_replace = heap
        .peek()
        .map(|oldest| candidate > oldest.0)
        .unwrap_or(false);
    if should_replace {
        heap.pop();
        heap.push(Reverse(candidate));
    }
}

fn collect_behavior_trajectory_candidates_from_dir(
    dir: &Path,
    heap: &mut BinaryHeap<Reverse<BehaviorTrajectoryCandidate>>,
    max_files: usize,
    max_visited_entries: usize,
    stats: &mut BehaviorTrajectoryScanStats,
) {
    let max_raw_entries = max_visited_entries.saturating_mul(4);
    if max_visited_entries == 0 || stats.raw_entries_examined >= max_raw_entries {
        return;
    }
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        if stats.visited_entries >= max_visited_entries
            || stats.raw_entries_examined >= max_raw_entries
        {
            return;
        }
        let Ok(read_dir) = std::fs::read_dir(&dir) else {
            continue;
        };
        let remaining = max_raw_entries.saturating_sub(stats.raw_entries_examined);
        let mut entries = Vec::new();
        for entry in read_dir.take(remaining) {
            stats.raw_entries_examined += 1;
            let Ok(entry) = entry else {
                continue;
            };
            entries.push(entry);
        }
        entries.sort_by_key(|entry| entry.path());
        for entry in entries {
            let path = entry.path();
            let Ok(metadata) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata.file_type().is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                dirs.push(path);
                continue;
            }
            if !metadata.is_file() {
                continue;
            }
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            if metadata.len() > MAX_BEHAVIOR_TRAJECTORY_BYTES {
                continue;
            }
            // Filter before applying max_files so recent internal traces cannot crowd
            // older user-visible chats out of the behavior learner's candidate set.
            if behavior_trajectory_is_internal(&path) {
                continue;
            }
            if stats.visited_entries >= max_visited_entries {
                return;
            }
            stats.matching_files_considered += 1;
            stats.visited_entries += 1;
            let modified_key = metadata.modified().map(system_time_key).unwrap_or_default();
            push_behavior_trajectory_candidate(
                heap,
                BehaviorTrajectoryCandidate {
                    modified_key,
                    path,
                },
                max_files,
            );
        }
    }
}

fn collect_behavior_trajectory_candidates_from_dirs(
    dirs: &[PathBuf],
    max_files: usize,
) -> Vec<BehaviorTrajectoryCandidate> {
    collect_behavior_trajectory_candidates_from_dirs_with_stats(
        dirs,
        max_files,
        MAX_BEHAVIOR_TRAJECTORY_SCAN_ENTRIES,
    )
    .0
}

fn collect_behavior_trajectory_candidates_from_dirs_with_stats(
    dirs: &[PathBuf],
    max_files: usize,
    max_visited_entries: usize,
) -> (
    Vec<BehaviorTrajectoryCandidate>,
    BehaviorTrajectoryScanStats,
) {
    let mut heap = BinaryHeap::new();
    let mut stats = BehaviorTrajectoryScanStats::default();
    for dir in dirs {
        if stats.visited_entries >= max_visited_entries {
            break;
        }
        let Ok(metadata) = std::fs::symlink_metadata(dir) else {
            continue;
        };
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            continue;
        }
        collect_behavior_trajectory_candidates_from_dir(
            dir,
            &mut heap,
            max_files,
            max_visited_entries,
            &mut stats,
        );
    }
    let mut candidates = heap
        .into_iter()
        .map(|Reverse(candidate)| candidate)
        .collect::<Vec<_>>();
    candidates.sort_by(|a, b| {
        b.modified_key
            .cmp(&a.modified_key)
            .then_with(|| a.path.cmp(&b.path))
    });
    (candidates, stats)
}

fn parse_behavior_trajectory_meta_from_path(path: &Path) -> Option<BehaviorTrajectoryMeta> {
    let Ok(file) = std::fs::File::open(path) else {
        return None;
    };
    let mut content = String::new();
    let mut reader = std::io::Read::take(file, MAX_BEHAVIOR_TRAJECTORY_META_BYTES);
    if std::io::Read::read_to_string(&mut reader, &mut content).is_err() {
        return None;
    }
    parse_behavior_trajectory_meta(&content, path.to_path_buf()).or_else(|| {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|content| parse_behavior_trajectory_meta(&content, path.to_path_buf()))
    })
}

fn collect_behavior_trajectory_metas_from_candidates(
    candidates: Vec<BehaviorTrajectoryCandidate>,
    metas: &mut Vec<BehaviorTrajectoryMeta>,
    seen: &mut HashSet<String>,
) {
    for candidate in candidates {
        let Some(meta) = parse_behavior_trajectory_meta_from_path(&candidate.path) else {
            continue;
        };
        if seen.insert(meta.id.clone()) {
            metas.push(meta);
        }
    }
}

fn collect_behavior_task_trajectory_dirs(
    tasks_dirs: &[PathBuf],
    max_visited_entries: usize,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut visited_entries = 0usize;
    for tasks_dir in tasks_dirs {
        if visited_entries >= max_visited_entries {
            break;
        }
        let Ok(tasks_metadata) = std::fs::symlink_metadata(tasks_dir) else {
            continue;
        };
        if tasks_metadata.file_type().is_symlink() || !tasks_metadata.is_dir() {
            continue;
        }
        let Ok(read_dir) = std::fs::read_dir(tasks_dir) else {
            continue;
        };
        let remaining = max_visited_entries.saturating_sub(visited_entries);
        let mut task_entries = Vec::new();
        for task_entry in read_dir.take(remaining) {
            visited_entries += 1;
            let Ok(task_entry) = task_entry else {
                continue;
            };
            task_entries.push(task_entry);
        }
        task_entries.sort_by_key(|entry| entry.path());
        for task_entry in task_entries {
            let task_dir = task_entry.path();
            let Ok(task_metadata) = std::fs::symlink_metadata(&task_dir) else {
                continue;
            };
            if task_metadata.file_type().is_symlink() || !task_metadata.is_dir() {
                continue;
            }
            for role in ["planner", "agents"] {
                let role_dir = task_dir.join("trajectories").join(role);
                let Ok(role_metadata) = std::fs::symlink_metadata(&role_dir) else {
                    continue;
                };
                if !role_metadata.file_type().is_symlink() && role_metadata.is_dir() {
                    dirs.push(role_dir);
                }
            }
        }
    }
    dirs
}

async fn collect_behavior_trajectory_metas(gcx: AppState) -> Vec<BehaviorTrajectoryMeta> {
    let mut dirs = crate::chat::trajectories::get_all_trajectories_dirs(gcx.gcx.clone()).await;
    let tasks_dirs = crate::tasks::storage::get_all_tasks_dirs(gcx.gcx.clone()).await;
    tokio::task::spawn_blocking(move || {
        dirs.extend(collect_behavior_task_trajectory_dirs(
            &tasks_dirs,
            MAX_BEHAVIOR_TASK_DIR_SCAN_ENTRIES,
        ));
        let mut metas = Vec::new();
        let mut seen = HashSet::new();
        let candidates = collect_behavior_trajectory_candidates_from_dirs(
            &dirs,
            MAX_BEHAVIOR_TRAJECTORY_SCAN_FILES,
        );
        collect_behavior_trajectory_metas_from_candidates(candidates, &mut metas, &mut seen);
        metas.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        metas
    })
    .await
    .unwrap_or_else(|err| {
        tracing::warn!("buddy behavior trajectory scan task failed: {err}");
        Vec::new()
    })
}

async fn collect_recent_user_snippets(
    gcx: AppState,
    max_snippets: usize,
) -> Vec<TrajectoryUserSnippet> {
    let metas = collect_behavior_trajectory_metas(gcx).await;
    let mut snippets = Vec::new();
    for meta in metas.into_iter().take(30) {
        let Some(value) =
            read_bounded_trajectory_json(&meta.path, MAX_BEHAVIOR_TRAJECTORY_BYTES).await
        else {
            continue;
        };
        let Some(messages) = value.get("messages").and_then(|v| v.as_array()) else {
            continue;
        };
        for msg in messages.iter().rev() {
            if msg.get("role").and_then(|role| role.as_str()) != Some("user") {
                continue;
            }
            let Some(text) = msg
                .get("content")
                .and_then(extract_text_from_trajectory_content)
            else {
                continue;
            };
            let text = redact_and_cap_text(&text, 300);
            if text.trim().is_empty() {
                continue;
            }
            snippets.push(TrajectoryUserSnippet {
                trajectory_id: meta.id.clone(),
                title: redact_and_cap_text(&meta.title, 120),
                mode: meta.mode.clone(),
                updated_at: meta.updated_at.clone(),
                text,
            });
            if snippets.len() >= max_snippets {
                return snippets;
            }
        }
    }
    snippets
}

fn behavior_evidence_from_snippets(
    snippets: &[TrajectoryUserSnippet],
) -> Option<AutonomousEvidence> {
    let preference_like_count = snippets
        .iter()
        .filter(|snippet| preference_like(&snippet.text))
        .count();
    if snippets.len() < 4 && preference_like_count < 2 {
        return None;
    }
    let mut lines = vec![format!(
        "recent_user_snippets={} preference_like_snippets={}",
        snippets.len(),
        preference_like_count
    )];
    for snippet in snippets.iter().take(MAX_TRAJECTORY_SNIPPETS) {
        lines.push(format!(
            "trajectory={} title={} mode={} updated={} user_snippet={}",
            redact_and_cap_text(&snippet.trajectory_id, 80),
            snippet.title,
            redact_and_cap_text(&snippet.mode, 80),
            redact_and_cap_text(&snippet.updated_at, 80),
            snippet.text
        ));
    }
    Some(AutonomousEvidence {
        prompt: "Learn stable user behavior and preference signals from recent user-authored snippets only. Produce a concise report and identify only high-confidence preferences that are directly supported by the snippets.".to_string(),
        evidence: lines.join("\n"),
    })
}

async fn behavior_learner_evidence(
    gcx: AppState,
) -> Option<(AutonomousEvidence, Vec<PreferenceCandidate>)> {
    let snippets = collect_recent_user_snippets(gcx, MAX_TRAJECTORY_SNIPPETS).await;
    let evidence = behavior_evidence_from_snippets(&snippets)?;
    let candidates = behavior_preference_candidates(&snippets);
    Some((evidence, candidates))
}

fn habit_fact_relevant(kind: BuddyFactKind) -> bool {
    matches!(
        kind,
        BuddyFactKind::TaskStuck
            | BuddyFactKind::TaskAbandoned
            | BuddyFactKind::TrajectoryClutter
            | BuddyFactKind::ChatRetryStreak
            | BuddyFactKind::DiagnosticCluster
            | BuddyFactKind::FrontendErrorBurst
    )
}

fn habit_evidence(ctx: &BuddyJobContext) -> Option<AutonomousEvidence> {
    let mut lines = vec![format!(
        "task_pulse current_total={} recent_stuck_alerts_1h={} recent_abandoned_alerts_24h={} trajectory_total={} untitled={} oldest_age_days={} diagnostics_last_hour={} top_error_types={}",
        ctx.pulse.tasks.total,
        ctx.pulse.tasks.recent_stuck_alert_count_1h(),
        ctx.pulse.tasks.recent_abandoned_alert_count_24h(),
        ctx.pulse.trajectories.total,
        ctx.pulse.trajectories.untitled,
        ctx.pulse.trajectories.oldest_age_days,
        ctx.pulse.diagnostics.last_hour,
        ctx.pulse.diagnostics.top_error_types.join(", ")
    )];
    let mut task_statuses = ctx.pulse.tasks.by_status.iter().collect::<Vec<_>>();
    task_statuses.sort_by(|a, b| a.0.cmp(b.0));
    for (status, count) in task_statuses {
        lines.push(format!(
            "task_status {}={}",
            redact_and_cap_text(status, 80),
            count
        ));
    }
    for fact in stable_facts(
        ctx.facts
            .iter()
            .filter(|fact| habit_fact_relevant(fact.kind)),
    )
    .into_iter()
    .take(MAX_FACT_EVIDENCE_ITEMS)
    {
        let mut fact_lines = vec![format!(
            "fact kind={} key={} source={} confidence={:.2}",
            fact_kind_name(fact.kind),
            redact_and_cap_text(&fact.key, 160),
            fact.source,
            fact.confidence
        )];
        if let Some(count) = fact.payload.get("count").and_then(|v| v.as_u64()) {
            fact_lines.push(format!("count={}", count));
        }
        if let Some(summary) = fact.payload.get("summary") {
            push_payload_string(&mut fact_lines, "summary", summary);
        }
        if let Some(pattern) = fact.payload.get("pattern") {
            push_payload_string(&mut fact_lines, "pattern", pattern);
        }
        lines.push(fact_lines.join("; "));
    }
    let mut diag_counts: HashMap<String, usize> = HashMap::new();
    for diag in &ctx.recent_diagnostics {
        *diag_counts.entry(diag.error_type.clone()).or_default() += 1;
    }
    let mut diag_counts = diag_counts.into_iter().collect::<Vec<_>>();
    diag_counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    for (error_type, count) in diag_counts.into_iter().take(5) {
        lines.push(format!(
            "diagnostic_pattern type={} count={}",
            redact_and_cap_text(&error_type, 120),
            count
        ));
    }
    let repeated_diagnostics = ctx.recent_diagnostics.len() >= 5;
    let task_pattern = ctx.pulse.tasks.recent_stuck_alert_count_1h() > 0
        || ctx.pulse.tasks.recent_abandoned_alert_count_24h() > 0;
    let trajectory_pattern =
        ctx.pulse.trajectories.untitled >= 5 || ctx.pulse.trajectories.oldest_age_days >= 30;
    let fact_pattern = ctx.facts.iter().any(|fact| habit_fact_relevant(fact.kind));
    if !(repeated_diagnostics || task_pattern || trajectory_pattern || fact_pattern) {
        return None;
    }
    Some(AutonomousEvidence {
        prompt: "Look for repeated workflow habits or friction patterns from metadata only. Coach the user with practical next-step suggestions without citing raw tool outputs or private content.".to_string(),
        evidence: lines.join("\n"),
    })
}

fn bucket_rate(part: usize, total: usize) -> String {
    if total == 0 {
        return "0%".to_string();
    }
    let rate = part as f64 * 100.0 / total as f64;
    if rate == 0.0 {
        "0%".to_string()
    } else if rate < 10.0 {
        "under_10%".to_string()
    } else if rate < 25.0 {
        "10-24%".to_string()
    } else if rate < 50.0 {
        "25-49%".to_string()
    } else if rate < 75.0 {
        "50-74%".to_string()
    } else {
        "75%+".to_string()
    }
}

fn bucket_count(value: usize) -> String {
    match value {
        0 => "0".to_string(),
        1..=4 => "1-4".to_string(),
        5..=9 => "5-9".to_string(),
        10..=24 => "10-24".to_string(),
        25..=49 => "25-49".to_string(),
        50..=99 => "50-99".to_string(),
        100..=249 => "100-249".to_string(),
        250..=499 => "250-499".to_string(),
        _ => "500+".to_string(),
    }
}

fn bucket_tokens(value: usize) -> String {
    match value {
        0 => "0".to_string(),
        1..=9_999 => "1-9k".to_string(),
        10_000..=49_999 => "10k-49k".to_string(),
        50_000..=99_999 => "50k-99k".to_string(),
        100_000..=249_999 => "100k-249k".to_string(),
        250_000..=499_999 => "250k-499k".to_string(),
        500_000..=999_999 => "500k-999k".to_string(),
        _ => "1m+".to_string(),
    }
}

fn bucket_cost(value: f64) -> String {
    if value <= 0.0 {
        "0".to_string()
    } else if value < 0.10 {
        "under_0.10".to_string()
    } else if value < 0.50 {
        "0.10-0.49".to_string()
    } else if value < 1.00 {
        "0.50-0.99".to_string()
    } else if value < 5.00 {
        "1-4.99".to_string()
    } else if value < 10.00 {
        "5-9.99".to_string()
    } else {
        "10+".to_string()
    }
}

fn bucket_duration_ms(value: u64) -> String {
    match value {
        0..=4_999 => "under_5s".to_string(),
        5_000..=9_999 => "5s-9s".to_string(),
        10_000..=19_999 => "10s-19s".to_string(),
        20_000..=39_999 => "20s-39s".to_string(),
        40_000..=59_999 => "40s-59s".to_string(),
        _ => "60s+".to_string(),
    }
}

fn is_autonomous_buddy_workflow_identifier(identifier: &str) -> bool {
    let normalized = identifier.to_ascii_lowercase();
    is_autonomous_workflow_id(&normalized)
        || normalized
            .strip_prefix("buddy-")
            .and_then(|rest| rest.split_once('-').map(|(workflow_id, _)| workflow_id))
            .map(is_autonomous_workflow_id)
            .unwrap_or(false)
}

fn is_buddy_autonomous_report_event(event: &LlmCallEvent) -> bool {
    let identifiers = [
        event.chat_id.as_str(),
        event.root_chat_id.as_deref().unwrap_or_default(),
        event.task_id.as_deref().unwrap_or_default(),
        event.task_role.as_deref().unwrap_or_default(),
        event.agent_id.as_deref().unwrap_or_default(),
        event.card_id.as_deref().unwrap_or_default(),
    ];
    identifiers
        .iter()
        .any(|identifier| is_autonomous_buddy_workflow_identifier(identifier))
}

fn model_cost_input_events(events: &[LlmCallEvent]) -> Vec<LlmCallEvent> {
    let mut filtered = events
        .iter()
        .filter(|event| !is_buddy_autonomous_report_event(event))
        .cloned()
        .collect::<Vec<_>>();
    filtered.sort_by(|a, b| {
        a.ts_start
            .cmp(&b.ts_start)
            .then_with(|| a.id.cmp(&b.id))
            .then_with(|| a.chat_id.cmp(&b.chat_id))
    });
    if filtered.len() > MODEL_COST_RECENT_EVENT_LIMIT {
        filtered.drain(0..filtered.len() - MODEL_COST_RECENT_EVENT_LIMIT);
    }
    filtered
}

fn model_cost_evidence_from_events(events: &[LlmCallEvent]) -> Option<AutonomousEvidence> {
    let events = model_cost_input_events(events);
    if events.len() < 5 {
        return None;
    }
    let summary = crate::stats::reader::aggregate_summary(&events, None, None);
    let totals = &summary.totals;
    let high_failure = totals.failed_calls >= 3
        && totals.failed_calls as f64 / totals.total_calls.max(1) as f64 >= 0.25;
    let high_latency = totals.avg_duration_ms >= 20_000;
    let high_tokens = totals.total_tokens >= 250_000;
    let high_cost = totals.total_cost_usd >= 1.0;
    let model_issue = summary.by_model.iter().any(|model| {
        (model.failed_calls >= 3
            && model.failed_calls as f64 / model.total_calls.max(1) as f64 >= 0.25)
            || model.avg_duration_ms >= 20_000
            || model.total_tokens >= 150_000
            || model.total_cost_usd >= 0.75
    });
    if !(high_failure || high_latency || high_tokens || high_cost || model_issue) {
        return None;
    }

    let mut lines = vec![format!(
        "recent_window max_events={} calls_bucket={} successful_bucket={} failed_bucket={} failure_rate_bucket={} total_tokens_bucket={} prompt_tokens_bucket={} completion_tokens_bucket={} cache_read_tokens_bucket={} cache_creation_tokens_bucket={} total_cost_usd_bucket={} avg_duration_bucket={} conversations_bucket={} messages_sent_bucket={}",
        MODEL_COST_RECENT_EVENT_LIMIT,
        bucket_count(totals.total_calls),
        bucket_count(totals.successful_calls),
        bucket_count(totals.failed_calls),
        bucket_rate(totals.failed_calls, totals.total_calls),
        bucket_tokens(totals.total_tokens),
        bucket_tokens(totals.total_prompt_tokens),
        bucket_tokens(totals.total_completion_tokens),
        bucket_tokens(totals.total_cache_read_tokens),
        bucket_tokens(totals.total_cache_creation_tokens),
        bucket_cost(totals.total_cost_usd),
        bucket_duration_ms(totals.avg_duration_ms),
        bucket_count(totals.total_conversations),
        bucket_count(totals.total_messages_sent)
    )];
    for model in summary.by_model.iter().take(8) {
        lines.push(format!(
            "model id={} provider={} model={} calls_bucket={} failed_bucket={} failure_rate_bucket={} tokens_bucket={} cost_usd_bucket={} avg_duration_bucket={}",
            redact_and_cap_text(&model.model_id, 120),
            redact_and_cap_text(&model.provider, 80),
            redact_and_cap_text(&model.model, 100),
            bucket_count(model.total_calls),
            bucket_count(model.failed_calls),
            bucket_rate(model.failed_calls, model.total_calls),
            bucket_tokens(model.total_tokens),
            bucket_cost(model.total_cost_usd),
            bucket_duration_ms(model.avg_duration_ms)
        ));
    }
    for provider in summary.by_provider.iter().take(6) {
        lines.push(format!(
            "provider name={} calls_bucket={} failed_bucket={} failure_rate_bucket={} tokens_bucket={} cost_usd_bucket={} total_duration_bucket={}",
            redact_and_cap_text(&provider.provider, 80),
            bucket_count(provider.total_calls),
            bucket_count(provider.failed_calls),
            bucket_rate(provider.failed_calls, provider.total_calls),
            bucket_tokens(provider.total_tokens),
            bucket_cost(provider.total_cost_usd),
            bucket_duration_ms(provider.total_duration_ms)
        ));
    }
    Some(AutonomousEvidence {
        prompt: "Analyze aggregate LLM usage, reliability, latency, token, and spend signals. Recommend model or configuration optimizations using aggregate stats only; do not infer message content.".to_string(),
        evidence: lines.join("\n"),
    })
}

async fn model_cost_evidence(gcx: AppState) -> Option<AutonomousEvidence> {
    let stats_dirs = crate::stats::get_stats_dirs_for_read(gcx.gcx.clone()).await;
    let events = tokio::task::spawn_blocking(move || {
        crate::stats::reader::read_recent_stats_events_from_dirs(
            &stats_dirs,
            MODEL_COST_RECENT_EVENT_LIMIT,
        )
    })
    .await
    .unwrap_or_else(|err| {
        tracing::warn!("buddy model cost stats scan task failed: {err}");
        Vec::new()
    });
    model_cost_evidence_from_events(&events)
}

#[async_trait::async_trait]
impl BuddyJob for BuddyMemoryGardenerJob {
    fn id(&self) -> &str {
        MEMORY_GARDENER_WORKFLOW_ID
    }

    fn cooldown_seconds(&self) -> u64 {
        MEMORY_COOLDOWN_SECS
    }

    fn priority(&self) -> u32 {
        20
    }

    async fn should_run(&self, _gcx: AppState, ctx: &BuddyJobContext) -> bool {
        let Some(evidence) = memory_gardener_evidence(ctx) else {
            return false;
        };
        !same_signal_or_failed_backoff(
            ctx,
            &build_spec(self.id(), evidence).signal_hash,
            self.cooldown_seconds(),
        )
    }

    async fn execute(&self, gcx: AppState, ctx: BuddyJobContext) -> BuddyJobResult {
        let Some(evidence) = memory_gardener_evidence(&ctx) else {
            return BuddyJobResult::default();
        };
        execute_autonomous_spec(
            gcx,
            &ctx,
            build_spec(self.id(), evidence),
            self.cooldown_seconds(),
        )
        .await
    }
}

#[async_trait::async_trait]
impl BuddyJob for BuddyKnowledgeConflictResolverJob {
    fn id(&self) -> &str {
        KNOWLEDGE_CONFLICT_WORKFLOW_ID
    }

    fn cooldown_seconds(&self) -> u64 {
        MEMORY_COOLDOWN_SECS
    }

    fn priority(&self) -> u32 {
        21
    }

    async fn should_run(&self, _gcx: AppState, ctx: &BuddyJobContext) -> bool {
        let Some(evidence) = knowledge_conflict_evidence(ctx) else {
            return false;
        };
        !same_signal_or_failed_backoff(
            ctx,
            &build_spec(self.id(), evidence).signal_hash,
            self.cooldown_seconds(),
        )
    }

    async fn execute(&self, gcx: AppState, ctx: BuddyJobContext) -> BuddyJobResult {
        let Some(evidence) = knowledge_conflict_evidence(&ctx) else {
            return BuddyJobResult::default();
        };
        execute_autonomous_spec(
            gcx,
            &ctx,
            build_spec(self.id(), evidence),
            self.cooldown_seconds(),
        )
        .await
    }
}

#[async_trait::async_trait]
impl BuddyJob for BuddyBehaviorLearnerJob {
    fn id(&self) -> &str {
        BEHAVIOR_LEARNER_WORKFLOW_ID
    }

    fn cooldown_seconds(&self) -> u64 {
        BEHAVIOR_COOLDOWN_SECS
    }

    fn priority(&self) -> u32 {
        22
    }

    async fn should_run(&self, _gcx: AppState, ctx: &BuddyJobContext) -> bool {
        ctx.pulse.trajectories.total >= 4
    }

    async fn execute(&self, gcx: AppState, ctx: BuddyJobContext) -> BuddyJobResult {
        let Some((evidence, candidates)) = behavior_learner_evidence(gcx.clone()).await else {
            return BuddyJobResult::default();
        };
        let spec = build_spec(self.id(), evidence);
        if same_signal_or_failed_backoff(&ctx, &spec.signal_hash, self.cooldown_seconds()) {
            return preserve_last_result(&ctx);
        }
        let mut result =
            execute_autonomous_spec(gcx.clone(), &ctx, spec, self.cooldown_seconds()).await;
        if result
            .last_result
            .as_deref()
            .and_then(|raw| parse_last_autonomous_result(Some(raw)))
            .is_some_and(|last| last.status.is_none())
        {
            let queued = enqueue_behavior_preferences(gcx, &candidates).await;
            if queued > 0 {
                if let Some(activity) = result.activity.as_mut() {
                    activity.description = format!(
                        "{} Queued {} high-confidence preference candidate{} for review.",
                        activity.description,
                        queued,
                        if queued == 1 { "" } else { "s" }
                    );
                }
            }
        }
        result
    }
}

#[async_trait::async_trait]
impl BuddyJob for BuddyUserHabitCoachJob {
    fn id(&self) -> &str {
        USER_HABIT_COACH_WORKFLOW_ID
    }

    fn cooldown_seconds(&self) -> u64 {
        MEMORY_COOLDOWN_SECS
    }

    fn priority(&self) -> u32 {
        23
    }

    async fn should_run(&self, _gcx: AppState, ctx: &BuddyJobContext) -> bool {
        let Some(evidence) = habit_evidence(ctx) else {
            return false;
        };
        !same_signal_or_failed_backoff(
            ctx,
            &build_spec(self.id(), evidence).signal_hash,
            self.cooldown_seconds(),
        )
    }

    async fn execute(&self, gcx: AppState, ctx: BuddyJobContext) -> BuddyJobResult {
        let Some(evidence) = habit_evidence(&ctx) else {
            return BuddyJobResult::default();
        };
        execute_autonomous_spec(
            gcx,
            &ctx,
            build_spec(self.id(), evidence),
            self.cooldown_seconds(),
        )
        .await
    }
}

#[async_trait::async_trait]
impl BuddyJob for BuddyModelCostOptimizerJob {
    fn id(&self) -> &str {
        MODEL_COST_OPTIMIZER_WORKFLOW_ID
    }

    fn cooldown_seconds(&self) -> u64 {
        MEMORY_COOLDOWN_SECS
    }

    fn priority(&self) -> u32 {
        24
    }

    async fn should_run(&self, _gcx: AppState, ctx: &BuddyJobContext) -> bool {
        ctx.total_workflow_runs >= 5 || ctx.pulse.providers.quota_warnings > 0
    }

    async fn execute(&self, gcx: AppState, ctx: BuddyJobContext) -> BuddyJobResult {
        let Some(evidence) = model_cost_evidence(gcx.clone()).await else {
            return BuddyJobResult::default();
        };
        execute_autonomous_spec(
            gcx,
            &ctx,
            build_spec(self.id(), evidence),
            self.cooldown_seconds(),
        )
        .await
    }
}

pub fn redact_and_cap_prompt(text: &str) -> String {
    redact_and_cap_text(text, AUTONOMOUS_PROMPT_CAP_CHARS)
}

pub fn redact_and_cap_evidence(text: &str) -> String {
    redact_and_cap_text(text, AUTONOMOUS_EVIDENCE_CAP_CHARS)
}

// moved to refact_buddy_core::workflows
pub use refact_buddy_core::workflows::redact_and_cap_text;

async fn autonomous_chats_enabled(gcx: AppState) -> Result<bool, String> {
    let project_root = crate::files_correction::get_project_dirs(gcx.gcx.clone())
        .await
        .into_iter()
        .next()
        .ok_or_else(|| "no project root".to_string())?;
    Ok(load_settings(&project_root).await.autonomous_chats_enabled)
}

async fn autonomous_model_preflight(gcx: &AppState, workflow_id: &str) -> Result<String, String> {
    let params = crate::subchat::resolve_subchat_params(gcx.gcx.clone(), workflow_id).await?;
    let model = crate::subchat::resolve_subchat_model(gcx.gcx.clone(), &params).await?;
    let caps = gcx.model.caps.read().await;
    let caps = caps
        .caps
        .as_ref()
        .ok_or("Model capabilities unavailable; retry after refresh")?;
    let record = crate::caps::resolve_model(&caps.chat_models, &model)?;
    if !record.supports_tools {
        return Err("Configured workflow model does not support tools; configure a tool-capable model explicitly".into());
    }
    Ok(model)
}

async fn autonomous_preflight_fingerprint(gcx: &AppState, workflow_id: &str) -> String {
    let config = crate::yaml_configs::customization_registry::get_subagent_config(
        gcx.gcx.clone(),
        workflow_id,
        None,
    )
    .await;
    let requirements = config.map(|config| (config.subchat, config.tools));
    let caps = gcx.model.caps.read().await;
    let capabilities = caps.caps.as_ref().map(|caps| {
        let models: BTreeMap<_, _> = caps
            .chat_models
            .iter()
            .map(|(id, model)| {
                (
                    id,
                    (
                        &model.base.id,
                        model.supports_tools,
                        model.supports_agent,
                        model.base.n_ctx,
                    ),
                )
            })
            .collect();
        serde_json::json!({
            "revision": caps.caps_version,
            "defaults": caps.defaults,
            "models": models,
        })
    });
    signal_hash([
        serde_json::to_string(&requirements).unwrap_or_default(),
        serde_json::to_string(&capabilities).unwrap_or_default(),
    ])
}

fn preflight_blocked_result(
    ctx: &BuddyJobContext,
    spec: &AutonomousBuddyChatSpec,
    fingerprint: String,
    error: String,
) -> BuddyJobResult {
    if parse_last_autonomous_result(ctx.job_state.last_result.as_deref()).is_some_and(|last| {
        last.status.as_deref() == Some("blocked")
            && last.preflight_fingerprint.as_deref() == Some(fingerprint.as_str())
    }) {
        return preserve_last_result(ctx);
    }
    let mut result = autonomous_failure_result(ctx, spec, error);
    let mut last = parse_last_autonomous_result(result.last_result.as_deref()).unwrap();
    last.status = Some("blocked".into());
    last.preflight_fingerprint = Some(fingerprint);
    result.last_result = Some(serialize_last_autonomous_result(&last));
    result
}

pub fn sum_llm_usage(messages: &[ChatMessage]) -> (u64, u64, u64) {
    let mut llm_calls = 0u64;
    let mut tokens_in = 0u64;
    let mut tokens_out = 0u64;
    for msg in messages {
        if msg.role != "assistant" {
            continue;
        }
        if let Some(usage) = &msg.usage {
            llm_calls += 1;
            tokens_in = tokens_in
                .saturating_add(usage.prompt_tokens as u64)
                .saturating_add(usage.cache_creation_tokens.unwrap_or(0) as u64)
                .saturating_add(usage.cache_read_tokens.unwrap_or(0) as u64);
            tokens_out = tokens_out.saturating_add(usage.completion_tokens as u64);
        }
    }
    (llm_calls, tokens_in, tokens_out)
}

const AUTONOMOUS_PARTIAL_REPORT_CAP_CHARS: usize = 4_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutonomousRunStage {
    Blocked,
    Failed,
    Ran,
    StoppedAtLimit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AutonomousRunObservation {
    stage: AutonomousRunStage,
    chat_id: Option<String>,
    report: String,
    successful: bool,
    aborted: bool,
    error: Option<String>,
    record_outcome: bool,
}

impl AutonomousRunObservation {
    fn blocked(error: String, record_outcome: bool) -> Self {
        Self {
            stage: AutonomousRunStage::Blocked,
            chat_id: None,
            report: String::new(),
            successful: false,
            aborted: false,
            error: Some(error),
            record_outcome,
        }
    }

    fn failed(error: String) -> Self {
        Self {
            stage: AutonomousRunStage::Failed,
            chat_id: None,
            report: String::new(),
            successful: false,
            aborted: false,
            error: Some(error),
            record_outcome: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AutonomousFinalization {
    terminal: crate::buddy::outcome_runtime::WorkflowTerminal,
    title: String,
    report: String,
    evidence_chat_id: Option<String>,
    successful: bool,
}

async fn autonomous_evidence_refs(
    spec: &AutonomousBuddyChatSpec,
    chat_id: Option<&str>,
) -> Vec<refact_buddy_core::operator_types::EvidenceRef> {
    let mut refs = spec
        .source_check
        .as_ref()
        .map(|check| check.evidence.clone())
        .unwrap_or_default();
    if let Some(chat_id) = chat_id {
        refs.push(refact_buddy_core::operator_types::EvidenceRef {
            evidence_id: chat_id.to_string(),
            source: refact_buddy_core::operator_types::NativeSourceIdentity {
                source_kind: refact_buddy_core::operator_types::NativeSourceKind::Chat,
                source_id: chat_id.to_string(),
                source_version: spec.signal_hash.clone(),
            },
            locator: format!("refact://chat/{chat_id}"),
            observed_at: Utc::now().to_rfc3339(),
            digest: None,
        });
    }
    refs.extend(spec.memory_operation_evidence.clone());
    if let Some(binding) = spec.candidate_binding.as_ref() {
        refs.push(refact_buddy_core::operator_types::EvidenceRef {
            evidence_id: format!("candidate:{}", binding.worktree_id),
            source: refact_buddy_core::operator_types::NativeSourceIdentity {
                source_kind: refact_buddy_core::operator_types::NativeSourceKind::Workflow,
                source_id: format!("supervision:{}", binding.mandate_id),
                source_version: binding.candidate_version.clone(),
            },
            locator: format!(
                "refact://worktree/{}/chat/{}",
                binding.worktree_id, binding.candidate_chat_id
            ),
            observed_at: binding.admitted_at.clone(),
            digest: Some(binding.candidate_version.clone()),
        });
    }
    refs
}

fn autonomous_finalization(
    spec: &AutonomousBuddyChatSpec,
    observation: &AutonomousRunObservation,
) -> Option<AutonomousFinalization> {
    use crate::buddy::outcome_runtime::{terminal_from_workflow_result, WorkflowTerminal};

    if !observation.record_outcome {
        return None;
    }
    if observation.successful && !observation.aborted && !observation.report.trim().is_empty() {
        let report = observation.report.clone();
        return Some(AutonomousFinalization {
            terminal: WorkflowTerminal::Inconclusive,
            title: crate::buddy::outcome_runtime::workflow_result_title(
                &spec.title,
                &WorkflowTerminal::Inconclusive,
            ),
            report: crate::buddy::workflow_deliverables::assessment_body(
                &spec.workflow_id,
                &spec.evidence,
                &report,
                spec.source_check.as_ref(),
            ),
            evidence_chat_id: observation.chat_id.clone(),
            successful: true,
        });
    }

    let has_partial_report = !observation.report.trim().is_empty();
    let terminal = match observation.stage {
        AutonomousRunStage::Blocked => WorkflowTerminal::Blocked {
            failure_class: Some("precondition".to_string()),
        },
        AutonomousRunStage::Failed
            if observation.error.as_deref().is_some_and(runner_superseded) =>
        {
            WorkflowTerminal::Cancelled {
                failure_class: Some("superseded".into()),
            }
        }
        AutonomousRunStage::Failed => terminal_from_workflow_result(&Err(observation
            .error
            .clone()
            .unwrap_or_else(|| "workflow error".to_string()))),
        AutonomousRunStage::Ran if observation.aborted => WorkflowTerminal::Cancelled {
            failure_class: Some("cancelled".to_string()),
        },
        AutonomousRunStage::Ran if has_partial_report || observation.chat_id.is_some() => {
            WorkflowTerminal::Partial {
                failure_class: Some("no_successful_report".to_string()),
            }
        }
        AutonomousRunStage::Ran => WorkflowTerminal::Failed {
            failure_class: Some("empty_output".to_string()),
        },
        AutonomousRunStage::StoppedAtLimit => WorkflowTerminal::Failed {
            failure_class: Some("time_limit".to_string()),
        },
    };

    let mut lines = vec![format!("{} did not produce a complete report.", spec.title)];
    if let Some(check) = spec.source_check.as_ref() {
        lines.push(format!("Observed scope: {}", check.coverage()));
        lines.push(format!("Source completion: {}", check.completion_summary()));
    }
    if let Some(error) = observation.error.as_deref() {
        lines.push(format!("Error: {}", redact_and_cap_text(error, 1_000)));
    }
    if has_partial_report {
        lines.push("Partial assistant output:".to_string());
        lines.push(redact_and_cap_text(
            &observation.report,
            AUTONOMOUS_PARTIAL_REPORT_CAP_CHARS,
        ));
    } else {
        lines.push("No assistant output was retained for this run.".to_string());
    }
    if let Some(chat_id) = observation.chat_id.as_deref() {
        lines.push(format!("Chat evidence: refact://chat/{chat_id}"));
    }
    Some(AutonomousFinalization {
        title: crate::buddy::outcome_runtime::workflow_result_title(&spec.title, &terminal),
        terminal,
        report: lines.join("\n\n"),
        evidence_chat_id: observation.chat_id.clone(),
        successful: false,
    })
}

fn autonomous_outcome_start(
    runtime: &crate::buddy::outcome_runtime::OutcomeRuntime,
    spec: &AutonomousBuddyChatSpec,
    run_chat_id: &str,
    started_at: &str,
) -> crate::buddy::outcome_runtime::WorkflowOutcomeStart {
    let mut start = runtime.start_workflow(&spec.workflow_id, started_at.to_string());
    start.run_id = run_chat_id.to_string();
    start.input_fingerprint = autonomous_input_fingerprint(spec);
    start.coverage = match spec.source_check.as_ref() {
        Some(check) => check.coverage(),
        None => format!("Assessment of workflow signal {}", spec.workflow_id),
    };
    start
}

async fn publish_autonomous_finalization(
    runtime: &crate::buddy::outcome_runtime::OutcomeRuntime,
    spec: &AutonomousBuddyChatSpec,
    run_chat_id: &str,
    started_at: &str,
    finalization: &AutonomousFinalization,
) -> Result<(), String> {
    let start = autonomous_outcome_start(runtime, spec, run_chat_id, started_at);
    let evidence = autonomous_evidence_refs(spec, finalization.evidence_chat_id.as_deref()).await;
    if let Err(error) = runtime
        .checkpoint_workflow(
            start.clone(),
            crate::buddy::outcome_runtime::WorkflowOutcomeCheckpoint::from_evidence(
                evidence.clone(),
            ),
        )
        .await
    {
        tracing::warn!(workflow_id = %spec.workflow_id, error = %error, "autonomous run checkpoint was not persisted; attempting terminal publication");
    }
    use crate::buddy::outcome_runtime::{PendingWorkflowPublication, WorkflowTerminal};
    let pending = PendingWorkflowPublication::Report {
        start,
        title: finalization.title.clone(),
        body: finalization.report.clone(),
        evidence,
        terminal: if finalization.successful {
            WorkflowTerminal::Inconclusive
        } else {
            finalization.terminal.clone()
        },
    };
    match pending.publish(runtime).await {
        Ok(()) => Ok(()),
        Err(error) => {
            let retained = runtime.retain_pending_publication(pending).is_ok();
            Err(format!("{error}; publication retained in memory: {retained}; not durable across restart. Retry saving from Buddy, not workflow execution."))
        }
    }
}

async fn finalize_autonomous_run(
    runtime: Option<&crate::buddy::outcome_runtime::OutcomeRuntime>,
    spec: &AutonomousBuddyChatSpec,
    run_chat_id: &str,
    started_at: &str,
    observation: &AutonomousRunObservation,
) -> Result<String, String> {
    let mut persistence_error = None;
    if let (Some(runtime), Some(finalization)) =
        (runtime, autonomous_finalization(spec, observation))
    {
        if let Err(error) =
            publish_autonomous_finalization(runtime, spec, run_chat_id, started_at, &finalization)
                .await
        {
            tracing::warn!(
                "buddy: autonomous outcome for {} could not be saved to Buddy Desk: {}",
                spec.workflow_id,
                error
            );
            persistence_error = Some(error);
        }
    }
    if let Some(error) = observation.error.clone() {
        return Err(error);
    }
    if observation.aborted {
        return Err("autonomous buddy subchat cancelled".into());
    }
    if let Some(error) = persistence_error {
        return Err(format!(
            "Assessment could not be saved to Buddy Desk: {error}"
        ));
    }
    if !observation.successful || observation.report.trim().is_empty() {
        return Err("autonomous buddy subchat completed without a successful report".into());
    }
    observation
        .chat_id
        .clone()
        .ok_or_else(|| "autonomous buddy chat did not return a chat_id".to_string())
}

async fn autonomous_outcome_runtime(
    gcx: &AppState,
) -> Option<crate::buddy::outcome_runtime::OutcomeRuntime> {
    let buddy = gcx.buddy.buddy.service().lock().await;
    buddy
        .as_ref()
        .and_then(|service| service.outcome_runtime.clone())
}

async fn observe_autonomous_run(
    gcx: AppState,
    spec: &AutonomousBuddyChatSpec,
    run_chat_id: &str,
    started_at: &str,
    outcome_runtime: Option<&crate::buddy::outcome_runtime::OutcomeRuntime>,
) -> AutonomousRunObservation {
    if !validate_workflow_id(&spec.workflow_id) {
        return AutonomousRunObservation::blocked(
            format!("invalid autonomous buddy workflow id: {}", spec.workflow_id),
            true,
        );
    }

    match autonomous_chats_enabled(gcx.clone()).await {
        Ok(true) => {}
        Ok(false) => {
            return AutonomousRunObservation::blocked(
                "autonomous chats disabled".to_string(),
                false,
            )
        }
        Err(err) => return AutonomousRunObservation::blocked(err, true),
    }

    let admitted_model = match autonomous_model_preflight(&gcx, &spec.workflow_id).await {
        Ok(model) => model,
        Err(error) => return AutonomousRunObservation::blocked(error, true),
    };
    if let Some(runtime) = outcome_runtime {
        if let Err(error) = runtime
            .begin_workflow(autonomous_outcome_start(
                runtime,
                spec,
                run_chat_id,
                started_at,
            ))
            .await
        {
            return AutonomousRunObservation::blocked(
                format!("Autonomous workflow start could not be saved: {error}"),
                true,
            );
        }
    }
    let (messages, max_steps, tools) =
        match build_autonomous_messages(gcx.clone(), spec, run_chat_id).await {
            Ok(built) => built,
            Err(err) => return AutonomousRunObservation::blocked(err, true),
        };
    let mut config = match crate::subchat::resolve_subchat_config(
        gcx.gcx.clone(),
        &spec.workflow_id,
        true,
        Some(run_chat_id.to_string()),
        Some(spec.title.clone()),
        None,
        None,
        None,
        Some(tools),
        max_steps,
        false,
        None,
        "buddy".to_string(),
    )
    .await
    {
        Ok(config) => config,
        Err(err) => return AutonomousRunObservation::blocked(err, true),
    };

    let stop = bind_workflow_subchat(&mut config, spec);

    match autonomous_model_preflight(&gcx, &spec.workflow_id).await {
        Ok(model) if model == admitted_model && config.model == admitted_model => {}
        _ => return AutonomousRunObservation::blocked(
            "Configured workflow model changed before dispatch; retry with the current configuration".into(), true,
        ),
    }
    let (result, timed_out) = within_run_time_limit(
        crate::subchat::run_subchat(gcx.gcx.clone(), messages, config),
        AUTONOMOUS_RUN_TIME_LIMIT,
        &stop,
    )
    .await;
    let result = match result {
        Ok(result) => result,
        Err(err) => return failed_run_observation(err, timed_out),
    };
    let (llm_calls, tokens_in, tokens_out) = sum_llm_usage(&result.messages);
    crate::buddy::actor::buddy_record_workflow_telemetry(
        gcx.clone(),
        &spec.workflow_id,
        llm_calls,
        tokens_in,
        tokens_out,
        !result.aborted && autonomous_subchat_successful(&result.messages),
    )
    .await;
    ran_observation(&result, timed_out)
}

fn run_time_limit_error() -> String {
    format!(
        "autonomous buddy run stopped at its {}-minute time limit",
        AUTONOMOUS_RUN_TIME_LIMIT.as_secs() / 60
    )
}

fn failed_run_observation(error: String, timed_out: bool) -> AutonomousRunObservation {
    if !timed_out {
        return AutonomousRunObservation::failed(error);
    }
    tracing::warn!(error = %error, "autonomous buddy run ended with an error after its time limit");
    AutonomousRunObservation {
        stage: AutonomousRunStage::StoppedAtLimit,
        ..AutonomousRunObservation::failed(run_time_limit_error())
    }
}

fn ran_observation(
    result: &crate::subchat::SubchatResult,
    timed_out: bool,
) -> AutonomousRunObservation {
    let stopped_at_limit = timed_out && result.aborted;
    let successful = !result.aborted && autonomous_subchat_successful(&result.messages);
    let error = if stopped_at_limit {
        Some(run_time_limit_error())
    } else if result.aborted {
        Some("autonomous buddy subchat cancelled".to_string())
    } else if final_reply_truncated(&result.messages) {
        Some("autonomous buddy report was cut off at the model's output limit".to_string())
    } else if !successful {
        Some("autonomous buddy subchat completed without a successful report".to_string())
    } else if result.chat_id.is_none() {
        Some("autonomous buddy chat did not return a chat_id".to_string())
    } else {
        None
    };
    AutonomousRunObservation {
        stage: if stopped_at_limit {
            AutonomousRunStage::StoppedAtLimit
        } else {
            AutonomousRunStage::Ran
        },
        chat_id: result.chat_id.clone(),
        report: last_assistant_text(&result.messages),
        successful: successful && error.is_none(),
        aborted: result.aborted && !stopped_at_limit,
        error,
        record_outcome: true,
    }
}

pub(crate) async fn run_candidate_assessment(
    app: AppState,
    runtime: crate::buddy::outcome_runtime::OutcomeRuntime,
    spec: AutonomousBuddyChatSpec,
) -> Result<String, String> {
    use crate::buddy::outcome_runtime::{WorkflowOutcomeCheckpoint, WorkflowTerminal};
    use crate::buddy::supervision::validate_candidate_assessment;

    let binding = spec
        .candidate_binding
        .as_ref()
        .ok_or("native candidate binding required")?;
    if spec.workflow_id != binding.workflow_id
        || spec.project_root != binding.project.canonical_root
        || binding.run_id == binding.candidate_chat_id
        || spec.source_check.is_some()
        || !spec.memory_operation_evidence.is_empty()
    {
        return Err("candidate assessment does not match its native binding".into());
    }
    let retained = validate_candidate_assessment(&app, &runtime, binding).await?;
    let mut start =
        autonomous_outcome_start(&runtime, &spec, &binding.run_id, &binding.admitted_at);
    start.origin = "native_candidate_evidence_delivery".into();
    start.coverage = format!(
        "Retained native engineering proof for isolated worktree {} at candidate version {}; current source identity comparison only, not a new investigation, test run or verification.",
        binding.worktree_id, binding.candidate_version,
    );
    let evidence = autonomous_evidence_refs(&spec, Some(&binding.candidate_chat_id)).await;
    runtime
        .begin_workflow(start.clone())
        .await
        .map_err(|e| e.to_string())?;
    runtime
        .checkpoint_workflow(
            start.clone(),
            WorkflowOutcomeCheckpoint::from_evidence(evidence.clone()),
        )
        .await
        .map_err(|e| e.to_string())?;
    let body = format!(
        "## Retained native candidate evidence\n\n### Scope and limitations\n{}\n\n### Retained verification evidence\n{}\n\n### Review\nNo new tests or verification were performed. Open the existing isolated worktree to review the candidate. This report authorizes no changes or landing.",
        start.coverage,
        redact_and_cap_text(&retained, 4_000),
    );
    if let Err(error) = validate_candidate_assessment(&app, &runtime, binding).await {
        runtime
            .publish_report(
                start,
                format!("Retained candidate evidence — {}", spec.workflow_id),
                format!(
                    "{body}\n\n### Candidate unavailable\nThe native candidate or its authority changed before publication: {}. Retained evidence is historical only; no action was prepared.",
                    redact_and_cap_text(&error, 240),
                ),
                evidence,
                WorkflowTerminal::Blocked {
                    failure_class: Some("candidate_precondition_changed".into()),
                },
            )
            .await?;
        return Ok(binding.run_id.clone());
    }
    runtime
        .publish_assessment(
            start,
            format!("Retained candidate evidence — {}", spec.workflow_id),
            body,
            evidence,
        )
        .await?;
    Ok(binding.run_id.clone())
}

pub async fn run_autonomous_buddy_chat(
    gcx: AppState,
    mut spec: AutonomousBuddyChatSpec,
) -> Result<String, String> {
    let started_at = Utc::now().to_rfc3339();
    if spec.candidate_binding.is_some() {
        return Err(
            "bound candidate delivery requires the explicit native assessment entry".into(),
        );
    }
    let run_chat_id = format!("buddy-{}-{}", spec.workflow_id, Uuid::new_v4());
    let outcome_runtime = autonomous_outcome_runtime(&gcx).await;
    capture_memory_proposal_input(&mut spec).await;
    if gcx
        .buddy
        .buddy
        .service()
        .lock()
        .await
        .as_ref()
        .is_some_and(|svc| svc.operator_features.storage)
        && outcome_runtime.is_none()
    {
        return Err("Buddy operator store unavailable; autonomous run not admitted".into());
    }

    let observation = observe_autonomous_run(
        gcx.clone(),
        &spec,
        &run_chat_id,
        &started_at,
        outcome_runtime.as_ref(),
    )
    .await;
    let chat_id = finalize_autonomous_run(
        outcome_runtime.as_ref(),
        &spec,
        &run_chat_id,
        &started_at,
        &observation,
    )
    .await?;
    if observation.successful {
        if let (Some(runtime), Some(proposal)) = (
            outcome_runtime.as_ref(),
            crate::buddy::workflow_deliverables::parse_local_proposal(
                &spec.workflow_id,
                &observation.report,
            ),
        ) {
            match runtime.get_run_outcome(run_chat_id.clone()).await {
                Ok(Some(outcome)) => match runtime.get_work_item(outcome.value.work_id).await {
                    Ok(Some(work)) => {
                        if let Err(error) =
                            crate::buddy::workflow_deliverables::attach_local_proposal(
                                gcx.clone(),
                                runtime,
                                work,
                                &run_chat_id,
                                &observation.report,
                                proposal,
                            )
                            .await
                        {
                            // Publishing the readable assessment is the durable outcome. A
                            // malformed, stale, or unavailable native proposal must not erase
                            // that report or falsely turn it into an available action.
                            tracing::warn!(workflow_id = %spec.workflow_id, error = %error, "local proposal was retained only; resource action was not attached");
                        }
                    }
                    Ok(None) => {
                        tracing::warn!(workflow_id = %spec.workflow_id, "local proposal was retained only; saved workflow item was unavailable")
                    }
                    Err(error) => {
                        tracing::warn!(workflow_id = %spec.workflow_id, error = %error, "local proposal was retained only; saved workflow item could not be read")
                    }
                },
                Ok(None) => {
                    tracing::warn!(workflow_id = %spec.workflow_id, "local proposal was retained only; saved workflow outcome was unavailable")
                }
                Err(error) => {
                    tracing::warn!(workflow_id = %spec.workflow_id, error = %error, "local proposal was retained only; saved workflow outcome could not be read")
                }
            }
        }
    }
    Ok(chat_id)
}

async fn build_autonomous_messages(
    gcx: AppState,
    spec: &AutonomousBuddyChatSpec,
    run_chat_id: &str,
) -> Result<(Vec<ChatMessage>, usize, Vec<String>), String> {
    let subagent_config = crate::yaml_configs::customization_registry::get_subagent_config(
        gcx.gcx.clone(),
        &spec.workflow_id,
        None,
    )
    .await
    .ok_or_else(|| format!("subagent config '{}' not found", spec.workflow_id))?;
    if subagent_config.tools.is_empty() {
        tracing::warn!(workflow_id = %spec.workflow_id, "autonomous subagent config has no tools");
    }

    let mut system_prompt = subagent_config.messages.system_prompt.ok_or_else(|| {
        format!(
            "messages.system_prompt not defined for subagent '{}'",
            spec.workflow_id
        )
    })?;
    let user_template = subagent_config.messages.user_template.ok_or_else(|| {
        format!(
            "messages.user_template not defined for subagent '{}'",
            spec.workflow_id
        )
    })?;

    let max_steps = subagent_config.subchat.max_steps.unwrap_or(1).max(1);
    if system_prompt.contains("%BUDDY_PERSONALITY%") {
        let artifacts_marker =
            system_prompt.contains(crate::chat::prompts::ARTIFACTS_INSTRUCTIONS_MARKER);
        system_prompt = system_prompt.replace(
            crate::chat::prompts::ARTIFACTS_INSTRUCTIONS_MARKER,
            "%DEFERRED_ARTIFACTS_INSTRUCTIONS%",
        );
        system_prompt = crate::chat::prompts::system_prompt_add_extra_instructions(
            gcx.clone(),
            system_prompt,
            subagent_config
                .tools
                .iter()
                .cloned()
                .collect::<HashSet<_>>(),
            &ChatMeta {
                chat_id: run_chat_id.to_string(),
                ..Default::default()
            },
            &None,
            "buddy",
        )
        .await;
        if artifacts_marker {
            system_prompt = system_prompt.replace(
                "%DEFERRED_ARTIFACTS_INSTRUCTIONS%",
                crate::chat::prompts::ARTIFACTS_INSTRUCTIONS_MARKER,
            );
        }
        if system_prompt.contains("%BUDDY_PERSONALITY%") {
            system_prompt = system_prompt.replace(
                "%BUDDY_PERSONALITY%",
                "You are the project buddy assistant.",
            );
        }
    }
    if let Some(contract) =
        refact_buddy_core::autonomous_workflows::workflow_deliverable_contract(&spec.workflow_id)
    {
        system_prompt.push_str(&format!(
            "\nDeliverable: {}. Include: {}. Coverage limit: {}. Provide a directly readable local proposal, with observed evidence, uncertainty, and next checks. Do not claim no-change without a completed check of its stated scope. Do not claim application or verification from a summary or tool-call count. Issue-disabled runs must retain the local proposal without publication.",
            contract.kind, contract.local_proposal, contract.coverage_limit,
        ));
        system_prompt.push_str(REPORT_FORMAT_NOTE);
    }
    if let Some(protocol) =
        crate::buddy::workflow_deliverables::local_proposal_protocol_instruction(&spec.workflow_id)
    {
        system_prompt.push('\n');
        system_prompt.push_str(&protocol);
    }
    if matches!(
        refact_buddy_core::autonomous_workflows::workflow_action_family(&spec.workflow_id),
        refact_buddy_core::autonomous_workflows::WorkflowActionFamily::MemoryLifecycle
    ) {
        system_prompt.push_str(&memory_operation_instruction(spec));
    }
    system_prompt.push_str(AUTONOMOUS_TOOL_CALL_NOTE);
    let user_prompt = render_autonomous_template(&user_template, spec);
    let messages = vec![
        ChatMessage::new("system".to_string(), system_prompt),
        ChatMessage::new("user".to_string(), user_prompt),
    ];
    Ok((messages, max_steps, subagent_config.tools))
}

const REPORT_FORMAT_NOTE: &str = "\nWrite the final assessment as a Markdown report for a person reading it in Buddy's report view: open with one or two sentences that state the outcome, then use `###` headings, short bullet lists and tables for the details. When the evidence has counts, proportions, a trend or a sequence of steps, add one small ```mermaid diagram (for example `pie`, `xychart-beta` or `flowchart LR`) built only from figures in the evidence. Do not paste the raw evidence or tool output; Buddy keeps the evidence with the report. If something could not be checked, say what was not checked rather than which tools were missing.";

const AUTONOMOUS_TOOL_CALL_NOTE: &str = "\n\nThis workflow's tools are async Python functions: call them inside the `python` tool with keyword arguments, for example `await buddy_runtime_event(title=\"Review complete\", status=\"completed\", description=\"Review finished.\")`. The JSON examples above list the same arguments. Keep `title` within 80 characters and `description` within 240. Each `python` call runs to completion here, so do not pass `run_in_background`. Call only the tools this workflow lists (`tools()` shows them); `activate_skill` is not one of them unless listed.";

const MEMORY_OPERATION_BATCH_LIMIT: usize = 32;
const MEMORY_OPERATION_ID_MAX_BYTES: usize = 200;

fn valid_memory_operation_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MEMORY_OPERATION_ID_MAX_BYTES
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b':' | b'.'))
}

fn autonomous_input_fingerprint(spec: &AutonomousBuddyChatSpec) -> String {
    if !matches!(
        refact_buddy_core::autonomous_workflows::workflow_action_family(&spec.workflow_id),
        refact_buddy_core::autonomous_workflows::WorkflowActionFamily::MemoryLifecycle
    ) {
        return spec.signal_hash.clone();
    }
    let mut parts = vec![spec.signal_hash.as_str(), "memory-operation-batch-v1"];
    for evidence in &spec.memory_operation_evidence {
        parts.push(evidence.source.source_id.as_str());
        parts.push(evidence.source.source_version.as_str());
    }
    signal_hash(parts)
}

fn memory_operation_instruction(spec: &AutonomousBuddyChatSpec) -> String {
    let mut instruction = format!(
        "\nMemory operation coverage: selected {}; remaining {}; invalid or unavailable {}. Unselected operations are not eligible for a proposal in this run.",
        spec.memory_operation_evidence.len(), spec.memory_operation_remaining,
        spec.memory_operation_invalid,
    );
    let operation_ids: Vec<_> = spec
        .memory_operation_evidence
        .iter()
        .filter_map(|evidence| evidence.source.source_id.strip_prefix("memory-lifecycle:"))
        .collect();
    if operation_ids.is_empty() {
        instruction.push_str("\nNo engine-recorded memory lifecycle operation is eligible for a proposal in this run.");
    } else {
        instruction.push_str(
            "\nThe only eligible engine-recorded memory operation ids for this run are: ",
        );
        instruction.push_str(&operation_ids.join(", "));
        instruction.push('.');
    }
    instruction
}

async fn capture_memory_proposal_input(spec: &mut AutonomousBuddyChatSpec) {
    if matches!(
        refact_buddy_core::autonomous_workflows::workflow_action_family(&spec.workflow_id),
        refact_buddy_core::autonomous_workflows::WorkflowActionFamily::MemoryLifecycle
    ) {
        let operations = if spec.project_root.trim().is_empty() {
            Vec::new()
        } else {
            crate::buddy::storage::load_memory_ops(Path::new(&spec.project_root))
                .await
                .ops
        };
        let (evidence, remaining, invalid) = select_memory_operation_evidence(&operations);
        spec.memory_operation_evidence = evidence;
        spec.memory_operation_remaining = remaining;
        spec.memory_operation_invalid = invalid;
    }
}

fn select_memory_operation_evidence(
    operations: &[crate::buddy::memory_lifecycle::MemoryLifecycleOp],
) -> (
    Vec<refact_buddy_core::operator_types::EvidenceRef>,
    usize,
    usize,
) {
    use crate::buddy::memory_lifecycle::{MemoryOpStatus, MemoryOpType};
    let mut invalid = 0;
    let mut candidates: Vec<_> = operations
        .iter()
        .filter(|operation| {
            matches!(
                operation.status,
                MemoryOpStatus::Pending | MemoryOpStatus::Approved
            ) && matches!(
                operation.op_type,
                MemoryOpType::CreateMemory | MemoryOpType::Archive | MemoryOpType::MergeArchive
            )
        })
        .filter(|operation| {
            let valid = valid_memory_operation_id(&operation.op_id);
            invalid += usize::from(!valid);
            valid
        })
        .collect();
    candidates.sort_by(|left, right| left.op_id.cmp(&right.op_id));
    candidates.dedup_by(|left, right| left.op_id == right.op_id);
    let remaining = candidates
        .len()
        .saturating_sub(MEMORY_OPERATION_BATCH_LIMIT);
    let evidence = candidates
        .into_iter()
        .take(MEMORY_OPERATION_BATCH_LIMIT)
        .filter_map(|operation| {
            let digest =
                match crate::buddy::workflow_deliverables::memory_operation_digest(operation) {
                    Ok(digest) => digest,
                    Err(_) => {
                        invalid += 1;
                        return None;
                    }
                };
            Some(refact_buddy_core::operator_types::EvidenceRef {
                evidence_id: format!("memory-lifecycle:{}", operation.op_id),
                source: refact_buddy_core::operator_types::NativeSourceIdentity {
                    source_kind: refact_buddy_core::operator_types::NativeSourceKind::Workflow,
                    source_id: format!("memory-lifecycle:{}", operation.op_id),
                    source_version: digest.clone(),
                },
                locator: format!("refact://memory-lifecycle/{}", operation.op_id),
                observed_at: Utc::now().to_rfc3339(),
                digest: Some(digest),
            })
        })
        .collect();
    (evidence, remaining, invalid)
}

fn render_autonomous_template(template: &str, spec: &AutonomousBuddyChatSpec) -> String {
    let prompt = redact_and_cap_prompt(&spec.prompt);
    let evidence = redact_and_cap_evidence(&spec.evidence);
    let memory_key = spec.diagnostic_memory_key().unwrap_or_default();
    let memory_instruction = if memory_key.is_empty() {
        String::new()
    } else {
        memory_key_instruction(&memory_key)
    };
    let replacements = [
        ("{{workflow_id}}", spec.workflow_id.as_str()),
        ("{{title}}", spec.title.as_str()),
        ("{{signal_hash}}", spec.signal_hash.as_str()),
        (
            "{{memory_idempotency_instruction}}",
            memory_instruction.as_str(),
        ),
        ("{{icon}}", spec.icon.as_str()),
        ("{{badge}}", spec.badge.as_str()),
        ("{{priority}}", spec.priority.as_str()),
        ("{{project_root}}", spec.project_root.as_str()),
        ("{{prompt}}", prompt.as_str()),
        ("{{evidence}}", evidence.as_str()),
    ];
    let mut rendered = template.to_string();
    for (needle, value) in replacements {
        rendered = rendered.replace(needle, value);
    }
    if spec.workflow_id == ERROR_DETECTIVE_WORKFLOW_ID
        && !rendered.contains("Memory idempotency key:")
        && !memory_instruction.is_empty()
    {
        rendered.push('\n');
        rendered.push_str(&memory_instruction);
    }
    rendered
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DiagnosticEvidence {
    repeated_error_type: Option<String>,
    repeated_count: usize,
    high_or_critical_count: usize,
    summaries: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecurityFinding {
    pub path: String,
    pub source: String,
    pub kind: String,
    pub preview: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DependencyManifestEvidence {
    pub changed_manifests: Vec<PathStatus>,
    pub manifest_counts: BTreeMap<String, usize>,
    pub total_manifest_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DocsEvidence {
    pub changed_code_paths: Vec<PathStatus>,
    pub changed_doc_paths: Vec<PathStatus>,
    pub has_readme: bool,
    pub has_agents: bool,
    pub docs_file_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ArchitectureEvidence {
    pub changed_file_count: usize,
    pub additions: usize,
    pub deletions: usize,
    pub path_groups: Vec<PathGroup>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathStatus {
    pub path: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathGroup {
    pub group: String,
    pub count: usize,
}

#[derive(Debug, Clone, Default)]
struct LocalGitEvidence {
    changed_paths: Vec<PathStatus>,
    additions: usize,
    deletions: usize,
    security_findings: Vec<SecurityFinding>,
    /// HEAD commit id (or "unborn"), part of the input fingerprint.
    head: String,
    /// Digest of bounded, actually observed staged/worktree text for changed paths. This keeps
    /// same-path, same-line-count edits from folding into one source signal without retaining
    /// source content in the observation.
    observation_digest: String,
    /// Parts of the stated scope that were not read: caps hit, unreadable files, missing
    /// diff stats. Empty means the whole scope was read.
    uncovered: Vec<String>,
}

/// What the engine learned when it tried to read the local git state.
///
/// A missing repository, a read error, and an observed (possibly capped) working tree are
/// three different answers, and the producers must not collapse them into "no changes".
#[derive(Debug, Clone)]
enum LocalGitObservation {
    NotRepository { reason: String },
    Failed { error: String },
    Observed(LocalGitEvidence),
}

impl LocalGitObservation {
    fn evidence(&self) -> Option<&LocalGitEvidence> {
        match self {
            LocalGitObservation::Observed(evidence) => Some(evidence),
            _ => None,
        }
    }

    fn from_scan_task(
        result: Result<LocalGitObservation, tokio::task::JoinError>,
        workflow_id: &str,
    ) -> LocalGitObservation {
        match result {
            Ok(observation) => observation,
            Err(err) => {
                tracing::warn!("buddy {workflow_id} scan task failed: {err}");
                LocalGitObservation::Failed {
                    error: format!("scan task did not complete: {err}"),
                }
            }
        }
    }
}

const MAX_UNCOVERED_ENTRIES: usize = 12;

/// A bounded directory walk result: what was counted and whether the walk finished.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct WalkCount<T> {
    value: T,
    /// Files visited before the walk stopped.
    scanned: usize,
    /// `Some(reason)` when the walk stopped before visiting every candidate.
    stopped: Option<String>,
}

/// Builds the typed observation for one git-backed producer from what was actually read.
///
/// `scope` names exactly what the producer looked at; `extra_uncovered` lists any parts of the
/// producer's own (non-git) scope it could not finish; `findings` are the engine's own
/// observations, already redacted, or empty when the read scope had nothing in it.
fn git_source_check(
    workflow_id: &str,
    scope: String,
    git: &LocalGitObservation,
    extra_fingerprint: &[String],
    extra_uncovered: Vec<String>,
    findings: Vec<String>,
) -> crate::buddy::workflow_deliverables::SourceCheck {
    use crate::buddy::workflow_deliverables::{SourceCheck, SourceCompletion};
    let observed_at = Utc::now().to_rfc3339();
    let (fingerprint, completion) = match git {
        LocalGitObservation::NotRepository {
            reason,
        } => (
            signal_hash([workflow_id, "no-repository"]),
            SourceCompletion::NotApplicable {
                reason: reason.clone(),
            },
        ),
        LocalGitObservation::Failed {
            error,
        } => (
            signal_hash([workflow_id, "read-failed", error.as_str()]),
            SourceCompletion::Failed {
                error: error.clone(),
            },
        ),
        LocalGitObservation::Observed(evidence) => {
            let mut parts = vec![
                workflow_id.to_string(),
                evidence.head.clone(),
                evidence.observation_digest.clone(),
            ];
            parts.extend(
                evidence
                    .changed_paths
                    .iter()
                    .map(|path| format!("{}:{}", path.status, path.path)),
            );
            parts.push(format!("+{}/-{}", evidence.additions, evidence.deletions));
            parts.extend(extra_fingerprint.iter().cloned());
            // The engine's rendered findings and coverage state are observed input too. Hash
            // them so changes that preserve path/count metadata cannot be incorrectly deduped.
            parts.extend(findings.iter().map(|finding| format!("finding:{finding}")));
            let mut uncovered = evidence.uncovered.clone();
            uncovered.extend(extra_uncovered.iter().cloned());
            let completion = if uncovered.is_empty() {
                SourceCompletion::Complete
            } else {
                SourceCompletion::Partial {
                    uncovered: uncovered.join("; "),
                }
            };
            match &completion {
                SourceCompletion::Complete => parts.push("completion:complete".to_string()),
                SourceCompletion::Partial {
                    uncovered,
                } => parts.push(format!("completion:partial:{uncovered}")),
                SourceCompletion::Failed {
                    error,
                } => parts.push(format!("completion:failed:{error}")),
                SourceCompletion::NotApplicable {
                    reason,
                } => parts.push(format!("completion:not-applicable:{reason}")),
            }
            (signal_hash(parts), completion)
        }
    };
    // A source that was never checked cannot carry findings; keep the observation grounded.
    let findings = if matches!(completion, SourceCompletion::NotApplicable { .. }) {
        Vec::new()
    } else {
        findings
    };
    let evidence = vec![SourceCheck::check_evidence(
        workflow_id,
        &fingerprint,
        &format!("refact://check/{workflow_id}"),
        observed_at,
    )];
    SourceCheck {
        scope,
        input_fingerprint: fingerprint,
        evidence,
        completion,
        findings,
    }
}

/// Publishes a producer's own observation as a durable typed outcome without running a model.
///
/// Used when there is nothing for a model to assess: the source was clean, absent, partially
/// read with nothing found, or could not be read. The terminal comes from the observation, so
/// `NoChange` is only possible for a fully read, grounded, finding-free scope.
async fn publish_source_check_outcome(
    gcx: &AppState,
    ctx: &BuddyJobContext,
    definition: AutonomousJobDefinition,
    check: crate::buddy::workflow_deliverables::SourceCheck,
) -> BuddyJobResult {
    let spec =
        build_autonomous_job_spec(definition, String::new()).with_source_check(check.clone());
    if same_signal_or_failed_backoff(ctx, &spec.signal_hash, definition.cooldown_seconds) {
        return preserve_last_result(ctx);
    }
    let report = check.into_report(definition.meta.id);
    let Some(runtime) = autonomous_outcome_runtime(gcx).await else {
        tracing::debug!(
            "buddy: {} source check not persisted; outcome runtime unavailable",
            definition.meta.id
        );
        return preserve_last_result(ctx);
    };
    let run_id = format!("buddy-check-{}-{}", definition.meta.id, Uuid::new_v4());
    let started_at = Utc::now().to_rfc3339();
    let start = autonomous_outcome_start(&runtime, &spec, &run_id, &started_at);
    let terminal = report.terminal.clone();
    if let Err(error) = runtime
        .publish_report(
            start,
            format!("{} — source check", definition.meta.title),
            report.body,
            report.evidence,
            terminal.clone(),
        )
        .await
    {
        tracing::warn!(
            "buddy: {} source check could not be saved to Buddy Desk: {}",
            definition.meta.id,
            error
        );
        return preserve_last_result(ctx);
    }
    let status = match terminal {
        crate::buddy::outcome_runtime::WorkflowTerminal::NoChange => "no_change",
        crate::buddy::outcome_runtime::WorkflowTerminal::Partial {
            ..
        } => "partial",
        crate::buddy::outcome_runtime::WorkflowTerminal::Blocked {
            ..
        } => "blocked",
        crate::buddy::outcome_runtime::WorkflowTerminal::Failed {
            ..
        } => "source_failed",
        _ => "inconclusive",
    };
    let last = AutonomousLastResult {
        signal_hash: spec.signal_hash.clone(),
        chat_id: run_id,
        completed_at: Utc::now().to_rfc3339(),
        status: Some(status.to_string()),
        failure_category: None,
        consecutive_failures: None,
        preflight_fingerprint: None,
    };
    BuddyJobResult {
        last_result: Some(serialize_last_autonomous_result(&last)),
        ..Default::default()
    }
}

/// Runs the model over a grounded observation that has findings, or publishes the typed
/// observation directly when there is nothing for a model to add.
async fn execute_source_check_job(
    gcx: AppState,
    ctx: &BuddyJobContext,
    definition: AutonomousJobDefinition,
    check: crate::buddy::workflow_deliverables::SourceCheck,
    rendered_evidence: String,
) -> BuddyJobResult {
    if !check.needs_assessment() {
        return publish_source_check_outcome(&gcx, ctx, definition, check).await;
    }
    let spec = build_autonomous_job_spec(definition, rendered_evidence).with_source_check(check);
    execute_built_autonomous_job(gcx, ctx, definition, spec).await
}

async fn observe_local_git_task(
    root: PathBuf,
    scan_security: bool,
    workflow_id: &str,
) -> LocalGitObservation {
    LocalGitObservation::from_scan_task(
        tokio::task::spawn_blocking(move || observe_local_git(&root, scan_security)).await,
        workflow_id,
    )
}

fn push_uncovered(uncovered: &mut Vec<String>, skipped_count: &mut usize, entry: String) {
    if uncovered.len() < MAX_UNCOVERED_ENTRIES {
        uncovered.push(entry);
    } else {
        *skipped_count += 1;
    }
}

#[derive(Debug, Clone)]
struct SecurityScanContent {
    source: &'static str,
    content: String,
}

#[derive(Debug, Clone, Copy)]
struct AutonomousJobDefinition {
    meta: &'static AutonomousWorkflowMeta,
    cooldown_seconds: u64,
    scheduler_priority: u32,
    prompt: &'static str,
}

pub struct ErrorDetectiveJob;
pub struct SecurityWhispererJob;
pub struct SetupCoachJob;
pub struct DependencyRadarJob;
pub struct DocsGardenerJob;
pub struct ArchitectureDriftWatcherJob;

fn error_detective_definition() -> AutonomousJobDefinition {
    AutonomousJobDefinition {
        meta: autonomous_workflow_meta(ERROR_DETECTIVE_WORKFLOW_ID).unwrap(),
        cooldown_seconds: 15 * 60,
        scheduler_priority: 5,
        prompt: "Analyze the diagnostic pattern using only the summaries below. Explain the likely failure cluster, risk, and the smallest safe next checks. Do not invent log details that are not in evidence. Treat retryable StreamCorrupted diagnostics (category=StreamCorrupted recoverable=true) as a generation-level failure that is recoverable by retry or regenerate, not a terminal chat failure.",
    }
}

fn security_whisperer_definition() -> AutonomousJobDefinition {
    AutonomousJobDefinition {
        meta: autonomous_workflow_meta(SECURITY_WHISPERER_WORKFLOW_ID).unwrap(),
        cooldown_seconds: 30 * 60,
        scheduler_priority: 5,
        prompt: "Review the redacted local security findings. Highlight immediate leakage risk, containment steps, and safer follow-up. Never ask for or repeat raw secret values.",
    }
}

fn setup_coach_definition() -> AutonomousJobDefinition {
    AutonomousJobDefinition {
        meta: autonomous_workflow_meta(SETUP_COACH_WORKFLOW_ID).unwrap(),
        cooldown_seconds: 2 * 60 * 60,
        scheduler_priority: 5,
        prompt: "Review the local setup checklist and recommend the next onboarding step. Keep it practical and based only on the checklist.",
    }
}

fn dependency_radar_definition() -> AutonomousJobDefinition {
    AutonomousJobDefinition {
        meta: autonomous_workflow_meta(DEPENDENCY_RADAR_WORKFLOW_ID).unwrap(),
        cooldown_seconds: 2 * 60 * 60,
        scheduler_priority: 5,
        prompt: "Review local dependency manifest activity. Identify coordination risks and safe review steps without using package registry data.",
    }
}

fn docs_gardener_definition() -> AutonomousJobDefinition {
    AutonomousJobDefinition {
        meta: autonomous_workflow_meta(DOCS_GARDENER_WORKFLOW_ID).unwrap(),
        cooldown_seconds: 3 * 60 * 60,
        scheduler_priority: 5,
        prompt: "Review the documentation signal. Suggest whether README, AGENTS, or docs should be updated based only on changed path categories and docs presence.",
    }
}

fn architecture_drift_definition() -> AutonomousJobDefinition {
    AutonomousJobDefinition {
        meta: autonomous_workflow_meta(ARCHITECTURE_DRIFT_WORKFLOW_ID).unwrap(),
        cooldown_seconds: 4 * 60 * 60,
        scheduler_priority: 5,
        prompt: "Review the local architecture drift signal. Summarize subsystem concentration or cross-cutting risk, and propose lightweight guardrails. Use only path groups and diff stats.",
    }
}

fn build_autonomous_job_spec(
    definition: AutonomousJobDefinition,
    evidence: String,
) -> AutonomousBuddyChatSpec {
    AutonomousBuddyChatSpec::new(
        definition.meta.id,
        definition.meta.title,
        definition.prompt,
        evidence,
    )
    .with_display(
        definition.meta.icon,
        definition.meta.badge,
        definition.meta.priority,
    )
}

async fn execute_autonomous_job(
    gcx: AppState,
    ctx: &BuddyJobContext,
    definition: AutonomousJobDefinition,
    evidence: String,
) -> BuddyJobResult {
    let spec = build_autonomous_job_spec(definition, evidence);
    execute_built_autonomous_job(gcx, ctx, definition, spec).await
}

const SIGNAL_KNOWN_FRESHNESS_DAYS: i64 = 7;

async fn signal_already_known(gcx: &AppState, memory_key: &str) -> Option<std::path::PathBuf> {
    let existing = {
        let idx = gcx.gcx.knowledge_index.lock().await;
        let path = idx.first_path_for_signal_key(memory_key)?.clone();
        let card = idx.card_for_path(&path)?;
        let freshness = card
            .updated
            .as_deref()
            .or(card.created.as_deref())
            .or(card.created_at.as_deref())
            .map(|value| value.to_string());
        (path, freshness)
    };
    let (path, freshness) = existing;
    let freshness = freshness?;
    let date_part = freshness.get(..10)?;
    let observed = chrono::NaiveDate::parse_from_str(date_part, "%Y-%m-%d").ok()?;
    let age_days = (Utc::now().date_naive() - observed).num_days();
    (age_days < SIGNAL_KNOWN_FRESHNESS_DAYS).then_some(path)
}

async fn execute_built_autonomous_job(
    gcx: AppState,
    ctx: &BuddyJobContext,
    definition: AutonomousJobDefinition,
    spec: AutonomousBuddyChatSpec,
) -> BuddyJobResult {
    use futures::FutureExt;
    execute_built_autonomous_job_body(gcx, ctx, definition, spec)
        .boxed()
        .await
}

async fn execute_built_autonomous_job_body(
    gcx: AppState,
    ctx: &BuddyJobContext,
    definition: AutonomousJobDefinition,
    spec: AutonomousBuddyChatSpec,
) -> BuddyJobResult {
    if same_signal_or_failed_backoff(ctx, &spec.signal_hash, definition.cooldown_seconds) {
        return preserve_last_result(ctx);
    }
    if let Err(error) = autonomous_model_preflight(&gcx, &spec.workflow_id).await {
        let fingerprint = autonomous_preflight_fingerprint(&gcx, &spec.workflow_id).await;
        return preflight_blocked_result(ctx, &spec, fingerprint, error);
    }
    if crate::buddy::actor::buddy_llm_budget_exhausted(&gcx).await {
        tracing::info!(
            "buddy: autonomous job {} skipped, daily LLM token budget exhausted",
            definition.meta.id
        );
        return preserve_last_result(ctx);
    }

    if let Some(memory_key) = spec.diagnostic_memory_key() {
        if let Some(existing) = signal_already_known(&gcx, &memory_key).await {
            tracing::info!(
                "buddy: autonomous job {} skipped, signal '{}' already covered by {}",
                definition.meta.id,
                memory_key,
                existing.display()
            );
            if let Err(err) =
                crate::memories::touch_memory_observation(gcx.gcx.clone(), &existing).await
            {
                tracing::debug!("buddy: failed to touch known signal memory: {}", err);
            }
            return preserve_last_result(ctx);
        }
    }

    let signal_hash = spec.signal_hash.clone();
    let chat_id = match run_autonomous_buddy_chat(gcx, spec.clone()).await {
        Ok(chat_id) => chat_id,
        Err(err) => {
            tracing::debug!(
                "buddy: autonomous job {} skipped after subchat failure: {}",
                definition.meta.id,
                err
            );
            return autonomous_failure_result(ctx, &spec, err);
        }
    };

    let activity = BuddyActivity {
        icon: definition.meta.icon.to_string(),
        title: format!(
            "{} opened {}'s check-in",
            definition.meta.title, ctx.identity_name
        ),
        description: format!(
            "{} created a {} system conversation.",
            ctx.identity_name, definition.meta.badge
        ),
        timestamp: Utc::now().to_rfc3339(),
        activity_type: definition.meta.id.to_string(),
        chat_id: Some(chat_id.clone()),
        failure_category: None,
        failure_summary: None,
    };
    let mut runtime_event = make_runtime_event(
        definition.meta.id,
        definition.meta.title,
        definition.meta.id,
        &format!("{}:{}", definition.meta.id, signal_hash),
        "completed",
        Some(definition.meta.priority),
    );
    apply_autonomous_runtime_chat_notification(
        &mut runtime_event,
        format!(
            "{} created a {} system conversation from local signals.",
            ctx.identity_name, definition.meta.badge
        ),
    );
    runtime_event.chat_id = Some(chat_id.clone());
    let opportunities = job_finding_opportunities(&spec, &chat_id);
    BuddyJobResult {
        activity: Some(activity),
        runtime_event: Some(runtime_event),
        last_result: Some(serialize_last_autonomous_result(
            &AutonomousLastResult::new(signal_hash, chat_id),
        )),
        xp: AUTONOMOUS_SUCCESS_XP,
        opportunities,
        ..Default::default()
    }
}

fn diagnostic_evidence(ctx: &BuddyJobContext) -> Option<DiagnosticEvidence> {
    let recent: Vec<&DiagnosticContext> = ctx.recent_diagnostics.iter().rev().take(50).collect();
    if recent.is_empty() {
        return None;
    }

    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut high_or_critical_count = 0;
    for diag in &recent {
        *counts.entry(diag.error_type.clone()).or_default() += 1;
        if matches!(
            diag.severity,
            DiagnosticSeverity::High | DiagnosticSeverity::Critical
        ) {
            high_or_critical_count += 1;
        }
    }

    let repeated = counts
        .into_iter()
        .filter(|(_, count)| *count >= 3)
        .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)));
    if repeated.is_none() && high_or_critical_count == 0 {
        return None;
    }

    let summaries = recent
        .into_iter()
        .take(MAX_DIAGNOSTIC_EVIDENCE)
        .map(format_diagnostic_summary)
        .collect();
    Some(DiagnosticEvidence {
        repeated_error_type: repeated.as_ref().map(|(error_type, _)| error_type.clone()),
        repeated_count: repeated.map(|(_, count)| count).unwrap_or(0),
        high_or_critical_count,
        summaries,
    })
}

fn format_diagnostic_summary(diag: &DiagnosticContext) -> String {
    let source = diag
        .source_file
        .as_deref()
        .or(diag.tool_name.as_deref())
        .unwrap_or("unknown");
    let preview = preview_text(&diag.error_message, 240);
    let user_error = refact_core::retry_policy::user_error_info(
        refact_core::retry_policy::classify_user_error(&diag.error_message),
    );
    // NOTE: collected_at (timestamp) is intentionally excluded so the same recurring cluster
    // renders a stable summary and does not re-trigger the investigation every occurrence.
    format!(
        "type={} severity={:?} category={:?} recoverable={} source={} preview={}",
        clean_evidence_value(&diag.error_type),
        diag.severity,
        user_error.category,
        user_error.is_retryable,
        clean_evidence_value(source),
        preview
    )
}

/// Stable signal for a diagnostic cluster: error type + bucketed counts + timestamp-free
/// per-summary identities. Excludes volatile timestamps and exact counts so repeated
/// occurrences of the same cluster hash identically (fixes endless re-triggering).
fn stable_diagnostic_signal(evidence: &DiagnosticEvidence) -> String {
    fn bucket(n: usize) -> usize {
        // Round down to the nearest power of two so slow count growth does not change identity.
        if n == 0 {
            0
        } else {
            1usize << (usize::BITS - 1 - n.leading_zeros())
        }
    }
    let mut parts = vec![
        format!(
            "type={}",
            evidence.repeated_error_type.as_deref().unwrap_or("none")
        ),
        format!("count_bucket={}", bucket(evidence.repeated_count)),
        format!(
            "highcrit_bucket={}",
            bucket(evidence.high_or_critical_count)
        ),
    ];
    let mut summaries: Vec<String> = evidence
        .summaries
        .iter()
        .map(|summary| refact_buddy_core::memory_dedup::normalize_memory_text(summary))
        .filter(|summary| !summary.is_empty())
        .collect();
    summaries.sort();
    summaries.dedup();
    parts.extend(summaries);
    parts.join("|")
}

fn render_diagnostic_evidence(evidence: &DiagnosticEvidence) -> String {
    let mut lines = vec![
        "Diagnostic signal:".to_string(),
        format!(
            "- repeated_error_type: {}",
            evidence.repeated_error_type.as_deref().unwrap_or("none")
        ),
        format!("- repeated_count: {}", evidence.repeated_count),
        format!(
            "- high_or_critical_count: {}",
            evidence.high_or_critical_count
        ),
        "- summaries:".to_string(),
    ];
    for summary in &evidence.summaries {
        lines.push(format!("  - {summary}"));
    }
    lines.join("\n")
}

fn setup_evidence(project_root: &Path) -> Option<String> {
    let has_agents = project_root.join("AGENTS.md").exists();
    let has_refact = project_root.join(".refact").exists();
    let has_refact_knowledge = project_root.join(".refact").join("knowledge").exists();
    let has_refact_tasks = project_root.join(".refact").join("tasks").exists();
    let has_readme = has_root_file_case_insensitive(project_root, "readme");
    let has_git = git2::Repository::discover(project_root).is_ok();
    if has_agents && has_refact && has_refact_knowledge && has_readme {
        return None;
    }

    Some(
        [
            "Local setup checklist:".to_string(),
            format!("- AGENTS.md present: {has_agents}"),
            format!("- README present: {has_readme}"),
            format!("- .refact directory present: {has_refact}"),
            format!("- .refact/knowledge present: {has_refact_knowledge}"),
            format!("- .refact/tasks present: {has_refact_tasks}"),
            format!("- git workspace detected: {has_git}"),
        ]
        .join("\n"),
    )
}

fn has_root_file_case_insensitive(project_root: &Path, stem: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(project_root) else {
        return false;
    };
    entries.flatten().any(|entry| {
        entry
            .file_name()
            .to_str()
            .map(|name| name.to_ascii_lowercase().starts_with(stem))
            .unwrap_or(false)
    })
}

fn observe_local_git(project_root: &Path, scan_security: bool) -> LocalGitObservation {
    track_local_git_evidence_scan(project_root);
    let repo = match git2::Repository::discover(project_root) {
        Ok(repo) => repo,
        Err(err) if err.code() == git2::ErrorCode::NotFound => {
            return LocalGitObservation::NotRepository {
                reason: format!("no git repository at or above {}", project_root.display()),
            }
        }
        Err(err) => {
            return LocalGitObservation::Failed {
                error: format!("git repository discovery failed: {}", err.message()),
            }
        }
    };
    let Some(repo_root) = repo.workdir().map(Path::to_path_buf) else {
        return LocalGitObservation::NotRepository {
            reason: "bare git repository has no working tree to observe".to_string(),
        };
    };
    let mut opts = git2::StatusOptions::new();
    opts.include_untracked(true)
        .recurse_untracked_dirs(true)
        .include_ignored(false)
        .show(git2::StatusShow::IndexAndWorkdir);
    let statuses = match repo.statuses(Some(&mut opts)) {
        Ok(statuses) => statuses,
        Err(err) => {
            return LocalGitObservation::Failed {
                error: format!("git status failed: {}", err.message()),
            }
        }
    };
    let head = repo
        .head()
        .ok()
        .and_then(|head| head.target())
        .map(|oid| oid.to_string())
        .unwrap_or_else(|| "unborn".to_string());
    let mut changed_paths = Vec::new();
    let mut seen = HashSet::new();
    let mut security_findings = Vec::new();
    let mut seen_security_findings = HashSet::new();
    let mut uncovered = Vec::new();
    let mut uncovered_overflow = 0usize;
    let mut observed_content = Sha256::new();
    let mut status_entries = statuses
        .iter()
        .filter_map(|entry| {
            let status = entry.status();
            if status.is_empty() {
                return None;
            }
            entry.path().map(|path| (path.to_string(), status))
        })
        .collect::<Vec<_>>();
    status_entries.sort_by(|a, b| a.0.cmp(&b.0));
    let unnamed_entries = statuses.len().saturating_sub(status_entries.len());
    if unnamed_entries > 0 {
        push_uncovered(
            &mut uncovered,
            &mut uncovered_overflow,
            format!("{unnamed_entries} status entries had no UTF-8 path and were not listed"),
        );
    }

    let mut security_scan_stopped_at: Option<String> = None;
    for (entry_index, (path, status)) in status_entries.into_iter().enumerate() {
        if seen.insert(path.clone()) {
            changed_paths.push(PathStatus {
                path: path.clone(),
                status: git_status_label(status).to_string(),
            });
        }
        if entry_index >= MAX_PATH_EVIDENCE {
            if entry_index == MAX_PATH_EVIDENCE {
                push_uncovered(
                    &mut uncovered,
                    &mut uncovered_overflow,
                    format!(
                        "bounded content observation stopped after {MAX_PATH_EVIDENCE} changed paths"
                    ),
                );
            }
            continue;
        }
        // Reuse the capped, symlink-safe readers used by the security scanner, but retain only
        // a digest. This is bounded per source and never leaks project text into outcomes.
        let (contents, observation_skips) =
            git_security_scan_contents(&repo, &repo_root, &path, status);
        for skip in observation_skips {
            push_uncovered(&mut uncovered, &mut uncovered_overflow, skip);
        }
        for content in &contents {
            observed_content.update(content.source.as_bytes());
            observed_content.update(b"\0");
            observed_content.update(path.as_bytes());
            observed_content.update(b"\0");
            observed_content.update(content.content.as_bytes());
            observed_content.update(b"\0");
        }
        if !scan_security {
            continue;
        }
        if security_findings.len() >= MAX_SECURITY_FINDINGS {
            security_scan_stopped_at.get_or_insert(path.clone());
            continue;
        }
        for scan_content in contents {
            push_security_findings(
                &mut security_findings,
                &mut seen_security_findings,
                &path,
                scan_content.source,
                &scan_content.content,
            );
            if security_findings.len() >= MAX_SECURITY_FINDINGS {
                break;
            }
        }
    }
    if let Some(path) = security_scan_stopped_at {
        push_uncovered(
            &mut uncovered,
            &mut uncovered_overflow,
            format!(
                "security scan stopped at {MAX_SECURITY_FINDINGS} findings; changed paths from {path} onward were not scanned"
            ),
        );
    }

    let (additions, deletions) = match diff_stats(&repo) {
        Ok(stats) => {
            for skip in stats.uncovered {
                push_uncovered(&mut uncovered, &mut uncovered_overflow, skip);
            }
            (stats.additions, stats.deletions)
        }
        Err(error) => {
            push_uncovered(
                &mut uncovered,
                &mut uncovered_overflow,
                format!("line counts unavailable: {error}"),
            );
            (0, 0)
        }
    };
    changed_paths.sort_by(|a, b| a.path.cmp(&b.path));
    let total_changed_paths = changed_paths.len();
    if total_changed_paths > MAX_PATH_EVIDENCE {
        changed_paths.truncate(MAX_PATH_EVIDENCE);
        push_uncovered(
            &mut uncovered,
            &mut uncovered_overflow,
            format!(
                "{} of {total_changed_paths} changed paths were not listed (cap {MAX_PATH_EVIDENCE})",
                total_changed_paths - MAX_PATH_EVIDENCE
            ),
        );
    }
    if uncovered_overflow > 0 {
        uncovered.push(format!(
            "{uncovered_overflow} further uncovered items not listed"
        ));
    }
    LocalGitObservation::Observed(LocalGitEvidence {
        changed_paths,
        additions,
        deletions,
        security_findings,
        head,
        observation_digest: hex::encode(observed_content.finalize()),
        uncovered,
    })
}

#[cfg(test)]
fn collect_local_git_evidence(
    project_root: &Path,
    scan_security: bool,
) -> Option<LocalGitEvidence> {
    observe_local_git(project_root, scan_security)
        .evidence()
        .cloned()
}

#[cfg(test)]
type LocalGitEvidenceScanTracker = HashMap<PathBuf, usize>;

#[cfg(test)]
static LOCAL_GIT_EVIDENCE_SCAN_TRACKER: OnceLock<std::sync::Mutex<LocalGitEvidenceScanTracker>> =
    OnceLock::new();

#[cfg(test)]
fn local_git_evidence_scan_tracker() -> &'static std::sync::Mutex<LocalGitEvidenceScanTracker> {
    LOCAL_GIT_EVIDENCE_SCAN_TRACKER.get_or_init(Default::default)
}

#[cfg(test)]
fn normalize_local_git_evidence_scan_root(project_root: &Path) -> PathBuf {
    project_root
        .canonicalize()
        .unwrap_or_else(|_| project_root.to_path_buf())
}

#[cfg(test)]
fn track_local_git_evidence_scan(project_root: &Path) {
    let root = normalize_local_git_evidence_scan_root(project_root);
    let mut tracker = local_git_evidence_scan_tracker().lock().unwrap();
    *tracker.entry(root).or_default() += 1;
}

#[cfg(not(test))]
fn track_local_git_evidence_scan(_project_root: &Path) {}

fn git_status_label(status: git2::Status) -> &'static str {
    if status.is_conflicted() {
        "conflicted"
    } else if status.intersects(git2::Status::INDEX_NEW | git2::Status::WT_NEW) {
        "added"
    } else if status.intersects(git2::Status::INDEX_DELETED | git2::Status::WT_DELETED) {
        "deleted"
    } else if status.intersects(git2::Status::INDEX_RENAMED | git2::Status::WT_RENAMED) {
        "renamed"
    } else if status.intersects(git2::Status::INDEX_TYPECHANGE | git2::Status::WT_TYPECHANGE) {
        "typechanged"
    } else {
        "modified"
    }
}

fn should_scan_index_status(status: git2::Status) -> bool {
    status.intersects(
        git2::Status::INDEX_NEW
            | git2::Status::INDEX_MODIFIED
            | git2::Status::INDEX_RENAMED
            | git2::Status::INDEX_TYPECHANGE,
    )
}

fn should_scan_worktree_status(status: git2::Status) -> bool {
    status.intersects(
        git2::Status::WT_NEW
            | git2::Status::WT_MODIFIED
            | git2::Status::WT_RENAMED
            | git2::Status::WT_TYPECHANGE,
    )
}

fn git_security_scan_contents(
    repo: &git2::Repository,
    repo_root: &Path,
    path: &str,
    status: git2::Status,
) -> (Vec<SecurityScanContent>, Vec<String>) {
    let mut contents = Vec::new();
    let mut skipped = Vec::new();
    if should_scan_index_status(status) {
        match git_index_content(repo, path) {
            Ok(Some(content)) => contents.push(SecurityScanContent {
                source: "index",
                content,
            }),
            Ok(None) => skipped.push(format!(
                "{path} (index): not scanned; binary, oversized, or missing from the index"
            )),
            Err(error) => skipped.push(format!("{path} (index): read failed: {error}")),
        }
    }

    if should_scan_worktree_status(status) {
        match git_workdir_content(repo_root, path) {
            Ok(Some(content)) => contents.push(SecurityScanContent {
                source: "worktree",
                content,
            }),
            Ok(None) => skipped.push(format!(
                "{path} (worktree): not scanned; binary, oversized, symlink, or not a regular file"
            )),
            Err(error) => skipped.push(format!("{path} (worktree): read failed: {error}")),
        }
    }

    (contents, skipped)
}

fn git_workdir_content(repo_root: &Path, path: &str) -> Result<Option<String>, String> {
    let workdir_path = repo_root.join(path);
    read_file_to_string_capped(&workdir_path, MAX_UNTRACKED_CONTENT_BYTES)
}

fn git_index_content(repo: &git2::Repository, path: &str) -> Result<Option<String>, String> {
    let index = repo.index().map_err(|e| e.to_string())?;
    let Some(entry) = index.get_path(Path::new(path), 0) else {
        return Ok(None);
    };
    let blob = repo.find_blob(entry.id).map_err(|e| e.to_string())?;
    if blob.size() > MAX_UNTRACKED_CONTENT_BYTES as usize {
        return Ok(None);
    }
    let Ok(content) = std::str::from_utf8(blob.content()) else {
        return Ok(None);
    };
    if content.contains('\0') {
        return Ok(None);
    }
    Ok(Some(content.to_string()))
}

fn read_file_to_string_capped(path: &Path, max_bytes: u64) -> Result<Option<String>, String> {
    let metadata = std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() > max_bytes {
        return Ok(None);
    }
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut content = String::new();
    let mut reader = std::io::Read::take(file, max_bytes);
    std::io::Read::read_to_string(&mut reader, &mut content).map_err(|e| e.to_string())?;
    if content.contains('\0') {
        return Ok(None);
    }
    Ok(Some(content))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct DiffStats {
    additions: usize,
    deletions: usize,
    uncovered: Vec<String>,
}

fn diff_stats(repo: &git2::Repository) -> Result<DiffStats, String> {
    let root = repo
        .workdir()
        .ok_or_else(|| "bare repository has no working tree".to_string())?;
    let staged_numstat = crate::worktrees::git::run_git(root, &["diff", "--cached", "--numstat"])
        .map_err(|error| format!("git diff --cached --numstat: {error}"))?;
    let unstaged_numstat = crate::worktrees::git::run_git(root, &["diff", "--numstat"])
        .map_err(|error| format!("git diff --numstat: {error}"))?;
    let untracked_listing =
        crate::worktrees::git::run_git(root, &["ls-files", "--others", "--exclude-standard"])
            .map_err(|error| format!("git ls-files --others: {error}"))?;
    let mut stats = DiffStats::default();
    accumulate_numstat(&staged_numstat, &mut stats.additions, &mut stats.deletions);
    accumulate_numstat(
        &unstaged_numstat,
        &mut stats.additions,
        &mut stats.deletions,
    );
    let mut untracked_paths = untracked_listing
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>();
    untracked_paths.sort_unstable();
    let untracked_total = untracked_paths.len();
    let mut untracked_unread = 0usize;
    for rel in untracked_paths.iter().take(MAX_PATH_EVIDENCE) {
        let path = root.join(rel);
        match read_file_to_string_capped(&path, MAX_UNTRACKED_CONTENT_BYTES) {
            Ok(Some(content)) => {
                stats.additions = stats.additions.saturating_add(content.lines().count());
            }
            Ok(None) | Err(_) => untracked_unread += 1,
        }
    }
    if untracked_unread > 0 {
        stats.uncovered.push(format!(
            "{untracked_unread} untracked files were not line-counted (binary, oversized, or unreadable)"
        ));
    }
    if untracked_total > MAX_PATH_EVIDENCE {
        stats.uncovered.push(format!(
            "{} of {untracked_total} untracked files were not line-counted (cap {MAX_PATH_EVIDENCE})",
            untracked_total - MAX_PATH_EVIDENCE
        ));
    }
    Ok(stats)
}

fn accumulate_numstat(output: &str, additions: &mut usize, deletions: &mut usize) {
    for line in output.lines() {
        let mut parts = line.split('\t');
        if let Some(value) = parts.next().and_then(|part| part.parse::<usize>().ok()) {
            *additions = additions.saturating_add(value);
        }
        if let Some(value) = parts.next().and_then(|part| part.parse::<usize>().ok()) {
            *deletions = deletions.saturating_add(value);
        }
    }
}

fn scan_security_findings(path: &str, content: &str, limit: usize) -> Vec<SecurityFinding> {
    scan_security_findings_from_source(path, "worktree", content, limit)
}

fn scan_security_findings_from_source(
    path: &str,
    source: &str,
    content: &str,
    limit: usize,
) -> Vec<SecurityFinding> {
    if limit == 0 {
        return Vec::new();
    }

    // Collect (kind, start, end) for every match across all patterns.
    // We then suppress `assigned_secret` matches that overlap with a more
    // specific pattern (github_token, gitlab_token, openai_key, bearer_token,
    // authorization_header) so generic catches don't duplicate or override
    // precise detections.
    let mut raw: Vec<(&'static str, usize, usize)> = Vec::new();
    for (kind, regex) in secret_patterns().iter() {
        for m in regex.find_iter(content) {
            raw.push((*kind, m.start(), m.end()));
        }
    }

    let mut suppressed_ranges: Vec<(usize, usize)> = Vec::new();
    for (kind, start, end) in &raw {
        if *kind != ASSIGNED_SECRET_KIND {
            suppressed_ranges.push((*start, *end));
        }
    }

    let mut findings = Vec::new();
    for (kind, start, end) in raw {
        if kind == ASSIGNED_SECRET_KIND
            && suppressed_ranges
                .iter()
                .any(|(s, e)| start < *e && end > *s)
        {
            continue;
        }
        if findings.len() >= limit {
            break;
        }
        findings.push(SecurityFinding {
            path: path.to_string(),
            source: source.to_string(),
            kind: kind.to_string(),
            preview: security_preview(content, start, end),
        });
    }
    findings
}

const ASSIGNED_SECRET_KIND: &str = "assigned_secret";

fn push_security_findings(
    findings: &mut Vec<SecurityFinding>,
    seen: &mut HashSet<(String, String, String, String)>,
    path: &str,
    source: &str,
    content: &str,
) {
    for finding in scan_security_findings_from_source(path, source, content, MAX_SECURITY_FINDINGS)
    {
        let key = (
            finding.path.clone(),
            finding.source.clone(),
            finding.kind.clone(),
            finding.preview.clone(),
        );
        if seen.insert(key) {
            findings.push(finding);
            if findings.len() >= MAX_SECURITY_FINDINGS {
                break;
            }
        }
    }
}

fn secret_patterns() -> &'static [(&'static str, Regex)] {
    static PATTERNS: OnceLock<Vec<(&'static str, Regex)>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        vec![
            (
                "bearer_token",
                Regex::new(r#"(?i)Bearer\s+[^\s"',]+"#).unwrap(),
            ),
            (
                "openai_key",
                Regex::new(r#"\bsk-[A-Za-z0-9]{8,}\b"#).unwrap(),
            ),
            (
                "github_token",
                Regex::new(r#"(?i)\bghp_[A-Za-z0-9]{10,}\b"#).unwrap(),
            ),
            (
                "gitlab_token",
                Regex::new(r#"(?i)\bglpat-[A-Za-z0-9_-]{10,}\b"#).unwrap(),
            ),
            (
                "assigned_secret",
                Regex::new(
                    r#"(?i)["']?\b(api[_-]?key|apikey|(?:access|refresh|id|client)[_-]?token|client[_-]?secret|private[_-]?key|password|secret|token)\b["']?\s*[:=]\s*["']?[^"'\s,;]{12,}"#,
                )
                .unwrap(),
            ),
            (
                "authorization_header",
                Regex::new(r#"(?i)["']?\bAuthorization\b["']?\s*[:=]\s*["']?[^"'\n,;]+"#).unwrap(),
            ),
        ]
    })
}

fn security_preview(content: &str, start: usize, end: usize) -> String {
    let line_start = content[..start].rfind('\n').map(|idx| idx + 1).unwrap_or(0);
    let line_end = content[end..]
        .find('\n')
        .map(|idx| end + idx)
        .unwrap_or(content.len());
    let line = &content[line_start..line_end];
    let secret_start = start.saturating_sub(line_start).min(line.len());
    let secret_end = end.saturating_sub(line_start).min(line.len());
    let mut masked = String::with_capacity(line.len());
    masked.push_str(&line[..secret_start]);
    masked.push_str("[REDACTED_SECRET]");
    masked.push_str(&line[secret_end..]);
    preview_text(&masked, 200)
}

fn diagnostic_security_findings(diagnostics: &[DiagnosticContext]) -> Vec<SecurityFinding> {
    diagnostics
        .iter()
        .rev()
        .take(MAX_DIAGNOSTIC_EVIDENCE)
        .flat_map(|diag| {
            let source = diag
                .source_file
                .as_deref()
                .or(diag.tool_name.as_deref())
                .unwrap_or("diagnostic");
            scan_security_findings(source, &diag.error_message, MAX_SECURITY_FINDINGS)
        })
        .take(MAX_SECURITY_FINDINGS)
        .collect()
}

fn security_test_fixture_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/").to_ascii_lowercase();
    let file = normalized.rsplit('/').next().unwrap_or_default();
    normalized.split('/').any(|part| {
        matches!(
            part,
            "test"
                | "tests"
                | "__tests__"
                | "__mocks__"
                | "fixtures"
                | "__fixtures__"
                | "e2e"
                | "testdata"
        )
    }) || file.starts_with("test_")
        || [".test.", "_test.", "_tests.", ".fixture.", "_fixture."]
            .iter()
            .any(|marker| file.contains(marker))
        || (matches!(
            file.rsplit('.').next(),
            Some("ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "py" | "rb" | "go" | "rs" | "kt")
        ) && [".spec.", "_spec."]
            .iter()
            .any(|marker| file.contains(marker)))
}

fn render_security_evidence(findings: &[SecurityFinding]) -> String {
    let mut lines = vec!["Redacted local security findings:".to_string()];
    let mut has_test_fixture = false;
    for finding in findings.iter().take(MAX_SECURITY_FINDINGS) {
        let include_source = finding.source != "worktree"
            || findings
                .iter()
                .any(|other| other.path == finding.path && other.source != finding.source);
        let source = if include_source {
            format!(" source={}", clean_evidence_value(&finding.source))
        } else {
            String::new()
        };
        let context = if security_test_fixture_path(&finding.path) {
            has_test_fixture = true;
            " context=test_fixture"
        } else {
            ""
        };
        lines.push(format!(
            "- path={}{} kind={}{} preview={}",
            clean_evidence_value(&finding.path),
            source,
            clean_evidence_value(&finding.kind),
            context,
            finding.preview
        ));
    }
    if has_test_fixture {
        lines.push("context=test_fixture only says the file is a test, spec or fixture. The path does not prove a value is a placeholder, so do not lower a finding's severity for it; say it is in test code and never quote the value.".to_string());
    }
    lines.join("\n")
}

fn dependency_manifest_evidence(
    git: Option<&LocalGitEvidence>,
    project_root: &Path,
) -> (DependencyManifestEvidence, WalkCount<()>) {
    let changed_manifests = git
        .map(|evidence| {
            evidence
                .changed_paths
                .iter()
                .filter(|path| classify_dependency_manifest(&path.path).is_some())
                .take(MAX_PATH_EVIDENCE)
                .cloned()
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let walk = count_dependency_manifests(project_root);
    let total_manifest_count = walk.value.values().copied().sum();
    (
        DependencyManifestEvidence {
            changed_manifests,
            manifest_counts: walk.value,
            total_manifest_count,
        },
        WalkCount {
            value: (),
            scanned: walk.scanned,
            stopped: walk.stopped,
        },
    )
}

fn dependency_findings(evidence: &DependencyManifestEvidence) -> Vec<String> {
    if !dependency_manifest_trigger(evidence) {
        return Vec::new();
    }
    let mut findings: Vec<String> = evidence
        .changed_manifests
        .iter()
        .map(|path| {
            format!(
                "dependency manifest {} is {}",
                clean_evidence_value(&path.path),
                clean_evidence_value(&path.status)
            )
        })
        .collect();
    if evidence.total_manifest_count >= 12 {
        findings.push(format!(
            "{} dependency manifests across {} ecosystems",
            evidence.total_manifest_count,
            evidence.manifest_counts.len()
        ));
    }
    findings
}

fn dependency_manifest_trigger(evidence: &DependencyManifestEvidence) -> bool {
    !evidence.changed_manifests.is_empty() || evidence.total_manifest_count >= 12
}

fn render_dependency_evidence(evidence: &DependencyManifestEvidence) -> String {
    let mut lines = vec![
        "Local dependency manifest evidence:".to_string(),
        format!("- total_manifest_count: {}", evidence.total_manifest_count),
        "- manifest_counts:".to_string(),
    ];
    for (kind, count) in &evidence.manifest_counts {
        lines.push(format!("  - {kind}: {count}"));
    }
    lines.push("- changed_manifests:".to_string());
    for path in &evidence.changed_manifests {
        lines.push(format!(
            "  - {} ({})",
            clean_evidence_value(&path.path),
            clean_evidence_value(&path.status)
        ));
    }
    lines.join("\n")
}

fn classify_dependency_manifest(path: &str) -> Option<&'static str> {
    let normalized = path.replace('\\', "/");
    let file = normalized.rsplit('/').next()?.to_ascii_lowercase();
    match file.as_str() {
        "package.json" | "package-lock.json" | "yarn.lock" | "pnpm-lock.yaml" | "bun.lockb" => {
            Some("javascript")
        }
        "cargo.toml" | "cargo.lock" => Some("rust"),
        "pyproject.toml" | "poetry.lock" | "pdm.lock" | "requirements.txt" | "pipfile"
        | "pipfile.lock" => Some("python"),
        "go.mod" | "go.sum" => Some("go"),
        "pom.xml" | "build.gradle" | "build.gradle.kts" | "gradle.lockfile" => Some("jvm"),
        "gemfile" | "gemfile.lock" => Some("ruby"),
        "composer.json" | "composer.lock" => Some("php"),
        "mix.exs" | "mix.lock" => Some("elixir"),
        "packages.config" | "paket.dependencies" | "paket.lock" => Some("dotnet"),
        _ => None,
    }
}

fn count_dependency_manifests(project_root: &Path) -> WalkCount<BTreeMap<String, usize>> {
    let mut counts = BTreeMap::new();
    let mut stack = vec![project_root.to_path_buf()];
    let mut scanned = 0usize;
    let mut unreadable_dirs = 0usize;
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            unreadable_dirs += 1;
            continue;
        };
        for entry in entries.flatten() {
            if scanned >= MAX_MANIFEST_WALK_FILES {
                return WalkCount {
                    value: counts,
                    scanned,
                    stopped: Some(format!(
                        "manifest walk stopped after {MAX_MANIFEST_WALK_FILES} files; remaining directories were not counted"
                    )),
                };
            }
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let Ok(metadata) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata.file_type().is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                if should_skip_dir(&name) {
                    continue;
                }
                stack.push(path);
                continue;
            }
            if !metadata.is_file() {
                continue;
            }
            scanned += 1;
            let Ok(rel) = path.strip_prefix(project_root) else {
                continue;
            };
            if let Some(kind) = classify_dependency_manifest(&rel.to_string_lossy()) {
                *counts.entry(kind.to_string()).or_insert(0) += 1;
            }
        }
    }
    WalkCount {
        value: counts,
        scanned,
        stopped: (unreadable_dirs > 0).then(|| {
            format!("{unreadable_dirs} directories could not be read during the manifest walk")
        }),
    }
}

fn docs_evidence(
    git: Option<&LocalGitEvidence>,
    project_root: &Path,
) -> (DocsEvidence, WalkCount<()>) {
    let changed_paths = git
        .map(|evidence| evidence.changed_paths.as_slice())
        .unwrap_or_default();
    let changed_code_paths = changed_paths
        .iter()
        .filter(|path| is_code_path(&path.path))
        .take(MAX_PATH_EVIDENCE)
        .cloned()
        .collect();
    let changed_doc_paths = changed_paths
        .iter()
        .filter(|path| is_docs_path(&path.path))
        .take(MAX_PATH_EVIDENCE)
        .cloned()
        .collect();
    let walk = count_docs_files(project_root);
    (
        DocsEvidence {
            changed_code_paths,
            changed_doc_paths,
            has_readme: has_root_file_case_insensitive(project_root, "readme"),
            has_agents: project_root.join("AGENTS.md").exists(),
            docs_file_count: walk.value,
        },
        WalkCount {
            value: (),
            scanned: walk.scanned,
            stopped: walk.stopped,
        },
    )
}

fn docs_findings(evidence: &DocsEvidence) -> Vec<String> {
    if !docs_trigger(evidence) {
        return Vec::new();
    }
    let mut findings = Vec::new();
    if !evidence.changed_code_paths.is_empty() && evidence.changed_doc_paths.is_empty() {
        findings.push(format!(
            "{} changed code paths with no changed documentation path",
            evidence.changed_code_paths.len()
        ));
    }
    if !evidence.has_readme {
        findings.push("no README at the project root".to_string());
    }
    if !evidence.has_agents {
        findings.push("no AGENTS.md at the project root".to_string());
    }
    if evidence.docs_file_count == 0 {
        findings.push("no documentation files found in the walked tree".to_string());
    }
    findings
}

fn docs_trigger(evidence: &DocsEvidence) -> bool {
    (!evidence.changed_code_paths.is_empty() && evidence.changed_doc_paths.is_empty())
        || !evidence.has_readme
        || !evidence.has_agents
        || evidence.docs_file_count == 0
}

fn render_docs_evidence(evidence: &DocsEvidence) -> String {
    let mut lines = vec![
        "Docs signal:".to_string(),
        format!("- has_readme: {}", evidence.has_readme),
        format!("- has_agents: {}", evidence.has_agents),
        format!("- docs_file_count: {}", evidence.docs_file_count),
        format!(
            "- changed_code_path_count: {}",
            evidence.changed_code_paths.len()
        ),
        format!(
            "- changed_doc_path_count: {}",
            evidence.changed_doc_paths.len()
        ),
        "- changed_code_paths:".to_string(),
    ];
    for path in &evidence.changed_code_paths {
        lines.push(format!(
            "  - {} ({})",
            clean_evidence_value(&path.path),
            clean_evidence_value(&path.status)
        ));
    }
    lines.push("- changed_doc_paths:".to_string());
    for path in &evidence.changed_doc_paths {
        lines.push(format!(
            "  - {} ({})",
            clean_evidence_value(&path.path),
            clean_evidence_value(&path.status)
        ));
    }
    lines.join("\n")
}

fn is_docs_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/").to_ascii_lowercase();
    let file = normalized.rsplit('/').next().unwrap_or(normalized.as_str());
    normalized.starts_with("docs/")
        || normalized.contains("/docs/")
        || file.starts_with("readme")
        || file.starts_with("changelog")
        || file == "agents.md"
        || file.ends_with(".md")
        || file.ends_with(".mdx")
        || file.ends_with(".rst")
        || file.ends_with(".adoc")
}

fn is_code_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/").to_ascii_lowercase();
    if is_docs_path(&normalized) || normalized.starts_with(".refact/") {
        return false;
    }
    let Some(file) = normalized.rsplit('/').next() else {
        return false;
    };
    if classify_dependency_manifest(file).is_some() {
        return false;
    }
    matches!(
        file.rsplit('.').next().unwrap_or_default(),
        "rs" | "ts"
            | "tsx"
            | "js"
            | "jsx"
            | "py"
            | "go"
            | "java"
            | "kt"
            | "kts"
            | "cpp"
            | "cc"
            | "c"
            | "h"
            | "hpp"
            | "cs"
            | "php"
            | "rb"
            | "swift"
            | "scala"
            | "sql"
            | "yaml"
            | "yml"
            | "toml"
    )
}

fn count_docs_files(project_root: &Path) -> WalkCount<usize> {
    let mut count = 0;
    let mut stack = vec![project_root.to_path_buf()];
    let mut scanned = 0usize;
    let mut unreadable_dirs = 0usize;
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            unreadable_dirs += 1;
            continue;
        };
        for entry in entries.flatten() {
            if scanned >= MAX_MANIFEST_WALK_FILES {
                return WalkCount {
                    value: count,
                    scanned,
                    stopped: Some(format!(
                        "docs walk stopped after {MAX_MANIFEST_WALK_FILES} files; remaining directories were not counted"
                    )),
                };
            }
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let Ok(metadata) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata.file_type().is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                if should_skip_dir(&name) {
                    continue;
                }
                stack.push(path);
                continue;
            }
            if !metadata.is_file() {
                continue;
            }
            scanned += 1;
            let Ok(rel) = path.strip_prefix(project_root) else {
                continue;
            };
            if is_docs_path(&rel.to_string_lossy()) {
                count += 1;
            }
        }
    }
    WalkCount {
        value: count,
        scanned,
        stopped: (unreadable_dirs > 0).then(|| {
            format!("{unreadable_dirs} directories could not be read during the docs walk")
        }),
    }
}

fn should_skip_dir(name: &str) -> bool {
    matches!(
        name,
        ".git" | "target" | "node_modules" | "vendor" | "dist" | "build" | ".next" | ".cache"
    )
}

fn architecture_evidence(git: &LocalGitEvidence) -> ArchitectureEvidence {
    let relevant_paths: Vec<PathStatus> = git
        .changed_paths
        .iter()
        .filter(|path| is_code_path(&path.path) || is_docs_path(&path.path))
        .cloned()
        .collect();
    let path_groups = architecture_groups(&relevant_paths);
    ArchitectureEvidence {
        changed_file_count: relevant_paths.len(),
        additions: git.additions,
        deletions: git.deletions,
        path_groups,
    }
}

fn architecture_findings(evidence: &ArchitectureEvidence) -> Vec<String> {
    if !architecture_trigger(evidence) {
        return Vec::new();
    }
    let mut findings = vec![format!(
        "{} changed code/docs files, +{} / -{} lines",
        evidence.changed_file_count, evidence.additions, evidence.deletions
    )];
    for group in evidence.path_groups.iter().take(5) {
        findings.push(format!(
            "{}: {} files",
            clean_evidence_value(&group.group),
            group.count
        ));
    }
    findings
}

fn architecture_trigger(evidence: &ArchitectureEvidence) -> bool {
    let total_lines = evidence.additions + evidence.deletions;
    let largest_group = evidence
        .path_groups
        .iter()
        .map(|group| group.count)
        .max()
        .unwrap_or(0);
    largest_group >= 8
        || evidence.path_groups.len() >= 5 && evidence.changed_file_count >= 12
        || total_lines >= 700
        || evidence.changed_file_count >= 25
}

fn architecture_groups(paths: &[PathStatus]) -> Vec<PathGroup> {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for path in paths {
        let group = architecture_group_for_path(&path.path);
        *counts.entry(group).or_insert(0) += 1;
    }
    let mut groups: Vec<PathGroup> = counts
        .into_iter()
        .map(|(group, count)| PathGroup {
            group,
            count,
        })
        .collect();
    groups.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.group.cmp(&b.group)));
    groups.truncate(10);
    groups
}

fn architecture_group_for_path(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    let mut parts = normalized.split('/').filter(|part| !part.is_empty());
    match (parts.next(), parts.next()) {
        (Some("src"), Some(next)) => format!("src/{next}"),
        (Some("refact-agent"), Some(next)) => format!("refact-agent/{next}"),
        (Some("extra"), Some(next)) => format!("extra/{next}"),
        (Some("crates"), Some(next)) => format!("crates/{next}"),
        (Some(first), _) => first.to_string(),
        _ => "root".to_string(),
    }
}

fn render_architecture_evidence(evidence: &ArchitectureEvidence) -> String {
    let mut lines = vec![
        "Architecture drift signal:".to_string(),
        format!("- changed_file_count: {}", evidence.changed_file_count),
        format!("- additions: {}", evidence.additions),
        format!("- deletions: {}", evidence.deletions),
        "- path_groups:".to_string(),
    ];
    for group in &evidence.path_groups {
        lines.push(format!(
            "  - {}: {} files",
            clean_evidence_value(&group.group),
            group.count
        ));
    }
    lines.join("\n")
}

fn clean_evidence_value(value: &str) -> String {
    preview_text(value, 240)
}

fn preview_text(value: &str, max_chars: usize) -> String {
    let single_line = value.split_whitespace().collect::<Vec<_>>().join(" ");
    redact_and_cap_text(&single_line, max_chars)
}

#[async_trait::async_trait]
impl BuddyJob for ErrorDetectiveJob {
    fn id(&self) -> &str {
        ERROR_DETECTIVE_WORKFLOW_ID
    }

    fn cooldown_seconds(&self) -> u64 {
        error_detective_definition().cooldown_seconds
    }

    fn priority(&self) -> u32 {
        error_detective_definition().scheduler_priority
    }

    async fn should_run(&self, _gcx: AppState, ctx: &BuddyJobContext) -> bool {
        let Some(evidence) = diagnostic_evidence(ctx) else {
            return false;
        };
        let spec = build_autonomous_job_spec(
            error_detective_definition(),
            render_diagnostic_evidence(&evidence),
        );
        let stable = signal_hash([
            spec.workflow_id.as_str(),
            stable_diagnostic_signal(&evidence).as_str(),
        ]);
        let spec = spec.with_signal_hash(stable);
        !same_signal_or_failed_backoff(
            ctx,
            &spec.signal_hash,
            error_detective_definition().cooldown_seconds,
        )
    }

    async fn execute(&self, gcx: AppState, ctx: BuddyJobContext) -> BuddyJobResult {
        let Some(evidence) = diagnostic_evidence(&ctx) else {
            return BuddyJobResult::default();
        };
        let spec = build_autonomous_job_spec(
            error_detective_definition(),
            render_diagnostic_evidence(&evidence),
        );
        let stable = signal_hash([
            spec.workflow_id.as_str(),
            stable_diagnostic_signal(&evidence).as_str(),
        ]);
        let spec = spec.with_signal_hash(stable);
        execute_built_autonomous_job(gcx, &ctx, error_detective_definition(), spec).await
    }
}

#[async_trait::async_trait]
impl BuddyJob for SecurityWhispererJob {
    fn id(&self) -> &str {
        SECURITY_WHISPERER_WORKFLOW_ID
    }

    fn cooldown_seconds(&self) -> u64 {
        security_whisperer_definition().cooldown_seconds
    }

    fn priority(&self) -> u32 {
        security_whisperer_definition().scheduler_priority
    }

    async fn should_run(&self, _gcx: AppState, ctx: &BuddyJobContext) -> bool {
        ctx.pulse.git.uncommitted_files > 0
            || ctx.pulse.git.diff_lines_4h > 0
            || !diagnostic_security_findings(&ctx.recent_diagnostics).is_empty()
    }

    async fn execute(&self, gcx: AppState, ctx: BuddyJobContext) -> BuddyJobResult {
        let git = observe_local_git_task(
            ctx.project_root.clone(),
            true,
            SECURITY_WHISPERER_WORKFLOW_ID,
        )
        .await;
        let mut findings = git
            .evidence()
            .map(|evidence| evidence.security_findings.clone())
            .unwrap_or_default();
        let diagnostic_findings = diagnostic_security_findings(&ctx.recent_diagnostics);
        findings.extend(diagnostic_findings.iter().cloned());
        let total = findings.len();
        findings.truncate(MAX_SECURITY_FINDINGS);
        let mut extra_uncovered = Vec::new();
        if total > MAX_SECURITY_FINDINGS {
            extra_uncovered.push(format!(
                "{} findings beyond the {MAX_SECURITY_FINDINGS} retained were dropped",
                total - MAX_SECURITY_FINDINGS
            ));
        }
        let scope = format!(
            "Secret-pattern scan of staged and working-tree contents of every changed path under {} (text files up to {} bytes), plus {} recent diagnostics",
            ctx.project_root.display(),
            MAX_UNTRACKED_CONTENT_BYTES,
            ctx.recent_diagnostics.len()
        );
        let mut check = git_source_check(
            SECURITY_WHISPERER_WORKFLOW_ID,
            scope,
            &git,
            &[format!("diagnostic-findings:{}", diagnostic_findings.len())],
            extra_uncovered,
            findings
                .iter()
                .map(|finding| {
                    format!(
                        "{} ({}): {} {}",
                        clean_evidence_value(&finding.path),
                        clean_evidence_value(&finding.source),
                        clean_evidence_value(&finding.kind),
                        finding.preview
                    )
                })
                .collect(),
        );
        // Diagnostics are read even when git is not; keep them on a failed read, clearly
        // labelled by `SourceCheck` as pre-failure findings, but never on an absent source.
        if matches!(
            check.completion,
            crate::buddy::workflow_deliverables::SourceCompletion::NotApplicable { .. }
        ) && !diagnostic_findings.is_empty()
        {
            check.completion = crate::buddy::workflow_deliverables::SourceCompletion::Partial {
                uncovered: "no git repository; only recent diagnostics were scanned".to_string(),
            };
            check.findings = diagnostic_findings
                .iter()
                .map(|finding| {
                    format!(
                        "{} ({}): {} {}",
                        clean_evidence_value(&finding.path),
                        clean_evidence_value(&finding.source),
                        clean_evidence_value(&finding.kind),
                        finding.preview
                    )
                })
                .collect();
        }
        execute_source_check_job(
            gcx,
            &ctx,
            security_whisperer_definition(),
            check,
            render_security_evidence(&findings),
        )
        .await
    }
}

#[async_trait::async_trait]
impl BuddyJob for SetupCoachJob {
    fn id(&self) -> &str {
        SETUP_COACH_WORKFLOW_ID
    }

    fn cooldown_seconds(&self) -> u64 {
        setup_coach_definition().cooldown_seconds
    }

    fn priority(&self) -> u32 {
        setup_coach_definition().scheduler_priority
    }

    async fn should_run(&self, _gcx: AppState, ctx: &BuddyJobContext) -> bool {
        let Some(evidence) = setup_evidence(&ctx.project_root) else {
            return false;
        };
        let spec = build_autonomous_job_spec(setup_coach_definition(), evidence);
        !same_signal_or_failed_backoff(
            ctx,
            &spec.signal_hash,
            setup_coach_definition().cooldown_seconds,
        )
    }

    async fn execute(&self, gcx: AppState, ctx: BuddyJobContext) -> BuddyJobResult {
        let Some(evidence) = setup_evidence(&ctx.project_root) else {
            return BuddyJobResult::default();
        };
        execute_autonomous_job(gcx, &ctx, setup_coach_definition(), evidence).await
    }
}

#[async_trait::async_trait]
impl BuddyJob for DependencyRadarJob {
    fn id(&self) -> &str {
        DEPENDENCY_RADAR_WORKFLOW_ID
    }

    fn cooldown_seconds(&self) -> u64 {
        dependency_radar_definition().cooldown_seconds
    }

    fn priority(&self) -> u32 {
        dependency_radar_definition().scheduler_priority
    }

    async fn should_run(&self, _gcx: AppState, ctx: &BuddyJobContext) -> bool {
        ctx.pulse.git.uncommitted_files > 0 || ctx.pulse.git.diff_lines_4h > 0
    }

    async fn execute(&self, gcx: AppState, ctx: BuddyJobContext) -> BuddyJobResult {
        let root = ctx.project_root.clone();
        let (git, evidence, walk) = match tokio::task::spawn_blocking(move || {
            let git = observe_local_git(&root, false);
            let (evidence, walk) = dependency_manifest_evidence(git.evidence(), &root);
            (git, evidence, walk)
        })
        .await
        {
            Ok(observed) => observed,
            Err(err) => {
                let git =
                    LocalGitObservation::from_scan_task(Err(err), DEPENDENCY_RADAR_WORKFLOW_ID);
                (
                    git,
                    DependencyManifestEvidence::default(),
                    WalkCount::default(),
                )
            }
        };
        let scope = format!(
            "Changed dependency manifest paths from git status plus a manifest walk of {} ({} files visited, cap {MAX_MANIFEST_WALK_FILES}); no package registry data",
            ctx.project_root.display(),
            walk.scanned
        );
        let check = git_source_check(
            DEPENDENCY_RADAR_WORKFLOW_ID,
            scope,
            &git,
            &[format!("manifests:{}", evidence.total_manifest_count)],
            walk.stopped.into_iter().collect(),
            dependency_findings(&evidence),
        );
        execute_source_check_job(
            gcx,
            &ctx,
            dependency_radar_definition(),
            check,
            render_dependency_evidence(&evidence),
        )
        .await
    }
}

#[async_trait::async_trait]
impl BuddyJob for DocsGardenerJob {
    fn id(&self) -> &str {
        DOCS_GARDENER_WORKFLOW_ID
    }

    fn cooldown_seconds(&self) -> u64 {
        docs_gardener_definition().cooldown_seconds
    }

    fn priority(&self) -> u32 {
        docs_gardener_definition().scheduler_priority
    }

    async fn should_run(&self, _gcx: AppState, ctx: &BuddyJobContext) -> bool {
        ctx.pulse.git.uncommitted_files > 0 || ctx.pulse.git.diff_lines_4h > 0
    }

    async fn execute(&self, gcx: AppState, ctx: BuddyJobContext) -> BuddyJobResult {
        let root = ctx.project_root.clone();
        let (git, evidence, walk) = match tokio::task::spawn_blocking(move || {
            let git = observe_local_git(&root, false);
            let (evidence, walk) = docs_evidence(git.evidence(), &root);
            (git, evidence, walk)
        })
        .await
        {
            Ok(observed) => observed,
            Err(err) => {
                let git = LocalGitObservation::from_scan_task(Err(err), DOCS_GARDENER_WORKFLOW_ID);
                (git, DocsEvidence::default(), WalkCount::default())
            }
        };
        let scope = format!(
            "Changed code and documentation paths from git status, README/AGENTS.md presence at {}, and a docs walk ({} files visited, cap {MAX_MANIFEST_WALK_FILES})",
            ctx.project_root.display(),
            walk.scanned
        );
        let check = git_source_check(
            DOCS_GARDENER_WORKFLOW_ID,
            scope,
            &git,
            &[format!(
                "readme:{} agents:{} docs:{}",
                evidence.has_readme, evidence.has_agents, evidence.docs_file_count
            )],
            walk.stopped.into_iter().collect(),
            docs_findings(&evidence),
        );
        execute_source_check_job(
            gcx,
            &ctx,
            docs_gardener_definition(),
            check,
            render_docs_evidence(&evidence),
        )
        .await
    }
}

#[async_trait::async_trait]
impl BuddyJob for ArchitectureDriftWatcherJob {
    fn id(&self) -> &str {
        ARCHITECTURE_DRIFT_WORKFLOW_ID
    }

    fn cooldown_seconds(&self) -> u64 {
        architecture_drift_definition().cooldown_seconds
    }

    fn priority(&self) -> u32 {
        architecture_drift_definition().scheduler_priority
    }

    async fn should_run(&self, _gcx: AppState, ctx: &BuddyJobContext) -> bool {
        ctx.pulse.git.uncommitted_files > 0 || ctx.pulse.git.diff_lines_4h > 0
    }

    async fn execute(&self, gcx: AppState, ctx: BuddyJobContext) -> BuddyJobResult {
        let git = observe_local_git_task(
            ctx.project_root.clone(),
            false,
            ARCHITECTURE_DRIFT_WORKFLOW_ID,
        )
        .await;
        let evidence = git
            .evidence()
            .map(architecture_evidence)
            .unwrap_or_default();
        let scope = format!(
            "Changed code/docs paths from git status grouped by top-level subsystem, with staged, unstaged, and untracked line counts under {}",
            ctx.project_root.display()
        );
        let check = git_source_check(
            ARCHITECTURE_DRIFT_WORKFLOW_ID,
            scope,
            &git,
            &[],
            Vec::new(),
            architecture_findings(&evidence),
        );
        execute_source_check_job(
            gcx,
            &ctx,
            architecture_drift_definition(),
            check,
            render_architecture_evidence(&evidence),
        )
        .await
    }
}

#[cfg(test)]
fn dependency_radar_check_for(
    git: &LocalGitObservation,
    evidence: &DependencyManifestEvidence,
) -> crate::buddy::workflow_deliverables::SourceCheck {
    git_source_check(
        DEPENDENCY_RADAR_WORKFLOW_ID,
        "test manifest scope".to_string(),
        git,
        &[format!("manifests:{}", evidence.total_manifest_count)],
        Vec::new(),
        dependency_findings(evidence),
    )
}

#[cfg(test)]
async fn execute_dependency_radar_with_evidence(
    gcx: AppState,
    ctx: &BuddyJobContext,
    evidence: DependencyManifestEvidence,
) -> BuddyJobResult {
    let git = LocalGitObservation::Observed(LocalGitEvidence {
        head: "test-head".to_string(),
        ..Default::default()
    });
    execute_source_check_job(
        gcx,
        ctx,
        dependency_radar_definition(),
        dependency_radar_check_for(&git, &evidence),
        render_dependency_evidence(&evidence),
    )
    .await
}

#[cfg(test)]
mod tests {
    mod workflow_migration {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/buddy/tests/workflow_migration.rs"
        ));
    }

    use super::*;

    use crate::buddy::scheduler::BuddyJobContext;
    use crate::buddy::settings::{save_settings, BuddySettings};
    use crate::buddy::types::{BuddyFact, BuddyJobState, BuddyOnboarding, BuddyPetState, BuddyPulse};

    #[test]
    fn report_attempt_failed_unknown_and_notification_only_are_not_reports() {
        let call: ChatMessage = serde_json::from_value(serde_json::json!({
            "role": "assistant", "content": "", "tool_calls": [{
                "id": "report-call", "type": "function",
                "function": {"name": "buddy_runtime_event", "arguments": "{}"}
            }]
        }))
        .unwrap();
        for failed in [Some(true), None, Some(false)] {
            let mut answer = ChatMessage::new("tool".into(), "Runtime event enqueued".into());
            answer.tool_call_id = "report-call".into();
            answer.tool_failed = failed;
            let messages = vec![call.clone(), answer];
            assert!(!autonomous_subchat_successful(&messages));
        }
        let report = ChatMessage::new("assistant".into(), "Observed scope: manifests. Findings: one missing lockfile. Uncertainty: dependencies were not fetched. Next check: review locally.".into());
        assert!(autonomous_subchat_successful(&[report]));
        let mut commentary = call.clone();
        commentary.content =
            ChatMessage::new("assistant".into(), "I'll inspect the manifests".into()).content;
        assert!(!autonomous_subchat_successful(&[commentary.clone()]));
        let mut answer = ChatMessage::new("tool".into(), "Read manifests".into());
        answer.tool_call_id = commentary.tool_calls.as_ref().unwrap()[0].id.clone();
        answer.tool_failed = Some(false);
        assert!(!autonomous_subchat_successful(&[
            commentary.clone(),
            answer.clone(),
        ]));
        assert!(autonomous_subchat_successful(&[
            commentary,
            answer,
            ChatMessage::new("assistant".into(), "Manifest inspection complete".into()),
        ]));
        assert!(!autonomous_subchat_successful(&[ChatMessage::new(
            "assistant".into(),
            "  ".into()
        )]));
    }

    #[test]
    fn report_cut_by_output_limit_is_not_a_saved_assessment() {
        let assistant = |text: &str, finish_reason: &str| {
            let mut message = ChatMessage::new("assistant".into(), text.into());
            message.finish_reason = Some(finish_reason.into());
            message
        };
        for finish_reason in ["length", "max_tokens", "max_output_tokens"] {
            let cut = assistant("I", finish_reason);
            let trailing = [
                vec![cut.clone()],
                vec![
                    cut.clone(),
                    ChatMessage::new("error".into(), "stream ended".into()),
                ],
                vec![
                    cut.clone(),
                    ChatMessage::new("event".into(), "usage".into()),
                ],
            ];
            for messages in trailing {
                assert!(final_reply_truncated(&messages), "{finish_reason}");
                assert!(!autonomous_subchat_successful(&messages), "{finish_reason}");
            }
        }
        let complete = assistant(
            "Diagnostic assessment: provider quota exhausted; retry after reset.",
            "stop",
        );
        assert!(!final_reply_truncated(&[complete.clone()]));
        assert!(autonomous_subchat_successful(&[complete.clone()]));
        let mut answer = ChatMessage::new("tool".into(), "Read manifests".into());
        answer.tool_call_id = "call".into();
        assert!(!final_reply_truncated(&[assistant("I", "length"), answer]));

        let observation = ran_observation(
            &crate::subchat::SubchatResult {
                messages: vec![assistant("I", "length")],
                metering: Default::default(),
                chat_id: Some("run".into()),
                aborted: false,
            },
            false,
        );
        assert!(!observation.successful);
        assert_eq!(
            WorkflowFailureCategory::classify(observation.error.as_deref().unwrap()),
            WorkflowFailureCategory::Unknown
        );
    }

    #[test]
    fn workflow_runs_are_bound_unattended_with_a_forced_final_answer() {
        let mut spec = AutonomousBuddyChatSpec::new(
            "buddy_daily_digest",
            "Daily Digest",
            "Summarize",
            "evidence",
        );
        spec.project_root = "/repo".into();
        let mut config = crate::subchat::test_support::minimal_config("run", "root");
        let stop = bind_workflow_subchat(&mut config, &spec);
        assert!(std::sync::Arc::ptr_eq(
            config.abort_flag.as_ref().unwrap(),
            &stop.abort
        ));
        stop.cancel.cancel();
        assert!(config.abort_token.as_ref().unwrap().is_cancelled());
        assert!(config.soft_abort);
        assert!(config.final_step_force_answer);
        assert!(config.autonomous_no_confirm);
        assert_eq!(config.mode, "buddy");
        let meta = config.buddy_meta.as_ref().unwrap();
        assert_eq!(meta.buddy_chat_kind, "system");
        assert_eq!(meta.workflow_id.as_deref(), Some("buddy_daily_digest"));
        assert_eq!(meta.source_project.as_deref(), Some("/repo"));
        let thread = crate::chat::types::ThreadParams {
            buddy_meta: config.buddy_meta.clone(),
            ..Default::default()
        };
        assert!(!crate::chat::companion::is_companion(&thread));
        assert!(crate::chat::companion::is_buddy_background_run(&thread));
    }

    #[tokio::test(start_paused = true)]
    async fn workflow_runs_are_stopped_at_their_time_limit() {
        let stop = || WorkflowRunStop {
            abort: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            cancel: tokio_util::sync::CancellationToken::new(),
        };
        let limit = std::time::Duration::from_secs(60);

        let quick = stop();
        let (result, timed_out) =
            within_run_time_limit(async { Ok::<_, String>("report") }, limit, &quick).await;
        assert_eq!((result, timed_out), (Ok("report"), false));
        assert!(!quick.abort.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!quick.cancel.is_cancelled());

        let stuck = stop();
        let token = stuck.cancel.clone();
        let (result, timed_out) = within_run_time_limit(
            async move {
                token.cancelled().await;
                Ok::<_, String>("stopped")
            },
            limit,
            &stuck,
        )
        .await;
        assert_eq!((result, timed_out), (Ok("stopped"), true));
        assert!(stuck.abort.load(std::sync::atomic::Ordering::SeqCst));

        let deaf = stop();
        let started = tokio::time::Instant::now();
        let (result, timed_out) =
            within_run_time_limit(std::future::pending::<Result<(), String>>(), limit, &deaf).await;
        assert!(timed_out);
        assert!(result.unwrap_err().contains("did not stop"));
        assert_eq!(started.elapsed(), limit + AUTONOMOUS_RUN_STOP_GRACE);
    }

    #[test]
    fn time_limit_stops_are_failures_not_cancellations() {
        use crate::buddy::outcome_runtime::WorkflowTerminal;
        let spec = AutonomousBuddyChatSpec::new(
            "buddy_daily_digest",
            "Daily Digest",
            "Summarize",
            "evidence",
        );
        let terminal = |observation: &AutonomousRunObservation| {
            autonomous_finalization(&spec, observation)
                .unwrap()
                .terminal
        };
        let partial = crate::subchat::SubchatResult {
            messages: vec![ChatMessage::new(
                "assistant".into(),
                "Partial digest".into(),
            )],
            metering: Default::default(),
            chat_id: Some("run".into()),
            aborted: true,
        };

        let time_limit = WorkflowTerminal::Failed {
            failure_class: Some("time_limit".into()),
        };
        let stopped = ran_observation(&partial, true);
        assert_eq!(stopped.error, Some(run_time_limit_error()));
        assert!(!stopped.aborted && !stopped.successful);
        let finalization = autonomous_finalization(&spec, &stopped).unwrap();
        assert_eq!(finalization.terminal, time_limit);
        assert_eq!(finalization.evidence_chat_id.as_deref(), Some("run"));
        assert!(finalization.report.contains("Partial digest"));
        assert!(
            finalization
                .report
                .contains("did not produce a complete report.\n\nError: "),
            "{}",
            finalization.report
        );

        for error in [
            "Aborted",
            "autonomous buddy run did not stop after its time limit",
        ] {
            let failed = failed_run_observation(error.into(), true);
            assert_eq!(failed.error, Some(run_time_limit_error()), "{error}");
            assert_eq!(terminal(&failed), time_limit, "{error}");
        }

        let cancelled = ran_observation(&partial, false);
        assert!(cancelled.aborted);
        assert!(matches!(
            terminal(&cancelled),
            WorkflowTerminal::Cancelled { .. }
        ));
        let user_abort = failed_run_observation("Aborted".into(), false);
        assert!(matches!(
            terminal(&user_abort),
            WorkflowTerminal::Cancelled { .. }
        ));
    }

    #[test]
    fn workflow_completion_activity_has_fixed_wording() {
        let spec = build_spec(
            MODEL_COST_OPTIMIZER_WORKFLOW_ID,
            AutonomousEvidence {
                prompt: "Review model usage".into(),
                evidence: "usage".into(),
            },
        );
        let activity = autonomous_activity(&spec, "chat-1", "Pixel");
        assert_eq!(activity.title, format!("{} report saved", spec.title));
        assert_eq!(
            activity.description,
            format!(
                "Pixel saved an autonomous {} report in chat chat-1.",
                spec.badge
            )
        );
        assert_eq!(activity.chat_id.as_deref(), Some("chat-1"));
    }

    #[test]
    fn only_proven_custody_loss_is_superseded_not_busy_or_provider_failures() {
        let ctx = context_with_last_result(None);
        let spec = AutonomousBuddyChatSpec::new(
            MEMORY_GARDENER_WORKFLOW_ID,
            "Memory",
            "Prompt",
            "Evidence",
        );
        for (error, expected) in [
            ("Runner no longer owns the current session", "superseded"),
            (
                "Runner no longer owns the current session; retain its history and checkout",
                "superseded",
            ),
            ("Runner session busy; retain progress", "failed"),
            (
                "Provider error: Runner no longer owns the current session",
                "failed",
            ),
        ] {
            let result = autonomous_failure_result(&ctx, &spec, error.into());
            let last = parse_last_autonomous_result(result.last_result.as_deref()).unwrap();
            assert_eq!(last.status.as_deref(), Some(expected));
            let observation = AutonomousRunObservation::failed(error.into());
            let finalization = autonomous_finalization(&spec, &observation).unwrap();
            assert_eq!(
                matches!(
                    finalization.terminal,
                    crate::buddy::outcome_runtime::WorkflowTerminal::Cancelled { .. }
                ),
                expected == "superseded"
            );
        }
    }

    #[test]
    fn blocked_preflight_is_quiet_until_configuration_changes() {
        let spec = AutonomousBuddyChatSpec::new(
            MEMORY_GARDENER_WORKFLOW_ID,
            "Memory",
            "Prompt",
            "Evidence",
        );
        let ctx = context_with_last_result(None);
        let first = preflight_blocked_result(
            &ctx,
            &spec,
            "caps-a".into(),
            "Model unavailable token=secret123".into(),
        );
        let last = parse_last_autonomous_result(first.last_result.as_deref()).unwrap();
        assert_eq!(last.status.as_deref(), Some("blocked"));
        assert!(first.workflow_failure.is_some());
        assert!(!first.workflow_failure.unwrap().detail.contains("secret123"));
        let ctx = context_with_last_result(first.last_result);
        assert!(!same_signal_or_failed_backoff(&ctx, &spec.signal_hash, 300));
        let repeated =
            preflight_blocked_result(&ctx, &spec, "caps-a".into(), "Model unavailable".into());
        assert_eq!(repeated.last_result, ctx.job_state.last_result);
        assert!(repeated.workflow_failure.is_none());
        let changed =
            preflight_blocked_result(&ctx, &spec, "caps-b".into(), "Model unavailable".into());
        assert!(changed.workflow_failure.is_some());
        assert_ne!(changed.last_result, ctx.job_state.last_result);
    }

    #[tokio::test]
    async fn unavailable_configured_model_blocks_before_chat_spawn_without_fallback() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let scope = crate::yaml_configs::mode_scope::ModeScope::Global;
        crate::yaml_configs::customization_registry::get_project_registry_for_root(
            gcx.clone(),
            None,
            false,
        )
        .await
        .unwrap();
        let registry = crate::yaml_configs::mode_scope::committed_registry(&gcx, &scope)
            .await
            .unwrap();
        assert!(registry.subagents.contains_key(MEMORY_GARDENER_WORKFLOW_ID));
        let app = AppState::from_gcx(gcx).await;
        let mut caps = crate::caps::CodeAssistantCaps::default();
        caps.defaults.chat_buddy_model = "private/missing".into();
        caps.defaults.chat_light_model = "private/missing".into();
        caps.defaults.chat_default_model = "other/available".into();
        let mut alternate = crate::caps::ChatModelRecord::default();
        alternate.base.id = "other/available".into();
        alternate.base.endpoint = "https://alternate.invalid/v1/chat/completions".into();
        alternate.supports_tools = true;
        caps.chat_models
            .insert(alternate.base.id.clone(), std::sync::Arc::new(alternate));
        {
            // Keep the isolated fixture from refreshing its deliberately missing
            // model out of local provider configuration during preflight.
            crate::global_context::tests::install_stamped_caps(
                &app.gcx,
                std::sync::Arc::new(caps),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs()
                    .saturating_add(60),
            )
            .await;
        }
        let spec = AutonomousBuddyChatSpec::new(
            MEMORY_GARDENER_WORKFLOW_ID,
            "Memory",
            "Prompt",
            "Evidence",
        );
        let error = autonomous_model_preflight(&app, &spec.workflow_id)
            .await
            .unwrap_err();
        assert!(error.contains("private/missing"), "{error}");
        let ctx = context_with_last_result(None);
        let first = execute_autonomous_spec(app.clone(), &ctx, spec.clone(), 300).await;
        assert_eq!(
            parse_last_autonomous_result(first.last_result.as_deref())
                .unwrap()
                .status
                .as_deref(),
            Some("blocked")
        );
        assert!(app.chat.sessions.read().await.is_empty());
        let ctx = context_with_last_result(first.last_result);
        let repeated = execute_autonomous_spec(app.clone(), &ctx, spec, 300).await;
        assert_eq!(repeated.last_result, ctx.job_state.last_result);
        assert!(repeated.workflow_failure.is_none());
        assert!(app.chat.sessions.read().await.is_empty());
        let before = autonomous_preflight_fingerprint(&app, MEMORY_GARDENER_WORKFLOW_ID).await;
        {
            let mut state = app.model.caps.write().await;
            let mut caps = state.caps.as_ref().unwrap().as_ref().clone();
            let mut configured = crate::caps::ChatModelRecord::default();
            configured.base.id = "private/missing".into();
            configured.base.endpoint = "https://private.invalid/v1/chat/completions".into();
            configured.base.n_ctx = 128_000;
            configured.supports_tools = true;
            caps.chat_models
                .insert(configured.base.id.clone(), std::sync::Arc::new(configured));
            state.caps = Some(std::sync::Arc::new(caps));
        }
        assert_ne!(
            before,
            autonomous_preflight_fingerprint(&app, MEMORY_GARDENER_WORKFLOW_ID).await
        );
        assert_eq!(
            autonomous_model_preflight(&app, MEMORY_GARDENER_WORKFLOW_ID)
                .await
                .unwrap(),
            "private/missing"
        );
        assert!(app.chat.sessions.read().await.is_empty());
    }

    fn create_symlink_dir_for_test(target: &Path, link: &Path) -> bool {
        #[cfg(unix)]
        let result = std::os::unix::fs::symlink(target, link);
        #[cfg(windows)]
        let result = std::os::windows::fs::symlink_dir(target, link);

        match result {
            Ok(()) => true,
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::Unsupported
                ) || err.raw_os_error() == Some(1314) =>
            {
                false
            }
            Err(err) => panic!("failed to create test symlink {link:?} -> {target:?}: {err}"),
        }
    }

    fn init_temp_git_repo() -> (tempfile::TempDir, git2::Repository) {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(dir.path()).unwrap();
        let sig = git2::Signature::now("test", "test@test.com").unwrap();
        {
            let mut index = repo.index().unwrap();
            let tree_id = index.write_tree().unwrap();
            let tree = repo.find_tree(tree_id).unwrap();
            repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
                .unwrap();
        }
        (dir, repo)
    }

    fn git_add(repo: &git2::Repository, path: &str) {
        let mut index = repo.index().unwrap();
        index.add_path(Path::new(path)).unwrap();
        index.write().unwrap();
    }

    fn test_fact(kind: BuddyFactKind, payload: serde_json::Value) -> BuddyFact {
        BuddyFact {
            kind,
            key: format!("test:{:?}", kind),
            source: test_fact_source(kind),
            payload,
            seen_at: Utc::now(),
            confidence: 0.9,
        }
    }

    fn test_fact_source(kind: BuddyFactKind) -> &'static str {
        match kind {
            BuddyFactKind::TaskStuck
            | BuddyFactKind::TaskAbandoned
            | BuddyFactKind::TaskClusterDuplicate => "task_health",
            BuddyFactKind::TrajectoryClutter => "trajectory_clutter",
            BuddyFactKind::ChatRetryStreak => "chat_pattern",
            BuddyFactKind::MemoryOrphan
            | BuddyFactKind::MemoryStaleConflict
            | BuddyFactKind::MemoryRecurringLesson => "memory_garden",
            BuddyFactKind::ModePromptOverlap
            | BuddyFactKind::SkillTriggerWeak
            | BuddyFactKind::AgentsMdGapDetected => "customization_drift",
            BuddyFactKind::DefaultModelMissing
            | BuddyFactKind::BrokenModelReference
            | BuddyFactKind::ProviderRateLimited => "provider_health",
            BuddyFactKind::McpAuthExpired | BuddyFactKind::IntegrationFailing => "mcp_auth",
            BuddyFactKind::DiagnosticCluster | BuddyFactKind::FrontendErrorBurst => {
                "diagnostic_cluster"
            }
            BuddyFactKind::GitDiffWidening | BuddyFactKind::UncommittedPressure => "git_pressure",
            BuddyFactKind::WorktreeHygiene => "worktree_hygiene",
        }
    }

    fn context_with_last_result(last_result: Option<String>) -> BuddyJobContext {
        BuddyJobContext {
            identity_name: "Pixel".to_string(),
            personality: Default::default(),
            onboarding: BuddyOnboarding::default(),
            recent_diagnostics: vec![],
            project_root: std::path::PathBuf::from("/tmp/project"),
            job_state: BuddyJobState {
                last_result,
                ..Default::default()
            },
            workflow_summaries: vec![],
            total_workflow_runs: 0,
            suggestion_state: vec![],
            pet: BuddyPetState::default(),
            active_quest: None,
            settings: BuddySettings::default(),
            pulse: BuddyPulse::default(),
            facts: vec![],
            recent_activities: vec![],
        }
    }

    fn write_behavior_trajectory(path: &Path, id: &str, modified_secs: i64) {
        std::fs::write(
            path,
            serde_json::json!({
                "id": id,
                "updated_at": "2026-01-01T00:00:00Z"
            })
            .to_string(),
        )
        .unwrap();
        filetime::set_file_mtime(path, filetime::FileTime::from_unix_time(modified_secs, 0))
            .unwrap();
    }

    fn behavior_candidate_file_names(candidates: &[BehaviorTrajectoryCandidate]) -> Vec<String> {
        candidates
            .iter()
            .map(|candidate| {
                candidate
                    .path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn memory_fact_filtering_builds_metadata_only_evidence() {
        let mut ctx = context_with_last_result(None);
        ctx.pulse.memory.orphan = 2;
        ctx.pulse.memory.stale_conflicts = 1;
        ctx.facts = vec![
            test_fact(
                BuddyFactKind::MemoryOrphan,
                serde_json::json!({
                    "memory_ids": ["mem-a", "mem-b"],
                    "count": 2,
                    "body": "full memory body should not appear password=secret"
                }),
            ),
            test_fact(
                BuddyFactKind::MemoryStaleConflict,
                serde_json::json!({
                    "doc_ids": ["doc-a", "doc-b"],
                    "conflict_summary": "prefer x vs avoid x",
                    "body": "full doc body should not appear"
                }),
            ),
        ];

        let gardener = memory_gardener_evidence(&ctx).unwrap();
        let conflict = knowledge_conflict_evidence(&ctx).unwrap();

        assert!(gardener.evidence.contains("mem-a"));
        assert!(gardener.evidence.contains("memory_pulse"));
        assert!(!gardener.evidence.contains("memory_stale_conflict"));
        assert!(!gardener.evidence.contains("stale_conflicts"));
        assert!(!gardener.evidence.contains("full memory body"));
        assert!(conflict.evidence.contains("doc-a"));
        assert!(conflict.evidence.contains("prefer x vs avoid x"));
        assert!(!conflict.evidence.contains("full doc body"));
    }

    #[test]
    fn behavior_trajectory_candidate_scan_skips_symlinked_directories() {
        let dir = tempfile::tempdir().unwrap();
        let real_dir = dir.path().join("real");
        let loop_dir = dir.path().join("loop");
        let linked_dir = dir.path().join("linked");
        std::fs::create_dir_all(&real_dir).unwrap();
        write_behavior_trajectory(&real_dir.join("real.json"), "real", 200);

        if !create_symlink_dir_for_test(dir.path(), &loop_dir)
            || !create_symlink_dir_for_test(&real_dir, &linked_dir)
        {
            return;
        }

        let (candidates, stats) = collect_behavior_trajectory_candidates_from_dirs_with_stats(
            &[dir.path().to_path_buf()],
            8,
            16,
        );
        let names = behavior_candidate_file_names(&candidates);

        assert_eq!(names, vec!["real.json"]);
        assert_eq!(stats.matching_files_considered, 1);
        assert!(stats.visited_entries <= 4);
    }

    #[test]
    fn redaction_and_capping_remove_obvious_raw_secrets() {
        let raw = "Bearer abcdef12345 password=plainsecret sk-abcdef123456 ghp_abcdef1234567890";
        let redacted = redact_and_cap_text(raw, 512);
        let capped = redact_and_cap_text(&format!("{} {}", raw, "x".repeat(256)), 64);

        assert!(!redacted.contains("abcdef12345"));
        assert!(!redacted.contains("plainsecret"));
        assert!(!redacted.contains("sk-abcdef123456"));
        assert!(!redacted.contains("ghp_abcdef1234567890"));
        assert!(redacted.contains("[REDACTED"));
        assert!(capped.len() <= 64);
        assert!(!capped.contains("plainsecret"));
    }

    #[test]
    fn redaction_scans_beyond_final_cap_without_partial_secret_leaks() {
        let raw = format!(
            "{} password=plainsecret token=othertoken {}",
            "x".repeat(40),
            "y".repeat(10_000)
        );
        let capped = redact_and_cap_text(&raw, 96);

        assert!(capped.len() <= 96);
        assert!(!capped.contains("plainsecret"));
        assert!(!capped.contains("othertoken"));
        assert!(capped.contains("[REDACTED"));
    }

    #[test]
    fn rendered_autonomous_prompt_contains_no_raw_obvious_secrets() {
        let spec = AutonomousBuddyChatSpec::new(
            "buddy_security_whisperer",
            "Security Whisperer",
            "Check Bearer rawtokenvalue and secret=promptsecret",
            "Found password=evidencesecret sk-abcdef123456 ghp_abcdef1234567890",
        );
        let rendered = render_autonomous_template(
            "Task:\n{{prompt}}\nEvidence:\n{{evidence}}\nSignal:\n{{signal_hash}}",
            &spec,
        );

        for raw in [
            "rawtokenvalue",
            "promptsecret",
            "evidencesecret",
            "sk-abcdef123456",
            "ghp_abcdef1234567890",
        ] {
            assert!(!rendered.contains(raw), "raw secret leaked: {rendered}");
        }
        assert!(rendered.contains("[REDACTED"));
    }

    #[test]
    fn security_scanner_redacts_secret_values() {
        let raw = "const token = \"ghp_abcdefghijklmnopqrstuvwxyz\"; password=plainsecret";
        let findings = scan_security_findings("src/config.ts", raw, 10);
        let rendered = render_security_evidence(&findings);

        assert!(!findings.is_empty());
        assert!(!rendered.contains("ghp_abcdefghijklmnopqrstuvwxyz"));
        assert!(!rendered.contains("plainsecret"));
        assert!(rendered.contains("[REDACTED"));
        assert!(rendered.contains("src/config.ts"));
    }

    #[test]
    fn security_scanner_detects_quoted_assignments_and_authorization_headers() {
        let raw = r#"
            api_key = "super-secret-key"
            token: 'quoted-token'
            password = "quoted-password"
            Authorization: "Bearer secret-auth-token"
        "#;
        let findings = scan_security_findings("src/config.ts", raw, 10);
        let rendered = render_security_evidence(&findings);

        assert!(findings
            .iter()
            .any(|finding| finding.kind == "assigned_secret"));
        assert!(findings
            .iter()
            .any(|finding| finding.kind == "authorization_header"));
        assert!(!rendered.contains("super-secret-key"));
        assert!(!rendered.contains("quoted-token"));
        assert!(!rendered.contains("quoted-password"));
        assert!(!rendered.contains("secret-auth-token"));
        assert!(rendered.contains("[REDACTED"));
    }

    #[test]
    fn security_scanner_detects_json_style_quoted_secret_keys() {
        let raw = r#"{
            "api_key": "json-api-secret",
            "password": "json-password-secret",
            "Authorization": "Bearer json-auth-secret"
        }"#;
        let findings = scan_security_findings("config.json", raw, 10);
        let rendered = render_security_evidence(&findings);

        assert!(findings
            .iter()
            .any(|finding| finding.kind == "assigned_secret"));
        assert!(findings
            .iter()
            .any(|finding| finding.kind == "authorization_header"));
        assert!(!rendered.contains("json-api-secret"));
        assert!(!rendered.contains("json-password-secret"));
        assert!(!rendered.contains("json-auth-secret"));
        assert!(rendered.contains("[REDACTED"));
    }

    #[test]
    fn security_scanner_detects_compound_credential_keys() {
        let raw = r#"{
            "client_secret": "client-secret-value",
            "access_token": "access-token-value",
            "refresh-token": "refresh-token-value",
            "private_key": "private-key-value"
        }
        id_token = "id-token-value"
        "#;
        let findings = scan_security_findings("config.json", raw, 10);
        let rendered = render_security_evidence(&findings);

        assert!(findings
            .iter()
            .any(|finding| finding.kind == "assigned_secret"));
        for secret in [
            "client-secret-value",
            "access-token-value",
            "refresh-token-value",
            "private-key-value",
            "id-token-value",
        ] {
            assert!(!rendered.contains(secret));
        }
        assert!(rendered.contains("[REDACTED"));
    }

    #[test]
    fn security_evidence_marks_test_fixture_findings() {
        let mut findings = scan_security_findings(
            "refact-agent/gui/src/features/Workspace/Dock/Dock.test.tsx",
            r#"expect(headers.get("authorization")).toBe("Bearer fixture-token-123");"#,
            10,
        );
        findings.extend(scan_security_findings(
            "src/config.ts",
            "const token = \"ghp_abcdefghijklmnopqrstuvwxyz\";",
            10,
        ));
        let rendered = render_security_evidence(&findings);
        let fixture_line = rendered
            .lines()
            .find(|line| line.contains("Dock.test.tsx"))
            .unwrap();
        assert!(fixture_line.contains("context=test_fixture"), "{rendered}");
        let real_line = rendered
            .lines()
            .find(|line| line.contains("src/config.ts"))
            .unwrap();
        assert!(!real_line.contains("context=test_fixture"), "{rendered}");
        assert!(rendered.contains("do not lower a finding's severity"));
        assert!(!rendered.contains("fixture-token-123"));
        for path in [
            "refact-agent/gui/tests/e2e/named-workspaces.spec.ts",
            "src/Dock.spec.tsx",
            "crates/x/src/fixtures/creds.json",
            "pkg/test_settings.py",
        ] {
            assert!(security_test_fixture_path(path), "{path}");
        }
        for path in [
            "src/config.ts",
            "contest/main.rs",
            "latest/settings.py",
            "api/openapi.spec.yaml",
        ] {
            assert!(!security_test_fixture_path(path), "{path}");
        }
        assert!(!render_security_evidence(&findings[findings.len() - 1..])
            .contains("context=test_fixture"));
    }

    #[test]
    fn staged_index_only_secret_is_detected_after_worktree_cleaned() {
        let (dir, repo) = init_temp_git_repo();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/config.ts"),
            "const token = \"ghp_abcdefghijklmnopqrstuvwxyz\";\n",
        )
        .unwrap();
        git_add(&repo, "src/config.ts");
        std::fs::write(
            root.join("src/config.ts"),
            "const token = \"not-secret\";\n",
        )
        .unwrap();

        let evidence = collect_local_git_evidence(root, true).unwrap();
        let rendered = render_security_evidence(&evidence.security_findings);

        assert_eq!(evidence.security_findings.len(), 1);
        assert_eq!(evidence.security_findings[0].path, "src/config.ts");
        assert_eq!(evidence.security_findings[0].source, "index");
        assert!(rendered.contains("source=index"));
        assert!(rendered.contains("kind=github_token"));
        assert!(rendered.contains("[REDACTED"));
        assert!(!rendered.contains("ghp_abcdefghijklmnopqrstuvwxyz"));
    }

    #[test]
    fn mixed_staged_and_worktree_versions_scan_both_sources() {
        let (dir, repo) = init_temp_git_repo();
        let root = dir.path();
        std::fs::write(root.join("config.env"), "token=stagedsecret\n").unwrap();
        git_add(&repo, "config.env");
        std::fs::write(root.join("config.env"), "token=worktreesecret\n").unwrap();

        let evidence = collect_local_git_evidence(root, true).unwrap();
        let rendered = render_security_evidence(&evidence.security_findings);
        let mut keys = evidence
            .security_findings
            .iter()
            .map(|finding| {
                (
                    finding.path.as_str(),
                    finding.source.as_str(),
                    finding.kind.as_str(),
                    finding.preview.as_str(),
                )
            })
            .collect::<Vec<_>>();
        keys.sort();
        keys.dedup();

        assert_eq!(keys.len(), evidence.security_findings.len());
        assert!(evidence
            .security_findings
            .iter()
            .any(|finding| finding.source == "index"));
        assert!(evidence
            .security_findings
            .iter()
            .any(|finding| finding.source == "worktree"));
        assert!(rendered.contains("source=index"));
        assert!(rendered.contains("source=worktree"));
        assert!(!rendered.contains("stagedsecret"));
        assert!(!rendered.contains("worktreesecret"));
        assert!(rendered.contains("[REDACTED"));
    }

    #[test]
    fn bounded_git_observation_digest_moves_for_same_path_same_length_edit_and_is_stable() {
        let (dir, _repo) = init_temp_git_repo();
        let root = dir.path();
        std::fs::write(root.join("Cargo.toml"), "name = \"alpha\"\n").unwrap();
        let first = collect_local_git_evidence(root, false).unwrap();
        let first_check = git_source_check(
            DEPENDENCY_RADAR_WORKFLOW_ID,
            "bounded manifest observation".into(),
            &LocalGitObservation::Observed(first.clone()),
            &[],
            Vec::new(),
            vec!["manifest content observed".into()],
        );
        let stable = collect_local_git_evidence(root, false).unwrap();
        let stable_check = git_source_check(
            DEPENDENCY_RADAR_WORKFLOW_ID,
            "bounded manifest observation".into(),
            &LocalGitObservation::Observed(stable),
            &[],
            Vec::new(),
            vec!["manifest content observed".into()],
        );
        assert_eq!(
            first_check.evidence[0].source.source_version,
            first_check.input_fingerprint
        );
        assert_eq!(
            first_check.input_fingerprint,
            stable_check.input_fingerprint
        );

        std::fs::write(root.join("Cargo.toml"), "name = \"bravo\"\n").unwrap();
        let edited = collect_local_git_evidence(root, false).unwrap();
        let edited_check = git_source_check(
            DEPENDENCY_RADAR_WORKFLOW_ID,
            "bounded manifest observation".into(),
            &LocalGitObservation::Observed(edited.clone()),
            &[],
            Vec::new(),
            vec!["manifest content observed".into()],
        );
        assert_eq!(first.changed_paths, edited.changed_paths);
        assert_eq!(first.additions, edited.additions);
        assert_eq!(first.deletions, edited.deletions);
        assert_ne!(first.observation_digest, edited.observation_digest);
        assert_ne!(
            first_check.input_fingerprint,
            edited_check.input_fingerprint
        );
    }

    fn memory_batch_fixture(id: &str) -> crate::buddy::memory_lifecycle::MemoryLifecycleOp {
        use crate::buddy::memory_lifecycle::{MemoryLifecycleOp, MemoryOpType, MemorySource};
        MemoryLifecycleOp::pending(
            id,
            MemorySource::MemoryGarden,
            MemoryOpType::Archive,
            vec!["/fixture/memory.md".into()],
            "fixture",
            0.9,
            "2026-01-01T00:00:00Z",
        )
    }

    #[tokio::test]
    async fn memory_operation_batch_bounds_ten_thousand_ops_and_exact_authority() {
        let operations: Vec<_> = (0..10_000)
            .rev()
            .map(|index| memory_batch_fixture(&format!("op-{index:05}")))
            .collect();
        let mut spec = AutonomousBuddyChatSpec::new(
            MEMORY_GARDENER_WORKFLOW_ID,
            "Fixture",
            "Inspect",
            "Observed",
        );
        let (evidence, remaining, invalid) = select_memory_operation_evidence(&operations);
        assert_eq!((evidence.len(), remaining, invalid), (32, 9968, 0));
        spec.memory_operation_evidence = evidence;
        spec.memory_operation_remaining = remaining;
        spec.memory_operation_invalid = invalid;
        let instruction = memory_operation_instruction(&spec);
        let ids: Vec<_> = instruction
            .split("ids for this run are: ")
            .nth(1)
            .unwrap()
            .strip_suffix('.')
            .unwrap()
            .split(", ")
            .collect();
        let expected: Vec<_> = (0..32).map(|index| format!("op-{index:05}")).collect();
        assert_eq!(ids, expected);
        assert!(instruction.len() < 1000);
        assert!(instruction.contains("selected 32; remaining 9968; invalid or unavailable 0"));
        let authority = autonomous_evidence_refs(&spec, None).await;
        assert_eq!(authority, spec.memory_operation_evidence);
        assert_eq!(authority.len(), ids.len());
        for (evidence, id) in authority.iter().zip(ids) {
            assert_eq!(evidence.source.source_id, format!("memory-lifecycle:{id}"));
            assert_eq!(
                evidence.digest.as_ref(),
                Some(&evidence.source.source_version)
            );
        }
        assert!(!authority
            .iter()
            .any(|item| item.source.source_id == "memory-lifecycle:op-00032"));
        assert_eq!(operations.len(), 10_000);
    }

    #[test]
    fn memory_operation_batch_rejects_unsafe_ids_and_bounds_maximum_ids() {
        let oversized = "x".repeat(MEMORY_OPERATION_ID_MAX_BYTES + 1);
        let operations: Vec<_> = ["", "unsafe, id", "newline\nid", "slash/id", "é", &oversized]
            .into_iter()
            .map(memory_batch_fixture)
            .collect();
        let (evidence, remaining, invalid) = select_memory_operation_evidence(&operations);
        assert!(evidence.is_empty());
        assert_eq!((remaining, invalid), (0, 6));
        let mut spec = AutonomousBuddyChatSpec::new(
            MEMORY_GARDENER_WORKFLOW_ID,
            "Fixture",
            "Inspect",
            "Observed",
        );
        spec.memory_operation_invalid = invalid;
        let instruction = memory_operation_instruction(&spec);
        assert!(instruction.contains("selected 0; remaining 0; invalid or unavailable 6"));
        assert!(!instruction.contains(&oversized));
        assert!(!instruction.contains("ids for this run are:"));
        assert_eq!(select_memory_operation_evidence(&[]), (vec![], 0, 0));
        let operations: Vec<_> = (0..40)
            .map(|index| memory_batch_fixture(&format!("{index:03}{}", "x".repeat(197))))
            .collect();
        let (evidence, remaining, invalid) = select_memory_operation_evidence(&operations);
        assert_eq!((evidence.len(), remaining, invalid), (32, 8, 0));
        spec.memory_operation_evidence = evidence;
        spec.memory_operation_remaining = remaining;
        spec.memory_operation_invalid = invalid;
        assert!(memory_operation_instruction(&spec).len() < 7000);
    }

    #[test]
    fn memory_operation_batch_excludes_ineligible_statuses_and_types() {
        use crate::buddy::memory_lifecycle::{MemoryOpStatus, MemoryOpType};
        let mut approved = memory_batch_fixture("approved");
        approved.status = MemoryOpStatus::Approved;
        let mut applied = memory_batch_fixture("applied");
        applied.status = MemoryOpStatus::Applied;
        let mut wrong_type = memory_batch_fixture("wrong-type");
        wrong_type.op_type = MemoryOpType::UpdateMemory;
        let (evidence, remaining, invalid) = select_memory_operation_evidence(&[
            approved,
            applied,
            wrong_type,
            memory_batch_fixture("pending"),
        ]);
        let ids: Vec<_> = evidence
            .iter()
            .map(|item| item.source.source_id.as_str())
            .collect();
        assert_eq!(
            ids,
            ["memory-lifecycle:approved", "memory-lifecycle:pending"]
        );
        assert_eq!((remaining, invalid), (0, 0));
    }

    #[test]
    fn memory_operation_batch_identity_is_stable_content_and_scope_bound() {
        let mut operations: Vec<_> = (0..40)
            .map(|index| memory_batch_fixture(&format!("op-{index:03}")))
            .collect();
        let mut spec = AutonomousBuddyChatSpec::new(
            MEMORY_GARDENER_WORKFLOW_ID,
            "Fixture",
            "Inspect",
            "Observed",
        );
        let original_signal = spec.signal_hash.clone();
        spec.memory_operation_evidence = select_memory_operation_evidence(&operations).0;
        let fingerprint = autonomous_input_fingerprint(&spec);
        operations.reverse();
        spec.memory_operation_evidence = select_memory_operation_evidence(&operations).0;
        for evidence in &mut spec.memory_operation_evidence {
            evidence.observed_at = "2026-02-01T00:00:00Z".into();
        }
        assert_eq!(autonomous_input_fingerprint(&spec), fingerprint);
        operations[0].evidence = "unselected change".into();
        spec.memory_operation_evidence = select_memory_operation_evidence(&operations).0;
        assert_eq!(autonomous_input_fingerprint(&spec), fingerprint);
        operations.last_mut().unwrap().target_paths = vec!["/another-project/memory.md".into()];
        spec.memory_operation_evidence = select_memory_operation_evidence(&operations).0;
        let changed = autonomous_input_fingerprint(&spec);
        assert_ne!(changed, fingerprint);
        assert_eq!(spec.signal_hash, original_signal);
        spec.memory_operation_evidence.pop();
        let narrower = autonomous_input_fingerprint(&spec);
        assert_ne!(narrower, changed);
        spec.memory_operation_evidence.clear();
        assert_ne!(autonomous_input_fingerprint(&spec), narrower);
    }

    #[test]
    fn autonomous_usage_counts_only_assistant_usage_and_all_input_categories() {
        let usage = crate::call_validation::ChatUsage {
            prompt_tokens: 11,
            completion_tokens: 7,
            total_tokens: 999,
            cache_creation_tokens: Some(13),
            cache_read_tokens: Some(17),
            metering_usd: None,
        };
        let mut measured = ChatMessage::new("assistant".into(), "answer".into());
        measured.usage = Some(usage.clone());
        let mut tool = ChatMessage::new("tool".into(), "tool answer".into());
        tool.usage = Some(usage);
        let synthetic = ChatMessage::new("assistant".into(), "notice".into());
        assert_eq!(sum_llm_usage(&[synthetic.clone(), tool]), (0, 0, 0));
        assert_eq!(
            sum_llm_usage(&[measured.clone(), synthetic, measured]),
            (2, 82, 14)
        );
        assert_eq!(sum_llm_usage(&[]), (0, 0, 0));
    }

    #[tokio::test]
    async fn both_memory_workflows_retain_only_their_pre_generation_operation_snapshot() {
        use crate::buddy::memory_lifecycle::{MemoryLifecycleOp, MemoryOpType, MemorySource};
        let root = tempfile::tempdir().unwrap();
        let operation = MemoryLifecycleOp::pending(
            "first",
            MemorySource::MemoryGarden,
            MemoryOpType::Archive,
            vec![root.path().join("memory.md").to_string_lossy().into_owned()],
            "fixture",
            0.9,
            "2026-01-01T00:00:00Z",
        );
        crate::buddy::storage::enqueue_memory_op(root.path(), operation)
            .await
            .unwrap();
        let mut specs = Vec::new();
        for workflow in [MEMORY_GARDENER_WORKFLOW_ID, KNOWLEDGE_CONFLICT_WORKFLOW_ID] {
            let mut spec = AutonomousBuddyChatSpec::new(workflow, "Fixture", "Inspect", "Observed")
                .with_project_root(root.path().to_string_lossy());
            capture_memory_proposal_input(&mut spec).await;
            assert_eq!(spec.memory_operation_evidence.len(), 1);
            assert_eq!(
                spec.memory_operation_evidence[0].source.source_id,
                "memory-lifecycle:first"
            );
            specs.push(spec);
        }
        let later = MemoryLifecycleOp::pending(
            "later",
            MemorySource::MemoryGarden,
            MemoryOpType::Archive,
            vec![root.path().join("other.md").to_string_lossy().into_owned()],
            "later input",
            0.9,
            "2026-01-01T00:00:01Z",
        );
        crate::buddy::storage::enqueue_memory_op(root.path(), later)
            .await
            .unwrap();
        assert_eq!(
            select_memory_operation_evidence(
                &crate::buddy::storage::load_memory_ops(root.path())
                    .await
                    .ops
            )
            .0
            .len(),
            2
        );
        for spec in specs {
            assert_eq!(
                autonomous_evidence_refs(&spec, None).await,
                spec.memory_operation_evidence
            );
        }
    }

    #[tokio::test]
    async fn same_signal_execution_returns_no_visible_output_and_preserves_last_result() {
        let evidence = DependencyManifestEvidence {
            manifest_counts: BTreeMap::from([("javascript".to_string(), 12)]),
            total_manifest_count: 12,
            ..Default::default()
        };
        let git = LocalGitObservation::Observed(LocalGitEvidence {
            head: "test-head".to_string(),
            ..Default::default()
        });
        let spec = build_autonomous_job_spec(
            dependency_radar_definition(),
            render_dependency_evidence(&evidence),
        )
        .with_source_check(dependency_radar_check_for(&git, &evidence));
        let stored = serialize_last_autonomous_result(&AutonomousLastResult {
            signal_hash: spec.signal_hash.clone(),
            chat_id: "chat-a".to_string(),
            completed_at: "2026-01-01T00:00:00Z".to_string(),
            status: None,
            failure_category: None,
            consecutive_failures: None,
            preflight_fingerprint: None,
        });
        let ctx = context_with_last_result(Some(stored.clone()));
        let gcx = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;

        let result = execute_dependency_radar_with_evidence(gcx, &ctx, evidence).await;

        assert!(result.activity.is_none());
        assert!(result.runtime_event.is_none());
        assert!(result.speech.is_none());
        assert!(result.suggestion.is_none());
        assert_eq!(result.last_result.as_deref(), Some(stored.as_str()));
    }

    #[tokio::test]
    async fn autonomous_artifacts_use_registered_run_chat_id() {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().to_path_buf()];
        let app = AppState::from_gcx(gcx).await;
        let run_chat_id = "buddy-artifacts-run";
        let spec =
            AutonomousBuddyChatSpec::new("buddy_daily_digest", "Digest", "Prompt", "Evidence");
        let (mut messages, _, tools) = build_autonomous_messages(app.clone(), &spec, run_chat_id)
            .await
            .unwrap();
        assert!(messages[0]
            .content
            .content_text_only()
            .contains(crate::chat::prompts::ARTIFACTS_INSTRUCTIONS_MARKER));
        assert!(messages[0]
            .content
            .content_text_only()
            .ends_with(AUTONOMOUS_TOOL_CALL_NOTE));
        let mut config = crate::subchat::test_support::minimal_config(run_chat_id, "buddy-root");
        config.tools = crate::subchat::ToolsPolicy::Only(tools);
        config.mode = "buddy".into();
        config.buddy_meta = Some(BuddyThreadMeta {
            is_buddy_chat: true,
            buddy_chat_kind: "system".into(),
            workflow_id: Some(spec.workflow_id),
            source_chat_id: None,
            source_project: None,
            source_created_at: None,
        });
        config.runner_lease_token = Some("buddy-artifact-runner".into());
        config.abort_flag = Some(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
            false,
        )));
        let _guard = crate::subchat::install_stateful_subchat_session(
            &app,
            run_chat_id,
            &config,
            &messages,
            None,
        )
        .await
        .unwrap();
        crate::subchat::expand_subchat_artifacts(&app, run_chat_id, &config, &mut messages).await;
        let rendered = messages[0].content.content_text_only();
        let artifacts = crate::python_tool::workspace::PythonWorkspace::for_chat(&app, run_chat_id)
            .await
            .unwrap()
            .artifacts_dir();
        assert!(rendered.contains(&artifacts.display().to_string()));
        assert!(rendered.contains("refact://artifact/buddy-artifacts-run/"));
        assert!(!rendered.contains(crate::chat::prompts::ARTIFACTS_INSTRUCTIONS_MARKER));
        assert!(!artifacts.exists());
        assert!(!dir
            .path()
            .join(".refact/trajectories/buddy-artifacts-run")
            .exists());
    }

    #[tokio::test]
    async fn contract_workflows_ask_for_a_readable_markdown_report() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let spec =
            AutonomousBuddyChatSpec::new("buddy_daily_digest", "Digest", "Prompt", "Evidence");
        let (messages, _, _) = build_autonomous_messages(app, &spec, "buddy-format-run")
            .await
            .unwrap();
        let system = messages[0].content.content_text_only();
        assert_eq!(system.matches(REPORT_FORMAT_NOTE).count(), 1, "{system}");
        assert!(
            system.find(REPORT_FORMAT_NOTE) < system.find(AUTONOMOUS_TOOL_CALL_NOTE),
            "{system}"
        );
    }

    #[tokio::test]
    async fn autonomous_chat_disabled_when_kill_switch_off() {
        let dir = tempfile::tempdir().unwrap();
        crate::buddy::storage::bootstrap_buddy_storage(dir.path())
            .await
            .unwrap();
        let mut settings = BuddySettings::default();
        settings.autonomous_chats_enabled = false;
        save_settings(dir.path(), &settings).await.unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        {
            *crate::app_state::AppState::from_gcx(gcx.clone())
                .await
                .workspace
                .documents_state
                .workspace_folders
                .lock()
                .unwrap() = vec![dir.path().to_path_buf()];
        }
        let gcx = AppState::from_gcx(gcx).await;
        let spec = AutonomousBuddyChatSpec::new(
            "buddy_security_whisperer",
            "Security Whisperer",
            "Prompt",
            "Evidence",
        );
        let err = run_autonomous_buddy_chat(gcx, spec).await.unwrap_err();

        assert_eq!(err, "autonomous chats disabled");
    }

    mod outcome_finalization {
        use super::*;
        use crate::buddy::outcome_runtime::{OutcomeRuntime, WorkflowTerminal};
        use refact_buddy_core::operator_types::{
            ProjectIdentity, RunStatus, WorkerIdentity, WorkItemState,
        };

        fn finalization_spec() -> AutonomousBuddyChatSpec {
            AutonomousBuddyChatSpec::new(
                MEMORY_GARDENER_WORKFLOW_ID,
                "Memory Gardener",
                "Review memory signals",
                "memory evidence",
            )
        }

        fn ran(
            chat_id: Option<&str>,
            report: &str,
            successful: bool,
            aborted: bool,
            error: Option<&str>,
        ) -> AutonomousRunObservation {
            AutonomousRunObservation {
                stage: AutonomousRunStage::Ran,
                chat_id: chat_id.map(ToString::to_string),
                report: report.to_string(),
                successful,
                aborted,
                error: error.map(ToString::to_string),
                record_outcome: true,
            }
        }

        fn test_runtime(root: &Path) -> OutcomeRuntime {
            OutcomeRuntime::open(
                root,
                ProjectIdentity {
                    project_id: "project".to_string(),
                    canonical_root: dunce::canonicalize(root)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                },
                WorkerIdentity {
                    worker_id: "worker".to_string(),
                    engine_instance_id: "engine".to_string(),
                    epoch: 1,
                },
            )
            .unwrap()
        }

        #[tokio::test]
        async fn empty_report_cannot_be_published_as_success_even_with_inconsistent_observation() {
            let spec = finalization_spec();
            let observation = ran(Some("chat-empty"), "  ", true, false, None);
            let finalization = autonomous_finalization(&spec, &observation).unwrap();
            assert!(!finalization.successful);
            assert!(matches!(
                finalization.terminal,
                WorkflowTerminal::Partial { .. }
            ));
            assert_eq!(
                finalize_autonomous_run(
                    None,
                    &spec,
                    "run-empty",
                    "2026-09-05T00:00:00Z",
                    &observation
                )
                .await,
                Err("autonomous buddy subchat completed without a successful report".into())
            );
        }

        #[test]
        fn cancellation_is_classified_from_the_error_and_from_the_abort_flag() {
            let spec = finalization_spec();
            let cancelled_error =
                AutonomousRunObservation::failed("run was cancelled by user".to_string());
            let cancelled_flag = ran(
                Some("chat-2"),
                "half a report",
                false,
                true,
                Some("stopped"),
            );
            let misleading_success = ran(Some("chat-3"), "Done.", true, true, None);

            for observation in [cancelled_error, cancelled_flag, misleading_success] {
                let finalization = autonomous_finalization(&spec, &observation).unwrap();
                assert!(matches!(
                    finalization.terminal,
                    WorkflowTerminal::Cancelled { .. }
                ));
                assert!(!finalization.successful);
            }
        }

        #[test]
        fn partial_output_is_retained_bounded_and_redacted_without_claiming_success() {
            let spec = finalization_spec();
            let long_report = format!(
                "token=supersecretvalue123 {}",
                "partial detail ".repeat(1_000)
            );
            let observation = ran(
                Some("chat-3"),
                &long_report,
                false,
                false,
                Some("autonomous buddy subchat completed without a successful report"),
            );
            let finalization = autonomous_finalization(&spec, &observation).unwrap();

            assert_eq!(
                finalization.terminal,
                WorkflowTerminal::Partial {
                    failure_class: Some("no_successful_report".to_string())
                }
            );
            assert!(!finalization.successful);
            assert!(finalization.report.contains("Partial assistant output"));
            assert!(finalization.report.contains("partial detail"));
            assert!(!finalization.report.contains("supersecretvalue123"));
            assert!(finalization.report.len() < long_report.len());
            assert_eq!(finalization.evidence_chat_id.as_deref(), Some("chat-3"));
        }

        #[tokio::test]
        async fn failed_run_reaches_the_durable_store_and_still_returns_its_error() {
            let dir = tempfile::tempdir().unwrap();
            let runtime = test_runtime(dir.path());
            let spec = finalization_spec();
            let observation = AutonomousRunObservation::failed("provider exploded".to_string());

            let error = finalize_autonomous_run(
                Some(&runtime),
                &spec,
                "run-failed",
                "2026-09-05T00:00:00Z",
                &observation,
            )
            .await
            .unwrap_err();
            assert_eq!(error, "provider exploded");

            let stored = runtime
                .get_run_outcome("run-failed".to_string())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(stored.value.status, RunStatus::Failed);
            runtime.shutdown().await;
        }

        #[tokio::test]
        async fn partial_run_is_stored_as_partial_needing_attention_with_chat_evidence() {
            let dir = tempfile::tempdir().unwrap();
            let runtime = test_runtime(dir.path());
            let spec = finalization_spec();
            runtime
                .begin_workflow(autonomous_outcome_start(
                    &runtime,
                    &spec,
                    "run-partial",
                    "2026-09-05T00:00:00Z",
                ))
                .await
                .unwrap();
            let observation = ran(
                Some("chat-partial"),
                "I inspected two files but could not finish.",
                false,
                false,
                Some("autonomous buddy subchat completed without a successful report"),
            );

            assert!(finalize_autonomous_run(
                Some(&runtime),
                &spec,
                "run-partial",
                "2026-09-05T00:00:00Z",
                &observation,
            )
            .await
            .is_err());

            let stored = runtime
                .get_run_outcome("run-partial".to_string())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(stored.value.status, RunStatus::Partial);
            assert_eq!(stored.value.evidence.len(), 1);
            assert_eq!(
                stored.value.evidence[0].locator,
                "refact://chat/chat-partial"
            );
            let work = runtime
                .get_work_item(stored.value.work_id.clone())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(work.value.state, WorkItemState::NeedsAttention);
            let artifact = runtime
                .get_artifact_revision(work.value.current_artifact_id.clone().unwrap(), None)
                .await
                .unwrap()
                .unwrap();
            assert!(artifact.value.body.contains("could not finish"));
            assert!(artifact.value.conclusion.contains("Run incomplete"));
            runtime.shutdown().await;
        }

        #[tokio::test]
        async fn successful_run_is_stored_as_inconclusive_and_returns_the_chat_id() {
            let dir = tempfile::tempdir().unwrap();
            let runtime = test_runtime(dir.path());
            let spec = finalization_spec();
            let observation = ran(Some("chat-ok"), "Memory garden is tidy.", true, false, None);

            let chat_id = finalize_autonomous_run(
                Some(&runtime),
                &spec,
                "run-ok",
                "2026-09-05T00:00:00Z",
                &observation,
            )
            .await
            .unwrap();
            assert_eq!(chat_id, "chat-ok");

            let stored = runtime
                .get_run_outcome("run-ok".to_string())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(stored.value.status, RunStatus::Inconclusive);
            runtime.shutdown().await;
        }

        #[tokio::test]
        async fn store_failure_on_a_successful_run_prevents_the_saved_report_signal() {
            let dir = tempfile::tempdir().unwrap();
            let runtime = test_runtime(dir.path());
            runtime.shutdown().await;
            let spec = finalization_spec();
            let observation = ran(Some("chat-ok"), "Memory garden is tidy.", true, false, None);

            let error = finalize_autonomous_run(
                Some(&runtime),
                &spec,
                "run-store-failure",
                "2026-09-05T00:00:00Z",
                &observation,
            )
            .await
            .unwrap_err();

            assert!(error.contains("could not be saved to Buddy Desk"));
        }

        #[tokio::test]
        async fn store_failure_never_masks_the_original_execution_error() {
            let dir = tempfile::tempdir().unwrap();
            let runtime = test_runtime(dir.path());
            runtime.shutdown().await;
            let spec = finalization_spec();
            let observation = AutonomousRunObservation::failed("provider exploded".to_string());

            let error = finalize_autonomous_run(
                Some(&runtime),
                &spec,
                "run-both-failed",
                "2026-09-05T00:00:00Z",
                &observation,
            )
            .await
            .unwrap_err();

            assert_eq!(error, "provider exploded");
        }
    }
}
