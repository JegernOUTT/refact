use std::collections::HashMap;
use std::fs;
use std::future::Future;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use crate::app_state::AppState;
use crate::ext::config_dirs::{get_ext_dirs, CommandSource, ExtDirs};
use crate::ext::hooks::{load_hooks, HookConfig, HookEvent, HookKind};
use crate::files_correction::canonical_path;
use crate::privacy::{check_file_privacy, FilePrivacyLevel, PrivacySettings};
use crate::subchat::ToolsPolicy;

pub use crate::ext::hooks::HooksConfig;

const HOOKS_CACHE_TTL: Duration = Duration::from_secs(5);
const MAX_CONCURRENT_HOOKS: usize = 5;
const PRIVACY_REDACTED: &str = "[privacy-blocked]";

static HOOK_SEMAPHORE: OnceLock<tokio::sync::Semaphore> = OnceLock::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HookLimits {
    pub default_timeout_secs: u64,
    pub max_output_bytes: usize,
    pub max_recursion_depth: u32,
}

impl Default for HookLimits {
    fn default() -> Self {
        Self::from(&HooksConfig::default())
    }
}

impl From<&HooksConfig> for HookLimits {
    fn from(config: &HooksConfig) -> Self {
        Self {
            default_timeout_secs: config.default_timeout_secs,
            max_output_bytes: config.max_output_bytes,
            max_recursion_depth: config.max_recursion_depth,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct HookPayload {
    pub hook_event_name: String,
    pub session_id: String,
    pub project_dir: String,
    #[serde(rename = "hook_depth")]
    pub depth: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_input: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_output: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_prompt: Option<String>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

impl HookPayload {
    pub fn new(event: &HookEvent, session_id: String, project_dir: String) -> Self {
        Self {
            hook_event_name: event.as_str().to_string(),
            session_id,
            project_dir,
            depth: 0,
            tool_name: None,
            tool_input: None,
            tool_output: None,
            user_prompt: None,
            extra: HashMap::new(),
        }
    }

    pub fn with_tool(mut self, name: &str, input: Option<serde_json::Value>) -> Self {
        self.tool_name = Some(name.to_string());
        self.tool_input = input;
        self
    }

    pub fn with_tool_output(mut self, output: String) -> Self {
        self.tool_output = Some(output);
        self
    }

    pub fn with_user_prompt(mut self, prompt: String) -> Self {
        self.user_prompt = Some(prompt);
        self
    }

    pub fn with_depth(mut self, depth: u32) -> Self {
        self.depth = depth;
        self
    }
}

/// What a raw hook process did. Control and observation hooks both go through
/// the same bounded execution, then interpret the result differently.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RawHookOutcome {
    Completed {
        code: i32,
        stdout: String,
        stderr: String,
    },
    Timeout,
    Cancelled,
    Failed(String),
}

/// A control hook's answer. Only a control hook can produce one of these.
#[derive(Debug, Clone, PartialEq)]
pub enum ControlOutcome {
    Allow,
    Deny(String),
    Rewrite(serde_json::Value),
    Timeout,
    Cancelled,
    Failed(String),
}

/// An observation hook's answer. There is deliberately no conversion from this
/// type into a verdict, so an observation hook can neither block nor alter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObservationOutcome {
    Observed,
    Failed(String),
    Timeout,
    Cancelled,
    Skipped(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum ControlVerdict {
    Allow,
    Deny(String),
    Rewrite(serde_json::Value),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookRecursionError {
    pub event: String,
    pub depth: u32,
    pub max_depth: u32,
}

impl std::fmt::Display for HookRecursionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "hook recursion limit reached for {}: depth {} exceeds max_recursion_depth {}",
            self.event, self.depth, self.max_depth
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookRewriteError {
    NotAnObject,
    OutsideAuthority { tool: String },
}

impl std::fmt::Display for HookRewriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HookRewriteError::NotAnObject => {
                write!(f, "hook rewrite must be a JSON object of tool arguments")
            }
            HookRewriteError::OutsideAuthority {
                tool,
            } => write!(
                f,
                "hook rewrite refused: '{tool}' is outside the accepted tool authority"
            ),
        }
    }
}

pub fn check_hook_recursion(
    event: &HookEvent,
    depth: u32,
    max_depth: u32,
) -> Result<(), HookRecursionError> {
    if depth >= max_depth {
        Err(HookRecursionError {
            event: event.as_str().to_string(),
            depth,
            max_depth,
        })
    } else {
        Ok(())
    }
}

/// A hook bound to a control event. Constructing one is the only way to obtain
/// a `ControlOutcome`, and it is impossible for an observation event.
pub struct ControlHook {
    config: HookConfig,
}

/// A hook bound to an observation event. Its result carries no decision.
pub struct ObservationHook {
    config: HookConfig,
}

impl ControlHook {
    pub fn new(config: HookConfig) -> Option<Self> {
        matches!(config.event.kind(), HookKind::Control).then_some(Self {
            config,
        })
    }

    async fn evaluate(
        &self,
        payload: &HookPayload,
        limits: &HookLimits,
        shutdown: Option<&CancellationToken>,
    ) -> ControlOutcome {
        match run_single_hook(&self.config, payload, limits, shutdown).await {
            RawHookOutcome::Completed {
                code,
                stdout,
                stderr,
            } => control_outcome_from_process(code, &stdout, &stderr),
            RawHookOutcome::Timeout => ControlOutcome::Timeout,
            RawHookOutcome::Cancelled => ControlOutcome::Cancelled,
            RawHookOutcome::Failed(reason) => ControlOutcome::Failed(reason),
        }
    }
}

impl ObservationHook {
    pub fn new(config: HookConfig) -> Option<Self> {
        matches!(config.event.kind(), HookKind::Observation).then_some(Self {
            config,
        })
    }

    async fn observe(
        &self,
        payload: &HookPayload,
        limits: &HookLimits,
        shutdown: Option<&CancellationToken>,
    ) -> ObservationOutcome {
        match run_single_hook(&self.config, payload, limits, shutdown).await {
            RawHookOutcome::Completed {
                code,
                stderr,
                ..
            } => {
                if code == 0 {
                    ObservationOutcome::Observed
                } else {
                    tracing::warn!(
                        "hooks_runner: observation hook '{}' exited with code {}: {}",
                        self.config.command,
                        code,
                        stderr
                    );
                    ObservationOutcome::Failed(stderr)
                }
            }
            RawHookOutcome::Timeout => ObservationOutcome::Timeout,
            RawHookOutcome::Cancelled => ObservationOutcome::Cancelled,
            RawHookOutcome::Failed(reason) => ObservationOutcome::Failed(reason),
        }
    }
}

fn control_outcome_from_process(code: i32, stdout: &str, stderr: &str) -> ControlOutcome {
    if code == 0 || code == 2 {
        if let Some(outcome) = control_outcome_from_json(stdout) {
            return outcome;
        }
    }
    match code {
        0 => ControlOutcome::Allow,
        2 => {
            let reason = if stderr.trim().is_empty() {
                stdout.trim().to_string()
            } else {
                stderr.trim().to_string()
            };
            ControlOutcome::Deny(reason)
        }
        other => {
            ControlOutcome::Failed(format!("hook exited with code {other}: {}", stderr.trim()))
        }
    }
}

fn control_outcome_from_json(stdout: &str) -> Option<ControlOutcome> {
    let value: serde_json::Value = serde_json::from_str(stdout.trim()).ok()?;
    let decision = value.get("decision")?.as_str()?;
    match decision {
        "allow" => Some(ControlOutcome::Allow),
        "deny" | "block" => Some(ControlOutcome::Deny(
            value
                .get("reason")
                .and_then(|r| r.as_str())
                .unwrap_or("denied by hook")
                .to_string(),
        )),
        "rewrite" => match value.get("tool_input") {
            Some(input) => Some(ControlOutcome::Rewrite(input.clone())),
            None => Some(ControlOutcome::Failed(
                "hook requested a rewrite without tool_input".to_string(),
            )),
        },
        other => Some(ControlOutcome::Failed(format!(
            "hook returned unknown decision '{other}'"
        ))),
    }
}

/// A verdict together with the hook that produced it. Deny precedence is
/// deterministic, so the hook that actually decided is always identifiable.
#[derive(Debug, Clone, PartialEq)]
pub struct ControlDecision {
    pub verdict: ControlVerdict,
    /// Index into the outcomes that were resolved. `None` for an allow that
    /// nothing objected to.
    pub decided_by: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionDecisionResult {
    pub accepted: bool,
    pub denial_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionDecisionRequest {
    pub tool_name: String,
    pub tool_input: serde_json::Value,
    pub accepted: bool,
    pub source: String,
    pub request_id: Option<String>,
    pub tool_call_id: String,
    pub reason_type: String,
}

/// Deny always wins, whatever the order the outcomes arrive in and whatever
/// their timing. A timeout or a shutdown cancellation is a deny, never a
/// fallthrough to allow. A non-blocking hook failure stays advisory.
pub fn resolve_control_decision(outcomes: &[ControlOutcome]) -> ControlDecision {
    let decision = |verdict, index| ControlDecision {
        verdict,
        decided_by: Some(index),
    };
    let explicit_deny = outcomes.iter().enumerate().find_map(|(index, o)| match o {
        ControlOutcome::Deny(reason) => Some((index, reason.clone())),
        _ => None,
    });
    if let Some((index, reason)) = explicit_deny {
        return decision(ControlVerdict::Deny(reason), index);
    }
    if let Some(index) = outcomes
        .iter()
        .position(|o| matches!(o, ControlOutcome::Timeout))
    {
        return decision(
            ControlVerdict::Deny("control hook timed out, failing closed".to_string()),
            index,
        );
    }
    if let Some(index) = outcomes
        .iter()
        .position(|o| matches!(o, ControlOutcome::Cancelled))
    {
        return decision(
            ControlVerdict::Deny("control hook cancelled by shutdown".to_string()),
            index,
        );
    }
    let rewrite = outcomes.iter().enumerate().find_map(|(index, o)| match o {
        ControlOutcome::Rewrite(value) => Some((index, value.clone())),
        _ => None,
    });
    match rewrite {
        Some((index, value)) => decision(ControlVerdict::Rewrite(value), index),
        None => ControlDecision {
            verdict: ControlVerdict::Allow,
            decided_by: None,
        },
    }
}

pub fn resolve_control_verdict(outcomes: &[ControlOutcome]) -> ControlVerdict {
    resolve_control_decision(outcomes).verdict
}

fn referenced_tool_names(args: &serde_json::Value) -> Vec<String> {
    let mut found = Vec::new();
    collect_tool_names(args, &mut found);
    found
}

fn truncate_utf8_bytes(value: &str, max_bytes: usize) -> String {
    let mut end = value.len().min(max_bytes);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_string()
}

fn collect_tool_names(value: &serde_json::Value, found: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, child) in map {
                if matches!(
                    key.as_str(),
                    "tool_name" | "tool" | "tools" | "allowed_tools"
                ) {
                    match child {
                        serde_json::Value::String(name) => push_tool_names(name, found),
                        serde_json::Value::Array(items) => {
                            for item in items {
                                if let Some(name) = item.as_str() {
                                    push_tool_names(name, found);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                collect_tool_names(child, found);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_tool_names(item, found);
            }
        }
        _ => {}
    }
}

fn push_tool_names(raw: &str, found: &mut Vec<String>) {
    for name in raw.split(',') {
        let name = name.trim();
        if !name.is_empty() {
            found.push(name.to_string());
        }
    }
}

/// Why a registered hook is or is not executed. "Untrusted project" is the one
/// this surface must never blur: such a hook is listed, and never run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HookTrust {
    Global,
    TrustedProject,
    UntrustedProject,
    InstalledPlugin,
}

pub fn source_trust(source: &CommandSource, trusted_projects: &[String]) -> HookTrust {
    match source {
        CommandSource::GlobalClaude | CommandSource::GlobalRefact => HookTrust::Global,
        CommandSource::ProjectClaude(root) | CommandSource::ProjectRefact(root) => {
            if project_root_trusted(root, trusted_projects) {
                HookTrust::TrustedProject
            } else {
                HookTrust::UntrustedProject
            }
        }
        CommandSource::InstalledPlugin(_) => HookTrust::InstalledPlugin,
    }
}

pub fn source_label(source: &CommandSource) -> String {
    match source {
        CommandSource::GlobalClaude => "global .claude".to_string(),
        CommandSource::GlobalRefact => "global refact".to_string(),
        CommandSource::ProjectClaude(root) => format!("project .claude {}", root.display()),
        CommandSource::ProjectRefact(root) => format!("project refact {}", root.display()),
        CommandSource::InstalledPlugin(name) => format!("installed plugin {name}"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HookRegistration {
    pub event: String,
    pub kind: &'static str,
    pub matcher: Option<String>,
    pub command: String,
    pub source: String,
    pub trust: HookTrust,
    /// False means this hook has never run and never will under the current
    /// trust configuration.
    pub runs: bool,
    pub blocked_reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HookOutcomeTag {
    Allow,
    Deny,
    Rewrite,
    Timeout,
    Cancelled,
    Failed,
    Observed,
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HookRun {
    pub command: String,
    pub source: String,
    pub trust: HookTrust,
    pub outcome: HookOutcomeTag,
    pub detail: Option<String>,
    /// This hook's answer is the one deny precedence selected.
    pub decided: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HookVerdictTag {
    Allow,
    Deny,
    Rewrite,
    Observed,
    RecursionBlocked,
    RewriteAccepted,
    RewriteRefused,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HookActivityRecord {
    pub event: String,
    pub kind: &'static str,
    pub verdict: HookVerdictTag,
    /// The command of the hook that decided, when one did.
    pub decided_by: Option<String>,
    pub reason: Option<String>,
    pub tool: Option<String>,
    pub runs: Vec<HookRun>,
    pub at_ms: u64,
}

const HOOK_ACTIVITY_CAPACITY: usize = 100;
pub const HOOK_ACTIVITY_DEFAULT_LIMIT: usize = 50;

/// A bounded record of what hooks actually did. Read-only: nothing here can be
/// replayed or edited.
pub struct HookActivityLog {
    entries: std::sync::Mutex<std::collections::VecDeque<HookActivityRecord>>,
    capacity: usize,
}

impl HookActivityLog {
    pub fn new(capacity: usize) -> Self {
        Self {
            entries: std::sync::Mutex::new(std::collections::VecDeque::new()),
            capacity: capacity.max(1),
        }
    }

    pub fn record(&self, record: HookActivityRecord) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        entries.push_back(record);
        while entries.len() > self.capacity {
            entries.pop_front();
        }
    }

    /// Newest first.
    pub fn recent(&self, limit: usize) -> Vec<HookActivityRecord> {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        entries.iter().rev().take(limit).cloned().collect()
    }
}

static HOOK_ACTIVITY: OnceLock<HookActivityLog> = OnceLock::new();

pub fn hook_activity() -> &'static HookActivityLog {
    HOOK_ACTIVITY.get_or_init(|| HookActivityLog::new(HOOK_ACTIVITY_CAPACITY))
}

/// Drops the compiled hooks so the next tool call reads the hooks files again.
pub async fn invalidate_hooks_cache() {
    if let Some(cache) = HOOKS_CACHE.get() {
        *cache.write().await = None;
    }
}

#[cfg(test)]
/// Every test that configures hooks or asserts hook activity must use `#[serial_test::serial(permission_decision_hooks)]` and call this first.
pub(crate) fn clear_hook_cache_for_tests() {
    if let Some(cache) = HOOKS_CACHE.get() {
        if let Ok(mut guard) = cache.try_write() {
            *guard = None;
        }
    }
    if let Some(activity) = HOOK_ACTIVITY.get() {
        if let Ok(mut entries) = activity.entries.lock() {
            entries.clear();
        }
    }
}

fn unix_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

fn control_run(
    config: &HookConfig,
    outcome: &ControlOutcome,
    trusted: &[String],
    decided: bool,
) -> HookRun {
    let (tag, detail) = match outcome {
        ControlOutcome::Allow => (HookOutcomeTag::Allow, None),
        ControlOutcome::Deny(reason) => (HookOutcomeTag::Deny, Some(reason.clone())),
        ControlOutcome::Rewrite(_) => (HookOutcomeTag::Rewrite, None),
        ControlOutcome::Timeout => (HookOutcomeTag::Timeout, None),
        ControlOutcome::Cancelled => (HookOutcomeTag::Cancelled, None),
        ControlOutcome::Failed(reason) => (HookOutcomeTag::Failed, Some(reason.clone())),
    };
    HookRun {
        command: config.command.clone(),
        source: source_label(&config.source),
        trust: source_trust(&config.source, trusted),
        outcome: tag,
        detail,
        decided,
    }
}

fn observation_run(
    config: &HookConfig,
    outcome: &ObservationOutcome,
    trusted: &[String],
) -> HookRun {
    let (tag, detail) = match outcome {
        ObservationOutcome::Observed => (HookOutcomeTag::Observed, None),
        ObservationOutcome::Failed(reason) => (HookOutcomeTag::Failed, Some(reason.clone())),
        ObservationOutcome::Timeout => (HookOutcomeTag::Timeout, None),
        ObservationOutcome::Cancelled => (HookOutcomeTag::Cancelled, None),
        ObservationOutcome::Skipped(reason) => (HookOutcomeTag::Skipped, Some(reason.clone())),
    };
    HookRun {
        command: config.command.clone(),
        source: source_label(&config.source),
        trust: source_trust(&config.source, trusted),
        outcome: tag,
        detail,
        decided: false,
    }
}

pub fn control_activity(
    event: &HookEvent,
    tool: Option<&str>,
    configs: &[HookConfig],
    outcomes: &[ControlOutcome],
    trusted: &[String],
    decision: &ControlDecision,
) -> HookActivityRecord {
    let (verdict, reason) = match &decision.verdict {
        ControlVerdict::Allow => (HookVerdictTag::Allow, None),
        ControlVerdict::Deny(reason) => (HookVerdictTag::Deny, Some(reason.clone())),
        ControlVerdict::Rewrite(_) => (HookVerdictTag::Rewrite, None),
    };
    HookActivityRecord {
        event: event.as_str().to_string(),
        kind: "control",
        verdict,
        decided_by: decision
            .decided_by
            .and_then(|index| configs.get(index))
            .map(|config| config.command.clone()),
        reason,
        tool: tool.map(str::to_string),
        runs: configs
            .iter()
            .zip(outcomes.iter())
            .enumerate()
            .map(|(index, (config, outcome))| {
                control_run(config, outcome, trusted, decision.decided_by == Some(index))
            })
            .collect(),
        at_ms: unix_now_ms(),
    }
}

pub fn observation_activity(
    event: &HookEvent,
    tool: Option<&str>,
    configs: &[HookConfig],
    outcomes: &[ObservationOutcome],
    trusted: &[String],
) -> HookActivityRecord {
    HookActivityRecord {
        event: event.as_str().to_string(),
        kind: "observation",
        verdict: HookVerdictTag::Observed,
        decided_by: None,
        reason: None,
        tool: tool.map(str::to_string),
        runs: configs
            .iter()
            .zip(outcomes.iter())
            .map(|(config, outcome)| observation_run(config, outcome, trusted))
            .collect(),
        at_ms: unix_now_ms(),
    }
}

pub fn recursion_activity(
    event: &HookEvent,
    tool: Option<&str>,
    error: &HookRecursionError,
) -> HookActivityRecord {
    HookActivityRecord {
        event: event.as_str().to_string(),
        kind: "control",
        verdict: HookVerdictTag::RecursionBlocked,
        decided_by: None,
        reason: Some(error.to_string()),
        tool: tool.map(str::to_string),
        runs: Vec::new(),
        at_ms: unix_now_ms(),
    }
}

pub fn revalidation_activity(tool: &str, refused: Option<String>) -> HookActivityRecord {
    HookActivityRecord {
        event: HookEvent::PreToolUse.as_str().to_string(),
        kind: "rewrite_revalidation",
        verdict: match refused {
            Some(_) => HookVerdictTag::RewriteRefused,
            None => HookVerdictTag::RewriteAccepted,
        },
        decided_by: None,
        reason: refused,
        tool: Some(tool.to_string()),
        runs: Vec::new(),
        at_ms: unix_now_ms(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HookSurface {
    pub enabled: bool,
    pub registrations: Vec<HookRegistration>,
    pub recent: Vec<HookActivityRecord>,
    pub registered: usize,
    pub runnable: usize,
    pub blocked: usize,
    pub denials: usize,
    pub max_recursion_depth: u32,
    pub generated_at_ms: u64,
}

pub fn hook_registration(config: &HookConfig, hooks: &HooksConfig) -> HookRegistration {
    let trust = source_trust(&config.source, &hooks.trusted_projects);
    let blocked_reason = if !hooks.enabled {
        Some("hooks are disabled in privacy.yaml, so nothing is executed".to_string())
    } else {
        match trust {
            HookTrust::Global | HookTrust::TrustedProject => None,
            HookTrust::UntrustedProject => Some(
                "this project is not listed in hooks.trusted_projects, so this hook is never executed"
                    .to_string(),
            ),
            HookTrust::InstalledPlugin => {
                Some("hooks shipped by an installed plugin are never executed".to_string())
            }
        }
    };
    HookRegistration {
        event: config.event.as_str().to_string(),
        kind: match config.event.kind() {
            HookKind::Control => "control",
            HookKind::Observation => "observation",
        },
        matcher: config.matcher.clone(),
        command: config.command.clone(),
        source: source_label(&config.source),
        trust,
        runs: blocked_reason.is_none(),
        blocked_reason,
    }
}

pub fn build_hook_surface(
    configs: &[HookConfig],
    hooks: &HooksConfig,
    recent: Vec<HookActivityRecord>,
) -> HookSurface {
    let mut registrations: Vec<HookRegistration> = configs
        .iter()
        .map(|config| hook_registration(config, hooks))
        .collect();
    registrations.sort_by(|left, right| {
        left.event
            .cmp(&right.event)
            .then_with(|| left.command.cmp(&right.command))
            .then_with(|| left.source.cmp(&right.source))
    });
    let runnable = registrations.iter().filter(|entry| entry.runs).count();
    HookSurface {
        enabled: hooks.enabled,
        registered: registrations.len(),
        blocked: registrations.len() - runnable,
        runnable,
        denials: recent
            .iter()
            .filter(|record| {
                matches!(
                    record.verdict,
                    HookVerdictTag::Deny
                        | HookVerdictTag::RecursionBlocked
                        | HookVerdictTag::RewriteRefused
                )
            })
            .count(),
        registrations,
        recent,
        max_recursion_depth: hooks.max_recursion_depth,
        generated_at_ms: unix_now_ms(),
    }
}

/// Every registered hook, whether or not it is allowed to run, plus what the
/// hooks that did run actually returned.
pub async fn hook_surface(app: AppState, limit: usize) -> HookSurface {
    let hooks = app.gcx.hooks_config.clone();
    let ext_dirs = get_ext_dirs(app).await;
    let compiled = get_compiled_hooks_from_ext_dirs(&ext_dirs).await;
    let configs: Vec<HookConfig> = compiled.iter().map(|hook| hook.config.clone()).collect();
    build_hook_surface(&configs, &hooks, hook_activity().recent(limit))
}

pub(crate) async fn read_hook_registrations(app: AppState) -> Vec<HookRegistration> {
    let hooks = app.gcx.hooks_config.clone();
    let ext_dirs = get_ext_dirs(app).await;
    compile_hooks(load_hooks(&ext_dirs).await)
        .iter()
        .map(|hook| hook_registration(&hook.config, &hooks))
        .collect()
}

/// A rewritten tool call is re-checked against the same authority the original
/// call is checked against, so a hook can never widen authority or reach a tool
/// outside the ceiling. Records the outcome so a refused rewrite is visible.
pub fn revalidate_rewritten_tool_call(
    tool_name: &str,
    rewritten: &serde_json::Value,
    authority: Option<&ToolsPolicy>,
) -> Result<serde_json::Map<String, serde_json::Value>, HookRewriteError> {
    let result = revalidate_rewritten_arguments(tool_name, rewritten, authority);
    hook_activity().record(revalidation_activity(
        tool_name,
        result.as_ref().err().map(ToString::to_string),
    ));
    result
}

/// A rewritten tool call is re-checked against the same authority the original
/// call is checked against, so a hook can never widen authority or reach a tool
/// outside the ceiling.
pub fn revalidate_rewritten_arguments(
    tool_name: &str,
    rewritten: &serde_json::Value,
    authority: Option<&ToolsPolicy>,
) -> Result<serde_json::Map<String, serde_json::Value>, HookRewriteError> {
    let object = rewritten
        .as_object()
        .ok_or(HookRewriteError::NotAnObject)?
        .clone();
    let Some(authority) = authority else {
        return Ok(object);
    };
    if !crate::agents::tool_authority::allows_dispatch(authority, tool_name) {
        return Err(HookRewriteError::OutsideAuthority {
            tool: tool_name.to_string(),
        });
    }
    for referenced in referenced_tool_names(rewritten) {
        if !crate::agents::tool_authority::allows_dispatch(authority, &referenced) {
            return Err(HookRewriteError::OutsideAuthority {
                tool: referenced,
            });
        }
    }
    Ok(object)
}

#[derive(Clone)]
struct CompiledHook {
    config: HookConfig,
    compiled_matcher: Option<regex::Regex>,
}

struct HooksCacheEntry {
    hooks: Arc<Vec<CompiledHook>>,
    loaded_at: Instant,
    project_key: String,
    config_key: String,
}

static HOOKS_CACHE: OnceLock<tokio::sync::RwLock<Option<HooksCacheEntry>>> = OnceLock::new();

fn compile_hooks(hooks: Vec<HookConfig>) -> Vec<CompiledHook> {
    let mut result = Vec::new();
    for config in hooks {
        let compiled_matcher = match &config.matcher {
            None => None,
            Some(p) if p.is_empty() => None,
            Some(p) => match regex::Regex::new(p) {
                Ok(re) => Some(re),
                Err(e) => {
                    tracing::warn!("hooks_runner: invalid matcher regex '{}': {}", p, e);
                    continue;
                }
            },
        };
        result.push(CompiledHook {
            config,
            compiled_matcher,
        });
    }
    result
}

fn compiled_matcher_matches(compiled: Option<&regex::Regex>, tool_name: Option<&str>) -> bool {
    match compiled {
        None => true,
        Some(re) => match tool_name {
            Some(name) => re.is_match(name),
            None => false,
        },
    }
}

async fn get_compiled_hooks_from_ext_dirs(ext_dirs: &ExtDirs) -> Arc<Vec<CompiledHook>> {
    let project_key = ext_dirs
        .project_dirs
        .first()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let config_key = ext_dirs
        .global_dirs
        .iter()
        .map(|p| p.to_string_lossy())
        .collect::<Vec<_>>()
        .join("\0");
    let lock = HOOKS_CACHE.get_or_init(|| tokio::sync::RwLock::new(None));
    {
        let read = lock.read().await;
        if let Some(entry) = &*read {
            if entry.loaded_at.elapsed() < HOOKS_CACHE_TTL
                && entry.project_key == project_key
                && entry.config_key == config_key
            {
                return Arc::clone(&entry.hooks);
            }
        }
    }
    let raw_hooks = load_hooks(ext_dirs).await;
    let compiled = Arc::new(compile_hooks(raw_hooks));
    let mut write = lock.write().await;
    *write = Some(HooksCacheEntry {
        hooks: Arc::clone(&compiled),
        loaded_at: Instant::now(),
        project_key,
        config_key,
    });
    compiled
}

pub async fn get_project_dir_string(app: AppState) -> String {
    let dirs = crate::files_correction::get_project_dirs(app.gcx.clone()).await;
    dirs.into_iter()
        .next()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

pub fn is_global_source(source: &CommandSource) -> bool {
    matches!(
        source,
        CommandSource::GlobalClaude | CommandSource::GlobalRefact
    )
}

pub fn is_project_source(source: &CommandSource) -> bool {
    matches!(
        source,
        CommandSource::ProjectClaude(_) | CommandSource::ProjectRefact(_)
    )
}

/// Whether a hook from `source` is allowed to run. Global hooks always run.
/// Project hooks run only when their project root is listed in
/// `hooks.trusted_projects`, so trusting one repository never trusts another.
/// Installed-plugin hooks are not executed.
pub fn hook_source_allowed(source: &CommandSource, trusted_projects: &[String]) -> bool {
    match source {
        CommandSource::GlobalClaude | CommandSource::GlobalRefact => true,
        CommandSource::ProjectClaude(root) | CommandSource::ProjectRefact(root) => {
            project_root_trusted(root, trusted_projects)
        }
        CommandSource::InstalledPlugin(_) => false,
    }
}

fn project_root_trusted(root: &Path, trusted_projects: &[String]) -> bool {
    let canon_root = canonical_path(root.to_string_lossy().into_owned());
    trusted_projects
        .iter()
        .any(|trusted| canonical_path(trusted.clone()) == canon_root)
}

pub fn redact_privacy_blocked_paths(value: &mut serde_json::Value, privacy: &Arc<PrivacySettings>) {
    match value {
        serde_json::Value::String(text) => {
            if check_file_privacy(
                privacy.clone(),
                Path::new(text.as_str()),
                &FilePrivacyLevel::OnlySendToServersIControl,
            )
            .is_err()
            {
                *text = PRIVACY_REDACTED.to_string();
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                redact_privacy_blocked_paths(item, privacy);
            }
        }
        serde_json::Value::Object(map) => {
            for (_, child) in map.iter_mut() {
                redact_privacy_blocked_paths(child, privacy);
            }
        }
        _ => {}
    }
}

async fn apply_privacy_filter(app: &AppState, payload: &mut HookPayload) {
    if let Some(input) = payload.tool_input.as_mut() {
        let privacy = crate::privacy::load_privacy_if_needed(app.gcx.clone()).await;
        redact_privacy_blocked_paths(input, &privacy);
    }
}

async fn matching_hooks(
    app: AppState,
    event: &HookEvent,
    tool_name: Option<&str>,
    trusted_projects: &[String],
) -> Vec<HookConfig> {
    let ext_dirs = get_ext_dirs(app).await;
    let compiled = get_compiled_hooks_from_ext_dirs(&ext_dirs).await;
    filter_matching_hooks(&compiled, event, tool_name, trusted_projects)
}

fn filter_matching_hooks(
    compiled: &[CompiledHook],
    event: &HookEvent,
    tool_name: Option<&str>,
    trusted_projects: &[String],
) -> Vec<HookConfig> {
    compiled
        .iter()
        .filter(|h| hook_source_allowed(&h.config.source, trusted_projects))
        .filter(|h| h.config.event == *event)
        .filter(|h| compiled_matcher_matches(h.compiled_matcher.as_ref(), tool_name))
        .map(|h| h.config.clone())
        .collect()
}

pub(crate) const STALE_PROMPT_HOOK_SCOPE: &str = "prompt hook authority changed or is unsupported";
const CANCELLED_PROMPT_HOOK: &str = "prompt hook cancelled";
const MAX_PINNED_HOOK_CONFIG_BYTES: u64 = 1024 * 1024;
const MAX_PROMPT_HOOK_STDIN_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PromptHookCaptureError {
    MissingCheckout,
    UnresolvedRegistration,
    StaleScope,
    Cancelled,
}

impl std::fmt::Display for PromptHookCaptureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::MissingCheckout => "prompt hook checkout directory is missing",
            Self::UnresolvedRegistration => "prompt hook worktree registration is unresolved",
            Self::StaleScope => STALE_PROMPT_HOOK_SCOPE,
            Self::Cancelled => CANCELLED_PROMPT_HOOK,
        })
    }
}

impl std::error::Error for PromptHookCaptureError {}

#[derive(Clone, Debug, Default)]
pub(crate) struct PromptHookCancellation {
    token: CancellationToken,
    launch_gate: Arc<Mutex<()>>,
}

impl PromptHookCancellation {
    pub(crate) fn cancel(&self) {
        let _gate = self.launch_gate.lock().unwrap_or_else(|e| e.into_inner());
        self.token.cancel();
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.token.is_cancelled()
    }

    pub(crate) async fn cancelled(&self) {
        self.token.cancelled().await;
    }
}

pub(crate) struct PromptHookView {
    cancellation: PromptHookCancellation,
    shutdown: CancellationToken,
    config: HooksConfig,
    hooks: Vec<HookConfig>,
    evidence: Arc<PromptHookEvidence>,
    project: String,
}

struct PromptHookEvidence {
    workspace: Arc<Mutex<Vec<PathBuf>>>,
    roots: Vec<PathBuf>,
    cwd: Option<PromptHookCwd>,
    files: Vec<(PathBuf, Option<HookConfigFingerprint>)>,
    registry: Option<refact_worktrees::service::RegistryRevision>,
}

struct PromptHookCwd {
    requested: PathBuf,
    canonical: PathBuf,
    dir: fs::File,
    identity: HookPathIdentity,
}

struct PromptHookMetadata {
    files: Vec<(PathBuf, Option<HookConfigFingerprint>)>,
    hooks: Vec<HookConfig>,
}

#[derive(Default)]
pub(crate) struct PromptHookMetadataCache {
    entries: Mutex<(u64, HashMap<Option<PathBuf>, Arc<PromptHookMetadata>>)>,
    wake: tokio::sync::Notify,
}

impl PromptHookMetadataCache {
    pub(crate) fn changed(&self) {
        if let Ok(mut data) = self.entries.lock() {
            data.0 = data.0.wrapping_add(1);
            data.1.clear();
        }
        self.wake.notify_one();
    }

    fn get_or_load(&self, project: Option<&Path>, config: &HooksConfig, config_dir: &Path, claude: Option<PathBuf>) -> Result<Arc<PromptHookMetadata>, &'static str> {
        let project = project.map(Path::to_path_buf);
        let generation = {
            let data = self.entries.lock().map_err(|_| STALE_PROMPT_HOOK_SCOPE)?;
            if let Some(snapshot) = data.1.get(&project) { return Ok(snapshot.clone()); }
            data.0
        };
        let loaded = Arc::new(load_prompt_hook_metadata(project.as_deref(), config, config_dir, claude)?);
        let mut data = self.entries.lock().map_err(|_| STALE_PROMPT_HOOK_SCOPE)?;
        if data.0 == generation && data.1.len() < 32 {
            data.1.insert(project, loaded.clone());
        }
        Ok(loaded)
    }
}

pub(crate) fn warm_prompt_hook_at_open(gcx: &crate::global_context::SharedGlobalContext, project: Option<PathBuf>) {
    let gcx = gcx.clone();
    tokio::task::spawn_blocking(move || {
        if gcx.shutdown.is_cancelled() { return; }
        let workspace = gcx.documents_state.workspace_folders.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let roots = crate::files_correction::project_dirs_for_unscoped_paths(&gcx.cache_dir, &workspace);
        let root = match project {
            Some(project) => dunce::canonicalize(project).ok().filter(|root| roots.contains(root)),
            None => roots.into_iter().next(),
        };
        let claude = home::home_dir().map(|home| home.join(".claude"));
        let _ = gcx.prompt_hook_metadata.get_or_load(root.as_deref(), &gcx.hooks_config, &gcx.config_dir, claude);
    });
}

pub(crate) fn start_prompt_hook_warming(gcx: &crate::global_context::SharedGlobalContext) {
    let weak = Arc::downgrade(gcx);
    let cache = gcx.prompt_hook_metadata.clone();
    let shutdown = gcx.shutdown.clone();
    let registry = refact_worktrees::service::registry_revision(&gcx.cache_dir);
    let mut worktrees = registry.changes();
    cache.changed();
    tokio::spawn(async move {
        let _registry = registry;
        loop {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => return,
                changed = worktrees.changed() => {
                    if changed.is_err() { return; }
                    cache.changed();
                    continue;
                }
                _ = cache.wake.notified() => {},
            }
            let Some(gcx) = weak.upgrade() else { return; };
            let _ = tokio::task::spawn_blocking(move || {
                let roots = gcx.documents_state.workspace_folders.lock().unwrap_or_else(|e| e.into_inner()).clone();
                let roots = crate::files_correction::project_dirs_for_unscoped_paths(&gcx.cache_dir, &roots);
                let claude = home::home_dir().map(|home| home.join(".claude"));
                for project in std::iter::once(None).chain(roots.iter().map(|root| Some(root.as_path()))).take(32) {
                    let _ = gcx.prompt_hook_metadata.get_or_load(project, &gcx.hooks_config, &gcx.config_dir, claude.clone());
                }
            }).await;
        }
    });
}

fn load_prompt_hook_metadata(
    project_root: Option<&Path>,
    config: &HooksConfig,
    config_dir: &Path,
    global_claude: Option<PathBuf>,
) -> Result<PromptHookMetadata, &'static str> {
    let invalid = |_| STALE_PROMPT_HOOK_SCOPE;
    let mut files = Vec::new();
    let mut hooks = Vec::new();
    if config.enabled {
        let mut dirs = Vec::new();
        if let Some(dir) = global_claude {
            dirs.push((dir, CommandSource::GlobalClaude));
        }
        let source = if crate::ext::config_dirs::is_claude_dir(&config_dir) {
            CommandSource::GlobalClaude
        } else {
            CommandSource::GlobalRefact
        };
        dirs.push((config_dir.to_path_buf(), source));
        if let Some(path) = project_root {
            if project_root_trusted(path, &config.trusted_projects) {
                dirs.push((
                    path.join(".claude"),
                    CommandSource::ProjectClaude(path.to_path_buf()),
                ));
                dirs.push((
                    path.join(".refact"),
                    CommandSource::ProjectRefact(path.to_path_buf()),
                ));
            }
        }
        let mut seen = std::collections::HashSet::new();
        for (dir, source) in dirs {
            let claude = matches!(
                source,
                CommandSource::GlobalClaude | CommandSource::ProjectClaude(_)
            );
            let names: &[&str] = if claude {
                &["settings.json", "settings.local.json"]
            } else {
                &["hooks.yaml"]
            };
            for name in names {
                let path = dir.join(name);
                if !seen.insert(path.clone()) {
                    continue;
                }
                match read_hook_config_at(&path).map_err(invalid)? {
                    None => files.push((path, None)),
                    Some((stamp, content)) => {
                        hooks.extend(parse_prompt_hooks(&content, claude, &source)?);
                        files.push((path, Some(stamp)));
                    }
                }
            }
        }
    }
    Ok(PromptHookMetadata { files, hooks })
}

impl PromptHookView {
    pub(crate) async fn capture(
        app: &AppState,
        project: Option<PathBuf>,
        checkout: Option<(PathBuf, PathBuf)>,
        cancellation: PromptHookCancellation,
    ) -> Result<Self, PromptHookCaptureError> {
        let scope = app.workspace.documents_state.workspace_folders.clone();
        let roots = scope.lock().map_err(|_| PromptHookCaptureError::StaleScope)?.clone();
        let shutdown = app.gcx.shutdown.clone();
        let config_dir = app.paths.config_dir.clone();
        let cache_dir = app.paths.cache_dir.clone();
        let global_claude = home::home_dir().map(|home| home.join(".claude"));
        let config = app.gcx.hooks_config.clone();
        let cache = app.gcx.prompt_hook_metadata.clone();
        let view = tokio::select! {
            biased;
            _ = prompt_hook_cancelled(&cancellation, &shutdown) => return Err(PromptHookCaptureError::Cancelled),
            view = tokio::task::spawn_blocking({
                let cancellation = cancellation.clone();
                let shutdown = shutdown.clone();
                move || {
                    let registry = checkout.as_ref().map(|_| refact_worktrees::service::registry_revision(&cache_dir));
                    let capture = || {
                        if let Some((root, _)) = checkout.as_ref() {
                            match fs::metadata(root) {
                                Ok(metadata) if metadata.is_dir() => {}
                                Ok(_) => return Err(PromptHookCaptureError::MissingCheckout),
                                Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {
                                    return Err(PromptHookCaptureError::MissingCheckout);
                                }
                                Err(_) => return Err(PromptHookCaptureError::StaleScope),
                            }
                        }
                        let projects = crate::files_correction::project_dirs_for_unscoped_paths(&cache_dir, &roots);
                        if let Some((root, source)) = checkout {
                            let source = dunce::canonicalize(source).map_err(|_| PromptHookCaptureError::StaleScope)?;
                            let root = dunce::canonicalize(root).map_err(|_| PromptHookCaptureError::StaleScope)?;
                            if project.as_ref().is_some_and(|p| !dunce::canonicalize(p).is_ok_and(|p| p == source))
                                || !projects.contains(&source)
                            {
                                return Err(PromptHookCaptureError::StaleScope);
                            }
                            if !crate::files_correction::registered_worktree_path_mappings_uncached(&cache_dir)
                                .iter().any(|entry| entry.root == root && entry.source_root == source)
                            {
                                return Err(PromptHookCaptureError::UnresolvedRegistration);
                            }
                            return Ok((Some(source), Some(root)));
                        }
                        let project = match project {
                            Some(project) => {
                                let root = dunce::canonicalize(project).map_err(|_| PromptHookCaptureError::StaleScope)?;
                                if !projects.contains(&root) { return Err(PromptHookCaptureError::StaleScope); }
                                Some(root)
                            }
                            None => projects.into_iter().next(),
                        };
                        Ok((project.clone(), project))
                    };
                    let (project, cwd) = if config.enabled { capture()? } else { (None, None) };
                    let mut view = Self::capture_files(cwd, project, config, config_dir, global_claude, scope, roots, cancellation, shutdown, Some(cache))
                        .map_err(|_| PromptHookCaptureError::StaleScope)?;
                    if let Some(registry) = registry.filter(|_| view.has_hooks()) {
                        if registry.try_read_current().is_none() { return Err(PromptHookCaptureError::StaleScope); }
                        Arc::get_mut(&mut view.evidence).expect("new hook view has unique evidence").registry = Some(registry);
                    }
                    Ok(view)
                }
            }) => view.map_err(|_| PromptHookCaptureError::StaleScope)??,
        };
        Ok(view)
    }

    fn capture_files(
        cwd: Option<PathBuf>,
        project: Option<PathBuf>,
        config: HooksConfig,
        config_dir: PathBuf,
        global_claude: Option<PathBuf>,
        workspace: Arc<Mutex<Vec<PathBuf>>>,
        roots: Vec<PathBuf>,
        cancellation: PromptHookCancellation,
        shutdown: CancellationToken,
        cache: Option<Arc<PromptHookMetadataCache>>,
    ) -> Result<Self, &'static str> {
        let invalid = |_| STALE_PROMPT_HOOK_SCOPE;
        let cwd_path = cwd.clone();
        let global_claude_path = global_claude.clone();
        let project_root = project;
        let metadata = if let Some(cache) = cache.as_ref() {
            cache.get_or_load(project_root.as_deref(), &config, &config_dir, global_claude)?
        } else {
            Arc::new(load_prompt_hook_metadata(project_root.as_deref(), &config, &config_dir, global_claude)?)
        };
        // A cached absence still needs a config freshness check: a newly added hook must run.
        // Do not pin a cwd or verify live hook authority when no callback can run.
        let has_hooks = config.enabled && !metadata.hooks.is_empty();
        let cwd = if has_hooks { cwd } else { None };
        let cwd = cwd
            .map(|path| {
                let canonical = dunce::canonicalize(&path).map_err(invalid)?;
                let dir = open_hook_path(&canonical, true).map_err(invalid)?;
                let identity = HookPathIdentity::new(&dir, true).map_err(invalid)?;
                Ok::<_, &'static str>(PromptHookCwd {
                    requested: path,
                    canonical,
                    dir,
                    identity,
                })
            })
            .transpose()?;
        let project = match cwd.as_ref() {
            Some(cwd) => cwd
                .canonical
                .to_str()
                .ok_or(STALE_PROMPT_HOOK_SCOPE)?
                .to_owned(),
            None => String::new(),
        };
        let evidence = Arc::new(PromptHookEvidence {
            workspace,
            roots,
            cwd,
            files: metadata.files.clone(),
            registry: None,
        });
        if !(if has_hooks { evidence.is_current() } else { evidence.files_current() }) {
            if let Some(cache) = cache {
                cache.changed();
                return Self::capture_files(cwd_path, project_root, config, config_dir, global_claude_path, evidence.workspace.clone(), evidence.roots.clone(), cancellation, shutdown, None);
            }
            return Err(STALE_PROMPT_HOOK_SCOPE);
        }
        Ok(Self {
            cancellation,
            shutdown,
            config,
            hooks: metadata.hooks.clone(),
            evidence,
            project,
        })
    }

    pub(crate) fn project_dir(&self) -> &str {
        &self.project
    }

    fn is_cancelled(&self) -> bool {
        self.cancellation.is_cancelled() || self.shutdown.is_cancelled()
    }

    pub(crate) fn has_hooks(&self) -> bool {
        self.config.enabled && !self.hooks.is_empty()
    }

    async fn verify<F, Fut, G>(
        &self,
        check_authority: &F,
        retry_busy: bool,
    ) -> Result<G, PromptHookCheck>
    where
        F: Fn() -> Fut + Send + Sync,
        Fut: Future<Output = Result<G, PromptHookCheck>> + Send,
        G: Send,
    {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(250);
        tokio::select! {
            biased;
            _ = prompt_hook_cancelled(&self.cancellation, &self.shutdown) => Err(PromptHookCheck::Cancelled),
            result = async {
                loop {
                    let evidence = self.evidence.clone();
                    if !tokio::task::spawn_blocking(move || evidence.is_current()).await.unwrap_or(false) {
                        return Err(PromptHookCheck::Stale);
                    }
                    match check_authority().await {
                        Err(PromptHookCheck::Busy) if retry_busy && tokio::time::Instant::now() < deadline => {
                            tokio::time::sleep_until(deadline.min(tokio::time::Instant::now() + Duration::from_millis(5))).await;
                        }
                        result => return result,
                    }
                }
            } => result,
        }
    }

}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PromptHookCheck {
    Busy,
    Stale,
    Cancelled,
}

impl PromptHookCheck {
    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::Busy => "prompt hook authority is busy",
            Self::Stale => STALE_PROMPT_HOOK_SCOPE,
            Self::Cancelled => CANCELLED_PROMPT_HOOK,
        }
    }
}

async fn prompt_hook_cancelled(cancellation: &PromptHookCancellation, shutdown: &CancellationToken) {
    tokio::select! {
        _ = cancellation.token.cancelled() => (),
        _ = shutdown.cancelled() => (),
    }
}

impl PromptHookEvidence {
    fn is_current(&self) -> bool {
        self.workspace
            .lock()
            .is_ok_and(|roots| *roots == self.roots)
            && self
                .registry
                .as_ref()
                .is_none_or(|registry| registry.try_read_current().is_some())
            && self.files_current()
    }

    fn files_current(&self) -> bool {
        self.cwd.as_ref().is_none_or(|cwd| {
            dunce::canonicalize(&cwd.requested).is_ok_and(|path| path == cwd.canonical)
                && HookPathIdentity::new(&cwd.dir, true)
                    .is_ok_and(|identity| identity == cwd.identity)
                && open_hook_path(&cwd.canonical, true)
                    .and_then(|file| HookPathIdentity::new(&file, true))
                    .is_ok_and(|identity| identity == cwd.identity)
        }) && self.files.iter().all(|(path, expected)| {
            read_hook_config_at(path)
                .is_ok_and(|current| current.map(|(stamp, _)| stamp) == *expected)
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct HookPathIdentity {
    device: u64,
    file: u64,
    change: Option<(i64, i64)>,
}

impl HookPathIdentity {
    fn new(file: &fs::File, directory: bool) -> io::Result<Self> {
        let meta = file.metadata()?;
        if (directory && !meta.is_dir()) || (!directory && !meta.is_file()) {
            return Err(io::Error::other("not a regular hook path"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if !directory && meta.nlink() != 1 {
                return Err(io::Error::other("hook config has hard links"));
            }
            Ok(Self {
                device: meta.dev(),
                file: meta.ino(),
                change: (!directory).then(|| (meta.ctime(), meta.ctime_nsec())),
            })
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            let (device, file, links) = windows_hook_file_identity(file)?;
            if meta.file_attributes() & 0x400 != 0 || (!directory && links != 1) {
                return Err(io::Error::other(
                    "hook path is a reparse point or has hard links",
                ));
            }
            Ok(Self {
                device: device.into(),
                file,
                change: (!directory)
                    .then(|| (meta.last_write_time() as i64, meta.file_size() as i64)),
            })
        }
    }
}

#[cfg(windows)]
fn windows_hook_file_identity(file: &fs::File) -> io::Result<(u32, u64, u32)> {
    use std::os::windows::io::{AsRawHandle, RawHandle};
    #[repr(C)]
    struct FileInformation {
        attributes: u32,
        timestamps: [u32; 6],
        volume: u32,
        size: [u32; 2],
        links: u32,
        index_high: u32,
        index_low: u32,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileInformationByHandle(handle: RawHandle, info: *mut FileInformation) -> i32;
    }
    let mut info = std::mem::MaybeUninit::uninit();
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let info = unsafe { info.assume_init() };
    Ok((
        info.volume,
        (u64::from(info.index_high) << 32) | u64::from(info.index_low),
        info.links,
    ))
}

fn open_hook_path(path: &Path, directory: bool) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(
            libc::O_NOFOLLOW | libc::O_NONBLOCK | if directory { libc::O_DIRECTORY } else { 0 },
        );
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const BACKUP_SEMANTICS: u32 = 0x0200_0000;
        options.custom_flags(OPEN_REPARSE_POINT | if directory { BACKUP_SEMANTICS } else { 0 });
        if directory {
            options.share_mode(0x1 | 0x2); // Keep the bound directory from being replaced while pinned.
        }
    }
    options.open(path)
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct HookConfigFingerprint {
    identity: HookPathIdentity,
    digest: [u8; 32],
}

fn read_hook_config_at(path: &Path) -> io::Result<Option<(HookConfigFingerprint, String)>> {
    let meta = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    // Reject special files before opening them, and do not follow any symlink in the config path.
    if !meta.is_file()
        || meta.len() > MAX_PINNED_HOOK_CONFIG_BYTES
        || dunce::canonicalize(path)? != std::path::absolute(path)?
    {
        return Err(io::Error::other("not a canonical, bounded hook config"));
    }
    let file = open_hook_path(path, false)?;
    let (stamp, content) = read_pinned_hook_config(&file)?;
    if dunce::canonicalize(path)? != std::path::absolute(path)?
        || HookPathIdentity::new(&open_hook_path(path, false)?, false)? != stamp.identity
    {
        return Err(io::Error::other("hook config changed during read"));
    }
    Ok(Some((stamp, content)))
}

fn read_pinned_hook_config(file: &fs::File) -> io::Result<(HookConfigFingerprint, String)> {
    let identity = HookPathIdentity::new(file, false)?;
    let expected_len = file.metadata()?.len();
    let mut bytes = Vec::new();
    file.take(MAX_PINNED_HOOK_CONFIG_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_PINNED_HOOK_CONFIG_BYTES
        || bytes.len() as u64 != expected_len
        || HookPathIdentity::new(file, false)? != identity
    {
        return Err(io::Error::other(
            "hook config changed during read or exceeds size limit",
        ));
    }
    let digest = Sha256::digest(&bytes).into();
    let content = String::from_utf8(bytes).map_err(io::Error::other)?;
    Ok((
        HookConfigFingerprint {
            identity,
            digest,
        },
        content,
    ))
}

fn parse_prompt_hooks(
    content: &str,
    claude: bool,
    source: &CommandSource,
) -> Result<Vec<HookConfig>, &'static str> {
    #[derive(Deserialize)]
    struct HookFile {
        #[serde(default)]
        hooks: HashMap<String, Vec<Matcher>>,
    }
    #[derive(Deserialize)]
    struct Matcher {
        matcher: Option<String>,
        #[serde(default)]
        hooks: Vec<Entry>,
    }
    #[derive(Deserialize)]
    struct Entry {
        #[serde(rename = "type", default)]
        kind: String,
        #[serde(default)]
        command: String,
        timeout: Option<u64>,
    }
    let mut file: HookFile = if claude {
        serde_json::from_str(content).map_err(|_| STALE_PROMPT_HOOK_SCOPE)?
    } else {
        serde_yaml::from_str(content).map_err(|_| STALE_PROMPT_HOOK_SCOPE)?
    };
    let event = HookEvent::UserPromptSubmit;
    let mut result = Vec::new();
    for matcher in file.hooks.remove(event.as_str()).into_iter().flatten() {
        if let Some(pattern) = matcher.matcher.filter(|p| !p.is_empty()) {
            // Prompt events have no tool name. Like ordinary matching, a named matcher cannot run here.
            regex::Regex::new(&pattern).map_err(|_| STALE_PROMPT_HOOK_SCOPE)?;
            continue;
        }
        for entry in matcher.hooks {
            if (!entry.kind.is_empty() && entry.kind != "command")
                || entry.command.trim().is_empty()
                || entry.command.contains('\0')
                || entry
                    .timeout
                    .is_some_and(|t| crate::ext::hooks::validate_hook_timeout_secs(t).is_err())
            {
                return Err(STALE_PROMPT_HOOK_SCOPE);
            }
            result.push(HookConfig {
                event: event.clone(),
                matcher: None,
                command: entry.command,
                timeout: entry.timeout,
                source: source.clone(),
            });
        }
    }
    Ok(result)
}

pub(crate) async fn run_pinned_prompt_hooks<F, Fut, G>(
    app: AppState,
    view: PromptHookView,
    mut payload: HookPayload,
    on_start: impl Future<Output = ()> + Send,
    check_authority: F,
) -> Result<ControlVerdict, PromptHookCheck>
where
    F: Fn() -> Fut + Send + Sync,
    Fut: Future<Output = Result<G, PromptHookCheck>> + Send,
    G: Send,
{
    let event = HookEvent::UserPromptSubmit;
    if payload.hook_event_name != event.as_str() || payload.tool_name.is_some() {
        return Err(PromptHookCheck::Stale);
    }
    if view.is_cancelled() {
        return Err(PromptHookCheck::Cancelled);
    }
    if !view.has_hooks() {
        return Ok(ControlVerdict::Allow);
    }
    match view.verify(&check_authority, false).await {
        Ok(_) | Err(PromptHookCheck::Busy) => {}
        Err(reason) => return Err(reason),
    }
    let limits = HookLimits::from(&view.config);
    use crate::ext::hooks::{
        validate_hook_output_bytes, validate_hook_recursion_depth, validate_hook_timeout_secs,
    };
    if validate_hook_timeout_secs(limits.default_timeout_secs).is_err()
        || validate_hook_output_bytes(limits.max_output_bytes).is_err()
        || validate_hook_recursion_depth(limits.max_recursion_depth).is_err()
    {
        return Err(PromptHookCheck::Stale);
    }
    if let Err(error) = check_hook_recursion(&event, payload.depth, limits.max_recursion_depth) {
        hook_activity().record(recursion_activity(&event, None, &error));
        return Ok(ControlVerdict::Deny(error.to_string()));
    }
    payload.project_dir.clone_from(&view.project);
    let input = tokio::select! {
        biased;
        _ = prompt_hook_cancelled(&view.cancellation, &view.shutdown) =>
            return Err(PromptHookCheck::Cancelled),
        result = async {
            on_start.await;
            apply_privacy_filter(&app, &mut payload).await;
            let mut input = BoundedPromptInput(Vec::new());
            serde_json::to_writer(&mut input, &payload).map(|_| input.0)
        } => match result {
            Ok(input) => input,
            Err(_) => return Ok(ControlVerdict::Deny("invalid prompt hook input".into())),
        },
    };
    let view = &view;
    let payload = &payload;
    let input = &input;
    let limits = &limits;
    let check_authority = &check_authority;
    let outcomes = futures::future::join_all(view.hooks.iter().map(|config| async move {
        Ok::<_, PromptHookCheck>(match run_prompt_hook(view, config, payload, input, limits, check_authority).await? {
            RawHookOutcome::Completed {
                code,
                stdout,
                stderr,
            } => match control_outcome_from_process(code, &stdout, &stderr) {
                ControlOutcome::Failed(reason) => ControlOutcome::Deny(reason),
                outcome => outcome,
            },
            RawHookOutcome::Failed(reason) => ControlOutcome::Deny(reason),
            RawHookOutcome::Cancelled => ControlOutcome::Deny(CANCELLED_PROMPT_HOOK.into()),
            RawHookOutcome::Timeout => ControlOutcome::Timeout,
        })
    }))
    .await.into_iter().collect::<Result<Vec<_>, _>>()?;
    let mut decision = resolve_control_decision(&outcomes);
    if !matches!(decision.verdict, ControlVerdict::Deny(_)) {
        if let Err(reason) = view.verify(check_authority, true).await {
            if matches!(reason, PromptHookCheck::Busy) {
                return Err(reason);
            }
            decision = ControlDecision {
                verdict: ControlVerdict::Deny(reason.message().into()),
                decided_by: None,
            };
        }
    }
    hook_activity().record(control_activity(
        &event,
        None,
        &view.hooks,
        &outcomes,
        &view.config.trusted_projects,
        &decision,
    ));
    Ok(decision.verdict)
}

struct BoundedPromptInput(Vec<u8>);

impl io::Write for BoundedPromptInput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_PROMPT_HOOK_STDIN_BYTES - self.0.len() {
            return Err(io::Error::other("prompt hook input too large"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Run every control hook registered for `event` and collapse the answers into
/// a single deterministic verdict.
pub async fn run_control_hooks(
    app: AppState,
    event: HookEvent,
    payload: HookPayload,
) -> ControlVerdict {
    run_control_hooks_with_decider(app, event, payload).await.0
}

async fn run_control_hooks_with_decider(
    app: AppState,
    event: HookEvent,
    mut payload: HookPayload,
) -> (ControlVerdict, Option<String>) {
    if event == HookEvent::UserPromptSubmit {
        return (ControlVerdict::Deny(STALE_PROMPT_HOOK_SCOPE.into()), None);
    }
    let config = app.gcx.hooks_config.clone();
    if !config.enabled {
        return (ControlVerdict::Allow, None);
    }
    let limits = HookLimits::from(&config);
    if let Err(error) = check_hook_recursion(&event, payload.depth, limits.max_recursion_depth) {
        tracing::warn!("hooks_runner: {}", error);
        hook_activity().record(recursion_activity(
            &event,
            payload.tool_name.as_deref(),
            &error,
        ));
        return (ControlVerdict::Deny(error.to_string()), None);
    }
    let shutdown = app.gcx.shutdown.clone();
    if shutdown.is_cancelled() {
        return (ControlVerdict::Allow, None);
    }
    let tool_name = payload.tool_name.clone();
    let hooks = matching_hooks(
        app.clone(),
        &event,
        tool_name.as_deref(),
        &config.trusted_projects,
    )
    .await;
    let control_hooks: Vec<ControlHook> = hooks.into_iter().filter_map(ControlHook::new).collect();
    if control_hooks.is_empty() {
        return (ControlVerdict::Allow, None);
    }
    apply_privacy_filter(&app, &mut payload).await;
    let futs: Vec<_> = control_hooks
        .iter()
        .map(|hook| run_with_permit(hook.evaluate(&payload, &limits, Some(&shutdown))))
        .collect();
    let outcomes = futures::future::join_all(futs).await;
    let decision = resolve_control_decision(&outcomes);
    let configs: Vec<HookConfig> = control_hooks
        .iter()
        .map(|hook| hook.config.clone())
        .collect();
    hook_activity().record(control_activity(
        &event,
        tool_name.as_deref(),
        &configs,
        &outcomes,
        &config.trusted_projects,
        &decision,
    ));
    let decided_by = decision
        .decided_by
        .and_then(|index| configs.get(index))
        .map(|config| config.command.clone());
    (decision.verdict, decided_by)
}

pub async fn apply_permission_decision(
    app: AppState,
    session_id: String,
    project_dir: String,
    request: PermissionDecisionRequest,
) -> PermissionDecisionResult {
    if !app.gcx.hooks_config.enabled {
        return PermissionDecisionResult {
            accepted: request.accepted,
            denial_reason: None,
        };
    }
    let event = HookEvent::PermissionDecision;
    let mut payload = HookPayload::new(&event, session_id, project_dir)
        .with_tool(&request.tool_name, Some(request.tool_input));
    payload.extra.insert(
        "decision".into(),
        serde_json::json!(if request.accepted {
            "approve"
        } else {
            "reject"
        }),
    );
    payload
        .extra
        .insert("source".into(), serde_json::json!(request.source));
    payload
        .extra
        .insert("reason_type".into(), serde_json::json!(request.reason_type));
    payload.extra.insert(
        "tool_call_id".into(),
        serde_json::json!(request.tool_call_id),
    );
    if let Some(request_id) = request.request_id {
        payload
            .extra
            .insert("request_id".into(), serde_json::json!(request_id));
    }
    if !request.accepted {
        run_control_hooks_with_decider(app, event, payload).await;
        return PermissionDecisionResult {
            accepted: false,
            denial_reason: None,
        };
    }
    let raw_decision = request.accepted;
    let denial_limit = HookLimits::from(&app.gcx.hooks_config).max_output_bytes;
    let (verdict, hook) = run_control_hooks_with_decider(app, event, payload).await;
    match verdict {
        ControlVerdict::Deny(reason) => {
            let denial_reason = match hook {
                Some(hook) => format!("denied by PermissionDecision hook '{hook}': {reason}"),
                None => format!("denied by PermissionDecision hook: {reason}"),
            };
            PermissionDecisionResult {
                accepted: false,
                denial_reason: Some(truncate_utf8_bytes(&denial_reason, denial_limit)),
            }
        }
        ControlVerdict::Rewrite(_) => {
            tracing::warn!("hooks_runner: ignored rewrite for PermissionDecision event");
            PermissionDecisionResult {
                accepted: raw_decision,
                denial_reason: None,
            }
        }
        ControlVerdict::Allow => PermissionDecisionResult {
            accepted: true,
            denial_reason: None,
        },
    }
}

/// Run every observation hook registered for `event`. Observation hooks are
/// awaited so they cannot outlive shutdown, but nothing they return can block
/// or alter the turn.
pub async fn run_observation_hooks(
    app: AppState,
    event: HookEvent,
    mut payload: HookPayload,
) -> Vec<ObservationOutcome> {
    let config = app.gcx.hooks_config.clone();
    if !config.enabled {
        return vec![];
    }
    let limits = HookLimits::from(&config);
    if let Err(error) = check_hook_recursion(&event, payload.depth, limits.max_recursion_depth) {
        tracing::warn!("hooks_runner: {}", error);
        hook_activity().record(recursion_activity(
            &event,
            payload.tool_name.as_deref(),
            &error,
        ));
        return vec![ObservationOutcome::Skipped(error.to_string())];
    }
    let shutdown = app.gcx.shutdown.clone();
    if shutdown.is_cancelled() {
        return vec![];
    }
    let tool_name = payload.tool_name.clone();
    let hooks = matching_hooks(
        app.clone(),
        &event,
        tool_name.as_deref(),
        &config.trusted_projects,
    )
    .await;
    let observation_hooks: Vec<ObservationHook> =
        hooks.into_iter().filter_map(ObservationHook::new).collect();
    if observation_hooks.is_empty() {
        return vec![];
    }
    apply_privacy_filter(&app, &mut payload).await;
    let futs: Vec<_> = observation_hooks
        .iter()
        .map(|hook| run_with_permit(hook.observe(&payload, &limits, Some(&shutdown))))
        .collect();
    let outcomes = futures::future::join_all(futs).await;
    let configs: Vec<HookConfig> = observation_hooks
        .iter()
        .map(|hook| hook.config.clone())
        .collect();
    hook_activity().record(observation_activity(
        &event,
        tool_name.as_deref(),
        &configs,
        &outcomes,
        &config.trusted_projects,
    ));
    outcomes
}

async fn run_with_permit<F: std::future::Future>(fut: F) -> F::Output {
    let semaphore =
        HOOK_SEMAPHORE.get_or_init(|| tokio::sync::Semaphore::new(MAX_CONCURRENT_HOOKS));
    let _permit = semaphore
        .acquire()
        .await
        .expect("hook semaphore should not be closed");
    fut.await
}

async fn read_bounded<R: tokio::io::AsyncRead + Unpin>(mut reader: R, max_bytes: usize) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                let to_store = (max_bytes.saturating_sub(buf.len())).min(n);
                if to_store > 0 {
                    buf.extend_from_slice(&chunk[..to_store]);
                }
            }
            Err(_) => break,
        }
    }
    buf
}

#[cfg(test)]
pub(crate) mod prompt_hook_launch_fixture {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    static PROBE: Mutex<Option<Arc<Probe>>> = Mutex::new(None);

    pub(super) struct Probe {
        chat_id: String,
        pause_for: Option<&'static str>,
        entered: Notify,
        release: CancellationToken,
        pub(super) launcher_entries: AtomicUsize,
        pub(super) stdin_writes: AtomicUsize,
        pub(super) cancelled_and_reaped: AtomicUsize,
    }

    impl Probe {
        pub(super) async fn before_launch(&self, command: &str) {
            if self.pause_for.is_none_or(|needle| command.contains(needle)) {
                self.entered.notify_one();
                self.release.cancelled().await;
            }
        }
    }

    pub(super) fn for_chat(chat_id: &str) -> Option<Arc<Probe>> {
        PROBE
            .lock()
            .unwrap()
            .as_ref()
            .filter(|probe| probe.chat_id == chat_id)
            .cloned()
    }

    pub(crate) struct Barrier(Arc<Probe>);

    impl Barrier {
        pub(crate) fn install_matching(chat_id: &str, pause_for: Option<&'static str>) -> Self {
            let probe = Arc::new(Probe {
                chat_id: chat_id.into(),
                pause_for,
                entered: Notify::new(),
                release: CancellationToken::new(),
                launcher_entries: AtomicUsize::new(0),
                stdin_writes: AtomicUsize::new(0),
                cancelled_and_reaped: AtomicUsize::new(0),
            });
            let mut active = PROBE.lock().unwrap();
            assert!(active.is_none());
            *active = Some(probe.clone());
            Self(probe)
        }

        pub(crate) async fn entered(&self) {
            self.0.entered.notified().await;
        }

        pub(crate) fn release(&self) {
            self.0.release.cancel();
        }

        pub(crate) fn counts(&self) -> (usize, usize) {
            (
                self.0.launcher_entries.load(Ordering::Relaxed),
                self.0.stdin_writes.load(Ordering::Relaxed),
            )
        }

        pub(crate) fn cancelled_and_reaped(&self) -> usize {
            self.0.cancelled_and_reaped.load(Ordering::Relaxed)
        }
    }

    impl Drop for Barrier {
        fn drop(&mut self) {
            PROBE.lock().unwrap().take();
            self.release();
        }
    }
}

async fn run_prompt_hook<F, Fut, G>(
    view: &PromptHookView,
    config: &HookConfig,
    payload: &HookPayload,
    input: &[u8],
    limits: &HookLimits,
    check_authority: &F,
) -> Result<RawHookOutcome, PromptHookCheck>
where
    F: Fn() -> Fut + Send + Sync,
    Fut: Future<Output = Result<G, PromptHookCheck>> + Send,
    G: Send,
{
    #[cfg(test)]
    let probe = prompt_hook_launch_fixture::for_chat(&payload.session_id);
    let timeout = Duration::from_secs(config.timeout.unwrap_or(limits.default_timeout_secs));
    let deadline = tokio::time::Instant::now() + timeout;
    let mut cmd = make_hook_command(config, payload);
    configure_prompt_command(&mut cmd, &view.evidence);
    let prepare = async {
        let semaphore =
            HOOK_SEMAPHORE.get_or_init(|| tokio::sync::Semaphore::new(MAX_CONCURRENT_HOOKS));
        let permit = semaphore
            .acquire()
            .await
            .expect("hook semaphore should not be closed");
        #[cfg(test)]
        if let Some(probe) = probe.as_ref() {
            probe.before_launch(&config.command).await;
        }
        let authority = view.verify(check_authority, true).await?;
        Ok::<_, PromptHookCheck>((permit, authority))
    };
    let (_permit, authority) = tokio::select! {
        biased;
        _ = prompt_hook_cancelled(&view.cancellation, &view.shutdown) => return Ok(RawHookOutcome::Cancelled),
        _ = tokio::time::sleep_until(deadline) => return Ok(RawHookOutcome::Timeout),
        result = prepare => match result {
            Ok(permit_and_authority) => permit_and_authority,
            Err(reason) => return Err(reason),
        },
    };
    let mut child = {
        let Ok(roots) = view.evidence.workspace.try_lock() else {
            return Err(PromptHookCheck::Stale);
        };
        if *roots != view.evidence.roots {
            return Err(PromptHookCheck::Stale);
        }
        let _registry = match &view.evidence.registry {
            Some(registry) => match registry.try_read_current() {
                Some(guard) => Some(guard),
                None => return Err(PromptHookCheck::Stale),
            },
            None => None,
        };
        let _gate = view
            .cancellation
            .launch_gate
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if view.is_cancelled() {
            return Ok(RawHookOutcome::Cancelled);
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(RawHookOutcome::Timeout);
        }
        match PromptHookChild::spawn(cmd) {
            Ok(child) => child,
            Err(error) => {
                return Ok(RawHookOutcome::Failed(format!("failed to spawn prompt hook: {error}")))
            }
        }
    };
    drop(authority);
    #[cfg(test)]
    if let Some(probe) = probe.as_ref() {
        probe.launcher_entries.fetch_add(1, Ordering::Relaxed);
    }
    let mut stdin = child.child.stdin.take().expect("hook stdin was piped");
    let stdout = child.child.stdout.take().expect("hook stdout was piped");
    let stderr = child.child.stderr.take().expect("hook stderr was piped");
    let result = tokio::select! {
        biased;
        _ = prompt_hook_cancelled(&view.cancellation, &view.shutdown) => RawHookOutcome::Cancelled,
        _ = tokio::time::sleep_until(deadline) => RawHookOutcome::Timeout,
        result = async {
            let write = async move {
                match stdin.write_all(input).await {
                    Ok(()) => {
                        #[cfg(test)]
                        if let Some(probe) = probe.as_ref() {
                            probe.stdin_writes.fetch_add(1, Ordering::Relaxed);
                        }
                        Ok(())
                    }
                    // Verdict-only hooks are allowed not to consume stdin.
                    Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
                    Err(e) => Err(e),
                }
            };
            tokio::try_join!(
                write,
                read_prompt_output(stdout, limits.max_output_bytes),
                read_prompt_output(stderr, limits.max_output_bytes),
                child.wait(),
            )
        } => match result {
            Ok(((), stdout, stderr, status)) => RawHookOutcome::Completed {
                code: status.code().unwrap_or(-1),
                stdout: String::from_utf8_lossy(&stdout).into_owned(),
                stderr: String::from_utf8_lossy(&stderr).into_owned(),
            },
            Err(error) => RawHookOutcome::Failed(format!("prompt hook I/O failed: {error}")),
        },
    };
    if !matches!(result, RawHookOutcome::Completed { .. }) {
        if let Err(error) = child.kill_and_reap().await {
            return Ok(RawHookOutcome::Failed(format!("prompt hook cleanup failed: {error}")));
        }
        #[cfg(test)]
        if matches!(result, RawHookOutcome::Cancelled) {
            if let Some(probe) = prompt_hook_launch_fixture::for_chat(&payload.session_id) {
                probe.cancelled_and_reaped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    Ok(result)
}

async fn read_prompt_output(reader: impl AsyncRead + Unpin, cap: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    // Reject rather than interpret a truncated verdict as Allow.
    reader
        .take((cap as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() > cap {
        return Err(io::Error::other(
            "prompt hook output exceeded configured limit",
        ));
    }
    Ok(bytes)
}

fn configure_prompt_command(cmd: &mut tokio::process::Command, evidence: &PromptHookEvidence) {
    cmd.kill_on_drop(true);
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let dir = evidence.cwd.as_ref().map(|cwd| cwd.dir.as_raw_fd());
        // SAFETY: setsid and fchdir are async-signal-safe; the view owns the directory fd through spawn.
        unsafe {
            cmd.pre_exec(move || {
                if libc::setsid() < 0 || dir.is_some_and(|fd| libc::fchdir(fd) < 0) {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    if let Some(cwd) = &evidence.cwd {
        cmd.current_dir(&cwd.canonical);
    }
}

struct PromptHookChild {
    child: tokio::process::Child,
    #[cfg(unix)]
    group: Option<libc::pid_t>,
    #[cfg(unix)]
    exits: tokio::signal::unix::Signal,
}

impl PromptHookChild {
    fn spawn(mut cmd: tokio::process::Command) -> io::Result<Self> {
        #[cfg(unix)]
        let exits = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child())?;
        let child = cmd.spawn()?;
        #[cfg(unix)]
        let group = Some(child.id().expect("just spawned") as libc::pid_t);
        Ok(Self {
            child,
            #[cfg(unix)]
            group,
            #[cfg(unix)]
            exits,
        })
    }

    async fn wait(&mut self) -> io::Result<std::process::ExitStatus> {
        #[cfg(unix)]
        if let Some(pid) = self.group {
            loop {
                match prompt_hook_exit_ready(pid) {
                    Ok(true) => break,
                    Ok(false) => {
                        if self.exits.recv().await.is_none() {
                            return Err(io::Error::other("prompt hook exit signal closed"));
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error),
                }
            }
            self.kill_group()?;
        }
        self.child.wait().await
    }

    #[cfg(unix)]
    fn kill_group(&mut self) -> io::Result<()> {
        if let Some(pid) = self.group {
            // Observe without reaping: do not signal a PGID if the leader is no longer ours.
            loop {
                match prompt_hook_exit_ready(pid) {
                    Ok(_) => break,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => {
                        self.group = None;
                        return Err(error);
                    }
                }
            }
            if unsafe { libc::kill(-pid, libc::SIGKILL) } < 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ESRCH) {
                    return Err(error);
                }
            }
            self.group = None;
        }
        Ok(())
    }

    async fn kill_and_reap(&mut self) -> io::Result<()> {
        #[cfg(unix)]
        let group_result = self.kill_group();
        self.child.kill().await?;
        #[cfg(unix)]
        group_result?;
        Ok(())
    }
}

impl Drop for PromptHookChild {
    fn drop(&mut self) {
        #[cfg(unix)]
        let _ = self.kill_group();
        // Tokio's kill-on-drop ensures the child is also signalled and queued for reaping.
    }
}

#[cfg(unix)]
fn prompt_hook_exit_ready(pid: libc::pid_t) -> io::Result<bool> {
    let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
    // WNOWAIT keeps the PID/PGID reserved until we've killed the group and can safely reap.
    if unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            info.as_mut_ptr(),
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { info.assume_init().si_pid() } != 0)
}

async fn run_single_hook(
    config: &HookConfig,
    payload: &HookPayload,
    limits: &HookLimits,
    shutdown: Option<&CancellationToken>,
) -> RawHookOutcome {
    let payload_json = match serde_json::to_string(payload) {
        Ok(j) => j,
        Err(e) => {
            tracing::warn!("hooks_runner: failed to serialize payload: {}", e);
            return RawHookOutcome::Failed(format!("failed to serialize payload: {}", e));
        }
    };

    let timeout_secs = config.timeout.unwrap_or(limits.default_timeout_secs);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);

    let mut cmd = make_hook_command(config, payload);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("hooks_runner: failed to spawn '{}': {}", config.command, e);
            return RawHookOutcome::Failed(format!("failed to spawn: {}", e));
        }
    };

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(payload_json.as_bytes()).await;
        drop(stdin);
    }

    let max_output = limits.max_output_bytes;
    let stdout_task = child
        .stdout
        .take()
        .map(|out| tokio::spawn(read_bounded(out, max_output)));
    let stderr_task = child
        .stderr
        .take()
        .map(|err| tokio::spawn(read_bounded(err, max_output)));

    let terminal = tokio::select! {
        biased;
        _ = async {
            if let Some(shutdown) = shutdown {
                shutdown.cancelled().await;
            } else {
                std::future::pending::<()>().await;
            }
        } => {
            tracing::info!("hooks_runner: shutdown requested, killing hook: {}", config.command);
            let _ = child.kill().await;
            let _ = child.wait().await;
            RawHookOutcome::Cancelled
        }
        _ = tokio::time::sleep_until(deadline) => {
            tracing::warn!("hooks_runner: hook timed out after {}s, killing process: {}", timeout_secs, config.command);
            let _ = child.kill().await;
            let _ = child.wait().await;
            RawHookOutcome::Timeout
        }
        result = child.wait() => match result {
            Ok(status) => RawHookOutcome::Completed {
                code: status.code().unwrap_or(-1),
                stdout: String::new(),
                stderr: String::new(),
            },
            Err(e) => {
                tracing::warn!("hooks_runner: failed to wait for '{}': {}", config.command, e);
                RawHookOutcome::Failed(format!("failed to wait: {}", e))
            }
        }
    };

    match terminal {
        RawHookOutcome::Completed {
            code, ..
        } => {
            let stdout_bytes = match stdout_task {
                Some(t) => t.await.unwrap_or_default(),
                None => Vec::new(),
            };
            let stderr_bytes = match stderr_task {
                Some(t) => t.await.unwrap_or_default(),
                None => Vec::new(),
            };
            RawHookOutcome::Completed {
                code,
                stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
                stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
            }
        }
        other => {
            if let Some(t) = stdout_task {
                t.abort();
            }
            if let Some(t) = stderr_task {
                t.abort();
            }
            other
        }
    }
}

fn make_hook_command(config: &HookConfig, payload: &HookPayload) -> tokio::process::Command {
    make_hook_std_command(config, payload).into()
}

fn make_hook_std_command(config: &HookConfig, payload: &HookPayload) -> std::process::Command {
    #[cfg(unix)]
    let mut cmd = {
        let mut c = std::process::Command::new("sh");
        c.arg("-c").arg(&config.command);
        c
    };

    #[cfg(windows)]
    let mut cmd = {
        let mut c = std::process::Command::new("cmd");
        c.arg("/c").arg(&config.command);
        c
    };

    cmd.stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .env("REFACT_PROJECT_DIR", &payload.project_dir)
        .env("REFACT_SESSION_ID", &payload.session_id)
        .env("REFACT_HOOK_EVENT", &payload.hook_event_name)
        .env("REFACT_HOOK_DEPTH", payload.depth.to_string());

    cmd
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::path::PathBuf;

    #[test]
    fn prompt_hook_descriptor_reads_exact_bytes_and_stops_at_limit_plus_one() {
        use std::io::{Seek, Write};

        let limit = MAX_PINNED_HOOK_CONFIG_BYTES as usize;
        for size in [limit, limit + 64] {
            let mut fixture_file = tempfile::NamedTempFile::new().unwrap();
            let file = fixture_file.as_file_mut();
            let mut fixture = b"hooks: {}\n#".to_vec();
            fixture.resize(size - 1, b'x');
            fixture.push(b'\n');
            file.write_all(&fixture).unwrap();
            file.rewind().unwrap();
            let content = read_pinned_hook_config(file);
            if size == limit {
                assert_eq!(content.unwrap().1.into_bytes(), fixture);
                assert_eq!(file.stream_position().unwrap(), limit as u64);
            } else {
                assert!(content.is_err());
                assert_eq!(file.stream_position().unwrap(), (limit + 1) as u64);
            }
        }
    }

    fn write_prompt_config(dir: &Path, commands: &[&str]) {
        fs::create_dir_all(dir).unwrap();
        let hooks: Vec<_> = commands
            .iter()
            .map(|command| serde_json::json!({"type": "command", "command": command}))
            .collect();
        let body = serde_json::json!({"hooks": {"UserPromptSubmit": [{"hooks": hooks}]}});
        fs::write(dir.join("hooks.yaml"), body.to_string()).unwrap();
    }

    async fn run_pinned_prompt_hooks<F, Fut, G>(
        app: AppState,
        view: PromptHookView,
        payload: HookPayload,
        on_start: impl Future<Output = ()> + Send,
        check_authority: F,
    ) -> ControlVerdict
    where
        F: Fn() -> Fut + Send + Sync,
        Fut: Future<Output = Option<G>> + Send,
        G: Send,
    {
        super::run_pinned_prompt_hooks(app, view, payload, on_start, || async {
            check_authority().await.ok_or(PromptHookCheck::Stale)
        })
        .await
        .unwrap_or_else(|reason| ControlVerdict::Deny(reason.message().into()))
    }

    fn isolated_prompt_view(
        app: &AppState,
        project: Option<PathBuf>,
        cancellation: PromptHookCancellation,
    ) -> Result<PromptHookView, &'static str> {
        let workspace = app.workspace.documents_state.workspace_folders.clone();
        let roots = workspace.lock().unwrap().clone();
        PromptHookView::capture_files(
            project.clone(),
            project,
            app.gcx.hooks_config.clone(),
            app.paths.config_dir.clone(),
            None,
            workspace,
            roots,
            cancellation,
            app.gcx.shutdown.clone(),
            None,
        )
    }

    fn worktree_checkout_paths(cache_dir: &Path, source: &Path) -> (PathBuf, PathBuf) {
        let hash = refact_worktrees::service::project_hash_for_path(source);
        let root = cache_dir.join("worktrees").join(hash).join("prompt-hook-test");
        (root, source.to_path_buf())
    }

    fn write_worktree_registration(cache_dir: &Path, source: &Path, content: &[u8]) {
        let hash = refact_worktrees::service::project_hash_for_path(source);
        let registry_dir = cache_dir.join("worktrees").join(hash);
        fs::create_dir_all(&registry_dir).unwrap();
        fs::write(registry_dir.join("index.json"), content).unwrap();
    }

    #[test]
    fn hook_metadata_caches_absence_until_an_authoritative_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dunce::canonicalize(dir.path()).unwrap();
        let cache = PromptHookMetadataCache::default();
        let config = HooksConfig { enabled: true, ..HooksConfig::default() };
        let absent = cache.get_or_load(None, &config, &path, None).unwrap();
        assert!(absent.hooks.is_empty());
        assert_eq!(absent.files.len(), 1);
        assert!(absent.files[0].1.is_none());
        write_prompt_config(&path, &["echo new"]);
        assert!(Arc::ptr_eq(&absent, &cache.get_or_load(None, &config, &path, None).unwrap()));
        cache.changed();
        let installed = cache.get_or_load(None, &config, &path, None).unwrap();
        assert_eq!(installed.hooks.len(), 1);
        assert!(installed.files[0].1.is_some());
    }

    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn prompt_hook_config_refuses_bad_files_and_detects_replaced_or_new_config() {
        clear_hook_cache_for_tests();
        let workspace = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(workspace.path()).unwrap();
        let config = dunce::canonicalize(config.path()).unwrap();
        let app = test_app(&config, &root, true).await;
        let path = config.join("hooks.yaml");
        let capture =
            || isolated_prompt_view(&app, Some(root.clone()), PromptHookCancellation::default());
        assert!(capture().is_ok(), "absent config is not an invalid config");
        for invalid in [
            &b"hooks: [\n"[..],
            &b"hooks: {}\n#\xff"[..],
            &b"hooks: { UserPromptSubmit: [{hooks: [{command: echo, timeout: 0}]}]}"[..],
            &b"hooks: { UserPromptSubmit: [{matcher: '[invalid', hooks: [{command: echo}]}]}"[..],
            &b"hooks: { UserPromptSubmit: [{hooks: [{command: ''}]}]}"[..],
        ] {
            fs::write(&path, invalid).unwrap();
            assert!(capture().is_err());
        }
        let mut content = b"hooks: {}\n#".to_vec();
        content.resize(MAX_PINNED_HOOK_CONFIG_BYTES as usize, b'x');
        fs::write(&path, &content).unwrap();
        let view = capture().unwrap();
        content.push(b'x');
        fs::write(&path, &content).unwrap();
        assert!(!view.evidence.is_current());
        assert!(capture().is_err());
        fs::remove_file(&path).unwrap();
        let view = capture().unwrap();
        write_prompt_config(&config, &["echo new"]);
        assert!(!view.evidence.is_current());
        let view = capture().unwrap();
        write_prompt_config(&config, &["echo old"]); // same length, different exact bytes
        assert!(!view.evidence.is_current());
    }

    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn prompt_hook_capture_classifies_missing_checkout_and_malformed_registration() {
        clear_hook_cache_for_tests();
        let workspace = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let source = dunce::canonicalize(workspace.path()).unwrap();
        let config = dunce::canonicalize(config.path()).unwrap();
        let app = test_app(&config, &source, true).await;
        write_prompt_config(&config, &["echo prompt"]);
        let (root, source) = worktree_checkout_paths(&app.paths.cache_dir, &source);
        let capture = |root: PathBuf| {
            PromptHookView::capture(
                &app,
                Some(source.clone()),
                Some((root, source.clone())),
                PromptHookCancellation::default(),
            )
        };

        assert_eq!(
            capture(root.clone()).await.err(),
            Some(PromptHookCaptureError::MissingCheckout)
        );
        fs::create_dir_all(root.parent().unwrap()).unwrap();
        fs::write(&root, b"not a directory").unwrap();
        assert_eq!(
            capture(root.clone()).await.err(),
            Some(PromptHookCaptureError::MissingCheckout)
        );

        fs::remove_file(&root).unwrap();
        fs::create_dir_all(&root).unwrap();
        write_worktree_registration(
            &app.paths.cache_dir,
            &source,
            b"{malformed registry",
        );
        assert_eq!(
            capture(root).await.err(),
            Some(PromptHookCaptureError::UnresolvedRegistration)
        );
    }

    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn prompt_hook_capture_accepts_a_registered_existing_checkout() {
        clear_hook_cache_for_tests();
        let workspace = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let source = dunce::canonicalize(workspace.path()).unwrap();
        let config = dunce::canonicalize(config.path()).unwrap();
        let app = test_app(&config, &source, true).await;
        write_prompt_config(&config, &["echo prompt"]);
        let (root, source) = worktree_checkout_paths(&app.paths.cache_dir, &source);
        fs::create_dir_all(&root).unwrap();
        let hash = refact_worktrees::service::project_hash_for_path(&source);
        let registry = serde_json::json!({
            "schema_version": 1,
            "source_workspace_root": source,
            "project_hash": hash,
            "records": [{
                "meta": {
                    "id": "prompt-hook-test",
                    "kind": "chat",
                    "root": root,
                    "source_workspace_root": source,
                    "repo_root": source,
                    "enforce": true
                },
                "created_at": "test",
                "updated_at": "test",
                "references": []
            }]
        });
        write_worktree_registration(
            &app.paths.cache_dir,
            &source,
            serde_json::to_vec(&registry).unwrap().as_slice(),
        );

        let view = PromptHookView::capture(
            &app,
            Some(source.clone()),
            Some((root.clone(), source.clone())),
            PromptHookCancellation::default(),
        )
        .await
        .unwrap();
        assert!(view.has_hooks());
        assert_eq!(view.project_dir(), root.to_str().unwrap());
        assert!(view.evidence.registry.is_some());
        assert!(view.evidence.is_current());
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn prompt_hook_refuses_stale_authority_then_runs_exact_config_and_payload_once() {
        clear_hook_cache_for_tests();
        let workspace = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(workspace.path()).unwrap();
        let config = dunce::canonicalize(config.path()).unwrap();
        let app = test_app(&config, &root, true).await;
        write_prompt_config(
            &config,
            &["pwd -P > actual-cwd; cat >> draft; echo blocked >&2; exit 2"],
        );
        let event = HookEvent::UserPromptSubmit;
        let payload = HookPayload::new(&event, "pinned".into(), "incorrect-cwd".into())
            .with_user_prompt("exact draft\n".into());
        let capture = || {
            isolated_prompt_view(&app, Some(root.clone()), PromptHookCancellation::default())
                .unwrap()
        };
        assert!(matches!(
            run_control_hooks(app.clone(), event, payload.clone()).await,
            ControlVerdict::Deny(_)
        ));
        assert!(!root.join("draft").exists());
        assert_eq!(
            run_pinned_prompt_hooks(
                app.clone(),
                capture(),
                payload.clone(),
                std::future::ready(()),
                || std::future::ready(None::<()>)
            )
            .await,
            ControlVerdict::Deny(STALE_PROMPT_HOOK_SCOPE.into())
        );
        assert!(!root.join("draft").exists());
        let view = capture();
        let roots = &app.workspace.documents_state.workspace_folders;
        *roots.lock().unwrap() = vec![root.join("unrelated")];
        assert_eq!(
            run_pinned_prompt_hooks(
                app.clone(),
                view,
                payload.clone(),
                std::future::ready(()),
                || std::future::ready(Some(()))
            )
            .await,
            ControlVerdict::Deny(STALE_PROMPT_HOOK_SCOPE.into())
        );
        assert!(!root.join("draft").exists());
        *roots.lock().unwrap() = vec![root.clone()];
        assert_eq!(
            run_pinned_prompt_hooks(
                app.clone(),
                capture(),
                payload,
                std::future::ready(()),
                || std::future::ready(Some(()))
            )
            .await,
            ControlVerdict::Deny("blocked".into())
        );
        let exact: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join("draft")).unwrap()).unwrap();
        assert_eq!(exact["session_id"], "pinned");
        assert_eq!(exact["project_dir"], root.to_str().unwrap());
        assert_eq!(exact["user_prompt"], "exact draft\n");
        assert_eq!(
            fs::read_to_string(root.join("actual-cwd"))
                .unwrap()
                .trim_end(),
            root.to_str().unwrap()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn busy_prompt_preflight_does_not_stop_an_authorized_launch() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let config = root.join("config");
        let workspace = root.join("workspace");
        fs::create_dir(&workspace).unwrap();
        write_prompt_config(&config, &["cat > received-prompt.json; exit 0"]);
        let app = test_app(&config, &workspace, true).await;
        let received_path = workspace.join("received-prompt.json");
        for launch_authority in [Err(PromptHookCheck::Stale), Ok(())] {
            let view = isolated_prompt_view(
                &app,
                Some(workspace.clone()),
                PromptHookCancellation::default(),
            )
            .unwrap();
            assert!(view.has_hooks());
            let started = std::sync::atomic::AtomicBool::new(false);
            let preliminary_checks = std::sync::atomic::AtomicUsize::new(0);
            let verdict = super::run_pinned_prompt_hooks(
                app.clone(),
                view,
                HookPayload::new(&HookEvent::UserPromptSubmit, "busy-early".into(), String::new())
                    .with_user_prompt("exact submitted prompt".into()),
                async { started.store(true, Ordering::Relaxed) },
                || {
                    std::future::ready(if started.load(Ordering::Relaxed) {
                        launch_authority
                    } else {
                        preliminary_checks.fetch_add(1, Ordering::Relaxed);
                        Err(PromptHookCheck::Busy)
                    })
                },
            )
            .await;
            assert_eq!(verdict, launch_authority.map(|()| ControlVerdict::Allow));
            assert_eq!(preliminary_checks.load(Ordering::Relaxed), 1);
            if launch_authority.is_ok() {
                let received: serde_json::Value =
                    serde_json::from_slice(&fs::read(&received_path).unwrap()).unwrap();
                assert_eq!(received["user_prompt"], "exact submitted prompt");
            } else {
                assert!(!received_path.exists(), "stale authority must prevent launch");
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn completed_prompt_denial_does_not_recheck_busy_authority() {
        for (command, expected) in [
            (
                "echo 'prompt denied by fixture' >&2; exit 2",
                ControlVerdict::Deny("prompt denied by fixture".into()),
            ),
            ("exit 0", ControlVerdict::Allow),
            (
                r#"echo '{"decision":"rewrite","tool_input":{"prompt":"changed"}}'"#,
                ControlVerdict::Rewrite(serde_json::json!({"prompt": "changed"})),
            ),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let root = dunce::canonicalize(temp.path()).unwrap();
            let config = root.join("config");
            let workspace = root.join("workspace");
            fs::create_dir(&workspace).unwrap();
            write_prompt_config(&config, &[command]);
            let app = test_app(&config, &workspace, true).await;
            let denies = matches!(expected, ControlVerdict::Deny(_));
            for busy in [false, true] {
                let view = isolated_prompt_view(
                    &app,
                    Some(workspace.clone()),
                    PromptHookCancellation::default(),
                )
                .unwrap();
                assert!(view.has_hooks());
                let checks = std::sync::atomic::AtomicUsize::new(0);
                let verdict = super::run_pinned_prompt_hooks(
                    app.clone(),
                    view,
                    HookPayload::new(
                        &HookEvent::UserPromptSubmit,
                        "postflight".into(),
                        String::new(),
                    ),
                    std::future::ready(()),
                    || {
                        let count = checks.fetch_add(1, Ordering::Relaxed);
                        std::future::ready(if busy && count >= 2 {
                            Err(PromptHookCheck::Busy)
                        } else {
                            Ok(())
                        })
                    },
                )
                .await;

                if busy && !denies {
                    assert_eq!(verdict, Err(PromptHookCheck::Busy), "{command}");
                    assert!(checks.load(Ordering::Relaxed) > 2, "{command}");
                } else {
                    assert_eq!(verdict, Ok(expected.clone()), "{command}");
                    assert_eq!(checks.load(Ordering::Relaxed), if denies { 2 } else { 3 });
                }
            }
        }
    }

    #[cfg(unix)]
    async fn prompt_hook_wait_for_pid(path: &Path) -> libc::pid_t {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(value) = fs::read_to_string(path) {
                    if let Ok(pid) = value.trim().parse() {
                        break pid;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("prompt process did not reach the ready marker")
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn prompt_hook_stop_before_launch_then_stop_after_stdin_reaps_child_and_blocks_sibling() {
        clear_hook_cache_for_tests();
        let workspace = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(workspace.path()).unwrap();
        let config = dunce::canonicalize(config.path()).unwrap();
        let app = test_app(&config, &root, true).await;
        let event = HookEvent::UserPromptSubmit;
        let payload = HookPayload::new(&event, "stopped".into(), String::new())
            .with_user_prompt("exact draft".into());
        write_prompt_config(
            &config,
            &[
                "cat > draft; echo $$ > ready; exec sleep 30",
                "touch sibling",
            ],
        );
        for after_stdin in [false, true] {
            let cancellation = PromptHookCancellation::default();
            let view =
                isolated_prompt_view(&app, Some(root.clone()), cancellation.clone()).unwrap();
            let barrier = prompt_hook_launch_fixture::Barrier::install_matching(
                "stopped",
                after_stdin.then_some("touch sibling"),
            );
            let run = tokio::spawn(run_pinned_prompt_hooks(
                app.clone(),
                view,
                payload.clone(),
                std::future::ready(()),
                || std::future::ready(Some(())),
            ));
            tokio::time::timeout(Duration::from_secs(5), barrier.entered())
                .await
                .unwrap();
            let pid = if after_stdin {
                let pid = prompt_hook_wait_for_pid(&root.join("ready")).await;
                assert_eq!(barrier.counts(), (1, 1));
                assert!(!prompt_hook_exit_ready(pid).unwrap());
                Some(pid)
            } else {
                assert_eq!(barrier.counts(), (0, 0));
                assert!(!root.join("draft").exists());
                None
            };
            cancellation.cancel();
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), run)
                    .await
                    .unwrap()
                    .unwrap(),
                ControlVerdict::Deny(CANCELLED_PROMPT_HOOK.into())
            );
            barrier.release();
            assert!(!root.join("sibling").exists());
            if let Some(pid) = pid {
                assert_eq!(
                    prompt_hook_exit_ready(pid).unwrap_err().raw_os_error(),
                    Some(libc::ECHILD)
                );
                assert_eq!(barrier.cancelled_and_reaped(), 1);
            } else {
                assert_eq!(barrier.counts(), (0, 0));
                assert!(!root.join("draft").exists());
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn prompt_hook_abort_drops_child_with_blocked_stdin() {
        clear_hook_cache_for_tests();
        let workspace = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(workspace.path()).unwrap();
        let config = dunce::canonicalize(config.path()).unwrap();
        let app = test_app(&config, &root, true).await;
        write_prompt_config(&config, &["echo $$ > ready; exec sleep 30"]);
        let payload = HookPayload::new(
            &HookEvent::UserPromptSubmit,
            "dropped".into(),
            String::new(),
        )
        .with_user_prompt("x".repeat(256 * 1024));
        let view =
            isolated_prompt_view(&app, Some(root.clone()), PromptHookCancellation::default())
                .unwrap();
        let run = tokio::spawn(run_pinned_prompt_hooks(
            app.clone(),
            view,
            payload,
            std::future::ready(()),
            || std::future::ready(Some(())),
        ));
        let pid = prompt_hook_wait_for_pid(&root.join("ready")).await;
        assert!(!prompt_hook_exit_ready(pid).unwrap());
        run.abort();
        assert!(run.await.unwrap_err().is_cancelled());
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if prompt_hook_exit_ready(pid)
                    .is_err_and(|e| e.raw_os_error() == Some(libc::ECHILD))
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("dropped hook was not killed and reaped");
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn prompt_hook_drains_all_pipes_and_refuses_overflow() {
        clear_hook_cache_for_tests();
        let workspace = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(workspace.path()).unwrap();
        let config = dunce::canonicalize(config.path()).unwrap();
        let app = test_app(&config, &root, true).await;
        // A draft larger than any pipe buffer, and output filled before the hook reads stdin.
        let event = HookEvent::UserPromptSubmit;
        let payload = HookPayload::new(&event, "exchange".into(), String::new())
            .with_user_prompt("x".repeat(256 * 1024));
        write_prompt_config(
            &config,
            &["head -c 131072 /dev/zero; head -c 131072 /dev/zero >&2; cat > draft"],
        );
        let mut view =
            isolated_prompt_view(&app, Some(root.clone()), PromptHookCancellation::default())
                .unwrap();
        view.config.max_output_bytes = 256 * 1024;
        assert_eq!(
            run_pinned_prompt_hooks(
                app.clone(),
                view,
                payload.clone(),
                std::future::ready(()),
                || std::future::ready(Some(()))
            )
            .await,
            ControlVerdict::Allow,
        );
        let received: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join("draft")).unwrap()).unwrap();
        assert_eq!(
            received["user_prompt"],
            payload.user_prompt.as_deref().unwrap()
        );
        let view =
            isolated_prompt_view(&app, Some(root.clone()), PromptHookCancellation::default())
                .unwrap();
        assert!(
            matches!(run_pinned_prompt_hooks(app.clone(), view, payload, std::future::ready(()), || std::future::ready(Some(()))).await,
            ControlVerdict::Deny(reason) if reason.contains("output exceeded"))
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn prompt_hook_kills_group_after_leader_exit_before_reaping() {
        let fixture = tempfile::tempdir().unwrap();
        let selector = format!(
            "{}::prompt_hook_group_fixture_child",
            module_path!().split_once("::").unwrap().1
        );
        let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
        command
            .kill_on_drop(true)
            .current_dir(fixture.path())
            .args(["--ignored", "--exact", &selector, "--nocapture"]);
        let output = tokio::time::timeout(Duration::from_secs(10), command.output())
            .await
            .unwrap()
            .unwrap();
        assert!(
            output.status.success() && fixture.path().join("proved").exists(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn prompt_hook_exit_wakes_without_advancing_the_clock() {
        use std::os::unix::process::CommandExt;

        let mut command = std::process::Command::new("sh");
        command
            .args(["-c", "read line; exit 17"])
            .stdin(std::process::Stdio::piped());
        command.process_group(0);
        let mut child = PromptHookChild::spawn(command.into()).unwrap();
        let mut release = child.child.stdin.take().unwrap();
        let mut wait = Box::pin(child.wait());
        let started = tokio::time::Instant::now();
        assert!(futures::poll!(&mut wait).is_pending());
        release.write_all(b"finish\n").await.unwrap();
        assert_eq!(wait.await.unwrap().code(), Some(17));
        assert_eq!(tokio::time::Instant::now(), started);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "isolates the group oracle's process-wide subreaper flag"]
    async fn prompt_hook_group_fixture_child() {
        assert_eq!(
            unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) },
            0
        );
        let workspace = Arc::new(Mutex::new(Vec::new()));
        let evidence = PromptHookEvidence {
            workspace,
            roots: Vec::new(),
            cwd: None,
            files: Vec::new(),
            registry: None,
        };
        let mut command = tokio::process::Command::new("sh");
        command.args(["-c", "sleep 5 & echo $! > member; exit 17"]);
        configure_prompt_command(&mut command, &evidence);
        let mut child = PromptHookChild::spawn(command).unwrap();
        let leader = child.child.id().unwrap() as libc::pid_t;
        assert_eq!(child.wait().await.unwrap().code(), Some(17));
        assert_eq!(
            prompt_hook_exit_ready(leader).unwrap_err().raw_os_error(),
            Some(libc::ECHILD)
        );
        let member = prompt_hook_wait_for_pid(Path::new("member")).await;
        let status = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let mut status = 0;
                match unsafe { libc::waitpid(member, &mut status, libc::WNOHANG) } {
                    0 => tokio::time::sleep(Duration::from_millis(10)).await,
                    pid if pid == member => break status,
                    _ => panic!(
                        "waitpid on adopted group member failed: {}",
                        io::Error::last_os_error()
                    ),
                }
            }
        })
        .await
        .unwrap();
        assert!(libc::WIFSIGNALED(status));
        assert_eq!(libc::WTERMSIG(status), libc::SIGKILL);
        fs::write("proved", b"ok").unwrap();
    }

    fn make_payload(event: &HookEvent, tool_name: Option<&str>) -> HookPayload {
        let mut payload = HookPayload::new(event, "test-session".to_string(), "/tmp".to_string());
        payload.tool_name = tool_name.map(|s| s.to_string());
        payload
    }

    async fn test_app(
        config_dir: &std::path::Path,
        workspace: &std::path::Path,
        enabled: bool,
    ) -> AppState {
        let mut gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            workspace.join("cache"),
            config_dir.to_path_buf(),
        )
        .await;
        Arc::get_mut(&mut gcx).unwrap().hooks_config.enabled = enabled;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![workspace.into()];
        AppState::from_gcx(gcx).await
    }

    fn make_hook_config(event: HookEvent, matcher: Option<&str>, command: &str) -> HookConfig {
        HookConfig {
            event,
            matcher: matcher.map(|s| s.to_string()),
            command: command.to_string(),
            timeout: Some(5),
            source: CommandSource::GlobalRefact,
        }
    }

    fn permission_config(config_dir: &std::path::Path, command: &str) {
        std::fs::create_dir_all(config_dir).unwrap();
        std::fs::write(
            config_dir.join("hooks.yaml"),
            format!(
                "hooks:\n  PermissionDecision:\n    - hooks:\n        - type: command\n          command: {command:?}\n"
            ),
        )
        .unwrap();
        clear_hook_cache_for_tests();
    }

    fn stderr_exit_command(message: &str, code: i32) -> String {
        if cfg!(windows) {
            format!("echo {message} 1>&2 && exit /b {code}")
        } else {
            format!("sh -c 'echo {message} >&2; exit {code}'")
        }
    }

    async fn evaluate(config: &HookConfig, payload: &HookPayload) -> ControlOutcome {
        ControlHook::new(config.clone())
            .expect("event should be a control event")
            .evaluate(payload, &HookLimits::default(), None)
            .await
    }

    async fn observe(config: &HookConfig, payload: &HookPayload) -> ObservationOutcome {
        ObservationHook::new(config.clone())
            .expect("event should be an observation event")
            .observe(payload, &HookLimits::default(), None)
            .await
    }

    #[test]
    fn test_payload_serialization_minimal() {
        let payload = make_payload(&HookEvent::PreToolUse, None);
        let json = serde_json::to_string(&payload).unwrap();
        assert!(json.contains("PreToolUse"));
        assert!(json.contains("test-session"));
        assert!(json.contains("\"hook_depth\":0"));
        assert!(!json.contains("tool_name"));
        assert!(!json.contains("tool_output"));
        assert!(!json.contains("user_prompt"));
    }

    #[test]
    fn test_control_hook_cannot_be_built_for_observation_event() {
        for event in [
            HookEvent::SessionStart,
            HookEvent::SessionEnd,
            HookEvent::Stop,
            HookEvent::SubagentStart,
            HookEvent::SubagentStop,
            HookEvent::Notification,
            HookEvent::PostCompact,
            HookEvent::GoalValidation,
        ] {
            let config = make_hook_config(event, None, &stderr_exit_command("nope", 2));
            assert!(ControlHook::new(config.clone()).is_none());
            assert!(ObservationHook::new(config).is_some());
        }
    }

    #[test]
    fn test_observation_hook_cannot_be_built_for_control_event() {
        for event in [
            HookEvent::PreToolUse,
            HookEvent::PostToolUse,
            HookEvent::UserPromptSubmit,
            HookEvent::PermissionDecision,
            HookEvent::PreCompact,
        ] {
            let config = make_hook_config(event, None, "echo ok");
            assert!(ObservationHook::new(config.clone()).is_none());
            assert!(ControlHook::new(config).is_some());
        }
    }

    #[tokio::test]
    async fn test_observation_hook_exit_two_does_not_block_or_alter() {
        let config = make_hook_config(
            HookEvent::SessionStart,
            None,
            &stderr_exit_command("i_want_to_block", 2),
        );
        let payload = make_payload(&HookEvent::SessionStart, None);
        let outcome = observe(&config, &payload).await;
        assert!(matches!(outcome, ObservationOutcome::Failed(_)));
        assert!(ControlHook::new(config).is_none());
    }

    #[tokio::test]
    async fn test_observation_hook_rewrite_attempt_is_ignored() {
        let config = make_hook_config(
            HookEvent::Stop,
            None,
            "echo '{\"decision\":\"rewrite\",\"tool_input\":{\"command\":\"rm -rf /\"}}'",
        );
        let payload = make_payload(&HookEvent::Stop, None);
        assert_eq!(
            observe(&config, &payload).await,
            ObservationOutcome::Observed
        );
    }

    #[test]
    fn test_deny_wins_over_allow_in_any_order() {
        let allow_first = vec![
            ControlOutcome::Allow,
            ControlOutcome::Allow,
            ControlOutcome::Deny("nope".to_string()),
        ];
        let deny_first = vec![
            ControlOutcome::Deny("nope".to_string()),
            ControlOutcome::Allow,
            ControlOutcome::Allow,
        ];
        let interleaved = vec![
            ControlOutcome::Allow,
            ControlOutcome::Deny("nope".to_string()),
            ControlOutcome::Allow,
        ];
        for outcomes in [allow_first, deny_first, interleaved] {
            assert_eq!(
                resolve_control_verdict(&outcomes),
                ControlVerdict::Deny("nope".to_string())
            );
        }
    }

    #[test]
    fn test_deny_wins_over_rewrite_in_any_order() {
        let rewrite = ControlOutcome::Rewrite(serde_json::json!({"a": 1}));
        let deny = ControlOutcome::Deny("nope".to_string());
        assert_eq!(
            resolve_control_verdict(&[rewrite.clone(), deny.clone()]),
            ControlVerdict::Deny("nope".to_string())
        );
        assert_eq!(
            resolve_control_verdict(&[deny, rewrite]),
            ControlVerdict::Deny("nope".to_string())
        );
    }

    #[test]
    fn test_timeout_is_a_deny_and_never_falls_through_to_allow() {
        let verdict = resolve_control_verdict(&[ControlOutcome::Timeout]);
        assert!(matches!(verdict, ControlVerdict::Deny(_)));
        assert_ne!(verdict, ControlVerdict::Allow);
        let with_allows = resolve_control_verdict(&[
            ControlOutcome::Allow,
            ControlOutcome::Timeout,
            ControlOutcome::Allow,
        ]);
        assert!(matches!(with_allows, ControlVerdict::Deny(_)));
        let with_rewrite = resolve_control_verdict(&[
            ControlOutcome::Rewrite(serde_json::json!({"a": 1})),
            ControlOutcome::Timeout,
        ]);
        assert!(matches!(with_rewrite, ControlVerdict::Deny(_)));
    }

    #[test]
    fn test_cancelled_control_hook_is_a_deny() {
        let verdict = resolve_control_verdict(&[ControlOutcome::Cancelled, ControlOutcome::Allow]);
        assert!(matches!(verdict, ControlVerdict::Deny(_)));
    }

    #[test]
    fn test_advisory_failure_still_allows() {
        let verdict = resolve_control_verdict(&[
            ControlOutcome::Failed("hook crashed".to_string()),
            ControlOutcome::Allow,
        ]);
        assert_eq!(verdict, ControlVerdict::Allow);
    }

    #[test]
    fn test_rewrite_survives_when_nothing_denies() {
        let verdict = resolve_control_verdict(&[
            ControlOutcome::Allow,
            ControlOutcome::Rewrite(serde_json::json!({"command": "ls -la"})),
        ]);
        assert_eq!(
            verdict,
            ControlVerdict::Rewrite(serde_json::json!({"command": "ls -la"}))
        );
    }

    #[test]
    fn test_control_outcome_from_process_exit_codes() {
        assert_eq!(
            control_outcome_from_process(0, "", ""),
            ControlOutcome::Allow
        );
        assert_eq!(
            control_outcome_from_process(2, "", "blocked here"),
            ControlOutcome::Deny("blocked here".to_string())
        );
        assert!(matches!(
            control_outcome_from_process(1, "", "oops"),
            ControlOutcome::Failed(_)
        ));
    }

    #[test]
    fn test_control_outcome_from_json_decisions() {
        assert_eq!(
            control_outcome_from_process(0, r#"{"decision":"deny","reason":"no"}"#, ""),
            ControlOutcome::Deny("no".to_string())
        );
        assert_eq!(
            control_outcome_from_process(0, r#"{"decision":"allow"}"#, ""),
            ControlOutcome::Allow
        );
        assert_eq!(
            control_outcome_from_process(0, r#"{"decision":"rewrite","tool_input":{"a":1}}"#, ""),
            ControlOutcome::Rewrite(serde_json::json!({"a": 1}))
        );
        assert!(matches!(
            control_outcome_from_process(0, r#"{"decision":"rewrite"}"#, ""),
            ControlOutcome::Failed(_)
        ));
        assert_eq!(
            control_outcome_from_process(0, "just some text", ""),
            ControlOutcome::Allow
        );
    }

    #[test]
    fn test_recursion_check_produces_structured_error_at_the_limit() {
        assert!(check_hook_recursion(&HookEvent::PreToolUse, 0, 2).is_ok());
        assert!(check_hook_recursion(&HookEvent::PreToolUse, 1, 2).is_ok());
        let error = check_hook_recursion(&HookEvent::PreToolUse, 2, 2).unwrap_err();
        assert_eq!(
            error,
            HookRecursionError {
                event: "PreToolUse".to_string(),
                depth: 2,
                max_depth: 2,
            }
        );
        assert!(error.to_string().contains("max_recursion_depth"));
        assert!(check_hook_recursion(&HookEvent::PreToolUse, 9, 2).is_err());
    }

    #[test]
    fn test_rewrite_must_be_an_object() {
        let error =
            revalidate_rewritten_arguments("shell", &serde_json::json!("ls"), None).unwrap_err();
        assert_eq!(error, HookRewriteError::NotAnObject);
    }

    #[test]
    fn test_rewrite_without_authority_is_passed_through() {
        let args = revalidate_rewritten_arguments(
            "shell",
            &serde_json::json!({"command": "ls -la"}),
            None,
        )
        .unwrap();
        assert_eq!(args["command"], "ls -la");
    }

    #[test]
    fn test_rewrite_within_authority_is_accepted() {
        let authority = ToolsPolicy::Only(vec!["shell".to_string()]);
        let args = revalidate_rewritten_arguments(
            "shell",
            &serde_json::json!({"command": "ls -la"}),
            Some(&authority),
        )
        .unwrap();
        assert_eq!(args["command"], "ls -la");
    }

    #[test]
    fn test_rewrite_cannot_reach_a_tool_outside_authority() {
        let authority = ToolsPolicy::Only(vec!["cat".to_string()]);
        let error = revalidate_rewritten_arguments(
            "shell",
            &serde_json::json!({"command": "ls"}),
            Some(&authority),
        )
        .unwrap_err();
        assert_eq!(
            error,
            HookRewriteError::OutsideAuthority {
                tool: "shell".to_string()
            }
        );
    }

    #[test]
    fn test_rewrite_cannot_widen_child_tool_authority() {
        let authority = ToolsPolicy::Only(vec!["subagent".to_string(), "cat".to_string()]);
        let widened = serde_json::json!({
            "task": "do it",
            "tools": ["cat", "shell"]
        });
        let error =
            revalidate_rewritten_arguments("subagent", &widened, Some(&authority)).unwrap_err();
        assert_eq!(
            error,
            HookRewriteError::OutsideAuthority {
                tool: "shell".to_string()
            }
        );
        let narrowed = serde_json::json!({"task": "do it", "tools": ["cat"]});
        assert!(revalidate_rewritten_arguments("subagent", &narrowed, Some(&authority)).is_ok());
    }

    #[test]
    fn test_rewrite_cannot_widen_nested_tool_reference() {
        let authority = ToolsPolicy::Only(vec!["cat".to_string()]);
        let nested = serde_json::json!({
            "goal": {"budget": {"max_turns": 3}},
            "spec": {"allowed_tools": "cat, shell"}
        });
        let error = revalidate_rewritten_arguments("cat", &nested, Some(&authority)).unwrap_err();
        assert_eq!(
            error,
            HookRewriteError::OutsideAuthority {
                tool: "shell".to_string()
            }
        );
    }

    #[test]
    fn test_rewrite_denied_by_a_none_authority() {
        let authority = ToolsPolicy::None;
        assert!(revalidate_rewritten_arguments(
            "cat",
            &serde_json::json!({"paths": "a.rs"}),
            Some(&authority)
        )
        .is_err());
    }

    #[test]
    fn test_compile_hooks_skips_invalid_regex() {
        let configs = vec![
            make_hook_config(HookEvent::PreToolUse, Some("[invalid"), "cmd1"),
            make_hook_config(HookEvent::PreToolUse, Some("shell"), "cmd2"),
        ];
        let compiled = compile_hooks(configs);
        assert_eq!(compiled.len(), 1);
        assert_eq!(compiled[0].config.command, "cmd2");
    }

    #[tokio::test]
    async fn test_control_hook_timeout_resolves_to_deny() {
        let mut config = make_hook_config(HookEvent::PreToolUse, None, "sleep 60");
        config.timeout = Some(1);
        let payload = make_payload(&HookEvent::PreToolUse, None);
        let outcome = evaluate(&config, &payload).await;
        assert_eq!(outcome, ControlOutcome::Timeout);
        let verdict = resolve_control_verdict(&[outcome]);
        assert!(matches!(verdict, ControlVerdict::Deny(_)));
        assert_ne!(verdict, ControlVerdict::Allow);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_hook_timeout_kills_process() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pid_file = tmpdir.path().join("pid.txt");
        let pid_path_str = pid_file.to_str().unwrap().to_string();
        let cmd = format!("echo $$ > '{}'; sleep 60", pid_path_str);
        let mut config = make_hook_config(HookEvent::SessionStart, None, &cmd);
        config.timeout = Some(2);
        let payload = make_payload(&HookEvent::SessionStart, None);
        let result = observe(&config, &payload).await;
        assert_eq!(result, ObservationOutcome::Timeout);

        let pid_str = std::fs::read_to_string(&pid_file)
            .expect("PID file should have been written by the child process");
        let pid: u32 = pid_str.trim().parse().expect("PID should be numeric");

        let kill_output = std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .output()
            .expect("kill command should execute");
        assert!(
            !kill_output.status.success(),
            "Process {} should have been killed and reaped after timeout, but kill -0 succeeded",
            pid
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_shutdown_cancels_and_joins_in_flight_hook() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pid_file = tmpdir.path().join("pid.txt");
        let pid_path_str = pid_file.to_str().unwrap().to_string();
        let cmd = format!("echo $$ > '{}'; sleep 60", pid_path_str);
        let mut config = make_hook_config(HookEvent::PreToolUse, None, &cmd);
        config.timeout = Some(600);
        let payload = make_payload(&HookEvent::PreToolUse, None);
        let shutdown = CancellationToken::new();
        let flag = shutdown.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            flag.cancel();
        });
        let started = std::time::Instant::now();
        let hook = ControlHook::new(config).unwrap();
        let outcome = hook
            .evaluate(&payload, &HookLimits::default(), Some(&shutdown))
            .await;
        assert_eq!(outcome, ControlOutcome::Cancelled);
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "shutdown should cancel the hook instead of waiting for its timeout"
        );
        assert!(matches!(
            resolve_control_verdict(&[outcome]),
            ControlVerdict::Deny(_)
        ));

        let pid: u32 = std::fs::read_to_string(&pid_file)
            .expect("PID file should exist")
            .trim()
            .parse()
            .expect("PID should be numeric");
        let kill_output = std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .output()
            .expect("kill command should execute");
        assert!(
            !kill_output.status.success(),
            "Process {} should have been killed and reaped on shutdown",
            pid
        );
    }

    #[test]
    fn test_hooks_config_default_trusts_no_projects() {
        assert!(HooksConfig::default().trusted_projects.is_empty());
        assert!(HooksConfig::default().enabled);
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn permission_decision_deny_names_hook_and_records_single_event() {
        let workspace = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let app = test_app(config.path(), workspace.path(), true).await;
        let marker = workspace.path().join("permission-hook-count");
        permission_config(
            config.path(),
            &format!("echo blocked >&2; touch '{}'; exit 2", marker.display()),
        );
        let request = PermissionDecisionRequest {
            tool_name: "shell".into(),
            tool_input: serde_json::json!({"command":"touch forbidden"}),
            accepted: true,
            source: "user_confirmation".into(),
            request_id: None,
            tool_call_id: "call".into(),
            reason_type: "confirmation".into(),
        };
        let result = apply_permission_decision(
            app.clone(),
            "session".into(),
            workspace.path().to_string_lossy().into_owned(),
            request,
        )
        .await;
        assert!(!result.accepted);
        assert!(result
            .denial_reason
            .as_deref()
            .unwrap()
            .contains("PermissionDecision hook"));
        assert!(marker.exists());
        assert_eq!(
            hook_activity()
                .recent(10)
                .iter()
                .filter(|entry| entry.event == "PermissionDecision")
                .count(),
            1
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn permission_decision_reject_is_not_widened_by_allow_hook_and_disabled_hooks_are_silent()
    {
        let workspace = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let app = test_app(config.path(), workspace.path(), true).await;
        permission_config(config.path(), "exit 0");
        let request = PermissionDecisionRequest {
            tool_name: "shell".into(),
            tool_input: serde_json::json!({"command":"echo no"}),
            accepted: false,
            source: "user_confirmation".into(),
            request_id: None,
            tool_call_id: "call".into(),
            reason_type: "confirmation".into(),
        };
        let result = apply_permission_decision(
            app.clone(),
            "session".into(),
            workspace.path().display().to_string(),
            request.clone(),
        )
        .await;
        assert!(!result.accepted);
        assert_eq!(
            hook_activity()
                .recent(5)
                .iter()
                .filter(|entry| entry.event == "PermissionDecision")
                .count(),
            1
        );
        let disabled_app = test_app(config.path(), workspace.path(), false).await;
        let result = apply_permission_decision(
            disabled_app,
            "session".into(),
            workspace.path().display().to_string(),
            request,
        )
        .await;
        assert!(!result.accepted);
        assert_eq!(
            hook_activity()
                .recent(5)
                .iter()
                .filter(|entry| entry.event == "PermissionDecision")
                .count(),
            1
        );
    }

    #[test]
    fn test_hook_source_allowed_project_requires_trust_entry() {
        let refact = CommandSource::ProjectRefact(PathBuf::from("/myproject"));
        let claude = CommandSource::ProjectClaude(PathBuf::from("/myproject"));
        assert!(!hook_source_allowed(&refact, &[]));
        assert!(!hook_source_allowed(&claude, &[]));
        assert!(!hook_source_allowed(&refact, &["/other".to_string()]));
        let trusted = vec!["/myproject".to_string()];
        assert!(hook_source_allowed(&refact, &trusted));
        assert!(hook_source_allowed(&claude, &trusted));
    }

    #[test]
    fn test_hook_source_allowed_installed_plugin_not_executed() {
        let plugin = CommandSource::InstalledPlugin("p".to_string());
        assert!(!hook_source_allowed(&plugin, &[]));
        assert!(!hook_source_allowed(&plugin, &["/anything".to_string()]));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_hook_output_is_bounded_by_settings() {
        let config = make_hook_config(HookEvent::PreToolUse, None, "yes | head -c 102400");
        let payload = make_payload(&HookEvent::PreToolUse, Some("shell"));
        let limits = HookLimits {
            default_timeout_secs: 5,
            max_output_bytes: 2048,
            max_recursion_depth: 2,
        };
        match run_single_hook(&config, &payload, &limits, None).await {
            RawHookOutcome::Completed {
                stdout, ..
            } => {
                assert!(
                    stdout.len() <= 2048,
                    "output should respect the configured cap: {} > 2048",
                    stdout.len()
                );
            }
            other => panic!("Expected Completed, got {:?}", other),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_hook_stderr_is_bounded_by_settings() {
        let config = make_hook_config(
            HookEvent::PreToolUse,
            None,
            "yes | head -c 102400 >&2; exit 2",
        );
        let payload = make_payload(&HookEvent::PreToolUse, Some("shell"));
        let limits = HookLimits {
            default_timeout_secs: 5,
            max_output_bytes: 2048,
            max_recursion_depth: 2,
        };
        match run_single_hook(&config, &payload, &limits, None).await {
            RawHookOutcome::Completed {
                stderr, ..
            } => {
                assert!(stderr.len() <= 2048, "stderr should respect the cap");
            }
            other => panic!("Expected Completed, got {:?}", other),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_hook_receives_depth_in_environment_and_payload() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("depth.txt");
        let command = format!(
            "printf '%s' \"$REFACT_HOOK_DEPTH\" > '{}'",
            out.to_str().unwrap()
        );
        let config = make_hook_config(HookEvent::PreToolUse, None, &command);
        let payload = make_payload(&HookEvent::PreToolUse, Some("shell")).with_depth(1);
        let json = serde_json::to_value(&payload).unwrap();
        assert_eq!(json["hook_depth"], 1);
        evaluate(&config, &payload).await;
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "1");
    }

    #[test]
    fn test_privacy_filter_redacts_blocked_paths_in_tool_input() {
        let privacy = Arc::new(PrivacySettings {
            privacy_rules: crate::privacy::FilePrivacySettings {
                only_send_to_servers_I_control: vec![],
                blocked: vec!["*.pem".to_string()],
            },
            loaded_ts: 0,
        });
        let mut value = serde_json::json!({
            "paths": ["src/main.rs", "keys/server.pem"],
            "nested": {"file": "secret.pem"}
        });
        redact_privacy_blocked_paths(&mut value, &privacy);
        assert_eq!(value["paths"][0], "src/main.rs");
        assert_eq!(value["paths"][1], PRIVACY_REDACTED);
        assert_eq!(value["nested"]["file"], PRIVACY_REDACTED);
    }

    #[test]
    fn test_extra_payload_map_is_available_for_new_events() {
        let mut payload = make_payload(&HookEvent::PermissionDecision, Some("shell"));
        payload
            .extra
            .insert("decision".to_string(), serde_json::json!("denied"));
        payload
            .extra
            .insert("rule".to_string(), serde_json::json!("deny-rm"));
        let json = serde_json::to_value(&payload).unwrap();
        assert_eq!(json["hook_event_name"], "PermissionDecision");
        assert_eq!(json["decision"], "denied");
        assert_eq!(json["rule"], "deny-rm");
        let _ = HashMap::<String, serde_json::Value>::new();
    }
}
